//! The completion verifier's pure pieces.
//!
//! Ported from `src/agent_loop.py`'s "Completion verifier" section (line 3258).
//! The verifier is a fresh-context second model that judges whether a turn's
//! completion claim is true. The independent context is the point: a model
//! checking its own work rationalizes; one that did not do the work reads it cold.
//!
//! This module holds no model call — the agent loop owns the transport. It holds
//! the parts that can be read and tested without one: which tool uses deserve a
//! check, how the actions are compacted into a snapshot, the prompt, and how a
//! verdict is parsed.

use {odysseus_domain::thinking::strip_thinking, serde_json::Value};

/// Tools whose effects leave a checkable artifact.
///
/// Pure read-only and Q&A turns are not worth a second model call.
pub const EFFECTFUL_TOOLS: &[&str] = &[
    "create_document",
    "update_document",
    "edit_document",
    "bash",
    "python",
    "write_file",
];

/// Cap on re-verification cycles in one turn — never loop forever.
pub const MAX_ROUNDS: u32 = 2;

/// Longest instruction embedded in the verifier prompt.
const INSTRUCTION_LIMIT: usize = 4000;
/// Longest actions snapshot embedded in the verifier prompt.
const SNAPSHOT_LIMIT: usize = 8000;
/// Longest head of one tool's output shown in the snapshot.
const OUTPUT_HEAD: usize = 1200;

/// Whether a set of used tools warrants an independent completion check.
#[must_use]
pub fn is_effectful(tool_names: &[String]) -> bool {
    tool_names
        .iter()
        .any(|name| EFFECTFUL_TOOLS.contains(&name.as_str()))
}

/// One tool execution as recorded for the verifier.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolEvent {
    /// Tool name.
    pub tool: String,
    /// The command or arguments, already formatted by the tool.
    pub command: String,
    /// The tool's output.
    pub output: String,
    /// Process exit code, where the tool has one.
    pub exit_code: Option<i64>,
}

/// Compacts the turn's tool events into the record the verifier judges against.
///
/// One block per execution: the command and a head of its output. The whole
/// snapshot is capped at [`SNAPSHOT_LIMIT`] characters, and each individual
/// output at [`OUTPUT_HEAD`], because a single verbose build must not crowd out
/// every other action.
#[must_use]
pub fn build_actions_snapshot(events: &[ToolEvent], limit: usize) -> String {
    let mut parts = Vec::with_capacity(events.len());
    for event in events {
        let command = event.command.trim();
        let output = event.output.trim();
        let head = if command.is_empty() {
            format!("[{}]", event.tool)
        } else {
            format!("[{}] {}", event.tool, command)
        };
        let exit = match event.exit_code {
            Some(code) if code != 0 => format!(" (exit {code})"),
            _ => String::new(),
        };
        let body = if output.chars().count() > OUTPUT_HEAD {
            let shortened: String = output.chars().take(OUTPUT_HEAD).collect();
            format!("{shortened} …")
        } else if output.is_empty() {
            String::from("(no output)")
        } else {
            output.to_owned()
        };
        parts.push(format!("{head}{exit}\n-> {body}"));
    }
    let snapshot = parts.join("\n\n");
    if snapshot.chars().count() > limit {
        snapshot.chars().take(limit).collect()
    } else {
        snapshot
    }
}

/// Builds the fresh-context verifier prompt.
#[must_use]
pub fn build_verifier_prompt(instruction: &str, actions_snapshot: &str) -> String {
    let instruction: String = instruction.chars().take(INSTRUCTION_LIMIT).collect();
    let snapshot: String = actions_snapshot.chars().take(SNAPSHOT_LIMIT).collect();
    format!(
        "You are an independent verifier. Another assistant just claimed the \
         following task is complete. Using ONLY the request and the record of \
         what it actually did, decide whether that claim is correct. Be strict: \
         only say SUCCESS if the work genuinely satisfies the request.\n\n\
         <user_request>\n{instruction}\n</user_request>\n\n\
         <actions_taken>\n{snapshot}\n</actions_taken>\n\n\
         <checklist>\n\
         1. Every concrete deliverable the request asked for was actually produced\n\
         2. Outputs/edits match what was asked — nothing missing, no extra or unrequested changes\n\
         3. Tool results show success, not errors or empty output that got ignored\n\
         4. Anything the request said to leave alone was left unchanged\n\
         </checklist>\n\n\
         Reason briefly (2-3 sentences max). Then output EXACTLY one of:\n\
         \x20 VERIFICATION: SUCCESS\n\
         \x20 VERIFICATION: FAIL: <one short sentence per issue, semicolon-separated>\n\
         Output nothing after the VERIFICATION line."
    )
}

