//! Integration tests for the DOM-free chat UI decisions.
//!
//! Each section pins one behaviour from the Python source named in the module:
//! the thinking gate (`liveThinkingThrottle.js`), stream events
//! (`chatStream.js`, `slashCommands.js`), group chat (`group.js`),
//! cost/action rendering (`chatRenderer.js`), stream ownership (`chat.js`),
//! notifications/errors (`chatStream.js`, `chatStreamErrors.js`), provenance
//! (`chatModelProvenance.js`) and the slash registry (`slashCommands.js`).
//!
//! No test uses a clock, a socket, a browser or a model. Time, randomness and
//! HTTP statuses are all supplied as inputs.

use {
    odysseus_ui::chat_ui::{
        APPROVAL_CLICK_TIMEOUT_MS, ApprovalClick, ApprovalClickAction, ApprovalInterceptor,
        ChatDispatch, ChatEvent, ClickTargets, CostDecisionKind, CostLedger, CostMetrics,
        CostSource, DispatchEffect, EASTER_EGG_COMMANDS, FailureKind, FrontendEventName,
        GROUP_ETIQUETTE, GroupMode, GroupParticipant, GroupSessionState, MessageRole, MetricsRoute,
        ModelRoute, NO_USER_BUBBLE_COMMANDS, NotificationContext, NotificationPath,
        NotificationPermission, ProbeStatus, ReplayState, RouteEvent, STALE_LOCAL_STREAM_MS,
        STREAM_LOCK_PREFIX, SlashResolution, StoppedState, StreamError, StreamLifecycle,
        TOP_LEVEL_COMMANDS, TerminalKind, ThinkingAnalysisGate, ThinkingGateContext, Variant,
        VariantNav, WakeFlags, apply_metrics_route, apply_route_event, ask_user_shortcut,
        autocomplete_commands, continue_prompt, cross_injections, fisher_yates_turns,
        group_parent_name, group_system_prompt, inherit_route, is_recoverable_stream_error,
        is_wake_check, notification_decision, participant_session_name, probe_summary_color,
        resolve_command, shows_user_bubble, stream_done_toast, stream_error_from_wire,
        terminal_stream_error, track_action, visible_actions,
    },
    serde_json::json,
};

mod display {
    use odysseus_ui::chat_ui::DisplayProjector;

    #[test]
    fn plain_deltas_are_appended_without_a_filter_call() {
        let mut projector = DisplayProjector::default();
        assert_eq!(
            projector.append("Hello ", "Hello ", |s| format!("<{s}>")),
            "Hello "
        );
        let called = std::cell::Cell::new(false);
        assert_eq!(
            projector.append("world", "Hello world", |_| {
                called.set(true);
                String::new()
            }),
            "Hello world"
        );
        assert!(!called.get(), "no filter call in the prose path");
        assert_eq!(projector.current(), "Hello world");
    }

    #[test]
    fn the_first_boundary_filters_only_the_preceding_prefix() {
        let mut projector = DisplayProjector::default();
        projector.append("visible ", "visible ", str::to_owned);
        let shown = projector.append("[TOOL_CALL] raw", "visible [TOOL_CALL] raw", |s| {
            format!("<{s}>")
        });
        assert_eq!(shown, "<visible >");
        assert!(projector.structured_tail_hidden());
        // The tail stays hidden even after more prose arrives.
        let called = std::cell::Cell::new(false);
        assert_eq!(
            projector.append(" more", "visible [TOOL_CALL] raw more", |_| {
                called.set(true);
                String::new()
            }),
            "<visible >"
        );
        assert!(!called.get(), "a hidden tail must never be filtered again");
    }

    #[test]
    fn a_boundary_split_across_deltas_is_still_recognised() {
        let mut projector = DisplayProjector::default();
        projector.append("pre[TOOL", "pre[TOOL", str::to_owned);
        let shown = projector.append("_CALL] rest", "pre[TOOL_CALL] rest", |s| format!("{s}!"));
        assert_eq!(shown, "pre!");
    }

    #[test]
    fn a_rewound_full_text_resets_the_projection() {
        let mut projector = DisplayProjector::default();
        projector.append("some text", "some text", str::to_owned);
        projector.append("```document\nbody", "some text```document\nbody", |s| {
            s.to_owned()
        });
        let shown = projector.append("fresh", "fresh", str::to_owned);
        assert_eq!(shown, "fresh");
        assert!(!projector.structured_tail_hidden());
    }

    #[test]
    fn every_js_boundary_shape_is_detected() {
        for text in [
            "```create_document\n",
            "```python [",
            "<tool_call>",
            "<ns:function_call>",
            "<invoke ",
            "<||DSML||>",
            "{\"function\": \"x\"}",
            "<|assistant|>",
            "\nstdout: done",
        ] {
            let mut projector = DisplayProjector::default();
            let shown = projector.append(text, text, |prefix| format!("FILTERED:{prefix}"));
            assert!(
                shown.starts_with("FILTERED:"),
                "{text} did not open a boundary"
            );
            assert!(projector.structured_tail_hidden(), "{text}");
        }
    }
}

mod gate {
    use super::*;

    #[test]
    fn reasoning_prefix_candidates_wait_before_settling() {
        let mut gate = ThinkingAnalysisGate::default();
        let ctx = ThinkingGateContext::default();
        // A prefix of a candidate is not yet a decision.
        assert!(!gate.should_analyze("Let me th", ctx));
        assert!(gate.should_analyze("Let me think about it", ctx));
        // Once settled as reasoning, plain prose is no longer re-analysed.
        assert!(!gate.should_analyze("Let me think about it and more prose", ctx));
    }

