//! More pure decisions: contacts/CardDAV, blind compare, workspace vetting,
//! preferences, voice recording, mini-app sandboxing, emoji/font/colour/lang
//! helpers, window snapping and onboarding tours.
//!
//! Every function here is a *decision*: it consumes values the caller already
//! observed and returns a value the caller applies. There is no IO, no clock,
//! no randomness, no network and no subprocess. In particular:
//!
//! * [`parse_vcards`] is all-or-nothing — a malformed card refuses the whole
//!   blob instead of yielding a partial contact list.
//! * [`start_comparison`] cannot put a model identity into a blind response,
//!   and [`session_name`] names blind sessions by their neutral slot.
//! * [`vet_workspace`] refuses filesystem roots, and [`containment`] refuses
//!   paths that escape the allowed root by a `..` component.
//! * [`emoji_fetch_decision`] never honours a caller-supplied origin, so a
//!   privileged caller cannot turn the same-origin proxy into an SSRF relay.
//! * [`SandboxPolicy::default`] grants no capabilities at all: network and
//!   filesystem stay denied for owners and admins alike.

#![deny(missing_docs)]

use std::{collections::BTreeSet, fmt};

// ─── T2301 — vCard unfold/parse and CardDAV credential hygiene ──────────────

/// Largest vCard blob accepted by [`parse_vcards`].
pub const MAX_VCARD_BYTES: usize = 256 * 1024;
/// Largest number of physical lines accepted in one card.
pub const MAX_VCARD_LINES: usize = 512;
/// Largest number of properties accepted in one card.
pub const MAX_VCARD_PROPERTIES: usize = 128;
/// Prefix the Python secret store puts on an encrypted-at-rest value.
pub const ENCRYPTED_PREFIX: &str = "enc:";

/// Why a vCard blob was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VCardError {
    /// Empty input.
    Empty,
    /// Byte or line limit exceeded.
    TooLarge,
    /// The card does not start with `BEGIN:VCARD`.
    MissingBegin,
    /// The card does not end with `END:VCARD`.
    MissingEnd,
    /// More than one card was supplied where one was expected.
    NestedCard,
    /// A required `VERSION` line is absent.
    MissingVersion,
    /// The `VERSION` value is not one the parser understands.
    UnsupportedVersion,
    /// A line is not a syntactically valid content line.
    MalformedLine,
    /// A card had no recognisable identity property.
    NoIdentity,
}

impl VCardError {
    /// Stable, secret-free reason string.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "vCard is empty",
            Self::TooLarge => "vCard exceeds the size limit",
            Self::MissingBegin => "vCard is missing BEGIN:VCARD",
            Self::MissingEnd => "vCard is missing END:VCARD",
            Self::NestedCard => "more than one vCard in a single card",
            Self::MissingVersion => "vCard is missing VERSION",
            Self::UnsupportedVersion => "unsupported vCard VERSION",
            Self::MalformedLine => "malformed vCard content line",
            Self::NoIdentity => "vCard has no name, email, phone or address",
        }
    }
}

/// One parsed contact.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VCard {
    /// Formatted name (`FN`).
    pub name: Option<String>,
    /// Distinct `EMAIL` values, in card order.
    pub emails: Vec<String>,
    /// Distinct `TEL` values, in card order.
    pub phones: Vec<String>,
    /// Unique identifier (`UID`).
    pub uid: Option<String>,
    /// Human-readable address reconstructed from the seven `ADR` components.
    pub address: Option<String>,
}

/// Unfold RFC 6350 §3.2 folded lines: a newline followed by one space or tab
/// is removed together with that continuation character.
///
/// CRLF, LF and lone CR line endings are all normalised to LF. The operation
/// is byte-oriented and never rewrites property values.
#[must_use]
pub fn unfold_vcard(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
                if matches!(bytes.get(index + 1), Some(b' ' | b'\t')) {
                    index += 2;
                } else {
                    out.push('\n');
                    index += 1;
                }
            }
            b'\n' => {
                if matches!(bytes.get(index + 1), Some(b' ' | b'\t')) {
                    index += 2;
                } else {
                    out.push('\n');
                    index += 1;
                }
            }
            byte if byte.is_ascii() => {
                out.push(char::from(byte));
                index += 1;
            }
            _ => {
                let rest = &input[index..];
                let ch = rest.chars().next().unwrap_or('\u{fffd}');
                out.push(ch);
                index += ch.len_utf8();
            }
        }
    }
    out
}

fn vunescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(next) => out.push(next),
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn property_name(raw: &str) -> Option<&str> {
    let head = raw.split(';').next()?;
    // An RFC 6350 group prefix (`item1.EMAIL`, `item2.TEL`, …) precedes the
    // property name; Apple Contacts and iCloud emit it by default. Strip it
    // before validating the property token itself.
    let name = head.split_once('.').map_or(head, |(_, tail)| tail);
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return None;
    }
    Some(name)
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'
}

fn valid_content_line(line: &str) -> bool {
    let Some((head, _)) = line.split_once(':') else {
        return false;
    };
    let Some(name) = head.split(';').next() else {
        return false;
    };
    // Group prefix, property name and parameters must not contain whitespace,
    // quotes or control characters — those would allow property injection.
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        && !head
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte == b'"' || byte < 0x20)
}

fn parse_one_card(input: &str) -> Result<VCard, VCardError> {
    if input.trim().is_empty() {
        return Err(VCardError::Empty);
    }
    if input.len() > MAX_VCARD_BYTES {
        return Err(VCardError::TooLarge);
    }
    let unfolded = unfold_vcard(input);
    let trimmed = unfolded.trim();
    let lines: Vec<&str> = trimmed.split('\n').map(str::trim).collect();
    if lines.len() > MAX_VCARD_LINES {
        return Err(VCardError::TooLarge);
    }
    let first = lines.first().copied().unwrap_or_default();
    if !first.eq_ignore_ascii_case("BEGIN:VCARD") {
        return Err(VCardError::MissingBegin);
    }
    if !lines
        .last()
        .copied()
        .unwrap_or_default()
        .eq_ignore_ascii_case("END:VCARD")
    {
        return Err(VCardError::MissingEnd);
    }
    let body = &lines[1..lines.len() - 1];
    let mut card = VCard::default();
    let mut saw_version = false;
    for line in body {
        if line.eq_ignore_ascii_case("BEGIN:VCARD") {
            return Err(VCardError::NestedCard);
        }
        if line.eq_ignore_ascii_case("END:VCARD") {
            return Err(VCardError::MissingEnd);
        }
        if !valid_content_line(line) {
            return Err(VCardError::MalformedLine);
        }
        let (head, value) = line.split_once(':').unwrap_or_default();
        let Some(name) = property_name(head) else {
            return Err(VCardError::MalformedLine);
        };
        let name = name.to_ascii_uppercase();
        match name.as_str() {
            "VERSION" => {
                saw_version = true;
                if value != "3.0" && value != "4.0" {
                    return Err(VCardError::UnsupportedVersion);
                }
            }
            "FN" => card.name = Some(vunescape(value)),
            "EMAIL" => {
                let email = vunescape(value);
                if !email.is_empty() && !card.emails.contains(&email) {
                    card.emails.push(email);
                }
            }
            "TEL" => {
                let phone = vunescape(value);
                if !phone.is_empty() && !card.phones.contains(&phone) {
                    card.phones.push(phone);
                }
            }
            "ADR" => {
                let joined = value
                    .split(';')
                    .map(|part| vunescape(part).trim().to_owned())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                if !joined.is_empty() {
                    card.address = Some(joined);
                }
            }
            "UID" => card.uid = Some(vunescape(value)),
            _ => {}
        }
    }
    if !saw_version {
        return Err(VCardError::MissingVersion);
    }
    if card.name.is_none()
        && card.emails.is_empty()
        && card.phones.is_empty()
        && card.address.is_none()
    {
        return Err(VCardError::NoIdentity);
    }
    if card.name.as_ref().is_some_and(String::is_empty) {
        card.name = None;
    }
    Ok(card)
}

/// Parse one vCard, failing closed on any structural problem.
///
/// Unlike Python's permissive `_parse_vcards`, a malformed card is never
/// reduced to whichever properties happened to parse.
///
/// # Errors
///
/// Returns a [`VCardError`] for empty, oversized, structurally incomplete or
/// syntactically malformed input.
pub fn parse_vcard(input: &str) -> Result<VCard, VCardError> {
    parse_one_card(input)
}

