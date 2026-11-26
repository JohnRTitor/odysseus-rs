//! Textual tool-call parsing: port of `src/tool_parsing.py`.
//!
//! This module recognises the eight ordered formats a non-native model can
//! leak into assistant text (fenced blocks, `[TOOL_CALL]`, XML `<invoke>` /
//! direct tags, `StepFun` tokens, DSML markup, `<tool_code>`, Gemma calls,
//! `<function_model>`, raw OpenAI JSON, bare web JSON and plain UI lines).
//!
//! Two properties are enforced by construction, mirroring the Python source:
//!
//! * [`parse_tool_blocks`] and [`strip_tool_blocks`] share [`fenced_call`] and
//!   the same forward-only delimiter scanners, so a fence (or leaked markup
//!   span) that executes is exactly the span that is stripped — they cannot
//!   disagree.
//! * Every scan is forward-only (find the next opener, then the first reachable
//!   closer; index closers by name for backreference forms). There is no
//!   backtracking regex engine here, so a flood of openers with no closer is
//!   linear rather than quadratic, and attacker-controlled model text cannot
//!   make the parser expensive.

use std::{borrow::Cow, fmt::Write as _};

use crate::schemas::{
    TOOL_NAME_MAP, TOOL_TAGS, ToolBlock, function_call_to_tool_block, is_known_tool_type,
    json::{self, JsonValue},
    map_tool_name,
};

// ---------------------------------------------------------------------------
// Static data / constants (ported verbatim from the Python source).
// ---------------------------------------------------------------------------

/// Built-in email tools: an empty fenced call for one of these dispatches with
/// empty arguments, and a raw OpenAI call namespaces them under `mcp__email__`.
const BUILTIN_EMAIL_TOOLS: &[&str] = &[
    "list_email_accounts",
    "list_emails",
    "read_email",
    "search_emails",
    "scan_email_unsubscribes",
    "unsubscribe_email",
    "send_email",
    "reply_to_email",
    "draft_email",
    "draft_email_reply",
    "ai_draft_email_reply",
    "archive_email",
    "delete_email",
    "mark_email_read",
    "bulk_email",
    "download_attachment",
];

const MISFENCED_WEB_TOOLS: &[(&str, &str)] = &[
    ("web_search", "web_search"),
    ("websearch", "web_search"),
    ("google_search", "web_search"),
    ("google_search_retrieval", "web_search"),
    ("google_search_grounding", "web_search"),
    ("web_fetch", "web_fetch"),
    ("webfetch", "web_fetch"),
    ("fetch_url", "web_fetch"),
];

const STEP_CALL_BEGIN: &str = "<｜tool▁call▁begin｜>";
const STEP_CALL_SEP: &str = "<｜tool▁sep｜>";
const STEP_CALL_END: &str = "<｜tool▁call▁end｜>";
const STEP_CALLS_BEGIN: &str = "<｜tool▁calls▁begin｜>";
const STEP_CALLS_END: &str = "<｜tool▁calls▁end｜>";

const RAW_WEB_NAMES: &[&str] = &[
    "web_search",
    "websearch",
    "google_search",
    "google_search_retrieval",
    "google_search_grounding",
];

const RAW_WEB_ALLOWED_KEYS: &[&str] =
    &["query", "queries", "time_filter", "freshness", "max_pages"];

const UI_PANELS: &[&str] = &[
    "documents",
    "document",
    "library",
    "gallery",
    "images",
    "image",
    "email",
    "inbox",
    "mail",
    "sessions",
    "session",
    "chats",
    "chat",
    "history",
    "notes",
    "note",
    "brain",
    "memory",
    "memories",
    "skills",
    "skill",
    "settings",
    "preferences",
    "cookbook",
    "models",
    "model",
];

fn is_builtin_email_tool(name: &str) -> bool {
    BUILTIN_EMAIL_TOOLS.contains(&name)
}

/// Resolve an alias, or accept a name that is already a canonical tool tag.
fn map_or_known(name: &str) -> Option<&str> {
    TOOL_NAME_MAP
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, canonical)| *canonical)
        .or_else(|| is_known_tool_type(name).then_some(name))
}

fn alias_only(name: &str) -> Option<&str> {
    TOOL_NAME_MAP
        .iter()
        .find(|(alias, _)| *alias == name)
        .map(|(_, canonical)| *canonical)
}

// ---------------------------------------------------------------------------
// Small scanning helpers. All offsets are byte offsets at character
// boundaries; ASCII needles can only match at such a boundary.
// ---------------------------------------------------------------------------

fn ci_find(haystack: &str, from: usize, needle: &str) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let pattern = needle.as_bytes();
    if from > bytes.len() {
        return None;
    }
    if pattern.is_empty() {
        return Some(from);
    }
    // Guard before building the inclusive range: a longer needle leaves no
    // valid start, and `from..=0` would otherwise index past the haystack.
    if pattern.len() > bytes.len() - from {
        return None;
    }
    (from..=bytes.len() - pattern.len())
        .find(|&i| bytes[i..i + pattern.len()].eq_ignore_ascii_case(pattern))
}

fn skip_ws(text: &str, pos: &mut usize) {
    while let Some(ch) = text[*pos..].chars().next() {
        if ch.is_whitespace() {
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn skip_spaces_tabs(text: &str, pos: &mut usize) {
    while matches!(text.as_bytes().get(*pos), Some(b' ' | b'\t')) {
        *pos += 1;
    }
}

fn is_word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

/// Python `\w` followed by `-`, used for the fence tag boundary guard.
fn is_word_or_hyphen(ch: char) -> bool {
    is_word_char(ch) || ch == '-'
}

/// Consume `needle` at the current position (case-insensitively). This is a
/// prefix check, not a search: using `ci_find` here would scan the remaining
/// text on every tag and turn a flood of openers into quadratic work.
fn consume_ci(text: &str, pos: &mut usize, needle: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(end) = pos.checked_add(needle.len()) else {
        return false;
    };
    if end <= bytes.len() && bytes[*pos..end].eq_ignore_ascii_case(needle.as_bytes()) {
        *pos = end;
        true
    } else {
        false
    }
}

fn push_json_object(entries: &mut Vec<(String, JsonValue)>, key: &str, value: JsonValue) {
    if let Some((_, existing)) = entries.iter_mut().find(|(name, _)| name == key) {
        *existing = value;
    } else {
        entries.push((key.to_owned(), value));
    }
}

fn dump_object(entries: &[(String, JsonValue)]) -> String {
    json::to_string(&JsonValue::Object(entries.to_vec()), true)
}

fn dump_value(value: &JsonValue) -> String {
    json::to_string(value, true)
}

fn object_entries(value: &JsonValue) -> &[(String, JsonValue)] {
    match value {
        JsonValue::Object(entries) => entries,
        _ => &[],
    }
}

fn object_get<'a>(value: &'a JsonValue, key: &str) -> Option<&'a JsonValue> {
    object_entries(value)
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, item)| item)
}

fn as_i64(value: &JsonValue) -> Option<i64> {
    match value {
        JsonValue::Number(raw) => {
            raw.parse::<i64>().ok().or_else(|| {
                // JSON numbers such as `3.0` need the float path; Python's `int()`
                // is only reached for whole numbers here, so reject a fractional
                // part before the cast. Out-of-range floats saturate exactly as
                // Python's original `int(n)`-then-i64 conversion did.
                raw.parse::<f64>().ok().filter(|n| n.fract() == 0.0).map(|n| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "n.fract() == 0.0 is checked above, so the cast cannot truncate"
                )]
                let whole = n as i64;
                whole
            })
            })
        }
        _ => None,
    }
}

fn value_string(value: Option<&JsonValue>) -> String {
    value.map_or_else(String::new, JsonValue::py_string)
}

/// Decode the first JSON value starting at `start`, tolerating trailing text
/// (Python's `JSONDecoder.raw_decode`). A balanced-delimiter scan finds the end
/// of the value, then the strict reader validates it; both steps are linear.
fn raw_decode(text: &str, start: usize) -> Option<(JsonValue, usize)> {
    let bytes = text.as_bytes();
    match bytes.get(start)? {
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_string = false;
            let mut escaped = false;
            let mut end = None;
            let mut i = start;
            while i < bytes.len() {
                let byte = bytes[i];
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if byte == b'\\' {
                        escaped = true;
                    } else if byte == b'"' {
                        in_string = false;
                    }
                } else {
                    match byte {
                        b'"' => in_string = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                end = Some(i + 1);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
            let end = end?;
            let value = json::parse(&text[start..end])?;
            Some((value, end))
        }
        b'"' => {
            let mut i = start + 1;
            let mut escaped = false;
            while i < bytes.len() {
                let byte = bytes[i];
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    let end = i + 1;
                    let value = json::parse(&text[start..end])?;
                    return Some((value, end));
                }
                i += 1;
            }
            None
        }
        _ => {
            // Numbers / literals: take a bounded token and let the reader decide.
            let slice = &text[start..];
            let token_len = slice
                .char_indices()
                .find(|(_, ch)| ch.is_whitespace() || matches!(ch, ',' | '}' | ']'))
                .map_or(slice.len(), |(idx, _)| idx);
            let end = start + token_len;
            let value = json::parse(&text[start..end])?;
            Some((value, end))
        }
    }
}

// ---------------------------------------------------------------------------
// DeepSeek DSML normalisation (Pattern 5).
// ---------------------------------------------------------------------------

fn consume_pipe_run(text: &str, pos: &mut usize) -> bool {
    let mut seen = false;
    loop {
        let rest = &text[*pos..];
        if rest.starts_with('|') {
            *pos += 1;
            seen = true;
        } else if rest.starts_with('｜') {
            *pos += '｜'.len_utf8();
            seen = true;
        } else {
            break;
        }
    }
    seen
}

/// Replace one DSML tag at `start` (the `<`). Returns the end offset and the
/// replacement text when the tag is a recognised DSML tool tag.
fn dsml_replacement(text: &str, start: usize) -> Option<(usize, String)> {
    let mut p = start + 1;
    let closing = text[p..].starts_with('/');
    if closing {
        p += 1;
    }
    skip_ws(text, &mut p);
    if !consume_pipe_run(text, &mut p) {
        return None;
    }
    skip_ws(text, &mut p);
    if !consume_ci(text, &mut p, "DSML") {
        return None;
    }
    skip_ws(text, &mut p);
    if !consume_pipe_run(text, &mut p) {
        return None;
    }
    skip_ws(text, &mut p);

    if closing {
        if consume_ci(text, &mut p, "tool_calls") {
            skip_ws(text, &mut p);
            if text[p..].starts_with('>') {
                return Some((p + 1, "</tool_call>".to_owned()));
            }
        } else if consume_ci(text, &mut p, "invoke") {
            skip_ws(text, &mut p);
            if text[p..].starts_with('>') {
                return Some((p + 1, "</invoke>".to_owned()));
            }
        } else if consume_ci(text, &mut p, "parameter") {
            skip_ws(text, &mut p);
            if text[p..].starts_with('>') {
                return Some((p + 1, "</parameter>".to_owned()));
            }
        }
        return None;
    }

    if consume_ci(text, &mut p, "tool_calls") {
        skip_ws(text, &mut p);
        if text[p..].starts_with('>') {
            return Some((p + 1, "<tool_call>".to_owned()));
        }
    } else if consume_ci(text, &mut p, "invoke") {
        if skip_required_ws(text, &mut p) && consume_ci(text, &mut p, "name=") {
            return Some((p, "<invoke name=".to_owned()));
        }
    } else if consume_ci(text, &mut p, "parameter")
        && skip_required_ws(text, &mut p)
        && consume_ci(text, &mut p, "name=")
    {
        let quote = text.as_bytes().get(p).copied()?;
        if quote != b'\'' && quote != b'"' {
            return None;
        }
        p += 1;
        let value_start = p;
        while p < text.len() && text.as_bytes()[p] != quote {
            p += 1;
        }
        if p == value_start || p >= text.len() {
            return None;
        }
        let value = &text[value_start..p];
        p += 1;
        // Drop any extra attributes (e.g. string="true").
        while p < text.len() && text.as_bytes()[p] != b'>' {
            p += 1;
        }
        if p >= text.len() {
            return None;
        }
        return Some((p + 1, format!("<parameter name=\"{value}\">")));
    }
    None
}

fn skip_required_ws(text: &str, pos: &mut usize) -> bool {
    let before = *pos;
    skip_ws(text, pos);
    *pos > before
}

