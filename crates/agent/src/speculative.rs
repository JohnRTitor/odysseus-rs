//! Pure decisions for speculative compaction and tier-1 turn evaluation.
//!
//! Ported from `src/context_compactor.py` (`maybe_compact`,
//! `apply_compaction_state`, `_update_session_history`) and
//! `src/teacher_escalation.py` (`evaluate_turn_regex`, the Tier 2 opt-in gate).
//!
//! **Nothing here calls a model, reads a clock, or touches a session store.**
//! The caller injects the summary text, the token oracle's usage numbers and
//! the route descriptors. What this module decides is:
//!
//! * which candidate routes get a compaction at all (the 85% threshold and the
//!   four-conversation-turn floor), and what each candidate's *own* trimmed
//!   message buffer looks like;
//! * which deferred history rewrite may be claimed, and only for the winning
//!   route — a loser's plan is never promoted by accident;
//! * whether a finished turn failed the free regex check (Tier 1). Tier 2 is an
//!   LLM call and stays entirely with the caller's transport; the only pure
//!   part of it is the opt-in gate [`tier2_enabled`].
//!
//! Two invariants are load-bearing and pinned by the tests:
//!
//! * Every candidate owns its message buffer. A discarded candidate cannot
//!   change the winner's buffer or the shared source history.
//! * Compaction summaries are data supplied by the caller. A summary derived
//!   from untrusted tool output ([`SummaryTrust::Untrusted`]) can never be
//!   written into a `system` message: [`rewritten_history`] refuses it.

use serde_json::{Value, json};

/// `COMPACT_THRESHOLD` from `context_compactor.py` (0.85), as an integer percent.
///
/// Integer comparison avoids a float boundary discrepancy around the 85% line.
pub const COMPACT_THRESHOLD_PERCENT: i64 = 85;
/// `maybe_compact` will not summarise fewer than four non-system turns.
pub const MIN_CONVERSATION_MESSAGES: usize = 4;
/// `SUMMARY_MAX_TOKENS` from `context_compactor.py`.
pub const SUMMARY_MAX_TOKENS: i64 = 1024;
/// Prefix of the summary message placed on a compacted candidate's request wire.
pub const REQUEST_SUMMARY_PREFIX: &str =
    "[Conversation summary — earlier messages were compacted]\n";
/// Prefix of the summary message written into persisted session history.
///
/// Python uses a shorter prefix for history than for the request payload; the
/// two are deliberately not interchangeable.
pub const HISTORY_SUMMARY_PREFIX: &str = "[Conversation summary]\n";
/// The `teacher_tier2_enabled` setting name that gates the optional LLM eval.
pub const TIER2_SETTING: &str = "teacher_tier2_enabled";

/// Whether one candidate's history crosses the compaction threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionTrigger {
    /// Keep the source history verbatim.
    Keep,
    /// Summarise the older half and keep the recent half.
    Compact,
}

/// Token usage of a candidate's source history, supplied by the caller's oracle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextUsage {
    /// Estimated tokens in the source history.
    pub used_tokens: i64,
    /// Proven context window for this candidate's model; non-positive is unknown.
    pub context_length: i64,
}

/// Decide whether a candidate should be compacted.
///
/// Mirrors the two early returns of `maybe_compact`: an unknown/zero window and
/// fewer than [`MIN_CONVERSATION_MESSAGES`] non-system turns keep the history.
/// Otherwise the threshold is `used / window >= 85%`, computed in `i128` so a
/// large window cannot overflow the multiplication.
#[must_use]
pub fn should_compact(usage: ContextUsage, conversation_messages: usize) -> CompactionTrigger {
    if usage.context_length <= 0 || conversation_messages < MIN_CONVERSATION_MESSAGES {
        return CompactionTrigger::Keep;
    }
    let used = i128::from(usage.used_tokens);
    let window = i128::from(usage.context_length);
    if used * 100 >= i128::from(COMPACT_THRESHOLD_PERCENT) * window {
        CompactionTrigger::Compact
    } else {
        CompactionTrigger::Keep
    }
}

