//! Pure gallery policy decisions.
//!
//! Ported from `routes/gallery/gallery_routes.py` and `routes/gallery/gallery_helpers.py`.
//! Everything here is a decision over already-parsed values: no network, no
//! clock, no database, and no image decoding. The IO-bearing parts (saving the
//! upload, resolving an endpoint row, issuing the proxy request) belong to the
//! crates that own those resources; they must call these functions rather than
//! re-implementing the rules.
//!
//! The invariants worth calling out:
//!
//! * SHA-256 de-duplication is scoped to the owner. A caller can never learn
//!   whether somebody else uploaded the same bytes.
//! * A proxy target must resolve to a *registered* image endpoint row. The
//!   caller's privilege (including admin) never widens that set.
//! * The upload cap is exactly 100 MiB (`100 * 1024 * 1024` bytes).
//! * EXIF is stripped from image bytes prepared for serving; video files have
//!   no EXIF to extract at all.
//! * Tag cleanup is deterministic and case-folds with Python's `str.lower()`.

#![deny(missing_docs)]

/// Exact gallery upload cap in bytes: 100 MiB.
///
/// Python: `GALLERY_UPLOAD_MAX_BYTES = read_byte_limit_env(
/// "ODYSSEUS_GALLERY_UPLOAD_MAX_BYTES", 100 * 1024 * 1024)`; a payload is
/// accepted when its length is `<=` this value and rejected at `+ 1`.
pub const GALLERY_UPLOAD_MAX_BYTES: u64 = 100 * 1024 * 1024;

/// Maximum number of AI tags kept from a model response (`tags[:30]`).
pub const MAX_AI_TAGS: usize = 30;

/// Gallery path suffixes a proxy is allowed to append to a validated base URL.
///
/// Python's `_GALLERY_ENDPOINT_PATHS`. A path outside this set is never
/// spliced into an outbound request, no matter where it came from.
pub const GALLERY_ENDPOINT_PATHS: &[&str] = &[
    "/images/edits",
    "/images/generations",
    "/images/harmonize",
    "/images/img2img",
    "/images/inpaint",
    "/images/upscale",
    "/images/variations",
    "/sdapi/v1/img2img",
];

// ─────────────────────────────────────────────────────────────────────────────
// Upload: media kind, size cap, EXIF decision, owner-scoped dedupe
// ─────────────────────────────────────────────────────────────────────────────

/// How an uploaded gallery file is classified by its filename extension.
///
/// Python computes the extension with
/// `filename.rsplit(".", 1)[-1].lower()` and falls back to `"png"` when the
/// name has no dot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    /// `png`, `jpg`, `jpeg`, `webp` or `gif`.
    Image,
    /// `mp4`, `mov`, `webm`, `mkv` or `m4v`.
    Video,
    /// Any other extension; the upload is refused.
    Unsupported,
}

/// What to do with EXIF metadata for a media kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExifDecision {
    /// Read EXIF for the gallery row, then strip it from image bytes prepared
    /// for serving (`ImageOps.exif_transpose` drops the EXIF view when PIL
    /// re-encodes the image).
    Strip,
    /// No EXIF handling at all. Python sets `exif = {}` for videos, whose
    /// containers PIL cannot parse.
    Skip,
}

/// Lifecycle state of a stored gallery row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordState {
    /// Row participates in queries and de-duplication.
    Active,
    /// Trashed row; ignored by de-duplication.
    Inactive,
}

/// The minimal stored-row shape the de-duplication check needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoredImage<'a> {
    /// Stable row id, returned to the caller on a duplicate.
    pub id: &'a str,
    /// Stored filename, returned to the caller on a duplicate.
    pub filename: &'a str,
    /// Hex-encoded SHA-256 digest of the stored bytes.
    pub file_hash: &'a str,
    /// Row owner. `None` is the shared / single-user row.
    pub owner: Option<&'a str>,
    /// Whether the row is still active.
    pub state: RecordState,
}

