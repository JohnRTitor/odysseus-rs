//! T0206 / T0207 — the session HTTP routes.
//!
//! Four properties are worth proving, and only one of them is about the
//! session data:
//!
//! 1. **Ownership is enforced, and a mismatch is a 404.** A 403 would confirm
//!    that the row exists, which is a row-existence oracle (`AGENTS.md` §7).
//!    The Python draws the same line (`session_routes.py:104-130`).
//! 2. **A bearer token resolves to its owner.** `effective_user` is the
//!    difference between a token seeing the owner's sessions and seeing
//!    nothing, and the two are the same string for a cookie session — so a
//!    test that only drove cookie sessions could not tell the difference.
//! 3. **The export cannot be walked out of.** The file name carries the
//!    session's name, which the user chose, and it lands in a response header.
//! 4. **`POST /api/sessions/save` is a documented no-op.** The Python's
//!    `save_sessions()` has an empty body (`core/session_manager.py:709`); the
//!    route survives for client compatibility and answers 200.
//!
//! The fixtures use a **real** SQLite database and **real** bearer tokens
//! minted through the real store: a mock would not exercise the owner filter,
//! which is the thing under test.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{
        body::Body,
        http::{Request, StatusCode, header},
    },
    odysseus_store::{
        Store,
        api_tokens::{ApiTokenStore, NewToken, ScopeRequest},
        auth::{AuthOwners, AuthStore},
        model_endpoints::{Caller, ModelEndpointStore, NewEndpoint},
        sessions::{NewMessage, NewSession, SessionStore},
    },
    std::{collections::BTreeMap, sync::Arc, time::Duration},
    tower::ServiceExt as _,
};

use odysseus_web::{
    AppState,
    middleware::auth::SESSION_COOKIE,
    routes::{Outbound, RouteClock, UnavailableTransport},
};

/// A valid Fernet key, written to `data/.app_key` so an endpoint can be sealed.
///
/// The same constant the store's own crypto test uses
/// (`crates/store/src/crypto.rs`); it is a *key*, not a secret.
const TEST_FERNET_KEY: &str = "ABEiM0RVZneImaq7zN3u_wECAwQFBgcICQoLDA0ODxA=";

/// The instant the test's clock is pinned to.
///
/// 2023-11-14T22:13:20Z — an arbitrary but fixed moment, so the export's file
/// name is deterministic.
const NOW: u64 = 1_700_000_000;

/// The same instant as a float, which is what the store's columns hold.
const NOW_F64: f64 = 1_700_000_000.0;

/// A clock the test controls.
#[derive(Debug)]
struct FixedClock;

impl RouteClock for FixedClock {
    fn now_secs(&self) -> u64 {
        NOW
    }
}

/// A configured install with two accounts and three bearer tokens.
struct Harness {
    state: AppState,
    /// A browser session token per account.
    sessions: BTreeMap<String, String>,
    /// A token owned by `alice`, carrying the default `chat` scope.
    alice_token: String,
    /// A token owned by `bob`, carrying the default `chat` scope.
    bob_token: String,
    /// A token owned by `alice` whose only scope is `todos:read`.
    narrow_token: String,
    /// How many sessions the fixture has created, so their ids never depend
    /// on their names — a name may contain a slash, and a session id ends up
    /// in a URL path.
    created: std::sync::atomic::AtomicUsize,
    /// The directory the database lives in.
    ///
    /// Kept, not detached: `keep()` would leave an `app.db` and an `.app_key`
    /// in `/tmp` for every test run, forever.
    dir: tempfile::TempDir,
}

impl Harness {
    /// Builds the fixture.
    ///
    /// Asynchronous because it mints real bearer tokens, and minting one runs
    /// bcrypt at cost 12 — the same path production takes.
    async fn new() -> Self {
        Self::build(false).await
    }

    /// Builds the fixture with the loopback bypass on.
    ///
    /// The bypass is the Python's single-user mode: a loopback caller is let
    /// through with **no** identity, so the routes see an empty owner and
    /// apply no owner filter at all (`auth_helpers.py:195-196`).
    async fn single_user() -> Self {
        Self::build(true).await
    }

    /// Builds the fixture.
    async fn build(localhost_bypass: bool) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write the key");

        let auth = AuthStore::new(path);
        auth.prepare().expect("prepare auth store");
        auth.create_user("alice", "correct horse battery", true)
            .expect("create admin");
        auth.create_user("bob", "correct horse battery", false)
            .expect("create user");
        let sessions = BTreeMap::from([
            (
                "alice".to_owned(),
                auth.issue_token("alice").expect("issue"),
            ),
            ("bob".to_owned(), auth.issue_token("bob").expect("issue")),
        ]);

        let tokens = ApiTokenStore::new(store.clone());
        let resolver = Arc::new(AuthOwners::new(auth.clone()));
        let alice_token = mint(&tokens, &resolver, "alice", ScopeRequest::Unset).await;
        let bob_token = mint(&tokens, &resolver, "bob", ScopeRequest::Unset).await;
        let narrow_token = mint(
            &tokens,
            &resolver,
            "alice",
            ScopeRequest::Text(String::from("todos:read")),
        )
        .await;

