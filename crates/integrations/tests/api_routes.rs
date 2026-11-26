//! Pure-policy regressions for the integration route decisions.
//!
//! The cases mirror `routes/webhook/webhook_routes.py`, `routes/codex_routes.py`,
//! `companion/routes.py`, `companion/pairing.py`, `routes/api_token_routes.py`,
//! `src/url_security.py` and `tests/test_api_chat_security.py` /
//! `tests/test_integration_api_call_ssrf.py`. Every DNS answer and credential is
//! injected: no socket, clock, filesystem or token store is involved.

use std::fmt;

use odysseus_integrations::{
    api_routes::{
        ALL_TOKEN_SCOPES, API_CHAT_PATH, ApiCallPlan, ApiCallPolicy, ApiCallRejection, CHAT_MODES,
        CLAUDE_ROUTES, CODEX_ROUTES, COMPANION_ROUTES, ChatEndpoint, ChatMode, ChatPlanError,
        ChatRequestFields, CompanionAccess, CompanionCredential, CompanionRoute,
        DEFAULT_TOKEN_SCOPE, DispatchPlan, DispatchRoute, HttpMethod, MAX_CHAT_BASE_URL_CHARS,
        ManifestError, PAIRING_VERSION, PROVIDERS, PluginKind, PluginManifest, Provider,
        QR_DATA_URI_PREFIX, QrDataUri, QrError, QrSource, REQUIRED_PLUGIN_CAPABILITIES, ROUTES,
        RouteAuth, RouteKind, RouteSpec, ScopeError, ScopeInput, ScopeRule, ServiceTarget,
        TOKEN_PROFILES, TokenScope, ZipEntryDecision, all_routes_are_explicit, api_chat_route,
        chat_plan, claude_dispatch, codex_dispatch, normalize_token_scopes, owner_can_see,
        pair_request, pairing_payload_json, plan_api_call, plugin_archive_filename,
        provider_for_model, qr_source, resolve_provider_base_url, scopes_for_profile,
        validate_chat_base_url, zip_entry_decision,
    },
    webhook_policy::HostResolver,
};

/// A fixed DNS answer set, injected instead of a real resolver.
struct Answers(Vec<String>);

impl HostResolver for Answers {
    fn resolve(&self, _host: &str) -> Vec<String> {
        self.0.clone()
    }
}

fn hosted(answers: &[&str]) -> Answers {
    Answers(answers.iter().map(|ip| (*ip).to_owned()).collect())
}

fn no_dns() -> Answers {
    Answers(Vec::new())
}

fn assert_debug<T: fmt::Debug>() {}

// ── Invariant 1: the chat endpoint is an explicit route ───────────────────────

#[test]
fn api_chat_is_an_explicit_route_never_a_server_function() {
    let route = api_chat_route();
    assert_eq!(route.path(), API_CHAT_PATH);
    assert_eq!(API_CHAT_PATH, "/api/v1/chat");
    assert_eq!(route.method(), HttpMethod::Post);
    assert_eq!(route.kind(), RouteKind::ExplicitAxumRoute);
    assert!(route.is_explicit_route());

    // Mutation guard: registering the endpoint via a server function would
    // change the kind (or move the path/method), and these assertions fail.
    assert_ne!(route.kind(), RouteKind::ServerFunction);
    assert!(all_routes_are_explicit());
    assert!(ROUTES.iter().all(|entry| entry.is_explicit_route()));
    assert!(
        ROUTES
            .iter()
            .all(|entry| entry.kind() != RouteKind::ServerFunction)
    );
    assert_eq!(
        ROUTES
            .iter()
            .filter(|entry| entry.path() == API_CHAT_PATH)
            .count(),
        1,
        "exactly one chat route registration"
    );
}

// ── Invariant 4: the exact sets of modes and providers ───────────────────────

#[test]
fn chat_has_exactly_three_cases_in_the_python_order() {
    assert_eq!(CHAT_MODES.len(), 3);
    assert_eq!(
        CHAT_MODES,
        [
            ChatMode::ResumeSession,
            ChatMode::DirectCredentials,
            ChatMode::ConfiguredEndpoint,
        ]
    );

    let fields = ChatRequestFields {
        session: Some("existing"),
        api_key: Some("key"),
        ..ChatRequestFields::default()
    };
    assert_eq!(fields.mode(), ChatMode::ResumeSession);
    let fields = ChatRequestFields {
        session: Some("   "),
        api_key: Some("key"),
        ..ChatRequestFields::default()
    };
    assert_eq!(fields.mode(), ChatMode::DirectCredentials);
    assert_eq!(
        ChatRequestFields::default().mode(),
        ChatMode::ConfiguredEndpoint
    );
}

