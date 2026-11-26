//! Pure email decisions shared by the IMAP/SMTP layer and the web layer.
//!
//! This module ports the *decision* half of the Python email subsystem. Nothing
//! here opens a socket, reads a clock, reads a database or sends mail: callers
//! pass observed values in and apply the returned decision. That keeps every
//! security-sensitive choice testable with injected headers and checkpoints.
//!
//! The behaviours pinned here are:
//!
//! * duplicate default-account normalization that fails closed instead of
//!   silently choosing a winner (`core/database.py:1919-1979`);
//! * message threading and quote-boundary detection
//!   (`src/email_thread_parser.py:121-614`);
//! * inline image lookup by `Content-ID`, including the 415-equivalent refusal
//!   for a non-image media type (`routes/email_routes.py:3380-3429`);
//! * unsubscribe scan/execute/cleanup decisions, where only a mailto
//!   `List-Unsubscribe` is executable and a changed server-side header refuses
//!   the send (`routes/email_routes.py:546-685,2604-2722`);
//! * triage checkpoint decisions where the alert and its checkpoint are one
//!   atomic operation (`src/builtin_actions.py:159-217,2989-3050`).

#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{Display, Formatter},
};

// ─── Helpers ────────────────────────────────────────────────────────────────

/// `NULL` and the empty string are one legacy owner scope in SQL
/// (`COALESCE(owner, '')`).
fn normalized_owner(owner: Option<&str>) -> &str {
    owner.unwrap_or_default()
}

/// Python slices text by characters, not bytes.
fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Collapses every run of whitespace into a single space.
fn collapse_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_space {
                out.push(' ');
            }
            in_space = true;
        } else {
            out.push(ch);
            in_space = false;
        }
    }
    out.trim().to_owned()
}

/// Percent-decodes a URI component. Invalid UTF-8 is replaced, as Python's
/// `urllib.parse.unquote` does with its default errors policy.
fn percent_decode(value: &str, plus_is_space: bool) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hi = hex_value(bytes[i + 1]);
                let lo = hex_value(bytes[i + 2]);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push(hi * 16 + lo);
                    i += 3;
                    continue;
                }
                out.push(bytes[i]);
                i += 1;
            }
            b'+' if plus_is_space => {
                out.push(b' ');
                i += 1;
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// A URI scheme is a non-empty run of letters, digits, `+`, `-` or `.`
/// before the first colon.
fn uri_scheme(target: &str) -> Option<&str> {
    let colon = target.find(':')?;
    let scheme = &target[..colon];
    if !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        Some(scheme)
    } else {
        None
    }
}

// ─── T1603 — duplicate default normalization ───────────────────────────────

/// One email-account row relevant to the one-default-per-owner invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultAccountRow {
    /// Stable account id.
    pub id: String,
    /// Stored owner. `None` and `Some("")` are the same legacy scope.
    pub owner: Option<String>,
    /// Whether this row is marked as a default account.
    pub is_default: bool,
    /// Creation time as comparable text (SQL orders it lexicographically).
    /// `None` sorts after every present timestamp, as in Python's
    /// `CASE WHEN created_at IS NULL THEN 1 ELSE 0 END`.
    pub created_at: Option<String>,
}

/// Why default normalization refused to proceed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefaultError {
    /// Two defaults share one normalized owner scope: that is a race, not a
    /// legacy duplicate to be silently demoted.
    DuplicateDefault {
        /// Normalized owner scope (`""` for the legacy/unowned scope).
        owner: String,
        /// The default that sorts first under Python's ordering (the oldest).
        first_id: String,
        /// The later default that made the scope ambiguous.
        duplicate_id: String,
    },
}

impl Display for DefaultError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateDefault {
                owner,
                first_id,
                duplicate_id,
            } => write!(
                formatter,
                "duplicate default email account in owner scope {owner:?}: {first_id} and {duplicate_id}"
            ),
        }
    }
}

impl Error for DefaultError {}

/// The retained default id for each normalized owner scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultNormalization {
    /// Normalized owner scope → account id.
    pub defaults: BTreeMap<String, String>,
}

/// Normalizes legacy default markers, refusing ambiguous scopes.
///
/// Ported from `core/database.py::_migrate_email_account_default_invariant`,
/// which orders rows by `(COALESCE(owner, ''), created_at IS NULL, created_at,
/// id)`. Python demotes every later row in a scope and installs a unique index;
/// this pure decision instead fails closed when a scope already has a default,
/// so a race between two workers cannot be accepted by picking a winner.
///
/// # Errors
///
/// Returns [`DefaultError::DuplicateDefault`] when a normalized owner scope
/// contains more than one default account.
pub fn normalize_defaults(
    rows: &[DefaultAccountRow],
) -> Result<DefaultNormalization, DefaultError> {
    let mut defaults: Vec<(String, bool, String, String)> = rows
        .iter()
        .filter(|row| row.is_default)
        .map(|row| {
            (
                normalized_owner(row.owner.as_deref()).to_owned(),
                row.created_at.is_none(),
                row.created_at.clone().unwrap_or_default(),
                row.id.clone(),
            )
        })
        .collect();
    defaults.sort();

    let mut normalized = DefaultNormalization::default();
    for (owner, _missing_created_at, _created_at, id) in defaults {
        if let Some(first_id) = normalized.defaults.get(&owner) {
            return Err(DefaultError::DuplicateDefault {
                owner,
                first_id: first_id.clone(),
                duplicate_id: id,
            });
        }
        normalized.defaults.insert(owner, id);
    }
    Ok(normalized)
}

// ─── T1606 — threading and quote boundaries ────────────────────────────────

/// Largest body the Python thread parser is willing to examine.
pub const MAX_THREAD_TEXT_BYTES: usize = 200_000;

const WROTE_TOKENS: &[&str] = &[
    "wrote",
    "écrit",
    "escribió",
    "scrisse",
    "schrieb",
    "skrev",
    "schreef",
    "napisał",
    "написал",
    "napsal",
    "написа",
    "έγραψε",
    "katselivat",
    "napisao",
    "написав",
    "napisała",
    "napisali",
    "hat geschrieben",
    "kirjoitti",
    "написала",
    "escreveu",
];

