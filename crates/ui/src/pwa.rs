//! The PWA surface: the manifest the browser reads, and the service worker the
//! browser runs.
//!
//! **Two files, two jobs.** `static/manifest.json` is what the browser fetches
//! to learn the application's name, its icons and its installability; it is
//! linked from the shell's `<head>` (see [`crate::app::Head`]). `static/sw.js`
//! is the worker itself; it is *registered* from the wasm entry point (the
//! private `crate::hydrate` module) rather than from an inline `<script>`, so
//! the shell does not grow a second nonce-bearing inline script for something
//! that is a browser concern anyway.
//!
//! **The scope is the load-bearing part.** The worker is registered at
//! `/static/sw.js`, so its scope is `/static/` — and a service worker is never
//! consulted for a request outside its scope. That is what keeps the worker's
//! "cache the app shell at `/`" branch unreachable, and it has to stay
//! unreachable: the Rust shell is rendered per request and carries a
//! per-request CSP nonce on its inline scripts, so a cached copy of `/` would
//! be served with a stale nonce, the browser would refuse the inline scripts,
//! and hydration would never run — with no server-side error and no status
//! code to show for it. The full reasoning, and the evidence from the Python
//! that has the same shape, is in the header of `static/sw.js`; it is written
//! there because that is where a future reader would "fix" the scope.
//!
//! The manifest's `icons` paths are relative to the manifest's own URL, so with
//! the manifest at `/static/manifest.json` they resolve to
//! `/static/icons/icon-192.png` and its siblings — which is why those files
//! live under `static/icons/` and not under `static/` itself.

/// Where the PWA manifest is served from.
///
/// The browser resolves this relative to the document, and the shell's `<head>`
/// links it verbatim.
pub const MANIFEST_URL: &str = "/static/manifest.json";

/// Where the service worker is served from, and therefore where it is
/// registered from.
///
/// **This path is the scope.** A service worker's default scope is the
/// directory its script lives in, so a worker registered at `/static/sw.js`
/// controls `/static/` and nothing else. Registering it at `/sw.js` — or
/// serving it with a `Service-Worker-Allowed: /` header — would widen the scope
/// to the whole origin and make the worker's app-shell branch reachable, which
/// breaks hydration because the shell's inline scripts carry a per-request CSP
/// nonce. See the header of `static/sw.js`.
pub const SERVICE_WORKER_URL: &str = "/static/sw.js";

/// The scope the service worker gets from being served at [`SERVICE_WORKER_URL`].
///
/// The directory of the script URL, `/static/`. It is spelled out rather than
/// derived so that the test can assert the scope the worker actually has
/// instead of trusting a comment.
pub const SERVICE_WORKER_SCOPE: &str = "/static/";

/// Register the service worker.
///
/// Only the browser build registers one: the `hydrate` feature selects the wasm
/// client, and there is no `navigator` outside a browser. Under SSR the
/// registration never happens at all, which is correct — a service worker is
/// registered by the page, not by the server that rendered it.
///
/// Every failure is swallowed, exactly as the Python's
/// `navigator.serviceWorker.register('/static/sw.js').catch(()=>{})` does. A
/// browser without service-worker support, a browser that refuses the
/// registration (private mode, an insecure origin), a rejected promise — none
/// of them is a reason to break a page that works.
#[cfg(feature = "hydrate")]
pub(crate) fn register_service_worker() {
    #[cfg(target_arch = "wasm32")]
    browser::register(SERVICE_WORKER_URL);
}

/// The browser half of the registration.
///
/// `web-sys` is deliberately **not** a dependency of this crate: Leptos does not
/// enable its `Navigator`/`ServiceWorker` features, so the DOM call cannot be
/// made from Rust without pulling in a dependency the crate has no other use
/// for. `wasm-bindgen`'s `inline_js` is the narrow tool for the job — the
/// JavaScript is compiled into the wasm-bindgen glue beside the rest of the
/// client bundle, and the dependency graph is unchanged.
///
/// The guard is the Python's, verbatim: `if ('serviceWorker' in navigator)`.
/// It is not optional. In a browser without service-worker support
/// `navigator.serviceWorker` is `undefined`, so calling `.register` on it
/// throws **synchronously** — and a `.catch` on the returned promise would
/// never see it.
#[cfg(all(feature = "hydrate", target_arch = "wasm32"))]
mod browser {
    use wasm_bindgen::prelude::*;

    #[wasm_bindgen(inline_js = "
export function odysseus_register_service_worker(url) {
  if (!('serviceWorker' in navigator)) return;
  navigator.serviceWorker.register(url).catch(() => {});
}
")]
    extern "C" {
        fn odysseus_register_service_worker(url: &str);
    }

    /// Register `url` as the page's service worker.
    pub(super) fn register(url: &str) {
        odysseus_register_service_worker(url);
    }
}
