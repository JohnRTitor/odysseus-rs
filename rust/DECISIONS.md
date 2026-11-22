# rust/DECISIONS.md — port decisions

These ADRs supplement the twelve locked decisions in `REWRITE_PLAN.md` §4. They
are numbered in order and are never renumbered. `MAP.md` indexes them.

## ADR-001: rust-anything is an oracle and gate, not a runtime dependency

Status: accepted (2026-11-22)

Context: `rust-anything`'s whole-app flow puts a Rust front door before the
live Python app and uses PyO3 shadows per unit. This repository already has a
mature hand-built Axum/Leptos workspace (60+ commits at the time (1453 tests after the final validation)), and D1 says
Rust owns `:7000` with no proxy to Python. This host also has no Python
dependency environment: `python3` is a bare 3.14.7 without fastapi, httpx or
sqlalchemy. Static `analyze`, `bridge`, `record`, `diff` and `gate` do work for
stdlib-only units, and `record --inputs` can feed the real Python test inputs
into the cases file.

Decision: for each pure unit, create a throwaway PyO3 bridge **outside the
repository** (`/tmp/opencode/probe_*`), record Python behaviour into
`cases.jsonl`, implement the port in the existing workspace crate, point the
bridge's `port.rs` at that implementation, and require `diff` = N/N plus
`gate` pass before committing. The recorded cases are the oracle; the workspace
code is the only shipped Rust.

Consequences: no `pyo3` (or any Python reference) in any `Cargo.toml` in this
repository; the bridges are disposable and must be re-created after a reboot;
behaviour changes in the Python source require a fresh `record`, which `rust-anything
map --check` reports. Generated no-op cases are not sufficient — real inputs
from the Python test suite must be added with `--inputs`, or a stub can pass.

## ADR-002: No front door, no fallback (reaffirms D1)

Status: accepted (2026-11-22)

Context: the skill's `app front-door` and `app lift` steps assume a fallback
path to the original server. D1 explicitly rejects proxying to Python, and a
fallback would also be impossible here without installing the full Python
environment.

Decision: do not create `rust/app`, do not record HTTP app cases against the
Python server, and do not add kill switches. The Rust workspace is the app;
unported controls render disabled with a reason (`REWRITE_PLAN.md` §9).

Consequences: `app replay`/`app lift` are not used; correctness for a unit is
its recorded cases plus the workspace's own integration tests. Phase 23 remains
gated on `INCOMPLETE.md` being empty.

## ADR-003: Hand-rolled scanners for think-markup cleanup

Status: accepted (2026-11-22)

Context: `src/text_helpers.py` uses patterns with lookahead and IGNORECASE, and
its own history includes two ReDoS regressions from lazy `<think>.*?</think>`
rescans. Adding `regex` would not support lookaround; `fancy-regex` would be a
new dependency for patterns that are ASCII literals plus a bounded attribute
scan. The Python's fix is already a forward-only scanner.

Decision: implement the think/Gemma/Qwen/reasoning-prose parsing in
`odysseus-domain` with hand-written linear scanners. Reproduce CPython's four
documented `re.IGNORECASE` non-ASCII folds explicitly.

Consequences: no new regex dependency; linearity is structural; the flood cases
from the Python tests are pinned in Rust tests. Any future pattern added to this
module needs the same treatment, not a regex shortcut.

## ADR-004: Fix advisories by upgrading; document only informational ignores

Status: accepted (2026-11-22)

Context: `cargo deny check advisories licenses bans` and `cargo audit` failed on
the resolved graph: vulnerable versions of rustls, rustls-webpki, webpki-roots,
ctutils, tokio and bundled SQLite, plus two informational `unmaintained`
notices (paste, proc-macro-error2) pulled transitively by Leptos with no safe
upgrade. `deny.toml` previously had no ignores by policy.

Decision: upgrade the vulnerable crates to their patched versions (including
`rusqlite` 0.40 → 0.42 so bundled SQLite moves from 0.38 to 0.40), allow the two
permissive licences that the rustls chain introduces (ISC,
CDLA-Permissive-2.0) with rationale, record ring's vendored native code and
licence in `tools/native-deps.toml`, and add exactly two `ignore` entries for
the informational unmaintained notices with reasons.

Consequences: `cargo deny` and the native-licence checker pass; `cargo audit`
passes with two allowed warnings. Adding any other ignore — especially for a
real vulnerability — is a policy violation. `deny.toml` and `native-deps.toml`
state this explicitly.

## ADR-005: Record the real `llm_core` through a transport-only adapter

Status: accepted (2026-11-22)

Context: `src/llm_core.py` cannot be imported on this host: `fastapi`,
`httpx` and friends are not installed for the available interpreter. The
plan originally proposed copying the parser functions into a stdlib shim,
but that would make the shim — not the upstream code — the oracle. It turns
out the dependencies only need to exist at **import time**: a two-line
`fastapi.HTTPException` stub in `/tmp/opencode/pystub`, plus a `PYTHONPATH`
built from the already-built Nix `python3.14-*` site-packages, imports the
real `src/llm_core` successfully. No package is installed and nothing is
added to the Rust workspace.

Decision: for httpx-coupled units, write a small adapter in
`/tmp/opencode/oracle_repo/` that injects the **same fake HTTP client the
Python test suite uses**, calls the real upstream function, and returns its
emitted chunks as a list. `rust-anything bridge`/`record` then run against
that adapter with `PYTHONPATH` exported in the calling shell. The adapter
must contain no parsing logic — only transport fake + async-to-list
adaptation — and its output must be checked against the Python tests'
documented expectations before the first record. Only the transport is
faked; every decision being recorded is upstream's.

Consequences: T0502's 33 cases come from the real `_stream_llm_inner`, so a
change to the Python source is detectable by `rust-anything map --check`.
The adapter and PYTHONPATH are ephemeral `/tmp` setup, documented in
`HANDOFF.md` and reproducible. Generated no-op cases were disabled with
`--count 0` for this unit because the adapter's own test helper (`delta_text`)
raises on non-string traps; every recorded case is a real SSE vector.

## ADR-006: Mutating functions need an adapter that returns their mutation

Status: accepted (2026-11-22)

Context: `src/index_walk.py::prune_index_dirs(dirs)` mutates its argument in
place and returns `None`. When rust-anything recorded the direct function, all
four generated cases had `ok: null` — an implementation that did nothing
would have matched them and passed `gate`. A recorded case set that a stub can
satisfy is not a specification.

Decision: when a source function communicates through mutation (in-place list
edits, filling an output parameter, callbacks), write a tiny adapter in the
throwaway oracle repo that copies the input, calls the real function, and
returns the mutated value. Bridge and record the adapter, not the mutating
function. State this in the unit's report so the next session knows why the
adapter exists.

Consequences: every recorded case for such functions now observes the
mutation. The adapter contains no parsing/policy logic — only the mutation
observation — so the oracle is still the upstream function. The same rule
applies to any future `set_*`/`sort`/`populate` style API encountered during
the port.
