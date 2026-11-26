//! Behavioural tests for the phase-24.8 decision layers in
//! `odysseus_services::ops_extra`.
//!
//! Each test is a literal port of a Python source decision (search routes,
//! research stream/report, housekeeping defaults, topics route, output-target
//! capability and the sidecar table set). Every input is a constant: no socket,
//! route, clock, disk or scheduler is involved. The assertions are written so a
//! stub, an inverted default set, an unpinned fetch, a gzip header, a polling
//! stream or a claimed-but-absent DDL fails them.

use odysseus_services::{
    ops_extra::{
        CONVERSATIONS_TOPICS_ROUTE, ConnectMode, DEFAULT_SEARCH_COUNT, EMAIL_OUTPUT_CAPABILITY,
        FetchPlan, FetchPlanError, FetchRequirement, GENERIC_REPORT_HEADINGS,
        HOUSEKEEPING_CRON_ACTIONS, HOUSEKEEPING_DEFAULTS, HOUSEKEEPING_EVENT_ACTIONS, Header,
        HousekeepingDefault, HousekeepingTrigger, HttpMethod, LEGACY_POLL_INTERVAL_MS,
        MAX_SEARCH_COUNT, OUTPUT_TARGETS, OutputCapability, OutputTarget, REPORT_HTML_POLICY,
        RESEARCH_ROUTES, RESEARCH_STREAM_WAKE, RETIRED_HOUSEKEEPING_ACTIONS, ReportHtmlPolicy,
        ReportSource, ResearchStatus, Route, SEARCH_PROVIDER_IDS, SEARCH_ROUTES,
        SIDECAR_DDL_STATUS, SIDECAR_TABLES, SchedulerLoop, SidecarDdlStatus, StreamFrame,
        StreamWake, TOPICS_FAILURE_PREFIX, TopicsAuthorization, TriggerClassification,
        classify_housekeeping, conversations_topics, final_error, hero_image, is_delivery_tool,
        is_icon_logo_url, provenance_images, report_title, resolve_output_target, scheduler_loop,
        search_count, search_fetch_requirement, search_provider_allowed, search_query,
        search_time_filter, sidecar_ddl_missing, stream_frames, topics_authorization,
        validate_search_route,
    },
    topic::{Message, Session, SessionName, analyze_topics},
};

// ─── T4394 — search route contract and identity assertion ───────────────────

#[test]
fn search_route_table_is_exactly_the_python_four() {
    assert_eq!(
        SEARCH_ROUTES,
        [
            Route {
                method: HttpMethod::Get,
                path: "/api/search/config",
            },
            Route {
                method: HttpMethod::Post,
                path: "/api/search",
            },
            Route {
                method: HttpMethod::Get,
                path: "/api/search/providers",
            },
            Route {
                method: HttpMethod::Post,
                path: "/api/search/query",
            },
        ]
    );
}

#[test]
fn only_the_two_fetch_routes_require_pinned_identity() {
    let web_search = SEARCH_ROUTES[1];
    let provider_search = SEARCH_ROUTES[3];
    assert_eq!(
        search_fetch_requirement(web_search),
        Some(FetchRequirement::PinnedIdentity)
    );
    assert_eq!(
        search_fetch_requirement(provider_search),
        Some(FetchRequirement::PinnedIdentity)
    );
    for route in [SEARCH_ROUTES[0], SEARCH_ROUTES[2]] {
        assert_eq!(
            search_fetch_requirement(route),
            Some(FetchRequirement::Local),
            "{} performs no fetch",
            route.path
        );
    }
    // An unrecorded route is not silently treated as local.
    assert_eq!(
        search_fetch_requirement(Route {
            method: HttpMethod::Get,
            path: "/api/search/missing",
        }),
        None
    );
}

