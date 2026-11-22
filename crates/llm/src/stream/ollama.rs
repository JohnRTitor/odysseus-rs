//! Native Ollama NDJSON stream parser (Python `src/llm_core.py:2802-2875`).
//!
//! Ollama's `/api/chat` answers one JSON object per line rather than SSE
//! frames. The Python emits the same internal SSE vocabulary for both, so
//! this parser shares the wire-format helpers with the OpenAI-compatible one.
//!
//! Covered here: content and `thinking` deltas, model provenance, error
//! payloads, native tool calls and the terminal `done` chunk with usage.
//! The Harmony router is wired in, matching the Python native branch. The
//! degenerate guard is deliberately NOT used here: upstream applies it only
//! to the OpenAI-compatible and Responses branches.

use serde_json::Value;

use crate::{
    llm_call::provider_error_status,
    stream::{
        harmony::HarmonyRouter,
        shared::{
            ToolCallWire, as_json_value, count_field, delta, done, error, model_actual,
            python_string, tool_calls, usage,
        },
    },
};

fn reported_model(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

fn error_event(value: &Value) -> String {
    let text = value
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| python_string(value), str::to_owned);
    let text = if text.is_empty() {
        String::from("Ollama request failed")
    } else {
        text
    };
    error(text, provider_error_status(value, 400))
}

fn accumulate_calls(message: Option<&Value>, model: &str, calls: &mut Vec<ToolCallWire>) {
    if let Some(tool_calls_value) = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for call in tool_calls_value {
            let Some(function) = call.get("function") else {
                continue;
            };
            let Some(name) = function.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name.is_empty() {
                continue;
            }
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map_or_else(|| format!("call_{}", calls.len()), str::to_owned);
            let arguments = function.get("arguments").unwrap_or(&Value::Null);
            let arguments = if arguments.is_null() {
                String::from("{}")
            } else {
                odysseus_domain::events::to_python_json(&as_json_value(arguments))
            };
            let mut wire = ToolCallWire {
                id,
                name: name.to_owned(),
                arguments,
                extra_content: None,
            };
            // Harmony aliases are mapped back by the Python before the
            // call is appended; for ordinary models the name is unchanged.
            crate::stream::shared::unalias_tool_name(&mut wire.name, model);
            calls.push(wire);
        }
    }
}

fn finish(
    calls: &[ToolCallWire],
    router: &mut HarmonyRouter,
    chunk: &Value,
    actual_model: &str,
    model: &str,
    mut out: Vec<String>,
) -> Vec<String> {
    for (part, thinking) in router.flush() {
        out.push(delta(&part, thinking));
    }
    if let Some(event) = tool_calls(calls) {
        out.push(event);
    }
    if let Some((input, output)) = usage_counts(chunk) {
        out.push(usage(input, output, None, None, actual_model, model));
    }
    out.push(done());
    out
}

/// Parse the provider's NDJSON lines into the exact chunks the Python yields.
#[must_use]
pub fn parse_ollama_stream(lines: &[String], model: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut calls: Vec<ToolCallWire> = Vec::new();
    let mut actual_model = String::new();
    let mut model_announced = false;
    let mut router = HarmonyRouter::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(error_value) = chunk.get("error") {
            out.push(error_event(error_value));
            return out;
        }
        if let Some(reported) = reported_model(chunk.get("model")) {
            reported.clone_into(&mut actual_model);
            if !model_announced && !crate::stream::shared::same_model(reported, model) {
                model_announced = true;
                out.push(model_actual(model, reported));
            }
        }

        let message = chunk.get("message");
        if let Some(thinking) = message
            .and_then(|m| m.get("thinking"))
            .and_then(Value::as_str)
            && !thinking.is_empty()
        {
            out.push(delta(thinking, true));
        }
        if let Some(content) = message
            .and_then(|m| m.get("content"))
            .and_then(Value::as_str)
            && !content.is_empty()
        {
            for (part, thinking) in router.feed(content) {
                out.push(delta(&part, thinking));
            }
        }
        accumulate_calls(message, model, &mut calls);

        if is_truthy(chunk.get("done")) {
            return finish(&calls, &mut router, &chunk, &actual_model, model, out);
        }
    }
    for (part, thinking) in router.flush() {
        out.push(delta(&part, thinking));
    }
    out.push(done());
    out
}

/// Python's `dict.get(key, 0)` plus `_normalize_usage_counts`: a present but
/// malformed value suppresses the event; a missing one reads as zero.
fn usage_counts(chunk: &Value) -> Option<(i64, i64)> {
    let prompt = chunk.get("prompt_eval_count");
    let completion = chunk.get("eval_count");
    if prompt.is_none() && completion.is_none() {
        return None;
    }
    let input = if prompt.is_some() {
        count_field(chunk, "prompt_eval_count")?
    } else {
        0
    };
    let output = if completion.is_some() {
        count_field(chunk, "eval_count")?
    } else {
        0
    };
    Some((input, output))
}

#[cfg(test)]
mod tests {

    #[test]
    fn wiring_has_no_guard_but_does_route_harmony() {
        let degenerate = format!(
            r#"{{"message":{{"content":"{}"}},"done":true}}"#,
            "repeat ".repeat(30)
        );
        let out = parse_ollama_stream(&[degenerate], "m");
        // Upstream's native Ollama branch has no degenerate guard.
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("repeat "));
        let harmony =
            r#"{"message":{"content":"<|channel|>analysis<|message|>secret<|end|>"},"done":true}"#;
        assert_eq!(
            parse_ollama_stream(&[String::from(harmony)], "m"),
            vec![
                String::from("data: {\"delta\": \"secret\", \"thinking\": true}\n\n"),
                String::from("data: [DONE]\n\n"),
            ]
        );
    }

    use super::*;

    #[test]
    fn streams_thinking_then_content_then_usage() {
        let lines = vec![
            String::from(
                r#"{"model":"llama3","message":{"thinking":"hm","content":"Hi"},"done":false}"#,
            ),
            String::from(
                r#"{"model":"llama3","message":{"content":" there"},"done":true,"prompt_eval_count":10,"eval_count":3}"#,
            ),
        ];
        assert_eq!(
            parse_ollama_stream(&lines, "llama3"),
            vec![
                String::from("data: {\"delta\": \"hm\", \"thinking\": true}\n\n"),
                String::from("data: {\"delta\": \"Hi\"}\n\n"),
                String::from("data: {\"delta\": \" there\"}\n\n"),
                String::from(
                    "data: {\"type\": \"usage\", \"data\": {\"input_tokens\": 10, \"output_tokens\": 3, \"model\": \"llama3\"}}\n\n"
                ),
                String::from("data: [DONE]\n\n"),
            ]
        );
    }

    #[test]
    fn a_payload_after_done_is_never_emitted() {
        let lines = vec![
            String::from(r#"{"message":{"content":"A"},"done":true}"#),
            String::from(r#"{"message":{"content":"B"}}"#),
        ];
        assert_eq!(parse_ollama_stream(&lines, "llama3").len(), 2);
    }

    #[test]
    fn tool_calls_use_python_dict_rendering() {
        let lines = vec![String::from(
            r#"{"message":{"tool_calls":[{"id":"call_1","function":{"name":"get_weather","arguments":{"city":"Paris"}}}]},"done":true}"#,
        )];
        let out = parse_ollama_stream(&lines, "llama3");
        assert_eq!(
            out[0],
            "data: {\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_1\", \"name\": \"get_weather\", \"arguments\": \"{\\\"city\\\": \\\"Paris\\\"}\"}]}\n\n"
        );
    }
}
