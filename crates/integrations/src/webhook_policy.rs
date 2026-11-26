//! Pure decisions for outgoing webhooks and integration API calls.
//!
//! Ported from `src/webhook_manager.py` (`_ip_is_private`, `_is_private_url`,
//! `validate_webhook_url`, `_validated_public_ips`, `_PinnedAsyncBackend`,
//! `_send_request`, `_deliver`, `validate_events`, `WebhookManager`) and
//! `src/integrations.py` (`INTEGRATION_PRESETS`, secret storage, `_validated_ips`,
//! `execute_api_call`, response truncation). Nothing in this module opens a
//! socket, reads a clock, spawns a task or touches the filesystem: callers pass
//! in the bytes, DNS answers, cipher and task identities they observed, and the
//! module returns the verdict or plan they must apply.
//!
//! Four boundaries are kept explicit because they are security decisions:
//!
//! 1. A signature is HMAC-SHA256 over the **exact serialized body bytes**.
//!    [`ExactBody`] is an opaque byte newtype, so there is no reserialization
//!    step at which whitespace can silently change the signed content.
//! 2. Pinning changes only the socket destination. [`PinnedConnect`] keeps the
//!    original hostname for both `Host` and TLS SNI; [`CONNECT_PIN_OVERRIDE`]
//!    records that only `connect_tcp` is overridden on the network backend.
//! 3. A webhook target is accepted only when every address that the single
//!    resolution produced is public. The returned [`ValidatedIp`] values are
//!    the ones the caller must connect to, closing the DNS-rebinding window.
//! 4. An HTTP failure result carries remote response text, so it is returned
//!    with an explicit `untrusted_content: true` marker and a
//!    [`FailureSource::RemoteHttpError`] provenance.
//!
//! The crate root denies missing documentation; every public item is documented.

use std::{
    collections::HashSet,
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    str::FromStr,
};

// ── Limits and constants ─────────────────────────────────────────────────────

/// Maximum length of a webhook URL, in characters (`validate_webhook_url`).
pub const WEBHOOK_URL_MAX_CHARS: usize = 2048;
/// Timeout applied to a webhook delivery client (`_send_request`, `timeout=10`).
pub const WEBHOOK_TIMEOUT_SECS: u64 = 10;
/// Timeout applied to an integration API call (`timeout=30.0`).
pub const API_CALL_TIMEOUT_SECS: f64 = 30.0;
/// Character/byte cap for a formatted integration response.
pub const RESPONSE_LIMIT: usize = 12_000;
/// Prefix that marks a value as encrypted at rest (`src/secret_storage.py`).
pub const ENCRYPTED_PREFIX: &str = "enc:";

// ── Exact-body HMAC-SHA256 (T2200) ───────────────────────────────────────────

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// SHA-256 of one byte slice (FIPS 180-4).
///
/// `std` only: the integrations crate declares no crypto dependency, and the
/// accompanying tests pin FIPS and RFC 4231 vectors.
#[expect(
    clippy::many_single_char_names,
    reason = "the eight working variables use the a..h notation of FIPS 180-4"
)]
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_length = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            schedule[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let x = schedule[index - 15];
            let y = schedule[index - 2];
            let small_sigma_0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let small_sigma_1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(small_sigma_0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(small_sigma_1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for (index, word) in schedule.iter().enumerate() {
            let big_sigma_1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp_1 = h
                .wrapping_add(big_sigma_1)
                .wrapping_add(choose)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(*word);
            let big_sigma_0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp_2 = big_sigma_0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp_1);
            d = c;
            c = b;
            b = a;
            a = temp_1.wrapping_add(temp_2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }
    let mut digest = [0_u8; 32];
    for (index, word) in state.iter().enumerate() {
        let offset = index * 4;
        digest[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// Lowercase hexadecimal encoding.
fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[(byte >> 4) as usize]));
        out.push(char::from(DIGITS[(byte & 0x0f) as usize]));
    }
    out
}

/// HMAC-SHA256 over exact bytes; the returned string is lowercase hex.
///
/// Pinned against RFC 4231 test vectors by the module's own tests. The key is
/// hashed when longer than a 64-byte block, exactly as specified.
#[must_use]
pub fn hmac_sha256_hex(key: &[u8], data: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key_block = [0_u8; BLOCK];
    if key.len() > BLOCK {
        key_block[..32].copy_from_slice(&sha256(key));
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36_u8; BLOCK];
    let mut outer_pad = [0x5c_u8; BLOCK];
    for index in 0..BLOCK {
        inner_pad[index] ^= key_block[index];
        outer_pad[index] ^= key_block[index];
    }
    let mut inner = Vec::with_capacity(BLOCK.saturating_add(data.len()));
    inner.extend_from_slice(&inner_pad);
    inner.extend_from_slice(data);
    let inner_digest = sha256(&inner);
    let mut outer = Vec::with_capacity(BLOCK.saturating_add(inner_digest.len()));
    outer.extend_from_slice(&outer_pad);
    outer.extend_from_slice(&inner_digest);
    to_hex(&sha256(&outer))
}

/// The serialized HTTP body of one delivery, held as immutable exact bytes.
///
/// The only public constructors take bytes, not a value that could be
/// reserialized later. Whitespace changes in the caller's JSON are therefore
/// part of the signed material, matching `body.encode()` in `_deliver`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactBody(Box<[u8]>);

impl ExactBody {
    /// Wrap the exact bytes a sender will put on the wire.
    #[must_use]
    pub fn new(bytes: impl Into<Box<[u8]>>) -> Self {
        Self(bytes.into())
    }

    /// The bytes that are signed and sent.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

/// `X-Odysseus-Signature` for a body, as `hmac.new(...).hexdigest()` produces.
///
/// The signature covers [`ExactBody::as_bytes`] verbatim; no JSON parsing or
/// re-encoding happens here.
#[must_use]
pub fn sign_webhook_body(secret: &str, body: &ExactBody) -> String {
    hmac_sha256_hex(secret.as_bytes(), body.as_bytes())
}

/// Constant-time comparison of a presented hex signature with the expected one.
#[must_use]
pub fn signature_matches(expected: &str, presented: &str) -> bool {
    if expected.len() != presented.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (&left, &right) in expected.as_bytes().iter().zip(presented.as_bytes()) {
        difference |= left ^ right;
    }
    difference == 0
}

/// Delivery headers built exactly as `_deliver` builds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeliveryHeaders {
    /// Always `application/json`.
    pub content_type: &'static str,
    /// The event that triggered the delivery.
    pub event: String,
    /// The stable user agent.
    pub user_agent: &'static str,
    /// The signature, present only for a non-empty signing secret.
    pub signature: Option<String>,
}

/// Build the headers for one delivery, signing `body` as received.
///
/// A missing or empty secret produces no signature header, matching Python's
/// `if secret:` guard.
#[must_use]
pub fn delivery_headers(event: &str, body: &ExactBody, secret: Option<&str>) -> DeliveryHeaders {
    DeliveryHeaders {
        content_type: "application/json",
        event: event.to_owned(),
        user_agent: "Odysseus-Webhook/1.0",
        signature: secret
            .filter(|value| !value.is_empty())
            .map(|value| sign_webhook_body(value, body)),
    }
}

/// Whether a delivery client follows redirects. Python disables them so a 3xx
/// cannot bounce a delivery at an address the SSRF guard never approved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// Never follow a redirect.
    Disabled,
}

