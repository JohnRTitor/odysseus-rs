//! More pure upload/chat-attachment decisions, ported from `src/upload_handler.py`,
//! `routes/upload_routes.py`, `src/document_processor.py`, `src/chat_handler.py`,
//! `src/chat_helpers.py` and `services/youtube/youtube_handler.py`.
//!
//! This module complements [`crate::upload_policy`]. Like that module it owns no
//! clock, no filesystem handle, no socket, no random generator and no image
//! decoder: every fact is supplied by the caller and every result is a decision
//! the caller applies. In particular, "path confinement" is decided from paths
//! the caller has already canonicalized; a missing canonicalization is a refusal,
//! never a fallback to the untrusted spelling.
//!
//! The security-critical decisions pinned here are:
//!
//! 1. Upload admission counts genuine prior events, not the current batch, and
//!    refuses both the 3-event burst cap and the 60-file sliding window.
//! 2. A user-edited caption always outranks a cached or freshly generated model
//!    caption, even when its text starts with `[`.
//! 3. Document text shares one exact 24 000-character inline budget; overflow
//!    is truncated (or explicitly marked omitted) deterministically.
//! 4. Every attachment path must be canonical and a strict descendant of the
//!    upload root; an escaping path is refused before any bytes are read.
//! 5. A non-vision model gets a visible VL fallback decision. Images are never
//!    dropped silently: when vision is disabled the caller is told how many
//!    media parts were withheld.
//! 6. An owner mismatch on an upload returns a 404-equivalent, never a 403.

#![deny(missing_docs)]

use std::{
    cmp::Reverse,
    fmt::Write,
    path::{Component, Path, PathBuf},
};

/// Maximum genuine recent upload events before a route is refused (429).
pub const MAX_CONCURRENT_UPLOADS: usize = 3;

/// Window used by the burst guard (`count_recent_uploads`, `src/upload_handler.py:201`).
pub const CONCURRENCY_WINDOW_SECS: f64 = 10.0;

/// Authoritative per-IP, per-minute file cap (`src/upload_handler.py:226`).
pub const UPLOAD_RATE_LIMIT: usize = 60;

/// Sliding-window length for [`UPLOAD_RATE_LIMIT`], in seconds.
pub const UPLOAD_RATE_WINDOW_SECS: f64 = 60.0;

/// Shared budget for inlined document text (`src/document_processor.py:15`).
pub const MAX_INLINE_ATTACHMENT_CHARS: usize = 24_000;

/// Smallest slice worth inlining before an attachment is marked omitted.
pub const MIN_INLINE_ATTACHMENT_SLICE: usize = 500;

/// Cache directory name under the upload root (`routes/upload_routes.py:420`).
pub const VISION_CACHE_DIR: &str = ".vision";

/// Cap on the plain transcript text (`services/youtube/youtube_handler.py:141`).
pub const MAX_TRANSCRIPT_CHARS: usize = 8_000;

/// Point at which timestamped transcript context falls back to plain text.
pub const MAX_TRANSCRIPT_CONTEXT_CHARS: usize = 12_000;

/// Maximum number of comments considered (`services/youtube/youtube_handler.py:208`).
pub const MAX_COMMENTS: usize = 25;

/// Cap on formatted comment context.
pub const MAX_COMMENT_CONTEXT_CHARS: usize = 4_000;

/// Instruction inserted ahead of `YouTube` context when at least one video is
/// recognized (`services/youtube/youtube_handler.py:21-28`).
pub const YOUTUBE_INSTRUCTION_PROMPT: &str = "When the user shares a YouTube video, respond with a structured breakdown:\n\n1. **Summary** — Concise overview of the video's content and main thesis (2-4 sentences)\n2. **Key Points** — Bullet list of the most important topics, arguments, or moments\n3. **Notable Timestamps** — If timestamps are available from the transcript, highlight 3-5 interesting moments with their approximate timestamps (e.g. \"03:45 — discusses X\")\n4. **Audience Reception** — If comments are available, summarize what viewers think: general sentiment, top reactions, any debate or controversy\n\nKeep it conversational and concise. Do NOT web search for this video — use only the transcript and comments provided.";

// ─── Shared status vocabulary ───────────────────────────────────────────────

/// HTTP-equivalent status number. Mapping it to a response is the web layer's job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionStatus {
    /// The operation may proceed.
    Ok,
    /// Validation failed.
    BadRequest,
    /// No identity at all; decided before any resource lookup.
    Forbidden,
    /// The resource is absent or belongs to somebody else.
    NotFound,
    /// A rate or concurrency cap was reached.
    TooManyRequests,
}

impl DecisionStatus {
    /// The numeric HTTP status for this decision.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        match self {
            Self::Ok => 200,
            Self::BadRequest => 400,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::TooManyRequests => 429,
        }
    }
}

/// Whether the caller acts with administrator authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privilege {
    /// The caller's own resources only.
    Caller,
    /// Authority explicitly granted by the auth layer.
    Administrator,
}

impl Privilege {
    /// `true` only for [`Privilege::Administrator`].
    #[must_use]
    pub const fn is_administrator(self) -> bool {
        matches!(self, Self::Administrator)
    }
}

