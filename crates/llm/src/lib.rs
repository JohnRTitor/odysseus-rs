//! LLM provider adapters, streaming parsers, and the fallback router.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos, DB access, agent logic
//!
//! Violating this is an architectural defect, not a style preference.
//!
//! # What lives here today
//!
//! The crate holds the **request-shaping** half of the provider layer, ported
//! from Python's `src/llm_core.py`:
//!
//! * [`payloads`] — the four provider request bodies (Anthropic, OpenAI-compatible,
//!   Ollama, `ChatGPT` Responses) plus the model gates that decide whether a
//!   provider will accept a request at all (`temperature`, `max_tokens`,
//!   `stream_options`, `think`).
//! * [`cache_affinity`] — the llama.cpp slot-affinity hint and the
//!   "is this endpoint self-hosted?" decision that keeps those hints away from
//!   strict cloud APIs.
//! * [`sanitize`] — the message sanitiser and the system-message consolidation
//!   every request goes through.
//! * [`llm_call`] — the call layer: the retry wrapper, and the request that
//!   goes on the wire.
//! * [`slot_gate`] — the local-model priority gate: one local generation pipe,
//!   with the foreground chat ahead of the scheduled background work.
//! * [`cooldown`] — the dead-host cooldown: a host that fails to answer stops
//!   being asked for a while, so one unreachable upstream cannot jam the
//!   chat.
//! * [`response_cache`] — the response cache, keyed on the request *and* on
//!   a hashed credential identity, so one account's reply is never served
//!   under another's route.
//!
//! Everything here is a pure function of its arguments, or a call over an
//! **injected** transport: no network, no clock, no database. That is
//! deliberate — the Python versions of these helpers sit behind `httpx` calls
//! and a SQLAlchemy session, and every one of their behaviours that is
//! worth keeping is a pure decision that can be asserted exactly.
//!
//! The transport is a trait, for the reason `crates/web/src/routes/mod.rs`
//! gives: a test that reached the network would not be a test. The same seam
//! carries the clock, the backoff, the cooldown and the cache: a test drives
//! the whole machinery around a call without a network, without a wall clock
//! and without a sleep.
//!
//! The trait has a real implementation too — [`llm_call::ReqwestTransport`],
//! over `reqwest`'s blocking client, which `AGENTS.md` §8 sanctions for this
//! crate — so the production path is not a stub. It is a *blocking* client,
//! so the call belongs on a blocking task (`AGENTS.md` §6, D11).

#![deny(missing_docs)]

pub mod cache_affinity;
pub mod cooldown;
pub mod llm_call;
pub mod payloads;
pub mod response_cache;
pub mod sanitize;
pub mod slot_gate;
pub mod stream;
pub mod tls;

/// Request-shaping decisions from `llm_core.py`.
pub mod shape;
