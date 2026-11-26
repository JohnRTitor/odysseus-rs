//! Behavioural tests for the phase-15/21/23 pure decisions in
//! `odysseus_services::email_more`.
//!
//! The tables are pinned against the Python sources rather than against the
//! implementation itself: a stub that returned an empty route list, a default
//! owner gate, or a permissive tool handler fails these assertions.

use {
    odysseus_services::email_more::{
        CALENDAR_PREFIX, CALENDAR_ROUTES, CLAUDE_EMAIL_COMMANDS, EMAIL_PREFIX, EMAIL_ROUTES,
        EMAIL_TOOL_MCP_PREFIX, MailIo, OwnerGate, RegistrationState, TOOL_REGISTRATION_PLANS,
        ToolHandler, URGENCY_STORAGE, UrgencyStorage, best_effort_writeback_required,
        calendar_guards, claude_email_command, email_needs_spawn_blocking, email_owner_gate,
        email_route, hardened_dav_required, is_planned_tool, prune_plan_required,
        tool_registration_plan, urgency_owner_slug, urgency_state_default, urgency_state_filename,
        urgency_state_payload,
    },
    std::collections::BTreeSet,
};

#[test]
fn urgency_state_filename_is_per_owner_and_never_the_sidecar() {
    assert_eq!(URGENCY_STORAGE, UrgencyStorage::PerOwnerJsonFile);
    let names: BTreeSet<_> = ["alice", "bob", "team@example.com"]
        .iter()
        .map(|owner| urgency_state_filename(Some(owner)))
        .collect();
    assert_eq!(names.len(), 3);
    assert_eq!(
        urgency_state_filename(Some("a/b")),
        "email_urgency_state_a_b.json"
    );
    assert_eq!(urgency_owner_slug("A-1.b_2@c"), "A-1.b_2@c");
    assert_eq!(
        urgency_state_filename(None),
        "email_urgency_state_default.json".to_owned()
    );
}

#[test]
fn urgency_payload_preserves_ui_fields_and_drops_only_notified_uids() {
    let raw = r#"{"total_unread":12,"total_urgent":4,"max_score":3,"per_uid":{"42":3},"notified_uids":["42"]}"#;
    let payload = urgency_state_payload(Some(raw));
    assert_eq!(payload["total_unread"], 12);
    assert_eq!(payload["total_urgent"], 4);
    assert_eq!(payload["max_score"], 3);
    assert_eq!(payload["per_uid"]["42"], 3);
    assert!(payload.get("notified_uids").is_none());
    assert_eq!(
        urgency_state_payload(Some("{invalid")),
        urgency_state_default()
    );
}

#[test]
fn claude_email_plugin_exposes_three_commands_not_five() {
    assert_eq!(CLAUDE_EMAIL_COMMANDS.len(), 3);
    assert_eq!(CLAUDE_EMAIL_COMMANDS, ["list", "read", "draft-doc"]);
    let paths: Vec<_> = ["list", "read", "draft-doc"]
        .iter()
        .map(|command| claude_email_command(command, &["x"]).map(|call| call.path))
        .collect();
    assert_eq!(
        paths,
        [
            Some("/api/codex/emails?folder=INBOX&limit=x&offset=0&filter=all".to_owned()),
            Some("/api/codex/emails/x".to_owned()),
            Some("/api/codex/emails/draft-document".to_owned()),
        ]
    );
    assert!(claude_email_command("send", &["x"]).is_none());
}

