//! Mutation-verify tests for the pure shell/task policies.
//!
//! Every assertion pins a behaviour that would regress if the decision were
//! stubbed: the forced `deny` at the task/agent boundary, the admin and
//! `Sec-Fetch-Site` gates before command planning, exit-file-authoritative job
//! status, the Windows liveness probe, the start-only `#!bg` marker, and the
//! broadcast refresh policy that replaces the 30 s poll.
//!
//! No test touches a clock, a socket, a process or the filesystem.

use odysseus_services::shell_policy::{
    AbortReason, ApprovalDecision, BgCommand, BgPaths, BgScripts, BgShellKind, BridgeOutcome,
    CallerIdentity, CommandTimeout, EXEC_TIMEOUT_SECS, ExistingHousekeeping, ForegroundActivity,
    GRACE_TOOL_RESULT_LIMIT, HOUSEKEEPING_DEFAULTS, HostOs, HostPlatform, HousekeepingDefault,
    HousekeepingTrigger, JobFailure, JobStatus, LEGACY_NOTIFICATION_POLL_MS, LivenessProbe,
    MonitorDecision, MonitorSchedule, NO_OUTPUT, ProbeObservation, RETIRED_HOUSEKEEPING_ACTIONS,
    ReconcileStep, RefreshAction, STREAM_TIMEOUT_SECS, SecFetchSite, ShellGateInput, ShellPlan,
    ShellRefusal, SseEvent, SummaryPlan, TaskRefreshPolicy, TaskStatus, TaskUiEvent, TriggerKind,
    UserTaskPrefs, abort_outcome, action_for_housekeeping_name, authorize_shell, bg_scripts,
    bg_status, bridge_from_event, empty_command_events, grace_context, grace_plan, grace_summary,
    housekeeping_default, is_retired_housekeeping_action, matches_housekeeping_default,
    monitor_decision, needs_poller, parse_exit_code, pid_alive, platform_probe, posix_quote,
    reconcile_housekeeping, reconciled_status, refresh_action, resolve_summary, resolve_timeout,
    seeded_status, split_bg_marker, task_agent_bridge, task_refresh_policy,
    tool_approval_from_event,
};

fn row(default: &HousekeepingDefault, id: &str, seq: u64) -> ExistingHousekeeping {
    let (trigger_kind, trigger_event, trigger_count, schedule, cron_expression) =
        match default.trigger {
            HousekeepingTrigger::Schedule { cron } => (
                TriggerKind::Schedule,
                None,
                0,
                Some("cron".to_owned()),
                Some(cron.to_owned()),
            ),
            HousekeepingTrigger::Event { event, count } => (
                TriggerKind::Event,
                Some(event.to_owned()),
                count,
                None,
                None,
            ),
        };
    ExistingHousekeeping {
        id: id.to_owned(),
        action: default.action.to_owned(),
        name: default.name.to_owned(),
        trigger_kind,
        trigger_event,
        trigger_count,
        schedule,
        cron_expression,
        scheduled_time: None,
        status: seeded_status(default),
        created_seq: seq,
        notifications_enabled: false,
        output_target: Some("none".to_owned()),
    }
}

fn shell_input(caller: CallerIdentity, site: Option<&str>) -> ShellGateInput {
    ShellGateInput {
        auth_configured: true,
        caller,
        sec_fetch_site: site.map(SecFetchSite::from_header),
    }
}

// ─── T1408 ──────────────────────────────────────────────────────────────────

#[test]
fn monitor_polls_at_grace_plus_250ms_increments() {
    let schedule = MonitorSchedule::canonical();
    assert!((schedule.poll_secs() - 0.25).abs() < f64::EPSILON);
    for (tick, expected) in [(0, 0.35), (1, 0.60), (2, 0.85), (9, 2.60)] {
        assert!(
            (schedule.check_at_secs(tick) - expected).abs() < 1e-9,
            "tick {tick} was {}",
            schedule.check_at_secs(tick)
        );
    }
    assert_eq!(schedule.check_at_secs(1) - schedule.check_at_secs(0), 0.25);
}

#[test]
fn foreground_activity_interrupts_with_900s_defer_but_idle_continues() {
    assert_eq!(
        monitor_decision(ForegroundActivity::Active),
        MonitorDecision::Interrupt {
            reason: AbortReason::ForegroundActivity,
            defer_secs: Some(900),
        }
    );
    assert_eq!(
        monitor_decision(ForegroundActivity::Idle),
        MonitorDecision::Continue
    );
    assert_eq!(
        AbortReason::ForegroundActivity.message(),
        "Paused because Odysseus became active"
    );
    assert_eq!(AbortReason::User.message(), "Stopped by user");
    assert_eq!(AbortReason::ForegroundActivity.defer_secs(), Some(900));
    assert_eq!(AbortReason::User.defer_secs(), None);
}

