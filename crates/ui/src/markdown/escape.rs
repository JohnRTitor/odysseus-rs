//! Escaping and safe URL/link builders shared by every pass of the ported
//! pipeline. These are the direct equivalents of `uiModule.esc`,
//! `safeLinkUrl`, `linkHtml`, `imageHtml`, `splitTableRow` and
//! `decodeMathSource` in `static/js/markdown.js`.

#![expect(
    clippy::expect_used,
    reason = "every regex here is a compile-time constant; an invalid pattern is a programmer error caught by the unit tests"
)]

use std::sync::LazyLock;

use {
    pulldown_cmark::{CowStr, Event},
    regex::{Captures, Regex},
};

/// Escape a string exactly the way `uiModule.esc` does in `markdown.js`.
///
/// `pulldown-cmark`'s HTML renderer owns the `&`/`<`/`>` escaping (the three
/// characters that are meaningful in an HTML *text* node). `uiModule.esc` also
/// escapes `"` and `'`, which matter when the same value is interpolated into
/// a quoted attribute such as `data-code`, so those two are converted after
/// the parser's pass. Keeping the parser as the base escaper means there is a
/// single definition of "escaped text" in the pipeline; the two extra
/// replacements close the attribute-context gap rather than replacing it.
#[must_use]
pub(crate) fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    pulldown_cmark::html::push_html(
        &mut out,
        std::iter::once(Event::Text(CowStr::Borrowed(value))),
    );
    out.replace('"', "&quot;").replace('\'', "&#39;")
}

/// Return whether `url` is one the renderer is willing to put in an `href` or
/// `src` attribute.
///
/// The browser original resolves against `window.location.origin`; there is no
/// origin in a pure renderer, so relative paths are emitted verbatim (the
/// browser resolves them to the same place) while every scheme outside
/// http/https is dropped. Control characters and whitespace are rejected
/// outright so an embedded scheme cannot be assembled by a parser that ignores
/// them.
fn is_safe_target(url: &str) -> bool {
    if url.is_empty() || url.chars().any(char::is_control) || url.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        let after_scheme = url.split_once("://").map_or("", |(_, rest)| rest);
        return !after_scheme.is_empty() && !after_scheme.starts_with('/');
    }
    // A relative path must not carry a scheme: browsers only recognise one
    // before the first '/', '?' or '#'. Backslashes are also rejected because
    // browsers treat them as separators, which could turn `/\host` into a
    // scheme-relative link.
    let scheme_end = url.find(['/', '?', '#']).unwrap_or(url.len());
    !url[..scheme_end].contains(':') && !url.starts_with("//") && !url.contains('\\')
}

/// Validate a URL exactly where `safeLinkUrl` does in `markdown.js`.
///
/// In-page `#hash` targets are restricted to `[A-Za-z0-9_-]`, matching the
/// original, and hostile schemes (`javascript:`, `data:`, `vbscript:`, …) are
/// dropped rather than rewritten.
#[must_use]
pub(crate) fn safe_link_url(raw: &str) -> String {
    let url = raw.trim();
    if let Some(hash) = url.strip_prefix('#') {
        let valid = hash
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        return if valid { url.to_owned() } else { String::new() };
    }
    if is_safe_target(url) {
        url.to_owned()
    } else {
        String::new()
    }
}

/// Build an anchor, mirroring `linkHtml`. Internal targets use `chat-link`;
/// external targets open in a new tab with an explicit `noopener noreferrer`.
#[must_use]
pub(crate) fn link_html(text: &str, url: &str) -> String {
    let safe_url = safe_link_url(url);
    let safe_text = escape_html(text);
    if safe_url.is_empty() {
        return safe_text;
    }
    if safe_url.starts_with('#') {
        format!("<a href=\"{safe_url}\" class=\"chat-link\">{safe_text}</a>")
    } else {
        format!(
            "<a href=\"{}\" target=\"_blank\" rel=\"noopener noreferrer\">{safe_text}</a>",
            escape_html(&safe_url)
        )
    }
}

/// Build an image, mirroring `imageHtml`. A rejected URL degrades to its alt
/// text; in-page targets are not images and degrade the same way.
#[must_use]
pub(crate) fn image_html(alt: &str, url: &str, title: Option<&str>) -> String {
    let safe_url = safe_link_url(url);
    if safe_url.is_empty() || safe_url.starts_with('#') {
        return escape_html(alt);
    }
    let safe_alt = escape_html(alt);
    let title_attr = title
        .filter(|value| !value.is_empty())
        .map(|value| format!(" title=\"{}\"", escape_html(value)))
        .unwrap_or_default();
    format!(
        "<img src=\"{}\" alt=\"{safe_alt}\"{title_attr} loading=\"lazy\" decoding=\"async\">",
        escape_html(&safe_url)
    )
}

