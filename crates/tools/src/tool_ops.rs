//! Pure tool-operation decisions shared by the agent and the execution layer.
//!
//! This module ports the decision-bearing parts of `tool_execution.py`,
//! `tool_index.py`, `tool_utils.py`, `action_intents.py`'s tool vocabulary and
//! the concrete handler registry. Nothing here executes a tool, reads a
//! clock/singleton, or performs IO: callers supply the observed values and
//! apply the returned decisions. It deliberately has no dependencies beyond
//! `std`, so a tiny JSON reader/writer covers the shapes the source uses.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
};

/// Maximum output length for captured command/tool output (`MAX_OUTPUT_CHARS`).
pub const MAX_OUTPUT_CHARS: usize = 10_000;

/// Wall-clock budget for tool-index selection (`_TOOL_SELECTION_TIMEOUT_SECONDS`).
///
/// The caller enforces this with a real timeout; this crate only records the
/// policy and the observed outcome.
pub const TOOL_SELECTION_TIMEOUT_MS: u64 = 1500;

/// Failure-retry gap for building the tool index (`_RETRY_INTERVAL` in
/// `tool_index.py`). This is distinct from the 1.5 s *selection* timeout
/// above: the Python source uses 30 s for retries.
pub const TOOL_INDEX_RETRY_INTERVAL_MS: u64 = 30_000;

/// Upper bound on extra structured payload text fed back to the model.
pub const FORMATTER_EXTRA_LIMIT: usize = 8000;

// ---------------------------------------------------------------------------
// Self-contained JSON reader/writer (the tools crate has no serde_json)
// ---------------------------------------------------------------------------

/// A JSON value, preserving object insertion order like Python's `dict`.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    /// JSON `null`.
    Null,
    /// JSON boolean.
    Bool(bool),
    /// A number, kept as its source text to avoid rounding changes.
    Number(String),
    /// A JSON string.
    String(String),
    /// A JSON array.
    Array(Vec<JsonValue>),
    /// A JSON object with ordered entries.
    Object(Vec<(String, JsonValue)>),
}

impl JsonValue {
    /// An empty JSON object.
    #[must_use]
    pub fn empty_object() -> Self {
        Self::Object(Vec::new())
    }

    /// Look up an object key.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        match self {
            Self::Object(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    /// View as a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// View as an object's entries.
    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, JsonValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// View as an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(values) => Some(values),
            _ => None,
        }
    }

    /// Whether this is an object (Python's `isinstance(parsed, dict)`).
    #[must_use]
    pub fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    /// View as a signed integer.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(raw) => raw.parse().ok(),
            _ => None,
        }
    }

    /// Whether the value is truthy under Python's rules.
    #[must_use]
    pub fn truthy(&self) -> bool {
        match self {
            Self::Null | Self::Bool(false) => false,
            Self::Bool(true) => true,
            Self::String(text) => !text.is_empty(),
            Self::Number(raw) => raw.parse::<f64>().is_ok_and(|value| value != 0.0),
            Self::Array(values) => !values.is_empty(),
            Self::Object(entries) => !entries.is_empty(),
        }
    }
}

/// Parse one complete JSON document, mirroring `json.loads` for tool payloads.
#[must_use]
pub fn parse_json(input: &str) -> Option<JsonValue> {
    let mut reader = JsonReader {
        chars: input.chars().collect(),
        pos: 0,
    };
    reader.whitespace();
    let value = reader.value()?;
    reader.whitespace();
    (reader.pos == reader.chars.len()).then_some(value)
}

struct JsonReader {
    chars: Vec<char>,
    pos: usize,
}