/// Outcome of the owner gate on an upload, its vision cache or gallery row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerAccess {
    /// The caller may read the resource.
    Allowed,
    /// Authentication is configured but the caller has no identity.
    Unauthenticated,
    /// The resource exists but is owned by somebody else.
    OwnerMismatch,
}

impl OwnerAccess {
    /// 404 for an owner mismatch; a 403 would confirm the resource exists.
    #[must_use]
    pub const fn status(self) -> DecisionStatus {
        match self {
            Self::Allowed => DecisionStatus::Ok,
            Self::Unauthenticated => DecisionStatus::Forbidden,
            Self::OwnerMismatch => DecisionStatus::NotFound,
        }
    }

    /// `true` only when the caller may actually read the bytes.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Port of the owner gate in `routes/upload_routes.py:370-378` and
/// `routes/upload_routes.py:463-467,509-513`, shared by download, vision and
/// caption-editing routes.
#[must_use]
pub fn owner_access(
    auth_configured: bool,
    current_user: Option<&str>,
    object_owner: Option<&str>,
    privilege: Privilege,
) -> OwnerAccess {
    if !auth_configured {
        return OwnerAccess::Allowed;
    }
    let Some(user) = current_user else {
        return OwnerAccess::Unauthenticated;
    };
    if privilege.is_administrator() || object_owner == Some(user) {
        return OwnerAccess::Allowed;
    }
    OwnerAccess::OwnerMismatch
}

// ─── T1001 — multipart admission ────────────────────────────────────────────

/// Why a multipart request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionRejection {
    /// The request carried no files (`routes/upload_routes.py:266`).
    EmptyBatch,
    /// Three or more genuine recent upload events for this IP.
    TooManyConcurrent,
    /// The batch would push this IP past the 60-file sliding window.
    RateLimitExceeded,
}

impl AdmissionRejection {
    /// 400 for an empty batch, 429 for either throttle.
    #[must_use]
    pub const fn status(self) -> DecisionStatus {
        match self {
            Self::EmptyBatch => DecisionStatus::BadRequest,
            Self::TooManyConcurrent | Self::RateLimitExceeded => DecisionStatus::TooManyRequests,
        }
    }
}

/// Pure admission outcome for a multipart upload request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Admission {
    /// All files in the batch may be saved.
    Admitted,
    /// The request must be refused without saving any file.
    Rejected(AdmissionRejection),
}

impl Admission {
    /// 200 or the rejection's status.
    #[must_use]
    pub const fn status(self) -> DecisionStatus {
        match self {
            Self::Admitted => DecisionStatus::Ok,
            Self::Rejected(rejection) => rejection.status(),
        }
    }
}

/// Number of observed events strictly newer than `now - window`.
///
/// This is `count_recent_uploads` (`src/upload_handler.py:201-210`): the caller
/// supplies the instants, so no clock is read here.
#[must_use]
pub fn count_in_window(events: &[f64], now: f64, window: f64) -> usize {
    let cutoff = now - window;
    events.iter().filter(|&&event| event > cutoff).count()
}

/// Decides the last multipart endpoint's admission in one step
/// (`routes/upload_routes.py:266-286`, `src/upload_handler.py:1205-1225`).
///
/// The burst guard counts only prior events: a batch of ten must not count
/// itself as ten concurrent uploads (issue #1346). The sliding window checks
/// the whole batch up front so a partially saved batch cannot be rejected
/// halfway through.
#[must_use]
pub fn admission_decision(events: &[f64], now: f64, batch_files: usize) -> Admission {
    if batch_files == 0 {
        return Admission::Rejected(AdmissionRejection::EmptyBatch);
    }
    let recent = count_in_window(events, now, CONCURRENCY_WINDOW_SECS);
    if recent >= MAX_CONCURRENT_UPLOADS {
        return Admission::Rejected(AdmissionRejection::TooManyConcurrent);
    }
    let rate_count = count_in_window(events, now, UPLOAD_RATE_WINDOW_SECS);
    if rate_count.saturating_add(batch_files) > UPLOAD_RATE_LIMIT {
        return Admission::Rejected(AdmissionRejection::RateLimitExceeded);
    }
    Admission::Admitted
}

// ─── Attachment classification and T1003 — gallery promotion ───────────────

/// How an attachment is carried into model content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentMedia {
    /// Native image block (`image_url`).
    Image,
    /// Native audio block.
    Audio,
    /// Text extracted from a document and inlined into the text block.
    Document,
    /// A file with no usable inline representation.
    Opaque,
}

const IMAGE_EXTENSIONS: [&str; 5] = ["png", "jpg", "jpeg", "webp", "gif"];
const IMAGE_MIMES: [&str; 5] = [
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
];
const AUDIO_EXTENSIONS: [&str; 5] = ["webm", "wav", "mp3", "m4a", "ogg"];
const AUDIO_MIMES: [&str; 5] = [
    "audio/webm",
    "audio/wav",
    "audio/mpeg",
    "audio/mp4",
    "audio/ogg",
];
const DOCUMENT_EXTENSIONS: [&str; 36] = [
    "pdf", "docx", "xlsx", "pptx", "xls", "epub", "txt", "py", "js", "html", "htm", "css", "json",
    "md", "csv", "log", "xml", "yml", "yaml", "nix", "sql", "sh", "bash", "c", "cpp", "h", "java",
    "go", "rs", "php", "rb", "ts", "jsx", "tsx", "doc", "odt",
];
const DOCUMENT_MIMES: [&str; 8] = [
    "application/pdf",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    "application/vnd.ms-excel",
    "application/epub+zip",
    "text/plain",
    "text/markdown",
];

