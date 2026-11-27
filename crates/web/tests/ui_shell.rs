//! T0101/T0103 — the SSR shell must actually render, and the pre-paint script
//! must reach the browser carrying the same nonce the CSP header authorises.
//!
//! These drive the **real production router**, security headers included, for the
//! same reason `middleware_wiring.rs` does: a shell can compile, render an empty
//! body, and stay 200 — and every unit-level assertion on it would still pass.
//! The one failure mode that cannot be caught any other way here is nonce drift,
//! which produces a permanently unstyled page and zero server-side errors.
//!
//! `leptos_routes` is not exercised: the shell is reached through
//! `app::router`, so this covers the path a browser actually takes.

// `clippy.toml` sets `allow-expect-in-tests`, but clippy only treats a `#[test]`
// function as test code, not the fixture helpers below, which do trip
// `expect_used` (denied workspace-wide).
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

/// Leptos's out-of-order HTML streaming spawns onto a global executor, and on
/// non-wasm targets Leptos does **not** initialise one — `leptos::task::spawn`
/// reaches `any_spawner::Executor::spawn`, which panics if nothing set it up.
/// The same call belongs in the server's `main`; without it every `/` request
/// aborts mid-render, and no unit test on the components would notice.
fn init_executor_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = any_spawner::Executor::init_tokio();
    });
}

/// A configured install, so `/` is past the auth gate rather than a login redirect.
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

/// A request as it arrives from a real socket.
///
/// `ConnectInfo` is not optional decoration: without it the auth gate has no peer
/// address, cannot apply the loopback bypass, and redirects to `/login`. A test
/// that omits it measures the login page, not the shell.
fn from_loopback(uri: &str) -> Request<Body> {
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

/// Status, body and the raw CSP header for `GET /`.
async fn get_root() -> (StatusCode, String, Option<String>) {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/"))
        .await
        .expect("router responds");
    let status = response.status();
    let csp = response
        .headers()
        .get("content-security-policy")
        .and_then(|v| v.to_str().ok())
        .map(ToOwned::to_owned);
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    (status, String::from_utf8_lossy(&body).into_owned(), csp)
}

#[tokio::test]
async fn the_root_document_is_server_rendered_html() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK, "body was: {body}");
    let lowered = body.to_lowercase();
    assert!(
        lowered.contains("<!doctype html>"),
        "the root must be a full HTML document, not a fragment; body was: {body}"
    );
}

#[tokio::test]
async fn the_title_tag_is_in_the_rendered_head() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("<title>Odysseus</title>"),
        "leptos_meta must emit the title into the SSR document; body was: {body}"
    );
}

/// T0103's whole point is that the theme script runs *before* first paint. Missing
/// means a flash of the wrong theme; present-but-divergent from `theme.rs` means
/// permanently wrong colours.
///
/// The expected variable set is derived from `theme.rs` rather than written out
/// here. A hardcoded list would be a third copy of the same ten names, and the
/// test would then pass against a script that had drifted from both — which is
/// the exact failure a third copy invites.
#[tokio::test]
async fn the_served_prepaint_script_sets_every_syntax_variable() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);

    let expected = odysseus_ui::syntax_vars(&odysseus_ui::THEMES[0].1)
        .expect("the first palette entry must derive")
        .iter()
        .map(|(name, _)| name.to_owned())
        .collect::<std::collections::BTreeSet<_>>();

    assert!(
        expected.len() >= 10,
        "the palette should derive at least ten syntax variables, got {}",
        expected.len()
    );
    for var in &expected {
        assert!(
            body.contains(var.as_str()),
            "the served pre-paint script must set {var}; body was: {body}"
        );
    }
}

