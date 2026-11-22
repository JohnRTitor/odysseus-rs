//! The ordered markdown pipeline from `static/js/markdown.js::mdToHtml`.
//!
//! The browser renderer is deliberately *not* `CommonMark`: it uses custom
//! `<oli>`/`<uli>`/`<bq>` staging tags, a single-pass link/autolink chain, and
//! placeholder substitution with verbatim function replacers. Replacing it
//! wholesale with a `CommonMark` renderer would silently break the deep-link
//! contract and the quoting regressions pinned by the Python suite, so every
//! pass below keeps the original order. `pulldown-cmark` supplies both the
//! shared escaper and the standard-`CommonMark` base parse used by
//! [`common_markdown_to_html`]; `ammonia` owns the raw-HTML boundary.

#![expect(
    clippy::expect_used,
    reason = "every pipeline pattern is a compile-time constant pinned by the literal-output unit tests"
)]

use std::{fmt::Write, sync::LazyLock};

use {
    pulldown_cmark::{Options, Parser, html},
    regex::{Captures, Regex},
};

use super::{
    deeplink::repair_deep_links,
    escape::{decode_math_source, escape_html, image_html, link_html, split_table_row, stable_id},
    sanitize::sanitize_allowed_html,
};

const RUN_BUTTON: &str = "<button type=\"button\" class=\"run-code\" data-code=\"{code}\" data-lang=\"{lang}\" title=\"Run code\"><svg width=\"14\" height=\"14\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><polygon points=\"5 3 19 12 5 21 5 3\"/></svg></button>";
const EDIT_BUTTON: &str = "<button type=\"button\" class=\"edit-code\" title=\"Edit\"><svg width=\"14\" height=\"14\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><path d=\"M11 4H4a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7\"/><path d=\"M18.5 2.5a2.121 2.121 0 0 1 3 3L12 15l-4 1 1-4 9.5-9.5z\"/></svg></button>";
const COPY_BUTTON: &str = "<button type=\"button\" class=\"copy-code\" data-code=\"{code}\"><svg width=\"14\" height=\"14\" viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><rect x=\"9\" y=\"9\" width=\"13\" height=\"13\" rx=\"2\"/><path d=\"M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1\"/></svg></button>";
const RUNNABLE_LANGS: &[&str] = &[
    "python",
    "py",
    "javascript",
    "js",
    "html",
    "bash",
    "sh",
    "shell",
    "zsh",
];

/// A content block as supplied by the chat API's `content` field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentBlock {
    /// A plain text block.
    Text(String),
    /// An image block; the browser renderer shows a placeholder marker.
    ImageUrl,
}

/// Flatten the API's mixed content array into the text the renderer expects.
#[must_use]
pub fn render_content(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.as_str(),
            ContentBlock::ImageUrl => "[image]",
        })
        .collect::<Vec<_>>()
        .join("\n")
}

macro_rules! pipeline_regex {
    ($name:ident, $pattern:expr, $reason:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect($reason));
    };
}

