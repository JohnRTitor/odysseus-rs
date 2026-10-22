//! The session HTTP routes.
//!
//! Ports `routes/session_routes.py` — eighteen handlers under one `/api` prefix
//! — to Axum. The Python file is 1386 lines; this one is longer per handler
//! because the Rust port states the rules it relies on instead of inheriting
//! them from a global.
//!
//! # The rule every handler here exists to enforce
//!
//! **A session belongs to one account, and a caller may only reach their own
//! sessions plus the shared ones.** A session that belongs to somebody else is
//! a **404, never a 403**: a 403 would confirm that the row exists, which is a
//! row-existence oracle (`AGENTS.md` §7). The Python's `_verify_session_owner`
//! (`session_routes.py:104-130`) draws the same line.
//!
//! The *list* is scoped by the store — [`SessionStore::list`] filters on the
//! owner, and the route does not second-guess it. A *single* session is
//! checked against the owner the row carries, with the same rule the store
//! applies to a shared row: a null owner is visible to everybody
//! ([`owner_matches`]). Nothing here writes SQL to filter sessions.
//!
//! A bearer `ody_…` token resolves to the account it was minted for, never to
//! the `"api"` pseudo-user: [`AuthContext::effective_user`] does that, and every
//! handler here goes through it. A delegated credential is additionally held to
//! the `chat` scope, because the Python mounts the whole session router behind
//! `Depends(require_chat_api_token_scope)` (`session_routes.py:134-138`).
//!
//! # The endpoints
//!
//! | Method | Path | Python |
//! |---|---|---|
//! | GET | `/api/sessions` | `list_sessions` |
//! | POST | `/api/session` | `create_session` |
//! | PATCH | `/api/session/{sid}` | `rename_session` |
//! | DELETE | `/api/session/{sid}` | `delete_session` |
//! | POST | `/api/session/{sid}/delete` | `delete_session_beacon` |
//! | POST | `/api/sessions/bulk-delete` | `bulk_delete_sessions` |
//! | DELETE | `/api/sessions/all` | `delete_all_sessions` (admin) |
//! | POST | `/api/session/{sid}/archive` | `archive_session` |
//! | POST | `/api/session/{sid}/unarchive` | `unarchive_session` |
//! | GET | `/api/sessions/archived` | `list_archived_sessions` |
//! | GET | `/api/session/{sid}/export` | `export_session` |
//! | POST | `/api/sessions/save` | `sessions_save_now` (a documented no-op) |
//! | POST | `/api/session/{sid}/important` | `mark_session_important` |
//! | POST | `/api/session/{sid}/inject_messages` | `inject_messages` |
//! | GET | `/api/session/{sid}/context_info` | `get_context_info` |
//! | POST | `/api/session/openai` | **501** — see below |
//! | POST | `/api/session/{sid}/compact` | **501** — see below |
//! | POST | `/api/sessions/auto-sort` | **501** — see below |
//!
//! # The routes that are deliberately not implemented
//!
//! Three routes answer **501 Not Implemented** with the reason, rather than
//! pretending to have done the work (`AGENTS.md` N2):
//!
//! * `POST /api/session/{sid}/compact` summarises a transcript with a model
//!   call, and `odysseus-llm` has no client to make one with;
//! * `POST /api/sessions/auto-sort` files sessions into folders with a model
//!   call, for the same reason;
//! * `POST /api/session/openai` needs a server-side OpenAI credential *and* a
//!   place to keep a per-session credential, and the store has neither.
//!
//! `GET /api/session/{sid}/context_info` is implemented, but it reports an
//! unknown context length: the Python asks the provider
//! (`src/model_context.py`, 520 lines with its own HTTP client and cache), and
//! that reader is not ported. An unknown length is answered as `null`, which is
//! what the Python answers when it cannot reach the endpoint either.
//!
//! # The export is the sharp edge
//!
//! `GET /api/session/{sid}/export` puts attacker-influenced text — the
//! session's name — into a response *header*. Two sanitisers apply, and both
//! are ports:
//!
//! * [`safe_export_stem`] is the Python's `re.sub(r'[^\w\-_]', '_', name)`
//!   (`session_routes.py:854`), used for the default filename;
//! * [`sanitize_export_filename`] is the Python's `_sanitize_export_filename`
//!   (`session_routes.py:27-31`), used for a caller-supplied `filename`.
//!
//! The Python's second sanitiser keeps `.` and so lets `..` through. A file
//! called `..` is a path component with a meaning, so this port additionally
//! collapses runs of dots — the hardening is documented at the function.
//!
//! # Bodies: JSON *or* form-encoded
//!
//! The Python's session routes take `Form(...)` fields and its own JavaScript
//! posts `FormData`. [`Body`] accepts the form encoding *and* JSON, so a
//! client written against either contract works. The two routes whose Python
//! counterpart reads `await request.json()` — `bulk-delete` and
//! `inject_messages` — take JSON only, because their payload is a list.
//!
//! # What the store does not have yet
//!
//! Four operations the routes need are missing from `odysseus-store`:
//!
//! * a way to read a session's **transcript** — the exporters cannot invent
//!   one, and an export with no messages would be a lie about the content;
//! * a way to set a session's **folder** and its **model and endpoint** — a
//!   `PATCH` that silently ignored them would be a silent failure;
//! * the **token total** and the **document and image flags** the session list
//!   carries;
//! * the `owner IS NULL` ("shared") arm of the owner filter.
//!
//! The first three are implemented in [`store_gap`] below, against the store's
//! own connection helper, so the routes are complete rather than half-ported.
//! Every statement there is parameterised, and the section is marked for a
//! move into `odysseus-store` — the store owns the schema, and a second copy of
//! a query in the transport layer is how the two drift apart.
//!
//! The fourth is **not** a gap, and the distinction matters. The Python's
//! session list route (`routes/session_routes.py`) calls
//! `session_manager.get_sessions_for_user(user)`, which filters the in-memory
//! cache with `s.owner == username` — **strictly equal**, so a shared
//! (null-owner) session does not appear in it. [`SessionStore::list`] filters on
//! `owner = ?1` alone, which is the same rule.
//!
//! The `owner_filter` helper in `src/auth_helpers.py` does include the
//! `owner IS NULL` arm, but that helper is used for *model endpoints*
//! (`src/endpoint_resolver.py`, `src/agent_tools/`), not for the session list.
//! Widening `SessionStore::list` to `owner = ?1 OR owner IS NULL` would therefore
//! make the Rust list DIVERGE from the Python's — a shared session would appear in
//! the list where the Python's would not. The two filters are easy to confuse
//! because they are near-identical in shape, so the difference is recorded here.
//!
//! A shared session is still reachable by id, because the per-session check
//! applies the same rule the store applies to a shared row.
//!
//! Two more gaps are outside this port entirely:
//!
//! * the **model check** on `POST /api/session` needs an HTTP client, and
//!   `odysseus-web` carries none — so a session can only be created with
//!   `skip_validation=true`, and the probe answers 503 with the reason;
//! * the **per-session credential** (`api_key`) has nowhere to live: the store
//!   has no writer for the `sessions.headers` column, so the route answers 501
//!   rather than accepting a credential it would drop.

use {
    axum::{
        Json, Router,
        extract::{Extension, Form, FromRequest, Path, Query, Request, State},
        http::{HeaderValue, StatusCode, header},
        response::{IntoResponse, Response},
        routing::{delete, get, patch, post},
    },
    odysseus_store::{
        Store, StoreError,
        model_endpoints::{Caller, Discovery, ModelEndpointStore, discover_models},
        sessions::{NewMessage, NewSession, SessionError, SessionMeta, SessionStore},
    },
    serde::{Deserialize, Serialize, de::DeserializeOwned},
    std::{collections::BTreeMap, fmt::Write as _, net::SocketAddr, sync::Arc, time::Duration},
};

use crate::{
    AppState,
    error::AppError,
    identity::{AuthContext, BypassConfig, owner_matches},
    routes::{HttpTransport, Outbound},
};

/// The scope a bearer token must carry to reach the session routes.
///
/// The Python mounts the whole session router behind
/// `Depends(require_chat_api_token_scope)` (`session_routes.py:134-138`), so
/// every route under it demands the `chat` scope of a delegated credential.
/// A browser session is unaffected.
const CHAT_SCOPE: &str = "chat";

/// The name prefix of a blind-compare helper session.
///
/// `COMPARE_SESSION_PREFIX` (`session_routes.py:37`). Such a session's model
/// must never surface in the list: otherwise a blind comparison can be
/// de-anonymised before the user votes (issue #1285).
const COMPARE_SESSION_PREFIX: &str = "[CMP] ";

/// Names the session list hides.
///
/// `_HIDDEN_SYSTEM_SESSION_NAMES` (`session_routes.py:205-213`): the sessions
/// the background tasks create for themselves.
const HIDDEN_SYSTEM_SESSION_NAMES: [&str; 7] = [
    "[Task] Chat Sessions Tidy",
    "[Task] Documents Tidy",
    "[Task] Memory Tidy",
    "[Task] Research Tidy",
    "[Task] Email Mark Boundaries",
    "[Task] Email Tags",
    "[Task] Skills Audit",
];

/// The ephemeral names the session list hides.
///
/// `list_sessions` skips a session named `Nobody` or `Incognito`
/// (`session_routes.py:353-355`): they are scratch conversations, not chats.
const HIDDEN_EPHEMERAL_NAMES: [&str; 2] = ["Nobody", "Incognito"];

/// The file name of the Fernet key, from `DATA_MIGRATION.md` §6.
///
/// A registered model endpoint's credential is sealed with this key, so
/// resolving an endpoint id needs the key file even when the read itself never
/// decrypts anything.
const CREDENTIAL_KEY_FILE: &str = ".app_key";

/// Where the generated images live, relative to the data directory.
///
/// `GENERATED_IMAGES_DIR` (`src/constants.py:49`). The image sweep is skipped
/// when the directory does not exist — see [`delete_owned_session`].
const GENERATED_IMAGES_DIR: &str = "generated_images";

/// The longest export file name the Python's sanitiser allows.
///
/// `_sanitize_export_filename` truncates to 128 characters
/// (`session_routes.py:31`).
const MAX_EXPORT_FILENAME: usize = 128;

/// Model-id fragments that mark a model as unusable for a conversation.
///
/// `_NON_CHAT` (`session_routes.py:432-433`). Endpoints list embedding, tts
/// and moderation models first, and those cannot hold a conversation.
const NON_CHAT_MODEL_MARKERS: [&str; 8] = [
    "text-embedding",
    "embedding",
    "tts-",
    "whisper",
    "text-moderation",
    "moderation-",
    "dall-e",
    "rerank",
];