/// Lifetime of an HTTP client used for a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientScope {
    /// One short-lived client per delivery, so no client is reused across pins.
    PerDelivery,
}

/// The client policy every webhook delivery must apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeliveryPolicy {
    /// Connect/read timeout in seconds.
    pub timeout_secs: u64,
    /// Redirect handling.
    pub redirects: RedirectPolicy,
    /// Client lifetime.
    pub client: ClientScope,
}

/// The pinned webhook delivery policy (`timeout=10`, `follow_redirects=False`).
pub const WEBHOOK_DELIVERY_POLICY: DeliveryPolicy = DeliveryPolicy {
    timeout_secs: WEBHOOK_TIMEOUT_SECS,
    redirects: RedirectPolicy::Disabled,
    client: ClientScope::PerDelivery,
};

/// Events a webhook may register for or fire (`ALLOWED_EVENTS`).
pub const ALLOWED_WEBHOOK_EVENTS: &[&str] = &[
    "session.created",
    "chat.completed",
    "chat.message",
    "webhook.test",
];

/// Whether an event is one of [`ALLOWED_WEBHOOK_EVENTS`].
#[must_use]
pub fn is_allowed_event(event: &str) -> bool {
    ALLOWED_WEBHOOK_EVENTS.contains(&event)
}

/// Why a comma-separated event list was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventError {
    /// No non-empty event name was supplied.
    Empty,
    /// At least one event was not in [`ALLOWED_WEBHOOK_EVENTS`].
    Unknown,
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("At least one event is required"),
            Self::Unknown => f.write_str("Invalid events"),
        }
    }
}

impl std::error::Error for EventError {}

/// Normalize a comma-separated event list, rejecting unknown names.
///
/// # Errors
///
/// Returns [`EventError::Empty`] when nothing remains after trimming and
/// [`EventError::Unknown`] when any name is not in [`ALLOWED_WEBHOOK_EVENTS`].
pub fn validate_events(events: &str) -> Result<String, EventError> {
    let names: Vec<&str> = events
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if names.is_empty() {
        return Err(EventError::Empty);
    }
    if names.iter().any(|name| !is_allowed_event(name)) {
        return Err(EventError::Unknown);
    }
    Ok(names.join(","))
}

// ── IP classification and SSRF (T2201, T2214) ────────────────────────────────

/// Policy for RFC-1918 / loopback / shared addresses in an outbound check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivatePolicy {
    /// Permit private addresses (the local-first integration default).
    Allow,
    /// Reject private, loopback and carrier-grade-shared addresses.
    Block,
}

/// Why an address is not an acceptable connect target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpBlockReason {
    /// Loopback (`127/8`, `::1`).
    Loopback,
    /// Link-local, including the cloud metadata endpoint (`169.254/16`, `fe80::/10`).
    LinkLocalMetadata,
    /// RFC-1918, shared, documentation or otherwise non-public space.
    PrivateOrReserved,
    /// Unspecified, multicast or reserved broadcast space.
    UnspecifiedOrMulticast,
}

/// The verdict for one candidate connect address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpVerdict {
    /// The address may be connected to under the supplied policy.
    Allowed,
    /// The address must never be connected to.
    Blocked(IpBlockReason),
}

impl IpVerdict {
    /// Whether this verdict permits a connection.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

fn v4_in_range(ip: Ipv4Addr, base: [u8; 4], prefix: u8) -> bool {
    let prefix = u32::from(prefix);
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    (u32::from(ip) & mask) == (u32::from(Ipv4Addr::from(base)) & mask)
}

fn v6_in_range(ip: Ipv6Addr, base: [u8; 16], prefix: u8) -> bool {
    let prefix = u32::from(prefix);
    ip.octets()
        .iter()
        .zip(base.iter())
        .enumerate()
        .all(|(index, (actual, expected))| {
            let bits = prefix.saturating_sub(u32::try_from(index * 8).unwrap_or(u32::MAX));
            if bits == 0 {
                true
            } else if bits >= 8 {
                actual == expected
            } else {
                let mask = 0xff_u8 << (8 - bits);
                actual & mask == expected & mask
            }
        })
}

/// Classify an address, judging an IPv4-mapped IPv6 by its embedded IPv4.
///
/// Link-local/metadata, loopback, multicast, reserved and unspecified space is
/// always blocked. Private and carrier-grade-shared space is blocked only under
/// [`PrivatePolicy::Block`], mirroring `src/url_safety.py::_classify`.
#[must_use]
pub fn classify_outbound_ip(ip: IpAddr, private_policy: PrivatePolicy) -> IpVerdict {
    let ip = match ip {
        IpAddr::V6(v6) if let Some(mapped) = v6.to_ipv4_mapped() => IpAddr::V4(mapped),
        other => other,
    };
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || v4_in_range(v4, [127, 0, 0, 0], 8) {
                IpVerdict::Blocked(IpBlockReason::Loopback)
            } else if v4_in_range(v4, [169, 254, 0, 0], 16) {
                IpVerdict::Blocked(IpBlockReason::LinkLocalMetadata)
            } else if v4.is_unspecified()
                || v4.is_multicast()
                || v4_in_range(v4, [224, 0, 0, 0], 4)
                || v4_in_range(v4, [240, 0, 0, 0], 4)
            {
                IpVerdict::Blocked(IpBlockReason::UnspecifiedOrMulticast)
            } else if private_policy == PrivatePolicy::Block
                && (v4.is_private()
                    || v4_in_range(v4, [0, 0, 0, 0], 8)
                    || v4_in_range(v4, [100, 64, 0, 0], 10))
            {
                IpVerdict::Blocked(IpBlockReason::PrivateOrReserved)
            } else {
                IpVerdict::Allowed
            }
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_multicast() {
                IpVerdict::Blocked(IpBlockReason::UnspecifiedOrMulticast)
            } else if v6 == Ipv6Addr::LOCALHOST {
                IpVerdict::Blocked(IpBlockReason::Loopback)
            } else if v6_in_range(
                v6,
                [0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                10,
            ) {
                IpVerdict::Blocked(IpBlockReason::LinkLocalMetadata)
            } else if private_policy == PrivatePolicy::Block
                && (v6_in_range(v6, [0xfc, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 7)
                    || v6.to_ipv4().is_some())
            {
                IpVerdict::Blocked(IpBlockReason::PrivateOrReserved)
            } else {
                IpVerdict::Allowed
            }
        }
    }
}

/// Webhook classification: every private/internal address is refused.
#[must_use]
pub fn classify_webhook_ip(ip: IpAddr) -> IpVerdict {
    classify_outbound_ip(ip, PrivatePolicy::Block)
}

/// Parse an IP answer, stripping an IPv6 zone id (`fe80::1%eth0`).
#[must_use]
pub fn parse_ip_address(raw: &str) -> Option<IpAddr> {
    IpAddr::from_str(raw.split('%').next().unwrap_or(raw)).ok()
}

/// An address that passed an SSRF guard and may be used as a connect target.
///
/// The constructor is the only way to obtain one: a caller cannot pass an
/// unchecked `IpAddr` into [`PinnedConnect`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ValidatedIp(IpAddr);

impl ValidatedIp {
    /// Accept an address only if it is public.
    ///
    /// # Errors
    ///
    /// Returns the blocking [`IpVerdict`] when the address is private, loopback,
    /// link-local, multicast, reserved or unspecified.
    pub fn from_public(ip: IpAddr) -> Result<Self, IpVerdict> {
        match classify_webhook_ip(ip) {
            IpVerdict::Allowed => Ok(Self(ip)),
            blocked @ IpVerdict::Blocked(_) => Err(blocked),
        }
    }

