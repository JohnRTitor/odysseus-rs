//! Assistant transcript reconstruction from saved message metadata.
//!
//! Ported from `static/js/chatRenderer.js:2575` ("Agent multi-bubble
//! reconstruction from saved metadata"). An agent turn is not one message: it
//! is a sequence of round texts interleaved with tool calls, each possibly on a
//! different model or endpoint after a fallback. The final saved row carries the
//! pieces in metadata; the DOM renderer rebuilds one bubble per round.
//!
//! This module holds the **pure reconstruction** — which rounds exist, what each
//! says, and which model/endpoint each round used. Building DOM is the caller's
//! job and needs no business logic here.

use {serde_json::Value, std::collections::BTreeMap};

/// One tool execution recorded in a turn's metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolEvent {
    /// The round that made the call. Defaults to 1 in the JS when absent.
    pub round: u64,
    /// The tool name.
    pub tool: String,
}

/// One assistant bubble to render.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssistantBubble {
    /// 1-based round number.
    pub round: u64,
    /// Text written in this round, trimmed.
    pub text: String,
    /// Model that produced this round, after fallback.
    pub model: String,
    /// Endpoint id after fallback, when known.
    pub endpoint_id: String,
    /// Endpoint label after fallback, when known.
    pub endpoint_label: String,
    /// Tool calls made in this round.
    pub tools: Vec<ToolEvent>,
    /// A continuation bubble is rendered differently from the first.
    pub is_continuation: bool,
}

