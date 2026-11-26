//! Pure upload policy decisions, ported from `src/upload_handler.py`,
//! `routes/upload_routes.py` and `src/attachment_refs.py`.
//!
//! Nothing here opens a file, starts a subprocess, reads a clock, generates a
//! random identifier or talks to a network. Each function takes observed values
//! (bytes already read, a caller-supplied instant, an injected index view) and
//! returns a decision the caller applies. That makes the security-critical
//! choices directly testable without fixtures that could hide a regression.
//!
//! The invariants pinned by this module are:
//!
//! 1. An owner mismatch is reported as a 404-equivalent, never a 403 — a 403
//!    would confirm that the upload exists (`routes/upload_routes.py:377`).
//! 2. Reserving a persisted reference fails when a referenced upload is gone;
//!    no placeholder is substituted and the caller must abort the write.
//! 3. Reference-safe cleanup is unavailable (503-equivalent) when index
//!    integrity or the persisted reference snapshot cannot be verified; it
//!    never performs a partial sweep on incomplete knowledge.
//! 4. The media type comes from magic bytes first; a `.png` name over JPEG
//!    bytes is not accepted as `image/png`.
//! 5. There is exactly one per-IP per-minute rate limit, [`UPLOAD_RATE_LIMIT`].
//!
//! # T1002 — the 5/min versus 60/min inconsistency
//!
//! `src/config.py:96` still declares `upload_rate_limit: int = 5`, while the
//! handler that actually enforces the cap uses `self.upload_rate_limit = 60`
//! (`src/upload_handler.py:226`). The authoritative value is **60**: the
//! enforcement site is the one every upload passes through, and the Python
//! regression suite (`tests/test_upload_multifile.py:150-174`) explicitly
//! requires the cap to exceed the composer's `MAX_FILES = 10` so that one
//! legitimate batch cannot reject itself mid-batch (issue #1346). A cap of 5
//! is the stale value that caused "5 work, 6 fail". Burst abuse is bounded
//! separately by [`MAX_CONCURRENT_UPLOADS`], so 60 is not an unguarded increase.
//! This module deliberately exposes no configuration knob for the limit: there
//! must be one value to reason about, pinned by a test.

#![deny(missing_docs)]

use std::{
    collections::BTreeSet,
    error::Error,
    fmt::{Display, Formatter},
};

/// Authoritative per-IP, per-minute **file** upload cap (T1002).
///
/// `save_upload` counts every file of a batch against this sliding-window cap;
/// see the module docs for why the Python `config.py` value of 5 is stale.
pub const UPLOAD_RATE_LIMIT: usize = 60;

/// Sliding-window length for [`UPLOAD_RATE_LIMIT`], in seconds.
pub const UPLOAD_RATE_WINDOW_SECS: f64 = 60.0;

/// Maximum genuine recent upload events for one client before the route
/// rejects a new request with a 429-equivalent.
pub const MAX_CONCURRENT_UPLOADS: usize = 3;

/// Files the chat composer can attach in one batch. [`UPLOAD_RATE_LIMIT`] must
/// comfortably exceed this, or a single batch is rejected by its own files.
pub const MAX_FILES_PER_BATCH: usize = 10;

/// Retention window used by reference-safe cleanup, in days.
pub const CLEANUP_DAYS: u64 = 30;

/// Longest edge of the cached thumbnail generated for image previews.
pub const THUMBNAIL_MAX_PX: u32 = 320;

/// JPEG quality of the cached thumbnail.
pub const THUMBNAIL_JPEG_QUALITY: u8 = 80;

/// Response header that prevents a browser from reinterpreting an upload.
pub const NOSNIFF_HEADER_NAME: &str = "x-content-type-options";

/// Value of [`NOSNIFF_HEADER_NAME`].
pub const NOSNIFF_HEADER_VALUE: &str = "nosniff";

// ─── Shared decision vocabulary ─────────────────────────────────────────────

/// HTTP-equivalent outcome of an upload decision.
///
/// This lives in a service crate only as a status *number*: mapping it to an
/// HTTP response is the web layer's job. `Forbidden` exists solely for a
/// genuinely unauthenticated caller, which is decided before any file lookup
/// and therefore leaks nothing about existence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyStatus {
    /// The operation may proceed (200-equivalent).
    Ok,
    /// The request failed validation (400-equivalent).
    BadRequest,
    /// The resource does not exist, or is not the caller's (404-equivalent).
    NotFound,
    /// The caller has no identity at all (403-equivalent), decided before a
    /// resource lookup. Never returned for an owner mismatch.
    Forbidden,
    /// Sliding-window or concurrency cap reached (429-equivalent).
    TooManyRequests,
    /// A dependency's integrity cannot be verified (503-equivalent).
    Unavailable,
}

