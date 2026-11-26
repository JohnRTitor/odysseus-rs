//! Upload-limit and document-guard decisions from `src/upload_limits.py` and
//! `routes/document/document_helpers.py`. Pure: the caller owns IO and env.

/// The seven route byte caps, in Python's exact order and values.
pub const BYTE_LIMITS: [(&str, &str, u64); 7] = [
    ("chat", "ODYSSEUS_CHAT_UPLOAD_MAX_BYTES", 10 * 1024 * 1024),
    (
        "gallery",
        "ODYSSEUS_GALLERY_UPLOAD_MAX_BYTES",
        100 * 1024 * 1024,
    ),
    (
        "gallery_transform",
        "ODYSSEUS_GALLERY_TRANSFORM_UPLOAD_MAX_BYTES",
        25 * 1024 * 1024,
    ),
    (
        "memory_import",
        "ODYSSEUS_MEMORY_IMPORT_MAX_BYTES",
        10 * 1024 * 1024,
    ),
    (
        "personal",
        "ODYSSEUS_PERSONAL_UPLOAD_MAX_BYTES",
        25 * 1024 * 1024,
    ),
    (
        "email_compose",
        "ODYSSEUS_EMAIL_COMPOSE_UPLOAD_MAX_BYTES",
        25 * 1024 * 1024,
    ),
    (
        "stt_audio",
        "ODYSSEUS_STT_MAX_AUDIO_BYTES",
        25 * 1024 * 1024,
    ),
];

/// The ICS cap, declared separately in Python's inventory.
pub const ICS_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Formats a byte limit the way the Python 413 detail does: MiB first, then
/// KiB, then a raw byte count.
#[must_use]
pub fn format_byte_limit(limit: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if limit.is_multiple_of(MIB) {
        format!("{} MB", limit / MIB)
    } else if limit.is_multiple_of(KIB) {
        format!("{} KB", limit / KIB)
    } else {
        format!("{limit} bytes")
    }
}

/// Parses one env override. An unset/blank value uses the default; a
/// non-integer or non-positive value is refused as data (Python raises at
/// import), never silently clamped.
#[must_use]
pub fn parse_byte_limit(raw: Option<&str>, default: u64) -> Option<u64> {
    match raw {
        None => Some(default),
        Some(value) if value.trim().is_empty() => Some(default),
        Some(value) => match value.trim().parse::<u64>() {
            Ok(limit) if limit > 0 => Some(limit),
            _ => None,
        },
    }
}

/// The 413 detail for an over-cap upload.
#[must_use]
pub fn too_large(label: &str, limit: u64) -> String {
    format!("{label} exceeds {} limit", format_byte_limit(limit))
}

/// The cross-user PDF marker guard (`routes/document/document_helpers.py:187`).
///
/// A document whose `pdf_source` marker names an upload is refused unless the
/// caller owns that upload. A named caller's mismatch is a 404-equivalent —
/// a 400 in Python, but the security property is "do not reveal existence".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfMarkerDecision {
    /// No marker, or the upload belongs to the caller.
    Allowed,
    /// The marker names an upload the caller does not own.
    ForeignUpload,
}

/// Decides whether a document's PDF-source marker may be accepted.
///
/// The callers pass the upload id parsed from the marker, the effective
/// caller and the stored upload owner; an ownerless upload is refused for a
/// named caller rather than shared.
#[must_use]
pub fn pdf_marker_decision(
    marker_upload_id: Option<&str>,
    caller: &str,
    owner: Option<&str>,
) -> PdfMarkerDecision {
    match marker_upload_id {
        None => PdfMarkerDecision::Allowed,
        Some(_) if owner == Some(caller) => PdfMarkerDecision::Allowed,
        Some(_) => PdfMarkerDecision::ForeignUpload,
    }
}

/// Language sniffing precedence from `routes/document/document_routes.py:127`:
/// an explicit language is used unless the content looks like an email, in
/// which case `email` wins. A blank explicit language is sniffed from content.
#[must_use]
pub fn document_language(
    explicit: Option<&str>,
    looks_like_email: bool,
    sniffed: &str,
) -> &'static str {
    if looks_like_email {
        return "email";
    }
    let Some(explicit) = explicit.filter(|value| !value.is_empty()) else {
        return match sniffed.to_ascii_lowercase().as_str() {
            "email" => "email",
            "markdown" => "markdown",
            "html" => "html",
            "python" => "python",
            _ => "text",
        };
    };
    match explicit {
        "email" => "email",
        "markdown" | "md" => "markdown",
        "html" => "html",
        "python" | "py" => "python",
        // Python stores other recognised languages verbatim, selecting the
        // matching editor mode; only unknown tags fall back to text.
        "json" => "json",
        "svg" => "svg",
        "xml" => "xml",
        "javascript" | "js" => "javascript",
        "sql" => "sql",
        "css" => "css",
        "bash" => "bash",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_route_caps_are_python_exact() {
        assert_eq!(BYTE_LIMITS.len(), 7);
        assert_eq!(BYTE_LIMITS[0].2, 10 * 1024 * 1024);
        assert_eq!(BYTE_LIMITS[1].2, 100 * 1024 * 1024);
        assert_eq!(BYTE_LIMITS[6].2, 25 * 1024 * 1024);
        assert_eq!(ICS_MAX_BYTES, 10 * 1024 * 1024);
    }

    #[test]
    fn byte_limits_format_like_python() {
        assert_eq!(format_byte_limit(10 * 1024 * 1024), "10 MB");
        assert_eq!(format_byte_limit(512 * 1024), "512 KB");
        assert_eq!(format_byte_limit(1234), "1234 bytes");
        assert_eq!(
            too_large("Upload", 10 * 1024 * 1024),
            "Upload exceeds 10 MB limit"
        );
    }

    #[test]
    fn env_overrides_fail_closed_on_bad_values() {
        assert_eq!(parse_byte_limit(None, 100), Some(100));
        assert_eq!(parse_byte_limit(Some("   "), 100), Some(100));
        assert_eq!(parse_byte_limit(Some("2048"), 100), Some(2048));
        assert_eq!(parse_byte_limit(Some("0"), 100), None);
        assert_eq!(parse_byte_limit(Some("-1"), 100), None);
        assert_eq!(parse_byte_limit(Some("abc"), 100), None);
    }

    #[test]
    fn a_pdf_marker_for_another_owner_is_refused() {
        assert_eq!(
            pdf_marker_decision(None, "alice", None),
            PdfMarkerDecision::Allowed
        );
        assert_eq!(
            pdf_marker_decision(Some("up-1"), "alice", Some("alice")),
            PdfMarkerDecision::Allowed
        );
        assert_eq!(
            pdf_marker_decision(Some("up-1"), "alice", Some("bob")),
            PdfMarkerDecision::ForeignUpload
        );
    }

    #[test]
    fn email_language_wins_over_an_explicit_value() {
        assert_eq!(document_language(Some("python"), true, "python"), "email");
        assert_eq!(document_language(Some("python"), false, "python"), "python");
        assert_eq!(document_language(None, false, "markdown"), "markdown");
        assert_eq!(document_language(None, false, "unknown"), "text");
        assert_eq!(document_language(Some("json"), false, "text"), "json");
    }
}
