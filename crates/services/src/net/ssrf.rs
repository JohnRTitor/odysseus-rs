//! Configurable SSRF policy for user-supplied outbound URLs.
//!
//! This is the single guard that replaces `src/url_safety.py` (permissive,
//! local-first outbound checks) and `src/url_security.py` (strict public-URL
//! checks) from Odysseus. [`Mode::Outbound`] preserves the former, including
//! its `block_private` switch; [`Mode::PublicOnly`] preserves the latter,
//! including its length cap and internal-hostname denylist.
//!
//! Both modes resolve the host to **all** A and AAAA records and classify every
//! answer: a single disallowed answer rejects the URL. The resolver is injected
//! by the caller ([`Resolver`]) so policy decisions need no DNS or sockets.
//!
//! # DNS-rebinding / pinning contract
//!
//! A successful [`validate`] returns the exact, de-duplicated IP set that was
//! checked in [`ValidatedUrl::resolved_ips`]. A transport **must** connect to
//! one of those addresses rather than resolving the host a second time:
//! re-resolution at connect time reopens the DNS-rebinding race (a host that
//! answers with a public IP for the guard and with `169.254.169.254` for the
//! connect would otherwise receive the request with its auth headers).
//! Only the socket destination changes — the original host must still be used
//! for the `Host` header and TLS SNI. This module records the decision; it
//! deliberately contains no transport code.
//!
//! Ambiguous input fails closed: an unparseable URL, a failed resolver, an
//! empty DNS answer, or an invalid DNS record is an error, never a permission.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// Which of the two Python policies to apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// `url_safety.py`: private/loopback LAN targets are allowed by default.
    ///
    /// Link-local (cloud metadata), multicast, reserved and unspecified
    /// addresses are always rejected. `block_private` adds RFC-1918, loopback,
    /// RFC-6598 shared/CGNAT and the non-globally-routable ranges to the deny
    /// list for exposed multi-tenant deployments.
    Outbound {
        /// Reject private, loopback and shared/special ranges too.
        block_private: bool,
    },
    /// `url_security.py`: only globally-routable public HTTP(S) endpoints.
    ///
    /// Also rejects internal host names and suffixes, enforces a length cap,
    /// and requires every DNS answer to be public.
    PublicOnly,
}

/// The complete configuration for one validation call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    /// The permission mode (permissive outbound or strict public-only).
    pub mode: Mode,
    /// Maximum length in characters. Enforced only in [`Mode::PublicOnly`];
    /// the permissive Python guard has no length cap.
    pub max_length: usize,
}

impl Policy {
    /// Local-first outbound policy, matching `check_outbound_url`'s default.
    #[must_use]
    pub fn outbound(block_private: bool) -> Self {
        Self {
            mode: Mode::Outbound { block_private },
            max_length: usize::MAX,
        }
    }

    /// Strict public-endpoint policy, matching `validate_public_http_url`.
    #[must_use]
    pub fn public_only() -> Self {
        Self {
            mode: Mode::PublicOnly,
            max_length: 2048,
        }
    }

    /// Override the strict mode's maximum URL length (Python's `max_length`).
    #[must_use]
    pub fn with_max_length(mut self, max_length: usize) -> Self {
        self.max_length = max_length;
        self
    }
}

/// Why a URL was rejected.
///
/// `Display` renders the reason strings used by the Python guard, so callers
/// can show the same message and the behavioural oracle can compare them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrfError {
    /// Empty or whitespace-only URL (permissive mode).
    EmptyUrl,
    /// Scheme is not `http` or `https`; holds the lower-cased scheme or `(none)`.
    InvalidScheme(String),
    /// The authority has no host.
    MissingHost,
    /// URL parsing failed (for example an unclosed IPv6 literal).
    Unparseable(String),
    /// The injected resolver failed; holds its error message.
    ResolutionFailed(String),
    /// The resolver produced no addresses at all.
    UnresolvableHost,
    /// The resolver produced addresses but none of them parse as an IP.
    NoUsableIp,
    /// Link-local address: the cloud instance-metadata SSRF vector.
    LinkLocal(IpAddr),
    /// Multicast, reserved or unspecified address.
    Disallowed(IpAddr),
    /// Private, loopback, shared or non-globally-routable address in lockdown.
    Private(IpAddr),
    /// Strict-mode generic rejection (internal host, private DNS answer, ...).
    NotPublic,
    /// Strict mode's URL length cap was exceeded.
    UrlTooLong,
    /// A strict-mode `ValueError` whose text is propagated verbatim.
    RawValueError(String),
}

