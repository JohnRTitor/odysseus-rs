//! Pure task decisions that complement [`crate::task_policy`].
//!
//! This module ports the remaining *decision* halves of the Python task
//! subsystem without owning a clock, a database, a socket or a task handle:
//!
//! * natural-language task parsing (`routes/task/task_routes.py:1088-1179`):
//!   the result is a [`TaskDraft`] with no id and no `next_run`, so a model
//!   misreading can never put a live task straight into the scheduler;
//! * `HH:MM` validation (`src/task_scheduler.py:172-186`), which fails closed
//!   on malformed data instead of letting an `IndexError`/`ValueError` escape
//!   as an HTTP 500;
//! * webhook-token checking (`routes/task/task_routes.py:1045-1070`): a
//!   mismatch is indistinguishable from "no such task" (404), never 401/403;
//! * the restart checkpoint (`src/task_scheduler.py:456-508`): pending runs at
//!   or before the checkpoint belong to the previous process and are skipped;
//! * the background-job follow-up rule (`src/bg_monitor.py:92-158`), where
//!   `mark_followed_up` requires a success proof so failures are retried;
//! * the single model slot (`src/task_scheduler.py:358-362,737-761`) as a
//!   typestate: only an idle slot can hand out a permit, and the permit is a
//!   linear token that cannot be copied;
//! * the personal-assistant selection and default-assistant dedupe sweep
//!   (`routes/assistant_routes.py:96-121`, `src/task_scheduler.py:510-547`).
//!
//! Every value here is injected by the caller. Nothing reads the wall clock,
//! sleeps, spawns, or performs IO.

#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::{Debug, Display, Formatter},
    marker::PhantomData,
};

use crate::task_policy::TaskInstant;

// ─── T1416 — natural-language parsing yields a draft, never a live task ────

/// The task kinds the parse route accepts from a model answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftTaskType {
    /// A plain prompt run by the model on schedule.
    Llm,
    /// A research question run by the research pipeline.
    Research,
}

impl DraftTaskType {
    /// Parses the model's `task_type` string, defaulting unknown values to LLM.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("research") => Self::Research,
            _ => Self::Llm,
        }
    }

    /// The wire spelling used by the task form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Research => "research",
        }
    }
}

/// Schedule frequencies shared by the parse route and `compute_next_run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleKind {
    /// Once a day at the given wall-clock time.
    Daily,
    /// Once a week on the given weekday.
    Weekly,
    /// Once a month on the given day-of-month.
    Monthly,
    /// A one-off date.
    Once,
    /// A `cron` expression.
    Cron,
}

impl ScheduleKind {
    /// Parses the model's `schedule` string, defaulting unknown values to daily.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("weekly") => Self::Weekly,
            Some("monthly") => Self::Monthly,
            Some("once") => Self::Once,
            Some("cron") => Self::Cron,
            _ => Self::Daily,
        }
    }

    /// The wire spelling used by the task form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Daily => "daily",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Once => "once",
            Self::Cron => "cron",
        }
    }
}

/// Where a task's result is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTarget {
    /// Back into the originating chat session.
    Session,
    /// Emailed to the owner.
    Email,
    /// A browser notification.
    Notification,
}

impl OutputTarget {
    /// Parses the model's `output_target`, defaulting unknown values to session.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some("email") => Self::Email,
            Some("notification") => Self::Notification,
            _ => Self::Session,
        }
    }

    /// The wire spelling used by the task form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Email => "email",
            Self::Notification => "notification",
        }
    }
}

/// A validated 24-hour wall-clock time.
///
/// This is the `scheduled_time` *input* from the form, not a computed
/// `next_run`: it carries no date and cannot identify a live task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScheduledTime {
    hour: u8,
    minute: u8,
}

