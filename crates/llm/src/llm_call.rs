//! The call layer: the retry wrapper, and the request every provider call goes
//! through.
//!
//! Ports `llm_call` (`src/llm_core.py:1969`) and `llm_call_async`
//! (`src/llm_core.py:2262`), including the retry policy of the latter.
//!
//! # The transport is injected — and there is a real one
//!
//! The call layer does not know how to speak HTTP: it posts through the
//! [`LlmTransport`] trait, so the retry policy, the sanitiser and the
//! consolidation are testable with a fake transport and no network at all.
//!
//! * [`LlmTransport`] is the outbound surface, and the caller supplies it.
//! * [`ReqwestTransport`] is the production implementation of that trait,
//!   built on `reqwest`'s **blocking** client — `AGENTS.md` §8 sanctions
//!   `reqwest` for this crate, and the call layer is synchronous.
//! * [`UnavailableTransport`] fails loudly instead of fabricating a success.
//! * [`RequestBody`] is a distinct type with a redacting `Debug`, because a
//!   request body carries the user's own words.
//!
//! The result is that the retry policy, the sanitiser and the consolidation
//! are all testable with a fake transport and no network at all — while the
//! production path has a transport that can actually reach a provider.
//!
//! # What is retried, and what is not
//!
//! The Python's retry lives in `llm_call_async`; its synchronous sibling does
//! not retry at all. This port has one call layer, and it carries the async
//! path's policy:
//!
//! * **A provider status is retried only for `429`, `502`, `503` and `504`.**
//!   Every other status — `400`, `401`, `403`, `404`, `422`, and also `500` —
//!   is raised immediately. A blanket "retry any error" would hammer a
//!   provider that has already said the request is wrong, and would turn one
//!   bad request into three.
//! * **A transport failure is retried for everything except a request that
//!   could not be configured.** A connect error, a connect timeout, a read,
//!   pool or write timeout, a protocol error and a network error are all
//!   transient as far as the Python is concerned; a malformed request is not.
//! * **The attempt count is three, in total.** `LLMConfig.MAX_RETRIES` is 3
//!   and the Python's loop is `while attempt < max_retries`, so three is the
//!   number of *attempts*, not three attempts after the first.
//!
//! The dead-host cooldown ([`crate::cooldown`]) and the response cache
//! ([`crate::response_cache`]) are part of this port, and both are injected:
//! a call that has neither behaves exactly as it did before, and a call that
//! has both behaves as the Python's `llm_call_async` does.
//!
//! With a cooldown, the Python's rule is reproduced exactly: a host that is
//! already dead fails the call with HTTP 503 before anything is sent, a
//! connect failure counts against the host, and the **second** consecutive
//! failure cools the host — at which point the call gives up instead of
//! making a third attempt. A success clears the host's failure count.
//!
//! # The call is synchronous
//!
//! The transport is a blocking one, so the whole call blocks: the caller must
//! run it on a blocking task (`AGENTS.md` §6), not on the async runtime.
//! [`ReqwestTransport`] inherits that: `reqwest`'s blocking client panics
//! when it is driven from inside an async runtime, so the call belongs on a
//! `tokio::task::spawn_blocking` task.

use std::{
    collections::BTreeMap,
    fmt,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{
    cache_affinity::UrlParts,
    cooldown::HostCooldown,
    payloads::{
        build_anthropic_headers, build_anthropic_payload, build_chatgpt_responses_payload,
        build_ollama_payload, build_openai_payload, is_falsy, python_str,
    },
    response_cache::{CacheKeyParts, ResponseCache, cache_key},
    sanitize::{consolidate_system_messages, sanitize_llm_messages},
};

/// The number of attempts a call makes before it gives up.
///
/// Ports `LLMConfig.MAX_RETRIES` (`src/llm_core.py:147`).
///
/// The Python's loop is `while attempt < max_retries`, so this is the *total*
/// number of attempts: one call and two retries.
pub const MAX_RETRIES: u32 = 3;

/// The delay between two attempts.
///
/// Ports `LLMConfig.RETRY_DELAY` (`src/llm_core.py:148`).
pub const RETRY_DELAY: Duration = Duration::from_millis(500);

/// The per-request timeout of a non-streaming call.
///
/// Ports `LLMConfig.DEFAULT_TIMEOUT` (`src/llm_core.py:144`).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The connect budget of a single attempt.
///
/// Ports `LLMConfig.CONNECT_TIMEOUT` (`src/llm_core.py:157`): ten seconds
/// for the TCP+TLS connect of one attempt, overridable with the
/// `LLM_CONNECT_TIMEOUT` environment variable.
///
/// The connect budget is deliberately **shorter** than the read budget, and
/// the Python says why: a public cloud endpoint takes a second or two to
/// connect cold, but a genuinely dead upstream must not hold a call for the
/// whole read timeout. It is also the budget that keeps the host cooldown
/// honest — a connect failure is the one failure that cools the host down,
/// and it has to arrive while the caller is still waiting.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The environment variable that overrides the connect budget.
///
/// Ports the `LLM_CONNECT_TIMEOUT` of `LLMConfig.CONNECT_TIMEOUT`
/// (`src/llm_core.py:157`).
pub const CONNECT_TIMEOUT_ENV_VAR: &str = "LLM_CONNECT_TIMEOUT";

/// The connect budget, given the raw value of the environment variable.
///
/// Ports `float(os.getenv('LLM_CONNECT_TIMEOUT', '10') or '10')`
/// (`src/llm_core.py:157`).
///
/// An unset or empty variable is the default. A value that is not a positive
/// number falls back to the default as well: the Python raises at import
/// there, and a transport that refuses to start over a typo in a timeout is
/// worse than one that uses the documented default.
#[must_use]
pub fn connect_timeout(value: Option<&str>) -> Duration {
    let Some(seconds) = value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<f64>().ok())
    else {
        return DEFAULT_CONNECT_TIMEOUT;
    };

    if seconds <= 0.0 || !seconds.is_finite() {
        return DEFAULT_CONNECT_TIMEOUT;
    }

    Duration::try_from_secs_f64(seconds).unwrap_or(DEFAULT_CONNECT_TIMEOUT)
}

/// The connect budget, as the environment has it now.
///
/// The variable is read once, when the transport is built — the Python reads
/// it once too, at import time.
#[must_use]
pub fn connect_timeout_from_env() -> Duration {
    let value =
        std::env::var_os(CONNECT_TIMEOUT_ENV_VAR).map(|value| value.to_string_lossy().into_owned());
    connect_timeout(value.as_deref())
}

/// The provider a request goes to.
///
/// A wire name, as the Python's `_detect_provider` returns it
/// (`src/llm_core.py:966`). The host of the endpoint URL decides the name,
/// and the caller — which already holds the configured endpoint — resolves it
/// before the call. An unknown name is the OpenAI-compatible default, which
/// is what the Python does with an unknown host.
pub type ProviderName = String;

/// The outbound HTTP surface the call layer uses.
///
/// **Synchronous on purpose.** The transport blocks, so the call blocks, and
/// the caller has to run it on a blocking task (`AGENTS.md` §6).
pub trait LlmTransport: Send + Sync + fmt::Debug {
    /// Posts `body` to `url`, and waits at most `timeout` for the answer.
    ///
    /// # Errors
    ///
    /// Returns the [`TransportError`] that stopped the request. A provider
    /// that answered — with any status — is a success here; the status is
    /// the call layer's business, not the transport's.
    fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &RequestBody,
        timeout: Duration,
    ) -> Result<LlmResponse, TransportError>;
}

