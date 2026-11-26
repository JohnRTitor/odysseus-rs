//! Behavioural tests for the pure integration contracts in
//! `odysseus_integrations::api_more`.
//!
//! No network, clock or router is used. Assertions are pinned to the Python
//! route counts, event names and registration dispositions so a stubbed table
//! cannot pass.

use {
    odysseus_integrations::{
        api_more::{
            API_CHAT_ROUTE, ApiRoute, AuthorizeResponse, BuiltinRegistration, CLAUDE_PLUGIN_ROUTE,
            CODEX_ROUTES, COMPANION_ROUTES, CONVERSATION_EVENT_ORDER, HttpMethod, MCP_ROUTES,
            OAUTH_EXCHANGE_ACTION, PAYLOAD_TEXT_LIMIT, ROUTE_COUNT, RouteAuth,
            TransportRequirement, WEBHOOK_ROUTES, WebhookEvent, all_routes, api_route,
            authorize_response, builtin_registration, emit_decision, emit_with_registry,
            needs_pinned_connect, paste_back_action, payload_fields, plan_pinned_transport,
            truncate_payload_text, webhook_event,
        },
        webhook_policy::{PrivatePolicy, TaskRegistry},
    },
    std::collections::BTreeSet,
};

#[test]
fn the_full_integration_route_surface_is_explicit_and_complete() {
    assert_eq!(WEBHOOK_ROUTES.len(), 5);
    assert_eq!(MCP_ROUTES.len(), 11);
    assert_eq!(COMPANION_ROUTES.len(), 5);
    assert_eq!(CODEX_ROUTES.len(), 28);
    assert_eq!(ROUTE_COUNT, 51);
    assert_eq!(all_routes().count(), 51);
    let paths: BTreeSet<_> = all_routes().map(|route| route.path).collect();
    // Eleven full paths carry two verbs each: webhooks (2), MCP (3),
    // companion pair (1) and Codex (5).
    assert_eq!(paths.len(), 40);
    assert!(all_routes().all(|route| route.path.starts_with("/api/")));
}

#[test]
fn webhooks_crud_and_test_route_are_admin_only() {
    let expected = [
        (HttpMethod::Get, "/api/webhooks"),
        (HttpMethod::Post, "/api/webhooks"),
        (HttpMethod::Post, "/api/webhooks/{webhook_id}/test"),
        (HttpMethod::Patch, "/api/webhooks/{webhook_id}"),
        (HttpMethod::Delete, "/api/webhooks/{webhook_id}"),
    ];
    for (route, (method, path)) in WEBHOOK_ROUTES.iter().zip(expected) {
        assert_eq!(route.method, method);
        assert_eq!(route.path, path);
        assert_eq!(route.auth, RouteAuth::Admin);
    }
    assert_eq!(
        api_route(HttpMethod::Post, "/api/webhooks/{webhook_id}/test").map(|route| route.transport),
        Some(TransportRequirement::PinnedConnect)
    );
}

#[test]
fn chat_is_an_explicit_token_route_not_a_server_function() {
    assert_eq!(API_CHAT_ROUTE.path, "/api/v1/chat");
    assert_eq!(API_CHAT_ROUTE.method, HttpMethod::Post);
    assert_eq!(API_CHAT_ROUTE.auth, RouteAuth::ChatToken);
    assert!(needs_pinned_connect(&API_CHAT_ROUTE));
    assert_eq!(api_route(HttpMethod::Get, "/api/v1/chat"), None);
}

#[test]
fn eleven_mcp_routes_include_authorize_callback_and_exchange() {
    let names: Vec<_> = MCP_ROUTES.iter().map(|route| route.path).collect();
    assert_eq!(
        names,
        [
            "/api/mcp/servers",
            "/api/mcp/servers",
            "/api/mcp/servers/{server_id}/reconnect",
            "/api/mcp/servers/{server_id}",
            "/api/mcp/servers/{server_id}",
            "/api/mcp/tools",
            "/api/mcp/servers/{server_id}/tools",
            "/api/mcp/servers/{server_id}/tools",
            "/api/mcp/oauth/authorize/{server_id}",
            "/api/mcp/oauth/callback",
            "/api/mcp/oauth/exchange/{server_id}",
        ]
    );
    assert_eq!(
        api_route(HttpMethod::Get, "/api/mcp/oauth/callback").map(|route| route.auth),
        Some(RouteAuth::SignedState)
    );
}

#[test]
fn companion_pair_method_split_is_enforced() {
    let get = api_route(HttpMethod::Get, "/api/companion/pair").expect("pair form");
    let post = api_route(HttpMethod::Post, "/api/companion/pair").expect("pair mint");
    assert_eq!(get.auth, RouteAuth::CompanionPair);
    assert_eq!(post.auth, RouteAuth::CompanionPair);
    assert_eq!(get.path, post.path);
    assert_eq!(COMPANION_ROUTES.len(), 5);
}

#[test]
fn codex_and_claude_plugin_archives_are_separate_routes() {
    assert!(
        CODEX_ROUTES
            .iter()
            .any(|route| route.path == "/api/codex/plugin.zip")
    );
    assert_eq!(CLAUDE_PLUGIN_ROUTE.path, "/api/claude/plugin.zip");
    assert_eq!(CLAUDE_PLUGIN_ROUTE.method, HttpMethod::Get);
    assert_eq!(
        CLAUDE_PLUGIN_ROUTE.family,
        odysseus_integrations::api_more::ApiFamily::ClaudePlugin
    );
    assert!(api_route(HttpMethod::Post, "/api/claude/plugin.zip").is_none());
}

