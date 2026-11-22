//! `ChatGPT` Responses (`event:`-named) stream parser
//! (Python `src/llm_core.py:2680-2781`).
//!
//! The Responses API names events with `event: <name>` lines and puts the
//! payload in `data:` frames; some gateways omit the `type` key and rely on
//! the event-name line. This module owns that wire half and emits the same
//! internal SSE vocabulary as the Python.
//!
//! Covered: named events with or without a `type` key, `data:` with and
//! without a space, text deltas, model provenance, the four usage-key
//! spellings, and both terminal error shapes.

use serde_json::Value;

use crate::{
    llm_call::provider_error_status,
    stream::{
        guard::DegenerateGuard,
        shared::{
            count_from, delta, done, error_status_text, model_actual, python_string, same_model,
            usage,
        },
    },
};

fn reported_model(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

fn object_field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a Value> {
    value
        .and_then(Value::as_object)
        .and_then(|object| object.get(key))
}

/// Parse the provider's SSE lines into the exact chunks the Python yields.
#[must_use]
pub fn parse_chatgpt_stream(lines: &[String], model: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut event_name = String::new();
    let mut actual_model = String::new();
    let mut model_announced = false;
    let mut guard = DegenerateGuard::new(model);

    for line in lines {
        if let Some(name) = line.strip_prefix("event:") {
            name.trim().clone_into(&mut event_name);
            continue;
        }
        if !line.starts_with("data:") {
            continue;
        }
        let data = line[5..].trim();
        if data.is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(event_name.as_str());

        // The provider's reported model may be nested under `response` or
        // sit at the top level; the response shape wins.
        let response = event.get("response");
        let reported = reported_model(object_field(response, "model"))
            .or_else(|| reported_model(event.get("model")));
        if let Some(reported) = reported {
            reported.clone_into(&mut actual_model);
            if !model_announced && !same_model(reported, model) {
                model_announced = true;
                out.push(model_actual(model, reported));
            }
        }

        match kind {
            "response.output_text.delta" => {
                if let Some(text) = event.get("delta").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    if let Some(error) = guard.check(text) {
                        out.push(error);
                        return out;
                    }
                    out.push(delta(text, false));
                }
            }
            "response.completed" => {
                if let Some(payload) = usage_payload(&event, model, &actual_model) {
                    out.push(payload);
                }
                out.push(done());
                return out;
            }
            "response.failed" | "error" => {
                out.push(error_frame(&event, kind));
                return out;
            }
            _ => {}
        }
    }
    out.push(done());
    out
}

/// Usage is nested under `response` for some producers and top-level for
/// others; all four token-key spellings are accepted.
fn usage_payload(event: &Value, model: &str, actual_model: &str) -> Option<String> {
    let usage_value = event
        .get("response")
        .and_then(|r| r.get("usage"))
        .or_else(|| event.get("usage"))?;
    let object = usage_value.as_object()?;
    if ![
        "input_tokens",
        "prompt_tokens",
        "output_tokens",
        "completion_tokens",
    ]
    .iter()
    .any(|key| object.contains_key(*key))
    {
        return None;
    }
    let input = if object.contains_key("input_tokens") {
        count_from(object.get("input_tokens"))?
    } else {
        count_from(object.get("prompt_tokens")).unwrap_or(0)
    };
    let output = if object.contains_key("output_tokens") {
        count_from(object.get("output_tokens"))?
    } else {
        count_from(object.get("completion_tokens")).unwrap_or(0)
    };
    Some(usage(input, output, None, None, actual_model, model))
}

fn error_frame(event: &Value, kind: &str) -> String {
    let response = event.get("response");
    let err = event
        .get("error")
        .or_else(|| object_field(response, "error"));
    let err = match err {
        Some(value) if !value.is_null() => value.clone(),
        _ if kind == "error" => {
            // Responses API `error` events carry code/message at the top
            // level, unlike `response.failed`.
            let mut fields = serde_json::Map::new();
            for key in [
                "type",
                "code",
                "message",
                "status",
                "status_code",
                "http_status",
            ] {
                if let Some(value) = event.get(key) {
                    fields.insert(key.to_owned(), value.clone());
                }
            }
            Value::Object(fields)
        }
        _ => Value::Null,
    };
    let text = err
        .get("message")
        .and_then(Value::as_str)
        .map_or_else(|| python_string(&err), str::to_owned);
    let status = provider_error_status(&err, 400);
    error_status_text(status, text)
}

#[cfg(test)]
mod tests {

    #[test]
    fn wiring_degenerate_run_stops_the_stream() {
        let line = String::from(
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat repeat \"}\n\n",
        );
        let out = parse_chatgpt_stream(&[line], "m");
        assert_eq!(out.len(), 1);
        assert!(out[0].contains("repeated 'repeat' 30 times"));
    }

    use super::*;

    #[test]
    fn named_events_without_type_are_parsed() {
        let lines = vec![
            String::from("event: response.output_text.delta"),
            String::from("data: {\"delta\":\"Hi\"}"),
            String::from("event: response.completed"),
            String::from("data: {\"usage\":{\"input_tokens\":3,\"output_tokens\":2}}"),
        ];
        assert_eq!(
            parse_chatgpt_stream(&lines, "gpt-5-codex"),
            vec![
                String::from("data: {\"delta\": \"Hi\"}\n\n"),
                String::from(
                    "data: {\"type\": \"usage\", \"data\": {\"input_tokens\": 3, \"output_tokens\": 2}}\n\n"
                ),
                String::from("data: [DONE]\n\n"),
            ]
        );
    }

    #[test]
    fn terminal_errors_use_the_status_text_shape() {
        let lines = vec![String::from(
            "data: {\"type\":\"error\",\"message\":\"bad request\",\"status_code\":400}",
        )];
        assert_eq!(
            parse_chatgpt_stream(&lines, "gpt-5-codex")[0],
            "event: error\ndata: {\"status\": 400, \"text\": \"bad request\"}\n\n"
        );
    }
}
