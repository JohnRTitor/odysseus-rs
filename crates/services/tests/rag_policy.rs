//! Behavioural tests for the pure policies in `odysseus_services::rag_policy`.
//!
//! The module is included by path so this target stays self-contained while
//! `lib.rs` is wired by the integrator. Each group pins a load-bearing
//! decision: a `.json` import never reaches a model, a symlink escaping the
//! allowed root is refused, upload alone needs only `can_use_documents`, and a
//! nested teacher run is refused with inline SSE as the only visible channel.
//! A stubbed or simplified policy fails at least one test in every group.

use std::path::{Component, Path, PathBuf};

#[path = "../src/rag_policy.rs"]
pub mod rag_policy;

use {
    rag_policy::{
        AuthOutcome, ConfinedPath, DocumentAccess, EscalationChannel, EscalationDecision,
        EscalationInput, ImportRoute, ImportWork, InlineSseEvent, PathRefusal, Principal, RagJob,
        RagRoute, RequiredAuthority, SkipReason, TeacherRunFlag, TurnDepth, authorize,
        confine_directory, decide_escalation, extension_of, import_route, json_yields_entries,
        nested_run_flag, opening_event, strip_list_prefix, under_directory, visible_channel,
        work_for,
    },
    serde_json::json,
};

// ── T0810: the `.json` fast path never invokes a model ──────────────────────

#[test]
fn json_uploads_take_the_fast_path_and_never_call_a_model() {
    for filename in [
        "memories.json",
        "MEMORIES.JSON",
        "/tmp/uploads/memories.json",
        "C:\\uploads\\memories.json",
    ] {
        let export = json!([{"text": "I live in Oslo", "category": "fact"}]);
        let route =
            import_route(filename, Some(&export)).expect("no route for a supported filename");
        assert_eq!(route, ImportRoute::DirectJson, "filename: {filename}");
        assert_eq!(
            work_for(route),
            ImportWork::ParseEntries,
            "a .json import must not route through extraction: {filename}"
        );
        assert_ne!(work_for(route), ImportWork::CallModel, "{filename}");
    }

    // The decision is not vacuously "no model": real documents still extract.
    for filename in ["notes.txt", "paper.pdf", "facts.md", "dump.csv"] {
        let route = import_route(filename, None).unwrap();
        assert_eq!(route, ImportRoute::LlmExtraction, "filename: {filename}");
        assert_eq!(work_for(route), ImportWork::CallModel, "{filename}");
    }
}

#[test]
fn unsupported_extensions_are_refused_before_any_route_is_chosen() {
    assert_eq!(import_route("archive.zip", None), None);
    assert_eq!(import_route("memories.json.bak", None), None);
    assert_eq!(import_route("notes", None), None);
    // os.path.splitext(".json") reports no extension.
    assert_eq!(extension_of(".json"), None);
    assert_eq!(import_route(".json", None), None);
    assert_eq!(extension_of("notes.MD"), Some(".MD"));
}

#[test]
fn fast_path_entries_strip_one_leading_list_marker() {
    assert_eq!(
        strip_list_prefix("1. User prefers dark mode"),
        "User prefers dark mode"
    );
    assert_eq!(strip_list_prefix("12) Second fact"), "Second fact");
    assert_eq!(strip_list_prefix("3: Third fact"), "Third fact");
    assert_eq!(strip_list_prefix("- bullet fact"), "bullet fact");
    assert_eq!(strip_list_prefix("* starred fact"), "starred fact");
    assert_eq!(strip_list_prefix("• dotted fact"), "dotted fact");
    assert_eq!(strip_list_prefix("  -   padded   "), "padded");
    // Four digits are not the Python `\\d{1,3}` marker.
    assert_eq!(
        strip_list_prefix("1234. not a marker"),
        "1234. not a marker"
    );
    // No whitespace after the punctuation means no marker.
    assert_eq!(strip_list_prefix("1.no-space"), "1.no-space");
    assert_eq!(strip_list_prefix(""), "");
    assert_eq!(strip_list_prefix("  plain text  "), "plain text");
}

// ── T0814: realpath + commonpath confinement ───────────────────────────────