const FROM_KEYS: &[&str] = &[
    "from",
    "från",
    "von",
    "de",
    "da",
    "от",
    "od",
    "van",
    "差出人",
    "发件人",
    "寄件人",
    "lähettäjä",
    "avsender",
    "pošiljatelj",
    "frá",
];
const SENT_KEYS: &[&str] = &[
    "sent",
    "skickat",
    "gesendet",
    "envoyée",
    "envoye",
    "inviato",
    "enviado",
    "verzonden",
    "отправлено",
    "wysłane",
    "date",
    "送信日時",
    "发送时间",
    "寄件日期",
    "sendt",
    "lähetetty",
    "tarih",
    "datum",
    "data",
];
const SUBJECT_KEYS: &[&str] = &[
    "subject",
    "ämne",
    "betreff",
    "objet",
    "oggetto",
    "asunto",
    "onderwerp",
    "тема",
    "temat",
    "件名",
    "主题",
    "主旨",
    "emne",
    "aihe",
    "konu",
];
const TO_KEYS: &[&str] = &[
    "to",
    "till",
    "an",
    "à",
    "a",
    "voor",
    "para",
    "naar",
    "кому",
    "do",
    "宛先",
    "收件人",
    "komu",
];
const CC_KEYS: &[&str] = &["cc", "bcc", "kopie", "skrytá kopie", "копия"];
const OTHER_HEADER_KEYS: &[&str] = &["importance", "priority"];

/// The different ways a quoted turn can start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteBoundaryKind {
    /// An `On <date>, <sender> wrote:` attribution line (localized variants
    /// included).
    Attribution,
    /// An `----- Original Message -----` style delimiter.
    OriginalMessage,
    /// An Outlook `From: … / Sent: …` header block.
    OutlookHeader,
    /// A CJK-style attribution line (`2026年5月11日 <a@b>:` and friends).
    CjkAttribution,
    /// A leading `>` prefix on a plaintext line.
    QuotePrefix,
}

/// The first boundary where quoted material starts in a message body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuoteBoundary {
    /// Which boundary pattern was found.
    pub kind: QuoteBoundaryKind,
    /// Zero-based line index of the boundary.
    pub line: usize,
    /// Number of leading `>` markers on that line.
    pub depth: usize,
    /// Sender/date chip extracted from the attribution, when present.
    pub meta: Option<String>,
}

/// One turn of a threaded conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadTurn {
    /// `0` is the newest reply; larger values are deeper quoted turns.
    pub level: usize,
    /// Escaped body of this turn, with newlines rendered as `<br>`.
    pub body_html: String,
    /// Sender/date chip for a quoted turn, if the boundary carried one.
    pub meta: Option<String>,
}

