//! T4420–T4426 decision regressions, transcribed from the Python sources in
//! `src/builtin_mcp.py`, `src/mcp_manager.py`, `src/webhook_manager.py`,
//! `mcp_servers/memory_server.py` and `routes/codex_routes.py`.
//!
//! The module is included by path so these tests run before (and independently
//! of) the crate-root wiring. No subprocess, event loop, network or file is
//! touched: every external input is supplied as a value or a predicate.

#![expect(
    unreachable_pub,
    reason = "module is included by path until lib.rs wires it"
)]
#![expect(
    dead_code,
    reason = "path-included module exposes decisions the test only samples"
)]

#[path = "../src/provider_ops.rs"]
mod provider_ops;

use std::collections::{BTreeMap, BTreeSet};

use provider_ops::*;

// --- T4420: identity hints and discovery ---

#[test]
fn identity_hints_are_ordered_case_insensitive_and_join_empty_values() {
    let env = [
        ("IGNORED", "nope"),
        ("ODYSSEUS_ACCOUNT", "alice@example.com"),
        ("USERNAME", "alice"),
        ("Email_Address", "a@work.test"),
    ];
    assert_eq!(
        identity_hints(&env),
        "alice@example.com, alice, a@work.test"
    );
    assert_eq!(identity_hints(&[("EMAIL_ADDRESS", "")]), "");
    assert_eq!(identity_hints(&[]), "");
}

#[test]
fn env_flags_follow_python_spelling_exactly() {
    for value in ["1", "TRUE", "yes"] {
        assert!(env_flag(value));
    }
    for value in [" true ", "on", "0", ""] {
        assert!(!env_flag(value));
    }
    assert!(browser_toggle_enabled(None));
    assert!(browser_toggle_enabled(Some("1")));
    assert!(browser_toggle_enabled(Some("")));
    assert!(!browser_toggle_enabled(Some("False")));
    assert!(!browser_toggle_enabled(Some("no")));
}

#[test]
fn npx_discovery_prefers_path_then_platform_specific_fallbacks() {
    let lookup = NpxLookup {
        on_path: Some("/bin/npx"),
        windows: true,
        appdata: "/appdata",
        home: "/home/u",
        node_on_path: Some("/node/bin"),
    };
    assert_eq!(find_npx(&lookup, |_| true), "/bin/npx");
    let lookup = NpxLookup {
        on_path: None,
        ..lookup
    };
    assert_eq!(
        find_npx(&lookup, |path| path == "/appdata/npm/npx.cmd"),
        "/appdata/npm/npx.cmd"
    );
    assert_eq!(
        find_npx(&lookup, |path| path == "/node/bin/npx.cmd"),
        "/node/bin/npx.cmd"
    );
    assert_eq!(find_npx(&lookup, |_| false), "npx.cmd");
    let lookup = NpxLookup {
        windows: false,
        ..lookup
    };
    assert_eq!(
        find_npx(&lookup, |path| path == "/home/u/.local/bin/npx"),
        "/home/u/.local/bin/npx"
    );
    assert_eq!(
        find_npx(&lookup, |path| path == "/node/bin/npx"),
        "/node/bin/npx"
    );
    assert_eq!(find_npx(&lookup, |_| false), "npx");
}

#[test]
fn browser_executable_prefers_override_then_path_then_known_locations() {
    let which = |name: &str| (name == "chromium").then(|| "/bin/chromium".to_owned());
    let exists = |path: &str| path == "/usr/bin/chromium";
    assert_eq!(
        find_browser_executable(" /custom/chrome ", which, exists),
        "/custom/chrome"
    );
    assert_eq!(find_browser_executable("", which, exists), "/bin/chromium");
    assert_eq!(
        find_browser_executable("", |_: &str| None, exists),
        "/usr/bin/chromium"
    );
    assert_eq!(find_browser_executable("", |_: &str| None, |_| false), "");
}

#[test]
fn playwright_args_add_executable_isolated_and_no_sandbox_once() {
    let args = browser_mcp_args(&PLAYWRIGHT_ARGS, "/bin/chromium", true, true);
    assert_eq!(
        args,
        [
            "-y",
            "@playwright/mcp@latest",
            "--headless",
            "--caps",
            "vision",
            "--executable-path",
            "/bin/chromium",
            "--isolated",
            "--no-sandbox",
        ]
    );
    let already = [
        "-y",
        "pkg",
        "--isolated",
        "--user-data-dir",
        "/tmp/p",
        "--no-sandbox",
        "--executable-path",
    ];
    assert_eq!(
        browser_mcp_args(&already, "/bin/chrome", true, true),
        already
    );
    assert_eq!(
        browser_mcp_args(&PLAYWRIGHT_ARGS, "", false, false).len(),
        PLAYWRIGHT_ARGS.len()
    );
}

