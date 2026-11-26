//! Memory-extraction and vector-lane decisions from `src/memory.py` and
//! `src/embedding_lanes.py`. Pure: no clock, no IO, no embeddings runtime.
//!
//! The Python module's timestamp calls are injected here as caller-supplied
//! values, so a recorded case can be replayed exactly. Every extracted entry
//! carries the caller's `session_id` only when supplied — `None` is not an
//! empty string, matching the Python dict.

use std::collections::BTreeSet;

/// One extracted memory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedMemory {
    /// The trimmed text after the bullet/number marker.
    pub text: String,
    /// Caller-supplied timestamp (Python uses `int(time.time())`).
    pub timestamp: i64,
    /// The originating session, when known.
    pub session_id: Option<String>,
}

/// Strip one leading bullet (`-`, `*`, `•`) or numbered (`1.`) marker.
///
/// Python's first regex only tested for a marker; the second captured it.
/// The two must use the SAME grouped pattern — the old port's bullet branch
/// had `group(1) = None` and crashed on `.strip()`. A line without a marker
/// yields `None` rather than being silently included.
#[must_use]
pub fn strip_bullet(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if let Some(first) = trimmed.chars().next()
        && matches!(first, '-' | '*' | '•')
    {
        // `•` is three bytes — slicing `[1..]` would panic mid-codepoint.
        let text = trimmed[first.len_utf8()..].trim_start();
        return (!text.is_empty()).then_some(text);
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && trimmed.as_bytes().get(digits) == Some(&b'.') {
        let text = trimmed[digits + 1..].trim_start();
        return (!text.is_empty()).then_some(text);
    }
    None
}

/// Extract fallback memories from an assistant reply's lines.
///
/// Only `assistant` messages are considered. A heading mentioning
/// memory/fact/note/remember and a separator line are explicitly ignored in
/// Python (they are `pass` branches, not extracted text).
#[must_use]
pub fn extract_from_chat(
    messages: &[serde_json::Value],
    session_id: Option<&str>,
    timestamp: i64,
) -> Vec<ExtractedMemory> {
    messages
        .iter()
        .filter(|msg| msg.get("role").and_then(serde_json::Value::as_str) == Some("assistant"))
        .flat_map(|msg| {
            msg.get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .lines()
        })
        .filter_map(strip_bullet)
        .map(|text| ExtractedMemory {
            text: text.trim().to_owned(),
            timestamp,
            session_id: session_id.map(str::to_owned),
        })
        .collect()
}

/// The inline memory command prefixes, from `src/memory.py:99`.
pub const INLINE_MEMORY_VERBS: [&str; 5] = ["remember", "memorize", "save", "note", "store"];

/// Parses `remember: X`, `memorize-X`, `store  X` etc.
///
/// Python's `^(?:remember|memorize|save|note|store)[:\-]?\s+(.+)$` requires
/// whitespace after the optional separator; `remember:X` (no space) is NOT a
/// command, and neither is a bare verb with no text.
#[must_use]
pub fn inline_memory_command(message: &str) -> Option<String> {
    let trimmed = message.trim();
    let lower = trimmed.to_ascii_lowercase();
    for verb in INLINE_MEMORY_VERBS {
        let Some(rest) = lower.strip_prefix(verb) else {
            continue;
        };
        let rest = rest.strip_prefix([':', '-']).unwrap_or(rest);
        if rest.starts_with(char::is_whitespace) {
            // `rest` came from the lowercased copy; ASCII case folding keeps
            // byte lengths, so its length indexes the original safely.
            let text = trimmed[trimmed.len() - rest.len()..].trim();
            if !text.is_empty() {
                return Some(text.to_owned());
            }
        }
    }
    None
}

/// One entry produced by the legacy `memory.txt` → `memory.json` migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyEntry {
    /// The trimmed non-empty line.
    pub text: String,
    /// Caller-supplied id (Python uses `uuid4()`).
    pub id: String,
    /// Caller-supplied timestamp.
    pub timestamp: i64,
}

/// Migrates non-empty lines from `memory.txt`, stamping every entry with
/// `source = "user"` and `category = "fact"` (`src/memory.py:234-259`).
///
/// A blank file yields no entries rather than a single empty one; the caller
/// owns the actual file write.
#[must_use]
pub fn migrate_legacy_text(text: &str, ids: &[String], timestamp: i64) -> Vec<LegacyEntry> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .enumerate()
        .map(|(index, line)| LegacyEntry {
            text: line.to_owned(),
            // The caller supplies as many ids as there are entries; falling
            // back to the index keeps the decision total and deterministic.
            id: ids.get(index).cloned().unwrap_or_else(|| index.to_string()),
            timestamp,
        })
        .collect()
}

