//! Behavioural tests for `odysseus_services::settings_policy`.
//!
//! Every test is pure: no clock, no socket, no filesystem, no network. The
//! mutation-critical cases are written so a stubbed or weakened policy fails
//! them — in particular the non-admin response must carry no secret anywhere
//! in its shape, and removing one component must be reported as a defect.

use odysseus_services::settings_policy::{
    BudgetError, CallerRole, DEFAULT_SETTINGS_PANEL_ID, Deadline, DeadlineDecision, ErrorCategory,
    FEATURE_TOGGLES, FeatureToggle, PANEL_COMPONENT_IDS, PanelAudience, PanelController,
    RETIRED_SETTING_KEYS, RegistryIssue, SETTINGS_GROUPS, SETTINGS_PANELS, ServiceStatus,
    SettingValue, SettingsGroupId, SettingsResponse, TimingBudget, Toggle, check_deadline,
    classify_error, deadlines, error_detail, feature_default, is_admin_managed_tab,
    is_admin_only_tab, is_retired_setting, is_secret_key, is_setting_overridden, merge_features,
    panel, panels_for_group, parse_settings, registry_is_valid, registry_issues, rollup_status,
    scrub_settings, search_panels, without_retired_settings,
};

fn text(value: &str) -> SettingValue {
    SettingValue::String(value.to_owned())
}

fn entry(key: &str, value: SettingValue) -> (String, SettingValue) {
    (key.to_owned(), value)
}

fn object(entries: Vec<(String, SettingValue)>) -> SettingValue {
    SettingValue::Object(entries)
}

fn all_strings(value: &SettingValue, out: &mut Vec<String>) {
    match value {
        SettingValue::String(contents) => out.push(contents.clone()),
        SettingValue::Array(items) => items.iter().for_each(|item| all_strings(item, out)),
        SettingValue::Object(entries) => {
            for (_, item) in entries {
                all_strings(item, out);
            }
        }
        SettingValue::Null | SettingValue::Bool(_) | SettingValue::Number(_) => {}
    }
}

// ─── T2100 — retired tombstone and raw-file overrides ────────────────────────

#[test]
fn retired_keys_are_hidden_from_generic_views_but_preserved() {
    assert_eq!(RETIRED_SETTING_KEYS, ["default_model_fallbacks"]);
    assert!(is_retired_setting("default_model_fallbacks"));
    assert!(!is_retired_setting("vision_model_fallbacks"));

    let stored = vec![
        entry(
            "default_model_fallbacks",
            object(vec![entry("model", text("private-model"))]),
        ),
        entry("tts_enabled", SettingValue::Bool(true)),
    ];
    let visible = without_retired_settings(&stored);
    assert_eq!(
        visible,
        vec![entry("tts_enabled", SettingValue::Bool(true))]
    );
    // The tombstone is a view boundary, not a destructive delete.
    assert_eq!(stored.len(), 2);
}

#[test]
fn override_detection_reads_the_raw_file_not_the_merged_config() {
    // The persisted value equals the shipped default, yet the key is present.
    let raw = r#"{"tts_enabled": true, "agent_max_rounds": 20, "vision_model": ""}"#;
    assert!(is_setting_overridden(Some(raw), "tts_enabled"));
    assert!(is_setting_overridden(Some(raw), "vision_model"));

    // A merged document that contains the default but not the saved key must
    // not be treated as an explicit override.
    assert!(!is_setting_overridden(Some(raw), "stt_enabled"));
    assert!(!is_setting_overridden(None, "tts_enabled"));
    assert!(!is_setting_overridden(Some("[]{"), "tts_enabled"));
    assert!(!is_setting_overridden(Some("[]"), "tts_enabled"));
    assert!(!is_setting_overridden(
        Some("{\"tts_enabled\": true,}"),
        "tts_enabled"
    ));
}