impl PolicyStatus {
    /// The numeric HTTP status this decision corresponds to.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::BadRequest => 400,
            Self::NotFound => 404,
            Self::Forbidden => 403,
            Self::TooManyRequests => 429,
            Self::Unavailable => 503,
        }
    }
}

/// Whether a caller is acting as itself or with administrator authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// The caller's own resources only.
    Caller,
    /// Administrator authority, explicitly granted by the auth layer.
    Administrator,
}

impl Privilege {
    /// `true` for [`Privilege::Administrator`].
    #[must_use]
    pub const fn is_administrator(self) -> bool {
        matches!(self, Self::Administrator)
    }
}

/// Outcome of the download/vision owner gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDecision {
    /// The caller may read the upload.
    Allowed,
    /// Authentication is configured but the caller has no identity.
    Unauthenticated,
    /// The upload exists but belongs to somebody else.
    OwnerMismatch,
}

impl AccessDecision {
    /// 404 for an owner mismatch, never 403: a 403 would confirm existence.
    #[must_use]
    pub const fn status(self) -> PolicyStatus {
        match self {
            Self::Allowed => PolicyStatus::Ok,
            Self::Unauthenticated => PolicyStatus::Forbidden,
            Self::OwnerMismatch => PolicyStatus::NotFound,
        }
    }

    /// `true` only when the caller may actually read the bytes.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Applies the download-route gate in `routes/upload_routes.py:370-378`.
///
/// When `auth_configured` is false, unauthenticated reads are allowed. When it
/// is true, a caller with no identity is refused *before* any resource lookup
/// (403), and a non-admin whose owner differs from `file_owner` receives the
/// same answer as an absent file (404).
#[must_use]
pub fn access_decision(
    auth_configured: bool,
    current_user: Option<&str>,
    file_owner: Option<&str>,
    privilege: Privilege,
) -> AccessDecision {
    if !auth_configured {
        return AccessDecision::Allowed;
    }
    let Some(user) = current_user else {
        return AccessDecision::Unauthenticated;
    };
    if privilege.is_administrator() || file_owner == Some(user) {
        return AccessDecision::Allowed;
    }
    AccessDecision::OwnerMismatch
}

/// Whether a thumbnail should be generated instead of serving full bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailDecision {
    /// Serve the original file.
    FullSize,
    /// Generate (or reuse) the cached 320px JPEG thumbnail.
    GenerateJpeg,
}

/// Decides `?thumb=1` handling from `routes/upload_routes.py:383-405`.
///
/// Non-image media types never get a thumbnail even when requested. A failure
/// while generating the JPEG falls back to [`ThumbnailDecision::FullSize`]; the
/// caller makes that fallback after its image decoder reports the failure.
#[must_use]
pub fn thumbnail_decision(requested: bool, mime: &str) -> ThumbnailDecision {
    if requested && mime.starts_with("image/") {
        ThumbnailDecision::GenerateJpeg
    } else {
        ThumbnailDecision::FullSize
    }
}

// ─── Upload IDs and filenames ───────────────────────────────────────────────

/// Canonical upload id: 32 hex digits, with an optional `.alnum` extension.
///
/// The extension is optional because saving an extensionless file (`Dockerfile`,
/// `README`) yields a bare hex id (`src/upload_handler.py:52-56`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UploadId(String);

impl UploadId {
    /// The canonical id text, safe to use as a path component.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Parses a canonical upload id, rejecting anything else.
#[must_use]
pub fn parse_upload_id(value: &str) -> Option<UploadId> {
    if is_valid_upload_id(value) {
        Some(UploadId(value.to_owned()))
    } else {
        None
    }
}

/// Mirrors `is_valid_upload_id` (`src/upload_handler.py:78-80`).
#[must_use]
pub fn is_valid_upload_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 32 || !bytes[..32].iter().all(u8::is_ascii_hexdigit) {
        return false;
    }
    let Some(rest) = bytes.get(32..) else {
        return false;
    };
    if rest.is_empty() {
        return true;
    }
    if rest[0] != b'.' {
        return false;
    }
    let extension = &rest[1..];
    !extension.is_empty() && extension.iter().all(u8::is_ascii_alphanumeric)
}

