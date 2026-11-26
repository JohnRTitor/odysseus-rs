//! T0316 — the device-flow `device_code` never reaches the browser.
//!
//! The store makes the guarantee *structural*: the browser-facing types have no
//! field that can hold a credential, and the credential itself is an
//! `OAuthSecret`, which is not `Serialize`. A structural guarantee can still be
//! broken by adding a field, by mapping a provider's error text into a
//! response, or by echoing the payload into a header — so this test drives the
//! **real router** and checks the bytes that actually leave the server.
//!
//! It checks four things, because each is a different way to leak:
//!
//! 1. the start response — the credential is fetched from the provider and
//!    stored, and the reply must carry only the *user* code;
//! 2. the poll response — the stored credential is read back to poll the
//!    provider, and must not travel with the answer;
//! 3. the error response — a provider that quotes the credential in its error
//!    body must not have that text echoed;
//! 4. every response header — a `Location` or a `Set-Cookie` is an easy way to
//!    smuggle a value out of the body.
//!
//! The positive assertions matter as much as the negative ones: a route that
//! returned nothing at all would pass every "the secret is not there" check
//! while being broken. So the test also asserts that the user code and the
//! verification URI *are* present — and, for the poll, that the provider was
//! actually asked and the stored credential really was sent to it.
//!
//! ## The admin gate
//!
//! The device-flow routes are administrator-only, and the *denial* path is the
//! one that matters: a gate that only admits the administrator proves nothing
//! about a gate. So the fixture carries three callers — an administrator
//! (`alice`), an ordinary user (`bob`), and a bearer token owned by `alice` —
//! and the gate is exercised against all three, plus against a request with no
//! identity at all.
//!
//! The Python counterpart is `tests/test_device_flow_routes.py:124`
//! (`test_routes_are_admin_gated`).

// `clippy.toml` sets `allow-expect-in-tests`, but clippy only recognises a
// `#[test]` function as test code — not the plain helpers below that build the
// fixture. Without this the helpers trip `expect_used`, which is denied
// workspace-wide.
#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{
        body::Body,
        http::{Request, StatusCode, header},
        response::Response,
    },
    odysseus_store::{
        Store,
        api_tokens::{ApiTokenStore, NewToken, ScopeRequest},
        auth::{AuthOwners, AuthStore},
        oauth_device_flow::{
            BrowserDeviceStart, DeviceFlowProvider, DeviceFlowStore, PendingDeviceFlow, TestClock,
        },
        oauth_secret::OAuthSecret,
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
    routes::{HttpTransport, Outbound, PostBody, RouteClock},
};

/// The credential the provider hands out. It must never appear in a response.
const SENTINEL: &str = "SENTINEL-DEVICE-CODE-DO-NOT-LEAK";

/// The code the *user* types. It is public by design and must be present.
const USER_CODE: &str = "WXYZ-9876";

/// Where the user types it.
const VERIFICATION_URI: &str = "https://github.com/login/device";

/// The token the provider issues once the user authorises.
const ACCESS_TOKEN: &str = "gho_SENTINEL-ACCESS-TOKEN-MUST-NOT-LEAK";

/// A valid Fernet key, written to `data/.app_key` so the store can seal a
/// credential.
///
/// The same constant the store's own crypto test uses
/// (`crates/store/src/crypto.rs`); it is a *key*, not a secret.
const TEST_FERNET_KEY: &str = "ABEiM0RVZneImaq7zN3u_wECAwQFBgcICQoLDA0ODxA=";

/// The instant the test's clock is pinned to.
const NOW: u64 = 1_700_000_000;

/// The path GitHub's access-token endpoint lives at.
const ACCESS_TOKEN_PATH: &str = "/login/oauth/access_token";

/// A clock the test controls.
#[derive(Debug)]
struct FixedClock;

impl RouteClock for FixedClock {
    fn now_secs(&self) -> u64 {
        NOW
    }
}

