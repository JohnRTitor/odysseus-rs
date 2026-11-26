//! Mutation-sensitive tests for the remaining Phase 4 pure decisions.
//!
//! Every test is pure: no clock, socket, filesystem, subprocess or model call.
//! The security-critical decisions are pinned with assertions that fail when
//! the behaviour is stubbed, reordered or made permissive:
//!
//! * security assembly precedes every other loop phase;
//! * each fallback candidate owns its message buffer and only the winner's
//!   deferred rewrite is claimed;
//! * resume/stop name a run explicitly and never select the newest run;
//! * an attached/compare disconnect cancels pending tools, a detached one
//!   drops only its subscriber, and a stale teardown cannot touch a newer run;
//! * stream bytes and fallback routing satisfy the Group B/C aggregate gates.

// These are artefacts of including a library module by path in a test binary:
// the crate root exports it once wired, and this binary only samples the API.
#![expect(
    dead_code,
    reason = "path-included module exposes decisions the test only samples"
)]

#[expect(
    unreachable_pub,
    reason = "library API included by path for narrow validation"
)]
#[path = "../src/loop_more.rs"]
mod loop_more;

/// Existing turn classifier reused by [`plan_loop`].
pub mod loop_helpers {
    pub use odysseus_agent::loop_helpers::*;
}

/// Existing speculative buffers reused by [`resolve_route_state`].
pub mod speculative {
    pub use odysseus_agent::speculative::*;
}

use std::{collections::BTreeSet, num::NonZeroU32};

use {
    loop_more::{
        ApprovalGate, Attachment, CHAT_RESUME_PATH, CHAT_STATUS_PATH, CHAT_STOP_PATH,
        CHAT_STREAM_PATH, ChatRouteKind, ChatRouteOutcome, ChatRouteRequest, CommitState,
        CredentialKind, DetachKind, DisconnectSignal, Eligibility, FALLBACK_STATUSES, FrameKind,
        LoopInputs, LoopPhase, MAX_REPLAY_EVENTS, MAX_RUN_ID_BYTES, RUN_ID_HEADER, ReplayBuffer,
        RouteCandidate, RouteChoice, RouteState, RunError, RunId, RunRegistry, RunStatus,
        SealReplay, SecurityAssembly, StartOutcome, StopOutcome, StreamMode, StreamStatus,
        SubscriptionKind, TeardownStep, ToolHandle, ToolSelection, ToolState, UntrustedContext,
        apply_teardown, attachment, decide_chat_route, dedupe_candidates, detach_kind, error_frame,
        fallback_allowed, frame, heartbeat, metrics_frame, needs_notice, notice_frame,
        observe_commit, plan_loop, plan_teardown, resolve_route_state, tool_output_frame,
        valid_sequence,
    },
    odysseus_agent::{
        loop_helpers::{RequestClassification, classify_agent_request},
        speculative::{
            CandidateInput, ContextUsage, SpeculationSet, SummaryTrust, rewritten_history,
        },
    },
    odysseus_domain::events::{AgentStepEvent, DeltaEvent, StreamEvent, ToolStartEvent},
    serde_json::{Value, json},
};

fn id(raw: &str) -> RunId {
    let Some(parsed) = RunId::parse(raw) else {
        unreachable!("test ids are valid")
    };
    parsed
}

fn security() -> SecurityAssembly {
    SecurityAssembly::new(true, true, false)
}

fn classification() -> RequestClassification {
    let messages = [json!({"role": "user", "content": "search the web for weather"})];
    classify_agent_request(&messages, "search the web for weather")
}

fn selection() -> ToolSelection {
    ToolSelection::WithTools(["web_search".to_owned()].into_iter().collect())
}

fn plan_inputs<'a>(
    classification: &'a RequestClassification,
    selection: &'a ToolSelection,
    rounds: u32,
) -> LoopInputs<'a> {
    LoopInputs {
        classification,
        selection,
        route: RouteChoice::Fallback(1),
        replay: SealReplay::Replay {
            tool: "bash".to_owned(),
            content: "printf exact".to_owned(),
        },
        rounds: match NonZeroU32::new(rounds) {
            Some(count) => count,
            None => unreachable!("at least one round"),
        },
    }
}

fn system(content: &str) -> Value {
    json!({"role": "system", "content": content})
}

fn source_history() -> Vec<Value> {
    let mut messages = vec![system("persona"), system("policy")];
    messages
        .extend((0..8).map(|index| json!({"role": "user", "content": format!("turn-{index}")})));
    messages
}

