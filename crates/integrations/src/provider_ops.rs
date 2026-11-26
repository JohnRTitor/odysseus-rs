//! Pure provider/MCP decisions (Phase 24 §24.5).
//!
//! Ports the decision halves of `src/builtin_mcp.py`, `src/mcp_manager.py`,
//! `mcp_servers/memory_server.py`, `src/tool_execution.py`,
//! `src/webhook_manager.py` and the plugin-bundle routes in `codex_routes.py`.
//! Every item here is a value: env flags arrive as strings, executables and
//! caches as injected predicates, tool results as already-joined data. The
//! caller owns the subprocess, the event loop and the HTTP response — none of
//! which belong in a decision that must be testable without IO.

use std::collections::{BTreeMap, BTreeSet};

/// The built-in Python MCP servers, in registration order
/// (`builtin_mcp.py:73-79`). `bash`/`python`/`filesystem`/`web_search` were
/// folded into native execution and deliberately are not here.
pub const BUILTIN_PYTHON_SERVERS: [(&str, &str, &str); 4] = [
    (
        "image_gen",
        "mcp_servers/image_gen_server.py",
        "Built-in: Image Generation",
    ),
    ("memory", "mcp_servers/memory_server.py", "Built-in: Memory"),
    ("rag", "mcp_servers/rag_server.py", "Built-in: RAG"),
    ("email", "mcp_servers/email_server.py", "Built-in: Email"),
];

/// The npx-based built-in (`builtin_mcp.py:81-87`).
pub const PLAYWRIGHT_COMMAND: &str = "npx";
/// Playwright MCP package spec, pinned in Python order.
pub const PLAYWRIGHT_ARGS: [&str; 5] = [
    "-y",
    "@playwright/mcp@latest",
    "--headless",
    "--caps",
    "vision",
];

/// The two truthy spellings accepted by `ODYSSEUS_DISABLE_MCP` and
/// `ODYSSEUS_BROWSER_MCP_REQUIRE_CACHE` (`builtin_mcp.py:89-90`).
#[must_use]
pub fn env_flag(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// The browser flags use an inverted grammar: any value other than
/// `0`/`false`/`no` enables the flag, and an unset flag defaults to enabled
/// (`builtin_mcp.py:101-115`).
#[must_use]
pub fn browser_toggle_enabled(value: Option<&str>) -> bool {
    !matches!(
        value.unwrap_or("1").to_ascii_lowercase().as_str(),
        "0" | "false" | "no"
    )
}

/// Ports the identity-hint loop in `mcp_manager.py:219-227`.
///
/// Keys are matched case-insensitively on four substrings; values are joined
/// in the environment's insertion order so two accounts stay distinguishable.
#[must_use]
pub fn identity_hints(env: &[(&str, &str)]) -> String {
    let hints: Vec<&str> = env
        .iter()
        .filter(|(key, _)| {
            let key = key.to_ascii_lowercase();
            ["email_address", "account", "user", "username"]
                .iter()
                .any(|token| key.contains(token))
        })
        .map(|(_, value)| *value)
        .collect();
    hints.join(", ")
}

/// What `_find_npx` is allowed to inspect. The strings are supplied by the
/// caller so discovery stays a pure function of an injected environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NpxLookup<'a> {
    /// Result of `which_tool("npx")`.
    pub on_path: Option<&'a str>,
    /// Whether the Windows shim grammar applies.
    pub windows: bool,
    /// Expanded `%APPDATA%`.
    pub appdata: &'a str,
    /// Expanded home directory.
    pub home: &'a str,
    /// Result of `which_tool("node")`.
    pub node_on_path: Option<&'a str>,
}

/// Ports `_find_npx` (`builtin_mcp.py:22-58`) with an injected file probe.
#[must_use]
pub fn find_npx(lookup: &NpxLookup<'_>, file_exists: impl Fn(&str) -> bool) -> String {
    if let Some(npx) = lookup.on_path {
        return npx.to_owned();
    }
    if lookup.windows {
        let candidates = [
            format!("{}/npm/npx.cmd", lookup.appdata),
            "C:\\Program Files\\nodejs\\npx.cmd".to_owned(),
        ];
        for candidate in candidates {
            if file_exists(&candidate) {
                return candidate;
            }
        }
        if let Some(node) = lookup.node_on_path {
            let candidate = format!("{node}/npx.cmd");
            if file_exists(&candidate) {
                return candidate;
            }
        }
        return "npx.cmd".to_owned();
    }
    for candidate in [
        format!("{}/.npm-global/bin/npx", lookup.home),
        format!("{}/.local/bin/npx", lookup.home),
        "/usr/local/bin/npx".to_owned(),
        "/usr/bin/npx".to_owned(),
    ] {
        if file_exists(&candidate) {
            return candidate;
        }
    }
    if let Some(node) = lookup.node_on_path {
        let candidate = format!("{node}/npx");
        if file_exists(&candidate) {
            return candidate;
        }
    }
    "npx".to_owned()
}

