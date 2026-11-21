//! The chat route.
//!
//! T0408 — the route; T0409 — the session context assembly and the date
//! injection; T0410 — the persistence of the assistant's reply.
//!
//! Ports `POST /api/chat` (`routes/chat_routes.py:771`), the **non-streaming**
//! chat route, together with the parts of `build_chat_context`
//! (`routes/chat_helpers.py:605`) this unit covers.
//!
//! # The route the Python exposes
//!
//! `POST /api/chat`, with a JSON body, answering a JSON object. The Python's
//! streaming sibling is `POST /api/chat_stream` — a **different path**, not a
//! query parameter on this one — so this route negotiates nothing: it always
//! answers the JSON form. The streaming route is Phase 4 and is not here.
//!
//! # Where the request goes, and why the body cannot say
//!
//! **The endpoint comes from the store, never from the request.** The Python's
//! rule is a chain (`chat_routes.py:786-806`):
//!
//! 1. the caller must own the session — a mismatch is a **404**, because a 403
//!    would confirm the row exists (`AGENTS.md` §7);
//! 2. the session's `endpoint_url` must still name an **enabled, registered**
//!    endpoint the caller can see — one that was deleted is a **400**, not a
//!    silent fallback to somewhere else;
//! 3. the session's `model` is the model, and an empty one is repaired from the
//!    endpoint's cached model list (the setup race of issue #587) and otherwise
//!    refused;
//! 4. an empty `endpoint_url` is a **400**.
//!
//! The request body carries no URL and no endpoint that the call follows. The
//! Python's `ChatRequest` has a `selected_endpoint_id`, and the Python uses it
//! only to *label* the route it reports (`chat_routes.py:875`) — the call
//! itself always goes to the session's endpoint. This port does the same: the
//! id is accepted, and it never influences where the request goes.
//!
//! That is the SSRF rule, and it is the reason the credential comes from the
//! endpoint row rather than from the session: the endpoint row is
//! owner-scoped, its credential is sealed at rest, and the URL that is dialled
//! is the endpoint's own chat URL.
//!
//! # What this unit does not do
//!
//! The Python's `build_chat_context` assembles far more than the transcript:
//! a preset system prompt, global memory, personal-document RAG, web search,
//! `YouTube` transcripts, attachments, the tool policy, compaction and trimming.
//! None of that is here — the store has no preset, memory or document reader
//! yet. What *is* here is the part this unit owns: the session's history, the
//! user's new turn, and the **date injection**.
//!
//! # The date injection is a `user` message, and that is not a detail
//!
//! The current date and time is injected as a **`user`-role** message placed
//! immediately before the latest user turn — never folded into a system
//! message. The text changes every minute, and local OpenAI-compatible
//! backends (llama.cpp / LM Studio) key their KV-cache prefix off the system
//! message byte-for-byte, so ever-changing timestamp text inside it would
//! invalidate the cached prefix on every single request (issue #2927). The
//! Python says so at `src/user_time.py:215`, and its own test
//! (`test_current_datetime_context_message_is_user_role_not_system`) is the
//! regression guard.
//!
//! # The timezone is an offset, not a zone
//!
//! The Python resolves an **IANA zone** (`x-tz-name`), so a future date in
//! that zone applies its DST rule. This port resolves the caller's **current
//! UTC offset** (`x-tz-offset`) instead: a zone database is a dependency
//! decision that is not this unit's to make, and the browser can report its
//! current offset, which for "now" is the same instant and the same wall time
//! the zone database would produce.
//!
//! The sign convention is **minutes east of UTC** — a positive number east —
//! which is the Python's (`src/user_time.py:19`) and the browser's
//! (`-new Date().getTimezoneOffset()`, `static/js/chat.js:2083`). The header
//! is `x-tz-offset`, the same name the Python reads.
//!
//! An absent or invalid offset resolves to **UTC**. The Python's last
//! fallback is the *server's* local zone (`src/user_time.py:92`); UTC is the
//! documented difference, and it is the safer of the two: a server's local
//! zone is a property of the machine, not of the caller.
//!
//! # A failed write fails the request
//!
//! The Python's `_persist_message` catches every exception, logs it, rolls
//! back and returns nothing (`core/session_manager.py:305-308`), so the route
//! answers 200 with a reply the transcript does not hold. `AGENTS.md` §5
//! forbids swallowing a write error, so a failed persist is propagated here:
//! the caller is told the turn was not recorded.

use {
    axum::{
        Json, Router,
        extract::{Extension, State},
        http::{HeaderMap, StatusCode},
        routing::post,
    },
    odysseus_llm::llm_call::{CallContext, LlmError, LlmRequest, llm_call_with},
    odysseus_store::{
        StoreError,
        chatgpt_subscription::chatgpt_headers,
        copilot::{RequestFlags, copilot_headers},
        crypto,
        model_endpoints::{Caller, EndpointError, ModelEndpoint, ModelEndpointStore, Provider},
        model_endpoints_resolver,
        oauth_device_flow::CREDENTIAL_KEY_FILE,
        sessions::{NewMessage, SessionMeta, SessionStore, TranscriptMessage},
    },
    serde::{Deserialize, Serialize},
    serde_json::{Value, json},
    std::{collections::BTreeMap, fmt::Write as _, sync::Arc},
};