/// Mirrors `is_image_file`/`is_audio_file`/`is_document_file`
/// (`src/upload_handler.py:300-346`), extension first, then exact MIME.
#[must_use]
pub fn classify_attachment(name: &str, mime: &str) -> AttachmentMedia {
    let extension = extension_lower(name);
    if IMAGE_EXTENSIONS.contains(&extension.as_str()) || IMAGE_MIMES.contains(&mime) {
        return AttachmentMedia::Image;
    }
    if AUDIO_EXTENSIONS.contains(&extension.as_str()) || AUDIO_MIMES.contains(&mime) {
        return AttachmentMedia::Audio;
    }
    if DOCUMENT_EXTENSIONS.contains(&extension.as_str()) || DOCUMENT_MIMES.contains(&mime) {
        return AttachmentMedia::Document;
    }
    AttachmentMedia::Opaque
}

/// Why chat-image promotion did not create a gallery row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromotionSkip {
    /// The upload is not an image (`_promote_chat_image_to_gallery:198`).
    NotAnImage,
    /// The indexed source path no longer names a file.
    SourceUnavailable,
}

/// What the upload route must do after saving an attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromotionDecision<'a> {
    /// An active gallery row with the same checksum already exists.
    ReuseGalleryImage(String),
    /// Insert a gallery row with these caller-stable facts. The caller supplies
    /// the random id and filename prefix; this module generates no randomness.
    Create {
        /// Extension for the copied image, including the leading dot.
        extension: &'static str,
        /// Prompt recorded on the gallery row.
        prompt: String,
        /// Model marker recorded on the gallery row.
        model: &'static str,
        /// Session to link, or `None` when it belongs to another owner.
        session_id: Option<&'a str>,
    },
    /// Leave the upload out of the gallery.
    Skip(PromotionSkip),
}

/// Observed facts for the chat-image promotion decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromotionInput<'a> {
    /// Sanitized upload name.
    pub name: &'a str,
    /// Effective MIME type.
    pub mime: &'a str,
    /// Whether the indexed source path still names a file.
    pub source_present: bool,
    /// Id of an active gallery row with the same checksum, if one exists.
    pub existing_gallery_id: Option<&'a str>,
    /// Session supplied by the chat request.
    pub session_id: Option<&'a str>,
    /// Owner recorded on that session, when it has one.
    pub session_owner: Option<&'a str>,
    /// Effective user making the upload.
    pub owner: Option<&'a str>,
}

/// Port of `_promote_chat_image_to_gallery` (`routes/upload_routes.py:193-255`).
#[must_use]
pub fn promotion_decision(input: PromotionInput<'_>) -> PromotionDecision<'_> {
    if classify_attachment(input.name, input.mime) != AttachmentMedia::Image {
        return PromotionDecision::Skip(PromotionSkip::NotAnImage);
    }
    if !input.source_present {
        return PromotionDecision::Skip(PromotionSkip::SourceUnavailable);
    }
    if let Some(id) = input.existing_gallery_id {
        return PromotionDecision::ReuseGalleryImage(id.to_owned());
    }
    let session_id = match (input.owner, input.session_id, input.session_owner) {
        (Some(owner), Some(_), Some(session_owner)) if owner != session_owner => None,
        (_, session, _) => session,
    };
    PromotionDecision::Create {
        extension: promotion_extension(input.name, input.mime),
        prompt: if input.name.is_empty() {
            "Chat upload".to_owned()
        } else {
            input.name.to_owned()
        },
        model: "chat-upload",
        session_id,
    }
}

/// Extension chosen by `routes/upload_routes.py:221-230`.
#[must_use]
pub fn promotion_extension(name: &str, mime: &str) -> &'static str {
    let extension = extension_lower(name);
    match extension.as_str() {
        "png" => ".png",
        "jpg" | "jpeg" => ".jpg",
        "webp" => ".webp",
        "gif" => ".gif",
        _ => match mime {
            "image/jpeg" | "image/jpg" => ".jpg",
            "image/webp" => ".webp",
            "image/gif" => ".gif",
            _ => ".png",
        },
    }
}

fn basename(value: &str) -> &str {
    let trimmed = value.trim_end_matches(['/', '\\']);
    trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed)
}

fn extension_lower(name: &str) -> String {
    let base = basename(name);
    let Some((stem, extension)) = base.rsplit_once('.') else {
        return String::new();
    };
    if stem.is_empty() || extension.is_empty() {
        return String::new();
    }
    extension.to_ascii_lowercase()
}

// ─── T1008 — path confinement ───────────────────────────────────────────────

/// Why a path was not confined to the upload root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfinementRefusal {
    /// The caller could not canonicalize the path; do not use the raw spelling.
    Unresolved,
    /// The path was relative or still contained `.`/`..` components.
    NotCanonical,
    /// The canonical path is the root itself or lies outside it.
    OutsideRoot,
}

