//! Tests for the final Phase 24 decisions in `final_ops.rs`.
//!
//! The source modules are included by path so this target compiles before the
//! crate root wires them up, exactly as `tests/tail_ops.rs` does. Everything is
//! injected: no clock, socket, filesystem, subprocess or network is used.
//!
//! The mutation-critical assertions are:
//!
//! * a tool-call-only producer turn is `null`, never `""`, and only the newest
//!   assistant turn keeps reasoning after two rounds;
//! * slash chatter is filtered without mutating the durable transcript, and a
//!   grant marker needs every shape field plus an accepted signature;
//! * all 29 auth routes keep their gate — 15 admin, 6 signed-in, 5 public,
//!   three special gates — and a non-admin is refused before the body;
//! * shell output is capped at 200,000 characters on a scalar boundary, and
//!   no launch plan exists without the consumed authorization proof;
//! * `YouTube`'s pure shapes are ported while both IO halves are honestly
//!   disabled, never advertised as working;
//! * every lifecycle task is tracked and event producers cancel first;
//! * the 14-family router test plan asserts more than a route count.

#![allow(
    unreachable_pub,
    reason = "library modules included by path in a test binary"
)]

#[path = "../src/final_ops.rs"]
pub mod final_ops;
#[path = "../src/shell_policy.rs"]
pub mod shell_policy;

use {
    final_ops::{
        APPROVAL_DECISION, APPROVAL_EVENT_KIND, AUTH_RATE_LIMIT, AUTH_ROUTE_CONTRACTS,
        CHAT_SESSION_APPROVAL_MARKER, CHAT_SESSION_GRANT_SIGNATURE_FIELD, COMMENTS_CONTEXT_LIMIT,
        ContextMessage, DEFAULT_MAX_COMMENTS, GateDecision, LIFECYCLE_DECISIONS, LOGIN_RATE_LIMIT,
        MAX_SHELL_OUTPUT_CHARS, REASONING_CONTENT_KEY, ROUTE_FAMILY_TEST_PLAN, RouterAssertion,
        SETUP_RATE_LIMIT, SHELL_ROUTE_CONTRACTS, SHUTDOWN_STEP_COUNT_CHECK, SLASH_SOURCE,
        TRANSCRIPT_TEXT_LIMIT, Verb, YOUTUBE_CAPABILITIES, YOUTUBE_HOSTS, YOUTUBE_PATH_PREFIXES,
        assistant_turn_has_content, auth_gate_decision, auth_path_methods, auth_route,
        cancellation_order, capability_is_disabled, context_messages, extract_youtube_id,
        format_comments_context, format_transcript_context, is_youtube_url, lifecycle_decision,
        rate_limit_tier, reason_downgrade_is_not_final, route_family_plan,
        shell_exec_and_stream_contracts, shutdown_plan, strip_reasoning_from_history,
        timeout_events_for, tool_call_assistant_message, tool_call_content,
        transcript_context_falls_back_to_plain_text, truncate_shell_output, truncate_transcript,
        youtube_capability,
    },
    serde_json::{Value, json},
    shell_policy::{
        CallerIdentity, CommandTimeout, HostOs, SecFetchSite, ShellAuthorization, ShellGateInput,
        ShellRefusal, ShellRequest, StreamBackend, authorize_shell,
    },
};

// ─── T4366 — assistant-turn producer rule ──────────────────────────────────

#[test]
fn tool_call_only_content_is_null_not_empty_string() {
    assert_eq!(tool_call_content(""), None);
    assert_eq!(tool_call_content("  \t\n "), None);
    assert_eq!(
        tool_call_content("calling a tool").as_deref(),
        Some("calling a tool")
    );
    // The exact Python expression keeps the original text, not a trimmed copy.
    assert_eq!(
        tool_call_content("  keep me  ").as_deref(),
        Some("  keep me  ")
    );
}