/// The metadata keys the server owns and a caller may not write.
///
/// `_SERVER_OWNED_METADATA_KEYS` (`src/tool_approval_scopes.py:68-71`). Both
/// are read back as authority, so a client-supplied blob must not be able to
/// plant them in a transcript.
const SERVER_OWNED_METADATA_KEYS: [&str; 2] =
    ["tool_events", "_tool_approval_chat_session_granted"];

/// Mount every session route.
///
/// Returns `Router<AppState>` without calling `with_state`, so the caller can
/// merge it into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/sessions", get(list_sessions))
        .route("/api/sessions/archived", get(list_archived_sessions))
        .route("/api/sessions/bulk-delete", post(bulk_delete_sessions))
        .route("/api/sessions/save", post(sessions_save_now))
        .route("/api/sessions/auto-sort", post(auto_sort_sessions))
        .route("/api/sessions/all", delete(delete_all_sessions))
        .route("/api/session", post(create_session))
        .route("/api/session/openai", post(create_session_openai))
        .route(
            "/api/session/{sid}",
            patch(rename_session).delete(delete_session),
        )
        .route("/api/session/{sid}/archive", post(archive_session))
        .route("/api/session/{sid}/unarchive", post(unarchive_session))
        .route("/api/session/{sid}/delete", post(delete_session_beacon))
        .route("/api/session/{sid}/important", post(mark_session_important))
        .route("/api/session/{sid}/inject_messages", post(inject_messages))
        .route("/api/session/{sid}/compact", post(compact_session))
        .route("/api/session/{sid}/export", get(export_session))
        .route("/api/session/{sid}/context_info", get(context_info))
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// The account the request acts as, and the scope a delegated credential needs.
///
/// # Errors
///
/// [`AppError::Forbidden`] when a bearer token does not carry [`CHAT_SCOPE`] or
/// has no owner, and [`AppError::Unauthenticated`] when the request carries no
/// identity at all.
///
/// An **empty** owner means single-user mode: the loopback bypass the auth gate
/// grants when `LOCALHOST_BYPASS` is on. The Python's `effective_user` returns
/// `None` in the same situation, and its owner filters treat an absent owner as
/// "every row" (`auth_helpers.py:195-196`).
fn owner_of(context: &AuthContext) -> Result<String, AppError> {
    context.require_api_token_scope_named(CHAT_SCOPE)?;
    Ok(context.effective_user().unwrap_or_default().to_owned())
}

/// The identity the request carries, or a 401.
///
/// # Errors
///
/// [`AppError::Unauthenticated`] when the auth gate did not run — which happens
/// only on the unauthenticated router, or on a request the gate let through
/// without an identity.
fn context_of(auth: Option<&Extension<AuthContext>>) -> Result<&AuthContext, AppError> {
    auth.map(|extension| &extension.0)
        .ok_or(AppError::Unauthenticated)
}

/// Reads a session the caller may touch.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session does not exist **or** belongs
/// to somebody else — the two are the same answer on purpose. A 403 would
/// confirm the row exists (`AGENTS.md` §7).
async fn owned_session(
    store: &SessionStore,
    owner: &str,
    session_id: &str,
) -> Result<SessionMeta, AppError> {
    let Some(meta) = store.get(session_id).await.map_err(session_failure)? else {
        return Err(no_such_session(session_id));
    };
    // An empty stored owner means the row is shared: `owner_matches` treats a
    // null owner as visible to everybody, which is the same rule the Python's
    // `owner_filter` applies to a shared row (`auth_helpers.py:197-198`).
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

/// Maps a store-level session failure onto a transport error.
///
/// `AppError` has no `From<SessionError>`, and the error module is not this
/// module's to change, so the conversion happens here. A session failure is
/// always a database failure, and a database failure is a 500.
fn session_failure(error: SessionError) -> AppError {
    match error {
        SessionError::Db(store) => AppError::Store(store),
    }
}

/// Whether `user` holds the administrator flag.
///
/// A delegated credential never does, even when its owner is an administrator:
/// a token is handed to somebody else, and the gate must not hand that
/// somebody the owner's authority (`AGENTS.md` §7). The Python draws the same
/// line in `_current_user_is_admin` (`session_routes.py:140-152`).
async fn is_admin(state: &AppState, context: &AuthContext, user: &str) -> bool {
    if context.is_delegated() || user.is_empty() {
        return false;
    }
    matches!(state.is_admin(user).await, Ok(true))
}

/// The current time in Unix seconds, from the injected clock.
///
/// The clock is injected rather than read from the wall so a route test never
/// depends on when it ran (`AGENTS.md` §11).
fn now(outbound: &Outbound) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "f64 holds integers exactly up to 2^53; a Unix timestamp reaches that in the year 287396"
    )]
    let seconds = outbound.clock.now_secs() as f64;
    seconds
}

// ---------------------------------------------------------------------------
// Listing
// ---------------------------------------------------------------------------

/// One session, as the sidebar list carries it.
///
/// The field names are the Python's (`session_routes.py:340-351`), so a client
/// written against the Python's response reads the same keys.
#[expect(
    clippy::struct_excessive_bools,
    reason = "the wire format is the Python's: five independent flags, each of which is a fact about the session"
)]
#[derive(Debug, Serialize)]
pub struct SessionListItem {
    /// Primary key.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The model, blanked for a blind-compare helper session.
    pub model: String,
    /// The endpoint the session talks to.
    pub endpoint_url: String,
    /// Whether retrieval-augmented generation is on.
    pub rag: bool,
    /// Whether the session is archived.
    pub archived: bool,
    /// The folder the session is filed under, if any.
    pub folder: Option<String>,
    /// Input and output tokens, summed.
    pub total_tokens: i64,
    /// Whether the user pinned the session.
    pub is_important: bool,
    /// Creation time, ISO-8601 in UTC.
    pub created_at: Option<String>,
    /// Last update time, ISO-8601 in UTC.
    pub updated_at: Option<String>,
    /// Time of the last message, ISO-8601 in UTC.
    pub last_message_at: Option<String>,
    /// Whether the session has an active document with content.
    pub has_documents: bool,
    /// Whether the session has a gallery image.
    pub has_images: bool,
    /// The conversation mode.
    pub mode: Option<String>,
    /// The authoritative message count.
    pub message_count: i64,
}

/// `GET /api/sessions` — the caller's sessions.
///
/// Owner-scoped: the store's own filter decides what the caller may see, and
/// this handler does not second-guess it. The Python's `list_sessions` builds
/// the same list from the session manager plus four enrichment queries; the
/// enrichment is one query here (see [`store_gap`]).
///
/// # Errors
///
/// [`AppError::Unauthenticated`] when the request carries no identity, and
/// [`AppError::Forbidden`] when a bearer token lacks [`CHAT_SCOPE`].
pub async fn list_sessions(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<SessionListItem>>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);

    let sessions = store.list(&owner).await.map_err(session_failure)?;
    let flags = store_gap::enrich(&state.store, &sessions).await?;

    let items = sessions
        .iter()
        .filter(|meta| !meta.archived)
        .filter(|meta| !is_hidden_name(&meta.name))
        .map(|meta| {
            let flag = flags.get(meta.id.as_ref()).copied().unwrap_or_default();
            SessionListItem {
                id: meta.id.to_string(),
                name: meta.name.to_string(),
                model: public_model(&meta.name, &meta.model),
                endpoint_url: meta.endpoint_url.to_string(),
                rag: meta.rag,
                archived: meta.archived,
                folder: non_empty(&meta.folder),
                total_tokens: flag.total_tokens,
                is_important: meta.is_important,
                created_at: Some(iso_utc(meta.created)),
                updated_at: Some(iso_utc(meta.updated)),
                last_message_at: (meta.last_message_at > 0.0)
                    .then(|| iso_utc(meta.last_message_at)),
                has_documents: flag.has_documents,
                has_images: flag.has_images,
                mode: non_empty(&meta.mode),
                message_count: meta.message_count,
            }
        })
        .collect();

    Ok(Json(items))
}

/// Whether the session list hides this name.
///
/// Two sets: the ephemeral pair (`Nobody`, `Incognito`) and the background
/// tasks' own sessions. The Python applies both in the list comprehension at
/// `session_routes.py:353-355`.
fn is_hidden_name(name: &str) -> bool {
    let trimmed = name.trim();
    HIDDEN_EPHEMERAL_NAMES.contains(&trimmed) || HIDDEN_SYSTEM_SESSION_NAMES.contains(&trimmed)
}

/// The model a session list entry may show.
///
/// Blank for a blind-compare helper session: the Compare UI tracks the models
/// client-side, so hiding the real one costs the sidebar nothing and stops a
/// blind comparison from being de-anonymised before the user votes (issue
/// #1285). Ported from `_public_model` (`session_routes.py:40-48`).
fn public_model(name: &str, model: &str) -> String {
    if name.starts_with(COMPARE_SESSION_PREFIX) {
        return String::new();
    }
    model.to_owned()
}

