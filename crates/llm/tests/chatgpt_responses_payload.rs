//! The `ChatGPT` Subscription (Codex) Responses API request body.
//!
//! Ports `_build_chatgpt_responses_payload` (`src/llm_core.py:1276`) and
//! `build_responses_input` (`src/chatgpt_subscription.py:302`).
//!
//! No network, no clock, no database.

use serde_json::{Value, json};

use odysseus_llm::payloads::{
    build_chatgpt_responses_payload, build_responses_input, chatgpt_subscription_instructions,
};

#[test]
fn the_basic_payload_is_exactly_the_expected_json() {
    let payload = build_chatgpt_responses_payload(
        "gpt-5-codex",
        &[
            json!({"role": "system", "content": "be brief"}),
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "hello"}),
        ],
        Some(0.5),
        true,
    );

    assert_eq!(
        serde_json::to_string(&payload).expect("payload serialises"),
        r#"{"input":[{"content":[{"text":"hi","type":"input_text"}],"role":"user"},{"content":[{"text":"hello","type":"output_text"}],"role":"assistant"}],"instructions":"be brief","model":"gpt-5-codex","store":false,"stream":true}"#
    );
    assert_eq!(
        payload,
        json!({
            "model": "gpt-5-codex",
            "instructions": "be brief",
            "input": [
                {"role": "user", "content": [{"type": "input_text", "text": "hi"}]},
                {"role": "assistant", "content": [{"type": "output_text", "text": "hello"}]},
            ],
            "stream": true,
            "store": false,
            // No temperature: `gpt-5*` accepts only its default of 1.
        })
    );
}

#[test]
fn a_model_that_accepts_a_temperature_gets_one() {
    let payload = build_chatgpt_responses_payload(
        "gpt-4.1",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.5),
        false,
    );
    assert_eq!(payload["temperature"], json!(0.5));
}

#[test]
fn the_payload_never_carries_max_output_tokens() {
    // The ChatGPT Subscription Codex API does not support the parameter, and
    // passing it returns HTTP 400 "Unsupported parameter: max_output_tokens".
    let payload = build_chatgpt_responses_payload(
        "gpt-5-codex",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.5),
        false,
    );

    assert!(payload.get("max_output_tokens").is_none(), "{payload}");
    assert!(payload.get("max_tokens").is_none(), "{payload}");
    assert!(payload.get("max_completion_tokens").is_none(), "{payload}");
}

#[test]
fn the_system_message_is_hoisted_into_instructions_and_kept_out_of_the_input() {
    let payload = build_chatgpt_responses_payload(
        "gpt-5-codex",
        &[
            json!({"role": "system", "content": "be brief"}),
            json!({"role": "user", "content": "hi"}),
        ],
        Some(0.5),
        false,
    );

    assert_eq!(payload["instructions"], json!("be brief"));
    let input = payload["input"].as_array().expect("input is an array");
    assert_eq!(input.len(), 1, "the system message is not an input item");
    assert_eq!(input[0]["role"], json!("user"));
}

#[test]
fn every_system_message_is_joined_into_the_instructions() {
    let instructions = chatgpt_subscription_instructions(&[
        json!({"role": "system", "content": "be brief"}),
        json!({"role": "user", "content": "hi"}),
        json!({"role": "system", "content": "be kind"}),
    ]);
    assert_eq!(instructions, "be brief\n\nbe kind");
}

#[test]
fn a_conversation_without_a_system_message_gets_the_default_instruction() {
    let instructions =
        chatgpt_subscription_instructions(&[json!({"role": "user", "content": "hi"})]);
    assert_eq!(instructions, "You are a helpful AI assistant.");
}

#[test]
fn a_tool_message_becomes_a_user_input_item() {
    let input = build_responses_input(&[json!({
        "role": "tool",
        "tool_call_id": "call_0",
        "content": "Memory: user is James.",
    })]);

    assert_eq!(
        Value::Array(input),
        json!([{
            "role": "user",
            "content": [{"type": "input_text", "text": "Memory: user is James."}],
        }])
    );
}

#[test]
fn a_message_with_no_role_becomes_a_user_input_item() {
    let input = build_responses_input(&[json!({"content": "hi"})]);
    assert_eq!(input[0]["role"], json!("user"));
    assert_eq!(input[0]["content"][0]["text"], json!("hi"));
}

#[test]
fn an_assistant_message_uses_output_text() {
    let input = build_responses_input(&[json!({"role": "assistant", "content": "hello"})]);
    assert_eq!(input[0]["content"][0]["type"], json!("output_text"));
}

#[test]
fn a_multimodal_message_is_flattened_to_its_text_parts() {
    let input = build_responses_input(&[json!({
        "role": "user",
        "content": [
            {"type": "text", "text": "first"},
            {"type": "text", "text": "second"},
        ],
    })]);

    assert_eq!(input[0]["content"][0]["text"], json!("first\nsecond"));
}

#[test]
fn the_reasoning_models_drop_the_temperature() {
    for model in ["o1", "o3", "gpt-5", "kimi-for-coding"] {
        let payload = build_chatgpt_responses_payload(
            model,
            &[json!({"role": "user", "content": "hi"})],
            Some(0.5),
            false,
        );
        assert!(payload.get("temperature").is_none(), "{model}: {payload}");
    }
}

#[test]
fn the_payload_always_stores_nothing() {
    // The Codex API is told not to persist the conversation.
    let payload = build_chatgpt_responses_payload(
        "gpt-5-codex",
        &[json!({"role": "user", "content": "hi"})],
        Some(0.5),
        false,
    );
    assert_eq!(payload["store"], json!(false));
}