/// Outcome of comparing a payload length with the exact upload cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeDecision {
    /// `len <= GALLERY_UPLOAD_MAX_BYTES`.
    WithinCap,
    /// `len > GALLERY_UPLOAD_MAX_BYTES`; the upload must be refused.
    TooLarge {
        /// The exact cap in bytes.
        limit: u64,
        /// The rejected payload length in bytes.
        actual: u64,
    },
}

/// Overall decision for a gallery upload, in Python's check order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadDecision<'a> {
    /// Store the file and handle EXIF according to `exif`.
    Accept {
        /// EXIF handling selected from the media kind.
        exif: ExifDecision,
    },
    /// A same-hash row owned by the caller already exists.
    Duplicate {
        /// Existing row id (leaked only to its own owner).
        id: &'a str,
        /// Existing filename (leaked only to its own owner).
        filename: &'a str,
    },
    /// The payload exceeds the exact byte cap.
    TooLarge {
        /// The exact cap in bytes.
        limit: u64,
        /// The rejected payload length in bytes.
        actual: u64,
    },
    /// The filename extension is neither a supported image nor a video.
    Unsupported,
}

/// Classify an upload by filename extension (case-insensitive).
#[must_use]
pub fn classify_media(filename: &str) -> MediaKind {
    let extension = filename
        .rsplit_once('.')
        .map_or("png", |(_, ext)| ext)
        .to_ascii_lowercase();
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "gif" => MediaKind::Image,
        "mp4" | "mov" | "webm" | "mkv" | "m4v" => MediaKind::Video,
        _ => MediaKind::Unsupported,
    }
}

/// Select EXIF handling for a media kind.
#[must_use]
pub fn exif_decision(kind: MediaKind) -> ExifDecision {
    match kind {
        MediaKind::Image => ExifDecision::Strip,
        MediaKind::Video | MediaKind::Unsupported => ExifDecision::Skip,
    }
}

/// Compare a payload length with the exact 100 MiB cap.
#[must_use]
pub fn check_upload_size(byte_len: u64) -> SizeDecision {
    if byte_len > GALLERY_UPLOAD_MAX_BYTES {
        SizeDecision::TooLarge {
            limit: GALLERY_UPLOAD_MAX_BYTES,
            actual: byte_len,
        }
    } else {
        SizeDecision::WithinCap
    }
}

/// Find the active row that makes `file_hash` a duplicate for `owner`.
///
/// The owner is part of the key: with `owner = Some(user)` only that user's
/// rows match, so a caller can never probe another owner's uploads. With
/// `owner = None` (Python's auth-disabled single-user mode) the query is not
/// owner-filtered. Inactive rows never match.
#[must_use]
pub fn find_duplicate<'a>(
    rows: &'a [StoredImage<'a>],
    file_hash: &str,
    owner: Option<&str>,
) -> Option<&'a StoredImage<'a>> {
    rows.iter().find(|row| {
        row.state == RecordState::Active
            && row.file_hash == file_hash
            && owner.is_none_or(|user| row.owner == Some(user))
    })
}

/// Decide an upload in Python's order: size cap, owner-scoped duplicate, then
/// supported media type.
#[must_use]
pub fn upload_decision<'a>(
    byte_len: u64,
    file_hash: &str,
    filename: &str,
    owner: Option<&str>,
    rows: &'a [StoredImage<'a>],
) -> UploadDecision<'a> {
    if let SizeDecision::TooLarge { limit, actual } = check_upload_size(byte_len) {
        return UploadDecision::TooLarge { limit, actual };
    }
    if let Some(existing) = find_duplicate(rows, file_hash, owner) {
        return UploadDecision::Duplicate {
            id: existing.id,
            filename: existing.filename,
        };
    }
    match classify_media(filename) {
        MediaKind::Unsupported => UploadDecision::Unsupported,
        kind => UploadDecision::Accept {
            exif: exif_decision(kind),
        },
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Image proxy: registered-endpoint-only target resolution
// ─────────────────────────────────────────────────────────────────────────────

/// Endpoint model family. Only image endpoints are proxy targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointModel {
    /// An image generation / editing endpoint.
    Image,
    /// Any other model family; never a gallery proxy target.
    Other,
}