/// The body of an outbound provider request.
///
/// A distinct type rather than a `serde_json::Value` alone, so that a `{:?}`
/// in a log line cannot print the conversation: it carries the user's own
/// words, and a provider's error message can quote them back
/// (`AGENTS.md` §7).
pub struct RequestBody(Value);

impl RequestBody {
    /// Wraps a JSON body.
    #[must_use]
    pub fn new(body: Value) -> Self {
        Self(body)
    }

    /// The body, as JSON.
    #[must_use]
    pub fn as_value(&self) -> &Value {
        &self.0
    }
}

impl fmt::Debug for RequestBody {
    /// Redacted, always.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RequestBody(<redacted>)")
    }
}

/// A provider's answer to a request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlmResponse {
    /// The HTTP status the provider answered with.
    pub status: u16,
    /// The response body.
    pub body: String,
}

impl LlmResponse {
    /// A response with the given status and body.
    #[must_use]
    pub fn new(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
        }
    }

    /// Whether the status is a success.
    ///
    /// The Python's `httpx.Response.is_success`: any `2xx`.
    #[must_use]
    pub const fn is_success(&self) -> bool {
        self.status >= 200 && self.status < 300
    }
}

/// Why a request never reached the provider.
///
/// The variants mirror the `httpx` exception classes the Python's
/// `llm_call_async` tells apart (`src/llm_core.py:2479`), because each one
/// carries its own retry rule and its own reported status.
///
/// There is no free-form message: a transport failure is reported as a
/// status and a fixed phrase, so a client library's error text — which can
/// contain the URL it was connecting to — never reaches a log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransportError {
    /// The connection could not be established.
    Connect,
    /// The connection could not be established in time.
    ConnectTimeout,
    /// The provider did not answer in time.
    ReadTimeout,
    /// No connection could be taken from the pool in time.
    PoolTimeout,
    /// The request could not be delivered in time.
    WriteTimeout,
    /// The peer broke the protocol.
    Protocol,
    /// The network failed.
    Network,
    /// The request could not be configured at all.
    ///
    /// A malformed URL or an unusable client is not transient, so this is the
    /// one transport failure the Python does not retry.
    Request,
}

impl TransportError {
    /// Whether the Python retries this failure.
    ///
    /// Everything except [`TransportError::Request`] is transient as far as
    /// the Python is concerned (`src/llm_core.py:2479`).
    #[must_use]
    pub const fn is_retriable(self) -> bool {
        !matches!(self, Self::Request)
    }

    /// The HTTP status the Python reports for this failure.
    ///
    /// Ports the status each `except` clause raises (`src/llm_core.py:2479`):
    /// an unreachable host is a 503, a timeout is a 504, and everything else
    /// is a 502.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::Connect | Self::ConnectTimeout => 503,
            Self::ReadTimeout | Self::PoolTimeout | Self::WriteTimeout => 504,
            Self::Protocol | Self::Network | Self::Request => 502,
        }
    }

    /// The phrase reported for this failure.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Connect => "the provider could not be reached",
            Self::ConnectTimeout => "the provider could not be reached in time",
            Self::ReadTimeout => "the provider did not answer in time",
            Self::PoolTimeout => "no upstream connection could be acquired in time",
            Self::WriteTimeout => "the request could not be delivered in time",
            Self::Protocol => "the provider broke the protocol",
            Self::Network => "the network failed",
            Self::Request => "the request could not be configured",
        }
    }
}

/// Why a transport could not be built.
///
/// A transport is built once, at start-up. Failing to build one is a
/// configuration failure — a TLS backend that will not initialise, or a
/// system resolver that will not load — and it is not transient, so it is
/// never retried: the process cannot make a provider call at all.
#[derive(Debug, thiserror::Error)]
pub enum TransportBuildError {
    /// The HTTP client could not be created.
    #[error("the HTTP client could not be created")]
    Client(#[source] reqwest::Error),
}

/// Why a call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum LlmError {
    /// The provider answered with a non-success status.
    Provider {
        /// The status the provider answered with.
        status: u16,
        /// What the provider said about it.
        detail: String,
    },
    /// The request never reached the provider.
    Transport {
        /// What went wrong.
        kind: TransportError,
    },
    /// The provider answered, but the body was not the shape this crate reads.
    UnexpectedSchema {
        /// The status the failure is reported as.
        status: u16,
        /// What was missing.
        detail: String,
    },
    /// The provider needs a request shape this call layer does not build.
    ///
    /// Reserved for future providers. The `ChatGPT` Subscription (Codex)
    /// provider is no longer one of them: it is sent a streamed Responses
    /// body and its SSE answer is collected here (`src/llm_core.py:2304`).
    UnsupportedProvider {
        /// The provider that was asked for.
        provider: String,
    },
}

impl LlmError {
    /// The HTTP status this failure maps to.
    ///
    /// The Python raises an `HTTPException` with these statuses, and the web
    /// layer maps them one-for-one (`AGENTS.md` §5: status codes are decided
    /// in `odysseus-web`).
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Provider { status, .. } | Self::UnexpectedSchema { status, .. } => *status,
            Self::Transport { kind } => kind.status(),
            Self::UnsupportedProvider { .. } => 501,
        }
    }
}

impl fmt::Display for LlmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider { status, detail } if detail.is_empty() => {
                write!(f, "the provider answered HTTP {status}")
            }
            Self::Provider { status, detail } => {
                write!(f, "the provider answered HTTP {status}: {detail}")
            }
            Self::Transport { kind } => write!(f, "{}", kind.message()),
            Self::UnexpectedSchema { detail, .. } => {
                write!(f, "the provider's answer had an unexpected shape: {detail}")
            }
            Self::UnsupportedProvider { provider } => {
                write!(
                    f,
                    "the {provider} provider needs a request shape this crate does not build"
                )
            }
        }
    }
}

impl std::error::Error for LlmError {}

/// The delay between two attempts.
///
/// Injected so that a test can assert the backoff without waiting for it
/// (`AGENTS.md` §11: no `sleep`-based synchronisation in a test).
pub trait Backoff: Send + Sync + fmt::Debug {
    /// Waits for `delay` before the next attempt.
    fn wait(&self, delay: Duration);
}

/// A monotonic clock.
///
/// Injected so that a test can assert a duration without waiting for it, and
/// so that a wall-clock jump cannot shorten or extend a cooldown. The
/// Python's cooldown reads `time.time()`, which is a wall clock; the
/// monotonic clock is the same arithmetic with a better guarantee.
pub trait Clock: Send + Sync + fmt::Debug {
    /// The current instant.
    fn now(&self) -> Instant;
}

/// The production clock: the system monotonic clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// The production backoff: blocks the calling thread.
///
/// The transport is blocking too, so the call is already off the async
/// runtime; blocking here is no worse than blocking in the transport, and it
/// is what the Python's `await asyncio.sleep(RETRY_DELAY)` amounts to for a
/// caller that is not on an event loop.
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadBackoff;

impl Backoff for ThreadBackoff {
    fn wait(&self, delay: Duration) {
        std::thread::sleep(delay);
    }
}

/// The transport installed when no transport is configured.
///
/// **Every call fails.** A call that pretended to have reached a provider
/// would be a stub presented as working (`AGENTS.md` N2). The failure is a
/// reported one — and it is *not* retried, because a request that could not
/// be configured is not transient.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableTransport;

impl LlmTransport for UnavailableTransport {
    fn post(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
        _body: &RequestBody,
        _timeout: Duration,
    ) -> Result<LlmResponse, TransportError> {
        Err(TransportError::Request)
    }
}