#[test]
fn only_the_newest_assistant_turn_keeps_reasoning_after_two_rounds() {
    let mut messages = vec![json!({"role": "user", "content": "one"})];
    strip_reasoning_from_history(&mut messages);
    messages.push(tool_call_assistant_message(
        "",
        "first-round thinking",
        json!([{"id": "c1"}]),
    ));
    assert_eq!(messages[1]["content"], Value::Null);
    assert_eq!(messages[1][REASONING_CONTENT_KEY], "first-round thinking");

    // Round two strips the first holder before appending its own.
    strip_reasoning_from_history(&mut messages);
    assert!(messages[1].get(REASONING_CONTENT_KEY).is_none());
    messages.push(tool_call_assistant_message(
        "second answer",
        "second-round thinking",
        json!([{"id": "c2"}]),
    ));
    assert_eq!(messages[2]["content"], "second answer");
    assert_eq!(messages[2][REASONING_CONTENT_KEY], "second-round thinking");
    let holders: Vec<&Value> = messages
        .iter()
        .filter(|message| message.get(REASONING_CONTENT_KEY).is_some())
        .collect();
    assert_eq!(holders.len(), 1);
    assert_eq!(holders[0], &messages[2]);
}

#[test]
fn reasoning_attachment_and_finality_are_deliberately_different_rules() {
    // Python attaches on raw truthiness (`if round_reasoning`) but only treats
    // a stripped-non-empty reasoning string as a final answer.
    assert!(assistant_turn_has_content("", "   "));
    assert!(!reason_downgrade_is_not_final("   "));
    assert!(reason_downgrade_is_not_final("thought it through"));
    assert!(!assistant_turn_has_content("", ""));
    let message = tool_call_assistant_message("", "   ", json!([]));
    assert_eq!(message[REASONING_CONTENT_KEY], "   ");
    assert!(
        !message
            .as_object()
            .unwrap()
            .contains_key("reasoning_ignored")
    );
}

// ─── T4431 — context-message projection ────────────────────────────────────

fn message(role: &str, content: &str, metadata: Option<Value>) -> ContextMessage {
    ContextMessage {
        role: role.to_owned(),
        content: content.to_owned(),
        metadata,
    }
}

fn never(_: &Value, _: &str, _: &Value) -> bool {
    false
}

fn accepting_signature(signature: &Value, session: &str, approval_id: &Value) -> bool {
    signature == "server-signature" && session == "session-1" && approval_id == &json!("approval-1")
}

fn approved_card(session: &str, signature: &str) -> Value {
    json!({
        "kind": APPROVAL_EVENT_KIND,
        "resolved": APPROVAL_DECISION,
        "session_id": session,
        "approval_id": "approval-1",
        CHAT_SESSION_GRANT_SIGNATURE_FIELD: signature,
    })
}

#[test]
fn slash_chatter_is_filtered_without_mutating_the_transcript() {
    let history = vec![
        message("user", "/setup url", Some(json!({"source": SLASH_SOURCE}))),
        message(
            "assistant",
            "configured",
            Some(json!({"source": SLASH_SOURCE})),
        ),
        message("user", "real request", None),
    ];
    let context = context_messages(&history, "session-1", never);
    assert_eq!(context.len(), 1);
    assert_eq!(context[0]["content"], "real request");
    assert!(context[0].get("metadata").is_none());
    // Display/history-load paths read `history`, which is unchanged.
    assert_eq!(history.len(), 3);
    assert_eq!(history[0].metadata, Some(json!({"source": "slash"})));
}

#[test]
fn to_dict_emits_metadata_only_when_truthy() {
    assert!(
        message("user", "a", None)
            .to_dict()
            .get("metadata")
            .is_none()
    );
    assert!(
        message("user", "a", Some(json!({})))
            .to_dict()
            .get("metadata")
            .is_none()
    );
    assert!(
        message("user", "a", Some(Value::Null))
            .to_dict()
            .get("metadata")
            .is_none()
    );
    let with = message("user", "a", Some(json!({"source": "slash"}))).to_dict();
    assert_eq!(with["metadata"]["source"], SLASH_SOURCE);
}

#[test]
fn a_signed_grant_marks_only_a_copy_of_the_latest_user_turn() {
    let original_metadata = json!({
        "tool_events": [{"ask_user": approved_card("session-1", "server-signature")}]
    });
    let history = vec![
        message(
            "assistant",
            "approval requested",
            Some(original_metadata.clone()),
        ),
        message("user", "continue please", None),
    ];
    let context = context_messages(&history, "session-1", accepting_signature);
    assert_eq!(context.len(), 2);
    assert_eq!(context[1]["role"], "user");
    assert_eq!(context[1]["metadata"][CHAT_SESSION_APPROVAL_MARKER], true);
    // The durable objects are untouched: no marker in either original message.
    assert_eq!(history[0].metadata, Some(original_metadata));
    assert!(history[1].metadata.is_none());
    assert!(
        context[0]
            .get("metadata")
            .and_then(|m| m.get(CHAT_SESSION_APPROVAL_MARKER))
            .is_none()
    );
}