    /// The validated address.
    #[must_use]
    pub const fn ip(self) -> IpAddr {
        self.0
    }
}

/// Lowercase hostnames that are always refused, before any DNS resolution.
const FORBIDDEN_HOSTNAMES: &[&str] = &[
    "localhost",
    "0.0.0.0",
    "metadata.google.internal",
    "metadata",
];

/// Suffixes that always designate an internal host.
const FORBIDDEN_HOST_SUFFIXES: &[&str] =
    &[".local", ".internal", ".lan", ".intranet", ".localhost"];

/// Whether a hostname is an internal name a resolver might still answer for.
#[must_use]
pub fn hostname_is_forbidden(host: &str) -> bool {
    let lower = host.to_ascii_lowercase();
    FORBIDDEN_HOSTNAMES.contains(&lower.as_str())
        || FORBIDDEN_HOST_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

/// URL scheme of an accepted webhook/integration URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// Plain HTTP.
    Http,
    /// TLS HTTP.
    Https,
}

impl Scheme {
    /// The default port for this scheme.
    #[must_use]
    pub const fn default_port(self) -> u16 {
        match self {
            Self::Http => 80,
            Self::Https => 443,
        }
    }
}

/// Why a URL could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlError {
    /// More than [`WEBHOOK_URL_MAX_CHARS`] characters.
    TooLong,
    /// The scheme is missing or is not `http`/`https`.
    InvalidScheme,
    /// The authority has no host.
    MissingHost,
    /// The port is not a decimal number in `1..=65535`.
    InvalidPort,
    /// A bracketed IPv6 host is unterminated.
    InvalidHost,
}

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::TooLong => "URL too long (max 2048 characters)",
            Self::InvalidScheme => "URL must use http or https",
            Self::MissingHost => "URL must have a hostname",
            Self::InvalidPort => "URL has an invalid port",
            Self::InvalidHost => "URL has an invalid host",
        };
        f.write_str(message)
    }
}

impl std::error::Error for UrlError {}

/// A syntactically valid HTTP(S) URL, with its original hostname preserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookUrl {
    raw: String,
    scheme: Scheme,
    host: String,
    port: u16,
}

impl WebhookUrl {
    /// Parse syntax only. Whether the target is safe is a separate decision.
    ///
    /// # Errors
    ///
    /// Returns [`UrlError`] for an overlong URL, a non-HTTP(S) scheme, a
    /// missing host, an unterminated IPv6 literal or an invalid port.
    pub fn parse(url: &str) -> Result<Self, UrlError> {
        let trimmed = url.trim();
        if trimmed.chars().count() > WEBHOOK_URL_MAX_CHARS {
            return Err(UrlError::TooLong);
        }
        let (scheme_text, rest) = trimmed.split_once("://").ok_or(UrlError::InvalidScheme)?;
        let scheme = match scheme_text.to_ascii_lowercase().as_str() {
            "http" => Scheme::Http,
            "https" => Scheme::Https,
            _ => return Err(UrlError::InvalidScheme),
        };
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        // A userinfo component never changes the host the SSRF guard checks.
        let authority = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
            let end = after_bracket.find(']').ok_or(UrlError::InvalidHost)?;
            let host = &after_bracket[..end];
            let tail = &after_bracket[end + 1..];
            let port = match tail.strip_prefix(':') {
                Some(port) => parse_port(port)?,
                None if tail.is_empty() => scheme.default_port(),
                None => return Err(UrlError::InvalidHost),
            };
            (host, port)
        } else {
            match authority.rsplit_once(':') {
                Some((host, port)) => (host, parse_port(port)?),
                None => (authority, scheme.default_port()),
            }
        };
        if host.is_empty() || host.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(UrlError::MissingHost);
        }
        if IpAddr::from_str(host).is_err()
            && !host
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
        {
            return Err(UrlError::InvalidHost);
        }
        Ok(Self {
            raw: trimmed.to_owned(),
            scheme,
            host: host.to_owned(),
            port,
        })
    }

    /// The complete normalized URL string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The original hostname, never replaced by the pinned IP.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The effective port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// The URL scheme.
    #[must_use]
    pub const fn scheme(&self) -> Scheme {
        self.scheme
    }

    /// The `Host` header the request must carry, derived from the URL host.
    ///
    /// The default port is omitted; every other port is appended. IPv6 literals
    /// are bracketed.
    #[must_use]
    pub fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == self.scheme.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

fn parse_port(raw: &str) -> Result<u16, UrlError> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(UrlError::InvalidPort);
    }
    raw.parse().map_err(|_| UrlError::InvalidPort)
}

/// Resolver seam: DNS answers are injected, never fetched by this crate.
pub trait HostResolver {
    /// Return the raw A/AAAA answers for `host`.
    fn resolve(&self, host: &str) -> Vec<String>;
}

impl<F> HostResolver for F
where
    F: Fn(&str) -> Vec<String>,
{
    fn resolve(&self, host: &str) -> Vec<String> {
        self(host)
    }
}

