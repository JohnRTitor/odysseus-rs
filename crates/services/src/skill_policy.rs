//! Pure decisions for the skills subsystem: `SKILL.md` storage, the
//! `_usage.json` sidecar, CRUD/search policy, advisory verdicts, the audit
//! state machine and import validation.
//!
//! This module is the *decision* half of `services/memory/skill_format.py`,
//! `services/memory/skills.py`, `services/memory/skill_importer.py` and
//! `routes/skills_routes.py`. It performs no IO, spawns nothing, reads no
//! clock and makes no network calls: callers pass in the bytes/verdicts they
//! observed and apply the returned decisions. Scoring stays in [`crate::skills`]
//! — this module reuses `tokenize`, `jaccard` and `search_relevant_skills`
//! rather than growing a second copy of them.
//!
//! Two security properties are structural, not conventional:
//!
//! * a manual skill test yields an [`AdvisoryOutcome`] whose status effect is
//!   [`StatusEffect::Unchanged`] and whose rewrite effect is
//!   [`RewriteEffect::None`]; there is no type with which to express a delete.
//! * the audit state machine reaches a status change only from [`Complete`],
//!   which is produced by the full test → self-edit → teacher pipeline. A
//!   failing test alone moves to [`AfterSelfEdit`], which has no finalisation
//!   method. Cancellation is checked at every transition and emits no effect.
//!
//! Frontmatter parsing fails closed: a malformed block is an error, never a
//! partially populated [`Skill`].

#![deny(missing_docs)]

use std::{
    collections::BTreeMap,
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult, Write as FmtWrite},
};

use crate::skills::{
    Skill as SearchSkill, confidence_for_verdict, jaccard, search_relevant_skills, tokenize,
};

pub use crate::skills::Verdict;

/// Longest generated skill slug, matching Python's `[:60]`.
pub const MAX_SLUG_LEN: usize = 60;
/// Default frontmatter confidence when absent or unparseable.
pub const DEFAULT_CONFIDENCE: f64 = 0.8;
/// Jaccard threshold above which a newly learned skill is deduplicated.
pub const DEDUP_THRESHOLD: f64 = 0.82;

/// Maximum number of files accepted in one import bundle.
pub const MAX_FILES: usize = 64;
/// Maximum total UTF-8 byte count of one import bundle.
pub const MAX_TOTAL_BYTES: usize = 2_000_000;
/// Maximum UTF-8 byte count of a single imported file.
pub const MAX_FILE_BYTES: usize = 400_000;

/// Hosts an import may fetch from directly, from `_GITHUB_HOSTS` in
/// `services/memory/skill_importer.py`.
pub const GITHUB_HOSTS: &[&str] = &[
    "github.com",
    "www.github.com",
    "api.github.com",
    "raw.githubusercontent.com",
];
/// Entry hosts that must redirect to [`GITHUB_HOSTS`] before any fetch.
pub const SKILLS_SH_HOSTS: &[&str] = &["skills.sh", "www.skills.sh"];
/// File suffixes an import bundle may contain.
pub const ALLOWED_SUFFIXES: &[&str] = &[
    ".md", ".txt", ".json", ".yaml", ".yml", ".py", ".sh", ".toml", ".js", ".ts", ".css", ".html",
    ".xml", ".csv",
];
/// Extensionless files an import bundle may contain.
pub const TEXT_NAMES: &[&str] = &["skill.md", "license", "license.md", "readme.md"];

/// A failure while parsing or validating stored skill data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillFormatError {
    /// The document did not start with a frontmatter fence.
    MissingFrontmatter,
    /// The opening fence was never closed by a line containing only `---`.
    UnterminatedFrontmatter,
    /// A frontmatter key appeared more than once.
    DuplicateKey(String),
    /// A line is neither a `key: value` pair nor a continuation of a list.
    InvalidLine(String),
    /// A `-` item appeared without a preceding key.
    OrphanListItem,
    /// A scalar had unbalanced quotes or brackets.
    MalformedScalar(String),
    /// Neither a `name` nor a `description` yielded a usable slug.
    MissingName,
    /// The sidecar was not a valid JSON object of known-shaped entries.
    InvalidSidecar(String),
}

impl Display for SkillFormatError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::MissingFrontmatter => formatter.write_str("SKILL.md has no frontmatter block"),
            Self::UnterminatedFrontmatter => {
                formatter.write_str("SKILL.md frontmatter has no closing delimiter")
            }
            Self::DuplicateKey(key) => write!(formatter, "duplicate frontmatter key: {key}"),
            Self::InvalidLine(line) => write!(formatter, "invalid frontmatter line: {line}"),
            Self::OrphanListItem => formatter.write_str("frontmatter list item has no key"),
            Self::MalformedScalar(raw) => write!(formatter, "malformed scalar: {raw}"),
            Self::MissingName => formatter.write_str("skill has neither a name nor a description"),
            Self::InvalidSidecar(reason) => write!(formatter, "invalid _usage.json: {reason}"),
        }
    }
}

impl Error for SkillFormatError {}

/// A refusal produced by the pure import checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// The URL host is not on the allowlist.
    HostNotAllowed(String),
    /// The URL used a scheme other than HTTP(S).
    UnsupportedScheme(String),
    /// A bundle path attempted traversal or was otherwise unusable.
    UnsafePath(String),
    /// A bundle file did not have an allowlisted suffix/name.
    SuffixNotAllowed(String),
    /// More than [`MAX_FILES`] files were supplied.
    TooManyFiles(usize),
    /// One file exceeded [`MAX_FILE_BYTES`].
    FileTooLarge {
        /// Relative path of the offending file.
        path: String,
        /// Its size in UTF-8 bytes.
        bytes: usize,
    },
    /// The bundle exceeded [`MAX_TOTAL_BYTES`].
    BundleTooLarge(usize),
    /// The bundle contained no files.
    EmptyBundle,
}

impl Display for ImportError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::HostNotAllowed(host) => write!(formatter, "host not allowed: {host}"),
            Self::UnsupportedScheme(scheme) => write!(formatter, "unsupported scheme: {scheme}"),
            Self::UnsafePath(path) => write!(formatter, "unsafe path: {path}"),
            Self::SuffixNotAllowed(name) => write!(formatter, "file type not allowed: {name}"),
            Self::TooManyFiles(count) => write!(formatter, "too many files: {count}"),
            Self::FileTooLarge { path, bytes } => {
                write!(formatter, "file too large: {path} ({bytes} bytes)")
            }
            Self::BundleTooLarge(bytes) => write!(formatter, "bundle too large: {bytes} bytes"),
            Self::EmptyBundle => formatter.write_str("empty bundle"),
        }
    }
}

impl Error for ImportError {}

// ─── Minimal JSON reader/writer ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(entries) => entries.iter().find(|(name, _)| name == key).map(|(_, v)| v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Number(number) => Some(*number),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }
}

