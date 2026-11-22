//! `/api/tokens` routes — the HTTP surface of API-token administration.
//!
//! Ports `routes/api_token_routes.py`. The persistence, scope normalisation,
//! profile expansion, prefix cache and bcrypt hashing all live in
//! `odysseus_store::api_tokens`; this module only extracts request values,
//! applies the administrator gate, and shapes the JSON replies (`AGENTS.md` §4).
//!
//! | Route | Python | What it does |
//! |---|---|---|
//! | `GET /api/tokens` | `list_tokens` | list **every** token, admin only |
//! | `GET /api/tokens/profiles` | `token_profiles` | scope/profile introspection, admin only |
//! | `POST /api/tokens` | `create_token` | mint a token, returning the raw secret once |
//! | `PATCH /api/tokens/{id}` | `update_token` | partial rename / scope replacement |
//! | `DELETE /api/tokens/{id}` | `delete_token` | revoke (delete) a token |
//!
//! # Security invariants (AGENTS.md §7)
//!
//! * Every route is gated by [`AppState::require_admin`]. A bearer token is
//!   refused by `AuthContext::admin_candidate` *before* its owner is consulted,
//!   so a delegated credential never inherits its owner's administrator
//!   authority. The `"api"` pseudo-user is never used for ownership here: the
//!   gate returns the resolved administrator's real name.
//! * An owner mismatch on update/delete answers **404**, not 403 — a 403 would
//!   confirm the row exists (Python returns 403; §7's enumeration rule wins).
//! * The raw `ody_…` secret is returned only by `POST`, and is never stored,
//!   logged, or included in a list/update reply. The store's `RawApiToken` has
//!   a redacting `Debug`, and the list reply has no field that could carry a
//!   hash or a token.
//!
//! # Why some SQL lives here
//!
//! The store exposes create/delete/set-scopes but not "list all owners",
//! "look up a row's owner", or "rename a row". Python's admin list is global
//! (`db.query(ApiToken).all()`), and a rename must not reset scopes, so those
//! three reads/writes are issued through [`blocking::with_conn`] — the one
//! sanctioned path onto the blocking pool — reusing the store's public pure
//! helpers (`split_scopes`, `parse_timestamp`, `format_timestamp`,
//! `normalise_scopes`, `join_scopes`). Adding the missing methods to the store
//! crate is the cleaner long-term home; that crate is outside this change's
//! scope. Every mutation still invalidates the prefix cache, either through the
//! store method (create/delete) or explicitly here (update).

use {
    axum::{
        Json, Router,
        extract::{Extension, Form, Path, State},
        routing::{get, patch},
    },
    odysseus_store::{
        api_tokens::{
            NewToken, OwnerResolver, Scope, ScopeRequest, TokenError, TokenProfile,
            format_timestamp, join_scopes, normalise_scopes, parse_timestamp, split_scopes,
        },
        auth::{AuthOwners, AuthStore},
        blocking,
    },
    serde::{Deserialize, Serialize},
    serde_json::Value,
    std::sync::Arc,
};

use crate::{
    AppState,
    error::AppError,
    identity::{AuthContext, BypassConfig},
};

/// The administrator gate runs with no bypass. The auth gate has already
/// admitted the request; neither a disabled install nor a loopback caller gains
/// administrator authority here.
const STRICT: BypassConfig = BypassConfig {
    auth_disabled: false,
    localhost_bypass: false,
    is_configured: true,
};

/// Mount every `/api/tokens` route.
///
/// Returns a `Router<AppState>` without `with_state`, so the caller merges it
/// into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/tokens", get(list).post(create))
        .route("/api/tokens/profiles", get(profiles))
        .route("/api/tokens/{token_id}", patch(update).delete(delete))
}

// ---------------------------------------------------------------------------
// Wire shapes
// ---------------------------------------------------------------------------

