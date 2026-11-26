//! T4367/T4371/T4372 decision regressions, transcribed from
//! `tests/test_model_routes.py` and `tests/test_model_capability_readers.py`.
//!
//! The module is included by path so these tests run before (and independently
//! of) the crate-root wiring; every decision in it is a pure function of its
//! arguments, so no HTTP server, session, clock or database is involved.

#![expect(
    unreachable_pub,
    reason = "module is included by path until lib.rs wires it"
)]
#![expect(
    dead_code,
    reason = "path-included module exposes decisions the test only samples"
)]

#[path = "../src/model_ops.rs"]
mod model_ops;

use std::{collections::BTreeSet, time::Duration};

use {
    model_ops::*,
    serde_json::{Map, Value, json},
};

fn boxed(ids: &[&str]) -> Vec<Box<str>> {
    ids.iter().map(|id| (*id).into()).collect()
}

// --- T4367: endpoint/test pre-validation and status ladder ---

#[test]
fn endpoint_kind_normalises_case_and_unknown_values() {
    assert_eq!(normalize_endpoint_kind(" LOCAL "), EndpointKind::Local);
    assert_eq!(normalize_endpoint_kind("Proxy"), EndpointKind::Proxy);
    assert_eq!(normalize_endpoint_kind("nonsense"), EndpointKind::Auto);
    assert_eq!(normalize_endpoint_kind(""), EndpointKind::Auto);
    assert_eq!(EndpointKind::Auto.as_str(), "auto");
}

#[test]
fn refresh_mode_defaults_to_manual_for_proxy_and_google_but_explicit_auto_wins() {
    assert_eq!(
        normalize_refresh_mode("", EndpointKind::Proxy, ""),
        RefreshMode::Manual
    );
    assert_eq!(
        normalize_refresh_mode("auto", EndpointKind::Proxy, ""),
        RefreshMode::Manual
    );
    assert_eq!(
        normalize_refresh_mode("manual", EndpointKind::Proxy, ""),
        RefreshMode::Manual
    );
    assert_eq!(
        normalize_refresh_mode("auto", EndpointKind::Api, ""),
        RefreshMode::Auto
    );
    let google = "https://generativelanguage.googleapis.com/v1beta/openai";
    assert_eq!(
        normalize_refresh_mode("", EndpointKind::Api, google),
        RefreshMode::Manual
    );
    assert_eq!(
        normalize_refresh_mode("auto", EndpointKind::Api, google),
        RefreshMode::Auto
    );
}

#[test]
fn classification_matches_private_ips_tailscale_and_dns_prefix_traps() {
    assert_eq!(
        classify_endpoint("http://localhost:1234", EndpointKind::Auto),
        EndpointCategory::Local
    );
    assert_eq!(
        classify_endpoint("http://127.0.0.1:8080/v1", EndpointKind::Auto),
        EndpointCategory::Local
    );
    assert_eq!(
        classify_endpoint("http://192.168.1.100:5000", EndpointKind::Auto),
        EndpointCategory::Local
    );
    assert_eq!(
        classify_endpoint("http://10.0.0.5:8000", EndpointKind::Auto),
        EndpointCategory::Local
    );
    assert_eq!(
        classify_endpoint("http://100.117.136.97:34521/v1", EndpointKind::Auto),
        EndpointCategory::Local
    );
    for host in [
        "10.example-cloud.com",
        "172.16.example-cloud.com",
        "192.168.example-cloud.com",
    ] {
        assert_eq!(
            classify_endpoint(&format!("https://{host}/v1"), EndpointKind::Auto),
            EndpointCategory::Api
        );
    }
    assert_eq!(
        classify_endpoint("https://api.openai.com/v1", EndpointKind::Auto),
        EndpointCategory::Api
    );
    assert_eq!(
        classify_endpoint("", EndpointKind::Auto),
        EndpointCategory::Api
    );
    assert_eq!(
        classify_endpoint("not-a-url", EndpointKind::Auto),
        EndpointCategory::Api
    );
    assert_eq!(
        classify_endpoint("http://100.117.136.97:34521/v1", EndpointKind::Proxy),
        EndpointCategory::Api
    );
    assert_eq!(
        classify_endpoint("https://api.openai.com/v1", EndpointKind::Local),
        EndpointCategory::Local
    );
    assert_eq!(
        classify_endpoint("[::1]:8080", EndpointKind::Auto),
        EndpointCategory::Api
    );
}

