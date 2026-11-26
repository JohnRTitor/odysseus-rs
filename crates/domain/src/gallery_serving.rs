//! Pure decisions for gallery serving: albums, generated images, ZIP download
//! and removed capabilities.
//!
//! Ported from `routes/gallery/gallery_routes.py`, `src/generated_images.py`
//! and `app.py`. Everything here is a decision over already-parsed values: no
//! network, no clock, no database, no filesystem access and no image decoding.
//! The IO-bearing parts (loading rows, checking that a file exists, writing the
//! response) belong to the crates that own those resources; they must call
//! these functions rather than re-implementing the rules.
//!
//! The invariants worth calling out:
//!
//! * An album belongs to exactly one owner. Every add/remove/patch/delete
//!   decision first checks that ownership and then filters images to rows the
//!   caller owns; a foreign album is indistinguishable from a missing one.
//! * A generated-image filename is a lowercase content hash with a single
//!   known extension. Validated names contain no separators at all, so joining
//!   one to the generated-images root cannot escape it. The bytes may be
//!   cached forever, but ownership is still checked against the gallery row:
//!   guessing the hash of another owner's image is refused with 404.
//! * A ZIP is built only from owned, safe, non-hidden filenames; archive names
//!   are deterministic and collisions get numeric suffixes.
//! * The three removed image endpoints are a capability table with explicit
//!   reasons. There is no "enabled but unimplemented" variant for them.

#![deny(missing_docs)]

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

// ─────────────────────────────────────────────────────────────────────────────
// T1801: albums — owner-gated add/remove, membership, cover and name
// ─────────────────────────────────────────────────────────────────────────────

/// The album fields an ownership decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Album<'a> {
    /// Stable album id.
    pub id: &'a str,
    /// Row owner. `None` is a shared row, which never satisfies a named caller
    /// in the album-management routes (Python `_get_or_404_album`).
    pub owner: Option<&'a str>,
}

/// Outcome of an album lookup by a caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumAccess {
    /// The album exists and belongs to the caller.
    Allowed,
    /// Missing, shared or owned by somebody else: Python answers 404 either
    /// way, so a foreign album cannot be distinguished from a missing one.
    NotFound,
}

/// Decide whether a caller may manage an album.
///
/// Python's `_get_or_404_album` refuses when there is no album, no resolved
/// user, or an owner different from the caller. Shared (`None`-owner) rows are
/// deliberately *not* manageable by a named user.
#[must_use]
pub fn album_access(album: Option<&Album<'_>>, viewer: Option<&str>) -> AlbumAccess {
    match (album, viewer) {
        (Some(row), Some(user)) if row.owner == Some(user) => AlbumAccess::Allowed,
        _ => AlbumAccess::NotFound,
    }
}

/// The gallery-row fields album membership decisions need.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlbumImage<'a> {
    /// Stable image id.
    pub id: &'a str,
    /// Stored filename, used to build the cover URL.
    pub filename: &'a str,
    /// Row owner.
    pub owner: Option<&'a str>,
    /// Album the image currently belongs to.
    pub album_id: Option<&'a str>,
    /// Whether the row is active; inactive rows are excluded from counts and
    /// cover selection.
    pub active: bool,
}

/// Which album membership operation a caller requested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumMembershipAction {
    /// Move the caller's images into the album (`add`).
    Add,
    /// Clear the album field on the caller's images that are in it (`remove`).
    Remove,
}

/// Result of an album add or remove request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlbumMembershipDecision<'a> {
    /// The album is foreign or missing; nothing may be written (404).
    Denied,
    /// Ids of the rows the update is allowed to touch. A request naming rows
    /// owned by somebody else silently leaves those rows alone.
    Updated {
        /// Image ids that pass the ownership and membership filters.
        image_ids: Vec<&'a str>,
    },
}