pipeline_regex!(
    FENCE,
    r"```([A-Za-z0-9_]+)?\n([\s\S]*?)```",
    "fence is a compile-time constant"
);
pipeline_regex!(CRLF, r"\r\n", "CRLF is a compile-time constant");
pipeline_regex!(
    TRAILING_SPACE,
    r"(?m)[ \t]+$",
    "trailing space is a compile-time constant"
);
pipeline_regex!(
    LEADING_BLANKS,
    r"^\s*\n+",
    "leading blanks are a compile-time constant"
);
pipeline_regex!(
    TRAILING_BLANKS,
    r"\n+\s*$",
    "trailing blanks are a compile-time constant"
);
pipeline_regex!(
    INLINE_CODE,
    r"`([^`]+?)`",
    "inline code is a compile-time constant"
);
pipeline_regex!(
    IMAGE,
    r#"!\[([^\]\n]*)\]\(([^)\s]+)(?:\s+"([^"]*)")?\)"#,
    "image is a compile-time constant"
);
pipeline_regex!(
    LINK,
    r"\[([^\]]+)\]\(([^)]+)\)",
    "link is a compile-time constant"
);
pipeline_regex!(
    BARE_URL,
    r#"(^|[\s(<])(https?://[^\s<>"'`\]]+[^\s<>"'`\].,;:!?])"#,
    "bare URL is a compile-time constant"
);
pipeline_regex!(
    DOMAIN,
    r#"(?i)(?:www\.)?[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9-]+)*\.(?:com|org|net|io|ai|co|dev|app|gov|edu|news|info|tech|xyz|me)(?:/[^\s<>"'`\]\)]*)?"#,
    "domain is a compile-time constant"
);
pipeline_regex!(
    DETAILS,
    r"(?is)<details>([\s\S]*?)</details>",
    "details is a compile-time constant"
);
pipeline_regex!(
    DETAILS_OPEN,
    r"(?i)<details>",
    "details open replacement is a compile-time constant"
);
pipeline_regex!(
    ALLOWED_TAG,
    r"(?is)<(?:a\s+[^>]*>.*?</a|img\s+[^>]*?)>",
    "allowed tag is a compile-time constant"
);
pipeline_regex!(
    MANY_NEWLINES,
    r"\n{3,}",
    "newline collapse is a compile-time constant"
);
pipeline_regex!(
    DISPLAY_BRACKET,
    r"\\\[([\s\S]*?)\\\]",
    "bracket display math is a compile-time constant"
);
pipeline_regex!(
    INLINE_PAREN,
    r"\\\(([^\n]*?)\\\)",
    "paren inline math is a compile-time constant"
);
pipeline_regex!(
    DISPLAY_DOLLAR,
    r"\$\$([\s\S]*?)\$\$",
    "dollar display math is a compile-time constant"
);
pipeline_regex!(
    TABLE_ROWS,
    r"(?:^|\n)([^\n]*\|[^\n]*\|[^\n]*)(?:\n([^\n]*\|[^\n]*\|[^\n]*))*",
    "table is a compile-time constant"
);
pipeline_regex!(
    TABLE_SEPARATOR,
    r"^[\s|:\-]+$",
    "table separator is a compile-time constant"
);
pipeline_regex!(
    HORIZONTAL_RULE,
    r"(?m)^(?:---|\*\*\*|___)\s*$",
    "horizontal rule is a compile-time constant"
);
pipeline_regex!(BOLD, r"\*\*([^*]+)\*\*", "bold is a compile-time constant");
pipeline_regex!(ITALIC, r"\*([^*]+)\*", "italic is a compile-time constant");
pipeline_regex!(STRIKE, r"~~([^~]+)~~", "strike is a compile-time constant");
pipeline_regex!(
    ORDERED_ITEM,
    r"(?m)^(\d+)\. (.*)$",
    "ordered item is a compile-time constant"
);
pipeline_regex!(
    TASK_ITEM,
    r"(?m)^(?:- |\* )\[([ xX])\] (.*)$",
    "task item is a compile-time constant"
);
pipeline_regex!(
    UNORDERED_ITEM,
    r"(?m)^(?:- |\* )(.*)$",
    "unordered item is a compile-time constant"
);
pipeline_regex!(
    BLOCKQUOTE_ITEM,
    r"(?m)^&gt; (.*)$",
    "blockquote item is a compile-time constant"
);
pipeline_regex!(
    PARAGRAPH_CONTENT,
    r"<p>([\s\S]*?)</p>",
    "paragraph content is a compile-time constant"
);
pipeline_regex!(
    EMPTY_PARAGRAPH,
    r"<p></p>",
    "empty paragraph is a compile-time constant"
);
pipeline_regex!(
    TRIPLE_BACKTICK,
    r"```",
    "code fence splitter is a compile-time constant"
);
pipeline_regex!(
    SPACE_BEFORE_NEWLINE,
    r"[ \t]+\n",
    "space before newline is a compile-time constant"
);

const HEADING_PATTERNS: &[(usize, &str)] = &[
    (6, r"(?m)^###### (.*)$"),
    (5, r"(?m)^##### (.*)$"),
    (4, r"(?m)^#### (.*)$"),
    (3, r"(?m)^### (.*)$"),
    (2, r"(?m)^## (.*)$"),
    (1, r"(?m)^# (.*)$"),
];

const PARAGRAPH_BLOCKED_PREFIXES: &[&str] = &[
    "<h1",
    "<h2",
    "<h3",
    "<h4",
    "<h5",
    "<h6",
    "<ul>",
    "<ol>",
    "<li",
    "<oli>",
    "</li>",
    "<pre>",
    "<blockquote>",
    "<bq>",
    "<hr>",
    "___CODE_BLOCK_",
    "___ALLOWED_HTML_",
    "___MATH_BLOCK_",
    "___MERMAID_BLOCK_",
];

