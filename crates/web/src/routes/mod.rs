//! HTTP route handlers, grouped by domain.
//!
//! Handlers extract, delegate, and shape the response. They contain no business
//! rules (`AGENTS.md` §4): anything that decides *what should happen* belongs in
//! `odysseus-services`, and anything that decides *what a status code means*
//! belongs in [`crate::error`].
//!
//! # The outbound boundary
//!
//! Two route groups need to reach something outside this process: the capability
//! probe reads a model server, and the device flow talks to a provider's OAuth
//! endpoints. Both go through [`HttpTransport`], which is **injected** rather
//! than linked:
//!
//! * `odysseus-web` carries no HTTP client dependency, and adding one is a
//!   `Cargo.lock` change this crate does not make;
//! * a route test must never touch the network (`AGENTS.md` §11), and a
//!   transport that reaches GitHub cannot be tested at all.
//!
//! The transport and the clock travel together as one request extension —
//! [`Outbound`] — so a route declares one dependency and a test substitutes one
//! value. [`inject_defaults`] installs the production default **only** when the
//! request does not already carry one, which is what lets a test drive the
//! production router with a substituted transport.
//!
//! # The provider transport is a second seam
//!
//! The chat route calls a model provider, and that call goes through
//! `odysseus-llm`'s [`LlmTransport`](odysseus_llm::llm_call::LlmTransport) — the
//! same injected-transport shape, in a different crate, for the same reason: a
//! route test must not reach a provider, and the retry policy, the sanitiser and
//! the consolidation have to be testable without a network.
//!
//! It travels as its own extension, [`LlmClient`], rather than inside
//! [`Outbound`], because [`Outbound`] is the *probe* boundary: it carries the
//! unauthenticated `GET`/`POST` pair the capability probe and the OAuth device
//! flow use. The provider call carries a credential and a conversation, and it
//! has a different failure vocabulary.
//!
//! The production value is the real client —
//! [`ReqwestTransport`](odysseus_llm::llm_call::ReqwestTransport) — so the
//! production path is not a stub. It is built **once** per process: it owns a
//! connection pool, and a client per request would throw the pool away every
//! time.

pub mod api_tokens;
pub mod auth;
pub mod chat;
pub mod model_endpoints;
pub mod notes;
pub mod oauth;
pub mod sessions;
pub mod settings;
pub mod system;

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, OnceLock},
    time::Duration,
};

use {
    axum::{extract::Request, middleware::Next, response::Response},
    odysseus_llm::llm_call::{
        LlmResponse, LlmTransport, RequestBody, ReqwestTransport,
        TransportError as LlmTransportError,
    },
    odysseus_store::model_endpoints::{ProbeResponse, TransportError},
};

/// The outbound HTTP surface the routes use.
///
/// **Synchronous on purpose.** The capability probe and the device-flow state
/// machine each run inside one blocking task (`AGENTS.md` §5.1 / D11), and the
/// store's state machine takes a *synchronous* provider callback — so a
/// blocking client is the only kind that can be called from there without
/// blocking the async runtime.
pub trait HttpTransport: Send + Sync + fmt::Debug {
    /// Performs a GET.
    ///
    /// # Errors
    ///
    /// [`TransportError::Timeout`] when the client gave up, and
    /// [`TransportError::Failed`] for anything else.
    fn get(&self, url: &str, timeout: Duration) -> Result<ProbeResponse, TransportError>;

    /// Performs a POST.
    ///
    /// # Errors
    ///
    /// [`TransportError::Timeout`] when the client gave up, and
    /// [`TransportError::Failed`] for anything else.
    fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &PostBody,
        timeout: Duration,
    ) -> Result<ProbeResponse, TransportError>;

    /// Whether this transport can reach anything at all.
    ///
    /// The production default cannot ([`UnavailableTransport`]), and a route
    /// that needs an outbound call has to be able to tell "this server has no
    /// transport" from "the remote server refused" — the first is a 503 on
    /// this side, the second is the caller's problem, and answering both with
    /// the same status would blame the caller for a gap that is ours.
    ///
    /// Defaults to `true`: a transport that exists is assumed to work.
    fn is_available(&self) -> bool {
        true
    }
}