/// Ports `_find_browser_executable` (`builtin_mcp.py:117-137`).
#[must_use]
pub fn find_browser_executable(
    configured: &str,
    which: impl Fn(&str) -> Option<String>,
    file_exists: impl Fn(&str) -> bool,
) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_owned();
    }
    for name in ["google-chrome", "chromium", "chromium-browser"] {
        if let Some(path) = which(name) {
            return path;
        }
    }
    for candidate in [
        "/opt/google/chrome/chrome",
        "/usr/bin/google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
    ] {
        if file_exists(candidate) {
            return candidate.to_owned();
        }
    }
    String::new()
}

/// Ports `_browser_mcp_args` (`builtin_mcp.py:140-154`).
#[must_use]
pub fn browser_mcp_args(
    base_args: &[&str],
    executable: &str,
    isolated: bool,
    no_sandbox: bool,
) -> Vec<String> {
    let mut args: Vec<String> = base_args.iter().map(|arg| (*arg).to_owned()).collect();
    if !args.iter().any(|arg| arg == "--executable-path") && !executable.is_empty() {
        args.extend(["--executable-path".to_owned(), executable.to_owned()]);
    }
    if isolated
        && !args.iter().any(|arg| arg == "--isolated")
        && !args.iter().any(|arg| arg == "--user-data-dir")
    {
        args.push("--isolated".to_owned());
    }
    if no_sandbox
        && !args.iter().any(|arg| arg == "--no-sandbox")
        && !args.iter().any(|arg| arg == "--sandbox")
    {
        args.push("--no-sandbox".to_owned());
    }
    args
}

/// Ports `builtin_python_env`: the app root comes first, but an existing
/// `PYTHONPATH` is preserved so container/dev site-packages stay importable.
#[must_use]
pub fn builtin_python_env(base_dir: &str, existing: &str, separator: char) -> String {
    let mut parts = vec![base_dir.to_owned()];
    for item in existing.split(separator) {
        if !item.is_empty() && !parts.iter().any(|part| part == item) {
            parts.push(item.to_owned());
        }
    }
    parts.join(&separator.to_string())
}

/// One built-in server the caller should connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// Server id used for tool qualification.
    pub server_id: String,
    /// Display name.
    pub name: String,
    /// Command to launch.
    pub command: String,
    /// Command arguments.
    pub args: Vec<String>,
    /// `PYTHONPATH` for Python stdio servers.
    pub pythonpath: Option<String>,
}

/// The whole startup decision, including the browser's 3 s delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinRegistrationPlan {
    /// Python stdio servers whose scripts exist.
    pub python_servers: Vec<Registration>,
    /// The npx server, started only when its package is available.
    pub browser: Option<Registration>,
}

/// Ports `register_builtin_servers`: the kill switch suppresses everything, a
/// missing script is skipped, and the browser is always the last registration.
#[must_use]
pub fn builtin_registration_plan(
    mcp_disabled: bool,
    available_scripts: &BTreeSet<&str>,
    base_dir: &str,
    python: &str,
    npx: &str,
    browser_args: Vec<String>,
) -> BuiltinRegistrationPlan {
    if mcp_disabled {
        return BuiltinRegistrationPlan {
            python_servers: Vec::new(),
            browser: None,
        };
    }
    let python_servers = BUILTIN_PYTHON_SERVERS
        .iter()
        .filter(|(_, script, _)| available_scripts.contains(script))
        .map(|(id, script, name)| Registration {
            server_id: (*id).to_owned(),
            name: (*name).to_owned(),
            command: python.to_owned(),
            args: vec![format!("{base_dir}/{script}")],
            pythonpath: Some(base_dir.to_owned()),
        })
        .collect();
    BuiltinRegistrationPlan {
        python_servers,
        browser: Some(Registration {
            server_id: "builtin_browser".to_owned(),
            name: "Built-in: Browser".to_owned(),
            command: npx.to_owned(),
            args: browser_args,
            pythonpath: None,
        }),
    }
}