#[derive(Debug)]
struct JsonReader<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl<'a> JsonReader<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            index: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.index += 1;
        }
    }

    fn eat(&mut self, expected: u8) -> Result<(), SkillFormatError> {
        self.skip_space();
        if self.peek() == Some(expected) {
            self.index += 1;
            Ok(())
        } else {
            Err(SkillFormatError::InvalidSidecar(
                "unexpected character".to_owned(),
            ))
        }
    }

    fn parse(mut self) -> Result<Json, SkillFormatError> {
        let value = self.value()?;
        self.skip_space();
        if self.index == self.bytes.len() {
            Ok(value)
        } else {
            Err(SkillFormatError::InvalidSidecar(
                "trailing characters".to_owned(),
            ))
        }
    }

    fn value(&mut self) -> Result<Json, SkillFormatError> {
        self.skip_space();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => self.string().map(Json::String),
            Some(b't') => {
                self.literal(b"true")?;
                Ok(Json::Bool(true))
            }
            Some(b'f') => {
                self.literal(b"false")?;
                Ok(Json::Bool(false))
            }
            Some(b'n') => {
                self.literal(b"null")?;
                Ok(Json::Null)
            }
            Some(b'-' | b'0'..=b'9') => self.number(),
            _ => Err(SkillFormatError::InvalidSidecar(
                "expected a JSON value".to_owned(),
            )),
        }
    }

    fn literal(&mut self, expected: &[u8]) -> Result<(), SkillFormatError> {
        if self.bytes.get(self.index..self.index + expected.len()) == Some(expected) {
            self.index += expected.len();
            Ok(())
        } else {
            Err(SkillFormatError::InvalidSidecar(
                "invalid literal".to_owned(),
            ))
        }
    }

    fn number(&mut self) -> Result<Json, SkillFormatError> {
        let start = self.index;
        while matches!(
            self.peek(),
            Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
        ) {
            self.index += 1;
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.index])
            .map_err(|_| SkillFormatError::InvalidSidecar("non-UTF-8 number".to_owned()))?;
        raw.parse::<f64>()
            .map(Json::Number)
            .map_err(|_| SkillFormatError::InvalidSidecar("invalid number".to_owned()))
    }

    fn string(&mut self) -> Result<String, SkillFormatError> {
        self.eat(b'"')?;
        let mut decoded = Vec::new();
        loop {
            let Some(byte) = self.peek() else {
                return Err(SkillFormatError::InvalidSidecar(
                    "unterminated string".to_owned(),
                ));
            };
            self.index += 1;
            match byte {
                b'"' => break,
                b'\\' => {
                    let escaped = self.peek().ok_or_else(|| {
                        SkillFormatError::InvalidSidecar("dangling escape".to_owned())
                    })?;
                    self.index += 1;
                    match escaped {
                        b'"' | b'\\' | b'/' => decoded.push(escaped),
                        b'b' => decoded.push(0x08),
                        b'f' => decoded.push(0x0c),
                        b'n' => decoded.push(b'\n'),
                        b'r' => decoded.push(b'\r'),
                        b't' => decoded.push(b'\t'),
                        b'u' => {
                            let first = self.hex_quad()?;
                            let code_point = if (0xd800..=0xdbff).contains(&first) {
                                if self.bytes.get(self.index..self.index + 2) != Some(b"\\u") {
                                    return Err(SkillFormatError::InvalidSidecar(
                                        "unpaired surrogate".to_owned(),
                                    ));
                                }
                                self.index += 2;
                                let second = self.hex_quad()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return Err(SkillFormatError::InvalidSidecar(
                                        "unpaired surrogate".to_owned(),
                                    ));
                                }
                                0x10000
                                    + ((u32::from(first) - 0xd800) << 10)
                                    + (u32::from(second) - 0xdc00)
                            } else if (0xdc00..=0xdfff).contains(&first) {
                                return Err(SkillFormatError::InvalidSidecar(
                                    "unpaired surrogate".to_owned(),
                                ));
                            } else {
                                u32::from(first)
                            };
                            let character = char::from_u32(code_point).ok_or_else(|| {
                                SkillFormatError::InvalidSidecar("invalid code point".to_owned())
                            })?;
                            let mut buffer = [0_u8; 4];
                            decoded
                                .extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                        }
                        _ => {
                            return Err(SkillFormatError::InvalidSidecar(
                                "invalid escape".to_owned(),
                            ));
                        }
                    }
                }
                _ => decoded.push(byte),
            }
        }
        String::from_utf8(decoded)
            .map_err(|_| SkillFormatError::InvalidSidecar("invalid UTF-8 string".to_owned()))
    }

    fn hex_quad(&mut self) -> Result<u16, SkillFormatError> {
        let digits = self
            .bytes
            .get(self.index..self.index + 4)
            .ok_or_else(|| SkillFormatError::InvalidSidecar("short unicode escape".to_owned()))?;
        let text = std::str::from_utf8(digits)
            .map_err(|_| SkillFormatError::InvalidSidecar("invalid unicode escape".to_owned()))?;
        let value = u16::from_str_radix(text, 16)
            .map_err(|_| SkillFormatError::InvalidSidecar("invalid unicode escape".to_owned()))?;
        self.index += 4;
        Ok(value)
    }

    fn array(&mut self) -> Result<Json, SkillFormatError> {
        self.eat(b'[')?;
        let mut items = Vec::new();
        self.skip_space();
        if self.peek() == Some(b']') {
            self.index += 1;
            return Ok(Json::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_space();
            match self.peek() {
                Some(b',') => self.index += 1,
                Some(b']') => {
                    self.index += 1;
                    return Ok(Json::Array(items));
                }
                _ => {
                    return Err(SkillFormatError::InvalidSidecar(
                        "expected ',' or ']'".to_owned(),
                    ));
                }
            }
        }
    }

    fn object(&mut self) -> Result<Json, SkillFormatError> {
        self.eat(b'{')?;
        let mut entries = Vec::new();
        self.skip_space();
        if self.peek() == Some(b'}') {
            self.index += 1;
            return Ok(Json::Object(entries));
        }
        loop {
            self.skip_space();
            let key = self.string()?;
            self.eat(b':')?;
            let value = self.value()?;
            entries.push((key, value));
            self.skip_space();
            match self.peek() {
                Some(b',') => self.index += 1,
                Some(b'}') => {
                    self.index += 1;
                    return Ok(Json::Object(entries));
                }
                _ => {
                    return Err(SkillFormatError::InvalidSidecar(
                        "expected ',' or '}'".to_owned(),
                    ));
                }
            }
        }
    }
}

fn parse_json(input: &str) -> Result<Json, SkillFormatError> {
    JsonReader::new(input).parse()
}

/// Writes a JSON string literal, keeping printable UTF-8 text verbatim.
fn json_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            other if other < '\u{20}' => {
                let _ = write!(out, "\\u{:04x}", u32::from(other));
            }
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

// ─── Frontmatter / body ──────────────────────────────────────────────────────

/// Converts free-form text to the kebab-case slug used as a directory name.
///
/// Python's `_SLUG_RE` is `[^a-z0-9]+`; runs become one dash, leading and
/// trailing dashes are trimmed, and the result is capped at [`MAX_SLUG_LEN`].
#[must_use]
pub fn slugify(text: &str, fallback: &str) -> String {
    let lowered = text.trim().to_lowercase();
    let mut merged = String::with_capacity(lowered.len());
    let mut pending_dash = false;
    for character in lowered.chars() {
        if character.is_ascii_lowercase() || character.is_ascii_digit() {
            if pending_dash && !merged.is_empty() {
                merged.push('-');
            }
            merged.push(character);
            pending_dash = false;
        } else {
            pending_dash = true;
        }
    }
    let slug = merged.trim_matches('-');
    if slug.is_empty() {
        fallback.chars().take(MAX_SLUG_LEN).collect()
    } else {
        slug.chars().take(MAX_SLUG_LEN).collect()
    }
}

/// Ordered frontmatter assignments as parsed from a document.
pub type FrontmatterEntries = Vec<(String, Scalar)>;

/// The scalar subset of YAML that `SKILL.md` frontmatter uses.
#[derive(Debug, Clone, PartialEq)]
pub enum Scalar {
    /// `null`, `none` or `~`.
    Null,
    /// `true`/`false`/`yes`/`no`.
    Bool(bool),
    /// A bare integer.
    Int(i64),
    /// A bare decimal.
    Float(f64),
    /// A plain, single-quoted or JSON-decoded double-quoted string.
    String(String),
    /// An inline `[a, b]` or block (`- a`) list.
    List(Vec<Scalar>),
}

impl Scalar {
    /// The scalar as text, if it is a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The scalar as a list, if it is one.
    #[must_use]
    pub fn as_list(&self) -> &[Self] {
        match self {
            Self::List(items) => items,
            _ => &[],
        }
    }

    /// Lossy text rendering used by the frontmatter string fields.
    #[must_use]
    pub fn to_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(value) => value.to_string(),
            Self::Int(value) => value.to_string(),
            Self::Float(value) => value.to_string(),
            Self::String(text) => text.clone(),
            Self::List(items) => items
                .iter()
                .map(Self::to_text)
                .collect::<Vec<_>>()
                .join(", "),
        }
    }

    /// Numeric rendering used for `confidence`; unparseable values fall back.
    #[must_use]
    pub fn to_f64_or(&self, default: f64) -> f64 {
        match self {
            Self::Int(value) => {
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "confidence is bounded to [0, 1] by the caller"
                )]
                let number = *value as f64;
                number
            }
            Self::Float(value) => *value,
            Self::String(text) => crate::skills::to_float(Some(text), default),
            _ => default,
        }
    }
}

fn split_top_level(text: &str, separator: char) -> Result<Vec<&str>, SkillFormatError> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (offset, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote == Some('"') && character == '\\' {
            escaped = true;
            continue;
        }
        if let Some(mark) = quote {
            if character == mark {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '"' => quote = Some(character),
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if character == separator && depth == 0 => {
                parts.push(text[start..offset].trim());
                start = offset + character.len_utf8();
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err(SkillFormatError::MalformedScalar(text.to_owned()));
    }
    parts.push(text[start..].trim());
    Ok(parts)
}

fn parse_scalar(raw: &str) -> Result<Scalar, SkillFormatError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Scalar::String(String::new()));
    }
    if trimmed.starts_with('[') || trimmed.ends_with(']') {
        if !(trimmed.starts_with('[') && trimmed.ends_with(']')) {
            return Err(SkillFormatError::MalformedScalar(trimmed.to_owned()));
        }
        let inner = trimmed[1..trimmed.len() - 1].trim();
        if inner.is_empty() {
            return Ok(Scalar::List(Vec::new()));
        }
        let items = split_top_level(inner, ',')?
            .into_iter()
            .map(parse_scalar)
            .collect::<Result<Vec<_>, _>>()?;
        return Ok(Scalar::List(items));
    }
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "true" | "yes" => return Ok(Scalar::Bool(true)),
        "false" | "no" => return Ok(Scalar::Bool(false)),
        "null" | "none" | "~" => return Ok(Scalar::Null),
        _ => {}
    }
    let first = trimmed.chars().next().unwrap_or_default();
    let last = trimmed.chars().last().unwrap_or_default();
    if (first == '"' || first == '\'') && first == last && trimmed.len() >= 2 {
        let inner = &trimmed[1..trimmed.len() - 1];
        if first == '"' {
            // The emitter uses JSON strings so escapes round-trip. A
            // hand-written value with escapes JSON rejects keeps its literal
            // reading, as Python's `_parse_scalar` does.
            if let Ok(Json::String(value)) = parse_json(trimmed) {
                return Ok(Scalar::String(value));
            }
        }
        if inner.contains(first) || inner.contains(['[', ']']) {
            return Err(SkillFormatError::MalformedScalar(trimmed.to_owned()));
        }
        return Ok(Scalar::String(inner.to_owned()));
    }
    if lower.contains('.') {
        if let Ok(number) = trimmed.parse::<f64>() {
            return Ok(Scalar::Float(number));
        }
    } else if let Ok(number) = trimmed.parse::<i64>() {
        return Ok(Scalar::Int(number));
    }
    if trimmed.contains(['[', ']', '"', '\'']) {
        return Err(SkillFormatError::MalformedScalar(trimmed.to_owned()));
    }
    Ok(Scalar::String(trimmed.to_owned()))
}

fn is_frontmatter_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_uppercase() || first == '_') {
        return false;
    }
    chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// Splits a `SKILL.md` document into ordered frontmatter entries and its body.
