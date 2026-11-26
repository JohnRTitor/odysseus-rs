//! T0313 — the model capabilities route.
//!
//! Three properties are worth proving, and only one of them is about the
//! capability data:
//!
//! 1. **The read is owner-scoped, and a mismatch is a 404.** A 403 would
//!    confirm that the row exists, which is a row-existence oracle
//!    (`AGENTS.md` §7). The store's `get` filters on
//!    `owner = :owner OR owner IS NULL`, so a shared endpoint is visible to
//!    everybody and another user's endpoint is not visible at all.
//! 2. **The answer carries what the endpoint reported.** A route that returned
//!    an empty list would pass a "nothing leaks" check while being useless, so
//!    the records are asserted field by field.
//! 3. **A bearer token resolves to its owner, and is held to a scope.** A
//!    cookie session and a token are two different identities, and a route that
//!    only ever saw cookie sessions could resolve the owner wrongly without a
//!    single test failing: `effective_user()` and `current_user()` are the
//!    same string for a cookie session. So the token path is driven with a
//!    real `ody_…` token, minted through the real store.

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
    },
    std::{collections::BTreeMap, sync::Arc, time::Duration},
    tower::ServiceExt as _,
};

use odysseus_web::{
    AppState,
    middleware::auth::SESSION_COOKIE,
    routes::{HttpTransport, Outbound, PostBody, RouteClock},
};

/// A valid Fernet key, written to `data/.app_key` so the store can be built.
///
/// The same constant the store's own crypto test uses
/// (`crates/store/src/crypto.rs`); it is a *key*, not a secret.
const TEST_FERNET_KEY: &str = "ABEiM0RVZneImaq7zN3u_wECAwQFBgcICQoLDA0ODxA=";

/// The instant the test's clock is pinned to.
const NOW: u64 = 1_700_000_000;

/// A clock the test controls.
#[derive(Debug)]
struct FixedClock;

impl RouteClock for FixedClock {
    fn now_secs(&self) -> u64 {
        NOW
    }
}

/// A transport that answers LM Studio's native model list.
#[derive(Debug)]
struct FakeLmStudio {
    /// The body the probe receives.
    body: String,
}

impl FakeLmStudio {
    /// A body naming one vision model that supports tools and reasoning.
    fn new() -> Self {
        Self {
            body: String::from(
                r#"{"models": [
                    {"key": "qwen3-vl-8b", "display_name": "Qwen3 VL 8B",
                     "architecture": "qwen3_vl", "type": "vlm",
                     "capabilities": {"vision": true, "trained_for_tool_use": true,
                                      "reasoning": true}}
                ]}"#,
            ),
        }
    }
}

impl HttpTransport for FakeLmStudio {
    fn get(
        &self,
        _url: &str,
        _timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        Ok(odysseus_store::model_endpoints::ProbeResponse::ok(
            self.body.clone(),
        ))
    }

    fn post(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
        _body: &PostBody,
        _timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        Ok(odysseus_store::model_endpoints::ProbeResponse::ok(
            self.body.clone(),
        ))
    }
}

/// A configured install with two administrators, `alice` and `bob`, and three
/// bearer tokens.
struct Harness {
    state: AppState,
    sessions: BTreeMap<String, String>,
    /// A token owned by `alice`, carrying the default `chat` scope.
    alice_token: String,
    /// A token owned by `bob`, carrying the default `chat` scope.
    bob_token: String,
    /// A token owned by `alice` whose only scope is `todos:read`.
    narrow_token: String,
    /// The directory the database and the key live in.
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
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write key");

        let auth = AuthStore::new(path);
        auth.prepare().expect("prepare auth store");
        auth.create_user("alice", "correct horse battery", true)
            .expect("create admin");
        auth.create_user("bob", "correct horse battery", true)
            .expect("create second admin");
        let sessions = BTreeMap::from([
            (
                "alice".to_owned(),
                auth.issue_token("alice").expect("issue"),
            ),
            ("bob".to_owned(), auth.issue_token("bob").expect("issue")),
        ]);

        // Real tokens, minted through the real store.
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
            localhost_bypass: false,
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
            dir,
        }
    }

    /// Creates an endpoint owned by `owner`.
    fn endpoint(&self, owner: &str, name: &str, base_url: &str) -> String {
        let key = odysseus_store::crypto::load_key(self.dir.path().join(".app_key")).expect("key");
        let conn = self.state.store.connect().expect("connect");
        let store = ModelEndpointStore::new(&conn, &key);
        let created = store
            .create(
                &Caller::user(owner),
                &NewEndpoint {
                    name: name.to_owned(),
                    base_url: base_url.to_owned(),
                    ..NewEndpoint::default()
                },
            )
            .expect("create endpoint");
        created.id.to_string()
    }

    /// A GET as `user`, with the probe substituted.
    fn get(&self, user: &str, uri: &str) -> Request<Body> {
        let session = self
            .sessions
            .get(user)
            .expect("a session for the user")
            .clone();
        get_with_session(&session, uri)
    }
}

