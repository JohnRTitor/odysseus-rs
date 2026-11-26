//! Pure-flow regressions for MCP transports, retry, blocks, export and OAuth.
//!
//! The cases mirror `src/mcp_manager.py`, `src/mcp_oauth.py` and their Python
//! tests. Four invariants are mutation-guarded here: user servers never
//! auto-reconnect, a broken handshake unwinds its exit stack, builtin servers
//! are skipped on export except `builtin_browser`, and no decision prints an
//! OAuth token or client registration. No MCP server, browser, clock or network
//! is involved.

use std::collections::{HashMap, HashSet};

use odysseus_integrations::mcp_flow::{
    BlockConversion, CallbackDecision, CallbackInput, ClientMetadata, ConnectEvent,
    ConnectionStatus, ContentBlock, DEFAULT_REDIRECT_BASE, ExitStackPlan, ExportServer, ExportTool,
    HandshakeOutcome, HandshakeResource, HandshakeStage, ImageAttachment, MIME_TYPE_KEY,
    NamespaceTool, OAUTH_CALLBACK_PATH, OAuthArtifacts, OAuthEvent, OAuthStage, PersistTarget,
    Pkce, RetryDecision, SecretText, ServerKind, Transport, client_metadata,
    convert_content_blocks, decide_callback, export_namespace, exportable_server,
    include_in_prompt, initial_status, is_builtin, may_auto_reconnect, namespace_qualifier,
    oauth_stage_after, oauth_state, persist_after, persist_column, persist_key, persist_targets,
    publish_status, redirect_uri, retry_on_call_failure, server_kind, stack_plan,
};

fn closed(resources: &[HandshakeResource]) -> ExitStackPlan {
    ExitStackPlan::Unwind {
        close: Box::from(resources),
    }
}

// --- T2000: transport dispatch, status and exit-stack safety ---

#[test]
fn transport_dispatch_accepts_only_the_three_python_names() {
    assert_eq!(Transport::parse("stdio"), Some(Transport::Stdio));
    assert_eq!(Transport::parse("sse"), Some(Transport::Sse));
    assert_eq!(Transport::parse("http"), Some(Transport::Http));
    for unknown in ["HTTP", "websocket", "streamable_http", "", "stdio "] {
        assert_eq!(Transport::parse(unknown), None, "{unknown}");
    }
    assert_eq!(Transport::Stdio.as_str(), "stdio");
    assert_eq!(Transport::Sse.as_str(), "sse");
    assert_eq!(Transport::Http.as_str(), "http");
}

#[test]
fn only_http_runs_its_handshake_in_the_background() {
    assert!(Transport::Http.is_background());
    assert!(!Transport::Stdio.is_background());
    assert!(!Transport::Sse.is_background());
    assert_eq!(
        initial_status(Transport::Http),
        Some(ConnectionStatus::Connecting)
    );
    assert_eq!(initial_status(Transport::Stdio), None);
    assert_eq!(initial_status(Transport::Sse), None);
}

#[test]
fn a_published_auth_url_survives_the_wait_and_its_timeout() {
    // `_start_http_connect` must not replace a `needs_auth` row written by
    // `_on_redirect`: that row carries the only URL the user can open.
    let needs_auth = publish_status(
        ConnectionStatus::Connecting,
        ConnectEvent::RedirectPublished,
    );
    assert_eq!(needs_auth, ConnectionStatus::NeedsAuth);
    assert_eq!(
        publish_status(needs_auth, ConnectEvent::TimedOut),
        ConnectionStatus::NeedsAuth
    );
    assert_eq!(
        publish_status(needs_auth, ConnectEvent::Started),
        ConnectionStatus::NeedsAuth
    );
    // A late background completion does replace it.
    assert_eq!(
        publish_status(needs_auth, ConnectEvent::Connected { tool_count: 2 }),
        ConnectionStatus::Connected
    );
}

#[test]
fn connection_events_map_to_distinct_statuses() {
    assert_eq!(
        publish_status(ConnectionStatus::Disconnected, ConnectEvent::Started),
        ConnectionStatus::Connecting
    );
    assert_eq!(
        publish_status(ConnectionStatus::Connecting, ConnectEvent::Failed),
        ConnectionStatus::Error
    );
    assert_eq!(
        publish_status(ConnectionStatus::Connecting, ConnectEvent::TimedOut),
        ConnectionStatus::TimedOut
    );
}

#[test]
fn a_failure_after_the_transport_closes_only_the_transport() {
    assert_eq!(
        stack_plan(HandshakeStage::Transport, HandshakeOutcome::Failed),
        closed(&[HandshakeResource::Transport])
    );
}