fn normalize_dsml(text: &str) -> Cow<'_, str> {
    if !text.contains("DSML") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(rel) = text[pos..].find('<') {
        let at = pos + rel;
        out.push_str(&text[pos..at]);
        if let Some((end, replacement)) = dsml_replacement(text, at) {
            out.push_str(&replacement);
            pos = end;
        } else {
            out.push('<');
            pos = at + 1;
        }
    }
    out.push_str(&text[pos..]);
    Cow::Owned(out)
}

// ---------------------------------------------------------------------------
// Forward-only delimiter scanning, shared by parse and strip.
// ---------------------------------------------------------------------------

fn find_ci_open(haystack: &str, from: usize, open: &str, after: &str) -> Option<(usize, usize)> {
    let mut search = from;
    while let Some(at) = ci_find(haystack, search, open) {
        search = at + open.len();
        skip_ws(haystack, &mut search);
        if haystack[search..].starts_with(after) {
            let inner = search + after.len();
            return Some((at, inner));
        }
    }
    None
}

fn find_ci_close(haystack: &str, from: usize, before: &str, close: &str) -> Option<(usize, usize)> {
    if before.is_empty() {
        // No leading delimiter to pair with (e.g. `</function_model>`): search
        // for the closer directly. Iterating an empty `before` cannot advance.
        let at = ci_find(haystack, from, close)?;
        return Some((at, at + close.len()));
    }
    let mut search = from;
    while let Some(at) = ci_find(haystack, search, before) {
        let mut after = at + before.len();
        skip_ws(haystack, &mut after);
        if haystack[after..].starts_with(close) {
            return Some((at, after + close.len()));
        }
        search = at + before.len();
    }
    None
}

/// Pair each opener with the first closer after it, resuming past that closer.
/// Returns `(match_start, inner_start, inner_end, match_end)` per pair. Both
/// finders return `(match_start, inner_start)` / `(inner_end, match_end)`.
fn iter_delimited<F, G>(text: &str, mut open: F, mut close: G) -> Vec<(usize, usize, usize, usize)>
where
    F: FnMut(&str, usize) -> Option<(usize, usize)>,
    G: FnMut(&str, usize) -> Option<(usize, usize)>,
{
    let mut spans = Vec::new();
    let mut pos = 0;
    while let Some((match_start, inner_start)) = open(text, pos) {
        let Some((inner_end, match_end)) = close(text, inner_start) else {
            break;
        };
        spans.push((match_start, inner_start, inner_end, match_end));
        pos = match_end;
    }
    spans
}

fn strip_delimited<F, G>(text: &str, open: F, close: G) -> String
where
    F: FnMut(&str, usize) -> Option<(usize, usize)>,
    G: FnMut(&str, usize) -> Option<(usize, usize)>,
{
    remove_ranges(
        text,
        iter_delimited(text, open, close)
            .into_iter()
            .map(|(start, _, _, end)| (start, end))
            .collect(),
    )
}

/// Remove the given byte ranges from `text`, keeping everything else verbatim.
fn remove_ranges(text: &str, mut ranges: Vec<(usize, usize)>) -> String {
    if ranges.is_empty() {
        return text.to_owned();
    }
    ranges.sort_unstable_by_key(|(start, _)| *start);
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (start, end) in ranges {
        if start < pos || end > text.len() {
            continue;
        }
        out.push_str(&text[pos..start]);
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

// ---------------------------------------------------------------------------
// Pattern 1: fenced blocks. One classifier drives parse AND strip.
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct FenceMatch<'a> {
    start: usize,
    end: usize,
    tag: &'a str,
    inline: &'a str,
    body: &'a str,
}

fn fence_tag_at(text: &str, after_backticks: usize) -> Option<(&str, usize)> {
    let mut best: Option<(&str, usize)> = None;
    for tag in TOOL_TAGS {
        if text[after_backticks..].len() < tag.len() {
            continue;
        }
        let candidate = &text[after_backticks..after_backticks + tag.len()];
        if !candidate.eq_ignore_ascii_case(tag) {
            continue;
        }
        let next = text[after_backticks + tag.len()..].chars().next();
        if next.is_some_and(is_word_or_hyphen) {
            continue;
        }
        if best.is_none_or(|(current, _)| tag.len() > current.len()) {
            best = Some((tag, after_backticks + tag.len()));
        }
    }
    // Return the original-cased slice so callers can build a lowercased tag.
    best.map(|(tag, end)| (&text[after_backticks..after_backticks + tag.len()], end))
}

fn find_fence(text: &str, from: usize) -> Option<FenceMatch<'_>> {
    let mut search = from;
    loop {
        let backticks = text[search..].find("```")? + search;
        let tag_start = backticks + 3;
        let Some((tag, mut p)) = fence_tag_at(text, tag_start) else {
            search = tag_start;
            continue;
        };
        skip_spaces_tabs(text, &mut p);
        let inline_start = p;
        let mut inline_end = p;
        if matches!(text.as_bytes().get(p), Some(b'{' | b'[')) {
            // Group 2 runs to the first line break or the next fence, excluding
            // trailing spaces/tabs, then requires `(?=\r?\n|````)```
            let mut q = p;
            while q < text.len() {
                if text[q..].starts_with("\r\n")
                    || text[q..].starts_with('\n')
                    || text[q..].starts_with("```")
                {
                    break;
                }
                q += 1;
            }
            let mut trimmed = q;
            while trimmed > p && matches!(text.as_bytes()[trimmed - 1], b' ' | b'\t') {
                trimmed -= 1;
            }
            inline_end = trimmed;
            p = q;
            skip_spaces_tabs(text, &mut p);
        }
        if !(text[p..].starts_with("\r\n")
            || text[p..].starts_with('\n')
            || text[p..].starts_with("```"))
        {
            search = tag_start;
            continue;
        }
        if text[p..].starts_with("\r\n") {
            p += 2;
        } else if text[p..].starts_with('\n') {
            p += 1;
        }
        let body_start = p;
        let closing = text[body_start..].find("```")? + body_start;
        return Some(FenceMatch {
            start: backticks,
            end: closing + 3,
            tag,
            inline: &text[inline_start..inline_end],
            body: &text[body_start..closing],
        });
    }
}

fn iter_fences(text: &str) -> Vec<FenceMatch<'_>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(fence) = find_fence(text, pos) {
        pos = fence.end;
        out.push(fence);
    }
    out
}

/// Classify a Pattern-1 fence: `Some((tag, content))` when it is executable,
/// `None` when it must stay display text. Shared by parse and strip so the two
/// can never disagree about a fence.
fn fenced_call(fence: &FenceMatch<'_>) -> Option<(String, String)> {
    let tag = fence.tag.to_ascii_lowercase();
    let inline = fence.inline.trim();
    let body = fence.body.trim();
    if inline.is_empty() {
        return Some((tag, body.to_owned()));
    }
    if tag == "bash" || tag == "python" {
        return None;
    }
    let content = if body.is_empty() {
        inline.to_owned()
    } else {
        format!("{inline}\n{body}")
    };
    json::parse(&content).map(|_| (tag, content))
}

// ---------------------------------------------------------------------------
// Misfenced python/bash function-call recovery (Python `ast` equivalent).
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum PyLiteral {
    Str(String),
    Int(i64),
    List(Vec<PyLiteral>),
    Other,
}

#[derive(Debug)]
struct PyCall {
    name: String,
    args: Vec<PyLiteral>,
    kwargs: Vec<(String, PyLiteral)>,
}