/// The real transport: HTTP over `reqwest`'s blocking client.
///
/// This is the production implementation of [`LlmTransport`]. It is built on
/// `reqwest`'s **blocking** client because this crate has no async runtime of
/// its own and the call layer is synchronous — `AGENTS.md` §8 sanctions
/// `reqwest` for `odysseus-llm`, and §6 (D11) requires the caller to run the
/// call off the runtime.
///
/// # Panics
///
/// **`reqwest`'s blocking client panics when it is driven from inside an
/// async runtime.** `reqwest::blocking` owns a runtime of its own, and
/// building one from within another is a panic rather than an error — so a
/// caller that reaches this transport straight from an `async fn` gets a
/// panic, not a [`TransportError`]. Run the call off the runtime's threads:
/// on `tokio`, that is `tokio::task::spawn_blocking` (`AGENTS.md` §6, D11).
///
/// ```no_run
/// use std::sync::Arc;
/// use std::thread;
///
/// use odysseus_llm::llm_call::{LlmRequest, ReqwestTransport, llm_call};
///
/// let transport = Arc::new(ReqwestTransport::new().expect("the transport builds"));
/// let request = LlmRequest::new("openai", "https://api.openai.com/v1", "gpt-4o", vec![]);
///
/// let worker = thread::spawn(move || llm_call(transport.as_ref(), &request));
/// let answer = worker.join().expect("the worker did not panic");
/// # let _ = answer;
/// ```
///
/// # The defaults
///
/// The client is configured to match the Python's `httpx`, because the Python
/// calls `httpx.post` with its defaults:
///
/// * **Redirects are not followed.** `httpx`'s `follow_redirects` is `False`,
///   so a provider's `302` reaches the call layer as a `302` — and the
///   credential is never replayed to another host.
/// * **Proxies come from the environment**, which is `httpx`'s `trust_env=True`
///   and `reqwest`'s own default.
/// * **There is no cookie jar.** `httpx.post` builds a throwaway client per
///   call, so no cookie outlives a request there; a long-lived client must
///   not invent that state.
/// * **HTTP/1.1 only**, because `httpx` speaks HTTP/1.1 only.
/// * **TLS is `rustls`** with the bundled Mozilla roots — the same trust store
///   `httpx` reaches through `certifi`, and no OpenSSL headers to find.
/// * **No `User-Agent` is added.** `httpx` sends its own; a provider that
///   wants a specific one gets it through the request's headers, which is
///   where the Python puts it too (`apply_kimi_code_headers`).
///
/// The trust store is the bundled root set and nothing else. The Python's
/// `LLM_CA_BUNDLE` — an operator-supplied PEM for a provider behind a
/// private CA — is **not** ported here: widening a trust store is its own
/// decision, and until it is made a private-CA provider is unreachable
/// rather than silently unverified.
///
/// # The timeout
///
/// The Python's per-request timeout is not one number but four
/// (`_call_timeout`, `src/llm_core.py:166`): a connect budget of ten
/// seconds, a read budget of the caller's timeout, a write budget of ten
/// seconds and a pool budget of five. `reqwest` has one deadline, so the
/// port keeps the two that matter and folds the rest into it:
///
/// * **The connect budget** is [`DEFAULT_CONNECT_TIMEOUT`], overridable with
///   the `LLM_CONNECT_TIMEOUT` environment variable — the Python's
///   `LLMConfig.CONNECT_TIMEOUT`. It is *shorter* than the read budget on
///   purpose, and that is what keeps the host cooldown honest: a connect
///   that runs out is a connect failure, which cools the host down, exactly
///   as the Python's `httpx.ConnectTimeout` does.
/// * **The read budget** is the caller's own timeout, and it bounds the
///   whole request — headers and body together. A provider that stops
///   answering half-way through a reply cannot hold the thread forever.
///
/// A caller whose timeout is shorter than the connect budget inverts the
/// order: the read budget then runs out first, and the failure is reported
/// as a read timeout rather than a connect one. The default read budget
/// ([`DEFAULT_TIMEOUT`]) is longer than the connect budget, so the usual
/// order is the Python's.
///
/// The client keeps a [`DEFAULT_TIMEOUT`] deadline of its own as a backstop
/// for a request that carries none.
///
/// A zero timeout is a deadline of zero — the request fails at once. That is
/// a deliberate difference from `httpx`, where a zero timeout means "no
/// timeout at all": a request that must not wait cannot be told to wait
/// forever by accident.
///
/// The body is decoded as UTF-8, with the invalid sequences replaced. The
/// provider APIs answer in UTF-8, and `httpx`'s own charset handling would
/// cost an `encoding_rs` dependency for no case that occurs.
///
/// # What is never written down
///
/// The request body, the headers and the URL's query string never reach a
/// log line or a `Debug`: a body carries the user's own words, and the
/// headers carry the credential. [`RequestBody`]'s `Debug` is redacted for
/// exactly this reason, and a failure is reported as a [`TransportError`]
/// variant — never as the client library's error text, which can contain the
/// URL it was connecting to.
pub struct ReqwestTransport {
    /// The HTTP client every request goes through.
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    /// Builds a transport with the crate's default client.
    ///
    /// The client is configured as described on the type: no redirects, no
    /// cookie jar, environment proxies, HTTP/1.1, and `rustls` with the
    /// bundled roots.
    ///
    /// Build it **once** and share it: the client pools connections, and the
    /// Python keeps one process-wide `httpx.AsyncClient` for the same reason
    /// (`src/llm_core.py:510`).
    ///
    /// # Errors
    ///
    /// Returns [`TransportBuildError`] when the TLS backend or the system
    /// resolver cannot be initialised. That is a start-up failure, not a
    /// transient one, and it is never retried.
    pub fn new() -> Result<Self, TransportBuildError> {
        let client = reqwest::blocking::Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .connect_timeout(connect_timeout_from_env())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(TransportBuildError::Client)?;
        Ok(Self { client })
    }
}

impl fmt::Debug for ReqwestTransport {
    /// Prints the transport's shape and nothing else.
    ///
    /// The client holds no credential of its own — the headers travel with
    /// the request — but a `Debug` that prints a configuration is a `Debug`
    /// that can grow one, so this one stays empty on purpose.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReqwestTransport").finish_non_exhaustive()
    }
}

impl LlmTransport for ReqwestTransport {
    fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &RequestBody,
        timeout: Duration,
    ) -> Result<LlmResponse, TransportError> {
        let payload =
            serde_json::to_string(body.as_value()).map_err(|_| TransportError::Request)?;

        let mut request = self.client.post(url).timeout(timeout).body(payload);

        // `httpx.post(json=...)` sets the content type itself. The call layer
        // sets it too, but a transport used on its own must not send a body
        // without one — and a caller that set its own must keep it.
        let mut content_type = false;
        for (name, value) in headers {
            content_type |= name.eq_ignore_ascii_case("content-type");
            request = request.header(name.as_str(), value.as_str());
        }
        if !content_type {
            request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
        }

        let response = request.send().map_err(|error| classify(&error))?;
        let status = response.status().as_u16();
        let body = response.text().map_err(|error| classify(&error))?;
        Ok(LlmResponse::new(status, body))
    }
}