#[test]
fn a_mid_handshake_failure_unwinds_session_before_transport() {
    // The exit stack closes LIFO: the session borrowed the transport's streams.
    for stage in [
        HandshakeStage::Session,
        HandshakeStage::Initialized,
        HandshakeStage::ToolsListed,
    ] {
        assert_eq!(
            stack_plan(stage, HandshakeOutcome::Failed),
            closed(&[HandshakeResource::Session, HandshakeResource::Transport]),
            "{stage:?}"
        );
    }
}

#[test]
fn a_mid_handshake_failure_never_registers_a_partial_connection() {
    // Mutation guard: every failure stage, including the one after list_tools
    // but before the registry writes, must leave no live entry behind.
    for stage in [
        HandshakeStage::Idle,
        HandshakeStage::Transport,
        HandshakeStage::Session,
        HandshakeStage::Initialized,
        HandshakeStage::ToolsListed,
    ] {
        assert!(
            !stack_plan(stage, HandshakeOutcome::Failed).registers(),
            "{stage:?} left a half-connected transport in the registry"
        );
    }
    let plan = stack_plan(HandshakeStage::Initialized, HandshakeOutcome::Failed);
    assert_eq!(
        plan,
        closed(&[HandshakeResource::Session, HandshakeResource::Transport])
    );
    assert!(!plan.registers());
}

#[test]
fn only_a_fully_handshaken_stack_is_registered() {
    assert!(stack_plan(HandshakeStage::ToolsListed, HandshakeOutcome::Ready).registers());
    for stage in [
        HandshakeStage::Idle,
        HandshakeStage::Transport,
        HandshakeStage::Session,
        HandshakeStage::Initialized,
    ] {
        let plan = stack_plan(stage, HandshakeOutcome::Ready);
        assert!(!plan.registers(), "{stage:?} was not fully handshaken");
    }
}

#[test]
fn an_empty_handshake_has_nothing_to_unwind() {
    assert_eq!(
        stack_plan(HandshakeStage::Idle, HandshakeOutcome::Failed),
        closed(&[])
    );
}

// --- T2002: builtin-only, single reconnect and retry ---

#[test]
fn the_builtin_predicate_matches_python_is_builtin() {
    for id in [
        "image_gen",
        "memory",
        "rag",
        "email",
        "builtin_browser",
        "builtin_future",
    ] {
        assert!(is_builtin(id), "{id}");
    }
    for id in ["third_party", "user_builtin", "built-in", "Browser", ""] {
        assert!(!is_builtin(id), "{id}");
    }
}

#[test]
fn user_servers_are_never_auto_reconnected() {
    // Invariant 1: removing the server-kind distinction must fail this test.
    for id in ["third_party", "user_builtin", "my_builtin_server", ""] {
        assert_eq!(server_kind(id), ServerKind::User, "{id}");
        assert!(!may_auto_reconnect(id), "{id}");
        assert_eq!(retry_on_call_failure(id, 0), RetryDecision::NoRetry, "{id}");
        assert_eq!(retry_on_call_failure(id, 1), RetryDecision::NoRetry, "{id}");
    }
}

#[test]
fn only_the_four_python_builtins_retry_once() {
    // `_reconnect_builtin` knows a script for exactly these four IDs.
    for id in ["image_gen", "memory", "rag", "email"] {
        assert_eq!(server_kind(id), ServerKind::BuiltinStdio, "{id}");
        assert!(may_auto_reconnect(id), "{id}");
        assert_eq!(
            retry_on_call_failure(id, 0),
            RetryDecision::ReconnectAndRetry,
            "{id}"
        );
        // A second failure cannot loop: the retry is one-shot.
        assert_eq!(retry_on_call_failure(id, 1), RetryDecision::NoRetry, "{id}");
    }
}

#[test]
fn the_builtin_browser_is_exported_but_not_reconnectable() {
    assert_eq!(server_kind("builtin_browser"), ServerKind::BuiltinNpx);
    assert!(!may_auto_reconnect("builtin_browser"));
    assert_eq!(
        retry_on_call_failure("builtin_browser", 0),
        RetryDecision::NoRetry
    );
}

// --- T2003: content blocks to `images: [{data, mimeType}]` ---

#[test]
fn text_and_generic_data_blocks_join_in_order() {
    let converted = convert_content_blocks(&[
        ContentBlock::Text("first line"),
        ContentBlock::Data("raw payload"),
        ContentBlock::Empty,
        ContentBlock::Text("last line"),
    ]);

    assert_eq!(
        converted,
        BlockConversion {
            output: "first line\nraw payload\nlast line".to_owned(),
            images: Vec::new(),
        }
    );
}

