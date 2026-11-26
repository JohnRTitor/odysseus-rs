//! Server-side tool policy, ported from `src/tool_policy.py` and
//! `src/tool_security.py`.
//!
//! Every decision here is a pure function of its arguments. Callers that read
//! environment or configuration (whether auth is disabled, whether an admin
//! exists, which schema-derived tools are loaded) must resolve those values
//! and pass them in explicitly; no global state is consulted.
//!
//! Security decisions **fail closed**: a malformed or non-string tool name is
//! treated as blocked, and a delegated credential never inherits admin
//! authority.

use std::collections::{BTreeMap, BTreeSet};

/// A caller-supplied tool-toggle value.
///
/// Python's originals call `str(value).lower()` on arbitrary objects. Callers
/// resolve that stringification at the boundary; [`ToggleValue`] carries both
/// the Python `str()` form and whether the value was Python `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToggleValue {
    /// The Python `str(value)` representation.
    pub py_string: String,
    /// Whether the original value was Python `None`.
    pub is_none: bool,
}

impl ToggleValue {
    /// Build a toggle value from an already-stringified value.
    #[must_use]
    pub fn text(py_string: impl Into<String>) -> Self {
        Self {
            py_string: py_string.into(),
            is_none: false,
        }
    }

    /// The Python `None` toggle value.
    #[must_use]
    pub fn none() -> Self {
        Self {
            py_string: "None".to_owned(),
            is_none: true,
        }
    }
}

/// A tool name as supplied by a caller, preserving the distinction that makes
/// [`is_public_blocked_tool`] fail closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolName<'a> {
    /// Python `None` or the empty string: there is no tool to gate.
    Absent,
    /// A valid string tool name.
    Text(&'a str),
    /// A non-string value that cannot be validated against a denylist.
    Invalid,
}

/// The effective tool behavior for one agent turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPolicy {
    /// Tools removed from the callable set.
    pub disabled_tools: BTreeSet<String>,
    /// Tools hidden from the prompt.
    pub hidden_tools: BTreeSet<String>,
    /// Why each tool is disabled.
    pub reasons: BTreeMap<String, String>,
    /// The mode that produced this policy.
    pub mode: ToolPolicyMode,
    /// Whether every tool call must be refused.
    pub block_all_tool_calls: bool,
    /// Whether the MCP manager must be dropped.
    pub disable_mcp: bool,
}

/// The mode of a [`ToolPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPolicyMode {
    /// Ordinary turn; only the caller's denylist applies.
    Normal,
    /// The turn explicitly forbade tool use.
    GuideOnly,
}

impl ToolPolicyMode {
    /// The wire string used by the Python source.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::GuideOnly => "guide_only",
        }
    }
}

/// Why a turn was classified as guide-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideOnlyReason {
    /// The user requested guide-only mode.
    GuideOnlyModeRequested,
    /// The user requested a no-tools mode.
    NoToolsModeRequested,
    /// The user forbade tool use.
    UserForbadeToolUse,
    /// The user requested confirmation before tool use.
    UserRequestedConfirmationBeforeTools,
}

impl GuideOnlyReason {
    /// The reason text used in policy reasons and diagnostics.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GuideOnlyModeRequested => "guide-only mode requested",
            Self::NoToolsModeRequested => "no-tools mode requested",
            Self::UserForbadeToolUse => "user forbade tool use",
            Self::UserRequestedConfirmationBeforeTools => {
                "user requested confirmation before tools"
            }
        }
    }
}