        let state = AppState {
            api_tokens: Arc::new(tokens),
            sessions: odysseus_store::sessions::SessionStore::new(store.clone()),
            auth: Arc::new(auth),
            store: Arc::new(store),
            internal_tool_token: Arc::from("t"),
            localhost_bypass,
            login_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                odysseus_web::routes::auth::LOGIN_MAX_REQUESTS,
                Duration::from_secs(odysseus_web::routes::auth::LOGIN_WINDOW_SECONDS),
            )),
            setup_limiter: Arc::new(odysseus_store::ratelimit::RateLimiter::new(
                odysseus_web::routes::auth::SETUP_MAX_REQUESTS,
                Duration::from_secs(odysseus_web::routes::auth::SETUP_WINDOW_SECONDS),
            )),
            request_timeout: Duration::from_secs(45),
            slow_request_threshold: Duration::from_secs_f64(0.75),
        };
        Self {
            state,
            sessions,
            alice_token,
            bob_token,
            narrow_token,
            created: std::sync::atomic::AtomicUsize::new(0),
            dir,
        }
    }

    /// Creates a session owned by `owner`.
    async fn session(&self, owner: &str, name: &str, model: &str) -> String {
        self.session_with_owner(owner, name, model).await
    }

    /// Creates a session with **no owner** — a shared session.
    ///
    /// The Python's shared row has a `NULL` owner; the store writes an empty
    /// one and reads both as the empty string, and the owner rule cannot tell
    /// them apart: a row with no owner belongs to nobody either way.
    async fn shared_session(&self, name: &str) -> String {
        self.session_with_owner("", name, "gpt-4").await
    }

    /// Creates a session with the given owner.
    async fn session_with_owner(&self, owner: &str, name: &str, model: &str) -> String {
        let count = self
            .created
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!("session-{count}");
        let store = SessionStore::new((*self.state.store).clone());
        store
            .create(NewSession {
                id: id.clone(),
                name: name.to_owned(),
                endpoint_url: String::from("http://localhost:1234/v1/chat/completions"),
                model: model.to_owned(),
                owner: owner.to_owned(),
                rag: false,
                now: NOW_F64,
            })
            .await
            .expect("create a session");
        id
    }

    /// Appends a message to a session.
    async fn message(&self, session_id: &str, role: &str, content: &str) {
        let store = SessionStore::new((*self.state.store).clone());
        store
            .add_message(
                session_id,
                NewMessage::new(
                    format!("{session_id}-{role}-{content}"),
                    role,
                    content,
                    NOW_F64,
                ),
            )
            .await
            .expect("append a message");
    }

    /// Registers a model endpoint owned by `owner`.
    fn endpoint(&self, owner: &str, name: &str, base_url: &str) -> String {
        let key = odysseus_store::crypto::load_key(self.dir.path().join(".app_key")).expect("key");
        let conn = self.state.store.connect().expect("connect");
        let store = ModelEndpointStore::new(&conn, &key);
        store
            .create(
                &Caller::user(owner),
                &NewEndpoint {
                    name: name.to_owned(),
                    base_url: base_url.to_owned(),
                    ..NewEndpoint::default()
                },
            )
            .expect("create an endpoint")
            .id
            .to_string()
    }

    /// A request as `user`, with the clock pinned.
    fn request(&self, user: &str, method: &str, uri: &str) -> Request<Body> {
        let session = self
            .sessions
            .get(user)
            .expect("a session for the user")
            .clone();
        build(
            method,
            uri,
            Some(("cookie", format!("{SESSION_COOKIE}={session}"))),
        )
    }

    /// Sends a request through the production router.
    async fn send(&self, request: Request<Body>) -> axum::response::Response {
        odysseus_web::app::router(&self.state)
            .oneshot(request)
            .await
            .expect("the router answers")
    }
}

/// A request from a loopback peer, with **no** credential.
///
/// The connection info is not decoration: without it the auth gate has no peer
/// address, cannot apply the loopback bypass, and the request never reaches
/// the route. With it, the gate lets the request through with no identity —
/// the Python's single-user mode, where there is no owner to filter by and
/// every row is the caller's.
fn loopback_request(method: &str, uri: &str) -> Request<Body> {
    let mut request = build(method, uri, None);
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40_000,
        ))));
    request
}