/// Port of `secure_filename` (`src/upload_handler.py:19-33`).
///
/// Non-ASCII characters are folded to their Latin base letter where one
/// exists and dropped otherwise, matching NFKD followed by ASCII encoding with
/// `errors="ignore"`. Path separators become underscores, unsafe punctuation is
/// removed, whitespace runs collapse to `_`, leading dots are stripped, and an
/// empty result becomes `unnamed`.
#[must_use]
pub fn secure_filename(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .filter_map(ascii_fold)
        .map(|ch| if ch == '/' || ch == '\\' { '_' } else { ch })
        .collect();
    let kept: String = ascii
        .chars()
        .filter(|ch| {
            ch.is_ascii_alphanumeric() || ch.is_ascii_whitespace() || matches!(ch, '_' | '-' | '.')
        })
        .collect();
    let trimmed = kept.trim();
    let mut collapsed = String::with_capacity(trimmed.len());
    let mut pending_whitespace = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() {
            pending_whitespace = true;
            continue;
        }
        if pending_whitespace {
            collapsed.push('_');
            pending_whitespace = false;
        }
        collapsed.push(ch);
    }
    let safe = collapsed.trim_start_matches('.');
    if safe.is_empty() {
        "unnamed".to_owned()
    } else {
        safe.to_owned()
    }
}

/// Latin baseletters that Python's NFKD decomposition keeps when ASCII-encoded.
const LATIN_FOLD: [(char, char); 27] = [
    ('à', 'a'),
    ('á', 'a'),
    ('â', 'a'),
    ('ã', 'a'),
    ('ä', 'a'),
    ('å', 'a'),
    ('À', 'A'),
    ('Á', 'A'),
    ('Â', 'A'),
    ('Ã', 'A'),
    ('Ä', 'A'),
    ('Å', 'A'),
    ('è', 'e'),
    ('é', 'e'),
    ('ê', 'e'),
    ('ë', 'e'),
    ('È', 'E'),
    ('É', 'E'),
    ('Ê', 'E'),
    ('Ë', 'E'),
    ('ñ', 'n'),
    ('Ñ', 'N'),
    ('ç', 'c'),
    ('Ç', 'C'),
    ('ý', 'y'),
    ('Ý', 'Y'),
    ('ÿ', 'y'),
];

fn ascii_fold(ch: char) -> Option<char> {
    if ch.is_ascii() {
        return Some(ch);
    }
    LATIN_FOLD
        .iter()
        .find(|(source, _)| *source == ch)
        .map(|(_, folded)| *folded)
}

/// Builds a canonical id from a caller-supplied random hex string and a
/// sanitized filename (`src/upload_handler.py:187-198`).
///
/// No randomness or clock is used here: the caller supplies the 32 hex digits
/// (normally from a UUID v4). The extension is reduced to ASCII alphanumerics
/// so suffixes such as `.jpg-1` or `.v1_final` cannot create an id that later
/// fails [`is_valid_upload_id`] and becomes permanently unreadable.
#[must_use]
pub fn new_upload_id(hex: &str, safe_filename: &str) -> Option<UploadId> {
    if hex.len() != 32 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let raw_extension = safe_filename.rsplit_once('.').map_or("", |(_, ext)| ext);
    let extension: String = raw_extension
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(char::from)
        .collect();
    let id = if extension.is_empty() {
        hex.to_owned()
    } else {
        format!("{hex}.{extension}")
    };
    Some(UploadId(id))
}

// ─── Magic-byte media detection ─────────────────────────────────────────────

/// A file format recognized from its leading bytes by libmagic
/// (`src/upload_handler.py:282-298`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SniffedFormat {
    /// Portable Network Graphics.
    Png,
    /// Joint Photographic Experts Group image.
    Jpeg,
    /// Graphics Interchange Format.
    Gif,
    /// WebP image.
    WebP,
    /// Portable Document Format.
    Pdf,
}

impl SniffedFormat {
    /// The MIME type libmagic reports for this format.
    #[must_use]
    pub const fn mime(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::WebP => "image/webp",
            Self::Pdf => "application/pdf",
        }
    }

    /// `true` for the four image formats.
    #[must_use]
    pub const fn is_image(self) -> bool {
        matches!(self, Self::Png | Self::Jpeg | Self::Gif | Self::WebP)
    }
}

/// Sniffs the format from magic bytes only. Unknown bytes yield `None`, which
/// is where Python falls back to the filename extension.
#[must_use]
pub fn sniff_format(bytes: &[u8]) -> Option<SniffedFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(SniffedFormat::Png);
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some(SniffedFormat::Jpeg);
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some(SniffedFormat::Gif);
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(&b"WEBP"[..]) {
        return Some(SniffedFormat::WebP);
    }
    if bytes.starts_with(b"%PDF-") {
        return Some(SniffedFormat::Pdf);
    }
    None
}

/// MIME inferred from a filename extension, as `mimetypes.guess_type` does for
/// the extensions this project cares about.
#[must_use]
pub fn extension_mime(filename: &str) -> Option<&'static str> {
    let extension = filename.rsplit_once('.').map_or("", |(_, ext)| ext);
    match extension.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" | "jpe" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "pdf" => Some("application/pdf"),
        "txt" | "md" | "log" | "csv" | "nix" | "sh" | "bash" | "sql" | "py" | "rs" => {
            Some("text/plain")
        }
        _ => None,
    }
}

