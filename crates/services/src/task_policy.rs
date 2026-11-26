//! Pure scheduler-loop policies for scheduled tasks.
//!
//! This module ports the *decision* half of `src/task_scheduler.py` and the
//! event bus's counter. The Python loop owns a wall clock, an `asyncio`
//! semaphore and a task handle; none of that is reproduced here. Instead every
//! function takes the values it needs as arguments and returns a decision that
//! the (separately owned) loop applies. Nothing in this module reads a clock,
//! sleeps, spawns a task or touches a database.
//!
//! The behaviours pinned here are:
//!
//! * the loop's 10 s startup grace and `max(1.0, min(60.0, delta))` adaptive
//!   sleep (`task_scheduler.py:673-699`);
//! * foreground activity deferring every due task to `now + 15 min` and
//!   skipping it for this round (`task_scheduler.py:701-735`);
//! * the strict one-model-task-at-a-time rule (`Semaphore(1)`,
//!   `task_scheduler.py:358-362,773`) expressed as a typed state machine, with
//!   a `Queued` run that must exist before a `Running` run can be built
//!   (`task_scheduler.py:737-761,870-890`);
//! * advancing `next_run` on failure and the five-minute fallback commit
//!   (`task_scheduler.py:1119-1164`);
//! * chain cycle detection capped at depth 10 plus same-owner validation
//!   (`task_scheduler.py:1075-1087,2159-2174`);
//! * the event-bus threshold counter and the "persist `next_run` before handoff"
//!   rule (`src/event_bus.py:93-114`);
//! * the built-in action registry and its `TaskNoop` / `TaskDeferred`
//!   semantics (`src/builtin_actions.py:412-433,3394-3416`).

#![deny(missing_docs)]

use std::{
    collections::{HashMap, HashSet},
    error::Error,
    fmt::{Display, Formatter},
};

// ─── Injected time ──────────────────────────────────────────────────────────

/// A naive-UTC instant expressed as whole seconds since the Unix epoch.
///
/// The scheduler's clock is injected: callers pass the observed `now` and this
/// module only does integer arithmetic on it. That keeps every decision
/// deterministic and removes the possibility of a test depending on the wall
/// clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskInstant(i64);

impl TaskInstant {
    /// Builds an instant from whole seconds since the Unix epoch.
    #[must_use]
    pub const fn from_epoch_secs(secs: i64) -> Self {
        Self(secs)
    }

    /// Whole seconds since the Unix epoch.
    #[must_use]
    pub const fn epoch_secs(self) -> i64 {
        self.0
    }

    /// Returns the instant `secs` seconds later, saturating at the `i64` bound.
    #[must_use]
    pub fn plus_secs(self, secs: i64) -> Self {
        Self(self.0.saturating_add(secs))
    }

    /// True when this instant is strictly before `other`.
    #[must_use]
    pub const fn is_before(self, other: Self) -> bool {
        self.0 < other.0
    }
}

// ─── T1402 — loop timing ────────────────────────────────────────────────────

/// Seconds the Python loop sleeps before its first due-task scan.
pub const STARTUP_GRACE_SECS: f64 = 10.0;
/// Lower bound of the adaptive sleep.
pub const MIN_SLEEP_SECS: f64 = 1.0;
/// Upper bound of the adaptive sleep, also the "no next run" default.
pub const MAX_SLEEP_SECS: f64 = 60.0;
/// Alias used by callers that have no `next_run` to measure a delta against.
pub const DEFAULT_SLEEP_SECS: f64 = MAX_SLEEP_SECS;

/// Clamps a delta to `[1.0, 60.0]`, exactly as `max(1.0, min(60.0, delta))`.
///
/// Python's `min(60.0, nan)` returns `60.0` (`nan < 60.0` is false), so a NaN
/// delta maps to the upper bound rather than propagating through `f64::clamp`
/// and spinning the loop. A missing delta means "no active task has a
/// `next_run`" and also yields the full minute.
#[must_use]
pub fn adaptive_sleep(delta: f64) -> f64 {
    if delta.is_nan() {
        MAX_SLEEP_SECS
    } else {
        delta.clamp(MIN_SLEEP_SECS, MAX_SLEEP_SECS)
    }
}

/// Applies [`adaptive_sleep`] to an optional delta.
#[must_use]
pub fn sleep_for_next(seconds_until_next: Option<f64>) -> f64 {
    seconds_until_next.map_or(DEFAULT_SLEEP_SECS, adaptive_sleep)
}