/// Parse a stream of vCards, all-or-nothing.
///
/// A single bad card refuses the whole stream: the caller never receives a
/// partial contact list that omitted the malformed card.
///
/// # Errors
///
/// Returns a [`VCardError`] if the prefix before the first card is not blank
/// or if any card is malformed.
pub fn parse_vcards(input: &str) -> Result<Vec<VCard>, VCardError> {
    if input.trim().is_empty() {
        return Err(VCardError::Empty);
    }
    if input.len() > MAX_VCARD_BYTES {
        return Err(VCardError::TooLarge);
    }
    let prefix = input.split("BEGIN:VCARD").next().unwrap_or_default();
    if !prefix.trim().is_empty() {
        return Err(VCardError::MissingBegin);
    }
    let mut cards = Vec::new();
    for chunk in input.split("BEGIN:VCARD").skip(1) {
        let card = parse_one_card(&format!("BEGIN:VCARD{chunk}"))?;
        if cards.len() >= MAX_VCARD_PROPERTIES {
            return Err(VCardError::TooLarge);
        }
        cards.push(card);
    }
    if cards.is_empty() {
        Err(VCardError::MissingBegin)
    } else {
        Ok(cards)
    }
}

/// A `CardDAV` password. Its `Debug` output never contains the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct CarddavPassword(String);

impl CarddavPassword {
    /// Wrap a password supplied by the caller.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret, for the caller's encryption step only.
    #[must_use]
    pub fn as_secret(&self) -> &str {
        &self.0
    }

    /// Whether there is anything to store.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for CarddavPassword {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CarddavPassword([redacted])")
    }
}

/// What the caller must do with a `CardDAV` password before persisting it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialWrite {
    /// Encrypt the value with the caller's key and store the ciphertext.
    Encrypt,
    /// Store nothing (an absent or explicitly cleared password).
    Clear,
}

/// Decide how a `CardDAV` password may be written. Non-empty secrets must be
/// encrypted; there is no decision variant that returns the plaintext for
/// storage.
#[must_use]
pub const fn credential_write_decision(password: &CarddavPassword) -> CredentialWrite {
    if password.is_empty() {
        CredentialWrite::Clear
    } else {
        CredentialWrite::Encrypt
    }
}

/// Opaque ciphertext produced by the caller's crypto layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedCredential(String);

impl EncryptedCredential {
    /// Wrap ciphertext that is already encrypted at rest.
    #[must_use]
    pub fn new(ciphertext: impl Into<String>) -> Self {
        Self(ciphertext.into())
    }

    /// The ciphertext, for the caller's decryption step.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// A stored `CardDAV` credential, in an encrypted or (legacy) plaintext shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredCredential {
    /// Properly encrypted at rest.
    Encrypted(EncryptedCredential),
    /// Historic plaintext value, read-only and never produced by a write.
    LegacyPlaintext(CarddavPassword),
}

impl StoredCredential {
    /// The value a config response exposes: presence only, never the secret.
    #[must_use]
    pub const fn masked(&self) -> &'static str {
        match self {
            Self::Encrypted(ciphertext) if ciphertext.0.is_empty() => "",
            Self::LegacyPlaintext(password) if password.0.is_empty() => "",
            Self::Encrypted(_) | Self::LegacyPlaintext(_) => "***",
        }
    }

    /// Whether this value still needs migration to encrypted storage.
    #[must_use]
    pub const fn needs_migration(&self) -> bool {
        matches!(self, Self::LegacyPlaintext(_))
    }
}

// ─── T2302 — blind compare and vote ─────────────────────────────────────────

/// One of the two compared models.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The first submitted model.
    A,
    /// The second submitted model.
    B,
}

impl Slot {
    /// Token Python records as the winner (`a` or `b`).
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    /// Neutral name used for a blind helper session.
    #[must_use]
    pub const fn session_name(self) -> &'static str {
        match self {
            Self::A => "Model A",
            Self::B => "Model B",
        }
    }
}

/// Which physical side a model occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlindMapping {
    /// Model on the left pane.
    pub left: Slot,
    /// Model on the right pane.
    pub right: Slot,
}

impl BlindMapping {
    /// The stable, non-swapped mapping.
    #[must_use]
    pub const fn identity() -> Self {
        Self {
            left: Slot::A,
            right: Slot::B,
        }
    }

    /// The swapped mapping.
    #[must_use]
    pub const fn swapped() -> Self {
        Self {
            left: Slot::B,
            right: Slot::A,
        }
    }

    /// Model occupying this side.
    #[must_use]
    pub const fn slot_on(self, side: Side) -> Slot {
        match side {
            Side::Left => self.left,
            Side::Right => self.right,
        }
    }
}

/// A pane of a comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Left pane.
    Left,
    /// Right pane.
    Right,
}

/// Build the left/right mapping from a caller-supplied coin flip.
#[must_use]
pub const fn blind_mapping(is_blind: bool, swap: bool) -> BlindMapping {
    if is_blind && swap {
        BlindMapping::swapped()
    } else {
        BlindMapping::identity()
    }
}

/// The response a caller may see before voting.
///
/// In blind mode every identity-bearing field is `None`; the only names it
/// carries are the neutral slot names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicComparison {
    /// Left session id supplied by the caller.
    pub session_left: String,
    /// Right session id supplied by the caller.
    pub session_right: String,
    /// Model on the left, withheld while blind.
    pub model_left: Option<String>,
    /// Model on the right, withheld while blind.
    pub model_right: Option<String>,
    /// Left/right mapping, withheld while blind.
    pub mapping: Option<BlindMapping>,
    /// Whether the comparison is blind.
    pub is_blind: bool,
}

/// Build a public comparison response from caller-supplied ids.
///
/// `session_a` and `session_b` are opaque ids (Python uses UUIDs), never model
/// names; [`session_name`] produces the human-facing label instead.
#[must_use]
pub fn start_comparison(
    model_a: &str,
    model_b: &str,
    session_a: &str,
    session_b: &str,
    is_blind: bool,
    swap: bool,
) -> PublicComparison {
    let mapping = blind_mapping(is_blind, swap);
    let left_session = if mapping.left == Slot::A {
        session_a
    } else {
        session_b
    };
    let right_session = if mapping.right == Slot::A {
        session_a
    } else {
        session_b
    };
    let model_left = if mapping.left == Slot::A {
        model_a
    } else {
        model_b
    };
    let model_right = if mapping.right == Slot::A {
        model_a
    } else {
        model_b
    };
    PublicComparison {
        session_left: left_session.to_owned(),
        session_right: right_session.to_owned(),
        model_left: (!is_blind).then(|| model_left.to_owned()),
        model_right: (!is_blind).then(|| model_right.to_owned()),
        mapping: (!is_blind).then_some(mapping),
        is_blind,
    }
}

/// Human-facing name for a comparison session: neutral while blind.
#[must_use]
pub fn session_name(model: &str, slot: Slot, is_blind: bool) -> String {
    if is_blind {
        slot.session_name().to_owned()
    } else {
        let short = model.rsplit('/').next().unwrap_or(model);
        format!("[CMP] {short}")
    }
}

/// The side the user voted for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteChoice {
    /// Left pane won.
    Left,
    /// Right pane won.
    Right,
    /// Neither pane won.
    Tie,
}

/// Why a vote was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoteError {
    /// This comparison already has a winner.
    AlreadyVoted,
    /// The winner token was not `left`, `right` or `tie`.
    InvalidWinner,
}

impl VoteError {
    /// Stable, secret-free reason string.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::AlreadyVoted => "Already voted",
            Self::InvalidWinner => "winner must be 'left', 'right', or 'tie'",
        }
    }
}

/// Model identities revealed by a completed vote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reveal {
    /// Model that occupied the left pane.
    pub left: String,
    /// Model that occupied the right pane.
    pub right: String,
}

/// The outcome of a recorded vote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoteOutcome {
    /// Stored winner token: `a`, `b` or `tie`.
    pub winner: String,
    /// Identities, available only once the vote has been recorded.
    pub revealed: Reveal,
}

/// Record a vote and reveal the identities.
///
/// # Errors
///
/// Returns [`VoteError::AlreadyVoted`] when `existing_winner` is `Some`, or
/// [`VoteError::InvalidWinner`] for an unrecognised choice.
pub fn record_vote(
    choice: VoteChoice,
    mapping: BlindMapping,
    model_a: &str,
    model_b: &str,
    existing_winner: Option<&str>,
) -> Result<VoteOutcome, VoteError> {
    if existing_winner.is_some() {
        return Err(VoteError::AlreadyVoted);
    }
    let model_on = |slot: Slot| {
        if slot == Slot::A { model_a } else { model_b }
    };
    let revealed = Reveal {
        left: model_on(mapping.left).to_owned(),
        right: model_on(mapping.right).to_owned(),
    };
    // Python stores the slot token (`a`/`b`/`tie`), not the model name. The
    // identities live in `revealed`, never in the stored winner column.
    let winner = match choice {
        VoteChoice::Tie => "tie",
        VoteChoice::Left => mapping.left.token(),
        VoteChoice::Right => mapping.right.token(),
    };
    Ok(VoteOutcome {
        winner: winner.to_owned(),
        revealed,
    })
}