/// The body of an outbound POST.
///
/// A distinct type rather than a `serde_json::Value` alone, because the
/// provider's token exchange is form-encoded (`chatgpt_subscription.py:203`)
/// while its device-code request is JSON (`copilot.py:157`).
pub enum PostBody {
    /// A JSON document.
    Json(serde_json::Value),
    /// A form-encoded body.
    Form(Vec<(String, String)>),
}

impl fmt::Debug for PostBody {
    /// Redacted, always.
    ///
    /// A request body here carries a `device_code` or a `code_verifier` — both
    /// are bearer credentials for the user's provider account — so a `{:?}` in
    /// a log line or a test failure must not be able to print one
    /// (`AGENTS.md` §7: never log secret-bearing types).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(_) => f.write_str("PostBody::Json(<redacted>)"),
            Self::Form(_) => f.write_str("PostBody::Form(<redacted>)"),
        }
    }
}

/// A clock the routes read.
///
/// Injected so that no route test depends on the wall clock (`AGENTS.md` §11).
/// Seconds rather than an instant, because that is all an expiry or a TTL
/// needs.
pub trait RouteClock: Send + Sync + fmt::Debug {
    /// Seconds since an arbitrary but fixed epoch.
    fn now_secs(&self) -> u64;
}

/// The system clock.
///
/// The production [`RouteClock`]. Reads the wall clock, which is why a test
/// substitutes its own.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl RouteClock for SystemClock {
    fn now_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

/// The transport installed when a request carries none.
///
/// **Every call fails.** `odysseus-web` has no HTTP client yet, and a route
/// that pretended to have reached a provider would be a stub presented as
/// working (`AGENTS.md` N2). The failure is a reported one — the route answers
/// 503 and says the transport is unavailable — rather than a fabricated
/// success.
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableTransport;

impl HttpTransport for UnavailableTransport {
    fn get(&self, _url: &str, _timeout: Duration) -> Result<ProbeResponse, TransportError> {
        Err(TransportError::Failed(String::from(
            "no HTTP transport is configured",
        )))
    }

    fn post(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
        _body: &PostBody,
        _timeout: Duration,
    ) -> Result<ProbeResponse, TransportError> {
        Err(TransportError::Failed(String::from(
            "no HTTP transport is configured",
        )))
    }

    fn is_available(&self) -> bool {
        false
    }
}

/// The outbound capabilities a route needs.
///
/// One extension rather than two, so a route declares a single dependency and
/// a test substitutes a single value.
#[derive(Clone)]
pub struct Outbound {
    /// The HTTP transport.
    pub transport: Arc<dyn HttpTransport>,
    /// The clock.
    pub clock: Arc<dyn RouteClock>,
}

impl Outbound {
    /// The production defaults: no transport, and the system clock.
    #[must_use]
    pub fn production() -> Self {
        Self {
            transport: Arc::new(UnavailableTransport),
            clock: Arc::new(SystemClock),
        }
    }
}

impl fmt::Debug for Outbound {
    /// Deliberately shallow: the transport may hold connection state, and this
    /// value is printed in a test failure.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Outbound")
            .field("transport", &self.transport)
            .field("clock", &self.clock)
            .finish()
    }
}

/// Installs the production [`Outbound`] when the request carries none.
///
/// A test substitutes the transport and the clock by inserting an [`Outbound`]
/// into the request's extensions before it reaches the router, so the test
/// drives the *production* router rather than a parallel one.
pub async fn inject_defaults(mut request: Request, next: Next) -> Response {
    if request.extensions().get::<Outbound>().is_none() {
        request.extensions_mut().insert(Outbound::production());
    }
    next.run(request).await
}

// ---------------------------------------------------------------------------
// The provider transport
// ---------------------------------------------------------------------------

/// The transport a request's model-provider call goes through.
///
/// Injected per request, beside [`Outbound`], for the same reason: a route test
/// must never reach a provider (`AGENTS.md` §11). The production value is the
/// real client, [`ReqwestTransport`]; a test substitutes a fake that answers
/// in-process.
///
/// It is a **separate extension** rather than another field on [`Outbound`]
/// because the two boundaries are different: [`Outbound`] carries the
/// unauthenticated probe requests the capability check and the OAuth device flow
/// make, and this one carries a credential and the user's conversation.
#[derive(Clone, Debug)]
pub struct LlmClient(pub Arc<dyn LlmTransport>);