/// Provenance of a compaction summary.
///
/// This is a boundary decision, not a runtime check: the caller marks text as
/// trusted only when it came from its own summarizer. Tool output, web pages
/// and retrieved documents are always [`Self::Untrusted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SummaryTrust {
    /// Caller-owned text; safe to wrap in a `system` message.
    Trusted,
    /// Derived from untrusted data; must never enter a `system` message.
    Untrusted,
}

/// Whether a deferred plan has already been claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanState {
    /// Not applied yet; it may be claimed exactly once.
    Pending,
    /// Applied; every further claim fails closed.
    Applied,
}

/// The deferred history rewrite prepared for one candidate.
///
/// This is Python's `compaction_state` dict with a one-shot status instead of a
/// mutable `"applied"` boolean. A failed candidate simply never claims its plan,
/// so its rewrite cannot leak into the session history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionPlan {
    /// Index in the system-stripped conversation where the summary is inserted.
    pub split_point: usize,
    /// The summarizer's text (already normalised by the caller's helper).
    pub summary: String,
    /// Number of leading system messages preserved across the rewrite.
    pub system_msg_count: usize,
    /// Where the summary came from.
    pub trust: SummaryTrust,
    state: PlanState,
}

impl CompactionPlan {
    /// Create a pending plan.
    #[must_use]
    pub fn new(
        split_point: usize,
        summary: impl Into<String>,
        system_msg_count: usize,
        trust: SummaryTrust,
    ) -> Self {
        Self {
            split_point,
            summary: summary.into(),
            system_msg_count,
            trust,
            state: PlanState::Pending,
        }
    }

    /// The plan's one-shot status.
    #[must_use]
    pub const fn state(&self) -> PlanState {
        self.state
    }

    /// Claim the rewrite, or `None` if it was already applied.
    ///
    /// Flipping to [`PlanState::Applied`] happens only on a successful claim,
    /// mirroring `apply_compaction_state`'s early return when `applied` is set.
    pub fn claim(&mut self) -> Option<AppliedCompaction> {
        if self.state == PlanState::Applied {
            return None;
        }
        self.state = PlanState::Applied;
        Some(AppliedCompaction {
            split_point: self.split_point,
            summary: self.summary.clone(),
            system_msg_count: self.system_msg_count,
            trust: self.trust,
        })
    }
}

/// The claimed rewrite, handed to the caller's session store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedCompaction {
    /// Index in the system-stripped conversation where the summary is inserted.
    pub split_point: usize,
    /// The summarizer's text.
    pub summary: String,
    /// Number of leading system messages preserved across the rewrite.
    pub system_msg_count: usize,
    /// Where the summary came from.
    pub trust: SummaryTrust,
}

/// Build the rewritten session history for a claimed rewrite.
///
/// Mirrors `_update_session_history`: the first `system_msg_count` messages are
/// preserved, `system_msg_count + split_point` marks the start of the retained
/// recent history, and one summary message replaces everything between them.
///
/// Returns `None` (no rewrite at all) when the summary is untrusted or the
/// offsets do not name a real slice of the source. Failing closed here is what
/// keeps a tool-result payload out of a `system` role.
#[must_use]
pub fn rewritten_history(source: &[Value], applied: &AppliedCompaction) -> Option<Vec<Value>> {
    if applied.trust == SummaryTrust::Untrusted {
        return None;
    }
    let effective_split = applied.system_msg_count.checked_add(applied.split_point)?;
    if effective_split >= source.len() {
        return None;
    }
    let normalized = crate::compaction::normalize_compaction_summary(&json!(applied.summary));
    let mut out = source[..applied.system_msg_count].to_vec();
    out.push(json!({
        "role": "system",
        "content": format!("{HISTORY_SUMMARY_PREFIX}{normalized}"),
        "metadata": {"compacted": true, "summarized_count": applied.split_point},
    }));
    out.extend_from_slice(&source[effective_split..]);
    Some(out)
}

/// Inputs for one speculative candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateInput {
    /// Route/model label, carried through for diagnostics only.
    pub label: String,
    /// Token usage from the caller's oracle.
    pub usage: ContextUsage,
    /// Summary text from the caller's summarizer; `None` means it failed and the
    /// full source history must be kept (Python degrades the same way).
    pub summary: Option<String>,
    /// Provenance of the summary text.
    pub summary_trust: SummaryTrust,
    /// Optional per-route soft-trim budget; a non-positive value skips trimming.
    pub budget: Option<i64>,
    /// Response tokens reserved by a soft trim.
    pub reserve_tokens: i64,
}