impl JsonReader {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn take(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn literal(&mut self, word: &str) -> bool {
        let end = self.pos + word.len();
        if self
            .chars
            .get(self.pos..end)
            .is_some_and(|slice| slice.iter().copied().collect::<String>() == word)
        {
            self.pos = end;
            true
        } else {
            false
        }
    }

    fn value(&mut self) -> Option<JsonValue> {
        self.whitespace();
        match self.peek()? {
            '{' => self.object(),
            '[' => self.array(),
            '"' => self.string().map(JsonValue::String),
            't' => self.literal("true").then_some(JsonValue::Bool(true)),
            'f' => self.literal("false").then_some(JsonValue::Bool(false)),
            'n' => self.literal("null").then_some(JsonValue::Null),
            '-' | '0'..='9' => self.number(),
            _ => None,
        }
    }

    fn string(&mut self) -> Option<String> {
        if self.take()? != '"' {
            return None;
        }
        let mut out = String::new();
        loop {
            let ch = self.take()?;
            match ch {
                '"' => return Some(out),
                '\\' => match self.take()? {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    '/' => out.push('/'),
                    'b' => out.push('\u{8}'),
                    'f' => out.push('\u{c}'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let hex = self.chars.get(self.pos..self.pos + 4)?;
                        let raw = hex.iter().copied().collect::<String>();
                        let code = u32::from_str_radix(&raw, 16).ok()?;
                        out.push(char::from_u32(code)?);
                        self.pos += 4;
                    }
                    _ => return None,
                },
                ch if ch.is_control() => return None,
                ch => out.push(ch),
            }
        }
    }

    fn number(&mut self) -> Option<JsonValue> {
        let start = self.pos;
        if self.peek() == Some('-') {
            self.pos += 1;
        }
        while self.peek().is_some_and(|ch: char| ch.is_ascii_digit()) {
            self.pos += 1;
        }
        if self.peek() == Some('.') {
            self.pos += 1;
            while self.peek().is_some_and(|ch: char| ch.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e' | 'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('+' | '-')) {
                self.pos += 1;
            }
            while self.peek().is_some_and(|ch: char| ch.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        (start < self.pos).then(|| JsonValue::Number(self.chars[start..self.pos].iter().collect()))
    }

    fn array(&mut self) -> Option<JsonValue> {
        self.pos += 1;
        let mut values = Vec::new();
        self.whitespace();
        if self.peek() == Some(']') {
            self.pos += 1;
            return Some(JsonValue::Array(values));
        }
        loop {
            values.push(self.value()?);
            self.whitespace();
            match self.take()? {
                ',' => self.whitespace(),
                ']' => return Some(JsonValue::Array(values)),
                _ => return None,
            }
        }
    }

    fn object(&mut self) -> Option<JsonValue> {
        self.pos += 1;
        let mut entries = Vec::new();
        self.whitespace();
        if self.peek() == Some('}') {
            self.pos += 1;
            return Some(JsonValue::Object(entries));
        }
        loop {
            self.whitespace();
            let key = self.string()?;
            self.whitespace();
            if self.take()? != ':' {
                return None;
            }
            let value = self.value()?;
            entries.push((key, value));
            self.whitespace();
            match self.take()? {
                ',' => {}
                '}' => return Some(JsonValue::Object(entries)),
                _ => return None,
            }
        }
    }
}

fn write_json_string(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{:04x}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

fn write_json(value: &JsonValue, indent: Option<usize>, level: usize, out: &mut String) {
    match value {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(raw) => out.push_str(raw),
        JsonValue::String(text) => write_json_string(text, out),
        JsonValue::Array(values) => {
            if values.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in values.iter().enumerate() {
                if index > 0 {
                    push_separator(out, indent);
                }
                newline_indent(out, indent, level + 1);
                write_json(item, indent, level + 1, out);
            }
            newline_indent(out, indent, level);
            out.push(']');
        }
        JsonValue::Object(entries) => {
            if entries.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in entries.iter().enumerate() {
                if index > 0 {
                    push_separator(out, indent);
                }
                newline_indent(out, indent, level + 1);
                write_json_string(key, out);
                out.push_str(": ");
                write_json(item, indent, level + 1, out);
            }
            newline_indent(out, indent, level);
            out.push('}');
        }
    }
}

fn push_separator(out: &mut String, indent: Option<usize>) {
    if indent.is_some() {
        out.push(',');
    } else {
        out.push_str(", ");
    }
}

fn newline_indent(out: &mut String, indent: Option<usize>, level: usize) {
    if let Some(width) = indent {
        out.push('\n');
        for _ in 0..level * width {
            out.push(' ');
        }
    }
}

/// Serialize with Python's `json.dumps(..., ensure_ascii=False)` defaults
/// (`", "` / `": "` separators).
#[must_use]
pub fn to_json(value: &JsonValue) -> String {
    let mut out = String::new();
    write_json(value, None, 0, &mut out);
    out
}

/// Serialize with Python's `json.dumps(..., indent=2, ensure_ascii=False)`.
#[must_use]
pub fn to_json_pretty(value: &JsonValue) -> String {
    let mut out = String::new();
    write_json(value, Some(2), 0, &mut out);
    out
}

// ---------------------------------------------------------------------------
// T4365 — the single shared security table
// ---------------------------------------------------------------------------
//
// `envelope.rs` and `security.rs` carry two copies of these tables today. This
// is the canonical definition new decisions must use; the drift test in
// `tests/tool_ops.rs` parses both file literals with `include_str!` and fails
// if either diverges from this definition. The duplication cannot be removed
// here because those two files are owned by another worker.

/// Private-data read actions, by multiplexed tool name.
pub const PRIVATE_ACTION_READS: &[(&str, &[&str])] = &[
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

/// Private-data write actions, by multiplexed tool name.
pub const PRIVATE_ACTION_WRITES: &[(&str, &[&str])] = &[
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

/// Actions that carry an irreversible effect.
pub const DESTRUCTIVE_ACTIONS: &[(&str, &[&str])] = &[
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

/// Action assumed when a multiplexed tool has no explicit action.
pub const ACTION_DEFAULTS: &[(&str, &str)] = &[
    ("manage_calendar", "list_events"),
    ("manage_documents", "list"),
    ("manage_research", "list"),
    ("manage_tasks", "list"),
];

/// Action aliases for the two tools whose vocabulary drifted between UIs.
pub const ACTION_ALIASES: &[(&str, &[(&str, &str)])] = &[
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

/// Email tools reachable under both bare and `mcp__email__` names.
pub const BUILTIN_EMAIL_TOOLS: &[&str] = &[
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

/// Qualified browser tools that only read external content.
pub const BROWSER_READ_TOOLS: &[&str] = &[
    "mcp__builtin_browser__browser_console_messages",
    "mcp__builtin_browser__browser_network_requests",
    "mcp__builtin_browser__browser_snapshot",
    "mcp__builtin_browser__browser_take_screenshot",
];

/// Values recorded for one tool name in a two-column table.
#[must_use]
pub fn table_values<'a>(table: &'a [(&'a str, &'a [&'a str])], name: &str) -> &'a [&'a str] {
    table
        .iter()
        .find(|(tool, _)| *tool == name)
        .map_or(&[], |(_, values)| values)
}

/// Whether an action is destructive for a tool.
#[must_use]
pub fn is_destructive_action(name: &str, action: &str) -> bool {
    table_values(DESTRUCTIVE_ACTIONS, name).contains(&action)
}

/// Resolve the canonical action for a tool, including defaults and aliases.
#[must_use]
pub fn canonical_action(name: &str, action: &str) -> String {
    let normalized = action.trim().replace('-', "_").to_lowercase();
    ACTION_ALIASES
        .iter()
        .find(|(tool, _)| *tool == name)
        .and_then(|(_, aliases)| {
            aliases
                .iter()
                .find(|(from, _)| *from == normalized)
                .map(|(_, to)| *to)
        })
        .map_or(normalized, str::to_owned)
}

/// Default action for a multiplexed tool, when one is defined.
#[must_use]
pub fn default_action(name: &str) -> Option<&'static str> {
    ACTION_DEFAULTS
        .iter()
        .find(|(tool, _)| *tool == name)
        .map(|(_, action)| *action)
}

// ---------------------------------------------------------------------------
// T4360 — tool_utils decisions, expressed as immutable values, not singletons
// ---------------------------------------------------------------------------

/// What a registered collaborator is called, without holding the value.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Collaborator {
    /// No collaborator registered (Python's module-level `None`).
    #[default]
    Absent,
    /// A registered collaborator, identified for the decision.
    Registered(&'static str),
}

/// Immutable replacement for the two `tool_utils.py` singleton setters.
///
/// Each `with_*` returns a new value: no global is mutated and two callers can
/// hold different dependency sets at the same time, which is exactly what the
/// Python setters cannot express.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolDependencies {
    /// MCP manager registration (`set_mcp_manager`).
    pub mcp_manager: Collaborator,
    /// Upload handler registration (`set_upload_handler`).
    pub upload_handler: Collaborator,
}

impl ToolDependencies {
    /// Replace the MCP manager registration.
    #[must_use]
    pub fn with_mcp_manager(self, manager: Option<&'static str>) -> Self {
        Self {
            mcp_manager: manager.map_or(Collaborator::Absent, Collaborator::Registered),
            ..self
        }
    }

    /// Replace the upload handler registration.
    #[must_use]
    pub fn with_upload_handler(self, handler: Option<&'static str>) -> Self {
        Self {
            upload_handler: handler.map_or(Collaborator::Absent, Collaborator::Registered),
            ..self
        }
    }

    /// The MCP manager id, if one is registered.
    #[must_use]
    pub fn mcp_manager(&self) -> Option<&'static str> {
        match self.mcp_manager {
            Collaborator::Registered(id) => Some(id),
            Collaborator::Absent => None,
        }
    }

    /// The upload handler id, if one is registered.
    #[must_use]
    pub fn upload_handler(&self) -> Option<&'static str> {
        match self.upload_handler {
            Collaborator::Registered(id) => Some(id),
            Collaborator::Absent => None,
        }
    }
}

/// `_truncate`: always return text, with a suffix reporting the full length.
#[must_use]
pub fn truncate(text: Option<&str>, limit: usize) -> String {
    let text = text.unwrap_or("");
    let chars = text.chars().collect::<Vec<_>>();
    if chars.len() > limit {
        let head = chars[..limit].iter().collect::<String>();
        format!("{head}\n... (truncated, {} chars total)", chars.len())
    } else {
        text.to_owned()
    }
}

/// Argument shapes accepted by `_parse_tool_args`.
#[derive(Debug, Clone, Copy)]
pub enum ToolArgsInput<'a> {
    /// Raw JSON text from a fenced block.
    Text(&'a str),
    /// An already-decoded mapping.
    Object(&'a JsonValue),
    /// Python `None` or another object: no arguments.
    Opaque,
}

/// Bad JSON in a tool argument blob.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolArgsError {
    /// Whether the input was non-empty text that failed to parse.
    pub invalid_json: bool,
}

/// `_parse_tool_args`: parse JSON, then unwrap the `{"body": {...}}` envelope
/// that small models emit when they read "Body is JSON" as a field name.
///
/// The unwrap requires `body` to be the *sole* key and its value to be an
/// object with an `action`, so a genuine `body` field (e.g. an email body) is
/// never clobbered.
///
/// # Errors
///
/// Returns [`ToolArgsError`] when non-empty text is not valid JSON.
pub fn parse_tool_args(input: ToolArgsInput<'_>) -> Result<JsonValue, ToolArgsError> {
    let args = match input {
        ToolArgsInput::Text(text) => {
            if text.trim().is_empty() {
                JsonValue::empty_object()
            } else {
                parse_json(text).ok_or(ToolArgsError { invalid_json: true })?
            }
        }
        ToolArgsInput::Object(value) => value.clone(),
        ToolArgsInput::Opaque => JsonValue::empty_object(),
    };
    if let JsonValue::Object(entries) = &args
        && entries.len() == 1
        && entries[0].0 == "body"
        && let JsonValue::Object(inner) = &entries[0].1
        && inner.iter().any(|(key, _)| key == "action")
    {
        return Ok(args.get("body").cloned().unwrap_or(args));
    }
    Ok(args)
}

// ---------------------------------------------------------------------------
// T4358 — concrete tool-execution argument parsers and result formatter
// ---------------------------------------------------------------------------

/// Legacy name → `(MCP server id, MCP tool name)`, from `_MCP_TOOL_MAP`.
pub const MCP_TOOL_MAP: &[(&str, &str, &str)] = &[
    ("bash", "bash", "bash"),
    ("python", "python", "python"),
    ("read_file", "filesystem", "read_file"),
    ("write_file", "filesystem", "write_file"),
    ("web_search", "web_search", "web_search"),
    ("web_fetch", "web_fetch", "web_fetch"),
    ("generate_image", "image_gen", "generate_image"),
];

/// Owner argument injected into email MCP calls.
pub const EMAIL_MCP_OWNER_ARG: &str = "_odysseus_owner";

/// Qualified MCP name for a legacy tool (`mcp__{server}__{tool}`).
#[must_use]
pub fn qualified_mcp_tool(tool: &str) -> Option<String> {
    MCP_TOOL_MAP
        .iter()
        .find(|(name, _, _)| *name == tool)
        .map(|(_, server, name)| format!("mcp__{server}__{name}"))
}

/// `_parse_qualified_mcp_args`: only email MCP tools require an object result.
#[must_use]
pub fn parse_qualified_mcp_args(tool: &str, content: &str) -> (JsonValue, Option<String>) {
    let raw = content.trim();
    if raw.is_empty() {
        return (JsonValue::empty_object(), None);
    }
    match parse_json(raw) {
        Some(value) if value.is_object() => (value, None),
        Some(_) | None if tool.starts_with("mcp__email__") => (
            JsonValue::empty_object(),
            Some("Email MCP tool arguments must be a JSON object.".to_owned()),
        ),
        _ => (JsonValue::empty_object(), None),
    }
}

fn string_arg(name: &str, value: String) -> JsonValue {
    JsonValue::Object(vec![(name.to_owned(), JsonValue::String(value))])
}

/// `_parse_generate_image`: prompt on line one, then optional model/size/quality.
#[must_use]
pub fn parse_generate_image(content: &str) -> JsonValue {
    let lines = content.trim().lines().collect::<Vec<_>>();
    let mut entries = vec![(
        "prompt".to_owned(),
        JsonValue::String(
            lines
                .first()
                .map_or(String::new(), |line| line.trim().to_owned()),
        ),
    )];
    for (index, key) in ["model", "size", "quality"].iter().enumerate() {
        if let Some(line) = lines.get(index + 1) {
            let value = line.trim();
            if !value.is_empty() {
                entries.push(((*key).to_owned(), JsonValue::String(value.to_owned())));
            }
        }
    }
    JsonValue::Object(entries)
}

/// `_parse_manage_memory`: first line is the action, remaining lines are args.
#[must_use]
pub fn parse_manage_memory(content: &str) -> JsonValue {
    let lines = content.trim().lines().collect::<Vec<_>>();
    let action = lines
        .first()
        .map_or(String::new(), |line| line.trim().to_lowercase());
    let line = |index: usize| -> String {
        lines
            .get(index)
            .map_or(String::new(), |value| value.trim().to_owned())
    };
    let mut entries = vec![("action".to_owned(), JsonValue::String(action.clone()))];
    match action.as_str() {
        "add" => {
            entries.push(("text".to_owned(), JsonValue::String(line(1))));
            if lines.len() > 2 && !line(2).is_empty() {
                entries.push((
                    "category".to_owned(),
                    JsonValue::String(line(2).to_lowercase()),
                ));
            }
        }
        "edit" => {
            entries.push(("memory_id".to_owned(), JsonValue::String(line(1))));
            entries.push(("text".to_owned(), JsonValue::String(line(2))));
        }
        "delete" => entries.push(("memory_id".to_owned(), JsonValue::String(line(1)))),
        "search" => entries.push(("text".to_owned(), JsonValue::String(line(1)))),
        "list" if lines.len() > 1 && !line(1).is_empty() => {
            entries.push((
                "category".to_owned(),
                JsonValue::String(line(1).to_lowercase()),
            ));
        }
        _ => {}
    }
    JsonValue::Object(entries)
}

/// `_parse_write_file`: path on line one, the rest is verbatim file content.
#[must_use]
pub fn parse_write_file(content: &str) -> JsonValue {
    let mut parts = content.splitn(2, '\n');
    let path = parts.next().unwrap_or("").trim().to_owned();
    let body = parts.next().unwrap_or("").to_owned();
    JsonValue::Object(vec![
        ("path".to_owned(), JsonValue::String(path)),
        ("content".to_owned(), JsonValue::String(body)),
    ])
}

/// Primary JSON keys that make a fenced block structured for a legacy tool.
pub const MCP_JSON_PRIMARY_KEYS: &[(&str, &[&str])] = &[
    ("web_search", &["query", "queries"]),
    ("web_fetch", &["url"]),
    ("read_file", &["path"]),
    ("write_file", &["path"]),
    ("generate_image", &["prompt"]),
];

/// `_build_mcp_args`: prefer a structured JSON object when its primary key is
/// present; otherwise use the line-based parser for that tool.
#[must_use]
pub fn build_mcp_args(tool: &str, content: &str) -> JsonValue {
    let primaries = MCP_JSON_PRIMARY_KEYS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, keys)| *keys);
    if let (Some(keys), Some(parsed)) = (primaries, parse_json(content.trim()))
        && keys.iter().any(|key| parsed.get(key).is_some())
    {
        return parsed;
    }
    match tool {
        "bash" => string_arg("command", content.to_owned()),
        "python" => string_arg("code", content.to_owned()),
        "web_search" => string_arg(
            "query",
            content.lines().next().unwrap_or("").trim().to_owned(),
        ),
        "web_fetch" => string_arg(
            "url",
            content.lines().next().unwrap_or("").trim().to_owned(),
        ),
        "read_file" => string_arg(
            "path",
            content.lines().next().unwrap_or("").trim().to_owned(),
        ),
        "write_file" => parse_write_file(content),
        "generate_image" => parse_generate_image(content),
        "manage_memory" => parse_manage_memory(content),
        _ => JsonValue::empty_object(),
    }
}

/// Foreground markers for detached `bash` jobs.
pub const BG_MARKERS: &[&str] = &[
    "#!bg",
    "#bg",
    "# bg",
    "#background",
    "# background",
    "@background",
    "# @background",
];

/// `_split_bg_marker`: strip a leading background marker if present.
#[must_use]
pub fn split_bg_marker(content: &str) -> (bool, String) {
    let mut lines = content.lines().collect::<Vec<_>>();
    let first = lines.iter().position(|line| !line.trim().is_empty());
    if let Some(index) = first
        && BG_MARKERS.contains(&lines[index].trim().to_lowercase().as_str())
    {
        lines.remove(index);
        return (true, lines.join("\n").trim().to_owned());
    }
    (false, content.to_owned())
}

/// `_promote_image_fields`: lift generated-image metadata into structured
/// fields so the UI can render the image without the model echoing the URL.
#[must_use]
pub fn promoted_image_fields(result: &JsonValue) -> Vec<(String, JsonValue)> {
    if result.get("exit_code").and_then(JsonValue::as_i64) != Some(0) {
        return Vec::new();
    }
    let Some(stdout) = result.get("stdout").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(url) = generated_image_url(stdout) else {
        return Vec::new();
    };
    let mut out = vec![("image_url".to_owned(), JsonValue::String(url.to_owned()))];
    for (field, prefix) in [
        ("image_prompt", "Generated image for:"),
        ("image_model", "model:"),
        ("image_size", "size:"),
    ] {
        if let Some(line) = stdout
            .lines()
            .find(|line| line.trim_start().starts_with(prefix))
        {
            out.push((
                field.to_owned(),
                JsonValue::String(line.trim_start()[prefix.len()..].trim().to_owned()),
            ));
        }
    }
    out
}

fn generated_image_url(stdout: &str) -> Option<&str> {
    const PATH: &str = "/api/generated-image/";
    let start = stdout.find(PATH)?;
    let end = stdout[start..]
        .find(|ch: char| ch.is_whitespace() || ch == ')' || ch == ']')
        .map_or(stdout.len(), |offset| start + offset);
    // Accept a preceding absolute URL as part of the match, as the Python
    // pattern does, but never accept an empty path suffix.
    let mut full_start = start;
    while full_start > 0 {
        let prev = stdout[..full_start].chars().next_back()?;
        if prev.is_whitespace() || prev == '(' || prev == '[' {
            break;
        }
        full_start -= prev.len_utf8();
    }
    (end > start + PATH.len()).then_some(&stdout[full_start..end])
}

/// Keys handled by dedicated formatter branches and never echoed as extra JSON.
pub const FORMATTER_HANDLED_KEYS: &[&str] = &[
    "stdout",
    "stderr",
    "exit_code",
    "content",
    "size",
    "response",
    "results",
    "session_id",
    "name",
    "model",
    "session_name",
    "success",
    "path",
    "action",
    "title",
    "doc_id",
    "version",
    "applied",
    "error",
    "output",
];

fn json_text(value: &JsonValue) -> String {
    value.as_str().map_or_else(|| to_json(value), str::to_owned)
}

/// `format_tool_result`: shape a tool result for feedback to the model.
#[expect(
    clippy::too_many_lines,
    reason = "each branch is one verbatim formatter case from tool_execution.py"
)]
#[must_use]
pub fn format_tool_result(description: &str, result: &JsonValue) -> String {
    let mut parts = vec![format!("### {description}")];
    if let Some(stdout) = result.get("stdout") {
        let stdout_text = json_text(stdout);
        if !stdout_text.is_empty() {
            parts.push(format!("**stdout:**\n```\n{stdout_text}\n```"));
        }
        if let Some(stderr) = result.get("stderr") {
            let stderr_text = json_text(stderr);
            if !stderr_text.is_empty() {
                parts.push(format!("**stderr:**\n```\n{stderr_text}\n```"));
            }
        }
        let exit = result
            .get("exit_code")
            .map_or_else(|| "unknown".to_owned(), json_text);
        parts.push(format!("**exit_code:** {exit}"));
    } else if let Some(output) = result.get("output") {
        parts.push(format!("```\n{}\n```", json_text(output)));
        if result
            .get("exit_code")
            .is_some_and(|value| value.as_i64().is_none_or(|code| code != 0))
        {
            parts.push(format!(
                "**exit_code:** {}",
                json_text(&result.get("exit_code").cloned().unwrap_or(JsonValue::Null))
            ));
        }
    } else if result.get("content").is_some() {
        let size = result.get("size").map_or_else(|| "?".to_owned(), json_text);
        parts.push(format!(
            "**content ({size} chars):**\n```\n{}\n```",
            json_text(&result.get("content").cloned().unwrap_or(JsonValue::Null))
        ));
    } else if let Some(response) = result.get("response") {
        let model = result
            .get("model")
            .or_else(|| result.get("session_name"))
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        let response = json_text(response);
        if model.is_empty() {
            parts.push(response);
        } else {
            parts.push(format!("**{model} responded:**\n{response}"));
        }
    } else if let Some(results) = result.get("results") {
        parts.push(json_text(results));
    } else if let (Some(session_id), Some(name)) = (result.get("session_id"), result.get("name")) {
        let model = result
            .get("model")
            .map_or_else(|| "unknown".to_owned(), json_text);
        parts.push(format!(
            "Session created: **{}** (id: `{}`, model: {model})",
            json_text(name),
            json_text(session_id)
        ));
    } else if let Some(success) = result.get("success") {
        if success.truthy() {
            let path = result.get("path").map_or_else(String::new, json_text);
            let size = result.get("size").map_or_else(String::new, json_text);
            parts.push(format!("File written: {path} ({size} bytes)"));
        } else {
            let error = result
                .get("error")
                .map_or_else(|| "unknown".to_owned(), json_text);
            parts.push(format!("Error: {error}"));
        }
    } else if let Some(action) = result.get("action").and_then(JsonValue::as_str) {
        let title = result
            .get("title")
            .and_then(JsonValue::as_str)
            .unwrap_or("");
        match action {
            "create" => parts.push(format!(
                "Document created: \"{title}\" (id: {}, v{})",
                result.get("doc_id").map_or_else(String::new, json_text),
                result.get("version").map_or_else(String::new, json_text)
            )),
            "update" => parts.push(format!(
                "Document updated: \"{title}\" (v{})",
                result.get("version").map_or_else(String::new, json_text)
            )),
            "edit" => parts.push(format!(
                "Document edited: \"{title}\" (v{}, {} edit(s) applied)",
                result
                    .get("version")
                    .map_or_else(|| "?".to_owned(), json_text),
                result
                    .get("applied")
                    .map_or_else(|| "0".to_owned(), json_text)
            )),
            _ => {}
        }
    } else if let Some(error) = result.get("error") {
        parts.push(format!("**Error:** {}", json_text(error)));
    }

    if let JsonValue::Object(entries) = result {
        let extra = JsonValue::Object(
            entries
                .iter()
                .filter(|(key, _)| !FORMATTER_HANDLED_KEYS.contains(&key.as_str()))
                .cloned()
                .collect(),
        );
        if extra != JsonValue::empty_object() {
            let mut rendered = to_json_pretty(&extra);
            if rendered.chars().count() > FORMATTER_EXTRA_LIMIT {
                let head = rendered
                    .chars()
                    .take(FORMATTER_EXTRA_LIMIT)
                    .collect::<String>();
                rendered = format!(
                    "{head}\n... (truncated, {} chars total)",
                    rendered.chars().count()
                );
            }
            parts.push(format!("**data:**\n```json\n{rendered}\n```"));
        }
    }
    parts.join("\n")
}

// ---------------------------------------------------------------------------
// T4359 — tool indexing, retrieval, keyword fallback and retry decision
// ---------------------------------------------------------------------------

/// Vector collection that stores tool descriptions.
pub const TOOL_INDEX_COLLECTION: &str = "odysseus_tool_index";

/// Tools present on every turn (`ALWAYS_AVAILABLE`).
pub const ALWAYS_AVAILABLE: &[&str] = &["manage_memory", "ask_user", "update_plan"];

/// Tools the Personal Assistant always carries (`ASSISTANT_ALWAYS_AVAILABLE`).
pub const ASSISTANT_ALWAYS_AVAILABLE: &[&str] = &[
    "list_email_accounts",
    "list_emails",
    "read_email",
    "scan_email_unsubscribes",
    "unsubscribe_email",
    "send_email",
    "reply_to_email",
    "bulk_email",
    "archive_email",
    "delete_email",
    "mark_email_read",
    "manage_calendar",
    "manage_notes",
    "manage_tasks",
    "manage_memory",
    "web_search",
    "read_file",
    "create_document",
    "update_document",
    "resolve_contact",
    "search_chats",
    "api_call",
    "ui_control",
];

// builtin descriptions count: 73
/// The built-in tool names with their Python descriptions.
pub const BUILTIN_TOOL_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        r"bash",
        r"Run shell commands on the server. Install packages, git operations, builds, system info, process management. Prefer a dedicated tool whenever one fits the job (file read/write/edit, search, listing); use bash only for what no dedicated tool covers. Do not use for web lookup/search; use web_search or web_fetch when web tools are available.",
    ),
    (
        r"python",
        r"Execute Python code for computation, data processing, math, scripting, and parsing. Not for writing code for the user. Prefer a dedicated tool for reading, writing, or searching files; use python only for what no dedicated tool covers. Do not use for web lookup/search; use web_search or web_fetch when web tools are available.",
    ),
    (
        r"web_search",
        r"Quick single web lookup for a fact, current event, latest/current information, or doc mid-task. Use this instead of bash/curl/python/requests for web searches. NOT for 'research X' / 'do research on X' requests — those are deep-research jobs (use trigger_research). web_search = one query; trigger_research = a full researched report in the sidebar.",
    ),
    (
        r"web_fetch",
        r"Fetch and read the text content of a specific URL/website the user names (e.g. 'check example.com', 'open this link'). Use when you have a concrete URL; for open-ended lookups use web_search instead.",
    ),
    (
        r"read_file",
        r"Read a file from disk and return its contents. View source code, config files, logs. Supports an optional line range (offset/limit) for large files.",
    ),
    (
        r"grep",
        r"Search file CONTENTS for a regex across a directory tree (ripgrep-backed, honours .gitignore). Returns file:line:match. Use to find where code/symbols/strings live — prefer over bash grep.",
    ),
    (
        r"glob",
        r"Find FILES by glob pattern (e.g. '**/*.py'), newest first. Use to locate files by name/extension — prefer over bash find/ls.",
    ),
    (
        r"ls",
        r"List a directory's entries (folders then files with sizes). Use to see what's in a folder — prefer over bash ls.",
    ),
    (
        r"get_workspace",
        r"Return the absolute path of the active workspace folder the user is working in. File tools are confined to it; the shell starts there but is not sandboxed. Call this first when the user refers to 'the project'/'the code'/'this folder' without giving a path, instead of asking them.",
    ),
    (
        r"write_file",
        r"Write/create or fully rewrite a file ON DISK (source code, configs, project files). Use for new files or full rewrites — NOT create_document (editor panel) and NOT a bash heredoc.",
    ),
    (
        r"edit_file",
        r"Edit an existing file ON DISK by exact string replacement (fix a bug, change a function). Shows a diff. The tool for changing files on disk — NOT edit_document (editor panel) and NOT bash sed/heredoc.",
    ),
    (
        r"apply_patch",
        r"Apply a multi-file patch to source files ON DISK. Use for implementation, refactors, and bug fixes where several edits belong together. Workspace-confined and returns a diff. Prefer over bash redirects/heredocs/sed.",
    ),
    (
        r"todowrite",
        r"Maintain a structured task list for the current coding session. Use for multi-step code work: inspect, edit, test, and mark statuses current.",
    ),
    (
        r"create_document",
        r"Create a new document in the editor panel. For code, articles, text content longer than 15 lines, unless an already-open document/email draft is the obvious target. If an email compose draft is open, edit that draft instead of creating another document.",
    ),
    (
        r"edit_document",
        r"Preferred tool for editing an existing document — targeted find-and-replace. Use for any small change: add a function, fix a bug, tweak a section, rename things.",
    ),
    (
        r"update_document",
        r"Replace the entire active document content. ONLY for full rewrites (>50% changed). Do not use for small edits — use edit_document instead.",
    ),
    (
        r"suggest_document",
        r"Suggest changes to the active document with explanations. For code review, proofreading, feedback requests.",
    ),
    (
        r"generate_image",
        r"Generate an AI image from a text prompt. Specify model, size, and quality. Art, illustrations, photos.",
    ),
    (
        r"chat_with_model",
        r"Send a message to a different AI model. Compare responses, get specialized help, delegate tasks.",
    ),
    (
        r"ask_teacher",
        r"Ask a more capable model for help with a difficult problem. Escalate complex tasks.",
    ),
    (
        r"pipeline",
        r"Run a multi-step AI pipeline with multiple models. Chain tasks together in sequence.",
    ),
    (
        r"list_models",
        r"List all available AI models and their endpoints.",
    ),
    (
        r"manage_session",
        r"Chat management: rename, archive, delete, or fork chats (the UI calls these 'chats'; internally 'sessions'). Use for 'rename my chats', 'rename this chat', 'archive/delete a chat'.",
    ),
    (
        r"manage_memory",
        r"Memory management: list, add, edit, delete, or search persistent memories. For facts about the USER (their name, preferences, where they live). NOT for info about ANOTHER person — addresses, phones, emails belonging to a contact go in manage_contact, not memory.",
    ),
    (
        r"manage_skills",
        r"Skill management: add, update, publish, or search reusable skills/presets.",
    ),
    (
        r"manage_tasks",
        r"Scheduled task management: list, create, edit, delete, pause, resume, or run cron tasks.",
    ),
    (
        r"manage_endpoints",
        r"Endpoint management: list, add, delete, enable, or disable model API endpoints.",
    ),
    (
        r"manage_mcp",
        r"MCP server management: list, add, delete, reconnect servers, or list available tools.",
    ),
    (
        r"manage_webhooks",
        r"Webhook management: list, add, delete, enable, or disable webhooks.",
    ),
    (
        r"api_call",
        r"Call a configured API integration by name (Home Assistant, Miniflux, Gitea, Linkding, Jellyfin, RSS reader, git forge, bookmark manager, smart home, or any other registered service). Make a GET/POST/PUT/PATCH/DELETE request to the integration's endpoint path, with an optional JSON body. Use whenever the user asks to query or control one of their connected integrations/services.",
    ),
    (
        r"manage_tokens",
        r"API token management: list, create, or delete API access tokens.",
    ),
    (
        r"manage_documents",
        r"List, read, delete, or tidy documents in the editor panel. action='list' returns clickable rows (most-recent first) so the user can open any doc by clicking. action='read' (aka view/open/get) with document_id returns the content; supports offset=<N> + limit=<N> to page through large docs (response includes next_offset when more remains, so you can keep calling with offset=next_offset). action='delete' with document_id removes a doc (only way to delete). Use this for ANY 'show/read/list/open my documents/docs/files/notes' request — never shell or curl.",
    ),
    (
        r"manage_research",
        r"List, read/open, or delete saved DEEP RESEARCH results from the Library. action='list' returns clickable [query](#research-<id>) rows (most-recent first). action='read' (aka open/view/get) with id returns the report + sources. action='delete' with id removes it. Use this for ANY 'open/read/find/delete my research / that report / the research on X' request. NOTE: this is for EXISTING research; to START new research use trigger_research.",
    ),
    (
        r"manage_settings",
        r"Change ANY real app setting (the ones the Settings panel writes) so the user never has to open it: TTS voice/provider/speed, STT, search engine + result count, default/teacher/task/utility/vision/image/research models, image quality, reminder channel (browser/email/ntfy), agent timeout/tool-call budget, and more. action=set with key (friendly aliases ok: voice, 'search engine', 'default model', 'teacher model', 'image quality', 'reminder channel'...) + value; get/list/reset too. Also toggles tools on/off (disable_tool/enable_tool/list_tools). Secrets/API keys are read-only. Use for any 'change my…/set my…/use X for…/turn on…' preference request.",
    ),
    (
        r"create_session",
        r"Create a new chat with a name and model.",
    ),
    (
        r"list_sessions",
        r"List all chats with their metadata (the UI calls these 'chats'). Use for 'list my chats', 'rename all my chats' (list first, then manage_session to rename each).",
    ),
    (
        r"send_to_session",
        r"Send a message to another chat. Cross-chat communication.",
    ),
    (
        r"search_chats",
        r"Search past session transcripts across chats.",
    ),
    (
        r"ask_user",
        r"Ask the user a multiple-choice question to get a decision or clarification. Use this when the task is genuinely ambiguous and the answer changes what you do next — pick between approaches, confirm an assumption, choose among options — instead of guessing. Provide a clear `question` and 2-6 `options` (each with a short `label`, optional `description`). Omit `multi`/keep it false unless the question explicitly permits choosing multiple options. Calling this ENDS your turn: the user sees clickable buttons and their choice arrives as your next message. Don't use it for things you can decide from context or sensible defaults, or for irreversible-action confirmation if a dedicated flow exists.",
    ),
    (
        r"update_plan",
        r"Write back to the ACTIVE PLAN while executing an approved plan: mark steps done or revise them. After finishing a step call this with the full checklist and that step marked done; when the user asks to change the plan call it with the revised checklist. Always pass the COMPLETE markdown checklist (`- [ ]` / `- [x]`), not a diff. The user's docked plan window updates live. No effect when there is no active plan.",
    ),
    (
        r"ui_control",
        r"Control the UI and toggle tools on/off. Use this to turn off / turn on / disable / enable individual tools and features: shell (bash), search (web), research, browser, documents, incognito. Open panels (documents library, gallery, email inbox, sessions, notes, memories/brain, skills, settings, cookbook) via `open_panel <name>`. Use `open_email_reply <uid> <folder> reply <body text>` (or structured body) to open an email reply draft document without sending. USE THIS whenever the user says to write/draft a reply or tells you what to say — opening an empty draft or sending immediately is wrong. Body can continue on subsequent lines for multi-line replies. Also switches between chat/agent modes, changes the current model, and applies/creates themes.",
    ),
    (
        r"list_email_accounts",
        r"List configured email accounts and default status. Use before reading or sending mail when the user mentions Gmail, work mail, custom domain mail, another mailbox, or asks to compare/check multiple inboxes.",
    ),
    (
        r"list_emails",
        r"List emails for a folder/account, newest first, including read messages by default. Shows subject, sender, date, UID, account, and AI summary. Check inbox, find emails needing replies. Supports account from list_email_accounts for Gmail/work/custom mailboxes. For last/latest/newest email, use max_results=1 and unread_only=false.",
    ),
    (
        r"read_email",
        r"Read the full content of a specific email by UID or Message-ID. View email body, check details. Supports account from list_email_accounts when the UID belongs to a non-default mailbox.",
    ),
    (
        r"scan_email_unsubscribes",
        r"Scan recent email headers for spam/newsletter unsubscribe candidates. Review-only; returns UIDs, reasons, and mailto/web unsubscribe methods.",
    ),
    (
        r"unsubscribe_email",
        r"Execute an approved unsubscribe action by UID. Mailto methods are sent/staged; web URL methods return exact browser/web instructions.",
    ),
    (
        r"send_email",
        r"Send a new email via SMTP. Provide recipient, subject, body, and optional account from list_email_accounts. For replying to a thread use reply_to_email instead.",
    ),
    (
        r"reply_to_email",
        r"SEND a reply email immediately by UID. Do not use for write/draft/open/start reply requests; use ui_control open_email_reply with body so the user can review. Only use when the user explicitly says to send now. For send requests, use the exact UID and account from latest read_email/list_emails output; never invent UID 1. Threads automatically with In-Reply-To/References, prefixes Re:, marks original as Answered.",
    ),
    (
        r"archive_email",
        r"Move an email out of the inbox into the Archive folder. Use after handling messages you want to keep but get out of the way.",
    ),
    (
        r"delete_email",
        r"Delete an email — moves to Trash by default, or expunges permanently with permanent=true.",
    ),
    (
        r"mark_email_read",
        r"Mark an email as read or unread by toggling the \Seen flag.",
    ),
    (
        r"bulk_email",
        r"Perform one action on many emails at once. Use for delete all those, archive these, mark all read, move spam to junk. Takes explicit UIDs from list_emails or all_unread=true. Always pass account for Gmail/work/custom mailbox results.",
    ),
    (
        r"resolve_contact",
        r"Look up a contact's email address by name. Searches CardDAV address book and sent email history. Use when the user says 'message [name]', 'email [name]', or 'send to [name]' without an email address.",
    ),
    (
        r"manage_contact",
        r"Save / update / delete / list address-book contacts (CardDAV). Use for info about ANOTHER person — name, email, phone, postal address. Args: action=list|add|update|delete, name, email, phones, address, uid (from list). For 'save this for <person>' / address pastes / phone numbers next to a name, this is the right tool — NOT manage_memory. Do NOT use for facts about the USER ('my name is X'); those are manage_memory.",
    ),
    (
        r"manage_notes",
        r"Create and manage notes and checklists (Google Keep-style). ALWAYS use this for note/todo/checklist/reminder creation — NEVER hit /api/notes via app_api. Accepts natural-language `due_date` like 'tomorrow at 9am' or '11pm today' (parsed in the USER'S timezone). The due_date IS the reminder — it fires a notification at that time, so do NOT also create a calendar event for the same reminder. Set colors, labels, pin, archive. Do NOT use manage_memory for note content.",
    ),
    (
        r"manage_calendar",
        r"Calendar event management: list, create, update, delete. Each event can carry a tag/category (event_type — work/personal/health/travel/meal/social/admin/other) and importance (low/normal/high/critical). Resolve today/tomorrow using the Current date and time context, then use ISO datetimes in the user's local wall time; supports all-day events. Use rrule only for explicit recurrence; for update_event pass rrule='' to remove repeats. For event reminders/alarms, pass reminder_minutes; this creates the Notes reminder, so do not also call manage_notes for the same reminder.",
    ),
    (
        r"download_model",
        r"Download a HuggingFace model to a local or remote server. Specify repo_id (e.g. 'Qwen/Qwen3-8B'), optional server host, and optional include filter for specific files.",
    ),
    (
        r"serve_model",
        r"Start serving a model with vLLM, SGLang, llama.cpp, Ollama, or Diffusers. cmd MUST start with the binary directly — e.g. `vllm serve /mnt/HADES/models/Qwen3.5-397B-A17B-AWQ --port 8003 --tensor-parallel-size 8 …`. NEVER prefix with `cd …`, `source …`, or chain with `&&`/`||` — those get rejected by the validator. The venv activation (env_prefix) and CUDA env are added automatically from the target host's saved settings. For image/inpainting/diffusion use python3 scripts/diffusion_server.py --model <repo> --port 8100. After launch, call list_served_models for readiness/errors and retry suggestions. If serve_model fails with 'Invalid characters in cmd', simplify to the bare binary + args.",
    ),
    (
        r"list_served_models",
        r"List currently running model servers in the Cookbook — shows status (loading, ready, idle, error), model name, port, throughput, and serve failure diagnosis/retry suggestions. Use when the user asks 'what's running', 'show my cookbook', 'which models are up', 'what's serving'.",
    ),
    (
        r"stop_served_model",
        r"Stop a running model server in the Cookbook by session ID or model name. Use when the user says 'kill my cookbook', 'stop the model', 'kill the serve', 'shut down vLLM', 'cancel the running model'.",
    ),
    (
        r"tail_serve_output",
        r"Read the actual tmux stderr/traceback of a cookbook serve/download task. Use to debug WHY a task is `crashed`/`error` (compute_89 nvcc mismatch, OOM, missing kernels, wrong attention backend, etc.) so you can call serve_model with adjusted flags. Pass session_id from list_served_models; tail defaults to 300, bump if the error references 'see root cause above'.",
    ),
    (
        r"list_downloads",
        r"List in-progress HuggingFace model downloads in the Cookbook. Shows model name, phase, percent, session ID. Use for 'what's downloading', 'show my downloads', 'check download progress'.",
    ),
    (
        r"cancel_download",
        r"Cancel an in-progress model download by tmux session ID. Use for 'cancel the download', 'stop downloading X', 'kill the download'. Call list_downloads first to get the session_id.",
    ),
    (
        r"search_hf_models",
        r"Search HuggingFace for models matching a query (e.g. 'qwen 8B', 'flux', 'llama-3 instruct'). Returns ranked repo IDs with sizes and download counts. Use for 'find a model', 'search huggingface for X', 'what models are there for Y'.",
    ),
    (
        r"list_cached_models",
        r"List models already cached on disk locally or on a remote host. Accepts friendly Cookbook server names like workstation. Use for 'what models do I have', 'show cached models', 'is X downloaded', 'list my models'. Avoids re-downloading.",
    ),
    (
        r"list_serve_presets",
        r"List saved Cookbook serve presets (templates with model+host+port+cmd). Call this BEFORE raw serve_model when the user asks to launch a known model manually.",
    ),
    (
        r"serve_preset",
        r"Launch a saved Cookbook serve preset by name. Reuses the exact tmux command + host the user already saved. Use for 'run stable diffusion 3.5', 'serve vllm-qwen', 'start the inpaint model' — preset-name matches the user's UI labels.",
    ),
    (
        r"adopt_served_model",
        r"Register an existing tmux model server (one started manually or outside the cookbook flow) into Cookbook tracking AND add it as a chat endpoint. Use when the user (or a previous turn) launched something via ssh+tmux and now wants it visible in the UI, stoppable via stop_served_model, and usable in the model picker.",
    ),
    (
        r"list_cookbook_servers",
        r"List the cookbook's configured servers (remote GPU boxes + local) and which is the current default. Use this BEFORE download_model/serve_model when the user didn't name a host — to decide where to run, or to ask the user which server when ambiguous. Downloads/serves default to the cookbook's selected server, NOT localhost.",
    ),
    (
        r"app_api",
        r"Generic loopback to allowed Odysseus internal endpoints. Use this when the user wants something the UI can do but there's no named tool for it. Covers calendar, gallery, library/documents, memory, notes, tasks, settings, research, compare, cookbook GPUs/state — allowed UI buttons hit /api/* endpoints and you can hit them too. Sensitive auth/user/admin/shell paths and host-control Cookbook mutation routes are blocked; do NOT use app_api for shell commands, package installs, engine rebuilds, or PID signalling. Use named command tooling for shell commands. action='endpoints' with filter=<keyword> lists available endpoints. action='call' takes method+path+body. Hits same routes the UI uses — auth flows free. NOTE: themes are NOT an API endpoint — use the ui_control tool (create_theme / set_theme), not app_api. SESSIONS/CHATS: do NOT use app_api for these — GET /api/sessions returns EMPTY for tool calls (it's owner-filtered and tool calls authenticate as a different identity). EMAIL ACCOUNTS: do NOT use /api/email/accounts via app_api; use list_email_accounts, list_emails, and read_email instead. To list/rename/archive/delete/fork chats use the list_sessions and manage_session tools instead.",
    ),
    (
        r"edit_image",
        r"Edit an image in the gallery: upscale (increase resolution), remove background (rembg), inpaint (fill selected area), or harmonize (blend edits). Specify image ID and action.",
    ),
    (
        r"trigger_research",
        r"Start a deep research job on any topic — appears in the Deep Research sidebar, streams progress, produces a detailed report. Use for 'research X', 'look into Y', 'do deep research on Z', 'investigate'. NOT a scheduled task — it runs now and surfaces in the sidebar.",
    ),
    (
        r"manage_bg_jobs",
        r"Inspect and control detached background `bash` jobs (the ones started with a `#!bg` marker). action='list' shows this chat's jobs (id/status/age/command); action='output' returns a job's captured output so far (check on a long-running job, or re-read a finished one); action='kill' stops a runaway job by id. Use for 'is the background job done', 'check on that job', 'show the build output', 'kill the background job', 'stop the bg task'. output/kill need a job_id from list.",
    ),
];
// keyword hints count: 24
/// Keyword hints used by the tool-index funnel.
pub const TOOL_KEYWORD_HINTS: &[(&[&str], &[&str])] = &[
    (
        &[
            r"email",
            r"emails",
            r"gmail",
            r"googlemail",
            r"inbox",
            r"mail",
            r"mails",
            r"message",
            r"messages",
            r"replies",
            r"reply",
            r"send",
            r"unread",
        ],
        &[
            r"archive_email",
            r"bulk_email",
            r"delete_email",
            r"list_email_accounts",
            r"list_emails",
            r"mark_email_read",
            r"read_email",
            r"reply_to_email",
            r"resolve_contact",
            r"scan_email_unsubscribes",
            r"send_email",
            r"ui_control",
            r"unsubscribe_email",
        ],
    ),
    (
        &[
            r"appointment",
            r"calendar",
            r"event",
            r"meeting",
            r"schedule",
        ],
        &[r"manage_calendar"],
    ),
    (
        &[
            r"background job",
            r"background jobs",
            r"background task",
            r"bg job",
            r"bg jobs",
            r"check on that job",
            r"check the job",
            r"is the job done",
            r"job output",
            r"kill the background",
            r"kill the job",
            r"running job",
            r"stop the background",
        ],
        &[r"manage_bg_jobs"],
    ),
    (
        &[
            r"checklist",
            r"note",
            r"remember to",
            r"remind",
            r"reminder",
            r"todo",
        ],
        &[r"manage_notes"],
    ),
    (
        &[
            r"archive chat",
            r"archive session",
            r"chat history",
            r"delete chat",
            r"delete session",
            r"fork chat",
            r"fork session",
            r"my chats",
            r"name my chats",
            r"name the chats",
            r"rename chat",
            r"rename my chat",
            r"rename session",
            r"rename the chat",
            r"rename the session",
            r"rename them",
            r"sessions",
            r"these chats",
            r"those chats",
        ],
        &[r"list_sessions", r"manage_session"],
    ),
    (
        &[
            r"auto summarize",
            r"auto-summarize",
            r"automatically",
            r"background task",
            r"create a task",
            r"cron",
            r"daily task",
            r"each morning",
            r"every day",
            r"every evening",
            r"every hour",
            r"every morning",
            r"every night",
            r"every week",
            r"on a schedule",
            r"periodically",
            r"recurring",
            r"remind me every",
            r"schedule a",
            r"scheduled task",
            r"set up a task",
            r"summarize my inbox every",
        ],
        &[r"manage_tasks"],
    ),
    (
        &[r"address", r"contact", r"phone", r"who is"],
        &[r"manage_contact", r"resolve_contact"],
    ),
    (
        &[
            r"add contact",
            r"add to contacts",
            r"delete contact",
            r"edit contact",
            r"mailing address",
            r"new contact",
            r"postal code",
            r"remove contact",
            r"save contact",
            r"save for",
            r"save it for",
            r"save that for",
            r"save this for",
            r"save this one for",
            r"save this person",
            r"save to contacts",
            r"street address",
            r"their address",
            r"to address book",
            r"to contacts",
            r"to my contacts",
            r"update contact",
            r"zip code",
        ],
        &[r"manage_contact"],
    ),
    (
        &[
            r"ask another model",
            r"ask claude",
            r"ask deepseek",
            r"ask gemini",
            r"ask gpt",
            r"ask minimax",
            r"ask qwen",
            r"ask the",
            r"compare answers",
            r"compare models",
            r"delegate to",
            r"different model",
            r"have model",
            r"other model",
            r"second opinion",
            r"what does",
            r"what would",
        ],
        &[r"ask_teacher", r"chat_with_model", r"list_models"],
    ),
    (
        &[
            r"current",
            r"find info",
            r"find info online",
            r"find information",
            r"find information online",
            r"forecast",
            r"google",
            r"latest",
            r"look up",
            r"news",
            r"on the internet",
            r"online about",
            r"price of",
            r"search online",
            r"search the web",
            r"stock price",
            r"weather",
            r"web search",
        ],
        &[r"web_fetch", r"web_search"],
    ),
    (
        &[
            r"deep dive",
            r"deep research",
            r"do research",
            r"find out about",
            r"investigate",
            r"look into",
            r"look up everything",
            r"reasearch",
            r"report on",
            r"research",
            r"reserach",
            r"study up on",
        ],
        &[r"trigger_research"],
    ),
    (
        &[
            r"agent timeout",
            r"background model",
            r"change a setting",
            r"change my",
            r"change setting",
            r"change the voice",
            r"configure",
            r"default model",
            r"image quality",
            r"max tool calls",
            r"my settings",
            r"my voice",
            r"preference",
            r"preferences",
            r"remind me by",
            r"reminder channel",
            r"search engine",
            r"send reminders to",
            r"set my",
            r"set setting",
            r"speak faster",
            r"speak slower",
            r"task model",
            r"teacher model",
            r"token budget",
            r"tts voice",
            r"use that model for",
            r"use the voice",
            r"use this model for",
        ],
        &[r"manage_settings", r"ui_control"],
    ),
    (
        &[
            r"api call",
            r"api_call",
            r"gitea",
            r"home assistant",
            r"homeassistant",
            r"integration",
            r"integrations",
            r"jellyfin",
            r"linkding",
            r"miniflux",
        ],
        &[r"api_call"],
    ),
    (
        &[
            r"delete research",
            r"find research",
            r"list research",
            r"my reports",
            r"my research",
            r"open research",
            r"past research",
            r"read research",
            r"remove research",
            r"research about",
            r"research i did",
            r"research library",
            r"research on",
            r"saved research",
            r"the report",
            r"the research",
        ],
        &[r"manage_research", r"trigger_research"],
    ),
    (
        &[
            r"add a",
            r"change",
            r"edit",
            r"fix",
            r"in document",
            r"in the doc",
            r"in the docs",
            r"line",
            r"modify",
            r"paragraph",
            r"rename",
            r"replace",
            r"rewrite",
            r"section",
            r"the doc",
            r"the docs",
            r"the document",
            r"the documents",
            r"tweak",
            r"update",
        ],
        &[
            r"create_document",
            r"edit_document",
            r"suggest_document",
            r"update_document",
        ],
    ),
    (
        &[
            r"all my docs",
            r"delete document",
            r"delete the doc",
            r"delete this doc",
            r"find document",
            r"find my",
            r"find the",
            r"in my library",
            r"in the library",
            r"list doc",
            r"list docs",
            r"list document",
            r"list documents",
            r"my doc",
            r"my docs",
            r"my document",
            r"my documents",
            r"my file",
            r"my files",
            r"open doc",
            r"open document",
            r"open my",
            r"open the",
            r"read my",
            r"read the",
            r"remove document",
            r"remove the doc",
            r"saved document",
            r"show me the",
            r"show my",
            r"the file",
            r"the report",
            r"the write-up",
            r"the writeup",
            r"trash",
        ],
        &[r"edit_document", r"manage_documents"],
    ),
    (
        &[
            r"change theme",
            r"color scheme",
            r"colors of the ui",
            r"dark mode",
            r"light mode",
            r"make it dark",
            r"make it light",
            r"make the ui",
            r"switch theme",
            r"theme",
            r"toggle",
        ],
        &[r"ui_control"],
    ),
    (
        &[
            r"cancel serve",
            r"cookbook",
            r"kill cookbook",
            r"kill my model",
            r"kill serve",
            r"kill the model",
            r"running model",
            r"running models",
            r"running server",
            r"shut down vllm",
            r"shutdown vllm",
            r"stop cookbook",
            r"stop serving",
            r"stop the model",
            r"stop vllm",
            r"what is running",
            r"what's running",
            r"whats running",
        ],
        &[r"list_served_models", r"stop_served_model"],
    ),
    (
        &[
            r"cookbook server",
            r"debug launch",
            r"driver",
            r"drivers",
            r"gpu box",
            r"launch",
            r"launch command",
            r"llama.cpp",
            r"mlx",
            r"on the gpu",
            r"on the server",
            r"preset",
            r"presets",
            r"run the model",
            r"serve",
            r"sglang",
            r"spin up",
            r"start the model",
            r"vllm",
            r"what servers",
            r"which server",
        ],
        &[
            r"list_cached_models",
            r"list_cookbook_servers",
            r"list_serve_presets",
            r"serve_model",
            r"serve_preset",
        ],
    ),
    (
        &[
            r"cancel download",
            r"download",
            r"download progress",
            r"downloading",
            r"downloads",
            r"grab model",
            r"kill download",
            r"pull model",
            r"stop download",
            r"what's downloading",
        ],
        &[
            r"cancel_download",
            r"download_model",
            r"list_cookbook_servers",
            r"list_downloads",
        ],
    ),
    (
        &[
            r"best model for",
            r"find a model",
            r"hf search",
            r"hugging face",
            r"huggingface",
            r"models for",
            r"search for a model",
            r"search models",
        ],
        &[r"list_cached_models", r"search_hf_models"],
    ),
    (
        &[
            r"already downloaded",
            r"cached models",
            r"do i have",
            r"is it downloaded",
            r"list models",
            r"my models",
            r"on disk",
            r"what models do i have",
        ],
        &[r"list_cached_models", r"search_hf_models"],
    ),
    (
        &[
            r"agent mode",
            r"change model",
            r"chat mode",
            r"disable",
            r"enable",
            r"incognito",
            r"open chats",
            r"open documents",
            r"open email",
            r"open gallery",
            r"open inbox",
            r"open library",
            r"open memories",
            r"open memory",
            r"open notes",
            r"open sessions",
            r"open settings",
            r"open skills",
            r"research off",
            r"research on",
            r"search off",
            r"search on",
            r"set mode",
            r"shell off",
            r"shell on",
            r"show chats",
            r"show documents",
            r"show gallery",
            r"show inbox",
            r"show library",
            r"show memories",
            r"show memory",
            r"show notes",
            r"show sessions",
            r"show settings",
            r"show skills",
            r"switch model",
            r"turn off",
            r"turn on",
        ],
        &[r"ui_control"],
    ),
    (
        &[
            r"compose",
            r"create a doc",
            r"draft",
            r"essay",
            r"letter",
            r"outline",
            r"poem",
            r"story",
            r"write a",
        ],
        &[r"create_document", r"edit_document", r"update_document"],
    ),
];

/// One document written to the tool-index collection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDocument {
    /// Vector-store id (`builtin_<name>` or `mcp_<name>`).
    pub id: String,
    /// Canonical tool name.
    pub name: String,
    /// Searchable description.
    pub description: String,
    /// Which index pass produced the document.
    pub tool_type: IndexedToolType,
}

/// Source of an indexed tool document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexedToolType {
    /// A shipped built-in tool.
    Builtin,
    /// A tool supplied by an MCP server.
    Mcp,
}