fn quote_prefix_len(line: &str) -> usize {
    let bytes = line.as_bytes();
    let mut i = 0;
    let mut count = 0;
    while i < bytes.len() && bytes[i] == b'>' {
        count += 1;
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    count
}

fn strip_quote_prefix(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i] == b'>' {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    line[i..].to_owned()
}

/// Drops Outlook's duplicated `<mailto:…>` / `<http…>` decorations without an
/// HTML parser. A decoration never contains another `<`.
fn strip_angle_decorations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (open, _) in text.match_indices('<') {
        if open < cursor {
            continue;
        }
        let Some(relative_close) = text[open + 1..].find('>') else {
            continue;
        };
        let close = open + 1 + relative_close;
        let inner = text[open + 1..close].to_ascii_lowercase();
        if inner.starts_with("mailto:")
            || inner.starts_with("http://")
            || inner.starts_with("https://")
        {
            out.push_str(&text[cursor..open]);
            cursor = close + 1;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn normalize_thread_text(text: &str) -> String {
    let stripped = strip_angle_decorations(text);
    let mut lines = Vec::new();
    let mut blank_run = 0;
    for line in stripped.lines() {
        let line = line.trim_end_matches(|ch: char| ch.is_whitespace());
        if line.is_empty() {
            blank_run += 1;
            // Python collapses three or more newlines into two.
            if blank_run > 1 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        lines.push(line);
    }
    lines.join("\n")
}

fn is_gmail_attribution(line: &str) -> bool {
    let lower = line.to_lowercase();
    lower.starts_with("on ") && lower.trim_end().ends_with(':') && contains_wrote_token(&lower)
}

fn contains_wrote_token(lower: &str) -> bool {
    WROTE_TOKENS.iter().any(|token| {
        lower
            .match_indices(token)
            .any(|(at, _)| at > 0 && lower.as_bytes()[at - 1].is_ascii_whitespace())
    })
}

fn is_original_delimiter(line: &str) -> bool {
    const LABELS: &[&str] = &[
        "original message",
        "forwarded message",
        "ursprüngliche nachricht",
        "mensaje original",
        "messaggio originale",
        "message d'origine",
        "oorspronkelijk bericht",
        "original meddelande",
        "原文",
        "原始邮件",
        "転送",
    ];
    let lower = line.to_lowercase();
    let Some(label) = LABELS.iter().find(|label| lower.contains(**label)) else {
        return false;
    };
    let Some(at) = lower.find(label) else {
        return false;
    };
    let is_rule = |part: &str| {
        let mut count = 0;
        let mut only_rule_chars = true;
        for ch in part.chars() {
            if matches!(ch, '-' | '_' | '=') {
                count += 1;
            } else if !ch.is_whitespace() {
                only_rule_chars = false;
            }
        }
        only_rule_chars && count >= 3
    };
    is_rule(&line[..at]) && is_rule(&line[at + label.len()..])
}

fn is_cjk_attribution(line: &str) -> bool {
    const MARKERS: &[&str] = &[
        "写道",
        "のメッセージ",
        "さんは書きました",
        "さんはお書ききました",
        "に書きました",
        "님이 작성",
        "님이 작성한 내용",
    ];
    let trimmed = line.trim();
    if !(trimmed.ends_with(':') || trimmed.ends_with('：')) {
        return false;
    }
    if MARKERS.iter().any(|marker| trimmed.contains(marker)) {
        return true;
    }
    trimmed.contains('@')
        && trimmed.chars().any(|ch| ch.is_ascii_digit())
        && (trimmed.contains('年') || trimmed.contains('/'))
}

fn classify_attribution(line: &str) -> Option<QuoteBoundaryKind> {
    if is_original_delimiter(line) {
        Some(QuoteBoundaryKind::OriginalMessage)
    } else if is_gmail_attribution(line) {
        Some(QuoteBoundaryKind::Attribution)
    } else if is_cjk_attribution(line) {
        Some(QuoteBoundaryKind::CjkAttribution)
    } else {
        None
    }
}

fn header_value<'a>(line: &'a str, keys: &[&str]) -> Option<&'a str> {
    let colon = line.find(':')?;
    let key = line[..colon].trim().to_lowercase();
    if !keys.iter().any(|known| *known == key) {
        return None;
    }
    let value = line[colon + 1..].trim();
    if value.is_empty() { None } else { Some(value) }
}

fn is_header_key(line: &str) -> bool {
    [
        FROM_KEYS,
        SENT_KEYS,
        SUBJECT_KEYS,
        TO_KEYS,
        CC_KEYS,
        OTHER_HEADER_KEYS,
    ]
    .iter()
    .any(|keys| header_value(line, keys).is_some())
}

/// Exclusive end of an Outlook header block starting at `start`, or `start`
/// when the lines do not form one.
fn outlook_header_end(lines: &[String], levels: &[usize], start: usize) -> usize {
    if start >= lines.len() {
        return start;
    }
    let base = levels[start];
    if header_value(lines[start].trim(), FROM_KEYS).is_none() {
        return start;
    }
    let mut found_sent = false;
    let mut j = start + 1;
    while j < lines.len() && j < start + 6 && levels[j] == base {
        let line = lines[j].trim();
        if line.is_empty() {
            j += 1;
            continue;
        }
        if header_value(line, SENT_KEYS).is_some() {
            found_sent = true;
            break;
        }
        if !is_header_key(line) {
            return start;
        }
        j += 1;
    }
    if !found_sent {
        return start;
    }
    j = start + 1;
    while j < lines.len() && levels[j] == base {
        let line = lines[j].trim();
        if line.is_empty() {
            j += 1;
            break;
        }
        if !is_header_key(line) {
            break;
        }
        j += 1;
    }
    j
}

fn gmail_meta(flat: &str) -> Option<String> {
    let lower = flat.to_lowercase();
    if !lower.starts_with("on ") {
        return None;
    }
    let token = WROTE_TOKENS
        .iter()
        .filter(|token| lower.contains(**token))
        .max_by_key(|token| token.len())?;
    let at = lower.rfind(token)?;
    if !lower[at + token.len()..].trim_start().starts_with(':') {
        return None;
    }
    let date_and_who = flat[3..at].trim();
    if let Some(comma) = date_and_who.rfind(", ") {
        let date = date_and_who[..comma].trim();
        let who = date_and_who[comma + 2..].trim();
        if !who.is_empty() {
            return Some(format!("{who} · {date}"));
        }
    }
    (!date_and_who.is_empty()).then(|| date_and_who.to_owned())
}

/// Pulls a `<sender> · <date>` chip out of attribution lines.
fn extract_meta(lines: &[String]) -> Option<String> {
    let mut from = None;
    let mut sent = None;
    for line in lines {
        if from.is_none() {
            from = header_value(line.trim(), FROM_KEYS).map(ToOwned::to_owned);
        }
        if sent.is_none() {
            sent = header_value(line.trim(), SENT_KEYS).map(ToOwned::to_owned);
        }
    }
    if let (Some(from), Some(sent)) = (from, sent) {
        return Some(format!("{from} · {sent}"));
    }
    let joined = collapse_whitespace(&lines.join(" "));
    if let Some(meta) = gmail_meta(&joined) {
        return Some(meta);
    }
    (!joined.is_empty()).then_some(joined)
}

/// Finds the first quote boundary in a body. HTML is handled separately by
/// [`is_html_quote_container`] on a parsed DOM; this function works on text.
#[must_use]
pub fn first_quote_boundary(text: &str) -> Option<QuoteBoundary> {
    if text.is_empty() || text.len() > MAX_THREAD_TEXT_BYTES {
        return None;
    }
    let normalized = normalize_thread_text(text);
    let lines: Vec<String> = normalized.lines().map(ToOwned::to_owned).collect();
    let levels: Vec<usize> = lines.iter().map(|line| quote_prefix_len(line)).collect();
    let stripped: Vec<String> = lines
        .iter()
        .zip(&levels)
        .map(|(line, &level)| {
            if level > 0 {
                strip_quote_prefix(line)
            } else {
                line.clone()
            }
        })
        .collect();

    for (i, line) in stripped.iter().enumerate() {
        if levels[i] > 0 {
            return Some(QuoteBoundary {
                kind: QuoteBoundaryKind::QuotePrefix,
                line: i,
                depth: levels[i],
                meta: None,
            });
        }
        let outlook_end = outlook_header_end(&stripped, &levels, i);
        let kind = classify_attribution(line)
            .or_else(|| (outlook_end > i).then_some(QuoteBoundaryKind::OutlookHeader));
        if let Some(kind) = kind {
            let end = if kind == QuoteBoundaryKind::OutlookHeader {
                outlook_end
            } else {
                i + 1
            };
            return Some(QuoteBoundary {
                kind,
                line: i,
                depth: 0,
                meta: extract_meta(&stripped[i..end]),
            });
        }
    }
    None
}

/// True when a DOM element is one of the quote wrappers the Python HTML
/// parser recognizes (`<blockquote>`, Gmail, Yahoo, Apple Mail, Outlook,
/// Thunderbird).
#[must_use]
pub fn is_html_quote_container(
    name: &str,
    classes: &[&str],
    id: Option<&str>,
    kind: Option<&str>,
) -> bool {
    let name = name.to_ascii_lowercase();
    let class_text = classes.join(" ").to_ascii_lowercase();
    name == "blockquote"
        || class_text.contains("gmail_quote")
        || class_text.contains("yahoo_quoted")
        || class_text.contains("moz-cite-prefix")
        || class_text.contains("outlookmessageheader")
        || class_text.contains("wordsection1")
        || id == Some("divRplyFwdMsg")
        || (name == "div" && kind.is_some_and(|value| value.eq_ignore_ascii_case("cite")))
}

fn escape_thread_body(text: &str) -> String {
    let escaped = text
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    let mut out = String::with_capacity(escaped.len());
    let mut cursor = 0;
    loop {
        let http = escaped[cursor..].find("http://").map(|at| cursor + at);
        let https = escaped[cursor..].find("https://").map(|at| cursor + at);
        let Some(start) = (match (http, https) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }) else {
            break;
        };
        out.push_str(&escaped[cursor..start]);
        let end = escaped[start..]
            .find(|ch: char| ch.is_whitespace() || ch == '<' || ch == '"')
            .map_or(escaped.len(), |at| start + at);
        let url = &escaped[start..end];
        out.push_str("<a href=\"");
        out.push_str(url);
        out.push_str("\" target=\"_blank\" rel=\"noopener\">");
        out.push_str(url);
        out.push_str("</a>");
        cursor = end;
    }
    out.push_str(&escaped[cursor..]);
    out.replace('\n', "<br>")
}

fn flush_turn(
    turns: &mut Vec<ThreadTurn>,
    buffer: &mut Vec<String>,
    level: usize,
    pending_meta: &mut Option<String>,
) {
    if buffer.is_empty() {
        return;
    }
    let body = buffer.join("\n");
    let body = body.trim_end().to_owned();
    if !body.is_empty() || level > 0 {
        turns.push(ThreadTurn {
            level,
            body_html: escape_thread_body(&body),
            meta: pending_meta.take(),
        });
    }
    buffer.clear();
    *pending_meta = None;
}

fn lookahead_content_base(levels: &[usize], stripped: &[String], start: usize) -> Option<usize> {
    let mut j = start;
    while j < levels.len() && stripped[j].trim().is_empty() {
        j += 1;
    }
    levels.get(j).copied()
}

/// Splits a plaintext message into reply turns.
///
/// Each attribution marker or `>` level increase is one conversation step,
/// except that an attribution immediately followed by a deeper `>` block is
/// the same step as that block (the classic `On X wrote:\n> quoted` pattern).
/// Returns `None` for an oversized, empty or completely unquoted body, and for
/// a single level-0 turn, matching `email_thread_parser.py`.
#[must_use]
pub fn parse_text_thread(text: &str) -> Option<Vec<ThreadTurn>> {
    if text.is_empty() || text.len() > MAX_THREAD_TEXT_BYTES {
        return None;
    }
    let normalized = normalize_thread_text(text);
    let lines: Vec<String> = normalized.lines().map(ToOwned::to_owned).collect();
    let levels: Vec<usize> = lines.iter().map(|line| quote_prefix_len(line)).collect();
    let stripped: Vec<String> = lines
        .iter()
        .zip(&levels)
        .map(|(line, &level)| {
            if level > 0 {
                strip_quote_prefix(line)
            } else {
                line.clone()
            }
        })
        .collect();

    let has_quotes = levels.iter().any(|&level| level > 0);
    let has_attribution = stripped.iter().enumerate().any(|(i, line)| {
        classify_attribution(line).is_some() || outlook_header_end(&stripped, &levels, i) > i
    });
    if !has_quotes && !has_attribution {
        return None;
    }

    let mut turns = Vec::new();
    let mut buffer = Vec::new();
    let mut current_level = 0;
    let mut pending_meta = None;
    let mut depth_at_base = BTreeMap::from([(0, 0)]);
    let mut depth = 0;
    let mut previous_base = 0;
    let mut i = 0;

    while i < lines.len() {
        let base = levels[i];
        if base > previous_base {
            flush_turn(&mut turns, &mut buffer, current_level, &mut pending_meta);
            for level in (previous_base + 1)..=base {
                depth += 1;
                depth_at_base.insert(level, depth);
            }
            current_level = depth;
        } else if base < previous_base {
            flush_turn(&mut turns, &mut buffer, current_level, &mut pending_meta);
            depth = depth_at_base.get(&base).copied().unwrap_or(base);
            depth_at_base.retain(|level, _| *level <= base);
            current_level = depth;
        }
        previous_base = base;

        let outlook_end = outlook_header_end(&stripped, &levels, i);
        let kind = classify_attribution(&stripped[i])
            .or_else(|| (outlook_end > i).then_some(QuoteBoundaryKind::OutlookHeader));
        if let Some(kind) = kind {
            let mut attribution_end = outlook_end.max(i + 1);
            let mut meta_lines = stripped[i..attribution_end].to_vec();
            if kind == QuoteBoundaryKind::OriginalMessage {
                let mut j = attribution_end;
                while j < lines.len() && levels[j] == base && stripped[j].trim().is_empty() {
                    j += 1;
                }
                if j < lines.len() && levels[j] == base {
                    let nested_end = outlook_header_end(&stripped, &levels, j);
                    if nested_end > j {
                        meta_lines.extend_from_slice(&stripped[j..nested_end]);
                        attribution_end = nested_end;
                    }
                }
            }
            let meta = extract_meta(&meta_lines)
                .or_else(|| meta_lines.first().map(|line| line.trim().to_owned()))
                .filter(|value| !value.is_empty());
            let next_base = lookahead_content_base(&levels, &stripped, attribution_end);
            flush_turn(&mut turns, &mut buffer, current_level, &mut pending_meta);
            if next_base.is_some_and(|next| next > base) {
                pending_meta = meta;
            } else {
                depth += 1;
                depth_at_base.insert(base, depth);
                current_level = depth;
                pending_meta = meta;
            }
            i = attribution_end;
            continue;
        }

        buffer.push(stripped[i].clone());
        i += 1;
    }
    flush_turn(&mut turns, &mut buffer, current_level, &mut pending_meta);

    if turns.is_empty() || (turns.len() == 1 && turns[0].level == 0) {
        return None;
    }
    Some(turns)
}

// ─── T1608 — inline image by Content-ID ────────────────────────────────────

/// Why an inline image lookup was refused. These mirror the HTTP statuses of
/// the Python route: 400, 415 and 404 respectively.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineImageRefusal {
    /// No usable Content-ID was supplied (400).
    MissingContentId,
    /// The part with that Content-ID is not an image (415).
    NotAnImage,
    /// No part carries that Content-ID (404).
    NotFound,
}

