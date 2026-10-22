//! The provider OAuth device-flow routes.
//!
//! T0316 — the HTTP surface of the device flow, and the reason the flow exists:
//! **the `device_code` never reaches the browser**.
//!
//! ## The three routes
//!
//! The Python source builds one router per provider from a shared factory
//! (`routes/device_flow.py:135`), and every provider gets the same three
//! routes:
//!
//! | Route | What it does |
//! |---|---|
//! | `POST …/device/start` | asks the provider for a device code, stores it, and answers with the *user* code |
//! | `POST …/device/poll` | asks the provider whether the user has authorised yet |
//! | `POST …/device/cancel` | forgets the flow |
//!
//! The Rust port keeps that shape and adds the third provider the store knows
//! about: GitHub Copilot on a **public** host and on a **GitHub Enterprise**
//! deployment are separate providers with separate hosts, separate API bases
//! and separate allow-listed client ids, so an admin connecting an Enterprise
//! account must not be served by the public one
//! (`odysseus_store::oauth_device_flow::DeviceFlowProvider`).
//!
//! ## Why the `device_code` cannot leak
//!
//! A `device_code` is a bearer credential for the user's provider account:
//! anyone holding it can complete the device flow and obtain a token. The
//! Python states the rule at `copilot_routes.py:13-14` — *"The secret
//! `device_code` is kept server-side, never sent to the browser"* — and this
//! port makes it **structural** rather than a matter of remembering:
//!
//! * the browser-facing start reply is
//!   [`odysseus_store::oauth_device_flow::BrowserDeviceStart`], which has no
//!   field that can hold a credential, and the value that would fill one is an
//!   `OAuthSecret` that is not `Serialize`;
//! * the credential lives in the pending-flow row, keyed by `poll_id`, and the
//!   poll route looks it up rather than receiving it;
//! * a provider error is reduced to a fixed vocabulary
//!   ([`odysseus_store::oauth_device_flow::PollFailure`]) before it leaves
//!   this module, because providers embed the code in some error strings;
//! * the only thing this module ever writes to a log is the *kind* of failure,
//!   never the payload.
//!
//! `crates/web/tests/device_flow_secrecy.rs` drives the real router and proves
//! it end to end.
//!
//! ## The provider call is injected
//!
//! The provider calls go through [`crate::routes::HttpTransport`], which is
//! injected rather than linked: `odysseus-web` carries no HTTP client
//! dependency, and a route test must never touch the network
//! (`AGENTS.md` §11). The provider protocol itself — the URLs, the request
//! bodies and the response parsing — is the **store's**
//! (`odysseus_store::copilot`, `odysseus_store::chatgpt_subscription`), so
//! this module only performs the request and shapes the answer.

use {
    axum::{
        Json, Router,
        extract::{Extension, Form, State},
        routing::post,
    },
    serde::Deserialize,
    std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration},
};

use odysseus_store::{
    Store, chatgpt_subscription, copilot,
    model_endpoints::{Caller, EndpointPatch, ModelEndpointStore, NewEndpoint},
    oauth_device_flow::{
        BrowserDeviceStart, BrowserPollResult, Clock as FlowClock, DeviceFlow, DeviceFlowError,
        DeviceFlowProvider, DeviceFlowStore, PendingDeviceFlow, PollFailure, PollOutcome,
        ProviderCallError, ProvisionError,
    },
    oauth_secret::OAuthSecret,
};

use crate::{
    AppState,
    error::AppError,
    identity::{AuthContext, BypassConfig},
    routes::{HttpTransport, Outbound, PostBody},
};

/// How long a provider call may take.
///
/// The Python's default (`copilot_routes.py:107`, `chatgpt_subscription.py:168`
/// — both 15 s). It is a *bound*, not a sleep: the transport gives up.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(15);

/// The `ChatGPT` device-auth user-code endpoint (`chatgpt_subscription.py:170`).
const CHATGPT_DEVICE_AUTH_PATH: &str = "/api/accounts/deviceauth/usercode";

/// The `ChatGPT` device-auth token endpoint (`chatgpt_subscription.py:186`).
const CHATGPT_DEVICE_TOKEN_PATH: &str = "/api/accounts/deviceauth/token";

/// The name the provisioned Copilot endpoint is given (`copilot_routes.py:72`).
const COPILOT_ENDPOINT_NAME: &str = "GitHub Copilot";

/// The credential key file, from `DATA_MIGRATION.md` §6.
const CREDENTIAL_KEY_FILE: &str = ".app_key";

