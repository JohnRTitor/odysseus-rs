//! Pure decisions for shell execution, detached jobs and the task/agent bridge.
//!
//! This module ports the *decision* halves of `src/task_scheduler.py`,
//! `src/bg_monitor.py`, `src/bg_jobs.py`, `core/platform_compat.py`,
//! `src/tool_execution.py` and `routes/shell_routes.py`. No clock is read, no
//! process is spawned, no socket is opened and no file is touched: callers pass
//! in what they observed and apply the returned plan or decision.
//!
//! The security-relevant properties are enforced by types, not by convention:
//!
//! * [`ShellAuthorization`] can only be produced by [`authorize_shell`], which
//!   refuses non-admin and cross-site callers before a command plan exists.
//!   [`ShellPlan::exec_plan`] and [`ShellPlan::stream_plan`] require that proof.
//! * [`BridgeOutcome`] always carries [`ApprovalDecision::Deny`]; a scheduled
//!   task has no interactive surface that could safely resume a one-shot grant.
//! * [`JobStatus`] is derived from an exit file first and a liveness probe only
//!   afterwards, so a restart cannot turn a finished job back into a running
//!   one.
//! * [`pid_alive`] rejects a POSIX signal-0 observation on Windows: `CPython`'s
//!   `os.kill(pid, 0)` would terminate the process being checked.

#![deny(missing_docs)]

use std::fmt::{Display, Formatter, Write as _};

// ─── T1408 — foreground cancellation monitor ────────────────────────────────

/// Grace period after the interactive quiet gate before the monitor starts.
pub const FOREGROUND_GRACE_SECS: f64 = 0.1;
/// Poll interval of `_cancel_if_foreground_active`.
pub const FOREGROUND_POLL_SECS: f64 = 0.25;
/// A scheduled task interrupted by foreground activity is deferred 15 minutes.
pub const FOREGROUND_CANCEL_DEFERRAL_SECS: i64 = 15 * 60;

/// Result of the injected foreground-activity probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundActivity {
    /// The user is interacting with Odysseus; background work must stop.
    Active,
    /// The user is idle; the task may continue.
    Idle,
}

/// What the monitor must do after one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorDecision {
    /// Keep running and poll again.
    Continue,
    /// Cancel the run and record why.
    Interrupt {
        /// Why the run was aborted.
        reason: AbortReason,
        /// Seconds to push `next_run` forward, if a re-schedule is due.
        defer_secs: Option<i64>,
    },
}

/// Why a run ended before its work completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortReason {
    /// The monitor saw foreground activity.
    ForegroundActivity,
    /// The user stopped the task explicitly.
    User,
}

impl AbortReason {
    /// The exact message written to the run row.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::ForegroundActivity => "Paused because Odysseus became active",
            Self::User => "Stopped by user",
        }
    }

    /// Only a foreground interruption re-schedules the task 15 minutes out.
    #[must_use]
    pub const fn defer_secs(self) -> Option<i64> {
        match self {
            Self::ForegroundActivity => Some(FOREGROUND_CANCEL_DEFERRAL_SECS),
            Self::User => None,
        }
    }
}

/// Decides whether a poll tick interrupts the task.
///
/// The flag that drives the Python `except CancelledError` branch is a bool;
/// here the two outcomes are distinct enum variants so a foreground hit can
/// never be mistaken for a user stop.
#[must_use]
pub const fn monitor_decision(activity: ForegroundActivity) -> MonitorDecision {
    match activity {
        ForegroundActivity::Active => MonitorDecision::Interrupt {
            reason: AbortReason::ForegroundActivity,
            defer_secs: Some(FOREGROUND_CANCEL_DEFERRAL_SECS),
        },
        ForegroundActivity::Idle => MonitorDecision::Continue,
    }
}

/// Converts the cancellation flag observed on the error path into its outcome.
#[must_use]
pub fn abort_outcome(foreground_hit: bool) -> (AbortReason, Option<i64>) {
    let reason = if foreground_hit {
        AbortReason::ForegroundActivity
    } else {
        AbortReason::User
    };
    (reason, reason.defer_secs())
}

/// The monitor's timing, kept injectable so tests never sleep.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorSchedule {
    grace_secs: f64,
    poll_secs: f64,
}

impl Default for MonitorSchedule {
    fn default() -> Self {
        Self::canonical()
    }
}

impl MonitorSchedule {
    /// The schedule used by the Python monitor: 0.1 s grace, then 0.25 s polls.
    #[must_use]
    pub const fn canonical() -> Self {
        Self {
            grace_secs: FOREGROUND_GRACE_SECS,
            poll_secs: FOREGROUND_POLL_SECS,
        }
    }

    /// Elapsed seconds at which check `tick` (zero-based) runs.
    ///
    /// The first check happens after grace *plus* one poll, because the Python
    /// loop sleeps 0.1 s before entering the `while` and then sleeps 0.25 s at
    /// the top of each iteration.
    #[must_use]
    pub fn check_at_secs(&self, tick: u32) -> f64 {
        self.grace_secs + self.poll_secs * f64::from(tick + 1)
    }

    /// The poll interval of this schedule.
    #[must_use]
    pub const fn poll_secs(&self) -> f64 {
        self.poll_secs
    }
}

// ─── T1409 — task/agent bridge forces approval to deny ──────────────────────