impl Display for InlineImageRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingContentId => formatter.write_str("missing image Content-ID"),
            Self::NotAnImage => formatter.write_str("Content-ID is not an image"),
            Self::NotFound => formatter.write_str("inline image not found"),
        }
    }
}

impl Error for InlineImageRefusal {}

/// A MIME part as seen by the inline-image decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MimePartRef {
    /// `Content-ID` header value, with or without angle brackets.
    pub content_id: Option<String>,
    /// MIME media type, e.g. `image/png`.
    pub content_type: String,
    /// Whether this part has children.
    pub is_multipart: bool,
    /// `Content-Disposition` header value.
    pub disposition: String,
    /// Whether the part has a filename (relevant for attached messages).
    pub has_filename: bool,
}

/// The part chosen for an inline image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineImage {
    /// Index among the candidate parts (the index used for extraction).
    pub part_index: usize,
    /// Media type to serve.
    pub content_type: String,
}

/// Normalizes a Content-ID the way the Python route does: trim and strip one
/// pair of surrounding angle brackets.
fn normalized_cid(value: &str) -> &str {
    let value = value.trim();
    value
        .strip_prefix('<')
        .and_then(|v| v.strip_suffix('>'))
        .unwrap_or(value)
}

/// Selects an inline MIME image by Content-ID.
///
/// Multipart containers and non-attachment `text/plain` / `text/html` parts
/// are skipped before the Content-ID comparison, exactly as in
/// `routes/email_routes.py:3401-3424`; skipping does not advance the
/// extraction index. A matching part whose media type is not `image/*` is a
/// 415-equivalent refusal, never a served file.
///
/// # Errors
///
/// Returns [`InlineImageRefusal::MissingContentId`] for a blank requested id,
/// [`InlineImageRefusal::NotAnImage`] for a matching non-image part, and
/// [`InlineImageRefusal::NotFound`] when no candidate matches.
pub fn select_inline_image(
    parts: &[MimePartRef],
    requested_cid: &str,
) -> Result<InlineImage, InlineImageRefusal> {
    let wanted = normalized_cid(requested_cid);
    if wanted.is_empty() {
        return Err(InlineImageRefusal::MissingContentId);
    }

    let mut index = 0;
    for part in parts {
        let media_type = part.content_type.to_ascii_lowercase();
        let attached_email = media_type == "message/rfc822"
            && (part.disposition.to_ascii_lowercase().contains("attachment") || part.has_filename);
        if part.is_multipart && !attached_email {
            continue;
        }
        if matches!(media_type.as_str(), "text/plain" | "text/html")
            && !part.disposition.to_ascii_lowercase().contains("attachment")
        {
            continue;
        }
        if part.content_id.as_deref().map(normalized_cid) != Some(wanted) {
            index += 1;
            continue;
        }
        if !media_type.starts_with("image/") {
            return Err(InlineImageRefusal::NotAnImage);
        }
        return Ok(InlineImage {
            part_index: index,
            content_type: part.content_type.clone(),
        });
    }
    Err(InlineImageRefusal::NotFound)
}