/// Ports `_npx_package_from_args`: `-y <pkg>` wins, otherwise the first
/// non-flag argument. `None` skips the cache check entirely.
#[must_use]
pub fn npx_package_from_args<'a>(args: &'a [&'a str]) -> Option<&'a str> {
    if let Some(index) = args.iter().position(|arg| *arg == "-y") {
        return args
            .get(index + 1)
            .copied()
            .filter(|arg| !arg.starts_with('-'));
    }
    args.iter().copied().find(|arg| !arg.starts_with('-'))
}

/// Ports `_npx_package_name`: strip a version suffix, keeping a scoped name.
#[must_use]
pub fn npx_package_name(spec: &str) -> &str {
    if spec.is_empty() {
        return spec;
    }
    if let Some(scoped) = spec.strip_prefix('@') {
        let parts: Vec<&str> = scoped.splitn(2, '@').collect();
        return if parts.len() == 2 {
            &spec[..spec.len() - parts[1].len() - 1]
        } else {
            spec
        };
    }
    spec.split('@').next().unwrap_or(spec)
}

/// The browser cache gate (`builtin_mcp.py:210-225`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheProbeDecision {
    /// Connect: no cache requirement, or the package is already cached.
    Connect,
    /// Run `npx --no-install <pkg> --version` before connecting.
    Probe,
    /// Skip the server: the package is absent in a locked-down install.
    SkipNotCached,
}

/// Ports the `BROWSER_MCP_REQUIRE_CACHE` branch.
#[must_use]
pub fn cache_probe_decision(
    require_cache: bool,
    package_spec: Option<&str>,
    in_npx_cache: bool,
) -> CacheProbeDecision {
    if !require_cache || package_spec.is_none() {
        return CacheProbeDecision::Connect;
    }
    if in_npx_cache {
        return CacheProbeDecision::Connect;
    }
    CacheProbeDecision::Probe
}

/// Ports `_is_npx_package_cached`'s final success test.
#[must_use]
pub const fn npx_cache_probe_result(exit_zero: bool, stdout_nonempty: bool) -> bool {
    exit_zero && stdout_nonempty
}

/// Why an `npx --no-install` probe stopped (`builtin_mcp.py:352-395`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeInterruption {
    /// No interruption.
    Completed,
    /// Five-second timeout.
    TimedOut,
    /// Shutdown cancellation.
    Cancelled,
}

/// What the caller must do with the child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapAction {
    /// Nothing to clean up.
    None,
    /// Kill, await, then return `false`.
    KillReapReturnFalse,
    /// Kill, await, then re-raise the cancellation.
    KillReapPropagate,
}

impl ReapAction {
    /// Whether a child must be killed and awaited.
    #[must_use]
    pub const fn must_reap(self) -> bool {
        !matches!(self, Self::None)
    }
}

/// Cancellation reaping decision: F313-style strong references do not make an
/// orphaned subprocess acceptable (`builtin_mcp.py:376-393`).
#[must_use]
pub const fn reap_action(interruption: ProbeInterruption) -> ReapAction {
    match interruption {
        ProbeInterruption::Completed => ReapAction::None,
        ProbeInterruption::TimedOut => ReapAction::KillReapReturnFalse,
        ProbeInterruption::Cancelled => ReapAction::KillReapPropagate,
    }
}

/// Background tasks scheduled by startup hold a strong reference until done,
/// with a done callback that discards the reference (`builtin_mcp.py:62-72`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTracking {
    /// `create_task` + `_BG_TASKS.add` + `add_done_callback(discard)`.
    TrackedAndDiscardedOnDone,
    /// Bare `create_task` (never used by the built-in registration path).
    Untracked,
}

/// The tracking decision for every built-in registration task.
#[must_use]
pub const fn builtin_task_tracking() -> TaskTracking {
    TaskTracking::TrackedAndDiscardedOnDone
}

// --- T4421: annotations on the HTTP MCP transport ---

/// A boolean hint from an MCP tool annotation; absence stays `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationHint {
    /// The server affirms the property.
    Yes,
    /// The server denies the property.
    No,
}