/// Pass 1: pull fenced code (and mermaid diagrams) out before anything else.
///
/// Doing this first is load-bearing: otherwise placeholder names leak into
/// quoted code samples and are never restored inside the final `<pre>`.
fn extract_fenced_code(src: &str, code: &mut Vec<String>, mermaid: &mut Vec<String>) -> String {
    FENCE
        .replace_all(src, |caps: &Captures<'_>| {
            let cleaned = CRLF.replace_all(&caps[2], "\n").into_owned();
            let cleaned = TRAILING_SPACE.replace_all(&cleaned, "").into_owned();
            let cleaned = LEADING_BLANKS.replace(&cleaned, "").into_owned();
            let cleaned = TRAILING_BLANKS.replace(&cleaned, "").into_owned();
            let decoded = decode_math_source(&cleaned);
            let lang = caps.get(1).map_or("", |found| found.as_str());

            if lang.eq_ignore_ascii_case("mermaid") {
                let index = mermaid.len();
                let id = format!("mermaid-{index}-{}", stable_id(&decoded));
                mermaid.push(format!(
                    "<div class=\"mermaid-container\"><pre class=\"mermaid\" id=\"{id}\">{}</pre></div>",
                    escape_html(&decoded)
                ));
                return format!("___MERMAID_BLOCK_{index}___");
            }

            let index = code.len();
            let escaped = escape_html(&decoded);
            let lang_class = if lang.is_empty() {
                String::new()
            } else {
                format!(" class=\"language-{lang}\"")
            };
            let run_button = if RUNNABLE_LANGS.contains(&lang.to_ascii_lowercase().as_str()) {
                RUN_BUTTON.replace("{code}", &escaped).replace("{lang}", lang)
            } else {
                String::new()
            };
            let edit_button = EDIT_BUTTON.to_owned();
            let copy_button = COPY_BUTTON.replace("{code}", &escaped);
            code.push(format!(
                "<pre><code{lang_class} data-lang=\"{lang}\">{escaped}</code>{run_button}{edit_button}{copy_button}</pre>"
            ));
            format!("___CODE_BLOCK_{index}___")
        })
        .into_owned()
}

/// Pass 2: pull inline code out before the link and autolink passes.
///
/// A bare URL inside backticks is preceded by a space, so the autolink pass
/// wraps it in an anchor and corrupts the command unless it is banked first.
fn extract_inline_code(src: &str, inline: &mut Vec<String>) -> String {
    INLINE_CODE
        .replace_all(src, |caps: &Captures<'_>| {
            let code = &caps[1];
            if code.starts_with("___CODE_BLOCK_") || code.starts_with("___MERMAID_BLOCK_") {
                return caps[0].to_owned();
            }
            let index = inline.len();
            inline.push(format!("<code>{}</code>", escape_html(code)));
            format!("___INLINE_CODE_{index}___")
        })
        .into_owned()
}

fn render_images(src: &str) -> String {
    IMAGE
        .replace_all(src, |caps: &Captures<'_>| {
            image_html(&caps[1], &caps[2], caps.get(3).map(|found| found.as_str()))
        })
        .into_owned()
}

fn render_links(src: &str) -> String {
    LINK.replace_all(src, |caps: &Captures<'_>| link_html(&caps[1], &caps[2]))
        .into_owned()
}

fn autolink_urls(src: &str) -> String {
    BARE_URL
        .replace_all(src, |caps: &Captures<'_>| {
            format!("{}{}", &caps[1], link_html(&caps[2], &caps[2]))
        })
        .into_owned()
}

fn is_boundary(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'<' | b'>'
                | b'"'
                | b'\''
                | b'`'
                | b']'
                | b')'
                | b'.'
                | b','
                | b';'
                | b':'
                | b'!'
                | b'?'
                | b'/'
        )
}

fn is_link_prefix(byte: u8) -> bool {
    byte.is_ascii_whitespace() || matches!(byte, b'(' | b'<')
}

/// Autolink scheme-less domains, mirroring the TLD-allowlisted browser pass.
///
/// The Python regex uses a lookahead for the domain's right boundary; the Rust
/// regex engine has none, so the boundary is checked here against the original
/// source. Checking the *source* (not the partly rewritten output) also keeps
/// URLs already wrapped by `autolink_urls` and email addresses out of scope.
fn autolink_domains(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut cursor = 0;
    for found in DOMAIN.find_iter(src) {
        if found.start() < cursor {
            continue;
        }
        let prev_ok = found.start() == 0 || is_link_prefix(bytes[found.start() - 1]);
        let next_ok = found.end() == bytes.len() || is_boundary(bytes[found.end()]);
        if !prev_ok || !next_ok {
            continue;
        }

        let matched = &src[found.start()..found.end()];
        let trail_len = matched
            .bytes()
            .rev()
            .take_while(|byte| matches!(byte, b'.' | b',' | b';' | b':' | b'!' | b'?' | b')'))
            .count();
        let core = &matched[..matched.len() - trail_len];
        if core.is_empty() {
            continue;
        }
        let target = format!("https://{core}");
        out.push_str(&src[cursor..found.start()]);
        out.push_str(&link_html(core, &target));
        out.push_str(&matched[matched.len() - trail_len..]);
        cursor = found.end();
    }
    out.push_str(&src[cursor..]);
    out
}

