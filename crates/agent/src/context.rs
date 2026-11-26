//! Chat-context assembly: token budgeting, per-route trimming, preface framing
//! and the KV-cache-prefix rule (Python `routes/chat_helpers.py::build_chat_context`
//! and `src/agent_loop.py::_trim_route_request_messages`).
//!
//! Everything here is pure: callers own the clock, the endpoint resolver and the
//! session store. Two invariants are load-bearing and are pinned by the tests:
//!
//! * **Untrusted content never enters `system`.** Tool results, retrieved
//!   memories, web pages and transcripts are wrapped by
//!   [`crate::prompt_security::untrusted_context_message`] into `user`/`tool`
//!   messages. Only the caller-supplied static system prompt and the safety
//!   policy may occupy the `system` role.
//! * **Nothing turn-varying enters the system prefix.** Local backends
//!   (llama.cpp / LM Studio) key their KV cache on a byte-identical system
//!   prefix. The current date/time is therefore a standalone `user` message
//!   placed immediately before the latest user turn (Python issue #2927),
//!   never folded into a `system` message.

use serde_json::{Value, json};

/// The default `agent_input_token_budget` and its "auto" sentinel (Python
/// `DEFAULT_BUDGET`). A persisted value equal to this still reads as auto.
pub const AUTO_TOKEN_BUDGET: i64 = crate::budget::DEFAULT_BUDGET;
/// Ceiling on an *auto*-derived budget, so a 1M-context model is not sent a
/// pathological prompt every turn (Python `DEFAULT_HARD_MAX`). It never caps an
/// explicitly chosen budget.
pub const HARD_MAX_TOKENS: i64 = crate::budget::DEFAULT_HARD_MAX;
/// Maximum number of context messages retained in session history (Python
/// `MAX_CONTEXT_MESSAGES`). The oldest excess turns are dropped.
pub const MAX_CONTEXT_MESSAGES: usize = 90;
/// Fraction of a discovered context window used by the auto budget.
pub const DEFAULT_HEADROOM: f64 = crate::budget::DEFAULT_HEADROOM;

/// Whether a configured budget is a deliberate cap or the auto sentinel.
///
/// Python keys off the **value**, not settings presence: a materialized default
/// in `settings.json` must still read as auto.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetMode {
    /// Scale from the model's proven context window, capped at
    /// [`HARD_MAX_TOKENS`].
    Auto,
    /// Honour the configured value exactly (clamped to a known window only).
    Explicit,
}

/// Classify a configured budget. Non-positive values and the sentinel are auto.
#[must_use]
pub fn budget_mode(configured: i64) -> BudgetMode {
    if configured > 0 && configured != AUTO_TOKEN_BUDGET {
        BudgetMode::Explicit
    } else {
        BudgetMode::Auto
    }
}

/// Compute the effective soft input-token budget for one route.
///
/// This is the caller-side wrapper around the pure, gated computation in
/// [`crate::budget::compute_input_token_budget`]: the auto sentinel scales to
/// `85%` of the proven window and is capped at [`HARD_MAX_TOKENS`]; an explicit
/// budget is honoured and only clamped to a known window.
///
/// # Errors
///
/// Returns an error if the underlying computation fails (a non-finite
/// headroom reproduces Python's float-to-int failure). Callers pass no
/// headroom override here, so in practice this is always `Ok`.
pub fn effective_input_token_budget(
    configured: i64,
    context_length: i64,
    mode: BudgetMode,
    hard_max: i64,
) -> Result<i64, String> {
    let hard_max = if hard_max > 0 {
        hard_max
    } else {
        HARD_MAX_TOKENS
    };
    crate::budget::compute_input_token_budget(
        configured,
        context_length,
        mode == BudgetMode::Explicit,
        None,
        None,
        Some(hard_max),
    )
}

/// Cap a raw history to the last [`MAX_CONTEXT_MESSAGES`] messages.
///
/// Python applies this when appending to `session.history` (the cap is
/// configurable there, defaulting to 90); exposing it here keeps the exact cap
/// next to the budget and makes it testable without a session store.
#[must_use]
pub fn cap_context_messages(messages: &[Value]) -> Vec<Value> {
    let keep = messages.len().min(MAX_CONTEXT_MESSAGES);
    messages[messages.len() - keep..].to_vec()
}

/// Remove the internal `_protected` marker from every message.
///
/// The marker is only meaningful during trimming (protected messages are never
/// dropped). Python strips it before the request is serialized so route markers
/// stay internal; do this **after** trimming, or the protection is lost.
#[must_use]
pub fn strip_protected_markers(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let mut out = message.clone();
            if let Value::Object(map) = &mut out {
                map.remove("_protected");
            }
            out
        })
        .collect()
}