fn compacting(label: &str, summary: &str) -> CandidateInput {
    CandidateInput::new(
        label,
        ContextUsage {
            used_tokens: 900,
            context_length: 1_000,
        },
    )
    .with_summary(summary, SummaryTrust::Trusted)
}

fn pending_tools() -> Vec<ToolHandle> {
    vec![
        ToolHandle {
            id: "bash-1".to_owned(),
            state: ToolState::Pending,
        },
        ToolHandle {
            id: "done-2".to_owned(),
            state: ToolState::Finished,
        },
        ToolHandle {
            id: "fetch-3".to_owned(),
            state: ToolState::Pending,
        },
    ]
}

// ─── T0513 — ordered phases ────────────────────────────────────────────────

#[test]
fn plan_loop_pins_security_first_and_rounds_in_order() {
    let classification = classification();
    let selection = selection();
    let plan = plan_loop(security(), &plan_inputs(&classification, &selection, 2));

    assert!(plan.is_ordered(), "{:?}", plan.violations());
    assert_eq!(plan.phases.len(), 8);
    assert_eq!(
        plan.phases[0],
        LoopPhase::SecurityAssembly(SecurityAssembly {
            untrusted: UntrustedContext::Present,
            credential: CredentialKind::Delegated,
            gate: ApprovalGate::Intact,
        })
    );
    assert_eq!(plan.phases[1], LoopPhase::Classify(classification.clone()));
    assert_eq!(plan.phases[2], LoopPhase::SelectTools(selection.clone()));
    assert_eq!(
        plan.phases[3],
        LoopPhase::RouteState(RouteChoice::Fallback(1))
    );
    assert_eq!(
        plan.phases[4],
        LoopPhase::ApprovalReplay(SealReplay::Replay {
            tool: "bash".to_owned(),
            content: "printf exact".to_owned(),
        })
    );
    assert_eq!(plan.phases[5], LoopPhase::Round(1));
    assert_eq!(plan.phases[6], LoopPhase::Round(2));
    assert_eq!(plan.phases[7], LoopPhase::Finalize);
    assert_eq!(selection.names().map(BTreeSet::len), Some(1));
}

#[test]
fn a_later_phase_before_security_is_rejected() {
    let classification = classification();
    let selection = selection();
    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 1));
    plan.phases.swap(0, 1);

    assert!(!plan.is_ordered());
    assert!(
        plan.violations()
            .contains(&"security assembly must be the first phase")
    );
    // Dropping security entirely is just as invalid as reordering it.
    plan.phases.remove(1);
    assert!(!plan.is_ordered());
}

#[test]
fn missing_duplicate_and_gapped_phases_are_rejected() {
    let classification = classification();
    let selection = selection();
    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 2));

    plan.phases.remove(0);
    assert!(!plan.is_ordered(), "a missing security phase must fail");

    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 2));
    plan.phases.push(LoopPhase::Finalize);
    assert!(!plan.is_ordered(), "a duplicated finalize must fail");

    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 2));
    plan.phases[5] = LoopPhase::Round(2);
    plan.phases[6] = LoopPhase::Round(1);
    assert!(!plan.is_ordered(), "out-of-order rounds must fail");

    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 1));
    plan.phases[5] = LoopPhase::Round(0);
    assert!(!plan.is_ordered(), "rounds start at one");

    let mut plan = plan_loop(security(), &plan_inputs(&classification, &selection, 1));
    plan.phases.pop();
    plan.phases.push(LoopPhase::Round(2));
    assert!(!plan.is_ordered(), "finalize must be last");
}

#[test]
fn security_booleans_are_collapsed_into_typed_state() {
    let all = security();
    assert_eq!(all.untrusted, UntrustedContext::Present);
    assert_eq!(all.credential, CredentialKind::Delegated);
    assert_eq!(all.gate, ApprovalGate::Intact);

    let none = SecurityAssembly::new(false, false, true);
    assert_eq!(none.untrusted, UntrustedContext::Absent);
    assert_eq!(none.credential, CredentialKind::Direct);
    assert_eq!(none.gate, ApprovalGate::Bypassed);
}

// ─── T0515 — independent per-route state ───────────────────────────────────

