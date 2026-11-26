//! Deterministic capability and integrity gates for tool dispatch.
//!
//! Ported from `src/tool_capabilities.py` (`capabilities_for_action`,
//! `ResultIntegrity`, `tool_result_should_arm_gate`,
//! `ToolRunSecurityContext::decision_for` / `observe_tool_result`) and from
//! `src/auth_helpers.py` / `src/tool_security.py` for the delegated-credential
//! rule. Every decision is a pure function of its arguments: no clock, no
//! network, no process-global state (AGENTS.md §8).
//!
//! Two rules shape the whole module:
//!
//! * **Fail closed.** An action that cannot be unambiguously classified as a
//!   read or a write on a multiplexed tool is treated as *both*; an unknown
//!   tool has every high-impact effect and is never considered safe.
//! * **A delegated credential is not a person.** The delegation check runs
//!   before any owner or admin lookup, so a token minted by an admin cannot
//!   inherit that admin's shell authority.

use std::collections::BTreeSet;

use crate::{
    policy::{self, ToolName},
    schemas::json::{self, JsonValue},
};

/// The effects a tool call can have, as a compact bit set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolEffects(u16);

impl ToolEffects {
    /// No effects at all.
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
    /// User interaction such as a prompt or a plan update.
    pub const USER_INTERACTION: Self = Self(1 << 11);

    /// Combine two effect sets.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The effects shared by two sets.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Whether the two sets share at least one effect.
    #[must_use]
    pub const fn intersects(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    /// Whether this set has no effects.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The effect names as lowercase strings, sorted as in the Python gate.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        EFFECT_NAMES
            .iter()
            .filter(|(effect, _)| self.intersects(*effect))
            .map(|(_, name)| *name)
            .collect()
    }
}

/// Effect names in Python's `sorted()` order, used in denial reasons.
const EFFECT_NAMES: &[(ToolEffects, &str)] = &[
    (ToolEffects::ADMIN_CHANGE, "admin_change"),
    (ToolEffects::BROKERED_NETWORK_READ, "brokered_network_read"),
    (ToolEffects::DESTRUCTIVE, "destructive"),
    (ToolEffects::EXECUTE_CODE, "execute_code"),
    (ToolEffects::EXTERNAL_SIDE_EFFECT, "external_side_effect"),
    (ToolEffects::NETWORK_EGRESS, "network_egress"),
    (ToolEffects::READ_PRIVATE, "read_private"),
    (ToolEffects::READ_WORKSPACE, "read_workspace"),
    (ToolEffects::UI_SIDE_EFFECT, "ui_side_effect"),
    (ToolEffects::WRITE_PRIVATE, "write_private"),
    (ToolEffects::WRITE_WORKSPACE, "write_workspace"),
];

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
///
/// This is a property of the *source*, never of the call's success status: a
/// failed web request can still carry attacker-controlled body text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResultIntegrity {
    /// The result is server-authored and safe to fold into instructions.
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
    /// Integrity of the result this call may return.
    pub result_integrity: ResultIntegrity,
    /// Whether the tool has an explicit, statically known classification.
    pub known: bool,
}

/// The argument payload supplied with a tool call.
///
/// The Python gate accepts a mapping, a string, or any other object. Rust
/// callers state which shape they have instead of guessing at a stringification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolArguments<'a> {
    /// Raw tool-block text: a JSON object, a `body`-wrapped object, a
    /// newline-delimited action line, or malformed text.
    Text(&'a str),
    /// Python `None` (or a non-string, non-mapping object): no action can be
    /// read from it, though per-tool defaults still apply.
    Opaque,
}

impl<'a> From<&'a str> for ToolArguments<'a> {
    fn from(text: &'a str) -> Self {
        Self::Text(text)
    }
}

impl<'a> From<Option<&'a str>> for ToolArguments<'a> {
    fn from(text: Option<&'a str>) -> Self {
        text.map_or(Self::Opaque, Self::Text)
    }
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
    ("manage_contact", &["delete"]),
    ("manage_documents", &["delete", "tidy"]),
    ("manage_endpoints", &["delete"]),
    ("manage_bg_jobs", &["kill", "stop", "cancel", "terminate"]),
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

/// Email tools that may be called under their bare or qualified name.
const BUILTIN_EMAIL_TOOLS: &[&str] = &[
    "ai_draft_email_reply",
    "archive_email",
    "bulk_email",
    "delete_email",
    "draft_email",
    "draft_email_reply",
    "download_attachment",
    "list_email_accounts",
    "list_emails",
    "mark_email_read",
    "read_email",
    "reply_to_email",
    "scan_email_unsubscribes",
    "search_emails",
    "send_email",
    "unsubscribe_email",
];

