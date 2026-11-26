//! Behavioural tests for the pure PDF decisions in
//! `odysseus_services::document_pdf`.
//!
//! These pin the five load-bearing decisions: the code runner only dispatches
//! the Python allow-list languages, form detection needs three real widgets,
//! rasterisation fails closed without a backend, malformed annotation markers
//! are refused whole, and export never stamps a foreign signature while always
//! reporting every temporary path for cleanup. A stubbed or simplified policy
//! fails at least one test in every group.

use odysseus_services::document_pdf::{
    AnnotMarker, AnnotationKind, BackendAvailability, BackendRefusal, BackendRequirement,
    BackendSelection, CleanupTiming, ExportInputs, ExportOutcome, ExportPlan, ExportRun,
    ExportStage, FieldValue, FormFieldType, MarkerRefusal, ParsedMarker, RasterBackend,
    RasterDecision, RunLanguage, RunMode, SignatureDrop, SignatureRow, SignatureSelection,
    UnsupportedLanguage, Widget, WidgetType, accepted_annotations, choose_raster_backend,
    code_runner_decision, export_file_name, extract_fields, has_form_fields, parse_annot_markers,
    plan_export, resolve_signatures, signature_id_from_value, split_field_values,
};

// ── helpers ─────────────────────────────────────────────────────────────────

fn widget(name: &str, field_type: WidgetType) -> Widget<'_> {
    Widget {
        name,
        field_type,
        label: "",
        value: "",
        on_state: "",
        choice_values: &[],
        page: 1,
        rect: [0.0, 0.0, 10.0, 10.0],
        required: false,
    }
}

fn marker(id: &str) -> AnnotMarker {
    AnnotMarker {
        id: id.to_owned(),
        page: 1,
        x: 10.0,
        y: 20.0,
        width: 30.0,
        height: 5.0,
        kind: AnnotationKind::Text,
        line_height: 1.3,
        value: String::new(),
    }
}

fn row(
    id: &'static str,
    owner: Option<&'static str>,
    png_b64: &'static str,
) -> SignatureRow<'static> {
    SignatureRow { id, owner, png_b64 }
}

fn stage_label(stage: ExportStage) -> &'static str {
    match stage {
        ExportStage::Fill => "fill",
        ExportStage::StampSignatures => "stamp",
        ExportStage::StampAnnotations => "annotate",
    }
}

/// Every allocated temp file must be reported, once, in every plan.
fn assert_cleanup_is_observable(plan: &ExportPlan<'_>) {
    for step in &plan.steps {
        assert!(
            plan.cleanup.covers(&step.output_path),
            "step {} has no cleanup entry: {:?}",
            stage_label(step.stage),
            plan.cleanup
        );
    }
    assert_eq!(
        plan.cleanup.paths.len(),
        plan.steps.len(),
        "each allocated temp path must appear exactly once"
    );
}

// ── T0908: code-runner button ───────────────────────────────────────────────

#[test]
fn code_runner_accepts_only_the_python_allowlist_aliases() {
    let cases = [
        ("python", RunLanguage::Python, RunMode::ServerPython),
        ("py", RunLanguage::Python, RunMode::ServerPython),
        ("bash", RunLanguage::Bash, RunMode::ServerBash),
        ("sh", RunLanguage::Bash, RunMode::ServerBash),
        ("shell", RunLanguage::Bash, RunMode::ServerBash),
        ("zsh", RunLanguage::Bash, RunMode::ServerBash),
        (
            "javascript",
            RunLanguage::JavaScript,
            RunMode::BrowserJavaScript,
        ),
        ("js", RunLanguage::JavaScript, RunMode::BrowserJavaScript),
        ("html", RunLanguage::Html, RunMode::PreviewHtml),
        ("svg", RunLanguage::Html, RunMode::PreviewHtml),
        ("xml", RunLanguage::Html, RunMode::PreviewHtml),
        ("  PY  ", RunLanguage::Python, RunMode::ServerPython),
    ];
    for (input, language, mode) in cases {
        let decision = code_runner_decision(input).unwrap();
        assert_eq!(decision.language, language, "{input}");
        assert_eq!(decision.mode, mode, "{input}");
    }
}

#[test]
fn code_runner_refuses_unknown_languages_instead_of_guessing() {
    for input in [
        "",
        "rust",
        "sql",
        "markdown",
        "typescript",
        "ts",
        "php",
        "ruby",
        "python3",
        "bash -c",
        "python;rm",
        "c++",
        "json",
        "pdf",
    ] {
        let error = code_runner_decision(input).expect_err("unknown language must be refused");
        assert_eq!(
            error,
            UnsupportedLanguage {
                language: input.to_owned()
            }
        );
    }
}

