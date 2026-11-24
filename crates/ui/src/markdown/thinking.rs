//! Thinking-block extraction and rendering, ported from `extractThinkingBlocks`,
//! `normalizeThinkingMarkup`, `processWithThinking` and `createCollapsible`.

#![expect(
    clippy::expect_used,
    reason = "all reasoning-markup patterns are compile-time constants pinned by the unit tests"
)]

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::{escape::escape_html, pipeline::md_to_html};

/// The result of splitting a model reply into reasoning and visible content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThinkingBlocks {
    /// All complete reasoning blocks, merged into one when there were several.
    pub thinking_blocks: Vec<String>,
    /// The reply with every reasoning block removed and trimmed.
    pub content: String,
    /// The `time="…"` attribute of the first `<think>` tag, when present.
    pub thinking_time: Option<String>,
}

static OPEN_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<(?:think(?:ing)?|thought)(?:\s+[^>]*)?>")
        .expect("think open tag is a compile-time constant")
});
static CLOSE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</(?:think(?:ing)?|thought)>")
        .expect("think close tag is a compile-time constant")
});
static CHANNEL_THOUGHT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<\|channel>thought")
        .expect("channel thought opener is a compile-time constant")
});
static CHANNEL_CLOSE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)<channel\|>").expect("channel closer is a compile-time constant")
});
static REASONING_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*(?:thinking(?:\s+process)?\s*:|the user |user wants|we need |",
        r"i need |i should |i will |i'll |i am going |",
        r"let me (?:think|look|see|check|read|review|analyze|parse|figure|draft|write)|",
        r"they are |the question |i can )"
    ))
    .expect("reasoning prefix is a compile-time constant")
});

/// The *narrow* fallback prefix from the last branch of `normalizePlainThinking`
/// (`markdown.js:360`). It deliberately differs from [`REASONING_PREFIX`]:
/// `i need to ` replaces `i need `, and `they are `, `the question ` and `i can `
/// are absent. Using the broad regex here would hide a legitimate answer such as
/// "I need help with this" inside a collapsed thinking section with no visible
/// reply. The broad regex still guards entry to the helper (`:220`).
static REASONING_PREFIX_FALLBACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)^\s*(?:thinking(?:\s+process)?\s*:|the user |user wants|we need |",
        r"let me (?:think|look|see|check|read|review|analyze|parse|figure|draft|write)|",
        r"i need to |i should |i will |i'll |i am going )"
    ))
    .expect("reasoning fallback prefix is a compile-time constant")
});

macro_rules! thinking_regex {
    ($name:ident, $pattern:expr, $reason:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pattern).expect($reason));
    };
}

thinking_regex!(
    MM_OPEN,
    r"(?i)<mm:think(\s+[^>]*)?>",
    "namespaced think opener is constant"
);
thinking_regex!(
    MM_CLOSE,
    r"(?i)</mm:think>",
    "namespaced think closer is constant"
);
thinking_regex!(
    THOUGHT_OPEN,
    r"(?i)<thought(\s+[^>]*)?>",
    "thought opener is constant"
);
thinking_regex!(
    THOUGHT_CLOSE,
    r"(?i)</thought>",
    "thought closer is constant"
);
thinking_regex!(
    GEMMA_THOUGHT_CHANNEL,
    r"(?is)<\|channel>thought\s*\n?([\s\S]*?)<channel\|>\s*",
    "gemma thought channel is constant"
);
thinking_regex!(
    GEMMA_RESPONSE_CHANNEL,
    r"(?is)<\|channel>response\s*\n?([\s\S]*?)<channel\|>",
    "gemma response channel is constant"
);
thinking_regex!(
    GEMMA_RESPONSE_OPEN,
    r"(?i)<\|channel>response\s*\n?",
    "bare gemma response opener is constant"
);
thinking_regex!(
    GEMMA_CLOSE,
    r"(?i)<channel\|>",
    "bare gemma channel closer is constant"
);

