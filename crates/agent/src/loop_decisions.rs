//! Pure, ordered decisions for an agent turn and its streamed run.
//!
//! Ported from `src/agent_loop.py` (the security assembly at `:3466`, the turn
//! classification at `:3532`, the route request state at `:4276` and its
//! per-candidate application at `:4825`, the sealed replay at `:4525`, the
//! round loop and the finalize block), from `src/agent_runs.py` (the bounded
//! replay log, live subscribers and identity-checked Stop) and from the four
//! chat routes at `routes/chat_routes.py:2613-2668`.
//!
//! **Nothing here calls a model, reads a clock, opens a socket, queries a
//! database, or spawns a task.** Every external fact is supplied by the caller
//! as a value. What this module decides is the *order* of the phases, which
//! candidate's speculative state survives, which run identity a route may
//! address, what a disconnect tears down, and the exact wire framing of the
//! stream and fallback notices. Transport, timers and persistence stay with
//! the caller.
//!
//! Two invariants are load-bearing and pinned by the integration tests:
//!
//! * Security is assembled before classification or selection, and a phase
//!   can never be planned without it — the argument is structurally required,
//!   not a runtime check.
//! * `/resume` and `/stop` name a run id. A missing id is refused; no route
//!   ever falls back to the newest run for a session.

use std::{
    collections::{BTreeSet, VecDeque},
    fmt,
    num::NonZeroU32,
};

use odysseus_domain::events::{
    CommentEvent, FallbackEvent, MetricsEvent, StreamEvent, ToolOutputEvent,
};

use crate::{
    loop_helpers::RequestClassification,
    speculative::{AppliedCompaction, SpeculationSet},
};

// ---------------------------------------------------------------------------
// T0513 — the ordered loop phases
// ---------------------------------------------------------------------------

/// Whether untrusted tool/web context was observed before tool calls began.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UntrustedContext {
    /// No external text has entered the turn.
    Absent,
    /// Tool output, a web page or an attached document was seen.
    Present,
}

/// Whether the caller acts directly or through a delegated credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// The owner's own credential.
    Direct,
    /// A credential minted by an admin for another user.
    Delegated,
}

/// Whether the approval gate is intact for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalGate {
    /// Every effectful action still needs its own seal.
    Intact,
    /// The caller explicitly allowed the remaining actions.
    Bypassed,
}

/// The security context assembled at `agent_loop.py:3466`, before any other
/// phase reads the conversation.
///
/// The `bool` arguments are converted to enums at this boundary so a later
/// phase cannot reinterpret a flag as a different kind of state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityAssembly {
    /// What untrusted context the loop has already observed.
    pub untrusted: UntrustedContext,
    /// How the caller is authenticated.
    pub credential: CredentialKind,
    /// Whether the approval gate may be skipped.
    pub approval_gate: ApprovalGate,
}

impl SecurityAssembly {
    /// Assemble the context from the caller's three observations.
    #[must_use]
    pub const fn new(untrusted: bool, delegated: bool, approval_gate_bypassed: bool) -> Self {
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
            approval_gate: if approval_gate_bypassed {
                ApprovalGate::Bypassed
            } else {
                ApprovalGate::Intact
            },
        }
    }
}

/// What the tool-selection phase decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionDecision {
    /// The direct low-signal path: no tool schemas are sent to the model.
    DirectReply,
    /// Tool retrieval seeded this set of tool names.
    WithTools(BTreeSet<String>),
}

impl SelectionDecision {
    /// The tool names carried by this decision, if any.
    #[must_use]
    pub fn tool_names(&self) -> Option<&BTreeSet<String>> {
        match self {
            Self::DirectReply => None,
            Self::WithTools(names) => Some(names),
        }
    }
}

/// Which route owns the request state for this turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteDecision {
    /// The selected route answered.
    Primary,
    /// A later candidate in the fallback chain answered.
    Fallback(usize),
}

/// The approval-replay decision taken before round 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayDecision {
    /// No sealed approval was supplied.
    NoSeal,
    /// The seal matched: replay this exact tool call at round 0.
    Replay {
        /// The sealed tool name.
        tool: String,
        /// The sealed arguments, byte for byte.
        content: String,
    },
    /// The seal was mutated, claimed already, or bound to another action.
    Refused,
}