#[test]
fn an_image_block_becomes_data_plus_camel_case_mime_type() {
    let converted = convert_content_blocks(&[ContentBlock::Image {
        data: "QUJDRA==",
        mime_type: Some("image/jpeg"),
    }]);

    assert_eq!(
        converted.images,
        vec![ImageAttachment {
            data: "QUJDRA==".to_owned(),
            mime_type: "image/jpeg".to_owned(),
        }]
    );
    assert_eq!(
        converted.images[0].as_fields(),
        [("data", "QUJDRA=="), (MIME_TYPE_KEY, "image/jpeg")]
    );
    assert_eq!(MIME_TYPE_KEY, "mimeType");
}

#[test]
fn an_image_without_mime_type_defaults_to_png() {
    let converted = convert_content_blocks(&[ContentBlock::Image {
        data: "aGk=",
        mime_type: None,
    }]);

    assert_eq!(converted.images[0].mime_type, "image/png");
    assert_eq!(converted.output, "[Screenshot captured (image/png)]");
}

#[test]
fn an_explicitly_empty_mime_type_is_not_replaced_by_the_default() {
    // Python's `getattr(content, 'mimeType', 'image/png')` only defaults when
    // the attribute is absent, not when it is present but empty.
    let converted = convert_content_blocks(&[ContentBlock::Image {
        data: "aGk=",
        mime_type: Some(""),
    }]);

    assert_eq!(converted.images[0].mime_type, "");
    assert_eq!(converted.output, "[Screenshot captured ()]");
}

#[test]
fn each_image_adds_one_placeholder_and_keeps_text_order() {
    let converted = convert_content_blocks(&[
        ContentBlock::Text("before"),
        ContentBlock::Image {
            data: "MQ==",
            mime_type: Some("image/webp"),
        },
        ContentBlock::Text("between"),
        ContentBlock::Image {
            data: "Mg==",
            mime_type: None,
        },
    ]);

    assert_eq!(converted.images.len(), 2);
    assert_eq!(
        converted.output,
        "before\n[Screenshot captured (image/webp)]\nbetween\n[Screenshot captured (image/png)]"
    );
}

#[test]
fn empty_content_produces_no_output_and_no_images() {
    assert_eq!(
        convert_content_blocks(&[]),
        BlockConversion {
            output: String::new(),
            images: Vec::new(),
        }
    );
}

// --- T2005: namespace export ---

const USER_TOOLS: [ExportTool<'static>; 2] = [
    ExportTool {
        name: "send",
        description: "Send a message",
    },
    ExportTool {
        name: "list",
        description: "List messages",
    },
];
const BROWSER_TOOLS: [ExportTool<'static>; 1] = [ExportTool {
    name: "browser_snapshot",
    description: "Take a snapshot",
}];
const BUILTIN_TOOLS: [ExportTool<'static>; 1] = [ExportTool {
    name: "generate",
    description: "Generate an image",
}];

#[test]
fn namespace_export_skips_builtins_but_always_includes_builtin_browser() {
    // Invariant 3: dropping the exception for `builtin_browser` fails this test.
    let servers = [
        ExportServer {
            server_id: "image_gen",
            display_name: "Built-in: Image Generation",
            identity: None,
            tools: &BUILTIN_TOOLS,
        },
        ExportServer {
            server_id: "builtin_browser",
            display_name: "Built-in: Browser",
            identity: None,
            tools: &BROWSER_TOOLS,
        },
        ExportServer {
            server_id: "mail",
            display_name: "Mail",
            identity: None,
            tools: &USER_TOOLS,
        },
    ];

    let disabled: HashMap<&str, HashSet<&str>> = HashMap::new();
    let exported = export_namespace(&servers, &disabled);
    assert_eq!(
        exported
            .iter()
            .map(|tool| tool.qualified_name.as_str())
            .collect::<Vec<_>>(),
        [
            "mcp__builtin_browser__browser_snapshot",
            "mcp__mail__send",
            "mcp__mail__list"
        ]
    );
    assert!(exported.iter().all(|tool| tool.server_id != "image_gen"));
}

#[test]
fn export_predicate_and_prompt_predicate_agree() {
    for id in ["mail", "builtin_browser"] {
        assert!(exportable_server(id), "{id}");
        assert!(include_in_prompt(id), "{id}");
    }
    for id in ["image_gen", "memory", "rag", "email", "builtin_future"] {
        assert!(!exportable_server(id), "{id}");
        assert!(!include_in_prompt(id), "{id}");
    }
}

