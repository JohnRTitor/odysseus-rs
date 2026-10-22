//! The message sanitiser, and the system-message consolidation.
//!
//! Ports `_sanitize_llm_messages` (`src/llm_core.py:1673`) and the
//! system-message hoisting every call site performs right after it
//! (`src/llm_core.py:1987`, `2281`, `2598`).
//!
//! # Why a sanitiser exists
//!
//! Odysseus carries one conversation shape — the OpenAI one — and every
//! provider adapter translates it. The translation is where the provider
//! contract breaks, and three rules account for most of it:
//!
//! * **An orphan `tool` message cannot be sent.** A `role: "tool"` message
//!   answers a specific assistant `tool_calls` entry. When trimming,
//!   compaction or a retry drops that assistant message, the tool result is
//!   left dangling, and `DeepSeek` answers HTTP 400: a `tool` message must be
//!   a response to a preceding message with `tool_calls`.
//! * **An unanswered `tool_calls` is not a conversation.** Some providers
//!   reject an assistant message that announced a tool call nobody answered.
//! * **Strict providers want alternating roles.** Two consecutive `user`
//!   messages have to become one.
//!
//! The rules are deliberately narrow. A message that merely *looks* like a
//! tool message — a `user` message that happens to carry a `tool_call_id`, or
//! a message whose text talks about tools — is not one, and dropping it would
//! lose the user's own words.
//!
//! # The consolidation
//!
//! Every call site folds the conversation's system messages into a single
//! message at index 0, joined with a blank line. Some models (Qwen3.5 among
//! them) reject a system message that is not first, and the Python's own
//! comment says so: *"Consolidate multiple system messages into one at the
//! start."* The order of the merged text is the order the system messages
//! appeared in the conversation.
//!
//! # Deliberate differences from the Python
//!
//! * **A system message whose content is not text is flattened, not fatal.**
//!   The Python's `"\n\n".join(sys_parts)` raises `TypeError` when a system
//!   message carries multimodal content; here the blocks are flattened to
//!   their text so the request still goes out.
//! * **A message whose content is not text is judged by its emptiness.** The
//!   Python's `(content or "").strip()` raises `AttributeError` on a list;
//!   here a non-empty list counts as content.

use serde_json::{Map, Value, json};

use crate::payloads::{is_falsy, python_str};

/// The keys a message may carry on its way to a provider.
///
/// Ports the `allowed` set of `_sanitize_llm_messages` (`src/llm_core.py:1684`).
///
/// Everything else — Odysseus's own bookkeeping, a provider's opaque
/// `extra_content`, a caller's private fields — is dropped before the
/// conversation leaves the process.
const ALLOWED_KEYS: &[&str] = &[
    "role",
    "content",
    "name",
    "tool_call_id",
    "tool_calls",
    "function_call",
    "reasoning_content",
];

/// The prefix that marks a block of untrusted source data.
///
/// Ports the first half of `_is_untrusted_context_content`
/// (`src/llm_core.py:1654`).
const UNTRUSTED_PREFIX: &str = "UNTRUSTED SOURCE DATA\n";

/// The marker that marks a block of untrusted source data.
///
/// Ports the second half of `_is_untrusted_context_content`
/// (`src/llm_core.py:1654`).
const UNTRUSTED_MARKER: &str = "<<<UNTRUSTED_SOURCE_DATA>>>";

/// The assistant turn inserted between untrusted context and the user's words.
///
/// Ports `_REFERENCE_CONTEXT_BOUNDARY` (`src/llm_core.py:1670`).
///
/// It keeps the guard text and the actual request in separate turns, so the
/// untrusted block cannot be read as part of the question.
const REFERENCE_CONTEXT_BOUNDARY: &str = "Reference context received.";

/// Strips Odysseus-only metadata, and repairs the conversation's tool calls.
///
/// Ports `_sanitize_llm_messages` (`src/llm_core.py:1673`).
///
/// The three rules, in the order the Python applies them:
///
/// 1. **Drop the fields no provider accepts.** A message keeps only the keys
///    in [`ALLOWED_KEYS`], and a `null` value is dropped with them — except
///    that a tool-calls-only assistant message gets an explicit
///    `content: null` back, because that is the spec-correct shape and
///    Gemini's and Ollama's OpenAI-compatible endpoints reject an empty
///    string there.
/// 2. **Repair the tool-call adjacency.** An orphan `tool` message is dropped;
///    an assistant `tool_calls` whose calls were never answered is dropped
///    (or reduced to its prose); a `tool` message that answers no announced
///    call, or answers one twice, is dropped.
/// 3. **Merge consecutive `user` messages**, keeping multimodal content
///    blocks intact rather than stringifying them.
#[must_use]
pub fn sanitize_llm_messages(messages: &[Value]) -> Vec<Value> {
    let cleaned = clean_messages(messages);
    let repaired = repair_tool_adjacency(&cleaned);
    merge_consecutive_user_messages(repaired)
}

