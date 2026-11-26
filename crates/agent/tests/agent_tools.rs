//! Integration tests for the pure agent tool decisions.
//!
use std::{collections::BTreeSet, mem::size_of};

use {odysseus_agent::agent_tools::*, serde_json::json};

#[test]
fn tool_mode_route_honours_endpoint_capability_and_hard_blocks() {
    let api = agent_route_tool_mode(EndpointRouteInput {
        url: "https://api.openai.com/v1",
        model: "gpt-4o-mini",
        supports_tools: None,
    });
    assert!(api.is_api_model);

    let blocked = agent_route_tool_mode(EndpointRouteInput {
        url: "https://api.openai.com/v1",
        model: "gpt-4o-mini",
        supports_tools: Some(false),
    });
    assert!(!blocked.is_api_model);

    let forced = agent_route_tool_mode(EndpointRouteInput {
        url: "https://api.openai.com/v1",
        model: "deepseek-r1",
        supports_tools: None,
    });
    assert!(!forced.is_api_model);

    let override_block = agent_route_tool_mode(EndpointRouteInput {
        url: "https://api.openai.com/v1",
        model: "deepseek-r1",
        supports_tools: Some(true),
    });
    assert!(override_block.is_api_model);
}

#[test]
fn ollama_urls_are_detected_without_a_url_crate() {
    let native = agent_route_tool_mode(EndpointRouteInput {
        url: "http://localhost:11434/api/chat",
        model: "qwen3:8b",
        supports_tools: None,
    });
    assert!(native.is_ollama_native);
    assert!(!native.is_api_model);

    let compat = agent_route_tool_mode(EndpointRouteInput {
        url: "http://127.0.0.1:11434/v1/chat/completions",
        model: "qwen3:8b",
        supports_tools: None,
    });
    assert!(compat.ollama_openai_compat);
    assert!(!compat.is_api_model);

    assert!(is_local_openai_compat_url("http://192.168.1.5:1234/v1/"));
    assert!(is_local_openai_compat_url("http://10.0.0.2/v1"));
    assert!(is_local_openai_compat_url("http://172.20.1.1/v1"));
    assert!(!is_local_openai_compat_url("http://172.32.1.1/v1"));
    assert!(is_ollama_native_url("https://ollama.com/api/chat"));
    assert!(!is_ollama_native_url("https://api.openai.com/v1"));
}

#[test]
fn finetune_routes_clamp_the_tool_set() {
    let base = BTreeSet::from(["bash".to_owned(), "create_document".to_owned()]);
    let qwen = FinetuneRouteInput {
        model: "odysseus-qwen3-doc",
        domains: &BTreeSet::from(["documents"]),
        active_document_relevant: false,
        prompt_active_document: false,
        runtime_skill_tools: false,
        guide_only: false,
        recent_notes_context: false,
        last_user: "write me a document",
    };
    let modes = route_finetune_modes(qwen);
    assert!(modes.is_ody && modes.doc_mode && modes.doc_stream_create);
    let routed = route_relevant_tools(Some(&base), modes, false).expect("retrieval happened");
    assert_eq!(
        routed,
        BTreeSet::from([
            "create_document".to_owned(),
            "ask_user".to_owned(),
            "update_plan".to_owned()
        ])
    );

    let mut routed = BTreeSet::from(["bash".to_owned(), "create_document".to_owned()]);
    let mut with_base = base.clone();
    let removed =
        prune_document_file_tools(&mut with_base, &mut routed, true, &BTreeSet::new(), 0, None);
    assert_eq!(removed, vec!["bash".to_owned()]);
    assert!(!routed.contains("bash"));
    assert!(!with_base.contains("bash"));

    let active_doc = FinetuneRouteInput {
        prompt_active_document: true,
        ..qwen
    };
    let active_modes = route_finetune_modes(active_doc);
    assert!(!active_modes.doc_stream_create);
    let active_tools =
        route_relevant_tools(Some(&base), active_modes, true).expect("retrieval happened");
    assert!(active_tools.contains("edit_document"));
    assert!(!active_tools.contains("create_document"));

    let notes = FinetuneRouteInput {
        model: "odysseus-qwen3-notes",
        domains: &BTreeSet::new(),
        active_document_relevant: false,
        prompt_active_document: false,
        runtime_skill_tools: false,
        guide_only: false,
        recent_notes_context: false,
        last_user: "buy milk",
    };
    let notes_modes = route_finetune_modes(notes);
    assert!(notes_modes.notes_mode);
    let notes_tools =
        route_relevant_tools(Some(&base), notes_modes, false).expect("retrieval happened");
    assert!(notes_tools.contains("manage_notes"));

    let guard = FinetuneRouteInput {
        runtime_skill_tools: true,
        ..notes
    };
    assert!(!route_finetune_modes(guard).notes_mode);
    assert!(route_relevant_tools(None, route_finetune_modes(guard), false).is_none());
}