#[test]
fn a_compliant_fetch_plan_is_accepted_by_both_fetch_routes() {
    const IDENTITY: Header<'static> = Header {
        name: "Accept-Encoding",
        value: "identity",
    };
    let plan = FetchPlan {
        connect: ConnectMode::PinnedValidatedIp,
        headers: &[IDENTITY],
        accepts_compressed_response: false,
    };
    for route in [SEARCH_ROUTES[1], SEARCH_ROUTES[3]] {
        assert_eq!(validate_search_route(route, plan), Ok(()), "{}", route.path);
    }
}

#[test]
fn unpinned_or_compressed_plans_are_refused() {
    const IDENTITY: Header<'static> = Header {
        name: "Accept-Encoding",
        value: "identity",
    };
    let route = SEARCH_ROUTES[1];
    let valid = FetchPlan {
        connect: ConnectMode::PinnedValidatedIp,
        headers: &[IDENTITY],
        accepts_compressed_response: false,
    };
    assert_eq!(validate_search_route(route, valid), Ok(()));
    assert_eq!(
        validate_search_route(
            route,
            FetchPlan {
                connect: ConnectMode::ResolveAtConnect,
                ..valid
            }
        ),
        Err(FetchPlanError::UnpinnedConnect)
    );
    assert_eq!(
        validate_search_route(
            route,
            FetchPlan {
                headers: &[],
                ..valid
            }
        ),
        Err(FetchPlanError::MissingIdentityHeader)
    );
    assert_eq!(
        validate_search_route(
            route,
            FetchPlan {
                accepts_compressed_response: true,
                ..valid
            }
        ),
        Err(FetchPlanError::CompressedResponseAccepted)
    );
    assert_eq!(
        validate_search_route(
            Route {
                method: HttpMethod::Get,
                path: "/api/search/missing",
            },
            valid
        ),
        Err(FetchPlanError::UnknownRoute)
    );
}

#[test]
fn identity_header_assertion_is_case_insensitive_and_duplicate_intolerant() {
    const IDENTITY: Header<'static> = Header {
        name: "Accept-Encoding",
        value: "identity",
    };
    let route = SEARCH_ROUTES[3];
    let pinned = ConnectMode::PinnedValidatedIp;
    let lowercase = FetchPlan {
        connect: pinned,
        headers: &[Header {
            name: "accept-encoding",
            value: " IDENTITY ",
        }],
        accepts_compressed_response: false,
    };
    assert_eq!(validate_search_route(route, lowercase), Ok(()));

    let preseeded_gzip = FetchPlan {
        connect: pinned,
        headers: &[Header {
            name: "Accept-Encoding",
            value: "gzip, deflate",
        }],
        accepts_compressed_response: false,
    };
    assert_eq!(
        validate_search_route(route, preseeded_gzip),
        Err(FetchPlanError::ConflictingIdentityHeader)
    );

    let duplicate = FetchPlan {
        connect: pinned,
        headers: &[
            IDENTITY,
            Header {
                name: "accept-encoding",
                value: "identity",
            },
        ],
        accepts_compressed_response: false,
    };
    assert_eq!(
        validate_search_route(route, duplicate),
        Err(FetchPlanError::ConflictingIdentityHeader)
    );
}

#[test]
fn search_request_aliases_provider_and_count_follow_python() {
    assert_eq!(search_query(Some("  weather "), Some("q")), "weather");
    assert_eq!(search_query(Some(""), Some("news")), "news");
    // A whitespace-only `query` is truthy in Python: it is chosen, then trimmed.
    assert_eq!(search_query(Some("   "), Some("news")), "");
    assert_eq!(search_query(None, None), "");

    assert_eq!(search_time_filter(Some("all"), Some("week")), Some("all"));
    assert_eq!(search_time_filter(Some(""), Some(" week ")), Some("week"));
    assert_eq!(search_time_filter(None, Some("  ")), None);

    assert_eq!(SEARCH_PROVIDER_IDS.len(), 7);
    for provider in [
        "searxng",
        "brave",
        "duckduckgo",
        "google_pse",
        "tavily",
        "serper",
    ] {
        assert!(search_provider_allowed(provider), "{provider}");
    }
    assert!(!search_provider_allowed("disabled"));
    assert!(!search_provider_allowed("unknown"));
    assert!(!search_provider_allowed(""));

    assert_eq!(DEFAULT_SEARCH_COUNT, 10);
    assert_eq!(MAX_SEARCH_COUNT, 20);
    assert_eq!(search_count(None, None), 10);
    assert_eq!(search_count(Some("3"), Some("7")), 3);
    assert_eq!(search_count(Some("bad"), Some("7")), 10);
    assert_eq!(search_count(Some("100"), None), 20);
}