impl CandidateInput {
    /// Start a candidate with no summary and no soft-trim budget.
    #[must_use]
    pub fn new(label: impl Into<String>, usage: ContextUsage) -> Self {
        Self {
            label: label.into(),
            usage,
            summary: None,
            summary_trust: SummaryTrust::Untrusted,
            budget: None,
            reserve_tokens: 512,
        }
    }

    /// Attach a caller-produced summary and mark its provenance.
    #[must_use]
    pub fn with_summary(mut self, summary: impl Into<String>, trust: SummaryTrust) -> Self {
        self.summary = Some(summary.into());
        self.summary_trust = trust;
        self
    }

    /// Attach the per-route soft-trim budget.
    #[must_use]
    pub fn with_budget(mut self, budget: i64, reserve_tokens: i64) -> Self {
        self.budget = Some(budget);
        self.reserve_tokens = reserve_tokens;
        self
    }
}

/// One candidate's speculative request state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculativeCandidate {
    /// Route/model label from [`CandidateInput::label`].
    pub label: String,
    /// This candidate's **own** trimmed/compacted message buffer.
    pub messages: Vec<Value>,
    /// Whether the source was summarised for this candidate.
    pub was_compacted: bool,
    /// The deferred rewrite; claimed only if this candidate wins.
    pub compaction: Option<CompactionPlan>,
}

/// Independent candidate states derived from one shared source history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeculationSet {
    source: Vec<Value>,
    candidates: Vec<Option<SpeculativeCandidate>>,
}

impl SpeculationSet {
    /// Prepare one independent state per candidate.
    ///
    /// Each candidate starts from its own copy of `source`; no vector, message
    /// or plan is shared between candidates. This is the Python
    /// `compacted_source = list(source_messages)` inside
    /// `_build_route_request_state`, once per route.
    #[must_use]
    pub fn new(source: &[Value], inputs: &[CandidateInput]) -> Self {
        let candidates = inputs
            .iter()
            .map(|input| Some(build_candidate(source, input)))
            .collect();
        Self {
            source: source.to_vec(),
            candidates,
        }
    }

    /// The untouched source history.
    #[must_use]
    pub fn source(&self) -> &[Value] {
        &self.source
    }

    /// Number of candidate slots, including discarded ones.
    #[must_use]
    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    /// Whether there are no candidate slots.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }

    /// Borrow a live candidate by its stable index.
    #[must_use]
    pub fn candidate(&self, index: usize) -> Option<&SpeculativeCandidate> {
        self.candidates.get(index)?.as_ref()
    }

    /// Mutably borrow a live candidate by its stable index.
    pub fn candidate_mut(&mut self, index: usize) -> Option<&mut SpeculativeCandidate> {
        self.candidates.get_mut(index)?.as_mut()
    }

    /// Discard a loser without renumbering or mutating any other candidate.
    ///
    /// Other indices stay valid: Python keys `_candidate_request_states` by the
    /// original candidate index and applies only the answering route's plan.
    pub fn discard(&mut self, index: usize) -> Option<SpeculativeCandidate> {
        self.candidates.get_mut(index)?.take()
    }

    /// Claim the winning candidate's deferred rewrite, and no other's.
    ///
    /// `None` for an unknown, discarded or already-committed winner, and for a
    /// candidate whose summarizer failed (no plan to apply).
    pub fn commit(&mut self, winner: usize) -> Option<AppliedCompaction> {
        let plan = self.candidate_mut(winner)?.compaction.as_mut()?;
        plan.claim()
    }
}