    #[test]
    fn ordinary_answers_never_trigger_the_full_analysis() {
        let mut gate = ThinkingAnalysisGate::default();
        let ctx = ThinkingGateContext::default();
        assert!(!gate.should_analyze("Sure, I can help with that.", ctx));
        assert!(!gate.should_analyze("Sure, I can help with that. Here is the plan.", ctx));
    }

    #[test]
    fn namespaced_and_split_thinking_tags_force_the_full_analysis() {
        let mut gate = ThinkingAnalysisGate::default();
        let ctx = ThinkingGateContext::default();
        assert!(!gate.should_analyze("plain prose ", ctx));
        assert!(gate.should_analyze("plain prose <mm:thinking>hidden", ctx));

        let mut gate = ThinkingAnalysisGate::default();
        assert!(!gate.should_analyze("a<|channel>", ctx));
        assert!(gate.should_analyze("a<|channel>thought", ctx));
    }

    #[test]
    fn non_tag_reply_boundaries_are_detected_at_a_line_and_inline() {
        let mut gate = ThinkingAnalysisGate::default();
        let ctx = ThinkingGateContext {
            non_tag_thinking: true,
            ..ThinkingGateContext::default()
        };
        assert!(gate.should_analyze("reasoning\nSure, here is the answer", ctx));

        let mut gate = ThinkingAnalysisGate::default();
        assert!(gate.should_analyze("Some longer reasoning here. Absolutely, let's go", ctx));
    }

    #[test]
    fn a_thinking_delta_only_rechecks_after_the_grace_deadline() {
        let mut gate = ThinkingAnalysisGate::default();
        let before = ThinkingGateContext {
            is_thinking: true,
            now_ms: 100,
            recheck_at_ms: 200,
            ..ThinkingGateContext::default()
        };
        assert!(!gate.should_analyze("partial reasoning", before));
        let after = ThinkingGateContext {
            is_thinking: true,
            now_ms: 200,
            recheck_at_ms: 200,
            ..ThinkingGateContext::default()
        };
        assert!(gate.should_analyze("partial reasoning and more", after));
    }

    #[test]
    fn a_shorter_text_rewinds_the_cursor_and_reset_clears_everything() {
        let mut gate = ThinkingAnalysisGate::default();
        let ctx = ThinkingGateContext::default();
        gate.should_analyze("a fairly long answer", ctx);
        assert_eq!(gate.cursor(), 20);
        gate.should_analyze("short", ctx);
        assert_eq!(gate.cursor(), 5);
        gate.reset();
        assert_eq!(gate.cursor(), 0);
        assert!(gate.should_analyze("<think>restart", ctx));
    }
}

mod events {
    use super::*;

    #[test]
    fn the_closed_vocabulary_includes_all_new_and_unconsumed_events() {
        for name in [
            "skill_saved",
            "probe_start",
            "probe_result",
            "probe_done",
            "usage",
            "tool_calls",
            "tool_call_delta",
        ] {
            assert!(
                FrontendEventName::from_wire(name).is_some(),
                "{name} missing from the vocabulary"
            );
        }
        assert!(FrontendEventName::from_wire("totally_new_event").is_none());
    }

    #[test]
    fn usage_and_tool_events_have_real_consumers() {
        let mut dispatch = ChatDispatch::default();
        let usage = ChatEvent::from_wire(
            "usage",
            &json!({"data": {"input_tokens": 12, "output_tokens": 7}, "teacher": true}),
        )
        .expect("usage decodes");
        assert_eq!(
            dispatch.handle(&usage),
            DispatchEffect::RecordUsage {
                input_tokens: 12,
                output_tokens: 7,
                teacher: true,
            }
        );
        assert_eq!(dispatch.usage(), (12, 7));

        let first = ChatEvent::from_wire(
            "tool_call_delta",
            &json!({"index": 0, "name": "", "arg_delta": "{\"q\":"}),
        )
        .expect("delta decodes");
        assert_eq!(
            dispatch.handle(&first),
            DispatchEffect::AccumulateToolCallDelta {
                index: 0,
                name: String::new(),
                arguments: "{\"q\":".to_owned(),
            }
        );
        let second = ChatEvent::from_wire(
            "tool_call_delta",
            &json!({"index": 0, "name": "search", "arg_delta": "\"x\"}"}),
        )
        .expect("delta decodes");
        assert_eq!(
            dispatch.handle(&second),
            DispatchEffect::AccumulateToolCallDelta {
                index: 0,
                name: "search".to_owned(),
                arguments: "{\"q\":\"x\"}".to_owned(),
            }
        );
        let other = ChatEvent::ToolCallDelta {
            index: 1,
            name: "calc".to_owned(),
            arg_delta: "{}".to_owned(),
        };
        dispatch.handle(&other);
        assert_eq!(dispatch.tool_calls().len(), 2);
        assert_eq!(dispatch.tool_calls()[&0].arguments, "{\"q\":\"x\"}");

        // An authoritative set replaces the accumulated drafts.
        let calls = ChatEvent::from_wire(
            "tool_calls",
            &json!({"calls": [{"id": "c1", "name": "search", "arguments": "{}"}]}),
        )
        .expect("tool_calls decodes");
        assert_eq!(
            dispatch.handle(&calls),
            DispatchEffect::ReplaceToolCalls { count: 1 }
        );
        assert_eq!(dispatch.tool_calls().len(), 1);
        assert_eq!(dispatch.tool_calls()[&0].arguments, "{}");
    }