impl ScheduledTime {
    /// Parses an `HH:MM` (or `H:MM`) wall-clock time.
    ///
    /// The Python parse route accepts `^\d{1,2}:\d{2}$` and
    /// `compute_next_run` additionally rejects out-of-range hours and
    /// minutes. Both checks happen here, so only a validated value exists.
    ///
    /// # Errors
    ///
    /// Returns [`MalformedTime`] when the value is not exactly two numeric
    /// components in range, including empty, extra-colon and non-ASCII cases.
    pub fn parse(raw: &str) -> Result<Self, MalformedTime> {
        let trimmed = raw.trim();
        let (hour, minute) = trimmed.split_once(':').ok_or(MalformedTime)?;
        if minute.is_empty() || minute.len() != 2 || minute.contains(':') {
            return Err(MalformedTime);
        }
        if hour.is_empty() || hour.len() > 2 || !hour.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MalformedTime);
        }
        if !minute.bytes().all(|b| b.is_ascii_digit()) {
            return Err(MalformedTime);
        }
        let hour = hour.parse::<u8>().map_err(|_| MalformedTime)?;
        let minute = minute.parse::<u8>().map_err(|_| MalformedTime)?;
        if hour > 23 || minute > 59 {
            return Err(MalformedTime);
        }
        Ok(Self { hour, minute })
    }

    /// The hour component, in `0..=23`.
    #[must_use]
    pub const fn hour(self) -> u8 {
        self.hour
    }

    /// The minute component, in `0..=59`.
    #[must_use]
    pub const fn minute(self) -> u8 {
        self.minute
    }
}

impl Display for ScheduledTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02}:{:02}", self.hour, self.minute)
    }
}

/// The error for a wall-clock time that is not valid data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MalformedTime;

impl Display for MalformedTime {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("malformed scheduled time")
    }
}

impl std::error::Error for MalformedTime {}

/// The data-level decision for a submitted `scheduled_time`.
///
/// There is deliberately no "internal error" arm: malformed input is a
/// client-data refusal (400), never a server failure (500).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeDecision {
    /// The value was valid and has been parsed into [`ScheduledTime`].
    Accepted(ScheduledTime),
    /// The value was malformed and must be refused as data.
    Refused,
}

impl TimeDecision {
    /// Validates a submitted value without ever panicking.
    #[must_use]
    pub fn from_input(raw: &str) -> Self {
        match ScheduledTime::parse(raw) {
            Ok(time) => Self::Accepted(time),
            Err(_) => Self::Refused,
        }
    }

    /// The equivalent HTTP status: 200 for accepted data, 400 for refused.
    #[must_use]
    pub const fn status_code(self) -> u16 {
        match self {
            Self::Accepted(_) => 200,
            Self::Refused => 400,
        }
    }
}

/// A validated task draft: the user reviews and saves it before it goes live.
///
/// There is intentionally **no id, no `next_run`, no status and no owner** here.
/// A draft cannot be dispatched, addressed by a webhook or shown as a running
/// task, because none of those fields exist on this type and this module never
/// constructs a live task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskDraft {
    /// The kind of task to create when the user confirms the draft.
    pub task_type: DraftTaskType,
    /// A short title, when the model supplied one.
    pub name: Option<String>,
    /// The actionable instruction the task will run.
    pub prompt: String,
    /// The schedule family, defaulting to daily.
    pub schedule: ScheduleKind,
    /// The validated wall-clock time, when one was stated.
    pub scheduled_time: Option<ScheduledTime>,
    /// Weekday (`0..=6`) or day-of-month (`1..=31`), when stated.
    pub scheduled_day: Option<u8>,
    /// The one-off date, when the schedule is `once`.
    pub scheduled_date: Option<String>,
    /// The expression, when the schedule is `cron`.
    pub cron_expression: Option<String>,
    /// Where to deliver the result, defaulting to the session.
    pub output_target: OutputTarget,
}

impl TaskDraft {
    /// The parse route always emits a schedule-triggered draft.
    #[must_use]
    pub const fn trigger_type(&self) -> &'static str {
        "schedule"
    }
}

/// The raw model answer fed to the pure whitelist.
///
/// The caller fills this from the model's JSON; the pure layer then applies the
/// same whitelist and defaults as `routes/task/task_routes.py:1153-1176`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DraftFields {
    /// The user's free-form description; empty means "nothing to parse".
    pub description: String,
    /// Raw `task_type` from the model.
    pub task_type: Option<String>,
    /// Raw `name` from the model.
    pub name: Option<String>,
    /// Raw `prompt` from the model.
    pub prompt: Option<String>,
    /// Raw `schedule` from the model.
    pub schedule: Option<String>,
    /// Raw `scheduled_time` from the model.
    pub scheduled_time: Option<String>,
    /// Raw `scheduled_day` from the model.
    pub scheduled_day: Option<i64>,
    /// Raw `scheduled_date` from the model.
    pub scheduled_date: Option<String>,
    /// Raw `cron_expression` from the model.
    pub cron_expression: Option<String>,
    /// Raw `output_target` from the model.
    pub output_target: Option<String>,
}

/// What the parse route can return. A draft is the only success payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftParse {
    /// A draft for the UI to pre-fill; the user must still save it.
    Produced(TaskDraft),
    /// The request carried no description at all.
    NothingToParse,
    /// The model answer yielded no actionable instruction.
    NoInstruction,
}