/// Content type decided by bytes first, extension only as fallback
/// (`src/upload_handler.py:282-298`, pinned by
/// `tests/test_upload_content_detection_magic.py:38-46`).
#[must_use]
pub fn detect_content_type(bytes: &[u8], filename: &str) -> &'static str {
    if let Some(format) = sniff_format(bytes) {
        return format.mime();
    }
    extension_mime(filename).unwrap_or("application/octet-stream")
}

/// Refuses an upload declared with an image extension whose bytes are a
/// *different* image format, or a disallowed type/extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaTypeError {
    /// `.png` over JPEG bytes (or any other conflicting image extension).
    Mismatch {
        /// The type the filename claimed.
        declared: &'static str,
        /// The type the bytes actually are.
        detected: &'static str,
    },
    /// Executable/script content or extension (`is_safe_file_type`).
    Unsafe {
        /// The detected MIME type.
        mime: &'static str,
        /// The sanitized filename.
        filename: String,
    },
}

impl Display for MediaTypeError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Mismatch { declared, detected } => {
                write!(
                    formatter,
                    "file declared as {declared} contains {detected} bytes"
                )
            }
            Self::Unsafe { mime, filename } => {
                write!(formatter, "file type not allowed: {mime} ({filename})")
            }
        }
    }
}

impl Error for MediaTypeError {}

/// The Python `is_safe_file_type` allow/decline decision
/// (`src/upload_handler.py:366-387`).
#[must_use]
pub fn is_safe_file_type(mime: &str, filename: &str) -> bool {
    const DANGEROUS_MIMES: [&str; 8] = [
        "application/x-executable",
        "application/x-sharedlib",
        "application/x-dll",
        "application/x-msdownload",
        "application/x-sh",
        "application/x-bat",
        "application/x-vbs",
        "application/javascript",
    ];
    const DANGEROUS_EXTENSIONS: [&str; 8] = [
        ".exe", ".dll", ".bat", ".cmd", ".vbs", ".ps1", ".jsp", ".asp",
    ];

    if DANGEROUS_MIMES.contains(&mime) {
        return false;
    }
    let extension = filename.rsplit_once('.').map_or("", |(_, ext)| ext);
    let extension = format!(".{extension}").to_ascii_lowercase();
    !DANGEROUS_EXTENSIONS.contains(&extension.as_str())
}

/// Resolves the effective media type and refuses a misleading image extension.
///
/// A `.bin` name with PNG bytes is accepted as `image/png` (Python's libmagic
/// overrides the useless extension); a `.png` name with JPEG bytes is refused
/// rather than silently served as PNG.
///
/// # Errors
///
/// Returns [`MediaTypeError::Mismatch`] when an image extension contradicts
/// the sniffed image format, and [`MediaTypeError::Unsafe`] for a dangerous
/// MIME type or extension.
pub fn media_type_for(bytes: &[u8], filename: &str) -> Result<&'static str, MediaTypeError> {
    let detected = detect_content_type(bytes, filename);
    if !is_safe_file_type(detected, filename) {
        return Err(MediaTypeError::Unsafe {
            mime: detected,
            filename: filename.to_owned(),
        });
    }
    if let (Some(sniffed), Some(declared)) = (sniff_format(bytes), extension_mime(filename))
        && sniffed.is_image()
        && declared.starts_with("image/")
        && sniffed.mime() != declared
    {
        return Err(MediaTypeError::Mismatch {
            declared,
            detected: sniffed.mime(),
        });
    }
    Ok(detected)
}

// ─── Save-time decisions ────────────────────────────────────────────────────

/// Why a save was refused, all mapping to Python's 400 responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadRejection {
    /// Zero-byte upload (`src/upload_handler.py:1236`).
    Empty,
    /// Larger than the configured cap.
    TooLarge {
        /// Observed size in bytes.
        size: u64,
        /// Configured cap in bytes.
        limit: u64,
    },
    /// Misleading image extension or dangerous type/extension.
    Media(MediaTypeError),
}

impl UploadRejection {
    /// All save validation failures are 400-equivalents.
    #[must_use]
    pub const fn status(&self) -> PolicyStatus {
        PolicyStatus::BadRequest
    }
}

/// The pure result of save validation, before any bytes are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedUpload {
    /// Sanitized filename used as `name` in the index.
    pub safe_name: String,
    /// Effective MIME type, decided by magic bytes first.
    pub content_type: &'static str,
}