// ── T0909: PDF import → form fields ─────────────────────────────────────────

#[test]
fn form_detection_requires_three_non_signature_widgets() {
    let signature = widget("SignHere", WidgetType::Signature);
    let text = widget("name", WidgetType::Text);
    let checkbox = widget("agree", WidgetType::Checkbox);
    let button = widget("go", WidgetType::Button);

    assert!(!has_form_fields(&[]));
    assert!(!has_form_fields(&[signature, text, checkbox]));
    assert!(!has_form_fields(&[signature, text, text]));
    assert!(has_form_fields(&[signature, text, checkbox, button]));
    assert!(has_form_fields(&[text, text, text]));
}

#[test]
fn extract_fields_promotes_repeated_checkboxes_to_one_choice_field() {
    let mut first = widget("choice", WidgetType::Checkbox);
    first.label = "Included";
    first.page = 2;
    first.rect = [1.0, 2.0, 3.0, 4.0];
    first.on_state = "Yes";
    first.required = true;
    let mut second = widget("choice", WidgetType::Checkbox);
    second.on_state = "No";
    second.value = "Yes";
    let third = widget("choice", WidgetType::Checkbox);
    let fields = extract_fields(&[first, second, third]);

    assert_eq!(fields.len(), 1, "same name must produce one field");
    assert_eq!(fields[0].name, "choice");
    assert_eq!(fields[0].field_type, FormFieldType::Choice);
    assert_eq!(fields[0].label, "Included");
    assert_eq!(fields[0].value, "Yes");
    assert_eq!(fields[0].options, ["Yes", "No"]);
    assert_eq!(fields[0].page, 2);
    assert_eq!(fields[0].rect, [1.0, 2.0, 3.0, 4.0]);
    assert!(fields[0].required);
}

#[test]
fn extract_fields_detects_signature_named_text_and_skips_unnamed_widgets() {
    let mut named = widget("_es_:signature", WidgetType::Text);
    named.value = "signature:abc";
    let mut signed = widget("signed by clerk", WidgetType::Text);
    signed.label = " signed ";
    let unnamed = widget("", WidgetType::Text);
    let fields = extract_fields(&[unnamed, named, signed]);

    assert_eq!(fields.len(), 2);
    assert_eq!(fields[0].name, "_es_:signature");
    assert_eq!(fields[0].field_type, FormFieldType::Signature);
    assert_eq!(fields[1].name, "signed by clerk");
    assert_eq!(fields[1].field_type, FormFieldType::Signature);
    assert_eq!(
        fields[1].label, "signed",
        "later labels fill an empty label"
    );
}

#[test]
fn extract_fields_preserves_first_seen_order_and_unknown_types() {
    let fields = extract_fields(&[
        widget("z", WidgetType::Text),
        widget("mystery", WidgetType::from_name("not-a-type")),
        widget("a", WidgetType::Radio),
    ]);
    assert_eq!(WidgetType::from_name("combobox"), WidgetType::ComboBox);
    assert_eq!(WidgetType::Signature.as_str(), "signature");
    assert_eq!(
        fields
            .iter()
            .map(|field| field.name.as_str())
            .collect::<Vec<_>>(),
        ["z", "mystery", "a"]
    );
    assert_eq!(fields[1].field_type, FormFieldType::Unknown);
    assert_eq!(fields[2].field_type, FormFieldType::Radio);
}

// ── T0910: PDF rasterisation backend ────────────────────────────────────────

#[test]
fn raster_backend_uses_preference_then_records_a_fallback() {
    let both = BackendAvailability {
        mupdf: true,
        poppler: true,
    };
    assert_eq!(
        choose_raster_backend(RasterBackend::Mupdf, BackendRequirement::AnyAvailable, both),
        Ok(RasterDecision {
            backend: RasterBackend::Mupdf,
            selection: BackendSelection::Preferred,
        })
    );

    let poppler_only = BackendAvailability {
        mupdf: false,
        poppler: true,
    };
    assert_eq!(
        choose_raster_backend(
            RasterBackend::Mupdf,
            BackendRequirement::AnyAvailable,
            poppler_only
        ),
        Ok(RasterDecision {
            backend: RasterBackend::Poppler,
            selection: BackendSelection::Fallback,
        })
    );
}

