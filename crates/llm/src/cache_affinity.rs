//! The llama.cpp slot-affinity hint, and the "is this endpoint self-hosted?"
//! decision that keeps it away from strict cloud APIs.
//!
//! # What the hint is for
//!
//! As diagnosed in Odysseus issue #2927, llama.cpp assigns requests to
//! processing slots via LRU when no stable identifier is present
//! (`session_id=<empty> server-selected (LCP/LRU)`). Consecutive turns of the
//! same chat then land on different slots and lose their cached prefix
//! entirely. Sending a stable `session_id` lets the server keep routing the
//! same conversation to the same slot, and `cache_prompt: true` asks it to
//! retain and reuse the prefix it already has.
//!
//! Both fields are llama.cpp / LM Studio extensions to the OpenAI schema. A
//! strict cloud provider rejects unknown top-level request fields: `api.openai.com`
//! answers HTTP 400, and Mistral answers HTTP 422 `extra_forbidden` (issue #3793).
//!
//! # The two gates
//!
//! The Python's `_is_self_hosted_openai_compatible` (`src/llm_core.py:1004`)
//! asks two questions, **in this order**:
//!
//! 1. **Is the endpoint on the OpenAI-compatible path at all?** The provider
//!    detection must fall through to the OpenAI default, and the host must not
//!    be `openai.com`. A host that belongs to a known cloud provider — the
//!    ones the Python's `_detect_provider` names — is not, whatever its
//!    configured kind says.
//! 2. **Only then, is the endpoint local?** The endpoint's configured kind
//!    answers it: `local` is self-hosted, `api`/`proxy` is not, and `auto`
//!    resolves the host.
//!
//! The order is the whole point. A Cerebras endpoint misconfigured as `local`
//! still gets no llama.cpp extras (issue #4640): the extras are an HTTP 422
//! `extra_forbidden` on every strict cloud API, and a misconfigured kind must
//! not be able to talk the gate into sending them.
//!
//! # Why the kind is injected
//!
//! The Python helper asks the database whether the endpoint's configured kind
//! is `local`. That is a query, and this crate may not touch a database
//! (`AGENTS.md` §8). The decision is therefore a parameter: the caller — which
//! already knows the endpoint's configured kind — passes [`SelfHosted::Local`],
//! [`SelfHosted::Cloud`], or [`SelfHosted::Auto`] to have it resolved from the
//! URL. The function stays pure either way, and the test suite never needs a
//! session or a schema.
//!
//! # Why an unknown public host is not self-hosted
//!
//! The Python's first implementation treated *any* unknown OpenAI-compatible
//! host as self-hosted, so the extra fields leaked to every strict provider
//! added as a custom endpoint. The gate is now: a local host, or an endpoint
//! explicitly configured as `local`. A self-hosted server exposed through a
//! public hostname loses the affinity hint unless its endpoint kind says
//! `local` — a lost performance hint, versus a hard 4xx on every request the
//! other way.

use std::net::IpAddr;

use serde_json::Value;

/// The provider domains the Python's `_detect_provider` names explicitly.
///
/// Every one of them is a cloud API that rejects the llama.cpp extras, and
/// the Python's gate excludes them before the endpoint's kind is consulted.
/// The list is the `_detect_provider` branches minus the three that need more
/// than a hostname — Ollama's native API, the `ChatGPT` Subscription base and
/// the Copilot base — which have their own predicates below.
const KNOWN_PROVIDER_DOMAINS: &[&str] = &[
    "anthropic.com",
    "openrouter.ai",
    "groq.com",
    "nvidia.com",
    "moonshot.ai",
    "moonshot.cn",
    "cerebras.ai",
    "mistral.ai",
];

