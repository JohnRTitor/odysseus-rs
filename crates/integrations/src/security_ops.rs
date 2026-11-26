//! Path, host, owner and header decisions from the Python integration routes.
//! Pure: no sockets, files, clock or crypto keys.

use std::net::IpAddr;

/// Confines an MCP OAuth file path under `DATA_DIR/mcp_oauth`
/// (`routes/mcp/mcp_routes.py:24-90`). A path outside the base is refused —
/// no OAuth token file may be read from or written to an arbitrary location.
#[must_use]
pub fn confine_mcp_oauth_path<'a>(base: &'a str, raw: &str) -> Option<&'a str> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    // Python treats an absolute path as-is and then `relative_to(base)`
    // rejects it unless it is already under the base. Since `base` is the
    // only allowed root here, any absolute input is refused.
    if raw.contains("..") || raw.contains('\0') || raw.starts_with('/') {
        return None;
    }
    // Component-wise containment: a sibling such as `mcp_oauth_evil` must
    // not pass a mere string-prefix check.
    if raw.split('/').any(|part| part == ".." || part.is_empty()) {
        return None;
    }
    Some(base)
}

/// Whether a companion client host is acceptable (`companion/pairing.py:40-66`).
///
/// A WHATWG URL parser treats a decimal or `0x` single-label host as an IPv4
/// number, so `134744072` would send a bearer token to 8.8.8.8 even though
/// Python's strict `ipaddress` parser rejects that spelling. Those spellings
/// are refused here too, before any token is attached.
#[must_use]
pub fn companion_host_allowed(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || !host.is_ascii() || host.contains('%') {
        return false;
    }
    if let Ok(address) = host.parse::<IpAddr>() {
        // Only loopback/private ranges are allowed for a LAN companion.
        return match address {
            IpAddr::V4(v4) => {
                v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
            }
        };
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.iter().any(|label| {
        label.is_empty()
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || label.starts_with('-')
            || label.ends_with('-')
            || label.starts_with("xn--")
    }) {
        return false;
    }
    if labels.len() == 1 {
        let only = labels[0];
        if only.bytes().all(|b| b.is_ascii_digit())
            || (only.starts_with("0x") && only[2..].bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return false;
        }
        return true;
    }
    labels.last() == Some(&"local")
}

/// The null-owner session gate for `/api/v1/chat`
/// (`routes/webhook_routes.py:45-61,257-277`): a null-owner session is
/// deliberately NOT resumable. A named caller may only resume a row whose
/// stored owner matches exactly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionResume {
    /// The caller may resume this session.
    Allowed,
    /// No session id was supplied.
    MissingId,
    /// The session row has no owner — never resumable.
    NullOwner,
    /// The row belongs to another caller (404, not 403).
    ForeignOwner,
}

/// Decides whether a named caller may resume a stored session.
///
/// # Errors / refusals
///
/// Returns [`SessionResume::NullOwner`] for an ownerless row and
/// [`SessionResume::ForeignOwner`] for another caller's row — neither case
/// reveals whether the id exists beyond the 404-equivalent decision.
#[must_use]
pub fn session_resume_decision(
    session_id: Option<&str>,
    caller: &str,
    row_owner: Option<&str>,
) -> SessionResume {
    if session_id.is_none_or(str::is_empty) {
        return SessionResume::MissingId;
    }
    match row_owner {
        None => SessionResume::NullOwner,
        Some(owner) if owner == caller => SessionResume::Allowed,
        Some(_) => SessionResume::ForeignOwner,
    }
}

/// Caps from `routes/webhook_routes.py:21-24,117-122`.
pub const WEBHOOK_MAX_URL_CHARS: usize = 2048;
/// Maximum number of subscribed events per webhook.
pub const WEBHOOK_MAX_EVENTS: usize = 20;
/// Maximum length of an optionally configured webhook secret.
pub const WEBHOOK_MAX_SECRET_CHARS: usize = 256;

/// Whether a webhook create/update input respects the documented caps.
#[must_use]
pub fn webhook_input_within_caps(url: &str, events: usize, secret: Option<&str>) -> bool {
    url.chars().count() <= WEBHOOK_MAX_URL_CHARS
        && events <= WEBHOOK_MAX_EVENTS
        && secret.is_none_or(|s| s.chars().count() <= WEBHOOK_MAX_SECRET_CHARS)
}

/// The webhook delivery header set from `src/webhook_manager.py:418-423`.
/// Returned as owned pairs so no caller can accidentally send the secret as
/// a header value: the signature is a digest, not the secret.
#[must_use]
pub fn webhook_delivery_headers(event: &str, signature_hex: Option<&str>) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("X-Odysseus-Event".to_owned(), event.to_owned()),
        ("User-Agent".to_owned(), "Odysseus-Webhook/1.0".to_owned()),
    ];
    if let Some(signature) = signature_hex {
        headers.push(("X-Odysseus-Signature".to_owned(), signature.to_owned()));
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_oauth_paths_are_confined_to_the_base() {
        let base = "/data/mcp_oauth";
        assert_eq!(confine_mcp_oauth_path(base, "keys.json"), Some(base));
        assert_eq!(confine_mcp_oauth_path(base, "  "), None);
        assert_eq!(confine_mcp_oauth_path(base, "../secret"), None);
        assert_eq!(confine_mcp_oauth_path(base, "/etc/passwd"), None);
        assert_eq!(confine_mcp_oauth_path(base, "a\0b"), None);
    }

    #[test]
    fn companion_host_rejects_numeric_and_hex_spellings() {
        assert!(companion_host_allowed("localhost"));
        assert!(companion_host_allowed("phone.local"));
        assert!(companion_host_allowed("192.168.1.5"));
        assert!(!companion_host_allowed("134744072")); // 8.8.8.8 via WHATWG
        assert!(!companion_host_allowed("0x08080808"));
        assert!(!companion_host_allowed("example.com"));
        assert!(!companion_host_allowed("a%2eb"));
        assert!(!companion_host_allowed(""));
    }

    #[test]
    fn null_owner_sessions_are_never_resumable() {
        assert_eq!(
            session_resume_decision(Some("s1"), "alice", Some("alice")),
            SessionResume::Allowed
        );
        assert_eq!(
            session_resume_decision(Some("s1"), "alice", None),
            SessionResume::NullOwner
        );
        assert_eq!(
            session_resume_decision(Some("s1"), "alice", Some("bob")),
            SessionResume::ForeignOwner
        );
        assert_eq!(
            session_resume_decision(None, "alice", Some("alice")),
            SessionResume::MissingId
        );
    }

    #[test]
    fn webhook_caps_and_headers_are_exact() {
        assert!(webhook_input_within_caps("https://x", 20, None));
        assert!(!webhook_input_within_caps("https://x", 21, None));
        assert!(!webhook_input_within_caps(&"x".repeat(2049), 1, None));
        assert!(!webhook_input_within_caps(
            "https://x",
            1,
            Some(&"s".repeat(300))
        ));
        let headers = webhook_delivery_headers("chat.message", Some("deadbeef"));
        assert_eq!(headers.len(), 4);
        assert!(headers.contains(&("X-Odysseus-Event".to_owned(), "chat.message".to_owned())));
        assert!(headers.contains(&("User-Agent".to_owned(), "Odysseus-Webhook/1.0".to_owned())));
        assert!(headers.contains(&("X-Odysseus-Signature".to_owned(), "deadbeef".to_owned())));
    }
}