/// Decide which image rows an album add/remove may update.
///
/// The album check comes first: neither operation runs against a foreign or
/// missing album. After that, only rows owned by the caller are eligible, and
/// `Remove` additionally requires the row to already be in that album.
#[must_use]
pub fn album_membership_decision<'a>(
    album: Option<&Album<'_>>,
    viewer: Option<&str>,
    images: &'a [AlbumImage<'a>],
    action: AlbumMembershipAction,
) -> AlbumMembershipDecision<'a> {
    if album_access(album, viewer) != AlbumAccess::Allowed {
        return AlbumMembershipDecision::Denied;
    }
    let Some(row) = album else {
        return AlbumMembershipDecision::Denied;
    };
    let Some(user) = viewer else {
        return AlbumMembershipDecision::Denied;
    };

    let image_ids = images
        .iter()
        .filter(|image| image.owner == Some(user))
        .filter(|image| match action {
            AlbumMembershipAction::Add => true,
            AlbumMembershipAction::Remove => image.album_id == Some(row.id),
        })
        .map(|image| image.id)
        .collect();
    AlbumMembershipDecision::Updated { image_ids }
}

/// Result of a PATCH that carries an `album_id` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumPatchDecision<'a> {
    /// The field was absent; keep the current album.
    Unchanged,
    /// The field was an empty string; clear the album.
    Clear,
    /// The field named an album owned by the caller.
    Set {
        /// Canonical id taken from the validated album row.
        album_id: &'a str,
    },
    /// The named album is foreign or missing (404).
    Denied,
}

/// Validate the album id carried by an image PATCH.
///
/// Python skips validation when `album_id` is absent, clears it for an empty
/// string, and otherwise calls `_get_or_404_album` before moving the image.
#[must_use]
pub fn album_patch_decision<'a>(
    albums: &'a [Album<'a>],
    viewer: Option<&str>,
    requested: Option<&str>,
) -> AlbumPatchDecision<'a> {
    match requested {
        None => AlbumPatchDecision::Unchanged,
        Some("") => AlbumPatchDecision::Clear,
        Some(id) => match albums.iter().find(|album| album.id == id) {
            Some(album) if album_access(Some(album), viewer) == AlbumAccess::Allowed => {
                AlbumPatchDecision::Set { album_id: album.id }
            }
            _ => AlbumPatchDecision::Denied,
        },
    }
}

/// Result of validating a new album's name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumNameDecision<'a> {
    /// Trimmed name to store.
    Valid {
        /// Non-empty name after trimming.
        name: &'a str,
    },
    /// Empty or whitespace-only name (400).
    Missing,
}

/// Trim and validate an album name the way Python does before inserting a row.
#[must_use]
pub fn album_name_decision(raw: &str) -> AlbumNameDecision<'_> {
    let name = raw.trim();
    if name.is_empty() {
        AlbumNameDecision::Missing
    } else {
        AlbumNameDecision::Valid { name }
    }
}

/// Ids of active, visible images in an album.
///
/// Uses Python's `_owner_filter`: a named viewer sees only their own rows;
/// `None` means auth-disabled single-user mode and sees every row. `images`
/// must already be in `created_at DESC` order when the result is used to pick
/// a cover.
#[must_use]
pub fn album_members<'a>(
    images: &'a [AlbumImage<'a>],
    viewer: Option<&str>,
    album_id: &str,
) -> Vec<&'a str> {
    images
        .iter()
        .filter(|image| image.active && image.album_id == Some(album_id))
        .filter(|image| viewer.is_none_or(|user| image.owner == Some(user)))
        .map(|image| image.id)
        .collect()
}

/// Pick the cover filename for an album listing.
///
/// An explicit `cover_id` wins only when its row is visible to the viewer;
/// otherwise the first active image in the album is used. `images` must
/// already be in `created_at DESC` order. The caller builds the URL with the
/// generated-image decision below.
#[must_use]
pub fn album_cover<'a>(
    images: &'a [AlbumImage<'a>],
    viewer: Option<&str>,
    album_id: &str,
    explicit_cover_id: Option<&str>,
) -> Option<&'a str> {
    let visible = |image: &&AlbumImage<'a>| viewer.is_none_or(|user| image.owner == Some(user));
    if let Some(cover_id) = explicit_cover_id
        && let Some(image) = images
            .iter()
            .find(|image| image.id == cover_id && visible(image))
    {
        return Some(image.filename);
    }
    images
        .iter()
        .find(|image| image.active && image.album_id == Some(album_id) && visible(image))
        .map(|image| image.filename)
}