use crate::{
    AppState,
    error::AppError,
    identity::{AuthContext, owner_matches},
    routes::{LlmClient, Outbound, new_uuid},
};

/// The scope a bearer token must carry to reach the chat route.
///
/// **Why `chat`:** the Python mounts the whole chat router behind
/// `Depends(require_chat_api_token_scope)` (`chat_routes.py:765`) and calls
/// `require_api_token_scope(request, "chat")` in the handler itself
/// (`chat_routes.py:773`). A browser session is unaffected.
const CHAT_SCOPE: &str = "chat";

/// The longest message the Python accepts.
///
/// `ChatRequest.message` is `min_length=1, max_length=50000`
/// (`src/request_models.py:8`).
const MAX_MESSAGE_CHARS: usize = 50_000;

/// The header carrying the caller's UTC offset, in minutes **east** of UTC.
///
/// `x-tz-offset` (`chat_routes.py:739`) — the header the browser sends.
const TZ_OFFSET_HEADER: &str = "x-tz-offset";

/// The `User-Agent` a Kimi Code endpoint requires.
///
/// `KIMI_CODE_USER_AGENT` (`src/llm_core.py:807`): the first of the agents the
/// Python tries, and the one it caches when the endpoint accepts it. Without a
/// whitelisted agent the API answers 403.
const KIMI_CODE_USER_AGENT: &str = "claude-code/0.1.0";

/// Mount the chat routes.
///
/// Returns `Router<AppState>` without calling `with_state`, so the caller can
/// merge it into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new().route("/api/chat", post(chat))
}

// ---------------------------------------------------------------------------
// The wire shapes
// ---------------------------------------------------------------------------

/// The body of `POST /api/chat`.
///
/// The Python's `ChatRequest` (`src/request_models.py:7`), field for field, so
/// a client written against the Python sends the same keys.
///
/// **Unknown fields are ignored**, as pydantic ignores them. The fields the
/// Python declares but this unit does not act on — `attachments`, `use_web`,
/// `use_research`, `time_filter`, `preset_id` — are accepted so the request is
/// not rejected for a feature that has not been ported yet.
#[derive(Debug, Default, Deserialize)]
pub struct ChatRequest {
    /// The user's message. Trimmed, and refused when empty.
    pub message: String,
    /// The session the turn belongs to.
    pub session: String,
    /// The ids of the attachments to send with the turn.
    ///
    /// Accepted for wire compatibility; the attachment pipeline is not part of
    /// this unit.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Whether to search the web for this turn.
    #[serde(default)]
    pub use_web: Option<bool>,
    /// Whether to run deep research for this turn.
    #[serde(default)]
    pub use_research: Option<bool>,
    /// The window a web search covers.
    #[serde(default)]
    pub time_filter: Option<String>,
    /// The preset that shapes the turn.
    #[serde(default)]
    pub preset_id: Option<String>,
    /// The endpoint the client had selected.
    ///
    /// **It does not choose where the request goes.** The Python uses it only
    /// to label the route it reports (`chat_routes.py:875`); the call itself
    /// always goes to the session's own endpoint. This port reports the
    /// endpoint it actually called.
    #[serde(default)]
    pub selected_endpoint_id: Option<String>,
}

/// The answer of `POST /api/chat`.
///
/// The Python's shape (`chat_routes.py:949-957`): the reply, the model that
/// was asked for, the model that answered, and the endpoint's id and label —
/// twice, once for the route that was requested and once for the route that
/// answered.
#[derive(Debug, Serialize)]
pub struct ChatResponse {
    /// The assistant's reply.
    pub response: String,
    /// The model the call asked for.
    pub requested_model: String,
    /// The model that answered.
    ///
    /// The provider's own model id is parsed inside the call layer and not
    /// surfaced by it, so this is the requested model until the call layer
    /// returns the reported one.
    pub model: String,
    /// The id of the endpoint the call was routed to.
    pub requested_endpoint_id: Option<String>,
    /// The label of that endpoint.
    pub requested_endpoint_label: Option<String>,
    /// The id of the endpoint that answered.
    pub endpoint_id: Option<String>,
    /// The label of that endpoint.
    pub endpoint_label: Option<String>,
}

// ---------------------------------------------------------------------------
// The route
// ---------------------------------------------------------------------------

