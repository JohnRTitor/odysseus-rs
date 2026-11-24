# rust/MAP.md — whole-app port map

**Source:** `/home/masum/Dev-Environment/Python/odysseus` (APP_VERSION 1.0.3)
**Target:** this workspace (`crates/*`, `apps/*`)
**Last reconciled:** 2026-11-24 — T0603–T0606 + T0620 ticked; parsing port added below.

This file is the port's index, not a second source of truth. The decisions,
feature register and execution checklist already live in the repository root:

| Question | Authoritative file |
|---|---|
| Architecture, 24 phases, locked decisions D1–D12, DoD | `REWRITE_PLAN.md` |
| What is IMPLEMENTED / PARTIAL / UNIMPLEMENTED / REMOVED | `INCOMPLETE.md` |
| Next unchecked atomic unit | `TASKS.md` |
| Which Python file maps to which Rust crate | `SOURCE_MAPPING.md` |
| 493 endpoints and SSE strategy | `API_MIGRATION.md` |
| 829 Python tests → Rust tests | `TEST_MIGRATION.md` |
| Measured ground truth from `rust-anything analyze --whole-app` | `rust/PORT_MAP.md` (generated) |

## Decisions

The full ADRs are in `rust/DECISIONS.md`. The root plan's D1–D12 are inherited
unchanged; the ADRs below only record how rust-anything is used here.

| ADR | Decision |
|---|---|
| ADR-001 | rust-anything is a behavioural oracle/gate for pure units, not a runtime dependency |
| ADR-002 | No front door, no fallback to Python (reaffirms D1) |
| ADR-003 | Hand-rolled linear scanners instead of a regex crate for think-markup cleanup |
| ADR-004 | Dependency advisories are fixed by upgrading, with two documented informational ignores |
| ADR-005 | httpx-coupled units are recorded from the real `llm_core` through a transport-only adapter |
| ADR-006 | in-place-mutating functions need an adapter that returns the mutation, or a stub passes the gate |

## Units claimed and done

| Unit (source) | Gate | Cases | Workspace home | Wired into a caller? |
|---|---|---:|---|---|
| `src/text_helpers.py` | pass | 225/225 | `crates/domain/src/thinking.rs` | No — streaming renderer T0525 does not exist |
| `src/settings_scrub.py` | pass | 290/290 | `crates/store/src/settings.rs` | Yes — T2101/T2103; `/api/auth/settings` calls `scrub_settings` |
| `src/prompt_security.py` | pass | 350/350 | `crates/agent/src/prompt_security.rs` | No — context preface T0803 does not exist |
| `src/context_budget.py` | pass | 129/129 | `crates/agent/src/budget.rs` | No — agent loop T0800 does not exist |
| `src/llm_core.py` (OpenAI wire parser) | pass | 39/39 | `crates/llm/src/stream/openai.rs` | Yes — T0502; SSE route T0522 will call it |
| `src/llm_core.py` (Ollama NDJSON parser) | pass | 26/26 | `crates/llm/src/stream/ollama.rs` | Yes — T0505; SSE route T0522 will call it |
| `src/llm_core.py` (Anthropic block parser) | pass | 27/27 | `crates/llm/src/stream/anthropic.rs` | Yes — T0504; SSE route T0522 will call it |
| `src/llm_core.py` (ChatGPT Responses parser) | pass | 25/25 | `crates/llm/src/stream/chatgpt.rs` | Yes — T0506; SSE route T0522 will call it |
| `src/llm_core.py` (degenerate guard) | pass | 19/19 | `crates/llm/src/stream/guard.rs` | Yes — OpenAI-compatible + Responses parsers (`68f55a3`) |
| `src/llm_core.py` (Harmony router) | pass | 18/18 | `crates/llm/src/stream/harmony.rs` | Yes — OpenAI-compatible + native Ollama parsers (`68f55a3`) |
| `src/llm_core.py` (fallback chain + notice + eligibility) | pass | 71/71 (51+20) | `crates/llm/src/stream/fallback.rs` | Yes — T0510/T0511/T0512; SSE route T0522 will call it |
| `src/attachment_refs.py` | pass | 41/41 | `crates/domain/src/attachments.rs` | No — attachment routes not built |
| `src/reminder_personas.py` | pass | 43/43 | `crates/services/src/reminder_personas.rs` | No — reminder dispatch T1301 not built |
| `src/index_walk.py` | pass | 43/43 | `crates/services/src/walk.rs` | No — indexing callers not built |
| `core/exceptions.py` | pass | 28/28 | `crates/domain/src/error.rs` | No — HTTP status mapping not wired |
| `src/topic_analyzer.py` | pass | 41/41 | `crates/services/src/topic.rs` | No — topics route not built |
| `src/goal_based_extractor.py` | pass | 20/20 | `crates/agent/src/goal.rs` | No — deep research not built |
| `src/owner_identity.py` + `src/user_time.py` | pass | 68/68 + 93/93 | `crates/domain/src/{identity,time}.rs` | No — 19-zone IANA limit recorded |
| `src/tls_overrides.py` | pass | 212/212 | `crates/llm/src/tls.rs` | No — caller builds the real trust context |
| `src/tool_approval_scopes.py` | pass | 84/84 | `crates/agent/src/approval_scopes.rs` | No — approval flow not wired |
| `src/url_safety.py` + `src/url_security.py` | pass | 174/174 | `crates/services/src/net/ssrf.rs` | No — connect pinning not wired |
| `src/preset_manager.py` | pass | 46/46 | `crates/store/src/presets.rs` | No — no route or UI consumer for presets yet |
| `src/context_compactor.py` (pure helpers) | pass | 128/128 | `crates/agent/src/compaction.rs` | No — LLM-calling parts left for agent loop |
| `src/tool_policy.py` + `src/tool_security.py` | pass | 149/149 + 148/148 | `crates/tools/src/policy.rs` | No — tool execution not wired |
| `src/request_models.py` | pass | 179/179 | `crates/web/src/request_models.rs` | No — route extractors not wired |
| `src/task_scheduler.py` | pass | 82/82 | `crates/services/src/tasks.rs` + `crates/store/src/tasks.rs` | No — background loop/routes not wired |
| `src/tool_parsing.py` | **n/a — manual port** (the orchestrator dropped rust-anything for this unit on 2026-11-23) | n/a — 9 Rust unit tests; 45/45 crate tests pass; clippy `-D warnings` clean | `crates/tools/src/parsing.rs` | **No** — Python calls it from `agent_loop.py:2983` and strips at `:5007/:5425/:6328`; the Rust agent-loop round extraction (T0513) and SSE/chat surface (T0522) do not exist. F067/F068/F069 stay PARTIAL in `INCOMPLETE.md` §2.3a. |