    #[test]
    fn skill_saved_and_failure_notes_carry_their_content() {
        let mut dispatch = ChatDispatch::default();
        let saved = ChatEvent::from_wire(
            "skill_saved",
            &json!({"name": "remember", "category": "Memory"}),
        )
        .expect("skill_saved decodes");
        assert_eq!(
            dispatch.handle(&saved),
            DispatchEffect::SkillSaved {
                name: "remember".to_owned(),
                category: Some("Memory".to_owned()),
            }
        );
        let failed = ChatEvent::from_wire("skill_save_failed", &json!({"reason": "disk full"}))
            .expect("failure decodes");
        assert_eq!(
            dispatch.handle(&failed),
            DispatchEffect::Failure {
                label: FailureKind::SkillSave.label(),
                reason: "disk full".to_owned(),
            }
        );
        let escalation = ChatEvent::Failure {
            kind: FailureKind::Escalation,
            reason: "no answer".to_owned(),
        };
        assert_eq!(
            dispatch.handle(&escalation),
            DispatchEffect::Failure {
                label: "Teacher could not solve it",
                reason: "no answer".to_owned(),
            }
        );
    }

    #[test]
    fn probe_events_drive_rows_and_the_summary_footer() {
        let mut dispatch = ChatDispatch::default();
        let start = ChatEvent::from_wire(
            "probe_start",
            &json!({"endpoint": "local", "model_count": 4, "skipped": 2}),
        )
        .expect("probe_start decodes");
        assert_eq!(
            dispatch.handle(&start),
            DispatchEffect::ProbeStart {
                endpoint: "local".to_owned(),
                model_count: 4,
                skipped: Some("2".to_owned()),
                error: None,
            }
        );

        let result = ChatEvent::from_wire(
            "probe_result",
            &json!({"status": "timeout", "model": "vendor/slow", "latency_ms": 9_000}),
        )
        .expect("probe_result decodes");
        assert_eq!(
            dispatch.handle(&result),
            DispatchEffect::ProbeResult {
                status: ProbeStatus::Timeout,
                model: "vendor/slow".to_owned(),
                latency_ms: Some(9_000),
                error: None,
            }
        );
        assert_eq!(ProbeStatus::Timeout.dot(), '\u{25d0}');
        assert_eq!(ProbeStatus::Ok.dot(), '\u{25cf}');
        assert_eq!(ProbeStatus::Failed.dot(), '\u{25cb}');
        assert_eq!(
            ProbeStatus::Ok.latency_color(Some(1_999)),
            "var(--color-success)"
        );
        assert_eq!(
            ProbeStatus::Ok.latency_color(Some(2_000)),
            "var(--color-blind-orange)"
        );

        let done = ChatEvent::from_wire("probe_done", &json!({"total": 4, "ok": 3}))
            .expect("probe_done decodes");
        assert_eq!(
            dispatch.handle(&done),
            DispatchEffect::ProbeDone {
                percent: 75,
                color: probe_summary_color(75),
                ok: 3,
                total: 4,
            }
        );
        assert_eq!(dispatch.probe_summary(), (3, 4));
        assert_eq!(probe_summary_color(100), "var(--color-success)");
        assert_eq!(probe_summary_color(50), "var(--color-blind-orange)");
        assert_eq!(probe_summary_color(49), "var(--color-error)");
    }

    #[test]
    fn terminal_and_done_events_settle_the_stream() {
        let mut dispatch = ChatDispatch::default();
        let terminal = ChatEvent::from_wire("agent_terminal", &json!({"model": "m"}))
            .expect("terminal decodes");
        assert_eq!(
            dispatch.handle(&terminal),
            DispatchEffect::MarkTerminal {
                kind: TerminalKind::Agent
            }
        );
        assert_eq!(terminal.event_name(), FrontendEventName::AgentTerminal);
        assert_eq!(
            dispatch.handle(&ChatEvent::Done),
            DispatchEffect::FinishStream
        );
        dispatch.reset();
        assert_eq!(dispatch.usage(), (0, 0));
    }
}

mod group {
    use super::*;

    fn participants() -> Vec<GroupParticipant> {
        vec![
            GroupParticipant::new("m1", "Model A").with_endpoint("http://a", None),
            GroupParticipant::new("m2", "Model B")
                .with_character("Alice", "Be kind.")
                .with_endpoint("http://b", Some("endpoint-2".into())),
        ]
    }

    #[test]
    fn round_robin_uses_an_explicit_fisher_yates_shuffle() {
        let mut draws = [0_usize, 1, 1].into_iter();
        assert_eq!(
            fisher_yates_turns(4, |_| draws.next().expect("draw available")),
            vec![3, 2, 1, 0]
        );
        let mut state = GroupSessionState::start(participants(), Some("parent".into()));
        assert_eq!(state.mode(), GroupMode::RoundRobin);
        assert_eq!(state.turn_order(|_| 0), vec![1, 0]);
        state.set_mode(GroupMode::Parallel);
        assert_eq!(state.turn_order(|_| 99), vec![0, 1]);
    }

