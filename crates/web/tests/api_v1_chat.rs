//! T4459 — `POST /api/v1/chat` is a real, token-only Axum route.
//!
//! The tests drive the production router with `tower::ServiceExt::oneshot`
//! and a fake provider transport: no test reaches a network, the clock is
//! pinned, and the database is a real throwaway SQLite file. What they pin is
//! the Python contract of `routes/webhook/webhook_routes.py:229-393`:
//!
//! 1. only a chat-scoped API token may call it (`:239-244`);
//! 2. the message and the other fields are bounded before anything is stored;
//! 3. direct credentials create a session and call the provider;
//! 4. a resumable session is strictly owner-scoped (`:45-61`, `:263-277`);
//! 5. a caller-supplied `base_url` is refused when it points into private
//!    address space (`src/url_security.py:81-94`).

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{
        body::Body,
        http::{Request, StatusCode},
    },
    odysseus_llm::llm_call::{
        LlmResponse, LlmTransport, RequestBody, TransportError as LlmTransportError,
    },
    odysseus_store::{
        Store,
        api_tokens::{ApiTokenStore, NewToken, ScopeRequest},
        auth::{AuthOwners, AuthStore},
        crypto,
        model_endpoints::{Caller, ModelEndpointStore, ModelIdList, NewEndpoint},
        sessions::{NewSession, SessionStore},
    },
    std::{
        collections::BTreeMap,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tower::ServiceExt as _,
};

use odysseus_web::{
    AppState,
    middleware::auth::SESSION_COOKIE,
    routes::{HttpTransport, LlmClient, Outbound, RouteClock, UnavailableTransport},
};

const TEST_FERNET_KEY: &str = "ABEiM0RVZneImaq7zN3u_wECAwQFBgcICQoLDA0ODxA=";
const NOW: f64 = 1_700_000_000.0;
const NOW_SECS: u64 = 1_700_000_000;

/// A clock pinned to one whole second, so two turns cannot be told apart by
/// the wall clock. The route has to keep their order on its own.
#[derive(Debug)]
struct FixedClock;

impl RouteClock for FixedClock {
    fn now_secs(&self) -> u64 {
        NOW_SECS
    }
}