/// An empty string as `None`.
///
/// The columns the Python treats as nullable are read as an empty string by
/// the store, so "unset" and "set to the empty string" are the same value on
/// the way in and have to be told apart on the way out.
fn non_empty(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

// ---------------------------------------------------------------------------
// Creating
// ---------------------------------------------------------------------------

/// The body of `POST /api/session`.
///
/// The Python's fields are all strings (`session_routes.py:359-368`); a JSON
/// client may send the booleans as booleans, so [`Flag`] accepts either.
#[derive(Debug, Default, Deserialize)]
pub struct CreateSessionForm {
    /// The session's display name.
    #[serde(default)]
    pub name: String,
    /// The endpoint URL, for an administrator.
    #[serde(default)]
    pub endpoint_url: String,
    /// The model to use.
    #[serde(default)]
    pub model: String,
    /// Whether retrieval-augmented generation is on.
    #[serde(default)]
    pub rag: Option<Flag>,
    /// Whether to trust the caller and skip the model check.
    #[serde(default)]
    pub skip_validation: Option<Flag>,
    /// A credential for a custom endpoint.
    #[serde(default)]
    pub api_key: Option<String>,
    /// The id of a registered model endpoint.
    #[serde(default)]
    pub endpoint_id: Option<String>,
}

/// The body of a created session.
///
/// The Python's `SessionResponse` (`src/request_models.py:123-127`).
#[derive(Debug, Serialize)]
pub struct SessionCreated {
    /// The new session's id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// The model it will use.
    pub model: String,
    /// Whether retrieval-augmented generation is on.
    pub rag: bool,
    /// Always false: a session starts unarchived.
    pub archived: bool,
}

/// `POST /api/session` — create a session.
///
/// # Errors
///
/// [`AppError::Forbidden`] when a delegated credential supplies endpoint
/// credentials or asks to skip the model check (`session_routes.py:173-186`),
/// or when a non-administrator names a raw endpoint URL instead of a registered
/// endpoint (`session_routes.py:155-170`); [`AppError::BadRequest`] when the
/// endpoint or the model cannot be resolved; and **501** when the caller
/// supplies an endpoint credential the store cannot persist, or when the model
/// check needs a network the process does not have.
pub async fn create_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    body: Body<CreateSessionForm>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let form = body.0;

    let skip_validation = form.skip_validation.is_some_and(Flag::is_true);
    let api_key = form
        .api_key
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned();

    // A delegated credential may not hand the server a credential or ask it to
    // stop checking the model. The Python refuses both with the same message.
    if context.is_delegated() && (skip_validation || !api_key.is_empty()) {
        return Err(AppError::Forbidden(String::from(
            "API tokens cannot supply endpoint credentials or skip endpoint validation",
        )));
    }

    // A per-session credential cannot be stored: the store has no writer for
    // the `sessions.headers` column, and the credential would be lost the
    // moment the process restarted — which is exactly what the Python's
    // `save_sessions()` no-op already does to it.
    if !api_key.is_empty() {
        return Ok(not_implemented(
            "per-session endpoint credentials are not stored by this build; \
             register a model endpoint and pass its endpoint_id instead",
        ));
    }

    // The endpoint. A registered endpoint is looked up owner-scoped; a raw URL
    // is an administrator's privilege, because it makes the server dial
    // whatever host the request names.
    let endpoint_id = form
        .endpoint_id
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut endpoint_url = form.endpoint_url.trim().to_owned();
    if !endpoint_id.is_empty() {
        endpoint_url = resolve_endpoint(&state, &owner, &endpoint_id).await?;
    } else if !endpoint_url.is_empty()
        && !owner.is_empty()
        && !is_admin(&state, context, &owner).await
    {
        return Err(AppError::Forbidden(String::from(
            "Choose a registered model endpoint",
        )));
    }

    if endpoint_url.is_empty() && !skip_validation {
        return Err(AppError::BadRequest(String::from(
            "endpoint_url is required (choose from /api/models)",
        )));
    }

    let model =
        match resolve_model(&outbound, &endpoint_url, form.model.trim(), skip_validation).await {
            Ok(model) => model,
            Err(ModelFailure::Unreachable(message)) => return Err(AppError::BadRequest(message)),
            Err(ModelFailure::NoTransport) => {
                return Ok(unavailable(
                    "this server cannot reach a model endpoint: it has no HTTP client yet, \
                 so the model cannot be checked",
                ));
            }
            Err(ModelFailure::Failed) => {
                return Err(AppError::Status {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    message: String::from("Internal error"),
                });
            }
        };

    let rag = form.rag.is_some_and(Flag::is_true);
    let session_id = new_uuid()?;
    let store = session_store(&state);
    store
        .create(NewSession {
            id: session_id.clone(),
            name: form.name.clone(),
            endpoint_url: endpoint_url.clone(),
            model: model.clone(),
            owner: owner.clone(),
            rag,
            now: now(&outbound),
        })
        .await
        .map_err(session_failure)?;

    Ok(Json(SessionCreated {
        id: session_id,
        name: form.name,
        model,
        rag,
        archived: false,
    })
    .into_response())
}

/// The base URL of a registered model endpoint.
///
/// Owner-scoped: an endpoint that belongs to somebody else is not found, and a
/// disabled endpoint is refused — the Python checks both
/// (`session_routes.py:380-399`).
///
/// # Errors
///
/// [`AppError::BadRequest`] when the endpoint does not exist, is disabled, or is
/// not the caller's.
async fn resolve_endpoint(
    state: &AppState,
    owner: &str,
    endpoint_id: &str,
) -> Result<String, AppError> {
    let data_dir = state.store.data_dir()?;
    let key = endpoint_id.to_owned();
    let owner = owner.to_owned();
    let endpoint = odysseus_store::blocking::with_conn(
        (*state.store).clone(),
        move |conn| -> Result<Option<(String, bool)>, EndpointLookupError> {
            let key_bytes = odysseus_store::crypto::load_key(data_dir.join(CREDENTIAL_KEY_FILE))
                .map_err(StoreError::Crypto)?;
            let store = ModelEndpointStore::new(conn, &key_bytes);
            // In single-user mode there is no owner to filter by, so the lookup
            // is unscoped — the Python skips its owner filter when the user is
            // absent (`session_routes.py:390-391`).
            let found = if owner.is_empty() {
                store.get_unscoped(&key)
            } else {
                store.get(&Caller::user(owner.as_str()), &key)
            }
            .map_err(|error| EndpointLookupError::Endpoint(error.to_string()))?;
            Ok(found.map(|endpoint| (endpoint.base_url.to_string(), endpoint.is_enabled)))
        },
    )
    .await
    .map_err(|error| {
        tracing::error!(error = %error, "model endpoint lookup failed");
        AppError::Status {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: String::from("Internal error"),
        }
    })?;

    match endpoint {
        Some((base_url, true)) => chat_url_for(&base_url),
        Some((_, false)) | None => Err(AppError::BadRequest(String::from(
            "Model endpoint no longer exists",
        ))),
    }
}

/// The chat-completions URL of a registered endpoint's base.
///
/// The Python stores `build_chat_url(normalize_base(base_url))`
/// (`session_routes.py:397`), and so does this: a session's `endpoint_url` is
/// the URL a chat request is sent to, not the base the models are listed at.
///
/// # Errors
///
/// [`AppError::BadRequest`] when the base carries a query string or a
/// fragment, which the resolver refuses rather than turning into a URL whose
/// path is not the one that was asked for.
fn chat_url_for(base_url: &str) -> Result<String, AppError> {
    let normalized = odysseus_store::model_endpoints_resolver::normalize_base(base_url);
    odysseus_store::model_endpoints_resolver::chat_url(&normalized).map_err(|error| {
        tracing::warn!(error = %error, "model endpoint base is unusable");
        AppError::BadRequest(String::from("Model endpoint no longer exists"))
    })
}

/// Why a registered model endpoint could not be read.
///
/// Its own type rather than [`EndpointError`], because the store's connection
/// helper needs an error that can absorb a [`StoreError`] — a connection
/// failure — and the endpoint store's own error cannot.
#[derive(Debug, thiserror::Error)]
enum EndpointLookupError {
    /// The database could not be reached.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The endpoint store refused the read.
    #[error("model endpoint read failed: {0}")]
    Endpoint(String),
}

/// The model a new session will use.
///
/// The Python probes the endpoint's model list (`session_routes.py:436-458`):
/// with no model it picks the first *chat* model, and with one it insists the
/// server knows the name.
///
/// # Errors
///
/// [`ModelFailure::Unreachable`] when the endpoint cannot be reached or does
/// not know the model — the Python answers 400 for both — and
/// [`ModelFailure::NoTransport`] when the process has no way to reach an
/// endpoint at all, which is the state of the port today because
/// `odysseus-web` carries no HTTP client (`AGENTS.md` §12.3).
async fn resolve_model(
    outbound: &Outbound,
    endpoint_url: &str,
    requested: &str,
    skip_validation: bool,
) -> Result<String, ModelFailure> {
    if skip_validation {
        // The Python's `skip_validation` path: trust the caller, do not probe.
        return Ok(requested.to_owned());
    }

    // "This server cannot reach anything" and "that server refused" are
    // different failures, and the client can act on only one of them.
    if !outbound.transport.is_available() {
        return Err(ModelFailure::NoTransport);
    }

    let transport = Arc::clone(&outbound.transport);
    let base_url = endpoint_url.to_owned();
    let models = odysseus_store::blocking::spawn_blocking(move || {
        discover_models(
            &TransportAdapter {
                transport: transport.as_ref(),
            },
            &base_url,
            None,
            Duration::from_secs(3),
        )
    })
    .await
    .map_err(|error| {
        tracing::error!(error = %error, "model probe task failed");
        ModelFailure::Failed
    })?
    .map_err(|error| {
        tracing::error!(error = %error, "model probe failed");
        ModelFailure::Unreachable(String::from("Cannot reach /v1/models"))
    })?;

    let ids = match models {
        Discovery::Models(ids) => ids,
        Discovery::Unsupported(_) | Discovery::Unparseable(_) | Discovery::Failed(_) => {
            return Err(ModelFailure::Unreachable(String::from(
                "Cannot reach /v1/models",
            )));
        }
    };

    if requested.is_empty() {
        // Default to the first *chat* model: endpoints list embedding, tts and
        // moderation models first, and those cannot hold a conversation.
        let chat = ids
            .iter()
            .find(|id| !is_non_chat_model(id))
            .or_else(|| ids.first());
        return chat
            .map(std::string::ToString::to_string)
            .ok_or_else(|| ModelFailure::Unreachable(String::from("Cannot reach /v1/models")));
    }

    if ids.iter().any(|id| id.as_ref() == requested) {
        return Ok(requested.to_owned());
    }
    // The Python also accepts a bare model *name* for a qualified id
    // (`session_routes.py:449-456`).
    let wanted = requested.rsplit('/').next().unwrap_or(requested);
    if let Some(found) = ids.iter().find(|id| id.rsplit('/').next() == Some(wanted)) {
        return Ok(found.to_string());
    }
    let available = ids
        .iter()
        .map(std::convert::AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(", ");
    Err(ModelFailure::Unreachable(format!(
        "Model not found at server. Available: {available}"
    )))
}

/// Why the model could not be resolved.
///
/// Its own type because the two failures map to different statuses: an
/// endpoint that cannot be reached is the caller's problem (400, as the Python
/// answers), while a process with no transport at all is ours (503).
#[derive(Debug)]
enum ModelFailure {
    /// The endpoint could not be reached, or does not know the model.
    Unreachable(String),
    /// The process has no transport to reach an endpoint with.
    NoTransport,
    /// The probe task itself failed.
    Failed,
}

/// Whether a model id is one of the kinds that cannot hold a conversation.
fn is_non_chat_model(id: &str) -> bool {
    let lower = id.to_lowercase();
    NON_CHAT_MODEL_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

/// Adapts the route's [`HttpTransport`] to the store's model transport.
///
/// The headers are dropped: the route's transport has no header parameter, and
/// an endpoint that needs a credential cannot be probed with it. That is a
/// limitation of the injected transport, not a silent success — a probe that
/// needs a credential fails, and the route reports it.
struct TransportAdapter<'a> {
    /// The transport the request was given.
    transport: &'a dyn HttpTransport,
}

impl odysseus_store::model_endpoints::ModelTransport for TransportAdapter<'_> {
    fn get(
        &self,
        url: &str,
        _headers: &BTreeMap<String, String>,
        timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        self.transport.get(url, timeout)
    }
}

