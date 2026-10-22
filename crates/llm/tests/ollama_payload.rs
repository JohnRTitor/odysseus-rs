//! The native Ollama `/api/chat` request body.
//!
//! Ports the payload assertions of Python's `tests/test_llm_core_ollama.py`.
//!
//! No network, no clock, no database.

use serde_json::{Value, json};

use odysseus_llm::payloads::{DEFAULT_CONTEXT, build_ollama_payload};

/// The canonical assistant tool call plus its result, as the agent loop
/// produces them: `function.arguments` is a JSON *string*.
fn assistant_tool_call_messages() -> Vec<Value> {
    vec![
        json!({"role": "user", "content": "what do you know about me?"}),
        json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "call_0",
                "type": "function",
                "function": {"name": "app_api", "arguments": "{\"action\": \"get_memory\"}"},
            }],
        }),
        json!({"role": "tool", "tool_call_id": "call_0", "content": "Memory: user is James."}),
    ]
}

#[test]
fn the_basic_payload_is_exactly_the_expected_json() {
    let payload = build_ollama_payload(
        "llama3.2",
        &[json!({"role": "user", "content": "hello"})],
        Some(0.2),
        Some(7),
        false,
        &[],
        None,
    );

    assert_eq!(
        serde_json::to_string(&payload).expect("payload serialises"),
        r#"{"messages":[{"content":"hello","role":"user"}],"model":"llama3.2","options":{"num_predict":7,"temperature":0.2},"stream":false}"#
    );
    assert_eq!(
        payload,
        json!({
            "model": "llama3.2",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": false,
            "options": {"temperature": 0.2, "num_predict": 7},
        })
    );
}

#[test]
fn a_string_arguments_becomes_an_object() {
    // Native Ollama rejects the string form with HTTP 400 ("Value looks like
    // object, but can't find closing '}' symbol"), which aborts every
    // follow-up round.
    let payload = build_ollama_payload(
        "gpt-oss:120b",
        &assistant_tool_call_messages(),
        Some(0.0),
        None,
        false,
        &[],
        None,
    );

    let call = &payload["messages"][1]["tool_calls"][0];
    assert_eq!(
        call["function"]["arguments"],
        json!({"action": "get_memory"}),
        "the arguments must be an object, not the JSON string"
    );
    assert_eq!(call["function"]["name"], json!("app_api"));
    assert_eq!(call["id"], json!("call_0"));
}

#[test]
fn the_gemini_thought_signature_is_dropped() {
    // A cross-provider fallback can hand Ollama a tool call that still carries
    // Gemini's opaque `extra_content`; it is meaningless to Ollama.
    let mut messages = assistant_tool_call_messages();
    messages[1]["tool_calls"][0]["extra_content"] =
        json!({"google": {"thought_signature": "AAAA"}});

    let payload =
        build_ollama_payload("gpt-oss:120b", &messages, Some(0.0), None, false, &[], None);

    let call = &payload["messages"][1]["tool_calls"][0];
    assert!(call.get("extra_content").is_none(), "{call}");
    assert_eq!(
        call["function"]["arguments"],
        json!({"action": "get_memory"})
    );
}

#[test]
fn a_plain_message_is_left_untouched() {
    let payload = build_ollama_payload(
        "m",
        &[json!({"role": "user", "content": "hello"})],
        Some(0.0),
        None,
        false,
        &[],
        None,
    );
    assert_eq!(
        payload["messages"][0],
        json!({"role": "user", "content": "hello"})
    );
}

#[test]
fn malformed_arguments_fall_back_to_an_empty_object() {
    let payload = build_ollama_payload(
        "m",
        &[json!({
            "role": "assistant",
            "tool_calls": [{"function": {"name": "x", "arguments": "{not json"}}],
        })],
        Some(0.0),
        None,
        false,
        &[],
        None,
    );
    assert_eq!(
        payload["messages"][0]["tool_calls"][0]["function"]["arguments"],
        json!({})
    );
}

#[test]
fn multimodal_content_is_split_into_text_and_images() {
    // Native Ollama wants a `content` string plus a separate base64 `images`
    // array; without the split the vision-capable model never sees the
    // picture.
    let payload = build_ollama_payload(
        "llava",
        &[json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,QUJD"}},
            ],
        })],
        Some(0.2),
        Some(7),
        false,
        &[],
        None,
    );

    assert_eq!(payload["messages"][0]["content"], json!("what is this?"));
    assert_eq!(payload["messages"][0]["images"], json!(["QUJD"]));
}