#[test]
fn raw_settings_parsing_is_deep_and_rejects_malformed_documents() {
    let raw = r#"{
        "keybinds": {"search": "ctrl+k", "cancel": "escape"},
        "fallbacks": [{"endpoint_id": "e1", "model": "m1"}, null, 3],
        "ratio": -1.25e2,
        "escaped\u005fkey": "line\nfeed"
    }"#;
    let parsed = parse_settings(raw).expect("valid settings document");
    assert_eq!(parsed[0].0, "keybinds");
    assert_eq!(
        parsed[0].1.get("search").and_then(SettingValue::as_str),
        Some("ctrl+k")
    );
    assert_eq!(parsed[1].0, "fallbacks");
    let SettingValue::Array(entries) = &parsed[1].1 else {
        unreachable!("fallbacks is an array");
    };
    assert_eq!(entries.len(), 3);
    assert_eq!(
        entries[0].get("model").and_then(SettingValue::as_str),
        Some("m1")
    );
    assert_eq!(entries[1], SettingValue::Null);
    assert!(parsed.iter().any(|(key, _)| key == "escaped_key"));

    for bad in [
        "",
        "true",
        "{\"a\": 01}",
        "{\"a\": 1,}",
        "{\"a\": \"unterminated}",
        "{\"a\": \"\\x\"}",
        "{\"a\": 1} trailing",
        "{\"a\": \"\\ud800\"}",
    ] {
        assert!(
            parse_settings(bad).is_none(),
            "accepted malformed JSON: {bad:?}"
        );
    }
}

// ─── T2102 — feature toggles ─────────────────────────────────────────────────

#[test]
fn the_eight_feature_toggles_and_their_defaults_are_exact() {
    let expected = [
        ("web_search", true),
        ("web_fetch", true),
        ("deep_research", false),
        ("memory", true),
        ("document_editor", true),
        ("rag", true),
        ("sensitive_filter", true),
        ("gallery", true),
    ];
    let actual = FEATURE_TOGGLES.map(|feature| (feature.name, feature.default.as_bool()));
    assert_eq!(actual, expected);
    assert_eq!(FEATURE_TOGGLES.len(), 8);
    for (name, enabled) in expected {
        assert_eq!(
            feature_default(name),
            Some(Toggle::from_bool(enabled)),
            "{name}"
        );
    }
    assert_eq!(feature_default("not_a_feature"), None);
}

#[test]
fn feature_merge_keeps_canonical_order_and_ignores_unknown_keys() {
    let saved = vec![
        ("deep_research".to_owned(), Toggle::Enabled),
        ("invented".to_owned(), Toggle::Enabled),
        ("gallery".to_owned(), Toggle::Disabled),
    ];
    let merged = merge_features(&saved);
    assert_eq!(merged.len(), 8);
    assert_eq!(
        merged,
        vec![
            ("web_search", Toggle::Enabled),
            ("web_fetch", Toggle::Enabled),
            ("deep_research", Toggle::Enabled),
            ("memory", Toggle::Enabled),
            ("document_editor", Toggle::Enabled),
            ("rag", Toggle::Enabled),
            ("sensitive_filter", Toggle::Enabled),
            ("gallery", Toggle::Disabled),
        ]
    );
    assert!(
        merged
            .iter()
            .all(|(name, _)| feature_default(name).is_some())
    );
}

// ─── T2109 — sensitive-content censor ────────────────────────────────────────

#[test]
fn secret_key_matching_is_style_agnostic_and_preserves_public_ids() {
    for secret in [
        "api_key",
        "openai_api_key",
        "z_apikey",
        "smtp_password",
        "smtp_pass",
        "db_pwd",
        "oauth_client_secret",
        "gh_access_token",
        "refresh_token",
        "x_credential",
        "privateKey",
        "apiKey",
        "accessToken",
        "refreshToken",
        "clientSecret",
        "hfToken",
        "api-key",
        "password",
        "token",
        "secret",
        "apikey",
        "key",
        "reminder_webhook_integration_id",
    ] {
        assert!(is_secret_key(secret), "not classified as secret: {secret}");
    }
    for public in [
        "google_pse_cx",
        "keybinds",
        "theme",
        "image_model",
        "default_endpoint_id",
        "search_result_count",
        "tts_enabled",
        "tokenId",
        "keyId",
    ] {
        assert!(!is_secret_key(public), "misclassified as secret: {public}");
    }
}

