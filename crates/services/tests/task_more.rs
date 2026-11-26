//! Mutation-verifying tests for the pure decisions in
//! `odysseus_services::task_more`.
//!
//! Every input here is a constant: the module reads no clock and performs no
//! IO, so the tests are deterministic and order-independent. Each test pins a
//! security or correctness boundary tightly enough that simplifying the
//! implementation fails it (an inclusive checkpoint, a lazy follow-up marker,
//! a 401 on token mismatch, a panic on `9am`, a second model permit, or a
//! draft that silently carries an id/`next_run`).

use std::mem::size_of;

use odysseus_services::{
    task_more::{
        ASSISTANT_SENTINEL_OWNERS, AdmissionRefused, AssistantDedupePlan, AssistantRow,
        AssistantSelection, CheckInTask, DraftFields, DraftParse, DraftTaskType, FollowUpAttempt,
        FollowUpDecision, MalformedTime, ModelSlot, OutputTarget, OwnerPrivilege,
        RequiredPrivilege, RestartCheckpoint, RestartDue, ScheduleKind, ScheduledTime,
        TimeDecision, WebhookCandidate, WebhookDecision, WebhookRunState, WebhookTaskStatus,
        WebhookToken, assistant_owner_allowed, dedupe_default_assistants, select_default_assistant,
    },
    task_policy::TaskInstant,
};

fn at(secs: i64) -> TaskInstant {
    TaskInstant::from_epoch_secs(secs)
}

fn sample_fields() -> DraftFields {
    DraftFields {
        description: "every weekday at 7am research the top AI news and summarize it".into(),
        task_type: Some("research".into()),
        name: Some("  AI News Digest  ".into()),
        prompt: Some("  Research the top AI news and summarize it.  ".into()),
        schedule: Some("weekly".into()),
        scheduled_time: Some(" 07:00 ".into()),
        scheduled_day: Some(0),
        scheduled_date: Some("   ".into()),
        cron_expression: Some("unused".into()),
        output_target: Some("email".into()),
    }
}

fn webhook_candidate(token: &str) -> WebhookCandidate {
    WebhookCandidate {
        token: WebhookToken::new(token),
        status: WebhookTaskStatus::Active,
        privilege: RequiredPrivilege::Admin,
        owner: OwnerPrivilege::Admin,
        action: "shell_exec".into(),
        run_state: WebhookRunState::Idle,
    }
}

// ─── T1416 — parse returns a draft, never a live task ───────────────────────

#[test]
fn a_draft_has_no_id_or_next_run() {
    // Constructing the type with exactly the form fields fails to compile if a
    // live-task field (id, next_run, status, owner) is ever added to it.
    let draft = odysseus_services::task_more::TaskDraft {
        task_type: DraftTaskType::Llm,
        name: None,
        prompt: "summarize the inbox".into(),
        schedule: ScheduleKind::Daily,
        scheduled_time: Some(ScheduledTime::parse("09:00").unwrap()),
        scheduled_day: None,
        scheduled_date: None,
        cron_expression: None,
        output_target: OutputTarget::Session,
    };
    assert_eq!(draft.trigger_type(), "schedule");

    // A per-value layout ceiling catches a future id/next_run field even at a
    // call site that fills it from a default. A draft is a small form payload.
    assert!(size_of::<odysseus_services::task_more::TaskDraft>() <= 120);
    // The wall-clock time is two bytes, not a computed dispatch instant.
    assert_eq!(size_of::<ScheduledTime>(), 2);
}

#[test]
fn parsing_a_description_produces_only_a_reviewable_draft() {
    let parsed = odysseus_services::task_more::parse_draft(&sample_fields());
    let draft = parsed.as_draft().expect("a draft was produced");
    assert_eq!(draft.task_type, DraftTaskType::Research);
    assert_eq!(draft.name.as_deref(), Some("AI News Digest"));
    assert_eq!(draft.prompt, "Research the top AI news and summarize it.");
    assert_eq!(draft.schedule, ScheduleKind::Weekly);
    assert_eq!(
        draft.scheduled_time,
        Some(ScheduledTime::parse("07:00").unwrap())
    );
    assert_eq!(draft.scheduled_day, Some(0));
    assert_eq!(draft.output_target, OutputTarget::Email);
    // Whitespace-only and unused fields are dropped; the draft never carries
    // an id or a next_run because its type has nowhere to put them.
    assert_eq!(draft.scheduled_date, None);
    assert_eq!(draft.cron_expression.as_deref(), Some("unused"));
}