impl IndexedToolType {
    /// Value of the `tool_type` metadata field.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::Mcp => "mcp",
        }
    }
}

impl IndexedDocument {
    /// Text embedded for a tool (`Tool: <name>\n<description>`).
    #[must_use]
    pub fn doc_text(&self) -> String {
        format!("Tool: {}\n{}", self.name, self.description)
    }
}

/// Build all built-in index documents from the description registry.
#[must_use]
pub fn builtin_index_documents() -> Vec<IndexedDocument> {
    BUILTIN_TOOL_DESCRIPTIONS
        .iter()
        .map(|(name, description)| IndexedDocument {
            id: format!("builtin_{name}"),
            name: (*name).to_owned(),
            description: (*description).to_owned(),
            tool_type: IndexedToolType::Builtin,
        })
        .collect()
}

/// `builtin_*` ids no longer present in the registry (they must be pruned,
/// or RAG keeps surfacing tools that no longer exist).
#[must_use]
pub fn stale_builtin_ids(existing: &[String]) -> Vec<String> {
    let desired = builtin_index_documents()
        .into_iter()
        .map(|doc| doc.id)
        .collect::<BTreeSet<_>>();
    existing
        .iter()
        .filter(|id| id.starts_with("builtin_") && !desired.contains(*id))
        .cloned()
        .collect()
}