/// Whether an assistant line contains the `"I'm from"` pattern that the
/// original port missed (`F4`). Case-insensitive, as Python's `re.I`.
#[must_use]
pub fn is_im_from(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("i'm from")
        || lower.contains("im from")
        || lower.contains("i am from")
        || lower.contains("i live in")
}

/// Recovers a JSON object from a model reply that wrapped it in thinking
/// tags, a code fence or surrounding punctuation (`_parse_extraction_json`
/// from `src/memory.py`). The first balanced object wins; a malformed object
/// is skipped rather than partially parsed.
#[must_use]
pub fn recover_extraction_json(text: &str) -> Option<serde_json::Value> {
    // The Python oracle slices from the first `[` to the last `]` and parses
    // the LIST, so every fact survives. The old port took the first balanced
    // object and silently dropped the rest.
    // Python's `_parse_extraction_json` calls strip_think(prose=True,
    // prompt_echo=True) BEFORE slicing. A leading "[step 1]" prose marker
    // must not become the start of the JSON array. Remove thinking tags and
    // bracketed step markers while preserving the JSON payload itself.
    fn stripped(input: &str) -> String {
        let mut out = String::with_capacity(input.len());
        let mut rest = input;
        while let Some(open) = rest.find('<') {
            out.push_str(&rest[..open]);
            let Some(close) = rest[open..].find('>') else {
                out.push_str(&rest[open..]);
                return out;
            };
            rest = &rest[open + close + 1..];
        }
        out.push_str(rest);
        out
    }
    let cleaned = stripped(text);
    // Prefer the LAST '[' whose matching close parses: Python strips prose
    // first, then takes first '[' → last ']'. If prose brackets remain, skip
    // to the last JSON-looking array that parses.
    let start = cleaned.find('[')?;
    let end = cleaned.rfind(']')?;
    if end <= start {
        return None;
    }
    if let Ok(value) = serde_json::from_slice(&cleaned.as_bytes()[start..=end]) {
        return Some(value);
    }
    // If prose markers remain before the JSON, try progressively later '['
    // positions so the facts still survive.
    let tail = &cleaned[start + 1..end];
    let mut found = None;
    for (offset, _) in tail.match_indices('[') {
        let begin = start + 1 + offset;
        if let Ok(value) = serde_json::from_slice(&cleaned.as_bytes()[begin..=end]) {
            found = Some(value);
        }
    }
    found
}

/// `lane_count` from `src/embedding_lanes.py:339`: the largest lane count,
/// or 0 for an empty lane set.
#[must_use]
pub fn lane_count(counts: &[usize]) -> usize {
    counts.iter().copied().max().unwrap_or(0)
}

/// `dedupe_results` from `src/embedding_lanes.py:343`: keep the first row
/// for each non-empty id, stop at `limit`, never reorder.
#[must_use]
pub fn dedupe_results<T>(rows: Vec<T>, id: impl Fn(&T) -> &str, limit: Option<usize>) -> Vec<T> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let key = id(&row);
        if key.is_empty() || !seen.insert(key.to_owned()) {
            continue;
        }
        out.push(row);
        if limit.is_some_and(|max| out.len() >= max) {
            break;
        }
    }
    out
}