#[test]
fn schema_filter_keeps_loop_primitives_and_drops_disabled_tools() {
    let rag = schemas_for_route(false, true);
    assert!(rag.filtered);
    assert_eq!(rag.names, &["ask_user", "update_plan"]);

    let admin = schemas_for_route(true, true);
    assert!(admin.names.contains(&"manage_tokens"));

    let candidates = BTreeSet::from([
        "bash".to_owned(),
        "generate_image".to_owned(),
        "ask_user".to_owned(),
    ]);
    let filtered =
        filter_disabled_schemas(&candidates, &BTreeSet::from(["bash".to_owned()]), false);
    assert_eq!(filtered, BTreeSet::from(["ask_user".to_owned()]));

    assert!(detect_admin_intent(&[ChatMessage::user("rename my chats")]));
    assert!(!detect_admin_intent(&[ChatMessage::user(
        "what is the weather"
    )]));
    assert!(detect_mcp_keyword("book a calendar event"));
}

#[test]
fn message_helpers_preserve_order_and_count_tool_payload() {
    let messages = vec![
        ChatMessage::user("first"),
        ChatMessage {
            role: Role::Assistant,
            content: MessageContent::Opaque,
            tool_calls: vec![("bash".to_owned(), "x".repeat(40))],
        },
        ChatMessage::user("second"),
    ];
    assert_eq!(last_user_text(&messages), "second");
    assert_eq!(user_turn_count(&messages), 2);
    let inserted = insert_before_latest_user(&messages, ChatMessage::user("context"));
    assert_eq!(last_user_text(&inserted[2..3]), "context");
    assert_eq!(last_user_text(&inserted[3..]), "second");
    let estimate = estimate_tokens(&messages);
    assert!(estimate > 4 + 4 + 4);
    assert!(size_of::<ToolIntent>() <= 48);
}

#[test]
fn qwen_text_artifacts_are_repaired_only_at_word_boundaries() {
    assert_eq!(
        normalize_ody_qwen_text_artifacts("Assistan and documen, but assistant stays"),
        "assistant and document, but assistant stays"
    );
    assert_eq!(
        normalize_ody_qwen_text_artifacts("I don' know"),
        "I don't know"
    );
    assert_eq!(normalize_ody_qwen_text_artifacts(""), "");
    assert_eq!(
        strip_doc_model_artifacts("x<|im_start|>assistant\nok<|im_end|>"),
        "x\nok"
    );
    assert_eq!(strip_doc_model_artifacts("a|end||end||assistant|b"), "ab");
}

