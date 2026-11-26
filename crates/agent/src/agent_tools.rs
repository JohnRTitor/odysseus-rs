//! Pure agent tool-routing, stream-normalisation and verifier decisions.
//!
//! Ported from `src/agent_loop.py`, `src/action_intents.py` and
//! `src/interactive_gate.py`. Every function here is a decision: it reads only
//! its arguments, never a clock, a singleton, the network, or a model. The
//! application supplies observed facts (endpoint capability, current time,
//! tool events) and applies the result.
//!
//! The chat→agent classifier needs the Python pattern vocabulary, but this
//! crate deliberately has no `regex` dependency. [`Pattern`] is a small
//! backtracking matcher for the subset of regular expressions the Python
//! classifier actually uses; patterns are transcribed verbatim from
//! `action_intents.py` and compiled once.

use std::{collections::BTreeSet, fmt::Write as _, sync::LazyLock};

use serde_json::{Map, Value, json};

// ---------------------------------------------------------------------------
// Message shapes shared by the routing and metrics decisions
// ---------------------------------------------------------------------------

/// Content of one chat message, matching Python's string / block-list shapes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageContent {
    /// A single text payload.
    Text(String),
    /// Ordered text blocks (multimodal content); only text blocks count.
    Blocks(Vec<String>),
    /// Python `None` or a non-text payload.
    Opaque,
}

impl MessageContent {
    /// All text visible to a prompt-building decision.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Blocks(blocks) => blocks.join(" "),
            Self::Opaque => String::new(),
        }
    }
}

/// Role of a chat message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The user's turn.
    User,
    /// An assistant turn.
    Assistant,
    /// A system instruction.
    System,
    /// A tool result or another non-user role.
    Other,
}

/// The minimum message shape the pure decisions need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Message role.
    pub role: Role,
    /// Message content.
    pub content: MessageContent,
    /// Fenced tool calls attached to an assistant turn, if any.
    pub tool_calls: Vec<(String, String)>,
}

impl ChatMessage {
    /// A plain user turn.
    #[must_use]
    pub fn user(text: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: MessageContent::Text(text.into()),
            tool_calls: Vec::new(),
        }
    }
}

/// Most recent user message text (`_extract_last_user_message`).
#[must_use]
pub fn last_user_text(messages: &[ChatMessage]) -> &str {
    messages
        .iter()
        .rev()
        .find(|message| message.role == Role::User)
        .map_or("", |message| match &message.content {
            MessageContent::Text(text) => text.as_str(),
            MessageContent::Blocks(blocks) => {
                // The join is owned in `MessageContent::text`; a borrowed view
                // is enough for the common single-block case used by routing.
                blocks.first().map_or("", String::as_str)
            }
            MessageContent::Opaque => "",
        })
}

/// Count of real user turns (`_user_turn_count`).
#[must_use]
pub fn user_turn_count(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .filter(|message| message.role == Role::User)
        .count()
}

/// Insert a context message immediately before the latest user turn
/// (`_insert_before_latest_user`); append when there is none.
#[must_use]
pub fn insert_before_latest_user(
    messages: &[ChatMessage],
    context: ChatMessage,
) -> Vec<ChatMessage> {
    let mut out = messages.to_vec();
    if let Some(index) = out.iter().rposition(|message| message.role == Role::User) {
        out.insert(index, context);
    } else {
        out.push(context);
    }
    out
}

/// Python's `int(len(text) * 0.3)` estimate, kept in one place.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Python estimates int(len(chars) * 0.3); token counts are far below f64 precision"
)]
fn token_estimate(chars: usize) -> usize {
    (chars as f64 * 0.3) as usize
}

/// Rough token estimate from `src/model_context.py:483`.
///
/// Adds four tokens per message, counts text at 0.3 tokens/character, and
/// charges tool-call names and arguments separately: a tool-only assistant
/// turn has `content=None` and carries its real payload in `tool_calls`.
#[must_use]
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .map(|message| {
            4 + match &message.content {
                MessageContent::Text(text) => token_estimate(text.len()),
                MessageContent::Blocks(blocks) => blocks
                    .iter()
                    .filter(|block| !block.is_empty())
                    .map(|block| token_estimate(block.len()))
                    .sum(),
                MessageContent::Opaque => 0,
            } + message
                .tool_calls
                .iter()
                .map(|(name, args)| 4 + token_estimate(name.len() + args.len()))
                .sum::<usize>()
        })
        .sum()
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

// ---------------------------------------------------------------------------
// T4355 — tool transport mode and per-route schema filtering
// ---------------------------------------------------------------------------

/// Hosts whose endpoints natively support OpenAI-style function calling.
pub const API_HOSTS: &[&str] = &[
    "api.openai.com",
    "api.anthropic.com",
    "openrouter.ai",
    "api.groq.com",
    "api.mistral.ai",
    "api.cohere.com",
    "api.deepseek.com",
    "deepseek.com",
    "api.together.xyz",
    "api.fireworks.ai",
    "api.perplexity.ai",
    "api.x.ai",
    "ollama.com",
    "api.venice.ai",
    "api.kimi.com",
    "api.githubcopilot.com",
];

/// Model-name substrings that imply native tool support.
pub const MODEL_SUPPORTS_TOOLS: &[&str] = &[
    "gpt-4",
    "gpt-5",
    "gpt-o",
    "claude",
    "gemini",
    "gemma",
    "qwen3",
    "qwen2.5",
    "mixtral",
    "mistral",
    "llama-3.1",
    "llama-3.2",
    "llama-3.3",
    "llama-4",
    "llama3.1",
    "llama3.2",
    "llama3.3",
    "llama4",
    "minimax",
    "kimi",
    "yi-",
    "phi-3",
    "phi-4",
    "command-r",
    "glm-4",
    "internlm",
    "hermes",
    "deepseek-v",
    "deepseek-chat",
];

/// Model-name substrings that force the fenced-block transport.
pub const MODEL_NO_TOOLS: &[&str] = &["deepseek-r1", "gpt-oss"];

/// Management tool names force-included when the request needs admin tools.
pub const ADMIN_SCHEMA_NAMES: &[&str] = &[
    "manage_session",
    "manage_skills",
    "manage_tasks",
    "manage_endpoints",
    "manage_mcp",
    "manage_webhooks",
    "manage_tokens",
    "create_session",
    "list_sessions",
    "send_to_session",
    "pipeline",
    "ask_teacher",
    "list_models",
    "search_chats",
];

/// `_ADMIN_TOOLS` in `agent_loop.py` — the RAG-mode admin clamp.
pub const RAG_ADMIN_TOOLS: &[&str] = &[
    "manage_session",
    "manage_skills",
    "manage_tasks",
    "manage_endpoints",
    "manage_mcp",
    "manage_webhooks",
    "manage_tokens",
    "manage_documents",
    "manage_settings",
    "create_session",
    "list_sessions",
    "send_to_session",
    "pipeline",
    "ask_teacher",
    "list_models",
];

/// Words in the last user turn that pull management schemas into the prompt.
pub const ADMIN_KEYWORDS: &[&str] = &[
    "session",
    "sessions",
    "chat",
    "chats",
    "conversation",
    "conversations",
    "delete",
    "fork",
    "truncate",
    "archive",
    "rename",
    "endpoint",
    "endpoints",
    "api key",
    "webhook",
    "webhooks",
    "token",
    "tokens",
    "mcp",
    "server",
    "skill",
    "skills",
    "task",
    "tasks",
    "schedule",
    "cron",
    "setting",
    "settings",
    "preference",
    "configure",
    "config",
    "setup",
    "manage",
    "admin",
    "pipeline",
    "second opinion",
    "list models",
    "switch model",
    "change model",
    "theme",
    "create theme",
    "document",
    "documents",
    "doc",
    "docs",
    "library",
    "tidy",
    "note",
    "notes",
    "todo",
    "todos",
    "reminder",
    "reminders",
];

/// `_MCP_KEYWORDS` from `agent_loop.py`.
pub const MCP_KEYWORDS: &[&str] = &[
    "mcp",
    "browse",
    "browser",
    "website",
    "calendar",
    "event",
    "email",
    "gmail",
    "screenshot",
    "navigate",
    "click",
    "miniflux",
    "rss",
    "feed",
];

/// Detected admin intent from the most recent user turn.
#[must_use]
pub fn detect_admin_intent(messages: &[ChatMessage]) -> bool {
    let last = last_user_text(messages).to_lowercase();
    ADMIN_KEYWORDS.iter().any(|keyword| last.contains(keyword))
}

/// Detected MCP-domain intent from the most recent user turn.
#[must_use]
pub fn detect_mcp_keyword(text: &str) -> bool {
    let lowered = text.to_lowercase();
    MCP_KEYWORDS.iter().any(|keyword| lowered.contains(keyword))
}

/// Minimal URL view used by the Ollama / API-host probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UrlView<'a> {
    host: &'a str,
    port: Option<u16>,
    path: &'a str,
}

/// Parse `scheme://host[:port]/path` without a URL crate.
fn url_view(url: &str) -> Option<UrlView<'_>> {
    let start = url.find("://").map_or(0, |index| index + 3);
    let rest = &url[start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let authority = authority.rsplit('@').next()?;
    let path_raw = &rest[authority_end..];
    let path_end = path_raw.find(['?', '#']).unwrap_or(path_raw.len());
    let path = &path_raw[..path_end];
    let (host, port) = if let Some(bracket) = authority.find(']') {
        let host = &authority[1..bracket];
        let port = authority
            .get(bracket + 2..)
            .and_then(|tail| tail.parse::<u16>().ok());
        (host, port)
    } else if let Some(colon) = authority.rfind(':') {
        let host = &authority[..colon];
        let port = authority[colon + 1..].parse::<u16>().ok();
        if port.is_none() {
            (authority, None)
        } else {
            (host, port)
        }
    } else {
        (authority, None)
    };
    if host.is_empty() {
        return None;
    }
    Some(UrlView { host, port, path })
}

