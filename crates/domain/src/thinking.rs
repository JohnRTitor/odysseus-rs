//! Text cleanup for LLM output: `<think>` blocks, Gemma thought channels,
//! Qwen prompt echoes and untagged reasoning prose.
//!
//! Ported from `src/text_helpers.py`. The source centralised six divergent
//! copies of the same regex; this module is the one implementation.
//!
//! # Why there is no regex crate here
//!
//! The Python patterns are simple ASCII literals with a bounded attribute
//! scan, and two of their documented bugs were `ReDoS` regressions from a lazy
//! `<think>.*?</think>` rescan. Hand-written forward-only scanners make the
//! linear-time property structural and keep `odysseus-domain` free of a regex
//! dependency. The one subtlety worth preserving is Python's `re.IGNORECASE`
//! Unicode folds (`K`/`K`, `i`/`İ`/`ı`, `s`/`ſ`, `σ`/`ς`), which [`fold`]
//! reproduces explicitly instead of relying on ASCII lowering.

use std::fmt::Write as _;

/// The byte bounds of one match and the end of its tag name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TagMatch {
    /// Byte offset of the first byte of the match.
    start: usize,
    /// Byte offset just past the last byte of the match.
    end: usize,
    /// Byte offset just past the matched tag name, when there is one.
    name_end: usize,
}

impl TagMatch {
    /// A match with no separately interesting name boundary.
    fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end,
            name_end: start,
        }
    }
}

/// Python's `re.IGNORECASE` folds a few non-ASCII characters onto ASCII ones.
/// `char::to_lowercase` covers the rest of the simple folds used by these
/// patterns; the four explicit cases are the ones `CPython` documents as
/// matching `[a-z]` under Unicode case-insensitive matching.
fn fold(ch: char) -> char {
    match ch {
        'İ' | 'ı' => 'i',
        'ſ' => 's',
        'ς' => 'σ',
        other => other.to_lowercase().next().unwrap_or(other),
    }
}

/// The next character at a byte offset, and the offset just past it.
///
/// `str::get` returns `None` for an offset that is not a character boundary,
/// so this cannot panic on a bad offset.
fn char_at(text: &str, offset: usize) -> Option<(char, usize)> {
    let ch = text.get(offset..)?.chars().next()?;
    Some((ch, offset + ch.len_utf8()))
}

/// Match an ASCII word case-insensitively at `offset`, returning the end.
fn word_at(text: &str, offset: usize, word: &str) -> Option<usize> {
    debug_assert!(word.is_ascii());
    let mut at = offset;
    for expected in word.chars() {
        let (ch, next) = char_at(text, at)?;
        // Both sides are folded: callers pass mixed-case prefixes such as
        // `Thinking Process:` as well as lowercase tag names.
        if fold(ch) != fold(expected) {
            return None;
        }
        at = next;
    }
    Some(at)
}

/// Python's `str.strip()` / regex `\s` set, including the four C0 separators
/// that `CPython` treats as whitespace but `char::is_whitespace` does not.
fn is_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{001c}'..='\u{001f}').contains(&ch)
}

/// Consume whitespace from `offset`.
fn skip_space(text: &str, mut offset: usize) -> usize {
    while let Some((ch, next)) = char_at(text, offset) {
        if !is_space(ch) {
            break;
        }
        offset = next;
    }
    offset
}

/// Find the first match of `finder` at or after `offset`.
fn find_from(
    text: &str,
    offset: usize,
    finder: fn(&str, usize) -> Option<TagMatch>,
) -> Option<TagMatch> {
    let mut at = offset;
    while at < text.len() {
        if let Some(found) = finder(text, at) {
            return Some(found);
        }
        at = char_at(text, at).map_or(text.len(), |(_, next)| next);
    }
    None
}

/// Replace every match of `finder` with the result of `replacement`.
fn replace_all(
    text: &str,
    finder: fn(&str, usize) -> Option<TagMatch>,
    replacement: fn() -> &'static str,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(found) = find_from(text, pos, finder) {
        out.push_str(&text[pos..found.start]);
        out.push_str(replacement());
        pos = found.end;
    }
    out.push_str(&text[pos..]);
    out
}