/// The two annotations plan mode reads (`mcp_manager.py:107-135`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HttpAnnotations {
    /// `readOnlyHint`.
    pub read_only_hint: Option<AnnotationHint>,
    /// `destructiveHint`.
    pub destructive_hint: Option<AnnotationHint>,
}

/// Whether the transport carried the `annotations` field at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationPresence {
    /// Stdio/SSE collect the field, and HTTP must do the same.
    Collected,
    /// The field was dropped on the wire (today's HTTP transport).
    Omitted,
}

/// Ports the HTTP `list_tools` annotation collection.
///
/// When `schema_has_annotations` is false the result is deliberately
/// `Omitted` with no hints: an absent field must not be mistaken for a read
/// claim. The caller can still apply the name heuristic, but no annotation
/// may promote that tool.
#[must_use]
pub fn collect_http_annotations(
    schema_has_annotations: bool,
    read_only: Option<bool>,
    destructive: Option<bool>,
) -> (AnnotationPresence, HttpAnnotations) {
    let hint = |value: Option<bool>| match value {
        Some(true) => Some(AnnotationHint::Yes),
        Some(false) => Some(AnnotationHint::No),
        None => None,
    };
    if !schema_has_annotations {
        return (AnnotationPresence::Omitted, HttpAnnotations::default());
    }
    (
        AnnotationPresence::Collected,
        HttpAnnotations {
            read_only_hint: hint(read_only),
            destructive_hint: hint(destructive),
        },
    )
}

/// Whether a hint may promote a tool to read-only in plan mode.
#[must_use]
pub const fn annotation_may_promote(presence: AnnotationPresence) -> bool {
    matches!(presence, AnnotationPresence::Collected)
}

/// Name prefixes that count as a clear read when no usable hint exists.
const READ_ONLY_VERBS: &[&str] = &[
    "list", "get", "read", "search", "fetch", "query", "find", "describe", "show", "view",
    "lookup", "count", "status", "info", "inspect", "summar",
];

/// Ports `mcp_tool_is_readonly` with the annotations collected by the caller.
#[must_use]
pub fn http_tool_is_readonly(name: &str, annotations: HttpAnnotations) -> bool {
    if annotations.read_only_hint == Some(AnnotationHint::Yes) {
        return true;
    }
    if annotations.read_only_hint == Some(AnnotationHint::No)
        || annotations.destructive_hint == Some(AnnotationHint::Yes)
    {
        return false;
    }
    let name = name.to_ascii_lowercase();
    READ_ONLY_VERBS.iter().any(|verb| name.starts_with(verb))
}

/// One tool from an HTTP server, with the transport's annotation presence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTool<'a> {
    /// Bare tool name.
    pub name: &'a str,
    /// Whether the transport collected the annotation field.
    pub presence: AnnotationPresence,
    /// Collected hints, if any.
    pub annotations: HttpAnnotations,
}

/// The plan-mode block for one or more HTTP servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanModeBlock {
    /// Server id → tool names to hide.
    pub disabled: BTreeMap<String, BTreeSet<String>>,
    /// Qualified names to reject at execution time.
    pub qualified: BTreeSet<String>,
}

/// Ports `plan_mode_blocked_mcp` for HTTP-transport tools.
#[must_use]
pub fn http_plan_mode_block<'a>(
    servers: impl IntoIterator<Item = (&'a str, &'a [HttpTool<'a>])>,
) -> PlanModeBlock {
    let mut block = PlanModeBlock {
        disabled: BTreeMap::new(),
        qualified: BTreeSet::new(),
    };
    for (server, tools) in servers {
        for tool in tools {
            if !http_tool_is_readonly(tool.name, tool.annotations) {
                block
                    .disabled
                    .entry(server.to_owned())
                    .or_default()
                    .insert(tool.name.to_owned());
                block
                    .qualified
                    .insert(qualified_mcp_name(server, tool.name));
            }
        }
    }
    block
}

/// The `mcp__<server>__<tool>` name used by the executor.
#[must_use]
pub fn qualified_mcp_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

// --- T4423: built-in tool bodies ---

/// The four built-in legacy tool names with a real body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinTool {
    /// Personal-document RAG management.
    ManageRag,
    /// Owner-scoped persistent memory.
    ManageMemory,
    /// Playwright MCP browser.
    BuiltinBrowser,
    /// Deliberately removed image generation.
    GenerateImage,
}