/// The bypass configuration the device-flow admin gate runs with.
///
/// No bypass at all. The gate refuses an unconfigured install before it
/// reaches a handler (`middleware/auth.rs`, step 5), so "configured" is true
/// here, and neither the loopback bypass nor a disabled install grants
/// administrator authority.
const STRICT: BypassConfig = BypassConfig {
    auth_disabled: false,
    localhost_bypass: false,
    is_configured: true,
};

/// Mount the device-flow routes.
///
/// Returns `Router<AppState>` without calling `with_state`, so the caller can
/// merge it into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new()
        .nest(
            "/api/copilot",
            provider_routes(DeviceFlowProvider::CopilotPublic),
        )
        .nest(
            "/api/copilot-enterprise",
            provider_routes(DeviceFlowProvider::CopilotEnterprise),
        )
        .nest(
            "/api/chatgpt-subscription",
            provider_routes(DeviceFlowProvider::ChatGptSubscription),
        )
}

/// The three routes of one provider.
///
/// The provider travels as a request extension, inserted by the layer below, so
/// one handler serves all three providers instead of nine near-identical ones.
fn provider_routes(provider: DeviceFlowProvider) -> Router<AppState> {
    Router::new()
        .route("/device/start", post(start))
        .route("/device/poll", post(poll))
        .route("/device/cancel", post(cancel))
        .layer(Extension(provider))
}

/// The start request's form fields.
///
/// Form-encoded, like the Python's `await request.form()`
/// (`device_flow.py:150`).
#[derive(Debug, Default, Deserialize)]
pub struct StartForm {
    /// The GitHub Enterprise host.
    ///
    /// Only meaningful for the enterprise provider; the public route refuses
    /// it rather than silently starting a public flow for an Enterprise
    /// account.
    #[serde(default)]
    pub enterprise_url: Option<String>,
}

/// The poll and cancel request's form fields.
#[derive(Debug, Deserialize)]
pub struct PollForm {
    /// The handle the browser polls with.
    pub poll_id: String,
}

/// `POST …/device/start` — begin a device flow.
///
/// # Errors
///
/// 400 when the form names an Enterprise host on a route that cannot serve it,
/// 401 when the request carries no authenticated identity, 403 when the caller
/// is not an administrator, 502 when the provider would not start a flow, and
/// 500 for a database failure.
pub async fn start(
    State(state): State<AppState>,
    Extension(provider): Extension<DeviceFlowProvider>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Form(form): Form<StartForm>,
) -> Result<Json<BrowserDeviceStart>, AppError> {
    let owner = require_admin(auth.as_ref(), &state)?.to_owned();

    let enterprise = form
        .enterprise_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToOwned::to_owned);
    // The public route must not quietly serve an Enterprise account: the two
    // have different hosts, different API bases and different client ids, and
    // the store keeps them apart for exactly that reason.
    if enterprise.is_some() && provider != DeviceFlowProvider::CopilotEnterprise {
        return Err(AppError::BadRequest(String::from(
            "this provider does not accept an enterprise_url",
        )));
    }
    if provider == DeviceFlowProvider::CopilotEnterprise && enterprise.is_none() {
        return Err(AppError::BadRequest(String::from(
            "enterprise_url is required for the enterprise provider",
        )));
    }

    let transport = Arc::clone(&outbound.transport);
    let clock = Arc::clone(&outbound.clock);
    let store = (*state.store).clone();

    let browser = odysseus_store::blocking::with_conn(
        store,
        move |conn| -> Result<BrowserDeviceStart, DeviceError> {
            let started = start_provider(transport.as_ref(), provider, enterprise.as_deref())?;
            let interval = started.interval;
            let expires_in = started.expires_in;
            let payload = pending_payload(provider, started, &owner, enterprise.as_deref());
            let now = FixedClock(clock.now_secs());
            let flows = DeviceFlowStore::new(conn, &now);
            Ok(DeviceFlow::new(&flows).start(provider, &payload, interval, expires_in)?)
        },
    )
    .await
    .map_err(to_app_error)?;

    Ok(Json(browser))
}