/// True once the caller has observed ten seconds of startup grace.
///
/// The comparison is inclusive: at exactly `10.0` the loop may run its first
/// due-task scan. Anything below is still the grace period.
#[must_use]
pub fn startup_grace_elapsed(elapsed_secs: f64) -> bool {
    elapsed_secs >= STARTUP_GRACE_SECS
}

/// The two phases of the external scheduler loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopPhase {
    /// The 10 s startup grace is running; no due-task scan happens yet.
    StartupGrace,
    /// Due-task scans may run and the adaptive sleep applies.
    Running,
}

/// Typed timing state for the loop.
///
/// The loop itself lives elsewhere (it needs cancellation and a clock). This
/// value lets a caller ask "how long should I sleep?" without any time source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopScheduler {
    /// The current phase.
    pub phase: LoopPhase,
}

impl Default for LoopScheduler {
    fn default() -> Self {
        Self {
            phase: LoopPhase::StartupGrace,
        }
    }
}

impl LoopScheduler {
    /// A fresh scheduler in its startup grace.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How long the caller should sleep before its next action.
    ///
    /// During the grace phase this is exactly [`STARTUP_GRACE_SECS`], whatever
    /// `seconds_until_next` says; afterwards it is the adaptive sleep.
    #[must_use]
    pub fn sleep_secs(&self, seconds_until_next: Option<f64>) -> f64 {
        match self.phase {
            LoopPhase::StartupGrace => STARTUP_GRACE_SECS,
            LoopPhase::Running => sleep_for_next(seconds_until_next),
        }
    }

    /// Moves this scheduler into the running phase once the grace has elapsed.
    #[must_use]
    pub const fn ready(self) -> Self {
        Self {
            phase: LoopPhase::Running,
        }
    }
}

// ─── T1403 — foreground gating ──────────────────────────────────────────────

/// Seconds a due task is pushed forward when Odysseus is in use.
pub const FOREGROUND_DEFER_SECS: i64 = 15 * 60;

/// Whether the user is currently interacting with Odysseus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForegroundActivity {
    /// The user is active; due work must not run.
    Active,
    /// The user is idle; due work may run.
    Idle,
}

/// What to do with one due task in a scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DueAction {
    /// Dispatch the task this round.
    Run,
    /// Skip it and persist `next_run` at the given instant.
    Skip {
        /// The new `next_run` to commit before ending the scan.
        next_run: TaskInstant,
    },
}

/// Decides the fate of a due task.
///
/// With [`ForegroundActivity::Active`] the task is skipped, never dispatched,
/// and its `next_run` becomes exactly `now + 900 s`. With `Idle` it is
/// dispatched normally.
#[must_use]
pub fn due_task_decision(activity: ForegroundActivity, now: TaskInstant) -> DueAction {
    match activity {
        ForegroundActivity::Active => DueAction::Skip {
            next_run: now.plus_secs(FOREGROUND_DEFER_SECS),
        },
        ForegroundActivity::Idle => DueAction::Run,
    }
}

/// The result of scanning all due tasks in one tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueScan<T> {
    /// Tasks that may be dispatched this round.
    pub dispatch: Vec<T>,
    /// Skipped tasks paired with the `next_run` to persist for each.
    pub deferred: Vec<(T, TaskInstant)>,
}

/// Applies [`due_task_decision`] to every due task in a tick.
///
/// Foreground activity suppresses *all* of them: none is dispatched and each
/// gets the same `now + 15 min` deadline, mirroring the Python loop which
/// commits once after the scan when `foreground_active and due`.
#[must_use]
pub fn due_scan<T: Clone>(activity: ForegroundActivity, due: &[T], now: TaskInstant) -> DueScan<T> {
    let mut scan = DueScan {
        dispatch: Vec::with_capacity(due.len()),
        deferred: Vec::with_capacity(due.len()),
    };
    for task in due {
        match due_task_decision(activity, now) {
            DueAction::Run => scan.dispatch.push(task.clone()),
            DueAction::Skip { next_run } => scan.deferred.push((task.clone(), next_run)),
        }
    }
    scan
}

// ─── T1404 / T1405 — model slot and queued-before-running typestate ─────────

/// Whether the single model slot is available.
///
/// The Python scheduler holds `asyncio.Semaphore(1)`: strict serial execution
/// is a hard guarantee, not a configurable cap. The second model-backed task
/// that arrives is queued rather than started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ModelSlotState {
    /// No model-backed task is running.
    #[default]
    Free,
    /// A model-backed task is running.
    Occupied,
}

/// Proof that a model slot was granted to one task.
///
/// The field is private and the type is deliberately neither `Clone` nor
/// `Copy`: [`QueuedRun::start`] consumes the permit, so one admission can never
/// start two runs. A caller cannot construct this value without going through
/// [`ModelSlotState::admit`].
#[derive(Debug, PartialEq, Eq)]
pub struct SlotPermit {
    _granted: (),
}