fn extract_allowed_html(src: &str, blocks: &mut Vec<String>) -> String {
    let with_details = DETAILS.replace_all(src, |caps: &Captures<'_>| {
        let opened = DETAILS_OPEN.replace(&caps[0], "<details open>");
        let index = blocks.len();
        blocks.push(sanitize_allowed_html(&opened));
        format!("___ALLOWED_HTML_{index}___")
    });
    ALLOWED_TAG
        .replace_all(&with_details, |caps: &Captures<'_>| {
            let index = blocks.len();
            blocks.push(sanitize_allowed_html(&caps[0]));
            format!("___ALLOWED_HTML_{index}___")
        })
        .into_owned()
}

fn escape_text(src: &str) -> String {
    src.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn push_math(math: &str, display: bool, blocks: &mut Vec<String>) -> String {
    let raw = decode_math_source(math).trim().to_owned();
    let index = blocks.len();
    // The Rust renderer has no KaTeX global at render time. Banking the
    // source is the browser's cold-page path; the hydrate layer swaps the
    // pending spans once the lazy library lands.
    blocks.push(format!(
        "<span class=\"ody-math-pending\" data-display=\"{display}\">{}</span>",
        escape_html(&raw)
    ));
    format!("___MATH_BLOCK_{index}___")
}

/// Replace the single-dollar inline form, applying Pandoc's spacing rules.
fn replace_inline_math(src: &str, blocks: &mut Vec<String>) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut cursor = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'$'
            || (index > 0 && (bytes[index - 1] == b'$' || bytes[index - 1].is_ascii_digit()))
            || index + 1 >= bytes.len()
            || bytes[index + 1].is_ascii_whitespace()
        {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < bytes.len() {
            if bytes[end] == b'$'
                && !bytes[end - 1].is_ascii_whitespace()
                && (end + 1 == bytes.len()
                    || (bytes[end + 1] != b'$' && !bytes[end + 1].is_ascii_digit()))
            {
                let body = &src[index + 1..end];
                if !body.is_empty() && !body.contains('$') && !body.contains('\n') {
                    out.push_str(&src[cursor..index]);
                    out.push_str(&push_math(body, false, blocks));
                    cursor = end + 1;
                    index = end + 1;
                    break;
                }
            }
            end += 1;
        }
        if end >= bytes.len() {
            index += 1;
        }
    }
    out.push_str(&src[cursor..]);
    out
}