/// The decisions the remaining phases will consume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopInputs<'a> {
    /// The classifier's typed result (`_classify_agent_request`).
    pub classification: &'a RequestClassification,
    /// Whether this turn retrieves tools or answers directly.
    pub selection: &'a SelectionDecision,
    /// Which route's request state is active.
    pub route: RouteDecision,
    /// What the approval replay decided.
    pub replay: ReplayDecision,
    /// How many model rounds may run.
    pub rounds: NonZeroU32,
}

/// One ordered phase of an agent turn.
///
/// The variants carry the decision each phase made so the plan is an audit
/// trail, not a list of labels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopPhase {
    /// The security context was assembled first.
    SecurityAssembly(SecurityAssembly),
    /// The turn was classified.
    Classify(RequestClassification),
    /// Tools were selected (or the direct path was chosen).
    SelectTools(SelectionDecision),
    /// One route's request state was made active.
    RouteState(RouteDecision),
    /// The sealed approval was replayed, refused, or absent.
    ApprovalReplay(ReplayDecision),
    /// A numbered model round.
    Round(u32),
    /// Metrics and the terminal `[DONE]` were emitted.
    Finalize,
}

impl LoopPhase {
    /// The phase's position in the fixed order; rounds share one position.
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

/// The complete ordered phase plan for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoopPlan {
    /// The phases in execution order.
    pub phases: Vec<LoopPhase>,
}

impl LoopPlan {
    /// Whether the phases obey the fixed order and round numbering.
    ///
    /// A hand-built plan can be checked by the caller before execution; a plan
    /// produced by [`plan_loop`] always passes.
    #[must_use]
    pub fn is_ordered(&self) -> bool {
        let ordered = self
            .phases
            .windows(2)
            .all(|pair| pair[0].rank() <= pair[1].rank());
        let rounds: Vec<u32> = self
            .phases
            .iter()
            .filter_map(|phase| match phase {
                LoopPhase::Round(round) => Some(*round),
                _ => None,
            })
            .collect();
        let sequential = rounds
            .iter()
            .copied()
            .eq(1..=u32::try_from(rounds.len()).unwrap_or(u32::MAX));
        let one_of_each = [0_u8, 1, 2, 3, 4, 6].iter().all(|rank| {
            self.phases
                .iter()
                .filter(|phase| phase.rank() == *rank)
                .count()
                == 1
        });
        ordered && sequential && one_of_each
    }
}

/// Build the ordered phase plan.
///
/// Security is a separate, non-optional argument: a caller cannot express a
/// plan that classifies or selects tools before assembling it. The replay
/// phase is always present (as [`ReplayDecision::NoSeal`] when there is no
/// seal), because the check itself must run before round 1.
#[must_use]
pub fn plan_loop(security: &SecurityAssembly, inputs: &LoopInputs<'_>) -> LoopPlan {
    let mut phases = Vec::with_capacity(6 + usize::try_from(inputs.rounds.get()).unwrap_or(0));
    phases.push(LoopPhase::SecurityAssembly(*security));
    phases.push(LoopPhase::Classify(inputs.classification.clone()));
    phases.push(LoopPhase::SelectTools(inputs.selection.clone()));
    phases.push(LoopPhase::RouteState(inputs.route));
    phases.push(LoopPhase::ApprovalReplay(inputs.replay.clone()));
    phases.extend((1..=inputs.rounds.get()).map(LoopPhase::Round));
    phases.push(LoopPhase::Finalize);
    LoopPlan { phases }
}

// ---------------------------------------------------------------------------
// T0515 — the winning route's speculative state
// ---------------------------------------------------------------------------

/// The single route state that survives candidate speculation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRouteState {
    /// The stable index of the answering candidate.
    pub winner: usize,
    /// That candidate's own request messages.
    pub messages: Vec<serde_json::Value>,
    /// Whether that candidate's history was compacted.
    pub was_compacted: bool,
    /// The deferred history rewrite, claimed only for this candidate.
    pub compaction: Option<AppliedCompaction>,
}

