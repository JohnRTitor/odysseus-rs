//! Deterministic, text/message-shaping helpers ported from
//! `src/context_compactor.py`.
//!
//! Only the pure helpers are ported here. The LLM-calling entry points
//! (`maybe_compact`, the deferred `apply_compaction_state*` plans and
//! `_update_session_history`) stay in the agent-loop task: they need an
//! injected summarizer, endpoint resolver and session store, none of which
//! belong in a text-shaping module.
//!
//! Two details matter for byte-for-byte parity with the Python source:
//!
//! * Python indexes strings by **code point**, not by byte. All slicing and
//!   length measurements therefore go through [`chars_take`] /
//!   `str::chars().count()` so emoji and CJK text truncate at the same place.
//! * `int(x * f)` in Python truncates an IEEE-754 double toward zero, which is
//!   exactly what Rust's `as i64` cast does for the same multiplication. The
//!   `0.3` / `0.7` literals are shared, so both sides round identically.

use serde_json::{Value, json};

/// Python `str.strip()` / `lstrip()` / `rstrip()` treat the C0 information
/// separators as whitespace in addition to Rust's Unicode `White_Space`.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{001c}' | '\u{001d}' | '\u{001e}' | '\u{001f}')
}

fn py_trim(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

fn py_lstrip(s: &str) -> &str {
    s.trim_start_matches(is_py_space)
}

fn py_rstrip(s: &str) -> &str {
    s.trim_end_matches(is_py_space)
}

/// Python truthiness for a JSON value: null/false/zero/empty are falsy.
fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Rough `str(value)` for the non-string values that can reach the token
/// estimator. Containers are not exercised by the recorded helpers; their
/// JSON spelling is a safe stand-in.
fn py_str(v: &Value) -> String {
    match v {
        Value::Null => String::from("None"),
        Value::Bool(true) => String::from("True"),
        Value::Bool(false) => String::from("False"),
        Value::String(s) => s.clone(),
        Value::Number(_) | Value::Array(_) | Value::Object(_) => v.to_string(),
    }
}

/// `int(len * 0.3)` with Python's truncate-toward-zero rule.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "reproduces Python's int(count * 0.3) on IEEE-754 doubles; the count is bounded by input length"
)]
fn count_times(count: usize, factor: f64) -> i64 {
    (count as f64 * factor) as i64
}

/// `int((value) / 0.3)`, used for the text-budget char ceiling.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "reproduces Python's int((budget - 16) / 0.3) on IEEE-754 doubles"
)]
fn budget_div_03(value: i64) -> i64 {
    (value as f64 / 0.3) as i64
}

