//! Tool registry, schemas, implementations, and the execution envelope.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos, agent-loop control flow
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod approval;
pub mod envelope;
pub mod parsing;
pub mod path_guard;
pub mod policy;
pub mod registry;
pub mod replay;
pub mod schemas;
pub mod security;
pub mod selection;

pub mod tool_ops;
