//! T0106 — the PWA manifest and the service worker.
//!
//! Two artefacts, two failure modes, and both of them are silent.
//!
//! **The manifest.** A manifest that names an icon which is not there does not
//! fail: the browser requests the icon, gets a 404, and either falls back to
//! another icon or installs the app without one. So the icons the manifest
//! names are checked against the files on disk — a missing one is a test
//! failure, not a 404 in a log nobody reads.
//!
//! **The service worker.** The dangerous part is not the worker's logic, it is
//! its *scope*. The worker is registered at `/static/sw.js`, so it controls
//! `/static/` and nothing else, and the browser never consults it for a
//! navigation to `/`. That is what keeps its app-shell branch unreachable —
//! and it has to stay unreachable, because the shell is rendered per request
//! and carries a per-request CSP nonce on its inline scripts. A cached copy of
//! `/` would be served with a stale nonce, the browser would refuse the inline
//! scripts, and hydration would never run: no server-side error, no status
//! code, and the exact "flash of the wrong theme" the pre-paint script exists
//! to prevent.
//!
//! The tests here therefore pin the *paths* — the manifest URL, the worker's
//! script URL and the scope that follows from it — rather than the worker's
//! behaviour, which no host-side test can observe.

#![expect(
    clippy::expect_used,
    reason = "fixture helpers in an integration test; clippy does not class these as test code"
)]

use {
    leptos::prelude::*,
    odysseus_ui::{MANIFEST_URL, SERVICE_WORKER_SCOPE, SERVICE_WORKER_URL},
    std::path::{Path, PathBuf},
};

/// The repository's `static/` directory — the one `crates/web` serves at
/// `/static` (`crates/web/src/app.rs::static_dir`).
fn static_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("static")
}

/// The shell's `<head>`, rendered.
///
/// The whole document cannot be rendered here: `<Router>` needs a browser
/// location under `hydrate` and a server URL under `ssr`, and neither exists in
/// a plain host-side render — so a test that wanted to look at the shell's
/// markup had nothing to look at. The head has no such dependency, which is
/// why it is its own component (`odysseus_ui::app::Head`).
///
/// The owner is what makes the render possible at all: `use_context` needs a
/// reactive owner to look in, and without one the context lookup is skipped
/// rather than fatal — so the nonce would silently be absent.
fn render_head() -> String {
    let owner = Owner::new();
    owner.set();
    view! {
        <html lang="en">
            <head>
                <odysseus_ui::app::Head/>
            </head>
        </html>
    }
    .to_html()
}

/// The manifest, parsed.
fn manifest() -> serde_json::Value {
    let path = static_dir().join("manifest.json");
    let raw = std::fs::read_to_string(&path).expect("the manifest is a committed file");
    serde_json::from_str(&raw).expect("the manifest is valid JSON")
}

/// The service worker's source.
fn service_worker() -> String {
    let path = static_dir().join("sw.js");
    std::fs::read_to_string(&path).expect("the service worker is a committed file")
}

/// The URLs the service worker precaches, read out of its own source.
///
/// Parsed from the file rather than restated here: a second copy of the list
/// would be a third thing to keep in step, and the point of the test is that
/// the *file* is right.
fn precached_urls(source: &str) -> Vec<String> {
    let start = source
        .find("const PRECACHE = [")
        .expect("the worker declares a precache list");
    let body = &source[start..];
    let end = body.find("\n];").expect("the precache list is terminated");
    body[..end]
        .lines()
        .filter_map(|line| {
            let line = line.trim().trim_end_matches(',').trim();
            Some(line.strip_prefix('\'')?.strip_suffix('\'')?.to_owned())
        })
        .collect()
}

/// The manifest link has to be in the document, or the browser never learns
/// that the application is installable.
#[test]
fn the_shell_links_the_manifest() {
    let html = render_head();
    assert!(
        html.contains("rel=\"manifest\""),
        "the shell's head must carry a manifest link; html was: {html}"
    );
    assert!(
        html.contains(MANIFEST_URL),
        "the manifest link must point at {MANIFEST_URL}; html was: {html}"
    );
}

/// A manifest link outside `<head>` is ignored by the browser, so the link
/// being *present* is not enough — it has to be inside the head.
#[test]
fn the_manifest_link_is_inside_the_head() {
    let html = render_head();
    let head_start = html.find("<head").expect("the document has a head");
    let head_end = html.find("</head>").expect("the head is closed");
    let head = &html[head_start..head_end];
    assert!(
        head.contains(MANIFEST_URL),
        "the manifest link must be inside <head>; head was: {head}"
    );
}

