//! Behavioural tests for the pure scheduler policies in
//! `odysseus_services::task_policy`.
//!
//! Every value here is a constant: no clock is read, no task is spawned, no
//! sleep is taken. The tests are deliberately written so a stubbed or
//! simplified policy fails them — exact clamp bounds, the exact 900 s
//! foreground deferral, one-at-a-time admission, the 10-link cycle boundary,
//! the fifth-event threshold and the advanced `next_run` on failure are all
//! asserted directly.

use odysseus_services::task_policy::{
    ActionEffect, ActionRegistry, Admission, ChainDecision, ChainGraph, ChainLink, ChainRefusal,
    DEFAULT_SLEEP_SECS, DueAction, EventAction, EventCounter, FOREGROUND_DEFER_SECS,
    FailureTransition, ForegroundActivity, LoopPhase, LoopScheduler, MAX_CHAIN_DEPTH,
    MAX_SLEEP_SECS, MIN_SLEEP_SECS, ModelSlotState, RegistryError, RunStatus, STARTUP_GRACE_SECS,
    TaskInstant, TaskState, TriggerKind, adaptive_sleep, detect_cycle, due_scan, due_task_decision,
    event_decision, failure_transition, sleep_for_next, startup_grace_elapsed, validate_chain,
};

fn at(secs: i64) -> TaskInstant {
    TaskInstant::from_epoch_secs(secs)
}

// ─── T1402 ──────────────────────────────────────────────────────────────────

#[test]
fn adaptive_sleep_clamps_to_exactly_one_and_sixty() {
    assert_eq!(adaptive_sleep(-100.0), MIN_SLEEP_SECS);
    assert_eq!(adaptive_sleep(-0.001), MIN_SLEEP_SECS);
    assert_eq!(adaptive_sleep(0.0), MIN_SLEEP_SECS);
    assert_eq!(adaptive_sleep(1.0), MIN_SLEEP_SECS);
    assert_eq!(adaptive_sleep(1.000_1), 1.000_1);
    assert_eq!(adaptive_sleep(17.5), 17.5);
    assert_eq!(adaptive_sleep(59.999), 59.999);
    assert_eq!(adaptive_sleep(60.0), MAX_SLEEP_SECS);
    assert_eq!(adaptive_sleep(3600.0), MAX_SLEEP_SECS);
    assert_eq!(adaptive_sleep(f64::INFINITY), MAX_SLEEP_SECS);
    assert_eq!(adaptive_sleep(f64::NEG_INFINITY), MIN_SLEEP_SECS);
    // Python's `min(60.0, nan)` is 60.0, so NaN must not propagate and spin.
    assert_eq!(adaptive_sleep(f64::NAN), MAX_SLEEP_SECS);
}

#[test]
fn sleep_for_next_uses_the_default_without_a_next_run() {
    assert_eq!(sleep_for_next(None), DEFAULT_SLEEP_SECS);
    assert_eq!(sleep_for_next(Some(0.0)), MIN_SLEEP_SECS);
    assert_eq!(sleep_for_next(Some(12.0)), 12.0);
    assert_eq!(sleep_for_next(Some(120.0)), MAX_SLEEP_SECS);
}

#[test]
fn startup_grace_is_exactly_ten_seconds() {
    assert_eq!(STARTUP_GRACE_SECS, 10.0);
    assert!(!startup_grace_elapsed(0.0));
    assert!(!startup_grace_elapsed(9.0));
    assert!(!startup_grace_elapsed(9.999_999));
    assert!(startup_grace_elapsed(10.0));
    assert!(startup_grace_elapsed(10.000_001));
}

#[test]
fn loop_scheduler_ignores_next_run_during_the_grace() {
    let grace = LoopScheduler::new();
    assert_eq!(grace.phase, LoopPhase::StartupGrace);
    assert_eq!(grace.sleep_secs(None), STARTUP_GRACE_SECS);
    assert_eq!(grace.sleep_secs(Some(0.0)), STARTUP_GRACE_SECS);
    assert_eq!(grace.sleep_secs(Some(3600.0)), STARTUP_GRACE_SECS);

    let running = grace.ready();
    assert_eq!(running.phase, LoopPhase::Running);
    assert_eq!(running.sleep_secs(None), DEFAULT_SLEEP_SECS);
    assert_eq!(running.sleep_secs(Some(0.25)), MIN_SLEEP_SECS);
    assert_eq!(running.sleep_secs(Some(4.0)), 4.0);
    assert_eq!(running.sleep_secs(Some(75.0)), MAX_SLEEP_SECS);
}