fn build_candidate(source: &[Value], input: &CandidateInput) -> SpeculativeCandidate {
    let (system, convo): (Vec<Value>, Vec<Value>) = source
        .iter()
        .cloned()
        .partition(|message| message.get("role").and_then(Value::as_str) == Some("system"));
    let mut messages = source.to_vec();
    let mut was_compacted = false;
    let mut compaction = None;

    if should_compact(input.usage, convo.len()) == CompactionTrigger::Compact
        && let Some(summary) = input.summary.as_deref()
    {
        let split_point = convo.len() / 2;
        let normalized = crate::compaction::normalize_compaction_summary(&json!(summary));
        let mut compacted = system.clone();
        compacted.push(json!({
            "role": "system",
            "content": format!("{REQUEST_SUMMARY_PREFIX}{normalized}"),
        }));
        compacted.extend_from_slice(&convo[split_point..]);
        messages = compacted;
        was_compacted = true;
        compaction = Some(CompactionPlan::new(
            split_point,
            normalized,
            system.len(),
            input.summary_trust,
        ));
    }

    if let Some(budget) = input.budget.filter(|budget| *budget > 0) {
        messages = crate::compaction::trim_for_context(&messages, budget, input.reserve_tokens);
    }

    SpeculativeCandidate {
        label: input.label.clone(),
        messages,
        was_compacted,
        compaction,
    }
}

/// The pure part of the Tier 2 opt-in gate.
///
/// The LLM call itself and its timeout belong to the caller's transport. A
/// caller that has not explicitly enabled the setting must never reach Tier 2.
#[must_use]
pub fn tier2_enabled(get_setting: impl Fn(&str, bool) -> bool) -> bool {
    get_setting(TIER2_SETTING, false)
}

/// Outcome of the free Tier 1 turn evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStatus {
    /// No failure signal found.
    Ok,
    /// A tool error or an agent give-up signal was found.
    Failure,
}

impl TurnStatus {
    /// Python's `"ok"` / `"failure"` wire string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failure => "failure",
        }
    }
}

/// Python truthiness for a JSON value (the `or` chain in `evaluate_turn_regex`).
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `\w` for the ASCII patterns below: Unicode alphanumerics + underscore.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Python `\s`, including the four C0 information separators.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{001c}' | '\u{001d}' | '\u{001e}' | '\u{001f}')
}

/// Python `\b` at a byte offset that came from a char boundary.
fn word_boundary(text: &str, at: usize) -> bool {
    let before = text[..at].chars().next_back().is_some_and(is_word_char);
    let after = text[at..].chars().next().is_some_and(is_word_char);
    before != after
}

/// First occurrence of an ASCII literal at or after `from`, comparing bytes with
/// `compare`. Iterating by `char` keeps every candidate offset on a char boundary.
fn find_literal(
    text: &str,
    needle: &str,
    from: usize,
    compare: impl Fn(&[u8], &[u8]) -> bool,
) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let mut at = from;
    while let Some(ch) = text[at..].chars().next() {
        let end = at + needle.len();
        if end <= text.len()
            && compare(&text.as_bytes()[at..end], needle.as_bytes())
            && text.is_char_boundary(end)
        {
            return Some((at, end));
        }
        at += ch.len_utf8();
    }
    None
}

/// First ASCII-case-insensitive occurrence of `needle` at or after `from`.
fn find_ci(text: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    find_literal(text, needle, from, |window, needle| {
        window.eq_ignore_ascii_case(needle)
    })
}

/// First case-sensitive occurrence of `needle` at or after `from`.
fn find_exact(text: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    find_literal(text, needle, from, |window, needle| window == needle)
}

/// Test every case-insensitive occurrence of a literal against a predicate.
fn any_ci(text: &str, needle: &str, predicate: impl Fn(&str, usize, usize) -> bool) -> bool {
    let mut from = 0;
    while let Some((start, end)) = find_ci(text, needle, from) {
        if predicate(text, start, end) {
            return true;
        }
        from = advance_one_char(text, start);
    }
    false
}

/// Test every case-sensitive occurrence of a literal against a predicate.
fn any_exact(text: &str, needle: &str, predicate: impl Fn(&str, usize, usize) -> bool) -> bool {
    let mut from = 0;
    while let Some((start, end)) = find_exact(text, needle, from) {
        if predicate(text, start, end) {
            return true;
        }
        from = advance_one_char(text, start);
    }
    false
}

/// Next char boundary after a match, so multibyte text cannot hide later hits.
fn advance_one_char(text: &str, at: usize) -> usize {
    text[at..]
        .chars()
        .next()
        .map_or(at + 1, |ch| at + ch.len_utf8())
}

/// `re.search(r"\bLITERAL\b", text, re.IGNORECASE)` for an ASCII literal.
fn bounded_ci(text: &str, literal: &str) -> bool {
    any_ci(text, literal, |text, start, end| {
        word_boundary(text, start) && word_boundary(text, end)
    })
}

