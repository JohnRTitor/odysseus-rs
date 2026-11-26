//! Pure document policies, ported from `src/agent_tools/document_tools.py`,
//! `src/document_actions.py`, `routes/document/document_routes.py`,
//! `src/visual_report.py` and the raw-HTML pass in `static/js/markdown.js`.
//!
//! Everything here is a **decision** over values supplied by the caller: no DB,
//! no clock, no network and no model call. The store owns the version counter
//! and the SHA-256 content digest; this module only decides whether a sealed
//! expectation still matches. Likewise the real HTML renderer (`ammonia` in
//! `odysseus-ui`) owns parsing; this module models the allow-list policy that
//! renderer applies, so the policy can be exercised without a markup crate.

#![deny(missing_docs)]

use std::collections::BTreeMap;

// ── T0905: AI edit / suggest blocks ─────────────────────────────────────────

/// The markers of `<<<FIND>>>…<<<REPLACE>>>…<<<END>>>`, in order.
const EDIT_MARKERS: [&str; 3] = ["<<<FIND>>>\n", "\n<<<REPLACE>>>\n", "\n<<<END>>>"];
/// The markers of `<<<FIND>>>…<<<SUGGEST>>>…<<<REASON>>>…<<<END>>>`.
const SUGGEST_MARKERS: [&str; 4] = [
    "<<<FIND>>>\n",
    "\n<<<SUGGEST>>>\n",
    "\n<<<REASON>>>\n",
    "\n<<<END>>>",
];
/// Reasons that make a parsed suggestion a no-op (Python `_skip_phrases`).
const SUGGEST_SKIP_PHRASES: [&str; 6] = [
    "no change",
    "clear",
    "fine as",
    "looks good",
    "no improvement",
    "keep as",
];

/// One complete FIND/REPLACE edit block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditBlock {
    /// The exact text to find (the regex's first capturing group).
    pub find: String,
    /// The replacement text.
    pub replace: String,
}

/// One accepted FIND/SUGGEST/REASON block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestBlock {
    /// Stable one-based id, assigned after no-op suggestions are discarded.
    pub id: String,
    /// The exact text to find.
    pub find: String,
    /// The proposed replacement.
    pub replace: String,
    /// Why the replacement was proposed.
    pub reason: String,
}

/// Scans for complete marker-delimited blocks, reproducing the non-greedy
/// left-to-right behaviour of Python's `re.finditer`.
///
/// All markers are ASCII, so every byte offset used for slicing is a UTF-8
/// character boundary; multibyte content between markers is copied verbatim.
fn parse_delimited(content: &str, markers: &[&str]) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    if markers.len() < 2 {
        return blocks;
    }
    let start = markers[0];
    let end = markers[markers.len() - 1];
    let separators = &markers[1..markers.len() - 1];
    let mut cursor = 0usize;

    while let Some(relative) = content[cursor..].find(start) {
        let mut pos = cursor + relative + start.len();
        let mut fields: Vec<&str> = Vec::with_capacity(separators.len() + 1);
        let mut complete = true;

        for separator in separators {
            if let Some(offset) = content[pos..].find(separator) {
                fields.push(&content[pos..pos + offset]);
                pos += offset + separator.len();
            } else {
                complete = false;
                break;
            }
        }

        if complete && let Some(offset) = content[pos..].find(end) {
            fields.push(&content[pos..pos + offset]);
            pos += offset + end.len();
            blocks.push(fields.into_iter().map(str::to_owned).collect());
            cursor = pos;
            continue;
        }

        // No complete block from this start: retry from the next start marker,
        // exactly as the regex engine does when a match attempt fails.
        cursor = cursor + relative + start.len();
    }
    blocks
}

/// Parses every complete FIND/REPLACE block in `content`.
///
/// Blocks with a missing marker are ignored rather than panicking, and the
/// captured text may contain any UTF-8 (including newlines and multibyte text).
#[must_use]
pub fn parse_edit_blocks(content: &str) -> Vec<EditBlock> {
    parse_delimited(content, &EDIT_MARKERS)
        .into_iter()
        .filter_map(|fields| {
            let mut fields = fields.into_iter();
            let find = fields.next()?;
            let replace = fields.next()?;
            Some(EditBlock { find, replace })
        })
        .collect()
}