/// Normalize vendor-specific reasoning markup into the shared `<think>` form.
///
/// `MiniMax` emits `<mm:think>`, Mistral `<thought>` and Gemma the
/// `<|channel>thought…<channel|>` pair. All are folded into one parser so the
/// rest of the pipeline only ever sees `<think>`.
#[must_use]
pub fn normalize_thinking_markup(text: &str) -> String {
    if text.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    out = MM_OPEN.replace_all(&out, "<think$1>").into_owned();
    out = MM_CLOSE.replace_all(&out, "</think>").into_owned();
    out = THOUGHT_OPEN.replace_all(&out, "<think$1>").into_owned();
    out = THOUGHT_CLOSE.replace_all(&out, "</think>").into_owned();
    out = GEMMA_THOUGHT_CHANNEL
        .replace_all(&out, |caps: &Captures<'_>| {
            let thought = caps[1].trim();
            if thought.is_empty() {
                String::new()
            } else {
                format!("<think>{thought}</think>\n")
            }
        })
        .into_owned();
    out = GEMMA_RESPONSE_CHANNEL.replace_all(&out, "$1").into_owned();
    out = GEMMA_RESPONSE_OPEN.replace_all(&out, "").into_owned();
    GEMMA_CLOSE.replace_all(&out, "").into_owned()
}

/// Whether text begins with a reasoning preamble rather than a real reply.
#[must_use]
pub fn starts_with_reasoning_prefix(text: &str) -> bool {
    REASONING_PREFIX.is_match(text)
}

/// Whether the text contains more reasoning openers than closers.
#[must_use]
pub fn has_unclosed_think_tag(text: &str) -> bool {
    let normalized = normalize_thinking_markup(text);
    let opens =
        OPEN_TAG.find_iter(&normalized).count() + CHANNEL_THOUGHT.find_iter(&normalized).count();
    let closes =
        CLOSE_TAG.find_iter(&normalized).count() + CHANNEL_CLOSE.find_iter(&normalized).count();
    opens > closes
}

const REPLY_STARTS: &[&str] = &[
    "Hey",
    "Hi ",
    "Hi!",
    "Hello",
    "Sure",
    "Yes",
    "No ",
    "No,",
    "Yo",
    "OK",
    "Here",
    "Absolutely",
    "Of course",
    "Great",
    "Alright",
    "Thanks",
    "Welcome",
    "Good ",
    "I'm happy",
    "I'd be",
];

fn escape_for_regex(value: &str) -> String {
    let mut out = String::with_capacity(value.len() * 2);
    for ch in value.chars() {
        if matches!(
            ch,
            '.' | '*' | '+' | '?' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

static PREFIX_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(thinking(?:\s+process)?\s*:)\s*")
        .expect("thinking prefix is a compile-time constant")
});
static PARAGRAPH_BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
    let alternatives = REPLY_STARTS
        .iter()
        .map(|value| escape_for_regex(value))
        .collect::<Vec<_>>()
        .join("|");
    Regex::new(&format!(
        r"(?i)^([\s\S]*?)\n\n({alternatives}|I |What|Let|This |As )([\s\S]*)$"
    ))
    .expect("reply boundary is a compile-time constant")
});
static REPLY_START_AFTER_SENTENCE: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    REPLY_STARTS
        .iter()
        .map(|prefix| {
            Regex::new(&format!(
                r"(?i)[.!?]\s*({escaped})",
                escaped = escape_for_regex(prefix)
            ))
            .expect("reply start after sentence is a compile-time constant")
        })
        .collect()
});

/// Turn a model's plain-language preamble into an explicit `<think>` block.
fn normalize_plain_thinking(text: &str) -> String {
    if text.is_empty() {
        return text.to_owned();
    }
    let normalized = normalize_thinking_markup(text);
    if normalized.to_ascii_lowercase().contains("<think") {
        return normalized;
    }
    let trimmed = normalized.trim_start();
    if !starts_with_reasoning_prefix(trimmed) {
        return normalized;
    }

    // The browser builds a lookahead for the first reply sentence. The Rust
    // regex engine has no lookahead, so capture that sentence and re-emit it.
    if let Some(caps) = PARAGRAPH_BOUNDARY.captures(trimmed) {
        let think_block = PREFIX_ONLY.replace(&caps[1], "").trim().to_owned();
        let reply = format!("{}{}", &caps[2], &caps[3]);
        if !think_block.is_empty() && !reply.is_empty() {
            return format!("<think>{think_block}</think>\n\n{reply}");
        }
    }

    let lines = trimmed.split('\n').collect::<Vec<_>>();
    for (index, line) in lines.iter().enumerate().skip(1) {
        let line = line.trim();
        if line.is_empty() || !REPLY_STARTS.iter().any(|prefix| line.starts_with(prefix)) {
            continue;
        }
        let think_block = PREFIX_ONLY
            .replace(&lines[..index].join("\n"), "")
            .trim()
            .to_owned();
        let reply = lines[index..].join("\n").trim().to_owned();
        if !think_block.is_empty() && !reply.is_empty() {
            return format!("<think>{think_block}</think>\n{reply}");
        }
    }

    let without_prefix = PREFIX_ONLY.replace(trimmed, "").into_owned();
    for regex in &*REPLY_START_AFTER_SENTENCE {
        if let Some(found) = regex.find(&without_prefix)
            && found.start() > 20
        {
            let think_block = without_prefix[..=found.start()].trim().to_owned();
            let reply = without_prefix[found.start() + 1..].trim().to_owned();
            if !think_block.is_empty() && !reply.is_empty() {
                return format!("<think>{think_block}</think>\n{reply}");
            }
        }
    }

    if REASONING_PREFIX_FALLBACK.is_match(trimmed) {
        let think_block = without_prefix.trim();
        if !think_block.is_empty() {
            return format!("<think>{think_block}</think>");
        }
    }
    normalized
}

