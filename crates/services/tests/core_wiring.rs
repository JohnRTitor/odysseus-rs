//! Mutation-verify tests for the Phase 24 core-wiring decision layer.
//!
//! Each test pins a decision that would regress if it were replaced by a
//! stub: a failing transport silently "succeeding", a missing route, a
//! dropped persistence key, an L2 vector metric, an owner mismatch answering
//! 403, a housekeeping default flipped from event to cron, a path traversal
//! admitted, or an audit behaviour quietly deleted from the register.
//!
//! No test touches a clock, a socket, a process or the filesystem.

use std::collections::BTreeSet;

use odysseus_services::core_wiring::{
    AI_UPSCALE_PATH, AUDIT_FEATURES, AUDIT_ITEM_CODES, AUDIT_ITEM_OVERRIDES,
};

#[test]
fn t4300_production_outbound_installs_http_and_a_wired_call_context() {
    use odysseus_services::core_wiring::{
        CallBackoff, OutboundTransport, context_is_wired, legacy_call_context,
        production_call_context, production_outbound_transport, transport_is_usable,
    };

    // The provider seam is real, but the Outbound seam must be too.
    assert_eq!(production_outbound_transport(), OutboundTransport::Http);
    assert!(transport_is_usable(production_outbound_transport()));
    assert!(!transport_is_usable(OutboundTransport::Unavailable));

    let context = production_call_context();
    assert!(
        context.cooldown,
        "cooldown must be attached to the chat call"
    );
    assert!(
        context.cache,
        "response cache must be attached to the chat call"
    );
    assert_eq!(context.backoff, CallBackoff::Thread);
    assert!(context_is_wired(context));

    let legacy = legacy_call_context();
    assert!(!legacy.cooldown && !legacy.cache);
    assert!(
        !context_is_wired(legacy),
        "CallContext::default() is not wired"
    );
}

#[test]
fn t4301_chat_route_contracts_and_sse_framing_are_exact() {
    use odysseus_services::core_wiring::{
        CHAT_ROUTE_CONTRACTS, ChatRouteKind, REWRITE_PATH_ALIAS, RouteMethod, SseFrameKind,
        chat_route, resume_stop_requires_explicit_id, sse_frame,
    };

    assert_eq!(CHAT_ROUTE_CONTRACTS.len(), 5);
    let kinds: Vec<ChatRouteKind> = CHAT_ROUTE_CONTRACTS
        .iter()
        .map(|route| route.kind)
        .collect();
    assert_eq!(
        kinds,
        vec![
            ChatRouteKind::Stream,
            ChatRouteKind::Resume,
            ChatRouteKind::Stop,
            ChatRouteKind::Status,
            ChatRouteKind::Rewrite,
        ]
    );

    let stream = chat_route("/api/chat/stream").expect("stream route");
    assert_eq!(stream.method, RouteMethod::Post);
    assert!(stream.sse);
    assert!(!stream.explicit_id);

    for path in [
        "/api/chat/resume/{session_id}",
        "/api/chat/stop/{session_id}",
        "/api/chat/stream_status/{session_id}",
    ] {
        let route = chat_route(path).expect("route with an explicit id must be present");
        assert!(route.explicit_id, "{path} must carry an explicit id");
    }
    assert!(chat_route("/api/nowhere").is_none());
    assert!(
        resume_stop_requires_explicit_id(),
        "no fall-back to newest run"
    );
    assert_eq!(REWRITE_PATH_ALIAS, "/api/rewrite");

    assert_eq!(sse_frame(SseFrameKind::Done, ""), "data: [DONE]\n\n");
    assert_eq!(
        sse_frame(SseFrameKind::Payload, "{\"a\":1}"),
        "data: {\"a\":1}\n\n"
    );
    assert_eq!(
        sse_frame(SseFrameKind::Error, "boom"),
        "event: error\ndata: boom\n\n"
    );
    assert_eq!(
        sse_frame(SseFrameKind::Named("skill_saved"), "{}"),
        "event: skill_saved\ndata: {}\n\n"
    );
}