/// Change signature for the built-in description set.
///
/// Python hashes this with SHA-256; this crate has no hashing dependency and
/// the value is only compared for equality, so the canonical sorted name list
/// is used instead. Persisting a Python-compatible digest is the caller's job.
#[must_use]
pub fn builtin_fingerprint(names: &[&str]) -> String {
    let mut sorted = names.to_vec();
    sorted.sort_unstable();
    sorted.join(",")
}

/// Parse the MCP prompt text into indexed documents.
///
/// Server headings look like `**server:**`; tool lines look like
/// `- tool_name: description`. The server identity is embedded so retrieval
/// can distinguish the same tool name on two servers.
#[must_use]
pub fn parse_mcp_tool_descriptions(text: &str) -> Vec<IndexedDocument> {
    let mut server = String::new();
    let mut docs = Vec::new();
    for line in text.trim().lines() {
        let line = line.trim();
        if line.starts_with("**") && line.ends_with(":**") {
            line.trim_matches(|ch: char| ch == '*' || ch == ':' || ch == ' ')
                .clone_into(&mut server);
        } else if let Some(rest) = line.strip_prefix("- ")
            && let Some((name, description)) = rest.split_once(':')
        {
            let name = name.trim();
            let description = description.trim();
            if name.is_empty() {
                continue;
            }
            let suffix = if server.is_empty() {
                String::new()
            } else {
                format!(" (server: {server})")
            };
            docs.push(IndexedDocument {
                id: format!("mcp_{name}"),
                name: name.to_owned(),
                description: format!("{description}{suffix}"),
                tool_type: IndexedToolType::Mcp,
            });
        }
    }
    docs
}