/// Reads a string array from metadata, defaulting to empty.
fn strings(value: Option<&Value>, key: &str) -> Vec<String> {
    value
        .and_then(|v| v.get(key))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|v| v.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Reads tool events from metadata, grouping them by round.
fn tools_by_round(value: Option<&Value>) -> BTreeMap<u64, Vec<ToolEvent>> {
    let mut out: BTreeMap<u64, Vec<ToolEvent>> = BTreeMap::new();
    let Some(events) = value
        .and_then(|v| v.get("tool_events"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for event in events {
        let round = event.get("round").and_then(Value::as_u64).unwrap_or(1);
        let tool = event
            .get("tool")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        out.entry(round)
            .or_default()
            .push(ToolEvent { round, tool });
    }
    out
}

/// Rebuilds the assistant bubbles for one saved message.
///
/// `content` is the final row's text; `metadata` is the row's JSON metadata
/// (may be null). The pair fallbacks mirror `replyModelPair` in the JS: a
/// round's own model/endpoint wins, then the actual values from the final row,
/// then the requested ones.
#[must_use]
pub fn reconstruct_assistant(content: &str, metadata: Option<&Value>) -> Vec<AssistantBubble> {
    let by_round = tools_by_round(metadata);
    let round_texts = strings(metadata, "round_texts");
    let round_models = strings(metadata, "round_models");
    let round_endpoint_ids = strings(metadata, "round_endpoint_ids");
    let round_endpoint_labels = strings(metadata, "round_endpoint_labels");

    let has_tools = by_round.values().any(|events| !events.is_empty());
    if !has_tools && round_texts.len() <= 1 {
        // The common case: a plain assistant message with no agent rounds.
        return vec![AssistantBubble {
            round: 1,
            text: content.to_owned(),
            model: String::new(),
            endpoint_id: String::new(),
            endpoint_label: String::new(),
            tools: Vec::new(),
            is_continuation: false,
        }];
    }

    let actual_model = metadata
        .and_then(|v| v.get("actual_model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let requested_model = metadata
        .and_then(|v| v.get("requested_model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let actual_endpoint_id = metadata
        .and_then(|v| v.get("actual_endpoint_id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let actual_endpoint_label = metadata
        .and_then(|v| v.get("actual_endpoint_label"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // The JS uses round 0 only when a tool event explicitly carries round 0.
    let first_round = u64::from(!by_round.contains_key(&0));
    let max_round = by_round
        .keys()
        .copied()
        .max()
        .unwrap_or(0)
        .max(round_texts.len() as u64);

    let mut out = Vec::new();
    for round in first_round..=max_round {
        let Some(index) = usize::try_from(round).ok() else {
            continue;
        };
        let text = if index == 0 {
            String::new()
        } else {
            round_texts
                .get(index - 1)
                .map(|t| t.trim().to_owned())
                .unwrap_or_default()
        };
        // The JS indexes these arrays with `r = roundNum - 1`. Round 0 has no
        // entry and always falls back, matching `roundModels[-1]` being undefined.
        let meta_index = round.checked_sub(1).and_then(|r| usize::try_from(r).ok());
        let model = meta_index
            .and_then(|i| round_models.get(i))
            .filter(|s| !s.is_empty())
            .cloned()
            .unwrap_or_else(|| {
                if actual_model.is_empty() {
                    requested_model.clone()
                } else {
                    actual_model.clone()
                }
            });
        let endpoint_id = meta_index
            .and_then(|i| round_endpoint_ids.get(i))
            .cloned()
            .unwrap_or_else(|| actual_endpoint_id.clone());
        let endpoint_label = meta_index
            .and_then(|i| round_endpoint_labels.get(i))
            .cloned()
            .unwrap_or_else(|| actual_endpoint_label.clone());

        if text.is_empty() && by_round.get(&round).is_none_or(Vec::is_empty) {
            continue;
        }
        out.push(AssistantBubble {
            round,
            text,
            model,
            endpoint_id,
            endpoint_label,
            tools: by_round.get(&round).cloned().unwrap_or_default(),
            is_continuation: round > 1,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    #[test]
    fn a_plain_message_is_one_bubble() {
        let bubbles = reconstruct_assistant("hello", None);
        assert_eq!(bubbles.len(), 1);
        assert_eq!(bubbles[0].text, "hello");
        assert!(!bubbles[0].is_continuation);
    }

    #[test]
    fn tool_events_create_rounds_even_without_round_texts() {
        let meta = json!({"tool_events": [
            {"tool": "search_chats", "round": 1},
            {"tool": "bash", "round": 2}
        ]});
        let bubbles = reconstruct_assistant("final", Some(&meta));
        assert_eq!(bubbles.len(), 2);
        assert_eq!(bubbles[0].tools[0].tool, "search_chats");
        assert_eq!(bubbles[1].tools[0].tool, "bash");
        assert!(bubbles[1].is_continuation);
    }

    #[test]
    fn round_zero_is_used_only_when_a_tool_event_names_it() {
        let meta = json!({"tool_events": [{"tool": "preflight", "round": 0}]});
        let bubbles = reconstruct_assistant("", Some(&meta));
        assert_eq!(bubbles[0].round, 0);
        assert!(!bubbles[0].is_continuation);
    }

    #[test]
    fn each_round_uses_its_own_model_with_fallback() {
        let meta = json!({
            "round_texts": ["first", "second"],
            "round_models": ["gpt-5", ""],
            "actual_model": "qwen3",
            "requested_model": "gpt-5"
        });
        let bubbles = reconstruct_assistant("second", Some(&meta));
        assert_eq!(bubbles[0].model, "gpt-5");
        assert_eq!(bubbles[1].model, "qwen3");
    }

    #[test]
    fn endpoint_metadata_falls_back_to_the_actual_values() {
        let meta = json!({
            "tool_events": [{"tool": "bash", "round": 1}],
            "actual_endpoint_id": "ep-1",
            "actual_endpoint_label": "Local"
        });
        let bubbles = reconstruct_assistant("", Some(&meta));
        assert_eq!(bubbles[0].endpoint_id, "ep-1");
        assert_eq!(bubbles[0].endpoint_label, "Local");
    }

    #[test]
    fn a_round_zero_bubble_has_no_text() {
        let meta = json!({
            "tool_events": [{"tool": "preflight", "round": 0}],
            "round_texts": ["answer"]
        });
        let bubbles = reconstruct_assistant("answer", Some(&meta));
        assert_eq!(bubbles[0].text, "");
        assert_eq!(bubbles[1].text, "answer");
    }
}