/// Folds every system message into one at index 0.
///
/// Ports the consolidation that `llm_call` (`src/llm_core.py:1987`),
/// `llm_call_async` (`src/llm_core.py:2281`) and `_stream_llm_inner`
/// (`src/llm_core.py:2598`) each perform.
///
/// The system texts are joined with a blank line, in the order they appeared
/// in the conversation. A conversation with no system message is returned
/// unchanged.
#[must_use]
pub fn consolidate_system_messages(messages: Vec<Value>) -> Vec<Value> {
    let mut system_parts: Vec<String> = Vec::new();
    let mut conversation: Vec<Value> = Vec::new();

    for message in messages {
        if message.get("role").and_then(Value::as_str) == Some("system") {
            system_parts.push(system_text(message.get("content")));
        } else {
            conversation.push(message);
        }
    }

    if system_parts.is_empty() {
        return conversation;
    }

    let mut consolidated = Vec::with_capacity(conversation.len() + 1);
    consolidated.push(json!({
        "role": "system",
        "content": system_parts.join("\n\n"),
    }));
    consolidated.extend(conversation);
    consolidated
}

/// Keeps the fields a provider accepts, and the messages a provider accepts.
///
/// Ports the first loop of `_sanitize_llm_messages` (`src/llm_core.py:1686`).
fn clean_messages(messages: &[Value]) -> Vec<Value> {
    let mut cleaned = Vec::new();

    for message in messages {
        let Value::Object(fields) = message else {
            continue;
        };

        let mut item = Map::new();
        for (key, value) in fields {
            if ALLOWED_KEYS.contains(&key.as_str()) && !value.is_null() {
                item.insert(key.clone(), value.clone());
            }
        }

        let Some(role) = item.get("role").filter(|role| !is_falsy(role)) else {
            continue;
        };

        match role.as_str() {
            Some("assistant") => {
                let has_tool_calls = item.get("tool_calls").is_some_and(|calls| !is_falsy(calls));
                // Re-add an explicit `content: null` for a tool-calls-only
                // assistant message: the provider gets the spec-correct
                // `content: null`, not an omitted key.
                if !item.contains_key("content") && has_tool_calls {
                    item.insert("content".to_owned(), Value::Null);
                }
                if item.contains_key("content") || has_tool_calls {
                    cleaned.push(Value::Object(item));
                }
            }
            Some("tool") => {
                if item.contains_key("content") && item.contains_key("tool_call_id") {
                    cleaned.push(Value::Object(item));
                }
            }
            _ => {
                if item.contains_key("content") {
                    cleaned.push(Value::Object(item));
                }
            }
        }
    }

    cleaned
}

/// Repairs the tool-call adjacency of a cleaned conversation.
///
/// Ports the second loop of `_sanitize_llm_messages` (`src/llm_core.py:1714`).
fn repair_tool_adjacency(cleaned: &[Value]) -> Vec<Value> {
    let mut repaired: Vec<Value> = Vec::new();
    let mut index = 0usize;

    while index < cleaned.len() {
        let message = &cleaned[index];
        let role = message.get("role").and_then(Value::as_str);

        if role == Some("tool") {
            // An orphan tool result: no assistant `tool_calls` parent
            // immediately before it, so it cannot be sent.
            index += 1;
            continue;
        }

        let tool_calls = if role == Some("assistant") {
            message.get("tool_calls").filter(|calls| !is_falsy(calls))
        } else {
            None
        };

        let Some(tool_calls) = tool_calls else {
            repaired.push(message.clone());
            index += 1;
            continue;
        };

        let calls: Vec<&Value> = tool_calls
            .as_array()
            .map(|calls| calls.iter().collect())
            .unwrap_or_default();

        let expected: Vec<String> = calls
            .iter()
            .filter_map(|call| {
                let id = call.get("id")?;
                if is_falsy(id) {
                    return None;
                }
                Some(python_str(id))
            })
            .collect();

        let mut answered: Vec<String> = Vec::new();
        let mut tool_batch: Vec<Value> = Vec::new();
        let mut scan = index + 1;
        while scan < cleaned.len()
            && cleaned[scan].get("role").and_then(Value::as_str) == Some("tool")
        {
            let tool_call_id = tool_call_id_of(&cleaned[scan]);
            if expected.contains(&tool_call_id) && !answered.contains(&tool_call_id) {
                answered.push(tool_call_id);
                tool_batch.push(cleaned[scan].clone());
            }
            scan += 1;
        }

        if tool_batch.is_empty() {
            // Nothing answered the announced calls. Keep the prose, if there
            // is any; drop the announcement otherwise.
            let mut plain = message.clone();
            if let Some(fields) = plain.as_object_mut() {
                fields.remove("tool_calls");
            }
            if has_prose(plain.get("content")) {
                repaired.push(plain);
            }
            index = scan;
            continue;
        }

        let pruned: Vec<Value> = calls
            .iter()
            .filter(|call| {
                call.get("id")
                    .is_some_and(|id| answered.contains(&python_str(id)))
            })
            .map(|call| (*call).clone())
            .collect();

        let mut fixed = message.clone();
        if let Some(fields) = fixed.as_object_mut() {
            fields.insert("tool_calls".to_owned(), Value::Array(pruned));
            if !fields.contains_key("content") {
                fields.insert("content".to_owned(), Value::Null);
            }
        }
        repaired.push(fixed);
        repaired.extend(tool_batch);
        index = scan;
    }

    repaired
}