/// The decision recorded against a one-shot tool approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalDecision {
    /// Refuse the exact action. The only value the task bridge can produce.
    Deny,
    /// Grant the exact action once, in an interactive session.
    AllowOnce,
    /// Grant the action generally, in an interactive session.
    Allow,
}

/// A tool-approval card emitted in a `tool_output` SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolApprovalRequest {
    /// The tool that requested the exact action.
    pub tool: String,
    /// The one-shot approval id to retire, when the event carried one.
    pub approval_id: Option<String>,
}

/// Recognises a tool-approval card in an agent event.
///
/// Python checks both the event type and `approval["kind"] == "tool_approval"`.
/// Any other shape is not an approval and never reaches the bridge.
#[must_use]
pub fn tool_approval_from_event(
    event_type: Option<&str>,
    approval_kind: Option<&str>,
    tool: Option<&str>,
    approval_id: Option<&str>,
) -> Option<ToolApprovalRequest> {
    if event_type != Some("tool_output") || approval_kind != Some("tool_approval") {
        return None;
    }
    Some(ToolApprovalRequest {
        tool: tool.unwrap_or("tool").to_owned(),
        approval_id: approval_id.map(str::to_owned),
    })
}

/// The result of handing an approval request to a scheduled task.
///
/// The fields are private: the only constructor denies the request, retires the
/// record and returns the explanatory message. Callers cannot accidentally
/// return an `Allow` from this path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeOutcome {
    decision: ApprovalDecision,
    message: String,
    retired: bool,
}

impl BridgeOutcome {
    /// The recorded decision, always [`ApprovalDecision::Deny`].
    #[must_use]
    pub const fn approval(&self) -> ApprovalDecision {
        self.decision
    }

    /// The result text returned to the user.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Whether the one-shot approval record is consumed.
    #[must_use]
    pub const fn retired(&self) -> bool {
        self.retired
    }
}

/// Bridges a tool approval into a scheduled task.
///
/// A scheduled task has no interactive surface that can safely resume a
/// one-use grant, so the request is retired with `decision="deny"` and the run
/// reports an explicit manual-action boundary instead of executing it.
#[must_use]
pub fn task_agent_bridge(request: &ToolApprovalRequest) -> BridgeOutcome {
    BridgeOutcome {
        decision: ApprovalDecision::Deny,
        message: format!(
            "Scheduled task paused safely: {} requested an exact action after untrusted context. \
             That action was not executed. Run this task interactively to inspect and approve the action.",
            request.tool
        ),
        retired: true,
    }
}

/// Convenience bridge for callers holding raw event fields.
#[must_use]
pub fn bridge_from_event(
    event_type: Option<&str>,
    approval_kind: Option<&str>,
    tool: Option<&str>,
    approval_id: Option<&str>,
) -> Option<BridgeOutcome> {
    tool_approval_from_event(event_type, approval_kind, tool, approval_id)
        .as_ref()
        .map(task_agent_bridge)
}

// ─── T1410 — grace summarisation ────────────────────────────────────────────

/// How many captured tool results are fed into the grace prompt.
pub const GRACE_TOOL_RESULT_LIMIT: usize = 5;
/// Returned when neither final text, a grace answer nor tool output exists.
pub const NO_OUTPUT: &str = "(no output)";

/// The decision made after the agent loop ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SummaryPlan {
    /// The loop already produced text; use it verbatim.
    UseFinalText,
    /// Ask the fallback model once, with this context and tool-output fallback.
    Ask {
        /// The one-line context plus the last five tool results.
        context: String,
        /// Joined tool results used only if the grace call fails.
        fallback: Option<String>,
    },
}

/// Builds the grace context exactly as `src/task_scheduler.py` does.
#[must_use]
pub fn grace_context(tool_results: &[&str]) -> String {
    let mut context = String::from("You ran out of steps. ");
    if tool_results.is_empty() {
        context.push_str("No tool results were captured.");
    } else {
        context.push_str("Here's what your tools returned:\n");
        for (index, result) in tool_results.iter().enumerate() {
            if index > 0 {
                context.push('\n');
            }
            context.push_str(result);
        }
    }
    context.push_str("\n\nSummarize what you accomplished and what's still pending. Be concise.");
    context
}

/// Decides whether a grace call is needed and what to feed it.
#[must_use]
pub fn grace_plan(final_text: &str, tool_results: &[&str]) -> SummaryPlan {
    if !final_text.trim().is_empty() {
        return SummaryPlan::UseFinalText;
    }
    let tail = if tool_results.len() > GRACE_TOOL_RESULT_LIMIT {
        &tool_results[tool_results.len() - GRACE_TOOL_RESULT_LIMIT..]
    } else {
        tool_results
    };
    let fallback = (!tail.is_empty()).then(|| tail.join("\n"));
    SummaryPlan::Ask {
        context: grace_context(tail),
        fallback,
    }
}

