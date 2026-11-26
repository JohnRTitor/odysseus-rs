//! Integration coverage for the four-layer tool-selection funnel (T0613–T0617).
//!
//! Every assertion ports a Python test in `tests/test_tool_index_keyword_hints.py`,
//! `tests/test_tool_index_keyword_boundaries.py`, or the handler-registry tests
//! in `tests/test_admin_tools_registry.py`, `test_session_tools_registry.py`,
//! `test_model_interaction_registry.py`. The exact-set and boundary assertions
//! are written so that adding a tool to `ALWAYS_AVAILABLE`, adding `tell` to a
//! hint, or replacing whole-word matching with a substring check makes them fail.

use std::{collections::BTreeSet, time::Duration};

use odysseus_tools::{
    registry::ToolRegistry,
    selection::{
        ALWAYS_AVAILABLE, BaseSource, DOMAIN_PACKS, FunnelInput, KEYWORD_HINTS, McpReindex,
        RetrievalOutcome, TOOL_SELECTION_TIMEOUT, ToolDomain, keyword_fallback, keyword_matches,
        select_tools,
    },
};

fn selected_names<'a>(selection: impl Iterator<Item = &'a str>) -> BTreeSet<&'a str> {
    selection.collect()
}

// T0615 — the always-available set is exact, not "small plus a few".
#[test]
fn always_available_is_exactly_three_tools() {
    let expected = BTreeSet::from(["ask_user", "manage_memory", "update_plan"]);
    let actual: BTreeSet<_> = ALWAYS_AVAILABLE.iter().copied().collect();
    assert_eq!(actual, expected);
    assert_eq!(ALWAYS_AVAILABLE.len(), 3);

    for extra in [
        "bash",
        "web_search",
        "web_fetch",
        "manage_documents",
        "send_email",
        "ai_draft_email_reply",
    ] {
        assert!(
            !actual.contains(extra),
            "unexpected always-available tool {extra}"
        );
    }

    // A turn with no intent and no retrieval gets precisely that set.
    let result = select_tools(FunnelInput::new(""));
    assert_eq!(result.base(), BaseSource::KeywordFallback);
    assert_eq!(selected_names(result.names()), expected);
}

// T0614 — a timeout must leave the base unset so layer 3 still runs.
#[test]
fn retrieval_timeout_leaves_none_and_runs_keyword_fallback() {
    let query = "reply to the unread email in my inbox";
    let timed_out = select_tools(FunnelInput {
        query,
        retrieval: RetrievalOutcome::TimedOut,
        ..FunnelInput::new(query)
    });
    assert_eq!(timed_out.base(), BaseSource::KeywordFallback);
    for tool in ["reply_to_email", "send_email", "read_email"] {
        assert!(
            timed_out.contains(tool),
            "keyword hint lost on timeout: {tool}"
        );
    }
    assert!(!timed_out.contains("retrieved_only"));

    let retrieved = select_tools(FunnelInput {
        query,
        retrieval: RetrievalOutcome::Completed(&["retrieved_only"]),
        ..FunnelInput::new(query)
    });
    assert_eq!(retrieved.base(), BaseSource::Retrieval);
    assert!(retrieved.contains("retrieved_only"));
    assert!(!retrieved.contains("reply_to_email"));

    for outcome in [
        RetrievalOutcome::Unavailable,
        RetrievalOutcome::Skipped,
        RetrievalOutcome::Completed(&[]),
    ] {
        let result = select_tools(FunnelInput {
            query,
            retrieval: outcome,
            ..FunnelInput::new(query)
        });
        assert_eq!(result.base(), BaseSource::KeywordFallback, "{outcome:?}");
        assert!(result.contains("reply_to_email"), "{outcome:?}");
    }

    assert_eq!(TOOL_SELECTION_TIMEOUT, Duration::from_millis(1500));
}

// T0613 layer 2 — the MCP re-index timeout is observed but never drops tools.
#[test]
fn mcp_reindex_timeout_keeps_the_fallback_result() {
    let query = "reply to this email";
    let result = select_tools(FunnelInput {
        query,
        mcp_reindex: McpReindex::TimedOut,
        ..FunnelInput::new(query)
    });
    assert_eq!(result.mcp_reindex(), McpReindex::TimedOut);
    assert_eq!(result.base(), BaseSource::KeywordFallback);
    assert!(result.contains("reply_to_email"));
    assert!(result.contains("ask_user"));
    assert!(result.contains("update_plan"));
}

// T0613 layers 0 and 4 — caller-provided tools win; domain packs always seed.
#[test]
fn caller_provided_base_and_domain_seeding_are_unioned() {
    let query = "a completely unremarkable sentence";
    let provided = ["custom_tool"];
    let domains = [ToolDomain::Document, ToolDomain::BgJob];
    let result = select_tools(FunnelInput {
        query,
        provided: &provided,
        domains: &domains,
        ..FunnelInput::new(query)
    });
    assert_eq!(result.base(), BaseSource::CallerProvided);
    assert!(result.contains("custom_tool"));
    assert!(result.contains("manage_documents"));
    assert!(result.contains("manage_bg_jobs"));
    assert!(result.contains("ask_user"));
    assert!(result.contains("update_plan"));
    assert!(!result.contains("list_email_accounts"));

    let retrieved = select_tools(FunnelInput {
        query: "",
        retrieval: RetrievalOutcome::Completed(&["retrieved"]),
        domains: &[ToolDomain::Web],
        ..FunnelInput::new("")
    });
    assert_eq!(retrieved.base(), BaseSource::Retrieval);
    assert!(retrieved.contains("retrieved"));
    assert!(retrieved.contains("web_search"));
    assert!(retrieved.contains("web_fetch"));
}

