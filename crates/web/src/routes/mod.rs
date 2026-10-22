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

pub mod auth;
pub mod model_endpoints;
pub mod oauth;
pub mod sessions;
pub mod system;

use std::{collections::BTreeMap, fmt, sync::Arc, time::Duration};

use {
    axum::{extract::Request, middleware::Next, response::Response},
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