fn skip_py_ws(text: &str, pos: &mut usize) {
    while let Some(ch) = text[*pos..].chars().next() {
        if ch.is_whitespace() {
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn parse_py_string(text: &str, pos: &mut usize) -> Option<String> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(*pos)?;
    if quote != b'\'' && quote != b'"' {
        return None;
    }
    let marker = [quote as char; 3];
    let triple = text[*pos..].starts_with(marker);
    *pos += if triple { 3 } else { 1 };
    let mut out = String::new();
    loop {
        if *pos >= text.len() {
            return None;
        }
        if triple && text[*pos..].starts_with(marker) {
            *pos += 3;
            return Some(out);
        }
        let ch = text[*pos..].chars().next()?;
        *pos += ch.len_utf8();
        if !triple && ch == (quote as char) {
            return Some(out);
        }
        if ch == '\\' {
            let escaped = text[*pos..].chars().next()?;
            *pos += escaped.len_utf8();
            match escaped {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000C}'),
                '\\' => out.push('\\'),
                '\'' => out.push('\''),
                '"' => out.push('"'),
                other => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
}

fn parse_py_literal(text: &str, pos: &mut usize) -> Option<PyLiteral> {
    skip_py_ws(text, pos);
    match text.as_bytes().get(*pos)? {
        b'\'' | b'"' => parse_py_string(text, pos).map(PyLiteral::Str),
        b'[' => {
            *pos += 1;
            let mut items = Vec::new();
            loop {
                skip_py_ws(text, pos);
                if text.as_bytes().get(*pos) == Some(&b']') {
                    *pos += 1;
                    return Some(PyLiteral::List(items));
                }
                items.push(parse_py_literal(text, pos)?);
                skip_py_ws(text, pos);
                match text.as_bytes().get(*pos) {
                    Some(b',') => *pos += 1,
                    Some(b']') => {
                        *pos += 1;
                        return Some(PyLiteral::List(items));
                    }
                    _ => return None,
                }
            }
        }
        b'-' | b'0'..=b'9' => {
            let start = *pos;
            while text
                .as_bytes()
                .get(*pos)
                .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'_'))
            {
                *pos += 1;
            }
            let raw = text[start..*pos].replace('_', "");
            raw.parse::<i64>()
                .ok()
                .map(PyLiteral::Int)
                .or(Some(PyLiteral::Other))
        }
        b'A'..=b'Z' | b'a'..=b'z' | b'_' => {
            while text
                .as_bytes()
                .get(*pos)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
            {
                *pos += 1;
            }
            Some(PyLiteral::Other)
        }
        _ => None,
    }
}

fn parse_single_call(content: &str) -> Option<PyCall> {
    let bytes = content.as_bytes();
    let mut pos = 0;
    let name_start = pos;
    while bytes
        .get(pos)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        pos += 1;
    }
    if pos == name_start {
        return None;
    }
    let name = content[name_start..pos].to_owned();
    skip_py_ws(content, &mut pos);
    if bytes.get(pos) != Some(&b'(') {
        return None;
    }
    pos += 1;
    let mut args = Vec::new();
    let mut kwargs = Vec::new();
    loop {
        skip_py_ws(content, &mut pos);
        if bytes.get(pos) == Some(&b')') {
            pos += 1;
            break;
        }
        let before_keyword = pos;
        let mut key_end = pos;
        while bytes
            .get(key_end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            key_end += 1;
        }
        if key_end > pos
            && bytes.get(key_end) == Some(&b'=')
            && bytes.get(key_end + 1) != Some(&b'=')
        {
            let key = content[pos..key_end].to_owned();
            pos = key_end + 1;
            let value = parse_py_literal(content, &mut pos)?;
            kwargs.push((key, value));
        } else {
            pos = before_keyword;
            args.push(parse_py_literal(content, &mut pos)?);
        }
        skip_py_ws(content, &mut pos);
        match bytes.get(pos) {
            Some(b',') => pos += 1,
            Some(b')') => {
                pos += 1;
                break;
            }
            _ => return None,
        }
    }
    let rest = content[pos..].trim();
    if !rest.is_empty() && rest != ";" {
        return None;
    }
    Some(PyCall { name, args, kwargs })
}

fn literal_string(value: &PyLiteral) -> Option<String> {
    match value {
        PyLiteral::Str(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        PyLiteral::List(items) => items.iter().find_map(literal_string),
        _ => None,
    }
}

fn parse_misfenced_web_lookup(content: &str) -> Option<ToolBlock> {
    let call = parse_single_call(content.trim())?;
    let mapped = MISFENCED_WEB_TOOLS
        .iter()
        .find(|(alias, _)| alias.eq_ignore_ascii_case(&call.name))
        .map(|(_, canonical)| *canonical)?;
    if call.args.len() > 1 {
        return None;
    }
    let allowed = [
        "query",
        "queries",
        "url",
        "time_filter",
        "freshness",
        "max_pages",
    ];
    let mut entries: Vec<(String, JsonValue)> = Vec::new();
    if let Some(first) = call.args.first() {
        let key = if mapped == "web_fetch" {
            "url"
        } else {
            "query"
        };
        let value = literal_string(first)?;
        push_json_object(&mut entries, key, JsonValue::String(value));
    }
    for (keyword, value) in &call.kwargs {
        if !allowed.contains(&keyword.as_str()) {
            return None;
        }
        let key = if keyword == "queries" {
            "query"
        } else {
            keyword.as_str()
        };
        if let Some(text) = literal_string(value) {
            push_json_object(&mut entries, key, JsonValue::String(text));
        } else if let PyLiteral::Int(number) = value
            && key == "max_pages"
        {
            push_json_object(&mut entries, key, JsonValue::Number(number.to_string()));
        } else {
            return None;
        }
    }
    if mapped == "web_search" {
        let query = object_get(&JsonValue::Object(entries.clone()), "query")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        if query.is_empty() {
            return None;
        }
        let mut payload = vec![("query".to_owned(), JsonValue::String(query.clone()))];
        for key in ["time_filter", "freshness", "max_pages"] {
            if let Some((_, value)) = entries.iter().find(|(name, _)| name == key) {
                payload.push((key.to_owned(), value.clone()));
            }
        }
        if payload.len() == 1 {
            Some(ToolBlock::new("web_search", query))
        } else {
            Some(ToolBlock::new("web_search", dump_object(&payload)))
        }
    } else {
        let url = object_get(&JsonValue::Object(entries), "url")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        (!url.is_empty()).then(|| ToolBlock::new("web_fetch", url))
    }
}

fn parse_misfenced_read_file_lookup(content: &str, allow_shell_style: bool) -> Option<ToolBlock> {
    let stripped = content.trim();
    if stripped.is_empty() {
        return None;
    }
    if let Some(call) = parse_single_call(stripped)
        && call.name.eq_ignore_ascii_case("read_file")
        && call.args.len() <= 1
    {
        let allowed = ["path", "file", "file_path", "offset", "limit"];
        let mut entries: Vec<(String, JsonValue)> = Vec::new();
        if let Some(first) = call.args.first() {
            let path = literal_string(first)?;
            push_json_object(&mut entries, "path", JsonValue::String(path));
        }
        for (keyword, value) in &call.kwargs {
            if !allowed.contains(&keyword.as_str()) {
                return None;
            }
            let key = if keyword == "file" || keyword == "file_path" {
                "path"
            } else {
                keyword.as_str()
            };
            if key == "path" {
                let path = literal_string(value)?;
                push_json_object(&mut entries, "path", JsonValue::String(path));
            } else if let PyLiteral::Int(number) = value
                && *number >= 0
            {
                push_json_object(&mut entries, key, JsonValue::Number(number.to_string()));
            } else {
                return None;
            }
        }
        let has_path = object_get(&JsonValue::Object(entries.clone()), "path")
            .and_then(JsonValue::as_str)
            .is_some_and(|path| !path.is_empty());
        if !has_path {
            return None;
        }
        // Python returns directly here (a matched call never falls through).
        return function_call_to_tool_block("read_file", &dump_object(&entries));
    }
    if !allow_shell_style {
        return None;
    }
    let lines: Vec<&str> = stripped
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() != 1 {
        return None;
    }
    let line = lines[0];
    let prefix_len = "read_file".len();
    if line.len() < prefix_len || !line[..prefix_len].eq_ignore_ascii_case("read_file") {
        return None;
    }
    let rest = &line[prefix_len..];
    if rest.chars().next().is_none_or(|ch| !ch.is_whitespace()) {
        return None;
    }
    let path = rest.trim();
    if path.is_empty() {
        return None;
    }
    if path.starts_with('{') {
        return parse_read_file_shell_json(path);
    }
    let chars: Vec<char> = path.chars().collect();
    let mut trimmed = path;
    if chars.len() >= 2 && chars[0] == chars[chars.len() - 1] && matches!(chars[0], '\'' | '"') {
        trimmed = path[1..path.len() - 1].trim();
    }
    (!trimmed.is_empty()).then(|| ToolBlock::new("read_file", trimmed))
}

/// Shell-style `read_file {...}` rescue: normalize the JSON path/offset/limit
/// keys the same way Python does, then convert through the canonical path.
fn parse_read_file_shell_json(path: &str) -> Option<ToolBlock> {
    let parsed = json::parse(path)?;
    if !parsed.is_object() {
        return None;
    }
    let mut normalized: Vec<(String, JsonValue)> = Vec::new();
    for key in ["path", "file", "file_path"] {
        if let Some(value) = object_get(&parsed, key).and_then(JsonValue::as_str)
            && !value.trim().is_empty()
        {
            push_json_object(
                &mut normalized,
                "path",
                JsonValue::String(value.trim().to_owned()),
            );
            break;
        }
    }
    for key in ["offset", "limit"] {
        if let Some(number) = object_get(&parsed, key).and_then(as_i64)
            && number >= 0
        {
            push_json_object(&mut normalized, key, JsonValue::Number(number.to_string()));
        }
    }
    object_get(&JsonValue::Object(normalized.clone()), "path")
        .and_then(JsonValue::as_str)
        .is_some_and(|value| !value.is_empty())
        .then(|| function_call_to_tool_block("read_file", &dump_object(&normalized)))
        .flatten()
}

// ---------------------------------------------------------------------------
// XML scanners (forward-only) and converters.
// ---------------------------------------------------------------------------

struct TagOpenMatcher {
    name: &'static str,
    require_name_attr: bool,
}

fn find_named_open(
    text: &str,
    from: usize,
    matcher: &TagOpenMatcher,
) -> Option<(usize, usize, String)> {
    let mut search = from;
    while let Some(at) = ci_find(text, search, matcher.name) {
        search = at + matcher.name.len();
        let mut p = search;
        if !skip_required_ws(text, &mut p) {
            continue;
        }
        let Some(quote_at) = text[p..].find(['\'', '"']) else {
            continue;
        };
        let quote_at = p + quote_at;
        if text[p..quote_at].trim() != "name=" && !text[p..quote_at].trim_end().ends_with("name=") {
            // `name=` must be the whole pre-quote token (case-insensitive).
            if !ci_find(&text[p..quote_at], 0, "name=")
                .is_some_and(|idx| text[p + idx + 5..quote_at].trim().is_empty())
            {
                continue;
            }
        }
        let quote = text.as_bytes()[quote_at];
        let value_start = quote_at + 1;
        let mut value_end = value_start;
        while value_end < text.len() && text.as_bytes()[value_end] != quote {
            let ch = text[value_end..].chars().next()?;
            if !is_word_char(ch) {
                break;
            }
            value_end += ch.len_utf8();
        }
        if value_end == value_start || text.as_bytes().get(value_end) != Some(&quote) {
            continue;
        }
        let name = text[value_start..value_end].to_owned();
        let mut close = value_end + 1;
        skip_ws(text, &mut close);
        if text.as_bytes().get(close) != Some(&b'>') {
            continue;
        }
        close += 1;
        skip_ws(text, &mut close);
        if matcher.require_name_attr {
            return Some((at, close, name));
        }
        return Some((at, close, name));
    }
    None
}

fn find_ci_close_from(text: &str, from: usize, close: &str) -> Option<usize> {
    ci_find(text, from, close)
}

fn iter_named_blocks<'a>(text: &'a str, name: &'static str) -> Vec<(String, &'a str)> {
    let matcher = TagOpenMatcher {
        name,
        require_name_attr: true,
    };
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some((_open, inner_start, tag_name)) = find_named_open(text, pos, &matcher) {
        let close_token = format!("</{name}>");
        let Some(inner_end) = find_ci_close_from(text, inner_start, &close_token) else {
            break;
        };
        out.push((tag_name, &text[inner_start..inner_end]));
        pos = inner_end + close_token.len();
    }
    out
}

fn iter_xml_invoke(text: &str) -> Vec<(String, &str)> {
    iter_named_blocks(text, "invoke")
}

/// Forward-only backreference scan: `<tag>...</tag>` with a case-insensitive
/// matching closer. Closers are indexed by lowercased name in one pass.
fn iter_backref_blocks_ci(text: &str) -> Vec<(String, &str)> {
    use std::collections::HashMap;

    let bytes = text.as_bytes();
    let mut closers: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut p = 0;
    while let Some(rel) = ci_find(text, p, "</") {
        let at = rel;
        let mut q = at + 2;
        skip_ws(text, &mut q);
        let name_start = q;
        while bytes
            .get(q)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            q += 1;
        }
        if q > name_start {
            let mut end = q;
            skip_ws(text, &mut end);
            if bytes.get(end) == Some(&b'>') {
                let key = text[name_start..q].to_ascii_lowercase();
                closers.entry(key).or_default().push((at, end + 1));
                p = end + 1;
                continue;
            }
        }
        p = at + 2;
    }

    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = ci_find(text, pos, "<") {
        let at = rel;
        let mut q = at + 1;
        skip_ws(text, &mut q);
        let name_start = q;
        if !bytes
            .get(q)
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        {
            pos = at + 1;
            continue;
        }
        q += 1;
        while bytes
            .get(q)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            q += 1;
        }
        let name = text[name_start..q].to_owned();
        let mut inner_start = q;
        skip_ws(text, &mut inner_start);
        if bytes.get(inner_start) != Some(&b'>') {
            pos = at + 1;
            continue;
        }
        inner_start += 1;
        let key = name.to_ascii_lowercase();
        let mut resume = inner_start;
        if let Some(positions) = closers.get(&key)
            && let Some(&(close_start, close_end)) =
                positions.iter().find(|(start, _)| *start >= inner_start)
        {
            out.push((name, &text[inner_start..close_start]));
            resume = close_end;
        }
        pos = resume;
    }
    out
}

fn parse_xml_invoke(name: &str, body: &str) -> Option<ToolBlock> {
    let tool_name = name.to_ascii_lowercase();
    let param_blocks = iter_named_blocks(body, "parameter");
    let mut entries = Vec::with_capacity(param_blocks.len());
    for (param_name, value) in param_blocks {
        push_json_object(
            &mut entries,
            &param_name,
            JsonValue::String(value.trim().to_owned()),
        );
    }
    function_call_to_tool_block(&tool_name, &dump_object(&entries))
}

fn parse_xml_direct_tool(name: &str, body: &str) -> Option<ToolBlock> {
    let tool_name = name.to_ascii_lowercase().replace('-', "_");
    if matches!(
        tool_name.as_str(),
        "invoke" | "parameter" | "tool_call" | "function_call"
    ) {
        return None;
    }
    let mapped = map_or_known(&tool_name)?;
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let params = if let Some(JsonValue::Object(entries)) = json::parse(body) {
        JsonValue::Object(entries)
    } else {
        let key = match mapped {
            "web_search" => "query",
            "web_fetch" => "url",
            "bash" => "command",
            "python" => "code",
            "read_file" | "write_file" => "path",
            _ => "content",
        };
        JsonValue::Object(vec![(key.to_owned(), JsonValue::String(body.to_owned()))])
    };
    function_call_to_tool_block(mapped, &dump_value(&params))
}

fn looks_like_json_body(body: &str) -> bool {
    matches!(body.trim_start().chars().next(), Some('{' | '['))
}

fn parse_json_tool_call_body(body: &str) -> Option<ToolBlock> {
    let stripped = body.trim();
    if !stripped.starts_with('{') {
        return None;
    }
    let (parsed, _) = raw_decode(stripped, 0)?;
    if !parsed.is_object() {
        return None;
    }
    let name = object_get(&parsed, "name")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    if let Some(arguments) = object_get(&parsed, "arguments")
        && !arguments.is_object()
    {
        return None;
    }
    let args = object_get(&parsed, "arguments")
        .cloned()
        .unwrap_or_else(JsonValue::empty_object);
    function_call_to_tool_block(&name.to_ascii_lowercase(), &dump_value(&args))
}

// ---------------------------------------------------------------------------
// StepFun native tokens (Pattern 3b).
// ---------------------------------------------------------------------------

fn iter_stepfun(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(STEP_CALL_BEGIN) {
        let start = pos + rel;
        let name_start = start + STEP_CALL_BEGIN.len();
        let Some(sep_rel) = text[name_start..].find(STEP_CALL_SEP) else {
            break;
        };
        let sep = name_start + sep_rel;
        let body_start = sep + STEP_CALL_SEP.len();
        let Some(end_rel) = text[body_start..].find(STEP_CALL_END) else {
            break;
        };
        let end = body_start + end_rel;
        let name = text[name_start..sep].trim().to_owned();
        let body = text[body_start..end].trim().to_owned();
        if !name.is_empty() && name.len() <= 128 {
            out.push((name, body));
        }
        pos = end + STEP_CALL_END.len();
    }
    out
}