#[test]
fn builtin_python_env_prepends_base_dir_without_hiding_site_packages() {
    assert_eq!(
        builtin_python_env("/app", "/venv/lib:/app", ':'),
        "/app:/venv/lib"
    );
    assert_eq!(builtin_python_env("/app", "", ':'), "/app");
    assert_eq!(
        builtin_python_env(r"C:\app", r"C:\site;C:\app", ';'),
        r"C:\app;C:\site"
    );
}

#[test]
fn registration_plan_honours_kill_switch_and_missing_scripts() {
    let scripts: BTreeSet<&str> =
        BTreeSet::from(["mcp_servers/memory_server.py", "mcp_servers/rag_server.py"]);
    let plan = builtin_registration_plan(
        false,
        &scripts,
        "/app",
        "/python",
        "/bin/npx",
        browser_mcp_args(&PLAYWRIGHT_ARGS, "", true, true),
    );
    let ids: Vec<&str> = plan
        .python_servers
        .iter()
        .map(|r| r.server_id.as_str())
        .collect();
    assert_eq!(ids, ["memory", "rag"]);
    assert_eq!(plan.python_servers[0].pythonpath.as_deref(), Some("/app"));
    assert_eq!(
        plan.python_servers[0].args,
        vec!["/app/mcp_servers/memory_server.py"]
    );
    let browser = plan.browser.unwrap();
    assert_eq!(browser.server_id, "builtin_browser");
    assert_eq!(browser.command, "/bin/npx");
    assert!(browser.args.iter().any(|arg| arg == "--isolated"));

    let disabled = builtin_registration_plan(true, &scripts, "/app", "python", "npx", vec![]);
    assert_eq!(disabled.python_servers, Vec::new());
    assert_eq!(disabled.browser, None);
}

#[test]
fn npx_package_specs_strip_versions_and_preserve_scope() {
    assert_eq!(
        npx_package_from_args(&PLAYWRIGHT_ARGS),
        Some("@playwright/mcp@latest")
    );
    assert_eq!(npx_package_from_args(&["--version"]), None);
    assert_eq!(npx_package_from_args(&["foo@1"]), Some("foo@1"));
    assert_eq!(
        npx_package_name("@playwright/mcp@latest"),
        "@playwright/mcp"
    );
    assert_eq!(npx_package_name("foo@1.2"), "foo");
    assert_eq!(npx_package_name(""), "");
}

#[test]
fn browser_cache_gate_skips_only_when_required_and_absent() {
    assert_eq!(
        cache_probe_decision(false, Some("pkg"), false),
        CacheProbeDecision::Connect
    );
    assert_eq!(
        cache_probe_decision(true, None, false),
        CacheProbeDecision::Connect
    );
    assert_eq!(
        cache_probe_decision(true, Some("pkg"), true),
        CacheProbeDecision::Connect
    );
    assert_eq!(
        cache_probe_decision(true, Some("pkg"), false),
        CacheProbeDecision::Probe
    );
    assert!(npx_cache_probe_result(true, true));
    assert!(!npx_cache_probe_result(true, false));
    assert!(!npx_cache_probe_result(false, true));
}

#[test]
fn cancellation_and_timeout_both_reap_the_child_but_only_cancellation_propagates() {
    assert_eq!(reap_action(ProbeInterruption::Completed), ReapAction::None);
    assert!(!reap_action(ProbeInterruption::Completed).must_reap());
    assert_eq!(
        reap_action(ProbeInterruption::TimedOut),
        ReapAction::KillReapReturnFalse
    );
    assert_eq!(
        reap_action(ProbeInterruption::Cancelled),
        ReapAction::KillReapPropagate
    );
    assert!(reap_action(ProbeInterruption::Cancelled).must_reap());
    assert_eq!(
        builtin_task_tracking(),
        TaskTracking::TrackedAndDiscardedOnDone
    );
}

// --- T4421: HTTP transport annotations ---

#[test]
fn omitted_annotations_cannot_promote_a_tool_to_read_only() {
    let (presence, annotations) = collect_http_annotations(false, Some(true), Some(false));
    assert_eq!(presence, AnnotationPresence::Omitted);
    assert_eq!(annotations, HttpAnnotations::default());
    assert!(!annotation_may_promote(presence));
    // Fail closed for an ambiguous name, exactly like Python's heuristic.
    assert!(!http_tool_is_readonly("export_report", annotations));
    // A clearly read-only verb still works, but no annotation claimed it.
    assert!(http_tool_is_readonly("list_files", annotations));

    let (presence, annotations) = collect_http_annotations(true, Some(true), None);
    assert_eq!(presence, AnnotationPresence::Collected);
    assert!(annotation_may_promote(presence));
    assert_eq!(annotations.read_only_hint, Some(AnnotationHint::Yes));
}