/// Parse a vote token from a form field, refusing everything but the three
/// Python accepts.
///
/// # Errors
///
/// Returns [`VoteError::InvalidWinner`] for any other token.
pub fn parse_vote_choice(token: &str) -> Result<VoteChoice, VoteError> {
    match token {
        "left" => Ok(VoteChoice::Left),
        "right" => Ok(VoteChoice::Right),
        "tie" => Ok(VoteChoice::Tie),
        _ => Err(VoteError::InvalidWinner),
    }
}

// ─── T2304 — workspace browse and vet ───────────────────────────────────────

/// Cap on directory entries returned by a browse request.
pub const MAX_BROWSE_DIRS: usize = 500;

/// Observations about a candidate workspace path; the caller has already
/// canonicalised it without following links it does not intend to allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceCandidate<'a> {
    /// Raw user input, before trimming.
    pub raw: &'a str,
    /// Canonical path reported by the caller.
    pub canonical: &'a str,
    /// Whether the canonical path is a real directory.
    pub is_dir: bool,
    /// Whether the path is on the sensitive-file deny list.
    pub sensitive: bool,
    /// Whether the path is an application-state directory.
    pub app_state: bool,
}

/// Why a workspace path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceRefusal {
    /// Blank input.
    Empty,
    /// Not a real directory.
    NotADirectory,
    /// Sensitive directory such as `.ssh` or `.gnupg`.
    Sensitive,
    /// Application state directory; every later tool call would be denied.
    AppState,
    /// A filesystem root, which would collapse the confinement.
    FilesystemRoot,
}

impl WorkspaceRefusal {
    /// Stable, secret-free reason string.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "path is required",
            Self::NotADirectory => "path is not a directory",
            Self::Sensitive => "path is sensitive",
            Self::AppState => "path is application state",
            Self::FilesystemRoot => "filesystem root cannot be a workspace",
        }
    }
}

/// Result of vetting a workspace path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceVet<'a> {
    /// Bind this canonical path.
    Accepted(&'a str),
    /// Do not bind; the reason explains why.
    Refused(WorkspaceRefusal),
}

/// Pure POSIX/Windows filesystem-root check, with no filesystem access.
///
/// Accepts `/`, `C:\`, `C:/`, `//server/share` and `\\server\share`.
#[must_use]
pub fn is_filesystem_root(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed == "/" || trimmed == "\\" {
        return true;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && matches!(bytes[1], b':' | b'/') {
        let rest = trimmed.get(2..).unwrap_or_default();
        return rest.is_empty() || rest == "/" || rest == "\\";
    }
    if trimmed.starts_with("//") || trimmed.starts_with("\\\\") {
        let rest = trimmed.trim_start_matches(['/', '\\']);
        return !rest.is_empty()
            && rest
                .split(['/', '\\'])
                .filter(|part| !part.is_empty())
                .count()
                <= 2;
    }
    false
}

/// Vet a candidate workspace without touching the filesystem or binding it.
#[must_use]
pub fn vet_workspace<'a>(candidate: &WorkspaceCandidate<'a>) -> WorkspaceVet<'a> {
    if candidate.raw.trim().is_empty() {
        return WorkspaceVet::Refused(WorkspaceRefusal::Empty);
    }
    if is_filesystem_root(candidate.canonical) {
        return WorkspaceVet::Refused(WorkspaceRefusal::FilesystemRoot);
    }
    if !candidate.is_dir {
        return WorkspaceVet::Refused(WorkspaceRefusal::NotADirectory);
    }
    if candidate.sensitive {
        return WorkspaceVet::Refused(WorkspaceRefusal::Sensitive);
    }
    if candidate.app_state {
        return WorkspaceVet::Refused(WorkspaceRefusal::AppState);
    }
    WorkspaceVet::Accepted(candidate.canonical)
}

/// Lexical path components after resolving `.` and `..` without IO.
fn path_components(path: &str) -> Vec<&str> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else {
                    parts.push(part);
                }
            }
            other => parts.push(other),
        }
    }
    parts
}

/// Whether a supplied path stays inside the allowed workspace root.
///
/// The comparison is component-wise, so `/home/u/project-evil` is outside
/// `/home/u/project`. Callers must supply canonical paths: a symlink must be
/// resolved before it reaches this pure decision.
#[must_use]
pub fn containment(path: &str, allowed_root: &str) -> Containment {
    let root = path_components(allowed_root);
    let candidate = path_components(path);
    if root.is_empty() || candidate.len() < root.len() {
        return Containment::Outside;
    }
    if candidate
        .iter()
        .zip(root.iter())
        .all(|(left, right)| left == right)
    {
        Containment::Inside
    } else {
        Containment::Outside
    }
}

/// Path-containment outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    /// The path is at or below the allowed root.
    Inside,
    /// The path escapes the root or a `..` cannot be resolved inside it.
    Outside,
}

/// One entry observed while browsing a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowseEntry<'a> {
    /// Entry name.
    pub name: &'a str,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Whether the entry is a symlink (skipped by the caller).
    pub is_symlink: bool,
}

/// A page of browsable directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowsePage<'a> {
    /// Selected entry names, sorted case-insensitively and capped.
    pub names: Vec<&'a str>,
    /// Whether more entries existed than the cap.
    pub truncated: bool,
}

/// Filter, sort and cap directory entries for the workspace picker.
#[must_use]
pub fn browse_page<'a>(entries: &[BrowseEntry<'a>], max: usize) -> BrowsePage<'a> {
    let mut names: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.is_dir && !entry.is_symlink && !entry.name.starts_with('.'))
        .map(|entry| entry.name)
        .collect();
    names.sort_by(|left, right| {
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    let truncated = names.len() > max;
    names.truncate(max);
    BrowsePage { names, truncated }
}

/// Whether the caller may enumerate server directories at all.
#[must_use]
pub fn browse_access(is_admin_or_single_user: bool) -> BrowseAccess {
    if is_admin_or_single_user {
        BrowseAccess::Allowed
    } else {
        BrowseAccess::Forbidden
    }
}

/// Directory-browse authorisation outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowseAccess {
    /// Enumerate directories.
    Allowed,
    /// Refuse before resolving any path.
    Forbidden,
}

// ─── T2307 — user preferences, presets and templates ────────────────────────

/// Preference keys that must never be borrowed from a named owner.
pub const FOREGROUND_POLICY_KEYS: [&str; 2] =
    ["foreground_fallback_enabled", "foreground_model_fallbacks"];
/// Built-in preset ids Python heals into every presets file.
pub const BUILTIN_PRESET_IDS: [&str; 4] = ["code_analyze", "brainstorm", "reason", "custom"];
/// Legacy custom-prompt text that marks a pre-migration store.
pub const LEGACY_CUSTOM_PROMPT: &str =
    "You are a helpful, balanced assistant. Match your response style to the user's needs.";
/// Longest accepted template name.
pub const MAX_TEMPLATE_NAME: usize = 100;
/// Longest accepted template system prompt.
pub const MAX_TEMPLATE_PROMPT: usize = 10_000;
/// Highest accepted template temperature.
pub const MAX_TEMPLATE_TEMPERATURE: f64 = 2.0;
/// Highest accepted template token budget.
pub const MAX_TEMPLATE_TOKENS: i64 = 65_536;
/// Maximum number of recent colours kept by the picker.
pub const MAX_RECENT_COLORS: usize = 12;

/// The shipped defaults, as the Python `PresetManager.DEFAULT_PRESETS` object.
#[must_use]
pub fn default_presets() -> serde_json::Value {
    serde_json::json!({
        "code_analyze": {
            "name": "Code Analyze",
            "temperature": 0.2,
            "max_tokens": 8000,
            "system_prompt": "You are a code analyzer."
        },
        "brainstorm": {
            "name": "Brainstorm",
            "temperature": 0.9,
            "max_tokens": 4096,
            "system_prompt": "You are a creative ideation assistant focused on divergent thinking."
        },
        "reason": {
            "name": "Reason",
            "temperature": 0.3,
            "max_tokens": 6000,
            "system_prompt": "You are a systematic reasoning assistant."
        },
        "custom": {
            "name": "Custom",
            "temperature": 1.0,
            "max_tokens": 0,
            "system_prompt": "",
            "inject_prefix": "",
            "inject_suffix": "",
            "enabled": false
        }
    })
}

/// The healed preset object and whether it differs from what was loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetHeal {
    /// Object to write back / serve.
    pub merged: serde_json::Value,
    /// Whether the caller must persist the healed object.
    pub changed: bool,
}