    #[test]
    fn a_faulty_random_draw_cannot_produce_a_wrong_permutation() {
        let order = fisher_yates_turns(5, |_| usize::MAX);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn cross_injection_uses_character_names_and_skips_missing_sessions() {
        let mut state = GroupSessionState::start(participants(), None);
        state.push_participant_session(None);
        state.push_participant_session(Some("s1".into()));
        assert_eq!(cross_injections(&state, 0, "").len(), 0);
        let injections = cross_injections(&state, 0, "hello");
        assert_eq!(injections.len(), 1);
        assert_eq!(injections[0].0, "s1");
        assert_eq!(injections[0].1.role, MessageRole::User);
        assert_eq!(injections[0].1.content, "[Model A]: hello");
        assert_eq!(cross_injections(&state, 1, "hi").len(), 0);

        let mut both = GroupSessionState::start(participants(), None);
        both.push_participant_session(Some("s0".into()));
        both.push_participant_session(Some("s1".into()));
        let injections = cross_injections(&both, 0, "reply");
        assert_eq!(injections[0].1.content, "[Model A]: reply");
    }

    #[test]
    fn system_prompts_include_the_etiquette_and_persona() {
        let people = participants();
        let plain = group_system_prompt(&people[0], &people);
        assert_eq!(
            plain,
            format!("You are Model A in a group chat with Alice and the user. {GROUP_ETIQUETTE}")
        );
        let character = group_system_prompt(&people[1], &people);
        assert_eq!(
            character,
            format!(
                "Be kind.\n\nYou're in a group discussion with Model A and the user. \
                 {GROUP_ETIQUETTE} Stay in character."
            )
        );
        assert_eq!(group_parent_name(&people), "[GRP] Model A, Alice");
        assert_eq!(participant_session_name(&people[1]), "[GRP] Model B");
        assert_eq!(people[1].endpoint_id(), Some("endpoint-2"));
    }

    #[test]
    fn restore_only_accepts_an_active_matching_group() {
        let state = GroupSessionState::start(participants(), Some("parent".into()));
        let saved = state.to_json();
        assert_eq!(saved["active"], true);
        assert_eq!(saved["mode"], "round-robin");
        assert!(GroupSessionState::restore(&saved, "parent").is_some());
        assert!(GroupSessionState::restore(&saved, "other").is_none());
        let mut inactive = saved.clone();
        inactive["active"] = json!(false);
        assert!(GroupSessionState::restore(&inactive, "parent").is_none());
        let mut missing_mode = saved;
        missing_mode.as_object_mut().expect("object").remove("mode");
        let restored = GroupSessionState::restore(&missing_mode, "parent").expect("restored");
        assert_eq!(restored.mode(), GroupMode::Parallel);

        let mut stopped = GroupSessionState::start(participants(), Some("parent".into()));
        stopped.stop();
        assert!(!stopped.is_active());
        assert!(!stopped.can_send());
    }
}

mod cost_and_actions {
    use super::*;

    fn metrics(session: &str, cost: f64, run: Option<&str>) -> CostMetrics {
        CostMetrics {
            session: session.to_owned(),
            cost: Some(cost),
            run_id: run.map(str::to_owned),
            replay: ReplayState::Fresh,
            source: CostSource::Live,
        }
    }

    #[test]
    fn storage_keys_and_cap_are_stable() {
        use odysseus_ui::chat_ui::{
            COST_LEDGER_LOCK, MAX_COST_RUNS_PER_SESSION, MSG_ACTION_RECENTS_KEY, SESSION_COST_KEY,
            SESSION_COST_RUNS_KEY, USER_ACTION_RECENTS_KEY,
        };
        assert_eq!(SESSION_COST_KEY, "ody-session-cost");
        assert_eq!(SESSION_COST_RUNS_KEY, "ody-session-cost-runs");
        assert_eq!(COST_LEDGER_LOCK, "odysseus-session-cost-ledger");
        assert_eq!(MSG_ACTION_RECENTS_KEY, "odysseus-msg-actions-recent");
        assert_eq!(USER_ACTION_RECENTS_KEY, "odysseus-user-actions-recent");
        assert_eq!(MAX_COST_RUNS_PER_SESSION, 256);
    }

    #[test]
    fn a_run_id_makes_the_cost_write_replay_idempotent() {
        let mut ledger = CostLedger::default();
        let first = ledger.record(&metrics("s1", 0.5, Some("run-1")));
        assert_eq!(first.kind, CostDecisionKind::ByRun);
        assert!(first.needs_lock);
        let replay = ledger.record(&metrics("s1", 0.5, Some("run-1")));
        assert_eq!(replay.kind, CostDecisionKind::ByRun);
        assert!((ledger.session_cost("s1") - 0.5).abs() < f64::EPSILON);
        assert_eq!(ledger.run_count("s1"), 1);
    }

    #[test]
    fn direct_writes_are_suppressed_when_already_claimed_or_from_history() {
        let mut ledger = CostLedger::default();
        assert_eq!(
            ledger.record(&metrics("s1", 0.25, None)).kind,
            CostDecisionKind::Direct
        );
        let mut claimed = metrics("s1", 0.25, None);
        claimed.replay = ReplayState::Recorded;
        let skipped = ledger.record(&claimed);
        assert_eq!(skipped.kind, CostDecisionKind::Skipped);
        let mut pending = metrics("s1", 0.25, None);
        pending.replay = ReplayState::Pending;
        assert_eq!(ledger.record(&pending).kind, CostDecisionKind::Skipped);
        let mut historical = metrics("s1", 9.0, None);
        historical.source = CostSource::History;
        assert_eq!(ledger.record(&historical).kind, CostDecisionKind::Skipped);
        assert!((ledger.session_cost("s1") - 0.25).abs() < f64::EPSILON);
        ledger.reset("s1");
        assert_eq!(ledger.session_cost("s1"), 0.0);
    }

    #[test]
    fn the_oldest_runs_are_folded_into_base_at_256_entries() {
        let mut ledger = CostLedger::default();
        for i in 0..257 {
            let decision = ledger.record(&metrics("s1", 1.0, Some(&format!("run-{i:03}"))));
            if i == 256 {
                assert_eq!(decision.kind, CostDecisionKind::Compacted);
            }
        }
        assert_eq!(ledger.run_count("s1"), 256);
        assert!((ledger.session_cost("s1") - 257.0).abs() < f64::EPSILON);
    }

    #[test]
    fn action_recents_are_deduplicated_capped_and_drive_overflow() {
        let mut recent = vec!["a".to_owned()];
        track_action(&mut recent, "b");
        assert_eq!(recent, vec!["b", "a"]);
        track_action(&mut recent, "b");
        assert_eq!(recent, vec!["b", "a"]);
        for i in 0..12 {
            track_action(&mut recent, &format!("x{i}"));
        }
        assert_eq!(recent.len(), 10);

        let available = ["copy", "delete", "fork", "edit"].map(str::to_owned);
        let (visible, overflow) = visible_actions(&available, &[]);
        assert_eq!(visible, vec!["copy", "delete"]);
        assert_eq!(overflow, vec!["fork", "edit"]);
        let (visible, overflow) = visible_actions(&available, &["edit".to_owned()]);
        assert_eq!(visible, vec!["edit", "copy"]);
        assert_eq!(overflow, vec!["delete", "fork"]);
    }