/// Path-confinement decision, the Rust equivalent of `realpath` + `commonpath`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confinement {
    /// The candidate is a strict descendant of the canonical root.
    Allowed,
    /// The candidate was refused; the caller must not read it.
    Refused(ConfinementRefusal),
}

impl Confinement {
    /// Whether the candidate may be opened.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// Checks a caller-canonicalized candidate against a canonical upload root.
///
/// `Path::starts_with` compares whole path components, so `/uploads-evil/x`
/// cannot pass as a child of `/uploads`. Paths that are relative or still carry
/// `.`/`..` are refused as well, which makes an accidental pass of a raw path
/// fail closed. Symlink resolution itself belongs to the caller: pass the
/// result of canonicalization, or `None` if it failed.
#[must_use]
pub fn confinement_decision(root: &Path, canonical_candidate: Option<&Path>) -> Confinement {
    let Some(candidate) = canonical_candidate else {
        return Confinement::Refused(ConfinementRefusal::Unresolved);
    };
    if !root.is_absolute()
        || !candidate.is_absolute()
        || has_unresolved_component(root)
        || has_unresolved_component(candidate)
    {
        return Confinement::Refused(ConfinementRefusal::NotCanonical);
    }
    if candidate == root || !candidate.starts_with(root) {
        return Confinement::Refused(ConfinementRefusal::OutsideRoot);
    }
    Confinement::Allowed
}

fn has_unresolved_component(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

/// Why an attachment was left out of model content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentSkip {
    /// No canonical path was available for the stored attachment.
    Unresolved,
    /// The canonical path escapes the upload root.
    EscapesRoot,
    /// The path is confined but does not name a regular file.
    NotARegularFile,
}

/// Outcome of the path gate applied to every attachment in
/// `src/document_processor.py:424-433`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentAccess {
    /// The caller may read the bytes.
    Allowed,
    /// The attachment must be skipped before opening bytes.
    Skipped(AttachmentSkip),
}

/// Decides attachment access from a canonical path and an observed file check.
#[must_use]
pub fn attachment_access_decision(
    root: &Path,
    canonical_candidate: Option<&Path>,
    is_regular_file: bool,
) -> AttachmentAccess {
    match confinement_decision(root, canonical_candidate) {
        Confinement::Refused(ConfinementRefusal::Unresolved) => {
            AttachmentAccess::Skipped(AttachmentSkip::Unresolved)
        }
        Confinement::Refused(_) => AttachmentAccess::Skipped(AttachmentSkip::EscapesRoot),
        Confinement::Allowed if is_regular_file => AttachmentAccess::Allowed,
        Confinement::Allowed => AttachmentAccess::Skipped(AttachmentSkip::NotARegularFile),
    }
}

/// Lexical `.vision/{id}.txt` cache path (`routes/upload_routes.py:420-423`).
///
/// Returns `None` for any id that is not canonical, so an id can never carry a
/// separator into the cache directory. The caller canonicalizes the parent
/// directory before opening, and applies [`confinement_decision`] to the result.
#[must_use]
pub fn vision_cache_path(upload_root: &Path, upload_id: &str) -> Option<PathBuf> {
    if !is_canonical_upload_id(upload_id) {
        return None;
    }
    Some(
        upload_root
            .join(VISION_CACHE_DIR)
            .join(format!("{upload_id}.txt")),
    )
}

/// Canonical-upload-id check shared by the vision cache and attachment paths.
#[must_use]
pub fn is_canonical_upload_id(value: &str) -> bool {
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
    let Some(extension) = rest.strip_prefix(b".") else {
        return false;
    };
    !extension.is_empty() && extension.iter().all(u8::is_ascii_alphanumeric)
}

// ─── T1006 — vision cache and caption precedence ────────────────────────────

/// Who produced a cached vision text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSource {
    /// A human edited the caption in the attachment dropdown.
    UserEdit,
    /// The vision model wrote the text on an earlier request.
    Model,
}

/// Observed contents of `.vision/{id}.txt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisionCacheEntry<'a> {
    /// Raw cache text.
    pub text: &'a str,
    /// Whether a user or the model wrote it.
    pub source: CacheSource,
}

/// A fresh vision-model answer, supplied by the caller (no network here).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VlResult<'a> {
    /// Model text, including any `[...]` unavailability sentinel.
    pub text: &'a str,
    /// Model identifier reported by the resolver.
    pub model: &'a str,
}

/// Which text is authoritative for an image caption.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptionSource {
    /// The user's own edit; always wins.
    UserEdit,
    /// A usable cached model caption.
    CachedModel,
    /// A freshly computed model caption.
    FreshVl,
}

/// The caption to display, sync to the gallery and add to chat context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisionCaption<'a> {
    /// Use this text from the given source.
    Use {
        /// Trimmed caption text.
        text: &'a str,
        /// Where the caption came from.
        source: CaptionSource,
        /// Model identifier, empty for a user edit.
        model: &'a str,
    },
    /// No usable caption exists; the caller must show a visible fallback.
    Unavailable,
}