#[test]
fn parse_whitelists_unknown_values_to_python_defaults() {
    let mut fields = sample_fields();
    fields.task_type = Some("shell_exec".into());
    fields.schedule = Some("hourly".into());
    fields.output_target = Some("webhook".into());
    fields.name = Some("   ".into());
    fields.scheduled_day = Some(-4);
    let draft = odysseus_services::task_more::parse_draft(&fields)
        .as_draft()
        .expect("a draft was produced")
        .clone();
    assert_eq!(draft.task_type, DraftTaskType::Llm);
    assert_eq!(draft.task_type.as_str(), "llm");
    assert_eq!(draft.schedule, ScheduleKind::Daily);
    assert_eq!(draft.schedule.as_str(), "daily");
    assert_eq!(draft.output_target, OutputTarget::Session);
    assert_eq!(draft.output_target.as_str(), "session");
    assert_eq!(draft.name, None);
    assert_eq!(draft.scheduled_day, None);

    assert_eq!(ScheduleKind::parse(Some(" cron ")), ScheduleKind::Cron);
    assert_eq!(ScheduleKind::parse(Some("monthly")), ScheduleKind::Monthly);
    assert_eq!(ScheduleKind::parse(Some("once")), ScheduleKind::Once);
    assert_eq!(
        OutputTarget::parse(Some("notification")),
        OutputTarget::Notification
    );
}

#[test]
fn an_empty_description_or_missing_instruction_yields_no_draft() {
    let mut fields = DraftFields::default();
    assert_eq!(
        odysseus_services::task_more::parse_draft(&fields),
        DraftParse::NothingToParse
    );
    fields.description = "summarize my inbox every morning".into();
    fields.prompt = Some("  ".into());
    assert_eq!(
        odysseus_services::task_more::parse_draft(&fields),
        DraftParse::NoInstruction
    );
    // Neither failure mode can smuggle out a draft to be created.
    assert!(
        odysseus_services::task_more::parse_draft(&fields)
            .as_draft()
            .is_none()
    );
}

// ─── T1426 — malformed scheduled_time is data, never a 500 ──────────────────

#[test]
fn malformed_scheduled_times_are_refused_without_panicking() {
    let malformed = [
        "",
        "   ",
        "9",
        "9am",
        "09",
        "09-00",
        "09:0",
        "09:000",
        "09:00:00",
        "1::00",
        "24:00",
        "09:60",
        "-1:00",
        "99:99",
        "０９:００",
        "09:0a",
        "noon",
        "09: 0",
    ];
    for raw in malformed {
        assert!(
            ScheduledTime::parse(raw).is_err(),
            "{raw:?} must be refused"
        );
        let decision = TimeDecision::from_input(raw);
        assert_eq!(decision, TimeDecision::Refused, "{raw:?} must be refused");
        assert_eq!(decision.status_code(), 400, "{raw:?} is data, not a 500");
    }
    assert_eq!(ScheduledTime::parse("9am").unwrap_err(), MalformedTime);
}

#[test]
fn well_formed_scheduled_times_are_accepted() {
    for (raw, hour, minute, display) in [
        ("09:00", 9, 0, "09:00"),
        ("9:05", 9, 5, "09:05"),
        ("00:00", 0, 0, "00:00"),
        ("23:59", 23, 59, "23:59"),
    ] {
        let time = ScheduledTime::parse(raw).unwrap();
        assert_eq!(time.hour(), hour);
        assert_eq!(time.minute(), minute);
        assert_eq!(time.to_string(), display);
        let decision = TimeDecision::from_input(raw);
        assert_eq!(decision, TimeDecision::Accepted(time));
        assert_eq!(decision.status_code(), 200);
    }
}