#[test]
fn t4302_native_tool_registration_is_positive_and_duplicates_detected() {
    use odysseus_services::core_wiring::{
        NATIVE_TOOL_BINDINGS, RegistrationOutcome, native_binding, plan_native_registrations,
        registration_outcome,
    };

    assert_eq!(NATIVE_TOOL_BINDINGS.len(), 5);
    let names: BTreeSet<&str> = NATIVE_TOOL_BINDINGS
        .iter()
        .map(|binding| binding.tool_name)
        .collect();
    assert_eq!(names.len(), 5, "tool names must be unique");
    assert!(NATIVE_TOOL_BINDINGS.iter().all(|b| !b.handler.is_empty()));
    assert!(native_binding("image_gen").is_none(), "no backend, no tool");
    assert_eq!(
        native_binding("filesystem").map(|b| b.tool_name),
        Some("read_file")
    );

    let ids: Vec<&str> = NATIVE_TOOL_BINDINGS.iter().map(|b| b.server_id).collect();
    let plan = plan_native_registrations(&ids);
    assert_eq!(plan.registered.len(), 5);
    assert_eq!(plan.duplicates, Vec::<&str>::new());

    let mut ids_with_duplicate = ids.clone();
    ids_with_duplicate.push("bash");
    let plan = plan_native_registrations(&ids_with_duplicate);
    assert_eq!(plan.registered.len(), 5);
    assert_eq!(plan.duplicates, vec!["bash"]);

    let occupied: BTreeSet<&'static str> = ["bash"].into_iter().collect();
    assert_eq!(
        registration_outcome(&occupied, "bash"),
        RegistrationOutcome::Duplicate
    );
    assert_eq!(
        registration_outcome(&occupied, "web_fetch"),
        RegistrationOutcome::Registered
    );
}

#[test]
fn t4303_every_app_py_page_path_is_closed_and_boot_loader_stops_on_hydration() {
    use odysseus_services::core_wiring::{
        BootLoaderAction, LoginRouteOutcome, PAGE_ROUTES, PageKind, boot_loader_action,
        login_route_outcome, page_route,
    };

    assert_eq!(PAGE_ROUTES.len(), 12);
    for route in PAGE_ROUTES {
        assert_eq!(
            page_route(route.path).map(|found| found.kind),
            Some(route.kind),
            "deep link {} fell through to 404",
            route.path
        );
    }
    assert!(page_route("/login").is_some(), "login must not 404");
    assert_eq!(page_route("/login").map(|r| r.kind), Some(PageKind::Login));
    assert_eq!(
        page_route("/backgrounds").map(|r| r.kind),
        Some(PageKind::StaticHtml)
    );
    assert_eq!(
        page_route("/api/version").map(|r| r.kind),
        Some(PageKind::Json)
    );
    assert!(page_route("/totally-unknown").is_none());

    assert_eq!(login_route_outcome(true), LoginRouteOutcome::ServeLogin);
    assert_eq!(login_route_outcome(false), LoginRouteOutcome::RedirectRoot);

    assert_eq!(
        boot_loader_action(false, true),
        BootLoaderAction::KeepWaiting
    );
    assert_eq!(
        boot_loader_action(true, true),
        BootLoaderAction::StopAndRemove
    );
    assert_eq!(boot_loader_action(true, false), BootLoaderAction::MakeInert);
}

#[test]
fn t4304_widget_order_and_twelve_persistence_keys_are_pinned() {
    use odysseus_services::core_wiring::{
        PERSISTENCE_KEYS, PREFETCH_PERSISTENCE_KEYS, WIDGET_WIRE_ORDER, is_pinned_persistence_key,
        storage_write_is_best_effort, widget_position,
    };

    assert_eq!(
        WIDGET_WIRE_ORDER,
        ["F003", "F007", "F006", "F004", "F008", "F009", "F005"]
    );
    for (index, id) in WIDGET_WIRE_ORDER.iter().enumerate() {
        assert_eq!(widget_position(id), Some(index));
    }
    assert!(widget_position("F000").is_none());

    assert_eq!(PERSISTENCE_KEYS.len(), 12);
    assert_eq!(PREFETCH_PERSISTENCE_KEYS.len(), 2);
    for key in [
        "sidebar-side",
        "odysseus-auth-user",
        "odysseus-last-user",
        "odysseus-default-chat-cache",
        "odysseus-custom-themes",
        "odysseus.mobileDockState.v1",
        "odysseus-modal-remembered-dock-<id>",
        "odysseus-edge-dock-width:<side>:<id>",
        "odysseus-email-doc-split-width",
        "odysseus-settings-sidebar-width",
        "odysseus-settings-sidebar-collapsed",
    ] {
        assert!(PERSISTENCE_KEYS.contains(&key), "dropped key {key}");
        assert!(is_pinned_persistence_key(key));
    }
    for key in PREFETCH_PERSISTENCE_KEYS {
        assert!(is_pinned_persistence_key(key));
    }
    assert!(!is_pinned_persistence_key("some-unrelated-key"));
    assert!(
        storage_write_is_best_effort(),
        "storage writes must not panic"
    );
}