///
/// Unlike Python's lenient reader, any malformed line, duplicate key or
/// unbalanced scalar is refused: a caller must never observe a half-parsed
/// skill.
///
/// # Errors
///
/// Returns [`SkillFormatError`] when the fence is missing or unterminated, or
/// when any line is not a valid scalar assignment or list item.
pub fn parse_frontmatter(text: &str) -> Result<(FrontmatterEntries, &str), SkillFormatError> {
    if !text.starts_with("---") {
        return Err(SkillFormatError::MissingFrontmatter);
    }
    let relative_end = text[3..]
        .find("\n---")
        .ok_or(SkillFormatError::UnterminatedFrontmatter)?;
    let end = 3 + relative_end;
    let after_fence = &text[end + 4..];
    if after_fence
        .chars()
        .next()
        .is_some_and(|character| character != '\n' && character != '\r')
    {
        return Err(SkillFormatError::UnterminatedFrontmatter);
    }
    let body = after_fence.trim_start_matches(['\n', '\r']);
    let frontmatter = &text[3..end];

    let mut entries: Vec<(String, Scalar)> = Vec::new();
    let mut pending: Option<String> = None;
    for line in frontmatter.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(value) = trimmed
            .strip_prefix('-')
            .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            let Some(key) = pending.as_deref() else {
                return Err(SkillFormatError::OrphanListItem);
            };
            let entry = entries
                .iter_mut()
                .find(|(name, _)| name == key)
                .ok_or(SkillFormatError::OrphanListItem)?;
            let Scalar::List(items) = &mut entry.1 else {
                return Err(SkillFormatError::InvalidLine(line.to_owned()));
            };
            items.push(parse_scalar(value)?);
            continue;
        }
        let Some((key, value)) = trimmed.split_once(':') else {
            return Err(SkillFormatError::InvalidLine(line.to_owned()));
        };
        if !is_frontmatter_key(key) {
            return Err(SkillFormatError::InvalidLine(line.to_owned()));
        }
        if entries.iter().any(|(name, _)| name == key) {
            return Err(SkillFormatError::DuplicateKey(key.to_owned()));
        }
        let value = value.trim_start();
        pending = if value.is_empty() {
            Some(key.to_owned())
        } else {
            None
        };
        let parsed = if value.is_empty() {
            Scalar::List(Vec::new())
        } else {
            parse_scalar(value)?
        };
        entries.push((key.to_owned(), parsed));
    }
    Ok((entries, body))
}

/// Characters that force a quoted YAML scalar, from `_FM_MUST_QUOTE`.
fn must_quote(value: &str) -> bool {
    value.chars().any(|character| {
        matches!(
            character,
            ':' | '#'
                | '['
                | ']'
                | '{'
                | '}'
                | ','
                | '&'
                | '*'
                | '!'
                | '|'
                | '>'
                | '\''
                | '"'
                | '%'
                | '@'
                | '\n'
                | '\r'
                | '\u{0b}'
                | '\u{0c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        )
    })
}

fn emit_scalar(value: &Scalar) -> String {
    match value {
        Scalar::Null => "null".to_owned(),
        Scalar::Bool(true) => "true".to_owned(),
        Scalar::Bool(false) => "false".to_owned(),
        Scalar::Int(number) => number.to_string(),
        Scalar::Float(number) => number.to_string(),
        Scalar::String(text) if must_quote(text) => json_quote(text)
            .replace('\u{85}', "\\u0085")
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029"),
        Scalar::String(text) => text.clone(),
        Scalar::List(items) => format!(
            "[{}]",
            items.iter().map(emit_scalar).collect::<Vec<_>>().join(", ")
        ),
    }
}

/// Serialises frontmatter entries, dropping empty values as Python's
/// `emit_frontmatter` does.
#[must_use]
pub fn emit_frontmatter(entries: &[(String, Scalar)]) -> String {
    entries
        .iter()
        .filter(|(_, value)| match value {
            Scalar::Null => false,
            Scalar::String(text) => !text.is_empty(),
            Scalar::List(items) => !items.is_empty(),
            _ => true,
        })
        .map(|(key, value)| format!("{key}: {}", emit_scalar(value)))
        .collect::<Vec<_>>()
        .join("\n")
}

// ─── Structured body ─────────────────────────────────────────────────────────

/// The four known `SKILL.md` sections plus unrecognised trailing prose.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Body {
    /// Text under `## When to Use`.
    pub when_to_use: String,
    /// Numbered or bulleted steps under `## Procedure` / `## Steps`.
    pub procedure: Vec<String>,
    /// Bullets under `## Pitfalls`.
    pub pitfalls: Vec<String>,
    /// Bullets under `## Verification`.
    pub verification: Vec<String>,
    /// Anything outside a known heading, preserved verbatim on save.
    pub body_extra: String,
}

fn list_item(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
    {
        return Some(rest.trim());
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if let Some(after) = rest
            .strip_prefix('.')
            .or_else(|| rest.strip_prefix(')'))
            .filter(|tail| tail.starts_with(char::is_whitespace))
        {
            return Some(after.trim());
        }
    }
    None
}

fn parse_list_lines(text: &str) -> Vec<String> {
    let mut items: Vec<String> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(item) = list_item(trimmed) {
            items.push(item.to_owned());
        } else if let Some(last) = items.last_mut() {
            last.push(' ');
            last.push_str(trimmed);
        } else {
            items.push(trimmed.to_owned());
        }
    }
    items
}

/// Splits a markdown body into the known headings.
#[must_use]
pub fn parse_body(body: &str) -> Body {
    let mut result = Body::default();
    let mut heading: Option<&str> = None;
    let mut collected: Vec<String> = Vec::new();
    let mut extras: Vec<String> = Vec::new();

    let mut flush = |heading: Option<&str>, collected: &mut Vec<String>, result: &mut Body| {
        let text = collected
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        let text = text.trim_matches('\n');
        match heading {
            Some("when_to_use") => text.trim().clone_into(&mut result.when_to_use),
            Some("procedure") => result.procedure = parse_list_lines(text),
            Some("pitfalls") => result.pitfalls = parse_list_lines(text),
            Some("verification") => result.verification = parse_list_lines(text),
            None | Some(_) => {
                let extra = text.trim();
                if !extra.is_empty() {
                    extras.push(extra.to_owned());
                }
            }
        }
        collected.clear();
    };

    for line in body.lines() {
        let trimmed = line.trim();
        let is_heading = trimmed.starts_with("## ") && !trimmed.starts_with("### ");
        if is_heading {
            flush(heading, &mut collected, &mut result);
            let title = trimmed[3..].trim().to_ascii_lowercase();
            heading = match title.as_str() {
                "when to use" => Some("when_to_use"),
                "procedure" | "steps" => Some("procedure"),
                "pitfalls" => Some("pitfalls"),
                "verification" => Some("verification"),
                _ => None,
            };
        } else {
            collected.push(line.to_owned());
        }
    }
    flush(heading, &mut collected, &mut result);
    result.body_extra = extras.join("\n\n");
    result
}

/// Renders a [`Body`] back to markdown.
#[must_use]
pub fn emit_body(body: &Body) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !body.when_to_use.trim().is_empty() {
        parts.push(format!("## When to Use\n\n{}", body.when_to_use.trim()));
    }
    if !body.procedure.is_empty() {
        let steps = body
            .procedure
            .iter()
            .enumerate()
            .map(|(index, step)| format!("{}. {step}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("## Procedure\n\n{steps}"));
    }
    for (key, heading) in [
        (&body.pitfalls, "Pitfalls"),
        (&body.verification, "Verification"),
    ] {
        if key.is_empty() {
            continue;
        }
        let bullets = key
            .iter()
            .map(|item| format!("- {item}"))
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("## {heading}\n\n{bullets}"));
    }
    if !body.body_extra.trim().is_empty() {
        parts.push(body.body_extra.trim().to_owned());
    }
    let mut rendered = parts.join("\n\n");
    if !rendered.is_empty() {
        rendered.push('\n');
    }
    rendered
}

// ─── Skill record ────────────────────────────────────────────────────────────

/// Publication state stored in frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SkillStatus {
    /// A work-in-progress skill, not injected into the prompt.
    #[default]
    Draft,
    /// A vetted skill, eligible for prompt injection.
    Published,
    /// An unrecognised value preserved verbatim for round-tripping.
    Other(String),
}

impl SkillStatus {
    /// Parses a frontmatter status; unknown values are preserved.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "published" => Self::Published,
            "draft" => Self::Draft,
            other => Self::Other(other.to_owned()),
        }
    }

    /// The frontmatter spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Draft => "draft",
            Self::Published => "published",
            Self::Other(other) => other,
        }
    }

    /// True only for the published state.
    #[must_use]
    pub const fn is_published(&self) -> bool {
        matches!(self, Self::Published)
    }
}

/// Origin of a skill, stored in frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SkillSource {
    /// Learned from a trace.
    #[default]
    Learned,
    /// Explicitly taught by a user.
    Taught,
    /// Imported from a bundle.
    Imported,
    /// Written by the teacher-escalation loop (strict confidence gate).
    TeacherEscalation,
    /// An unrecognised value preserved verbatim for round-tripping.
    Other(String),
}

impl SkillSource {
    /// Parses a frontmatter source; unknown values are preserved.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "learned" => Self::Learned,
            "taught" => Self::Taught,
            "imported" => Self::Imported,
            "teacher-escalation" => Self::TeacherEscalation,
            other => Self::Other(other.to_owned()),
        }
    }

    /// The frontmatter spelling.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Learned => "learned",
            Self::Taught => "taught",
            Self::Imported => "imported",
            Self::TeacherEscalation => "teacher-escalation",
            Self::Other(other) => other,
        }
    }
}