/// All facts used for caption precedence (`src/chat_handler.py:228-274`,
/// `routes/upload_routes.py:451-494,496-525`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisionInput<'a> {
    /// Parsed cache file, if one exists.
    pub cache: Option<VisionCacheEntry<'a>>,
    /// Whether the main model natively accepts images.
    pub model_vision: ModelVision,
    /// Fresh vision-model answer, if one was obtained.
    pub vl_result: Option<VlResult<'a>>,
}

/// Decides caption precedence. A non-empty user edit always wins, including a
/// user edit that starts with `[`. A cached model caption avoids a new VL call
/// when it is usable for the main model; a bracketed sentinel never becomes a
/// caption on a text-only model.
#[must_use]
pub fn vision_caption_decision(input: VisionInput<'_>) -> VisionCaption<'_> {
    if let Some(entry) = input.cache
        && entry.source == CacheSource::UserEdit
        && !entry.text.trim().is_empty()
    {
        return VisionCaption::Use {
            text: entry.text.trim(),
            source: CaptionSource::UserEdit,
            model: "",
        };
    }
    if let Some(entry) = input.cache
        && entry.source == CacheSource::Model
        && cache_usable(entry.text, input.model_vision)
    {
        return VisionCaption::Use {
            text: entry.text.trim(),
            source: CaptionSource::CachedModel,
            model: "",
        };
    }
    let Some(result) = input.vl_result else {
        return VisionCaption::Unavailable;
    };
    let text = result.text.trim();
    if text.is_empty() || text.starts_with('[') {
        return VisionCaption::Unavailable;
    }
    VisionCaption::Use {
        text,
        source: CaptionSource::FreshVl,
        model: result.model,
    }
}

fn cache_usable(text: &str, model_vision: ModelVision) -> bool {
    let trimmed = text.trim();
    !trimmed.is_empty() && (model_vision == ModelVision::Native || !trimmed.starts_with('['))
}

/// Whether a VL answer should be written to the cache file. Unavailability
/// sentinels are never cached, so they cannot outlive a transient outage.
#[must_use]
pub fn should_cache_vl_result(result: VlResult<'_>) -> bool {
    let text = result.text.trim();
    !text.is_empty() && !text.starts_with('[')
}

// ─── T1007/T1011 — multimodal assembly and VL fallback ──────────────────────

/// Whether the main model natively accepts image blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelVision {
    /// Images may be passed through as multimodal blocks.
    Native,
    /// Images must be replaced by a VL description.
    TextOnly,
}

/// Whether the user enabled the vision feature in Settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VisionFeature {
    /// Vision processing is allowed.
    Enabled,
    /// Vision processing is disabled.
    Disabled,
}

/// Why images cannot be sent to the main model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlRefusal {
    /// `vision_enabled` is false (`src/chat_handler.py:203-215`).
    VisionDisabled,
}

/// What to do with image attachments before building user content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VlFallback {
    /// No image attachments were present.
    NoImages,
    /// The main model sees the images natively.
    NativeImages,
    /// Use the cached/fresh VL description in the text block instead.
    DescribeWithVl,
    /// Vision is off: the caller must surface a visible refusal, not drop them.
    Refused(VlRefusal),
}

/// Decides image routing (`src/chat_handler.py:200-304`). Even a native-vision
/// model is refused when the feature is off, because the Python pipeline strips
/// every image block in that case; surfacing the refusal avoids a silent drop.
#[must_use]
pub fn vl_fallback_decision(
    model_vision: ModelVision,
    vision_feature: VisionFeature,
    has_images: bool,
) -> VlFallback {
    if !has_images {
        return VlFallback::NoImages;
    }
    if vision_feature == VisionFeature::Disabled {
        return VlFallback::Refused(VlRefusal::VisionDisabled);
    }
    match model_vision {
        ModelVision::Native => VlFallback::NativeImages,
        ModelVision::TextOnly => VlFallback::DescribeWithVl,
    }
}

/// Best-effort native-vision detection (`src/chat_helpers.py:39-80`).
///
/// The Python rule errs toward `true`: a false negative silently drops an
/// image, so the same keyword set and standalone-`vl`/`vlm` rule are ported.
/// Endpoint capability probing is deliberately left to the caller.
#[must_use]
pub fn is_vision_model(model_name: &str) -> bool {
    const KEYWORDS: [&str; 32] = [
        "gpt-4o",
        "gpt-4.1",
        "gpt-4.5",
        "gpt-4-turbo",
        "gpt-4-vision",
        "claude-sonnet",
        "claude-opus",
        "claude-haiku",
        "gemini",
        "vision",
        "multimodal",
        "llava",
        "bakllava",
        "moondream",
        "pixtral",
        "minicpm",
        "internvl",
        "cogvlm",
        "qwen-vl",
        "qwen2-vl",
        "qwen3-vl",
        "qwen3vl",
        "gemma-3",
        "gemma3",
        "gemma-4",
        "gemma4",
        "llama-4",
        "llama4",
        "mistral-small-3.1",
        "mistral-small3.1",
        "mistral-small-3.2",
        "mistral-small3.2",
    ];
    let lower = model_name.to_ascii_lowercase();
    if KEYWORDS.iter().any(|keyword| lower.contains(keyword)) {
        return true;
    }
    if lower.contains("phi-4") || lower.contains("phi4") {
        return true;
    }
    if lower.contains("glm-4.5v") || lower.contains("glm-4.6v") || lower.contains("glm-5v") {
        return true;
    }
    has_standalone_vl(&lower) || lower.contains("vlm")
}

