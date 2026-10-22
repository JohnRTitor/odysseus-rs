//! T0501 — the serialised events match the Python's output byte-for-byte.
//!
//! Every expected string below was produced by Python's `json.dumps` on the
//! payload the corresponding Python code path builds, and by the same framing
//! the Python yields (`data: {json}\n\n`, `event: error\ndata: {json}\n\n`
//! and the bare `data: [DONE]\n\n` sentinel).
//!
//! The expected bytes are literal strings on purpose: comparing against a
//! re-serialisation of the same Rust value would pass by construction and
//! prove nothing.

use odysseus_domain::events::{
    AgentPrepEvent, AgentStepEvent, AgentTerminalEvent, AskUserEvent, AttachmentsEvent,
    BudgetExceededEvent, ChatTerminalEvent, CommentEvent, CompactedEvent, ContextTrimmedData,
    ContextTrimmedEvent, DeltaEvent, DocStreamDeltaEvent, DocStreamOpenEvent, DocSuggestionsEvent,
    DocUpdateEvent, ErrorEvent, EscalationFailedEvent, FallbackEvent, FallbackFailure,
    GeneratedImageEvent, IntentNudgeExhaustedEvent, JsonObject, JsonValue,
    LoopBreakerTriggeredEvent, MemoriesUsedEvent, MessageSavedEvent, MetricsEvent,
    ModelActualEvent, ModelInfoEvent, PlanUpdateEvent, RagSourcesEvent, ResearchDoneData,
    ResearchDoneEvent, ResearchFindingsEvent, ResearchProgressEvent, ResearchSourcesEvent,
    RoundsExhaustedEvent, SkillSaveFailedEvent, StreamEvent, TeacherTakeoverEvent,
    ToolApprovalResolvedEvent, ToolCall, ToolCallDeltaEvent, ToolCallsEvent, ToolOutputEvent,
    ToolProgressEvent, ToolStartEvent, UiControlEvent, UsageData, UsageEvent, WebSourcesEvent,
    WorkspaceRejectedData, WorkspaceRejectedEvent,
};