#[test]
fn censor_blanks_nested_and_list_secrets_without_damaging_preferences() {
    let settings = vec![
        entry("google_pse_cx", text("public-cx")),
        entry("keybinds", object(vec![entry("send", text("Enter"))])),
        entry(
            "email_account",
            object(vec![
                entry("host", text("imap.example")),
                entry("smtp_password", text("NESTED")),
            ]),
        ),
        entry(
            "providers",
            SettingValue::Array(vec![
                object(vec![entry("name", text("a")), entry("api_key", text("P1"))]),
                object(vec![
                    entry("name", text("b")),
                    entry("access_token", text("T2")),
                ]),
            ]),
        ),
    ];
    let scrubbed = scrub_settings(&settings);
    assert_eq!(scrubbed[0].1.as_str(), Some("public-cx"));
    assert_eq!(
        scrubbed[1].1.get("send").and_then(SettingValue::as_str),
        Some("Enter")
    );
    let account = &scrubbed[2].1;
    assert_eq!(
        account.get("host").and_then(SettingValue::as_str),
        Some("imap.example")
    );
    assert_eq!(
        account.get("smtp_password").and_then(SettingValue::as_str),
        Some("")
    );
    let SettingValue::Array(providers) = &scrubbed[3].1 else {
        unreachable!("providers is an array");
    };
    assert_eq!(
        providers[0].get("name").and_then(SettingValue::as_str),
        Some("a")
    );
    assert_eq!(
        providers[0].get("api_key").and_then(SettingValue::as_str),
        Some("")
    );
    assert_eq!(
        providers[1]
            .get("access_token")
            .and_then(SettingValue::as_str),
        Some("")
    );
}

#[test]
fn censor_preserves_types_empty_values_and_non_objects() {
    let scrubbed = scrub_settings(&[
        entry("api_key", text("")),
        entry("feature_key", SettingValue::Number(7.0)),
        entry("x_token", SettingValue::Null),
        entry("flagged", SettingValue::Bool(true)),
    ]);
    assert_eq!(scrubbed[0].1, text(""));
    assert_eq!(scrubbed[1].1, SettingValue::Number(7.0));
    assert_eq!(scrubbed[2].1, SettingValue::Null);
    assert_eq!(scrubbed[3].1, SettingValue::Bool(true));
    assert_eq!(scrub_settings(&[]), Vec::new());
}

// ─── T2112 — a non-admin never receives a secret ─────────────────────────────

fn settings_with_secrets() -> Vec<(String, SettingValue)> {
    vec![
        entry("tts_voice", text("alloy")),
        entry("brave_api_key", text("BRAVE-SENTINEL")),
        entry("smtp_password", text("SMTP-SENTINEL")),
        entry(
            "default_model_fallbacks",
            SettingValue::Array(vec![object(vec![entry("model", text("RETIRED-SENTINEL"))])]),
        ),
        entry(
            "email_account",
            object(vec![
                entry("account_name", text("work")),
                entry("smtp_password", text("NESTED-SENTINEL")),
            ]),
        ),
        entry(
            "providers",
            SettingValue::Array(vec![object(vec![
                entry("name", text("primary")),
                entry("api_key", text("LIST-SENTINEL")),
            ])]),
        ),
        entry("reminder_webhook_integration_id", text("WEBHOOK-SENTINEL")),
    ]
}

#[test]
fn non_admin_and_anonymous_responses_contain_no_secret_anywhere() {
    let stored = settings_with_secrets();
    for role in [CallerRole::NonAdmin, CallerRole::Anonymous] {
        let response = SettingsResponse::for_caller(&stored, role);
        let mut strings = Vec::new();
        for (_, value) in response.entries() {
            all_strings(value, &mut strings);
        }
        for sentinel in [
            "BRAVE-SENTINEL",
            "SMTP-SENTINEL",
            "NESTED-SENTINEL",
            "LIST-SENTINEL",
            "WEBHOOK-SENTINEL",
            "RETIRED-SENTINEL",
        ] {
            assert!(
                !strings.iter().any(|value| value == sentinel),
                "{role:?} received {sentinel}"
            );
        }
        assert_eq!(
            response.get("brave_api_key").and_then(SettingValue::as_str),
            Some("")
        );
        assert_eq!(
            response
                .get("email_account")
                .and_then(|value| value.get("smtp_password"))
                .and_then(SettingValue::as_str),
            Some("")
        );
        assert!(response.get("default_model_fallbacks").is_none());
        assert_eq!(
            response.get("tts_voice").and_then(SettingValue::as_str),
            Some("alloy")
        );
    }
}

#[test]
fn the_censor_is_part_of_the_response_shape_not_a_logging_side_effect() {
    let stored = settings_with_secrets();
    let admin = SettingsResponse::for_caller(&stored, CallerRole::Admin);
    let non_admin = SettingsResponse::for_caller(&stored, CallerRole::NonAdmin);

    // The same source document yields a full body for an admin and an exactly
    // scrubbed body for everyone else. Dropping the censor collapses these.
    assert_eq!(admin.entries(), &without_retired_settings(&stored)[..]);
    assert_eq!(
        non_admin.entries(),
        &scrub_settings(&without_retired_settings(&stored))[..]
    );
    assert_ne!(admin, non_admin);
    assert_eq!(
        admin.get("brave_api_key").and_then(SettingValue::as_str),
        Some("BRAVE-SENTINEL")
    );
    assert_eq!(
        non_admin
            .get("brave_api_key")
            .and_then(SettingValue::as_str),
        Some("")
    );
    assert!(admin.get("default_model_fallbacks").is_none());
}

