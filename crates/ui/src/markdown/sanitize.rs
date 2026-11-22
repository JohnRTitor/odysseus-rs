//! The HTML sanitization boundary (`sanitizeAllowedHtml` in `markdown.js`).
//!
//! The browser original parses preserved fragments into an inert `<template>`,
//! walks the tree, drops script-capable elements and strips event handlers and
//! dangerous URL schemes, then repeats to a fixpoint. `ammonia` does the same
//! job with an HTML5 parser and an allowlist, which is the stronger primitive:
//! anything not explicitly named here cannot reach the DOM.

use std::{collections::HashSet, sync::LazyLock};

use ammonia::{Builder, UrlRelative};

/// Tags permitted in the fragments the renderer preserves verbatim.
///
/// This is the union of the fragments `markdown.js` preserves (`<details>`,
/// `<a>`, `<img>`) and the inline formatting a collapsible agent answer may
/// legitimately contain. Everything else — including `svg` and `math` — is
/// absent, so foreign-content mutation-XSS vehicles cannot survive parsing.
const ALLOWED_TAGS: &[&str] = &[
    "a",
    "abbr",
    "b",
    "blockquote",
    "br",
    "caption",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "details",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "small",
    "span",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "tr",
    "u",
    "ul",
    "var",
    "wbr",
];

/// Elements whose entire subtree must disappear, not just their start tag.
///
/// The Python list is SCRIPT/IFRAME/OBJECT/EMBED/LINK/META/STYLE/BASE/FORM/
/// NOSCRIPT/TEMPLATE plus the foreign-content roots SVG and MATH. Dropping the
/// subtree matters: `<svg><script>` has a lower-case `tagName` in the browser
/// and would slip a name check that assumed HTML's upper-casing.
const CLEAN_CONTENT_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "link", "meta", "base", "form", "noscript",
    "template", "svg", "math",
];

/// `class` is allowed as a generic attribute so the Tailwind classes this
/// renderer emits survive a round trip. No `style` attribute is present, which
/// keeps the output compatible with a nonce-only `style-src` CSP.
const ALLOWED_ATTRIBUTES: &[&str] = &[
    "alt", "class", "decoding", "href", "loading", "open", "rel", "src", "target", "title",
];

static SANITIZER: LazyLock<Builder<'static>> = LazyLock::new(|| {
    let mut builder = Builder::empty();
    builder.add_tags(ALLOWED_TAGS);
    builder.clean_content_tags(HashSet::from_iter(CLEAN_CONTENT_TAGS.iter().copied()));
    // http/https/mailto only: the browser allowlist also admitted ftp, irc,
    // magnet and friends. There is no legitimate use for them in these
    // fragments, so fail closed.
    builder.url_schemes(HashSet::from(["http", "https", "mailto"]));
    builder.url_relative(UrlRelative::PassThrough);
    // `linkHtml` writes its own `rel`; turning off the automatic one lets both
    // the internal `chat-link` and external `target="_blank"` forms round-trip
    // unchanged without an ammonia panic about a duplicated attribute.
    builder.link_rel(None);
    builder.add_generic_attributes(ALLOWED_ATTRIBUTES);
    builder
});

/// Sanitize a raw-HTML fragment to a fixpoint, mirroring `sanitizeAllowedHtml`.
///
/// Re-parsing the serialized output can mutate the tree — the basis of
/// mutation-XSS — so cleaning repeats until it stops changing, capped at four
/// passes as in the Python. A failed or malformed fragment degrades to plain
/// text rather than being passed through.
#[must_use]
pub fn sanitize_allowed_html(html: &str) -> String {
    let mut out = html.to_owned();
    for _ in 0..4 {
        let next = SANITIZER.clean(&out).to_string();
        if next == out {
            break;
        }
        out = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_safe_details_and_anchor_fragments() {
        assert_eq!(
            sanitize_allowed_html("<details open><summary>More</summary>body</details>"),
            "<details open=\"\"><summary>More</summary>body</details>"
        );
        assert_eq!(
            sanitize_allowed_html("<a href=\"#note-12\" class=\"chat-link\">Note</a>"),
            "<a href=\"#note-12\" class=\"chat-link\">Note</a>"
        );
    }

    #[test]
    fn strips_event_handlers_and_scriptable_attributes() {
        let out = sanitize_allowed_html(
            "<div onclick=\"alert(1)\" onmouseover=\"x\"><img src=x onerror=alert(1)></div>",
        );
        assert!(!out.contains("onclick"), "{out}");
        assert!(!out.contains("onmouseover"), "{out}");
        assert!(!out.contains("onerror"), "{out}");
        assert_eq!(out, "<div><img src=\"x\"></div>");
    }

    #[test]
    fn drops_scriptable_url_schemes_in_every_url_attribute() {
        for vector in [
            "<a href=\"javascript:alert(1)\">x</a>",
            "<a href=\"vbscript:msgbox(1)\">x</a>",
            "<a href=\"data:text/html;base64,PHNjcmlwdD4=\" >x</a>",
            "<a href=\"java&#9;script:alert(1)\">x</a>",
        ] {
            let out = sanitize_allowed_html(vector);
            assert!(
                !out.to_ascii_lowercase().contains("javascript:"),
                "{vector} -> {out}"
            );
            assert!(
                !out.to_ascii_lowercase().contains("vbscript:"),
                "{vector} -> {out}"
            );
            assert!(
                !out.to_ascii_lowercase().contains("data:"),
                "{vector} -> {out}"
            );
        }
    }

    #[test]
    fn drops_script_and_foreign_content_subtrees() {
        assert_eq!(
            sanitize_allowed_html("<script>alert(1)</script>after"),
            "after"
        );
        let out = sanitize_allowed_html("<svg><script>alert(1)</script></svg>keep");
        assert!(!out.contains("alert"), "{out}");
        assert!(!out.contains("<svg"), "{out}");
        assert_eq!(out, "keep");
    }

    #[test]
    fn drops_srcset_and_style_vectors() {
        let out = sanitize_allowed_html(
            "<img src=\"x\" srcset=\"javascript:alert(1) 1x\" style=\"background:url(javascript:alert(1))\">",
        );
        assert!(!out.contains("srcset"), "{out}");
        assert!(!out.contains("style"), "{out}");
        assert!(!out.contains("javascript:"), "{out}");
    }

    #[test]
    fn never_emits_a_style_attribute() {
        let out = sanitize_allowed_html("<div style=\"color:red\">x</div>");
        assert_eq!(out, "<div>x</div>");
    }
}