/// Migrate legacy custom presets and fill in missing built-ins.
///
/// Defaults are applied first and loaded values win, so user edits are kept.
/// A non-object input fails closed to the shipped defaults.
#[must_use]
pub fn heal_presets(loaded: &serde_json::Value) -> PresetHeal {
    let defaults = default_presets();
    let Some(object) = loaded.as_object() else {
        return PresetHeal {
            merged: defaults,
            changed: true,
        };
    };
    let mut merged = defaults.clone();
    for (key, value) in object {
        merged
            .as_object_mut()
            .map(|map| map.insert(key.clone(), value.clone()));
    }
    let mut changed = object.len() != merged.as_object().map_or(0, serde_json::Map::len);
    if let Some(custom) = merged
        .get_mut("custom")
        .and_then(serde_json::Value::as_object_mut)
        && !custom.contains_key("enabled")
        && custom.get("name").and_then(serde_json::Value::as_str) == Some("Custom")
        && !custom.contains_key("character_name")
        && custom
            .get("system_prompt")
            .and_then(serde_json::Value::as_str)
            == Some(LEGACY_CUSTOM_PROMPT)
    {
        custom.insert("enabled".to_owned(), serde_json::Value::Bool(false));
        custom.insert(
            "system_prompt".to_owned(),
            serde_json::Value::String(String::new()),
        );
        custom.insert("temperature".to_owned(), serde_json::json!(1.0));
        custom.insert("max_tokens".to_owned(), serde_json::json!(0));
        custom
            .entry("inject_prefix".to_owned())
            .or_insert_with(|| serde_json::Value::String(String::new()));
        custom
            .entry("inject_suffix".to_owned())
            .or_insert_with(|| serde_json::Value::String(String::new()));
        changed = true;
    }
    PresetHeal { merged, changed }
}

/// Resolve the preferences visible to one caller from a supplied store.
///
/// A named owner sees only their own record. Auth-disabled mode borrows the
/// first named record for backward compatibility but never borrows its
/// foreground-fallback consent, which lives at the root instead. A legacy flat
/// store is only visible in auth-disabled mode.
#[must_use]
pub fn prefs_for_user(store: &serde_json::Value, user: Option<&str>) -> serde_json::Value {
    if let Some(owner) = user {
        return store
            .get("_users")
            .and_then(serde_json::Value::as_object)
            .and_then(|users| users.get(owner))
            .filter(|prefs| prefs.is_object())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
    }
    if let Some(users) = store.get("_users").and_then(serde_json::Value::as_object)
        && let Some((_, first)) = users.iter().next()
    {
        let mut prefs = first.clone();
        if let Some(map) = prefs.as_object_mut() {
            for key in FOREGROUND_POLICY_KEYS {
                map.remove(key);
            }
        }
        if let Some(root) = store.as_object() {
            for key in FOREGROUND_POLICY_KEYS {
                if let Some(value) = root.get(key) {
                    prefs
                        .as_object_mut()
                        .map(|map| map.insert(key.to_owned(), value.clone()));
                }
            }
        }
        return prefs;
    }
    store
        .as_object()
        .cloned()
        .map_or_else(|| serde_json::json!({}), serde_json::Value::Object)
}

/// Fields supplied by the caller for a user template write.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TemplateInput<'a> {
    /// Existing id, empty when the server should assign one.
    pub id: &'a str,
    /// Display name.
    pub name: &'a str,
    /// System prompt.
    pub system_prompt: &'a str,
    /// Sampling temperature.
    pub temperature: f64,
    /// Token budget.
    pub max_tokens: i64,
}

/// A validated user template.
#[derive(Debug, Clone, PartialEq)]
pub struct UserTemplate {
    /// Stable id.
    pub id: String,
    /// Display name.
    pub name: String,
    /// System prompt.
    pub system_prompt: String,
    /// Sampling temperature.
    pub temperature: f64,
    /// Token budget.
    pub max_tokens: i64,
}

/// Why a template write was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateError {
    /// Name outside `1..=100` characters.
    InvalidName,
    /// Prompt over 10,000 characters.
    PromptTooLong,
    /// Temperature outside `0..=2`, or not a number.
    InvalidTemperature,
    /// Token budget outside `0..=65536`.
    InvalidTokens,
}

impl TemplateError {
    /// Stable, secret-free reason string.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidName => "name must be 1-100 characters",
            Self::PromptTooLong => "system_prompt is too long",
            Self::InvalidTemperature => "temperature must be between 0 and 2",
            Self::InvalidTokens => "max_tokens must be between 0 and 65536",
        }
    }
}

/// Deterministic id fragment, standing in for Python's `uuid4().hex[:8]`.
///
/// The port is pure, so the id is a content hash of name and prompt instead
/// of a random value; it stays stable and collision-resistant enough for the
/// eight-hex-character namespace.
#[must_use]
pub fn template_id_fragment(name: &str, system_prompt: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name
        .bytes()
        .chain(std::iter::once(b'|'))
        .chain(system_prompt.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", (hash >> 32) as u32)
}

/// Validate a template write and assign an id when the caller left it blank.
///
/// # Errors
///
/// Returns a [`TemplateError`] for any out-of-range field.
pub fn validate_template(input: &TemplateInput<'_>) -> Result<UserTemplate, TemplateError> {
    let name_len = input.name.chars().count();
    if name_len == 0 || name_len > MAX_TEMPLATE_NAME {
        return Err(TemplateError::InvalidName);
    }
    if input.system_prompt.chars().count() > MAX_TEMPLATE_PROMPT {
        return Err(TemplateError::PromptTooLong);
    }
    if !input.temperature.is_finite()
        || !(0.0..=MAX_TEMPLATE_TEMPERATURE).contains(&input.temperature)
    {
        return Err(TemplateError::InvalidTemperature);
    }
    if !(0..=MAX_TEMPLATE_TOKENS).contains(&input.max_tokens) {
        return Err(TemplateError::InvalidTokens);
    }
    let id = if input.id.is_empty() {
        format!(
            "user-{}",
            template_id_fragment(input.name, input.system_prompt)
        )
    } else {
        input.id.to_owned()
    };
    Ok(UserTemplate {
        id,
        name: input.name.to_owned(),
        system_prompt: input.system_prompt.to_owned(),
        temperature: input.temperature,
        max_tokens: input.max_tokens,
    })
}

/// Insert or replace a template by id, preserving the position of replacements.
#[must_use]
pub fn upsert_template(existing: &[UserTemplate], incoming: UserTemplate) -> Vec<UserTemplate> {
    let mut templates = existing.to_vec();
    if let Some(index) = templates.iter().position(|item| item.id == incoming.id) {
        templates[index] = incoming;
    } else {
        templates.push(incoming);
    }
    templates
}

/// Remove a template by id.
#[must_use]
pub fn delete_template(existing: &[UserTemplate], id: &str) -> Vec<UserTemplate> {
    existing
        .iter()
        .filter(|item| item.id != id)
        .cloned()
        .collect()
}

// ─── T2311 — voice recorder state decision ──────────────────────────────────

/// The selected speech-to-text mode, as reported by `/api/stt/stats`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecorderMode {
    /// Attach the audio file without transcription.
    Disabled,
    /// Use the browser Speech Recognition API.
    Browser,
    /// Transcribe on the server with the local model.
    Local,
    /// Transcribe on the server through a registered endpoint.
    Endpoint(String),
}

impl RecorderMode {
    /// Whether transcription happens on the server.
    #[must_use]
    pub const fn server_transcription(&self) -> bool {
        matches!(self, Self::Local | Self::Endpoint(_))
    }
}

/// Select a recorder mode, failing closed when the toggle is off or the value
/// is unknown.
#[must_use]
pub fn select_recorder_mode(enabled: bool, provider: Option<&str>) -> RecorderMode {
    let Some(raw) = provider.filter(|_| enabled) else {
        return RecorderMode::Disabled;
    };
    match raw {
        "browser" => RecorderMode::Browser,
        "local" => RecorderMode::Local,
        _ => raw
            .strip_prefix("endpoint:")
            .filter(|id| !id.is_empty())
            .map_or(RecorderMode::Disabled, |id| {
                RecorderMode::Endpoint(id.to_owned())
            }),
    }
}

/// Lifecycle state of one recording session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingState {
    /// No microphone stream and no recorder.
    Idle,
    /// Microphone permission requested, stream not ready yet.
    Starting,
    /// `MediaRecorder` is running.
    Recording,
    /// Stop requested, `onstop` not delivered yet.
    Stopping,
}

/// Events the UI can deliver to the recorder state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderEvent {
    /// User pressed record.
    Start,
    /// `getUserMedia` resolved.
    StreamReady,
    /// User pressed stop.
    Stop,
    /// `MediaRecorder.onstop` delivered its audio.
    Finished,
    /// Permission or recorder error.
    Failed,
}