/// Mints a UUID v4 for a persisted message id.
///
/// Kept here rather than in `odysseus-store` because the id is generated by the
/// route that writes the assistant's reply, and the store takes the id as an
/// argument (`NewMessage::id`). Fails closed when there is no entropy: a fixed
/// or timestamp-derived id would collide on two replies in the same second,
/// and a collision would silently overwrite one of them.
///
/// # Errors
///
/// Returns an error if the platform cannot supply 16 random bytes.
pub fn new_uuid() -> std::result::Result<String, crate::error::AppError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| {
        crate::error::AppError::Unavailable(String::from("no entropy for message id"))
    })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // RFC 4122 variant
    Ok(format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    ))
}

/// The transport installed when the process could not build a provider client.
///
/// **Every call fails**, and it fails as a *connect* failure — which the call
/// layer reports as **HTTP 503**, "the provider could not be reached" — because
/// the problem is on this side of the wire: there is no client to reach a
/// provider with. A transport that fabricated a success would be a stub
/// presented as working (`AGENTS.md` N2).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableProviderTransport;

impl LlmTransport for UnavailableProviderTransport {
    fn post(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
        _body: &RequestBody,
        _timeout: Duration,
    ) -> Result<LlmResponse, LlmTransportError> {
        Err(LlmTransportError::Connect)
    }
}

/// The provider transport this process uses.
///
/// Built **once**: `reqwest`'s blocking client owns a connection pool, and a
/// client per request would throw that pool away every time — which is exactly
/// the "a new HTTP client per call" behaviour the Python has and this port
/// does not (`src/llm_core.py:510` keeps one process-wide client).
///
/// A client that cannot be built — a TLS backend that will not initialise, a
/// system resolver that will not load — is a start-up problem, not a transient
/// one. It is reported once, here, and every call then fails with a 503 rather
/// than pretending to have reached a provider.
fn provider_transport() -> Arc<dyn LlmTransport> {
    static TRANSPORT: OnceLock<Arc<dyn LlmTransport>> = OnceLock::new();
    TRANSPORT
        .get_or_init(|| {
            // `reqwest::blocking` builds and owns a tokio runtime. Constructing one
            // from inside an async context panics ("Cannot drop a runtime in a
            // context where blocking is not allowed"), and this function is first
            // called by an async middleware. Build it on a plain OS thread, which
            // has no runtime, and move the finished client back through the join
            // handle. The client then lives in the `OnceLock` for the process, so
            // it is never dropped in an async context either.
            std::thread::spawn(|| match ReqwestTransport::new() {
                Ok(transport) => Arc::new(transport) as Arc<dyn LlmTransport>,
                Err(error) => {
                    tracing::error!(
                        error = %error,
                        "the provider transport could not be built; provider calls will fail"
                    );
                    Arc::new(UnavailableProviderTransport)
                }
            })
            .join()
            .map_or_else(
                |_| {
                    tracing::error!("the provider transport builder thread panicked");
                    Arc::new(UnavailableProviderTransport) as Arc<dyn LlmTransport>
                },
                |transport| transport,
            )
        })
        .clone()
}

/// Installs the production [`LlmClient`] when the request carries none.
///
/// A test substitutes the transport by inserting an [`LlmClient`] into the
/// request's extensions before it reaches the router, so the test drives the
/// *production* router with a fake provider and no network.
pub async fn inject_provider_transport(mut request: Request, next: Next) -> Response {
    if request.extensions().get::<LlmClient>().is_none() {
        request
            .extensions_mut()
            .insert(LlmClient(provider_transport()));
    }
    next.run(request).await
}

// Session-list Leptos server functions are implemented in `server_fns/sessions.rs`
// and mounted by `server_fns::routes()`. Re-exported here so the router
// assembly crate can merge them with the other route groups in one place.
pub use crate::server_fns::routes as session_server_fn_routes;
