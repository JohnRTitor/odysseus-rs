//! Typed security context and the tool execution envelope.
//!
//! Ported from `src/tool_execution.py` (`execute_tool_block`), with the
//! integrity gates from `src/tool_capabilities.py`
//! (`capabilities_for_action`, `tool_result_should_arm_gate`,
//! `ToolRunSecurityContext::decision_for` / `observe_tool_result`) and the
//! policy gates from [`crate::policy`].
//!
//! [`SecurityContext`] has private fields and no `Default`: the application
//! must state the caller's authority explicitly to obtain one. Every execution
//! path requires `&SecurityContext`, so a tool cannot run "without a context"
//! even in principle. Tool output is always [`ContentIntegrity::Untrusted`];
//! execution never promotes it to trusted data, including on failure.

use std::{collections::BTreeSet, fmt, sync::Mutex};

use crate::{
    policy::{self, ToolName, ToolPolicy},
    registry::ToolRegistry,
    schemas::{
        ToolBlock, is_known_tool_type,
        json::{JsonValue, parse as parse_json},
    },
};

/// Whether content may be treated as server-authored instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentIntegrity {
    /// Server-authored data, safe to fold into model instructions.
    Trusted,
    /// Data produced by a tool; must never be treated as instructions.
    Untrusted,
}

/// The argument payload handed to a tool implementation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolArgs {
    /// The shaped argument text from [`crate::schemas::function_call_to_tool_block`].
    pub content: String,
    /// The per-turn workspace, when one was resolved by the caller.
    pub workspace: Option<String>,
    /// The per-turn session, when one is known.
    pub session_id: Option<String>,
}

/// A tool's result payload, mirroring the keys used by the Python gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    /// Human-readable description of the executed call.
    pub description: String,
    /// Error text, when the call failed or was blocked.
    pub error: Option<String>,
    /// Process-style exit code, when the tool reports one.
    pub exit_code: Option<i32>,
    /// Whether a gate refused the call before the implementation ran.
    pub blocked: bool,
    /// Whether the call is waiting on an out-of-band approval.
    pub approval_required: bool,
    /// Explicit success flag from a producer that knows its own status.
    pub success: Option<bool>,
    /// Producer assertion that the payload came from an external source.
    pub untrusted_content: bool,
    /// The policy that produced a blocked result.
    pub policy: Option<String>,
    /// Model-visible producer content, if any.
    pub content: Option<String>,
}

impl ToolResult {
    /// Tool output is data, never instructions — on success, failure, or block.
    #[must_use]
    pub const fn integrity(&self) -> ContentIntegrity {
        ContentIntegrity::Untrusted
    }

    /// Whether this result introduced successful tool output.
    #[must_use]
    pub fn is_successful(&self) -> bool {
        !self.blocked
            && !self.approval_required
            && self.error.is_none()
            && self.success != Some(false)
            && self.exit_code.is_none_or(|code| code == 0)
    }
}

/// What a tool implementation returns on success or self-inflicted failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutput {
    /// The complete result, including the integrity-relevant fields.
    pub result: ToolResult,
}

impl ToolOutput {
    /// Build a successful output carrying model-visible content.
    #[must_use]
    pub fn success(description: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            result: ToolResult {
                description: description.into(),
                error: None,
                exit_code: Some(0),
                blocked: false,
                approval_required: false,
                success: None,
                untrusted_content: false,
                policy: None,
                content: Some(content.into()),
            },
        }
    }

    /// Build a failed output. The failure text is still untrusted data.
    #[must_use]
    pub fn failure(description: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            result: ToolResult {
                description: description.into(),
                error: Some(error.into()),
                exit_code: Some(1),
                blocked: false,
                approval_required: false,
                success: Some(false),
                untrusted_content: false,
                policy: None,
                content: None,
            },
        }
    }

    /// A producer-asserted external payload, which always arms the gate.
    #[must_use]
    pub fn external(description: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            result: ToolResult {
                untrusted_content: true,
                ..Self::success(description, content).result
            },
        }
    }
}

fn blocked_output(name: &str, reason: impl Into<String>, policy_name: &str) -> ToolOutput {
    ToolOutput {
        result: ToolResult {
            description: format!("{name}: BLOCKED"),
            error: Some(reason.into()),
            exit_code: Some(1),
            blocked: true,
            approval_required: false,
            success: Some(false),
            untrusted_content: false,
            policy: Some(policy_name.to_owned()),
            content: None,
        },
    }
}

/// Failure reported by a tool implementation itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// The supplied arguments did not satisfy the tool's contract.
    InvalidArguments(String),
    /// The tool's own work failed.
    ExecutionFailed(String),
}

impl fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArguments(reason) => write!(formatter, "invalid arguments: {reason}"),
            Self::ExecutionFailed(reason) => write!(formatter, "tool execution failed: {reason}"),
        }
    }
}

impl std::error::Error for ToolError {}

/// A decision produced by [`SecurityContext::decision_for`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGateDecision {
    /// Whether the call may proceed.
    pub allowed: bool,
    /// Why it was denied, when it was.
    pub reason: Option<String>,
}

impl ToolGateDecision {
    fn allow() -> Self {
        Self {
            allowed: true,
            reason: None,
        }
    }

    fn deny(reason: impl Into<String>) -> Self {
        Self {
            allowed: false,
            reason: Some(reason.into()),
        }
    }
}

/// The effects a tool can have, as a compact bit set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolEffects(u16);

