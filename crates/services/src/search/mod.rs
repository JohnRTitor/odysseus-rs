//! Pure helpers for the search subsystem.
//!
//! `SOURCE_MAPPING.md` maps `services/search/ranking.py` here. Only the pure
//! scoring half is ported; the HTTP-facing search service and the provider
//! adapters live elsewhere.

pub mod ranking;

/// Pure search provider and extraction decisions.
pub mod more;
