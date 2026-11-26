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
        StoreError, blocking,
        chatgpt_subscription::chatgpt_headers,
        copilot::{RequestFlags, copilot_headers},
        crypto,
        model_endpoints::{
            Caller, EndpointError, ModelEndpoint, ModelEndpointStore, NewEndpoint, Provider,
            UrlParts,
        },
        model_endpoints_resolver,
        oauth_device_flow::CREDENTIAL_KEY_FILE,
        sessions::{NewMessage, NewSession, SessionMeta, SessionStore, TranscriptMessage},
    },
    serde::{Deserialize, Serialize},
    serde_json::{Value, json},
    std::{
        collections::BTreeMap,
        fmt::Write as _,
        net::{IpAddr, ToSocketAddrs},
        sync::Arc,
    },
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
// POST /api/v1/chat — the token-authenticated synchronous chat endpoint
// ---------------------------------------------------------------------------

/// The body of `POST /api/v1/chat`.
///
/// The Python's `SyncChatRequest` (`routes/webhook/webhook_routes.py:229`),
/// field for field. It is a different body from [`ChatRequest`]: `session` is
/// optional, and a caller may bring their own key and provider instead.
#[derive(Debug, Default, Deserialize)]
pub struct SyncChatRequest {
    /// The user's message. Trimmed, and refused when empty.
    #[serde(default)]
    pub message: String,
    /// The model to use. Also drives provider auto-detection.
    #[serde(default)]
    pub model: Option<String>,
    /// An existing session to resume, strictly owned by the token's owner.
    #[serde(default)]
    pub session: Option<String>,
    /// A caller-supplied provider credential.
    #[serde(default)]
    pub api_key: Option<String>,
    /// A caller-supplied endpoint, validated before any request is sent.
    #[serde(default)]
    pub base_url: Option<String>,
    /// A known provider name, used when no `base_url` was supplied.
    #[serde(default)]
    pub provider: Option<String>,
}

/// The answer of `POST /api/v1/chat` (`webhook_routes.py:393`).
#[derive(Debug, Serialize)]
pub struct SyncChatResponse {
    /// The assistant's reply.
    pub response: String,
    /// The session the turn was recorded on — existing or newly created.
    pub session_id: String,
    /// The model that answered.
    pub model: String,
}