/// True for native Ollama API URLs, including Ollama Cloud
/// (`src/llm_core.py:561`).
#[must_use]
pub fn is_ollama_native_url(url: &str) -> bool {
    let Some(view) = url_view(url) else {
        return false;
    };
    let host = view.host.to_lowercase();
    if host == "ollama.com" || host.ends_with(".ollama.com") {
        return true;
    }
    let path = view.path.trim_end_matches('/');
    if path.starts_with("/v1") {
        return false;
    }
    let local = matches!(host.as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
        || view.port == Some(11434);
    local && (path.is_empty() || path == "/api" || path.starts_with("/api/"))
}

/// True for a local Ollama OpenAI-compatible `/v1` surface.
#[must_use]
pub fn is_ollama_openai_compat_url(url: &str) -> bool {
    let Some(view) = url_view(url) else {
        return false;
    };
    let path = view.path.trim_end_matches('/');
    if !(path == "/v1" || path.starts_with("/v1/")) {
        return false;
    }
    view.port == Some(11434)
}

/// True for a local OpenAI-compatible `/v1` surface (`_is_local_openai_compat_url`).
#[must_use]
pub fn is_local_openai_compat_url(url: &str) -> bool {
    let Some(view) = url_view(url) else {
        return false;
    };
    let path = view.path.trim_end_matches('/');
    if !(path == "/v1" || path.starts_with("/v1/")) {
        return false;
    }
    let host = view.host.to_lowercase();
    if matches!(
        host.as_str(),
        "localhost" | "127.0.0.1" | "0.0.0.0" | "host.docker.internal"
    ) {
        return true;
    }
    if host.starts_with("192.168.") || host.starts_with("10.") {
        return true;
    }
    if let Some(second) = host
        .strip_prefix("172.")
        .and_then(|tail| tail.split('.').next())
    {
        return second
            .parse::<u8>()
            .is_ok_and(|value| (16..=31).contains(&value));
    }
    false
}

/// Mutable endpoint capability supplied by the caller; the Python DB lookup
/// is IO and therefore lives outside this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointRouteInput<'a> {
    /// Runtime chat URL.
    pub url: &'a str,
    /// Model name.
    pub model: &'a str,
    /// `ModelEndpoint.supports_tools`, when the route resolved to one.
    pub supports_tools: Option<bool>,
}

/// Outcome of `_agent_route_tool_mode`: `(is_api_model, is_ollama_native,
/// ollama_openai_compat)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolModeRoute {
    /// Use native `tool_calls` instead of fenced tool blocks.
    pub is_api_model: bool,
    /// The endpoint is native Ollama.
    pub is_ollama_native: bool,
    /// The endpoint is Ollama's OpenAI-compatible surface.
    pub ollama_openai_compat: bool,
}

/// Resolve tool transport for the active model route (`agent_loop.py:985`).
///
/// Explicit endpoint capability wins; then hard no-tool models and Ollama
/// routes force fenced blocks; otherwise host/model hints decide.
#[must_use]
pub fn agent_route_tool_mode(input: EndpointRouteInput<'_>) -> ToolModeRoute {
    let model_lc = input.model.to_lowercase();
    let is_ollama_native = is_ollama_native_url(input.url);
    let ollama_openai_compat = is_ollama_openai_compat_url(input.url);
    let model_no_tools = MODEL_NO_TOOLS.iter().any(|kw| model_lc.contains(kw));
    let is_api_model = match input.supports_tools {
        Some(true) => true,
        Some(false) | None if model_no_tools || is_ollama_native || ollama_openai_compat => false,
        Some(false) => false,
        None => {
            let host_hit = API_HOSTS.iter().any(|host| input.url.contains(host));
            host_hit || MODEL_SUPPORTS_TOOLS.iter().any(|kw| model_lc.contains(kw))
        }
    };
    ToolModeRoute {
        is_api_model,
        is_ollama_native,
        ollama_openai_compat,
    }
}

/// True when the model is one of the stripped Odysseus Qwen `LoRAs`.
#[must_use]
pub fn is_odysseus_qwen_model(model: &str) -> bool {
    model.to_lowercase().starts_with("odysseus-qwen3")
}

/// Foreground tool events available to finetune routing.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these five flags mirror the Python route tuple one-for-one"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinetuneRouteInput<'a> {
    /// Candidate model name.
    pub model: &'a str,
    /// Intent domains detected for this turn.
    pub domains: &'a BTreeSet<&'a str>,
    /// Whether an active document is relevant to this turn.
    pub active_document_relevant: bool,
    /// Whether the prompt carries a specific open document.
    pub prompt_active_document: bool,
    /// Tools contributed by a matched skill: they disable the clamps.
    pub runtime_skill_tools: bool,
    /// Guide-only turns bypass the finetune clamps.
    pub guide_only: bool,
    /// Recent notes/calendar tool context is available for follow-ups.
    pub recent_notes_context: bool,
    /// Text of the latest user turn (supplied by the caller).
    pub last_user: &'a str,
}

/// The five values returned by `_route_finetune_modes`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "these five flags mirror the Python `_route_finetune_modes` tuple"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinetuneModes {
    /// Odysseus Qwen `LoRA` route.
    pub is_ody: bool,
    /// Document-writing clamp.
    pub doc_mode: bool,
    /// Notes/calendar/tasks clamp.
    pub notes_mode: bool,
    /// Stream a created document into the editor after success.
    pub doc_stream_create: bool,
    /// General no-tool clamp.
    pub general_no_tool_mode: bool,
}

/// Word-boundary substring test for the notes-turn heuristics.
fn contains_word(text: &str, word: &str) -> bool {
    let mut offset = 0;
    while let Some(index) = text[offset..].find(word) {
        let start = offset + index;
        let end = start + word.len();
        let before = text[..start].chars().next_back();
        let after = text[end..].chars().next();
        if before.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
            && after.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            return true;
        }
        offset = end;
    }
    false
}

/// `_looks_like_notes_turn` from `agent_loop.py:1849`.
#[must_use]
pub fn looks_like_notes_turn(text: &str) -> bool {
    let q = text.to_lowercase();
    if [
        "note",
        "notes",
        "todo",
        "todos",
        "checklist",
        "checklists",
        "reminder",
        "reminders",
    ]
    .iter()
    .any(|word| contains_word(&q, word))
    {
        return true;
    }
    if ["take", "jot", "write down", "add", "create", "make"]
        .iter()
        .any(|verb| {
            q.find(verb).is_some_and(|start| {
                let tail = &q[start + verb.len()..];
                tail.chars().count() <= 80
                    && ["note", "todo", "checklist", "reminder"]
                        .iter()
                        .any(|word| contains_word(tail, word))
            })
        })
    {
        return true;
    }
    (contains_word(&q, "buy") || q.contains("pick up") || contains_word(&q, "pickup"))
        && !["calendar", "event", "meeting", "appointment", "schedule"]
            .iter()
            .any(|word| contains_word(&q, word))
}

/// `_looks_like_notes_calendar_followup` from `agent_loop.py:1860`.
#[must_use]
pub fn looks_like_notes_calendar_followup(text: &str) -> bool {
    let q = text.to_lowercase();
    let verbs = [
        "delete", "remove", "cancel", "update", "change", "move", "edit",
    ];
    let things = [
        "it",
        "that",
        "this",
        "event",
        "appointment",
        "meeting",
        "note",
        "reminder",
        "task",
    ];
    verbs.iter().any(|verb| {
        q.find(verb).is_some_and(|start| {
            let tail = &q[start + verb.len()..];
            tail.chars().take(81).any(|ch| ch == ' ')
                && things.iter().any(|thing| contains_word(tail, thing))
        })
    }) || ["delete", "remove", "cancel"].iter().any(|verb| {
        q.contains(&format!("{verb} it"))
            || q.contains(&format!("{verb} that"))
            || q.contains(&format!("{verb} this"))
    })
}

/// Compute the finetune route flags (`agent_loop.py:4078`).
#[must_use]
pub fn route_finetune_modes(input: FinetuneRouteInput<'_>) -> FinetuneModes {
    let is_ody = is_odysseus_qwen_model(input.model);
    let free = is_ody && !input.runtime_skill_tools && !input.guide_only;
    let doc_mode = free
        && (input.domains.contains("documents")
            || input.active_document_relevant
            || input.prompt_active_document)
        && !input.domains.contains("files");
    let notes_mode = free
        && !doc_mode
        && (input.domains.contains("notes_calendar_tasks")
            || looks_like_notes_turn(input.last_user)
            || (looks_like_notes_calendar_followup(input.last_user) && input.recent_notes_context))
        && !input.domains.contains("files");
    FinetuneModes {
        is_ody,
        doc_mode,
        notes_mode,
        doc_stream_create: doc_mode && !input.prompt_active_document,
        general_no_tool_mode: free && !doc_mode && !notes_mode,
    }
}

/// Tool names clamped for an active-document turn when file tools are noise.
pub const DOC_IRRELEVANT_FILE_TOOLS: &[&str] = &[
    "append_file",
    "bash",
    "edit_file",
    "glob",
    "grep",
    "ls",
    "read_file",
    "replace_file",
    "run_shell",
    "write_file",
];

/// `_route_relevant_tools`: clamp the retrieved set for a finetune route.
///
/// `None` means "no retrieval happened" and stays `None`: a missing retrieval
/// must not silently become a general no-tool clamp.
#[must_use]
pub fn route_relevant_tools(
    base: Option<&BTreeSet<String>>,
    modes: FinetuneModes,
    prompt_active_document: bool,
) -> Option<BTreeSet<String>> {
    let mut route = base.cloned();
    route.as_ref()?;
    let tools = if modes.doc_mode {
        if prompt_active_document {
            &[
                "edit_document",
                "update_document",
                "suggest_document",
                "ask_user",
                "update_plan",
            ][..]
        } else {
            &["create_document", "ask_user", "update_plan"][..]
        }
    } else if modes.notes_mode {
        &[
            "manage_notes",
            "manage_calendar",
            "manage_tasks",
            "ask_user",
            "update_plan",
        ][..]
    } else if modes.general_no_tool_mode {
        &[][..]
    } else {
        return route;
    };
    route = Some(tools.iter().map(|name| (*name).to_owned()).collect());
    route
}

/// Remove file tools from both the base and the routed set on an active
/// document turn (`agent_loop.py:4148`).
#[must_use]
pub fn prune_document_file_tools(
    base: &mut BTreeSet<String>,
    routed: &mut BTreeSet<String>,
    active_document_relevant: bool,
    domains: &BTreeSet<&str>,
    uploads: usize,
    workspace: Option<&str>,
) -> Vec<String> {
    if !active_document_relevant || domains.contains("files") || uploads > 0 || workspace.is_some()
    {
        return Vec::new();
    }
    let removed = routed
        .iter()
        .filter(|name| DOC_IRRELEVANT_FILE_TOOLS.contains(&name.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    for name in DOC_IRRELEVANT_FILE_TOOLS {
        base.remove(*name);
        routed.remove(*name);
    }
    removed
}

/// Final per-route schema decision from `_build_base_prompt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchemaRoute {
    /// Whether only the selected names are advertised.
    pub filtered: bool,
    /// Native schemas included for this turn.
    pub names: &'static [&'static str],
}