/// Parses every complete, non-no-op FIND/SUGGEST/REASON block.
///
/// A suggestion is dropped when FIND and SUGGEST differ only by surrounding
/// whitespace, or when its reason contains one of the Python skip phrases.
#[must_use]
pub fn parse_suggest_blocks(content: &str) -> Vec<SuggestBlock> {
    let mut suggestions = Vec::new();
    for fields in parse_delimited(content, &SUGGEST_MARKERS) {
        let mut fields = fields.into_iter();
        let (Some(find), Some(replace), Some(reason)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if find.trim() == replace.trim() {
            continue;
        }
        let reason = reason.trim();
        let lowered = reason.to_lowercase();
        if SUGGEST_SKIP_PHRASES
            .iter()
            .any(|phrase| lowered.contains(phrase))
        {
            continue;
        }
        let id = format!("sugg-{}", suggestions.len() + 1);
        suggestions.push(SuggestBlock {
            id,
            find,
            replace,
            reason: reason.to_owned(),
        });
    }
    suggestions
}

/// The result of applying parsed edits to a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyOutcome {
    /// At least one FIND matched and was replaced once.
    Applied {
        /// The rewritten document.
        content: String,
        /// Number of FINDs that matched.
        applied: usize,
        /// Number of FINDs that did not match.
        skipped: usize,
    },
    /// Nothing matched, so the document must not be written.
    NoMatch {
        /// Number of FINDs that did not match.
        skipped: usize,
    },
}

/// Removes a leading `<digits>\t` gutter from every line of a FIND block.
///
/// The editor shows a line-number gutter; weaker models copy it into FIND. The
/// stripped form is only used when it actually matches the document, so a
/// legitimately tab-prefixed line is never corrupted.
fn strip_line_gutter(find: &str) -> String {
    let mut out = String::with_capacity(find.len());
    for line in find.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let bytes = body.as_bytes();
        let mut digits = 0usize;
        while digits < bytes.len() && bytes[digits].is_ascii_digit() {
            digits += 1;
        }
        if digits > 0 && bytes.get(digits) == Some(&b'\t') {
            out.push_str(&body[digits + 1..]);
        } else {
            out.push_str(body);
        }
        out.push_str(newline);
    }
    out
}

/// Applies FIND/REPLACE blocks in order, replacing the first match of each.
///
/// This is the pure string portion of `EditDocumentTool.execute`; it does not
/// create versions, write to storage or strip PDF editor markers.
#[must_use]
pub fn apply_edits(content: &str, edits: &[EditBlock]) -> ApplyOutcome {
    apply_edits_for_document(content, edits, false)
}

/// The outcome of a blank-FIND edit, which Python treats as a whole-document
/// operation rather than a skip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlankFindOutcome {
    /// An email document's whole body was replaced (`applied = 1`).
    WholeBody {
        /// The replacement body.
        content: String,
        /// Always 1, matching Python's report.
        applied: usize,
    },
    /// A non-email document has no whole-body target: an explicit error.
    Error {
        /// The Python error text.
        message: String,
    },
}

/// Applies a blank-FIND block per Python's `EditDocumentTool.execute`.
///
/// A critic found that the port used to skip blank FINDs. Python instead
/// replaces the whole body of an email document (via
/// `_coerce_email_document_content`) and reports `applied = 1`; for a
/// non-email document it returns an explicit "FIND text cannot be blank"
/// error. The two shapes are distinct so a caller cannot silently lose the
/// edit.
#[must_use]
pub fn apply_blank_find(replace: &str, is_email_document: bool) -> BlankFindOutcome {
    if is_email_document {
        BlankFindOutcome::WholeBody {
            content: replace.to_owned(),
            applied: 1,
        }
    } else {
        BlankFindOutcome::Error {
            message: "FIND text cannot be blank".to_owned(),
        }
    }
}

/// [`apply_edits`] with the document kind supplied, so a blank FIND on an
/// email document replaces the whole body instead of being skipped.
#[must_use]
pub fn apply_edits_for_document(
    content: &str,
    edits: &[EditBlock],
    is_email_document: bool,
) -> ApplyOutcome {
    let mut current = content.to_owned();
    let mut applied = 0usize;
    let mut skipped = 0usize;

    for edit in edits {
        if edit.find.trim().is_empty() {
            match apply_blank_find(&edit.replace, is_email_document) {
                BlankFindOutcome::WholeBody {
                    content,
                    applied: n,
                } => {
                    current = content;
                    applied += n;
                }
                BlankFindOutcome::Error { .. } => skipped += 1,
            }
            continue;
        }
        if let Some(offset) = current.find(&edit.find) {
            current.replace_range(offset..offset + edit.find.len(), &edit.replace);
            applied += 1;
        } else {
            let stripped = strip_line_gutter(&edit.find);
            if stripped != edit.find
                && let Some(offset) = current.find(&stripped)
            {
                current.replace_range(offset..offset + stripped.len(), &edit.replace);
                applied += 1;
            } else {
                skipped += 1;
            }
        }
    }

    if applied == 0 {
        ApplyOutcome::NoMatch { skipped }
    } else {
        ApplyOutcome::Applied {
            content: current,
            applied,
            skipped,
        }
    }
}