/// Maps a `reqwest` failure onto the crate's transport failures.
///
/// The Python's `llm_call_async` tells the `httpx` exception classes apart,
/// because each one carries its own retry rule and its own reported status
/// (`src/llm_core.py:2479`). `reqwest` reports a coarser shape, so the
/// mapping is by **policy** rather than by name:
///
/// | `reqwest` says | Python says | [`TransportError`] | retried | status |
/// |---|---|---|---|---|
/// | the request could not be built | `httpx.RequestError` | [`Request`](TransportError::Request) | no | 502 |
/// | the connection failed | `httpx.ConnectError` | [`Connect`](TransportError::Connect) | yes | 503 |
/// | the connection timed out | `httpx.ConnectTimeout` | [`ConnectTimeout`](TransportError::ConnectTimeout) | yes | 503 |
/// | the request timed out | `httpx.ReadTimeout` | [`ReadTimeout`](TransportError::ReadTimeout) | yes | 504 |
/// | anything else | `httpx.NetworkError` | [`Network`](TransportError::Network) | yes | 502 |
///
/// Two of the Python's classes have no `reqwest` counterpart, and neither
/// costs anything:
///
/// * `httpx.ProtocolError` is reported as [`TransportError::Network`]. The
///   Python retries it and reports it as HTTP 502, which is exactly what
///   [`TransportError::Network`] does.
/// * `httpx.WriteTimeout` is reported as [`TransportError::ReadTimeout`]. The
///   Python retries it and reports it as HTTP 504, which is exactly what
///   [`TransportError::ReadTimeout`] does — and `reqwest`'s single deadline
///   cannot tell a stalled write from a stalled read anyway.
/// * `httpx.PoolTimeout` has no counterpart at all: `reqwest` opens a
///   connection when it needs one, so there is no pool to time out on. The
///   Python reports it as HTTP 504 and retries it, which is what
///   [`TransportError::ReadTimeout`] does.
///
/// The one distinction that *does* matter is preserved exactly: a failure to
/// reach the host at all is [`TransportError::Connect`] or
/// [`TransportError::ConnectTimeout`], and only those two cool the host down
/// (`is_connect_failure`).
fn classify(error: &reqwest::Error) -> TransportError {
    if error.is_builder() {
        // A malformed URL, an unusable header, an unserialisable body:
        // `httpx.InvalidURL` and `httpx.RequestError`, which the Python
        // raises without retrying.
        return TransportError::Request;
    }
    if error.is_redirect() {
        // `httpx.TooManyRedirects` is a `RequestError` as well. The default
        // client never follows a redirect, so this is unreachable unless a
        // caller builds its own client.
        return TransportError::Request;
    }
    if error.is_connect() {
        return if error.is_timeout() {
            TransportError::ConnectTimeout
        } else {
            TransportError::Connect
        };
    }
    if error.is_timeout() {
        // The provider did not answer in time, or stopped answering
        // half-way through the body.
        return TransportError::ReadTimeout;
    }
    if error.is_decode() {
        // `httpx.DecodingError` is a `RequestError`, which the Python does
        // not retry.
        return TransportError::Request;
    }
    // A reset peer, a truncated body, a broken pipe: `httpx.NetworkError`.
    TransportError::Network
}

/// A request to an LLM provider.
pub struct LlmRequest {
    /// The provider wire name, as the Python's `_detect_provider` returns it.
    ///
    /// An unknown name is the OpenAI-compatible default.
    pub provider: ProviderName,
    /// The endpoint URL.
    pub url: String,
    /// The model id.
    pub model: String,
    /// The conversation, in Odysseus's canonical OpenAI shape.
    pub messages: Vec<Value>,
    /// The sampling temperature.
    pub temperature: Option<f64>,
    /// The output cap.
    pub max_tokens: Option<i64>,
    /// The provider headers, including the credential.
    pub headers: BTreeMap<String, String>,
    /// The per-request timeout.
    pub timeout: Duration,
}