#[test]
fn t4305_resource_routes_four_proxies_and_404_not_403() {
    use odysseus_services::core_wiring::{
        LIVE_IMAGE_PROXY_ENDPOINTS, RESOURCE_ROUTES, ResourceFamily, owner_mismatch_status,
        proxy_target_admitted,
    };

    assert_eq!(RESOURCE_ROUTES.len(), 12);
    for family in [
        ResourceFamily::Document,
        ResourceFamily::Upload,
        ResourceFamily::Gallery,
    ] {
        assert!(
            RESOURCE_ROUTES.iter().any(|route| route.family == family),
            "missing route family {family:?}"
        );
    }

    assert_eq!(LIVE_IMAGE_PROXY_ENDPOINTS.len(), 4);
    assert!(
        LIVE_IMAGE_PROXY_ENDPOINTS.contains(&AI_UPSCALE_PATH),
        "G1 ai-upscale dropped"
    );
    for path in [
        "/api/gallery/style-transfer",
        "/api/image/inpaint",
        "/api/image/harmonize",
    ] {
        assert!(LIVE_IMAGE_PROXY_ENDPOINTS.contains(&path));
    }
    assert_eq!(
        owner_mismatch_status(),
        odysseus_services::core_wiring::OwnerMismatchStatus::NotFound
    );
    assert!(proxy_target_admitted(true, true, true));
    assert!(
        !proxy_target_admitted(true, true, false),
        "disabled endpoint admitted"
    );
    assert!(
        !proxy_target_admitted(true, false, true),
        "invisible endpoint admitted"
    );
    assert!(
        !proxy_target_admitted(false, true, true),
        "unregistered endpoint admitted"
    );
}

#[test]
fn t4306_memory_wiring_pins_cosine_effective_user_migration_and_replay() {
    use odysseus_services::core_wiring::{
        MEMORY_ROUTE_PATHS, OwnerSource, VECTOR_MIGRATION_NAME, VECTOR_REPLAY_FIXTURE,
        VectorMetric, VectorMetricDecision, memory_owner_source, memory_wiring_decision,
        validate_vector_metric,
    };

    let decision = memory_wiring_decision();
    assert!(decision.migrate_vectors);
    assert_eq!(decision.owner_source, OwnerSource::EffectiveUser);
    assert_eq!(decision.metric, VectorMetric::Cosine);
    assert!(decision.replay_golden_set);
    assert_eq!(memory_owner_source(), OwnerSource::EffectiveUser);
    assert_ne!(memory_owner_source(), OwnerSource::ApiLiteral);
    assert_eq!(
        validate_vector_metric(VectorMetric::Cosine),
        VectorMetricDecision::Accept
    );
    assert_eq!(
        validate_vector_metric(VectorMetric::L2),
        VectorMetricDecision::RefuseL2
    );

    assert_eq!(MEMORY_ROUTE_PATHS.len(), 6);
    assert!(MEMORY_ROUTE_PATHS.contains(&"/api/rag/search"));
    assert!(MEMORY_ROUTE_PATHS.contains(&"/api/skills/save"));
    assert_eq!(VECTOR_MIGRATION_NAME, "migrate_vectors");
    assert_eq!(
        VECTOR_REPLAY_FIXTURE,
        "docs/baseline/vector_golden_set.json"
    );
}