/// One candidate row returned by an embedding lane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RetrievalRow {
    /// Tool name carried in the metadata.
    pub name: &'static str,
    /// `1 - distance`, rounded to four decimals.
    pub score: f64,
    /// Lane that produced the row.
    pub lane: EmbeddingLane,
}

/// Embedding lanes, in retrieval priority order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingLane {
    /// User-configured lane, preferred when scores tie.
    Custom,
    /// Default fast-embed lane.
    FastEmbed,
    /// Any other lane.
    Other,
}

impl EmbeddingLane {
    fn priority(self) -> u8 {
        match self {
            Self::Custom => 0,
            Self::FastEmbed => 1,
            Self::Other => 99,
        }
    }
}

/// Sort by score (desc), then lane priority, and dedupe by tool name.
#[must_use]
pub fn rank_retrieval(rows: &[RetrievalRow], k: usize) -> Vec<&'static str> {
    if k == 0 {
        return Vec::new();
    }
    let mut sorted = rows.to_vec();
    sorted.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.lane.priority().cmp(&b.lane.priority()))
    });
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in sorted {
        if row.name.is_empty() || !seen.insert(row.name) {
            continue;
        }
        out.push(row.name);
        if out.len() >= k {
            break;
        }
    }
    out
}

/// State of the tool-index singleton, supplied by the caller.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolIndexState {
    /// Whether the index was built successfully.
    pub healthy: bool,
    /// Last construction attempt, milliseconds on the caller's clock.
    pub last_attempt_ms: Option<u64>,
    /// MCP generation already indexed.
    pub mcp_generation: i64,
}