/// Remove every match of `finder`.
fn remove_all(text: &str, finder: fn(&str, usize) -> Option<TagMatch>) -> String {
    replace_all(text, finder, || "")
}

/// Match one of the three think tag names at `offset`.
///
/// Ordered longest-first so `<thinking>` is one name rather than `<think>`
/// followed by the attribute text `ing`, which could not match anyway.
fn tag_name_at(text: &str, offset: usize) -> Option<usize> {
    for name in ["thinking", "thought", "think"] {
        if let Some(end) = word_at(text, offset, name) {
            return Some(end);
        }
    }
    None
}

/// `<think(?:ing)?|thought (?:\s[^<>]*)?>` — a think opener.
fn open_tag_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with('<') {
        return None;
    }
    let after_name = tag_name_at(text, offset + 1)?;
    scan_tag_body(text, offset, after_name)
}

/// Scan the optional attribute body of a tag up to its closing `>`.
fn scan_tag_body(text: &str, start: usize, after_name: usize) -> Option<TagMatch> {
    let (first, after_first) = char_at(text, after_name)?;
    if text[after_name..].starts_with('>') {
        return Some(TagMatch::new(start, after_name + 1));
    }
    if !is_space(first) {
        return None;
    }
    let mut at = after_first;
    while let Some((ch, next)) = char_at(text, at) {
        if ch == '<' {
            return None;
        }
        if ch == '>' {
            return Some(TagMatch::new(start, next));
        }
        at = next;
    }
    None
}

/// `</think(?:ing)?|thought>\s*` — a think closer with trailing whitespace.
fn close_tag_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with("</") {
        return None;
    }
    let after_name = tag_name_at(text, offset + 2)?;
    if !text[after_name..].starts_with('>') {
        return None;
    }
    Some(TagMatch::new(offset, skip_space(text, after_name + 1)))
}

/// `</?think(?:ing)?|thought[^<>]*>\s*` — a stray opener or closer.
fn orphan_tag_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with('<') {
        return None;
    }
    let after_slash = if text[offset + 1..].starts_with('/') {
        offset + 2
    } else {
        offset + 1
    };
    let after_name = tag_name_at(text, after_slash)?;
    let mut at = after_name;
    while let Some((ch, next)) = char_at(text, at) {
        if ch == '<' {
            return None;
        }
        if ch == '>' {
            return Some(TagMatch::new(offset, skip_space(text, next)));
        }
        at = next;
    }
    None
}

/// `<think(?:ing)?|thought\s[^<>]*>` — an opener carrying attributes.
fn attr_open_tag_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with('<') {
        return None;
    }
    let after_name = tag_name_at(text, offset + 1)?;
    let (first, after_first) = char_at(text, after_name)?;
    if !is_space(first) {
        return None;
    }
    let mut at = after_first;
    while let Some((ch, next)) = char_at(text, at) {
        if ch == '<' {
            return None;
        }
        if ch == '>' {
            return Some(TagMatch::new(offset, next));
        }
        at = next;
    }
    None
}

/// `</think(?:ing)?|thought\s[^<>]*>` — a closer carrying attributes.
fn attr_close_tag_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with("</") {
        return None;
    }
    let after_name = tag_name_at(text, offset + 2)?;
    let (first, after_first) = char_at(text, after_name)?;
    if !is_space(first) {
        return None;
    }
    let mut at = after_first;
    while let Some((ch, next)) = char_at(text, at) {
        if ch == '<' {
            return None;
        }
        if ch == '>' {
            return Some(TagMatch::new(offset, next));
        }
        at = next;
    }
    None
}

/// `<thought(?:\s[^<>]*)?>` — only the `thought` spelling, with its attrs.
fn thought_open_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with('<') {
        return None;
    }
    let after_name = word_at(text, offset + 1, "thought")?;
    let mut found = scan_tag_body(text, offset, after_name)?;
    found.name_end = after_name;
    Some(found)
}

/// `</thought>` — case-insensitive.
fn thought_close_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with("</") {
        return None;
    }
    let end = word_at(text, offset + 2, "thought")?;
    if !text[end..].starts_with('>') {
        return None;
    }
    Some(TagMatch::new(offset, end + 1))
}

