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
//! verification URI *are* present.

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
        api_tokens::ApiTokenStore,
        auth::AuthStore,
        oauth_device_flow::{
            BrowserDeviceStart, DeviceFlowProvider, DeviceFlowStore, PendingDeviceFlow, TestClock,
        },
        oauth_secret::OAuthSecret,
    },
    std::{
        collections::BTreeMap,
        path::PathBuf,
        sync::{Arc, Mutex},
        time::Duration,
    },
    tower::ServiceExt as _,
};

use odysseus_web::{
    AppState,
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
    /// Every URL the route asked for.
    seen: Mutex<Vec<String>>,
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
            seen: Mutex::new(Vec::new()),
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

    /// The URLs the route asked for.
    fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("lock").clone()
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
        _body: &PostBody,
        _timeout: Duration,
    ) -> Result<
        odysseus_store::model_endpoints::ProbeResponse,
        odysseus_store::model_endpoints::TransportError,
    > {
        self.seen.lock().expect("lock").push(url.to_owned());
        let body = if url.contains("/login/device/code") {
            &self.device_code
        } else if url.contains("deviceauth/usercode") {
            &self.device_auth
        } else if url.contains("/login/oauth/access_token") {
            &self.access_token
        } else {
            &self.device_auth_poll
        };
        Ok(odysseus_store::model_endpoints::ProbeResponse::ok(
            body.clone(),
        ))
    }
}

/// A configured install with one administrator, `alice`.
struct Harness {
    state: AppState,
    session: String,
    /// The directory the database and the key live in.
    _dir: PathBuf,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.keep();
        let store = Store::open(path.join("app.db"));
        store.migrate().expect("migrate");
        // The store seals `model_endpoints.api_key` with this key, and the
        // provisioning step needs it (`DATA_MIGRATION.md` §6).
        std::fs::write(path.join(".app_key"), TEST_FERNET_KEY).expect("write key");

        let auth = AuthStore::new(&path);
        auth.prepare().expect("prepare auth store");
        auth.create_user("alice", "correct horse battery", true)
            .expect("create admin");
        let session = auth.issue_token("alice").expect("issue session");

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
            session,
            _dir: path,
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
        let mut request = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::COOKIE, format!("session={}", self.session))
            .body(Body::from(body.to_owned()))
            .expect("request");
        request.extensions_mut().insert(Outbound {
            transport: transport as Arc<dyn HttpTransport>,
            clock: Arc::new(FixedClock),
        });
        request
    }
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
    let harness = Harness::new();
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
    let harness = Harness::new();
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
}

/// A provider that quotes the credential in its error body must not have that
/// text echoed.
#[tokio::test]
async fn a_provider_error_quoting_the_credential_is_not_echoed() {
    let harness = Harness::new();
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
}

/// The authorised path must not leak the credential either — and it must not
/// leak the *token* the provider issued.
#[tokio::test]
async fn the_authorised_response_carries_neither_the_device_code_nor_the_token() {
    let harness = Harness::new();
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
    let harness = Harness::new();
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
}

/// An unknown `poll_id` is a 404, and the 404 must not carry anything.
#[tokio::test]
async fn the_error_response_carries_no_credential() {
    let harness = Harness::new();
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
    let harness = Harness::new();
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
    let harness = Harness::new();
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
    let harness = Harness::new();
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
    let harness = Harness::new();

    // No `Outbound` is inserted, so the router's own default is used.
    let request = Request::builder()
        .method("POST")
        .uri("/api/copilot/device/start")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("session={}", harness.session))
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