/// A transport that answers the provider's device-code and token endpoints.
///
/// It never touches the network: the whole point is that the route can be
/// driven end to end without one.
#[derive(Debug)]
struct FakeTransport {
    /// What the Copilot device-code endpoint answers.
    device_code: String,
    /// What the `ChatGPT` device-auth endpoint answers.
    device_auth: String,
    /// What the Copilot access-token endpoint answers.
    access_token: String,
    /// What the `ChatGPT` device-auth poll answers.
    device_auth_poll: String,
    /// What the `ChatGPT` token-exchange endpoint answers.
    chatgpt_token: String,
    /// Whether every call fails, as an unreachable provider would.
    unreachable: bool,
    /// Every URL the route asked for.
    seen: Mutex<Vec<String>>,
    /// Every body the route sent, with the URL it was sent to.
    bodies: Mutex<Vec<(String, String)>>,
}

impl FakeTransport {
    /// A transport that hands out [`SENTINEL`] and then says "not yet".
    fn new() -> Self {
        Self {
            device_code: format!(
                r#"{{"device_code": "{SENTINEL}", "user_code": "{USER_CODE}",
                   "verification_uri": "{VERIFICATION_URI}",
                   "verification_uri_complete": "{VERIFICATION_URI}?user_code={USER_CODE}",
                   "interval": 5, "expires_in": 900}}"#
            ),
            device_auth: format!(
                r#"{{"device_auth_id": "{SENTINEL}", "user_code": "{USER_CODE}",
                   "verification_uri": "{VERIFICATION_URI}", "interval": 5, "expires_in": 900}}"#
            ),
            access_token: String::from(r#"{"error": "authorization_pending"}"#),
            device_auth_poll: String::from(r#"{"status": "pending"}"#),
            chatgpt_token: String::from(r#"{"access_token": "chatgpt-access-token"}"#),
            unreachable: false,
            seen: Mutex::new(Vec::new()),
            bodies: Mutex::new(Vec::new()),
        }
    }

    /// A transport whose provider *quotes the credential* in its error body.
    ///
    /// This is the case the store's `PollFailure` vocabulary exists for
    /// (`oauth_device_flow.rs:453-488`): the provider's text must not be
    /// passed through.
    fn quoting_the_credential() -> Self {
        Self {
            access_token: format!(r#"{{"error": "device_code {SENTINEL} was rejected"}}"#),
            ..Self::new()
        }
    }

    /// A transport that authorises the flow.
    fn authorising() -> Self {
        Self {
            access_token: format!(r#"{{"access_token": "{ACCESS_TOKEN}"}}"#),
            ..Self::new()
        }
    }

    /// A transport that authorises the `ChatGPT` device flow.
    ///
    /// The `ChatGPT` poll answers with an authorization code and a PKCE
    /// verifier, and the route then exchanges them for a token pair — the two
    /// shapes are different from GitHub's, so the transport needs its own.
    fn chatgpt_authorising() -> Self {
        Self {
            device_auth_poll: String::from(
                r#"{"authorization_code": "auth-code", "code_verifier": "pkce-verifier"}"#,
            ),
            chatgpt_token: String::from(r#"{"access_token": "chatgpt-access-token"}"#),
            ..Self::new()
        }
    }

    /// A transport whose provider cannot be reached at all.
    ///
    /// The store's state machine turns a provider-call failure into `pending`,
    /// so without this the route's answer would be indistinguishable from "the
    /// user has not authorised yet".
    fn unreachable() -> Self {
        Self {
            unreachable: true,
            ..Self::new()
        }
    }

    /// The URLs the route asked for.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("lock").clone()
    }

    /// The bodies the route sent to a URL containing `fragment`.
    fn bodies_for(&self, fragment: &str) -> Vec<String> {
        self.bodies
            .lock()
            .expect("lock")
            .iter()
            .filter(|(url, _)| url.contains(fragment))
            .map(|(_, body)| body.clone())
            .collect()
    }
}

/// Renders a request body as text, so a test can look at what was sent.
///
/// The body is not secret *to the test* — it is the point of the exercise: the
/// credential has to reach the provider, and the test has to prove it did.
fn render_body(body: &PostBody) -> String {
    match body {
        PostBody::Json(value) => value.to_string(),
        PostBody::Form(pairs) => pairs
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("&"),
    }
}

impl HttpTransport for FakeTransport {
    fn get(
        &self,
        url: &str,
        _timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        self.seen.lock().expect("lock").push(url.to_owned());
        Ok(odysseus_store::model_endpoints::ProbeResponse::ok(
            String::new(),
        ))
    }

    fn post(
        &self,
        url: &str,
        _headers: &BTreeMap<String, String>,
        body: &PostBody,
        _timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        self.seen.lock().expect("lock").push(url.to_owned());
        self.bodies
            .lock()
            .expect("lock")
            .push((url.to_owned(), render_body(body)));
        if self.unreachable {
            return Err(odysseus_store::model_endpoints::TransportError::Failed(
                String::from("the provider is unreachable"),
            ));
        }
        let body = if url.contains("/login/device/code") {
            &self.device_code
        } else if url.contains("deviceauth/usercode") {
            &self.device_auth
        } else if url.contains(ACCESS_TOKEN_PATH) {
            &self.access_token
        } else if url.contains("oauth/token") {
            &self.chatgpt_token
        } else {
            &self.device_auth_poll
        };
        Ok(odysseus_store::model_endpoints::ProbeResponse::ok(
            body.clone(),
        ))
    }
}

/// A configured install with an administrator (`alice`), an ordinary user
/// (`bob`), and a bearer token owned by `alice`.
struct Harness {
    state: AppState,
    /// `alice`'s session — she is an administrator.
    session: String,
    /// `bob`'s session — he is not.
    bob_session: String,
    /// A bearer token owned by `alice`, who **is** an administrator.
    ///
    /// The token is the interesting case: the owner is an administrator, and
    /// the token must still be refused, because a delegated credential never
    /// inherits the owner's authority (`AGENTS.md` §7).
    admin_token: String,
    /// The directory the database and the key live in.
    ///
    /// Kept, not detached: `keep()` would leave an `app.db` and an `.app_key`
    /// in `/tmp` for every test run, forever.
    _dir: tempfile::TempDir,
}

impl Harness {
    /// Builds the fixture.
    ///
    /// Asynchronous because it mints a real bearer token, and minting one runs
    /// bcrypt at cost 12 — the same path production takes.
    async fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        // The store seals `model_endpoints.api_key` with this key, and the
        // provisioning step needs it (`DATA_MIGRATION.md` §6).
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write key");

        let auth = AuthStore::new(path);
        auth.prepare().expect("prepare auth store");
        auth.create_user("alice", "correct horse battery", true)
            .expect("create admin");
        auth.create_user("bob", "correct horse battery", false)
            .expect("create user");
        let session = auth.issue_token("alice").expect("issue session");
        let bob_session = auth.issue_token("bob").expect("issue session");

        // A real token, minted through the real store, owned by the
        // administrator.
        let tokens = ApiTokenStore::new(store.clone());
        let resolver = Arc::new(AuthOwners::new(auth.clone()));
        let created = tokens
            .create(
                NewToken {
                    name: String::from("alice's token"),
                    owner: String::from("alice"),
                    scopes: ScopeRequest::Unset,
                    profile: None,
                },
                resolver,
            )
            .await
            .expect("mint a token");
        let admin_token = created.raw.expose().to_owned();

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
            session,
            bob_session,
            admin_token,
            _dir: dir,
        }
    }

    /// The production router.
    ///
    /// The transport is substituted per request, not per router, so the router
    /// under test is the production one.
    fn router(&self) -> axum::Router {
        odysseus_web::app::router(&self.state)
    }

    /// A POST as the signed-in administrator, carrying the substituted
    /// transport.
    fn post(&self, uri: &str, body: &str, transport: Arc<FakeTransport>) -> Request<Body> {
        post_as(&self.session, uri, body, transport)
    }
}

