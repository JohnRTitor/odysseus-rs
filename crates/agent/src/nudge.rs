//! The intent-without-action nudge.
//!
//! Ported from the inline block in `src/agent_loop.py` around lines 5480–5510.
//! Small models trained to verbalize plans before acting often say "let me check
//! the logs" and then finish without calling a tool. The loop injects one sharp
//! nudge ("you said you would X — call the actual tool now") and goes round
//! again. It is capped at [`MAX_NUDGES`] so a model that genuinely cannot use the
//! tool cannot pin the loop forever.
//!
//! This module holds the pure decision and the message text. The agent loop owns
//! the model call and the round counter, as with the verifier.

use odysseus_domain::thinking::strip_thinking;

/// Cap on nudges in one turn.
pub const MAX_NUDGES: u32 = 2;

/// Beyond this length an answer is not a "short promise" and must not be nudged.
///
/// A long answer that happens to contain "let me know" is a complete answer,
/// not a stalled one.
const MAX_PROMISE_CHARS: usize = 400;

/// The matched phrase, and the contextual hint the Python appends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Nudge {
    /// The exact phrase the model used, trimmed.
    pub phrase: String,
    /// The whole message the loop should append as a user turn.
    pub message: String,
}

/// Whether the round really looks like an unfinished promise.
///
/// Three conditions, all from the Python: a matched action-intent phrase, under
/// [`MAX_PROMISE_CHARS`] of real answer text, and no fenced code block. The real
/// text has `<think>` blocks stripped first — a round that only thought about
/// acting has not acted.
#[must_use]
pub fn looks_like_promise(round_text: &str, guide_only: bool) -> Option<String> {
    if guide_only {
        return None;
    }
    let real = strip_thinking(round_text);
    if real.chars().count() >= MAX_PROMISE_CHARS || real.contains("```") {
        return None;
    }
    match_intent_phrase(&real).map(str::to_owned)
}

/// Builds the nudge message for a matched phrase.
///
/// The Python adds a concrete Cookbook hint when the promise mentions logs,
/// output, tail or status: "check logs" is not an action when `list_served_models`
/// and `tail_serve_output` are available.
#[must_use]
pub fn nudge_message(phrase: &str) -> String {
    let lower = phrase.to_lowercase();
    let hint = if ["log", "logs", "output", "tail", "status"]
        .iter()
        .any(|word| lower.contains(word))
    {
        " If this is about a Cookbook/model serve, the concrete calls are: \
         `list_served_models` first, then `tail_serve_output` with the \
         session_id from the serve/list result. Never answer with \"check logs\" \
         when those tools are available."
    } else {
        ""
    };
    format!(
        "You said you would act: {phrase}. Call the actual tool now instead of \
         describing the action.{hint}"
    )
}

/// The policy for one turn: how many nudges have been used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NudgePolicy {
    /// Nudges already injected.
    pub used: u32,
}

impl NudgePolicy {
    /// Whether another nudge is allowed.
    #[must_use]
    pub const fn may_nudge(&self) -> bool {
        self.used < MAX_NUDGES
    }

    /// Records one nudge, saturating at the cap.
    pub fn record(&mut self) {
        self.used = self.used.saturating_add(1).min(MAX_NUDGES);
    }

    /// Whether the turn was cut off with the cap already exhausted — the
    /// Python's `intent_nudge_exhausted` event.
    #[must_use]
    pub const fn exhausted(&self) -> bool {
        self.used >= MAX_NUDGES
    }
}

/// Matches the Python's `_INTENT_RE` without pulling a regex dependency into
/// this crate.
///
/// The regex is `(?:^|\n)\s*(?:let me|i'll|...)\s+(?:tail|check|...)\b[^.\n]{0,140}`.
/// Both word lists are fixed, so a small scanner is enough and keeps the crate
/// dependency-light. The leading anchor matters: "I think they will let me know"
/// is not a promise to act.
fn match_intent_phrase(real: &str) -> Option<&str> {
    const LEADS: &[&str] = &[
        "let me",
        "i'll",
        "i will",
        "i need to",
        "we need to",
        "need to",
        "i should",
        "we should",
        "i must",
        "we must",
        "going to",
        "let's",
    ];
    const ACTIONS: &[&str] = &[
        "tail",
        "check",
        "investigate",
        "look at",
        "see",
        "read",
        "fetch",
        "inspect",
        "verify",
        "diagnose",
        "examine",
        "debug",
        "capture",
        "grab",
        "pull",
        "view",
        "run",
        "call",
        "trigger",
        "launch",
        "start",
        "kick off",
        "stop",
        "kill",
        "restart",
        "adopt",
        "serve",
        "register",
        "list",
        "search",
        "find",
        "query",
        "hit",
        "ping",
        "test",
        "use",
        "perform",
        "do",
    ];

    for start in line_starts(real) {
        let line = real[start..].trim_start();
        // `get(..n)` returns None when n splits a multi-byte char. A byte-length
        // check alone is not enough: model round text is arbitrary UTF-8 and
        // "éééé abc" must not panic here.
        let Some(lead) = LEADS.iter().find(|lead| {
            line.get(..lead.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(lead))
        }) else {
            continue;
        };
        let rest = line[lead.len()..].trim_start();
        let skipped = line.len() - lead.len() - rest.len();
        let Some(action) = ACTIONS.iter().find(|action| {
            rest.get(..action.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(action))
        }) else {
            continue;
        };

        // Python's `\b` after the action word: "checklist" is not "check".
        let after_action = skipped + lead.len() + action.len();
        if line[after_action..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_alphanumeric() || ch == '_')
        {
            continue;
        }

        // `[^.\n]{0,140}` — stop at the first full stop and never cross a line.
        let end = line
            .char_indices()
            .take_while(|(_, ch)| *ch != '.')
            .take(140)
            .map(|(i, ch)| i + ch.len_utf8())
            .last()
            .unwrap_or(0);
        let candidate = line[..end].trim_end();
        if !candidate.is_empty() {
            return Some(candidate);
        }
    }
    None
}