#[test]
fn candidates_own_independent_message_buffers() {
    let source = source_history();
    let mut set = SpeculationSet::new(
        &source,
        &[
            compacting("primary", "PRIMARY"),
            compacting("backup", "BACKUP"),
            compacting("third", "THIRD"),
        ],
    );
    let marker = json!({"role": "user", "content": "only-in-zero"});
    set.candidate_mut(0)
        .expect("candidate 0")
        .messages
        .push(marker.clone());

    // The mutation went into candidate 0's private buffer: no other candidate
    // and no source message can observe it. A shared buffer would leak it.
    let zero = set.candidate(0).expect("candidate 0");
    let one = set.candidate(1).expect("candidate 1");
    let two = set.candidate(2).expect("candidate 2");
    assert!(zero.messages.contains(&marker));
    assert!(!one.messages.contains(&marker));
    assert!(!two.messages.contains(&marker));
    assert!(!set.source().contains(&marker));
    assert_eq!(set.source(), source);
}

#[test]
fn resolving_route_state_claims_only_the_winner() {
    let source = source_history();
    let mut set = SpeculationSet::new(
        &source,
        &[
            compacting("primary", "PRIMARY"),
            compacting("backup", "BACKUP"),
        ],
    );
    let resolved: RouteState = resolve_route_state(&mut set, 1).expect("winning route");

    assert_eq!(resolved.winner, 1);
    assert!(resolved.was_compacted);
    assert_eq!(
        resolved.compaction.expect("claimed rewrite").summary,
        "BACKUP"
    );
    assert!(
        resolved
            .messages
            .iter()
            .any(|message| message.get("role").and_then(Value::as_str) == Some("system"))
    );
    assert!(set.candidate(0).is_none(), "the loser was discarded");
    assert!(set.candidate(1).is_none(), "the claim is one-shot");
    assert!(
        resolve_route_state(&mut set, 1).is_none(),
        "the same set cannot be resolved twice"
    );
    assert_eq!(set.source(), source, "the shared source is untouched");
}

#[test]
fn rewrite_is_built_from_the_claimed_winner_not_the_source() {
    let source = source_history();
    let mut set = SpeculationSet::new(
        &source,
        &[
            compacting("primary", "PRIMARY"),
            compacting("backup", "BACKUP"),
        ],
    );
    let resolved = resolve_route_state(&mut set, 0).expect("primary resolved");
    let applied = resolved.compaction.expect("primary rewrite");
    let rewritten = rewritten_history(&source, &applied).expect("trusted rewrite");

    assert_eq!(
        rewritten.len(),
        7,
        "two systems + summary + four recent turns"
    );
    assert_eq!(rewritten[0], source[0]);
    assert_eq!(rewritten[1], source[1]);
    assert!(
        rewritten[2]
            .get("content")
            .and_then(Value::as_str)
            .is_some_and(|content| content.contains("PRIMARY"))
    );
    assert_eq!(rewritten[3], source[6]);
    assert!(
        !rewritten
            .iter()
            .any(|message| message.get("content").and_then(Value::as_str) == Some("turn-0"))
    );
    assert_eq!(source.len(), 10);
}

#[test]
fn an_unknown_winner_resolves_to_nothing() {
    let source = source_history();
    let mut set = SpeculationSet::new(&source, &[compacting("only", "SUMMARY")]);
    assert!(resolve_route_state(&mut set, 4).is_none());
    assert!(set.candidate(0).is_some(), "a failed call changes nothing");
}

// ─── T0520 — bounded replay, live subscribe, explicit identity ─────────────

#[test]
fn run_ids_are_non_empty_bounded_and_untrimmed() {
    assert!(RunId::parse("run-abc").is_some());
    assert!(RunId::parse("").is_none());
    assert!(RunId::parse("   ").is_none());
    assert!(RunId::parse(" run ").is_none());
    assert!(RunId::parse(&"x".repeat(MAX_RUN_ID_BYTES + 1)).is_none());
    assert!(RunId::parse(&"x".repeat(MAX_RUN_ID_BYTES)).is_some());
    assert_eq!(id("run-abc").as_str(), "run-abc");
    assert_eq!(id("run-abc").to_string(), "run-abc");
    assert_eq!(RUN_ID_HEADER, "X-Odysseus-Run-Id");
}