// ─── T4395 — research routes, broadcast stream and report provenance ───────

#[test]
fn research_route_table_is_exactly_the_python_fifteen() {
    assert_eq!(RESEARCH_ROUTES.len(), 15);
    let paths: Vec<&str> = RESEARCH_ROUTES.iter().map(|route| route.path).collect();
    assert_eq!(
        paths,
        [
            "/api/research/active",
            "/api/research/status/{session_id}",
            "/api/research/cancel/{session_id}",
            "/api/research/result/{session_id}",
            "/api/research/report/{session_id}",
            "/api/research/{session_id}/hide-image",
            "/api/research/{session_id}/unhide-images",
            "/api/research/library",
            "/api/research/detail/{session_id}",
            "/api/research/{session_id}/archive",
            "/api/research/{session_id}",
            "/api/research/start",
            "/api/research/stream/{session_id}",
            "/api/research/result-peek/{session_id}",
            "/api/research/spinoff/{session_id}",
        ]
    );
    assert_eq!(RESEARCH_ROUTES[10].method, HttpMethod::Delete);
}

#[test]
fn stream_wakes_on_broadcast_not_the_1500ms_poll() {
    assert_eq!(LEGACY_POLL_INTERVAL_MS, 1500);
    assert_eq!(RESEARCH_STREAM_WAKE, StreamWake::BroadcastChannel);
    assert_ne!(RESEARCH_STREAM_WAKE, StreamWake::TimerPoll);
}

#[test]
fn progress_is_emitted_only_when_it_changes() {
    let running = ResearchStatus {
        status: "running",
        progress: "{\"n\":1}",
        result: None,
    };
    assert_eq!(
        stream_frames(Some(running), None),
        vec![StreamFrame::Progress {
            status: "running".to_owned()
        }]
    );
    assert_eq!(
        stream_frames(Some(running), Some("{\"n\":1}")),
        Vec::<StreamFrame>::new()
    );
}

#[test]
fn terminal_status_emits_a_single_final_frame() {
    let done = ResearchStatus {
        status: "completed",
        progress: "{\"n\":1}",
        result: None,
    };
    assert_eq!(
        stream_frames(Some(done), Some("{\"n\":1}")),
        vec![StreamFrame::Final {
            status: "completed".to_owned(),
            error: None,
        }]
    );
    let changed = ResearchStatus {
        status: "completed",
        progress: "{\"n\":2}",
        result: None,
    };
    assert_eq!(
        stream_frames(Some(changed), Some("{\"n\":1}")),
        vec![
            StreamFrame::Progress {
                status: "completed".to_owned()
            },
            StreamFrame::Final {
                status: "completed".to_owned(),
                error: None,
            },
        ]
    );
}

#[test]
fn error_final_frame_truncates_to_five_hundred_characters() {
    let long = "é".repeat(600); // 600 chars, 1200 bytes.
    let frames = stream_frames(
        Some(ResearchStatus {
            status: "error",
            progress: "p",
            result: Some(&long),
        }),
        Some("p"),
    );
    assert_eq!(
        frames,
        vec![StreamFrame::Final {
            status: "error".to_owned(),
            error: Some("é".repeat(500)),
        }]
    );
    assert_eq!(final_error(&long).chars().count(), 500);
    let not_error = ResearchStatus {
        status: "cancelled",
        progress: "p",
        result: Some("ignored"),
    };
    assert_eq!(
        stream_frames(Some(not_error), Some("p")),
        vec![StreamFrame::Final {
            status: "cancelled".to_owned(),
            error: None,
        }]
    );
}

