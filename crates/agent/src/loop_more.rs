//! The remaining Phase 4 decisions: ordered turn phases, per-route state,
//! detached runs, the four chat route contracts, disconnect teardown and the
//! stream/fallback wire gates.
//!
//! Ported from `src/agent_loop.py` (the security assembly at `:3466`, the
//! per-candidate request state at `:4276`, the round loop and finalize block),
//! `src/agent_runs.py` (bounded replay, live subscribers and identity-checked
//! Stop) and `routes/chat_routes.py:2613-2668` (stream, resume, stop, status).
//!
//! **Nothing here calls a model, reads a clock, opens a socket, queries a
//! database or spawns a task.** Every external fact arrives as a value and
//! every function returns a decision for the caller to apply. In particular:
//!
//! * [`plan_loop`] takes the security assembly as a separate first argument,
//!   so a plan cannot be built that classifies or selects before it exists;
//! * [`resolve_route_state`] composes [`SpeculationSet`] instead of copying its
//!   buffers, and only the winner's deferred rewrite is ever claimed;
//! * [`RunRegistry::resume`] and [`RunRegistry::stop`] refuse a request with no
//!   explicit run id — the newest run is never an implicit default;
//! * [`plan_teardown`] cancels pending tools only for an attached/compare
//!   client disconnect or a server stop; a detached SSE drop removes just the
//!   subscriber.

#![deny(missing_docs)]

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    num::NonZeroU32,
};

use odysseus_domain::events::{
    CommentEvent, ErrorEvent, FallbackEvent, JsonObject, MetricsEvent, StreamEvent, ToolOutputEvent,
};

use crate::{
    loop_helpers::RequestClassification,
    speculative::{AppliedCompaction, SpeculationSet},
};

// ---------------------------------------------------------------------------
// T0513 — ordered turn phases
// ---------------------------------------------------------------------------

/// Whether untrusted text entered the turn before tools were selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrustedContext {
    /// Nothing untrusted has been observed.
    Absent,
    /// Tool output, a web page or an attachment was seen.
    Present,
}

/// How the caller is authenticated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// The owner's own credential.
    Direct,
    /// A delegated credential minted by an admin.
    Delegated,
}

/// Whether effectful calls still need their own exact approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalGate {
    /// Every effectful call needs a seal.
    Intact,
    /// The caller explicitly allowed the remaining calls.
    Bypassed,
}

/// The context assembled before any other phase reads the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityAssembly {
    /// Untrusted context observed so far.
    pub untrusted: UntrustedContext,
    /// The credential kind driving blocked tools.
    pub credential: CredentialKind,
    /// The state of the approval gate.
    pub gate: ApprovalGate,
}

impl SecurityAssembly {
    /// Collapse the Python's three booleans into typed state.
    #[must_use]
    pub const fn new(untrusted: bool, delegated: bool, gate_bypassed: bool) -> Self {
        Self {
            untrusted: if untrusted {
                UntrustedContext::Present
            } else {
                UntrustedContext::Absent
            },
            credential: if delegated {
                CredentialKind::Delegated
            } else {
                CredentialKind::Direct
            },
            gate: if gate_bypassed {
                ApprovalGate::Bypassed
            } else {
                ApprovalGate::Intact
            },
        }
    }
}

/// The tool-selection phase's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolSelection {
    /// The low-signal path: no tool schemas are sent.
    DirectReply,
    /// The retrieved tool names for this turn.
    WithTools(BTreeSet<String>),
}

impl ToolSelection {
    /// The selected names, if any.
    #[must_use]
    pub fn names(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::DirectReply => None,
            Self::WithTools(names) => Some(names),
        }
    }
}

/// Which candidate's request state is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteChoice {
    /// The requested model answered.
    Primary,
    /// A later candidate answered.
    Fallback(usize),
}

/// The sealed-approval replay decision taken before round 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealReplay {
    /// No seal was supplied.
    NoSeal,
    /// The seal matched byte for byte.
    Replay {
        /// The sealed tool name.
        tool: String,
        /// The sealed arguments.
        content: String,
    },
    /// The seal was mutated, already claimed or bound to another action.
    Refused,
}

/// The decisions the later phases consume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopInputs<'a> {
    /// The classifier's typed result.
    pub classification: &'a RequestClassification,
    /// The tool-selection result.
    pub selection: &'a ToolSelection,
    /// The answering route.
    pub route: RouteChoice,
    /// The approval replay result.
    pub replay: SealReplay,
    /// How many model rounds may run.
    pub rounds: NonZeroU32,
}