#[test]
fn a_grant_needs_every_shape_field_and_an_accepted_signature() {
    let cases: Vec<(String, &str, Value)> = vec![
        (
            "wrong kind".into(),
            "session-1",
            json!({"kind": "other", "resolved": "approve", "session_id": "session-1", "approval_id": "approval-1", CHAT_SESSION_GRANT_SIGNATURE_FIELD: "server-signature"}),
        ),
        (
            "deny".into(),
            "session-1",
            json!({"kind": APPROVAL_EVENT_KIND, "resolved": "deny", "session_id": "session-1", "approval_id": "approval-1", CHAT_SESSION_GRANT_SIGNATURE_FIELD: "server-signature"}),
        ),
        (
            "task scope".into(),
            "session-1",
            json!({"kind": APPROVAL_EVENT_KIND, "resolved": "approve_task", "session_id": "session-1", "approval_id": "approval-1", CHAT_SESSION_GRANT_SIGNATURE_FIELD: "server-signature"}),
        ),
        (
            "foreign session".into(),
            "session-1",
            approved_card("session-2", "server-signature"),
        ),
        (
            "missing signature".into(),
            "session-1",
            json!({"kind": APPROVAL_EVENT_KIND, "resolved": "approve", "session_id": "session-1", "approval_id": "approval-1"}),
        ),
        (
            "bad signature".into(),
            "session-1",
            approved_card("session-1", "forged"),
        ),
        (
            "empty session".into(),
            "",
            approved_card("", "server-signature"),
        ),
    ];
    for (label, session, card) in cases {
        let history = vec![
            message(
                "assistant",
                "requested",
                Some(json!({"tool_events": [{"ask_user": card}]})),
            ),
            message("user", "continue", None),
        ];
        let context = context_messages(&history, session, accepting_signature);
        assert!(
            context[1]
                .get("metadata")
                .and_then(|m| m.get(CHAT_SESSION_APPROVAL_MARKER))
                .is_none(),
            "{label} must not grant"
        );
    }
}

#[test]
fn grant_scan_continues_past_a_non_matching_newest_event() {
    // Python scans tool_events in reverse and keeps looking after a shape
    // mismatch, so an older signed card still grants a continuation.
    let metadata = json!({
        "tool_events": [
            {"ask_user": approved_card("session-1", "server-signature")},
            {"ask_user": json!({"kind": "other"})}
        ]
    });
    let history = vec![
        message("assistant", "requested", Some(metadata)),
        message("user", "continue", None),
    ];
    let context = context_messages(&history, "session-1", accepting_signature);
    assert_eq!(context[1]["metadata"][CHAT_SESSION_APPROVAL_MARKER], true);
}

#[test]
fn grant_is_not_projected_when_every_user_turn_was_slash_chatter() {
    let history = vec![
        message(
            "assistant",
            "requested",
            Some(
                json!({"tool_events": [{"ask_user": approved_card("session-1", "server-signature")}]}),
            ),
        ),
        message("user", "/setup", Some(json!({"source": SLASH_SOURCE}))),
    ];
    let context = context_messages(&history, "session-1", accepting_signature);
    assert_eq!(context.len(), 1);
    assert_eq!(context[0]["role"], "assistant");
}

// ─── T4434 — auth route contracts ──────────────────────────────────────────