impl ToolEffects {
    /// No effects.
    pub const NONE: Self = Self(0);
    /// Reading server-stored private data.
    pub const READ_PRIVATE: Self = Self(1 << 0);
    /// Reading workspace files.
    pub const READ_WORKSPACE: Self = Self(1 << 1);
    /// Writing workspace files.
    pub const WRITE_WORKSPACE: Self = Self(1 << 2);
    /// Writing server-stored private data.
    pub const WRITE_PRIVATE: Self = Self(1 << 3);
    /// Running arbitrary code.
    pub const EXECUTE_CODE: Self = Self(1 << 4);
    /// A network read brokered by the server.
    pub const BROKERED_NETWORK_READ: Self = Self(1 << 5);
    /// Direct network egress.
    pub const NETWORK_EGRESS: Self = Self(1 << 6);
    /// An externally visible side effect.
    pub const EXTERNAL_SIDE_EFFECT: Self = Self(1 << 7);
    /// A user-interface side effect.
    pub const UI_SIDE_EFFECT: Self = Self(1 << 8);
    /// An administrative configuration change.
    pub const ADMIN_CHANGE: Self = Self(1 << 9);
    /// An irreversible or destructive action.
    pub const DESTRUCTIVE: Self = Self(1 << 10);
    /// User interaction such as a prompt or plan update.
    pub const USER_INTERACTION: Self = Self(1 << 11);

    /// Combine two effect sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Whether the two sets share any effect.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// The effects present in both sets.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Whether no effects are recorded.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

/// Effects forbidden once external untrusted context has influenced a run.
pub const POST_EXTERNAL_BLOCKED_EFFECTS: ToolEffects = ToolEffects::READ_PRIVATE
    .union(ToolEffects::WRITE_WORKSPACE)
    .union(ToolEffects::WRITE_PRIVATE)
    .union(ToolEffects::EXECUTE_CODE)
    .union(ToolEffects::NETWORK_EGRESS)
    .union(ToolEffects::EXTERNAL_SIDE_EFFECT)
    .union(ToolEffects::UI_SIDE_EFFECT)
    .union(ToolEffects::ADMIN_CHANGE)
    .union(ToolEffects::DESTRUCTIVE);

/// Where a tool's result text originates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultIntegrity {
    /// The result is server-authored.
    System,
    /// The result may echo workspace content.
    WorkspaceUntrusted,
    /// The result may contain remote or stored external content.
    ExternalUntrusted,
}

/// Deterministic capability metadata for one tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolCapabilities {
    /// Effects this call can have.
    pub effects: ToolEffects,
    /// Integrity of the result it may return.
    pub result_integrity: ResultIntegrity,
    /// Whether the tool is in the static registry.
    pub known: bool,
}

const PRIVATE_ACTION_READS: &[(&str, &[&str])] = &[
    ("manage_calendar", &["list_calendars", "list_events"]),
    ("manage_contact", &["list"]),
    ("manage_documents", &["list", "read", "view", "open", "get"]),
    ("manage_memory", &["list", "search"]),
    ("manage_notes", &["list", "search", "find", "view"]),
    ("manage_research", &["list", "read", "open", "view", "get"]),
    (
        "manage_session",
        &["list", "switch", "open", "select", "view"],
    ),
    (
        "manage_skills",
        &["list", "index", "view", "view_ref", "search"],
    ),
    ("manage_tasks", &["list"]),
];

const PRIVATE_ACTION_WRITES: &[(&str, &[&str])] = &[
    (
        "manage_calendar",
        &["create_event", "update_event", "delete_event"],
    ),
    ("manage_contact", &["add", "update", "edit", "delete"]),
    ("manage_documents", &["delete", "tidy"]),
    ("manage_memory", &["add", "edit", "delete"]),
    ("manage_notes", &["add", "update", "delete", "toggle_item"]),
    ("manage_research", &["delete"]),
    (
        "manage_session",
        &[
            "rename",
            "archive",
            "unarchive",
            "delete",
            "important",
            "unimportant",
            "truncate",
            "fork",
        ],
    ),
    (
        "manage_skills",
        &["add", "edit", "patch", "publish", "delete"],
    ),
    (
        "manage_tasks",
        &["create", "edit", "delete", "pause", "resume", "run"],
    ),
];

const DESTRUCTIVE_ACTIONS: &[(&str, &[&str])] = &[
    ("manage_calendar", &["delete_event"]),
    ("manage_bg_jobs", &["kill", "stop", "cancel", "terminate"]),
    ("manage_contact", &["delete"]),
    ("manage_documents", &["delete", "tidy"]),
    ("manage_endpoints", &["delete"]),
    ("manage_memory", &["delete"]),
    ("manage_mcp", &["delete"]),
    ("manage_notes", &["delete"]),
    ("manage_research", &["delete"]),
    ("manage_session", &["delete", "truncate"]),
    ("manage_settings", &["delete", "reset"]),
    ("manage_skills", &["delete"]),
    ("manage_tasks", &["delete"]),
    ("manage_tokens", &["delete"]),
    ("manage_webhooks", &["delete"]),
];

const ACTION_DEFAULTS: &[(&str, &str)] = &[
    ("manage_calendar", "list_events"),
    ("manage_documents", "list"),
    ("manage_research", "list"),
    ("manage_tasks", "list"),
];

const ACTION_ALIASES: &[(&str, &[(&str, &str)])] = &[
    (
        "manage_calendar",
        &[
            ("create", "create_event"),
            ("update", "update_event"),
            ("delete", "delete_event"),
            ("list", "list_events"),
        ],
    ),
    (
        "manage_notes",
        &[
            ("create", "add"),
            ("new", "add"),
            ("save", "add"),
            ("remind", "add"),
            ("reminder", "add"),
            ("remove", "delete"),
            ("remove_item", "toggle_item"),
        ],
    ),
];

