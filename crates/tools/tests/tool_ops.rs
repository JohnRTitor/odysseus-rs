//! Integration tests for pure tool-operation decisions.

#[path = "../src/tool_ops.rs"]
pub mod tool_ops;

use std::{collections::BTreeMap, mem::size_of};

use tool_ops::*;

fn obj(entries: Vec<(&str, JsonValue)>) -> JsonValue {
    JsonValue::Object(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

fn text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

#[test]
fn json_codec_handles_tool_payload_shapes() {
    let parsed =
        parse_json(r#"{"action":"add","n":12,"events":[{"id":1},true,null]}"#).expect("valid JSON");
    assert_eq!(
        parsed.get("action").and_then(JsonValue::as_str),
        Some("add")
    );
    assert_eq!(parsed.get("n").and_then(JsonValue::as_i64), Some(12));
    assert_eq!(
        parsed
            .get("events")
            .and_then(JsonValue::as_array)
            .map(<[JsonValue]>::len),
        Some(3)
    );
    assert_eq!(
        to_json(&parsed),
        r#"{"action": "add", "n": 12, "events": [{"id": 1}, true, null]}"#
    );
    assert_eq!(
        to_json_pretty(&obj(vec![(
            "events",
            JsonValue::Array(vec![JsonValue::Number("1".to_owned())])
        )])),
        "{\n  \"events\": [\n    1\n  ]\n}"
    );
    assert!(parse_json("{\"a\":}").is_none());
    assert!(parse_json("[] trailing").is_none());
    assert_eq!(to_json(&JsonValue::empty_object()), "{}");
    assert!(!JsonValue::Null.truthy());
    assert!(text("x").truthy());
}

#[test]
fn truncate_and_parse_tool_args_match_python_edge_cases() {
    assert_eq!(
        truncate(Some("abcdef"), 3),
        "abc\n... (truncated, 6 chars total)"
    );
    assert_eq!(truncate(Some("abc"), 3), "abc");
    assert_eq!(truncate(None, 3), "");
    assert_eq!(MAX_OUTPUT_CHARS, 10_000);

    let wrapped = r#"{"body":{"action":"create","title":"x"}}"#;
    let args = parse_tool_args(ToolArgsInput::Text(wrapped)).expect("wrapped object");
    assert_eq!(
        args.get("action").and_then(JsonValue::as_str),
        Some("create")
    );

    let real_body = obj(vec![("body", text("hello")), ("action", text("send"))]);
    let args = parse_tool_args(ToolArgsInput::Object(&real_body)).expect("real body");
    assert_eq!(args.get("body").and_then(JsonValue::as_str), Some("hello"));

    let no_action = parse_json(r#"{"body":{"text":"x"}}"#).expect("json");
    let args = parse_tool_args(ToolArgsInput::Object(&no_action)).expect("kept envelope");
    assert!(args.get("action").is_none());

    assert_eq!(
        parse_tool_args(ToolArgsInput::Text("not json")),
        Err(ToolArgsError { invalid_json: true })
    );
    assert_eq!(
        parse_tool_args(ToolArgsInput::Opaque).expect("empty"),
        JsonValue::empty_object()
    );
}

#[test]
fn dependency_setters_are_immutable_decisions() {
    let empty = ToolDependencies::default();
    let with_mcp = empty.with_mcp_manager(Some("mcp-a"));
    let both = with_mcp.with_upload_handler(Some("uploads"));
    assert_eq!(empty.mcp_manager(), None);
    assert_eq!(with_mcp.mcp_manager(), Some("mcp-a"));
    assert_eq!(with_mcp.upload_handler(), None);
    assert_eq!(both.upload_handler(), Some("uploads"));
    assert_eq!(
        with_mcp.with_mcp_manager(None),
        ToolDependencies::default().with_upload_handler(None)
    );
    assert_eq!(Collaborator::Absent, Collaborator::Absent);
    assert!(size_of::<ToolDependencies>() <= 48);
}

#[test]
fn legacy_arg_parsers_keep_their_primary_keys() {
    assert_eq!(
        qualified_mcp_tool("bash").as_deref(),
        Some("mcp__bash__bash")
    );
    assert_eq!(
        qualified_mcp_tool("read_file").as_deref(),
        Some("mcp__filesystem__read_file")
    );
    assert_eq!(qualified_mcp_tool("unknown"), None);
    assert_eq!(EMAIL_MCP_OWNER_ARG, "_odysseus_owner");

    let (args, err) = parse_qualified_mcp_args("mcp__email__send_email", "{'bad': 1}");
    assert_eq!(args, JsonValue::empty_object());
    assert_eq!(
        err.as_deref(),
        Some("Email MCP tool arguments must be a JSON object.")
    );
    let (args, err) = parse_qualified_mcp_args("mcp__builtin_browser__snapshot", "[1]");
    assert_eq!(args, JsonValue::empty_object());
    assert_eq!(err, None);
    let (args, err) = parse_qualified_mcp_args("mcp__email__send_email", r#"{"to":"a"}"#);
    assert_eq!(err, None);
    assert_eq!(args.get("to").and_then(JsonValue::as_str), Some("a"));

    let image = parse_generate_image("a cat\nmodel-x\n1024x1024\nhigh");
    assert_eq!(
        image.get("prompt").and_then(JsonValue::as_str),
        Some("a cat")
    );
    assert_eq!(
        image.get("model").and_then(JsonValue::as_str),
        Some("model-x")
    );
    assert_eq!(
        image.get("size").and_then(JsonValue::as_str),
        Some("1024x1024")
    );
    assert_eq!(
        image.get("quality").and_then(JsonValue::as_str),
        Some("high")
    );

    let memory = parse_manage_memory("ADD\nremember this\npeople");
    assert_eq!(
        memory.get("action").and_then(JsonValue::as_str),
        Some("add")
    );
    assert_eq!(
        memory.get("text").and_then(JsonValue::as_str),
        Some("remember this")
    );
    assert_eq!(
        memory.get("category").and_then(JsonValue::as_str),
        Some("people")
    );
    let edit = parse_manage_memory("edit\nid-1\nnew text");
    assert_eq!(
        edit.get("memory_id").and_then(JsonValue::as_str),
        Some("id-1")
    );
    assert_eq!(
        edit.get("text").and_then(JsonValue::as_str),
        Some("new text")
    );

    let written = parse_write_file("src/a.rs\nline 1\nline 2");
    assert_eq!(
        written.get("path").and_then(JsonValue::as_str),
        Some("src/a.rs")
    );
    assert_eq!(
        written.get("content").and_then(JsonValue::as_str),
        Some("line 1\nline 2")
    );

    let structured = build_mcp_args("web_search", r#"{"query":"trains"}"#);
    assert_eq!(
        structured.get("query").and_then(JsonValue::as_str),
        Some("trains")
    );
    let line = build_mcp_args("web_search", "trains\nsecond line");
    assert_eq!(
        line.get("query").and_then(JsonValue::as_str),
        Some("trains")
    );
    assert_eq!(
        build_mcp_args("bash", "ls")
            .get("command")
            .and_then(JsonValue::as_str),
        Some("ls")
    );
    assert_eq!(
        build_mcp_args("python", "1+1")
            .get("code")
            .and_then(JsonValue::as_str),
        Some("1+1")
    );
    assert_eq!(MCP_JSON_PRIMARY_KEYS.len(), 5);
}

#[test]
fn background_marker_and_image_promotion_are_pure() {
    assert_eq!(
        split_bg_marker("\n  #!BG  \necho hi"),
        (true, "echo hi".to_owned())
    );
    assert_eq!(split_bg_marker("echo hi"), (false, "echo hi".to_owned()));

    let result = obj(vec![
        ("exit_code", JsonValue::Number("0".to_owned())),
        (
            "stdout",
            text(
                "Generated image for: a cat\nmodel: flux\nsize: 512\nsee https://host/api/generated-image/abc_1.png now",
            ),
        ),
    ]);
    let promoted = promoted_image_fields(&result);
    assert_eq!(promoted.len(), 4);
    assert_eq!(
        promoted[0].1.as_str(),
        Some("https://host/api/generated-image/abc_1.png")
    );
    assert_eq!(promoted[1].1.as_str(), Some("a cat"));
    assert_eq!(promoted[3].1.as_str(), Some("512"));
    let failed = obj(vec![
        ("exit_code", JsonValue::Number("1".to_owned())),
        ("stdout", text("/api/generated-image/x")),
    ]);
    assert_eq!(promoted_image_fields(&failed), Vec::new());
}

#[test]
fn result_formatter_uses_dedicated_branches_and_caps_extra_data() {
    assert_eq!(
        format_tool_result(
            "run",
            &obj(vec![
                ("stdout", text("out")),
                ("stderr", text("err")),
                ("exit_code", JsonValue::Number("2".to_owned()))
            ])
        ),
        "### run\n**stdout:**\n```\nout\n```\n**stderr:**\n```\nerr\n```\n**exit_code:** 2"
    );
    let output = format_tool_result(
        "bash",
        &obj(vec![
            ("output", text("hi")),
            ("exit_code", JsonValue::Number("0".to_owned())),
        ]),
    );
    assert!(output.contains("```\nhi\n```"));
    assert!(!output.contains("exit_code"));

    assert!(
        format_tool_result(
            "read",
            &obj(vec![
                ("content", text("body")),
                ("size", JsonValue::Number("4".to_owned()))
            ])
        )
        .contains("**content (4 chars):**")
    );
    assert!(
        format_tool_result(
            "ask",
            &obj(vec![("response", text("yes")), ("model", text("gpt"))])
        )
        .contains("**gpt responded:**\nyes")
    );
    assert!(format_tool_result("chat", &obj(vec![("results", text("rows"))])).ends_with("rows"));
    assert!(
        format_tool_result(
            "new",
            &obj(vec![("session_id", text("s1")), ("name", text("chat"))])
        )
        .contains("Session created: **chat** (id: `s1`, model: unknown)")
    );
    assert!(
        format_tool_result(
            "write",
            &obj(vec![
                ("success", JsonValue::Bool(true)),
                ("path", text("a")),
                ("size", JsonValue::Number("3".to_owned()))
            ])
        )
        .contains("File written: a (3 bytes)")
    );
    assert!(
        format_tool_result(
            "create",
            &obj(vec![
                ("action", text("create")),
                ("title", text("doc")),
                ("doc_id", text("d1")),
                ("version", JsonValue::Number("1".to_owned()))
            ])
        )
        .contains("Document created: \"doc\" (id: d1, v1)")
    );
    assert!(
        format_tool_result("fail", &obj(vec![("error", text("bad"))])).contains("**Error:** bad")
    );

    let extra = format_tool_result(
        "mix",
        &obj(vec![
            ("response", text("ok")),
            ("events", JsonValue::Array(vec![text(&"x".repeat(9000))])),
        ]),
    );
    assert!(extra.contains("**data:**\n```json"));
    assert!(extra.contains("truncated,"));
    assert_eq!(FORMATTER_EXTRA_LIMIT, 8000);
    assert!(FORMATTER_HANDLED_KEYS.contains(&"stdout"));
}

#[test]
fn tool_index_documents_and_retrieval_are_deterministic() {
    let docs = builtin_index_documents();
    assert_eq!(docs.len(), 73);
    assert_eq!(docs[0].id, "builtin_bash");
    assert!(docs[0].doc_text().starts_with("Tool: bash\n"));
    assert_eq!(docs[0].tool_type.as_str(), "builtin");
    assert_eq!(TOOL_INDEX_COLLECTION, "odysseus_tool_index");
    assert_eq!(ALWAYS_AVAILABLE.len(), 3);
    assert_eq!(ASSISTANT_ALWAYS_AVAILABLE.len(), 23);

    assert_eq!(
        stale_builtin_ids(&[
            "builtin_bash".to_owned(),
            "builtin_vault_get".to_owned(),
            "mcp_x".to_owned()
        ]),
        vec!["builtin_vault_get".to_owned()]
    );
    assert_eq!(builtin_fingerprint(&["b", "a"]), "a,b");

    let mcp = parse_mcp_tool_descriptions(
        "**email:**\n- list_emails: list the inbox\n**other:**\n- list_emails: other list",
    );
    assert_eq!(mcp.len(), 2);
    assert_eq!(mcp[0].id, "mcp_list_emails");
    assert!(mcp[0].description.contains("server: email"));
    assert_eq!(mcp[1].tool_type, IndexedToolType::Mcp);

    let rows = [
        RetrievalRow {
            name: "bash",
            score: 0.9,
            lane: EmbeddingLane::FastEmbed,
        },
        RetrievalRow {
            name: "bash",
            score: 0.95,
            lane: EmbeddingLane::Custom,
        },
        RetrievalRow {
            name: "web_search",
            score: 0.9,
            lane: EmbeddingLane::Custom,
        },
        RetrievalRow {
            name: "grep",
            score: 0.2,
            lane: EmbeddingLane::Other,
        },
    ];
    assert_eq!(rank_retrieval(&rows, 2), vec!["bash", "web_search"]);
    assert_eq!(rank_retrieval(&rows, 0), Vec::<&str>::new());
}

#[test]
fn retry_interval_and_keyword_fallback_are_exact() {
    assert_eq!(TOOL_SELECTION_TIMEOUT_MS, 1500);
    assert_eq!(TOOL_INDEX_RETRY_INTERVAL_MS, 30_000);
    let healthy = ToolIndexState {
        healthy: true,
        last_attempt_ms: Some(0),
        mcp_generation: 1,
    };
    assert_eq!(
        index_retry_decision(healthy, 100_000),
        RetryDecision::UseCached
    );
    let failed = ToolIndexState {
        healthy: false,
        last_attempt_ms: Some(1000),
        mcp_generation: 0,
    };
    assert_eq!(index_retry_decision(failed, 30_999), RetryDecision::Defer);
    assert_eq!(
        index_retry_decision(failed, 31_000),
        RetryDecision::Reattempt
    );
    assert_eq!(
        index_retry_decision(ToolIndexState::default(), 0),
        RetryDecision::Reattempt
    );

    assert!(!word_boundary_contains("prefix the line", "fix"));
    assert!(!word_boundary_contains("deadline today", "line"));
    assert!(word_boundary_contains("please fix the repo", "fix"));
    assert!(has_schedule_intent("remind me every dya"));
    assert!(has_schedule_intent("at 7:30 am check the server"));
    assert!(!has_schedule_intent("at 35 o clock"));
    assert!(has_web_reference("open https://example.com"));
    assert!(has_web_reference("visit this website"));
    assert!(!has_web_reference("observe a reserve"));
    assert!(contact_only_signal("save this address for alex"));
    assert!(contact_only_signal("save it to my contacts"));
    assert!(!contact_only_signal("save this for later"));

    let tools = tools_for_query("check my inbox", &["grep"], ALWAYS_AVAILABLE);
    assert!(tools.contains("list_emails"));
    assert!(tools.contains("manage_memory"));
    assert!(tools.contains("grep"));
    let contact = tools_for_query("save this address for alex", &[], ALWAYS_AVAILABLE);
    assert!(contact.contains("manage_contact"));
    assert!(!contact.contains("manage_memory"));
    let scheduled = tools_for_query("remind me every dya", &[], ALWAYS_AVAILABLE);
    assert!(scheduled.contains("manage_tasks"));
}

#[test]
fn builtin_action_decisions_match_the_python_bodies() {
    assert_eq!(BUILTIN_ACTIONS.len(), 18);
    assert_eq!(
        builtin_action("ssh_command").map(|action| action.effect),
        Some(ActionEffect::CodeExecution)
    );
    assert!(builtin_action("ping_notes").is_none());
    assert_eq!(
        ssh_command_decision("", "localhost"),
        SshDecision::MissingCommand
    );
    assert_eq!(ssh_command_decision("ls", "local"), SshDecision::Local120);
    assert_eq!(
        ssh_command_decision("ls", "gpu-box"),
        SshDecision::Remote120
    );
    assert_eq!(
        run_script_decision("x", Some("HADES"), true),
        ScriptDecision::Remote300
    );
    assert_eq!(
        run_script_decision("x", None, false),
        ScriptDecision::Local300
    );
    assert_eq!(
        run_script_decision("", None, true),
        ScriptDecision::MissingScript
    );
    assert_eq!(
        tidy_research_decision(false, true),
        TidyResearchDecision::NoDirectory
    );
    assert_eq!(
        tidy_research_decision(true, false),
        TidyResearchDecision::NotPermitted
    );
    assert_eq!(
        tidy_research_decision(true, true),
        TidyResearchDecision::PruneBrokenOnly
    );
    assert_eq!(skill_owner_scope(""), ScopeDecision::Refuse);
    assert_eq!(skill_owner_scope("user"), ScopeDecision::Allow);
    assert!(TEST_SKILLS_SCOPE_REASON.contains("requires an owner"));
    assert!(AUDIT_SKILLS_SCOPE_REASON.contains("requires an owner"));

    let ServeDecision::Launch(config) = cookbook_serve_config(r#"{"preset":"qwen"}"#) else {
        unreachable!("a preset config must launch");
    };
    assert_eq!(config.preset, "qwen");
    assert!(config.set_default);
    assert_eq!(config.end_after_min, 0);
    assert_eq!(
        cookbook_serve_config("not json"),
        ServeDecision::InvalidJson
    );
    assert_eq!(cookbook_serve_config("[]"), ServeDecision::NotAnObject);
    let ServeDecision::Launch(config) = cookbook_serve_config(
        r#"{"repo_id":"Qwen/Qwen3-8B","cmd":"vllm serve","host":"hades","end_after_min":8,"set_default":false}"#,
    ) else {
        unreachable!("an explicit config must launch");
    };
    assert_eq!(config.host, "hades");
    assert_eq!(config.end_after_min, 8);
    assert!(!config.set_default);
    assert_eq!(
        cookbook_serve_message(&config.repo_id, "tmux-1", config.end_after_min),
        "Launched Qwen/Qwen3-8B (session tmux-1); stops 8 min after this ran"
    );
    assert_eq!(EMAIL_EVENT_ATTEMPTS.len(), 3);
    assert_eq!(EMAIL_EVENT_ATTEMPTS[0].timeout_s, 240);
    assert_eq!(EMAIL_EVENT_ATTEMPTS[2].timeout_s, 90);
    assert!(urgency_notification(3, 2, false));
    assert!(!urgency_notification(8, 2, false));
    assert!(!urgency_notification(3, 1, false));
    assert!(!urgency_notification(3, 2, true));
}

#[test]
fn concrete_handler_registry_rejects_duplicates() {
    let registry = concrete_handler_registry().expect("static table is unique");
    assert_eq!(registry.len(), 33);
    assert_eq!(registry["manage_settings"], HandlerId::ManageSettings);
    assert_eq!(registry["bash"], HandlerId::Bash);
    assert_eq!(CONCRETE_HANDLERS.len(), 33);

    let duplicated = [("bash", HandlerId::Bash), ("bash", HandlerId::Python)];
    assert_eq!(
        build_handler_registry(&duplicated),
        Err(DuplicateHandler {
            name: "bash".to_owned()
        })
    );
    let empty: BTreeMap<&str, HandlerId> = build_handler_registry(&[]).expect("empty table");
    assert!(empty.is_empty());
}

// ---------------------------------------------------------------------------
// T4365 — drift detection against the two file-local security tables
// ---------------------------------------------------------------------------

const ENVELOPE: &str = include_str!("../src/envelope.rs");
const SECURITY: &str = include_str!("../src/security.rs");

/// Extract the bracketed initializer of a named table constant.
fn table_literal(source: &str, name: &str) -> Option<String> {
    let start = source.find(&format!("const {name}:"))?;
    let brace = source[start..].find("= &[")? + start + 3;
    let mut depth = 0;
    let mut in_string = false;
    for (offset, ch) in source[brace..].char_indices() {
        match ch {
            '"' if !in_string => in_string = true,
            '"' if in_string => in_string = false,
            '[' if !in_string => depth += 1,
            ']' if !in_string => {
                depth -= 1;
                if depth == 0 {
                    return Some(source[brace + 1..brace + offset].to_owned());
                }
            }
            _ => {}
        }
    }
    None
}

/// Every quoted string in a table literal.
fn strings(literal: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    for ch in literal.chars() {
        if ch == '"' {
            if in_string {
                out.push(std::mem::take(&mut current));
            }
            in_string = !in_string;
        } else if in_string {
            current.push(ch);
        }
    }
    out
}

fn canonical_pair_table(entries: &[(&str, &[&str])]) -> Vec<Vec<String>> {
    let mut records = entries
        .iter()
        .map(|(name, values)| {
            let mut values = values
                .iter()
                .map(|value| (*value).to_owned())
                .collect::<Vec<_>>();
            values.sort();
            let mut record = vec![(*name).to_owned()];
            record.extend(values);
            record
        })
        .collect::<Vec<_>>();
    records.sort();
    records
}

fn canonical_simple_pair_table(entries: &[(&str, &str)]) -> Vec<Vec<String>> {
    let mut records = entries
        .iter()
        .map(|(name, action)| vec![(*name).to_owned(), (*action).to_owned()])
        .collect::<Vec<_>>();
    records.sort();
    records
}

fn source_pair_table(literal: &str) -> Vec<Vec<String>> {
    let mut records = strings(literal)
        .chunks(2)
        .map(<[String]>::to_vec)
        .collect::<Vec<_>>();
    records.sort();
    records
}

fn group_names(
    entries: &[(&'static str, &[&'static str])],
) -> std::collections::BTreeSet<&'static str> {
    entries.iter().map(|(name, _)| *name).collect()
}

fn source_grouped_table(
    literal: &str,
    names: &std::collections::BTreeSet<&str>,
) -> Vec<Vec<String>> {
    // A grouped record starts with the tool name; subsequent strings belong to
    // that record until the next known tool name is seen.
    let mut out = Vec::new();
    for value in strings(literal) {
        if names.contains(value.as_str()) {
            out.push(vec![value]);
        } else if let Some(last) = out.last_mut() {
            last.push(value);
        }
    }
    for record in &mut out {
        record[1..].sort_unstable();
    }
    out.sort();
    out
}

fn source_string_table(literal: &str) -> Vec<String> {
    let mut values = strings(literal);
    values.sort();
    values
}

#[test]
fn shared_security_tables_do_not_drift_from_either_copy() {
    for (name, entries) in [
        ("PRIVATE_ACTION_READS", PRIVATE_ACTION_READS),
        ("PRIVATE_ACTION_WRITES", PRIVATE_ACTION_WRITES),
        ("DESTRUCTIVE_ACTIONS", DESTRUCTIVE_ACTIONS),
    ] {
        let expected = canonical_pair_table(entries);
        let names = group_names(entries);
        let envelope = table_literal(ENVELOPE, name).expect("envelope table");
        let security = table_literal(SECURITY, name).expect("security table");
        assert_eq!(
            source_grouped_table(&envelope, &names),
            expected,
            "{name} drifted in envelope.rs"
        );
        assert_eq!(
            source_grouped_table(&security, &names),
            expected,
            "{name} drifted in security.rs"
        );
    }
    let defaults = canonical_simple_pair_table(ACTION_DEFAULTS);
    assert_eq!(
        source_pair_table(&table_literal(ENVELOPE, "ACTION_DEFAULTS").expect("defaults")),
        defaults
    );
    assert_eq!(
        source_pair_table(&table_literal(SECURITY, "ACTION_DEFAULTS").expect("defaults")),
        defaults
    );

    let mut alias_names = std::collections::BTreeSet::new();
    let mut alias_records = Vec::new();
    for (tool, aliases) in ACTION_ALIASES {
        alias_names.insert(*tool);
        let mut record = vec![(*tool).to_owned()];
        for (from, to) in *aliases {
            record.push((*from).to_owned());
            record.push((*to).to_owned());
        }
        record[1..].sort_unstable();
        alias_records.push(record);
    }
    alias_records.sort();
    let alias_envelope = table_literal(ENVELOPE, "ACTION_ALIASES").expect("aliases");
    let alias_security = table_literal(SECURITY, "ACTION_ALIASES").expect("aliases");
    assert_eq!(
        source_grouped_table(&alias_envelope, &alias_names),
        alias_records
    );
    assert_eq!(
        source_grouped_table(&alias_security, &alias_names),
        alias_records
    );

    for name in ["BUILTIN_EMAIL_TOOLS", "BROWSER_READ_TOOLS"] {
        let literal = table_literal(SECURITY, name).expect("security-only table");
        let values = source_string_table(&literal);
        let canonical = if name == "BUILTIN_EMAIL_TOOLS" {
            let mut values = BUILTIN_EMAIL_TOOLS.to_vec();
            values.sort_unstable();
            values
        } else {
            let mut values = BROWSER_READ_TOOLS.to_vec();
            values.sort_unstable();
            values
        };
        assert_eq!(values, canonical.clone(), "{name} drifted");
    }

    assert!(table_values(PRIVATE_ACTION_READS, "manage_notes").contains(&"search"));
    assert!(is_destructive_action("manage_session", "truncate"));
    assert!(!is_destructive_action("manage_session", "rename"));
    assert_eq!(
        canonical_action("manage_calendar", "create"),
        "create_event"
    );
    assert_eq!(default_action("manage_tasks"), Some("list"));
}

// Expected values generated from `src/tool_execution.py`.
const FORMATTER_CASES: &[(&str, &str, &str)] = &[
    (
        r"run",
        r#"{"stdout": "out", "stderr": "err", "exit_code": 2}"#,
        r"### run
**stdout:**
```
out
```
**stderr:**
```
err
```
**exit_code:** 2",
    ),
    (
        r"bash",
        r#"{"output": "hi", "exit_code": 0}"#,
        r"### bash
```
hi
```",
    ),
    (
        r"bash",
        r#"{"output": "bad", "exit_code": 1}"#,
        r"### bash
```
bad
```
**exit_code:** 1",
    ),
    (
        r"read",
        r#"{"content": "body", "size": 4}"#,
        r"### read
**content (4 chars):**
```
body
```",
    ),
    (
        r"ask",
        r#"{"response": "yes", "model": "gpt"}"#,
        r"### ask
**gpt responded:**
yes",
    ),
    (
        r"chat",
        r#"{"results": "rows"}"#,
        r"### chat
rows",
    ),
    (
        r"new",
        r#"{"session_id": "s1", "name": "chat"}"#,
        r"### new
Session created: **chat** (id: `s1`, model: unknown)",
    ),
    (
        r"write",
        r#"{"success": true, "path": "a", "size": 3}"#,
        r"### write
File written: a (3 bytes)",
    ),
    (
        r"fail",
        r#"{"success": false, "error": "bad"}"#,
        r"### fail
Error: bad",
    ),
    (
        r"create",
        r#"{"action": "create", "title": "doc", "doc_id": "d1", "version": 1}"#,
        r#"### create
Document created: "doc" (id: d1, v1)"#,
    ),
    (
        r"edit",
        r#"{"action": "edit", "title": "doc", "version": 2, "applied": 3}"#,
        r#"### edit
Document edited: "doc" (v2, 3 edit(s) applied)"#,
    ),
    (
        r"err",
        r#"{"error": "bad"}"#,
        r"### err
**Error:** bad",
    ),
    (
        r"mix",
        r#"{"response": "ok", "events": [{"id": 1}]}"#,
        r#"### mix
ok
**data:**
```json
{
  "events": [
    {
      "id": 1
    }
  ]
}
```"#,
    ),
];
const ARG_CASES: &[(&str, &str, &str)] = &[
    (
        r"generate_image",
        r"a cat
model-x
1024x1024
high",
        r#"{"prompt": "a cat", "model": "model-x", "size": "1024x1024", "quality": "high"}"#,
    ),
    (
        r"manage_memory",
        r"ADD
remember this
people",
        r#"{"action": "add", "text": "remember this", "category": "people"}"#,
    ),
    (
        r"write_file",
        r"src/a.rs
line 1
line 2",
        r#"{"path": "src/a.rs", "content": "line 1\nline 2"}"#,
    ),
    (
        r"web_search",
        r"trains
second",
        r#"{"query": "trains"}"#,
    ),
    (
        r"web_search",
        r#"{"query":"trains"}"#,
        r#"{"query": "trains"}"#,
    ),
];

#[test]
fn formatter_and_arg_parsers_match_python_byte_for_byte() {
    for (description, payload, expected) in FORMATTER_CASES {
        let value = parse_json(payload).expect("payload");
        assert_eq!(
            &format_tool_result(description, &value),
            expected,
            "formatter for {description}"
        );
    }
    for (tool, payload, expected) in ARG_CASES {
        assert_eq!(
            &to_json(&build_mcp_args(tool, payload)),
            expected,
            "args for {tool} {payload}"
        );
    }
}