fn has_standalone_vl(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    bytes.windows(2).enumerate().any(|(index, window)| {
        window == b"vl"
            && index
                .checked_sub(1)
                .and_then(|position| bytes.get(position))
                .is_none_or(|byte| !byte.is_ascii_lowercase())
            && bytes
                .get(index + 2)
                .is_none_or(|byte| !byte.is_ascii_lowercase())
    })
}

/// Payload of one attachment in the assembled user message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentPayload<'a> {
    /// An image data URL already encoded by the caller; no decoding here.
    Image {
        /// `data:image/...;base64,...` URL.
        data_url: &'a str,
    },
    /// An audio data URL already encoded by the caller.
    Audio {
        /// `data:audio/...;base64,...` URL.
        data_url: &'a str,
    },
    /// Extracted document text that consumes the shared inline budget.
    Document {
        /// Text extracted by the caller.
        text: &'a str,
    },
    /// A file that can only be acknowledged by name.
    Opaque,
}

/// One attachment to include in `build_user_content`
/// (`src/document_processor.py:395-607`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentAttachment<'a> {
    /// Display name used for truncation markers.
    pub name: &'a str,
    /// Classified payload.
    pub payload: AttachmentPayload<'a>,
}

/// Media block kept in multimodal content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPart {
    /// Image or audio block.
    pub kind: AttachmentMedia,
    /// The caller-supplied data URL.
    pub data_url: String,
}

/// Text plus media blocks before the vision capability is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledContent {
    /// Text block, including inlined document text.
    pub text: String,
    /// Native media blocks in attachment order.
    pub media: Vec<MediaPart>,
    /// Characters of extracted document text inlined so far (at most 24 000).
    pub inline_chars_used: usize,
}

/// Final content shape sent to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserContent {
    /// Plain text only.
    Text(String),
    /// Text plus native media blocks.
    Multimodal {
        /// Text block.
        text: String,
        /// Media blocks.
        parts: Vec<MediaPart>,
    },
}

/// Final content and the number of media parts withheld from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentPlan {
    /// Content to send.
    pub content: UserContent,
    /// Non-zero only for [`VlFallback::Refused`]; the caller must surface it.
    pub dropped_media: usize,
}

/// Builds user content without decoding bytes or touching the filesystem.
#[must_use]
pub fn assemble_user_content(
    user_text: &str,
    attachments: &[ContentAttachment<'_>],
) -> AssembledContent {
    let mut text = user_text.to_owned();
    let mut media = Vec::new();
    let mut remaining = MAX_INLINE_ATTACHMENT_CHARS;
    for attachment in attachments {
        match attachment.payload {
            AttachmentPayload::Image { data_url } => media.push(MediaPart {
                kind: AttachmentMedia::Image,
                data_url: data_url.to_owned(),
            }),
            AttachmentPayload::Audio { data_url } => media.push(MediaPart {
                kind: AttachmentMedia::Audio,
                data_url: data_url.to_owned(),
            }),
            AttachmentPayload::Document { text: extracted } => {
                let (fitted, used) =
                    fit_inline_attachment_text(extracted, remaining, attachment.name);
                if text.is_empty() {
                    text.push_str(fitted.trim_start());
                } else {
                    text.push_str(&fitted);
                }
                remaining -= used;
            }
            AttachmentPayload::Opaque => text.push_str("\n\n[Attached non-text file]"),
        }
    }
    AssembledContent {
        text,
        media,
        inline_chars_used: MAX_INLINE_ATTACHMENT_CHARS - remaining,
    }
}

impl AssembledContent {
    /// Applies the VL fallback decision and the final text-only collapse
    /// (`src/document_processor.py:599-607`, `src/chat_handler.py:292-304`).
    #[must_use]
    pub fn finalize(self, fallback: VlFallback) -> ContentPlan {
        let trimmed = self.text.trim().to_owned();
        let dropped_media = if fallback == VlFallback::Refused(VlRefusal::VisionDisabled) {
            self.media.len()
        } else {
            0
        };
        if self.media.is_empty() || fallback != VlFallback::NativeImages {
            return ContentPlan {
                content: UserContent::Text(trimmed),
                dropped_media,
            };
        }
        ContentPlan {
            content: UserContent::Multimodal {
                text: trimmed,
                parts: self.media,
            },
            dropped_media,
        }
    }
}

/// Fits one extracted document into the remaining shared budget.
///
/// Returns the text to append and the number of document characters consumed.
/// The marker text is metadata, not document content, so it is not charged to
/// the budget — matching `_fit_inline_attachment_text` exactly.
fn fit_inline_attachment_text(text: &str, remaining: usize, display_name: &str) -> (String, usize) {
    let length = char_len(text);
    if length <= remaining {
        return (text.to_owned(), length);
    }
    let name = if display_name.is_empty() {
        "attachment"
    } else {
        basename(display_name)
    };
    if remaining < MIN_INLINE_ATTACHMENT_SLICE {
        // Python's `_fit_inline_attachment_text` returns a NEW REMAINING of 0
        // on the omit branch, not an unchanged budget. Returning 0 here lets
        // the caller subtract it: `remaining -= 0` would leave room for a
        // later small file even though the "budget already used" marker was
        // emitted (the critic's finding). The returned amount is an amount to
        // SUBTRACT from remaining, so it must equal all of it.
        return (
            format!(
                "\n\n[Attachment omitted from inline context: {name}. The {}-character shared inline attachment budget was already used by earlier attachments. Ask to inspect this file specifically if more detail is needed.]",
                grouped(MAX_INLINE_ATTACHMENT_CHARS)
            ),
            remaining,
        );
    }
    let marker = format!(
        "\n\n[Attachment content truncated: {name}. Only {} characters of this attachment fit within the {}-character shared inline attachment budget. Ask to inspect this file specifically if more detail is needed.]",
        grouped(remaining),
        grouped(MAX_INLINE_ATTACHMENT_CHARS)
    );
    let mut fitted = String::with_capacity(char_slice(text, remaining).len() + marker.len());
    fitted.push_str(char_slice(text, remaining));
    fitted.push_str(&marker);
    (fitted, remaining)
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

fn char_slice(text: &str, chars: usize) -> &str {
    text.char_indices()
        .nth(chars)
        .map_or(text, |(index, _)| &text[..index])
}

fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

// ─── T1012 — YouTube URL and context decisions ──────────────────────────────

/// A recognized `YouTube` link and its caller-visible video id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoRef<'a> {
    /// Original shared URL.
    pub url: &'a str,
    /// Video id extracted from the URL.
    pub id: String,
}

/// What the chat route must fetch and inject for a set of shared URLs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YouTubePlan<'a> {
    /// Recognized links, in input order.
    pub videos: Vec<VideoRef<'a>>,
    /// Whether the structured-breakdown instruction must lead the context.
    pub inject_instruction: bool,
}