/// Resolves a grace plan against the caller's (already performed) LLM answer.
///
/// `None` means the call failed: only then are the last tool results used. An
/// empty answer is *not* a failure in the Python original, so it yields
/// [`NO_OUTPUT`] rather than the fallback.
#[must_use]
pub fn resolve_summary(plan: SummaryPlan, llm_answer: Option<&str>) -> String {
    match plan {
        SummaryPlan::UseFinalText => String::new(),
        SummaryPlan::Ask { fallback, .. } => match llm_answer {
            Some(answer) => {
                let trimmed = answer.trim();
                if trimmed.is_empty() {
                    NO_OUTPUT.to_owned()
                } else {
                    trimmed.to_owned()
                }
            }
            None => fallback.unwrap_or_else(|| NO_OUTPUT.to_owned()),
        },
    }
}

/// Full grace-summarisation decision; `llm_answer` is injected, never fetched.
#[must_use]
pub fn grace_summary(final_text: &str, tool_results: &[&str], llm_answer: Option<&str>) -> String {
    match grace_plan(final_text, tool_results) {
        SummaryPlan::UseFinalText => final_text.to_owned(),
        plan @ SummaryPlan::Ask { .. } => resolve_summary(plan, llm_answer),
    }
}

// ─── T1414 — housekeeping defaults and reconciliation ───────────────────────

/// Persisted status of a scheduled task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    /// Eligible to run.
    Active,
    /// Kept but not dispatched.
    Paused,
}

/// How a task is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// A cron expression and `next_run` drive execution.
    Schedule,
    /// A counted event drives execution.
    Event,
}

/// The canonical trigger of a housekeeping default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HousekeepingTrigger {
    /// A cron task.
    Schedule {
        /// The cron expression.
        cron: &'static str,
    },
    /// An event task.
    Event {
        /// The event name.
        event: &'static str,
        /// Events needed per run.
        count: u16,
    },
}

impl HousekeepingTrigger {
    /// The trigger kind stored on the row.
    #[must_use]
    pub const fn kind(self) -> TriggerKind {
        match self {
            Self::Schedule { .. } => TriggerKind::Schedule,
            Self::Event { .. } => TriggerKind::Event,
        }
    }
}

/// One canonical built-in task from `HOUSEKEEPING_DEFAULTS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HousekeepingDefault {
    /// The `action` value, used as the identity of a built-in.
    pub action: &'static str,
    /// The display name.
    pub name: &'static str,
    /// The expected trigger.
    pub trigger: HousekeepingTrigger,
    /// Whether a fresh installation ships this task paused.
    pub ship_paused: bool,
    /// Older names that must be renamed to `name`.
    pub legacy_names: &'static [&'static str],
    /// Deprecated cron expressions that must be migrated.
    pub old_cron_expressions: &'static [&'static str],
}