// ─── T1617 — unsubscribe scan / execute / cleanup ──────────────────────────

/// One parsed `List-Unsubscribe` method. The variant is the executable flag:
/// a web URL can never be sent as mail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnsubscribeMethod {
    /// A mailto address, which is the only auto-executable kind.
    Mailto {
        /// Address to send to.
        target: String,
        /// Subject captured from the mailto query.
        subject: String,
        /// Body captured from the mailto query.
        body: String,
    },
    /// An HTTP(S) link: evidence for review, never auto-executed.
    Url {
        /// The exact URL from the header.
        target: String,
    },
}

impl UnsubscribeMethod {
    /// Lowercase kind name used by deduplication and callers.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Mailto { .. } => "mailto",
            Self::Url { .. } => "url",
        }
    }

    /// Only mailto methods can be executed by the mail flow.
    #[must_use]
    pub const fn executable(&self) -> bool {
        matches!(self, Self::Mailto { .. })
    }

    /// The target address or URL.
    #[must_use]
    pub const fn target(&self) -> &str {
        match self {
            Self::Mailto { target, .. } | Self::Url { target } => target.as_str(),
        }
    }
}

fn query_value(query: &str, wanted: &str) -> Option<String> {
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(key, true).eq_ignore_ascii_case(wanted) {
            return Some(percent_decode(value, true));
        }
    }
    None
}

