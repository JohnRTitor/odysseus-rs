//! `/api/notes` routes — Google Keep-style notes and checklists.
//!
//! Ports `routes/note/note_routes.py`. Handlers only extract, delegate to
//! [`odysseus_store::notes::NoteStore`], and shape the response; ownership and
//! validation live in the store and the request models (`AGENTS.md` §4).
//!
//! # Two deliberate non-ports
//!
//! * **Reminder dispatch** (`dispatch_reminder`, the `fire-reminder` action)
//!   needs the LLM, SMTP, ntfy and webhook subsystems. Those are separate
//!   subsystems and no fabricated success is acceptable (N2), so the route is
//!   mounted but *disabled* with a 501 explaining why.
//! * **Upload reference reservation** needs the upload handler. An `image_url`
//!   is persisted verbatim; a missing upload cannot be detected here.
//!
//! Owner-scoped rows are returned as **404** on a mismatch, never 403 — a 403
//! would confirm the note exists (`AGENTS.md` §7).

use {
    axum::{
        Json, Router,
        extract::{Extension, Path, Query, State},
        http::StatusCode,
        routing::{get, post},
    },
    odysseus_store::{
        blocking,
        notes::{NewNote, Note, NoteError, NotePatch, NoteStore},
    },
    serde_json::{Value, json},
};

use crate::{
    AppState,
    error::{AppError, AppResult},
    identity::{AuthContext, BypassConfig},
    routes::Outbound,
};

/// Mount every `/api/notes` route.
///
/// Returns a `Router<AppState>` without `with_state`, so the caller merges it
/// into a router that applies state exactly once.
pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/notes", get(list).post(create))
        .route("/api/notes/reorder", post(reorder))
        // Reminder dispatch is not available; this is an honest 501, not a
        // success that silently drops the reminder.
        .route("/api/notes/fire-reminder", post(fire_reminder_disabled))
        .route(
            "/api/notes/{id}",
            get(get_one).put(update).delete(delete_one),
        )
        .route("/api/notes/{id}/pin", post(toggle_pin))
        .route("/api/notes/{id}/archive", post(toggle_archive))
        .route("/api/notes/{id}/items/{index}/toggle", post(toggle_item))
}

/// The identity the auth gate decided, or a 401 when it never ran.
fn context_of(auth: Option<&Extension<AuthContext>>) -> AppResult<&AuthContext> {
    auth.map(|extension| &extension.0)
        .ok_or(AppError::Unauthenticated)
}

/// The owner to scope rows to. `None` is the documented single-user mode.
///
/// A bearer token is refused outright: `require_user` is the Python route's
/// contract (`note_routes.py:588-598` → `auth_helpers.py:132-133`). A token
/// resolves to its owner via `effective_user`, and accepting that here would
/// silently hand a narrowly scoped credential full interactive note CRUD.
/// Token callers need a dedicated scope-aware API; none exists for notes yet.
async fn owner_of<'a>(
    state: &AppState,
    context: &'a AuthContext,
    peer: Option<&Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
) -> AppResult<Option<&'a str>> {
    let bypass = BypassConfig {
        auth_disabled: false,
        localhost_bypass: state.localhost_bypass,
        is_configured: state.is_configured().await,
    };
    let is_loopback = peer
        .map(|extension| &extension.0)
        .is_some_and(|info| info.0.ip().is_loopback());
    let user = context.require_user(bypass, is_loopback)?;
    Ok((!user.is_empty()).then_some(user))
}

/// Wall-clock seconds from the injected clock, as an `i64` for timestamps.
fn now_secs(outbound: &Outbound) -> i64 {
    i64::try_from(outbound.clock.now_secs()).unwrap_or(i64::MAX)
}