impl DraftParse {
    /// The draft, if one was produced.
    #[must_use]
    pub fn as_draft(&self) -> Option<&TaskDraft> {
        match self {
            Self::Produced(draft) => Some(draft),
            _ => None,
        }
    }
}

fn non_empty_trimmed(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Applies the parse route's whitelist and defaults to a raw model answer.
///
/// This never writes to storage and never computes a `next_run`: the only
/// success value is a [`TaskDraft`].
#[must_use]
pub fn parse_draft(fields: &DraftFields) -> DraftParse {
    if fields.description.trim().is_empty() {
        return DraftParse::NothingToParse;
    }
    let Some(prompt) = non_empty_trimmed(fields.prompt.as_deref()) else {
        return DraftParse::NoInstruction;
    };
    let scheduled_day = fields
        .scheduled_day
        .and_then(|day| u8::try_from(day).ok())
        .filter(|&day| day <= 31);
    DraftParse::Produced(TaskDraft {
        task_type: DraftTaskType::parse(fields.task_type.as_deref()),
        name: non_empty_trimmed(fields.name.as_deref()),
        prompt,
        schedule: ScheduleKind::parse(fields.schedule.as_deref()),
        scheduled_time: fields
            .scheduled_time
            .as_deref()
            .and_then(|raw| ScheduledTime::parse(raw).ok()),
        scheduled_day,
        scheduled_date: non_empty_trimmed(fields.scheduled_date.as_deref()),
        cron_expression: non_empty_trimmed(fields.cron_expression.as_deref()),
        output_target: OutputTarget::parse(fields.output_target.as_deref()),
    })
}

// ─── T1425 — webhook token mismatch is indistinguishable from 404 ──────────

/// A webhook credential whose `Debug` never prints the secret.
#[derive(Clone, PartialEq, Eq)]
pub struct WebhookToken(String);

impl WebhookToken {
    /// Wraps a token supplied by the task-owning caller.
    #[must_use]
    pub fn new(token: impl Into<String>) -> Self {
        Self(token.into())
    }

    /// Constant-time comparison against a presented path token.
    ///
    /// The loop runs over the *stored* token's length, which is fixed for a
    /// given task, and never short-circuits on a differing byte; the submitted
    /// length is folded into the same accumulator. An empty stored token never
    /// matches, so a missing credential fails closed.
    #[must_use]
    pub fn matches(&self, presented: &str) -> bool {
        if self.0.is_empty() {
            return false;
        }
        let stored = self.0.as_bytes();
        let given = presented.as_bytes();
        let mut diff = stored.len() ^ given.len();
        for (index, &byte) in stored.iter().enumerate() {
            let other = given.get(index).copied().unwrap_or(0);
            diff |= usize::from(byte ^ other);
        }
        diff == 0
    }
}

impl Debug for WebhookToken {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str("WebhookToken([redacted])")
    }
}

/// Whether the task row is reachable by a webhook at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookTaskStatus {
    /// Active and triggerable.
    Active,
    /// Paused; indistinguishable from absent to an unauthenticated caller.
    Paused,
}

/// Whether a task run is already occupying the trigger path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookRunState {
    /// No run in flight.
    Idle,
    /// Already running; a second trigger conflicts.
    Running,
}

/// Whether a task's action needs an administrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredPrivilege {
    /// Any owner may trigger the action.
    Normal,
    /// The action is admin-only.
    Admin,
}

/// The privileges of the task's owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerPrivilege {
    /// The owner is an administrator.
    Admin,
    /// The owner is not an administrator.
    Normal,
}

/// The row fields the webhook decision reads, supplied by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookCandidate {
    /// The token stored on the task row.
    pub token: WebhookToken,
    /// The row's status.
    pub status: WebhookTaskStatus,
    /// Whether the action is admin-only.
    pub privilege: RequiredPrivilege,
    /// The owner's privilege level.
    pub owner: OwnerPrivilege,
    /// The action name, included in the 403 detail.
    pub action: String,
    /// Whether a run is already in flight.
    pub run_state: WebhookRunState,
}