// T0616 / issue #1707 — `tell` is not an email hint.
#[test]
fn tell_never_force_includes_email_tools() {
    assert!(
        KEYWORD_HINTS
            .iter()
            .all(|hint| !hint.keywords.contains(&"tell")),
        "`tell` must not be a keyword hint"
    );

    let web_query =
        "visit https://www.youtube.com/user/example and tell me the title of the latest video";
    let tools = select_tools(FunnelInput::new(web_query));
    for tool in [
        "list_emails",
        "read_email",
        "send_email",
        "reply_to_email",
        "bulk_email",
        "delete_email",
        "archive_email",
        "mark_email_read",
    ] {
        assert!(!tools.contains(tool), "'tell me' leaked {tool}");
    }
    assert!(tools.contains("web_search"));
    assert!(tools.contains("web_fetch"));

    let joke = select_tools(FunnelInput::new("tell me a joke"));
    assert!(!joke.contains("send_email"));
    for tool in ALWAYS_AVAILABLE {
        assert!(joke.contains(tool));
    }
}

// T0616 — Python's `\bkeyword\b`, not `keyword in query`.
#[test]
fn keyword_matching_requires_word_boundaries() {
    for (query, keyword) in [
        ("i am replying to your github comment", "reply"),
        ("this document is unreadable", "unread"),
        ("prefix the output with a label", "fix"),
        ("the deadline is online already", "line"),
        ("please observe the reserve levels", "serve"),
        ("a notebook for ideas", "note"),
        ("telling you something", "tell"),
        ("a reserved table", "serve"),
    ] {
        assert!(
            !keyword_matches(query, keyword),
            "substring matched as a word: {keyword:?} in {query:?}"
        );
    }

    for (query, keyword) in [
        ("reply to this email", "reply"),
        ("edit the document", "edit"),
        ("serve the model", "serve"),
        ("write a note", "note"),
        ("tell me a joke", "tell"),
        ("REPLY to this email", "reply"),
        ("find info online about it", "find info online"),
    ] {
        assert!(
            keyword_matches(query, keyword),
            "whole word not matched: {keyword:?} in {query:?}"
        );
    }

    assert!(!keyword_matches(
        "find information online",
        "find info online"
    ));
    assert!(!keyword_matches("thisurl", "this url"));
    assert!(keyword_matches("visit this url", "this url"));
}

// T0616 — the deterministic hints still fire for genuine intent.
#[test]
fn keyword_fallback_ports_python_intent_assertions() {
    assert!(keyword_fallback("reply to this email").contains("reply_to_email"));
    assert!(keyword_fallback("edit the document").contains("edit_document"));
    assert!(keyword_fallback("serve the model").contains("serve_model"));

    let web = keyword_fallback("find info online about crow box designs");
    assert!(web.contains("web_search"));
    assert!(web.contains("web_fetch"));

    let email = keyword_fallback("reply to the unread email in my inbox");
    for tool in ["reply_to_email", "send_email", "read_email"] {
        assert!(email.contains(tool), "{tool}");
    }
}

// T0617 — each pack is the exact registered surface of its Python module.
#[test]
fn domain_packs_match_the_python_handler_modules() {
    let expected: [(ToolDomain, &[&str]); 9] = [
        (
            ToolDomain::Document,
            &[
                "create_document",
                "update_document",
                "edit_document",
                "suggest_document",
                "manage_documents",
            ],
        ),
        (
            ToolDomain::Admin,
            &[
                "manage_endpoints",
                "manage_mcp",
                "manage_webhooks",
                "manage_tokens",
                "manage_settings",
            ],
        ),
        (
            ToolDomain::Session,
            &[
                "create_session",
                "list_sessions",
                "send_to_session",
                "manage_session",
            ],
        ),
        (ToolDomain::Subprocess, &["bash", "python"]),
        (ToolDomain::Web, &["web_search", "web_fetch"]),
        (
            ToolDomain::Model,
            &["chat_with_model", "ask_teacher", "list_models"],
        ),
        (ToolDomain::Interaction, &["ask_user", "update_plan"]),
        (ToolDomain::Coding, &["todowrite"]),
        (ToolDomain::BgJob, &["manage_bg_jobs"]),
    ];
    for (domain, names) in expected {
        assert_eq!(domain.tools(), names, "{domain:?}");
    }

    let all_domains: BTreeSet<_> = expected.iter().map(|(domain, _)| *domain).collect();
    let exported: BTreeSet<_> = DOMAIN_PACKS.iter().copied().collect();
    assert_eq!(exported, all_domains);
}

// T0617 — a pack that names a non-existent tool is a defect, as is a tool
// listed in two packs (the seed layer would hide the ownership ambiguity).
#[test]
fn domain_packs_name_declared_distinct_schemas() {
    let registry = ToolRegistry::default();
    let mut seen = BTreeSet::new();
    for domain in DOMAIN_PACKS {
        for name in domain.tools() {
            assert!(
                registry.schema(name).is_some(),
                "{domain:?} names undeclared schema {name}"
            );
            assert!(
                seen.insert(*name),
                "tool {name} appears in two domain packs"
            );
        }
    }
}