#[test]
fn there_are_exactly_thirteen_providers_with_stable_keys_and_urls() {
    let mut keys: Vec<&str> = PROVIDERS.iter().copied().map(Provider::key).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "deepseek",
            "fireworks",
            "groq",
            "kimi-code",
            "kimicode",
            "mistral",
            "ollama",
            "openai",
            "opencode-go",
            "opencode-zen",
            "openrouter",
            "together",
            "venice",
        ]
    );
    assert_eq!(PROVIDERS.len(), 13);

    let expected = [
        ("deepseek", "https://api.deepseek.com/v1"),
        ("openai", "https://api.openai.com/v1"),
        ("mistral", "https://api.mistral.ai/v1"),
        ("groq", "https://api.groq.com/openai/v1"),
        ("together", "https://api.together.xyz/v1"),
        ("openrouter", "https://openrouter.ai/api/v1"),
        ("ollama", "https://ollama.com/api"),
        ("opencode-zen", "https://opencode.ai/zen/v1"),
        ("opencode-go", "https://opencode.ai/zen/go/v1"),
        ("fireworks", "https://api.fireworks.ai/inference/v1"),
        ("venice", "https://api.venice.ai/api/v1"),
        ("kimi-code", "https://api.kimi.com/coding/v1"),
        ("kimicode", "https://api.kimi.com/coding/v1"),
    ];
    for (key, url) in expected {
        let provider = Provider::from_key(key).expect("known provider key");
        assert_eq!(provider.key(), key);
        assert_eq!(provider.base_url(), url);
        assert_eq!(
            Provider::from_key(&key.to_ascii_uppercase()),
            Some(provider)
        );
    }
    assert_eq!(Provider::from_key("unknown"), None);
    // Both spellings are separate entries but resolve to one endpoint.
    assert_eq!(
        Provider::KimiCode.base_url(),
        Provider::KimiCodeAlias.base_url()
    );
}