/// `POST …/device/poll` — ask the provider whether the user has authorised.
///
/// # Errors
///
/// 401 when the request carries no authenticated identity, 403 when the caller
/// is not an administrator, 404 when the `poll_id` is unknown or expired, and
/// 500 for a database failure.
pub async fn poll(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Form(form): Form<PollForm>,
) -> Result<Json<BrowserPollResult>, AppError> {
    let owner = require_admin(auth.as_ref(), &state)?.to_owned();

    let transport = Arc::clone(&outbound.transport);
    let clock = Arc::clone(&outbound.clock);
    let poll_id = form.poll_id;
    let store = (*state.store).clone();
    let data_dir = state.store.data_dir()?;

    let provision_store = store.clone();
    let result = odysseus_store::blocking::with_conn(
        store,
        move |conn| -> Result<BrowserPollResult, DeviceError> {
            let now = FixedClock(clock.now_secs());
            let flows = DeviceFlowStore::new(conn, &now);
            // The provider is stored with the flow, so a poll cannot be answered
            // by the wrong provider's endpoint.
            let stored = flows.provider_of(&poll_id)?;
            // The endpoint belongs to whoever *started* the flow, not to whoever
            // polls it (`copilot_routes.py:127` records the owner at start
            // time). The caller's own name is the fallback for a flow that
            // carries no owner.
            let recorded = flows
                .get(&poll_id)?
                .and_then(|pending| pending.owner.map(|owner| owner.to_string()))
                .unwrap_or_else(|| owner.clone());
            let flow = DeviceFlow::new(&flows);
            Ok(flow.poll(
                &poll_id,
                |pending| poll_provider(transport.as_ref(), stored, pending),
                |outcome| provision(&provision_store, &data_dir, stored, outcome, &recorded),
            )?)
        },
    )
    .await
    .map_err(to_app_error)?;

    Ok(Json(result))
}

/// `POST …/device/cancel` — forget the flow.
///
/// # Errors
///
/// 401 when the request carries no authenticated identity, 403 when the caller
/// is not an administrator, and 500 for a database failure.
pub async fn cancel(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Form(form): Form<PollForm>,
) -> Result<Json<BrowserPollResult>, AppError> {
    let _ = require_admin(auth.as_ref(), &state)?;

    let poll_id = form.poll_id;
    let store = (*state.store).clone();
    let result = odysseus_store::blocking::with_conn(
        store,
        move |conn| -> Result<BrowserPollResult, DeviceError> {
            let now = FixedClock(0);
            let flows = DeviceFlowStore::new(conn, &now);
            Ok(DeviceFlow::new(&flows).cancel(&poll_id)?)
        },
    )
    .await
    .map_err(to_app_error)?;

    Ok(Json(result))
}

/// The admin gate the Python's device-flow routes apply.
///
/// `core/middleware.py:57` — `require_admin`. **No bypass**: the Python's
/// version lets the in-process internal-tool token through and lets an
/// install with auth switched off through, and this one lets neither, because
/// the Rust auth gate has already admitted the request and `odysseus-web` has
/// no notion of a disabled install.
///
/// # Errors
///
/// 401 when there is no authenticated identity, and 403 when the caller is not
/// an administrator — including a bearer token, which never inherits the
/// owner's authority (`AGENTS.md` §7).
fn require_admin<'a>(
    auth: Option<&'a Extension<AuthContext>>,
    state: &AppState,
) -> Result<&'a str, AppError> {
    let context = auth
        .map(|extension| &extension.0)
        .ok_or(AppError::Unauthenticated)?;
    context.require_admin(&state.auth, STRICT, false)
}

/// What the provider returned when a flow started.
///
/// Holds the credential in an [`OAuthSecret`], so it cannot be serialised and
/// cannot be printed.
#[derive(Debug)]
struct ProviderStart {
    /// The provider's credential: a GitHub `device_code`, or a `ChatGPT`
    /// `device_auth_id`.
    credential: OAuthSecret,
    /// The code the user types at the provider.
    user_code: Option<Box<str>>,
    /// Where the user enters it.
    verification_uri: Option<Box<str>>,
    /// A pre-filled variant, when the provider sends one.
    ///
    /// GitHub's form embeds the *user* code, so it is safe to hand the browser
    /// (`copilot_routes.py:119-122`).
    verification_uri_complete: Option<Box<str>>,
    /// Seconds the provider wants between polls.
    interval: Option<u32>,
    /// Seconds until the flow expires.
    expires_in: Option<u32>,
}

