//! The live-thinking throttle: coalesce a burst of reasoning deltas into one
//! DOM commit.
//!
//! Ported from `static/js/liveThinkingThrottle.js::createLiveThinkingThrottle`.
//! A reasoning stream delivers deltas far faster than a human can read them, and
//! only the LATEST cumulative text matters on screen. Committing every delta makes
//! the work grow with the length of the stream.
//!
//! **Design difference from the JS, deliberate.** The JS injects `schedule` and
//! `cancel` timer functions and stores a callback. Rust has no DOM timer and an
//! agent loop that already owns its clock, so this is a state machine: `update`
//! reports whether a timer must be armed, `tick` is what the timer calls, and
//! `flush`/`cancel` end the lifecycle. That keeps every test free of a clock and
//! of `sleep`, while preserving the exact lifecycle contract the JS documents.
//!
//! `cancel()` is what stops a finished or backgrounded stream from mutating a
//! view the user has navigated away from.

/// Coalescing delay, in milliseconds, from the JS default.
pub const THINKING_DELAY_MS: u64 = 100;

/// A trailing-edge coalescer for the latest cumulative value.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LiveThinkingThrottle {
    latest: Option<String>,
    dirty: bool,
    timer_pending: bool,
}

impl LiveThinkingThrottle {
    /// A fresh, idle throttle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Queues `value`.
    ///
    /// Returns `true` when the caller must arm a timer — only the first update
    /// of a burst does, so 500 deltas still produce exactly one commit.
    pub fn update(&mut self, value: impl Into<String>) -> bool {
        self.latest = Some(value.into());
        self.dirty = true;
        if self.timer_pending {
            return false;
        }
        self.timer_pending = true;
        true
    }

    /// The delay to arm after [`Self::update`] returns `true`.
    #[must_use]
    pub const fn delay_ms(&self) -> u64 {
        THINKING_DELAY_MS
    }

    /// Called when the armed timer fires. Commits the latest value if one is
    /// pending, and reports whether a commit happened.
    pub fn tick(&mut self) -> Option<String> {
        self.timer_pending = false;
        self.commit()
    }

    /// Commits a pending value NOW, dropping any timer, and reports whether a
    /// commit happened — so a clean flush cannot duplicate one.
    pub fn flush(&mut self) -> Option<String> {
        self.timer_pending = false;
        self.commit()
    }

    /// Drops the timer AND the queued value. Nothing lands after this.
    pub fn cancel(&mut self) {
        self.timer_pending = false;
        self.dirty = false;
        self.latest = None;
    }

    /// Whether a timer is currently armed.
    #[must_use]
    pub const fn timer_pending(&self) -> bool {
        self.timer_pending
    }

    fn commit(&mut self) -> Option<String> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        self.latest.take()
    }
}