/// Builds a request with one optional header.
fn build(method: &str, uri: &str, credential: Option<(&str, String)>) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some((name, value)) = credential {
        builder = builder.header(name, value);
    }
    let mut request = builder.body(Body::empty()).expect("a request");
    // The clock is pinned so the export's file name is deterministic. The
    // transport is the production default: this build has no HTTP client, and
    // a route that needed one would say so rather than reach the network.
    request.extensions_mut().insert(Outbound {
        transport: Arc::new(UnavailableTransport) as Arc<dyn odysseus_web::routes::HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

/// A request carrying a bearer token, with the clock pinned.
fn token_request(token: &str, method: &str, uri: &str) -> Request<Body> {
    build(
        method,
        uri,
        Some(("authorization", format!("Bearer {token}"))),
    )
}

/// Mints a bearer token owned by `owner`.
async fn mint(
    tokens: &ApiTokenStore,
    resolver: &Arc<AuthOwners>,
    owner: &str,
    scopes: ScopeRequest,
) -> String {
    tokens
        .create(
            NewToken {
                name: format!("{owner}'s token"),
                owner: owner.to_owned(),
                scopes,
                profile: None,
            },
            Arc::clone(resolver) as Arc<dyn odysseus_store::api_tokens::OwnerResolver>,
        )
        .await
        .expect("mint a token")
        .raw
        .expose()
        .to_owned()
}

/// The body of a response, read as text.
async fn body_of(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The body of a response, read as JSON.
async fn json_of(response: axum::response::Response) -> serde_json::Value {
    let body = body_of(response).await;
    serde_json::from_str(&body).unwrap_or(serde_json::Value::Null)
}

/// The `Content-Disposition` of a response.
fn disposition_of(response: &axum::response::Response) -> String {
    response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// Ownership
// ---------------------------------------------------------------------------

/// The list carries the caller's own sessions and nobody else's.
///
/// The Python's `test_session_list_owner_scope.py` is the specification: the
/// enrichment query used to fetch rows for *all* owners, and the fix was to
/// scope it.
#[tokio::test]
async fn the_list_carries_the_callers_sessions_and_nobody_elses() {
    let harness = Harness::new().await;
    harness.session("alice", "alice session", "gpt-4").await;
    harness.session("bob", "bob session", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    let names = body
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();

    assert!(
        names.contains(&String::from("alice session")),
        "the caller's own session must be listed: {names:?}"
    );
    assert!(
        !names.contains(&String::from("bob session")),
        "another user's session must not be listed: {names:?}"
    );
}

/// T4470 — the main listing has **no** `search` parameter; only the archive
/// browser does.
///
/// The Python source is the specification: `list_sessions(request)`
/// (`session_routes.py:250-251`) takes no search argument, while
/// `list_archived_sessions(request, search: str = "", ...)`
/// (`:799`) filters `DbSession.name.ilike("%search%")` with wildcards escaped
/// (`:808-810`). A `?search=` on `/api/sessions` is therefore ignored, and
/// the same query on `/api/sessions/archived` filters the caller's own rows.
#[tokio::test]
async fn only_the_archive_browser_filters_by_search() {
    let harness = Harness::new().await;
    harness.session("alice", "alpha report", "gpt-4").await;
    harness.session("alice", "beta plan", "gpt-4").await;
    let archived = harness.session("alice", "archive report", "gpt-4").await;
    harness
        .state
        .sessions
        .set_archived(&archived, true, NOW_F64)
        .await
        .expect("archive a session");

    // The main listing ignores `search` exactly like the Python handler, and
    // stays owner-scoped whether or not the query is present.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions?search=report"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    let mut names = body
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        ["alpha report", "beta plan"],
        "the main listing must not filter on `search`"
    );

    // The archive browser does filter, case-insensitively, on the name.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions/archived?search=REPORT"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["total"], 1);
    let names = body["sessions"]
        .as_array()
        .expect("a page")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(names, ["archive report"]);
}

/// Another user's session is a **404**, never a 403.
///
/// A 403 would confirm that the row exists, which is a row-existence oracle
/// (`AGENTS.md` §7). Every route that touches one session answers the same
/// way.
#[tokio::test]
async fn another_users_session_is_not_found_and_not_forbidden() {
    let harness = Harness::new().await;
    let sid = harness.session("bob", "bob session", "gpt-4").await;

    for (method, uri) in [
        ("GET", format!("/api/session/{sid}/export")),
        ("PATCH", format!("/api/session/{sid}")),
        ("DELETE", format!("/api/session/{sid}")),
        ("POST", format!("/api/session/{sid}/archive")),
        ("POST", format!("/api/session/{sid}/important")),
    ] {
        let mut request = harness.request("alice", method, &uri);
        // A well-formed body, so the answer is the ownership check and not a
        // body rejection: a 400 would be the same for a session that does not
        // exist, so it leaks nothing, but it would not prove the 404.
        match method {
            "PATCH" => with_form(&mut request, "name=stolen"),
            "POST" => with_form(&mut request, "important=true"),
            _ => {}
        }
        let response = harness.send(request).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{method} {uri} must be a 404 for another user's session"
        );
        assert_ne!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} must not be a 403: that confirms the row exists"
        );
    }
}

/// A bearer token resolves to its owner, so it sees the owner's sessions.
///
/// The token is the *only* way to tell the two identities apart: for a cookie
/// session `effective_user()` and `current_user()` are the same string.
#[tokio::test]
async fn a_bearer_token_resolves_to_its_owner() {
    let harness = Harness::new().await;
    harness.session("alice", "alice session", "gpt-4").await;
    harness.session("bob", "bob session", "gpt-4").await;

    let response = harness
        .send(token_request(&harness.alice_token, "GET", "/api/sessions"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    let names = body
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();

    assert!(
        names.contains(&String::from("alice session")),
        "a token must see its owner's sessions: {names:?}"
    );
    assert!(
        !names.contains(&String::from("bob session")),
        "a token must not see another account's sessions: {names:?}"
    );
}

/// A token owned by somebody else does not reach the session.
#[tokio::test]
async fn a_token_owned_by_another_user_does_not_see_the_session() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "alice session", "gpt-4").await;

    let response = harness
        .send(token_request(
            &harness.bob_token,
            "GET",
            &format!("/api/session/{sid}/export"),
        ))
        .await;

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a token must not reach another account's session"
    );
    assert_ne!(response.status(), StatusCode::FORBIDDEN);
}