const BROWSER_READ_TOOLS: &[&str] = &[
    "mcp__builtin_browser__browser_console_messages",
    "mcp__builtin_browser__browser_network_requests",
    "mcp__builtin_browser__browser_snapshot",
    "mcp__builtin_browser__browser_take_screenshot",
];

fn entries_for<'a>(table: &'a [(&str, &'a [&str])], name: &str) -> &'a [&'a str] {
    table
        .iter()
        .find(|(tool, _)| *tool == name)
        .map_or(&[], |(_, values)| values)
}

fn unknown_capabilities() -> ToolCapabilities {
    ToolCapabilities {
        effects: POST_EXTERNAL_BLOCKED_EFFECTS,
        result_integrity: ResultIntegrity::ExternalUntrusted,
        known: false,
    }
}

fn capabilities(effects: ToolEffects, result_integrity: ResultIntegrity) -> ToolCapabilities {
    ToolCapabilities {
        effects,
        result_integrity,
        known: true,
    }
}

/// Static capabilities for a tool name, before action-level refinement.
///
/// Unknown and malformed names fail high: they carry every high-impact effect,
/// are untrusted, and are never reported as known. A qualified built-in email
/// tool inherits its bare tool's classification; qualified browser *reads* are
/// the only other accepted `mcp__` names.
#[must_use]
pub fn capabilities_for_tool(name: &str) -> ToolCapabilities {
    if name.is_empty() {
        return unknown_capabilities();
    }
    if BROWSER_READ_TOOLS.contains(&name) {
        return capabilities(
            ToolEffects::BROKERED_NETWORK_READ,
            ResultIntegrity::ExternalUntrusted,
        );
    }
    let bare = name.strip_prefix("mcp__email__").unwrap_or(name);
    if bare != name && !BUILTIN_EMAIL_TOOLS.contains(&bare) {
        return unknown_capabilities();
    }
    let system = ResultIntegrity::System;
    let workspace = ResultIntegrity::WorkspaceUntrusted;
    let external = ResultIntegrity::ExternalUntrusted;
    match bare {
        "ask_user" | "update_plan" => capabilities(ToolEffects::USER_INTERACTION, system),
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
        | "vault_search" => capabilities(ToolEffects::READ_PRIVATE, external),
        "search_hf_models" | "web_search" => {
            capabilities(ToolEffects::BROKERED_NETWORK_READ, external)
        }
        "web_fetch" => capabilities(
            ToolEffects::BROKERED_NETWORK_READ.union(ToolEffects::NETWORK_EGRESS),
            external,
        ),
        "get_workspace" | "glob" | "grep" | "ls" | "read_file" => {
            capabilities(ToolEffects::READ_WORKSPACE, workspace)
        }
        "bash" | "manage_bg_jobs" | "python" => capabilities(ToolEffects::EXECUTE_CODE, workspace),
        "apply_patch" | "edit_file" | "write_file" => {
            capabilities(ToolEffects::WRITE_WORKSPACE, workspace)
        }
        "create_document" | "manage_calendar" | "manage_contact" | "manage_documents"
        | "manage_memory" | "manage_notes" | "manage_research" | "manage_session"
        | "manage_skills" | "manage_tasks" | "suggest_document" | "todowrite" => {
            capabilities(ToolEffects::WRITE_PRIVATE, system)
        }
        "ai_draft_email_reply"
        | "create_session"
        | "draft_email"
        | "draft_email_reply"
        | "edit_document"
        | "update_document" => capabilities(ToolEffects::WRITE_PRIVATE, external),
        "pipeline" | "chat_with_model" | "ask_teacher" => {
            capabilities(ToolEffects::NETWORK_EGRESS, external)
        }
        "send_to_session" | "edit_image" | "generate_image" | "trigger_research" => capabilities(
            ToolEffects::NETWORK_EGRESS.union(ToolEffects::WRITE_PRIVATE),
            external,
        ),
        "download_attachment" => capabilities(
            ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_WORKSPACE),
            external,
        ),
        "archive_email" | "bulk_email" | "mark_email_read" | "reply_to_email" | "send_email"
        | "unsubscribe_email" => capabilities(ToolEffects::EXTERNAL_SIDE_EFFECT, external),
        "delete_email" => capabilities(
            ToolEffects::EXTERNAL_SIDE_EFFECT.union(ToolEffects::DESTRUCTIVE),
            external,
        ),
        "ui_control" => capabilities(ToolEffects::UI_SIDE_EFFECT, external),
        "adopt_served_model" | "api_call" | "app_api" | "cancel_download" | "download_model"
        | "manage_endpoints" | "manage_mcp" | "manage_settings" | "manage_tokens"
        | "manage_webhooks" | "serve_model" | "serve_preset" | "stop_served_model"
        | "vault_unlock" => capabilities(ToolEffects::ADMIN_CHANGE, external),
        _ => unknown_capabilities(),
    }
}

fn normalize_action(action: &str) -> String {
    action.trim().replace('-', "_").to_lowercase()
}

fn aliased_action(tool: &str, normalized: &str) -> String {
    entries_for_aliases(tool)
        .iter()
        .find(|(from, _)| *from == normalized)
        .map_or_else(|| normalized.to_owned(), |(_, to)| (*to).to_owned())
}

fn entries_for_aliases(tool: &str) -> &'static [(&'static str, &'static str)] {
    ACTION_ALIASES
        .iter()
        .find(|(name, _)| *name == tool)
        .map_or(&[], |(_, aliases)| aliases)
}

