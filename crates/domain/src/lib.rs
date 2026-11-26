//! Pure domain types, the SSE event vocabulary, and errors. Has no IO and depends on nothing internal.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: anything with IO, any framework
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod attachments;
pub mod constants;
pub mod error;
pub mod events;
pub mod identity;
pub mod thinking;
pub mod time;

/// Pure gallery dedupe, tagging and proxy registration decisions.
pub mod gallery_policy;

/// Pure gallery serving and disabled-endpoint decisions.
pub mod gallery_serving;

/// Pure image proxy and editor decisions.
pub mod gallery_proxy;

pub mod gallery_extra;