/// Built-in housekeeping tasks, in the canonical Python order.
pub const HOUSEKEEPING_DEFAULTS: &[HousekeepingDefault] = &[
    HousekeepingDefault {
        action: "tidy_sessions",
        name: "Chat Sessions Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "session_created",
            count: 5,
        },
        ship_paused: false,
        legacy_names: &["Tidy Chat Sessions"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "tidy_documents",
        name: "Documents Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "document_created",
            count: 5,
        },
        ship_paused: false,
        legacy_names: &["Tidy Documents"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "consolidate_memory",
        name: "Memory Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "memory_added",
            count: 5,
        },
        ship_paused: false,
        legacy_names: &["Tidy Memory"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "tidy_research",
        name: "Research Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "research_completed",
            count: 5,
        },
        ship_paused: false,
        legacy_names: &["Tidy Research"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "summarize_emails",
        name: "Email (Summary)",
        trigger: HousekeepingTrigger::Schedule {
            cron: "0 */2 * * *",
        },
        ship_paused: true,
        legacy_names: &["Tidy Email (Summary)"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "draft_email_replies",
        name: "Email AI Auto Reply",
        trigger: HousekeepingTrigger::Schedule {
            cron: "0 */2 * * *",
        },
        ship_paused: true,
        legacy_names: &["Tidy Email (Replies)", "AI Auto Reply"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "email_auto_translate",
        name: "Email Auto Translate",
        trigger: HousekeepingTrigger::Schedule {
            cron: "0 */2 * * *",
        },
        ship_paused: true,
        legacy_names: &["Auto-translate Emails", "Auto Translate Email"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "extract_email_events",
        name: "Email Calendar Events",
        trigger: HousekeepingTrigger::Schedule {
            cron: "0 */1 * * *",
        },
        ship_paused: true,
        legacy_names: &["Email → Calendar Events"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "classify_events",
        name: "Calendar Classify Events",
        trigger: HousekeepingTrigger::Schedule {
            cron: "0 6,18 * * *",
        },
        ship_paused: true,
        legacy_names: &["Classify Calendar Events"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "check_email_urgency",
        name: "Email Tags",
        trigger: HousekeepingTrigger::Schedule { cron: "0 * * * *" },
        ship_paused: true,
        legacy_names: &["Email Triage", "Urgent Email"],
        old_cron_expressions: &["*/15 * * * *"],
    },
    HousekeepingDefault {
        action: "audit_skills",
        name: "Skills Audit",
        trigger: HousekeepingTrigger::Event {
            event: "skill_added",
            count: 5,
        },
        ship_paused: false,
        legacy_names: &["Audit Skills"],
        old_cron_expressions: &[],
    },
];

/// Built-in actions retired by `RETIRED_HOUSEKEEPING_ACTIONS`.
pub const RETIRED_HOUSEKEEPING_ACTIONS: &[&str] =
    &["tidy_calendar", "tidy_email_inbox", "mark_email_boundaries"];

/// Looks up a canonical default by action.
#[must_use]
pub fn housekeeping_default(action: &str) -> Option<&'static HousekeepingDefault> {
    HOUSEKEEPING_DEFAULTS
        .iter()
        .find(|default| default.action == action)
}

/// Resolves a current or legacy display name back to its action.
///
/// Python uses this to repair old rows created before `action` was reliable.
#[must_use]
pub fn action_for_housekeeping_name(name: &str) -> Option<&'static str> {
    HOUSEKEEPING_DEFAULTS.iter().find_map(|default| {
        if default.name == name || default.legacy_names.contains(&name) {
            Some(default.action)
        } else {
            None
        }
    })
}

/// True for an action that must be removed rather than seeded.
#[must_use]
pub fn is_retired_housekeeping_action(action: &str) -> bool {
    RETIRED_HOUSEKEEPING_ACTIONS.contains(&action)
}

/// The status given to a newly seeded default.
#[must_use]
pub const fn seeded_status(default: &HousekeepingDefault) -> TaskStatus {
    if default.ship_paused {
        TaskStatus::Paused
    } else {
        TaskStatus::Active
    }
}

/// Preferences consulted by `ensure_defaults` before changing a kept task's status.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UserTaskPrefs {
    /// The user enabled tasks.
    pub tasks_enabled: bool,
    /// The user has opened the tasks panel at least once.
    pub tasks_opened: bool,
}

/// The reconciliation status for a kept default.
///
/// Python only overrides status on a fresh install — once the user has enabled
/// or opened tasks, `ship_paused` no longer forces a transition.
#[must_use]
pub const fn reconciled_status(
    default: &HousekeepingDefault,
    current: TaskStatus,
    prefs: UserTaskPrefs,
) -> TaskStatus {
    if !prefs.tasks_enabled && !prefs.tasks_opened {
        seeded_status(default)
    } else {
        current
    }
}

/// An existing task row as observed by `ensure_defaults`.
///
/// `created_seq` is a deterministic stand-in for `created_at`: the caller
/// assigns increasing sequence numbers in insertion order, which reproduces
/// the Python tie-breaker without a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingHousekeeping {
    /// Row id.
    pub id: String,
    /// Stored action.
    pub action: String,
    /// Stored display name.
    pub name: String,
    /// Stored trigger kind.
    pub trigger_kind: TriggerKind,
    /// Stored trigger event, for event tasks.
    pub trigger_event: Option<String>,
    /// Stored trigger threshold.
    pub trigger_count: u16,
    /// Stored schedule (`Some("cron")` for cron tasks).
    pub schedule: Option<String>,
    /// Stored cron expression.
    pub cron_expression: Option<String>,
    /// Stored scheduled time.
    pub scheduled_time: Option<String>,
    /// Stored status.
    pub status: TaskStatus,
    /// Insertion-order tie-breaker.
    pub created_seq: u64,
    /// Whether this row still creates browser notifications.
    pub notifications_enabled: bool,
    /// Stored output target.
    pub output_target: Option<String>,
}

/// One write `ensure_defaults` must apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconcileStep {
    /// Delete a retired action row.
    Retire {
        /// Row id.
        id: String,
    },
    /// Delete a duplicate, keeping the id named by `keeper`.
    DeleteDuplicate {
        /// Row id to delete.
        id: String,
        /// Action whose duplicate is being removed.
        action: String,
    },
    /// Rename a legacy display name.
    Rename {
        /// Row id.
        id: String,
        /// Canonical name.
        to: &'static str,
    },
    /// Replace an old cron expression.
    MigrateCron {
        /// Row id.
        id: String,
        /// Canonical cron expression.
        to: &'static str,
    },
    /// Repair a trigger that no longer matches the default.
    NormalizeTrigger {
        /// Row id.
        id: String,
        /// Expected trigger kind.
        to: TriggerKind,
    },
    /// Change the persisted status.
    SetStatus {
        /// Row id.
        id: String,
        /// New status.
        status: TaskStatus,
    },
    /// Turn off browser notifications for a built-in.
    DisableNotifications {
        /// Row id.
        id: String,
    },
    /// Replace a default/session output target with `none`.
    SetOutputTargetNone {
        /// Row id.
        id: String,
    },
    /// Create a missing default.
    Seed {
        /// Action to create.
        action: &'static str,
        /// Initial status.
        status: TaskStatus,
    },
}

/// Score used by `ensure_defaults` to choose which duplicate to keep.
///
/// Python sorts by `(matches_default, is_active, created_at)` descending, so a
/// row matching the canonical definition wins, then an active row, then the
/// most recently created one.
#[must_use]
pub fn matches_housekeeping_default(
    task: &ExistingHousekeeping,
    default: &HousekeepingDefault,
) -> bool {
    if task.trigger_kind != default.trigger.kind() {
        return false;
    }
    match default.trigger {
        HousekeepingTrigger::Schedule { cron } => {
            task.schedule.as_deref() == Some("cron")
                && task.cron_expression.as_deref() == Some(cron)
                && task.scheduled_time.is_none()
        }
        HousekeepingTrigger::Event { event, count } => {
            task.trigger_event.as_deref() == Some(event)
                && task.trigger_count == count
                && task.schedule.is_none()
                && task.cron_expression.is_none()
                && task.scheduled_time.is_none()
        }
    }
}