/// `<|channel>thought\s*` — a Gemma thought-channel opener.
fn gemma_thought_open_at(text: &str, offset: usize) -> Option<TagMatch> {
    gemma_channel_at(text, offset, "thought")
}

/// `<|channel>response\s*` — a Gemma response-channel opener.
fn gemma_response_open_at(text: &str, offset: usize) -> Option<TagMatch> {
    gemma_channel_at(text, offset, "response")
}

fn gemma_channel_at(text: &str, offset: usize, name: &str) -> Option<TagMatch> {
    if !text[offset..].starts_with("<|channel>") {
        return None;
    }
    let end = word_at(text, offset + "<|channel>".len(), name)?;
    Some(TagMatch::new(offset, skip_space(text, end)))
}

/// `<channel|>` — a Gemma channel closer.
fn gemma_close_at(text: &str, offset: usize) -> Option<TagMatch> {
    if !text[offset..].starts_with("<channel") {
        return None;
    }
    let end = word_at(text, offset + 1, "channel")?;
    if !text[end..].starts_with("|>") {
        return None;
    }
    Some(TagMatch::new(offset, end + 2))
}

/// `<channel|>\s*` — a Gemma closer with trailing whitespace.
fn gemma_close_trim_at(text: &str, offset: usize) -> Option<TagMatch> {
    let found = gemma_close_at(text, offset)?;
    Some(TagMatch::new(found.start, skip_space(text, found.end)))
}

/// The Python `_sub_delimited`: pair each opener with the first closer after
/// it and stop once no closer is reachable. This is O(n) on opener floods.
fn sub_delimited(
    text: &str,
    open: fn(&str, usize) -> Option<TagMatch>,
    close: fn(&str, usize) -> Option<TagMatch>,
    replacement: fn(&str) -> String,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(om) = find_from(text, pos, open) {
        let Some(cm) = find_from(text, om.end, close) else {
            break;
        };
        out.push_str(&text[pos..om.start]);
        out.push_str(&replacement(&text[om.end..cm.start]));
        pos = cm.end;
    }
    out.push_str(&text[pos..]);
    out
}

fn wrap_thought(inner: &str) -> String {
    let inner = inner.trim();
    if inner.is_empty() {
        String::new()
    } else {
        let mut out = String::with_capacity(inner.len() + 13);
        let _ = writeln!(out, "<think>{inner}</think>");
        out
    }
}

fn keep_inner(inner: &str) -> String {
    inner.to_owned()
}

/// Canonicalize supported thinking wrappers to `<think>` markup.
///
/// The chat UI and persistence layer understand `<think>...</think>`. Gemma 4
/// may emit `<|channel>thought…<channel|>` instead, and some gateways emit
/// `<thought>...</thought>`; both become the existing representation.
#[must_use]
pub fn normalize_thinking_markup(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }

    // `<thought attrs>` -> `<think attrs>`, preserving the captured attributes.
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(found) = find_from(text, pos, thought_open_at) {
        out.push_str(&text[pos..found.start]);
        let attrs = &text[found.name_end..found.end - 1];
        let _ = write!(out, "<think{attrs}>");
        pos = found.end;
    }
    out.push_str(&text[pos..]);
    let mut out = replace_all(&out, thought_close_at, || "</think>");

    out = sub_delimited(
        &out,
        gemma_thought_open_at,
        gemma_close_trim_at,
        wrap_thought,
    );
    out = sub_delimited(&out, gemma_response_open_at, gemma_close_at, keep_inner);
    out = remove_all(&out, gemma_response_open_at);
    remove_all(&out, gemma_close_at)
}

/// The options of [`strip_think`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StripOptions {
    /// Also strip untagged "reasoning prose" paragraphs.
    ///
    /// Risky on user content — phrases like "Looking at the attached file…"
    /// false-positive — so enable it only for short LLM-only output.
    pub prose: bool,
    /// Also strip Qwen "Thinking Process:" blocks and leaked prompt echoes.
    pub prompt_echo: bool,
}

impl StripOptions {
    /// Options with both switches set explicitly.
    #[must_use]
    pub fn new(prose: bool, prompt_echo: bool) -> Self {
        Self { prose, prompt_echo }
    }
}