/// Resolves a legacy tool name to its built-in body.
#[must_use]
pub fn builtin_tool(name: &str) -> Option<BuiltinTool> {
    match name {
        "manage_rag" => Some(BuiltinTool::ManageRag),
        "manage_memory" => Some(BuiltinTool::ManageMemory),
        "builtin_browser" => Some(BuiltinTool::BuiltinBrowser),
        "generate_image" => Some(BuiltinTool::GenerateImage),
        _ => None,
    }
}

/// Where a built-in name is handled. No execution happens in this module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandlerTarget {
    /// The personal-docs manager (`do_manage_rag`).
    PersonalDocs,
    /// The owner-scoped memory service (`do_manage_memory` / memory MCP).
    MemoryService,
    /// The real stdio Playwright client registered as `builtin_browser`.
    StdioPlaywright,
    /// An explicitly removed body, with the reason to surface to callers.
    Removed(&'static str),
}

/// The recorded reason `generate_image` has no built-in MCP body here.
pub const GENERATE_IMAGE_REMOVED: &str = "generate_image has no built-in MCP body: image generation is F175, not one of the shipped F325 stdio servers";

/// Ports the name → handler decision table without running any handler.
#[must_use]
pub const fn handler_for(tool: BuiltinTool) -> HandlerTarget {
    match tool {
        BuiltinTool::ManageRag => HandlerTarget::PersonalDocs,
        BuiltinTool::ManageMemory => HandlerTarget::MemoryService,
        BuiltinTool::BuiltinBrowser => HandlerTarget::StdioPlaywright,
        BuiltinTool::GenerateImage => HandlerTarget::Removed(GENERATE_IMAGE_REMOVED),
    }
}

/// The three `manage_rag` actions (`ai_interaction.py:529`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RagAction {
    /// List indexed directories and files.
    List,
    /// Index a directory (expanded by the caller).
    AddDirectory(String),
    /// Remove one indexed directory.
    RemoveDirectory(String),
}

/// Parses the line-oriented `manage_rag` body, validating required arguments.
pub fn parse_manage_rag(content: &str) -> Result<RagAction, String> {
    let lines: Vec<&str> = content.trim().lines().collect();
    let action = lines
        .first()
        .map_or_else(String::new, |line| line.trim().to_ascii_lowercase());
    match action.as_str() {
        "list" => Ok(RagAction::List),
        "add_directory" | "remove_directory" => {
            let Some(directory) = lines.get(1).map(|line| line.trim()) else {
                return Err(format!("{action} needs line 2: directory path"));
            };
            if directory.is_empty() {
                return Err(format!("{action} needs line 2: directory path"));
            }
            if action == "add_directory" {
                Ok(RagAction::AddDirectory(directory.to_owned()))
            } else {
                Ok(RagAction::RemoveDirectory(directory.to_owned()))
            }
        }
        other => Err(format!(
            "Unknown action '{other}'. Use: list, add_directory, remove_directory"
        )),
    }
}

/// Args parsed from the line-oriented `manage_memory` body
/// (`tool_execution.py:601`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryAction {
    /// Lowercased first line.
    pub action: String,
    /// `text` for add/search/edit.
    pub text: String,
    /// Lowercased category for add/list.
    pub category: String,
    /// `memory_id` for edit/delete.
    pub memory_id: String,
}

/// Ports `_parse_manage_memory` exactly, including the empty-string fields
/// Python writes for actions that do not use them.
#[must_use]
pub fn parse_manage_memory(content: &str) -> MemoryAction {
    let lines: Vec<&str> = content.trim().lines().collect();
    let line = |index: usize| lines.get(index).map_or("", |line| line.trim());
    let action = line(0).to_ascii_lowercase();
    let mut parsed = MemoryAction {
        action: action.clone(),
        ..MemoryAction::default()
    };
    match action.as_str() {
        "add" => {
            line(1).clone_into(&mut parsed.text);
            parsed.category = line(2).to_ascii_lowercase();
        }
        "edit" => {
            line(1).clone_into(&mut parsed.memory_id);
            line(2).clone_into(&mut parsed.text);
        }
        "delete" => line(1).clone_into(&mut parsed.memory_id),
        "search" => line(1).clone_into(&mut parsed.text),
        "list" => parsed.category = line(1).to_ascii_lowercase(),
        _ => {}
    }
    parsed
}

