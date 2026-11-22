# rust/HANDOFF.md — session handoff

**Date:** 2026-11-22
**Load next:** the `rust-anything` skill, then read `rust/MAP.md` and this file.

## Where the port stands

- The hand-built workspace is the app. Four commits landed this session:
  - `6bb00c6` non-streaming chat route (T0408–T0411) plus prior in-flight
    store/LLM alignment and the dependency upgrades;
  - `c37fe62` `src/text_helpers.py` → `odysseus-domain/src/thinking.rs`;
  - `c346972` `src/settings_scrub.py` → `odysseus-store/src/settings.rs`;
  - `ed6f2d4` `src/prompt_security.py` → `odysseus-agent/src/prompt_security.rs`;
  - next commit: `src/context_budget.py` → `odysseus-agent/src/budget.rs`.
- rust-anything ground truth: 225 + 290 + 350 + 129 + 39 + 26 + 27 + 25 + 19 + 18 + 51 + 41 + 43 + 43 + 20 = **1346 recorded cases**, each
  `diff` N/N and `gate` passed. The bridge crates live in `/tmp/opencode/probe_*`;
  they are not committed and will disappear on reboot. `rust/PORT_MAP.md` is
  the generated, measured state (regenerate with `rust-anything map . --crates
  <each probe dir> --write` from the Python repo).
- The three new helpers have **no production caller yet** — their consumer
  tasks (T0525 streaming renderer, T2100/T2101 settings API, T0803 context
  preface) do not exist. Their task boxes are deliberately still open; notes
  under those boxes explain why.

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

Last full run: clippy clean, **1343/1343 tests**, native-licence check OK,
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

Pick the lowest next item in `TASKS.md` whose dependencies exist and which has
a stdlib-only Python source, then repeat: `bridge` into `/tmp`, `record` with
`--inputs` built from the Python test suite, implement in the mapped workspace
crate, point `port.rs` at it, `diff`/`gate`, update `TASKS.md` + `INCOMPLETE.md`,
commit. All five provider wire parsers are done (T0502, T0503, T0504, T0505, T0506).
Wave A is complete: five provider wire parsers (T0502–T0506), the degenerate
guard (T0508) and Harmony router (T0507), plus fallback notice/eligibility
(T0511/T0512). A first parallel wave also landed attachment references,
reminder personas and index-walk pruning — each with its own recorded oracle
and gate, integrated serially. Next: T0510 (candidate walk), then T0522 (SSE
route), where the guard, router and `<think>` helper get wired into the
parsers. Do not expose streaming before that wiring exists.

Parallel-work rule: workers own only their implementation file plus their
crate's `lib.rs`; never shared docs/manifests/git. Run the full validation
once, serially, after all workers finish. ADR-006 covers in-place-mutating
functions, whose mutations must be returned through a tiny adapter or a stub
passes the gate. Defer `src/user_time.py`
(IANA tz decision) and `src/action_intents.py` (regex strategy) until ADRs exist.

## Known risks

- The Python app cannot run here (no interpreter/deps), so no end-to-end replay
  against the original is possible; recorded cases are the only oracle.
- No performance claim is supportable without `docs/baseline/` (N7). T0120 and
  T0123 remain blocked.
- The generated bridge cases include no real-world `<think>` inputs unless
  `--inputs` is supplied. Never gate on generated cases alone.