/// Resolve the schema set advertised to the model (`agent_loop.py:2870`).
///
/// In RAG mode the retrieved set is trusted as already composed: only the
/// irreducible loop primitives are added back, so a deliberate
/// `manage_memory` drop is not undone. Without retrieval the full prompt is
/// used, with the management section removed unless admin tools are needed.
#[must_use]
pub fn schemas_for_route(needs_admin: bool, has_relevant_tools: bool) -> SchemaRoute {
    if has_relevant_tools {
        return SchemaRoute {
            filtered: true,
            names: if needs_admin {
                RAG_ADMIN_TOOLS
            } else {
                &["ask_user", "update_plan"]
            },
        };
    }
    SchemaRoute {
        filtered: !needs_admin,
        names: if needs_admin {
            &[]
        } else {
            &["ask_user", "manage_memory", "update_plan"]
        },
    }
}

/// Apply disabled-tool and image-feature gates to a candidate schema set.
#[must_use]
pub fn filter_disabled_schemas(
    candidates: &BTreeSet<String>,
    disabled: &BTreeSet<String>,
    image_generation_enabled: bool,
) -> BTreeSet<String> {
    let mut blocked = disabled.clone();
    if !image_generation_enabled {
        blocked.insert("generate_image".to_owned());
    }
    candidates
        .iter()
        .filter(|name| !blocked.contains(*name))
        .cloned()
        .collect()
}

// A small backtracking matcher for the regex subset used by the Python
// classifier: literals, `.`, classes, `\b`, anchors, groups, alternation,
// lookahead and the `?`/`*`/`+`/`{m,n}` quantifiers. Matching is
// case-insensitive, like every `_ROUTING_PATTERNS` expression (`re.I`).
// Nothing here allocates per candidate tool name at steady state: patterns
// are compiled once into `LazyLock` statics.

/// Maximum characters examined by a routing decision.
///
/// The Python patterns bound every gap to at most 160 characters, so a longer
/// prefix cannot change the outcome; bounding untrusted input also prevents
/// quadratic backtracking on a very long message (AGENTS.md §7).
const MAX_CLASSIFY_CHARS: usize = 4096;

#[derive(Debug, Clone)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Word,
    Space,
    Digit,
    NotWord,
    NotSpace,
    NotDigit,
}

#[derive(Debug, Clone)]
enum Node {
    Empty,
    Literal(char),
    Any,
    Class {
        negate: bool,
        items: Vec<ClassItem>,
    },
    Boundary,
    Start,
    End,
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        node: Box<Node>,
        min: usize,
        max: Option<usize>,
    },
    Look {
        negate: bool,
        inner: Box<Node>,
    },
}

struct PatternParser {
    chars: Vec<char>,
    pos: usize,
}

impl PatternParser {
    fn new(source: &str) -> Self {
        Self {
            chars: source.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn take(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse(&mut self) -> Option<Node> {
        let node = self.alternation()?;
        (self.pos == self.chars.len()).then_some(node)
    }

    fn alternation(&mut self) -> Option<Node> {
        let mut branches = vec![self.sequence()?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.sequence()?);
        }
        if branches.len() == 1 {
            branches.pop()
        } else {
            Some(Node::Alt(branches))
        }
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut nodes = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ')' || ch == '|' {
                break;
            }
            nodes.push(self.quantified()?);
        }
        match nodes.len() {
            0 => Some(Node::Empty),
            1 => nodes.pop(),
            _ => Some(Node::Seq(nodes)),
        }
    }

    fn quantified(&mut self) -> Option<Node> {
        let atom = self.atom()?;
        let (min, max) = match self.peek() {
            Some('?') => {
                self.pos += 1;
                (0, Some(1))
            }
            Some('*') => {
                self.pos += 1;
                (0, None)
            }
            Some('+') => {
                self.pos += 1;
                (1, None)
            }
            Some('{') => self.bounded()?,
            None | Some(_) => return Some(atom),
        };
        // Python's lazy quantifiers only change *which* substring is matched,
        // never whether a match exists. The classifier asks only `is_match`.
        if self.peek() == Some('?') {
            self.pos += 1;
        }
        Some(Node::Repeat {
            node: Box::new(atom),
            min,
            max,
        })
    }

    fn bounded(&mut self) -> Option<(usize, Option<usize>)> {
        self.pos += 1;
        let min = self.number()?;
        let max = if self.peek() == Some(',') {
            self.pos += 1;
            if self.peek() == Some('}') {
                None
            } else {
                Some(self.number()?)
            }
        } else {
            Some(min)
        };
        if self.take()? != '}' {
            return None;
        }
        Some((min, max))
    }

    fn number(&mut self) -> Option<usize> {
        let start = self.pos;
        while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            self.pos += 1;
        }
        if start == self.pos {
            return None;
        }
        let raw = self.chars[start..self.pos].iter().collect::<String>();
        raw.parse::<usize>().ok()
    }

    fn atom(&mut self) -> Option<Node> {
        let ch = self.take()?;
        match ch {
            '^' => Some(Node::Start),
            '$' => Some(Node::End),
            '.' => Some(Node::Any),
            '(' => self.group(),
            '[' => self.class(),
            '\\' => self.escape(),
            '*' | '+' | '?' | ')' | '|' | '{' | '}' => None,
            _ => Some(Node::Literal(ch.to_ascii_lowercase())),
        }
    }

    fn group(&mut self) -> Option<Node> {
        let negate = if self.peek() == Some('?') {
            self.pos += 1;
            match self.take()? {
                ':' => false,
                '!' => true,
                _ => return None,
            }
        } else {
            false
        };
        let inner = self.alternation()?;
        if self.take()? != ')' {
            return None;
        }
        if negate {
            Some(Node::Look {
                negate: true,
                inner: Box::new(inner),
            })
        } else {
            Some(inner)
        }
    }

    fn escape(&mut self) -> Option<Node> {
        let ch = self.take()?;
        Some(match ch {
            'b' => Node::Boundary,
            's' => Node::Class {
                negate: false,
                items: vec![ClassItem::Space],
            },
            'S' => Node::Class {
                negate: true,
                items: vec![ClassItem::Space],
            },
            'w' => Node::Class {
                negate: false,
                items: vec![ClassItem::Word],
            },
            'W' => Node::Class {
                negate: true,
                items: vec![ClassItem::Word],
            },
            'd' => Node::Class {
                negate: false,
                items: vec![ClassItem::Digit],
            },
            'D' => Node::Class {
                negate: true,
                items: vec![ClassItem::Digit],
            },
            other => Node::Literal(other.to_ascii_lowercase()),
        })
    }

    fn class(&mut self) -> Option<Node> {
        let negate = self.peek() == Some('^');
        if negate {
            self.pos += 1;
        }
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == ']' {
                self.pos += 1;
                return Some(Node::Class { negate, items });
            }
            let first = if ch == '\\' {
                self.pos += 1;
                match self.take()? {
                    'w' => ClassItem::Word,
                    's' => ClassItem::Space,
                    'd' => ClassItem::Digit,
                    'W' => ClassItem::NotWord,
                    'S' => ClassItem::NotSpace,
                    'D' => ClassItem::NotDigit,
                    other => ClassItem::Char(other.to_ascii_lowercase()),
                }
            } else {
                self.pos += 1;
                ClassItem::Char(ch.to_ascii_lowercase())
            };
            if let (ClassItem::Char(start), Some('-')) = (&first, self.peek())
                && self.chars.get(self.pos + 1).is_some_and(|ch| *ch != ']')
            {
                self.pos += 1;
                let end = self.take()?.to_ascii_lowercase();
                items.push(ClassItem::Range(*start, end));
                continue;
            }
            items.push(first);
        }
        None
    }
}

#[derive(Debug, Clone)]
struct CompiledPattern {
    root: Node,
}

impl CompiledPattern {
    fn compile(source: &str) -> Option<Self> {
        let root = PatternParser::new(source).parse()?;
        Some(Self { root })
    }

    fn is_match(&self, text: &str) -> bool {
        let chars = text
            .chars()
            .take(MAX_CLASSIFY_CHARS)
            .map(|ch| ch.to_ascii_lowercase())
            .collect::<Vec<_>>();
        (0..=chars.len()).any(|start| !match_node(&self.root, &chars, start).is_empty())
    }
}

fn push_unique(positions: &mut Vec<usize>, value: usize) {
    if !positions.contains(&value) {
        positions.push(value);
    }
}

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn class_item_matches(item: &ClassItem, ch: char) -> bool {
    match item {
        ClassItem::Char(expected) => ch == *expected,
        ClassItem::Range(start, end) => (*start..=*end).contains(&ch),
        ClassItem::Word => is_word(ch),
        ClassItem::Space => ch.is_whitespace(),
        ClassItem::Digit => ch.is_ascii_digit(),
        ClassItem::NotWord => !is_word(ch),
        ClassItem::NotSpace => !ch.is_whitespace(),
        ClassItem::NotDigit => !ch.is_ascii_digit(),
    }
}