#[test]
fn disabled_tools_are_hidden_but_their_server_still_exports() {
    let servers = [ExportServer {
        server_id: "mail",
        display_name: "Mail",
        identity: None,
        tools: &USER_TOOLS,
    }];
    let mut disabled: HashMap<&str, HashSet<&str>> = HashMap::new();
    disabled.insert("mail", HashSet::from(["send"]));

    let exported = export_namespace(&servers, &disabled);
    assert_eq!(exported.len(), 1);
    assert_eq!(
        exported[0],
        NamespaceTool {
            server_id: "mail".to_owned(),
            tool_name: "list".to_owned(),
            qualified_name: "mcp__mail__list".to_owned(),
            description: "[MCP:Mail] List messages".to_owned(),
        }
    );
}

#[test]
fn an_identity_hint_is_appended_to_the_prompt_label() {
    let servers = [ExportServer {
        server_id: "mail",
        display_name: "Mail",
        identity: Some("me@example.com"),
        tools: &BROWSER_TOOLS,
    }];

    let disabled: HashMap<&str, HashSet<&str>> = HashMap::new();
    let exported = export_namespace(&servers, &disabled);
    assert_eq!(
        exported[0].description,
        "[MCP:Mail (me@example.com)] Take a snapshot"
    );
}

#[test]
fn a_builtin_server_with_every_tool_disabled_exports_nothing() {
    let servers = [ExportServer {
        server_id: "builtin_browser",
        display_name: "Built-in: Browser",
        identity: None,
        tools: &BROWSER_TOOLS,
    }];
    let mut disabled: HashMap<&str, HashSet<&str>> = HashMap::new();
    disabled.insert("builtin_browser", HashSet::from(["browser_snapshot"]));

    assert_eq!(
        export_namespace(&servers, &disabled),
        Vec::<NamespaceTool>::new()
    );
    assert_eq!(
        namespace_qualifier("srv", "tool"),
        "mcp__srv__tool".to_owned()
    );
}

// --- T2008: OAuth flow decisions and secret redaction ---

#[test]
fn dcr_client_metadata_matches_the_python_defaults() {
    let redirect = redirect_uri(DEFAULT_REDIRECT_BASE);
    let metadata: ClientMetadata = client_metadata(&redirect);

    assert_eq!(metadata.client_name, "Odysseus");
    assert_eq!(metadata.redirect_uri, redirect);
    assert_eq!(
        metadata.grant_types,
        &["authorization_code", "refresh_token"]
    );
    assert_eq!(metadata.response_types, &["code"]);
    assert_eq!(metadata.token_endpoint_auth_method, "none");
    // Hardcoding a scope would break servers that are not OpenID providers.
    assert_eq!(metadata.scope, None);
}

#[test]
fn redirect_uri_has_exactly_one_slash_before_the_callback_path() {
    let expected = format!("{DEFAULT_REDIRECT_BASE}{OAUTH_CALLBACK_PATH}");
    assert_eq!(redirect_uri("http://localhost:7000/"), expected);
    assert_eq!(redirect_uri("http://localhost:7000"), expected);
    assert_eq!(OAUTH_CALLBACK_PATH, "/api/mcp/oauth/callback");
}

#[test]
fn state_is_parsed_like_parse_qs_including_encoded_values() {
    assert_eq!(
        oauth_state("https://as.example/authorize?client_id=x&state=st-1&scope=a"),
        Some("st-1".to_owned())
    );
    assert_eq!(
        oauth_state("https://as.example/authorize?state=%73%74%2D%31"),
        Some("st-1".to_owned())
    );
    assert_eq!(
        oauth_state("https://as.example/authorize?state=a+b"),
        Some("a b".to_owned())
    );
}

#[test]
fn a_missing_or_malformed_state_is_refused() {
    for url in [
        "https://as.example/authorize?state=",
        "https://as.example/authorize?other=1",
        "https://as.example/authorize",
        "https://as.example/authorize?state=%ZZ",
        "https://as.example/authorize#fragment?state=st-1",
    ] {
        assert_eq!(oauth_state(url), None, "{url}");
    }
}

