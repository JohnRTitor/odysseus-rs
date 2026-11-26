//! Error sanitisation for outbound integration failures.
//!
//! Ported from `src/webhook_manager.py:260-335`. Error text can carry the IPs,
//! bracketed host authorities and URLs of internal services; logging it raw
//! leaks exactly the topology the SSRF guard exists to hide. The Python applies
//! three passes in a deliberate order and Rust must preserve it:
//!
//! 1. IPv6 and bracketed authorities FIRST, so an IPv4-mapped form like
//!    `::ffff:192.168.0.1` is scrubbed as one unit rather than leaving a stray
//!    `::ffff:` behind when the IPv4 pass runs.
//! 2. Remaining bare IPv4 addresses and ports.
//! 3. URL hostnames.
//!
//! The Python validates loose candidates with `ipaddress.ip_address()` so that
//! clock times (`12:34:56`), MAC addresses and C++ (`std::vector`) are left
//! alone. Rust uses `IpAddr::from_str` for exactly that purpose — the scanner is
//! intentionally broad and the stdlib is the arbiter, never the scanner.

use std::{net::IpAddr, str::FromStr};

/// Replacement for any confirmed address.
const REDACTED: &str = "[redacted]";
/// Replacement for a URL's host portion.
const REDACTED_URL: &str = "[redacted-url]";
/// Default truncation, from the Python signature.
pub const DEFAULT_MAX_LEN: usize = 200;

/// Extracts one bracketed authority, dropping its trailing `:port` and `%zone`.
fn redact_candidate(token: &str) -> String {
    let bracketed = token.starts_with('[');
    let mut candidate = if bracketed {
        let Some(end) = token.find(']') else {
            return token.to_owned();
        };
        &token[1..end]
    } else {
        token
    };

    // A zone id is not part of the address the stdlib parses.
    if let Some((address, _zone)) = candidate.split_once('%') {
        candidate = address;
    }
    // The loose pattern can trail one stray ':' ("host ::1: down"); drop it
    // unless it is the "::" compression marker.
    if candidate.ends_with(':') && !candidate.ends_with("::") {
        candidate = &candidate[..candidate.len() - 1];
    }

    let Ok(address) = IpAddr::from_str(candidate) else {
        return token.to_owned();
    };
    // A bare token is redacted only when it is IPv6 (bare IPv4 belongs to the
    // dedicated pass); a bracketed authority is always a host, so either family
    // is redacted whole.
    if bracketed || address.is_ipv6() {
        REDACTED.to_owned()
    } else {
        token.to_owned()
    }
}

/// Matches the Python's bare `_IP_CANDIDATE` pattern starting at `start`:
/// `[0-9A-Fa-f]{0,4}(?::[0-9A-Fa-f]{0,4}){2,}` plus an optional dotted quad and
/// zone. Returns the byte end of the candidate, or `None` when fewer than two
/// colon groups follow.
///
/// Crucially the leading hex group may be EMPTY (`::1`) or NON-EMPTY
/// (`fe80::1`, `2001:db8::1`) — a scanner that only starts at `:` misses every
/// address whose first group is a hex word, which is the common link-local and
/// global form. The stdlib still decides whether the candidate is an address.
fn bare_ipv6_candidate_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let lead_start = i;
    while i < bytes.len() && i - lead_start < 4 && bytes[i].is_ascii_hexdigit() {
        i += 1;
    }

    let mut colons = 0;
    loop {
        if i >= bytes.len() || bytes[i] != b':' {
            break;
        }
        colons += 1;
        i += 1;
        let group_start = i;
        while i < bytes.len() && i - group_start < 4 && bytes[i].is_ascii_hexdigit() {
            i += 1;
        }
        // IPv4-mapped tail: :ffff:192.168.0.1 — the last "hex group" is really
        // the first octet, followed by three dotted ones.
        if i < bytes.len() && bytes[i] == b'.' {
            let mut dots = 0;
            while i < bytes.len() && dots < 3 && bytes[i] == b'.' {
                i += 1;
                let digit_start = i;
                while i < bytes.len() && i - digit_start < 3 && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                dots += 1;
            }
            break;
        }
    }
    if colons < 2 {
        return None;
    }

    // A zone id (fe80::1%eth0) is part of the matched token even though the
    // stdlib parser ignores it — redacting only the address would leave the
    // interface name visible.
    if i < bytes.len() && bytes[i] == b'%' {
        i += 1;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.' | b'-'))
        {
            i += 1;
        }
    }
    Some(i)
}

