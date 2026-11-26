//! External integrations: MCP, outbound webhooks, provider OAuth, device flows.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: axum, leptos, UI types
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod api_routes;
pub mod lifecycle;
pub mod mcp_flow;
pub mod mcp_policy;
pub mod redaction;
pub mod webhook_policy;

/// Pure integration security decisions.
pub mod security_ops;

pub mod api_more;