/// A `JsonObject` from `(key, value)` pairs, in the order given.
fn object(entries: &[(&str, JsonValue)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

/// A `JsonValue` from anything that converts into one.
fn jv<T: Into<JsonValue>>(value: T) -> JsonValue {
    value.into()
}

#[test]
fn delta_is_byte_identical_to_the_python() {
    let event = StreamEvent::Delta(DeltaEvent {
        delta: "Hello".to_owned(),
        ..Default::default()
    });
    assert_eq!(event.to_json(), "{\"delta\": \"Hello\"}");
    assert_eq!(event.to_sse(), "data: {\"delta\": \"Hello\"}\n\n");
}

#[test]
fn delta_with_thinking_flag_is_byte_identical_to_the_python() {
    let event = StreamEvent::Delta(DeltaEvent {
        delta: "Hmm".to_owned(),
        thinking: true,
        ..Default::default()
    });
    assert_eq!(event.to_json(), "{\"delta\": \"Hmm\", \"thinking\": true}");
    assert_eq!(
        event.to_sse(),
        "data: {\"delta\": \"Hmm\", \"thinking\": true}\n\n"
    );
}

#[test]
fn delta_with_non_ascii_text_is_byte_identical_to_the_python() {
    let event = StreamEvent::Delta(DeltaEvent {
        delta: "caf\u{e9} \u{2615}".to_owned(),
        ..Default::default()
    });
    assert_eq!(event.to_json(), "{\"delta\": \"caf\\u00e9 \\u2615\"}");
    assert_eq!(
        event.to_sse(),
        "data: {\"delta\": \"caf\\u00e9 \\u2615\"}\n\n"
    );
}

#[test]
fn delta_from_the_teacher_segment_is_byte_identical_to_the_python() {
    let event = StreamEvent::Delta(DeltaEvent {
        delta: "Hello".to_owned(),
        teacher: Some(true),
        ..Default::default()
    });
    assert_eq!(event.to_json(), "{\"delta\": \"Hello\", \"teacher\": true}");
    assert_eq!(
        event.to_sse(),
        "data: {\"delta\": \"Hello\", \"teacher\": true}\n\n"
    );
}

#[test]
fn usage_is_byte_identical_to_the_python() {
    let event = StreamEvent::Usage(UsageEvent {
        data: UsageData {
            input_tokens: 12,
            output_tokens: 34,
            model: Some("gpt-4o".to_owned()),
            requested_model: Some("gpt-4o-mini".to_owned()),
            gen_tps: Some(42.5),
            prefill_tps: Some(1200.0),
        },
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"usage\", \"data\": {\"input_tokens\": 12, \"output_tokens\": 34, \"model\": \"gpt-4o\", \"requested_model\": \"gpt-4o-mini\", \"gen_tps\": 42.5, \"prefill_tps\": 1200.0}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"usage\", \"data\": {\"input_tokens\": 12, \"output_tokens\": 34, \"model\": \"gpt-4o\", \"requested_model\": \"gpt-4o-mini\", \"gen_tps\": 42.5, \"prefill_tps\": 1200.0}}\n\n"
    );
}

#[test]
fn tool_calls_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolCalls(ToolCallsEvent {
        calls: vec![ToolCall {
            id: "call_0".to_owned(),
            name: "bash".to_owned(),
            arguments: "{\"cmd\":\"ls\"}".to_owned(),
            extra_content: None,
        }],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_0\", \"name\": \"bash\", \"arguments\": \"{\\\"cmd\\\":\\\"ls\\\"}\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_0\", \"name\": \"bash\", \"arguments\": \"{\\\"cmd\\\":\\\"ls\\\"}\"}]}\n\n"
    );
}

#[test]
fn tool_call_delta_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolCallDelta(ToolCallDeltaEvent {
        index: 0,
        name: "bash".to_owned(),
        arg_delta: "{\"cmd\":".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_call_delta\", \"index\": 0, \"name\": \"bash\", \"arg_delta\": \"{\\\"cmd\\\":\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_call_delta\", \"index\": 0, \"name\": \"bash\", \"arg_delta\": \"{\\\"cmd\\\":\"}\n\n"
    );
}

#[test]
fn model_actual_is_byte_identical_to_the_python() {
    let event = StreamEvent::ModelActual(ModelActualEvent {
        requested_model: "gpt-4o-mini".to_owned(),
        model: "gpt-4o".to_owned(),
        requested_endpoint_id: None,
        requested_endpoint_label: Some("Local".to_owned()),
        endpoint_id: Some("ep-1".to_owned()),
        endpoint_label: Some("Local".to_owned()),
        round: Some(2),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"model_actual\", \"requested_model\": \"gpt-4o-mini\", \"model\": \"gpt-4o\", \"requested_endpoint_id\": null, \"requested_endpoint_label\": \"Local\", \"endpoint_id\": \"ep-1\", \"endpoint_label\": \"Local\", \"round\": 2}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"model_actual\", \"requested_model\": \"gpt-4o-mini\", \"model\": \"gpt-4o\", \"requested_endpoint_id\": null, \"requested_endpoint_label\": \"Local\", \"endpoint_id\": \"ep-1\", \"endpoint_label\": \"Local\", \"round\": 2}\n\n"
    );
}

#[test]
fn error_transport_failure_is_byte_identical_to_the_python() {
    let event = StreamEvent::Error(ErrorEvent::transport("Cannot reach host", 503));
    assert_eq!(
        event.to_json(),
        "{\"error\": \"Cannot reach host\", \"status\": 503}"
    );
    assert_eq!(
        event.to_sse(),
        "event: error\ndata: {\"error\": \"Cannot reach host\", \"status\": 503}\n\n"
    );
}

#[test]
fn error_transport_failure_without_fallback_is_byte_identical_to_the_python() {
    let event = StreamEvent::Error(ErrorEvent::transport_no_fallback("Upstream timeout", 504));
    assert_eq!(
        event.to_json(),
        "{\"error\": \"Upstream timeout\", \"status\": 504, \"fallback_eligible\": false}"
    );
    assert_eq!(
        event.to_sse(),
        "event: error\ndata: {\"error\": \"Upstream timeout\", \"status\": 504, \"fallback_eligible\": false}\n\n"
    );
}

#[test]
fn error_http_failure_is_byte_identical_to_the_python() {
    let event = StreamEvent::Error(ErrorEvent::status_text_raw(502, "Bad gateway", "<html>"));
    assert_eq!(
        event.to_json(),
        "{\"status\": 502, \"text\": \"Bad gateway\", \"raw\": \"<html>\"}"
    );
    assert_eq!(
        event.to_sse(),
        "event: error\ndata: {\"status\": 502, \"text\": \"Bad gateway\", \"raw\": \"<html>\"}\n\n"
    );
}

#[test]
fn error_degenerate_stream_guard_is_byte_identical_to_the_python() {
    let event = StreamEvent::Error(ErrorEvent::guard(502, "Stopped generation"));
    assert_eq!(
        event.to_json(),
        "{\"status\": 502, \"text\": \"Stopped generation\", \"error\": \"Stopped generation\", \"fallback_eligible\": false}"
    );
    assert_eq!(
        event.to_sse(),
        "event: error\ndata: {\"status\": 502, \"text\": \"Stopped generation\", \"error\": \"Stopped generation\", \"fallback_eligible\": false}\n\n"
    );
}

#[test]
fn agent_prep_is_byte_identical_to_the_python() {
    let event = StreamEvent::AgentPrep(AgentPrepEvent {
        data: object(&[
            ("request_setup", jv(0.1)),
            ("tool_selection", jv(0.25)),
            ("prompt_build", jv(0.5)),
            ("context_trim", jv(0.75)),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"agent_prep\", \"data\": {\"request_setup\": 0.1, \"tool_selection\": 0.25, \"prompt_build\": 0.5, \"context_trim\": 0.75}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"agent_prep\", \"data\": {\"request_setup\": 0.1, \"tool_selection\": 0.25, \"prompt_build\": 0.5, \"context_trim\": 0.75}}\n\n"
    );
}

#[test]
fn agent_step_is_byte_identical_to_the_python() {
    let event = StreamEvent::AgentStep(AgentStepEvent {
        round: 3,
        ..Default::default()
    });
    assert_eq!(event.to_json(), "{\"type\": \"agent_step\", \"round\": 3}");
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"agent_step\", \"round\": 3}\n\n"
    );
}

#[test]
fn agent_terminal_is_byte_identical_to_the_python() {
    let event = StreamEvent::AgentTerminal(AgentTerminalEvent {
        data: object(&[
            ("failed", jv(true)),
            (
                "failure",
                jv(object(&[
                    ("message", jv("Model request failed (HTTP 502)")),
                    ("status", jv(502)),
                ])),
            ),
            ("model", jv("gpt-4o")),
            ("requested_model", jv("gpt-4o")),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"agent_terminal\", \"data\": {\"failed\": true, \"failure\": {\"message\": \"Model request failed (HTTP 502)\", \"status\": 502}, \"model\": \"gpt-4o\", \"requested_model\": \"gpt-4o\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"agent_terminal\", \"data\": {\"failed\": true, \"failure\": {\"message\": \"Model request failed (HTTP 502)\", \"status\": 502}, \"model\": \"gpt-4o\", \"requested_model\": \"gpt-4o\"}}\n\n"
    );
}

#[test]
fn tool_start_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolStart(ToolStartEvent {
        tool: "bash".to_owned(),
        command: "ls -la".to_owned(),
        full_command: Some("ls -la /tmp".to_owned()),
        round: Some(1),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_start\", \"tool\": \"bash\", \"command\": \"ls -la\", \"full_command\": \"ls -la /tmp\", \"round\": 1}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_start\", \"tool\": \"bash\", \"command\": \"ls -la\", \"full_command\": \"ls -la /tmp\", \"round\": 1}\n\n"
    );
}

#[test]
fn tool_start_for_an_approved_tool_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolStart(ToolStartEvent {
        tool: "bash".to_owned(),
        command: "ls".to_owned(),
        full_command: Some("ls /tmp".to_owned()),
        round: Some(0),
        approved: Some(true),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_start\", \"tool\": \"bash\", \"command\": \"ls\", \"full_command\": \"ls /tmp\", \"round\": 0, \"approved\": true}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_start\", \"tool\": \"bash\", \"command\": \"ls\", \"full_command\": \"ls /tmp\", \"round\": 0, \"approved\": true}\n\n"
    );
}

#[test]
fn tool_start_for_image_generation_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolStart(ToolStartEvent {
        tool: "generate_image".to_owned(),
        command: "a cat".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_start\", \"tool\": \"generate_image\", \"command\": \"a cat\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_start\", \"tool\": \"generate_image\", \"command\": \"a cat\"}\n\n"
    );
}

#[test]
fn tool_progress_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolProgress(ToolProgressEvent {
        tool: "bash".to_owned(),
        round: Some(1),
        progress: object(&[("elapsed_s", jv(3)), ("tail", jv("still running"))]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_progress\", \"tool\": \"bash\", \"round\": 1, \"elapsed_s\": 3, \"tail\": \"still running\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_progress\", \"tool\": \"bash\", \"round\": 1, \"elapsed_s\": 3, \"tail\": \"still running\"}\n\n"
    );
}

#[test]
fn tool_output_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolOutput(ToolOutputEvent {
        fields: object(&[
            ("tool", jv("bash")),
            ("command", jv("ls -la")),
            ("output", jv("total 0")),
            ("exit_code", jv(0)),
        ]),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_output\", \"tool\": \"bash\", \"command\": \"ls -la\", \"output\": \"total 0\", \"exit_code\": 0}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_output\", \"tool\": \"bash\", \"command\": \"ls -la\", \"output\": \"total 0\", \"exit_code\": 0}\n\n"
    );
}

#[test]
fn tool_output_with_a_null_exit_code_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolOutput(ToolOutputEvent {
        fields: object(&[
            ("tool", jv("manage_tasks")),
            ("command", jv("list")),
            ("output", jv("")),
            ("exit_code", jv(JsonValue::Null)),
        ]),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_output\", \"tool\": \"manage_tasks\", \"command\": \"list\", \"output\": \"\", \"exit_code\": null}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_output\", \"tool\": \"manage_tasks\", \"command\": \"list\", \"output\": \"\", \"exit_code\": null}\n\n"
    );
}

#[test]
fn web_sources_is_byte_identical_to_the_python() {
    let event = StreamEvent::WebSources(WebSourcesEvent {
        data: vec![jv(object(&[
            ("title", jv("Example")),
            ("url", jv("https://example.com")),
        ]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"web_sources\", \"data\": [{\"title\": \"Example\", \"url\": \"https://example.com\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"web_sources\", \"data\": [{\"title\": \"Example\", \"url\": \"https://example.com\"}]}\n\n"
    );
}

#[test]
fn ask_user_is_byte_identical_to_the_python() {
    let event = StreamEvent::AskUser(AskUserEvent {
        data: object(&[
            ("kind", jv("tool_approval")),
            ("approval_id", jv("abc123")),
            ("question", jv("Allow this task to continue?")),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"ask_user\", \"data\": {\"kind\": \"tool_approval\", \"approval_id\": \"abc123\", \"question\": \"Allow this task to continue?\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"ask_user\", \"data\": {\"kind\": \"tool_approval\", \"approval_id\": \"abc123\", \"question\": \"Allow this task to continue?\"}}\n\n"
    );
}

#[test]
fn plan_update_is_byte_identical_to_the_python() {
    let event = StreamEvent::PlanUpdate(PlanUpdateEvent {
        data: object(&[("plan", jv("- [x] done"))]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"plan_update\", \"data\": {\"plan\": \"- [x] done\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"plan_update\", \"data\": {\"plan\": \"- [x] done\"}}\n\n"
    );
}

#[test]
fn doc_stream_open_is_byte_identical_to_the_python() {
    let event = StreamEvent::DocStreamOpen(DocStreamOpenEvent {
        title: "Notes".to_owned(),
        language: "markdown".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"doc_stream_open\", \"title\": \"Notes\", \"language\": \"markdown\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"doc_stream_open\", \"title\": \"Notes\", \"language\": \"markdown\"}\n\n"
    );
}

#[test]
fn doc_stream_delta_is_byte_identical_to_the_python() {
    let event = StreamEvent::DocStreamDelta(DocStreamDeltaEvent {
        content: "# Notes".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"doc_stream_delta\", \"content\": \"# Notes\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"doc_stream_delta\", \"content\": \"# Notes\"}\n\n"
    );
}

#[test]
fn doc_update_is_byte_identical_to_the_python() {
    let event = StreamEvent::DocUpdate(DocUpdateEvent {
        fields: object(&[
            ("doc_id", jv("d1")),
            ("content", jv("body")),
            ("version", jv(2)),
            ("title", jv("T")),
            ("language", jv("markdown")),
        ]),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"doc_update\", \"doc_id\": \"d1\", \"content\": \"body\", \"version\": 2, \"title\": \"T\", \"language\": \"markdown\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"doc_update\", \"doc_id\": \"d1\", \"content\": \"body\", \"version\": 2, \"title\": \"T\", \"language\": \"markdown\"}\n\n"
    );
}

#[test]
fn doc_suggestions_is_byte_identical_to_the_python() {
    let event = StreamEvent::DocSuggestions(DocSuggestionsEvent {
        doc_id: "d1".to_owned(),
        suggestions: vec![jv(object(&[
            ("start", jv(1)),
            ("end", jv(2)),
            ("text", jv("x")),
        ]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"doc_suggestions\", \"doc_id\": \"d1\", \"suggestions\": [{\"start\": 1, \"end\": 2, \"text\": \"x\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"doc_suggestions\", \"doc_id\": \"d1\", \"suggestions\": [{\"start\": 1, \"end\": 2, \"text\": \"x\"}]}\n\n"
    );
}

#[test]
fn ui_control_is_byte_identical_to_the_python() {
    let event = StreamEvent::UiControl(UiControlEvent {
        data: object(&[("ui_event", jv("open_panel")), ("panel", jv("notes"))]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"ui_control\", \"data\": {\"ui_event\": \"open_panel\", \"panel\": \"notes\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"ui_control\", \"data\": {\"ui_event\": \"open_panel\", \"panel\": \"notes\"}}\n\n"
    );
}

#[test]
fn compacted_is_byte_identical_to_the_python() {
    let event = StreamEvent::Compacted(CompactedEvent {
        context_length: 32768,
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"compacted\", \"context_length\": 32768}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"compacted\", \"context_length\": 32768}\n\n"
    );
}

#[test]
fn context_trimmed_is_byte_identical_to_the_python() {
    let event = StreamEvent::ContextTrimmed(ContextTrimmedEvent {
        data: ContextTrimmedData {
            context_length: 8192,
            messages_before: 40,
            messages_after: 12,
            tokens_before: 30000,
            tokens_after: 7000,
        },
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"context_trimmed\", \"data\": {\"context_length\": 8192, \"messages_before\": 40, \"messages_after\": 12, \"tokens_before\": 30000, \"tokens_after\": 7000}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"context_trimmed\", \"data\": {\"context_length\": 8192, \"messages_before\": 40, \"messages_after\": 12, \"tokens_before\": 30000, \"tokens_after\": 7000}}\n\n"
    );
}

#[test]
fn metrics_is_byte_identical_to_the_python() {
    let event = StreamEvent::Metrics(MetricsEvent {
        data: object(&[
            ("response_time", jv(1.25)),
            ("time_to_first_token", jv(0.5)),
            ("input_tokens", jv(100)),
            ("output_tokens", jv(50)),
            ("tokens_per_second", jv(40.0)),
            ("tps_source", jv("backend")),
            ("total_tokens", jv(150)),
            ("request_context_tokens", jv(120)),
            ("context_length", jv(8192)),
            ("context_percent", jv(1.5)),
            ("usage_source", jv("real")),
            ("model", jv("gpt-4o")),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"metrics\", \"data\": {\"response_time\": 1.25, \"time_to_first_token\": 0.5, \"input_tokens\": 100, \"output_tokens\": 50, \"tokens_per_second\": 40.0, \"tps_source\": \"backend\", \"total_tokens\": 150, \"request_context_tokens\": 120, \"context_length\": 8192, \"context_percent\": 1.5, \"usage_source\": \"real\", \"model\": \"gpt-4o\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"metrics\", \"data\": {\"response_time\": 1.25, \"time_to_first_token\": 0.5, \"input_tokens\": 100, \"output_tokens\": 50, \"tokens_per_second\": 40.0, \"tps_source\": \"backend\", \"total_tokens\": 150, \"request_context_tokens\": 120, \"context_length\": 8192, \"context_percent\": 1.5, \"usage_source\": \"real\", \"model\": \"gpt-4o\"}}\n\n"
    );
}

#[test]
fn metrics_with_a_float_that_needs_exponent_notation_is_byte_identical_to_the_python() {
    let event = StreamEvent::Metrics(MetricsEvent {
        data: object(&[("tokens_per_second", jv(1e16))]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"metrics\", \"data\": {\"tokens_per_second\": 1e+16}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"metrics\", \"data\": {\"tokens_per_second\": 1e+16}}\n\n"
    );
}

#[test]
fn budget_exceeded_is_byte_identical_to_the_python() {
    let event = StreamEvent::BudgetExceeded(BudgetExceededEvent {
        limit: 10,
        used: 10,
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"budget_exceeded\", \"limit\": 10, \"used\": 10}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"budget_exceeded\", \"limit\": 10, \"used\": 10}\n\n"
    );
}

#[test]
fn rounds_exhausted_is_byte_identical_to_the_python() {
    let event = StreamEvent::RoundsExhausted(RoundsExhaustedEvent {
        rounds: 12,
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"rounds_exhausted\", \"rounds\": 12}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"rounds_exhausted\", \"rounds\": 12}\n\n"
    );
}

#[test]
fn loop_breaker_triggered_is_byte_identical_to_the_python() {
    let event = StreamEvent::LoopBreakerTriggered(LoopBreakerTriggeredEvent {
        reason: "loop_breaker_stall".to_owned(),
        message: "The loop-breaker detected repeated tool calls.".to_owned(),
        round: 4,
        detail: "repeating the same tool calls without new progress".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"loop_breaker_triggered\", \"reason\": \"loop_breaker_stall\", \"message\": \"The loop-breaker detected repeated tool calls.\", \"round\": 4, \"detail\": \"repeating the same tool calls without new progress\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"loop_breaker_triggered\", \"reason\": \"loop_breaker_stall\", \"message\": \"The loop-breaker detected repeated tool calls.\", \"round\": 4, \"detail\": \"repeating the same tool calls without new progress\"}\n\n"
    );
}

#[test]
fn intent_nudge_exhausted_is_byte_identical_to_the_python() {
    let event = StreamEvent::IntentNudgeExhausted(IntentNudgeExhaustedEvent {
        reason: "intent_without_action_nudge_cap".to_owned(),
        message: "The agent stopped.".to_owned(),
        round: 3,
        nudges: 2,
        matched: "Let me check the logs".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"intent_nudge_exhausted\", \"reason\": \"intent_without_action_nudge_cap\", \"message\": \"The agent stopped.\", \"round\": 3, \"nudges\": 2, \"matched\": \"Let me check the logs\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"intent_nudge_exhausted\", \"reason\": \"intent_without_action_nudge_cap\", \"message\": \"The agent stopped.\", \"round\": 3, \"nudges\": 2, \"matched\": \"Let me check the logs\"}\n\n"
    );
}

#[test]
fn generated_image_is_byte_identical_to_the_python() {
    let event = StreamEvent::GeneratedImage(GeneratedImageEvent {
        url: "https://img/1.png".to_owned(),
        image_url: Some("https://img/1.png".to_owned()),
        image_id: Some("i1".to_owned()),
        image_prompt: Some("a cat".to_owned()),
        image_model: Some("flux".to_owned()),
        image_size: Some("1024x1024".to_owned()),
        image_quality: Some("standard".to_owned()),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"generated_image\", \"url\": \"https://img/1.png\", \"image_url\": \"https://img/1.png\", \"image_id\": \"i1\", \"image_prompt\": \"a cat\", \"image_model\": \"flux\", \"image_size\": \"1024x1024\", \"image_quality\": \"standard\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"generated_image\", \"url\": \"https://img/1.png\", \"image_url\": \"https://img/1.png\", \"image_id\": \"i1\", \"image_prompt\": \"a cat\", \"image_model\": \"flux\", \"image_size\": \"1024x1024\", \"image_quality\": \"standard\"}\n\n"
    );
}

#[test]
fn fallback_is_byte_identical_to_the_python() {
    let event = StreamEvent::Fallback(FallbackEvent {
        selected_model: "a".to_owned(),
        answered_by: "b".to_owned(),
        selected_endpoint_id: None,
        selected_endpoint_label: None,
        selected_endpoint_cost_tracked: None,
        answered_by_endpoint_id: Some("ep2".to_owned()),
        answered_by_endpoint_label: Some("Cloud".to_owned()),
        answered_by_endpoint_cost_tracked: Some(true),
        candidate_index: 1,
        reason: "HTTP 503".to_owned(),
        failures: vec![FallbackFailure {
            candidate_index: 0,
            model: "a".to_owned(),
            status: 503,
        }],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"fallback\", \"selected_model\": \"a\", \"answered_by\": \"b\", \"selected_endpoint_id\": null, \"selected_endpoint_label\": null, \"selected_endpoint_cost_tracked\": null, \"answered_by_endpoint_id\": \"ep2\", \"answered_by_endpoint_label\": \"Cloud\", \"answered_by_endpoint_cost_tracked\": true, \"candidate_index\": 1, \"reason\": \"HTTP 503\", \"failures\": [{\"candidate_index\": 0, \"model\": \"a\", \"status\": 503}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"fallback\", \"selected_model\": \"a\", \"answered_by\": \"b\", \"selected_endpoint_id\": null, \"selected_endpoint_label\": null, \"selected_endpoint_cost_tracked\": null, \"answered_by_endpoint_id\": \"ep2\", \"answered_by_endpoint_label\": \"Cloud\", \"answered_by_endpoint_cost_tracked\": true, \"candidate_index\": 1, \"reason\": \"HTTP 503\", \"failures\": [{\"candidate_index\": 0, \"model\": \"a\", \"status\": 503}]}\n\n"
    );
}

#[test]
fn tool_progress_for_image_generation_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolProgress(ToolProgressEvent {
        tool: "generate_image".to_owned(),
        progress: object(&[
            ("message", jv("Generating image\u{2026} 2s")),
            ("elapsed", jv(2)),
            ("tick", jv(1)),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_progress\", \"tool\": \"generate_image\", \"message\": \"Generating image\\u2026 2s\", \"elapsed\": 2, \"tick\": 1}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_progress\", \"tool\": \"generate_image\", \"message\": \"Generating image\\u2026 2s\", \"elapsed\": 2, \"tick\": 1}\n\n"
    );
}

#[test]
fn tool_calls_with_a_gemini_thought_signature_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolCalls(ToolCallsEvent {
        calls: vec![ToolCall {
            id: "call_0".to_owned(),
            name: "create_document".to_owned(),
            arguments: "{}".to_owned(),
            extra_content: Some(jv(object(&[("thought_signature", jv("sig"))]))),
        }],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_0\", \"name\": \"create_document\", \"arguments\": \"{}\", \"extra_content\": {\"thought_signature\": \"sig\"}}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_calls\", \"calls\": [{\"id\": \"call_0\", \"name\": \"create_document\", \"arguments\": \"{}\", \"extra_content\": {\"thought_signature\": \"sig\"}}]}\n\n"
    );
}

#[test]
fn workspace_rejected_is_byte_identical_to_the_python() {
    let event = StreamEvent::WorkspaceRejected(WorkspaceRejectedEvent {
        data: WorkspaceRejectedData {
            path: "/etc".to_owned(),
        },
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"workspace_rejected\", \"data\": {\"path\": \"/etc\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"workspace_rejected\", \"data\": {\"path\": \"/etc\"}}\n\n"
    );
}

#[test]
fn attachments_is_byte_identical_to_the_python() {
    let event = StreamEvent::Attachments(AttachmentsEvent {
        data: vec![jv(object(&[("id", jv("a1")), ("name", jv("x.png"))]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"attachments\", \"data\": [{\"id\": \"a1\", \"name\": \"x.png\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"attachments\", \"data\": [{\"id\": \"a1\", \"name\": \"x.png\"}]}\n\n"
    );
}

#[test]
fn rag_sources_is_byte_identical_to_the_python() {
    let event = StreamEvent::RagSources(RagSourcesEvent {
        data: vec![jv(object(&[("path", jv("a.py")), ("score", jv(0.5))]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"rag_sources\", \"data\": [{\"path\": \"a.py\", \"score\": 0.5}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"rag_sources\", \"data\": [{\"path\": \"a.py\", \"score\": 0.5}]}\n\n"
    );
}

#[test]
fn memories_used_is_byte_identical_to_the_python() {
    let event = StreamEvent::MemoriesUsed(MemoriesUsedEvent {
        data: vec![jv(object(&[("id", jv("m1")), ("text", jv("likes tea"))]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"memories_used\", \"data\": [{\"id\": \"m1\", \"text\": \"likes tea\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"memories_used\", \"data\": [{\"id\": \"m1\", \"text\": \"likes tea\"}]}\n\n"
    );
}

#[test]
fn model_info_is_byte_identical_to_the_python() {
    let event = StreamEvent::ModelInfo(ModelInfoEvent {
        model: "gpt-4o".to_owned(),
        endpoint_id: Some("ep1".to_owned()),
        endpoint_label: Some("Local".to_owned()),
        suffix: Some("Research".to_owned()),
        character_name: Some("Zeus".to_owned()),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"model_info\", \"model\": \"gpt-4o\", \"endpoint_id\": \"ep1\", \"endpoint_label\": \"Local\", \"suffix\": \"Research\", \"character_name\": \"Zeus\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"model_info\", \"model\": \"gpt-4o\", \"endpoint_id\": \"ep1\", \"endpoint_label\": \"Local\", \"suffix\": \"Research\", \"character_name\": \"Zeus\"}\n\n"
    );
}

#[test]
fn research_progress_is_byte_identical_to_the_python() {
    let event = StreamEvent::ResearchProgress(ResearchProgressEvent {
        data: object(&[("stage", jv("searching")), ("percent", jv(40))]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"research_progress\", \"data\": {\"stage\": \"searching\", \"percent\": 40}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"research_progress\", \"data\": {\"stage\": \"searching\", \"percent\": 40}}\n\n"
    );
}

#[test]
fn research_sources_is_byte_identical_to_the_python() {
    let event = StreamEvent::ResearchSources(ResearchSourcesEvent {
        data: vec![jv(object(&[("url", jv("https://x"))]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"research_sources\", \"data\": [{\"url\": \"https://x\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"research_sources\", \"data\": [{\"url\": \"https://x\"}]}\n\n"
    );
}

#[test]
fn research_findings_is_byte_identical_to_the_python() {
    let event = StreamEvent::ResearchFindings(ResearchFindingsEvent {
        data: vec![jv(object(&[("title", jv("Finding"))]))],
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"research_findings\", \"data\": [{\"title\": \"Finding\"}]}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"research_findings\", \"data\": [{\"title\": \"Finding\"}]}\n\n"
    );
}

#[test]
fn research_done_is_byte_identical_to_the_python() {
    let event = StreamEvent::ResearchDone(ResearchDoneEvent {
        data: ResearchDoneData {
            session_id: "r1".to_owned(),
        },
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"research_done\", \"data\": {\"session_id\": \"r1\"}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"research_done\", \"data\": {\"session_id\": \"r1\"}}\n\n"
    );
}

#[test]
fn message_saved_is_byte_identical_to_the_python() {
    let event = StreamEvent::MessageSaved(MessageSavedEvent {
        id: "m-uuid".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"message_saved\", \"id\": \"m-uuid\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"message_saved\", \"id\": \"m-uuid\"}\n\n"
    );
}

#[test]
fn chat_terminal_is_byte_identical_to_the_python() {
    let event = StreamEvent::ChatTerminal(ChatTerminalEvent {
        data: object(&[
            ("failed", jv(true)),
            (
                "failure",
                jv(object(&[
                    ("status", jv(502)),
                    ("message", jv("Model request failed (HTTP 502)")),
                ])),
            ),
        ]),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"chat_terminal\", \"data\": {\"failed\": true, \"failure\": {\"status\": 502, \"message\": \"Model request failed (HTTP 502)\"}}}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"chat_terminal\", \"data\": {\"failed\": true, \"failure\": {\"status\": 502, \"message\": \"Model request failed (HTTP 502)\"}}}\n\n"
    );
}

#[test]
fn tool_approval_resolved_is_byte_identical_to_the_python() {
    let event = StreamEvent::ToolApprovalResolved(ToolApprovalResolvedEvent {
        decision: "allow_task".to_owned(),
        ..Default::default()
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"tool_approval_resolved\", \"decision\": \"allow_task\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"tool_approval_resolved\", \"decision\": \"allow_task\"}\n\n"
    );
}

#[test]
fn teacher_takeover_is_byte_identical_to_the_python() {
    let event = StreamEvent::TeacherTakeover(TeacherTakeoverEvent {
        teacher_model: "teacher-x".to_owned(),
        student_failure: "no answer".to_owned(),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"teacher_takeover\", \"teacher_model\": \"teacher-x\", \"student_failure\": \"no answer\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"teacher_takeover\", \"teacher_model\": \"teacher-x\", \"student_failure\": \"no answer\"}\n\n"
    );
}

#[test]
fn escalation_failed_is_byte_identical_to_the_python() {
    let event = StreamEvent::EscalationFailed(EscalationFailedEvent {
        reason: "teacher endpoint not resolvable".to_owned(),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"escalation_failed\", \"reason\": \"teacher endpoint not resolvable\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"escalation_failed\", \"reason\": \"teacher endpoint not resolvable\"}\n\n"
    );
}

#[test]
fn skill_save_failed_is_byte_identical_to_the_python() {
    let event = StreamEvent::SkillSaveFailed(SkillSaveFailedEvent {
        reason: "teacher did not emit valid skill JSON".to_owned(),
    });
    assert_eq!(
        event.to_json(),
        "{\"type\": \"skill_save_failed\", \"reason\": \"teacher did not emit valid skill JSON\"}"
    );
    assert_eq!(
        event.to_sse(),
        "data: {\"type\": \"skill_save_failed\", \"reason\": \"teacher did not emit valid skill JSON\"}\n\n"
    );
}

#[test]
fn the_done_sentinel_is_the_bare_python_sentinel() {
    let event = StreamEvent::Done;
    assert_eq!(event.to_json(), "[DONE]");
    assert_eq!(event.to_sse(), "data: [DONE]\n\n");
}

#[test]
fn a_keep_alive_comment_is_an_sse_comment() {
    let event = StreamEvent::Comment(CommentEvent {
        text: "heartbeat 3".to_owned(),
    });
    assert_eq!(event.to_sse(), ": heartbeat 3\n\n");
}

/// Every float the Python can put on the wire, and the exact text
/// `float.__repr__` gives it.
const PYTHON_FLOAT_REPRS: &[(&str, &str)] = &[
    ("0.0", "0.0"),
    ("-0.0", "-0.0"),
    ("1.0", "1.0"),
    ("0.5", "0.5"),
    ("0.00012", "0.00012"),
    ("1e+16", "1e+16"),
    ("1000000000000000.0", "1000000000000000.0"),
    ("1e-05", "1e-05"),
    ("1e+100", "1e+100"),
    ("1.5e-08", "1.5e-08"),
    ("1234567890123456.0", "1234567890123456.0"),
    ("2.0", "2.0"),
    ("0.3333333333333333", "0.3333333333333333"),
    ("-2.5", "-2.5"),
    ("0.1", "0.1"),
];

#[test]
fn floats_render_the_way_python_reprs_them() {
    for (value, expected) in PYTHON_FLOAT_REPRS {
        let number: f64 = value.parse().expect("a float literal");
        let event = StreamEvent::Metrics(MetricsEvent {
            data: object(&[("value", jv(number))]),
            ..Default::default()
        });
        let rendered = event.to_json();
        let expected_json =
            format!("{{\"type\": \"metrics\", \"data\": {{\"value\": {expected}}}}}");
        assert_eq!(rendered, expected_json, "float {value}");
    }
}