#[test]
fn all_29_auth_routes_keep_their_source_order_and_verb() {
    let expected = [
        (Verb::Post, "/api/auth/setup"),
        (Verb::Post, "/api/auth/signup"),
        (Verb::Post, "/api/auth/login"),
        (Verb::Post, "/api/auth/logout"),
        (Verb::Get, "/api/auth/status"),
        (Verb::Get, "/api/auth/policy"),
        (Verb::Post, "/api/auth/change-password"),
        (Verb::Post, "/api/auth/2fa/setup"),
        (Verb::Post, "/api/auth/2fa/confirm"),
        (Verb::Post, "/api/auth/2fa/disable"),
        (Verb::Get, "/api/auth/2fa/status"),
        (Verb::Get, "/api/auth/users"),
        (Verb::Post, "/api/auth/users"),
        (Verb::Put, "/api/auth/users/{username}/privileges"),
        (Verb::Put, "/api/auth/users/{username}/rename"),
        (Verb::Put, "/api/auth/users/{username}/admin"),
        (Verb::Post, "/api/auth/signup-toggle"),
        (Verb::Put, "/api/auth/open-signup"),
        (Verb::Delete, "/api/auth/users"),
        (Verb::Get, "/api/auth/features"),
        (Verb::Post, "/api/auth/features"),
        (Verb::Get, "/api/auth/settings"),
        (Verb::Post, "/api/auth/settings"),
        (Verb::Get, "/api/auth/integrations"),
        (Verb::Get, "/api/auth/integrations/presets"),
        (Verb::Post, "/api/auth/integrations"),
        (Verb::Put, "/api/auth/integrations/{integration_id}"),
        (Verb::Delete, "/api/auth/integrations/{integration_id}"),
        (Verb::Post, "/api/auth/integrations/{integration_id}/test"),
    ];
    assert_eq!(AUTH_ROUTE_CONTRACTS.len(), 29);
    assert_eq!(AUTH_ROUTE_CONTRACTS.len(), expected.len());
    for (contract, (verb, path)) in AUTH_ROUTE_CONTRACTS.iter().zip(expected) {
        assert_eq!((contract.verb, contract.path), (verb, path));
    }
    assert_eq!(AUTH_RATE_LIMIT, (3, 300));
    assert_eq!(LOGIN_RATE_LIMIT, (15, 60));
    assert_eq!(SETUP_RATE_LIMIT, (3, 300));
}

#[test]
fn the_gate_distribution_and_deprecation_are_pinned() {
    use final_ops::AuthGate;
    let count = |gate: AuthGate| {
        AUTH_ROUTE_CONTRACTS
            .iter()
            .filter(|contract| contract.gate == gate)
            .count()
    };
    assert_eq!(count(AuthGate::Admin), 15);
    assert_eq!(count(AuthGate::SignedIn), 6);
    assert_eq!(count(AuthGate::Public), 5);
    assert_eq!(
        count(AuthGate::RateLimited),
        1,
        "login is the only login-tier route"
    );
    assert_eq!(count(AuthGate::SetupOnly), 1);
    assert_eq!(count(AuthGate::OpenSignup), 1);
    // Rate limiting is a separate axis from the state/identity gate.
    let tier_count = |tier: final_ops::RateLimitTier| {
        AUTH_ROUTE_CONTRACTS
            .iter()
            .filter(|contract| rate_limit_tier(contract.path) == tier)
            .count()
    };
    assert_eq!(tier_count(final_ops::RateLimitTier::Login), 1);
    assert_eq!(tier_count(final_ops::RateLimitTier::SetupSignup), 2);
    assert_eq!(tier_count(final_ops::RateLimitTier::None), 26);
    assert_eq!(
        rate_limit_tier("/api/auth/login").limits(),
        Some(LOGIN_RATE_LIMIT)
    );
    assert_eq!(
        rate_limit_tier("/api/auth/setup").limits(),
        Some(SETUP_RATE_LIMIT)
    );
    assert_eq!(
        rate_limit_tier("/api/auth/signup").limits(),
        Some(SETUP_RATE_LIMIT)
    );
    assert_eq!(rate_limit_tier("/api/auth/status").limits(), None);
    let deprecated: Vec<&str> = AUTH_ROUTE_CONTRACTS
        .iter()
        .filter(|contract| contract.deprecated)
        .map(|contract| contract.path)
        .collect();
    assert_eq!(deprecated, ["/api/auth/signup-toggle"]);
}