/// Installs the pinned clock through the same request extension production
/// uses; the provider transport stays the fake carried by `LlmClient`.
fn at_fixed_time(mut request: Request<Body>) -> Request<Body> {
    request.extensions_mut().insert(Outbound {
        transport: Arc::new(UnavailableTransport) as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

struct Harness {
    state: AppState,
    token: String,
    narrow_token: String,
    cookie: String,
    provider: Arc<FakeProvider>,
    dir: tempfile::TempDir,
}

impl Harness {
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write the key");

        let auth = AuthStore::new(path);
        auth.prepare().expect("prepare auth store");
        auth.create_user("alice", "correct horse battery", true)
            .expect("create alice");
        auth.create_user("bob", "correct horse battery", false)
            .expect("create bob");
        let cookie = auth.issue_token("alice").expect("issue cookie");

        let tokens = ApiTokenStore::new(store.clone());
        let resolver = Arc::new(AuthOwners::new(auth.clone()));
        let token = mint(&tokens, &resolver, "alice", ScopeRequest::Unset).await;
        let narrow_token = mint(
            &tokens,
            &resolver,
            "alice",
            ScopeRequest::Text(String::from("todos:read")),
        )
        .await;

        let provider = Arc::new(FakeProvider::default());
        let state = AppState {
            api_tokens: Arc::new(tokens),
            sessions: SessionStore::new(store.clone()),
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
            token,
            narrow_token,
            cookie,
            provider,
            dir,
        }
    }

    fn request(&self, credential: &str, json: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method("POST")
            .uri("/api/v1/chat")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {credential}"))
            .body(Body::from(json.to_owned()))
            .expect("a request");
        request.extensions_mut().insert(LlmClient(
            Arc::clone(&self.provider) as Arc<dyn LlmTransport>
        ));
        request
    }

    async fn send(&self, request: Request<Body>) -> axum::response::Response {
        odysseus_web::app::router(&self.state)
            .oneshot(request)
            .await
            .expect("the router answers")
    }

    /// Registers an enabled endpoint with a cached model, as Admin would.
    fn endpoint(&self, owner: &str, base_url: &str, model: &str) {
        let key = crypto::load_key(self.dir.path().join(".app_key")).expect("load the key");
        let conn = self.state.store.connect().expect("connect");
        ModelEndpointStore::new(&conn, &key)
            .create(
                &Caller::user(owner),
                &NewEndpoint {
                    name: String::from("configured"),
                    base_url: base_url.to_owned(),
                    api_key: Some(String::from("sk-configured")),
                    is_enabled: Some(true),
                    cached_models: Some(ModelIdList::from_ids([model])),
                    ..NewEndpoint::default()
                },
            )
            .expect("create an endpoint");
    }

    async fn session(&self, owner: &str, name: &str) -> String {
        let id = format!("session-{owner}-{name}");
        self.state
            .sessions
            .create(NewSession {
                id: id.clone(),
                name: name.to_owned(),
                endpoint_url: String::from("https://api.openai.com/v1"),
                model: String::from("gpt-4o-mini"),
                owner: owner.to_owned(),
                rag: false,
                now: NOW,
            })
            .await
            .expect("create a session");
        id
    }
}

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

/// One recorded provider call: `(url, headers, prepared body)`.
type RecordedCall = (String, BTreeMap<String, String>, serde_json::Value);

/// A provider that records what it was sent and answers without a network.
#[derive(Debug, Default)]
struct FakeProvider {
    /// Every call, in order.
    calls: Mutex<Vec<RecordedCall>>,
}

impl LlmTransport for FakeProvider {
    fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &RequestBody,
        _timeout: Duration,
    ) -> Result<LlmResponse, LlmTransportError> {
        self.calls.lock().expect("record the call").push((
            url.to_owned(),
            headers.clone(),
            body.as_value().clone(),
        ));
        Ok(LlmResponse::new(
            200,
            r#"{"choices":[{"message":{"content":"pong"}}],"model":"gpt-4o-mini"}"#,
        ))
    }
}

async fn body_of(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------
// The route resolves and guards its input
// ---------------------------------------------------------------------------

/// A cookie session is not an integration credential, even when it belongs to
/// the same account (`webhook_routes.py:239`).
#[tokio::test]
async fn a_cookie_session_is_refused() {
    let harness = Harness::new().await;
    // A real cookie, sent in the shape the auth middleware understands.
    let mut request = harness.request(&harness.token, r#"{"message":"hi"}"#);
    request.headers_mut().remove("authorization");
    request.headers_mut().insert(
        "cookie",
        format!("{SESSION_COOKIE}={}", harness.cookie)
            .parse()
            .expect("header"),
    );

    let response = harness.send(request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(harness.provider.calls.lock().expect("calls").is_empty());
}

/// A token whose only scope is `todos:read` cannot spend chat quota.
#[tokio::test]
async fn a_narrow_token_is_refused() {
    let harness = Harness::new().await;
    let response = harness
        .send(harness.request(
            &harness.narrow_token,
            r#"{"message":"hi","api_key":"sk-test","provider":"openai"}"#,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(harness.provider.calls.lock().expect("calls").is_empty());
}

/// This is the "route actually resolves" assertion: an empty message reaches
/// the v1 handler and is rejected there with 400, not answered by the UI
/// fallback and not sent to a provider.
#[tokio::test]
async fn an_empty_message_is_a_400_from_this_route() {
    let harness = Harness::new().await;
    for body in [
        r#"{"message":""}"#,
        r#"{"message":"   "}"#,
        r#"{"message":"hi","api_key":"sk-test","base_url":"http://127.0.0.1:1234/v1"}"#,
        r#"{"message":"hi","api_key":"sk-test","provider":"not-a-provider"}"#,
    ] {
        let response = harness.send(harness.request(&harness.token, body)).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{body} must be rejected by the v1 route"
        );
    }
    assert!(harness.provider.calls.lock().expect("calls").is_empty());
}

/// A caller-supplied endpoint in private address space is refused before a
/// session or an outbound request is created (`src/url_security.py`).
#[tokio::test]
async fn a_private_base_url_is_refused_before_any_call() {
    let harness = Harness::new().await;
    let response = harness
        .send(harness.request(
            &harness.token,
            r#"{"message":"hi","api_key":"sk-test","base_url":"http://192.168.1.4:8000/v1"}"#,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(harness.provider.calls.lock().expect("calls").is_empty());
}

/// A session owned by another account is 404, never 403: a 403 would confirm
/// that the row exists (`webhook_routes.py:45-61`).
#[tokio::test]
async fn another_users_session_is_not_found() {
    let harness = Harness::new().await;
    let id = harness.session("bob", "private").await;
    let body = format!(r#"{{"message":"hi","session":"{id}"}}"#);
    let response = harness.send(harness.request(&harness.token, &body)).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_ne!(response.status(), StatusCode::FORBIDDEN);
    assert!(harness.provider.calls.lock().expect("calls").is_empty());
}

/// Case 2 of `sync_chat`: direct credentials reach the provider, the reply is
/// persisted, and the answer has the Python's three fields.
#[tokio::test]
async fn direct_credentials_call_the_provider_and_persist_the_turn() {
    let harness = Harness::new().await;
    let response = harness
        .send(harness.request(
            &harness.token,
            r#"{"message":"ping","api_key":"sk-test","provider":"openai","model":"gpt-4o-mini"}"#,
        ))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&body_of(response).await).expect("a JSON answer");
    assert_eq!(body["response"], "pong");
    assert_eq!(body["model"], "gpt-4o-mini");
    let session_id = body["session_id"].as_str().expect("a session id");

    // Scope the guard: the transcript read below is an `await`, and a lock
    // must never be held across one (`AGENTS.md` §6).
    {
        let calls = harness.provider.calls.lock().expect("calls");
        assert_eq!(calls.len(), 1, "exactly one provider call");
        assert_eq!(calls[0].0, "https://api.openai.com/v1/chat/completions");
        assert_eq!(
            calls[0].1.get("Authorization").map(String::as_str),
            Some("Bearer sk-test")
        );
        assert_eq!(calls[0].2["model"], "gpt-4o-mini");
    }

    let transcript = harness
        .state
        .sessions
        .read_transcript(session_id, "alice")
        .await
        .expect("read the transcript");
    let roles = transcript
        .iter()
        .map(|message| message.role.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(roles, ["user", "assistant"]);
    assert_eq!(transcript[0].content.as_ref(), "ping");
    assert_eq!(transcript[1].content.as_ref(), "pong");
}

/// Case 3 of `sync_chat`: with neither a session nor a key, the call uses the
/// caller's first enabled endpoint and its cached model
/// (`webhook_routes.py:314-374`).
#[tokio::test]
async fn configured_endpoint_is_the_fallback() {
    let harness = Harness::new().await;
    harness.endpoint("alice", "https://api.mistral.ai/v1", "mistral-small");

    let response = harness
        .send(harness.request(&harness.token, r#"{"message":"ping"}"#))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value =
        serde_json::from_str(&body_of(response).await).expect("a JSON answer");
    assert_eq!(body["response"], "pong");
    assert_eq!(body["model"], "mistral-small");

    let calls = harness.provider.calls.lock().expect("calls");
    assert_eq!(calls.len(), 1, "exactly one provider call");
    assert_eq!(calls[0].0, "https://api.mistral.ai/v1/chat/completions");
    assert_eq!(
        calls[0].1.get("Authorization").map(String::as_str),
        Some("Bearer sk-configured")
    );
}

/// Case 1 of `sync_chat`: the session created by a direct call can be resumed
/// by the same token, and the new turn is appended to its transcript.
#[tokio::test]
async fn a_session_can_be_resumed_by_its_owner() {
    let harness = Harness::new().await;
    let first = harness
        .send(harness.request(
            &harness.token,
            r#"{"message":"first","api_key":"sk-test","provider":"openai","model":"gpt-4o-mini"}"#,
        ))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first: serde_json::Value =
        serde_json::from_str(&body_of(first).await).expect("a JSON answer");
    let session_id = first["session_id"].as_str().expect("a session id");

    let body = format!(r#"{{"message":"second","session":"{session_id}"}}"#);
    let second = harness.send(harness.request(&harness.token, &body)).await;
    assert_eq!(second.status(), StatusCode::OK);
    let second: serde_json::Value =
        serde_json::from_str(&body_of(second).await).expect("a JSON answer");
    assert_eq!(second["session_id"], session_id);

    assert_eq!(harness.provider.calls.lock().expect("calls").len(), 2);
    let transcript = harness
        .state
        .sessions
        .read_transcript(session_id, "alice")
        .await
        .expect("read the transcript");
    let contents = transcript
        .iter()
        .map(|message| message.content.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(contents, ["first", "pong", "second", "pong"]);
}

/// Two turns inside the **same clock second** must not let the second
/// question sort ahead of the first reply. `read_transcript` orders on
/// `(timestamp, id)`, and generated ids give no ordering guarantee.
#[tokio::test]
async fn two_turns_in_one_second_keep_their_transcript_order() {
    let harness = Harness::new().await;
    let first = harness
        .send(at_fixed_time(harness.request(
            &harness.token,
            r#"{"message":"first","api_key":"sk-test","provider":"openai"}"#,
        )))
        .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first: serde_json::Value =
        serde_json::from_str(&body_of(first).await).expect("a JSON answer");
    let session_id = first["session_id"].as_str().expect("a session id");

    let body = format!(r#"{{"message":"second","session":"{session_id}"}}"#);
    let second = harness
        .send(at_fixed_time(harness.request(&harness.token, &body)))
        .await;
    assert_eq!(second.status(), StatusCode::OK);

    let transcript = harness
        .state
        .sessions
        .read_transcript(session_id, "alice")
        .await
        .expect("read the transcript");
    let contents = transcript
        .iter()
        .map(|message| message.content.as_ref())
        .collect::<Vec<_>>();
    assert_eq!(contents, ["first", "pong", "second", "pong"]);
}

/// The literal `"auto"` is a discovery request, not a model id
/// (`webhook_routes.py:329,339-361`): the fallback mode uses the configured
/// endpoint's first visible cached model.
#[tokio::test]
async fn auto_model_uses_the_configured_endpoints_first_model() {
    let harness = Harness::new().await;
    harness.endpoint("alice", "https://api.mistral.ai/v1", "mistral-small");

    for requested in ["auto", "AUTO"] {
        let body = format!(r#"{{"message":"ping","model":"{requested}"}}"#);
        let response = harness.send(harness.request(&harness.token, &body)).await;
        assert_eq!(response.status(), StatusCode::OK, "model={requested}");
        let answer: serde_json::Value =
            serde_json::from_str(&body_of(response).await).expect("a JSON answer");
        assert_eq!(answer["model"], "mistral-small", "model={requested}");
    }
}
