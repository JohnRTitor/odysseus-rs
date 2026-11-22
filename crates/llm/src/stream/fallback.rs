//! Pure fallback decisions and notice framing (Python `src/llm_core.py:3363-3435,3654-3687`).
//!
//! The fallback chain itself needs transport and route state, but the three
//! decisions it makes from a failed candidate's SSE error chunk are pure:
//! the human summary shown in the notice, the integer status, and whether a
//! provider explicitly overrode eligibility. This module owns those, plus
//! the exact notice frame emitted when a non-primary candidate is the first
//! to produce real output.

use {
    odysseus_domain::events::{JsonObject, JsonValue},
    serde_json::Value,
};

use crate::stream::shared::frame;

const DEFAULT_REASON: &str = "primary model failed";

/// The status set that may trigger a fallback when no provider override is
/// present (T0512).
pub const DEFAULT_ELIGIBLE_STATUSES: [i64; 10] = [408, 425, 429, 500, 502, 503, 504, 507, 508, 529];

/// One failure recorded while walking the candidate list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// Position of the failed candidate in the list.
    pub candidate_index: i64,
    /// The model the candidate was asked to use.
    pub model: String,
    /// Its HTTP status, when known.
    pub status: Option<i64>,
}

/// The decisions taken from one failed candidate's error chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Short human reason for the fallback notice.
    pub summary: String,
    /// Normalized HTTP status, when the chunk carries one.
    pub status: Option<i64>,
    /// An explicit `fallback_eligible` decision from the adapter.
    pub override_eligible: Option<bool>,
    /// Whether this failure may be followed by another candidate.
    pub eligible: bool,
}

fn data_payload(chunk: &str) -> Option<Value> {
    for line in chunk.split('\n') {
        let Some(raw) = line.strip_prefix("data: ") else {
            continue;
        };
        return serde_json::from_str(raw).ok();
    }
    None
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::from("None"),
        Value::Bool(true) => String::from("True"),
        Value::Bool(false) => String::from("False"),
        other => other.to_string(),
    }
}

fn chars_take(text: &str, count: usize) -> &str {
    match text.char_indices().nth(count) {
        Some((byte, _)) => &text[..byte],
        None => text,
    }
}

/// `_summarize_stream_error`: the short reason shown in a fallback notice.
#[must_use]
pub fn summarize_stream_error(chunk: Option<&str>) -> String {
    let Some(chunk) = chunk.filter(|text| !text.is_empty()) else {
        return String::from(DEFAULT_REASON);
    };
    let Some(payload) = data_payload(chunk) else {
        return String::from(DEFAULT_REASON);
    };
    let text = payload
        .get("text")
        .filter(|value| !value.is_null() && value.as_str().is_some_and(|s| !s.is_empty()))
        .or_else(|| {
            payload
                .get("error")
                .filter(|value| !value.is_null() && value.as_str().is_some_and(|s| !s.is_empty()))
        })
        .map_or_else(String::new, python_str);
    let status = payload.get("status").filter(|value| !value.is_null());
    let mut message = match status {
        Some(status) => format!("HTTP {}: ", python_str(status)),
        None => String::new(),
    };
    message.push_str(&text);
    let message = chars_take(&message, 200).trim().to_owned();
    if message.is_empty() {
        String::from(DEFAULT_REASON)
    } else {
        message
    }
}

/// Python's `_normalize_http_status`: only genuine three-digit values.
#[must_use]
pub fn normalize_http_status(value: &Value) -> Option<i64> {
    let status = match value {
        Value::Number(number) if number.is_i64() => number.as_i64()?,
        Value::Number(number) if number.is_u64() => i64::try_from(number.as_u64()?).ok()?,
        Value::Number(number) if number.is_f64() => {
            let number = number.as_f64()?;
            if !number.is_finite() || number.fract() != 0.0 {
                return None;
            }
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the value was just checked to be finite and integral; the range check below rejects anything outside i64"
            )]
            let truncated = number as i64;
            truncated
        }
        Value::String(text) => {
            let text = text.trim();
            if text.len() != 3 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            text.parse().ok()?
        }
        _ => return None,
    };
    (100..=599).contains(&status).then_some(status)
}

/// `_stream_error_status`: the integer status from an SSE error chunk.
#[must_use]
pub fn stream_error_status(chunk: Option<&str>) -> Option<i64> {
    let payload = data_payload(chunk?)?;
    normalize_http_status(payload.get("status")?)
}