#[test]
fn replay_is_bounded_with_stable_sequence_numbers() {
    let mut buffer = ReplayBuffer::default();
    assert!(buffer.is_empty());
    for index in 0..(MAX_REPLAY_EVENTS + 5) {
        assert_eq!(
            buffer.push(format!("frame-{index}")),
            u64::try_from(index).expect("fits")
        );
    }
    assert_eq!(buffer.len(), MAX_REPLAY_EVENTS);
    assert_eq!(buffer.dropped(), 5);
    assert_eq!(
        buffer.next_seq(),
        u64::try_from(MAX_REPLAY_EVENTS + 5).expect("fits")
    );
    assert_eq!(
        buffer.oldest_seq(),
        Some(5),
        "the five oldest frames were evicted"
    );
    let replay = buffer.replay();
    assert_eq!(replay.first().map(String::as_str), Some("frame-5"));
    assert_eq!(replay.last().map(String::as_str), Some("frame-1028"));
    assert_eq!(buffer.replay_after(1_027).len(), 2);
    assert_eq!(buffer.replay_after(u64::MAX).len(), 0);
}

#[test]
fn detached_run_replays_then_follows_live_until_terminal() {
    let mut registry = RunRegistry::default();
    let run_id = id("live");
    registry.start("S", run_id.clone());
    registry.publish("S", "data: one\n\n".to_owned());
    registry.publish("S", "data: two\n\n".to_owned());

    let subscription = registry.subscribe("S").expect("live subscription");
    assert_eq!(subscription.run_id, run_id);
    assert_eq!(subscription.kind, SubscriptionKind::ReplayAndLive);
    assert!(subscription.is_live());
    assert_eq!(subscription.replay, ["data: one\n\n", "data: two\n\n"]);
    assert_eq!(subscription.next_seq, 2);
    assert_eq!(registry.run("S").expect("run").subscriber_count(), 1);

    registry.finish("S", RunStatus::Done);
    let terminal = registry.subscribe("S").expect("replay-only subscription");
    assert_eq!(terminal.kind, SubscriptionKind::ReplayOnly);
    assert!(!terminal.is_live());
}

#[test]
fn resume_and_stop_require_an_explicit_run_id() {
    let mut registry = RunRegistry::default();
    let run_id = id("explicit");
    registry.start("S", run_id.clone());

    assert_eq!(registry.resume("S", None), Err(RunError::MissingRunId));
    assert_eq!(registry.stop("S", None), Err(RunError::MissingRunId));
    assert_eq!(registry.status("S"), StreamStatus::Streaming);
    assert_eq!(registry.run("S").expect("run").subscriber_count(), 0);

    let stale = id("other");
    assert_eq!(registry.resume("S", Some(&stale)), Err(RunError::WrongRun));
    assert_eq!(registry.stop("S", Some(&stale)), Err(RunError::WrongRun));
    assert_eq!(registry.run_id("S"), Some(&run_id));
}

#[test]
fn resume_and_stop_address_the_exact_run() {
    let mut registry = RunRegistry::default();
    let old = id("old");
    let new = id("new");
    assert_eq!(
        registry.start("S", old.clone()),
        StartOutcome {
            run_id: old.clone(),
            replaced: None,
        }
    );
    assert_eq!(
        registry.start("S", new.clone()),
        StartOutcome {
            run_id: new.clone(),
            replaced: Some(old.clone()),
        }
    );
    assert_eq!(registry.status("S"), StreamStatus::Streaming);
    assert_eq!(registry.resume("S", Some(&old)), Err(RunError::WrongRun));
    assert_eq!(registry.stop("S", Some(&old)), Err(RunError::WrongRun));

    let resumed = registry.resume("S", Some(&new)).expect("current run");
    assert_eq!(resumed.run_id, new);
    assert_eq!(registry.stop("S", Some(&new)), Ok(StopOutcome::Cancelled));
    assert_eq!(
        registry.stop("S", Some(&new)),
        Ok(StopOutcome::AlreadyStopped)
    );
    assert_eq!(registry.resume("S", Some(&new)), Err(RunError::NotRunning));
    assert_eq!(registry.status("S"), StreamStatus::Terminal);
}

#[test]
fn release_is_identity_checked() {
    let mut registry = RunRegistry::default();
    let old = id("old");
    let new = id("new");
    registry.start("S", old.clone());
    registry.start("S", new.clone());
    assert!(
        !registry.release("S", &old),
        "a stale task cannot evict a new run"
    );
    assert_eq!(registry.run_id("S"), Some(&new));
    assert!(registry.release("S", &new));
    assert_eq!(registry.status("S"), StreamStatus::Absent);
    assert_eq!(registry.run_id("S"), None);
}

// ─── T0522 — four chat route contracts ─────────────────────────────────────

