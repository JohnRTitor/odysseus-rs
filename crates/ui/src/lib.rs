//! The Leptos frontend: components, routes, and client state.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: rusqlite, reqwest, SQL, raw SQL
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod app;
pub mod models;
pub mod pwa;
pub mod sessions;
pub mod theme;

#[cfg(feature = "hydrate")]
mod hydrate;

pub use {
    app::{App, Head, Nonce, PREPAINT_SCRIPT},
    models::{
        FAVOURITES_STORAGE_KEY, Favourites, MODEL_PICKER_DISABLED_REASON, ModelEntry, ModelId,
        ModelPicker, NOT_BUILT_MODELS, favourites_from_json, favourites_to_json,
    },
    pwa::{MANIFEST_URL, SERVICE_WORKER_SCOPE, SERVICE_WORKER_URL},
    sessions::{
        FOLDER_MAX_VISIBLE, HISTORY_DISPLAY_CHAR_LIMIT, HISTORY_DISPLAY_TAIL_CHARS,
        HISTORY_PAGE_LIMIT_DESKTOP, HISTORY_PAGE_LIMIT_MOBILE, INCOGNITO_STORAGE_KEY,
        SIDEBAR_MAX_VISIBLE, SessionGateway, SessionsPage,
    },
    theme::{SyntaxVars, THEMES, Theme, syntax_vars, theme},
};