/// Maps a store failure onto the transport error vocabulary.
fn to_app_error(error: NoteError) -> AppError {
    match error {
        // A missing row and a row belonging to somebody else are one answer.
        NoteError::NotFound => AppError::NotFound(String::from("Note not found")),
        NoteError::NoItems => AppError::BadRequest(String::from("Note has no checklist items")),
        NoteError::ItemIndex { index, .. } => {
            AppError::BadRequest(format!("Item index {index} out of range"))
        }
        NoteError::MalformedItems => {
            AppError::BadRequest(String::from("Note has malformed checklist items"))
        }
        NoteError::Store(error) => AppError::Store(error),
        NoteError::Sqlite(error) => AppError::Store(error.into()),
        NoteError::Json(error) => AppError::Store(error.into()),
        NoteError::NoEntropy => AppError::Unavailable(String::from("no entropy for note id")),
    }
}

/// Validates that a JSON value is a checklist array.
fn check_items(items: Option<&Value>) -> AppResult<()> {
    if items.is_some_and(|value| !value.is_array()) {
        return Err(AppError::BadRequest(String::from("items must be a list")));
    }
    Ok(())
}

/// `POST /api/notes` request body, with the Python's Pydantic defaults.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteCreateBody {
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    items: Option<Value>,
    #[serde(default = "note_type_default")]
    note_type: String,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    pinned: bool,
    #[serde(default)]
    due_date: Option<String>,
    #[serde(default = "source_default")]
    source: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    repeat: Option<String>,
    #[serde(default)]
    sort_order: Option<i64>,
}

fn note_type_default() -> String {
    String::from("note")
}

fn source_default() -> String {
    String::from("user")
}

impl NoteCreateBody {
    /// Applies the remaining `or` defaults and validates the checklist shape.
    fn into_new_note(self) -> AppResult<NewNote> {
        check_items(self.items.as_ref())?;
        Ok(NewNote {
            title: self.title,
            content: self.content,
            items: self.items,
            note_type: self.note_type,
            color: self.color,
            label: self.label,
            pinned: self.pinned,
            due_date: self.due_date,
            source: self.source,
            session_id: self.session_id,
            image_url: self.image_url,
            // Python: `repeat=body.repeat or "none"`.
            repeat: self
                .repeat
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| String::from("none")),
            // Python: `sort_order if ... is not None else 0`.
            sort_order: self.sort_order.unwrap_or(0),
        })
    }
}

/// `PUT /api/notes/{id}` request body; every `None` leaves that column alone.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteUpdateBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    items: Option<Value>,
    #[serde(default)]
    note_type: Option<String>,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    due_date: Option<String>,
    #[serde(default)]
    image_url: Option<String>,
    #[serde(default)]
    repeat: Option<String>,
    #[serde(default)]
    sort_order: Option<i64>,
    #[serde(default)]
    agent_session_id: Option<String>,
}

impl NoteUpdateBody {
    fn into_patch(self) -> AppResult<NotePatch> {
        check_items(self.items.as_ref())?;
        Ok(NotePatch {
            title: self.title,
            content: self.content,
            items: self.items,
            note_type: self.note_type,
            color: self.color,
            label: self.label,
            pinned: self.pinned,
            archived: self.archived,
            due_date: self.due_date,
            image_url: self.image_url,
            repeat: self.repeat,
            sort_order: self.sort_order,
            agent_session_id: self.agent_session_id,
        })
    }
}

/// `GET /api/notes` query string.
#[derive(Debug, serde::Deserialize)]
struct ListQuery {
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    label: Option<String>,
}

/// `GET /api/notes` — the caller's active (or archived) notes.
async fn list(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let label = query.label.filter(|value| !value.is_empty());
    let archived = query.archived;
    let notes: Vec<Note> = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).list(owner.as_deref(), archived, label.as_deref())
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(json!({
        "notes": notes.iter().map(Note::to_json).collect::<Vec<_>>()
    })))
}

/// `POST /api/notes` — create a note owned by the caller.
async fn create(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Extension(outbound): Extension<Outbound>,
    auth: Option<Extension<AuthContext>>,
    Json(body): Json<NoteCreateBody>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let new = body.into_new_note()?;
    let now = now_secs(&outbound);
    let note = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).create(owner.as_deref(), &new, now)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(note.to_json()))
}

