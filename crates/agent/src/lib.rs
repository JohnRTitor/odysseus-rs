//! The agent loop, tool selection, sealed approvals, and context budgets.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos, HTTP types
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod approval_scopes;
pub mod budget;
pub mod compaction;
pub mod context;
pub mod goal;
pub mod loop_breaker;
pub mod loop_helpers;
pub mod nudge;
pub mod prompt_security;
pub mod speculative;
pub mod verifier;

pub mod research_loop;

/// Pure agent-loop phase and route decisions.
pub mod loop_decisions;

pub mod agent_tools;

pub mod loop_more;
