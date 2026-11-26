//! Behavioural tests for the pure document decisions in
//! `odysseus_services::document_more`.
//!
//! These pin the four load-bearing decisions: every update — including a
//! byte-identical one — writes a version row; the authorized stream events
//! precede `doc_update` or the editor enters diff mode; ZIP names are
//! sanitized and owner-scoped; and only the PDF preview branch gets the exact
//! `default-src 'none'; frame-ancestors 'self'` CSP. A stubbed, reordered or
//! simplified decision fails at least one test in every group.

use odysseus_services::document_more::{
    ContentChange, CspBranch, DocUpdate, DocumentTool, ExportDocument, FrameOptions,
    PDF_PREVIEW_CSP, REPORT_CSP, StreamEvent, ToolResultStatus, UpdateSource, ZipManifest,
    classify_path, enters_diff_mode, extension_for_language, plan_create, plan_tool_events,
    plan_update, plan_zip_manifest, sanitize_zip_basename, security_headers_for,
};

// ── T0900: every update writes a version row ───────────────────────────────

#[test]
fn byte_identical_save_still_creates_a_version_row() {
    let decision = plan_update("body", 3, "body", UpdateSource::User, None);

    assert_eq!(decision.change, ContentChange::Unchanged);
    assert_eq!(decision.version_count, 4);
    assert_eq!(decision.document_content, "body");
    assert_eq!(decision.version.version_number, 4);
    assert_eq!(decision.version.content, "body");
    assert_eq!(decision.version.source, UpdateSource::User);
    assert_eq!(decision.version.summary, "Manual edit");
}

#[test]
fn every_update_path_creates_a_version_row_even_when_content_is_unchanged() {
    for source in UpdateSource::ALL {
        let decision = plan_update("same", 7, "same", source, None);

        assert_eq!(
            decision.version.version_number, 8,
            "{source:?} must create a version row on a no-op save"
        );
        assert_eq!(
            decision.version.source, source,
            "{source:?} lost its source"
        );
        assert_eq!(
            decision.version_count, 8,
            "{source:?} did not bump the count"
        );
        assert_eq!(decision.change, ContentChange::Unchanged);
    }
}

#[test]
fn changed_content_is_copied_into_both_the_document_and_the_version_row() {
    let decision = plan_update("old", 1, "new\n§", UpdateSource::Agent, None);

    assert_eq!(decision.change, ContentChange::Changed);
    assert_eq!(decision.document_content, "new\n§");
    assert_eq!(decision.version.content, "new\n§");
    assert_eq!(decision.version.version_number, 2);
}

#[test]
fn supplied_summary_wins_and_a_blank_summary_falls_back_to_the_source_default() {
    let explicit = plan_update("a", 0, "b", UpdateSource::Ocr, Some("Checkpoint"));
    assert_eq!(explicit.version.summary, "Checkpoint");

    let blank = plan_update("a", 0, "b", UpdateSource::Ocr, Some("   "));
    assert_eq!(
        blank.version.summary,
        UpdateSource::Ocr.default_summary(),
        "a blank summary must not erase the audit reason"
    );
}

#[test]
fn consecutive_updates_produce_monotonic_version_numbers() {
    let created = plan_create("first", None);
    assert_eq!(created.version_count, 1);
    assert_eq!(created.version.version_number, 1);
    assert_eq!(created.version.summary, "Initial version");

    let mut count = created.version_count;
    let mut content = created.version.content.clone();
    for expected in 2..=6_u64 {
        let next_content = format!("revision {expected}");
        let decision = plan_update(&content, count, &next_content, UpdateSource::User, None);
        assert_eq!(decision.version.version_number, expected);
        assert_eq!(decision.version_count, expected);
        content = decision.document_content;
        count = decision.version_count;
    }
    assert_eq!(content, "revision 6");
}

// ── T0904: streaming bridge ordering ───────────────────────────────────────

fn doc_update() -> DocUpdate {
    DocUpdate {
        doc_id: "doc-1".to_owned(),
        content: "final".to_owned(),
        version: 2,
        title: "Notes".to_owned(),
        language: "markdown".to_owned(),
    }
}