#[test]
fn raster_backend_fails_closed_when_neither_backend_is_available() {
    let none = BackendAvailability::default();
    for preference in RasterBackend::ALL {
        assert_eq!(
            choose_raster_backend(preference, BackendRequirement::AnyAvailable, none),
            Err(BackendRefusal::NoBackend),
            "{preference:?} must not silently fall back to CPU"
        );
        assert_eq!(
            choose_raster_backend(preference, BackendRequirement::Exact, none),
            Err(BackendRefusal::NoBackend)
        );
    }
    assert_eq!(RasterBackend::ALL.len(), 2);
    assert_eq!(RasterBackend::Poppler.as_str(), "poppler");
}

#[test]
fn raster_backend_exact_requirement_never_falls_back() {
    let poppler_only = BackendAvailability {
        mupdf: false,
        poppler: true,
    };
    assert_eq!(
        choose_raster_backend(
            RasterBackend::Mupdf,
            BackendRequirement::Exact,
            poppler_only
        ),
        Err(BackendRefusal::RequiredUnavailable(RasterBackend::Mupdf))
    );
    let mupdf_only = BackendAvailability {
        mupdf: true,
        poppler: false,
    };
    assert_eq!(
        choose_raster_backend(
            RasterBackend::Poppler,
            BackendRequirement::Exact,
            mupdf_only
        ),
        Err(BackendRefusal::RequiredUnavailable(RasterBackend::Poppler))
    );
}

// ── T0911: markdown-embedded `{{annot:…}}` ─────────────────────────────────

#[test]
fn annot_markers_parse_every_field_and_unescape_values() {
    let content = concat!(
        "before\n",
        "{{annot:id=a1;page=2;x=12.5;y=30;w=10;h=5;kind=text;lh=1.5;value=Hello\\nworld}}\n",
        "{{annot:id=a2;page=1;x=0;y=0;w=100;h=100;value=a;b;c}}\n",
    );
    let parsed = parse_annot_markers(content);
    assert_eq!(parsed.len(), 2);
    assert!(parsed.iter().all(|entry| entry.refusal().is_none()));

    let first = parsed[0].marker().expect("first marker is valid");
    assert_eq!(first.id, "a1");
    assert_eq!(first.page, 2);
    assert_eq!(first.x, 12.5);
    assert_eq!(first.y, 30.0);
    assert_eq!(first.width, 10.0);
    assert_eq!(first.height, 5.0);
    assert_eq!(first.kind, AnnotationKind::Text);
    assert_eq!(first.kind.as_str(), "text");
    assert_eq!(first.line_height, 1.5);
    assert_eq!(first.value, "Hello\nworld");

    let second = parsed[1].marker().expect("second marker is valid");
    assert_eq!(second.value, "a;b;c", "value consumes the rest of the body");
    assert_eq!(second.line_height, 1.3, "lh defaults to the Python value");
    assert_eq!(second.kind, AnnotationKind::Text);
    assert_eq!(accepted_annotations(content).len(), 2);
}

#[test]
fn annot_markers_refuse_unbalanced_braces_without_partial_parse() {
    let good = "{{annot:id=ok;page=1;x=1;y=1;w=1;h=1}}";
    let cases = [
        "{{annot:id=ok;page=1;x=1;y=1;w=1;h=1".to_owned(),
        "{{annot:id=ok;page=1;x=1;y=1;w=1;h=1}}}".to_owned(),
        "{{annot:id={broken};page=1;x=1;y=1;w=1;h=1}}".to_owned(),
        "{{annot:{{annot:id=nested;page=1;x=1;y=1;w=1;h=1}};page=1}}".to_owned(),
    ];
    for malformed in &cases {
        let parsed = parse_annot_markers(malformed);
        assert_eq!(parsed.len(), 1, "{malformed}");
        assert!(
            parsed[0].marker().is_none(),
            "must not partially parse {malformed}"
        );
        assert_eq!(parsed[0].refusal(), Some(MarkerRefusal::UnbalancedBraces));
    }
    let mixed = format!("{cases:?} {good}");
    let accepted = accepted_annotations(&mixed);
    assert_eq!(accepted.len(), 1, "only the well-formed marker survives");
    assert_eq!(accepted[0].id, "ok");
}