/// A skill as stored in `SKILL.md`, with the sidecar counters attached.
#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    /// Slug and directory name.
    pub name: String,
    /// One-line summary surfaced in the index.
    pub description: String,
    /// Semver-ish version string.
    pub version: String,
    /// Category directory.
    pub category: String,
    /// Retrieval tags.
    pub tags: Vec<String>,
    /// Platforms on which the skill applies; empty means all.
    pub platforms: Vec<String>,
    /// Toolsets that must all be active for injection.
    pub requires_toolsets: Vec<String>,
    /// Toolsets whose activity suppresses injection.
    pub fallback_for_toolsets: Vec<String>,
    /// Publication status.
    pub status: SkillStatus,
    /// Confidence in `[0, 1]`.
    pub confidence: f64,
    /// How the skill was created.
    pub source: SkillSource,
    /// Teacher model that authored/verified the skill, if any.
    pub teacher_model: Option<String>,
    /// Owning username; `None` means ownerless.
    pub owner: Option<String>,
    /// Caller-supplied creation timestamp (no clock is read here).
    pub created: String,
    /// Structured body sections.
    pub body: Body,
    /// Uses recorded in the sidecar.
    pub uses: u64,
    /// Last-use timestamp recorded in the sidecar.
    pub last_used: Option<u64>,
}

impl Default for Skill {
    fn default() -> Self {
        Self {
            name: "skill".to_owned(),
            description: String::new(),
            version: "1.0.0".to_owned(),
            category: "general".to_owned(),
            tags: Vec::new(),
            platforms: Vec::new(),
            requires_toolsets: Vec::new(),
            fallback_for_toolsets: Vec::new(),
            status: SkillStatus::Draft,
            confidence: DEFAULT_CONFIDENCE,
            source: SkillSource::Learned,
            teacher_model: None,
            owner: None,
            created: String::new(),
            body: Body::default(),
            uses: 0,
            last_used: None,
        }
    }
}

fn lookup<'a>(entries: &'a [(String, Scalar)], key: &str) -> Option<&'a Scalar> {
    entries.iter().find(|(name, _)| name == key).map(|(_, v)| v)
}

fn lookup_text(entries: &[(String, Scalar)], key: &str) -> String {
    lookup(entries, key).map_or_else(String::new, Scalar::to_text)
}

fn lookup_strings(entries: &[(String, Scalar)], key: &str) -> Vec<String> {
    match lookup(entries, key) {
        None | Some(Scalar::Null) => Vec::new(),
        Some(Scalar::List(items)) => items
            .iter()
            .map(Scalar::to_text)
            .filter(|text| !text.is_empty())
            .collect(),
        Some(value) => {
            let text = value.to_text();
            (!text.is_empty()).then_some(text).into_iter().collect()
        }
    }
}

fn optional_text(entries: &[(String, Scalar)], key: &str) -> Option<String> {
    let text = lookup_text(entries, key);
    (!text.is_empty()).then_some(text)
}

impl Skill {
    /// Parses a whole skill document.
    ///
    /// The Python reader falls back to a slug of `"skill"` for a nameless
    /// document; here a document with neither a `name` nor a `description` is
    /// refused instead of inventing an identity.
    ///
    /// # Errors
    ///
    /// Returns [`SkillFormatError`] for malformed frontmatter or a missing
    /// identity.
    pub fn from_markdown(text: &str) -> Result<Self, SkillFormatError> {
        let (entries, body) = parse_frontmatter(text)?;
        let description = lookup_text(&entries, "description");
        let raw_name = lookup_text(&entries, "name");
        let name_source = if raw_name.is_empty() {
            description.as_str()
        } else {
            raw_name.as_str()
        };
        if name_source.trim().is_empty() {
            return Err(SkillFormatError::MissingName);
        }
        Ok(Self {
            name: slugify(name_source, "skill"),
            description,
            version: {
                let version = lookup_text(&entries, "version");
                if version.is_empty() {
                    "1.0.0".to_owned()
                } else {
                    version
                }
            },
            category: {
                let category = lookup_text(&entries, "category");
                if category.is_empty() {
                    "general".to_owned()
                } else {
                    category
                }
            },
            tags: lookup_strings(&entries, "tags"),
            platforms: lookup_strings(&entries, "platforms"),
            requires_toolsets: lookup_strings(&entries, "requires_toolsets"),
            fallback_for_toolsets: lookup_strings(&entries, "fallback_for_toolsets"),
            status: SkillStatus::parse(&{
                let status = lookup_text(&entries, "status");
                if status.is_empty() {
                    "draft".to_owned()
                } else {
                    status
                }
            }),
            confidence: lookup(&entries, "confidence").map_or(DEFAULT_CONFIDENCE, |value| {
                value.to_f64_or(DEFAULT_CONFIDENCE)
            }),
            source: SkillSource::parse(&{
                let source = lookup_text(&entries, "source");
                if source.is_empty() {
                    "learned".to_owned()
                } else {
                    source
                }
            }),
            teacher_model: optional_text(&entries, "teacher_model"),
            owner: optional_text(&entries, "owner"),
            created: lookup_text(&entries, "created"),
            body: parse_body(body),
            uses: 0,
            last_used: None,
        })
    }

    /// Frontmatter entries in the Python emitter's order.
    #[must_use]
    pub fn frontmatter_entries(&self) -> Vec<(String, Scalar)> {
        let mut entries = vec![
            ("name".to_owned(), Scalar::String(self.name.clone())),
            (
                "description".to_owned(),
                Scalar::String(self.description.clone()),
            ),
            ("version".to_owned(), Scalar::String(self.version.clone())),
            ("category".to_owned(), Scalar::String(self.category.clone())),
        ];
        if !self.tags.is_empty() {
            entries.push((
                "tags".to_owned(),
                Scalar::List(self.tags.iter().cloned().map(Scalar::String).collect()),
            ));
        }
        if !self.platforms.is_empty() {
            entries.push((
                "platforms".to_owned(),
                Scalar::List(self.platforms.iter().cloned().map(Scalar::String).collect()),
            ));
        }
        if !self.requires_toolsets.is_empty() {
            entries.push((
                "requires_toolsets".to_owned(),
                Scalar::List(
                    self.requires_toolsets
                        .iter()
                        .cloned()
                        .map(Scalar::String)
                        .collect(),
                ),
            ));
        }
        if !self.fallback_for_toolsets.is_empty() {
            entries.push((
                "fallback_for_toolsets".to_owned(),
                Scalar::List(
                    self.fallback_for_toolsets
                        .iter()
                        .cloned()
                        .map(Scalar::String)
                        .collect(),
                ),
            ));
        }
        entries.push((
            "status".to_owned(),
            Scalar::String(self.status.as_str().to_owned()),
        ));
        entries.push((
            "confidence".to_owned(),
            Scalar::Float((self.confidence * 1_000.0).round() / 1_000.0),
        ));
        entries.push((
            "source".to_owned(),
            Scalar::String(self.source.as_str().to_owned()),
        ));
        if let Some(teacher) = &self.teacher_model {
            entries.push(("teacher_model".to_owned(), Scalar::String(teacher.clone())));
        }
        if let Some(owner) = &self.owner {
            entries.push(("owner".to_owned(), Scalar::String(owner.clone())));
        }
        entries.push(("created".to_owned(), Scalar::String(self.created.clone())));
        entries
    }

    /// Serialises the skill to `SKILL.md`.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        format!(
            "---\n{}\n---\n\n{}",
            emit_frontmatter(&self.frontmatter_entries()),
            emit_body(&self.body)
        )
    }

    /// A borrowed view for the existing relevance primitives in
    /// [`crate::skills`].
    #[must_use]
    pub fn search_view(&self) -> SearchSkill {
        SearchSkill {
            name: self.name.clone(),
            description: self.description.clone(),
            when_to_use: self.body.when_to_use.clone(),
            tags: self.tags.clone(),
            procedure: self.body.procedure.clone(),
            status: self.status.as_str().to_owned(),
            source: if self.source.as_str().is_empty() {
                None
            } else {
                Some(self.source.as_str().to_owned())
            },
            confidence: Some(self.confidence.to_string()),
            uses: self.uses,
        }
    }
}

// ─── _usage.json sidecar ─────────────────────────────────────────────────────

/// An advisory "is this skill necessary?" judgment. It is recorded and shown
/// in the UI; it never acts on the skill by itself.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Necessity {
    /// Whether the reviewer judged the skill worth keeping.
    pub necessary: bool,
    /// Names of skills this one duplicates.
    pub redundant_with: Vec<String>,
    /// Short human-readable reason.
    pub reason: String,
}

impl Necessity {
    /// The default "necessary" judgment.
    #[must_use]
    pub const fn keep() -> Self {
        Self {
            necessary: true,
            redundant_with: Vec::new(),
            reason: String::new(),
        }
    }
}

/// One `_usage.json` entry: counters plus advisory audit metadata.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageEntry {
    /// Number of recorded retrievals.
    pub uses: u64,
    /// Last retrieval time (injected by the caller).
    pub last_used: Option<u64>,
    /// Last test/audit verdict.
    pub audit_verdict: Option<Verdict>,
    /// Whether a teacher authored the last passing edit.
    pub audit_by_teacher: bool,
    /// Model that ran the test.
    pub audit_worker_model: Option<String>,
    /// Teacher model used, if any.
    pub audit_teacher_model: Option<String>,
    /// Last audit time (injected by the caller).
    pub audited_at: Option<f64>,
    /// Advisory necessity judgment.
    pub necessity: Option<Necessity>,
}

/// The sidecar key for a skill, mirroring `_usage_key`: owner-scoped names use
/// `owner::name`, ownerless skills use the bare name.
#[must_use]
pub fn usage_key(name: &str, owner: Option<&str>) -> String {
    match owner.filter(|owner| !owner.is_empty()) {
        Some(owner) => format!("{owner}::{name}"),
        None => name.to_owned(),
    }
}

/// The parsed `_usage.json` sidecar. Keys are sorted so serialisation is
/// deterministic.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UsageSidecar {
    /// Entries keyed by [`usage_key`].
    pub entries: BTreeMap<String, UsageEntry>,
}