/// The outcome of asking for the model slot.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    /// The slot was free; this one permit authorises a single run to start.
    Start(SlotPermit),
    /// The slot is occupied; the run must stay queued.
    Queue,
}

impl ModelSlotState {
    /// Requests the slot, transitioning `Free` → `Occupied` on success.
    ///
    /// A second call while `Occupied` returns [`Admission::Queue`] and leaves
    /// the state unchanged, so at most one [`SlotPermit`] exists at a time.
    pub fn admit(&mut self) -> Admission {
        match self {
            Self::Free => {
                *self = Self::Occupied;
                Admission::Start(SlotPermit { _granted: () })
            }
            Self::Occupied => Admission::Queue,
        }
    }

    /// Releases the slot, making it available for the next queued run.
    pub fn release(&mut self) {
        *self = Self::Free;
    }
}

/// A `TaskRun` row created with `status = "queued"` before waiting on the slot.
///
/// Python writes this row first (`task_scheduler.py:737-761`) so the UI can
/// show a task waiting behind another. The Rust model makes the queue entry a
/// distinct type: a `RunningRun` can only be produced by consuming one of
/// these, so a running state cannot exist without a queued predecessor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRun {
    /// The run's id.
    pub run_id: String,
    /// The task this run belongs to.
    pub task_id: String,
}

impl QueuedRun {
    /// Creates the queued run record.
    #[must_use]
    pub fn new(run_id: impl Into<String>, task_id: impl Into<String>) -> Self {
        Self {
            run_id: run_id.into(),
            task_id: task_id.into(),
        }
    }

    /// Flips this run from `queued` to `running`.
    ///
    /// The permit proves the model slot was actually acquired. Since a permit
    /// cannot be forged or duplicated, there is no path from a queued run to a
    /// running one without an admission — and no path to a second concurrent
    /// running one.
    #[must_use]
    pub fn start(self, _permit: SlotPermit) -> RunningRun {
        RunningRun { queued: self }
    }
}

/// A `TaskRun` that has acquired the slot and is executing.
///
/// Its fields are private; the only constructor is [`QueuedRun::start`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningRun {
    queued: QueuedRun,
}

impl RunningRun {
    /// The run's id.
    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.queued.run_id
    }

    /// The task this run belongs to.
    #[must_use]
    pub fn task_id(&self) -> &str {
        &self.queued.task_id
    }

    /// Completes the run and releases nothing: caller-owned slot state is
    /// released explicitly with [`ModelSlotState::release`].
    #[must_use]
    pub fn finish(self) -> FinishedRun {
        FinishedRun {
            run_id: self.queued.run_id,
            task_id: self.queued.task_id,
        }
    }
}

/// A terminal run record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedRun {
    /// The run's id.
    pub run_id: String,
    /// The task this run belonged to.
    pub task_id: String,
}

// ─── T1407 — failure transition and fallback recovery ──────────────────────

/// How a task is triggered, used to decide whether `next_run` applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// A `next_run` drives execution.
    Schedule,
    /// An event counter drives execution.
    Event,
    /// A webhook drives execution.
    Webhook,
}

/// The scheduling fields the failure path reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskState {
    /// How the task is triggered.
    pub trigger: TriggerKind,
    /// The previous `next_run`, passed in so tests can assert it was stale.
    pub next_run: Option<TaskInstant>,
}

/// Statuses a `TaskRun` can carry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Waiting for the model slot.
    Queued,
    /// Executing.
    Running,
    /// Finished successfully.
    Success,
    /// Finished with an error.
    Error,
    /// Ended because it was stopped or because recovery committed instead.
    Aborted,
    /// Skipped with a recorded reason.
    Skipped,
}

/// The persisted outcome of a failure, including the advanced `next_run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FailureTransition {
    /// Status written to the run row.
    pub run_status: RunStatus,
    /// `next_run` to persist; `None` for non-scheduled tasks.
    pub next_run: Option<TaskInstant>,
}

/// Delay applied by the fresh-session recovery when the failure commit fails.
pub const COMMIT_FALLBACK_DELAY_SECS: i64 = 5 * 60;