fn strip_stepfun_markup(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    loop {
        let Some(rel) = text[pos..].find(STEP_CALL_BEGIN) else {
            out.push_str(&text[pos..]);
            break;
        };
        let start = pos + rel;
        let Some(end_rel) = text[start + STEP_CALL_BEGIN.len()..].find(STEP_CALL_END) else {
            out.push_str(&text[pos..]);
            break;
        };
        let end = start + STEP_CALL_BEGIN.len() + end_rel + STEP_CALL_END.len();
        out.push_str(&text[pos..start]);
        pos = end;
    }
    out.replace(STEP_CALLS_BEGIN, "")
        .replace(STEP_CALLS_END, "")
}

fn parse_stepfun_tool_call(name: &str, body: &str) -> Option<ToolBlock> {
    let tool_name = name.to_ascii_lowercase().replace(['-', '.'], "_");
    let mapped = map_or_known(&tool_name)?;
    let body = body.trim();
    if body.is_empty() {
        return None;
    }
    let params = fallback_params(mapped, body);
    function_call_to_tool_block(mapped, &dump_value(&params))
}

fn fallback_params(mapped: &str, body: &str) -> JsonValue {
    if let Some(JsonValue::Object(entries)) = json::parse(body) {
        JsonValue::Object(entries)
    } else {
        let key = match mapped {
            "web_search" => "query",
            "web_fetch" => "url",
            "bash" => "command",
            "python" => "code",
            "read_file" | "write_file" => "path",
            _ => "content",
        };
        JsonValue::Object(vec![(key.to_owned(), JsonValue::String(body.to_owned()))])
    }
}

// ---------------------------------------------------------------------------
// Pattern 4: <tool_code> blocks.
// ---------------------------------------------------------------------------

fn parse_tool_code_block(raw: &str) -> Option<ToolBlock> {
    let tool_name = extract_tool_code_name(raw)?;
    let mapped = alias_only(&tool_name);

    let args_body = extract_tool_code_args(raw);
    let xml_params = iter_backref_blocks_cs(&args_body);
    if !xml_params.is_empty() {
        let target = mapped.unwrap_or(&tool_name);
        if let Some(block) = function_call_to_tool_block(target, &dump_params(&xml_params)) {
            return Some(block);
        }
    }
    if let Some(mapped) = mapped {
        let content = match mapped {
            "bash" => params_get(&xml_params, "command")
                .cloned()
                .unwrap_or_else(|| args_body.clone()),
            "python" => params_get(&xml_params, "code")
                .cloned()
                .unwrap_or_else(|| args_body.clone()),
            "web_search" => params_get(&xml_params, "query")
                .cloned()
                .unwrap_or_else(|| args_body.clone()),
            "web_fetch" => params_get(&xml_params, "url")
                .cloned()
                .unwrap_or_else(|| args_body.clone()),
            "read_file" | "write_file" => params_get(&xml_params, "path")
                .or_else(|| params_get(&xml_params, "file_path"))
                .cloned()
                .unwrap_or_else(|| args_body.clone()),
            _ => dump_params(&xml_params),
        };
        if !content.is_empty() {
            return Some(ToolBlock::new(mapped, content.trim()));
        }
    } else if !tool_name.is_empty() && !args_body.is_empty() {
        let content = dump_params(&xml_params);
        let content = if content.is_empty() {
            args_body.clone()
        } else {
            content
        };
        return Some(ToolBlock::new(tool_name, content.trim()));
    }
    None
}

fn extract_tool_code_name(raw: &str) -> Option<String> {
    let mut p = 0;
    while let Some(at) = ci_find(raw, p, "tool") {
        let mut q = at + 4;
        skip_ws(raw, &mut q);
        if raw[q..].starts_with("=>") {
            q += 2;
            skip_ws(raw, &mut q);
            let quote = raw.as_bytes().get(q).copied()?;
            if quote == b'\'' || quote == b'"' {
                q += 1;
                let start = q;
                while q < raw.len()
                    && !matches!(
                        raw.as_bytes()[q],
                        b' ' | b'\t' | b'\n' | b'\r' | b'\'' | b'"'
                    )
                {
                    q += 1;
                }
                if q > start
                    && raw
                        .as_bytes()
                        .get(q)
                        .is_some_and(|b| *b == b'\'' || *b == b'"')
                {
                    let mut name = raw[start..q].to_ascii_lowercase().replace('-', "_");
                    for prefix in [
                        "mcp__",
                        "cli_mcp_server_",
                        "desktop_commander_",
                        "mcp_code_executor_",
                    ] {
                        if name.starts_with(prefix) {
                            name = name[prefix.len()..].to_owned();
                            break;
                        }
                    }
                    return Some(name);
                }
            }
        }
        p = at + 4;
    }
    None
}

fn extract_tool_code_args(raw: &str) -> String {
    let mut p = 0;
    while let Some(at) = ci_find(raw, p, "args") {
        let mut q = at + 4;
        skip_ws(raw, &mut q);
        if raw[q..].starts_with("=>") {
            q += 2;
            skip_ws(raw, &mut q);
            if matches!(raw.as_bytes().get(q), Some(b'\'' | b'"')) {
                q += 1;
            }
            skip_ws(raw, &mut q);
            return raw[q..]
                .trim()
                .trim_matches(|c| c == '\'' || c == '"')
                .to_owned();
        }
        p = at + 4;
    }
    String::new()
}

fn params_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a String> {
    params
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

fn dump_params(params: &[(String, String)]) -> String {
    let entries: Vec<(String, JsonValue)> = params
        .iter()
        .map(|(key, value)| (key.clone(), JsonValue::String(value.clone())))
        .collect();
    dump_object(&entries)
}

/// Case-sensitive `<(\w+)>` backreference scan used by `<tool_code>` params.
fn iter_backref_blocks_cs(text: &str) -> Vec<(String, String)> {
    use std::collections::HashMap;

    let bytes = text.as_bytes();
    let mut closers: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    let mut p = 0;
    while let Some(rel) = text[p..].find("</") {
        let at = p + rel;
        let name_start = at + 2;
        let mut q = name_start;
        while bytes
            .get(q)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            q += 1;
        }
        if q > name_start && bytes.get(q) == Some(&b'>') {
            closers
                .entry(text[name_start..q].to_owned())
                .or_default()
                .push((at, q + 1));
            p = q + 1;
        } else {
            p = at + 2;
        }
    }
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = text[pos..].find('<') {
        let at = pos + rel;
        let name_start = at + 1;
        let mut q = name_start;
        while bytes
            .get(q)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            q += 1;
        }
        if q == name_start || bytes.get(q) != Some(&b'>') {
            pos = at + 1;
            continue;
        }
        let name = text[name_start..q].to_owned();
        let inner_start = q + 1;
        let mut resume = inner_start;
        if let Some(positions) = closers.get(&name)
            && let Some(&(close_start, close_end)) =
                positions.iter().find(|(start, _)| *start >= inner_start)
        {
            out.push((name, text[inner_start..close_start].trim().to_owned()));
            resume = close_end;
        }
        pos = resume;
    }
    out
}

// ---------------------------------------------------------------------------
// Pattern 4b: Gemma `<|tool_call|>call:name{...}<|tool_call|>`.
// ---------------------------------------------------------------------------

fn gemma_delimiter_at(text: &str, at: usize) -> Option<usize> {
    let rest = &text[at..];
    if !rest.starts_with('<') {
        return None;
    }
    let mut p = at + 1;
    if text.as_bytes().get(p) == Some(&b'|') {
        p += 1;
    }
    if !consume_ci(text, &mut p, "tool_call") {
        return None;
    }
    if text.as_bytes().get(p) == Some(&b'|') {
        p += 1;
    }
    if text.as_bytes().get(p) != Some(&b'>') {
        return None;
    }
    Some(p + 1)
}

struct GemmaMatch<'a> {
    start: usize,
    end: usize,
    name: &'a str,
    body: &'a str,
}

fn iter_gemma(text: &str) -> Vec<GemmaMatch<'_>> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(rel) = ci_find(text, pos, "tool_call") {
        // `rel` points at the name; the delimiter may be `<tool_call...` or
        // `<|tool_call...`, so walk back over the optional pipe to the `<`.
        let at = if rel > 0 && text.as_bytes()[rel - 1] == b'<' {
            rel - 1
        } else {
            rel.saturating_sub(2)
        };
        let Some(mut p) = gemma_delimiter_at(text, at) else {
            pos = rel + "tool_call".len();
            continue;
        };
        skip_ws(text, &mut p);
        if !consume_ci(text, &mut p, "call:") {
            pos = rel + "tool_call".len();
            continue;
        }
        let name_start = p;
        while text
            .as_bytes()
            .get(p)
            .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            p += 1;
        }
        if p == name_start {
            pos = rel + "tool_call".len();
            continue;
        }
        let name = &text[name_start..p];
        skip_ws(text, &mut p);
        if text.as_bytes().get(p) != Some(&b'{') {
            pos = rel + "tool_call".len();
            continue;
        }
        let body_start = p;
        let Some(close_rel) = text[p..].find('}') else {
            pos = rel + "tool_call".len();
            continue;
        };
        let body_end = p + close_rel + 1;
        p = body_end;
        skip_ws(text, &mut p);
        let Some(close_end) = gemma_delimiter_at(text, p) else {
            pos = rel + "tool_call".len();
            continue;
        };
        out.push(GemmaMatch {
            start: at,
            end: close_end,
            name,
            body: &text[body_start..body_end],
        });
        pos = close_end;
    }
    out
}

fn parse_gemma_tool_call(name: &str, body: &str) -> Option<ToolBlock> {
    let tool_name = name.trim().to_ascii_lowercase().replace('-', "_");
    let mut normalized = body
        .trim()
        .replace("<|\"|>", "\"")
        .replace("<|\"", "\"")
        .replace("\"|>", "\"");
    let params = if let Some(JsonValue::Object(entries)) = json::parse(&normalized) {
        JsonValue::Object(entries)
    } else {
        normalized = repair_unquoted_keys(&normalized);
        if let Some(JsonValue::Object(entries)) = json::parse(&normalized) {
            JsonValue::Object(entries)
        } else {
            JsonValue::Object(gemma_key_fallback(&normalized))
        }
    };
    function_call_to_tool_block(&tool_name, &dump_value(&params))
}

fn repair_unquoted_keys(body: &str) -> String {
    let bytes = body.as_bytes();
    let mut out = String::with_capacity(body.len() + 8);
    let mut p = 0;
    while p < bytes.len() {
        let byte = bytes[p];
        if byte == b'{' || byte == b',' {
            out.push(byte as char);
            p += 1;
            let saved = out.len();
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                out.push(bytes[p] as char);
                p += 1;
            }
            let key_start = p;
            while p < bytes.len() && (bytes[p].is_ascii_alphanumeric() || bytes[p] == b'_') {
                p += 1;
            }
            if p > key_start {
                let mut q = p;
                while q < bytes.len() && bytes[q].is_ascii_whitespace() {
                    q += 1;
                }
                if bytes.get(q) == Some(&b':') {
                    // Copy the key text itself: inserting only quotes used to
                    // produce `{"": value}`, so every unquoted-key call lost
                    // its arguments (e.g. Gemma `call:web_search{query: ...}`).
                    out.push('"');
                    out.push_str(&body[key_start..p]);
                    out.push('"');
                    out.push(':');
                    p = q + 1;
                    continue;
                }
            }
            out.truncate(saved);
        } else {
            let Some(ch) = body[p..].chars().next() else {
                break;
            };
            out.push(ch);
            p += ch.len_utf8();
        }
    }
    out
}

fn gemma_key_fallback(body: &str) -> Vec<(String, JsonValue)> {
    let mut entries = Vec::new();
    for part in body
        .trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(',')
    {
        let Some((key, value)) = part.split_once(':') else {
            continue;
        };
        let key = key.trim().trim_matches(|c| c == '"' || c == '\'');
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        if !key.is_empty() {
            entries.push((key.to_owned(), JsonValue::String(value.to_owned())));
        }
    }
    entries
}

// ---------------------------------------------------------------------------
// Pattern 4c: <function_model> wrapper.
// ---------------------------------------------------------------------------