impl fmt::Display for SsrfError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyUrl => f.write_str("URL is required"),
            Self::InvalidScheme(scheme) => {
                write!(f, "scheme must be http or https, got '{scheme}'")
            }
            Self::MissingHost => f.write_str("URL has no host"),
            Self::Unparseable(why) => write!(f, "unparseable URL: {why}"),
            Self::ResolutionFailed(why) => write!(f, "host does not resolve: {why}"),
            Self::UnresolvableHost => f.write_str("host does not resolve"),
            Self::NoUsableIp => f.write_str("host does not resolve to an IP"),
            Self::LinkLocal(ip) => {
                write!(
                    f,
                    "link-local address blocked (SSRF metadata risk): {}",
                    display_ip(*ip)
                )
            }
            Self::Disallowed(ip) => write!(f, "disallowed address: {}", display_ip(*ip)),
            Self::Private(ip) => write!(
                f,
                "private/shared/loopback address blocked: {}",
                display_ip(*ip)
            ),
            Self::NotPublic => f.write_str("URL must point to a public HTTP(S) endpoint"),
            Self::UrlTooLong => f.write_str("URL is too long"),
            Self::RawValueError(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SsrfError {}

/// A URL that passed the policy, with the addresses the caller must pin to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedUrl {
    /// The trimmed URL (`url.strip()` in Python).
    pub url: String,
    /// The lower-cased host from the URL authority.
    pub host: String,
    /// Every parseable DNS answer, in resolver order, de-duplicated, with any
    /// IPv6 zone identifier removed. These are the addresses the guard
    /// approved: connect to one of them and keep SNI/`Host` as `host`.
    pub resolved_ips: Vec<IpAddr>,
}

/// Injects host resolution into [`validate`].
///
/// Returning the raw A/AAAA strings (rather than parsed addresses) mirrors the
/// Python resolvers: the permissive guard skips records it cannot parse, while
/// the strict guard fails closed on them.
pub trait Resolver {
    /// Resolve `host` to its A/AAAA address strings.
    ///
    /// # Errors
    /// Any failure (unknown host, unavailable DNS, ...) is reportable as an
    /// error message; both modes fail closed when resolution fails.
    fn resolve(&self, host: &str) -> Result<Vec<String>, String>;
}

impl<F> Resolver for F
where
    F: Fn(&str) -> Result<Vec<String>, String>,
{
    fn resolve(&self, host: &str) -> Result<Vec<String>, String> {
        self(host)
    }
}

/// Validate a user-supplied outbound URL against `policy`.
///
/// Returns the trimmed URL and the validated IP set for pinning, or the exact
/// reason it was rejected. No DNS is performed here: `resolver` is called at
/// most once, and only for a non-literal host in the selected mode.
///
/// # Errors
/// Returns [`SsrfError`] for a missing/invalid scheme or host, an unparseable
/// URL, a failed or empty resolution, an unparseable strict-mode DNS answer, a
/// rejected IP classification, or a strict-mode length-cap violation.
pub fn validate<R: Resolver + ?Sized>(
    url: &str,
    policy: &Policy,
    resolver: &R,
) -> Result<ValidatedUrl, SsrfError> {
    let cleaned = py_strip(url);
    let strict = policy.mode == Mode::PublicOnly;
    if strict && cleaned.chars().count() > policy.max_length {
        return Err(SsrfError::UrlTooLong);
    }
    if cleaned.is_empty() {
        return Err(if strict {
            SsrfError::NotPublic
        } else {
            SsrfError::EmptyUrl
        });
    }

    let parsed = parse_url(cleaned).map_err(|why| {
        if strict {
            SsrfError::RawValueError(why.to_owned())
        } else {
            SsrfError::Unparseable(why.to_owned())
        }
    })?;
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return Err(if strict {
            SsrfError::NotPublic
        } else {
            SsrfError::InvalidScheme(if parsed.scheme.is_empty() {
                "(none)".to_owned()
            } else {
                parsed.scheme
            })
        });
    }
    let Some(host) = parsed.host else {
        return Err(if strict {
            SsrfError::NotPublic
        } else {
            SsrfError::MissingHost
        });
    };
    let host = py_strip(&host).to_lowercase();
    if host.is_empty() {
        return Err(if strict {
            SsrfError::NotPublic
        } else {
            SsrfError::MissingHost
        });
    }

    match policy.mode {
        Mode::Outbound { block_private } => {
            validate_outbound(cleaned, &host, block_private, resolver)
        }
        Mode::PublicOnly => validate_public(cleaned, &host, resolver),
    }
}