fn verdict_from_str(raw: Option<&str>) -> Option<Verdict> {
    match raw {
        Some("pass") => Some(Verdict::Pass),
        Some("needs_work") => Some(Verdict::NeedsWork),
        Some("fail") => Some(Verdict::Fail),
        Some("inconclusive") => Some(Verdict::Inconclusive),
        Some("unknown") => Some(Verdict::Unknown),
        _ => None,
    }
}

fn verdict_str(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "pass",
        Verdict::NeedsWork => "needs_work",
        Verdict::Fail => "fail",
        Verdict::Inconclusive => "inconclusive",
        Verdict::Unknown => "unknown",
    }
}

fn required_string(value: &Json, field: &str) -> Result<String, SkillFormatError> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| SkillFormatError::InvalidSidecar(format!("{field} must be a string")))
}

fn optional_string(value: Option<&Json>, field: &str) -> Result<Option<String>, SkillFormatError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(SkillFormatError::InvalidSidecar(format!(
            "{field} must be a string"
        ))),
    }
}

fn optional_u64(value: Option<&Json>, field: &str) -> Result<Option<u64>, SkillFormatError> {
    match value {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Number(number)) if *number >= 0.0 && number.fract() == 0.0 => {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the value was just checked to be a non-negative integer"
            )]
            let integer = *number as u64;
            Ok(Some(integer))
        }
        Some(_) => Err(SkillFormatError::InvalidSidecar(format!(
            "{field} must be an integer"
        ))),
    }
}

impl UsageEntry {
    fn from_json(value: &Json) -> Result<Self, SkillFormatError> {
        let necessity = match value.get("necessity") {
            None | Some(Json::Null) => None,
            Some(object @ Json::Object(_)) => {
                let necessary =
                    object
                        .get("necessary")
                        .and_then(Json::as_bool)
                        .ok_or_else(|| {
                            SkillFormatError::InvalidSidecar("necessary must be a bool".to_owned())
                        })?;
                let redundant_with = match object.get("redundant_with") {
                    None | Some(Json::Null) => Vec::new(),
                    Some(Json::Array(items)) => items
                        .iter()
                        .map(|item| required_string(item, "redundant_with"))
                        .collect::<Result<Vec<_>, _>>()?,
                    Some(_) => {
                        return Err(SkillFormatError::InvalidSidecar(
                            "redundant_with must be an array".to_owned(),
                        ));
                    }
                };
                let reason = match object.get("reason") {
                    None | Some(Json::Null) => String::new(),
                    Some(reason) => required_string(reason, "reason")?,
                };
                Some(Necessity {
                    necessary,
                    redundant_with,
                    reason,
                })
            }
            Some(_) => {
                return Err(SkillFormatError::InvalidSidecar(
                    "necessity must be an object".to_owned(),
                ));
            }
        };
        let audit_verdict = match value.get("audit_verdict") {
            None | Some(Json::Null) => None,
            Some(Json::String(text)) => match verdict_from_str(Some(text)) {
                Some(verdict) => Some(verdict),
                None => {
                    return Err(SkillFormatError::InvalidSidecar(
                        "unknown audit verdict".to_owned(),
                    ));
                }
            },
            Some(_) => {
                return Err(SkillFormatError::InvalidSidecar(
                    "audit_verdict must be a string".to_owned(),
                ));
            }
        };
        let uses = match value.get("uses") {
            None | Some(Json::Null) => 0,
            Some(Json::Number(number)) if *number >= 0.0 && number.fract() == 0.0 => {
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the value was just checked to be a non-negative integer"
                )]
                let integer = *number as u64;
                integer
            }
            Some(_) => {
                return Err(SkillFormatError::InvalidSidecar(
                    "uses must be an integer".to_owned(),
                ));
            }
        };
        Ok(Self {
            uses,
            last_used: optional_u64(value.get("last_used"), "last_used")?,
            audit_verdict,
            audit_by_teacher: value
                .get("audit_by_teacher")
                .and_then(Json::as_bool)
                .unwrap_or(false),
            audit_worker_model: optional_string(
                value.get("audit_worker_model"),
                "audit_worker_model",
            )?,
            audit_teacher_model: optional_string(
                value.get("audit_teacher_model"),
                "audit_teacher_model",
            )?,
            audited_at: value.get("audited_at").and_then(Json::as_f64),
            necessity,
        })
    }

    fn to_json(&self) -> Json {
        #[expect(
            clippy::cast_precision_loss,
            reason = "usage counters are bounded by bounded retrieval logs and round-trip exactly as f64 integers"
        )]
        let uses = self.uses as f64;
        let last_used = self.last_used.map(|value| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a Unix timestamp fits in the f64 mantissa exactly"
            )]
            let number = value as f64;
            Json::Number(number)
        });
        let mut fields: Vec<(String, Json)> = vec![
            ("uses".to_owned(), Json::Number(uses)),
            ("last_used".to_owned(), last_used.unwrap_or(Json::Null)),
        ];
        if let Some(verdict) = self.audit_verdict {
            fields.push((
                "audit_verdict".to_owned(),
                Json::String(verdict_str(verdict).to_owned()),
            ));
        }
        fields.push((
            "audit_by_teacher".to_owned(),
            Json::Bool(self.audit_by_teacher),
        ));
        if let Some(model) = &self.audit_worker_model {
            fields.push(("audit_worker_model".to_owned(), Json::String(model.clone())));
        }
        if let Some(model) = &self.audit_teacher_model {
            fields.push((
                "audit_teacher_model".to_owned(),
                Json::String(model.clone()),
            ));
        }
        if let Some(at) = self.audited_at {
            fields.push(("audited_at".to_owned(), Json::Number(at)));
        }
        if let Some(necessity) = &self.necessity {
            fields.push((
                "necessity".to_owned(),
                Json::Object(vec![
                    ("necessary".to_owned(), Json::Bool(necessity.necessary)),
                    (
                        "redundant_with".to_owned(),
                        Json::Array(
                            necessity
                                .redundant_with
                                .iter()
                                .cloned()
                                .map(Json::String)
                                .collect(),
                        ),
                    ),
                    ("reason".to_owned(), Json::String(necessity.reason.clone())),
                ]),
            ));
        }
        Json::Object(fields)
    }
}