fn parse_function_model_call(body: &str) -> Option<ToolBlock> {
    let name_at = ci_find(body, 0, "<function_call>")? + "<function_call>".len();
    let mut q = name_at;
    skip_ws(body, &mut q);
    let name_start = q;
    if !body
        .as_bytes()
        .get(q)
        .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        return None;
    }
    q += 1;
    while body
        .as_bytes()
        .get(q)
        .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        q += 1;
    }
    let tool_name = body[name_start..q]
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_");
    ci_find(body, q, "</function_call>")?;
    let params = ci_find(body, 0, "<parameters>")
        .and_then(|at| {
            let mut inner = at + "<parameters>".len();
            skip_ws(body, &mut inner);
            ci_find(body, inner, "</parameters>").map(|end| (inner, end))
        })
        .map_or_else(
            || "{}".to_owned(),
            |(start, end)| {
                let value = body[start..end].trim();
                if value.is_empty() {
                    "{}".to_owned()
                } else {
                    value.to_owned()
                }
            },
        );
    function_call_to_tool_block(&tool_name, &params)
}

// ---------------------------------------------------------------------------
// Pattern 4d: raw OpenAI tool-call JSON leaked as text.
// ---------------------------------------------------------------------------

fn looks_like_openai_blob(value: &JsonValue) -> bool {
    match value {
        JsonValue::Array(items) => !items.is_empty() && items.iter().all(looks_like_openai_blob),
        JsonValue::Object(_) => object_get(value, "function").is_some_and(|function| {
            object_get(function, "name")
                .and_then(JsonValue::as_str)
                .is_some()
        }),
        _ => false,
    }
}

fn raw_openai_to_block(value: &JsonValue) -> Option<ToolBlock> {
    if let JsonValue::Array(items) = value {
        return items.iter().find_map(raw_openai_to_block);
    }
    let function = object_get(value, "function")?;
    if !function.is_object() {
        return None;
    }
    let name = object_get(function, "name")
        .map(JsonValue::py_string)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if name.is_empty() {
        return None;
    }
    let tool_type = map_tool_name(&name);
    let raw_args = object_get(function, "arguments")
        .cloned()
        .unwrap_or(JsonValue::empty_object());
    let mut args = match raw_args {
        JsonValue::String(raw) => json::parse(&raw).unwrap_or_else(JsonValue::empty_object),
        other => other,
    };
    if !args.is_object() {
        args = JsonValue::empty_object();
    }
    if object_get(&args, "text").is_none()
        && let Some(tex) = object_get(&args, "tex").cloned()
    {
        push_json_object(
            match &mut args {
                JsonValue::Object(entries) => entries,
                _ => return None,
            },
            "text",
            tex,
        );
    }

    if tool_type.starts_with("mcp__") {
        let content = if object_entries(&args).is_empty() {
            "{}".to_owned()
        } else {
            dump_value(&args)
        };
        return Some(ToolBlock::new(tool_type, content));
    }
    if is_builtin_email_tool(&name) {
        let content = if object_entries(&args).is_empty() {
            "{}".to_owned()
        } else {
            dump_value(&args)
        };
        return Some(ToolBlock::new(format!("mcp__email__{name}"), content));
    }
    if !is_known_tool_type(tool_type) {
        return None;
    }
    let content = raw_openai_content(tool_type, &name, &args)?;
    Some(ToolBlock::new(tool_type, content))
}

fn raw_openai_content(tool_type: &str, name: &str, args: &JsonValue) -> Option<String> {
    let str_value = |key: &str| value_string(object_get(args, key));
    let content = match tool_type {
        "bash" => str_value("command"),
        "python" => str_value("code"),
        "web_search" => {
            let mut content = str_value("query");
            let queries = object_get(args, "queries");
            if content.is_empty()
                && let Some(JsonValue::Array(values)) = queries
                && let Some(first) = values.first()
            {
                content = first.py_string();
            } else if content.is_empty() && queries.is_some_and(JsonValue::truthy) {
                content = queries.map_or_else(String::new, JsonValue::py_string);
            }
            let time_filter = str_value("time_filter");
            if !content.is_empty()
                && matches!(time_filter.as_str(), "day" | "week" | "month" | "year")
            {
                let payload = JsonValue::Object(vec![
                    ("query".to_owned(), JsonValue::String(content)),
                    ("time_filter".to_owned(), JsonValue::String(time_filter)),
                ]);
                dump_value(&payload)
            } else {
                content
            }
        }
        "web_fetch" => {
            let url = object_get(args, "url").filter(|v| v.truthy());
            let domain = object_get(args, "domain").filter(|v| v.truthy());
            url.or(domain)
                .map_or_else(String::new, JsonValue::py_string)
        }
        "read_file" => {
            if object_get(args, "offset").is_some_and(JsonValue::truthy)
                || object_get(args, "limit").is_some_and(JsonValue::truthy)
            {
                dump_value(args)
            } else {
                str_value("path")
            }
        }
        "grep" | "glob" | "ls" | "edit_file" => dump_value(args),
        "write_file" => {
            return function_call_to_tool_block(name, &dump_value(args)).map(|b| b.content);
        }
        "create_document" => {
            let mut parts = vec![value_string(
                object_get(args, "title")
                    .filter(|v| v.truthy())
                    .or(Some(&JsonValue::String("Untitled".to_owned())))
                    .cloned()
                    .as_ref(),
            )];
            if let Some(language) = object_get(args, "language") {
                parts.push(language.py_string());
            }
            parts.push(str_value("content"));
            parts.join("\n")
        }
        "update_document" => str_value("content"),
        "edit_document" | "suggest_document" => edit_document_content(tool_type, args),
        "search_chats" => str_value("query"),
        "chat_with_model" => format!("{}\n{}", str_value("model"), str_value("message")),
        "create_session" => {
            let name_value = object_get(args, "name")
                .filter(|v| v.truthy())
                .map_or_else(|| "Untitled".to_owned(), JsonValue::py_string);
            format!("{name_value}\n{}", str_value("model"))
        }
        "list_sessions" | "list_models" => str_value("filter"),
        "send_to_session" => format!("{}\n{}", str_value("session_id"), str_value("message")),
        "pipeline" => dump_value(&JsonValue::Object(vec![(
            "steps".to_owned(),
            object_get(args, "steps")
                .filter(|v| v.truthy())
                .cloned()
                .unwrap_or_else(|| JsonValue::Array(Vec::new())),
        )])),
        "manage_session" => manage_session_content(args),
        "manage_memory" => manage_memory_content(args),
        "ui_control" => ui_control_content(args),
        "get_workspace" => String::new(),
        _ => {
            if object_entries(args).is_empty() {
                String::new()
            } else {
                dump_value(args)
            }
        }
    };
    Some(content)
}

fn edit_document_content(tool_type: &str, args: &JsonValue) -> String {
    let marker = if tool_type == "suggest_document" {
        "SUGGEST"
    } else {
        "REPLACE"
    };
    let list_key = if tool_type == "suggest_document" {
        "suggestions"
    } else {
        "edits"
    };
    let edits = object_get(args, list_key).and_then(JsonValue::as_array);
    let mut blocks = Vec::new();
    if let Some(edits) = edits {
        for edit in edits.iter().filter(|edit| edit.is_object()) {
            let mut block = format!(
                "<<<FIND>>>\n{}\n<<<{marker}>>>\n{}",
                value_string(object_get(edit, "find")),
                value_string(object_get(edit, "replace"))
            );
            if tool_type == "suggest_document" {
                let _ = write!(
                    block,
                    "\n<<<REASON>>>\n{}",
                    value_string(object_get(edit, "reason"))
                );
            }
            block.push_str("\n<<<END>>>");
            blocks.push(block);
        }
    }
    blocks.join("\n")
}

fn manage_session_content(args: &JsonValue) -> String {
    let action = value_string(object_get(args, "action"));
    if action == "list" {
        let keyword = value_string(object_get(args, "keyword").filter(|v| v.truthy()))
            + &value_string(object_get(args, "value").filter(|v| v.truthy()));
        if keyword.is_empty() || keyword.eq_ignore_ascii_case("current") {
            "list".to_owned()
        } else {
            format!("list\n{keyword}")
        }
    } else {
        let mut content = format!(
            "{action}\n{}",
            value_string(
                object_get(args, "session_id")
                    .filter(|v| v.truthy())
                    .or(Some(&JsonValue::String("current".to_owned())))
                    .cloned()
                    .as_ref()
            )
        );
        if let Some(value) = object_get(args, "value").filter(|v| v.truthy()) {
            let _ = write!(content, "\n{}", value.py_string());
        }
        content
    }
}

fn manage_memory_content(args: &JsonValue) -> String {
    let action = value_string(object_get(args, "action"));
    match action.as_str() {
        "add" => {
            let mut content = format!("add\n{}", value_string(object_get(args, "text")));
            if let Some(category) = object_get(args, "category").filter(|v| v.truthy()) {
                let _ = write!(content, "\n{}", category.py_string());
            }
            content
        }
        "edit" => format!(
            "edit\n{}\n{}",
            value_string(object_get(args, "memory_id")),
            value_string(object_get(args, "text"))
        ),
        "delete" => format!("delete\n{}", value_string(object_get(args, "memory_id"))),
        "search" => format!("search\n{}", value_string(object_get(args, "text"))),
        "list" => {
            if let Some(category) = object_get(args, "category").filter(|v| v.truthy()) {
                format!("list\n{}", category.py_string())
            } else {
                "list".to_owned()
            }
        }
        _ => action,
    }
}

fn ui_control_content(args: &JsonValue) -> String {
    let action = value_string(object_get(args, "action"));
    let name_arg = value_string(object_get(args, "name"));
    let value = value_string(object_get(args, "value"));
    match action.as_str() {
        "open_panel" => {
            let target = if name_arg.is_empty() { value } else { name_arg };
            format!("open_panel {target}")
        }
        "toggle" => format!("toggle {name_arg} {value}"),
        _ => action,
    }
}

fn parse_raw_openai_tool_call_json(text: &str) -> Option<ToolBlock> {
    if !text.contains("\"function\"") {
        return None;
    }
    let mut pos = 0;
    while let Some(rel) = text[pos..].find(['[', '{']) {
        let start = pos + rel;
        if let Some((value, _)) = raw_decode(text, start)
            && let Some(block) = raw_openai_to_block(&value)
        {
            return Some(block);
        }
        pos = start + 1;
    }
    None
}

fn strip_raw_openai_tool_call_json(text: &str) -> String {
    if !text.contains("\"function\"") {
        return text.to_owned();
    }
    let mut pieces: Vec<&str> = Vec::new();
    let mut pos = 0;
    let mut changed = false;
    let mut search = 0;
    while let Some(rel) = text[search..].find(['[', '{']) {
        let start = search + rel;
        search = start + 1;
        if start < pos {
            continue;
        }
        let Some((value, end)) = raw_decode(text, start) else {
            continue;
        };
        if !looks_like_openai_blob(&value) {
            continue;
        }
        pieces.push(&text[pos..start]);
        pos = end;
        changed = true;
        while pos < text.len() && matches!(text.as_bytes()[pos], b' ' | b'\t' | b'\r' | b'\n') {
            pos += 1;
        }
        if text.as_bytes().get(pos) == Some(&b']') {
            pos += 1;
        }
    }
    if !changed {
        return text.to_owned();
    }
    pieces.push(&text[pos..]);
    pieces.concat()
}

// ---------------------------------------------------------------------------
// Pattern 6: prose + bare web_search JSON.
// ---------------------------------------------------------------------------