/// One phase of a turn, carrying the decision it made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopPhase {
    /// Security was assembled first.
    SecurityAssembly(SecurityAssembly),
    /// The turn was classified.
    Classify(RequestClassification),
    /// Tools were selected, or the direct path was taken.
    SelectTools(ToolSelection),
    /// The winning candidate's request state became active.
    RouteState(RouteChoice),
    /// The seal was replayed, refused or absent.
    ApprovalReplay(SealReplay),
    /// A numbered model round.
    Round(u32),
    /// Metrics and `[DONE]` were emitted.
    Finalize,
}

impl LoopPhase {
    /// The fixed position of this phase; every round shares one position.
    #[must_use]
    pub const fn rank(&self) -> u8 {
        match self {
            Self::SecurityAssembly(_) => 0,
            Self::Classify(_) => 1,
            Self::SelectTools(_) => 2,
            Self::RouteState(_) => 3,
            Self::ApprovalReplay(_) => 4,
            Self::Round(_) => 5,
            Self::Finalize => 6,
        }
    }
}

/// The ordered phases of one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopPlan {
    /// The phases in execution order.
    pub phases: Vec<LoopPhase>,
}

impl LoopPlan {
    /// Every broken invariant of a hand-built plan, in check order.
    ///
    /// The check is deliberately stricter than "ranks ascend": security must
    /// be the *first* phase, each unique phase must occur exactly once, rounds
    /// start at 1 with no gaps, and finalize must be last. A stub that drops
    /// the security phase or moves a later phase ahead of it is caught here.
    #[must_use]
    pub fn violations(&self) -> Vec<&'static str> {
        let mut found = Vec::new();
        if !matches!(self.phases.first(), Some(LoopPhase::SecurityAssembly(_))) {
            found.push("security assembly must be the first phase");
        }
        if self
            .phases
            .windows(2)
            .any(|pair| pair[0].rank() > pair[1].rank())
        {
            found.push("phase ranks must not decrease");
        }
        for rank in [0_u8, 1, 2, 3, 4, 6] {
            if self
                .phases
                .iter()
                .filter(|phase| phase.rank() == rank)
                .count()
                != 1
            {
                found.push("each non-round phase must appear exactly once");
                break;
            }
        }
        let rounds: Vec<u32> = self
            .phases
            .iter()
            .filter_map(|phase| match phase {
                LoopPhase::Round(number) => Some(*number),
                _ => None,
            })
            .collect();
        if !rounds
            .iter()
            .copied()
            .eq(1..=u32::try_from(rounds.len()).unwrap_or(u32::MAX))
        {
            found.push("rounds must be sequential from 1");
        }
        if !matches!(self.phases.last(), Some(LoopPhase::Finalize)) {
            found.push("finalize must be the last phase");
        }
        found
    }

    /// Whether the plan obeys every ordering invariant.
    #[must_use]
    pub fn is_ordered(&self) -> bool {
        self.violations().is_empty()
    }
}

/// Build the ordered phase plan.
///
/// Security assembly is not optional and cannot be supplied after the other
/// inputs: the required first argument is what makes the order structural.
#[must_use]
pub fn plan_loop(security: SecurityAssembly, inputs: &LoopInputs<'_>) -> LoopPlan {
    let mut phases = Vec::with_capacity(6 + usize::try_from(inputs.rounds.get()).unwrap_or(0));
    phases.push(LoopPhase::SecurityAssembly(security));
    phases.push(LoopPhase::Classify(inputs.classification.clone()));
    phases.push(LoopPhase::SelectTools(inputs.selection.clone()));
    phases.push(LoopPhase::RouteState(inputs.route));
    phases.push(LoopPhase::ApprovalReplay(inputs.replay.clone()));
    phases.extend((1..=inputs.rounds.get()).map(LoopPhase::Round));
    phases.push(LoopPhase::Finalize);
    LoopPlan { phases }
}

// ---------------------------------------------------------------------------
// T0515 — exactly one route's speculative state survives
// ---------------------------------------------------------------------------

/// The answering candidate's request state, claimed once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteState {
    /// The stable candidate index that answered.
    pub winner: usize,
    /// That candidate's own message buffer, cloned before the set is cleared.
    pub messages: Vec<serde_json::Value>,
    /// Whether that candidate compacted its source history.
    pub was_compacted: bool,
    /// The deferred history rewrite, claimed only for the winner.
    pub compaction: Option<AppliedCompaction>,
}