/// First `n` Unicode scalar values of `s` (Python `s[:n]`).
fn chars_take(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Last `n` Unicode scalar values of `s` (Python `s[-n:]`).
fn chars_take_last(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if n >= len {
        return s.to_string();
    }
    s.chars().skip(len - n).collect()
}

fn starts_with_ci(text: &str, needle: &str) -> bool {
    text.len() >= needle.len()
        && text.as_bytes()[..needle.len()].eq_ignore_ascii_case(needle.as_bytes())
}

/// Byte offset just past the leading run of Python-whitespace characters.
fn consume_ws(text: &str, start: usize) -> usize {
    let mut end = start;
    for c in text[start..].chars() {
        if is_py_space(c) {
            end += c.len_utf8();
        } else {
            break;
        }
    }
    end
}

/// Consume `^(?:#{1,3}\s*)?Conversation Summary\s*` (case-insensitive).
fn match_hash_title(text: &str) -> Option<usize> {
    const TITLE: &str = "Conversation Summary";
    // Greedy `#{1,3}` tries three hashes first, backtracking to one, then the
    // optional group is skipped entirely.
    for hashes in (1..=3).rev() {
        let mut at = 0;
        if !text[at..].starts_with(&"#".repeat(hashes)) {
            continue;
        }
        at += hashes;
        at = consume_ws(text, at);
        if starts_with_ci(&text[at..], TITLE) {
            at += TITLE.len();
            return Some(consume_ws(text, at));
        }
    }
    if starts_with_ci(text, TITLE) {
        return Some(consume_ws(text, TITLE.len()));
    }
    None
}

/// Consume `^\*\*Conversation Summary\*\*\s*` (case-insensitive).
fn match_bold_title(text: &str) -> Option<usize> {
    const TITLE: &str = "**Conversation Summary**";
    if starts_with_ci(text, TITLE) {
        Some(consume_ws(text, TITLE.len()))
    } else {
        None
    }
}

/// Remove a redundant leading "Conversation Summary" title before our wrapper
/// is added, mirroring `normalize_compaction_summary` in the Python source.
#[must_use]
pub fn normalize_compaction_summary(summary: &Value) -> String {
    // Python does `(summary or "").strip()`; non-string inputs are treated as
    // empty here so callers can always slice the result.
    let text = match summary {
        Value::String(s) => s.as_str(),
        _ => "",
    };
    let trimmed = py_trim(text);
    let after_hash = match match_hash_title(trimmed) {
        Some(end) => &trimmed[end..],
        None => trimmed,
    };
    let after_bold = match match_bold_title(after_hash) {
        Some(end) => &after_hash[end..],
        None => after_hash,
    };
    py_lstrip(after_bold).to_string()
}

/// Flatten the three content shapes that flow through history (plain string,
/// multimodal block list, or `None`) to plain text, as `_content_as_text` does.
#[must_use]
pub fn content_as_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block.get("text").filter(|text| is_truthy(text)))
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// The rough token estimate the injected oracle uses for a list of messages.
///
/// This mirrors `src.model_context.estimate_tokens` exactly: four tokens per
/// message plus `int(len(text) * 0.3)` for string/list text and four more per
/// tool call plus `int((len(name) + len(args)) * 0.3)`.
fn message_tokens(msg: &Value) -> i64 {
    let mut total = 4_i64;
    let content = msg.get("content").unwrap_or(&Value::Null);
    match content {
        Value::String(s) => total += count_times(s.chars().count(), 0.3),
        Value::Array(items) => {
            for item in items {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                    total += count_times(text.chars().count(), 0.3);
                }
            }
        }
        _ => {}
    }
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let function = call_obj
                .get("function")
                .and_then(Value::as_object)
                .unwrap_or(call_obj);
            let name = match function.get("name") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if is_truthy(v) => py_str(v),
                _ => String::new(),
            };
            let args = match function.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(v) if is_truthy(v) => py_str(v),
                _ => String::new(),
            };
            total += 4;
            total += count_times(name.chars().count() + args.chars().count(), 0.3);
        }
    }
    total
}

/// `estimate_tokens` is additive over messages, so callers can maintain a
/// running total instead of re-scanning the whole history on every removal.
fn estimate_tokens(messages: &[Value]) -> i64 {
    messages.iter().map(message_tokens).sum()
}

/// Drop orphaned `tool` messages and strip dangling assistant `tool_calls`,
/// reproducing both passes of `_sanitize_tool_messages`.
#[must_use]
pub fn sanitize_tool_messages(msgs: &[Value]) -> Vec<Value> {
    // Pass 1: a tool message is valid only directly after an assistant
    // tool_calls turn or another tool message in the same batch.
    let mut cleaned: Vec<Value> = Vec::with_capacity(msgs.len());
    let mut in_batch = false;
    for msg in msgs {
        let role = msg.get("role").and_then(Value::as_str);
        if role == Some("tool") {
            if in_batch {
                cleaned.push(msg.clone());
            }
            continue;
        }
        in_batch = role == Some("assistant") && msg.get("tool_calls").is_some_and(is_truthy);
        cleaned.push(msg.clone());
    }

    // Pass 2: an assistant tool_calls turn needs a following tool response,
    // otherwise strip the calls (keeping any text) or drop it entirely.
    let mut out: Vec<Value> = Vec::with_capacity(cleaned.len());
    for (index, msg) in cleaned.iter().enumerate() {
        let is_calls = msg.get("role").and_then(Value::as_str) == Some("assistant")
            && msg.get("tool_calls").is_some_and(is_truthy);
        if is_calls {
            let next_is_tool = cleaned
                .get(index + 1)
                .and_then(|next| next.get("role"))
                .and_then(Value::as_str)
                == Some("tool");
            if !next_is_tool {
                let mut stripped = Value::Object(msg.as_object().cloned().unwrap_or_default());
                if let Some(obj) = stripped.as_object_mut() {
                    obj.remove("tool_calls");
                }
                let empty = match stripped.get("content") {
                    Some(Value::String(s)) => py_trim(s).is_empty(),
                    Some(v) => !is_truthy(v),
                    None => true,
                };
                if empty {
                    continue;
                }
                out.push(stripped);
                continue;
            }
        }
        out.push(msg.clone());
    }
    out
}