/// Computes the failure transition, with and without a successful commit.
///
/// Both arms advance `next_run` for a schedule-triggered task: the normal path
/// uses the freshly recomputed value, and the fallback uses `now + 5 min`. A
/// failing task therefore cannot keep re-dispatching from a stale past date.
/// The run row is `Error` on the normal path and `Aborted` on the fallback,
/// matching the two writes in the Python error handler.
#[must_use]
pub fn failure_transition(
    commit_ok: bool,
    task: &TaskState,
    now: TaskInstant,
    recomputed_next_run: Option<TaskInstant>,
) -> FailureTransition {
    if task.trigger != TriggerKind::Schedule {
        return FailureTransition {
            run_status: if commit_ok {
                RunStatus::Error
            } else {
                RunStatus::Aborted
            },
            next_run: None,
        };
    }
    if commit_ok {
        FailureTransition {
            run_status: RunStatus::Error,
            next_run: recomputed_next_run,
        }
    } else {
        FailureTransition {
            run_status: RunStatus::Aborted,
            next_run: Some(now.plus_secs(COMMIT_FALLBACK_DELAY_SECS)),
        }
    }
}

// ─── T1411 — task chaining ──────────────────────────────────────────────────

/// Maximum number of links walked by cycle detection.
pub const MAX_CHAIN_DEPTH: usize = 10;

/// One node of a task chain: its owner and its `then_task_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChainLink {
    /// The task's owner.
    pub owner: String,
    /// The task to run next, if any.
    pub next: Option<String>,
}

/// Owner-scoped chain graph keyed by task id.
pub type ChainGraph = HashMap<String, ChainLink>;

/// Why a chain was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainRefusal {
    /// The target task does not exist.
    Missing,
    /// The target belongs to a different owner.
    CrossOwner,
    /// The chain loops back on itself, reaches a foreign owner or exceeds
    /// [`MAX_CHAIN_DEPTH`].
    Cycle,
}

/// The decision for a proposed `then_task_id` handoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChainDecision {
    /// The chain target is safe to dispatch.
    Allowed,
    /// The handoff must not happen.
    Refused(ChainRefusal),
}

/// Detects cycles in a chain, mirroring `TaskScheduler._has_chain_cycle`.
///
/// A repeated id, a link owned by someone other than `owner`, or ten links
/// without reaching a terminal node all count as a cycle. A chain that ends
/// within ten links is fine.
#[must_use]
pub fn detect_cycle<'a>(start: &'a str, owner: &str, graph: &'a ChainGraph) -> bool {
    let mut visited: HashSet<&'a str> = HashSet::new();
    let mut current = start;
    for _ in 0..MAX_CHAIN_DEPTH {
        if !visited.insert(current) {
            return true;
        }
        let Some(link) = graph.get(current) else {
            return false;
        };
        if link.owner != owner {
            return true;
        }
        let Some(next) = link.next.as_deref() else {
            return false;
        };
        current = next;
    }
    true
}

/// Validates a chain handoff from `from_owner` to `target`.
///
/// The target must exist and share the owner; then [`detect_cycle`] rejects a
/// loop or an over-deep chain. A foreign owner encountered deeper in the
/// chain is reported as [`ChainRefusal::Cycle`], exactly as the Python's
/// `_has_chain_cycle` returns `True` for an owner mismatch at any depth.
#[must_use]
pub fn validate_chain(from_owner: &str, target: &str, graph: &ChainGraph) -> ChainDecision {
    let Some(link) = graph.get(target) else {
        return ChainDecision::Refused(ChainRefusal::Missing);
    };
    if link.owner != from_owner {
        return ChainDecision::Refused(ChainRefusal::CrossOwner);
    }
    if detect_cycle(target, from_owner, graph) {
        return ChainDecision::Refused(ChainRefusal::Cycle);
    }
    ChainDecision::Allowed
}

// ─── T1412 — event threshold counter ───────────────────────────────────────

/// What an event does to one task's counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAction {
    /// The threshold has not been reached yet.
    Wait,
    /// The threshold was reached: persist `next_run` *before* handing off.
    Fire {
        /// The `next_run` written to the row before the scheduler is called.
        next_run: TaskInstant,
    },
}

/// A counter decision and the value to store back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventDecision {
    /// The action to take.
    pub action: EventAction,
    /// The counter to persist after this event.
    pub counter_after: u64,
}

/// Applies one event to a counter, with `trigger_count or 1` semantics.
#[must_use]
pub fn event_decision(counter: u64, threshold: u64, now: TaskInstant) -> EventDecision {
    let threshold = threshold.max(1);
    let next = counter.saturating_add(1);
    if next >= threshold {
        EventDecision {
            action: EventAction::Fire { next_run: now },
            counter_after: 0,
        }
    } else {
        EventDecision {
            action: EventAction::Wait,
            counter_after: next,
        }
    }
}

/// Mutable wrapper around [`event_decision`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EventCounter {
    count: u64,
    threshold: u64,
}