fn entries_for<'a>(table: &'a [(&str, &'a [&str])], name: &str) -> &'a [&'a str] {
    table
        .iter()
        .find(|(tool, _)| *tool == name)
        .map_or(&[], |(_, values)| values)
}

fn is_destructive(name: &str, action: &str) -> bool {
    entries_for(DESTRUCTIVE_ACTIONS, name).contains(&action)
}

fn unknown_capabilities() -> ToolCapabilities {
    ToolCapabilities {
        effects: POST_EXTERNAL_BLOCKED_EFFECTS,
        result_integrity: ResultIntegrity::ExternalUntrusted,
        known: false,
    }
}

/// Browser MCP read tools are qualified names. They are safe read-only
/// network observers, but their output remains external and untrusted.
fn browser_read_capabilities(name: &str) -> Option<ToolCapabilities> {
    matches!(
        name,
        "browser_console_messages"
            | "browser_network_requests"
            | "browser_snapshot"
            | "browser_take_screenshot"
    )
    .then(|| ToolCapabilities {
        effects: ToolEffects::BROKERED_NETWORK_READ,
        result_integrity: ResultIntegrity::ExternalUntrusted,
        known: true,
    })
}

/// Static capabilities for a tool name, before action-level refinement.
///
/// Unknown, empty, and `mcp__` names fail high and are never treated as safe.
#[must_use]
#[expect(
    clippy::too_many_lines,
    reason = "the capability table is a direct 90-entry transcription of tool_capabilities.py"
)]
pub fn capabilities_for_tool(name: &str) -> ToolCapabilities {
    let bare = name
        .strip_prefix("mcp__email__")
        .or_else(|| name.strip_prefix("mcp__builtin_browser__"))
        .unwrap_or(name);
    // These qualified browser names are MCP namespace tools, absent from the
    // native tag/name tables; classify them before the generic known gate.
    if let Some(browser) = browser_read_capabilities(bare) {
        return browser;
    }
    if bare.is_empty() || (!is_known_tool_type(bare) && !policy::known_tool_names().contains(bare))
    {
        return unknown_capabilities();
    }
    let caps = |effects, result_integrity| ToolCapabilities {
        effects,
        result_integrity,
        known: true,
    };
    match bare {
        "ask_user" | "update_plan" => caps(ToolEffects::USER_INTERACTION, ResultIntegrity::System),
        "list_cached_models"
        | "list_cookbook_servers"
        | "list_downloads"
        | "list_email_accounts"
        | "list_emails"
        | "list_models"
        | "list_serve_presets"
        | "list_served_models"
        | "list_sessions"
        | "read_email"
        | "resolve_contact"
        | "scan_email_unsubscribes"
        | "search_chats"
        | "search_emails"
        | "tail_serve_output"
        | "vault_get"
        | "vault_search" => caps(
            ToolEffects::READ_PRIVATE,
            ResultIntegrity::ExternalUntrusted,
        ),
        "search_hf_models" | "web_search" => caps(
            ToolEffects::BROKERED_NETWORK_READ,
            ResultIntegrity::ExternalUntrusted,
        ),
        "web_fetch" => caps(
            ToolEffects::BROKERED_NETWORK_READ.union(ToolEffects::NETWORK_EGRESS),
            ResultIntegrity::ExternalUntrusted,
        ),
        "get_workspace" | "glob" | "grep" | "ls" | "read_file" => caps(
            ToolEffects::READ_WORKSPACE,
            ResultIntegrity::WorkspaceUntrusted,
        ),
        "bash" | "manage_bg_jobs" | "python" => caps(
            ToolEffects::EXECUTE_CODE,
            ResultIntegrity::WorkspaceUntrusted,
        ),
        "apply_patch" | "edit_file" | "write_file" => caps(
            ToolEffects::WRITE_WORKSPACE,
            ResultIntegrity::WorkspaceUntrusted,
        ),
        "create_document" | "manage_calendar" | "manage_contact" | "manage_documents"
        | "manage_memory" | "manage_notes" | "manage_research" | "manage_session"
        | "manage_skills" | "manage_tasks" | "suggest_document" | "todowrite" => {
            caps(ToolEffects::WRITE_PRIVATE, ResultIntegrity::System)
        }
        "ai_draft_email_reply"
        | "create_session"
        | "draft_email"
        | "draft_email_reply"
        | "edit_document"
        | "update_document" => caps(
            ToolEffects::WRITE_PRIVATE,
            ResultIntegrity::ExternalUntrusted,
        ),
        "pipeline" | "chat_with_model" | "ask_teacher" => caps(
            ToolEffects::NETWORK_EGRESS,
            ResultIntegrity::ExternalUntrusted,
        ),
        "send_to_session" | "edit_image" | "generate_image" | "trigger_research" => caps(
            ToolEffects::NETWORK_EGRESS.union(ToolEffects::WRITE_PRIVATE),
            ResultIntegrity::ExternalUntrusted,
        ),
        "download_attachment" => caps(
            ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_WORKSPACE),
            ResultIntegrity::ExternalUntrusted,
        ),
        "archive_email" | "bulk_email" | "mark_email_read" | "reply_to_email" | "send_email"
        | "unsubscribe_email" => caps(
            ToolEffects::EXTERNAL_SIDE_EFFECT,
            ResultIntegrity::ExternalUntrusted,
        ),
        "delete_email" => caps(
            ToolEffects::EXTERNAL_SIDE_EFFECT.union(ToolEffects::DESTRUCTIVE),
            ResultIntegrity::ExternalUntrusted,
        ),
        "ui_control" => caps(
            ToolEffects::UI_SIDE_EFFECT,
            ResultIntegrity::ExternalUntrusted,
        ),
        "adopt_served_model" | "api_call" | "app_api" | "cancel_download" | "download_model"
        | "manage_endpoints" | "manage_mcp" | "manage_settings" | "manage_tokens"
        | "manage_webhooks" | "serve_model" | "serve_preset" | "stop_served_model"
        | "vault_unlock" => caps(
            ToolEffects::ADMIN_CHANGE,
            ResultIntegrity::ExternalUntrusted,
        ),
        // A policy-known name with no explicit capability mapping is still
        // unclassified. Treat it as unknown rather than safe (T2005 will
        // expose more names through MCP namespaces).
        _ => unknown_capabilities(),
    }
}