#[test]
fn gate_decisions_fail_closed_for_anonymous_and_non_admin_callers() {
    use final_ops::{AuthCaller, AuthContext, AuthGate};
    let configured = AuthContext {
        configured: true,
        signup_enabled: true,
    };
    assert_eq!(
        auth_gate_decision(AuthGate::Admin, AuthCaller::Admin, configured),
        GateDecision::Allow
    );
    assert_eq!(
        auth_gate_decision(AuthGate::Admin, AuthCaller::User, configured),
        GateDecision::Deny {
            status: 403,
            reason: "Admin only"
        }
    );
    assert_eq!(
        auth_gate_decision(AuthGate::Admin, AuthCaller::Anonymous, configured),
        GateDecision::Deny {
            status: 401,
            reason: "Not authenticated"
        }
    );
    assert_eq!(
        auth_gate_decision(AuthGate::SignedIn, AuthCaller::User, configured),
        GateDecision::Allow
    );
    assert_eq!(
        auth_gate_decision(AuthGate::SignedIn, AuthCaller::Anonymous, configured)
            .to_string_status(),
        401
    );
    assert_eq!(
        auth_gate_decision(AuthGate::Public, AuthCaller::Anonymous, configured),
        GateDecision::Allow
    );
    assert_eq!(
        auth_gate_decision(AuthGate::RateLimited, AuthCaller::Anonymous, configured),
        GateDecision::Allow
    );
}

#[test]
fn setup_and_signup_gates_refuse_the_wrong_server_state() {
    use final_ops::{AuthCaller, AuthContext, AuthGate};
    assert_eq!(
        auth_gate_decision(
            AuthGate::SetupOnly,
            AuthCaller::Anonymous,
            AuthContext {
                configured: true,
                signup_enabled: true
            }
        ),
        GateDecision::Deny {
            status: 400,
            reason: "Already configured"
        }
    );
    assert_eq!(
        auth_gate_decision(
            AuthGate::SetupOnly,
            AuthCaller::Anonymous,
            AuthContext {
                configured: false,
                signup_enabled: false
            }
        ),
        GateDecision::Allow
    );
    assert_eq!(
        auth_gate_decision(
            AuthGate::OpenSignup,
            AuthCaller::Anonymous,
            AuthContext {
                configured: false,
                signup_enabled: true
            }
        ),
        GateDecision::Deny {
            status: 400,
            reason: "Run setup first"
        }
    );
    assert_eq!(
        auth_gate_decision(
            AuthGate::OpenSignup,
            AuthCaller::Anonymous,
            AuthContext {
                configured: true,
                signup_enabled: false
            }
        ),
        GateDecision::Deny {
            status: 403,
            reason: "Registration is disabled. Ask an admin for an account."
        }
    );
    assert_eq!(
        auth_gate_decision(
            AuthGate::OpenSignup,
            AuthCaller::Anonymous,
            AuthContext {
                configured: true,
                signup_enabled: true
            }
        ),
        GateDecision::Allow
    );
}

#[test]
fn route_lookup_pins_the_multi_verb_user_path() {
    assert!(auth_route(Verb::Get, "/api/auth/users").is_some());
    assert!(auth_route(Verb::Delete, "/api/auth/not-a-route").is_none());
    assert_eq!(
        auth_path_methods("/api/auth/users"),
        vec![Verb::Get, Verb::Post, Verb::Delete]
    );
    assert_eq!(
        auth_path_methods("/api/auth/features"),
        vec![Verb::Get, Verb::Post]
    );
}

// ─── T4440 — shell exec/stream launch ──────────────────────────────────────

#[test]
fn shell_output_cap_is_200000_characters_on_a_scalar_boundary() {
    assert_eq!(MAX_SHELL_OUTPUT_CHARS, 200_000);
    let ascii = "a".repeat(200_001);
    assert_eq!(truncate_shell_output(&ascii).chars().count(), 200_000);
    let mut multibyte = "é".repeat(200_000);
    multibyte.push('X');
    let capped = truncate_shell_output(&multibyte);
    assert_eq!(capped.chars().count(), 200_000);
    assert!(capped.ends_with('é'));
    assert_eq!(truncate_shell_output("short"), "short");
}

fn shell_gate(caller: CallerIdentity, site: Option<SecFetchSite>) -> ShellGateInput {
    ShellGateInput {
        auth_configured: true,
        caller,
        sec_fetch_site: site,
    }
}

#[expect(
    clippy::expect_used,
    reason = "test-only helper: a refused admin caller is a broken test fixture, not a runtime path"
)]
fn auth_for(caller: CallerIdentity) -> ShellAuthorization {
    authorize_shell(&shell_gate(caller, None)).expect("admin caller passes the gate")
}