const YT_HOSTS: [&str; 4] = [
    "www.youtube.com",
    "youtube.com",
    "m.youtube.com",
    "music.youtube.com",
];
const YT_PREFIXES: [&str; 4] = ["/embed/", "/shorts/", "/live/", "/v/"];

/// Broad recognition test (`services/youtube/youtube_handler.py:61-64`).
#[must_use]
pub fn is_youtube_url(url: &str) -> bool {
    url.contains("youtube.com") || url.contains("youtu.be")
}

/// Extracts a video id from the URL shapes handled by the Python handler:
/// `watch?v=`, `youtu.be/<id>`, `/embed/`, `/shorts/`, `/live/` and `/v/`.
#[must_use]
pub fn extract_youtube_id(url: &str) -> Option<String> {
    let (host, path, query) = split_url(url);
    let host = host.to_ascii_lowercase();
    if YT_HOSTS.contains(&host.as_str()) {
        if path == "/watch" {
            return query_value(query, "v").filter(|value| !value.is_empty());
        }
        for prefix in YT_PREFIXES {
            if let Some(rest) = path.strip_prefix(prefix) {
                let id = rest.split('/').next().unwrap_or("");
                if !id.is_empty() {
                    return Some(id.to_owned());
                }
            }
        }
        return None;
    }
    if host == "youtu.be" {
        let id = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_owned());
        }
    }
    None
}

/// Builds the fetch plan used by `src/chat_handler.py:140-173`. Transcript and
/// comments are fetched for every recognized link; the instruction prompt is
/// injected once when at least one link was recognized.
#[must_use]
pub fn youtube_fetch_plan<'a>(urls: impl IntoIterator<Item = &'a str>) -> YouTubePlan<'a> {
    let videos: Vec<VideoRef<'a>> = urls
        .into_iter()
        .filter(|url| is_youtube_url(url))
        .filter_map(|url| extract_youtube_id(url).map(|id| VideoRef { url, id }))
        .collect();
    YouTubePlan {
        inject_instruction: !videos.is_empty(),
        videos,
    }
}

fn split_url(url: &str) -> (&str, &str, &str) {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = host_port
        .split_once(':')
        .map_or(host_port, |(host, _)| host);
    let remainder = &after_scheme[authority_end..];
    let path_end = remainder.find(['?', '#']).unwrap_or(remainder.len());
    let path = &remainder[..path_end];
    let query = remainder[path_end..]
        .strip_prefix('?')
        .map_or("", |rest| rest.split('#').next().unwrap_or(rest));
    (host, path, query)
}

fn query_value(query: &str, wanted: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        if key == wanted {
            Some(decode_query_value(value))
        } else {
            None
        }
    })
}

fn decode_query_value(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let high = char::from(bytes[index + 1]).to_digit(16);
                let low = char::from(bytes[index + 2]).to_digit(16);
                if let (Some(high), Some(low)) = (high, low)
                    && let Some(byte) = u8::try_from(high * 16 + low).ok()
                {
                    decoded.push(byte);
                    index += 3;
                    continue;
                }
                decoded.push(bytes[index]);
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

/// One timestamped transcript snippet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptSegment<'a> {
    /// `MM:SS` timestamp.
    pub timestamp: &'a str,
    /// Snippet text.
    pub text: &'a str,
}

