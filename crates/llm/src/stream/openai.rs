//! OpenAI-compatible SSE stream parser (Python `src/llm_core.py:3098-3343`).
//!
//! The upstream `stream_llm` mixes transport, prompt assembly, tool-policy
//! state and wire parsing in one async generator. This module owns the wire
//! half: given the provider's SSE lines, it returns the exact bytes the
//! Python would yield.
//!
//! # What this unit covers
//!
//! * `data:` with **or without** a space after the colon (SSE makes the space
//!   optional; the Python bug at `llm_core.py:3102` dropped whole streams from
//!   gateways that omit it);
//! * `[DONE]` framing, blank/non-data lines, malformed JSON, `error` payloads;
//! * content and reasoning deltas, provider model announcements, usage chunks;
//! * native tool-call accumulation with explicit indices.
//!
//! Harmony channel routing (T0507), the degenerate-stream guard (T0508), the
//! omitted-`index` Gemini fix (T0503) and `<think>`-markup handling (T0509)
//! are separate units and are deliberately not folded in here.
//!
//! Byte identity comes from `odysseus_domain::events::to_python_json`, the
//! same Python-compatible formatter the SSE vocabulary uses.

use {
    odysseus_domain::events::{JsonObject, JsonValue, to_python_json},
    serde_json::Value,
    std::collections::BTreeMap,
};

use crate::llm_call::provider_error_status;

/// One accumulated native tool call.
#[derive(Debug, Clone, Default)]
struct ToolCallState {
    id: String,
    name: String,
    arguments: String,
    extra_content: Option<Value>,
}

/// The parser's state across chunks of one stream.
#[derive(Debug)]
struct Parser<'a> {
    model: &'a str,
    actual_model: String,
    model_announced: bool,
    calls: BTreeMap<i64, ToolCallState>,
    last_index: i64,
}

impl<'a> Parser<'a> {
    fn new(model: &'a str) -> Self {
        Self {
            model,
            actual_model: String::new(),
            model_announced: false,
            calls: BTreeMap::new(),
            last_index: -1,
        }
    }

    fn frame(payload: JsonObject) -> String {
        format!("data: {}\n\n", to_python_json(&JsonValue::Object(payload)))
    }

    fn delta(text: &str, thinking: bool) -> String {
        let mut payload = JsonObject::with_capacity(2);
        payload.insert("delta", text);
        if thinking {
            payload.insert("thinking", true);
        }
        Self::frame(payload)
    }

    fn done() -> String {
        String::from("data: [DONE]\n\n")
    }

    /// The `tool_calls` event the Python emits just before `[DONE]`.
    fn tool_calls_event(&self) -> Option<String> {
        if self.calls.is_empty() {
            return None;
        }
        let calls: Vec<JsonValue> = self
            .calls
            .values()
            .map(|call| {
                let mut object = JsonObject::with_capacity(4);
                object.insert("id", call.id.as_str());
                object.insert("name", call.name.as_str());
                object.insert("arguments", call.arguments.as_str());
                if let Some(extra) = &call.extra_content {
                    object.insert("extra_content", as_json_value(extra));
                }
                JsonValue::Object(object)
            })
            .collect();
        let mut payload = JsonObject::with_capacity(2);
        payload.insert("type", "tool_calls");
        payload.insert("calls", calls);
        Some(Self::frame(payload))
    }

    /// Everything the Python emits when the stream ends, with or without a
    /// `[DONE]` sentinel: a final `[DONE]` and the accumulated tool calls.
    fn finish(&self, out: &mut Vec<String>) {
        if let Some(event) = self.tool_calls_event() {
            out.push(event);
        }
        out.push(Self::done());
    }

    /// `_normalize_usage_counts` (`llm_core.py:26`) plus the `timings` block
    /// llama.cpp sends beside `usage`.
    fn usage_event(&self, chunk: &Value) -> Option<String> {
        let usage = chunk.get("usage")?;
        let prompt = count_field(usage, "prompt_tokens")?;
        let completion = count_field(usage, "completion_tokens")?;
        let mut data = JsonObject::with_capacity(6);
        data.insert("input_tokens", prompt);
        data.insert("output_tokens", completion);
        if let Some(timings) = chunk.get("timings").and_then(Value::as_object) {
            if let Some(rate) = timings.get("predicted_per_second").and_then(Value::as_f64) {
                data.insert("gen_tps", round_two(rate));
            }
            if let Some(rate) = timings.get("prompt_per_second").and_then(Value::as_f64) {
                data.insert("prefill_tps", round_two(rate));
            }
        }
        if !self.actual_model.is_empty() {
            data.insert("model", self.actual_model.as_str());
            if !same_model(&self.actual_model, self.model) {
                data.insert("requested_model", self.model);
            }
        }
        let mut payload = JsonObject::with_capacity(2);
        payload.insert("type", "usage");
        payload.insert("data", data);
        Some(Self::frame(payload))
    }

