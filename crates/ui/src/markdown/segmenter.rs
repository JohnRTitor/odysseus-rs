//! The streaming-markdown segmenter: how much of a growing reply can be frozen.
//!
//! Ported from `static/js/streamingSegmenter.js`. Re-rendering the whole
//! accumulated reply on every token is O(N²) and recreates DOM nodes, which makes
//! code-block hover buttons flicker. The fix is to freeze the leading part that
//! can no longer change and only re-render the growing tail.
//!
//! The contract, and the property the tests pin, is:
//!
//! ```text
//! let n = split_finalized(text, committed);
//! render(&text[..n]) + render(&text[n..]) == render(text)
//! ```
//!
//! **A renderer difference worth knowing.** The JS original's safety check has a
//! real case to catch: its `markdown.js` turns `- a\n\n- b` into ONE loose `<ul>`,
//! so a cut between the items would change the DOM. `pulldown-cmark`, which this
//! port uses, emits TWO `<ul>`s for the same input, so that cut is already safe
//! and `cut_is_render_safe` is a no-op there. The check is kept because it is the
//! contract's enforcement and because any future renderer change could reintroduce
//! a cross-block construct — but a mutation that makes it always-true does not
//! break the current suite. The proptest's render invariant is the real guard.
//!
//! Offsets here are **byte** offsets into the source. The JS original uses UTF-16
//! code units; for ASCII they coincide, and for multi-byte text every comparison
//! is still on the same string, so the invariant holds. Callers must treat the
//! returned offset as opaque, never as a character count.

use super::pipeline::md_to_html;

/// A fenced-code delimiter line: up to three leading spaces, then at least three
/// backticks or tildes, then an optional info string.
fn fence_line(line: &str) -> Option<(&str, &str)> {
    // Count the leading spaces explicitly: a bare `trim_start_matches` would
    // accept an arbitrarily indented line, which is not a fence in CommonMark.
    let leading = line.len() - line.trim_start_matches(' ').len();
    if leading > 3 {
        return None;
    }
    let body = &line[leading..];
    // The marker is a run of ONE character, not of either fence character:
    // `` ```~~~ `` is a three-backtick fence with info string `~~~`.
    let marker_char = *body.as_bytes().first()?;
    if marker_char != b'`' && marker_char != b'~' {
        return None;
    }
    let marker_len = body.bytes().take_while(|byte| *byte == marker_char).count();
    if marker_len < 3 {
        return None;
    }
    let info = &body[marker_len..];
    // CommonMark forbids backticks only in the info string of a BACKTICK fence;
    // a tilde fence's info may contain them.
    if marker_char == b'`' && info.as_bytes().contains(&b'`') {
        return None;
    }
    Some((&body[..marker_len], info))
}

/// A candidate cut point found while scanning at top level.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Boundary {
    /// Byte offset the finalized side ends at.
    offset: usize,
    /// A closed fence is unconditionally safe: nothing can merge into it.
    after_closed_fence: bool,
}

/// Scans `text` from `from_offset`, which must be a previously finalized boundary
/// (never inside a fence), and collects the candidate cuts.
fn find_boundaries(text: &str, from_offset: usize) -> (Vec<Boundary>, bool) {
    let mut boundaries = Vec::new();
    let bytes = text.as_bytes();
    let mut in_fence = false;
    let mut fence_marker: String = String::new();
    let mut i = from_offset.min(text.len());

    while i < text.len() {
        let nl = bytes[i..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|p| i + p);
        let line_end = nl.unwrap_or(text.len());
        let after_nl = nl.map_or(text.len(), |n| n + 1);
        let line = &text[i..line_end];

        if let Some((marker, info)) = fence_line(line) {
            if !in_fence {
                in_fence = true;
                fence_marker.clear();
                fence_marker.push_str(marker);
            } else if marker.as_bytes()[0] == fence_marker.as_bytes()[0]
                && marker.len() >= fence_marker.len()
                && info.trim().is_empty()
            {
                in_fence = false;
                fence_marker.clear();
                boundaries.push(Boundary {
                    offset: after_nl,
                    after_closed_fence: true,
                });
            }
            i = after_nl;
        } else if !in_fence && line.trim().is_empty() {
            // Consume the whole blank run; the finalized side owns the separator
            // so the live tail starts at a non-blank line.
            let mut j = after_nl;
            while j < text.len() {
                let nl2 = bytes[j..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .map(|p| j + p);
                let end2 = nl2.unwrap_or(text.len());
                if !text[j..end2].trim().is_empty() {
                    break;
                }
                if let Some(n) = nl2 {
                    j = n + 1;
                } else {
                    j = text.len();
                    break;
                }
            }
            boundaries.push(Boundary {
                offset: j,
                after_closed_fence: false,
            });
            i = j;
        } else {
            i = after_nl;
        }
    }
    (boundaries, in_fence)
}

/// Does cutting between `before` and `after` leave the render unchanged?
///
/// This is a self-verifying safety check rather than a hand-coded grammar: loose
/// lists, setext headings, lazy blockquote continuations and tables are all caught
/// by comparing the render directly. If the renderer is non-deterministic the
/// check can only produce a false negative, so the bias is toward under-finalizing
/// — which is the safe direction.
fn cut_is_render_safe(before: &str, after: &str) -> bool {
    md_to_html(before) + &md_to_html(after) == md_to_html(&format!("{before}{after}"))
}

/// How many leading bytes of `text` can be finalized without changing the render.
///
/// `committed` must be a value this function returned earlier for a prefix of
/// `text`; the result is always in `committed..=text.len()`. A closed fence is
/// finalized unconditionally; a prose boundary is finalized only when a following
/// non-empty block exists and the local render equivalence check passes.
#[must_use]
pub fn split_finalized(text: &str, committed: usize) -> usize {
    let (boundaries, _) = find_boundaries(text, committed);
    let mut best = committed.min(text.len());
    let mut seg_start = best;

    for (index, boundary) in boundaries.iter().enumerate() {
        if boundary.after_closed_fence {
            best = boundary.offset;
        } else {
            let next_offset = boundaries
                .get(index + 1)
                .map_or(text.len(), |next| next.offset);
            let before = &text[seg_start..boundary.offset];
            let after = &text[boundary.offset..next_offset];
            if !after.trim().is_empty() && cut_is_render_safe(before, after) {
                best = boundary.offset;
            }
        }
        seg_start = boundary.offset;
    }
    best
}

/// A still-open fence at the start of `text`, for the renderer's append mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFence {
    /// The fence's info string's first word — the language.
    pub lang: String,
    /// Byte offset of the first code character.
    pub content_start: usize,
}