#[test]
fn a_malformed_time_in_a_model_answer_is_simply_not_attached() {
    let mut fields = sample_fields();
    fields.scheduled_time = Some("9am".into());
    let parsed = odysseus_services::task_more::parse_draft(&fields);
    let draft = parsed.as_draft().expect("the rest of the answer is usable");
    assert_eq!(draft.scheduled_time, None);
    // The failure is still a produced draft: only the bad field is dropped.
    assert_eq!(draft.schedule, ScheduleKind::Weekly);
}

// ─── T1425 — webhook token mismatch is 404, never 401/403 ───────────────────

#[test]
fn a_webhook_token_mismatch_is_indistinguishable_from_no_task() {
    let candidate = webhook_candidate("correct-horse-battery-staple");
    for wrong in [
        "wrong-token",
        "",
        "correct-horse-battery-staple ",
        "Correct-horse-battery-staple",
    ] {
        let decision = odysseus_services::task_more::webhook_decision(Some(&candidate), wrong);
        assert_eq!(decision, WebhookDecision::NotFound, "{wrong:?} must be 404");
        assert_eq!(decision.status_code(), 404);
        // A wrong token must never reach the admin or conflict gates.
        assert!(!matches!(
            decision,
            WebhookDecision::Forbidden { .. }
                | WebhookDecision::Conflict
                | WebhookDecision::Triggered
        ));
    }
    // No row at all is the same answer as a mismatched row.
    assert_eq!(
        odysseus_services::task_more::webhook_decision(None, "correct-horse-battery-staple"),
        WebhookDecision::NotFound
    );
    // A paused row is unreachable even with the right token.
    let mut paused = candidate.clone();
    paused.status = WebhookTaskStatus::Paused;
    assert_eq!(
        odysseus_services::task_more::webhook_decision(
            Some(&paused),
            "correct-horse-battery-staple"
        ),
        WebhookDecision::NotFound
    );
    // An empty stored token fails closed.
    let mut empty_token = candidate;
    empty_token.token = WebhookToken::new("");
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&empty_token), ""),
        WebhookDecision::NotFound
    );
}

#[test]
fn a_matching_token_still_passes_admin_and_running_gates() {
    let token = "correct-horse-battery-staple";
    let candidate = webhook_candidate(token);
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&candidate), token),
        WebhookDecision::Triggered
    );
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&candidate), token).status_code(),
        200
    );
    assert!(candidate.token.matches(token));
    assert!(!candidate.token.matches("other"));

    let mut non_admin = candidate.clone();
    non_admin.owner = OwnerPrivilege::Normal;
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&non_admin), token),
        WebhookDecision::Forbidden {
            action: "shell_exec".into()
        }
    );
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&non_admin), token).status_code(),
        403
    );

    let mut running = candidate.clone();
    running.run_state = WebhookRunState::Running;
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&running), token),
        WebhookDecision::Conflict
    );
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&running), token).status_code(),
        409
    );

    let mut normal_action = candidate;
    normal_action.privilege = RequiredPrivilege::Normal;
    normal_action.owner = OwnerPrivilege::Normal;
    normal_action.run_state = WebhookRunState::Running;
    assert_eq!(
        odysseus_services::task_more::webhook_decision(Some(&normal_action), token),
        WebhookDecision::Conflict
    );
}

#[test]
fn a_webhook_token_never_appears_in_debug_output() {
    let token = WebhookToken::new("super-secret-token-value");
    let debug = format!("{token:?}");
    assert!(!debug.contains("super-secret"));
    assert!(debug.contains("[redacted]"));
}

// ─── T1424 — restart checkpoint prevents double-fire ────────────────────────

