//! Attachment reference helpers for chat storage and tool manifests.
//!
//! Ported from `src/attachment_refs.py`. Live model calls may need
//! provider-specific data URLs for the current turn; persisted history and
//! search indexes keep stable upload references and human-readable text
//! instead of duplicating raw media bytes.
//!
//! The two invariants worth calling out:
//!
//! * Inline base64 data URLs never reach persisted content or the FTS index —
//!   they are replaced by [`INLINE_MEDIA_MARKER`] (media blocks are counted and
//!   collapsed to a summary line).
//! * Stable upload references survive: metadata attachments become
//!   `attachment_ref` blocks carrying the upload id, name, mime, size and
//!   optional checksum/description.

use std::fmt::Write;

use serde_json::{Map, Value, json};

use crate::events::to_python_json;

/// The marker written in place of an inline base64 data URL.
pub const INLINE_MEDIA_MARKER: &str = "[inline media omitted from persisted history]";

/// Provider block types whose payload is raw media and is therefore omitted.
const MEDIA_BLOCK_TYPES: &[&str] = &[
    "image",
    "image_url",
    "input_image",
    "audio",
    "input_audio",
    "file",
];

// ─────────────────────────────────────────────────────────────────────────────
// Python scalar semantics
// ─────────────────────────────────────────────────────────────────────────────

/// Python truthiness of a JSON value.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(boolean) => *boolean,
        Value::Number(number) => number.as_f64().is_some_and(|float| float != 0.0),
        Value::String(string) => !string.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    }
}

/// Python `str()` of a JSON value. Strings are returned verbatim; everything
/// else uses its representation.
fn py_str(value: &Value) -> String {
    match value {
        Value::String(string) => string.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => {
            if number.is_f64() {
                number
                    .as_f64()
                    .map_or_else(String::new, |float| to_python_json(&float))
            } else {
                number.to_string()
            }
        }
        _ => {
            let mut out = String::new();
            py_repr(value, &mut out);
            out
        }
    }
}

/// Python `repr()` of a non-string JSON value.
fn py_repr(value: &Value, out: &mut String) {
    match value {
        Value::String(string) => py_string_repr(string, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                py_repr(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            for (index, (key, item)) in object.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                py_string_repr(key, out);
                out.push_str(": ");
                py_repr(item, out);
            }
            out.push('}');
        }
        _ => out.push_str(&py_str(value)),
    }
}

/// Python's string `repr`: prefer single quotes, switch to double quotes when
/// that avoids escaping a single quote.
fn py_string_repr(string: &str, out: &mut String) {
    let quote = if string.contains('\'') && !string.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for ch in string.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_control() => {
                let code = u32::from(c);
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else if code <= 0xffff {
                    let _ = write!(out, "\\u{code:04x}");
                } else {
                    let _ = write!(out, "\\U{code:08x}");
                }
            }
            c => out.push(c),
        }
    }
    out.push(quote);
}

/// Python `int(value)`, or `None` where Python would raise.
fn py_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(boolean) => Some(i64::from(*boolean)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Some(integer)
            } else if let Some(unsigned) = number.as_u64() {
                i64::try_from(unsigned).ok()
            } else {
                number.as_f64().and_then(float_to_int)
            }
        }
        Value::String(string) => parse_python_int(string),
        _ => None,
    }
}

/// `int(float)` truncates toward zero and rejects non-finite/out-of-range
/// values, which the caller maps to the fallback of `0`.
fn float_to_int(float: f64) -> Option<i64> {
    if !float.is_finite()
        || float < -9_223_372_036_854_775_808.0
        || float >= 9_223_372_036_854_775_808.0
    {
        return None;
    }
    // Python `int(float)` truncates toward zero; the range was checked above.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Python int(float) truncates toward zero; the range is checked immediately above"
    )]
    Some(float as i64)
}

