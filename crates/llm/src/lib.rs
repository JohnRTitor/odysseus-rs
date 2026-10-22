//! LLM provider adapters, streaming parsers, and the fallback router.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos, DB access, agent logic
//!
//! Violating this is an architectural defect, not a style preference.
//!
//! # What lives here today
//!
//! The crate holds the **pure request-shaping** half of the provider layer, ported
//! from Python's `src/llm_core.py`:
//!
//! * [`payloads`] — the four provider request bodies (Anthropic, OpenAI-compatible,
//!   Ollama, `ChatGPT` Responses) plus the model gates that decide whether a
//!   provider will accept a request at all (`temperature`, `max_tokens`).
//! * [`cache_affinity`] — the llama.cpp slot-affinity hint and the
//!   "is this endpoint self-hosted?" decision that keeps those hints away from
//!   strict cloud APIs.
//!
//! Everything here is a pure function of its arguments: no network, no clock, no
//! database. That is deliberate — the Python versions of these helpers sit behind
//! `httpx` calls and a SQLAlchemy session, and every one of their behaviours that
//! is worth keeping is a pure decision that can be asserted exactly.

#![deny(missing_docs)]

pub mod cache_affinity;
pub mod payloads;