/// The nonce in the script tag and the nonce in `script-src` are produced by
/// different code paths. If they ever drift, the browser refuses the inline
/// script and the page is unstyled forever, with nothing in the server logs.
#[tokio::test]
async fn the_inline_script_nonce_matches_the_csp_header() {
    let (status, body, csp) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    let csp = csp.expect("CSP header must be present on the shell");

    let header_nonce = csp
        .split("'nonce-")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .filter(|n| !n.is_empty())
        .unwrap_or("");

    assert_ne!(header_nonce.len(), 0, "no nonce in script-src: {csp}");
    assert!(
        body.contains(&format!("nonce=\"{header_nonce}\"")),
        "the inline script must carry the nonce script-src authorises; \
         header nonce was {header_nonce}, body was: {body}"
    );
}

/// N2: an unimplemented feature must say so. A chat window rendering empty looks
/// broken; one rendering a disabled control with a reason looks unfinished, which
/// is the truth.
#[tokio::test]
async fn the_shell_advertises_that_chat_is_not_built_yet() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    let lowered = body.to_lowercase();
    assert!(
        lowered.contains("not") && lowered.contains("chat"),
        "the shell must state chat is unimplemented rather than render an empty window; \
         body was: {body}"
    );
}

/// T0100: the compiled Tailwind stylesheet must be both referenced and servable.
///
/// Two independent failure modes, and only the pair catches both. The `<Stylesheet>`
/// tag can exist while `/pkg` is not mounted at all — the browser then gets the Leptos
/// fallback, which is a 200 HTML document where CSS was requested, and the page
/// silently renders unstyled. Conversely `/pkg` can be mounted while the tag is
/// missing, which is equally unstyled.
///
/// A missing stylesheet file is asserted rather than treated as a skip: `cargo
/// leptos build --frontend-only` is the step that produces it, and this test is
/// meant to fail loudly when someone edits the CSS input without rebuilding.
#[tokio::test]
async fn the_compiled_stylesheet_is_referenced_and_actually_served() {
    const HREF: &str = "/pkg/odysseus-ui.css";

    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(HREF),
        "the shell must reference the compiled stylesheet at {HREF}; body was: {body}"
    );

    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback(HREF))
        .await
        .expect("router responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let css = String::from_utf8_lossy(&body).into_owned();

    assert_eq!(
        status,
        StatusCode::OK,
        "{HREF} must be served from site/pkg — run `cargo leptos build \
         --frontend-only` if the client bundle has not been built yet"
    );
    assert!(
        css.contains("tailwindcss"),
        "{HREF} was served but is not Tailwind output ({} bytes); a stale or empty \
         file would leave the page unstyled",
        css.len()
    );
}

/// T0433/A1: `/login` is a real Leptos route, not the shell's 404 fallback.
/// A `fallback` would still answer 200 with "Not found", so the body has to be
/// checked as well as the status.
#[tokio::test]
async fn the_login_page_is_a_registered_route() {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/login"))
        .await
        .expect("router responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let html = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::OK);
    assert!(
        html.contains("data-testid=\"login-page\""),
        "/login fell through to the shell's NotFound route: {html}"
    );
    assert!(
        html.contains("Sign In"),
        "the login form must render its submit label server-side: {html}"
    );
}

/// The shadcn component crates emit their utility classes from dependency
/// sources. If the pinned copy in `crates/ui/style/shadcn-classes.rs` drifts,
/// Tailwind silently emits no declarations and the form arrives unstyled — the
/// build stays green, so this assertion is the only guard.
#[tokio::test]
async fn shadcn_login_classes_have_real_css_declarations() {
    const HREF: &str = "/pkg/odysseus-ui.css";
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback(HREF))
        .await
        .expect("router responds");
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let css = String::from_utf8_lossy(&body);
    for class in [".bg-primary", ".border-input", ".text-muted-foreground"] {
        assert!(
            css.contains(class),
            "compiled Tailwind output is missing {class}; re-copy the shadcn class \
             strings into crates/ui/style/shadcn-classes.rs and rebuild"
        );
    }
}