// ── T0905 / T0916: optimistic concurrency ───────────────────────────────────

/// The `expected_document_version` carried by a sealed approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpectedVersion {
    /// No version was supplied; only a digest (if any) guards the action.
    Absent,
    /// A parsed version count.
    Value(u64),
    /// A value was supplied but could not be parsed as an integer.
    ///
    /// Python's `int()` raised, which the guard treats as "not unchanged".
    Invalid,
}

/// The expectation sealed into an approval card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionClaim {
    /// The expected document version.
    pub version: ExpectedVersion,
    /// The expected SHA-256 content digest, already lower-cased and trimmed.
    pub digest: Option<String>,
}

impl VersionClaim {
    /// An unsealed action: no version and no digest expectation.
    #[must_use]
    pub fn unsealed() -> Self {
        Self {
            version: ExpectedVersion::Absent,
            digest: None,
        }
    }

    /// Builds a claim from the raw approval context values.
    ///
    /// A missing version is `Absent`; an unparseable one is `Invalid` so the
    /// guard fails closed. An empty digest is treated as absent.
    #[must_use]
    pub fn from_context(version: Option<&str>, digest: Option<&str>) -> Self {
        let version = match version {
            None => ExpectedVersion::Absent,
            Some(raw) => raw
                .parse::<u64>()
                .map_or(ExpectedVersion::Invalid, ExpectedVersion::Value),
        };
        let digest = digest
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_lowercase);
        Self { version, digest }
    }

    /// A claim pinned to an exact version, with no digest check.
    #[must_use]
    pub fn for_version(version: u64) -> Self {
        Self {
            version: ExpectedVersion::Value(version),
            digest: None,
        }
    }

    /// A claim pinned to both an exact version and a content digest.
    #[must_use]
    pub fn sealed(version: u64, digest: &str) -> Self {
        Self {
            version: ExpectedVersion::Value(version),
            digest: Some(digest.trim().to_ascii_lowercase()),
        }
    }
}

/// The document state the guard compares a sealed claim against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentState {
    /// `version_count` from the document row.
    pub version: u64,
    /// The server-side SHA-256 fingerprint of `current_content`.
    pub content_digest: String,
}

impl DocumentState {
    /// Builds a state snapshot.
    #[must_use]
    pub fn new(version: u64, content_digest: impl Into<String>) -> Self {
        Self {
            version,
            content_digest: content_digest.into(),
        }
    }
}

/// Why a sealed claim was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleReason {
    /// The document's version no longer matches the sealed one.
    VersionMismatch {
        /// The version the approval was sealed for.
        expected: u64,
        /// The version found on the document.
        actual: u64,
    },
    /// The approval carried a version the guard could not parse.
    InvalidExpectation,
    /// The content digest no longer matches.
    DigestMismatch,
    /// The claimed document no longer exists.
    MissingDocument,
}

/// The verdict of an optimistic-concurrency check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionGuard {
    /// Nothing was sealed; the action is unguarded.
    Unguarded,
    /// The seal still matches; the action may proceed.
    Accepted,
    /// The document changed after the action was proposed.
    Stale(StaleReason),
    /// This claim has already been spent; a seal is good for exactly one use.
    Spent,
}

/// Compares a sealed claim with the current document state.
///
/// An unsealed action is `Unguarded`. A stale version, a bad version string, a
/// changed digest or a missing document all fail closed as `Stale`.
#[must_use]
pub fn check_version_claim(state: Option<&DocumentState>, claim: &VersionClaim) -> VersionGuard {
    if claim.version == ExpectedVersion::Absent && claim.digest.is_none() {
        return VersionGuard::Unguarded;
    }
    let Some(state) = state else {
        return VersionGuard::Stale(StaleReason::MissingDocument);
    };

    match claim.version {
        ExpectedVersion::Invalid => {
            return VersionGuard::Stale(StaleReason::InvalidExpectation);
        }
        ExpectedVersion::Value(expected) if expected != state.version => {
            return VersionGuard::Stale(StaleReason::VersionMismatch {
                expected,
                actual: state.version,
            });
        }
        ExpectedVersion::Absent | ExpectedVersion::Value(_) => {}
    }

    if let Some(expected) = &claim.digest
        && !expected.eq_ignore_ascii_case(&state.content_digest)
    {
        return VersionGuard::Stale(StaleReason::DigestMismatch);
    }
    VersionGuard::Accepted
}

/// A claim that may be consumed exactly once.
///
/// Python's `ExactToolApproval::claim` is one-shot: after a successful claim the
/// document version advances, so replaying the same seal can never write twice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OneShotClaim {
    claim: VersionClaim,
    spent: bool,
}