/// Why a webhook target was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookUrlError {
    /// The URL could not be parsed.
    Invalid(UrlError),
    /// The hostname is a known internal name.
    ForbiddenHostname,
    /// One resolved address is private/internal.
    UnsafeAddress(IpBlockReason),
    /// The hostname produced no usable addresses (fail closed).
    NoAddresses,
}

impl fmt::Display for WebhookUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => error.fmt(f),
            Self::ForbiddenHostname | Self::UnsafeAddress(_) | Self::NoAddresses => {
                f.write_str("URL must not point to private/internal addresses")
            }
        }
    }
}

impl std::error::Error for WebhookUrlError {}

/// A URL plus the addresses that one resolution approved for connecting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedWebhookTarget {
    url: WebhookUrl,
    ips: Vec<ValidatedIp>,
}

impl ValidatedWebhookTarget {
    /// The original URL.
    #[must_use]
    pub const fn url(&self) -> &WebhookUrl {
        &self.url
    }

    /// Every approved address, in resolver order.
    #[must_use]
    pub fn validated_ips(&self) -> &[ValidatedIp] {
        &self.ips
    }

    /// The address `_deliver` connects to (`pinned_ips[0]`).
    #[must_use]
    pub fn first_ip(&self) -> Option<ValidatedIp> {
        self.ips.first().copied()
    }
}

/// Resolve and validate a webhook URL once, returning the exact IPs to pin.
///
/// Every DNS answer must be public: one bad record rejects the whole target,
/// as `_validated_public_ips` does. No second resolution is allowed after this
/// call, which is what closes the DNS-rebinding TOCTOU.
///
/// # Errors
///
/// Returns [`WebhookUrlError`] for an invalid URL, an internal hostname, a
/// private address, or when no usable address was resolved.
pub fn validate_webhook_url(
    url: &str,
    resolver: &impl HostResolver,
) -> Result<ValidatedWebhookTarget, WebhookUrlError> {
    let parsed = WebhookUrl::parse(url).map_err(WebhookUrlError::Invalid)?;
    if hostname_is_forbidden(parsed.host()) {
        return Err(WebhookUrlError::ForbiddenHostname);
    }
    let mut ips: Vec<ValidatedIp> = Vec::new();
    if let Ok(literal) = IpAddr::from_str(parsed.host()) {
        let validated = ValidatedIp::from_public(literal).map_err(|verdict| match verdict {
            IpVerdict::Blocked(reason) => WebhookUrlError::UnsafeAddress(reason),
            IpVerdict::Allowed => WebhookUrlError::NoAddresses,
        })?;
        ips.push(validated);
    } else {
        for raw in resolver.resolve(parsed.host()) {
            let Some(ip) = parse_ip_address(&raw) else {
                continue;
            };
            let validated = ValidatedIp::from_public(ip).map_err(|verdict| match verdict {
                IpVerdict::Blocked(reason) => WebhookUrlError::UnsafeAddress(reason),
                IpVerdict::Allowed => WebhookUrlError::NoAddresses,
            })?;
            if !ips.contains(&validated) {
                ips.push(validated);
            }
        }
        if ips.is_empty() {
            return Err(WebhookUrlError::NoAddresses);
        }
    }
    Ok(ValidatedWebhookTarget { url: parsed, ips })
}

/// Which hook of the network backend is changed to implement a pin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendOverride {
    /// Only `connect_tcp` uses the validated IP. `connect_unix_socket`, `sleep`,
    /// the request URL, TLS SNI and the `Host` header all remain untouched.
    ConnectTcpOnly,
}

/// The pinning decision: override `connect_tcp` and nothing else.
pub const CONNECT_PIN_OVERRIDE: BackendOverride = BackendOverride::ConnectTcpOnly;

/// A connect plan that pins only the socket destination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedConnect {
    original_host: String,
    connect_ip: IpAddr,
    port: u16,
}

impl PinnedConnect {
    /// Build a plan from a validated target and one of its approved IPs.
    #[must_use]
    pub fn new(url: &WebhookUrl, ip: ValidatedIp) -> Self {
        Self {
            original_host: url.host().to_owned(),
            connect_ip: ip.ip(),
            port: url.port(),
        }
    }

    /// Pin the first validated address of a target.
    #[must_use]
    pub fn for_target(target: &ValidatedWebhookTarget) -> Option<Self> {
        target.first_ip().map(|ip| Self::new(target.url(), ip))
    }

    /// The value passed to the real `connect_tcp` call.
    #[must_use]
    pub const fn socket_destination(&self) -> IpAddr {
        self.connect_ip
    }

    /// The `(host, port)` pair handed to `connect_tcp`.
    #[must_use]
    pub const fn connect_tcp_target(&self) -> (IpAddr, u16) {
        (self.connect_ip, self.port)
    }

    /// The hostname used for TLS SNI — the original URL host, not the IP.
    #[must_use]
    pub fn sni_hostname(&self) -> &str {
        &self.original_host
    }

    /// The hostname used for the `Host` header — again the original URL host.
    #[must_use]
    pub fn host_header(&self) -> &str {
        &self.original_host
    }
}

// ── Fire-and-forget registry (T2203) ─────────────────────────────────────────

/// Identity of one tracked background delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TaskId(u64);

/// Strong-reference set for in-flight fire-and-forget deliveries.
///
/// The registry owns the identity of each live task; only [`Self::finish`]
/// releases it. This models Python's `_bg_tasks` without spawning anything: a
/// caller translates a returned [`TaskId`] into a real task handle and removes
/// it from its own scheduler when the task completes.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TaskRegistry {
    next: u64,
    live: HashSet<TaskId>,
}

impl TaskRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a newly scheduled delivery and return its identity.
    pub fn track(&mut self) -> TaskId {
        let id = TaskId(self.next);
        self.next = self.next.saturating_add(1);
        self.live.insert(id);
        id
    }

    /// Whether the delivery is still referenced.
    #[must_use]
    pub fn contains(&self, id: TaskId) -> bool {
        self.live.contains(&id)
    }

    /// Release a completed delivery. Returns whether it was still live.
    pub fn finish(&mut self, id: TaskId) -> bool {
        self.live.remove(&id)
    }

    /// Number of in-flight deliveries.
    #[must_use]
    pub fn live_count(&self) -> usize {
        self.live.len()
    }

    /// Whether no deliveries are in flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }
}

/// Schedule a tracked delivery only for an allowed event.
///
/// Returns `None` without touching the registry for a disallowed event, as
/// `WebhookManager.fire_and_forget` does.
pub fn fire_and_forget(registry: &mut TaskRegistry, event: &str) -> Option<TaskId> {
    if !is_allowed_event(event) {
        return None;
    }
    Some(registry.track())
}

