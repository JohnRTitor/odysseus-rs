//! The model-endpoint routes.
//!
//! T0313 — the read-only capability surface for a configured endpoint.
//!
//! ## What a "capability" is here
//!
//! The Python source has no capabilities route; what it has is a *capability
//! record* per model (`src/model_capabilities.py`) and a reader per provider
//! (`src/model_capability_readers/`). The Rust port of the LM Studio reader
//! landed in T0305 as [`odysseus_store::model_endpoints_capabilities`], and this
//! route is the HTTP face of it: it asks the store what a model can do, and
//! shapes the answer.
//!
//! The rule the route exists to enforce is ownership. A capability is a
//! property of *an endpoint the caller owns*, and the endpoint list is
//! owner-scoped (`model_endpoints.rs`: `owner = :owner OR owner IS NULL`).
//! Reading somebody else's endpoint must therefore be a **404, not a 403** —
//! a 403 would confirm that the row exists, which is a row-existence oracle
//! (`AGENTS.md` §7).
//!
//! ## The field names
//!
//! The response carries the store's own field names: `model_id`, `family`,
//! `vision`, `tool_use`, `reasoning`, `context_tokens`, `max_context_tokens`.
//! Where the Python has a name for the same thing, it is the same name — the
//! `family` values are `src/model_capabilities.py`'s `FAMILY_CHAT` /
//! `FAMILY_EMBEDDING` / `FAMILY_UNKNOWN`, and `context_tokens` /
//! `max_context_tokens` are the keys of the Python's `limits` mapping
//! (`model_capability_readers/lmstudio.py:53`). The one addition is
//! `vision_source`, which reports *where* the answer came from: the Python
//! distinguishes `SOURCE_PROVIDER_READER` from `SOURCE_HEURISTIC`, and the
//! store keeps that distinction in
//! [`odysseus_store::model_endpoints_capabilities::VisionSupport`]. A UI that
//! wants to show only what the endpoint confirmed needs it.

use {
    axum::{
        Json, Router,
        extract::{Extension, Path, State},
        routing::get,
    },
    serde::Serialize,
    std::{sync::Arc, time::Duration},
};

use odysseus_store::{
    crypto,
    model_endpoints::{Caller, EndpointError, ModelEndpointStore},
    model_endpoints_capabilities::{
        Clock as CapabilityClock, LmStudioProbe, LmStudioTransport, ModelCapability, ModelFamily,
        VisionSupport, model_supports_vision,
    },
};

use crate::{
    AppState,
    error::AppError,
    identity::AuthContext,
    routes::{HttpTransport, Outbound},
};

/// The name of the credential key file, from `DATA_MIGRATION.md` §6.
///
/// `model_endpoints.api_key` is Fernet-encrypted, and `ModelEndpointStore`
/// takes the key it seals with — so a read of an endpoint row needs the key
/// file even though the read itself never decrypts anything.
const CREDENTIAL_KEY_FILE: &str = ".app_key";

/// Mount the model-endpoint routes.
///
/// Returns `Router<AppState>` without calling `with_state`, so the caller can
/// merge it into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/model-endpoints/{id}/capabilities", get(capabilities))
}

/// `GET /api/model-endpoints/{id}/capabilities` — what the endpoint's models can do.
///
/// # Errors
///
/// 401 when the request carries no authenticated identity, 404 when the
/// endpoint does not exist **or** is not the caller's (the two are the same
/// answer on purpose), 503 when the credential key or the probe is unavailable,
/// and 500 for a database failure.
pub async fn capabilities(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(id): Path<String>,
) -> Result<Json<CapabilitiesBody>, AppError> {
    // The owner comes from the *effective* user: a bearer token resolves to the
    // account it was minted for, never to the `"api"` pseudo-user
    // (`AGENTS.md` §7).
    let owner = auth
        .as_ref()
        .and_then(|extension| extension.0.effective_user())
        .ok_or(AppError::Unauthenticated)?
        .to_owned();

    let data_dir = state.store.data_dir()?;
    let transport = Arc::clone(&outbound.transport);
    let clock = Arc::clone(&outbound.clock);

    let body = odysseus_store::blocking::with_conn(
        (*state.store).clone(),
        move |conn| -> Result<CapabilitiesBody, CapabilitiesError> {
            let key = crypto::load_key(data_dir.join(CREDENTIAL_KEY_FILE))
                .map_err(|_| CapabilitiesError::Key)?;
            let store = ModelEndpointStore::new(conn, &key);

            // Owner-scoped. `None` covers "no such row" and "not yours" alike, so
            // the route cannot be used to probe which ids exist. The caller's
            // admin flag is not consulted: `ModelEndpointStore::get` filters on
            // the owner (or a shared row) and never widens for an admin, and
            // this route is not the Python's admin-gated model surface.
            let endpoint = store
                .get(&Caller::user(owner), &id)
                .map_err(CapabilitiesError::from)?
                .ok_or(CapabilitiesError::Missing)?;

            let adapter = LmStudioAdapter {
                transport: transport.as_ref(),
                failure: std::cell::RefCell::new(None),
            };
            let now = FixedClock(clock.now_secs());
            let probe = LmStudioProbe::new(&adapter, &now);

            let models = probe
                .capabilities(&endpoint.base_url)
                .iter()
                .map(|capability| record_for(&probe, &endpoint.base_url, capability))
                .collect();

            // The probe answers "unknown" for a server it could not reach, which
            // is indistinguishable from a server that reported no models. The
            // adapter remembers the transport failure so the route can say so
            // rather than reporting an empty capability list as if it were an
            // answer.
            if adapter.failure.borrow().is_some() {
                return Err(CapabilitiesError::Transport);
            }

            Ok(CapabilitiesBody {
                endpoint_id: endpoint.id.to_string(),
                models,
            })
        },
    )
    .await
    .map_err(to_app_error)?;

    Ok(Json(body))
}