/// Discard every loser and claim only the winner's rewrite.
///
/// `SpeculationSet` already gives each candidate its own buffer; this function
/// composes that guarantee and clones the winner's messages *before* clearing
/// the set, so a losing candidate's teardown cannot alter the answer. All
/// slots are cleared afterwards, making the decision one-shot.
#[must_use]
pub fn resolve_route_state(set: &mut SpeculationSet, winner: usize) -> Option<RouteState> {
    let candidate = set.candidate(winner)?.clone();
    let compaction = set.commit(winner);
    for index in (0..set.len()).rev() {
        set.discard(index);
    }
    Some(RouteState {
        winner,
        messages: candidate.messages,
        was_compacted: candidate.was_compacted,
        compaction,
    })
}

// ---------------------------------------------------------------------------
// T0520 — detached runs: identity, bounded replay, live subscription
// ---------------------------------------------------------------------------

/// The header carrying a run's identity on stream and resume responses.
pub const RUN_ID_HEADER: &str = "X-Odysseus-Run-Id";

/// Hard ceiling on retained SSE frames per run.
///
/// Python's replay list grows without bound; a model that streams all night
/// would keep every frame forever. The port drops the oldest frames instead
/// and reports the count it dropped.
pub const MAX_REPLAY_EVENTS: usize = 1024;

/// Longest accepted run-id header value.
pub const MAX_RUN_ID_BYTES: usize = 128;

/// Opaque identity of one detached run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(String);

impl RunId {
    /// Accept a non-empty, untrimmed, bounded caller-supplied id.
    ///
    /// Empty and whitespace-only values are not identities, and an unbounded
    /// header cannot become an unbounded registry key.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        (!trimmed.is_empty() && trimmed.len() <= MAX_RUN_ID_BYTES && trimmed == raw)
            .then(|| Self(raw.to_owned()))
    }

    /// The supplied id.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle of a detached run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunStatus {
    /// Still producing events.
    Running,
    /// Ended normally.
    Done,
    /// Ended with an error.
    Error,
    /// Cancelled by Stop or replacement.
    Stopped,
}

impl RunStatus {
    /// Whether no further frames may be published.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Whether a subscription follows the log live after replaying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionKind {
    /// The run ended: replay the retained log and close.
    ReplayOnly,
    /// Replay the log, then follow live frames to the end sentinel.
    ReplayAndLive,
}

/// Stable sequence numbers over a bounded replay window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayBuffer {
    events: VecDeque<String>,
    next_seq: u64,
    dropped: u64,
}

impl ReplayBuffer {
    /// Append one frame, returning its permanent sequence number.
    pub fn push(&mut self, event: String) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        if self.events.len() >= MAX_REPLAY_EVENTS {
            self.events.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.events.push_back(event);
        seq
    }

    /// Every retained frame, oldest first.
    #[must_use]
    pub fn replay(&self) -> Vec<String> {
        self.events.iter().cloned().collect()
    }

    /// Retained frames with a sequence number at least `after`.
    #[must_use]
    pub fn replay_after(&self, after: u64) -> Vec<String> {
        let len = u64::try_from(self.events.len()).unwrap_or(u64::MAX);
        let base = self.next_seq.saturating_sub(len);
        self.events
            .iter()
            .enumerate()
            .filter_map(|(offset, event)| {
                let seq = base.saturating_add(u64::try_from(offset).unwrap_or(u64::MAX));
                (seq >= after).then(|| event.clone())
            })
            .collect()
    }

    /// Number of retained frames.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether no frames are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Number of frames dropped by the cap.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Sequence number of the next frame.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// Sequence number of the oldest retained frame, if any.
    #[must_use]
    pub fn oldest_seq(&self) -> Option<u64> {
        let len = u64::try_from(self.events.len()).unwrap_or(u64::MAX);
        (len > 0).then(|| self.next_seq.saturating_sub(len))
    }
}

/// What a subscriber receives when it joins a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subscription {
    /// The identity stamped on the response headers.
    pub run_id: RunId,
    /// Retained frames, replayed from the beginning before any live frame.
    pub replay: Vec<String>,
    /// Whether the response stays open for live frames.
    pub kind: SubscriptionKind,
    /// Sequence number just past the replayed window.
    pub next_seq: u64,
}

impl Subscription {
    /// Whether this subscription remains live.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self.kind, SubscriptionKind::ReplayAndLive)
    }
}

/// One detached run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedRun {
    /// The stable identity carried by the run-id header.
    pub run_id: RunId,
    /// Current lifecycle state.
    pub status: RunStatus,
    replay: ReplayBuffer,
    subscribers: usize,
}