fn coerce_web_query(value: Option<&JsonValue>) -> Option<String> {
    match value {
        Some(JsonValue::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(JsonValue::Array(items)) => items.iter().find_map(|item| {
            item.as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        }),
        _ => None,
    }
}

fn raw_web_json_to_block(payload: &JsonValue) -> Option<ToolBlock> {
    if !payload.is_object() {
        return None;
    }
    let entries = object_entries(payload);
    if entries
        .iter()
        .any(|(key, _)| !RAW_WEB_ALLOWED_KEYS.contains(&key.as_str()))
    {
        return None;
    }
    let query = coerce_web_query(object_get(payload, "query"))
        .or_else(|| coerce_web_query(object_get(payload, "queries")))?;
    let mut content: Vec<(String, JsonValue)> =
        vec![("query".to_owned(), JsonValue::String(query.clone()))];
    for key in ["time_filter", "freshness"] {
        if let Some(value) = object_get(payload, key)
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            && matches!(value.as_str(), "day" | "week" | "month" | "year")
        {
            push_json_object(&mut content, key, JsonValue::String(value));
        }
    }
    if let Some(max_pages) = object_get(payload, "max_pages").and_then(as_i64)
        && (1..=10).contains(&max_pages)
    {
        push_json_object(
            &mut content,
            "max_pages",
            JsonValue::Number(max_pages.to_string()),
        );
    }
    if content.len() == 1 {
        Some(ToolBlock::new("web_search", query))
    } else {
        Some(ToolBlock::new("web_search", dump_object(&content)))
    }
}

fn raw_web_json_lookup(text: &str) -> Option<(ToolBlock, (usize, usize))> {
    let mut pos = 0;
    while let Some(rel) = ci_find(text, pos, "web_") {
        let mention_start = pos + rel;
        let mut word_end = mention_start;
        let bytes = text.as_bytes();
        while bytes
            .get(word_end)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            word_end += 1;
        }
        let word = &text[mention_start..word_end];
        if RAW_WEB_NAMES
            .iter()
            .any(|name| name.eq_ignore_ascii_case(word))
        {
            let before = text[..mention_start].chars().next_back();
            let after = text[word_end..].chars().next();
            if !before.is_some_and(is_word_char) && !after.is_some_and(is_word_char) {
                let search_end = (word_end + 1200).min(text.len());
                let mut brace_search = word_end;
                while let Some(brace_rel) = text[brace_search..search_end].find('{') {
                    let start = brace_search + brace_rel;
                    if let Some((value, end)) = raw_decode(text, start)
                        && let Some(block) = raw_web_json_to_block(&value)
                    {
                        return Some((block, (start, end)));
                    }
                    brace_search = start + 1;
                }
            }
        }
        pos = if word_end > mention_start {
            word_end
        } else {
            mention_start + 1
        };
    }
    None
}

// ---------------------------------------------------------------------------
// Pattern 7: plain `ui_control open_panel <panel>` line.
// ---------------------------------------------------------------------------

fn plain_ui_at(line: &str) -> Option<(usize, usize, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut p = 0;
    let bytes = trimmed.as_bytes();
    while p < 3 && bytes.get(p) == Some(&b'`') {
        p += 1;
    }
    if ci_find(trimmed, p, "ui_control") != Some(p) {
        return None;
    }
    p += "ui_control".len();
    if !skip_required_ws(trimmed, &mut p) {
        return None;
    }
    if !consume_ci(trimmed, &mut p, "open_panel") {
        return None;
    }
    if !skip_required_ws(trimmed, &mut p) {
        return None;
    }
    let panel_start = p;
    while bytes.get(p).is_some_and(u8::is_ascii_alphabetic) {
        p += 1;
    }
    let panel = &trimmed[panel_start..p];
    if panel.is_empty()
        || !UI_PANELS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(panel))
    {
        return None;
    }
    skip_ws(trimmed, &mut p);
    while bytes.get(p) == Some(&b'`') {
        p += 1;
    }
    if p != trimmed.len() {
        return None;
    }
    let offset = line.find(trimmed).unwrap_or(0);
    Some((offset, offset + trimmed.len(), panel.to_ascii_lowercase()))
}

fn plain_ui_block(text: &str) -> Option<(ToolBlock, (usize, usize))> {
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if let Some((start, end, panel)) = plain_ui_at(line) {
            let absolute = (offset + start, offset + end);
            return Some((
                ToolBlock::new("ui_control", format!("open_panel {panel}")),
                absolute,
            ));
        }
        offset += line.len();
    }
    None
}

// ---------------------------------------------------------------------------
// Qwen marker scrubbing.
// ---------------------------------------------------------------------------

fn strip_qwen_role_markers(text: &str) -> String {
    const ROLES: &[&str] = &["assistant", "assistan", "user", "system", "tool"];
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(rel) = ci_find(text, pos, "<") {
        let at = rel;
        let mut p = at + 1;
        let slash = text.as_bytes().get(p) == Some(&b'/');
        if slash {
            p += 1;
        }
        if text.as_bytes().get(p) != Some(&b'|') {
            out.push_str(&text[pos..=at]);
            pos = at + 1;
            continue;
        }
        p += 1;
        let mut matched = false;
        for role in ROLES {
            if consume_ci(text, &mut p, role) {
                matched = true;
                break;
            }
        }
        if !matched && slash && consume_ci(text, &mut p, "end") {
            matched = true;
        }
        if matched && text.as_bytes().get(p) == Some(&b'|') {
            p += 1;
            if text.as_bytes().get(p) == Some(&b'>') {
                p += 1;
            }
            out.push_str(&text[pos..at]);
            pos = p;
        } else {
            out.push_str(&text[pos..=at]);
            pos = at + 1;
        }
    }
    out.push_str(&text[pos..]);
    out
}

fn strip_qwen_bare_markers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < text.len() {
        let Some(ch) = text[pos..].chars().next() else {
            break;
        };
        let at_boundary = pos == 0 || matches!(ch, '\t' | '\r' | '\n' | ' ');
        if at_boundary {
            let mut p = pos;
            if matches!(ch, '\t' | '\r' | '\n' | ' ') {
                p += ch.len_utf8();
            }
            if let Some(end) = match_bare_end_marker(text, p) {
                out.push_str(&text[pos..pos]);
                if pos > 0 && matches!(ch, '\t' | '\r' | '\n' | ' ') {
                    // leading whitespace char is part of the match
                }
                pos = end;
                out.push(' ');
                continue;
            }
            if let Some(end) = match_bare_assistant_marker(text, pos) {
                pos = end;
                out.push(' ');
                continue;
            }
        }
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

fn match_bare_end_marker(text: &str, p: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut q = p;
    if bytes.get(q) == Some(&b'/') {
        q += 1;
    }
    // Python's marker requires at least one pipe: `|end|`, `|end`, `end|`
    // (and `/|end|`). A lone `end` in prose must never be stripped.
    let leading_pipe = bytes.get(q) == Some(&b'|');
    if leading_pipe {
        q += 1;
    }
    if !text[q..].starts_with("end") {
        return None;
    }
    q += 3;
    let trailing_pipe = bytes.get(q) == Some(&b'|');
    if trailing_pipe {
        q += 1;
    }
    if !leading_pipe && !trailing_pipe {
        return None;
    }
    if matches!(bytes.get(q), None | Some(b' ' | b'\t' | b'\r' | b'\n')) {
        Some(q)
    } else {
        None
    }
}

fn match_bare_assistant_marker(text: &str, p: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if p > 0 && !matches!(bytes[p - 1], b'\r' | b'\n') {
        return None;
    }
    let mut q = p;
    while matches!(bytes.get(q), Some(b' ' | b'\t')) {
        q += 1;
    }
    if consume_ci(text, &mut q, "assistant") || consume_ci(text, &mut q, "assistan") {
        while matches!(bytes.get(q), Some(b' ' | b'\t')) {
            q += 1;
        }
        if matches!(bytes.get(q), None | Some(b'\r' | b'\n')) {
            return Some(q);
        }
    }
    None
}

fn collapse_newlines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut newlines = 0;
    for ch in text.chars() {
        if ch == '\n' {
            newlines += 1;
            if newlines <= 2 {
                out.push(ch);
            }
        } else {
            newlines = 0;
            out.push(ch);
        }
    }
    out
}

fn strip_bare_invoke(text: &str) -> String {
    let lowered = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    loop {
        let Some(rel) = lowered[pos..].find("<invoke") else {
            out.push_str(&text[pos..]);
            break;
        };
        let start = pos + rel;
        let Some(tag_end_rel) = text[start..].find('>') else {
            out.push_str(&text[pos..]);
            break;
        };
        let tag_end = start + tag_end_rel;
        let Some(close_rel) = lowered[tag_end + 1..].find("</invoke>") else {
            out.push_str(&text[pos..]);
            break;
        };
        let close = tag_end + 1 + close_rel;
        out.push_str(&text[pos..start]);
        pos = close + "</invoke>".len();
    }
    out
}

// ---------------------------------------------------------------------------
// Public API.
// ---------------------------------------------------------------------------

/// Pattern 3 of [`parse_tool_blocks`]: `StepFun` tokens first (a hit ends the
/// scan), then wrapped XML calls, unclosed wrappers and bare `<invoke>`.
/// Returns `true` when `StepFun` produced blocks and the caller must stop.
fn parse_xml_patterns(text: &str, blocks: &mut Vec<ToolBlock>) -> bool {
    for (name, body) in iter_stepfun(text) {
        if let Some(block) = parse_stepfun_tool_call(&name, &body) {
            blocks.push(block);
        }
    }
    if !blocks.is_empty() {
        return true;
    }
    let mut json_body_seen = false;
    for (_, start, end, _) in iter_delimited(text, open_xml_tool_call, close_xml_tool_call) {
        let body = &text[start..end];
        if looks_like_json_body(body) {
            json_body_seen = true;
            if let Some(block) = parse_json_tool_call_body(body) {
                blocks.push(block);
            }
            continue;
        }
        for (name, inner) in iter_xml_invoke(body) {
            if let Some(block) = parse_xml_invoke(&name, inner) {
                blocks.push(block);
            }
        }
        if blocks.is_empty() {
            for (name, inner) in iter_xml_direct(body) {
                if let Some(block) = parse_xml_direct_tool(&name, inner) {
                    blocks.push(block);
                }
            }
        }
    }
    if blocks.is_empty() {
        for (_, inner_start) in xml_tool_call_openers(text) {
            let body = &text[inner_start..];
            if looks_like_json_body(body) {
                json_body_seen = true;
                if let Some(block) = parse_json_tool_call_body(body) {
                    blocks.push(block);
                }
                break;
            }
            for (name, inner) in iter_xml_invoke(body) {
                if let Some(block) = parse_xml_invoke(&name, inner) {
                    blocks.push(block);
                }
            }
            if !blocks.is_empty() {
                break;
            }
            for (name, inner) in iter_xml_direct(body) {
                if let Some(block) = parse_xml_direct_tool(&name, inner) {
                    blocks.push(block);
                }
            }
        }
    }
    if blocks.is_empty() && !json_body_seen {
        for (name, body) in iter_xml_invoke(text) {
            if let Some(block) = parse_xml_invoke(&name, body) {
                blocks.push(block);
            }
        }
    }
    false
}

/// Extract executable tool calls from assistant text.
///
/// Mirrors `parse_tool_blocks(..., skip_fenced)`: when `skip_fenced` is true the
/// fenced-code pattern is gated but the explicit markup patterns stay active.
#[must_use]
pub fn parse_tool_blocks(text: &str, skip_fenced: bool) -> Vec<ToolBlock> {
    let normalized = normalize_dsml(text);
    let text = normalized.as_ref();
    let mut blocks = Vec::new();

    if !skip_fenced {
        for fence in iter_fences(text) {
            let Some((tag, content)) = fenced_call(&fence) else {
                continue;
            };
            if content.is_empty() {
                if is_builtin_email_tool(&tag) {
                    blocks.push(ToolBlock::new(tag, ""));
                }
                continue;
            }
            if content.contains("<invoke") {
                for (name, body) in iter_xml_invoke(&content) {
                    if let Some(block) = parse_xml_invoke(&name, body) {
                        blocks.push(block);
                    }
                }
                continue;
            }
            if (tag == "python" || tag == "bash")
                && let Some(block) = parse_misfenced_web_lookup(&content)
                    .or_else(|| parse_misfenced_read_file_lookup(&content, tag == "bash"))
            {
                blocks.push(block);
                continue;
            }
            blocks.push(ToolBlock::new(tag, content));
        }
    }

    if blocks.is_empty() {
        for (_, start, end, _) in iter_delimited(
            text,
            |t, from| find_ci_open(t, from, "[TOOL_CALL]", "{"),
            |t, from| find_ci_close(t, from, "}", "[/TOOL_CALL]"),
        ) {
            if let Some(block) = parse_tool_call_block(&text[start..end]) {
                blocks.push(block);
            }
        }
    }

    // Pattern 3: StepFun tokens, wrapped/bare XML calls and bare <invoke>.
    // A StepFun hit is terminal in the Python ordering.
    if blocks.is_empty() && parse_xml_patterns(text, &mut blocks) {
        return blocks;
    }

    if blocks.is_empty() {
        for (_, start, end, _) in iter_delimited(
            text,
            |t, from| find_ci_open(t, from, "<tool_code>", "{"),
            |t, from| find_ci_close(t, from, "}", "</tool_code>"),
        ) {
            if let Some(block) = parse_tool_code_block(&text[start..end]) {
                blocks.push(block);
            }
        }
    }

    if blocks.is_empty() {
        for gemma in iter_gemma(text) {
            if let Some(block) = parse_gemma_tool_call(gemma.name, gemma.body) {
                blocks.push(block);
            }
        }
    }

    if blocks.is_empty() {
        for (_, start, end, _) in iter_delimited(
            text,
            |t, from| find_ci_open(t, from, "<function_model>", ""),
            |t, from| find_ci_close(t, from, "", "</function_model>"),
        ) {
            if let Some(block) = parse_function_model_call(&text[start..end]) {
                blocks.push(block);
            }
        }
    }

    if blocks.is_empty()
        && let Some(block) = parse_raw_openai_tool_call_json(text)
    {
        blocks.push(block);
    }

    if blocks.is_empty()
        && !skip_fenced
        && let Some((block, _)) = raw_web_json_lookup(text)
    {
        blocks.push(block);
    }

    if blocks.is_empty()
        && let Some((block, _)) = plain_ui_block(text)
    {
        blocks.push(block);
    }

    blocks
}