/// Python's `int(str)`: surrounding whitespace, a sign and single underscores
/// between digits are accepted; a decimal point is not.
fn parse_python_int(string: &str) -> Option<i64> {
    let trimmed = string.trim();
    let (negative, digits) = match trimmed.as_bytes().first() {
        Some(b'+') => (false, &trimmed[1..]),
        Some(b'-') => (true, &trimmed[1..]),
        _ => (false, trimmed),
    };
    if digits.is_empty() {
        return None;
    }
    let mut cleaned = String::with_capacity(digits.len());
    let mut previous_was_digit = false;
    for byte in digits.bytes() {
        match byte {
            b'0'..=b'9' => {
                cleaned.push(char::from(byte));
                previous_was_digit = true;
            }
            b'_' if previous_was_digit => previous_was_digit = false,
            _ => return None,
        }
    }
    if !previous_was_digit {
        return None;
    }
    let magnitude: i64 = cleaned.parse().ok()?;
    if negative {
        magnitude.checked_neg()
    } else {
        Some(magnitude)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Python-compatible JSON rendering (`json.dumps(..., sort_keys=True)`)
// ─────────────────────────────────────────────────────────────────────────────

/// Renders `value` like Python's `json.dumps(..., ensure_ascii=True,
/// sort_keys=True)` — sorted object keys, `", "`/`": "` separators, escaped
/// non-ASCII and Python float representation.
fn python_json_dumps_sorted(value: &Value) -> String {
    let mut out = String::new();
    write_json_sorted(value, &mut out);
    out
}

fn write_json_sorted(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => {
            if number.is_f64() {
                if let Some(float) = number.as_f64() {
                    out.push_str(&to_python_json(&float));
                }
            } else {
                out.push_str(&number.to_string());
            }
        }
        Value::String(string) => out.push_str(&to_python_json(string)),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json_sorted(item, out);
            }
            out.push(']');
        }
        Value::Object(object) => {
            out.push('{');
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_unstable();
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                out.push_str(&to_python_json(*key));
                out.push_str(": ");
                if let Some(item) = object.get(*key) {
                    write_json_sorted(item, out);
                }
            }
            out.push('}');
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Inline data URL scanner
// ─────────────────────────────────────────────────────────────────────────────

/// A character of the `[^;,\s"']` class in the source regex.
///
/// Python's `\s` follows `str.isspace()`, which — unlike Rust's
/// `char::is_whitespace()` — also treats U+001C..U+001F as whitespace.
fn is_mime_char(ch: char) -> bool {
    !matches!(ch, ';' | ',' | '"' | '\'')
        && !ch.is_whitespace()
        && !matches!(ch, '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{1f}')
}

/// A character of the `[A-Za-z0-9+/=]` class in the source regex.
///
/// Python's `IGNORECASE` widens `[A-Za-z]` to the four extra Unicode letters
/// `İ`, `ı`, `ſ` and `K`, so those are accepted too.
fn is_base64_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '+' | '/' | '=' | '\u{0130}' | '\u{0131}' | '\u{017f}' | '\u{212a}'
        )
}

/// Python `re.IGNORECASE` character equality against an ASCII pattern letter.
fn ignore_case_eq(actual: char, expected: char) -> bool {
    if actual.is_ascii() {
        return actual.eq_ignore_ascii_case(&expected);
    }
    match actual {
        '\u{0130}' | '\u{0131}' => expected.eq_ignore_ascii_case(&'i'),
        '\u{017f}' => expected.eq_ignore_ascii_case(&'s'),
        '\u{212a}' => expected.eq_ignore_ascii_case(&'k'),
        _ => false,
    }
}

/// Byte offset just past `literal` when it matches at `start` under Python's
/// `re.IGNORECASE`, or `None`.
fn match_ignore_case(text: &str, start: usize, literal: &str) -> Option<usize> {
    let mut cursor = start;
    for expected in literal.chars() {
        let actual = text.get(cursor..)?.chars().next()?;
        if !ignore_case_eq(actual, expected) {
            return None;
        }
        cursor += actual.len_utf8();
    }
    Some(cursor)
}

/// Byte offset just past a whole `data:<mime>;base64,<payload>` match at
/// `start`, or `None`.
fn match_data_url(text: &str, start: usize) -> Option<usize> {
    let mut cursor = match_ignore_case(text, start, "data:")?;
    let mime_start = cursor;
    while let Some(ch) = text[cursor..].chars().next() {
        if !is_mime_char(ch) {
            break;
        }
        cursor += ch.len_utf8();
    }
    if cursor == mime_start {
        return None;
    }
    cursor = match_ignore_case(text, cursor, ";base64,")?;
    let payload_start = cursor;
    while let Some(ch) = text[cursor..].chars().next() {
        if !is_base64_char(ch) {
            break;
        }
        cursor += ch.len_utf8();
    }
    if cursor == payload_start {
        return None;
    }
    Some(cursor)
}