impl LlmRequest {
    /// A request with the given provider, endpoint, model and conversation.
    ///
    /// The optional fields keep their neutral values: no temperature, no output
    /// cap, no headers, and the Python's [`DEFAULT_TIMEOUT`].
    #[must_use]
    pub fn new(provider: &str, url: &str, model: &str, messages: Vec<Value>) -> Self {
        Self {
            provider: provider.to_owned(),
            url: url.to_owned(),
            model: model.to_owned(),
            messages,
            temperature: None,
            max_tokens: None,
            headers: BTreeMap::new(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

impl fmt::Debug for LlmRequest {
    /// The headers are redacted: they carry the API key. The URL is shown
    /// without its query string, because some providers take the key there.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LlmRequest")
            .field("provider", &self.provider)
            .field("url", &url_without_query(&self.url))
            .field("model", &self.model)
            .field("headers", &"<redacted>")
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

/// The collaborators a call uses besides the transport.
///
/// Every one of them is optional and every one of them is injected: the call
/// layer holds no global state, so a test can drive the retry policy, the
/// dead-host cooldown and the response cache with no network, no wall clock
/// and no shared fixture.
#[derive(Debug, Default)]
pub struct CallContext<'a> {
    /// The dead-host cooldown.
    ///
    /// The Python consults it before the call, counts a connect failure
    /// against the host, and clears the host's failure count when the call
    /// succeeds.
    pub cooldown: Option<&'a HostCooldown>,
    /// The response cache.
    ///
    /// The Python consults it before the call and writes the answer into it
    /// afterwards. The key partitions by the caller's credential identity, so
    /// one account's reply is never served to another.
    pub cache: Option<&'a ResponseCache>,
    /// The delay between two attempts.
    ///
    /// The default is the blocking [`ThreadBackoff`].
    pub backoff: Option<&'a dyn Backoff>,
}

/// Calls a provider, and retries what the Python retries.
///
/// Ports `llm_call_async` (`src/llm_core.py:2262`): the messages are
/// sanitised and consolidated, the provider's request body is built, the
/// request goes out, and a failure that the Python considers transient is
/// retried up to [`MAX_RETRIES`] times in total.
///
/// The backoff is the blocking [`ThreadBackoff`]. A test that must not wait
/// uses [`llm_call_with_backoff`] with its own [`Backoff`], and a caller that
/// has a cooldown or a cache uses [`llm_call_with`].
///
/// # Errors
///
/// Returns the [`LlmError`] the call ended with: the provider's own status
/// for a non-success answer, the transport failure for a request that never
/// arrived, or a schema error for an answer this crate cannot read.
pub fn llm_call(transport: &dyn LlmTransport, request: &LlmRequest) -> Result<String, LlmError> {
    llm_call_with_backoff(transport, request, &ThreadBackoff)
}

/// Calls a provider with an injected backoff.
///
/// The same call as [`llm_call`], with the delay between two attempts left to
/// the caller. This is the seam the tests use: a backoff that records the
/// delay instead of waiting for it.
///
/// # Errors
///
/// Returns the [`LlmError`] the call ended with.
pub fn llm_call_with_backoff(
    transport: &dyn LlmTransport,
    request: &LlmRequest,
    backoff: &dyn Backoff,
) -> Result<String, LlmError> {
    llm_call_with(
        transport,
        request,
        &CallContext {
            backoff: Some(backoff),
            ..CallContext::default()
        },
    )
}

/// Calls a provider with the machinery around the call.
///
/// The same call as [`llm_call`], with the dead-host cooldown and the
/// response cache left to the caller. Both are optional, and a context
/// without either behaves exactly like [`llm_call`].
///
/// The order of the steps is the Python's (`src/llm_core.py:2294`):
///
/// 1. the conversation is sanitised and consolidated,
/// 2. the cache is consulted — a hit is returned without a request going
///    out,
/// 3. the provider's request is built and the endpoint normalised,
/// 4. a host that is dead fails the call with HTTP 503 before anything is
///    sent,
/// 5. the call goes out, and a transient failure is retried,
/// 6. a success clears the host's failure count, and the answer is written
///    into the cache.
///
/// # Errors
///
/// Returns the [`LlmError`] the call ended with.
pub fn llm_call_with(
    transport: &dyn LlmTransport,
    request: &LlmRequest,
    context: &CallContext<'_>,
) -> Result<String, LlmError> {
    let messages = consolidate_system_messages(sanitize_llm_messages(&request.messages));

    let key = context.cache.map(|_| {
        cache_key(&CacheKeyParts {
            url: &request.url,
            model: &request.model,
            messages: &messages,
            temperature: request.temperature,
            max_tokens: request.max_tokens,
            headers: &request.headers,
        })
    });

    if let (Some(cache), Some(key)) = (context.cache, key)
        && let Some(cached) = cache.get(&key)
    {
        // The Python's `if cached_response:` — an empty reply is a miss, not
        // a hit.
        if !cached.text().is_empty() {
            return Ok(cached.text().to_owned());
        }
    }

    let prepared = prepare(request, &messages);

    if let Some(cooldown) = context.cooldown
        && cooldown.is_host_dead(&prepared.url)
    {
        // The Python raises HTTP 503 here, before the request goes out.
        return Err(LlmError::Transport {
            kind: TransportError::Connect,
        });
    }

    let backoff = context.backoff.unwrap_or(&ThreadBackoff);
    let mut attempt = 1u32;

    loop {
        let outcome = transport.post(
            &prepared.url,
            &prepared.headers,
            &prepared.body,
            request.timeout,
        );

        match outcome {
            Ok(response) if response.is_success() => {
                if let Some(cooldown) = context.cooldown {
                    cooldown.clear_host_dead(&prepared.url);
                }
                let parsed = parse_response(
                    &request.provider,
                    &response.body,
                    &request.headers,
                    &request.model,
                )?;
                // A provider can quote the key it was given back at the
                // caller. The answer the user sees must not carry it, and
                // the copy that goes into the cache must not either — a
                // cached reply is replayed to whoever asks for it next.
                let text = redact_credentials(&parsed.text, &request.headers);
                if let (Some(cache), Some(key)) = (context.cache, key) {
                    cache.set(&key, &text, parsed.model.as_deref());
                }
                return Ok(text);
            }
            Ok(response) => {
                if is_retriable_status(response.status) && attempt < MAX_RETRIES {
                    backoff.wait(RETRY_DELAY);
                    attempt += 1;
                    continue;
                }
                return Err(LlmError::Provider {
                    status: response.status,
                    detail: upstream_detail(&response.body, &request.headers),
                });
            }
            Err(kind) => {
                if is_connect_failure(kind) {
                    // The Python counts a connect failure against the host,
                    // and gives up as soon as the host is cooled — which is
                    // the second consecutive failure.
                    let cooled = context
                        .cooldown
                        .is_some_and(|cooldown| cooldown.mark_host_dead(&prepared.url));
                    if cooled || attempt >= MAX_RETRIES {
                        return Err(LlmError::Transport { kind });
                    }
                    backoff.wait(RETRY_DELAY);
                    attempt += 1;
                    continue;
                }
                if kind.is_retriable() && attempt < MAX_RETRIES {
                    backoff.wait(RETRY_DELAY);
                    attempt += 1;
                    continue;
                }
                return Err(LlmError::Transport { kind });
            }
        }
    }
}

/// Whether a transport failure is a failure to reach the host at all.
///
/// Ports the `except (httpx.ConnectError, httpx.ConnectTimeout)` clause of
/// `llm_call_async` (`src/llm_core.py:2479`) — the two failures that mark a
/// host dead.
#[must_use]
pub const fn is_connect_failure(kind: TransportError) -> bool {
    matches!(
        kind,
        TransportError::Connect | TransportError::ConnectTimeout
    )
}

/// Whether the Python retries a provider status.
///
/// Ports the `r.status_code in (429, 502, 503, 504)` clause of
/// `llm_call_async` (`src/llm_core.py:2423`).
///
/// Everything else is raised immediately. `500` is in neither list: the
/// Python does not retry a server error that is not one of its four, and a
/// blanket "retry every failure" would turn one bad request into three.
#[must_use]
pub const fn is_retriable_status(status: u16) -> bool {
    matches!(status, 429 | 502 | 503 | 504)
}

/// The request that goes on the wire, ready to be sent.
struct Prepared {
    url: String,
    headers: BTreeMap<String, String>,
    body: RequestBody,
}

/// Builds the provider's request from a sanitised, consolidated conversation.
///
/// The conversation is prepared by the caller, because the cache key is
/// computed from it before the request is built — the Python does the same
/// (`src/llm_core.py:2294`).
fn prepare(request: &LlmRequest, messages: &[Value]) -> Prepared {
    match request.provider.as_str() {
        "anthropic" => {
            let url = normalize_anthropic_url(&request.url);
            let headers = build_anthropic_headers(&request.headers);
            let body = build_anthropic_payload(
                &request.model,
                messages,
                request.temperature,
                request.max_tokens,
                false,
                &[],
            );
            Prepared {
                url,
                headers,
                body: RequestBody::new(body),
            }
        }
        "ollama" => {
            let url = normalize_ollama_url(&request.url);
            let mut headers = BTreeMap::new();
            headers.insert("Content-Type".to_owned(), "application/json".to_owned());
            headers.extend(
                request
                    .headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone())),
            );
            // `num_ctx` stays unset: the Python reads it from the database
            // (`get_context_length`), and this crate may not touch one.
            let body = build_ollama_payload(
                &request.model,
                messages,
                request.temperature,
                request.max_tokens,
                false,
                &[],
                None,
            );
            Prepared {
                url,
                headers,
                body: RequestBody::new(body),
            }
        }
        "chatgpt-subscription" => {
            let url = normalize_chatgpt_subscription_url(&request.url);
            let headers = provider_headers(&request.provider, &request.headers);
            // The Codex Responses API answers only to a streamed request, even
            // when the caller wants one string back (`src/llm_core.py:2304`).
            // The transport returns the whole SSE body at once, and
            // `parse_response` collects the deltas into that string.
            let body = build_chatgpt_responses_payload(
                &request.model,
                messages,
                request.temperature,
                true,
            );
            Prepared {
                url,
                headers,
                body: RequestBody::new(body),
            }
        }
        _ => {
            let url = normalize_openai_chat_url(&request.url);
            let headers = provider_headers(&request.provider, &request.headers);
            let body = build_openai_payload(
                &request.provider,
                &request.model,
                messages,
                request.temperature,
                request.max_tokens,
                false,
                &url,
            );
            Prepared {
                url,
                headers,
                body: RequestBody::new(body),
            }
        }
    }
}

/// The headers an OpenAI-compatible request carries.
///
/// Ports `_provider_headers` (`src/llm_core.py:1097`).
///
/// `OpenRouter` asks for two extra headers, and they are added only when the
/// caller did not set them: `OpenRouter` uses them for its dashboard, and a
/// request-specific value always wins.
fn provider_headers(
    provider: &str,
    headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut built = BTreeMap::new();
    built.insert("Content-Type".to_owned(), "application/json".to_owned());
    built.extend(
        headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone())),
    );

    if provider == "openrouter" {
        built
            .entry("HTTP-Referer".to_owned())
            .or_insert_with(|| "https://github.com/odysseus-dev/odysseus".to_owned());
        built
            .entry("X-OpenRouter-Title".to_owned())
            .or_insert_with(|| "Odysseus".to_owned());
    }