fn keeper_score(task: &ExistingHousekeeping, default: &HousekeepingDefault) -> (u8, u8, u64) {
    (
        u8::from(matches_housekeeping_default(task, default)),
        u8::from(task.status == TaskStatus::Active),
        task.created_seq,
    )
}

/// Plans every `ensure_defaults` write in a deterministic order.
///
/// Retirements come first, then duplicate removal, then normalisation of the
/// keeper of each action, then seeding of actions with no surviving row.
#[must_use]
pub fn reconcile_housekeeping(
    existing: &[ExistingHousekeeping],
    prefs: UserTaskPrefs,
) -> Vec<ReconcileStep> {
    let mut steps = Vec::new();
    for task in existing {
        if is_retired_housekeeping_action(&task.action) {
            steps.push(ReconcileStep::Retire {
                id: task.id.clone(),
            });
        }
    }

    let mut kept: Vec<&ExistingHousekeeping> = Vec::new();
    for default in HOUSEKEEPING_DEFAULTS {
        let matching: Vec<&ExistingHousekeeping> = existing
            .iter()
            .filter(|task| {
                !is_retired_housekeeping_action(&task.action) && task.action == default.action
            })
            .collect();
        let Some(keeper) = matching
            .iter()
            .copied()
            .max_by_key(|task| keeper_score(task, default))
        else {
            continue;
        };
        kept.push(keeper);
        for dupe in matching.iter().copied().filter(|task| task.id != keeper.id) {
            steps.push(ReconcileStep::DeleteDuplicate {
                id: dupe.id.clone(),
                action: default.action.to_owned(),
            });
        }
    }

    for default in HOUSEKEEPING_DEFAULTS {
        let Some(task) = kept.iter().find(|task| task.action == default.action) else {
            continue;
        };
        if default
            .legacy_names
            .iter()
            .any(|legacy| *legacy == task.name)
        {
            steps.push(ReconcileStep::Rename {
                id: task.id.clone(),
                to: default.name,
            });
        }
        if let HousekeepingTrigger::Schedule { cron } = default.trigger
            && task.schedule.as_deref() == Some("cron")
            && default
                .old_cron_expressions
                .iter()
                .any(|old| task.cron_expression.as_deref() == Some(*old))
        {
            steps.push(ReconcileStep::MigrateCron {
                id: task.id.clone(),
                to: cron,
            });
        }
        if task.trigger_kind != default.trigger.kind() {
            steps.push(ReconcileStep::NormalizeTrigger {
                id: task.id.clone(),
                to: default.trigger.kind(),
            });
        } else if let HousekeepingTrigger::Event { event, count } = default.trigger {
            if task.trigger_event.as_deref() != Some(event) || task.trigger_count != count {
                steps.push(ReconcileStep::NormalizeTrigger {
                    id: task.id.clone(),
                    to: TriggerKind::Event,
                });
            }
        }
        let desired = reconciled_status(default, task.status, prefs);
        if desired != task.status {
            steps.push(ReconcileStep::SetStatus {
                id: task.id.clone(),
                status: desired,
            });
        }
        if task.notifications_enabled {
            steps.push(ReconcileStep::DisableNotifications {
                id: task.id.clone(),
            });
        }
        if task
            .output_target
            .as_deref()
            .is_none_or(|target| target == "session")
        {
            steps.push(ReconcileStep::SetOutputTargetNone {
                id: task.id.clone(),
            });
        }
    }

    for default in HOUSEKEEPING_DEFAULTS {
        if !kept.iter().any(|task| task.action == default.action) {
            steps.push(ReconcileStep::Seed {
                action: default.action,
                status: seeded_status(default),
            });
        }
    }
    steps
}

// ─── T1417 — admin-gated shell exec and SSE stream planning ─────────────────

/// Default timeout for a one-shot exec, in seconds.
pub const EXEC_TIMEOUT_SECS: u64 = 30;
/// Default timeout for a streamed command, in seconds.
pub const STREAM_TIMEOUT_SECS: u64 = 120;

/// The host the shell plan will run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostOs {
    /// Linux, macOS and other POSIX hosts.
    Posix,
    /// Native Windows, with no PTY and no tmux.
    Windows,
}

/// Who sent the shell request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerIdentity {
    /// An administrator.
    Admin,
    /// The in-process tool loopback, already validated by the auth middleware.
    InternalTool,
    /// No authenticated user.
    Missing,
    /// A bearer-token integration, never admin-equivalent.
    Api,
    /// An authenticated non-admin user.
    NonAdmin,
}

/// Parsed `Sec-Fetch-Site` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecFetchSite {
    /// A browser cross-site request; refused.
    CrossSite,
    /// A same-origin request.
    SameOrigin,
    /// A same-site request.
    SameSite,
    /// A direct navigation with no initiator.
    None,
    /// Any other value.
    Other(String),
}