static SHORT_THEN_REAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)<think(?:ing)?(?:\s+[^>]*)?>.{0,30}</think(?:ing)?>\s*([\s\S]*?)</think(?:ing)?>",
    )
    .expect("short-then-real collapse is a compile-time constant")
});
static MERGE_ADJACENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)</think(?:ing)?>\s*<think(?:ing)?(?:\s+[^>]*)?>")
        .expect("adjacent think merge is a compile-time constant")
});
static TIME_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<think(?:ing)?\s+time="([0-9.]+)""#)
        .expect("think time attribute is a compile-time constant")
});
static STRIP_TIME_ATTR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<think(?:ing)?\s+time="[0-9.]+""#)
        .expect("think time strip is a compile-time constant")
});
static THINK_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<think(?:ing)?(?:\s+[^>]*)?>([\s\S]*?)</think(?:ing)?>")
        .expect("think block is a compile-time constant")
});
static STRAY_OPENER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^\s*<think(?:ing)?(?:\s+[^>]*)?>([\s\S]*)$")
        .expect("stray think opener is a compile-time constant")
});
static TAIL_OPENER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)<think(?:ing)?(?:\s+[^>]*)?>[\s\S]*$")
        .expect("truncated think opener is a compile-time constant")
});
static LEAKED_THOUGHT_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^<\|channel>thought\s*\n?")
        .expect("leaked thought prefix is a compile-time constant")
});
static ORPHAN_CLOSER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?is)^([\s\S]+?)</think(?:ing)?>")
        .expect("orphan think closer is a compile-time constant")
});

/// Extract all complete reasoning blocks and the remaining reply content.
#[must_use]
pub fn extract_thinking_blocks(text: &str) -> ThinkingBlocks {
    let mut normalized = SHORT_THEN_REAL
        .replace_all(&normalize_plain_thinking(text), |caps: &Captures<'_>| {
            format!("<think>{}</think>", caps[1].trim())
        })
        .into_owned();
    normalized = MERGE_ADJACENT.replace_all(&normalized, "\n\n").into_owned();

    let thinking_time = TIME_ATTR
        .captures(&normalized)
        .map(|caps| caps[1].to_owned());
    normalized = STRIP_TIME_ATTR
        .replace_all(&normalized, "<think")
        .into_owned();

    let mut thinking_blocks = THINK_BLOCK
        .captures_iter(&normalized)
        .filter_map(|caps| {
            let content = caps[1].trim();
            (!content.is_empty()).then(|| content.to_owned())
        })
        .collect::<Vec<_>>();
    let mut clean_content = THINK_BLOCK.replace_all(&normalized, "").into_owned();

    if has_unclosed_think_tag(&normalized)
        && let Some(gemma_start) = CHANNEL_THOUGHT
            .find(&clean_content)
            .map(|found| found.start())
    {
        let leaked = LEAKED_THOUGHT_PREFIX
            .replace(&clean_content[gemma_start..], "")
            .trim()
            .to_owned();
        if gemma_start == 0 && !leaked.is_empty() {
            thinking_blocks.push(leaked);
        }
        clean_content.truncate(gemma_start);
    } else if has_unclosed_think_tag(&normalized) {
        if let Some(caps) = STRAY_OPENER.captures(&clean_content) {
            clean_content = caps[1].to_owned();
        } else {
            clean_content = TAIL_OPENER.replace_all(&clean_content, "").into_owned();
        }
    }

    if let Some(caps) = ORPHAN_CLOSER.captures(&clean_content) {
        let leaked = caps[1].trim();
        if !leaked.is_empty() {
            thinking_blocks.push(leaked.to_owned());
        }
        clean_content = clean_content[caps[0].len()..].to_owned();
    }
    clean_content = CLOSE_TAG.replace_all(&clean_content, "").into_owned();

    let thinking_blocks = if thinking_blocks.len() > 1 {
        vec![thinking_blocks.join("\n\n")]
    } else {
        thinking_blocks
    };

    ThinkingBlocks {
        thinking_blocks,
        content: clean_content.trim().to_owned(),
        thinking_time,
    }
}