#[test]
fn annot_markers_refuse_traversal_in_ids() {
    for id in [
        "../secret",
        "..",
        "a/b",
        "a\\b",
        "/etc/passwd",
        "%2e%2e%2fetc",
        "sig%2F1",
        "a.b",
    ] {
        let content = format!("{{{{annot:id={id};page=1;x=1;y=1;w=1;h=1}}}}");
        let parsed = parse_annot_markers(&content);
        assert_eq!(parsed.len(), 1, "{id}");
        assert!(
            parsed[0].marker().is_none(),
            "traversal id {id} was accepted"
        );
        assert_eq!(parsed[0].refusal(), Some(MarkerRefusal::Traversal), "{id}");
    }
    assert_eq!(
        accepted_annotations("{{annot:id=..%2f;page=1;x=1;y=1;w=1;h=1}}"),
        Vec::new()
    );
}

#[test]
fn annot_markers_refuse_malformed_fields_as_a_whole_marker() {
    let cases = [
        (
            "{{annot:page=1;x=1;y=1;w=1;h=1}}",
            MarkerRefusal::MissingField("id"),
        ),
        (
            "{{annot:id=a;x=1;y=1;w=1;h=1}}",
            MarkerRefusal::MissingField("page"),
        ),
        (
            "{{annot:id=a;page=0;x=1;y=1;w=1;h=1}}",
            MarkerRefusal::OutOfRange("page"),
        ),
        (
            "{{annot:id=a;page=1;x=101;y=1;w=1;h=1}}",
            MarkerRefusal::OutOfRange("x"),
        ),
        (
            "{{annot:id=a;page=1;x=nan;y=1;w=1;h=1}}",
            MarkerRefusal::InvalidNumber("x"),
        ),
        (
            "{{annot:id=a;page=1;x=1;y=1;w=1;h=1;kind=blob}}",
            MarkerRefusal::InvalidKind,
        ),
        (
            "{{annot:id=a;page=1;x=1;y=1;w=1;h=1;foo=bar}}",
            MarkerRefusal::InvalidField,
        ),
        (
            "{{annot:id=a;page=1;x=1;y=1;w=1;h=1;lh=99}}",
            MarkerRefusal::OutOfRange("lh"),
        ),
        (
            "{{annot:id=a;id=b;page=1;x=1;y=1;w=1;h=1}}",
            MarkerRefusal::DuplicateField("id"),
        ),
        (
            "{{annot:id=a;page=1;x=1;y=1;w=1;h=1;novalue}}",
            MarkerRefusal::InvalidField,
        ),
    ];
    for (content, expected) in cases {
        let parsed = parse_annot_markers(content);
        assert_eq!(parsed.len(), 1, "{content}");
        assert!(
            parsed[0].marker().is_none(),
            "partial marker from {content}"
        );
        assert_eq!(parsed[0].refusal(), Some(expected), "{content}");
    }
}

#[test]
fn annot_markers_keep_later_valid_markers_after_a_refusal() {
    let content = concat!(
        "{{annot:id=bad..;page=1;x=1;y=1;w=1;h=1}}\n",
        "{{annot:id=good;page=3;x=5;y=6;w=7;h=8;kind=check}}\n",
    );
    let parsed = parse_annot_markers(content);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].refusal(), Some(MarkerRefusal::Traversal));
    let accepted = parsed[1].marker().expect("second marker is valid");
    assert_eq!(accepted.id, "good");
    assert_eq!(accepted.page, 3);
    assert_eq!(accepted.kind, AnnotationKind::Check);
    assert!(matches!(parsed[0], ParsedMarker::Refused(_)));
}

// ── T0912: AcroForm fill + export ───────────────────────────────────────────

#[test]
fn field_values_split_signatures_from_ordinary_fields() {
    assert_eq!(signature_id_from_value("signature: s1 "), Some("s1"));
    assert_eq!(signature_id_from_value("signature:"), None);
    assert_eq!(signature_id_from_value("unsigned"), None);

    let signature_fields = ["sig"];
    let values = [
        FieldValue {
            name: "name",
            value: "Alice",
        },
        FieldValue {
            name: "sig",
            value: "signature:s1",
        },
        FieldValue {
            name: "sig2",
            value: "signature:s2",
        },
        FieldValue {
            name: "sig",
            value: "_(unsigned)_",
        },
    ];
    let split = split_field_values(&signature_fields, &values);
    assert_eq!(split.fill, [("name", "Alice"), ("sig2", "signature:s2")]);
    assert_eq!(split.signatures.len(), 1);
    assert_eq!(split.signatures[0].field_name, "sig");
    assert_eq!(split.signatures[0].signature_id, "s1");
    assert_eq!(split.ignored, ["sig"]);
}