/// Asks the provider for a device code.
///
/// # Errors
///
/// [`ProviderCallError`] when the provider would not answer, or answered with
/// something unusable. The error carries no detail on purpose: the upstream
/// body may quote the credential.
fn start_provider(
    transport: &dyn HttpTransport,
    provider: DeviceFlowProvider,
    enterprise_url: Option<&str>,
) -> Result<ProviderStart, ProviderCallError> {
    match provider {
        DeviceFlowProvider::CopilotPublic | DeviceFlowProvider::CopilotEnterprise => {
            let host = copilot_host(provider, enterprise_url)?;
            let response = transport
                .post(
                    &copilot::device_code_url(&host),
                    &copilot::oauth_post_headers(),
                    &PostBody::Json(copilot::device_code_request_body()),
                    PROVIDER_TIMEOUT,
                )
                .map_err(|_| ProviderCallError)?;
            let body = parse_json(&response.body)?;
            let parsed =
                copilot::parse_device_code_response(&body).map_err(|_| ProviderCallError)?;
            Ok(ProviderStart {
                credential: OAuthSecret::new(parsed.device_code),
                user_code: parsed.user_code.map(Into::into),
                verification_uri: parsed.verification_uri.map(Into::into),
                verification_uri_complete: parsed.verification_uri_complete.map(Into::into),
                interval: parsed.interval,
                expires_in: parsed.expires_in,
            })
        }
        DeviceFlowProvider::ChatGptSubscription => {
            let url = format!(
                "{}{CHATGPT_DEVICE_AUTH_PATH}",
                chatgpt_subscription::CHATGPT_OAUTH_ISSUER
            );
            let body = serde_json::json!({
                "client_id": chatgpt_subscription::CHATGPT_OAUTH_CLIENT_ID,
            });
            let response = transport
                .post(
                    &url,
                    &json_headers(),
                    &PostBody::Json(body),
                    PROVIDER_TIMEOUT,
                )
                .map_err(|_| ProviderCallError)?;
            let parsed_body = parse_json(&response.body)?;
            let parsed = chatgpt_subscription::parse_device_auth_start(&parsed_body)
                .map_err(|_| ProviderCallError)?;
            Ok(ProviderStart {
                credential: OAuthSecret::new(parsed.device_auth_id),
                user_code: Some(parsed.user_code.into()),
                verification_uri: Some(parsed.verification_uri.into()),
                verification_uri_complete: None,
                interval: Some(parsed.interval),
                expires_in: Some(parsed.expires_in),
            })
        }
    }
}

/// Asks the provider whether the user has authorised.
///
/// # Errors
///
/// [`ProviderCallError`] when the provider would not answer. The store turns
/// that into a `pending` rather than a failure, so a transient outage does not
/// force the user to restart the flow (`device_flow.py:169-172`).
fn poll_provider(
    transport: &dyn HttpTransport,
    provider: DeviceFlowProvider,
    pending: &PendingDeviceFlow,
) -> Result<PollOutcome, ProviderCallError> {
    match provider {
        DeviceFlowProvider::CopilotPublic | DeviceFlowProvider::CopilotEnterprise => {
            let host = pending.host.as_deref().ok_or(ProviderCallError)?;
            let body = copilot::access_token_request_body(pending.credential.expose());
            let response = transport
                .post(
                    &copilot::access_token_url(host),
                    &copilot::oauth_post_headers(),
                    &PostBody::Json(body),
                    PROVIDER_TIMEOUT,
                )
                .map_err(|_| ProviderCallError)?;
            let parsed_body = parse_json(&response.body)?;
            Ok(match copilot::parse_access_token_response(&parsed_body) {
                copilot::AccessTokenPoll::Authorized { token, .. } => PollOutcome::Authorized {
                    credential: OAuthSecret::new(token),
                    refresh_credential: None,
                    base_url: copilot::enterprise_base(pending.enterprise_url.as_deref())
                        .into_boxed_str(),
                },
                copilot::AccessTokenPoll::Pending => PollOutcome::pending(),
                copilot::AccessTokenPoll::SlowDown { interval } => PollOutcome::SlowDown {
                    interval,
                    detail: None,
                },
                copilot::AccessTokenPoll::Error { error, .. } => PollOutcome::Failed {
                    reason: PollFailure::from_provider_error(&error),
                },
            })
        }
        DeviceFlowProvider::ChatGptSubscription => {
            let user_code = pending.user_code.as_deref().ok_or(ProviderCallError)?;
            let url = format!(
                "{}{CHATGPT_DEVICE_TOKEN_PATH}",
                chatgpt_subscription::CHATGPT_OAUTH_ISSUER
            );
            let body = serde_json::json!({
                "device_auth_id": pending.credential.expose(),
                "user_code": user_code,
            });
            let response = transport
                .post(
                    &url,
                    &json_headers(),
                    &PostBody::Json(body),
                    PROVIDER_TIMEOUT,
                )
                .map_err(|_| ProviderCallError)?;
            let parsed_body = parse_json(&response.body)?;
            match chatgpt_subscription::parse_device_auth_poll(response.status, &parsed_body) {
                chatgpt_subscription::DeviceAuthPoll::Pending => Ok(PollOutcome::pending()),
                chatgpt_subscription::DeviceAuthPoll::Authorized {
                    authorization_code,
                    code_verifier,
                } => {
                    let form = chatgpt_subscription::authorization_code_body(
                        authorization_code.expose(),
                        code_verifier.expose(),
                    );
                    let token_response = transport
                        .post(
                            chatgpt_subscription::CHATGPT_OAUTH_TOKEN_URL,
                            &form_headers(),
                            &PostBody::Form(form),
                            PROVIDER_TIMEOUT,
                        )
                        .map_err(|_| ProviderCallError)?;
                    let token_body = parse_json(&token_response.body)?;
                    let pair = chatgpt_subscription::parse_token_pair(&token_body)
                        .map_err(|_| ProviderCallError)?;
                    Ok(PollOutcome::Authorized {
                        credential: pair.access_token,
                        refresh_credential: pair.refresh_token,
                        base_url: chatgpt_subscription::DEFAULT_CHATGPT_SUBSCRIPTION_BASE_URL
                            .into(),
                    })
                }
            }
        }
    }
}