/// The outcome of a webhook trigger attempt.
///
/// There is deliberately no 401 variant: the endpoint is unauthenticated and
/// the path token is the whole credential. A wrong token gets the same answer
/// as a missing or paused task so the endpoint cannot be used to enumerate
/// task ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebhookDecision {
    /// 404: no active task matched both the id and the token.
    NotFound,
    /// 403: the token matched, but the action needs admin privileges.
    Forbidden {
        /// The admin-only action that must be paused by the caller.
        action: String,
    },
    /// 409: the token matched, but the task is already running.
    Conflict,
    /// 200: the task may be started.
    Triggered,
}

impl WebhookDecision {
    /// The equivalent HTTP status, for the web layer to map.
    #[must_use]
    pub fn status_code(&self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::Forbidden { .. } => 403,
            Self::Conflict => 409,
            Self::Triggered => 200,
        }
    }
}

/// Decides whether a webhook may trigger a task.
///
/// `candidate` is the row found by id; `None` means no such row. Token and
/// status are both checked before any other gate, and both failures collapse
/// to [`WebhookDecision::NotFound`].
#[must_use]
pub fn webhook_decision(
    candidate: Option<&WebhookCandidate>,
    presented_token: &str,
) -> WebhookDecision {
    let Some(candidate) = candidate else {
        return WebhookDecision::NotFound;
    };
    // Evaluate both checks: the token comparison must not be skipped based on
    // a status difference, and neither result leaks which check failed.
    let status_ok = candidate.status == WebhookTaskStatus::Active;
    let token_ok = candidate.token.matches(presented_token);
    if !(status_ok && token_ok) {
        return WebhookDecision::NotFound;
    }
    if let (RequiredPrivilege::Admin, OwnerPrivilege::Normal) =
        (candidate.privilege, candidate.owner)
    {
        return WebhookDecision::Forbidden {
            action: candidate.action.clone(),
        };
    }
    if candidate.run_state == WebhookRunState::Running {
        return WebhookDecision::Conflict;
    }
    WebhookDecision::Triggered
}

// ─── T1424 — restart checkpoint ─────────────────────────────────────────────

/// Whether a pending run predates the current scheduler process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDue {
    /// At or before the checkpoint: left over from the previous process.
    Skip,
    /// Strictly after the checkpoint: new work, safe to dispatch.
    Fire,
}

/// A restart boundary expressed in injected task time.
///
/// The Python scheduler aborts stale `running`/`queued` rows and pushes overdue
/// `next_run` values forward on startup (`task_scheduler.py:456-508`). This is
/// the pure form of that rule: runs at or before the checkpoint are dropped,
/// so the first scan after a restart cannot double-fire an old run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RestartCheckpoint {
    at: TaskInstant,
}

impl RestartCheckpoint {
    /// Builds a checkpoint at the supplied instant; no clock is read.
    #[must_use]
    pub const fn new(at: TaskInstant) -> Self {
        Self { at }
    }

    /// The instant this checkpoint was taken.
    #[must_use]
    pub const fn at(self) -> TaskInstant {
        self.at
    }

    /// Classifies one pending run.
    ///
    /// The boundary is inclusive: a run exactly at the checkpoint is skipped.
    #[must_use]
    pub fn classify(self, candidate: TaskInstant) -> RestartDue {
        let secs = candidate.epoch_secs();
        if secs <= self.at.epoch_secs() {
            RestartDue::Skip
        } else {
            RestartDue::Fire
        }
    }

    /// Splits pending runs into stale (skipped) and fresh (fireable) ones,
    /// preserving the caller's order within each list.
    #[must_use]
    pub fn partition(self, candidates: &[TaskInstant]) -> (Vec<TaskInstant>, Vec<TaskInstant>) {
        candidates
            .iter()
            .copied()
            .partition(|candidate| self.classify(*candidate) == RestartDue::Skip)
    }
}

// ─── T1420 — mark followed up only after success ────────────────────────────

/// What happened when the monitor tried to re-invoke the agent for a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpAttempt {
    /// The agent run completed and its result was persisted.
    Succeeded,
    /// The session was deleted; there is nothing to continue, so stop trying.
    SessionGone,
    /// The session manager was not ready yet.
    ManagerNotReady,
    /// A live turn owns the session; defer to the next tick.
    SessionBusy,
    /// The agent run raised; the monitor's outer handler logged it.
    Failed,
}

/// What the monitor should persist for a finished job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowUpDecision {
    /// Flip `followed_up` to true; the job needs no further ticks.
    MarkFollowedUp,
    /// Leave `followed_up` false so the next tick retries.
    Retry,
}