#[test]
fn abort_flag_distinguishes_user_stop_from_foreground_pause() {
    let (reason, defer) = abort_outcome(true);
    assert_eq!(reason, AbortReason::ForegroundActivity);
    assert_eq!(defer, Some(900));
    assert_eq!(reason.message(), "Paused because Odysseus became active");

    let (reason, defer) = abort_outcome(false);
    assert_eq!(reason, AbortReason::User);
    assert_eq!(defer, None);
    assert_eq!(reason.message(), "Stopped by user");
}

// ─── T1409 ──────────────────────────────────────────────────────────────────

#[test]
fn only_tool_output_with_tool_approval_kind_is_an_approval() {
    let approval = tool_approval_from_event(
        Some("tool_output"),
        Some("tool_approval"),
        Some("bash"),
        Some("ap-1"),
    )
    .expect("valid approval card");
    assert_eq!(approval.tool, "bash");
    assert_eq!(approval.approval_id.as_deref(), Some("ap-1"));

    assert!(
        tool_approval_from_event(Some("tool_output"), Some("other_kind"), Some("bash"), None)
            .is_none()
    );
    assert!(
        tool_approval_from_event(Some("delta"), Some("tool_approval"), Some("bash"), None)
            .is_none()
    );
    assert!(tool_approval_from_event(None, Some("tool_approval"), None, None).is_none());
}

#[test]
fn missing_tool_defaults_to_placeholder() {
    let approval = tool_approval_from_event(Some("tool_output"), Some("tool_approval"), None, None)
        .expect("kind is enough to be an approval");
    assert_eq!(approval.tool, "tool");
    assert_eq!(approval.approval_id, None);
}

#[test]
fn task_bridge_always_denies_and_explains_the_manual_boundary() {
    let approval = tool_approval_from_event(
        Some("tool_output"),
        Some("tool_approval"),
        Some("bash"),
        Some("ap-7"),
    )
    .expect("valid approval card");
    let outcome: BridgeOutcome = task_agent_bridge(&approval);

    assert_eq!(outcome.approval(), ApprovalDecision::Deny);
    assert_ne!(outcome.approval(), ApprovalDecision::AllowOnce);
    assert_ne!(outcome.approval(), ApprovalDecision::Allow);
    assert!(outcome.retired());
    assert_eq!(
        outcome.message(),
        "Scheduled task paused safely: bash requested an exact action after untrusted context. \
         That action was not executed. Run this task interactively to inspect and approve the action."
    );
    assert!(outcome.message().contains("Run this task interactively"));
    assert!(outcome.message().contains("was not executed"));
}

#[test]
fn bridge_from_event_refuses_non_approval_and_denies_approval() {
    assert!(bridge_from_event(Some("delta"), Some("tool_approval"), None, None).is_none());
    let outcome = bridge_from_event(
        Some("tool_output"),
        Some("tool_approval"),
        Some("edit_file"),
        Some("id"),
    )
    .expect("valid approval card");
    assert_eq!(outcome.approval(), ApprovalDecision::Deny);
    assert!(outcome.message().contains("edit_file"));
}

// ─── T1410 ──────────────────────────────────────────────────────────────────

#[test]
fn grace_context_matches_the_python_prompt_in_both_branches() {
    assert_eq!(
        grace_context(&[]),
        "You ran out of steps. No tool results were captured.\n\nSummarize what you accomplished and what's still pending. Be concise."
    );
    assert_eq!(
        grace_context(&["[bash] ok", "[fetch] title"]),
        "You ran out of steps. Here's what your tools returned:\n[bash] ok\n[fetch] title\n\nSummarize what you accomplished and what's still pending. Be concise."
    );
}

#[test]
fn nonblank_final_text_skips_grace_entirely() {
    assert_eq!(
        grace_plan("Already done.", &["[bash] ok"]),
        SummaryPlan::UseFinalText
    );
    assert_eq!(
        grace_summary("Already done.", &["[bash] ok"], None),
        "Already done."
    );
}