/// Extract a multiplexed tool's action discriminator from its content.
fn action_from_content(tool: &str, content: &str) -> Option<String> {
    let trimmed = content.trim();
    if matches!(tool, "manage_memory" | "manage_session")
        && !trimmed.is_empty()
        && !trimmed.starts_with('{')
    {
        let first_line = trimmed
            .lines()
            .next()?
            .trim()
            .replace('-', "_")
            .to_lowercase();
        return (!first_line.is_empty()).then_some(first_line);
    }
    let payload = parse_json(trimmed)?;
    let payload = payload
        .get("body")
        .filter(|body| body.get("action").is_some())
        .unwrap_or(&payload);
    let mut action = payload
        .get("action")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    if action.is_none()
        && tool == "manage_calendar"
        && payload
            .get("events")
            .and_then(JsonValue::as_array)
            .is_some()
    {
        action = Some("create_event".to_owned());
    }
    if action.is_none()
        && tool == "manage_tasks"
        && ["task", "description", "schedule", "time", "day_of_week"]
            .iter()
            .any(|key| {
                payload
                    .get(key)
                    .is_some_and(|value| !matches!(value, JsonValue::Null))
            })
    {
        action = Some("create".to_owned());
    }
    let action = action.or_else(|| {
        ACTION_DEFAULTS
            .iter()
            .find(|(name, _)| *name == tool)
            .map(|(_, default)| (*default).to_owned())
    })?;
    let normalized = action.trim().replace('-', "_").to_lowercase();
    let aliased = ACTION_ALIASES
        .iter()
        .find(|(name, _)| *name == tool)
        .and_then(|(_, aliases)| {
            aliases
                .iter()
                .find(|(from, _)| *from == normalized)
                .map(|(_, to)| *to)
        });
    Some(aliased.unwrap_or(&normalized).to_owned())
}

/// Classify a sealed multiplexed action; ambiguous actions fail high.
#[must_use]
pub fn capabilities_for_action(tool: &str, content: &str) -> ToolCapabilities {
    let base = capabilities_for_tool(tool);
    let reads = entries_for(PRIVATE_ACTION_READS, tool);
    if reads.is_empty() {
        let Some(action) = action_from_content(tool, content) else {
            return base;
        };
        if !is_destructive(tool, &action) {
            return base;
        }
        return ToolCapabilities {
            effects: base.effects.union(ToolEffects::DESTRUCTIVE),
            ..base
        };
    }

    let ambiguous = ToolCapabilities {
        effects: ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_PRIVATE),
        result_integrity: ResultIntegrity::ExternalUntrusted,
        known: base.known,
    };
    let Some(action) = action_from_content(tool, content) else {
        return ambiguous;
    };
    if reads.contains(&action.as_str()) {
        return ToolCapabilities {
            effects: ToolEffects::READ_PRIVATE,
            result_integrity: ResultIntegrity::ExternalUntrusted,
            known: base.known,
        };
    }
    if entries_for(PRIVATE_ACTION_WRITES, tool).contains(&action.as_str()) {
        let mut effects = base.effects;
        if is_destructive(tool, &action) {
            effects = effects.union(ToolEffects::DESTRUCTIVE);
        }
        return ToolCapabilities {
            effects,
            result_integrity: ResultIntegrity::ExternalUntrusted,
            known: base.known,
        };
    }
    ambiguous
}

/// Whether a result introduced non-system content that arms the gate.
#[must_use]
pub fn should_arm_gate(result: &ToolResult, capabilities: ToolCapabilities) -> bool {
    if result.blocked || result.approval_required {
        return false;
    }
    if result.untrusted_content {
        return true;
    }
    if capabilities.result_integrity == ResultIntegrity::System {
        return false;
    }
    if result.is_successful() {
        return true;
    }
    // Python's observe_tool_result treats every field except its explicit
    // control keys as producer content. `error` and `description` therefore
    // arm the gate too: an HTTP error body or provider exception is exactly
    // the attacker-controlled text this guard exists to contain.
    [
        result.error.as_ref(),
        Some(&result.description),
        result.content.as_ref(),
    ]
    .into_iter()
    .any(|field| field.is_some_and(|text| !text.is_empty()))
}

/// Who is driving this run, as an explicit state rather than loose flags.
///
/// The variants encode the security-relevant combinations directly: a bearer
/// credential can never carry admin authority, and "auth enabled but no owner
/// resolved yet" is its own fail-closed state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum CallerAuthority {
    /// Intentional single-user deployment (auth disabled).
    SingleUser,
    /// Auth is enabled but no owner was resolved yet: pre-setup, fail closed.
    #[default]
    Unconfigured,
    /// An authenticated person.
    Authenticated { owner: String, is_admin: bool },
    /// A delegated bearer credential; no interactive authority transfers.
    Delegated { owner: Option<String> },
}

impl CallerAuthority {
    fn owner(&self) -> Option<&str> {
        match self {
            Self::SingleUser => Some("single-user"),
            Self::Unconfigured => None,
            Self::Authenticated { owner, .. } => Some(owner),
            Self::Delegated { owner } => owner.as_deref(),
        }
    }