/// Every tool exposed by the built-in email server.
const BUILTIN_EMAIL_TOOLS: &[&str] = &[
    "ai_draft_email_reply",
    "archive_email",
    "bulk_email",
    "delete_email",
    "download_attachment",
    "draft_email",
    "draft_email_reply",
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

/// Non-email tools blocked for public users (the email half comes from
/// [`BUILTIN_EMAIL_TOOLS`]).
const NON_ADMIN_EXTRA: &[&str] = &[
    "adopt_served_model",
    "api_call",
    "app_api",
    "apply_patch",
    "bash",
    "cancel_download",
    "download_model",
    "edit_file",
    "get_workspace",
    "glob",
    "grep",
    "ls",
    "manage_bg_jobs",
    "manage_calendar",
    "manage_contact",
    "manage_documents",
    "manage_endpoints",
    "manage_mcp",
    "manage_memory",
    "manage_settings",
    "manage_skills",
    "manage_tasks",
    "manage_tokens",
    "manage_webhooks",
    "python",
    "read_file",
    "resolve_contact",
    "search_chats",
    "serve_model",
    "serve_preset",
    "stop_served_model",
    "vault_get",
    "vault_search",
    "vault_unlock",
    "write_file",
];

/// Tools allowed during plan mode (allowlist).
const PLAN_MODE_READONLY_TOOLS: &[&str] = &[
    "ask_teacher",
    "chat_with_model",
    "get_workspace",
    "glob",
    "grep",
    "list_cached_models",
    "list_cookbook_servers",
    "list_downloads",
    "list_email_accounts",
    "list_emails",
    "list_models",
    "list_serve_presets",
    "list_served_models",
    "list_sessions",
    "ls",
    "read_email",
    "read_file",
    "resolve_contact",
    "scan_email_unsubscribes",
    "search_chats",
    "search_emails",
    "search_hf_models",
    "web_fetch",
    "web_search",
];

/// Static backstop of mutating tools, subtracted in plan mode even when the
/// dynamic tool-schema source is unavailable.
const PLAN_MODE_KNOWN_MUTATORS: &[&str] = &[
    "adopt_served_model",
    "ai_draft_email_reply",
    "api_call",
    "app_api",
    "apply_patch",
    "archive_email",
    "bash",
    "bulk_email",
    "cancel_download",
    "create_document",
    "create_session",
    "delete_email",
    "download_attachment",
    "download_model",
    "draft_email",
    "draft_email_reply",
    "edit_document",
    "edit_file",
    "edit_image",
    "generate_image",
    "manage_bg_jobs",
    "manage_calendar",
    "manage_contact",
    "manage_documents",
    "manage_endpoints",
    "manage_mcp",
    "manage_memory",
    "manage_notes",
    "manage_research",
    "manage_session",
    "manage_settings",
    "manage_skills",
    "manage_tasks",
    "manage_tokens",
    "manage_webhooks",
    "mark_email_read",
    "pipeline",
    "python",
    "reply_to_email",
    "send_email",
    "send_to_session",
    "serve_model",
    "serve_preset",
    "stop_served_model",
    "suggest_document",
    "todowrite",
    "trigger_research",
    "ui_control",
    "unsubscribe_email",
    "update_document",
    "write_file",
];

/// Best-effort set of native tool names used for prompt hiding and denylists.
const COMMON_TOOL_NAMES: &[&str] = &[
    "api_call",
    "app_api",
    "archive_email",
    "ask_teacher",
    "ask_user",
    "bash",
    "builtin_browser",
    "bulk_email",
    "cancel_download",
    "chat_with_model",
    "create_document",
    "create_session",
    "delete_email",
    "download_model",
    "edit_document",
    "edit_file",
    "edit_image",
    "generate_image",
    "glob",
    "grep",
    "list_cached_models",
    "list_cookbook_servers",
    "list_downloads",
    "list_emails",
    "list_models",
    "list_serve_presets",
    "list_served_models",
    "list_sessions",
    "ls",
    "manage_calendar",
    "manage_contact",
    "manage_documents",
    "manage_endpoints",
    "manage_mcp",
    "manage_memory",
    "manage_notes",
    "manage_research",
    "manage_session",
    "manage_settings",
    "manage_skills",
    "manage_tasks",
    "manage_tokens",
    "manage_webhooks",
    "mark_email_read",
    "pipeline",
    "python",
    "read_email",
    "read_file",
    "reply_to_email",
    "resolve_contact",
    "search_chats",
    "search_hf_models",
    "send_email",
    "send_to_session",
    "serve_model",
    "serve_preset",
    "stop_served_model",
    "suggest_document",
    "trigger_research",
    "ui_control",
    "update_document",
    "update_plan",
    "vault_get",
    "vault_search",
    "vault_unlock",
    "web_fetch",
    "web_search",
    "write_file",
];

fn union(sets: &[&'static [&'static str]]) -> BTreeSet<&'static str> {
    sets.iter()
        .flat_map(|names| names.iter().copied())
        .collect()
}