#[test]
fn exhausted_rounds_use_only_the_last_five_tool_results() {
    let results = [
        "[bash] 0", "[bash] 1", "[bash] 2", "[bash] 3", "[bash] 4", "[bash] 5", "[bash] 6",
    ];
    let plan = grace_plan("   ", &results);
    let tail = &results[2..];
    assert_eq!(
        plan,
        SummaryPlan::Ask {
            context: grace_context(tail),
            fallback: Some(tail.join("\n")),
        }
    );
    if let SummaryPlan::Ask { context, .. } = plan {
        assert!(!context.contains("[bash] 0"));
        assert!(context.contains("[bash] 2"));
        assert!(context.contains("[bash] 6"));
    }
    assert_eq!(GRACE_TOOL_RESULT_LIMIT, 5);
}

#[test]
fn grace_answer_is_trimmed_and_only_a_failed_call_uses_tool_fallback() {
    let plan = grace_plan("", &["[bash] ok"]);
    assert_eq!(
        resolve_summary(plan.clone(), Some("  Done and dusted.\n ")),
        "Done and dusted."
    );
    assert_eq!(resolve_summary(plan.clone(), None), "[bash] ok");

    let empty = grace_plan("", &["[bash] ok"]);
    // An empty answer is not an exception in the Python original: no fallback.
    assert_eq!(resolve_summary(empty, Some("   ")), NO_OUTPUT);
    assert_eq!(resolve_summary(grace_plan("", &[]), None), NO_OUTPUT);
    assert_eq!(grace_summary("", &["[bash] ok"], None), "[bash] ok");
    assert_eq!(grace_summary("", &[], None), NO_OUTPUT);
}

// ─── T1414 ──────────────────────────────────────────────────────────────────

#[test]
fn housekeeping_defaults_are_the_canonical_eleven() {
    assert_eq!(HOUSEKEEPING_DEFAULTS.len(), 11);
    let actions: Vec<&str> = HOUSEKEEPING_DEFAULTS.iter().map(|d| d.action).collect();
    assert_eq!(
        actions,
        [
            "tidy_sessions",
            "tidy_documents",
            "consolidate_memory",
            "tidy_research",
            "summarize_emails",
            "draft_email_replies",
            "email_auto_translate",
            "extract_email_events",
            "classify_events",
            "check_email_urgency",
            "audit_skills",
        ]
    );
    assert_eq!(
        HOUSEKEEPING_DEFAULTS
            .iter()
            .filter(|d| d.ship_paused)
            .count(),
        6
    );
    let sessions = housekeeping_default("tidy_sessions").expect("canonical action");
    assert_eq!(sessions.name, "Chat Sessions Tidy");
    assert_eq!(
        sessions.trigger,
        HousekeepingTrigger::Event {
            event: "session_created",
            count: 5,
        }
    );
    let urgency = housekeeping_default("check_email_urgency").expect("canonical action");
    assert_eq!(urgency.name, "Email Tags");
    assert_eq!(
        urgency.trigger,
        HousekeepingTrigger::Schedule { cron: "0 * * * *" }
    );
    assert_eq!(urgency.old_cron_expressions, &["*/15 * * * *"]);
    assert!(housekeeping_default("tidy_calendar").is_none());
}

#[test]
fn current_and_legacy_names_map_back_to_the_action() {
    assert_eq!(
        action_for_housekeeping_name("Email Tags"),
        Some("check_email_urgency")
    );
    assert_eq!(
        action_for_housekeeping_name("Urgent Email"),
        Some("check_email_urgency")
    );
    assert_eq!(
        action_for_housekeeping_name("AI Auto Reply"),
        Some("draft_email_replies")
    );
    assert_eq!(action_for_housekeeping_name("Not a built-in"), None);
}

#[test]
fn retired_actions_are_exactly_the_three_removed_builtins() {
    assert_eq!(
        RETIRED_HOUSEKEEPING_ACTIONS,
        &["tidy_calendar", "tidy_email_inbox", "mark_email_boundaries"]
    );
    assert!(is_retired_housekeeping_action("tidy_calendar"));
    assert!(is_retired_housekeeping_action("mark_email_boundaries"));
    assert!(!is_retired_housekeeping_action("tidy_sessions"));
}