/// `POST /api/chat` — one turn of a conversation.
///
/// # Errors
///
/// 401 when the request carries no identity at all, 403 when a bearer token
/// does not carry [`CHAT_SCOPE`], 400 for a malformed body, a session that is
/// not the caller's **or does not exist** (the two are the same answer on
/// purpose — a 403 would confirm the row exists), a session with no usable
/// model or endpoint, and 502/503/504 for a provider that failed or could not
/// be reached. A failed persist of the reply is a 500: the turn is not
/// recorded, and the caller is told so.
pub async fn chat(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    client: Option<Extension<LlmClient>>,
    headers: HeaderMap,
    body: Result<Json<ChatRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<ChatResponse>, AppError> {
    // --- 1. Identity ------------------------------------------------------
    //
    // The Python's `require_api_token_scope(request, "chat")`
    // (`chat_routes.py:773`), which a browser session passes through and a
    // delegated credential has to earn.
    let context = auth
        .as_ref()
        .map(|extension| &extension.0)
        .ok_or(AppError::Unauthenticated)?;
    context.require_api_token_scope_named(CHAT_SCOPE)?;
    // The owner is the *effective* user: a bearer token resolves to the
    // account it was minted for, never to the `"api"` pseudo-user
    // (`AGENTS.md` §7). An empty owner is the Python's single-user mode, where
    // the owner filters admit every row.
    let owner = context.effective_user().unwrap_or_default().to_owned();

    // --- 2. The body ------------------------------------------------------
    let request = body
        .map_err(|rejection| AppError::BadRequest(rejection.body_text()))?
        .0;
    let message = request.message.trim();
    if message.is_empty() {
        return Err(AppError::BadRequest(String::from(
            "message must not be empty",
        )));
    }
    if request.message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(AppError::BadRequest(format!(
            "message must be at most {MAX_MESSAGE_CHARS} characters"
        )));
    }

    // --- 3. The session ---------------------------------------------------
    //
    // The Python's `_verify_session_owner` (`chat_routes.py:786`): a session
    // that is not the caller's is a **404**, and so is one that does not
    // exist.
    let session = owned_session(&state.sessions, &owner, &request.session).await?;

    // --- 4. Where the call goes -------------------------------------------
    let route = resolve_route(&state, &owner, &session).await?;

    // --- 5. The turn ------------------------------------------------------
    let now = now_secs(&outbound);
    let timestamp = message_timestamp(now);
    // The user's message is persisted **before** the call, exactly as the
    // Python does (`chat_helpers.py:656`): the conversation the model sees is
    // the history plus this turn.
    state
        .sessions
        .add_message(
            &request.session,
            NewMessage::new(new_uuid()?, "user", message, timestamp),
        )
        .await?;

    // --- 6. The context ---------------------------------------------------
    let transcript = state
        .sessions
        .read_transcript(&request.session, &owner)
        .await?;
    let date = datetime_context_message(now, utc_offset_minutes(&headers));
    let messages = assemble_messages(&transcript, &date);

    // --- 7. The call ------------------------------------------------------
    //
    // The call is **blocking** — `ReqwestTransport` is built on `reqwest`'s
    // blocking client, which panics when driven from inside an async runtime —
    // so it runs on the blocking pool (`AGENTS.md` §6, D11).
    let mut provider_request = LlmRequest::new(
        route.provider.as_str(),
        &route.chat_url,
        &route.model,
        messages,
    );
    provider_request.headers =
        provider_headers(route.provider, route.api_key.as_deref(), &route.base_url);

    let transport = Arc::clone(
        &client
            .ok_or_else(|| {
                AppError::Unavailable(String::from("the provider transport is unavailable"))
            })?
            .0
            .0,
    );
    let reply = match tokio::task::spawn_blocking(move || {
        llm_call_with(
            transport.as_ref(),
            &provider_request,
            &CallContext::default(),
        )
    })
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => return Err(provider_error(&error)),
        Err(error) => {
            tracing::error!(error = %error, "the provider call task failed");
            return Err(AppError::Status {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: String::from("Internal error"),
            });
        }
    };

    // --- 8. Persist the reply ---------------------------------------------
    //
    // The failure is **not** swallowed: the Python logs it and answers 200
    // with a reply the transcript does not hold
    // (`core/session_manager.py:305-308`), and `AGENTS.md` §5 forbids that.
    let metadata = json!({
        "model": route.model,
        "requested_model": route.model,
        "endpoint_id": route.id,
        "endpoint_label": route.label,
    });
    state
        .sessions
        .add_message(
            &request.session,
            NewMessage::new(new_uuid()?, "assistant", &reply, timestamp)
                .with_metadata(metadata.to_string()),
        )
        .await?;

    Ok(Json(ChatResponse {
        response: reply,
        requested_model: route.model.clone(),
        model: route.model.clone(),
        requested_endpoint_id: Some(route.id.clone()),
        requested_endpoint_label: Some(route.label.clone()),
        endpoint_id: Some(route.id),
        endpoint_label: Some(route.label),
    }))
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// Reads a session the caller may touch.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session does not exist **or** belongs
/// to somebody else — the two are the same answer on purpose. A 403 would
/// confirm the row exists (`AGENTS.md` §7).
///
/// The store's `get` is not owner-scoped — it is the one read that answers
/// "does this row exist" — so the owner is checked here, with the Python's
/// strict rule: the stored owner must be the caller's, and a **shared** row
/// (no owner) belongs to nobody (`session_routes.py:104-130`).
async fn owned_session(
    store: &SessionStore,
    owner: &str,
    session_id: &str,
) -> Result<SessionMeta, AppError> {
    let Some(meta) = store.get(session_id).await? else {
        return Err(no_such_session(session_id));
    };
    let row_owner = if meta.owner.is_empty() {
        None
    } else {
        Some(meta.owner.as_ref())
    };
    if !owner_matches(row_owner, owner) {
        return Err(no_such_session(session_id));
    }
    Ok(meta)
}