/// A GET carrying a bearer token, with the probe substituted.
fn get_with_bearer(token: &str, uri: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(Outbound {
        transport: Arc::new(FakeLmStudio::new()) as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

/// A GET as the owner of `session`, with the probe substituted.
fn get_with_session(session: &str, uri: &str) -> Request<Body> {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
        .body(Body::empty())
        .expect("request");
    request.extensions_mut().insert(Outbound {
        transport: Arc::new(FakeLmStudio::new()) as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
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

/// The owner of an endpoint sees its capabilities.
#[tokio::test]
async fn the_owner_sees_the_endpoints_capabilities() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(harness.get("alice", &format!("/api/model-endpoints/{id}/capabilities")))
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::OK);
    let body = body_of(response).await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("json body");

    assert_eq!(value["endpoint_id"], id.as_str(), "{body}");
    let models = value["models"].as_array().expect("a model list");
    assert_eq!(models.len(), 1, "{body}");

    let model = &models[0];
    assert_eq!(model["model_id"], "qwen3-vl-8b", "{body}");
    assert_eq!(model["family"], "chat", "{body}");
    assert_eq!(model["vision"], true, "{body}");
    assert_eq!(model["vision_source"], "provider_reader", "{body}");
    assert_eq!(model["tool_use"], true, "{body}");
    assert_eq!(model["reasoning"], true, "{body}");
}

/// Another user's endpoint is a **404**, not a 403.
#[tokio::test]
async fn another_users_endpoint_is_not_found_and_not_forbidden() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(harness.get("bob", &format!("/api/model-endpoints/{id}/capabilities")))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "an owner mismatch must be a 404: a 403 confirms the row exists"
    );
    assert_ne!(response.status(), StatusCode::FORBIDDEN);
}

/// An endpoint that does not exist is the same 404, so the two are
/// indistinguishable.
#[tokio::test]
async fn an_unknown_endpoint_is_the_same_not_found() {
    let harness = Harness::new().await;

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(harness.get("alice", "/api/model-endpoints/deadbeef/capabilities"))
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// A shared endpoint — one with no owner — is visible to everybody.
#[tokio::test]
async fn a_shared_endpoint_is_visible_to_every_caller() {
    let harness = Harness::new().await;
    // A shared endpoint has a `NULL` owner, which the store's `create` only
    // produces for an admin asking for one.
    let key = odysseus_store::crypto::load_key(harness.dir.path().join(".app_key")).expect("key");
    let conn = harness.state.store.connect().expect("connect");
    let store = ModelEndpointStore::new(&conn, &key);
    let created = store
        .create(
            &Caller::admin("alice"),
            &NewEndpoint {
                name: String::from("Shared studio"),
                base_url: String::from("http://localhost:1234/v1"),
                share_with_all: true,
                ..NewEndpoint::default()
            },
        )
        .expect("create endpoint");
    let id = created.id.to_string();

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(harness.get("bob", &format!("/api/model-endpoints/{id}/capabilities")))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a shared endpoint is visible"
    );
    let body = body_of(response).await;
    assert!(
        body.contains("qwen3-vl-8b"),
        "the shared endpoint's models must be reported: {body}"
    );
}

/// An unauthenticated caller is refused before the row is even looked at.
#[tokio::test]
async fn an_unauthenticated_caller_is_refused() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/model-endpoints/{id}/capabilities"))
        .body(Body::empty())
        .expect("request");
    let response = odysseus_web::app::router(&harness.state)
        .oneshot(request)
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// With no transport installed, the route must **fail loudly**.
///
/// The probe cannot reach the model server, and the store's answer for an
/// unreachable server is "unknown" — which is indistinguishable from a server
/// that reported no models. The route therefore has to say so rather than
/// return an empty capability list as if it were an answer
/// (`AGENTS.md` N2: no stub presented as working).
#[tokio::test]
async fn without_a_transport_the_capability_probe_fails_loudly() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    // No `Outbound` is inserted, so the router's own default is used.
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/model-endpoints/{id}/capabilities"))
        .header(
            header::COOKIE,
            format!("{SESSION_COOKIE}={}", harness.sessions["alice"]),
        )
        .body(Body::empty())
        .expect("request");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(request)
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unreachable model server must be reported, not answered with an empty list"
    );
}

// ---------------------------------------------------------------------------
// The bearer-token identity path
// ---------------------------------------------------------------------------

/// A bearer token resolves to the account it was minted for.
///
/// `AGENTS.md` §7: "Bearer tokens resolve `effective_user`, never `\"api\"`, for
/// ownership." A route that resolved `current_user()` instead would answer
/// 401 for every token — the `"api"` pseudo-user is not an owner of anything.
/// The token here is owned by `alice`, and `alice` owns the endpoint.
#[tokio::test]
async fn a_bearer_token_sees_its_owners_endpoint() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(get_with_bearer(
            &harness.alice_token,
            &format!("/api/model-endpoints/{id}/capabilities"),
        ))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a token must resolve to its owner, not to the 'api' pseudo-user"
    );
    let body = body_of(response).await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value["endpoint_id"], id.as_str(), "{body}");
    assert!(
        body.contains("qwen3-vl-8b"),
        "the owner's endpoint's models must be reported: {body}"
    );
}

/// A token does not widen its owner's visibility.
///
/// `bob`'s token resolves to `bob`, so `alice`'s endpoint is not his: the same
/// 404 a cookie session would get, never a 403.
#[tokio::test]
async fn a_bearer_token_does_not_see_another_users_endpoint() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(get_with_bearer(
            &harness.bob_token,
            &format!("/api/model-endpoints/{id}/capabilities"),
        ))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "a token must not see another user's endpoint"
    );
    assert_ne!(response.status(), StatusCode::FORBIDDEN);
}

/// A token whose only scope is `todos:read` is refused.
///
/// The route is scope-gated: a delegated credential must not gain authority it
/// was not granted (`AGENTS.md` §7). The inventory is chat-model metadata, so
/// the scope it asks for is `chat`; a token that was minted for a different
/// purpose has no business reading it.
#[tokio::test]
async fn a_token_without_the_chat_scope_is_refused() {
    let harness = Harness::new().await;
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(get_with_bearer(
            &harness.narrow_token,
            &format!("/api/model-endpoints/{id}/capabilities"),
        ))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "a token without the chat scope must not read the capability inventory"
    );
}