/// Parses an RFC `List-Unsubscribe` header into reviewable methods.
///
/// Only mailto entries are executable; HTTP(S) entries are retained as
/// evidence but can never be auto-executed. Addresses containing CR or LF
/// after decoding are dropped, and duplicate targets (case-insensitive) are
/// ignored.
#[must_use]
pub fn parse_list_unsubscribe_header(raw: Option<&str>) -> Vec<UnsubscribeMethod> {
    let raw = raw.unwrap_or("").trim();
    if raw.is_empty() {
        return Vec::new();
    }

    let mut pieces = Vec::new();
    let mut rest = raw;
    while let Some(open) = rest.find('<') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('>') else {
            break;
        };
        pieces.push(&after[..close]);
        rest = &after[close + 1..];
    }
    if pieces.is_empty() {
        pieces.extend(
            raw.split(',')
                .map(str::trim)
                .filter(|piece| !piece.is_empty()),
        );
    }

    let mut methods = Vec::new();
    let mut seen = BTreeSet::new();
    for piece in pieces {
        let target = piece
            .trim()
            .trim_matches(|ch| ch == '<' || ch == '>')
            .trim();
        if target.is_empty() || !seen.insert(target.to_ascii_lowercase()) {
            continue;
        }
        let Some(scheme) = uri_scheme(target) else {
            continue;
        };
        match scheme.to_ascii_lowercase().as_str() {
            "mailto" => {
                let after_scheme = &target[scheme.len() + 1..];
                let cut = after_scheme.find(['?', '#']).unwrap_or(after_scheme.len());
                let address = percent_decode(&after_scheme[..cut], false);
                let address = address.trim();
                if address.is_empty() || address.contains('\r') || address.contains('\n') {
                    continue;
                }
                let query = after_scheme[cut..]
                    .strip_prefix('?')
                    .unwrap_or("")
                    .split('#')
                    .next()
                    .unwrap_or("");
                let mut subject =
                    query_value(query, "subject").unwrap_or_else(|| "unsubscribe".to_owned());
                let mut body =
                    query_value(query, "body").unwrap_or_else(|| "unsubscribe".to_owned());
                subject = collapse_whitespace(&subject.replace('\n', " "));
                body = body.replace("\r\n", "\n").replace('\r', "\n");
                let subject = truncate_chars(&subject, 200);
                let body = truncate_chars(body.trim(), 1000);
                let subject = if subject.is_empty() {
                    "unsubscribe".to_owned()
                } else {
                    subject
                };
                let body = if body.is_empty() {
                    "unsubscribe".to_owned()
                } else {
                    body
                };
                methods.push(UnsubscribeMethod::Mailto {
                    target: address.to_owned(),
                    subject,
                    body,
                });
            }
            "http" | "https" => methods.push(UnsubscribeMethod::Url {
                target: target.to_owned(),
            }),
            _ => {}
        }
    }
    methods
}

/// A cached spam verdict, injected by the caller (no database access here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpamSignal<'a> {
    /// Whether the message was previously classified as spam.
    pub is_spam: bool,
    /// Operator-visible reason for that classification.
    pub reason: &'a str,
}

/// Header values used for the unsubscribe candidate score.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct UnsubscribeSignals<'a> {
    /// Message UID from the list operation.
    pub uid: &'a str,
    /// Folder the message was found in.
    pub folder: &'a str,
    /// `Message-ID` header.
    pub message_id: &'a str,
    /// Decoded `Subject` header.
    pub subject: &'a str,
    /// Decoded `From` header.
    pub from: &'a str,
    /// Decoded `List-Id` header.
    pub list_id: &'a str,
    /// `Precedence` header.
    pub precedence: &'a str,
    /// `Auto-Submitted` header.
    pub auto_submitted: &'a str,
    /// Optional cached spam verdict.
    pub spam: Option<SpamSignal<'a>>,
}

/// A reviewable unsubscribe candidate produced by a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeCandidate {
    /// Message UID.
    pub uid: String,
    /// Folder the message was found in.
    pub folder: String,
    /// `Message-ID` header.
    pub message_id: String,
    /// Subject shown for review.
    pub subject: String,
    /// Display name from `From`.
    pub from_name: String,
    /// Address from `From`.
    pub from_address: String,
    /// `List-Id` header.
    pub list_id: String,
    /// Review score, capped at 100.
    pub score: u8,
    /// At most five human-readable reasons for the score.
    pub reasons: Vec<String>,
    /// All parsed methods.
    pub methods: Vec<UnsubscribeMethod>,
    /// Whether any method is executable.
    pub can_execute: bool,
    /// First executable method, else the first parsed method.
    pub recommended_method: Option<UnsubscribeMethod>,
    /// Reason from a cached spam verdict.
    pub spam_reason: String,
}

fn parse_address(raw: &str) -> (String, String) {
    let raw = raw.trim();
    if let Some(open) = raw.find('<')
        && let Some(close) = raw[open + 1..].find('>')
    {
        let address = raw[open + 1..open + 1 + close].trim().to_owned();
        let name = raw[..open].trim().trim_matches('"').trim().to_owned();
        return (name, address);
    }
    (String::new(), raw.to_owned())
}

fn contains_word(text: &str, word: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let boundary = |ch: Option<char>| ch.is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
    let mut cursor = 0;
    while let Some(at) = lower[cursor..].find(word) {
        let start = cursor + at;
        let end = start + word.len();
        if boundary(lower[..start].chars().next_back()) && boundary(lower[end..].chars().next()) {
            return true;
        }
        cursor = start + 1;
    }
    false
}

fn is_promotional_subject(subject: &str) -> bool {
    [
        "unsubscribe",
        "newsletter",
        "sale",
        "discount",
        "offer",
        "promo",
        "limited time",
    ]
    .iter()
    .any(|word| contains_word(subject, word))
}

/// Scores a message for unsubscribe review.
///
/// A header is mandatory: without any parsed method the result is `None`.
/// The score additions and reasons mirror
/// `routes/email_routes.py:597-647` exactly.
#[must_use]
pub fn unsubscribe_candidate(
    signals: UnsubscribeSignals<'_>,
    unsubscribe_header: Option<&str>,
) -> Option<UnsubscribeCandidate> {
    let methods = parse_list_unsubscribe_header(unsubscribe_header);
    if methods.is_empty() {
        return None;
    }
    let mut score = 45u8;
    let mut reasons = vec!["has unsubscribe header".to_owned()];
    if !signals.list_id.is_empty() {
        score += 20;
        reasons.push("mailing-list header".to_owned());
    }
    let precedence = signals.precedence.trim().to_ascii_lowercase();
    if matches!(precedence.as_str(), "bulk" | "junk" | "list") {
        score += 20;
        reasons.push(format!("precedence={precedence}"));
    }
    let auto_submitted = signals.auto_submitted.trim().to_ascii_lowercase();
    if !auto_submitted.is_empty() && auto_submitted != "no" {
        score += 10;
        reasons.push(format!("auto-submitted={auto_submitted}"));
    }
    let spam_reason = signals
        .spam
        .filter(|spam| spam.is_spam)
        .map(|spam| {
            score = score.saturating_add(35);
            let reason = if spam.reason.is_empty() {
                "previously classified as spam"
            } else {
                spam.reason
            };
            reasons.push(reason.to_owned());
            reason.to_owned()
        })
        .unwrap_or_default();
    if is_promotional_subject(signals.subject) {
        score = score.saturating_add(10);
        reasons.push("promotional subject".to_owned());
    }
    let can_execute = methods.iter().any(UnsubscribeMethod::executable);
    let recommended_method = methods
        .iter()
        .find(|method| method.executable())
        .or_else(|| methods.first())
        .cloned();
    let (from_name, from_address) = parse_address(signals.from);
    reasons.truncate(5);
    Some(UnsubscribeCandidate {
        uid: signals.uid.to_owned(),
        folder: signals.folder.to_owned(),
        message_id: signals.message_id.to_owned(),
        subject: signals.subject.to_owned(),
        from_name,
        from_address,
        list_id: signals.list_id.to_owned(),
        score: score.min(100),
        reasons,
        methods,
        can_execute,
        recommended_method,
        spam_reason,
    })
}