/// Validates a size/filename/byte triple without touching storage.
///
/// # Errors
///
/// Returns [`UploadRejection`] for an empty file, an oversized file, or an
/// unsafe/misleading media type.
pub fn validate_upload(
    bytes: &[u8],
    original_filename: &str,
    max_bytes: u64,
) -> Result<AcceptedUpload, UploadRejection> {
    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if size == 0 {
        return Err(UploadRejection::Empty);
    }
    if size > max_bytes {
        return Err(UploadRejection::TooLarge {
            size,
            limit: max_bytes,
        });
    }
    let safe_name = secure_filename(original_filename);
    let content_type = media_type_for(bytes, &safe_name).map_err(UploadRejection::Media)?;
    Ok(AcceptedUpload {
        safe_name,
        content_type,
    })
}

/// Whether an indexed path is usable as a dedupe target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathState {
    /// The file exists at that path and the path is inside the upload root.
    PresentInRoot,
    /// The indexed path no longer names a file.
    Missing,
    /// The indexed path resolves outside the upload root.
    OutsideRoot,
}

/// One index row relevant to deduplication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupeRow<'a> {
    /// Storage key in `uploads.json`.
    pub key: &'a str,
    /// Canonical upload id stored in the row.
    pub id: &'a str,
    /// SHA-256 hash stored in the row.
    pub hash: &'a str,
    /// Stored owner; `None` is the legacy unowned scope.
    pub owner: Option<&'a str>,
    /// Caller-observed state of the stored path.
    pub path_state: PathState,
}

/// What the save path must do after looking for an existing duplicate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DedupePlan {
    /// Reuse this row and return `is_duplicate: true`.
    Duplicate {
        /// Storage key of the matching row.
        key: String,
        /// Upload id of the matching row.
        id: String,
    },
    /// Insert a new row, first dropping these stale rows for the same hash and
    /// owner whose indexed files are gone or out of root.
    New {
        /// Storage keys to remove before inserting.
        stale_keys: Vec<String>,
    },
}

/// Chooses deduplication from an injected view of the index and file presence.
///
/// A row counts as a duplicate only when hash, owner, and an in-root file all
/// agree (`src/upload_handler.py:1270-1289`). Rows with the same hash/owner but
/// missing or out-of-root paths are stale and must be dropped.
#[must_use]
pub fn dedupe_plan<'a>(
    hash: &str,
    owner: Option<&str>,
    rows: impl IntoIterator<Item = DedupeRow<'a>>,
) -> DedupePlan {
    let mut stale_keys = Vec::new();
    for row in rows {
        if row.hash != hash || row.owner != owner {
            continue;
        }
        if row.path_state == PathState::PresentInRoot {
            return DedupePlan::Duplicate {
                key: row.key.to_owned(),
                id: row.id.to_owned(),
            };
        }
        stale_keys.push(row.key.to_owned());
    }
    DedupePlan::New { stale_keys }
}

// ─── Rate limiting ──────────────────────────────────────────────────────────

/// Number of genuine upload events inside a caller-supplied window
/// (`src/upload_handler.py:201-210`).
///
/// The count is independent of the number of files in the current request, so a
/// multi-file batch cannot reject itself (issue #1346).
#[must_use]
pub fn count_recent_uploads(timestamps: &[f64], now: f64, window: f64) -> usize {
    let cutoff = now - window;
    timestamps.iter().filter(|&&event| event > cutoff).count()
}

/// Outcome of either throttle guard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThrottleDecision {
    /// The request may continue.
    Allowed,
    /// A 429-equivalent refusal.
    Rejected,
}

impl ThrottleDecision {
    /// 200- or 429-equivalent.
    #[must_use]
    pub const fn status(self) -> PolicyStatus {
        match self {
            Self::Allowed => PolicyStatus::Ok,
            Self::Rejected => PolicyStatus::TooManyRequests,
        }
    }
}

/// Sliding-window per-IP file cap from `src/upload_handler.py:1218`.
#[must_use]
pub fn rate_limit_decision(recent_file_count: usize) -> ThrottleDecision {
    if recent_file_count >= UPLOAD_RATE_LIMIT {
        ThrottleDecision::Rejected
    } else {
        ThrottleDecision::Allowed
    }
}

/// Per-IP concurrency guard from `routes/upload_routes.py:282`.
#[must_use]
pub fn concurrency_decision(recent_upload_events: usize) -> ThrottleDecision {
    if recent_upload_events >= MAX_CONCURRENT_UPLOADS {
        ThrottleDecision::Rejected
    } else {
        ThrottleDecision::Allowed
    }
}

// ─── Reference extraction and reservation ───────────────────────────────────