/// Pass 1: bracketed authorities and bare IPv6 runs, validated by the stdlib.
fn redact_ipv6_pass(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < bytes.len() {
        // Python's bracketed candidate is `\[[^\[\]\s]*\]`: a bracket span
        // CONTAINING WHITESPACE is not a host authority. Accepting it here
        // would consume the span and skip the bare IPv6 inside it, leaking
        // e.g. `fe80::1` from `[error at fe80::1]` — the critic's finding.
        if bytes[pos] == b'['
            && let Some(end) = text[pos..].find(']')
            && !text[pos + 1..pos + end]
                .bytes()
                .any(|byte| byte.is_ascii_whitespace() || byte == b'[')
        {
            let close = pos + end + 1;
            let mut token_end = close;
            // A host authority may carry a :port immediately after `]`.
            if token_end < bytes.len() && bytes[token_end] == b':' {
                let digits = token_end + 1;
                let mut cursor = digits;
                while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                    cursor += 1;
                }
                if cursor > digits {
                    token_end = cursor;
                }
            }
            let token = &text[pos..token_end];
            out.push_str(&redact_candidate(token));
            pos = token_end;
            continue;
        }
        // The Python's negative lookbehind `(?<![\w.:%])` on the leading hex
        // group: a candidate cannot start mid-word, after a dot, colon or zone.
        let boundary = pos == 0
            || !(bytes[pos - 1].is_ascii_alphanumeric()
                || bytes[pos - 1] == b'_'
                || matches!(bytes[pos - 1], b'.' | b':' | b'%'));
        if boundary
            && let Some(end) = bare_ipv6_candidate_end(bytes, pos)
            && end > pos
        {
            let token = &text[pos..end];
            out.push_str(&redact_candidate(token));
            pos = end;
            continue;
        }
        // `pos` advances only by `len_utf8()`, so it is always a char boundary,
        // and the loop condition guarantees `text[pos..]` is non-empty.
        #[expect(
            clippy::expect_used,
            reason = "proven invariant: pos is a char boundary and pos < len"
        )]
        let ch = text[pos..]
            .chars()
            .next()
            .expect("pos is a char boundary below len");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

/// Matches Python's `\d{1,3}\.\d{1,3}\.\d{1,3}\.\d{1,3}(:\d+)?` starting at
/// `start`. Crucially it consumes EXACTLY four octets: a sentence-final dot
/// after the address, and a dot after a `:port`, are left for the caller.
/// A maximal digits-and-dots run would swallow that dot and make the four-part
/// check fail, leaking the address verbatim — the critic's confirmed finding.
/// Like Python, no octet range validation is applied: over-draft redaction is
/// safe, under-redaction is not.
fn ipv4_candidate_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    for octet in 0..4 {
        let digit_start = i;
        while i < bytes.len() && i - digit_start < 3 && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == digit_start {
            return None;
        }
        if octet < 3 {
            if i >= bytes.len() || bytes[i] != b'.' {
                return None;
            }
            i += 1;
        }
    }
    if i < bytes.len() && bytes[i] == b':' {
        let port_start = i + 1;
        let mut cursor = port_start;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor > port_start {
            i = cursor;
        }
    }
    Some(i)
}

/// Pass 2: bare IPv4 addresses, with an optional `:port`, replaced as a unit.
fn redact_ipv4_pass(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while pos < bytes.len() {
        if let Some(end) = ipv4_candidate_end(bytes, pos) {
            out.push_str(REDACTED);
            pos = end;
            continue;
        }
        // Same proven invariant as the IPv6 pass: pos is a char boundary and
        // the loop condition guarantees text[pos..] is non-empty.
        #[expect(
            clippy::expect_used,
            reason = "proven invariant: pos is a char boundary and pos < len"
        )]
        let ch = text[pos..]
            .chars()
            .next()
            .expect("pos is a char boundary below len");
        out.push(ch);
        pos += ch.len_utf8();
    }
    out
}

/// Pass 3: URLs, replacing scheme **and** host authority as one unit.
///
/// The Python pattern `https?://[^\s/]+` matches from `http` through the host,
/// so the replacement drops the scheme too — `GET https://host/path` becomes
/// `GET [redacted-url]/path`. Keeping the scheme would leave the host type
/// recoverable and disagree with the Python oracle.
fn redact_url_pass(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let http = rest.find("http://");
        let https = rest.find("https://");
        let candidate = match (http, https) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let Some(scheme_pos) = candidate else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..scheme_pos]);
        out.push_str(REDACTED_URL);
        let after_scheme = &rest[scheme_pos..];
        let scheme_len = if after_scheme.starts_with("https://") {
            "https://".len()
        } else {
            "http://".len()
        };
        let tail = &after_scheme[scheme_len..];
        let host_end = tail
            .find(|ch: char| ch.is_whitespace() || ch == '/')
            .unwrap_or(tail.len());
        rest = &tail[host_end..];
    }
}