impl DetachedRun {
    /// Start a running run with this identity.
    #[must_use]
    pub const fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            status: RunStatus::Running,
            replay: ReplayBuffer {
                events: VecDeque::new(),
                next_seq: 0,
                dropped: 0,
            },
            subscribers: 0,
        }
    }

    /// Append one frame to the replay log.
    pub fn publish(&mut self, event: String) -> u64 {
        self.replay.push(event)
    }

    /// Move to a terminal state.
    pub fn finish(&mut self, status: RunStatus) {
        self.status = status;
    }

    /// Plan a replay-then-live subscription.
    #[must_use]
    pub fn subscribe(&self) -> Subscription {
        Subscription {
            run_id: self.run_id.clone(),
            replay: self.replay.replay(),
            kind: if self.status.is_terminal() {
                SubscriptionKind::ReplayOnly
            } else {
                SubscriptionKind::ReplayAndLive
            },
            next_seq: self.replay.next_seq(),
        }
    }

    /// Register one live subscriber.
    pub fn add_subscriber(&mut self) {
        self.subscribers = self.subscribers.saturating_add(1);
    }

    /// Drop one live subscriber without underflow.
    pub fn drop_subscriber(&mut self) {
        self.subscribers = self.subscribers.saturating_sub(1);
    }

    /// Number of live subscribers.
    #[must_use]
    pub const fn subscriber_count(&self) -> usize {
        self.subscribers
    }

    /// The bounded replay log.
    #[must_use]
    pub const fn replay(&self) -> &ReplayBuffer {
        &self.replay
    }
}

/// Why a route decision was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunError {
    /// Resume/stop arrived without an explicit run-id header.
    MissingRunId,
    /// No run is registered for this session.
    NoRun,
    /// The supplied id names a different run.
    WrongRun,
    /// The named run has already ended.
    NotRunning,
}

impl fmt::Display for RunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingRunId => "missing X-Odysseus-Run-Id",
            Self::NoRun => "no run for this session",
            Self::WrongRun => "the run id names a different run",
            Self::NotRunning => "the run is no longer active",
        };
        f.write_str(message)
    }
}

impl std::error::Error for RunError {}

/// What starting a run displaced, if anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOutcome {
    /// The new run's identity.
    pub run_id: RunId,
    /// The identity of a run this one replaced.
    pub replaced: Option<RunId>,
}

/// Whether a Stop found a live run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The live run was cancelled.
    Cancelled,
    /// The named run had already ended.
    AlreadyStopped,
}

/// What `/status` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStatus {
    /// A run is still producing frames.
    Streaming,
    /// A run exists but has ended.
    Terminal,
    /// No run exists for this session.
    Absent,
}

/// In-memory registry of detached runs, keyed by session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunRegistry {
    runs: BTreeMap<String, DetachedRun>,
}

impl RunRegistry {
    /// Start a run, stopping and detaching any previous run for the session.
    pub fn start(&mut self, session: &str, run_id: RunId) -> StartOutcome {
        let replaced = self.runs.get_mut(session).map(|previous| {
            if !previous.status.is_terminal() {
                previous.finish(RunStatus::Stopped);
            }
            previous.subscribers = 0;
            previous.run_id.clone()
        });
        self.runs
            .insert(session.to_owned(), DetachedRun::new(run_id.clone()));
        StartOutcome { run_id, replaced }
    }

    /// Publish a frame to a registered run.
    pub fn publish(&mut self, session: &str, event: String) -> Option<u64> {
        self.runs.get_mut(session).map(|run| run.publish(event))
    }

    /// Terminalise a run if it is still live.
    pub fn finish(&mut self, session: &str, status: RunStatus) -> bool {
        let Some(run) = self.runs.get_mut(session) else {
            return false;
        };
        if run.status.is_terminal() {
            return false;
        }
        run.finish(status);
        true
    }

    /// Subscribe to a run whose identity the caller already holds.
    pub fn subscribe(&mut self, session: &str) -> Option<Subscription> {
        let run = self.runs.get_mut(session)?;
        run.add_subscriber();
        Some(run.subscribe())
    }

    /// Resume a run, requiring an explicit and matching run id.
    ///
    /// # Errors
    ///
    /// [`RunError::MissingRunId`] without a header, [`RunError::NoRun`] for an
    /// unknown session, [`RunError::WrongRun`] for a stale id, and
    /// [`RunError::NotRunning`] once the run ended. There is no newest-run
    /// fallback.
    pub fn resume(
        &mut self,
        session: &str,
        expected: Option<&RunId>,
    ) -> Result<Subscription, RunError> {
        let expected = expected.ok_or(RunError::MissingRunId)?;
        let run = self.runs.get_mut(session).ok_or(RunError::NoRun)?;
        if run.run_id != *expected {
            return Err(RunError::WrongRun);
        }
        if run.status.is_terminal() {
            return Err(RunError::NotRunning);
        }
        run.add_subscriber();
        Ok(run.subscribe())
    }

