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

/// Python truthiness for the JSON values a provider may put in `status`.
fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Bool(true) => true,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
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
    let status = payload.get("status").filter(|value| json_truthy(value));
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

/// One candidate in the ordered fallback chain.
#[derive(Debug, Clone)]
pub struct FallbackCandidate {
    /// The model name reported in the notice when this candidate answers.
    pub model: String,
    /// The provider chunks this candidate would emit, in order.
    pub chunks: Vec<String>,
}

fn not_configured_error() -> String {
    let mut payload = JsonObject::with_capacity(3);
    payload.insert("error", "Selected model endpoint is not configured");
    payload.insert("status", 400);
    payload.insert("fallback_eligible", false);
    format!(
        "event: error\ndata: {}\n\n",
        odysseus_domain::events::to_python_json(&JsonValue::Object(payload))
    )
}

fn plain_error(message: &str, status: i64) -> String {
    let mut payload = JsonObject::with_capacity(2);
    payload.insert("error", message);
    payload.insert("status", status);
    format!(
        "event: error\ndata: {}\n\n",
        odysseus_domain::events::to_python_json(&JsonValue::Object(payload))
    )
}

fn is_substantive(event: Option<&Value>) -> bool {
    let Some(event) = event else {
        return false;
    };
    let delta = event.get("delta").and_then(Value::as_str);
    let text = delta.is_some_and(|text| !text.trim().is_empty());
    let calls = event
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|kind| kind == "tool_calls")
        && event
            .get("calls")
            .and_then(Value::as_array)
            .is_some_and(|calls| !calls.is_empty());
    text || calls
}

struct Chain<'a> {
    candidates: &'a [FallbackCandidate],
    statuses: Option<&'a [i64]>,
    on_empty: bool,
    out: Vec<String>,
    failures: Vec<(Failure, String)>,
    last_error: Option<String>,
}

impl Chain<'_> {
    fn notice(&self, index: usize, model: &str) -> String {
        let reason = self.failures.first().map_or_else(
            || summarize_stream_error(self.last_error.as_deref()),
            |(_, reason)| reason.clone(),
        );
        let failures: Vec<Failure> = self
            .failures
            .iter()
            .map(|(failure, _)| failure.clone())
            .collect();
        fallback_notice(
            &self.candidates[0].model,
            model,
            i64::try_from(index).unwrap_or(i64::MAX),
            &reason,
            &failures,
        )
    }

    fn record_failure(
        &mut self,
        index: usize,
        model: &str,
        status: Option<i64>,
        reason: String,
        chunk: String,
    ) {
        self.last_error = Some(chunk);
        self.failures.push((
            Failure {
                candidate_index: i64::try_from(index).unwrap_or(i64::MAX),
                model: model.to_owned(),
                status,
            },
            reason,
        ));
    }

    fn run_candidate(&mut self, index: usize) -> bool {
        let candidate = &self.candidates[index];
        let is_last = index == self.candidates.len() - 1;
        let mut emitted = false;
        let mut pending: Vec<String> = Vec::new();

        for chunk in &candidate.chunks {
            if chunk.starts_with("event: error") {
                let status = stream_error_status(Some(chunk));
                let decision = decide(Some(chunk), self.statuses);
                if !emitted && !is_last && decision.eligible {
                    self.record_failure(
                        index,
                        &candidate.model,
                        status,
                        decision.summary,
                        chunk.clone(),
                    );
                    return false;
                }
                self.out.push(chunk.clone());
                return true;
            }

            let is_done = chunk == "data: [DONE]\n\n" || chunk.starts_with("data: [DONE]");
            let event = chunk
                .strip_prefix("data: ")
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
            let substantive = is_substantive(event.as_ref());

            if substantive && !emitted {
                if index > 0 {
                    self.out.push(self.notice(index, &candidate.model));
                }
                self.out.append(&mut pending);
                emitted = true;
            }
            if substantive || emitted {
                self.out.push(chunk.clone());
            } else if !is_done {
                pending.push(chunk.clone());
            }
        }
        if emitted {
            return true;
        }
        if is_last || !self.on_empty {
            // The last candidate's terminal result is the chain-level message,
            // even when earlier candidates failed; a non-last candidate with
            // empty-fallback disabled reports its own name instead.
            let message = if is_last {
                String::from("All model candidates returned no substantive output")
            } else {
                format!("Model {} returned no substantive output", candidate.model)
            };
            self.out.push(plain_error(&message, 502));
            return true;
        }
        let chunk = plain_error(
            &format!("Model {} returned no substantive output", candidate.model),
            502,
        );
        self.record_failure(
            index,
            &candidate.model,
            Some(502),
            summarize_stream_error(Some(&chunk)),
            chunk,
        );
        false
    }
}

/// Walk the candidate list, applying the metadata-commit rule.
///
/// Metadata (model announcements, usage) is held until a candidate produces
/// substantive output. Once output has been emitted the candidate is
/// committed: later errors pass through rather than duplicating tokens by
/// switching to another candidate.
#[must_use]
pub fn run_fallback_chain(
    candidates: &[FallbackCandidate],
    statuses: Option<&[i64]>,
    fallback_on_empty: bool,
) -> Vec<String> {
    if candidates.is_empty() {
        return vec![not_configured_error()];
    }
    let mut chain = Chain {
        candidates,
        statuses,
        on_empty: fallback_on_empty,
        out: Vec::new(),
        failures: Vec::new(),
        last_error: None,
    };
    for index in 0..candidates.len() {
        if chain.run_candidate(index) {
            return chain.out;
        }
    }
    chain.out.push(plain_error(
        "All model candidates returned no substantive output",
        502,
    ));
    chain.out
}

#[cfg(test)]
mod chain_tests {
    use super::*;

    fn candidate(model: &str, chunks: &[&str]) -> FallbackCandidate {
        FallbackCandidate {
            model: model.to_owned(),
            chunks: chunks.iter().map(|chunk| (*chunk).to_owned()).collect(),
        }
    }

    #[test]
    fn an_eligible_pre_content_failure_switches_and_notices() {
        let error = "event: error\ndata: {\"status\": 429, \"text\": \"rate limited\"}\n\n";
        let answer = "data: {\"delta\": \"backup\"}\n\n";
        let out = run_fallback_chain(
            &[
                candidate("primary", &[error]),
                candidate("backup", &[answer, "data: [DONE]\n\n"]),
            ],
            Some(&DEFAULT_ELIGIBLE_STATUSES),
            true,
        );
        assert_eq!(out.len(), 3);
        assert!(out[0].contains("\"type\": \"fallback\""));
        assert!(out[0].contains("\"answered_by\": \"backup\""));
        assert_eq!(out[1], answer);
    }

    #[test]
    fn output_commits_the_candidate_even_if_it_later_errors() {
        let later = "event: error\ndata: {\"status\": 500, \"text\": \"late\"}\n\n";
        let out = run_fallback_chain(
            &[
                candidate("primary", &["data: {\"delta\": \"partial\"}\n\n", later]),
                candidate("backup", &["data: {\"delta\": \"never\"}\n\n"]),
            ],
            Some(&DEFAULT_ELIGIBLE_STATUSES),
            true,
        );
        assert!(out.iter().any(|chunk| *chunk == later));
        assert!(
            !out.iter()
                .any(|chunk| chunk.contains("\"type\": \"fallback\""))
        );
    }
}
