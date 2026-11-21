//! `None` is not `""`: the empty-content distinction.
//!
//! Google's Gemini OpenAI-compatible endpoint and Ollama both answer **HTTP
//! 400** for an assistant message that carries `tool_calls` next to an
//! **empty-string** content. A `null` content is fine — that is the shape the
//! OpenAI SDK itself emits, and the shape Python's `_append_tool_results`
//! produces for a tool call with no prose
//! (`src/agent_loop.py:3029`).
//!
//! So the two are not interchangeable, and nothing in the request path may
//! quietly turn one into the other:
//!
//! * `content: null` next to `tool_calls` is the shape the providers accept.
//! * `content: ""` next to `tool_calls` is the shape they reject, and it has
//!   to stay visible as such — a port that hid it would fail at the provider
//!   instead of at the place that produced it.
//!
//! The Python's rule, from `_sanitize_llm_messages` (`src/llm_core.py:1673`):
//! a `null` value is dropped from the message, and a tool-calls-only assistant
//! message gets an explicit `content: null` back. An empty string is not
//! `null`, so it survives as an empty string — the Python does not repair it
//! either, because the producer is the one that owes the provider a `null`.
//!
//! The shapes below were taken from the Python itself, not from its
//! documentation: the Python's `content: None` is a **present key with a
//! null value**, which is what `json!({"content": Value::Null})` says here.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use odysseus_llm::{
    payloads::{build_anthropic_payload, build_ollama_payload, build_openai_payload},
    response_cache::{CacheKeyParts, cache_key},
    sanitize::sanitize_llm_messages,
};

/// The tool call the agent loop produces, in Odysseus's canonical shape.
///
/// `function.arguments` is a JSON *string*, as the OpenAI shape carries it.
fn tool_call() -> Value {
    json!({
        "id": "call_1",
        "type": "function",
        "function": {"name": "web_fetch", "arguments": r#"{"url": "https://example.com"}"#},
    })
}

/// The assistant message with no prose, and the tool result that answers it.
///
/// The tool result is what keeps the assistant message alive: the adjacency
/// repair drops an announcement that nobody answered.
fn conversation(content: &Value) -> Vec<Value> {
    vec![
        json!({"role": "assistant", "content": content, "tool_calls": [tool_call()]}),
        json!({"role": "tool", "tool_call_id": "call_1", "content": "page text"}),
    ]
}

/// The same conversation, with the content key absent altogether.
fn conversation_without_content() -> Vec<Value> {
    vec![
        json!({"role": "assistant", "tool_calls": [tool_call()]}),
        json!({"role": "tool", "tool_call_id": "call_1", "content": "page text"}),
    ]
}

/// The OpenAI-compatible payload of a sanitised conversation.
fn openai_payload(messages: &[Value]) -> Value {
    build_openai_payload("openai", "gpt-4o", messages, Some(0.2), Some(64), false, "")
}

/// The native Ollama payload of a sanitised conversation.
fn ollama_payload(messages: &[Value]) -> Value {
    build_ollama_payload("llama3.2", messages, Some(0.2), Some(64), false, &[], None)
}

/// The Anthropic payload of a sanitised conversation.
fn anthropic_payload(messages: &[Value]) -> Value {
    build_anthropic_payload(
        "claude-sonnet-4-5",
        messages,
        Some(0.2),
        Some(64),
        false,
        &[],
    )
}

/// `None` and `""` are different payloads, and the difference survives
/// serialisation.
///
/// This is the whole point of the distinction: a provider that rejects `""`
/// next to `tool_calls` must be able to tell the two apart, and the request
/// that goes on the wire has to keep them apart.
#[test]
fn none_and_an_empty_string_are_different_payloads() {
    let without_content = openai_payload(&sanitize_llm_messages(&conversation(&Value::Null)));
    let with_empty_content = openai_payload(&sanitize_llm_messages(&conversation(&Value::String(
        String::new(),
    ))));

    assert_ne!(
        without_content, with_empty_content,
        "the two contents must not collapse into one payload"
    );

    let serialised_without = serde_json::to_string(&without_content).expect("it serialises");
    let serialised_with = serde_json::to_string(&with_empty_content).expect("it serialises");
    assert_ne!(
        serialised_without, serialised_with,
        "the difference must survive serialisation"
    );

    assert_eq!(
        without_content["messages"][0]["content"],
        Value::Null,
        "{without_content}"
    );
    assert_eq!(
        with_empty_content["messages"][0]["content"],
        Value::String(String::new()),
        "{with_empty_content}"
    );
}

/// The same distinction, on the native Ollama surface.
///
/// Ollama is one of the two providers that answer HTTP 400 for an empty
/// string next to `tool_calls`, so its payload must keep the two apart too.
#[test]
fn none_and_an_empty_string_are_different_ollama_payloads() {
    let without_content = ollama_payload(&sanitize_llm_messages(&conversation(&Value::Null)));
    let with_empty_content = ollama_payload(&sanitize_llm_messages(&conversation(&Value::String(
        String::new(),
    ))));

    assert_ne!(
        without_content, with_empty_content,
        "the two contents must not collapse into one payload"
    );
    assert_eq!(
        without_content["messages"][0]["content"],
        Value::Null,
        "{without_content}"
    );
    assert_eq!(
        with_empty_content["messages"][0]["content"],
        Value::String(String::new()),
        "{with_empty_content}"
    );
}

/// The sanitiser gives a tool-calls-only assistant message an explicit
/// `content: null`.
///
/// This is the Python's rule (`src/llm_core.py:1697`): a `null` value is
/// dropped from the message, and the tool-calls-only assistant message gets
/// its `content: null` back — the spec-correct shape, and the one Gemini and
/// Ollama accept.
#[test]
fn a_tool_calls_only_assistant_message_gets_an_explicit_null() {
    let sanitised = sanitize_llm_messages(&conversation_without_content());

    assert_eq!(sanitised.len(), 2, "{sanitised:?}");
    let assistant = &sanitised[0];
    assert_eq!(assistant["role"], json!("assistant"), "{assistant}");
    assert!(
        assistant.get("content").is_some_and(Value::is_null),
        "the content key must be present and null: {assistant}"
    );
    assert_eq!(
        assistant["tool_calls"][0]["id"],
        json!("call_1"),
        "{assistant}"
    );
}

/// An empty string is not a `null`, and the sanitiser does not repair it.
///
/// The Python does not repair it either: the producer owes the provider a
/// `null`, and the sanitiser's job is to carry the conversation's shape
/// faithfully. The empty string therefore survives, and it is the shape the
/// providers reject — which is exactly why the distinction has to stay
/// visible.
#[test]
fn an_empty_string_content_is_not_turned_into_a_null() {
    let sanitised = sanitize_llm_messages(&conversation(&Value::String(String::new())));

    assert_eq!(sanitised.len(), 2, "{sanitised:?}");
    let assistant = &sanitised[0];
    assert_eq!(
        assistant["content"],
        Value::String(String::new()),
        "the empty string must survive as an empty string: {assistant}"
    );
    assert!(
        assistant
            .get("tool_calls")
            .is_some_and(|calls| !calls.is_null()),
        "the tool calls must survive: {assistant}"
    );
}

/// The `tool_calls` case is the shape the Python produces.
///
/// Taken from `_sanitize_llm_messages` and `_ollama_normalize_messages`
/// (`src/llm_core.py:1673` and `src/llm_core.py:635`): the assistant message
/// keeps its `content: null`, and Ollama's `function.arguments` is an object
/// rather than the JSON string the OpenAI shape carries.
#[test]
fn the_tool_calls_case_is_the_shape_the_python_produces() {
    let sanitised = sanitize_llm_messages(&conversation(&Value::Null));

    assert_eq!(
        sanitised[0],
        json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": [tool_call()],
        }),
        "the sanitised assistant message"
    );

    let ollama = ollama_payload(&sanitised);
    assert_eq!(
        ollama["messages"][0],
        json!({
            "role": "assistant",
            "content": Value::Null,
            "tool_calls": [{
                "id": "call_1",
                "function": {
                    "name": "web_fetch",
                    "arguments": {"url": "https://example.com"},
                },
            }],
        }),
        "the native Ollama message"
    );
    assert_eq!(
        ollama["messages"][1],
        json!({"role": "tool", "tool_call_id": "call_1", "content": "page text"}),
        "the tool result"
    );
}