#[test]
fn document_fences_are_normalized_for_create_and_update() {
    assert_eq!(
        normalize_truncated_document_tool_fences("```update_documen\n<<FIND>x<<END>"),
        "```update_document\n<<<FIND>>>\nx\n<<<END>>>"
    );
    assert_eq!(
        normalize_truncated_document_tool_fences("```update_document\ntext"),
        "```update_document\ntext"
    );
    assert_eq!(
        normalize_stream_document_fences("```documen\nTitle\nmarkdown\nhello", "create_document"),
        "```create_document\nTitle\nmarkdown\nhello"
    );
    assert_eq!(
        normalize_stream_document_fences(
            "```document\nTitle\nmarkdown\nhello\n```",
            "update_document"
        ),
        "```update_document\nhello```"
    );
    let events = document_stream_events(&ToolBlock {
        tool_type: "create_document".to_owned(),
        content: "Title\npython\nprint(1)".to_owned(),
    });
    assert_eq!(events.len(), 2);
    assert_eq!(
        events[0].to_json(),
        json!({"type": "doc_stream_open", "title": "Title", "language": "python"})
    );
    assert_eq!(
        events[1].to_json(),
        json!({"type": "doc_stream_delta", "content": "print(1)"})
    );
    let update = document_stream_events(&ToolBlock {
        tool_type: "update_document".to_owned(),
        content: " new ".to_owned(),
    });
    assert_eq!(update[1].to_json()["content"], "new");
    assert_eq!(
        document_stream_events(&ToolBlock {
            tool_type: "bash".to_owned(),
            content: "x".to_owned(),
        }),
        Vec::new()
    );
}

#[test]
fn classifier_promotes_actions_and_vetoes_explanatory_questions() {
    let calendar = classify_tool_intent("Can you add an entry to my calendar tomorrow?");
    assert!(calendar.needs_tools);
    assert_eq!(calendar.category, "calendar");

    let vetoed = classify_tool_intent("Can you explain how to add an event to my calendar?");
    assert!(!vetoed.needs_tools);
    assert_eq!(vetoed.reason, "explanatory feature question");

    assert_eq!(classify_tool_intent("").reason, "empty message");
    assert_eq!(classify_tool_intent("hello there").category, "");

    let cases = [
        ("Remind me to call dad", "notes"),
        ("send an email to Sam", "email"),
        ("open my inbox", "ui"),
        ("search the web for the new train timetable", "web"),
        ("research the history of the printing press", "research"),
        ("fix the failing test in this repo", "workspace"),
        ("ssh into the gpu box", "shell"),
    ];
    for (text, category) in cases {
        let intent = classify_tool_intent(text);
        assert!(intent.needs_tools, "{text} was not promoted");
        assert_eq!(intent.category, category, "{text} got the wrong category");
    }
    assert_eq!(ROUTING_PATTERNS.len(), 61);
    assert!(message_needs_tools("check my inbox"));
    assert!(!message_needs_tools("What does the grep command do?"));
}

#[test]
fn custom_pattern_vocabulary_still_respects_the_veto() {
    let pattern = Pattern::compile(r"\bdeploy\b").expect("valid pattern");
    assert!(message_needs_tools_with(
        "please deploy the app",
        std::slice::from_ref(&pattern)
    ));
    assert!(!message_needs_tools_with(
        "can you explain how to deploy",
        &[pattern]
    ));
    assert!(Pattern::compile(r"\bdeploy\b").is_some_and(|p| p.is_match("DEPLOY")));
    assert!(Pattern::compile(r"(?:unterminated").is_none());
}

