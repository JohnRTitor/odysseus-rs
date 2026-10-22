//! The Anthropic Messages API request body.
//!
//! Ports the assertions of Python's `tests/test_llm_core_anthropic_cache.py`,
//! `tests/test_llm_core_anthropic_temp_clamp.py` and
//! `tests/test_llm_core_anthropic_temp_omit.py`.
//!
//! No network, no clock, no database: every case here is a pure function of its
//! arguments, which is the point — the Python versions of these builders sit
//! behind `httpx` calls, and the provider contract is exactly what breaks.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use odysseus_llm::payloads::{
    anthropic_rejects_temperature, build_anthropic_headers, build_anthropic_payload,
};

/// The canonical conversation every Anthropic case starts from.
fn conversation() -> Vec<Value> {
    vec![
        json!({"role": "system", "content": "sys"}),
        json!({"role": "user", "content": "hi"}),
    ]
}

/// The temperature the payload ended up with, if it carries one.
fn temperature(payload: &Value) -> Option<f64> {
    payload.get("temperature").and_then(Value::as_f64)
}

#[test]
fn the_basic_payload_is_exactly_the_expected_json() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &conversation(),
        Some(0.0),
        Some(1000),
        true,
        &[],
    );

    assert_eq!(
        serde_json::to_string(&payload).expect("payload serialises"),
        r#"{"max_tokens":1000,"messages":[{"content":"hi","role":"user"}],"model":"claude-3-5-sonnet","stream":true,"system":[{"text":"sys","type":"text"}],"temperature":0.0}"#
    );
    assert_eq!(
        payload,
        json!({
            "model": "claude-3-5-sonnet",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 1000,
            "temperature": 0.0,
            "stream": true,
            "system": [{"type": "text", "text": "sys"}],
        })
    );
}

#[test]
fn the_max_tokens_cap_falls_back_to_4096() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &conversation(),
        Some(0.0),
        None,
        false,
        &[],
    );
    assert_eq!(payload["max_tokens"], json!(4096));

    let zero = build_anthropic_payload(
        "claude-3-5-sonnet",
        &conversation(),
        Some(0.0),
        Some(0),
        false,
        &[],
    );
    assert_eq!(zero["max_tokens"], json!(4096));
}

#[test]
fn a_temperature_above_one_is_clamped_to_one() {
    // The shipped "Nietzsche" preset uses 1.2 and the UI slider reaches 2.0;
    // Anthropic answers HTTP 400 for anything above 1.0.
    for requested in [1.2, 2.0] {
        let payload = build_anthropic_payload(
            "claude-x",
            &[json!({"role": "user", "content": "hi"})],
            Some(requested),
            Some(100),
            false,
            &[],
        );
        assert_eq!(temperature(&payload), Some(1.0), "requested {requested}");
    }
}

#[test]
fn a_temperature_in_range_is_unchanged() {
    for requested in [0.0, 0.7, 1.0] {
        let payload = build_anthropic_payload(
            "claude-x",
            &[json!({"role": "user", "content": "hi"})],
            Some(requested),
            Some(100),
            false,
            &[],
        );
        assert_eq!(
            temperature(&payload),
            Some(requested),
            "requested {requested}"
        );
    }
}

#[test]
fn a_temperature_below_zero_is_clamped_to_zero() {
    let payload = build_anthropic_payload(
        "claude-x",
        &[json!({"role": "user", "content": "hi"})],
        Some(-0.5),
        Some(100),
        false,
        &[],
    );
    assert_eq!(temperature(&payload), Some(0.0));
}

#[test]
fn an_absent_temperature_leaves_no_field_at_all() {
    let payload = build_anthropic_payload(
        "claude-x",
        &[json!({"role": "user", "content": "hi"})],
        None,
        Some(100),
        false,
        &[],
    );
    assert!(
        payload.get("temperature").is_none(),
        "a missing temperature must not be sent as null: {payload}"
    );
}