// ── Presets and secret-at-rest decisions (T2204) ─────────────────────────────

/// Authentication style configured on an integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthType {
    /// No credential is attached.
    None,
    /// The credential is placed verbatim in a named header.
    Header,
    /// The credential becomes `Authorization: Bearer <key>`.
    Bearer,
    /// The credential is placed in a named query parameter.
    Query,
    /// The credential is `user:password` for HTTP basic auth.
    Basic,
}

/// One of the eight built-in integration presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Miniflux RSS reader.
    Miniflux,
    /// Gitea git forge.
    Gitea,
    /// Linkding bookmark manager.
    Linkding,
    /// Home Assistant smart-home API.
    HomeAssistant,
    /// ntfy push notifications.
    Ntfy,
    /// Discord incoming webhook.
    DiscordWebhook,
    /// Vaultwarden password manager.
    Vaultwarden,
    /// `FreshRSS` `GReader` API.
    FreshRss,
}

/// All eight presets, in the order they appear in `INTEGRATION_PRESETS`.
pub const PRESETS: [Preset; 8] = [
    Preset::Miniflux,
    Preset::Gitea,
    Preset::Linkding,
    Preset::HomeAssistant,
    Preset::Ntfy,
    Preset::DiscordWebhook,
    Preset::Vaultwarden,
    Preset::FreshRss,
];

impl Preset {
    /// The registration key used in the API and stored on the integration.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Miniflux => "miniflux",
            Self::Gitea => "gitea",
            Self::Linkding => "linkding",
            Self::HomeAssistant => "homeassistant",
            Self::Ntfy => "ntfy",
            Self::DiscordWebhook => "discord_webhook",
            Self::Vaultwarden => "vaultwarden",
            Self::FreshRss => "freshrss",
        }
    }

    /// The human-readable name shown in the UI.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Miniflux => "Miniflux",
            Self::Gitea => "Gitea",
            Self::Linkding => "Linkding",
            Self::HomeAssistant => "Home Assistant",
            Self::Ntfy => "ntfy",
            Self::DiscordWebhook => "Discord Webhook",
            Self::Vaultwarden => "Vaultwarden",
            Self::FreshRss => "FreshRSS",
        }
    }

    /// The preset's authentication style.
    #[must_use]
    pub const fn auth_type(self) -> AuthType {
        match self {
            Self::Miniflux | Self::Gitea | Self::Linkding | Self::Vaultwarden | Self::FreshRss => {
                AuthType::Header
            }
            Self::HomeAssistant => AuthType::Bearer,
            Self::Ntfy | Self::DiscordWebhook => AuthType::None,
        }
    }

    /// The header a header-auth preset uses, when the preset specifies one.
    #[must_use]
    pub const fn auth_header(self) -> Option<&'static str> {
        match self {
            Self::Miniflux => Some("X-Auth-Token"),
            Self::Gitea | Self::Linkding | Self::Vaultwarden | Self::FreshRss => {
                Some("Authorization")
            }
            Self::HomeAssistant | Self::Ntfy | Self::DiscordWebhook => None,
        }
    }

    /// The endpoint documentation returned in the prompt hint.
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Miniflux => MINIFLUX_DESCRIPTION,
            Self::Gitea => GITEA_DESCRIPTION,
            Self::Linkding => LINKDING_DESCRIPTION,
            Self::HomeAssistant => HOME_ASSISTANT_DESCRIPTION,
            Self::Ntfy => NTFY_DESCRIPTION,
            Self::DiscordWebhook => DISCORD_DESCRIPTION,
            Self::Vaultwarden => VAULTWARDEN_DESCRIPTION,
            Self::FreshRss => FRESHRSS_DESCRIPTION,
        }
    }
}