fn non_admin_blocked_tools() -> BTreeSet<&'static str> {
    union(&[BUILTIN_EMAIL_TOOLS, NON_ADMIN_EXTRA])
}

/// Return true only for an explicit true-like tool toggle value.
#[must_use]
pub fn tool_toggle_enabled(value: &ToggleValue) -> bool {
    value.py_string.to_lowercase() == "true"
}

/// Return true when a caller explicitly supplied a non-true toggle value.
#[must_use]
pub fn tool_toggle_explicitly_denied(value: &ToggleValue) -> bool {
    !value.is_none && !tool_toggle_enabled(value)
}

/// Whether the web-search agent toggle was explicitly set to false.
#[must_use]
pub fn is_web_search_explicitly_denied(allow_web_search: &ToggleValue) -> bool {
    tool_toggle_explicitly_denied(allow_web_search)
}

/// Return true only when this request explicitly enables web search.
///
/// If both toggles are present, an explicit `allow_web_search=false` wins so a
/// stale or conflicting intent path cannot re-enable web tools.
#[must_use]
pub fn web_search_enabled_for_turn(allow_web_search: &ToggleValue, use_web: &ToggleValue) -> bool {
    if is_web_search_explicitly_denied(allow_web_search) {
        return false;
    }
    tool_toggle_enabled(allow_web_search) || tool_toggle_enabled(use_web)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn boundary_before(text: &str, index: usize) -> bool {
    index == 0
        || text[..index]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_word_char(ch))
}

fn boundary_after(text: &str, index: usize) -> bool {
    index >= text.len()
        || text[index..]
            .chars()
            .next()
            .is_none_or(|ch| !is_word_char(ch))
}

/// `re.sub(r"\s+", " ", message.strip())` using Unicode whitespace.
fn normalize_whitespace(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut pending_space = false;
    for ch in message.trim().chars() {
        if ch.is_whitespace() {
            pending_space = true;
        } else {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        }
    }
    out
}

fn has_phrase(text: &str, phrase: &str) -> bool {
    let mut from = 0;
    while let Some(relative) = text[from..].find(phrase) {
        let start = from + relative;
        let end = start + phrase.len();
        if boundary_before(text, start) && boundary_after(text, end) {
            return true;
        }
        // `phrase` is ASCII, so `start` is a char boundary and `start + 1` is one too.
        from = start + 1;
    }
    false
}

fn has_any_phrase(text: &str, phrases: impl IntoIterator<Item = String>) -> bool {
    phrases.into_iter().any(|phrase| has_phrase(text, &phrase))
}

fn guide_only_mode(text: &str) -> bool {
    has_any_phrase(
        text,
        ["guide-only mode", "guide only mode", "guideonly mode"].map(str::to_owned),
    )
}

fn no_tools_mode(text: &str) -> bool {
    ["-", " ", ""]
        .into_iter()
        .flat_map(|sep| ["tools", "tool"].map(|verb| format!("no{sep}{verb} mode")))
        .any(|phrase| has_phrase(text, &phrase))
}

fn user_forbade_tool_use(text: &str) -> bool {
    let mut phrases: Vec<String> = Vec::with_capacity(16);
    for verb in ["tools", "tool"] {
        phrases.push(format!("do not use any {verb}"));
        phrases.push(format!("do not use {verb}"));
        for prefix in ["don't use ", "dont use "] {
            phrases.push(format!("{prefix}any {verb}"));
            phrases.push(format!("{prefix}{verb}"));
        }
        phrases.push(format!("not allowed to use any {verb}"));
        phrases.push(format!("not allowed to use {verb}"));
    }
    if has_any_phrase(text, phrases) {
        return true;
    }
    not_allowed_to_gap_then_use(text)
}