/// Turns an authorised credential into a configured endpoint.
///
/// # Errors
///
/// [`ProvisionError`] when the endpoint could not be written. The reason is
/// logged, never returned: this runs on a path that holds the token.
fn provision(
    store: &Store,
    data_dir: &Path,
    provider: DeviceFlowProvider,
    outcome: &PollOutcome,
    owner: &str,
) -> Result<Box<str>, ProvisionError> {
    let PollOutcome::Authorized {
        credential,
        base_url,
        ..
    } = outcome
    else {
        return Err(ProvisionError);
    };

    match provider {
        DeviceFlowProvider::CopilotPublic | DeviceFlowProvider::CopilotEnterprise => {
            let key = odysseus_store::crypto::load_key(data_dir.join(CREDENTIAL_KEY_FILE))
                .map_err(|_| ProvisionError)?;
            let conn = store.connect().map_err(|_| ProvisionError)?;
            let endpoints = ModelEndpointStore::new(&conn, &key);
            let caller = Caller::user(owner);

            // The Python finds the endpoint by base URL and updates it
            // (`copilot_routes.py:66-71`). A *shared* endpoint is not writable
            // through a per-user path — the store refuses that deliberately — so
            // a shared row is left alone and an owned one is created instead.
            let existing = endpoints
                .list(&caller)
                .map_err(|_| ProvisionError)?
                .into_iter()
                .find(|endpoint| {
                    endpoint.base_url.as_ref() == base_url.as_ref()
                        && endpoint.owner.as_deref() == Some(owner)
                });

            let Some(endpoint) = existing else {
                let new = NewEndpoint {
                    name: COPILOT_ENDPOINT_NAME.to_owned(),
                    base_url: base_url.to_string(),
                    api_key: Some(credential.expose().to_owned()),
                    is_enabled: Some(true),
                    model_type: Some(String::from("llm")),
                    supports_tools: Some(true),
                    ..NewEndpoint::default()
                };
                let created = endpoints
                    .create(&caller, &new)
                    .map_err(|_| ProvisionError)?;
                return Ok(created.id);
            };

            let patch = EndpointPatch {
                api_key: Some(Some(credential.expose().to_owned())),
                is_enabled: Some(true),
                // The Python derives this from the provider's model list and
                // defaults to true when that list is empty
                // (`copilot_routes.py:57-58`). The model list is not fetched
                // here — the discovery route owns that — so the default is the
                // one the Python uses for an empty list.
                supports_tools: Some(Some(true)),
                ..EndpointPatch::default()
            };
            endpoints
                .update(&caller, &endpoint.id, &patch)
                .map_err(|_| ProvisionError)?;
            Ok(endpoint.id)
        }
        DeviceFlowProvider::ChatGptSubscription => {
            // The Python stores the ChatGPT credential in a
            // `provider_auth_sessions` row and points the endpoint at it
            // (`chatgpt_subscription_routes.py:53-89`). `odysseus-store` has no
            // API for that table yet, and the refresh token has nowhere else to
            // live — so this fails closed rather than storing a credential the
            // app could not later refresh.
            tracing::error!(
                provider = provider.as_str(),
                "the ChatGPT device flow cannot be provisioned: no provider_auth_sessions API"
            );
            Err(ProvisionError)
        }
    }
}