impl Default for StripOptions {
    fn default() -> Self {
        Self {
            prose: false,
            prompt_echo: true,
        }
    }
}

/// Split on the Python's `\n\s*\n`: the greedy `\s*` consumes a run of
/// whitespace and backtracks to its last newline, so `\n\n\n` is one split.
fn split_paragraphs(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut at = 0;
    while at < text.len() {
        if text.as_bytes()[at] == b'\n' {
            let mut scan = at + 1;
            let mut last_newline = None;
            while let Some((ch, next)) = char_at(text, scan) {
                if !is_space(ch) {
                    break;
                }
                if ch == '\n' {
                    last_newline = Some(scan);
                }
                scan = next;
            }
            if let Some(end) = last_newline {
                out.push(&text[start..at]);
                start = end + 1;
                at = start;
                continue;
            }
        }
        at = char_at(text, at).map_or(text.len(), |(_, next)| next);
    }
    out.push(&text[start..]);
    out
}

/// Match a case-insensitive literal and return the byte offset after it.
fn literal_ci(text: &str, offset: usize, word: &str) -> Option<usize> {
    word_at(text, offset, word)
}

fn match_alternatives(text: &str, offset: usize, words: &[&str]) -> Option<usize> {
    words.iter().find_map(|word| word_at(text, offset, word))
}

fn is_word_char(ch: char) -> bool {
    ch == '_' || ch.is_alphanumeric()
}

fn word_boundary(text: &str, end: usize) -> bool {
    match char_at(text, end) {
        Some((ch, _)) => !is_word_char(ch),
        None => true,
    }
}

/// `the user (wants|is|asks|…)` — one of the explanatory openings.
fn reason_the_user(text: &str, at: usize) -> Option<usize> {
    match_alternatives(
        text,
        at,
        &[
            "wants",
            "is",
            "asks",
            "needs",
            "wrote",
            "said",
            "told",
            "messaged",
            "requested",
        ],
    )
}

/// `i (need|should|…)( to)? (write|draft|…)` — the self-narration opening.
fn reason_i_verb(text: &str, at: usize) -> Option<usize> {
    match_alternatives(
        text,
        at,
        &["need", "should", "have", "'ll", "will", "am going"],
    )
    .and_then(|at| {
        let after_to = word_at(text, at, " to").unwrap_or(at);
        let at = char_at(text, after_to)
            .filter(|(ch, _)| is_space(*ch))
            .map_or(after_to, |(_, next)| next);
        match_alternatives(
            text,
            at,
            &[
                "write",
                "draft",
                "reply",
                "respond",
                "read",
                "check",
                "look",
                "review",
                "consider",
                "think",
                "provide",
                "generate",
                "produce",
                "craft",
                "compose",
                "acknowledge",
                "summarize",
                "answer",
                "give",
                "keep",
                "aim",
                "make",
                "address",
                "focus",
                "use",
                "just",
                "simply",
                "analyze",
                "format",
                "create",
                "build",
                "note",
                "decide",
            ],
        )
    })
}

/// `let me (think|look|…)` — the deliberation opening.
fn reason_let_me(text: &str, at: usize) -> Option<usize> {
    match_alternatives(
        text,
        at,
        &[
            "think",
            "look",
            "see",
            "check",
            "read",
            "review",
            "consider",
            "draft",
            "write",
            "analyze",
            "format",
            "summarize",
            "create",
            "produce",
            "craft",
            "note",
            "extract",
            "identify",
            "figure",
        ],
    )
}

/// `(okay|alright|…)[,.]?\s+(the|i|let|…)` — a discourse marker followed by
/// a pronoun. Unlike the other branches this one starts with an alternative.
fn reason_discourse(text: &str, at: usize) -> Option<usize> {
    let at = match_alternatives(
        text,
        at,
        &[
            "okay", "alright", "hmm", "right", "so", "well", "first", "next", "now",
        ],
    )?;
    let at = usize::from(text[at..].starts_with(',') || text[at..].starts_with('.')) + at;
    let mut after_space = at;
    let mut saw_space = false;
    while let Some((ch, next)) = char_at(text, after_space) {
        if !is_space(ch) {
            break;
        }
        saw_space = true;
        after_space = next;
    }
    if !saw_space {
        return None;
    }
    match_alternatives(
        text,
        after_space,
        &["the", "i", "let", "so", "now", "this", "here"],
    )
}