/// A token without the `chat` scope is refused.
///
/// The Python mounts the whole session router behind
/// `require_chat_api_token_scope` (`session_routes.py:134-138`).
#[tokio::test]
async fn a_token_without_the_chat_scope_is_refused() {
    let harness = Harness::new().await;
    harness.session("alice", "alice session", "gpt-4").await;

    let response = harness
        .send(token_request(&harness.narrow_token, "GET", "/api/sessions"))
        .await;

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a token without the chat scope must not reach the session routes"
    );
}

/// An unauthenticated caller is refused before any row is read.
#[tokio::test]
async fn an_unauthenticated_caller_is_refused() {
    let harness = Harness::new().await;
    harness.session("alice", "alice session", "gpt-4").await;

    let response = harness.send(build("GET", "/api/sessions", None)).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// ---------------------------------------------------------------------------
// The shared row
// ---------------------------------------------------------------------------

/// A **shared** session — one with no owner — is not the caller's.
///
/// The Python's `_verify_session_owner` (`routes/session_routes.py:104-130`)
/// reads the stored owner and answers 404 when it differs from the caller's:
///
/// ```python
/// if user and row.owner != user:
///     raise HTTPException(404, f"Session {session_id} not found")
/// ```
///
/// A null owner differs from every user, so a shared session is a 404 like any
/// other row the caller may not see. The store applies the same strict rule
/// (`owner = :owner`), and the route has to as well: it used to admit a shared
/// row, and the store then answered with an **empty transcript** — so a shared
/// session was a session that existed, was listed as reachable, and carried
/// nothing.
#[tokio::test]
async fn a_shared_session_is_not_found_for_a_signed_in_caller() {
    let harness = Harness::new().await;
    let sid = harness.shared_session("Shared chat").await;
    harness.message(&sid, "user", "a secret").await;

    for (method, uri) in [
        ("GET", format!("/api/session/{sid}/export")),
        ("PATCH", format!("/api/session/{sid}")),
        ("DELETE", format!("/api/session/{sid}")),
        ("POST", format!("/api/session/{sid}/archive")),
    ] {
        let mut request = harness.request("alice", method, &uri);
        match method {
            "PATCH" => with_form(&mut request, "name=stolen"),
            "POST" => with_form(&mut request, "important=true"),
            _ => {}
        }
        let response = harness.send(request).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{method} {uri} must be a 404 for a shared session"
        );
        assert_ne!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{method} {uri} must not be a 403: that confirms the row exists"
        );
    }
}

/// A shared session is not in the caller's list either.
///
/// The Python's list route filters on `owner == user` outright
/// (`core/session_manager.py:700-707`), so a session with no owner is not in
/// it. The store's `list_enriched` applies the same rule to the session rows
/// — while the *documents and images* it reaches are filtered with the wider
/// `owner_filter`, which does admit a shared row.
#[tokio::test]
async fn a_shared_session_is_not_in_the_list() {
    let harness = Harness::new().await;
    harness.shared_session("Shared chat").await;
    harness.session("alice", "alice session", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    let names = body
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();

    assert!(
        names.contains(&String::from("alice session")),
        "the caller's own session must be listed: {names:?}"
    );
    assert!(
        !names.contains(&String::from("Shared chat")),
        "a shared session must not be listed: {names:?}"
    );
}

/// With **no** user there is no comparison at all, and every row is reachable.
///
/// The Python's `_verify_session_owner` compares only `if user`, so a
/// single-user install (auth disabled, the loopback bypass, an unconfigured
/// first run) reaches every session — including a shared one. The store's
/// owner scope behaves the same way: an empty owner filters nothing.
#[tokio::test]
async fn a_shared_session_is_reachable_when_there_is_no_user() {
    let harness = Harness::single_user().await;
    let sid = harness.shared_session("Shared chat").await;
    harness.message(&sid, "user", "a secret").await;

    let response = harness
        .send(loopback_request(
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt"),
        ))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "with no user there is no owner filter"
    );
    let body = body_of(response).await;
    assert!(
        body.contains("a secret"),
        "the transcript must be the session's own: {body}"
    );
}