/// A single-key `{ "body": { "action": ... } }` wrapper is unwrapped before
/// reading the discriminator, matching the Python gate's accepted shapes.
fn unwrap_body(payload: &JsonValue) -> &JsonValue {
    let JsonValue::Object(entries) = payload else {
        return payload;
    };
    let [(key, body)] = entries.as_slice() else {
        return payload;
    };
    if key == "body" && body.get("action").is_some() {
        body
    } else {
        payload
    }
}

fn default_action(tool: &str) -> Option<&'static str> {
    ACTION_DEFAULTS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, action)| *action)
}

fn inferred_action(tool: &str, payload: &JsonValue) -> Option<&'static str> {
    if tool == "manage_calendar"
        && payload
            .get("events")
            .and_then(JsonValue::as_array)
            .is_some()
    {
        return Some("create_event");
    }
    if tool == "manage_tasks"
        && ["task", "description", "schedule", "time", "day_of_week"]
            .iter()
            .any(|key| {
                payload
                    .get(key)
                    .is_some_and(|value| !matches!(value, JsonValue::Null))
            })
    {
        return Some("create");
    }
    None
}

/// Extract the action discriminator from any accepted argument shape.
fn action_from_content(tool: &str, arguments: ToolArguments<'_>) -> Option<String> {
    let ToolArguments::Text(raw) = arguments else {
        return default_action(tool).map(normalize_action);
    };
    let trimmed = raw.trim();
    if matches!(tool, "manage_memory" | "manage_session")
        && !trimmed.is_empty()
        && !trimmed.starts_with('{')
    {
        let first_line = trimmed.lines().next()?.trim();
        let normalized = normalize_action(first_line);
        return (!normalized.is_empty()).then(|| aliased_action(tool, &normalized));
    }
    let payload = if trimmed.is_empty() {
        Some(JsonValue::empty_object())
    } else {
        json::parse(trimmed)
    }?;
    if !payload.is_object() {
        return None;
    }
    let payload = unwrap_body(&payload);
    let mut action = payload
        .get("action")
        .filter(|value| value.truthy())
        .and_then(JsonValue::as_str)
        .map(normalize_action);
    if payload.get("action").is_none_or(|value| !value.truthy())
        && let Some(inferred) = inferred_action(tool, payload)
    {
        action = Some(inferred.to_owned());
    }
    if action.as_ref().is_none_or(String::is_empty) {
        action = default_action(tool).map(normalize_action);
    }
    let action = action?;
    Some(aliased_action(tool, &action))
}

fn ambiguous_capabilities() -> ToolCapabilities {
    capabilities(
        ToolEffects::READ_PRIVATE.union(ToolEffects::WRITE_PRIVATE),
        ResultIntegrity::ExternalUntrusted,
    )
}

