//! The loop breaker: stops a tool loop that is going in circles.
//!
//! Ported from `src/agent_loop.py` (`_detect_runaway_call` at line 3408 and the
//! stall detector at lines 5542–5585). Two independent triggers:
//!
//! * **Runaway** — one *identical* call signature (tool + arguments) repeated at
//!   least [`RUNAWAY_THRESHOLD`] times. A batch of 18 distinct `manage_calendar`
//!   calls is legitimate work and must not trip it; 15 copies of one call must.
//! * **Stall** — a *repeat* of a recent call signature in a round that wrote no
//!   answer text, [`STALL_ROUNDS`] times in a row. Real text, or a new distinct
//!   call, resets the streak, so file hunts and build→test→fix loops ride all the
//!   way to an answer.
//!
//! The distinction is the whole point. A naive "count calls per tool" breaker
//! punishes the "add 18 birthdays" case that Python issue history records.

use {
    odysseus_domain::thinking::strip_thinking,
    std::collections::{BTreeMap, VecDeque},
};

/// How many recent call signatures the Python's `deque(maxlen=6)` retains.
const RECENT_SIGNATURES: usize = 6;

/// Identical-call count that is a runaway loop.
pub const RUNAWAY_THRESHOLD: usize = 15;

/// Consecutive no-progress rounds that are a stall.
pub const STALL_ROUNDS: u32 = 4;

/// How many characters of a call's content take part in its signature.
///
/// Python slices `content[:120]` by code point; Rust byte slicing would panic on
/// a multi-byte character at the boundary, so take 120 `char`s.
const SIGNATURE_CHARS: usize = 120;

/// One tool call in a round.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCall {
    /// The tool name (`tool_type` in the Python).
    pub tool_type: String,
    /// The tool's arguments or body.
    pub content: String,
}

impl ToolCall {
    /// The Python's `"{tool_type}:{content[:120]}"` call signature.
    #[must_use]
    pub fn signature(&self) -> String {
        let content: String = self.content.trim().chars().take(SIGNATURE_CHARS).collect();
        format!("{}:{}", self.tool_type, content)
    }
}

/// Why the loop was stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BreakReason {
    /// The same call was made too many times.
    Runaway {
        /// The tool whose identical call repeated.
        tool: String,
    },
    /// A recent call was repeated with no answer text, over and over.
    Stall {
        /// The number of consecutive no-progress rounds.
        rounds: u32,
    },
}

impl BreakReason {
    /// The Python's `detail` string for the `loop_breaker_triggered` event.
    #[must_use]
    pub fn detail(&self) -> String {
        match self {
            Self::Runaway { tool } => {
                format!("calling {tool} with identical arguments over and over")
            }
            Self::Stall { rounds } => {
                format!("repeating the same tool calls without new progress ({rounds} rounds)")
            }
        }
    }
}

/// Returns the tool name whose identical call has reached `threshold`.
///
/// A `Counter` keyed by `"{tool_type}:{content[:120]}"` is represented as a
/// `BTreeMap` of signature → count. A map is used rather than a running maximum
/// because the caller also needs the exact frequency of every call for the
/// event's diagnostics.
///
/// `None` means no signature has reached the threshold — notably, **many
/// distinct calls to one tool are not a runaway**.
#[must_use]
pub fn detect_runaway_call(call_freq: &BTreeMap<String, usize>, threshold: usize) -> Option<&str> {
    call_freq
        .iter()
        .find(|(_, count)| **count >= threshold)
        .map(|(signature, _)| {
            signature
                .split_once(':')
                .map_or(signature.as_str(), |(tool, _)| tool)
        })
}

/// Stateful stall detector for one agent run.
///
/// Construct one per turn. `record_round` is called after each tool-using round;
/// it returns a reason as soon as either trigger fires.
#[derive(Debug, Default, Clone)]
pub struct LoopBreaker {
    /// Bounded like Python's `deque(maxlen=6)`. An unbounded `Vec` would make a
    /// signature a "repeat" forever, tripping the stall detector a full four
    /// rounds early after a long run, and growing without limit.
    recent_signatures: VecDeque<String>,
    call_freq: BTreeMap<String, usize>,
    stuck_rounds: u32,
}