    #[test]
    fn variants_render_raw_markdown_and_clamp_navigation() {
        let variants = [
            Variant {
                raw: "first".into(),
                html: "<b>stale</b>".into(),
                label: None,
            },
            Variant {
                raw: "second".into(),
                html: String::new(),
                label: Some(odysseus_ui::chat_ui::VariantLabel::Shorter),
            },
            Variant {
                raw: String::new(),
                html: "<i>legacy</i>".into(),
                label: Some(odysseus_ui::chat_ui::VariantLabel::Original),
            },
        ];
        assert_eq!(variants[0].render_source(), "first");
        assert_eq!(variants[2].render_source(), "<i>legacy</i>");
        assert!(VariantNav::new(1, None).is_none());
        let mut nav = VariantNav::new(3, None).expect("three variants");
        let state = nav.state();
        assert_eq!(state.index, 2);
        assert!(state.next_disabled);
        assert!(!state.prev_disabled);
        assert!(!nav.select(9));
        assert!(nav.step(-1));
        assert_eq!(nav.state().index, 1);
        assert_eq!(variants[1].label.expect("label").glyph(), '\u{2702}');
    }

    #[test]
    fn stopped_turns_only_offer_continue_when_there_is_partial_content() {
        assert_eq!(
            StoppedState::from_metadata(false, false),
            StoppedState::Active
        );
        assert_eq!(StoppedState::Active.label(), None);
        let interrupted = StoppedState::from_metadata(true, false);
        assert_eq!(interrupted.label(), Some("[Message interrupted]"));
        assert!(interrupted.can_continue());
        let cancelled = StoppedState::from_metadata(true, true);
        assert_eq!(cancelled.label(), Some("[Cancelled by user]"));
        assert!(!cancelled.can_continue());

        let long = "x".repeat(600);
        let prompt = continue_prompt(&long);
        assert!(prompt.contains(&"x".repeat(500)));
        assert!(!prompt.contains(&"x".repeat(501)));
        assert_eq!(
            continue_prompt("partial"),
            "Your previous response was interrupted. It ended with:\n\npartial\n\n\
             Do NOT repeat what you already said. Continue exactly from where you were cut off."
        );
    }

    #[test]
    fn wake_checks_are_suppressed_by_flags_or_the_envelope() {
        assert!(is_wake_check(
            WakeFlags::default(),
            "  [TASK] Self-check: s1"
        ));
        assert!(is_wake_check(
            WakeFlags {
                wake_check_in: true,
                ..WakeFlags::default()
            },
            "ordinary text"
        ));
        assert!(is_wake_check(
            WakeFlags {
                hidden_from_user_view: true,
                ..WakeFlags::default()
            },
            "ordinary text"
        ));
        assert!(!is_wake_check(
            WakeFlags::default(),
            "I need help with my task"
        ));
    }

    #[test]
    fn digit_activation_excludes_approval_cards_and_text_fields() {
        assert_eq!(
            ask_user_shortcut("2", false, false, Some("choice")),
            Some(1)
        );
        assert_eq!(ask_user_shortcut("1", false, false, None), Some(0));
        assert_eq!(ask_user_shortcut("3", true, false, None), None);
        assert_eq!(ask_user_shortcut("1", false, true, None), None);
        assert_eq!(
            ask_user_shortcut("1", false, false, Some("tool_approval")),
            None
        );
        assert_eq!(ask_user_shortcut("4", false, false, None), None);
    }
}

mod streams {
    use {
        super::*,
        odysseus_ui::chat_ui::{BackgroundStatus, StaleProbeOutcome, StaleSkipReason},
    };

    #[test]
    fn a_resume_reader_blocks_duplicate_reattach() {
        let mut streams = StreamLifecycle::default();
        streams.begin_stream("s1", 0);
        assert!(streams.has_active_stream("s1"));
        assert!(!streams.resume_begin("s1"));
        streams.finish("s1", true);
        assert!(!streams.has_active_stream("s1"));
        assert!(streams.resume_begin("s1"));
        assert!(streams.resuming("s1"));
        assert!(streams.has_active_stream("s1"));
        streams.resume_end("s1");
        assert!(!streams.has_active_stream("s1"));
    }

    #[test]
    fn a_saved_terminal_event_preserves_completion_across_detach_and_error() {
        let mut streams = StreamLifecycle::default();
        streams.begin_stream("s1", 0);
        streams.mark_terminal_saved("s1");
        assert!(streams.terminal_saved("s1"));
        assert_eq!(streams.detach("s1"), Some(BackgroundStatus::Completed));
        streams.note_background_error("s1");
        assert_eq!(
            streams.background_status("s1"),
            Some(BackgroundStatus::Completed)
        );

        let mut streams = StreamLifecycle::default();
        streams.begin_stream("s2", 0);
        assert_eq!(streams.detach("s2"), Some(BackgroundStatus::Running));
        streams.note_background_error("s2");
        assert_eq!(
            streams.background_status("s2"),
            Some(BackgroundStatus::Error)
        );
    }

    #[test]
    fn the_weblock_is_best_effort_and_named_per_session() {
        let mut streams = StreamLifecycle::default();
        assert_eq!(
            StreamLifecycle::lock_name("s1"),
            format!("{STREAM_LOCK_PREFIX}s1")
        );
        assert!(!streams.acquire_lock("s1", false));
        assert!(streams.acquire_lock("s1", true));
        assert_eq!(streams.lock_held_by(), Some("s1"));
        assert!(!streams.acquire_lock("s2", true));
        streams.release_lock();
        assert_eq!(streams.lock_held_by(), None);
    }