#[test]
fn metrics_buckets_and_verifier_inputs_are_deterministic() {
    let messages = vec![ChatMessage::user("hello")];
    let metrics = compute_final_metrics(
        &messages,
        FinalMetricsInput {
            full_response: "world",
            total_duration: 2.0,
            time_to_first_token: 0.5,
            context_length: 100,
            real_input_tokens: 10,
            real_output_tokens: 20,
            has_real_usage: true,
            request_context_tokens: 0,
            last_round_input_tokens: 8,
            backend_gen_tps: 12.345,
            backend_prefill_tps: 3.456,
            model: "test-model",
            round_models: &["test-model".to_owned()],
            round_endpoint_ids: &["ep-1".to_owned()],
            round_endpoint_labels: &["local".to_owned()],
        },
        &[json!({"tool": "bash", "exit_code": 1})],
        &["round".to_owned()],
        &[("prompt", 0.12)],
    );
    assert_eq!(metrics["input_tokens"], 10);
    assert_eq!(metrics["tokens_per_second"], 12.35);
    assert_eq!(metrics["tps_source"], "backend");
    assert_eq!(metrics["request_context_tokens"], 8);
    assert_eq!(metrics["context_percent"], 8.0);
    assert_eq!(metrics["agent_prep_time"], 0.12);
    assert_eq!(metrics["round_models"][0], "test-model");
    assert_eq!(metrics["round_endpoint_ids"][0], "ep-1");
    assert_eq!(metrics["round_endpoint_labels"][0], "local");
    assert_eq!(metrics["usage_source"], "real");

    let estimated = compute_final_metrics(
        &messages,
        FinalMetricsInput {
            has_real_usage: false,
            backend_gen_tps: 0.0,
            total_duration: 4.0,
            context_length: 0,
            request_context_tokens: 0,
            last_round_input_tokens: 0,
            real_input_tokens: 0,
            real_output_tokens: 0,
            time_to_first_token: 0.0,
            backend_prefill_tps: 0.0,
            model: "m",
            full_response: "abcd",
            round_models: &[],
            round_endpoint_ids: &[],
            round_endpoint_labels: &[],
        },
        &[],
        &[],
        &[],
    );
    assert_eq!(estimated["usage_source"], "estimated");
    assert_eq!(estimated["input_tokens"], 1);
    assert_eq!(estimated["tokens_per_second"], 0.25);
    assert_eq!(estimated["tps_source"], "computed");

    let bucket = UsageBucket {
        round: 1,
        model: "m".to_owned(),
        endpoint_id: None,
        endpoint_label: None,
        endpoint_cost_tracked: Some(false),
        input_tokens: 3,
        output_tokens: 4,
        usage_source: UsageSource::Real,
    };
    let summary = usage_bucket_summary(std::slice::from_ref(&bucket));
    assert_eq!(summary["total_tokens"], 7);
    assert_eq!(summary["usage_source"], "real");
    assert_eq!(usage_bucket_summary(&[]), json!({}));
    let mut mixed = bucket.clone();
    mixed.usage_source = UsageSource::Estimated;
    assert_eq!(
        usage_bucket_summary(&[bucket, mixed])["usage_source"],
        "mixed"
    );
}

#[test]
fn verifier_snapshot_and_verdict_are_deterministic() {
    let snapshot = build_actions_snapshot(&[json!({
        "tool": "bash",
        "command": "ls",
        "output": "a file",
        "exit_code": 2,
    })]);
    assert!(snapshot.contains("[bash] ls (exit 2)"));
    assert!(snapshot.contains("-> a file"));
    assert!(should_run_verifier(&[json!({"tool": "write_file"})]));
    assert!(!should_run_verifier(&[json!({"tool": "read_file"})]));

    let prompt = verifier_prompt("write a file", &snapshot);
    assert!(prompt.contains("<user_request>\nwrite a file\n</user_request>"));
    assert!(prompt.contains("VERIFICATION: SUCCESS"));
    assert_eq!(strip_think_blocks("<think>secret</think>ok"), "ok");
    assert_eq!(
        verifier_failures("VERIFICATION: SUCCESS\nVERIFICATION: FAIL: missing file; wrong name"),
        vec!["missing file", "wrong name"]
    );
    assert_eq!(verifier_failures("no verdict here"), Vec::<String>::new());
    assert_eq!(VERIFIER_MAX_ROUNDS, 2);
}