/// A deduplicated candidate with its collapsed UID set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupedCandidate {
    /// The representative candidate (highest-scoring member wins the fields).
    pub candidate: UnsubscribeCandidate,
    /// Number of candidates collapsed into this entry.
    pub duplicate_count: usize,
    /// UIDs of every collapsed candidate, in scan order.
    pub duplicate_uids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum DedupeKey {
    List(String, String),
    Method(String, String),
    Sender(String, String),
}

fn dedupe_key(candidate: &UnsubscribeCandidate) -> DedupeKey {
    let list_id = candidate.list_id.trim().to_ascii_lowercase();
    let method = candidate.recommended_method.as_ref();
    let target = method
        .map_or("", UnsubscribeMethod::target)
        .trim()
        .to_ascii_lowercase();
    let sender = candidate.from_address.trim().to_ascii_lowercase();
    if !list_id.is_empty() {
        let tie = if target.is_empty() { sender } else { target };
        DedupeKey::List(list_id, tie)
    } else if !target.is_empty() {
        DedupeKey::Method(
            method
                .map_or("", UnsubscribeMethod::kind)
                .to_ascii_lowercase(),
            target,
        )
    } else {
        DedupeKey::Sender(sender, candidate.subject.trim().to_ascii_lowercase())
    }
}

/// Collapses repeated mailings of the same list, keeping the highest-scoring
/// candidate's fields and the union of UIDs.
#[must_use]
pub fn dedupe_unsubscribe_candidates(candidates: &[UnsubscribeCandidate]) -> Vec<DedupedCandidate> {
    let mut deduped: BTreeMap<DedupeKey, DedupedCandidate> = BTreeMap::new();
    for candidate in candidates {
        let key = dedupe_key(candidate);
        let Some(existing) = deduped.get_mut(&key) else {
            deduped.insert(
                key,
                DedupedCandidate {
                    candidate: candidate.clone(),
                    duplicate_count: 1,
                    duplicate_uids: vec![candidate.uid.clone()],
                },
            );
            continue;
        };
        existing.duplicate_count += 1;
        if !candidate.uid.is_empty() {
            existing.duplicate_uids.push(candidate.uid.clone());
        }
        if candidate.score > existing.candidate.score {
            let count = existing.duplicate_count;
            let uids = existing.duplicate_uids.clone();
            existing.candidate = candidate.clone();
            existing.duplicate_count = count;
            existing.duplicate_uids = uids;
        }
    }
    deduped.into_values().collect()
}

/// What the caller selected from a scan. There is deliberately no address
/// field: the send target can only come from a freshly read server header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnsubscribeSelection {
    /// Index into the mailto methods of the scan result.
    pub method_index: usize,
}

/// The outbound mail the execute decision authorizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsubscribeSend {
    /// Address from the re-read header.
    pub target: String,
    /// Subject from the re-read header.
    pub subject: String,
    /// Body from the re-read header.
    pub body: String,
}

/// Why an unsubscribe execution was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsubscribeRefusal {
    /// The re-read message has no `List-Unsubscribe` header.
    NoHeader,
    /// The re-read header offers only web links, which are never auto-sent.
    WebOnly,
    /// The mailto address is blank or contains a CR/LF injection.
    InvalidAddress,
    /// The header changed between the scan and the re-read: fail closed.
    HeaderChanged,
}

impl Display for UnsubscribeRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHeader => formatter.write_str("No unsubscribe header found for this email"),
            Self::WebOnly => formatter
                .write_str("This email only has web unsubscribe links; open manually for now"),
            Self::InvalidAddress => formatter.write_str("Invalid unsubscribe address"),
            Self::HeaderChanged => {
                formatter.write_str("List-Unsubscribe header changed before execution")
            }
        }
    }
}

impl Error for UnsubscribeRefusal {}

/// Decides one unsubscribe execution from server-owned data only.
///
/// The header remembered by the scan and the header re-read from the server
/// must agree; otherwise the decision refuses. Methods are parsed from the
/// re-read header alone, mailto methods are selected by index, and any
/// client-supplied address is structurally absent from this API.
///
/// # Errors
///
/// Returns [`UnsubscribeRefusal::HeaderChanged`] when the two headers differ,
/// [`UnsubscribeRefusal::NoHeader`] or [`UnsubscribeRefusal::WebOnly`] when no
/// executable mailto method exists, and
/// [`UnsubscribeRefusal::InvalidAddress`] for an unusable target.
pub fn execute_unsubscribe_decision(
    scanned_header: Option<&str>,
    fresh_header: Option<&str>,
    selection: UnsubscribeSelection,
) -> Result<UnsubscribeSend, UnsubscribeRefusal> {
    let scanned = scanned_header.unwrap_or("").trim();
    let fresh = fresh_header.unwrap_or("").trim();
    if scanned != fresh {
        return Err(UnsubscribeRefusal::HeaderChanged);
    }
    if fresh.is_empty() {
        return Err(UnsubscribeRefusal::NoHeader);
    }
    let methods = parse_list_unsubscribe_header(Some(fresh));
    if methods.is_empty() {
        return Err(UnsubscribeRefusal::NoHeader);
    }
    let mailto: Vec<&UnsubscribeMethod> = methods
        .iter()
        .filter(|method| method.executable())
        .collect();
    let Some(method) = mailto
        .get(selection.method_index)
        .copied()
        .or_else(|| mailto.first().copied())
    else {
        return Err(UnsubscribeRefusal::WebOnly);
    };
    let UnsubscribeMethod::Mailto {
        target,
        subject,
        body,
    } = method
    else {
        return Err(UnsubscribeRefusal::WebOnly);
    };
    if target.is_empty() || target.contains('\r') || target.contains('\n') {
        return Err(UnsubscribeRefusal::InvalidAddress);
    }
    Ok(UnsubscribeSend {
        target: target.clone(),
        subject: subject.clone(),
        body: body.clone(),
    })
}