/// The state holds **one** session store, so its cache is warm across requests.
///
/// The store's metadata cache is the bounded LRU that replaced the Python's
/// unbounded `sessions` dict (T0201). While the routes built a store per
/// request, the cache was cold every time — the read it avoided was exactly
/// the read it forced. The state now holds the store, and the router's clone
/// of the state shares it.
#[tokio::test]
async fn the_session_cache_is_warm_after_a_request() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "alice session", "gpt-4").await;
    assert_eq!(
        harness.state.sessions.cache().len(),
        0,
        "the cache starts cold"
    );

    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    assert_eq!(
        harness.state.sessions.cache().len(),
        1,
        "the request must have warmed the state's own cache: a store built per \
         request would leave it empty"
    );
}

/// The list carries the Python's keys.
///
/// The list is now one statement in the store ([`SessionStore::list_enriched`])
/// rather than a metadata list plus a widening enrichment query, so the shape
/// of the answer is pinned here: the frontend reads these keys.
#[tokio::test]
async fn the_list_carries_the_pythons_keys() {
    let harness = Harness::new().await;
    harness.session("alice", "alice session", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    let item = body
        .as_array()
        .expect("a list")
        .first()
        .expect("one session")
        .as_object()
        .expect("an object");
    for key in [
        "id",
        "name",
        "model",
        "endpoint_url",
        "rag",
        "archived",
        "folder",
        "total_tokens",
        "is_important",
        "created_at",
        "updated_at",
        "last_message_at",
        "has_documents",
        "has_images",
        "mode",
        "message_count",
    ] {
        assert!(
            item.contains_key(key),
            "the list must carry `{key}`: {body}"
        );
    }
}

// ---------------------------------------------------------------------------
// The export
// ---------------------------------------------------------------------------

/// The export offers the four formats the Python has.
#[tokio::test]
async fn the_export_offers_the_four_formats() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat about Rust", "gpt-4").await;
    harness.message(&sid, "user", "hello").await;
    harness.message(&sid, "assistant", "hi there").await;

    for (format, content_type) in [
        ("md", "text/markdown"),
        ("txt", "text/plain"),
        ("json", "application/json"),
        ("html", "text/html"),
    ] {
        let response = harness
            .send(harness.request(
                "alice",
                "GET",
                &format!("/api/session/{sid}/export?fmt={format}"),
            ))
            .await;
        assert_eq!(response.status(), StatusCode::OK, "the {format} export");

        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some(content_type),
            "the {format} export's content type"
        );

        let disposition = disposition_of(&response);
        assert!(
            disposition.starts_with("attachment; filename="),
            "the {format} export must be an attachment: {disposition}"
        );

        let body = body_of(response).await;
        assert!(
            body.contains("hello") && body.contains("hi there"),
            "the {format} export must carry the transcript: {body}"
        );
    }
}

/// A multimodal turn is exported as its text, not as its raw blocks.
///
/// The Python's `test_session_export_nonstring_content.py` is the
/// specification: the exporters used to mangle a multimodal turn.
#[tokio::test]
async fn a_multimodal_turn_is_exported_as_its_text() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;
    harness
        .message(
            &sid,
            "user",
            r#"[{"type":"text","text":"describe this"},{"type":"image_url","image_url":{"url":"x"}}]"#,
        )
        .await;

    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_of(response).await;
    assert!(
        body.contains("describe this"),
        "the text block must be exported: {body}"
    );
    assert!(
        !body.contains("image_url"),
        "the raw blocks must not leak into the text export: {body}"
    );

    // The JSON export keeps the blocks, as the Python's does.
    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=json"),
        ))
        .await;
    let body = json_of(response).await;
    let content = &body["messages"][0]["content"];
    assert!(
        content.is_array(),
        "the JSON export carries the content blocks: {body}"
    );
    assert_eq!(content[0]["text"], "describe this", "{body}");
}

/// The JSON export carries the Python's shape.
#[tokio::test]
async fn the_json_export_carries_the_pythons_shape() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat about Rust", "gpt-4").await;
    harness.message(&sid, "user", "hello").await;

    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=json"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["name"], "Chat about Rust");
    assert_eq!(body["model"], "gpt-4");
    assert!(body["exported"].is_string(), "{body}");
    let messages = body["messages"].as_array().expect("a message list");
    assert_eq!(messages.len(), 1, "{body}");
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "hello");
}

/// A session named `../../etc/passwd` cannot escape the download directory.
///
/// The file name carries the session's name, and the session's name is the
/// user's to choose — so it is attacker-influenced text in a response header.
#[tokio::test]
async fn a_session_named_after_a_path_cannot_escape() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "../../etc/passwd", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "GET", &format!("/api/session/{sid}/export?fmt=md")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let disposition = disposition_of(&response);
    let filename = disposition
        .split_once("filename=")
        .map(|(_, name)| name.to_owned())
        .unwrap_or_default();

    assert!(
        !filename.contains('/'),
        "the file name must not contain a path separator: {filename}"
    );
    assert!(
        !filename.contains('\\'),
        "the file name must not contain a path separator: {filename}"
    );
    assert!(
        !filename.contains(".."),
        "the file name must not contain a parent-directory reference: {filename}"
    );
    assert!(
        std::path::Path::new(&filename)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("md")),
        "the file name must keep its extension: {filename}"
    );
}

