//! Pure MCP trust decisions: result integrity, prompt-hint bounds and plan-mode gating.
//!
//! This module is intentionally free of transport, clocks and IO. It ports the
//! decision halves of `src/mcp_manager.py` (`_do_call`, `_sanitize_schema_token`,
//! `_format_mcp_params`, `mcp_tool_is_readonly`, `plan_mode_blocked_mcp`) and the
//! MCP slice of `src/tool_capabilities.py` (`capabilities_for_tool`,
//! `tool_result_should_arm_gate`). The caller owns the MCP session and the
//! `odysseus-tools` gate; this module supplies the values and verdicts they
//! feed, so a security decision cannot be smuggled through a transport layer.
//!
//! Two boundaries matter and are kept separate:
//!
//! 1. Every MCP result is third-party data. An `isError: true` status routes the
//!    server text to `stderr`, sets `untrusted_content` and **arms** the tool
//!    gate — a failure status never promotes attacker-controlled text to
//!    trusted content.
//! 2. Anything whose safety is ambiguous fails closed. A tool with missing or
//!    contradictory hints is not read-only in plan mode, and an MCP tool with no
//!    static classification may not run after untrusted context has entered a
//!    run.

/// Maximum number of schema parameters rendered into a prompt hint (`_MCP_PARAM_MAX`).
pub const MCP_PARAM_MAX: usize = 12;
/// Maximum number of characters kept from one sanitized name or type (`_MCP_TOKEN_MAX`).
pub const MCP_TOKEN_MAX: usize = 40;
/// Total character cap for a rendered hint, including its ellipsis (`_MCP_HINT_MAX`).
pub const MCP_HINT_MAX: usize = 300;

/// The server-reported outcome of one MCP tool call (the Python `isError` flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStatus {
    /// The server did not report an error.
    Success,
    /// The server set `isError: true`; its text is an error surface.
    Error,
}

/// What a tool result does to the run's tool gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateSignal {
    /// Model-visible untrusted content entered the run; arm the gate.
    Arms,
    /// No producer content crossed the boundary; leave the gate unchanged.
    Unchanged,
}

/// A tool result in the shape the Python MCP adapter returns to the agent loop.
///
/// `stdout`, `stderr` and `untrusted_content` mirror the result dictionary
/// verbatim so the downstream gate accepts them without reinterpretation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallResult {
    /// Text produced by a successful call (empty when the call failed).
    pub stdout: String,
    /// Text produced by a failed call (empty when the call succeeded).
    pub stderr: String,
    /// Whether the server marked the call as an error.
    pub status: CallStatus,
    /// Producer assertion that the payload came from an untrusted source.
    ///
    /// Set only when an error result carried server text, exactly as
    /// `McpManager._do_call` does. Successful MCP text is also external data and
    /// is covered by [`CallResult::gate_signal`].
    pub untrusted_content: bool,
}

impl CallResult {
    /// The process-style exit code of the result: `1` for an error, `0` otherwise.
    #[must_use]
    pub const fn exit_code(&self) -> i32 {
        match self.status {
            CallStatus::Success => 0,
            CallStatus::Error => 1,
        }
    }

    /// Whether this result must arm the tool gate.
    ///
    /// The explicit producer marker wins, and failure status cannot suppress
    /// model-visible text: a non-empty `stderr` arms the gate even if a caller
    /// built the result without `untrusted_content`.
    #[must_use]
    pub const fn gate_signal(&self) -> GateSignal {
        if self.untrusted_content || !self.stdout.is_empty() || !self.stderr.is_empty() {
            GateSignal::Arms
        } else {
            GateSignal::Unchanged
        }
    }
}

/// Adapt joined MCP content text and its `isError` status to a tool result.
///
/// The joining of content blocks belongs to the transport; the routing and
/// integrity marker do not. Failed output goes only to `stderr`, succeeds only
/// to `stdout`, and an error that carried text sets `untrusted_content`.
#[must_use]
pub fn adapt_call_result(output: &str, status: CallStatus) -> CallResult {
    let failed = status == CallStatus::Error;
    CallResult {
        stdout: if failed {
            String::new()
        } else {
            output.to_owned()
        },
        stderr: if failed {
            output.to_owned()
        } else {
            String::new()
        },
        status,
        untrusted_content: failed && !output.is_empty(),
    }
}