/// The form fields of `POST /api/tokens` (`api_token_routes.py:118-121`).
///
/// Unknown fields are ignored, matching `FastAPI`'s `Form` and the clients that
/// post a few extra integration fields. An absent name is an empty string,
/// which the store turns into a 400 (`NameRequired`).
#[derive(Debug, Deserialize)]
struct CreateForm {
    /// Human label; trimmed and truncated by the store.
    #[serde(default)]
    name: String,
    /// Comma- or space-separated scope names. `None` yields `["chat"]`.
    #[serde(default)]
    scopes: Option<String>,
    /// A named scope bundle, which replaces `scopes` when present.
    #[serde(default)]
    profile: Option<String>,
}

/// One row of `GET /api/tokens`.
///
/// Deliberately has no `token`, `token_hash`, or `secret` field: the listing
/// cannot leak one even if a future edit forgets a call site (`AGENTS.md` §7).
#[derive(Debug, Serialize)]
struct TokenView {
    /// Row id.
    id: String,
    /// Human label.
    name: String,
    /// Owning account, or null for a legacy ownerless row.
    owner: Option<String>,
    /// First eight characters of the raw token, for display.
    token_prefix: String,
    /// Effective scopes.
    scopes: Vec<String>,
    /// Whether the token may authenticate.
    is_active: bool,
    /// ISO-formatted last authentication, if ever.
    last_used_at: Option<String>,
    /// ISO-formatted creation time.
    created_at: Option<String>,
}

/// The one-time reply to `POST /api/tokens` (`api_token_routes.py:146-153`).
///
/// Holds the raw secret, so [`std::fmt::Debug`] is hand-written to redact it
/// (`AGENTS.md` §4): a test failure or a diagnostic must not print the
/// credential. Only `Serialize` is derived, because the secret *is* the reply.
#[derive(Serialize)]
struct CreatedTokenView {
    /// Row id.
    id: String,
    /// Human label.
    name: String,
    /// Owning account.
    owner: String,
    /// The raw secret, returned exactly once.
    token: String,
    /// First eight characters, for display.
    token_prefix: String,
    /// Effective scopes.
    scopes: Vec<String>,
}

impl std::fmt::Debug for CreatedTokenView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CreatedTokenView")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("owner", &self.owner)
            .field("token", &"<redacted>")
            .field("token_prefix", &self.token_prefix)
            .field("scopes", &self.scopes)
            .finish()
    }
}

/// The reply to `PATCH /api/tokens/{id}` (`api_token_routes.py:185-191`).
#[derive(Debug, Serialize)]
struct UpdatedTokenView {
    /// Row id.
    id: String,
    /// Human label.
    name: String,
    /// Owning account, or null for a legacy ownerless row.
    owner: Option<String>,
    /// First eight characters, for display.
    token_prefix: String,
    /// Effective scopes after the patch.
    scopes: Vec<String>,
}

/// The reply to `GET /api/tokens/profiles` (`api_token_routes.py:110-113`).
#[derive(Debug, Serialize)]
struct ProfilesView {
    /// Profile name → the scopes it expands to.
    profiles: std::collections::BTreeMap<&'static str, Vec<String>>,
    /// All 14 recognised scopes, in sorted order.
    allowed_scopes: Vec<&'static str>,
}

/// The reply to `DELETE /api/tokens/{id}` (`api_token_routes.py:207`).
#[derive(Debug, Serialize)]
struct DeleteView {
    /// Always `deleted`.
    status: &'static str,
}

