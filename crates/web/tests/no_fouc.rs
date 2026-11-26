//! T0107 — the no-FOUC half of the theme test.
//!
//! T0101 proves the shell renders and T0103 proves the script reaches the
//! browser with the right nonce. Neither proves the browser EXECUTES the
//! pre-paint script before it paints anything. This test closes that gap with a
//! real headless browser: it serves the actual SSR body from the production
//! router, injects a probe at the very start of `<body>` that reads the computed
//! custom properties at the earliest possible moment, and asserts they already
//! equal the values derived from `theme.rs`. A script that ran after first paint
//! would leave the probe with the unstyled fallback values, and the test fails.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    axum::{body::Body, http::Request},
    std::time::Duration,
    tower::ServiceExt as _,
};

use odysseus_web::AppState;

/// The probe runs as the FIRST thing in the body, before any styled content.
/// It records computed values into data attributes that `--dump-dom` exposes.
const PROBE: &str = r"<script>
(function () {
  var s = getComputedStyle(document.documentElement);
  var names = ['--hl-bg','--hl-fg','--hl-keyword','--hl-string','--hl-comment',
               '--hl-function','--hl-number','--hl-builtin','--hl-variable','--hl-params'];
  var out = [];
  for (var i = 0; i < names.length; i++) {
    out.push(s.getPropertyValue(names[i]).trim());
  }
  document.body.setAttribute('data-paint-vars', out.join('|'));
})();
</script>";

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

async fn rendered_shell() -> String {
    let mut request = Request::builder()
        .uri("/")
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
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body")
        .to_vec()
        .pipe(String::from_utf8)
        .expect("utf8 body")
}

trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}
impl<T> Pipe for T {}

/// Render the real shell, inject the probe at the start of `<body>`, and let a
/// headless browser execute it. `--dump-dom` then exposes the computed values.
fn computed_vars_with_browser(body: &str) -> String {
    // Insert AFTER the opening tag's `>`, not after the `<` of `<body` —
    // otherwise the attributes land inside the script and HTML parsing breaks.
    // Seed the saved theme BEFORE the pre-paint script runs, the way a real
    // user's localStorage would be on a second visit. Without it the script
    // deliberately does nothing and no --hl-* variable is set.
    let theme = &odysseus_ui::THEMES[0].1;
    let seed = format!(
        r"<script>try{{localStorage.setItem('odysseus-theme',JSON.stringify({{colors:{{bg:{:?},fg:{:?},panel:{:?},border:{:?},red:{:?}}}}}))}}catch(e){{}}</script>",
        theme.bg, theme.fg, theme.panel, theme.border, theme.red
    );
    let head = body.find("<head").expect("head tag") + 6;
    let head_close = body[head..].find('>').expect("head tag closes") + head + 1;
    let seeded = format!("{}{}{}", &body[..head_close], seed, &body[head_close..]);
    // Recompute the body offset against the seeded document, not the original.
    let body_open = seeded.find("<body").expect("body tag");
    let body_close = seeded[body_open..].find('>').expect("body tag closes") + body_open + 1;
    let with_probe = format!(
        "{}{}{}",
        &seeded[..body_close],
        PROBE,
        &seeded[body_close..]
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let file = dir.path().join("shell.html");
    std::fs::write(&file, &with_probe).expect("write html");
    // A file:// origin blocks localStorage, so the seed cannot be read. Serve
    // the document over a real HTTP origin with a one-shot TCP responder.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let payload = std::fs::read(&file).expect("read html");
    std::thread::spawn(move || {
        use std::io::{Read as _, Write as _};
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&payload);
        }
    });
    let url = format!("http://127.0.0.1:{port}/");
    let output = std::process::Command::new("google-chrome")
        .args([
            "--headless",
            "--no-sandbox",
            "--disable-gpu",
            "--disable-dev-shm-usage",
            "--virtual-time-budget=2000",
            "--dump-dom",
            &url,
        ])
        .output()
        .expect("headless chrome");
    assert!(
        output.status.success(),
        "chrome failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let dom = String::from_utf8_lossy(&output.stdout);
    let start = dom
        .find("data-paint-vars=\"")
        .expect("the probe must have run in the browser");
    let rest = &dom[start + "data-paint-vars=\"".len()..];
    let end = rest.find('"').expect("attribute close");
    rest[..end].to_owned()
}

#[tokio::test]
async fn the_browser_applies_theme_variables_before_body_content() {
    let shell = rendered_shell().await;
    // The pre-paint script must be in <head>, ahead of any styled content.
    let head_end = shell.find("</head>").expect("head");
    let script_at = shell
        .find("PREPAINT")
        .or_else(|| shell.find("--hl-bg"))
        .expect("prepaint script in head");
    assert!(
        script_at < head_end,
        "the theme script must be inlined in <head>"
    );

    let observed = computed_vars_with_browser(&shell);
    let expected = odysseus_ui::syntax_vars(&odysseus_ui::THEMES[0].1)
        .expect("palette derives")
        .iter()
        .map(|(_, value)| normalize_colour(value))
        .collect::<Vec<_>>()
        .join("|");
    assert_eq!(
        observed, expected,
        "the first painted frame must already use the derived theme"
    );
}

/// Chrome reports custom-property values verbatim; the palette stores hex
/// strings. Compare after folding case and whitespace only.
fn normalize_colour(value: &str) -> String {
    value.trim().to_ascii_lowercase()
}