/// The env keys the memory MCP accepts (`mcp_servers/memory_server.py:25`).
pub const MEMORY_OWNER_ENV_KEYS: [&str; 2] = ["ODYSSEUS_MCP_MEMORY_OWNER", "ODYSSEUS_MEMORY_OWNER"];

/// The exact fail-closed error when an owner-scoped store has no owner env.
pub const OWNER_SCOPE_ERROR: &str = "Error: Memory MCP owner is not configured for an owner-scoped memory store. Set ODYSSEUS_MCP_MEMORY_OWNER for this server or use the owner-aware native memory tool.";

/// The exact error for an unreadable store in a read-modify-write path.
pub const UNREADABLE_STORE_ERROR: &str = "Error: Memory store is temporarily unreadable — nothing was saved. Repair or restore memory.json, then retry.";

/// One memory record as the MCP server sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    /// The entry's stored owner (`None` is a legacy ownerless row).
    pub owner: Option<String>,
    /// Entry text, unused by the scoping decision.
    pub text: String,
}

impl MemoryEntry {
    fn owner_token(&self) -> Option<&str> {
        self.owner
            .as_deref()
            .map(str::trim)
            .filter(|owner| !owner.is_empty())
    }
}

/// The result of scoping the memory store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryScope {
    /// Visible entry indexes, and the configured owner (if any).
    Visible {
        /// Configured owner, `None` in single-user mode.
        owner: Option<String>,
        /// Indexes into the caller's entry slice, in storage order.
        indexes: Vec<usize>,
    },
    /// Refused with an exact reason.
    Blocked(&'static str),
}

/// Ports `_scope_entries` (`mcp_servers/memory_server.py:40-88`).
///
/// A read-modify-write caller must fail on an unreadable store instead of
/// saving one new entry over an empty list. An ownerless caller may only see
/// ownerless rows, and an owner-scoped store with no env owner is refused.
#[must_use]
pub fn scope_memory_entries(
    env: &[(&str, &str)],
    entries: &[MemoryEntry],
    for_update: bool,
    store_unreadable: bool,
) -> MemoryScope {
    if for_update && store_unreadable {
        return MemoryScope::Blocked(UNREADABLE_STORE_ERROR);
    }
    let owner = MEMORY_OWNER_ENV_KEYS
        .iter()
        .filter_map(|key| env.iter().find(|(name, _)| name == key))
        .find_map(|(_, value)| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        });
    let owner_scoped_store = entries.iter().any(|entry| entry.owner_token().is_some());
    if owner.is_none() && owner_scoped_store {
        return MemoryScope::Blocked(OWNER_SCOPE_ERROR);
    }
    let indexes = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| match &owner {
            Some(owner) => entry.owner_token() == Some(owner.as_str()),
            None => entry.owner_token().is_none(),
        })
        .map(|(index, _)| index)
        .collect();
    MemoryScope::Visible { owner, indexes }
}

/// The argument the email MCP uses to carry the caller's owner.
pub const EMAIL_MCP_OWNER_ARG: &str = "_odysseus_owner";

/// Adds the owner argument only to qualified email MCP tools
/// (`tool_execution.py:1296-1319`).
pub fn add_owner_arg(args: &mut BTreeMap<String, String>, qualified: &str, owner: Option<&str>) {
    if qualified.starts_with("mcp__email__")
        && let Some(owner) = owner
    {
        args.insert(EMAIL_MCP_OWNER_ARG.to_owned(), owner.to_owned());
    }
}

// --- T4425: plugin ZIP payload decision ---

/// The two plugin bundles served by the Python routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginBundle {
    /// `/api/codex/plugin.zip`.
    Codex,
    /// `/api/claude/plugin.zip`.
    Claude,
}

/// A file that would be written into the ZIP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginEntry {
    /// Path relative to the bundle root on disk.
    pub source: Box<str>,
    /// Name inside the ZIP.
    pub zip_path: Box<str>,
}

/// The complete payload decision, with no asset bytes attached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginZipPlan {
    /// `Content-Disposition` filename.
    pub filename: &'static str,
    /// Zip entries in deterministic order.
    pub entries: Vec<PluginEntry>,
}

/// The Codex manifest fields, pinned from `.codex-plugin/plugin.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginManifest {
    /// Plugin name.
    pub name: &'static str,
    /// Manifest version.
    pub version: &'static str,
    /// Skills directory.
    pub skills: &'static str,
}