/// The favicon is a committed source asset under `site/static`, not a data URI.
/// A data-URI icon would need `img-src data:` in the CSP, which this deployment does
/// not grant, so the file has to be served for the icon to appear at all.
#[tokio::test]
async fn the_favicon_is_served_from_the_static_mount() {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/static/favicon.svg"))
        .await
        .expect("router responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");

    assert_eq!(status, StatusCode::OK, "/static is not mounted");
    let svg = String::from_utf8_lossy(&body);
    assert!(
        svg.contains("<svg"),
        "the favicon must be an SVG, got {} bytes",
        svg.len()
    );
}

/// T0112: the served document must contain nothing the tightened `style-src`
/// blocks.
///
/// The policy test in `security.rs` proves the header is tight. This proves the page
/// is *compatible* with it — a CSP that is correct on paper and that the page
/// violates is just a broken page. Both directions have to hold, and only the
/// combination means the escape can stay closed.
///
/// Checked rather than eyeballed because all three are invisible in a passing
/// render: the browser silently drops a disallowed style, so the page still returns
/// 200 and still looks structurally fine.
#[tokio::test]
async fn the_served_page_contains_nothing_the_tightened_policy_blocks() {
    let (status, body, csp) = get_root().await;
    assert_eq!(status, StatusCode::OK);

    let csp = csp.expect("CSP header must be present");
    assert!(
        csp.contains("style-src 'self'") && !csp.contains("style-src 'self' 'unsafe-inline'"),
        "this test is only meaningful under the tightened policy, got: {csp}"
    );

    // 1. No markup `style=` attribute anywhere. This is what `'unsafe-inline'` in
    //    `style-src` used to authorise, and the reason the Python UI needed it.
    assert!(
        !body.contains("style="),
        "the page must not use markup style attributes under `style-src 'self'`"
    );

    // 2. No <style> element. A stylesheet from 'self' is a <link>, which is fine;
    //    an inline <style> block is not, and would need a nonce we do not issue.
    assert!(
        !body.contains("<style"),
        "the page must not emit an inline <style> block under `style-src 'self'`"
    );

    // 3. Every <script> carries the nonce. A single un-nonced inline script means
    //    the browser refuses it and hydration silently never runs — which is the
    //    same class of failure as the 404 page once rendered with a 200.
    let nonce = csp
        .split("'nonce-")
        .nth(1)
        .and_then(|rest| rest.split('\'').next())
        .filter(|n| !n.is_empty())
        .unwrap_or("");
    assert_ne!(nonce.len(), 0, "no nonce in script-src: {csp}");

    let scripts = body.matches("<script").count();
    let nonced = body.matches(&format!("nonce=\"{nonce}\"")).count();
    assert_eq!(
        nonced, scripts,
        "every <script> must carry the nonce; found {scripts} script tags and \
         {nonced} nonces in: {body}"
    );
}

/// T0112 again, from the other end: the stylesheet the page links must be loadable
/// under `style-src 'self'`. A `<link>` to a served file is allowed; this guards
/// against someone "fixing" a style problem by inlining the Tailwind output, which
/// would work in dev and be blocked in production.
#[tokio::test]
async fn the_stylesheet_is_linked_not_inlined() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    // Attribute order is not guaranteed — `leptos_meta` emits
    // `<link id="leptos" rel="stylesheet" href="...">` — so both attributes are
    // asserted independently rather than as one literal string.
    assert!(
        body.contains(r#"rel="stylesheet""#) && body.contains(r#"href="/pkg/odysseus-ui.css""#),
        "Tailwind must arrive as a <link> from 'self', not as an inline <style>: {body}"
    );
}

