//! Wire-format helpers shared by the provider stream parsers.
//!
//! Every payload is built with the domain crate's ordered JSON value and
//! rendered with Python's `json.dumps` rules, because the Python producers
//! use plain `dict`s: key order and `ensure_ascii` are part of the contract.

use {
    odysseus_domain::events::{JsonObject, JsonValue, to_python_json},
    serde_json::Value,
};

/// One accumulated tool call, in the wire order the Python producers use.
#[derive(Debug, Clone, Default)]
pub(crate) struct ToolCallWire {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub extra_content: Option<JsonValue>,
}

/// `data: {payload}\n\n`
pub(crate) fn frame(payload: JsonObject) -> String {
    format!("data: {}\n\n", to_python_json(&JsonValue::Object(payload)))
}

/// A text fragment, optionally marked as model reasoning.
pub(crate) fn delta(text: &str, thinking: bool) -> String {
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("delta", text);
    if thinking {
        payload.insert("thinking", true);
    }
    frame(payload)
}

/// The end-of-stream sentinel.
pub(crate) fn done() -> String {
    String::from("data: [DONE]\n\n")
}

/// `{"type": "tool_calls", "calls": [...]}` for all accumulated calls.
pub(crate) fn tool_calls(calls: &[ToolCallWire]) -> Option<String> {
    if calls.is_empty() {
        return None;
    }
    let rendered: Vec<JsonValue> = calls
        .iter()
        .map(|call| {
            let mut object = JsonObject::with_capacity(4);
            object.insert("id", call.id.as_str());
            object.insert("name", call.name.as_str());
            object.insert("arguments", call.arguments.as_str());
            if let Some(extra) = &call.extra_content {
                object.insert("extra_content", extra.clone());
            }
            JsonValue::Object(object)
        })
        .collect();
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("type", "tool_calls");
    payload.insert("calls", rendered);
    Some(frame(payload))
}

/// `{"type": "usage", "data": {...}}` with the Python producers' key order.
pub(crate) fn usage(
    input_tokens: i64,
    output_tokens: i64,
    gen_tps: Option<f64>,
    prefill_tps: Option<f64>,
    actual_model: &str,
    requested_model: &str,
) -> String {
    let mut data = JsonObject::with_capacity(6);
    data.insert("input_tokens", input_tokens);
    data.insert("output_tokens", output_tokens);
    if let Some(rate) = gen_tps {
        data.insert("gen_tps", round_two(rate));
    }
    if let Some(rate) = prefill_tps {
        data.insert("prefill_tps", round_two(rate));
    }
    if !actual_model.is_empty() {
        data.insert("model", actual_model);
        if !same_model(actual_model, requested_model) {
            data.insert("requested_model", requested_model);
        }
    }
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("type", "usage");
    payload.insert("data", data);
    frame(payload)
}

/// `event: error\ndata: {"error": …, "status": …}\n\n`
pub(crate) fn error(text: String, status: u16) -> String {
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("error", text);
    payload.insert("status", i64::from(status));
    format!(
        "event: error\ndata: {}\n\n",
        to_python_json(&JsonValue::Object(payload))
    )
}

/// The terminal error shape of the `ChatGPT` Responses producer, whose key
/// order is `status` then `text` (not the other producers' `error` first).
pub(crate) fn error_status_text(status: u16, text: String) -> String {
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("status", i64::from(status));
    payload.insert("text", text);
    format!(
        "event: error\ndata: {}\n\n",
        to_python_json(&JsonValue::Object(payload))
    )
}

/// The degenerate-stream guard's terminal error frame. Its key order is
/// `status`, `text`, `error`, `fallback_eligible` and it is deliberately not
/// fallback-eligible: a wedged local model is not availability evidence.
pub(crate) fn guard_error(message: &str) -> String {
    let mut payload = JsonObject::with_capacity(4);
    payload.insert("status", 502);
    payload.insert("text", message);
    payload.insert("error", message);
    payload.insert("fallback_eligible", false);
    format!(
        "event: error\ndata: {}\n\n",
        to_python_json(&JsonValue::Object(payload))
    )
}

/// `{"type": "model_actual", "requested_model": …, "model": …}`
pub(crate) fn model_actual(requested: &str, actual: &str) -> String {
    let mut payload = JsonObject::with_capacity(3);
    payload.insert("type", "model_actual");
    payload.insert("requested_model", requested);
    payload.insert("model", actual);
    frame(payload)
}

/// The Python producers compare model names case-insensitively, trimmed.
pub(crate) fn same_model(left: &str, right: &str) -> bool {
    left.trim().eq_ignore_ascii_case(right.trim())
}

fn round_two(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

/// A safe integer token count, mirroring `_normalize_usage_counts`.
pub(crate) fn count_field(holder: &Value, key: &str) -> Option<i64> {
    count_from(holder.get(key))
}

/// The same count rule applied to an already-looked-up JSON value.
pub(crate) fn count_from(value: Option<&Value>) -> Option<i64> {
    match value {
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

/// Python's `str(value)` for the scalar shapes provider errors carry.
pub(crate) fn python_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::from("None"),
        Value::Bool(true) => String::from("True"),
        Value::Bool(false) => String::from("False"),
        other => other.to_string(),
    }
}

/// Convert a parsed `serde_json::Value` into the ordered domain value used
/// for byte-exact Python-style rendering.
pub(crate) fn as_json_value(value: &Value) -> JsonValue {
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

/// Whether a JSON value is empty in Python's truthiness sense.
pub(crate) fn is_empty(value: &Value) -> bool {
    match value {
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    }
}

/// Map a harmony built-in alias back to the real tool name
/// (`_unalias_harmony_tool_name`, `llm_core.py:1221`).
pub(crate) fn unalias_tool_name(name: &mut String, model: &str) {
    if !model.to_ascii_lowercase().contains("gpt-oss") {
        return;
    }
    let mapped = match name.as_str() {
        "run_python_code" => "python",
        "run_shell_command" => "bash",
        "web_browser_tool" => "browser",
        _ => return,
    };
    name.clear();
    name.push_str(mapped);
}