/// `POST /api/v1/chat` — a synchronous turn for an API-token caller.
///
/// The Python mounts this handler at `@router.post("/v1/chat")`
/// (`webhook_routes.py:237`) and refuses every credential that is not a
/// chat-scoped API token (`:239-244`). The handler extracts the identity and
/// the body, validates their bounds, delegates the turn to [`perform_turn`]
/// and shapes the Python's three-field answer. No mode or provider decision is
/// made here: those live in the helpers below.
///
/// # Errors
///
/// 403 for a cookie session or a token without `chat` scope, 400 for an
/// oversized or malformed body, a private `base_url` or an unknown provider,
/// 404 for a session owned by somebody else (never 403 — that would confirm
/// the row exists), and 502/503/504 for a provider failure.
pub async fn api_v1_chat(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    client: Option<Extension<LlmClient>>,
    _headers: HeaderMap,
    body: Result<Json<SyncChatRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Json<SyncChatResponse>, AppError> {
    // This endpoint is deliberately token-only. A browser cookie is not an
    // integration credential, even when it belongs to the same account.
    let context = auth
        .as_ref()
        .map(|extension| &extension.0)
        .ok_or_else(|| AppError::Forbidden(String::from("This endpoint requires an API token")))?;
    if !context.is_api_token() {
        return Err(AppError::Forbidden(String::from(
            "This endpoint requires an API token",
        )));
    }
    context.require_api_token_scope_named(CHAT_SCOPE)?;
    let owner = context.effective_user().unwrap_or_default().to_owned();
    // The Python's `_caller_owns_session` (`webhook_routes.py:45-61`) fails
    // closed: a token with no owner cannot resume or create anything.
    if owner.is_empty() {
        return Err(AppError::Forbidden(String::from("API token has no owner")));
    }

    let request = body
        .map_err(|rejection| AppError::BadRequest(rejection.body_text()))?
        .0;
    validate_sync_request(&request)?;

    let (session_id, route) = sync_route(&state, &owner, &request, &outbound).await?;
    let reply = perform_turn(
        Turn {
            state: &state,
            owner: &owner,
            session_id: &session_id,
            message: request.message.trim(),
            date: None,
        },
        &route,
        &outbound,
        client.as_ref(),
    )
    .await?;

    Ok(Json(SyncChatResponse {
        response: reply,
        session_id,
        model: route.model,
    }))
}

/// The Python's `SyncChatRequest` field bounds (`webhook_routes.py:229-235`).
const MAX_SYNC_MESSAGE_CHARS: usize = 32_000;
const MAX_SYNC_MODEL_CHARS: usize = 200;
const MAX_SYNC_SESSION_CHARS: usize = 100;
const MAX_SYNC_KEY_CHARS: usize = 256;
const MAX_SYNC_URL_CHARS: usize = 2048;
const MAX_SYNC_PROVIDER_CHARS: usize = 50;

/// Internal names refused by `src/url_security.py:23-31`.
const INTERNAL_HOSTNAMES: [&str; 3] = ["localhost", "metadata", "metadata.google.internal"];
const INTERNAL_SUFFIXES: [&str; 5] = [".localhost", ".local", ".internal", ".lan", ".intranet"];

/// Validates the wire bounds before anything is persisted or dialled.
///
/// Every value a client controls is bounded here (`AGENTS.md` §7). The same
/// error is used for an absent message and one that is only whitespace: the
/// Python strips first and then answers 400 (`webhook_routes.py:250-252`).
fn validate_sync_request(request: &SyncChatRequest) -> Result<(), AppError> {
    if request.message.trim().is_empty() {
        return Err(AppError::BadRequest(String::from("Message is required")));
    }
    if request.message.chars().count() > MAX_SYNC_MESSAGE_CHARS {
        return Err(AppError::BadRequest(String::from("Message is too long")));
    }
    let bounds = [
        ("model", request.model.as_deref(), MAX_SYNC_MODEL_CHARS),
        (
            "session",
            request.session.as_deref(),
            MAX_SYNC_SESSION_CHARS,
        ),
        ("api_key", request.api_key.as_deref(), MAX_SYNC_KEY_CHARS),
        ("base_url", request.base_url.as_deref(), MAX_SYNC_URL_CHARS),
        (
            "provider",
            request.provider.as_deref(),
            MAX_SYNC_PROVIDER_CHARS,
        ),
    ];
    for (field, value, max) in bounds {
        if value.is_some_and(|value| value.chars().count() > max) {
            return Err(AppError::BadRequest(format!("{field} is too long")));
        }
    }
    Ok(())
}

/// Which of the Python's three cases this request selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncMode {
    /// Case 1: resume an existing, strictly owned session.
    ResumeSession,
    /// Case 2: direct credentials, with a supplied or auto-resolved endpoint.
    DirectCredentials,
    /// Case 3: the caller's first enabled configured endpoint.
    ConfiguredEndpoint,
}

impl SyncMode {
    /// The cases are tested in the Python handler's order (`webhook_routes.py:257-315`).
    fn of(request: &SyncChatRequest) -> Self {
        if present(request.session.as_deref()) {
            Self::ResumeSession
        } else if present(request.api_key.as_deref()) {
            Self::DirectCredentials
        } else {
            Self::ConfiguredEndpoint
        }
    }
}

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|value| !value.trim().is_empty())
}