#[test]
fn provider_resolution_prefers_an_explicit_provider_then_model_prefixes() {
    assert_eq!(
        provider_for_model("deepseek-chat"),
        Some(Provider::DeepSeek)
    );
    assert_eq!(provider_for_model("gpt-4o"), Some(Provider::OpenAI));
    assert_eq!(provider_for_model("llama-3.1"), Some(Provider::Groq));
    assert_eq!(
        provider_for_model("kimi-for-coding-latest"),
        Some(Provider::KimiCode)
    );
    assert_eq!(provider_for_model("kimi-2"), Some(Provider::KimiCode));
    assert_eq!(provider_for_model("mystery-model"), None);

    assert_eq!(
        resolve_provider_base_url(Some("gpt-4o"), Some("VENICE")),
        Some("https://api.venice.ai/api/v1")
    );
    assert_eq!(
        resolve_provider_base_url(Some("gpt-4o"), Some("unknown")),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(resolve_provider_base_url(None, None), None);
}

// ── Invariant 3 (chat half): token-supplied base_url is validated ────────────

#[test]
fn a_private_chat_base_url_is_refused_before_any_session_is_created() {
    for url in [
        "http://127.0.0.1:8000/v1",
        "http://localhost:8000/v1",
        "http://10.0.0.5/v1",
        "http://172.16.0.1/v1",
        "http://192.168.1.2/v1",
        "http://169.254.169.254/latest/meta-data/",
        "http://metadata.google.internal/",
        "http://[::1]:8000/v1",
        "http://[fc00::1]/v1",
        "http://224.0.0.1/v1",
        "http://0.0.0.0/v1",
        "file:///etc/passwd",
    ] {
        assert!(
            validate_chat_base_url(url, &no_dns()).is_err(),
            "{url} must be refused"
        );
        let fields = ChatRequestFields {
            api_key: Some("test-key"),
            base_url: Some(url),
            model: Some("test-model"),
            session: None,
            provider: None,
        };
        assert!(
            matches!(chat_plan(fields, &no_dns()), Err(ChatPlanError::BaseUrl(_))),
            "{url} must not produce a chat plan"
        );
    }
    // A hostname whose DNS answer is private fails closed, even when one
    // answer in the set is public.
    assert!(validate_chat_base_url("https://api.example.com/v1", &hosted(&["10.0.0.5"])).is_err());
    assert!(
        validate_chat_base_url(
            "https://api.example.com/v1",
            &hosted(&["93.184.216.34", "10.0.0.5"])
        )
        .is_err()
    );
}

#[test]
fn a_public_chat_base_url_is_accepted_trimmed_and_pinned() {
    let validated = validate_chat_base_url(
        "  https://api.example.com/v1/  ",
        &hosted(&["93.184.216.34"]),
    )
    .unwrap();
    assert_eq!(validated.as_str(), "https://api.example.com/v1/");
    assert_eq!(validated.validated_ips().len(), 1);
    assert_eq!(
        validated.validated_ips()[0].ip().to_string(),
        "93.184.216.34"
    );
}

#[test]
fn an_overlong_base_url_is_refused_without_resolution() {
    let url = format!(
        "https://api.example.com/{}",
        "x".repeat(MAX_CHAT_BASE_URL_CHARS)
    );
    assert!(validate_chat_base_url(&url, &no_dns()).is_err());
}

#[test]
fn chat_plan_selects_the_documented_endpoint_for_each_case() {
    let public = hosted(&["93.184.216.34"]);
    let direct = ChatRequestFields {
        api_key: Some("key"),
        base_url: Some("https://api.example.com/v1"),
        ..ChatRequestFields::default()
    };
    let plan = chat_plan(direct, &public).unwrap();
    assert_eq!(plan.mode, ChatMode::DirectCredentials);
    assert!(matches!(plan.endpoint, ChatEndpoint::ValidatedDirect(_)));

    let defaulted = ChatRequestFields {
        api_key: Some("key"),
        model: Some("deepseek-chat"),
        ..ChatRequestFields::default()
    };
    let plan = chat_plan(defaulted, &no_dns()).unwrap();
    assert_eq!(
        plan.endpoint,
        ChatEndpoint::ProviderDefault("https://api.deepseek.com/v1")
    );

    // A session short-circuits before the URL guard: its endpoint is trusted
    // because it belongs to the caller's existing session.
    let resumed = ChatRequestFields {
        session: Some("session-1"),
        base_url: Some("http://127.0.0.1:11434/v1"),
        ..ChatRequestFields::default()
    };
    let plan = chat_plan(resumed, &no_dns()).unwrap();
    assert_eq!(plan.mode, ChatMode::ResumeSession);
    assert_eq!(plan.endpoint, ChatEndpoint::ExistingSession);

    let fallback = chat_plan(ChatRequestFields::default(), &no_dns()).unwrap();
    assert_eq!(fallback.mode, ChatMode::ConfiguredEndpoint);
    assert_eq!(fallback.endpoint, ChatEndpoint::ConfiguredEndpoint);

    let unknown = ChatRequestFields {
        api_key: Some("key"),
        model: Some("mystery-model"),
        ..ChatRequestFields::default()
    };
    assert_eq!(
        chat_plan(unknown, &no_dns()).unwrap_err(),
        ChatPlanError::UnknownProvider
    );
}

// ── Invariants 5: direct service dispatch, no path re-invocation ─────────────

#[test]
fn codex_routes_dispatch_directly_to_services_not_path_strings() {
    assert_eq!(CODEX_ROUTES.len(), 28);
    for route in CODEX_ROUTES {
        let plan = codex_dispatch(route);
        assert_eq!(plan.route, route);
        // A dispatch plan contains a service target, never a path to re-invoke.
        assert!(
            !format!("{plan:?}").contains("/api/"),
            "{route:?} carries a path"
        );
    }

    // The endpoints Python found with `_find_endpoint(router, method, path)`
    // now name their service directly.
    assert_eq!(
        codex_dispatch(DispatchRoute::MemoryList).service,
        ServiceTarget::Memory
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::MemoryAdd).service,
        ServiceTarget::Memory
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::MemoryDelete).service,
        ServiceTarget::Memory
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::CalendarList).service,
        ServiceTarget::Calendar
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::CalendarCreate).service,
        ServiceTarget::Calendar
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::CalendarDelete).service,
        ServiceTarget::Calendar
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::DocumentRead).service,
        ServiceTarget::Documents
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::DocumentCreate).service,
        ServiceTarget::Documents
    );
    assert_eq!(
        codex_dispatch(DispatchRoute::DocumentDelete).service,
        ServiceTarget::Documents
    );
}