/// The parsed, validated parts of a PATCH body.
#[derive(Debug, Default)]
struct TokenPatch {
    /// A new name, only when the body carried a non-empty one.
    name: Option<String>,
    /// The joined scopes, only when the body carried a `scopes` key.
    scopes: Option<String>,
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /api/tokens` — list every token, for the administrator's UI.
///
/// # Errors
///
/// 401 when the request carries no identity, 403 for a non-administrator or a
/// bearer token, and 500 for a database failure.
async fn list(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<Vec<TokenView>>, AppError> {
    let _admin = require_admin(auth.as_ref(), &state).await?;
    Ok(Json(list_all(&state).await?))
}

/// `GET /api/tokens/profiles` — the scope/profile vocabulary for the UI.
///
/// # Errors
///
/// 401 when the request carries no identity, and 403 for a non-administrator or
/// a bearer token.
async fn profiles(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
) -> Result<Json<ProfilesView>, AppError> {
    let _admin = require_admin(auth.as_ref(), &state).await?;
    Ok(Json(ProfilesView {
        profiles: TokenProfile::ALL
            .iter()
            .map(|profile| (profile.as_str(), scope_strings(&profile.scopes())))
            .collect(),
        allowed_scopes: Scope::ALL.to_vec(),
    }))
}

/// `POST /api/tokens` — mint a token and reveal its raw secret once.
///
/// # Errors
///
/// 401 when the request carries no identity, 403 for a non-administrator or a
/// bearer token, 400 for an empty name or an unknown scope/profile, and 500 for
/// an entropy, hashing, or database failure.
async fn create(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Form(form): Form<CreateForm>,
) -> Result<Json<CreatedTokenView>, AppError> {
    let owner = require_admin(auth.as_ref(), &state).await?;
    let scopes = match form.scopes {
        Some(text) => ScopeRequest::text(text),
        None => ScopeRequest::Unset,
    };
    let resolver: Arc<dyn OwnerResolver> = Arc::new(AuthOwners::new(AuthStore::clone(&state.auth)));
    let created = state
        .api_tokens
        .create(
            NewToken {
                name: form.name,
                owner,
                scopes,
                profile: form.profile,
            },
            resolver,
        )
        .await
        .map_err(token_error)?;

    // The token id and owner are safe to log; the raw secret is not.
    tracing::info!(token_id = %created.record.id, owner = %created.record.owner, "created api token");
    let token = created.raw.expose().to_owned();
    let record = created.record;
    Ok(Json(CreatedTokenView {
        id: record.id,
        name: record.name,
        owner: record.owner,
        token,
        token_prefix: record.token_prefix,
        scopes: scope_strings(&record.scopes),
    }))
}

/// `PATCH /api/tokens/{id}` — rename and/or replace scopes.
///
/// A rename with no `scopes` key leaves the scopes untouched: recomputing them
/// from an absent value would silently reset every token to `["chat"]`
/// (`api_token_routes.py:173-178`).
///
/// # Errors
///
/// 401 when the request carries no identity, 403 for a non-administrator or a
/// bearer token, 404 when the token is absent or belongs to another
/// administrator, 400 for an unknown scope, and 500 for a database failure.
async fn update(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Path(token_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<UpdatedTokenView>, AppError> {
    let admin = require_admin(auth.as_ref(), &state).await?;
    let patch = parse_patch(&body)?;
    let cache = Arc::clone(state.api_tokens.cache());
    let store = (*state.store).clone();
    let now = unix_seconds();

    let updated = blocking::with_conn(
        store,
        move |conn| -> Result<Option<UpdatedTokenView>, TokenError> {
            let (stored_owner, stored_name, prefix, stored_scopes) = {
                let mut stmt = conn.prepare(
                    "SELECT owner, name, token_prefix, scopes FROM api_tokens WHERE id = ?1",
                )?;
                let mut rows = stmt.query_map([token_id.as_str()], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                })?;
                let Some(found) = rows.next() else {
                    return Ok(None);
                };
                found?
            };

            // The gate returned a real administrator name (no bypass), so a
            // mismatch is always a denial — answered as 404 by the caller.
            if stored_owner.as_deref() != Some(admin.as_str()) {
                return Ok(None);
            }

            let stamp = format_timestamp(now);
            if let Some(name) = &patch.name {
                conn.execute(
                    "UPDATE api_tokens SET name = ?2, updated_at = ?3 WHERE id = ?1",
                    (token_id.as_str(), name.as_str(), stamp.as_str()),
                )?;
            }
            if let Some(scopes) = &patch.scopes {
                conn.execute(
                    "UPDATE api_tokens SET scopes = ?2, updated_at = ?3 WHERE id = ?1",
                    (token_id.as_str(), scopes.as_str(), stamp.as_str()),
                )?;
            }

            let final_name = patch.name.unwrap_or(stored_name);
            let final_scopes = patch
                .scopes
                .unwrap_or_else(|| stored_scopes.unwrap_or_default());
            Ok(Some(UpdatedTokenView {
                id: token_id,
                name: final_name,
                owner: stored_owner,
                token_prefix: prefix,
                scopes: scope_strings(&split_scopes(Some(&final_scopes))),
            }))
        },
    )
    .await
    .map_err(token_error)?;

    let view = updated.ok_or_else(|| AppError::NotFound(String::from("Token not found")))?;
    cache.invalidate();
    Ok(Json(view))
}

/// `DELETE /api/tokens/{id}` — revoke a token by deleting its row.
///
/// # Errors
///
/// 401 when the request carries no identity, 403 for a non-administrator or a
/// bearer token, 404 when the token is absent or belongs to another
/// administrator, and 500 for a database failure.
async fn delete(
    State(state): State<AppState>,
    auth: Option<Extension<AuthContext>>,
    Path(token_id): Path<String>,
) -> Result<Json<DeleteView>, AppError> {
    let admin = require_admin(auth.as_ref(), &state).await?;
    let owner = token_owner(&state, &token_id).await?;
    if owner.as_deref() != Some(admin.as_str()) {
        return Err(AppError::NotFound(String::from("Token not found")));
    }
    state
        .api_tokens
        .delete(&token_id)
        .await
        .map_err(token_error)?;
    Ok(Json(DeleteView { status: "deleted" }))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// The administrator gate every route shares.
///
/// The lookup is asynchronous because `auth.json` is blocking file IO with no
/// cache; [`AppState::require_admin`] runs it on the blocking pool (`D11`).
///
/// # Errors
///
/// 401 when the request carries no identity, and 403 when the caller is not an
/// administrator — including any bearer token, whose delegated status is
/// refused before its owner is consulted.
async fn require_admin(
    auth: Option<&Extension<AuthContext>>,
    state: &AppState,
) -> Result<String, AppError> {
    let context = auth
        .map(|extension| &extension.0)
        .ok_or(AppError::Unauthenticated)?;
    state.require_admin(context, STRICT, false).await
}

/// Lists every token row, newest first, on the blocking pool.
async fn list_all(state: &AppState) -> Result<Vec<TokenView>, AppError> {
    let store = (*state.store).clone();
    blocking::with_conn(store, move |conn| -> Result<Vec<TokenView>, TokenError> {
        let mut stmt = conn.prepare(
            "SELECT id, owner, name, token_prefix, scopes, is_active, last_used_at, created_at
               FROM api_tokens
              ORDER BY created_at DESC, id",
        )?;
        let rows = stmt.query_map([], |row| {
            let active: i64 = row.get(5)?;
            let last: Option<String> = row.get(6)?;
            let created: Option<String> = row.get(7)?;
            Ok(TokenView {
                id: row.get(0)?,
                owner: row.get(1)?,
                name: row.get(2)?,
                token_prefix: row.get(3)?,
                scopes: scope_strings(&split_scopes(row.get::<_, Option<String>>(4)?.as_deref())),
                is_active: active == 1,
                last_used_at: last.as_deref().and_then(parse_timestamp).map(isoformat),
                created_at: created.as_deref().and_then(parse_timestamp).map(isoformat),
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(TokenError::from)
    })
    .await
    .map_err(token_error)
}

/// The stored owner of `token_id`, or `None` when no row exists.
async fn token_owner(state: &AppState, token_id: &str) -> Result<Option<String>, AppError> {
    let store = (*state.store).clone();
    let id = token_id.to_owned();
    blocking::with_conn(store, move |conn| -> Result<Option<String>, TokenError> {
        let mut stmt = conn.prepare("SELECT owner FROM api_tokens WHERE id = ?1")?;
        let mut rows = stmt.query_map([id.as_str()], |row| row.get::<_, Option<String>>(0))?;
        rows.next()
            .transpose()
            .map(Option::flatten)
            .map_err(TokenError::from)
    })
    .await
    .map_err(token_error)
}

/// Turns a PATCH JSON value into the fields it actually carries.
///
/// A non-object body normalises to an empty patch, matching Python's
/// `payload = {}` for arrays, `null`, and other non-dict JSON
/// (`api_token_routes.py:159-164`).
fn parse_patch(body: &Value) -> Result<TokenPatch, AppError> {
    let Some(object) = body.as_object() else {
        return Ok(TokenPatch::default());
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .chars()
                .take(odysseus_store::api_tokens::MAX_NAME_LEN)
                .collect()
        });
    let scopes = match object.get("scopes") {
        Some(value) => Some(join_scopes(
            &normalise_scopes(&scope_request_from_json(value)?, None).map_err(|error| {
                tracing::warn!(error = %error, "rejected an api token scope update");
                token_error(error)
            })?,
        )),
        None => None,
    };
    Ok(TokenPatch { name, scopes })
}

/// Interprets the `scopes` value of a PATCH body as a [`ScopeRequest`].
fn scope_request_from_json(value: &Value) -> Result<ScopeRequest, AppError> {
    match value {
        Value::String(text) => Ok(ScopeRequest::text(text.clone())),
        Value::Array(items) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let Some(name) = item.as_str() else {
                    return Err(AppError::BadRequest(String::from("scopes must be strings")));
                };
                names.push(name.to_owned());
            }
            Ok(ScopeRequest::List(names))
        }
        // `null`, numbers and objects take Python's default-scope branch.
        _ => Ok(ScopeRequest::Unset),
    }
}

/// A scope slice as owned wire strings.
fn scope_strings(scopes: &[Scope]) -> Vec<String> {
    scopes
        .iter()
        .map(|scope| scope.as_str().to_owned())
        .collect()
}

/// Formats Unix seconds as Python's `datetime.isoformat()` for a naive UTC
/// value with no microseconds (`YYYY-MM-DDTHH:MM:SS`).
fn isoformat(secs: i64) -> String {
    let mut text = format_timestamp(secs).replacen(' ', "T", 1);
    if let Some(head) = text.strip_suffix(".000000") {
        text = head.to_owned();
    }
    text
}

/// Wall-clock seconds, for the `updated_at` column.
fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs().cast_signed())
}

/// Maps a store failure onto the Python route's HTTP status.
fn token_error(error: TokenError) -> AppError {
    match error {
        TokenError::NoSuchToken(id) => AppError::NotFound(format!("Token not found: {id}")),
        invalid @ (TokenError::UnknownScope(_)
        | TokenError::UnknownProfile(_)
        | TokenError::NameRequired) => AppError::BadRequest(invalid.to_string()),
        other => {
            tracing::error!(error = %other, "api token operation failed");
            AppError::Status {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                message: String::from("Internal error"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        axum::{
            body::Body,
            http::{Request, StatusCode},
        },
        odysseus_store::Store,
        tower::ServiceExt as _,
    };

    /// A configured install with an admin, a non-admin, a second admin, and a
    /// real token minted through the store (bcrypt and all).
    struct Harness {
        state: AppState,
        admin_session: String,
        user_session: String,
        other_admin_session: String,
        /// A chat token owned by the admin.
        admin_token: String,
        /// Kept alive for the lifetime of the tests so the database is removed;
        /// never read because the state owns its own handles.
        _dir: tempfile::TempDir,
    }

    impl Harness {
        async fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let store = Store::open(dir.path().join("app.db"));
            store.migrate().expect("migrate");
            let auth = AuthStore::new(dir.path());
            auth.prepare().expect("prepare auth");
            auth.create_user("alice", "correct horse battery", true)
                .expect("create admin");
            auth.create_user("bob", "correct horse battery", false)
                .expect("create user");
            auth.create_user("carol", "correct horse battery", true)
                .expect("create second admin");

            let tokens = odysseus_store::api_tokens::ApiTokenStore::new(store.clone());
            let resolver: Arc<dyn OwnerResolver> =
                Arc::new(AuthOwners::new(AuthStore::clone(&auth)));
            let minted = tokens
                .create(
                    NewToken {
                        name: String::from("fixture"),
                        owner: String::from("alice"),
                        scopes: ScopeRequest::Unset,
                        profile: None,
                    },
                    resolver,
                )
                .await
                .expect("mint token");

            let state = AppState {
                api_tokens: Arc::new(tokens),
                sessions: odysseus_store::sessions::SessionStore::new(store.clone()),
                auth: Arc::new(auth),
                store: Arc::new(store),
                internal_tool_token: Arc::from("test-internal-token"),
                localhost_bypass: false,
                login_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                    crate::routes::auth::LOGIN_MAX_REQUESTS,
                    std::time::Duration::from_secs(crate::routes::auth::LOGIN_WINDOW_SECONDS),
                )),
                setup_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                    crate::routes::auth::SETUP_MAX_REQUESTS,
                    std::time::Duration::from_secs(crate::routes::auth::SETUP_WINDOW_SECONDS),
                )),
                request_timeout: std::time::Duration::from_secs(45),
                slow_request_threshold: std::time::Duration::from_secs_f64(0.75),
            };
            Self {
                admin_session: state.auth.issue_token("alice").expect("alice session"),
                user_session: state.auth.issue_token("bob").expect("bob session"),
                other_admin_session: state.auth.issue_token("carol").expect("carol session"),
                admin_token: minted.raw.expose().to_owned(),
                state,
                _dir: dir,
            }
        }

        async fn send(&self, request: Request<Body>) -> axum::response::Response {
            crate::app::router(&self.state)
                .oneshot(request)
                .await
                .expect("router answers")
        }

        async fn json(&self, request: Request<Body>) -> (StatusCode, serde_json::Value) {
            let response = self.send(request).await;
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .expect("body reads");
            let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
            (status, json)
        }
    }

    /// A request with a cookie session and an optional JSON or form body.
    fn request(
        session: &str,
        method: &str,
        uri: &str,
        body: Body,
        content_type: &'static str,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("cookie", format!("session={session}"))
            .header("content-type", content_type)
            .body(body)
            .expect("a request")
    }

    /// A bearer-authenticated request.
    fn bearer_request(token: &str, method: &str, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .expect("a request")
    }

    /// The fixture's own token id, read from the list route.
    async fn fixture_id(harness: &Harness) -> String {
        let (status, body) = harness
            .json(request(
                &harness.admin_session,
                "GET",
                "/api/tokens",
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        body.as_array()
            .expect("an array")
            .first()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .expect("an id")
            .to_owned()
    }

    /// The create reply carries the secret on the wire, but never in `Debug`.
    #[test]
    fn the_create_reply_redacts_the_secret_in_debug() {
        let view = CreatedTokenView {
            id: String::from("abcd1234"),
            name: String::from("a token"),
            owner: String::from("alice"),
            token: String::from("ody_SUPERSECRETVALUE"),
            token_prefix: String::from("ody_SUPER"),
            scopes: vec![String::from("chat")],
        };
        let shown = format!("{view:?}");
        assert!(shown.contains("ody_SUPER"), "the display prefix is safe");
        assert!(
            !shown.contains("SUPERSECRETVALUE"),
            "the credential must not appear in Debug: {shown}"
        );
    }

    /// The create→list→revoke round trip, with the secret shown once and never
    /// appearing again.
    #[tokio::test]
    async fn create_list_revoke_round_trip() {
        let harness = Harness::new().await;
        let form = "name=production&scopes=chat";
        let (status, created) = harness
            .json(request(
                &harness.admin_session,
                "POST",
                "/api/tokens",
                Body::from(form),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        let raw = created["token"].as_str().expect("a raw token").to_owned();
        assert!(raw.starts_with("ody_"), "{raw}");
        assert_eq!(raw.len(), 47);
        assert_eq!(created["scopes"], serde_json::json!(["chat"]));
        assert_eq!(created["owner"], "alice");
        assert_eq!(created["token_prefix"].as_str().expect("prefix").len(), 8);

        let (status, list) = harness
            .json(request(
                &harness.admin_session,
                "GET",
                "/api/tokens",
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let rows = list.as_array().expect("an array of tokens");
        assert!(rows.len() >= 2, "the fixture token and the new one");
        for row in rows {
            let keys: std::collections::BTreeSet<&str> = row
                .as_object()
                .expect("an object")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                keys,
                std::collections::BTreeSet::from([
                    "id",
                    "name",
                    "owner",
                    "token_prefix",
                    "scopes",
                    "is_active",
                    "last_used_at",
                    "created_at",
                ]),
                "the listing must carry safe display fields only"
            );
            assert!(!row.to_string().contains(&raw), "raw secret in a listing");
        }
        let created_id = created["id"].as_str().expect("an id");
        let new_row = rows
            .iter()
            .find(|row| row["id"].as_str() == Some(created_id))
            .expect("the new token is listed");
        assert_eq!(new_row["token_prefix"], created["token_prefix"]);

        // The raw secret authenticates before revocation.
        let ok = harness
            .send(bearer_request(&raw, "GET", "/api/tokens/profiles"))
            .await;
        assert_eq!(
            ok.status(),
            StatusCode::FORBIDDEN,
            "a token is not an admin"
        );

        let (status, deleted) = harness
            .json(request(
                &harness.admin_session,
                "DELETE",
                &format!("/api/tokens/{created_id}"),
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["status"], "deleted");

        let (status, list) = harness
            .json(request(
                &harness.admin_session,
                "GET",
                "/api/tokens",
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !list.to_string().contains(created_id),
            "revoked token still listed"
        );
    }

    /// A revoked token stops authenticating (the cache is invalidated).
    #[tokio::test]
    async fn revocation_stops_authentication() {
        let harness = Harness::new().await;
        let id = fixture_id(&harness).await;
        // The fixture token carries the `chat` scope, so it reaches a
        // scope-gated route rather than the admin gate.
        let before = harness
            .send(bearer_request(
                &harness.admin_token,
                "GET",
                "/api/tokens/profiles",
            ))
            .await;
        assert_eq!(before.status(), StatusCode::FORBIDDEN);

        let (status, _) = harness
            .json(request(
                &harness.admin_session,
                "DELETE",
                &format!("/api/tokens/{id}"),
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK);

        let after = harness
            .send(bearer_request(
                &harness.admin_token,
                "GET",
                "/api/tokens/profiles",
            ))
            .await;
        assert_eq!(
            after.status(),
            StatusCode::UNAUTHORIZED,
            "a revoked bearer token must no longer resolve"
        );
    }

    /// Every privileged route requires an administrator.
    #[tokio::test]
    async fn non_admins_are_refused() {
        let harness = Harness::new().await;
        let id = fixture_id(&harness).await;
        for (method, uri) in [
            ("GET", String::from("/api/tokens")),
            ("GET", String::from("/api/tokens/profiles")),
            ("DELETE", format!("/api/tokens/{id}")),
        ] {
            let response = harness
                .send(request(
                    &harness.user_session,
                    method,
                    &uri,
                    Body::empty(),
                    "application/json",
                ))
                .await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{method} {uri} admitted a non-admin"
            );
        }
        let response = harness
            .send(request(
                &harness.user_session,
                "POST",
                "/api/tokens",
                Body::from("name=hack"),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// A bearer token whose owner is an administrator still cannot administer.
    #[tokio::test]
    async fn a_bearer_token_cannot_administer_tokens() {
        let harness = Harness::new().await;
        for uri in ["/api/tokens", "/api/tokens/profiles"] {
            let response = harness
                .send(bearer_request(&harness.admin_token, "GET", uri))
                .await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "a delegated credential reached {uri}"
            );
        }
        let id = fixture_id(&harness).await;
        let response = harness
            .send(bearer_request(
                &harness.admin_token,
                "DELETE",
                &format!("/api/tokens/{id}"),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    /// The profile/scope vocabulary is complete and sorted.
    #[tokio::test]
    async fn profiles_and_scopes_are_introspectable() {
        let harness = Harness::new().await;
        let (status, body) = harness
            .json(request(
                &harness.admin_session,
                "GET",
                "/api/tokens/profiles",
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK);
        let profiles = body["profiles"].as_object().expect("profiles object");
        assert_eq!(profiles.len(), 4);
        assert_eq!(
            profiles["codex_email_drafts"],
            serde_json::json!([
                "email:read",
                "email:draft",
                "documents:read",
                "documents:write"
            ])
        );
        let scopes = body["allowed_scopes"].as_array().expect("allowed scopes");
        assert_eq!(scopes.len(), 14);
        let sorted: Vec<&str> = scopes
            .iter()
            .map(|value| value.as_str().expect("a scope name"))
            .collect();
        assert_eq!(sorted, Scope::ALL);
    }

    /// A rename leaves scopes alone; an explicit scope list replaces them.
    #[tokio::test]
    async fn patch_is_a_genuine_partial_update() {
        let harness = Harness::new().await;
        let (status, created) = harness
            .json(request(
                &harness.admin_session,
                "POST",
                "/api/tokens",
                Body::from("name=mail&scopes=email%3Aread%2Cemail%3Adraft"),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{created}");
        assert_eq!(
            created["scopes"],
            serde_json::json!(["email:read", "email:draft"])
        );
        let id = created["id"].as_str().expect("an id").to_owned();

        let (status, renamed) = harness
            .json(request(
                &harness.admin_session,
                "PATCH",
                &format!("/api/tokens/{id}"),
                Body::from(r#"{"name":"renamed"}"#),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{renamed}");
        assert_eq!(renamed["name"], "renamed");
        assert_eq!(
            renamed["scopes"],
            serde_json::json!(["email:read", "email:draft"]),
            "a rename must not reset scopes"
        );

        let (status, rescope) = harness
            .json(request(
                &harness.admin_session,
                "PATCH",
                &format!("/api/tokens/{id}"),
                Body::from(r#"{"scopes":["chat"]}"#),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{rescope}");
        assert_eq!(rescope["scopes"], serde_json::json!(["chat"]));
    }

    /// A non-object body is a no-op, and a bad scope is a 400.
    #[tokio::test]
    async fn patch_rejects_bad_scopes_and_tolerates_non_objects() {
        let harness = Harness::new().await;
        let id = fixture_id(&harness).await;
        let (status, body) = harness
            .json(request(
                &harness.admin_session,
                "PATCH",
                &format!("/api/tokens/{id}"),
                Body::from("[]"),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["scopes"], serde_json::json!(["chat"]));

        let (status, _) = harness
            .json(request(
                &harness.admin_session,
                "PATCH",
                &format!("/api/tokens/{id}"),
                Body::from(r#"{"scopes":["not:a:scope"]}"#),
                "application/json",
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    /// An administrator cannot change or revoke another administrator's token.
    #[tokio::test]
    async fn an_owner_mismatch_is_404_not_403() {
        let harness = Harness::new().await;
        let id = fixture_id(&harness).await;
        let response = harness
            .send(request(
                &harness.other_admin_session,
                "DELETE",
                &format!("/api/tokens/{id}"),
                Body::empty(),
                "application/json",
            ))
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let response = harness
            .send(request(
                &harness.other_admin_session,
                "PATCH",
                &format!("/api/tokens/{id}"),
                Body::from(r#"{"name":"hijacked"}"#),
                "application/json",
            ))
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// Profiles replace scopes, write scopes imply their read scope, and an
    /// empty name is rejected.
    #[tokio::test]
    async fn create_normalises_scopes_and_validates_the_name() {
        let harness = Harness::new().await;
        let (status, body) = harness
            .json(request(
                &harness.admin_session,
                "POST",
                "/api/tokens",
                Body::from("name=codex&profile=codex_todos"),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["scopes"],
            serde_json::json!(["todos:read", "todos:write"])
        );

        let (status, body) = harness
            .json(request(
                &harness.admin_session,
                "POST",
                "/api/tokens",
                Body::from("name=launcher&scopes=cookbook%3Alaunch"),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["scopes"],
            serde_json::json!(["cookbook:read", "cookbook:launch"])
        );

        let (status, _) = harness
            .json(request(
                &harness.admin_session,
                "POST",
                "/api/tokens",
                Body::from("name=%20%20%20"),
                "application/x-www-form-urlencoded",
            ))
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}