#[test]
fn a_restart_checkpoint_skips_pending_runs_at_or_before_it() {
    let checkpoint = RestartCheckpoint::new(at(1000));
    assert_eq!(checkpoint.at(), at(1000));
    for (secs, expected) in [
        (998, RestartDue::Skip),
        (999, RestartDue::Skip),
        (1000, RestartDue::Skip),
        (1001, RestartDue::Fire),
        (5000, RestartDue::Fire),
    ] {
        assert_eq!(
            checkpoint.classify(at(secs)),
            expected,
            "run at {secs} must be {expected:?}"
        );
    }
    // Extremes and negative injected times behave the same way.
    assert_eq!(checkpoint.classify(at(i64::MIN)), RestartDue::Skip);
    assert_eq!(checkpoint.classify(at(i64::MAX)), RestartDue::Fire);
}

#[test]
fn the_restart_partition_drops_only_stale_runs_in_order() {
    let checkpoint = RestartCheckpoint::new(at(1000));
    let pending = [at(900), at(1000), at(1001), at(999), at(2000)];
    let (skipped, fire) = checkpoint.partition(&pending);
    assert_eq!(skipped, vec![at(900), at(1000), at(999)]);
    assert_eq!(fire, vec![at(1001), at(2000)]);
    assert_eq!(skipped.len() + fire.len(), pending.len());
    assert_eq!(checkpoint.partition(&[]), (vec![], vec![]));
}

// ─── T1420 — mark followed up only after success ────────────────────────────

#[test]
fn a_failed_followup_stays_pending_for_the_next_tick() {
    for attempt in [
        FollowUpAttempt::Failed,
        FollowUpAttempt::ManagerNotReady,
        FollowUpAttempt::SessionBusy,
    ] {
        assert_eq!(attempt.decision(), FollowUpDecision::Retry, "{attempt:?}");
        assert!(attempt.success_proof().is_none(), "{attempt:?}");
        let pending = odysseus_services::task_more::PendingFollowUp::new("job-1");
        let job_id = pending.job_id().to_owned();
        let still_pending = pending.retry();
        assert_eq!(still_pending.job_id(), job_id);
    }
}

#[test]
fn only_a_successful_followup_can_be_marked() {
    let pending = odysseus_services::task_more::PendingFollowUp::new("job-2");
    for attempt in [FollowUpAttempt::Succeeded, FollowUpAttempt::SessionGone] {
        assert_eq!(attempt.decision(), FollowUpDecision::MarkFollowedUp);
        let proof = attempt.success_proof().expect("success grants a proof");
        let marked = pending.clone().mark(proof);
        assert_eq!(marked.job_id(), "job-2");
    }
    // A retry attempt can never manufacture the proof needed by `mark`.
    assert_eq!(FollowUpAttempt::Failed.decision(), FollowUpDecision::Retry);
    assert!(FollowUpAttempt::Failed.success_proof().is_none());
}

// ─── T1427 — only one model-backed task runs at a time ──────────────────────

#[test]
fn a_second_concurrent_admission_is_refused() {
    let first = ModelSlot::idle().admit();
    assert_eq!(first.slot.admit(), AdmissionRefused);
    // The occupied slot cannot hand out another permit until the first is
    // surrendered, so two model-backed tasks cannot run at once.
    let idle_again = first.slot.release(first.permit);
    let second = idle_again.admit();
    assert_eq!(second.slot.admit(), AdmissionRefused);
    let _ = second.permit;
}

// ─── T1422 — assistant selection and the default-assistant dedupe sweep ─────

#[test]
fn a_request_sentinel_owner_can_never_seed_an_assistant() {
    assert_eq!(
        ASSISTANT_SENTINEL_OWNERS,
        ["internal-tool", "api", "demo", "system"]
    );
    for owner in ASSISTANT_SENTINEL_OWNERS {
        assert!(!assistant_owner_allowed(owner), "{owner}");
        assert_eq!(
            select_default_assistant(owner, &[]),
            AssistantSelection::Refused,
            "{owner} must not resolve a default assistant"
        );
    }
    for owner in ["", "   "] {
        assert!(!assistant_owner_allowed(owner), "{owner:?}");
    }
    assert!(assistant_owner_allowed("alice"));
    // Even an existing row cannot be selected for a refused owner.
    let rows = [AssistantRow {
        id: "crew-1",
        owner: "api",
        is_default: true,
        created_at: "2026-01-01T00:00:00Z",
    }];
    assert_eq!(
        select_default_assistant("api", &rows),
        AssistantSelection::Refused
    );
}