// ─── T1403 ──────────────────────────────────────────────────────────────────

#[test]
fn foreground_activity_defers_by_exactly_fifteen_minutes_and_skips() {
    assert_eq!(FOREGROUND_DEFER_SECS, 900);
    let now = at(1_800_000);
    let decision = due_task_decision(ForegroundActivity::Active, now);
    assert_eq!(
        decision,
        DueAction::Skip {
            next_run: at(1_800_900),
        }
    );
    if let DueAction::Skip { next_run } = decision {
        assert_eq!(next_run.epoch_secs() - now.epoch_secs(), 900);
    }
}

#[test]
fn an_idle_foreground_dispatches_the_due_task() {
    assert_eq!(
        due_task_decision(ForegroundActivity::Idle, at(42)),
        DueAction::Run
    );
}

#[test]
fn foreground_scan_skips_every_due_task() {
    let now = at(500_000);
    let due = ["alpha", "beta", "gamma"];

    let skipped = due_scan(ForegroundActivity::Active, &due, now);
    assert_eq!(skipped.dispatch, [] as [&str; 0]);
    assert_eq!(
        skipped.deferred,
        vec![
            ("alpha", at(500_900)),
            ("beta", at(500_900)),
            ("gamma", at(500_900)),
        ]
    );

    let run = due_scan(ForegroundActivity::Idle, &due, now);
    assert_eq!(run.dispatch, vec!["alpha", "beta", "gamma"]);
    assert_eq!(run.deferred, [] as [(&str, TaskInstant); 0]);
}

// ─── T1404 / T1405 ──────────────────────────────────────────────────────────

#[test]
fn exactly_one_model_task_can_be_admitted_at_a_time() {
    let mut slot = ModelSlotState::default();
    assert_eq!(slot, ModelSlotState::Free);

    let first = slot.admit();
    assert_eq!(slot, ModelSlotState::Occupied);
    assert!(matches!(first, Admission::Start(_)));

    // The second task cannot get a permit: there is no running state for it.
    assert_eq!(slot.admit(), Admission::Queue);
    assert_eq!(slot, ModelSlotState::Occupied);

    slot.release();
    assert_eq!(slot, ModelSlotState::Free);
    assert!(matches!(slot.admit(), Admission::Start(_)));
}

#[test]
fn a_running_run_requires_a_queued_run_and_a_permit() {
    let mut slot = ModelSlotState::default();
    let queued = odysseus_services::task_policy::QueuedRun::new("run-7", "task-3");
    assert_eq!(queued.run_id, "run-7");
    assert_eq!(queued.task_id, "task-3");

    let admission = slot.admit();
    assert!(matches!(admission, Admission::Start(_)));
    let Admission::Start(permit) = admission else {
        return;
    };
    let running = queued.start(permit);
    assert_eq!(running.run_id(), "run-7");
    assert_eq!(running.task_id(), "task-3");

    // Only a running run can finish; the queued type has no such method.
    let finished = running.finish();
    assert_eq!(finished.run_id, "run-7");
    assert_eq!(finished.task_id, "task-3");

    slot.release();
}

// ─── T1407 ──────────────────────────────────────────────────────────────────

#[test]
fn failure_advances_next_run_even_though_the_run_failed() {
    let now = at(9_000_000);
    let task = TaskState {
        trigger: TriggerKind::Schedule,
        next_run: Some(at(8_999_000)), // a stale, already-past deadline
    };
    assert!(task.next_run.is_some_and(|old| old.is_before(now)));

    let transition = failure_transition(true, &task, now, Some(at(9_003_600)));
    assert_eq!(
        transition,
        FailureTransition {
            run_status: RunStatus::Error,
            next_run: Some(at(9_003_600)),
        }
    );
    assert!(transition.next_run.is_some_and(|next| !next.is_before(now)));
}

#[test]
fn failed_commit_falls_back_to_a_five_minute_stall_and_aborts() {
    let now = at(2_000_000);
    let task = TaskState {
        trigger: TriggerKind::Schedule,
        next_run: Some(at(1_999_000)),
    };
    let transition = failure_transition(false, &task, now, None);
    assert_eq!(
        transition,
        FailureTransition {
            run_status: RunStatus::Aborted,
            next_run: Some(at(2_000_300)),
        }
    );
    assert!(transition.next_run.is_some_and(|next| !next.is_before(now)));
}