/// Strips potentially sensitive details from an error message.
///
/// The three passes are ordered as in the Python; changing the order can leave
/// a partial IPv4-mapped IPv6 address in the output. The result is truncated to
/// `max_len` **bytes** at a character boundary, so a multi-byte message never
/// panics and never ends mid-codepoint.
#[must_use]
pub fn sanitize_error(error: &str, max_len: usize) -> String {
    let cleaned = redact_url_pass(&redact_ipv4_pass(&redact_ipv6_pass(error)));
    if cleaned.len() <= max_len {
        return cleaned;
    }
    let mut end = max_len;
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    cleaned[..end].to_owned()
}

/// The default-cap convenience used by delivery logging.
#[must_use]
pub fn sanitize(error: &str) -> String {
    sanitize_error(error, DEFAULT_MAX_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_ipv4_and_its_port_are_one_redaction() {
        assert_eq!(
            sanitize("connect 192.168.0.1:8080 failed"),
            "connect [redacted] failed"
        );
    }

    #[test]
    fn a_bracketed_ipv6_authority_is_redacted_whole() {
        assert_eq!(
            sanitize("host [fe80::1%eth0]:8080 refused"),
            "host [redacted] refused"
        );
    }

    #[test]
    fn an_ipv4_mapped_ipv6_does_not_leave_a_stray_prefix() {
        // Ordering matters: the IPv4 pass would eat 192.168.0.1 and leave
        // "::ffff:" behind if it ran first.
        let out = sanitize("to ::ffff:192.168.0.1 failed");
        assert!(!out.contains("::ffff"));
        assert!(!out.contains("192.168"));
        assert!(out.contains("[redacted]"));
    }

    #[test]
    fn a_bare_ipv6_is_redacted() {
        assert_eq!(sanitize("to ::1 failed"), "to [redacted] failed");
    }

    #[test]
    fn an_ipv6_starting_with_a_hex_group_is_redacted() {
        // The critic's HIGH finding: a scanner that only starts at ':' misses
        // every address whose first group is a hex word — the common link-local
        // and global forms.
        assert_eq!(sanitize("to fe80::1 failed"), "to [redacted] failed");
        assert_eq!(sanitize("to 2001:db8::1 failed"), "to [redacted] failed");
        assert_eq!(sanitize("to a::1 failed"), "to [redacted] failed");
    }

    #[test]
    fn a_zone_id_is_part_of_the_bare_redaction() {
        // The critic's LOW finding: leaving %eth0 behind leaks the interface.
        assert_eq!(sanitize("to fe80::1%eth0 failed"), "to [redacted] failed");
        assert_eq!(sanitize("::1%eth0"), "[redacted]");
    }

    #[test]
    fn a_trailing_dot_after_an_ipv4_is_not_swallowed() {
        // The critic's MEDIUM finding: a maximal digits+dots run absorbed the
        // sentence-final period, making the four-part check fail and leaking
        // the address. Python's regex stops after the fourth octet.
        assert_eq!(sanitize("connect to 10.0.0.1."), "connect to [redacted].");
        assert_eq!(sanitize("host 192.168.1.5."), "host [redacted].");
    }

    #[test]
    fn a_dot_after_an_ipv4_port_is_not_swallowed() {
        assert_eq!(
            sanitize("failed to reach 10.0.0.1:8080."),
            "failed to reach [redacted]."
        );
    }

    #[test]
    fn a_bracketed_span_with_whitespace_does_not_hide_an_ipv6() {
        // The critic's finding: Python's `\[[^\[\]\s]*\]` skips this span,
        // so the bare IPv6 pass still sees and redacts the address.
        assert_eq!(
            sanitize("host [error at fe80::1] refused"),
            "host [error at [redacted]] refused"
        );
        assert_eq!(
            sanitize("[connected to 2001:db8::1]"),
            "[connected to [redacted]]"
        );
    }

    #[test]
    fn clock_times_and_cpp_scope_operators_are_left_alone() {
        // The stdlib validator, not the scanner, decides what is an address.
        assert_eq!(sanitize("at 12:34:56"), "at 12:34:56");
        assert_eq!(sanitize("std::vector failed"), "std::vector failed");
    }

    #[test]
    fn a_url_host_is_redacted_but_the_path_is_kept() {
        assert_eq!(
            sanitize("GET https://internal.example.org/v1/items failed"),
            "GET [redacted-url]/v1/items failed"
        );
    }

    #[test]
    fn the_output_is_truncated_to_the_default_cap() {
        let out = sanitize(&"x".repeat(500));
        assert_eq!(out.len(), DEFAULT_MAX_LEN);
    }

    #[test]
    fn truncation_never_splits_a_multibyte_character() {
        let out = sanitize_error(&"é".repeat(200), 101);
        assert!(out.is_char_boundary(out.len()));
        assert_eq!(out.chars().count(), 50);
    }

    #[test]
    fn a_mac_address_is_not_mistaken_for_ipv6() {
        assert_eq!(sanitize("mac 00:1a:2b:3c:4d:5e"), "mac 00:1a:2b:3c:4d:5e");
    }
}