impl SecFetchSite {
    /// Parses the header value.
    ///
    /// The comparison is case-insensitive and fail-closed: a browser may send
    /// `Cross-Site` with different casing, and treating that as safe would
    /// defeat the check.
    #[must_use]
    pub fn from_header(value: &str) -> Self {
        let value = value.trim();
        if value.eq_ignore_ascii_case("cross-site") {
            Self::CrossSite
        } else if value.eq_ignore_ascii_case("same-origin") {
            Self::SameOrigin
        } else if value.eq_ignore_ascii_case("same-site") {
            Self::SameSite
        } else if value.eq_ignore_ascii_case("none") {
            Self::None
        } else {
            Self::Other(value.to_owned())
        }
    }

    /// True only for a cross-site request.
    #[must_use]
    pub const fn is_cross_site(&self) -> bool {
        matches!(self, Self::CrossSite)
    }
}

/// Why a shell request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellRefusal {
    /// The caller is not an administrator.
    NonAdmin,
    /// The request was sent cross-site by a browser.
    CrossSite,
}

impl Display for ShellRefusal {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonAdmin => formatter.write_str("Admin only"),
            Self::CrossSite => formatter.write_str("Cross-site request rejected"),
        }
    }
}

impl std::error::Error for ShellRefusal {}

/// The inputs to the shell gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellGateInput {
    /// Whether an auth manager is installed. With none, the app is in trusted
    /// single-user localhost dev mode, as in `_require_admin`.
    pub auth_configured: bool,
    /// The resolved caller.
    pub caller: CallerIdentity,
    /// The parsed `Sec-Fetch-Site` header, if the client sent one.
    pub sec_fetch_site: Option<SecFetchSite>,
}

/// Proof that the gate passed.
///
/// The field is private and the type is neither `Clone` nor `Copy`; command
/// planning consumes it, so a plan cannot be built without a fresh approval.
#[derive(Debug, PartialEq, Eq)]
pub struct ShellAuthorization {
    _granted: (),
}

/// Checks the admin gate and the cross-site gate.
///
/// Admin status is checked first, exactly as the two Python guards are ordered
/// on the route. A refusal carries no command and no plan.
///
/// # Errors
///
/// Returns [`ShellRefusal::NonAdmin`] for an unauthenticated, bearer-only or
/// non-admin caller when auth is configured, and [`ShellRefusal::CrossSite`]
/// for a cross-site browser request from an authorised caller.
#[must_use]
pub fn authorize_shell(input: &ShellGateInput) -> Result<ShellAuthorization, ShellRefusal> {
    let admin = !input.auth_configured
        || matches!(
            input.caller,
            CallerIdentity::Admin | CallerIdentity::InternalTool
        );
    if !admin {
        return Err(ShellRefusal::NonAdmin);
    }
    if input
        .sec_fetch_site
        .as_ref()
        .is_some_and(SecFetchSite::is_cross_site)
    {
        return Err(ShellRefusal::CrossSite);
    }
    Ok(ShellAuthorization { _granted: () })
}

/// Effective command timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandTimeout {
    /// A bounded number of seconds.
    Secs(u64),
    /// The caller asked for no timeout (`0` in the wire request).
    Unbounded,
}

/// Resolves an optional wire timeout against the endpoint's default.
#[must_use]
pub const fn resolve_timeout(requested: Option<u64>, default_secs: u64) -> CommandTimeout {
    match requested {
        Some(0) => CommandTimeout::Unbounded,
        Some(secs) => CommandTimeout::Secs(secs),
        None => CommandTimeout::Secs(default_secs),
    }
}

/// Execution backend selected for a stream request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamBackend {
    /// Plain piped stdout/stderr.
    Pipe,
    /// Pseudo-TTY, for live progress bars.
    Pty,
    /// tmux session, which survives a browser disconnect.
    Tmux,
    /// Windows detached process plus a log-file tail, the tmux stand-in.
    WindowsDetached,
}

/// A shell request after parsing, before any command is run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellRequest {
    /// The command text.
    pub command: String,
    /// Whether the client asked for a PTY.
    pub use_pty: bool,
    /// Whether the client asked for tmux.
    pub use_tmux: bool,
    /// Optional timeout override; zero means unbounded.
    pub timeout: Option<u64>,
}

/// The inert plan handed to the executor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellPlan {
    /// The trimmed command to run.
    pub command: String,
    /// The resolved timeout.
    pub timeout: CommandTimeout,
    /// The selected backend.
    pub backend: StreamBackend,
}

impl ShellPlan {
    /// Plans a one-shot exec. Exec is always plain piping.
    #[must_use]
    pub fn exec_plan(_auth: ShellAuthorization, request: ShellRequest) -> Self {
        Self {
            command: request.command.trim().to_owned(),
            timeout: resolve_timeout(request.timeout, EXEC_TIMEOUT_SECS),
            backend: StreamBackend::Pipe,
        }
    }

    /// Plans an SSE stream, selecting the backend for this host.
    #[must_use]
    pub fn stream_plan(_auth: ShellAuthorization, os: HostOs, request: ShellRequest) -> Self {
        let backend = match (os, request.use_tmux, request.use_pty) {
            (_, true, _) => match os {
                HostOs::Windows => StreamBackend::WindowsDetached,
                HostOs::Posix => StreamBackend::Tmux,
            },
            (HostOs::Posix, false, true) => StreamBackend::Pty,
            (HostOs::Windows, false, _) => StreamBackend::Pipe,
            (HostOs::Posix, false, false) => StreamBackend::Pipe,
        };
        Self {
            command: request.command.trim().to_owned(),
            timeout: resolve_timeout(request.timeout, STREAM_TIMEOUT_SECS),
            backend,
        }
    }
}