impl FollowUpAttempt {
    /// Maps an attempt to the monitor's persistence decision.
    #[must_use]
    pub const fn decision(self) -> FollowUpDecision {
        match self {
            Self::Succeeded | Self::SessionGone => FollowUpDecision::MarkFollowedUp,
            Self::ManagerNotReady | Self::SessionBusy | Self::Failed => FollowUpDecision::Retry,
        }
    }

    /// The success proof needed to mark the job, when the attempt earned it.
    ///
    /// A failed, deferred or not-yet-ready attempt cannot produce this value,
    /// so the typestate below cannot be marked without a real success.
    #[must_use]
    pub const fn success_proof(self) -> Option<FollowUpSucceeded> {
        match self.decision() {
            FollowUpDecision::MarkFollowedUp => Some(FollowUpSucceeded { _proof: () }),
            FollowUpDecision::Retry => None,
        }
    }
}

/// Proof that a follow-up completed (or had nothing left to do).
///
/// Not [`Clone`] and not [`Copy`]: it is consumed by [`PendingFollowUp::mark`].
#[derive(Debug, PartialEq, Eq)]
pub struct FollowUpSucceeded {
    _proof: (),
}

/// A finished job that is still eligible for a follow-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingFollowUp {
    job_id: String,
}

impl PendingFollowUp {
    /// Starts tracking a finished job.
    #[must_use]
    pub fn new(job_id: impl Into<String>) -> Self {
        Self {
            job_id: job_id.into(),
        }
    }

    /// The job being followed up.
    #[must_use]
    pub fn job_id(&self) -> &str {
        &self.job_id
    }

    /// Keeps the job pending after a failed, deferred or not-ready attempt.
    #[must_use]
    pub fn retry(self) -> Self {
        self
    }

    /// Commits the follow-up marker.
    ///
    /// The success proof is the only way to build this value, so a failed run
    /// cannot silently drop out of the monitor's retry loop.
    #[must_use]
    pub fn mark(self, _proof: FollowUpSucceeded) -> FollowedUp {
        FollowedUp {
            job_id: self.job_id,
        }
    }
}

/// A job whose follow-up was committed and will not be retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedUp {
    job_id: String,
}

impl FollowedUp {
    /// The job that was marked.
    #[must_use]
    pub fn job_id(&self) -> &str {
        &self.job_id
    }
}

// ─── T1427 — one model-backed task at a time ────────────────────────────────

/// Typestate marker: the model slot is free.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Idle;

/// Typestate marker: a model-backed task owns the slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Busy;

/// The single model slot, parameterised by its state.
///
/// Only [`ModelSlot<Idle>`] exposes an admitting constructor; once consumed it
/// becomes [`ModelSlot<Busy>`], whose `admit` can only refuse. The slot is
/// returned to idle by consuming it together with the one issued permit.
#[derive(Debug)]
pub struct ModelSlot<S> {
    state: PhantomData<S>,
}

impl ModelSlot<Idle> {
    /// Creates a free slot. No clock or task registry is involved.
    #[must_use]
    pub const fn idle() -> Self {
        Self { state: PhantomData }
    }

    /// Grants the one permit and moves the slot into the `Busy` state.
    #[must_use]
    pub fn admit(self) -> Admitted {
        Admitted {
            permit: SlotPermit { _proof: () },
            slot: ModelSlot::<Busy> { state: PhantomData },
        }
    }
}

impl ModelSlot<Busy> {
    /// Refuses a second concurrent admission without consuming the slot.
    #[must_use]
    pub const fn admit(&self) -> AdmissionRefused {
        AdmissionRefused
    }

    /// Returns the slot to idle. The permit must be surrendered to do so.
    #[must_use]
    pub fn release(self, _permit: SlotPermit) -> ModelSlot<Idle> {
        ModelSlot::<Idle>::idle()
    }
}

/// The result of admitting a task to the idle slot.
#[derive(Debug)]
pub struct Admitted {
    /// The single proof that a task may start.
    pub permit: SlotPermit,
    /// The slot in its occupied state.
    pub slot: ModelSlot<Busy>,
}

/// Proof that the model slot was granted to one task.
///
/// Not [`Clone`] and not [`Copy`]: a second concurrent run cannot obtain a
/// second permit from the same admission.
#[derive(Debug, PartialEq, Eq)]
pub struct SlotPermit {
    _proof: (),
}

/// The proof returned when a busy slot is asked to admit again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionRefused;

// ─── T1422 — assistant selection and the default-assistant dedupe sweep ─────