/// Discard every losing candidate and claim only the winner's rewrite.
///
/// This composes [`crate::speculative::SpeculationSet`] rather than
/// reimplementing per-candidate buffers. The winner's messages are cloned
/// before its rivals are dropped, so its state cannot be affected by their
/// teardown; the shared source history is never touched.
#[must_use]
pub fn resolve_route_state(set: &mut SpeculationSet, winner: usize) -> Option<ResolvedRouteState> {
    let state = set.candidate(winner)?.clone();
    for index in (0..set.len()).rev() {
        if index != winner {
            set.discard(index);
        }
    }
    let compaction = set.commit(winner);
    Some(ResolvedRouteState {
        winner,
        messages: state.messages,
        was_compacted: state.was_compacted,
        compaction,
    })
}

// ---------------------------------------------------------------------------
// T0520 — detached runs: identity, bounded replay and live subscription
// ---------------------------------------------------------------------------

/// The header that carries a run's identity on stream and resume responses.
pub const RUN_ID_HEADER: &str = "X-Odysseus-Run-Id";

/// The maximum number of SSE events retained for replay per run.
///
/// The Python log is unbounded; a long-running model can stream indefinitely,
/// so the port bounds it and reports how many older events were dropped.
pub const MAX_REPLAY_EVENTS: usize = 1024;

/// Opaque identity of one detached run.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RunId(String);

impl RunId {
    /// Accept a caller-supplied id; an empty id is not an identity.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        (!id.is_empty()).then(|| Self(id.to_owned()))
    }

    /// The opaque id as supplied by the caller.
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
    /// The drain task is still producing events.
    Running,
    /// The stream ended normally.
    Done,
    /// The stream failed.
    Error,
    /// The run was cancelled by Stop or a replacement.
    Stopped,
}

impl RunStatus {
    /// Whether no more events will be published.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// Whether a subscription replays only the log or also follows it live.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionMode {
    /// The run already ended: replay the retained log and close.
    ReplayOnly,
    /// Replay the log, then follow live events until the end sentinel.
    ReplayAndLive,
}

/// A replay buffer with stable sequence numbers and a hard size cap.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReplayBuffer {
    events: VecDeque<String>,
    next_seq: u64,
    dropped: u64,
}

impl ReplayBuffer {
    /// Append one event, returning its sequence number.
    ///
    /// When the buffer is full the oldest event is evicted; the sequence
    /// numbers of retained events never change, so a subscriber that falls
    /// behind can still ask for exactly the events it has not seen.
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

    /// Every retained event, oldest first.
    #[must_use]
    pub fn replay(&self) -> Vec<String> {
        self.events.iter().cloned().collect()
    }

    /// Retained events whose sequence number is `>= after`.
    #[must_use]
    pub fn replay_from(&self, after: u64) -> Vec<String> {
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

    /// Number of retained events.
    #[must_use]
    pub fn len(&self) -> usize {
        self.events.len()
    }

    /// Whether the buffer is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Number of events evicted by the size cap.
    #[must_use]
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Sequence number the next published event will receive.
    #[must_use]
    pub const fn next_seq(&self) -> u64 {
        self.next_seq
    }
}

/// What a subscriber receives when it joins a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriptionPlan {
    /// The identity stamped on the response headers.
    pub run_id: RunId,
    /// The retained log, replayed before any live event.
    pub replay: Vec<String>,
    /// Whether the subscription follows live events.
    pub mode: SubscriptionMode,
    /// The next sequence number after the replayed log.
    pub next_seq: u64,
}

impl SubscriptionPlan {
    /// Whether this subscription stays open for live events.
    #[must_use]
    pub const fn is_live(&self) -> bool {
        matches!(self.mode, SubscriptionMode::ReplayAndLive)
    }
}

/// One detached agent run: identity, replay log, status and subscriber count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetachedRun {
    /// The stable identity carried by `X-Odysseus-Run-Id`.
    pub run_id: RunId,
    /// The current lifecycle state.
    pub status: RunStatus,
    buffer: ReplayBuffer,
    subscribers: usize,
}

