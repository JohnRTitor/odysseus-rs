//! URL redaction for logs, ported from `core/log_safety.py`.
//!
//! Admin-configured endpoint URLs can carry credentials in the userinfo
//! (`https://user:pass@host`) or in the query string (`?api_key=...`). Logging
//! them raw leaks the secret. `redact_url` keeps scheme, host, port and path
//! (so diagnostics stay useful) and drops userinfo, query and fragment.
//! Reconstructing rather than string-replacing also means an encoded secret
//! cannot slip through a second spelling.

/// The replacement for a URL that cannot be parsed at all.
pub const UNPARSEABLE: &str = "<endpoint>";

/// Returns a URL safe for logs.
///
/// Python's `urlparse`/`urlunparse` lowercases nothing and preserves the
/// path verbatim; an IPv6 host is re-bracketed so `host:port` stays
/// unambiguous. An empty input yields an empty string, matching Python's
/// `urlunparse(('', '', '', '', '', ''))`.
#[must_use]
pub fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        // Python still parses a scheme-less string as a path; reconstruct it
        // with every component empty so it cannot carry a secret by accident.
        return if url.is_empty() {
            String::new()
        } else {
            UNPARSEABLE.to_owned()
        };
    };
    let scheme = &url[..scheme_end];
    let rest = &url[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let tail = &rest[authority_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];

    // Drop userinfo: the host is everything after the last '@'.
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(open) = hostport.find('[') {
        // IPv6 literal: keep the bracketed section and any port after ']'.
        let close = hostport.find(']').map_or(hostport.len(), |i| i + 1);
        let host = &hostport[open..close];
        let port = &hostport[close..];
        format!(
            "{host}{}",
            port.strip_prefix(':')
                .map_or(String::new(), |p| format!(":{p}"))
        )
    } else {
        hostport.to_owned()
    };

    if host.is_empty() || scheme.is_empty() {
        return UNPARSEABLE.to_owned();
    }
    format!("{scheme}://{host}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn userinfo_and_query_secrets_are_dropped() {
        assert_eq!(
            redact_url("https://admin:hunter2@api.example.com:8443/v1/chat?api_key=secret#frag"),
            "https://api.example.com:8443/v1/chat"
        );
        assert_eq!(
            redact_url("http://user:pass@host/path?token=abc"),
            "http://host/path"
        );
    }

    #[test]
    fn ipv6_hosts_keep_their_brackets_and_port() {
        assert_eq!(
            redact_url("https://user:pw@[fe80::1]:8080/v1?k=v"),
            "https://[fe80::1]:8080/v1"
        );
    }

    #[test]
    fn a_plain_url_keeps_scheme_host_port_and_path() {
        assert_eq!(
            redact_url("https://api.example.com/v1/models"),
            "https://api.example.com/v1/models"
        );
        assert_eq!(redact_url(""), "");
    }

    #[test]
    fn unparseable_input_fails_closed() {
        assert_eq!(redact_url("not-a-url"), UNPARSEABLE);
        assert_eq!(redact_url("://bad"), UNPARSEABLE);
    }
}