#[test]
fn annotation_precedence_matches_python_and_is_fail_closed() {
    let hints = HttpAnnotations {
        read_only_hint: Some(AnnotationHint::Yes),
        destructive_hint: Some(AnnotationHint::Yes),
    };
    assert!(http_tool_is_readonly("delete_all", hints));
    let write = HttpAnnotations {
        read_only_hint: Some(AnnotationHint::No),
        destructive_hint: None,
    };
    assert!(!http_tool_is_readonly("list_all", write));
    let destructive = HttpAnnotations {
        read_only_hint: None,
        destructive_hint: Some(AnnotationHint::Yes),
    };
    assert!(!http_tool_is_readonly("summarise_all", destructive));
    // Prefixes include `summar`, so `summarise` is a clear read.
    assert!(http_tool_is_readonly(
        "summarise_all",
        HttpAnnotations::default()
    ));
}

#[test]
fn plan_mode_blocks_ambiguous_http_tools_with_qualified_names() {
    let tools = [
        HttpTool {
            name: "list_tools",
            presence: AnnotationPresence::Collected,
            annotations: HttpAnnotations::default(),
        },
        HttpTool {
            name: "send_mail",
            presence: AnnotationPresence::Omitted,
            annotations: HttpAnnotations::default(),
        },
    ];
    let block = http_plan_mode_block([("remote", tools.as_slice())]);
    assert!(block.disabled["remote"].contains("send_mail"));
    assert!(!block.disabled["remote"].contains("list_tools"));
    assert!(block.qualified.contains("mcp__remote__send_mail"));
    assert_eq!(
        qualified_mcp_name("remote", "send_mail"),
        "mcp__remote__send_mail"
    );
}

// --- T4423: built-in tool bodies ---

#[test]
fn builtin_name_to_handler_mapping_is_total_and_records_the_removal() {
    assert_eq!(builtin_tool("manage_rag"), Some(BuiltinTool::ManageRag));
    assert_eq!(
        handler_for(BuiltinTool::ManageRag),
        HandlerTarget::PersonalDocs
    );
    assert_eq!(
        builtin_tool("manage_memory"),
        Some(BuiltinTool::ManageMemory)
    );
    assert_eq!(
        handler_for(BuiltinTool::ManageMemory),
        HandlerTarget::MemoryService
    );
    assert_eq!(
        builtin_tool("builtin_browser"),
        Some(BuiltinTool::BuiltinBrowser)
    );
    assert_eq!(
        handler_for(BuiltinTool::BuiltinBrowser),
        HandlerTarget::StdioPlaywright
    );
    assert_eq!(
        handler_for(BuiltinTool::GenerateImage),
        HandlerTarget::Removed(GENERATE_IMAGE_REMOVED)
    );
    assert_eq!(builtin_tool("bash"), None);
}

#[test]
fn rag_body_validates_its_directory_argument() {
    assert_eq!(parse_manage_rag("list\nanything"), Ok(RagAction::List));
    assert_eq!(
        parse_manage_rag("add_directory\n ~/docs "),
        Ok(RagAction::AddDirectory("~/docs".into()))
    );
    assert_eq!(
        parse_manage_rag("remove_directory\n~/docs"),
        Ok(RagAction::RemoveDirectory("~/docs".into()))
    );
    assert_eq!(
        parse_manage_rag("add_directory"),
        Err("add_directory needs line 2: directory path".into())
    );
    assert!(
        parse_manage_rag("unknown")
            .unwrap_err()
            .contains("Unknown action 'unknown'")
    );
}

#[test]
fn memory_body_parses_each_action_with_python_field_shapes() {
    let add = parse_manage_memory("add\nmy name is Alice\n identity ");
    assert_eq!(add.action, "add");
    assert_eq!(add.text, "my name is Alice");
    assert_eq!(add.category, "identity");
    let edit = parse_manage_memory("edit\nid-1\nnew text");
    assert_eq!(edit.memory_id, "id-1");
    assert_eq!(edit.text, "new text");
    assert_eq!(parse_manage_memory("delete\nid-2").memory_id, "id-2");
    assert_eq!(parse_manage_memory("search\nAlice").text, "Alice");
    assert_eq!(parse_manage_memory("list\nwork").category, "work");
    assert_eq!(parse_manage_memory("other").action, "other");
}