/// The registration belongs to the wasm entry point, not to an inline script
/// in the shell.
///
/// An inline registration would be a *second* nonce-bearing inline script
/// under `script-src 'nonce-…'`, and the browser reports a missing or wrong
/// nonce by refusing to run the script — silently, as far as the server is
/// concerned.
#[test]
fn the_shell_does_not_register_the_worker_from_an_inline_script() {
    let html = render_head();
    assert!(
        !html.contains("serviceWorker"),
        "the service worker must be registered from the wasm entry point, not \
         from an inline script in the shell; html was: {html}"
    );
}

/// The registration must actually happen, or the worker is a file nobody runs.
#[test]
fn the_registration_happens_in_the_wasm_entry_point() {
    let source =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/hydrate.rs"))
            .expect("the wasm entry point is a committed file");
    assert!(
        source.contains("register_service_worker"),
        "the wasm entry point must register the service worker"
    );
}

/// The worker is registered where the Python registers it.
///
/// The path is not cosmetic: a service worker's default scope is the directory
/// its script lives in, so this path *is* the scope. Moving it to `/sw.js` — or
/// serving it with a `Service-Worker-Allowed: /` header — would widen the
/// scope to the whole origin and make the worker's app-shell branch reachable.
#[test]
fn the_worker_is_registered_at_the_path_the_python_uses() {
    assert_eq!(
        SERVICE_WORKER_URL, "/static/sw.js",
        "the worker must be registered where the Python registers it"
    );
}

/// The scope that follows from the script URL, spelled out.
///
/// The default scope is the script's directory, so this is not a free choice:
/// it is what the browser derives from [`SERVICE_WORKER_URL`]. The test derives
/// it the same way and compares, so the two cannot drift apart.
#[test]
fn the_scope_is_the_directory_the_worker_is_served_from() {
    let derived = SERVICE_WORKER_URL
        .rsplit_once('/')
        .map(|(directory, _)| format!("{directory}/"))
        .expect("the worker URL has a directory");
    assert_eq!(
        derived, SERVICE_WORKER_SCOPE,
        "the scope must be the directory of the script URL"
    );
}

/// The scope must not cover the shell.
///
/// This is the invariant the whole design rests on: a worker whose scope
/// covered `/` would be consulted for a navigation to `/`, and the copy of the
/// shell it has cached carries the CSP nonce of the request that cached it —
/// which no longer matches the current response's nonce, so the browser would
/// refuse the inline scripts and hydration would never run.
#[test]
fn the_scope_does_not_cover_the_shell() {
    assert_ne!(
        SERVICE_WORKER_SCOPE, "/",
        "a worker scoped to / would be consulted for the shell itself"
    );
    assert!(
        SERVICE_WORKER_URL.starts_with(SERVICE_WORKER_SCOPE),
        "the worker must live inside its own scope"
    );
}

/// The registration must not widen the scope on its own.
///
/// `navigator.serviceWorker.register(url, {scope: '/'})` is the JavaScript way
/// of doing the same thing as a `Service-Worker-Allowed` header, and it is the
/// mistake most likely to be made while "fixing" the worker. The registration
/// is inline JavaScript in `src/pwa.rs`, so the check reads that block.
#[test]
fn the_registration_does_not_widen_the_scope() {
    let source = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/pwa.rs"))
        .expect("the PWA module is a committed file");
    let javascript = source
        .split("inline_js = \"")
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .expect("the registration is inline JavaScript");

    assert!(
        !javascript.contains("scope"),
        "the registration must not pass a scope option; it would widen the \
         worker's scope to the whole origin"
    );
    assert!(
        javascript.contains("serviceWorker"),
        "the registration must actually register a service worker"
    );
}

/// Nothing may widen the scope behind the worker's back.
///
/// `Service-Worker-Allowed: /` on the response would do it without a line of
/// JavaScript changing. It is a *server* header, so a service worker cannot
/// set it — but the worker's own file must not smuggle one in either, and the
/// warning comment in it must not read like code that does.
#[test]
fn nothing_widens_the_worker_scope() {
    let source = service_worker();
    for (number, line) in source.lines().enumerate() {
        if !line.contains("Service-Worker-Allowed") {
            continue;
        }
        assert!(
            line.trim_start().starts_with("//"),
            "line {} mentions Service-Worker-Allowed outside a comment: {line}",
            number + 1
        );
    }
}

/// The nonce hazard is the one thing in this file that a future reader cannot
/// rediscover by reading the code — the code looks fine, and the failure it
/// causes is invisible.
///
/// So the explanation is pinned by a test: if it is ever deleted, this fails.
#[test]
fn the_worker_documents_the_nonce_hazard() {
    let source = service_worker();
    assert!(
        source.contains("nonce"),
        "the worker must explain the CSP-nonce hazard; the failure it causes is \
         silent, so the explanation is the only defence"
    );
    assert!(
        source.contains("scope"),
        "the worker must explain why its scope is /static/ and must stay there"
    );
}