#[test]
fn non_scheduled_failures_do_not_set_next_run() {
    let now = at(100);
    for trigger in [TriggerKind::Event, TriggerKind::Webhook] {
        let task = TaskState {
            trigger,
            next_run: None,
        };
        assert_eq!(
            failure_transition(true, &task, now, Some(at(200))),
            FailureTransition {
                run_status: RunStatus::Error,
                next_run: None,
            }
        );
        assert_eq!(
            failure_transition(false, &task, now, Some(at(200))),
            FailureTransition {
                run_status: RunStatus::Aborted,
                next_run: None,
            }
        );
    }
}

// ─── T1411 ──────────────────────────────────────────────────────────────────

fn chain(links: &[(&str, Option<&str>)], owner: &str) -> ChainGraph {
    links
        .iter()
        .map(|(id, next)| {
            (
                (*id).to_owned(),
                ChainLink {
                    owner: owner.to_owned(),
                    next: next.map(str::to_owned),
                },
            )
        })
        .collect()
}

#[test]
fn self_and_two_node_cycles_are_refused() {
    let self_loop = chain(&[("a", Some("a"))], "alice");
    assert_eq!(
        validate_chain("alice", "a", &self_loop),
        ChainDecision::Refused(ChainRefusal::Cycle)
    );
    assert!(detect_cycle("a", "alice", &self_loop));

    let two_cycle = chain(&[("a", Some("b")), ("b", Some("a"))], "alice");
    assert_eq!(
        validate_chain("alice", "a", &two_cycle),
        ChainDecision::Refused(ChainRefusal::Cycle)
    );
}

#[test]
fn a_chain_ending_within_ten_links_is_allowed() {
    assert_eq!(MAX_CHAIN_DEPTH, 10);
    let links: Vec<(String, Option<String>)> = (0..10)
        .map(|index| {
            let id = format!("t{index}");
            let next = (index + 1 < 10).then(|| format!("t{}", index + 1));
            (id, next)
        })
        .collect();
    let graph: ChainGraph = links
        .into_iter()
        .map(|(id, next)| {
            (
                id,
                ChainLink {
                    owner: "alice".to_owned(),
                    next,
                },
            )
        })
        .collect();

    assert_eq!(
        validate_chain("alice", "t0", &graph),
        ChainDecision::Allowed
    );
    assert!(!detect_cycle("t0", "alice", &graph));
}

#[test]
fn a_chain_longer_than_ten_links_is_refused() {
    let links: Vec<(String, Option<String>)> = (0..11)
        .map(|index| {
            let id = format!("t{index}");
            let next = (index + 1 < 11).then(|| format!("t{}", index + 1));
            (id, next)
        })
        .collect();
    let graph: ChainGraph = links
        .into_iter()
        .map(|(id, next)| {
            (
                id,
                ChainLink {
                    owner: "alice".to_owned(),
                    next,
                },
            )
        })
        .collect();

    assert_eq!(
        validate_chain("alice", "t0", &graph),
        ChainDecision::Refused(ChainRefusal::Cycle)
    );
    assert!(detect_cycle("t0", "alice", &graph));
    // The final link is fine as a starting point: from there the chain ends.
    assert_eq!(
        validate_chain("alice", "t10", &graph),
        ChainDecision::Allowed
    );
}

#[test]
fn cross_owner_chains_are_refused_at_any_depth() {
    let mut graph = chain(&[("a", Some("b")), ("b", None)], "alice");
    graph.insert(
        "foreign".to_owned(),
        ChainLink {
            owner: "bob".to_owned(),
            next: None,
        },
    );

    assert_eq!(
        validate_chain("alice", "foreign", &graph),
        ChainDecision::Refused(ChainRefusal::CrossOwner)
    );

    let mut mixed = graph.clone();
    if let Some(link) = mixed.get_mut("b") {
        link.owner = "bob".to_owned();
    }
    assert!(detect_cycle("a", "alice", &mixed));
    assert_eq!(
        validate_chain("alice", "a", &mixed),
        ChainDecision::Refused(ChainRefusal::Cycle)
    );
}