/// Preconditions for microphone capture, checked by the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MicrophoneAvailability {
    /// HTTPS/localhost and `navigator.mediaDevices.getUserMedia` are present.
    Ready,
    /// `window.isSecureContext` was false.
    InsecureContext,
    /// `navigator.mediaDevices.getUserMedia` was missing.
    Unsupported,
}

/// Environment facts the caller has already checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecorderContext {
    /// Result of the two microphone preconditions.
    pub microphone: MicrophoneAvailability,
    /// Browser Speech Recognition constructor exists.
    pub recognition_available: bool,
    /// Whether the completed recording produced a non-empty transcript.
    pub has_transcript: bool,
    /// Whether server transcription failed.
    pub transcription_failed: bool,
}

/// Side effect the caller should apply after the transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderAction {
    /// Do nothing.
    None,
    /// Ask for microphone permission.
    RequestMicrophone,
    /// Reset the send button and timer UI.
    ResetUi,
    /// Start the `MediaRecorder`.
    BeginRecording,
    /// Start the `MediaRecorder` and browser recognition together.
    BeginRecordingWithRecognition,
    /// Stop the `MediaRecorder`.
    StopMedia,
    /// Stop browser recognition and use its transcript.
    StopRecognition,
    /// Insert recognised text into the chat input.
    InsertTranscript,
    /// Attach the audio blob as a file.
    AttachAudio,
    /// POST the audio to the server transcriber.
    TranscribeOnServer,
    /// Show a microphone/transport error to the user.
    ShowError(&'static str),
}

/// The next state and the one action to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecorderDecision {
    /// State to store.
    pub state: RecordingState,
    /// Action for the caller to apply.
    pub action: RecorderAction,
}

/// Pure recording-state transition.
///
/// Unsupported or insecure environments refuse to leave `Idle`, a repeated
/// start is ignored, and `onstop` is the only path back to `Idle`.
#[must_use]
pub fn recorder_transition(
    state: RecordingState,
    event: RecorderEvent,
    context: RecorderContext,
    mode: &RecorderMode,
) -> RecorderDecision {
    let idle = RecorderDecision {
        state: RecordingState::Idle,
        action: RecorderAction::ResetUi,
    };
    match event {
        RecorderEvent::Start => {
            if state != RecordingState::Idle {
                return RecorderDecision {
                    state,
                    action: RecorderAction::None,
                };
            }
            match context.microphone {
                MicrophoneAvailability::Ready => {}
                MicrophoneAvailability::InsecureContext => {
                    return RecorderDecision {
                        state: RecordingState::Idle,
                        action: RecorderAction::ShowError(
                            "Microphone requires HTTPS. Use a reverse proxy with SSL or access via localhost.",
                        ),
                    };
                }
                MicrophoneAvailability::Unsupported => {
                    return RecorderDecision {
                        state: RecordingState::Idle,
                        action: RecorderAction::ShowError(
                            "Microphone not supported in this browser.",
                        ),
                    };
                }
            }
            RecorderDecision {
                state: RecordingState::Starting,
                action: RecorderAction::RequestMicrophone,
            }
        }
        RecorderEvent::StreamReady => {
            if state != RecordingState::Starting {
                return RecorderDecision {
                    state,
                    action: RecorderAction::None,
                };
            }
            let browser = matches!(mode, RecorderMode::Browser) && context.recognition_available;
            RecorderDecision {
                state: RecordingState::Recording,
                action: if browser {
                    RecorderAction::BeginRecordingWithRecognition
                } else {
                    RecorderAction::BeginRecording
                },
            }
        }
        RecorderEvent::Stop => match state {
            RecordingState::Recording => RecorderDecision {
                state: RecordingState::Stopping,
                action: if matches!(mode, RecorderMode::Browser) && context.recognition_available {
                    RecorderAction::StopRecognition
                } else {
                    RecorderAction::StopMedia
                },
            },
            _ => RecorderDecision {
                state,
                action: RecorderAction::None,
            },
        },
        RecorderEvent::Finished => {
            if state != RecordingState::Stopping {
                return RecorderDecision {
                    state,
                    action: RecorderAction::None,
                };
            }
            let action = match mode {
                RecorderMode::Browser if context.has_transcript => RecorderAction::InsertTranscript,
                RecorderMode::Browser | RecorderMode::Disabled => RecorderAction::AttachAudio,
                RecorderMode::Local | RecorderMode::Endpoint(_) if context.transcription_failed => {
                    RecorderAction::ShowError("Transcription failed")
                }
                RecorderMode::Local | RecorderMode::Endpoint(_) => {
                    RecorderAction::TranscribeOnServer
                }
            };
            RecorderDecision {
                state: RecordingState::Idle,
                action,
            }
        }
        RecorderEvent::Failed => idle,
    }
}

// ─── T2312 — user mini-app sandbox policy ───────────────────────────────────

/// Capabilities an `iframe` sandbox may grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SandboxCapability {
    /// Run scripts in the frame.
    Scripts,
    /// Use the embedding origin (a sandbox escape when combined with scripts).
    SameOrigin,
    /// Submit forms.
    Forms,
    /// Open popups.
    Popups,
    /// Navigate the top-level browsing context.
    TopNavigation,
    /// Reach the network.
    Network,
    /// Read or write local files.
    Filesystem,
}

impl SandboxCapability {
    /// The `iframe.sandbox` token for this capability.
    #[must_use]
    pub const fn token(self) -> &'static str {
        match self {
            Self::Scripts => "allow-scripts",
            Self::SameOrigin => "allow-same-origin",
            Self::Forms => "allow-forms",
            Self::Popups => "allow-popups",
            Self::TopNavigation => "allow-top-navigation",
            Self::Network => "allow-network",
            Self::Filesystem => "allow-filesystem",
        }
    }
}

/// All sandbox capabilities, represented as a small deterministic set.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SandboxCapabilities {
    items: BTreeSet<SandboxCapability>,
}

impl SandboxCapabilities {
    /// No capabilities at all.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            items: BTreeSet::new(),
        }
    }

    /// Add one capability.
    #[must_use]
    pub fn with(mut self, capability: SandboxCapability) -> Self {
        self.items.insert(capability);
        self
    }

    /// Whether a capability is present.
    #[must_use]
    pub fn contains(&self, capability: SandboxCapability) -> bool {
        self.items.contains(&capability)
    }

    /// Parse a sandbox attribute, failing closed on any unknown token.
    #[must_use]
    pub fn from_attribute(attribute: &str) -> Option<Self> {
        let mut items = BTreeSet::new();
        for token in attribute.split_whitespace() {
            let capability = match token {
                "allow-scripts" => SandboxCapability::Scripts,
                "allow-same-origin" => SandboxCapability::SameOrigin,
                "allow-forms" => SandboxCapability::Forms,
                "allow-popups" => SandboxCapability::Popups,
                "allow-top-navigation" => SandboxCapability::TopNavigation,
                "allow-network" => SandboxCapability::Network,
                "allow-filesystem" => SandboxCapability::Filesystem,
                _ => return None,
            };
            items.insert(capability);
        }
        Some(Self { items })
    }

    /// Canonical, space-separated `iframe.sandbox` attribute.
    #[must_use]
    pub fn attribute(&self) -> String {
        self.items
            .iter()
            .map(|capability| capability.token())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Who is asking to run a mini-app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiniAppCaller {
    /// The owner of the app.
    Owner,
    /// A platform administrator; grants no extra capabilities.
    Admin,
}

/// What an app asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRequest {
    /// Requested capabilities.
    pub requested: SandboxCapabilities,
    /// Caller identity, recorded but never a source of extra authority.
    pub caller: MiniAppCaller,
}

/// The decision for a mini-app run request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxDecision {
    /// Run with exactly this sandbox attribute.
    Allowed {
        /// Canonical token string.
        attribute: String,
    },
    /// Refuse the app: one or more capabilities are not grantable.
    Denied(SandboxDenial),
}

/// Why a sandbox request was denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxDenial {
    /// A capability was not present in the policy.
    CapabilityNotGranted,
    /// Scripts plus same-origin would let the frame remove its own sandbox.
    SameOriginEscape,
}

/// Capabilities a deployment may grant to user mini-apps.
///
/// The default grants nothing: network and filesystem are denied, and the
/// `Caller` in a request cannot widen the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    granted: SandboxCapabilities,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            granted: SandboxCapabilities::none(),
        }
    }
}

impl SandboxPolicy {
    /// Build a policy with explicit grants; absent capabilities stay denied.
    #[must_use]
    pub const fn with_grants(granted: SandboxCapabilities) -> Self {
        Self { granted }
    }

    /// Network access under this policy.
    #[must_use]
    pub fn network(&self) -> NetworkAccess {
        if self.granted.contains(SandboxCapability::Network) {
            NetworkAccess::Allowed
        } else {
            NetworkAccess::Denied
        }
    }