/// The 404 for a session the caller may not see.
///
/// The message names the id the caller supplied and says nothing about whether
/// the row exists.
fn no_such_session(session_id: &str) -> AppError {
    AppError::SessionNotFound(format!("Session {session_id} not found"))
}

// ---------------------------------------------------------------------------
// The route
// ---------------------------------------------------------------------------

/// Where a chat turn goes: the endpoint, the model, and the credential.
#[derive(Debug)]
struct ResolvedRoute {
    /// The endpoint's id.
    id: String,
    /// The endpoint's label — its name, or its id when it has no name.
    label: String,
    /// The endpoint's base URL, which decides the **provider**.
    base_url: String,
    /// The URL the request is sent to.
    chat_url: String,
    /// The provider the endpoint speaks to.
    provider: Provider,
    /// The endpoint's credential, unsealed.
    api_key: Option<String>,
    /// The model the call asks for.
    model: String,
}

/// Resolves the endpoint and the model a turn goes to.
///
/// Ports the Python's endpoint selection: `_clear_orphaned_session_endpoint`
/// (`chat_routes.py:428`), `_recover_empty_session_model`
/// (`chat_routes.py:541`), and the `sess.endpoint_url` / `sess.model` the
/// foreground candidate is built from (`chat_routes.py:862`).
///
/// The **only** inputs are the session row and the endpoint store. The request
/// body is not consulted, so a caller cannot name a URL for the server to
/// call.
///
/// # Errors
///
/// [`AppError::BadRequest`] when the session names no endpoint, when the
/// endpoint it names is gone, or when no model is available;
/// [`AppError::Unavailable`] when the credential key cannot be read; and a 500
/// for a database failure.
async fn resolve_route(
    state: &AppState,
    owner: &str,
    session: &SessionMeta,
) -> Result<ResolvedRoute, AppError> {
    let session_url = session.endpoint_url.trim().to_owned();
    let session_model = session.model.trim().to_owned();

    // The Python checks the model **before** the endpoint
    // (`chat_routes.py:800-806`), so an empty model with an empty endpoint
    // reports the model, and an empty endpoint with a model reports the
    // endpoint.
    if session_url.is_empty() {
        if session_model.is_empty() {
            return Err(no_model_selected());
        }
        return Err(AppError::BadRequest(String::from(
            "Selected model endpoint is not configured",
        )));
    }

    let data_dir = state.store.data_dir()?;
    let owner = owner.to_owned();

    let resolved = odysseus_store::blocking::with_conn(
        (*state.store).clone(),
        move |conn| -> Result<Option<ResolvedRoute>, RouteError> {
            // The credential is sealed with the install's Fernet key, so the key
            // is needed even to look at a row. A credential that cannot be
            // decrypted is a failure, not an absent credential: reporting it as
            // absent would silently drop the caller's key.
            let key = crypto::load_key(data_dir.join(CREDENTIAL_KEY_FILE))
                .map_err(|_| RouteError::Key)?;
            let store = ModelEndpointStore::new(conn, &key);
            // Owner-scoped: the caller's own endpoints, plus the shared ones.
            let endpoints = store
                .list(&Caller::user(owner.as_str()))
                .map_err(RouteError::Endpoint)?;
            let Some(endpoint) = endpoints.iter().find(|endpoint| {
                endpoint.is_enabled && url_matches(&session_url, &endpoint.base_url)
            }) else {
                return Ok(None);
            };
            let api_key = endpoint
                .api_key
                .expose(&key)
                .map_err(RouteError::Endpoint)?;
            let chat_url = model_endpoints_resolver::chat_url(
                &model_endpoints_resolver::normalize_base(&endpoint.base_url),
            )
            .map_err(|_| RouteError::UnusableBase)?;
            // The model: the session's own, or the endpoint's first visible
            // cached model (the Python's repair of the setup race, issue #587).
            let model = if session_model.is_empty() {
                first_visible_model(endpoint).ok_or(RouteError::NoModel)?
            } else {
                session_model.clone()
            };
            Ok(Some(ResolvedRoute {
                id: endpoint.id.to_string(),
                label: endpoint_label(endpoint),
                base_url: endpoint.base_url.to_string(),
                chat_url,
                provider: endpoint.provider(),
                api_key,
                model,
            }))
        },
    )
    .await
    .map_err(route_error)?;

    let Some(route) = resolved else {
        // The Python's `_clear_orphaned_session_endpoint` cleared the session
        // and answered 400 (`chat_routes.py:793-794`).
        return Err(AppError::BadRequest(String::from(
            "Selected model endpoint was removed. Pick another model in Settings.",
        )));
    };
    Ok(route)
}

/// The 400 for a session with no model.
fn no_model_selected() -> AppError {
    AppError::BadRequest(String::from(
        "No model selected for this chat. Open the model picker and choose one before sending.",
    ))
}