/// `_message_text_token_estimate`: a non-string contributes the 4-token
/// overhead alone; a string contributes its length estimate plus that overhead.
#[must_use]
pub fn message_text_token_estimate(text: &Value) -> i64 {
    match text {
        Value::String(s) => count_times(s.chars().count(), 0.3) + 4,
        _ => 4,
    }
}

const OMITTED: &str = "[Current user message omitted: it exceeded the model context window.]";
const TOO_LARGE_NOTICE: &str = "\n\n[Notice: the pasted message was too large for this model's context window, so Odysseus kept the beginning and end.]";
const SYSTEM_TRUNCATED: &str = "\n[System prompt truncated for context limits]";

/// Trim a too-large current user message instead of dropping it, exactly as
/// `_truncate_text_to_token_budget` does (including the head/tail split).
#[must_use]
pub fn truncate_text_to_token_budget(text: &Value, token_budget: i64) -> String {
    if token_budget <= 32 {
        return OMITTED.to_string();
    }
    let Value::String(s) = text else {
        return String::new();
    };

    let max_chars = std::cmp::max(200, budget_div_03(token_budget - 16));
    let length = s.chars().count();
    if i64::try_from(length).unwrap_or(i64::MAX) <= max_chars {
        return s.clone();
    }

    let notice_len = i64::try_from(TOO_LARGE_NOTICE.chars().count()).unwrap_or_default();
    let keep_chars = std::cmp::max(200, max_chars - notice_len);
    let head_len = std::cmp::max(
        100,
        count_times(usize::try_from(keep_chars).unwrap_or_default(), 0.7),
    );
    let tail_len = std::cmp::max(80, keep_chars - head_len);

    let head_chunk = chars_take(s, usize::try_from(head_len).unwrap_or_default());
    let tail_chunk = chars_take_last(s, usize::try_from(tail_len).unwrap_or_default());
    let head = py_rstrip(&head_chunk);
    let tail = py_lstrip(&tail_chunk);
    format!("{head}{TOO_LARGE_NOTICE}\n\n{tail}")
}

/// Replace oversized assistant `tool_calls.arguments` with a small valid-JSON
/// placeholder, preserving call pairing metadata, as
/// `_truncate_tool_call_args` does.
#[must_use]
pub fn truncate_tool_call_args(msg: &Value, token_budget: i64) -> Value {
    let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) else {
        return msg.clone();
    };
    if calls.is_empty() {
        return msg.clone();
    }

    let role = msg
        .get("role")
        .cloned()
        .unwrap_or_else(|| json!("assistant"));
    let content = msg.get("content").cloned().unwrap_or(Value::Null);
    let synthetic = json!([{"role": role, "content": content}]);
    let content_tokens = estimate_tokens(std::slice::from_ref(&synthetic));
    let per_call = std::cmp::max(
        16,
        (token_budget - content_tokens).max(0) / i64::try_from(calls.len()).unwrap_or(1),
    );

    let mut new_calls: Vec<Value> = Vec::with_capacity(calls.len());
    let mut changed = false;
    for call in calls {
        let function = call.get("function").and_then(Value::as_object);
        let oversized = function
            .and_then(|f| f.get("arguments"))
            .and_then(Value::as_str)
            .is_some_and(|args| count_times(args.chars().count(), 0.3) > per_call);
        if let (Some(function), true) = (function, oversized) {
            let args_len = function
                .get("arguments")
                .and_then(Value::as_str)
                .map_or(0, |args| args.chars().count());
            let mut new_function = Value::Object(function.clone());
            new_function["arguments"] =
                json!(format!("{{\"_truncated_for_context\": {args_len}}}"));
            let mut new_call = Value::Object(call.as_object().cloned().unwrap_or_default());
            new_call["function"] = new_function;
            new_calls.push(new_call);
            changed = true;
        } else {
            new_calls.push(call.clone());
        }
    }

    if !changed {
        return msg.clone();
    }
    let mut out = Value::Object(msg.as_object().cloned().unwrap_or_default());
    out["tool_calls"] = Value::Array(new_calls);
    out
}