/// Decision for `get_tool_index()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// The existing healthy index can be reused.
    UseCached,
    /// A recent failure is still inside the retry interval.
    Defer,
    /// Enough time has elapsed to attempt a rebuild.
    Reattempt,
}

/// Retry policy for tool-index construction.
#[must_use]
pub fn index_retry_decision(state: ToolIndexState, now_ms: u64) -> RetryDecision {
    if state.healthy {
        return RetryDecision::UseCached;
    }
    match state.last_attempt_ms {
        Some(last) if now_ms.saturating_sub(last) < TOOL_INDEX_RETRY_INTERVAL_MS => {
            RetryDecision::Defer
        }
        _ => RetryDecision::Reattempt,
    }
}

fn is_word_byte(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Word-boundary phrase match, equivalent to `\b<escaped keyword>\b` with
/// `re.I` as used by `_KEYWORD_HINTS`.
#[must_use]
pub fn word_boundary_contains(text: &str, phrase: &str) -> bool {
    if phrase.is_empty() {
        return false;
    }
    let lowered = text.to_lowercase();
    let phrase = phrase.to_lowercase();
    let mut offset = 0;
    while let Some(index) = lowered[offset..].find(&phrase) {
        let start = offset + index;
        let end = start + phrase.len();
        let before = lowered[..start].chars().next_back();
        let after = lowered[end..].chars().next();
        if before.is_none_or(|ch| !is_word_byte(ch)) && after.is_none_or(|ch| !is_word_byte(ch)) {
            return true;
        }
        offset = end;
    }
    false
}

/// Stopwords that must not be read as a contact name after "save ... for".
const CONTACT_STOPWORDS_AFTER_FOR: &[&str] = &[
    "later",
    "tomorrow",
    "yesterday",
    "now",
    "then",
    "today",
    "tonight",
    "me",
    "us",
    "you",
    "him",
    "her",
    "them",
    "myself",
    "yourself",
    "next",
    "this",
    "that",
    "the",
    "a",
    "an",
    "future",
    "real",
    "use",
    "uses",
    "another",
    "reference",
];

/// Structural recurring-schedule intent (typo-resilient "every dya").
#[must_use]
pub fn has_schedule_intent(text: &str) -> bool {
    let lowercase = text.to_lowercase();
    if lowercase.split_whitespace().any(|word| {
        word == "daily"
            || word == "nightly"
            || word == "hourly"
            || word == "weekly"
            || word == "monthly"
    }) {
        return true;
    }
    let tokens = lowercase
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    for pair in tokens.windows(2) {
        if pair[0] == "every" || pair[0] == "each" {
            return true;
        }
    }
    if pair_each_day(&tokens) {
        return true;
    }
    clock_time(&lowercase)
}

fn pair_each_day(tokens: &[&str]) -> bool {
    tokens.windows(2).any(|pair| {
        pair[0] == "each"
            && matches!(
                pair[1],
                "day" | "morning" | "night" | "week" | "hour" | "evening"
            )
    })
}

fn clock_time(text: &str) -> bool {
    let Some(at) = text.find("at ") else {
        return false;
    };
    let tail = &text[at + 3..];
    let mut chars = tail.chars().peekable();
    let mut digits = 0;
    while chars.peek().is_some_and(|ch: &char| ch.is_ascii_digit()) {
        chars.next();
        digits += 1;
    }
    if !(1..=2).contains(&digits) {
        return false;
    }
    if chars.peek() == Some(&':') {
        chars.next();
        let mut minutes = 0;
        while chars.peek().is_some_and(|ch: &char| ch.is_ascii_digit()) {
            chars.next();
            minutes += 1;
        }
        if minutes != 2 {
            return false;
        }
    }
    let rest = chars.collect::<String>();
    let rest = rest.trim_start();
    rest.starts_with("am")
        || rest.starts_with("pm")
        || rest.starts_with("a.m")
        || rest.starts_with("p.m")
}

/// Structural URL/site intent, so stubbed embeddings still surface web tools.
#[must_use]
pub fn has_web_reference(text: &str) -> bool {
    let lowered = text.to_lowercase();
    if lowered.contains("http://") || lowered.contains("https://") || lowered.contains("www.") {
        return true;
    }
    let verbs = ["visit", "open", "fetch", "check", "read"];
    let objects = ["url", "link", "site", "website", "page"];
    let tokens = lowered
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    tokens
        .windows(2)
        .any(|pair| verbs.contains(&pair[0]) && objects.contains(&pair[1]))
        || tokens.windows(3).any(|triple| {
            verbs.contains(&triple[0]) && triple[1] == "this" && objects.contains(&triple[2])
        })
}

/// Strong "store this information about a named person" signal.
#[must_use]
pub fn contact_only_signal(query: &str) -> bool {
    let lowered = query.to_lowercase();
    if word_boundary_contains(&lowered, "to my contacts")
        || word_boundary_contains(&lowered, "in my contacts")
        || word_boundary_contains(&lowered, "into my contacts")
        || word_boundary_contains(&lowered, "to contacts")
        || word_boundary_contains(&lowered, "to address book")
        || word_boundary_contains(&lowered, "in my address book")
    {
        return true;
    }
    let tokens = lowered
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>();
    if let Some(save) = tokens.iter().position(|token| *token == "save") {
        let tail = &tokens[save + 1..];
        if let Some(pos) = tail
            .iter()
            .position(|token| *token == "for" || *token == "to")
        {
            if pos > 3 {
                return false;
            }
            let relevant = &tail[pos + 1..];
            if let Some(name) = relevant.first()
                && name.chars().all(|ch| ch.is_ascii_alphabetic())
                && !CONTACT_STOPWORDS_AFTER_FOR.contains(name)
            {
                return true;
            }
        }
        if tail
            .iter()
            .take(3)
            .any(|token| matches!(*token, "his" | "her" | "their"))
            && tail.iter().any(|token| {
                matches!(
                    *token,
                    "address" | "phone" | "number" | "email" | "contact" | "details"
                )
            })
        {
            return true;
        }
    }
    false
}

/// Final tool set for a query (`get_tools_for_query`).
#[must_use]
pub fn tools_for_query(
    query: &str,
    retrieved: &[&str],
    always_include: &[&str],
) -> BTreeSet<String> {
    let mut base = always_include
        .iter()
        .chain(retrieved.iter())
        .map(|name| (*name).to_owned())
        .collect::<BTreeSet<_>>();
    let lowered = query.to_lowercase();
    for (keywords, tools) in TOOL_KEYWORD_HINTS {
        if keywords
            .iter()
            .any(|keyword| word_boundary_contains(&lowered, keyword))
        {
            base.extend(tools.iter().map(|name| (*name).to_owned()));
        }
    }
    if has_schedule_intent(&lowered) {
        base.insert("manage_tasks".to_owned());
    }
    if has_web_reference(query) {
        base.insert("web_search".to_owned());
        base.insert("web_fetch".to_owned());
    }
    if contact_only_signal(query) {
        base.insert("manage_contact".to_owned());
        if base.contains("manage_contact") {
            base.remove("manage_memory");
        }
    }
    base
}

// ---------------------------------------------------------------------------
// T4363 — the 18 concrete built-in scheduled-action bodies, as decisions
// ---------------------------------------------------------------------------

/// Kind of effect a scheduled action can have, used to gate execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionEffect {
    /// Reads data and emits a digest without mutating anything.
    ReadOnly,
    /// Mutates server-stored private data.
    PrivateWrite,
    /// Sends mail or performs another externally visible action.
    ExternalSideEffect,
    /// Runs code or a command.
    CodeExecution,
    /// Calls a model as part of the pass.
    ModelCall,
    /// Changes administrative configuration or launches a service.
    AdminChange,
}