/// `GET /api/notes/{id}` — read one note the caller owns.
async fn get_one(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let note = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).get(owner.as_deref(), &id)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(note.to_json()))
}

/// `PUT /api/notes/{id}` — update only the supplied fields.
async fn update(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    Extension(outbound): Extension<Outbound>,
    auth: Option<Extension<AuthContext>>,
    Path(id): Path<String>,
    Json(body): Json<NoteUpdateBody>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let patch = body.into_patch()?;
    let now = now_secs(&outbound);
    let note = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).update(owner.as_deref(), &id, &patch, now)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(note.to_json()))
}

/// `DELETE /api/notes/{id}` — remove one note the caller owns.
async fn delete_one(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).delete(owner.as_deref(), &id)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(json!({"ok": true})))
}

/// `POST /api/notes/{id}/pin` — flip the pinned flag.
async fn toggle_pin(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let pinned = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).toggle_pin(owner.as_deref(), &id)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(json!({"ok": true, "pinned": pinned})))
}

/// `POST /api/notes/{id}/archive` — flip the archived flag.
async fn toggle_archive(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let archived = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).toggle_archive(owner.as_deref(), &id)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(json!({"ok": true, "archived": archived})))
}

/// `POST /api/notes/{id}/items/{index}/toggle` — flip one checklist item.
async fn toggle_item(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Path((id, index)): Path<(String, i64)>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    let items = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).toggle_item(owner.as_deref(), &id, index)
    })
    .await
    .map_err(to_app_error)?;
    Ok(Json(json!({"ok": true, "items": items})))
}

/// `POST /api/notes/reorder` — set `sort_order` to each id's position.
///
/// Accepts a raw JSON body rather than a typed one so a non-list `ids` returns
/// the Python's 400 instead of axum's extractor-specific 422.
async fn reorder(
    State(state): State<AppState>,
    peer: Option<Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    auth: Option<Extension<AuthContext>>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    let context = context_of(auth.as_ref())?;
    let owner = owner_of(&state, context, peer.as_ref())
        .await?
        .map(str::to_owned);
    // Python uses `body.get("ids", [])` and ignores non-string elements:
    // `{}` is an accepted zero-length reorder, `[1, 2]` is accepted with
    // count 2 while no rows match.
    let raw_ids = body.get("ids").and_then(Value::as_array);
    let ignored = raw_ids
        .into_iter()
        .flatten()
        .filter(|value| value.as_str().is_none())
        .count();
    let ids: Vec<String> = raw_ids
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();

    // Python admits legacy NULL-owner rows to an authenticated reorder only in
    // an unconfigured (single-user) deployment.
    let allow_null_owner = !state.is_configured().await;
    let changed = blocking::with_conn((*state.store).clone(), move |conn| {
        NoteStore::new(conn).reorder(owner.as_deref(), &ids, allow_null_owner)
    })
    .await
    .map_err(to_app_error)?;
    // Python's `count` is `len(ids)` including elements it silently ignores.
    let count = changed + ignored;
    Ok(Json(json!({"ok": true, "count": count})))
}

