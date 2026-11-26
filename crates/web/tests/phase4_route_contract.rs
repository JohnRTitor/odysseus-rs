//! T4478 / T0522 — the four Phase 4 chat paths are decision constants only.
//!
//! `crates/agent/src/loop_decisions.rs:754-760` records the four contracts,
//! but no agent loop in this tree produces `odysseus_domain::events::StreamEvent`
//! values and no run registry backs resume/stop/status. Mounting them would
//! mean an endpoint that cannot do what its name promises (N2). This test
//! pins the honest state: the production router does **not** resolve any of
//! the four paths as an SSE route; each falls through to the UI shell.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{body::Body, http::Request},
    odysseus_store::{Store, api_tokens::ApiTokenStore, auth::AuthStore, sessions::SessionStore},
    std::{sync::Arc, time::Duration},
    tower::ServiceExt as _,
};

use odysseus_web::AppState;

fn state() -> (AppState, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Store::open(dir.path().join("app.db"));
    let auth = AuthStore::new(store.data_dir().expect("data dir"));
    auth.prepare().expect("prepare auth store");
    let state = AppState {
        api_tokens: Arc::new(ApiTokenStore::new(store.clone())),
        sessions: SessionStore::new(store.clone()),
        auth: Arc::new(auth),
        store: Arc::new(store),
        internal_tool_token: Arc::from("test-internal-token"),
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
    (state, dir)
}

/// None of the four paths is an SSE endpoint yet.
///
/// The assertion is deliberately on the response's content type and body: a
/// status-only test would silently pass even if an SSE handler had been mounted
/// and had answered successfully. The unmatched path currently falls through
/// to the shell, whose exact answer is not part of this contract — only the
/// absence of an `text/event-stream` response is.
#[tokio::test]
async fn the_four_phase4_paths_are_not_mounted_as_sse_routes() {
    let (state, _dir) = state();
    let cases = [
        ("GET", "/api/chat/stream"),
        ("POST", "/api/chat/resume/session-1"),
        ("POST", "/api/chat/stop/session-1"),
        ("GET", "/api/chat/stream_status/session-1"),
    ];
    for (method, uri) in cases {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("a request");
        let response = odysseus_web::app::router_without_auth(&state)
            .oneshot(request)
            .await
            .expect("the router answers");
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(
            !content_type.contains("text/event-stream"),
            "{method} {uri} must not be an SSE route; content-type was {content_type}"
        );
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("read the fallback body");
        let body = String::from_utf8_lossy(&bytes);
        assert!(
            !body.starts_with("data:") && !body.starts_with("event:"),
            "{method} {uri} produced an SSE body"
        );
    }
}