impl DetachedRun {
    /// Start a fresh running run with this identity.
    #[must_use]
    pub const fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            status: RunStatus::Running,
            buffer: ReplayBuffer {
                events: VecDeque::new(),
                next_seq: 0,
                dropped: 0,
            },
            subscribers: 0,
        }
    }

    /// Publish one event into the replay log.
    pub fn publish(&mut self, event: String) -> u64 {
        self.buffer.push(event)
    }

    /// Transition to a terminal status.
    pub fn finish(&mut self, status: RunStatus) {
        self.status = status;
    }

    /// Build the replay-then-live subscription plan for this run.
    #[must_use]
    pub fn subscribe(&self) -> SubscriptionPlan {
        SubscriptionPlan {
            run_id: self.run_id.clone(),
            replay: self.buffer.replay(),
            mode: if self.status.is_terminal() {
                SubscriptionMode::ReplayOnly
            } else {
                SubscriptionMode::ReplayAndLive
            },
            next_seq: self.buffer.next_seq(),
        }
    }

    /// Register one live subscriber.
    pub fn add_subscriber(&mut self) {
        self.subscribers = self.subscribers.saturating_add(1);
    }

    /// Drop one live subscriber; the count never underflows.
    pub fn drop_subscriber(&mut self) {
        self.subscribers = self.subscribers.saturating_sub(1);
    }

    /// Number of live subscribers.
    #[must_use]
    pub const fn subscriber_count(&self) -> usize {
        self.subscribers
    }

    /// The run's replay buffer.
    #[must_use]
    pub const fn buffer(&self) -> &ReplayBuffer {
        &self.buffer
    }
}

/// Why a route decision was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionError {
    /// `/resume` or `/stop` arrived without a run id header.
    MissingRunId,
    /// No run is registered for this session.
    NoRun,
    /// The run exists but is no longer producing events.
    NotActive,
    /// The supplied run id names a different run.
    RunIdMismatch,
}

impl fmt::Display for DecisionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::MissingRunId => "missing X-Odysseus-Run-Id",
            Self::NoRun => "no active run for this session",
            Self::NotActive => "the run is no longer active",
            Self::RunIdMismatch => "the run id names a different run",
        };
        f.write_str(message)
    }
}

impl std::error::Error for DecisionError {}

/// The result of starting a detached run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartOutcome {
    /// The identity of the new run.
    pub run_id: RunId,
    /// The identity of a run this one replaced, if any.
    pub replaced: Option<RunId>,
}

/// Whether a session has an active stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStatus {
    /// A detached run is still producing events.
    DetachedStreaming,
    /// A run exists but has ended.
    Terminal,
    /// No run has ever been registered.
    Absent,
}

/// In-memory registry of detached runs, keyed by session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunRegistry {
    runs: std::collections::BTreeMap<String, DetachedRun>,
}

impl RunRegistry {
    /// Start a run, terminalising and waking the subscribers of any previous
    /// run for the same session.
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

    /// Publish an event to a registered run.
    pub fn publish(&mut self, session: &str, event: String) -> Option<u64> {
        self.runs.get_mut(session).map(|run| run.publish(event))
    }

    /// Mark a run terminal.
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

    /// Subscribe to a session's run without naming an id.
    ///
    /// Only the stream route uses this: it has just created the run and holds
    /// its identity. Resume goes through [`Self::resume`] instead.
    pub fn subscribe(&mut self, session: &str) -> Option<SubscriptionPlan> {
        let run = self.runs.get_mut(session)?;
        run.add_subscriber();
        Some(run.subscribe())
    }

    /// Register the exact run named by `expected` for a live subscription.
    ///
    /// A missing id, a mismatched id or a terminal run is refused; the newest
    /// run is never used as an implicit default.
    ///
    /// # Errors
    ///
    /// Returns [`DecisionError::MissingRunId`] without a header,
    /// [`DecisionError::NoRun`] for an unknown session,
    /// [`DecisionError::RunIdMismatch`] for a stale id, and
    /// [`DecisionError::NotActive`] once the run has ended.
    pub fn resume(
        &mut self,
        session: &str,
        expected: Option<&RunId>,
    ) -> Result<SubscriptionPlan, DecisionError> {
        let expected = expected.ok_or(DecisionError::MissingRunId)?;
        let run = self.runs.get_mut(session).ok_or(DecisionError::NoRun)?;
        if &run.run_id != expected {
            return Err(DecisionError::RunIdMismatch);
        }
        if run.status.is_terminal() {
            return Err(DecisionError::NotActive);
        }
        run.add_subscriber();
        Ok(run.subscribe())
    }