impl EventCounter {
    /// Creates a counter that fires every `threshold` events.
    #[must_use]
    pub const fn new(threshold: u64) -> Self {
        Self {
            count: 0,
            threshold,
        }
    }

    /// Records one event, returning what the caller must do.
    #[must_use]
    pub fn record(&mut self, now: TaskInstant) -> EventAction {
        let decision = event_decision(self.count, self.threshold, now);
        self.count = decision.counter_after;
        decision.action
    }

    /// The current counter value.
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }
}

// ─── T1413 — built-in action registry ──────────────────────────────────────

/// The control-flow effect of a built-in action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionEffect {
    /// Normal work with a result.
    Work,
    /// `TaskNoop`: nothing to do, mark the run skipped and advance the schedule.
    Noop,
    /// `TaskDeferred`: run later without recording a skipped run.
    Defer {
        /// Requested delay in seconds.
        delay_secs: i64,
    },
}

/// One registered built-in action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinAction {
    /// The `action` value stored on a task row.
    pub name: &'static str,
    /// What the action does when it finds nothing (or needs a retry).
    pub effect: ActionEffect,
    /// Whether this action must wait for the single model slot.
    pub model_backed: bool,
}

/// Why registering an action failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryError {
    /// An action with this name is already registered.
    Duplicate(String),
}

impl Display for RegistryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Duplicate(name) => {
                write!(formatter, "built-in action '{name}' is already registered")
            }
        }
    }
}

impl Error for RegistryError {}

/// The built-in action registry, with duplicate detection.
#[derive(Debug, Default, Clone)]
pub struct ActionRegistry {
    actions: Vec<BuiltinAction>,
}

impl ActionRegistry {
    /// An empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an action, refusing a duplicate name.
    ///
    /// # Errors
    ///
    /// Returns [`RegistryError::Duplicate`] when `action.name` is already
    /// present. The existing entry is left untouched.
    pub fn register(&mut self, action: BuiltinAction) -> Result<(), RegistryError> {
        if self.actions.iter().any(|entry| entry.name == action.name) {
            return Err(RegistryError::Duplicate(action.name.to_owned()));
        }
        self.actions.push(action);
        Ok(())
    }

    /// Looks up an action by its stored name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&BuiltinAction> {
        self.actions.iter().find(|entry| entry.name == name)
    }

    /// Number of registered actions.
    #[must_use]
    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// Iterates over the registered actions.
    pub fn iter(&self) -> impl Iterator<Item = &BuiltinAction> {
        self.actions.iter()
    }

    /// The canonical registry seeded from Python's `BUILTIN_ACTIONS`.
    ///
    /// `model_backed` mirrors `_MODEL_BACKED_ACTIONS`; `effect` records which
    /// actions routinely raise `TaskNoop` / `TaskDeferred` in
    /// `src/builtin_actions.py`. `ping_events` and `ping_notes` are absent:
    /// they are background infrastructure, not registry actions.
    #[must_use]
    pub fn builtins() -> Self {
        Self {
            actions: BUILTIN_ACTION_SEED.to_vec(),
        }
    }
}

/// Canonical built-in actions, in the same order as `BUILTIN_ACTIONS`.
const BUILTIN_ACTION_SEED: &[BuiltinAction] = &[
    BuiltinAction {
        name: "tidy_sessions",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        // Python's action_tidy_documents always returns (result, True) — it
        // never raises TaskNoop, so a successful tidy must be recorded as work.
        name: "tidy_documents",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        name: "consolidate_memory",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "tidy_research",
        effect: ActionEffect::Noop,
        model_backed: false,
    },
    BuiltinAction {
        name: "summarize_emails",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "draft_email_replies",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "email_auto_translate",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        // Every no-work path in Python's action_extract_email_events raises
        // TaskNoop (builtin_actions.py:1551,1557,1561), so the registry must
        // classify it as Noop, not Work.
        name: "extract_email_events",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "classify_events",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "daily_brief",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        name: "learn_sender_signatures",
        effect: ActionEffect::Work,
        model_backed: true,
    },
    BuiltinAction {
        name: "ssh_command",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        name: "run_script",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        name: "run_local",
        effect: ActionEffect::Work,
        model_backed: false,
    },
    BuiltinAction {
        name: "test_skills",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "audit_skills",
        effect: ActionEffect::Defer {
            delay_secs: 20 * 60,
        },
        model_backed: true,
    },
    BuiltinAction {
        name: "check_email_urgency",
        effect: ActionEffect::Noop,
        model_backed: true,
    },
    BuiltinAction {
        name: "cookbook_serve",
        effect: ActionEffect::Work,
        model_backed: false,
    },
];