    /// Filesystem access under this policy.
    #[must_use]
    pub fn filesystem(&self) -> FilesystemAccess {
        if self.granted.contains(SandboxCapability::Filesystem) {
            FilesystemAccess::Allowed
        } else {
            FilesystemAccess::Denied
        }
    }

    /// Evaluate a request against this policy.
    #[must_use]
    pub fn decide(&self, request: &SandboxRequest) -> SandboxDecision {
        if request.requested.contains(SandboxCapability::Scripts)
            && request.requested.contains(SandboxCapability::SameOrigin)
        {
            return SandboxDecision::Denied(SandboxDenial::SameOriginEscape);
        }
        let allowed = SandboxCapabilities {
            items: self
                .granted
                .items
                .iter()
                .copied()
                .filter(|capability| request.requested.contains(*capability))
                .collect(),
        };
        if allowed == request.requested {
            SandboxDecision::Allowed {
                attribute: allowed.attribute(),
            }
        } else {
            SandboxDecision::Denied(SandboxDenial::CapabilityNotGranted)
        }
    }
}

/// Network reachability of a mini-app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkAccess {
    /// No network access.
    Denied,
    /// Explicitly granted network access.
    Allowed,
}

/// Filesystem reachability of a mini-app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesystemAccess {
    /// No filesystem access.
    Denied,
    /// Explicitly granted filesystem access.
    Allowed,
}

// ─── T2314 — emoji proxy, fonts, colour picker, language icons ──────────────

/// Only remote host the same-origin emoji proxy may fetch from.
pub const EMOJI_CDN_HOST: &str = "cdn.jsdelivr.net";
/// Base path of the `OpenMoji` black (line-art) SVG set.
pub const EMOJI_CDN_BASE: &str = "https://cdn.jsdelivr.net/npm/openmoji@15.0.0/black/svg";
/// Largest cached/fetched SVG accepted by [`is_safe_svg`].
pub const MAX_SVG_BYTES: usize = 256 * 1024;
/// Transparent SVG served for unknown or unreachable codepoints.
pub const BLANK_SVG: &[u8] =
    b"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 1 1\"></svg>";
/// Element names that must never appear in a served SVG.
const BLOCKED_SVG_TAGS: [&[u8]; 6] = [
    b"<script",
    b"<foreignobject",
    b"<iframe",
    b"<object",
    b"<embed",
    b"<image",
];
/// Modal ids that may show the one-shot drag-to-snap hint.
const HINT_MODAL_IDS: [&str; 9] = [
    "email-lib-modal",
    "calendar-modal",
    "compare-modal",
    "cookbook-modal",
    "gallery-modal",
    "doclib-modal",
    "library-modal",
    "memory-modal",
    "tasks-modal",
];

/// The proxy caller, recorded but never trusted for host selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyCaller {
    /// Signed-in platform administrator.
    Admin,
    /// Any other caller.
    NonAdmin,
}

/// Why an emoji request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmojiDenial {
    /// Codepoint text did not match the strict hex grammar.
    InvalidCode,
    /// Caller supplied an origin that is not the fixed CDN host.
    HostNotAllowed,
    /// The URL is not an `https` URL with a single, plain host.
    InvalidUrl,
}

/// What the proxy may do for a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmojiDecision {
    /// Fetch this exact CDN URL and serve the body if it is safe.
    Fetch(String),
    /// Serve an already cached, already validated body.
    ServeCached,
    /// Drop an unsafe cached body and serve the transparent SVG.
    EvictAndBlank,
    /// Refuse before any fetch or cache lookup.
    Denied(EmojiDenial),
}