/// Ids of images that deleting an album must unlink.
///
/// Python clears `album_id` only on rows owned by the caller; other owners'
/// rows keep their (now dangling) album id rather than being mutated by a
/// different user.
#[must_use]
pub fn unlink_on_album_delete<'a>(
    viewer: Option<&str>,
    album_id: &str,
    images: &'a [AlbumImage<'a>],
) -> Vec<&'a str> {
    images
        .iter()
        .filter(|image| image.album_id == Some(album_id))
        .filter(|image| viewer.is_none_or(|user| image.owner == Some(user)))
        .map(|image| image.id)
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// T1802: generated-image serving — hash grammar, confinement, immutable cache
// ─────────────────────────────────────────────────────────────────────────────

/// Minimum length of the lowercase content-hash prefix.
pub const GENERATED_HASH_MIN_LEN: usize = 8;
/// Maximum length of the lowercase content-hash prefix.
pub const GENERATED_HASH_MAX_LEN: usize = 64;

/// Extensions accepted by Python's `GENERATED_IMAGE_RE`, with their leading
/// dot removed.
pub const GENERATED_IMAGE_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "mp4", "mov", "webm", "mkv", "m4v",
];

/// `Cache-Control` for content-hash names: the bytes at a given name never
/// change, so browsers need neither revalidation nor a short max-age.
pub const GENERATED_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";
/// `X-Content-Type-Options` for generated media responses.
pub const GENERATED_NO_SNIFF: &str = "nosniff";
/// The complete header set Python attaches to a generated-image response.
pub const GENERATED_IMAGE_HEADERS: &[(&str, &str)] = &[
    ("Cache-Control", GENERATED_CACHE_CONTROL),
    ("X-Content-Type-Options", GENERATED_NO_SNIFF),
];

/// Why a generated-image request is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedImageError {
    /// The filename fails `GENERATED_IMAGE_RE` (Python HTTP 400).
    InvalidFilename,
}

/// The gallery-row fields needed to verify ownership of a generated image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GalleryOwnership<'a> {
    /// Owner of the row whose `filename` equals the requested name. `None`
    /// is a shared row or auth-disabled single-user data.
    pub owner: Option<&'a str>,
}

/// Full decision for serving a generated image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedImageDecision<'a> {
    /// Serve the confined name with this media type and the immutable headers.
    Serve {
        /// Validated single-component filename.
        filename: &'a str,
        /// Media type derived from the validated extension.
        media_type: &'static str,
    },
    /// Filename is not a content-hash name (400).
    InvalidFilename,
    /// A gallery row exists and is not owned by the viewer (404, so the
    /// existence of another user's image is not confirmed).
    NotFound,
}

/// Validate a generated-image filename without touching the filesystem.
///
/// Mirrors Python's `GENERATED_IMAGE_RE.fullmatch`: lowercase ASCII hex only,
/// 8 to 64 digits, exactly one dot, then a known extension. Accepting nothing
/// else is what makes `root.join(filename)` confinement-safe: no `/`, `\`,
/// `..`, NUL, whitespace or percent-encoding can survive this check.
#[must_use]
pub fn valid_generated_filename(filename: &str) -> bool {
    validate_generated_filename(filename).is_ok()
}

fn validate_generated_filename(filename: &str) -> Result<&str, GeneratedImageError> {
    let Some((hash, extension)) = filename.split_once('.') else {
        return Err(GeneratedImageError::InvalidFilename);
    };
    if hash.len() < GENERATED_HASH_MIN_LEN || hash.len() > GENERATED_HASH_MAX_LEN {
        return Err(GeneratedImageError::InvalidFilename);
    }
    if !hash
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(GeneratedImageError::InvalidFilename);
    }
    if !GENERATED_IMAGE_EXTENSIONS.contains(&extension) {
        return Err(GeneratedImageError::InvalidFilename);
    }
    Ok(filename)
}

