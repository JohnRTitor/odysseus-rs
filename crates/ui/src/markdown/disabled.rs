//! Browser-only helpers from `markdown.js` that the pure-Rust renderer cannot
//! perform. They are listed here with reasons rather than given a no-op
//! implementation that would look like working behaviour.
//!
//! The renderer's job is to emit inert markup: Mermaid fences become
//! `<pre class="mermaid">` placeholders and math becomes
//! `<span class="ody-math-pending">`. The hydrate layer owns the lazy library
//! injection and the DOM replacement; there is no DOM, `Intl.Segmenter` or CSS
//! mask support in the renderer, and synthesising one here would be a stub.

/// A browser-only helper and the reason it is disabled in this renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserOnlyHelper {
    /// The name of the helper in `static/js/markdown.js`.
    pub name: &'static str,
    /// Why it cannot be provided here.
    pub reason: &'static str,
}

/// `svgifyEmoji` needs `Intl.Segmenter`, a DOM and a CSS mask URL. Unicode
/// emoji and `:shortcode:` text are left as text, which is readable and
/// degrades honestly rather than pretending to render monochrome icons.
pub const SVGIFY_EMOJI: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "svgifyEmoji",
    reason: "requires a DOM, Intl.Segmenter and a CSS mask; the hydrate layer owns the monochrome SVG pass",
};

/// `renderMermaid` runs the vendored Mermaid library against live nodes. The
/// renderer emits the `<pre class=\"mermaid\">` placeholder it looks for.
pub const RENDER_MERMAID: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "renderMermaid",
    reason: "requires Mermaid and live DOM nodes; the renderer emits the placeholder only",
};

/// `renderMath` replaces pending math spans with `KaTeX` output. The renderer
/// emits the pending spans that this helper consumes.
pub const RENDER_MATH: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "renderMath",
    reason: "requires KaTeX and live DOM nodes; the renderer emits the pending spans only",
};

/// `ensureMermaid` injects a script tag and memoises its promise.
pub const ENSURE_MERMAID: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "ensureMermaid",
    reason: "requires document.head and script load events; lazy loading is a hydrate concern",
};

/// `ensureKatex` injects a script and a stylesheet and memoises their promise.
pub const ENSURE_KATEX: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "ensureKatex",
    reason: "requires document.head and load events; lazy loading is a hydrate concern",
};

/// The "Add to model picker" button injected next to `/v1` endpoint links.
/// It needs a `MutationObserver`, `fetch` and the toast service, all of which
/// live in the hydrate layer.
pub const MODEL_ENDPOINT_BUTTON: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "_appendEndpointAddButtons / _registerEndpointFromButton",
    reason: "requires a MutationObserver, fetch and toast dispatch; the renderer emits the anchor only",
};

/// Thinking-section expand/collapse persistence via `localStorage` and a
/// `MutationObserver`. No storage or DOM exists in the renderer.
pub const THINKING_EXPANSION: BrowserOnlyHelper = BrowserOnlyHelper {
    name: "_watchThinking / _loadExpandedSet",
    reason: "requires localStorage and a MutationObserver; expansion state is a hydrate concern",
};

/// Every browser-only helper from `markdown.js`.
#[must_use]
pub fn all() -> &'static [BrowserOnlyHelper] {
    &[
        SVGIFY_EMOJI,
        THINKING_EXPANSION,
        RENDER_MERMAID,
        RENDER_MATH,
        ENSURE_MERMAID,
        ENSURE_KATEX,
        MODEL_ENDPOINT_BUTTON,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_disabled_helper_has_a_reason() {
        assert_eq!(all().len(), 7);
        assert_eq!(SVGIFY_EMOJI.name, "svgifyEmoji");
        assert_eq!(RENDER_MERMAID.name, "renderMermaid");
        assert_eq!(RENDER_MATH.name, "renderMath");
        assert_eq!(ENSURE_MERMAID.name, "ensureMermaid");
        assert_eq!(ENSURE_KATEX.name, "ensureKatex");
        for helper in all() {
            assert_ne!(helper.name.len(), 0);
            assert!(!helper.reason.is_empty(), "{} has no reason", helper.name);
        }
    }
}