/// The cache must not serve one conversation's answer for the other.
///
/// The two contents produce different provider requests, so they have to
/// produce different cache keys too — otherwise a reply fetched for the
/// `null` conversation would be replayed for the `""` one, and the provider
/// would never see the request it would have answered.
#[test]
fn the_two_contents_have_different_cache_keys() {
    let headers = BTreeMap::new();
    let without_content = sanitize_llm_messages(&conversation(&Value::Null));
    let with_empty_content = sanitize_llm_messages(&conversation(&Value::String(String::new())));

    let first = cache_key(&CacheKeyParts::new(
        "https://api.openai.com/v1",
        "gpt-4o",
        &without_content,
        &headers,
    ));
    let second = cache_key(&CacheKeyParts::new(
        "https://api.openai.com/v1",
        "gpt-4o",
        &with_empty_content,
        &headers,
    ));

    assert_ne!(
        first, second,
        "the two conversations must not share a cache key"
    );
}

/// The Anthropic surface folds the two together, exactly as the Python does.
///
/// Anthropic's message has no `content` string next to its blocks: the
/// Python's `if m.get("content"):` is falsy for both a `null` and an empty
/// string, so both produce a `tool_use`-only message. The distinction that
/// matters to Gemini and Ollama is Anthropic's business, not this port's.
#[test]
fn the_anthropic_payload_folds_both_apart_contents_together() {
    let without_content = anthropic_payload(&sanitize_llm_messages(&conversation(&Value::Null)));
    let with_empty_content = anthropic_payload(&sanitize_llm_messages(&conversation(
        &Value::String(String::new()),
    )));

    assert_eq!(
        without_content, with_empty_content,
        "the Python folds a null and an empty string together here"
    );
    assert_eq!(
        without_content["messages"][0],
        json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "call_1",
                "name": "web_fetch",
                "input": {"url": "https://example.com"},
            }],
        }),
        "the Anthropic message"
    );
    assert_eq!(
        without_content["messages"][1],
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_1",
                "content": "page text",
            }],
        }),
        "the Anthropic tool result"
    );
}