/// Classify a multiplexed action from its arguments; ambiguous actions fail high.
///
/// A recognized private read yields exactly `READ_PRIVATE`; a recognized write
/// keeps the tool's base effects (plus `DESTRUCTIVE` where applicable). An
/// unknown, malformed, or missing action on a private manager yields **both**
/// `READ_PRIVATE` and `WRITE_PRIVATE`, so neither a later read nor a later write
/// can be justified as low impact.
#[must_use]
pub fn capabilities_for_action<'a>(
    tool: &str,
    arguments: impl Into<ToolArguments<'a>>,
) -> ToolCapabilities {
    let base = capabilities_for_tool(tool);
    let action = action_from_content(tool, arguments.into());
    let destructive = action
        .as_ref()
        .is_some_and(|action| entries_for(DESTRUCTIVE_ACTIONS, tool).contains(&action.as_str()));
    let reads = entries_for(PRIVATE_ACTION_READS, tool);
    if reads.is_empty() {
        return if destructive {
            ToolCapabilities {
                effects: base.effects.union(ToolEffects::DESTRUCTIVE),
                ..base
            }
        } else {
            base
        };
    }
    let Some(action) = action else {
        return ambiguous_capabilities();
    };
    if reads.contains(&action.as_str()) {
        return capabilities(
            ToolEffects::READ_PRIVATE,
            ResultIntegrity::ExternalUntrusted,
        );
    }
    if entries_for(PRIVATE_ACTION_WRITES, tool).contains(&action.as_str()) {
        let effects = base.effects;
        return ToolCapabilities {
            effects: if destructive {
                effects.union(ToolEffects::DESTRUCTIVE)
            } else {
                effects
            },
            result_integrity: ResultIntegrity::ExternalUntrusted,
            known: base.known,
        };
    }
    ambiguous_capabilities()
}

/// Status/control keys that `format_tool_result` does not treat as content.
const NON_CONTENT_KEYS: &[&str] = &[
    "approval_required",
    "blocked",
    "exit_code",
    "policy",
    "success",
    "untrusted_content",
];

/// Whether a producer field carries model-visible content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldContent {
    /// Absent, null, an empty string, an empty sequence, or an empty mapping.
    Empty,
    /// Any other value: the result formatter serialises it into model context.
    Present,
}

/// A tool result as observed at the integrity boundary.
///
/// The fields mirror the Python result dictionary. `fields` holds every
/// producer-specific key (`output`, `details`, `stderr`, …) together with
/// whether its value was empty; status and policy controls belong in their
/// dedicated fields and are excluded from the content scan.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolResultView {
    /// A policy gate refused the call before the implementation ran.
    pub blocked: bool,
    /// The call is waiting on an out-of-band approval.
    pub approval_required: bool,
    /// The producer asserted that this payload came from an external source.
    pub untrusted_content: bool,
    /// Process-style exit code, when the tool reports one.
    pub exit_code: Option<i32>,
    /// Explicit success flag from a producer that knows its own status.
    pub success: Option<bool>,
    /// Error text returned by the producer, when any.
    pub error: Option<String>,
    /// Additional producer fields and whether each carried a non-empty value.
    pub fields: Vec<(String, FieldContent)>,
}

impl ToolResultView {
    /// Build a result with a single error field and the given exit code.
    #[must_use]
    pub fn failed(error: impl Into<String>, exit_code: i32) -> Self {
        Self {
            exit_code: Some(exit_code),
            error: Some(error.into()),
            ..Self::default()
        }
    }

    /// Whether this result introduced successful tool output.
    #[must_use]
    pub fn is_successful(&self) -> bool {
        !self.blocked
            && !self.approval_required
            && self.error.as_ref().is_none_or(String::is_empty)
            && self.exit_code.is_none_or(|code| code == 0)
            && self.success != Some(false)
    }
}

/// Whether a result introduced non-system content into model context.
///
/// A blocked or approval placeholder, and a content-free failure, do not
/// change authority. Once a non-system tool returns model-visible text or
/// structured data, failure status cannot make that payload trusted: MCP
/// `isError` text, provider exceptions, and HTTP error bodies are all
/// attacker-controlled input surfaces. A producer-marked `untrusted_content`
/// result overrides a coarse static `System` default.
#[must_use]
pub fn should_arm_gate(result: &ToolResultView, capabilities: ToolCapabilities) -> bool {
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
    let has_error = result.error.as_ref().is_some_and(|text| !text.is_empty());
    has_error
        || result.fields.iter().any(|(name, content)| {
            !NON_CONTENT_KEYS.contains(&name.as_str()) && *content == FieldContent::Present
        })
}

