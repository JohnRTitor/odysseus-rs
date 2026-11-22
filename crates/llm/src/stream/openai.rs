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
//! The Harmony router (T0507), degenerate-stream guard (T0508) and omitted-
//! `index` Gemini fix (T0503) are wired into this parser. `<think>`-markup
//! handling (T0509) stays in the renderer until the chat UI is built.

use {serde_json::Value, std::collections::BTreeMap};

use crate::{
    llm_call::provider_error_status,
    stream::{
        guard::DegenerateGuard,
        harmony::HarmonyRouter,
        shared::{
            ToolCallWire, as_json_value, delta, done, error, is_empty, model_actual, python_string,
            same_model, tool_calls, usage,
        },
    },
};

/// The parser's state across chunks of one stream.
#[derive(Debug)]
struct Parser<'a> {
    model: &'a str,
    actual_model: String,
    model_announced: bool,
    calls: BTreeMap<i64, ToolCallWire>,
    last_index: i64,
    guard: DegenerateGuard,
    router: HarmonyRouter,
}

impl<'a> Parser<'a> {
    fn new(model: &'a str) -> Self {
        Self {
            model,
            actual_model: String::new(),
            model_announced: false,
            calls: BTreeMap::new(),
            last_index: -1,
            guard: DegenerateGuard::new(model),
            router: HarmonyRouter::new(),
        }
    }

    /// Everything the Python emits when the stream ends, with or without a
    /// `[DONE]` sentinel: the accumulated tool calls, then `[DONE]`.
    fn finish(&mut self, out: &mut Vec<String>) {
        for (part, thinking) in self.router.flush() {
            out.push(delta(&part, thinking));
        }
        let calls: Vec<ToolCallWire> = self.calls.values().cloned().collect();
        if let Some(event) = tool_calls(&calls) {
            out.push(event);
        }
        out.push(done());
    }

    /// `_normalize_usage_counts` (`llm_core.py:26`) plus the `timings` block
    /// llama.cpp sends beside `usage`.
    fn usage_event(&self, chunk: &Value) -> Option<String> {
        let usage_value = chunk.get("usage")?;
        let prompt = crate::stream::shared::count_field(usage_value, "prompt_tokens")?;
        let completion = crate::stream::shared::count_field(usage_value, "completion_tokens")?;
        let timings = chunk.get("timings").and_then(Value::as_object);
        let gen_tps = timings
            .and_then(|t| t.get("predicted_per_second"))
            .and_then(Value::as_f64);
        let prefill_tps = timings
            .and_then(|t| t.get("prompt_per_second"))
            .and_then(Value::as_f64);
        Some(usage(
            prompt,
            completion,
            gen_tps,
            prefill_tps,
            &self.actual_model,
            self.model,
        ))
    }