    /// Cancel the exact run named by `expected`.
    ///
    /// # Errors
    ///
    /// Returns [`DecisionError::MissingRunId`] without a header,
    /// [`DecisionError::NoRun`] for an unknown session, and
    /// [`DecisionError::RunIdMismatch`] for a stale id. An already-terminal
    /// run is not an error: it yields [`StopOutcome::AlreadyStopped`].
    pub fn stop(
        &mut self,
        session: &str,
        expected: Option<&RunId>,
    ) -> Result<StopOutcome, DecisionError> {
        let expected = expected.ok_or(DecisionError::MissingRunId)?;
        let run = self.runs.get_mut(session).ok_or(DecisionError::NoRun)?;
        if &run.run_id != expected {
            return Err(DecisionError::RunIdMismatch);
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
            Some(_) => StreamStatus::DetachedStreaming,
        }
    }

    /// The identity of a session's run, if registered.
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

    /// Remove a run's identity, but only when `expected` names it exactly.
    pub fn release(&mut self, session: &str, expected: &RunId) -> bool {
        if self
            .runs
            .get(session)
            .is_some_and(|run| &run.run_id == expected)
        {
            self.runs.remove(session);
            return true;
        }
        false
    }

    /// Remove every registered run, used when the registry is torn down.
    pub fn clear(&mut self) {
        self.runs.clear();
    }
}

/// Whether a Stop found a run to cancel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The running run was cancelled.
    Cancelled,
    /// The named run had already ended.
    AlreadyStopped,
}

// ---------------------------------------------------------------------------
// T0522 — the four chat route contracts
// ---------------------------------------------------------------------------

/// Stream path for a chat send.
pub const CHAT_STREAM_PATH: &str = "/api/chat/stream";
/// Resume path for a detached run.
pub const CHAT_RESUME_PATH: &str = "/api/chat/resume/{session_id}";
/// Stop path for a detached run.
pub const CHAT_STOP_PATH: &str = "/api/chat/stop/{session_id}";
/// Status path for a session's stream.
pub const CHAT_STATUS_PATH: &str = "/api/chat/stream_status/{session_id}";

/// How the caller is streaming this turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatMode {
    /// One model: the run may be detached.
    Single,
    /// Side-by-side panes: the run must stay on this connection.
    Compare,
}

/// Whether a run may be detached from its SSE connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachMode {
    /// The run stays attached; disconnect tears it down.
    Attached,
    /// The run drains server-side; SSE only subscribes.
    Detached,
}

/// Decide detachment from the send mode.
///
/// Total over the two-mode enum: an unknown mode cannot default to detached.
#[must_use]
pub const fn detach_mode(mode: ChatMode) -> DetachMode {
    match mode {
        ChatMode::Single => DetachMode::Detached,
        ChatMode::Compare => DetachMode::Attached,
    }
}

/// One of the four chat route requests, with its run-id header if supplied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRouteRequest {
    /// Start a stream for a session.
    Stream {
        /// Session being answered.
        session: String,
        /// Single or compare mode.
        mode: ChatMode,
        /// Identity to stamp on a detached run.
        run_id: RunId,
    },
    /// Reconnect to a detached run.
    Resume {
        /// Session being answered.
        session: String,
        /// The `X-Odysseus-Run-Id` header, when supplied.
        run_id: Option<RunId>,
    },
    /// Cancel a detached run.
    Stop {
        /// Session being answered.
        session: String,
        /// The `X-Odysseus-Run-Id` header, when supplied.
        run_id: Option<RunId>,
    },
    /// Ask whether a session is still streaming.
    Status {
        /// Session being answered.
        session: String,
    },
}

/// What a route decided, before the caller writes the response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatRouteKind {
    /// Compare mode: stream directly on this connection.
    Attached,
    /// A detached run was started; subscribe to it.
    Detached(SubscriptionPlan),
    /// A resume subscribed to an existing run.
    Resumed(SubscriptionPlan),
    /// The Stop decision.
    Stopped(StopOutcome),
    /// The status decision.
    Status(StreamStatus),
}

/// A route outcome, with the headers the caller must set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRouteOutcome {
    /// The decision itself.
    pub kind: ChatRouteKind,
    /// Response headers, including the run id where the contract requires it.
    pub headers: Vec<(&'static str, String)>,
}

impl ChatRouteOutcome {
    /// The run id stamped on this outcome's headers, if any.
    #[must_use]
    pub fn run_id_header(&self) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| *name == RUN_ID_HEADER)
            .map(|(_, value)| value.as_str())
    }
}