/// A POST as the owner of the given session.
fn post_as(session: &str, uri: &str, body: &str, transport: Arc<FakeTransport>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
        .body(Body::from(body.to_owned()))
        .expect("request");
    request.extensions_mut().insert(Outbound {
        transport: transport as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

/// A POST carrying a bearer token instead of a cookie.
fn post_with_bearer(
    token: &str,
    uri: &str,
    body: &str,
    transport: Arc<FakeTransport>,
) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::from(body.to_owned()))
        .expect("request");
    request.extensions_mut().insert(Outbound {
        transport: transport as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

/// A POST with no credentials at all.
fn post_anonymous(uri: &str, body: &str, transport: Arc<FakeTransport>) -> Request<Body> {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body.to_owned()))
        .expect("request");
    request.extensions_mut().insert(Outbound {
        transport: transport as Arc<dyn HttpTransport>,
        clock: Arc::new(FixedClock),
    });
    request
}

/// The body and the headers of a response, checked for a secret.
async fn assert_carries_no_secret(response: Response, secret: &str, what: &str) -> String {
    let status = response.status();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or("<non-ascii>").to_owned(),
            )
        })
        .collect();
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let text = String::from_utf8_lossy(&body).into_owned();

    assert!(
        !text.contains(secret),
        "{what}: the credential reached the response body (status {status}): {text}"
    );
    for (name, value) in headers {
        assert!(
            !value.contains(secret),
            "{what}: the credential reached the `{name}` header: {value}"
        );
    }
    text
}