#[test]
fn foreign_signature_rows_are_never_exported() {
    let foreign = row("s1", Some("mallory"), "FOREIGN_PNG");
    let own = row("s1", Some("alice"), "OWN_PNG");
    let selections = [SignatureSelection {
        field_name: "Sig",
        signature_id: "s1",
    }];

    let both_rows = [foreign, own];
    let both = resolve_signatures(&both_rows, &selections, Some("alice"));
    assert_eq!(both.stamps.len(), 1);
    assert_eq!(both.stamps[0].png_b64, "OWN_PNG");
    assert!(
        both.stamps
            .iter()
            .all(|stamp| stamp.png_b64 != "FOREIGN_PNG")
    );

    let reversed_rows = [own, foreign];
    let reversed = resolve_signatures(&reversed_rows, &selections, Some("alice"));
    assert_eq!(
        reversed.stamps.len(),
        1,
        "row order must not favour a foreign row"
    );
    assert_eq!(reversed.stamps[0].png_b64, "OWN_PNG");

    let only_foreign = [foreign];
    let foreign_only = resolve_signatures(&only_foreign, &selections, Some("alice"));
    assert_eq!(foreign_only.stamps, Vec::new());
    assert_eq!(foreign_only.dropped.len(), 1);
    assert_eq!(foreign_only.dropped[0].reason, SignatureDrop::ForeignOwner);
}

#[test]
fn signature_resolution_fails_closed_without_an_owner_context() {
    let own = row("s1", Some("alice"), "OWN_PNG");
    let unowned = row("s2", None, "UNOWNED_PNG");
    let selections = [
        SignatureSelection {
            field_name: "a",
            signature_id: "s1",
        },
        SignatureSelection {
            field_name: "b",
            signature_id: "s2",
        },
        SignatureSelection {
            field_name: "c",
            signature_id: "missing",
        },
    ];
    let rows = [own, unowned];
    let anonymous = resolve_signatures(&rows, &selections, None);
    assert_eq!(anonymous.stamps, Vec::new());
    assert_eq!(anonymous.dropped.len(), 3);
    assert!(
        anonymous
            .dropped
            .iter()
            .all(|drop| drop.reason == SignatureDrop::NoOwnerContext)
    );

    let blank = resolve_signatures(&rows, &selections, Some("  "));
    assert_eq!(blank.stamps, Vec::new());

    let alice = resolve_signatures(&rows, &selections, Some("alice"));
    assert_eq!(alice.stamps.len(), 1, "an unowned row is not alice's row");
    assert_eq!(alice.dropped[0].reason, SignatureDrop::ForeignOwner);
    assert_eq!(alice.dropped[1].reason, SignatureDrop::UnknownId);

    let empty_png = [row("s3", Some("alice"), "")];
    let selection = [SignatureSelection {
        field_name: "d",
        signature_id: "s3",
    }];
    let refused = resolve_signatures(&empty_png, &selection, Some("alice"));
    assert_eq!(refused.stamps, Vec::new());
    assert_eq!(refused.dropped[0].reason, SignatureDrop::EmptyPng);
}

fn inputs<'a>(
    run: ExportRun,
    rows: &'a [SignatureRow<'a>],
    annotations: &'a [AnnotMarker],
) -> ExportInputs<'a> {
    const SIGNATURE_FIELDS: [&str; 1] = ["Sig"];
    const VALUES: [FieldValue<'static>; 3] = [
        FieldValue {
            name: "Name",
            value: "Alice",
        },
        FieldValue {
            name: "Sig",
            value: "signature:s1",
        },
        FieldValue {
            name: "Address",
            value: "London",
        },
    ];
    ExportInputs {
        filled_temp: "/tmp/filled.pdf",
        stamped_temp: "/tmp/stamped.pdf",
        annotated_temp: "/tmp/annotated.pdf",
        signature_rows: rows,
        signature_fields: &SIGNATURE_FIELDS,
        values: &VALUES,
        annotations,
        effective_user: Some("alice"),
        download_title: "Quarterly/Report: 2026!",
        run,
    }
}