    fn error_event(error: &Value) -> String {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| python_string(error), str::to_owned);
        let status = provider_error_status(error, 400);
        let mut payload = JsonObject::with_capacity(2);
        payload.insert("error", text);
        payload.insert("status", i64::from(status));
        format!(
            "event: error\ndata: {}\n\n",
            to_python_json(&JsonValue::Object(payload))
        )
    }

    fn announce_model(&mut self, chunk: &Value, out: &mut Vec<String>) {
        let Some(reported) = chunk.get("model").and_then(Value::as_str) else {
            return;
        };
        let reported = reported.trim();
        if reported.is_empty() {
            return;
        }
        reported.clone_into(&mut self.actual_model);
        if !self.model_announced && !same_model(reported, self.model) {
            self.model_announced = true;
            let mut payload = JsonObject::with_capacity(3);
            payload.insert("type", "model_actual");
            payload.insert("requested_model", self.model);
            payload.insert("model", reported);
            out.push(Self::frame(payload));
        }
    }

    fn accumulate_tool_calls(&mut self, delta: &Value, out: &mut Vec<String>) {
        let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        for call in calls {
            let Some(call) = call.as_object() else {
                continue;
            };
            let function = call.get("function");
            let index = call
                .get("index")
                .and_then(Value::as_i64)
                .unwrap_or(self.last_index);
            self.last_index = index;
            let state = self.calls.entry(index).or_default();
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                id.clone_into(&mut state.id);
            }
            if let Some(extra) = call.get("extra_content") {
                state.extra_content = Some(extra.clone());
            }
            let Some(function) = function.and_then(Value::as_object) else {
                continue;
            };
            if let Some(name) = function.get("name").and_then(Value::as_str) {
                name.clone_into(&mut state.name);
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                if !arguments.is_empty() {
                    state.arguments.push_str(arguments);
                }
                if is_document_tool(&state.name) && !arguments.is_empty() {
                    let mut payload = JsonObject::with_capacity(4);
                    payload.insert("type", "tool_call_delta");
                    payload.insert("index", index);
                    payload.insert("name", state.name.as_str());
                    payload.insert("arg_delta", arguments);
                    out.push(Self::frame(payload));
                }
            }
        }
    }

    fn handle_chunk(&mut self, chunk: &Value, out: &mut Vec<String>) {
        self.announce_model(chunk, out);

        let choices = chunk.get("choices").and_then(Value::as_array);
        let delta = choices
            .and_then(|list| list.first())
            .and_then(Value::as_object)
            .and_then(|first| first.get("delta"))
            .and_then(Value::as_object);

        let has_output = delta.is_some_and(|d| {
            [
                "content",
                "reasoning_content",
                "reasoning",
                "thinking",
                "tool_calls",
            ]
            .iter()
            .any(|key| {
                d.get(*key)
                    .is_some_and(|value| !value.is_null() && !is_empty(value))
            })
        });
        if !has_output && chunk.get("usage").is_some_and(Value::is_object) {
            if let Some(event) = self.usage_event(chunk) {
                out.push(event);
            }
            return;
        }

        if let Some(delta) = delta {
            for key in ["reasoning_content", "reasoning", "thinking"] {
                if let Some(text) = delta.get(key).and_then(Value::as_str)
                    && !text.is_empty()
                {
                    out.push(Self::delta(text, true));
                    break;
                }
            }
            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                out.push(Self::delta(content, false));
            }
            self.accumulate_tool_calls(&Value::Object(delta.clone()), out);
            return;
        }

        // A bare `{"text": …}` chunk is the Ollama/legacy shape; the Python
        // feeds it through the harmony router, which emits a plain delta for
        // ordinary (non-marker) text.
        if let Some(text) = chunk.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            out.push(Self::delta(text, false));
        }
    }

    fn run(mut self, lines: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            // SSE allows `data:value` without the space. The original bug was
            // gating on `"data: "`, which dropped the entire stream.
            let Some(rest) = line.strip_prefix("data:") else {
                continue;
            };
            let data = rest.trim();
            if data == "[DONE]" {
                self.finish(&mut out);
                return out;
            }
            if data.is_empty() || !data.starts_with('{') {
                continue;
            }
            let Ok(chunk) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            if let Some(error) = chunk.get("error") {
                out.push(Self::error_event(error));
                return out;
            }
            self.handle_chunk(&chunk, &mut out);
        }
        self.finish(&mut out);
        out
    }
}

/// Convert a parsed `serde_json::Value` into the ordered domain value used
/// for byte-exact Python-style rendering.
fn as_json_value(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Bool(flag) => JsonValue::Bool(*flag),
        Value::Number(number) => number.as_i64().map_or_else(
            || JsonValue::Float(number.as_f64().unwrap_or(0.0)),
            JsonValue::Int,
        ),
        Value::String(text) => JsonValue::Str(text.clone()),
        Value::Array(items) => JsonValue::Array(items.iter().map(as_json_value).collect()),
        Value::Object(fields) => {
            let mut object = JsonObject::with_capacity(fields.len());
            for (key, value) in fields {
                object.insert(key.as_str(), as_json_value(value));
            }
            JsonValue::Object(object)
        }
    }
}