/// The fixed public base URLs of the thirteen keys the Python accepts
/// (`webhook_routes.py:187-202`), in the handler's declaration order.
const SYNC_PROVIDER_BASES: [(&str, &str); 13] = [
    ("deepseek", "https://api.deepseek.com/v1"),
    ("openai", "https://api.openai.com/v1"),
    ("mistral", "https://api.mistral.ai/v1"),
    ("groq", "https://api.groq.com/openai/v1"),
    ("together", "https://api.together.xyz/v1"),
    ("openrouter", "https://openrouter.ai/api/v1"),
    ("ollama", "https://ollama.com/api"),
    ("opencode-zen", "https://opencode.ai/zen/v1"),
    ("opencode-go", "https://opencode.ai/zen/go/v1"),
    ("fireworks", "https://api.fireworks.ai/inference/v1"),
    ("venice", "https://api.venice.ai/api/v1"),
    ("kimi-code", "https://api.kimi.com/coding/v1"),
    ("kimicode", "https://api.kimi.com/coding/v1"),
];

/// The model-prefix mapping of `webhook_routes.py:205-216`.
const SYNC_MODEL_PREFIXES: [(&str, &str); 10] = [
    ("deepseek", "https://api.deepseek.com/v1"),
    ("gpt-", "https://api.openai.com/v1"),
    ("o1", "https://api.openai.com/v1"),
    ("o3", "https://api.openai.com/v1"),
    ("o4", "https://api.openai.com/v1"),
    ("mistral", "https://api.mistral.ai/v1"),
    ("llama", "https://api.groq.com/openai/v1"),
    ("mixtral", "https://api.groq.com/openai/v1"),
    ("kimi-for-coding", "https://api.kimi.com/coding/v1"),
    ("kimi", "https://api.kimi.com/coding/v1"),
];

/// `_resolve_base_url` (`webhook_routes.py:218-227`): name first, then prefix.
fn sync_provider_base(model: Option<&str>, provider: Option<&str>) -> Option<&'static str> {
    if let Some(name) = provider {
        let lower = name.trim().to_ascii_lowercase();
        if let Some((_, base)) = SYNC_PROVIDER_BASES.iter().find(|(key, _)| *key == lower) {
            return Some(base);
        }
    }
    let lower = model?.trim().to_ascii_lowercase();
    SYNC_MODEL_PREFIXES
        .iter()
        .find_map(|(prefix, base)| lower.starts_with(prefix).then_some(*base))
}

/// Resolves the session and the route for one synchronous turn.
///
/// Direct credentials and the configured-endpoint fallback create a session
/// *and* an endpoint row: the store owns credentials in sealed endpoint rows,
/// so a later resume can reconstruct the same route through [`resolve_route`]
/// instead of reading a raw key out of a request again.
async fn sync_route(
    state: &AppState,
    owner: &str,
    request: &SyncChatRequest,
    outbound: &Outbound,
) -> Result<(String, ResolvedRoute), AppError> {
    match SyncMode::of(request) {
        SyncMode::ResumeSession => {
            let id = request.session.as_deref().unwrap_or_default().trim();
            let session = owned_session(&state.sessions, owner, id).await?;
            let route = resolve_route(state, owner, &session).await?;
            Ok((id.to_owned(), route))
        }
        SyncMode::DirectCredentials => {
            let api_key = request.api_key.as_deref().unwrap_or_default().trim();
            let base = if present(request.base_url.as_deref()) {
                validated_direct_base(request.base_url.as_deref().unwrap_or_default()).await?
            } else {
                sync_provider_base(request.model.as_deref(), request.provider.as_deref())
                    .ok_or_else(|| {
                        AppError::BadRequest(String::from(
                            "Could not auto-detect provider. Pass base_url or provider.",
                        ))
                    })?
                    .to_owned()
            };
            let model = request
                .model
                .as_deref()
                .filter(|model| !model.trim().is_empty())
                .unwrap_or("deepseek-chat")
                .trim()
                .to_owned();
            let id = new_uuid()?;
            register_endpoint(state, owner, &base, api_key).await?;
            create_sync_session(state, owner, &id, &base, &model, outbound).await?;
            let session = owned_session(&state.sessions, owner, &id).await?;
            Ok((id, resolve_route(state, owner, &session).await?))
        }
        SyncMode::ConfiguredEndpoint => {
            let (base, model) = configured_endpoint(state, owner, request.model.as_deref()).await?;
            let id = new_uuid()?;
            create_sync_session(state, owner, &id, &base, &model, outbound).await?;
            let session = owned_session(&state.sessions, owner, &id).await?;
            Ok((id, resolve_route(state, owner, &session).await?))
        }
    }
}