// ---------------------------------------------------------------------------
// Renaming and editing
// ---------------------------------------------------------------------------

/// The body of `PATCH /api/session/{sid}`.
///
/// The Python's fields (`session_routes.py:495-501`); each is optional, and an
/// absent field is left alone.
#[derive(Debug, Default, Deserialize)]
pub struct PatchSessionForm {
    /// A new display name.
    #[serde(default)]
    pub name: Option<String>,
    /// A new folder. An empty string clears it.
    #[serde(default)]
    pub folder: Option<String>,
    /// A new model.
    #[serde(default)]
    pub model: Option<String>,
    /// A new endpoint URL.
    #[serde(default)]
    pub endpoint_url: Option<String>,
    /// The id of a registered model endpoint.
    #[serde(default)]
    pub endpoint_id: Option<String>,
}

/// What `PATCH /api/session/{sid}` changed.
///
/// Only the fields that were actually applied are present, as in the Python
/// (`session_routes.py:507-570`).
#[derive(Debug, Default, Serialize)]
pub struct PatchSessionResult {
    /// The session's id.
    pub id: String,
    /// Its new name, if it was renamed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Its new folder, if it was filed.
    ///
    /// The outer `Option` says whether the caller supplied the field at all;
    /// the inner one is the folder itself, and `None` means "no folder". The
    /// Python distinguishes the two the same way (`session_routes.py:518`):
    /// clearing a folder answers `{"folder": null}`, and a field that was not
    /// supplied is absent from the answer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder: Option<Option<String>>,
    /// Its new model, if it was switched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Its new endpoint, if it was switched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
}

/// `PATCH /api/session/{sid}` — rename, refile, or switch the model.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's,
/// [`AppError::Forbidden`] when a non-administrator names a raw endpoint URL,
/// and [`AppError::BadRequest`] when a named endpoint no longer exists.
pub async fn rename_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
    body: Body<PatchSessionForm>,
) -> Result<Json<PatchSessionResult>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let form = body.0;
    let store = session_store(&state);
    owned_session(&store, &owner, &sid).await?;

    let mut result = PatchSessionResult {
        id: sid.clone(),
        ..PatchSessionResult::default()
    };

    if let Some(name) = form.name {
        store
            .rename(&sid, &name, now(&outbound))
            .await
            .map_err(session_failure)?;
        result.name = Some(name);
    }

    if let Some(folder) = form.folder {
        let value = if folder.is_empty() {
            None
        } else {
            Some(folder.as_str())
        };
        store_gap::set_folder(&state.store, &sid, value, now(&outbound)).await?;
        result.folder = Some(value.map(str::to_owned));
    }

    // The Python switches the model only when *both* the model and the
    // endpoint are supplied (`session_routes.py:524`).
    if let (Some(model), Some(endpoint_url)) = (form.model, form.endpoint_url) {
        let endpoint_id = form
            .endpoint_id
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let mut endpoint_url = endpoint_url.trim().to_owned();
        if !endpoint_id.is_empty() {
            endpoint_url = resolve_endpoint(&state, &owner, &endpoint_id).await?;
        } else if !endpoint_url.is_empty()
            && !owner.is_empty()
            && !is_admin(&state, context, &owner).await
        {
            return Err(AppError::Forbidden(String::from(
                "Choose a registered model endpoint",
            )));
        }
        store_gap::set_model_and_endpoint(
            &state.store,
            &sid,
            &model,
            &endpoint_url,
            now(&outbound),
        )
        .await?;
        result.model = Some(model);
        result.endpoint_url = Some(endpoint_url);
    }

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Deleting
// ---------------------------------------------------------------------------

/// The body of a delete response.
#[derive(Debug, Serialize)]
pub struct StatusBody {
    /// What happened: `deleted`, `archived`, `unarchived`, …
    pub status: &'static str,
}

/// `DELETE /api/session/{sid}` — delete a session and its messages.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's. A pinned
/// session is refused with **403** and the `SESSION_STARRED` code, exactly as
/// the Python does (`session_routes.py:650-656`) — a pin is the user's "do not
/// delete this", and answering 403 here leaks nothing: the caller already owns
/// the session.
pub async fn delete_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Path(sid): Path<String>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    delete_owned_session(&state, &owner, &sid).await
}

/// `POST /api/session/{sid}/delete` — the same delete, for `sendBeacon`.
///
/// A beacon cannot carry a method other than POST, so the Python exposes the
/// delete twice (`session_routes.py:609-612`).
///
/// # Errors
///
/// The same as [`delete_session`].
pub async fn delete_session_beacon(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Path(sid): Path<String>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    delete_owned_session(&state, &owner, &sid).await
}

/// Deletes a session the caller owns.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
async fn delete_owned_session(
    state: &AppState,
    owner: &str,
    session_id: &str,
) -> Result<Response, AppError> {
    let store = session_store(state);
    let meta = owned_session(&store, owner, session_id).await?;

    // A pinned session is protected: the Python refuses the delete with a
    // machine-readable code the frontend branches on.
    if meta.is_important {
        return Ok((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({
                "error": "SESSION_STARRED",
                "message": "Unstar the session before deleting it",
            })),
        )
            .into_response());
    }

    // The image sweep needs the images directory; without it there is nothing
    // to sweep, and the store's cleanup would fail on a missing root. The
    // Python logs that failure and deletes the session anyway.
    let images = image_cleanup(state)?;
    let deleted = match images {
        Some(cleanup) => {
            store
                .delete_with_image_cleanup(session_id, &cleanup)
                .await
                .map_err(session_failure)?
                .0
        }
        None => store.delete(session_id).await.map_err(session_failure)?,
    };
    if deleted == 0 {
        return Err(no_such_session(session_id));
    }

    Ok(Json(StatusBody { status: "deleted" }).into_response())
}

/// The image cleaner for this install, when the images directory exists.
///
/// # Errors
///
/// [`AppError::Store`] when the data directory cannot be resolved.
fn image_cleanup(
    state: &AppState,
) -> Result<Option<odysseus_store::session_image_cleanup::ImageCleanup>, AppError> {
    let root = state.store.data_dir()?.join(GENERATED_IMAGES_DIR);
    if root.is_dir() {
        Ok(Some(
            odysseus_store::session_image_cleanup::ImageCleanup::new(root),
        ))
    } else {
        Ok(None)
    }
}

/// The body of `POST /api/sessions/bulk-delete`.
#[derive(Debug, Default, Deserialize)]
pub struct BulkDeleteBody {
    /// The session ids to delete.
    #[serde(default)]
    pub ids: Vec<String>,
}

/// `POST /api/sessions/bulk-delete` — delete several sessions at once.
///
/// A session the caller does not own is **skipped**, not an error: the Python
/// catches the per-id failure and counts only what it deleted
/// (`session_routes.py:614-641`). A pinned session is skipped for the same
/// reason.
///
/// # Errors
///
/// [`AppError::Unauthenticated`] when the request carries no identity.
pub async fn bulk_delete_sessions(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    body: Json<BulkDeleteBody>,
) -> Result<Json<BulkDeleteResult>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    let mut deleted = 0usize;

    for session_id in &body.ids {
        // A session that is not the caller's is simply not deleted. The
        // Python's `except Exception: pass` is reproduced here as an explicit
        // skip rather than a swallowed error (`AGENTS.md` §5).
        let Ok(meta) = owned_session(&store, &owner, session_id).await else {
            continue;
        };
        if meta.is_important {
            continue;
        }
        if store.delete(session_id).await.map_err(session_failure)? > 0 {
            deleted += 1;
        }
    }

    Ok(Json(BulkDeleteResult { deleted }))
}

/// The body of a bulk delete.
#[derive(Debug, Serialize)]
pub struct BulkDeleteResult {
    /// How many sessions were deleted.
    pub deleted: usize,
}

/// `DELETE /api/sessions/all` — delete every session.
///
/// **Administrator only.** The Python gates it with `require_admin`
/// (`session_routes.py:677-681`); a delegated credential is refused before its
/// owner is even consulted, so handing a token to somebody else never hands
/// them the owner's administrator authority (`AGENTS.md` §7).
///
/// # Errors
///
/// [`AppError::Forbidden`] when the caller is not an administrator, and
/// [`AppError::Unauthenticated`] when the request carries no identity.
pub async fn delete_all_sessions(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    peer: Option<Extension<axum::extract::ConnectInfo<SocketAddr>>>,
) -> Result<Json<DeleteAllResult>, AppError> {
    let context = context_of(auth.as_ref())?;
    // The scope check still applies to a delegated credential, which the
    // administrator gate below refuses anyway.
    owner_of(context)?;
    let bypass = BypassConfig {
        auth_disabled: false,
        localhost_bypass: state.localhost_bypass,
        is_configured: state.is_configured().await,
    };
    let is_loopback = peer
        .as_ref()
        .map(|extension| &extension.0)
        .is_some_and(|info| info.0.ip().is_loopback());
    state.require_admin(context, bypass, is_loopback).await?;

    let store = session_store(&state);
    // Every session, not just the caller's: this is the administrator's
    // "delete everything" button, and the Python deletes every row.
    let sessions = store.list("").await.map_err(session_failure)?;
    let images = image_cleanup(&state)?;
    let mut count = 0usize;
    let mut images_deleted = 0usize;

    for meta in &sessions {
        let deleted = match &images {
            Some(cleanup) => {
                let (deleted, report) = store
                    .delete_with_image_cleanup(meta.id.as_ref(), cleanup)
                    .await
                    .map_err(session_failure)?;
                images_deleted += report.rows_deactivated;
                deleted
            }
            None => store
                .delete(meta.id.as_ref())
                .await
                .map_err(session_failure)?,
        };
        count += deleted;
    }

    tracing::info!(count, images_deleted, "admin deleted all sessions");
    Ok(Json(DeleteAllResult {
        status: "deleted",
        count,
        images_deleted,
    }))
}