/// `\bnot allowed to:?.{0,120}\buse (?:any )?tools?\b`.
fn not_allowed_to_gap_then_use(text: &str) -> bool {
    let needle = "not allowed to";
    let mut from = 0;
    while let Some(relative) = text[from..].find(needle) {
        let start = from + relative;
        if boundary_before(text, start) {
            let mut gap_start = start + needle.len();
            if text[gap_start..].starts_with(':') {
                gap_start += 1;
            }
            // Python's `.{0,120}` counts gap characters before the `use`
            // token, so index 120 is still a valid start. Search a little past
            // it to fit the token itself, then gate on the counted gap.
            let max_gap = text[gap_start..]
                .char_indices()
                .nth(120)
                .map_or(text.len() - gap_start, |(byte, _)| byte);
            let search_end = text[gap_start..]
                .char_indices()
                .nth(136)
                .map_or(text.len() - gap_start, |(byte, _)| byte);
            let window = &text[gap_start..gap_start + search_end];
            for gap_rel in window.match_indices("use ").map(|(index, _)| index) {
                if gap_rel > max_gap {
                    continue;
                }
                let use_at = gap_start + gap_rel;
                if !boundary_before(text, use_at) {
                    continue;
                }
                for any in ["any ", ""] {
                    for verb in ["tools", "tool"] {
                        let tail = format!("use {any}{verb}");
                        if text[use_at..].starts_with(&tail)
                            && boundary_after(text, use_at + tail.len())
                        {
                            return true;
                        }
                    }
                }
            }
        }
        from = start + 1;
    }
    false
}

fn user_requested_confirmation(text: &str) -> bool {
    ["", "me "]
        .into_iter()
        .flat_map(|me| ["", "for confirmation "].map(move |confirmation| (me, confirmation)))
        .flat_map(|(me, confirmation)| {
            ["tools", "tool"].map(move |verb| format!("ask {me}{confirmation}before using {verb}"))
        })
        .any(|phrase| has_phrase(text, &phrase))
}

/// Return a reason when the latest user turn strongly requests no tools.
///
/// `None` means either a non-string/empty message or an ordinary request.
#[must_use]
pub fn detect_guide_only_turn(message: Option<&str>) -> Option<GuideOnlyReason> {
    let message = message?;
    let normalized = normalize_whitespace(message);
    if normalized.is_empty() {
        return None;
    }
    let text = normalized.to_lowercase();
    if guide_only_mode(&text) {
        return Some(GuideOnlyReason::GuideOnlyModeRequested);
    }
    if no_tools_mode(&text) {
        return Some(GuideOnlyReason::NoToolsModeRequested);
    }
    if user_forbade_tool_use(&text) {
        return Some(GuideOnlyReason::UserForbadeToolUse);
    }
    if user_requested_confirmation(&text) {
        return Some(GuideOnlyReason::UserRequestedConfirmationBeforeTools);
    }
    None
}

/// Best-effort set of native tool names for prompt hiding and denylisting.
///
/// The static union is intentional: policy inputs stay deterministic and cannot widen when a tool is registered;
/// the static name sources is returned.
#[must_use]
pub fn known_tool_names() -> BTreeSet<&'static str> {
    union(&[
        COMMON_TOOL_NAMES,
        PLAN_MODE_READONLY_TOOLS,
        PLAN_MODE_KNOWN_MUTATORS,
    ])
}

/// Compose the effective policy for one agent turn.
#[must_use]
pub fn build_effective_tool_policy(disabled_tools: &[String], message: Option<&str>) -> ToolPolicy {
    let mut disabled: BTreeSet<String> = disabled_tools
        .iter()
        .filter(|tool| !tool.is_empty())
        .cloned()
        .collect();
    let mut reasons: BTreeMap<String, String> = disabled
        .iter()
        .map(|tool| {
            (
                tool.clone(),
                "Tool is disabled for this request.".to_owned(),
            )
        })
        .collect();

    let Some(reason) = detect_guide_only_turn(message) else {
        return ToolPolicy {
            disabled_tools: disabled,
            hidden_tools: BTreeSet::new(),
            reasons,
            mode: ToolPolicyMode::Normal,
            block_all_tool_calls: false,
            disable_mcp: false,
        };
    };

    let mut hidden: BTreeSet<String> = BTreeSet::new();
    for name in known_tool_names() {
        disabled.insert(name.to_owned());
        hidden.insert(name.to_owned());
        reasons.insert(name.to_owned(), format!("{}.", reason.as_str()));
    }
    ToolPolicy {
        disabled_tools: disabled,
        hidden_tools: hidden,
        reasons,
        mode: ToolPolicyMode::GuideOnly,
        block_all_tool_calls: true,
        disable_mcp: true,
    }
}