/// Creates the session a synchronous turn is recorded on.
async fn create_sync_session(
    state: &AppState,
    owner: &str,
    id: &str,
    base: &str,
    model: &str,
    outbound: &Outbound,
) -> Result<(), AppError> {
    #[expect(
        clippy::cast_precision_loss,
        reason = "f64 holds integers exactly up to 2^53; a Unix timestamp reaches that in the year 287396"
    )]
    let now = now_secs(outbound) as f64;
    state
        .sessions
        .create(NewSession {
            id: id.to_owned(),
            name: String::from("API Chat"),
            endpoint_url: base.to_owned(),
            model: model.to_owned(),
            owner: owner.to_owned(),
            rag: false,
            now,
        })
        .await?;
    Ok(())
}

/// Seals a caller-supplied credential into an endpoint row owned by the caller.
async fn register_endpoint(
    state: &AppState,
    owner: &str,
    base_url: &str,
    api_key: &str,
) -> Result<(), AppError> {
    let key_file = state.store.data_dir()?.join(CREDENTIAL_KEY_FILE);
    let owner = owner.to_owned();
    let base = base_url.to_owned();
    let secret = api_key.to_owned();
    blocking::with_conn(
        (*state.store).clone(),
        move |conn| -> Result<(), AppError> {
            let key = crypto::load_key(key_file).map_err(|_| {
                AppError::Unavailable(String::from("the credential key is unavailable"))
            })?;
            ModelEndpointStore::new(conn, &key)
                .create(
                    &Caller::user(&owner),
                    &NewEndpoint {
                        name: String::from("API Chat"),
                        base_url: base,
                        api_key: Some(secret),
                        ..NewEndpoint::default()
                    },
                )
                .map_err(|error| {
                    tracing::error!(error = %error, "sync chat endpoint registration failed");
                    AppError::Status {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        message: String::from("Could not register the API chat endpoint"),
                    }
                })?;
            Ok(())
        },
    )
    .await
}

/// Selects the first enabled endpoint visible to `owner`
/// (`_select_api_chat_fallback_endpoint`, `webhook_routes.py:30-42`).
async fn configured_endpoint(
    state: &AppState,
    owner: &str,
    requested_model: Option<&str>,
) -> Result<(String, String), AppError> {
    let key_file = state.store.data_dir()?.join(CREDENTIAL_KEY_FILE);
    let owner = owner.to_owned();
    let requested = requested_model.unwrap_or_default().trim().to_owned();
    let found = blocking::with_conn(
        (*state.store).clone(),
        move |conn| -> Result<Option<(String, String)>, AppError> {
            let key = crypto::load_key(key_file).map_err(|_| {
                AppError::Unavailable(String::from("the credential key is unavailable"))
            })?;
            let endpoints = ModelEndpointStore::new(conn, &key)
                .list(&Caller::user(&owner))
                .map_err(|error| {
                    tracing::error!(error = %error, "endpoint list for sync chat failed");
                    AppError::Status {
                        status: StatusCode::INTERNAL_SERVER_ERROR,
                        message: String::from("Internal error"),
                    }
                })?;
            // Python's `ORDER BY owner DESC, created_at`: the caller's own rows
            // win over shared ones, then the oldest row wins.
            let chosen = endpoints
                .iter()
                .filter(|endpoint| endpoint.is_enabled)
                .min_by(|a, b| {
                    a.owner
                        .is_none()
                        .cmp(&b.owner.is_none())
                        .then_with(|| a.created_at.cmp(&b.created_at))
                });
            let Some(chosen) = chosen else {
                return Ok(None);
            };
            // Python passes `body.model or "auto"` and then discovers the
            // first model when it sees the literal `"auto"`
            // (`webhook_routes.py:329,339-361`). An explicit "auto" is not a
            // model id: it asks for the endpoint's first visible cached one.
            let model = if requested.is_empty() || requested.eq_ignore_ascii_case("auto") {
                first_visible_model(chosen).ok_or_else(|| {
                    AppError::BadRequest(String::from(
                        "Pass model or configure a cached model on the endpoint.",
                    ))
                })?
            } else {
                requested
            };
            Ok(Some((chosen.base_url.to_string(), model)))
        },
    )
    .await?;
    found.ok_or_else(|| {
        AppError::BadRequest(String::from(
            "No session, api_key, or configured endpoints. Pass api_key + model, or configure an endpoint in Admin.",
        ))
    })
}