fn ascii_eq_ci(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

fn find_ci(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    (0..=haystack.len() - needle.len())
        .find(|&index| ascii_eq_ci(&haystack[index..index + needle.len()], needle))
}

/// Whether a codepoint string matches Python's strict `_CODE_RE`.
#[must_use]
pub fn is_valid_emoji_code(code: &str) -> bool {
    let mut groups = code.split('-');
    let mut count = 0;
    loop {
        let Some(group) = groups.next() else {
            return count > 0;
        };
        if !(2..=6).contains(&group.len())
            || !group
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        {
            return false;
        }
        count += 1;
    }
}

/// Normalise a codepoint string: lowercase, drop `FE0F` variation selectors.
#[must_use]
pub fn normalize_emoji_code(code: &str) -> String {
    code.to_ascii_lowercase()
        .split('-')
        .filter(|group| *group != "fe0f" && !group.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// The CDN URL for a validated codepoint, in `OpenMoji`'s uppercase filename form.
#[must_use]
pub fn emoji_cdn_url(code: &str) -> Option<String> {
    if !is_valid_emoji_code(code) {
        return None;
    }
    let filename = code.to_ascii_uppercase();
    Some(format!("{EMOJI_CDN_BASE}/{filename}.svg"))
}

/// Decide whether the emoji proxy may fetch for this request.
///
/// A caller-supplied `requested_origin` is never honoured — not even for an
/// admin — because the proxy exists so the browser only talks to our origin.
/// The caller argument is part of the signature to make that non-bypass
/// explicit and testable.
#[must_use]
pub fn emoji_fetch_decision(
    code: &str,
    requested_origin: Option<&str>,
    _caller: ProxyCaller,
) -> EmojiDecision {
    if !is_valid_emoji_code(code) {
        return EmojiDecision::Denied(EmojiDenial::InvalidCode);
    }
    if let Some(origin) = requested_origin
        && !origin_allowlisted(origin)
    {
        return EmojiDecision::Denied(
            if find_ci(origin.as_bytes(), b"://").is_some() || origin.starts_with("//") {
                EmojiDenial::InvalidUrl
            } else {
                EmojiDenial::HostNotAllowed
            },
        );
    }
    match emoji_cdn_url(&normalize_emoji_code(code)) {
        Some(url) => EmojiDecision::Fetch(url),
        None => EmojiDecision::Denied(EmojiDenial::InvalidCode),
    }
}

/// Whether a supplied host or URL names exactly the allowlisted CDN host.
fn origin_allowlisted(origin: &str) -> bool {
    let trimmed = origin.trim();
    let authority = if let Some((scheme, rest)) = trimmed.split_once("://") {
        if !scheme.eq_ignore_ascii_case("https") {
            return false;
        }
        rest.split('/').next().unwrap_or_default()
    } else {
        trimmed
            .trim_start_matches("//")
            .split('/')
            .next()
            .unwrap_or_default()
    };
    // Userinfo (`user@host`) changes who authenticates; refuse it outright.
    if authority.contains('@') {
        return false;
    }
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, port)| {
            if port.bytes().all(|byte| byte.is_ascii_digit()) && !port.is_empty() {
                host
            } else {
                authority
            }
        });
    // A trailing dot changes the DNS name (absolute form) and must not be
    // normalised away by a host allowlist check.
    if host.ends_with('.') {
        return false;
    }
    host.eq_ignore_ascii_case(EMOJI_CDN_HOST)
}

/// Decide what to serve for a codepoint with an optional cached body.
#[must_use]
pub fn emoji_response_decision(
    code: &str,
    cached: Option<&[u8]>,
    requested_origin: Option<&str>,
    caller: ProxyCaller,
) -> EmojiDecision {
    let fetch = emoji_fetch_decision(code, requested_origin, caller);
    if !matches!(fetch, EmojiDecision::Fetch(_)) {
        return fetch;
    }
    match cached {
        Some(body) if is_safe_svg(body) => EmojiDecision::ServeCached,
        Some(_) => EmojiDecision::EvictAndBlank,
        None => fetch,
    }
}

/// Whether the SVG is safe to serve as a CSS mask.
///
/// Rejects active elements, event handlers and external references, matching
/// Python's `_is_safe_svg` byte for byte in intent.
#[must_use]
pub fn is_safe_svg(content: &[u8]) -> bool {
    if content.is_empty() || content.len() > MAX_SVG_BYTES {
        return false;
    }
    let head_len = content.len().min(256);
    if find_ci(&content[..head_len], b"<svg").is_none() {
        return false;
    }
    for tag in BLOCKED_SVG_TAGS {
        let mut offset = 0;
        while let Some(index) = find_ci(&content[offset..], tag) {
            let after = offset + index + tag.len();
            let boundary = content.get(after).copied();
            if boundary.is_none_or(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
            {
                return false;
            }
            offset = after;
        }
    }
    if has_event_handler(content) || has_external_ref(content) {
        return false;
    }
    true
}

fn has_event_handler(content: &[u8]) -> bool {
    for index in 0..content.len().saturating_sub(2) {
        if !content[index].eq_ignore_ascii_case(&b'o')
            || !content[index + 1].eq_ignore_ascii_case(&b'n')
        {
            continue;
        }
        if index > 0 && is_word_byte(content[index - 1]) {
            continue;
        }
        let mut cursor = index + 2;
        while cursor < content.len() && is_word_byte(content[cursor]) {
            cursor += 1;
        }
        if cursor == index + 2 {
            continue;
        }
        while cursor < content.len() && content[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if content.get(cursor) == Some(&b'=') {
            return true;
        }
    }
    false
}

fn has_external_ref(content: &[u8]) -> bool {
    for needle in [&b"href"[..], &b"xlink:href"[..]] {
        let mut offset = 0;
        while let Some(index) = find_ci(&content[offset..], needle) {
            let mut cursor = offset + index + needle.len();
            while cursor < content.len() && content[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if content.get(cursor) != Some(&b'=') {
                offset = cursor.max(offset + 1);
                continue;
            }
            cursor += 1;
            while cursor < content.len() && content[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if !matches!(content.get(cursor), Some(b'\'' | b'"')) {
                offset = cursor.max(offset + 1);
                continue;
            }
            cursor += 1;
            let tail = &content[cursor..];
            if [
                &b"https:"[..],
                &b"http:"[..],
                &b"//"[..],
                &b"data:"[..],
                &b"javascript:"[..],
            ]
            .iter()
            .any(|prefix| ascii_eq_ci(&tail[..tail.len().min(prefix.len())], prefix))
            {
                return true;
            }
            offset = cursor;
        }
    }
    false
}

/// The default built-in font, matching `theme.js`.
pub const DEFAULT_FONT: &str = "mono";

/// A resolved font family choice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FontChoice {
    /// A shipped built-in font id.
    Builtin(&'static str),
    /// A custom font family name installed locally.
    Custom(String),
}

impl FontChoice {
    /// CSS `font-family` value, quoted for custom names.
    #[must_use]
    pub fn family(&self) -> String {
        match self {
            Self::Builtin("mono") => "var(--font-mono)".to_owned(),
            Self::Builtin("sans") => "var(--font-sans)".to_owned(),
            Self::Builtin("serif") => "var(--font-serif)".to_owned(),
            Self::Builtin(other) => (*other).to_owned(),
            Self::Custom(name) => format!("'{name}'"),
        }
    }
}

/// Whether a custom font name is safe to interpolate into CSS.
#[must_use]
pub fn is_safe_font_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=64).contains(&len)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b' ' | b'_' | b'-'))
}

/// Resolve a theme font, refusing names that could break out of a CSS string.
#[must_use]
pub fn font_choice(font: Option<&str>) -> FontChoice {
    let Some(name) = font.filter(|name| !name.is_empty()) else {
        return FontChoice::Builtin(DEFAULT_FONT);
    };
    match name {
        "mono" => FontChoice::Builtin("mono"),
        "sans" => FontChoice::Builtin("sans"),
        "serif" => FontChoice::Builtin("serif"),
        other if is_safe_font_name(other) => FontChoice::Custom(other.to_owned()),
        _ => FontChoice::Builtin(DEFAULT_FONT),
    }
}

/// Parse a `#rgb` or `#rrggbb` colour into bytes, failing closed on bad input.
#[must_use]
pub fn parse_hex_color(hex: &str) -> Option<[u8; 3]> {
    let digits = hex.strip_prefix('#').unwrap_or(hex);
    let expanded = if digits.len() == 3 {
        digits
            .bytes()
            .flat_map(|byte| [byte, byte])
            .collect::<Vec<_>>()
    } else {
        digits.as_bytes().to_vec()
    };
    if expanded.len() != 6 || !expanded.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    let mut rgb = [0_u8; 3];
    for (index, chunk) in expanded.chunks(2).enumerate() {
        let pair = std::str::from_utf8(chunk).ok()?;
        rgb[index] = u8::from_str_radix(pair, 16).ok()?;
    }
    Some(rgb)
}

/// Format three colour bytes as a lowercase `#rrggbb` string.
#[must_use]
pub fn rgb_to_hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// Add a colour to the recent list, de-duplicating case-insensitively.
#[must_use]
pub fn add_recent_color(recent: &[String], hex: &str) -> Vec<String> {
    // Python's `addRecent` is stricter than `hexToRgb`: it requires the
    // leading '#' and exactly six digits.
    if !hex.starts_with('#') || hex.len() != 7 {
        return recent.to_vec();
    }
    let Some(rgb) = parse_hex_color(hex) else {
        return recent.to_vec();
    };
    let normalized = rgb_to_hex(rgb);
    let mut result = vec![normalized.clone()];
    for existing in recent {
        if existing.to_ascii_lowercase() != normalized {
            result.push(existing.clone());
        }
    }
    result.truncate(MAX_RECENT_COLORS);
    result
}

/// Recognised document language / file-type icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LangIcon {
    /// Markdown logo.
    Markdown,
    /// Spreadsheet grid.
    Csv,
    /// Python silhouette.
    Python,
    /// Angle brackets.
    Html,
    /// Braces.
    Json,
    /// JavaScript badge.
    JavaScript,
    /// TypeScript badge.
    TypeScript,
    /// Bullet list.
    Yaml,
    /// Hash symbol.
    Css,
    /// Terminal window.
    Bash,
    /// Database cylinder.
    Sql,
    /// Document with PDF block.
    Pdf,
    /// Envelope.
    Email,
    /// XML angle brackets.
    Xml,
    /// Overlapping shapes.
    Svg,
    /// Gear.
    Rust,
    /// Gopher face.
    Go,
    /// Coffee cup.
    Java,
    /// Open arc.
    C,
    /// C plus signs.
    Cpp,
    /// C sharp.
    Csharp,
    /// Gem.
    Ruby,
    /// Elephant.
    Php,
}

impl LangIcon {
    /// Icon key used by `langIcons.js`.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Csv => "csv",
            Self::Python => "python",
            Self::Html => "html",
            Self::Json => "json",
            Self::JavaScript => "javascript",
            Self::TypeScript => "typescript",
            Self::Yaml => "yaml",
            Self::Css => "css",
            Self::Bash => "bash",
            Self::Sql => "sql",
            Self::Pdf => "pdf",
            Self::Email => "email",
            Self::Xml => "xml",
            Self::Svg => "svg",
            Self::Rust => "rust",
            Self::Go => "go",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Csharp => "csharp",
            Self::Ruby => "ruby",
            Self::Php => "php",
        }
    }
}

/// Resolve an icon for a language name or file name; `None`/blank never panics.
#[must_use]
pub fn lang_icon(name: Option<&str>) -> Option<LangIcon> {
    let raw = name?.trim().to_ascii_lowercase();
    let key = raw.rsplit_once('.').map_or(raw.as_str(), |(_, ext)| ext);
    Some(match key {
        "md" | "markdown" => LangIcon::Markdown,
        "csv" => LangIcon::Csv,
        "py" | "python" => LangIcon::Python,
        "htm" | "html" => LangIcon::Html,
        "json" => LangIcon::Json,
        "js" | "javascript" => LangIcon::JavaScript,
        "ts" | "typescript" => LangIcon::TypeScript,
        "yml" | "yaml" => LangIcon::Yaml,
        "css" => LangIcon::Css,
        "sh" | "bash" | "shell" => LangIcon::Bash,
        "sql" => LangIcon::Sql,
        "pdf" => LangIcon::Pdf,
        "eml" | "email" => LangIcon::Email,
        "xml" => LangIcon::Xml,
        "svg" => LangIcon::Svg,
        "rs" | "rust" => LangIcon::Rust,
        "go" => LangIcon::Go,
        "java" => LangIcon::Java,
        "c" | "h" => LangIcon::C,
        "cpp" | "cc" | "cxx" | "hpp" => LangIcon::Cpp,
        "cs" | "csharp" => LangIcon::Csharp,
        "rb" | "ruby" => LangIcon::Ruby,
        "php" => LangIcon::Php,
        _ => return None,
    })
}

/// Whether `langIcons.js` should emit `class` for these options.
#[must_use]
pub fn lang_icon_has_class(class_name: Option<&str>) -> bool {
    class_name.is_some_and(|name| !name.is_empty())
}

// ─── T2315 — window tiling and snapping ─────────────────────────────────────

/// Distance from a viewport edge that counts as a snap gesture.
pub const EDGE_THRESHOLD_PX: u32 = 24;
/// Top strip that maximises instead of half-snapping.
pub const TOP_FULL_STRIP_PX: u32 = 8;
/// Viewport width at or below which snapping is disabled.
pub const MOBILE_MAX_WIDTH_PX: u32 = 768;
/// Narrowest chat area tolerated when a side panel is docked.
pub const MIN_CHAT_WIDTH: u32 = 380;
/// Smallest edge dock on a wide viewport.
pub const MIN_EDGE_DOCK_WIDTH: u32 = 320;
/// Smallest edge dock on a narrow viewport.
pub const MIN_EDGE_DOCK_COMPACT_WIDTH: u32 = 280;

