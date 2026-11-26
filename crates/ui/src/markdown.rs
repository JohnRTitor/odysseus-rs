//! Markdown rendering and HTML sanitization for the Leptos UI.
//!
//! This is the Rust port of `static/js/markdown.js` and
//! `static/js/markdown/tableRow.js` (see `UI_MIGRATION.md` §5). The browser
//! renderer is an ordered regex pipeline with placeholder substitution, not a
//! `CommonMark` document renderer: its pass order is load-bearing because the
//! deep-link repair pass must see anchors before the link pass consumes them,
//! and inline code must be banked before the autolink pass can corrupt a URL
//! inside a command.
//!
//! `ammonia` is the security boundary for every raw-HTML fragment. Nothing in
//! this module emits an inline `style=` attribute; all presentation is via
//! classes so the output is compatible with a nonce-only `style-src` CSP.
//!
//! Helpers that require a DOM or browser storage — `svgifyEmoji`, Mermaid and
//! `KaTeX` loading, thinking-expansion persistence and the model-endpoint button
//! — are listed with reasons in [`disabled`] instead of being given a
//! misleading no-op implementation.

mod deeplink;
pub mod disabled;
mod escape;
mod pipeline;
mod sanitize;
mod segmenter;
mod thinking;

pub use {
    disabled::{
        BrowserOnlyHelper, ENSURE_KATEX, ENSURE_MERMAID, MODEL_ENDPOINT_BUTTON, RENDER_MATH,
        RENDER_MERMAID, SVGIFY_EMOJI, THINKING_EXPANSION,
    },
    pipeline::{
        ContentBlock, common_markdown_to_html, md_to_html, render_content, squash_outside_code,
    },
    sanitize::sanitize_allowed_html,
    segmenter::{OpenFence, describe_open_fence, split_finalized},
    thinking::{
        ThinkingBlocks, create_collapsible, extract_thinking_blocks, has_unclosed_think_tag,
        normalize_thinking_markup, process_with_thinking, starts_with_reasoning_prefix,
    },
};