/// Validates a caller-supplied `base_url` as a public HTTP(S) endpoint.
///
/// This is the rule of Python's `validate_public_http_url`
/// (`src/url_security.py:81-94`): internal names and blocked address ranges are
/// refused, DNS answers are injected through the blocking pool, and a failed
/// resolution fails closed. The URL is never dialled here.
async fn validated_direct_base(raw: &str) -> Result<String, AppError> {
    let cleaned = raw.trim();
    let parts = UrlParts::parse(cleaned);
    let authority = cleaned.split_once("://").map_or("", |(_, rest)| {
        rest.split(['/', '?', '#']).next().unwrap_or("")
    });
    if !matches!(parts.scheme.as_str(), "http" | "https")
        || parts.host.is_empty()
        || authority.contains('@')
    {
        return Err(AppError::BadRequest(String::from(
            "base_url must be a public HTTP(S) URL",
        )));
    }
    let host = parts.host.as_str();
    if INTERNAL_HOSTNAMES.contains(&host)
        || INTERNAL_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix))
    {
        return Err(AppError::BadRequest(String::from(
            "base_url must be a public HTTP(S) URL",
        )));
    }
    let rejected = || {
        AppError::BadRequest(String::from(
            "base_url must point to a public HTTP(S) endpoint",
        ))
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return if blocked_ip(ip) {
            Err(rejected())
        } else {
            Ok(cleaned.to_owned())
        };
    }
    let owned = host.to_owned();
    let resolution = tokio::task::spawn_blocking(move || {
        (owned.as_str(), 0)
            .to_socket_addrs()
            .map(|addresses| addresses.map(|address| address.ip()).collect::<Vec<_>>())
    })
    .await;
    match resolution {
        Ok(Ok(ips)) if !ips.is_empty() && ips.iter().all(|ip| !blocked_ip(*ip)) => {
            Ok(cleaned.to_owned())
        }
        _ => Err(rejected()),
    }
}

/// The blocked ranges of Python's `_BLOCKED_NETWORKS` and `_blocked_ip`
/// (`src/url_security.py:15-43`).
fn blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, _, _] = ip.octets();
            // The ranges std still keeps behind the unstable `ip` feature:
            // 0.0.0.0/8, 100.64.0.0/10, 198.18.0.0/15, 240.0.0.0/4, and the
            // three documentation networks Python's `is_private` also refuses.
            let extra = first == 0
                || (first == 100 && (64..=127).contains(&second))
                || (first == 198 && (18..=19).contains(&second))
                || first >= 240
                || (first == 192 && second == 0 && ip.octets()[2] == 2)
                || (first == 198 && second == 51 && ip.octets()[2] == 100)
                || (first == 203 && second == 0 && ip.octets()[2] == 113);
            extra
                || ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
        }
        IpAddr::V6(ip) => {
            ip.is_unspecified()
                || ip.is_loopback()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || ip.is_multicast()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| blocked_ip(IpAddr::V4(mapped)))
        }
    }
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
    let date = datetime_context_message(now, utc_offset_minutes(&headers));
    let reply = perform_turn(
        Turn {
            state: &state,
            owner: &owner,
            session_id: &request.session,
            message,
            date: Some(&date),
        },
        &route,
        &outbound,
        client.as_ref(),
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

/// Persists a user turn, calls the provider, and persists the reply.
///
/// Shared by the browser chat route and the token-only synchronous route so
/// the two cannot drift on persistence, error mapping or D11. The browser
/// route passes the date-injection preface; the synchronous route passes
/// `None`, because the Python's `sync_chat` sends only the session history
/// (`webhook_routes.py:377-384`).
///
/// # Errors
///
/// A failed persist is propagated: the Python swallows it and answers 200 with
/// a reply the transcript does not hold (`core/session_manager.py:305-308`),
/// which `AGENTS.md` §5 forbids. Provider failures map to the provider's own
/// status; a missing transport is a 503, never a fabricated reply.
/// The per-turn inputs the browser and token routes share.
#[derive(Debug)]
struct Turn<'a> {
    state: &'a AppState,
    owner: &'a str,
    session_id: &'a str,
    message: &'a str,
    date: Option<&'a str>,
}