#[test]
fn opus_4_7_and_later_reject_the_temperature_field() {
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-4-8-20260101",  // a dated snapshot suffix
        "claude-opus-4-7-20260201",  // a dated 4.7 snapshot
        "anthropic/claude-opus-4-7", // a provider-prefixed id
        "claude-opus-4-10",          // a future minor
        "claude-opus-5-0",           // a future major
        // A missing minor reads as `.0`, so these are 4.7-or-later too.
        "claude-opus-5",
        "claude-opus-5-20260101",
        "anthropic/claude-opus-5",
        "claude-opus-6",
    ] {
        assert!(
            anthropic_rejects_temperature(model),
            "{model} must reject the temperature field"
        );
    }
}

#[test]
fn older_claude_models_keep_the_temperature_field() {
    for model in [
        "claude-opus-4-6",
        "claude-opus-4-5",
        "claude-opus-4-1",
        "claude-opus-4-0",
        "claude-opus-4",          // a bare major
        "claude-opus-4-20250514", // a dated 4.0 id: the date is not a minor
        "claude-opus-4-1-20250805",
        "claude-opus-4-6-20251201",
        "claude-sonnet-4-6",
        "claude-3-5-sonnet",
        "claude-3-opus-20240229", // the date sits right after "opus-"
        "claude-haiku-4-5",
        "claude-x",
        "octopus-4-8", // "opus" only as a substring of another word
        "myproxy/octopus-4-8",
        "",
    ] {
        assert!(
            !anthropic_rejects_temperature(model),
            "{model} must keep the temperature field"
        );
    }
}

#[test]
fn the_payload_omits_the_temperature_for_opus_4_7_and_later() {
    // The endpoint probe sends temperature=0; on Opus 4.7+ that field must be gone.
    let payload = build_anthropic_payload(
        "claude-opus-4-8",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.0),
        Some(100),
        false,
        &[],
    );
    assert!(payload.get("temperature").is_none(), "{payload}");
}

#[test]
fn the_payload_keeps_the_temperature_for_older_models() {
    let payload = build_anthropic_payload(
        "claude-opus-4-6",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.3),
        Some(100),
        false,
        &[],
    );
    assert_eq!(temperature(&payload), Some(0.3));

    // The older models keep the [0, 1] clamp.
    let clamped = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({"role": "user", "content": "hi"})],
        Some(1.2),
        Some(100),
        false,
        &[],
    );
    assert_eq!(temperature(&clamped), Some(1.0));
}

#[test]
fn the_payload_keeps_the_temperature_for_a_dated_opus_4_0() {
    let payload = build_anthropic_payload(
        "claude-opus-4-20250514",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.5),
        Some(100),
        false,
        &[],
    );
    assert_eq!(temperature(&payload), Some(0.5));
}

#[test]
fn an_agentic_request_caches_the_system_prompt_and_the_last_tool() {
    let tools = vec![
        json!({"type": "function", "function": {"name": "a", "description": "x", "parameters": {}}}),
        json!({"type": "function", "function": {"name": "b", "description": "y", "parameters": {}}}),
    ];
    let payload = build_anthropic_payload(
        "claude",
        &conversation(),
        Some(0.0),
        Some(1000),
        true,
        &tools,
    );

    let system = payload["system"].as_array().expect("system is an array");
    assert_eq!(
        system[0]["cache_control"],
        json!({"type": "ephemeral"}),
        "the system prefix must be cached"
    );

    let converted = payload["tools"].as_array().expect("tools is an array");
    assert!(
        converted[0].get("cache_control").is_none(),
        "only the LAST tool is a breakpoint"
    );
    assert_eq!(
        converted[1]["cache_control"],
        json!({"type": "ephemeral"}),
        "the last tool must be a breakpoint"
    );

    let breakpoints = system
        .iter()
        .filter(|block| block.get("cache_control").is_some())
        .count()
        + converted
            .iter()
            .filter(|tool| tool.get("cache_control").is_some())
            .count();
    assert_eq!(breakpoints, 2, "exactly two cache breakpoints");
}