fn match_node(node: &Node, chars: &[char], pos: usize) -> Vec<usize> {
    match node {
        Node::Empty => vec![pos],
        Node::Literal(expected) => (chars.get(pos) == Some(expected))
            .then_some(vec![pos + 1])
            .unwrap_or_default(),
        Node::Any => (chars.get(pos).is_some_and(|ch| *ch != '\n'))
            .then_some(vec![pos + 1])
            .unwrap_or_default(),
        Node::Class { negate, items } => (chars
            .get(pos)
            .is_some_and(|ch| items.iter().any(|item| class_item_matches(item, *ch)) != *negate))
        .then_some(vec![pos + 1])
        .unwrap_or_default(),
        Node::Boundary => {
            let before = pos
                .checked_sub(1)
                .and_then(|index| chars.get(index))
                .copied();
            let after = chars.get(pos).copied();
            (before.is_some_and(is_word) != after.is_some_and(is_word))
                .then_some(vec![pos])
                .unwrap_or_default()
        }
        Node::Start => (pos == 0).then_some(vec![pos]).unwrap_or_default(),
        Node::End => (pos == chars.len()
            || (pos + 1 == chars.len() && chars.get(pos) == Some(&'\n')))
        .then_some(vec![pos])
        .unwrap_or_default(),
        Node::Alt(branches) => {
            let mut out = Vec::new();
            for branch in branches {
                for end in match_node(branch, chars, pos) {
                    push_unique(&mut out, end);
                }
            }
            out
        }
        Node::Seq(nodes) => {
            let mut positions = vec![pos];
            for node in nodes {
                let mut next = Vec::new();
                for start in &positions {
                    for end in match_node(node, chars, *start) {
                        push_unique(&mut next, end);
                    }
                }
                positions = next;
                if positions.is_empty() {
                    break;
                }
            }
            positions
        }
        Node::Look { negate, inner } => {
            let found = !match_node(inner, chars, pos).is_empty();
            (found != *negate).then_some(vec![pos]).unwrap_or_default()
        }
        Node::Repeat { node, min, max } => {
            let cap = max.unwrap_or(chars.len() + 1);
            let mut out = Vec::new();
            let mut current = vec![pos];
            for count in 0..=cap {
                if count >= *min {
                    for end in &current {
                        push_unique(&mut out, *end);
                    }
                }
                if count == cap {
                    break;
                }
                let mut next = Vec::new();
                for start in &current {
                    for end in match_node(node, chars, *start) {
                        if end == *start {
                            if count + 1 >= *min {
                                push_unique(&mut out, end);
                            }
                        } else {
                            push_unique(&mut next, end);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                current = next;
            }
            out
        }
    }
}

/// A compiled Python-style pattern, for callers with their own vocabulary.
#[derive(Debug, Clone)]
pub struct Pattern {
    compiled: CompiledPattern,
}

impl Pattern {
    /// Compile a pattern in the supported subset. `None` means the pattern
    /// uses syntax the classifier does not support, which must not promote a
    /// chat message to agent mode.
    #[must_use]
    pub fn compile(source: &str) -> Option<Self> {
        CompiledPattern::compile(source).map(|compiled| Self { compiled })
    }

    /// Whether the pattern matches the text.
    #[must_use]
    pub fn is_match(&self, text: &str) -> bool {
        self.compiled.is_match(text)
    }
}

#[expect(
    clippy::expect_used,
    reason = "EXPLANATORY_PREFIX is a compile-time constant verified by the classifier tests"
)]
static EXPLANATORY_PREFIX_COMPILED: LazyLock<CompiledPattern> =
    LazyLock::new(|| CompiledPattern::compile(EXPLANATORY_PREFIX).expect("static pattern"));

#[expect(
    clippy::expect_used,
    reason = "all 61 ROUTING_PATTERNS literals are compile-time constants verified by tests"
)]
static ROUTING_COMPILED: LazyLock<Vec<(&'static str, &'static str, CompiledPattern)>> =
    LazyLock::new(|| {
        ROUTING_PATTERNS
            .iter()
            .map(|(category, reason, pattern)| {
                (
                    *category,
                    *reason,
                    CompiledPattern::compile(pattern).expect("static pattern"),
                )
            })
            .collect()
    });

/// The deterministic chat→agent routing decision (`ToolIntent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolIntent {
    /// Promote this chat message to agent mode.
    pub needs_tools: bool,
    /// Category of the first matching pattern.
    pub category: &'static str,
    /// Human-readable reason for the decision.
    pub reason: &'static str,
}

impl ToolIntent {
    fn none(reason: &'static str) -> Self {
        Self {
            needs_tools: false,
            category: "",
            reason,
        }
    }
}

/// Classify a chat message (`action_intents.py:145`).
///
/// The explanatory-question veto runs *before* the pattern list, so "can you
/// explain how to add an event to my calendar" is not promoted even though it
/// contains several calendar-action phrases.
#[must_use]
pub fn classify_tool_intent(text: &str) -> ToolIntent {
    if text.trim().is_empty() {
        return ToolIntent::none("empty message");
    }
    if EXPLANATORY_PREFIX_COMPILED.is_match(text) {
        return ToolIntent::none("explanatory feature question");
    }
    for (category, reason, pattern) in ROUTING_COMPILED.iter() {
        if pattern.is_match(text) {
            return ToolIntent {
                needs_tools: true,
                category,
                reason,
            };
        }
    }
    ToolIntent::none("no tool-action pattern matched")
}

/// Whether a plain chat message must be promoted to agent mode.
#[must_use]
pub fn message_needs_tools(text: &str) -> bool {
    classify_tool_intent(text).needs_tools
}

/// The same check against a caller-supplied pattern vocabulary.
#[must_use]
pub fn message_needs_tools_with(text: &str, patterns: &[Pattern]) -> bool {
    if text.trim().is_empty() || EXPLANATORY_PREFIX_COMPILED.is_match(text) {
        return false;
    }
    patterns.iter().any(|pattern| pattern.is_match(text))
}