/// Whether an endpoint is a self-hosted OpenAI-compatible server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfHosted {
    /// Resolve from the URL: a local host is self-hosted, every other host is not.
    ///
    /// The provider gate still applies: an endpoint on a known cloud provider
    /// is never self-hosted, however local its host looks.
    Auto,
    /// The endpoint's configured kind is `local`, so it is self-hosted.
    ///
    /// This is the escape hatch for a self-hosted llama.cpp reached through a
    /// tunnel or a public hostname: the caller knows the endpoint is local even
    /// though the URL does not look like it.
    ///
    /// It does not override the provider gate. A cloud provider's host is
    /// never self-hosted, however its kind is configured (issue #4640).
    Local,
    /// The endpoint is a cloud API and never wants the extras.
    Cloud,
}

/// Adds the llama.cpp slot-affinity hints to an outgoing payload, in place.
///
/// Ports `_apply_local_cache_affinity` (`src/llm_core.py:1027`).
///
/// The payload gains `session_id` and `cache_prompt` only when all three of the
/// following hold:
///
/// * there is a session id to send,
/// * the endpoint is self-hosted (see [`SelfHosted`]), and
/// * the payload does not already carry the fields — `setdefault` semantics, so
///   a caller that set them explicitly keeps its own values.
///
/// "Self-hosted" is the Python's two-gate answer: the endpoint must be on the
/// OpenAI-compatible path — the provider detection must fall through to the
/// OpenAI default, and the host must not be `openai.com` — and only then is
/// the endpoint's kind consulted. A Cerebras endpoint configured as `local`
/// therefore gets no extras, which is the behaviour issue #4640 is about.
///
/// Returns whether the payload now carries the affinity fields, which is what
/// the caller wants to log or assert on.
pub fn apply_local_cache_affinity(
    payload: &mut Value,
    url: &str,
    session_id: Option<&str>,
    self_hosted: SelfHosted,
) -> bool {
    let Some(session_id) = session_id.filter(|session_id| !session_id.is_empty()) else {
        return false;
    };

    if !is_self_hosted(url, self_hosted) {
        return false;
    }

    let Some(fields) = payload.as_object_mut() else {
        return false;
    };

    if !fields.contains_key("session_id") {
        fields.insert(
            "session_id".to_owned(),
            Value::String(session_id.to_owned()),
        );
    }
    if !fields.contains_key("cache_prompt") {
        fields.insert("cache_prompt".to_owned(), Value::Bool(true));
    }

    true
}

/// Whether `url` names a self-hosted endpoint under `self_hosted`.
///
/// Ports `_is_self_hosted_openai_compatible` (`src/llm_core.py:1004`).
///
/// The Python's gate runs the provider check *before* the endpoint's kind is
/// consulted, and so does this one: a known cloud provider is never
/// self-hosted, whatever kind the caller injected.
fn is_self_hosted(url: &str, self_hosted: SelfHosted) -> bool {
    // A URL whose authority cannot be read safely is not self-hosted: the
    // request would go somewhere this function cannot reason about.
    let Some(parts) = UrlParts::parse(url) else {
        return false;
    };

    if !is_openai_compatible_endpoint(&parts) {
        return false;
    }

    match self_hosted {
        SelfHosted::Local => true,
        SelfHosted::Cloud => false,
        SelfHosted::Auto => is_local_host(&parts.host),
    }
}

/// Whether the endpoint is on the OpenAI-compatible path.
///
/// Ports the provider half of `_is_self_hosted_openai_compatible`
/// (`src/llm_core.py:1021`): the endpoint must be one that `_detect_provider`
/// (`src/llm_core.py:966`) leaves as the OpenAI-compatible default, and its
/// host must not be `openai.com`.
///
/// `_detect_provider` names a dozen providers explicitly, and every one of
/// them is excluded here, so the order of its branches does not matter.
fn is_openai_compatible_endpoint(parts: &UrlParts<'_>) -> bool {
    if host_matches(parts, "openai.com") {
        return false;
    }
    if KNOWN_PROVIDER_DOMAINS
        .iter()
        .any(|domain| host_matches(parts, domain))
    {
        return false;
    }
    if is_native_ollama_endpoint(parts) {
        return false;
    }
    if is_chatgpt_subscription_endpoint(parts) {
        return false;
    }
    if is_copilot_endpoint(parts) {
        return false;
    }
    true
}