/// Shape one candidate route's request messages.
///
/// Caps the history to [`MAX_CONTEXT_MESSAGES`], computes the route's effective
/// budget, soft-trims with `crate::compaction::trim_for_context`, then strips
/// `_protected` markers. A non-positive configured budget skips trimming (as
/// Python does) but still caps and strips.
///
/// # Errors
///
/// Propagates a failure from [`effective_input_token_budget`].
pub fn trim_route_messages(
    messages: &[Value],
    configured_budget: i64,
    context_length: i64,
    reserve_tokens: i64,
    hard_max: i64,
) -> Result<Vec<Value>, String> {
    let capped = cap_context_messages(messages);
    if configured_budget <= 0 {
        return Ok(strip_protected_markers(&capped));
    }
    let budget = effective_input_token_budget(
        configured_budget,
        context_length,
        budget_mode(configured_budget),
        hard_max,
    )?;
    let trimmed = crate::compaction::trim_for_context(&capped, budget, reserve_tokens);
    Ok(strip_protected_markers(&trimmed))
}

/// Where a preface block came from.
///
/// Only the direct user turn is trusted instruction text. Every other variant
/// is data and must be framed as untrusted before it reaches the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSource {
    /// A native tool result (framed with the `tool` role).
    ToolResult,
    /// A retrieved saved memory.
    Memory,
    /// A fetched web page.
    WebPage,
    /// Pre-fetched search context (compare mode).
    SearchContext,
    /// A transcript (e.g. `YouTube`).
    Transcript,
    /// The active editor document.
    ActiveDocument,
    /// The active email reader.
    ActiveEmail,
}

impl ContextSource {
    /// The LLM role used for a framed block of this source.
    #[must_use]
    pub const fn role(self) -> &'static str {
        match self {
            Self::ToolResult => "tool",
            Self::Memory
            | Self::WebPage
            | Self::SearchContext
            | Self::Transcript
            | Self::ActiveDocument
            | Self::ActiveEmail => "user",
        }
    }
}

/// One untrusted block to fold into the preface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextBlock {
    /// Where the block came from; decides the message role.
    pub source: ContextSource,
    /// A human-readable source label (sanitised inside the guarded region).
    pub label: String,
    /// The source body (guard markers escaped).
    pub content: String,
    /// Optional provenance origin recorded in message metadata.
    pub provenance_origin: Option<String>,
}

impl ContextBlock {
    /// Build a block with no provenance origin.
    #[must_use]
    pub fn new(
        source: ContextSource,
        label: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            source,
            label: label.into(),
            content: content.into(),
            provenance_origin: None,
        }
    }
}

/// Frame one untrusted block into a `user`/`tool` message.
///
/// The wrapping and guard-marker escaping are delegated to the gated framing
/// helper; only the role is adjusted for native tool results. The result can
/// never carry the `system` role.
#[must_use]
pub fn frame_context_block(block: &ContextBlock) -> Value {
    let mut message = crate::prompt_security::untrusted_context_message(
        &block.label,
        &json!(block.content),
        block.provenance_origin.as_deref(),
        true,
    );
    message["role"] = json!(block.source.role());
    message
}

/// Assemble the context preface from static system text plus untrusted blocks.
///
/// Only `system_prompt` and `policy` (both caller-owned, static strings) may
/// occupy the `system` role; every block is framed as untrusted data after
/// them. Nothing derived from a block can land in a system message.
#[must_use]
pub fn build_context_preface(
    system_prompt: &str,
    policy: Option<&str>,
    blocks: &[ContextBlock],
) -> Vec<Value> {
    let mut preface = Vec::with_capacity(2 + blocks.len());
    if !system_prompt.is_empty() {
        preface.push(json!({ "role": "system", "content": system_prompt }));
    }
    if let Some(policy) = policy.filter(|policy| !policy.is_empty()) {
        preface.push(json!({ "role": "system", "content": policy }));
    }
    preface.extend(blocks.iter().map(frame_context_block));
    preface
}

/// A turn-varying date/time context line.
///
/// Carried as an explicit input so assembly needs neither a clock nor a network
/// and tests stay deterministic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeContext {
    /// The full text of the context message (e.g. `Today is ... UTC`).
    pub text: String,
}

/// The system messages joined the way `llm_core` consolidates them on the wire.
///
/// This is the byte sequence local backends key their KV-cache prefix on.
#[must_use]
pub fn consolidated_system_text(messages: &[Value]) -> String {
    messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        .filter_map(|message| message.get("content").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Append history to a preface and place the date/time context as a `user`
/// message immediately before the latest user turn.
///
/// This mirrors `build_chat_context`: the timestamp lives in `user` role at the
/// tail so the system prefix stays byte-identical turn over turn. `None` means
/// no time context (the agent path suppresses it).
#[must_use]
pub fn assemble_messages(
    preface: &[Value],
    history: &[Value],
    time_context: Option<&TimeContext>,
) -> Vec<Value> {
    let mut messages = Vec::with_capacity(preface.len() + history.len() + 1);
    messages.extend_from_slice(preface);
    messages.extend_from_slice(history);

    if let Some(time) = time_context {
        let message = json!({ "role": "user", "content": time.text });
        if messages
            .last()
            .and_then(|last| last.get("role").and_then(Value::as_str))
            == Some("user")
        {
            let at = messages.len() - 1;
            messages.insert(at, message);
        } else {
            messages.push(message);
        }
    }
    messages
}