/// The veto prefix from `action_intents.py`, matched before routing patterns.
pub const EXPLANATORY_PREFIX: &str = r"^\s*(?:how\s+(?:do|can)\s+i|can\s+you\s+explain|what\s+about|tell\s+me\s+how|show\s+me\s+how)\b";
/// All 61 `(category, reason, pattern)` rules in Python evaluation order.
pub const ROUTING_PATTERNS: &[(&str, &str, &str)] = &[
    (
        r"calendar",
        r"assistant calendar action request",
        r"\b(?:can|could|would|will)\s+you\s+(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\b.{0,120}\b(?:calendar|calendar\s+(?:entry|item)|event|meeting|appointment|entry|call)\b",
    ),
    (
        r"calendar",
        r"calendar follow-up action request",
        r"\b(?:you\s+should\s+be\s+able\s+to|(?:can|could|would|will|should)\s+you|you\s+(?:can|could|would|will|should|need\s+to|have\s+to))\s+(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\b.{0,120}\b(?:calendar|calendar\s+(?:entry|item)|event|meeting|appointment|entry|call)\b",
    ),
    (
        r"calendar",
        r"calendar imperative action request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\b.{0,120}\b(?:calendar|calendar\s+(?:entry|item)|event|meeting|appointment|entry|call)\b",
    ),
    (
        r"calendar",
        r"calendar target action request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\b.{0,120}\b(?:to|on|in|into|for)\s+(?:my\s+|the\s+|this\s+)?calendar\b",
    ),
    (
        r"calendar",
        r"calendar item action request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\s+(?:it\s+)?(?:a\s+|an\s+)?(?:calendar\s+)?(?:event|meeting|appointment|entry|item|call)\b",
    ),
    (
        r"calendar",
        r"calendar target action request",
        r"\b(?:add|adding|create|creating|recreate|recreating|schedule|scheduling|reschedule|rescheduling|book|booking|put|set\s+up|make|making|delete|deleting|remove|removing|cancel|cancelling|canceling)\b.{0,120}\b(?:to|on|in|into|for)\s+(?:my\s+|the\s+|this\s+)?calendar\b",
    ),
    (
        r"calendar",
        r"put item on calendar request",
        r"\bput\s+.+\bon\s+(?:my\s+)?calendar\b",
    ),
    (
        r"calendar",
        r"calendar lookup request",
        r"\b(?:list|show|check|find)\b.{0,120}\b(?:my\s+|the\s+)?(?:upcoming|next|today'?s?|tomorrow'?s?|this\s+week'?s?)\b.{0,120}\b(?:calendar|schedule|events?|meetings?|appointments?|classes?)\b",
    ),
    (
        r"calendar",
        r"calendar lookup question",
        r"\b(?:what|which)\b.{0,120}\b(?:upcoming|next|today'?s?|tomorrow'?s?|this\s+week'?s?)\b.{0,120}\b(?:calendar|schedule|events?|meetings?|appointments?|classes?)\b",
    ),
    (
        r"calendar",
        r"calendar availability question",
        r"\bdo\s+i\s+have\b.{0,120}\b(?:upcoming|next|today|tomorrow|this\s+week)\b.{0,120}\b(?:calendar|schedule|events?|meetings?|appointments?|classes?)\b",
    ),
    (
        r"calendar",
        r"calendar agenda question",
        r"\bwhat(?:'s| is)\s+on\s+(?:my\s+)?calendar\b",
    ),
    (
        r"calendar",
        r"next calendar item question",
        r"\bwhen\s+(?:is|are)\s+(?:my\s+)?next\s+(?:event|meeting|appointment|class)\b",
    ),
    (r"notes", r"reminder request", r"\bremind\s+me\b"),
    (
        r"notes",
        r"assistant note/todo action request",
        r"\b(?:can|could|would|will)\s+you\s+(?:add|create|make|take|jot|write\s+down|set)\b.{0,120}\b(?:note|todo|task|checklist|reminder)\b",
    ),
    (
        r"notes",
        r"note/todo imperative request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:add|create|make)\s+(?:a\s+|an\s+)?(?:todo|task|reminder|note|checklist)\b",
    ),
    (
        r"notes",
        r"take note request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:take|jot|write\s+down)\s+(?:a\s+|an\s+)?note\b",
    ),
    (
        r"notes",
        r"add item to notes/todo request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:add|jot|write\s+down)\b.{0,120}\b(?:to|in|into)\s+(?:my\s+|the\s+)?(?:todo(?:\s+list)?|task\s+list|notes?|checklist)\b",
    ),
    (
        r"notes",
        r"set reminder request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*set\s+(?:a\s+)?reminder\b",
    ),
    (
        r"notes",
        r"assistant reminder request",
        r"\b(?:can|could|would|will)\s+you\s+set\s+(?:a\s+)?reminder\b",
    ),
    (
        r"email",
        r"assistant email action request",
        r"\b(?:can|could|would|will)\s+you\s+(?:send|write|reply|email|message|archive|delete|mark)\b.{0,120}\b(?:emails?|mail|messages?|inbox|unread|read)\b",
    ),
    (
        r"email",
        r"send/write/reply email request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:send|write|reply)\b.{0,120}\b(?:emails?|mail|messages?)\b",
    ),
    (
        r"email",
        r"archive/delete/mark email request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:archive|delete|mark)\b.{0,120}\b(?:emails?|mail|messages?|inbox)\b",
    ),
    (
        r"email",
        r"email composition request",
        r"\b(?:send|write|reply)\s+(?:an?\s+)?(?:email|message|mail)\b",
    ),
    (r"email", r"email contact request", r"\bemail\s+\w+\b"),
    (
        r"email",
        r"check inbox request",
        r"\bcheck\s+(?:my\s+)?(?:email|inbox|mail)\b",
    ),
    (
        r"email",
        r"unread email request",
        r"\bunread\s+(?:email|mail)s?\b",
    ),
    (
        r"ui",
        r"open/show panel request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:open|show|bring\s+up)\s+(?:me\s+)?(?:my\s+|the\s+)?(?:calendar|notes?|inbox|email|mail|documents?|docs|library|gallery|settings|cookbook|sessions?|chats?|skills|memories|memory|brain)\b",
    ),
    (
        r"ui",
        r"tool or feature toggle request",
        r"\b(?:disable|enable|turn\s+(?:on|off))\s+(?:the\s+)?(?:shell|search|web|browser|documents?|memory|skills|images?|calendar|email|mail|research|incognito)\b",
    ),
    (
        r"web",
        r"explicit web search request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:do|run|use|perform|make)\s+(?:a\s+)?(?:web\s+search|search\s+the\s+web)\b.+",
    ),
    (
        r"web",
        r"generic search request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*search\s+(?!(?:my\s+)?(?:chats?|history|sessions?|notes?|todos?|emails?|mail|inbox|documents?|docs|gallery|images?|files?)\b).+",
    ),
    (
        r"web",
        r"web lookup imperative request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:web\s+search|search\s+the\s+web|search\s+online|look\s+up|google(?:\s+it)?)\b.*",
    ),
    (
        r"web",
        r"short web lookup follow-up",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:just\s+)?(?:look\s+it\s+up|look\s+up|search\s+(?:online|web|now)|search\s+it)\b\s*$",
    ),
    (
        r"web",
        r"assistant short web lookup request",
        r"\b(?:can|could|would|will)\s+you\s+(?:search|look\s+up|google)(?:\s+(?:online|web|now|it))?\b.*",
    ),
    (
        r"web",
        r"assistant web lookup request",
        r"\b(?:can|could|would|will)\s+you\s+(?:web\s+search|search\s+the\s+web|search\s+online|look\s+up|google(?:\s+it)?)\b.*",
    ),
    (
        r"web",
        r"assistant weather check request",
        r"\b(?:can|could|would|will)\s+you\s+(?:check|find|get|look\s+up)\b.{0,100}\b(?:weather|forecast)\b.*",
    ),
    (
        r"web",
        r"news lookup request",
        r"\b(?:news|headlines)\s+(?:in|from|about|for)\s+[\w\s.-]{2,80}\??\s*$",
    ),
    (
        r"web",
        r"forecast lookup request",
        r"\b(?:hourly|daily|weekly|local)\s+(?:weather\s+)?forecast\b|\b(?:weather\s+)?forecast\s+(?:for|today|tomorrow|now|hourly)\b",
    ),
    (
        r"web",
        r"weather lookup request",
        r"\bweather\b.{0,80}\b(?:hourly|rain|raining|rin|today|tomorrow|update|current|now)\b|\b(?:hourly|rain|raining|rin)\b.{0,80}\bweather\b",
    ),
    (
        r"web",
        r"rain lookup request",
        r"\b(?:hourly|daily|weekly|local|today|tomorrow|current|now|update)\b.{0,100}\b(?:rain|raining|rainy|precipitation|showers?)\b|\b(?:rain|raining|rainy|precipitation|showers?)\b.{0,100}\b(?:hourly|daily|weekly|local|today|tomorrow|current|now|update|in|for|at)\b",
    ),
    (
        r"web",
        r"bare weather lookup request",
        r"\b(?:weather|forecast)\s+(?:in|for|at)?\s*[\w\s.-]{2,80}\??\s*$|\b[\w\s.-]{2,80}\s+(?:weather|forecast)\??\s*$",
    ),
    (
        r"web",
        r"latest info lookup request",
        r#"\b(?:latest|current|newest|recent|up(?: |-)?to(?: |-)?date)\s+(?:info|information|updates?|details?|developments?)\s+(?:on|about|for|in)\s+[\w\s.,:'\"/-]{2,120}\??\s*$"#,
    ),
    (
        r"web",
        r"current/latest lookup request",
        r"\b(?:current|latest|today'?s?|right\s+now|live|online)\b.{0,120}\b(?:rate|price|news|weather|forecast|score|exchange|market|status)\b",
    ),
    (
        r"web",
        r"rate/price/news lookup request",
        r"\b(?:rate|rates|price|prices|news|weather|forecast|score|exchange|currency|market)\b.{0,120}\b(?:now|today|current|latest|online|live|search|look\s+up|find)\b",
    ),
    (
        r"web",
        r"conversion-rate lookup request",
        r"\b(?:convert|conversion|exchange)\b.{0,120}\b(?:rate|rates|currency|currencies|price|prices)\b",
    ),
    (
        r"research",
        r"deep research imperative request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:research|deep\s+dive|look\s+into|investigate)\s+.+",
    ),
    (
        r"research",
        r"assistant deep research request",
        r"\b(?:can|could|would|will)\s+you\s+(?:research|do\s+research|deep\s+dive|look\s+into|investigate)\s+.+",
    ),
    (
        r"workspace",
        r"repo implementation request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:fix|debug|implement|change|update|refactor|patch|review|test)\b.{0,160}\b(?:repo|repository|codebase|project|app|server|api|frontend|backend|tests?|bug|issue|pr)\b",
    ),
    (
        r"workspace",
        r"assistant repo implementation request",
        r"\b(?:can|could|would|will)\s+you\s+(?:fix|debug|implement|change|update|refactor|patch|review|test)\b.{0,160}\b(?:repo|repository|codebase|project|app|server|api|frontend|backend|tests?|bug|issue|pr)\b",
    ),
    (
        r"workspace",
        r"test/build command request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:run|execute|start|launch)\b.{0,80}\b(?:tests?|pytest|npm\s+test|pnpm\s+test|yarn\s+test|build|lint|typecheck|benchmark|eval|terminal[- ]bench|tbench)\b",
    ),
    (
        r"workspace",
        r"file/code inspection request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:find|inspect|look\s+at|open|read|check)\b.{0,120}\b(?:file|folder|directory|repo|repository|code|source|logs?|trace|stack|diff)\b",
    ),
    (
        r"workspace",
        r"server/process debugging request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(?:check|debug|fix|restart|start|stop|kill|tail|inspect)\b.{0,120}\b(?:server|service|process|port|docker|container|tmux|endpoint|logs?)\b",
    ),
    (
        r"workspace",
        r"local computer task request",
        r"\b(?:on|from|in|using|with)\s+(?:this|my|the)\s+(?:computer|machine|pc|laptop|device|system)\b|\b(?:local|host)\s+(?:computer|machine|files?|system)\b",
    ),
    (
        r"workspace",
        r"named computer task request",
        r"\b(?:on|from)\s+(?!this\b|my\b|the\b|a\b|an\b)(?:[a-z][a-z0-9_.-]{1,31})\b",
    ),
    (
        r"workspace",
        r"terminal workspace request",
        r"\b(?:terminal|shell|workspace|tmux|docker|container|git|branch|commit|diff|pytest|stacktrace|traceback|benchmark|terminal[- ]bench|tbench)\b",
    ),
    (r"shell", r"ssh request", r"\bssh\s+(?:in)?to\b"),
    (r"shell", r"ssh target request", r"\bssh\s+\w+"),
    (
        r"shell",
        r"remote command request",
        r"\b(run|execute)\s+.{1,40}\bon\s+\w+",
    ),
    (
        r"shell",
        r"assistant command execution request",
        r"\b(can|could|please|would)\s+you\s+(run|execute|exec)\b",
    ),
    (
        r"shell",
        r"imperative shell command request",
        r"^\s*(?:(?:please|ok(?:ay)?|alright|right|sure|cool|great|thanks)[\s,.!-]+)*(deploy|build|install|restart|reboot|kill|tail|grep|cat|ls|cd|cp|mv|rm)\b\s+\S+",
    ),
    (
        r"shell",
        r"assistant shell command request",
        r"\b(?:can|could|would|will)\s+you\s+(deploy|build|install|restart|reboot|kill|tail|grep|cat|ls|cd|cp|mv|rm)\b\s+\S+",
    ),
    (
        r"shell",
        r"system/file check request",
        r"\b(check|see)\s+(if|whether|what)\s+.{1,40}\b(running|process|service|port|file|exists?)\b",
    ),
];

// ---------------------------------------------------------------------------
// T4356 — Qwen text/document fence normalisation and stream events
// ---------------------------------------------------------------------------

/// One high-confidence dropped-letter repair from `_ODY_QWEN_TEXT_FIXES`.
#[derive(Debug, Clone, Copy)]
struct TextFix {
    word: &'static str,
    replacement: &'static str,
    case_sensitive: bool,
}

const TEXT_FIXES: &[TextFix] = &[
    TextFix {
        word: "assistan",
        replacement: "assistant",
        case_sensitive: false,
    },
    TextFix {
        word: "don'",
        replacement: "don't",
        case_sensitive: false,
    },
    TextFix {
        word: "can'",
        replacement: "can't",
        case_sensitive: false,
    },
    TextFix {
        word: "won'",
        replacement: "won't",
        case_sensitive: false,
    },
    TextFix {
        word: "lates",
        replacement: "latest",
        case_sensitive: false,
    },
    TextFix {
        word: "accoun",
        replacement: "account",
        case_sensitive: false,
    },
    TextFix {
        word: "conten",
        replacement: "content",
        case_sensitive: false,
    },
    TextFix {
        word: "documen",
        replacement: "document",
        case_sensitive: false,
    },
    TextFix {
        word: "reques",
        replacement: "request",
        case_sensitive: false,
    },
    TextFix {
        word: "nex",
        replacement: "next",
        case_sensitive: false,
    },
    TextFix {
        word: "tex",
        replacement: "text",
        case_sensitive: false,
    },
    TextFix {
        word: "sen",
        replacement: "sent",
        case_sensitive: false,
    },
    TextFix {
        word: "secre",
        replacement: "secret",
        case_sensitive: false,
    },
    TextFix {
        word: "Analys",
        replacement: "Analyst",
        case_sensitive: true,
    },
    TextFix {
        word: "Augus",
        replacement: "August",
        case_sensitive: true,
    },
    TextFix {
        word: "bu",
        replacement: "but",
        case_sensitive: false,
    },
    TextFix {
        word: "migh",
        replacement: "might",
        case_sensitive: false,
    },
    TextFix {
        word: "differen",
        replacement: "different",
        case_sensitive: false,
    },
    TextFix {
        word: "poin",
        replacement: "point",
        case_sensitive: false,
    },
    TextFix {
        word: "mos",
        replacement: "most",
        case_sensitive: false,
    },
    TextFix {
        word: "jus",
        replacement: "just",
        case_sensitive: false,
    },
    TextFix {
        word: "Bes",
        replacement: "Best",
        case_sensitive: true,
    },
    TextFix {
        word: "star",
        replacement: "start",
        case_sensitive: false,
    },
    TextFix {
        word: "ge",
        replacement: "get",
        case_sensitive: false,
    },
    TextFix {
        word: "le",
        replacement: "let",
        case_sensitive: false,
    },
    TextFix {
        word: "wha",
        replacement: "what",
        case_sensitive: false,
    },
    TextFix {
        word: "tha",
        replacement: "that",
        case_sensitive: false,
    },
];

fn eq_ci(a: char, b: char) -> bool {
    a.eq_ignore_ascii_case(&b)
}

fn strip_artifact_prefix(chars: &[char], index: usize, needle: &str) -> Option<usize> {
    let lowered = needle.chars().collect::<Vec<_>>();
    if chars[index..].len() < lowered.len() {
        return None;
    }
    chars[index..index + lowered.len()]
        .iter()
        .zip(&lowered)
        .all(|(a, b)| eq_ci(*a, *b))
        .then_some(index + lowered.len())
}