/// Whether the host is `domain` or a subdomain of it.
///
/// Ports `_host_match` (`src/llm_core.py:775`). A host that merely ends with
/// the domain's text is not a match: `notopenai.com` is not OpenAI.
fn host_matches(parts: &UrlParts<'_>, domain: &str) -> bool {
    let host = parts.host.as_str();
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

/// Whether the URL is a native Ollama API URL.
///
/// Ports `_is_ollama_native_url` (`src/llm_core.py:561`).
///
/// Ollama Cloud and a local Ollama on its native `/api` surface are Ollama
/// endpoints, not OpenAI-compatible ones. A local Ollama's OpenAI-compatible
/// `/v1` surface *is* OpenAI-compatible, and that is the surface the
/// llama.cpp extras belong to.
fn is_native_ollama_endpoint(parts: &UrlParts<'_>) -> bool {
    if host_matches(parts, "ollama.com") {
        return true;
    }
    // The OpenAI-compatible surface of a local Ollama is not the native one.
    if parts.path.starts_with("/v1") {
        return false;
    }
    let local_ollama_host = matches!(
        parts.host.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1"
    ) || parts.port == Some(11434);
    local_ollama_host
        && (parts.path.is_empty() || parts.path == "/api" || parts.path.starts_with("/api/"))
}

/// Whether the URL is a `ChatGPT` Subscription (Codex) base URL.
///
/// Ports `is_chatgpt_subscription_base` (`src/chatgpt_subscription.py:64`).
fn is_chatgpt_subscription_endpoint(parts: &UrlParts<'_>) -> bool {
    parts.host == "chatgpt.com"
        && (parts.path == "/backend-api/codex" || parts.path.starts_with("/backend-api/codex/"))
}

/// Whether the URL is a Copilot API base URL.
///
/// Ports `is_copilot_base` (`src/copilot.py:89`).
fn is_copilot_endpoint(parts: &UrlParts<'_>) -> bool {
    let host = parts.host.as_str();
    host == "githubcopilot.com"
        || host.ends_with(".githubcopilot.com")
        || host.starts_with("copilot-api.")
}

/// Whether a host is loopback, LAN, or a Tailscale address.
///
/// This is a port of `odysseus_store::model_endpoints_capabilities::is_local_host`,
/// which itself ports Python's `_is_local_host` (`src/chat_helpers.py:92`). The
/// duplicate is deliberate: `AGENTS.md` §8 forbids `odysseus-llm` from importing
/// the store crate, because the store owns the database and this crate must not
/// reach it. The two copies have to be kept in step by hand until the predicate
/// can live in `odysseus-domain`, which both crates are allowed to depend on.
///
/// The rules, in order:
///
/// * `localhost` and `host.docker.internal` are local.
/// * A `.local` name is local: that is an mDNS suffix, not a file extension.
/// * A loopback, private, link-local or Tailscale (`100.64.0.0/10`) address is
///   local. Link-local covers both families: `169.254.0.0/16` on IPv4 and
///   `fe80::/10` on IPv6.
/// * A dotless name is a container or service name, not a public domain, so it
///   is local too.
///
/// Everything else — a public hostname, a public address — is not local. A
/// hostname that merely *starts* with a private-looking label
/// (`10.example-cloud.com`) is a public domain and is not local.
#[must_use]
pub fn is_local_host(host: &str) -> bool {
    let host = host.trim().to_lowercase();
    if host.is_empty() {
        return false;
    }
    if host == "localhost" || host == "host.docker.internal" {
        return true;
    }
    // Not a file extension: this is an mDNS hostname suffix, and `host` has
    // already been lowercased above, so the comparison is case-insensitive in
    // effect.
    #[expect(
        clippy::case_sensitive_file_extension_comparisons,
        reason = "`.local` is an mDNS hostname suffix here, not a filename extension"
    )]
    if host.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return is_private_or_local(ip);
    }
    // A dotless name is a container/service name, not a public domain.
    !host.contains('.')
}