/// The body of `DELETE /api/sessions/all`.
#[derive(Debug, Serialize)]
pub struct DeleteAllResult {
    /// Always `deleted`.
    pub status: &'static str,
    /// How many sessions were deleted.
    pub count: usize,
    /// How many gallery images were deactivated.
    pub images_deleted: usize,
}

// ---------------------------------------------------------------------------
// Archiving
// ---------------------------------------------------------------------------

/// `POST /api/session/{sid}/archive` — archive a session.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
pub async fn archive_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
) -> Result<Json<StatusBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    owned_session(&store, &owner, &sid).await?;
    store
        .set_archived(&sid, true, now(&outbound))
        .await
        .map_err(session_failure)?;
    Ok(Json(StatusBody { status: "archived" }))
}

/// `POST /api/session/{sid}/unarchive` — restore an archived session.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
pub async fn unarchive_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
) -> Result<Json<StatusBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    owned_session(&store, &owner, &sid).await?;
    store
        .set_archived(&sid, false, now(&outbound))
        .await
        .map_err(session_failure)?;
    Ok(Json(StatusBody {
        status: "unarchived",
    }))
}

/// The query of `GET /api/sessions/archived`.
#[derive(Debug, Deserialize)]
pub struct ArchivedQuery {
    /// A case-insensitive substring of the session name.
    #[serde(default)]
    pub search: String,
    /// How many sessions to skip.
    #[serde(default)]
    pub offset: i64,
    /// How many sessions to return.
    #[serde(default)]
    pub limit: i64,
    /// `recent`, `oldest`, `most-messages` or `alpha`.
    #[serde(default)]
    pub sort: String,
    /// A case-insensitive substring of the model.
    #[serde(default)]
    pub model: String,
}

/// One archived session.
#[derive(Debug, Serialize)]
pub struct ArchivedSession {
    /// Primary key.
    pub id: String,
    /// Display name.
    pub name: String,
    /// The model it used.
    pub model: String,
    /// How many messages it holds.
    pub message_count: i64,
    /// Creation time, ISO-8601 in UTC.
    pub created_at: Option<String>,
    /// Last update time, ISO-8601 in UTC.
    pub updated_at: Option<String>,
    /// Whether the user pinned it.
    pub is_important: bool,
}

/// The body of `GET /api/sessions/archived`.
#[derive(Debug, Serialize)]
pub struct ArchivedSessionsBody {
    /// The page of sessions.
    pub sessions: Vec<ArchivedSession>,
    /// How many archived sessions the caller has in total.
    pub total: usize,
}

/// The largest page `GET /api/sessions/archived` will return.
///
/// The Python has no cap (`session_routes.py:799`); every request must be
/// bounded (`AGENTS.md` §6).
const MAX_ARCHIVED_PAGE: i64 = 200;

/// `GET /api/sessions/archived` — the archive browser.
///
/// Owner-scoped and **not** shared: the Python filters on `owner == user`
/// outright here, with no `owner IS NULL` arm
/// (`session_routes.py:804-807`), and refuses a request with no owner at all.
///
/// # Errors
///
/// [`AppError::Forbidden`] when the request carries no owner — the Python
/// answers 403 "Authentication required" here.
pub async fn list_archived_sessions(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Query(query): Query<ArchivedQuery>,
) -> Result<Json<ArchivedSessionsBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    if owner.is_empty() {
        return Err(AppError::Forbidden(String::from("Authentication required")));
    }

    let store = session_store(&state);
    let sessions = store.list(&owner).await.map_err(session_failure)?;
    let search = query.search.to_lowercase();
    let model_filter = query.model.to_lowercase();

    let mut matching = sessions
        .iter()
        .filter(|meta| meta.archived)
        .filter(|meta| search.is_empty() || meta.name.to_lowercase().contains(&search))
        .filter(|meta| model_filter.is_empty() || meta.model.to_lowercase().contains(&model_filter))
        .collect::<Vec<_>>();

    // The Python's four sorts (`session_routes.py:819-825`). An unknown sort
    // falls back to `recent`, as its `sort_map.get(sort, …)` does.
    match query.sort.as_str() {
        "oldest" => matching.sort_by(|a, b| {
            a.updated
                .partial_cmp(&b.updated)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        }),
        "most-messages" => matching.sort_by(|a, b| {
            b.message_count
                .cmp(&a.message_count)
                .then_with(|| a.id.cmp(&b.id))
        }),
        "alpha" => matching.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id))),
        _ => matching.sort_by(|a, b| {
            b.updated
                .partial_cmp(&a.updated)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        }),
    }

    let total = matching.len();
    let offset = usize::try_from(query.offset.max(0)).unwrap_or(usize::MAX);
    let limit = usize::try_from(query.limit.clamp(1, MAX_ARCHIVED_PAGE)).unwrap_or(1);
    let page = matching
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|meta| ArchivedSession {
            id: meta.id.to_string(),
            name: meta.name.to_string(),
            model: meta.model.to_string(),
            message_count: meta.message_count,
            created_at: Some(iso_utc(meta.created)),
            updated_at: Some(iso_utc(meta.updated)),
            is_important: meta.is_important,
        })
        .collect();

    Ok(Json(ArchivedSessionsBody {
        sessions: page,
        total,
    }))
}

// ---------------------------------------------------------------------------
// The important flag
// ---------------------------------------------------------------------------

/// The body of `POST /api/session/{sid}/important`.
#[derive(Debug, Default, Deserialize)]
pub struct ImportantForm {
    /// Whether the session is pinned. Defaults to true, as the Python's
    /// `Form(True)` does.
    #[serde(default)]
    pub important: Option<Flag>,
}

/// The body of a successful pin.
#[derive(Debug, Serialize)]
pub struct ImportantBody {
    /// Always `success`.
    pub status: &'static str,
    /// The flag as it was written.
    pub is_important: bool,
}

/// `POST /api/session/{sid}/important` — pin or unpin a session.
///
/// A pinned session is protected from the automatic cleanup and from deletion.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
pub async fn mark_session_important(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
    body: Body<ImportantForm>,
) -> Result<Json<ImportantBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    owned_session(&store, &owner, &sid).await?;

    let important = body.0.important.is_none_or(Flag::is_true);
    store
        .set_important(&sid, important, now(&outbound))
        .await
        .map_err(session_failure)?;
    Ok(Json(ImportantBody {
        status: "success",
        is_important: important,
    }))
}

// ---------------------------------------------------------------------------
// Injecting messages
// ---------------------------------------------------------------------------

/// The body of `POST /api/session/{sid}/inject_messages`.
#[derive(Debug, Default, Deserialize)]
pub struct InjectMessagesBody {
    /// The messages to append.
    #[serde(default)]
    pub messages: Vec<InjectedMessage>,
}

/// One message to append.
#[derive(Debug, Deserialize)]
pub struct InjectedMessage {
    /// `user`, `assistant`, `system`, or a tool name.
    pub role: String,
    /// The message body.
    pub content: String,
    /// Optional metadata blob.
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
}

/// The body of a successful injection.
#[derive(Debug, Serialize)]
pub struct InjectMessagesBodyResponse {
    /// Always true.
    pub ok: bool,
    /// How many messages were appended.
    pub count: usize,
}

/// `POST /api/session/{sid}/inject_messages` — append messages to a session.
///
/// Used by the group-chat sync. The Python checks that every referenced upload
/// is still available before writing anything (`session_routes.py:585-599`);
/// the upload subsystem does not exist in this port, so no message can name a
/// live upload and the check has nothing to check.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's, and
/// [`AppError::BadRequest`] when a message has no role or no content.
pub async fn inject_messages(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
    body: Json<InjectMessagesBody>,
) -> Result<Json<InjectMessagesBodyResponse>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    owned_session(&store, &owner, &sid).await?;

    let timestamp = now(&outbound);
    let mut count = 0usize;
    for message in &body.messages {
        if message.role.trim().is_empty() {
            return Err(AppError::BadRequest(String::from(
                "each message needs a role",
            )));
        }
        let metadata = message
            .metadata
            .as_ref()
            .map(sanitize_client_metadata)
            .and_then(|value| serde_json::to_string(&value).ok());
        store
            .add_message(
                &sid,
                NewMessage {
                    id: new_uuid()?,
                    role: message.role.clone(),
                    content: message.content.clone(),
                    metadata,
                    timestamp,
                },
            )
            .await
            .map_err(session_failure)?;
        count += 1;
    }

    Ok(Json(InjectMessagesBodyResponse { ok: true, count }))
}