fn json_stringify(value: &Json) -> String {
    match value {
        Json::Null => "null".to_owned(),
        Json::Bool(true) => "true".to_owned(),
        Json::Bool(false) => "false".to_owned(),
        Json::Number(number) => number.to_string(),
        Json::String(text) => json_quote(text),
        Json::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(json_stringify)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Json::Object(entries) => format!(
            "{{{}}}",
            entries
                .iter()
                .map(|(key, value)| format!("{}: {}", json_quote(key), json_stringify(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

impl UsageSidecar {
    /// Parses a sidecar document, refusing structurally invalid JSON.
    ///
    /// # Errors
    ///
    /// Returns [`SkillFormatError::InvalidSidecar`] if the document is not an
    /// object of objects with correctly typed known fields.
    pub fn parse(text: &str) -> Result<Self, SkillFormatError> {
        let Json::Object(entries) = parse_json(text)? else {
            return Err(SkillFormatError::InvalidSidecar(
                "top level must be an object".to_owned(),
            ));
        };
        let mut parsed = BTreeMap::new();
        for (key, value) in entries {
            if parsed.contains_key(&key) {
                return Err(SkillFormatError::InvalidSidecar(format!(
                    "duplicate key: {key}"
                )));
            }
            if !matches!(value, Json::Object(_)) {
                return Err(SkillFormatError::InvalidSidecar(format!(
                    "entry {key} must be an object"
                )));
            }
            let entry = UsageEntry::from_json(&value)?;
            parsed.insert(key, entry);
        }
        Ok(Self { entries: parsed })
    }

    /// Serialises the sidecar in key order.
    #[must_use]
    pub fn to_json(&self) -> String {
        let entries = self
            .entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.to_json()))
            .collect();
        json_stringify(&Json::Object(entries))
    }

    /// The counters for one skill, or a fresh zeroed entry.
    #[must_use]
    pub fn entry(&self, name: &str, owner: Option<&str>) -> Option<&UsageEntry> {
        self.entries.get(&usage_key(name, owner))
    }

    /// Replaces the counters for one skill.
    pub fn set_entry(&mut self, name: &str, owner: Option<&str>, entry: UsageEntry) {
        self.entries.insert(usage_key(name, owner), entry);
    }
}

// ─── CRUD / search decisions ─────────────────────────────────────────────────

/// Whether a skill owned by `skill_owner` is visible to `viewer`.
///
/// Python's `load(owner)` is strict when a viewer is supplied: an ownerless
/// skill is hidden rather than shared with every authenticated user.
#[must_use]
pub fn visible_to_owner(skill_owner: Option<&str>, viewer: Option<&str>) -> bool {
    match viewer {
        None => true,
        Some(viewer) => skill_owner.is_some_and(|owner| owner == viewer),
    }
}

/// True when a skill belongs in the system-prompt index.
///
/// Published skills and teacher-escalation drafts are included; a user's draft
/// is work in progress. An explicit active-toolset list is required before
/// toolset gates apply.
#[must_use]
pub fn index_visible(
    skill: &Skill,
    platform: Option<&str>,
    active_toolsets: Option<&[String]>,
) -> bool {
    if !(skill.status.is_published()
        || (skill.status == SkillStatus::Draft && skill.source == SkillSource::TeacherEscalation))
    {
        return false;
    }
    if platform.is_some_and(|platform| {
        !skill.platforms.is_empty() && !skill.platforms.iter().any(|item| item == platform)
    }) {
        return false;
    }
    let Some(active) = active_toolsets else {
        return true;
    };
    if skill
        .requires_toolsets
        .iter()
        .any(|required| !active.contains(required))
    {
        return false;
    }
    !skill
        .fallback_for_toolsets
        .iter()
        .any(|fallback| active.contains(fallback))
}

/// Outcome of the cheap dedup guard run before creating a learned skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddDecision {
    /// No near-duplicate; create a skill with this (possibly suffixed) name.
    Create {
        /// Unique slug to write.
        name: String,
    },
    /// A near-identical skill already exists; bump its usage instead.
    Duplicate {
        /// Name of the existing skill.
        original: String,
    },
}

/// Appropriates a unique slug: `base`, then `base-2`, `base-3`, ….
#[must_use]
pub fn unique_name(base: &str, existing: &[&str]) -> String {
    if existing.contains(&base) {
        let upper = existing.len().saturating_add(2);
        (2..=upper)
            .map(|index| format!("{base}-{index}"))
            .find(|candidate| !existing.contains(&candidate.as_str()))
            .unwrap_or_else(|| base.to_owned())
    } else {
        base.to_owned()
    }
}

/// Decides whether a skill should be created or deduplicated.
///
/// Only non-`user` sources get the Jaccard guard: a human explicitly asked for
/// their skill. The threshold and tokenisation come from [`crate::skills`].
#[must_use]
pub fn add_decision(
    base_name: &str,
    description: &str,
    when_to_use: &str,
    procedure: &[String],
    source: &str,
    existing: &[Skill],
) -> AddDecision {
    let names = existing
        .iter()
        .map(|skill| skill.name.as_str())
        .collect::<Vec<_>>();
    let name = unique_name(base_name, &names);
    if source == "user" {
        return AddDecision::Create { name };
    }
    let candidate_text = [base_name, description, when_to_use, &procedure.join(" ")].join(" ");
    let candidate = tokenize(&candidate_text);
    if candidate.is_empty() {
        return AddDecision::Create { name };
    }
    for skill in existing {
        let prior = [
            skill.name.as_str(),
            skill.description.as_str(),
            skill.body.when_to_use.as_str(),
            &skill.body.procedure.join(" "),
        ]
        .join(" ");
        if jaccard(&candidate, &tokenize(&prior)) >= DEDUP_THRESHOLD {
            return AddDecision::Duplicate {
                original: skill.name.clone(),
            };
        }
    }
    AddDecision::Create { name }
}

/// Relevance search over parsed skills, delegating scoring to
/// [`crate::skills::search_relevant_skills`].
#[must_use]
pub fn search<'a>(
    query: &str,
    skills: &'a [Skill],
    threshold: f64,
    max_items: usize,
    min_confidence: f64,
) -> Vec<&'a Skill> {
    let views = skills.iter().map(Skill::search_view).collect::<Vec<_>>();
    let selected = search_relevant_skills(query, &views, threshold, max_items, min_confidence);
    selected
        .into_iter()
        .filter_map(|view| {
            views
                .iter()
                .position(|candidate| std::ptr::eq(candidate, view))
                .and_then(|index| skills.get(index))
        })
        .collect()
}

// ─── Skill test verdict (advisory) ───────────────────────────────────────────

/// Parses one of the five verdict spellings the judge is allowed to emit.
#[must_use]
pub fn parse_verdict(raw: &str) -> Option<Verdict> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pass" => Some(Verdict::Pass),
        "needs_work" => Some(Verdict::NeedsWork),
        "fail" => Some(Verdict::Fail),
        "inconclusive" => Some(Verdict::Inconclusive),
        "unknown" => Some(Verdict::Unknown),
        _ => None,
    }
}

/// Drops `<think>`/`<thinking>` blocks from judge output, including an
/// unfinished block that ran out of tokens.
#[must_use]
pub fn strip_thinking(raw: &str) -> String {
    let lowered = raw.to_ascii_lowercase();
    let mut kept = String::with_capacity(raw.len());
    let mut cursor = 0;
    while let Some(offset) = lowered[cursor..].find("<think") {
        let start = cursor + offset;
        kept.push_str(&raw[cursor..start]);
        let Some(open_end) = lowered[start..].find('>') else {
            return kept;
        };
        let body_start = start + open_end + 1;
        let Some(close) = lowered[body_start..].find("</think") else {
            return kept;
        };
        let close_start = body_start + close;
        let Some(close_end) = lowered[close_start..].find('>') else {
            return kept;
        };
        cursor = close_start + close_end + 1;
    }
    kept.push_str(&raw[cursor..]);
    kept
}

/// Balanced `{…}` spans in model output, ignoring braces inside strings.
fn json_candidates(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let mut candidates = Vec::new();
    let mut open = None;
    let mut depth = 0_usize;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    for (index, &byte) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote == Some(b'"') && byte == b'\\' {
            escaped = true;
            continue;
        }
        if let Some(mark) = quote {
            if byte == mark {
                quote = None;
            }
            continue;
        }
        match byte {
            b'"' => quote = Some(byte),
            b'{' => {
                if depth == 0 {
                    open = Some(index);
                }
                depth += 1;
            }
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0
                    && let Some(start) = open.take()
                {
                    let fragment = &text[start..=index];
                    candidates.push(fragment.to_owned());
                    let lenient = fragment.replace(",}", "}").replace(",]", "]");
                    if lenient != fragment {
                        candidates.push(lenient);
                    }
                }
            }
            _ => {}
        }
    }
    candidates
}

/// Last-resort verdict extraction from prose, matching `_VERDICT_PROSE_RE`.
fn prose_verdict(text: &str) -> Option<Verdict> {
    let lowered = text.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(offset) = lowered[cursor..].find("verdict") {
        let mut index = cursor + offset + "verdict".len();
        while let Some(character) = lowered[index..].chars().next() {
            if matches!(character, '"' | '\'' | ':' | ' ' | '\t' | '\n' | '\r') {
                index += character.len_utf8();
            } else {
                break;
            }
        }
        let rest = &lowered[index..];
        if rest.starts_with("=\"") || rest.starts_with("='") {
            index += 2;
        } else if rest.starts_with('"') || rest.starts_with('\'') {
            index += 1;
        }
        let tail = &lowered[index..];
        for spelling in ["needs_work", "inconclusive", "pass", "fail"] {
            if tail.starts_with(spelling) {
                return parse_verdict(spelling);
            }
        }
        cursor = index.max(cursor + 1);
    }
    None
}

/// A parsed judge report. Every field is bounded to the same limits as the
/// Python evaluator so untrusted model output cannot grow the audit log.
#[derive(Debug, Clone, PartialEq)]
pub struct JudgeReport {
    /// The graded verdict.
    pub verdict: Verdict,
    /// Judge confidence clamped to `[0, 1]`.
    pub confidence: f64,
    /// One short sentence, at most 400 characters.
    pub summary: String,
    /// At most eight issues of at most 200 characters each.
    pub issues: Vec<String>,
}

impl JudgeReport {
    /// Extracts a report from raw LLM output.
    ///
    /// Looks at every balanced JSON object (keeping the last one carrying a
    /// verdict), retries with trailing commas removed, and finally falls back
    /// to a verdict keyword in prose. `None` means the output was unusable; the
    /// caller treats that as [`Verdict::Unknown`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let text = strip_thinking(raw);
        let mut data: Option<Json> = None;
        for candidate in json_candidates(&text) {
            if let Ok(value @ Json::Object(_)) = parse_json(&candidate)
                && value.get("verdict").is_some()
            {
                data = Some(value);
            }
        }
        let mut verdict = data
            .as_ref()
            .and_then(|value| value.get("verdict"))
            .and_then(Json::as_str)
            .and_then(parse_verdict);
        if verdict.is_none()
            && let Some(found) = prose_verdict(&text)
        {
            verdict = Some(found);
            if data.is_none() {
                data = Some(Json::Object(Vec::new()));
            }
        }
        let data = data?;
        let verdict = verdict?;
        let raw_confidence = data.get("confidence").and_then(Json::as_f64).unwrap_or(0.0);
        let confidence = if raw_confidence.is_nan() {
            0.0
        } else {
            raw_confidence.clamp(0.0, 1.0)
        };
        let summary = data
            .get("summary")
            .and_then(Json::as_str)
            .unwrap_or("")
            .chars()
            .take(400)
            .collect();
        let issues = data
            .get("issues")
            .and_then(Json::as_array)
            .unwrap_or(&[])
            .iter()
            .filter_map(Json::as_str)
            .filter(|issue| !issue.trim().is_empty())
            .take(8)
            .map(|issue| issue.chars().take(200).collect())
            .collect();
        Some(Self {
            verdict,
            confidence,
            summary,
            issues,
        })
    }
}

/// Keeps the head and tail of a transcript, matching the judge's `_clip`.
#[must_use]
pub fn clip_transcript(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "(no output produced)".to_owned();
    }
    if trimmed.chars().count() <= limit {
        return trimmed.to_owned();
    }
    let head = limit / 4;
    let head_text: String = trimmed.chars().take(head).collect();
    let tail: String = trimmed
        .chars()
        .skip(trimmed.chars().count() - (limit - head))
        .collect();
    format!("{head_text}\n\n…[transcript trimmed for length]…\n\n{tail}")
}

/// The effect a verdict has on a skill's status. Only `Unchanged` exists on
/// the advisory path: a test can never publish, demote or delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusEffect {
    /// Leave publication status exactly as it was.
    Unchanged,
}

/// The effect a verdict has on a skill's stored body. Only `None` exists on
/// the advisory path: a test never rewrites the skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteEffect {
    /// Leave the stored markdown untouched.
    None,
}

/// Result of a *manual* skill test.
///
/// Confidence is the only thing a verdict may nudge. There is no status field,
/// no deletion flag and no markdown payload here, so a failed test cannot
/// mutate a skill even indirectly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdvisoryOutcome {
    /// The recorded verdict.
    pub verdict: Verdict,
    /// Optional confidence nudge; `None` leaves the stored score alone.
    pub confidence: Option<f64>,
}