impl OneShotClaim {
    /// Wraps a sealed claim before its first use.
    #[must_use]
    pub fn new(claim: VersionClaim) -> Self {
        Self {
            claim,
            spent: false,
        }
    }

    /// Checks the claim and consumes it on success.
    pub fn claim(&mut self, state: Option<&DocumentState>) -> VersionGuard {
        if self.spent {
            return VersionGuard::Spent;
        }
        let verdict = check_version_claim(state, &self.claim);
        if verdict == VersionGuard::Accepted {
            self.spent = true;
        }
        verdict
    }
}

// ── T0906: document tidy ─────────────────────────────────────────────────────

/// Titles Python's tidy treats as throwaway.
pub const JUNK_TITLES: [&str; 29] = [
    "untitled",
    "untitled document",
    "new document",
    "document",
    "new email",
    "new mail",
    "new message",
    "reply",
    "fwd",
    "re:",
    "test",
    "testing",
    "asdf",
    "asd",
    "foo",
    "bar",
    "baz",
    "tmp",
    "temp",
    "scratch",
    "scratchpad",
    "draft",
    "delete",
    "remove",
    "junk",
    "trash",
    "xxx",
    "abc",
    "qwerty",
];

/// Collapses every whitespace run to one space and trims the ends.
fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

/// Strips markdown headings, emphasis characters and repeated whitespace.
fn strip_markdown_noise(content: &str) -> String {
    let mut out = String::with_capacity(content.len());
    for line in content.split('\n') {
        let mut body = line;
        let hashes = body.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&hashes) {
            let after = &body[hashes..];
            if let Some(first) = after.chars().next()
                && first.is_whitespace()
            {
                body = after[first.len_utf8()..].trim_start_matches(char::is_whitespace);
            }
        }
        for ch in body.chars() {
            if !matches!(ch, '*' | '_' | '`' | '>' | '=' | '-') {
                out.push(ch);
            }
        }
        out.push('\n');
    }
    collapse_whitespace(&out)
}

/// Character length after markdown noise is removed (Python's `real_len`).
fn real_len(content: &str) -> usize {
    strip_markdown_noise(content).chars().count()
}

/// A stable grouping key for duplicate detection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct DuplicateKey {
    /// Whitespace-collapsed, lowercase title.
    pub title: String,
    /// Content fingerprint with volatile upload/annotation ids erased.
    pub fingerprint: String,
}

/// Builds the `(normalised title, content fingerprint)` tidy grouping key.
#[must_use]
pub fn duplicate_key(title: &str, content: &str) -> DuplicateKey {
    DuplicateKey {
        title: collapse_whitespace(title.trim()).to_lowercase(),
        fingerprint: content_fingerprint(content),
    }
}

/// Replaces volatile ids and collapses whitespace for duplicate grouping.
fn content_fingerprint(content: &str) -> String {
    const UPLOAD: &str = "upload_id=\"";
    const ANN: &str = "id=ann-";
    let mut out = String::with_capacity(content.len());
    let bytes = content.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if content[i..].starts_with(UPLOAD) {
            out.push_str("upload_id");
            let after = i + UPLOAD.len();
            i = content[after..]
                .find('"')
                .map_or(bytes.len(), |offset| after + offset + 1);
            continue;
        }
        if content[i..].starts_with(ANN) {
            out.push_str("id=ann");
            i += ANN.len();
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
            {
                i += 1;
            }
            continue;
        }
        if let Some(ch) = content[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    collapse_whitespace(&out).to_lowercase()
}

/// One candidate in a tidy duplicate group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateCandidate<'a> {
    /// Stable document id, returned by `choose_keeper`.
    pub id: &'a str,
    /// Document title.
    pub title: &'a str,
    /// Document content.
    pub content: &'a str,
    /// Update timestamp supplied by the caller; `None` sorts last.
    pub updated_epoch: Option<u64>,
}

/// Chooses the most complete copy of a duplicate group.
///
/// Ranking is `(real content length, has timestamp, timestamp)` descending,
/// with a stable tie-break in favour of the first candidate. A missing
/// timestamp is never compared with a present one, so the Python `TypeError`
/// on NULL timestamps cannot occur.
#[must_use]
pub fn choose_keeper<'a>(group: &[DuplicateCandidate<'a>]) -> Option<&'a str> {
    let rank = |candidate: &DuplicateCandidate<'a>| {
        (
            real_len(candidate.content),
            candidate.updated_epoch.is_some(),
            candidate.updated_epoch.unwrap_or(0),
        )
    };
    let mut best: Option<&DuplicateCandidate<'a>> = None;
    for candidate in group {
        let better = best.is_none_or(|current| rank(candidate) > rank(current));
        if better {
            best = Some(candidate);
        }
    }
    best.map(|candidate| candidate.id)
}