#[test]
fn four_chat_paths_pin_the_route_contract() {
    assert_eq!(CHAT_STREAM_PATH, "/api/chat/stream");
    assert_eq!(CHAT_RESUME_PATH, "/api/chat/resume/{session_id}");
    assert_eq!(CHAT_STOP_PATH, "/api/chat/stop/{session_id}");
    assert_eq!(CHAT_STATUS_PATH, "/api/chat/stream_status/{session_id}");
    assert_eq!(detach_kind(StreamMode::Single), DetachKind::Detached);
    assert_eq!(detach_kind(StreamMode::Compare), DetachKind::Attached);
    assert_eq!(attachment(StreamMode::Single), Attachment::Detached);
    assert_eq!(attachment(StreamMode::Compare), Attachment::Compare);
}

#[test]
fn stream_route_stamps_a_run_id_but_compare_stays_attached() {
    let mut registry = RunRegistry::default();
    let run_id = id("streamed");
    let outcome: ChatRouteOutcome = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Stream {
            session: "S".to_owned(),
            mode: StreamMode::Single,
            run_id: run_id.clone(),
        },
    )
    .expect("detached stream");
    assert!(matches!(outcome.kind, ChatRouteKind::Detached(_)));
    assert_eq!(outcome.run_id_header(), Some("streamed"));
    assert_eq!(outcome.headers, [(RUN_ID_HEADER, "streamed".to_owned())]);

    let mut compare_registry = RunRegistry::default();
    let compare = decide_chat_route(
        &mut compare_registry,
        ChatRouteRequest::Stream {
            session: "C".to_owned(),
            mode: StreamMode::Compare,
            run_id: id("compare"),
        },
    )
    .expect("attached compare stream");
    assert_eq!(compare.kind, ChatRouteKind::Attached);
    assert_eq!(compare.headers, Vec::new());
    assert_eq!(compare_registry.status("C"), StreamStatus::Absent);
}

#[test]
fn resume_replays_the_named_run_and_stamps_the_same_id() {
    let mut registry = RunRegistry::default();
    let run_id = id("replay-me");
    decide_chat_route(
        &mut registry,
        ChatRouteRequest::Stream {
            session: "S".to_owned(),
            mode: StreamMode::Single,
            run_id: run_id.clone(),
        },
    )
    .expect("stream");
    registry.publish("S", "data: first\n\n".to_owned());
    registry.publish("S", "data: second\n\n".to_owned());

    let resumed = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Resume {
            session: "S".to_owned(),
            run_id: Some(run_id.clone()),
        },
    )
    .expect("resume");
    assert_eq!(resumed.run_id_header(), Some("replay-me"));
    let replay = match resumed.kind {
        ChatRouteKind::Resumed(subscription) => subscription.replay,
        other => unreachable!("resume must resume, got {other:?}"),
    };
    assert_eq!(replay, ["data: first\n\n", "data: second\n\n"]);
}

#[test]
fn resume_stop_and_status_never_select_a_newest_run_implicitly() {
    let mut registry = RunRegistry::default();
    let old = id("old");
    let new = id("new");
    registry.start("S", old.clone());
    registry.start("S", new.clone());
    registry.publish("S", "data: from-new\n\n".to_owned());

    for request in [
        ChatRouteRequest::Resume {
            session: "S".to_owned(),
            run_id: None,
        },
        ChatRouteRequest::Stop {
            session: "S".to_owned(),
            run_id: None,
        },
    ] {
        assert_eq!(
            decide_chat_route(&mut registry, request),
            Err(RunError::MissingRunId),
            "a missing header is never a selection of the newest run"
        );
    }
    assert_eq!(registry.status("S"), StreamStatus::Streaming);

    let status = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Status {
            session: "S".to_owned(),
        },
    )
    .expect("active status");
    assert_eq!(status.kind, ChatRouteKind::Status(StreamStatus::Streaming));
    assert_eq!(status.headers, Vec::new());

    let missing = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Status {
            session: "unknown".to_owned(),
        },
    );
    assert_eq!(missing, Err(RunError::NoRun));
}

// ─── T0523 — cancellation on disconnect ────────────────────────────────────

#[test]
fn attached_disconnect_cancels_pending_tools_and_saves_partial() {
    let plan = plan_teardown(
        DisconnectSignal::ClientGone,
        Attachment::Attached,
        &pending_tools(),
    );
    assert_eq!(
        plan.cancelled_tools(),
        ["bash-1", "fetch-3"],
        "finished tools must not be cancelled"
    );
    assert_eq!(
        plan.steps,
        [
            TeardownStep::CancelTool("bash-1".to_owned()),
            TeardownStep::CancelTool("fetch-3".to_owned()),
            TeardownStep::SavePartial,
            TeardownStep::DropSubscriber,
            TeardownStep::FinishRun,
            TeardownStep::ReleaseRunId,
        ]
    );
    assert!(plan.releases_identity());
}