#[test]
fn ship_paused_only_overrides_status_on_a_fresh_install() {
    let paused = housekeeping_default("summarize_emails").expect("canonical action");
    let active = housekeeping_default("tidy_sessions").expect("canonical action");
    let fresh = UserTaskPrefs::default();
    let used = UserTaskPrefs {
        tasks_enabled: true,
        tasks_opened: false,
    };
    let opened = UserTaskPrefs {
        tasks_enabled: false,
        tasks_opened: true,
    };

    assert_eq!(seeded_status(paused), TaskStatus::Paused);
    assert_eq!(seeded_status(active), TaskStatus::Active);
    assert_eq!(
        reconciled_status(paused, TaskStatus::Active, fresh),
        TaskStatus::Paused
    );
    assert_eq!(
        reconciled_status(active, TaskStatus::Paused, fresh),
        TaskStatus::Active
    );
    assert_eq!(
        reconciled_status(paused, TaskStatus::Active, used),
        TaskStatus::Active
    );
    assert_eq!(
        reconciled_status(paused, TaskStatus::Paused, opened),
        TaskStatus::Paused
    );
    assert_eq!(
        reconciled_status(paused, TaskStatus::Active, opened),
        TaskStatus::Active
    );
}

#[test]
fn default_matching_rejects_wrong_trigger_shape() {
    let sessions = housekeeping_default("tidy_sessions").expect("canonical action");
    let good = row(sessions, "s1", 1);
    assert!(matches_housekeeping_default(&good, sessions));
    let mut wrong = good.clone();
    wrong.trigger_event = Some("document_created".to_owned());
    assert!(!matches_housekeeping_default(&wrong, sessions));
    let mut wrong = good;
    wrong.trigger_kind = TriggerKind::Schedule;
    assert!(!matches_housekeeping_default(&wrong, sessions));

    let cron = housekeeping_default("classify_events").expect("canonical action");
    let good = row(cron, "c1", 1);
    assert!(matches_housekeeping_default(&good, cron));
    let mut wrong = good;
    wrong.cron_expression = Some("*/5 * * * *".to_owned());
    assert!(!matches_housekeeping_default(&wrong, cron));
}

fn mixed_reconciliation_rows(
    sessions: &HousekeepingDefault,
    urgency: &HousekeepingDefault,
    audit: &HousekeepingDefault,
) -> Vec<ExistingHousekeeping> {
    let mut old_session = row(sessions, "s1", 1);
    "Tidy Chat Sessions".clone_into(&mut old_session.name);
    old_session.status = TaskStatus::Active;
    let good_session = row(sessions, "s2", 2);

    let mut legacy_urgency = row(urgency, "u1", 3);
    "Email Triage".clone_into(&mut legacy_urgency.name);
    legacy_urgency.cron_expression = Some("*/15 * * * *".to_owned());
    legacy_urgency.status = TaskStatus::Active;
    legacy_urgency.notifications_enabled = true;
    legacy_urgency.output_target = Some("session".to_owned());

    let mut wrong_audit = row(audit, "a1", 4);
    wrong_audit.trigger_kind = TriggerKind::Schedule;
    wrong_audit.trigger_event = None;
    wrong_audit.trigger_count = 0;
    wrong_audit.schedule = Some("cron".to_owned());
    wrong_audit.cron_expression = Some("0 * * * *".to_owned());
    wrong_audit.status = TaskStatus::Active;

    let retired = ExistingHousekeeping {
        id: "r1".to_owned(),
        action: "tidy_calendar".to_owned(),
        ..row(sessions, "unused", 0)
    };
    vec![
        retired,
        old_session,
        good_session,
        legacy_urgency,
        wrong_audit,
    ]
}

#[test]
fn reconciliation_retires_dedupes_and_normalizes_in_order() {
    let rows = mixed_reconciliation_rows(
        housekeeping_default("tidy_sessions").expect("canonical action"),
        housekeeping_default("check_email_urgency").expect("canonical action"),
        housekeeping_default("audit_skills").expect("canonical action"),
    );
    let steps = reconcile_housekeeping(&rows, UserTaskPrefs::default());

    assert_eq!(
        steps[0],
        ReconcileStep::Retire {
            id: "r1".to_owned()
        }
    );
    assert_eq!(
        steps[1],
        ReconcileStep::DeleteDuplicate {
            id: "s1".to_owned(),
            action: "tidy_sessions".to_owned(),
        }
    );
    assert_eq!(
        steps[2],
        ReconcileStep::Rename {
            id: "u1".to_owned(),
            to: "Email Tags",
        }
    );
    assert_eq!(
        steps[3],
        ReconcileStep::MigrateCron {
            id: "u1".to_owned(),
            to: "0 * * * *",
        }
    );
    assert_eq!(
        steps[4],
        ReconcileStep::SetStatus {
            id: "u1".to_owned(),
            status: TaskStatus::Paused,
        }
    );
    assert_eq!(
        steps[5],
        ReconcileStep::DisableNotifications {
            id: "u1".to_owned()
        }
    );
    assert_eq!(
        steps[6],
        ReconcileStep::SetOutputTargetNone {
            id: "u1".to_owned()
        }
    );
    assert_eq!(
        steps[7],
        ReconcileStep::NormalizeTrigger {
            id: "a1".to_owned(),
            to: TriggerKind::Event,
        }
    );

    assert_eq!(
        steps.len(),
        8 + 8,
        "three kept rows leave eight defaults to seed"
    );
}