/// The shipped Codex manifest identity.
#[must_use]
pub const fn codex_manifest() -> PluginManifest {
    PluginManifest {
        name: "odysseus",
        version: "0.1.1",
        skills: "./skills/",
    }
}

/// Ports the `plugin_zip` routes' file selection (`codex_routes.py:218-231,891-907`).
///
/// `available` holds paths relative to the bundle root. Directories,
/// `__pycache__` parts and `.pyc` files are skipped, and the Claude bundle only
/// ships the `skills/` subtree so extraction into `~/.claude/` stays clean.
/// A missing root is a 404-equivalent `None`.
#[must_use]
#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Python filters `path.suffix == '.pyc'` case-sensitively; broadening it would change the shipped file list"
)]
pub fn plugin_zip_plan(
    bundle: PluginBundle,
    root_exists: bool,
    available: &[&str],
) -> Option<PluginZipPlan> {
    if !root_exists {
        return None;
    }
    let (filename, prefix, only_skills) = match bundle {
        PluginBundle::Codex => ("odysseus-codex-plugin.zip", "odysseus/", false),
        PluginBundle::Claude => ("odysseus-claude-skill.zip", "", true),
    };
    let mut sources: Vec<&str> = available
        .iter()
        .copied()
        .filter(|path| !only_skills || path.starts_with("skills/"))
        .filter(|path| !path.split('/').any(|part| part == "__pycache__"))
        .filter(|path| !path.ends_with(".pyc"))
        .collect();
    sources.sort_unstable();
    let entries = sources
        .into_iter()
        .map(|source| PluginEntry {
            source: source.into(),
            zip_path: format!("{prefix}{source}").into(),
        })
        .collect();
    Some(PluginZipPlan { filename, entries })
}

// --- T4426: the sync-context webhook task lifetime ---

/// The allowed webhook events (`webhook_manager.py:22-27`).
pub const ALLOWED_EVENTS: [&str; 4] = [
    "chat.completed",
    "chat.message",
    "session.created",
    "webhook.test",
];

/// Where `fire_and_forget` was called from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FireContext {
    /// An event loop is running in this thread.
    Async,
    /// A sync caller, with or without a running loop to submit to.
    Sync {
        /// Whether the stored loop is running.
        loop_running: bool,
    },
}

/// How the event was scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookSpawn {
    /// `_spawn_tracked`: added to `_bg_tasks` with a done callback.
    Tracked,
    /// `run_coroutine_threadsafe`: the future is **not** added to `_bg_tasks`.
    ThreadsafeUntracked,
    /// Not scheduled (unknown event, or no running loop in a sync caller).
    Dropped,
}

/// The corrected F313 lifetime claim for the chosen branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifetimeClaim {
    /// A strong set reference protects the in-flight asyncio task.
    AsyncStrongReferenceSet,
    /// The sync branch relies on the caller/loop holding the future, not on
    /// `_bg_tasks`; calling this "never GC'd" is stronger than the source says.
    SyncFutureUntracked,
}

/// Ports `fire_and_forget`'s branch order: event gate, then loop detection.
#[must_use]
pub fn fire_and_forget_decision(event: &str, context: FireContext) -> WebhookSpawn {
    if !ALLOWED_EVENTS.contains(&event) {
        return WebhookSpawn::Dropped;
    }
    match context {
        FireContext::Async => WebhookSpawn::Tracked,
        FireContext::Sync { loop_running: true } => WebhookSpawn::ThreadsafeUntracked,
        FireContext::Sync {
            loop_running: false,
        } => WebhookSpawn::Dropped,
    }
}

/// Every delivery launched from `fire()` is tracked, whatever the entry branch.
#[must_use]
pub const fn delivery_spawn_decision() -> WebhookSpawn {
    WebhookSpawn::Tracked
}

/// The accurate F313 wording for a scheduled event.
#[must_use]
pub const fn lifetime_claim(spawn: WebhookSpawn) -> Option<LifetimeClaim> {
    match spawn {
        WebhookSpawn::Tracked => Some(LifetimeClaim::AsyncStrongReferenceSet),
        WebhookSpawn::ThreadsafeUntracked => Some(LifetimeClaim::SyncFutureUntracked),
        WebhookSpawn::Dropped => None,
    }
}