fn is_empty(value: &Value) -> bool {
    match value {
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

fn count_field(usage: &Value, key: &str) -> Option<i64> {
    match usage.get(key) {
        Some(Value::Number(number)) if number.is_u64() => i64::try_from(number.as_u64()?).ok(),
        Some(Value::Number(number)) if number.is_i64() && number.as_i64()? >= 0 => number.as_i64(),
        Some(Value::Number(number)) if number.is_f64() => {
            let value = number.as_f64()?;
            if value.is_finite() && value.fract() == 0.0 && value >= 0.0 && value < 2f64.powi(63) {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "the value was just checked to be integral, finite and within i64 range"
                )]
                let count = value as i64;
                Some(count)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn same_model(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

fn round_two(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn is_document_tool(name: &str) -> bool {
    matches!(
        name,
        "create_document" | "update_document" | "edit_document"
    )
}

fn python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::from("None"),
        Value::Bool(true) => String::from("True"),
        Value::Bool(false) => String::from("False"),
        other => other.to_string(),
    }
}

/// Parse the provider's SSE lines into the exact chunks the Python yields.
#[must_use]
pub fn parse_openai_stream(lines: &[String], model: &str) -> Vec<String> {
    Parser::new(model).run(lines)
}

/// The test suite's helper: concatenate ordinary `delta` payloads.
#[must_use]
pub fn delta_text(chunks: &[String]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        for line in chunk.split('\n') {
            let line = line.trim();
            let Some(payload) = line.strip_prefix("data: ") else {
                continue;
            };
            if payload == "[DONE]" {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if let Some(text) = value.get("delta").and_then(Value::as_str)
                && value.get("thinking").and_then(Value::as_bool) != Some(true)
            {
                out.push_str(text);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_data_with_or_without_a_space() {
        let no_space = vec![
            String::from("data:{\"choices\":[{\"delta\":{\"content\":\"Hi\"}}]}"),
            String::from("data:[DONE]"),
        ];
        assert_eq!(
            parse_openai_stream(&no_space, "gpt-4o-test"),
            vec![
                String::from("data: {\"delta\": \"Hi\"}\n\n"),
                String::from("data: [DONE]\n\n"),
            ]
        );
        let with_space = vec![
            String::from("data: {\"choices\":[{\"delta\":{\"content\":\"Yo\"}}]}"),
            String::from("data: [DONE]"),
        ];
        assert_eq!(
            delta_text(&parse_openai_stream(&with_space, "gpt-4o-test")),
            "Yo"
        );
    }

    #[test]
    fn a_payload_after_done_is_never_emitted() {
        let lines = vec![
            String::from("data: {\"choices\":[{\"delta\":{\"content\":\"A\"}}]}"),
            String::from("data: [DONE]"),
            String::from("data: {\"choices\":[{\"delta\":{\"content\":\"B\"}}]}"),
        ];
        assert_eq!(delta_text(&parse_openai_stream(&lines, "gpt-4o-test")), "A");
    }

    #[test]
    fn usage_and_model_announcements_are_byte_exact() {
        let lines = vec![
            String::from(
                "data: {\"model\":\"gpt-4o-2024-08-06\",\"choices\":[{\"delta\":{\"content\":\"A\"}}]}",
            ),
            String::from("data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":4}}"),
            String::from("data: [DONE]"),
        ];
        let out = parse_openai_stream(&lines, "gpt-4o-test");
        assert_eq!(
            out[0],
            "data: {\"type\": \"model_actual\", \"requested_model\": \"gpt-4o-test\", \"model\": \"gpt-4o-2024-08-06\"}\n\n"
        );
        assert_eq!(
            out[2],
            "data: {\"type\": \"usage\", \"data\": {\"input_tokens\": 10, \"output_tokens\": 4, \"model\": \"gpt-4o-2024-08-06\", \"requested_model\": \"gpt-4o-test\"}}\n\n"
        );
    }

    #[test]
    fn tool_calls_accumulate_and_flush_before_done() {
        let lines = vec![
            String::from(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}",
            ),
            String::from(
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Paris\\\"}\"}}]}}]}",
            ),
            String::from("data: [DONE]"),
        ];
        let out = parse_openai_stream(&lines, "gpt-4o-test");
        assert_eq!(
            out[0],
            "data: {\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_1\", \"name\": \"get_weather\", \"arguments\": \"{\\\"city\\\":\\\"Paris\\\"}\"}]}\n\n"
        );
        assert_eq!(out[1], "data: [DONE]\n\n");
    }

    #[test]
    fn non_ascii_deltas_use_python_escapes() {
        let lines = vec![
            String::from("data: {\"choices\":[{\"delta\":{\"content\":\"café 😀\"}}]}"),
            String::from("data: [DONE]"),
        ];
        assert_eq!(
            parse_openai_stream(&lines, "gpt-4o-test")[0],
            "data: {\"delta\": \"caf\\u00e9 \\ud83d\\ude00\"}\n\n"
        );
    }
}