/// Whether a tool result arms the gate (free-function form of [`CallResult::gate_signal`]).
#[must_use]
pub const fn should_arm_gate(result: &CallResult) -> GateSignal {
    result.gate_signal()
}

/// Whether a schema property is listed in the schema's `required` array.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamRequirement {
    /// The property must be supplied.
    Required,
    /// The property may be omitted.
    Optional,
}

/// One untrusted JSON-Schema property, reduced to the fields the hint renders.
///
/// The caller maps a parsed schema's `properties` object into these values;
/// descriptions and nested schema details never reach the prompt hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamSpec<'a> {
    /// The server-controlled property name.
    pub name: &'a str,
    /// The coarse type token: the JSON-Schema `type` value, joined with `|` for arrays.
    pub type_name: &'a str,
    /// Whether the property appeared in the schema's `required` array.
    pub requirement: ParamRequirement,
}

impl<'a> ParamSpec<'a> {
    /// Build a required property descriptor.
    #[must_use]
    pub const fn required(name: &'a str, type_name: &'a str) -> Self {
        Self {
            name,
            type_name,
            requirement: ParamRequirement::Required,
        }
    }

    /// Build an optional property descriptor.
    #[must_use]
    pub const fn optional(name: &'a str, type_name: &'a str) -> Self {
        Self {
            name,
            type_name,
            requirement: ParamRequirement::Optional,
        }
    }
}

/// Keep at most `limit` characters and append `…` when the input was longer.
///
/// Counting characters (not bytes) preserves Python's slice semantics for
/// multi-byte names and never cuts a UTF-8 sequence in half.
fn truncate_with_ellipsis(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let end = text
        .char_indices()
        .nth(limit)
        .map_or(text.len(), |(index, _)| index);
    let mut out = String::with_capacity(end + '…'.len_utf8());
    out.push_str(text[..end].trim_end());
    out.push('…');
    out
}

/// Sanitize one server-controlled JSON-Schema token for prompt interpolation.
///
/// Control characters and all whitespace collapse to single spaces, leading
/// and trailing spaces are dropped, and the result is capped at
/// [`MCP_TOKEN_MAX`] characters plus an ellipsis. Normal short identifiers pass
/// through unchanged.
#[must_use]
pub fn sanitize_schema_token(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for ch in value.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(ch);
    }
    truncate_with_ellipsis(&out, MCP_TOKEN_MAX)
}

/// Render bounded parameter names, coarse types and required-ness for a prompt.
///
/// `property_count` is the total number of schema properties, which may exceed
/// `parameters.len()` if the caller already cropped the mapping; the overflow
/// marker uses the total so a hostile schema cannot hide its size. At most
/// [`MCP_PARAM_MAX`] parameters are rendered and the whole hint is capped at
/// [`MCP_HINT_MAX`] characters.
#[must_use]
pub fn format_param_hint(parameters: &[ParamSpec<'_>], property_count: usize) -> String {
    let rendered = parameters.len().min(MCP_PARAM_MAX);
    if rendered == 0 {
        return String::new();
    }

    let mut parts = Vec::with_capacity(rendered + 1);
    for param in &parameters[..rendered] {
        let name = sanitize_schema_token(param.name);
        let type_name = sanitize_schema_token(param.type_name);
        let mut tag = String::with_capacity(name.len() + type_name.len() + 16);
        tag.push('"');
        tag.push_str(&name);
        tag.push_str("\": ");
        tag.push_str(&type_name);
        if param.requirement == ParamRequirement::Required {
            tag.push_str(" (required)");
        }
        parts.push(tag);
    }
    let extra = property_count
        .max(parameters.len())
        .saturating_sub(rendered);
    if extra > 0 {
        parts.push(format!("…+{extra} more"));
    }

    let mut hint = String::from(" Args (JSON): {");
    hint.push_str(&parts.join(", "));
    hint.push('}');
    if hint.chars().count() > MCP_HINT_MAX {
        // Python keeps 299 characters then appends the ellipsis: 300 in total.
        return truncate_with_ellipsis(&hint, MCP_HINT_MAX - 1);
    }
    hint
}

/// A server-provided boolean annotation, kept as an enum so an absent hint is
/// distinct from an explicit negative one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolHint {
    /// The server affirms the annotated property.
    Yes,
    /// The server explicitly denies the annotated property.
    No,
}