#[test]
fn empty_response_fallback_and_plan_directive_are_exact() {
    assert_eq!(
        empty_response_fallback("answer", "reasoning", false),
        ("answer".to_owned(), None)
    );
    assert_eq!(
        empty_response_fallback("", "reasoning", false),
        ("reasoning".to_owned(), None)
    );
    let (message, chunk) = empty_response_fallback("", "", true);
    assert_eq!(message, "");
    assert_eq!(chunk, None);
    let (message, chunk) = empty_response_fallback("", "", false);
    assert_eq!(
        chunk,
        Some(format!("data: {}\n\n", json!({"delta": message})))
    );
    assert!(PLAN_MODE_DIRECTIVE.contains("## PLAN MODE"));
    assert!(PLAN_MODE_DIRECTIVE.contains("- [ ]"));
    assert_eq!(build_active_plan_note("   "), "");
    assert!(build_active_plan_note(" - [ ] step\n").contains("- [ ] step"));
}

#[test]
fn interactive_gate_allowlist_and_foreground_probe_fail_closed() {
    let config = GateConfig::default();
    assert!(should_track_interactive_request(
        config,
        "/api/chat",
        "POST"
    ));
    assert!(!should_track_interactive_request(
        config,
        "/api/health",
        "GET"
    ));
    assert!(!should_track_interactive_request(
        config,
        "/api/prefs/theme",
        "GET"
    ));
    assert!(!should_track_interactive_request(
        config,
        "/api/chat",
        "OPTIONS"
    ));
    assert!(PASSIVE_EXACT_PATHS.contains(&"/api/email/unread-state"));

    let state = ForegroundState {
        active_requests: 1,
        last_activity_ms: Some(1000),
        ..ForegroundState::default()
    };
    assert!(has_foreground_activity(config, state, 1000));
    assert!(!has_foreground_activity(
        GateConfig {
            enabled: false,
            ..config
        },
        state,
        1000
    ));
    let quiet = ForegroundState {
        active_requests: 0,
        last_activity_ms: Some(1000),
        ..ForegroundState::default()
    };
    assert!(has_foreground_activity(config, quiet, 1000));
    assert!(!has_foreground_activity(config, quiet, 2600));
    let browser = ForegroundState {
        last_browser_activity_ms: Some(1000),
        ..ForegroundState::default()
    };
    assert!(has_foreground_activity(config, browser, 44_000));
    assert!(!has_foreground_activity(config, browser, 46_000));
    let streams = ForegroundState {
        active_chat_stream: true,
        ..ForegroundState::default()
    };
    assert!(has_foreground_activity(config, streams, 100_000));

    assert_eq!(
        wait_for_interactive_quiet(config, quiet, 1000, 0),
        WaitDecision::Wait { timeout_ms: 500 }
    );
    assert_eq!(
        wait_for_interactive_quiet(config, quiet, 2600, 0),
        WaitDecision::Quiet
    );
    let bounded = GateConfig {
        max_wait_ms: 100,
        ..config
    };
    assert_eq!(
        wait_for_interactive_quiet(bounded, quiet, 120, 0),
        WaitDecision::DeadlineExceeded
    );
    assert!(should_stop_background_for_heartbeat(config));

    let parsed = GateConfig::from_raw(GateEnvRaw {
        enabled: Some("OFF"),
        quiet_ms: Some("250"),
        max_wait_seconds: Some("3"),
        browser_active_seconds: Some("bad"),
    });
    assert_eq!(
        parsed,
        GateConfig {
            enabled: false,
            quiet_ms: 250,
            max_wait_ms: 3000,
            browser_active_ms: 45_000,
        }
    );
}