    fn error_event(error_value: &Value) -> String {
        let text = error_value
            .get("message")
            .and_then(Value::as_str)
            .map_or_else(|| python_string(error_value), str::to_owned);
        error(text, provider_error_status(error_value, 400))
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
            out.push(model_actual(self.model, reported));
        }
    }

    fn accumulate_tool_calls(
        &mut self,
        delta_value: &serde_json::Map<String, Value>,
        out: &mut Vec<String>,
    ) {
        let Some(calls) = delta_value.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        for call in calls {
            let Some(call) = call.as_object() else {
                continue;
            };
            let function = call.get("function");
            // Gemini's OpenAI-compatible layer omits `index` on parallel
            // calls. A function name starts a new call, so allocate the next
            // free slot *above* any explicit index; an argument-only
            // continuation attaches to the most recently touched slot.
            let index = call
                .get("index")
                .and_then(Value::as_i64)
                .unwrap_or_else(|| {
                    let starts_call = function
                        .and_then(Value::as_object)
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty());
                    if starts_call || self.last_index < 0 {
                        self.calls.keys().max().copied().map_or(0, |max| max + 1)
                    } else {
                        self.last_index
                    }
                });
            self.last_index = index;
            let state = self.calls.entry(index).or_default();
            if let Some(id) = call.get("id").and_then(Value::as_str) {
                id.clone_into(&mut state.id);
            }
            if let Some(extra) = call.get("extra_content") {
                state.extra_content = Some(as_json_value(extra));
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
                    use odysseus_domain::events::JsonObject;
                    let mut payload = JsonObject::with_capacity(4);
                    payload.insert("type", "tool_call_delta");
                    payload.insert("index", index);
                    payload.insert("name", state.name.as_str());
                    payload.insert("arg_delta", arguments);
                    out.push(crate::stream::shared::frame(payload));
                }
            }
        }
    }

    /// Returns `true` when the degenerate guard aborted the stream.
    fn handle_chunk(&mut self, chunk: &Value, out: &mut Vec<String>) -> bool {
        self.announce_model(chunk, out);

        let choices = chunk.get("choices").and_then(Value::as_array);
        let delta_value = choices
            .and_then(|list| list.first())
            .and_then(Value::as_object)
            .and_then(|first| first.get("delta"))
            .and_then(Value::as_object);

        let has_output = delta_value.is_some_and(|d| {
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
            return false;
        }

        if let Some(delta_value) = delta_value {
            for key in ["reasoning_content", "reasoning", "thinking"] {
                if let Some(text) = delta_value.get(key).and_then(Value::as_str)
                    && !text.is_empty()
                {
                    if let Some(error) = self.guard.check(text) {
                        out.push(error);
                        return true;
                    }
                    out.push(delta(text, true));
                    break;
                }
            }
            if let Some(content) = delta_value.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                if let Some(error) = self.guard.check(content) {
                    out.push(error);
                    return true;
                }
                for (part, thinking) in self.router.feed(content) {
                    out.push(delta(&part, thinking));
                }
            }
            self.accumulate_tool_calls(delta_value, out);
            return false;
        }

        // A bare `{"text": …}` chunk is the legacy/Ollama-compatible shape;
        // the harmony router emits a plain delta for ordinary text.
        if let Some(text) = chunk.get("text").and_then(Value::as_str)
            && !text.is_empty()
        {
            if let Some(error) = self.guard.check(text) {
                out.push(error);
                return true;
            }
            for (part, thinking) in self.router.feed(text) {
                out.push(delta(&part, thinking));
            }
        }
        false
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
            if let Some(error_value) = chunk.get("error") {
                out.push(Self::error_event(error_value));
                return out;
            }
            if self.handle_chunk(&chunk, &mut out) {
                return out;
            }
        }
        self.finish(&mut out);
        out
    }
}

fn is_document_tool(name: &str) -> bool {
    matches!(
        name,
        "create_document" | "update_document" | "edit_document"
    )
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

    #[test]
    fn wiring_degenerate_run_stops_the_stream() {
        let line = format!(
            "data: {}\n\n",
            r#"{"choices":[{"delta":{"content":"repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat "}}]}"#
        );
        let out = parse_openai_stream(&[line], "m");
        assert_eq!(out.len(), 1);
        assert!(out[0].starts_with("event: error\ndata: {\"status\": 502"));
        assert!(out[0].contains("repeated 'repeat' 30 times"));
    }

    #[test]
    fn wiring_harmony_markers_route_to_thinking() {
        let lines = vec![
            String::from(
                "data: {\"choices\":[{\"delta\":{\"content\":\"<|channel|>analysis<|message|>secret<|end|>\"}}]}\n\n",
            ),
            String::from("data: [DONE]\n\n"),
        ];
        assert_eq!(
            parse_openai_stream(&lines, "m"),
            vec![
                String::from("data: {\"delta\": \"secret\", \"thinking\": true}\n\n"),
                String::from("data: [DONE]\n\n"),
            ]
        );
    }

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