#[test]
fn t4307_housekeeping_is_five_event_plus_six_cron_defaults() {
    use odysseus_services::core_wiring::{
        CRON_DEFAULTS, EVENT_BUS_EVENTS, EVENT_TRIGGERED_DEFAULTS, HOUSEKEEPING_DEFAULT_COUNT,
        RETIRED_HOUSEKEEPING_ACTIONS, TriggerKind, housekeeping_default,
    };

    assert_eq!(EVENT_TRIGGERED_DEFAULTS.len(), 5);
    assert_eq!(CRON_DEFAULTS.len(), 6);
    assert_eq!(
        EVENT_TRIGGERED_DEFAULTS.len() + CRON_DEFAULTS.len(),
        HOUSEKEEPING_DEFAULT_COUNT
    );
    assert_eq!(HOUSEKEEPING_DEFAULT_COUNT, 11, "stale count said 12");

    assert_eq!(
        EVENT_TRIGGERED_DEFAULTS
            .iter()
            .map(|d| d.action)
            .collect::<Vec<_>>(),
        vec![
            "tidy_sessions",
            "tidy_documents",
            "consolidate_memory",
            "tidy_research",
            "audit_skills",
        ]
    );
    assert!(
        EVENT_TRIGGERED_DEFAULTS
            .iter()
            .all(|d| d.trigger == TriggerKind::Event)
    );
    assert!(
        EVENT_TRIGGERED_DEFAULTS
            .iter()
            .all(|d| d.trigger_count == 5)
    );
    assert!(!EVENT_TRIGGERED_DEFAULTS.iter().any(|d| d.ship_paused));

    assert_eq!(
        CRON_DEFAULTS.iter().map(|d| d.action).collect::<Vec<_>>(),
        vec![
            "summarize_emails",
            "draft_email_replies",
            "email_auto_translate",
            "extract_email_events",
            "classify_events",
            "check_email_urgency",
        ]
    );
    assert!(CRON_DEFAULTS.iter().all(|d| d.trigger == TriggerKind::Cron));
    assert!(
        CRON_DEFAULTS.iter().all(|d| d.ship_paused),
        "all cron defaults ship paused"
    );
    let cron_expressions: BTreeSet<&str> = CRON_DEFAULTS.iter().map(|d| d.trigger_detail).collect();
    assert_eq!(
        cron_expressions,
        ["0 */1 * * *", "0 */2 * * *", "0 * * * *", "0 6,18 * * *"]
            .into_iter()
            .collect()
    );

    assert_eq!(EVENT_BUS_EVENTS.len(), 5);
    for default in EVENT_TRIGGERED_DEFAULTS {
        assert!(EVENT_BUS_EVENTS.contains(&default.trigger_detail));
    }
    assert!(RETIRED_HOUSEKEEPING_ACTIONS.contains(&"tidy_calendar"));
    assert!(housekeeping_default("audit_skills").is_some());
    assert!(housekeeping_default("classify_events").is_some());
    assert!(housekeeping_default("tidy_email_inbox").is_none());
}

#[test]
fn t4308_calendar_email_guards_sidecar_tables_and_prune_plan() {
    use odysseus_services::core_wiring::{
        BlockingOperation, PrunePlan, SIDECAR_TABLES, WritebackOutcome, caldav_prune_plan,
        must_spawn_blocking, require_owner_on_calendar_email, writeback_outcome,
    };

    assert_eq!(SIDECAR_TABLES.len(), 14);
    let tables: BTreeSet<&str> = SIDECAR_TABLES.iter().copied().collect();
    assert!(tables.contains("email_away_replies"));
    assert!(
        !tables.contains("email_accounts"),
        "app.db table double-counted"
    );

    for op in [
        BlockingOperation::SmtpSend,
        BlockingOperation::ImapRead,
        BlockingOperation::MimeParse,
        BlockingOperation::CalDavSync,
    ] {
        assert!(
            must_spawn_blocking(op),
            "{op:?} must leave the async runtime"
        );
    }

    assert_eq!(caldav_prune_plan(true, false), PrunePlan::Prune);
    assert_eq!(caldav_prune_plan(false, false), PrunePlan::Skip);
    assert_eq!(caldav_prune_plan(false, true), PrunePlan::SkipRedirect);
    assert_eq!(writeback_outcome(false), WritebackOutcome::Applied);
    assert_eq!(writeback_outcome(true), WritebackOutcome::Ignored);
    assert!(require_owner_on_calendar_email());
}