    built
}

/// Ensures an Anthropic URL points at `/v1/messages`.
///
/// Ports `_normalize_anthropic_url` (`src/llm_core.py:1816`).
#[must_use]
pub fn normalize_anthropic_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.ends_with("/v1/messages") {
        return url.to_owned();
    }
    if url.ends_with("/v1") {
        return format!("{url}/messages");
    }
    format!("{url}/v1/messages")
}

/// Ensures a native Ollama URL points at `/api/chat`.
///
/// Ports `_normalize_ollama_url` (`src/llm_core.py:617`).
#[must_use]
pub fn normalize_ollama_url(url: &str) -> String {
    format!("{}/chat", ollama_api_root(url))
}

/// The native Ollama API root of a URL, such as `https://ollama.com/api`.
///
/// Ports `_ollama_api_root` (`src/llm_core.py:596`).
fn ollama_api_root(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let Some(parts) = UrlParts::parse(url) else {
        return url.to_owned();
    };
    let origin = origin_of(url).unwrap_or(url);

    // The Python cuts only the last segment: `/api/chat` becomes `/api`, and
    // `/api/tags` and `/api/generate` become `/api` as well.
    for suffix in ["/chat", "/tags", "/generate"] {
        if let Some(root) = parts.path.strip_suffix(suffix)
            && root.ends_with("/api")
        {
            return format!("{origin}{root}");
        }
    }

    if parts.path.ends_with("/api") {
        return format!("{origin}{}", parts.path);
    }
    if parts.path.is_empty() {
        return format!("{origin}/api");
    }
    if parts.host == "ollama.com" || parts.host.ends_with(".ollama.com") {
        return format!("{origin}/api");
    }
    format!("{origin}{}", parts.path)
}

/// The scheme and authority of a URL, such as `https://ollama.com`.
fn origin_of(url: &str) -> Option<&str> {
    let (scheme, rest) = url.split_once("://")?;
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    Some(&url[..scheme.len() + "://".len() + authority_len])
}

/// Ensures a `ChatGPT` Subscription URL points at `/responses`.
///
/// Ports `_normalize_chatgpt_subscription_url` (`src/llm_core.py:1238`).
#[must_use]
pub fn normalize_chatgpt_subscription_url(url: &str) -> String {
    let base = url.trim().trim_end_matches('/');
    if base.ends_with("/responses") {
        return base.to_owned();
    }
    format!("{base}/responses")
}

/// Ensures an OpenAI-compatible base URL points at `/chat/completions`.
///
/// Ports `_normalize_openai_chat_url` (`src/llm_core.py:623`).
#[must_use]
pub fn normalize_openai_chat_url(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_owned();
    if base.is_empty() {
        return base;
    }
    if base.ends_with("/chat/completions") || base.ends_with("/completions") {
        return base;
    }
    if let Some(stripped) = base.strip_suffix("/models") {
        base = stripped.trim_end_matches('/').to_owned();
    }
    format!("{base}/chat/completions")
}

/// A provider's answer, read out of its response body.
struct ParsedResponse {
    /// The assistant's text.
    text: String,
    /// The model the provider reported, if it reported one.
    model: Option<String>,
}

/// Reads the assistant's answer out of a provider's response body.
///
/// Ports the response parsing of `llm_call_async` (`src/llm_core.py:2438`),
/// including the provider-reported model the Python pairs with the reply in
/// its cache (`actual_model`, `src/llm_core.py:2440`). The `ChatGPT`
/// Subscription branch collects the streamed deltas the Python collects in
/// `llm_call_async` (`src/llm_core.py:2304-2361`).
///
/// # Errors
///
/// Returns [`LlmError::Provider`] when the provider put an error in the body
/// of a successful response, and [`LlmError::UnexpectedSchema`] when the body
/// is not a shape this crate reads.
fn parse_response(
    provider: &str,
    body: &str,
    headers: &BTreeMap<String, String>,
    requested_model: &str,
) -> Result<ParsedResponse, LlmError> {
    if provider == "chatgpt-subscription" {
        return parse_chatgpt_subscription_response(body, headers, requested_model);
    }
    let data: Value = serde_json::from_str(body).map_err(|error| LlmError::UnexpectedSchema {
        status: 502,
        detail: format!("the answer was not JSON: {error}"),
    })?;

    if let Some(error) = data.get("error").filter(|error| !is_falsy(error)) {
        return Err(LlmError::Provider {
            status: provider_error_status(error, 400),
            detail: redact_credentials(&provider_error_detail(error), headers),
        });
    }

    let text = match provider {
        "anthropic" => anthropic_text(&data),
        "ollama" => ollama_text(&data),
        _ => openai_text(&data)?,
    };

    Ok(ParsedResponse {
        text,
        model: Some(reported_model(&data, requested_model)),
    })
}

/// Collects the deltas of a `ChatGPT` Subscription Responses stream.
///
/// The provider answers with SSE even for a caller that asked for one string,
/// so the body is a sequence of `event:` / `data:` lines rather than the JSON
/// object the other providers return (`src/llm_core.py:2304-2364`). A terminal
/// `event: error`, a `response.failed` event, or an `error` field in a data
/// frame is an error from the provider, never a successful empty reply.
fn parse_chatgpt_subscription_response(
    body: &str,
    headers: &BTreeMap<String, String>,
    requested_model: &str,
) -> Result<ParsedResponse, LlmError> {
    let mut text = String::new();
    let mut model = None::<String>;
    let mut event_name = String::new();

    for line in body.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(name) = line.strip_prefix("event:") {
            name.trim().clone_into(&mut event_name);
            continue;
        }
        let Some(raw) = line.strip_prefix("data:") else {
            continue;
        };
        let raw = raw.trim();
        if raw.is_empty() || raw == "[DONE]" {
            continue;
        }
        let Ok(data) = serde_json::from_str::<Value>(raw) else {
            continue;
        };

        let error = if event_name == "error" {
            Some(&data)
        } else {
            data.get("error").filter(|error| !is_falsy(error))
        };
        let event_type = data
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(event_name.as_str());
        let failed = matches!(event_type, "response.failed" | "error");
        if let Some(error) = error.or_else(|| failed.then_some(&data)) {
            let detail = redact_credentials(
                &data
                    .get("text")
                    .and_then(Value::as_str)
                    .map_or_else(|| provider_error_detail(error), str::to_owned),
                headers,
            );
            return Err(LlmError::Provider {
                status: provider_error_status(error, 502),
                detail,
            });
        }

        let reported = data
            .get("response")
            .and_then(|response| response.get("model"))
            .or_else(|| data.get("model"));
        if let Some(reported) = reported.filter(|reported| !is_falsy(reported)) {
            let reported = python_str(reported);
            let reported = reported.trim();
            if !reported.is_empty() {
                model = Some(reported.to_owned());
            }
        }
        if event_type == "response.output_text.delta"
            && let Some(delta) = data.get("delta").and_then(Value::as_str)
        {
            text.push_str(delta);
        }
    }

    Ok(ParsedResponse {
        text,
        model: Some(model.unwrap_or_else(|| requested_model.to_owned())),
    })
}

/// The model the provider reported, or the one that was asked for.
///
/// Ports the `actual_model` half of `llm_call_async`
/// (`src/llm_core.py:2440`): the provider's own model id when it sends one,
/// and the requested model otherwise.
fn reported_model(data: &Value, requested_model: &str) -> String {
    data.get("model")
        .filter(|model| !is_falsy(model))
        .map(python_str)
        .map(|model| model.trim().to_owned())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| requested_model.to_owned())
}

