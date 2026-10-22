// static/sw.js — Odysseus PWA Service Worker (Rust port)
//
// Ported from the Python's static/sw.js. The strategy is unchanged:
//
//   - HTML (navigation): stale-while-revalidate. Instant open from cache,
//     background refresh so the next open has latest HTML.
//   - JS/CSS (/static/*.js|.css): network-first, cache fallback for offline.
//     (So code/style edits show up on a normal reload, no manual cache clear.)
//   - Other static assets (images/fonts/libs): cache-first with bg refresh.
//   - API / non-GET: never cached.
//
// Bump CACHE_NAME whenever the precache list or SW logic changes.
//
// ===========================================================================
// THE SCOPE IS `/static/`, AND THAT IS LOAD-BEARING. DO NOT "FIX" IT.
//
// The worker is registered from the wasm entry point as `/static/sw.js`
// (crates/ui/src/pwa.rs -> SERVICE_WORKER_URL). A service worker's default
// scope is the directory its script lives in, so this worker's scope is
// `/static/` — and a worker is never consulted for a request that falls
// outside its scope.
//
// That is the only reason the "cache the app shell" branch at the bottom of
// this file is UNREACHABLE, and it has to stay unreachable:
//
//   * The Rust shell is rendered per request and carries a per-request CSP
//     nonce on its inline scripts — the pre-paint theme script
//     (crates/ui/src/prepaint.js), the boot loader (crates/ui/src/loader.js)
//     and Leptos's own hydration <script> tags.
//   * A cached copy of `/` carries the nonce it was rendered with. The browser
//     compares it against the CSP header of the *current* response, which
//     carries a different, freshly generated nonce — and then refuses the
//     inline scripts.
//   * Nothing betrays it. No server-side error, no status code, no failed
//     request. Hydration never runs, the theme variables are never set, and
//     the user gets the exact "flash of the wrong theme" the pre-paint script
//     exists to prevent: a page that looks wrong and never becomes
//     interactive.
//
// The Python has the same shape and the same saving grace. It registers at
// `/static/sw.js` too (static/index.html:2589), and its own index.html is
// nonce-templated per request ({{CSP_NONCE}}, substituted by
// src/app_helpers.py:48). Its "cache the app shell" branch is therefore
// equally unreachable — which is the only reason caching a nonce-bearing
// document there is harmless.
//
// So: registering this worker at `/sw.js`, or serving it with a
// `Service-Worker-Allowed: /` header, turns that branch from dead code into
// a live hydration bug. Do not do either without first solving the nonce
// problem — a per-request nonce cannot be cached, so the shell would have to
// be served under a hash-based CSP, or the worker would have to rewrite the
// nonce out of the cached document, and neither is in scope here.
// ===========================================================================
const CACHE_NAME = 'odysseus-rust-v1-shell';

// The precache list.
//
// The Python's list names 150 files of *its own* JS bundle — `/static/app.js`,
// `/static/js/*.js`, the KaTeX build — none of which exist in the Rust port,
// where the client bundle is a wasm module served from `/pkg`. A literal copy
// would make every install fire 150 requests that all 404.
//
// The list therefore names the assets the Rust port actually ships under
// `/static/`, and keeps the mechanism identical: fetched at install time, in
// the background, best effort — a single 404 must not block the install.
//
// The Python's second list, PANEL_PRECACHE, holds the modules its index.html
// deliberately does not load (the lazily-imported image-editor graph). The Rust
// port has no such module graph yet — it is a server-rendered shell with one
// wasm bundle — so there is nothing to keep in a second list, and a list of
// files that do not exist would be a lie about what is cached.
//
// `'/'` is here for the same reason it is in the Python's list: the app shell
// is the document this worker is *about*. See the scope warning above — it is
// precached, and never served, because serving it would break hydration. Note
// that `/` is behind the auth gate in both ports, so this fetch answers with
// the shell for a signed-in user and with the login page otherwise; either way
// it is unreachable, so neither is ever served.
//
// The Rust port's own client bundle is deliberately absent from this list and
// cannot be in it: `/pkg/*` is outside this worker's `/static/` scope, so the
// worker never sees those requests. Offline support for the wasm bundle is
// therefore NOT provided by this worker. Saying so here is deliberate — a
// precache list that named `/pkg/odysseus-ui.wasm` would be a claim the code
// does not keep.
const PRECACHE = [
  '/',
  '/static/favicon.svg',
  '/static/manifest.json',
  '/static/icons/icon-192.png',
  '/static/icons/icon-512.png',
  '/static/icons/icon-maskable-512.png',
];

self.addEventListener('install', (e) => {
  e.waitUntil(
    caches.open(CACHE_NAME).then(cache =>
      // addAll is atomic — if any item fails, none are cached. Use individual
      // puts so a single 404 can't block the whole install.
      Promise.all(
        PRECACHE.map(url =>
          fetch(url, { cache: 'reload' })
            .then(res => res.ok ? cache.put(url, res) : null)
            .catch(() => null)
        )
      )
    )
  );
  self.skipWaiting();
});

self.addEventListener('activate', (e) => {
  e.waitUntil(
    caches.keys().then(keys =>
      Promise.all(keys.filter(k => k !== CACHE_NAME).map(k => caches.delete(k)))
    ).then(() => self.clients.claim())
  );
});

self.addEventListener('fetch', (e) => {
  const url = new URL(e.request.url);

  // Never touch API calls or non-GET.
  if (url.pathname.startsWith('/api/') || e.request.method !== 'GET') return;

  // HTML navigation: stale-while-revalidate the app shell — but ONLY for the
  // SPA root. Other navigations (e.g. a deep-linked /static/*.html page) must
  // go to the network/static handlers below; otherwise every navigation was
  // served the app index, replacing the page the user actually asked for.
  //
  // UNREACHABLE, and it must stay that way: this worker's scope is `/static/`,
  // and a navigation to `/` is outside it, so the worker is never consulted
  // for it. See the scope warning at the top of this file for why making it
  // reachable would break hydration with no visible error.
  if (e.request.mode === 'navigate' && url.pathname === '/') {
    e.respondWith(
      caches.open(CACHE_NAME).then(async cache => {
        const cached = await cache.match('/');
        const network = fetch(e.request).then(res => {
          if (res && res.ok) cache.put('/', res.clone());
          return res;
        }).catch(() => cached);
        return cached || network;
      })
    );
    return;
  }

  // JS/CSS: network-first — always try the network so code/style edits show up
  // on a normal reload; fall back to cache only when offline.
  if (url.pathname.startsWith('/static/') && /\.(js|css)(\?|$)/.test(url.pathname + url.search)) {
    e.respondWith(
      fetch(e.request).then(res => {
        if (res && res.ok) {
          const copy = res.clone();
          caches.open(CACHE_NAME).then(cache => cache.put(e.request, copy));
        }
        return res;
      }).catch(() => caches.match(e.request))
    );
    return;
  }

  // Other static assets (images, fonts, libs): cache-first with background refresh.
  if (url.pathname.startsWith('/static/')) {
    e.respondWith(
      caches.open(CACHE_NAME).then(async cache => {
        const cached = await cache.match(e.request);
        const fetching = fetch(e.request).then(res => {
          if (res && res.ok) cache.put(e.request, res.clone());
          return res;
        }).catch(() => cached);
        return cached || fetching;
      })
    );
    return;
  }
});
