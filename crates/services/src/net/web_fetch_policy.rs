//! Outbound web-fetch policy: force identity encoding and bound the body.
//!
//! Ported from `src/outbound_fetch.py:275-330` and the Python tests in
//! `tests/test_web_fetch_size_caps.py`. This is a §7 security invariant: a fetch
//! asks for `Accept-Encoding: identity` and **refuses** any compressed response,
//! because httpx would transparently decompress it and a few hundred bytes of
//! gzip could balloon past the byte cap after decoding.
//!
//! The module holds the pure decisions. The transport and the resolver are the
//! caller's — see `super::ssrf` for the pinned-IP validation that must run before
//! any connection.

use std::collections::BTreeMap;

/// Default download budget, from `constants.py:83`.
pub const SOFT_MAX_BYTES: u64 = 2_000_000;
/// Absolute ceiling even when the caller asks for more, from `constants.py:84`.
pub const HARD_MAX_BYTES: u64 = 20_000_000;
/// Redirects followed before failing; the loop runs `max + 1` times.
pub const MAX_REDIRECTS: usize = 5;

/// A response that claimed an encoding we refused to accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressedBody {
    /// The value of the `Content-Encoding` header, trimmed and lowercased.
    pub encoding: String,
}

impl std::fmt::Display for CompressedBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Refusing compressed response (Content-Encoding: {}) after requesting \
             identity: cannot bound decoded body size",
            self.encoding
        )
    }
}

impl std::error::Error for CompressedBody {}

/// Adds (or overwrites) `Accept-Encoding: identity` on a request.
///
/// The Python assigns after copying the caller's headers, so a caller cannot
/// ask for gzip by presetting the header — the assignment wins. HTTP header
/// names are case-insensitive, so every spelling of the name is removed first:
/// a `BTreeMap` is case-sensitive, and leaving `accept-encoding: gzip` beside
/// `Accept-Encoding: identity` would send BOTH through a case-insensitive
/// `HeaderMap` on conversion — defeating the invariant this guard exists for.
pub fn force_identity(headers: &mut BTreeMap<String, String>) {
    let preseeded: Vec<String> = headers
        .keys()
        .filter(|name| name.eq_ignore_ascii_case("accept-encoding"))
        .cloned()
        .collect();
    for name in preseeded {
        headers.remove(&name);
    }
    headers.insert("Accept-Encoding".to_owned(), "identity".to_owned());
}

/// Refuses a response carrying any encoding other than `identity`.
///
/// An absent header is fine; an empty or `identity` value is fine. Anything else
/// (gzip, br, deflate, a comma-separated chain) is rejected — the byte cap is
/// enforced on the wire bytes, so decoded bytes must equal wire bytes.
///
/// # Errors
///
/// Returns [`CompressedBody`] when the response declares any encoding other
/// than `identity`, so the caller must refuse the body before decompressing it.
pub fn check_content_encoding(headers: &BTreeMap<String, String>) -> Result<(), CompressedBody> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-encoding"))
        .map(|(_, value)| value.trim().to_lowercase())
        .unwrap_or_default();

    if value.is_empty() || value == "identity" {
        Ok(())
    } else {
        Err(CompressedBody { encoding: value })
    }
}

/// Effective byte cap: the caller's override, or the 2 MB soft default, clamped
/// to the 20 MB hard ceiling.
#[must_use]
pub const fn effective_cap(requested: Option<u64>) -> u64 {
    let chosen = match requested {
        Some(value) if value != 0 => value,
        _ => SOFT_MAX_BYTES,
    };
    if chosen > HARD_MAX_BYTES {
        HARD_MAX_BYTES
    } else {
        chosen
    }
}

/// Whether another redirect may be followed after `count` redirects so far.
#[must_use]
pub const fn may_redirect(count: usize) -> bool {
    count < MAX_REDIRECTS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(encoding: &str) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        out.insert("content-encoding".to_owned(), encoding.to_owned());
        out
    }

    #[test]
    fn the_request_always_advertises_identity() {
        let mut request = BTreeMap::new();
        request.insert("Accept-Encoding".to_owned(), "gzip".to_owned());
        force_identity(&mut request);
        assert_eq!(
            request.get("Accept-Encoding").map(String::as_str),
            Some("identity")
        );
    }

    #[test]
    fn a_lowercase_preseeded_gzip_header_cannot_survive() {
        // A case-sensitive BTreeMap would keep BOTH spellings; conversion to
        // a case-insensitive HeaderMap would then send gzip as well.
        let mut request = BTreeMap::new();
        request.insert("accept-encoding".to_owned(), "gzip".to_owned());
        force_identity(&mut request);
        assert_eq!(request.len(), 1);
        assert_eq!(
            request.get("Accept-Encoding").map(String::as_str),
            Some("identity")
        );
    }

    #[test]
    fn a_gzip_response_is_refused() {
        // tests/test_web_fetch_size_caps.py: test_rejects_compressed_response_that_ignored_identity
        let error = check_content_encoding(&headers("gzip")).expect_err("gzip must be refused");
        assert_eq!(error.encoding, "gzip");
        assert!(error.to_string().contains("Content-Encoding: gzip"));
        assert!(error.to_string().contains("cannot bound"));
    }

    #[test]
    fn identity_and_missing_are_accepted() {
        assert!(check_content_encoding(&headers("identity")).is_ok());
        assert!(check_content_encoding(&headers("")).is_ok());
        assert!(check_content_encoding(&BTreeMap::new()).is_ok());
    }

    #[test]
    fn case_and_whitespace_are_normalised() {
        assert!(check_content_encoding(&headers("  IDENTITY  ")).is_ok());
        assert_eq!(
            check_content_encoding(&headers(" GZip "))
                .expect_err("refused")
                .encoding,
            "gzip"
        );
    }

    #[test]
    fn the_soft_cap_is_two_megabytes() {
        assert_eq!(effective_cap(None), 2_000_000);
        assert_eq!(effective_cap(Some(0)), 2_000_000);
    }

    #[test]
    fn an_override_is_clamped_to_the_hard_ceiling() {
        assert_eq!(effective_cap(Some(500_000)), 500_000);
        assert_eq!(effective_cap(Some(50_000_000)), 20_000_000);
    }

    #[test]
    fn redirects_are_bounded() {
        for count in 0..MAX_REDIRECTS {
            assert!(may_redirect(count));
        }
        assert!(!may_redirect(MAX_REDIRECTS));
    }
}