/// The text of an Anthropic Messages API answer.
///
/// Ports `_parse_anthropic_response` (`src/llm_core.py:1625`).
///
/// The `content` array can hold more than one text block — text split around
/// a `tool_use` block, or citation-segmented text — so all of them are
/// concatenated.
fn anthropic_text(data: &Value) -> String {
    data.get("content")
        .and_then(Value::as_array)
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|block| block.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

/// The text of a native Ollama answer.
///
/// Ports `_parse_ollama_response` (`src/llm_core.py:770`).
fn ollama_text(data: &Value) -> String {
    let message = data.get("message").filter(|message| !is_falsy(message));
    message
        .and_then(|message| message.get("content"))
        .filter(|content| !is_falsy(content))
        .map(python_str)
        .or_else(|| {
            data.get("response")
                .filter(|response| !is_falsy(response))
                .map(python_str)
        })
        .unwrap_or_default()
}

/// The text of an OpenAI-compatible answer.
///
/// Ports the `else` branch of `llm_call_async` (`src/llm_core.py:2449`).
///
/// A provider that answers with a structured content array — Mistral's
/// thinking mode does — is read as a thinking block followed by the text.
fn openai_text(data: &Value) -> Result<String, LlmError> {
    let message = data
        .get("choices")
        .and_then(|choices| choices.get(0))
        .and_then(|choice| choice.get("message"))
        .ok_or_else(|| LlmError::UnexpectedSchema {
            status: 502,
            detail: "the answer carried no choices[0].message".to_owned(),
        })?;

    let content = message.get("content");
    match content {
        Some(Value::Array(blocks)) => {
            let (text, thinking) = mistral_content(blocks);
            if thinking.is_empty() {
                Ok(if text.is_empty() {
                    reasoning_content(message)
                } else {
                    text
                })
            } else {
                Ok(format!("{thinking}\n\n{text}"))
            }
        }
        Some(value) if !is_falsy(value) => Ok(python_str(value)),
        _ => Ok(reasoning_content(message)),
    }
}

/// The reasoning a provider echoed back, when there is no answer text.
///
/// Ports the `msg.get("reasoning_content")` fallback of `llm_call_async`
/// (`src/llm_core.py:2461`).
fn reasoning_content(message: &Value) -> String {
    message
        .get("reasoning_content")
        .filter(|reasoning| !is_falsy(reasoning))
        .map(python_str)
        .unwrap_or_default()
}

/// The text and the thinking of a structured (Mistral-style) content array.
///
/// Ports `_normalize_mistral_content` (`src/llm_core.py:1452`).
fn mistral_content(blocks: &[Value]) -> (String, String) {
    let mut text_parts = Vec::new();
    let mut thinking_parts = Vec::new();

    for block in blocks {
        let Some(block_type) = block.get("type").and_then(Value::as_str) else {
            continue;
        };
        match block_type {
            "text" => {
                if let Some(text) = block.get("text").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    text_parts.push(text);
                }
            }
            "thinking" => match block.get("thinking") {
                Some(Value::Array(inner)) => {
                    for part in inner {
                        if let Some(text) = part.get("text").and_then(Value::as_str) {
                            thinking_parts.push(text);
                        }
                    }
                }
                Some(Value::String(inner)) => thinking_parts.push(inner.as_str()),
                _ => {}
            },
            _ => {}
        }
    }

    (text_parts.concat(), thinking_parts.concat())
}

/// What a provider said about a failure, in one line.
///
/// Ports the `detail` half of `_format_upstream_error`
/// (`src/llm_core.py:1310`).
///
/// The Python's sentence also names the provider and the endpoint; those are
/// the caller's to report, and a message must not carry an internal URL
/// (`AGENTS.md` §5).
fn upstream_detail(body: &str, headers: &BTreeMap<String, String>) -> String {
    let detail = match serde_json::from_str::<Value>(body) {
        Ok(parsed) => {
            let error = parsed.get("error").filter(|error| !is_falsy(error));
            let error = error.unwrap_or(&parsed);
            match error {
                Value::String(text) => text.trim().to_owned(),
                other => other
                    .get("message")
                    .and_then(Value::as_str)
                    .filter(|message| !message.is_empty())
                    .or_else(|| {
                        other
                            .get("detail")
                            .and_then(Value::as_str)
                            .filter(|detail| !detail.is_empty())
                    })
                    .map_or_else(String::new, |text| text.trim().to_owned()),
            }
        }
        Err(_) => body.trim().chars().take(240).collect(),
    };

    redact_credentials(&detail, headers)
}

/// What a provider said about an error it put in a successful response.
///
/// Ports the `detail` of the error branch of `llm_call_async`
/// (`src/llm_core.py:2434`).
fn provider_error_detail(error: &Value) -> String {
    if let Some(message) = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
    {
        return message.to_owned();
    }
    if let Some(error_type) = error
        .get("type")
        .and_then(Value::as_str)
        .filter(|error_type| !error_type.is_empty())
    {
        return error_type.to_owned();
    }
    python_str(error)
}

/// The status a provider's in-body error maps to.
///
/// Ports `_provider_stream_error_status` (`src/llm_core.py:3443`).
///
/// A structured numeric status is authoritative; the text heuristics are only
/// a fallback for providers that omit one. An unknown application error is a
/// request failure, not availability evidence, so it keeps the default.
pub(crate) fn provider_error_status(error: &Value, default: u16) -> u16 {
    const SYMBOLIC_RATE_LIMIT_STATUSES: &[&str] =
        &["RATE_LIMITED", "RATE_LIMIT_EXCEEDED", "RESOURCE_EXHAUSTED"];

    let marker = match error {
        Value::Object(fields) => {
            let mut saw_explicit_status = false;
            let mut symbolic_rate_limited = false;

            for key in ["status", "status_code", "http_status", "code"] {
                let Some(value) = fields.get(key) else {
                    continue;
                };
                if value.is_null() {
                    continue;
                }
                if key != "code" {
                    saw_explicit_status = true;
                }
                if key == "status"
                    && let Some(status) = value.as_str()
                    && SYMBOLIC_RATE_LIMIT_STATUSES.contains(&status.trim().to_uppercase().as_str())
                {
                    symbolic_rate_limited = true;
                    continue;
                }
                if let Some(status) = normalize_http_status(value) {
                    return status;
                }
            }

            if symbolic_rate_limited {
                return 429;
            }
            if saw_explicit_status {
                return default;
            }

            ["type", "code", "message"]
                .iter()
                .filter_map(|key| fields.get(*key))
                .map(python_str)
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        }
        other => python_str(other).to_lowercase(),
    };

    classify_error_marker(&marker, default)
}