/// Request-only owners that must never be seeded a personal assistant.
///
/// Python's `REQUEST_SENTINEL_OWNERS` (`src/owner_identity.py:13`) covers
/// `internal-tool`, `api`, `demo` and `system`. Seeding under one of these
/// previously created duplicate check-in tasks alongside the real user's.
pub const ASSISTANT_SENTINEL_OWNERS: [&str; 4] = ["internal-tool", "api", "demo", "system"];

/// Whether an owner may have an assistant seeded and resolved.
///
/// Mirrors `_get_or_create`'s guard (`routes/assistant_routes.py:98-99`): an
/// empty owner or a request sentinel is refused before any row is read.
#[must_use]
pub fn assistant_owner_allowed(owner: &str) -> bool {
    let owner = owner.trim();
    !owner.is_empty() && !ASSISTANT_SENTINEL_OWNERS.contains(&owner)
}

/// A `CrewMember` row considered by the assistant selection / dedupe sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssistantRow<'a> {
    /// Stable row id.
    pub id: &'a str,
    /// Owner the row belongs to.
    pub owner: &'a str,
    /// The `is_default_assistant` flag.
    pub is_default: bool,
    /// Creation time, sorted lexically like Python's `created_at.asc()`.
    pub created_at: &'a str,
}

/// A check-in task tied to a crew row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckInTask<'a> {
    /// Scheduled task id.
    pub id: &'a str,
    /// Crew row that owns the task.
    pub crew_member_id: &'a str,
}

/// The outcome of resolving one owner's default assistant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssistantSelection<'a> {
    /// A sentinel or empty owner: no assistant may be seeded.
    Refused,
    /// No default row yet; the caller may seed one lazily.
    Seed,
    /// The existing default row's id.
    Existing(&'a str),
}

/// Resolve the per-owner default assistant (`assistant_routes.py:102-119`).
///
/// Only rows flagged `is_default_assistant` count. When more than one exists,
/// the oldest wins — the same row the startup dedupe keeps. Ties are broken by
/// row id so the decision stays deterministic without a database order.
#[must_use]
pub fn select_default_assistant<'a>(
    owner: &str,
    rows: &'a [AssistantRow<'a>],
) -> AssistantSelection<'a> {
    if !assistant_owner_allowed(owner) {
        return AssistantSelection::Refused;
    }
    rows.iter()
        .filter(|row| row.is_default && row.owner == owner)
        .min_by(|left, right| (left.created_at, left.id).cmp(&(right.created_at, right.id)))
        .map_or(AssistantSelection::Seed, |row| {
            AssistantSelection::Existing(row.id)
        })
}

/// The plan produced by the startup dedupe sweep (`task_scheduler.py:510-547`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantDedupePlan<'a> {
    /// Oldest default row kept for each duplicated owner.
    pub keepers: Vec<&'a str>,
    /// Later default rows to demote and delete for each duplicated owner.
    pub dropped: Vec<&'a str>,
    /// Check-in tasks tied to dropped rows, which are duplicates of the keeper's.
    pub orphaned_tasks: Vec<&'a str>,
}

/// Plan the defense-in-depth default-assistant dedupe sweep.
///
/// For every owner with more than one `is_default_assistant` row, keep the
/// oldest, drop the rest and delete their orphaned check-in tasks. Owners with
/// zero or one default row are untouched, as are non-default rows. Output is
/// ordered by owner, then creation time, then row id, so a replay is stable.
#[must_use]
pub fn dedupe_default_assistants<'a>(
    rows: &'a [AssistantRow<'a>],
    tasks: &'a [CheckInTask<'a>],
) -> AssistantDedupePlan<'a> {
    let mut by_owner: BTreeMap<&str, Vec<&AssistantRow<'a>>> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.is_default) {
        by_owner.entry(row.owner).or_default().push(row);
    }

    let mut keepers = Vec::new();
    let mut dropped = Vec::new();
    for group in by_owner.into_values() {
        if group.len() <= 1 {
            continue;
        }
        let mut ordered = group;
        ordered
            .sort_by(|left, right| (left.created_at, left.id).cmp(&(right.created_at, right.id)));
        let Some((keeper, losers)) = ordered.split_first() else {
            continue;
        };
        keepers.push(keeper.id);
        dropped.extend(losers.iter().map(|row| row.id));
    }

    let dropped_ids: BTreeSet<&str> = dropped.iter().copied().collect();
    let orphaned_tasks = tasks
        .iter()
        .filter(|task| dropped_ids.contains(task.crew_member_id))
        .map(|task| task.id)
        .collect();

    AssistantDedupePlan {
        keepers,
        dropped,
        orphaned_tasks,
    }
}