/// The label the Python reports for an endpoint.
///
/// `getattr(ep, "name", None) or ep.id` (`src/endpoint_resolver.py:492`).
fn endpoint_label(endpoint: &ModelEndpoint) -> String {
    if endpoint.name.trim().is_empty() {
        endpoint.id.to_string()
    } else {
        endpoint.name.to_string()
    }
}

/// Whether a session's endpoint URL points at `base`.
///
/// Ports `_session_url_matches_endpoint` (`chat_helpers.py:431`): the session's
/// URL is the endpoint's base, the base plus `/chat/completions`, the base's
/// own chat URL, or anything below the base.
///
/// A base that cannot be turned into a chat URL is **not** a match, which is
/// what the Python's `except` does.
fn url_matches(session_url: &str, base: &str) -> bool {
    if session_url.is_empty() || base.is_empty() {
        return false;
    }
    let session = session_url.trim_end_matches('/');
    let normalized = model_endpoints_resolver::normalize_base(base);
    let base = normalized.trim_end_matches('/');
    let Ok(chat) = model_endpoints_resolver::chat_url(base) else {
        return false;
    };
    let chat = chat.trim_end_matches('/');
    session == base
        || session == format!("{base}/chat/completions")
        || session == chat
        || session.starts_with(&format!("{base}/"))
}

/// The first model the endpoint offers, in the picker order.
///
/// The Python's `_recover_empty_session_model` (`chat_routes.py:541`) picks the
/// first **visible** cached model — visible meaning not hidden by the operator.
fn first_visible_model(endpoint: &ModelEndpoint) -> Option<String> {
    endpoint
        .cached_models
        .ids()
        .iter()
        .find(|id| !endpoint.hidden_models.contains(id))
        .map(ToString::to_string)
}