/// Strict-mode predicate equivalent to Python's `is_public_http_url`.
///
/// A generic rejection is simply `false`, but a DNS record that cannot be
/// parsed propagates as an error, just as `ipaddress` raises `ValueError` in
/// the source. Like Python's `is_public_http_url`, this predicate has no
/// length cap — the cap belongs to `validate_public_http_url` only.
///
/// # Errors
/// Returns [`SsrfError::RawValueError`] when a strict-mode DNS answer cannot
/// be parsed; all generic policy rejections become `Ok(false)`.
pub fn is_public_url<R: Resolver + ?Sized>(url: &str, resolver: &R) -> Result<bool, SsrfError> {
    let policy = Policy::public_only().with_max_length(usize::MAX);
    match validate(url, &policy, resolver) {
        Ok(_) => Ok(true),
        Err(SsrfError::NotPublic) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Python's `str.strip()`, including the four Unicode separator characters it
/// treats as whitespace but Rust's `char::is_whitespace` does not.
fn py_strip(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{001c}'..='\u{001f}'))
}

struct Parsed {
    /// `urlparse` lower-cases the scheme.
    scheme: String,
    host: Option<String>,
}

/// Minimal `urlparse` equivalent for the scheme/authority fields this policy
/// reads. Query, fragment, path and port are deliberately not interpreted.
fn parse_url(value: &str) -> Result<Parsed, &'static str> {
    let colon = value.find(':');
    let scheme = colon
        .filter(|&i| is_scheme(&value[..i]))
        .map_or("", |i| &value[..i]);
    let rest = if scheme.is_empty() {
        value
    } else {
        &value[scheme.len() + 1..]
    };
    let Some(authority_and_rest) = rest.strip_prefix("//") else {
        return Ok(Parsed {
            scheme: scheme.to_lowercase(),
            host: None,
        });
    };
    let end = authority_and_rest
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_rest.len());
    let authority = &authority_and_rest[..end];
    if authority
        .find('[')
        .is_some_and(|open| authority[open..].find(']').is_none())
    {
        return Err("Invalid IPv6 URL");
    }

    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(inner) = hostport.strip_prefix('[') {
        inner.split_once(']').map_or("", |(h, _)| h)
    } else {
        hostport.split_once(':').map_or(hostport, |(h, _)| h)
    };
    Ok(Parsed {
        scheme: scheme.to_lowercase(),
        host: (!host.is_empty()).then(|| host.to_lowercase()),
    })
}