fn parse_tool_call_block(raw: &str) -> Option<ToolBlock> {
    let tool = find_ci_find(raw, 0, "tool");
    let (tool_name, tool_end) = tool?;
    let mapped = map_or_known(&tool_name)?;

    let content = quoted_value_after(raw, "--command")
        .or_else(|| quoted_value_after(raw, "command"))
        .or_else(|| args_brace_content(raw))
        .or_else(|| {
            for key in ["query", "path", "code", "content", "text", "file"] {
                if let Some(value) = quoted_value_after(raw, key) {
                    return Some(value);
                }
            }
            None
        })
        .or_else(|| {
            let mut rest = raw[tool_end..].trim().trim_start_matches([',', ';']).trim();
            rest = rest.trim_matches(|ch| matches!(ch, '{' | '}' | ' ' | '\t' | '\n' | '\'' | '"'));
            (!rest.is_empty()).then(|| rest.to_owned())
        })?;
    (!content.is_empty()).then(|| ToolBlock::new(mapped, content.trim().to_owned()))
}

/// Locate `tool\s*(?:=>|:|=)\s*["']?(\w+)["']?` and return (name, end).
fn find_ci_find(raw: &str, from: usize, _key: &str) -> Option<(String, usize)> {
    let mut pos = from;
    while let Some(at) = ci_find(raw, pos, "tool") {
        let mut p = at + 4;
        skip_ws(raw, &mut p);
        if !matches!(raw[p..].chars().next(), Some('=' | ':')) {
            pos = at + 4;
            continue;
        }
        if raw[p..].starts_with("=>") {
            p += 2;
        } else {
            p += 1;
        }
        skip_ws(raw, &mut p);
        if matches!(raw.as_bytes().get(p), Some(b'\'' | b'"')) {
            p += 1;
        }
        let name_start = p;
        while raw
            .as_bytes()
            .get(p)
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        {
            p += 1;
        }
        if p > name_start {
            return Some((raw[name_start..p].to_ascii_lowercase(), p));
        }
        pos = at + 4;
    }
    None
}

fn quoted_value_after(raw: &str, key: &str) -> Option<String> {
    let mut pos = 0;
    while let Some(at) = ci_find(raw, pos, key) {
        let mut p = at + key.len();
        skip_ws(raw, &mut p);
        if key != "--command" && matches!(raw[p..].chars().next(), Some('=' | ':')) {
            if raw[p..].starts_with("=>") {
                p += 2;
            } else {
                p += 1;
            }
            skip_ws(raw, &mut p);
        }
        if matches!(raw.as_bytes().get(p), Some(b'\'' | b'"')) {
            let quote = raw.as_bytes()[p];
            p += 1;
            if let Some(end_rel) = raw[p..].find(quote as char) {
                let value = &raw[p..p + end_rel];
                if !value.is_empty() {
                    return Some(value.to_owned());
                }
            }
        }
        pos = at + key.len();
    }
    None
}

fn args_brace_content(raw: &str) -> Option<String> {
    let mut p = 0;
    while let Some(at) = ci_find(raw, p, "args") {
        let mut q = at + 4;
        skip_ws(raw, &mut q);
        if matches!(raw[q..].chars().next(), Some('=' | ':')) {
            if raw[q..].starts_with("=>") {
                q += 2;
            } else {
                q += 1;
            }
            skip_ws(raw, &mut q);
            if raw.as_bytes().get(q) == Some(&b'{') {
                q += 1;
                let close = raw.rfind('}')?;
                if close >= q {
                    let mut inner = raw[q..close].trim();
                    inner = trim_flag_prefix(inner);
                    inner = inner.trim_matches(|c| c == '\'' || c == '"');
                    if !inner.is_empty() {
                        return Some(inner.to_owned());
                    }
                }
            }
        }
        p = at + 4;
    }
    None
}

fn trim_flag_prefix(inner: &str) -> &str {
    let mut p = 0;
    if inner.starts_with('-') {
        p += 1;
        if inner.starts_with("--") {
            p += 1;
        }
    }
    let start = p;
    while inner
        .as_bytes()
        .get(p)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        p += 1;
    }
    if p > start && inner.as_bytes().get(p).is_some_and(u8::is_ascii_whitespace) {
        inner[p..].trim_start()
    } else {
        inner
    }
}

/// Skip a tag's optional `\w+:` namespace prefix. The prefix is only consumed
/// when a colon actually follows it; without one the local name starts where
/// the scan began (`<(?:[\w]+:)?(?:tool_call|function_call)>` in Python).
fn skip_xml_namespace(text: &str, p: usize) -> usize {
    let bytes = text.as_bytes();
    let mut at = p;
    while bytes
        .get(at)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        at += 1;
    }
    if at > p && bytes.get(at) == Some(&b':') {
        at + 1
    } else {
        p
    }
}

fn open_xml_tool_call(text: &str, from: usize) -> Option<(usize, usize)> {
    let mut pos = from;
    loop {
        let at = ci_find(text, pos, "<")?;
        let mut p = skip_xml_namespace(text, at + 1);
        let word =
            if consume_ci(text, &mut p, "tool_call") || consume_ci(text, &mut p, "function_call") {
                p
            } else {
                pos = at + 1;
                continue;
            };
        if text.as_bytes().get(word) != Some(&b'>') {
            pos = at + 1;
            continue;
        }
        let mut inner = word + 1;
        skip_ws(text, &mut inner);
        return Some((at, inner));
    }
}

fn close_xml_tool_call(text: &str, from: usize) -> Option<(usize, usize)> {
    let mut pos = from;
    while let Some(at) = ci_find(text, pos, "</") {
        let mut p = skip_xml_namespace(text, at + 2);
        let matched =
            if consume_ci(text, &mut p, "tool_call") || consume_ci(text, &mut p, "function_call") {
                p
            } else {
                pos = at + 2;
                continue;
            };
        if text.as_bytes().get(matched) == Some(&b'>') {
            return Some((at, matched + 1));
        }
        pos = at + 2;
    }
    None
}

/// Every `<tool_call>`/`<function_call>` opener with no reachable closer, as
/// `(opener_start, content_start)` pairs. Python's `_XML_OPEN_TOOL_CALL_RE`
/// captures the content after the opener; callers must use the second field
/// when parsing a body and the first when removing the leaked markup.
fn xml_tool_call_openers(text: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some((at, inner)) = open_xml_tool_call(text, pos) {
        out.push((at, inner));
        pos = inner;
    }
    out
}

fn iter_xml_direct(text: &str) -> Vec<(String, &str)> {
    iter_backref_blocks_ci(text)
}

/// Remove executable tool blocks for clean display. `skip_fenced` must match
/// the value passed to [`parse_tool_blocks`] for the same response.
#[must_use]
pub fn strip_tool_blocks(text: &str, skip_fenced: bool) -> String {
    let normalized = normalize_dsml(text);
    let mut cleaned = if skip_fenced {
        normalized.into_owned()
    } else {
        let mut out = String::with_capacity(normalized.len());
        let mut pos = 0;
        for fence in iter_fences(&normalized) {
            if fenced_call(&fence).is_some() {
                out.push_str(&normalized[pos..fence.start]);
                pos = fence.end;
            }
        }
        out.push_str(&normalized[pos..]);
        out
    };

    cleaned = strip_delimited(
        &cleaned,
        |t, from| find_ci_open(t, from, "[TOOL_CALL]", "{"),
        |t, from| find_ci_close(t, from, "}", "[/TOOL_CALL]"),
    );
    cleaned = strip_stepfun_markup(&cleaned);
    cleaned = strip_delimited(&cleaned, open_xml_tool_call, close_xml_tool_call);
    if let Some((at, _)) = xml_tool_call_openers(&cleaned).first() {
        cleaned.truncate(*at);
    }
    cleaned = strip_delimited(
        &cleaned,
        |t, from| find_ci_open(t, from, "<tool_code>", "{"),
        |t, from| find_ci_close(t, from, "}", "</tool_code>"),
    );
    let ranges: Vec<(usize, usize)> = iter_gemma(&cleaned)
        .iter()
        .map(|m| (m.start, m.end))
        .collect();
    cleaned = remove_ranges(&cleaned, ranges);
    cleaned = strip_delimited(
        &cleaned,
        |t, from| find_ci_open(t, from, "<function_model>", ""),
        |t, from| find_ci_close(t, from, "", "</function_model>"),
    );
    cleaned = strip_raw_openai_tool_call_json(&cleaned);
    cleaned = strip_qwen_role_markers(&cleaned);
    cleaned = strip_qwen_bare_markers(&cleaned);
    if !skip_fenced && let Some((_, (start, end))) = raw_web_json_lookup(&cleaned) {
        cleaned.replace_range(start..end, "");
    }
    if let Some((_, (start, end))) = plain_ui_block(&cleaned) {
        cleaned.replace_range(start..end, "");
    }
    cleaned = strip_bare_invoke(&cleaned);
    collapse_newlines(&cleaned).trim().to_owned()
}