#[test]
fn no_launch_plan_exists_without_the_authorization_proof() {
    let request = ShellRequest {
        command: "  echo hi  ".to_owned(),
        use_pty: false,
        use_tmux: false,
        timeout: None,
    };
    assert_eq!(
        authorize_shell(&shell_gate(CallerIdentity::NonAdmin, None)),
        Err(ShellRefusal::NonAdmin)
    );
    assert_eq!(
        authorize_shell(&shell_gate(CallerIdentity::Api, None)),
        Err(ShellRefusal::NonAdmin)
    );
    assert_eq!(
        authorize_shell(&shell_gate(
            CallerIdentity::Admin,
            Some(SecFetchSite::CrossSite)
        )),
        Err(ShellRefusal::CrossSite)
    );
    let plan = final_ops::ShellLaunchPlan::exec(auth_for(CallerIdentity::Admin), &request);
    assert_eq!(plan.command, "echo hi");
    assert_eq!(plan.timeout, CommandTimeout::Secs(30));
    assert_eq!(plan.backend, StreamBackend::Pipe);
    assert_eq!(plan.output_cap_chars, MAX_SHELL_OUTPUT_CHARS);
    assert_eq!(
        plan.cancellation,
        final_ops::CancellationPolicy::KillOnDisconnect
    );
    // The internal tool loopback is admin-equivalent, exactly as in Python.
    assert!(authorize_shell(&shell_gate(CallerIdentity::InternalTool, None)).is_ok());
}

#[test]
fn stream_backends_and_cancellation_contract_are_typed() {
    let tmux = ShellRequest {
        command: "long".into(),
        use_pty: false,
        use_tmux: true,
        timeout: Some(0),
    };
    let posix_tmux =
        final_ops::ShellLaunchPlan::stream(auth_for(CallerIdentity::Admin), HostOs::Posix, &tmux);
    assert_eq!(posix_tmux.backend, StreamBackend::Tmux);
    assert_eq!(
        posix_tmux.cancellation,
        final_ops::CancellationPolicy::SurviveDisconnect
    );
    assert_eq!(posix_tmux.timeout, CommandTimeout::Unbounded);
    let win_tmux =
        final_ops::ShellLaunchPlan::stream(auth_for(CallerIdentity::Admin), HostOs::Windows, &tmux);
    assert_eq!(win_tmux.backend, StreamBackend::WindowsDetached);
    assert_eq!(
        win_tmux.cancellation,
        final_ops::CancellationPolicy::SurviveDisconnect
    );

    let pty = ShellRequest {
        command: "top".into(),
        use_pty: true,
        use_tmux: false,
        timeout: None,
    };
    assert_eq!(
        final_ops::ShellLaunchPlan::stream(auth_for(CallerIdentity::Admin), HostOs::Posix, &pty)
            .backend,
        StreamBackend::Pty
    );
    let win_pty =
        final_ops::ShellLaunchPlan::stream(auth_for(CallerIdentity::Admin), HostOs::Windows, &pty);
    assert_eq!(win_pty.backend, StreamBackend::Pipe);
    assert_eq!(
        win_pty.cancellation,
        final_ops::CancellationPolicy::KillOnDisconnect
    );
}

// ─── T4444 — YouTube decisions ─────────────────────────────────────────────

#[test]
fn youtube_url_recognition_and_id_extraction_cover_every_python_shape() {
    assert_eq!(YOUTUBE_HOSTS.len(), 4);
    assert_eq!(
        YOUTUBE_PATH_PREFIXES,
        ["/embed/", "/shorts/", "/live/", "/v/"]
    );
    assert!(is_youtube_url("https://youtube.com/watch?v=abc"));
    assert!(is_youtube_url("not a URL but youtu.be is mentioned"));
    assert!(!is_youtube_url("https://example.com/watch?v=abc"));
    let shapes = [
        ("https://www.youtube.com/watch?v=abc123", "abc123"),
        ("https://m.youtube.com/watch?v=abc123", "abc123"),
        ("https://music.youtube.com/watch?v=abc123", "abc123"),
        ("https://youtu.be/abc123", "abc123"),
        ("https://www.youtube.com/embed/abc123", "abc123"),
        ("https://www.youtube.com/shorts/abc123", "abc123"),
        ("https://www.youtube.com/live/abc123", "abc123"),
        ("https://www.youtube.com/v/abc123", "abc123"),
        ("https://www.youtube.com/watch?v=a%2Bb%20c", "a+b c"),
        ("https://www.youtube.com/watch?v=caf%C3%A9", "café"),
    ];
    for (url, expected) in shapes {
        assert_eq!(extract_youtube_id(url).as_deref(), Some(expected), "{url}");
    }
    assert_eq!(
        extract_youtube_id("https://example.com/watch?v=abc123"),
        None
    );
    assert_eq!(extract_youtube_id("youtube.com/watch?v=abc123"), None);
    assert_eq!(
        extract_youtube_id("https://www.youtube.com/watch?list=x"),
        None
    );
}