fn create_thinking_section(content: &str, index: usize, thinking_time: Option<&str>) -> String {
    let id = format!("thinking-{}-{index}", super::escape::stable_id(content));
    let time = thinking_time
        .map(|value| format!("<span class=\"thinking-time\">{value}s</span>"))
        .unwrap_or_default();
    format!(
        "<div class=\"thinking-section\">\n\
           <div class=\"thinking-header\" data-thinking-id=\"{id}\">\n\
             <div class=\"thinking-header-left\"><span>View thinking process</span></div>\n\
             <div class=\"flex items-center gap-1.5\">{time}<span class=\"thinking-toggle\" id=\"{id}-toggle\"></span></div>\n\
           </div>\n\
           <div class=\"thinking-content\" id=\"{id}\"><div class=\"thinking-content-inner\">{}</div></div>\n\
         </div>",
        md_to_html(content)
    )
}

fn create_task_completed_marker() -> &'static str {
    "<div class=\"task-completed-marker\" role=\"status\" aria-label=\"Task completed\">\n\
       <span class=\"task-completed-icon\" aria-hidden=\"true\">\n\
         <svg viewBox=\"0 0 24 24\" width=\"14\" height=\"14\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2.6\" stroke-linecap=\"round\" stroke-linejoin=\"round\"><polyline points=\"20 6 9 17 4 12\"/></svg>\n\
       </span>\n\
       <span>Task completed</span>\n\
     </div>"
}

static DONE_ONLY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*\[DONE\]\s*$").expect("DONE marker is a compile-time constant")
});
static TRAILING_DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:^|\n)\s*\[DONE\]\s*$").expect("trailing DONE is a compile-time constant")
});
static STRIP_TRAILING_DONE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\n?\s*\[DONE\]\s*$").expect("DONE strip is a compile-time constant")
});

/// Render a reply that may contain reasoning blocks, markdown and a task marker.
#[must_use]
pub fn process_with_thinking(text: &str) -> String {
    let ThinkingBlocks {
        thinking_blocks,
        content,
        thinking_time,
    } = extract_thinking_blocks(text);
    let mut visible = content;
    let done_only = DONE_ONLY.is_match(&visible);
    let had_trailing_done = !done_only && TRAILING_DONE.is_match(&visible);

    let mut html =
        thinking_blocks
            .iter()
            .enumerate()
            .fold(String::new(), |mut acc, (index, block)| {
                acc.push_str(&create_thinking_section(
                    block,
                    index,
                    thinking_time.as_deref(),
                ));
                acc
            });

    if done_only {
        html.push_str(create_task_completed_marker());
    } else {
        if had_trailing_done {
            visible = STRIP_TRAILING_DONE
                .replace(&visible, "")
                .trim_end()
                .to_owned();
        }
        if !visible.is_empty() {
            html.push_str(&md_to_html(&visible));
        }
        if had_trailing_done {
            html.push_str(create_task_completed_marker());
        }
    }
    html
}