/// The MCP annotations that drive plan-mode classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ToolAnnotations {
    /// Whether the tool is declared read-only.
    pub read_only_hint: Option<ToolHint>,
    /// Whether the tool is declared destructive.
    pub destructive_hint: Option<ToolHint>,
}

/// The minimum fields needed to decide whether an MCP tool is read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolMeta<'a> {
    /// The bare tool name advertised by the server.
    pub name: &'a str,
    /// The server's annotations, when it supplied any.
    pub annotations: Option<ToolAnnotations>,
}

/// Name prefixes treated as read-only when no usable hint exists.
///
/// These are prefixes, not whole words: `summar` intentionally covers
/// `summarise`, `summarize` and `summary`.
const READ_ONLY_VERBS: &[&str] = &[
    "list", "get", "read", "search", "fetch", "query", "find", "describe", "show", "view",
    "lookup", "count", "status", "info", "inspect", "summar",
];

/// Classify an MCP tool as safe (non-mutating) for plan mode.
///
/// Precedence is exact: `readOnlyHint: true` allows, `readOnlyHint: false` or
/// `destructiveHint: true` blocks, and only then is the leading verb of the
/// lowercased name considered. Missing or ambiguous hints fail closed — plan
/// mode must never run a write tool because its intent was unclear.
#[must_use]
pub fn mcp_tool_is_readonly(tool: &ToolMeta<'_>) -> bool {
    if let Some(annotations) = tool.annotations
        && annotations.read_only_hint == Some(ToolHint::Yes)
    {
        return true;
    }
    if let Some(annotations) = tool.annotations
        && (annotations.read_only_hint == Some(ToolHint::No)
            || annotations.destructive_hint == Some(ToolHint::Yes))
    {
        return false;
    }
    let name = tool.name.to_lowercase();
    READ_ONLY_VERBS.iter().any(|verb| name.starts_with(verb))
}

/// Plan-mode alias of [`mcp_tool_is_readonly`].
#[must_use]
pub fn plan_mode_allows(tool: &ToolMeta<'_>) -> bool {
    mcp_tool_is_readonly(tool)
}

/// Build the `mcp__{server}__{tool}` qualified name used by the tool executor.
#[must_use]
pub fn qualified_name(server: &str, tool: &str) -> String {
    format!("mcp__{server}__{tool}")
}

/// Qualified names of tools that plan mode must block for one server.
#[must_use]
pub fn plan_mode_blocked_names(server: &str, tools: &[ToolMeta<'_>]) -> Vec<String> {
    tools
        .iter()
        .filter(|tool| !mcp_tool_is_readonly(tool))
        .map(|tool| qualified_name(server, tool.name))
        .collect()
}

/// How much of an MCP tool's authority is statically known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAuthority {
    /// A statically classified brokered read (the browser screenshot/snapshot reads).
    KnownReadOnly,
    /// No static classification: treat as high-impact and fail closed.
    Unclassified,
}

/// The only MCP tools with a static read-only classification in
/// `tool_capabilities.py::_BROWSER_MCP_READ_TOOLS`.
const BROWSER_READ_TOOLS: &[&str] = &[
    "mcp__builtin_browser__browser_console_messages",
    "mcp__builtin_browser__browser_network_requests",
    "mcp__builtin_browser__browser_snapshot",
    "mcp__builtin_browser__browser_take_screenshot",
];

/// Classify a qualified MCP tool name for the post-untrusted-context gate.
///
/// Only the four statically classified browser reads are known. Every other
/// name — including tools from a server that advertises unknown tools — is
/// unclassified. A caller with a richer registry may classify a name itself
/// and pass that verdict to [`may_run_after_untrusted_context`].
#[must_use]
pub fn authority_for(qualified_name: &str) -> ToolAuthority {
    if BROWSER_READ_TOOLS.contains(&qualified_name) {
        ToolAuthority::KnownReadOnly
    } else {
        ToolAuthority::Unclassified
    }
}

/// Whether a tool may run after untrusted context armed the gate.
///
/// This is the MCP classification half of the gate: unclassified tools are
/// refused, regardless of how plausible their name or description sounds. The
/// full gate (credential, approval bypass, effect sets) stays in
/// `odysseus-tools`.
#[must_use]
pub const fn may_run_after_untrusted_context(authority: ToolAuthority) -> bool {
    matches!(authority, ToolAuthority::KnownReadOnly)
}