#[test]
fn scope_predicates_match_the_python_scope_constants() {
    use odysseus_integrations::api_routes::{
        CALENDAR_READ_SCOPES, CALENDAR_WRITE_SCOPES, COOKBOOK_LAUNCH_SCOPES, COOKBOOK_READ_SCOPES,
        DOCUMENTS_READ_SCOPES, DOCUMENTS_WRITE_SCOPES, EMAIL_DRAFT_SCOPES, EMAIL_READ_SCOPES,
        EMAIL_SEND_SCOPES, MEMORY_READ_SCOPES, MEMORY_WRITE_SCOPES, TODO_READ_SCOPES,
        TODO_WRITE_SCOPES,
    };

    assert_eq!(
        TODO_READ_SCOPES,
        &[TokenScope::TodosRead, TokenScope::TodosWrite]
    );
    assert_eq!(TODO_WRITE_SCOPES, &[TokenScope::TodosWrite]);
    assert_eq!(
        EMAIL_READ_SCOPES,
        &[
            TokenScope::EmailRead,
            TokenScope::EmailDraft,
            TokenScope::EmailSend
        ]
    );
    assert_eq!(
        EMAIL_DRAFT_SCOPES,
        &[TokenScope::EmailDraft, TokenScope::EmailSend]
    );
    assert_eq!(EMAIL_SEND_SCOPES, &[TokenScope::EmailSend]);
    assert_eq!(
        MEMORY_READ_SCOPES,
        &[TokenScope::MemoryRead, TokenScope::MemoryWrite]
    );
    assert_eq!(MEMORY_WRITE_SCOPES, &[TokenScope::MemoryWrite]);
    assert_eq!(
        CALENDAR_READ_SCOPES,
        &[TokenScope::CalendarRead, TokenScope::CalendarWrite]
    );
    assert_eq!(CALENDAR_WRITE_SCOPES, &[TokenScope::CalendarWrite]);
    assert_eq!(
        DOCUMENTS_READ_SCOPES,
        &[TokenScope::DocumentsRead, TokenScope::DocumentsWrite]
    );
    assert_eq!(DOCUMENTS_WRITE_SCOPES, &[TokenScope::DocumentsWrite]);
    assert_eq!(
        COOKBOOK_READ_SCOPES,
        &[TokenScope::CookbookRead, TokenScope::CookbookLaunch]
    );
    assert_eq!(COOKBOOK_LAUNCH_SCOPES, &[TokenScope::CookbookLaunch]);

    assert!(ScopeRule::Any(TODO_READ_SCOPES).is_satisfied_by(&[TokenScope::TodosWrite]));
    assert!(!ScopeRule::Any(TODO_WRITE_SCOPES).is_satisfied_by(&[TokenScope::TodosRead]));
    let draft_document = codex_dispatch(DispatchRoute::EmailDraftDocument).scope_rule;
    assert!(matches!(draft_document, ScopeRule::All(_)));
    assert!(draft_document.is_satisfied_by(&[TokenScope::EmailDraft, TokenScope::DocumentsWrite]));
    assert!(!draft_document.is_satisfied_by(&[TokenScope::EmailSend, TokenScope::DocumentsWrite]));
    assert_eq!(
        codex_dispatch(DispatchRoute::Capabilities).scope_rule,
        ScopeRule::None
    );
}

#[test]
fn cookbook_routes_require_an_admin_cookie_for_session_callers() {
    for route in CODEX_ROUTES {
        let plan = codex_dispatch(route);
        assert_eq!(plan.auth == RouteAuth::AdminSession, route.is_cookbook());
    }
    assert!(DispatchRoute::CookbookServe.is_cookbook());
    assert!(!DispatchRoute::TodoList.is_cookbook());
}

#[test]
fn claude_serves_only_its_skill_bundle() {
    assert_eq!(CLAUDE_ROUTES.len(), 1);
    assert_eq!(CLAUDE_ROUTES[0], DispatchRoute::ClaudePluginZip);
    let plan = claude_dispatch(CLAUDE_ROUTES[0]);
    assert_eq!(
        plan.service,
        ServiceTarget::PluginBundle(PluginKind::ClaudeSkill)
    );
    assert_ne!(plan.service, ServiceTarget::PluginBundle(PluginKind::Codex));
    assert_eq!(
        plugin_archive_filename(PluginKind::ClaudeSkill),
        "odysseus-claude-skill.zip"
    );
    assert_eq!(
        plugin_archive_filename(PluginKind::Codex),
        "odysseus-codex-plugin.zip"
    );
}