/// The Python `_REASONING_PREFIX_RE`: one of the known chain-of-thought
/// openings at the start of a paragraph, followed by a word boundary.
fn starts_reasoning(paragraph: &str) -> bool {
    let mut after_space = 0;
    while let Some((ch, next)) = char_at(paragraph, after_space) {
        if !is_space(ch) {
            break;
        }
        after_space = next;
    }

    let end = if let Some(at) = literal_ci(paragraph, after_space, "the user ") {
        reason_the_user(paragraph, at)
    } else if let Some(at) = literal_ci(paragraph, after_space, "i ") {
        reason_i_verb(paragraph, at)
    } else if let Some(at) = literal_ci(paragraph, after_space, "let me ") {
        reason_let_me(paragraph, at)
    } else if let Some(at) = literal_ci(paragraph, after_space, "looking at ") {
        match_alternatives(paragraph, at, &["the", "this", "that"])
    } else if let Some(at) = reason_discourse(paragraph, after_space) {
        Some(at)
    } else if let Some(at) = literal_ci(paragraph, after_space, "based on ") {
        match_alternatives(paragraph, at, &["the", "this", "what", "context"])
    } else if let Some(at) = literal_ci(paragraph, after_space, "to ") {
        match_alternatives(
            paragraph,
            at,
            &["draft", "write", "reply", "respond", "summarize", "answer"],
        )
    } else {
        None
    };

    end.is_some_and(|end| word_boundary(paragraph, end))
}

/// Strip only a leading contiguous run of reasoning paragraphs.
fn strip_reasoning_prose(text: &str) -> String {
    if text.trim().is_empty() {
        return text.to_owned();
    }
    let paragraphs = split_paragraphs(text.trim());
    if paragraphs.len() <= 1 {
        return text.to_owned();
    }
    let mut first_keep = 0;
    for (index, paragraph) in paragraphs.iter().enumerate() {
        if starts_reasoning(paragraph) {
            first_keep = index + 1;
        } else {
            break;
        }
    }
    if first_keep == 0 {
        return text.to_owned();
    }
    let keep = &paragraphs[first_keep..];
    if keep.is_empty() {
        return text.to_owned();
    }
    keep.join("\n\n").trim().to_owned()
}

/// Find the delimiter a Qwen/prompt-echo block ends just before.
fn echo_cut(text: &str, from: usize, uppercase_heading: bool) -> Option<usize> {
    let mut at = from;
    while let Some(found) = text[at..].find("\n\n") {
        let cut = at + found;
        let after = &text[cut + 2..];
        if after.starts_with('#') {
            return Some(cut);
        }
        if after.starts_with("**")
            && (!uppercase_heading
                || after[2..]
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_uppercase()))
        {
            return Some(cut);
        }
        at = cut + 2;
    }
    None
}

/// Remove a start-anchored prompt-echo block, keeping its delimiter onward.
fn strip_echo_block(
    text: &str,
    prefix: &str,
    ignore_case: bool,
    uppercase_heading: bool,
) -> String {
    let end = if ignore_case {
        word_at(text, 0, prefix)
    } else {
        text.starts_with(prefix).then_some(prefix.len())
    };
    let Some(end) = end else {
        return text.to_owned();
    };
    match echo_cut(text, end, uppercase_heading) {
        Some(cut) => text[cut..].to_owned(),
        None => String::new(),
    }
}