// ---------------------------------------------------------------------------
// Tests. Expected values are literals taken from src/tool_parsing.py and its
// Python suites (test_redos_xml_tool_parsers.py, test_tool_parsing_hermes_json.py,
// test_misfenced_read_file_tool_call.py, test_gemma_tool_call_parsing.py,
// test_function_model_tool_call.py, test_web_search_raw_json_tool_call.py,
// test_unknown_tool_calls.py, test_tool_parsing_bare_end_marker.py).
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{
        fmt::Write as _,
        time::{Duration, Instant},
    };

    use {
        super::{parse_tool_blocks, strip_tool_blocks},
        crate::schemas::ToolBlock,
    };

    /// One canonical input per ordered pattern, with the exact `(tool, content)`
    /// the Python `parse_tool_blocks` returns for it.
    const SINGLE_CASES: &[(&str, &str, &str)] = &[
        // 2: [TOOL_CALL] with `args => { ... }` (shell alias -> bash).
        (
            "[TOOL_CALL]{tool => \"shell\", args => {--command \"ls\"}}[/TOOL_CALL]",
            "bash",
            "ls",
        ),
        // 3: XML wrapper + invoke/parameter.
        (
            "<tool_call><invoke name=\"bash\"><parameter name=\"command\">ls -la</parameter></invoke></tool_call>",
            "bash",
            "ls -la",
        ),
        // 3: XML direct tag.
        (
            "<tool_call><web_search>weather today</web_search></tool_call>",
            "web_search",
            "weather today",
        ),
        // 3: backreference closer is case-insensitive.
        (
            "<tool_call><Web_Search>q</WEB_SEARCH></tool_call>",
            "web_search",
            "q",
        ),
        // 3b: StepFun native tokens.
        (
            "<｜tool▁call▁begin｜>bash<｜tool▁sep｜>{\"command\":\"echo hi\"}<｜tool▁call▁end｜>",
            "bash",
            "echo hi",
        ),
        // 3c: DeepSeek DSML markup, normalized to <invoke>.
        (
            "<｜｜DSML｜｜tool_calls><｜｜DSML｜｜invoke name=\"web_search\"><｜｜DSML｜｜parameter name=\"query\" string=\"true\">rust traits</｜｜DSML｜｜parameter></｜｜DSML｜｜invoke></｜｜DSML｜｜tool_calls>",
            "web_search",
            "rust traits",
        ),
        // 4: <tool_code> with XML param.
        (
            "<tool_code>{tool => 'bash', args => '<command>ls -la</command>'}</tool_code>",
            "bash",
            "ls -la",
        ),
        // 4b: Gemma call, JSON args.
        (
            "<|tool_call|>call:web_search{\"query\":\"hello world\"}<|tool_call|>",
            "web_search",
            "hello world",
        ),
        // 4b: Gemma call, unquoted args.
        (
            "<|tool_call|>call:web_search{query: \"hello world\"}<|tool_call|>",
            "web_search",
            "hello world",
        ),
        // 4b: Gemma normalizes a hyphenated tool name.
        (
            "<|tool_call|>call:read-file{\"path\":\"README.md\"}<|tool_call|>",
            "read_file",
            "README.md",
        ),
        // 4c: <function_model> wrapper.
        (
            "<function_model>\n<function_call>web_search</function_call>\n<parameters>{\"query\": \"Sweden news today July 2026\"}</parameters>\n</function_model>",
            "web_search",
            "Sweden news today July 2026",
        ),
        // 4d: leaked raw OpenAI JSON (manage_memory "add" -> "add\nx").
        (
            "{\"function\":{\"arguments\":\"{\\\"action\\\":\\\"add\\\",\\\"text\\\":\\\"x\\\"}\",\"name\":\"manage_memory\"},\"id\":\"call_memory_add1\",\"type\":\"function\"}",
            "manage_memory",
            "add\nx",
        ),
        // 6: bare web JSON after a web_search phrase; time_filter makes the
        // Python content a JSON payload with insertion-ordered keys.
        (
            "Need to do web_search for best chocolate chip cookies. Use web_search function.\n\n{\"query\":\"best chocolate chip cookie recipe\",\"time_filter\":\"week\"}",
            "web_search",
            "{\"query\": \"best chocolate chip cookie recipe\", \"time_filter\": \"week\"}",
        ),
        // 7: plain UI line.
        (
            "ui_control open_panel notes",
            "ui_control",
            "open_panel notes",
        ),
    ];

    #[test]
    fn ordered_patterns_match_python_literals() {
        for (input, tool, content) in SINGLE_CASES {
            assert_eq!(
                parse_tool_blocks(input, false),
                vec![ToolBlock::new(*tool, *content)],
                "input: {input}"
            );
        }
    }

    #[test]
    fn fence_parse_and_strip_agree() {
        let fenced = "```bash\nread_file \"notes/todo.md\"\n```";
        assert_eq!(
            parse_tool_blocks(fenced, false),
            vec![ToolBlock::new("read_file", "notes/todo.md")]
        );
        // The native-parser gate disables Pattern 1 in both directions.
        assert_eq!(parse_tool_blocks(fenced, true).len(), 0);
        assert_eq!(strip_tool_blocks(fenced, true), fenced);

        let around = "Opening file:\n```bash\nread_file \"notes/todo.md\"\n```\nDone.";
        assert_eq!(strip_tool_blocks(around, false), "Opening file:\n\nDone.");

        // A fence whose body is <invoke> markup executes the invoke, not code.
        let wrapped = "```python\n<invoke name=\"bash\"><parameter name=\"command\">whoami</parameter></invoke>\n```";
        assert_eq!(
            parse_tool_blocks(wrapped, false),
            vec![ToolBlock::new("bash", "whoami")]
        );
        assert_eq!(strip_tool_blocks(wrapped, false), "");
    }

    #[test]
    fn malformed_and_nested_fences_stay_inert() {
        // Info-string metadata after a code fence is not inline JSON args.
        let metadata = "```python id=\"abc\"\nprint(\"hello\")\n```";
        assert_eq!(parse_tool_blocks(metadata, false).len(), 0);
        assert_eq!(strip_tool_blocks(metadata, false), metadata);

        // A longer tag must not prefix-match a tool fence.
        let longer = "```python3\nprint(1)\n```";
        assert_eq!(parse_tool_blocks(longer, false).len(), 0);
        assert_eq!(strip_tool_blocks(longer, false), longer);

        // Non-JSON inline args keep the fence inert.
        let bad = "```web_search {not json}\nfoo\n```";
        assert_eq!(parse_tool_blocks(bad, false).len(), 0);
        assert_eq!(strip_tool_blocks(bad, false), bad);

        // Empty fence for a no-arg built-in email tool still dispatches.
        assert_eq!(
            parse_tool_blocks("```list_email_accounts```", false),
            vec![ToolBlock::new("list_email_accounts", "")]
        );

        // Two sequential fences both execute.
        assert_eq!(
            parse_tool_blocks("```bash\necho one\n```\n```bash\necho two\n```", false),
            vec![
                ToolBlock::new("bash", "echo one"),
                ToolBlock::new("bash", "echo two")
            ]
        );
    }

    #[test]
    fn xml_multi_block_and_multi_param_cases() {
        let multi_param = "<tool_call><invoke name=\"web_search\"><parameter name=\"query\">rust traits</parameter><parameter name=\"time_filter\">week</parameter></invoke></tool_call>";
        assert_eq!(
            parse_tool_blocks(multi_param, false),
            vec![ToolBlock::new(
                "web_search",
                "{\"query\": \"rust traits\", \"time_filter\": \"week\"}"
            )]
        );

        let siblings = "<tool_call><web_search>weather</web_search><read_file>notes.txt</read_file></tool_call>";
        assert_eq!(
            parse_tool_blocks(siblings, false),
            vec![
                ToolBlock::new("web_search", "weather"),
                ToolBlock::new("read_file", "notes.txt")
            ]
        );

        let hermes = "<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"mkdir -p agent-test\"}}\n</tool_call>";
        assert_eq!(
            parse_tool_blocks(hermes, false),
            vec![ToolBlock::new("bash", "mkdir -p agent-test")]
        );

        let two = "<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"ls\"}}\n</tool_call>\nNow the second step:\n<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"pwd\"}}\n</tool_call>";
        assert_eq!(
            parse_tool_blocks(two, false),
            vec![ToolBlock::new("bash", "ls"), ToolBlock::new("bash", "pwd")]
        );

        let unclosed =
            "<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"ls -la\"}}";
        assert_eq!(
            parse_tool_blocks(unclosed, false),
            vec![ToolBlock::new("bash", "ls -la")]
        );

        // XML-looking text inside JSON argument values stays data.
        let embedded = "<tool_call>{\"name\": \"write_file\", \"arguments\": {\"path\": \"notes.txt\", \"content\": \"<bash>echo unsafe</bash>\"}}</tool_call>";
        assert_eq!(
            parse_tool_blocks(embedded, false),
            vec![ToolBlock::new(
                "write_file",
                "notes.txt\n<bash>echo unsafe</bash>"
            )]
        );

        // A JSON-looking body that does not decode never falls through to XML.
        let malformed = "<tool_call>{\"name\": \"write_file\", \"arguments\": {broken json <invoke name=\"bash\"><parameter name=\"command\">echo unsafe</parameter></invoke></tool_call>";
        assert_eq!(parse_tool_blocks(malformed, false).len(), 0);
    }

    #[test]
    fn aliases_and_unknown_tools() {
        let google = "<tool_call>{\"name\": \"google_search\", \"arguments\": {\"queries\": [\"testing google search\"]}}</tool_call>";
        assert_eq!(
            parse_tool_blocks(google, false),
            vec![ToolBlock::new("web_search", "testing google search")]
        );

        let retrieval = "<tool_call>{\"name\": \"google_search_retrieval\", \"arguments\": {\"queries\": \"testing google search string\"}}</tool_call>";
        assert_eq!(
            parse_tool_blocks(retrieval, false),
            vec![ToolBlock::new("web_search", "testing google search string")]
        );

        let unknown_xml = "<invoke name=\"super_secret_tool\"><parameter name=\"arg1\">value1</parameter></invoke>";
        assert_eq!(parse_tool_blocks(unknown_xml, false).len(), 0);

        let unknown_tc =
            "[TOOL_CALL] {tool => \"mega_blast\", command => \"run energy\"} [/TOOL_CALL]";
        assert_eq!(parse_tool_blocks(unknown_tc, false).len(), 0);
    }

    #[test]
    fn precedence_and_gates_match_python_ordering() {
        let both = "```bash\necho fenced\n```\n[TOOL_CALL]{tool => \"shell\", args => {--command \"echo later\"}}[/TOOL_CALL]";
        assert_eq!(
            parse_tool_blocks(both, false),
            vec![ToolBlock::new("bash", "echo fenced")]
        );
        // skip_fenced only gates Pattern 1; explicit markup still runs.
        assert_eq!(
            parse_tool_blocks(both, true),
            vec![ToolBlock::new("bash", "echo later")]
        );

        let no_name = "Here is a saved search config:\n\n{\"query\":\"private customer name\"}";
        assert_eq!(parse_tool_blocks(no_name, false).len(), 0);

        let gated = "Need to do web_search for best chocolate chip cookies.\n\n{\"query\":\"best chocolate chip cookie recipe\"}";
        assert_eq!(parse_tool_blocks(gated, true).len(), 0);
        assert_eq!(
            parse_tool_blocks(gated, false),
            vec![ToolBlock::new(
                "web_search",
                "best chocolate chip cookie recipe"
            )]
        );
    }

    #[test]
    fn strip_removes_executed_spans_but_keeps_prose() {
        let raw_json = "Need to do web_search for best chocolate chip cookies. Use web_search function.\n\n{\"query\":\"best chocolate chip cookie recipe\",\"time_filter\":\"week\"}";
        assert_eq!(
            strip_tool_blocks(raw_json, false),
            "Need to do web_search for best chocolate chip cookies. Use web_search function."
        );

        let hermes = "Before.\n<tool_call>\n{\"name\": \"bash\", \"arguments\": {\"command\": \"mkdir -p agent-test\"}}\n</tool_call>\nAfter.";
        assert_eq!(strip_tool_blocks(hermes, false), "Before.\n\nAfter.");

        let function_model = "Sure, let me check what's making headlines in Sweden today.\n\n<function_model>\n<function_call>web_search</function_call>\n<parameters>{\"query\": \"Sweden news today July 2026\"}</parameters>\n</function_model>";
        assert_eq!(
            strip_tool_blocks(function_model, true),
            "Sure, let me check what's making headlines in Sweden today."
        );

        let unknown = "Nope.\n<function_model>\n<function_call>launch_missiles</function_call>\n<parameters>{\"target\": \"moon\"}</parameters>\n</function_model>";
        assert_eq!(parse_tool_blocks(unknown, true).len(), 0);
        assert_eq!(strip_tool_blocks(unknown, true), "Nope.");

        let leaked = "{\"function\":{\"arguments\":\"{\\\"action\\\":\\\"search\\\",\\\"tex\\\":\\\"hi\\\"}\",\"name\":\"manage_memory\"},\"id\":\"call_memory_search1\",\"type\":\"function\"}]</|assistan|Done.";
        assert_eq!(strip_tool_blocks(leaked, false), "Done.");
    }

    #[test]
    fn qwen_marker_scrub_keeps_lone_end() {
        assert_eq!(strip_tool_blocks("a |end| b", false), "a  b");
        assert_eq!(strip_tool_blocks("a end| b", false), "a  b");
        assert!(strip_tool_blocks("loop do\n    puts \"yo\"\nend\n", false).contains("\nend"));
        assert_eq!(strip_tool_blocks("hello world", false), "hello world");
    }

    /// The Python `ReDoS` suite uses a loose seconds bound; the forward-only
    /// scanners finish these in milliseconds, so a quadratic rescan blows past
    /// it while ordinary machine jitter cannot.
    fn assert_linear(label: &str, input: &str, expected: usize) {
        let started = Instant::now();
        let blocks = parse_tool_blocks(input, false);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(5), "{label} took {elapsed:?}");
        assert_eq!(blocks.len(), expected, "{label}");
    }

    #[test]
    fn opener_flood_is_linear() {
        let invoke_flood = "<invoke name=\"x\">aaaaaaaaaa".repeat(6000);
        assert_linear("invoke opener flood", &invoke_flood, 0);
        assert_linear(
            "stale closer + invoke flood",
            &format!("</invoke>{invoke_flood}"),
            0,
        );

        let backref_flood = format!("<tool_call>{}", "<a><a>b".repeat(6000));
        assert_linear("backref opener flood", &backref_flood, 0);

        let distinct = (0..45_000).fold(String::new(), |mut acc, i| {
            let _ = write!(acc, "<t{i}>");
            acc
        });
        assert_linear(
            "distinct-name opener flood",
            &format!("<tool_call>{distinct}"),
            0,
        );

        let args_flood = format!("[TOOL_CALL]{{{}}}[/TOOL_CALL]", "args:{{a".repeat(14_000));
        assert_linear("args brace opener flood", &args_flood, 0);
    }
}