/// Builds the pending payload the store keeps for a flow.
///
/// The credential goes in; nothing else does.
fn pending_payload(
    provider: DeviceFlowProvider,
    started: ProviderStart,
    owner: &str,
    enterprise_url: Option<&str>,
) -> PendingDeviceFlow {
    let mut payload = PendingDeviceFlow::new(started.credential).with_owner(owner);
    payload = match provider {
        DeviceFlowProvider::CopilotPublic => payload.with_host(copilot::GITHUB_HOST),
        DeviceFlowProvider::CopilotEnterprise => {
            match enterprise_url.map(copilot::normalize_domain) {
                Some(host) if !host.is_empty() => payload.with_host(host),
                _ => payload,
            }
        }
        DeviceFlowProvider::ChatGptSubscription => payload,
    };
    if let Some(url) = enterprise_url {
        payload = payload.with_enterprise_url(url);
    }
    if let Some(code) = started.user_code {
        payload = payload.with_user_code(code);
    }
    if let Some(uri) = started.verification_uri {
        payload = payload.with_verification_uri(uri);
    }
    if let Some(uri) = started.verification_uri_complete {
        payload = payload.with_verification_uri_complete(uri);
    }
    payload
}

/// The GitHub host a Copilot flow runs against.
fn copilot_host(
    provider: DeviceFlowProvider,
    enterprise_url: Option<&str>,
) -> Result<String, ProviderCallError> {
    match provider {
        DeviceFlowProvider::CopilotPublic => Ok(copilot::GITHUB_HOST.to_owned()),
        DeviceFlowProvider::CopilotEnterprise => enterprise_url
            .map(copilot::normalize_domain)
            .filter(|host| !host.is_empty())
            .ok_or(ProviderCallError),
        DeviceFlowProvider::ChatGptSubscription => Err(ProviderCallError),
    }
}

/// Parses a provider response body as JSON.
///
/// # Errors
///
/// [`ProviderCallError`] when the body is not JSON.
fn parse_json(body: &str) -> Result<serde_json::Value, ProviderCallError> {
    serde_json::from_str(body).map_err(|_| ProviderCallError)
}

/// The headers for a JSON POST.
fn json_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
    ])
}

/// The headers for a form-encoded POST.
fn form_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Accept".to_owned(), "application/json".to_owned()),
        (
            "Content-Type".to_owned(),
            "application/x-www-form-urlencoded".to_owned(),
        ),
    ])
}

/// A clock pinned to one instant, for the flow's expiry and throttle.
struct FixedClock(u64);

impl FlowClock for FixedClock {
    fn now_secs(&self) -> u64 {
        self.0
    }
}

/// Why a device-flow route failed.
#[derive(Debug, thiserror::Error)]
enum DeviceError {
    /// The database could not be reached.
    #[error(transparent)]
    Store(#[from] odysseus_store::StoreError),
    /// The flow store refused the operation.
    #[error(transparent)]
    Flow(#[from] DeviceFlowError),
    /// The provider would not start or answer a flow.
    #[error("the provider did not answer")]
    Provider(#[from] ProviderCallError),
    /// The endpoint could not be provisioned.
    #[error("the endpoint could not be provisioned")]
    Provision(#[from] ProvisionError),
}

/// Maps a device-flow failure onto an HTTP status.
///
/// A 404 for an unknown or expired `poll_id` — the Python's message verbatim
/// (`device_flow.py:164`) — and never a 403: the two cases are deliberately
/// indistinguishable, so a poll cannot be used to probe which ids were once
/// real.
fn to_app_error(error: DeviceError) -> AppError {
    match error {
        DeviceError::Store(store) => AppError::Store(store),
        DeviceError::Flow(DeviceFlowError::NotFound) => {
            AppError::NotFound(String::from("Unknown or expired login session"))
        }
        DeviceError::Flow(flow) => {
            tracing::error!(error = %flow, "device-flow operation failed");
            AppError::Status {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                message: String::from("Internal error"),
            }
        }
        DeviceError::Provider(_) => AppError::Status {
            status: axum::http::StatusCode::BAD_GATEWAY,
            message: String::from("the provider did not answer"),
        },
        DeviceError::Provision(_) => AppError::Status {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message: String::from("the endpoint could not be provisioned"),
        },
    }
}