/// `POST /api/notes/fire-reminder` — deliberately disabled.
///
/// Dispatching a reminder calls the LLM, SMTP, ntfy and webhook subsystems,
/// none of which this route owns. Returning a fabricated success would lose the
/// reminder silently (N2), so the endpoint reports that it is unavailable.
async fn fire_reminder_disabled() -> AppResult<Json<Value>> {
    Err(AppError::Status {
        status: StatusCode::NOT_IMPLEMENTED,
        message: String::from(
            "Reminder dispatch is not ported to the Rust server yet; the note's due date is stored but no reminder will be sent",
        ),
    })
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        axum::{body::Body, http::Request},
        odysseus_store::{
            Store, api_tokens::ApiTokenStore, auth::AuthStore, ratelimit, sessions::SessionStore,
        },
        std::sync::Arc,
        tower::ServiceExt as _,
    };

    fn test_state() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(dir.path().join("app.db"));
        store.migrate().expect("migrate");
        let auth = AuthStore::new(store.data_dir().expect("data dir"));
        auth.prepare().expect("prepare");
        let state = AppState {
            api_tokens: Arc::new(ApiTokenStore::new(store.clone())),
            sessions: SessionStore::new(store.clone()),
            auth: Arc::new(auth),
            store: Arc::new(store),
            internal_tool_token: Arc::from("test-token"),
            localhost_bypass: false,
            login_limiter: Arc::new(ratelimit::RateLimiter::new(
                15,
                std::time::Duration::from_secs(60),
            )),
            setup_limiter: Arc::new(ratelimit::RateLimiter::new(
                3,
                std::time::Duration::from_secs(300),
            )),
            request_timeout: std::time::Duration::from_secs(45),
            slow_request_threshold: std::time::Duration::from_secs_f64(0.75),
        };
        (state, dir)
    }

    /// Drives the *production* route table with a real temp SQLite and an
    /// injected identity — no mocks, no network (`AGENTS.md` §11).
    fn router(state: &AppState) -> Router {
        routes().with_state(state.clone())
    }

    fn request(method: &str, uri: &str, body: Option<&Value>, user: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(body.map_or_else(Body::empty, |value| Body::from(value.to_string())))
            .expect("request");
        request
            .extensions_mut()
            .insert(AuthContext::cookie_session(user));
        request.extensions_mut().insert(Outbound::production());
        request
    }

    async fn send(router: Router, request: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(request).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn a_bearer_token_cannot_use_the_interactive_notes_routes() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let mut request = Request::builder()
            .method("GET")
            .uri("/api/notes")
            .body(Body::empty())
            .expect("request");
        request
            .extensions_mut()
            .insert(AuthContext::bearer("tok", "alice", Box::new([])));
        request.extensions_mut().insert(Outbound::production());
        let (status, _) = send(router, request).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn a_loopback_caller_without_a_session_uses_single_user_mode() {
        let (mut state, _dir) = test_state();
        state.localhost_bypass = true;
        let router = router(&state);
        let mut request = Request::builder()
            .method("GET")
            .uri("/api/notes")
            .body(Body::empty())
            .expect("request");
        request.extensions_mut().insert(AuthContext::default());
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                [127, 0, 0, 1],
                40_000,
            ))));
        request.extensions_mut().insert(Outbound::production());
        let (status, body) = send(router, request).await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
    }

    #[tokio::test]
    async fn create_then_read_back_round_trips_every_field() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let payload = json!({
            "title": "Buy milk",
            "content": "two bottles",
            "items": [{"text": "milk", "done": false}],
            "note_type": "checklist",
            "color": "red",
            "label": "errands",
            "pinned": true,
            "due_date": "2026-06-08T09:00:00Z",
            "image_url": "/uploads/x.png",
            "repeat": "weekly",
            "sort_order": 7
        });
        let (status, created) = send(
            router.clone(),
            request("POST", "/api/notes", Some(&payload), "alice"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(created["title"], json!("Buy milk"));
        assert_eq!(created["content"], json!("two bottles"));
        assert_eq!(created["note_type"], json!("checklist"));
        assert_eq!(created["pinned"], json!(true));
        assert_eq!(created["due_date"], json!("2026-06-08T09:00:00Z"));
        assert_eq!(created["sort_order"], json!(7));
        assert_eq!(created["repeat"], json!("weekly"));
        let id = created["id"].as_str().expect("id").to_owned();

        let (status, read) = send(
            router,
            request("GET", &format!("/api/notes/{id}"), None, "alice"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read, created, "read-back must be exact");
    }

    #[tokio::test]
    async fn cross_owner_read_update_delete_and_toggles_are_all_not_found() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let (_, created) = send(
            router.clone(),
            request(
                "POST",
                "/api/notes",
                Some(&json!({"title": "secret"})),
                "alice",
            ),
        )
        .await;
        let id = created["id"].as_str().expect("id").to_owned();

        for (method, path, body) in [
            ("GET", format!("/api/notes/{id}"), None),
            (
                "PUT",
                format!("/api/notes/{id}"),
                Some(json!({"title": "hijack"})),
            ),
            ("DELETE", format!("/api/notes/{id}"), None),
            ("POST", format!("/api/notes/{id}/pin"), None),
            ("POST", format!("/api/notes/{id}/archive"), None),
            ("POST", format!("/api/notes/{id}/items/0/toggle"), None),
        ] {
            let (status, _) =
                send(router.clone(), request(method, &path, body.as_ref(), "bob")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{method} {path} must be 404");
            assert_ne!(status, StatusCode::FORBIDDEN, "no existence oracle");
        }

        // Bob cannot see it in a list either, and alice's note is untouched.
        let (_, listed) = send(router.clone(), request("GET", "/api/notes", None, "bob")).await;
        assert_eq!(listed["notes"], json!([]));
        let (_, alice) = send(
            router,
            request("GET", &format!("/api/notes/{id}"), None, "alice"),
        )
        .await;
        assert_eq!(alice["title"], json!("secret"));
    }

    /// Due dates remain opaque through the HTTP layer — the shapes exercised by
    /// the Python reminder tests must all survive a create/read round trip.
    #[tokio::test]
    async fn due_date_edge_shapes_survive_the_http_round_trip() {
        let (state, _dir) = test_state();
        let router = router(&state);
        for due in [
            "2026-06-08T09:00:00",
            "2026-06-08 09:00:00",
            "3pm today",
            "2:30pm tomorrow",
            "today at 3pm",
            "",
        ] {
            let (status, created) = send(
                router.clone(),
                request(
                    "POST",
                    "/api/notes",
                    Some(&json!({"due_date": due})),
                    "alice",
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let id = created["id"].as_str().expect("id").to_owned();
            let (_, read) = send(
                router.clone(),
                request("GET", &format!("/api/notes/{id}"), None, "alice"),
            )
            .await;
            assert_eq!(read["due_date"], json!(due), "due_date changed: {due}");
        }
    }

    #[tokio::test]
    async fn item_toggle_and_reorder_work_and_fire_reminder_is_disabled() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let (_, a) = send(
            router.clone(),
            request(
                "POST",
                "/api/notes",
                Some(&json!({"items": [{"text": "one", "done": false}]})),
                "alice",
            ),
        )
        .await;
        let id = a["id"].as_str().expect("id").to_owned();

        let (status, toggled) = send(
            router.clone(),
            request(
                "POST",
                &format!("/api/notes/{id}/items/0/toggle"),
                None,
                "alice",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(toggled["items"][0]["done"], json!(true));

        let (status, reordered) = send(
            router.clone(),
            request(
                "POST",
                "/api/notes/reorder",
                Some(&json!({"ids": [id]})),
                "alice",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reordered["count"], json!(1));

        let (status, disabled) = send(
            router,
            request(
                "POST",
                "/api/notes/fire-reminder",
                Some(&json!({"note_id": id})),
                "alice",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        // A 5xx body is deliberately redacted to "Internal error" by the
        // transport layer; the reason is traced, not sent to the caller.
        assert_eq!(disabled["message"], json!("Internal error"));
    }

    #[tokio::test]
    async fn reorder_accepts_python_shape_with_missing_or_non_string_ids() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let (status, body) = send(
            router.clone(),
            request("POST", "/api/notes/reorder", Some(&json!({})), "alice"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], json!(0));

        let (status, body) = send(
            router,
            request(
                "POST",
                "/api/notes/reorder",
                Some(&json!({"ids": [1, 2]})),
                "alice",
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["count"], json!(2));
    }

    #[tokio::test]
    async fn a_request_without_an_identity_is_rejected() {
        let (state, _dir) = test_state();
        let router = router(&state);
        let request = Request::builder()
            .uri("/api/notes")
            .body(Body::empty())
            .expect("request");
        let (status, _) = send(router, request).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
