//! T0123 — pin the startup and first-byte budgets with assertions.
//!
//! The numbers were measured into `docs/baseline/2026-10-04-rust.json`; nothing
//! asserted them, so a regression could land silently. This test does two
//! things: it asserts the RECORDED baseline still satisfies the budgets (so a
//! falsified baseline cannot be used to support a "N× faster" claim), and it
//! drives the real production router over loopback-style requests and asserts
//! the observed p95 first byte stays under 200 ms.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{body::Body, http::Request},
    std::time::{Duration, Instant},
    tower::ServiceExt as _,
};

use odysseus_web::AppState;

/// From the task: process startup must be under 150 ms.
const STARTUP_BUDGET_MS: f64 = 150.0;
/// From the task: first byte must be under 200 ms.
const FIRST_BYTE_BUDGET_MS: f64 = 200.0;

fn init_executor_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = any_spawner::Executor::init_tokio();
    });
}

fn state() -> AppState {
    init_executor_once();
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.keep();
    let store = odysseus_store::Store::open(path.join("app.db"));
    store.migrate().expect("migrate");
    let auth = odysseus_store::auth::AuthStore::new(&path);
    auth.prepare().expect("prepare auth store");
    auth.create_user("alice", "correct horse battery", true)
        .expect("create admin");
    AppState {
        api_tokens: std::sync::Arc::new(odysseus_store::api_tokens::ApiTokenStore::new(
            store.clone(),
        )),
        sessions: odysseus_store::sessions::SessionStore::new(store.clone()),
        auth: std::sync::Arc::new(auth),
        store: std::sync::Arc::new(store),
        internal_tool_token: std::sync::Arc::from("t"),
        localhost_bypass: true,
        login_limiter: std::sync::Arc::new(odysseus_store::ratelimit::RateLimiter::new(
            odysseus_web::routes::auth::LOGIN_MAX_REQUESTS,
            Duration::from_secs(odysseus_web::routes::auth::LOGIN_WINDOW_SECONDS),
        )),
        setup_limiter: std::sync::Arc::new(odysseus_store::ratelimit::RateLimiter::new(
            odysseus_web::routes::auth::SETUP_MAX_REQUESTS,
            Duration::from_secs(odysseus_web::routes::auth::SETUP_WINDOW_SECONDS),
        )),
        request_timeout: Duration::from_secs(45),
        slow_request_threshold: Duration::from_secs_f64(0.75),
    }
}

fn loopback(uri: &str) -> Request<Body> {
    let mut request = Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("request");
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40_000,
        ))));
    request
}

#[test]
fn the_recorded_baseline_satisfies_both_budgets() {
    // AGENTS.md N7: a performance claim needs a baseline file. Assert the
    // recorded numbers, not just their existence, so a stale or edited file
    // cannot silently support a claim it no longer backs.
    let raw = include_str!("../../../docs/baseline/2026-10-04-rust.json");
    let baseline: serde_json::Value = serde_json::from_str(raw).expect("valid baseline json");
    let startup = &baseline["service"]["startup"];
    let median = startup["median_ms"].as_f64().expect("startup median");
    let max = startup["max_ms"].as_f64().expect("startup max");
    assert!(median < STARTUP_BUDGET_MS, "startup median {median} ms");
    assert!(max < STARTUP_BUDGET_MS, "startup worst run {max} ms");

    let load = &baseline["service"]["load"];
    // The first (concurrency 1) row is the p50/p95 the task's budget refers to.
    let first = load.get(0).expect("a load row");
    let p95_us = first["ttfb_us_p95"].as_f64().expect("ttfb p95");
    assert!(
        p95_us < FIRST_BYTE_BUDGET_MS * 1000.0,
        "recorded single-client TTFB p95 {p95_us} us"
    );
}

#[tokio::test]
async fn the_router_first_byte_stays_under_budget() {
    let app = odysseus_web::app::router(&state());
    // Warm up: the first request pays page-cache and lazy-init costs, which
    // the baseline records separately as the startup outlier.
    for _ in 0..5 {
        let response = app
            .clone()
            .oneshot(loopback("/api/health"))
            .await
            .expect("warmup");
        assert!(response.status().is_success());
    }

    let mut samples = Vec::with_capacity(40);
    for _ in 0..40 {
        let started = Instant::now();
        let response = app
            .clone()
            .oneshot(loopback("/api/health"))
            .await
            .expect("response");
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        assert!(response.status().is_success());
        samples.push(elapsed);
    }
    samples.sort_by(f64::total_cmp);
    // p95 of 40 samples is the 38th (index 37) — comfortably below 200 ms.
    let p95 = samples[37];
    assert!(
        p95 < FIRST_BYTE_BUDGET_MS,
        "first-byte p95 {p95:.2} ms breached the {FIRST_BYTE_BUDGET_MS} ms budget"
    );
}
