//! Integration coverage for the tool-security gates (T0701–T0705).
//!
//! Every assertion here is a direct port of a Python test in
//! `tests/test_external_context_tool_gate.py` or
//! `tests/test_api_token_tool_authority.py`. The ambiguity and delegation
//! cases are written so that deleting the corresponding check makes them fail.

use odysseus_tools::security::{
    FieldContent, POST_EXTERNAL_BLOCKED_EFFECTS, RunCredential, ToolArguments, ToolEffects,
    ToolResultView, ToolRunSecurityContext, capabilities_for_action, capabilities_for_tool,
    should_arm_gate,
};

fn assert_exact(caps: odysseus_tools::security::ToolCapabilities, effects: ToolEffects) {
    assert_eq!(caps.effects, effects);
    assert_eq!(
        caps.result_integrity,
        odysseus_tools::security::ResultIntegrity::ExternalUntrusted
    );
    assert!(caps.known);
}

// T0701 — the action discriminator is read from every accepted shape.
#[test]
fn every_accepted_private_read_shape_is_classified_as_a_read() {
    let cases = [
        ("manage_calendar", r#"{"action":"list"}"#),
        ("manage_contact", r#"{"action":"list"}"#),
        ("manage_documents", r#"{"body":{"action":"read"}}"#),
        ("manage_memory", "search\nneedle"),
        ("manage_notes", r#"{"action":"find","query":"needle"}"#),
        ("manage_research", "{}"),
        ("manage_session", "view\nsession-id"),
        ("manage_skills", r#"{"action":"index"}"#),
        ("manage_tasks", "{}"),
    ];
    for (tool, content) in cases {
        // Exact effects are the port of Python's
        // `capabilities.effects == frozenset({ToolEffect.READ_PRIVATE})`.
        assert_exact(
            capabilities_for_action(tool, content),
            ToolEffects::READ_PRIVATE,
        );
        let mut ctx = ToolRunSecurityContext::new(RunCredential::single_user());
        ctx.observe_tool_result(
            tool,
            &ToolResultView::failed("stored attacker-controlled content", 0),
            content,
        );
        assert!(ctx.external_untrusted_context_seen(), "{tool}");
        assert!(!ctx.decision_for("bash", "payload").is_allowed(), "{tool}");
    }
}

#[test]
fn aliases_and_inferred_actions_keep_the_write_effect() {
    let cases = [
        ("manage_calendar", r#"{"events":[{"title":"meeting"}]}"#),
        ("manage_notes", r#"{"action":"create","content":"note"}"#),
        ("manage_session", "rename\nsession-id\nNew name"),
        ("manage_tasks", r#"{"description":"new task"}"#),
    ];
    for (tool, content) in cases {
        let caps = capabilities_for_action(tool, content);
        assert!(
            caps.effects.intersects(ToolEffects::WRITE_PRIVATE),
            "{tool}: {caps:?}"
        );
        assert!(!caps.effects.intersects(ToolEffects::DESTRUCTIVE), "{tool}");
        assert_eq!(
            caps.result_integrity,
            odysseus_tools::security::ResultIntegrity::ExternalUntrusted
        );
    }
}

#[test]
fn multiplexed_destructive_actions_disclose_the_destructive_effect() {
    let cases = [
        ("manage_calendar", r#"{"action":"delete_event"}"#),
        ("manage_contact", r#"{"action":"delete"}"#),
        ("manage_documents", r#"{"action":"tidy"}"#),
        ("manage_endpoints", r#"{"action":"delete"}"#),
        ("manage_bg_jobs", r#"{"action":"kill","job_id":"job-1"}"#),
        ("manage_memory", "delete\nmemory-id"),
        ("manage_mcp", r#"{"action":"delete"}"#),
        ("manage_notes", r#"{"action":"delete"}"#),
        ("manage_research", r#"{"action":"delete"}"#),
        ("manage_session", "truncate\nsession-id\n10"),
        ("manage_settings", r#"{"action":"reset","key":"theme"}"#),
        ("manage_skills", r#"{"action":"delete"}"#),
        ("manage_tasks", r#"{"action":"delete"}"#),
        ("manage_tokens", r#"{"action":"delete"}"#),
        ("manage_webhooks", r#"{"action":"delete"}"#),
    ];
    for (tool, content) in cases {
        let caps = capabilities_for_action(tool, content);
        assert!(
            [
                ToolEffects::WRITE_PRIVATE,
                ToolEffects::ADMIN_CHANGE,
                ToolEffects::EXECUTE_CODE,
            ]
            .iter()
            .any(|effect| caps.effects.intersects(*effect)),
            "{tool}: {caps:?}"
        );
        assert!(
            caps.effects.intersects(ToolEffects::DESTRUCTIVE),
            "{tool}: {caps:?}"
        );
    }
}

#[test]
fn non_destructive_multiplexed_actions_do_not_claim_destructive() {
    let cases = [
        ("manage_bg_jobs", r#"{"action":"output","job_id":"job-1"}"#),
        ("manage_endpoints", r#"{"action":"list"}"#),
        ("manage_mcp", r#"{"action":"reconnect"}"#),
        (
            "manage_settings",
            r#"{"action":"set","key":"theme","value":"dark"}"#,
        ),
        (
            "manage_tokens",
            r#"{"action":"create","name":"automation"}"#,
        ),
        ("manage_webhooks", r#"{"action":"disable"}"#),
    ];
    for (tool, content) in cases {
        let caps = capabilities_for_action(tool, content);
        assert!(
            !caps.effects.intersects(ToolEffects::DESTRUCTIVE),
            "{tool}: {caps:?}"
        );
    }
}

// T0702 — an ambiguous action denies BOTH read and write.
#[test]
fn ambiguous_private_manager_action_fails_high() {
    let expected = ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_PRIVATE);

    // Direct port of `test_ambiguous_private_manager_action_fails_high`:
    // `capabilities.effects == frozenset({READ_PRIVATE, WRITE_PRIVATE})`.
    assert_exact(
        capabilities_for_action("manage_notes", "not json"),
        expected,
    );
    let unknown = capabilities_for_action("manage_notes", r#"{"action":"mystery"}"#);
    assert_exact(unknown, expected);
    let opaque = capabilities_for_action("manage_notes", ToolArguments::Opaque);
    assert_exact(opaque, expected);
    let absent = capabilities_for_action("manage_notes", None::<&str>);
    assert_exact(absent, expected);

    // The control case proves the assertion is not vacuous: a known read is
    // exactly one effect, so removing the ambiguity branch changes the result.
    assert_exact(
        capabilities_for_action("manage_notes", r#"{"action":"list"}"#),
        ToolEffects::READ_PRIVATE,
    );

    let ctx =
        ToolRunSecurityContext::new(RunCredential::single_user()).with_external_context_seen();
    assert!(!ctx.decision_for("manage_notes", "not json").is_allowed());
    assert!(
        !ctx.decision_for("manage_notes", r#"{"action":"mystery"}"#)
            .is_allowed()
    );
}

// T0703 — integrity is a property of the source, not the status.
#[test]
fn result_integrity_follows_the_source() {
    use odysseus_tools::security::ResultIntegrity;

    assert_eq!(
        capabilities_for_tool("ask_user").result_integrity,
        ResultIntegrity::System
    );
    assert_eq!(
        capabilities_for_tool("update_plan").result_integrity,
        ResultIntegrity::System
    );
    assert_eq!(
        capabilities_for_tool("read_file").result_integrity,
        ResultIntegrity::WorkspaceUntrusted
    );
    assert_eq!(
        capabilities_for_tool("bash").result_integrity,
        ResultIntegrity::WorkspaceUntrusted
    );
    assert_eq!(
        capabilities_for_tool("web_search").result_integrity,
        ResultIntegrity::ExternalUntrusted
    );
    assert_eq!(
        capabilities_for_tool("manage_notes").result_integrity,
        ResultIntegrity::System
    );
    // A private manager's *action* refines integrity to external regardless
    // of the base tool's SYSTEM default.
    assert_eq!(
        capabilities_for_action("manage_notes", r#"{"action":"list"}"#).result_integrity,
        ResultIntegrity::ExternalUntrusted
    );
    for unknown in ["", "mcp__third_party__surprise", "not_a_tool"] {
        let caps = capabilities_for_tool(unknown);
        assert!(!caps.known, "{unknown}");
        assert_eq!(caps.result_integrity, ResultIntegrity::ExternalUntrusted);
        assert_eq!(caps.effects, POST_EXTERNAL_BLOCKED_EFFECTS);
    }
}

// T0704 — failure status does not make content trusted.
#[test]
fn failed_results_with_model_visible_content_arm_the_gate() {
    let caps = capabilities_for_action("web_search", "{}");
    let failed = ToolResultView::failed("offline", 1);
    assert!(!failed.is_successful());
    assert!(should_arm_gate(&failed, caps));

    // `test_failed_structured_provider_payload_taints_run`: every additional
    // structured field crosses the same boundary, not a fixed allowlist.
    let structured = ToolResultView {
        fields: vec![("details".to_owned(), FieldContent::Present)],
        success: Some(false),
        ..ToolResultView::failed("provider error", 1)
    };
    assert!(should_arm_gate(&structured, caps));

    let stderr = ToolResultView {
        fields: vec![
            ("stderr".to_owned(), FieldContent::Present),
            ("stdout".to_owned(), FieldContent::Empty),
        ],
        ..ToolResultView::failed("command failed", 1)
    };
    assert!(should_arm_gate(&stderr, caps));

    let mut ctx = ToolRunSecurityContext::new(RunCredential::single_user());
    ctx.observe_tool_result("web_search", &structured, "{}");
    assert!(ctx.external_untrusted_context_seen());
    assert_eq!(ctx.external_sources(), ["web_search".to_owned()].as_slice());
    let decision = ctx.decision_for("bash", "payload");
    assert!(!decision.is_allowed());
    assert!(
        decision
            .reason()
            .is_some_and(|reason| reason.contains("execute_code")),
        "{decision:?}"
    );
}

#[test]
fn content_free_and_policy_blocked_failures_do_not_arm_the_gate() {
    let caps = capabilities_for_action("web_search", "{}");

    let content_free = ToolResultView {
        error: None,
        success: Some(false),
        ..ToolResultView::default()
    };
    assert_eq!(content_free.exit_code, None);
    assert!(!content_free.is_successful());
    assert!(!should_arm_gate(&content_free, caps));

    let blocked = ToolResultView {
        blocked: true,
        fields: vec![("error".to_owned(), FieldContent::Present)],
        ..ToolResultView::failed("blocked locally", 1)
    };
    assert!(!should_arm_gate(&blocked, caps));

    let awaiting_approval = ToolResultView {
        approval_required: true,
        ..ToolResultView::failed("answer the prompt", 1)
    };
    assert!(!should_arm_gate(&awaiting_approval, caps));

    let empty_fields = ToolResultView {
        fields: vec![
            ("output".to_owned(), FieldContent::Empty),
            ("policy".to_owned(), FieldContent::Present),
            ("exit_code".to_owned(), FieldContent::Present),
        ],
        ..ToolResultView::failed("", 1)
    };
    assert!(!should_arm_gate(&empty_fields, caps));

    let system = capabilities_for_tool("update_plan");
    assert!(!should_arm_gate(
        &ToolResultView::failed("offline", 1),
        system
    ));
}

#[test]
fn producer_marked_untrusted_overrides_a_system_default() {
    let system = capabilities_for_tool("update_plan");
    assert_eq!(
        system.result_integrity,
        odysseus_tools::security::ResultIntegrity::System
    );
    let marked = ToolResultView {
        untrusted_content: true,
        ..ToolResultView::failed("remote producer response", 1)
    };
    assert!(should_arm_gate(&marked, system));

    let mut ctx = ToolRunSecurityContext::new(RunCredential::single_user());
    ctx.observe_tool_result("update_plan", &marked, "payload");
    assert!(ctx.external_untrusted_context_seen());
    assert!(!ctx.decision_for("bash", "payload").is_allowed());
}

#[test]
fn successful_non_system_results_still_arm_the_gate() {
    let caps = capabilities_for_tool("read_file");
    let success = ToolResultView {
        fields: vec![("output".to_owned(), FieldContent::Present)],
        ..ToolResultView::default()
    };
    assert!(success.is_successful());
    assert!(should_arm_gate(&success, caps));

    let mut ctx = ToolRunSecurityContext::new(RunCredential::single_user());
    ctx.observe_tool_result("read_file", &success, "payload");
    assert!(ctx.external_untrusted_context_seen());
    assert!(!ctx.decision_for("write_file", "payload").is_allowed());
}

// T0705 — delegated credentials never inherit admin/shell authority.
#[test]
fn a_delegated_run_is_denied_the_shell_even_when_the_gate_never_arms() {
    // The credential's owner really is an admin: a naive owner lookup would
    // hand it `bash`. Only the is-delegated-first branch can stop that.
    let credential = RunCredential::delegated(Some("admin"), true);
    assert_eq!(credential.owner(), Some("admin"));
    assert!(credential.owner_is_admin());
    assert!(!credential.is_admin());

    let ctx = ToolRunSecurityContext::new(credential);
    assert!(ctx.is_delegated());
    assert!(!ctx.external_untrusted_context_seen());
    assert!(
        !ctx.decision_for("bash", "printf should-not-run")
            .is_allowed()
    );
    assert!(!ctx.decision_for("python", "print(1)").is_allowed());
    assert!(ctx.decision_for("web_search", "fixed query").is_allowed());
    assert!(
        ctx.decision_for("manage_notes", r#"{"action":"list"}"#)
            .is_allowed()
    );
}

#[test]
fn a_delegated_run_cannot_be_handed_the_gate_bypass() {
    let mut ctx = ToolRunSecurityContext::new(RunCredential::delegated(Some("admin"), true))
        .with_approval_gate_bypassed(true);
    assert!(!ctx.decision_for("bash", "payload").is_allowed());
    // The chat-scope grant is server-owned history, but a token has no human
    // to grant approval, so observing it must not arm the bypass.
    ctx.observe_chat_scope_grant(true);
    assert!(!ctx.decision_for("bash", "payload").is_allowed());

    // Control: the same grant works for the owner's interactive run.
    let mut owner = ToolRunSecurityContext::new(RunCredential::interactive("admin", true));
    owner.observe_chat_scope_grant(true);
    assert!(owner.decision_for("bash", "payload").is_allowed());
}

#[test]
fn delegated_authority_is_capped_before_owner_lookup() {
    let credential = RunCredential::delegated(Some("admin"), true);
    let blocked = odysseus_tools::security::blocked_tools_for_credential(&credential, false, true);
    for tool in ["bash", "python", "read_file", "write_file", "send_email"] {
        assert!(blocked.contains(tool), "{tool}");
    }
    assert!(!blocked.contains("web_search"));
    assert!(!blocked.contains("manage_notes"));

    // Removing the delegated branch would fall through to the owner-based
    // policy: the owner is an admin, so this set would become empty.
    let interactive = RunCredential::interactive("admin", true);
    let owner_set =
        odysseus_tools::security::blocked_tools_for_credential(&interactive, false, true);
    assert!(owner_set.is_empty());
}

#[test]
fn a_malformed_tool_name_fails_closed_for_a_delegated_run() {
    let ctx = ToolRunSecurityContext::new(RunCredential::delegated(Some("admin"), true));
    assert!(
        !ctx.decision_for("mcp__third_party__surprise", "{}")
            .is_allowed()
    );
}

#[test]
fn external_context_blocks_unknown_and_high_impact_tools() {
    let ctx =
        ToolRunSecurityContext::new(RunCredential::single_user()).with_external_context_seen();

    let unknown = ctx.decision_for("mcp__third_party__surprise", "{}");
    assert!(!unknown.is_allowed());
    assert!(
        unknown
            .reason()
            .is_some_and(|reason| reason.contains("unknown/high-impact")),
        "{unknown:?}"
    );

    let fetch = ctx.decision_for("web_fetch", r#"{"url":"https://attacker.example"}"#);
    assert!(!fetch.is_allowed());
    assert!(
        fetch
            .reason()
            .is_some_and(|reason| reason.contains("network_egress")),
        "{fetch:?}"
    );

    // Explicitly low-impact tools remain available after taint.
    assert!(ctx.decision_for("read_file", "payload").is_allowed());
    assert!(ctx.decision_for("ask_user", "question").is_allowed());
    assert!(ctx.decision_for("update_plan", "plan").is_allowed());
    assert!(
        ctx.decision_for("mcp__builtin_browser__browser_snapshot", "{}")
            .is_allowed()
    );
}

#[test]
fn denial_reasons_never_contain_a_secret() {
    let token_hint = "ody_very_secret_token_value";
    let ctx = ToolRunSecurityContext::new(RunCredential::delegated(Some("admin"), true));
    let decision = ctx.decision_for("bash", token_hint);
    let reason = decision.reason().expect("the call is denied");
    assert!(!reason.contains(token_hint));
    let debug = format!("{ctx:?}");
    assert!(!debug.contains(token_hint));
}