/// Spans of canonical upload ids inside a text value.
fn id_spans(value: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let bytes = value.as_bytes();
    (0..bytes.len().saturating_sub(31)).filter_map(move |start| {
        let candidate = &bytes[start..start + 32];
        if !candidate.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        if start > 0 && bytes[start - 1].is_ascii_hexdigit() {
            return None;
        }
        let mut end = start + 32;
        if bytes.get(end) == Some(&b'.') {
            let mut cursor = end + 1;
            while bytes.get(cursor).is_some_and(u8::is_ascii_alphanumeric) {
                cursor += 1;
            }
            if cursor > end + 1 {
                end = cursor;
            }
        }
        if bytes.get(end).is_some_and(u8::is_ascii_alphanumeric) {
            return None;
        }
        Some((start, end))
    })
}

/// Conservative scan for any canonical id embedded in persisted text
/// (`extract_upload_ids`, `src/upload_handler.py:83-87`). Cleanup uses this
/// deliberately broad scan: keeping an extra upload is safer than deleting a
/// referenced one.
#[must_use]
pub fn extract_upload_ids(value: &str) -> BTreeSet<String> {
    id_spans(value)
        .map(|(start, end)| value[start..end].to_owned())
        .collect()
}

fn ends_with_ascii(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len() && &haystack[haystack.len() - needle.len()..] == needle
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

fn internal_url_before(bytes: &[u8], start: usize) -> bool {
    ends_with_ascii(&bytes[..start], b"odysseus://attachment/")
        || ends_with_ascii(&bytes[..start], b"/api/upload/")
}

fn internal_url_after(bytes: &[u8], end: usize) -> bool {
    match bytes.get(end) {
        None => true,
        Some(b'.') => bytes
            .get(end + 1)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric()),
        Some(byte) => matches!(
            byte,
            b' ' | b'\t'
                | b'\n'
                | b'\r'
                | b'"'
                | b'\''
                | b'<'
                | b'>'
                | b'['
                | b']'
                | b'('
                | b')'
                | b'{'
                | b'}'
                | b','
                | b';'
                | b'!'
                | b'?'
                | b':'
                | b'&'
                | b'#'
        ),
    }
}

fn quoted_upload_id_before(bytes: &[u8], start: usize) -> bool {
    ends_with_ascii(&bytes[..start], b"upload_id=\"")
        || ends_with_ascii(&bytes[..start], b"upload_id='")
}

fn in_pdf_source_comment(bytes: &[u8], start: usize) -> bool {
    let before = &bytes[..start];
    let Some(open) = before.windows(4).rposition(|window| window == b"<!--") else {
        return false;
    };
    let closed_after_open = before[open..].windows(3).any(|window| window == b"-->");
    if closed_after_open {
        return false;
    }
    let comment = &before[open..];
    contains_ascii_case_insensitive(comment, b"pdf_source")
        || contains_ascii_case_insensitive(comment, b"pdf_form_source")
}

fn attachment_id_before(bytes: &[u8], start: usize) -> bool {
    let before = &bytes[..start];
    if !ends_with_ascii_case_insensitive(before, b"id=") {
        return false;
    }
    let Some(open) = before
        .windows(b"[Attachment:".len())
        .rposition(|window| window.eq_ignore_ascii_case(b"[Attachment:"))
    else {
        return false;
    };
    !before[open..]
        .iter()
        .any(|byte| matches!(byte, b'\n' | b'\r' | b']'))
}

fn ends_with_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.len() >= needle.len()
        && haystack[haystack.len() - needle.len()..].eq_ignore_ascii_case(needle)
}

fn attachment_id_after(bytes: &[u8], end: usize) -> bool {
    let mut cursor = end;
    while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
        cursor += 1;
    }
    matches!(bytes.get(cursor), Some(b'|' | b']'))
}

/// Extracts only *explicit* internal upload references from a persisted text
/// value (`extract_internal_upload_ids`, `src/upload_handler.py:90-114`).
///
/// Recognized forms are `odysseus://attachment/<id>`, `/api/upload/<id>`, a
/// quoted `upload_id` inside a PDF source comment, and `id=<id>` on an
/// `[Attachment: …]` line. An arbitrary 32-hex checksum in ordinary prose is
/// deliberately not reserved. Callers with structured values pass each nested
/// string through this function, as Python walks nested dicts and lists.
#[must_use]
pub fn extract_internal_upload_ids(value: &str) -> BTreeSet<String> {
    let bytes = value.as_bytes();
    let mut found = BTreeSet::new();
    for (start, end) in id_spans(value) {
        let is_explicit = (internal_url_before(bytes, start) && internal_url_after(bytes, end))
            || (quoted_upload_id_before(bytes, start) && in_pdf_source_comment(bytes, start))
            || (attachment_id_before(bytes, start) && attachment_id_after(bytes, end));
        if is_explicit {
            found.insert(value[start..end].to_owned());
        }
    }
    found
}