// ── T2211: manifest and archive validation ───────────────────────────────────

fn codex_manifest() -> PluginManifest<'static> {
    PluginManifest {
        name: "odysseus",
        version: "0.1.1",
        description: "Connect Codex to a scoped Odysseus instance.",
        author_name: "Odysseus",
        skills_path: "./skills/",
        display_name: "Odysseus",
        short_description: "Use scoped Odysseus tools from Codex.",
        long_description: "Connects Codex terminal sessions to Odysseus through user-controlled scoped API tokens. Codex must use /api/codex/* endpoints so Odysseus Settings can enforce tool access.",
        developer_name: "Odysseus",
        category: "Productivity",
        capabilities: &["todos", "email", "scoped-api"],
        default_prompt: "Use Odysseus only through configured scoped access. Check capabilities before reading or writing data.",
    }
}

#[test]
fn a_valid_manifest_passes_and_each_required_claim_is_enforced() {
    let manifest = codex_manifest();
    assert_eq!(manifest.validate(), Ok(()));
    assert_eq!(
        REQUIRED_PLUGIN_CAPABILITIES,
        ["todos", "email", "scoped-api"]
    );

    let cases = [
        (
            PluginManifest {
                name: "other",
                ..manifest
            },
            ManifestError::Name,
        ),
        (
            PluginManifest {
                version: "v1",
                ..manifest
            },
            ManifestError::Version,
        ),
        (
            PluginManifest {
                description: "  ",
                ..manifest
            },
            ManifestError::EmptyField,
        ),
        (
            PluginManifest {
                skills_path: "../skills/",
                ..manifest
            },
            ManifestError::SkillsPath,
        ),
        (
            PluginManifest {
                category: "Games",
                ..manifest
            },
            ManifestError::Category,
        ),
        (
            PluginManifest {
                capabilities: &["todos", "email"],
                ..manifest
            },
            ManifestError::MissingCapability,
        ),
        (
            PluginManifest {
                default_prompt: "read all data",
                ..manifest
            },
            ManifestError::Prompt,
        ),
        (
            PluginManifest {
                long_description: "Connects to private internals directly.",
                ..manifest
            },
            ManifestError::Prompt,
        ),
    ];
    for (candidate, expected) in cases {
        assert_eq!(candidate.validate(), Err(expected), "{candidate:?}");
    }
}

#[test]
fn zip_entries_exclude_caches_path_escapes_and_foreign_bundle_metadata() {
    let codex = |path: &str| zip_entry_decision(PluginKind::Codex, path);
    assert_eq!(
        codex(".codex-plugin/plugin.json"),
        ZipEntryDecision::Include {
            archive_path: "odysseus/.codex-plugin/plugin.json".to_owned()
        }
    );
    assert_eq!(
        codex("skills/odysseus/SKILL.md"),
        ZipEntryDecision::Include {
            archive_path: "odysseus/skills/odysseus/SKILL.md".to_owned()
        }
    );
    for path in [
        "",
        "/etc/passwd",
        "../secret",
        "skills/../secret",
        "skills//SKILL.md",
        "__pycache__/x.py",
        "skills/odysseus/__pycache__/x.py",
        "skills/odysseus/x.pyc",
        "skills\\odysseus\\SKILL.md",
    ] {
        assert_eq!(
            codex(path),
            ZipEntryDecision::Exclude,
            "{path} must be skipped"
        );
    }

    let claude = |path: &str| zip_entry_decision(PluginKind::ClaudeSkill, path);
    assert_eq!(
        claude("skills/odysseus/SKILL.md"),
        ZipEntryDecision::Include {
            archive_path: "skills/odysseus/SKILL.md".to_owned()
        }
    );
    // Only the skills subtree is shipped into the Claude config directory.
    assert_eq!(claude("README.md"), ZipEntryDecision::Exclude);
    assert_eq!(
        claude(".codex-plugin/plugin.json"),
        ZipEntryDecision::Exclude
    );
    assert_eq!(claude("skills/odysseus/x.pyc"), ZipEntryDecision::Exclude);
}