/// Why the tidy pass decided to delete a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JunkReason {
    /// Empty or the literal `# Untitled` placeholder.
    Empty,
    /// An email scaffold with header labels but no typed body.
    EmailStub,
    /// The document was given a throwaway title.
    JunkTitle {
        /// The lower-cased title that matched.
        title: String,
    },
    /// The content itself is a throwaway token.
    ThrowawayContent,
    /// Only quoted email history remains.
    EmailQuoteChainOnly,
}

/// The tidy decision for one document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TidyDecision {
    /// Keep the document.
    Keep,
    /// Delete the document for the recorded reason.
    Delete(JunkReason),
}

/// The inputs to a pure tidy decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TidyCandidate {
    /// The document title.
    pub title: String,
    /// The document content.
    pub content: String,
    /// Seconds since creation, supplied by the caller (this crate has no clock).
    pub age_seconds: Option<u64>,
    /// Whether the document is an email document.
    pub is_email: bool,
}

/// True for `^On .+ wrote:?$` lines in Python's quote-chain check.
fn is_wrote_header(line: &str) -> bool {
    let trimmed = line.trim();
    let Some(rest) = trimmed.strip_prefix("On ") else {
        return false;
    };
    for suffix in ["wrote:", "wrote"] {
        if let Some(prefix) = rest.strip_suffix(suffix)
            && !prefix.trim().is_empty()
        {
            return true;
        }
    }
    false
}

/// True when every meaningful line is an empty email header label.
fn is_email_stub(title: &str, is_email: bool, content: &str) -> bool {
    const PLACEHOLDERS: [&str; 9] = ["", "empty", "(empty)", "-", "—", "none", "n/a", "na", "tbd"];
    if !(is_email || matches!(title, "new email" | "new mail" | "new message")) {
        return false;
    }
    let lines: Vec<&str> = content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "---")
        .collect();
    if lines.is_empty() {
        return false;
    }
    lines.iter().all(|line| {
        let Some((label, value)) = line.split_once(':') else {
            return false;
        };
        if !matches!(
            label.to_ascii_lowercase().as_str(),
            "to" | "from" | "cc" | "bcc" | "subject" | "reply-to"
        ) {
            return false;
        }
        PLACEHOLDERS.contains(&value.trim().to_ascii_lowercase().as_str())
    })
}

/// Decides whether a document is junk.
///
/// The 15-minute freshness grace and 30-minute empty grace are expressed as
/// caller-supplied ages. **There is no length-based deletion**: a one-character
/// note is kept. The only `< 50` test in the Python source is gated on an email
/// quote chain (quoted/header lines plus `quote_ratio > 0.4`), and it is
/// reproduced exactly here.
#[must_use]
pub fn tidy_decision(candidate: &TidyCandidate) -> TidyDecision {
    if candidate.age_seconds.is_some_and(|age| age < 900) {
        return TidyDecision::Keep;
    }
    let content = candidate.content.trim();
    if content.is_empty() && candidate.age_seconds.is_some_and(|age| age < 1800) {
        return TidyDecision::Keep;
    }

    if content.is_empty() || content == "# Untitled" {
        return TidyDecision::Delete(JunkReason::Empty);
    }
    let title = candidate.title.trim().to_lowercase();
    if is_email_stub(&title, candidate.is_email, content) {
        return TidyDecision::Delete(JunkReason::EmailStub);
    }
    if JUNK_TITLES.contains(&title.as_str()) {
        return TidyDecision::Delete(JunkReason::JunkTitle { title });
    }

    let stripped = strip_markdown_noise(content);
    if JUNK_TITLES.contains(&stripped.to_lowercase().as_str()) {
        return TidyDecision::Delete(JunkReason::ThrowawayContent);
    }

    let lines: Vec<&str> = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let quoted = lines
        .iter()
        .filter(|line| line.trim_start().starts_with('>'))
        .count();
    let headers = lines.iter().filter(|line| is_wrote_header(line)).count();
    if quoted + headers > 0 {
        let own: String = lines
            .iter()
            .filter(|line| !line.trim_start().starts_with('>') && !is_wrote_header(line))
            .copied()
            .collect::<Vec<_>>()
            .join("\n");
        // Integer form of Python's `quote_ratio = len(quoted_lines) /
        // max(len(lines), 1)` — ONLY `>`-prefixed lines count. A critic found
        // that adding `headers` here deleted a live user note in a 3-line
        // document (1 quote + 1 header + "my note"): Python's ratio is 1/3,
        // below 0.4, so it keeps the note.
        let mainly_quoted = quoted as u128 * 10 > lines.len().max(1) as u128 * 4;
        if own.trim().chars().count() < 50 && mainly_quoted {
            return TidyDecision::Delete(JunkReason::EmailQuoteChainOnly);
        }
    }
    TidyDecision::Keep
}