#[test]
fn reconciliation_seeds_every_missing_default_in_canonical_order() {
    let rows = mixed_reconciliation_rows(
        housekeeping_default("tidy_sessions").expect("canonical action"),
        housekeeping_default("check_email_urgency").expect("canonical action"),
        housekeeping_default("audit_skills").expect("canonical action"),
    );
    let steps = reconcile_housekeeping(&rows, UserTaskPrefs::default());
    let seeds: Vec<&ReconcileStep> = steps[8..]
        .iter()
        .filter(|step| matches!(step, ReconcileStep::Seed { .. }))
        .collect();
    assert_eq!(seeds.len(), 8);
    assert_eq!(
        seeds[0],
        &ReconcileStep::Seed {
            action: "tidy_documents",
            status: TaskStatus::Active,
        }
    );
    assert!(seeds.iter().any(|step| **step
        == ReconcileStep::Seed {
            action: "summarize_emails",
            status: TaskStatus::Paused,
        }));
}

#[test]
fn canonical_rows_are_idempotent_when_tasks_were_opened() {
    let rows: Vec<ExistingHousekeeping> = HOUSEKEEPING_DEFAULTS
        .iter()
        .enumerate()
        .map(|(index, default)| row(default, &format!("id-{index}"), index as u64))
        .collect();
    assert_eq!(
        reconcile_housekeeping(
            &rows,
            UserTaskPrefs {
                tasks_enabled: false,
                tasks_opened: true,
            }
        ),
        Vec::new()
    );
}

// ─── T1417 ──────────────────────────────────────────────────────────────────

#[test]
fn non_admin_and_cross_site_are_refused_before_a_plan_exists() {
    assert_eq!(
        authorize_shell(&shell_input(CallerIdentity::NonAdmin, Some("same-origin"))),
        Err(ShellRefusal::NonAdmin)
    );
    assert_eq!(
        authorize_shell(&shell_input(CallerIdentity::Missing, None)),
        Err(ShellRefusal::NonAdmin)
    );
    assert_eq!(
        authorize_shell(&shell_input(CallerIdentity::Api, Some("same-site"))),
        Err(ShellRefusal::NonAdmin)
    );
    assert_eq!(
        authorize_shell(&shell_input(CallerIdentity::Admin, Some("cross-site"))),
        Err(ShellRefusal::CrossSite)
    );
    assert!(authorize_shell(&shell_input(CallerIdentity::Admin, Some("same-origin"))).is_ok());
    assert_eq!(ShellRefusal::NonAdmin.to_string(), "Admin only");
    assert_eq!(
        ShellRefusal::CrossSite.to_string(),
        "Cross-site request rejected"
    );
}

#[test]
fn trusted_loopback_and_local_dev_are_allowed_with_safe_fetch_site() {
    assert!(
        authorize_shell(&shell_input(
            CallerIdentity::InternalTool,
            Some("same-site")
        ))
        .is_ok()
    );
    assert!(authorize_shell(&shell_input(CallerIdentity::Admin, None)).is_ok());
    assert!(authorize_shell(&shell_input(CallerIdentity::Admin, Some("none"))).is_ok());
    assert!(authorize_shell(&shell_input(CallerIdentity::Admin, Some("unknown"))).is_ok());
    let local_dev = ShellGateInput {
        auth_configured: false,
        caller: CallerIdentity::NonAdmin,
        sec_fetch_site: None,
    };
    assert!(authorize_shell(&local_dev).is_ok());
}

#[test]
fn sec_fetch_site_is_parsed_fail_closed_for_cross_site() {
    assert_eq!(
        SecFetchSite::from_header("cross-site"),
        SecFetchSite::CrossSite
    );
    assert_eq!(
        SecFetchSite::from_header(" Cross-Site "),
        SecFetchSite::CrossSite
    );
    assert_eq!(
        SecFetchSite::from_header("same-origin"),
        SecFetchSite::SameOrigin
    );
    assert_eq!(
        SecFetchSite::from_header("same-site"),
        SecFetchSite::SameSite
    );
    assert_eq!(SecFetchSite::from_header("none"), SecFetchSite::None);
    assert_eq!(
        SecFetchSite::from_header("weird"),
        SecFetchSite::Other("weird".to_owned())
    );
    assert!(SecFetchSite::from_header("cross-site").is_cross_site());
    assert!(!SecFetchSite::from_header("same-origin").is_cross_site());
    assert_eq!(
        authorize_shell(&shell_input(CallerIdentity::Admin, Some(" Cross-Site "))),
        Err(ShellRefusal::CrossSite)
    );
}