fn render_math(src: &str, blocks: &mut Vec<String>) -> String {
    let mut s = DISPLAY_BRACKET
        .replace_all(src, |caps: &Captures<'_>| push_math(&caps[1], true, blocks))
        .into_owned();
    s = INLINE_PAREN
        .replace_all(&s, |caps: &Captures<'_>| push_math(&caps[1], false, blocks))
        .into_owned();
    s = DISPLAY_DOLLAR
        .replace_all(&s, |caps: &Captures<'_>| push_math(&caps[1], true, blocks))
        .into_owned();
    replace_inline_math(&s, blocks)
}

fn render_tables(src: &str) -> String {
    TABLE_ROWS
        .replace_all(src, |caps: &Captures<'_>| {
            let table = caps[0].trim();
            if table.contains("___CODE_BLOCK_") || table.contains("___ALLOWED_HTML_") {
                return caps[0].to_owned();
            }
            let rows = table.split('\n').collect::<Vec<_>>();
            if rows.len() < 2 {
                return caps[0].to_owned();
            }
            let mut html = String::from("<table class=\"md-table w-full border-collapse my-2.5\">");
            for (index, row) in rows.iter().enumerate() {
                if index == 1 && TABLE_SEPARATOR.is_match(row) {
                    html.push_str("<tbody>");
                    continue;
                }
                let cells = split_table_row(row);
                if cells.is_empty() {
                    continue;
                }
                let tag = if index == 0 { "th" } else { "td" };
                html.push_str("<tr>");
                for cell in cells {
                    let _ = write!(
                        html,
                        "<{tag} class=\"md-cell p-2 text-left border-b border-[var(--border)]\">{}</{tag}>",
                        cell.trim()
                    );
                }
                html.push_str("</tr>");
            }
            html.push_str("</tbody></table>");
            html
        })
        .into_owned()
}

fn render_inline_emphasis(src: &str) -> String {
    let mut s = HORIZONTAL_RULE.replace_all(src, "<hr>").into_owned();
    s = BOLD.replace_all(&s, "<strong>$1</strong>").into_owned();
    s = ITALIC.replace_all(&s, "<em>$1</em>").into_owned();
    STRIKE.replace_all(&s, "<del>$1</del>").into_owned()
}

fn render_headings(src: &str) -> String {
    let mut s = src.to_owned();
    for (level, pattern) in HEADING_PATTERNS {
        let regex = Regex::new(pattern).expect("heading patterns are compile-time constants");
        s = regex
            .replace_all(&s, |caps: &Captures<'_>| {
                format!("<h{level}>{}</h{level}>", &caps[1])
            })
            .into_owned();
    }
    s
}

/// Wrap consecutive lines that start with `marker`, mirroring the browser's
/// staged `<oli>`/`<uli>`/`<bq>` grouping regexes.
fn group_line_runs(src: &str, marker: &str, wrap: impl Fn(&str) -> String) -> String {
    let lines = src.split('\n').collect::<Vec<_>>();
    let mut out = Vec::with_capacity(lines.len());
    let mut index = 0;
    while index < lines.len() {
        if !lines[index].starts_with(marker) {
            out.push(lines[index].to_owned());
            index += 1;
            continue;
        }
        let start = index;
        while index < lines.len() && lines[index].starts_with(marker) {
            index += 1;
        }
        out.push(wrap(&lines[start..index].join("\n")));
    }
    out.join("\n")
}

fn wrap_ordered(block: &str) -> String {
    let items = block.replace("<oli>", "<li>").replace("</oli>", "</li>");
    format!("<ol>{items}</ol>")
}

fn wrap_unordered(block: &str) -> String {
    let items = block.replace("<uli", "<li").replace("</uli>", "</li>");
    format!("<ul>{items}</ul>")
}

fn wrap_blockquote(block: &str) -> String {
    let items = block.replace("<bq>", "<p>").replace("</bq>", "</p>");
    format!("<blockquote>{items}</blockquote>")
}

fn render_lists(src: &str) -> String {
    let mut s = ORDERED_ITEM.replace_all(src, "<oli>$2</oli>").into_owned();
    s = group_line_runs(&s, "<oli>", wrap_ordered);
    s = TASK_ITEM
        .replace_all(&s, |caps: &Captures<'_>| {
            let done = caps[1].eq_ignore_ascii_case("x");
            let class = if done { "task-item task-done" } else { "task-item" };
            format!(
                "<uli class=\"{class}\"><span class=\"task-check\" aria-hidden=\"true\"></span><span class=\"task-text\">{}</span></uli>",
                &caps[2]
            )
        })
        .into_owned();
    s = UNORDERED_ITEM.replace_all(&s, "<uli>$1</uli>").into_owned();
    group_line_runs(&s, "<uli", wrap_unordered)
}

fn render_blockquotes(src: &str) -> String {
    let s = BLOCKQUOTE_ITEM.replace_all(src, "<bq>$1</bq>").into_owned();
    group_line_runs(&s, "<bq>", wrap_blockquote)
}

fn render_paragraphs(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for (index, line) in src.split('\n').enumerate() {
        if index > 0 {
            out.push('\n');
        }
        if line.is_empty()
            || PARAGRAPH_BLOCKED_PREFIXES
                .iter()
                .any(|prefix| line.starts_with(prefix))
        {
            out.push_str(line);
        } else {
            out.push_str("<p>");
            out.push_str(line);
            out.push_str("</p>");
        }
    }

    let with_breaks = PARAGRAPH_CONTENT
        .replace_all(&out, |caps: &Captures<'_>| {
            let content = &caps[1];
            if content.contains("___CODE_BLOCK_")
                || content.contains("___ALLOWED_HTML_")
                || content.contains("___MATH_BLOCK_")
                || content.contains("___MERMAID_BLOCK_")
            {
                return caps[0].to_owned();
            }
            format!(
                "<p>{}</p>",
                content.replace("\n\n", "</p><p>").replace('\n', "<br>")
            )
        })
        .into_owned();
    EMPTY_PARAGRAPH.replace_all(&with_breaks, "").into_owned()
}