#[test]
fn a_callback_requires_matching_state_a_code_and_pkce() {
    let valid = CallbackInput {
        expected_state: "st-1",
        received_state: "st-1",
        code: "the-code",
        has_pkce_verifier: true,
    };
    assert_eq!(decide_callback(&valid), CallbackDecision::Accept);

    let mismatched = CallbackInput {
        received_state: "other",
        ..valid
    };
    assert_eq!(decide_callback(&mismatched), CallbackDecision::Reject);
    let no_code = CallbackInput { code: "", ..valid };
    assert_eq!(decide_callback(&no_code), CallbackDecision::Reject);
    let no_pkce = CallbackInput {
        has_pkce_verifier: false,
        ..valid
    };
    assert_eq!(decide_callback(&no_pkce), CallbackDecision::Reject);
    let no_state = CallbackInput {
        expected_state: "",
        received_state: "",
        ..valid
    };
    assert_eq!(decide_callback(&no_state), CallbackDecision::Reject);
}

#[test]
fn oauth_stages_advance_only_on_the_matching_event() {
    let mut stage = OAuthStage::Discovery;
    // Out-of-order events cannot skip discovery or DCR.
    assert_eq!(
        oauth_stage_after(stage, OAuthEvent::CallbackAccepted),
        OAuthStage::Discovery
    );
    stage = oauth_stage_after(stage, OAuthEvent::DiscoverySucceeded);
    assert_eq!(stage, OAuthStage::Registration);
    assert_eq!(
        oauth_stage_after(stage, OAuthEvent::TokensPersisted),
        OAuthStage::Registration
    );
    stage = oauth_stage_after(stage, OAuthEvent::RegistrationSucceeded);
    assert_eq!(stage, OAuthStage::Authorization);
    assert_eq!(
        oauth_stage_after(stage, OAuthEvent::RedirectPublished),
        OAuthStage::Authorization
    );
    stage = oauth_stage_after(stage, OAuthEvent::CallbackAccepted);
    assert_eq!(stage, OAuthStage::TokenExchange);
    stage = oauth_stage_after(stage, OAuthEvent::TokensPersisted);
    assert_eq!(stage, OAuthStage::Ready);
}

#[test]
fn a_rejected_callback_is_terminal() {
    let failed = oauth_stage_after(OAuthStage::Authorization, OAuthEvent::CallbackRejected);
    assert_eq!(failed, OAuthStage::Failed);
    for event in [
        OAuthEvent::DiscoverySucceeded,
        OAuthEvent::RegistrationSucceeded,
        OAuthEvent::CallbackAccepted,
        OAuthEvent::TokensPersisted,
    ] {
        assert_eq!(oauth_stage_after(failed, event), OAuthStage::Failed);
    }
}

#[test]
fn persistence_targets_are_exactly_the_two_encrypted_keys() {
    assert_eq!(
        persist_targets(),
        [PersistTarget::Tokens, PersistTarget::ClientInfo]
    );
    assert_eq!(persist_column(), "oauth_tokens");
    assert_eq!(persist_key(PersistTarget::Tokens), "tokens");
    assert_eq!(persist_key(PersistTarget::ClientInfo), "client_info");
    assert_eq!(
        persist_after(OAuthEvent::RegistrationSucceeded),
        Some(PersistTarget::ClientInfo)
    );
    assert_eq!(
        persist_after(OAuthEvent::TokensPersisted),
        Some(PersistTarget::Tokens)
    );
    assert_eq!(persist_after(OAuthEvent::CallbackRejected), None);
}

#[test]
fn oauth_decisions_never_emit_tokens_or_registration_in_plaintext() {
    // Invariant 4: a decision that printed either secret fails this test.
    let token = "ACCESS_TOKEN_do_not_print_123";
    let registration = "CLIENT_SECRET_do_not_print_456";
    let verifier = "PKCE_VERIFIER_do_not_print_789";
    let artifacts = OAuthArtifacts {
        tokens: SecretText::new(token),
        client_info: SecretText::new(registration),
    };
    let pkce = Pkce {
        verifier: SecretText::new(verifier),
        challenge: "public-challenge".to_owned(),
    };

    for printed in [
        format!("{artifacts:?}"),
        format!("{:?}", artifacts.tokens),
        format!("{:?}", artifacts.client_info),
        format!("{pkce:?}"),
        format!("{:?}", persist_targets()),
        format!(
            "{:?}",
            client_metadata("http://localhost:7000/api/mcp/oauth/callback")
        ),
    ] {
        assert!(!printed.contains(token), "{printed}");
        assert!(!printed.contains(registration), "{printed}");
        assert!(!printed.contains(verifier), "{printed}");
    }
    assert!(format!("{pkce:?}").contains("public-challenge"));

    // The boundary accessor still lets the store encrypt the exact values.
    assert_eq!(artifacts.tokens.expose(), token);
    assert_eq!(artifacts.client_info.expose(), registration);
    assert_eq!(pkce.verifier.expose(), verifier);
    assert_eq!(artifacts.tokens, SecretText::new(token));
}