/// Parsed transcript payload, as observed by the fetch step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptData<'a> {
    /// Whether the fetch succeeded.
    pub success: bool,
    /// Plain transcript text.
    pub transcript: &'a str,
    /// Video id reported by the fetch.
    pub video_id: &'a str,
    /// Language reported by the fetch.
    pub language: &'a str,
    /// Whether the transcript was auto-generated.
    pub is_generated: bool,
    /// Timestamped snippets.
    pub segments: &'a [TranscriptSegment<'a>],
    /// Error text when the fetch failed.
    pub error: &'a str,
}

/// Which transcript context to inject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptContext {
    /// The fetch failed; comments may still be useful.
    Unavailable(String),
    /// Timestamped snippets were included.
    Timestamped(String),
    /// The timestamped form was too long, so plain text was included.
    Plain(String),
}

/// Bounds plain transcript text to 8 000 characters with a visible marker.
#[must_use]
pub fn bounded_transcript(transcript: &str) -> String {
    if char_len(transcript) <= MAX_TRANSCRIPT_CHARS {
        return transcript.to_owned();
    }
    let mut bounded = char_slice(transcript, MAX_TRANSCRIPT_CHARS).to_owned();
    bounded.push_str("... [transcript truncated]");
    bounded
}

/// Formats transcript context (`services/youtube/youtube_handler.py:161-205`).
#[must_use]
pub fn transcript_context(
    data: &TranscriptData<'_>,
    url: &str,
    title: &str,
    channel: &str,
) -> TranscriptContext {
    if !data.success {
        let mut header = String::new();
        if !title.is_empty() {
            header = format!(" \"{title}\"");
            if !channel.is_empty() {
                let _ = write!(header, " by {channel}");
            }
        }
        return TranscriptContext::Unavailable(format!(
            "\n[YouTube Video{header}: Transcript unavailable ({}). Use the comments below if available, do NOT web search for this video.]",
            data.error
        ));
    }
    let mut prefix = String::from("\n[YOUTUBE VIDEO TRANSCRIPT]\n");
    if !title.is_empty() {
        let _ = writeln!(prefix, "Title: {title}");
    }
    if !channel.is_empty() {
        let _ = writeln!(prefix, "Channel: {channel}");
    }
    let _ = writeln!(prefix, "Video ID: {}", data.video_id);
    let _ = writeln!(prefix, "Language: {}", data.language);
    let _ = writeln!(
        prefix,
        "Source: {}",
        if data.is_generated {
            "Auto-generated"
        } else {
            "Manual"
        }
    );
    let _ = write!(prefix, "URL: {url}\n\n");
    let transcript = bounded_transcript(data.transcript);
    let mut body = String::new();
    if data.segments.is_empty() {
        body.push_str("Transcript:\n");
        body.push_str(&transcript);
    } else {
        body.push_str("Timestamped Transcript:\n");
        for segment in data.segments {
            let _ = writeln!(body, "[{}] {}", segment.timestamp, segment.text);
        }
    }
    if char_len(&prefix) + char_len(&body) > MAX_TRANSCRIPT_CONTEXT_CHARS {
        body = format!("Transcript:\n{transcript}");
        return TranscriptContext::Plain(format!("{prefix}{body}\n[END TRANSCRIPT]\n"));
    }
    if data.segments.is_empty() {
        TranscriptContext::Plain(format!("{prefix}{body}\n[END TRANSCRIPT]\n"))
    } else {
        TranscriptContext::Timestamped(format!("{prefix}{body}\n[END TRANSCRIPT]\n"))
    }
}

/// One `YouTube` comment observed by the fetch step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YouTubeComment<'a> {
    /// Display name of the commenter.
    pub author: &'a str,
    /// Comment text.
    pub text: &'a str,
    /// Like count; zero suppresses the like suffix.
    pub likes: u64,
}

/// Sorts the first `max_comments` entries by likes, drops empty text and caps
/// the formatted context at 4 000 characters
/// (`services/youtube/youtube_handler.py:254-301`).
#[must_use]
pub fn comment_context(comments: &[YouTubeComment<'_>], url: &str, max_comments: usize) -> String {
    let selected: Vec<YouTubeComment<'_>> = comments
        .iter()
        .take(max_comments)
        .copied()
        .filter(|comment| !comment.text.trim().is_empty())
        .collect();
    if selected.is_empty() {
        return String::new();
    }
    let mut sorted = selected;
    sorted.sort_by_key(|comment| Reverse(comment.likes));
    let mut context = format!(
        "\n[YOUTUBE VIDEO COMMENTS — Top {} by popularity]\nURL: {url}\n\n",
        sorted.len()
    );
    for (index, comment) in sorted.iter().enumerate() {
        let likes = if comment.likes == 0 {
            String::new()
        } else {
            format!(" [{} likes]", comment.likes)
        };
        let _ = write!(
            context,
            "{}. @{}{}: {}\n\n",
            index + 1,
            comment.author,
            likes,
            comment.text
        );
    }
    if char_len(&context) > MAX_COMMENT_CONTEXT_CHARS {
        context = format!(
            "{}\n[Comments truncated]\n",
            char_slice(&context, MAX_COMMENT_CONTEXT_CHARS)
        );
    }
    context.push_str("[END COMMENTS]\n");
    context
}