    #[test]
    fn the_fifteen_second_probe_only_unlocks_on_a_404() {
        let mut streams = StreamLifecycle::default();
        streams.begin_stream("s1", 0);
        assert!(streams.acquire_lock("s1", true));
        assert_eq!(
            streams.start_stale_probe(STALE_LOCAL_STREAM_MS - 1),
            StaleProbeOutcome::Skip(StaleSkipReason::RecentActivity)
        );
        assert_eq!(
            streams.start_stale_probe(STALE_LOCAL_STREAM_MS),
            StaleProbeOutcome::Probe
        );
        assert!(streams.probe_in_flight());
        assert_eq!(
            streams.start_stale_probe(STALE_LOCAL_STREAM_MS + 1),
            StaleProbeOutcome::Skip(StaleSkipReason::InFlight)
        );
        assert_eq!(
            streams.complete_stale_probe("s1", Some(200)),
            StaleProbeOutcome::Skip(StaleSkipReason::ServerHasStream)
        );
        assert!(!streams.probe_in_flight());
        assert_eq!(
            streams.start_stale_probe(STALE_LOCAL_STREAM_MS + 2),
            StaleProbeOutcome::Probe
        );
        assert_eq!(
            streams.complete_stale_probe("s1", Some(404)),
            StaleProbeOutcome::Unlock {
                session: "s1".to_owned()
            }
        );
        streams.apply_stale_unlock("s1");
        assert!(!streams.has_active_stream("s1"));
        assert_eq!(streams.lock_held_by(), None);
    }

    #[test]
    fn a_finished_stream_cannot_be_probed() {
        let mut streams = StreamLifecycle::default();
        assert_eq!(
            streams.start_stale_probe(1_000_000),
            StaleProbeOutcome::Skip(StaleSkipReason::NoForeground)
        );
        streams.begin_stream("s1", 0);
        streams.touch("s1", 900_000);
        assert_eq!(
            streams.start_stale_probe(900_010),
            StaleProbeOutcome::Skip(StaleSkipReason::RecentActivity)
        );
    }
}

mod notifications {
    use super::*;

    #[test]
    fn approval_clicks_are_intercepted_once_and_trusted_clicks_are_left_alone() {
        let mut interceptor = ApprovalInterceptor::default();
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: false,
                targets: ClickTargets::Ready,
                supports_request_submit: true,
            }),
            ApprovalClickAction::Ignore
        );
        interceptor.arm(0);
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: true,
                targets: ClickTargets::Ready,
                supports_request_submit: true,
            }),
            ApprovalClickAction::Ignore
        );
        assert!(interceptor.is_armed());
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: false,
                targets: ClickTargets::Ready,
                supports_request_submit: true,
            }),
            ApprovalClickAction::RequestSubmit
        );
        assert!(!interceptor.is_armed());
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: false,
                targets: ClickTargets::Ready,
                supports_request_submit: true,
            }),
            ApprovalClickAction::Ignore
        );

        interceptor.arm(0);
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: false,
                targets: ClickTargets::Ready,
                supports_request_submit: false,
            }),
            ApprovalClickAction::DispatchSubmit
        );
        interceptor.arm(0);
        assert_eq!(
            interceptor.click(ApprovalClick {
                is_trusted: false,
                targets: ClickTargets::MissingSendButton,
                supports_request_submit: true,
            }),
            ApprovalClickAction::Ignore
        );
        assert!(interceptor.is_armed());
    }

    #[test]
    fn the_interceptor_fail_safe_fires_at_sixty_seconds() {
        let mut interceptor = ApprovalInterceptor::default();
        interceptor.arm(0);
        assert!(!interceptor.timeout(APPROVAL_CLICK_TIMEOUT_MS - 1));
        assert!(interceptor.is_armed());
        assert!(interceptor.timeout(APPROVAL_CLICK_TIMEOUT_MS));
        assert!(!interceptor.is_armed());
    }

    #[test]
    fn browser_notifications_require_hidden_or_other_session_and_permission() {
        let visible_same = NotificationContext {
            hidden: false,
            current_session: "s1",
            permission: NotificationPermission::Granted,
        };
        assert!(
            notification_decision(
                NotificationPath::StreamComplete,
                "s1",
                "query",
                visible_same
            )
            .is_none()
        );

        let hidden = NotificationContext {
            hidden: true,
            current_session: "s1",
            permission: NotificationPermission::Granted,
        };
        let spec = notification_decision(NotificationPath::StreamComplete, "s1", "hello", hidden)
            .expect("hidden tab notifies");
        assert_eq!(spec.title, "Response Complete");
        assert_eq!(spec.body, "Response to \"hello\" is ready");
        assert_eq!(spec.tag, "stream-s1");
        assert_eq!(spec.auto_close_ms, 10_000);
        assert_eq!(spec.select_session, None);
        assert!(spec.focus_window);

        let denied = NotificationContext {
            permission: NotificationPermission::Denied,
            ..hidden
        };
        assert!(
            notification_decision(NotificationPath::StreamComplete, "s1", "hello", denied)
                .is_none()
        );
        let default = NotificationContext {
            permission: NotificationPermission::Default,
            ..hidden
        };
        assert!(
            notification_decision(NotificationPath::ResearchComplete, "s1", "", default).is_none()
        );

        let other = NotificationContext {
            hidden: false,
            current_session: "here",
            permission: NotificationPermission::Granted,
        };
        let research =
            notification_decision(NotificationPath::ResearchComplete, "there", "deep", other)
                .expect("other session notifies");
        assert_eq!(research.body, "Research on \"deep\" is ready");
        assert_eq!(research.tag, "research-there");
        assert_eq!(research.select_session.as_deref(), Some("there"));
        let no_query =
            notification_decision(NotificationPath::ResearchComplete, "there", "", other)
                .expect("other session notifies");
        assert_eq!(no_query.body, "Your deep research has completed");
    }

    #[test]
    fn notification_query_is_truncated_to_sixty_characters() {
        let query = "a".repeat(80);
        let context = NotificationContext {
            hidden: true,
            current_session: "s1",
            permission: NotificationPermission::Granted,
        };
        let spec = notification_decision(NotificationPath::StreamComplete, "s1", &query, context)
            .expect("notifies");
        assert_eq!(
            spec.body,
            format!("Response to \"{}\" is ready", "a".repeat(60))
        );
    }

    #[test]
    fn the_in_chat_toast_escapes_names_and_truncates_the_preview() {
        assert!(stream_done_toast("s1", "hello", &[], false).is_none());
        let sessions = vec![("s1".to_owned(), "My <chat>".to_owned())];
        let query = "b".repeat(60);
        let toast = stream_done_toast("s1", &query, &sessions, true).expect("toast");
        assert_eq!(toast.session_id, "s1");
        assert!(toast.scroll_history);
        // The Python escapes `<` only; `>` is left as-is.
        assert!(toast.body_html.contains("&lt;chat>"));
        assert!(toast.body_html.contains(&"b".repeat(50)));
        assert!(toast.body_html.contains("..."));
        let unknown = stream_done_toast("other", "", &sessions, true).expect("toast");
        assert!(unknown.body_html.contains("another session"));
        assert!(!unknown.body_html.contains("&mdash;"));
    }

    #[test]
    fn the_stream_error_classifier_fails_closed() {
        let terminal = terminal_stream_error(&json!({
            "text": "provider text",
            "error": {"message": "other"},
            "status": 503
        }));
        assert_eq!(terminal.message, "provider text");
        assert_eq!(terminal.name, "TerminalStreamError");
        assert!(!is_recoverable_stream_error(&terminal));
        assert_eq!(terminal_stream_error(&json!({})).message, "Error unknown");

        let type_error = StreamError {
            name: "TypeError".into(),
            message: "Failed to fetch".into(),
            terminal: false,
        };
        assert!(is_recoverable_stream_error(&type_error));
        for message in [
            "NetworkError: connection reset",
            "fetch failed",
            "stream timed out",
            "ECONNRESET",
        ] {
            assert!(
                is_recoverable_stream_error(&StreamError {
                    name: "Error".into(),
                    message: message.into(),
                    terminal: false,
                }),
                "{message} should be recoverable"
            );
        }
        for message in [
            "unsupported tool call",
            "json parse error",
            "HTTP 404 not found",
            "server 500 error",
            "unknown failure",
        ] {
            assert!(
                !is_recoverable_stream_error(&StreamError {
                    name: "Error".into(),
                    message: message.into(),
                    terminal: false,
                }),
                "{message} must not be retried"
            );
        }
        let flagged = stream_error_from_wire(&json!({
            "name": "Error",
            "message": "network down",
            "terminalStreamError": true
        }));
        assert!(!is_recoverable_stream_error(&flagged));
    }
}