#[test]
fn missing_status_ends_the_stream_with_not_found() {
    assert_eq!(stream_frames(None, Some("p")), vec![StreamFrame::NotFound]);
    assert_eq!(stream_frames(None, None), vec![StreamFrame::NotFound]);
}

#[test]
fn report_title_prefers_the_first_non_generic_heading() {
    assert_eq!(GENERIC_REPORT_HEADINGS.len(), 15);
    let markdown = "# Executive Summary\n# Real Title about AI\n\nBody text.";
    let (title, body) = report_title(markdown, "question");
    assert_eq!(title, "Real Title about AI");
    assert!(!body.contains("Real Title about AI"));
    assert!(body.contains("Body text."));

    let h2_first = "## Early H2\n\n# Later H1\n";
    assert_eq!(report_title(h2_first, "question").0, "Later H1");
}

#[test]
fn report_title_with_only_generic_headings_falls_back_to_question() {
    let markdown = "## Summary\n\nBody";
    assert_eq!(
        report_title(markdown, "question"),
        ("question".to_owned(), markdown.to_owned())
    );
    assert_eq!(
        report_title("", "question"),
        ("question".to_owned(), String::new())
    );
}

#[test]
fn report_title_truncates_at_one_hundred_twenty_characters() {
    let markdown = format!("# {}\n", "x".repeat(130));
    assert_eq!(
        report_title(&markdown, "question").0,
        format!("{}...", "x".repeat(120))
    );
}

#[test]
fn icon_and_logo_urls_are_skipped_but_slug_matches_are_kept() {
    for url in [
        "https://example.com/icon.png",
        "https://example.com/logo.svg",
        "https://example.com/favicon.ico",
        "https://example.com/a/logo-v2.png",
        "https://example.com/a/icon_x.jpg",
    ] {
        assert!(is_icon_logo_url(url), "{url}");
    }
    for url in [
        "https://example.com/iconic-moment.jpg",
        "https://example.com/logos-history.png",
        "https://example.com/caption.jpg",
    ] {
        assert!(!is_icon_logo_url(url), "{url}");
    }
}

#[test]
fn provenance_only_accepts_unique_visible_https_source_images() {
    let sources = [
        ReportSource {
            image: "https://example.com/a.jpg",
        },
        ReportSource {
            image: "https://example.com/a.jpg",
        },
        ReportSource {
            image: "http://example.com/b.jpg",
        },
        ReportSource {
            image: "https://example.com/c.svg",
        },
        ReportSource {
            image: "https://cdn.shopify.com/s/files/1/0179/4388/7926/files/icon.png",
        },
        ReportSource {
            image: "https://example.com/hidden.jpg",
        },
        ReportSource {
            image: "https://example.com/d.jpg",
        },
        ReportSource { image: "" },
    ];
    let images = provenance_images(&sources, &["https://example.com/hidden.jpg"]);
    assert_eq!(
        images,
        ["https://example.com/a.jpg", "https://example.com/d.jpg"]
    );
    assert_eq!(hero_image(&images), Some("https://example.com/a.jpg"));
    assert_eq!(hero_image(&[]), None);
}

#[test]
fn report_html_is_sanitized_not_raw() {
    assert_eq!(REPORT_HTML_POLICY, ReportHtmlPolicy::SanitizeAllowlist);
    assert_ne!(REPORT_HTML_POLICY, ReportHtmlPolicy::Raw);
}

// ─── T4396 — the 11 housekeeping defaults ───────────────────────────────────

#[test]
fn housekeeping_has_exactly_eleven_rows_in_python_order() {
    let actions: Vec<&str> = HOUSEKEEPING_DEFAULTS.iter().map(|row| row.action).collect();
    assert_eq!(HOUSEKEEPING_DEFAULTS.len(), 11);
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
}