/// One entry of `BUILTIN_ACTIONS` with its decision metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinAction {
    /// Registry key from `builtin_actions.py:3394`.
    pub name: &'static str,
    /// UI/API description from `BUILTIN_ACTION_INFO`.
    pub description: &'static str,
    /// Coarse effect used by foreground and approval gates.
    pub effect: ActionEffect,
    /// Whether the action refuses to run without an owner scope.
    pub requires_owner: bool,
    /// Whether the foreground gate must be quiet first.
    pub needs_foreground_quiet: bool,
}

/// The 18 action bodies registered in `BUILTIN_ACTIONS`.
///
/// `ping_events` and `ping_notes` are deliberately absent: Python removed
/// them from the user-facing registry.
pub const BUILTIN_ACTIONS: &[BuiltinAction] = &[
    BuiltinAction {
        name: "tidy_sessions",
        description: "Clean up empty chat sessions and auto-sort into folders",
        effect: ActionEffect::PrivateWrite,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "tidy_documents",
        description: "Remove junk/empty documents",
        effect: ActionEffect::PrivateWrite,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "consolidate_memory",
        description: "Remove duplicate memories",
        effect: ActionEffect::PrivateWrite,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "tidy_research",
        description: "Remove orphaned research files (sessions that were deleted)",
        effect: ActionEffect::PrivateWrite,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "summarize_emails",
        description: "Pre-generate AI summaries for new inbox emails",
        effect: ActionEffect::ModelCall,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "draft_email_replies",
        description: "Pre-draft AI reply suggestions for new inbox emails",
        effect: ActionEffect::ModelCall,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "email_auto_translate",
        description: "Detect foreign-language emails and cache translated text for the email reader",
        effect: ActionEffect::ModelCall,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "extract_email_events",
        description: "Scan emails for booking/meeting confirmations and auto-add to calendar",
        effect: ActionEffect::ModelCall,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "classify_events",
        description: "Tag upcoming events with importance (low/normal/high/critical) and type (work/health/travel/etc.); colors them too",
        effect: ActionEffect::ModelCall,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "daily_brief",
        description: "Build a morning digest: today's calendar, unread email count + top senders, active todos",
        effect: ActionEffect::ReadOnly,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "learn_sender_signatures",
        description: "LLM learns each sender's signature from 3+ of their recent emails; cached per address so future renders fold sigs reliably without heuristics",
        effect: ActionEffect::ModelCall,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "ssh_command",
        description: "Run a shell command on a local or remote host",
        effect: ActionEffect::CodeExecution,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "run_script",
        description: "Run a script locally or on ODYSSEUS_SCRIPT_HOST",
        effect: ActionEffect::CodeExecution,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "run_local",
        description: "Run a script locally (no SSH)",
        effect: ActionEffect::CodeExecution,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "test_skills",
        description: "Run the per-skill Test on every skill: agent run + LLM judge → records verdict on the skill (pass/needs_work/fail/inconclusive). Advisory only — never rewrites or demotes anything.",
        effect: ActionEffect::ModelCall,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "audit_skills",
        description: "Audit unaudited skills after enough new skills are added: test, narrow metadata, self-edit/retry, optional teacher rewrite, tag duplicates/trivial skills, and publish/draft using the auto-approve threshold.",
        effect: ActionEffect::ModelCall,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "check_email_urgency",
        description: "Scan unread emails hourly, tag urgent/reply-soon/newsletter/marketing/spam, and send a reminder when a new email needs a fast reply.",
        effect: ActionEffect::ExternalSideEffect,
        requires_owner: false,
        needs_foreground_quiet: true,
    },
    BuiltinAction {
        name: "cookbook_serve",
        description: "Launch a Cookbook model serve as a scheduled task, with optional hard-stop after N minutes",
        effect: ActionEffect::AdminChange,
        requires_owner: true,
        needs_foreground_quiet: true,
    },
];

/// Look up one action's decision metadata.
#[must_use]
pub fn builtin_action(name: &str) -> Option<&'static BuiltinAction> {
    BUILTIN_ACTIONS.iter().find(|action| action.name == name)
}

/// Command target chosen by `action_ssh_command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshDecision {
    /// Empty command: the body returns `(message, False)`.
    MissingCommand,
    /// Run through bash locally, with a 120 s timeout.
    Local120,
    /// Run over SSH on the named host, with a 120 s timeout.
    Remote120,
}

/// Pure target decision for a scheduled SSH command.
#[must_use]
pub fn ssh_command_decision(command: &str, host: &str) -> SshDecision {
    if command.trim().is_empty() {
        return SshDecision::MissingCommand;
    }
    let host = host.trim().to_lowercase();
    if matches!(host.as_str(), "" | "localhost" | "127.0.0.1" | "local") {
        SshDecision::Local120
    } else {
        SshDecision::Remote120
    }
}

/// Target chosen by `action_run_script` / `action_run_local`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptDecision {
    /// Empty script: no execution.
    MissingScript,
    /// Local run with a 300 s timeout.
    Local300,
    /// Remote run via SSH with a 300 s timeout.
    Remote300,
}