// ─── T2110 — service-health timing ladder ────────────────────────────────────

#[test]
fn the_timing_ladder_is_strict_and_validates() {
    let budget = TimingBudget::default();
    assert_eq!(deadlines(budget), [4_000, 8_000, 10_000, 14_000]);
    assert_eq!(budget.concurrency, 8);
    assert_eq!(budget.validate(), Ok(()));

    let broken = [
        (
            TimingBudget {
                probe_timeout_ms: 0,
                ..budget
            },
            BudgetError::ZeroProbeTimeout,
        ),
        (
            TimingBudget {
                probe_timeout_ms: 8_000,
                ..budget
            },
            BudgetError::ProbeNotBelowFanout,
        ),
        (
            TimingBudget {
                fanout_ms: 10_000,
                ..budget
            },
            BudgetError::FanoutNotBelowSubsystem,
        ),
        (
            TimingBudget {
                subsystem_ms: 14_000,
                ..budget
            },
            BudgetError::SubsystemNotBelowAggregate,
        ),
        (
            TimingBudget {
                concurrency: 0,
                ..budget
            },
            BudgetError::ZeroConcurrency,
        ),
    ];
    for (candidate, expected) in broken {
        assert_eq!(candidate.validate(), Err(expected), "{candidate:?}");
    }
}

#[test]
fn an_expired_deadline_always_aborts_and_never_reports_ok() {
    let budget = TimingBudget::default();
    for deadline in [
        Deadline::Probe,
        Deadline::Fanout,
        Deadline::Subsystem,
        Deadline::Aggregate,
    ] {
        let limit = deadline.millis(budget);
        assert_eq!(
            check_deadline(deadline, limit - 1, budget),
            DeadlineDecision::Within
        );
        for elapsed in [limit, limit + 1] {
            assert_eq!(
                check_deadline(deadline, elapsed, budget),
                DeadlineDecision::Abort {
                    status: ServiceStatus::Down,
                    category: ErrorCategory::Timeout,
                },
                "{deadline:?} at {elapsed}ms"
            );
        }
    }

    let expired = [
        ServiceStatus::Down,
        ServiceStatus::Ok,
        ServiceStatus::Disabled,
    ];
    assert_ne!(rollup_status(expired), ServiceStatus::Ok);
}

#[test]
fn rollup_ignores_disabled_and_picks_the_worst_status() {
    assert_eq!(rollup_status([]), ServiceStatus::Ok);
    assert_eq!(
        rollup_status([
            ServiceStatus::Ok,
            ServiceStatus::Disabled,
            ServiceStatus::Degraded,
            ServiceStatus::Ok,
        ]),
        ServiceStatus::Degraded
    );
    assert_eq!(
        rollup_status([ServiceStatus::Degraded, ServiceStatus::Down]),
        ServiceStatus::Down
    );
    assert_eq!(
        rollup_status([ServiceStatus::Disabled, ServiceStatus::Disabled]),
        ServiceStatus::Ok
    );
}

#[test]
fn error_classification_uses_types_never_message_text() {
    for (type_name, module, expected) in [
        ("TimeoutError", "", ErrorCategory::Timeout),
        ("socket.timeout", "", ErrorCategory::Timeout),
        ("ConnectTimeout", "httpx", ErrorCategory::Timeout),
        ("SSLError", "ssl", ErrorCategory::TlsError),
        ("CertificateError", "", ErrorCategory::TlsError),
        ("gaierror", "socket", ErrorCategory::DnsError),
        (
            "ConnectionRefusedError",
            "",
            ErrorCategory::ConnectionRefused,
        ),
        ("ConnectError", "httpx", ErrorCategory::ConnectionRefused),
        ("error", "imaplib", ErrorCategory::AuthOrProtocolError),
        ("HTTPStatusError", "httpx", ErrorCategory::HttpError),
        ("ReadError", "httpx", ErrorCategory::NetworkError),
        ("ValueError", "", ErrorCategory::Error),
    ] {
        assert_eq!(
            classify_error(type_name, module),
            expected,
            "{type_name}/{module}"
        );
    }
    let detail = error_detail(ErrorCategory::Timeout);
    assert_eq!(detail, "probe timed out");
    assert!(!detail.contains("http://"));
    assert!(!detail.contains('@'));
}