#[test]
fn t4309_integration_route_counts_and_pinned_connect() {
    use odysseus_services::core_wiring::{
        CLAUDE_PLUGIN_PATH, INTEGRATION_ROUTE_FAMILIES, INTEGRATION_ROUTE_TOTAL,
        PinnedTransportDecision, pinned_transport_decision,
    };

    assert_eq!(INTEGRATION_ROUTE_FAMILIES.len(), 6);
    let counts: Vec<(String, usize)> = INTEGRATION_ROUTE_FAMILIES
        .iter()
        .map(|family| (family.name.to_owned(), family.count))
        .collect();
    assert_eq!(
        counts,
        vec![
            ("webhooks".to_owned(), 5),
            ("v1_chat".to_owned(), 1),
            ("mcp".to_owned(), 11),
            ("companion".to_owned(), 5),
            ("codex".to_owned(), 28),
            ("claude_plugin_zip".to_owned(), 1),
        ]
    );
    assert_eq!(
        INTEGRATION_ROUTE_FAMILIES
            .iter()
            .map(|f| f.count)
            .sum::<usize>(),
        INTEGRATION_ROUTE_TOTAL
    );
    assert_eq!(INTEGRATION_ROUTE_TOTAL, 51);
    assert_eq!(CLAUDE_PLUGIN_PATH, "/api/claude/plugin.zip");

    assert_eq!(
        pinned_transport_decision(true, true),
        PinnedTransportDecision::Install
    );
    assert_eq!(
        pinned_transport_decision(false, true),
        PinnedTransportDecision::Refuse
    );
    assert_eq!(
        pinned_transport_decision(true, false),
        PinnedTransportDecision::Refuse
    );
}

#[test]
fn t4310_oauth_paths_are_confined_and_companion_hosts_follow_the_grammar() {
    use odysseus_services::core_wiring::{
        CompanionHostKind, CompanionUrlError, MCP_OAUTH_BASE_TOKEN, OAUTH_PATH_FIELDS,
        classify_companion_host, confine_oauth_path, parse_companion_base_url,
        valid_companion_client_host,
    };

    assert_eq!(OAUTH_PATH_FIELDS, ["keys_file", "token_file"]);
    assert_eq!(confine_oauth_path("").expect("empty path is allowed"), "");
    assert_eq!(
        confine_oauth_path("keys.json").expect("relative path"),
        format!("{MCP_OAUTH_BASE_TOKEN}/keys.json")
    );
    assert_eq!(
        confine_oauth_path("a/../token.json").expect("normalized path"),
        format!("{MCP_OAUTH_BASE_TOKEN}/token.json")
    );
    assert!(confine_oauth_path("../secret.json").is_err());
    assert!(confine_oauth_path("/etc/passwd").is_err());
    assert!(confine_oauth_path("~/keys.json").is_err());
    assert!(confine_oauth_path("a%2Fb").is_err());

    assert_eq!(
        classify_companion_host("192.168.1.10"),
        CompanionHostKind::Ipv4Lan
    );
    assert_eq!(
        classify_companion_host("myhost"),
        CompanionHostKind::SingleLabel
    );
    assert_eq!(
        classify_companion_host("phone.local"),
        CompanionHostKind::LocalDomain
    );
    assert_eq!(
        classify_companion_host("8.8.8.8"),
        CompanionHostKind::Invalid
    );
    assert_eq!(
        classify_companion_host("134744072"),
        CompanionHostKind::Invalid
    );
    assert_eq!(
        classify_companion_host("0x7f000001"),
        CompanionHostKind::Invalid
    );
    assert_eq!(
        classify_companion_host("xn--host"),
        CompanionHostKind::Invalid
    );
    assert_eq!(classify_companion_host("UPPER"), CompanionHostKind::Invalid);
    assert_eq!(classify_companion_host("::1"), CompanionHostKind::Invalid);
    assert!(!valid_companion_client_host("bad%host"));
    assert!(valid_companion_client_host("10.0.0.1"));

    assert_eq!(
        parse_companion_base_url("http://192.168.1.10:8080").expect("canonical URL"),
        ("192.168.1.10", 8080)
    );
    assert_eq!(
        parse_companion_base_url("http://phone.local").expect("default port"),
        ("phone.local", 80)
    );
    assert_eq!(
        parse_companion_base_url("https://phone.local"),
        Err(CompanionUrlError::BadScheme)
    );
    assert_eq!(
        parse_companion_base_url("http://u@phone.local"),
        Err(CompanionUrlError::Credentials)
    );
    assert_eq!(
        parse_companion_base_url("http://phone.local/x"),
        Err(CompanionUrlError::HasLocation)
    );
    assert_eq!(
        parse_companion_base_url("http://8.8.8.8"),
        Err(CompanionUrlError::BadHost)
    );
    assert_eq!(
        parse_companion_base_url("http://192.168.1.10:0"),
        Err(CompanionUrlError::BadPort)
    );
    assert_eq!(
        parse_companion_base_url("http://192.168.1.10:8080/"),
        Err(CompanionUrlError::HasLocation)
    );
}

