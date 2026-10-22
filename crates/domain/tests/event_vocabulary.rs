//! The event vocabulary is complete and every variant is reachable.
//!
//! `API_MIGRATION.md` §1.4 calls the SSE event vocabulary "the single most
//! important compatibility surface in the migration": the browser dispatches
//! on the event names, so a missing variant is a runtime gap that no compile
//! error would show. This file pins the vocabulary down — one instance of
//! every variant, and the exact set of `type` discriminators they carry.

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

/// Every `type` discriminator the Python can put on the wire.
///
/// The list is the browser's contract: `chat.js` switches on exactly these
/// names. `delta`, `event: error`, `[DONE]` and the keep-alive comments carry
/// no discriminator and are therefore absent.
const EVENT_TYPES: &[&str] = &[
    "agent_prep",
    "agent_step",
    "agent_terminal",
    "ask_user",
    "attachments",
    "budget_exceeded",
    "chat_terminal",
    "compacted",
    "context_trimmed",
    "doc_stream_delta",
    "doc_stream_open",
    "doc_suggestions",
    "doc_update",
    "escalation_failed",
    "fallback",
    "generated_image",
    "intent_nudge_exhausted",
    "loop_breaker_triggered",
    "memories_used",
    "message_saved",
    "metrics",
    "model_actual",
    "model_info",
    "plan_update",
    "rag_sources",
    "research_done",
    "research_findings",
    "research_progress",
    "research_sources",
    "rounds_exhausted",
    "skill_save_failed",
    "teacher_takeover",
    "tool_approval_resolved",
    "tool_call_delta",
    "tool_calls",
    "tool_output",
    "tool_progress",
    "tool_start",
    "ui_control",
    "usage",
    "web_sources",
    "workspace_rejected",
];

fn object(entries: &[(&str, JsonValue)]) -> JsonObject {
    entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect()
}

fn jv<T: Into<JsonValue>>(value: T) -> JsonValue {
    value.into()
}

/// One instance of every variant of [`StreamEvent`].
fn every_event() -> Vec<StreamEvent> {
    vec![
        StreamEvent::Delta(DeltaEvent::default()),
        StreamEvent::Usage(UsageEvent {
            data: UsageData::default(),
            ..Default::default()
        }),
        StreamEvent::ToolCalls(ToolCallsEvent {
            calls: vec![ToolCall::default()],
            ..Default::default()
        }),
        StreamEvent::ToolCallDelta(ToolCallDeltaEvent::default()),
        StreamEvent::ModelActual(ModelActualEvent::default()),
        StreamEvent::Error(ErrorEvent::default()),
        StreamEvent::Done,
        StreamEvent::Comment(CommentEvent::default()),
        StreamEvent::AgentPrep(AgentPrepEvent::default()),
        StreamEvent::AgentStep(AgentStepEvent::default()),
        StreamEvent::AgentTerminal(AgentTerminalEvent::default()),
        StreamEvent::ToolStart(ToolStartEvent::default()),
        StreamEvent::ToolProgress(ToolProgressEvent::default()),
        StreamEvent::ToolOutput(ToolOutputEvent::default()),
        StreamEvent::WebSources(WebSourcesEvent::default()),
        StreamEvent::AskUser(AskUserEvent::default()),
        StreamEvent::PlanUpdate(PlanUpdateEvent::default()),
        StreamEvent::DocStreamOpen(DocStreamOpenEvent::default()),
        StreamEvent::DocStreamDelta(DocStreamDeltaEvent::default()),
        StreamEvent::DocUpdate(DocUpdateEvent::default()),
        StreamEvent::DocSuggestions(DocSuggestionsEvent::default()),
        StreamEvent::UiControl(UiControlEvent::default()),
        StreamEvent::Compacted(CompactedEvent::default()),
        StreamEvent::ContextTrimmed(ContextTrimmedEvent {
            data: ContextTrimmedData::default(),
            ..Default::default()
        }),
        StreamEvent::Metrics(MetricsEvent::default()),
        StreamEvent::BudgetExceeded(BudgetExceededEvent::default()),
        StreamEvent::RoundsExhausted(RoundsExhaustedEvent::default()),
        StreamEvent::LoopBreakerTriggered(LoopBreakerTriggeredEvent::default()),
        StreamEvent::IntentNudgeExhausted(IntentNudgeExhaustedEvent::default()),
        StreamEvent::GeneratedImage(GeneratedImageEvent::default()),
        StreamEvent::Fallback(FallbackEvent {
            failures: vec![FallbackFailure::default()],
            ..Default::default()
        }),
        StreamEvent::WorkspaceRejected(WorkspaceRejectedEvent {
            data: WorkspaceRejectedData::default(),
            ..Default::default()
        }),
        StreamEvent::Attachments(AttachmentsEvent::default()),
        StreamEvent::RagSources(RagSourcesEvent::default()),
        StreamEvent::MemoriesUsed(MemoriesUsedEvent::default()),
        StreamEvent::ModelInfo(ModelInfoEvent::default()),
        StreamEvent::ResearchProgress(ResearchProgressEvent::default()),
        StreamEvent::ResearchSources(ResearchSourcesEvent::default()),
        StreamEvent::ResearchFindings(ResearchFindingsEvent::default()),
        StreamEvent::ResearchDone(ResearchDoneEvent {
            data: ResearchDoneData::default(),
            ..Default::default()
        }),
        StreamEvent::MessageSaved(MessageSavedEvent::default()),
        StreamEvent::ChatTerminal(ChatTerminalEvent::default()),
        StreamEvent::ToolApprovalResolved(ToolApprovalResolvedEvent::default()),
        StreamEvent::TeacherTakeover(TeacherTakeoverEvent::default()),
        StreamEvent::EscalationFailed(EscalationFailedEvent::default()),
        StreamEvent::SkillSaveFailed(SkillSaveFailedEvent::default()),
    ]
}

