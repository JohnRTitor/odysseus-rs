//! T0111 — zero inline `style` attributes in the Rust shell.
//!
//! The Python audit found 435 static `style=` declarations in `index.html`
//! and `login.html` plus 3,234 CSSOM writes. The CSSOM writes are not gated
//! by `style-src`, and the static declarations live in documents the Rust port
//! does not have: its shell is server-rendered Leptos using Tailwind classes.
//! So the invariant that remains for this port is: NO rendered element and NO
//! injected script may carry a `style=` attribute — the escape hatch must not
//! be re-opened to make an unfinished panel look styled.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{
        body::Body,
        http::{Request, StatusCode},
    },
    std::time::Duration,
    tower::ServiceExt as _,
};

use odysseus_web::AppState;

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

async fn body_for(uri: &str) -> String {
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
    let response = odysseus_web::app::router(&state())
        .oneshot(request)
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK, "{uri}");
    axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec()
        .pipe(String::from_utf8)
        .expect("utf8")
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

#[tokio::test]
async fn the_rendered_shell_uses_classes_never_inline_style() {
    for uri in ["/", "/models", "/sessions"] {
        let body = body_for(uri).await;
        assert!(
            !body.to_ascii_lowercase().contains("style="),
            "{uri} must not render an inline style attribute"
        );
    }
    // The two injected scripts are the remaining places a style= could hide.
    assert!(!odysseus_ui::PREPAINT_SCRIPT.contains("style="));
    assert!(!odysseus_ui::app::LOADER_SCRIPT.contains("style="));
}