/// Parses the verifier's verdict into a list of failure reasons.
///
/// Fail closed: a response with no `VERIFICATION:` line, or with a SUCCESS line,
/// yields **no** reasons and therefore cannot block a completion. The Python's
/// comment says a verifier error is "silently empty so it can't block a valid
/// completion" — that is deliberate and is logged by the caller, not swallowed
/// here. Taking the **last** verdict line matters: the model often reasons
/// aloud and repeats itself before the final line.
#[must_use]
pub fn parse_verdict(raw: &str) -> Vec<String> {
    let cleaned = strip_thinking(raw);
    let mut last: Option<&str> = None;
    for line in cleaned.lines() {
        if line.contains("VERIFICATION:") {
            last = Some(line.trim());
        }
    }
    let Some(line) = last else {
        return Vec::new();
    };
    let Some(reasons) = line.split_once("VERIFICATION: FAIL:").map(|(_, rest)| rest) else {
        return Vec::new();
    };
    reasons
        .split(';')
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned)
        .collect()
}

/// When and how often the verifier may run in one turn.
///
/// **Off by default.** The Python's verifier is opt-in because a second model
/// call costs latency and tokens, and a false failure is worse than a skipped
/// check on a turn that may be perfectly complete. Turning it on is an explicit
/// decision by the caller, and the round cap makes a stuck verifier bounded even
/// then.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifierPolicy {
    /// Whether this turn may spend a second model call on a check.
    pub enabled: bool,
    /// Re-verifications already used; never allowed past [`MAX_ROUNDS`].
    pub rounds_used: u32,
}

impl VerifierPolicy {
    /// A policy with the verifier explicitly enabled.
    #[must_use]
    pub const fn enabled() -> Self {
        Self {
            enabled: true,
            rounds_used: 0,
        }
    }

    /// Whether another verification round is allowed.
    #[must_use]
    pub const fn may_run(&self, effectful: bool) -> bool {
        self.enabled && effectful && self.rounds_used < MAX_ROUNDS
    }

    /// Records one round, saturating at the cap.
    pub fn record_round(&mut self) {
        self.rounds_used = self.rounds_used.saturating_add(1).min(MAX_ROUNDS);
    }
}