#[test]
fn export_plan_always_lists_every_temp_path_on_success() {
    let rows = [row("s1", Some("alice"), "OWN_PNG")];
    let annotations = [marker("a1")];
    let plan = plan_export(&inputs(ExportRun::Succeeds, &rows, &annotations));

    assert_eq!(
        plan.steps.iter().map(|step| step.stage).collect::<Vec<_>>(),
        [
            ExportStage::Fill,
            ExportStage::StampSignatures,
            ExportStage::StampAnnotations
        ]
    );
    assert_eq!(plan.stamps.len(), 1);
    assert_eq!(plan.warnings, Vec::new());
    assert_eq!(plan.final_path(), Some("/tmp/annotated.pdf"));
    assert_eq!(plan.cleanup.timing, CleanupTiming::AfterResponse);
    assert_cleanup_is_observable(&plan);
}

#[test]
fn export_plan_lists_the_failed_temp_path_when_fill_fails() {
    let rows = [row("s1", Some("alice"), "OWN_PNG")];
    let annotations = [marker("a1")];
    let plan = plan_export(&inputs(
        ExportRun::FailsAt(ExportStage::Fill),
        &rows,
        &annotations,
    ));

    assert_eq!(
        plan.outcome,
        ExportOutcome::Failed {
            stage: ExportStage::Fill
        }
    );
    assert_eq!(plan.final_path(), None);
    assert_eq!(plan.steps.len(), 1, "later stages must not run");
    assert_eq!(plan.cleanup.timing, CleanupTiming::BeforeError);
    assert_eq!(plan.cleanup.paths, ["/tmp/filled.pdf"]);
    assert_cleanup_is_observable(&plan);
}

#[test]
fn export_plan_lists_failed_stamp_and_annotation_temps() {
    let rows = [row("s1", Some("alice"), "OWN_PNG")];
    let annotations = [marker("a1")];

    let stamp_failed = plan_export(&inputs(
        ExportRun::FailsAt(ExportStage::StampSignatures),
        &rows,
        &annotations,
    ));
    assert_eq!(stamp_failed.warnings, [ExportStage::StampSignatures]);
    // The failed stamp is a warning: the route keeps going and the annotation
    // stage writes the final PDF, but the unused stamped temp is still cleaned.
    assert_eq!(stamp_failed.final_path(), Some("/tmp/annotated.pdf"));
    assert_eq!(stamp_failed.cleanup.timing, CleanupTiming::AfterResponse);
    assert_eq!(
        stamp_failed.cleanup.paths,
        ["/tmp/filled.pdf", "/tmp/stamped.pdf", "/tmp/annotated.pdf"]
    );
    assert_cleanup_is_observable(&stamp_failed);

    let annotation_failed = plan_export(&inputs(
        ExportRun::FailsAt(ExportStage::StampAnnotations),
        &rows,
        &annotations,
    ));
    assert_eq!(annotation_failed.warnings, [ExportStage::StampAnnotations]);
    assert_eq!(annotation_failed.final_path(), Some("/tmp/stamped.pdf"));
    assert_eq!(
        annotation_failed.cleanup.paths,
        ["/tmp/filled.pdf", "/tmp/stamped.pdf", "/tmp/annotated.pdf"]
    );
    assert_cleanup_is_observable(&annotation_failed);
}

#[test]
fn export_plan_never_stamps_a_foreign_signature() {
    let foreign = row("s1", Some("mallory"), "FOREIGN_PNG");
    let annotations = [];
    let foreign_rows = [foreign];
    let plan = plan_export(&inputs(ExportRun::Succeeds, &foreign_rows, &annotations));

    assert_eq!(plan.stamps, Vec::new());
    assert_eq!(plan.dropped_signatures.len(), 1);
    assert_eq!(
        plan.dropped_signatures[0].reason,
        SignatureDrop::ForeignOwner
    );
    assert_eq!(
        plan.steps.iter().map(|step| step.stage).collect::<Vec<_>>(),
        [ExportStage::Fill]
    );
    assert!(
        !plan
            .steps
            .iter()
            .any(|step| step.output_path == "/tmp/stamped.pdf")
    );
    assert_cleanup_is_observable(&plan);

    let mut owned_inputs = inputs(ExportRun::Succeeds, &[], &annotations);
    owned_inputs.effective_user = None;
    let anonymous = plan_export(&owned_inputs);
    assert_eq!(anonymous.stamps, Vec::new());
}

#[test]
fn export_file_name_is_slugified_and_owner_independent() {
    assert_eq!(
        export_file_name("Quarterly/Report: 2026!"),
        "quarterly_report_2026_annotated.pdf"
    );
    assert_eq!(export_file_name(".."), "form_annotated.pdf");
    assert_eq!(export_file_name(""), "form_annotated.pdf");
    assert!(!export_file_name("../../etc/passwd").contains('/'));
}