#[test]
fn compare_disconnect_also_cancels_pending_tools() {
    let plan = plan_teardown(
        DisconnectSignal::ClientGone,
        attachment(StreamMode::Compare),
        &pending_tools(),
    );
    assert_eq!(plan.cancelled_tools(), ["bash-1", "fetch-3"]);
    assert!(plan.steps.contains(&TeardownStep::SavePartial));
    assert!(plan.releases_identity());
}

#[test]
fn detached_disconnect_drops_only_the_subscriber() {
    let plan = plan_teardown(
        DisconnectSignal::ClientGone,
        Attachment::Detached,
        &pending_tools(),
    );
    assert_eq!(plan.steps, [TeardownStep::DropSubscriber]);
    assert_eq!(plan.cancelled_tools(), Vec::<&str>::new());
    assert!(!plan.releases_identity());

    let mut registry = RunRegistry::default();
    let run_id = id("survives");
    registry.start("S", run_id.clone());
    let _ = registry.subscribe("S");
    let _ = registry.subscribe("S");
    assert!(!apply_teardown(&mut registry, "S", &run_id, &plan));
    let run = registry.run("S").expect("the run survives disconnect");
    assert_eq!(run.subscriber_count(), 1);
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(registry.run_id("S"), Some(&run_id));
}

#[test]
fn server_stop_cancels_tools_even_for_a_detached_run() {
    let plan = plan_teardown(
        DisconnectSignal::ServerStop,
        Attachment::Detached,
        &pending_tools(),
    );
    assert_eq!(plan.cancelled_tools(), ["bash-1", "fetch-3"]);
    assert_eq!(
        plan.steps,
        [
            TeardownStep::CancelTool("bash-1".to_owned()),
            TeardownStep::CancelTool("fetch-3".to_owned()),
            TeardownStep::SavePartial,
            TeardownStep::DropSubscriber,
            TeardownStep::FinishRun,
            TeardownStep::ReleaseRunId,
        ]
    );
}

#[test]
fn normal_completion_has_no_teardown_actions() {
    let plan = plan_teardown(
        DisconnectSignal::Completed,
        Attachment::Attached,
        &pending_tools(),
    );
    assert_eq!(plan.steps, Vec::new());
    assert_eq!(plan.cancelled_tools(), Vec::<&str>::new());
}

#[test]
fn a_stale_teardown_cannot_touch_a_superseding_run() {
    let mut registry = RunRegistry::default();
    let old = id("old");
    let new = id("new");
    registry.start("S", old.clone());
    registry.start("S", new.clone());
    let _ = registry.subscribe("S");
    let plan = plan_teardown(DisconnectSignal::ServerStop, Attachment::Detached, &[]);

    assert!(!apply_teardown(&mut registry, "S", &old, &plan));
    let run = registry.run("S").expect("the newer run is untouched");
    assert_eq!(run.run_id, new);
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(run.subscriber_count(), 1);

    assert!(apply_teardown(&mut registry, "S", &new, &plan));
    assert_eq!(registry.status("S"), StreamStatus::Absent);
}

// ─── T0534 — Group B aggregate gate ────────────────────────────────────────

fn good_frames() -> Vec<loop_more::WireFrame> {
    vec![
        frame(&StreamEvent::Delta(DeltaEvent {
            delta: "hello".to_owned(),
            ..Default::default()
        })),
        frame(&StreamEvent::ToolStart(ToolStartEvent {
            tool: "bash".to_owned(),
            command: "ls".to_owned(),
            ..Default::default()
        })),
        tool_output_frame(&[("tool", "bash".to_owned()), ("output", "ok".to_owned())]),
        frame(&StreamEvent::AgentStep(AgentStepEvent {
            round: 2,
            teacher: None,
        })),
        metrics_frame(&[("rounds", "2".to_owned())]),
        frame(&StreamEvent::Done),
    ]
}

