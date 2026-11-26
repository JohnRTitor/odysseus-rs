//! Control-flow outcomes for scheduled-task actions.
//!
//! Ported from `src/builtin_actions.py:412-433` and the scheduler's consumer at
//! `src/task_scheduler.py:942`. Python makes `TaskNoop` and `TaskDeferred` inherit
//! from `BaseException`, not `Exception`, so the generic `except Exception`
//! wrappers inside each action cannot swallow them and turn "nothing to do" or
//! "run later" into a recorded failure.
//!
//! Rust has no exception hierarchy, so this is a `Result`-like enum instead. The
//! property is the same and stronger: a `TaskOutcome` cannot be confused with a
//! real action error, because it is a different type. An action returns
//! `Result<TaskOutcome<T>, ActionError>` and the scheduler matches all three
//! arms explicitly.

/// Default deferral delay: 20 minutes, from the Python constructor.
pub const DEFAULT_DEFER_SECS: u64 = 20 * 60;
/// Escalated delay after more than two defers: 40 minutes.
pub const ESCALATED_DEFER_SECS: u64 = 40 * 60;
/// Number of defers allowed before the delay is escalated.
pub const DEFER_COUNT_BEFORE_ESCALATION: u32 = 2;

/// What a scheduled task action decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskOutcome<T> {
    /// The action did real work and produced a result.
    Done(T),
    /// There was nothing to do. Drop the queued run, advance the schedule, and
    /// write nothing to the Activity log.
    Noop,
    /// Run later, without recording a skipped run.
    Deferred {
        /// Why the action deferred (server-side log only).
        reason: String,
        /// Requested delay in seconds.
        delay_seconds: u64,
    },
}

impl<T> TaskOutcome<T> {
    /// A deferral with the Python's default delay.
    #[must_use]
    pub fn defer(reason: impl Into<String>) -> Self {
        Self::Deferred {
            reason: reason.into(),
            delay_seconds: DEFAULT_DEFER_SECS,
        }
    }

    /// The effective delay for a task that has deferred `count` times before.
    ///
    /// The Python escalates only when `count > 2` — the third deferral still uses
    /// the requested delay, the fourth and later use at least 40 minutes.
    #[must_use]
    pub fn effective_delay(&self, prior_defers: u32) -> u64 {
        match self {
            Self::Deferred { delay_seconds, .. } => {
                let requested = if *delay_seconds == 0 {
                    DEFAULT_DEFER_SECS
                } else {
                    *delay_seconds
                };
                if prior_defers > DEFER_COUNT_BEFORE_ESCALATION {
                    requested.max(ESCALATED_DEFER_SECS)
                } else {
                    requested
                }
            }
            _ => 0,
        }
    }

    /// Maps the successful value, leaving the control-flow arms untouched.
    pub fn map<U, F>(self, f: F) -> TaskOutcome<U>
    where
        F: FnOnce(T) -> U,
    {
        match self {
            Self::Done(value) => TaskOutcome::Done(f(value)),
            Self::Noop => TaskOutcome::Noop,
            Self::Deferred {
                reason,
                delay_seconds,
            } => TaskOutcome::Deferred {
                reason,
                delay_seconds,
            },
        }
    }
}

/// Tracks deferrals per task and returns the effective delay for the next one.
///
/// The scheduler owns one of these per run; it replaces a Python dict of raw
/// counters so the escalation rule cannot be applied inconsistently.
#[derive(Debug, Default, Clone)]
pub struct DeferTracker {
    counts: std::collections::HashMap<String, u32>,
}

impl DeferTracker {
    /// Records a deferral for `task_id` and returns the delay to use.
    pub fn record(&mut self, task_id: &str, outcome: &TaskOutcome<()>) -> u64 {
        let count = self.counts.entry(task_id.to_owned()).or_default();
        let delay = outcome.effective_delay(*count);
        *count = count.saturating_add(1);
        delay
    }

    /// How many deferrals a task has had.
    #[must_use]
    pub fn count(&self, task_id: &str) -> u32 {
        self.counts.get(task_id).copied().unwrap_or(0)
    }

    /// Forgets a task's counter after it completes or is removed.
    pub fn clear(&mut self, task_id: &str) {
        self.counts.remove(task_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noop_is_not_a_failure() {
        let outcome: TaskOutcome<()> = TaskOutcome::Noop;
        assert_eq!(outcome, TaskOutcome::Noop);
        assert_eq!(outcome.effective_delay(10), 0);
    }

    #[test]
    fn a_default_deferral_is_twenty_minutes() {
        let outcome = TaskOutcome::<()>::defer("quiet window");
        assert_eq!(outcome.effective_delay(0), 1200);
        match outcome {
            TaskOutcome::Deferred {
                reason,
                delay_seconds,
            } => {
                assert_eq!(reason, "quiet window");
                assert_eq!(delay_seconds, DEFAULT_DEFER_SECS);
            }
            other => assert_eq!(
                std::mem::discriminant(&other),
                std::mem::discriminant(&TaskOutcome::<()>::Deferred {
                    reason: String::new(),
                    delay_seconds: 0
                })
            ),
        }
    }

    #[test]
    fn escalation_happens_only_after_more_than_two_defers() {
        let outcome = TaskOutcome::<()>::defer("quiet");
        assert_eq!(outcome.effective_delay(0), 1200);
        assert_eq!(outcome.effective_delay(1), 1200);
        assert_eq!(outcome.effective_delay(2), 1200);
        assert_eq!(outcome.effective_delay(3), 2400);
    }

    #[test]
    fn a_requested_longer_delay_is_preserved() {
        let outcome = TaskOutcome::<()>::Deferred {
            reason: "busy".into(),
            delay_seconds: 3600,
        };
        assert_eq!(outcome.effective_delay(0), 3600);
        assert_eq!(outcome.effective_delay(5), 3600);
    }

    #[test]
    fn a_zero_delay_uses_the_default() {
        let outcome = TaskOutcome::<()>::Deferred {
            reason: "unset".into(),
            delay_seconds: 0,
        };
        assert_eq!(outcome.effective_delay(0), DEFAULT_DEFER_SECS);
    }

    #[test]
    fn the_tracker_counts_and_escalates_across_calls() {
        let mut tracker = DeferTracker::default();
        let outcome = TaskOutcome::<()>::defer("quiet");
        for expected in [1200, 1200, 1200, 2400] {
            assert_eq!(tracker.record("task-1", &outcome), expected);
        }
        assert_eq!(tracker.count("task-1"), 4);
        tracker.clear("task-1");
        assert_eq!(tracker.count("task-1"), 0);
    }

    #[test]
    fn tasks_are_tracked_independently() {
        let mut tracker = DeferTracker::default();
        let outcome = TaskOutcome::<()>::defer("quiet");
        let _ = tracker.record("a", &outcome);
        let _ = tracker.record("a", &outcome);
        assert_eq!(tracker.count("a"), 2);
        assert_eq!(tracker.count("b"), 0);
    }

    #[test]
    fn map_preserves_the_control_flow_arms() {
        let done = TaskOutcome::Done(1).map(|v| v + 1);
        assert_eq!(done, TaskOutcome::Done(2));
        assert_eq!(TaskOutcome::<i32>::Noop.map(|v| v + 1), TaskOutcome::Noop);
        let deferred = TaskOutcome::<i32>::defer("quiet").map(|v| v + 1);
        assert_eq!(deferred.effective_delay(0), 1200);
    }
}