/// The body of `GET /api/model-endpoints/{id}/capabilities`.
#[derive(Debug, Serialize)]
pub struct CapabilitiesBody {
    /// The endpoint the capabilities belong to.
    pub endpoint_id: String,
    /// One record per model the endpoint reports.
    pub models: Vec<ModelCapabilities>,
}

/// What one model can do.
#[derive(Debug, Serialize)]
pub struct ModelCapabilities {
    /// The model id, as the endpoint spells it.
    pub model_id: String,
    /// What the model is for: `chat`, `embedding` or `unknown`.
    pub family: &'static str,
    /// Whether the model accepts image input.
    ///
    /// Always a bool: the endpoint's own answer when it gave one, and the
    /// name-based heuristic otherwise. The heuristic errs toward `true`,
    /// because dropping a user's image is worse than offering one to a
    /// text-only model (`chat_helpers.py:161`).
    pub vision: bool,
    /// Where the vision answer came from: `provider_reader` or `heuristic`.
    pub vision_source: &'static str,
    /// Whether the model supports tool calls.
    ///
    /// `null` when the endpoint did not say — absence of evidence, not a denial.
    pub tool_use: Option<bool>,
    /// Whether the model supports reasoning.
    ///
    /// `null` when the endpoint did not say.
    pub reasoning: Option<bool>,
    /// The context length in tokens, when reported.
    pub context_tokens: Option<u32>,
    /// The maximum context length, when it differs from `context_tokens`.
    pub max_context_tokens: Option<u32>,
}

/// One capability record, resolved against the endpoint.
fn record_for(
    probe: &LmStudioProbe<'_>,
    base_url: &str,
    capability: &ModelCapability,
) -> ModelCapabilities {
    let vision = model_supports_vision(probe, base_url, &capability.model_id);
    ModelCapabilities {
        model_id: capability.model_id.to_string(),
        family: family_name(capability.family),
        vision: vision.answer(),
        vision_source: match vision {
            VisionSupport::Reported(_) => "provider_reader",
            VisionSupport::Inferred(_) => "heuristic",
        },
        tool_use: capability.tool_use,
        reasoning: capability.reasoning,
        context_tokens: capability.context_tokens,
        max_context_tokens: capability.max_context_tokens,
    }
}

/// The wire name of a model family.
///
/// The Python's `FAMILY_*` constants (`src/model_capabilities.py:11-19`), so a
/// client written against the Python's shape reads the same strings.
const fn family_name(family: ModelFamily) -> &'static str {
    match family {
        ModelFamily::Chat => "chat",
        ModelFamily::Embedding => "embedding",
        ModelFamily::Unknown => "unknown",
    }
}

/// Adapts the route's [`HttpTransport`] to the store's LM Studio transport.
struct LmStudioAdapter<'a> {
    /// The transport the route was given.
    transport: &'a dyn HttpTransport,
    /// The last transport failure, if the probe could not reach the server.
    failure: std::cell::RefCell<Option<odysseus_store::model_endpoints::TransportError>>,
}

impl LmStudioTransport for LmStudioAdapter<'_> {
    fn get(
        &self,
        url: &str,
        timeout: Duration,
    ) -> Result<String, odysseus_store::model_endpoints::TransportError> {
        match self.transport.get(url, timeout) {
            Ok(response) => Ok(response.body),
            Err(error) => {
                *self.failure.borrow_mut() = Some(error.clone());
                Err(error)
            }
        }
    }
}

/// A clock pinned to one instant, for the probe's TTL.
///
/// The probe only needs *a* clock; the TTL is meaningless within a single
/// request, because the probe is built per request.
struct FixedClock(u64);

impl CapabilityClock for FixedClock {
    fn now_secs(&self) -> u64 {
        self.0
    }
}

/// Why a capability read failed.
#[derive(Debug, thiserror::Error)]
enum CapabilitiesError {
    /// The database could not be reached.
    #[error(transparent)]
    Store(#[from] odysseus_store::StoreError),
    /// The endpoint store refused the read.
    #[error(transparent)]
    Endpoint(#[from] EndpointError),
    /// The endpoint does not exist, or is not the caller's.
    #[error("endpoint not found")]
    Missing,
    /// The credential key could not be read.
    #[error("the credential key is unavailable")]
    Key,
    /// The model server could not be reached.
    #[error("the capability probe is unavailable")]
    Transport,
}

/// Maps a capability failure onto an HTTP status.
///
/// A 404 for a missing or unowned endpoint — never a 403, which would confirm
/// the row exists (`AGENTS.md` §7).
fn to_app_error(error: CapabilitiesError) -> AppError {
    match error {
        CapabilitiesError::Store(store) => AppError::Store(store),
        CapabilitiesError::Endpoint(EndpointError::NotFound(_)) => {
            AppError::NotFound(String::from("no such model endpoint"))
        }
        CapabilitiesError::Endpoint(EndpointError::Unauthenticated) => AppError::Unauthenticated,
        CapabilitiesError::Endpoint(other) => {
            tracing::error!(error = %other, "model endpoint read failed");
            AppError::Status {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                message: String::from("Internal error"),
            }
        }
        CapabilitiesError::Missing => AppError::NotFound(String::from("no such model endpoint")),
        CapabilitiesError::Key => {
            AppError::Unavailable(String::from("the credential key is unavailable"))
        }
        CapabilitiesError::Transport => {
            AppError::Unavailable(String::from("the capability probe is unavailable"))
        }
    }
}