fn restore(input: &str, prefix: &str, blocks: &[String]) -> String {
    let mut out = input.to_owned();
    for (index, block) in blocks.iter().enumerate() {
        out = out.replace(&format!("{prefix}{index}___"), block);
    }
    out
}

fn restore_placeholders(
    src: &str,
    allowed_html: &[String],
    math: &[String],
    mermaid: &[String],
    code: &[String],
    inline: &[String],
) -> String {
    let mut out = restore(src, "___ALLOWED_HTML_", allowed_html);
    out = restore(&out, "___MATH_BLOCK_", math);
    out = restore(&out, "___MERMAID_BLOCK_", mermaid);
    out = restore(&out, "___CODE_BLOCK_", code);
    restore(&out, "___INLINE_CODE_", inline)
}

/// Convert markdown to HTML, preserving the Python renderer's pass order.
///
/// Untrusted input is safe here: raw HTML is either escaped or routed through
/// `sanitize_allowed_html`, URLs are scheme-checked, and restored blocks are
/// inserted verbatim with `String::replace` (which, unlike JavaScript's string
/// replacer, gives `$&` and `$$` no special meaning).
#[must_use]
pub fn md_to_html(src: &str) -> String {
    let mut allowed_html = Vec::new();
    let mut code = Vec::new();
    let mut inline = Vec::new();
    let mut mermaid = Vec::new();
    let mut math = Vec::new();

    let mut s = extract_fenced_code(src, &mut code, &mut mermaid);
    s = extract_inline_code(&s, &mut inline);
    s = repair_deep_links(&s);
    s = render_images(&s);
    s = render_links(&s);
    s = autolink_urls(&s);
    s = autolink_domains(&s);
    s = extract_allowed_html(&s, &mut allowed_html);
    s = escape_text(&s);
    s = MANY_NEWLINES.replace_all(&s, "\n\n").into_owned();
    s = render_math(&s, &mut math);
    s = render_tables(&s);
    s = render_inline_emphasis(&s);
    s = render_headings(&s);
    s = render_lists(&s);
    s = render_blockquotes(&s);
    s = render_paragraphs(&s);
    restore_placeholders(&s, &allowed_html, &math, &mermaid, &code, &inline)
}

/// Render standard `CommonMark` with the base parser, sanitizing the result.
///
/// This is the ordinary markdown path for trusted, conventional content (help
/// text, release notes). Agent output and anything else needing the
/// deep-link, inline-code and quoting contracts must use [`md_to_html`]
/// instead: a wholesale `CommonMark` parse collapses those behaviours.
///
/// Raw HTML in `src` is never emitted as-is — the parser's output goes through
/// the same [`sanitize_allowed_html`] boundary as every other renderer path.
#[must_use]
pub fn common_markdown_to_html(src: &str) -> String {
    let mut options = Options::empty();
    options.insert(Options::ENABLE_TABLES);
    options.insert(Options::ENABLE_STRIKETHROUGH);
    options.insert(Options::ENABLE_TASKLISTS);
    let mut output = String::with_capacity(src.len() * 2);
    html::push_html(&mut output, Parser::new_ext(src, options));
    sanitize_allowed_html(&output)
}