/// A deterministic stand-in for `os.path.realpath`: it removes `..` and `.`
/// lexically, then applies a small symlink table. No filesystem is touched.
fn fake_realpath(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    match normalized.to_string_lossy().as_ref() {
        "/vault/personal/symlink" => PathBuf::from("/etc/passwd"),
        "/vault/personal/inner" => PathBuf::from("/vault/personal/real/inner"),
        _ => normalized,
    }
}

#[test]
fn a_symlink_outside_the_root_is_refused() {
    let root = Path::new("/vault/personal");
    for candidate in ["symlink", "/vault/personal/symlink", "../../etc/passwd"] {
        assert_eq!(
            confine_directory(root, candidate, fake_realpath),
            ConfinedPath::Refused(PathRefusal::OutsideRoot),
            "candidate: {candidate}"
        );
    }
}

#[test]
fn paths_inside_the_root_are_accepted_after_resolution() {
    let root = Path::new("/vault/personal");
    assert_eq!(
        confine_directory(root, "/vault/personal", fake_realpath),
        ConfinedPath::Accepted(PathBuf::from("/vault/personal"))
    );
    assert_eq!(
        confine_directory(root, "notes/../notes/./file", fake_realpath),
        ConfinedPath::Accepted(PathBuf::from("/vault/personal/notes/file"))
    );
    assert_eq!(
        confine_directory(root, "inner", fake_realpath),
        ConfinedPath::Accepted(PathBuf::from("/vault/personal/real/inner"))
    );
}

#[test]
fn commonpath_uses_component_boundaries_and_empty_paths_fail_closed() {
    let root = Path::new("/vault/personal");
    assert_eq!(
        confine_directory(root, "/vault/personal2", fake_realpath),
        ConfinedPath::Refused(PathRefusal::OutsideRoot)
    );
    assert_eq!(
        confine_directory(root, "", fake_realpath),
        ConfinedPath::Refused(PathRefusal::Empty)
    );

    assert!(under_directory(
        Path::new("/docs/a/b.txt"),
        Path::new("/docs")
    ));
    assert!(under_directory(Path::new("/docs"), Path::new("/docs")));
    assert!(!under_directory(
        Path::new("/docs2/a.txt"),
        Path::new("/docs")
    ));
    assert!(!under_directory(Path::new("docs/a"), Path::new("/docs")));
}

#[test]
fn every_mutating_rag_job_takes_the_per_router_lock() {
    assert!(!RagJob::List.needs_index_lock());
    for job in [
        RagJob::Reload,
        RagJob::AddDirectory,
        RagJob::RemoveDirectory,
        RagJob::DeleteFile,
        RagJob::Upload,
    ] {
        assert!(job.needs_index_lock(), "job: {job:?}");
    }
}

// ── T0816: admin everywhere except upload ───────────────────────────────────

const RAG_ROUTES: [RagRoute; 6] = [
    RagRoute::List,
    RagRoute::Reload,
    RagRoute::AddDirectory,
    RagRoute::RemoveDirectory,
    RagRoute::DeleteFile,
    RagRoute::Upload,
];

#[test]
fn upload_needs_only_can_use_documents() {
    let member = Principal::Member {
        can_use_documents: DocumentAccess::Allowed,
    };
    assert_eq!(authorize(RagRoute::Upload, member), AuthOutcome::Allowed);

    let restricted = Principal::Member {
        can_use_documents: DocumentAccess::Denied,
    };
    assert_eq!(
        authorize(RagRoute::Upload, restricted),
        AuthOutcome::Denied(RequiredAuthority::DocumentPrivilege)
    );

    for route in RAG_ROUTES {
        if route == RagRoute::Upload {
            continue;
        }
        assert_eq!(
            authorize(route, member),
            AuthOutcome::Denied(RequiredAuthority::Admin),
            "route: {route:?}"
        );
    }
}

#[test]
fn all_other_routes_require_admin() {
    for route in RAG_ROUTES {
        assert_eq!(
            authorize(route, Principal::Admin),
            AuthOutcome::Allowed,
            "route: {route:?}"
        );
    }
}