// ── T0914: deep-link and heading anchors ────────────────────────────────────

/// The entity kinds accepted by the deep-link contract (`markdown.js:669`).
const ANCHOR_KINDS: [&str; 8] = [
    "session", "document", "note", "image", "email", "event", "task", "skill",
];

/// The anchors a rewrite must keep for in-chat navigation to keep working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorSnapshot {
    /// Heading ids, in document order, with duplicates disambiguated.
    pub heading_slugs: Vec<String>,
    /// Distinct `#kind-id` targets, in first-seen order.
    pub entity_links: Vec<String>,
}

/// Removes fenced code blocks, whose "headings" are never rendered.
fn strip_fences(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let mut fence: Option<(char, usize)> = None;
    for line in markdown.split_inclusive('\n') {
        let body = line.strip_suffix('\n').unwrap_or(line);
        let trimmed = body.trim_start();
        let marker = trimmed.chars().next();
        let run = marker.map_or(0, |ch| trimmed.chars().take_while(|c| *c == ch).count());
        let is_fence = matches!(marker, Some('`' | '~')) && run >= 3;
        if let Some((kind, width)) = fence {
            if is_fence && marker == Some(kind) && run >= width {
                fence = None;
            }
            continue;
        }
        if is_fence {
            fence = Some((marker.unwrap_or('`'), run));
            continue;
        }
        out.push_str(line);
    }
    out
}

/// Reduces inline markdown/HTML to the text used for a heading slug.
fn plain_heading_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        // ![alt](url) / [text](url) / [text][ref] -> label text.
        let image = chars[i] == '!' && chars.get(i + 1) == Some(&'[');
        let link = chars[i] == '[';
        if image || link {
            let start = if image { i + 2 } else { i + 1 };
            if let Some(end) = (start..chars.len()).find(|&j| chars[j] == ']') {
                out.extend(chars[start..end].iter());
                i = end + 1;
                if chars.get(i) == Some(&'(') || chars.get(i) == Some(&'[') {
                    let close = if chars[i] == '(' { ')' } else { ']' };
                    if let Some(rel) = (i + 1..chars.len()).find(|&j| chars[j] == close) {
                        i = rel + 1;
                    }
                }
                continue;
            }
        }
        if chars[i] == '<'
            && let Some(end) = (i + 1..chars.len()).find(|&j| chars[j] == '>')
        {
            i = end + 1;
            continue;
        }
        let ch = chars[i];
        if !matches!(ch, '`' | '*' | '_' | '~') {
            out.push(ch);
        }
        i += 1;
    }
    let unescaped = out
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    collapse_whitespace(unescaped.trim()).to_lowercase()
}

/// Builds a slugged heading id, disambiguating repeats with `-1`, `-2`, …
fn make_slug(text: &str, seen: &mut BTreeMap<String, usize>) -> String {
    let mut base = String::new();
    for ch in text.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            base.push(ch);
        } else if !base.ends_with('-') {
            base.push('-');
        }
    }
    let base = base.trim_matches('-').to_owned();
    let base = if base.is_empty() {
        String::from("section")
    } else {
        base
    };

    if let Some(&last) = seen.get(&base) {
        let mut n = last;
        loop {
            n += 1;
            let candidate = format!("{base}-{n}");
            if !seen.contains_key(&candidate) {
                seen.insert(base, n);
                seen.insert(candidate.clone(), 0);
                return candidate;
            }
        }
    }
    seen.insert(base.clone(), 0);
    base
}

/// Extracts a `#kind-id` target starting at a `#`, if one is present.
fn entity_target_at(text: &str, at: usize) -> Option<&str> {
    for kind in ANCHOR_KINDS {
        let prefix = format!("#{kind}-");
        if let Some(rest) = text[at..].strip_prefix(&prefix) {
            let id_len = rest
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                .map(char::len_utf8)
                .sum::<usize>();
            if id_len > 0 {
                return Some(&text[at..at + prefix.len() + id_len]);
            }
        }
    }
    None
}

/// Collects heading ids and entity deep-link targets from markdown.
///
/// This is the decision half of the "hand-written passes preserve anchors"
/// contract: the repair passes run before links are consumed, and a document
/// rewrite is only safe when the resulting snapshot contains the same ids.
#[must_use]
pub fn collect_anchors(markdown: &str) -> AnchorSnapshot {
    let readable = strip_fences(markdown);
    let mut heading_slugs = Vec::new();
    let mut seen = BTreeMap::new();

    for line in readable.lines() {
        let hashes = line.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&hashes) {
            let after = &line[hashes..];
            if let Some(first) = after.chars().next()
                && first.is_whitespace()
            {
                let text = plain_heading_text(after[first.len_utf8()..].trim());
                if !text.is_empty() {
                    heading_slugs.push(make_slug(&text, &mut seen));
                }
            }
        }
    }

    let mut entity_links: Vec<String> = Vec::new();
    for (at, _) in readable.match_indices('#') {
        if let Some(target) = entity_target_at(&readable, at)
            && !entity_links.iter().any(|known| known == target)
        {
            entity_links.push(target.to_owned());
        }
    }

    AnchorSnapshot {
        heading_slugs,
        entity_links,
    }
}