fn replace_word(text: &str, fix: TextFix) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let needle = fix.word.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let matches = chars.len() >= index + needle.len()
            && chars[index..index + needle.len()]
                .iter()
                .zip(&needle)
                .all(|(a, b)| {
                    if fix.case_sensitive {
                        *a == *b
                    } else {
                        eq_ci(*a, *b)
                    }
                })
            && !chars[..index]
                .last()
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
            && !chars
                .get(index + needle.len())
                .is_some_and(|ch| ch.is_ascii_alphanumeric() || *ch == '_');
        if matches {
            out.push_str(fix.replacement);
            index += needle.len();
        } else {
            out.push(chars[index]);
            index += 1;
        }
    }
    out
}

/// Repair dropped-final-letter artifacts in an Odysseus Qwen `LoRA` response.
#[must_use]
pub fn normalize_ody_qwen_text_artifacts(text: &str) -> String {
    TEXT_FIXES
        .iter()
        .fold(text.to_owned(), |fixed, fix| replace_word(&fixed, *fix))
}

/// Remove document-model control tokens (`_DOC_MODEL_ARTIFACT_RE`).
#[must_use]
pub fn strip_doc_model_artifacts(text: &str) -> String {
    let chars = text.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if strip_artifact_prefix(&chars, index, "|end|").is_some() {
            let mut end = index;
            while let Some(next) = strip_artifact_prefix(&chars, end, "|end|") {
                end = next;
            }
            if chars.get(end) == Some(&'|') {
                end += 1;
            }
            if let Some(mut end) = strip_artifact_prefix(&chars, end, "assistan") {
                if chars.get(end) == Some(&'t') {
                    end += 1;
                }
                if chars.get(end) == Some(&'|') {
                    end += 1;
                }
                index = end;
                continue;
            }
        }
        if let Some(end) = strip_artifact_prefix(&chars, index, "|assistan") {
            let mut end = end;
            if chars.get(end) == Some(&'t') {
                end += 1;
            }
            if chars.get(end) == Some(&'|') {
                end += 1;
            }
            index = end;
            continue;
        }
        if let Some(mut end) = strip_artifact_prefix(&chars, index, "<|im_start|>") {
            while end < chars.len() && chars[end].is_whitespace() {
                end += 1;
            }
            if let Some(end) = strip_artifact_prefix(&chars, end, "assistant") {
                index = end;
                continue;
            }
        }
        if let Some(end) = strip_artifact_prefix(&chars, index, "<|im_end|>") {
            index = end;
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// Repair truncated `*_documen` tool fences and compact markers.
#[must_use]
pub fn normalize_truncated_document_tool_fences(text: &str) -> String {
    const ACTIONS: [&str; 5] = ["create", "update", "edit", "edi", "suggest"];
    let chars = text.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        if chars[index..].starts_with(&['`', '`', '`']) {
            let mut cursor = index + 3;
            let action = ACTIONS.iter().find_map(|action| {
                let lower = action.chars().collect::<Vec<_>>();
                let matched = chars[cursor..].len() >= lower.len()
                    && chars[cursor..cursor + lower.len()]
                        .iter()
                        .zip(&lower)
                        .all(|(a, b)| eq_ci(*a, *b));
                matched.then_some(*action)
            });
            if let Some(action) = action {
                cursor += action.len();
                if let Some(end) = strip_artifact_prefix(&chars, cursor, "_documen") {
                    let next = chars.get(end).copied();
                    let suffix_ok =
                        next != Some('t') && next.is_some_and(|ch| ch.is_whitespace() || ch == '`');
                    if suffix_ok {
                        out.push_str("```");
                        out.push_str(if action == "edi" { "edit" } else { action });
                        out.push_str("_document");
                        index = end;
                        continue;
                    }
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    for (compact, full) in [
        ("<<FIND>", "<<<FIND>>>"),
        ("<<REPLACE>", "<<<REPLACE>>>"),
        ("<<SUGGEST>", "<<<SUGGEST>>>"),
        ("<<REASON>", "<<<REASON>>>"),
        ("<<END>", "<<<END>>>"),
    ] {
        out = out.replace(compact, full);
    }

    // The Python form also normalises marker line breaks and removes a
    // newline immediately before a closing fence.
    let chars = out.chars().collect::<Vec<_>>();
    let mut rebuilt = String::with_capacity(out.len());
    let mut index = 0;
    while index < chars.len() {
        if let Some(end) = stream_marker(&chars, index) {
            if index > 0 && chars[index - 1] != '\n' {
                rebuilt.push('\n');
            }
            for ch in &chars[index..end] {
                rebuilt.push(*ch);
            }
            if chars.get(end).is_some_and(|ch| !ch.is_whitespace()) {
                rebuilt.push('\n');
            }
            index = end;
            continue;
        }
        if chars[index] == '\n' && chars[index + 1..].starts_with(&['`', '`', '`']) {
            index += 1;
            continue;
        }
        rebuilt.push(chars[index]);
        index += 1;
    }
    for marker in ["<<<REPLACE>>>", "<<<SUGGEST>>>", "<<<REASON>>>"] {
        rebuilt = rebuilt.replace(
            &format!("{marker}\n<<<END>>>"),
            &format!("{marker}\n\n<<<END>>>"),
        );
    }
    rebuilt
}

fn stream_marker(chars: &[char], index: usize) -> Option<usize> {
    [
        "<<<FIND>>>",
        "<<<REPLACE>>>",
        "<<<SUGGEST>>>",
        "<<<REASON>>>",
        "<<<END>>>",
    ]
    .iter()
    .find_map(|marker| strip_artifact_prefix(chars, index, marker))
}

/// Normalise a visible `documen`/`document` fence into a document tool block.
#[must_use]
pub fn normalize_stream_document_fences(text: &str, target_tool: &str) -> String {
    let cleaned = normalize_truncated_document_tool_fences(&strip_doc_model_artifacts(text));
    let chars = cleaned.chars().collect::<Vec<_>>();
    let mut out = String::with_capacity(cleaned.len());
    let mut index = 0;
    while index < chars.len() {
        let fence = strip_artifact_prefix(&chars, index, "```documen");
        let body_start = fence.and_then(|mut end| {
            if chars.get(end).is_some_and(|ch| eq_ci(*ch, 't')) {
                end += 1;
            }
            while chars
                .get(end)
                .is_some_and(|ch| *ch != '\n' && ch.is_whitespace())
            {
                end += 1;
            }
            (chars.get(end) == Some(&'\n')).then_some(end + 1)
        });
        if let Some(body_start) = body_start {
            let body_end = cleaned[body_start..]
                .find("\n```")
                .map_or(cleaned.len(), |offset| body_start + offset);
            let mut body = cleaned[body_start..body_end].to_owned();
            if target_tool == "update_document" {
                let mut lines = body.lines().collect::<Vec<_>>();
                if lines
                    .first()
                    .is_some_and(|line| !line.trim_start().starts_with('#'))
                {
                    lines.remove(0);
                }
                if lines.first().is_some_and(|line| {
                    matches!(
                        line.trim().to_lowercase().as_str(),
                        "markdown"
                            | "md"
                            | "text"
                            | "txt"
                            | "html"
                            | "email"
                            | "python"
                            | "javascript"
                            | "typescript"
                            | "json"
                            | "yaml"
                    )
                }) {
                    lines.remove(0);
                }
                while lines.first().is_some_and(|line| line.trim().is_empty()) {
                    lines.remove(0);
                }
                body = lines.join("\n");
            }
            out.push_str("```");
            out.push_str(target_tool);
            out.push('\n');
            out.push_str(&body);
            index = body_end;
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// A fenced tool block reduced to its type and content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolBlock {
    /// Tool name from the fence.
    pub tool_type: String,
    /// Fenced body.
    pub content: String,
}

/// Editor stream events emitted *after* a document tool succeeds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocStreamEvent {
    /// Open an editor document with a title and language.
    Open {
        /// Document title, empty for an update.
        title: String,
        /// Language hint, empty when unknown.
        language: String,
    },
    /// Append text to the open document.
    Delta {
        /// Text to append.
        content: String,
    },
}

impl DocStreamEvent {
    /// JSON shape forwarded to the UI.
    #[must_use]
    pub fn to_json(&self) -> Value {
        match self {
            Self::Open { title, language } => json!({
                "type": "doc_stream_open",
                "title": title,
                "language": language,
            }),
            Self::Delta { content } => json!({"type": "doc_stream_delta", "content": content}),
        }
    }
}

/// Build editor stream events (`_document_stream_events`).
#[must_use]
pub fn document_stream_events(block: &ToolBlock) -> Vec<DocStreamEvent> {
    let content = block.content.trim();
    if block.tool_type == "create_document" {
        let lines = content.lines().collect::<Vec<_>>();
        let title = lines
            .first()
            .map_or("Untitled", |line| line.trim())
            .to_owned();
        let mut language = String::new();
        let mut content_start = 1;
        if let Some(line) = lines.get(1) {
            let candidate = line.trim();
            if candidate.chars().count() < 20 && candidate.chars().all(char::is_alphabetic) {
                candidate.clone_into(&mut language);
                content_start = 2;
            }
        }
        let mut events = vec![DocStreamEvent::Open { title, language }];
        if lines.len() > content_start {
            events.push(DocStreamEvent::Delta {
                content: lines[content_start..].join("\n"),
            });
        }
        return events;
    }
    if block.tool_type == "update_document" {
        return vec![
            DocStreamEvent::Open {
                title: String::new(),
                language: String::new(),
            },
            DocStreamEvent::Delta {
                content: content.to_owned(),
            },
        ];
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// T4357 — metrics, verifier inputs, empty-response fallback, plan directive
// ---------------------------------------------------------------------------

/// Inputs to `_compute_final_metrics`, supplied by the caller.
#[derive(Debug, Clone, Copy)]
pub struct FinalMetricsInput<'a> {
    /// Response text assembled across rounds.
    pub full_response: &'a str,
    /// Wall-clock duration in seconds.
    pub total_duration: f64,
    /// Time to first token in seconds; zero when not observed.
    pub time_to_first_token: f64,
    /// Model context window.
    pub context_length: usize,
    /// Provider-reported input tokens.
    pub real_input_tokens: usize,
    /// Provider-reported output tokens.
    pub real_output_tokens: usize,
    /// Whether the provider reported usage.
    pub has_real_usage: bool,
    /// Request-context tokens used to build the prompt.
    pub request_context_tokens: usize,
    /// Input tokens of the final agent round.
    pub last_round_input_tokens: usize,
    /// Backend decode speed when reported.
    pub backend_gen_tps: f64,
    /// Backend prefill speed when reported.
    pub backend_prefill_tps: f64,
    /// Model name for attribution.
    pub model: &'a str,
    /// Model used by each recorded round.
    pub round_models: &'a [String],
    /// Endpoint id used by each recorded round.
    pub round_endpoint_ids: &'a [String],
    /// Endpoint label used by each recorded round.
    pub round_endpoint_labels: &'a [String],
}

/// Derived scalar values shared by the metrics dict.
struct DerivedMetrics {
    input_tokens: usize,
    output_tokens: usize,
    usage_source: &'static str,
    tps: f64,
    tps_source: &'static str,
    ctx_tokens: usize,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "token counts and durations are small; Python rounds the same ratios"
)]
fn derive_metrics(messages: &[ChatMessage], input: FinalMetricsInput<'_>) -> DerivedMetrics {
    let (input_tokens, output_tokens, usage_source) = if input.has_real_usage {
        (input.real_input_tokens, input.real_output_tokens, "real")
    } else {
        let input_content = messages
            .iter()
            .filter_map(|message| match &message.content {
                MessageContent::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        (
            input_content.len() / 4,
            input.full_response.len() / 4,
            "estimated",
        )
    };
    let (tps, tps_source) = if input.backend_gen_tps > 0.0 {
        (input.backend_gen_tps, "backend")
    } else if input.total_duration > 0.0 {
        (output_tokens as f64 / input.total_duration, "computed")
    } else {
        (0.0, "computed")
    };
    let ctx_tokens = if input.request_context_tokens != 0 {
        input.request_context_tokens
    } else if input.last_round_input_tokens != 0 {
        input.last_round_input_tokens
    } else if input.has_real_usage {
        input.real_input_tokens
    } else {
        estimate_tokens(messages)
    };
    DerivedMetrics {
        input_tokens,
        output_tokens,
        usage_source,
        tps,
        tps_source,
        ctx_tokens,
    }
}

fn insert_prep_metrics(
    metrics: &mut Map<String, Value>,
    input: FinalMetricsInput<'_>,
    prep_timings: &[(&str, f64)],
) {
    if prep_timings.is_empty() {
        return;
    }
    let total = prep_timings.iter().map(|(_, value)| value).sum::<f64>();
    metrics.insert("agent_prep_time".to_owned(), json!(round3(total)));
    metrics.insert(
        "agent_model_wait_time".to_owned(),
        json!(round3((input.time_to_first_token - total).max(0.0))),
    );
    metrics.insert(
        "agent_prep_breakdown".to_owned(),
        json!(
            prep_timings
                .iter()
                .map(|(name, value)| ((*name).to_owned(), json!(round3(*value))))
                .collect::<Map<_, _>>()
        ),
    );
}

#[expect(
    clippy::cast_precision_loss,
    reason = "context token counts are far below f64 precision; Python rounds the same ratio"
)]
fn context_percent(ctx_tokens: usize, context_length: usize) -> f64 {
    if context_length == 0 {
        return 0.0;
    }
    (ctx_tokens as f64 / context_length as f64 * 1000.0)
        .round()
        .min(1000.0)
        / 10.0
}

/// Compute the final metrics dict (`agent_loop.py:3121`).
#[must_use]
pub fn compute_final_metrics(
    messages: &[ChatMessage],
    input: FinalMetricsInput<'_>,
    tool_events: &[Value],
    round_texts: &[String],
    prep_timings: &[(&str, f64)],
) -> Value {
    let derived = derive_metrics(messages, input);
    let ctx_pct = context_percent(derived.ctx_tokens, input.context_length);
    let mut metrics = Map::new();
    metrics.insert(
        "response_time".to_owned(),
        json!(round2(input.total_duration)),
    );
    metrics.insert(
        "time_to_first_token".to_owned(),
        json!(if input.time_to_first_token == 0.0 {
            0.0
        } else {
            round2(input.time_to_first_token)
        }),
    );
    metrics.insert("input_tokens".to_owned(), json!(derived.input_tokens));
    metrics.insert("output_tokens".to_owned(), json!(derived.output_tokens));
    metrics.insert("tokens_per_second".to_owned(), json!(round2(derived.tps)));
    metrics.insert("tps_source".to_owned(), json!(derived.tps_source));
    metrics.insert(
        "total_tokens".to_owned(),
        json!(derived.input_tokens + derived.output_tokens),
    );
    metrics.insert(
        "request_context_tokens".to_owned(),
        json!(derived.ctx_tokens),
    );
    metrics.insert("context_length".to_owned(), json!(input.context_length));
    metrics.insert("context_percent".to_owned(), json!(ctx_pct));
    metrics.insert("usage_source".to_owned(), json!(derived.usage_source));
    metrics.insert("model".to_owned(), json!(input.model));
    if input.backend_prefill_tps > 0.0 {
        metrics.insert(
            "prefill_tps".to_owned(),
            json!(round2(input.backend_prefill_tps)),
        );
    }
    insert_prep_metrics(&mut metrics, input, prep_timings);
    if !tool_events.is_empty() {
        metrics.insert("tool_events".to_owned(), json!(tool_events));
    }
    if !round_texts.is_empty() {
        metrics.insert("round_texts".to_owned(), json!(round_texts));
        metrics.insert("round_models".to_owned(), json!(input.round_models));
        metrics.insert(
            "round_endpoint_ids".to_owned(),
            json!(input.round_endpoint_ids),
        );
        metrics.insert(
            "round_endpoint_labels".to_owned(),
            json!(input.round_endpoint_labels),
        );
    }
    Value::Object(metrics)
}

/// Non-secret per-round usage attribution (`_usage_bucket`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageBucket {
    /// One-based agent round.
    pub round: usize,
    /// Model used by the round.
    pub model: String,
    /// Endpoint id, when known.
    pub endpoint_id: Option<String>,
    /// Human-readable endpoint label.
    pub endpoint_label: Option<String>,
    /// Owner-resolved cost-tracking classification.
    pub endpoint_cost_tracked: Option<bool>,
    /// Input tokens.
    pub input_tokens: usize,
    /// Output tokens.
    pub output_tokens: usize,
    /// Real or estimated usage.
    pub usage_source: UsageSource,
}

/// Origin of a token count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum UsageSource {
    /// Provider-reported counts.
    Real,
    /// Locally estimated counts.
    Estimated,
    /// Mixed buckets.
    Mixed,
}

impl UsageSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::Real => "real",
            Self::Estimated => "estimated",
            Self::Mixed => "mixed",
        }
    }
}

impl UsageBucket {
    /// JSON shape persisted on the session.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("round".to_owned(), json!(self.round));
        out.insert("model".to_owned(), json!(self.model));
        out.insert("endpoint_id".to_owned(), json!(self.endpoint_id));
        out.insert("endpoint_label".to_owned(), json!(self.endpoint_label));
        out.insert("input_tokens".to_owned(), json!(self.input_tokens));
        out.insert("output_tokens".to_owned(), json!(self.output_tokens));
        out.insert("usage_source".to_owned(), json!(self.usage_source.as_str()));
        if let Some(tracked) = self.endpoint_cost_tracked {
            out.insert("endpoint_cost_tracked".to_owned(), json!(tracked));
        }
        Value::Object(out)
    }
}