/// Strip `<think>` blocks and the other wrappers from model output.
///
/// `prose` also removes untagged reasoning paragraphs; `prompt_echo` also
/// removes Qwen "Thinking Process:" blocks and leaked prompt echoes. The
/// defaults are `false` and `true`, matching the Python's signature.
#[must_use]
pub fn strip_think(text: &str, options: StripOptions) -> String {
    if text.is_empty() {
        return String::new();
    }

    let normalized = normalize_thinking_markup(text);
    let mut out = remove_all(&normalized, gemma_thought_open_at);
    out = replace_all(&out, attr_open_tag_at, || "<think>");
    out = replace_all(&out, attr_close_tag_at, || "</think>");

    // Forward-only block strip. One pass collapses nested and sequential
    // blocks without the old lazy-regex rescan (the ReDoS regression).
    let mut stripped = String::with_capacity(out.len());
    let mut pos = 0;
    while let Some(om) = find_from(&out, pos, open_tag_at) {
        let Some(cm) = find_from(&out, om.end, close_tag_at) else {
            break;
        };
        stripped.push_str(&out[pos..om.start]);
        pos = cm.end;
    }
    stripped.push_str(&out[pos..]);
    out = stripped;

    // A dangling opener takes everything after it; the source's
    // `<think...>[\s\S]*$` substitution.
    if let Some(open) = find_from(&out, 0, open_tag_at) {
        out.truncate(open.start);
    }
    out = remove_all(&out, orphan_tag_at);

    if options.prompt_echo {
        out = strip_echo_block(&out, "Thinking Process:", true, false);
        out = strip_echo_block(&out, "The user asks:", false, true);
        out = strip_echo_block(&out, "We need to", false, true);
    }
    if options.prose {
        out = strip_reasoning_prose(&out);
    }
    out.trim().to_owned()
}