/// Join a validated generated-image name to its root without allowing escape.
///
/// # Errors
///
/// Returns [`GeneratedImageError::InvalidFilename`] when `filename` is not a
/// lowercase content-hash name with a known extension. A valid name is a
/// single path component, so the returned path is always under `root`.
/// Symlink resolution and existence checks are IO and belong to the caller.
pub fn confined_generated_image_path(
    root: &Path,
    filename: &str,
) -> Result<PathBuf, GeneratedImageError> {
    let name = validate_generated_filename(filename)?;
    Ok(root.join(name))
}

/// Map a validated filename to its response media type.
///
/// Any unrecognised extension maps to `application/octet-stream`, matching
/// Python's `.get(ext, "application/octet-stream")` fallback.
#[must_use]
pub fn generated_media_type(filename: &str) -> &'static str {
    let extension = filename.rsplit_once('.').map_or(filename, |(_, ext)| ext);
    match extension {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

fn gallery_row_allows(row: Option<&GalleryOwnership<'_>>, viewer: Option<&str>) -> bool {
    match (row, viewer) {
        // Generated but not yet imported into the gallery: no row to check.
        (None, _) => true,
        // A viewer (the *effective* user, never the "api" pseudo-user) owns
        // the row, or the row is shared.
        (Some(row), Some(user)) => row.owner.is_none_or(|owner| owner == user),
        // Fail closed: an anonymous request cannot claim an owned row.
        (Some(_), None) => false,
    }
}

/// Decide whether a generated-image request may be served.
///
/// Filename validation runs first, so an invalid name is always 400 even when
/// a row would also fail the ownership check. The row lookup itself is IO: the
/// caller passes the row whose `filename` equals the requested name (if any),
/// and must not use a filename supplied by the caller to infer ownership.
#[must_use]
pub fn generated_image_decision<'a>(
    filename: &'a str,
    viewer: Option<&str>,
    row: Option<&GalleryOwnership<'_>>,
) -> GeneratedImageDecision<'a> {
    if validate_generated_filename(filename).is_err() {
        return GeneratedImageDecision::InvalidFilename;
    }
    if !gallery_row_allows(row, viewer) {
        return GeneratedImageDecision::NotFound;
    }
    GeneratedImageDecision::Serve {
        filename,
        media_type: generated_media_type(filename),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T1803: ZIP download — owned, safe files only; deterministic archive names
// ─────────────────────────────────────────────────────────────────────────────

/// Maximum length of Python's sanitized local filename.
pub const GALLERY_FILENAME_MAX_LEN: usize = 128;
/// Maximum number of characters kept from a prompt for an archive name.
pub const ZIP_BASE_MAX_CHARS: usize = 60;

/// Why a stored gallery filename is unsafe to include in a ZIP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GalleryFilenameError {
    /// Empty, a dot path, or containing anything outside the safe basename
    /// alphabet; Python's sanitizer would have changed it.
    Unsafe,
    /// A hidden file (leading dot). Never packed, even when it happens to
    /// contain only safe characters.
    Hidden,
    /// Longer than the 128-character sanitized cap.
    TooLong,
}

/// Check that a stored gallery filename is an exact safe basename.
///
/// Python's `_sanitize_gallery_filename` replaces everything outside
/// `[A-Za-z0-9._-]` with `_` and then `_gallery_image_path` rejects any name
/// that changed. This pure check rejects those names directly, and additionally
/// rejects hidden files (leading dot), which must never be packed into a ZIP.
///
/// # Errors
///
/// Returns [`GalleryFilenameError`] for unsafe, hidden or over-long names.
pub fn gallery_filename(filename: &str) -> Result<&str, GalleryFilenameError> {
    if filename.starts_with('.') {
        return Err(GalleryFilenameError::Hidden);
    }
    if filename.is_empty() || filename == "." || filename == ".." {
        return Err(GalleryFilenameError::Unsafe);
    }
    if filename.len() > GALLERY_FILENAME_MAX_LEN {
        return Err(GalleryFilenameError::TooLong);
    }
    if !filename
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(GalleryFilenameError::Unsafe);
    }
    Ok(filename)
}