/// Aggregate buckets without losing per-route attribution
/// (`_usage_bucket_summary`).
#[must_use]
pub fn usage_bucket_summary(buckets: &[UsageBucket]) -> Value {
    if buckets.is_empty() {
        return Value::Object(Map::new());
    }
    let input = buckets
        .iter()
        .map(|bucket| bucket.input_tokens)
        .sum::<usize>();
    let output = buckets
        .iter()
        .map(|bucket| bucket.output_tokens)
        .sum::<usize>();
    let sources = buckets
        .iter()
        .map(|bucket| bucket.usage_source)
        .collect::<BTreeSet<_>>();
    let source = if sources.len() == 1 {
        sources.iter().next().copied().unwrap_or(UsageSource::Mixed)
    } else {
        UsageSource::Mixed
    };
    json!({
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": input + output,
        "usage_source": source.as_str(),
        "usage_buckets": buckets.iter().map(UsageBucket::to_json).collect::<Vec<_>>(),
    })
}

/// Tools whose effects justify an independent completion check.
pub const VERIFIER_EFFECTFUL_TOOLS: &[&str] = &[
    "create_document",
    "update_document",
    "edit_document",
    "bash",
    "python",
    "write_file",
];

/// Cap on re-verification cycles per turn.
pub const VERIFIER_MAX_ROUNDS: usize = 2;

/// Whether the turn used a tool with a checkable artifact.
#[must_use]
pub fn should_run_verifier(tool_events: &[Value]) -> bool {
    tool_events.iter().any(|event| {
        event
            .get("tool")
            .and_then(Value::as_str)
            .is_some_and(|name| VERIFIER_EFFECTFUL_TOOLS.contains(&name))
    })
}

/// Compact record of what the agent did this turn (8000 char cap).
#[must_use]
pub fn build_actions_snapshot(tool_events: &[Value]) -> String {
    let mut parts = Vec::new();
    for event in tool_events {
        let tool = event.get("tool").and_then(Value::as_str).unwrap_or("?");
        let command = event
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let output = event
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let mut head = format!("[{tool}]");
        if !command.is_empty() {
            let _ = write!(head, " {command}");
        }
        if let Some(exit) = event.get("exit_code")
            && !exit.is_null()
            && exit.as_i64() != Some(0)
        {
            let _ = write!(head, " (exit {exit})");
        }
        let body = if output.chars().count() > 1200 {
            format!("{} …", output.chars().take(1200).collect::<String>())
        } else if output.is_empty() {
            "(no output)".to_owned()
        } else {
            output.to_owned()
        };
        parts.push(format!("{head}\n-> {body}"));
    }
    let snapshot = parts.join("\n\n");
    if snapshot.chars().count() > 8000 {
        snapshot.chars().take(8000).collect()
    } else {
        snapshot
    }
}

/// The fresh-context completion verifier prompt.
#[must_use]
pub fn verifier_prompt(instruction: &str, actions_snapshot: &str) -> String {
    format!(
        "You are an independent verifier. Another assistant just claimed the \
         following task is complete. Using ONLY the request and the record of \
         what it actually did, decide whether that claim is correct. Be strict: \
         only say SUCCESS if the work genuinely satisfies the request.\n\n\
         <user_request>\n{}\n</user_request>\n\n\
         <actions_taken>\n{}\n</actions_taken>\n\n\
         <checklist>\n\
         1. Every concrete deliverable the request asked for was actually produced\n\
         2. Outputs/edits match what was asked — nothing missing, no extra or unrequested changes\n\
         3. Tool results show success, not errors or empty output that got ignored\n\
         4. Anything the request said to leave alone was left unchanged\n\
         </checklist>\n\n\
         Reason briefly (2-3 sentences max). Then output EXACTLY one of:\n\
         \x20 VERIFICATION: SUCCESS\n\
         \x20 VERIFICATION: FAIL: <one short sentence per issue, semicolon-separated>\n\
         Output nothing after the VERIFICATION line.",
        instruction.chars().take(4000).collect::<String>(),
        actions_snapshot.chars().take(8000).collect::<String>(),
    )
}