/// T0105. The loader must be *styled*, not merely present.
///
/// Every one of the Python overlay's eight inline style declarations became a
/// Tailwind class in this port, which moved the failure mode: a missing class
/// produces no error, no failed request and no visible symptom in any test that
/// only checks the HTML. The overlay would simply stop covering the page, which is
/// the exact failure it exists to prevent.
///
/// So this asserts the compiled stylesheet actually carries the declarations. It is
/// deliberately a list of concrete CSS values rather than class names, because the
/// class names are the thing that could silently stop matching — Tailwind emits
/// `.5` for `opacity-50`, not `0.5`, so a literal-copy assertion would be brittle
/// in exactly the wrong direction.
#[tokio::test]
async fn the_loader_overlay_is_actually_styled_by_the_compiled_css() {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/pkg/odysseus-ui.css"))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let css = String::from_utf8_lossy(&bytes).into_owned();

    for declaration in [
        "position: fixed",              // covers the viewport
        "inset: 0",                     //
        "z-index: 99999",               // above everything
        "flex-direction: column",       //
        "align-items: center",          //
        "justify-content: center",      //
        "padding-top: 10px",            // room for the bouncing dot
        "font-size: 11px",              //
        "white-space: pre",             // the wave glyphs must not wrap
        "transition-property: opacity", // the fallback fade
    ] {
        assert!(
            css.contains(declaration),
            "the loader depends on `{declaration}`, which the compiled stylesheet \
             does not define -- a Tailwind class stopped matching"
        );
    }

    // The wave's colour is a color-mix against the runtime theme custom property.
    // Asserted separately because a `color-mix` typo fails silently into
    // transparent text rather than into a missing declaration.
    assert!(
        css.contains("color-mix") && css.contains("--brand-color"),
        "the wave colour must interpolate against --brand-color"
    );
}

/// T0105. The overlay is server-rendered because its job is to cover the gap
/// between the first byte and hydration — a client-rendered overlay arrives after
/// the flash it exists to hide.
#[tokio::test]
async fn the_loader_overlay_is_in_the_served_document() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains("id=\"app-loader\"") && body.contains("id=\"loader-wave\""),
        "the overlay must be server-rendered, before the router; body was: {body}"
    );
    // And the script that animates and eventually removes it must be inline and
    // nonce-gated, because its 5 s fallback covers a boot where the bundle never
    // arrives -- which a bundled script could not do.
    assert!(
        body.contains("__odysseusLoaderWaveStop"),
        "the loader's stop hook must be reachable from the shell"
    );
}

/// T0106. The PWA manifest must be linked from the served document.
///
/// The component-level test in `crates/ui/tests/pwa.rs` proves the markup; this
/// proves it survives the whole route, which is the only place a `leptos_meta`
/// tag can vanish — `leptos_meta` collects its tags into a context and injects
/// them by searching the rendered HTML for `</head>`, and that injection only runs
/// under the `ssr` feature. A `<Link rel="manifest">` would therefore be emitted
/// by the component and absent from the document.
#[tokio::test]
async fn the_pwa_manifest_is_linked_from_the_served_document() {
    let (status, body, _) = get_root().await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.contains(r#"rel="manifest""#) && body.contains("/static/manifest.json"),
        "the shell must link the PWA manifest; body was: {body}"
    );
}

/// T0106. Every file the manifest references must actually exist, or the
/// manifest is a set of 404s that the browser reports only as a console warning
/// nobody reads.
#[tokio::test]
async fn every_file_the_manifest_references_is_served() {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/static/manifest.json"))
        .await
        .expect("router responds");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    let manifest = String::from_utf8_lossy(&bytes).into_owned();

    let mut icons = Vec::new();
    let mut rest = manifest.as_str();
    while let Some(at) = rest.find("\"src\"") {
        rest = &rest[at + 5..];
        let Some(open) = rest.find('"') else { break };
        rest = &rest[open + 1..];
        let Some(close) = rest.find('"') else { break };
        icons.push(rest[..close].to_owned());
        rest = &rest[close + 1..];
    }
    assert!(
        !icons.is_empty(),
        "the manifest must reference at least one icon; got: {manifest}"
    );

    for icon in icons {
        // The manifest's `src` values are relative to the manifest's own URL, so
        // `/static/manifest.json` + `icons/icon-192.png` is `/static/icons/icon-192.png`.
        let url = format!("/static/{icon}");
        let response = odysseus_web::app::router(&state())
            .oneshot(from_loopback(&url))
            .await
            .expect("router responds");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the manifest references {icon}, which is not served at {url}"
        );
    }
}