#[test]
fn unauthenticated_callers_fail_closed_on_every_route() {
    for route in RAG_ROUTES {
        assert_eq!(
            authorize(route, Principal::Unauthenticated),
            AuthOutcome::Denied(RequiredAuthority::Authentication),
            "route: {route:?}"
        );
    }
}

#[test]
fn auth_disabled_local_caller_passes_both_gates() {
    for route in RAG_ROUTES {
        assert_eq!(
            authorize(route, Principal::Local),
            AuthOutcome::Allowed,
            "route: {route:?}"
        );
    }
}

// ── T0817: inline SSE and the recursion guard ───────────────────────────────

fn firing_input(depth: TurnDepth) -> EscalationInput<'static> {
    EscalationInput {
        mode: "agent",
        enabled: true,
        teacher_model: "  teacher-model  ",
        depth,
        failure: Some("tool result matched error pattern"),
    }
}

#[test]
fn an_accepted_escalation_is_visible_only_as_inline_sse() {
    let decision = decide_escalation(&firing_input(TurnDepth::Student));
    assert_eq!(
        decision,
        EscalationDecision::Inline {
            teacher_model: "teacher-model".to_owned(),
            failure_reason: "tool result matched error pattern".to_owned(),
        }
    );
    assert_eq!(
        visible_channel(&decision),
        Some(EscalationChannel::InlineSse)
    );
    assert_eq!(
        opening_event(&decision),
        Some(InlineSseEvent::TeacherTakeover {
            model: "teacher-model",
            failure_reason: "tool result matched error pattern",
        })
    );
    assert_eq!(nested_run_flag(TurnDepth::Student), TeacherRunFlag::Set);
}

#[test]
fn the_second_nested_escalation_is_refused() {
    let decision = decide_escalation(&firing_input(TurnDepth::TeacherRun));
    assert_eq!(
        decision,
        EscalationDecision::Skip(SkipReason::RecursiveTeacherRun)
    );
    assert_eq!(visible_channel(&decision), None);
    assert_eq!(opening_event(&decision), None);
    assert_eq!(
        nested_run_flag(TurnDepth::TeacherRun),
        TeacherRunFlag::Unset
    );
}

#[test]
fn each_non_recursion_gate_refuses_before_an_inline_event_exists() {
    let mut input = firing_input(TurnDepth::Student);
    input.mode = "chat";
    assert_eq!(
        decide_escalation(&input),
        EscalationDecision::Skip(SkipReason::NotAgentMode)
    );

    let mut input = firing_input(TurnDepth::Student);
    input.enabled = false;
    assert_eq!(
        decide_escalation(&input),
        EscalationDecision::Skip(SkipReason::Disabled)
    );

    let mut input = firing_input(TurnDepth::Student);
    input.teacher_model = "   ";
    assert_eq!(
        decide_escalation(&input),
        EscalationDecision::Skip(SkipReason::NoTeacherModel)
    );

    let mut input = firing_input(TurnDepth::Student);
    input.failure = None;
    assert_eq!(
        decide_escalation(&input),
        EscalationDecision::Skip(SkipReason::NoFailure)
    );
}

#[test]
fn a_json_object_or_empty_list_falls_through_to_extraction() {
    // The critic's finding: Python's fast path requires a non-empty list with
    // usable entries; a JSON object or `[]` goes through llm_call_async.
    let object = json!({"text": "My name is Alice and I live in Oslo"});
    assert!(!json_yields_entries(Some(&object)));
    assert_eq!(
        import_route("memories.json", Some(&object)),
        Some(ImportRoute::LlmExtraction)
    );
    assert_eq!(
        work_for(import_route("memories.json", Some(&object)).unwrap()),
        ImportWork::CallModel
    );

    assert!(!json_yields_entries(Some(&json!([]))));
    assert!(!json_yields_entries(Some(&json!([42, 7]))));
    assert!(!json_yields_entries(None));

    let valid = json!([{"text": "Alice"}, "plain string"]);
    assert!(json_yields_entries(Some(&valid)));
    assert_eq!(
        import_route("memories.json", Some(&valid)),
        Some(ImportRoute::DirectJson)
    );
}