// ── Invariant 2: GET /pair never mints ───────────────────────────────────────

#[test]
fn pair_get_only_renders_a_form_post_is_the_only_minter() {
    for route in COMPANION_ROUTES {
        assert_eq!(
            route.mints(),
            route == CompanionRoute::PairPost,
            "{route:?}"
        );
    }
    assert_eq!(CompanionRoute::PairGet.access(), CompanionAccess::PairForm);
    assert_eq!(
        CompanionRoute::PairPost.access(),
        CompanionAccess::MintPairingToken
    );
    assert_eq!(pair_request(HttpMethod::Get), CompanionAccess::PairForm);
    assert_eq!(
        pair_request(HttpMethod::Post),
        CompanionAccess::MintPairingToken
    );
    assert_ne!(
        pair_request(HttpMethod::Get),
        pair_request(HttpMethod::Post)
    );

    // GET and POST are two explicit registrations of the same public path.
    let pair_routes: Vec<&RouteSpec> = ROUTES
        .iter()
        .filter(|entry| entry.path() == "/api/companion/pair")
        .collect();
    assert_eq!(pair_routes.len(), 2);
    assert!(
        pair_routes
            .iter()
            .any(|entry| entry.method() == HttpMethod::Get)
    );
    assert!(
        pair_routes
            .iter()
            .any(|entry| entry.method() == HttpMethod::Post)
    );
    assert!(pair_routes.iter().all(|entry| entry.is_explicit_route()));
}

#[test]
fn companion_credential_gates_fail_closed() {
    let session = CompanionCredential::Session { is_admin: false };
    let admin = CompanionCredential::Session { is_admin: true };
    let chat_bearer = CompanionCredential::Bearer {
        scopes: &[" chat "],
    };
    let no_chat = CompanionCredential::Bearer {
        scopes: &["email:read"],
    };
    let empty_bearer = CompanionCredential::Bearer { scopes: &[] };

    for route in [CompanionRoute::Ping, CompanionRoute::Info] {
        assert!(route.permits(session));
        assert!(route.permits(admin));
        assert!(route.permits(chat_bearer));
        assert!(route.permits(empty_bearer));
        assert_eq!(route.access(), CompanionAccess::ReadOnly);
    }
    assert!(CompanionRoute::Models.permits(session));
    assert!(CompanionRoute::Models.permits(chat_bearer));
    assert!(!CompanionRoute::Models.permits(no_chat));
    assert!(!CompanionRoute::Models.permits(empty_bearer));
    assert_eq!(CompanionRoute::Models.access(), CompanionAccess::Models);

    for route in [CompanionRoute::PairGet, CompanionRoute::PairPost] {
        assert!(route.permits(admin));
        assert!(!route.permits(session));
        // Bearer tokens never reach the pairing surface, whatever their scope.
        assert!(!route.permits(chat_bearer));
        assert!(!route.permits(CompanionCredential::Bearer {
            scopes: &["chat", "admin"]
        }));
    }
}

#[test]
fn companion_model_rows_are_owner_scoped_and_legacy_shared_rows_are_visible() {
    assert!(owner_can_see(None, Some("alice")));
    assert!(owner_can_see(Some("alice"), Some("alice")));
    assert!(!owner_can_see(Some("bob"), Some("alice")));
    assert!(!owner_can_see(Some("alice"), None));
}