/// The gallery-row fields a ZIP selection needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZipCandidate<'a> {
    /// Stable image id from the request's id list.
    pub id: &'a str,
    /// Row owner; must be the viewer.
    pub owner: Option<&'a str>,
    /// Stored filename, validated as a safe basename before packing.
    pub filename: &'a str,
    /// Prompt used as the human-readable archive name when present.
    pub prompt: &'a str,
}

/// Why a ZIP could not be assembled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZipError {
    /// No resolved user (Python HTTP 401).
    Unauthenticated,
    /// The request contained no ids (Python HTTP 400).
    NoIds,
    /// Every requested row was foreign, unsafe or hidden (Python HTTP 404).
    /// The IO layer also returns this when none of the selected files exist.
    NoFiles,
}

/// One file selected for the ZIP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedZipFile<'a> {
    /// Id of the owned row that supplied the bytes.
    pub image_id: &'a str,
    /// Validated, confined source filename.
    pub source_filename: &'a str,
    /// Deterministic, collision-free name inside the archive.
    pub archive_filename: String,
}

fn zip_archive_parts(candidate: &ZipCandidate<'_>) -> (String, String) {
    let extension = match candidate.filename.rsplit_once('.') {
        Some((_, ext)) if !ext.is_empty() => format!(".{ext}"),
        _ => ".png".to_owned(),
    };
    let stem = candidate
        .filename
        .rsplit_once('.')
        .map_or(candidate.filename, |(stem, _)| stem);
    let prompt = candidate.prompt.trim();
    let source = if prompt.is_empty() { stem } else { prompt };
    let cleaned: String = source
        .chars()
        .filter(|character| {
            character.is_alphanumeric() || matches!(character, '_' | '-' | '.' | ' ')
        })
        .take(ZIP_BASE_MAX_CHARS)
        .collect();
    let base = cleaned.trim();
    let base = if base.is_empty() { candidate.id } else { base };
    (base.to_owned(), extension)
}

fn unique_archive_name(used: &BTreeSet<String>, base: &str, extension: &str) -> String {
    let mut name = format!("{base}{extension}");
    let mut suffix = 1usize;
    while used.contains(&name) {
        name = format!("{base}-{suffix}{extension}");
        suffix += 1;
    }
    name
}

/// Select the files for a gallery ZIP download.
///
/// Order: require a viewer, require at least one id, then consider candidates
/// in input order. A candidate is included only if its id was requested, its
/// row belongs to the viewer, and its filename is a safe non-hidden basename.
/// Archive names come from the prompt (falling back to the filename stem and
/// then the id), are capped at 60 characters and get `-1`, `-2`, ... suffixes
/// on collision, so the same input always yields the same ZIP layout.
///
/// Row existence is IO and is checked by the caller on `source_filename`;
/// selecting a name here never proves that a file exists on disk.
///
/// # Errors
///
/// Returns [`ZipError::Unauthenticated`], [`ZipError::NoIds`] or
/// [`ZipError::NoFiles`] in the same order Python rejects the request.
pub fn select_zip_files<'a>(
    viewer: Option<&str>,
    requested_ids: &[&str],
    candidates: &'a [ZipCandidate<'a>],
) -> Result<Vec<SelectedZipFile<'a>>, ZipError> {
    let Some(user) = viewer else {
        return Err(ZipError::Unauthenticated);
    };
    if requested_ids.is_empty() {
        return Err(ZipError::NoIds);
    }

    let requested: BTreeSet<&str> = requested_ids.iter().copied().collect();
    let mut archive_names: BTreeSet<String> = BTreeSet::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut files = Vec::new();

    for candidate in candidates {
        if !requested.contains(candidate.id) || !seen.insert(candidate.id) {
            continue;
        }
        if candidate.owner != Some(user) {
            continue;
        }
        let Ok(source_filename) = gallery_filename(candidate.filename) else {
            continue;
        };
        let (base, extension) = zip_archive_parts(candidate);
        let archive_filename = unique_archive_name(&archive_names, &base, &extension);
        archive_names.insert(archive_filename.clone());
        files.push(SelectedZipFile {
            image_id: candidate.id,
            source_filename,
            archive_filename,
        });
    }

    if files.is_empty() {
        Err(ZipError::NoFiles)
    } else {
        Ok(files)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T1813: removed capabilities — every disabled route carries its reason
// ─────────────────────────────────────────────────────────────────────────────

/// A deliberately removed image endpoint.
///
/// These entries are the Rust-side record of `INCOMPLETE.md` §3. A UI must
/// render each route as disabled with `reason` visible; it must never offer an
/// enabled control that would call a backend which does not exist (N2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemovedEndpoint {
    /// Feature id from `INCOMPLETE.md`.
    pub feature_id: &'static str,
    /// Exact route that must render disabled.
    pub route: &'static str,
    /// Why the capability is absent; shown to the user.
    pub reason: &'static str,
    /// What remains available instead, or an explicit "nothing".
    pub replacement: &'static str,
}