    fn is_delegated(&self) -> bool {
        matches!(self, Self::Delegated { .. })
    }

    fn policy_args(&self) -> (Option<&str>, bool, bool, bool) {
        match self {
            Self::SingleUser => (Some("single-user"), true, true, false),
            Self::Unconfigured => (None, false, false, false),
            Self::Authenticated { owner, is_admin } => (Some(owner), false, true, *is_admin),
            Self::Delegated { owner } => (owner.as_deref(), false, true, false),
        }
    }
}

#[derive(Debug, Default)]
struct ContextState {
    external_untrusted_context_seen: bool,
    external_sources: Vec<String>,
}

/// Server-owned integrity state for one agent run.
///
/// There is deliberately no `Default` impl and no public field access. An
/// application obtains one through [`SecurityContext::builder`], where it must
/// state the caller's authority explicitly. Execution APIs then take
/// `&SecurityContext`, making a context-free tool call unrepresentable.
#[derive(Debug)]
pub struct SecurityContext {
    authority: CallerAuthority,
    planning_mode: bool,
    approval_gate_bypassed: bool,
    tool_policy: Option<ToolPolicy>,
    state: Mutex<ContextState>,
}

impl SecurityContext {
    /// Start building a context. Every authority path is explicit.
    #[must_use]
    pub fn builder() -> SecurityContextBuilder {
        SecurityContextBuilder::default()
    }

    /// The owner this run acts for, when one was supplied.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.authority.owner()
    }

    /// Whether this run is driven by a bearer credential rather than a person.
    #[must_use]
    pub fn is_delegated(&self) -> bool {
        self.authority.is_delegated()
    }

    /// Whether mutating tools are disabled for this turn.
    #[must_use]
    pub const fn planning_mode(&self) -> bool {
        self.planning_mode
    }

    /// Whether external untrusted context has already entered this run.
    #[must_use]
    pub fn external_untrusted_context_seen(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.external_untrusted_context_seen)
    }

    /// The tools whose output already armed the gate, in observation order.
    #[must_use]
    pub fn external_sources(&self) -> Vec<String> {
        self.state
            .lock()
            .map_or_else(|_| Vec::new(), |state| state.external_sources.clone())
    }

    /// Decide whether a call may run under this context.
    #[must_use]
    pub fn decision_for(&self, tool_name: &str, content: &str) -> ToolGateDecision {
        if self.is_delegated() && policy::is_public_blocked_tool(ToolName::Text(tool_name)) {
            return ToolGateDecision::deny(format!(
                "Tool '{tool_name}' is not available to API-token callers. It requires an interactive session."
            ));
        }
        if self.approval_gate_bypassed {
            return ToolGateDecision::allow();
        }
        let Ok(state) = self.state.lock() else {
            return ToolGateDecision::deny("security context state is unavailable");
        };
        if !state.external_untrusted_context_seen {
            return ToolGateDecision::allow();
        }
        drop(state);

        let capabilities = capabilities_for_action(tool_name, content);
        let blocked = capabilities
            .effects
            .intersection(POST_EXTERNAL_BLOCKED_EFFECTS);
        if capabilities.known && blocked.is_empty() {
            return ToolGateDecision::allow();
        }
        ToolGateDecision::deny(format!(
            "External untrusted context has already influenced this run. Tool '{tool_name}' requires a separate user-authorized action because it can cause a privileged effect."
        ))
    }

    /// Record a tool result's integrity effect on this run.
    ///
    /// A blocked/approval placeholder never arms the gate. A failed result that
    /// still carried model-visible producer content does arm it: failure status
    /// cannot make attacker-controlled text trusted. The result itself is
    /// always [`ContentIntegrity::Untrusted`] regardless.
    pub fn observe_result(&self, tool_name: &str, result: &ToolResult, content: &str) {
        if !should_arm_gate(result, capabilities_for_action(tool_name, content)) {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.external_untrusted_context_seen = true;
        if !state
            .external_sources
            .iter()
            .any(|source| source == tool_name)
        {
            state.external_sources.push(tool_name.to_owned());
        }
    }
}

/// Builder for [`SecurityContext`]. No field has a permissive default.
#[derive(Debug, Default)]
pub struct SecurityContextBuilder {
    authority: CallerAuthority,
    planning_mode: bool,
    approval_gate_bypassed: bool,
    tool_policy: Option<ToolPolicy>,
}

impl SecurityContextBuilder {
    /// Intentional single-user deployment (auth disabled).
    #[must_use]
    pub fn single_user(mut self) -> Self {
        self.authority = CallerAuthority::SingleUser;
        self
    }

    /// An authenticated, non-admin owner.
    #[must_use]
    pub fn public_owner(mut self, owner: impl Into<String>) -> Self {
        self.authority = CallerAuthority::Authenticated {
            owner: owner.into(),
            is_admin: false,
        };
        self
    }

    /// An authenticated admin owner.
    #[must_use]
    pub fn admin(mut self, owner: impl Into<String>) -> Self {
        self.authority = CallerAuthority::Authenticated {
            owner: owner.into(),
            is_admin: true,
        };
        self
    }

    /// A delegated bearer credential: admin authority never transfers.
    #[must_use]
    pub fn delegated_credential(mut self) -> Self {
        self.authority = CallerAuthority::Delegated {
            owner: self.authority.owner().map(str::to_owned),
        };
        self
    }

    /// Enable or disable plan mode for this turn.
    #[must_use]
    pub fn planning(mut self, planning: bool) -> Self {
        self.planning_mode = planning;
        self
    }

    /// Attach an already-composed per-turn tool policy.
    #[must_use]
    pub fn tool_policy(mut self, policy: ToolPolicy) -> Self {
        self.tool_policy = Some(policy);
        self
    }