/// The JSON body of a response, parsed.
fn parse(text: &str) -> serde_json::Value {
    serde_json::from_str(text).expect("json body")
}

/// The start route must hand the user the *user* code, and nothing else.
#[tokio::test]
async fn the_start_response_carries_the_user_code_and_not_the_device_code() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/start", "", Arc::clone(&transport)))
        .await
        .expect("router responds");

    let body = assert_carries_no_secret(response, SENTINEL, "the start response").await;

    // The positive assertions: a route that returned nothing would pass every
    // "the secret is not there" check while being broken.
    let value = parse(&body);
    assert_eq!(
        value["user_code"], USER_CODE,
        "the user code must be present: {body}"
    );
    assert_eq!(
        value["verification_uri"], VERIFICATION_URI,
        "the verification URI must be present: {body}"
    );
    assert!(
        value["poll_id"].as_str().is_some_and(|id| !id.is_empty()),
        "the poll handle must be present: {body}"
    );
    assert!(
        value.get("device_code").is_none(),
        "the reply must not even have a `device_code` key: {body}"
    );

    // The credential did reach the provider — otherwise the test would be
    // proving nothing about a flow that never started.
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains("/login/device/code")),
        "the route must have asked the provider for a device code"
    );
}

/// The poll route reads the stored credential back; it must not answer with it.
#[tokio::test]
async fn the_poll_response_never_carries_the_stored_device_code() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    // Start a flow, so the poll has something real to look up.
    let start = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/start", "", Arc::clone(&transport)))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    let text = assert_carries_no_secret(response, SENTINEL, "the poll response").await;
    assert_eq!(
        parse(&text)["status"],
        "pending",
        "the provider said the user has not authorised yet: {text}"
    );

    // The secret was **used**: the provider was asked, and the stored
    // credential went with the request. Without this, a route that never read
    // the credential back, never sent it and never contacted the provider would
    // satisfy every assertion above.
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains(ACCESS_TOKEN_PATH)),
        "the poll must have asked the provider for a token: {:?}",
        transport.seen()
    );
    let sent = transport.bodies_for(ACCESS_TOKEN_PATH);
    assert!(
        sent.iter().any(|body| body.contains(SENTINEL)),
        "the stored device code must have been sent to the provider: {sent:?}"
    );
}

/// A provider that quotes the credential in its error body must not have that
/// text echoed.
#[tokio::test]
async fn a_provider_error_quoting_the_credential_is_not_echoed() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::quoting_the_credential());

    let start = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/start", "", Arc::clone(&transport)))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    let text = assert_carries_no_secret(response, SENTINEL, "the failed poll response").await;
    let value = parse(&text);
    assert_eq!(value["status"], "failed", "{text}");
    assert_eq!(
        value["error"], "unknown",
        "an unrecognised provider error must reduce to the fixed vocabulary: {text}"
    );

    // The credential was used, and the provider's own words about it did not
    // come back.
    let sent = transport.bodies_for(ACCESS_TOKEN_PATH);
    assert!(
        sent.iter().any(|body| body.contains(SENTINEL)),
        "the stored device code must have been sent to the provider: {sent:?}"
    );
}