#[test]
fn timeouts_resolve_exec_and_stream_defaults_and_unbounded_zero() {
    assert_eq!(EXEC_TIMEOUT_SECS, 30);
    assert_eq!(STREAM_TIMEOUT_SECS, 120);
    assert_eq!(
        resolve_timeout(None, EXEC_TIMEOUT_SECS),
        CommandTimeout::Secs(30)
    );
    assert_eq!(
        resolve_timeout(None, STREAM_TIMEOUT_SECS),
        CommandTimeout::Secs(120)
    );
    assert_eq!(
        resolve_timeout(Some(0), STREAM_TIMEOUT_SECS),
        CommandTimeout::Unbounded
    );
    assert_eq!(
        resolve_timeout(Some(45), STREAM_TIMEOUT_SECS),
        CommandTimeout::Secs(45)
    );
}

#[test]
fn exec_plan_is_plain_and_stream_plan_selects_the_backend() {
    let auth = || {
        authorize_shell(&shell_input(CallerIdentity::Admin, Some("same-origin")))
            .expect("admin same-origin is allowed")
    };
    let request =
        |command: &str, pty, tmux, timeout| odysseus_services::shell_policy::ShellRequest {
            command: command.to_owned(),
            use_pty: pty,
            use_tmux: tmux,
            timeout,
        };

    let exec = ShellPlan::exec_plan(auth(), &request("  ls -la  ", true, true, None));
    assert_eq!(exec.command, "ls -la");
    assert_eq!(
        exec.backend,
        odysseus_services::shell_policy::StreamBackend::Pipe
    );
    assert_eq!(exec.timeout, CommandTimeout::Secs(EXEC_TIMEOUT_SECS));

    let plain = ShellPlan::stream_plan(auth(), HostOs::Posix, &request("ls", false, false, None));
    assert_eq!(
        plain.backend,
        odysseus_services::shell_policy::StreamBackend::Pipe
    );
    let pty = ShellPlan::stream_plan(auth(), HostOs::Posix, &request("ls", true, false, None));
    assert_eq!(
        pty.backend,
        odysseus_services::shell_policy::StreamBackend::Pty
    );
    let tmux = ShellPlan::stream_plan(auth(), HostOs::Posix, &request("ls", true, true, None));
    assert_eq!(
        tmux.backend,
        odysseus_services::shell_policy::StreamBackend::Tmux
    );
    let win_tmux =
        ShellPlan::stream_plan(auth(), HostOs::Windows, &request("ls", true, true, None));
    assert_eq!(
        win_tmux.backend,
        odysseus_services::shell_policy::StreamBackend::WindowsDetached
    );
    let win_pty =
        ShellPlan::stream_plan(auth(), HostOs::Windows, &request("ls", true, false, None));
    assert_eq!(
        win_pty.backend,
        odysseus_services::shell_policy::StreamBackend::Pipe
    );
    assert_eq!(win_pty.timeout, CommandTimeout::Secs(STREAM_TIMEOUT_SECS));
}

#[test]
fn sse_frames_match_the_json_shape_the_frontend_parses() {
    assert_eq!(
        SseEvent::Stdout("hello".to_owned()).frame(),
        "data: {\"stream\": \"stdout\", \"data\": \"hello\"}\n\n"
    );
    assert_eq!(
        SseEvent::Stderr("a\"b\\c\n\td".to_owned()).frame(),
        "data: {\"stream\": \"stderr\", \"data\": \"a\\\"b\\\\c\\n\\td\"}\n\n"
    );
    assert_eq!(
        SseEvent::ExitCode(0).frame(),
        "data: {\"exit_code\": 0}\n\n"
    );
    assert_eq!(
        SseEvent::ExitCode(-1).frame(),
        "data: {\"exit_code\": -1}\n\n"
    );
    let empty = empty_command_events();
    assert_eq!(empty[0], SseEvent::Stderr("No command provided".to_owned()));
    assert_eq!(empty[1], SseEvent::ExitCode(1));
}

// ─── T1418 ──────────────────────────────────────────────────────────────────