/// Safe rectangle of the workspace, excluding the icon rail / sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Viewport {
    /// Left edge of the safe area.
    pub left: u32,
    /// Top edge of the safe area.
    pub top: u32,
    /// Right edge of the safe area.
    pub right: u32,
    /// Bottom edge of the safe area.
    pub bottom: u32,
    /// Full window width, including navigation.
    pub window_width: u32,
    /// Full window height.
    pub window_height: u32,
}

/// A rectangle to animate a snapped window into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    /// Left position.
    pub left: u32,
    /// Top position.
    pub top: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// A snap target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapZone {
    /// Cover the whole window, including navigation.
    Fullscreen,
    /// Fill the safe area next to navigation.
    Maximize,
    /// Top half of the safe area.
    TopHalf,
    /// Left half of the safe area.
    LeftHalf,
    /// Right half of the safe area.
    RightHalf,
    /// Bottom half of the safe area.
    BottomHalf,
}

/// Zone under a pointer position, in the same precedence order as the JS.
#[must_use]
pub fn zone_for_pointer(x: u32, y: u32, viewport: &Viewport) -> Option<SnapZone> {
    if y == 0 {
        return Some(SnapZone::Fullscreen);
    }
    if y <= viewport.top.saturating_add(TOP_FULL_STRIP_PX) {
        return Some(SnapZone::Maximize);
    }
    if y <= viewport.top.saturating_add(EDGE_THRESHOLD_PX) {
        return Some(SnapZone::TopHalf);
    }
    if x <= viewport.left.saturating_add(EDGE_THRESHOLD_PX) {
        return Some(SnapZone::LeftHalf);
    }
    if viewport.right >= EDGE_THRESHOLD_PX && x >= viewport.right - EDGE_THRESHOLD_PX {
        return Some(SnapZone::RightHalf);
    }
    if viewport.bottom >= EDGE_THRESHOLD_PX && y >= viewport.bottom - EDGE_THRESHOLD_PX {
        return Some(SnapZone::BottomHalf);
    }
    None
}

/// Rectangle a zone snaps to.
#[must_use]
pub fn snap_rect(zone: SnapZone, viewport: &Viewport) -> Rect {
    let width = viewport.right.saturating_sub(viewport.left);
    let height = viewport.bottom.saturating_sub(viewport.top);
    match zone {
        SnapZone::Fullscreen => Rect {
            left: 0,
            top: 0,
            width: viewport.window_width,
            height: viewport.window_height,
        },
        SnapZone::Maximize => Rect {
            left: viewport.left,
            top: viewport.top,
            width,
            height,
        },
        SnapZone::TopHalf => Rect {
            left: viewport.left,
            top: viewport.top,
            width,
            height: height / 2,
        },
        SnapZone::LeftHalf => Rect {
            left: viewport.left,
            top: viewport.top,
            width: width / 2,
            height,
        },
        SnapZone::RightHalf => Rect {
            left: viewport.left.saturating_add(width / 2),
            top: viewport.top,
            width: width / 2,
            height,
        },
        SnapZone::BottomHalf => Rect {
            left: viewport.left,
            top: viewport.top.saturating_add(height / 2),
            width,
            height: height / 2,
        },
    }
}

/// Some dense modals only support a subset of zones.
#[must_use]
pub fn zone_allowed(modal_id: Option<&str>, zone: SnapZone, desktop: bool) -> bool {
    if !desktop {
        return false;
    }
    match modal_id.unwrap_or_default() {
        "settings-modal" => zone == SnapZone::RightHalf,
        "cookbook-modal" | "theme-modal" => zone == SnapZone::Fullscreen,
        _ => true,
    }
}

/// The complete pure tiling decision for a drag release.
#[must_use]
pub fn tile_decision(modal_id: Option<&str>, x: u32, y: u32, viewport: &Viewport) -> Option<Rect> {
    let desktop = viewport.window_width > MOBILE_MAX_WIDTH_PX;
    let zone = zone_for_pointer(x, y, viewport)?;
    if !zone_allowed(modal_id, zone, desktop) {
        return None;
    }
    Some(snap_rect(zone, viewport))
}

/// Which side a modal is docked to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockSide {
    /// Left edge.
    Left,
    /// Right edge.
    Right,
}

impl DockSide {
    /// CSS class applied to a docked modal.
    #[must_use]
    pub const fn modal_class(self) -> &'static str {
        match self {
            Self::Left => "modal-left-docked",
            Self::Right => "modal-right-docked",
        }
    }
}

/// Geometry needed for the edge-dock width clamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DockViewport {
    /// Full window width.
    pub window_width: u32,
    /// Right edge of the visible navigation.
    pub nav_right: u32,
    /// Width already reserved by a dock on the opposite side.
    pub other_dock_width: u32,
}

/// Clamp a requested dock width to the space that leaves chat usable.
#[must_use]
pub fn dock_width(requested: u32, side: DockSide, viewport: &DockViewport) -> u32 {
    let minimum = if viewport.window_width < 900 {
        MIN_EDGE_DOCK_COMPACT_WIDTH
    } else {
        MIN_EDGE_DOCK_WIDTH
    }
    .min(viewport.window_width / 2);
    let available = viewport.window_width.saturating_sub(viewport.nav_right);
    let maximum = match side {
        DockSide::Right => available
            .saturating_sub(viewport.other_dock_width)
            .saturating_sub(MIN_CHAT_WIDTH)
            .min(viewport.window_width * 82 / 100),
        DockSide::Left => available
            .saturating_sub(viewport.other_dock_width)
            .saturating_sub(MIN_CHAT_WIDTH)
            .min(available * 82 / 100),
    };
    if maximum <= minimum {
        return minimum;
    }
    requested.clamp(minimum, maximum)
}

// ─── T2316 — onboarding tours and hints ─────────────────────────────────────

/// Slash-command tours bound to modal ids by `tourAutoplay.js`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TourId {
    /// `/tour-library`.
    Library,
    /// `/tour-cookbook`.
    Cookbook,
    /// `/tour-research`.
    Research,
    /// `/tour-compare`.
    Compare,
    /// `/tour-theme`.
    Theme,
    /// `/tour-settings`.
    Settings,
    /// `/tour-gallery`.
    Gallery,
}

impl TourId {
    /// Slash command (leading `/`) this tour fires.
    #[must_use]
    pub const fn command(self) -> &'static str {
        match self {
            Self::Library => "/tour-library",
            Self::Cookbook => "/tour-cookbook",
            Self::Research => "/tour-research",
            Self::Compare => "/tour-compare",
            Self::Theme => "/tour-theme",
            Self::Settings => "/tour-settings",
            Self::Gallery => "/tour-gallery",
        }
    }

    /// Local-storage marker key for this tour.
    #[must_use]
    pub fn seen_key(self) -> String {
        format!(
            "odysseus-tour-autoplay-seen-{}",
            self.command().trim_start_matches('/')
        )
    }
}

/// Resolve a modal id to its tour.
#[must_use]
pub fn tour_for_modal(modal_id: &str) -> Option<TourId> {
    Some(match modal_id {
        "doclib-modal" => TourId::Library,
        "cookbook-modal" => TourId::Cookbook,
        "research-overlay" => TourId::Research,
        "compare-model-overlay" => TourId::Compare,
        "theme-modal" => TourId::Theme,
        "settings-modal" => TourId::Settings,
        "gallery-modal" => TourId::Gallery,
        _ => return None,
    })
}

/// Decision for a modal-open event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TourDecision {
    /// Fire this tour and mark it seen before firing.
    Fire(TourId),
    /// No tour should be started.
    Skip,
}

/// Pure autoplay decision: one shot, desktop only, never during another tour.
#[must_use]
pub fn tour_autoplay_decision(
    modal_id: &str,
    visible: bool,
    tour_active: bool,
    seen: &BTreeSet<TourId>,
    autoplay_enabled: bool,
) -> TourDecision {
    if !autoplay_enabled || !visible || tour_active {
        return TourDecision::Skip;
    }
    match tour_for_modal(modal_id) {
        Some(tour) if !seen.contains(&tour) => TourDecision::Fire(tour),
        _ => TourDecision::Skip,
    }
}

/// Whether `tourHints.js` shows the global drag-to-snap hint for this modal.
#[must_use]
pub fn hint_for_modal(modal_id: &str, tour_active: bool, tooltip_open: bool) -> bool {
    if tour_active || tooltip_open {
        return false;
    }
    HINT_MODAL_IDS.contains(&modal_id) || modal_id.starts_with("email-window-")
}

/// Whether the hint is allowed on this viewport (mobile is excluded).
#[must_use]
pub const fn hint_allowed_on_viewport(window_width: u32) -> bool {
    window_width > MOBILE_MAX_WIDTH_PX
}