    /// Stop a run, requiring an explicit and matching run id.
    ///
    /// # Errors
    ///
    /// [`RunError::MissingRunId`], [`RunError::NoRun`] and
    /// [`RunError::WrongRun`] as for [`Self::resume`]. An already-terminal run
    /// is not an error; it yields [`StopOutcome::AlreadyStopped`].
    pub fn stop(
        &mut self,
        session: &str,
        expected: Option<&RunId>,
    ) -> Result<StopOutcome, RunError> {
        let expected = expected.ok_or(RunError::MissingRunId)?;
        let run = self.runs.get_mut(session).ok_or(RunError::NoRun)?;
        if run.run_id != *expected {
            return Err(RunError::WrongRun);
        }
        if run.status.is_terminal() {
            return Ok(StopOutcome::AlreadyStopped);
        }
        run.finish(RunStatus::Stopped);
        Ok(StopOutcome::Cancelled)
    }

    /// The status of a session's run.
    #[must_use]
    pub fn status(&self, session: &str) -> StreamStatus {
        match self.runs.get(session) {
            None => StreamStatus::Absent,
            Some(run) if run.status.is_terminal() => StreamStatus::Terminal,
            Some(_) => StreamStatus::Streaming,
        }
    }

    /// A session's run identity, if registered.
    #[must_use]
    pub fn run_id(&self, session: &str) -> Option<&RunId> {
        self.runs.get(session).map(|run| &run.run_id)
    }

    /// Borrow a registered run.
    #[must_use]
    pub fn run(&self, session: &str) -> Option<&DetachedRun> {
        self.runs.get(session)
    }

    /// Drop one subscriber from a session's run.
    pub fn unsubscribe(&mut self, session: &str) {
        if let Some(run) = self.runs.get_mut(session) {
            run.drop_subscriber();
        }
    }

    /// Remove a run only when `expected` names it exactly.
    pub fn release(&mut self, session: &str, expected: &RunId) -> bool {
        if self
            .runs
            .get(session)
            .is_some_and(|run| run.run_id == *expected)
        {
            self.runs.remove(session);
            return true;
        }
        false
    }

    /// Remove every registered run.
    pub fn clear(&mut self) {
        self.runs.clear();
    }
}

// ---------------------------------------------------------------------------
// T0522 — the four chat route contracts
// ---------------------------------------------------------------------------

/// The send route's path.
pub const CHAT_STREAM_PATH: &str = "/api/chat/stream";
/// The reconnect route's path.
pub const CHAT_RESUME_PATH: &str = "/api/chat/resume/{session_id}";
/// The cancellation route's path.
pub const CHAT_STOP_PATH: &str = "/api/chat/stop/{session_id}";
/// The status route's path.
pub const CHAT_STATUS_PATH: &str = "/api/chat/stream_status/{session_id}";

/// How the caller is streaming the turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamMode {
    /// A single model: a detached run may own the stream.
    Single,
    /// Side-by-side panes: the stream belongs to this connection.
    Compare,
}

/// Whether a stream is detached from its SSE connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachKind {
    /// Disconnecting tears the stream down.
    Attached,
    /// The run drains server-side; SSE only subscribes.
    Detached,
}

/// Decide detachment from the send mode.
#[must_use]
pub const fn detach_kind(mode: StreamMode) -> DetachKind {
    match mode {
        StreamMode::Single => DetachKind::Detached,
        StreamMode::Compare => DetachKind::Attached,
    }
}

/// One of the four chat route requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRouteRequest {
    /// Start a stream for a session.
    Stream {
        /// Session being answered.
        session: String,
        /// Single or compare mode.
        mode: StreamMode,
        /// Identity to stamp on a detached run.
        run_id: RunId,
    },
    /// Reconnect to a detached run.
    Resume {
        /// Session being answered.
        session: String,
        /// The `X-Odysseus-Run-Id` header, if present.
        run_id: Option<RunId>,
    },
    /// Cancel a detached run.
    Stop {
        /// Session being answered.
        session: String,
        /// The `X-Odysseus-Run-Id` header, if present.
        run_id: Option<RunId>,
    },
    /// Ask whether a session is still streaming.
    Status {
        /// Session being answered.
        session: String,
    },
}

/// The decision a chat route made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRouteKind {
    /// Compare mode streams on the current connection.
    Attached,
    /// A new detached run was started and subscribed.
    Detached(Subscription),
    /// An existing run was resumed.
    Resumed(Subscription),
    /// Stop was applied.
    Stopped(StopOutcome),
    /// Status was read.
    Status(StreamStatus),
}