/// The case-sensitive `\b[Cc]ould you ...\b` pattern.
fn bounded_could_you(text: &str) -> bool {
    [
        "Could you tell me",
        "could you tell me",
        "Could you specify",
        "could you specify",
        "Could you clarify",
        "could you clarify",
    ]
    .iter()
    .any(|literal| {
        any_exact(text, literal, |text, start, end| {
            word_boundary(text, start) && word_boundary(text, end)
        })
    })
}

/// `re.search(r"^LITERAL\b", text, re.IGNORECASE)` for an ASCII literal.
fn anchored_ci(text: &str, literal: &str) -> bool {
    text.len() >= literal.len()
        && text.as_bytes()[..literal.len()].eq_ignore_ascii_case(literal.as_bytes())
        && word_boundary(text, literal.len())
}

/// `\berror:\s` — a word boundary before `error:` and whitespace after it.
fn error_colon_space(text: &str) -> bool {
    any_ci(text, "error:", |text, start, end| {
        word_boundary(text, start) && text[end..].chars().next().is_some_and(is_py_space)
    })
}

struct ToolPattern {
    /// The Python regex spelling, used verbatim in the failure reason.
    pattern: &'static str,
    /// Dependency-free equivalent of `pat.search`.
    matches: fn(&str) -> bool,
}

const TOOL_ERROR_PATTERNS: &[ToolPattern] = &[
    ToolPattern {
        pattern: r"^Unknown action\b",
        matches: |text| anchored_ci(text, "Unknown action"),
    },
    ToolPattern {
        pattern: r"^Failed to\b",
        matches: |text| anchored_ci(text, "Failed to"),
    },
    ToolPattern {
        pattern: r"\bnot found\b",
        matches: |text| bounded_ci(text, "not found"),
    },
    ToolPattern {
        pattern: r"^Invalid\b",
        matches: |text| anchored_ci(text, "Invalid"),
    },
    ToolPattern {
        pattern: r"\berror:\s",
        matches: error_colon_space,
    },
];

struct ReplyPattern {
    /// The Python regex spelling, used verbatim in the failure reason.
    pattern: &'static str,
    /// Dependency-free equivalent of `pat.search`.
    matches: fn(&str) -> bool,
}

const REPLY_GIVE_UP_PATTERNS: &[ReplyPattern] = &[
    ReplyPattern {
        pattern: r"\bI don't have (?:a )?tool\b",
        matches: |text| {
            bounded_ci(text, "I don't have tool") || bounded_ci(text, "I don't have a tool")
        },
    },
    ReplyPattern {
        pattern: r"\bI can(?:'t|not) (?:do|find|figure)\b",
        matches: |text| {
            ["do", "find", "figure"].iter().any(|verb| {
                bounded_ci(text, &format!("I can't {verb}"))
                    || bounded_ci(text, &format!("I cannot {verb}"))
            })
        },
    },
    ReplyPattern {
        pattern: r"\bI'?m not sure (?:which|how|what)\b",
        matches: |text| {
            ["which", "how", "what"].iter().any(|tail| {
                bounded_ci(text, &format!("I'm not sure {tail}"))
                    || bounded_ci(text, &format!("Im not sure {tail}"))
            })
        },
    },
    ReplyPattern {
        pattern: r"\b[Cc]ould you (?:tell me|specify|clarify)\b",
        matches: bounded_could_you,
    },
    ReplyPattern {
        pattern: r"\bunable to (?:open|find|switch|complete)\b",
        matches: |text| {
            ["open", "find", "switch", "complete"]
                .iter()
                .any(|verb| bounded_ci(text, &format!("unable to {verb}")))
        },
    },
    ReplyPattern {
        pattern: r"\bdoesn'?t (?:exist|appear to be|seem to)\b",
        matches: |text| {
            ["exist", "appear to be", "seem to"].iter().any(|tail| {
                bounded_ci(text, &format!("doesn't {tail}"))
                    || bounded_ci(text, &format!("doesnt {tail}"))
            })
        },
    },
];