#[test]
fn memory_scope_fails_closed_without_an_owner_env() {
    let entries = [
        MemoryEntry {
            owner: Some("alice".into()),
            text: "a".into(),
        },
        MemoryEntry {
            owner: None,
            text: "b".into(),
        },
    ];
    let blocked = scope_memory_entries(&[], &entries, false, false);
    assert_eq!(blocked, MemoryScope::Blocked(OWNER_SCOPE_ERROR));
    // `_OWNER_ENV_KEYS` order wins: the primary key shadows the legacy one.
    let visible = scope_memory_entries(
        &[
            ("ODYSSEUS_MEMORY_OWNER", " alice "),
            ("ODYSSEUS_MCP_MEMORY_OWNER", " bob "),
        ],
        &entries,
        false,
        false,
    );
    assert_eq!(
        visible,
        MemoryScope::Visible {
            owner: Some("bob".into()),
            indexes: vec![]
        }
    );
    let legacy = scope_memory_entries(
        &[("ODYSSEUS_MEMORY_OWNER", " alice ")],
        &entries,
        false,
        false,
    );
    assert_eq!(
        legacy,
        MemoryScope::Visible {
            owner: Some("alice".into()),
            indexes: vec![0]
        }
    );
    let ownerless = scope_memory_entries(&[], &[entries[1].clone()], false, false);
    assert_eq!(
        ownerless,
        MemoryScope::Visible {
            owner: None,
            indexes: vec![0]
        }
    );
    let unreadable = scope_memory_entries(&[], &entries, true, true);
    assert_eq!(unreadable, MemoryScope::Blocked(UNREADABLE_STORE_ERROR));
}

#[test]
fn owner_arg_is_added_only_to_qualified_email_tools() {
    let mut args = BTreeMap::from([("uid".to_owned(), "7".to_owned())]);
    add_owner_arg(&mut args, "mcp__email__read_email", Some("alice"));
    assert_eq!(args[EMAIL_MCP_OWNER_ARG], "alice");
    let mut args = BTreeMap::new();
    add_owner_arg(&mut args, "mcp__remote__search", Some("alice"));
    assert!(args.is_empty());
}

// --- T4425: plugin ZIP payload ---

#[test]
fn codex_bundle_prefixes_every_file_and_keeps_the_manifest() {
    let files = [
        ".codex-plugin/plugin.json",
        "README.md",
        "scripts/odysseus_api.py",
        "skills/odysseus/SKILL.md",
        "skills/odysseus/__pycache__/x.pyc",
        "scripts/stale.pyc",
    ];
    let plan = plugin_zip_plan(PluginBundle::Codex, true, &files).unwrap();
    assert_eq!(plan.filename, "odysseus-codex-plugin.zip");
    let names: Vec<&str> = plan
        .entries
        .iter()
        .map(|entry| entry.zip_path.as_ref())
        .collect();
    assert_eq!(
        names,
        [
            "odysseus/.codex-plugin/plugin.json",
            "odysseus/README.md",
            "odysseus/scripts/odysseus_api.py",
            "odysseus/skills/odysseus/SKILL.md",
        ]
    );
    let manifest = codex_manifest();
    assert_eq!(
        (manifest.name, manifest.version, manifest.skills),
        ("odysseus", "0.1.1", "./skills/")
    );
}

#[test]
fn claude_bundle_ships_only_skills_and_a_missing_root_is_404() {
    let files = [
        "README.md",
        "skills/odysseus/SKILL.md",
        "skills/odysseus/scripts/odysseus_api.py",
    ];
    let plan = plugin_zip_plan(PluginBundle::Claude, true, &files).unwrap();
    assert_eq!(plan.filename, "odysseus-claude-skill.zip");
    assert_eq!(plan.entries.len(), 2);
    assert!(
        plan.entries
            .iter()
            .all(|entry| entry.zip_path.starts_with("skills/"))
    );
    assert!(plugin_zip_plan(PluginBundle::Codex, false, &files).is_none());
    assert!(plugin_zip_plan(PluginBundle::Claude, false, &files).is_none());
}

// --- T4426: sync-context task lifetime ---

#[test]
fn sync_branch_does_not_claim_the_strong_reference_set() {
    assert_eq!(
        fire_and_forget_decision("chat.message", FireContext::Async),
        WebhookSpawn::Tracked
    );
    assert_eq!(
        fire_and_forget_decision("chat.message", FireContext::Sync { loop_running: true }),
        WebhookSpawn::ThreadsafeUntracked
    );
    assert_eq!(
        lifetime_claim(WebhookSpawn::ThreadsafeUntracked),
        Some(LifetimeClaim::SyncFutureUntracked)
    );
    assert_eq!(
        lifetime_claim(WebhookSpawn::Tracked),
        Some(LifetimeClaim::AsyncStrongReferenceSet)
    );
    assert_eq!(
        fire_and_forget_decision(
            "chat.message",
            FireContext::Sync {
                loop_running: false
            }
        ),
        WebhookSpawn::Dropped
    );
    assert_eq!(
        fire_and_forget_decision("not.an.event", FireContext::Async),
        WebhookSpawn::Dropped
    );
    assert_eq!(lifetime_claim(WebhookSpawn::Dropped), None);
    assert_eq!(delivery_spawn_decision(), WebhookSpawn::Tracked);
}