/// A route decision plus the headers the caller must set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRouteOutcome {
    /// The decision itself.
    pub kind: ChatRouteKind,
    /// Response headers, including the run id where required.
    pub headers: Vec<(&'static str, String)>,
}

impl ChatRouteOutcome {
    /// The run-id header value, if this route stamped one.
    #[must_use]
    pub fn run_id_header(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| *name == RUN_ID_HEADER)
            .map(|(_, value)| value.as_str())
    }
}

/// Apply one of the four route contracts to the registry.
///
/// Resume and stop name a run explicitly. A missing or stale id is refused,
/// even when the session has an active run.
///
/// # Errors
///
/// Returns the underlying [`RunError`] for a refused resume, stop or status.
pub fn decide_chat_route(
    registry: &mut RunRegistry,
    request: ChatRouteRequest,
) -> Result<ChatRouteOutcome, RunError> {
    match request {
        ChatRouteRequest::Stream {
            session,
            mode,
            run_id,
        } => match detach_kind(mode) {
            DetachKind::Attached => Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Attached,
                headers: Vec::new(),
            }),
            DetachKind::Detached => {
                registry.start(&session, run_id.clone());
                let subscription = registry.subscribe(&session).ok_or(RunError::NoRun)?;
                Ok(ChatRouteOutcome {
                    kind: ChatRouteKind::Detached(subscription),
                    headers: vec![(RUN_ID_HEADER, run_id.as_str().to_owned())],
                })
            }
        },
        ChatRouteRequest::Resume { session, run_id } => {
            let subscription = registry.resume(&session, run_id.as_ref())?;
            let header = subscription.run_id.as_str().to_owned();
            Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Resumed(subscription),
                headers: vec![(RUN_ID_HEADER, header)],
            })
        }
        ChatRouteRequest::Stop { session, run_id } => {
            let outcome = registry.stop(&session, run_id.as_ref())?;
            Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Stopped(outcome),
                headers: Vec::new(),
            })
        }
        ChatRouteRequest::Status { session } => {
            let status = registry.status(&session);
            if status == StreamStatus::Streaming {
                Ok(ChatRouteOutcome {
                    kind: ChatRouteKind::Status(status),
                    headers: Vec::new(),
                })
            } else {
                Err(RunError::NoRun)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// T0523 — tool cancellation on disconnect
// ---------------------------------------------------------------------------

/// How this stream relates to its SSE connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attachment {
    /// A single-model stream that owns its tools.
    Attached,
    /// Compare panes: short-lived, single-shot, tools owned by the pane.
    Compare,
    /// A detached run; the SSE connection is only a subscriber.
    Detached,
}

/// Map a send mode to its teardown attachment.
#[must_use]
pub const fn attachment(mode: StreamMode) -> Attachment {
    match mode {
        StreamMode::Single => Attachment::Detached,
        StreamMode::Compare => Attachment::Compare,
    }
}

/// Why the stream is being torn down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectSignal {
    /// The SSE consumer went away (Python's `GeneratorExit`).
    ClientGone,
    /// The server cancelled the run (Stop or replacement).
    ServerStop,
    /// The generator completed normally.
    Completed,
}

/// Whether a tool execution can still be cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// Still running; it may own a subprocess.
    Pending,
    /// Already finished.
    Finished,
}

/// One tool owned by the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolHandle {
    /// Stable identity of the execution.
    pub id: String,
    /// Whether cancellation is still meaningful.
    pub state: ToolState,
}

/// One ordered teardown action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownStep {
    /// Cancel this pending tool execution.
    CancelTool(String),
    /// Persist the partial answer.
    SavePartial,
    /// Remove one live subscriber.
    DropSubscriber,
    /// Terminalise the run.
    FinishRun,
    /// Clear the run identity so a later Stop cannot address it.
    ReleaseRunId,
}

/// The ordered teardown plan for a disconnect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeardownPlan {
    /// Actions in execution order.
    pub steps: Vec<TeardownStep>,
    /// The signal that produced the plan.
    pub signal: DisconnectSignal,
}