/// Linear-time removal of paired `<think>` blocks (`_strip_think_blocks`).
#[must_use]
pub fn strip_think_blocks(text: &str) -> String {
    let lowered = text.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    while let Some(start) = lowered[pos..].find("<think>") {
        let start = pos + start;
        let Some(end_offset) = lowered[start + 7..].find("</think>") else {
            break;
        };
        out.push_str(&text[pos..start]);
        pos = start + 7 + end_offset + 8;
    }
    out.push_str(&text[pos..]);
    out
}

/// Parse the verifier verdict: an empty list means pass or an unusable answer.
#[must_use]
pub fn verifier_failures(raw: &str) -> Vec<String> {
    let stripped = strip_think_blocks(raw);
    let last = stripped
        .lines()
        .rfind(|line| line.contains("VERIFICATION:"))
        .map(str::trim);
    let Some(last) = last else {
        return Vec::new();
    };
    let Some(reasons) = last.split_once("VERIFICATION: FAIL:") else {
        return Vec::new();
    };
    reasons
        .1
        .trim()
        .split(';')
        .map(str::trim)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned)
        .collect()
}

/// End-of-loop empty response guard (`_empty_response_fallback`).
#[must_use]
pub fn empty_response_fallback(
    full_response: &str,
    round_reasoning: &str,
    has_tool_events: bool,
) -> (String, Option<String>) {
    if !full_response.trim().is_empty() || has_tool_events {
        return (full_response.to_owned(), None);
    }
    if !round_reasoning.trim().is_empty() {
        return (round_reasoning.to_owned(), None);
    }
    let message =
        "The model returned an empty response. Please try again or switch to a different model.";
    (
        message.to_owned(),
        Some(format!("data: {}\n\n", json!({"delta": message}))),
    )
}

/// Plan-mode system directive — a verbatim constant from `agent_loop.py`.
pub const PLAN_MODE_DIRECTIVE: &str = "\
## PLAN MODE — OVERRIDES EVERYTHING ELSE BELOW\n\
You are in PLAN MODE. Your ONLY job this turn is to PROPOSE a plan. You have \
NOT done anything yet. Do NOT claim you created, wrote, ran, sent, or changed \
anything — that would be a lie.\n\
\n\
ABSOLUTE RULE — DO NOT MUTATE ANYTHING. Every write/state-changing tool, \
including the shell (`bash`/`python`), is disabled this turn and will be \
rejected — only read-only tools remain available. Use the read-only tools \
listed below (read files, search code, browse the project, web lookups) to \
ground the plan. If the task is 'write a file', your plan is to DESCRIBE \
writing it — you do NOT write it now.\n\
\n\
OUTPUT: present the plan as a GitHub-style checklist, one concrete step per line:\n\
- [ ] first action you will take once approved\n\
- [ ] next action\n\
Each item = one concrete action (file to create/edit, command to run, side \
effect). Do not execute. Do not end with 'Done' or anything implying the work \
is finished. End your turn with the checklist.";

/// System note pinning an approved plan (`build_active_plan_note`).
#[must_use]
pub fn build_active_plan_note(approved_plan: &str) -> String {
    let trimmed = approved_plan.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    format!(
        "## ACTIVE PLAN (approved — execute this)\n\
         You are executing a plan the user already approved. THE FULL PLAN IS \
         BELOW — it is always provided here every turn. Do NOT say you lost it, \
         and do NOT look for it in tasks, notes, memory, files, or the API; just \
         read it below. Work through it IN ORDER. After finishing each step, call \
         the `update_plan` tool with the full checklist and that step marked \
         `- [x]` so progress stays visible in the user's plan window. If the user \
         asks to change the plan, call `update_plan` with the revised checklist. \
         Do the next unchecked item until all are done. Do not skip, reorder, or \
         invent steps; if a step is genuinely impossible, say so and stop.\n\n\
         Current plan:\n{trimmed}"
    )
}

// ---------------------------------------------------------------------------
// T4362 — interactive foreground gate (interactive_gate.py)
// ---------------------------------------------------------------------------

/// Raw environment strings, supplied by the application: no IO here.
#[derive(Debug, Clone, Copy, Default)]
pub struct GateEnvRaw<'a> {
    /// `BACKGROUND_TASK_FOREGROUND_GATE`.
    pub enabled: Option<&'a str>,
    /// `BACKGROUND_TASK_QUIET_MS`.
    pub quiet_ms: Option<&'a str>,
    /// `BACKGROUND_TASK_MAX_WAIT_SECONDS`.
    pub max_wait_seconds: Option<&'a str>,
    /// `BACKGROUND_TASK_BROWSER_ACTIVE_SECONDS`.
    pub browser_active_seconds: Option<&'a str>,
}

/// Pure gate configuration with Python's defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GateConfig {
    /// Whether the gate applies at all.
    pub enabled: bool,
    /// Required quiet window, milliseconds (default 1500).
    pub quiet_ms: u64,
    /// Maximum wait, milliseconds; zero means wait indefinitely.
    pub max_wait_ms: u64,
    /// How long a browser heartbeat blocks background work (default 45 s).
    pub browser_active_ms: u64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            quiet_ms: 1500,
            max_wait_ms: 0,
            browser_active_ms: 45_000,
        }
    }
}

fn env_flag(raw: Option<&str>, default: bool) -> bool {
    raw.map_or(default, |value| {
        !matches!(
            value.trim().to_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "env values are clamped non-negative and bounded to a practical wait window"
)]
fn env_millis(raw: Option<&str>, default: f64, seconds: bool) -> u64 {
    let scale = if seconds { 1000.0 } else { 1.0 };
    (raw.and_then(|value| value.parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .unwrap_or(default)
        .max(0.0)
        * scale)
        .round() as u64
}

impl GateConfig {
    /// Resolve configuration from supplied env strings.
    #[must_use]
    pub fn from_raw(raw: GateEnvRaw<'_>) -> Self {
        let defaults = Self::default();
        Self {
            enabled: env_flag(raw.enabled, defaults.enabled),
            quiet_ms: env_millis(raw.quiet_ms, 1500.0, false),
            max_wait_ms: env_millis(raw.max_wait_seconds, 0.0, true),
            browser_active_ms: env_millis(raw.browser_active_seconds, 45.0, true),
        }
    }
}

/// Paths that never count as foreground traffic.
pub const PASSIVE_EXACT_PATHS: &[&str] = &[
    "/api/activity/heartbeat",
    "/api/client-perf",
    "/api/tasks/notifications",
    "/api/tasks/runs/recent",
    "/api/research/active",
    "/api/email/urgency-state",
    "/api/email/unread-state",
];

/// Passive path families that never count as foreground traffic.
pub const PASSIVE_PREFIXES: &[&str] = &["/api/chat/stream_status", "/api/health", "/api/prefs"];

/// Probe decision for one HTTP request (`should_track_interactive_request`).
#[must_use]
pub fn should_track_interactive_request(config: GateConfig, path: &str, method: &str) -> bool {
    if !config.enabled
        || method.eq_ignore_ascii_case("OPTIONS")
        || PASSIVE_EXACT_PATHS.contains(&path)
        || PASSIVE_PREFIXES
            .iter()
            .any(|prefix| path.starts_with(prefix))
    {
        return false;
    }
    true
}

/// Observed foreground state at a supplied instant (no clock reads).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ForegroundState {
    /// In-flight tracked requests.
    pub active_requests: u32,
    /// Timestamp of the last tracked request start or finish, milliseconds.
    pub last_activity_ms: Option<u64>,
    /// Timestamp of the last authenticated browser heartbeat, milliseconds.
    pub last_browser_activity_ms: Option<u64>,
    /// A detached chat/agent SSE stream is still running.
    pub active_chat_stream: bool,
    /// An agent run is still `running`.
    pub running_agent_run: bool,
}

impl ForegroundState {
    fn browser_active(&self, config: GateConfig, now_ms: u64) -> bool {
        let Some(last) = self.last_browser_activity_ms else {
            return false;
        };
        config.browser_active_ms > 0
            && last > 0
            && now_ms.saturating_sub(last) < config.browser_active_ms
    }
}

/// Foreground probe (`has_foreground_activity`).
#[must_use]
pub fn has_foreground_activity(config: GateConfig, state: ForegroundState, now_ms: u64) -> bool {
    if !config.enabled {
        return false;
    }
    if state.active_requests > 0
        || state
            .last_activity_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < config.quiet_ms)
        || state.browser_active(config, now_ms)
        || state.active_chat_stream
        || state.running_agent_run
    {
        return true;
    }
    false
}

/// Outcome of one quiet-wait poll iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitDecision {
    /// Background work may start now.
    Quiet,
    /// Wait this many milliseconds and poll again.
    Wait {
        /// Milliseconds until the next poll.
        timeout_ms: u64,
    },
    /// `BACKGROUND_TASK_MAX_WAIT_SECONDS` elapsed while still busy.
    DeadlineExceeded,
}

/// One iteration of `wait_for_interactive_quiet`, without sleeping.
///
/// `start_ms` is the instant the wait began; the deadline is inclusive of the
/// configured maximum, as in Python. The caller owns the timer and condition
/// variable.
#[must_use]
pub fn wait_for_interactive_quiet(
    config: GateConfig,
    state: ForegroundState,
    now_ms: u64,
    start_ms: u64,
) -> WaitDecision {
    if !config.enabled {
        return WaitDecision::Quiet;
    }
    let elapsed = now_ms.saturating_sub(state.last_activity_ms.unwrap_or(0));
    let quiet_remaining = config.quiet_ms.saturating_sub(elapsed);
    let busy = state.active_requests > 0
        || state.active_chat_stream
        || state.browser_active(config, now_ms);
    if state.active_requests == 0
        && quiet_remaining == 0
        && !state.active_chat_stream
        && !state.browser_active(config, now_ms)
    {
        return WaitDecision::Quiet;
    }
    let mut timeout_ms = if busy {
        250
    } else {
        quiet_remaining.clamp(50, 500)
    };
    if config.max_wait_ms > 0 {
        let remaining = config
            .max_wait_ms
            .saturating_sub(now_ms.saturating_sub(start_ms));
        if remaining == 0 {
            return WaitDecision::DeadlineExceeded;
        }
        timeout_ms = timeout_ms.min(remaining);
    }
    WaitDecision::Wait { timeout_ms }
}

/// Browser-heartbeat stop decision (`maybe_stop_background_tasks_for_heartbeat`).
#[must_use]
pub fn should_stop_background_for_heartbeat(config: GateConfig) -> bool {
    config.enabled
}