#[test]
fn explicit_timeout_follows_kind_and_discovery_category() {
    assert_eq!(parse_positive_int("0", 1, 60), None);
    assert_eq!(parse_positive_int("+7", 1, 60), Some(7));
    assert_eq!(parse_positive_int("999", 1, 60), Some(60));
    assert_eq!(
        explicit_model_list_timeout("http://localhost:11434", EndpointKind::Auto, ""),
        Duration::from_secs(15)
    );
    // The 3 s Ollama branch is unreachable for a parseable URL in Python:
    // `_classify_endpoint` calls it `api` first, so the 30 s branch wins.
    assert_eq!(
        explicit_model_list_timeout("https://ollama.com", EndpointKind::Auto, ""),
        Duration::from_secs(30)
    );
    assert_eq!(
        explicit_model_list_timeout("https://api.openai.com/v1", EndpointKind::Auto, ""),
        Duration::from_secs(30)
    );
    assert_eq!(
        explicit_model_list_timeout("http://localhost:1234", EndpointKind::Proxy, ""),
        Duration::from_secs(30)
    );
    assert_eq!(
        explicit_model_list_timeout("http://localhost:1234", EndpointKind::Local, "45"),
        Duration::from_secs(45)
    );
}

#[test]
fn endpoint_test_plan_rejects_empty_base_and_caps_ping_at_ten_seconds() {
    assert!(endpoint_test_plan("  ", "auto", "").is_none());
    let plan = endpoint_test_plan("http://localhost:1234/v1/models/", "auto", "").unwrap();
    assert_eq!(plan.base_url, "http://localhost:1234/v1");
    assert_eq!(plan.kind, EndpointKind::Auto);
    assert_eq!(plan.category, EndpointCategory::Local);
    assert_eq!(plan.list_timeout, Duration::from_secs(15));
    assert_eq!(plan.ping_timeout, Duration::from_secs(10));
    let api = endpoint_test_plan("https://api.openai.com/v1", "api", "").unwrap();
    assert_eq!(api.list_timeout, Duration::from_secs(30));
    assert_eq!(api.ping_timeout, Duration::from_secs(10));
}

#[test]
fn endpoint_test_status_prefers_models_then_loading_then_empty() {
    let models = boxed(&["gpt-4o"]);
    let result = endpoint_test_result(
        &models,
        Some(PingDecision {
            reachable: false,
            loading: false,
            error: Some("boom"),
        }),
    );
    assert!(result.online);
    assert_eq!(result.status, "online");
    assert_eq!(result.count, 1);
    assert_eq!(result.ping_error, Some("boom"));
    assert_eq!(
        endpoint_test_result(
            &[],
            Some(PingDecision {
                reachable: true,
                loading: true,
                error: None
            })
        )
        .status,
        "loading"
    );
    assert_eq!(
        endpoint_test_result(
            &[],
            Some(PingDecision {
                reachable: true,
                loading: false,
                error: None
            })
        )
        .status,
        "empty"
    );
    assert_eq!(endpoint_test_result(&[], None).status, "offline");
    assert!(!endpoint_test_result(&[], None).online);
}

