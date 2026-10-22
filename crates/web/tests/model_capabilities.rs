//! T0313 — the model capabilities route.
//!
//! Two properties are worth proving, and only one of them is about the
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
        api_tokens::ApiTokenStore,
        auth::AuthStore,
        model_endpoints::{Caller, ModelEndpointStore, NewEndpoint},
    },
    std::{collections::BTreeMap, path::PathBuf, sync::Arc, time::Duration},
    tower::ServiceExt as _,
};

use odysseus_web::{
    AppState,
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

/// A configured install with two administrators, `alice` and `bob`.
struct Harness {
    state: AppState,
    sessions: BTreeMap<String, String>,
    /// The directory the database and the key live in.
    dir: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.keep();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write key");

        let auth = AuthStore::new(&path);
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

        let state = AppState {
            api_tokens: Arc::new(ApiTokenStore::new(store.clone())),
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
            dir: path,
        }
    }

    /// Creates an endpoint owned by `owner`.
    fn endpoint(&self, owner: &str, name: &str, base_url: &str) -> String {
        let key = odysseus_store::crypto::load_key(self.dir.join(".app_key")).expect("key");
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
        let mut request = Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::COOKIE, format!("session={session}"))
            .body(Body::empty())
            .expect("request");
        request.extensions_mut().insert(Outbound {
            transport: Arc::new(FakeLmStudio::new()) as Arc<dyn HttpTransport>,
            clock: Arc::new(FixedClock),
        });
        request
    }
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
    let harness = Harness::new();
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
    let harness = Harness::new();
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
    let harness = Harness::new();

    let response = odysseus_web::app::router(&harness.state)
        .oneshot(harness.get("alice", "/api/model-endpoints/deadbeef/capabilities"))
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// A shared endpoint — one with no owner — is visible to everybody.
#[tokio::test]
async fn a_shared_endpoint_is_visible_to_every_caller() {
    let harness = Harness::new();
    // A shared endpoint has a `NULL` owner, which the store's `create` only
    // produces for an admin asking for one.
    let key = odysseus_store::crypto::load_key(harness.dir.join(".app_key")).expect("key");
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
    let harness = Harness::new();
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
    let harness = Harness::new();
    let id = harness.endpoint("alice", "Local studio", "http://localhost:1234/v1");

    // No `Outbound` is inserted, so the router's own default is used.
    let request = Request::builder()
        .method("GET")
        .uri(format!("/api/model-endpoints/{id}/capabilities"))
        .header(
            header::COOKIE,
            format!("session={}", harness.sessions["alice"]),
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
