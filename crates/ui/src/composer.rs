//! The chat composer's mode decision.
//!
//! Ported from `static/js/chat.js` around line 1884. A message that names code,
//! a repo, a process or a file is an implicit request for the agent's tools, so
//! the composer escalates from `chat` to `agent` before sending. A plan, an
//! approved plan, or an open document does the same.
//!
//! **Incognito suppresses the implicit escalations.** In an incognito session
//! the user has explicitly opted out of context carry-over, so neither a
//! workspace-sounding message nor an open document may silently turn on tools.
//! An explicit plan still wins — that is a direct user instruction, not an
//! inference.

/// Words whose presence at a word boundary means the user is asking for work in
/// the workspace, not just an answer about it.
///
/// Verbatim from the JS regex at `chat.js:1885`, including `logs?` (which matches
/// both `log` and `logs`) and both spellings of `terminal-bench`.
const WORKSPACE_INTENT_WORDS: &[&str] = &[
    "fix",
    "debug",
    "implement",
    "change",
    "update",
    "refactor",
    "patch",
    "review",
    "test",
    "run",
    "execute",
    "start",
    "launch",
    "build",
    "lint",
    "typecheck",
    "benchmark",
    "eval",
    "terminal-bench",
    "terminal bench",
    "tbench",
    "repo",
    "repository",
    "codebase",
    "project",
    "app",
    "server",
    "api",
    "frontend",
    "backend",
    "bug",
    "issue",
    "pr",
    "file",
    "folder",
    "directory",
    "source",
    "log",
    "logs",
    "trace",
    "stacktrace",
    "traceback",
    "docker",
    "container",
    "tmux",
    "terminal",
    "shell",
    "git",
    "branch",
    "commit",
    "diff",
    "pytest",
    "process",
    "port",
    "endpoint",
    "computer",
    "machine",
    "laptop",
    "device",
    "system",
];

/// Inputs to the mode decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ComposerMode {
    /// The user's explicit mode toggle.
    pub mode: Mode,
    /// Whether a plan is in play. An enum rather than two booleans, because
    /// "plan mode" and "approved plan pending" are mutually exclusive states
    /// and clippy (rightly) flags structs with a crowd of independent bools.
    pub plan: PlanState,
    /// An incognito session suppresses implicit escalation.
    pub incognito: bool,
    /// A document is open in the editor.
    pub document_open: bool,
}

/// Plan-related state of one send.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlanState {
    /// No plan.
    #[default]
    None,
    /// Plan mode is toggled on.
    PlanMode,
    /// A previously approved plan is queued.
    ApprovedPending,
}

/// The explicit mode toggle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Ordinary conversation.
    #[default]
    Chat,
    /// The agent loop, with tools available.
    Agent,
}

/// Decides the mode to send with the message.
///
/// The JS reads `msg` and the DOM toggles; this takes them as explicit inputs so
/// the decision is testable without a browser and without mutating global state.
#[must_use]
pub fn decide_mode(composer: ComposerMode, message: &str) -> Mode {
    if composer.mode == Mode::Agent || composer.plan != PlanState::None {
        return Mode::Agent;
    }

    if !composer.incognito && (has_workspace_intent(message) || composer.document_open) {
        return Mode::Agent;
    }
    Mode::Chat
}

/// Word-boundary test for the workspace-intent vocabulary.
///
/// The JS uses `/\b(...)\b/i`. A substring test would fire `test` inside
/// `contest` and `app` inside `happy`, escalating ordinary prose into an agent
/// turn. Words containing a hyphen or a space are handled by checking both the
/// joined form and the JS's actual alternatives.
#[must_use]
pub fn has_workspace_intent(message: &str) -> bool {
    let lower = message.to_lowercase();
    WORKSPACE_INTENT_WORDS
        .iter()
        .any(|word| contains_word(&lower, word))
}

/// Case-folded word match with ASCII `\b` semantics on both sides.
fn contains_word(haystack: &str, word: &str) -> bool {
    let mut from = 0;
    while let Some(relative) = haystack[from..].find(word) {
        let start = from + relative;
        let end = start + word.len();
        let before = haystack[..start].chars().next_back();
        let after = haystack[end..].chars().next();
        let boundary = |ch: Option<char>| ch.is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if boundary(before) && boundary(after) {
            return true;
        }
        from = end;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_prose_stays_in_chat_mode() {
        let mode = decide_mode(ComposerMode::default(), "What is the capital of France?");
        assert_eq!(mode, Mode::Chat);
    }

    #[test]
    fn a_workspace_request_escalates() {
        for message in [
            "fix the failing test",
            "DEBUG this traceback",
            "look at the repo",
            "check the logs",
            "run pytest",
            "terminal-bench this",
        ] {
            assert_eq!(
                decide_mode(ComposerMode::default(), message),
                Mode::Agent,
                "{message:?} should escalate"
            );
        }
    }

    #[test]
    fn a_substring_is_not_a_word_match() {
        // JS `\b` prevents "contest" from firing "test" and "happy" from
        // firing "app".
        assert!(!has_workspace_intent("contest the result"));
        assert!(!has_workspace_intent("happy days"));
        assert_eq!(
            decide_mode(ComposerMode::default(), "a happy contest"),
            Mode::Chat
        );
    }

    #[test]
    fn incognito_suppresses_implicit_escalation() {
        let composer = ComposerMode {
            incognito: true,
            ..ComposerMode::default()
        };
        assert_eq!(decide_mode(composer, "fix the bug"), Mode::Chat);
        let with_doc = ComposerMode {
            document_open: true,
            ..composer
        };
        assert_eq!(decide_mode(with_doc, "hello"), Mode::Chat);
    }

    #[test]
    fn an_explicit_plan_still_escalates_in_incognito() {
        let composer = ComposerMode {
            incognito: true,
            plan: PlanState::ApprovedPending,
            ..ComposerMode::default()
        };
        assert_eq!(decide_mode(composer, "hello"), Mode::Agent);
    }

    #[test]
    fn plan_mode_and_explicit_agent_mode_escalate() {
        for composer in [
            ComposerMode {
                plan: PlanState::PlanMode,
                ..ComposerMode::default()
            },
            ComposerMode {
                mode: Mode::Agent,
                ..ComposerMode::default()
            },
        ] {
            assert_eq!(decide_mode(composer, "hello"), Mode::Agent);
        }
    }

    #[test]
    fn an_open_document_escalates_outside_incognito() {
        let composer = ComposerMode {
            document_open: true,
            ..ComposerMode::default()
        };
        assert_eq!(decide_mode(composer, "hello"), Mode::Agent);
    }

    #[test]
    fn a_multibyte_prefix_cannot_panic_the_word_scanner() {
        // A multibyte prefix must not make `find` land mid-codepoint. `app` IS
        // a standalone word here, so the first assertion checks the scan runs
        // at all; the second checks the boundary still rejects a substring.
        assert!(has_workspace_intent("ééé app"));
        assert!(!has_workspace_intent("éééapplication"));
    }
}