#[test]
fn calendar_contract_has_exactly_the_19_python_routes() {
    let expected = [
        ("GET", "/config"),
        ("POST", "/config"),
        ("GET", "/config/accounts"),
        ("POST", "/config/accounts"),
        ("PUT", "/config/accounts/{account_id}"),
        ("DELETE", "/config/accounts/{account_id}"),
        ("POST", "/test"),
        ("POST", "/sync"),
        ("DELETE", "/calendars/{cal_id}"),
        ("GET", "/calendars"),
        ("GET", "/events"),
        ("POST", "/events"),
        ("PUT", "/events/{uid}"),
        ("DELETE", "/events/{uid}"),
        ("POST", "/calendars"),
        ("PUT", "/calendars/{cal_id}"),
        ("POST", "/import"),
        ("GET", "/export/{cal_id}"),
        ("POST", "/quick-parse"),
    ];
    assert_eq!(CALENDAR_PREFIX, "/api/calendar");
    assert_eq!(CALENDAR_ROUTES.len(), expected.len());
    for (route, (method, path)) in CALENDAR_ROUTES.iter().zip(expected) {
        assert_eq!(route.method().as_str(), method, "{path}");
        assert_eq!(route.path(), path);
        assert_eq!(route.owner_gate(), OwnerGate::RequireUser, "{path}");
    }
}

#[test]
fn email_contract_has_exactly_the_57_python_routes() {
    let expected = [
        ("GET", "/list"),
        ("GET", "/unread-state"),
        ("POST", "/{uid}/unflag-spam"),
        ("GET", "/unsubscribe/scan"),
        ("POST", "/unsubscribe/execute"),
        ("POST", "/unsubscribe/cleanup"),
        ("GET", "/contacts"),
        ("GET", "/search"),
        ("GET", "/read/{uid}"),
        ("GET", "/attachments/{uid}"),
        ("GET", "/attachment/{uid}/{index}"),
        ("GET", "/attachments-download/{uid}"),
        ("GET", "/inline-image/{uid}"),
        ("POST", "/attachment-as-doc/{uid}/{index}"),
        ("POST", "/attachment-path/{uid}/{index}"),
        ("POST", "/mark-unread/{uid}"),
        ("POST", "/flag/{uid}"),
        ("POST", "/mark-read/{uid}"),
        ("POST", "/archive/{uid}"),
        ("DELETE", "/delete/{uid}"),
        ("DELETE", "/delete-permanent/{uid}"),
        ("DELETE", "/odysseus/reminders"),
        ("POST", "/move/{uid}"),
        ("GET", "/folders"),
        ("POST", "/mark-answered/{uid}"),
        ("POST", "/clear-answered/{uid}"),
        ("POST", "/compose-upload"),
        ("POST", "/compose-from-odysseus"),
        ("POST", "/compose-from-odysseus-zip"),
        ("POST", "/compose-from-attachment/{uid}/{index}"),
        ("DELETE", "/compose-upload/{token}"),
        ("POST", "/schedule"),
        ("GET", "/scheduled"),
        ("DELETE", "/scheduled/{sid}"),
        ("GET", "/pending"),
        ("POST", "/pending/{sid}/approve"),
        ("DELETE", "/pending/{sid}"),
        ("GET", "/resolve-contact"),
        ("POST", "/send"),
        ("POST", "/draft"),
        ("POST", "/extract-style"),
        ("POST", "/summarize"),
        ("POST", "/translate"),
        ("POST", "/ai-reply"),
        ("GET", "/style"),
        ("PUT", "/style"),
        ("GET", "/config"),
        ("PUT", "/config"),
        ("GET", "/urgency-state"),
        ("GET", "/accounts"),
        ("POST", "/accounts"),
        ("PUT", "/accounts/{account_id}"),
        ("DELETE", "/accounts/{account_id}"),
        ("POST", "/accounts/test"),
        ("POST", "/accounts/{account_id}/set-default"),
        ("GET", "/oauth/google/authorize"),
        ("GET", "/oauth/google/callback"),
    ];
    assert_eq!(EMAIL_PREFIX, "/api/email");
    assert_eq!(EMAIL_ROUTES.len(), expected.len());
    for (route, (method, path)) in EMAIL_ROUTES.iter().zip(expected) {
        assert_eq!(route.method().as_str(), method, "{path}");
        assert_eq!(route.path(), path);
    }
}