/// Who is driving an agent run, for authority decisions.
///
/// The raw bearer token never enters this module: only the fact of delegation
/// and the credential's non-secret owner name. A delegated variant has no
/// admin flag at all, so admin authority is unrepresentable for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunCredential {
    /// An authenticated person (or a single-user operator) at a browser.
    Interactive {
        /// The owner resolved for attribution, when one was supplied.
        owner: Option<String>,
        /// Whether that person is an admin.
        is_admin: bool,
    },
    /// A bearer credential minted for a person and handed to a third party.
    Delegated {
        /// The human who minted the credential, for attribution only.
        owner: Option<String>,
        /// Whether that human is an admin. This is a fact about the *person*,
        /// never authority held by the credential: only admins can mint
        /// tokens, so this is true for essentially every token in existence.
        owner_is_admin: bool,
    },
}

impl RunCredential {
    /// An interactive caller with an explicit admin flag.
    #[must_use]
    pub fn interactive(owner: impl Into<String>, is_admin: bool) -> Self {
        Self::Interactive {
            owner: Some(owner.into()),
            is_admin,
        }
    }

    /// The intentional single-user deployment (auth disabled).
    #[must_use]
    pub fn single_user() -> Self {
        Self::Interactive {
            owner: Some("single-user".to_owned()),
            is_admin: true,
        }
    }

    /// A delegated bearer credential; admin authority is never carried.
    ///
    /// `owner_is_admin` records the minting human's status. It exists so a
    /// caller that (incorrectly) looked up authority by owner would be caught
    /// by the tests: this credential must still be capped at non-admin.
    #[must_use]
    pub fn delegated(owner: Option<&str>, owner_is_admin: bool) -> Self {
        Self::Delegated {
            owner: owner.map(str::to_owned),
            owner_is_admin,
        }
    }

    /// The real human behind the credential, for ownership and attribution.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        match self {
            Self::Interactive { owner, .. } | Self::Delegated { owner, .. } => owner.as_deref(),
        }
    }

    /// Whether the human behind the credential is an admin.
    ///
    /// For a delegated credential this is attribution metadata only; see
    /// [`Self::is_admin`] for the authority the credential actually holds.
    #[must_use]
    pub const fn owner_is_admin(&self) -> bool {
        match self {
            Self::Interactive { is_admin, .. } => *is_admin,
            Self::Delegated { owner_is_admin, .. } => *owner_is_admin,
        }
    }

    /// Whether this is a bearer credential rather than an interactive person.
    #[must_use]
    pub const fn is_delegated(&self) -> bool {
        matches!(self, Self::Delegated { .. })
    }

    /// Whether this caller holds admin authority. Always false when delegated.
    #[must_use]
    pub const fn is_admin(&self) -> bool {
        match self {
            Self::Interactive { is_admin, .. } => *is_admin,
            Self::Delegated { .. } => false,
        }
    }
}

/// Tools denied to a run's credential under the non-admin policy.
///
/// The delegation branch is checked **first** and never consults the owner:
/// minting a token is an admin-only action, so looking up its owner would
/// return "admin" for every token and hand it the shell. Interactive callers
/// use the ordinary owner/admin policy.
#[must_use]
pub fn blocked_tools_for_credential(
    credential: &RunCredential,
    auth_disabled: bool,
    auth_configured: bool,
) -> BTreeSet<&'static str> {
    if credential.is_delegated() {
        return policy::delegated_credential_blocked_tools();
    }
    policy::blocked_tools_for_owner(
        credential.owner(),
        auth_disabled,
        auth_configured,
        credential.owner_is_admin(),
    )
}

fn named_tool(tool: &str) -> ToolName<'_> {
    if tool.is_empty() {
        ToolName::Absent
    } else {
        ToolName::Text(tool)
    }
}

/// Why a tool call was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDenial {
    /// The run is driven by a credential that cannot use this tool.
    DelegatedCredential {
        /// The tool that was refused.
        tool: String,
    },
    /// External untrusted context has already influenced this run.
    ExternalUntrustedContext {
        /// The tool that was refused.
        tool: String,
        /// The high-impact effects that would let it change state.
        effects: ToolEffects,
        /// Whether the tool had an explicit classification.
        known: bool,
    },
}

/// The result of [`ToolRunSecurityContext::decision_for`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolGateDecision {
    /// The call may proceed.
    Allowed,
    /// The call is refused; the reason is safe to show to the caller.
    Denied(GateDenial),
}