/// Drops the server-owned keys from a caller-supplied metadata blob.
///
/// A port of `sanitize_client_message_metadata`
/// (`src/tool_approval_scopes.py:74-91`). The blob is written verbatim into the
/// transcript, and both dropped keys are read back as authority — so a client
/// must not be able to plant them.
fn sanitize_client_metadata(metadata: &serde_json::Value) -> serde_json::Value {
    let serde_json::Value::Object(map) = metadata else {
        return metadata.clone();
    };
    if !SERVER_OWNED_METADATA_KEYS
        .iter()
        .any(|key| map.contains_key(*key))
    {
        return metadata.clone();
    }
    serde_json::Value::Object(
        map.iter()
            .filter(|(key, _)| !SERVER_OWNED_METADATA_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Export
// ---------------------------------------------------------------------------

/// The query of `GET /api/session/{sid}/export`.
#[derive(Debug, Default, Deserialize)]
pub struct ExportQuery {
    /// `md`, `txt`, `json` or `html`. Anything else is markdown, as in the
    /// Python.
    #[serde(default)]
    pub fmt: String,
    /// A file name to use instead of the generated one.
    #[serde(default)]
    pub filename: String,
}

/// `GET /api/session/{sid}/export` — download the conversation.
///
/// Four formats, as the Python has them (`session_routes.py:842-930`): `md`,
/// `txt`, `json` and `html`. The response carries
/// `Content-Disposition: attachment` with a sanitised file name.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
pub async fn export_session(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Extension(outbound): Extension<Outbound>,
    Path(sid): Path<String>,
    Query(query): Query<ExportQuery>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    let meta = owned_session(&store, &owner, &sid).await?;
    let messages = store_gap::read_transcript(&state.store, &sid).await?;

    let timestamp = now(&outbound);
    let stem = safe_export_stem(&meta.name);
    let format = match query.fmt.as_str() {
        "json" => "json",
        "txt" => "txt",
        "html" => "html",
        _ => "md",
    };

    let (body, content_type) = match format {
        "json" => (export_json(&meta, &messages, timestamp), "application/json"),
        "txt" => (export_text(&messages), "text/plain"),
        "html" => (export_html(&meta, &messages), "text/html"),
        _ => (
            export_markdown(&meta, &messages, timestamp),
            "text/markdown",
        ),
    };

    // A caller-supplied name is sanitised; otherwise the name is generated from
    // the session's own name, which is sanitised too.
    let stamp = export_stamp(timestamp);
    let filename = if query.filename.trim().is_empty() {
        format!("conversation_{stem}_{stamp}.{format}")
    } else {
        sanitize_export_filename(query.filename.trim())
    };

    let disposition = format!("attachment; filename={filename}");
    let disposition = HeaderValue::from_str(&disposition).map_err(|_| AppError::Status {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        message: String::from("Internal error"),
    })?;

    let mut response = Response::new(axum::body::Body::from(body));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

/// The JSON export.
///
/// The shape is the Python's (`session_routes.py:860-867`): the name, the
/// model, when the export was taken, and the messages. A struct rather than a
/// map, so the keys keep the Python's order.
fn export_json(meta: &SessionMeta, messages: &[store_gap::TranscriptMessage], now: f64) -> String {
    let body = JsonExport {
        name: meta.name.to_string(),
        model: meta.model.to_string(),
        exported: iso_utc(now),
        messages: messages
            .iter()
            .map(|message| JsonExportMessage {
                role: message.role.clone(),
                content: exported_content(&message.content),
            })
            .collect(),
    };
    serde_json::to_string_pretty(&body).unwrap_or_else(|_| "{}".to_owned())
}

/// The body of the JSON export.
#[derive(Debug, Serialize)]
struct JsonExport {
    /// The session's name.
    name: String,
    /// The model it used.
    model: String,
    /// When the export was taken.
    exported: String,
    /// The transcript.
    messages: Vec<JsonExportMessage>,
}

/// One message of the JSON export.
#[derive(Debug, Serialize)]
struct JsonExportMessage {
    /// `user`, `assistant`, `system`, or a tool name.
    role: String,
    /// The body: a string, or the content blocks of a multimodal turn.
    content: serde_json::Value,
}

/// A message body as the JSON export carries it.
///
/// The Python's `m.content` is whatever the session holds: a string for an
/// ordinary turn, and a **list of content blocks** for a multimodal one
/// (`session_manager.py:39-64`). This port stores the blocks as their JSON
/// text, so the blocks are parsed back out here — the export then carries the
/// same shape the Python's does.
fn exported_content(raw: &str) -> serde_json::Value {
    let parsed = odysseus_store::msg_content::parse_msg_content(raw);
    match parsed.blocks() {
        Some(blocks) => serde_json::Value::Array(blocks.to_vec()),
        None => serde_json::Value::String(raw.to_owned()),
    }
}

/// A message body as the text exports carry it.
///
/// A port of the Python's `_content_to_text` (`session_routes.py:50-68`): a
/// multimodal turn is flattened to its text blocks, joined by newlines, and
/// anything without text becomes the empty string.
fn content_to_text(raw: &str) -> String {
    let parsed = odysseus_store::msg_content::parse_msg_content(raw);
    let Some(blocks) = parsed.blocks() else {
        return raw.to_owned();
    };
    blocks
        .iter()
        .filter_map(|block| block.get("text").and_then(serde_json::Value::as_str))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The plain-text export.
fn export_text(messages: &[store_gap::TranscriptMessage]) -> String {
    let mut lines = Vec::with_capacity(messages.len() * 3);
    for message in messages {
        lines.push(format!("[{}]", message.role.to_uppercase()));
        lines.push(content_to_text(&message.content));
        lines.push(String::new());
    }
    lines.join("\n")
}

/// The HTML export.
///
/// The title and every message body are escaped: the content is a transcript
/// the user wrote, and it lands in a document the browser will render.
fn export_html(meta: &SessionMeta, messages: &[store_gap::TranscriptMessage]) -> String {
    let title = escape_html(&meta.name);
    let mut parts = vec![
        String::from("<!DOCTYPE html><html><head>"),
        format!("<meta charset='utf-8'><title>{title}</title>"),
        String::from(
            "<style>body{font-family:monospace;max-width:800px;margin:2rem auto;padding:0 1rem;background:#111;color:#ddd}",
        ),
        String::from(".msg{margin:1rem 0;padding:0.8rem;border-radius:6px;border:1px solid #333}"),
        String::from(".user{background:#1a1a2e}.ai{background:#1a2e1a}"),
        String::from(
            ".role{font-weight:bold;margin-bottom:0.4rem;opacity:0.7;text-transform:uppercase;font-size:0.85em}",
        ),
        String::from(
            "pre{background:#000;padding:0.5rem;border-radius:4px;overflow-x:auto}</style></head><body>",
        ),
        format!("<h1>{title}</h1>"),
    ];
    for message in messages {
        let class = if message.role == "user" { "user" } else { "ai" };
        let content = escape_html(&content_to_text(&message.content)).replace('\n', "<br>");
        parts.push(format!(
            "<div class=\"msg {class}\"><div class=\"role\">{}</div>{content}</div>",
            escape_html(&message.role)
        ));
    }
    parts.push(String::from("</body></html>"));
    parts.join("\n")
}

/// The Markdown export.
fn export_markdown(
    meta: &SessionMeta,
    messages: &[store_gap::TranscriptMessage],
    now: f64,
) -> String {
    let mut lines = vec![
        format!("# Conversation: {}", meta.name),
        format!("*Exported on: {}*", iso_utc(now)),
        format!("*Model: {}*", meta.model),
        String::from("\n---\n"),
    ];
    for message in messages {
        lines.push(format!("### {}", message.role.to_uppercase()));
        lines.push(format!("{}\n", content_to_text(&message.content)));
        lines.push(String::from("---\n"));
    }
    // The Python pops the trailing rule when the history is not empty
    // (`session_routes.py:923-924`).
    if lines.len() > 3 {
        lines.pop();
    }
    lines.join("\n")
}

/// Escapes the five characters that matter in HTML text.
fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

/// The file-name stem for a session's own name.
///
/// A port of the Python's `re.sub(r'[^\w\-_]', '_', session.name)`
/// (`session_routes.py:854`): a word character, a dash or an underscore
/// survives, everything else becomes an underscore. A path separator therefore
/// cannot survive, and neither can a `..`.
///
/// Python's `\w` is Unicode-aware, so a name in another script survives; this
/// uses `char::is_alphanumeric`, which is the same rule.
fn safe_export_stem(name: &str) -> String {
    name.chars()
        .map(|ch| {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Sanitises a caller-supplied export file name.
///
/// A port of `_sanitize_export_filename` (`session_routes.py:27-31`): every
/// character outside `[A-Za-z0-9._-]` becomes an underscore, and the result is
/// truncated to 128 characters.
///
/// **One hardening on top of the Python.** The Python's set keeps `.`, so
/// `filename=..` survives — and `..` is a path component with a meaning, not a
/// file name. This port therefore collapses every run of dots to a single dot
/// and replaces a name that is nothing but dots with an underscore, so the
/// result is always one ordinary file name and never a directory reference.
fn sanitize_export_filename(name: &str) -> String {
    let substituted = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .take(MAX_EXPORT_FILENAME)
        .collect::<String>();

    let mut collapsed = String::with_capacity(substituted.len());
    let mut previous_was_dot = false;
    for ch in substituted.chars() {
        if ch == '.' {
            if previous_was_dot {
                continue;
            }
            previous_was_dot = true;
        } else {
            previous_was_dot = false;
        }
        collapsed.push(ch);
    }

    if collapsed.is_empty() || collapsed.chars().all(|ch| ch == '.') {
        return String::from("_");
    }
    collapsed
}

/// The timestamp in an export file name.
///
/// The Python's `datetime.now().strftime('%Y%m%d_%H%M%S')`
/// (`session_routes.py:855`). This port uses UTC rather than the server's local
/// time, so the name does not depend on where the process happens to run.
fn export_stamp(now: f64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix(now);
    format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}")
}

// ---------------------------------------------------------------------------
// The vestigial save route
// ---------------------------------------------------------------------------

/// The body of `POST /api/sessions/save`.
#[derive(Debug, Serialize)]
pub struct SaveSessionsBody {
    /// Always true.
    pub ok: bool,
    /// The path of the file the Python would have written.
    ///
    /// Always `null` here. The Python's `SESSIONS_FILE` is vestigial — chat
    /// sessions have always lived in `app.db` (`INCOMPLETE.md`, "Vestigial"
    /// row) — and the Rust port has no such file. Disclosing the database's
    /// path instead would leak the install's filesystem layout to the client
    /// (`AGENTS.md` §5).
    pub path: Option<String>,
}

/// `POST /api/sessions/save` — a documented no-op.
///
/// The Python's route calls `session_manager.save_sessions()`, whose body is
/// `"""No-op for DB compatibility."""` (`core/session_manager.py:709-710`).
/// The route is kept for client compatibility and answers 200.
///
/// # Errors
///
/// [`AppError::Unauthenticated`] when the request carries no owner — the Python
/// answers 401 "Not authenticated" (`session_routes.py:935-936`).
pub async fn sessions_save_now(
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<SaveSessionsBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    if owner.is_empty() {
        return Err(AppError::Unauthenticated);
    }
    Ok(Json(SaveSessionsBody {
        ok: true,
        path: None,
    }))
}

// ---------------------------------------------------------------------------
// The two routes that are not implemented
// ---------------------------------------------------------------------------

/// `POST /api/session/{sid}/compact` — **501 Not Implemented**.
///
/// Compaction summarises the older half of a transcript with a model call, and
/// `odysseus-llm` is a scaffold: there is no client to call and no endpoint
/// resolver to pick one with. The route exists so a client gets a clear
/// answer instead of a 404 from the UI shell.
///
/// # Errors
///
/// Always [`AppError::Status`] with 501.
pub async fn compact_session(auth: Option<Extension<AuthContext>>) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    owner_of(context)?;
    Ok(not_implemented(
        "compaction needs a model call, and this build has no model client",
    ))
}

/// `POST /api/sessions/auto-sort` — **501 Not Implemented**.
///
/// The Python's route files sessions into folders with a model call
/// (`session_routes.py:1084-1368`). Its first phase — deleting empty and
/// throwaway sessions — is a store concern that already exists as
/// `odysseus_store::session_actions`, and it is deliberately *not* run from a
/// GET-shaped side effect of this route: it sweeps a wider set than the
/// Python's list-time purge and would delete sessions the Python keeps.
///
/// # Errors
///
/// Always [`AppError::Status`] with 501.
pub async fn auto_sort_sessions(
    auth: Option<Extension<AuthContext>>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    owner_of(context)?;
    Ok(not_implemented(
        "auto-sort needs a model call to name the folders, and this build has no model client",
    ))
}

/// The 503 for a capability this build does not have.
///
/// Built directly, for the same reason as [`not_implemented`]: the error module
/// replaces the message of every 5xx with a fixed "Internal error", and this
/// message is the answer.
fn unavailable(reason: &str) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": "UNAVAILABLE",
            "message": reason,
        })),
    )
        .into_response()
}

/// The 501 for a route whose dependency does not exist yet.
///
/// Built directly rather than through [`AppError`], because the error module
/// replaces the message of every 5xx with a fixed "Internal error" — and this
/// message *is* the answer: it says what is missing, and a client can act on
/// it. A 5xx whose detail is deliberately published is the exception, not the
/// rule.
fn not_implemented(reason: &str) -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(serde_json::json!({
            "error": "NOT_IMPLEMENTED",
            "message": reason,
        })),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// The OpenAI session type
// ---------------------------------------------------------------------------

/// `POST /api/session/openai` — **501 Not Implemented**.
///
/// The Python creates a session pointed at `api.openai.com` and puts the
/// server's `OPENAI_API_KEY` in the session's headers
/// (`session_routes.py:940-965`). Two things that route needs do not exist
/// here: the server has no OpenAI credential, and the store has no writer for
/// the per-session `headers` column — so even with a key the session would be
/// created without the credential that makes it work.
///
/// A delegated credential is refused with 403 first, exactly as the Python does
/// (`session_routes.py:947-948`): this session type is for an interactive
/// session.
///
/// # Errors
///
/// [`AppError::Forbidden`] for a delegated credential, and
/// [`AppError::Status`] with 501 otherwise.
pub async fn create_session_openai(
    auth: Option<Extension<AuthContext>>,
) -> Result<Response, AppError> {
    let context = context_of(auth.as_ref())?;
    owner_of(context)?;
    if context.is_delegated() {
        return Err(AppError::Forbidden(String::from(
            "This session type requires an interactive session",
        )));
    }
    Ok(not_implemented(
        "the OpenAI session type needs a server credential and per-session \
         credential storage, and this build has neither",
    ))
}

// ---------------------------------------------------------------------------
// Context length
// ---------------------------------------------------------------------------

/// The body of `GET /api/session/{sid}/context_info`.
#[derive(Debug, Serialize)]
pub struct ContextInfoBody {
    /// The model's context length, when it could be established.
    pub context_length: Option<u32>,
    /// The model the length belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// `GET /api/session/{sid}/context_info` — how much context the model has.
///
/// The Python asks the endpoint (`session_routes.py:1370-1384`) and answers
/// `{"context_length": null}` whenever it cannot: no endpoint, no model, or a
/// failure.
///
/// **The length itself is not established here.** The Python's reader
/// (`src/model_context.py`, 520 lines with its own HTTP client and cache) asks
/// the provider for the model's context window, and it is not ported. The
/// answer is therefore honestly "unknown" rather than a guess — the same shape
/// the Python produces when it cannot reach the endpoint.
///
/// # Errors
///
/// [`AppError::SessionNotFound`] when the session is not the caller's.
pub async fn context_info(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Path(sid): Path<String>,
) -> Result<Json<ContextInfoBody>, AppError> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(context)?;
    let store = session_store(&state);
    let meta = owned_session(&store, &owner, &sid).await?;

    if meta.endpoint_url.is_empty() || meta.model.is_empty() {
        return Ok(Json(ContextInfoBody {
            context_length: None,
            model: None,
        }));
    }

    Ok(Json(ContextInfoBody {
        context_length: None,
        model: Some(meta.model.to_string()),
    }))
}

// ---------------------------------------------------------------------------
// Bodies
// ---------------------------------------------------------------------------

/// A request body that is either JSON or form-encoded.
///
/// The Python's session routes take `Form(...)` fields and its own JavaScript
/// posts `FormData`; the Rust port accepts the form encoding *and* JSON, so a
/// client written against either contract works.
#[derive(Debug)]
pub struct Body<T>(pub T);

impl<T, S> FromRequest<S> for Body<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = AppError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let wants_json = req
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value
                    .trim_start()
                    .to_ascii_lowercase()
                    .starts_with("application/json")
            });
        if wants_json {
            return Json::<T>::from_request(req, state)
                .await
                .map(|Json(value)| Self(value))
                .map_err(|rejection| AppError::BadRequest(rejection.body_text()));
        }
        Form::<T>::from_request(req, state)
            .await
            .map(|Form(value)| Self(value))
            .map_err(|rejection| AppError::BadRequest(rejection.body_text()))
    }
}