#[test]
fn owner_gates_are_not_defaulted_for_key_email_routes() {
    use odysseus_services::email_more::HttpMethod;

    assert_eq!(
        email_owner_gate(HttpMethod::Get, "/list"),
        Some(OwnerGate::RequireOwner)
    );
    assert_eq!(
        email_owner_gate(HttpMethod::Post, "/send"),
        Some(OwnerGate::RequireOwner)
    );
    assert_eq!(
        email_owner_gate(HttpMethod::Get, "/urgency-state"),
        Some(OwnerGate::RequireUser)
    );
    assert_eq!(
        email_owner_gate(HttpMethod::Get, "/oauth/google/callback"),
        Some(OwnerGate::SignedState)
    );
    assert_eq!(email_owner_gate(HttpMethod::Get, "/send"), None);
    assert_eq!(email_owner_gate(HttpMethod::Get, "/unknown"), None);
    assert!(email_route(HttpMethod::Post, "/list").is_none());
}

#[test]
fn blocking_protocol_boundaries_are_pinned() {
    use odysseus_services::email_more::HttpMethod;

    let offloaded: Vec<_> = EMAIL_ROUTES
        .iter()
        .filter(|route| route.mail_io().needs_spawn_blocking())
        .map(|route| (route.method().as_str(), route.path()))
        .collect();
    assert!(offloaded.contains(&("GET", "/list")));
    assert!(offloaded.contains(&("POST", "/send")));
    assert!(offloaded.contains(&("POST", "/pending/{sid}/approve")));
    assert!(!offloaded.contains(&("GET", "/urgency-state")));
    assert!(!offloaded.contains(&("POST", "/compose-upload")));
    assert!(offloaded.len() > 20, "the IMAP/SMTP surface is broad");
    assert!(MailIo::Imap.needs_spawn_blocking());
    assert!(email_needs_spawn_blocking(HttpMethod::Get, "/list"));
}

#[test]
fn calendar_guards_are_attached_only_to_remote_routes() {
    use odysseus_services::email_more::HttpMethod;

    assert!(prune_plan_required(HttpMethod::Post, "/sync"));
    assert!(!prune_plan_required(HttpMethod::Post, "/events"));
    assert!(hardened_dav_required(HttpMethod::Post, "/test"));
    assert!(hardened_dav_required(HttpMethod::Put, "/events/{uid}"));
    assert!(!hardened_dav_required(HttpMethod::Get, "/events"));
    assert!(best_effort_writeback_required(
        HttpMethod::Delete,
        "/events/{uid}"
    ));
    assert!(!best_effort_writeback_required(HttpMethod::Get, "/config"));
    assert_eq!(calendar_guards(HttpMethod::Post, "/sync").len(), 3);
}

#[test]
fn all_builtin_tools_plan_a_handler_and_fail_closed_on_unknown() {
    assert_eq!(TOOL_REGISTRATION_PLANS.len(), 17);
    let email_count = TOOL_REGISTRATION_PLANS
        .iter()
        .filter(|plan| plan.name != "manage_calendar")
        .count();
    assert_eq!(email_count, 16);
    for plan in TOOL_REGISTRATION_PLANS {
        assert_eq!(
            tool_registration_plan(plan.name).map(|found| found.handler),
            Some(plan.handler)
        );
        assert!(
            matches!(plan.state, RegistrationState::Disabled { .. }),
            "{} must stay disabled until its backend exists",
            plan.name
        );
    }
    assert_eq!(
        tool_registration_plan(&format!("{EMAIL_TOOL_MCP_PREFIX}bulk_email"))
            .map(|plan| plan.handler),
        Some(ToolHandler::BulkEmail)
    );
    assert_eq!(
        tool_registration_plan("manage_calendar").map(|plan| plan.handler),
        Some(ToolHandler::ManageCalendar)
    );
    assert!(tool_registration_plan("run_shell").is_none());
    assert!(is_planned_tool("mcp__email__send_email"));
    assert!(!is_planned_tool("mcp__other__send_email"));
}