#[test]
fn exit_file_is_authoritative_over_a_live_pid() {
    assert_eq!(
        bg_status(Some("0\n"), true, 1, 3600),
        JobStatus::Done { exit_code: 0 }
    );
    assert_eq!(
        bg_status(Some("7\n"), true, 1, 3600),
        JobStatus::Failed {
            exit_code: 7,
            cause: JobFailure::NonZeroExit,
        }
    );
    assert_eq!(
        bg_status(Some("garbage"), false, 1, 3600),
        JobStatus::Failed {
            exit_code: 1,
            cause: JobFailure::NonZeroExit,
        }
    );
    assert_eq!(
        bg_status(Some("  "), true, 1, 3600),
        JobStatus::Failed {
            exit_code: 1,
            cause: JobFailure::NonZeroExit,
        }
    );
    assert_eq!(parse_exit_code("0\n"), 0);
    assert_eq!(parse_exit_code("  -3 "), -3);
    assert_eq!(parse_exit_code(""), 1);
}

#[test]
fn without_an_exit_file_the_pid_and_timeout_decide() {
    assert_eq!(bg_status(None, true, 3599, 3600), JobStatus::Running);
    assert_eq!(bg_status(None, true, 3600, 3600), JobStatus::Running);
    assert_eq!(
        bg_status(None, false, 3599, 3600),
        JobStatus::Failed {
            exit_code: -1,
            cause: JobFailure::Died,
        }
    );
    // The Python order checks max runtime before liveness, so a dead runaway
    // job is reported as a timeout rather than as "died".
    assert_eq!(
        bg_status(None, false, 3601, 3600),
        JobStatus::Failed {
            exit_code: -1,
            cause: JobFailure::TimedOut,
        }
    );
    assert_eq!(
        bg_status(None, true, 3601, 3600),
        JobStatus::Failed {
            exit_code: -1,
            cause: JobFailure::TimedOut,
        }
    );
}

#[test]
fn user_command_is_isolated_in_its_own_script() {
    let paths = BgPaths {
        command_script: "/tmp/odysseus jobs/job 1.cmd.sh".to_owned(),
        log: "/tmp/odysseus jobs/job 1.log".to_owned(),
        exit_file: "/tmp/odysseus jobs/job 1.exit".to_owned(),
    };
    let command = "pip install foo\nexit 7\n(weird";
    let BgScripts {
        user_script,
        wrapper_script,
    } = bg_scripts(command, &paths, BgShellKind::Bash);
    assert_eq!(user_script, "pip install foo\nexit 7\n(weird\n");
    assert_eq!(
        wrapper_script,
        "bash '/tmp/odysseus jobs/job 1.cmd.sh' > '/tmp/odysseus jobs/job 1.log' 2>&1\n\
         echo $? > '/tmp/odysseus jobs/job 1.exit'\n"
    );
    assert!(!wrapper_script.contains("pip install"));
    assert!(!wrapper_script.contains("exit 7"));
    assert!(wrapper_script.contains("echo $? >"));
}

#[test]
fn windows_wrapper_uses_the_child_script_and_errorlevel() {
    let paths = BgPaths {
        command_script: "C:\\tmp\\job 1.child.cmd".to_owned(),
        log: "C:\\tmp\\job 1.log".to_owned(),
        exit_file: "C:\\tmp\\job 1.exit".to_owned(),
    };
    let BgScripts {
        user_script,
        wrapper_script,
    } = bg_scripts("dir\r\n", &paths, BgShellKind::Cmd);
    assert_eq!(user_script, "@echo off\r\ndir\r\n\r\n");
    assert_eq!(
        wrapper_script,
        "@echo off\r\ncall \"C:\\tmp\\job 1.child.cmd\" > \"C:\\tmp\\job 1.log\" 2>&1\r\n\
         echo %ERRORLEVEL%> \"C:\\tmp\\job 1.exit\"\r\n"
    );
    assert!(!wrapper_script.contains("dir\r\n"));
}

#[test]
fn posix_quote_handles_empty_spaces_and_apostrophes() {
    assert_eq!(posix_quote(""), "''");
    assert_eq!(posix_quote("/tmp/plain-path_1"), "/tmp/plain-path_1");
    assert_eq!(posix_quote("/tmp/a b"), "'/tmp/a b'");
    assert_eq!(posix_quote("/tmp/it's"), "'/tmp/it'\\''s'");
}

// ─── T1419 ──────────────────────────────────────────────────────────────────