// Expected values generated from `src/action_intents.py::classify_tool_intent`.
const PYTHON_CASES: &[(&str, bool, &str)] = &[
    (r"Can you add an entry to my calendar?", true, r"calendar"),
    (r"add lunch to my calendar", true, r"calendar"),
    (
        r"you should be able to create that event now",
        true,
        r"calendar",
    ),
    (r"Do I have Taekwondo classes this week?", false, r""),
    (r"what's on my calendar", true, r"calendar"),
    (r"when is my next meeting", true, r"calendar"),
    (r"remind me to call", true, r"notes"),
    (r"Can you add a note about the meeting", true, r"calendar"),
    (r"create a todo for groceries", true, r"notes"),
    (r"take a note", true, r"notes"),
    (r"set a reminder", true, r"notes"),
    (r"Can you set a reminder", true, r"notes"),
    (r"send an email to Bob", true, r"email"),
    (r"write a reply to Alice", false, r""),
    (r"archive these emails", true, r"email"),
    (r"check my inbox", true, r"email"),
    (r"unread emails", true, r"email"),
    (r"open my documents", true, r"ui"),
    (r"turn off shell", true, r"ui"),
    (r"do a web search for trains", true, r"web"),
    (r"search online for flights", true, r"web"),
    (r"just look it up", true, r"web"),
    (r"Can you search for the price", true, r"web"),
    (r"what's the weather in Paris today", true, r"web"),
    (r"latest news about the election", true, r"web"),
    (r"research the roman empire", true, r"research"),
    (r"fix the failing test in the repo", true, r"workspace"),
    (
        r"can you implement this in the codebase",
        true,
        r"workspace",
    ),
    (r"run the tests", true, r"workspace"),
    (r"inspect the file", true, r"workspace"),
    (r"restart the server", true, r"workspace"),
    (r"on my computer", true, r"workspace"),
    (r"on HADES", true, r"workspace"),
    (r"git diff", true, r"workspace"),
    (r"ssh into the box", true, r"shell"),
    (r"run apt install on HADES", true, r"workspace"),
    (r"can you run pytest", true, r"workspace"),
    (r"please tail the logs", true, r"workspace"),
    (r"how do I add an event to my calendar", false, r""),
    (r"can you explain how to send email", false, r""),
    (r"what about the weather", false, r""),
    (r"tell me how to search the web", false, r""),
    (r"hello", false, r""),
    (r"", false, r""),
    (r"prefix the line", false, r""),
    (r"deadline today", false, r""),
    (r"observe the reserve", false, r""),
    (r"my cat ate my homework", false, r""),
    (r"What does the grep command do?", false, r""),
    (r"save this address for Alex", false, r""),
    (r"latest info on the stock price", true, r"web"),
    (r"hourly forecast", true, r"web"),
    (r"news from Google", true, r"web"),
    (r"convert currency rate", true, r"web"),
];

#[test]
fn classifier_matches_the_python_patterns_on_representative_phrases() {
    for (text, needs_tools, category) in PYTHON_CASES {
        let intent = classify_tool_intent(text);
        assert_eq!(intent.needs_tools, *needs_tools, "needs_tools for {text}");
        assert_eq!(intent.category, *category, "category for {text}");
    }
}

// Expected values generated from the Python fence normalisers.
const FENCE_CASES: &[(&str, &str)] = &[
    (
        r"```update_documen
foo<<FIND>a<<REPLACE>b<<END>bar
```",
        r"```update_document
foo
<<<FIND>>>
a
<<<REPLACE>>>
b
<<<END>>>
bar```",
    ),
    (
        r"text <<<FIND>>>more<<<END>>>",
        r"text <
<<<FIND>>>
>>more<
<<<END>>>
>>",
    ),
    (
        r"```create_documen
Body
```",
        r"```create_document
Body```",
    ),
    (
        r"```edi_documen
new",
        r"```edit_document
new",
    ),
    (
        r"```suggest_documen
x
```
next",
        r"```suggest_document
x```
next",
    ),
];
const STREAM_CASES: &[(&str, &str, &str)] = &[
    (
        r"```documen
Title
markdown
hello
```",
        r"create_document",
        r"```create_document
Title
markdown
hello```",
    ),
    (
        r"```document
Title
markdown
hello
```",
        r"update_document",
        r"```update_document
hello```",
    ),
];

#[test]
fn fence_normalization_matches_python_including_compact_marker_quirks() {
    for (input, expected) in FENCE_CASES {
        assert_eq!(
            &normalize_truncated_document_tool_fences(input),
            expected,
            "input: {input}"
        );
    }
    for (input, target, expected) in STREAM_CASES {
        assert_eq!(
            &normalize_stream_document_fences(input, target),
            expected,
            "input: {input}"
        );
    }
}