#[test]
fn event_and_cron_defaults_are_classified_five_and_six() {
    let events: Vec<&str> = HOUSEKEEPING_DEFAULTS
        .iter()
        .filter(|row| matches!(row.trigger, HousekeepingTrigger::Event { .. }))
        .map(|row| row.action)
        .collect();
    let crons: Vec<&str> = HOUSEKEEPING_DEFAULTS
        .iter()
        .filter(|row| matches!(row.trigger, HousekeepingTrigger::Cron { .. }))
        .map(|row| row.action)
        .collect();
    assert_eq!(events, HOUSEKEEPING_EVENT_ACTIONS);
    assert_eq!(crons, HOUSEKEEPING_CRON_ACTIONS);
    assert_eq!(events.len(), 5);
    assert_eq!(crons.len(), 6);
    // The old "6 event / 5 cron" inversion must stay observable as a failure.
    assert_ne!(events.len(), 6);
    assert_ne!(crons.len(), 5);
}

#[test]
fn every_cron_default_ships_paused_with_its_exact_expression() {
    let crons: Vec<(&str, &str)> = HOUSEKEEPING_DEFAULTS
        .iter()
        .filter_map(|row| match row.trigger {
            HousekeepingTrigger::Cron { expression } => Some((row.action, expression)),
            HousekeepingTrigger::Event { .. } => None,
        })
        .collect();
    assert_eq!(
        crons,
        [
            ("summarize_emails", "0 */2 * * *"),
            ("draft_email_replies", "0 */2 * * *"),
            ("email_auto_translate", "0 */2 * * *"),
            ("extract_email_events", "0 */1 * * *"),
            ("classify_events", "0 6,18 * * *"),
            ("check_email_urgency", "0 * * * *"),
        ]
    );
    assert!(
        HOUSEKEEPING_DEFAULTS
            .iter()
            .filter(|row| matches!(row.trigger, HousekeepingTrigger::Cron { .. }))
            .all(HousekeepingDefault::ship_paused)
    );
    assert!(
        HOUSEKEEPING_DEFAULTS
            .iter()
            .filter(|row| matches!(row.trigger, HousekeepingTrigger::Event { .. }))
            .all(|row| !row.ship_paused())
    );
    let urgency = HOUSEKEEPING_DEFAULTS
        .iter()
        .find(|row| row.action == "check_email_urgency")
        .expect("canonical row exists");
    assert_eq!(urgency.old_cron_expressions, &["*/15 * * * *"]);
}

#[test]
fn event_defaults_have_threshold_five_and_no_legacy_cron() {
    let events: Vec<(&str, &str, u8)> = HOUSEKEEPING_DEFAULTS
        .iter()
        .filter_map(|row| match row.trigger {
            HousekeepingTrigger::Event { event, count } => Some((row.action, event, count)),
            HousekeepingTrigger::Cron { .. } => None,
        })
        .collect();
    assert_eq!(
        events,
        [
            ("tidy_sessions", "session_created", 5),
            ("tidy_documents", "document_created", 5),
            ("consolidate_memory", "memory_added", 5),
            ("tidy_research", "research_completed", 5),
            ("audit_skills", "skill_added", 5),
        ]
    );
    assert!(
        HOUSEKEEPING_DEFAULTS
            .iter()
            .all(|row| row.old_cron_expressions.is_empty() || row.action == "check_email_urgency")
    );
}

#[test]
fn retired_and_unknown_actions_fail_closed() {
    for action in HOUSEKEEPING_EVENT_ACTIONS {
        assert_eq!(classify_housekeeping(action), TriggerClassification::Event);
    }
    for action in HOUSEKEEPING_CRON_ACTIONS {
        assert_eq!(classify_housekeeping(action), TriggerClassification::Cron);
    }
    assert_eq!(RETIRED_HOUSEKEEPING_ACTIONS.len(), 3);
    for action in RETIRED_HOUSEKEEPING_ACTIONS {
        assert_eq!(
            classify_housekeeping(action),
            TriggerClassification::Retired
        );
    }
    assert_eq!(classify_housekeeping(""), TriggerClassification::Unknown);
    assert_eq!(
        classify_housekeeping("unknown_action"),
        TriggerClassification::Unknown
    );
}