/// Reduce excessive whitespace outside fenced code blocks.
#[must_use]
pub fn squash_outside_code(src: &str) -> String {
    TRIPLE_BACKTICK
        .split(src)
        .enumerate()
        .map(|(index, part)| {
            if index % 2 == 1 {
                part.to_owned()
            } else {
                let part = CRLF.replace_all(part, "\n").into_owned();
                let part = SPACE_BEFORE_NEWLINE.replace_all(&part, "\n").into_owned();
                MANY_NEWLINES.replace_all(&part, "\n\n").into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("```")
}

#[cfg(test)]
mod tests {
    use {super::*, crate::markdown::escape::safe_link_url};

    #[test]
    fn inline_code_url_is_not_autolinked() {
        let html = md_to_html("Run `$j = irm http://127.0.0.1:3000/x` to fetch.");
        assert!(
            html.contains("<code>$j = irm http://127.0.0.1:3000/x</code>"),
            "{html}"
        );
        assert!(!html.contains("___ALLOWED_HTML_"), "{html}");
        assert!(!html.contains("<a "), "{html}");
    }

    #[test]
    fn bare_url_outside_code_is_still_autolinked() {
        let html = md_to_html("Use `irm` then visit https://example.com/page now.");
        assert!(html.contains("<code>irm</code>"), "{html}");
        assert!(html.contains("href=\"https://example.com/page\""), "{html}");
    }

    #[test]
    fn inline_code_is_escaped_before_restore() {
        let html = md_to_html("Render `<b>$1 & 'q'</b>` literally.");
        assert!(
            html.contains("<code>&lt;b&gt;$1 &amp; &#39;q&#39;&lt;/b&gt;</code>"),
            "{html}"
        );
        assert!(!html.contains("<b>"), "{html}");
    }

    #[test]
    fn fenced_code_keeps_dollar_sequences_verbatim() {
        let html = md_to_html("```sh\necho \"hello world\" | perl -pe 's/world/$& again/'\n```");
        assert!(!html.contains("___CODE_BLOCK_"), "{html}");
        assert!(html.contains("s/world/$&amp; again/"), "{html}");
        assert!(
            !html
                .replace("s/world/$&amp; again/", "")
                .contains("amp; again"),
            "{html}"
        );

        let html = md_to_html("```sh\nsed \"s/$`/x/\" && sed \"s/$'/y/\"\n```");
        assert!(html.contains("s/$`/x/"), "{html}");
        assert!(html.contains("s/$&#39;/y/"), "{html}");

        let html = md_to_html("```sh\necho \"$$USD and $$\"\n```");
        assert!(html.contains("$$USD and $$"), "{html}");
    }

    #[test]
    fn code_block_attributes_cannot_escape_their_quotes() {
        let html = md_to_html("```js\nx\"; onmouseover=\"alert(1)\n```");
        assert!(html.contains("data-code=\"x&quot;"), "{html}");
        assert!(!html.contains("data-code=\"x\";"), "{html}");
        assert!(!html.contains("<script"), "{html}");
    }

    #[test]
    fn mermaid_source_keeps_dollar_ampersand() {
        let html = md_to_html("```mermaid\ngraph TD; A[\"$&\"] --> B;\n```");
        assert!(!html.contains("___MERMAID_BLOCK_"), "{html}");
        assert!(html.contains("$&amp;"), "{html}");
        assert!(html.contains("class=\"mermaid\""), "{html}");
    }

    #[test]
    fn deep_links_render_as_chat_links() {
        let html = md_to_html("See #note-123 and [My doc] [#document-7].");
        assert!(
            html.contains("href=\"#note-123\" class=\"chat-link\""),
            "{html}"
        );
        assert!(
            html.contains("href=\"#document-7\" class=\"chat-link\""),
            "{html}"
        );
        assert!(!html.contains("[#document-7]"), "{html}");
        assert!(!html.contains("___ALLOWED_HTML_"), "{html}");
    }

    #[test]
    fn tables_drop_the_separator_and_keep_empty_cells() {
        let html = md_to_html("| A | B |\n|---|---|\n| 1 |  |");
        assert!(html.contains("<table"), "{html}");
        assert!(!html.contains("---"), "{html}");
        assert_eq!(html.matches("<tr>").count(), 2);
        assert!(html.contains("<th"), "{html}");
        assert!(html.contains("<td"), "{html}");
        assert!(!html.contains("style="), "{html}");
    }

    #[test]
    fn ordered_lists_are_wrapped_once() {
        let html = md_to_html("Before\n\n1. first\n2. second\n\nAfter");
        assert_eq!(html.matches("<ol>").count(), 1, "{html}");
        assert_eq!(html.matches("<li>").count(), 2, "{html}");
        assert!(!html.contains("<oli>"), "{html}");
        assert!(!html.contains("<p><ol>"), "{html}");
    }

    #[test]
    fn task_and_unordered_lists_render() {
        let html = md_to_html("- [ ] todo\n- [x] done\n- plain");
        assert!(html.contains("class=\"task-item\""), "{html}");
        assert!(html.contains("class=\"task-item task-done\""), "{html}");
        assert!(html.contains("<li>plain</li>"), "{html}");
        assert!(!html.contains("<uli"), "{html}");
    }

    #[test]
    fn headings_blockquotes_and_horizontal_rules_render() {
        let html = md_to_html("## Title\n\n> quoted\n\n---\n\n**bold** *em* ~~gone~~");
        assert!(html.contains("<h2>Title</h2>"), "{html}");
        assert!(
            html.contains("<blockquote><p>quoted</p></blockquote>"),
            "{html}"
        );
        assert!(html.contains("<hr>"), "{html}");
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(html.contains("<em>em</em>"), "{html}");
        assert!(html.contains("<del>gone</del>"), "{html}");
    }

    #[test]
    fn dotted_import_paths_are_not_autolinked() {
        let html = md_to_html(
            "from imblearn.combine import SMOTETomek\nfrom sklearn.metrics import f1_score\n\nSee example.com/docs for normal domain autolinking.",
        );
        assert!(!html.contains("href=\"https://imblearn.com"), "{html}");
        assert!(!html.contains("href=\"https://sklearn.me"), "{html}");
        assert!(html.contains("href=\"https://example.com/docs\""), "{html}");
    }

    #[test]
    fn currency_amounts_are_not_math() {
        let html = md_to_html("The price rose from $5 to $10 overnight.");
        assert!(html.contains("$5"), "{html}");
        assert!(html.contains("$10"), "{html}");
        assert!(!html.contains("ody-math-pending"), "{html}");
    }

    #[test]
    fn math_is_banked_as_pending_escaped_source() {
        let html = md_to_html("Inline $x^2 + y_1$ and\n\n$$\\frac{a}{b}$$");
        assert!(
            html.contains("class=\"ody-math-pending\" data-display=\"false\">x^2 + y_1</span>"),
            "{html}"
        );
        assert!(
            html.contains("class=\"ody-math-pending\" data-display=\"true\">\\frac{a}{b}</span>"),
            "{html}"
        );
        assert!(!html.contains("<em>"), "{html}");
    }

    #[test]
    fn entity_math_and_typed_math_are_identical() {
        let entity = md_to_html("Math: $a &lt; b$ done.");
        let typed = md_to_html("Math: $a < b$ done.");
        assert_eq!(entity, typed);
        assert!(entity.contains("a &lt; b</span>"), "{entity}");
    }

    #[test]
    fn details_are_sanitized_before_restore() {
        let html =
            md_to_html("<details><summary>x</summary><img src=x onerror=alert(1)></details>");
        assert!(html.contains("<details"), "{html}");
        assert!(!html.contains("onerror"), "{html}");
        assert!(!html.contains("___ALLOWED_HTML_"), "{html}");
    }

    #[test]
    fn hostile_link_targets_are_dropped() {
        let html = md_to_html("[click](javascript:alert(1))");
        assert!(!html.to_ascii_lowercase().contains("javascript:"), "{html}");
        assert!(html.contains("click"), "{html}");
    }

    #[test]
    fn safely_linked_html_is_never_rendered_unsanitized() {
        let html = md_to_html("<a href=\"javascript:alert(1)\" onclick=\"x\">bad</a>");
        assert!(!html.to_ascii_lowercase().contains("javascript:"), "{html}");
        assert!(!html.contains("onclick"), "{html}");
        assert!(!html.contains("___ALLOWED_HTML_"), "{html}");
    }

    #[test]
    fn common_markdown_base_parse_sanitizes_raw_html() {
        let html = common_markdown_to_html(
            "## Title\n\nA ~~gone~~ **bold** [site](https://example.com).\n\n<script>alert(1)</script>",
        );
        assert!(html.contains("<h2>Title</h2>"), "{html}");
        assert!(html.contains("<del>gone</del>"), "{html}");
        assert!(html.contains("<strong>bold</strong>"), "{html}");
        assert!(html.contains("href=\"https://example.com\""), "{html}");
        assert!(!html.contains("alert(1)"), "{html}");
        assert!(!html.contains("<script"), "{html}");
    }

    #[test]
    fn squash_outside_code_leaves_fences_alone() {
        let input = "a  \nb\n\n\n\nc\n```\nx   \n\n\n\ny\n```\nz  \n";
        let expected = "a\nb\n\nc\n```\nx   \n\n\n\ny\n```\nz\n";
        assert_eq!(squash_outside_code(input), expected);
    }

    #[test]
    fn content_blocks_flatten_in_order() {
        let blocks = [
            ContentBlock::Text("one".to_owned()),
            ContentBlock::ImageUrl,
            ContentBlock::Text("two".to_owned()),
        ];
        assert_eq!(render_content(&blocks), "one\n[image]\ntwo");
    }

    #[test]
    fn output_never_contains_inline_styles() {
        let html = md_to_html(
            "| A | B |\n|---|---|\n| 1 | 2 |\n\n<details><summary style=\"color:red\">x</summary>y</details>\n\n```python\nprint(1)\n```",
        );
        assert!(!html.contains("style="), "{html}");
    }

    #[test]
    fn safe_link_url_rejects_everything_outside_the_allowlist() {
        assert_eq!(safe_link_url("vbscript:msgbox(1)"), "");
        assert_eq!(safe_link_url("  #note-1  "), "#note-1");
    }
}