/// The three removed image endpoints (F166, F167, F170).
pub const REMOVED_ENDPOINTS: &[RemovedEndpoint] = &[
    RemovedEndpoint {
        feature_id: "F166",
        route: "/api/image/denoise",
        reason: "Local Real-ESRGAN denoise (realesr-general-x4v3, outscale=1) has no maintained Rust path: the only candidate crate, `resup`, documents itself as 'not a library' (a CLI frontend for `realesrgan-ncnn-vulkan`). Binding `ncnn`/`Vulkan` directly is substantial FFI work with a GPU-capability requirement. Recorded in `INCOMPLETE.md` §3.",
        replacement: "None. `/api/image/inpaint` and `/api/image/harmonize` proxy to a registered `ModelEndpoint` and remain functional.",
    },
    RemovedEndpoint {
        feature_id: "F167",
        route: "/api/image/upscale-local",
        reason: "Local Real-ESRGAN 2x/4x upscale has no maintained Rust path: the only candidate crate, `resup`, documents itself as 'not a library' (a CLI frontend for `realesrgan-ncnn-vulkan`). Binding `ncnn`/`Vulkan` directly is substantial FFI work with a GPU-capability requirement. Recorded in `INCOMPLETE.md` §3.",
        replacement: "None. `/api/image/inpaint` and `/api/image/harmonize` proxy to a registered `ModelEndpoint` and remain functional.",
    },
    RemovedEndpoint {
        feature_id: "F170",
        route: "/api/image/enhance-face",
        reason: "GFPGAN face restoration (with a PIL fallback) has no identified Rust path; no maintained Rust crate implements it. Recorded in `INCOMPLETE.md` §3.",
        replacement: "Nothing.",
    },
];

/// Capability state for an image route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointCapability<'a> {
    /// The route is implemented; no removal decision applies to it.
    Available,
    /// The route was removed. Render it disabled and show `reason`; there is
    /// no enabled placeholder variant for a removed capability.
    Disabled {
        /// Documented reason the capability is absent.
        reason: &'a str,
        /// What replaces it, if anything.
        replacement: &'a str,
    },
}

/// Look up a removed endpoint by its exact route.
#[must_use]
pub fn removed_endpoint(route: &str) -> Option<&'static RemovedEndpoint> {
    REMOVED_ENDPOINTS.iter().find(|entry| entry.route == route)
}

/// Decide how an image route must be presented.
#[must_use]
pub fn endpoint_capability(route: &str) -> EndpointCapability<'static> {
    match removed_endpoint(route) {
        Some(entry) => EndpointCapability::Disabled {
            reason: entry.reason,
            replacement: entry.replacement,
        },
        None => EndpointCapability::Available,
    }
}
