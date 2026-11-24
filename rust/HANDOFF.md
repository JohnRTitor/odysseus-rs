# rust/HANDOFF.md — session handoff

**Date:** 2026-11-24
**Load next:** the `rust-anything` skill, then read `rust/MAP.md` and this file.

**Reconciled 2026-11-24:** commit `415e6e5` ported `src/tool_parsing.py`
manually into `crates/tools/src/parsing.rs` (all 8 ordered patterns, shared
fence decision, forward-only scanners, 9 literal Python-derived tests; 45/45
crate tests pass, clippy `-D warnings` clean). The orchestrator explicitly
dropped rust-anything for that unit, so there is **no bridge crate, no
`cases.jsonl` and no `gate` result** for it — the Rust tests are its proof.
T0603–T0606 and T0620 are now ticked; TASKS.md/`INCOMPLETE.md`/
`FEATURE_INVENTORY.md`/`MAP.md` were reconciled in the follow-up commit.
F067/F068/F069 are **PARTIAL**, not IMPLEMENTED: no production caller exists
(Python calls the parser from `agent_loop.py:2983` and strips in the cleanup
paths; the Rust agent loop T0513 / SSE surface T0522 do not exist).

## Where the port stands

- The hand-built workspace is the app; no Python proxy or fallback exists.
- Phase 4 wire parsing is complete: five provider parsers, the degenerate
  guard, Harmony router, fallback chain/notice/eligibility — all gated from
  the real Python via the ADR-005 adapters. The guard and router are wired
  into the parsers that use them upstream (OpenAI-compatible, Ollama,
  Responses); Anthropic and native Ollama deliberately do not use all of them.
- Several parallel waves added SSRF policy, identity/time, TLS decision,
  approval scopes, presets, compaction helpers, tool policy/security, request
  models, exception payloads, topic analysis, attachment refs, reminder
  personas, index-walk pruning and the goal prompt. Every port has recorded
  cases, `diff` N/N and `gate` pass.
- **2798 recorded Python cases across 28 gated ports.** All helpers are
  unwired until T0522 (SSE route) and the agent loop; no Python dependency in
  any workspace manifest.
- Bridge crates live in `/tmp/opencode/probe_*`; they are not committed and
  will disappear on reboot. `rust/PORT_MAP.md` is the generated measured state.

## Validation recipe (this host)

The pinned toolchain is in the Nix store but `rustup` is absent, and the
default `cargo` on PATH is 1.99.1 (whose clippy finds pre-existing lints the
1.98.1-pinned code does not have). Use:

```sh
source /tmp/opencode/rust-env.sh   # cargo/rustfmt/clippy 1.98.1 + CC=gcc
cd /home/masum/Dev-Environment/Rust/odysseus-rs
cargo fmt -- --config imports_granularity=One,unstable_features=true
cargo clippy --all-targets --all-features -- -D warnings
cargo nextest run --profile ci
cargo run --manifest-path tools/check-sys-licenses/Cargo.toml
cargo deny check advisories licenses bans && cargo audit
git diff --exit-code
```

Last full run: clippy clean, **1460/1460 tests**, native-licence check OK,
deny OK, audit passes with 2 allowed unmaintained warnings.

To record an httpx-coupled unit (ADR-005), export before calling `record`:
```sh
export PYTHONPATH="/tmp/opencode/pystub:/tmp/opencode/oracle_repo:$(find /nix/store -maxdepth 1 -type d -name '*python3.14-*' | grep -v '\.drv' | sed 's#$#/lib/python3.14/site-packages#' | tr '\n' ':')"
```
`/tmp/opencode/pystub/fastapi.py` provides only `HTTPException`.

For a component gate, run the rust-anything CLI from a shell that has sourced
the same env (the MCP server's PATH has no cargo):

```sh
rust-anything build /tmp/opencode/probe_<unit>   # rebuild after ANY workspace edit
rust-anything diff /tmp/opencode/probe_<unit>
rust-anything gate /tmp/opencode/probe_<unit>
```

## Next unit

Proposed next unit (2026-11-24, awaiting go-ahead): `src/tool_approvals.py` →
T0706–T0710, the one-shot sealed approval digest and store. It has no Rust
implementation yet, a real Python suite (`test_tool_approvals.py` plus the
task/frontend scope suites), and is a §7 security invariant. It is the natural
companion to the Phase 5 parser while Phase 6 ships atomically with Phase 5.
`src/tool_utils.py` (`_truncate` / `_parse_tool_args`, near T0608) is a smaller
fallback. `src/action_intents.py` stays deferred pending the `fancy-regex`
decision in `MAP.md` §Open questions.

Pick the lowest next item in `TASKS.md` whose dependencies exist and which has
a stdlib-only Python source, then repeat: `bridge` into `/tmp`, `record` with
`--inputs` built from the Python test suite, implement in the mapped workspace
crate, point `port.rs` at it, `diff`/`gate`, update `TASKS.md` + `INCOMPLETE.md`,
commit. All five provider wire parsers are done (T0502, T0503, T0504, T0505, T0506).
Wave A is complete: five provider wire parsers (T0502–T0506), the degenerate
guard (T0508), Harmony router (T0507), fallback chain + notice + eligibility
(T0510–T0512). Subsequent parallel waves landed identity/time, TLS decisions,
approval scopes, SSRF policy, presets, compaction helpers, tool policy/security
and request models — 2798 recorded cases total. The guard is wired into the OpenAI-compatible and Responses parsers;
the router into the OpenAI-compatible and native Ollama parsers; Anthropic
uses neither, matching upstream. Next: T0522 (SSE route), where the fallback chain
and `<think>` helper get wired in. Do not expose streaming before then.

Parallel-work rule: workers own only their implementation file plus their
crate's `lib.rs`; never shared docs/manifests/git. Run the full validation
once, serially, after all workers finish. ADR-006 covers in-place-mutating
functions, whose mutations must be returned through a tiny adapter or a stub
passes the gate. The remaining deferral is `src/action_intents.py` (regex strategy).

## Known risks

- The Python app cannot run here (no interpreter/deps), so no end-to-end replay
  against the original is possible; recorded cases are the only oracle.
- No performance claim is supportable without `docs/baseline/` (N7). T0120 and
  T0123 remain blocked.
- The generated bridge cases include no real-world `<think>` inputs unless
  `--inputs` is supplied. Never gate on generated cases alone.