/// The authorised path must not leak the credential either — and it must not
/// leak the *token* the provider issued.
#[tokio::test]
async fn the_authorised_response_carries_neither_the_device_code_nor_the_token() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::authorising());

    let start = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/start", "", Arc::clone(&transport)))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    let text = assert_carries_no_secret(response, SENTINEL, "the authorised response").await;
    assert!(
        !text.contains(ACCESS_TOKEN),
        "the provider's token must never reach the browser: {text}"
    );
    let value = parse(&text);
    assert_eq!(value["status"], "authorized", "{text}");
    assert!(
        value["endpoint_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "the provisioned endpoint's id must be reported: {text}"
    );
}

/// A flow that was stored directly — not through the start route — must be
/// just as quiet.
#[tokio::test]
async fn a_flow_seeded_in_the_store_is_never_echoed() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let poll_id = seed_flow(&harness.state, SENTINEL).await;

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    let text = assert_carries_no_secret(response, SENTINEL, "the seeded poll response").await;
    assert_eq!(parse(&text)["status"], "pending", "{text}");

    // The stored credential was read back and sent — the flow was really
    // polled, rather than answered from nothing.
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains(ACCESS_TOKEN_PATH)),
        "the poll must have asked the provider for a token: {:?}",
        transport.seen()
    );
    let sent = transport.bodies_for(ACCESS_TOKEN_PATH);
    assert!(
        sent.iter().any(|body| body.contains(SENTINEL)),
        "the stored device code must have been sent to the provider: {sent:?}"
    );
}

/// An unknown `poll_id` is a 404, and the 404 must not carry anything.
#[tokio::test]
async fn the_error_response_carries_no_credential() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/copilot/device/poll",
            "poll_id=no-such-poll-id",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let text = assert_carries_no_secret(response, SENTINEL, "the 404 response").await;
    assert!(
        text.to_lowercase().contains("expired"),
        "the 404 must say the session is unknown or expired: {text}"
    );
}

/// Stores a pending flow carrying `credential`, and returns its `poll_id`.
///
/// Written through the store rather than through the route, so the test proves
/// the *stored* secret is quiet — not merely that the start route forgot to
/// copy it into a response.
async fn seed_flow(state: &AppState, credential: &str) -> String {
    let payload = PendingDeviceFlow::new(OAuthSecret::new(credential))
        .with_host("github.com")
        .with_owner("alice")
        .with_user_code(USER_CODE)
        .with_verification_uri(VERIFICATION_URI);

    let store = (*state.store).clone();
    let started: BrowserDeviceStart = tokio::task::spawn_blocking(move || {
        let conn = store.connect().expect("connect");
        let clock = TestClock::at(NOW);
        let flows = DeviceFlowStore::new(&conn, &clock);
        flows
            .add(
                DeviceFlowProvider::CopilotPublic,
                &payload,
                Some(5),
                Some(900),
            )
            .expect("store the flow")
    })
    .await
    .expect("the seeding task finishes");

    started.poll_id.to_string()
}

/// Every provider gets its three routes, and every one of them is wired.
///
/// The Python builds one router per provider from a shared factory
/// (`routes/device_flow.py:135`), and the Rust store knows three providers
/// (`oauth_device_flow.rs:54-61`). A route that is not mounted falls through
/// to the Leptos shell, which answers `/api/` paths with its own 404 — so the
/// test asserts the answer is *not* that one.
#[tokio::test]
async fn every_provider_has_its_three_routes_wired() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    for prefix in [
        "/api/copilot",
        "/api/copilot-enterprise",
        "/api/chatgpt-subscription",
    ] {
        for action in ["start", "poll", "cancel"] {
            let uri = format!("{prefix}/device/{action}");
            let body = if action == "start" && prefix.contains("enterprise") {
                "enterprise_url=github.example.com".to_owned()
            } else if action == "start" {
                String::new()
            } else {
                "poll_id=no-such-poll-id".to_owned()
            };

            let response = harness
                .router()
                .oneshot(harness.post(&uri, &body, Arc::clone(&transport)))
                .await
                .expect("router responds");
            let text = assert_carries_no_secret(response, SENTINEL, &uri).await;

            assert!(
                !text.contains("no such endpoint"),
                "{uri} is not mounted: the shell's own 404 answered it ({text})"
            );
            // The route's own vocabulary, so a shell 404 cannot pass for it.
            match action {
                "poll" => assert!(
                    text.contains("expired"),
                    "{uri} answered without the route's own 404: {text}"
                ),
                "cancel" => assert!(
                    text.contains("cancelled"),
                    "{uri} did not answer as a cancel: {text}"
                ),
                _ => assert!(
                    text.contains(USER_CODE),
                    "{uri} did not answer as a device-flow start: {text}"
                ),
            }
        }
    }
}