const MINIFLUX_DESCRIPTION: &str = "Miniflux RSS reader (v1 API). Key endpoints:\n  GET /v1/feeds — list all feeds\n  GET /v1/feeds/{id} — get feed details\n  POST /v1/feeds — create feed {\"feed_url\": \"...\", \"category_id\": N}\n  PUT /v1/feeds/{id} — update feed\n  DELETE /v1/feeds/{id} — delete feed\n  GET /v1/feeds/{id}/entries — list entries for feed\n  GET /v1/entries — list all entries (params: status, limit, order, direction, category_id)\n  GET /v1/entries/{id} — get single entry\n  PUT /v1/entries — update entries {\"entry_ids\": [...], \"status\": \"read|unread\"}\n  GET /v1/categories — list categories\n  POST /v1/categories — create category {\"title\": \"...\"}\n  GET /v1/feeds/{id}/icon — get feed icon\n  PUT /v1/entries/{id}/bookmark — toggle bookmark";
const GITEA_DESCRIPTION: &str = "Gitea git forge API (v1). Auth header value format: 'token YOUR_TOKEN'. Key endpoints:\n  GET /api/v1/repos/search — search repositories\n  GET /api/v1/repos/{owner}/{repo} — get repo details\n  GET /api/v1/repos/{owner}/{repo}/issues — list issues\n  POST /api/v1/repos/{owner}/{repo}/issues — create issue {\"title\": \"...\"}\n  GET /api/v1/repos/{owner}/{repo}/pulls — list pull requests\n  GET /api/v1/repos/{owner}/{repo}/commits — list commits\n  GET /api/v1/user/repos — list your repos\n  GET /api/v1/orgs — list organizations\n  GET /api/v1/repos/{owner}/{repo}/contents/{filepath} — get file content";
const LINKDING_DESCRIPTION: &str = "Linkding bookmark manager API. Auth header value format: 'Token YOUR_TOKEN'. Key endpoints:\n  GET /api/bookmarks/ — list bookmarks (params: q, limit, offset)\n  GET /api/bookmarks/{id}/ — get bookmark\n  POST /api/bookmarks/ — create bookmark {\"url\": \"...\", \"title\": \"...\", \"tag_names\": [...]}\n  PUT /api/bookmarks/{id}/ — update bookmark\n  DELETE /api/bookmarks/{id}/ — delete bookmark\n  GET /api/bookmarks/archived/ — list archived bookmarks\n  GET /api/tags/ — list tags";
const HOME_ASSISTANT_DESCRIPTION: &str = "Home Assistant smart home API. Key endpoints:\n  GET /api/ — API status check\n  GET /api/states — list all entity states\n  GET /api/states/{entity_id} — get state of entity\n  POST /api/states/{entity_id} — update entity state\n  POST /api/services/{domain}/{service} — call service (e.g. light/turn_on)\n  GET /api/history/period/{timestamp} — get state history\n  GET /api/logbook/{timestamp} — get logbook entries\n  POST /api/events/{event_type} — fire event\n  GET /api/config — get configuration";
const NTFY_DESCRIPTION: &str = "ntfy push notification service. Key endpoints:\n  POST /{topic} — send notification. Body is the message text.\n    Headers: Title (notification title), Priority (1-5), Tags (comma-separated emoji tags)\n  POST / — send JSON notification {\"topic\": \"...\", \"message\": \"...\", \"title\": \"...\", \"priority\": N}\n  GET /{topic}/json?poll=1 — poll for messages";
const DISCORD_DESCRIPTION: &str = "Discord Incoming Webhook. Paste the full webhook URL (including the token) as the Base URL.\nTo get a URL: Discord server -> Server Settings -> Integrations -> Webhooks -> New Webhook -> Copy Webhook URL.\nThe secret is embedded in the URL — leave auth type as None.\n\nUse this integration as the target in Settings -> Reminders -> Webhook channel.\nPayload template examples:\n  Simple:  {\"content\": \"{{title}}: {{message}}\"}\n  Embed:   {\"embeds\": [{\"title\": \"{{title}}\", \"description\": \"{{message}}\", \"color\": 5793266}]}";
const VAULTWARDEN_DESCRIPTION: &str = "Vaultwarden (Bitwarden-compatible) password manager API. Auth header value format: 'Bearer ACCESS_TOKEN'.\nTo get an access token: POST /identity/connect/token with grant_type=client_credentials&client_id=...&client_secret=...\nKey endpoints:\n  GET /api/ciphers — list all vault items (logins, notes, cards, identities)\n  GET /api/ciphers/{id} — get a single vault item\n  POST /api/ciphers — create vault item {\"type\": 1, \"name\": \"...\", \"login\": {\"uri\": \"...\", \"username\": \"...\", \"password\": \"...\"}}\n  PUT /api/ciphers/{id} — update vault item\n  DELETE /api/ciphers/{id} — delete vault item\n  GET /api/folders — list folders\n  POST /api/folders — create folder {\"name\": \"...\"}\n  GET /api/collections — list collections (org vaults)\n  POST /api/ciphers/{id}/password-history — get password history\n  GET /api/sends — list Bitwarden Send items\n  POST /api/sends — create a Send (secure sharing)\n  Note: Vault data is end-to-end encrypted. The API returns encrypted fields\n  that must be decrypted client-side with the user's master key.";
const FRESHRSS_DESCRIPTION: &str = "FreshRSS RSS reader (GReader API). Auth header value format: 'GoogleLogin auth=YOUR_TOKEN'. Key endpoints:\n  GET /api/greader.php/reader/api/0/subscription/list?output=json — list feeds\n  GET /api/greader.php/reader/api/0/stream/contents/feed/{feed_id}?output=json&n=20 — get entries\n  GET /api/greader.php/reader/api/0/tag/list?output=json — list tags/categories\n  POST /api/greader.php/reader/api/0/edit-tag — mark read/starred\n  GET /api/greader.php/reader/api/0/unread-count?output=json — unread counts";

/// Look up a preset by its registration key.
#[must_use]
pub fn preset_for_key(key: &str) -> Option<Preset> {
    PRESETS.into_iter().find(|preset| preset.key() == key)
}

/// A plaintext API credential. Its `Debug` never reveals the value.
#[derive(Clone, PartialEq, Eq)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wrap a plaintext credential.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Whether no credential is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The plaintext, for the single place that builds an auth header.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey([redacted])")
    }
}

/// A credential as it appears in storage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredSecret(String);

impl StoredSecret {
    /// Wrap a value read from storage (encrypted or legacy plaintext).
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The stored representation.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why decrypting a stored credential failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SecretError {
    /// The ciphertext is corrupt or the key rotated.
    DecryptionFailed,
}

impl fmt::Display for SecretError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("failed to decrypt stored secret")
    }
}

impl std::error::Error for SecretError {}

/// Encryption seam: the real implementation owns the app key, this module does not.
pub trait SecretCipher {
    /// Encrypt plaintext into an `enc:`-prefixed value.
    fn encrypt(&self, plaintext: &str) -> String;

    /// Decrypt an `enc:`-prefixed value, or fail when it is corrupt.
    ///
    /// # Errors
    ///
    /// Returns [`SecretError::DecryptionFailed`] when the ciphertext is
    /// malformed, corrupt or encrypted under a different key.
    fn decrypt(&self, ciphertext: &str) -> Result<String, SecretError>;

    /// Whether a stored value carries the encryption prefix.
    fn is_encrypted(&self, value: &str) -> bool {
        value.starts_with(ENCRYPTED_PREFIX)
    }
}

/// Storage form of a credential: encrypted at rest, idempotent on re-save.
#[must_use]
pub fn encrypt_api_key(cipher: &impl SecretCipher, key: &ApiKey) -> StoredSecret {
    if key.is_empty() {
        return StoredSecret(String::new());
    }
    let plaintext = key.reveal();
    if cipher.is_encrypted(plaintext) {
        return StoredSecret(plaintext.to_owned());
    }
    StoredSecret(cipher.encrypt(plaintext))
}

/// Runtime form of a credential: empty on a decrypt failure, as Python does.
#[must_use]
pub fn decrypt_api_key(cipher: &impl SecretCipher, stored: &StoredSecret) -> ApiKey {
    let value = stored.as_str();
    if value.is_empty() {
        return ApiKey::new("");
    }
    if !cipher.is_encrypted(value) {
        return ApiKey::new(value.to_owned());
    }
    match cipher.decrypt(value.trim_start_matches(ENCRYPTED_PREFIX)) {
        Ok(plaintext) => ApiKey::new(plaintext),
        Err(_) => ApiKey::new(""),
    }
}

/// Whether a stored credential is legacy plaintext and must be rewritten.
#[must_use]
pub fn needs_encryption(cipher: &impl SecretCipher, stored: &StoredSecret) -> bool {
    !stored.as_str().is_empty() && !cipher.is_encrypted(stored.as_str())
}

/// API-response form of a credential: `first four chars + "****"`.
#[must_use]
pub fn mask_api_key(key: &ApiKey) -> String {
    if key.is_empty() {
        return String::new();
    }
    let prefix: String = key.reveal().chars().take(4).collect();
    format!("{prefix}****")
}

/// Decrypt then mask, the path a read endpoint uses before returning JSON.
#[must_use]
pub fn masked_for_read(cipher: &impl SecretCipher, stored: &StoredSecret) -> String {
    mask_api_key(&decrypt_api_key(cipher, stored))
}

// ── Execution and truncation decisions (T2205, T2206, T2207) ─────────────────