#[test]
fn every_variant_is_reachable_and_carries_its_own_discriminator() {
    let mut seen: Vec<&str> = every_event()
        .iter()
        .filter_map(StreamEvent::event_type)
        .collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), EVENT_TYPES.len(), "duplicate discriminator");
    assert_eq!(seen, EVENT_TYPES.to_vec());
}

#[test]
fn the_events_without_a_discriminator_are_the_ones_the_python_omits_one_for() {
    let events = every_event();
    let undiscriminated: Vec<&StreamEvent> = events
        .iter()
        .filter(|event| event.event_type().is_none())
        .collect();
    assert_eq!(undiscriminated.len(), 4);
    let names: Vec<&str> = undiscriminated
        .iter()
        .filter_map(|event| match event {
            StreamEvent::Delta(_) => Some("delta"),
            StreamEvent::Error(_) => Some("event: error"),
            StreamEvent::Done => Some("[DONE]"),
            StreamEvent::Comment(_) => Some("comment"),
            _ => None,
        })
        .collect();
    assert_eq!(names, ["delta", "event: error", "[DONE]", "comment"]);
}

#[test]
fn every_frame_ends_with_a_blank_line() {
    for event in every_event() {
        let frame = event.to_sse();
        assert!(
            frame.ends_with("\n\n"),
            "frame does not end with a blank line: {frame:?}"
        );
    }
}

#[test]
fn every_discriminated_event_puts_its_type_key_first() {
    for event in every_event() {
        if event.event_type().is_none() {
            continue;
        }
        let json = event.to_json();
        assert!(
            json.starts_with("{\"type\": \""),
            "the type key is not first: {json}"
        );
    }
}

#[test]
fn a_json_object_keeps_its_insertion_order() {
    let mut object = JsonObject::new();
    object.insert("b", jv(1));
    object.insert("a", jv(2));
    object.insert("c", jv(3));
    assert_eq!(object.len(), 3);
    assert!(object.contains_key("a"));
    assert_eq!(
        object.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        ["b", "a", "c"]
    );
    assert_eq!(object.get("a"), Some(&JsonValue::Int(2)));
}

#[test]
fn replacing_a_key_keeps_its_position() {
    let mut object = JsonObject::new();
    object.insert("b", jv(1));
    object.insert("a", jv(2));
    object.insert("b", jv(3));
    assert_eq!(
        object.iter().map(|(key, _)| key).collect::<Vec<_>>(),
        ["b", "a"]
    );
    assert_eq!(object.get("b"), Some(&JsonValue::Int(3)));
}

#[test]
fn a_json_value_exposes_its_payload() {
    assert_eq!(JsonValue::Null.as_str(), None);
    assert_eq!(JsonValue::Str("x".to_owned()).as_str(), Some("x"));
    assert_eq!(JsonValue::Int(7).as_i64(), Some(7));
    assert_eq!(JsonValue::Float(0.5).as_f64(), Some(0.5));
    assert_eq!(JsonValue::Bool(true).as_bool(), Some(true));
    assert_eq!(
        JsonValue::Array(vec![jv(1)])
            .as_array()
            .map(<[JsonValue]>::len),
        Some(1)
    );
    assert_eq!(
        JsonValue::Object(object(&[("k", jv(1))]))
            .as_object()
            .map(JsonObject::len),
        Some(1)
    );
}