#[test]
fn youtube_io_capabilities_are_disabled_with_an_honest_reason() {
    assert_eq!(YOUTUBE_CAPABILITIES.len(), 6);
    assert_eq!(
        YOUTUBE_CAPABILITIES
            .iter()
            .filter(|d| d.status == final_ops::CapabilityStatus::Ported)
            .count(),
        4
    );
    let disabled: Vec<&str> = YOUTUBE_CAPABILITIES
        .iter()
        .filter(|d| capability_is_disabled(d))
        .map(|d| d.name)
        .collect();
    assert_eq!(disabled, ["transcript_fetch", "comment_fetch"]);
    let transcript = youtube_capability("transcript_fetch").expect("pin");
    assert!(
        matches!(
            transcript.status,
            final_ops::CapabilityStatus::Disabled { status: 501, reason } if reason.contains("F341")
        ),
        "transcript_fetch must be disabled with the F341 reason"
    );
    let comments = youtube_capability("comment_fetch").expect("pin");
    assert!(
        matches!(
            comments.status,
            final_ops::CapabilityStatus::Disabled { status: 501, reason } if reason.contains("D11")
        ),
        "comment_fetch must be disabled with the D11 reason"
    );
    assert!(youtube_capability("is_youtube_url").is_some());
    assert!(youtube_capability("no_such_capability").is_none());
}

#[test]
fn transcript_context_formatting_falls_back_and_comments_are_capped() {
    assert_eq!(TRANSCRIPT_TEXT_LIMIT, 8000);
    assert_eq!(DEFAULT_MAX_COMMENTS, 25);
    assert_eq!(COMMENTS_CONTEXT_LIMIT, 4000);
    assert_eq!(truncate_transcript(&"é".repeat(8001)).chars().count(), 8000);
    assert!(!transcript_context_falls_back_to_plain_text(12_000));
    assert!(transcript_context_falls_back_to_plain_text(12_001));

    let long = "word ".repeat(3000);
    let segments = [final_ops::TranscriptSegment {
        timestamp: "01:02",
        text: &long,
    }];
    let data = final_ops::TranscriptData {
        success: true,
        error: None,
        title: "A title",
        channel: "A channel",
        transcript: "plain transcript",
        video_id: "abc123",
        language: "en",
        is_generated: false,
        segments: &segments,
    };
    let formatted = format_transcript_context(&data, "https://youtu.be/abc123");
    assert!(!formatted.contains("Timestamped Transcript:"));
    assert!(formatted.contains("Transcript:\nplain transcript"));
    assert!(formatted.contains("Title: A title\n"));
    assert!(formatted.contains("Channel: A channel\n"));
    assert!(formatted.contains("Source: Manual\n"));
    assert!(formatted.ends_with("\n[END TRANSCRIPT]\n"));

    let short = [final_ops::TranscriptSegment {
        timestamp: "00:01",
        text: "hi",
    }];
    let small_data = final_ops::TranscriptData {
        segments: &short,
        ..data
    };
    let small = format_transcript_context(&small_data, "u");
    assert!(small.contains("Timestamped Transcript:\n[00:01] hi\n"));

    let failed = final_ops::TranscriptData {
        success: false,
        error: Some("boom"),
        segments: &[],
        ..data
    };
    let failed_context = format_transcript_context(&failed, "u");
    assert!(failed_context.contains("Transcript unavailable (boom)"));
    assert!(failed_context.contains("Video \"A title\" by A channel: Transcript unavailable"));

    assert_eq!(format_comments_context(&[], "u"), "");
    let comments: Vec<final_ops::YouTubeComment<'_>> = (0..300)
        .map(|likes| final_ops::YouTubeComment {
            author: "author",
            text: "body",
            likes,
        })
        .collect();
    let comment_context = format_comments_context(&comments, "https://youtu.be/abc123");
    assert!(comment_context.contains("[Comments truncated]"));
    assert!(comment_context.ends_with("[END COMMENTS]\n"));
}