/// Return a copy of `msg` whose text content and tool-call arguments fit
/// `token_budget`, mirroring `_truncate_message_to_token_budget`.
#[must_use]
pub fn truncate_message_to_token_budget(msg: &Value, token_budget: i64) -> Value {
    let mut out = Value::Object(msg.as_object().cloned().unwrap_or_default());
    let content = out.get("content").cloned().unwrap_or_else(|| json!(""));

    match &content {
        Value::String(_) => {
            out["content"] = Value::String(truncate_text_to_token_budget(&content, token_budget));
        }
        Value::Array(blocks) => {
            let mut remaining = token_budget;
            let mut new_content: Vec<Value> = Vec::with_capacity(blocks.len());
            for block in blocks {
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    new_content.push(block.clone());
                    continue;
                }
                let text = block.get("text").cloned().unwrap_or_else(|| json!(""));
                let truncated = truncate_text_to_token_budget(&text, remaining);
                let mut cloned = Value::Object(block.as_object().cloned().unwrap_or_default());
                cloned["text"] = Value::String(truncated.clone());
                new_content.push(cloned);
                remaining -= message_text_token_estimate(&Value::String(truncated));
            }
            out["content"] = Value::Array(new_content);
        }
        _ => {}
    }

    truncate_tool_call_args(&out, token_budget)
}

/// Partition messages into protected, system and conversation buckets.
fn partition(messages: &[Value]) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let mut protected = Vec::new();
    let mut system = Vec::new();
    let mut convo = Vec::new();
    for msg in messages {
        if msg.get("_protected").is_some_and(is_truthy) {
            protected.push(msg.clone());
        } else if msg.get("role").and_then(Value::as_str) == Some("system") {
            system.push(msg.clone());
        } else {
            convo.push(msg.clone());
        }
    }
    (protected, system, convo)
}

/// Whether a system message is a research-spinoff primer.
fn is_research_primer(msg: &Value) -> bool {
    let Some(metadata) = msg.get("metadata").filter(|value| is_truthy(value)) else {
        return false;
    };
    metadata.get("research_spinoff_from").is_some_and(is_truthy)
}

/// The first non-primer system message plus every primer; the rest are extras.
fn split_essential(system: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let mut primers = Vec::new();
    let mut non_primers = Vec::new();
    for msg in system {
        if is_research_primer(&msg) {
            primers.push(msg);
        } else {
            non_primers.push(msg);
        }
    }
    let mut essential = Vec::new();
    if let Some(first) = non_primers.first() {
        essential.push(first.clone());
    }
    essential.extend(primers);
    let extras = non_primers.into_iter().skip(1).collect();
    (essential, extras)
}