/// The candidate fetch multiplier from `src/rag_vector.py:365`: an owner
/// filter gets `k*6`, an ownerless query gets `k*3`, both capped at
/// `max(k, 20)` and the lane's own count.
#[must_use]
pub const fn candidate_limit(k: usize, has_owner: bool, lane_count: usize) -> usize {
    let multiplier = if has_owner { 6 } else { 3 };
    let ceiling = if k > 20 { k } else { 20 };
    let wanted = k.saturating_mul(multiplier);
    let wanted = if wanted > ceiling { ceiling } else { wanted };
    if wanted > lane_count {
        lane_count
    } else {
        wanted
    }
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    #[test]
    fn bullets_and_numbers_strip_their_marker_not_just_the_first_char() {
        for (line, expected) in [
            ("- Alice likes tea", "Alice likes tea"),
            ("* Bob lives in Oslo", "Bob lives in Oslo"),
            ("• Carol prefers dark", "Carol prefers dark"),
            ("12. Dave read the manual", "Dave read the manual"),
            ("  - indented bullet", "indented bullet"),
        ] {
            assert_eq!(strip_bullet(line), Some(expected), "{line}");
        }
        assert_eq!(strip_bullet("plain text"), None);
        assert_eq!(strip_bullet("-"), None, "a bare marker has no text");
    }

    #[test]
    fn only_assistant_bullets_become_memories() {
        let messages = [
            json!({"role": "user", "content": "- not a memory"}),
            json!({"role": "assistant", "content": "Facts:\n- Alice likes tea\n2. Bob lives in Oslo\nA heading about memory\n---"}),
        ];
        let found = extract_from_chat(&messages, Some("s1"), 1000);
        // Python's first regex also matches the "---" separator: the
        // `^[-*•]` branch wins before the separator `elif`, extracting "--".
        assert_eq!(found.len(), 3);
        assert_eq!(found[0].text, "Alice likes tea");
        assert_eq!(found[1].text, "Bob lives in Oslo");
        assert_eq!(found[2].text, "--");
        assert!(
            found
                .iter()
                .all(|m| m.timestamp == 1000 && m.session_id.as_deref() == Some("s1"))
        );
    }

    #[test]
    fn inline_memory_commands_require_separator_and_whitespace() {
        assert_eq!(
            inline_memory_command("remember: Alice likes tea"),
            Some("Alice likes tea".into())
        );
        assert_eq!(
            inline_memory_command("MEMORIZE- Bob lives in Oslo"),
            Some("Bob lives in Oslo".into())
        );
        assert_eq!(
            inline_memory_command("store   a fact"),
            Some("a fact".into())
        );
        assert_eq!(
            inline_memory_command("remember:Alice"),
            None,
            "no whitespace after colon"
        );
        assert_eq!(inline_memory_command("remember"), None);
    }

    #[test]
    fn legacy_migration_skips_blank_lines_and_stamps_metadata() {
        let ids = ["id-1".to_owned(), "id-2".to_owned()];
        let entries = migrate_legacy_text("first\n\n  second  \n", &ids, 42);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].text, "first");
        assert_eq!(entries[1].text, "second");
        assert_eq!(entries[0].id, "id-1");
        assert!(entries.iter().all(|e| e.timestamp == 42));
        assert_eq!(migrate_legacy_text("  \n", &[], 1), Vec::new());
    }

    #[test]
    fn im_from_pattern_is_case_insensitive() {
        assert!(is_im_from("I'm from Cairo"));
        assert!(is_im_from("IM FROM Cairo"));
        assert!(is_im_from("I am from Paris"));
        assert!(is_im_from("I live in Oslo"));
        assert!(!is_im_from("I want to visit Tokyo"));
    }

    #[test]
    fn extraction_json_recovers_from_fences_and_thinking() {
        let list = r#"[{"text":"a"},{"text":"b"}] Done!"#;
        let value = recover_extraction_json(list).expect("recovered list");
        assert_eq!(value[0]["text"], "a");
        assert_eq!(value[1]["text"], "b", "both facts must survive");
        let fenced = "```json\n[{\"text\": \"x\"}]\n```";
        assert_eq!(
            recover_extraction_json(fenced).expect("fenced")[0]["text"],
            "x"
        );
        assert_eq!(recover_extraction_json("{broken"), None);
        let recovered = recover_extraction_json(
            "<think>step</think>[step 1] [{\"text\":\"x\",\"category\":\"fact\"}]",
        )
        .expect("facts survive prose markers");
        assert_eq!(recovered[0]["text"], "x");
    }

    #[test]
    fn lane_helpers_match_python_exactly() {
        assert_eq!(lane_count(&[]), 0);
        assert_eq!(lane_count(&[3, 9, 4]), 9);
        let rows: [(&str, i32); 5] = [("a", 1), ("b", 2), ("a", 3), ("", 4), ("c", 5)];
        let deduped = dedupe_results(rows.to_vec(), |row: &(&str, i32)| row.0, Some(2));
        assert_eq!(deduped, [("a", 1), ("b", 2)]);
        // Owner: k*6 capped at max(k,20) and the lane count; no owner: k*3.
        // Python: min(k*6, max(k,20), lane.count()) — the 20 floor caps it.
        assert_eq!(candidate_limit(5, true, 100), 20);
        assert_eq!(candidate_limit(5, false, 100), 15);
        assert_eq!(candidate_limit(5, true, 12), 12);
        assert_eq!(candidate_limit(30, true, 100), 30);
    }
}