#[test]
fn a_tiny_tool_less_prompt_is_not_cached() {
    let payload =
        build_anthropic_payload("claude", &conversation(), Some(0.0), Some(1000), true, &[]);

    let system = payload["system"].as_array().expect("system is an array");
    assert!(system[0].get("cache_control").is_none(), "{payload}");
}

#[test]
fn a_large_system_prompt_is_cached_on_its_own() {
    let payload = build_anthropic_payload(
        "claude",
        &[json!({"role": "system", "content": "z".repeat(5000)})],
        Some(0.0),
        Some(1000),
        true,
        &[],
    );

    let system = payload["system"].as_array().expect("system is an array");
    assert_eq!(system[0]["cache_control"], json!({"type": "ephemeral"}));
}

#[test]
fn an_openai_tool_result_becomes_an_anthropic_tool_result_block() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({
            "role": "tool",
            "tool_call_id": "call_0",
            "content": "Memory: user is James."
        })],
        Some(0.0),
        Some(100),
        false,
        &[],
    );

    assert_eq!(
        payload["messages"],
        json!([{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_0",
                "content": "Memory: user is James.",
            }],
        }])
    );
}

#[test]
fn an_openai_assistant_tool_call_becomes_an_anthropic_tool_use_block() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({
            "role": "assistant",
            "content": "let me look",
            "tool_calls": [{
                "id": "call_0",
                "type": "function",
                "function": {"name": "app_api", "arguments": "{\"action\": \"get_memory\"}"},
            }],
        })],
        Some(0.0),
        Some(100),
        false,
        &[],
    );

    assert_eq!(
        payload["messages"],
        json!([{
            "role": "assistant",
            "content": [
                {"type": "text", "text": "let me look"},
                {
                    "type": "tool_use",
                    "id": "call_0",
                    "name": "app_api",
                    "input": {"action": "get_memory"},
                },
            ],
        }])
    );
}

#[test]
fn an_image_url_becomes_an_anthropic_image_block() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
            ],
        })],
        Some(0.0),
        Some(100),
        false,
        &[],
    );

    assert_eq!(
        payload["messages"][0]["content"],
        json!([
            {"type": "text", "text": "what is this?"},
            {
                "type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": "QUJD"},
            },
        ])
    );
}

#[test]
fn an_external_image_url_becomes_a_url_source() {
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}},
            ],
        })],
        Some(0.0),
        Some(100),
        false,
        &[],
    );

    assert_eq!(
        payload["messages"][0]["content"],
        json!([{
            "type": "image",
            "source": {"type": "url", "url": "https://example.com/cat.png"},
        }])
    );
}

#[test]
fn a_data_uri_with_no_payload_is_dropped() {
    // There is no image behind the missing comma, so the block is dropped
    // rather than sent as an empty image.
    let payload = build_anthropic_payload(
        "claude-3-5-sonnet",
        &[json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64"}},
            ],
        })],
        Some(0.0),
        Some(100),
        false,
        &[],
    );

    assert_eq!(
        payload["messages"][0]["content"],
        json!([{"type": "text", "text": "what is this?"}])
    );
}

#[test]
fn a_bearer_authorization_becomes_the_x_api_key_header() {
    let headers = BTreeMap::from([("Authorization".to_owned(), "Bearer sk-ant-123".to_owned())]);

    let built = build_anthropic_headers(&headers);

    assert_eq!(built.get("x-api-key"), Some(&"sk-ant-123".to_owned()));
    assert!(!built.contains_key("Authorization"), "{built:?}");
    assert_eq!(
        built.get("Content-Type"),
        Some(&"application/json".to_owned())
    );
    assert_eq!(
        built.get("anthropic-version"),
        Some(&"2023-06-01".to_owned())
    );
}

#[test]
fn any_other_authorization_is_forwarded_unchanged() {
    let headers = BTreeMap::from([("Authorization".to_owned(), "Basic abc".to_owned())]);

    let built = build_anthropic_headers(&headers);

    assert_eq!(built.get("Authorization"), Some(&"Basic abc".to_owned()));
    assert!(!built.contains_key("x-api-key"), "{built:?}");
}