/// The app-shell branch is kept, and it is kept unreachable.
///
/// The branch is the worker's most dangerous code, and it is only safe because
/// of the scope. Both halves of that statement are asserted: the branch is
/// there (so the port is faithful), and the scope keeps it out of reach.
#[test]
fn the_app_shell_branch_is_present_but_out_of_reach() {
    let source = service_worker();
    assert!(
        source.contains("e.request.mode === 'navigate'"),
        "the app-shell branch must be kept, so the port stays faithful"
    );
    assert!(
        !SERVICE_WORKER_SCOPE.contains('/') || SERVICE_WORKER_SCOPE != "/",
        "the app-shell branch is only unreachable while the scope is /static/"
    );
}

/// Every icon the manifest names must exist.
///
/// A missing icon is a 404 the browser ignores, and an install with no icon.
#[test]
fn every_icon_the_manifest_names_exists() {
    let manifest = manifest();
    let icons = manifest["icons"]
        .as_array()
        .expect("the manifest declares an icons array");
    assert!(
        !icons.is_empty(),
        "the manifest must declare at least one icon, or the app installs without one"
    );

    for icon in icons {
        let src = icon["src"].as_str().expect("every icon declares a src");
        // The manifest's icon paths are relative to the manifest's own URL, so
        // with the manifest at /static/manifest.json they resolve under
        // /static/.
        let path = static_dir().join(src);
        assert!(
            path.is_file(),
            "the manifest names the icon {src}, which does not exist at {}",
            path.display()
        );
        let size = std::fs::metadata(&path)
            .expect("the icon is readable")
            .len();
        assert!(size > 0, "the icon {src} is empty");
    }
}

/// The manifest's own `start_url` and `scope` have to be where the shell
/// actually is.
///
/// The Rust shell is served at `/` (`crates/web/src/app.rs`: `route("/", …)`),
/// so `/` is right — but it is asserted rather than assumed, because a
/// manifest whose `start_url` points at a path the server does not serve
/// launches the installed app into a 404.
#[test]
fn the_manifest_points_at_where_the_shell_lives() {
    let manifest = manifest();
    assert_eq!(
        manifest["start_url"].as_str(),
        Some("/"),
        "the shell is served at /, so the manifest must start there"
    );
    assert_eq!(
        manifest["scope"].as_str(),
        Some("/"),
        "the manifest's scope must cover the shell"
    );
}

/// The manifest file itself must be where the shell says it is.
///
/// The shell links `/static/manifest.json`; `crates/web` serves the
/// repository's `static/` directory at `/static`. If the manifest were
/// written somewhere else, the link would 404 and the browser would fall back
/// to guessing the metadata.
#[test]
fn the_manifest_is_where_the_shell_links_to_it() {
    let path = static_dir().join(
        MANIFEST_URL
            .strip_prefix("/static/")
            .expect("the manifest URL is served from /static"),
    );
    assert!(
        path.is_file(),
        "the shell links {MANIFEST_URL}, which does not exist at {}",
        path.display()
    );
}

/// The worker file must be where the registration says it is.
#[test]
fn the_worker_file_is_where_the_registration_points() {
    let path = static_dir().join(
        SERVICE_WORKER_URL
            .strip_prefix("/static/")
            .expect("the worker URL is served from /static"),
    );
    assert!(
        path.is_file(),
        "the worker is registered at {SERVICE_WORKER_URL}, which does not \
         exist at {}",
        path.display()
    );
}

/// Every precached static asset must exist.
///
/// The worker's install handler fetches the list in the background and skips
/// whatever 404s, so a stale entry costs a request and nothing else — which is
/// exactly why it goes unnoticed. Asserted here so it is noticed.
#[test]
fn every_precached_static_file_exists() {
    let source = service_worker();
    let urls = precached_urls(&source);
    assert!(
        !urls.is_empty(),
        "the worker must precache something, or it is a file nobody runs"
    );

    // The shell is not a static file; it is the document, and it is behind the
    // auth gate in both ports.
    let missing: Vec<&String> = urls
        .iter()
        .filter(|url| url.as_str() != "/")
        .filter(|url| {
            let Some(relative) = url.strip_prefix("/static/") else {
                return true;
            };
            !static_dir().join(relative).is_file()
        })
        .collect();

    assert!(
        missing.is_empty(),
        "the worker precaches files that do not exist: {missing:?}"
    );
}

/// The icons the manifest names must be precached too, or the installed app
/// has no icon offline.
#[test]
fn the_manifest_icons_are_precached() {
    let source = service_worker();
    let urls = precached_urls(&source);
    let manifest = manifest();
    let icons = manifest["icons"]
        .as_array()
        .expect("the manifest declares an icons array");

    for icon in icons {
        let src = icon["src"].as_str().expect("every icon declares a src");
        let url = format!("/static/{src}");
        assert!(
            urls.iter().any(|precached| precached == &url),
            "the manifest names {url}, which the worker does not precache"
        );
    }
}