/// Byte offsets of the start of each line, including the first.
fn line_starts(text: &str) -> Vec<usize> {
    let mut out = vec![0];
    for (i, byte) in text.bytes().enumerate() {
        if byte == b'\n' && i + 1 < text.len() {
            out.push(i + 1);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_promise_is_recognised() {
        let phrase = looks_like_promise("Let me check the serve logs", false)
            .expect("short promise must be recognised");
        assert!(phrase.to_lowercase().starts_with("let me check"));
    }

    #[test]
    fn the_leading_anchor_matters() {
        // The phrase appears mid-sentence, not at the start of a line.
        assert_eq!(
            looks_like_promise("I think they will let me know", false),
            None
        );
    }

    #[test]
    fn a_long_answer_with_the_phrase_is_not_a_stall() {
        let text = format!(
            "Let me check that for you. {}",
            "a long answer. ".repeat(40)
        );
        assert_eq!(looks_like_promise(&text, false), None);
    }

    #[test]
    fn an_answer_with_a_fence_is_not_a_stall() {
        assert_eq!(
            looks_like_promise("Let me check:\n\n```python\nprint(1)\n```", false),
            None
        );
    }

    #[test]
    fn an_empty_think_block_does_not_hide_a_promise() {
        let text = "<think>\n\n</think>\nLet me check the logs";
        assert!(looks_like_promise(text, false).is_some());
    }

    #[test]
    fn a_promise_only_in_thinking_is_not_progress() {
        // Thinking was already streamed as a thinking chunk; the visible answer
        // is empty, so there is no promise to nudge about.
        assert_eq!(
            looks_like_promise("<think>Let me check</think>", false),
            None
        );
    }

    #[test]
    fn guide_only_rounds_are_never_nudged() {
        assert_eq!(looks_like_promise("Let me check the logs", true), None);
    }

    #[test]
    fn a_word_boundary_is_respected() {
        // "checklist" starts with "check" but is not the action "check".
        assert_eq!(
            looks_like_promise("Let me checklist the tasks", false),
            None
        );
    }

    #[test]
    fn the_cookbook_hint_is_added_for_log_words() {
        let message = nudge_message("let me check the logs");
        assert!(message.contains("list_served_models"));
        assert!(message.contains("tail_serve_output"));
    }

    #[test]
    fn an_unrelated_promise_gets_no_hint() {
        let message = nudge_message("let me search the web");
        assert!(!message.contains("list_served_models"));
        assert!(message.contains("let me search the web"));
    }

    #[test]
    fn nudges_are_capped_at_two() {
        let mut policy = NudgePolicy::default();
        assert!(!policy.exhausted());
        assert!(policy.may_nudge());
        policy.record();
        assert!(policy.may_nudge());
        policy.record();
        assert!(policy.exhausted());
        assert!(!policy.may_nudge());
        policy.record();
        assert_eq!(policy.used, MAX_NUDGES);
    }
}

#[cfg(test)]
mod security_regressions {
    use super::*;

    #[test]
    fn a_multibyte_prefix_cannot_panic_the_phrase_scanner() {
        // "need to" is 7 bytes; slicing line[..7] split the fourth `é`.
        assert_eq!(looks_like_promise("éééé abc", false), None);
    }

    #[test]
    fn every_lead_word_is_recognised() {
        const LEADS: &[&str] = &[
            "let me",
            "i'll",
            "i will",
            "i need to",
            "we need to",
            "need to",
            "i should",
            "we should",
            "i must",
            "we must",
            "going to",
            "let's",
        ];
        for lead in LEADS {
            let text = format!("{lead} check the logs");
            assert!(
                looks_like_promise(&text, false).is_some(),
                "lead {lead:?} was dropped"
            );
        }
    }

    #[test]
    fn every_action_word_is_recognised() {
        const ACTIONS: &[&str] = &[
            "tail",
            "check",
            "investigate",
            "look at",
            "see",
            "read",
            "fetch",
            "inspect",
            "verify",
            "diagnose",
            "examine",
            "debug",
            "capture",
            "grab",
            "pull",
            "view",
            "run",
            "call",
            "trigger",
            "launch",
            "start",
            "kick off",
            "stop",
            "kill",
            "restart",
            "adopt",
            "serve",
            "register",
            "list",
            "search",
            "find",
            "query",
            "hit",
            "ping",
            "test",
            "use",
            "perform",
            "do",
        ];
        for action in ACTIONS {
            let text = format!("Let me {action} that now");
            assert!(
                looks_like_promise(&text, false).is_some(),
                "action {action:?} was dropped"
            );
        }
    }

    #[test]
    fn the_word_boundary_rejects_digits_and_underscores() {
        assert_eq!(looks_like_promise("Let me check2 the logs", false), None);
        assert_eq!(looks_like_promise("Let me check_the_logs", false), None);
    }
}