#[test]
fn pinned_connect_is_enforced_for_outbound_routes_only() {
    assert!(
        WEBHOOK_ROUTES
            .iter()
            .filter(|route| route.path.contains("/test"))
            .all(needs_pinned_connect)
    );
    assert!(
        CODEX_ROUTES
            .iter()
            .filter(|route| route.path.contains("/emails/send"))
            .all(needs_pinned_connect)
    );
    assert!(!needs_pinned_connect(&CLAUDE_PLUGIN_ROUTE));
    let resolver = |host: &str| -> Vec<String> {
        if host == "api.example.test" {
            vec!["8.8.8.8".to_owned(), "8.8.4.4".to_owned()]
        } else {
            vec!["169.254.169.254".to_owned()]
        }
    };
    let plan = plan_pinned_transport(
        &API_CHAT_ROUTE,
        "https://api.example.test/v1/chat",
        &resolver,
        PrivatePolicy::Block,
    )
    .expect("pinned plan");
    assert_eq!(plan.pinned().len(), 2);
    assert!(
        plan.pinned()
            .iter()
            .all(|pin| pin.sni_hostname() == "api.example.test"
                && pin.host_header() == "api.example.test")
    );
    assert!(
        plan_pinned_transport(
            &API_CHAT_ROUTE,
            "https://metadata.local/v1",
            &resolver,
            PrivatePolicy::Block,
        )
        .is_err()
    );
}

#[test]
fn four_webhook_events_and_their_payload_shapes_are_exact() {
    let names: Vec<_> = CONVERSATION_EVENT_ORDER
        .iter()
        .map(|event| event.name())
        .collect();
    assert_eq!(names, ["session.created", "chat.message", "chat.completed"]);
    assert_eq!(
        webhook_event("webhook.test"),
        Some(WebhookEvent::WebhookTest)
    );
    assert_eq!(
        webhook_event("session.created"),
        Some(WebhookEvent::SessionCreated)
    );
    assert_eq!(webhook_event("not.an.event"), None);
    assert_eq!(payload_fields(WebhookEvent::WebhookTest).len(), 1);
    assert_eq!(PAYLOAD_TEXT_LIMIT, 2000);
    let long = "x".repeat(2001);
    assert_eq!(truncate_payload_text(&long).len(), 2000);
}

#[test]
fn emitters_never_bypass_the_tracked_manager() {
    let mut registry = TaskRegistry::new();
    let session = emit_with_registry(&mut registry, WebhookEvent::SessionCreated, true, false)
        .expect("session.created is allowed");
    let completed = emit_with_registry(&mut registry, WebhookEvent::ChatCompleted, true, false)
        .expect("chat.completed is allowed");
    assert_ne!(session, completed);
    assert_eq!(registry.live_count(), 2);
    assert!(emit_with_registry(&mut registry, WebhookEvent::ChatMessage, true, true).is_none());
    assert!(emit_with_registry(&mut registry, WebhookEvent::ChatMessage, false, false).is_none());
    assert_eq!(
        emit_decision(WebhookEvent::ChatMessage, true, false),
        odysseus_integrations::api_more::EmitDecision::TrackDelivery
    );
    assert_eq!(
        registry.live_count(),
        2,
        "suppressed events leave no tracked task"
    );
}

#[test]
fn only_loopback_authorities_get_the_mcp_302() {
    assert_eq!(
        authorize_response("localhost:7000"),
        AuthorizeResponse::Redirect302
    );
    assert_eq!(
        authorize_response("127.0.0.1"),
        AuthorizeResponse::Redirect302
    );
    assert_eq!(
        authorize_response("localhost.evil.test"),
        AuthorizeResponse::HtmlPasteBack
    );
    assert_eq!(
        authorize_response("evil:7000"),
        AuthorizeResponse::HtmlPasteBack
    );
    assert_eq!(authorize_response(""), AuthorizeResponse::HtmlPasteBack);
    assert_eq!(OAUTH_EXCHANGE_ACTION, "/api/mcp/oauth/exchange/");
    assert_eq!(paste_back_action("a&b"), "/api/mcp/oauth/exchange/a&amp;b");
}

#[test]
fn five_builtin_native_tools_exclude_image_gen() {
    let native: Vec<_> = odysseus_integrations::api_more::BUILTIN_NATIVE_TOOLS
        .iter()
        .map(|tool| tool.tool_name)
        .collect();
    assert_eq!(
        native,
        ["bash", "python", "read_file", "web_search", "web_fetch"]
    );
    assert_eq!(
        builtin_registration("web_fetch"),
        BuiltinRegistration::Native
    );
    for external in [
        "image_gen",
        "email",
        "memory",
        "rag",
        "builtin_browser",
        "unknown",
    ] {
        assert_eq!(
            builtin_registration(external),
            BuiltinRegistration::External,
            "{external}"
        );
    }
}

#[test]
fn every_route_contract_carries_a_complete_identity_gate() {
    let routes: Vec<&ApiRoute> = all_routes().collect();
    assert_ne!(routes.len(), 0);
    assert!(routes.iter().all(|route| !route.path.is_empty()));
    assert!(routes.iter().all(|route| route.is_explicit_route()));
}