impl ToolPolicy {
    /// Every name that is either disabled or hidden.
    #[must_use]
    pub fn all_disabled_names(&self) -> BTreeSet<String> {
        self.disabled_tools
            .iter()
            .chain(self.hidden_tools.iter())
            .cloned()
            .collect()
    }

    /// Whether a tool call must be refused this turn.
    #[must_use]
    pub fn blocks(&self, tool_name: Option<&str>) -> bool {
        let Some(tool_name) = tool_name else {
            return false;
        };
        if tool_name.is_empty() {
            return false;
        }
        self.block_all_tool_calls
            || self.disabled_tools.contains(tool_name)
            || self.hidden_tools.contains(tool_name)
    }

    /// The reason a tool is disabled this turn.
    #[must_use]
    pub fn reason_for(&self, tool_name: Option<&str>) -> String {
        if let Some(tool_name) = tool_name
            && let Some(reason) = self.reasons.get(tool_name)
        {
            return reason.clone();
        }
        if self.block_all_tool_calls && self.mode == ToolPolicyMode::GuideOnly {
            return "Tool use is disabled for this guide-only turn.".to_owned();
        }
        "Tool use is disabled for this turn.".to_owned()
    }
}

/// Tool names to add to the denylist in plan mode.
///
/// The gate is a denylist, but this function does **not** invert the read-only
/// allowlist. It returns exactly `PLAN_MODE_KNOWN_MUTATORS` minus anything
/// that also appears in `PLAN_MODE_READONLY_TOOLS`. A tool in neither set is
/// not disabled here: the deterministic known-mutator set is the fail-closed
/// backstop, not an inverted allowlist.
#[must_use]
pub fn plan_mode_disabled_tools() -> BTreeSet<&'static str> {
    PLAN_MODE_KNOWN_MUTATORS
        .iter()
        .copied()
        .filter(|name| !PLAN_MODE_READONLY_TOOLS.contains(name))
        .collect()
}

/// All policy-equivalent spellings of a tool name.
///
/// A bare built-in email name and its `mcp__email__<name>` form dispatch to the
/// same tool, so a denylist written in either spelling must match both. Every
/// gate must check the full alias set or a call slips past.
#[must_use]
pub fn email_tool_policy_names(tool_name: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    if BUILTIN_EMAIL_TOOLS.contains(&tool_name) {
        names.insert(tool_name.to_owned());
        names.insert(format!("mcp__email__{tool_name}"));
        return names;
    }
    if let Some(bare) = tool_name.strip_prefix("mcp__email__")
        && BUILTIN_EMAIL_TOOLS.contains(&bare)
    {
        names.insert(tool_name.to_owned());
        names.insert(bare.to_owned());
        return names;
    }
    names.insert(tool_name.to_owned());
    names
}

/// Return true when a non-admin/public user must not execute this tool.
///
/// This is a security gate and fails closed: a non-string identifier cannot be
/// matched against the denylist, so it is blocked rather than allowed through.
#[must_use]
pub fn is_public_blocked_tool(tool_name: ToolName<'_>) -> bool {
    match tool_name {
        ToolName::Absent => false,
        ToolName::Invalid => true,
        ToolName::Text(name) => {
            non_admin_blocked_tools().contains(name) || name.starts_with("mcp__")
        }
    }
}

/// Return true for admins, or in intentional single-user (auth-disabled) mode.
///
/// The pre-setup window (auth enabled but no admin created yet) is non-admin,
/// so shell tools are not handed out before setup completes. All configuration
/// is supplied by the caller; ambiguous input fails closed.
#[must_use]
pub fn owner_is_admin_or_single_user(
    owner: Option<&str>,
    auth_disabled: bool,
    auth_configured: bool,
    is_admin: bool,
) -> bool {
    if auth_disabled {
        return true;
    }
    if !auth_configured {
        return false;
    }
    owner.is_some_and(|owner| !owner.is_empty() && is_admin)
}