// ─── T2113 — every registry panel has a component ────────────────────────────

#[test]
fn the_registry_has_exactly_five_groups_and_thirteen_panels() {
    assert_eq!(SETTINGS_GROUPS.len(), 5);
    assert_eq!(
        SETTINGS_GROUPS.map(|group| group.id.as_str()),
        [
            "models",
            "communications",
            "experience",
            "account",
            "administration"
        ]
    );
    assert_eq!(SETTINGS_PANELS.len(), 13);
    assert_eq!(
        SETTINGS_PANELS.map(|entry| entry.id),
        [
            "services",
            "added-models",
            "ai",
            "search",
            "integrations",
            "email",
            "reminders",
            "appearance",
            "shortcuts",
            "account",
            "tools",
            "users",
            "system",
        ]
    );
    assert_eq!(panels_for_group(SettingsGroupId::Administration).len(), 3);
    assert_eq!(panels_for_group(SettingsGroupId::Models).len(), 4);
    assert_eq!(panel("ai").map(|entry| entry.label), Some("AI Defaults"));
    assert!(panel("missing").is_none());
}

#[test]
fn every_registry_panel_has_a_matching_component() {
    assert_eq!(registry_issues(&PANEL_COMPONENT_IDS), Vec::new());
    assert!(registry_is_valid(&PANEL_COMPONENT_IDS));
    assert_eq!(PANEL_COMPONENT_IDS.len(), SETTINGS_PANELS.len());
}

#[test]
fn a_missing_component_is_reported_not_silently_accepted() {
    let missing = PANEL_COMPONENT_IDS
        .iter()
        .copied()
        .filter(|id| *id != "shortcuts")
        .collect::<Vec<_>>();
    assert_eq!(
        registry_issues(&missing),
        vec![RegistryIssue::MissingComponent("shortcuts")]
    );
    assert!(!registry_is_valid(&missing));
}

#[test]
fn orphan_and_duplicate_components_are_reported() {
    let mut with_orphan = PANEL_COMPONENT_IDS.to_vec();
    with_orphan.push("ghost");
    assert_eq!(
        registry_issues(&with_orphan),
        vec![RegistryIssue::OrphanComponent("ghost".to_owned())]
    );

    let mut with_duplicate = PANEL_COMPONENT_IDS.to_vec();
    with_duplicate.push("ai");
    assert_eq!(
        registry_issues(&with_duplicate),
        vec![RegistryIssue::DuplicateComponent("ai".to_owned())]
    );
}

#[test]
fn admin_managed_and_admin_only_sets_are_exact() {
    let managed = SETTINGS_PANELS
        .iter()
        .filter(|entry| entry.controller == PanelController::Admin)
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    assert_eq!(
        managed,
        [
            "services",
            "added-models",
            "integrations",
            "tools",
            "users",
            "system"
        ]
    );
    let admin_only = SETTINGS_PANELS
        .iter()
        .filter(|entry| entry.audience == PanelAudience::AdminOnly)
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    assert_eq!(admin_only, ["tools", "users", "system"]);
    for id in admin_only {
        assert!(is_admin_only_tab(id), "{id}");
        assert!(is_admin_managed_tab(id), "{id}");
    }
    assert!(!is_admin_managed_tab("missing"));
    assert!(!is_admin_only_tab("ai"));
}

#[test]
fn panel_search_hides_admin_only_panels_from_non_admins() {
    assert_eq!(
        search_panels("   ", true),
        Vec::<&odysseus_services::settings_policy::SettingsPanel>::new()
    );
    let user_hits = search_panels("  AGENT   tools ", false);
    assert_eq!(
        user_hits,
        Vec::<&odysseus_services::settings_policy::SettingsPanel>::new()
    );
    let admin_hits = search_panels("  AGENT   tools ", true);
    assert_eq!(admin_hits.len(), 1);
    assert_eq!(admin_hits[0].id, "tools");
    let email = search_panels("imap", false);
    assert_eq!(email.len(), 1);
    assert_eq!(email[0].id, "email");
}

#[test]
fn registry_constants_are_documented_and_feasible() {
    let _: FeatureToggle = FEATURE_TOGGLES[0];
    assert_eq!(DEFAULT_SETTINGS_PANEL_ID, "services");
    assert!(panel(DEFAULT_SETTINGS_PANEL_ID).is_some());
}