#[test]
fn scheduler_loops_match_the_trigger_family() {
    let loops: Vec<_> = HOUSEKEEPING_DEFAULTS.iter().map(scheduler_loop).collect();
    assert_eq!(loops.len(), 11);
    assert_eq!(
        loops
            .iter()
            .filter(|kind| **kind == SchedulerLoop::EventThreshold)
            .count(),
        5
    );
    assert_eq!(
        loops
            .iter()
            .filter(|kind| **kind == SchedulerLoop::CronTick)
            .count(),
        6
    );
    assert_eq!(
        scheduler_loop(&HOUSEKEEPING_DEFAULTS[0]),
        SchedulerLoop::EventThreshold
    );
    assert_eq!(
        scheduler_loop(&HOUSEKEEPING_DEFAULTS[10]),
        SchedulerLoop::EventThreshold
    );
}

// ─── T4397 — GET /api/conversations/topics ──────────────────────────────────

#[test]
fn topics_route_contract_is_a_single_get() {
    assert_eq!(CONVERSATIONS_TOPICS_ROUTE.method, HttpMethod::Get);
    assert_eq!(CONVERSATIONS_TOPICS_ROUTE.path, "/api/conversations/topics");
    assert_eq!(TOPICS_FAILURE_PREFIX, "Topic analysis failed: ");
}

#[test]
fn anonymous_topics_request_fails_closed() {
    assert_eq!(topics_authorization(None), TopicsAuthorization::Anonymous);
    assert_eq!(
        topics_authorization(Some("")),
        TopicsAuthorization::Anonymous
    );
    assert_eq!(
        topics_authorization(Some("alice")),
        TopicsAuthorization::Owner("alice")
    );
}

#[test]
fn topics_route_delegates_to_analyze_topics() {
    let sessions = [Session {
        id: "abc123".to_owned(),
        owner: Some("alice".to_owned()),
        name: SessionName::Value("Chat".to_owned()),
        archived: false,
        history: vec![Message {
            content: "I wrote some Python code.".to_owned(),
            role: Some("user".to_owned()),
        }],
    }];
    let owned = conversations_topics(&sessions, Some("alice"));
    assert_eq!(owned, analyze_topics(&sessions, Some("alice")));
    assert_eq!(owned.total_topics, 1);
    assert_eq!(conversations_topics(&sessions, None).total_topics, 0);
    assert_eq!(conversations_topics(&sessions, Some("bob")).total_topics, 0);
}

// ─── T4398 — typed email output-target capability ──────────────────────────

#[test]
fn email_output_target_is_typed_disabled_with_a_501_reason() {
    assert_eq!(
        EMAIL_OUTPUT_CAPABILITY,
        OutputCapability::Disabled {
            status: 501,
            reason: "Email task output needs Phase 15 SMTP delivery; not available in this build",
        }
    );
    assert_ne!(
        EMAIL_OUTPUT_CAPABILITY,
        OutputCapability::Available,
        "no fake email success"
    );
    assert_eq!(
        resolve_output_target("email"),
        OutputTarget::Email(EMAIL_OUTPUT_CAPABILITY)
    );
    assert_ne!(
        resolve_output_target("email"),
        OutputTarget::Email(OutputCapability::Available)
    );
}

#[test]
fn builtin_output_targets_advertise_all_three_but_email_is_disabled() {
    assert_eq!(OUTPUT_TARGETS.len(), 3);
    assert_eq!(
        OUTPUT_TARGETS.map(|target| (target.value, target.label)),
        [
            ("session", "Session"),
            ("notification", "Notification"),
            ("email", "Email me"),
        ]
    );
    assert_eq!(OUTPUT_TARGETS[0].capability, OutputCapability::Available);
    assert_eq!(OUTPUT_TARGETS[1].capability, OutputCapability::Available);
    assert_eq!(OUTPUT_TARGETS[2].capability, EMAIL_OUTPUT_CAPABILITY);
}