/// One SSE event from the shell stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SseEvent {
    /// A line of standard output.
    Stdout(String),
    /// A line of standard error.
    Stderr(String),
    /// The process exit code.
    ExitCode(i32),
}

fn escape_json(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(escaped, "\\u{:04x}", u32::from(c));
            }
            c => escaped.push(c),
        }
    }
    escaped
}

impl SseEvent {
    /// The JSON payload of this event, in the shape the frontend parses.
    #[must_use]
    pub fn json(&self) -> String {
        match self {
            Self::Stdout(data) => format!(
                "{{\"stream\": \"stdout\", \"data\": \"{}\"}}",
                escape_json(data)
            ),
            Self::Stderr(data) => format!(
                "{{\"stream\": \"stderr\", \"data\": \"{}\"}}",
                escape_json(data)
            ),
            Self::ExitCode(code) => format!("{{\"exit_code\": {code}}}"),
        }
    }

    /// The complete SSE frame, including the blank-line separator.
    #[must_use]
    pub fn frame(&self) -> String {
        format!("data: {}\n\n", self.json())
    }
}

/// The events emitted for an empty command.
#[must_use]
pub fn empty_command_events() -> [SseEvent; 2] {
    [
        SseEvent::Stderr("No command provided".to_owned()),
        SseEvent::ExitCode(1),
    ]
}

// ─── T1418 — detached background jobs ───────────────────────────────────────

/// Why a detached job failed without a usable exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobFailure {
    /// The wrapper wrote a non-zero exit code to the exit file.
    NonZeroExit,
    /// The job outlived its maximum runtime and was reaped.
    TimedOut,
    /// The process vanished without writing an exit file.
    Died,
}

/// Status derived from an exit file and a liveness observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    /// No exit file yet and the process is still alive.
    Running,
    /// The exit file contains zero.
    Done {
        /// The exit code.
        exit_code: i32,
    },
    /// The exit file contains a failure, or the job was reaped/vanished.
    Failed {
        /// The exit code, always `-1` when there is no exit file.
        exit_code: i32,
        /// Why the job failed.
        cause: JobFailure,
    },
}

/// Parses the exit file the same way `bg_jobs.refresh` does.
///
/// Empty and unparsable contents become `1`, so a truncated file never reads
/// as success.
#[must_use]
pub fn parse_exit_code(contents: &str) -> i32 {
    let trimmed = contents.trim();
    if trimmed.is_empty() {
        return 1;
    }
    trimmed.parse::<i32>().unwrap_or(1)
}

/// Reconciles a running job against the on-disk exit file.
///
/// The exit file is authoritative: even a live PID with an exit file is done,
/// and a dead PID with no exit file is only `Died` after the timeout check.
#[must_use]
pub fn bg_status(
    exit_file: Option<&str>,
    pid_alive: bool,
    elapsed_secs: u64,
    max_runtime_secs: u64,
) -> JobStatus {
    if let Some(contents) = exit_file {
        let code = parse_exit_code(contents);
        return if code == 0 {
            JobStatus::Done { exit_code: code }
        } else {
            JobStatus::Failed {
                exit_code: code,
                cause: JobFailure::NonZeroExit,
            }
        };
    }
    if elapsed_secs > max_runtime_secs {
        return JobStatus::Failed {
            exit_code: -1,
            cause: JobFailure::TimedOut,
        };
    }
    if !pid_alive {
        return JobStatus::Failed {
            exit_code: -1,
            cause: JobFailure::Died,
        };
    }
    JobStatus::Running
}

/// Shell used by the detached wrapper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgShellKind {
    /// POSIX or Git Bash.
    Bash,
    /// Windows without any bash on `PATH`.
    Cmd,
}

/// Paths injected by the caller; this module never touches the filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgPaths {
    /// The file containing only the user command.
    pub command_script: String,
    /// The captured stdout/stderr log.
    pub log: String,
    /// The file the wrapper writes the exit code to.
    pub exit_file: String,
}

/// The two scripts needed to launch a detached job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BgScripts {
    /// The user command, isolated in its own script.
    pub user_script: String,
    /// The wrapper that records the child's real exit status.
    pub wrapper_script: String,
}

/// Quotes a path the way Python's `shlex.quote` does.
#[must_use]
pub fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    if value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&byte))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Builds the isolated user script and the exit-file wrapper.
///
/// The user command is never interpolated into the wrapper: an `exit` in the
/// command, an unbalanced parenthesis or a trailing continuation can only
/// affect the child script, leaving `$?` / `%ERRORLEVEL%` intact.
#[must_use]
pub fn bg_scripts(command: &str, paths: &BgPaths, kind: BgShellKind) -> BgScripts {
    match kind {
        BgShellKind::Bash => {
            let command_path = posix_quote(&paths.command_script);
            let log_path = posix_quote(&paths.log);
            let exit_path = posix_quote(&paths.exit_file);
            BgScripts {
                user_script: format!("{command}\n"),
                wrapper_script: format!(
                    "bash {command_path} > {log_path} 2>&1\necho $? > {exit_path}\n"
                ),
            }
        }
        BgShellKind::Cmd => {
            let child = paths.command_script.replace('"', "\"\"");
            let log = paths.log.replace('"', "\"\"");
            let exit_file = paths.exit_file.replace('"', "\"\"");
            BgScripts {
                user_script: format!("@echo off\r\n{command}\r\n"),
                wrapper_script: format!(
                    "@echo off\r\ncall \"{child}\" > \"{log}\" 2>&1\r\necho %ERRORLEVEL%> \"{exit_file}\"\r\n"
                ),
            }
        }
    }
}