/// A resolver that keeps the answers it supplied to the SSRF guard.
///
/// `execute_api_call` installs one of these around `check_outbound_url` so the
/// connect uses exactly the IPs the guard approved rather than re-resolving.
#[derive(Debug, Clone)]
pub struct RecordingResolver<R> {
    inner: R,
    recorded: Vec<String>,
}

impl<R> RecordingResolver<R> {
    /// Wrap a resolver with an initially empty recording.
    #[must_use]
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            recorded: Vec::new(),
        }
    }
}

impl<R: HostResolver> RecordingResolver<R> {
    /// Resolve and replace the recording with this call's answers.
    pub fn resolve(&mut self, host: &str) -> Vec<String> {
        let answers = self.inner.resolve(host);
        self.recorded.clone_from(&answers);
        answers
    }

    /// The answers from the most recent resolution.
    #[must_use]
    pub fn recorded(&self) -> &[String] {
        &self.recorded
    }
}

/// Deduplicate raw resolver answers into validated connect IPs.
///
/// `getaddrinfo(host, None)` reports the same address once per socket type, so
/// duplicates collapse with first-seen order preserved. Zone ids are stripped
/// and unparseable entries skipped, as `_validated_ips` does.
#[must_use]
pub fn validated_connect_ips(
    raw_ips: &[String],
    private_policy: PrivatePolicy,
) -> Vec<ValidatedIp> {
    let mut ips: Vec<ValidatedIp> = Vec::with_capacity(raw_ips.len());
    for raw in raw_ips {
        let Some(ip) = parse_ip_address(raw) else {
            continue;
        };
        if !classify_outbound_ip(ip, private_policy).is_allowed() {
            continue;
        }
        let validated = ValidatedIp(ip);
        if !ips.contains(&validated) {
            ips.push(validated);
        }
    }
    ips
}

/// The connect plan derived from a recording resolver's approved answers.
#[must_use]
pub fn api_call_connect_plan(
    url: &WebhookUrl,
    resolver: &RecordingResolver<impl HostResolver>,
    private_policy: PrivatePolicy,
) -> Vec<PinnedConnect> {
    validated_connect_ips(resolver.recorded(), private_policy)
        .into_iter()
        .map(|ip| PinnedConnect::new(url, ip))
        .collect()
}

/// Why an integration URL was rejected before a request could be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundRejection {
    /// The URL itself is malformed.
    Malformed(UrlError),
    /// The resolver returned no usable address.
    NoAddresses,
    /// One of the resolved addresses failed the SSRF guard.
    UnsafeAddress(IpBlockReason),
}

/// Pure form of `check_outbound_url`: validate and return the approved IPs.
///
/// # Errors
///
/// Returns [`OutboundRejection`] for a malformed URL, an empty resolution, or
/// any address rejected by [`classify_outbound_ip`].
pub fn check_outbound_url(
    url: &str,
    resolver: &impl HostResolver,
    private_policy: PrivatePolicy,
) -> Result<Vec<ValidatedIp>, OutboundRejection> {
    let parsed = WebhookUrl::parse(url).map_err(OutboundRejection::Malformed)?;
    let host = parsed.host();
    let raw = if let Ok(literal) = IpAddr::from_str(host) {
        vec![literal.to_string()]
    } else {
        resolver.resolve(host)
    };
    let all: Vec<ValidatedIp> = validated_connect_ips(&raw, private_policy);
    if all.is_empty() {
        return Err(OutboundRejection::NoAddresses);
    }
    // Fail closed if even one answer is unsafe: otherwise the connect could
    // fall back to a record the guard never approved.
    for answer in &raw {
        let Some(ip) = parse_ip_address(answer) else {
            continue;
        };
        if let IpVerdict::Blocked(reason) = classify_outbound_ip(ip, private_policy) {
            return Err(OutboundRejection::UnsafeAddress(reason));
        }
    }
    Ok(all)
}

/// Why an integration path was refused before a URL was joined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// Paths must be relative to the base URL.
    MissingLeadingSlash,
    /// A scheme would let the path replace the base URL's host.
    ContainsScheme,
    /// A fragment would be dropped from the request.
    ContainsFragment,
}

/// Validate an `api_call` path (`execute_api_call`'s path checks).
///
/// # Errors
///
/// Returns the first violated [`PathError`].
pub fn validate_api_path(path: &str) -> Result<(), PathError> {
    if !path.starts_with('/') {
        return Err(PathError::MissingLeadingSlash);
    }
    if path.contains("://") {
        return Err(PathError::ContainsScheme);
    }
    if path.contains('#') {
        return Err(PathError::ContainsFragment);
    }
    Ok(())
}

/// Normalize a stored integration base URL (`_normalize_integration_base_url`).
///
/// # Errors
///
/// Returns [`UrlError`] when the value is blank, has a query or fragment, is
/// not HTTP(S), or has no host.
pub fn normalize_base_url(base_url: &str) -> Result<WebhookUrl, UrlError> {
    let cleaned = base_url.trim().trim_end_matches('/');
    if cleaned.is_empty() || cleaned.contains('?') || cleaned.contains('#') {
        return Err(UrlError::MissingHost);
    }
    WebhookUrl::parse(cleaned)
}

/// Join a relative path under a base URL (`_join_integration_url`).
///
/// A bare `/` resolves to the base itself, because POST-to-base integrations
/// (Discord webhooks) 404 on the trailing-slash variant.
#[must_use]
pub fn join_integration_url(base_url: &str, path: &str) -> String {
    let base = base_url.trim_end_matches('/');
    let relative = path.trim_start_matches('/');
    if relative.is_empty() {
        return base.to_owned();
    }
    format!("{base}/{relative}")
}

/// One JSON value already serialized by the caller at `indent=2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerializedItem(String);

impl SerializedItem {
    /// Wrap an item's serialized JSON text.
    #[must_use]
    pub fn new(serialized: impl Into<String>) -> Self {
        Self(serialized.into())
    }

    /// The serialized text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The `_truncated` marker appended to an oversized JSON list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TruncationMarker {
    /// Total number of items before truncation.
    pub total_items: usize,
    /// Number of original items kept.
    pub shown_items: usize,
}

fn indent_block(block: &str, spaces: usize) -> String {
    let pad = " ".repeat(spaces);
    let mut out = String::with_capacity(block.len() + spaces);
    for (index, line) in block.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        out.push_str(&pad);
        out.push_str(line);
    }
    out
}

fn marker_json(marker: TruncationMarker) -> String {
    format!(
        "{{\n  \"_truncated\": true,\n  \"total_items\": {},\n  \"shown_items\": {}\n}}",
        marker.total_items, marker.shown_items
    )
}