/// The result of comparing anchors before and after a rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnchorPreservation {
    /// Every original anchor is still present.
    Preserved,
    /// At least one anchor was lost.
    Lost {
        /// The sorted, de-duplicated anchors that disappeared.
        missing: Vec<String>,
    },
}

/// Checks that a rewrite kept every heading id and entity deep link.
#[must_use]
pub fn compare_anchors(original: &str, rewritten: &str) -> AnchorPreservation {
    let before = collect_anchors(original);
    let after = collect_anchors(rewritten);
    let mut missing: Vec<String> = before
        .heading_slugs
        .into_iter()
        .filter(|slug| !after.heading_slugs.contains(slug))
        .chain(
            before
                .entity_links
                .into_iter()
                .filter(|link| !after.entity_links.contains(link)),
        )
        .collect();
    missing.sort();
    missing.dedup();
    if missing.is_empty() {
        AnchorPreservation::Preserved
    } else {
        AnchorPreservation::Lost { missing }
    }
}

// ── T0915: HTML sanitisation policy ─────────────────────────────────────────

/// Elements whose whole subtree is dropped by the raw-HTML allow-list.
const DANGEROUS_ROOTS: [&str; 13] = [
    "script", "style", "iframe", "object", "embed", "link", "meta", "base", "form", "noscript",
    "template", "svg", "math",
];
/// Void roots from `DANGEROUS_ROOTS` — they have no closing tag to skip to.
const VOID_DANGEROUS_ROOTS: [&str; 4] = ["embed", "link", "meta", "base"];
/// Attributes that can carry a URL.
const URL_ATTRS: [&str; 8] = [
    "href",
    "src",
    "srcset",
    "xlink:href",
    "action",
    "formaction",
    "background",
    "poster",
];
/// Tags kept by the allow-list; anything else is unwrapped to its text.
const SAFE_TAGS: [&str; 26] = [
    "a",
    "abbr",
    "b",
    "blockquote",
    "br",
    "code",
    "details",
    "div",
    "em",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "li",
    "ol",
    "p",
    "pre",
    "strong",
    "summary",
    "table",
    "tbody",
];
/// Safe container tags outside the first batch of `SAFE_TAGS`.
const MORE_SAFE_TAGS: [&str; 9] = [
    "td", "th", "thead", "tr", "ul", "span", "section", "article", "figure",
];
/// Void tags that must not be given a synthetic closing tag.
const VOID_SAFE_TAGS: [&str; 3] = ["br", "hr", "img"];

/// Finds the `>` closing a tag, ignoring `>` inside quoted attribute values.
fn find_tag_end(input: &str, start: usize) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = start + 1;
    let mut quote = 0u8;
    while i < bytes.len() {
        let byte = bytes[i];
        if quote != 0 {
            if byte == quote {
                quote = 0;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = byte;
        } else if byte == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// The lower-cased tag name of a complete tag.
fn tag_name(tag: &str) -> String {
    let rest = tag.strip_prefix('<').unwrap_or(tag);
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let end = rest
        .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | ':')))
        .unwrap_or(rest.len());
    rest[..end].to_ascii_lowercase()
}

/// Skips past the closing tag of a dangerous root.
fn skip_dangerous_subtree(input: &str, from: usize, name: &str) -> usize {
    let lowered = input[from..].to_ascii_lowercase();
    let needle = format!("</{name}");
    match lowered.find(&needle) {
        Some(relative) => {
            let close = from + relative;
            find_tag_end(input, close).map_or(input.len(), |end| end + 1)
        }
        None => input.len(),
    }
}

/// Splits a tag into its attributes, preserving order and dropping the tag name.
fn parse_attributes(tag: &str) -> Vec<(String, String)> {
    let mut attributes = Vec::new();
    let bytes = tag.as_bytes();
    let mut i = 1usize;
    if bytes.get(i) == Some(&b'/') {
        i += 1;
    }
    while i < bytes.len()
        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'-' | b'_' | b':'))
    {
        i += 1;
    }

    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() || bytes[i] == b'/' {
            i += 1;
            continue;
        }
        if bytes[i] == b'>' {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'>' | b'/')
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag[name_start..i].to_owned();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if bytes.get(i) == Some(&b'=') {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if let Some(&quote) = bytes.get(i)
                && matches!(quote, b'"' | b'\'')
            {
                i += 1;
                let value_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value.push_str(&tag[value_start..i]);
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                let value_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value.push_str(&tag[value_start..i]);
            }
        }
        attributes.push((name, value));
    }
    attributes
}