impl TeardownPlan {
    /// Tool ids this plan cancels, in input order.
    #[must_use]
    pub fn cancelled_tools(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter_map(|step| match step {
                TeardownStep::CancelTool(id) => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Whether the plan releases the run identity.
    #[must_use]
    pub fn releases_identity(&self) -> bool {
        self.steps
            .iter()
            .any(|step| matches!(step, TeardownStep::ReleaseRunId))
    }
}

/// Decide what a disconnect tears down.
///
/// An attached or compare stream owns its tool tasks: a client disconnect
/// cancels every pending tool and saves the partial answer. A detached stream
/// only owns a subscriber, so dropping it must leave the run and its tools
/// alone. A server stop cancels tools for either kind.
#[must_use]
pub fn plan_teardown(
    signal: DisconnectSignal,
    attachment: Attachment,
    tools: &[ToolHandle],
) -> TeardownPlan {
    let client_owns_tools = matches!(attachment, Attachment::Attached | Attachment::Compare);
    let cancel_tools = match signal {
        DisconnectSignal::ClientGone => client_owns_tools,
        DisconnectSignal::ServerStop => true,
        DisconnectSignal::Completed => false,
    };
    let mut steps = Vec::new();
    if cancel_tools {
        steps.extend(
            tools
                .iter()
                .filter(|tool| tool.state == ToolState::Pending)
                .map(|tool| TeardownStep::CancelTool(tool.id.clone())),
        );
        steps.push(TeardownStep::SavePartial);
    }
    if signal != DisconnectSignal::Completed {
        steps.push(TeardownStep::DropSubscriber);
    }
    if signal == DisconnectSignal::ServerStop
        || (signal == DisconnectSignal::ClientGone && client_owns_tools)
    {
        steps.push(TeardownStep::FinishRun);
        steps.push(TeardownStep::ReleaseRunId);
    }
    TeardownPlan { steps, signal }
}

/// Apply a teardown's registry actions, identity first.
///
/// Returns whether the identity was actually released. A stale drain task can
/// never unsubscribe or finish a newer run registered for the same session.
pub fn apply_teardown(
    registry: &mut RunRegistry,
    session: &str,
    expected: &RunId,
    plan: &TeardownPlan,
) -> bool {
    if registry
        .run(session)
        .is_none_or(|run| run.run_id != *expected)
    {
        return false;
    }
    if plan
        .steps
        .iter()
        .any(|step| matches!(step, TeardownStep::DropSubscriber))
    {
        registry.unsubscribe(session);
    }
    if plan
        .steps
        .iter()
        .any(|step| matches!(step, TeardownStep::FinishRun))
    {
        registry.finish(session, RunStatus::Stopped);
    }
    if plan.releases_identity() {
        return registry.release(session, expected);
    }
    false
}

// ---------------------------------------------------------------------------
// Group B — the stream wire gate
// ---------------------------------------------------------------------------

/// The kind of an SSE frame, used by sequence validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// A text delta.
    Delta,
    /// A tool started.
    ToolStart,
    /// A tool finished.
    ToolOutput,
    /// Final metrics.
    Metrics,
    /// The `[DONE]` sentinel.
    Done,
    /// A terminal error.
    Error,
    /// A keep-alive comment.
    Comment,
    /// Another member of the event vocabulary.
    Other,
}

/// One framed SSE event and its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireFrame {
    /// Exact bytes to write to the SSE response.
    pub bytes: String,
    /// Kind used by sequence validation.
    pub kind: FrameKind,
}

/// Frame a domain event through the byte-exact wire formatter.
#[must_use]
pub fn frame(event: &StreamEvent) -> WireFrame {
    let kind = match event {
        StreamEvent::Delta(_) => FrameKind::Delta,
        StreamEvent::ToolStart(_) => FrameKind::ToolStart,
        StreamEvent::ToolOutput(_) => FrameKind::ToolOutput,
        StreamEvent::Metrics(_) => FrameKind::Metrics,
        StreamEvent::Done => FrameKind::Done,
        StreamEvent::Error(_) => FrameKind::Error,
        StreamEvent::Comment(_) => FrameKind::Comment,
        _ => FrameKind::Other,
    };
    WireFrame {
        bytes: event.to_sse(),
        kind,
    }
}

/// A numbered keep-alive comment, as in `agent_runs.py`.
#[must_use]
pub fn heartbeat(index: usize) -> WireFrame {
    frame(&StreamEvent::Comment(CommentEvent {
        text: format!("heartbeat {index}"),
    }))
}

/// Build a metrics frame from ordered key/value pairs.
#[must_use]
pub fn metrics_frame(fields: &[(&str, String)]) -> WireFrame {
    let mut data = JsonObject::with_capacity(fields.len());
    for (key, value) in fields {
        data.insert((*key).to_owned(), value.clone());
    }
    frame(&StreamEvent::Metrics(MetricsEvent {
        data,
        teacher: None,
    }))
}

/// Build a tool-output frame from ordered key/value pairs.
#[must_use]
pub fn tool_output_frame(fields: &[(&str, String)]) -> WireFrame {
    let mut object = JsonObject::with_capacity(fields.len());
    for (key, value) in fields {
        object.insert((*key).to_owned(), value.clone());
    }
    frame(&StreamEvent::ToolOutput(ToolOutputEvent { fields: object }))
}

/// Build a terminal error frame.
#[must_use]
pub fn error_frame(message: &str, status: u16) -> WireFrame {
    frame(&StreamEvent::Error(ErrorEvent::transport_no_fallback(
        message,
        i64::from(status),
    )))
}

/// Whether frames form a well-formed agent stream.
///
/// Exactly one terminal `[DONE]` must come last. Metrics precede it, every
/// tool start is paired with an output, and no error frame is buried mid-stream.
#[must_use]
pub fn valid_sequence(frames: &[WireFrame]) -> bool {
    let done_count = frames
        .iter()
        .filter(|frame| frame.kind == FrameKind::Done)
        .count();
    if done_count != 1 || !matches!(frames.last(), Some(frame) if frame.kind == FrameKind::Done) {
        return false;
    }
    let body = &frames[..frames.len() - 1];
    if body
        .iter()
        .any(|frame| matches!(frame.kind, FrameKind::Done | FrameKind::Error))
    {
        return false;
    }
    let metrics_at = body
        .iter()
        .position(|frame| frame.kind == FrameKind::Metrics);
    let mut open_tools = 0_usize;
    for (index, frame) in body.iter().enumerate() {
        match frame.kind {
            FrameKind::ToolStart => open_tools = open_tools.saturating_add(1),
            FrameKind::ToolOutput => {
                if open_tools == 0 || metrics_at.is_some_and(|at| index >= at) {
                    return false;
                }
                open_tools -= 1;
            }
            _ => {}
        }
    }
    open_tools == 0
}

// ---------------------------------------------------------------------------
// Group C — the fallback routing gate
// ---------------------------------------------------------------------------

/// The statuses that permit a fallback when the provider gives no override.
pub const FALLBACK_STATUSES: [u16; 10] = [408, 425, 429, 500, 502, 503, 504, 507, 508, 529];

/// Whether another candidate may be tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    /// Advance to the next candidate.
    Eligible,
    /// Fail closed on this route.
    Ineligible,
}