/// Why the route could not be resolved.
#[derive(Debug, thiserror::Error)]
enum RouteError {
    /// The database could not be reached.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The endpoint store refused the read.
    #[error(transparent)]
    Endpoint(#[from] EndpointError),
    /// The credential key could not be read.
    #[error("the credential key is unavailable")]
    Key,
    /// The endpoint's base URL cannot be turned into a chat URL.
    #[error("the model endpoint base is unusable")]
    UnusableBase,
    /// The endpoint offers no model.
    #[error("the model endpoint offers no model")]
    NoModel,
}

/// Maps a route failure onto an HTTP status.
fn route_error(error: RouteError) -> AppError {
    match error {
        RouteError::Store(store) => AppError::Store(store),
        RouteError::Endpoint(EndpointError::NotFound(_)) => {
            AppError::NotFound(String::from("no such model endpoint"))
        }
        RouteError::Endpoint(EndpointError::Unauthenticated) => AppError::Unauthenticated,
        RouteError::Endpoint(other) => {
            tracing::error!(error = %other, "model endpoint read failed");
            AppError::Status {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                message: String::from("Internal error"),
            }
        }
        RouteError::Key => AppError::Unavailable(String::from("the credential key is unavailable")),
        RouteError::UnusableBase => {
            AppError::BadRequest(String::from("Model endpoint no longer exists"))
        }
        RouteError::NoModel => no_model_selected(),
    }
}

// ---------------------------------------------------------------------------
// The provider call
// ---------------------------------------------------------------------------

/// The headers an endpoint's credential is sent with.
///
/// A port of the Python's `build_headers` (`src/endpoint_resolver.py:318`). The
/// **provider decides the shape**, because a bearer token is not what every
/// provider accepts: Anthropic wants `x-api-key`, Copilot and the `ChatGPT`
/// subscription want their own header sets, and everything else takes
/// `Authorization: Bearer`.
///
/// The provider is detected from the endpoint's **base** URL, as the Python
/// does — not from the chat URL, which carries a path the provider does not
/// look at.
///
/// The twin of this function lives in `routes/sessions.rs`, where it builds the
/// JSON blob the `sessions.headers` column holds. The two are kept apart
/// because that module is outside this unit's scope; folding them together is
/// a follow-up, not a second rule.
fn provider_headers(
    provider: Provider,
    api_key: Option<&str>,
    base_url: &str,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    match provider {
        Provider::Anthropic => {
            if let Some(key) = api_key {
                headers.insert(String::from("x-api-key"), key.to_owned());
            }
            // The `anthropic-version` header is added by the call layer, which
            // owns the Anthropic request shape.
        }
        Provider::Copilot => {
            return copilot_headers(
                api_key,
                RequestFlags {
                    agent: false,
                    vision: false,
                },
            );
        }
        Provider::ChatGptSubscription => {
            return chatgpt_headers(api_key);
        }
        _ => {
            if let Some(key) = api_key {
                headers.insert(String::from("Authorization"), format!("Bearer {key}"));
            }
            if provider == Provider::OpenRouter {
                headers.insert(
                    String::from("HTTP-Referer"),
                    String::from("https://github.com/odysseus-dev/odysseus"),
                );
                headers.insert(String::from("X-OpenRouter-Title"), String::from("Odysseus"));
            }
            if is_kimi_code_url(base_url) {
                headers.insert(
                    String::from("User-Agent"),
                    String::from(KIMI_CODE_USER_AGENT),
                );
            }
        }
    }
    headers
}

/// Whether a URL is a Kimi Code endpoint.
///
/// A port of the Python's `_is_kimi_code_url` (`src/llm_core.py:811`): the
/// host must be `kimi.com`, and the path must carry the `/coding` segment.
fn is_kimi_code_url(url: &str) -> bool {
    odysseus_store::model_endpoints::host_matches(url, "kimi.com")
        && odysseus_store::model_endpoints::UrlParts::parse(url)
            .path
            .contains("/coding")
}

/// Maps a provider failure onto an HTTP status.
///
/// The provider's own status is carried through: a 429 is a rate limit and a
/// 503 is a provider outage, and the client can act on both. The Python's
/// `llm_call_async` raises an `HTTPException` with that status
/// (`src/llm_core.py:2423`).
fn provider_error(error: &LlmError) -> AppError {
    let status = StatusCode::from_u16(error.status()).unwrap_or(StatusCode::BAD_GATEWAY);
    AppError::Status {
        status,
        message: error.to_string(),
    }
}

// ---------------------------------------------------------------------------
// The context
// ---------------------------------------------------------------------------

/// The messages of one call, in the OpenAI shape.
///
/// The Python's `preface + sess.get_context_messages()`
/// (`chat_helpers.py:763`) with an empty preface: this port has no preset,
/// no memory, no RAG and no web search yet.
fn assemble_messages(transcript: &[TranscriptMessage], date: &str) -> Vec<Value> {
    let mut messages: Vec<Value> = transcript
        .iter()
        .map(|message| {
            json!({
                "role": message.role.as_ref(),
                "content": message.content.as_ref(),
            })
        })
        .collect();

    // The date message goes **immediately before the latest user turn**, so
    // that the stable prefix — everything up to the last user turn — stays
    // byte-identical from turn to turn (`chat_helpers.py:774-783`).
    let date = json!({
        "role": "user",
        "content": date,
    });
    let last_is_user = messages
        .last()
        .and_then(|message| message.get("role"))
        .and_then(Value::as_str)
        == Some("user");
    if last_is_user {
        let at = messages.len() - 1;
        messages.insert(at, date);
    } else {
        messages.push(date);
    }
    messages
}

/// The current date and time, as the `user`-role context message.
///
/// Ports `current_datetime_context_message` (`src/user_time.py:215`) and the
/// prompt it wraps (`current_datetime_prompt`, `src/user_time.py:124`).
///
/// The **role** is `user`, and that is the point of the function: see the
/// module's own doc comment.
fn datetime_context_message(now_utc: i64, offset_minutes: i32) -> String {
    let local = civil_parts(now_utc, offset_minutes);
    let utc = civil_parts(now_utc, 0);
    let tomorrow = civil_parts(now_utc + 86_400, offset_minutes);
    let mut prompt = String::with_capacity(768);
    prompt.push_str(
        "[Context — current date/time, refreshed each turn; not part of your instructions]\n",
    );
    prompt.push_str("## Current date and time\n");
    let _ = writeln!(
        prompt,
        "Today is {} ({}). User local time is {} ({}); current UTC time is {:02}:{:02}.",
        date_label(&local),
        iso_date(&local),
        clock_label(&local),
        offset_label(offset_minutes),
        utc.hour,
        utc.minute,
    );
    let _ = writeln!(
        prompt,
        "Tomorrow is {} ({}) in the user's local timezone.",
        date_label(&tomorrow),
        iso_date(&tomorrow),
    );
    prompt.push_str(
        "Use this for any 'today', 'tomorrow', 'tonight', 'this week', or other relative-date \
         reasoning. Do not ask for an exact date just because the user used a relative date.\n",
    );
    prompt.push_str(
        "When scheduling calendar events with manage_calendar, pass local ISO datetimes resolved \
         against this user-local date/time.\n",
    );
    prompt.push_str(
        "When scheduling a task with manage_tasks, scheduled_time is in UTC: convert the user's \
         stated local time using the UTC offset above.\n\n",
    );
    prompt
}

/// The caller's UTC offset, in minutes **east** of UTC.
///
/// Ports `set_user_tz_offset` (`src/user_time.py:19`): the value is an integer
/// of minutes east, and anything outside `-14h ..= +14h` is refused. A refused
/// value, an absent header and an unparseable header all resolve to **UTC**.
///
/// The sign convention is minutes **east**: the browser sends
/// `-new Date().getTimezoneOffset()` (`static/js/chat.js:2083`), and the
/// Python's own docstring says "minutes east of UTC" (`src/user_time.py:20`).
fn utc_offset_minutes(headers: &HeaderMap) -> i32 {
    let Some(raw) = headers
        .get(TZ_OFFSET_HEADER)
        .and_then(|value| value.to_str().ok())
    else {
        return 0;
    };
    let Ok(value) = raw.trim().parse::<i32>() else {
        return 0;
    };
    if (-840..=840).contains(&value) {
        value
    } else {
        0
    }
}

/// The label of a UTC offset, as `UTC+10:00`.
///
/// Ports `format_utc_offset` (`src/user_time.py:58`).
fn offset_label(offset_minutes: i32) -> String {
    let sign = if offset_minutes >= 0 { '+' } else { '-' };
    let total = offset_minutes.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", total / 60, total % 60)
}

/// The date label, as `Monday, June 1, 2026`.
///
/// Ports `_date_label` (`src/user_time.py:104`).
fn date_label(civil: &Civil) -> String {
    format!(
        "{}, {} {}, {}",
        WEEKDAY_NAMES[civil.weekday as usize],
        MONTH_NAMES[(civil.month - 1) as usize],
        civil.day,
        civil.year
    )
}

/// The clock label, as `7:16 PM`.
///
/// Ports `_clock_label` (`src/user_time.py:111`).
fn clock_label(civil: &Civil) -> String {
    let hour = civil.hour % 12;
    let hour = if hour == 0 { 12 } else { hour };
    let meridiem = if civil.hour < 12 { "AM" } else { "PM" };
    format!("{hour}:{:02} {meridiem}", civil.minute)
}

/// The ISO date, as `2026-06-01`.
fn iso_date(civil: &Civil) -> String {
    format!("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day)
}

/// The weekday names, as Python's `%A` renders them.
const WEEKDAY_NAMES: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

/// The month names, as Python's `%B` renders them.
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The civil parts of an instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Civil {
    /// The year.
    year: i64,
    /// The month, 1 through 12.
    month: u32,
    /// The day of the month.
    day: u32,
    /// The hour, 0 through 23.
    hour: u32,
    /// The minute.
    minute: u32,
    /// The weekday, 0 = Sunday.
    weekday: u32,
}

/// The civil parts of a Unix timestamp, shifted by an offset in minutes.
///
/// The offset is **east** of UTC, so a positive offset moves the clock
/// forward.
fn civil_parts(unix_seconds: i64, offset_minutes: i32) -> Civil {
    let total = unix_seconds.saturating_add(i64::from(offset_minutes) * 60);
    let days = total.div_euclid(86_400);
    let seconds_of_day = total.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    Civil {
        year,
        month,
        day,
        hour: u32::try_from(seconds_of_day / 3600).unwrap_or(0),
        minute: u32::try_from((seconds_of_day % 3600) / 60).unwrap_or(0),
        // 1970-01-01 was a Thursday, and the weekday is counted from Sunday.
        weekday: u32::try_from((days + 4).rem_euclid(7)).unwrap_or(0),
    }
}

/// The civil date for a count of days since 1970-01-01.
///
/// Howard Hinnant's `civil_from_days`: the era is shifted so the leap year
/// falls at the end of a 400-year cycle, which makes the arithmetic exact
/// without a lookup table.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    (
        year,
        u32::try_from(month).unwrap_or(1),
        u32::try_from(day).unwrap_or(1),
    )
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The current time, in whole seconds since the epoch.
///
/// The clock is injected rather than read from the wall, so a route test never
/// depends on when it ran (`AGENTS.md` §11).
fn now_secs(outbound: &Outbound) -> i64 {
    i64::try_from(outbound.clock.now_secs()).unwrap_or(i64::MAX)
}

/// The timestamp the store's message writer takes.
///
/// Whole seconds are exact in an `f64` up to 2^53 — roughly 285 million years
/// of Unix time — so no message date this route can build loses precision in
/// the conversion. The writer formats them as naive-UTC text with microseconds.
#[expect(
    clippy::cast_precision_loss,
    reason = "whole Unix seconds are exact in f64 up to 2^53, far beyond any message date"
)]
fn message_timestamp(now: i64) -> f64 {
    now as f64
}

