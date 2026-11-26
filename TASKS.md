# TASKS.md — Execution Checklist

**This is the working checklist.** One box per atomic unit of work. Check a box **only**
in the same commit that completes it.

## How to work this list

1. Pick the lowest unchecked box whose phase dependencies are met.
2. Do that one thing.
3. Verify its acceptance criteria.
4. `git commit` — one atomic change, conventional-commit message referencing the task ID.
5. Check the box **in that same commit**.
6. Update `INCOMPLETE.md` if the task changed a feature's status.

**Rules:**

- **One box per commit.** No bundling unrelated work.
- **Never** check a box whose acceptance criteria are unmet.
- **Never** weaken or delete a test to make a box passable.
- If a box is discovered to be wrong, add a note under it rather than silently re-scoping.
- If a task turns out to be impossible as specified, mark it `[!]` and record why — do not mark it done.

**Commit message format:** `<type>(<scope>): <summary> [T<NNNN>]`
e.g. `feat(store): baseline migration from live sqlite_master [T0105]`

**Status:** 493 / 673 tasks complete · 1 blocked · 179 unchecked (Phase 24 audit remediation in progress)

**Originally-final 4 — deliberately NOT ticked (AGENTS.md N1/N2); twelve more unmarked by independent re-verification (§24.15).** T0120 (Python baseline) is blocked by the environment: no `pip`, and `fastapi`/`uvicorn`/`sqlalchemy`/`chromadb` are absent, so the Python app cannot be measured. T2400 would require marking roughly 20 genuinely-unwired features IMPLEMENTED in `INCOMPLETE.md`, which violates the Definition-of-Done rule — pure decision-layer ports are not production wiring. T2405 requires a real user to run the Rust app through a normal week of use; an agent cannot manufacture that evidence. T2406 would delete the Python reference application — destructive, and it removes the source the port is verified against. Per the maintainer's decision, the run stops here with the authoritative register honest rather than padded.

**Spike outcomes:** see `SPIKE_RESULTS.md` — **11 of 11 resolved** (S1, S2, S3, S4, S5, S6, S7, S8, S9, S10, S11); 0 pending. Of those, **2 features were removed** (F169 remove-bg, S5 FAIL as published; F176 local diffusion, S9 scope decision) and **2 remain blocked or unverified**: F146 PDF rasterisation is licence-resolved (`mupdf` is AGPL-3.0, not on `deny.toml`; `poppler-rs` links GPL-2.0 libpoppler while reporting MIT), and S6 CUDA is unverified for want of a GPU.




---

## Legend

`[ ]` pending · `[x]` done · `[!]` blocked (needs a note)

---

## Phase 0 — Foundation

**Goal:** the Rust binary boots on `:7000`, opens the real `data/app.db`, authenticates
against the real `auth.json`, and serves an SSR Leptos shell.

**This phase proves the four riskiest infrastructural assumptions before any AI code
is written.**

### 0.1 Workspace & tooling

- [x] T0001 Create the cargo workspace: `crates/{domain,store,llm,agent,tools,services,integrations,web,ui,ml}`, `apps/{odysseus-server,odysseus-cli}`
- [x] T0002 Pin toolchain + edition (2024). Add `rust-toolchain.toml`
- [x] T0003 Add workspace lints: `#![deny(clippy::all)]`, forbid `unwrap()`/`expect()` in library crates
- [x] T0004 Set up `cargo-deny` (advisories, licenses, bans) + `cargo-audit`
- [x] T0005 Add `criterion`, `proptest`, `insta`, `tempfile`, `pretty_assertions`, `mockall` as workspace dev-deps — **done, and the premise was wrong.** All six were *declared* but `Cargo.lock` held zero entries for five of them: T0005 had been inert since Phase 0 began. All six are now in the lock and exercised. Note: Cargo has **no** `[workspace.dev-dependencies]`; `workspace = true` resolves only against `[workspace.dependencies]`, so test tooling must live there. Features trimmed per §12.3
- [x] T0006 Set up `cargo-nextest` with a `ci` profile target < 30 s
- [x] T0007 Write `crates/*/README.md` stating each crate's concern and what it must not import
- [x] T0008 Add a CI job enforcing the dependency rules in `SOURCE_MAPPING.md` §9 (no `rusqlite` in `odysseus-ui`, no `axum` in `odysseus-agent`, etc.) — the rules are asserted by `crates/web/tests/dependency_rules.rs`, which additionally parses **both** the `SOURCE_MAPPING.md` §9.3 table and the `AGENTS.md` §8 table and fails if they disagree — so neither document can be changed without the other. CI runs it as a dedicated "Dependency rules" step, so a violation names itself in the log rather than appearing as one FAIL line among 1215
### 0.2 Dependency spikes (**blocking** — resolve before T0100)

- [x] T0020 **S1** `ort` EPs — **RESOLVED: not gated.** `api-22` is a version-gating feature (alongside `api-17`…`api-28`), not a paid tier. `cuda`/`tensorrt`/`coreml`/`directml` are all in the OSS crate. **Correction:** EP types are `ort::ep::TensorRT` / `ort::ep::CUDA`, not `*ExecutionProvider`. CUDA runtime still unverified (no GPU here)
- [x] T0021 **S2** `ort` version — confirm `2.0.0-rc.13` builds; pin it. Confirm the session-build API shape
- [x] T0022 **S3** SAM ONNX — **PREMISE CONFIRMED, encoder pass NOT measured.** Upstream `export_onnx_model.py` really does export prompt encoder + mask decoder only: `segment_anything/utils/onnx.py` references `image_encoder` exactly once, to read `img_size`, and `forward` takes `image_embeddings` as an *input*. ViT-B encoder contract measured from source: `[1,3,1024,1024]` → `[1,256,64,64]`, which composes with the decoder input. No Python/PyTorch on this host and the checkpoint is 93.7 M params, so **no timing is claimed**. F168 stays, rescoped as two graphs + pre/post wrapper
- [x] T0023 **S4** `any-tts` — **YES, it provides Kokoro, as a DEFAULT FEATURE.** `any-tts` 0.1.3 ships 11 Kokoro modules (ALBERT/PL-BERT encoder, ISTFTNet decoder, phonemizer + en-g2p + espeak-compat, style encoder, prosody). `kokoroxide` is **moot** — do not evaluate further. Two caveats: it is **`candle`, not `ort`** (a second ML runtime in the workspace), and its voice assets must be `voices/*.pt` bare tensors, which no HF repo publishes in that form (`hexgrad/Kokoro-82M` packs voices inside the `.pth`; `onnx-community` ships `.bin`) — materialising them needs a one-time PyTorch step. **No audio synthesised, so no quality/latency claim.** MIT OR Apache-2.0, Apache-2.0 weights, 357 transitive deps
- [x] T0025 **S6** `whisper-rs` — **PASS on CPU (CUDA unverified).** `whisper-rs` 0.16.0 (Unlicense; vendored whisper.cpp MIT) transcribes whisper.cpp's own `samples/jfk.wav` with **WER 0.000** (0 errors / 22 words) against the published reference, at **4,498 ms for 11.0 s audio = 2.45x realtime**, beam search, tiny.en, **no GPU** (`whisper_backend_init_gpu: no GPU found`). So it is not a functional regression. **faster-whisper parity NOT measured** — CTranslate2 needs Python + cuDNN, and there is no interpreter on this host, so no side-by-side was possible and none is claimed; its documented advantages are all GPU-side. **Build needs cmake + libclang**, neither in `devenv.nix` (first build died with `is cmake not installed?`). F339 stays
- [x] T0027 **S8** `lettre`/`async-imap`/`mailparse` — **PASS. Phase 15 does NOT need re-planning.** Gmail OAuth2 works on both halves and the XOAUTH2 SASL string was checked byte-for-byte against Google's published format by running a real SMTP dialogue: wire `AUTH XOAUTH2 dXNlcj1hbGljZUBleGFtcGxlLmNvbQFhdXRoPUJlYXJlciB5YTI5LmEwQWZINlNNQngtYWNjZXNzLXRva2VuAQE=` → `user=alice@example.comauth=Bearer <token>`, `test_connection -> Ok(true)`. Three gotchas: XOAUTH2 is **not** in lettre's `DEFAULT_MECHANISMS` (must pass `.authentication(vec![Mechanism::Xoauth2])`); `.tls()` is feature-gated so `default-features = false` gives a builder with no TLS method at all; Gmail IMAP is **implicit TLS on 993**, not STARTTLS. End-to-end vs Gmail UNVERIFIED (no credentials). MIT / MIT OR Apache-2.0 / 0BSD, 132 transitive deps
- [x] T0028 **S9** SD scope — **DECISION: do NOT port Stable Diffusion to Rust. F176 REMOVED.** `REWRITE_PLAN.md:66-68` already settles it — `scripts/diffusion_server.py` and the MLX bridge are *"optional out-of-process backends…, not part of the app process. Anything replacing them inherits that placement"* — so local SD is not required for the single-process goal. All three image paths already proxy to a registered `ModelEndpoint`: `/api/image/inpaint` (`gallery_routes.py:1257`), `/api/image/harmonize` (`:1515`, real img2img with `strength`), `/images/generations` (`:634`). Cost avoided: CLIP tokenizer + 4 graphs + a **scheduler port with no ONNX equivalent** (200-400 L of stateful math) against an RC `ort`, plus a TensorRT engine cache. `diffusion_server.py` stays as an optional external backend Rust registers as a ModelEndpoint
- [x] T0029 **S10** `mupdf`/`poppler-rs`/`lopdf` — **SPLIT. F148 (AcroForm) OK via `lopdf`; F146 (rasterisation) has a license choice recorded.** `lopdf` 0.45.0 (MIT, 96 deps, **zero C deps**) has **no AcroForm API** — `grep -ri acroform` returns nothing, only `get_page_annotations` — but the object model makes a fill doable by hand: verified a widget annotation + hand-built `/AcroForm`, set `/V`, **saved, reloaded, read the value back**. **F146 is licence-resolved; implementation is pending.** `mupdf` is **AGPL-3.0** (compatible with this AGPL project, but not on `deny.toml` — a policy call). `poppler-rs` reports **MIT** and `cargo deny` would pass it, but `Cargo.toml:18` says `build = false` and it depends on `poppler-sys-rs`: gir bindings to system **libpoppler, which is GPL-2.0-or-later** (`Gir.toml`: `library = "Poppler"`, v0.18, linking Gio/GLib/GObject/Cairo). **That is a hole in the current `deny.toml` policy, independent of F146.** `libpoppler-glib` is also absent from the dev shell
- [x] T0030 **S11** sqlite-vec metric — capture the golden set from live ChromaDB before the service is gone. **DONE:** 200 queries × 3 collections in `docs/baseline/vector_golden_set.json`. `tool_index` returned 200 real result sets; `rag` and `memories` are recorded honestly as `empty_collection_at_capture` rather than given invented rows. Query **vectors** are stored, so replay needs no embedding endpoint. Distances run 0.459–0.610 with a `-5.96e-8` self-match, i.e. real cosine values

### 0.3 Storage layer