/// Where a reviewed cleanup moves the messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupAction {
    /// Move to Junk.
    Junk,
    /// Move to Trash.
    Trash,
}

impl CleanupAction {
    /// Destination folder name.
    #[must_use]
    pub const fn folder(self) -> &'static str {
        match self {
            Self::Junk => "Junk",
            Self::Trash => "Trash",
        }
    }

    /// Destination mailbox role.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::Junk => "junk",
            Self::Trash => "trash",
        }
    }
}

/// The validated plan for an unsubscribe cleanup pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupPlan {
    /// Move target.
    pub action: CleanupAction,
    /// Unique, numeric UIDs in request order.
    pub uids: Vec<String>,
}

/// Why cleanup was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupRefusal {
    /// The action was neither `junk` nor `delete`.
    UnsupportedAction,
    /// No valid UID survived validation.
    NoUids,
}

impl Display for CleanupRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedAction => formatter.write_str("Unsupported cleanup action"),
            Self::NoUids => formatter.write_str("No email UIDs provided"),
        }
    }
}

impl Error for CleanupRefusal {}

/// Validates a cleanup request: only `junk`/`delete` are allowed and only
/// numeric, non-empty, distinct UIDs are kept, in request order.
///
/// # Errors
///
/// Returns [`CleanupRefusal::UnsupportedAction`] for an unknown action and
/// [`CleanupRefusal::NoUids`] when every UID was invalid.
pub fn cleanup_decision(action: &str, uids: &[&str]) -> Result<CleanupPlan, CleanupRefusal> {
    let action = match action.trim().to_ascii_lowercase().as_str() {
        "junk" => CleanupAction::Junk,
        "delete" => CleanupAction::Trash,
        _ => return Err(CleanupRefusal::UnsupportedAction),
    };
    let mut seen = BTreeSet::new();
    let mut accepted = Vec::new();
    for uid in uids {
        let uid = uid.trim();
        if uid.is_empty() || !uid.chars().all(char::is_numeric) || !seen.insert(uid.to_owned()) {
            continue;
        }
        accepted.push(uid.to_owned());
    }
    if accepted.is_empty() {
        return Err(CleanupRefusal::NoUids);
    }
    Ok(CleanupPlan {
        action,
        uids: accepted,
    })
}

// ─── T1624 — triage checkpoint ─────────────────────────────────────────────

/// Message keys that have already been alerted and committed.
///
/// The set is private on purpose: the only ways to advance it are to commit a
/// [`TriageDecision`] or to restore a state persisted by an earlier run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TriageCheckpoint {
    notified: BTreeSet<String>,
}

impl TriageCheckpoint {
    /// Restores a checkpoint from persisted message keys.
    #[must_use]
    pub fn from_persisted(keys: impl IntoIterator<Item = String>) -> Self {
        Self {
            notified: keys.into_iter().collect(),
        }
    }

    /// True when this key was already alerted by a committed run.
    #[must_use]
    pub fn has_alerted(&self, key: &str) -> bool {
        self.notified.contains(key)
    }

    /// Persisted keys in deterministic order.
    pub fn notified(&self) -> impl Iterator<Item = &str> {
        self.notified.iter().map(String::as_str)
    }
}

/// The alert and the checkpoint that must be committed with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriageDecision {
    alert: Vec<String>,
    next: TriageCheckpoint,
}

impl TriageDecision {
    /// Keys that still need an alert on this run, in urgent-key order.
    #[must_use]
    pub fn alert(&self) -> &[String] {
        &self.alert
    }

    /// True when every urgent key was already alerted.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.alert.is_empty()
    }

    /// Atomically publishes the advanced checkpoint.
    ///
    /// There is no separate "advance" operation: consuming the decision is
    /// the only way to obtain the next checkpoint.
    #[must_use]
    pub fn commit(self) -> TriageCheckpoint {
        self.next
    }
}

/// What the delivery channel reported for a decision's alerts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// At least one configured channel accepted the reminder.
    Delivered,
    /// Delivery failed or the run crashed before confirmation.
    Failed,
}

/// Computes which urgent keys still need an alert.
///
/// Keys already present in the committed checkpoint are skipped, so a resumed
/// run cannot re-alert a message that a previous run delivered. The returned
/// checkpoint already contains the new keys; it becomes visible only through
/// [`TriageDecision::commit`].
#[must_use]
pub fn triage_decision(prior: &TriageCheckpoint, urgent_keys: &[&str]) -> TriageDecision {
    let mut notified = prior.notified.clone();
    let mut alert = Vec::new();
    for key in urgent_keys {
        if notified.insert((*key).to_owned()) {
            alert.push((*key).to_owned());
        }
    }
    TriageDecision {
        alert,
        next: TriageCheckpoint { notified },
    }
}

/// Completes a triage run.
///
/// A delivered alert commits the advanced checkpoint atomically. A failed or
/// interrupted delivery leaves the prior checkpoint untouched, so the retry
/// alerts again instead of silently losing the message.
#[must_use]
pub fn triage_outcome(
    prior: &TriageCheckpoint,
    decision: TriageDecision,
    delivery: Delivery,
) -> TriageCheckpoint {
    match delivery {
        Delivery::Delivered => decision.commit(),
        Delivery::Failed => prior.clone(),
    }
}