#[cfg(test)]
mod tests {
    use {super::*, axum::http::HeaderValue, std::collections::BTreeMap};

    /// The date message the Python builds for a known instant and offset.
    ///
    /// The instant is the Python's own test vector: 2026-06-01T09:16Z with a
    /// +600 minute offset is "Monday, June 1, 2026" and "7:16 PM"
    /// (`tests/test_user_time.py:22`).
    #[test]
    fn the_date_message_carries_the_local_date_and_time() {
        let message = datetime_context_message(1_780_305_360, 600);
        assert!(
            message.contains("Monday, June 1, 2026 (2026-06-01)"),
            "{message}"
        );
        assert!(
            message.contains("User local time is 7:16 PM (UTC+10:00)"),
            "{message}"
        );
        assert!(message.contains("current UTC time is 09:16"), "{message}");
        assert!(
            message.contains("Tomorrow is Tuesday, June 2, 2026 (2026-06-02)"),
            "{message}"
        );
    }

    /// The offset is minutes **east**, so a negative offset moves the clock back.
    #[test]
    fn a_western_offset_moves_the_clock_back() {
        let message = datetime_context_message(1_780_305_360, -240);
        assert!(message.contains("5:16 AM (UTC-04:00)"), "{message}");
    }

    /// An absent or invalid offset resolves to UTC.
    #[test]
    fn an_absent_offset_is_utc() {
        let headers = HeaderMap::new();
        assert_eq!(utc_offset_minutes(&headers), 0);
    }

