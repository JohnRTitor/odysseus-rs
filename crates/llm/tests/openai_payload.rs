//! The OpenAI-compatible chat-completions request body.
//!
//! Ports the OpenAI branch of Python's `src/llm_core.py` (the payload built
//! inline at `llm_core.py:2024`), its streaming counterpart
//! (`llm_core.py:2631`), and the four gates they depend on:
//! `_omit_temperature`, `_uses_max_completion_tokens`, the `stream_options`
//! exclusion and the `think` suppression.
//!
//! No network, no clock, no database.

use serde_json::{Value, json};

use odysseus_llm::payloads::{
    build_openai_payload, omit_temperature, restricts_temperature, uses_max_completion_tokens,
};

/// The endpoint the OpenAI cases post to.
///
/// Its host is `api.openai.com`, so none of the host-keyed rules fire: the
/// body carries no `think` field.
const OPENAI_ENDPOINT: &str = "https://api.openai.com/v1";

/// The canonical conversation every OpenAI case starts from.
fn conversation() -> Vec<Value> {
    vec![json!({"role": "user", "content": "hello"})]
}

#[test]
fn the_basic_payload_is_exactly_the_expected_json() {
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(0.7),
        Some(512),
        false,
        OPENAI_ENDPOINT,
    );

    assert_eq!(
        serde_json::to_string(&payload).expect("payload serialises"),
        r#"{"max_tokens":512,"messages":[{"content":"hello","role":"user"}],"model":"gpt-4o","temperature":0.7}"#
    );
    assert_eq!(
        payload,
        json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.7,
            "max_tokens": 512,
        })
    );
}

#[test]
fn the_reasoning_models_use_max_completion_tokens() {
    for model in [
        "o1", "o1-mini", "o3", "o3-mini", "o4-mini", "gpt-4.5", "gpt-5",
    ] {
        assert!(
            uses_max_completion_tokens(model),
            "{model} must use max_completion_tokens"
        );
        let payload = build_openai_payload(
            "openai",
            model,
            &conversation(),
            Some(0.7),
            Some(512),
            false,
            OPENAI_ENDPOINT,
        );
        assert_eq!(payload["max_completion_tokens"], json!(512), "{model}");
        assert!(payload.get("max_tokens").is_none(), "{model}: {payload}");
    }
}

#[test]
fn every_other_model_uses_max_tokens() {
    for model in ["gpt-4o", "gpt-4.1", "mistral-large", "llama3.2"] {
        assert!(
            !uses_max_completion_tokens(model),
            "{model} must use max_tokens"
        );
        let payload = build_openai_payload(
            "openai",
            model,
            &conversation(),
            Some(0.7),
            Some(512),
            false,
            OPENAI_ENDPOINT,
        );
        assert_eq!(payload["max_tokens"], json!(512), "{model}");
        assert!(payload.get("max_completion_tokens").is_none(), "{model}");
    }
}

#[test]
fn a_provider_prefixed_reasoning_model_still_uses_max_completion_tokens() {
    // The Python matches a model id that carries a provider prefix by looking
    // for "/<prefix>" anywhere in the id.
    let payload = build_openai_payload(
        "openrouter",
        "openai/o3-mini",
        &conversation(),
        Some(0.7),
        Some(512),
        false,
        OPENAI_ENDPOINT,
    );
    assert_eq!(payload["max_completion_tokens"], json!(512));
}

#[test]
fn no_output_cap_is_sent_when_the_caller_gives_none() {
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(0.7),
        None,
        false,
        OPENAI_ENDPOINT,
    );
    assert!(payload.get("max_tokens").is_none(), "{payload}");

    let zero = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(0.7),
        Some(0),
        false,
        OPENAI_ENDPOINT,
    );
    assert!(zero.get("max_tokens").is_none(), "{zero}");
}