/// An unknown path must reach the Leptos `NotFound` route rather than axum's
/// default empty 404 — the shell owns the 404 body, since it owns the document.
#[tokio::test]
async fn an_unknown_path_renders_the_shells_own_not_found_route() {
    let response = odysseus_web::app::router(&state())
        .oneshot(from_loopback("/no/such/page"))
        .await
        .expect("router responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let body = String::from_utf8_lossy(&body).into_owned();

    assert_eq!(status, StatusCode::NOT_FOUND, "body was: {body}");
    assert!(
        body.contains("<!doctype html>") || body.to_lowercase().contains("<!doctype html>"),
        "the 404 must come from the Leptos shell, not axum; body was: {body}"
    );
}

/// The session UI's `#[server]` calls POST to `/api/ui/{fn}`. Without the
/// mount in `app::base()` they fall through to the Leptos shell, which answers
/// an HTML document to a program — the same failure mode the API 404 rule
/// exists to prevent. A bogus function name is enough to prove the mount: the
/// server-fn handler answers it, rather than the shell route.
#[tokio::test]
async fn the_production_router_mounts_the_ui_server_fn_handler() {
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/ui/no_such_function")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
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
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    let body = String::from_utf8_lossy(&body).into_owned();

    assert_ne!(
        status,
        StatusCode::NOT_FOUND,
        "the /api/ui handler must be mounted; body was: {body}"
    );
    assert!(
        !content_type.contains("text/html"),
        "a server-fn POST must never fall through to the HTML shell: {content_type}"
    );
}

/// The production shell must inject a real store-backed gateway into the
/// Leptos context. Without that one line, SSR renders an empty session list
/// and only hydration would fill it — a first-paint regression no component
/// test can catch.
#[tokio::test]
async fn production_shell_injects_the_session_gateway() {
    let app_state = state();
    app_state
        .sessions
        .create(odysseus_store::sessions::NewSession {
            id: String::from("ssr-visible"),
            name: String::from("SSR Visible Session"),
            endpoint_url: String::new(),
            model: String::new(),
            owner: String::from("alice"),
            rag: false,
            now: 0.0,
        })
        .await
        .expect("session created");

    let mut request = from_loopback("/sessions");
    request
        .extensions_mut()
        .insert(odysseus_web::identity::AuthContext::cookie_session("alice"));

    let response = odysseus_web::app::router(&app_state)
        .oneshot(request)
        .await
        .expect("router responds");
    let body = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body reads");
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(
        body.contains("SSR Visible Session"),
        "the first SSR document must carry the real session; body was: {body}"
    );
}

/// A registered server function must execute with the handler-provided
/// gateway context. A bogus function name only proves the route is mounted;
/// this test would fail if the context closure stopped providing the gateway.
#[tokio::test]
async fn a_registered_server_fn_runs_with_the_gateway_context() {
    leptos::server_fn::axum::register_explicit::<odysseus_ui::sessions::transport::ListSessions>();
    let fn_path =
        <odysseus_ui::sessions::transport::ListSessions as leptos::server_fn::ServerFn>::PATH
            .to_owned();
    let app_state = state();
    app_state
        .sessions
        .create(odysseus_store::sessions::NewSession {
            id: String::from("post-visible"),
            name: String::from("POST Visible Session"),
            endpoint_url: String::new(),
            model: String::new(),
            owner: String::from("alice"),
            rag: false,
            now: 0.0,
        })
        .await
        .expect("session created");

    let mut request = Request::builder()
        .method("POST")
        .uri(fn_path)
        .header("content-type", "application/json")
        .body(Body::from("null"))
        .expect("request");
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
            [127, 0, 0, 1],
            40_000,
        ))));
    request
        .extensions_mut()
        .insert(odysseus_web::identity::AuthContext::cookie_session("alice"));

    let response = odysseus_web::app::router(&app_state)
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body reads");
    let body = String::from_utf8_lossy(&body).into_owned();
    assert!(status.is_success(), "status={status} body={body}");
    assert!(body.contains("POST Visible Session"), "body={body}");
}