/// Hand-rolled equivalent of `DATA_URL_RE.sub`, including the source's
/// case-sensitive `";base64,"` pre-check.
///
/// The compiled pattern is `data:[^;,\s"']+;base64,[A-Za-z0-9+/=]+` with
/// `re.IGNORECASE`. The mime run stops at the first delimiter, so the regex's
/// greedy backtracking can never find a `;base64,` at another position — a
/// single left-to-right pass reproduces it exactly.
fn substitute_data_urls(text: &str) -> String {
    if !text.contains(";base64,") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut copied_until = 0usize;
    let mut index = 0usize;

    while index < text.len() {
        let Some(current) = text[index..].chars().next() else {
            break;
        };
        if let Some(end) = match_data_url(text, index) {
            out.push_str(&text[copied_until..index]);
            out.push_str(INLINE_MEDIA_MARKER);
            copied_until = end;
            index = end;
            continue;
        }
        index += current.len_utf8();
    }

    out.push_str(&text[copied_until..]);
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Replace inline base64 data URLs with [`INLINE_MEDIA_MARKER`].
///
/// A string without the exact lowercase `";base64,"` substring is returned
/// unchanged, matching the source's guard.
#[must_use]
pub fn strip_inline_data_urls(text: &str) -> String {
    substitute_data_urls(text)
}

/// Return the stable attachment reference shape used outside raw uploads.
///
/// Accepts the id/name/mime/checksum aliases the Python accepts, coerces the
/// size with Python `int()` semantics and preserves optional dimensions and
/// vision metadata when they are not JSON null.
#[must_use]
pub fn attachment_ref(info: &Value) -> Value {
    let object = info.as_object();
    let get = |key: &str| object.and_then(|object| object.get(key));

    let upload_id = get("id")
        .filter(|value| truthy(value))
        .or_else(|| get("attachment_id").filter(|value| truthy(value)))
        .map_or_else(String::new, py_str)
        .trim()
        .to_owned();

    let size = get("size")
        .filter(|value| truthy(value))
        .and_then(py_int)
        .unwrap_or(0);

    let mut reference = Map::new();
    reference.insert("type".to_owned(), json!("attachment_ref"));
    reference.insert("attachment_id".to_owned(), json!(upload_id));
    let name = get("name")
        .filter(|value| truthy(value))
        .or_else(|| get("original_name").filter(|value| truthy(value)))
        .cloned()
        .unwrap_or_else(|| json!(upload_id));
    reference.insert("name".to_owned(), name);
    let mime = get("mime")
        .filter(|value| truthy(value))
        .cloned()
        .unwrap_or_else(|| json!("application/octet-stream"));
    reference.insert("mime".to_owned(), mime);
    reference.insert("size".to_owned(), json!(size));

    if let Some(checksum) = get("checksum_sha256")
        .filter(|value| truthy(value))
        .or_else(|| get("sha256").filter(|value| truthy(value)))
        .or_else(|| get("hash").filter(|value| truthy(value)))
    {
        reference.insert("checksum_sha256".to_owned(), checksum.clone());
    }
    if let Some(created_at) = get("created_at")
        .filter(|value| truthy(value))
        .or_else(|| get("uploaded_at").filter(|value| truthy(value)))
    {
        reference.insert("created_at".to_owned(), created_at.clone());
    }
    for key in ["width", "height", "vision", "vision_model", "gallery_id"] {
        if let Some(value) = get(key)
            && !value.is_null()
        {
            reference.insert(key.to_owned(), value.clone());
        }
    }

    Value::Object(reference)
}

/// Extract stable attachment references from message metadata.
///
/// Entries without a truthy attachment id are dropped, as are non-object
/// entries and a non-list `attachments` value.
#[must_use]
pub fn attachment_refs_from_metadata(metadata: Option<&Value>) -> Vec<Value> {
    let Some(attachments) = metadata
        .and_then(Value::as_object)
        .and_then(|object| object.get("attachments"))
        .filter(|value| truthy(value))
    else {
        return Vec::new();
    };
    let Some(items) = attachments.as_array() else {
        return Vec::new();
    };

    items
        .iter()
        .filter(|item| item.is_object())
        .map(attachment_ref)
        .filter(|reference| reference.get("attachment_id").is_some_and(truthy))
        .collect()
}

/// Render one attachment reference as a readable, single-line block.
fn ref_line(reference: &Value) -> String {
    let get = |key: &str| reference.get(key);
    let mut parts = Vec::with_capacity(5);

    let label = get("name")
        .filter(|value| truthy(value))
        .or_else(|| get("attachment_id").filter(|value| truthy(value)))
        .map_or_else(|| "upload".to_owned(), py_str);
    parts.push(format!("Attachment: {label}"));

    if let Some(id) = get("attachment_id").filter(|value| truthy(value)) {
        parts.push(format!("id={}", py_str(id)));
    }
    if let Some(mime) = get("mime").filter(|value| truthy(value)) {
        parts.push(format!("mime={}", py_str(mime)));
    }
    if let Some(size) = get("size").filter(|value| truthy(value)) {
        parts.push(format!("size={} bytes", py_str(size)));
    }
    if let Some(checksum) = get("checksum_sha256").filter(|value| truthy(value)) {
        parts.push(format!("sha256={}", py_str(checksum)));
    }

    let description = get("vision")
        .filter(|value| truthy(value))
        .map(|vision| format!("\n[Attachment description: {}]", py_str(vision).trim()))
        .unwrap_or_default();
    format!("[{}]{description}", parts.join(" | "))
}

/// Extract readable text and attachment lines from a provider block list.
fn text_from_blocks(blocks: &[Value]) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut omitted_media = 0usize;

    for block in blocks {
        match block {
            Value::String(string) => lines.push(strip_inline_data_urls(string)),
            Value::Object(object) => {
                let block_type = object.get("type").and_then(Value::as_str);
                match block_type {
                    Some("text") => {
                        if let Some(text) = object.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            lines.push(strip_inline_data_urls(text));
                        }
                    }
                    Some("attachment_ref") => lines.push(ref_line(block)),
                    Some(kind) if MEDIA_BLOCK_TYPES.contains(&kind) => omitted_media += 1,
                    _ => {
                        let encoded = python_json_dumps_sorted(block);
                        lines.push(strip_inline_data_urls(&encoded));
                    }
                }
            }
            _ => {}
        }
    }

    if omitted_media > 0 {
        let plural = if omitted_media == 1 { "" } else { "s" };
        lines.push(format!(
            "[{omitted_media} inline media payload{plural} omitted]"
        ));
    }

    lines
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