impl AdvisoryOutcome {
    /// Builds the advisory result for a verdict, reusing the confidence table
    /// in [`crate::skills`].
    #[must_use]
    pub const fn from_verdict(verdict: Verdict) -> Self {
        Self {
            verdict,
            confidence: confidence_for_verdict(verdict),
        }
    }

    /// Always [`StatusEffect::Unchanged`].
    #[must_use]
    pub const fn status_effect(&self) -> StatusEffect {
        StatusEffect::Unchanged
    }

    /// Always [`RewriteEffect::None`].
    #[must_use]
    pub const fn rewrite_effect(&self) -> RewriteEffect {
        RewriteEffect::None
    }
}

/// Converts an unparseable judge response into the advisory unknown verdict.
#[must_use]
pub const fn advisory_outcome(report: Option<&JudgeReport>) -> AdvisoryOutcome {
    match report {
        Some(report) => AdvisoryOutcome::from_verdict(report.verdict),
        None => AdvisoryOutcome::from_verdict(Verdict::Unknown),
    }
}

// ─── Audit-all state machine ─────────────────────────────────────────────────

/// Confidence assigned to a clean audit pass.
pub const PASS_CONFIDENCE: f64 = 0.95;
/// Confidence after a successful self-edit retry.
pub const SELF_EDIT_PASS_CONFIDENCE: f64 = 0.85;
/// Confidence after a successful teacher rewrite.
pub const TEACHER_PASS_CONFIDENCE: f64 = 0.8;
/// Confidence of a skill that survived the whole pipeline still failing.
pub const EXHAUSTED_CONFIDENCE: f64 = 0.35;

/// Cancellation signal injected into each audit transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Cancellation {
    /// Keep running.
    #[default]
    Active,
    /// Stop before applying any effect.
    Requested,
}

impl Cancellation {
    /// True when this transition must be abandoned.
    #[must_use]
    pub const fn is_requested(self) -> bool {
        matches!(self, Self::Requested)
    }
}

/// Awaiting the first agent run and judge.
#[derive(Debug)]
pub struct Pending {
    status: SkillStatus,
    confidence: f64,
}

/// A failing test was judged; the worker must self-edit.
#[derive(Debug)]
pub struct AfterTest {
    status: SkillStatus,
    confidence: f64,
    verdict: Verdict,
}

/// The self-edit retry also failed; a teacher rewrite is the last fix.
#[derive(Debug)]
pub struct AfterSelfEdit {
    status: SkillStatus,
    confidence: f64,
    verdict: Verdict,
}

/// The teacher rewrite is pending or has just been tested.
#[derive(Debug)]
pub struct AfterTeacher {
    status: SkillStatus,
    confidence: f64,
    verdict: Verdict,
}

/// Terminal state: the full pipeline ran (or was cut short by a pass). Only
/// this state can be finalised into a status change.
#[derive(Debug, Clone, PartialEq)]
pub struct Complete {
    status: SkillStatus,
    verdict: Verdict,
    confidence: f64,
    by_teacher: bool,
    exhausted: bool,
}

/// The audit run, parameterised by its current phase.
#[derive(Debug)]
pub struct AuditRun<Phase> {
    name: String,
    phase: Phase,
}

/// What a transition produced. `Finish` is the only path to [`Complete`].
#[derive(Debug)]
pub enum Transition<Next> {
    /// Continue into the named next phase; nothing was applied.
    Continue(AuditRun<Next>),
    /// The pipeline reached a terminal decision.
    Finish(AuditRun<Complete>),
    /// Cancellation was observed before any effect.
    Cancelled,
}

/// The user's audit publishing policy.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuditPolicy {
    /// Whether passing skills may be auto-published.
    pub auto_publish: bool,
    /// Minimum confidence for auto-publication.
    pub min_confidence: f64,
}

impl Default for AuditPolicy {
    fn default() -> Self {
        Self {
            auto_publish: true,
            min_confidence: 0.85,
        }
    }
}

/// A status reached after audit finalisation. Deletion is deliberately not a
/// variant: no audit path can delete a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalStatus {
    /// The skill is published.
    Published,
    /// The skill is a draft for manual review.
    Draft,
}

/// How the status changed, if it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusChange {
    /// The skill kept its prior status.
    Unchanged,
    /// It was already published and stayed published.
    KeepPublished,
    /// A draft was promoted by policy.
    PromoteToPublished,
    /// A published skill was demoted after the full audit pipeline failed.
    DemoteToDraft,
}

/// The final, applicable audit decision.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FinalDecision {
    /// Status to write.
    pub status: FinalStatus,
    /// The transition from the original status.
    pub change: StatusChange,
    /// Confidence to write.
    pub confidence: f64,
    /// Verdict that produced the decision.
    pub verdict: Verdict,
}

impl AuditRun<Pending> {
    /// Starts an audit for a skill at its current status and confidence.
    #[must_use]
    pub fn start(name: &str, status: SkillStatus, confidence: f64) -> Self {
        Self {
            name: name.to_owned(),
            phase: Pending { status, confidence },
        }
    }

    /// Applies the first test verdict.
    ///
    /// A pass or inconclusive result finishes immediately; `needs_work` and
    /// `fail` only open the self-edit phase — no status decision is available
    /// yet, so a test failure alone cannot demote the skill.
    #[must_use]
    pub fn after_test(self, verdict: Verdict, cancel: Cancellation) -> Transition<AfterTest> {
        if cancel.is_requested() {
            return Transition::Cancelled;
        }
        match verdict {
            Verdict::Pass | Verdict::Inconclusive | Verdict::Unknown => {
                Transition::Finish(self.finish(verdict, false, false))
            }
            Verdict::NeedsWork | Verdict::Fail => Transition::Continue(AuditRun {
                name: self.name,
                phase: AfterTest {
                    status: self.phase.status,
                    confidence: self.phase.confidence,
                    verdict,
                },
            }),
        }
    }

    fn finish(self, verdict: Verdict, by_teacher: bool, exhausted: bool) -> AuditRun<Complete> {
        let confidence = if exhausted {
            EXHAUSTED_CONFIDENCE
        } else {
            match verdict {
                Verdict::Pass if by_teacher => TEACHER_PASS_CONFIDENCE,
                Verdict::Pass => PASS_CONFIDENCE,
                _ => self.phase.confidence,
            }
        };
        AuditRun {
            name: self.name,
            phase: Complete {
                status: self.phase.status,
                verdict,
                confidence,
                by_teacher,
                exhausted,
            },
        }
    }
}

impl AuditRun<AfterTest> {
    /// Applies the self-edit retry. `None` means no usable rewrite was
    /// produced, so no retry ran.
    #[must_use]
    pub fn after_self_edit(
        self,
        retry: Option<Verdict>,
        teacher_available: bool,
        cancel: Cancellation,
    ) -> Transition<AfterTeacher> {
        if cancel.is_requested() {
            return Transition::Cancelled;
        }
        if retry == Some(Verdict::Pass) {
            return Transition::Finish(AuditRun {
                name: self.name,
                phase: Complete {
                    status: self.phase.status,
                    verdict: Verdict::Pass,
                    confidence: SELF_EDIT_PASS_CONFIDENCE,
                    by_teacher: false,
                    exhausted: false,
                },
            });
        }
        let verdict = retry.unwrap_or(self.phase.verdict);
        if teacher_available {
            Transition::Continue(AuditRun {
                name: self.name,
                phase: AfterTeacher {
                    status: self.phase.status,
                    confidence: self.phase.confidence,
                    verdict,
                },
            })
        } else {
            Transition::Finish(AuditRun {
                name: self.name,
                phase: Complete {
                    status: self.phase.status,
                    verdict,
                    confidence: EXHAUSTED_CONFIDENCE,
                    by_teacher: false,
                    exhausted: true,
                },
            })
        }
    }
}

impl AuditRun<AfterTeacher> {
    /// Applies the teacher rewrite and student-model retry.
    #[must_use]
    pub fn after_teacher(
        self,
        rewrite_applied: bool,
        retry: Option<Verdict>,
        cancel: Cancellation,
    ) -> Transition<AfterTeacher> {
        if cancel.is_requested() {
            return Transition::Cancelled;
        }
        let passed = retry == Some(Verdict::Pass);
        Transition::Finish(AuditRun {
            name: self.name,
            phase: Complete {
                status: self.phase.status,
                verdict: retry.unwrap_or(self.phase.verdict),
                confidence: if passed {
                    TEACHER_PASS_CONFIDENCE
                } else {
                    EXHAUSTED_CONFIDENCE
                },
                by_teacher: rewrite_applied,
                exhausted: !passed,
            },
        })
    }
}

/// Accessors for a run waiting on the self-edit retry.
impl AuditRun<AfterTest> {
    /// The verdict that opened this phase.
    #[must_use]
    pub const fn verdict(&self) -> Verdict {
        self.phase.verdict
    }

    /// The skill's status, still unchanged.
    #[must_use]
    pub fn status(&self) -> &SkillStatus {
        &self.phase.status
    }

    /// The skill's confidence, still unchanged.
    #[must_use]
    pub const fn confidence(&self) -> f64 {
        self.phase.confidence
    }
}

/// Accessors for a run waiting on the teacher rewrite.
impl AuditRun<AfterSelfEdit> {
    /// The last verdict seen.
    #[must_use]
    pub const fn verdict(&self) -> Verdict {
        self.phase.verdict
    }

    /// The skill's status, still unchanged.
    #[must_use]
    pub fn status(&self) -> &SkillStatus {
        &self.phase.status
    }

    /// The skill's confidence, still unchanged.
    #[must_use]
    pub const fn confidence(&self) -> f64 {
        self.phase.confidence
    }
}