impl ToolGateDecision {
    /// Whether the call may proceed.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed)
    }

    /// A stable, secret-free explanation, when the call was refused.
    #[must_use]
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::Allowed => None,
            Self::Denied(GateDenial::DelegatedCredential { tool }) => Some(format!(
                "Tool '{tool}' is not available to API-token callers. It requires an interactive session."
            )),
            Self::Denied(GateDenial::ExternalUntrustedContext {
                tool,
                effects,
                known,
            }) => {
                let names = if *known {
                    effects.names().join(", ")
                } else {
                    "unknown/high-impact".to_owned()
                };
                Some(format!(
                    "External untrusted context has already influenced this run. Tool '{tool}' requires a separate user-authorized action because it can cause {names}."
                ))
            }
        }
    }
}

/// Server-owned integrity state for one agent run.
///
/// There is no permissive `Default`: a caller must state which credential
/// drives the run. Delegation is checked before every bypass, including on a
/// run where the external-context gate never arms and raises no prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRunSecurityContext {
    credential: RunCredential,
    approval_gate_bypassed: bool,
    external_untrusted_context_seen: bool,
    external_sources: Vec<String>,
}

impl ToolRunSecurityContext {
    /// Start a run driven by `credential`, with no untrusted context yet.
    #[must_use]
    pub fn new(credential: RunCredential) -> Self {
        Self {
            credential,
            approval_gate_bypassed: false,
            external_untrusted_context_seen: false,
            external_sources: Vec::new(),
        }
    }

    /// Mark that untrusted context has already influenced this run.
    #[must_use]
    pub fn with_external_context_seen(mut self) -> Self {
        self.external_untrusted_context_seen = true;
        self
    }

    /// Set whether an interactive approval bypassed the external-context gate.
    #[must_use]
    pub fn with_approval_gate_bypassed(mut self, bypassed: bool) -> Self {
        self.approval_gate_bypassed = bypassed;
        self
    }

    /// Whether this run is driven by a delegated bearer credential.
    #[must_use]
    pub const fn is_delegated(&self) -> bool {
        self.credential.is_delegated()
    }

    /// Whether external untrusted context has entered this run.
    #[must_use]
    pub const fn external_untrusted_context_seen(&self) -> bool {
        self.external_untrusted_context_seen
    }

    /// The tools whose output armed the gate, in observation order.
    #[must_use]
    pub fn external_sources(&self) -> &[String] {
        &self.external_sources
    }

    /// Apply a server-owned chat-scope approval grant from this run's history.
    ///
    /// A delegated run has no human to grant approval, so the grant is
    /// discarded. A grant sitting in an owner's chat cannot be picked up by a
    /// token driving the same chat.
    pub fn observe_chat_scope_grant(&mut self, granted: bool) {
        self.approval_gate_bypassed = !self.is_delegated() && granted;
    }

    /// Decide whether a tool call may run in this context.
    #[must_use]
    pub fn decision_for<'a>(
        &self,
        tool: &str,
        arguments: impl Into<ToolArguments<'a>>,
    ) -> ToolGateDecision {
        // Checked before the bypasses below: neither may lift it, and it holds
        // even on a run where the external-context gate never arms.
        if self.is_delegated() && policy::is_public_blocked_tool(named_tool(tool)) {
            return ToolGateDecision::Denied(GateDenial::DelegatedCredential {
                tool: tool.to_owned(),
            });
        }
        if self.approval_gate_bypassed || !self.external_untrusted_context_seen {
            return ToolGateDecision::Allowed;
        }
        let capabilities = capabilities_for_action(tool, arguments);
        let blocked = capabilities
            .effects
            .intersection(POST_EXTERNAL_BLOCKED_EFFECTS);
        if capabilities.known && blocked.is_empty() {
            return ToolGateDecision::Allowed;
        }
        ToolGateDecision::Denied(GateDenial::ExternalUntrustedContext {
            tool: tool.to_owned(),
            effects: blocked,
            known: capabilities.known,
        })
    }

    /// Record a tool result's integrity effect on this run.
    ///
    /// A blocked placeholder never arms the gate. A failed result that still
    /// carried model-visible producer content does: failure status cannot make
    /// attacker-controlled text trusted.
    pub fn observe_tool_result<'a>(
        &mut self,
        tool: &str,
        result: &ToolResultView,
        arguments: impl Into<ToolArguments<'a>>,
    ) {
        if !should_arm_gate(result, capabilities_for_action(tool, arguments)) {
            return;
        }
        self.external_untrusted_context_seen = true;
        if !self.external_sources.iter().any(|source| source == tool) {
            self.external_sources.push(tool.to_owned());
        }
    }
}