mod provenance {
    use super::*;

    #[test]
    fn selected_and_answered_aliases_feed_the_right_bubble() {
        let mut holder = ModelRoute::default();
        let mut round = ModelRoute::default();
        let event = RouteEvent {
            selected_model: "requested-model".into(),
            answered_by: "answered-model".into(),
            is_round: true,
            ..RouteEvent::default()
        };
        apply_route_event(&event, &mut holder, Some(&mut round), "default-model");
        assert_eq!(round.requested_model, "requested-model");
        assert_eq!(round.actual_model, "answered-model");
        assert_eq!(holder.actual_model, "");

        let mut first = ModelRoute::default();
        let event = RouteEvent {
            requested_model: "primary".into(),
            model: "actual".into(),
            ..RouteEvent::default()
        };
        apply_route_event(&event, &mut first, None, "default");
        assert_eq!(first.requested_model, "primary");
        assert_eq!(first.actual_model, "actual");
    }

    #[test]
    fn endpoint_aliases_only_activate_when_endpoint_provenance_exists() {
        let mut holder = ModelRoute::default();
        let event = RouteEvent {
            selected_endpoint_id: Some("ep-1".into()),
            answered_by_endpoint_label: Some("Fallback endpoint".into()),
            ..RouteEvent::default()
        };
        apply_route_event(&event, &mut holder, None, "fallback-model");
        assert_eq!(holder.requested_model, "fallback-model");
        assert_eq!(holder.actual_model, "fallback-model");
        assert_eq!(holder.requested_endpoint_id.as_deref(), Some("ep-1"));
        assert_eq!(
            holder.requested_endpoint_label.as_deref(),
            Some("Selected route")
        );
        assert_eq!(
            holder.actual_endpoint_label.as_deref(),
            Some("Fallback endpoint")
        );
        assert_eq!(holder.actual_endpoint_id.as_deref(), Some("ep-1"));
    }

    #[test]
    fn a_new_round_inherits_the_active_route() {
        let source = ModelRoute {
            requested_model: "asked".into(),
            actual_model: "served".into(),
            requested_endpoint_id: Some("ep-1".into()),
            requested_endpoint_label: Some("Primary".into()),
            actual_endpoint_id: Some("ep-2".into()),
            actual_endpoint_label: Some("Fallback".into()),
        };
        let mut target = ModelRoute::default();
        inherit_route(&source, None, &mut target, "default");
        assert_eq!(target.requested_model, "asked");
        assert_eq!(target.actual_model, "served");
        assert_eq!(target.actual_endpoint_label.as_deref(), Some("Fallback"));

        let mut round_source = ModelRoute {
            requested_model: "round".into(),
            actual_model: "round-actual".into(),
            ..ModelRoute::default()
        };
        let mut inherited = ModelRoute::default();
        inherit_route(&source, Some(&round_source), &mut inherited, "default");
        assert_eq!(inherited.requested_model, "round");
        assert!(inherited.requested_endpoint_label.is_none());
        round_source.requested_endpoint_label = Some("Primary".into());
        let mut inherited = ModelRoute::default();
        inherit_route(&source, Some(&round_source), &mut inherited, "default");
        assert_eq!(
            inherited.requested_endpoint_label.as_deref(),
            Some("Primary")
        );
    }