impl LoopBreaker {
    /// Records one tool-using round and checks both triggers.
    ///
    /// `round_text` is the *cleaned* assistant text for the round (before tool
    /// results), not the whole transcript. `<think>` blocks are stripped before
    /// the emptiness check: a round consisting only of an empty think block and
    /// a tool call is not progress, and must not reset the streak.
    pub fn record_round(&mut self, calls: &[ToolCall], round_text: &str) -> Option<BreakReason> {
        let mut round_sigs: Vec<String> = calls.iter().map(ToolCall::signature).collect();
        round_sigs.sort_unstable();
        let signature = round_sigs.join("|");

        let is_repeat = self.recent_signatures.contains(&signature);
        if self.recent_signatures.len() == RECENT_SIGNATURES {
            self.recent_signatures.pop_front();
        }
        self.recent_signatures.push_back(signature);

        for call in calls {
            *self.call_freq.entry(call.signature()).or_default() += 1;
        }

        let real_text = strip_thinking(round_text);
        if is_repeat && real_text.trim().is_empty() {
            self.stuck_rounds += 1;
        } else {
            self.stuck_rounds = 0;
        }

        if let Some(tool) = detect_runaway_call(&self.call_freq, RUNAWAY_THRESHOLD) {
            return Some(BreakReason::Runaway {
                tool: tool.to_owned(),
            });
        }
        if self.stuck_rounds >= STALL_ROUNDS {
            return Some(BreakReason::Stall {
                rounds: self.stuck_rounds,
            });
        }
        None
    }

    /// Number of consecutive no-progress rounds seen so far.
    #[must_use]
    pub const fn stuck_rounds(&self) -> u32 {
        self.stuck_rounds
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn freq(signatures: &[&str]) -> BTreeMap<String, usize> {
        let mut out = BTreeMap::new();
        for signature in signatures {
            *out.entry((*signature).to_owned()).or_default() += 1;
        }
        out
    }

    #[test]
    fn a_distinct_batch_to_one_tool_is_not_runaway() {
        // tests/test_loop_breaker_runaway.py: test_distinct_batch_is_not_runaway
        let signatures: Vec<String> = (0..18)
            .map(|n| {
                format!(
                    "manage_calendar:{{\"action\":\"create_event\",\"summary\":\"Birthday {n}\"}}"
                )
            })
            .collect();
        let refs: Vec<&str> = signatures.iter().map(String::as_str).collect();
        assert_eq!(detect_runaway_call(&freq(&refs), RUNAWAY_THRESHOLD), None);
    }

    #[test]
    fn many_distinct_calls_to_one_tool_are_not_runaway() {
        let signatures: Vec<String> = (0..30).map(|i| format!("bash:echo {i}")).collect();
        let refs: Vec<&str> = signatures.iter().map(String::as_str).collect();
        assert_eq!(detect_runaway_call(&freq(&refs), RUNAWAY_THRESHOLD), None);
    }

    #[test]
    fn an_identical_call_repeated_is_runaway() {
        let signatures = vec!["manage_calendar:{\"action\":\"list_events\"}"; 15];
        assert_eq!(
            detect_runaway_call(&freq(&signatures), RUNAWAY_THRESHOLD),
            Some("manage_calendar")
        );
    }

    #[test]
    fn the_threshold_is_exact() {
        let signatures = vec!["bash:ls"; 14];
        assert_eq!(
            detect_runaway_call(&freq(&signatures), RUNAWAY_THRESHOLD),
            None
        );
        let signatures = vec!["web_search:python"; 5];
        assert_eq!(
            detect_runaway_call(&freq(&signatures), 5),
            Some("web_search")
        );
        assert_eq!(detect_runaway_call(&freq(&signatures), 6), None);
    }

    #[test]
    fn an_empty_frequency_map_is_not_runaway() {
        assert_eq!(
            detect_runaway_call(&BTreeMap::new(), RUNAWAY_THRESHOLD),
            None
        );
    }

    #[test]
    fn four_repeat_rounds_without_text_stall() {
        let mut breaker = LoopBreaker::default();
        let calls = [ToolCall {
            tool_type: "bash".into(),
            content: "ls".into(),
        }];
        // The Python tests `sig in recent` BEFORE appending, so the first
        // occurrence is not a repeat and does not advance the streak.
        for round in 0..=STALL_ROUNDS {
            let reason = breaker.record_round(&calls, "");
            assert_eq!(breaker.stuck_rounds(), round);
            if round == STALL_ROUNDS {
                assert_eq!(reason, Some(BreakReason::Stall { rounds: 4 }));
            } else {
                assert_eq!(reason, None);
            }
        }
    }

    #[test]
    fn real_answer_text_resets_the_streak() {
        let mut breaker = LoopBreaker::default();
        let calls = [ToolCall {
            tool_type: "bash".into(),
            content: "ls".into(),
        }];
        assert_eq!(breaker.stuck_rounds(), 0); // first occurrence, not a repeat
        assert_eq!(breaker.record_round(&calls, ""), None);
        assert_eq!(breaker.record_round(&calls, ""), None);
        assert_eq!(breaker.record_round(&calls, ""), None);
        assert_eq!(breaker.stuck_rounds(), 2);
        assert_eq!(breaker.record_round(&calls, "here is what I found"), None);
        assert_eq!(breaker.stuck_rounds(), 0);
    }

    #[test]
    fn an_empty_think_block_is_not_progress() {
        let mut breaker = LoopBreaker::default();
        let calls = [ToolCall {
            tool_type: "bash".into(),
            content: "ls".into(),
        }];
        assert_eq!(breaker.record_round(&calls, ""), None); // prime the recent set
        assert_eq!(breaker.record_round(&calls, "<think>\n\n</think>"), None);
        assert_eq!(breaker.stuck_rounds(), 1);
    }

    #[test]
    fn a_new_distinct_call_resets_the_streak() {
        let mut breaker = LoopBreaker::default();
        let repeat = [ToolCall {
            tool_type: "bash".into(),
            content: "ls".into(),
        }];
        let distinct = [ToolCall {
            tool_type: "bash".into(),
            content: "pwd".into(),
        }];
        assert_eq!(breaker.record_round(&repeat, ""), None);
        assert_eq!(breaker.record_round(&repeat, ""), None);
        assert_eq!(breaker.record_round(&repeat, ""), None);
        assert_eq!(breaker.stuck_rounds(), 2);
        assert_eq!(breaker.record_round(&distinct, ""), None);
        assert_eq!(breaker.stuck_rounds(), 0);
    }

    #[test]
    fn a_multibyte_argument_is_not_sliced_into_a_panic() {
        let call = ToolCall {
            tool_type: "bash".into(),
            content: "é".repeat(SIGNATURE_CHARS + 10),
        };
        let signature = call.signature();
        assert_eq!(signature.chars().count(), "bash:".len() + SIGNATURE_CHARS);
    }
}

#[cfg(test)]
mod eviction_tests {
    use super::*;