#[test]
fn the_reasoning_models_drop_the_temperature() {
    // They accept only their default of 1 and answer HTTP 400 ("Only the
    // default (1) value is supported") for anything else, including 0.0.
    for model in ["o1", "o1-mini", "o3", "o4-mini", "gpt-5", "kimi-for-coding"] {
        assert!(omit_temperature("openai", model), "{model}");
        let payload = build_openai_payload(
            "openai",
            model,
            &conversation(),
            Some(0.0),
            Some(100),
            false,
            OPENAI_ENDPOINT,
        );
        assert!(payload.get("temperature").is_none(), "{model}: {payload}");
    }
}

#[test]
fn the_moonshot_kimi_models_drop_the_temperature() {
    // The official Moonshot API fixes the temperature at 1.0 in thinking mode
    // and 0.6 with thinking disabled; any other value is an HTTP 400.
    for model in [
        "kimi-k2.5",
        "kimi-k2.6",
        "kimi-k2.5-instruct",
        "moonshotai/kimi-k2.5",
    ] {
        assert!(omit_temperature("moonshot", model), "{model}");
        let payload = build_openai_payload(
            "moonshot",
            model,
            &conversation(),
            Some(0.7),
            Some(100),
            false,
            OPENAI_ENDPOINT,
        );
        assert!(payload.get("temperature").is_none(), "{model}: {payload}");
    }
}

#[test]
fn the_moonshot_gate_is_provider_specific() {
    // A self-hosted Kimi may well accept a custom sampling value, and the
    // older Moonshot models have different defaults.
    assert!(!omit_temperature("openai", "kimi-k2.5"));
    assert!(!omit_temperature("moonshot", "kimi-k1.5"));
    assert!(!omit_temperature("moonshot", "kimi-k2.4"));
}

/// The Moonshot gate stops at the version boundary.
///
/// The Python's pattern is `^kimi-k2\.(?:5|6)(?:$|[-_:])`: the version has to
/// end there or be followed by a separator, so `kimi-k2.50` is a different
/// model and keeps its temperature. `tests/test_llm_core_temperature_moonshot.py`
/// pins that.
#[test]
fn the_moonshot_gate_stops_at_the_version_boundary() {
    assert!(!omit_temperature("moonshot", "kimi-k2.50"));
    assert!(!omit_temperature("moonshot", "kimi-k2.55"));

    let payload = build_openai_payload(
        "moonshot",
        "kimi-k2.50",
        &conversation(),
        Some(0.7),
        Some(100),
        false,
        OPENAI_ENDPOINT,
    );
    assert_eq!(payload["temperature"], json!(0.7), "{payload}");
}

/// The K2.6 spellings the Python pins, including the provider-prefixed one.
#[test]
fn every_moonshot_k2_6_spelling_restricts_the_temperature() {
    for model in ["kimi-k2.6", "kimi-k2.6-preview", "moonshot/kimi-k2.6"] {
        assert!(omit_temperature("moonshot", model), "{model}");
        let payload = build_openai_payload(
            "moonshot",
            model,
            &conversation(),
            Some(0.7),
            Some(100),
            false,
            OPENAI_ENDPOINT,
        );
        assert!(payload.get("temperature").is_none(), "{model}: {payload}");
    }
}

/// A provider-prefixed reasoning model still restricts the temperature.
///
/// The Python matches a model id that carries a provider prefix by looking for
/// "/<prefix>" anywhere in the id, and
/// `tests/test_llm_core_temperature_reasoning.py` pins `openrouter/openai/o3-mini`
/// and `OpenAI/GPT-5`. Without the clause, those ids would start sending a
/// temperature the provider answers with HTTP 400.
#[test]
fn a_provider_prefixed_reasoning_model_still_restricts_the_temperature() {
    for model in ["openrouter/openai/o3-mini", "OpenAI/GPT-5"] {
        assert!(restricts_temperature(model), "{model}");
        let payload = build_openai_payload(
            "openrouter",
            model,
            &conversation(),
            Some(0.0),
            Some(100),
            false,
            OPENAI_ENDPOINT,
        );
        assert!(payload.get("temperature").is_none(), "{model}: {payload}");
    }
}