#[test]
fn timeout_stream_events_are_the_python_frame_pair() {
    let events = timeout_events_for(30);
    assert_eq!(
        events[0].frame(),
        "data: {\"stream\": \"stderr\", \"data\": \"Command timed out after 30s\"}\n\n"
    );
    assert_eq!(events[1].frame(), "data: {\"exit_code\": -1}\n\n");
}

// ─── T4449 — lifecycle ordering ────────────────────────────────────────────

#[test]
fn every_lifecycle_task_is_tracked_and_only_bg_monitor_is_idempotent() {
    assert_eq!(LIFECYCLE_DECISIONS.len(), 12);
    assert!(LIFECYCLE_DECISIONS.iter().all(|d| d.tracked));
    let idempotent: Vec<&str> = LIFECYCLE_DECISIONS
        .iter()
        .filter(|d| d.start == final_ops::StartPolicy::Idempotent)
        .map(|d| d.name)
        .collect();
    assert_eq!(idempotent, ["bg_monitor.loop"]);
    assert_eq!(
        lifecycle_decision("bg_monitor.loop").map(|d| d.kind),
        Some(final_ops::LoopKind::LongLived)
    );
    assert_eq!(lifecycle_decision("no_such_task"), None);
}

#[test]
fn shutdown_order_stops_events_before_closing_the_store() {
    use final_ops::ShutdownStep::*;
    assert_eq!(
        shutdown_plan(),
        [
            StopEventDispatch,
            CancelTrackedTasks,
            AwaitJoinSet,
            DrainFollowUps,
            CloseStore
        ]
    );
    assert_eq!(SHUTDOWN_STEP_COUNT_CHECK, 5);
    let plan = shutdown_plan();
    assert!(plan.windows(2).all(|pair| pair[0] < pair[1]));
}

#[test]
fn cancellation_order_drops_unknown_tasks_and_puts_producers_first() {
    let ordered = cancellation_order(&[
        "warmup_tool_index",
        "event_bus.dispatch",
        "bg_monitor.loop",
        "not_a_task",
    ]);
    assert_eq!(
        ordered,
        ["event_bus.dispatch", "bg_monitor.loop", "warmup_tool_index"]
    );
    assert!(ordered.iter().all(|name| *name != "not_a_task"));
}

// ─── T4475 — router test plan (decisions only) ─────────────────────────────

#[test]
fn all_14_families_have_a_real_router_plan_with_more_than_a_count() {
    assert_eq!(ROUTE_FAMILY_TEST_PLAN.len(), 14);
    let mut families: Vec<_> = ROUTE_FAMILY_TEST_PLAN
        .iter()
        .map(|plan| plan.family)
        .collect();
    families.sort_by_key(|family| format!("{family:?}"));
    families.dedup();
    assert_eq!(families.len(), 14);
    let mut targets: Vec<_> = ROUTE_FAMILY_TEST_PLAN
        .iter()
        .map(|plan| plan.test_target)
        .collect();
    targets.sort_unstable();
    assert_eq!(targets.len(), 14);
    for plan in &ROUTE_FAMILY_TEST_PLAN {
        assert_ne!(plan.contract, "");
        assert!(
            plan.assertions.contains(&RouterAssertion::RouteMounted),
            "{:?}",
            plan.family
        );
        assert!(
            plan.assertions.len() >= 2,
            "{:?} needs more than a count",
            plan.family
        );
        assert!(route_family_plan(plan.family).is_some());
    }
}

#[test]
fn shell_exec_and_stream_contracts_are_the_two_pinned_paths() {
    assert_eq!(
        SHELL_ROUTE_CONTRACTS,
        [("POST", "/api/shell/exec"), ("POST", "/api/shell/stream")]
    );
    assert_eq!(shell_exec_and_stream_contracts(), 2);
}