/// Describes an open fence at the start of `text`, or `None` when there is none.
///
/// The opener line must be complete (newline-terminated) so the language is known
/// before append mode begins. A fence that closes is `None`: the normal finalize
/// path handles it.
#[must_use]
pub fn describe_open_fence(text: &str) -> Option<OpenFence> {
    let first_nl = text.find('\n')?;
    let opener = &text[..=first_nl];
    let (marker, info) = fence_line(&text[..first_nl])?;
    let content_start = opener.len();

    let mut i = content_start;
    while i < text.len() {
        let nl = text[i..].find('\n').map(|p| i + p);
        let line = &text[i..nl.unwrap_or(text.len())];
        if let Some((close_marker, close_info)) = fence_line(line)
            && close_marker.as_bytes()[0] == marker.as_bytes()[0]
            && close_marker.len() >= marker.len()
            && close_info.trim().is_empty()
        {
            return None;
        }
        match nl {
            Some(n) => i = n + 1,
            None => break,
        }
    }

    let lang = info
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_owned();
    Some(OpenFence {
        lang,
        content_start,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The JS contract: splitting at `n` must not change the rendered DOM.
    fn split_is_render_equivalent(text: &str, n: usize) -> bool {
        md_to_html(&text[..n]) + &md_to_html(&text[n..]) == md_to_html(text)
    }

    #[test]
    fn nothing_is_finalized_while_a_single_block_is_still_streaming() {
        assert_eq!(split_finalized("an incomplete paragra", 0), 0);
    }

    #[test]
    fn the_first_of_two_blank_line_separated_paragraphs_is_finalized() {
        let text = "para one\n\npara two";
        let n = split_finalized(text, 0);
        assert_eq!(n, "para one\n\n".len());
        assert!(split_is_render_equivalent(text, n));
    }

    #[test]
    fn the_last_still_growing_block_never_finalizes() {
        let text = "done\n\nstill going";
        let n = split_finalized(text, 0);
        assert!(n <= "done\n\n".len());
        assert!(split_is_render_equivalent(text, n));
    }

    #[test]
    fn a_closed_fence_is_finalized_immediately_even_as_the_last_block() {
        // The original flicker scenario: freeze the code block so its hover
        // buttons stop being recreated on every later token.
        let text = "Here:\n\n```python\nprint(1)\n```";
        let n = split_finalized(text, 0);
        assert!(
            n >= text.len() - 1,
            "expected the whole closed fence finalized, got {n} of {}",
            text.len()
        );
        assert!(split_is_render_equivalent(text, n));
    }

    #[test]
    fn nothing_inside_an_open_fence_is_finalized() {
        let text = "intro\n\n```python\nprint(1)\nprint(2)";
        let n = split_finalized(text, 0);
        assert!(
            n <= "intro\n\n".len(),
            "must not finalize into an open fence, got {n}"
        );
        assert!(split_is_render_equivalent(text, n));
    }

    #[test]
    fn a_loose_list_is_not_split_at_its_blank_lines() {
        let text = "- a\n\n- b\n\nafter";
        let n = split_finalized(text, 0);
        assert!(split_is_render_equivalent(text, n));
        // A loose list is a single block: either nothing or the WHOLE list.
        // A cut between the two items would turn one <ul> into two.
        assert!(
            n == 0 || n >= "- a\n\n- b\n\n".len(),
            "loose list was cut at {n}"
        );
    }

    #[test]
    fn committed_is_monotonic_across_a_stream() {
        let text = "para one\n\npara two\n\n```python\nprint(1)\n```\n\ntail";
        let mut committed = 0;
        for len in 0..=text.len() {
            // Only byte boundaries are valid prefixes for a String slice; the
            // corpus is ASCII, so every offset is one.
            let prefix = &text[..len];
            let next = split_finalized(prefix, committed);
            assert!(next >= committed, "committed went backwards at {len}");
            assert!(next <= prefix.len(), "finalized past the prefix at {len}");
            committed = next;
        }
    }

    #[test]
    fn describe_open_fence_reports_language_and_content_start() {
        let text = "```python\nprint(1)\nprint(2)";
        let open = describe_open_fence(text).expect("open fence");
        assert_eq!(open.lang, "python");
        assert_eq!(open.content_start, "```python\n".len());
        assert_eq!(&text[open.content_start..], "print(1)\nprint(2)");
    }

    #[test]
    fn describe_open_fence_returns_none_once_it_closes() {
        let text = "```python\nprint(1)\n```";
        assert_eq!(describe_open_fence(text), None);
    }

    #[test]
    fn describe_open_fence_needs_a_complete_opener_line() {
        assert_eq!(describe_open_fence("```pyt"), None);
    }

    proptest::proptest! {
        #[test]
        fn the_split_preserves_the_render_for_generated_markdown(
            first in proptest::prelude::prop::string::string_regex("[a-z ]{1,40}").expect("regex"),
            second in proptest::prelude::prop::string::string_regex("[a-z ]{1,40}").expect("regex"),
        ) {
            let text = format!("{first}\n\n{second}");
            let n = split_finalized(&text, 0);
            proptest::prelude::prop_assert!(
                split_is_render_equivalent(&text, n),
                "split at {n} changed the render of {text:?}"
            );
        }
    }
}

#[cfg(test)]
mod fence_regressions {
    use super::*;

    #[test]
    fn an_info_bearing_line_is_not_a_closing_fence() {
        // A closing fence may not carry an info string, so ```rust here is code
        // content and the fence is still open.
        let text = "```python\n```rust\nlet x = 1;";
        assert!(
            describe_open_fence(text).is_some(),
            "an info-bearing line must not close the fence"
        );
    }

    #[test]
    fn tildes_after_backticks_are_info_not_part_of_the_marker() {
        let text = "```~~~\ncode";
        let open = describe_open_fence(text).expect("backtick fence");
        assert_eq!(open.lang, "~~~");
        assert_eq!(open.content_start, "```~~~\n".len());
    }

    #[test]
    fn a_tilde_fence_may_have_a_backtick_in_its_info() {
        let text = "~~~`code`\nbody";
        let open = describe_open_fence(text).expect("tilde fence");
        assert_eq!(open.lang, "`code`");
    }

    #[test]
    fn a_backtick_fence_may_not_have_a_backtick_in_its_info() {
        assert_eq!(describe_open_fence("```a`b\nbody"), None);
    }
}

#[cfg(test)]
mod corpus_invariant {
    use super::*;

    fn split_is_render_equivalent(text: &str, n: usize) -> bool {
        md_to_html(&text[..n]) + &md_to_html(&text[n..]) == md_to_html(text)
    }

    /// The constructs `cut_is_render_safe` exists to guard, driven the way
    /// `invariant.test.mjs` drives them: every prefix, committed monotonically,
    /// with the finalized HTML plus the live tail compared to the full render.
    #[test]
    fn the_freeze_split_stays_render_equivalent_for_every_prefix_of_the_corpus() {
        const CORPUS: &[&str] = &[
            "plain paragraph",
            "para one\n\npara two\n\npara three",
            "- a\n\n- b\n\nafter",
            "1. one\n2. two\n\noutro",
            "Title\n=====\n\nbody",
            "> quoted\n> more\n\noutside",
            "Here:\n\n```python\nprint(1)\n```\n\ntail",
            "intro\n\n```python\nprint(1)\nprint(2)",
            "| a | b |\n|---|---|\n| 1 | 2 |\n\nafter",
            "<think>reason</think>\nanswer",
            "text with **bold** and *em* across\n\nparagraphs",
        ];

        for text in CORPUS {
            let mut committed = 0;
            for len in 0..=text.len() {
                if !text.is_char_boundary(len) {
                    continue;
                }
                let prefix = &text[..len];
                let next = split_finalized(prefix, committed);
                assert!(next >= committed, "committed went backwards in {text:?}");
                assert!(next <= prefix.len(), "past the prefix in {text:?}");
                assert!(
                    split_is_render_equivalent(prefix, next),
                    "invariant broke at {len} of {text:?}: split at {next}"
                );
                committed = next;
            }
        }
    }
}