/// The `ChatGPT` provider's credential is a `device_auth_id`, and it must be
/// as quiet as a GitHub `device_code`.
#[tokio::test]
async fn the_chatgpt_provider_keeps_its_credential_too() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/chatgpt-subscription/device/start",
            "",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");

    let body = assert_carries_no_secret(response, SENTINEL, "the ChatGPT start response").await;
    let value = parse(&body);
    assert_eq!(
        value["user_code"], USER_CODE,
        "the user code must be present: {body}"
    );
    assert_eq!(
        value["verification_uri"], VERIFICATION_URI,
        "the verification URI must be present: {body}"
    );
    assert!(
        value["poll_id"].as_str().is_some_and(|id| !id.is_empty()),
        "the poll handle must be present: {body}"
    );
    assert!(
        value.get("device_code").is_none(),
        "the reply must not even have a `device_code` key: {body}"
    );
}

/// The enterprise provider talks to the host the admin named, not to
/// `github.com` — the two are separate deployments with separate client ids.
#[tokio::test]
async fn the_enterprise_provider_uses_the_host_it_was_given() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/copilot-enterprise/device/start",
            "enterprise_url=github.example.com",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");

    let body = assert_carries_no_secret(response, SENTINEL, "the enterprise start response").await;
    assert!(parse(&body)["poll_id"].as_str().is_some(), "{body}");
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains("github.example.com")),
        "the enterprise flow must talk to the host the admin named: {:?}",
        transport.seen()
    );
    assert!(
        !transport
            .seen()
            .iter()
            .any(|url| url.contains("github.com/login")),
        "the enterprise flow must not be served by the public deployment"
    );
}

/// With no transport installed, the route must **fail loudly**.
///
/// `odysseus-web` carries no HTTP client, so the production default cannot
/// reach a provider. A route that answered "pending" or invented a user code
/// would be a stub presented as working (`AGENTS.md` N2). It must report the
/// failure instead — and the report must not carry anything the provider said.
#[tokio::test]
async fn without_a_transport_the_start_route_fails_loudly() {
    let harness = Harness::new().await;

    // No `Outbound` is inserted, so the router's own default is used.
    let request = Request::builder()
        .method("POST")
        .uri("/api/copilot/device/start")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(
            header::COOKIE,
            format!("{SESSION_COOKIE}={}", harness.session),
        )
        .body(Body::empty())
        .expect("request");

    let response = harness
        .router()
        .oneshot(request)
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::BAD_GATEWAY,
        "a provider that cannot be reached is a 502, not a fabricated success"
    );
    let text = assert_carries_no_secret(response, SENTINEL, "the failed start response").await;
    assert!(
        !text.contains(USER_CODE),
        "no user code may be invented when the provider was never reached: {text}"
    );
}

// ---------------------------------------------------------------------------
// The admin gate — the denial path
// ---------------------------------------------------------------------------

/// The three device-flow routes, for the gate tests.
const GATED_ROUTES: [&str; 3] = [
    "/api/copilot/device/start",
    "/api/copilot/device/poll",
    "/api/copilot/device/cancel",
];

/// The form body each gated route wants.
fn gate_body(uri: &str) -> String {
    if uri.ends_with("/start") {
        String::new()
    } else {
        String::from("poll_id=no-such-poll-id")
    }
}