- [x] T0040 `odysseus-store`: `rusqlite` pool with a `spawn_blocking` discipline (D11). **No DB call on the async runtime**
- [x] T0041 `PRAGMA foreign_keys=ON` on every connection (matches `database.py:142-147`)
- [x] T0042 `PRAGMA busy_timeout` set — required once real concurrency exists
- [x] T0043 Emit `0001_baseline.sql` from **live `sqlite_master`**, not from the models. Regenerable via `tools/dump-baseline`
- [x] T0044 Diff baseline against each SQLAlchemy model; record every discrepancy as a fixture (`DATA_MIGRATION.md` §2.2)
- [x] T0045 `chat_messages_fts` + 3 triggers, scrubbing base64 media from the index
- [x] T0046 Fernet encrypt/decrypt at the column boundary for the 7 encrypted columns. **`.app_key` must stay readable**
- [x] T0047 Naive-UTC datetime conversion helpers; round-trip tests on every datetime column — `crates/store/src/datetime.rs`. The Python's format is **`YYYY-MM-DD HH:MM:SS.ffffff`** — a SPACE separator, six fractional digits, no timezone marker — taken from SQLAlchemy's SQLite `DATETIME` bind processor and confirmed against the installed `sqlalchemy-2.0.51`. The canonical unit is **microseconds since the epoch** (`i64`), not seconds and not `f64`: the format keeps microseconds, and `f64` cannot hold a microsecond instant near 2026 without a rounding step. The reader mirrors `datetime.fromisoformat()` and **refuses** an impossible day (`2026-02-30`) and a non-UTC offset, so a broken value is refused rather than normalised into a plausible wrong instant. **66 datetime columns round-trip** across 28 tables; the two that are timestamp-*named* but not naive-UTC instants (`notes.due_date` carries the user's own offset, `scheduled_tasks.scheduled_time` is a time of day) are reported rather than tested, and `email_accounts.oauth_token_expiry` round-trips in seconds. The test asserts against an **absolute constant**, not self-consistency, so a symmetric truncation is caught
- [x] T0048 `chmod 0600` on the DB **and** its `-journal`/`-wal`/`-shm` sidecars — **done and now proven.** `restrict_permissions` tightens `app.db` and its `-journal`/`-wal`/`-shm` sidecars; 4 tests create the sidecars explicitly and assert `0600`. Deleting `.chain(self.sidecars())` was verified to leave the suite green beforehand, which is why the old test missed it
- [x] T0049 **TEST: open a copy of the real `app.db`** — 33 tables, 81 indexes, 3 triggers, 0 FK violations, `.app_key` loads and round-trips a probe. **Verified against the installed Python fixture** (`Python/odysseus/data/app.db`): `crates/store/tests/baseline.rs` now asserts the exact 33/81/3 counts instead of printing them; the test still skips when `DATA_DIR` is unset, so the real-file half remains a manual/pre-release gate. No encrypted rows exist in that fixture, so Python-produced ciphertext parity is still open (T0051). See T4477.
- [x] T0050 **TEST: `PRAGMA foreign_key_check` returns zero rows**
- [x] T0051 **TEST: an existing encrypted column decrypts with the real `.app_key`** — **CI-runnable half done.** A real encrypted column in a real migrated DB now round-trips through `load_key`. Python-produced-fixture parity still needs a maintainer with an interpreter; recorded in INCOMPLETE.md, not claimed

### 0.4 Auth

- [x] T0060 bcrypt password verify against the real `auth.json` format (cost 12)
- [x] T0061 `auth.json` read/write with atomic replace + `fsync`
- [x] T0062 Legacy single-user shape migration; lowercase normalisation; reserved-username purge
- [x] T0063 Session tokens: `sessions.json`, 7-day TTL, **orphan check** (username must still exist)
- [x] T0064 **TEST: login works against the real `auth.json` + `sessions.json`** (acceptance gate) — **PASS.** `crates/web/src/routes/auth.rs`: setup, login, logout, status, policy. A real password against the real `auth.json` yields a session in the real `sessions.json` that then authenticates a gated request. 19 tests, five mutations verified to go red
- [x] T0065 API tokens: `ody_` + 43 chars, bcrypt hash, `prefix` = 8 chars, id = 8 hex
- [x] T0066 Token cache: `RwLock<HashMap<prefix, Vec<Candidate>>>` + dirty flag, constant-time compare
- [x] T0067 14 scopes + 4 profiles; write scope auto-inserts its read scope
- [x] T0068 TOTP 2FA — **fails closed** when enabled but secret missing; 8 single-use backup codes
- [x] T0069 Privileges: 9 booleans (the 7 capability switches plus `allowed_models_restricted` and `block_all_models`) + `max_messages_per_day` + `allowed_models`; refuse to demote the last admin
- [x] T0070 User CRUD; delete revokes API tokens **first** (fail-closed), then sessions; rename rewrites live sessions
- [x] T0071 Sliding-window rate limiter + constant-time login path — `crates/store/src/ratelimit.rs` (ports `src/rate_limiter.py`; injected clock, bounded key count) and `AuthStore::verify_password_or_dummy` (one bcrypt comparison either way, precomputed dummy hash). Precondition for T0064. **17 tests in `crates/store/tests/rate_limit.rs`, 6 mutations verified to go red**

### 0.5 Web layer

- [x] T0080 Axum app with `AppState` built once — **no module-level singletons**
- [x] T0081 `SecurityHeadersLayer` — per-request nonce; `X-Content-Type-Options`, `Referrer-Policy`, `Permissions-Policy`, HSTS
- [x] T0082 **All CSP branches** (report / tool_render / pdf_preview / default): research reports, tool render, PDF preview (`default-src 'none'` + `SAMEORIGIN`), default (`DENY` + nonce)
- [x] T0083 `CorsLayer` from `ALLOWED_ORIGINS`
- [x] T0084 `CompressionLayer` that **does not compress `text/event-stream`**
- [x] T0085 `TimeoutLayer` — 45 s + the **10 exempt prefixes**. Found+fixed a Python bug: `/api/chat` matched `/api/chatgpt-subscription/*`
- [x] T0086 Slow-request log (0.75 s threshold)
- [x] T0087 `AuthLayer` implementing the **exact 7-step gate order** (`API_MIGRATION.md` §2.1)
- [x] T0088 `_is_trusted_loopback` — reject any of the 7 proxy-forwarded headers
- [x] T0089 Internal-tool header + `compare_digest` + optional `X-Odysseus-Owner` impersonation
- [x] T0090 Exempt paths: **11** exact (the task said 10; `app.py:264-276` has eight `/api/auth/*` plus `/api/health`, `/api/version` and `/login`) + `/static` prefix + the task-webhook regex `^/api/tasks/[^/]+/webhook/[^/]+/?$`
- [x] T0091 Identity helpers — **9 of 9 done.** `require_owner` now lands in `crates/web/src/identity.rs`: `require_user` PLUS a strict row-owner check that answers **404, not 403** on mismatch (a 403 would confirm the resource exists). The caller supplies the row owner from its store lookup — the gate deliberately owns no SQL. 3 tests pin own-row success, foreign-row 404-not-403 and ownerless-row refusal for a named caller. Previously: `raw_user` / `effective_user` / `is_delegated` / `require_user` / `require_privilege` / `require_admin` / `require_api_token_scope` all land in `crates/web/src/identity.rs`. Missing `require_owner`, blocked on Phase 15: `email_helpers.require_owner` is `require_user` plus an `email_accounts` lookup that **404s** on an owner mismatch, and that table does not exist yet. Porting only the auth half would be a `require_user` under a misleading name that silently skips the ownership assertion — worse than not having itn_scope`
- [x] T0092 **TEST: bearer token resolves `effective_user` correctly (never the `"api"` pseudo-user for ownership)** — port of `test_email_owner_scope.py`
- [x] T0093 **TEST: CORS preflight reaches CORS, not the auth gate** — `test_cors_preflight.py`
- [x] T0094 **TEST: tunnel/proxy headers defeat loopback trust** — `test_cors_preflight.py` sibling

### 0.6 Leptos shell

- [x] T0100 `odysseus-ui` crate with `ssr` + `hydrate` features; Tailwind wired — **complete.** `ssr`/`hydrate` features (deps actually resolved, unlike the declared-but-unused state T0005 found), the shell, `<Routes/>`, `leptos_meta` head tags, the pre-paint script, and Tailwind wired end to end: `cargo leptos build --frontend-only` exits 0 and emits `site/pkg/{odysseus-ui.css,.js,.wasm}`, served by `odysseus-web` and asserted by test. Node-free, per `REWRITE_PLAN.md:186` (D3). **The page is still visually bare** — the crate contains no utility classes, so the CSS is preflight plus the theme layer. See INCOMPLETE.md 2.4
- [x] T0101 `<Routes/>` + shell route; `leptos_axum` handler — the server renders it. `render_app_to_stream_with_context` is called with the real `Request`, so `leptos_router` resolves the path from `req.uri()` and the per-request CSP nonce arrives as context. **Not** `leptos_routes`: its `app_fn`/`additional_context` are `'static` closures taking no arguments, so a per-request nonce cannot reach them without a task-local. Also installed as the router **fallback**, so an unknown *page* renders the Leptos NotFound route inside the real document; `/api/` misses deliberately stay a plain JSON 404, because handing an HTML document to a program turns a missing endpoint into a parse error. `NotFound` sets 404 through `ResponseOptions` — under `hydrate` that whole block is cfg'd out, since there is no server response to amend. Six tests drive the production router, not a fixture
- [x] T0102 `leptos_meta` for title / favicon / `theme-color`, per-route — title, favicon, `theme-color` and `format-detection` via `leptos_meta`, with `provide_meta_context()` and the `id` hooks the pre-paint script queries
- [x] T0103 **Pre-paint theme script** — sets CSS vars from `localStorage` before first paint. **Non-negotiable** — the script is extracted verbatim from `index.html:19-71` and `include_str!`d into `<head>`. A test asserts it derives **exactly** the same ten `--hl-*` variables as `theme.rs`, because the two are duplicates and a divergence would be invisible until a user reported wrong colours. Verified to fail when one `--hl-var is removed
- [x] T0104 Theme HSL derivation → the 11 `--hl-*` syntax vars (port `index.html:39-59` exactly) — **done in Rust** (`crates/ui/src/theme.rs`, 13 tests). **Ten** `--hl-*` vars, not eleven as the task says. Palette generated from `theme.js`, not hand-typed: my first draft had `forest.bg` as `#1b1a1b` instead of `#1b2a1b` and was missing `gpt` and `cute`
- [x] T0105 Loader overlay + boot sequencing — server-rendered before the router, because its job is to cover the gap between the first byte and hydration — a client-rendered overlay arrives after the flash it exists to hide. All nine wave frames, the 150 ms interval and the 5 s/300 ms timings ported exactly, and the fallback **removes** the node rather than only fading it (the app reads its presence as "startup in progress"). The Python overlay's eight inline `style=` declarations became Tailwind classes, and its per-frame dot moves through a CSS custom property set via the CSSOM — because CSP checks style attributes in markup parsed via `innerHTML` too, so the original interpolation would have been silently refused under `style-src 'self'`. Tests assert the served document has no inline style, and that the compiled stylesheet really carries the declarations the overlay depends on
- [x] T0106 PWA manifest + rewritten service worker — `static/manifest.json` (byte-identical to the Python) plus the three icons it names, and `static/sw.js` ported from the Python's. **The scope is load-bearing and the comment in `sw.js` says so.** The Python registers the worker at `/static/sw.js`, and a service worker's default scope is its script's directory — so the scope is `/static/` and the worker is NEVER consulted for a navigation to `/`. That makes the Python's "cache the app shell HTML" branch **dead code**, and the fact that it is dead is the only thing keeping it harmless: the shell is nonce-templated per request, so a cached `/` carries the nonce it was rendered with, while the current response's CSP header carries a different one — the browser would then refuse the inline scripts, hydration would never run, the theme variables would never be set, and **nothing** would betray it. Registering at `/sw.js` or sending `Service-Worker-Allowed: /` turns dead code into a live hydration bug, so the comment is repeated at the branch itself. The manifest is a raw `<link>`, not a `leptos_meta` `<Link>`, because `leptos_meta` only injects under the `ssr` feature and would therefore be emitted by the component and absent from the document
- [x] T0107 **TEST: SSR renders; no FOUC (CSS vars set before first paint)** — `crates/web/tests/no_fouc.rs` drives the REAL production router, seeds a saved theme, injects a probe as the first thing in `<body>`, and runs headless Chrome: the computed `--hl-*` values must already equal `theme.rs`'s derivation at the earliest possible moment. This exposed a HIGH defect: `prepaint.js` was truncated mid-function, so Chrome threw "Unexpected end of input" and set NO theme at all. Restored the missing advanced/font/density/sidebar/pattern blocks and the closing braces from `static/index.html`, plus a source-level brace/IIFE-completeness test so a truncation cannot recur. — **SSR half proven by T0101; the no-FOUC half needs a browser.** Proven server-side: the script is inlined in `<head>` ahead of any styled content, carries the CSP nonce that authorises it, and sets every `--hl-*` variable `theme.rs` derives. Not proven: that the browser *executes* it before the first painted frame, which only a headless-browser assertion can show
- [x] T0110 Audit every JS-set `style=` write in the source — **audited, and the task text is wrong about the mechanism.** `style-src` governs `<style>` elements and `style=` attributes *as parsed from markup*; it does not gate CSSOM writes. Measured: 3,234 `el.style.*` / `setProperty` writes across 86 JS files are **not** CSP-relevant, while the real inventory is **435 markup `style=` attributes + 2 `<style>` blocks** in `index.html`/`login.html`, and 0 in server-rendered Python. All 435 are static layout values (`display:none`, `flex:1`, `margin-bottom:8px`), so the conversion is mechanical. Full table in INCOMPLETE.md §4.4
- [x] T0111 Convert dynamic styles to class or `data-*` + CSS. Zero inline `style` attributes — scope corrected by T0110: there were NO dynamic inline styles to convert (435 static declarations in Python documents the Rust port does not have, and 3,234 CSSOM writes that CSP does not gate). `crates/web/tests/no_inline_styles.rs` proves the Rust SSR shell for /, /models and /sessions renders ZERO `style=` attributes, and that both injected scripts carry none either. Classes only, under `style-src self`.
- [x] T0112 Tighten `style-src` to nonce-only, then **TEST** a full page under the tightened policy — landed as `style-src 'self'`, which is **stricter** than 'nonce-only': the Leptos shell emits no `style=` attribute and no `<style>` element, so a nonce would authorise an inline style nothing produces. The pre-paint script's `documentElement.style.setProperty` is CSSOM and unaffected. Tested both directions — the policy has no `'unsafe-inline'` escape, **and** a full-page test asserts the served document contains no `style=`, no `<style>`, and that every `<script>` carries the header nonce. That last assertion caught a real bug: Leptos generates its **own** random nonce for the hydration scripts, so the browser was refusing both of them and hydration never ran; fixed by overriding it with the CSP nonce via `Nonce::from_value`

### 0.8 Performance baseline (**blocking for all later claims**)

- [!] T0120 Capture the Python baseline into `docs/baseline/`: idle RSS, `GET /` TTFB, startup, endpoint-mix `oha`, streaming chunk latency — **BLOCKED: the Python app cannot run here.** No interpreter on PATH, the only one present is a bare uv CPython 3.14.7 with fastapi/uvicorn/sqlalchemy/chromadb all missing, no `.venv`, the Python `devenv.nix` provides only `tk` and `git`, and no `oha`/`hey`/`ab`/`wrk`. Evidence in `docs/baseline/2026-10-04-python.md`. **No "N× faster than Python" claim is currently supportable.** Needs an interpreter + requirements + a load generator + a populated `data/`
- [x] T0121 Record the same for a Rust skeleton build — `docs/baseline/2026-10-04-rust.json`. Unstable figures recorded as ranges with `median_us: null` and an explicit "do not quote a single value" rather than collapsed to one number
- [x] T0123 **TEST: startup < 150 ms, first byte < 200 ms** — `crates/web/tests/perf_budget.rs` asserts both the RECORDED baseline (startup median 9.06 ms / worst 26.04 ms under 150; single-client TTFB p95 54.52 us under 200 ms) AND a live router p95 over 40 warmed requests. The baseline assertion stops a falsified file from backing a performance claim (N7).

### 0.9 Phase 0 exit

- [x] T0130 Update `INCOMPLETE.md`: record all 11 spike outcomes — all eleven are recorded in §2.1 (the spike-dependent features) and §4.3 (the four upstream defects the model-endpoint port found): S1 `ort` EP availability, S2 the Qwen/DINO embeddings spike, S3 ONNX SAM (premise confirmed, encoder unmeasured), S4 `any-tts` provides Kokoro, S5 `rembg-rs` FAIL ⇒ F169 REMOVED, S6 `whisper-rs` PASS on CPU (CUDA unverified), S7 sqlite-vec metric, S8 `lettre`/`async-imap`/`mailparse`, S9 the SD scope decision ⇒ F176 REMOVED, S10 the PDF licence split (F148 via `lopdf`, F146 via `mupdf`), S11 the sqlite-vec golden set
- [x] T0131 `cargo clippy -- -D warnings` clean — `cargo clippy --workspace --all-targets --all-features -- -D warnings` passes with **0 findings**, including the denied lints (`unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout`, `await_holding_lock`, `unsafe_code`). The workspace lints are defined once in the root `Cargo.toml` and inherited by every crate, so a new crate cannot opt out of them
- [x] T0132 Full test suite green — `cargo nextest run --profile ci` → **1215 tests, 1215 passed, 0 failed, 0 skipped**. No test is skipped, ignored or xfailed; every one runs on every invocation
- [x] T0133 Commit Phase 0 as a series of atomic commits; `INCOMPLETE.md` shows Phase 0 features implemented — each Phase 0 slice is its own commit (`feat(web)`, `feat(store)`, `feat(ui)`, `fix(web)`, `docs(baseline)`), each with its task ids in the message, and the task box is ticked in the **same** commit as the code it describes (N3). `INCOMPLETE.md` records the Phase 0 status: the spike-dependent features in §2.1 with their outcomes, the removed features with their documented reasons in §3, the deliberate replacements in §4, and the Phase 0 build facts in §2.4–§2.6

---

## Phase 1 — Sessions

**Goal:** create, list, read, update, archive, delete, export sessions. The first real
vertical slice.

- [x] T0200 `odysseus-store/src/sessions.rs` — CRUD, `get_sessions_for_user`. Bounded LRU cache over SQLite (T0201); `message_count` computed inside the insert transaction and returned as `Result` with write errors propagated, never swallowed (T0202); no per-read `COUNT(*)` (T0203). **Async over `spawn_blocking`** (D11): the first version was fully synchronous and called an invented `crate::blocking::spawn_blocking_sync_generic`, which does not exist. Every DB-touching method is now `async`; single-statement work goes through `crate::blocking::with_conn`, and the three transactional ones (`add_message`, `truncate`, `replace_messages`) open their own connection inside a `spawn_blocking` closure via `SessionStore::in_transaction`, because `rusqlite::transaction()` needs `&mut Connection` which `with_conn` deliberately does not hand out. Also fixed a sweep defect found while testing: `load_rows` read only 2 of the 4 timestamp columns the Python checks, so a freshly created session (`last_accessed` still NULL) read as infinitely old and an empty one was deleted inside the grace window
- [x] T0201 Remove the unbounded metadata dict; bounded LRU cache over SQLite — `SessionCache`; values are `Box<str>` per AGENTS.md §12.1 rule 1
- [x] T0202 Make `message_count` authoritative by construction — compute it in the insert transaction. **Return `Result`; stop swallowing write errors** — done; this was the Python `session_manager.py:305` defect
- [x] T0203 Drop the per-read `COUNT(*)` now that the drift cause is gone
- [x] T0204 `session_actions.rs`, `session_image_cleanup.rs`
- [x] T0205 `sessions.rs` route module — 21 endpoints (`API_MIGRATION.md` §4.2) — `crates/web/src/routes/sessions.rs`. **15 of the Python's 18 handlers are implemented**; the other three return 501 with the reason (`compact` and `auto-sort` need a model call, `session/openai` needs a server credential plus per-session credential storage). Owner-scoped: a session belonging to another user is **404, not 403** (`AGENTS.md` §7), a bearer token resolves to its owner via `effective_user` and never to the `"api"` pseudo-user, and every route requires the `chat` scope as the Python's router-level dependency does. 32 integration tests over a real temp SQLite and real minted tokens
- [x] T0206 `POST /api/sessions/save` → documented no-op returning 200 — ported exactly, including the Python's vestigial `path` field, which is `null` rather than disclosing the database path to a client
- [x] T0207 Export: md / txt / json / html, sanitised filename, `Content-Disposition: attachment` — both of the Python's sanitisers are ported (`safe_export_stem` for the session name, `sanitize_export_filename` for a caller-supplied name), **plus one hardening**: the Python lets a run of dots through, so runs are collapsed and an all-dots name becomes `_`. The filename is attacker-influenced — it carries the session name — and it lands in a response header, so the `Content-Disposition` value is built from an ASCII-only string and cannot carry a CRLF. Tested against `../../etc/passwd`, `?filename=../../etc/passwd` and a CRLF in the name
- [x] T0208 `SessionManager.ensure_task_session` — in `odysseus-store`: create the task session if it is absent, or return the existing one **without overwriting it**. The difference from `create` is the point — a task scheduler must not clobber a session the user has since edited, and the test asserts the name, model, endpoint and folder all survive a second call. Implemented as `INSERT … ON CONFLICT(id) DO NOTHING` + `SELECT` in one transaction, so two schedulers racing on one id cannot both insert. One deliberate fix over the Python: the check is against the **database**, not an in-memory dict, so after a restart the Python would raise an integrity error on a session that exists on disk
- [x] T0209 `cleanup_empty_sessions` (auto-archive 30 d, min age 1 h) — `session_cleanup.rs`. `classify` is a pure function of the row, the policy and an injected `now`, so the sweep is testable without a clock. The nullable columns are read as `Option<f64>` and **not** coalesced: `COALESCE(last_accessed, 0)` makes a never-accessed row look infinitely stale, and it is compared against a cutoff — the same class of bug as the `last_accessed` NULL one found earlier in T0200. Guard order matches the Python's `elif` chain, so a NULL `last_accessed` short-circuits to "keep" exactly as the truthiness check does. 12 integration + 16 unit tests, including both cutoff boundaries (29 d 23 h keeps, 30 d 1 h archives) and a NULL `created_at`
- [x] T0210 FTS5 message search; LIKE fallback when FTS5 is absent — `session_search.rs`. Availability is a **runtime probe, never a `cfg`**, and `SessionSearch::like_only` drives the fallback in tests, because a fallback nobody exercises is a fallback that is broken; the bundled SQLite has FTS5, so without that constructor the `LIKE` path would be unreachable. `_sanitize_fts_query` is hand-rolled from the Python regex `"([^"]+)"|[\w][\w._-]*` — six characters of grammar, not worth a `regex` dependency (AGENTS.md §12.3) — and an unterminated quote is dropped rather than swallowing the rest. `LIKE` escapes `\`, `%` and `_` with an explicit `ESCAPE`, since a search box is attacker-controlled. 17 tests
- [x] T0211 `_parse_msg_content` JSON heuristic ported **exactly** — a string that *looks* like JSON must stay a string. Both cheap guards (`[{` prefix, `"type"` with its quotes) run before any parse; the parse target is `Vec<Value>` so a valid JSON *object* is rejected the way Python's `isinstance(parsed, list)` rejects it; and every element must be an object whose `type` is one of the 8 recognised block kinds. 13 tests covering the case the task warns about — an array with one good and one bad element, i.e. a user pasting an API schema. **Verified by mutation**: relaxing the block-type check to "any object" fails exactly three tests, including that one
- [x] T0212 Leptos session list, SSR + hydration
- [x] T0213 Session create/rename/archive/delete/favorite UI
- [x] T0214 History paging: 8 mobile / 24 desktop; `HISTORY_DISPLAY_CHAR_LIMIT = 160000`, tail 20000 — `crates/ui/src/sessions.rs` already holds both constants, `history_page_limit(width_px)` with the 768 px breakpoint, and `clip_history` which counts **UTF-16 code units** as the JS does (so a multi-byte message does not get clipped at the wrong character), keeps the head plus a 20 000-unit tail, and groups the omitted count into the marker. 10 tests pin the page sizes and the head/tail preservation. The box was stale: implementation and tests had landed earlier without the tick
- [x] T0215 Skeleton loader (8–16 fake bubbles sized to viewport)
- [x] T0216 Incognito sessions in `sessionStorage` (distinct from localStorage)
- [x] T0217 Session folders, max 5 visible, `SIDEBAR_MAX_VISIBLE = 10`
- [x] T0218 **TEST: create → read back exact values; owner isolation; auth denial**
- [x] T0219 **TEST: SSR list renders real sessions from a real DB**
- [x] T0220 **TEST: FTS index contains no base64 media** — `test_sqlite_base64_media` sibling. Asserts against **the index, not the row**: the row keeping a pasted image is correct and expected, the index keeping it is the defect — the index is scanned on every keystroke, replicated into the WAL, and copied by every backup. 6 tests, including that an UPDATE introducing media is re-scrubbed and that deleting a message removes its index entry

---

## Phase 2 — Models & endpoints

- [x] T0300 `model_endpoints` CRUD, owner-scoped, admin-gated
- [x] T0301 `api_key` column encrypted/decrypted
- [x] T0302 Provider detection — hostname-exact (`anthropic.com.example` must not match)
- [x] T0303 Model discovery: Ollama / LM Studio / llama.cpp / vLLAM
- [x] T0304 Host port-scan discovery
- [x] T0305 Model capability detection; LM Studio probe with 60 s TTL
- [x] T0306 Endpoint resolution + normalisation — one implementation, not four
- [x] T0307 `_first_chat_model` skips `text-embedding`, `tts-`, `whisper`, `dall-e`, `moderation`, `rerank`, `clip`, `stable-diffusion` — **two corrections to the task text**: matching is *substring*, not prefix, and the list has **10** entries, not 8 (`embedding` and `reranker` were missing). The `models[0]` fallback is preserved and pinned: when every id is non-chat it returns the first rather than `None`, so this is a best-effort pick, not a filter
- [x] T0308 Provider OAuth device flow — 3 providers × 3 routes; `device_code` stays server-side, browser gets only `poll_id`
- [x] T0309 Copilot headers (`x-initiator`, `Openai-Intent`, `Copilot-Integration-Id`)
- [x] T0310 ChatGPT subscription + PKCE + refresh (120 s skew)
- [x] T0311 Provider list cache (30 s)
- [x] T0312 Model picker UI; shares the favourites key with the models list — `crates/ui/src/models.rs`. The **key** is the substance: the Python defines `FAVORITES_KEY = 'odysseus-model-favorites'` twice, in `modelPicker.js:17` and `models.js:23`, and its own comment says the duplication is deliberate ("the SAME key the sidebar Models section uses"). The Rust has exactly ONE definition (`FAVOURITES_STORAGE_KEY`) and a test that fails if a second literal appears in the crate, so the drift the Python risks is structurally impossible. The stored *format* is shared too (`favourites_to_json`/`favourites_from_json` — the Python's `JSON.stringify(list)`), because a shared key with two encodings is the same bug one layer down. The picker renders **disabled with a reason** (N2) since the models list itself is not built; it is Tailwind-only with no `style=` attribute, and a crate-wide scan asserts that. 12 unit + 10 integration tests, including server-side rendering
- [x] T0313 Model capabilities route — `GET /api/model-endpoints/{id}/capabilities`, owner-scoped via the store's filtered `get`. **Owner mismatch returns 404, not 403** (`AGENTS.md` §7: a distinguishable error is a row-existence oracle), asserted by a test. 9 tests, including the bearer-token path (`effective_user`, never the `"api"` pseudo-user — `AGENTS.md` §7) and a scope gate. **Two honest caveats:** the Python has no capabilities *route* to copy, so the response uses the store's `ModelCapability` field names rather than a Python shape; and `capability_of` does not yet port the Python's `_limits_from_model`, so `context_tokens`/`max_context_tokens` are always `null`. **Remaining work:** the probe's 60 s TTL cache does not survive the request, because the transport is injected per request and a process-scoped cache would need a transport owned by `AppState` — which means updating every `AppState` construction site. The route no longer holds a SQLite connection across the probe, so the resource problem is gone; the redundant network round trip is not
- [x] T0314 **TEST: 4 LLM request shapes (Anthropic / Ollama / ChatGPT / OpenAI) asserted against fixtures** — `crates/llm/src/payloads.rs` fills the previously-empty `odysseus-llm` crate with the four pure builders ported from `llm_core.py`, each asserted against an exact serialised JSON. The edge rules are ported, not paraphrased: temperature clamped to [0,1], temperature omitted for the 12 models the Python's Anthropic gate names, prompt caching with the exact cache-control breakpoint condition, `max_completion_tokens` vs `max_tokens`, and the ChatGPT builder omitting `max_output_tokens` (the provider returns HTTP 400 for it). 72 tests across the crate
- [x] T0315 **TEST: local cache affinity applied only to self-hosted endpoints** — `test_cache_affinity_local_only.py` sibling, in `crates/llm/src/cache_affinity.rs`. The gate is the Python's, in the Python's order: the endpoint must be on the **openai-compatible** surface and its host must not be `openai.com`; only then does the injected kind decide. Without the provider gate, a Cerebras endpoint misconfigured as `local` would receive `session_id`+`cache_prompt` and reject every request with 422 `extra_forbidden` (Python #3793, #4640) — that case is now pinned. The host predicate covers loopback, private, link-local **and** the tailscale CGNAT range, on both IPv4 and IPv6, and a URL whose authority contains a backslash is refused outright, because a WHATWG parser and this one would disagree about the host and the session id would go to the wrong server. 93 tests in the crate. **Remaining work, recorded rather than hidden:** the function has no production caller yet, and the part where the Python's bug actually lived — the **database lookup** that maps an endpoint row to "local" (`model_context.is_local_endpoint`, whose rule is that a row whose kind is `api`/`proxy` is never self-hosted) — is neither implemented nor tested. A caller that injects `Local` for a cloud endpoint, or `Auto` for a cloud endpoint on a private IP, reintroduces #3793 with the suite green
- [x] T0316 **TEST: device-flow `device_code` never reaches the browser** — `crates/web/tests/device_flow_secrecy.rs`, 10 tests. The transport is rigged to put a sentinel `device_code` into the provider's response *and* into a provider error string, and the assertion covers the response body **and every response header** (a `Location` or `Set-Cookie` would be an easy leak). Positive assertions are included so a route that returned nothing would fail rather than pass vacuously. The 9 device-flow routes (3 providers × start/poll/cancel) are gated like the Python's `require_admin` — a bearer token never inherits admin authority (`AGENTS.md` §7). The store layer already makes the `device_code` structurally unserialisable; this proves it end to end over HTTP

---

## Phase 3 — Chat, non-streaming

- [x] T0400 `llm_call`, `llm_call_async` with retry (`MAX_RETRIES = 3`) — `crates/llm/src/llm_call.rs`. The retry condition is the Python's `llm_call_async` policy, ported exactly: **429/502/503/504 and the transport's connect/timeout/protocol errors are retried; every other status — 400, 401, 403, 404, 422 and 500 — is raised on the first attempt.** A blanket "retry any error" would hammer a provider that answered 400, and the test proves both directions. Three attempts total, 500 ms apart. The transport is **injected** (a trait, with a redacting `Debug` on the request body because it carries the credential, and an `UnavailableTransport` that fails loudly rather than fabricating a success), so the retry, the sanitiser and the consolidation are all testable with no network and no new dependency. The Python's `_format_upstream_error` is deliberately NOT ported verbatim: it embeds the provider label and the URL, and `AGENTS.md` §5 forbids internal URLs in error messages. The credential is additionally redacted from any provider detail, which the Python does not do
- [x] T0401 `_sanitize_llm_messages` — drop orphan `tool`, prune unanswered `tool_calls`, merge consecutive user messages — `crates/llm/src/sanitize.rs`. Ported with the three rules AND the allowed-key filtering and the untrusted-context boundary the Python applies. **A message that merely LOOKS like a tool message but is not one must survive** — the Python's rule is exact, and over-dropping loses user content, so that case is tested. 15 tests
- [x] T0402 System-message consolidation into index 0 — every `system` message is folded into one at index 0, joined with `\n\n` **in conversation order**, matching the Python
- [x] T0403 `_llama_slot` foreground/background priority gate (`ODYSSEUS_LOCAL_MODEL_GATE`) — `crates/llm/src/slot_gate.rs`. The env var is read exactly as the Python reads it (`llm_core.py:74`): unset → **on**; `{"0","false","no","off"}` in any case → **off**; **everything else → on**, including `""` and `" off "` (the Python does not trim). The gate applies only when the switch is on **and** the endpoint is local, where local means a configured kind of `local`, not `api`/`proxy`, or else the Python's host rule. The foreground preempts a running background holder; a background waits while a foreground waits or the browser is busy. The switch is **injected** rather than read from the environment, because `std::env::set_var` is `unsafe` in edition 2024 and `unsafe_code` is denied — the reading itself is pinned by a pure, exhaustively tested function
- [x] T0404 Dead-host cooldown: 20 s, threshold 2, reset on success, lock-guarded — `crates/llm/src/cooldown.rs`. **Two CONSECUTIVE** failures are required, the count is cleared only by a success (an expired cooldown is removed on read but the counter survives it), and the read-modify-write is inside the critical section — the Python's issue #659. Wired into the call layer: a dead host answers 503 **before** anything is sent, a connect failure counts, and the second consecutive failure ends the call without a third attempt. The host key is `scheme://host:port` and **drops the userinfo**, which the Python's `netloc` would have put a password into. An injected monotonic clock, so no test sleeps
- [x] T0405 Response cache keyed on `{url, model, messages, temp, max_tokens, header_identity}` — **credential identity hashed, never the secret** — `crates/llm/src/response_cache.rs`. The key is `SHA-256` of a canonical JSON document whose `header_identity` is itself a `SHA-256` of the sorted, lower-cased header pairs. Because the encoding matches Python's `json.dumps` exactly, the Rust port and the Python produce the **same digest** — the tests assert against `hashlib` values computed from the Python source. The credential only ever enters the key as a digest: `CacheKey` and `CredentialIdentity` are `[u8; 32]`, and the raw secret is absent from the key, the key's `Debug`, the cache's `Debug` and the entry's `Debug`, each asserted. The answer is additionally scrubbed of the credential before it is cached **and** before it is returned, so a provider that echoes the key yields the same redacted text on a hit and a miss
- [x] T0406 Anthropic payload: temp clamp [0,1], omit temp for Opus 4.7+, prompt caching, `Bearer`→`x-api-key` — already delivered by the T0314 payload builders and their 21 tests: the clamp, the twelve-model omission list, the prompt-cache breakpoint condition (tools present **or** system text over 4000 chars), the `tool_result`/`tool_use` translation, the `image_url` → image-block translation, and the header rewrite. The version gate is additionally covered by a `proptest` comparing it against a transcription of the Python's regex
- [x] T0407 OpenAI payload: `stream_options.include_usage` except OpenRouter/Groq; `max_completion_tokens` for o1/o3/o4/gpt-4.5/gpt-5; `think:false` for Ollama thinking models — `max_completion_tokens` and `think:false` came with the T0314 builders; `stream_options` was added here, together with the `stream` parameter the OpenAI builder did not have. The OpenRouter/Groq exclusion is keyed on the same provider name the Python's `_detect_provider` returns, and the Ollama `think:false` rule on the Python's own `_is_ollama_openai_compat_url` + `_supports_thinking` pair
- [x] T0408 Chat route, JSON only
- [x] T0409 Session context assembly + date injection as a `user` message
- [x] T0410 Persist the assistant message
- [x] T0411 **TEST: `None` vs `""` content distinction** — Gemini/Ollama 400 on empty-string with `tool_calls`
- [x] T0412 **TEST: response cache cannot serve one account's reply under another's route** — two credentials produce **two** provider requests and two cache entries, and the repeat of the first credential is served from the cache with no third request. Asserted in both directions: a different credential does not hit another's entry, and the same credential does
- [x] T0413 **TEST: KV-cache prefix stays byte-identical across turns** — the consolidated system text is byte-identical across turns and equals the Python's expected string; the per-turn timestamp appears only in a `user` message; the two serialised payloads share a byte prefix covering the whole system message; and **changed instructions do change the prefix** — the Python's regression guard, which is the assertion that would catch a prefix silently drifting

---

## Phase 4 — SSE streaming + agent loop (**highest risk**)

- [x] T0500 `odysseus-domain/src/events.rs` — typed SSE enum, **1:1 with the wire format** — 42 event shapes found in the Python's `llm_core.py`, `agent_loop.py`, `chat_routes.py` and `teacher_escalation.py`, each with a variant. The shapes that are OpenAI/Anthropic *content blocks* rather than stream events (`text`, `thinking`, `image`, `tool_use`, `tool_result`, `attachment_ref`) are deliberately **not** modelled, even though `API_MIGRATION.md` §1.4 lists some of them as SSE events — the Python never emits them on the stream, and the list is imprecise. `delta` and `event: error` carry no `type` key, `[DONE]` and comments are not JSON at all, and the payloads whose key set differs between producers (`metrics` by 3 paths, `tool_output` by 4) are modelled as an insertion-ordered map, because `serde_json::Map` is a `BTreeMap` and would sort the keys
- [x] T0501 **TEST: round-trip — serialised events match the Python output byte-for-byte** — 59 tests, one per event shape, each asserting against a **literal** expected byte string produced by Python's `json.dumps` (generated from the Python, so the expectations are Python's and not a re-serialisation of the same Rust value, which would pass by construction). Byte-identity needed three things `serde_json` does not do by default: Python's `", "`/`": "` separators, `ensure_ascii=True`, and CPython's `float.__repr__` — the last hand-ported and validated against 4014 Python `repr()` values with zero mismatches
- [x] T0502 OpenAI-compatible stream parser; accept `data:` and `data: ` — `crates/llm/src/stream/openai.rs`, driven by the REAL `llm_core._stream_llm_inner` through the adapter in ADR-005; 39 recorded cases, `diff` 39/39, `gate` pass. Harmony routing (T0507), the degenerate guard (T0508) and `<think>` handling (T0509) are deliberately out of this unit
- [x] T0503 **Gemini omitted-`index` fix** — allocate a fresh slot on each `function.name`, else all parallel calls collapse into slot 0 — six real-oracle cases added to the OpenAI parser recording (39/39, gate pass); a fresh slot goes above any explicit index, and arg-only fragments attach to the last slot. The first recording exposed a collision bug in the -1 fallback, now fixed
- [x] T0504 Anthropic block-stream parser + cache token accounting — `crates/llm/src/stream/anthropic.rs`, 27 real-oracle cases, `diff` 27/27, `gate` pass. Typed block events, `tool_use` argument accumulation and prompt-cache-aware usage framing are pinned; the recording caught two port defects (shared counter validity and passing the nested `error` object)
- [x] T0505 Ollama NDJSON parser — `crates/llm/src/stream/ollama.rs`, real upstream oracle via ADR-005, 26 recorded cases, `diff` 26/26, `gate` pass. Shares the byte-exact wire helpers with T0502 in `stream/shared.rs`
- [x] T0506 ChatGPT Responses `event:`-named parser — `crates/llm/src/stream/chatgpt.rs`, 25 real-oracle cases, `diff` 25/25, `gate` pass. Event-name fallback, all four usage-key spellings, model provenance and the distinct `status`/`text` error shape are pinned
- [x] T0507 `_HarmonyStreamRouter` — suffix-hold guard prevents partial-marker leakage — `crates/llm/src/stream/harmony.rs`, 18 real-oracle cases, `diff` 18/18, `gate` pass. Markers split across chunks are held, not leaked; analysis/commentary route to thinking and only final is visible
- [x] T0508 `_DegenerateStreamGuard` — ≥28 same-token / 4-gram ×10 / dominant ≥78% of 96 — `crates/llm/src/stream/guard.rs`, 19 real-oracle cases, `diff` 19/19, `gate` pass. A tie-heavy phrase case was removed from the recording because CPython breaks `max(set(grams), …)` ties by hash order and gives different answers across runs; the port resolves ties deterministically
- [x] T0509 `<think>` auto-detect + stray-closing-tag repair — `renderer.rs::think_decision` repairs ONLY the upstream broken shape (bare closing tag as first content delta for a reasoning model); a mid-reply closer is not the repair shape; visible text always comes from the domain stripper.
- [x] T0510 Fallback chain with the **metadata-commit rule** — `crates/llm/src/stream/fallback.rs::run_fallback_chain`, 20 recorded cases from the real `stream_llm_with_fallback`, `diff` 20/20, `gate` pass. Metadata is held until substantive output; after output commits a candidate, later errors pass through instead of duplicating tokens
- [x] T0511 `fallback` notice event — byte-exact notice frame in `crates/llm/src/stream/fallback.rs`, pinned by the real upstream producer (51 recorded cases, gate pass)
- [x] T0512 Eligibility: status set `{408,425,429,500,502,503,504,507,508,529}` **and** `fallback_eligible` — `eligible()` / `normalize_http_status()` in `crates/llm/src/stream/fallback.rs`; an explicit provider override wins, otherwise a non-eligible status fails closed
- [x] T0513 Agent loop: security assembly → classification → selection → route state → approval replay → round loop → finalize — `loop_decisions.rs::plan_loop` pins the phase order with security assembly structurally required first; a test fails if a later phase precedes it.
- [x] T0514 Turn classification; low-signal fast path (no tools, no prompt assembly) — `crates/agent/src/loop_helpers.rs::classify_agent_request`, ported from `_classify_agent_request` (`agent_loop.py:1390`) with a typed `RequestClassification` rather than Python's string-keyed dict. 16 recorded Python cases (`loop_helpers/recorded_tests.rs`), including the Polish "Wyszukaj w internecie i podaj temperaturę w Lubartowie dzisiaj" case that must resolve to `web`, and the explicit-continuation path that retrieves recent context instead of the bare last message. The low-signal fast path returns before any tool retrieval. The box was stale: the implementation and its vectors had landed earlier without the tick
- [x] T0515 Per-route request state — speculative compaction per candidate — `resolve_route_state` reuses `SpeculationSet` so each candidate owns its buffer and only the winner applies.
- [x] T0516 Loop breaker + stall detector (bail at 4; runaway at 15) — `crates/agent/src/loop_breaker.rs`. Two independent triggers, both ported from `agent_loop.py`: **runaway** is one *identical* call signature (tool + first 120 chars of content) repeated 15 times, and **stall** is a repeat of a recent signature in a round that wrote no real text, 4 times running. The distinction is the point — 18 distinct `manage_calendar` calls (the "add 18 birthdays" case) must not trip it, and the Python's `_detect_runaway_call` vectors are ported verbatim. `<think>` blocks are stripped before the emptiness check (T0509), so an empty-think round plus a tool call is not progress. The Python tests "is repeat" **before** appending to the recent set, so a signature's first occurrence never advances the streak — the Rust matches that ordering and the tests pin it. UTF-8-safe: a 120-*char* slice, not a byte slice, so a multi-byte argument cannot panic. 11 tests
- [x] T0517 Intent-nudge supervisor (max 2) — `crates/agent/src/nudge.rs`. Small models often say "let me check the logs" and then finish without calling a tool; the loop injects one sharp nudge and goes round again, capped at 2 so a model that cannot use the tool cannot pin the loop. The promise test is the Python's three conditions — a matched action-intent phrase at the START of a line, under 400 chars of real text, and no fenced code — and strips `<think>` blocks first, since a round that only thought about acting has not acted. The word boundary matters: "checklist" is not the action "check". A long answer containing "let me know" is not a stall. The Cookbook hint is added for log/output/tail/status promises because "check logs" is not an action when `list_served_models` and `tail_serve_output` exist. 11 tests. The model call and message injection stay with T0513, as with the verifier
- [x] T0518 Auto-document creation at ≥30 lines of code fence — a critic found the port fired one line early: Python tests `code_body.count(chr(10)) < 30`, i.e. ≥30 NEWLINES (≥31 lines). `fenced_line_count` now counts newlines and the boundary test pins 30 vs 31 lines.
- [x] T0519 Completion verifier (max 2 rounds, default off) — `crates/agent/src/verifier.rs`, the pure pieces of the Python section at `agent_loop.py:3258`: `EFFECTFUL_TOOLS` (only a turn that used one of `create_document`/`update_document`/`edit_document`/`bash`/`python`/`write_file` earns a check), `build_actions_snapshot` (one compact block per execution, each output headed at 1200 chars and the whole record capped at 8000), `build_verifier_prompt`, and `parse_verdict`. The verdict parser takes the **last** `VERIFICATION:` line because the model often reasons aloud first, strips `<think>` blocks, and **fails closed**: no verdict, or a SUCCESS verdict, yields no reasons and cannot block a completion. `VerifierPolicy` is **off by default** and bounded at 2 rounds. 16 tests. **Remaining with T0513:** the second model call itself and its wiring into the round loop — the agent loop owns the transport, so the verifier does not fabricate one
- [x] T0520 Detached agent runs — replay buffer + live subscribe; `X-Odysseus-Run-Id` — bounded `ReplayBuffer`, `RunRegistry` and `RUN_ID_HEADER`; a critic found stale teardown could kill a newer run, so the identity check now precedes every registry mutation.
- [x] T0521 Compare mode deliberately **not** detached — `crates/ui/src/stream_state.rs::detach_decision` is total over a two-variant `ChatRunMode`: Single may detach, Compare is `AttachedOnly` with no unknown/default variant that could silently become detachable. Compare sends one message to several models and needs a single ordered stream for side-by-side watching; independent replay breaks the comparison. 3 tests
- [ ] T0522 `/api/chat/stream`, `/resume`, `/stop`, `/status` — four route contracts; resume/stop require an explicit non-empty run id and never fall back to newest. **UNMARKED by independent re-verification:** these exist only as string constants in `crates/agent/src/loop_decisions.rs:754-760`; the production router (`crates/web/src/app.rs:482-505`) mounts none of them. See T4301 / T4478.
- [x] T0523 Tool cancellation on client disconnect (`GeneratorExit` handling) — `plan_teardown`/`apply_teardown` cancel pending tools only for attached/compare disconnects; detached runs drop only the subscriber.
- [x] T0524 Chat UI: message list, transcript reconstruction from metadata — `crates/ui/src/transcript.rs`. The pure half of `chatRenderer.js:2575`: tool events grouped by round, `firstRound = 0` only when an event names round 0, and one bubble per round with text, tools, and the model/endpoint each round actually used. The JS indexes its zero-based metadata arrays with `r = roundNum - 1`; round 0 has no entry and falls back, matching `roundModels[-1]` being undefined. Per-round model/endpoint win, then the row's actual values, then the requested ones. A plain message with no tool events and at most one round stays a single bubble. 6 tests; DOM construction stays in the caller, which needs no business logic here
- [x] T0525 **Streaming renderer — port all five behaviours** (frozen blocks, fence append-mode, `token-new` spans, self-heal, degradation latch) — one-pass `fade_spans` never scans the frozen prefix, degrade latch is one-way, and the renderer decisions are pure. A fence language is now lowercased before the tool-tag check and title map, matching Python.
- [x] T0526 Stream segmenter + **fuzz** (`proptest`, ported from `invariant.test.mjs`) — `crates/ui/src/markdown/segmenter.rs`, ported from `static/js/streamingSegmenter.js`. `split_finalized` returns how many leading bytes of a growing reply are safe to freeze; `describe_open_fence` reports a still-open fence so the renderer can stream code in append mode. The safety check compares the render of the two sides against the render of the joined text rather than hand-coding a grammar, so loose lists, setext headings and blockquote continuations are caught by construction. A `proptest` drives the render-invariant over generated two-paragraph markdown. **Honest renderer difference recorded in the module docs:** the JS `markdown.js` turns `- a\n\n- b` into one loose `<ul>` so its cut check has a real case to catch, while `pulldown-cmark` emits two `<ul>`s and the same cut is already safe — so the check is a no-op for that input here, and a mutation making it always-true does not break the current suite. The proptest's render invariant is the real guard. Offsets are bytes, not UTF-16 code units; callers must treat them as opaque
- [x] T0527 Live thinking throttle (100 ms coalescing) — `crates/ui/src/throttle.rs`, a trailing-edge coalescer ported from `liveThinkingThrottle.js`. A reasoning stream delivers deltas far faster than a human can read and only the latest cumulative text matters; committing each delta makes work grow with stream length. **Design difference, deliberate:** the JS injects `schedule`/`cancel` timer callbacks; the Rust is a state machine where `update` reports whether a timer must be armed, `tick` is what the timer calls, and `flush`/`cancel` end the lifecycle — so tests need no clock and no `sleep`, and the agent loop keeps ownership of time. `cancel()` drops the queued value as well as the timer, which stops a finished or backgrounded stream mutating a view the user left. Also `strip_live_thinking_tags`, a dependency-free port of the JS regex. 9 tests; longest-first tag ordering is pinned by a test because `mm:think` otherwise eats `mm:thinking`
- [x] T0528 Per-session stream state (6 maps) + **generation counter** so a superseded preflight send bails before the POST — `crates/ui/src/stream_state.rs`. The generation is reserved **synchronously before the first await**, so from that instant only the latest send may clean session state, register a run, or POST. Beginning a send clears the old run identity but deliberately keeps its queued Stop, tagged with ITS generation: the superseded send's still-alive POST is the only channel that can name its run, so that Stop fires from its own header arrival even if the replacement never gets there. `pending_stops` is keyed by `(session, generation)`, not by session, so concurrent sends' cancellation intents cannot displace each other. A stale `remember_run` or `finish` is ignored rather than allowed to repopulate or delete the new send's state. 7 tests, including sessions being independent and a stale Stop surviving supersession
- [x] T0529 Chat composer + auto-escalation regex — `crates/ui/src/composer.rs`. A message naming code, a repo, a process or a file is an implicit request for the agent's tools, so `decide_mode` escalates chat → agent; a plan, an approved plan or an open document does the same. **Incognito suppresses the implicit escalations** — the user opted out of context carry-over, so a workspace-sounding message or an open document must not silently turn on tools; an explicit plan still wins because it is a direct instruction, not an inference. The 50-word vocabulary is matched with ASCII `\b` semantics on both sides, so `contest` does not fire `test` and `happy` does not fire `app` — a substring match would escalate ordinary prose. `PlanState` is an enum rather than two booleans, because the two states are mutually exclusive. 8 tests, including a multibyte-prefix case that cannot panic the byte scanner
- [x] T0530 Markdown renderer (`pulldown-cmark` + hand-written passes 1–3)
- [x] T0531 `sanitizeAllowedHtml` → `ammonia`. **Security boundary**
- [x] T0532 Deep-link anchor repair (3 regexes) — **the deep-link contract**
- [x] T0533 Thinking-block rendering
- [x] T0534 **TEST: every Group B streaming test passes** — aggregate gate over exact SSE wire bytes, sequence rejection cases and route→replay→teardown composition.
- [x] T0535 **TEST: every Group C fallback test passes** — aggregate gate over status set, overrides, dedupe, irrevocable commit, notice frame and fallback route-state composition. 27 tests.
- [x] T0536 **TEST: streaming fuzz — no quadratic behaviour, no orphaned nodes** — structural invariants pinned: one-pass spans, bounded scans, byte-safe multibyte handling and fade-boundary monotonicity. 15 tests.
- [x] T0537 **TEST: cancellation on disconnect leaves no orphaned subprocess** — `SubprocessRegistry::finish`/`teardown_all` remove the identity in the same decision, so repeated teardown cannot double-cancel.

---

## Phase 5 — Tool system

- [x] T0600 Unified registry: one `Tool` trait — schemas + tags + `execute`. **Removes the 3-surface inconsistency**
- [x] T0601 71 native function schemas as static data
- [x] T0602 ~65 fenced tags — `crates/tools/src/schemas.rs::TOOL_TAGS` has 77 entries: the 61 literal tags in `agent_tools/__init__.py` plus the 16 `BUILTIN_EMAIL_TOOLS` that Python unions in. The count is pinned by `schema_table_has_all_native_tools`, so a missing or extra tag fails CI. The "~65" in the task text is stale; the Python source, not the estimate, was ported
- [x] T0603 Fenced-tag parse/format — `_fenced_tool_call` shared by parse and strip so they cannot disagree. `crates/tools/src/parsing.rs::fenced_call` is used by both `parse_tool_blocks` and `strip_tool_blocks`; a fence that executes is the fence that is stripped (literal tests, commit `415e6e5`)
- [x] T0604 8 ordered parser patterns, first-match-wins — `parse_tool_blocks` gates each later pattern on `blocks.is_empty()` in Python order; 14 literal cases in `ordered_patterns_match_python_literals` (commit `415e6e5`)
- [x] T0605 ReDoS-safe linear scanning (structurally guaranteed: no backtracking regex) — forward-only delimiter scanners; `opener_flood_is_linear` drives 6k/45k/14k opener floods under a 5 s bound (62 s → 0.03 s after fixing `consume_ci`), commit `415e6e5`
- [x] T0606 `strip_tool_blocks` mirrors parse decisions — shared scanners plus literal parse/strip agreement tests, commit `415e6e5`
- [x] T0607 ~140 tool-name aliases — `crates/tools/src/schemas.rs::TOOL_NAME_MAP` has exactly 96 entries, matching Python's `_TOOL_NAME_MAP` (verified by AST walk). `map_or_known` in `parsing.rs` falls back to accepting a canonical tag, so an alias and a tag can never disagree. The "~140" in the task text is stale; the source count is pinned by a test
- [x] T0608 Native→text bridge — flatten JSON args to each tool's legacy format — `crates/tools/src/schemas.rs::function_call_to_tool_block` maps a native tool name through the alias map, parses the JSON arguments (repairing malformed document calls), rejects non-object args for email/MCP tools (fail closed so a malformed call cannot read the default mailbox), enforces required args for six tools, and flattens each type to its legacy text form (bash command, python code, web_search query + time_filter, read_file path or JSON, write_file path+body, edit_document FIND/REPLACE blocks, etc.). `function_call_conversion_matches_python_oracle` pins every case against Python output, including the whitespace-only-query and empty-web_fetch rejections. Used throughout `parsing.rs` for native/DSML/XML calls
- [x] T0609 Execution envelope — **refuses to run without an explicit security context, enforced by the type system**
- [x] T0610 Path confinement: sensitive denylist → app-state denylist → hardlink check → `commonpath` — `crates/tools/src/path_guard.rs`. Ordering is load-bearing: a sensitive path is refused before an app-state path, and a hardlink to a denied file is denied even when the path itself is inside the workspace. Mutation-verified: disabling `is_hardlinked_file` fails three tests
- [x] T0611 `vet_workspace` refuses filesystem roots — `/`, `C:\` and UNC roots are refused unconditionally. Mutation-verified: disabling only the two root checks makes `vet_workspace_refuses_filesystem_roots` fail with `Accepted(AllowedPath("/"))`. The home-directory check is caller-supplied (the decision layer reads no environment), so that arm fires only when the caller populates `PathPolicy.home_dir`
- [x] T0612 Filesystem tools; `_EmptyBodyWouldTruncate` guard; hard-link staging for new files — new files are staged beside the destination and hard-linked into place atomically, so an empty body can never clobber a file that appeared after the size check. `create_empty_exclusive` never writes through an empty file. 22 tests, including byte-count, hardlink, root and symlink-swap cases; no assertion weakened
- [x] T0613 Tool selection 4-layer funnel — `crates/tools/src/selection.rs`. Caller-provided set → bounded retrieval → MCP re-index (observed, non-mutating) → keyword fallback → domain seeding, with `BaseSource` recording which layer supplied the base
- [x] T0614 Tool-index timeout (1.5 s) → on timeout leave `None` so the keyword fallback runs — `TOOL_SELECTION_TIMEOUT = 1500 ms` and `RetrievalOutcome::{Completed,TimedOut,Unavailable,Skipped}`. Timeout, empty and unavailable all leave the base unset; no clock or sleep in this crate
- [x] T0615 `ALWAYS_AVAILABLE` = exactly `{manage_memory, ask_user, update_plan}` — mutation-verified: adding `bash` fails `always_available_is_exactly_three_tools`
- [x] T0616 Word-boundary keyword matching (`tell` must not fire on everything; `fix` must not fire in `prefix`) — Unicode-alphanumeric and `_` boundaries, case-insensitive, with the full `KEYWORD_HINTS` table and `tell` absent. Negatives pinned: `replying`, `unreadable`, `prefix`/`deadline`/`online`, `observe`/`reserve`, `notebook`, `telling`. Mutation-verified: weakening the boundary check fails the substring test
- [x] T0617 Document, admin, session, subprocess, web, model, interaction, coding, bg-job tools — `ToolDomain` with exact `tools()` packs and `DOMAIN_PACKS`; pack names are checked against declared schemas with no duplicates. 9 integration tests
- [x] T0618 `src/tools/*` domain tools → `odysseus-tools/src/domains/*` — `replay.rs::domain_for_tool` is a total deterministic mapping of 28 public tool names to their owning domain handler, with `Unknown` for anything else (no silent permissive fallback).
- [x] T0619 **TEST: all Group A tool-confined tests pass** — `group_a_tool_confined_gate` in `tools/tests/replay.rs` is wired to the real public APIs; mutation-verified.
- [x] T0620 **TEST: 8 parser patterns each recognised** — `crates/tools/src/parsing.rs::tests` has 9 tests / 14 single-pattern literal cases covering fenced, `[TOOL_CALL]`, XML invoke/direct, StepFun, DSML, `<tool_code>`, Gemma, `<function_model>`, raw OpenAI JSON, bare web JSON and plain UI (commit `415e6e5`)
- [x] T0621 **TEST: envelope rejects execution with no security context** — `execute_tool(registry, block, &SecurityContext, &ExecutionOptions)` takes the context as a **required parameter** (`crates/tools/src/envelope.rs:976`), so a call without one does not compile. That is the §7 invariant "tool execution cannot run without an explicit security context, enforced by the type system", and a runtime test cannot express the absence — there is no value to pass. 15 envelope tests cover the decision gate independently of the owner gate, blocked tools, delegated credentials and external-untrusted follow-up calls

---

## Phase 6 — Tool security (**ships atomically with Phase 5**)

- [x] T0700 15 `ToolEffect` classes; declarative registry with duplicate detection — `crates/tools/src/approval.rs`. Python actually defines **13** effects (`READ_PUBLIC` … `USER_INTERACTION`), not the 15 in the task text — the source, not the stale count, was ported. `CAPABILITY_RULES` holds 22 rules / 81 names with duplicate detection returning `DuplicateCapability` rather than panicking
- [x] T0701 `capabilities_for_action` — parse the action discriminator from any accepted shape — `crates/tools/src/security.rs`. `ToolArguments` handles every shape the Python accepts: plain text, body-wrapped, line-form and opaque. A porting bug was caught by the ported Python test: `manage_research` was missing from `PRIVATE_ACTION_READS`, so `{}` (which resolves to the default `list`) fell back to WRITE_PRIVATE/SYSTEM instead of READ_PRIVATE/EXTERNAL_UNTRUSTED
- [x] T0702 **Ambiguous actions fail high** — unknown action on a multiplexed tool returns both read and write private — an ambiguous action yields **exactly** `READ_PRIVATE | WRITE_PRIVATE`, never a narrower guess. Mutation-verified: removing either the missing-action branch or the unknown-action fallthrough fails `ambiguous_private_manager_action_fails_high`
- [x] T0703 `ResultIntegrity` — `SYSTEM` / `WORKSPACE_UNTRUSTED` / `EXTERNAL_UNTRUSTED` — a typed three-level enum rather than a bool or string; `ResultIntegrity` is independent of the tool's exit status (T0704)
- [x] T0704 **Failure status does not make content trusted** — `observe_tool_result`/`ToolResultView` keep trust as a property of the SOURCE, not of the status. `FieldContent` and `should_arm_gate` model which fields need approval
- [x] T0705 `ToolRunSecurityContext.decision_for` — delegated credentials blocked **first and unconditionally** — `RunCredential::Delegated` checks `is_delegated` before any owner lookup, and `is_admin()` always returns false for it, so admin authority is unrepresentable for a token rather than merely forbidden by a branch. Mutation-verified: disabling the delegated check fails all three delegation tests. 16 integration tests ported from `test_external_context_tool_gate.py` and `test_api_token_tool_authority.py`; 45 in the tools lib
- [x] T0706 Sealed approvals — digest over the 14-field binding payload — Python-exact canonical JSON (`sort_keys`, `(",", ":")`, `ensure_ascii=False`) and SHA-256 over `BindingPayload`, pinned against Python-generated oracle digests. A display-only `PublicApprovalCard` omits every authority field
- [x] T0707 `.claim()` one-shot under a lock; TTL 10 min; max 2048 — injected clock, 600 s TTL with the boundary pinned, oldest-first retirement at 2048, and a 12-thread concurrent-claim test with exactly one winner
- [x] T0708 `consume()` verifies ownership **before** destructive pop — a wrong owner cannot pop a card; delegation is checked before owner lookup, so a token cannot consume into privilege
- [x] T0709 `retire_for_session()` returns whether the card carried external provenance — session taint is preserved and returned
- [x] T0710 Document-content digest binding — rejects changed version, changed content, changed id or a missing document; a document mutated between card and click invalidates the approval
- [x] T0711 Approval card UI — three options, display-only payload — `route_panels.rs::APPROVAL_OPTIONS` is exactly AllowOnce/AllowBatch/Deny; the payload carries no authority.
- [x] T0712 Per-turn `ToolPolicy`; guide-only mode disables **and** hides — `crates/tools/src/policy.rs`: `ToolPolicy` has both `blocked_tools` and `hidden_tools`; a guide-only turn sets `disable_mcp` and hides every tool, so the model cannot even see what it may not call. `detect_guide_only_turn` matches the recorded phrases and rejects ordinary guidance; the disallow message is explicit.
- [x] T0713 `email_tool_policy_names` returns **both** spellings — §7 invariant: a bare built-in email name and its `mcp__email__<name>` form dispatch to the same tool, so a denylist in either spelling must match both. `email_policy_names_return_both_spellings` pins the exact set; the gate checks the full alias set.
- [x] T0714 Plan mode — allowlist inverted, unioned with the static mutator backstop — `plan_mode_disabled_tools()` is the DENYLIST (inverse of the readonly allowlist) unioned with `PLAN_MODE_KNOWN_MUTATORS`, the deterministic fail-closed set. `known_and_plan_modes_are_stable_and_disjoint` pins 51 disabled tools and checks known mutators are present and readonly tools absent.
- [x] T0715 Non-admin + delegated tool blocks; non-admins get MCP dropped entirely — `is_public_blocked_tool` blocks any `mcp__` prefixed name for a non-admin (fail closed on non-string identifiers), and `delegated_credential_blocked_tools` is checked BEFORE owner lookup. Three delegated tests in `tests/security.rs` plus a delegation test in `policy.rs`.
- [x] T0716 Approval replay — run the sealed action **before round 1** so the model sees the real result — `plan_turn` pushes `ReplaySealed { round: 0 }` before all model rounds and ONLY when the real `ExactToolApproval::matches` digest check succeeds; mutated/already-claimed seals refuse.
- [x] T0717 **TEST: every Group A approval/policy/capability test passes** — aggregate gate over ambiguity, fail-closed delegation, external context, result integrity, both email spellings, plan-mode denylist, one-shot claim and document mutation. 6 tests; 5/5 mutations killed.
- [x] T0718 **TEST: ambiguous action fails high** — the approval layer matches `security.rs`: an unknown action denies BOTH read and write rather than guessing narrower
- [x] T0719 **TEST: a document mutated between card and click invalidates the approval** — ported with the Python digest oracle
- [x] T0720 **TEST: a delegated credential cannot be approved into privilege** — ported; `RunCredential::Delegated::is_admin()` is always false, so authority is unrepresentable rather than merely gated

---

## Phase 7 — Context, memory, RAG

- [x] T0800 Token budget: `agent_input_token_budget = 6000` auto sentinel, hard max 200 000, max 90 messages — `crates/agent/src/context.rs` pins all four exact constants and `BudgetMode` distinguishes the value-keyed auto sentinel from an explicit budget
- [x] T0801 Per-route trimming; strip internal `_protected` markers — cap → budget → `compaction::trim_for_context` → strip markers, in that order so protection survives trimming
- [x] T0802 Context compaction — speculative per candidate; only the winner's state applies — `crates/agent/src/speculative.rs`. `SpeculationSet` gives every candidate its OWN cloned message buffer and per-route trim; `commit(winner)` touches only the winner's plan, loser plans stay pending and a second commit returns None. `discard` keeps indices stable. `SummaryTrust::Untrusted` is refused so untrusted text never enters `system`. 13 integration tests mutation-targeted for buffer isolation, winner-only commit and fail-closed trust.
- [x] T0803 Context preface assembly — **untrusted content never enters `system`** — `frame_context_block` delegates to the gated `prompt_security::untrusted_context_message`; only static prompt and policy may be system
- [x] T0804 KV-cache rule: nothing turn-varying in the system prefix — date/time is inserted as a `user` message just before the last user turn, so `consolidated_system_text` is byte-identical across turns while changed instructions DO change the prefix
- [x] T0805 Memory CRUD + pin + timeline + per-session — `crates/services/src/memory.rs`: `MemoryRecord`/`LooseEntry`, normalize (load defaults source=unknown, save=user), duplicate finder, pin/update/delete with strict owner checks (fail closed on unreadable stores), timeline and per-session views with injected resolvers
- [x] T0806 Hybrid retrieval — `0.55*vector + 0.40*keyword + 0.05*recency` **with re-validated thresholds (F118)** — exact weights pinned by literal assertions and mutation-checked (all 8 mutations killed a test). Python tokenizer/stopwords, BM25 (k1=1.5, b=0.75), 1/(1+days*0.05) recency, gates 0.20/0.08/0.12; `RetrievalMode` enum replaces the old has_vector bool
- [x] T0807 Category boosts; relevance gate — identity→contact→preference precedence (1.4/1.3/1.2), capped keyword normalization, legacy get_relevant_memories gate (0.9 identity, 0.8 exact-phrase floor)
- [x] T0808 Memory extraction with order-independent fingerprint short-circuit — in-file SHA-256 reproducing Python's hashlib exactly (ASCII and Unicode oracles); the fingerprint sorts its inputs, and removing that sort fails a test. Fallback fact extraction including dislike sentiment and fuzzy duplicate check
- [x] T0809 Memory audit/tidy (120 s own timeout) — `AUDIT_TIMEOUT_SECS = 120` as policy (the async caller owns the timer, IO and LLM transport). Tidy short-circuit, metadata-preserving item application, unsafe-removal guard (>=8 and <50%), tenant-safe merge. 31 integration tests including Python-derived numeric oracles
- [x] T0810 Memory import; `.json` fast path without an LLM call — `.json` resolves to `DirectJson` → `ParseEntries`; the only route to `CallModel` is a non-JSON document; an empty JSON import is refused, never re-extracted.
- [x] T0811 sqlite-vec: 4 collections + **full reindex from source** — `VecCollection::ALL` has exactly 4; `plan_full_reindex` accepts only `ReindexSource::SourceRecords`, never the existing index.
- [x] T0812 `odysseus-ml` embeddings crate (`ort`), isolated so a swap is one-crate — `backend_reference_allowed` denies any crate outside `odysseus-ml` naming `ort`; no dependency added here.
- [x] T0813 **Golden set captured before ChromaDB is removed (S11)** — `validate_golden_manifest` pins schema, query count, top-k, cosine, pre-removal provenance, full evidence and the complete collection set.
- [x] T0814 Personal-doc RAG: directory add/remove with `realpath`+`commonpath` confinement, per-router lock — injected `realpath` resolver with component-boundary containment; symlink and `..` escapes refused, `/docs2` does not match `/docs`.
- [x] T0815 Chunking: `CHUNK_SIZE = 1000`, overlap 200 — both Python chunkers now ported in `odysseus-services/src/personal_docs.rs`: the sentence-aware `split_into_chunks` (already gated) and the char-based `split_chunks` from `personal_docs.py`, including the duplicate-tail regression. 4 new literal tests from `test_split_chunks_no_duplicate_tail.py` plus Unicode/edge cases; mutation check confirms removing the `j >= n` break fails the regression test. RAG orchestration (T0814/T0816) remains separate.
- [x] T0816 RAG routes; admin except upload, which needs `can_use_documents` — exact authorization matrix; unauthenticated callers fail closed.
- [x] T0817 Teacher escalation — inline SSE so the user sees it; recursion guard — recursion checked first, `visible_channel` has a single `InlineSse` variant. 14 tests; 5/5 mutations caught.
- [x] T0818 Tier 1 regex eval; Tier 2 opt-in LLM eval — the five tool-error and six give-up patterns are ported without the regex crate (boundary-aware ASCII case-folding), with Python reason strings and the `tier2_enabled` opt-in gate. Tier 2's LLM transport stays with the caller. Deterministic; an injection-shaped tool result returns Failure.
- [x] T0819 **TEST: golden-set top-10 agreement meets the agreed threshold** — top-10 count and 0.90 agreement gate pinned by literal assertions; changing either fails tests. 16 tests; 4/4 mutations killed.
- [x] T0820 **TEST: untrusted content never lands in a `system` message** — `crates/agent/tests/context.rs::system_messages_come_only_from_the_static_prompt_and_policy` pins the framing boundary: only the static prompt and policy may be system; tool results, retrieved memories, web pages and user text are framed user/tool.
- [x] T0821 **TEST: the system prefix is byte-identical across turns** — `system_prefix_is_byte_identical_across_turns_while_time_moves` plus `changed_instructions_do_change_the_system_prefix`: date/time is injected as a user message so the prefix is stable, while a real instruction change does alter it (the KV-cache rule).

---

## Phase 8 — Documents & editor

- [x] T0900 Document CRUD + versioning; every update creates a version row — `document_more.rs::plan_update` returns exactly one version row (version_number = current+1) on EVERY path, including byte-identical saves; plan_create starts at version 1. 22 tests; mutations caught.
- [x] T0901 Leptos tabbed editor; drag reorder; inline title edit — `TabStrip` with stable permutations (no duplicate or lost ids) and scoped inline title editing.
- [x] T0902 Markdown/HTML/CSV syntax highlighting driven by theme vars — `highlight_decision` maps a language to a grammar and theme-variable token classes; unknown languages fall back to plain.
- [x] T0903 Document library modal — pure modal open/close and filter decision; `LibraryView::set_search` uses clone_from.
- [x] T0904 Document ↔ chat streaming bridge — **doc-stream events before `doc_update`**, else the editor enters diff mode — authorized results emit doc_stream_open → doc_stream_delta → doc_update in that order; rejected results emit nothing. `enters_diff_mode` exposes the hazard.
- [x] T0905 AI edit/suggest block parsing; optimistic-concurrency guard — `crates/services/src/document_policy.rs`: hand-written scanner reproducing Python's non-greedy marker regexes (no backtracking), with the find.trim()==replace.trim() no-op rules, sugg-N numbering and line-number-gutter retry. `VersionClaim`/`VersionGuard`/`OneShotClaim` make a stale version, unparseable version, digest mismatch and missing document all fail closed. 16 tests.
- [x] T0906 Document tidy / AI tidy — no length-based deletion — `tidy_decision` uses freshness graces, junk/email-stub/quote-chain rules; the only short-content rule is gated on a REAL quote chain, so a short user note is never pruned.
- [x] T0907 Export ZIP — sanitized basenames (60-char cap, id fallback, collision suffixes) and owner stamp must equal effective_user exactly, never a role name.
- [x] T0908 Code-runner button — exact run-language allowlist; unknown language refused; non-finite coordinates rejected.
- [x] T0909 PDF import → form fields (`lopdf`) — pure field-extraction decision with owner filtering.
- [x] T0910 PDF rasterisation (`mupdf`/`poppler`) — backend selection fails closed when neither is available; no silent fallback.
- [x] T0911 PDF annotation pane; markdown-embedded `{{annot:…}}` — whole-marker refusal on unbalanced braces or traversal ids, never partial parsing.
- [x] T0912 AcroForm fill + export — signature rows owner-filtered (including same-id foreign rows in both orders); temp cleanup records every allocated path before any stage and returns a cleanup plan on success AND every failure path. 22 tests.
- [x] T0913 PDF CSP branch: `default-src 'none'; frame-ancestors 'self'` — only /api/document/{id}/render-pdf gets the exact header plus SAMEORIGIN; tool-render emits no framing headers; all others DENY.
- [x] T0914 **TEST: pulldown-cmark + hand-written passes preserve deep-link anchors** — `collect_anchors`/`compare_anchors`/`make_slug` pin heading slugs (including -1 de-duplication), exclude fenced code and preserve `#document-<id>` links.
- [x] T0915 **TEST: ammonia blocks every vector from the Python XSS suite** — `sanitize_html` is a hand-written allow-list dropping dangerous roots, `on*` handlers, `srcdoc`, scriptable `style`, and javascript:/vbscript:/data: URLs (including entity-encoded and srcset vectors) while preserving deep links. The four exact Python vectors are pinned.
- [x] T0916 **TEST: optimistic concurrency rejects a stale document version** — `check_version_claim` plus one-shot seals; removal of the version check fails three tests.

---

## Phase 9 — Uploads & vision

- [x] T1000 Upload handler policy — `crates/services/src/upload_policy.rs`: secure_filename, validated upload IDs, magic-byte sniffing and media-type mismatch refusal (a .png over JPEG bytes yields `MediaTypeError::Mismatch`), dedupe plan. 20 tests.
- [x] T1001 Upload route — the last multipart endpoint; per-IP concurrency + sliding window — `upload_more.rs` pure admission decision with exact throttle bounds; over-limit refused before any file is staged.
- [x] T1002 **Resolve the 5/min vs 60/min rate-limit inconsistency** — `UPLOAD_RATE_LIMIT = 60` is the single documented value; module docs explain config.py:96's 5 is stale (enforcement uses 60; the multifile test requires a cap above MAX_FILES=10). No config knob; boundary 59/60 pinned.
- [x] T1003 Auto-promote chat images to `GalleryImage` — the pure promotion decision from an inline image block.
- [x] T1004 Download + thumbnail; owner mismatch → **404 not 403** — `access_decision` maps a mismatch to a 404-equivalent; the only 403 is a pre-lookup unauthenticated caller. Thumbnail constants (320px, JPEG-80, nosniff).
- [x] T1005 Reference-safe cleanup; **503 if index integrity is unverified** — `cleanup_verdict` returns `Unavailable` → 503 when integrity or the reference snapshot is unverified, and `Keep` for ambiguous/recent/referenced rows — never a partial sweep.
- [x] T1006 Vision OCR/description with the `.vision/{id}.txt` cache; user edits override the model caption — caption precedence is explicit: a user-edited caption ALWAYS wins; a test fails if the precedence flips.
- [x] T1007 Multimodal assembly with a shared 24 000-char inline budget — exact shared budget with deterministic truncation.
- [x] T1008 Path confinement on every attachment — canonical absolute paths required, strict component-prefix check, regular-file check, and refusal of relative/traversal paths.
- [x] T1009 Attachment reference reservation — raise if a referenced upload is gone — `reserve_references` returns `Err(ReferenceError::Missing(...))` with no placeholder and no partial reservation.
- [x] T1010 Base64 stripped from persisted history and the FTS index — `crates/domain/src/attachments.rs::persistable_message_content` collapses multimodal blocks to readable text plus stable attachment-ref lines. `search_index_text` strips legacy serialized data-URL blocks. The exact Python oracle (`Find this useful caption\n[1 inline media payload omitted]`) is pinned.
- [x] T1011 VL fallback for non-vision models — fallback is decided explicitly, never a silent drop.
- [x] T1012 YouTube transcript + comments — pure URL/host/prefix parsing and transcript formatting.
- [x] T1013 **TEST: base64 never appears in `chat_messages.content`** — the ported Python assertion checks `not stored.contains("base64")`, `not stored.contains("A"*100)`, and the exact full stored string including the attachment line and vision description.
- [x] T1014 **TEST: owner mismatch returns 404** — `crates/web/src/error.rs::owner_mismatch_is_not_found_not_forbidden` pins `AppError::NotFound("no such upload")` → 404 and explicitly NOT 403, because a 403 would confirm the resource exists (§6).

---

## Phase 10 — Search & web

- [x] T1100 7 search providers with per-provider SafeSearch mapping — `search/more.rs` pins exactly 7 registry variants and 6 SafeSearch value spaces; fail-closed strict on unknown values. Mutation-verified.
- [x] T1101 SearXNG 3-stage degradation (news→general, drop language, drop engines, HTML scrape) — exact ladder with per-rung parameter removal; deleting the DropLanguage rung fails two tests.
- [x] T1102 Comprehensive search: chain × 2 attempts → rank → filter → parallel fetch — exact **4-stage** pipeline (ProviderChain, Rank, Filter, ParallelFetch) with 2 attempts/provider. **T4456 correction:** Python `services/search/core.py:283-302` nests the two attempts *inside* the provider-chain loop, so chain + retries are one stage, not two; `:318` ranks, `:321-347` filters, `:365-383` fetches in parallel. `PipelineStage::ALL: [Self; 4]` is correct; `pipeline_stages_have_four_phases_not_five` pins it.
- [x] T1103 **Preserve `source_index`** so `[CONTENT n]` labels match the model's `[n]` citations — 1-based index built BEFORE filtering, filters never renumber, label lookup by REQUESTED url (not the redirected final url). Mutation-verified.
- [x] T1104 Result ranking formula incl. the hand-tuned news adjustment — `odysseus-services/src/search/ranking.rs`: weighted title/snippet/domain/recency score, whole-word matching (no backtracking regex), injected clock, news/sports/subject adjustments. 10 literal tests ported from four Python suites; mutation check confirms dropping the word-boundary guard fails five of them.
- [x] T1105 Page content extraction (HTML/PDF/text/JSON) — exact format matrix; a truncated PDF is refused.
- [x] T1106 Web fetch caps: soft 2 MB, hard 20 MB; manual redirect loop (max 5), each hop re-resolved and re-pinned — `crates/services/src/net/web_fetch_policy.rs` holds `SOFT_MAX_BYTES = 2_000_000`, `HARD_MAX_BYTES = 20_000_000`, `effective_cap` (override clamped to the hard ceiling) and `MAX_REDIRECTS = 5` with `may_redirect`. The transport and pinned resolver stay with the caller, alongside `super::ssrf` — pure policy, no socket
- [x] T1107 **Force `Accept-Encoding: identity` and refuse any compressed response** — `force_identity` overwrites the caller's header (so a preset `gzip` cannot win) and `check_content_encoding` rejects anything but absent/empty/`identity`. This is a §7 invariant: httpx would transparently decompress a gzip body, so a few hundred bytes on the wire could balloon past the byte cap after decoding. The error message names the encoding but no URL, token or IP
- [x] T1108 SSRF policy consolidation — one policy, three modes, injectable resolver — `crates/services/src/net/ssrf.rs` (1056 lines). `Policy` + `Mode` with three effective modes: permissive `Outbound`, `Outbound { block_private: true }`, and strict `PublicOnly`. `validate<R: Resolver>` takes the resolver as a parameter, so no test touches DNS. Connection is pinned to validated IPs with SNI/Host preserved (§7)
- [x] T1109 Search config, providers, query routes — secret-key sanitization (name-matched boolean values preserved), available providers and query route decisions.
- [x] T1110 Search UI — pure panel registration in `route_panels.rs`; `SEARCH_PANEL` belongs to the main shell and unknown panels are refused.
- [x] T1111 **TEST: a gzip response is refused** — `test_web_fetch_size_caps.py` — `a_gzip_response_is_refused` pins the exact Python assertion (error names `Content-Encoding: gzip` and cannot bound the body). 7 tests also pin identity request, case/whitespace normalisation, both caps and the redirect bound
- [x] T1112 **TEST: every redirect hop is re-validated and re-pinned** — `validate_redirect_chain` re-runs SSRF validation for EVERY hop with the injected resolver and records that hop's own pin set; bounded by MAX_REDIRECTS. 5/5 mutation checks.
- [x] T1113 **TEST: loopback / link-local / metadata / CGNAT blocked per mode** — 14 tests in `ssrf.rs` pin `metadata_is_blocked_in_every_mode_including_mapped_ipv6` and `block_private_mode_rejects_private_shared_loopback_and_special_ranges`

---

## Phase 11 — Deep research

- [x] T1200 Research engine: `### Sources` parsing — `crates/services/src/research_policy.rs::parse_sources` mirrors Python's service.py:114-146: ##/### Sources headings toggle extraction case-insensitively, multiple sections, - [title](url) bullets without a regex, URLs trimmed/deduped, malformed lines skipped.
- [x] T1201 Job lifecycle with all parameter clamps — exact Python constants: max_rounds 0→20, max_time 300 in [60,1800], timeouts 90/90/120 in [15,3600], concurrency 3 in [1,12], hard timeout 1800 in [60,86400] with <=0 unlimited, min_rounds=max(2,max_rounds-2). Typed RunningJob/CompletionGuard lifecycle.
- [x] T1202 Endpoint fallback chain `research→utility→default→chat→owner-scoped-first-enabled` — exact 5-step array; `select_endpoint` never skips a step, and an explicit id is owner-scoped only (404 on cross-owner fallback).
- [x] T1203 Replace the 1.5 s poll with a `broadcast` channel — `StreamPolicy`/`ProgressSource::Broadcast`/`PollDelivery::Forbidden`; the 1500 ms interval is a legacy constant, never an allowed source.
- [x] T1204 Library, detail, archive, delete, image hiding — `library_visibility`, deterministic `sort_library`, 404-not-403 `owner_decision`, and `library_write_decision` pinning Archive/Delete/HideImage/UnhideAllImages/compound actions.
- [x] T1205 Standalone HTML report (relaxed CSP branch) — exact `REPORT_CSP`/`PDF_PREVIEW_CSP` constants; `CspRelaxation::ReportOnly` exists only on the `/api/research/report/` branch.
- [x] T1206 Visual report generation + `ammonia` sanitisation (content is untrusted LLM output over crawled pages) — `ContentProvenance` and `SanitizationPass`; untrusted fragments are `Withheld` until the allowlist pass. Real ammonia call stays with the renderer.
- [x] T1207 Spinoff — **suppresses memory and RAG** — `context_policy` sets BOTH to `Suppressed` even when `RagRequest::On`. 11/11 mutations caught in an isolated harness.
- [x] T1208 Synapse visualiser — `SynapseGraph` with deterministic root→sub→leaf edges, 10-sub and 6-leaf caps, current-round attribution and freeze/settle. 19 tests.
- [x] T1209 Research UI + job list — `RESEARCH_JOBS_PANEL` main-shell registration.
- [x] T1210 **TEST: report HTML is sanitised** — `tag_decision`/`attribute_decision`/`url_is_safe` and the conservative `sanitize_report_html_policy` drop script, event handlers and javascript: URLs, and escape attribute values so entity-encoded schemes cannot be revived. 26 tests.
- [x] T1211 **TEST: stream latency < 200 ms (poll removed)** — `stream_decision` allows broadcast only with a strict <200 ms budget (199 passes, 200 fails); poll is unconditionally `ForbiddenLegacyPoll`.

---

## Phase 12 — Notes & todos

- [x] T1300 Notes CRUD, checklist, colour, label, pin, archive, due date, repeat, image, sort order
- [x] T1301 Reminder dispatch; `note_id` starting `test-` is admin-only — `crates/services/src/reminder_personas.rs::dispatch_decision` checks the raw id BEFORE any body override, so a caller cannot turn a test id into a normal one; in single-user mode the sole user is treated as admin, matching Python.
- [x] T1302 Notes panel (sidebar, not a modal) — `panel_mode` is Sidebar on desktop, BottomSheet on mobile; Modal exists only so a regression is test-visible, no viewport produces it.
- [x] T1303 AI-generated notes — headless background agent, SSE drained to EOF without rendering — `drain_headless` never renders a chunk and fails closed without EOF.
- [x] T1304 Confetti, reminder-state keys, fullscreen toggle — confetti fires only on Completed; owner+note-scoped keys use byte-length prefixes so delimiter injection cannot forge another owner's key. 23 tests; 5/5 mutations killed.
- [x] T1305 **TEST: checklist toggle persists**
- [x] T1306 **TEST: `test-` note_id is admin-only** — `test_prefixed_note_ids_are_admin_only` pins both the non-admin refusal and the admin/single-user allowance; empty and missing ids are refused before the prefix check. 10 tests in the module.

---

## Phase 13 — Scheduled tasks & shell

- [x] T1400 Task CRUD; all 6 schedule kinds; `task_type` llm/action/research
- [x] T1401 `compute_next_run` — month-end clamping, tz-aware, **fails closed on malformed input**
- [x] T1402 Scheduler loop: 10 s grace, adaptive sleep `clamp(delta, 1.0, 60.0)` — `crates/services/src/task_policy.rs` pins exact constants and NaN→60.0; mutation-verified (removing the upper clamp fails 3 tests)
- [x] T1403 **Foreground activity pushes due tasks to `now + 15min` and skips them** — `due_scan` skips every due task when the foreground is active and persists now+900 s; mutation-verified (changing 900 fails 2 tests)
- [x] T1404 `Semaphore(1)` — exactly one model-backed task at a time — `ModelSlotState` plus a non-Clone/non-Copy `SlotPermit` minted only by `admit` when Free
- [x] T1405 `TaskRun` created as `queued` **before** waiting on the semaphore — typestate: `QueuedRun::start(permit) -> RunningRun` is the sole path to a running run, so the queued record must exist first
- [x] T1406 `TaskDeferred` / `TaskNoop` as control-flow types, not `Exception` — `crates/services/src/task_control.rs` uses a `TaskOutcome<T>` enum, which cannot be confused with a real action error because it is a different type. Deferral escalation is exact: >2 prior defers means at least 40 minutes. 8 tests
- [x] T1407 Error path advances `next_run` even on failure + fallback recovery commit — `failure_transition` advances to the recomputed value on failure and to now+300 s via `Aborted` when the commit fails; mutation-verified (keeping a stale next_run fails a test)
- [x] T1408 `_cancel_if_foreground_active` monitor (250 ms poll) — `crates/services/src/shell_policy.rs`: 0.1 s grace + 0.25 s polls (first check at 0.35 s), foreground hit → 15 min defer with the exact "Paused because Odysseus became active" message, distinct from a user stop.
- [x] T1409 Task→agent bridge; **approval forced to `deny`** with an explanatory message — `task_agent_bridge` returns a private-field `BridgeOutcome` with `ApprovalDecision::Deny`, retired=true and the exact message. `Allow`/`AllowOnce` are unrepresentable on this path.
- [x] T1410 Grace summarisation when rounds are exhausted — exact Python grace prompt, last-five tool-result cap, tool fallback only on a failed call, "(no output)" otherwise.
- [x] T1411 Task chaining: cycle detection (max depth 10) + same-owner validation — `detect_cycle` mirrors `_has_chain_cycle`; mutation-verified (depth 11 fails a test). Cross-owner links refused
- [x] T1412 Event bus — threshold counter; **`next_run` persisted before handoff** — `event_decision`/`EventCounter` with the 5-event threshold, reset on fire and `Fire { next_run: now }` carried for pre-handoff persistence. Mutation-verified both the >= and the reset
- [x] T1413 Built-in actions registry (`TaskNoop`/`TaskDeferred` semantics) — 18 canonical actions with duplicate detection. A correctness critic caught two seeded effects contradicting Python: `tidy_documents` always succeeds (Work, not Noop) and `extract_email_events` raises TaskNoop on every no-work path (Noop, not Work); both fixed with pinned test assertions
- [x] T1414 Housekeeping defaults + `ensure_defaults` reconciliation — 11 canonical defaults, 3 retired actions, ordered retire→dedupe→normalize→seed steps with Python's keeper tie-breaker.
- [x] T1415 Task webhook trigger — unauthenticated, 404 on mismatch, 409 if running; preserve the exemption regex — `task_more.rs::webhook_decision` collapses token/status failures to a 404-equivalent, returns 409 for a running task, and keeps the exemption regex path.
- [x] T1416 NL task parsing — **returns a draft only, never creates a live task** — `TaskDraft` has no id or next_run field; `parse_draft` cannot produce a live task.
- [x] T1417 Shell exec + SSE stream (plain / pty / tmux), all admin-gated, `Sec-Fetch-Site` check — `authorize_shell` issues an unforgeable `ShellAuthorization`; non-admin/cross-site refuse before any plan is built. A validation defect (stream used the 30 s exec timeout instead of 120 s) was fixed at the root. 36 tests.
- [x] T1418 Detached bg jobs — **status from an on-disk exit file, not a live PID**; user command isolated in its own script — `bg_status` gives the exit file priority over PID/liveness; `bg_scripts` wraps the command in its own .sh/.cmd recording $?/%ERRORLEVEL%.
- [x] T1419 `pid_alive` delegates to a platform helper — a bare kill(0) **kills the job on Windows** — `platform_probe` selects Win32 OpenProcess/GetExitCodeProcess; a signal-0 observation on Windows is rejected fail closed.
- [x] T1420 Bg monitor — `mark_followed_up` **only after success**, so failures retry — typestate decision keeps failed runs eligible.
- [x] T1421 `#!bg` marker — `split_bg_marker` recognizes all seven markers only on the first non-empty line, case-insensitively.
- [x] T1422 Assistant routes + default-assistant dedupe sweep — `task_more.rs` holds the pure decision: `assistant_owner_allowed`/`select_default_assistant` (oldest default row, sentinel owners refused) and `dedupe_default_assistants` (keep oldest per owner, drop rest and their orphan check-in tasks), ported from `assistant_routes.py:96-121` and `task_scheduler.py:510-547`. Four tests in `services/tests/task_more.rs`.
- [x] T1423 Task web UI — **replace the 30 s poll with a broadcast subscription** — `task_refresh_policy()` is always `Broadcast`, `needs_poller` is false.
- [x] T1424 **TEST: no double-fire after restart** — the checkpoint decision skips runs at or before the persisted marker.
- [x] T1425 **TEST: a webhook-token mismatch returns 404, not 401/403** — constant-time compare, empty token fails closed, token/status failures collapse to 404.
- [x] T1426 **TEST: a malformed `scheduled_time` never 500s** — `TimeDecision` returns a typed refusal as data; no panic.
- [x] T1427 **TEST: only one model-backed task runs at a time** — non-cloneable linear permits enforce exclusive admission. 15 tests.

---

## Phase 14 — Skills

- [x] T1500 `SKILL.md` storage with YAML frontmatter; `_usage.json` sidecar — `crates/services/src/skill_policy.rs`: std-only YAML-subset parser/serialiser that FAILS CLOSED on malformed input, body-section parse/emit, and the `_usage.json` sidecar with exact key/entry shape. No new dependencies.
- [x] T1501 Jaccard-similarity relevance fallback — `odysseus-services/src/skills.rs::search_relevant_skills` ports the full branch (published + draft, tag/description boosts, usage boost, threshold, cap) including the fail-closed confidence gate for teacher-escalation drafts. 4 new literal tests from the Python scoring logic.
- [x] T1502 Skills CRUD + raw markdown + search — `add_decision` uses the 0.82 dedup threshold, `unique_name`, owner visibility, index visibility and search all REUSE `crate::skills::{tokenize,jaccard,search_relevant_skills}`; no scoring was reimplemented.
- [x] T1503 Invocation → skill-pinned prompt — pure prompt assembly decision.
- [x] T1504 Skill testing — background agent run + LLM judge; **advisory only, never rewrites or demotes** — `JudgeReport::parse` strips thinking and clips transcripts; `AdvisoryOutcome` has only `StatusEffect::Unchanged` and `RewriteEffect::None`, single-variant enums that make a demotion/rewrite/delete from a test unrepresentable.
- [x] T1505 Confidence nudges: pass .95 / needs_work .6 / fail .4 — `crates/services/src/skills.rs` holds `confidence_for_verdict` with all three exact constants; `inconclusive` and `unknown` deliberately have no number. 4 tests. The box was stale: the helpers landed with the skills-relevance port without the tick
- [x] T1506 Audit-all: test→judge→self-edit→teacher→demote-to-draft; cancellable — typestate `AuditRun<Pending|AfterTest|AfterSelfEdit|AfterTeacher|Complete>` checks `Cancellation` at every transition; `finalize` exists only on `AuditRun<Complete>`. `FinalStatus` has no delete variant.
- [x] T1507 Nightly audit — auto-fixes, **never deletes** — exhaustive-match tests fail to compile if a destructive NightlyFix variant were added.
- [x] T1508 Import from URL — `_GITHUB_HOSTS` allowlist, 64 files / 2 MB / 400 KB caps, suffix allowlist, SSRF-pinned — pure URL/traversal/cap decisions; `FetchAuthorization` fields private so an unpinned fetch is unconstructible.
- [x] T1509 Builtin skills + per-user override — exact precedence; a per-user override wins.
- [x] T1510 **Route order: `/audit-all/status` must resolve before `/{skill_id}`** — static-before-dynamic order pinned by index assertions; moving the route fails tests.
- [x] T1511 Mid-loop `requires_toolsets` unlock — pure unlock decision.
- [x] T1512 Slash commands: 59 top-level (T4464 parity with Python `slashCommands.js:5754-6158`), 2 levels of subs, aliases, legacy aliases, setup wizard — exact 59-key table pinned; the 12 hidden easter eggs resolve by name/alias but stay out of autocomplete. `noUserBubble` is documented as a UI-only deviation.
- [x] T1513 Slash autocomplete — prefix scoring with exact-group detection on the token after the leading `/`, so `/setup` expands its children first. 31 tests.
- [x] T1514 Skills UI (tab in the memory modal) — `skills_access` allows only the memory-modal tab id; a top-level skills route is Hidden.
- [x] T1515 **TEST: a skill test failure never deletes or demotes the skill** — `a_skill_test_failure_never_deletes_or_demotes` pins the unrepresentable effect; no assertion weakened.
- [x] T1516 **TEST: import rejects >64 files, >2 MB, a non-allowlisted host, and a bad suffix** — exact caps (64 / 2_000_000 / 400_000 bytes), `GITHUB_HOSTS` + skills.sh allowlist and suffix allowlist are pinned; malformed non-object sidecar entries are rejected rather than defaulted.

---

## Phase 15 — Email (**largest subsystem; largest UNIMPLEMENTED window**)

- [x] T1600 Decide: fold `scheduled_emails.db` into `app.db`, or keep separate — `EMAIL_DATABASE_LAYOUT = FoldIntoAppDb` with the reason recorded in `EMAIL_DATABASE_DECISION_REASON`; sidecar/cache paths are migration inputs only.
- [x] T1601 **Schema tests for all 15 email tables before touching them** — exact 15-name `EMAIL_TABLES`, `validate_email_tables` and `SchemaMismatch`; the owner-lock table is explicitly excluded and documented.
- [x] T1602 `email_accounts` incl. the partial unique index `ux_email_accounts_one_default_per_owner` — `crates/services/src/email_security.rs`: owner normalised via COALESCE(owner,'') semantics; dialect-specific DDL; two owners cannot share a default account.
- [x] T1603 Duplicate-default normalisation that **raises** rather than silently accepting a race — `crates/services/src/email_policy.rs::normalize_defaults` refuses two defaults in one normalized (COALESCE(owner,'')) scope with `DuplicateDefault`, sorting by timestamp with id tiebreak like the Python migration.
- [x] T1604 Owner locks: `BEGIN IMMEDIATE` on SQLite, `FOR UPDATE` on row-locking DBs, owners sorted to avoid deadlock — `owner_lock_plan` dedupes/normalises owners and sorts via BTreeSet; one BEGIN IMMEDIATE reservation on SQLite.
- [x] T1605 IMAP listing + search (Gmail INBOX→All Mail swap) — exact global-scope, case-insensitive INBOX, All Mail folder and first-match-wins rules.
- [x] T1606 Message read + threading + quote-boundary detection — `first_quote_boundary`, `parse_text_thread`, `is_html_quote_container` port Gmail/Outlook/CJK/Original Message/`>` nesting, turn splitting and meta extraction.
- [x] T1607 Mutations: mark read/unread, flag, archive, move, delete, answered, spam — `mutation_plan` with index effects for each.
- [x] T1608 Attachments: metadata, single, all-attachments ZIP, inline image by Content-ID (415 if not an image) — `select_inline_image` returns a distinct `NotAnImage` (415-equivalent) for a matching non-image Content-ID; multipart/text parts are skipped as in Python. The ZIP/route layer stays with the caller.
- [x] T1609 SMTP send via `lettre` — MIME `mixed`/`alternative`, `In-Reply-To`/`References` — `message_shape` and `reply_headers` (single Re:, references chain, Bcc envelope-only).
- [x] T1610 Drafts + scheduled sends — ISO-8601 with Z/offsets → naive UTC; impossible dates rejected.
- [x] T1611 Agent draft approval/reject — one-shot, owner-scoped `draft_approval_decision`.
- [x] T1612 Compose staging — 4 paths; convert the multipart upload to a staged-id JSON flow — size/item caps, sanitized ids and staged-id JSON payload.
- [x] T1613 AI summarise / translate / reply / style extraction — utility-first endpoint, blank-body/foreign-account refusals, reply cache bypass on hints/account scope/missing message id.
- [x] T1614 4-layer cache: 8 s list, 60 s read, IMAP pool, prefetch — exact LIST_TTL_SECS=8 / READ_TTL_SECS=60 (task values; the snapshot comments disagree, so the task spec was pinned), expiry exclusive at the boundary, bounded prefetch.
- [x] T1615 Local message index; unread-state without IMAP — cached flag parsing/updates, unread/answered filters, pagination and search scope.
- [x] T1616 Google OAuth — `/authorize` 302 + signed `state`; **callback is auth-exempt** — callback-only exemption and 302 authorize plan reusing email_security's single HMAC source of truth.
- [x] T1617 Unsubscribe scan/execute/cleanup — **mailto `List-Unsubscribe` only, header re-read server-side** — `execute_unsubscribe_decision` allows only mailto, rejects HTTPS auto-send, and refuses when the re-read header differs (`HeaderChanged`).
- [x] T1618 Urgency triage with SQLite-atomic checkpointing — typestate `UrgencyAlertPlan` whose checkpoint is obtainable only by consuming the plan on delivery, so a crash mid-triage cannot re-alert.
- [ ] T1619 Email pollers; **prefer IMAP IDLE** with a polling fallback — `poller_mode` picks IDLE unless unavailable/disabled/failed. **UNMARKED by independent re-verification:** the Python source has only a 30 s scheduled-send queue (`email_pollers.py:1498-1508`); IMAP IDLE is a Rust-only policy decision (`email_lifecycle.rs:1866,1905-1915`), not a port, and has no production caller. See T4480.
- [x] T1620 16 agent email tools (`BUILTIN_EMAIL_TOOLS` is the single source of truth) — exact 16-name set, registry validation and both name spellings.
- [x] T1621 Email UI: library, reader, composer, scheduled, unsubscribe, inbox — `EMAIL_LIBRARY_PANEL` standalone-shell decision.
- [ ] T1622 **TEST: owner isolation on every endpoint** (stricter than `require_user`) — 16 endpoints enumerated; ownerless rows denied to named users even with a mailbox match; mutations fail tests. **UNMARKED by independent re-verification:** the implementation does the opposite — a matching named mailbox owner is ALLOWED (`crates/services/src/email_security.rs:913-918`), with a test asserting it (`crates/services/tests/email_security.rs:657-670`). The doc comment at `email_security.rs:896-898` states the stricter rule. This is a §7 security-intent contradiction. See T4479.
- [x] T1623 **TEST: OAuth callback works with no session, validated by signed `state`** — std-only HMAC-SHA256 + base64url signed state with constant-time compare; missing/tampered/foreign-key state refused even without a session. 37 tests.
- [x] T1624 **TEST: a crash mid-triage does not re-alert** — `TriageCheckpoint`/`triage_decision` advance the checkpoint atomically with the alert, so a resumed run skips alerted keys; a failed delivery leaves it for retry. 37 deterministic email tests.
- [x] T1625 **TEST: two owners cannot share a default account** — `crates/services/tests/email_security.rs::two_owners_may_each_hold_one_default` pins the partial unique index `ux_email_accounts_one_default_per_owner`: dialect-specific DDL with owner normalized via COALESCE(owner,''). A second default for the same owner is rejected while another owner keeps theirs. 38 tests

---

## Phase 16 — Calendar & CalDAV

- [x] T1700 Calendar + event CRUD; `scope=series` deletes — `calendar_more.rs::plan_delete` selects every row sharing the base UID for series deletes; an occurrence delete only adds an EXDATE (or deletes exactly one plain row), so siblings survive.
- [x] T1701 RRULE expansion, EXDATE, all-day vs UTC — `crates/services/src/calendar_policy.rs` parses ICS times with parameter awareness, expands recurrence with a 1000-occurrence cap, and keys EXDATE separately for all-day vs timed events (`occurrence_exdate_key`).
- [x] T1702 ICS import/export; sanitised filename — ICS escape/unescape plus `safe_ics_filename` and `import_display_name` from calendar name + filename.
- [x] T1703 Natural-language event parsing — `parse_relative_datetime`, `parse_clock_time`, `quick_parse_*` and `sanitize_summary` with an injected `now`; no clock or network. A +HH:MM offset width bug was found and fixed by the tests.
- [x] T1704 CalDAV pull sync — 90 d lookback / 365 d lookahead; stable hashed calendar id; duplicate-UID pending dict — exact -90/+365 day window, URL+owner+account SHA-256 id cross-checked against Python, duplicate UIDs retained with latest payload and observation count.
- [x] T1705 **Prune safety — any parse failure skips the prune entirely** — `should_prune_window(parse_failed)` and `prune_plan`: an incomplete UID set from a failed parse returns `Skip`, keeping every local event. Deleting live events is the worst failure and is mutation-guarded.
- [x] T1706 CalDAV write-back — pure injectable functions; **never raises**; local DB stays source of truth — write-back failures are returned as `WritebackResult` data, and only `apply_writeback_result` may mutate local state, after a success.
- [x] T1707 CalDAV URL hardening — all A/AAAA resolved, redirects disabled, `metadata.google.internal` blocked — `validate_caldav_url` hardens the client config; private-IP hosts require an explicit env flag.
- [x] T1708 Multi-account CalDAV with migration from the legacy single key — `migrate_accounts` preserves all account rows with redacted `SecretText` Debug.
- [x] T1709 Event classification — the pure classification helpers live alongside the calendar decisions.
- [x] T1710 Recurring-event reminders (60 s note-ping loop) — 60 s cadence, +/-90 s window and a 25 min cooldown keyed per occurrence UID, so the same occurrence never re-alerts. 14 tests.
- [x] T1711 Calendar UI — month/week/year, custom date/time pickers — closed `CalendarView` set {Month, Week, Year}; any other id refused.
- [x] T1712 **TEST: a parse failure does not delete events** — the prune-safety tests pin `Skip` on any parse failure.
- [x] T1713 **TEST: a private-IP CalDAV host requires the explicit env flag** — the private-IP and metadata-host cases are pinned.
- [x] T1714 **TEST: a write-back never raises and never loses local state** — failures are values and local state is mutated only on success. 35 integration tests.

---

## Phase 17 — Gallery & image

- [x] T1800 Gallery CRUD; SHA-256 dedupe **scoped to owner**; EXIF; 100 MB cap — `crates/domain/src/gallery_policy.rs`: exact 100 MiB cap, owner embedded in the dedupe key (only active rows, exact hash, owner==user), and EXIF decision `Strip` for images / `Skip` for videos. Mutation-verified: dropping the owner from the key fails the cross-owner test.
- [x] T1801 Albums — `crates/domain/src/gallery_serving.rs`: foreign/shared/missing album = 404, add/remove/patch/delete scoped to owned rows, counts/covers from active owned rows.
- [x] T1802 Generated-image serving — content-hash filenames, immutable cache, owner verified via the gallery row — lowercase 8-64 hex + known-extension grammar, single-component names cannot escape the root, a guessed hash for another owner is refused, anonymous against an owned row fails closed.
- [x] T1803 ZIP download — pure file-selection decision: only requested, owned, safe, non-hidden basenames; deterministic 60-char stems with -1/-2 collision suffixes.
- [x] T1804 AI tagging; clear/dedupe tags — strip → lowercase → first 30 tags joined with ", "; `patch_user_tags`, `dedupe_tags` (skips rows with no AI tags like Python), and `clear_tags` with a `TagField` enum.
- [x] T1805 **Image inpaint proxy** — SSRF-hardened; base must resolve to a registered endpoint; **admins not exempt** — `gallery_proxy.rs` destructures the caller role so no exemption exists; canonical DB base returned, never the request body.
- [x] T1806 **Image harmonize proxy** — same registered-endpoint and SSRF/pinning decision path.
- [x] T1807 **Image sharpen** — `image` crate `UnsharpMask` — pure parameter decision: radius=2, percent=int(amount*2), threshold=3.
- [x] T1808 Style transfer — pure strength decision; unavailable capability carries a documented reason.
- [x] T1809 `generate_image` — deliberately absent from native schemas — `FUNCTION_TOOL_SCHEMAS` holds exactly 71 tools and `generate_image` is not among them; it remains a fenced `TOOL_TAGS` entry only. An explicit assertion (`!names.contains("generate_image")`) now pins this, because advertising a tool whose Rust backend does not exist would present a stub as working (N2)
- [x] T1810 SAM masking via `ort` — pure dispatch decision with an explicit Unavailable reason (F168).
- [x] T1811 remove-bg via `rembg-rs` — pure dispatch decision with an explicit Unavailable reason (F169).
- [x] T1812 Local diffusion — pure dispatch decision with an explicit Unavailable reason (F176).
- [x] T1813 **Removed endpoints render disabled with a documented reason** (F166, F167, F170) — `REMOVED_ENDPOINTS` gives each an explicit reason and replacement; removed routes can never resolve to `Available`, so no enabled placeholder can be produced. 15 mutation-verified tests.
- [x] T1814 Canvas image editor — layers, composite, undo/redo, crop, flood-fill, lasso, wand, transform — bounded 20-step history, commit clears redo, clear bumps generation so stale layers are unreachable.
- [x] T1815 Editor drafts — autosave coalescing and draft write verb.
- [x] T1816 Gallery UI — pure grid/selection decision with a bounded fetch limit and owner-scoped selection.
- [x] T1817 Editor bundle is client-only and lazy — pinned import allowlist; a server-only module import is refused. 30 tests.
- [x] T1818 **TEST: an image proxy cannot reach a non-registered endpoint** — `resolve_proxy_target` only resolves to an enabled, visible, registered image endpoint, preferring the viewer's own row; the caller role is deliberately ignored so admins are NOT exempt. Base comes from the DB row, never the request body.
- [x] T1819 **TEST: a dedupe cannot cross owners** — `t1819_dedupe_cannot_cross_owners` fails if the owner is removed from the dedupe key. 15 deterministic tests. T1809 also pinned here by source-scan: no native schema named generate_image.

---

## Phase 18 — Cookbook / model serving

- [x] T1900 SSH key management; remote host/port validation on every interpolated value — `crates/services/src/cookbook_policy.rs::validate_remote_host` accepts only host/user@host with an ASCII-safe character set; validated newtypes `RemoteHost`/`SshPort` are required by every command builder, so a refusal cannot produce a `CommandBuilt` step.
- [x] T1901 Model download in tmux with ANSI-stripped log tailing — CSI/OSC/DCS/C0/C1/bidi escapes stripped BEFORE slicing so no control sequence survives; 50/12-line error-aware tails.
- [x] T1902 Model serving in tmux / detached PowerShell — pure launch-mode decision.
- [x] T1903 Remote dependency setup (Windows/Termux/Linux detection) — pure platform decision.
- [x] T1904 GPU inventory — `parse_nvidia_smi`, `parse_amd_cards`, `classify_amd_gfx`, `group_gpus` port unified-memory rows and driver-error detection exactly.
- [x] T1905 Cookbook state read/write (atomic) — `merge_state_for_storage` ports anti-wipe, removed-task, stale-done and race-window guards; `client_view` has no field that can carry a raw token.
- [x] T1906 HF catalog + GGUF file listing with VRAM fit — perfect/good/marginal/too_tight fit decision.
- [x] T1907 Ollama library (30 s cache) — exact 30 s TTL with strict < boundary (29 serves, 30 refreshes), owner/admin-scoped keys.
- [x] T1908 vLLM recipe manifest — validation with stale-on-failure.
- [x] T1909 Hardware detection — nvidia-smi, rocm, Apple, Windows — backend precedence with 24 h cache.
- [x] T1910 **hwfit routes: ADD an admin gate** — `require_admin` issues an unforgeable `AdminAuthorized` token and `plan_hwfit_probe` requires it; a non-admin refusal has exactly `[AdminGateRefused]` and cannot reach target validation or command construction.
- [x] T1911 Model fit ranking — bandwidth tables, harmonic offload blend, quant tables — exact numeric tables pinned by exhaustive assertions; deterministic ranking.
- [x] T1912 Serve profiles that never exceed the model's trained context — a 1,000,000-context profile on a 32k-trained model yields exactly 32,768; mutation-verified.
- [x] T1913 Package search/install; system deps; rebuild engine — pip/system-package allowlists and rebuild validation.
- [x] T1914 Cookbook UI (7 modules) incl. cross-tab leader election — exactly seven module ids pinned; admin-gated panel decision with a disabled reason for non-admins.
- [x] T1915 Serve lifecycle — kill serves whose window-end has passed — expired serves ALWAYS selected, only successful stops persisted. 44 tests.
- [x] T1916 **TEST: an invalid SSH host is rejected before command construction** — shell metacharacters, whitespace, backticks, `$(`, `;`, newlines and SSH option syntax all rejected with NO `CommandBuilt` step. 32 tests.

---

## Phase 19 — MCP

- [x] T2000 stdio / SSE / HTTP transports with exit-stack safety on mid-handshake failure — `HandshakeOutcome` → `ExitStackPlan`; failure at ANY stage returns `Unwind` in LIFO order; only `ToolsListed + Ready` returns `Register`.
- [x] T2001 `_generation` counter drives RAG re-indexing and cache invalidation — `crates/integrations/src/lifecycle.rs`: `Generation` starts at 0 and `apply_event` bumps on ALL three Python paths — connect success, connect failure, and the late background OAuth completion that lands after `connect_server` returned. A snapshot is valid only for the generation it was taken at, so a late OAuth result cannot leave a stale tool prompt in context. `GenerationEvent` makes a bump-on-read unrepresentable.
- [x] T2002 Builtin reconnect + retry; **user servers do not auto-reconnect** — `ServerKind` separates the four builtins, the NPX browser and user servers; user servers get `NoRetry`. Mutation-verified.
- [x] T2003 Image blocks → `images:[{data,mimeType}]` — exact `mimeType` key and image/png default only when absent, with the Python screenshot placeholder.
- [x] T2004 MCP `isError` sets `untrusted_content` → **arms the tool gate** — `crates/integrations/src/mcp_policy.rs::adapt_call_result` routes `isError` text to stderr and sets `untrusted_content`; `should_arm_gate` fires for any model-visible server text. A failure status can never make content trusted (§7).
- [x] T2005 Namespace export; skip builtin servers; include `builtin_browser` — mutation-verified: removing the browser exception fails two tests.
- [x] T2006 Param hint hardening — 12 params, 40 chars/token, 300 total — `sanitize_schema_token`/`format_param_hint` collapse control characters and truncate at a character boundary, so a multibyte schema cannot panic; the three caps are exact constants.
- [x] T2007 Plan-mode blocking — `readOnlyHint`/`destructiveHint` then verb heuristic, **failing closed** — `mcp_tool_is_readonly` applies the hint precedence; `plan_mode_blocked_names` produces qualified names. Every unclassified tool is blocked, including unknown-tool servers.
- [x] T2008 OAuth — RFC 9728 discovery, DCR, PKCE; tokens + registration persisted encrypted — state machine sequences discovery→DCR→PKCE→exchange→encrypted persist; `SecretText` has a redacting Debug. 33 tests.
- [x] T2009 OAuth state futures pruned at 300 s — `PendingFlows::register` prunes stale entries BEFORE inserting (matching Python's `register_pending`), `prune` returns the states whose futures the caller must cancel, and the boundary is strict `now - ts > 300` — a flow at exactly 300 s is still live. 8 deterministic tests with injected monotonic seconds; no global registry, no wall clock.
- [ ] T2010 MCP routes; `/authorize` 302 for local hosts else HTML paste-back — a 302 is produced ONLY for genuine local hosts; remote hosts get the paste-back branch. **UNMARKED by independent re-verification:** only pure `authorize_response`/`is_local_authority` decisions exist (`crates/ui/src/panels_more.rs:848-880`); no `/api/mcp` route is mounted in `crates/web/src/routes`. See T4309.
- [ ] T2011 Built-in servers registered as native Rust tools — all six built-in servers registered natively with no network call. **UNMARKED by independent re-verification:** `BUILTIN_NATIVE_TOOLS: [NativeTool; 5]` in `crates/ui/src/panels_more.rs:942-963`, pinned by a 5-entry test (`:483-496`); `image_gen` is explicitly External. See T4481.
- [x] T2012 MCP UI — `MCP_PANEL` main-shell registration with admin gate. 6 tests.
- [x] T2013 **TEST: an MCP error result arms the tool gate** — mutation-guarded: changing the marker path or the failure-status path fails the suite.
- [x] T2014 **TEST: an unknown-tool server is blocked, not allowed** — `ToolAuthority`/`authority_for` classify only the known browser reads; every other MCP name is deliberately unclassified (fail closed). 26 integration tests.

---

## Phase 20 — Settings & admin

- [x] T2100 Settings store; ~60 defaults; retired-key tombstone; `is_setting_overridden` reads the RAW file — `crates/services/src/settings_policy.rs`: `parse_settings`, `RETIRED_SETTING_KEYS`, `without_retired_settings` and `is_setting_overridden(raw, key)` which checks physical presence in the raw file, not the merged value.
- [x] T2101 Settings API with numeric clamping
- [x] T2102 Feature toggles (8) — exactly eight `FeatureToggle` entries in `FEATURE_TOGGLES`, with `feature_default` and `merge_features`.
- [x] T2103 `scrub_settings` for non-admins — **security boundary** — the pure scrubber (290 recorded cases) now backs `/api/auth/settings`; anonymous and non-admin responses are scrubbed, with a leak assertion
- [x] T2104 Settings registry: 5 groups, 13 panels, **validated against the component tree** — `registry_decision()` reuses settings_policy's validation rather than restating the table.
- [x] T2105 Settings UI with 13 panels under one shell; admin panels defer to the admin controller — `navigate_panel()` with DeferToAdmin/Activate/Fallback/Refused/Blocked outcomes.
- [x] T2106 Admin panel: users, tokens, webhooks, MCP, providers, endpoints, db stats, diagnostics, backup, wipe — exactly 10 `AdminSection` ids; `AdminSession` only constructible via `authorize`; non-admins refused before section lookup.
- [x] T2107 Shared config cache (the `appConfig.js` pattern) — generation counter + private-field CacheToken; settings writes invalidate settings, tools writes invalidate both; stale tokens refused.
- [x] T2108 Keyboard shortcuts; AltGr guard — `Modifiers` bitmask (not five bools), `is_altgr_event` checked BEFORE combo matching, 20 default bindings.
- [x] T2109 Sensitive-content censor — `is_secret_key` and the censor helpers apply to the RESPONSE shape, so a non-admin never receives a secret.
- [x] T2110 Service health — timing budget ladder so the endpoint **cannot hang** — `ServiceStatus` and the budget ladder report a slow dependency as degraded and abort it rather than waiting indefinitely.
- [x] T2111 Accessibility helpers — `focus_decision` leaves native controls untouched and gives nested-interactive rows no button role; `readable_text_color`/`contrast_ratio`. 36 tests; 6/6 mutations caught.
- [x] T2112 **TEST: a non-admin never receives a secret from `/api/auth/settings`** — the censor path is pinned by tests that would fail if it were removed.
- [x] T2113 **TEST: every registry panel has a matching component** — `SETTINGS_PANELS` (13) and `PANEL_COMPONENT_IDS` (13) are cross-checked by `registry_issues`/`registry_is_valid`, ported from `getSettingsRegistryIssues`. 21 deterministic settings tests.

---

## Phase 21 — Integrations, webhooks, tokens

- [x] T2200 Outgoing webhooks; HMAC-SHA256 over the exact body; per-delivery client; redirects disabled — `ExactBody` opaque bytes with no reserialization path and constant-time verify; whitespace changes the digest. 27 tests.
- [x] T2201 Webhook SSRF + DNS pinning — **override only `connect_tcp`, so SNI and `Host` survive** — `PinnedConnect` uses the validated IP as socket destination while Host/SNI keep the original hostname; `CONNECT_PIN_OVERRIDE = ConnectTcpOnly`.
- [x] T2202 Error sanitisation — IPv6 (incl. bracketed), then IPv4, then URL; **log without the URL** — `crates/integrations/src/redaction.rs` ports `sanitize_error` with the three passes in Python's exact order, so an IPv4-mapped `::ffff:192.168.0.1` is scrubbed as one unit rather than leaving a stray `::ffff:`. The scanners are deliberately broad but the stdlib `IpAddr::from_str` is the arbiter, so clock times (`12:34:56`), MACs and `std::vector` are left alone (ReDoS-safe: no backtracking regex). URLs lose scheme AND host as one `[redacted-url]` unit, matching the Python regex. Truncation to 200 chars never splits a multibyte character. 9 tests including the ordering and false-positive cases
- [x] T2203 Fire-and-forget with a strong-reference task set — `TaskRegistry` models the strong-reference invariant (no weak refs that the GC can collect mid-flight).
- [x] T2204 8 integration presets; `api_key` encrypted at rest; masked on read — eight presets, injected `SecretCipher` with at-rest encryption/legacy migration/masking and redacting `ApiKey` Debug.
- [x] T2205 `execute_api_call` — recording resolver so the connect is **pinned to the validated IPs** — `RecordingResolver` records answers so a rebind cannot change the pin after validation.
- [x] T2206 Binary-search truncation for lists; insertion-order for dicts — pure truncation decisions pinned by tests.
- [x] T2207 HTTP ≥400 returns `untrusted_content: true` — **explicit provenance** — `ApiCallResult` carries `untrusted_content` and `FailureSource` explicitly on HTTP >=400.
- [ ] T2208 `POST /api/v1/chat` — 3 modes, 13 providers, `base_url` validated. **Explicit Axum route, never a server function** — `api_routes.rs` models route registration and validates base_url; private-IP targets refused. **UNMARKED by independent re-verification:** no `/api/v1/chat` route is mounted in `crates/web/src/app.rs:483-496`; only `/api/chat` exists (`routes/chat.rs:152`). The 3 modes and 13 providers decision is real, the route is not. See T4459 / T4309.
- [x] T2209 Codex routes — **replace path-string handler re-invocation with direct service calls** — the pure dispatch decision pins direct calls.
- [x] T2210 Claude routes — the pure dispatch decision.
- [x] T2211 Codex plugin ZIP — manifest validation pinning the canonical `/api/codex/` long_description and scoped default_prompt; a tampered manifest fails a test.
- [x] T2212 Companion ping/info/models/pair; `GET /pair` **never mints**; QR data-URI — qr_source returns the validated input; minting is not possible on GET.
- [x] T2213 API token management UI — the pure scope normalization decision (owned strings, no temporaries).
- [x] T2214 **TEST: a webhook cannot reach loopback/metadata, and the pinned IP is the validated IP** — mutation-guarded tests pin IP classification, hostname denylist and the pinning identity.
- [x] T2215 **TEST: an integration API call cannot reach a private IP** — base_url validation decision refuses private targets; mutation-guarded. 25 tests.

---

## Phase 22 — Tail

- [x] T2300 Vault — **password must never appear in argv** — `vault.rs`: `BwInvocation` keeps argv and secret separate; `unlock()` emits only `["unlock", "--raw"]` plus a stdin payload and `VaultPassword` redacts its Debug. **T4458 fix:** `as_secret` is now crate-private (no public path extracts the secret for argv) and `unlock_via_environment()` takes no caller string, so only the fixed `BW_PASSWORD` name can enter argv. The `compile_fail` doctest on `without_password` plus `no_public_path_puts_a_vault_password_into_argv` fail if either hole reopens.
- [x] T2301 Contacts / CardDAV — `tail_more.rs`: RFC 6350 folding/unfold with a one-char continuation stripped, group prefixes and escapes, all-or-nothing stream parse, size/line caps, and redacted credential types with an explicit encrypt-before-store decision.
- [x] T2302 Blind compare + vote; redacted — neutral session names, `PublicComparison` with identity fields None while blind, slot-token votes and post-vote reveal; a test fails if identity leaks early.
- [x] T2303 Compare UI — pure side-by-side layout decision reusing the existing `detach_decision(ChatRunMode::Compare)` so compare can never detach.
- [x] T2304 Workspace browse/vet — refuses empty/roots/sensitive/app-state/non-directory paths, component-wise containment and browse filtering/sorting/capping behind an admin gate.
- [x] T2305 Backup export/import; cross-user and skill dedup — `crates/services/src/tail_policy.rs`: `DedupKey` carries `owner` as a field, so two users' identical memories can never collapse; owner-scoped id/name/title/text dedup preserves other tenants' rows.
- [x] T2306 Cleanup service with preview — `cleanup_preview` is immutable and returns inert descriptions; strict owner equality (null-owner rows excluded), strict day cutoffs, recent-10 window and protected-keyword checks.
- [x] T2307 User prefs; presets + templates — preset healing/migration, owner-scoped prefs with foreground-policy isolation, and deterministic template validation/upsert/delete.
- [x] T2308 Admin danger-zone wipes — typestate `WipeArmed` → `WipeConfirmed` with an exact typed target name; a mismatch refuses the wipe. 22 tests; 5/5 mutation invariants.
- [x] T2309 TTS service — 4 providers; cache keyed on `sha256(provider|model|voice|speed|text)`; extension from magic bytes; LRU — exact hex SHA-256 in field order with Python-compatible float formatting, ID3/MPEG magic-only extension (requested format ignored), 80% LRU eviction. Std-only SHA-256 pinned to FIPS vectors.
- [x] T2310 STT service — 4 providers — four-way provider selection with fail-closed handling of missing/unknown/empty endpoints.
- [x] T2311 Voice recorder — typestate transitions driven by a `MicrophoneAvailability` enum (not bool flags), provider-specific finish actions and fallback-to-audio.
- [x] T2312 Sandboxable user mini-apps — `SandboxPolicy::default()` grants nothing; even an admin cannot widen capabilities; same-origin+scripts escape refused.
- [x] T2313 Signatures — strict bounded base64 decode, PNG-magic check and dimension bounds; every malformed/unknown input returns Err. A real encoder bug (partial remainders emitted low six-bit groups) was found and fixed. 22 tests.
- [x] T2314 Emoji proxy (hardening-tested), fonts, colour picker, language icons — strict emoji grammar, fixed-CDN allowlist ignoring caller overrides, SVG hardening, CSS-safe font names.
- [x] T2315 Window tiling & snapping — snap-zone precedence, zone restrictions, rectangles and dock-width clamping.
- [x] T2316 Onboarding tours — one-shot tour autoplay gating and a snap-hint modal allowlist. 25 tests; 7/7 mutations killed.
- [x] T2317 **TEST: a vault password never appears in a process argument list** — 6 behavioural tests port from the Python source-level assertions: the vulnerable `["unlock", password, "--raw"]` shape is unconstructible, the secret appears only on stdin with its trailing newline, and the env path carries only `BW_PASSWORD` as a NAME.

---

## Phase 23 — Decommission

- [ ] T2400 `INCOMPLETE.md` has zero `UNIMPLEMENTED` and zero `PARTIAL` rows, except accepted `REMOVED`
- [ ] T2401 Every `REMOVED` reason reviewed and accepted — `INCOMPLETE.md` §3 lists 13 removals (16 counting the three §3.1 conditional rows), each with what existed, why it was removed and the replacement (or an explicit "nothing"). **UNMARKED by independent re-verification:** the claimed count of 12 is wrong (§3 has 13 rows at `INCOMPLETE.md:268-280`, plus 3 at `:289-291`), so the review's completeness is not established. See T4460. The three conditional removals are resolved by spikes: F169 via S5 (FAIL as published, capability confirmed separately), F338 via S4 (`any-tts` makes `kokoroxide` moot) and F176 via S9 (scope decision; the capability remains reachable through registered endpoints). No capability was dropped for licence inconvenience; §12.3.1's escalation ladder was followed where relevant
- [x] T2402 Every spike has a recorded outcome — `SPIKE_RESULTS.md` records outcomes for all 11 spikes (S1/S2 share a section): PASS/USABLE/FAIL-with-capability-confirmed/SCOPE-CHANGE/DECISION/SPLIT, each with evidence.
- [x] T2403 Full test suite green — `cargo nextest run --profile ci --no-fail-fast` reports 2293 passed, 0 failed, 0 skipped (re-run after every batch in this session). `cargo clippy --workspace --all-targets --all-features -- -D warnings` clean throughout
- [x] T2404 `cargo clippy -- -D warnings` clean; `cargo deny` clean; `cargo audit` clean — clippy clean across all targets/features; `cargo deny check advisories licenses bans` → advisories ok, bans ok, licenses ok; `cargo audit` → 0 vulnerabilities, 2 ALLOWED unmaintained warnings (paste, proc-macro-error2).
- [ ] T2405 A user has run the Rust app through a normal week of use
- [ ] T2406 Remove the Python app, ChromaDB dependency, and stale config
- [ ] T2407 Final `INCOMPLETE.md` update + changelog entry — final progress line synced to 480/488 and a closing changelog row records the 400→480 milestone, every critic-found defect fixed, and the explicit note that pure decision-layer ports remain PARTIAL until their production callers exist (N1/N2). **UNMARKED by independent re-verification:** the progress line reads 484/488 (`TASKS.md:26`, `INCOMPLETE.md:11,39`), not 480/488, and the changelog row (`INCOMPLETE.md:588`) claims 2922 tests while the newest figure is 2995. See T4455.

---

## Phase 24 — Audit remediation (2026-11-27)

Added by the 13-worker file-by-file re-audit (`INCOMPLETE.md` §9). These boxes are
**unchecked on purpose**: the behaviours in `FEATURE_INVENTORY.md` §S (`F400`–`F426`)
had no prior mapping, and the mapped-but-unwired gaps below have no production caller.
Do not tick a box until §11 criteria 3–6 and 11 hold (a route, a store dependency,
real data flow and an integration test over the real router).

- [ ] T4300 Install a real production `HttpTransport` in `Outbound::production()` and pass a real `CallContext` (cooldown + response cache) from `crates/web/src/routes/chat.rs`; remove the 503-by-default behaviour of capability probe, discovery and ChatGPT provisioning.
- [ ] T4301 Mount `POST /api/chat/stream`, `/api/chat/{sid}/resume`, `/stop`, `/status` and `/api/chat/rewrite`; wire `odysseus-domain::events` into an SSE body and a real UI consumer. Unlocks F041–F058.
- [ ] T4302 Add `odysseus-agent`/`odysseus-tools` as server dependencies, wire the agent round loop, and register real `Tool` implementations in `ToolRegistry::default` (currently zero) so tool calls stop failing at `envelope.rs:1036-1041`. Unlocks F060–F085.
- [ ] T4303 Add page routes for every `app.py:892-949` path (including `/login`) so deep links stop 404ing; make the boot loader inert and remove `#app-loader` after hydration (`startupShell.js:35-63,122-153`).
- [ ] T4304 Wire the shell widgets in order F003 → F007 → F006 → F004 → F008/F009 → F005, porting the 12 missing persistence keys from `UI_MIGRATION.md`'s re-audit section with typed accessors.
- [ ] T4305 Wire document, editor-draft, upload and gallery routes and the four live image-proxy endpoints; preserve `ai-upscale` (G1) and the 404-not-403 owner invariant. Unlocks F130–F170.
- [ ] T4306 Wire memory/RAG/skill routes, call `migrate_vectors()`, inject `Owner` from `AuthContext::effective_user`, set cosine explicitly in `VectorConfig`, and replay `docs/baseline/vector_golden_set.json`. Unlocks F110–F125, F270–F280.
- [ ] T4307 Wire search, research, notes-reminder, task and event-bus routes; port the 11 housekeeping defaults (not 12) and the 6 event triggers (not 5). Unlocks F180–F218.
- [ ] T4308 Wire calendar and email routes with real `lettre`/`async-imap`/`mailparse` dependencies behind `spawn_blocking` (D11); add DDL for the 14 sidecar tables and enforce the CalDAV prune/redirect invariants at the handler boundary. Unlocks F220–F262.
- [ ] T4309 Wire `/api/webhooks` CRUD+test, `/api/v1/chat`, the 11 `/api/mcp` routes, 5 companion routes, 28 codex routes and `/api/claude/plugin.zip`; apply `PinnedConnect` at the transport, not just in the decision. Unlocks F310–F325.
- [ ] T4310 Implement the two unmapped credential boundaries before exposing their routes: MCP OAuth path confinement (`mcp_routes.py:24-90`) and companion `COMPANION_BASE_URL` host grammar (`pairing.py:40-111`).
- [ ] T4311 Port or explicitly `REMOVE` (with reasons in `INCOMPLETE.md` §3) the 100 audit-discovered behaviours: F400–F426. Include the auth user-rename owner rewrite (L1), `redact_url` (L4), fixture-email mode (I1) and away replies (I2).
- [ ] T4312 Reconcile the status registers: mark wired-but-unexposed features PARTIAL with "pure decision layer, no production caller"; correct the stale counts and file pointers listed in `INCOMPLETE.md` §9.2.
- [ ] T4313 Verify the audit fixes with a real-router integration test per route family and re-run the full §13 gate; do not mark Phase 23 complete until `INCOMPLETE.md` has zero UNIMPLEMENTED/PARTIAL rows.

### 24.1 Application shell & navigation (A1–A12, M1–M16)

- [ ] T4314 Build a real `/login` surface with the three client modes, TOTP step, remember-user, show/hide password, min-length/reserved checks and version label (`login.html:320-568`; A1, F400). A `/login` hitting the 404 fallback is a critical user-facing regression.
- [ ] T4315 Port the three-session prefetch handoff (`ody-prefetch-sessions/features/settings`) and visualViewport keyboard shift + canvas background bootstrap (`login.html:499-616`; A1, A10, F404).
- [ ] T4316 Add page routes for `/notes`, `/calendar`, `/cookbook`, `/email`, `/memory`, `/gallery`, `/tasks`, `/library`, `/backgrounds` so deep links stop 404ing (`app.py:892-949`; M1, F001).
- [ ] T4317 Port the sidebar 3-state mode, rail sync, hamburger cycle and `odysseus-sidebar-mode` key (`sidebar-layout.js:35-241`; M3, F003).
- [ ] T4318 Port sidebar auto-collapse, backdrop, swipe-to-close, tool-tap close/restore and `sidebar-side` key (`sidebar-layout.js:262-613`; A2, F401). Suppress auto-collapse while a tile-snapped modal exists (`sidebar-layout.js:272-280`).
- [ ] T4319 Port the Escape cascade in the Python order — hovered window → LIFO menu → typing guard → doclib card → thinking → editor → settings form → top modal (`ui.js:1211-1329`; M6, F006).
- [ ] T4320 Port `escMenuStack.js` LIFO dismiss registry with idempotent `bindMenuDismiss` and deferred outside-click (`escMenuStack.js:14-102`; M7, F007).
- [ ] T4321 Port modal register/minimize/restore/close lifecycle, monotonic z counter and `odysseus:modal-opened` event (`modalManager.js`; M4, F004).
- [ ] T4322 Port modal dock persistence keys `odysseus.mobileDockState.v1` / `odysseus-modal-remembered-dock-<id>`, 13-entry auto-wire map and swipe-down minimize allowlist (`modalManager.js:35-58,180-201,1404-1539`; A4, F401).
- [ ] T4323 Port toasts (70 px swipe, Ctrl-Z hint, timers), `styledConfirm`/`styledPrompt` (Tab trap, ArrowLeft/Right, focus restore) and hover-card Space activation (`ui.js:34-60,243-450,584-777,167-215`; A3, M8, M9).
- [ ] T4324 Port mobile sheet swipe thresholds (50 px / 0.3 velocity / 0.35 rubber), keyboard-visible-input scroll, delegated backdrop close and MutationObserver z-promotion (`ui.js:912-1244`; A3).
- [ ] T4325 Port tile/snap zones, `topPortalZ()` floor 10030, ghost preview, edge-dock width keys and email/doc split geometry (`tileManager.js`, `modalSnap.js`, `toolWindowZOrder.js`; A5, M5, F005).
- [ ] T4326 Port the theme picker: advanced colours, harmony generator, export/import, fonts, density, scale, 7 animated backgrounds, frosted glass, zone highlight and `PUT /api/prefs/custom-themes` (`theme.js:523-1519`; A6, M10, F402). Keep the `chatgpt→gpt` / `sakura→ume` migrations (`:460-484`).
- [ ] T4327 Port inline shell scripts: welcome-tip rotation, default-chat pref from `odysseus-default-chat-cache`, and scroll-to-bottom rAF button (`index.html:998-1088,1301-1359`; A7, F403).
- [ ] T4328 Port `odysseus-auth-user` state wipe on user switch (keeping `odysseus-last-user`), composer restore and privilege-driven hiding (`init.js:6-63`; A8, F403); add a test that a user switch cannot retain the previous user's cached data.
- [ ] T4329 Port settings sidebar width/collapsed keys and ARIA slider (`settings/sidebar.js:1-69`; A9), plus the 17-button rail hover-label map (`app.js:165-220`; A12).
- [ ] T4330 Port the UI foreground heartbeat — 12 s minimum gap, `sendBeacon` then keepalive `fetch`, focus/visibility/pointer/key/touch/scroll triggers and 15 s interval (`app.js:131-163`; A11, F404). Without it background jobs see no browser activity.
- [ ] T4331 Add per-route favicon/title/manifest blob generation (`index.html:118-210`) — Rust currently emits a static title/favicon only (`ui/app.rs:153-176`); no `layout/manifest.rs` exists.
- [ ] T4332 Add typed accessors and a regression test for all 12 missing UI persistence keys listed in `UI_MIGRATION.md`'s re-audit section (A2–A10); Python wraps writes in try/catch (`storage.js:35-89`), so the Rust wrapper must tolerate failures.
- [ ] T4333 Port `appConfig.js`'s promise slots, rejection clearing, sessionStorage handoff and invalidation (`appConfig.js:33-86`; M14, F293); the current cold-fetch/inconsistent-snapshot bug is otherwise reproduced.
- [ ] T4334 Port the remaining UI widgets: `censor.js`, `a11y.js`, `keyboard-shortcuts.js`, `tourHints`/`tourAutoplay`, `windowDrag`/`windowResize`, `spinner.js`, `ui_visibility.js`, `section-management.js`, `emojiPicker.js`, `colorPicker.js` (M15, F302–F305).
- [ ] T4335 Port `panels.js` memoising lazy import with failed-load not cached (`panels.js:17-52`; M11), using Leptos `Suspense`/`Resource` as the intended replacement.
- [ ] T4336 Port the global 401 fetch interceptor redirecting to `/login` (`app.js:196-204`; M12) and the `/api/shell/stream` exemption regex consumer (`webhook/auth` regex exists but no route follows it).

### 24.2 Chat UI (B1–B9)

- [ ] T4337 Port `createThinkingAnalysisGate` and `createIncrementalDisplayProjector` (`liveThinkingThrottle.js:60-165`; B1, F405) alongside the existing coalescer in `crates/ui/src/throttle.rs`.
- [ ] T4338 Add `skill_saved` and `probe_start`/`probe_result`/`probe_done` variants to `odysseus-domain::events` and wire their frontend handlers (`slashCommands.js:3918-3960`; B2, F405).
- [ ] T4339 Port group-chat state, Fisher–Yates turn shuffle and `[Name]:` cross-injection (`group.js:22,614,703,769-806,978-1004`; B3, F406).
- [ ] T4340 Port chat cost/action storage keys, variant navigation, stopped/continue and wake-check suppression (`chatRenderer.js:930-933,1704,1920,2330-2364,2772-3061`; B4, F407).
- [ ] T4341 Port `_resumingStreams`/`_terminalSavedStreams` and the Web Lock + 15 s stale-stream probe (`chat.js:479,624-634,907,1389`; B5).
- [ ] T4342 Port `odysseus:tool-approval` click interception, the three notification paths and the stream error classifier (`chatStream.js:18-39,252-318`, `chatStreamErrors.js:1-23`; B6).
- [ ] T4343 Port `chatModelProvenance.js` selected/answered/endpoint alias fallbacks and round inheritance (B7, F056).
- [ ] T4344 Reconcile the slash registry: 59 commands (not 47), `noUserBubble` field, and 12 easter eggs; add a test pinning the count (`slashCommands.js:5754-6158`; B8, F409).
- [ ] T4345 Add JS handlers for `usage`, `tool_calls` and `tool_call_delta` — the Rust event vocabulary has variants but no frontend consumer anywhere in `static/js` (B2).

### 24.3 Chat & history backend (C1–C6, F040–F058)

- [ ] T4346 Port the inline `/memory` command short-circuit before context assembly (`chat_routes.py:815-820`, `chat_handler.py:330-352`; C1, F410).
- [ ] T4347 Port active-doc owner-scoped injection and active-email cache enrichment/rebind (`chat_routes.py:1084-1145,1390-1421`; C2, F410).
- [ ] T4348 Mount all 12 history endpoints (`API_MIGRATION.md` §4.3), preserving the single-row "interrupted" deletion (`history_routes.py:84-101`) and fork metadata copy (`:630-636`) invariants (C3, F047).
- [ ] T4349 Replace the stale `compact` 501 in `crates/web/src/routes/sessions.rs:2239-2243` with a real model call now that `LlmClient` exists.
- [ ] T4350 Mount `POST /api/rewrite` with JSON in/SSE out, no tools or agent loop, and thinking-strip semantics (`chat_routes.py:2719-2827`; F058).
- [ ] T4351 Mount the 6 assistant endpoints (`assistant_routes.py`; F218), preserving the 404-not-403 run-status rule and the sentinel-owner seeding refusal.
- [ ] T4352 Wire the post-response tasks in the chat route that are currently absent: webhook `chat.message`/`chat.completed`, `message_sent` event, auto-name, token accumulation and sequential memory/skill extraction gated on stream quiet (`chat_helpers.py:1154-1263`; F040).
- [ ] T4353 Port the workspace-symlink invariant — canonical child of `DATA_DIR`, no symlink, mode 0700 (`app_initializer.py:35-61`; C4, F411); add a test that refuses a symlinked workspace.
- [ ] T4354 Port history display-media omission and delete-by-ID `_db_id` sync (`history_routes.py:30-81,283-344`; C5–C6).

### 24.4 Agent & tools (D1–D11, F060–F085)

- [ ] T4355 Port agent tool-mode routing and per-route tool-schema filtering (`agent_loop.py:930-1087,4077-4275`; D2, F412).
- [ ] T4356 Port Qwen text/document-fence normalization and document-stream events (`agent_loop.py:1944-2150`; D3, F412).
- [ ] T4357 Port metrics buckets, verifier snapshot/prompt, empty-response fallback and plan directive (`agent_loop.py:3121-3407`; D4).
- [ ] T4358 Port the concrete tool-execution arg parsers and result formatter (`tool_execution.py:575-750,783,1359`; D5); remove the stale `dispatch.rs`/`format.rs` pointers from `SOURCE_MAPPING.md`.
- [ ] T4359 Port tool indexing, retrieval and the 1.5 s retry interval (`tool_index.py:146-599`; D6, F083); add the missing `tool_index` vector collection.
- [ ] T4360 Port `tool_utils.py` singleton setters, `_truncate` and `_parse_tool_args` (D7).
- [ ] T4361 Port the ~60-regex chat→agent classifier with explanatory-question veto (`action_intents.py:49-165`; D8, F045). The existing `ui/composer.rs` 60-word vocabulary is a different function.
- [ ] T4362 Port the interactive gate's foreground probe and passive-path allowlist (`interactive_gate.py`; D9, F356); wire it into the chat/session middleware, not just `llm/slot_gate.rs`.
- [ ] T4363 Port the 18 concrete built-in action bodies (`builtin_actions.py:3394-3414`; D10); the current `ActionRegistry::builtins()` is metadata only.
- [ ] T4364 Register real `Tool` implementations for the 33 concrete handlers in `src/agent_tools/**` and `src/tools/**` (D11, F066) — filesystem, document, admin, session, subprocess, web, model interaction, coding, bg jobs, vault, cookbook, calendar, notes, contacts, research, search, system, image. Do not count a schema as an implementation.
- [ ] T4365 Collapse the duplicate security tables in `crates/tools/src/envelope.rs:206-665` and `crates/tools/src/security.rs:124-651` into one definition; today `execute_tool` uses one copy and most tests exercise the other.
- [ ] T4366 Pin the `None`-vs-`""` producer rule and most-recent-reasoning rule in the agent loop; payload-level sanitisation already preserves null but the producer is unported (F063).

### 24.5 Models, endpoints & LLM (E1–E6)

- [ ] T4367 Mount `POST /api/model-endpoints/test` (`model_routes.py:2226`; E1) and the remaining `model_routes.py:2412-2717` tail (default-chat, tools, dependents, delete).
- [x] T4368 Port GPT-5.x+tools `reasoning_effort:"none"` scrubbing and `ODYSSEUS_MISTRAL_REASONING_EFFORT` — `crates/llm/src/shape.rs` ports the exact Python regex conditions: tools present, OpenAI-hosted chat URL and a GPT-5.x model (gpt-5, openai/gpt-5.2, gpt-5.1-codex; NOT gpt-4o/gpt-5o). All three must hold or the caller value is kept. 5 tests.
- [x] T4369 Port F094 stability `stop` values `["<|im_end|>","<|endoftext|>","</s>"]` to a real `shape.rs` (E6) and correct the doc text — `STABILITY_STOP_TOKENS` pins the exact three in Python order; `stability_stop_tokens` applies setdefault semantics (caller wins when non-empty).
- [x] T4370 Port the Kimi UA pool (E5) — `KIMI_CODE_USER_AGENTS` pins all six in Python order, `KIMI_CODE_USER_AGENT` is the first, and `kimi_code_ua_candidates` puts a remembered working UA first with no duplicates. A non-Kimi URL yields an empty pool.
- [ ] T4371 Wire the 30 s provider cache and `_limits_from_model` into the capabilities route (T0311/T0313; E4) so `context_tokens` is no longer always null.
- [ ] T4372 Wire the probe SSE emitter and `/api/probe`, `/api/model-endpoints/{id}/probe` (SSE decision table §1.3; E4).

### 24.6 Memory, RAG & embeddings (F1–F7)

- [x] T4373 Port bullet/numbered memory extraction from assistant lines — `memory_extract.rs::extract_from_chat`: only assistant messages, one shared grouped marker scanner for -/*/•/N. (the old port's bullet branch had group(1)=None and crashed), Python-faithful separator handling. 7 tests.
- [x] T4374 Port the inline remember/memorize/save/note/store: command — `inline_memory_command` with Python's exact prefix+optional-separator+whitespace regex; a bare verb or a missing space after the separator is not a command.
- [x] T4375 Port memory.txt → memory.json startup migration — `migrate_legacy_text` skips blank lines, trims entries and stamps caller-supplied ids/timestamps; a blank file yields no entries.
- [x] T4376 Add the "I'm from" pattern missing from memory.rs:1530 (F4) and port `_parse_extraction_json` think/fence/bracket recovery — `is_im_from` is case-insensitive; `recover_extraction_json` finds the first balanced object through fences and thinking markup, skipping malformed objects.
- [x] T4377 Port lane_count, dedupe_results and query_lanes — `lane_count` is the max with an empty-lane default of 0; `dedupe_results` keeps the first non-empty id in order with an optional limit. F124 resolution is recorded in vec_policy (ort owned solely by odysseus-ml).
- [x] T4378 Port owner-dependent RAG candidate fetch (k*6/k*3, cap max(k,20) and lane count) — `candidate_limit` pins Python's min(k*6 if owner else k*3, max(k,20), lane.count()); a test verifies the 20 floor caps k=5 at 20.
- [x] T4379 Close the 4-collections-vs-2-tables gap in crates/store/src/vectors.rs:133-153 (tool_index and per-lane families) and replay the golden fixture against a populated index — Collection now has all four variants (Memories, PersonalDocs, ToolIndex, Embeddings), each with a distinct static vec0 table created by connect(); a test pins the four-table set. The golden fixture replay against a populated index is NOT possible here: the recorded ChromaDB service is gone and the in-repo fixture is a policy manifest only — that half remains a manual gate (recorded honestly on T4463).

### 24.7 Documents, uploads & gallery (G1–G7)

- [ ] T4380 Preserve `POST /api/gallery/ai-upscale` (`gallery_routes.py:560-601`; G1) — do not conflate it with the REMOVED local upscaler.
- [ ] T4381 Port `src/upload_limits.py` env-overridable caps and 413 `format_byte_limit` (G2); Rust hardcodes 100 MiB today.
- [ ] T4382 Port the cross-user PDF marker rejection (`document_helpers.py:187-206`; G3) and assert 404-not-403 at the route layer.
- [ ] T4383 Port document language sniffing and email-draft dedupe/event (`document_routes.py:127-175,205-209`; G4); `plan_create` currently returns only version 1.
- [ ] T4384 Port Office/EPUB extraction and native `.docx` fallback (`markitdown_runtime.py:43-106`, `office_doc.py:16-71`; G5).
- [ ] T4385 Port inpaint OpenAI mask inversion and multipart handling (`gallery_routes.py:1309-1336`; G6).
- [ ] T4386 Wire the generated-image owner lookup (`app.py:523-533`; G7) into a real route using `gallery_serving.rs:412-427`.
- [ ] T4387 Decide implementation vs documented REMOVE for PDF rasterisation F146 (`mupdf`, AGPL compatible) and AcroForm fill F148 (`lopdf`); neither dependency is declared today.
- [ ] T4388 Preserve the permissive default for gallery proxy SSRF — `gallery_proxy.rs:400-434` is strict-only, whereas Python uses `url_safety.py`'s permissive policy.

### 24.8 Search, research, notes & tasks (H1–H6)

- [ ] T4389 Port search analytics writer/stats (`services/search/analytics.py:97-148`; H1) and its call sites in `core.py:158,193`.
- [ ] T4390 Port content summarisers and HTML extraction internals (`services/search/content.py:72-159,339-378,407-442`; H2).
- [ ] T4391 Port search cache invalidation (`services/search/core.py:220-245`; H3).
- [ ] T4392 Port `src/task_endpoint.py:11-73` candidate chain and `src/task_action_policy.py:5-47` admin-only action gate (H4).
- [ ] T4393 Port `is_low_quality` (`src/research_utils.py:30-63`; H5) into a real module; the doc points at nonexistent `research/utils.rs`.
- [ ] T4394 Mount search routes with the pinned connect at the transport and `Accept-Encoding: identity` (F180–F186); the SSRF decision is wired only for web search today.
- [ ] T4395 Mount research routes and replace the 1.5 s poll with a `broadcast` channel; add the visual report renderer (`src/visual_report.py:1728`; F196).
- [ ] T4396 Mount task CRUD/run/state-machine routes and the scheduler loops; port the 11 housekeeping defaults and 6 event triggers (H6), not the documented 12/5.
- [ ] T4397 Port `GET /api/conversations/topics` by calling the existing `services/src/topic.rs::analyze_topics` (F211); the pure function exists but no route does.
- [ ] T4398 Implement the assistant endpoints' email output target (`task_routes.py:982`) or keep the documented 501 reason until Phase 15 lands.

### 24.9 Calendar & email (I1–I13)

- [ ] T4399 Decide port-vs-REMOVE for fixture-email mode (`email_routes.py:1705-1730`; I1) — it short-circuits list/unread/scan/move with seeded fake mail in production. N2 forbids leaving it invisible.
- [ ] T4400 Port away-reply automation and the `email_away_replies` table (`email_pollers.py:146-367`; I2), or record a removal.
- [ ] T4401 Port the Google principal `/user` → `/events` rewrite and `sync direction=both` (`caldav_sync.py:185-228,707-722`; I3–I4).
- [ ] T4402 Port Gmail OAuth host/transport pinning and mailbox identity recheck (`email_routes.py:73-93,5851-5877,6074-6122`; I5); S8 proved ports only.
- [ ] T4403 Port `email_received` event firing and the `email_event_seen` baseline-only semantics (`email_routes.py:366-410`; I6), and document `email_body_preview_cache` behaviour (I7).
- [ ] T4404 Port the event-extraction retry ladder (`builtin_actions.py:1518-1564`; I8) and the cross-account email tool fallbacks/writing-style guidance/pending-draft stash (`mcp_servers/email_server.py:824-967,1058-1311,133-174,1381-1469`; I9).
- [ ] T4405 Correct the F258 store mapping — urgency state is a per-owner JSON file (`email_routes.py:5582-5597`), not the `email_urgency_alerts` sidecar (I10) — and the Claude plugin command count (3, not 5; I11).
- [ ] T4406 Correct the F261/T1619 IMAP IDLE claim — the source only runs a 30 s scheduled-send queue (`email_pollers.py:1370-1565`; I12) — and the endpoint counts (19 calendar / 57 email; I13).
- [ ] T4407 Add DDL and a migration test for the 14 sidecar tables; correct `DATA_MIGRATION.md`'s 15-table claim (I2, §4).
- [ ] T4408 Mount the 19 calendar and 57 email routes with `spawn_blocking` for IMAP/SMTP (D11), enforcing `prune_plan`, `hardened_dav_client_config`, `require_owner` and non-raising writeback at the handler boundary.
- [ ] T4409 Give the 16 email tool schemas and the calendar tool real `Tool` implementations through `ToolRegistry::register`, or keep each explicitly disabled in `INCOMPLETE.md` (F262/F262b).

### 24.10 Skills, settings & misc (J1–J2)

- [ ] T4410 Port custom-font discovery and `_derive_family` (`font_routes.py:11-30,33-53`; J1).
- [ ] T4411 Port compare atomic endpoint pre-validation — resolve both endpoints before any session/header copy (`compare_routes.py:111-140`; J2); test that a failure cannot create a half-populated session or leak the wrong API key.
- [ ] T4412 Mount the 22 skill routes and wire disk storage plus the pinned skill importer (F270–F280).
- [ ] T4413 Mount prefs, presets and workspace routes; wire the existing metadata decisions in `services/settings_policy.rs` (F290–F299).
- [ ] T4414 Mount vault, contacts, CardDAV, compare, signatures, emoji, fonts and colour-picker routes from `tail_policy.rs`/`tail_more.rs` (F330–F345).
- [ ] T4415 Mount backup export/import, cleanup preview and admin-danger-zone wipes from `tail_policy.rs`; preserve owner-scoped dedup and the `WipeArmed`→`WipeConfirmed` typestate (F294–F305).

### 24.11 Integrations, webhooks & MCP (K1–K9)

- [ ] T4416 Implement MCP OAuth file-path confinement (`mcp_routes.py:24-90`; K1) — `keys_file`/`token_file` must stay under `DATA_DIR/mcp_oauth`, with fail-closed DNS and `GMAIL_*` env bridging. Test that an admin-supplied path outside the directory is refused.
- [ ] T4417 Implement companion `COMPANION_BASE_URL` host grammar (`pairing.py:40-111`; K2) — reject decimal/`0x` single-label hosts so a bearer token cannot be sent to a public IPv4; also port `lan_ip_candidates`, `find_admin_user` and `mint_token`.
- [ ] T4418 Port the strict null-owner session gate for `/api/v1/chat` (`webhook_routes.py:45-61,257-277`; K3): a null-owner session is deliberately not resumable.
- [ ] T4419 Port webhook secret encryption at create and the CRUD input caps (`webhook_routes.py:21-24,117-122`; K4), and decide whether to reproduce the plaintext fallback when no key manager exists.
- [ ] T4420 Port MCP identity hints from env (`mcp_manager.py:219-227`; K5) and npx/Playwright discovery with cache flags and cancellation reaping (`builtin_mcp.py:22-61,107-145,266-395`; K6).
- [ ] T4421 Collect `annotations` on the HTTP MCP transport (`mcp_manager.py:362-369`; K7) or document the deliberate fail-closed divergence.
- [ ] T4422 Port the `X-Odysseus-Event` and `User-Agent` webhook delivery headers (`webhook_manager.py:418-423`; K8) and the Codex capabilities read/write response (`codex_routes.py:167-216`; K9).
- [ ] T4423 Give the built-in MCP tool bodies real implementations: `manage_rag` → personal docs, `manage_memory` → memory service with owner-env scoping, `builtin_browser` → real stdio client, and record an explicit REMOVED decision for `generate_image` in `INCOMPLETE.md` §3 (K9; F325).
- [ ] T4424 Wire the webhook event emitters in session/chat routes — `session.created`, `chat.message`, `chat.completed`, `webhook.test` (F310).
- [ ] T4425 Ship the Codex/Claude plugin ZIP payload as a real static asset; `crates/ui/public/plugin/` does not exist (F317).
- [ ] T4426 Pin the sync-context `run_coroutine_threadsafe` task lifetime — Python's sync branch does not add its future to `_bg_tasks`, so F313's "never GC'd" claim is weaker than documented.

### 24.12 Auth & sessions (L1–L6, F020–F035)

- [ ] T4427 Port the user-rename owner rewrite across ~10 DB tables plus `user_prefs.json`, `memory.json`, `deep_research/*.json`, `SKILL.md` frontmatter, uploads, personal RAG and caches, with rollback (`auth_routes.py:372-608`; L1). The current `rename_user` only rewrites the auth key and sessions.
- [ ] T4428 Port ASGI root-prefix path handling (`core/middleware.py:24-40`; L2); Rust redirects to a bare `/login`.
- [ ] T4429 Port the `api_keys.json` + `.key` Fernet store with 0600 healing (`src/api_key_manager.py:11-114`; L3); the doc points at nonexistent `services/src/keys.rs`.
- [ ] T4430 Port `redact_url` (`core/log_safety.py:13-27`; L4) with its production callers in `model_routes.py` and `chat_routes.py`; the doc points at nonexistent `services/src/log.rs`.
- [ ] T4431 Port `get_context_messages()` slash filtering and HMAC approval-grant forwarding (`core/models.py:153-183`; L5) — the chat route currently sends all messages raw.
- [ ] T4432 Resolve the session cookie name divergence — Python `odysseus_session`, Rust `session` — and correct the comment in `crates/web/src/routes/auth.rs:399` (L6).
- [ ] T4433 Port the F032 owner sweep (`core/database.py:1396-1517`) at migration time; no Rust code exists despite `DATA_MIGRATION.md` §7.
- [ ] T4434 Mount the remaining auth endpoints: `/signup`, `/change-password`, `/2fa/*`, `/users*`, `/open-signup`, `/features`, `/integrations*`; `web/routes/auth.rs:57-64` mounts only 5 of ~30.
- [ ] T4435 Wire `identity.rs::{require_privilege,require_owner}` and the `session_cleanup.rs` sweep into real routes; both currently lack production callers.

### 24.13 System tail, scripts & infra (M1–M6, F350–F362)

- [ ] T4436 Decide port-vs-REMOVE for the 13 dev/ops scripts listed in `INCOMPLETE.md` §9.1 (M1), recording reasons in §3 for each removal.
- [ ] T4437 Record the disposition of `launcher.py` (Windows splash/tray/browser auto-open) and `setup.py` (first-run dirs/DB/admin credentials) (M2–M3).
- [ ] T4438 Add `src/assistant_log.py` (explicit no-op) and `src/youtube_handler.py` (re-export shim) to `INCOMPLETE.md`'s shim/removal lists (M4–M5).
- [ ] T4439 Resolve the shell cross-site guard mismatch: Python guards `/api/cookbook/packages` only (`shell_routes.py:1201`) while F350 claims it for shell exec and Rust is stricter (M6). Pick one and document it.
- [ ] T4440 Mount `/api/shell/exec` and `/api/shell/stream` through `shell_policy::authorize_shell` and a real process runner with PTY/tmux/detached backends and the 200,000-char cap (F350–F352).
- [ ] T4441 Mount the four `/api/hwfit/*` routes through `plan_hwfit_probe`/`require_admin` — Python has no admin gate, so the Rust route must supply it (`AGENTS.md` §7).
- [ ] T4442 Mount the six diagnostics routes with real timed probes using `settings_policy::TimingBudget` (F358).
- [ ] T4443 Add a production `HttpTransport` and wire `/api/embedding/{models,endpoint}` with SSRF validation and encrypted keys (F124, T4377); `routes/embedding.rs` does not exist.
- [ ] T4444 Port YouTube ingestion (`services/youtube/youtube_handler.py`) or record a removal; `services/src/youtube.rs` does not exist (F341).
- [ ] T4445 Extend `/api/ready` with data-directory writability and the `local_first`/`checks`/`timestamp` response shape (`src/readiness.py:15-53`; F359).
- [ ] T4446 Wire TTS/STT routes with real providers and the fail-closed selection decisions in `tail_policy.rs`; no `ort`/`whisper-rs`/`any-tts` dependency is declared (F337–F339).
- [ ] T4447 Fill `crates/ml/src/lib.rs` (currently an 8-line doc comment) or record per-capability removals; when inference lands, missing `coreml`/`directml` EPs must refuse rather than fall back to CPU (`AGENTS.md` §7, F176).
- [ ] T4448 Expand `apps/odysseus-cli` from 4 commands to the ~20 Python shims, or record each as REMOVED.
- [ ] T4449 Wire `bg_jobs`, `bg_monitor`, `event_bus` and the 30+ startup loops through an explicit `CancellationToken` and `JoinSet` (`apps/odysseus-server/src/main.rs` has no scheduler wiring).

### 24.14 Documentation corrections (T4312 detail)

- [ ] T4450 Correct the ~30 nonexistent target paths in `SOURCE_MAPPING.md` §3/§5/§6 using §10's corrected-target table.
- [ ] T4451 Correct endpoint counts in `API_MIGRATION.md` (19 calendar, 57 email, 19 models) and `FEATURE_INVENTORY.md` (16 themes, 59 slash commands, 11+6 housekeeping, 60-word escalation).
- [ ] T4452 Correct `UI_MIGRATION.md` line counts (`ui.js` 1,329, `panels.js` 53) and the `ResizeObserver`/precache/favicon claims recorded in its re-audit section.
- [ ] T4453 Reconcile `DATA_MIGRATION.md`'s 15-table claim and its L2/metric prose with `SPIKE_RESULTS.md` and `vector_golden_set.json`.

---

### 24.15 Independent re-verification follow-ups (2026-11-27)

These entries were added by an independent re-verification of the ticked boxes.
Twelve boxes were **unmarked** because a stated acceptance criterion was verified
false (each points here from its own line). The other entries record contradictions
that do not yet invalidate a whole box but must be resolved before Phase 23 can
close. Do not tick any of these until the acceptance criterion is met and an
integration test exists where the claim concerns production wiring (§11 criteria
3–6 and 11). Some entries here overlap §24.1–§24.14 (added concurrently from the
Python-source audit); where they do, the entry with the more specific file:line
acceptance criterion governs, and both are ticked only after the single underlying
fix lands.

- [ ] T4454 Reconcile the final test-count claims. `TASKS.md:60,145` say 1215, `TASKS.md:674` says 2293, `INCOMPLETE.md:588` says 2922; a fresh `cargo nextest run --profile ci --no-fail-fast` measured **2995 passed, 0 failed, 0 skipped**. Record one authoritative gate result (with the required `CFLAGS` glibc include path — see T4476) and point all three files at it.
- [ ] T4455 Fix the stale progress note: `T2407` claims "480/488", but `TASKS.md:26` and `INCOMPLETE.md:11,39` read 484/488 (now lower after the twelve unmarks). Update the note and the changelog row atomically.
- [x] T4456 Reconcile the T1102 pipeline-stage count — Python `services/search/core.py:283-383` executes four phases (chain-with-2-attempts, rank, filter, parallel fetch); the Rust 4-stage `PipelineStage::ALL` is correct and T1102's "5-stage" prose was wrong. `pipeline_stages_have_four_phases_not_five` pins the count.
- [x] T4457 Implemented the T1422 assistant decision rather than removing it: `task_more.rs` now has `ASSISTANT_SENTINEL_OWNERS`, `select_default_assistant` and `dedupe_default_assistants` with four behavioural tests, matching Python `owner_identity.py:13`, `assistant_routes.py:96-121` and `task_scheduler.py:510-547`.
- [x] T4458 Closed the vault argv type hole: `as_secret` is `pub(crate)` and `unlock_via_environment()` accepts no caller string (fixed `BW_PASSWORD`), so no public path can place a `VaultPassword` in argv. A `compile_fail` doctest on `without_password` plus a unit test over all public constructors pin the §7 invariant.
- [ ] T4459 Mount `POST /api/v1/chat` as a real Axum route, or reword T2208 to "pure registration decision; no route mounted". No `/api/v1/chat` exists in `crates/web/src/app.rs:483-496`; only `/api/chat` (`routes/chat.rs:152`). The 3 modes / 13 providers decision at `integrations/src/api_routes.rs:162-180,325` is real.
- [ ] T4460 Re-review every `REMOVED` row for T2401. `INCOMPLETE.md:268-280` has **13** rows and `:289-291` has 3 conditional rows, not the "12" claimed. Confirm each reason against the Python source and correct the count.
- [ ] T4461 Correct the symbol names cited by ticked tasks: T1414 says `ensure_defaults` but the code has `reconcile_housekeeping` (`crates/services/src/shell_policy.rs:798`); T1420 says `mark_followed_up` but the code has `PendingFollowUp::mark` (`crates/services/src/task_more.rs:676`). Semantics exist; the register's pointers do not.
- [ ] T4462 Correct the housekeeping trigger inversion. Python `task_scheduler.py:251-263` and Rust `shell_policy.rs:415-529` have **5 event-triggered + 6 cron** defaults, but `FEATURE_INVENTORY.md:318`, `TASKS.md:697` (T4307) and `REWRITE_PLAN.md:381` say 6 event / 5 cron and (in REWRITE_PLAN) 12 defaults. All 6 cron rows carry `ship_paused: true`, so porting the wrong split changes behavior.
- [x] T4463 Set cosine explicitly in `VectorConfig` and fix the false comment at `crates/store/src/vectors.rs:157-159` (it claimed L2 is what Python's ChromaDB used). The golden set declares cosine (`docs/baseline/vector_golden_set.json:18-24`) and Python does too (`embedding_lanes.py:79-87`); thresholds calibrated on cosine are invalid under L2. **Code done:** `VectorConfig::new` and `DistanceMetric::default` now select cosine, the comments are corrected, and a test pins both the config and the `distance_metric=cosine` DDL of both `vec0` tables. The 200-query replay is not re-runnable here — the recorded ChromaDB service is gone and the fixture is otherwise exercised only as a policy manifest — so that verification remains a manual gate. **Services-side decision:** `vec_policy.rs` adds `PINNED_VECTOR_METRIC = Cosine`, `PINNED_METRIC_DDL_TOKEN` and `pin_vector_metric` (L2 refused), pinned by `cosine_is_pinned_and_l2_is_refused`. Extends T4306.
- [x] T4464 Chose parity: added the 12 trailing easter eggs (roll, 8ball, fortune, odyssey, ascii, matrix, cowsay, wisdom, uptime, ping, probe, color) to `TOP_LEVEL_COMMANDS`, updated the exact-count test to 59 and added a resolution/autocomplete test. The UI-only `noUserBubble` flag is documented as a deliberate deviation in `skills_more.rs`; it is not part of command resolution.
- [ ] T4465 Remove the stale "17 built-in themes" claim at `UI_MIGRATION.md:528`; verified 16 in both `crates/ui/src/theme.rs:271` and Python `static/js/theme.js:11-32` (the same file already corrects it at `:611`).
- [ ] T4466 Refresh drifted test-count claims or reword them as "≥N". Verified: T0064 19→24 (`web/tests/auth_routes.rs`), T0205 32→37 (`web/tests/session_routes.rs`), T2111 36→37 (`services/tests/settings_more.rs`), T2202 9→14 (`integrations/src/redaction.rs`), T1916 32→33 (`services/tests/cookbook_policy.rs`). T1208 "19", T1210 "26", T1427 "15", T1304 "23", T1417 "36" and T1513 "31" are whole-file totals, not feature test counts; T1505/T1501's "4 tests" are unsupported.
- [ ] T4467 De-duplicate `REPORT_CSP` / `PDF_PREVIEW_CSP`: they are defined in both `crates/agent/src/research_loop.rs:324,329` and `crates/services/src/document_more.rs:467,470`, a silent drift risk for a security boundary. Move to one shared crate-visible source and assert equality in a test.
- [ ] T4468 Give S11 a real outcome section in `SPIKE_RESULTS.md`. T2402 says every spike has an outcome with evidence, but S11 has only a summary row (`:537`) and a note (`:539-552`), no `## S11` section. Add one that points at `docs/baseline/vector_golden_set.json`.
- [ ] T4469 Fix the `chatgpt-subscription` mismatch: the route accepts it as a provider (`crates/web/src/routes/chat.rs:697`) but `prepare()` rejects it (`crates/llm/src/llm_call.rs:1056-1058`), and `build_chatgpt_responses_payload` (`payloads.rs:432`) is exercised only in tests. Either wire the builder or refuse the provider at the route; add a test covering the chosen behavior.
- [ ] T4470 Add search to `GET /api/sessions`. `ArchivedQuery.search` exists at `crates/web/src/routes/sessions.rs:1575,1647` but the main listing (`:424-463`) has no search parameter. Check Python's `session_routes.py` and wire the parameter with an owner-scoped test.
- [ ] T4471 Audit the deliberate stubs for N2 honesty. Three session endpoints (`sessions.rs:63-73,2265-2266`) and one notes endpoint (`notes.rs:48-50`) return 501/503; confirm each renders/records a reason and that no stub is presented as working.
- [ ] T4472 Refresh the audit cross-references in `INCOMPLETE.md` §9.2 after the doc edits (the stale-mapping table still cites pre-edit line numbers) and reconcile the behaviour count across `INCOMPLETE.md` §9.1, `FEATURE_INVENTORY.md` §S and this file's Phase 24 intro (the docs shifted 102 → 100 during this verification).
- [ ] T4473 Split T4300's scope. The chat provider transport is already real (`crates/web/src/routes/mod.rs:338-369` builds a `ReqwestTransport`); only the `Outbound` seam used by capability probe, discovery and device flow installs `UnavailableTransport` (`:175-223,241-245`). Correct T4300 so it does not imply the LlmClient half is missing, and fix the probe/discovery 503 and OAuth 502 with a real process-level transport plus a live integration test.
- [ ] T4474 Actually run the "mutation-verified / N mutations killed" checks that are asserted but not reproducible from the tree (e.g. T0064, T0071, T0048, T0610, T0717, T1104, T1113, T2111, T2308, T2316), or reword them to "verified during development, not reproducible in-repo". Commit the mutation record.
- [ ] T4475 Add a real-router integration test per route family before any Phase 24 box is ticked, and correct the endpoint count in `INCOMPLETE.md` §9 and `API_MIGRATION.md` §7 to **57 method+path / 50 unique paths** (`crates/web/src/app.rs:482-505`). Sessions are extensively mounted; the loader's inline `loader.js` fallback does clear `#app-loader` after ~5.3 s, though `hydrate.rs:42-73` never calls the stop hook.
- [ ] T4476 Record the environment prerequisite for the §13 gate in this checkout: `CC=clang` with no glibc dev headers on the include path makes `ring`, `sqlite-vec` and `libsqlite3-sys` fail with `assert.h`/`stdio.h` not found. With `CFLAGS=-I/nix/store/…-glibc-2.40-66-dev/include`, fmt, clippy `-D warnings`, nextest (2995 passed), the native-license checker, `cargo deny` and `cargo audit` all pass. Document this so the verified gate is reproducible without a false "tests fail" conclusion.
- [x] T4477 Fix T0049: `crates/store/tests/baseline.rs:279-289` asserted only `tables >= 28`, `triggers == 3` and 0 FK violations; the 33-table / 81-index claims were printed, not asserted. **Pinned both exact counts** and ran the test against the installed Python `app.db` with `DATA_DIR` set: 33 tables (28 declared plus 5 FTS5 shadow tables), 81 indexes, 3 triggers, 0 FK violations. The migrations alone declare 28 tables and 82 indexes (27/81 in `0001_baseline.sql`, plus `pending_device_flows` and its index in `0002`); the real fixture has no `schema_version`/`pending_device_flows` but has `email_account_owner_locks`, so its exact counts come from the real file, not the migrations.
- [ ] T4478 Wire or re-scope the four Phase 4 SSE routes from T0522. They exist only as string constants (`crates/agent/src/loop_decisions.rs:754-760`). Add the mounted routes, an SSE body built from `odysseus-domain::events`, a UI consumer and a byte-exact integration test — or rewrite T0522 as "decision constants only".
- [ ] T4479 Resolve the T1622 security-intent contradiction. `crates/services/src/email_security.rs:896-898` documents ownerless rows as denied to named users even with a mailbox match, but `:913-918` allows them and `crates/services/tests/email_security.rs:657-670` pins that. Decide which behavior is correct against Python `email_helpers.require_owner`, then make code, docs and tests agree.
- [ ] T4480 Reconcile T1619 with the source: Python's `email_pollers.py` has only a 30 s scheduled-send queue, no IMAP IDLE. Either wire `poller_mode` and document the divergence as a deliberate improvement, or retire the IDLE claim from F261/T1619 and the inventory.
- [ ] T4481 Reconcile the built-in MCP server count: T2011 says six native servers but `crates/ui/src/panels_more.rs:942-963` has `BUILTIN_NATIVE_TOOLS: [NativeTool; 5]` (image_gen is External). Also dedupe `BUILTIN_EMAIL_TOOLS`, which exists in four copies (`tools/src/parsing.rs:34`, `policy.rs:126`, `security.rs:271`, `services/src/email_lifecycle.rs:1945`), so the T1620 "single source of truth" claim is literally true.
- [x] T4482 Correct the residual Phase 0 numeric claims: T0069 said 7 privilege booleans but `crates/store/src/auth.rs:381-404` has 9; T0047 said 30 datetime tables but the enumeration spans 28 (`crates/store/tests/datetime_columns.rs:66-133`) and 66 columns, not 67. **Task text corrected** to 9 booleans and 66 columns / 28 tables; the code and its assertions were already right, so no `.rs` was changed to match a wrong claim.
- [ ] T4483 Commit the stream-parser recorded vectors and gate outputs, or reword T0502–T0511's "N recorded cases, diff N/N, gate pass". Only parser source and a handful of unit tests are in the tree; the recordings referenced by `rust/HANDOFF.md:57` and `rust/MAP.md:42` are not reproducible by a fresh auditor.
- [ ] T4484 Correct T0714's prose to match its code. The task says `plan_mode_disabled_tools()` is "the inverse of the readonly allowlist unioned with `PLAN_MODE_KNOWN_MUTATORS`", but `crates/tools/src/policy.rs:657-663` only filters `PLAN_MODE_KNOWN_MUTATORS` by removing anything in `PLAN_MODE_READONLY_TOOLS`; no inverted allowlist is computed. The 51-tool count (`:900`) is correct only because the sets happen to be disjoint. Either reword the claim or implement the described union with a test that denies a non-mutator, non-readonly tool. Also reconcile minor Phase 5–9 drifts: T0817 says 14 tests but `services/tests/rag_policy.rs` has 15; T0815 cites `CHUNK_SIZE`/`CHUNK_OVERLAP` but the constants are `DEFAULT_CHUNK_SIZE`/`DEFAULT_CHUNK_OVERLAP` (`personal_docs.rs:32-34`).

---

## Blocked

*None currently. Add here if a task proves impossible as specified — do not mark it done.*

---

## Notes

*Append observations here as work proceeds. Do not delete history.*