/// Merges consecutive user messages into one.
///
/// Ports the third loop of `_sanitize_llm_messages` (`src/llm_core.py:1777`).
fn merge_consecutive_user_messages(repaired: Vec<Value>) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();

    for item in repaired {
        let Some(last) = merged.last() else {
            merged.push(item);
            continue;
        };

        let both_user = last.get("role").and_then(Value::as_str) == Some("user")
            && item.get("role").and_then(Value::as_str) == Some("user");
        if !both_user {
            merged.push(item);
            continue;
        }

        if is_untrusted_context_content(last.get("content")) {
            // The guard text and the user's question stay in separate turns.
            merged.push(json!({
                "role": "assistant",
                "content": REFERENCE_CONTEXT_BOUNDARY,
            }));
            merged.push(item);
            continue;
        }

        let mut last_copy = last.clone();
        let last_content = last_copy.get("content").cloned();
        let item_content = item.get("content").cloned();

        if last_content.as_ref().is_some_and(Value::is_array)
            || item_content.as_ref().is_some_and(Value::is_array)
        {
            // Preserve multimodal content blocks (an image part, say) by
            // concatenating the block lists. Stringifying a list turned an
            // image message into its repr and dropped the image.
            let mut blocks = content_blocks(last_content.as_ref());
            blocks.extend(content_blocks(item_content.as_ref()));
            if blocks.is_empty() {
                remove_content(&mut last_copy);
            } else {
                set_content(&mut last_copy, Value::Array(blocks));
            }
        } else {
            let merged_text = [
                content_to_text(last_content.as_ref()),
                content_to_text(item_content.as_ref()),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
            if merged_text.is_empty() {
                remove_content(&mut last_copy);
            } else {
                set_content(&mut last_copy, Value::String(merged_text));
            }
        }

        let last_index = merged.len() - 1;
        merged[last_index] = last_copy;
    }

    merged
}

/// Whether `content` is untrusted source data.
///
/// Ports `_is_untrusted_context_content` (`src/llm_core.py:1654`).
fn is_untrusted_context_content(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => {
            text.starts_with(UNTRUSTED_PREFIX) || text.contains(UNTRUSTED_MARKER)
        }
        Some(Value::Array(blocks)) => blocks.iter().any(|block| {
            block.get("type").and_then(Value::as_str) == Some("text")
                && is_untrusted_context_content(block.get("text"))
        }),
        _ => false,
    }
}

/// The content blocks of a message, for the multimodal merge.
///
/// Ports `_as_content_blocks` (`src/llm_core.py:1640`).
fn content_blocks(content: Option<&Value>) -> Vec<Value> {
    match content {
        Some(Value::Array(blocks)) => blocks.clone(),
        Some(value) if !is_falsy(value) => vec![json!({
            "type": "text",
            "text": python_str(value),
        })],
        _ => Vec::new(),
    }
}

/// The `tool_call_id` of a tool message, as the Python's `str()` would render it.
fn tool_call_id_of(message: &Value) -> String {
    match message.get("tool_call_id") {
        Some(value) if !is_falsy(value) => python_str(value),
        _ => String::new(),
    }
}

/// Whether a message's content counts as prose.
///
/// The Python asks `(content or "").strip()`: a string with only whitespace is
/// not prose. A list has no `strip()`, so this port judges it by its
/// emptiness instead.
fn has_prose(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
        _ => false,
    }
}

/// The text of a message's content, as the Python's `str()` would render it.
fn content_to_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => python_str(other),
    }
}

/// The text of a system message's content, for the consolidated system prompt.
fn system_text(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                block
                    .get("text")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        block
                            .get("content")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                    })
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => python_str(other),
    }
}

/// Replaces a message's content.
fn set_content(message: &mut Value, content: Value) {
    if let Some(fields) = message.as_object_mut() {
        fields.insert("content".to_owned(), content);
    }
}

/// Removes a message's content.
fn remove_content(message: &mut Value) {
    if let Some(fields) = message.as_object_mut() {
        fields.remove("content");
    }
}