#[test]
fn create_stream_events_precede_doc_update_in_the_exact_sequence() {
    let update = doc_update();
    let events = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Create,
        "Notes\nmarkdown\nhello\nworld",
        Some(update.clone()),
    );

    assert_eq!(
        events,
        vec![
            StreamEvent::DocStreamOpen {
                title: "Notes".to_owned(),
                language: "markdown".to_owned(),
            },
            StreamEvent::DocStreamDelta {
                content: "hello\nworld".to_owned(),
            },
            StreamEvent::DocUpdate(update),
        ]
    );
    assert!(!enters_diff_mode(&events), "the planned order must be safe");
}

#[test]
fn update_document_stream_events_precede_doc_update_in_the_exact_sequence() {
    let update = doc_update();
    let events = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Update,
        "  new body  ",
        Some(update.clone()),
    );

    assert_eq!(
        events,
        vec![
            StreamEvent::DocStreamOpen {
                title: String::new(),
                language: String::new(),
            },
            StreamEvent::DocStreamDelta {
                content: "new body".to_owned(),
            },
            StreamEvent::DocUpdate(update),
        ]
    );
}

#[test]
fn a_doc_update_before_stream_events_is_detected_as_diff_mode() {
    let reversed = vec![
        StreamEvent::DocUpdate(doc_update()),
        StreamEvent::DocStreamOpen {
            title: String::new(),
            language: String::new(),
        },
        StreamEvent::DocStreamDelta {
            content: "new body".to_owned(),
        },
    ];

    assert!(
        enters_diff_mode(&reversed),
        "the exact hazard the bridge must avoid"
    );

    let open_after = vec![
        StreamEvent::DocUpdate(doc_update()),
        StreamEvent::DocStreamOpen {
            title: String::new(),
            language: String::new(),
        },
    ];
    assert!(enters_diff_mode(&open_after));

    let safe = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Update,
        "new body",
        Some(doc_update()),
    );
    assert!(!enters_diff_mode(&safe));
}

#[test]
fn a_rejected_or_unauthorized_result_emits_no_editor_events() {
    for tool in [DocumentTool::Create, DocumentTool::Update] {
        let events = plan_tool_events(ToolResultStatus::Rejected, tool, "body", Some(doc_update()));
        assert!(events.is_empty(), "{tool:?} must not touch the editor");
    }
}

#[test]
fn a_successful_tool_without_a_completed_update_emits_stream_events_only() {
    let events = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Update,
        "body",
        None,
    );

    assert_eq!(
        events,
        vec![
            StreamEvent::DocStreamOpen {
                title: String::new(),
                language: String::new(),
            },
            StreamEvent::DocStreamDelta {
                content: "body".to_owned(),
            },
        ]
    );
}

#[test]
fn create_stream_parses_only_a_short_alphabetic_second_line_as_language() {
    let with_language = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Create,
        "Title\npython\nprint(1)",
        None,
    );
    assert_eq!(
        with_language,
        vec![
            StreamEvent::DocStreamOpen {
                title: "Title".to_owned(),
                language: "python".to_owned(),
            },
            StreamEvent::DocStreamDelta {
                content: "print(1)".to_owned(),
            },
        ]
    );

    let without_language = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Create,
        "Title\nthis is a prose line\nmore",
        None,
    );
    assert_eq!(
        without_language,
        vec![
            StreamEvent::DocStreamOpen {
                title: "Title".to_owned(),
                language: String::new(),
            },
            StreamEvent::DocStreamDelta {
                content: "this is a prose line\nmore".to_owned(),
            },
        ]
    );
}

#[test]
fn an_empty_stream_body_emits_no_delta_event() {
    let events = plan_tool_events(
        ToolResultStatus::Successful,
        DocumentTool::Create,
        "Title\n",
        Some(doc_update()),
    );

    assert_eq!(
        events,
        vec![
            StreamEvent::DocStreamOpen {
                title: "Title".to_owned(),
                language: String::new(),
            },
            StreamEvent::DocUpdate(doc_update()),
        ]
    );
}