/// A caller-supplied file name is sanitised the same way.
#[tokio::test]
async fn a_caller_supplied_filename_cannot_escape() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt&filename=..%2F..%2Fetc%2Fpasswd"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let disposition = disposition_of(&response);
    let filename = disposition
        .split_once("filename=")
        .map(|(_, name)| name.to_owned())
        .unwrap_or_default();

    assert!(
        !filename.contains('/'),
        "the file name must not contain a path separator: {filename}"
    );
    assert!(
        !filename.contains(".."),
        "the file name must not contain a parent-directory reference: {filename}"
    );
}

/// A file name cannot inject a header.
///
/// The `Content-Disposition` value is built from text the caller chose, so a
/// newline in it would end the header and start another one.
#[tokio::test]
async fn a_caller_supplied_filename_cannot_inject_a_header() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt&filename=evil%0d%0aX-Injected:%20yes"),
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    assert!(
        response.headers().get("x-injected").is_none(),
        "the file name must not be able to add a header"
    );
    let disposition = disposition_of(&response);
    assert!(
        !disposition.contains('\r') && !disposition.contains('\n'),
        "the disposition must be one line: {disposition:?}"
    );
}

// ---------------------------------------------------------------------------
// The rest of the surface
// ---------------------------------------------------------------------------

/// `POST /api/sessions/save` is a documented no-op that answers 200.
///
/// The Python's `save_sessions()` has an empty body
/// (`core/session_manager.py:709-710`); the route is kept for client
/// compatibility.
#[tokio::test]
async fn the_save_route_is_a_documented_no_op() {
    let harness = Harness::new().await;

    let response = harness
        .send(harness.request("alice", "POST", "/api/sessions/save"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["ok"], true, "{body}");
}

/// A session can be renamed.
#[tokio::test]
async fn a_session_can_be_renamed() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Old name", "gpt-4").await;

    let mut request = harness.request("alice", "PATCH", &format!("/api/session/{sid}"));
    with_form(&mut request, "name=New%20name");
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["id"], sid.as_str(), "{body}");
    assert_eq!(body["name"], "New name", "{body}");

    // The list must show the new name.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body[0]["name"], "New name", "{body}");
}

/// A session can be filed, and unfiled.
#[tokio::test]
async fn a_session_can_be_filed_and_unfiled() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let mut request = harness.request("alice", "PATCH", &format!("/api/session/{sid}"));
    with_form(&mut request, "folder=Research");
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["folder"], "Research", "{body}");

    // The list carries the folder.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body[0]["folder"], "Research", "{body}");

    // Clearing it answers with a null folder, as the Python does
    // (`session_routes.py:518`).
    let mut request = harness.request("alice", "PATCH", &format!("/api/session/{sid}"));
    with_form(&mut request, "folder=");
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert!(
        body.as_object().expect("an object").contains_key("folder"),
        "the key must be present when the folder was cleared: {body}"
    );
    assert!(body["folder"].is_null(), "{body}");
}

/// A session can switch model and endpoint.
#[tokio::test]
async fn a_session_can_switch_model_and_endpoint() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let mut request = harness.request("alice", "PATCH", &format!("/api/session/{sid}"));
    with_form(
        &mut request,
        "model=gpt-4o&endpoint_url=http%3A%2F%2Flocalhost%3A4321%2Fv1",
    );
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["model"], "gpt-4o", "{body}");
    assert_eq!(body["endpoint_url"], "http://localhost:4321/v1", "{body}");

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body[0]["model"], "gpt-4o", "{body}");
    assert_eq!(
        body[0]["endpoint_url"], "http://localhost:4321/v1",
        "{body}"
    );
}

/// The same `PATCH` accepts a JSON body.
#[tokio::test]
async fn the_patch_accepts_json_as_well_as_a_form() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Old name", "gpt-4").await;

    let mut request = harness.request("alice", "PATCH", &format!("/api/session/{sid}"));
    with_json(&mut request, r#"{"name":"From JSON"}"#);
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["name"], "From JSON", "{body}");
}

/// A session can be pinned, and a pinned session refuses to be deleted.
#[tokio::test]
async fn a_pinned_session_refuses_to_be_deleted() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Pinned", "gpt-4").await;

    let mut request = harness.request("alice", "POST", &format!("/api/session/{sid}/important"));
    with_form(&mut request, "important=true");
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["status"], "success", "{body}");
    assert_eq!(body["is_important"], true, "{body}");

    let response = harness
        .send(harness.request("alice", "DELETE", &format!("/api/session/{sid}")))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = json_of(response).await;
    assert_eq!(
        body["error"], "SESSION_STARRED",
        "the frontend branches on this code: {body}"
    );
}