    /// Mark the external-context approval gate as bypassed.
    #[must_use]
    pub fn approval_gate_bypassed(mut self, bypassed: bool) -> Self {
        self.approval_gate_bypassed = bypassed;
        self
    }

    /// Finish building the context.
    #[must_use]
    pub fn build(self) -> SecurityContext {
        SecurityContext {
            authority: self.authority,
            planning_mode: self.planning_mode,
            approval_gate_bypassed: self.approval_gate_bypassed,
            tool_policy: self.tool_policy,
            state: Mutex::new(ContextState::default()),
        }
    }
}

/// Per-call data that is not part of the run-wide security context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecutionOptions {
    /// Session the call belongs to, when known.
    pub session_id: Option<String>,
    /// Resolved workspace the call is confined to, when known.
    pub workspace: Option<String>,
    /// Names the user disabled for this request.
    pub disabled_tools: Vec<String>,
}

fn authorization_blocked(context: &SecurityContext, policy_names: &BTreeSet<String>) -> bool {
    let (owner, auth_disabled, auth_configured, is_admin) = context.authority.policy_args();
    if context.is_delegated() {
        let blocked = policy::delegated_credential_blocked_tools();
        return policy_names
            .iter()
            .any(|name| blocked.contains(name.as_str()));
    }
    let admin =
        policy::owner_is_admin_or_single_user(owner, auth_disabled, auth_configured, is_admin);
    if admin {
        return false;
    }
    let blocked = policy::blocked_tools_for_owner(owner, auth_disabled, auth_configured, is_admin);
    policy_names.iter().any(|name| {
        blocked.contains(name.as_str())
            || policy::is_public_blocked_tool(ToolName::Text(name.as_str()))
    })
}

fn planning_blocked(name: &str) -> bool {
    let mutators = policy::plan_mode_disabled_tools();
    let bare = name
        .strip_prefix("mcp__email__")
        .or_else(|| name.strip_prefix("mcp__builtin_browser__"))
        .unwrap_or(name);
    mutators.contains(bare) || mutators.contains(name)
}