#[test]
fn a_missing_chain_target_is_refused() {
    let graph = chain(&[("a", Some("missing"))], "alice");
    assert_eq!(
        validate_chain("alice", "missing", &graph),
        ChainDecision::Refused(ChainRefusal::Missing)
    );
    // A broken link encountered mid-walk ends the walk without a cycle.
    assert!(!detect_cycle("a", "alice", &graph));
}

// ─── T1412 ──────────────────────────────────────────────────────────────────

#[test]
fn event_counter_fires_on_the_fifth_event_and_persists_now() {
    let now = at(7_777_777);
    let mut counter = EventCounter::new(5);
    for expected in 1..=4 {
        assert_eq!(counter.record(now), EventAction::Wait);
        assert_eq!(counter.count(), expected);
    }
    // `next_run` is carried in the Fire decision: the caller commits it before
    // handing the task to the in-memory scheduler.
    assert_eq!(counter.record(now), EventAction::Fire { next_run: now });
    assert_eq!(counter.count(), 0);
}

#[test]
fn event_threshold_defaults_to_one() {
    let now = at(99);
    assert_eq!(
        event_decision(0, 0, now),
        odysseus_services::task_policy::EventDecision {
            action: EventAction::Fire { next_run: now },
            counter_after: 0,
        }
    );
    let mut counter = EventCounter::new(1);
    assert_eq!(counter.record(now), EventAction::Fire { next_run: now });
}

#[test]
fn event_counter_saturates_instead_of_overflowing() {
    let now = at(1);
    let decision = event_decision(u64::MAX, u64::MAX, now);
    assert_eq!(decision.action, EventAction::Fire { next_run: now });
    assert_eq!(decision.counter_after, 0);
}

// ─── T1413 ──────────────────────────────────────────────────────────────────

#[test]
fn builtin_registry_contains_the_canonical_actions() {
    let registry = ActionRegistry::builtins();
    assert_eq!(registry.len(), 18);
    assert!(!registry.is_empty());
    assert_eq!(registry.iter().count(), 18);

    // Python's action_tidy_documents always returns (result, True) — it never
    // raises TaskNoop, so a successful tidy must be Work, not a skipped run.
    let tidy = registry.get("tidy_documents").expect("registered action");
    assert_eq!(tidy.effect, ActionEffect::Work);
    assert!(!tidy.model_backed);

    // Every no-work path in Python's action_extract_email_events raises
    // TaskNoop (builtin_actions.py:1551,1557,1561), so it is Noop even though
    // it is model-backed and does real work when there IS new mail.
    let extract = registry
        .get("extract_email_events")
        .expect("registered action");
    assert_eq!(extract.effect, ActionEffect::Noop);
    assert!(extract.model_backed);

    let audit = registry.get("audit_skills").expect("registered action");
    assert_eq!(
        audit.effect,
        ActionEffect::Defer {
            delay_secs: 20 * 60
        }
    );
    assert!(audit.model_backed);

    assert!(registry.get("ping_notes").is_none());
    assert!(registry.get("ping_events").is_none());
}

#[test]
fn duplicate_registration_is_refused_without_replacing_the_entry() {
    let mut registry = ActionRegistry::new();
    let original = odysseus_services::task_policy::BuiltinAction {
        name: "custom",
        effect: ActionEffect::Noop,
        model_backed: false,
    };
    registry.register(original).expect("first registration");

    let duplicate = odysseus_services::task_policy::BuiltinAction {
        name: "custom",
        effect: ActionEffect::Work,
        model_backed: true,
    };
    assert_eq!(
        registry.register(duplicate),
        Err(RegistryError::Duplicate("custom".to_owned()))
    );
    assert_eq!(registry.len(), 1);
    assert_eq!(
        registry.get("custom").map(|action| action.effect),
        Some(ActionEffect::Noop)
    );
}

#[test]
fn noop_and_deferred_are_distinct_control_flow_effects() {
    let mut registry = ActionRegistry::new();
    assert!(registry.is_empty());
    registry
        .register(odysseus_services::task_policy::BuiltinAction {
            name: "deferred",
            effect: ActionEffect::Defer { delay_secs: 1_200 },
            model_backed: false,
        })
        .expect("registration");
    assert_ne!(
        ActionEffect::Noop,
        ActionEffect::Defer { delay_secs: 1_200 }
    );
    assert_eq!(
        registry.get("deferred").map(|action| action.effect),
        Some(ActionEffect::Defer { delay_secs: 1_200 })
    );
}