// ── T0907: ZIP export filename/manifest decision ───────────────────────────

fn export_doc(id: &str, title: &str, language: &str, content: &str, owner: &str) -> ExportDocument {
    ExportDocument {
        id: id.to_owned(),
        title: title.to_owned(),
        language: language.to_owned(),
        content: content.to_owned(),
        owner: Some(owner.to_owned()),
    }
}

#[test]
fn zip_filenames_drop_path_separators_and_unsafe_punctuation() {
    let traversal = sanitize_zip_basename("../../etc/passwd", "doc-1");
    assert!(!traversal.contains('/'));
    assert!(!traversal.contains('\\'));
    assert_eq!(traversal, "....etcpasswd");

    assert_eq!(sanitize_zip_basename("a?b:c* d", "doc-1"), "abc d");
    assert_eq!(sanitize_zip_basename("café notes", "doc-1"), "café notes");
}

#[test]
fn zip_filenames_fall_back_to_the_sanitized_id() {
    assert_eq!(sanitize_zip_basename("///", "doc-42"), "doc-42");
    assert_eq!(sanitize_zip_basename("..", "doc-42"), "doc-42");
    assert_eq!(sanitize_zip_basename("   ", "../evil"), "..evil");
    assert_eq!(sanitize_zip_basename("///", ".."), "document");
}

#[test]
fn zip_filenames_are_truncated_before_the_extension_is_appended() {
    let long_title = "x".repeat(100);
    let stem = sanitize_zip_basename(&long_title, "doc-1");
    assert_eq!(stem.chars().count(), 60);

    let docs = [export_doc("id", &long_title, "text", "body", "alice")];
    let manifest = plan_zip_manifest(&docs, "alice");
    assert!(matches!(manifest, ZipManifest::Ready { .. }));
    let ZipManifest::Ready { entries } = manifest else {
        return;
    };
    assert_eq!(entries[0].filename, format!("{stem}.txt"));
}

#[test]
fn language_selects_the_extension_only_when_the_title_has_none() {
    assert_eq!(extension_for_language("python"), ".py");
    assert_eq!(extension_for_language("markdown"), ".md");
    assert_eq!(extension_for_language("unknown"), ".txt");

    let docs = [
        export_doc("1", "script", "python", "p", "alice"),
        export_doc("2", "notes.md", "markdown", "m", "alice"),
        export_doc("3", "plain", "unknown", "t", "alice"),
    ];
    let manifest = plan_zip_manifest(&docs, "alice");
    assert!(matches!(manifest, ZipManifest::Ready { .. }));
    let ZipManifest::Ready { entries } = manifest else {
        return;
    };
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(names, ["script.py", "notes.md", "plain.txt"]);
}

#[test]
fn duplicate_titles_get_unique_suffixed_filenames() {
    let docs = [
        export_doc("1", "Notes", "markdown", "one", "alice"),
        export_doc("2", "Notes", "markdown", "two", "alice"),
        export_doc("3", "Notes", "markdown", "three", "alice"),
    ];
    let manifest = plan_zip_manifest(&docs, "alice");
    assert!(matches!(manifest, ZipManifest::Ready { .. }));
    let ZipManifest::Ready { entries } = manifest else {
        return;
    };
    let names: Vec<&str> = entries
        .iter()
        .map(|entry| entry.filename.as_str())
        .collect();
    assert_eq!(names, ["Notes.md", "Notes-1.md", "Notes-2.md"]);

    let contents: Vec<&str> = entries.iter().map(|entry| entry.content.as_str()).collect();
    assert_eq!(contents, ["one", "two", "three"]);
}