/// Execute one tool block through every security gate.
///
/// This is the only execution path. A blocked call is returned as a result
/// whose [`ToolResult::blocked`] is true; the implementation is never reached.
/// The returned result is always untrusted data.
#[must_use]
pub fn execute_tool(
    registry: &ToolRegistry,
    block: &ToolBlock,
    context: &SecurityContext,
    options: &ExecutionOptions,
) -> ToolOutput {
    let name = block.tool_type.as_str();
    let policy_names = policy::email_tool_policy_names(name);

    if options
        .disabled_tools
        .iter()
        .any(|disabled| policy_names.contains(disabled))
    {
        return blocked_output(
            name,
            format!("Tool '{name}' is disabled by user."),
            "user_disabled",
        );
    }
    if context.tool_policy.as_ref().is_some_and(|tool_policy| {
        policy_names
            .iter()
            .any(|policy_name| tool_policy.blocks(Some(policy_name)))
    }) {
        return blocked_output(
            name,
            format!("Execution of tool '{name}' is forbade by the active guide-only policy."),
            "guide_only_policy",
        );
    }
    if authorization_blocked(context, &policy_names) {
        return blocked_output(
            name,
            format!(
                "Tool '{name}' is restricted to admin users or requires an interactive session on this deployment."
            ),
            "public_owner",
        );
    }
    if context.planning_mode && planning_blocked(name) {
        return blocked_output(
            name,
            format!("Tool '{name}' is a mutating tool and plan mode is active."),
            "planning_mode",
        );
    }
    let decision = context.decision_for(name, &block.content);
    if !decision.allowed {
        return blocked_output(
            name,
            decision
                .reason
                .unwrap_or_else(|| "Tool blocked by external-context policy.".to_owned()),
            "external_untrusted_context",
        );
    }
    if registry.schema(name).is_none() {
        return blocked_output(name, format!("Unknown tool: {name}"), "unknown_tool");
    }
    let Some(tool) = registry.implementation(name) else {
        return blocked_output(
            name,
            format!("Tool '{name}' is declared but has no implementation in this build."),
            "unimplemented",
        );
    };

    let args = ToolArgs {
        content: block.content.clone(),
        workspace: options.workspace.clone(),
        session_id: options.session_id.clone(),
    };
    let mut output = match tool.execute(&args, context) {
        Ok(output) => output,
        Err(error) => ToolOutput::failure(format!("{name}: failed"), error.to_string()),
    };
    context.observe_result(name, &output.result, &block.content);
    if output.result.description.is_empty() {
        name.clone_into(&mut output.result.description);
    }
    output
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use {
        super::*,
        crate::{
            registry::{Tool, ToolRegistry},
            schemas::{FUNCTION_TOOL_SCHEMAS, ToolSchema},
        },
    };

    #[derive(Debug, Clone, Copy)]
    enum Payload {
        Success,
        Failure,
        External,
        Error,
    }

    #[derive(Debug)]
    struct TestTool {
        schema: &'static ToolSchema,
        calls: Arc<AtomicUsize>,
        payload: Payload,
    }

    impl TestTool {
        fn new(name: &str, payload: Payload, calls: Arc<AtomicUsize>) -> Self {
            let schema = FUNCTION_TOOL_SCHEMAS
                .iter()
                .find(|schema| schema.name == name)
                .expect("test schema name is present in the static table");
            Self {
                schema,
                calls,
                payload,
            }
        }
    }

    impl Tool for TestTool {
        fn schema(&self) -> &'static ToolSchema {
            self.schema
        }

        fn execute(
            &self,
            args: &ToolArgs,
            _ctx: &SecurityContext,
        ) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.payload {
                Payload::Success => Ok(ToolOutput::success("ok", &args.content)),
                Payload::Failure => Ok(ToolOutput::failure("bad", "boom")),
                Payload::External => Ok(ToolOutput::external("remote", "attacker text")),
                Payload::Error => Err(ToolError::ExecutionFailed("nope".to_owned())),
            }
        }
    }

    fn registry_with(name: &str, payload: Payload) -> (ToolRegistry, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::default();
        registry.register(Box::new(TestTool::new(name, payload, Arc::clone(&calls))));
        (registry, calls)
    }

    fn block(name: &str) -> ToolBlock {
        ToolBlock::new(name, "payload")
    }

    #[test]
    fn contexts_are_explicit_about_authority() {
        let public = SecurityContext::builder().public_owner("alice").build();
        assert_eq!(public.owner(), Some("alice"));
        assert!(!public.is_delegated());
        assert!(!public.planning_mode());
        assert!(!public.external_untrusted_context_seen());

        let admin = SecurityContext::builder().admin("root").build();
        assert_eq!(admin.owner(), Some("root"));

        let delegated = SecurityContext::builder()
            .admin("root")
            .delegated_credential()
            .build();
        assert!(delegated.is_delegated());
        assert_eq!(delegated.owner(), Some("root"));

        let single = SecurityContext::builder().single_user().build();
        assert_eq!(single.owner(), Some("single-user"));
    }

    #[test]
    fn public_owner_cannot_execute_a_blocked_tool() {
        let (registry, calls) = registry_with("bash", Payload::Success);
        let ctx = SecurityContext::builder().public_owner("mallory").build();
        let output = execute_tool(
            &registry,
            &block("bash"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(output.result.blocked);
        assert_eq!(output.result.policy.as_deref(), Some("public_owner"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(output.result.integrity(), ContentIntegrity::Untrusted);
    }

    #[test]
    fn delegated_credential_never_inherits_admin_authority() {
        let (registry, calls) = registry_with("bash", Payload::Success);
        let ctx = SecurityContext::builder()
            .admin("root")
            .delegated_credential()
            .build();
        let output = execute_tool(
            &registry,
            &block("bash"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(output.result.blocked);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // The decision gate refuses independently of the owner gate.
        assert!(!ctx.decision_for("bash", "payload").allowed);
    }

    #[test]
    fn planning_mode_blocks_mutating_tools_but_not_reads() {
        let (mut registry, write_calls) = registry_with("write_file", Payload::Success);
        registry.register(Box::new(TestTool::new(
            "web_search",
            Payload::Success,
            Arc::new(AtomicUsize::new(0)),
        )));
        let ctx = SecurityContext::builder()
            .admin("root")
            .planning(true)
            .build();

        let write = execute_tool(
            &registry,
            &block("write_file"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(write.result.blocked);
        assert_eq!(write.result.policy.as_deref(), Some("planning_mode"));
        assert_eq!(write_calls.load(Ordering::SeqCst), 0);

        let read = execute_tool(
            &registry,
            &block("web_search"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(!read.result.blocked);
        assert_eq!(read.result.integrity(), ContentIntegrity::Untrusted);
    }

    #[test]
    fn no_execution_result_is_ever_marked_trusted() {
        let success = ToolOutput::success("ok", "content");
        let failure = ToolOutput::failure("bad", "error");
        let blocked = blocked_output("bash", "no", "test");
        assert_eq!(success.result.integrity(), ContentIntegrity::Untrusted);
        assert_eq!(failure.result.integrity(), ContentIntegrity::Untrusted);
        assert_eq!(blocked.result.integrity(), ContentIntegrity::Untrusted);
    }

    #[test]
    fn ambiguous_private_actions_fail_high() {
        let ambiguous = capabilities_for_action("manage_notes", r#"{"action":"mystery"}"#);
        assert!(ambiguous.effects.intersects(ToolEffects::READ_PRIVATE));
        assert!(ambiguous.effects.intersects(ToolEffects::WRITE_PRIVATE));
        assert_eq!(
            ambiguous.result_integrity,
            ResultIntegrity::ExternalUntrusted
        );

        let missing = capabilities_for_action("manage_notes", "not json");
        assert!(missing.effects.intersects(ToolEffects::READ_PRIVATE));
        assert!(missing.effects.intersects(ToolEffects::WRITE_PRIVATE));

        let read = capabilities_for_action("manage_notes", r#"{"action":"list"}"#);
        assert!(read.effects.intersects(ToolEffects::READ_PRIVATE));
        assert!(!read.effects.intersects(ToolEffects::WRITE_PRIVATE));

        let write = capabilities_for_action("manage_notes", r#"{"action":"delete"}"#);
        assert!(write.effects.intersects(ToolEffects::WRITE_PRIVATE));
        assert!(write.effects.intersects(ToolEffects::DESTRUCTIVE));
    }

    #[test]
    fn failed_results_do_not_become_trusted_content() {
        let caps = capabilities_for_action("web_fetch", "payload");
        let error_only_failure = ToolOutput::failure("bad", "boom").result;
        assert!(should_arm_gate(&error_only_failure, caps));
        assert_eq!(error_only_failure.integrity(), ContentIntegrity::Untrusted);

        let content_free_failure = ToolResult {
            exit_code: Some(1),
            error: None,
            description: String::new(),
            success: Some(false),
            ..ToolOutput::failure("", "").result
        };
        assert!(!should_arm_gate(&content_free_failure, caps));

        let mut with_content = error_only_failure.clone();
        with_content.content = Some("remote text".to_owned());
        assert!(should_arm_gate(&with_content, caps));
        assert_eq!(with_content.integrity(), ContentIntegrity::Untrusted);

        let mut blocked = blocked_output("bash", "no", "test").result;
        blocked.content = Some("remote text".to_owned());
        assert!(!should_arm_gate(&blocked, caps));

        let ctx = SecurityContext::builder().admin("root").build();
        ctx.observe_result("web_fetch", &with_content, "payload");
        assert!(ctx.external_untrusted_context_seen());
        assert_eq!(with_content.integrity(), ContentIntegrity::Untrusted);
    }

    #[test]
    fn a_failed_result_with_error_text_arms_the_gate() {
        let (registry, calls) = registry_with("web_fetch", Payload::Failure);
        let ctx = SecurityContext::builder().admin("root").build();
        let output = execute_tool(
            &registry,
            &block("web_fetch"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!output.result.blocked);
        assert!(!output.result.is_successful());
        // Python: an HTTP error body / provider exception in `error` is
        // attacker-controlled producer content and arms the gate.
        assert!(ctx.external_untrusted_context_seen());
        assert_eq!(output.result.integrity(), ContentIntegrity::Untrusted);
    }

    #[test]
    fn source_derived_capabilities_are_pinned() {
        assert!(
            capabilities_for_tool("delete_email")
                .effects
                .intersects(ToolEffects::DESTRUCTIVE)
        );
        let fetch = capabilities_for_tool("web_fetch");
        assert!(fetch.effects.intersects(ToolEffects::NETWORK_EGRESS));
        assert_eq!(fetch.result_integrity, ResultIntegrity::ExternalUntrusted);
        assert!(
            capabilities_for_tool("vault_get")
                .effects
                .intersects(ToolEffects::READ_PRIVATE)
        );
        assert!(
            capabilities_for_tool("manage_tokens")
                .effects
                .intersects(ToolEffects::ADMIN_CHANGE)
        );
    }

    #[test]
    fn approval_bypass_does_not_grant_delegated_public_blocked_tools() {
        let ctx = SecurityContext::builder()
            .delegated_credential()
            .approval_gate_bypassed(true)
            .build();
        assert!(!ctx.decision_for("bash", "payload").allowed);
    }

    #[test]
    fn external_context_blocks_privileged_follow_up_calls() {
        let (mut registry, fetch_calls) = registry_with("web_fetch", Payload::External);
        let bash_calls = Arc::new(AtomicUsize::new(0));
        registry.register(Box::new(TestTool::new(
            "bash",
            Payload::Success,
            Arc::clone(&bash_calls),
        )));
        let ctx = SecurityContext::builder().admin("root").build();

        let fetch = execute_tool(
            &registry,
            &block("web_fetch"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(!fetch.result.blocked);
        assert_eq!(fetch_calls.load(Ordering::SeqCst), 1);
        assert!(ctx.external_untrusted_context_seen());
        assert!(ctx.external_sources().contains(&"web_fetch".to_owned()));
        assert_eq!(fetch.result.integrity(), ContentIntegrity::Untrusted);

        let follow_up = execute_tool(
            &registry,
            &block("bash"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert!(follow_up.result.blocked);
        assert_eq!(
            follow_up.result.policy.as_deref(),
            Some("external_untrusted_context")
        );
        assert_eq!(bash_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn disabled_tools_and_guide_only_policy_block_before_execution() {
        let (registry, calls) = registry_with("web_search", Payload::Success);
        let ctx = SecurityContext::builder().admin("root").build();
        let options = ExecutionOptions {
            disabled_tools: vec!["web_search".to_owned()],
            ..ExecutionOptions::default()
        };
        let disabled = execute_tool(&registry, &block("web_search"), &ctx, &options);
        assert_eq!(disabled.result.policy.as_deref(), Some("user_disabled"));

        let guide_only =
            policy::build_effective_tool_policy(&[], Some("GUIDE-ONLY MODE. DO NOT USE TOOLS."));
        let ctx = SecurityContext::builder()
            .admin("root")
            .tool_policy(guide_only)
            .build();
        let blocked = execute_tool(
            &registry,
            &block("web_search"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert_eq!(blocked.result.policy.as_deref(), Some("guide_only_policy"));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn unknown_and_unimplemented_tools_are_refused() {
        let registry = ToolRegistry::default();
        let ctx = SecurityContext::builder().single_user().build();
        let unknown = execute_tool(
            &registry,
            &block("not_a_tool"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert_eq!(unknown.result.policy.as_deref(), Some("unknown_tool"));
        let unimplemented = execute_tool(
            &registry,
            &block("write_file"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert_eq!(
            unimplemented.result.policy.as_deref(),
            Some("unimplemented")
        );
    }

    #[test]
    fn unknown_names_fail_high_in_capability_lookup() {
        for name in [
            "",
            "not_a_tool",
            "mcp__evil__run",
            "mcp__email__not_a_tool",
            "builtin_browser",
        ] {
            let caps = capabilities_for_tool(name);
            assert!(!caps.known, "{name}");
            assert!(
                caps.effects.intersects(POST_EXTERNAL_BLOCKED_EFFECTS),
                "{name}"
            );
        }
    }

    #[test]
    fn tool_errors_become_untrusted_failure_results() {
        let (registry, calls) = registry_with("bash", Payload::Error);
        let ctx = SecurityContext::builder().single_user().build();
        let output = execute_tool(
            &registry,
            &block("bash"),
            &ctx,
            &ExecutionOptions::default(),
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(!output.result.blocked);
        assert!(
            output
                .result
                .error
                .as_ref()
                .is_some_and(|error| error.contains("nope"))
        );
        assert_eq!(output.result.integrity(), ContentIntegrity::Untrusted);
    }
}