/// The back-compat alias used by the deep-research code path.
#[must_use]
pub fn strip_thinking(text: &str) -> String {
    strip_think(text, StripOptions::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_closed_and_unclosed_think_blocks() {
        let cases = [
            ("Hello! <think> I am thinking.", "Hello!"),
            ("Sure.\n<think>\nLet me reconsider...", "Sure."),
            ("Sure.\n<thinking>\nLet me reconsider...", "Sure."),
            ("<think> unclosed from start", ""),
            ("   <thinking> thinking at start", ""),
            (
                "Hello! <think> closed </think> Here is the answer.",
                "Hello! Here is the answer.",
            ),
            (
                "Hello! <thinking> closed </thinking> Here is the answer.",
                "Hello! Here is the answer.",
            ),
            ("No tags here.", "No tags here."),
            ("Prefix text <think> trailing thoughts", "Prefix text"),
            (
                "Hello! <think> closed </think> Here is the answer. <think> unclosed",
                "Hello! Here is the answer.",
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(strip_thinking(input), expected, "input: {input:?}");
        }
    }

    #[test]
    fn handles_the_thought_spelling_and_nesting_quirk() {
        assert_eq!(
            strip_thinking("<thought>internal reasoning</thought>Final answer."),
            "Final answer."
        );
        // The lazy Python regex stops at the *first* closer, leaving `c`.
        assert_eq!(
            strip_thinking("<think>a<think>b</think>c</think>Answer."),
            "cAnswer."
        );
    }

    #[test]
    fn handles_gemma_four_channels() {
        assert_eq!(
            strip_thinking("<|channel>thought\ninternal reasoning<channel|>Final answer."),
            "Final answer."
        );
        assert_eq!(
            strip_thinking("<|channel>thought\n<channel|>Final answer."),
            "Final answer."
        );
        assert_eq!(
            strip_thinking(
                "<|channel>thought\ninternal reasoning<channel|><|channel>response\nFinal answer.<channel|>"
            ),
            "Final answer."
        );
    }

    #[test]
    fn canonicalizes_thought_markup_without_touching_lookalikes() {
        assert_eq!(
            normalize_thinking_markup("<thought>x</thought>"),
            "<think>x</think>"
        );
        assert_eq!(
            normalize_thinking_markup("<thoughtful>keep</thoughtful>"),
            "<thoughtful>keep</thoughtful>"
        );
        assert_eq!(
            normalize_thinking_markup("<thoughts>keep</thoughts>"),
            "<thoughts>keep</thoughts>"
        );
        assert_eq!(
            normalize_thinking_markup(
                "<|channel>thought\ninternal<channel|><|channel>response\nFinal.<channel|>"
            ),
            "<think>internal</think>\nFinal."
        );
    }

    #[test]
    fn normalizes_attributes_before_stripping() {
        assert_eq!(
            strip_thinking("<think time=\"0.4\">reasoning</think>Answer."),
            "Answer."
        );
        assert_eq!(strip_thinking("<thinking>x</thinking>Answer."), "Answer.");
        assert_eq!(strip_thinking("</think >orphan"), "orphan");
    }

    #[test]
    fn matches_python_ignore_case_folds() {
        // CPython's `re.IGNORECASE` folds KELVIN SIGN to `k` and the dotted I
        // to `i`, so both of these are real `<think>` tags to the source.
        assert_eq!(strip_thinking("<thin\u{212a}>x</thin\u{212a}>A"), "A");
        // Without the `>` neither opener nor closer is a tag, even though
        // the name still folds; pinned against the Python output.
        assert_eq!(
            strip_thinking("<thin\u{212a}x</thin\u{212a}>A"),
            "<thin\u{212a}xA"
        );
        assert_eq!(strip_thinking("<TH\u{130}NK>x</TH\u{130}NK>A"), "A");
        assert_eq!(
            strip_thinking("<t\u{17f}ink>x</t\u{17f}ink>A"),
            "<t\u{17f}ink>x</t\u{17f}ink>A"
        );
    }

    #[test]
    fn strips_qwen_and_prompt_echoes_but_can_be_told_not_to() {
        let qwen =
            "Thinking Process: Let me analyze this carefully.\n\n# Answer\n\nThe answer is 42.";
        assert_eq!(strip_thinking(qwen), "# Answer\n\nThe answer is 42.");
        let options = StripOptions {
            prompt_echo: false,
            ..StripOptions::default()
        };
        assert!(strip_think(qwen, options).starts_with("Thinking Process:"));
        assert_eq!(
            strip_thinking("The user asks: please do this.\n\n# Answer\n\ndone"),
            "# Answer\n\ndone"
        );
        assert_eq!(
            strip_thinking("We need to inspect the file.\n\n**Answer**\n\ndone"),
            "**Answer**\n\ndone"
        );
    }

    #[test]
    fn prose_stripping_never_destroys_the_answer() {
        let options = StripOptions {
            prose: true,
            ..StripOptions::default()
        };
        assert_eq!(
            strip_think("I need to draft a reply.\n\nThe answer is 42.", options),
            "The answer is 42."
        );
        let trailing = "Dear Alice,\n\nI will send the report by Friday.\n\nBest, Bob\n\nI need to keep this reply concise and professional.";
        let kept = strip_think(trailing, options);
        assert!(kept.contains("send the report by Friday"), "{kept}");
        assert!(kept.contains("Dear Alice"), "{kept}");
        assert_eq!(
            strip_think("Just a normal answer.", options),
            "Just a normal answer."
        );
    }

    #[test]
    fn prose_detection_honours_the_word_boundary() {
        let options = StripOptions {
            prose: true,
            ..StripOptions::default()
        };
        // "I need to reply" matches the `i need ... reply` branch, while
        // "i needlessly" must not match `i need` — the next char is a word
        // char, so the regex's trailing `\b` refuses it.
        assert_eq!(
            strip_think("I need to reply shortly.\n\nThe answer.", options),
            "The answer."
        );
        assert_eq!(
            strip_think("I'll reply shortly.\n\nThe answer.", options),
            "I'll reply shortly.\n\nThe answer."
        );
        assert_eq!(
            strip_think("i needlessly wander.\n\nThe answer.", options),
            "i needlessly wander.\n\nThe answer."
        );
    }

    #[test]
    fn a_flood_of_openers_is_linear() {
        // The Python regression tests use 16k–60k openers. 4k is enough to
        // expose a rescan in a debug build without making the suite slow.
        let hostile = "<think>".repeat(4_000);
        assert_eq!(strip_thinking(&hostile), "");
        let no_closer = "<think x".repeat(4_000);
        assert_eq!(strip_thinking(&no_closer), no_closer);
        let gemma = "<|channel>thought\n".repeat(4_000);
        assert_eq!(normalize_thinking_markup(&gemma), gemma);
        // A stale closer before the flood makes a whole-string "closer
        // present?" guard true, but no opener after it has a closer. The
        // trailing substitution still removes the bare closer itself.
        let stale = format!("<channel|>{}", "<|channel>thought\n".repeat(4_000));
        assert_eq!(
            normalize_thinking_markup(&stale),
            "<|channel>thought\n".repeat(4_000)
        );
    }
}