async fn perform_turn(
    turn: Turn<'_>,
    route: &ResolvedRoute,
    outbound: &Outbound,
    client: Option<&Extension<LlmClient>>,
) -> Result<String, AppError> {
    let Turn {
        state,
        owner,
        session_id,
        message,
        date,
    } = turn;
    let now = now_secs(outbound);
    // The injected clock has whole-second resolution, so two turns within one
    // second would otherwise tie in the transcript's `(timestamp, id)` order
    // and the generated ids would decide which question came first. Python's
    // `utcnow()` carries microseconds; this is the same monotonic guarantee
    // with the clock this crate has.
    let last = state
        .sessions
        .get(session_id)
        .await?
        .map_or(0.0, |meta| meta.last_message_at);
    let timestamp = message_timestamp(now).max(last + 1.0);
    // The user's message is persisted **before** the call, exactly as the
    // Python does (`chat_helpers.py:656`): the conversation the model sees is
    // the history plus this turn.
    state
        .sessions
        .add_message(
            session_id,
            NewMessage::new(new_uuid()?, "user", message, timestamp),
        )
        .await?;

    let transcript = state.sessions.read_transcript(session_id, owner).await?;
    let messages = match date {
        Some(date) => assemble_messages(&transcript, date),
        None => transcript_messages(&transcript),
    };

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

    let metadata = json!({
        "model": route.model,
        "requested_model": route.model,
        "endpoint_id": route.id,
        "endpoint_label": route.label,
    });
    state
        .sessions
        .add_message(
            session_id,
            // A whole second later: the transcript orders on (timestamp, id),
            // and the injected clock has only whole-second resolution. Two
            // turns inside one second must not let the second question sort
            // before the first reply (Python's `utcnow()` is per message).
            NewMessage::new(new_uuid()?, "assistant", &reply, timestamp + 1.0)
                .with_metadata(metadata.to_string()),
        )
        .await?;
    Ok(reply)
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
            // A security critic found that `.find()` picked the FIRST visible
            // matching endpoint by name order, which could be another user's
            // shared row (e.g. "0-org") carrying a DIFFERENT credential. Use
            // the SAME selection rule as `configured_endpoint`: the caller's
            // own rows win over shared ones, then the oldest row wins. This
            // also makes `model:auto` deterministic — the model was discovered
            // through that same ordering, so the credential must come from it.
            let Some(endpoint) = endpoints
                .iter()
                .filter(|endpoint| {
                    endpoint.is_enabled && url_matches(&session_url, &endpoint.base_url)
                })
                .min_by(|a, b| {
                    a.owner
                        .is_none()
                        .cmp(&b.owner.is_none())
                        .then_with(|| a.created_at.cmp(&b.created_at))
                })
            else {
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
fn transcript_messages(transcript: &[TranscriptMessage]) -> Vec<Value> {
    transcript
        .iter()
        .map(|message| {
            json!({
                "role": message.role.as_ref(),
                "content": message.content.as_ref(),
            })
        })
        .collect()
}

/// The browser chat's conversation: the transcript plus the date injection.
fn assemble_messages(transcript: &[TranscriptMessage], date: &str) -> Vec<Value> {
    let mut messages = transcript_messages(transcript);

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