#[test]
fn group_b_wire_bytes_are_literal_and_exact() {
    let frames = good_frames();
    assert_eq!(frames[0].bytes, "data: {\"delta\": \"hello\"}\n\n");
    assert_eq!(frames[0].kind, FrameKind::Delta);
    assert_eq!(
        frames[1].bytes,
        "data: {\"type\": \"tool_start\", \"tool\": \"bash\", \"command\": \"ls\"}\n\n"
    );
    assert_eq!(frames[1].kind, FrameKind::ToolStart);
    assert_eq!(
        frames[2].bytes,
        "data: {\"type\": \"tool_output\", \"tool\": \"bash\", \"output\": \"ok\"}\n\n"
    );
    assert_eq!(frames[2].kind, FrameKind::ToolOutput);
    assert_eq!(
        frames[3].bytes,
        "data: {\"type\": \"agent_step\", \"round\": 2}\n\n"
    );
    assert_eq!(
        frames[4].bytes,
        "data: {\"type\": \"metrics\", \"data\": {\"rounds\": \"2\"}}\n\n"
    );
    assert_eq!(frames[4].kind, FrameKind::Metrics);
    assert_eq!(frames[5].bytes, "data: [DONE]\n\n");
    assert_eq!(frames[5].kind, FrameKind::Done);
    assert_eq!(heartbeat(1).bytes, ": heartbeat 1\n\n");
    assert_eq!(heartbeat(1).kind, FrameKind::Comment);
    assert_eq!(
        error_frame("Upstream timeout", 504).bytes,
        "event: error\ndata: {\"error\": \"Upstream timeout\", \"status\": 504, \"fallback_eligible\": false}\n\n"
    );
}

#[test]
fn group_b_rejects_every_broken_sequence() {
    let frames = good_frames();
    assert!(valid_sequence(&frames));

    let mut no_done = frames.clone();
    no_done.pop();
    assert!(!valid_sequence(&no_done), "a stream without [DONE]");

    let mut two_done = frames.clone();
    two_done.push(frames[5].clone());
    assert!(!valid_sequence(&two_done), "two terminal frames");

    let mut trailing = frames.clone();
    trailing.push(frames[0].clone());
    assert!(!valid_sequence(&trailing), "a frame after [DONE]");

    let mut unpaired = frames.clone();
    unpaired.remove(2);
    assert!(!valid_sequence(&unpaired), "a tool output without a start");

    let mut late_tool = frames.clone();
    late_tool.swap(2, 4);
    assert!(!valid_sequence(&late_tool), "a tool output after metrics");

    let mut early_error = frames.clone();
    early_error.insert(1, error_frame("Upstream timeout", 504));
    assert!(!valid_sequence(&early_error), "an error inside the stream");

    assert!(!valid_sequence(&[]));
}

#[test]
fn group_b_route_replay_and_teardown_compose() {
    let frames = good_frames();
    let mut registry = RunRegistry::default();
    let run_id = id("group-b");
    let outcome = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Stream {
            session: "B".to_owned(),
            mode: StreamMode::Single,
            run_id: run_id.clone(),
        },
    )
    .expect("detached stream");
    assert_eq!(outcome.run_id_header(), Some("group-b"));

    for frame in &frames {
        registry.publish("B", frame.bytes.clone());
    }
    assert_eq!(registry.run("B").expect("run").replay().len(), frames.len());

    let resumed = decide_chat_route(
        &mut registry,
        ChatRouteRequest::Resume {
            session: "B".to_owned(),
            run_id: Some(run_id.clone()),
        },
    )
    .expect("reconnect");
    let replayed = match resumed.kind {
        ChatRouteKind::Resumed(subscription) => subscription.replay,
        other => unreachable!("expected a resume, got {other:?}"),
    };
    assert_eq!(
        replayed,
        frames
            .iter()
            .map(|frame| frame.bytes.clone())
            .collect::<Vec<_>>()
    );
    let replayed_with_kinds: Vec<loop_more::WireFrame> = frames
        .iter()
        .zip(replayed.iter())
        .map(|(frame, bytes)| loop_more::WireFrame {
            bytes: bytes.clone(),
            kind: frame.kind,
        })
        .collect();
    assert!(valid_sequence(&replayed_with_kinds));

    let disconnect = plan_teardown(DisconnectSignal::ClientGone, Attachment::Detached, &[]);
    assert!(!apply_teardown(&mut registry, "B", &run_id, &disconnect));
    assert_eq!(registry.run_id("B"), Some(&run_id));
    assert_eq!(
        registry.stop("B", Some(&run_id)),
        Ok(StopOutcome::Cancelled)
    );
}

// ─── T0535 — Group C aggregate gate ────────────────────────────────────────