/// Try to make the history fit by keeping only essential system + conversation,
/// optionally truncating the leading system prompt (>2000 chars).
fn try_system_fit(
    essential: &mut [Value],
    extras: &[Value],
    convo: &[Value],
    protected: &[Value],
    budget: i64,
) -> Option<Vec<Value>> {
    let mut trimmed = essential.to_vec();
    trimmed.extend_from_slice(convo);
    if estimate_tokens(&trimmed) > budget {
        let system = essential.first()?;
        let sys_text = system.get("content").and_then(Value::as_str)?;
        if sys_text.chars().count() <= 2000 {
            return None;
        }
        let mut replacement = Value::Object(system.as_object().cloned().unwrap_or_default());
        replacement["content"] =
            Value::String(format!("{}{SYSTEM_TRUNCATED}", chars_take(sys_text, 2000)));
        let first = essential.first_mut()?;
        *first = replacement;
        trimmed = essential.to_vec();
        trimmed.extend_from_slice(convo);
        if estimate_tokens(&trimmed) > budget {
            return None;
        }
        let mut result = essential.to_vec();
        result.extend_from_slice(protected);
        result.extend_from_slice(convo);
        return Some(sanitize_tool_messages(&result));
    }

    let mut result = essential.to_vec();
    let mut used: i64 = result.iter().map(message_tokens).sum::<i64>()
        + convo.iter().map(message_tokens).sum::<i64>();
    for msg in extras {
        let additional = message_tokens(msg);
        if used + additional <= budget {
            used += additional;
            result.push(msg.clone());
        } else {
            break;
        }
    }
    result.extend_from_slice(protected);
    result.extend_from_slice(convo);
    Some(sanitize_tool_messages(&result))
}

/// Drop the oldest turns until the history fits, always retaining the most
/// recent `PROTECT_RECENT - 1` turns and the current user turn.
fn drop_old_turns(essential: &[Value], convo: &[Value], budget: i64) -> Vec<Value> {
    const PROTECT_RECENT: usize = 10;
    let current: Vec<Value> = convo.last().cloned().into_iter().collect();
    let prior: Vec<Value> = if convo.is_empty() {
        Vec::new()
    } else {
        convo[..convo.len() - 1].to_vec()
    };

    if prior.len() >= PROTECT_RECENT {
        let split = prior.len() - (PROTECT_RECENT - 1);
        let mut old: std::collections::VecDeque<Value> = prior[..split].iter().cloned().collect();
        let mut recent = prior[split..].to_vec();
        recent.extend_from_slice(&current);
        let mut used: i64 = essential.iter().map(message_tokens).sum::<i64>()
            + recent.iter().map(message_tokens).sum::<i64>()
            + old.iter().map(message_tokens).sum::<i64>();
        while used > budget
            && let Some(dropped) = old.pop_front()
        {
            used -= message_tokens(&dropped);
        }
        old.into_iter().chain(recent).collect()
    } else {
        let mut kept: std::collections::VecDeque<Value> = prior.into();
        let mut used: i64 = essential.iter().map(message_tokens).sum::<i64>()
            + current.iter().map(message_tokens).sum::<i64>()
            + kept.iter().map(message_tokens).sum::<i64>();
        while used > budget
            && let Some(dropped) = kept.pop_front()
        {
            used -= message_tokens(&dropped);
        }
        kept.into_iter().chain(current).collect()
    }
}