/// `_stream_error_fallback_override`: an adapter's explicit bool decision.
#[must_use]
pub fn stream_error_override(chunk: Option<&str>) -> Option<bool> {
    data_payload(chunk?)?
        .get("fallback_eligible")
        .and_then(Value::as_bool)
}

/// Whether a failed candidate's status permits trying the next one.
#[must_use]
pub fn eligible(
    status: Option<i64>,
    override_eligible: Option<bool>,
    allowed: Option<&[i64]>,
) -> bool {
    match allowed {
        None => true,
        Some(set) => override_eligible.unwrap_or_else(|| status.is_some_and(|s| set.contains(&s))),
    }
}

/// Compute all three decisions from one error chunk.
#[must_use]
pub fn decide(chunk: Option<&str>, allowed: Option<&[i64]>) -> Decision {
    let status = stream_error_status(chunk);
    let override_eligible = stream_error_override(chunk);
    Decision {
        summary: summarize_stream_error(chunk),
        eligible: eligible(status, override_eligible, allowed),
        status,
        override_eligible,
    }
}

/// Compute decisions for every chunk in a candidate walk.
#[must_use]
pub fn decisions(chunks: &[Option<String>], allowed: Option<&[i64]>) -> Vec<Decision> {
    chunks
        .iter()
        .map(|chunk| decide(chunk.as_deref(), allowed))
        .collect()
}

/// The exact SSE notice frame for a non-primary candidate answering first.
#[must_use]
pub fn fallback_notice(
    selected_model: &str,
    answered_by: &str,
    candidate_index: i64,
    reason: &str,
    failures: &[Failure],
) -> String {
    let rendered: Vec<JsonValue> = failures
        .iter()
        .map(|failure| {
            let mut object = JsonObject::with_capacity(3);
            object.insert("candidate_index", failure.candidate_index);
            object.insert("model", failure.model.as_str());
            object.insert(
                "status",
                failure.status.map_or(JsonValue::Null, JsonValue::Int),
            );
            JsonValue::Object(object)
        })
        .collect();

    let mut payload = JsonObject::with_capacity(12);
    payload.insert("type", "fallback");
    payload.insert("selected_model", selected_model);
    payload.insert("answered_by", answered_by);
    payload.insert("selected_endpoint_id", JsonValue::Null);
    payload.insert("selected_endpoint_label", JsonValue::Null);
    payload.insert("selected_endpoint_cost_tracked", JsonValue::Null);
    payload.insert("answered_by_endpoint_id", JsonValue::Null);
    payload.insert("answered_by_endpoint_label", JsonValue::Null);
    payload.insert("answered_by_endpoint_cost_tracked", JsonValue::Null);
    payload.insert("candidate_index", candidate_index);
    payload.insert("reason", reason);
    payload.insert("failures", rendered);
    frame(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_provider_override_is_authoritative() {
        let chunk = "event: error\ndata: {\"status\": 429, \"text\": \"limited\", \"fallback_eligible\": false}\n\n";
        let decision = decide(Some(chunk), Some(&DEFAULT_ELIGIBLE_STATUSES));
        assert_eq!(decision.status, Some(429));
        assert_eq!(decision.override_eligible, Some(false));
        assert!(!decision.eligible);
        assert_eq!(decision.summary, "HTTP 429: limited");
    }

    #[test]
    fn unknown_statuses_do_not_fall_back() {
        let chunk = "event: error\ndata: {\"status\": 404, \"text\": \"missing\"}\n\n";
        assert!(!decide(Some(chunk), Some(&DEFAULT_ELIGIBLE_STATUSES)).eligible);
        assert!(decide(Some(chunk), None).eligible);
    }

    #[test]
    fn notice_key_order_and_nulls_are_byte_exact() {
        let frame = fallback_notice("primary", "backup", 1, "HTTP 429: limited", &[]);
        assert_eq!(
            frame,
            "data: {\"type\": \"fallback\", \"selected_model\": \"primary\", \"answered_by\": \"backup\", \"selected_endpoint_id\": null, \"selected_endpoint_label\": null, \"selected_endpoint_cost_tracked\": null, \"answered_by_endpoint_id\": null, \"answered_by_endpoint_label\": null, \"answered_by_endpoint_cost_tracked\": null, \"candidate_index\": 1, \"reason\": \"HTTP 429: limited\", \"failures\": []}\n\n"
        );
    }
}