/// Apply a chat route request to the run registry.
///
/// `/resume` and `/stop` require an explicit run id; a missing header is an
/// error, never an implicit selection of the newest run.
///
/// # Errors
///
/// Returns the underlying [`DecisionError`] when a resume or stop cannot name
/// an active run, or when a status request finds no stream at all.
pub fn decide_chat_route(
    registry: &mut RunRegistry,
    request: ChatRouteRequest,
) -> Result<ChatRouteOutcome, DecisionError> {
    match request {
        ChatRouteRequest::Stream {
            session,
            mode,
            run_id,
        } => match detach_mode(mode) {
            DetachMode::Attached => Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Attached,
                headers: Vec::new(),
            }),
            DetachMode::Detached => {
                registry.start(&session, run_id.clone());
                let subscription = registry.subscribe(&session).ok_or(DecisionError::NoRun)?;
                Ok(ChatRouteOutcome {
                    kind: ChatRouteKind::Detached(subscription),
                    headers: vec![(RUN_ID_HEADER, run_id.as_str().to_owned())],
                })
            }
        },
        ChatRouteRequest::Resume { session, run_id } => {
            let subscription = registry.resume(&session, run_id.as_ref())?;
            let value = subscription.run_id.as_str().to_owned();
            Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Resumed(subscription),
                headers: vec![(RUN_ID_HEADER, value)],
            })
        }
        ChatRouteRequest::Stop { session, run_id } => {
            let outcome = registry.stop(&session, run_id.as_ref())?;
            Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Stopped(outcome),
                headers: Vec::new(),
            })
        }
        ChatRouteRequest::Status { session } => match registry.status(&session) {
            StreamStatus::Absent | StreamStatus::Terminal => Err(DecisionError::NoRun),
            status @ StreamStatus::DetachedStreaming => Ok(ChatRouteOutcome {
                kind: ChatRouteKind::Status(status),
                headers: Vec::new(),
            }),
        },
    }
}

// ---------------------------------------------------------------------------
// T0523 — disconnect teardown
// ---------------------------------------------------------------------------

/// Why the stream is being torn down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisconnectSignal {
    /// The SSE consumer went away (Python's `GeneratorExit`).
    GeneratorExit,
    /// The server cancelled the run (Stop or a replacement).
    ServerCancel,
    /// The generator ended normally.
    Completed,
}

/// Whether a tool call still needs cancelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolState {
    /// Still running; it owns a subprocess or a task.
    Pending,
    /// Already finished.
    Finished,
}

/// One tool execution owned by the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecution {
    /// Stable identity of the execution.
    pub id: String,
    /// Whether it can still be cancelled.
    pub state: ToolState,
}

/// One ordered teardown action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TeardownAction {
    /// Cancel this in-flight tool execution.
    CancelTool(String),
    /// Persist the partial answer produced so far.
    SavePartial,
    /// Drop the SSE subscriber.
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
    pub actions: Vec<TeardownAction>,
    /// The signal that produced the plan.
    pub signal: DisconnectSignal,
}