/// `gpt-4.5` is the one model the Python pins as temperature-*allowed*.
///
/// It is not a reasoning model, so it takes a temperature normally;
/// `tests/test_llm_core_temperature_reasoning.py` lists `gpt-4.5-preview` among
/// the models that keep it.
#[test]
fn gpt_4_5_keeps_its_temperature() {
    for model in ["gpt-4.5", "gpt-4.5-preview"] {
        assert!(!restricts_temperature(model), "{model}");
        let payload = build_openai_payload(
            "openai",
            model,
            &conversation(),
            Some(0.3),
            Some(100),
            false,
            OPENAI_ENDPOINT,
        );
        assert_eq!(payload["temperature"], json!(0.3), "{model}: {payload}");
    }
}

#[test]
fn an_absent_temperature_leaves_no_field_at_all() {
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        None,
        Some(100),
        false,
        OPENAI_ENDPOINT,
    );
    assert!(payload.get("temperature").is_none(), "{payload}");
}

#[test]
fn the_temperature_is_not_clamped() {
    // OpenAI accepts the wider 0.0 ..= 2.0 range; only the Anthropic builder
    // clamps.
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(2.0),
        Some(100),
        false,
        OPENAI_ENDPOINT,
    );
    assert_eq!(payload["temperature"], json!(2.0));
}

/// A streaming body asks the provider for its usage.
///
/// The Python's streaming branch sets `stream_options: {"include_usage": true}`
/// so the provider sends a final usage chunk (`llm_core.py:2639`).
#[test]
fn a_streaming_body_asks_for_the_usage() {
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(0.7),
        Some(512),
        true,
        OPENAI_ENDPOINT,
    );

    assert_eq!(payload["stream"], json!(true));
    assert_eq!(payload["stream_options"], json!({"include_usage": true}));
    assert_eq!(
        serde_json::to_string(&payload).expect("payload serialises"),
        r#"{"max_tokens":512,"messages":[{"content":"hello","role":"user"}],"model":"gpt-4o","stream":true,"stream_options":{"include_usage":true},"temperature":0.7}"#
    );
}

/// `OpenRouter` and Groq answer HTTP 400 for `stream_options`.
///
/// The Python's clause is `provider not in {"openrouter", "groq"}`
/// (`llm_core.py:2639`), and the provider is the endpoint's host.
#[test]
fn openrouter_and_groq_get_no_stream_options() {
    for provider in ["openrouter", "groq"] {
        let payload = build_openai_payload(
            provider,
            "gpt-4o",
            &conversation(),
            Some(0.7),
            Some(512),
            true,
            "https://example.test/v1",
        );
        assert_eq!(payload["stream"], json!(true), "{provider}");
        assert!(
            payload.get("stream_options").is_none(),
            "{provider} must not get stream_options: {payload}"
        );
    }
}

/// Every other provider does get the usage chunk.
#[test]
fn every_other_provider_gets_the_stream_options() {
    for provider in ["openai", "mistral", "moonshot", "nvidia", "cerebras"] {
        let payload = build_openai_payload(
            provider,
            "gpt-4o",
            &conversation(),
            Some(0.7),
            Some(512),
            true,
            "https://example.test/v1",
        );
        assert_eq!(
            payload["stream_options"],
            json!({"include_usage": true}),
            "{provider}"
        );
    }
}

/// A non-streaming body carries neither field.
///
/// The Python adds `stream` and `stream_options` only in its streaming branch
/// (`llm_core.py:2635`), so a provider never sees `stream_options` without
/// `stream`.
#[test]
fn a_non_streaming_body_carries_neither_stream_nor_stream_options() {
    let payload = build_openai_payload(
        "openai",
        "gpt-4o",
        &conversation(),
        Some(0.7),
        Some(512),
        false,
        OPENAI_ENDPOINT,
    );

    assert!(payload.get("stream").is_none(), "{payload}");
    assert!(payload.get("stream_options").is_none(), "{payload}");
}