#[test]
fn pairing_payload_and_qr_source_keep_their_exact_contract() {
    assert_eq!(PAIRING_VERSION, 1);
    assert_eq!(
        pairing_payload_json("192.168.1.7", 7000, "ody_secret"),
        r#"{"v":1,"host":"192.168.1.7","port":7000,"token":"ody_secret"}"#
    );
    assert_eq!(
        pairing_payload_json("host.example", 443, r#"a"b\c"#),
        r#"{"v":1,"host":"host.example","port":443,"token":"a\"b\\c"}"#
    );

    let valid = format!("{QR_DATA_URI_PREFIX}aGVsbG8=");
    assert_eq!(qr_source(Some(&valid)), QrSource::DataUri(&valid));
    assert_eq!(qr_source(None), QrSource::Unavailable);
    assert_eq!(qr_source(Some(QR_DATA_URI_PREFIX)), QrSource::Unavailable);
    for bad in [
        "javascript:alert(1)",
        "https://example.test/qr.png",
        "data:image/svg+xml;base64,aGVsbG8=",
        "data:image/png;base64,not@base64",
        "data:image/png;base64,aGVsbG8=\n",
    ] {
        assert_eq!(qr_source(Some(bad)), QrSource::Unavailable, "{bad}");
    }
    assert_eq!(
        QrDataUri::from_png_data_uri("http://x"),
        Err(QrError::MissingPrefix)
    );
    assert_eq!(
        QrDataUri::from_png_data_uri(QR_DATA_URI_PREFIX),
        Err(QrError::EmptyPayload)
    );
}

// ── T2213: token scope normalization ─────────────────────────────────────────

#[test]
fn allowed_scopes_are_exactly_the_fourteen_ui_scopes() {
    let mut names: Vec<&str> = ALL_TOKEN_SCOPES
        .iter()
        .copied()
        .map(TokenScope::as_str)
        .collect();
    names.sort_unstable();
    let mut expected = vec![
        "calendar:read",
        "calendar:write",
        "chat",
        "cookbook:launch",
        "cookbook:read",
        "documents:read",
        "documents:write",
    ];
    expected.extend([
        "email:draft",
        "email:read",
        "email:send",
        "memory:read",
        "memory:write",
        "todos:read",
        "todos:write",
    ]);
    assert_eq!(names, expected);
    assert_eq!(DEFAULT_TOKEN_SCOPE, "chat");
    assert_eq!(
        TokenScope::from_wire("todos:write"),
        Some(TokenScope::TodosWrite)
    );
    assert_eq!(TokenScope::from_wire("nope"), None);
}

#[test]
fn scope_normalization_inserts_reads_before_writes_and_deduplicates() {
    assert_eq!(
        normalize_token_scopes(ScopeInput::Default).unwrap(),
        vec![TokenScope::Chat]
    );
    assert_eq!(
        normalize_token_scopes(ScopeInput::Delimited("todos:write")).unwrap(),
        vec![TokenScope::TodosRead, TokenScope::TodosWrite]
    );
    assert_eq!(
        normalize_token_scopes(ScopeInput::Delimited("chat todos:write, email:send")).unwrap(),
        vec![
            TokenScope::Chat,
            TokenScope::TodosRead,
            TokenScope::TodosWrite,
            TokenScope::EmailSend,
        ]
    );
    assert_eq!(
        normalize_token_scopes(ScopeInput::List(&["chat", "chat", "memory:write"])).unwrap(),
        vec![
            TokenScope::Chat,
            TokenScope::MemoryRead,
            TokenScope::MemoryWrite
        ]
    );
    assert_eq!(
        normalize_token_scopes(ScopeInput::Delimited("  ,  ")).unwrap(),
        vec![TokenScope::Chat]
    );
    assert_eq!(
        normalize_token_scopes(ScopeInput::Delimited("admin")).unwrap_err(),
        ScopeError::UnknownScope
    );
}

#[test]
fn all_four_token_profiles_expand_exactly() {
    assert_eq!(TOKEN_PROFILES.len(), 4);
    assert_eq!(scopes_for_profile("chat").unwrap(), vec![TokenScope::Chat]);
    assert_eq!(
        scopes_for_profile("codex_todos").unwrap(),
        vec![TokenScope::TodosRead, TokenScope::TodosWrite]
    );
    assert_eq!(
        scopes_for_profile("codex_documents").unwrap(),
        vec![TokenScope::DocumentsRead, TokenScope::DocumentsWrite]
    );
    assert_eq!(
        scopes_for_profile("codex_email_drafts").unwrap(),
        vec![
            TokenScope::EmailRead,
            TokenScope::EmailDraft,
            TokenScope::DocumentsRead,
            TokenScope::DocumentsWrite,
        ]
    );
    assert_eq!(
        scopes_for_profile("unknown"),
        Err(ScopeError::UnknownProfile)
    );
}

// ── Invariant 3 (api_call half) / T2215: no private integration target ───────

#[test]
fn an_integration_api_call_cannot_reach_a_private_ip() {
    for policy in [ApiCallPolicy::LocalFirst, ApiCallPolicy::BlockPrivate] {
        for url in [
            "http://169.254.169.254",
            "http://127.0.0.1",
            "http://[::1]",
            "http://[::ffff:169.254.169.254]",
        ] {
            let result = plan_api_call(url, "/items", &no_dns(), policy);
            assert!(
                result.is_err(),
                "{url} must never be reachable ({policy:?})"
            );
        }
        let result = plan_api_call(
            "http://metadata.attacker.example",
            "/latest/meta-data/",
            &hosted(&["169.254.169.254"]),
            policy,
        );
        assert!(result.is_err());
        // One bad record in an otherwise public answer set also fails closed.
        let result = plan_api_call(
            "http://api.example",
            "/items",
            &hosted(&["93.184.216.34", "169.254.169.254"]),
            policy,
        );
        assert!(result.is_err());
    }

    // The local-first default permits RFC-1918 integrations; the deployment
    // knob refuses them, without making a request in either arm.
    let private = "http://192.168.1.50";
    let local = plan_api_call(private, "/api/states", &no_dns(), ApiCallPolicy::LocalFirst);
    assert!(local.is_ok());
    let locked = plan_api_call(
        private,
        "/api/states",
        &no_dns(),
        ApiCallPolicy::BlockPrivate,
    );
    assert!(matches!(locked, Err(ApiCallRejection::UnsafeTarget(_))));

    let locked_host = plan_api_call(
        "http://internal.example",
        "/api",
        &hosted(&["10.1.2.3"]),
        ApiCallPolicy::BlockPrivate,
    );
    assert!(locked_host.is_err());
}

#[test]
fn a_permitted_call_is_pinned_to_the_validated_addresses() {
    let resolver = hosted(&["93.184.216.34", "198.51.100.7"]);
    let plan = plan_api_call(
        "http://rebinding.attacker.example",
        "/v1/items",
        &resolver,
        ApiCallPolicy::LocalFirst,
    )
    .unwrap();
    assert_eq!(plan.url(), "http://rebinding.attacker.example/v1/items");
    let destinations: Vec<_> = plan
        .pinned()
        .iter()
        .map(|pin| pin.socket_destination().to_string())
        .collect();
    assert_eq!(destinations, ["93.184.216.34", "198.51.100.7"]);
    for pin in plan.pinned() {
        assert_eq!(pin.sni_hostname(), "rebinding.attacker.example");
        assert_eq!(pin.host_header(), "rebinding.attacker.example");
    }
    assert_eq!(plan, plan.clone());
    assert_debug::<ApiCallPlan>();

    let public_literal = plan_api_call(
        "http://93.184.216.34",
        "/items",
        &no_dns(),
        ApiCallPolicy::BlockPrivate,
    )
    .unwrap();
    assert_eq!(
        public_literal.pinned()[0].socket_destination().to_string(),
        "93.184.216.34"
    );
}

#[test]
fn an_api_call_path_cannot_escape_its_base_url() {
    assert!(
        plan_api_call(
            "http://api.example",
            "/items?limit=1",
            &hosted(&["93.184.216.34"]),
            ApiCallPolicy::BlockPrivate
        )
        .is_ok()
    );
    for path in ["items", "https://evil.test/x", "/items#fragment"] {
        assert_eq!(
            plan_api_call(
                "http://api.example",
                path,
                &no_dns(),
                ApiCallPolicy::BlockPrivate
            )
            .unwrap_err(),
            ApiCallRejection::UnsafePath
        );
    }
}

#[test]
fn all_public_decision_types_are_debug() {
    assert_debug::<HttpMethod>();
    assert_debug::<RouteKind>();
    assert_debug::<RouteSpec>();
    assert_debug::<ChatMode>();
    assert_debug::<ChatRequestFields<'_>>();
    assert_debug::<ChatEndpoint>();
    assert_debug::<ChatPlanError>();
    assert_debug::<Provider>();
    assert_debug::<TokenScope>();
    assert_debug::<PluginKind>();
    assert_debug::<PluginManifest<'_>>();
    assert_debug::<ManifestError>();
    assert_debug::<ZipEntryDecision>();
    assert_debug::<CompanionRoute>();
    assert_debug::<CompanionCredential<'_>>();
    assert_debug::<CompanionAccess>();
    assert_debug::<QrError>();
    assert_debug::<QrSource<'_>>();
    assert_debug::<ScopeInput<'_>>();
    assert_debug::<ScopeError>();
    assert_debug::<ApiCallRejection>();
    assert_debug::<ApiCallPolicy>();
    assert_debug::<DispatchRoute>();
    assert_debug::<DispatchPlan>();
    assert_debug::<ServiceTarget>();
    assert_debug::<ScopeRule>();
}