/// The status a provider's error text implies.
///
/// The marker half of `_provider_stream_error_status` (`src/llm_core.py:3489`).
fn classify_error_marker(marker: &str, default: u16) -> u16 {
    const RATE_LIMIT_MARKERS: &[&str] = &["rate_limit", "rate limit", "too many requests"];
    const NOT_FOUND_MARKERS: &[&str] = &["not_found", "not found", "unknown model"];
    const BAD_REQUEST_MARKERS: &[&str] = &[
        "invalid_request",
        "invalid request",
        "unsupported",
        "malformed",
        "bad request",
    ];
    const AUTH_MARKERS: &[&str] = &[
        "authentication",
        "unauthorized",
        "invalid api key",
        "invalid_api_key",
    ];
    const FORBIDDEN_MARKERS: &[&str] = &["permission", "forbidden"];
    const SERVER_MARKERS: &[&str] = &[
        "api_error",
        "server_error",
        "server error",
        "internal error",
        "temporarily unavailable",
    ];

    if marker.contains("insufficient_quota") || marker.contains("billing") {
        return 402;
    }
    if AUTH_MARKERS.iter().any(|token| marker.contains(token)) {
        return 401;
    }
    if FORBIDDEN_MARKERS.iter().any(|token| marker.contains(token)) {
        return 403;
    }
    if NOT_FOUND_MARKERS.iter().any(|token| marker.contains(token)) {
        return 404;
    }
    if BAD_REQUEST_MARKERS
        .iter()
        .any(|token| marker.contains(token))
    {
        return 400;
    }
    if RATE_LIMIT_MARKERS
        .iter()
        .any(|token| marker.contains(token))
    {
        return 429;
    }
    if marker.contains("overloaded") || marker.contains("over capacity") {
        return 529;
    }
    if marker.contains("timeout") || marker.contains("timed out") {
        return 504;
    }
    if SERVER_MARKERS.iter().any(|token| marker.contains(token)) {
        return 500;
    }
    default
}

/// A three-digit integral HTTP status, if the value is one.
///
/// Ports `_normalize_http_status` (`src/llm_core.py:52`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the float is checked to be integral and inside 100..=599 before the conversion"
)]
fn normalize_http_status(value: &Value) -> Option<u16> {
    match value {
        Value::Number(number) => {
            let status = number.as_u64().or_else(|| {
                number.as_f64().and_then(|value| {
                    if value.fract() == 0.0 && value.is_finite() {
                        Some(value as u64)
                    } else {
                        None
                    }
                })
            })?;
            u16::try_from(status)
                .ok()
                .filter(|status| (100..=599).contains(status))
        }
        Value::String(text) => {
            let text = text.trim();
            if text.len() != 3 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let status: u16 = text.parse().ok()?;
            (100..=599).contains(&status).then_some(status)
        }
        _ => None,
    }
}

/// Removes the credential from a message that came back from the provider.
///
/// A provider can quote the key it was given — in an error message, or in an
/// answer — and the Python's error text carries it straight into the chat
/// (`AGENTS.md` §7: never let secret material into a message).
///
/// Both the whole header value and the token inside a `Bearer` credential are
/// removed, because a provider quotes the token, not the scheme.
///
/// This runs on the answer as well as on the error detail: a cached reply is
/// replayed to whoever asks for it next, so a key that survived into it would
/// outlive the request that produced it. The Python does not do this — it
/// stores the provider's answer verbatim — so it is a deliberate difference.
fn redact_credentials(detail: &str, headers: &BTreeMap<String, String>) -> String {
    let mut redacted = detail.to_owned();
    for (name, value) in headers {
        if !is_credential_header(name) || value.is_empty() {
            continue;
        }
        for secret in credential_values(value) {
            if redacted.contains(secret) {
                redacted = redacted.replace(secret, "<redacted>");
            }
        }
    }
    redacted
}

/// The secrets a credential header carries.
fn credential_values(value: &str) -> Vec<&str> {
    let mut secrets = vec![value];
    if let Some(token) = strip_bearer(value) {
        secrets.push(token);
    }
    secrets
}

/// The token of a `Bearer` credential.
fn strip_bearer(value: &str) -> Option<&str> {
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

/// Whether a header carries the provider's credential.
fn is_credential_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "authorization" || name == "x-api-key"
}

/// The URL without its query string, for a log line.
fn url_without_query(url: &str) -> &str {
    url.split_once('?').map_or(url, |(before, _)| before)
}

#[cfg(test)]
mod tests {
    use {
        super::{
            LlmRequest, LlmResponse, LlmTransport, RequestBody, TransportError, llm_call,
            normalize_chatgpt_subscription_url,
        },
        serde_json::{Value, json},
        std::{collections::BTreeMap, sync::Mutex, time::Duration},
    };

    /// One recorded provider call: URL, headers and the prepared body.
    type RecordedCall = (String, BTreeMap<String, String>, Value);

    /// A transport that records the prepared request and answers with `body`.
    #[derive(Debug)]
    struct RecordingTransport {
        body: String,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl RecordingTransport {
        fn answering(body: &str) -> Self {
            Self {
                body: body.to_owned(),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl LlmTransport for RecordingTransport {
        fn post(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
            request_body: &RequestBody,
            _timeout: Duration,
        ) -> Result<LlmResponse, TransportError> {
            self.calls.lock().expect("record the call").push((
                url.to_owned(),
                headers.clone(),
                request_body.as_value().clone(),
            ));
            Ok(LlmResponse::new(200, self.body.clone()))
        }
    }

    const DELTAS: &str = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"model\":\"gpt-5-codex\"}}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hello\"}\n\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\", there\"}\n\n",
        "data: {\"type\":\"response.completed\"}\n\n",
        "data: [DONE]\n\n",
    );

    /// T4469: the provider accepted by `routes/chat.rs` is the one this call
    /// layer actually speaks. The proof is on the wire: a Responses body with
    /// `stream: true`, and the deltas collected into one string.
    #[test]
    fn chatgpt_subscription_sends_a_responses_body_and_collects_deltas() {
        let transport = RecordingTransport::answering(DELTAS);
        let request = LlmRequest::new(
            "chatgpt-subscription",
            "https://chatgpt.com/backend-api",
            "gpt-5-codex",
            vec![
                json!({"role": "system", "content": "be brief"}),
                json!({"role": "user", "content": "hi"}),
            ],
        );

        let answer = llm_call(&transport, &request).expect("the stream is collected");
        assert_eq!(answer, "Hello, there");

        let calls = transport.calls.lock().expect("read the calls");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://chatgpt.com/backend-api/responses");
        assert_eq!(calls[0].2["stream"], true);
        assert_eq!(calls[0].2["store"], false);
        assert_eq!(calls[0].2["model"], "gpt-5-codex");
        assert!(
            calls[0].2["instructions"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(calls[0].2["input"][0]["content"][0]["type"], "input_text");
        assert!(calls[0].2.get("max_output_tokens").is_none());
        assert_eq!(
            calls[0].1.get("Content-Type").map(String::as_str),
            Some("application/json")
        );
    }

    /// A terminal SSE error is a provider failure, not an empty success: the
    /// route must map the provider's own status onto the response.
    #[test]
    fn chatgpt_subscription_sse_error_is_a_provider_error() {
        let transport = RecordingTransport::answering(concat!(
            "event: error\n",
            "data: {\"status\":429,\"message\":\"rate limited\"}\n\n",
        ));
        let request = LlmRequest::new(
            "chatgpt-subscription",
            "https://chatgpt.com/backend-api",
            "gpt-5-codex",
            vec![json!({"role": "user", "content": "hi"})],
        );

        let error =
            llm_call(&transport, &request).expect_err("a terminal SSE error fails the call");
        assert_eq!(error.status(), 429);
        assert_eq!(
            error.to_string(),
            "the provider answered HTTP 429: rate limited"
        );
    }

    /// The URL normalisation is idempotent, so a base already ending in
    /// `/responses` is not sent to `/responses/responses`.
    #[test]
    fn chatgpt_subscription_url_is_normalised_once() {
        assert_eq!(
            normalize_chatgpt_subscription_url("https://chatgpt.com/backend-api/"),
            "https://chatgpt.com/backend-api/responses"
        );
        assert_eq!(
            normalize_chatgpt_subscription_url("https://chatgpt.com/backend-api/responses"),
            "https://chatgpt.com/backend-api/responses"
        );
    }
}