/// The minimal stored fact a reservation needs: who owns the upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredUpload {
    /// Stored owner; `None` is the legacy unowned scope.
    pub owner: Option<String>,
}

/// All reference ids that were successfully reserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    ids: BTreeSet<UploadId>,
}

impl Reservation {
    /// The reserved ids, sorted canonically.
    #[must_use]
    pub const fn ids(&self) -> &BTreeSet<UploadId> {
        &self.ids
    }
}

/// Why a write must be aborted instead of persisting a reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceError {
    /// The extracted id is not canonical.
    Invalid(String),
    /// A referenced upload is gone from the live index or disk. Never replace
    /// it with a placeholder.
    Missing(String),
    /// A referenced upload belongs to another owner.
    OwnerMismatch(String),
}

impl ReferenceError {
    /// 400 for a malformed id, 404 for a missing or foreign upload (which must
    /// not confirm existence to another owner).
    #[must_use]
    pub const fn status(&self) -> PolicyStatus {
        match self {
            Self::Invalid(_) => PolicyStatus::BadRequest,
            Self::Missing(_) | Self::OwnerMismatch(_) => PolicyStatus::NotFound,
        }
    }
}

impl Display for ReferenceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(id) => write!(formatter, "invalid upload reference: {id}"),
            Self::Missing(id) => write!(formatter, "referenced upload no longer exists: {id}"),
            Self::OwnerMismatch(id) => {
                write!(
                    formatter,
                    "referenced upload is not owned by the caller: {id}"
                )
            }
        }
    }
}

impl Error for ReferenceError {}

/// Reserves canonical ids from a trusted structured reference field, with an
/// injected index lookup (`reserve_upload_ids`, `src/upload_handler.py:136-160`).
///
/// The lookup must consult the *live* index and confirm the file exists; a
/// missing upload is a hard error. Callers may not commit the write on `Err`.
///
/// # Errors
///
/// Returns [`ReferenceError::Invalid`] for a non-canonical id,
/// [`ReferenceError::Missing`] when the lookup finds no live upload, and
/// [`ReferenceError::OwnerMismatch`] when the stored owner differs.
pub fn reserve_references<F>(
    referenced: &BTreeSet<String>,
    owner: Option<&str>,
    mut lookup: F,
) -> Result<Reservation, ReferenceError>
where
    F: FnMut(&str) -> Option<StoredUpload>,
{
    let mut reserved = BTreeSet::new();
    for candidate in referenced {
        let Some(id) = parse_upload_id(candidate) else {
            return Err(ReferenceError::Invalid(candidate.clone()));
        };
        let Some(stored) = lookup(id.as_str()) else {
            return Err(ReferenceError::Missing(candidate.clone()));
        };
        if stored.owner.as_deref() != owner {
            return Err(ReferenceError::OwnerMismatch(candidate.clone()));
        }
        reserved.insert(id);
    }
    Ok(Reservation { ids: reserved })
}

/// Extracts explicit references from several persisted text values, then
/// reserves them (`reserve_upload_references`, `src/upload_handler.py:117-133`).
///
/// # Errors
///
/// Propagates every [`ReferenceError`] from [`reserve_references`].
pub fn reserve_upload_references<F>(
    texts: &[&str],
    owner: Option<&str>,
    lookup: F,
) -> Result<Reservation, ReferenceError>
where
    F: FnMut(&str) -> Option<StoredUpload>,
{
    let referenced: BTreeSet<String> = texts
        .iter()
        .flat_map(|text| extract_internal_upload_ids(text))
        .collect();
    reserve_references(&referenced, owner, lookup)
}

// ─── Reference-safe cleanup ─────────────────────────────────────────────────

/// Whether the live `uploads.json` was parsed successfully and could be trusted
/// for destructive work (`_load_upload_index(fail_on_error=True)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexIntegrity {
    /// The live index was read and validated.
    Verified,
    /// Missing, corrupt, or unreadable: cleanup must not run.
    Unverified,
}

/// Result of the persisted-reference discovery scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceSnapshot {
    /// Discovery completed with these canonical ids and checksums.
    Complete {
        /// Canonical upload ids still referenced.
        ids: BTreeSet<String>,
        /// Checksums still referenced.
        hashes: BTreeSet<String>,
    },
    /// Discovery raised, so the reference set is incomplete.
    Unavailable,
}

/// One index row for a cleanup candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupIndexRow<'a> {
    /// Storage key in `uploads.json`.
    pub key: &'a str,
    /// Upload id stored in the row.
    pub id: &'a str,
    /// Caller-canonicalized absolute path (realpath + normcase).
    pub path: &'a str,
    /// Stored owner.
    pub owner: Option<&'a str>,
    /// Exact stored checksum from `hash` or `checksum_sha256`.
    pub checksum: Option<&'a str>,
    /// `true` when every lifecycle timestamp parsed successfully.
    pub lifecycle_complete: bool,
    /// `true` when a lifecycle timestamp is at or after the cutoff.
    pub recently_active: bool,
}