/// Return content safe for DB persistence and FTS indexing.
///
/// Multimodal provider blocks collapse to readable text plus stable
/// attachment reference lines from `metadata`, keeping base64 media out of
/// persisted content while preserving context for reloads and search.
#[must_use]
pub fn persistable_message_content(content: &Value, metadata: Option<&Value>) -> String {
    if let Some(blocks) = content.as_array() {
        let mut text = text_from_blocks(blocks);
        let ref_lines: Vec<String> = attachment_refs_from_metadata(metadata)
            .iter()
            .map(ref_line)
            .collect();
        if !ref_lines.is_empty() {
            let joined = ref_lines.join("\n");
            [text.as_str(), joined.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .clone_into(&mut text);
        }
        return text;
    }
    if let Some(string) = content.as_str() {
        return strip_inline_data_urls(string);
    }
    strip_inline_data_urls(&python_json_dumps_sorted(content))
}

/// Best-effort searchable text for legacy stored content.
///
/// A string that looks like a serialized JSON list of typed blocks is parsed
/// and collapsed; everything else falls back to the persistence renderer.
#[must_use]
pub fn search_index_text(content: &Value) -> String {
    if let Some(string) = content.as_str() {
        let raw = string.trim();
        if raw.starts_with('[')
            && raw.contains("\"type\"")
            && let Ok(Value::Array(blocks)) = serde_json::from_str::<Value>(string)
        {
            return text_from_blocks(&blocks);
        }
        return strip_inline_data_urls(string);
    }
    if let Some(blocks) = content.as_array() {
        return text_from_blocks(blocks);
    }
    persistable_message_content(content, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    // The three Python spec tests, ported verbatim in spirit.

    #[test]
    fn persistable_content_replaces_inline_media_with_attachment_ref() {
        let metadata = json!({"attachments": [{
            "id": "abc123.png",
            "name": "diagram.png",
            "mime": "image/png",
            "size": 42,
            "checksum_sha256": "sha256-digest",
            "created_at": "2026-07-09T12:00:00",
            "vision": "A small architecture diagram.",
        }]});
        let content = json!([
            {"type": "text", "text": "Please inspect this."},
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{}", "A".repeat(5000))}},
        ]);

        let stored = persistable_message_content(&content, Some(&metadata));

        assert!(!stored.contains("base64"));
        assert!(!stored.contains(&"A".repeat(100)));
        assert!(stored.contains("Please inspect this."));
        assert!(stored.contains("Attachment: diagram.png"));
        assert!(stored.contains("id=abc123.png"));
        assert!(stored.contains("sha256=sha256-digest"));
        assert!(stored.contains("A small architecture diagram."));
        assert_eq!(
            stored,
            "Please inspect this.\n[1 inline media payload omitted]\n\
             [Attachment: diagram.png | id=abc123.png | mime=image/png | size=42 bytes | sha256=sha256-digest]\n\
             [Attachment description: A small architecture diagram.]"
        );
    }

    #[test]
    fn search_index_text_strips_legacy_serialized_data_url_blocks() {
        let legacy = json!([
            {"type": "text", "text": "Find this useful caption"},
            {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{}", "B".repeat(4096))}},
        ])
        .to_string();

        assert_eq!(
            search_index_text(&Value::String(legacy)),
            "Find this useful caption\n[1 inline media payload omitted]"
        );
    }

    #[test]
    fn attachment_ref_normalizes_hash_aliases() {
        let reference = attachment_ref(&json!({
            "id": "file-id",
            "original_name": "report.pdf",
            "mime": "application/pdf",
            "size": 99,
            "hash": "abc",
            "uploaded_at": "2026-07-09T12:00:00",
        }));

        assert_eq!(
            reference,
            json!({
                "type": "attachment_ref",
                "attachment_id": "file-id",
                "name": "report.pdf",
                "mime": "application/pdf",
                "size": 99,
                "checksum_sha256": "abc",
                "created_at": "2026-07-09T12:00:00",
            })
        );
    }

    // Edge cases from the source and the recorded cases.

    #[test]
    fn data_url_scanner_respects_guard_delimiters_and_case() {
        assert_eq!(strip_inline_data_urls("no media here"), "no media here");
        assert_eq!(
            strip_inline_data_urls("prefix data:image/png;base64,AAAA suffix"),
            format!("prefix {INLINE_MEDIA_MARKER} suffix")
        );
        // The guard is case-sensitive even though the regex is IGNORECASE.
        assert_eq!(
            strip_inline_data_urls("data:image/png;BASE64,QUJD stays"),
            "data:image/png;BASE64,QUJD stays"
        );
        // base64 run stops at whitespace.
        assert_eq!(
            strip_inline_data_urls("data:text/plain;base64,hello world"),
            format!("{INLINE_MEDIA_MARKER} world")
        );
        // A semicolon that is not `;base64,` ends the mime run with no match.
        assert_eq!(
            strip_inline_data_urls("data:name;v=1;base64,QUJD"),
            "data:name;v=1;base64,QUJD"
        );
        assert_eq!(
            strip_inline_data_urls("a data:text/plain;base64,QQ== b data:text/plain;base64,Qg=="),
            format!("a {INLINE_MEDIA_MARKER} b {INLINE_MEDIA_MARKER}")
        );
    }

    #[test]
    fn data_url_scanner_matches_python_unicode_case_folding_and_whitespace() {
        // `re.IGNORECASE` folds the long s into the `s` of `;base64,`.
        assert_eq!(
            strip_inline_data_urls("data:image/png;ba\u{17f}e64,QUJD and z;base64,z"),
            format!("{INLINE_MEDIA_MARKER} and z;base64,z")
        );
        // It also widens the `[A-Za-z]` base64 class to the four extra letters.
        for folded in ['\u{130}', '\u{131}', '\u{17f}', '\u{212a}'] {
            assert_eq!(
                strip_inline_data_urls(&format!("data:image/png;base64,QU{folded}JD")),
                INLINE_MEDIA_MARKER
            );
        }
        // Python's `\s` stops the mime run at Unicode whitespace (including
        // U+001C..U+001F), but not at zero-width space or other controls.
        for whitespace in [
            '\u{a0}', '\u{2003}', '\u{2028}', '\u{85}', '\u{3000}', '\u{1c}', '\u{1f}',
        ] {
            let text = format!("data:im{whitespace}age/png;base64,QUJD");
            assert_eq!(strip_inline_data_urls(&text), text);
        }
        assert_eq!(
            strip_inline_data_urls("data:im\u{1}age/png;base64,QUJD"),
            INLINE_MEDIA_MARKER
        );
    }

    #[test]
    fn attachment_ref_keeps_value_types_and_optional_fields() {
        assert_eq!(
            attachment_ref(&json!({"id": 42, "name": 99, "mime": true, "size": 12.5})),
            json!({
                "type": "attachment_ref",
                "attachment_id": "42",
                "name": 99,
                "mime": true,
                "size": 12,
            })
        );
        assert_eq!(
            attachment_ref(&json!({
                "id": "  spaced  ", "size": "1_000", "name": "", "mime": "",
                "width": null, "height": 0,
            })),
            json!({
                "type": "attachment_ref",
                "attachment_id": "spaced",
                "name": "spaced",
                "mime": "application/octet-stream",
                "size": 1000,
                "height": 0,
            })
        );
        assert_eq!(
            attachment_ref(&json!({"size": "not-a-number", "hash": null})),
            json!({
                "type": "attachment_ref",
                "attachment_id": "",
                "name": "",
                "mime": "application/octet-stream",
                "size": 0,
            })
        );
    }

    #[test]
    fn attachments_without_ids_are_dropped() {
        let refs = attachment_refs_from_metadata(Some(&json!({"attachments": [
            {"id": "a1"},
            {"name": "no-id"},
            "not a dict",
            42,
            null,
        ]})));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0]["attachment_id"], json!("a1"));
        assert_eq!(attachment_refs_from_metadata(None).len(), 0);
        assert_eq!(
            attachment_refs_from_metadata(Some(&json!({"attachments": "no"}))).len(),
            0
        );
    }

    #[test]
    fn json_blocks_use_sorted_keys_ascii_and_float_repr() {
        assert_eq!(
            persistable_message_content(
                &json!(["x", {"type": "weird", "b": 2, "a": "caf\u{e9}"}]),
                None
            ),
            "x\n{\"a\": \"caf\\u00e9\", \"b\": 2, \"type\": \"weird\"}".to_owned()
        );
        assert_eq!(
            persistable_message_content(&json!({"z": 1.0, "a": -0.0}), None),
            "{\"a\": -0.0, \"z\": 1.0}"
        );
    }

    #[test]
    fn media_block_counts_use_the_english_plural() {
        let content = json!(["first", {"type": "image"}, {"type": "audio"}]);
        assert_eq!(
            persistable_message_content(&content, None),
            "first\n[2 inline media payloads omitted]"
        );
        let content = json!([{"type": "file"}]);
        assert_eq!(
            persistable_message_content(&content, None),
            "[1 inline media payload omitted]"
        );
    }

    #[test]
    fn search_index_text_only_parses_serialized_typed_lists() {
        assert_eq!(
            search_index_text(&Value::String("[1, 2, 3]".to_owned())),
            "[1, 2, 3]"
        );
        assert_eq!(
            search_index_text(&Value::String("data:image/png;base64,QUJD".to_owned())),
            INLINE_MEDIA_MARKER
        );
        assert_eq!(
            search_index_text(&json!({"type": "text", "text": "d"})),
            "{\"text\": \"d\", \"type\": \"text\"}"
        );
        assert_eq!(search_index_text(&json!(42)), "42");
    }
}