fn is_scheme(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic()
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

/// Parse one resolver answer, stripping an IPv6 zone identifier first.
fn parse_ip(raw: &str) -> Option<IpAddr> {
    let address = if raw.contains(':') {
        raw.split_once('%').map_or(raw, |(ip, _)| ip)
    } else {
        raw
    };
    address.parse::<IpAddr>().ok()
}

/// Python prints a mapped address using its embedded IPv4 form, and both
/// Python classifiers judge the embedded address rather than the `::ffff:` shell.
fn display_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

fn validate_outbound<R: Resolver + ?Sized>(
    cleaned: &str,
    host: &str,
    block_private: bool,
    resolver: &R,
) -> Result<ValidatedUrl, SsrfError> {
    let raw = resolver
        .resolve(host)
        .map_err(SsrfError::ResolutionFailed)?;
    if raw.is_empty() {
        return Err(SsrfError::UnresolvableHost);
    }

    let mut saw_ip = false;
    let mut ips = Vec::with_capacity(raw.len());
    for answer in raw {
        let Some(ip) = parse_ip(&answer) else {
            continue;
        };
        saw_ip = true;
        let traits = classify(ip);
        if traits.has(IpTraits::LINK_LOCAL) {
            return Err(SsrfError::LinkLocal(ip));
        }
        if traits.has(IpTraits::MULTICAST | IpTraits::RESERVED | IpTraits::UNSPECIFIED) {
            return Err(SsrfError::Disallowed(ip));
        }
        if block_private && (traits.has(IpTraits::PRIVATE | IpTraits::LOOPBACK) || is_shared_v4(ip))
        {
            return Err(SsrfError::Private(ip));
        }
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    if !saw_ip {
        return Err(SsrfError::NoUsableIp);
    }
    Ok(ValidatedUrl {
        url: cleaned.to_owned(),
        host: host.to_owned(),
        resolved_ips: ips,
    })
}

fn validate_public<R: Resolver + ?Sized>(
    cleaned: &str,
    host: &str,
    resolver: &R,
) -> Result<ValidatedUrl, SsrfError> {
    const INTERNAL_HOSTNAMES: [&str; 3] = ["localhost", "metadata", "metadata.google.internal"];
    const INTERNAL_SUFFIXES: [&str; 5] = [".localhost", ".local", ".internal", ".lan", ".intranet"];

    if INTERNAL_HOSTNAMES.contains(&host) || INTERNAL_SUFFIXES.iter().any(|s| host.ends_with(s)) {
        return Err(SsrfError::NotPublic);
    }
    if let Some(ip) = parse_ip(host) {
        return if is_blocked_public(ip) {
            Err(SsrfError::NotPublic)
        } else {
            Ok(ValidatedUrl {
                url: cleaned.to_owned(),
                host: host.to_owned(),
                resolved_ips: vec![ip],
            })
        };
    }

    // The strict Python resolver propagates a `ValueError` when getaddrinfo
    // returns something `ipaddress` cannot parse; fail closed the same way.
    let raw = resolver.resolve(host).map_err(|_| SsrfError::NotPublic)?;
    if raw.is_empty() {
        return Err(SsrfError::NotPublic);
    }
    let mut ips = Vec::with_capacity(raw.len());
    for answer in raw {
        let Some(ip) = parse_ip(&answer) else {
            return Err(SsrfError::RawValueError(format!(
                "'{answer}' does not appear to be an IPv4 or IPv6 address"
            )));
        };
        if is_blocked_public(ip) {
            return Err(SsrfError::NotPublic);
        }
        if !ips.contains(&ip) {
            ips.push(ip);
        }
    }
    Ok(ValidatedUrl {
        url: cleaned.to_owned(),
        host: host.to_owned(),
        resolved_ips: ips,
    })
}

/// Independent IP classification facts, packed into one byte (AGENTS §12.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct IpTraits(u8);

impl std::ops::BitOr for IpTraits {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl IpTraits {
    const PRIVATE: Self = Self(1 << 0);
    const LOOPBACK: Self = Self(1 << 1);
    const LINK_LOCAL: Self = Self(1 << 2);
    const MULTICAST: Self = Self(1 << 3);
    const UNSPECIFIED: Self = Self(1 << 4);
    const RESERVED: Self = Self(1 << 5);

    const fn has(self, flag: Self) -> bool {
        self.0 & flag.0 != 0
    }

    const fn with(mut self, flag: Self, present: bool) -> Self {
        if present {
            self.0 |= flag.0;
        }
        self
    }
}

/// Python 3.14's `ipaddress` property values, including its IPv4-mapped-IPv6
/// delegation (every property of `::ffff:a.b.c.d` is that of `a.b.c.d`).
fn classify(ip: IpAddr) -> IpTraits {
    match ip {
        IpAddr::V4(v4) => classify_v4(v4),
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map_or_else(|| classify_v6(v6), classify_v4),
    }
}

fn classify_v4(ip: Ipv4Addr) -> IpTraits {
    // CPython 3.14 `_IPv4Constants`: IANA IPv4 special-purpose registry, with
    // 100.64.0.0/10 deliberately excluded from `is_private`.
    const PRIVATE: [(u32, u8); 14] = [
        (0x0000_0000, 8),  // 0.0.0.0/8
        (0x0a00_0000, 8),  // 10.0.0.0/8
        (0x7f00_0000, 8),  // 127.0.0.0/8
        (0xa9fe_0000, 16), // 169.254.0.0/16
        (0xac10_0000, 12), // 172.16.0.0/12
        (0xc000_0000, 24), // 192.0.0.0/24
        (0xc000_00aa, 31), // 192.0.0.170/31
        (0xc000_0200, 24), // 192.0.2.0/24
        (0xc0a8_0000, 16), // 192.168.0.0/16
        (0xc612_0000, 15), // 198.18.0.0/15
        (0xc633_6400, 24), // 198.51.100.0/24
        (0xcb00_7100, 24), // 203.0.113.0/24
        (0xf000_0000, 4),  // 240.0.0.0/4
        (0xffff_ffff, 32), // 255.255.255.255/32
    ];
    const EXCEPTIONS: [(u32, u8); 2] = [
        (0xc000_0009, 32), // 192.0.0.9/32
        (0xc000_000a, 32), // 192.0.0.10/32
    ];
    let bits = u32::from(ip);
    IpTraits::default()
        .with(
            IpTraits::PRIVATE,
            in_networks(bits, &PRIVATE) && !in_networks(bits, &EXCEPTIONS),
        )
        .with(IpTraits::LOOPBACK, in_networks(bits, &[(0x7f00_0000, 8)]))
        .with(
            IpTraits::LINK_LOCAL,
            in_networks(bits, &[(0xa9fe_0000, 16)]),
        )
        .with(IpTraits::MULTICAST, in_networks(bits, &[(0xe000_0000, 4)]))
        .with(IpTraits::UNSPECIFIED, bits == 0)
        .with(IpTraits::RESERVED, in_networks(bits, &[(0xf000_0000, 4)]))
}

fn classify_v6(ip: Ipv6Addr) -> IpTraits {
    // CPython 3.14 `_IPv6Constants`.
    const PRIVATE: [(u128, u8); 11] = [
        (1, 128),                         // ::1/128
        (0, 128),                         // ::/128
        (0xffffu128 << 32, 96),           // ::ffff:0:0/96
        (0x0064_ff9b_0001u128 << 80, 48), // 64:ff9b:1::/48
        (0x0100u128 << 112, 64),          // 100::/64
        (0x2001u128 << 112, 23),          // 2001::/23
        (0x2001_0db8u128 << 96, 32),      // 2001:db8::/32
        (0x2002u128 << 112, 16),          // 2002::/16
        (0x3fffu128 << 112, 20),          // 3fff::/20
        (0xfc00u128 << 112, 7),           // fc00::/7
        (0xfe80u128 << 112, 10),          // fe80::/10
    ];
    const EXCEPTIONS: [(u128, u8); 6] = [
        (0x2001_0001_0000_0000_0000_0000_0000_0001, 128), // 2001:1::1/128
        (0x2001_0001_0000_0000_0000_0000_0000_0002, 128), // 2001:1::2/128
        (0x2001_0003u128 << 96, 32),                      // 2001:3::/32
        (0x2001_0004_0112u128 << 80, 48),                 // 2001:4:112::/48
        (0x2001_0020u128 << 96, 28),                      // 2001:20::/28
        (0x2001_0030u128 << 96, 28),                      // 2001:30::/28
    ];
    const RESERVED: [(u128, u8); 15] = [
        (0, 8),                 // ::/8
        (0x0100u128 << 112, 8), // 100::/8
        (0x0200u128 << 112, 7), // 200::/7
        (0x0400u128 << 112, 6), // 400::/6
        (0x0800u128 << 112, 5), // 800::/5
        (0x1000u128 << 112, 4), // 1000::/4
        (0x4000u128 << 112, 3), // 4000::/3
        (0x6000u128 << 112, 3), // 6000::/3
        (0x8000u128 << 112, 3), // 8000::/3
        (0xa000u128 << 112, 3), // A000::/3
        (0xc000u128 << 112, 3), // C000::/3
        (0xe000u128 << 112, 4), // E000::/4
        (0xf000u128 << 112, 5), // F000::/5
        (0xf800u128 << 112, 6), // F800::/6
        (0xfe00u128 << 112, 9), // FE00::/9
    ];
    let bits = u128::from(ip);
    IpTraits::default()
        .with(
            IpTraits::PRIVATE,
            in_networks(bits, &PRIVATE) && !in_networks(bits, &EXCEPTIONS),
        )
        .with(IpTraits::LOOPBACK, bits == 1)
        .with(
            IpTraits::LINK_LOCAL,
            in_networks(bits, &[(0xfe80u128 << 112, 10)]),
        )
        .with(
            IpTraits::MULTICAST,
            in_networks(bits, &[(0xff00u128 << 112, 8)]),
        )
        .with(IpTraits::UNSPECIFIED, bits == 0)
        .with(IpTraits::RESERVED, in_networks(bits, &RESERVED))
}

fn is_shared_v4(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => in_networks(u32::from(v4), &[(0x6440_0000, 10)]),
        IpAddr::V6(_) => false,
    }
}

fn is_blocked_public(ip: IpAddr) -> bool {
    const BLOCKED_V4: [(u32, u8); 7] = [
        (0x0000_0000, 8),  // 0.0.0.0/8
        (0x0a00_0000, 8),  // 10.0.0.0/8
        (0x6440_0000, 10), // 100.64.0.0/10
        (0x7f00_0000, 8),  // 127.0.0.0/8
        (0xa9fe_0000, 16), // 169.254.0.0/16
        (0xac10_0000, 12), // 172.16.0.0/12
        (0xc0a8_0000, 16), // 192.168.0.0/16
    ];
    const BLOCKED_V6: [(u128, u8); 4] = [
        (0, 128),                // ::/128
        (1, 128),                // ::1/128
        (0xfc00u128 << 112, 7),  // fc00::/7
        (0xfe80u128 << 112, 10), // fe80::/10
    ];
    let in_explicit_net = match ip {
        IpAddr::V4(v4) => in_networks(u32::from(v4), &BLOCKED_V4),
        IpAddr::V6(v6) => in_networks(u128::from(v6), &BLOCKED_V6),
    };
    let traits = classify(ip);
    in_explicit_net
        || traits.has(
            IpTraits::PRIVATE
                | IpTraits::LOOPBACK
                | IpTraits::LINK_LOCAL
                | IpTraits::MULTICAST
                | IpTraits::UNSPECIFIED
                | IpTraits::RESERVED,
        )
}

trait IpBits: Copy + PartialEq {
    /// Zero out all bits outside the given CIDR prefix (0 means all zeros).
    fn masked_prefix(self, prefix: u8) -> Self;
}

impl IpBits for u32 {
    fn masked_prefix(self, prefix: u8) -> Self {
        let shift = 32_u32.saturating_sub(u32::from(prefix));
        self & u32::MAX.checked_shl(shift).unwrap_or(0)
    }
}

impl IpBits for u128 {
    fn masked_prefix(self, prefix: u8) -> Self {
        let shift = 128_u32.saturating_sub(u32::from(prefix));
        self & u128::MAX.checked_shl(shift).unwrap_or(0)
    }
}

fn in_networks<T: IpBits>(bits: T, networks: &[(T, u8)]) -> bool {
    networks
        .iter()
        .any(|&(network, prefix)| bits.masked_prefix(prefix) == network.masked_prefix(prefix))
}

#[cfg(test)]
mod tests {
    use super::{IpAddr, Mode, Policy, SsrfError, ValidatedUrl, is_public_url, parse_ip, validate};

    fn resolver<'a>(
        entries: &'a [(&'a str, &'a [&'a str])],
    ) -> impl Fn(&str) -> Result<Vec<String>, String> + 'a {
        move |host| {
            entries
                .iter()
                .find(|(name, _)| *name == host)
                .map(|(_, ips)| ips.iter().map(|ip| (*ip).to_owned()).collect())
                .ok_or_else(|| format!("unresolvable: {host}"))
        }
    }

    fn ip(value: &str) -> IpAddr {
        value.parse::<IpAddr>().expect("test IP literal")
    }

    fn ok(url: &str, policy: &Policy, entries: &[(&str, &[&str])]) -> ValidatedUrl {
        validate(url, policy, &resolver(entries)).expect("URL should pass the guard")
    }

    fn reason(url: &str, policy: &Policy, entries: &[(&str, &[&str])]) -> String {
        validate(url, policy, &resolver(entries))
            .expect_err("URL should be rejected")
            .to_string()
    }

    #[test]
    fn permissive_allows_public_and_keeps_local_first_default() {
        let entries = [
            ("example.com", &["93.184.216.34"][..]),
            ("localhost", &["127.0.0.1"][..]),
            ("nas.local", &["192.168.1.50"][..]),
        ];
        let policy = Policy::outbound(false);
        assert_eq!(
            ok("https://example.com/v1/embeddings", &policy, &entries).host,
            "example.com"
        );
        assert!(
            ok("http://localhost:8080/v1", &policy, &entries)
                .resolved_ips
                .contains(&ip("127.0.0.1"))
        );
        assert_eq!(
            ok("http://nas.local:1234/v1", &policy, &entries).resolved_ips,
            vec![ip("192.168.1.50")]
        );
    }

    #[test]
    fn metadata_is_blocked_in_every_mode_including_mapped_ipv6() {
        let entries = [
            ("evil.example", &["169.254.169.254"][..]),
            ("evil6.example", &["::ffff:169.254.169.254"][..]),
        ];
        for policy in [
            Policy::outbound(false),
            Policy::outbound(true),
            Policy::public_only(),
        ] {
            if policy.mode == Mode::PublicOnly {
                // url_security.py raises one generic ValueError for every
                // rejected endpoint, without naming the blocked address.
                for url in [
                    "http://evil.example/latest/meta-data/",
                    "http://evil6.example/",
                ] {
                    assert_eq!(
                        reason(url, &policy, &entries),
                        "URL must point to a public HTTP(S) endpoint"
                    );
                }
            } else {
                assert_eq!(
                    reason("http://evil.example/latest/meta-data/", &policy, &entries),
                    "link-local address blocked (SSRF metadata risk): 169.254.169.254"
                );
                assert_eq!(
                    reason("http://evil6.example/", &policy, &entries),
                    "link-local address blocked (SSRF metadata risk): 169.254.169.254"
                );
            }
        }
    }

    #[test]
    fn block_private_mode_rejects_private_shared_loopback_and_special_ranges() {
        let policy = Policy::outbound(true);
        for (host, address) in [
            ("localhost", "127.0.0.1"),
            ("nas.local", "192.168.1.50"),
            ("svc.example", "100.64.0.1"),
            ("bench.example", "198.18.0.1"),
            ("doc.example", "192.0.2.10"),
        ] {
            let entries = [(host, &[address][..])];
            let message = reason(&format!("http://{host}"), &policy, &entries);
            assert_eq!(
                message,
                format!("private/shared/loopback address blocked: {address}")
            );
        }
        let entries = [("example.com", &["93.184.216.34"][..])];
        assert_eq!(
            ok("https://example.com/v1", &Policy::outbound(true), &entries).host,
            "example.com"
        );
    }

    #[test]
    fn every_dns_answer_is_checked_and_none_can_be_private() {
        let entries = [("mixed.example", &["93.184.216.34", "10.0.0.5"][..])];
        assert_eq!(
            reason("http://mixed.example", &Policy::outbound(true), &entries),
            "private/shared/loopback address blocked: 10.0.0.5"
        );
        let strict = Policy::public_only();
        assert_eq!(
            validate("http://mixed.example", &strict, &resolver(&entries))
                .expect_err("strict mode rejects a private DNS answer")
                .to_string(),
            "URL must point to a public HTTP(S) endpoint"
        );
        let mixed_v6 = [(
            "mixed6.example",
            &["2606:2800:220:1:248:1893:25c8:1946", "fe80::1"][..],
        )];
        assert_eq!(
            reason("http://mixed6.example", &Policy::outbound(false), &mixed_v6),
            "link-local address blocked (SSRF metadata risk): fe80::1"
        );
    }

    #[test]
    fn pinning_set_keeps_order_deduplicates_and_strips_zone_ids() {
        let entries = [(
            "multi.example",
            &[
                "93.184.216.34",
                "198.51.100.7",
                "93.184.216.34",
                "2001:db8::5%eth0",
            ][..],
        )];
        // 2001:db8::5 is documentation space: only rejected in lockdown.
        let validated = ok("http://multi.example", &Policy::outbound(false), &entries);
        assert_eq!(
            validated.resolved_ips,
            vec![ip("93.184.216.34"), ip("198.51.100.7"), ip("2001:db8::5"),]
        );
    }

    #[test]
    fn permissive_skips_junk_answers_but_requires_at_least_one_ip() {
        let junk = [("junk.example", &["not-an-ip", "93.184.216.34"][..])];
        assert_eq!(
            ok("http://junk.example", &Policy::outbound(false), &junk).resolved_ips,
            vec![ip("93.184.216.34")]
        );
        let only_junk = [("junk.example", &["not-an-ip"][..])];
        assert_eq!(
            reason("http://junk.example", &Policy::outbound(false), &only_junk),
            "host does not resolve to an IP"
        );
        let empty = [("empty.example", &[][..])];
        assert_eq!(
            reason("http://empty.example", &Policy::outbound(false), &empty),
            "host does not resolve"
        );
    }

    #[test]
    fn strict_mode_fails_closed_on_junk_dns_records() {
        let entries = [("junk.example", &["not-an-ip"][..])];
        let strict = Policy::public_only();
        assert_eq!(
            validate("http://junk.example", &strict, &resolver(&entries))
                .expect_err("strict mode rejects unparseable DNS records")
                .to_string(),
            "'not-an-ip' does not appear to be an IPv4 or IPv6 address"
        );
        assert_eq!(
            is_public_url("http://junk.example", &resolver(&entries))
                .expect_err("predicate propagates the ValueError"),
            SsrfError::RawValueError(
                "'not-an-ip' does not appear to be an IPv4 or IPv6 address".to_owned()
            )
        );
    }

    #[test]
    fn scheme_host_and_url_shape_match_urlparse() {
        let entries = [("example.com", &["93.184.216.34"][..])];
        let policy = Policy::outbound(false);
        for url in ["", "   "] {
            assert_eq!(reason(url, &policy, &entries), "URL is required");
        }
        let none = reason("example.com/v1", &policy, &entries);
        assert_eq!(none, "scheme must be http or https, got '(none)'");
        assert_eq!(
            reason("file:///etc/passwd", &policy, &entries),
            "scheme must be http or https, got 'file'"
        );
        assert_eq!(
            reason("gopher://h", &policy, &entries),
            "scheme must be http or https, got 'gopher'"
        );
        assert_eq!(reason("http://", &policy, &entries), "URL has no host");
        assert_eq!(
            reason("http://[::1/x", &policy, &entries),
            "unparseable URL: Invalid IPv6 URL"
        );
        assert_eq!(
            validate("http://[::1/x", &Policy::public_only(), &resolver(&entries))
                .expect_err("strict mode propagates urlparse's ValueError")
                .to_string(),
            "Invalid IPv6 URL"
        );
        assert_eq!(
            ok("HTTP://EXAMPLE.COM/v1", &policy, &entries).host,
            "example.com"
        );
        assert_eq!(
            ok("http://user:pass@EXAMPLE.com:8080/v1", &policy, &entries).host,
            "example.com"
        );
        // Python's urlparse treats the backslash as userinfo, so the real host
        // is evil.example, not example.com.
        let backslash = [("evil.example", &["169.254.169.254"][..])];
        assert_eq!(
            reason("http://example.com\\@evil.example/", &policy, &backslash),
            "link-local address blocked (SSRF metadata risk): 169.254.169.254"
        );
        let bad_port = [("example.com", &["93.184.216.34"][..])];
        assert_eq!(
            ok("http://example.com:badport/v1", &policy, &bad_port).host,
            "example.com"
        );
        // urlparse keeps the percent-encoded zone in the host; both guards
        // still strip it and classify the underlying link-local address.
        let zone = [("fe80::1%25eth0", &["fe80::1"][..])];
        assert_eq!(
            reason("http://[fe80::1%25eth0]/", &policy, &zone),
            "link-local address blocked (SSRF metadata risk): fe80::1"
        );
        assert!(
            !is_public_url("http://[fe80::1%25eth0]/", &resolver(&zone))
                .expect("zone-id link-local literal")
        );
    }

    #[test]
    fn strict_mode_denies_internal_names_and_special_ranges() {
        let strict = Policy::public_only();
        for url in [
            "http://localhost:8000/v1",
            "http://metadata.google.internal/",
            "http://svc.internal/",
            "http://foo.local/",
            "http://127.0.0.1:8000/v1",
            "http://[::1]:8000/v1",
            "http://[fc00::1]/v1",
            "http://224.0.0.1/v1",
            "http://0.0.0.0/v1",
        ] {
            assert!(
                !is_public_url(url, &resolver(&[])).expect("no DNS needed for internal targets"),
                "{url} must fail the strict policy"
            );
        }
        let entries = [("mixed.example", &["93.184.216.34", "10.0.0.5"][..])];
        assert!(
            !is_public_url("http://mixed.example", &resolver(&entries))
                .expect("private DNS answer decides the predicate")
        );
        let public = [("example.com", &["93.184.216.34"][..])];
        assert_eq!(
            validate("https://example.com/v1", &strict, &resolver(&public))
                .expect("public endpoint")
                .url,
            "https://example.com/v1"
        );
    }

    #[test]
    fn strict_mode_applies_the_length_cap_only() {
        let entries = [("example.com", &["93.184.216.34"][..])];
        let long = format!("https://example.com/{}", "a".repeat(2100));
        assert_eq!(ok(&long, &Policy::outbound(false), &entries).url, long);
        assert_eq!(
            reason(&long, &Policy::public_only(), &entries),
            "URL is too long"
        );
        // is_public_http_url has no cap: it is called before the length check
        // in the Python validator and never sees max_length.
        assert!(is_public_url(&long, &resolver(&entries)).expect("predicate has no length cap"));
        assert_eq!(
            reason(
                "  https://example.com/v1  ",
                &Policy::public_only().with_max_length(20),
                &entries
            ),
            "URL is too long"
        );
        assert_eq!(
            validate(
                "  https://example.com/v1  ",
                &Policy::public_only().with_max_length(28),
                &resolver(&entries)
            )
            .expect("trimmed URL fits the cap")
            .url,
            "https://example.com/v1"
        );
    }

    #[test]
    fn length_cap_boundary_is_exact() {
        let entries = [("example.com", &["93.184.216.34"][..])];
        let prefix = "https://example.com/";
        let exact = format!("{prefix}{}", "a".repeat(2048 - prefix.len()));
        let one_more = format!("{exact}a");
        assert_eq!(exact.chars().count(), 2048);
        assert_eq!(ok(&exact, &Policy::public_only(), &entries).url, exact);
        assert_eq!(
            reason(&one_more, &Policy::public_only(), &entries),
            "URL is too long"
        );
    }

    #[test]
    fn python_ipaddress_classification_exceptions_are_preserved() {
        // CPython 3.14 marks these as globally reachable even though they sit
        // inside otherwise-private blocks.
        let entries = [("exception.example", &["192.0.0.9"][..])];
        assert_eq!(
            ok(
                "http://exception.example/",
                &Policy::outbound(true),
                &entries
            )
            .resolved_ips,
            vec![ip("192.0.0.9")]
        );
        assert!(is_public_url("http://192.0.0.9/", &resolver(&[])).expect("private exception"));
        assert!(is_public_url("http://[2001:1::1]/", &resolver(&[])).expect("v6 exception"));

        // A mapped public address is judged by its embedded IPv4 address.
        let mapped = [("mapped.example", &["::ffff:93.184.216.34"][..])];
        assert!(
            is_public_url("http://mapped.example/", &resolver(&mapped))
                .expect("mapped public address")
        );
        // A mapped loopback is still loopback in both modes.
        assert_eq!(
            reason(
                "http://mapped.example/",
                &Policy::outbound(true),
                &[("mapped.example", &["::ffff:127.0.0.1"][..])]
            ),
            "private/shared/loopback address blocked: 127.0.0.1"
        );
    }

    #[test]
    fn resolution_failure_and_unresolvable_host_fail_closed() {
        let strict = Policy::public_only();
        for policy in [Policy::outbound(false), strict] {
            let err = validate("http://does-not-resolve.invalid/", &policy, &resolver(&[]))
                .expect_err("unknown hosts are rejected");
            assert_eq!(
                err.to_string(),
                if policy.mode == Mode::PublicOnly {
                    "URL must point to a public HTTP(S) endpoint"
                } else {
                    "host does not resolve: unresolvable: does-not-resolve.invalid"
                }
            );
        }
    }

    #[test]
    fn parse_ip_handles_zone_ids_and_rejects_junk() {
        assert_eq!(parse_ip("fe80::1%eth0"), Some(ip("fe80::1")));
        assert_eq!(parse_ip("93.184.216.34"), Some(ip("93.184.216.34")));
        assert_eq!(parse_ip("not-an-ip"), None);
        assert_eq!(parse_ip(""), None);
    }
}