impl TeardownPlan {
    /// Tool ids this plan cancels, in input order.
    #[must_use]
    pub fn cancelled_tools(&self) -> Vec<&str> {
        self.actions
            .iter()
            .filter_map(|action| match action {
                TeardownAction::CancelTool(id) => Some(id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Whether the plan clears the run identity.
    #[must_use]
    pub fn releases_identity(&self) -> bool {
        self.actions
            .iter()
            .any(|action| matches!(action, TeardownAction::ReleaseRunId))
    }
}

/// Decide teardown for a disconnect signal.
///
/// An attached stream owns its tool tasks: `GeneratorExit` must cancel every
/// pending one and save the partial answer before identity is released. A
/// detached stream's SSE connection is only a subscriber, so dropping it must
/// **not** cancel the run's tools — that is the point of detachment. A server
/// Stop cancels either kind of run.
#[must_use]
pub fn plan_teardown(
    signal: DisconnectSignal,
    mode: DetachMode,
    tools: &[ToolExecution],
) -> TeardownPlan {
    let pending: Vec<String> = tools
        .iter()
        .filter(|tool| tool.state == ToolState::Pending)
        .map(|tool| tool.id.clone())
        .collect();
    let mut actions = Vec::new();
    let cancel_tools = match signal {
        DisconnectSignal::GeneratorExit => mode == DetachMode::Attached,
        DisconnectSignal::ServerCancel => true,
        DisconnectSignal::Completed => false,
    };
    if cancel_tools {
        actions.extend(pending.into_iter().map(TeardownAction::CancelTool));
        actions.push(TeardownAction::SavePartial);
    }
    if signal != DisconnectSignal::Completed {
        actions.push(TeardownAction::DropSubscriber);
    }
    if signal != DisconnectSignal::GeneratorExit || mode == DetachMode::Attached {
        actions.push(TeardownAction::FinishRun);
        actions.push(TeardownAction::ReleaseRunId);
    }
    TeardownPlan { actions, signal }
}

/// Apply a teardown's registry actions to a run, identity-checked.
///
/// Returns whether the identity was actually released; a stale run id can
/// never delete a newer run's identity.
pub fn apply_teardown(
    registry: &mut RunRegistry,
    session: &str,
    expected: &RunId,
    plan: &TeardownPlan,
) -> bool {
    // Identity check FIRST. A stale drain task from an old run must not
    // unsubscribe or finish the NEW run registered for the same session —
    // only `release()` compared the id before the critic found this. A stream
    // can be superseded by a second send while its drain task is still alive.
    if registry
        .run(session)
        .is_none_or(|run| run.run_id != *expected)
    {
        return false;
    }
    if plan
        .actions
        .iter()
        .any(|action| matches!(action, TeardownAction::DropSubscriber))
    {
        registry.unsubscribe(session);
    }
    if plan
        .actions
        .iter()
        .any(|action| matches!(action, TeardownAction::FinishRun))
    {
        registry.finish(session, RunStatus::Stopped);
    }
    if plan.releases_identity() {
        return registry.release(session, expected);
    }
    false
}

// ---------------------------------------------------------------------------
// Group B — stream wire decisions
// ---------------------------------------------------------------------------

/// The kind of an SSE frame, for sequence validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFrameKind {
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
    /// A heartbeat comment.
    Comment,
    /// Any other event in the shared vocabulary.
    Other,
}

/// One framed SSE event and its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamFrame {
    /// The exact bytes to write to the SSE response.
    pub wire: String,
    /// The kind used by sequence validation.
    pub kind: StreamFrameKind,
}

/// Frame one domain event through the shared, byte-exact formatter.
#[must_use]
pub fn frame_stream_event(event: &StreamEvent) -> StreamFrame {
    let kind = match event {
        StreamEvent::Delta(_) => StreamFrameKind::Delta,
        StreamEvent::ToolStart(_) => StreamFrameKind::ToolStart,
        StreamEvent::ToolOutput(_) => StreamFrameKind::ToolOutput,
        StreamEvent::Metrics(_) => StreamFrameKind::Metrics,
        StreamEvent::Done => StreamFrameKind::Done,
        StreamEvent::Error(_) => StreamFrameKind::Error,
        StreamEvent::Comment(_) => StreamFrameKind::Comment,
        _ => StreamFrameKind::Other,
    };
    StreamFrame {
        wire: event.to_sse(),
        kind,
    }
}

/// A keep-alive comment frame, numbered as in `agent_runs.py`.
#[must_use]
pub fn heartbeat_frame(index: usize) -> StreamFrame {
    frame_stream_event(&StreamEvent::Comment(CommentEvent {
        text: format!("heartbeat {index}"),
    }))
}

/// Whether frames form a well-formed agent stream.
///
/// Requires exactly one terminal `[DONE]` at the end, metrics before it, every
/// tool start paired with an output, and no event after the terminal frame.
#[must_use]
pub fn stream_sequence_valid(frames: &[StreamFrame]) -> bool {
    let done_count = frames
        .iter()
        .filter(|frame| frame.kind == StreamFrameKind::Done)
        .count();
    if done_count != 1
        || frames
            .last()
            .is_none_or(|frame| frame.kind != StreamFrameKind::Done)
    {
        return false;
    }
    let body = &frames[..frames.len() - 1];
    if body
        .iter()
        .any(|frame| frame.kind == StreamFrameKind::Done || frame.kind == StreamFrameKind::Error)
    {
        return false;
    }
    let metrics_at = body
        .iter()
        .position(|frame| frame.kind == StreamFrameKind::Metrics);
    let mut open_tools = 0_usize;
    for (index, frame) in body.iter().enumerate() {
        match frame.kind {
            StreamFrameKind::ToolStart => open_tools = open_tools.saturating_add(1),
            StreamFrameKind::ToolOutput => {
                // A tool finishing after metrics would appear after the final
                // answer; an output with no start is equally malformed.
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
// Group C — fallback routing decisions
// ---------------------------------------------------------------------------

/// Statuses that permit a fallback when the provider gave no override.
pub const FALLBACK_ELIGIBLE_STATUSES: [i64; 10] =
    [408, 425, 429, 500, 502, 503, 504, 507, 508, 529];

/// Whether another candidate may be tried after a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Eligibility {
    /// Try the next candidate.
    Eligible,
    /// Fail closed: do not try another candidate.
    Ineligible,
}

/// Decide fallback eligibility from a status and an explicit provider override.
///
/// The override wins either way. Without one, an unknown status is ineligible.
#[must_use]
pub fn fallback_eligibility(status: Option<i64>, explicit: Option<bool>) -> Eligibility {
    match explicit {
        Some(true) => Eligibility::Eligible,
        Some(false) => Eligibility::Ineligible,
        None => match status {
            Some(status) if FALLBACK_ELIGIBLE_STATUSES.contains(&status) => Eligibility::Eligible,
            _ => Eligibility::Ineligible,
        },
    }
}

/// One model/endpoint candidate in a fallback chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    /// The endpoint descriptor key.
    pub endpoint: String,
    /// The model requested from that endpoint.
    pub model: String,
}

/// Deduplicate candidates by `(endpoint, model)`, keeping first occurrence.
///
/// Python builds the chain from the requested route plus the fallbacks and
/// keeps the first descriptor when the same pair appears twice.
#[must_use]
pub fn dedupe_candidates(candidates: &[RouteCandidate]) -> Vec<RouteCandidate> {
    let mut seen: Vec<(&str, &str)> = Vec::with_capacity(candidates.len());
    candidates
        .iter()
        .filter(|candidate| {
            let key = (candidate.endpoint.as_str(), candidate.model.as_str());
            if seen.contains(&key) {
                return false;
            }
            seen.push(key);
            true
        })
        .cloned()
        .collect()
}

/// Which candidate has committed by producing substantive output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitState {
    /// No candidate has produced real output yet.
    Uncommitted,
    /// This candidate is pinned for the rest of the run.
    Committed(usize),
}

/// Feed one candidate result into the metadata-commit decision.
///
/// Once committed, later errors cannot abandon the candidate: the run passes
/// them through instead of duplicating earlier tokens on another route.
#[must_use]
pub const fn observe_output(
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
pub const fn notice_required(state: CommitState) -> bool {
    matches!(state, CommitState::Committed(index) if index != 0)
}

/// The exact SSE frame of a fallback notice.
#[must_use]
pub fn fallback_notice_frame(selected_model: &str, answered_by: &str, candidate: usize) -> String {
    StreamEvent::Fallback(FallbackEvent {
        selected_model: selected_model.to_owned(),
        answered_by: answered_by.to_owned(),
        candidate_index: u32::try_from(candidate).unwrap_or(u32::MAX),
        reason: String::new(),
        ..FallbackEvent::default()
    })
    .to_sse()
}

/// An explicit metrics frame, used by the finalization phase.
#[must_use]
pub fn metrics_frame(data: Vec<(&str, String)>) -> StreamFrame {
    let mut fields = odysseus_domain::events::JsonObject::with_capacity(data.len());
    for (key, value) in data {
        fields.insert(key, value);
    }
    frame_stream_event(&StreamEvent::Metrics(MetricsEvent {
        data: fields,
        teacher: None,
    }))
}

/// An explicit tool-output frame, used by the finalize/tool phases.
#[must_use]
pub fn tool_output_frame(fields: Vec<(&str, String)>) -> StreamFrame {
    let mut object = odysseus_domain::events::JsonObject::with_capacity(fields.len());
    for (key, value) in fields {
        object.insert(key, value);
    }
    frame_stream_event(&StreamEvent::ToolOutput(ToolOutputEvent { fields: object }))
}