#[test]
fn group_c_gate_every_fallback_decision_holds() {
    assert_eq!(
        FALLBACK_STATUSES,
        [408, 425, 429, 500, 502, 503, 504, 507, 508, 529]
    );
    for status in FALLBACK_STATUSES {
        assert_eq!(
            fallback_allowed(Some(status), None),
            Eligibility::Eligible,
            "status {status}"
        );
    }
    for status in [None, Some(0), Some(200), Some(404), Some(418), Some(599)] {
        assert_eq!(
            fallback_allowed(status, None),
            Eligibility::Ineligible,
            "status {status:?}"
        );
    }
    assert_eq!(
        fallback_allowed(Some(200), Some(true)),
        Eligibility::Eligible
    );
    assert_eq!(
        fallback_allowed(Some(503), Some(false)),
        Eligibility::Ineligible
    );
    assert_eq!(fallback_allowed(None, Some(true)), Eligibility::Eligible);
    assert_eq!(fallback_allowed(None, Some(false)), Eligibility::Ineligible);

    let chain = dedupe_candidates(&[
        RouteCandidate {
            endpoint: "primary".to_owned(),
            model: "m".to_owned(),
        },
        RouteCandidate {
            endpoint: "backup".to_owned(),
            model: "m".to_owned(),
        },
        RouteCandidate {
            endpoint: "primary".to_owned(),
            model: "other".to_owned(),
        },
        RouteCandidate {
            endpoint: "backup".to_owned(),
            model: "m".to_owned(),
        },
    ]);
    assert_eq!(chain.len(), 3);
    assert_eq!(chain[0].endpoint, "primary");
    assert_eq!(chain[1].endpoint, "backup");
    assert_eq!(chain[2].model, "other");

    let mut state = CommitState::Uncommitted;
    state = observe_commit(state, 0, false);
    assert_eq!(state, CommitState::Uncommitted);
    state = observe_commit(state, 0, true);
    assert_eq!(state, CommitState::Committed(0));
    state = observe_commit(state, 1, true);
    assert_eq!(state, CommitState::Committed(0), "commit is irrevocable");
    assert!(!needs_notice(state));
    assert!(needs_notice(observe_commit(
        CommitState::Uncommitted,
        1,
        true
    )));
    assert!(!needs_notice(CommitState::Uncommitted));
}

#[test]
fn fallback_notice_is_byte_exact() {
    assert_eq!(
        notice_frame("selected", "backup", 1),
        concat!(
            "data: {\"type\": \"fallback\", \"selected_model\": \"selected\", ",
            "\"answered_by\": \"backup\", \"selected_endpoint_id\": null, ",
            "\"selected_endpoint_label\": null, \"selected_endpoint_cost_tracked\": null, ",
            "\"answered_by_endpoint_id\": null, \"answered_by_endpoint_label\": null, ",
            "\"answered_by_endpoint_cost_tracked\": null, \"candidate_index\": 1, ",
            "\"reason\": \"\", \"failures\": []}\n\n"
        )
    );
}

#[test]
fn fallback_route_state_composes_with_the_ordered_loop() {
    let source = source_history();
    let mut set = SpeculationSet::new(
        &source,
        &[
            compacting("primary", "PRIMARY"),
            compacting("backup", "BACKUP"),
        ],
    );
    let resolved = resolve_route_state(&mut set, 1).expect("fallback state");
    assert_eq!(
        resolved.compaction.expect("backup rewrite").summary,
        "BACKUP"
    );

    let classification = classification();
    let selection = selection();
    let plan = plan_loop(
        security(),
        &LoopInputs {
            route: RouteChoice::Fallback(resolved.winner),
            ..plan_inputs(&classification, &selection, 1)
        },
    );
    assert!(plan.is_ordered());
    assert_eq!(
        plan.phases[3],
        LoopPhase::RouteState(RouteChoice::Fallback(1))
    );
    assert_eq!(plan.phases[0].rank(), 0);
}

#[test]
fn fallback_stubs_fail_the_gate() {
    // A stub returning Eligible for everything fails the ineligible rows.
    assert_eq!(fallback_allowed(None, None), Eligibility::Ineligible);
    assert_eq!(
        fallback_allowed(Some(599), Some(false)),
        Eligibility::Ineligible
    );
    assert_eq!(
        fallback_allowed(Some(599), Some(true)),
        Eligibility::Eligible
    );
    // A stub that always commits candidate 0 fails this.
    assert_eq!(
        observe_commit(CommitState::Uncommitted, 2, true),
        CommitState::Committed(2)
    );
    assert!(needs_notice(CommitState::Committed(2)));
    // A stub that never emits a notice frame fails this.
    assert!(notice_frame("s", "b", 1).starts_with("data: {\"type\": \"fallback\", "));
}