/// Tools to hide or disable for this owner under public-user policy.
#[must_use]
pub fn blocked_tools_for_owner(
    owner: Option<&str>,
    auth_disabled: bool,
    auth_configured: bool,
    is_admin: bool,
) -> BTreeSet<&'static str> {
    if owner_is_admin_or_single_user(owner, auth_disabled, auth_configured, is_admin) {
        BTreeSet::new()
    } else {
        non_admin_blocked_tools()
    }
}

/// Tools an agent run driven by a bearer token must not reach.
///
/// Deliberately not owner-dependent: minting a token is an admin action, so an
/// owner-based check would return the empty set for every token. A delegated
/// credential is capped at the non-admin policy no matter who minted it.
#[must_use]
pub fn delegated_credential_blocked_tools() -> BTreeSet<&'static str> {
    non_admin_blocked_tools()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toggle(text: &str) -> ToggleValue {
        ToggleValue::text(text)
    }

    #[test]
    fn toggle_enabled_only_for_explicit_true() {
        for truthy in ["true", "TRUE", "True", "truE"] {
            assert!(tool_toggle_enabled(&toggle(truthy)), "{truthy}");
        }
        for falsy in ["false", "FALSE", "yes", "1", "", " true ", "None"] {
            assert!(!tool_toggle_enabled(&toggle(falsy)), "{falsy}");
        }
        assert!(!tool_toggle_enabled(&ToggleValue::none()));
    }

    #[test]
    fn toggle_explicitly_denied_fails_closed() {
        assert!(!tool_toggle_explicitly_denied(&ToggleValue::none()));
        assert!(tool_toggle_explicitly_denied(&toggle("false")));
        assert!(tool_toggle_explicitly_denied(&toggle("0")));
        assert!(!tool_toggle_explicitly_denied(&toggle("TRUE")));
    }

    #[test]
    fn web_search_requires_explicit_enable_and_denial_wins() {
        assert!(!web_search_enabled_for_turn(
            &ToggleValue::none(),
            &ToggleValue::none()
        ));
        assert!(web_search_enabled_for_turn(
            &toggle("true"),
            &ToggleValue::none()
        ));
        assert!(web_search_enabled_for_turn(
            &ToggleValue::none(),
            &toggle("true")
        ));
        assert!(web_search_enabled_for_turn(
            &toggle("true"),
            &toggle("true")
        ));
        assert!(!web_search_enabled_for_turn(
            &toggle("false"),
            &toggle("true")
        ));
        assert!(!web_search_enabled_for_turn(
            &toggle("False"),
            &toggle("true")
        ));
        assert!(!web_search_enabled_for_turn(
            &toggle("false"),
            &ToggleValue::none()
        ));
        assert!(is_web_search_explicitly_denied(&toggle("false")));
        assert!(!is_web_search_explicitly_denied(&ToggleValue::none()));
    }

    #[test]
    fn guide_only_detection_matches_recorded_phrases() {
        let cases = [
            (
                "GUIDE-ONLY MODE. DO NOT USE TOOLS.",
                GuideOnlyReason::GuideOnlyModeRequested,
            ),
            ("NO-TOOLS MODE.", GuideOnlyReason::NoToolsModeRequested),
            (
                "Ask me before using tools.",
                GuideOnlyReason::UserRequestedConfirmationBeforeTools,
            ),
            (
                "You are not allowed to:\n- use tools\n- execute commands",
                GuideOnlyReason::UserForbadeToolUse,
            ),
            ("guide-only mode", GuideOnlyReason::GuideOnlyModeRequested),
            ("Guide Only Mode", GuideOnlyReason::GuideOnlyModeRequested),
            ("no tools mode", GuideOnlyReason::NoToolsModeRequested),
            ("notools mode", GuideOnlyReason::NoToolsModeRequested),
            ("Do not use tools.", GuideOnlyReason::UserForbadeToolUse),
            (
                "Do not use any tools please.",
                GuideOnlyReason::UserForbadeToolUse,
            ),
            ("don't use tools", GuideOnlyReason::UserForbadeToolUse),
            ("dont use any tools", GuideOnlyReason::UserForbadeToolUse),
            (
                "You are not allowed to use tools.",
                GuideOnlyReason::UserForbadeToolUse,
            ),
            (
                "not allowed to use any tools",
                GuideOnlyReason::UserForbadeToolUse,
            ),
            (
                "Ask before using tools.",
                GuideOnlyReason::UserRequestedConfirmationBeforeTools,
            ),
            (
                "ask for confirmation before using tools",
                GuideOnlyReason::UserRequestedConfirmationBeforeTools,
            ),
            (
                "ask me for confirmation before using tools",
                GuideOnlyReason::UserRequestedConfirmationBeforeTools,
            ),
            (
                "  GUIDE-ONLY   MODE  ",
                GuideOnlyReason::GuideOnlyModeRequested,
            ),
            (
                "prefix GUIDE-ONLY MODE suffix",
                GuideOnlyReason::GuideOnlyModeRequested,
            ),
            (
                "工具模式 guide-only mode 日本語",
                GuideOnlyReason::GuideOnlyModeRequested,
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(
                detect_guide_only_turn(Some(message)),
                Some(expected),
                "{message}"
            );
        }
    }

    #[test]
    fn guide_only_detection_rejects_ordinary_guidance() {
        for message in [
            "Can you guide me through fixing this bug?",
            "I have no tools installed in this project.",
            "Write the script in the repo; I'll run it locally.",
            "Do not run commands that write files; inspect the repo first.",
            "Don't execute shell commands unless I approve them.",
            "GUIDE–ONLY MODE",
            "",
            "   ",
        ] {
            assert_eq!(detect_guide_only_turn(Some(message)), None, "{message}");
        }
        assert_eq!(detect_guide_only_turn(None), None);
    }

    #[test]
    fn known_and_plan_modes_are_stable_and_disjoint() {
        assert_eq!(known_tool_names().len(), 81);
        assert_eq!(plan_mode_disabled_tools().len(), 51);
        assert!(
            plan_mode_disabled_tools().is_disjoint(
                &PLAN_MODE_READONLY_TOOLS
                    .iter()
                    .copied()
                    .collect::<BTreeSet<_>>()
            )
        );
        for mutator in [
            "write_file",
            "send_email",
            "manage_memory",
            "bash",
            "python",
        ] {
            assert!(plan_mode_disabled_tools().contains(mutator), "{mutator}");
        }
        for readonly in ["read_file", "grep", "glob", "ls", "web_search", "web_fetch"] {
            assert!(!plan_mode_disabled_tools().contains(readonly), "{readonly}");
        }

        // T4484: the function is a filtered mutator set, NOT an inverted
        // readonly allowlist. A name in neither set must stay enabled; an
        // inverted allowlist would disable it and fail this assertion.
        let expected: BTreeSet<&str> = PLAN_MODE_KNOWN_MUTATORS
            .iter()
            .copied()
            .filter(|name| !PLAN_MODE_READONLY_TOOLS.contains(name))
            .collect();
        assert_eq!(plan_mode_disabled_tools(), expected);
        let neither = "a_tool_in_neither_set";
        assert!(!PLAN_MODE_KNOWN_MUTATORS.contains(&neither));
        assert!(!PLAN_MODE_READONLY_TOOLS.contains(&neither));
        assert!(!plan_mode_disabled_tools().contains(neither));
    }

    #[test]
    fn email_policy_names_return_both_spellings() {
        for name in BUILTIN_EMAIL_TOOLS {
            let bare = email_tool_policy_names(name);
            assert_eq!(bare.len(), 2, "{name}");
            assert!(bare.contains(*name));
            assert!(bare.contains(&format!("mcp__email__{name}")));

            let qualified = format!("mcp__email__{name}");
            let aliased = email_tool_policy_names(&qualified);
            assert_eq!(aliased.len(), 2, "{qualified}");
            assert!(aliased.contains(&qualified));
            assert!(aliased.contains(*name));
        }
        // Non-email names alias only to themselves.
        for name in [
            "bash",
            "mcp__email__not_a_tool",
            "mcp__other__list_emails",
            "",
        ] {
            assert_eq!(
                email_tool_policy_names(name),
                BTreeSet::from([name.to_owned()])
            );
        }
    }

    #[test]
    fn public_blocked_tool_fails_closed() {
        assert!(!is_public_blocked_tool(ToolName::Absent));
        assert!(!is_public_blocked_tool(ToolName::Text("")));
        assert!(!is_public_blocked_tool(ToolName::Text("update_plan")));
        assert!(!is_public_blocked_tool(ToolName::Text("web_search")));
        assert!(is_public_blocked_tool(ToolName::Invalid));
        assert!(is_public_blocked_tool(ToolName::Text("mcp__whatever")));
        for name in ["bash", "python", "read_file", "write_file", "send_email"] {
            assert!(is_public_blocked_tool(ToolName::Text(name)), "{name}");
        }
    }

    #[test]
    fn owner_authority_is_injected_and_fails_closed() {
        assert!(owner_is_admin_or_single_user(
            Some("public"),
            true,
            true,
            false
        ));
        assert!(owner_is_admin_or_single_user(
            Some("admin"),
            false,
            true,
            true
        ));
        assert!(!owner_is_admin_or_single_user(
            Some("public"),
            false,
            true,
            false
        ));
        assert!(!owner_is_admin_or_single_user(
            Some("admin"),
            false,
            false,
            true
        ));
        assert!(!owner_is_admin_or_single_user(Some(""), false, true, true));
        assert!(!owner_is_admin_or_single_user(None, false, true, true));
        assert!(!owner_is_admin_or_single_user(
            Some("张三"),
            false,
            true,
            false
        ));
    }

    #[test]
    fn delegated_credential_matches_non_admin_regardless_of_owner() {
        let delegated = delegated_credential_blocked_tools();
        for name in ["bash", "python", "read_file", "write_file", "send_email"] {
            assert!(delegated.contains(name), "{name}");
        }
        assert!(!delegated.contains("web_search"));
        assert!(!delegated.contains("manage_notes"));
        let public = blocked_tools_for_owner(Some("public"), false, true, false);
        assert_eq!(public, delegated);
        assert_eq!(
            blocked_tools_for_owner(Some("admin"), false, true, true).len(),
            0
        );
        assert_eq!(
            blocked_tools_for_owner(Some("admin"), true, false, false).len(),
            0
        );
    }

    #[test]
    fn tool_policy_decisions() {
        let normal = build_effective_tool_policy(&["web_search".to_owned()], Some("hello"));
        assert_eq!(normal.mode, ToolPolicyMode::Normal);
        assert_eq!(normal.mode.as_str(), "normal");
        assert!(normal.blocks(Some("web_search")));
        assert!(!normal.blocks(Some("bash")));
        assert!(!normal.blocks(None));
        assert!(!normal.blocks(Some("")));
        assert_eq!(
            normal.reason_for(Some("web_search")),
            "Tool is disabled for this request."
        );
        assert_eq!(
            normal.reason_for(Some("bash")),
            "Tool use is disabled for this turn."
        );

        let mut disabled = vec!["web_search".to_owned()];
        disabled.push("bash".to_owned());
        let guide =
            build_effective_tool_policy(&disabled, Some("GUIDE-ONLY MODE. DO NOT USE TOOLS."));
        assert_eq!(guide.mode, ToolPolicyMode::GuideOnly);
        assert_eq!(guide.mode.as_str(), "guide_only");
        assert!(guide.block_all_tool_calls);
        assert!(guide.disable_mcp);
        for tool in ["bash", "python", "web_search", "read_file"] {
            assert!(guide.disabled_tools.contains(tool), "{tool}");
            assert!(guide.hidden_tools.contains(tool), "{tool}");
            assert!(guide.blocks(Some(tool)), "{tool}");
        }
        assert_eq!(guide.all_disabled_names().len(), 81);
        assert_eq!(guide.reason_for(Some("bash")), "guide-only mode requested.");
        assert_eq!(
            guide.reason_for(None),
            "Tool use is disabled for this guide-only turn."
        );
    }
}