/// Trim system messages and older turns to fit `context_length`, preserving the
/// current user turn and protected messages, as `trim_for_context` does.
#[must_use]
pub fn trim_for_context(
    messages: &[Value],
    context_length: i64,
    reserve_tokens: i64,
) -> Vec<Value> {
    let mut budget = context_length - reserve_tokens;
    if estimate_tokens(messages) <= budget {
        return messages.to_vec();
    }

    let (protected, system, convo) = partition(messages);
    budget -= estimate_tokens(&protected);
    let (mut essential, extras) = split_essential(system);

    if let Some(result) = try_system_fit(&mut essential, &extras, &convo, &protected, budget) {
        return result;
    }

    let mut convo = drop_old_turns(&essential, &convo, budget);
    if let (Some(current), true) = (
        convo.last(),
        !convo.is_empty()
            && estimate_tokens(&[essential.clone(), protected.clone(), convo.clone()].concat())
                > budget,
    ) {
        let mut prefix = essential.clone();
        prefix.extend_from_slice(&protected);
        prefix.extend_from_slice(&convo[..convo.len() - 1]);
        let available = std::cmp::max(64, budget - estimate_tokens(&prefix));
        let truncated = truncate_message_to_token_budget(current, available);
        if let Some(last) = convo.last_mut() {
            *last = truncated;
        }
    }

    let mut result = essential;
    result.extend_from_slice(&protected);
    result.extend_from_slice(&convo);
    sanitize_tool_messages(&result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_leading_titles() {
        assert_eq!(normalize_compaction_summary(&json!("")), "");
        assert_eq!(normalize_compaction_summary(&json!("   \n\t  ")), "");
        assert_eq!(
            normalize_compaction_summary(&json!(
                "## Conversation Summary\n\nThe user asked about X"
            )),
            "The user asked about X"
        );
        assert_eq!(
            normalize_compaction_summary(&json!("CONVERSATION SUMMARY qux")),
            "qux"
        );
        assert_eq!(
            normalize_compaction_summary(&json!("**Conversation Summary** quux")),
            "quux"
        );
        assert_eq!(
            normalize_compaction_summary(&json!(
                "## Conversation Summary **Conversation Summary** final"
            )),
            "final"
        );
        assert_eq!(
            normalize_compaction_summary(&json!("#### Conversation Summary too many hashes")),
            "#### Conversation Summary too many hashes"
        );
        assert_eq!(
            normalize_compaction_summary(&json!("Conversation SummaryXYZ")),
            "XYZ"
        );
        assert_eq!(
            normalize_compaction_summary(&json!("## Conversation Summary 宇宙 🚀 summary")),
            "宇宙 🚀 summary"
        );
        assert_eq!(normalize_compaction_summary(&Value::Null), "");
    }

    #[test]
    fn flattens_content_shapes() {
        assert_eq!(content_as_text(&json!("plain string")), "plain string");
        assert_eq!(content_as_text(&Value::Null), "");
        assert_eq!(
            content_as_text(&json!([
                {"type": "text", "text": "one"},
                {"type": "text", "text": "two"}
            ])),
            "one two"
        );
        assert_eq!(
            content_as_text(&json!([
                {"type": "image", "url": "x"},
                {"text": ""},
                {"type": "text", "text": "hello"}
            ])),
            "hello"
        );
        assert_eq!(content_as_text(&json!([{"type": "text"}])), "");
        assert_eq!(
            content_as_text(&json!(["a string", 5, {"text": "ok"}])),
            "ok"
        );
    }

    #[test]
    fn estimates_message_text_tokens() {
        assert_eq!(message_text_token_estimate(&json!("hello")), 5);
        assert_eq!(message_text_token_estimate(&json!("")), 4);
        assert_eq!(message_text_token_estimate(&json!("hello world")), 7);
        assert_eq!(message_text_token_estimate(&json!("🚀")), 4);
        assert_eq!(message_text_token_estimate(&json!("宇宙の歴史")), 5);
        assert_eq!(message_text_token_estimate(&Value::Null), 4);
        assert_eq!(message_text_token_estimate(&json!(123)), 4);
    }

    #[test]
    fn truncates_text_at_token_boundaries() {
        assert_eq!(
            truncate_text_to_token_budget(&json!("anything"), 32),
            OMITTED
        );
        assert_eq!(
            truncate_text_to_token_budget(&json!("anything"), -10),
            OMITTED
        );
        assert_eq!(truncate_text_to_token_budget(&Value::Null, 100), "");
        assert_eq!(truncate_text_to_token_budget(&json!("short"), 33), "short");
        assert_eq!(
            truncate_text_to_token_budget(&json!("a".repeat(200)), 33),
            "a".repeat(200)
        );
        let over = truncate_text_to_token_budget(&json!("a".repeat(201)), 33);
        assert!(over.contains(TOO_LARGE_NOTICE), "long text must be split");
        assert!(over.len() > 201, "notice must be inserted");
        let unicode = truncate_text_to_token_budget(&json!("宇".repeat(1000)), 200);
        assert!(unicode.contains(TOO_LARGE_NOTICE));
        assert!(unicode.chars().count() < 1000);
    }

    #[test]
    fn truncates_tool_call_arguments() {
        let msg = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": "do_thing", "arguments": "x".repeat(500)}}]
        });
        let out = truncate_tool_call_args(&msg, 50);
        let args = out["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap_or_default();
        assert_eq!(args, "{\"_truncated_for_context\": 500}");
        assert_eq!(out["tool_calls"][0]["id"], "call_1");

        let short = json!({"tool_calls": [{"function": {"name": "n", "arguments": "short"}}]});
        assert_eq!(truncate_tool_call_args(&short, 200), short);
        assert_eq!(
            truncate_tool_call_args(&json!({"content": "hi"}), 100),
            json!({"content": "hi"})
        );
    }

    #[test]
    fn truncates_message_content_and_calls() {
        let out = truncate_message_to_token_budget(
            &json!({"role": "user", "content": "x".repeat(1000)}),
            200,
        );
        assert!(
            out["content"]
                .as_str()
                .unwrap_or_default()
                .contains(TOO_LARGE_NOTICE)
        );
        let blocks = truncate_message_to_token_budget(
            &json!({"role": "user", "content": [
                {"type": "text", "text": "a".repeat(300)},
                {"type": "image", "url": "pic"},
                {"type": "text", "text": "b".repeat(300)}
            ]}),
            300,
        );
        assert_eq!(blocks["content"][1]["type"], "image");
        assert!(blocks["content"][1].get("text").is_none());
    }

    #[test]
    fn sanitizes_tool_messages() {
        assert_eq!(
            sanitize_tool_messages(&[json!({"role": "tool", "content": "orphan"})]).len(),
            0
        );
        let kept = sanitize_tool_messages(&[
            json!({"role": "assistant", "content": "calling", "tool_calls": [{"function": {"name": "n"}}]}),
            json!({"role": "tool", "content": "r1"}),
            json!({"role": "tool", "content": "r2"}),
        ]);
        assert_eq!(kept.len(), 3);
        let stripped = sanitize_tool_messages(&[
            json!({"role": "assistant", "content": "kept text", "tool_calls": [{"function": {"name": "n"}}]}),
        ]);
        assert_eq!(stripped.len(), 1);
        assert!(stripped[0].get("tool_calls").is_none());
        assert_eq!(stripped[0]["content"], "kept text");
        let dropped = sanitize_tool_messages(&[
            json!({"role": "assistant", "content": "  ", "tool_calls": [{"function": {"name": "n"}}]}),
        ]);
        assert_eq!(dropped.len(), 0);
    }

    #[test]
    fn trims_for_context() {
        let small = [json!({"role": "user", "content": "hi"})];
        assert_eq!(trim_for_context(&small, 1000, 512), small);

        let many: Vec<Value> = (0..15)
            .map(|i| json!({"role": "user", "content": format!("msg-{i}")}))
            .chain(std::iter::once(
                json!({"role": "user", "content": "CURRENT"}),
            ))
            .collect();
        let trimmed = trim_for_context(&many, 70, 512);
        assert!(trimmed.len() < many.len(), "old turns must be dropped");
        assert_eq!(trimmed.last(), many.last(), "current turn must survive");

        let protected = [
            json!({"role": "system", "content": "preset"}),
            json!({"role": "assistant", "content": "doc", "_protected": true}),
            json!({"role": "user", "content": "current"}),
        ];
        let out = trim_for_context(&protected, 40, 512);
        assert!(
            out.iter()
                .any(|m| m.get("_protected") == Some(&json!(true)))
        );
    }

    #[test]
    fn estimator_counts_content_and_calls() {
        let msgs = [
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": null, "tool_calls": [
                {"function": {"name": "n", "arguments": "x".repeat(100)}}
            ]}),
        ];
        assert_eq!(estimate_tokens(&msgs[..1]), 5);
        assert!(estimate_tokens(&msgs) > 5);
    }
}