/// Build a generic collapsible section reusing the thinking-dropdown styling.
///
/// The browser version uses `Date.now()` and `Math.random()` for its id; a
/// content hash keeps server and client output identical and tests
/// deterministic. The label is HTML-escaped before it reaches `data-label`.
#[must_use]
pub fn create_collapsible(content_markdown: &str, label: &str) -> String {
    let hash = super::escape::stable_id(&format!("{label}\0{content_markdown}"));
    let id = format!("collapse-{hash}-{hash}");
    let safe_label = escape_html(label);
    format!(
        "<div class=\"thinking-section\">\n\
           <div class=\"thinking-header\" data-thinking-id=\"{id}\">\n\
             <div class=\"thinking-header-left\"><span data-label=\"{safe_label}\">View {safe_label}</span></div>\n\
             <div class=\"flex items-center gap-1.5\"><span class=\"thinking-toggle\" id=\"{id}-toggle\"></span></div>\n\
           </div>\n\
           <div class=\"thinking-content\" id=\"{id}\"><div class=\"thinking-content-inner\">{}</div></div>\n\
         </div>",
        md_to_html(content_markdown)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemma_thought_channel_becomes_a_thinking_section() {
        let html =
            process_with_thinking("<|channel>thought\ninternal reasoning<channel|>Final answer.");
        assert!(html.contains("thinking-section"), "{html}");
        assert!(html.contains("internal reasoning"), "{html}");
        assert!(html.contains("<p>Final answer.</p>"), "{html}");
        assert!(!html.contains("<|channel>"), "{html}");
        assert!(!html.contains("&lt;|channel&gt;"), "{html}");
    }

    /// Oracle: `markdown.js:360` uses a NARROWER fallback prefix than
    /// `startsWithReasoningPrefix` (`:289`). The extra phrases in the broad
    /// regex (`i need `, `they are `, `the question `, `i can `) must not make a
    /// whole legitimate reply collapse into a hidden thinking section.
    #[test]
    fn plain_replies_that_only_match_the_broad_prefix_stay_visible() {
        for reply in [
            "I need help with this",
            "They are going to arrive soon",
            "The question is whether this works",
            "I can do that for you",
        ] {
            let html = process_with_thinking(reply);
            assert!(!html.contains("thinking-section"), "{reply} -> {html}");
            assert!(html.contains(reply), "{reply} -> {html}");
        }
        // The narrow fallback still hides a genuine reasoning preamble.
        let html = process_with_thinking("I need to work through the steps first");
        assert!(html.contains("thinking-section"), "{html}");
    }

    #[test]
    fn empty_gemma_thought_channel_is_dropped() {
        let html = process_with_thinking("<|channel>thought\n<channel|>Final answer.");
        assert!(!html.contains("thinking-section"), "{html}");
        assert!(html.contains("<p>Final answer.</p>"), "{html}");
    }

    #[test]
    fn gemma_response_channel_is_unwrapped() {
        let html = process_with_thinking(
            "<|channel>thought\ninternal reasoning<channel|><|channel>response\nFinal answer.<channel|>",
        );
        assert!(html.contains("thinking-section"), "{html}");
        assert!(html.contains("<p>Final answer.</p>"), "{html}");
        assert!(!html.contains("<|channel>"), "{html}");
    }

    #[test]
    fn thought_tag_is_extracted() {
        let result = extract_thinking_blocks("<thought>internal reasoning</thought>Final answer.");
        assert_eq!(result.thinking_blocks, ["internal reasoning"]);
        assert_eq!(result.content, "Final answer.");
    }

    #[test]
    fn vendor_tags_are_normalized() {
        assert_eq!(
            normalize_thinking_markup("<mm:think>a</mm:think><thought>b</thought>"),
            "<think>a</think><think>b</think>"
        );
        assert!(has_unclosed_think_tag("<think>unfinished"));
        assert!(!has_unclosed_think_tag("<think>done</think>"));
    }

    #[test]
    fn plain_reasoning_preamble_is_wrapped() {
        let result = extract_thinking_blocks("The user wants a summary.\n\nHere it is.");
        assert_eq!(result.thinking_blocks, ["The user wants a summary."]);
        assert_eq!(result.content, "Here it is.");
    }

    #[test]
    fn done_marker_renders_the_completion_badge() {
        let html = process_with_thinking("  [DONE]  ");
        assert!(html.contains("task-completed-marker"), "{html}");
        assert!(!html.contains("<p>"), "{html}");
    }

    #[test]
    fn trailing_done_marker_is_removed_from_the_reply() {
        let html = process_with_thinking("All finished.\n\n[DONE]");
        assert!(html.contains("All finished."), "{html}");
        assert!(html.contains("task-completed-marker"), "{html}");
        assert!(!html.contains("DONE"), "{html}");
    }

    #[test]
    fn thinking_time_and_collapsible_use_classes_not_inline_styles() {
        let html = process_with_thinking("<think time=\"1.25\">why</think>Answer.");
        assert!(
            html.contains("<span class=\"thinking-time\">1.25s</span>"),
            "{html}"
        );
        assert!(!html.contains("style="), "{html}");
        let collapsible = create_collapsible("body", "image <desc>");
        assert!(
            collapsible.contains("data-label=\"image &lt;desc&gt;\""),
            "{collapsible}"
        );
        assert!(!collapsible.contains("style="), "{collapsible}");
    }
}