#[test]
fn export_is_owner_scoped_and_a_role_name_is_not_an_owner() {
    let docs = [
        export_doc("1", "mine", "text", "alice body", "alice"),
        export_doc("2", "theirs", "text", "bob body", "bob"),
        export_doc("3", "orphan", "text", "no owner", ""),
    ];

    let manifest = plan_zip_manifest(&docs, "alice");
    assert!(matches!(manifest, ZipManifest::Ready { .. }));
    let ZipManifest::Ready { entries } = manifest else {
        return;
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].filename, "mine.txt");
    assert_eq!(entries[0].content, "alice body");

    assert_eq!(
        plan_zip_manifest(&docs, "api"),
        ZipManifest::NoOwnedDocuments
    );
    assert_eq!(
        plan_zip_manifest(&[], "alice"),
        ZipManifest::NoDocumentsSelected
    );
}

// ── T4467: the mirror tracks the agent-owned CSP values ─────────────────────

/// `odysseus-agent::research_loop` owns both CSP header strings. Services has
/// no dependency on agent, so this test `include_str!`s the owner's source and
/// fails if either literal drifts from the security boundary it protects.
#[test]
fn csp_constants_mirror_the_agent_owner_byte_for_byte() {
    let owner = include_str!("../../agent/src/research_loop.rs");
    assert!(
        owner.contains(REPORT_CSP),
        "REPORT_CSP drifted from the agent-owned literal"
    );
    assert!(
        owner.contains(PDF_PREVIEW_CSP),
        "PDF_PREVIEW_CSP drifted from the agent-owned literal"
    );
}

// ── T0913: exact PDF CSP branch ─────────────────────────────────────────────

#[test]
fn pdf_preview_path_gets_the_exact_csp_and_same_origin_framing() {
    let headers = security_headers_for("/api/document/doc-123/render-pdf");

    assert_eq!(headers.branch, CspBranch::DocumentPdfPreview);
    assert_eq!(
        headers.csp,
        Some("default-src 'none'; frame-ancestors 'self'"),
        "the PDF branch CSP is exact, not merely similar"
    );
    assert_eq!(headers.csp, Some(PDF_PREVIEW_CSP));
    assert_eq!(headers.frame_options, Some(FrameOptions::SameOrigin));
}

#[test]
fn pdf_preview_matching_is_precise() {
    for path in [
        "/api/document/abc/render-pdfx",
        "/api/document/abc/render-pdf/foo",
        "/api/documents/abc/render-pdf",
        "/api/document/abc/export-pdf",
        "/api/document/render-pdf-more",
    ] {
        let headers = security_headers_for(path);
        assert_eq!(
            headers.branch,
            CspBranch::Default,
            "{path} must not be exempt"
        );
        assert_eq!(headers.frame_options, Some(FrameOptions::Deny), "{path}");
        assert_ne!(headers.csp, Some(PDF_PREVIEW_CSP), "{path}");
        assert_eq!(classify_path(path), CspBranch::Default);
    }
}

#[test]
fn pdf_csp_is_stricter_than_the_default_and_report_policies() {
    let pdf = security_headers_for("/api/document/abc/render-pdf");
    let default = security_headers_for("/api/chat");
    let report = security_headers_for("/api/research/report/123");

    assert_ne!(pdf.csp, default.csp);
    assert_ne!(pdf.csp, report.csp);
    assert_eq!(default.branch, CspBranch::Default);
    assert_eq!(report.branch, CspBranch::Report);
    assert_eq!(default.frame_options, Some(FrameOptions::Deny));
    assert_eq!(report.frame_options, Some(FrameOptions::Deny));
    assert!(
        default
            .csp
            .is_some_and(|csp| csp.contains("frame-ancestors 'none'"))
    );
    assert!(
        report
            .csp
            .is_some_and(|csp| csp.contains("frame-ancestors 'none'"))
    );
}

#[test]
fn tool_render_emits_no_framing_or_csp_headers() {
    let headers = security_headers_for("/api/tools/foo/bar/render");

    assert_eq!(headers.branch, CspBranch::ToolRender);
    assert_eq!(headers.csp, None);
    assert_eq!(headers.frame_options, None);
    assert_eq!(
        classify_path("/api/tools/foo/bar/render"),
        CspBranch::ToolRender
    );
    assert_eq!(
        classify_path("/api/tools/foo/bar/render-more"),
        CspBranch::Default
    );
}