/// A boolean that may arrive as a string or as a JSON boolean.
///
/// The Python compares `str(value).lower() == "true"`
/// (`session_routes.py:370`, `:467`), so the string `"true"` and the boolean
/// `true` mean the same thing — and so does `"True"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flag(bool);

impl Flag {
    /// The value, as the Python's comparison would read it.
    #[must_use]
    pub fn is_true(self) -> bool {
        self.0
    }
}

impl<'de> Deserialize<'de> for Flag {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;

        impl serde::de::Visitor<'_> for Visitor {
            type Value = Flag;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a boolean, or the text \"true\"")
            }

            fn visit_bool<E>(self, value: bool) -> Result<Flag, E> {
                Ok(Flag(value))
            }

            fn visit_str<E>(self, value: &str) -> Result<Flag, E>
            where
                E: serde::de::Error,
            {
                Ok(Flag(value.trim().eq_ignore_ascii_case("true")))
            }

            fn visit_string<E>(self, value: String) -> Result<Flag, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_i64<E>(self, _value: i64) -> Result<Flag, E>
            where
                E: serde::de::Error,
            {
                // `str(1).lower() == "true"` is false, so a number is false.
                Ok(Flag(false))
            }

            fn visit_u64<E>(self, _value: u64) -> Result<Flag, E>
            where
                E: serde::de::Error,
            {
                Ok(Flag(false))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A session store over the application's database.
///
/// **One per request.** `AppState` does not hold a `SessionStore`, so each
/// request builds one and its bounded metadata cache starts cold. That costs a
/// read per session rather than a cache hit; it is a store/app change — an
/// `AppState` field — that would make the cache worth having, and `AppState`
/// cannot grow a field without every construction site changing.
fn session_store(state: &AppState) -> SessionStore {
    SessionStore::new((*state.store).clone())
}

/// A fresh identifier, in the Python's `uuid4()` shape.
///
/// `str(uuid.uuid4())` (`session_routes.py:460`): sixteen random bytes with the
/// version and variant bits set, rendered as dashed lowercase hex.
fn new_uuid() -> Result<String, AppError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| {
        tracing::error!(error = %error, "no entropy for a session id");
        AppError::Status {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: String::from("Internal error"),
        }
    })?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    let mut hex = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

/// Formats a Unix timestamp as `YYYY-MM-DDTHH:MM:SS`, in UTC.
///
/// The Python's `datetime.isoformat()` (`session_routes.py:308`). This port
/// has no date library to lean on — `odysseus-web` carries none — so the
/// conversion is Howard Hinnant's civil-from-days algorithm, which is exact for
/// every day from the epoch onwards.
///
/// The Python's value is *naive* local-to-the-server time; this one is UTC.
/// A naive stamp is ambiguous, and the export's file name is the one place a
/// reader is likely to compare two of them.
fn iso_utc(unix_seconds: f64) -> String {
    let (year, month, day, hour, minute, second) = civil_from_unix(unix_seconds);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

/// Splits a Unix timestamp into its civil parts, in UTC.
///
/// Returns `(year, month, day, hour, minute, second)`. Every part is an `i64`
/// so that no narrowing cast is needed: the formatter pads them.
fn civil_from_unix(unix_seconds: f64) -> (i64, i64, i64, i64, i64, i64) {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the store writes whole-second timestamps, so the fractional part is always zero; a value outside the i64 range is a corrupt row and the truncation is the only way to notice"
    )]
    let total = unix_seconds.floor() as i64;
    let days = total.div_euclid(86_400);
    let seconds_of_day = total.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    (
        year,
        month,
        day,
        seconds_of_day / 3600,
        (seconds_of_day % 3600) / 60,
        seconds_of_day % 60,
    )
}

/// The civil date for a count of days since 1970-01-01.
///
/// Howard Hinnant's `civil_from_days`: the era is shifted so the leap year
/// falls at the end of a 400-year cycle, which makes the arithmetic exact
/// without a lookup table.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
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
    (if month <= 2 { year + 1 } else { year }, month, day)
}

// ---------------------------------------------------------------------------
// The store gaps
// ---------------------------------------------------------------------------

/// The operations the store does not have yet.
///
/// Four things the routes need are missing from `odysseus-store`:
///
/// * a way to read a session's **transcript** — the exporters cannot invent
///   one, and an export with no messages would be a lie about the content;
/// * a way to set a session's **folder** and its **model and endpoint** — a
///   `PATCH` that silently ignored them would be a silent failure;
/// * the **token total** and the **document and image flags** the session list
///   carries;
/// * the `owner IS NULL` arm of the owner filter, which is *not* worked around
///   here — see the module documentation.
///
/// They are implemented here, against the store's own connection helper, so
/// the routes are complete rather than half-ported. Every statement is
/// parameterised, and every one of them is marked for a move into
/// `odysseus-store`: the store owns the schema, and a second copy of a query in
/// the transport layer is how the two drift apart.
mod store_gap {
    use {
        super::{SessionMeta, Store, StoreError},
        std::collections::BTreeMap,
    };

    /// One stored message, as the exporters need it.
    #[derive(Debug, Clone)]
    pub(super) struct TranscriptMessage {
        /// `user`, `assistant`, `system`, or a tool name.
        pub role: String,
        /// The message body.
        pub content: String,
    }

    /// The per-session facts the list carries beside the metadata.
    #[derive(Debug, Clone, Copy, Default)]
    pub(super) struct SessionFlags {
        /// Input and output tokens, summed.
        pub total_tokens: i64,
        /// Whether the session has an active document with content.
        pub has_documents: bool,
        /// Whether the session has a gallery image.
        pub has_images: bool,
    }