#[test]
fn t4311_audit_register_covers_all_100_behaviours_with_reasons() {
    use odysseus_services::core_wiring::{AuditDisposition, audit_disposition, audit_reason};

    assert_eq!(AUDIT_ITEM_CODES.len(), 100);
    let unique: BTreeSet<&str> = AUDIT_ITEM_CODES.iter().copied().collect();
    assert_eq!(
        unique.len(),
        100,
        "an audit behaviour was duplicated or dropped"
    );

    let flattened: Vec<&str> = AUDIT_FEATURES
        .iter()
        .flat_map(|feature| feature.items.iter().copied())
        .collect();
    assert_eq!(
        flattened, AUDIT_ITEM_CODES,
        "feature table and flat register drifted apart"
    );

    for code in AUDIT_ITEM_CODES {
        assert!(audit_disposition(code).is_some(), "no decision for {code}");
        let reason = audit_reason(code).expect("every audit item must record a reason");
        assert_ne!(reason, "", "empty reason for {code}");
    }
    for (code, disposition, reason) in AUDIT_ITEM_OVERRIDES {
        assert_eq!(audit_disposition(code), Some(disposition));
        assert_eq!(audit_reason(code), Some(reason));
    }
    assert!(audit_reason("L1").expect("L1").contains("owner"));
    assert!(audit_reason("L4").expect("L4").contains("redact_url"));
    assert!(audit_reason("I1").expect("I1").contains("fixture"));
    assert!(audit_reason("I2").expect("I2").contains("away"));
    assert_eq!(audit_disposition("M1"), Some(AuditDisposition::Remove));
    assert_eq!(audit_disposition("A1"), Some(AuditDisposition::Port));
    assert!(
        audit_reason("A1").expect("A1").contains("login"),
        "F400's sole item must stay a ported login-surface behaviour"
    );
    assert!(audit_disposition("Z9").is_none());
}

#[test]
fn t4312_status_corrections_are_partial_not_complete() {
    use odysseus_services::core_wiring::{
        PARTIAL_MARKER, RegisterStatus, STATUS_CORRECTIONS, status_correction,
    };

    assert_eq!(STATUS_CORRECTIONS.len(), 8);
    for correction in STATUS_CORRECTIONS {
        assert_eq!(correction.from, RegisterStatus::Unimplemented);
        assert_eq!(correction.to, RegisterStatus::Partial);
        assert_eq!(correction.note, PARTIAL_MARKER);
        assert!(
            status_correction(correction.feature) == Some(&correction),
            "lookup lost {}",
            correction.feature
        );
    }
    assert!(status_correction("F999").is_none());
}

#[test]
fn t4313_router_test_plan_covers_every_route_family() {
    use odysseus_services::core_wiring::{PHASE_24_GATE, ROUTER_TEST_PLAN, router_test_plan};

    assert_eq!(ROUTER_TEST_PLAN.len(), 8);
    for plan in ROUTER_TEST_PLAN {
        assert_ne!(
            plan.paths,
            [] as [&str; 0],
            "family {} has no paths",
            plan.family
        );
        assert_ne!(plan.owner, "");
        assert!(
            router_test_plan(plan.family) == Some(&plan),
            "lookup lost {}",
            plan.family
        );
    }
    for family in [
        "chat-stream",
        "pages",
        "documents-upload-gallery",
        "memory-rag-skills",
        "search-task-events",
        "calendar-email",
        "integrations",
        "auth-boundaries",
    ] {
        assert!(
            router_test_plan(family).is_some(),
            "no router test plan for {family}"
        );
    }
    assert!(router_test_plan("unknown").is_none());
    assert!(PHASE_24_GATE.contains("real-router integration test"));
    assert!(PHASE_24_GATE.contains("§13"));
}
