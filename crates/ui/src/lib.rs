//! The Leptos frontend: components, routes, and client state.
//!
//! **Boundary** (see `AGENTS.md` §4 and `SOURCE_MAPPING.md` §9). This crate must
//! not import: rusqlite, reqwest, SQL, raw SQL
//!
//! Violating this is an architectural defect, not a style preference.

#![deny(missing_docs)]

pub mod app;
pub mod composer;
pub mod login;
pub mod markdown;
pub mod models;
pub mod pwa;
pub mod sessions;
pub mod stream_state;
pub mod theme;
pub mod throttle;
pub mod transcript;

#[cfg(feature = "hydrate")]
mod hydrate;

pub use {
    app::{App, Head, Nonce, PREPAINT_SCRIPT},
    markdown::{
        BrowserOnlyHelper, ContentBlock, ENSURE_KATEX, ENSURE_MERMAID, MODEL_ENDPOINT_BUTTON,
        OpenFence, RENDER_MATH, RENDER_MERMAID, SVGIFY_EMOJI, THINKING_EXPANSION, ThinkingBlocks,
        common_markdown_to_html, create_collapsible, describe_open_fence, extract_thinking_blocks,
        has_unclosed_think_tag, md_to_html, normalize_thinking_markup, process_with_thinking,
        render_content, sanitize_allowed_html, squash_outside_code, starts_with_reasoning_prefix,
    },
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

/// Pure panel and navigation decisions for the remaining UI surfaces.
pub mod route_panels;

/// Pure streaming renderer decisions.
pub mod renderer;

/// Pure panel, editor and integration decisions.
pub mod panels_more;

/// Pure chat UI decisions.
pub mod chat_ui;

/// Pure settings UI decisions.
pub mod settings_ui;

pub mod shell_ui;