/// The host of `url`, lowercased and without a trailing dot.
///
/// Returns `None` when the URL has no authority component. A URL without a
/// scheme and without a leading `//` has no host, and a bare word like
/// `localhost` must not be mistaken for one — the same rule the store crate's
/// URL parser applies.
///
/// A URL whose authority contains a backslash has no host here either. For the
/// special schemes a WHATWG URL parser — the one `reqwest` and `hyper` use —
/// reads a backslash as a path separator, so `https://evil.example\@127.0.0.1/v1`
/// is `https://evil.example/@127.0.0.1/v1` there: the request would reach
/// `evil.example` while a naive parser reads the host as `127.0.0.1`. Refusing
/// to answer is the only answer that cannot be wrong.
#[must_use]
pub fn url_host(url: &str) -> Option<String> {
    UrlParts::parse(url).map(|parts| parts.host)
}

/// The pieces of a URL that the provider and locality checks need.
#[derive(Debug)]
pub(crate) struct UrlParts<'a> {
    /// The host, lowercased and without its trailing dot.
    pub(crate) host: String,
    /// The port, if the URL named a valid one.
    pub(crate) port: Option<u16>,
    /// The path, without the query or the fragment and without trailing
    /// slashes.
    pub(crate) path: &'a str,
}

impl<'a> UrlParts<'a> {
    /// Reads the host, port and path of `url`.
    ///
    /// Returns `None` when the URL has no authority component, when its
    /// authority contains a backslash (see [`url_host`]), and when its
    /// authority is a malformed IPv6 literal.
    pub(crate) fn parse(url: &'a str) -> Option<Self> {
        let url = url.trim();
        let rest = match url.split_once("://") {
            Some((_, rest)) => rest,
            None => url.strip_prefix("//")?,
        };

        // The authority ends at the first '/', '?' or '#'.
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..authority_end];

        // A backslash in the authority is a path separator to a WHATWG URL
        // parser, so the host this parser would read is not the host the
        // request would reach. Fail closed rather than guess.
        if authority.contains('\\') {
            return None;
        }

        // Strip the userinfo: everything up to the last '@' in the authority.
        let host_port = authority
            .rsplit_once('@')
            .map_or(authority, |(_, after)| after);

        // IPv6 literals are bracketed: `[::1]:11434`.
        let (host, port) = if let Some(inner) = host_port.strip_prefix('[') {
            let (inside, after) = inner.split_once(']')?;
            (inside, port_of(after))
        } else {
            match host_port.split_once(':') {
                Some((host, after)) => (host, port_of(after)),
                None => (host_port, None),
            }
        };

        let host = host.trim_end_matches('.').to_ascii_lowercase();
        if host.is_empty() {
            return None;
        }

        // The path is what follows the authority, without the query or the
        // fragment and without its trailing slashes — the Python reads the
        // same shape from `urlparse(...).path.rstrip("/")`.
        let path = rest[authority_end..]
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/');

        Some(Self { host, port, path })
    }
}

/// The port in `after`, if `after` names a valid one.
fn port_of(after: &str) -> Option<u16> {
    after.strip_prefix(':').and_then(|port| port.parse().ok())
}

/// Whether an address is loopback, private, link-local, or in the Tailscale CGNAT
/// range `100.64.0.0/10`.
fn is_private_or_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || in_tailscale_v4(v4)
        }
        // `fe80::/10` is link-local, exactly as `169.254.0.0/16` is on IPv4.
        // The IPv4 arm has always covered it, and a predicate that treats the
        // two families differently is not the predicate the doc comment
        // describes.
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unicast_link_local() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Membership of `100.64.0.0/10`, the CGNAT block Tailscale hands out.
///
/// Only that block is Tailscale. The rest of `100.0.0.0/8` contains public
/// ranges, and a strict provider addressed by one of those must not receive
/// the llama.cpp extras.
fn in_tailscale_v4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}