#[test]
fn an_image_url_that_is_not_a_data_uri_is_skipped() {
    // Native Ollama's `images` array holds raw base64; it does not fetch HTTP
    // URLs, so sending one would be silently ignored.
    let payload = build_ollama_payload(
        "llava",
        &[json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "what is this?"},
                {"type": "image_url", "image_url": {"url": "https://example.com/cat.png"}},
            ],
        })],
        Some(0.2),
        Some(7),
        false,
        &[],
        None,
    );

    assert_eq!(payload["messages"][0]["content"], json!("what is this?"));
    assert!(payload["messages"][0].get("images").is_none(), "{payload}");
}

#[test]
fn num_ctx_is_emitted_when_it_is_known_and_large() {
    // Ollama defaults the window to 2048, so a larger model is silently
    // truncated there.
    let payload = build_ollama_payload(
        "kimi-k2",
        &[json!({"role": "user", "content": "x"})],
        Some(0.5),
        Some(100),
        false,
        &[],
        Some(131_072),
    );
    assert_eq!(payload["options"]["num_ctx"], json!(131_072));
}

#[test]
fn num_ctx_is_emitted_for_a_small_known_model() {
    // A model with a real context smaller than Ollama's 2048 default would
    // otherwise be given a window it cannot service.
    let payload = build_ollama_payload(
        "tiny-llm",
        &[json!({"role": "user", "content": "x"})],
        Some(0.5),
        Some(100),
        false,
        &[],
        Some(1024),
    );
    assert_eq!(payload["options"]["num_ctx"], json!(1024));
}

#[test]
fn num_ctx_is_dropped_when_it_is_unknown_or_nonsensical() {
    for context in [None, Some(0)] {
        let payload = build_ollama_payload(
            "m",
            &[json!({"role": "user", "content": "x"})],
            Some(0.5),
            Some(100),
            false,
            &[],
            context,
        );
        assert!(
            payload["options"].get("num_ctx").is_none(),
            "num_ctx={context:?} should not be emitted"
        );
    }
}

#[test]
fn num_ctx_is_dropped_when_it_is_only_the_default_context_fallback() {
    // `DEFAULT_CONTEXT` is what the caller passes when it could not discover
    // the model's real window; emitting it would lie to Ollama.
    let payload = build_ollama_payload(
        "unknown-llm-9001",
        &[json!({"role": "user", "content": "x"})],
        Some(0.5),
        Some(100),
        false,
        &[],
        Some(DEFAULT_CONTEXT),
    );
    assert!(payload["options"].get("num_ctx").is_none(), "{payload}");
}

#[test]
fn the_output_cap_is_sent_as_num_predict() {
    let payload = build_ollama_payload(
        "m",
        &[json!({"role": "user", "content": "x"})],
        Some(0.5),
        Some(100),
        false,
        &[],
        None,
    );
    assert_eq!(payload["options"]["num_predict"], json!(100));

    let uncapped = build_ollama_payload(
        "m",
        &[json!({"role": "user", "content": "x"})],
        Some(0.5),
        None,
        false,
        &[],
        None,
    );
    assert!(
        uncapped["options"].get("num_predict").is_none(),
        "{uncapped}"
    );
}

#[test]
fn a_harmony_builtin_name_is_aliased_on_the_way_out() {
    // `gpt-oss` has built-in tools named `python`, `bash` and `browser`; a
    // caller-supplied tool with one of those names would shadow the built-in.
    let tools = vec![json!({
        "type": "function",
        "function": {"name": "python", "description": "run python", "parameters": {}},
    })];

    let payload = build_ollama_payload(
        "gpt-oss:120b",
        &[json!({"role": "user", "content": "x"})],
        Some(0.0),
        None,
        false,
        &tools,
        None,
    );
    assert_eq!(
        payload["tools"][0]["function"]["name"],
        json!("run_python_code")
    );

    let other = build_ollama_payload(
        "llama3.2",
        &[json!({"role": "user", "content": "x"})],
        Some(0.0),
        None,
        false,
        &tools,
        None,
    );
    assert_eq!(other["tools"][0]["function"]["name"], json!("python"));
}