/// Reads a tool name out of a recorded event, tolerating the shapes the Python
/// uses (`{"tool": ...}` and a bare string).
#[must_use]
pub fn tool_name_from_value(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| value.get("tool").and_then(Value::as_str))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_turns_do_not_need_a_verifier() {
        assert!(!is_effectful(&[]));
        assert!(!is_effectful(&[
            "web_search".to_owned(),
            "read_file".to_owned()
        ]));
    }

    #[test]
    fn each_python_effectful_tool_trips_it() {
        for tool in EFFECTFUL_TOOLS {
            assert!(
                is_effectful(&[(*tool).to_owned()]),
                "{tool} must be checked"
            );
        }
    }

    #[test]
    fn the_snapshot_has_one_block_per_execution() {
        let events = [
            ToolEvent {
                tool: "bash".into(),
                command: "cargo test".into(),
                output: "ok".into(),
                exit_code: Some(0),
            },
            ToolEvent {
                tool: "bash".into(),
                command: "false".into(),
                output: String::new(),
                exit_code: Some(1),
            },
        ];
        let snapshot = build_actions_snapshot(&events, SNAPSHOT_LIMIT);
        assert_eq!(
            snapshot,
            "[bash] cargo test\n-> ok\n\n[bash] false (exit 1)\n-> (no output)"
        );
    }

    #[test]
    fn zero_exit_codes_are_not_printed() {
        let events = [ToolEvent {
            tool: "python".into(),
            command: String::new(),
            output: "done".into(),
            exit_code: Some(0),
        }];
        assert_eq!(build_actions_snapshot(&events, 8000), "[python]\n-> done");
    }

    #[test]
    fn an_empty_command_does_not_leave_a_trailing_space() {
        let events = [ToolEvent {
            tool: "create_document".into(),
            command: "   ".into(),
            output: "id".into(),
            exit_code: None,
        }];
        assert_eq!(
            build_actions_snapshot(&events, 8000),
            "[create_document]\n-> id"
        );
    }

    #[test]
    fn long_output_is_headed_and_the_snapshot_is_capped() {
        let events = [ToolEvent {
            tool: "bash".into(),
            command: "build".into(),
            output: "x".repeat(2000),
            exit_code: None,
        }];
        let full = build_actions_snapshot(&events, SNAPSHOT_LIMIT);
        assert!(full.contains('…'));
        let capped = build_actions_snapshot(&events, 50);
        assert_eq!(capped.chars().count(), 50);
    }

    #[test]
    fn the_prompt_embeds_both_sides_and_the_strict_checklist() {
        let prompt = build_verifier_prompt("build it", "[bash] make\n-> ok");
        assert!(prompt.contains("<user_request>\nbuild it\n</user_request>"));
        assert!(prompt.contains("<actions_taken>\n[bash] make\n-> ok\n</actions_taken>"));
        assert!(prompt.contains("VERIFICATION: SUCCESS"));
        assert!(prompt.contains("VERIFICATION: FAIL:"));
    }

    #[test]
    fn a_success_verdict_yields_no_reasons() {
        assert_eq!(parse_verdict("Reasoning.\nVERIFICATION: SUCCESS").len(), 0);
    }

    #[test]
    fn the_last_verdict_line_wins() {
        let raw = "VERIFICATION: SUCCESS\nI thought again.\nVERIFICATION: FAIL: one; two";
        assert_eq!(parse_verdict(raw), vec!["one", "two"]);
    }

    #[test]
    fn empty_reasons_are_dropped_not_returned_as_empty_strings() {
        let raw = "VERIFICATION: FAIL: first; ;  second;";
        assert_eq!(parse_verdict(raw), vec!["first", "second"]);
    }

    #[test]
    fn a_missing_or_malformed_verdict_fails_closed() {
        assert_eq!(parse_verdict("").len(), 0);
        assert_eq!(parse_verdict("the model never emitted a verdict").len(), 0);
        assert_eq!(parse_verdict("VERIFICATION: MAYBE").len(), 0);
    }

    #[test]
    fn think_blocks_do_not_hide_the_verdict() {
        let raw = "<think>VERIFICATION: SUCCESS</think>\nVERIFICATION: FAIL: real issue";
        assert_eq!(parse_verdict(raw), vec!["real issue"]);
    }

    #[test]
    fn tool_names_are_read_from_both_recorded_shapes() {
        assert_eq!(tool_name_from_value(&Value::from("bash")), Some("bash"));
        assert_eq!(
            tool_name_from_value(&serde_json::json!({"tool": "python"})),
            Some("python")
        );
        assert_eq!(tool_name_from_value(&serde_json::json!({})), None);
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;

    #[test]
    fn it_is_off_by_default() {
        let policy = VerifierPolicy::default();
        assert!(!policy.may_run(true));
        assert!(!policy.may_run(false));
    }

    #[test]
    fn enabling_it_still_requires_an_effectful_turn() {
        let policy = VerifierPolicy::enabled();
        assert!(policy.may_run(true));
        assert!(!policy.may_run(false));
    }

    #[test]
    fn it_never_exceeds_two_rounds() {
        let mut policy = VerifierPolicy::enabled();
        assert!(policy.may_run(true));
        policy.record_round();
        assert!(policy.may_run(true));
        policy.record_round();
        assert!(!policy.may_run(true));
        policy.record_round();
        assert_eq!(policy.rounds_used, MAX_ROUNDS);
    }
}

#[cfg(test)]
mod truncation_tests {
    use super::*;

    #[test]
    fn an_overlong_instruction_is_capped_at_four_thousand_chars() {
        let prompt = build_verifier_prompt(&"x".repeat(9000), "actions");
        let inside = prompt
            .split_once("<user_request>\n")
            .and_then(|(_, rest)| rest.split_once("\n</user_request>"))
            .map(|(body, _)| body)
            .expect("request block");
        assert_eq!(inside.chars().count(), INSTRUCTION_LIMIT);
    }

    #[test]
    fn an_overlong_snapshot_is_capped_at_eight_thousand_chars() {
        let prompt = build_verifier_prompt("request", &"y".repeat(20000));
        let inside = prompt
            .split_once("<actions_taken>\n")
            .and_then(|(_, rest)| rest.split_once("\n</actions_taken>"))
            .map(|(body, _)| body)
            .expect("actions block");
        assert_eq!(inside.chars().count(), SNAPSHOT_LIMIT);
    }
}