    #[test]
    fn final_metrics_use_the_last_round_entry_for_the_active_bubble() {
        let metrics = MetricsRoute {
            requested_model: "asked".into(),
            model: "scalar".into(),
            round_models: vec!["r1".into(), "r2".into()],
            round_endpoint_ids: vec!["e1".into(), "e2".into()],
            round_endpoint_labels: vec!["L1".into(), "L2".into()],
            ..MetricsRoute::default()
        };
        let mut holder = ModelRoute::default();
        let mut round = ModelRoute::default();
        apply_metrics_route(&metrics, &mut holder, Some(&mut round), "default");
        assert_eq!(round.actual_model, "r2");
        assert_eq!(round.actual_endpoint_id.as_deref(), Some("e2"));
        assert_eq!(round.actual_endpoint_label.as_deref(), Some("L2"));
        assert_eq!(round.requested_model, "asked");

        let scalar_metrics = MetricsRoute {
            model: "scalar".into(),
            endpoint_label: Some("Scalar endpoint".into()),
            ..MetricsRoute::default()
        };
        let mut alone = ModelRoute::default();
        apply_metrics_route(&scalar_metrics, &mut alone, None, "default");
        assert_eq!(alone.actual_model, "scalar");
        assert_eq!(
            alone.actual_endpoint_label.as_deref(),
            Some("Scalar endpoint")
        );
    }
}

mod slash_registry {
    use super::*;

    const EXPECTED: [&str; 59] = [
        "chats",
        "toggle",
        "workspace",
        "memory",
        "skills",
        "reload-skills",
        "rag",
        "todo",
        "event",
        "setup",
        "demo",
        "tour-compare",
        "tour-cookbook",
        "tour-research",
        "tour-library",
        "tour-theme",
        "tour-settings",
        "tour-gallery",
        "tour-brain",
        "tour-task-1",
        "tour-task-2",
        "prompt",
        "theme",
        "settings",
        "open",
        "cookbook",
        "email",
        "notes",
        "tasks",
        "brain",
        "library",
        "gallery",
        "research",
        "compare",
        "mcp",
        "model",
        "models",
        "search",
        "find",
        "stats",
        "usage",
        "compact",
        "sh",
        "shortcuts",
        "help",
        "note",
        "flip",
        "roll",
        "8ball",
        "fortune",
        "odyssey",
        "ascii",
        "matrix",
        "cowsay",
        "wisdom",
        "uptime",
        "ping",
        "probe",
        "color",
    ];

    #[test]
    fn the_registry_has_exactly_59_unique_names_in_order() {
        let names: Vec<&str> = TOP_LEVEL_COMMANDS
            .iter()
            .map(|command| command.name)
            .collect();
        assert_eq!(names, EXPECTED);
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), 59, "a command name was duplicated");
    }

    #[test]
    fn no_user_bubble_is_exactly_four_commands() {
        let flagged: Vec<&str> = TOP_LEVEL_COMMANDS
            .iter()
            .filter(|command| command.no_user_bubble)
            .map(|command| command.name)
            .collect();
        assert_eq!(flagged, NO_USER_BUBBLE_COMMANDS);
        let workspace = TOP_LEVEL_COMMANDS
            .iter()
            .find(|command| command.name == "workspace")
            .expect("workspace");
        assert!(!shows_user_bubble(workspace));
        let chats = TOP_LEVEL_COMMANDS
            .iter()
            .find(|command| command.name == "chats")
            .expect("chats");
        assert!(shows_user_bubble(chats));
    }

    #[test]
    fn twelve_trailing_easter_eggs_are_hidden_but_dispatchable() {
        let eggs: Vec<&str> = TOP_LEVEL_COMMANDS
            .iter()
            .filter(|command| command.easter_egg)
            .map(|command| command.name)
            .collect();
        assert_eq!(eggs, EASTER_EGG_COMMANDS);
        assert_eq!(eggs.len(), 12);
        let autocomplete: Vec<&str> = autocomplete_commands()
            .iter()
            .map(|command| command.name)
            .collect();
        for name in EASTER_EGG_COMMANDS {
            assert!(
                !autocomplete.contains(&name),
                "/{name} leaked into autocomplete"
            );
            let input = format!("/{name}");
            assert_eq!(resolved_name(resolve_command(&input)), Some(name));
            assert!(resolved_hidden(resolve_command(&input)));
        }
        assert!(matches!(
            resolve_command("/dice"),
            SlashResolution::Command(command) if command.name == "roll"
        ));
    }

    #[test]
    fn aliases_resolve_with_pythons_last_definition_wins_rule() {
        assert_eq!(resolved_name(resolve_command("/s create")), Some("chats"));
        // Python builds the alias map in registry order: search redefines `ws`.
        assert_eq!(resolved_name(resolve_command("/ws")), Some("search"));
        assert_eq!(
            resolve_command("/unknown-command"),
            SlashResolution::Unknown
        );
    }

    fn resolved_name(resolution: SlashResolution<'_>) -> Option<&'static str> {
        match resolution {
            SlashResolution::Command(command) => Some(command.name),
            SlashResolution::Unknown => None,
        }
    }

    fn resolved_hidden(resolution: SlashResolution<'_>) -> bool {
        match resolution {
            SlashResolution::Command(command) => command.hidden,
            SlashResolution::Unknown => false,
        }
    }
}