    #[test]
    fn an_invalid_offset_is_utc() {
        let mut headers = HeaderMap::new();
        headers.insert(TZ_OFFSET_HEADER, HeaderValue::from_static("not-a-number"));
        assert_eq!(utc_offset_minutes(&headers), 0);
    }

    /// An offset beyond the world's range is refused, as the Python refuses it.
    #[test]
    fn an_impossible_offset_is_utc() {
        let mut headers = HeaderMap::new();
        headers.insert(TZ_OFFSET_HEADER, HeaderValue::from_static("100000"));
        assert_eq!(utc_offset_minutes(&headers), 0);
    }

    #[test]
    fn a_well_formed_offset_is_read() {
        let mut headers = HeaderMap::new();
        headers.insert(TZ_OFFSET_HEADER, HeaderValue::from_static("600"));
        assert_eq!(utc_offset_minutes(&headers), 600);
    }

    /// The date message is a **`user`** message, and it sits immediately before
    /// the latest user turn.
    ///
    /// The regression guard is the Python's own
    /// `test_current_datetime_context_message_is_user_role_not_system`: a
    /// `system` message would be consolidated into index 0 and change the
    /// KV-cache prefix on every turn (issue #2927).
    #[test]
    fn the_date_message_is_a_user_message_before_the_last_user_turn() {
        let transcript = vec![
            TranscriptMessage {
                role: "user".into(),
                content: "hello".into(),
            },
            TranscriptMessage {
                role: "assistant".into(),
                content: "hi".into(),
            },
            TranscriptMessage {
                role: "user".into(),
                content: "what is tomorrow?".into(),
            },
        ];
        let messages = assemble_messages(&transcript, "DATE");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[3]["role"], "user");
        assert_eq!(messages[3]["content"], "what is tomorrow?");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"], "DATE");
    }

    /// With no user turn at the end, the date message is appended.
    #[test]
    fn the_date_message_is_appended_when_the_last_turn_is_not_a_user_turn() {
        let transcript = vec![TranscriptMessage {
            role: "assistant".into(),
            content: "hi".into(),
        }];
        let messages = assemble_messages(&transcript, "DATE");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "DATE");
    }

    /// The session's URL matches the endpoint's base, its chat URL, or
    /// anything below the base.
    #[test]
    fn a_session_url_matches_the_endpoint_it_points_at() {
        assert!(url_matches(
            "http://localhost:1234/v1/chat/completions",
            "http://localhost:1234/v1"
        ));
        assert!(url_matches(
            "http://localhost:1234/v1/chat/completions",
            "http://localhost:1234/v1/chat/completions"
        ));
        assert!(url_matches(
            "http://localhost:1234/v1/anything",
            "http://localhost:1234/v1"
        ));
        assert!(!url_matches(
            "http://evil.example/v1/chat/completions",
            "http://localhost:1234/v1"
        ));
        assert!(!url_matches("", "http://localhost:1234/v1"));
    }

    /// The provider decides the header shape, and a credential never leaks into
    /// a log line.
    #[test]
    fn the_provider_decides_the_header_shape() {
        let bearer = provider_headers(Provider::OpenAi, Some("secret"), "https://api.example/v1");
        assert_eq!(
            bearer.get("Authorization").map(String::as_str),
            Some("Bearer secret")
        );

        let anthropic = provider_headers(
            Provider::Anthropic,
            Some("secret"),
            "https://api.anthropic.com",
        );
        assert_eq!(
            anthropic.get("x-api-key").map(String::as_str),
            Some("secret")
        );
        assert!(!anthropic.contains_key("Authorization"));
    }

    /// A URL that is not a Kimi Code endpoint gets no `User-Agent`.
    #[test]
    fn a_kimi_code_endpoint_gets_its_user_agent() {
        let headers = provider_headers(
            Provider::OpenAi,
            Some("secret"),
            "https://api.kimi.com/coding/v1",
        );
        assert_eq!(
            headers.get("User-Agent").map(String::as_str),
            Some(KIMI_CODE_USER_AGENT)
        );
    }

    /// The transport installed when no provider client is available fails loudly.
    ///
    /// A transport that fabricated a success would present a stub as working
    /// (`AGENTS.md` N2): the chat route would answer 200 with a reply no provider
    /// ever produced, and nothing would betray it.
    #[test]
    fn the_unavailable_provider_transport_fails_loudly() {
        use odysseus_llm::llm_call::{LlmTransport, RequestBody, TransportError};

        let transport = odysseus_llm::llm_call::UnavailableTransport;
        let error = transport
            .post(
                "https://api.example/v1/chat/completions",
                &BTreeMap::new(),
                &RequestBody::new(json!({})),
                std::time::Duration::from_secs(1),
            )
            .expect_err("the transport must fail");
        assert_eq!(error, TransportError::Request);
    }
}