/// A request with no identity at all is refused with a 401.
///
/// The gate refuses it before any device-flow work: no provider is contacted
/// and no flow is stored.
#[tokio::test]
async fn a_caller_with_no_identity_is_refused_by_every_device_flow_route() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    for uri in GATED_ROUTES {
        let response = harness
            .router()
            .oneshot(post_anonymous(uri, &gate_body(uri), Arc::clone(&transport)))
            .await
            .expect("router responds");

        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{uri} must refuse an anonymous caller"
        );
    }

    assert!(
        transport.seen().is_empty(),
        "a refused caller must not reach the provider: {:?}",
        transport.seen()
    );
}

/// An ordinary user is refused with a 403 on all three routes.
///
/// The Python's counterpart is `test_routes_are_admin_gated`: the gate runs
/// before the handler, so the answer is the same whatever the route would have
/// done.
#[tokio::test]
async fn a_non_admin_is_refused_by_every_device_flow_route() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    for uri in GATED_ROUTES {
        let response = harness
            .router()
            .oneshot(post_as(
                &harness.bob_session,
                uri,
                &gate_body(uri),
                Arc::clone(&transport),
            ))
            .await
            .expect("router responds");

        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{uri} must refuse a non-administrator"
        );
    }

    assert!(
        transport.seen().is_empty(),
        "a refused caller must not reach the provider: {:?}",
        transport.seen()
    );
}

/// A bearer token is refused with a 403 — **even though its owner is an
/// administrator**.
///
/// This is the property the commit message claimed and nothing proved: a
/// delegated credential resolves to its owner for *ownership*, but it never
/// inherits the owner's *authority* (`AGENTS.md` §7). The token here is owned
/// by `alice`, who is an administrator, so a gate that consulted the owner
/// would admit it.
#[tokio::test]
async fn a_bearer_token_never_inherits_its_owners_admin_authority() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    // The premise: the token's owner really is an administrator.
    assert!(
        harness.state.is_admin("alice").await.expect("admin flag"),
        "the token's owner must be an administrator, or the test proves nothing"
    );

    for uri in GATED_ROUTES {
        let response = harness
            .router()
            .oneshot(post_with_bearer(
                &harness.admin_token,
                uri,
                &gate_body(uri),
                Arc::clone(&transport),
            ))
            .await
            .expect("router responds");

        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "{uri} must refuse a bearer token, even one owned by an administrator"
        );
    }

    assert!(
        transport.seen().is_empty(),
        "a refused caller must not reach the provider: {:?}",
        transport.seen()
    );
}

// ---------------------------------------------------------------------------
// The provider failure and the provisioning failure
// ---------------------------------------------------------------------------

/// A provider that cannot be reached must not be reported as "the user has
/// not authorised yet".
///
/// The store's state machine swallows a provider-call failure into `pending`,
/// so the browser would otherwise poll forever against a provider that is
/// down. The route says so — with a fixed, redacted detail, never the
/// provider's own words.
#[tokio::test]
async fn an_unreachable_provider_is_visible_in_the_poll_answer() {
    let harness = Harness::new().await;
    let start_transport = Arc::new(FakeTransport::new());

    let start = harness
        .router()
        .oneshot(harness.post(
            "/api/copilot/device/start",
            "",
            Arc::clone(&start_transport),
        ))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    // The provider is down for the poll.
    let transport = Arc::new(FakeTransport::unreachable());
    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    assert_eq!(response.status(), StatusCode::OK);
    let text = assert_carries_no_secret(response, SENTINEL, "the unreachable poll response").await;
    let value = parse(&text);
    assert_eq!(value["status"], "pending", "{text}");
    assert_eq!(
        value["detail"], "the provider did not answer",
        "an unreachable provider must be visible, not indistinguishable from \
         'the user has not authorised yet': {text}"
    );
    // The provider was asked, and the credential was sent to it.
    let sent = transport.bodies_for(ACCESS_TOKEN_PATH);
    assert!(
        sent.iter().any(|body| body.contains(SENTINEL)),
        "the poll must have tried the provider: {sent:?}"
    );
}