/// A small Python-`repr` stand-in for the diagnostic strings in the reasons.
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => {
            // Python picks double quotes when the text has apostrophes but no
            // double quotes, so patterns like `I don't ...` keep their quote.
            let quote = if text.contains('\'') && !text.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::with_capacity(text.len() + 2);
            out.push(quote);
            for c in text.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if c.is_control() => {
                        const HEX: &[u8; 16] = b"0123456789abcdef";
                        let code = u32::from(c);
                        let high = usize::try_from(code >> 4).unwrap_or_default();
                        let low = usize::try_from(code & 0xF).unwrap_or_default();
                        out.push_str("\\x");
                        out.push(char::from(HEX[high]));
                        out.push(char::from(HEX[low]));
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Null => String::from("None"),
        Value::Bool(true) => String::from("True"),
        Value::Bool(false) => String::from("False"),
        _ => value.to_string(),
    }
}

fn py_trim(text: &str) -> &str {
    text.trim_matches(is_py_space)
}

/// The free, deterministic Tier 1 check on a finished turn.
///
/// Mirrors `evaluate_turn_regex`: an explicit `error` field or one of the tool
/// error patterns is a failure, then the agent's final reply is checked for a
/// verbal give-up. A non-string reply is tolerated as `Ok` (the Python suite
/// pins this for malformed turns), as are non-object tool rows and non-string
/// tool bodies.
///
/// A match always fails closed: it yields [`TurnStatus::Failure`] so the caller
/// escalates, never `Ok`. Untrusted tool text is only ever *read* here; no text
/// from a tool result can become a `system` message through this path.
#[must_use]
pub fn evaluate_turn_regex(
    tool_results: &[Value],
    agent_reply: &Value,
) -> (TurnStatus, Option<String>) {
    for result in tool_results {
        let Some(object) = result.as_object() else {
            continue;
        };
        if let Some(error) = object.get("error").filter(|error| is_truthy(error)) {
            return (
                TurnStatus::Failure,
                Some(format!("tool returned error: {}", py_repr(error))),
            );
        }
        let Some(text) = ["results", "output", "response"]
            .iter()
            .find_map(|key| object.get(*key).filter(|value| is_truthy(value)))
            .and_then(Value::as_str)
        else {
            continue;
        };
        for pattern in TOOL_ERROR_PATTERNS {
            if (pattern.matches)(text) {
                let snippet: String = text.chars().take(120).collect();
                return (
                    TurnStatus::Failure,
                    Some(format!(
                        "tool result matched error pattern {}: {}",
                        py_repr(&json!(pattern.pattern)),
                        py_repr(&json!(py_trim(&snippet))),
                    )),
                );
            }
        }
    }

    if let Some(reply) = agent_reply.as_str().filter(|reply| !reply.is_empty()) {
        for pattern in REPLY_GIVE_UP_PATTERNS {
            if (pattern.matches)(reply) {
                return (
                    TurnStatus::Failure,
                    Some(format!(
                        "agent reply matched give-up pattern {}",
                        py_repr(&json!(pattern.pattern)),
                    )),
                );
            }
        }
    }

    (TurnStatus::Ok, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threshold_matches_python_early_returns() {
        assert_eq!(
            should_compact(
                ContextUsage {
                    used_tokens: 84,
                    context_length: 100
                },
                4
            ),
            CompactionTrigger::Keep
        );
        assert_eq!(
            should_compact(
                ContextUsage {
                    used_tokens: 85,
                    context_length: 100
                },
                4
            ),
            CompactionTrigger::Compact
        );
        assert_eq!(
            should_compact(
                ContextUsage {
                    used_tokens: 100,
                    context_length: 100
                },
                3
            ),
            CompactionTrigger::Keep
        );
        assert_eq!(
            should_compact(
                ContextUsage {
                    used_tokens: 100,
                    context_length: 0
                },
                10
            ),
            CompactionTrigger::Keep
        );
        // i128 arithmetic: a huge window must not wrap the 85% multiplication.
        assert_eq!(
            should_compact(
                ContextUsage {
                    used_tokens: i64::MAX,
                    context_length: i64::MAX
                },
                4
            ),
            CompactionTrigger::Compact
        );
    }

    #[test]
    fn word_boundaries_match_regex_semantics() {
        assert!(bounded_ci("not found", "not found"));
        assert!(bounded_ci("a NOT FOUND thing", "not found"));
        assert!(!bounded_ci("not founded", "not found"));
        assert!(!bounded_ci("xnot found", "not found"));
        assert!(anchored_ci("Unknown action 'switch'", "Unknown action"));
        assert!(!anchored_ci("  Unknown action", "Unknown action"));
        assert!(!anchored_ci("Unknown actions", "Unknown action"));
        assert!(error_colon_space("prefix error: boom"));
        assert!(error_colon_space("ERROR:\tboom"));
        assert!(!error_colon_space("error:boom"));
        assert!(!error_colon_space("myerror: boom"));
    }

    #[test]
    fn every_documented_tool_pattern_fires() {
        let cases = [
            "Unknown action 'switch'",
            "Failed to open the file",
            "the document was not found",
            "Invalid argument supplied",
            "fatal error: disk full",
        ];
        for case in cases {
            let (status, reason) = evaluate_turn_regex(&[json!({"output": case})], &json!("done"));
            assert_eq!(status, TurnStatus::Failure, "{case}");
            assert!(
                reason.is_some_and(|r| r.contains("tool result matched")),
                "{case}"
            );
        }
    }

    #[test]
    fn every_documented_reply_pattern_fires() {
        let cases = [
            "I don't have a tool for that",
            "I don't have tool access",
            "I can't find the document",
            "I cannot figure it out",
            "I'm not sure which one you mean",
            "Im not sure what to do",
            "Could you tell me which file?",
            "could you clarify the request?",
            "unable to switch sessions",
            "doesn't appear to be available",
            "doesnt exist",
        ];
        for case in cases {
            let (status, reason) = evaluate_turn_regex(&[], &json!(case));
            assert_eq!(status, TurnStatus::Failure, "{case}");
            assert!(
                reason.is_some_and(|r| r.contains("agent reply matched")),
                "{case}"
            );
        }
    }

    #[test]
    fn case_sensitive_could_you_does_not_over_match() {
        assert_eq!(
            evaluate_turn_regex(&[], &json!("COULD YOU tell me")).0,
            TurnStatus::Ok
        );
        assert_eq!(
            evaluate_turn_regex(&[], &json!("Could you TELL ME")).0,
            TurnStatus::Ok
        );
    }

    #[test]
    fn malformed_or_empty_inputs_are_tolerated() {
        assert_eq!(
            evaluate_turn_regex(&[], &json!(123)),
            (TurnStatus::Ok, None)
        );
        assert_eq!(
            evaluate_turn_regex(&[], &json!({"text": "I cannot do that"})),
            (TurnStatus::Ok, None)
        );
        assert_eq!(evaluate_turn_regex(&[], &json!("")), (TurnStatus::Ok, None));
        assert_eq!(
            evaluate_turn_regex(
                &[
                    json!("not an object"),
                    json!({"output": 42}),
                    json!({"output": []})
                ],
                &json!("all done"),
            ),
            (TurnStatus::Ok, None)
        );
    }

    #[test]
    fn explicit_error_field_is_checked_before_text_patterns() {
        let (status, reason) = evaluate_turn_regex(
            &[json!({"output": "error: lower priority", "error": "boom"})],
            &json!("done"),
        );
        assert_eq!(status, TurnStatus::Failure);
        assert_eq!(reason.as_deref(), Some("tool returned error: 'boom'"));
    }

    #[test]
    fn pattern_reasons_keep_the_python_spelling() {
        let (_, reason) = evaluate_turn_regex(&[json!({"output": "not found"})], &json!("done"));
        assert_eq!(
            reason.as_deref(),
            Some(r"tool result matched error pattern '\\bnot found\\b': 'not found'")
        );
        let (_, reason) = evaluate_turn_regex(&[], &json!("I can't do it"));
        assert_eq!(
            reason.as_deref(),
            Some(
                r#"agent reply matched give-up pattern "\\bI can(?:'t|not) (?:do|find|figure)\\b""#
            )
        );
    }

    #[test]
    fn tier2_gate_defaults_to_off() {
        assert!(!tier2_enabled(|_, default| default));
        assert!(!tier2_enabled(|key, _| key != TIER2_SETTING));
        assert!(tier2_enabled(|key, _| {
            assert_eq!(key, TIER2_SETTING);
            true
        }));
    }
}