/// Why an individual candidate was retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The file name is not a canonical upload id.
    InvalidId,
    /// The candidate resolves outside the upload root.
    OutsideUploadRoot,
    /// No authoritative index row describes this file.
    NoAuthoritativeRows,
    /// Rows disagree on id/path, owner, or checksum.
    ConflictingRows,
    /// A matching row lacks an owner, checksum, or lifecycle timestamps.
    IncompleteRow,
    /// A persisted reference still names the upload.
    Referenced,
    /// Recorded activity falls inside the retention window.
    RecentlyActive,
}

/// Why the whole cleanup operation must be degraded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableReason {
    /// The live index could not be verified.
    IndexIntegrity,
    /// Persisted references could not be fully discovered.
    ReferenceDiscovery,
}

/// What the cleanup route must do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CleanupVerdict {
    /// Remove these index rows, then the bytes.
    Delete {
        /// Storage keys to remove from the index.
        keys: Vec<String>,
    },
    /// Retain this candidate for the given reason.
    Keep(SkipReason),
    /// Answer 503 and do not delete anything.
    Unavailable(UnavailableReason),
}

impl CleanupVerdict {
    /// 503 only for an integrity/snapshot failure; a skip is a successful no-op.
    #[must_use]
    pub const fn status(&self) -> PolicyStatus {
        match self {
            Self::Unavailable(_) => PolicyStatus::Unavailable,
            Self::Delete { .. } | Self::Keep(_) => PolicyStatus::Ok,
        }
    }
}

/// Decides whether one expired candidate may be removed, given injected
/// integrity and reference facts (`cleanup_old_uploads`,
/// `src/upload_handler.py:501-677`; route mapping in
/// `routes/upload_routes.py:329-340`).
///
/// Unknown state fails closed in two distinct ways: an unverified index or an
/// incomplete reference snapshot yields [`CleanupVerdict::Unavailable`] (a
/// 503-equivalent for the whole request), while an ambiguous individual row
/// merely retains that candidate. No partial sweep is ever authorized.
#[must_use]
pub fn cleanup_verdict(
    integrity: IndexIntegrity,
    snapshot: &ReferenceSnapshot,
    candidate_id: &str,
    candidate_path: &str,
    rows: &[CleanupIndexRow<'_>],
) -> CleanupVerdict {
    if integrity == IndexIntegrity::Unverified {
        return CleanupVerdict::Unavailable(UnavailableReason::IndexIntegrity);
    }
    let ReferenceSnapshot::Complete { ids, hashes } = snapshot else {
        return CleanupVerdict::Unavailable(UnavailableReason::ReferenceDiscovery);
    };
    if !is_valid_upload_id(candidate_id) {
        return CleanupVerdict::Keep(SkipReason::InvalidId);
    }

    let mut keys = Vec::new();
    let mut owners = BTreeSet::new();
    let mut checksums = BTreeSet::new();
    let mut recently_active = false;
    for row in rows {
        let same_id = row.id == candidate_id;
        let same_path = row.path == candidate_path;
        if !same_id && !same_path {
            continue;
        }
        if same_id != same_path {
            return CleanupVerdict::Keep(SkipReason::ConflictingRows);
        }
        let Some(owner) = row.owner.filter(|owner| !owner.is_empty()) else {
            return CleanupVerdict::Keep(SkipReason::IncompleteRow);
        };
        let Some(checksum) = row.checksum.filter(|checksum| !checksum.is_empty()) else {
            return CleanupVerdict::Keep(SkipReason::IncompleteRow);
        };
        if !row.lifecycle_complete {
            return CleanupVerdict::Keep(SkipReason::IncompleteRow);
        }
        owners.insert(owner);
        checksums.insert(checksum);
        recently_active |= row.recently_active;
        keys.push(row.key.to_owned());
    }

    if keys.is_empty() {
        return CleanupVerdict::Keep(SkipReason::NoAuthoritativeRows);
    }
    if owners.len() > 1 || checksums.len() > 1 {
        return CleanupVerdict::Keep(SkipReason::ConflictingRows);
    }
    let referenced = ids.contains(candidate_id)
        || rows.iter().any(|row| {
            ids.contains(row.id)
                || row
                    .checksum
                    .is_some_and(|checksum| hashes.contains(checksum))
        });
    if referenced {
        return CleanupVerdict::Keep(SkipReason::Referenced);
    }
    if recently_active {
        return CleanupVerdict::Keep(SkipReason::RecentlyActive);
    }
    CleanupVerdict::Delete { keys }
}
