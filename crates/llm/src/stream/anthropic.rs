//! Anthropic block-stream parser (Python `src/llm_core.py:2896-3029`).
//!
//! Anthropic's SSE stream is a sequence of typed events (`message_start`,
//! `content_block_start`, `content_block_delta`, `message_delta`,
//! `message_stop`) rather than OpenAI's choice deltas. This module owns that
//! wire half and emits the same internal SSE vocabulary as the Python.
//!
//! Covered here: text deltas with and without a space after `data:`, model
//! provenance, input/output usage with prompt-cache counters, `tool_use`
//! blocks accumulated across `input_json_delta`s, and terminal errors.
//! Neither the Harmony router nor the degenerate guard is applied here: the
//! Python Anthropic branch emits a plain text delta directly.

use {odysseus_domain::events::JsonObject, serde_json::Value, std::collections::BTreeMap};

use crate::{
    llm_call::provider_error_status,
    stream::shared::{
        ToolCallWire, count_from, delta, done, error, frame, model_actual, python_string,
        same_model, tool_calls, usage,
    },
};

/// Mutable state accumulated across one Anthropic stream.
#[derive(Debug, Default)]
struct StreamState {
    blocks: BTreeMap<i64, ToolCallWire>,
    block_index: i64,
    actual_model: String,
    model_announced: bool,
    /// `None` means absent or malformed, which suppresses the usage event.
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    usage_seen: bool,
}

impl StreamState {
    fn new() -> Self {
        Self {
            block_index: -1,
            // Python's `_u.get("input_tokens", 0)` starts both counters at
            // zero; only a present-but-malformed value makes them unusable.
            input_tokens: Some(0),
            output_tokens: Some(0),
            ..Self::default()
        }
    }
}

fn reported_model(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn set_counter(state: &mut StreamState, holder: Option<&Value>, key: &str, output: bool) {
    let Some(object) = holder.and_then(Value::as_object) else {
        return;
    };
    if object.contains_key(key) {
        state.usage_seen = true;
        let current = if output {
            &mut state.output_tokens
        } else {
            &mut state.input_tokens
        };
        *current = count_from(object.get(key));
    }
}

fn block_start(event: &Value, state: &mut StreamState) {
    state.block_index = event
        .get("index")
        .and_then(Value::as_i64)
        .unwrap_or(state.block_index + 1);
    let Some(block) = event.get("content_block") else {
        return;
    };
    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
        return;
    }
    let id = block
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map_or_else(|| format!("call_{}", state.block_index), str::to_owned);
    let name = block
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    state.blocks.insert(
        state.block_index,
        ToolCallWire {
            id,
            name: name.to_owned(),
            arguments: String::new(),
            extra_content: None,
        },
    );
}

fn block_delta(event: &Value, state: &mut StreamState, out: &mut Vec<String>) {
    let Some(value) = event.get("delta") else {
        return;
    };
    match value.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            if let Some(text) = value.get("text").and_then(Value::as_str)
                && !text.is_empty()
            {
                out.push(delta(text, false));
            }
        }
        Some("input_json_delta") => {
            let index = event
                .get("index")
                .and_then(Value::as_i64)
                .unwrap_or(state.block_index);
            let Some(partial) = value
                .get("partial_json")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
            else {
                return;
            };
            let Some(block) = state.blocks.get_mut(&index) else {
                return;
            };
            block.arguments.push_str(partial);
            if is_document_tool(&block.name) {
                let mut payload = JsonObject::with_capacity(4);
                payload.insert("type", "tool_call_delta");
                payload.insert("index", index);
                payload.insert("name", block.name.as_str());
                payload.insert("arg_delta", partial);
                out.push(frame(payload));
            }
        }
        _ => {}
    }
}

fn message_start(event: &Value, model: &str, state: &mut StreamState, out: &mut Vec<String>) {
    let message = event.get("message");
    if let Some(reported) = reported_model(message.and_then(|m| m.get("model"))) {
        reported.clone_into(&mut state.actual_model);
        if !state.model_announced && !same_model(reported, model) {
            state.model_announced = true;
            out.push(model_actual(model, reported));
        }
    }
    // cache_read/cache_creation counters are logged by the Python but never
    // emitted on the wire, so only input_tokens is captured here.
    set_counter(
        state,
        message.and_then(|m| m.get("usage")),
        "input_tokens",
        false,
    );
}