    /// The critic's repro: a call seen long ago must stop counting as a repeat
    /// once the Python's 6-entry deque would have evicted it.
    #[test]
    fn a_signature_expires_from_the_recent_window() {
        let old = [ToolCall {
            tool_type: "bash".into(),
            content: "old".into(),
        }];
        let mut breaker = LoopBreaker::default();
        assert_eq!(breaker.record_round(&old, ""), None);

        for i in 0..RECENT_SIGNATURES {
            let distinct = [ToolCall {
                tool_type: "bash".into(),
                content: format!("distinct-{i}"),
            }];
            assert_eq!(breaker.record_round(&distinct, ""), None);
        }
        assert_eq!(breaker.stuck_rounds(), 0);

        // `old` has been evicted; reusing it must be treated as a new call.
        assert_eq!(breaker.record_round(&old, ""), None);
        assert_eq!(breaker.stuck_rounds(), 0);
    }

    #[test]
    fn the_recent_window_never_grows_past_six() {
        let mut breaker = LoopBreaker::default();
        for i in 0..100 {
            let call = [ToolCall {
                tool_type: "bash".into(),
                content: format!("call-{i}"),
            }];
            let _ = breaker.record_round(&call, "");
        }
        assert_eq!(breaker.recent_signatures.len(), RECENT_SIGNATURES);
    }
}

#[cfg(test)]
mod runaway_tests {
    use super::*;

    #[test]
    fn runaway_trips_through_record_round_not_just_the_pure_helper() {
        let mut breaker = LoopBreaker::default();
        let call = [ToolCall {
            tool_type: "manage_calendar".into(),
            content: "{\"action\":\"list_events\"}".into(),
        }];
        let mut reason = None;
        for round in 0..RUNAWAY_THRESHOLD {
            // Real answer text keeps the stall detector quiet so this exercises
            // the runaway trigger alone, not the earlier stall at round 5.
            let got = breaker.record_round(&call, "still working on it");
            if got.is_some() {
                assert_eq!(round + 1, RUNAWAY_THRESHOLD, "tripped too early");
                reason = got;
                break;
            }
        }
        assert_eq!(
            reason,
            Some(BreakReason::Runaway {
                tool: "manage_calendar".to_owned()
            })
        );
    }

    #[test]
    fn a_distinct_batch_does_not_trip_runaway_through_record_round() {
        let mut breaker = LoopBreaker::default();
        for i in 0..30 {
            let call = [ToolCall {
                tool_type: "bash".into(),
                content: format!("echo {i}"),
            }];
            assert_eq!(breaker.record_round(&call, ""), None);
        }
    }

    #[test]
    fn both_reason_details_are_the_python_wording() {
        assert_eq!(
            BreakReason::Runaway {
                tool: "bash".into()
            }
            .detail(),
            "calling bash with identical arguments over and over"
        );
        assert!(
            BreakReason::Stall { rounds: 4 }
                .detail()
                .contains("without new progress")
        );
    }
}