static ENTITY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("&amp;(?:lt|gt|amp|quot|#39);|&lt;|&gt;|&amp;")
        .expect("the math entity alternation is a compile-time constant")
});

/// Decode HTML entities at math delimiters, mirroring `decodeMathSource`.
///
/// One alternation, longest form first, so nothing written here is scanned
/// again. Chained replacements would double-unescape `&amp;lt;`.
#[must_use]
pub(crate) fn decode_math_source(text: &str) -> String {
    ENTITY
        .replace_all(text, |caps: &Captures<'_>| match caps[0].as_ref() {
            "&amp;lt;" | "&lt;" => "<",
            "&amp;gt;" | "&gt;" => ">",
            "&amp;amp;" | "&amp;" => "&",
            "&amp;quot;" => "\"",
            "&amp;#39;" => "'",
            _ => "",
        })
        .into_owned()
}

/// Split a pipe table row, mirroring `markdown/tableRow.js`.
///
/// Only the optional outer pipes are stripped. Empty interior cells survive —
/// filtering them misaligns `| a |  | c |` with its header.
#[must_use]
pub(crate) fn split_table_row(row: &str) -> Vec<String> {
    let trimmed = row.trim_start();
    let trimmed = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let trimmed = trimmed.strip_suffix('|').unwrap_or(trimmed);
    trimmed
        .trim_end()
        .split('|')
        .map(|cell| cell.trim().to_owned())
        .collect()
}

/// A deterministic 32-bit FNV-1a hash, used for stable element ids.
///
/// The Python renderer used `Date.now()`, which changes on every render and
/// makes SSR output non-reproducible. A content hash keeps ids stable across
/// reloads and tests while still distinguishing different blocks.
#[must_use]
pub(crate) fn stable_id(text: &str) -> u32 {
    let mut hash = 2_166_136_261_u32;
    for byte in text.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_matches_the_browser_helper() {
        assert_eq!(
            escape_html("<b>$1 & 'q'</b>"),
            "&lt;b&gt;$1 &amp; &#39;q&#39;&lt;/b&gt;"
        );
        assert_eq!(escape_html("a\"b"), "a&quot;b");
        assert_eq!(
            escape_html("\" onmouseover=\"x"),
            "&quot; onmouseover=&quot;x"
        );
    }

    #[test]
    fn hostile_urls_fail_closed() {
        assert_eq!(safe_link_url("#note-123"), "#note-123");
        assert_eq!(safe_link_url("#"), "#");
        assert_eq!(safe_link_url("docs/guide.md"), "docs/guide.md");
        assert_eq!(safe_link_url("a:b"), "");
        assert_eq!(safe_link_url("#bad url"), "");
        assert_eq!(safe_link_url("javascript:alert(1)"), "");
        assert_eq!(safe_link_url("java\tscript:alert(1)"), "");
        assert_eq!(safe_link_url("data:text/html,x"), "");
        assert_eq!(
            safe_link_url("https://example.com/x"),
            "https://example.com/x"
        );
        assert_eq!(safe_link_url("/api/documents/1"), "/api/documents/1");
        assert_eq!(safe_link_url("//evil.example/x"), "");
    }

    #[test]
    fn links_and_images_use_the_expected_markup() {
        assert_eq!(
            link_html("Note", "#note-123"),
            "<a href=\"#note-123\" class=\"chat-link\">Note</a>"
        );
        assert_eq!(link_html("x", "javascript:alert(1)"), "x");
        assert_eq!(
            link_html("site", "https://example.com"),
            "<a href=\"https://example.com\" target=\"_blank\" rel=\"noopener noreferrer\">site</a>"
        );
        assert_eq!(image_html("alt", "#note-1", None), "alt");
        assert_eq!(
            image_html("a<b", "https://example.com/x.png", Some("t\"t")),
            "<img src=\"https://example.com/x.png\" alt=\"a&lt;b\" title=\"t&quot;t\" loading=\"lazy\" decoding=\"async\">"
        );
    }

    #[test]
    fn math_entities_are_decoded_in_one_pass() {
        assert_eq!(decode_math_source("a &lt; b"), "a < b");
        assert_eq!(decode_math_source("a &amp;lt; b"), "a < b");
        assert_eq!(decode_math_source("&amp;amp;"), "&");
        assert_eq!(decode_math_source("&amp;lt;"), "<");
    }

    #[test]
    fn table_rows_keep_empty_interior_cells() {
        assert_eq!(split_table_row("| a |  | c |"), ["a", "", "c"]);
        assert_eq!(split_table_row("a | b | c"), ["a", "b", "c"]);
        assert_eq!(split_table_row(""), [""]);
    }
}