#[test]
fn windows_never_uses_bare_kill_zero() {
    assert_eq!(
        platform_probe(HostPlatform::Windows),
        LivenessProbe::Win32ExitCode
    );
    assert_eq!(
        platform_probe(HostPlatform::Posix),
        LivenessProbe::SignalZero
    );

    let signal_zero = ProbeObservation {
        probe: LivenessProbe::SignalZero,
        alive: true,
    };
    let win32 = ProbeObservation {
        probe: LivenessProbe::Win32ExitCode,
        alive: true,
    };
    assert!(!pid_alive(
        HostPlatform::Windows,
        Some(42),
        Some(signal_zero)
    ));
    assert!(pid_alive(HostPlatform::Windows, Some(42), Some(win32)));
    assert!(!pid_alive(
        HostPlatform::Windows,
        Some(42),
        Some(ProbeObservation {
            probe: LivenessProbe::Win32ExitCode,
            alive: false,
        })
    ));
    assert!(pid_alive(HostPlatform::Posix, Some(42), Some(signal_zero)));
    assert!(!pid_alive(HostPlatform::Posix, Some(42), Some(win32)));
}

#[test]
fn missing_or_zero_pid_is_never_alive() {
    let observed = ProbeObservation {
        probe: LivenessProbe::SignalZero,
        alive: true,
    };
    assert!(!pid_alive(HostPlatform::Posix, None, Some(observed)));
    assert!(!pid_alive(HostPlatform::Posix, Some(0), Some(observed)));
    assert!(!pid_alive(HostPlatform::Posix, Some(1), None));
}

// ─── T1421 ──────────────────────────────────────────────────────────────────

#[test]
fn every_documented_marker_at_the_start_switches_to_background() {
    for marker in [
        "#!bg",
        "#bg",
        "# bg",
        "#background",
        "# background",
        "@background",
        "# @background",
    ] {
        let classified = split_bg_marker(&format!("{marker}\npip install foo"));
        assert_eq!(
            classified,
            BgCommand::Background {
                command: "pip install foo".to_owned(),
            },
            "marker {marker} was not recognised"
        );
    }
    let upper = split_bg_marker("  \n #!BG \n\necho hi\n");
    assert_eq!(
        upper,
        BgCommand::Background {
            command: "echo hi".to_owned()
        }
    );
    let only_marker = split_bg_marker("#!bg");
    assert_eq!(
        only_marker,
        BgCommand::Background {
            command: String::new()
        }
    );
}

#[test]
fn marker_after_the_first_command_line_is_ordinary_text() {
    for content in [
        "echo hi\n#!bg\npip install foo",
        "echo hi\n#bg",
        "echo '#!bg'",
        "#!bg now\necho hi",
        "prefix #!bg\necho hi",
        "##!bg\necho hi",
    ] {
        assert_eq!(
            split_bg_marker(content),
            BgCommand::Foreground {
                command: content.to_owned()
            },
            "{content} must not switch modes"
        );
    }
    assert_eq!(
        split_bg_marker("echo hi\r\n"),
        BgCommand::Foreground {
            command: "echo hi\r\n".to_owned()
        }
    );
}

// ─── T1423 ──────────────────────────────────────────────────────────────────

#[test]
fn task_ui_subscribes_instead_of_starting_a_30s_poller() {
    assert_eq!(LEGACY_NOTIFICATION_POLL_MS, 30_000);
    assert_eq!(task_refresh_policy(), TaskRefreshPolicy::Broadcast);
    assert_ne!(
        task_refresh_policy(),
        TaskRefreshPolicy::Poll {
            interval_ms: LEGACY_NOTIFICATION_POLL_MS
        }
    );
    assert!(!needs_poller(task_refresh_policy()));
    assert!(needs_poller(TaskRefreshPolicy::Poll {
        interval_ms: LEGACY_NOTIFICATION_POLL_MS
    }));
}

#[test]
fn broadcast_events_refresh_only_relevant_views() {
    for event in [
        TaskUiEvent::Notification,
        TaskUiEvent::RunChanged,
        TaskUiEvent::TaskChanged,
    ] {
        assert_eq!(
            refresh_action(task_refresh_policy(), event),
            RefreshAction::Reload
        );
    }
    assert_eq!(
        refresh_action(task_refresh_policy(), TaskUiEvent::Unrelated),
        RefreshAction::Ignore
    );
    assert_eq!(
        refresh_action(
            TaskRefreshPolicy::Poll {
                interval_ms: LEGACY_NOTIFICATION_POLL_MS
            },
            TaskUiEvent::Notification
        ),
        RefreshAction::Ignore
    );
}