/// Render a JSON array from already-serialized items, optionally with a marker.
#[must_use]
pub fn render_list(items: &[SerializedItem], marker: Option<TruncationMarker>) -> String {
    let mut elements: Vec<String> = items
        .iter()
        .map(|item| indent_block(item.as_str(), 2))
        .collect();
    if let Some(marker) = marker {
        elements.push(indent_block(&marker_json(marker), 2));
    }
    if elements.is_empty() {
        return "[]".to_owned();
    }
    let mut out = String::from("[\n");
    out.push_str(&elements.join(",\n"));
    out.push_str("\n]");
    out
}

/// Outcome of a binary-search list truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListTruncation {
    /// How many original items remain.
    pub shown_items: usize,
    /// How many original items there were.
    pub total_items: usize,
    /// Whether any item was removed.
    pub truncated: bool,
    /// The rendered, valid JSON array.
    pub rendered: String,
}

/// Truncate a JSON list to `limit` bytes with a sentinel object.
///
/// The largest fitting prefix is found by binary search against the rendered
/// array, with the sentinel's serialized size included in the budget. The
/// returned JSON always ends with `_truncated: true` when content was removed.
#[must_use]
pub fn truncate_list(items: &[SerializedItem], limit: usize) -> ListTruncation {
    let total_items = items.len();
    let full = render_list(items, None);
    if full.len() <= limit {
        return ListTruncation {
            shown_items: total_items,
            total_items,
            truncated: false,
            rendered: full,
        };
    }
    let zero_marker = marker_json(TruncationMarker {
        total_items,
        shown_items: 0,
    });
    let budget = limit.saturating_sub(zero_marker.len().saturating_add(6));
    let mut low = 0_usize;
    let mut high = total_items;
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        let candidate = render_list(&items[..mid], None);
        if candidate.len() < budget {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let marker = TruncationMarker {
        total_items,
        shown_items: low,
    };
    ListTruncation {
        shown_items: low,
        total_items,
        truncated: true,
        rendered: render_list(&items[..low], Some(marker)),
    }
}

/// One JSON object member already serialized by the caller at `indent=2`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SerializedEntry {
    /// The key, kept in the caller's insertion order.
    pub key: String,
    /// The value's serialized JSON text.
    pub value: String,
}

fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Render a JSON object from serialized entries, optionally with a marker.
#[must_use]
pub fn render_dict(entries: &[SerializedEntry], truncated: bool) -> String {
    let mut members: Vec<String> = entries
        .iter()
        .filter(|entry| entry.key != "_truncated")
        .map(|entry| {
            let indented = indent_block(&entry.value, 4);
            let body = indented.strip_prefix("    ").unwrap_or(&indented);
            format!("  {}: {}", json_string(&entry.key), body)
        })
        .collect();
    if truncated {
        members.push("  \"_truncated\": true".to_owned());
    }
    if members.is_empty() {
        return "{}".to_owned();
    }
    let mut out = String::from("{\n");
    out.push_str(&members.join(",\n"));
    out.push_str("\n}");
    out
}

/// Outcome of an insertion-order dict truncation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictTruncation {
    /// Members kept from the original object, in insertion order.
    pub kept: Vec<SerializedEntry>,
    /// Whether any member was removed.
    pub truncated: bool,
    /// The rendered, valid JSON object.
    pub rendered: String,
}

/// Truncate a JSON object to `limit` bytes, walking keys in insertion order.
///
/// The first member that does not fit stops the walk: later (smaller) members
/// are not considered, and values are never partially serialized.
#[must_use]
pub fn truncate_dict(entries: &[SerializedEntry], limit: usize) -> DictTruncation {
    let full = render_dict(entries, false);
    if full.len() <= limit {
        return DictTruncation {
            kept: entries.to_vec(),
            truncated: false,
            rendered: full,
        };
    }
    let mut kept: Vec<SerializedEntry> = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.key == "_truncated" {
            continue;
        }
        kept.push(entry.clone());
        if render_dict(&kept, true).len() > limit {
            kept.pop();
            break;
        }
    }
    DictTruncation {
        rendered: render_dict(&kept, true),
        kept,
        truncated: true,
    }
}

/// Truncate plain response text by characters, with an explicit marker.
#[must_use]
pub fn truncate_plain_text(text: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(limit).collect();
    format!("{prefix}\n... (truncated, {total} chars total)")
}

/// HTTP status class of an integration response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusClass {
    /// Status below 400: returned as `output` with exit code 0.
    Success,
    /// Status 400 or above: returned as an error with exit code 1.
    Failure,
}

/// Classify a status exactly as `if status >= 400` does.
#[must_use]
pub const fn status_class(status: u16) -> StatusClass {
    if status >= 400 {
        StatusClass::Failure
    } else {
        StatusClass::Success
    }
}

/// Why an integration call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureSource {
    /// The error string includes a remote HTTP response body.
    RemoteHttpError,
}

/// A successful integration call result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiSuccess {
    /// `HTTP <status>\n<formatted body>`.
    pub output: String,
    /// Always zero.
    pub exit_code: i32,
}

/// A failed integration call result with explicit content provenance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiFailure {
    /// `HTTP <status>\n<formatted body>`, kept for diagnostics.
    pub error: String,
    /// Always one.
    pub exit_code: i32,
    /// True whenever the error string carries remote response text.
    pub untrusted_content: bool,
    /// Where the error text came from.
    pub source: FailureSource,
}

/// The two shapes `execute_api_call` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiCallResult {
    /// A sub-400 response.
    Success(ApiSuccess),
    /// A 400-or-above response.
    Failure(ApiFailure),
}

impl ApiCallResult {
    /// Build the result from a status and its already-formatted body.
    ///
    /// The `untrusted_content` marker is set explicitly, not inferred by a
    /// downstream gate: an HTTP failure's text is remote content.
    #[must_use]
    pub fn from_http_response(status: u16, formatted_body: &str) -> Self {
        let text = format!("HTTP {status}\n{formatted_body}");
        match status_class(status) {
            StatusClass::Success => Self::Success(ApiSuccess {
                output: text,
                exit_code: 0,
            }),
            StatusClass::Failure => Self::Failure(ApiFailure {
                error: text,
                exit_code: 1,
                untrusted_content: true,
                source: FailureSource::RemoteHttpError,
            }),
        }
    }

    /// The process-style exit code of the result.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self {
            Self::Success(success) => success.exit_code,
            Self::Failure(failure) => failure.exit_code,
        }
    }

    /// Whether the result carries explicitly untrusted content.
    #[must_use]
    pub const fn untrusted_content(&self) -> bool {
        match self {
            Self::Success(_) => false,
            Self::Failure(failure) => failure.untrusted_content,
        }
    }
}