#[test]
fn delivery_tool_detection_uses_python_verb_and_non_delivery_lists() {
    for name in [
        "send_email",
        "notify_user",
        "post_report",
        "publish_notes",
        "draft_reply",
        "dispatch_email",
        "deliver_result",
    ] {
        assert!(is_delivery_tool(name), "{name}");
    }
    for name in [
        "search_email",
        "list_emails",
        "get_email",
        "read_email",
        "fetch_email",
        "view_email",
        "tag_email",
        "label_email",
        "move_email",
        "archive_email",
        "delete_email",
        "mark_email",
        "schedule_email",
        "email_search_tool",
    ] {
        assert!(!is_delivery_tool(name), "{name}");
    }
}

#[test]
fn unknown_output_target_fails_closed() {
    assert_eq!(resolve_output_target("session"), OutputTarget::Session);
    assert_eq!(
        resolve_output_target("notification"),
        OutputTarget::Notification
    );
    assert_eq!(
        resolve_output_target("send_email"),
        OutputTarget::DeliveryTool
    );
    assert_eq!(resolve_output_target(""), OutputTarget::Unknown);
    assert_eq!(resolve_output_target("search_email"), OutputTarget::Unknown);
}

// ─── T4407 — the 14 sidecar tables and the DDL gap ──────────────────────────

#[test]
fn sidecar_table_set_is_exactly_fourteen() {
    assert_eq!(SIDECAR_TABLES.len(), 14);
    assert_eq!(
        SIDECAR_TABLES,
        [
            "scheduled_emails",
            "email_summaries",
            "email_ai_replies",
            "email_translations",
            "email_tags",
            "email_calendar_extractions",
            "email_urgency_alerts",
            "email_event_seen",
            "email_message_index",
            "email_body_preview_cache",
            "email_attachment_metadata_cache",
            "email_boundaries",
            "sender_signatures",
            "email_away_replies",
        ]
    );
    assert!(SIDECAR_TABLES.contains(&"email_away_replies"));
    assert!(!SIDECAR_TABLES.contains(&"email_accounts"));
    assert!(!SIDECAR_TABLES.contains(&"scheduled_tasks"));
}

#[test]
fn ddl_coverage_finds_a_single_missing_table() {
    let mut ddl = String::new();
    for table in SIDECAR_TABLES
        .iter()
        .filter(|table| **table != "email_away_replies")
    {
        ddl.push_str("CREATE TABLE IF NOT EXISTS ");
        ddl.push_str(table);
        ddl.push_str(" (id TEXT PRIMARY KEY);\n");
    }
    assert_eq!(sidecar_ddl_missing(&ddl), ["email_away_replies"]);
    ddl.push_str("create table `email_away_replies` (id TEXT);\n");
    assert_eq!(sidecar_ddl_missing(&ddl), Vec::<&str>::new());
}

#[test]
fn empty_or_partial_ddl_is_reported_as_full_gap() {
    assert_eq!(sidecar_ddl_missing(""), SIDECAR_TABLES.to_vec());
    let partial = "CREATE TABLE scheduled_emails (id TEXT); CREATE TABLE unrelated (id TEXT);";
    let missing = sidecar_ddl_missing(partial);
    assert_eq!(missing.len(), 13);
    assert!(!missing.contains(&"scheduled_emails"));
    assert!(missing.contains(&"email_away_replies"));
}

#[test]
fn current_ddl_status_is_honestly_missing() {
    assert!(matches!(
        SIDECAR_DDL_STATUS,
        SidecarDdlStatus::Missing { .. }
    ));
    assert_ne!(SIDECAR_DDL_STATUS, SidecarDdlStatus::Present);
}