/// A session can be archived and unarchived, and the archive lists it.
#[tokio::test]
async fn a_session_can_be_archived_and_restored() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Old chat", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "POST", &format!("/api/session/{sid}/archive")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["status"], "archived", "{body}");

    // An archived session leaves the active list.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert!(
        body.as_array().expect("a list").is_empty(),
        "an archived session must leave the active list: {body}"
    );

    // And appears in the archive.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions/archived"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["sessions"][0]["id"], sid.as_str(), "{body}");

    let response = harness
        .send(harness.request("alice", "POST", &format!("/api/session/{sid}/unarchive")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["status"], "unarchived", "{body}");
}

/// The archive browser filters by name and by model.
#[tokio::test]
async fn the_archive_browser_filters() {
    let harness = Harness::new().await;
    let one = harness.session("alice", "First chat", "gpt-4o").await;
    let two = harness.session("alice", "Second chat", "claude-3").await;
    harness.session("bob", "Bob chat", "gpt-4o").await;
    for sid in [&one, &two] {
        let response = harness
            .send(harness.request("alice", "POST", &format!("/api/session/{sid}/archive")))
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions/archived?search=First"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["sessions"][0]["id"], one.as_str(), "{body}");

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions/archived?model=gpt-4"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body["total"], 1, "{body}");
    assert_eq!(body["sessions"][0]["id"], one.as_str(), "{body}");
}

/// The list hides the ephemeral sessions.
///
/// `Nobody` and `Incognito` are scratch conversations, not chats
/// (`session_routes.py:353-355`).
#[tokio::test]
async fn the_list_hides_the_ephemeral_sessions() {
    let harness = Harness::new().await;
    harness.session("alice", "Nobody", "gpt-4").await;
    harness.session("alice", "Incognito", "gpt-4").await;
    harness.session("alice", "A real chat", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    let names = body
        .as_array()
        .expect("a list")
        .iter()
        .map(|item| item["name"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();

    assert!(
        names.contains(&String::from("A real chat")),
        "the real chat must be listed: {names:?}"
    );
    assert!(
        !names.contains(&String::from("Nobody")) && !names.contains(&String::from("Incognito")),
        "the ephemeral sessions must be hidden: {names:?}"
    );
}

/// A session can be created.
#[tokio::test]
async fn a_session_can_be_created() {
    let harness = Harness::new().await;

    let mut request = harness.request("alice", "POST", "/api/session");
    with_form(
        &mut request,
        "name=New%20chat&endpoint_url=http%3A%2F%2Flocalhost%3A1234%2Fv1&model=gpt-4&skip_validation=true",
    );
    let response = harness.send(request).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "the body must be accepted"
    );

    let body = json_of(response).await;
    assert!(
        body["id"].as_str().is_some_and(|id| !id.is_empty()),
        "{body}"
    );
    assert_eq!(body["name"], "New chat", "{body}");
    assert_eq!(body["model"], "gpt-4", "{body}");
    assert_eq!(body["rag"], false, "{body}");
    assert_eq!(body["archived"], false, "{body}");

    // The new session belongs to the caller.
    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body.as_array().expect("a list").len(), 1, "{body}");
}

/// A delegated credential may not ask to skip the model check.
///
/// The Python refuses both `skip_validation` and an endpoint credential for a
/// bearer token (`session_routes.py:173-186`).
#[tokio::test]
async fn a_token_may_not_skip_the_model_check() {
    let harness = Harness::new().await;

    let mut request = token_request(&harness.alice_token, "POST", "/api/session");
    with_form(
        &mut request,
        "endpoint_url=http%3A%2F%2Flocalhost%3A1234%2Fv1&model=gpt-4&skip_validation=true",
    );
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

/// Messages can be injected into a session.
#[tokio::test]
async fn messages_can_be_injected() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let mut request = harness.request(
        "alice",
        "POST",
        &format!("/api/session/{sid}/inject_messages"),
    );
    with_json(
        &mut request,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["ok"], true, "{body}");
    assert_eq!(body["count"], 1, "{body}");

    // The message is in the transcript.
    let response = harness
        .send(harness.request(
            "alice",
            "GET",
            &format!("/api/session/{sid}/export?fmt=txt"),
        ))
        .await;
    let body = body_of(response).await;
    assert!(body.contains("[USER]"), "{body}");
    assert!(body.contains("hi"), "{body}");
}

/// A session can be deleted.
#[tokio::test]
async fn a_session_can_be_deleted() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "DELETE", &format!("/api/session/{sid}")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["status"], "deleted", "{body}");

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body.as_array().expect("a list").len(), 0, "{body}");
}

/// The beacon delete is the same delete.
#[tokio::test]
async fn the_beacon_delete_is_the_same_delete() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    let response = harness
        .send(harness.request("alice", "POST", &format!("/api/session/{sid}/delete")))
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body.as_array().expect("a list").len(), 0, "{body}");
}