/// Whether an endpoint row is enabled for use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    /// Available.
    Enabled,
    /// Disabled; invisible to the proxy.
    Disabled,
}

/// An endpoint row as seen by the proxy registration check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageEndpoint<'a> {
    /// Row owner. `None` is a shared row visible to every caller.
    pub owner: Option<&'a str>,
    /// Canonical base URL from the DB row, never from the request body.
    pub base_url: &'a str,
    /// Model family of the row.
    pub model: EndpointModel,
    /// Enabled state of the row.
    pub state: EndpointState,
}

/// The caller's privilege. Deliberately *not* used to widen endpoint
/// visibility: admins pass the same registration check as everybody else.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRole {
    /// An administrator.
    Admin,
    /// A regular user.
    User,
}

/// Result of resolving a requested base to a registered endpoint row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyTargetDecision<'a> {
    /// The requested base matched a visible, enabled image endpoint; use the
    /// row's canonical base URL for the outbound request.
    Registered {
        /// Canonical base URL taken from the DB row.
        base_url: &'a str,
    },
    /// No matching registered endpoint: the proxy must refuse (HTTP 403).
    Unregistered,
}

/// Reason a path could not be appended to a proxy base.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointPathError {
    /// The path is not in [`GALLERY_ENDPOINT_PATHS`].
    UnregisteredPath,
}

/// Normalize an endpoint base the same way as Python's
/// `_normalize_image_endpoint_base`: trim, drop trailing slashes, then drop a
/// trailing `/v1`.
fn normalize_endpoint_base(base: &str) -> &str {
    let base = base.trim().trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    base.trim_end_matches('/')
}

/// Mirror Python's `owner_filter(..., include_shared=True)`: a named viewer
/// sees their own rows plus shared rows; a `None` viewer (single-user mode)
/// sees all rows.
fn endpoint_visible_to(endpoint_owner: Option<&str>, viewer: Option<&str>) -> bool {
    viewer.is_none_or(|user| endpoint_owner.is_none_or(|owner| owner == user))
}

/// Resolve a client-supplied endpoint base to a registered image endpoint.
///
/// Only active, visible, enabled *image* rows count. The caller's role is
/// intentionally ignored: an admin supplying an unregistered URL is refused
/// exactly like a regular user. When several rows match, the viewer's own row
/// wins over a shared one (Python `_visible_image_endpoint_for_base`).
#[must_use]
pub fn resolve_proxy_target<'a>(
    endpoints: &'a [ImageEndpoint<'a>],
    requested_base: &str,
    viewer: Option<&str>,
    _role: CallerRole,
) -> ProxyTargetDecision<'a> {
    let target = normalize_endpoint_base(requested_base);
    if target.is_empty() {
        return ProxyTargetDecision::Unregistered;
    }

    let mut fallback: Option<&'a ImageEndpoint<'a>> = None;
    for endpoint in endpoints {
        if endpoint.model != EndpointModel::Image || endpoint.state == EndpointState::Disabled {
            continue;
        }
        if !endpoint_visible_to(endpoint.owner, viewer) {
            continue;
        }
        if normalize_endpoint_base(endpoint.base_url) != target {
            continue;
        }
        if let Some(user) = viewer
            && endpoint.owner == Some(user)
        {
            return ProxyTargetDecision::Registered {
                base_url: endpoint.base_url.trim_end_matches('/'),
            };
        }
        if fallback.is_none() {
            fallback = Some(endpoint);
        }
    }

    match fallback {
        Some(endpoint) => ProxyTargetDecision::Registered {
            base_url: endpoint.base_url.trim_end_matches('/'),
        },
        None => ProxyTargetDecision::Unregistered,
    }
}