#[test]
fn model_ids_dedupe_in_first_seen_order_and_drop_non_strings() {
    assert_eq!(parse_model_list(r#"["a", "b", "a"]"#), boxed(&["a", "b"]));
    assert_eq!(parse_model_list("a, b\nc"), boxed(&["a", "b", "c"]));
    assert_eq!(
        parse_model_ids(r#"["a", 7, null, "a", " b "]"#),
        boxed(&["a", "b"])
    );
    assert_eq!(
        merge_model_ids(&[&boxed(&["a", "b"]), &boxed(&["b", "c"])]),
        boxed(&["a", "b", "c"])
    );
}

#[test]
fn visible_models_hides_ids_and_prefers_the_mlx_shim_over_the_repo_id() {
    assert_eq!(
        visible_models(r#"["a","b","a"]"#, Some(r#"["b"]"#), None),
        boxed(&["a"])
    );
    let shim = "/some/.cache/odysseus/mlx-shims/deepseek-v4/flash";
    let repo = "mlx-community/deepseek-v4-flash-4bit";
    let visible = visible_models(&format!(r#"["{repo}","{shim}"]"#), None, None);
    assert_eq!(visible, boxed(&[shim]));
    // `[]` is a written allow-list meaning "show no models", not a fallback.
    assert!(has_explicit_pinned_models(Some("[]")));
    assert!(!has_explicit_pinned_models(None));
    assert!(has_explicit_pinned_models(Some(r#"["x"]"#)));
}

#[test]
fn api_pickers_use_an_allow_list_local_pickers_use_visible_models() {
    let api = picker_models(
        "https://openrouter.ai/api/v1",
        EndpointKind::Auto,
        r#"["a","b"]"#,
        Some(r#"["b"]"#),
        None,
    );
    assert_eq!(api.visible, boxed(&["a"]));
    assert_eq!(api.pinned, boxed(&["a"]));
    assert!(picker_requires_pinning(
        "https://openrouter.ai/api/v1",
        EndpointKind::Auto
    ));
    let local = picker_models(
        "http://localhost:1234",
        EndpointKind::Auto,
        r#"["a","b"]"#,
        Some(r#"["b"]"#),
        None,
    );
    assert_eq!(local.visible, boxed(&["a"]));
    assert!(!picker_requires_pinning(
        "http://localhost:1234",
        EndpointKind::Auto
    ));
    let explicit = picker_models(
        "https://api.openai.com/v1",
        EndpointKind::Api,
        r#"["a","b"]"#,
        None,
        Some(r#"["b"]"#),
    );
    assert_eq!(explicit.visible, boxed(&["b"]));
}

#[test]
fn endpoint_cleanup_preserves_legacy_default_fallback_data() {
    let mut settings: Map<String, Value> = json!({
        "default_endpoint_id": "dead",
        "default_model": "primary",
        "default_model_fallbacks": [
            {"endpoint_id": "dead", "model": "fallback-a"},
            {"endpoint_id": "keep", "model": "fallback-b"}
        ],
        "foreground_model_fallbacks": [{"endpoint_id": "dead", "model": "foreground"}],
        "utility_model_fallbacks": [{"endpoint_id": "dead", "model": "utility"}],
        "vision_model_fallbacks": [{"endpoint_id": "dead", "model": "vision"}],
        "stt_provider": "endpoint:dead",
        "stt_model": "whisper"
    })
    .as_object()
    .unwrap()
    .clone();
    let expected = vec![
        "Default Model",
        "Foreground Model Fallbacks",
        "Utility Model Fallbacks",
        "Vision Model Fallbacks",
        "Speech to Text",
    ];
    assert_eq!(settings_using_endpoint(&settings, "dead", true), expected);
    assert_eq!(
        clear_settings_for_endpoint(&mut settings, "dead", true),
        expected
    );
    assert_eq!(settings["default_endpoint_id"], "");
    assert_eq!(settings["default_model"], "");
    assert_eq!(
        settings["default_model_fallbacks"][0]["endpoint_id"],
        "dead"
    );
    assert_eq!(
        settings["foreground_model_fallbacks"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(settings["stt_provider"], "disabled");
    assert_eq!(settings["stt_model"], "base");
}

#[test]
fn user_pref_cleanup_updates_scoped_namespaces_but_not_legacy_fallbacks() {
    let mut prefs = json!({
        "foreground_model_fallbacks": [{"endpoint_id": "dead", "model": "ownerless"}],
        "default_model_fallbacks": [{"endpoint_id": "dead", "model": "legacy"}],
        "_users": {
            "alice": {
                "utility_endpoint_id": "dead",
                "utility_model": "utility",
                "foreground_model_fallbacks": [{"endpoint_id": "dead", "model": "foreground"}]
            },
            "bob": {"default_endpoint_id": "keep"}
        }
    });
    assert_eq!(clear_user_pref_endpoint_refs(&mut prefs, "dead"), 2);
    assert_eq!(
        prefs["foreground_model_fallbacks"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(prefs["default_model_fallbacks"][0]["endpoint_id"], "dead");
    assert_eq!(prefs["_users"]["alice"]["utility_endpoint_id"], "");
    assert_eq!(prefs["_users"]["alice"]["utility_model"], "");
    assert_eq!(prefs["_users"]["bob"]["default_endpoint_id"], "keep");

    let mut legacy = json!({"default_model_fallbacks": [{"endpoint_id": "dead"}]});
    assert_eq!(clear_user_pref_endpoint_refs(&mut legacy, "dead"), 0);
}

#[test]
fn session_url_match_covers_base_chat_variants_and_prefixes() {
    assert!(session_uses_endpoint_url(
        "http://localhost:1234/v1",
        "http://localhost:1234/v1/models"
    ));
    assert!(session_uses_endpoint_url(
        "http://localhost:1234/v1/chat/completions",
        "http://localhost:1234/v1"
    ));
    assert!(!session_uses_endpoint_url(
        "http://other:1234/v1",
        "http://localhost:1234/v1"
    ));
    assert!(!session_uses_endpoint_url("", "http://localhost:1234/v1"));
    let tools = tool_toggles(&["zeta", "alpha"], &BTreeSet::from(["alpha"]));
    assert_eq!(tools[0].id.as_ref(), "alpha");
    assert!(!tools[0].enabled);
    assert!(tools[1].enabled);
}

#[test]
fn endpoint_patch_toggles_on_empty_body_and_bounds_numeric_fields() {
    let base = EndpointState {
        id: "e1".into(),
        name: "old".into(),
        model_type: "llm".into(),
        base_url: "http://localhost:1234/v1".into(),
        api_key: Some("secret".into()),
        is_enabled: true,
        supports_tools: None,
        pinned_models: None,
        hidden_models: None,
        endpoint_kind: EndpointKind::Auto,
        refresh_mode: RefreshMode::Auto,
        refresh_interval: None,
        refresh_timeout: None,
    };
    let mut toggled = base.clone();
    apply_endpoint_patch(&mut toggled, &Map::new());
    assert!(!toggled.is_enabled);

    let mut patched = base;
    let body = json!({
        "name": "  ",
        "model_type": " vlm ",
        "supports_tools": "true",
        "is_enabled": "yes",
        "endpoint_kind": "PROXY",
        "model_refresh_interval": 5,
        "model_refresh_timeout": "999",
        "api_key": "  ",
        "base_url": "http://localhost:1234/v1/models/"
    })
    .as_object()
    .unwrap()
    .clone();
    apply_endpoint_patch(&mut patched, &body);
    assert_eq!(patched.name, "old");
    assert_eq!(patched.model_type, "vlm");
    assert_eq!(patched.supports_tools, Some(true));
    assert!(patched.is_enabled);
    assert_eq!(patched.endpoint_kind, EndpointKind::Proxy);
    assert_eq!(patched.refresh_interval, None);
    assert_eq!(patched.refresh_timeout, Some(60));
    assert_eq!(patched.api_key, None);
    assert_eq!(patched.base_url, "http://localhost:1234/v1");
}

#[test]
fn default_chat_never_leaks_a_global_pick_to_a_regular_user() {
    let endpoints = [
        ChatEndpoint {
            id: "admin-ep".into(),
            base_url: "https://api.openai.com/v1".into(),
            owner: None,
            enabled: true,
            cached_models: r#"["gpt-4o"]"#.into(),
            hidden_models: None,
            pinned_models: None,
        },
        ChatEndpoint {
            id: "mine".into(),
            base_url: "http://localhost:1234".into(),
            owner: Some("alice".into()),
            enabled: true,
            cached_models: r#"["local-model","hidden"]"#.into(),
            hidden_models: Some(r#"["hidden"]"#.into()),
            pinned_models: None,
        },
    ];
    let input = DefaultChatInput {
        user: "alice",
        is_admin: false,
        share_defaults: false,
        user_endpoint_id: "",
        user_model: "",
        global_endpoint_id: "admin-ep",
        global_model: "gpt-4o",
    };
    let decision = resolve_default_chat(input, &endpoints);
    assert_eq!(decision.endpoint_id, "mine");
    assert_eq!(decision.model, "local-model");
    assert_eq!(
        decision.endpoint_url,
        "http://localhost:1234/chat/completions"
    );

    // Sharing the global default still cannot resolve a foreign/shared row.
    let shared = DefaultChatInput {
        user: "alice",
        is_admin: false,
        share_defaults: true,
        user_endpoint_id: "admin-ep",
        user_model: "gpt-4o",
        ..input
    };
    assert_eq!(resolve_default_chat(shared, &endpoints).endpoint_id, "mine");

    // An admin resolves globals, including shared endpoints.
    let admin = DefaultChatInput {
        user: "root",
        is_admin: true,
        share_defaults: false,
        user_endpoint_id: "",
        user_model: "",
        global_endpoint_id: "admin-ep",
        global_model: "gpt-4o",
    };
    assert_eq!(
        resolve_default_chat(admin, &endpoints).endpoint_id,
        "admin-ep"
    );
    assert_eq!(resolve_default_chat(admin, &[]).endpoint_id, "");
}

// --- T4371: provider cache TTL and limits derivation ---

#[test]
fn provider_cache_is_strictly_under_thirty_seconds_and_refresh_forces_load() {
    assert_eq!(PROVIDER_CACHE_TTL, Duration::from_secs(30));
    assert_eq!(
        provider_cache_decision(false, Some(100), 129),
        ProviderCacheDecision::ServeCached
    );
    assert_eq!(
        provider_cache_decision(false, Some(100), 130),
        ProviderCacheDecision::Load
    );
    assert_eq!(
        provider_cache_decision(false, None, 100),
        ProviderCacheDecision::Load
    );
    assert_eq!(
        provider_cache_decision(true, Some(100), 101),
        ProviderCacheDecision::Load
    );
}

#[test]
fn lmstudio_limits_prefer_loaded_context_and_pin_the_maximum() {
    let raw = json!({
        "loaded_instances": [
            {"context_length": 8192},
            {"config": {"context_length": 4096}}
        ],
        "max_context_length": 262_144
    });
    let limits = limits_from_lmstudio(&raw);
    assert_eq!(limits.context_tokens, Some(4096));
    assert_eq!(limits.max_context_tokens, Some(262_144));

    let explicit = json!({"loaded_context_length": 16384, "max_context_length": 32768});
    assert_eq!(
        limits_from_lmstudio(&explicit),
        ModelLimits {
            context_tokens: Some(16384),
            max_context_tokens: Some(32768),
            ..ModelLimits::default()
        }
    );
    // A maximum equal to the context is not repeated as a maximum.
    let equal = json!({"contextLength": 4096, "maxContextLength": 4096});
    assert_eq!(limits_from_lmstudio(&equal).max_context_tokens, None);
    // Non-positive and non-numeric limits are absent, not zero.
    assert_eq!(
        limits_from_lmstudio(&json!({"context_length": -1, "max_context_length": "abc"})),
        ModelLimits::default()
    );
}

#[test]
fn openrouter_limits_follow_field_priority_and_per_request_keys() {
    let raw = json!({
        "architecture": {"context_length": 200_000},
        "top_provider": {"max_completion_tokens": 8192},
        "per_request_limits": {"prompt_tokens": 4000, "completion_tokens": "0"}
    });
    let limits = limits_from_model(&raw);
    assert_eq!(LimitReader::for_payload(&raw), LimitReader::OpenRouter);
    assert_eq!(limits.context_tokens, Some(200_000));
    assert_eq!(limits.output_tokens, Some(8192));
    assert_eq!(limits.per_request, vec![("prompt_tokens".into(), 4000)]);
    let overridden = json!({"context_length": 128_000, "max_context_length": 256_000});
    // Both keys map to `context_tokens`; the later one wins in this reader.
    assert_eq!(
        limits_from_openrouter(&overridden).context_tokens,
        Some(256_000)
    );
}

#[test]
fn llamacpp_props_fall_back_to_slot_contexts_and_slot_count() {
    let raw = json!({"default_generation_settings": {}, "total_slots": 4});
    let slots = json!([{"n_ctx": 8192}, {"n_ctx": 4096}]);
    let limits = limits_from_llamacpp_props(&raw, Some(&slots));
    assert_eq!(limits.context_tokens, Some(4096));
    assert_eq!(limits.parallel_slots, Some(4));
    let no_total = json!({"default_generation_settings": {"n_ctx": 16384}});
    assert_eq!(
        limits_from_llamacpp_props(&no_total, Some(&json!([]))).parallel_slots,
        None
    );
    assert_eq!(
        limits_from_llamacpp_props(
            &json!({"meta": {"n_ctx_train": 131_072, "n_params": 7, "size": 99}}),
            None
        )
        .training_context_tokens,
        Some(131_072)
    );
}

#[test]
fn generic_model_record_still_yields_context_tokens() {
    // LM Studio's `data[]` records have no shape marker: the merged fallback
    // is what stops the capabilities route from emitting a null context.
    let raw = json!({"id": "local-gemma", "type": "llm", "context_length": 16384, "max_context_length": 32768});
    assert_eq!(LimitReader::for_payload(&raw), LimitReader::Unknown);
    let limits = limits_from_model(&raw);
    assert_eq!(limits.context_tokens, Some(16384));
    assert_eq!(limits.max_context_tokens, Some(32768));
}

// --- T4372: probe SSE decision table ---

#[test]
fn chat_model_filter_keeps_audio_preview_but_drops_image_and_realtime() {
    assert!(is_chat_model("gpt-4o-audio-preview"));
    assert!(is_chat_model("llama3"));
    for id in [
        "dall-e-3",
        "tts-1",
        "whisper-1",
        "text-embedding-3-small",
        "gpt-image-1",
        "sora-1",
        "gpt-4o-realtime-preview",
        "gpt-audio",
        "gpt-3.5-turbo-instruct",
        "codex-mini",
        "bge-large",
    ] {
        assert!(!is_chat_model(id), "{id} should not be probed as chat");
    }
}

#[test]
fn probe_stream_starts_counts_results_and_ends_with_done() {
    let target = ProbeTarget {
        name: "local",
        discovered: 3,
        models: vec![
            ("ok-model".into(), ProbeOutcome::ok(42)),
            ("bad-model".into(), ProbeOutcome::fail("HTTP 500")),
        ],
    };
    let events = probe_all_events(&[target]);
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[0],
        ProbeEvent::Start {
            endpoint: "local".into(),
            model_count: 2,
            skipped: 1,
            error: None
        }
    );
    assert_eq!(events[1].kind(), "probe_result");
    assert_eq!(
        events[3],
        ProbeEvent::Done {
            total: 2,
            ok: 1,
            hidden: None
        }
    );
}

#[test]
fn an_offline_endpoint_emits_an_error_start_and_no_results() {
    let target = ProbeTarget {
        name: "dead",
        discovered: 0,
        models: vec![],
    };
    let events = probe_all_events(&[target]);
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0],
        ProbeEvent::Start {
            endpoint: "dead".into(),
            model_count: 0,
            skipped: 0,
            error: Some("No models found or endpoint offline".into()),
        }
    );
    assert_eq!(
        events[1],
        ProbeEvent::Done {
            total: 0,
            ok: 0,
            hidden: None
        }
    );
    assert_eq!(empty_probe_events().len(), 1);
}

#[test]
fn single_endpoint_done_reports_all_discovered_models_and_hidden_count() {
    let target = ProbeTarget {
        name: "ep",
        discovered: 3,
        models: vec![
            ("good".into(), ProbeOutcome::ok(5)),
            ("timed".into(), ProbeOutcome::timeout(8)),
        ],
    };
    let events = probe_endpoint_event(&target);
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[3],
        ProbeEvent::Done {
            total: 3,
            ok: 1,
            hidden: Some(1)
        }
    );
    assert_eq!(events[2].kind(), "probe_result");
}

#[test]
fn sse_frames_have_exact_event_shapes() {
    let frame = ProbeEvent::Start {
        endpoint: "ep".into(),
        model_count: 2,
        skipped: 1,
        error: None,
    }
    .sse_frame();
    assert!(frame.starts_with("data: "));
    assert!(frame.ends_with("\n\n"));
    let value: Value = serde_json::from_str(frame[6..frame.len() - 2].trim()).unwrap();
    assert_eq!(
        value,
        json!({"type": "probe_start", "endpoint": "ep", "model_count": 2, "skipped": 1})
    );

    let result = ProbeEvent::Result {
        endpoint: "ep".into(),
        model: "m".into(),
        outcome: ProbeOutcome::timeout(8),
    };
    let frame = result.sse_frame();
    let value: Value = serde_json::from_str(frame[6..frame.len() - 2].trim()).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "probe_result", "model": "m", "endpoint": "ep",
            "status": "timeout", "latency_ms": 8000, "error": "Timed out (8s)"
        })
    );

    let done = ProbeEvent::Done {
        total: 5,
        ok: 3,
        hidden: None,
    }
    .sse_frame();
    let value: Value = serde_json::from_str(done[6..done.len() - 2].trim()).unwrap();
    assert_eq!(value, json!({"type": "probe_done", "total": 5, "ok": 3}));
    let hidden = ProbeEvent::Done {
        total: 5,
        ok: 3,
        hidden: Some(2),
    }
    .sse_frame();
    let value: Value = serde_json::from_str(hidden[6..hidden.len() - 2].trim()).unwrap();
    assert_eq!(
        value,
        json!({"type": "probe_done", "total": 5, "ok": 3, "hidden": 2})
    );
}

#[test]
fn probe_request_validation_filters_disabled_and_unknown_ids() {
    let endpoints = [
        ProbeEndpoint {
            id: "a",
            name: "A",
            enabled: true,
        },
        ProbeEndpoint {
            id: "b",
            name: "B",
            enabled: false,
        },
    ];
    assert_eq!(
        probe_request_decision(None, &endpoints),
        ProbeRequestDecision::Selected(0)
    );
    assert_eq!(
        probe_request_decision(Some("b"), &endpoints),
        ProbeRequestDecision::NotFound
    );
    assert_eq!(
        probe_request_decision(Some("nope"), &endpoints),
        ProbeRequestDecision::NotFound
    );
    assert_eq!(
        probe_request_decision(None, &[]),
        ProbeRequestDecision::Empty
    );
}

#[test]
fn truthy_matches_python_form_boolean() {
    assert!(truthy(" YES "));
    assert!(truthy("on"));
    assert!(!truthy("no"));
    assert!(!truthy(""));
}