fn error_event(value: &Value) -> String {
    let text = value
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| python_string(value), str::to_owned);
    let text = if text.is_empty() {
        String::from("Unknown error")
    } else {
        text
    };
    error(text, provider_error_status(value, 400))
}

fn finish_message(state: &StreamState, model: &str, out: &mut Vec<String>) {
    let calls: Vec<ToolCallWire> = state.blocks.values().cloned().collect();
    if let Some(event) = tool_calls(&calls) {
        out.push(event);
    }
    if state.usage_seen
        && let (Some(input), Some(output)) = (state.input_tokens, state.output_tokens)
    {
        out.push(usage(input, output, None, None, &state.actual_model, model));
    }
    out.push(done());
}

/// Parse the provider's SSE lines into the exact chunks the Python yields.
#[must_use]
pub fn parse_anthropic_stream(lines: &[String], model: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut state = StreamState::new();

    for line in lines {
        if !line.starts_with("data:") {
            continue;
        }
        let data = line[5..].trim();
        if !data.starts_with('{') {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let Some(kind) = event.get("type").and_then(Value::as_str) else {
            continue;
        };
        match kind {
            "content_block_start" => block_start(&event, &mut state),
            "content_block_delta" => block_delta(&event, &mut state, &mut out),
            "message_start" => message_start(&event, model, &mut state, &mut out),
            "message_delta" => set_counter(&mut state, event.get("usage"), "output_tokens", true),
            "message_stop" => {
                finish_message(&state, model, &mut out);
                return out;
            }
            "error" => {
                let error_value = event.get("error").unwrap_or(&Value::Null);
                out.push(error_event(error_value));
                return out;
            }
            _ => {}
        }
    }
    out.push(done());
    out
}

fn is_document_tool(name: &str) -> bool {
    matches!(
        name,
        "create_document" | "update_document" | "edit_document"
    )
}

#[cfg(test)]
mod tests {

    #[test]
    fn wiring_emits_plain_text_for_harmony_markers() {
        let event = String::from(
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"<|channel|>analysis<|message|>secret<|end|>\"}}\n\n",
        );
        let stop = String::from("data: {\"type\":\"message_stop\"}\n\n");
        // Upstream's Anthropic branch emits the marker text verbatim: no router.
        assert_eq!(
            parse_anthropic_stream(&[event, stop], "m")[0],
            "data: {\"delta\": \"<|channel|>analysis<|message|>secret<|end|>\"}\n\n"
        );
    }

    use super::*;

    fn line(json: &str) -> String {
        format!("data: {json}")
    }

    #[test]
    fn text_delta_and_usage_are_byte_exact() {
        let lines = vec![
            line(
                r#"{"type":"message_start","message":{"model":"claude-3-5-sonnet","usage":{"input_tokens":10}}}"#,
            ),
            line(r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi"}}"#),
            line(r#"{"type":"message_delta","usage":{"output_tokens":3}}"#),
            line(r#"{"type":"message_stop"}"#),
        ];
        assert_eq!(
            parse_anthropic_stream(&lines, "claude-test"),
            vec![
                String::from(
                    "data: {\"type\": \"model_actual\", \"requested_model\": \"claude-test\", \"model\": \"claude-3-5-sonnet\"}\n\n"
                ),
                String::from("data: {\"delta\": \"Hi\"}\n\n"),
                String::from(
                    "data: {\"type\": \"usage\", \"data\": {\"input_tokens\": 10, \"output_tokens\": 3, \"model\": \"claude-3-5-sonnet\", \"requested_model\": \"claude-test\"}}\n\n"
                ),
                String::from("data: [DONE]\n\n"),
            ]
        );
    }

    #[test]
    fn tool_use_blocks_accumulate_arguments() {
        let lines = vec![
            line(
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_1","name":"get_weather"}}"#,
            ),
            line(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"city\":"}}"#,
            ),
            line(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"Paris\"}"}}"#,
            ),
            line(r#"{"type":"message_stop"}"#),
        ];
        let out = parse_anthropic_stream(&lines, "claude-test");
        assert_eq!(
            out[0],
            "data: {\"type\": \"tool_calls\", \"calls\": [{\"id\": \"toolu_1\", \"name\": \"get_weather\", \"arguments\": \"{\\\"city\\\":\\\"Paris\\\"}\"}]}\n\n"
        );
    }
}