/// A provider that answers "pending" is *not* an unreachable provider.
///
/// The detail must not appear when the provider was reached and said "not yet" —
/// otherwise the detail would be noise on every ordinary poll.
#[tokio::test]
async fn a_provider_that_answers_pending_carries_no_failure_detail() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    let start = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/start", "", Arc::clone(&transport)))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post("/api/copilot/device/poll", &body, Arc::clone(&transport)))
        .await
        .expect("router responds");

    let text = assert_carries_no_secret(response, SENTINEL, "the poll response").await;
    let value = parse(&text);
    assert_eq!(value["status"], "pending", "{text}");
    assert!(
        value["detail"].is_null(),
        "a provider that answered must not be reported as unreachable: {text}"
    );
}

/// A grant that could not be turned into an endpoint is reported as a failure,
/// not as a silent success.
///
/// The `ChatGPT` provider is the reachable way to provoke it: the route has no
/// `provider_auth_sessions` API to write the grant into, so it fails closed
/// rather than storing a credential the app could not later refresh
/// (`routes/oauth.rs`, the `ChatGptSubscription` arm of `provision`). The
/// answer must not be a 200 "pending" — the browser would keep polling a flow
/// whose grant has already been obtained.
#[tokio::test]
async fn a_failed_provisioning_is_reported_and_not_hidden_behind_a_pending() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::chatgpt_authorising());

    let start = harness
        .router()
        .oneshot(harness.post(
            "/api/chatgpt-subscription/device/start",
            "",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");
    let start_body = assert_carries_no_secret(start, SENTINEL, "the start response").await;
    let poll_id = parse(&start_body)["poll_id"]
        .as_str()
        .expect("poll id")
        .to_owned();

    let body = format!("poll_id={poll_id}");
    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/chatgpt-subscription/device/poll",
            &body,
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");

    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "a grant that could not be provisioned must not be reported as a success"
    );
    let text = assert_carries_no_secret(response, SENTINEL, "the failed poll response").await;
    assert!(
        !text.contains("\"status\":\"pending\""),
        "a failed provisioning must not be hidden behind a pending: {text}"
    );

    // The provider *was* asked, and the credential *was* sent: the failure is
    // the provisioning, not a provider that never answered.
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains("deviceauth/token")),
        "the provider must have been polled: {:?}",
        transport.seen()
    );
    let sent = transport.bodies_for("deviceauth/token");
    assert!(
        sent.iter().any(|body| body.contains(SENTINEL)),
        "the stored credential must have been sent to the provider: {sent:?}"
    );
    // The token exchange happened too, which means the poll really did reach
    // the authorised outcome — and therefore the provisioning step, which is
    // where the failure is.
    assert!(
        transport
            .seen()
            .iter()
            .any(|url| url.contains("oauth/token")),
        "the authorization code must have been exchanged: {:?}",
        transport.seen()
    );
}

// ---------------------------------------------------------------------------
// The inbound form
// ---------------------------------------------------------------------------

/// A typo'd field name is refused, loudly.
///
/// `deny_unknown_fields` (`AGENTS.md` §4): a form that carries an unknown field
/// is a client bug, and silently dropping the field turns it into a *different*
/// request — here, a poll with no `poll_id`, which answers 422 for the wrong
/// reason.
#[tokio::test]
async fn an_unknown_form_field_is_refused() {
    let harness = Harness::new().await;
    let transport = Arc::new(FakeTransport::new());

    // A poll with a typo'd field *and* the real one: without
    // `deny_unknown_fields` the typo is dropped and the poll proceeds.
    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/copilot/device/poll",
            "poll_id=abc&pollid=abc",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown form field must be refused, not dropped"
    );

    // The start form, likewise.
    let response = harness
        .router()
        .oneshot(harness.post(
            "/api/copilot/device/start",
            "enterprise_host=github.example.com",
            Arc::clone(&transport),
        ))
        .await
        .expect("router responds");
    assert_eq!(
        response.status(),
        StatusCode::UNPROCESSABLE_ENTITY,
        "an unknown form field must be refused, not dropped"
    );

    assert!(
        transport.seen().is_empty(),
        "a form that does not parse must not reach the provider: {:?}",
        transport.seen()
    );
}