/// Pure target decision for a scheduled script.
#[must_use]
pub fn run_script_decision(
    script: &str,
    configured_host: Option<&str>,
    allow_remote: bool,
) -> ScriptDecision {
    if script.trim().is_empty() {
        return ScriptDecision::MissingScript;
    }
    let host = configured_host.unwrap_or("localhost").trim().to_lowercase();
    if !allow_remote || matches!(host.as_str(), "" | "localhost" | "127.0.0.1" | "local") {
        ScriptDecision::Local300
    } else {
        ScriptDecision::Remote300
    }
}

/// Permission decision for `action_tidy_research`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TidyResearchDecision {
    /// No directory: no work to report.
    NoDirectory,
    /// A regular user may not delete unattributable files.
    NotPermitted,
    /// Scan and prune only unparseable files.
    PruneBrokenOnly,
}

/// `action_tidy_research` never deletes a valid file just because its session
/// disappeared, and a broken file has no owner stamp — clearing one requires
/// admin or single-user deployment.
#[must_use]
pub fn tidy_research_decision(directory_exists: bool, privileged: bool) -> TidyResearchDecision {
    if !directory_exists {
        TidyResearchDecision::NoDirectory
    } else if !privileged {
        TidyResearchDecision::NotPermitted
    } else {
        TidyResearchDecision::PruneBrokenOnly
    }
}

/// Owner-scope decision shared by `test_skills` and `audit_skills`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeDecision {
    /// Refuse with the exact reason the Python body returns.
    Refuse,
    /// Run for this owner.
    Allow,
}

/// Refuse an empty owner before loading every user's skills.
#[must_use]
pub fn skill_owner_scope(owner: &str) -> ScopeDecision {
    if owner.trim().is_empty() {
        ScopeDecision::Refuse
    } else {
        ScopeDecision::Allow
    }
}

/// Declined-action reason strings, kept verbatim for the UI.
pub const TEST_SKILLS_SCOPE_REASON: &str =
    "test_skills requires an owner on the task — refusing to run without scope.";
/// Why audit-skills actions are scoped to their owner.
pub const AUDIT_SKILLS_SCOPE_REASON: &str =
    "audit_skills requires an owner — refusing to run without scope.";

/// Decoded `action_cookbook_serve` configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServeConfig {
    /// Saved preset name, when one was supplied.
    pub preset: String,
    /// `HuggingFace` repo id.
    pub repo_id: String,
    /// Explicit serve command.
    pub cmd: String,
    /// Target host.
    pub host: String,
    /// Minutes after launch at which to hard-stop the serve.
    pub end_after_min: i64,
    /// Whether to register the served model as the default endpoint.
    pub set_default: bool,
}

/// Validation outcome for a scheduled Cookbook serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServeDecision {
    /// The `command` field is not JSON.
    InvalidJson,
    /// The decoded value is not an object.
    NotAnObject,
    /// A usable configuration.
    Launch(ServeConfig),
}

/// Parse the JSON config carried by `action_cookbook_serve`.
#[must_use]
pub fn cookbook_serve_config(command: &str) -> ServeDecision {
    let Some(parsed) = parse_json(command.trim()) else {
        return ServeDecision::InvalidJson;
    };
    if !parsed.is_object() {
        return ServeDecision::NotAnObject;
    }
    let text = |key: &str| -> String {
        parsed
            .get(key)
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim()
            .to_owned()
    };
    let end_after_min = parsed
        .get("end_after_min")
        .and_then(|value| match value {
            JsonValue::Number(raw) => raw.parse::<i64>().ok(),
            JsonValue::String(raw) => raw.trim().parse::<i64>().ok(),
            _ => None,
        })
        .unwrap_or(0);
    ServeDecision::Launch(ServeConfig {
        preset: text("preset"),
        repo_id: text("repo_id"),
        cmd: text("cmd"),
        host: {
            let host = text("host");
            if host.is_empty() {
                text("remote_host")
            } else {
                host
            }
        },
        end_after_min,
        set_default: parsed.get("set_default").is_none_or(JsonValue::truthy),
    })
}

/// User-facing message for a launched serve (`action_cookbook_serve`).
#[must_use]
pub fn cookbook_serve_message(repo_id: &str, session_id: &str, end_after_min: i64) -> String {
    if end_after_min != 0 {
        format!(
            "Launched {repo_id} (session {session_id}); stops {end_after_min} min after this ran"
        )
    } else {
        format!("Launched {repo_id} (session {session_id})")
    }
}

/// Progressive fallbacks used by `action_extract_email_events`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmailAttempt {
    /// Label used in logs/results.
    pub label: &'static str,
    /// Days of mail scanned.
    pub days_back: u8,
    /// Maximum emails processed.
    pub max_process: u8,
    /// Timeout for this attempt, seconds.
    pub timeout_s: u16,
}

/// The three attempts, in order, from `action_extract_email_events`.
pub const EMAIL_EVENT_ATTEMPTS: &[EmailAttempt] = &[
    EmailAttempt {
        label: "3d window, 3 emails",
        days_back: 3,
        max_process: 3,
        timeout_s: 240,
    },
    EmailAttempt {
        label: "3d window, 2 emails",
        days_back: 3,
        max_process: 2,
        timeout_s: 150,
    },
    EmailAttempt {
        label: "1d window, 1 email",
        days_back: 1,
        max_process: 1,
        timeout_s: 90,
    },
];

/// First-run scale guard for `action_check_email_urgency`.
pub const URGENCY_LOOKBACK_DAYS: u8 = 7;

/// Minimum score that makes a mail reply-soon/urgent.
pub const URGENCY_NOTIFY_SCORE: u8 = 2;

/// Re-notification decision for one urgency verdict.
#[must_use]
pub fn urgency_notification(age_days: u8, score: u8, uid_seen_before: bool) -> bool {
    age_days <= URGENCY_LOOKBACK_DAYS && !uid_seen_before && score >= URGENCY_NOTIFY_SCORE
}

// ---------------------------------------------------------------------------
// T4364 — the 33 concrete handler registrations, with duplicate detection
// ---------------------------------------------------------------------------

/// Identifier of one concrete `execute(content, ctx)` handler.
///
/// A schema name alone is not a handler: every variant corresponds to a real
/// `BashTool().execute` / `do_manage_endpoints`-style body in the Python
/// registry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HandlerId {
    /// `BashTool`.
    Bash,
    /// `PythonTool`.
    Python,
    /// `WebSearchTool`.
    WebSearch,
    /// `WebFetchTool`.
    WebFetch,
    /// `ReadFileTool`.
    ReadFile,
    /// `WriteFileTool`.
    WriteFile,
    /// `EditFileTool`.
    EditFile,
    /// `ApplyPatchTool`.
    ApplyPatch,
    /// `TodoWriteTool`.
    TodoWrite,
    /// `LsTool`.
    Ls,
    /// `GlobTool`.
    Glob,
    /// `GrepTool`.
    Grep,
    /// `CreateDocumentTool`.
    CreateDocument,
    /// `UpdateDocumentTool`.
    UpdateDocument,
    /// `EditDocumentTool`.
    EditDocument,
    /// `SuggestDocumentTool`.
    SuggestDocument,
    /// `ManageDocumentTool`.
    ManageDocuments,
    /// `GetWorkspaceTool`.
    GetWorkspace,
    /// `AskUserTool`.
    AskUser,
    /// `UpdatePlanTool`.
    UpdatePlan,
    /// `ChatWithModelTool`.
    ChatWithModel,
    /// `AskTeacherTool`.
    AskTeacher,
    /// `ListModelsTool`.
    ListModels,
    /// `ManageBgJobsTool`.
    ManageBgJobs,
    /// `CreateSessionTool`.
    CreateSession,
    /// `ListSessionsTool`.
    ListSessions,
    /// `SendToSessionTool`.
    SendToSession,
    /// `ManageSessionTool`.
    ManageSession,
    /// `do_manage_endpoints`.
    ManageEndpoints,
    /// `do_manage_mcp`.
    ManageMcp,
    /// `do_manage_webhooks`.
    ManageWebhooks,
    /// `do_manage_tokens`.
    ManageTokens,
    /// `do_manage_settings`.
    ManageSettings,
}

/// The 33 `TOOL_HANDLERS` entries: 28 class-based plus 5 admin adapters.
pub const CONCRETE_HANDLERS: &[(&str, HandlerId)] = &[
    ("bash", HandlerId::Bash),
    ("python", HandlerId::Python),
    ("web_search", HandlerId::WebSearch),
    ("web_fetch", HandlerId::WebFetch),
    ("read_file", HandlerId::ReadFile),
    ("write_file", HandlerId::WriteFile),
    ("edit_file", HandlerId::EditFile),
    ("apply_patch", HandlerId::ApplyPatch),
    ("todowrite", HandlerId::TodoWrite),
    ("ls", HandlerId::Ls),
    ("glob", HandlerId::Glob),
    ("grep", HandlerId::Grep),
    ("create_document", HandlerId::CreateDocument),
    ("update_document", HandlerId::UpdateDocument),
    ("edit_document", HandlerId::EditDocument),
    ("suggest_document", HandlerId::SuggestDocument),
    ("manage_documents", HandlerId::ManageDocuments),
    ("get_workspace", HandlerId::GetWorkspace),
    ("ask_user", HandlerId::AskUser),
    ("update_plan", HandlerId::UpdatePlan),
    ("chat_with_model", HandlerId::ChatWithModel),
    ("ask_teacher", HandlerId::AskTeacher),
    ("list_models", HandlerId::ListModels),
    ("manage_bg_jobs", HandlerId::ManageBgJobs),
    ("create_session", HandlerId::CreateSession),
    ("list_sessions", HandlerId::ListSessions),
    ("send_to_session", HandlerId::SendToSession),
    ("manage_session", HandlerId::ManageSession),
    ("manage_endpoints", HandlerId::ManageEndpoints),
    ("manage_mcp", HandlerId::ManageMcp),
    ("manage_webhooks", HandlerId::ManageWebhooks),
    ("manage_tokens", HandlerId::ManageTokens),
    ("manage_settings", HandlerId::ManageSettings),
];

/// A duplicate tool name in a handler registration table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateHandler {
    /// Name that appeared more than once.
    pub name: String,
}

/// Build a handler map from an explicit registration table.
///
/// Python's `TOOL_HANDLERS.update(ADMIN_TOOL_HANDLERS)` silently overwrites a
/// duplicate; here a duplicate is an error, because two different bodies
/// cannot both own the same tool name.
///
/// # Errors
///
/// Returns [`DuplicateHandler`] if a tool name appears twice.
pub fn build_handler_registry<'a>(
    entries: &[(&'a str, HandlerId)],
) -> Result<BTreeMap<&'a str, HandlerId>, DuplicateHandler> {
    let mut out = BTreeMap::new();
    for (name, handler) in entries {
        if out.insert(*name, *handler).is_some() {
            return Err(DuplicateHandler {
                name: (*name).to_owned(),
            });
        }
    }
    Ok(out)
}

/// The canonical 33-handler registry.
///
/// # Errors
///
/// Returns [`DuplicateHandler`] if the static table is ever edited into a
/// duplicate name.
pub fn concrete_handler_registry() -> Result<BTreeMap<&'static str, HandlerId>, DuplicateHandler> {
    build_handler_registry(CONCRETE_HANDLERS)
}