    /// Reads a session's transcript, oldest first.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the database cannot be read.
    pub(super) async fn read_transcript(
        store: &Store,
        session_id: &str,
    ) -> Result<Vec<TranscriptMessage>, StoreError> {
        let key = session_id.to_owned();
        odysseus_store::blocking::with_conn(store.clone(), move |conn| {
            let mut stmt = conn.prepare(
                "SELECT role, content FROM chat_messages
                  WHERE session_id = ?1
                  ORDER BY timestamp, id",
            )?;
            let rows = stmt.query_map([&key], |row| {
                Ok(TranscriptMessage {
                    role: row.get(0)?,
                    content: row.get(1)?,
                })
            })?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            Ok(out)
        })
        .await
    }

    /// Reads the token total and the document and image flags for `sessions`.
    ///
    /// The rows are read for **every** session and matched by id afterwards:
    /// the **owner filter stays in the store**, which is the one place that
    /// owns it. The web layer must not re-implement that filter, so it asks
    /// for the flags of the whole table and keeps only the ids the store
    /// handed it — the response never carries a row the caller may not see.
    ///
    /// The cost is one scan of the `sessions` table per list call, with two
    /// `EXISTS` subqueries per row. The Python spends three owner-scoped
    /// queries on the same answer; this spends one wider one. An `IN` clause
    /// over the caller's own ids would be narrower, but binding a
    /// variable-length parameter list needs `rusqlite`, which `odysseus-web`
    /// does not depend on — and a duplicate of the store's owner filter is
    /// exactly the drift this port must not introduce.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the database cannot be read.
    pub(super) async fn enrich(
        store: &Store,
        sessions: &[SessionMeta],
    ) -> Result<BTreeMap<String, SessionFlags>, StoreError> {
        if sessions.is_empty() {
            return Ok(BTreeMap::new());
        }
        odysseus_store::blocking::with_conn(store.clone(), move |conn| {
            let mut stmt = conn.prepare(
                "SELECT s.id,
                        COALESCE(s.total_input_tokens, 0) + COALESCE(s.total_output_tokens, 0),
                        EXISTS(SELECT 1 FROM documents d
                                WHERE d.session_id = s.id
                                  AND d.is_active = 1
                                  AND d.current_content IS NOT NULL
                                  AND TRIM(d.current_content) != ''),
                        EXISTS(SELECT 1 FROM gallery_images g WHERE g.session_id = s.id)
                   FROM sessions s",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    SessionFlags {
                        total_tokens: row.get::<_, i64>(1)?,
                        has_documents: row.get::<_, bool>(2)?,
                        has_images: row.get::<_, bool>(3)?,
                    },
                ))
            })?;
            let mut out = BTreeMap::new();
            for row in rows {
                let (id, flags) = row?;
                out.insert(id, flags);
            }
            Ok(out)
        })
        .await
    }

    /// Sets a session's folder. `None` clears it.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the database cannot be written.
    pub(super) async fn set_folder(
        store: &Store,
        session_id: &str,
        folder: Option<&str>,
        now: f64,
    ) -> Result<(), StoreError> {
        let key = session_id.to_owned();
        let folder = folder.map(str::to_owned);
        odysseus_store::blocking::with_conn(store.clone(), move |conn| {
            conn.execute(
                "UPDATE sessions SET folder = ?2, updated_at = ?3 WHERE id = ?1",
                (key, folder, now),
            )?;
            Ok(())
        })
        .await
    }

    /// Sets a session's model and endpoint.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the database cannot be written.
    pub(super) async fn set_model_and_endpoint(
        store: &Store,
        session_id: &str,
        model: &str,
        endpoint_url: &str,
        now: f64,
    ) -> Result<(), StoreError> {
        let key = session_id.to_owned();
        let model = model.to_owned();
        let endpoint_url = endpoint_url.to_owned();
        odysseus_store::blocking::with_conn(store.clone(), move |conn| {
            conn.execute(
                "UPDATE sessions SET model = ?2, endpoint_url = ?3, updated_at = ?4 WHERE id = ?1",
                (key, model, endpoint_url, now),
            )?;
            Ok(())
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            Flag, content_to_text, export_stamp, is_hidden_name, iso_utc, public_model,
            safe_export_stem, sanitize_client_metadata, sanitize_export_filename,
        },
        serde::Deserialize,
    };

    /// The Python's sanitiser keeps the ASCII word characters, a dot, an
    /// underscore and a dash — and nothing else.
    #[test]
    fn a_caller_supplied_name_is_reduced_to_the_safe_characters() {
        assert_eq!(sanitize_export_filename("a/b?c.txt"), "a_b_c.txt");
        assert_eq!(
            sanitize_export_filename("normal-name_1.md"),
            "normal-name_1.md"
        );
    }

    /// A path cannot survive: every separator becomes an underscore.
    #[test]
    fn a_separator_cannot_survive() {
        let sanitized = sanitize_export_filename("../../etc/passwd");
        assert!(!sanitized.contains('/'), "{sanitized}");
        assert!(!sanitized.contains('\\'), "{sanitized}");
    }

    /// The Python's sanitiser keeps `.`, so `..` survives it. This port does
    /// not: a name that is nothing but dots is a directory reference, not a
    /// file name.
    #[test]
    fn a_run_of_dots_is_not_a_file_name() {
        assert_eq!(sanitize_export_filename(".."), "_");
        assert_eq!(sanitize_export_filename("."), "_");
        assert_eq!(sanitize_export_filename("..."), "_");
        assert!(!sanitize_export_filename("a..b").contains(".."));
    }

    /// A control character cannot survive either — it would end the header.
    #[test]
    fn a_control_character_cannot_survive() {
        let sanitized = sanitize_export_filename("evil\r\nX-Injected: yes");
        assert!(!sanitized.contains('\r'), "{sanitized}");
        assert!(!sanitized.contains('\n'), "{sanitized}");
        assert!(
            sanitized
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
        );
    }

    /// The Python truncates to 128 characters.
    #[test]
    fn a_long_name_is_truncated() {
        let sanitized = sanitize_export_filename(&"a".repeat(200));
        assert_eq!(sanitized.chars().count(), 128);
    }

    /// The session's own name becomes a stem with no separator and no dot.
    #[test]
    fn a_session_name_becomes_a_safe_stem() {
        assert_eq!(safe_export_stem("../../etc/passwd"), "______etc_passwd");
        assert_eq!(safe_export_stem("Chat about Rust"), "Chat_about_Rust");
        assert_eq!(safe_export_stem("with-dash_and.dot"), "with-dash_and_dot");
    }

    /// A timestamp is formatted in UTC, the way the Python's `isoformat` is.
    #[test]
    fn a_timestamp_is_formatted_in_utc() {
        assert_eq!(iso_utc(0.0), "1970-01-01T00:00:00");
        assert_eq!(iso_utc(1_700_000_000.0), "2023-11-14T22:13:20");
        assert_eq!(iso_utc(951_782_400.0), "2000-02-29T00:00:00");
        assert_eq!(iso_utc(1_709_164_800.0), "2024-02-29T00:00:00");
    }

    /// The export's file name carries the same moment, in the Python's format.
    #[test]
    fn the_export_stamp_is_the_python_format() {
        assert_eq!(export_stamp(1_700_000_000.0), "20231114_221320");
    }

    /// The ephemeral sessions and the background tasks' own sessions are
    /// hidden from the list.
    #[test]
    fn the_hidden_names_are_hidden() {
        assert!(is_hidden_name("Nobody"));
        assert!(is_hidden_name("Incognito"));
        assert!(is_hidden_name("[Task] Memory Tidy"));
        assert!(!is_hidden_name("A real chat"));
    }

    /// A blind-compare helper session's model never surfaces.
    #[test]
    fn a_blind_compare_session_hides_its_model() {
        assert_eq!(public_model("[CMP] Model A", "gpt-4"), "");
        assert_eq!(public_model("A real chat", "gpt-4"), "gpt-4");
    }

    /// The server-owned metadata keys are dropped from a caller's blob.
    #[test]
    fn the_server_owned_metadata_keys_are_dropped() {
        let blob = serde_json::json!({
            "tool_events": [{"id": "t1"}],
            "_tool_approval_chat_session_granted": "yes",
            "mine": "kept",
        });
        let sanitized = sanitize_client_metadata(&blob);
        assert_eq!(sanitized["mine"], "kept");
        assert!(sanitized.get("tool_events").is_none());
        assert!(
            sanitized
                .get("_tool_approval_chat_session_granted")
                .is_none()
        );
    }

    /// A blob with nothing server-owned is left alone.
    #[test]
    fn an_ordinary_metadata_blob_is_left_alone() {
        let blob = serde_json::json!({"mine": "kept"});
        assert_eq!(sanitize_client_metadata(&blob), blob);
    }

    /// A multimodal turn is flattened to its text blocks, the way the Python's
    /// `_content_to_text` flattens it.
    ///
    /// The Python's `test_session_export_nonstring_content.py` is the
    /// specification: the exporters used to join and string-munge the content
    /// directly, so a list crashed the txt export, an `AttributeError` broke
    /// the html one, and the markdown one printed a Python repr.
    #[test]
    fn a_multimodal_turn_is_flattened_to_its_text() {
        assert_eq!(content_to_text("plain"), "plain");
        assert_eq!(content_to_text(""), "");
        assert_eq!(
            content_to_text(
                r#"[{"type":"text","text":"describe this"},{"type":"image_url","image_url":{"url":"x"}},{"type":"text","text":"thanks"}]"#
            ),
            "describe this\nthanks"
        );
        // A block with no text contributes nothing.
        assert_eq!(
            content_to_text(r#"[{"type":"image_url","image_url":{"url":"x"}}]"#),
            ""
        );
    }

    /// The Python compares `str(value).lower() == "true"`, so a JSON boolean
    /// and the text "true" mean the same thing.
    #[test]
    fn a_flag_reads_a_boolean_or_its_text() {
        #[derive(Deserialize)]
        struct Holder {
            flag: Flag,
        }
        let from_text: Holder = serde_json::from_str(r#"{"flag":"true"}"#).expect("text");
        assert!(from_text.flag.is_true());
        let from_text: Holder = serde_json::from_str(r#"{"flag":"True"}"#).expect("text");
        assert!(from_text.flag.is_true());
        let from_bool: Holder = serde_json::from_str(r#"{"flag":true}"#).expect("bool");
        assert!(from_bool.flag.is_true());
        let from_bool: Holder = serde_json::from_str(r#"{"flag":false}"#).expect("bool");
        assert!(!from_bool.flag.is_true());
        let from_text: Holder = serde_json::from_str(r#"{"flag":"no"}"#).expect("text");
        assert!(!from_text.flag.is_true());
    }
}