The bridge crates used to record and gate these are **outside the repository**
(`/tmp/opencode/probe_*`). They are reproducible with
`rust-anything bridge <source repo> <unit> --out <dir>` and
`rust-anything record <dir> --inputs <cases>`; the committed Rust code has no
pyo3/Python dependency and never imports them. Their generated `cases.jsonl`
files are the recorded Python behaviour — regenerate them if the source moves.

No unit is currently claimed by another session. The next units in the
tool's suggested order are listed in `rust/PORT_MAP.md`; pick one whose target
crate and task box in `TASKS.md` are both identifiable, then claim it here with
`<session id> <date>` before starting.

**`PORT_MAP.md` is stale** (generated before the parallel waves; it still says
"6 of 149 units"). `MAP.md` and `HANDOFF.md` are the current human-readable
state; regenerate the measured map with `rust-anything map . --crates <probe
dirs> --write` before relying on its ordering. The parsing unit has no bridge
crate or recorded cases by design — it is gated by Rust tests only.

## Open questions

1. **IANA timezones (closed for the port).** `src/user_time.py` is ported and
   gated with a 19-zone table and disclosed DST limits. Choosing `jiff`/tzdb is
   now a future dependency/compatibility decision, not a precondition.
2. **Regex-heavy units.** `src/action_intents.py` has ~60 patterns with
   lookahead and `\b`. Either port via `fancy-regex` (research required) or
   hand-roll; do not silently substitute `regex`, whose lookaround support and
   Unicode classes differ from CPython's.
3. **Parallel-port workflow.** Leaf units with disjoint file ownership are ported by parallel workers (each owns its implementation file + crate `lib.rs`, never shared docs/manifests/git); the orchestrator integrates and commits serially, then runs one full validation. ADR-006 applies to mutating functions.
4. **Scope.** The source has 149 rust-anything units and 488 checklist tasks;
   one session ports a small number of components. Continue in `TASKS.md` order.

## Out of scope

Features marked REMOVED in `INCOMPLETE.md` §3 are not units to port. The Python
app stays as reference until Phase 23; nothing in this workspace calls it.