#[test]
fn a_named_owner_resolves_the_oldest_default_assistant() {
    let rows = [
        AssistantRow {
            id: "crew-new",
            owner: "alice",
            is_default: true,
            created_at: "2026-06-01T00:00:00Z",
        },
        AssistantRow {
            id: "crew-other-owner",
            owner: "bob",
            is_default: true,
            created_at: "2025-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "crew-old",
            owner: "alice",
            is_default: true,
            created_at: "2026-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "crew-normal",
            owner: "alice",
            is_default: false,
            created_at: "2020-01-01T00:00:00Z",
        },
    ];
    assert_eq!(
        select_default_assistant("alice", &rows),
        AssistantSelection::Existing("crew-old")
    );
    assert_eq!(
        select_default_assistant("charlie", &rows),
        AssistantSelection::Seed
    );
}

#[test]
fn the_dedupe_sweep_keeps_the_oldest_drops_the_rest_and_removes_orphan_tasks() {
    // Python task_scheduler.py:510-547: group default rows by owner, keep the
    // oldest, delete later rows and the check-in tasks that point at them.
    let rows = [
        AssistantRow {
            id: "a-late",
            owner: "alice",
            is_default: true,
            created_at: "2026-06-01T00:00:00Z",
        },
        AssistantRow {
            id: "a-first",
            owner: "alice",
            is_default: true,
            created_at: "2026-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "a-normal",
            owner: "alice",
            is_default: false,
            created_at: "2020-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "b-first",
            owner: "bob",
            is_default: true,
            created_at: "2026-02-01T00:00:00Z",
        },
        AssistantRow {
            id: "b-late",
            owner: "bob",
            is_default: true,
            created_at: "2026-03-01T00:00:00Z",
        },
        AssistantRow {
            id: "carol-only",
            owner: "carol",
            is_default: true,
            created_at: "2025-01-01T00:00:00Z",
        },
    ];
    let tasks = [
        CheckInTask {
            id: "task-keep-a",
            crew_member_id: "a-first",
        },
        CheckInTask {
            id: "task-orphan-a",
            crew_member_id: "a-late",
        },
        CheckInTask {
            id: "task-keep-b",
            crew_member_id: "b-first",
        },
        CheckInTask {
            id: "task-orphan-b",
            crew_member_id: "b-late",
        },
        CheckInTask {
            id: "task-normal",
            crew_member_id: "a-normal",
        },
    ];
    assert_eq!(
        dedupe_default_assistants(&rows, &tasks),
        AssistantDedupePlan {
            keepers: vec!["a-first", "b-first"],
            dropped: vec!["a-late", "b-late"],
            orphaned_tasks: vec!["task-orphan-a", "task-orphan-b"],
        }
    );
    // The keeper is exactly the row the selection route would resolve.
    assert_eq!(
        select_default_assistant("alice", &rows),
        AssistantSelection::Existing("a-first")
    );
}

#[test]
fn the_dedupe_sweep_leaves_single_default_and_non_default_rows_alone() {
    let rows = [
        AssistantRow {
            id: "only",
            owner: "alice",
            is_default: true,
            created_at: "2026-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "plain-1",
            owner: "bob",
            is_default: false,
            created_at: "2026-01-01T00:00:00Z",
        },
        AssistantRow {
            id: "plain-2",
            owner: "bob",
            is_default: false,
            created_at: "2026-02-01T00:00:00Z",
        },
    ];
    let tasks = [CheckInTask {
        id: "task",
        crew_member_id: "only",
    }];
    assert_eq!(
        dedupe_default_assistants(&rows, &tasks),
        AssistantDedupePlan {
            keepers: Vec::new(),
            dropped: Vec::new(),
            orphaned_tasks: Vec::new(),
        }
    );
}