/// Decide fallback eligibility from a status and an explicit provider override.
///
/// The override wins in both directions; without one, an unknown status is
/// ineligible.
#[must_use]
pub const fn fallback_allowed(status: Option<u16>, explicit: Option<bool>) -> Eligibility {
    match explicit {
        Some(true) => Eligibility::Eligible,
        Some(false) => Eligibility::Ineligible,
        None => match status {
            Some(status) => {
                let mut index = 0;
                while index < FALLBACK_STATUSES.len() {
                    if FALLBACK_STATUSES[index] == status {
                        return Eligibility::Eligible;
                    }
                    index += 1;
                }
                Eligibility::Ineligible
            }
            None => Eligibility::Ineligible,
        },
    }
}

/// One model/endpoint candidate in a chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    /// Endpoint identity from the route descriptor.
    pub endpoint: String,
    /// Model requested from that endpoint.
    pub model: String,
}

/// Deduplicate by `(endpoint, model)`, keeping the first occurrence.
#[must_use]
pub fn dedupe_candidates(candidates: &[RouteCandidate]) -> Vec<RouteCandidate> {
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    candidates
        .iter()
        .filter(|candidate| seen.insert((candidate.endpoint.as_str(), candidate.model.as_str())))
        .cloned()
        .collect()
}

/// Which candidate has committed by producing substantive output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    /// No candidate has produced real output.
    Uncommitted,
    /// This candidate is pinned for the rest of the run.
    Committed(usize),
}

/// Feed one candidate result into the metadata-commit decision.
#[must_use]
pub const fn observe_commit(
    state: CommitState,
    candidate: usize,
    substantive: bool,
) -> CommitState {
    match state {
        CommitState::Committed(index) => CommitState::Committed(index),
        CommitState::Uncommitted if substantive => CommitState::Committed(candidate),
        CommitState::Uncommitted => CommitState::Uncommitted,
    }
}

/// Whether a non-primary answering candidate needs a `fallback` notice.
#[must_use]
pub const fn needs_notice(state: CommitState) -> bool {
    matches!(state, CommitState::Committed(index) if index != 0)
}

/// The exact `fallback` notice frame for a non-primary answer.
#[must_use]
pub fn notice_frame(selected_model: &str, answered_by: &str, candidate: usize) -> String {
    StreamEvent::Fallback(FallbackEvent {
        selected_model: selected_model.to_owned(),
        answered_by: answered_by.to_owned(),
        candidate_index: u32::try_from(candidate).unwrap_or(u32::MAX),
        ..FallbackEvent::default()
    })
    .to_sse()
}