/// The bulk delete skips what the caller may not touch.
#[tokio::test]
async fn the_bulk_delete_skips_what_the_caller_may_not_touch() {
    let harness = Harness::new().await;
    let mine = harness.session("alice", "Mine", "gpt-4").await;
    let theirs = harness.session("bob", "Theirs", "gpt-4").await;

    let mut request = harness.request("alice", "POST", "/api/sessions/bulk-delete");
    with_json(&mut request, &format!(r#"{{"ids":["{mine}","{theirs}"]}}"#));
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    assert_eq!(body["deleted"], 1, "{body}");

    // Bob's session is still there.
    let response = harness
        .send(harness.request("bob", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(body.as_array().expect("a list").len(), 1, "{body}");
}

/// Deleting every session is an administrator's privilege.
///
/// The Python gates it with `require_admin` (`session_routes.py:677-681`).
#[tokio::test]
async fn deleting_every_session_is_an_administrators_privilege() {
    let harness = Harness::new().await;
    harness.session("alice", "Alice chat", "gpt-4").await;
    harness.session("bob", "Bob chat", "gpt-4").await;

    let response = harness
        .send(harness.request("bob", "DELETE", "/api/sessions/all"))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a non-administrator must not delete every session"
    );

    let response = harness
        .send(harness.request("alice", "DELETE", "/api/sessions/all"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_of(response).await;
    assert_eq!(body["status"], "deleted", "{body}");
    assert_eq!(body["count"], 2, "{body}");
}

/// The two routes that need a model client say so.
///
/// A 501 with the reason is honest; a 200 with an empty answer would be a
/// lie (`AGENTS.md` N2).
#[tokio::test]
async fn the_routes_that_need_a_model_client_answer_501() {
    let harness = Harness::new().await;
    let sid = harness.session("alice", "Chat", "gpt-4").await;

    for uri in [
        format!("/api/session/{sid}/compact"),
        String::from("/api/sessions/auto-sort"),
    ] {
        let response = harness.send(harness.request("alice", "POST", &uri)).await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "{uri} must say it is not implemented"
        );
        let body = json_of(response).await;
        assert_eq!(body["error"], "NOT_IMPLEMENTED", "{body}");
        let message = body["message"].as_str().unwrap_or_default();
        assert!(
            message.contains("model"),
            "{uri} must say what is missing: {body}"
        );
    }
}

/// The OpenAI session type answers 501, and a token is refused first.
///
/// The route shares its prefix with `/api/session/{sid}`, so this also proves
/// the route table resolves the static path rather than the parameter.
#[tokio::test]
async fn the_openai_session_type_answers_501() {
    let harness = Harness::new().await;

    let response = harness
        .send(harness.request("alice", "POST", "/api/session/openai"))
        .await;
    assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
    let body = json_of(response).await;
    assert_eq!(body["error"], "NOT_IMPLEMENTED", "{body}");

    let response = harness
        .send(token_request(
            &harness.alice_token,
            "POST",
            "/api/session/openai",
        ))
        .await;
    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a delegated credential must not reach the OpenAI session type"
    );
}

/// A registered endpoint can be named by its id, and the session points at its
/// chat URL.
///
/// The Python stores `build_chat_url(normalize_base(base_url))`
/// (`session_routes.py:397`), so the session's `endpoint_url` is the URL a
/// chat request is sent to.
#[tokio::test]
async fn a_registered_endpoint_can_be_named_by_its_id() {
    let harness = Harness::new().await;
    let endpoint = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let mut request = harness.request("alice", "POST", "/api/session");
    with_form(
        &mut request,
        &format!("name=Chat&endpoint_id={endpoint}&model=gpt-4&skip_validation=true"),
    );
    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::OK);

    let body = json_of(response).await;
    let id = body["id"].as_str().expect("an id").to_owned();

    let response = harness
        .send(harness.request("alice", "GET", "/api/sessions"))
        .await;
    let body = json_of(response).await;
    assert_eq!(
        body[0]["endpoint_url"], "http://localhost:1234/v1/chat/completions",
        "{body}"
    );
    assert_eq!(body[0]["id"], id.as_str(), "{body}");
}

/// Another account's registered endpoint is not found.
#[tokio::test]
async fn another_accounts_endpoint_is_not_found() {
    let harness = Harness::new().await;
    let endpoint = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let mut request = harness.request("bob", "POST", "/api/session");
    with_form(
        &mut request,
        &format!("name=Chat&endpoint_id={endpoint}&model=gpt-4&skip_validation=true"),
    );
    let response = harness.send(request).await;
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "an endpoint that is not the caller's must not be used"
    );
}

/// Attaches a form-encoded body to a request.
fn with_form(request: &mut Request<Body>, body: &str) {
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    *request.body_mut() = Body::from(body.to_owned());
}

/// Attaches a JSON body to a request.
fn with_json(request: &mut Request<Body>, body: &str) {
    request.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    *request.body_mut() = Body::from(body.to_owned());
}