// ─── T1419 — platform-safe liveness probe ───────────────────────────────────

/// The platform a liveness check is running on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostPlatform {
    /// POSIX: `kill(pid, 0)` is a harmless existence probe.
    Posix,
    /// Windows: `kill(pid, 0)` calls `TerminateProcess` and would kill the job.
    Windows,
}

/// The platform helper a probe must have used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LivenessProbe {
    /// Win32 `OpenProcess` + `GetExitCodeProcess`.
    Win32ExitCode,
    /// POSIX signal-0 existence check.
    SignalZero,
}

/// An observation produced by the platform helper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeObservation {
    /// The helper that produced the observation.
    pub probe: LivenessProbe,
    /// Whether the process was alive.
    pub alive: bool,
}

/// The only probe allowed on this platform.
#[must_use]
pub const fn platform_probe(platform: HostPlatform) -> LivenessProbe {
    match platform {
        HostPlatform::Windows => LivenessProbe::Win32ExitCode,
        HostPlatform::Posix => LivenessProbe::SignalZero,
    }
}

/// Decides whether a pid is alive, rejecting a mismatched probe.
///
/// A signal-0 observation on Windows is discarded rather than trusted: the
/// helper that produced it would have terminated the process it was checking.
#[must_use]
pub fn pid_alive(
    platform: HostPlatform,
    pid: Option<u32>,
    observation: Option<ProbeObservation>,
) -> bool {
    let Some(pid) = pid else {
        return false;
    };
    if pid == 0 {
        return false;
    }
    let expected = platform_probe(platform);
    observation.is_some_and(|observed| observed.probe == expected && observed.alive)
}

// ─── T1421 — `#!bg` marker ───────────────────────────────────────────────────

/// Accepted spellings of the background marker.
pub const BG_MARKERS: &[&str] = &[
    "#!bg",
    "#bg",
    "# bg",
    "#background",
    "# background",
    "@background",
    "# @background",
];

/// A bash command classified by its leading marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BgCommand {
    /// Run detached; the marker line has been removed.
    Background {
        /// The command without its marker.
        command: String,
    },
    /// Run in the foreground, unchanged.
    Foreground {
        /// The original command.
        command: String,
    },
}

/// Recognises a background marker at the *start* of a command only.
///
/// Leading blank lines are skipped, as in the Python original. A marker on any
/// later line is ordinary command text and must not switch execution modes.
#[must_use]
pub fn split_bg_marker(content: &str) -> BgCommand {
    let mut lines: Vec<&str> = content.split('\n').collect();
    let first = lines
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(lines.len());
    if let Some(index) = lines.get(first)
        && BG_MARKERS
            .iter()
            .any(|marker| index.trim().eq_ignore_ascii_case(marker))
    {
        lines.remove(first);
        return BgCommand::Background {
            command: lines.join("\n").trim().to_owned(),
        };
    }
    BgCommand::Foreground {
        command: content.to_owned(),
    }
}

// ─── T1423 — task UI refresh policy ─────────────────────────────────────────

/// The interval the legacy tasks UI polled notifications at, in milliseconds.
pub const LEGACY_NOTIFICATION_POLL_MS: u64 = 30_000;

/// How the task UI learns that something changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRefreshPolicy {
    /// Poll on a timer. Kept only to prove the legacy decision is not chosen.
    Poll {
        /// Milliseconds between polls.
        interval_ms: u64,
    },
    /// Subscribe to a broadcast channel and refresh on events.
    Broadcast,
}

/// The policy the task UI must use.
#[must_use]
pub const fn task_refresh_policy() -> TaskRefreshPolicy {
    TaskRefreshPolicy::Broadcast
}

/// True when a timer-based notification poller would still be needed.
#[must_use]
pub const fn needs_poller(policy: TaskRefreshPolicy) -> bool {
    matches!(policy, TaskRefreshPolicy::Poll { .. })
}

/// Events the task UI may receive over its broadcast subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskUiEvent {
    /// A task notification arrived.
    Notification,
    /// A task run started or finished.
    RunChanged,
    /// A task row was created, changed or deleted.
    TaskChanged,
    /// An unrelated event on the same channel.
    Unrelated,
}

/// What the UI does with one broadcast event.
#[must_use]
pub const fn refresh_action(policy: TaskRefreshPolicy, event: TaskUiEvent) -> RefreshAction {
    match (policy, event) {
        (TaskRefreshPolicy::Broadcast, TaskUiEvent::Unrelated) => RefreshAction::Ignore,
        (TaskRefreshPolicy::Broadcast, _) => RefreshAction::Reload,
        (TaskRefreshPolicy::Poll { .. }, _) => RefreshAction::Ignore,
    }
}

/// UI response to an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshAction {
    /// Re-fetch the affected task view.
    Reload,
    /// Do nothing; a poller (if any) owns refreshes.
    Ignore,
}