/// Accessors for a run that just finished the teacher retry.
impl AuditRun<AfterTeacher> {
    /// The last verdict seen.
    #[must_use]
    pub const fn verdict(&self) -> Verdict {
        self.phase.verdict
    }

    /// The skill's status, still unchanged.
    #[must_use]
    pub fn status(&self) -> &SkillStatus {
        &self.phase.status
    }

    /// The skill's confidence, still unchanged.
    #[must_use]
    pub const fn confidence(&self) -> f64 {
        self.phase.confidence
    }
}

impl<Phase> AuditRun<Phase> {
    /// The skill being audited.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl AuditRun<Complete> {
    /// The confidence the pipeline decided to store.
    #[must_use]
    pub const fn confidence(&self) -> f64 {
        self.phase.confidence
    }

    /// The final verdict.
    #[must_use]
    pub const fn verdict(&self) -> Verdict {
        self.phase.verdict
    }

    /// Whether every fix step was tried and still failed.
    #[must_use]
    pub const fn exhausted(&self) -> bool {
        self.phase.exhausted
    }

    /// Turns the completed run into an applicable status decision.
    ///
    /// This method exists only on [`AuditRun<Complete>`]. An exhausted run can
    /// demote a published skill, but only because the whole pipeline ran; a
    /// bare test failure lives in [`AfterSelfEdit`] and cannot reach here.
    #[must_use]
    pub fn finalize(self, policy: AuditPolicy, necessity: Option<&Necessity>) -> FinalDecision {
        let necessary = necessity.is_none_or(|judgment| judgment.necessary);
        let publish = policy.auto_publish
            && necessary
            && !self.phase.exhausted
            && self.phase.verdict == Verdict::Pass
            && self.phase.confidence >= policy.min_confidence;
        let status = if publish {
            FinalStatus::Published
        } else {
            FinalStatus::Draft
        };
        let change = match (self.phase.status, status) {
            (SkillStatus::Published, FinalStatus::Published) => StatusChange::KeepPublished,
            (SkillStatus::Draft | SkillStatus::Other(_), FinalStatus::Published) => {
                StatusChange::PromoteToPublished
            }
            (SkillStatus::Published, FinalStatus::Draft) => StatusChange::DemoteToDraft,
            (SkillStatus::Draft | SkillStatus::Other(_), FinalStatus::Draft) => {
                StatusChange::Unchanged
            }
        };
        FinalDecision {
            status,
            change,
            confidence: self.phase.confidence,
            verdict: self.phase.verdict,
        }
    }
}

// ─── Import validation ───────────────────────────────────────────────────────

/// Which allowlisted host class a URL belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostClass {
    /// A GitHub host; fetching from it is permitted.
    GitHub,
    /// A skills.sh host; it must redirect to [`HostClass::GitHub`] first.
    SkillsSh,
}

/// Extracts the explicit scheme of a URL, if it has one.
fn explicit_scheme(url: &str) -> Option<&str> {
    let scheme = url.split_once("://")?.0;
    (!scheme.is_empty()).then_some(scheme)
}

/// Pure hostname extraction, mirroring `urlparse(url).hostname`.
///
/// Handles an explicit HTTP(S) scheme, a schemeless host (optionally with a
/// port), userinfo, and path/query/fragment delimiters. Opaque schemes such as
/// `javascript:` are rejected rather than parsed as hosts.
fn extract_host(url: &str) -> Option<&str> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(scheme) = explicit_scheme(trimmed) {
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        return host_from_authority(&trimmed[scheme.len() + 3..]);
    }
    if let Some((_, tail)) = trimmed.split_once(':')
        && !tail.starts_with(|character: char| character.is_ascii_digit())
    {
        return None;
    }
    host_from_authority(trimmed)
}

fn host_from_authority(authority: &str) -> Option<&str> {
    let host_port = authority
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default();
    let host = host_port
        .rsplit_once(':')
        .map_or(host_port, |(host, _port)| host);
    (!host.is_empty()).then_some(host)
}

/// Classifies an import URL without touching the network.
///
/// A non-allowlisted host is refused before any caller can fetch it. A
/// `skills.sh` host is allowed only as an entry point: the caller must follow
/// its redirect with [`assert_github_url`] before downloading anything.
///
/// # Errors
///
/// [`ImportError::UnsupportedScheme`] for a non-HTTP(S) scheme and
/// [`ImportError::HostNotAllowed`] for anything off the allowlist.
pub fn classify_host(url: &str) -> Result<HostClass, ImportError> {
    if let Some(scheme) = explicit_scheme(url.trim())
        && !scheme.eq_ignore_ascii_case("http")
        && !scheme.eq_ignore_ascii_case("https")
    {
        return Err(ImportError::UnsupportedScheme(scheme.to_owned()));
    }
    let Some(host) = extract_host(url) else {
        return Err(ImportError::HostNotAllowed("unknown host".to_owned()));
    };
    let lowered = host.to_ascii_lowercase();
    if GITHUB_HOSTS.contains(&lowered.as_str()) {
        return Ok(HostClass::GitHub);
    }
    if SKILLS_SH_HOSTS.contains(&lowered.as_str()) {
        return Ok(HostClass::SkillsSh);
    }
    Err(ImportError::HostNotAllowed(host.to_owned()))
}

/// Refuses a URL that is not on the exact GitHub host allowlist.
///
/// Used for redirect targets and download URLs: substring tricks such as
/// `github.com.evil.example` do not pass.
///
/// # Errors
///
/// [`ImportError::HostNotAllowed`] when the host is not an exact allowlist
/// member, or [`ImportError::UnsupportedScheme`] for a non-HTTP(S) scheme.
pub fn assert_github_url(url: &str) -> Result<(), ImportError> {
    match classify_host(url)? {
        HostClass::GitHub => Ok(()),
        HostClass::SkillsSh => Err(ImportError::HostNotAllowed(url.to_owned())),
    }
}

/// Normalises a relative bundle path, refusing traversal and absolute paths.
///
/// # Errors
///
/// [`ImportError::UnsafePath`] for `..` segments, a leading `..`, backslashes
/// or an empty result.
pub fn safe_relpath(rel: &str) -> Result<String, ImportError> {
    if rel.contains('\\') {
        return Err(ImportError::UnsafePath(rel.to_owned()));
    }
    let trimmed = rel.trim();
    if trimmed.starts_with('/') {
        return Err(ImportError::UnsafePath(rel.to_owned()));
    }
    let without_root = trimmed;
    if without_root.starts_with("..") {
        return Err(ImportError::UnsafePath(rel.to_owned()));
    }
    let parts = without_root
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".");
    let mut cleaned = Vec::new();
    for part in parts {
        if part == ".." {
            return Err(ImportError::UnsafePath(rel.to_owned()));
        }
        cleaned.push(part);
    }
    if cleaned.is_empty() {
        return Err(ImportError::UnsafePath(rel.to_owned()));
    }
    Ok(cleaned.join("/"))
}

/// True when a bundle file name is on the text allowlist.
#[must_use]
pub fn is_text_file(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    TEXT_NAMES.contains(&lowered.as_str())
        || ALLOWED_SUFFIXES
            .iter()
            .any(|suffix| lowered.ends_with(suffix))
}

/// Checks the per-file byte cap.
///
/// # Errors
///
/// [`ImportError::FileTooLarge`] when `bytes` exceeds [`MAX_FILE_BYTES`].
pub fn check_file_bytes(path: &str, bytes: usize) -> Result<(), ImportError> {
    if bytes > MAX_FILE_BYTES {
        return Err(ImportError::FileTooLarge {
            path: path.to_owned(),
            bytes,
        });
    }
    Ok(())
}

/// Size and shape measurements returned by [`validate_bundle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BundleStats {
    /// Number of files, at most [`MAX_FILES`].
    pub files: usize,
    /// Sum of UTF-8 byte lengths, at most [`MAX_TOTAL_BYTES`].
    pub bytes: usize,
    /// Whether the bundle contains a `SKILL.md`.
    pub has_skill_md: bool,
}

/// Validates a whole bundle: count, per-file size, total size, relative paths
/// and suffix allowlist. All limits are inclusive — exactly 64 files and
/// exactly 2 MB pass, one more of either is refused.
///
/// # Errors
///
/// Returns the first [`ImportError`] that fails: an empty bundle, too many
/// files, an unsafe path, a disallowed suffix, an oversized file or an
/// oversized total.
pub fn validate_bundle<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<BundleStats, ImportError> {
    let mut stats = BundleStats {
        files: 0,
        bytes: 0,
        has_skill_md: false,
    };
    for (path, content) in entries {
        stats.files += 1;
        if stats.files > MAX_FILES {
            return Err(ImportError::TooManyFiles(stats.files));
        }
        let safe = safe_relpath(path)?;
        if !is_text_file(&safe) {
            return Err(ImportError::SuffixNotAllowed(safe));
        }
        check_file_bytes(&safe, content.len())?;
        stats.bytes = stats.bytes.saturating_add(content.len());
        if stats.bytes > MAX_TOTAL_BYTES {
            return Err(ImportError::BundleTooLarge(stats.bytes));
        }
        if safe.to_ascii_lowercase().ends_with("skill.md") {
            stats.has_skill_md = true;
        }
    }
    if stats.files == 0 {
        return Err(ImportError::EmptyBundle);
    }
    Ok(stats)
}

/// Locates the bundle's `SKILL.md` entry.
///
/// # Errors
///
/// [`ImportError::EmptyBundle`] when no such entry exists.
pub fn pick_skill_md<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<(&'a str, &'a str), ImportError> {
    entries
        .into_iter()
        .find(|(path, _)| path.to_ascii_lowercase().ends_with("skill.md"))
        .ok_or(ImportError::EmptyBundle)
}