/// Removes `think`/`thinking`/`thought` tags, including namespaced `mm:think`.
///
/// The JS uses a regex with case-insensitive matching; this scanner does the same
/// without adding a `regex` dependency to a crate that renders on every token.
/// A tag with attributes is removed whole; an unclosed `<think` is left alone.
#[must_use]
pub fn strip_live_thinking_tags(text: &str) -> String {
    // Longest first: `mm:think` must not eat the prefix of `mm:thinking`, and
    // `think` must not eat the prefix of `thinking`.
    const NAMES: &[&str] = &["mm:thinking", "mm:think", "thinking", "thought", "think"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        let candidate = &rest[open..];
        let Some(after) = candidate
            .strip_prefix("</")
            .or_else(|| candidate.strip_prefix('<'))
        else {
            break;
        };
        let Some(name_len) = NAMES.iter().find_map(|name| {
            // `get(..n)` returns None when n splits a multi-byte character. A
            // byte-length check alone is not enough: streamed model text is
            // arbitrary UTF-8 and `<éééééé` must not panic here.
            after
                .get(..name.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
                .then_some(name.len())
        }) else {
            // An unrelated `<` does not end the scan — a thinking tag may
            // follow it. The JS uses a global regex, so stopping here would
            // leave later tags visible in the transcript.
            out.push_str(&rest[..=open]);
            rest = &candidate[1..];
            continue;
        };
        let tail = &after[name_len..];
        let Some(close) = tail.find('>') else {
            out.push_str(&rest[..=open]);
            rest = &candidate[1..];
            continue;
        };
        let attrs = &tail[..close];
        if !attrs.is_empty() && !attrs.starts_with(char::is_whitespace) {
            // `<thinking-plus>` is not one of the tags.
            out.push_str(&rest[..=open]);
            rest = &candidate[1..];
            continue;
        }
        out.push_str(&rest[..open]);
        rest = &tail[close + 1..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_schedules_exactly_one_commit_of_the_latest_value() {
        let mut throttle = LiveThinkingThrottle::new();
        assert!(throttle.update("a"));
        for value in ["ab", "abc"] {
            assert!(!throttle.update(value));
        }
        assert!(throttle.timer_pending());
        assert_eq!(throttle.tick(), Some("abc".to_owned()));
        assert!(!throttle.timer_pending());
        assert_eq!(throttle.tick(), None);
    }

    #[test]
    fn five_hundred_deltas_still_schedule_one_commit() {
        let mut throttle = LiveThinkingThrottle::new();
        let mut text = String::new();
        for _ in 0..500 {
            text.push_str("token ");
            throttle.update(text.clone());
        }
        assert_eq!(throttle.tick(), Some(text));
    }

    #[test]
    fn flush_commits_now_and_cannot_duplicate() {
        let mut throttle = LiveThinkingThrottle::new();
        assert!(throttle.update("thinking"));
        assert_eq!(throttle.flush(), Some("thinking".to_owned()));
        assert_eq!(throttle.flush(), None);
        assert!(!throttle.timer_pending());
    }

    #[test]
    fn cancel_drops_a_pending_value_forever() {
        let mut throttle = LiveThinkingThrottle::new();
        assert!(throttle.update("about to be cancelled"));
        throttle.cancel();
        assert_eq!(throttle.flush(), None);
        assert_eq!(throttle.tick(), None);
        assert!(!throttle.timer_pending());
    }

    #[test]
    fn a_new_burst_after_cancel_schedules_again() {
        let mut throttle = LiveThinkingThrottle::new();
        assert!(throttle.update("old"));
        throttle.cancel();
        assert!(throttle.update("new"));
        assert_eq!(throttle.tick(), Some("new".to_owned()));
    }

    #[test]
    fn the_delay_matches_the_javascript_default() {
        assert_eq!(LiveThinkingThrottle::new().delay_ms(), 100);
    }

    #[test]
    fn thinking_tags_are_removed_case_insensitively() {
        assert_eq!(
            strip_live_thinking_tags("<THINK>reason</think>answer"),
            "reasonanswer"
        );
        assert_eq!(
            strip_live_thinking_tags("a<mm:thinking>b</mm:thinking>c"),
            "abc"
        );
        assert_eq!(strip_live_thinking_tags("no tags"), "no tags");
    }

    #[test]
    fn a_tag_with_attributes_is_removed_whole() {
        assert_eq!(
            strip_live_thinking_tags("<think class=\"x\">r</THOUGHT>"),
            "r"
        );
    }

    #[test]
    fn an_unclosed_or_unrelated_angle_bracket_is_left_alone() {
        assert_eq!(strip_live_thinking_tags("<think"), "<think");
        assert_eq!(strip_live_thinking_tags("2 < 3"), "2 < 3");
        assert_eq!(
            strip_live_thinking_tags("<thinking-plus>"),
            "<thinking-plus>"
        );
    }
}

#[cfg(test)]
mod security_regressions {
    use super::*;

    #[test]
    fn a_multibyte_prefix_cannot_panic_the_tag_scanner() {
        // The critic's exact repro: 12 bytes after `<`, but the 11th byte is
        // inside the sixth `é`. A byte-length check used to slice mid-codepoint.
        assert_eq!(strip_live_thinking_tags("<éééééé"), "<éééééé");
    }

    #[test]
    fn tags_after_an_unrelated_angle_bracket_are_still_stripped() {
        // The JS uses a global regex; a `<div>` before the think tag must not
        // make the scanner stop and leak the literal `<think>`.
        assert_eq!(
            strip_live_thinking_tags("<div><think>secret</think>"),
            "<div>secret"
        );
        assert_eq!(
            strip_live_thinking_tags("2 < 3 <think>secret</THINK> done"),
            "2 < 3 secret done"
        );
    }
}