/// Append a pre-approved path suffix to a validated base URL.
///
/// Python's `_join_checked_gallery_endpoint`: a path outside the allowlist is
/// refused rather than concatenated, so no user-controlled string can steer
/// the outbound request.
///
/// # Errors
///
/// Returns [`EndpointPathError::UnregisteredPath`] when `path` is not in
/// [`GALLERY_ENDPOINT_PATHS`].
pub fn join_checked_endpoint(base: &str, path: &str) -> Result<String, EndpointPathError> {
    if !GALLERY_ENDPOINT_PATHS.contains(&path) {
        return Err(EndpointPathError::UnregisteredPath);
    }
    Ok(format!("{base}{path}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Tags: AI output cleanup, deterministic user-tag dedupe, clear
// ─────────────────────────────────────────────────────────────────────────────

/// Which tag field a clear operation wipes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagField {
    /// The user-supplied `tags` field.
    User,
    /// The model-supplied `ai_tags` field.
    Ai,
}

/// The two tag fields of a gallery row.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TagState {
    /// Comma-separated user tags, preserving user casing.
    pub user_tags: String,
    /// Comma-separated AI-suggested tags, lowercased by the model step.
    pub ai_tags: String,
}

/// Result of the one-shot user-tag de-duplication pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DedupeResult {
    /// Tag state after the pass (only `user_tags` can change).
    pub state: TagState,
    /// Number of user tags dropped.
    pub tags_removed: usize,
}

/// Split a comma-separated tag field like Python: strip each part, drop empty
/// parts, preserve original casing and order.
fn split_tags(raw: &str) -> impl Iterator<Item = &str> {
    raw.split(',').map(str::trim).filter(|tag| !tag.is_empty())
}

/// Python comparison key: `str.lower()` (not Unicode full case-folding).
fn tag_key(tag: &str) -> String {
    tag.to_lowercase()
}

/// Clean a model's comma-separated tag response: strip, lowercase, keep the
/// first [`MAX_AI_TAGS`] non-empty tags, join with `", "`.
#[must_use]
pub fn ai_tags_from_model_output(raw: &str) -> String {
    split_tags(raw)
        .take(MAX_AI_TAGS)
        .map(tag_key)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keep user tags that are neither already present (case-insensitively) nor
/// present in the AI tag set. Original casing and first-seen order survive.
fn clean_user_tags(user_raw: &str, ai_keys: &std::collections::BTreeSet<String>) -> String {
    let mut seen = std::collections::BTreeSet::new();
    split_tags(user_raw)
        .filter(|tag| {
            let key = tag_key(tag);
            !ai_keys.contains(&key) && seen.insert(key)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Apply a PATCH to the user tags: drop tags already in `ai_tags` and
/// de-duplicate case-insensitively, regardless of whether `ai_tags` is empty.
#[must_use]
pub fn patch_user_tags(state: &TagState, new_user_tags: &str) -> TagState {
    let ai_keys: std::collections::BTreeSet<String> =
        split_tags(&state.ai_tags).map(tag_key).collect();
    TagState {
        user_tags: clean_user_tags(new_user_tags, &ai_keys),
        ai_tags: state.ai_tags.clone(),
    }
}

/// One-shot de-duplication pass. Python skips a row entirely when `ai_tags`
/// is empty, so an all-AI-free row keeps its user tags byte-for-byte.
#[must_use]
pub fn dedupe_tags(state: &TagState) -> DedupeResult {
    let ai_keys: std::collections::BTreeSet<String> =
        split_tags(&state.ai_tags).map(tag_key).collect();
    if ai_keys.is_empty() {
        return DedupeResult {
            state: state.clone(),
            tags_removed: 0,
        };
    }
    let original_count = split_tags(&state.user_tags).count();
    let cleaned = clean_user_tags(&state.user_tags, &ai_keys);
    let cleaned_count = split_tags(&cleaned).count();
    DedupeResult {
        state: TagState {
            user_tags: cleaned,
            ai_tags: state.ai_tags.clone(),
        },
        tags_removed: original_count - cleaned_count,
    }
}

/// Clear one tag field, leaving the other untouched.
#[must_use]
pub fn clear_tags(state: &TagState, field: TagField) -> TagState {
    match field {
        TagField::User => TagState {
            user_tags: String::new(),
            ai_tags: state.ai_tags.clone(),
        },
        TagField::Ai => TagState {
            user_tags: state.user_tags.clone(),
            ai_tags: String::new(),
        },
    }
}