/// Removes control and space characters and lower-cases a URL, as JS
/// `_compactUrlSchemeValue` does before checking the scheme.
fn compact_url(value: &str) -> String {
    value
        .chars()
        .filter(|ch| {
            let code = u32::from(*ch);
            !(code <= 0x20 || (0x7f..=0x9f).contains(&code))
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// True for `javascript:`, `vbscript:` and `data:` URLs.
fn is_dangerous_url(value: &str) -> bool {
    let compact = compact_url(value);
    ["javascript:", "vbscript:", "data:"]
        .iter()
        .any(|scheme| compact.starts_with(scheme))
}

/// `srcset` is a comma-separated list; any dangerous candidate poisons it.
fn is_dangerous_srcset(value: &str) -> bool {
    value.split(',').any(is_dangerous_url)
}

/// Inline `style` may hide the same schemes plus CSS `expression(`.
fn is_scriptable_style(value: &str) -> bool {
    let compact = compact_url(value);
    ["javascript:", "vbscript:", "data:", "expression("]
        .iter()
        .any(|token| compact.contains(token))
}

/// Escapes an attribute value for double-quoted output.
fn escape_attribute(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Rebuilds a kept tag with only attributes that pass the policy.
fn sanitize_tag(tag: &str, name: &str) -> String {
    let self_closing = tag.trim_end().ends_with("/>");
    let mut out = String::with_capacity(tag.len());
    out.push('<');
    out.push_str(name);
    for (raw_name, value) in parse_attributes(tag) {
        let attr = raw_name.to_ascii_lowercase();
        // Every inline handler (onerror, onmouseover, …) and srcdoc is dropped.
        if attr.starts_with("on") || attr == "srcdoc" {
            continue;
        }
        if attr == "style" && is_scriptable_style(&value) {
            continue;
        }
        if URL_ATTRS.contains(&attr.as_str()) {
            let dangerous = if attr == "srcset" {
                is_dangerous_srcset(&value)
            } else {
                is_dangerous_url(&value)
            };
            if dangerous {
                continue;
            }
        }
        out.push(' ');
        out.push_str(&attr);
        out.push_str("=\"");
        out.push_str(&escape_attribute(&value));
        out.push('"');
    }
    if self_closing {
        out.push_str(" />");
    } else {
        out.push('>');
    }
    out
}

/// Applies the raw-HTML allow-list policy to a fragment.
///
/// Dangerous roots lose their whole subtree; every other tag is rebuilt with
/// event handlers, `srcdoc`, scriptable styles and dangerous URL schemes removed.
/// Text is passed through, and `#document-<id>` style links survive untouched.
#[must_use]
pub fn sanitize_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < input.len() {
        if input[i..].starts_with("<!--") {
            i = input[i + 4..]
                .find("-->")
                .map_or(input.len(), |offset| i + 4 + offset + 3);
            continue;
        }
        if input[i..].starts_with("<!") {
            i = find_tag_end(input, i).map_or(input.len(), |end| end + 1);
            continue;
        }
        if input.as_bytes()[i] != b'<' {
            if let Some(ch) = input[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                break;
            }
            continue;
        }
        let Some(end) = find_tag_end(input, i) else {
            out.push_str("&lt;");
            i += 1;
            continue;
        };
        let tag = &input[i..=end];
        let after = end + 1;
        let name = tag_name(tag);
        let is_closing = tag.strip_prefix("</").is_some();

        if DANGEROUS_ROOTS.contains(&name.as_str()) {
            if !is_closing && !VOID_DANGEROUS_ROOTS.contains(&name.as_str()) {
                i = skip_dangerous_subtree(input, after, &name);
            } else {
                i = after;
            }
            continue;
        }
        if is_closing {
            if (SAFE_TAGS.contains(&name.as_str()) || MORE_SAFE_TAGS.contains(&name.as_str()))
                && !VOID_SAFE_TAGS.contains(&name.as_str())
            {
                out.push_str("</");
                out.push_str(&name);
                out.push('>');
            }
        } else if SAFE_TAGS.contains(&name.as_str()) || MORE_SAFE_TAGS.contains(&name.as_str()) {
            out.push_str(&sanitize_tag(tag, &name));
        }
        // Unknown tags are unwrapped: their markup (and any attributes) is
        // dropped while their text content stays.
        i = after;
    }
    out
}
