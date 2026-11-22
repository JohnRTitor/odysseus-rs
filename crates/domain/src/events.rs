//! The SSE event vocabulary — the wire contract between the server and the
//! browser.
//!
//! Every event shape the Python can emit has exactly one variant of
//! [`StreamEvent`], and the bytes this module produces are **byte-identical**
//! to the Python's. That is not a stylistic goal: `API_MIGRATION.md` §1.4
//! calls the event vocabulary "the single most important compatibility
//! surface in the migration", and the browser dispatches on the exact event
//! names and payload keys.
//!
//! # Where the vocabulary comes from
//!
//! | Producer | Events |
//! |---|---|
//! | `src/llm_core.py` (provider stream) | `delta`, `usage`, `tool_calls`, `tool_call_delta`, `model_actual`, `event: error`, `[DONE]` |
//! | `src/agent_loop.py` (agent run) | `agent_prep`, `agent_step`, `agent_terminal`, `tool_start`, `tool_progress`, `tool_output`, `ask_user`, `plan_update`, `doc_stream_open`, `doc_stream_delta`, `doc_update`, `doc_suggestions`, `ui_control`, `web_sources`, `compacted`, `context_trimmed`, `metrics`, `budget_exceeded`, `rounds_exhausted`, `loop_breaker_triggered`, `intent_nudge_exhausted`, `generated_image`, `fallback` |
//! | `routes/chat_routes.py` (chat route) | `workspace_rejected`, `attachments`, `rag_sources`, `memories_used`, `model_info`, `research_progress`, `research_sources`, `research_findings`, `research_done`, `message_saved`, `chat_terminal`, `tool_approval_resolved` |
//! | `src/teacher_escalation.py` | `teacher_takeover`, `escalation_failed`, `skill_save_failed` |
//!
//! # Byte-identity
//!
//! Python's `json.dumps` defaults are `separators=(", ", ": ")` and
//! `ensure_ascii=True`, and floats are rendered with `float.__repr__`.
//! `serde_json`'s defaults differ on all three counts (`","`/`":"`, raw
//! UTF-8, and a different float format), so this module ships
//! [`PythonFormatter`] — a `serde_json` formatter that reproduces the Python
//! defaults exactly — and renders every event through it.
//!
//! The one deliberate divergence: a non-finite float. Python writes `NaN`,
//! `Infinity` and `-Infinity`, which are **not** valid JSON and make
//! `JSON.parse` throw in the browser. `serde_json` writes `null` for them
//! before the formatter is consulted, so this module writes `null` too.
//!
//! # Open payloads
//!
//! Several events carry a payload the Python builds as a plain `dict`:
//! the metrics bag, `tool_output`, `doc_update`, `ask_user`, `ui_control` and
//! the source lists. Their key **order** is the producer's insertion order
//! and their key **set** differs per producer — the metrics bag is assembled
//! by three code paths and `tool_output` by four. Those payloads are
//! therefore modelled as [`JsonObject`], an insertion-ordered map, rather than
//! as a struct with a fixed field order.
//!
//! # The teacher marker
//!
//! The teacher escalation forwards the teacher model's events with a trailing
//! `"teacher": true` marker (`teacher_escalation.py:657`) so the browser can
//! keep the primary and the teacher segment apart. The marker is a
//! **top-level** key: for a flat payload it is the last key of the payload
//! map, and for a `{"type": …, "data": …}` payload it is a sibling of
//! `data`.

use std::io::{self, Write};

use {
    serde::{
        Serialize,
        ser::{SerializeMap, Serializer},
    },
    serde_json::ser::Formatter,
};

// ─────────────────────────────────────────────────────────────────────────────
// JSON value
// ─────────────────────────────────────────────────────────────────────────────

/// A JSON object that keeps its insertion order.
///
/// The Python builds several event payloads as plain `dict`s whose key order
/// is the insertion order and whose key set differs per producer. A
/// `BTreeMap`-backed map would silently reorder those keys and break
/// byte-identity, so this crate carries its own ordered map.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct JsonObject {
    entries: Vec<(String, JsonValue)>,
}

impl JsonObject {
    /// An empty object.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty object with room for `capacity` entries.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: Vec::with_capacity(capacity),
        }
    }

    /// Appends `key`/`value`, replacing an existing entry with the same key.
    ///
    /// Replacing keeps the original position, exactly like a Python dict.
    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<JsonValue>) {
        let key = key.into();
        let value = value.into();
        match self.entries.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((key, value)),
        }
    }

    /// The value stored under `key`, if any.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&JsonValue> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Whether `key` is present.
    #[must_use]
    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the object has no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries, in insertion order.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &JsonValue)> {
        self.entries.iter().map(|(k, v)| (k.as_str(), v))
    }
}

impl Serialize for JsonObject {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.entries.len()))?;
        for (key, value) in &self.entries {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl FromIterator<(String, JsonValue)> for JsonObject {
    fn from_iter<T: IntoIterator<Item = (String, JsonValue)>>(iter: T) -> Self {
        let mut object = Self::new();
        for (key, value) in iter {
            object.insert(key, value);
        }
        object
    }
}

/// A JSON value.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum JsonValue {
    /// `null`.
    Null,
    /// `true` / `false`.
    Bool(bool),
    /// A JSON integer.
    Int(i64),
    /// A JSON number with a fractional part.
    Float(f64),
    /// A JSON string.
    Str(String),
    /// A JSON array.
    Array(Vec<JsonValue>),
    /// A JSON object.
    Object(JsonObject),
}

impl JsonValue {
    /// The string payload, if this is a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// The integer payload, if this is an integer.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(i) => Some(*i),
            _ => None,
        }
    }

    /// The numeric payload, if this is a number.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            #[expect(
                clippy::cast_precision_loss,
                reason = "an integer above 2^53 has no exact f64 representation"
            )]
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// The boolean payload, if this is a boolean.
    #[must_use]
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// The array payload, if this is an array.
    #[must_use]
    pub fn as_array(&self) -> Option<&[JsonValue]> {
        match self {
            Self::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    /// The object payload, if this is an object.
    #[must_use]
    pub fn as_object(&self) -> Option<&JsonObject> {
        match self {
            Self::Object(o) => Some(o),
            _ => None,
        }
    }
}

impl Serialize for JsonValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(b) => serializer.serialize_bool(*b),
            Self::Int(i) => serializer.serialize_i64(*i),
            Self::Float(f) => serializer.serialize_f64(*f),
            Self::Str(s) => serializer.serialize_str(s),
            Self::Array(a) => a.serialize(serializer),
            Self::Object(o) => o.serialize(serializer),
        }
    }
}

impl From<bool> for JsonValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for JsonValue {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for JsonValue {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u32> for JsonValue {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<f64> for JsonValue {
    fn from(value: f64) -> Self {
        Self::Float(value)
    }
}

impl From<&str> for JsonValue {
    fn from(value: &str) -> Self {
        Self::Str(value.to_owned())
    }
}

impl From<String> for JsonValue {
    fn from(value: String) -> Self {
        Self::Str(value)
    }
}

impl From<JsonObject> for JsonValue {
    fn from(value: JsonObject) -> Self {
        Self::Object(value)
    }
}

impl From<Vec<JsonValue>> for JsonValue {
    fn from(value: Vec<JsonValue>) -> Self {
        Self::Array(value)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Python-compatible JSON rendering
// ─────────────────────────────────────────────────────────────────────────────

/// A `serde_json` formatter that reproduces Python's `json.dumps` defaults.
///
/// * `separators=(", ", ": ")` — a space after every comma and colon.
/// * `ensure_ascii=True` — every non-ASCII character is escaped as `\uXXXX`.
/// * Floats are rendered with `float.__repr__`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PythonFormatter;

impl Formatter for PythonFormatter {
    fn begin_array_value<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_key<W>(&mut self, writer: &mut W, first: bool) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        if first {
            Ok(())
        } else {
            writer.write_all(b", ")
        }
    }

    fn begin_object_value<W>(&mut self, writer: &mut W) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        writer.write_all(b": ")
    }

    fn write_string_fragment<W>(&mut self, writer: &mut W, fragment: &str) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        // `serde_json` hands over the characters it does not escape itself —
        // quotes, backslashes and control characters go through
        // `write_char_escape`. Everything that reaches this method is either
        // printable ASCII or a non-ASCII character, which Python's
        // `ensure_ascii=True` escapes.
        for ch in fragment.chars() {
            if ch.is_ascii() {
                writer.write_all(ch.encode_utf8(&mut [0u8; 4]).as_bytes())?;
            } else {
                write_unicode_escape(writer, ch)?;
            }
        }
        Ok(())
    }

    fn write_f64<W>(&mut self, writer: &mut W, value: f64) -> io::Result<()>
    where
        W: ?Sized + Write,
    {
        writer.write_all(python_float_repr(value).as_bytes())
    }
}

/// Writes `ch` as Python's `ensure_ascii=True` escape: `\uXXXX`, or a
/// surrogate pair for characters outside the basic multilingual plane.
fn write_unicode_escape<W>(writer: &mut W, ch: char) -> io::Result<()>
where
    W: ?Sized + Write,
{
    let code = u32::from(ch);
    if code <= 0xffff {
        write!(writer, "\\u{code:04x}")
    } else {
        let offset = code - 0x10000;
        let high = 0xd800 + (offset >> 10);
        let low = 0xdc00 + (offset & 0x3ff);
        write!(writer, "\\u{high:04x}\\u{low:04x}")
    }
}

/// Renders `value` the way Python's `json.dumps` renders a float.
///
/// Python uses `float.__repr__`: the shortest round-tripping digit string,
/// printed in fixed notation when the decimal point sits in `(-4, 16]` and in
/// exponential notation otherwise, always with at least one fractional digit
/// in fixed notation (`2.0`) and at least two exponent digits (`1e-05`).
fn python_float_repr(value: f64) -> String {
    if value == 0.0 {
        return if value.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }

    let negative = value < 0.0;
    // `{:e}` is Rust's shortest round-tripping scientific form: `1.5e-8`,
    // `1e30`, `0e0`. It always contains an `e` and a parsable exponent, so
    // the fallbacks below are unreachable.
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);

    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };

    // `decpt` is the position of the decimal point: the value is
    // `0.<digits> * 10^decpt`.
    let decpt = i64::from(exponent) + 1;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if decpt <= -4 || decpt > 16 {
        // Exponential notation: `d.ddde+XX`.
        let (first, rest) = digits.split_at(1);
        out.push_str(first);
        if !rest.is_empty() {
            out.push('.');
            out.push_str(rest);
        }
        out.push('e');
        let power = decpt - 1;
        out.push(if power < 0 { '-' } else { '+' });
        let magnitude = power.unsigned_abs();
        if magnitude < 10 {
            out.push('0');
        }
        out.push_str(&magnitude.to_string());
    } else if decpt <= 0 {
        // `0.000…digits`.
        out.push_str("0.");
        for _ in 0..-decpt {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        // `decpt` is positive here, so the conversion cannot fail.
        let width = usize::try_from(decpt).unwrap_or(0);
        if width >= digits.len() {
            // `digits000.0` — always one fractional digit.
            out.push_str(digits);
            for _ in 0..(width - digits.len()) {
                out.push('0');
            }
            out.push_str(".0");
        } else {
            out.push_str(&digits[..width]);
            out.push('.');
            out.push_str(&digits[width..]);
        }
    }
    out
}

/// Renders `value` with Python's `json.dumps` rules.
///
/// Public so other crates can render their own payloads with the same
/// separators, `ensure_ascii` escaping and float representation.
#[must_use]
pub fn to_python_json<T: Serialize + ?Sized>(value: &T) -> String {
    let mut buffer: Vec<u8> = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut buffer, PythonFormatter);
    // Writing into a `Vec<u8>` cannot fail and every payload in this module
    // is a map of scalars, so `serde_json` has no error to report here.
    let _ = value.serialize(&mut serializer);
    String::from_utf8(buffer).unwrap_or_default()
}

// ─────────────────────────────────────────────────────────────────────────────
// Event payloads
// ─────────────────────────────────────────────────────────────────────────────

/// Skips a `false` boolean, the way Python omits a flag it never sets.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde calls the `skip_serializing_if` predicate with a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

/// A streamed text fragment.
///
/// Wire shape: `{"delta": "…"}`, plus `"thinking": true` when the fragment is
/// model reasoning rather than answer text.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct DeltaEvent {
    /// The text fragment.
    pub delta: String,
    /// `true` when the fragment is reasoning rather than answer text.
    ///
    /// The Python sets the key only when it is true (`llm_core.py:352`).
    #[serde(skip_serializing_if = "is_false")]
    pub thinking: bool,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// Token accounting reported by the provider.
///
/// Wire shape: `{"type": "usage", "data": {…}}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct UsageEvent {
    /// The usage counters.
    pub data: UsageData,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The `data` object of a [`UsageEvent`].
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct UsageData {
    /// Prompt tokens consumed.
    pub input_tokens: i64,
    /// Tokens generated.
    pub output_tokens: i64,
    /// The model the provider actually served.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The model the caller asked for, when it differs from `model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    /// The backend's true decode speed, in tokens per second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gen_tps: Option<f64>,
    /// The backend's prefill speed, in tokens per second.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefill_tps: Option<f64>,
}

/// A complete set of native tool calls.
///
/// Wire shape: `{"type": "tool_calls", "calls": [{"id", "name", "arguments"}]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ToolCallsEvent {
    /// The calls the model asked for.
    pub calls: Vec<ToolCall>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// One native tool call.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ToolCall {
    /// The provider's call identifier.
    pub id: String,
    /// The tool name.
    pub name: String,
    /// The arguments, as the JSON **string** the provider sent.
    pub arguments: String,
    /// The provider's opaque extra payload, when it sent one.
    ///
    /// Gemini 3 returns a `thought_signature` here that has to be echoed
    /// back on the next request (`llm_core.py:3309`), so the port carries it
    /// through verbatim. The key is absent for every other provider.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra_content: Option<JsonValue>,
}

/// A streamed tool-call argument fragment.
///
/// Wire shape: `{"type": "tool_call_delta", "index", "name", "arg_delta"}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ToolCallDeltaEvent {
    /// The slot the call belongs to.
    pub index: u32,
    /// The tool name.
    pub name: String,
    /// The argument fragment.
    pub arg_delta: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The model the provider actually served.
///
/// Wire shape: `{"type": "model_actual", "requested_model", "model", …}`.
///
/// The four endpoint keys are always present — the agent assigns them
/// unconditionally — so they serialise as `null` when the endpoint is
/// unknown rather than being omitted.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ModelActualEvent {
    /// The model the caller asked for.
    pub requested_model: String,
    /// The model the provider served.
    pub model: String,
    /// The endpoint the caller asked for.
    pub requested_endpoint_id: Option<String>,
    /// The label of the endpoint the caller asked for.
    pub requested_endpoint_label: Option<String>,
    /// The endpoint that answered.
    pub endpoint_id: Option<String>,
    /// The label of the endpoint that answered.
    pub endpoint_label: Option<String>,
    /// The agent round this event belongs to. Only the agent sets it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A terminal error.
///
/// Wire shape: `event: error\ndata: {…}`.
///
/// The Python emits several error shapes — a transport failure
/// (`{"error", "status"}`), an HTTP failure with a body
/// (`{"status", "text", "raw"}`) and the degenerate-stream guard
/// (`{"status", "text", "error", "fallback_eligible"}`) — and they differ in
/// key order, so the payload is an ordered object built by the constructors
/// below rather than a struct with a fixed field order.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ErrorEvent {
    /// The error payload, in the Python's key order.
    pub fields: JsonObject,
}

impl Serialize for ErrorEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

impl ErrorEvent {
    /// The transport-failure shape: `{"error": …, "status": …}`.
    #[must_use]
    pub fn transport(error: impl Into<String>, status: i64) -> Self {
        let mut fields = JsonObject::new();
        fields.insert("error", error.into());
        fields.insert("status", status);
        Self { fields }
    }

    /// The transport-failure shape that must not trigger a fallback:
    /// `{"error": …, "status": …, "fallback_eligible": false}`.
    #[must_use]
    pub fn transport_no_fallback(error: impl Into<String>, status: i64) -> Self {
        let mut event = Self::transport(error, status);
        event.fields.insert("fallback_eligible", false);
        event
    }

    /// The HTTP-failure shape: `{"status": …, "text": …}`.
    #[must_use]
    pub fn status_text(status: i64, text: impl Into<String>) -> Self {
        let mut fields = JsonObject::new();
        fields.insert("status", status);
        fields.insert("text", text.into());
        Self { fields }
    }

    /// The HTTP-failure shape with the raw body:
    /// `{"status": …, "text": …, "raw": …}`.
    #[must_use]
    pub fn status_text_raw(status: i64, text: impl Into<String>, raw: impl Into<String>) -> Self {
        let mut fields = JsonObject::new();
        fields.insert("status", status);
        fields.insert("text", text.into());
        fields.insert("raw", raw.into());
        Self { fields }
    }

    /// The degenerate-stream-guard shape:
    /// `{"status": …, "text": …, "error": …, "fallback_eligible": false}`.
    #[must_use]
    pub fn guard(status: i64, text: impl Into<String>) -> Self {
        let message = text.into();
        let mut fields = JsonObject::new();
        fields.insert("status", status);
        fields.insert("text", message.clone());
        fields.insert("error", message);
        fields.insert("fallback_eligible", false);
        Self { fields }
    }
}

/// A keep-alive comment.
///
/// Wire shape: `: heartbeat\n\n` — an SSE comment, not an event. The Python
/// emits `": heartbeat {n}\n\n"` while a research job runs and
/// `": image generation still running\n\n"` while an image renders.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct CommentEvent {
    /// The comment text.
    pub text: String,
}

/// The agent's preparation timings.
///
/// Wire shape: `{"type": "agent_prep", "data": {"<phase>": <seconds>, …}}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct AgentPrepEvent {
    /// The per-phase timings, in the Python's insertion order.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent started or finished a round.
///
/// Wire shape: `{"type": "agent_step", "round": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct AgentStepEvent {
    /// The round number.
    pub round: u32,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent stopped because the provider failed.
///
/// Wire shape: `{"type": "agent_terminal", "data": {…}}`.
///
/// The payload is the metrics bag plus a `failure` object, and its key order
/// is set by the producer, so it stays an ordered object.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct AgentTerminalEvent {
    /// The terminal metadata.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A tool is about to run.
///
/// Wire shape: `{"type": "tool_start", "tool", "command", …}`.
///
/// `full_command` and `round` are absent for the image-generation path
/// (`chat_routes.py:1876`), which only reports the tool and the command.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ToolStartEvent {
    /// The tool name.
    pub tool: String,
    /// The short command shown in the tool bubble.
    pub command: String,
    /// The full command, when the producer reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_command: Option<String>,
    /// The agent round, when the producer reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    /// `true` when the tool runs under a pre-granted exact approval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A long-running tool reported progress.
///
/// Wire shape: `{"type": "tool_progress", "tool", "round", …}`.
///
/// The trailing keys are whatever the tool's progress callback produced
/// (`elapsed_s`/`tail` for a subprocess, `message`/`elapsed`/`tick`/`step`/
/// `total`/`percent` for an image render), so they stay in an ordered object.
/// The teacher marker is the last key of that object.
///
/// `round` is absent on the image-generation path
/// (`chat_routes.py:1909`), which reports progress outside the agent loop.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ToolProgressEvent {
    /// The tool name.
    pub tool: String,
    /// The agent round, when the producer reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    /// `true` when the tool runs under a pre-granted exact approval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
    /// The tool-specific progress keys, in the Python's insertion order.
    #[serde(flatten)]
    pub progress: JsonObject,
}

/// A tool finished.
///
/// Wire shape: `{"type": "tool_output", "tool", "command", "output",
/// "exit_code", …}`.
///
/// Four producers emit this event with different key sets and different key
/// orders (the agent loop's normal path, its approved path, the image route
/// and the teacher escalation), so the payload stays an ordered object. The
/// teacher marker is the last key of that object.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ToolOutputEvent {
    /// The tool output payload, in the producer's key order.
    pub fields: JsonObject,
}

impl Serialize for ToolOutputEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

/// Sources the agent searched on the web.
///
/// Wire shape: `{"type": "web_sources", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct WebSourcesEvent {
    /// The sources.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent asked the user a question.
///
/// Wire shape: `{"type": "ask_user", "data": { … }}`.
///
/// The payload is either an exact-approval card or a question posed by the
/// `ask_user` tool; both are built by their producers, so the payload stays
/// an ordered object.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct AskUserEvent {
    /// The question or approval card.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent revised its plan.
///
/// Wire shape: `{"type": "plan_update", "data": { … }}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct PlanUpdateEvent {
    /// The plan.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The editor should open a streamed document.
///
/// Wire shape: `{"type": "doc_stream_open", "title", "language"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct DocStreamOpenEvent {
    /// The document title.
    pub title: String,
    /// The document language.
    pub language: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A chunk of a streamed document.
///
/// Wire shape: `{"type": "doc_stream_delta", "content"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct DocStreamDeltaEvent {
    /// The document text.
    pub content: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A document was created or changed.
///
/// Wire shape: `{"type": "doc_update", …}`.
///
/// The agent loop emits this twice with different key orders, and the chat
/// route forwards the editor's own payload, so the payload stays an ordered
/// object. The teacher marker is the last key of that object.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DocUpdateEvent {
    /// The document payload, in the producer's key order.
    pub fields: JsonObject,
}

impl Serialize for DocUpdateEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

/// The agent proposed edits for a document.
///
/// Wire shape: `{"type": "doc_suggestions", "doc_id", "suggestions"}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct DocSuggestionsEvent {
    /// The document the suggestions belong to.
    pub doc_id: String,
    /// The proposed edits.
    pub suggestions: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent asked the UI to change state.
///
/// Wire shape: `{"type": "ui_control", "data": { … }}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct UiControlEvent {
    /// The UI instruction — the tool result the producer forwarded.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The conversation was compacted.
///
/// Wire shape: `{"type": "compacted", "context_length": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct CompactedEvent {
    /// The context window, in tokens.
    pub context_length: u32,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The conversation was trimmed to fit the context window.
///
/// Wire shape: `{"type": "context_trimmed", "data": { … }}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ContextTrimmedEvent {
    /// The trimming report.
    pub data: ContextTrimmedData,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The `data` object of a [`ContextTrimmedEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ContextTrimmedData {
    /// The context window, in tokens.
    pub context_length: u32,
    /// The message count before the trim.
    pub messages_before: u32,
    /// The message count after the trim.
    pub messages_after: u32,
    /// The token count before the trim.
    pub tokens_before: u32,
    /// The token count after the trim.
    pub tokens_after: u32,
}

/// The final metrics of a turn.
///
/// Wire shape: `{"type": "metrics", "data": { … }}`.
///
/// The metrics bag is assembled by three different code paths
/// (`agent_loop.py:_compute_final_metrics`, the chat route and the teacher
/// escalation) that add different keys in different orders, so it stays an
/// ordered object.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct MetricsEvent {
    /// The metrics.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent ran out of tool budget.
///
/// Wire shape: `{"type": "budget_exceeded", "limit", "used"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct BudgetExceededEvent {
    /// The configured limit.
    pub limit: u32,
    /// The number of calls already made.
    pub used: u32,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent ran out of rounds.
///
/// Wire shape: `{"type": "rounds_exhausted", "rounds": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct RoundsExhaustedEvent {
    /// The round cap.
    pub rounds: u32,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The loop breaker stopped a stalled agent.
///
/// Wire shape: `{"type": "loop_breaker_triggered", "reason", "message",
/// "round", "detail"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct LoopBreakerTriggeredEvent {
    /// The machine-readable reason.
    pub reason: String,
    /// The message shown to the user.
    pub message: String,
    /// The round the breaker tripped on.
    pub round: u32,
    /// The human-readable detail.
    pub detail: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The agent kept announcing an action without performing it.
///
/// Wire shape: `{"type": "intent_nudge_exhausted", "reason", "message",
/// "round", "nudges", "matched"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct IntentNudgeExhaustedEvent {
    /// The machine-readable reason.
    pub reason: String,
    /// The message shown to the user.
    pub message: String,
    /// The round the supervisor gave up on.
    pub round: u32,
    /// The number of nudges sent.
    pub nudges: u32,
    /// The phrase that kept matching.
    pub matched: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A generated image.
///
/// Wire shape: `{"type": "generated_image", "url", …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct GeneratedImageEvent {
    /// The image URL.
    pub url: String,
    /// The image URL, when the producer reports it separately.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_url: Option<String>,
    /// The stored image id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_id: Option<String>,
    /// The prompt the image was generated from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_prompt: Option<String>,
    /// The model that generated the image.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_model: Option<String>,
    /// The requested size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_size: Option<String>,
    /// The requested quality.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_quality: Option<String>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// Another endpoint answered after the selected one failed.
///
/// Wire shape: `{"type": "fallback", "selected_model", "answered_by", …}`.
///
/// The endpoint keys are always present — the Python assigns them
/// unconditionally — so they serialise as `null` when unknown.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct FallbackEvent {
    /// The model the caller selected.
    pub selected_model: String,
    /// The model that actually answered.
    pub answered_by: String,
    /// The endpoint the caller selected.
    pub selected_endpoint_id: Option<String>,
    /// The label of the endpoint the caller selected.
    pub selected_endpoint_label: Option<String>,
    /// Whether the selected endpoint is cost-tracked.
    pub selected_endpoint_cost_tracked: Option<bool>,
    /// The endpoint that answered.
    pub answered_by_endpoint_id: Option<String>,
    /// The label of the endpoint that answered.
    pub answered_by_endpoint_label: Option<String>,
    /// Whether the answering endpoint is cost-tracked.
    pub answered_by_endpoint_cost_tracked: Option<bool>,
    /// The candidate index that answered.
    pub candidate_index: u32,
    /// Why the selected endpoint failed.
    pub reason: String,
    /// The candidates that failed before this one.
    pub failures: Vec<FallbackFailure>,
    /// `true` when the run pinned itself to the answering candidate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_for_run: Option<bool>,
    /// The agent round, when the producer reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// One failed fallback candidate.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct FallbackFailure {
    /// The candidate index.
    pub candidate_index: u32,
    /// The model that failed.
    pub model: String,
    /// The HTTP status it failed with.
    pub status: u32,
}

/// The client sent a workspace the server refused to bind.
///
/// Wire shape: `{"type": "workspace_rejected", "data": {"path": …}}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct WorkspaceRejectedEvent {
    /// The refusal report.
    pub data: WorkspaceRejectedData,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The `data` object of a [`WorkspaceRejectedEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct WorkspaceRejectedData {
    /// The refused path.
    pub path: String,
}

/// The attachments that came with the request.
///
/// Wire shape: `{"type": "attachments", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct AttachmentsEvent {
    /// The attachment metadata.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The retrieval sources injected into the context.
///
/// Wire shape: `{"type": "rag_sources", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct RagSourcesEvent {
    /// The sources.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The memories injected into the context.
///
/// Wire shape: `{"type": "memories_used", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct MemoriesUsedEvent {
    /// The memories.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The model that is answering.
///
/// Wire shape: `{"type": "model_info", "model", "endpoint_id",
/// "endpoint_label", …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ModelInfoEvent {
    /// The model name.
    pub model: String,
    /// The endpoint id.
    pub endpoint_id: Option<String>,
    /// The endpoint label.
    pub endpoint_label: Option<String>,
    /// A suffix shown next to the model name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suffix: Option<String>,
    /// The persona's character name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub character_name: Option<String>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A deep-research job reported progress.
///
/// Wire shape: `{"type": "research_progress", "data": { … }}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ResearchProgressEvent {
    /// The progress.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The sources a deep-research job found.
///
/// Wire shape: `{"type": "research_sources", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ResearchSourcesEvent {
    /// The sources.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The findings a deep-research job produced.
///
/// Wire shape: `{"type": "research_findings", "data": [ … ]}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ResearchFindingsEvent {
    /// The findings.
    pub data: Vec<JsonValue>,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A deep-research job finished.
///
/// Wire shape: `{"type": "research_done", "data": {"session_id": …}}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ResearchDoneEvent {
    /// The completion report.
    pub data: ResearchDoneData,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The `data` object of a [`ResearchDoneEvent`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ResearchDoneData {
    /// The research session id.
    pub session_id: String,
}

/// The assistant message was persisted.
///
/// Wire shape: `{"type": "message_saved", "id": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct MessageSavedEvent {
    /// The persisted message id.
    pub id: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The chat route stopped because the provider failed.
///
/// Wire shape: `{"type": "chat_terminal", "data": { … }}`.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct ChatTerminalEvent {
    /// The terminal metadata.
    pub data: JsonObject,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// A pending exact approval was resolved.
///
/// Wire shape: `{"type": "tool_approval_resolved", "decision": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct ToolApprovalResolvedEvent {
    /// The decision the user made.
    pub decision: String,
    /// `true` when the event came from the teacher-escalation segment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teacher: Option<bool>,
}

/// The teacher model took over from the student model.
///
/// Wire shape: `{"type": "teacher_takeover", "teacher_model",
/// "student_failure"}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct TeacherTakeoverEvent {
    /// The teacher model.
    pub teacher_model: String,
    /// Why the student run failed.
    pub student_failure: String,
}

/// The teacher escalation could not run.
///
/// Wire shape: `{"type": "escalation_failed", "reason": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct EscalationFailedEvent {
    /// Why the escalation failed.
    pub reason: String,
}

/// The teacher could not distil a skill.
///
/// Wire shape: `{"type": "skill_save_failed", "reason": …}`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct SkillSaveFailedEvent {
    /// Why the skill was not saved.
    pub reason: String,
}

// ─────────────────────────────────────────────────────────────────────────────
// The event enum
// ─────────────────────────────────────────────────────────────────────────────

/// One SSE event.
///
/// The variants are the complete event vocabulary; `#[non_exhaustive]` keeps a
/// newly ported event from being a breaking change for the crates that match
/// on this enum.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StreamEvent {
    /// A streamed text fragment.
    Delta(DeltaEvent),
    /// Token accounting reported by the provider.
    Usage(UsageEvent),
    /// A complete set of native tool calls.
    ToolCalls(ToolCallsEvent),
    /// A streamed tool-call argument fragment.
    ToolCallDelta(ToolCallDeltaEvent),
    /// The model the provider actually served.
    ModelActual(ModelActualEvent),
    /// A terminal error.
    Error(ErrorEvent),
    /// The end-of-stream sentinel.
    Done,
    /// A keep-alive comment.
    Comment(CommentEvent),
    /// The agent's preparation timings.
    AgentPrep(AgentPrepEvent),
    /// The agent started or finished a round.
    AgentStep(AgentStepEvent),
    /// The agent stopped because the provider failed.
    AgentTerminal(AgentTerminalEvent),
    /// A tool is about to run.
    ToolStart(ToolStartEvent),
    /// A long-running tool reported progress.
    ToolProgress(ToolProgressEvent),
    /// A tool finished.
    ToolOutput(ToolOutputEvent),
    /// Sources the agent searched on the web.
    WebSources(WebSourcesEvent),
    /// The agent asked the user a question.
    AskUser(AskUserEvent),
    /// The agent revised its plan.
    PlanUpdate(PlanUpdateEvent),
    /// The editor should open a streamed document.
    DocStreamOpen(DocStreamOpenEvent),
    /// A chunk of a streamed document.
    DocStreamDelta(DocStreamDeltaEvent),
    /// A document was created or changed.
    DocUpdate(DocUpdateEvent),
    /// The agent proposed edits for a document.
    DocSuggestions(DocSuggestionsEvent),
    /// The agent asked the UI to change state.
    UiControl(UiControlEvent),
    /// The conversation was compacted.
    Compacted(CompactedEvent),
    /// The conversation was trimmed to fit the context window.
    ContextTrimmed(ContextTrimmedEvent),
    /// The final metrics of a turn.
    Metrics(MetricsEvent),
    /// The agent ran out of tool budget.
    BudgetExceeded(BudgetExceededEvent),
    /// The agent ran out of rounds.
    RoundsExhausted(RoundsExhaustedEvent),
    /// The loop breaker stopped a stalled agent.
    LoopBreakerTriggered(LoopBreakerTriggeredEvent),
    /// The agent kept announcing an action without performing it.
    IntentNudgeExhausted(IntentNudgeExhaustedEvent),
    /// A generated image.
    GeneratedImage(GeneratedImageEvent),
    /// Another endpoint answered after the selected one failed.
    Fallback(FallbackEvent),
    /// The client sent a workspace the server refused to bind.
    WorkspaceRejected(WorkspaceRejectedEvent),
    /// The attachments that came with the request.
    Attachments(AttachmentsEvent),
    /// The retrieval sources injected into the context.
    RagSources(RagSourcesEvent),
    /// The memories injected into the context.
    MemoriesUsed(MemoriesUsedEvent),
    /// The model that is answering.
    ModelInfo(ModelInfoEvent),
    /// A deep-research job reported progress.
    ResearchProgress(ResearchProgressEvent),
    /// The sources a deep-research job found.
    ResearchSources(ResearchSourcesEvent),
    /// The findings a deep-research job produced.
    ResearchFindings(ResearchFindingsEvent),
    /// A deep-research job finished.
    ResearchDone(ResearchDoneEvent),
    /// The assistant message was persisted.
    MessageSaved(MessageSavedEvent),
    /// The chat route stopped because the provider failed.
    ChatTerminal(ChatTerminalEvent),
    /// A pending exact approval was resolved.
    ToolApprovalResolved(ToolApprovalResolvedEvent),
    /// The teacher model took over from the student model.
    TeacherTakeover(TeacherTakeoverEvent),
    /// The teacher escalation could not run.
    EscalationFailed(EscalationFailedEvent),
    /// The teacher could not distil a skill.
    SkillSaveFailed(SkillSaveFailedEvent),
}

impl StreamEvent {
    /// The event's `type` discriminator, or `None` for the events that carry
    /// no discriminator (`delta`, `event: error`, `[DONE]` and comments).
    #[must_use]
    pub fn event_type(&self) -> Option<&'static str> {
        match self {
            Self::Delta(_) | Self::Error(_) | Self::Done | Self::Comment(_) => None,
            Self::Usage(_) => Some("usage"),
            Self::ToolCalls(_) => Some("tool_calls"),
            Self::ToolCallDelta(_) => Some("tool_call_delta"),
            Self::ModelActual(_) => Some("model_actual"),
            Self::AgentPrep(_) => Some("agent_prep"),
            Self::AgentStep(_) => Some("agent_step"),
            Self::AgentTerminal(_) => Some("agent_terminal"),
            Self::ToolStart(_) => Some("tool_start"),
            Self::ToolProgress(_) => Some("tool_progress"),
            Self::ToolOutput(_) => Some("tool_output"),
            Self::WebSources(_) => Some("web_sources"),
            Self::AskUser(_) => Some("ask_user"),
            Self::PlanUpdate(_) => Some("plan_update"),
            Self::DocStreamOpen(_) => Some("doc_stream_open"),
            Self::DocStreamDelta(_) => Some("doc_stream_delta"),
            Self::DocUpdate(_) => Some("doc_update"),
            Self::DocSuggestions(_) => Some("doc_suggestions"),
            Self::UiControl(_) => Some("ui_control"),
            Self::Compacted(_) => Some("compacted"),
            Self::ContextTrimmed(_) => Some("context_trimmed"),
            Self::Metrics(_) => Some("metrics"),
            Self::BudgetExceeded(_) => Some("budget_exceeded"),
            Self::RoundsExhausted(_) => Some("rounds_exhausted"),
            Self::LoopBreakerTriggered(_) => Some("loop_breaker_triggered"),
            Self::IntentNudgeExhausted(_) => Some("intent_nudge_exhausted"),
            Self::GeneratedImage(_) => Some("generated_image"),
            Self::Fallback(_) => Some("fallback"),
            Self::WorkspaceRejected(_) => Some("workspace_rejected"),
            Self::Attachments(_) => Some("attachments"),
            Self::RagSources(_) => Some("rag_sources"),
            Self::MemoriesUsed(_) => Some("memories_used"),
            Self::ModelInfo(_) => Some("model_info"),
            Self::ResearchProgress(_) => Some("research_progress"),
            Self::ResearchSources(_) => Some("research_sources"),
            Self::ResearchFindings(_) => Some("research_findings"),
            Self::ResearchDone(_) => Some("research_done"),
            Self::MessageSaved(_) => Some("message_saved"),
            Self::ChatTerminal(_) => Some("chat_terminal"),
            Self::ToolApprovalResolved(_) => Some("tool_approval_resolved"),
            Self::TeacherTakeover(_) => Some("teacher_takeover"),
            Self::EscalationFailed(_) => Some("escalation_failed"),
            Self::SkillSaveFailed(_) => Some("skill_save_failed"),
        }
    }

    /// The event's JSON payload, rendered exactly as Python's `json.dumps`
    /// would render it.
    ///
    /// The `[DONE]` sentinel is not JSON; it renders as the literal `[DONE]`
    /// that follows `data: ` on the wire. A comment renders as its text.
    #[must_use]
    pub fn to_json(&self) -> String {
        match self {
            Self::Done => "[DONE]".to_owned(),
            Self::Comment(comment) => comment.text.clone(),
            other => to_python_json(other),
        }
    }

    /// The complete SSE frame for this event.
    ///
    /// * `data: {json}\n\n` for every event that carries a payload,
    /// * `event: error\ndata: {json}\n\n` for a terminal error,
    /// * `data: [DONE]\n\n` for the end-of-stream sentinel,
    /// * `:{comment}\n\n` for a keep-alive comment.
    #[must_use]
    pub fn to_sse(&self) -> String {
        match self {
            Self::Comment(comment) => format!(": {}\n\n", comment.text),
            Self::Error(error) => format!("event: error\ndata: {}\n\n", to_python_json(error)),
            Self::Done => "data: [DONE]\n\n".to_owned(),
            other => format!("data: {}\n\n", to_python_json(other)),
        }
    }
}

/// Serialises `{"type": <tag>, …payload}` — the shape of every event that
/// carries a `type` discriminator.
fn typed<S, T>(serializer: S, tag: &str, payload: &T) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    T: Serialize + ?Sized,
{
    Typed { tag, payload }.serialize(serializer)
}

/// The `type` discriminator plus a flattened payload.
#[derive(Serialize)]
struct Typed<'a, T: ?Sized> {
    #[serde(rename = "type")]
    tag: &'a str,
    #[serde(flatten)]
    payload: &'a T,
}

impl Serialize for StreamEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Delta(event) => event.serialize(serializer),
            Self::Error(event) => event.serialize(serializer),
            Self::Done | Self::Comment(_) => Err(serde::ser::Error::custom(
                "the [DONE] sentinel and SSE comments have no JSON representation",
            )),
            other => other.serialize_tagged(serializer),
        }
    }
}

impl StreamEvent {
    /// Serialises the events that carry a `type` discriminator.
    fn serialize_tagged<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Usage(event) => typed(serializer, "usage", event),
            Self::ToolCalls(event) => typed(serializer, "tool_calls", event),
            Self::ToolCallDelta(event) => typed(serializer, "tool_call_delta", event),
            Self::ModelActual(event) => typed(serializer, "model_actual", event),
            Self::AgentPrep(event) => typed(serializer, "agent_prep", event),
            Self::AgentStep(event) => typed(serializer, "agent_step", event),
            Self::AgentTerminal(event) => typed(serializer, "agent_terminal", event),
            Self::ToolStart(event) => typed(serializer, "tool_start", event),
            Self::ToolProgress(event) => typed(serializer, "tool_progress", event),
            Self::ToolOutput(event) => typed(serializer, "tool_output", event),
            Self::WebSources(event) => typed(serializer, "web_sources", event),
            Self::AskUser(event) => typed(serializer, "ask_user", event),
            Self::PlanUpdate(event) => typed(serializer, "plan_update", event),
            Self::DocStreamOpen(event) => typed(serializer, "doc_stream_open", event),
            Self::DocStreamDelta(event) => typed(serializer, "doc_stream_delta", event),
            Self::DocUpdate(event) => typed(serializer, "doc_update", event),
            Self::DocSuggestions(event) => typed(serializer, "doc_suggestions", event),
            Self::UiControl(event) => typed(serializer, "ui_control", event),
            Self::Compacted(event) => typed(serializer, "compacted", event),
            Self::ContextTrimmed(event) => typed(serializer, "context_trimmed", event),
            Self::Metrics(event) => typed(serializer, "metrics", event),
            Self::BudgetExceeded(event) => typed(serializer, "budget_exceeded", event),
            Self::RoundsExhausted(event) => typed(serializer, "rounds_exhausted", event),
            Self::LoopBreakerTriggered(event) => typed(serializer, "loop_breaker_triggered", event),
            Self::IntentNudgeExhausted(event) => typed(serializer, "intent_nudge_exhausted", event),
            Self::GeneratedImage(event) => typed(serializer, "generated_image", event),
            Self::Fallback(event) => typed(serializer, "fallback", event),
            Self::WorkspaceRejected(event) => typed(serializer, "workspace_rejected", event),
            Self::Attachments(event) => typed(serializer, "attachments", event),
            Self::RagSources(event) => typed(serializer, "rag_sources", event),
            Self::MemoriesUsed(event) => typed(serializer, "memories_used", event),
            Self::ModelInfo(event) => typed(serializer, "model_info", event),
            Self::ResearchProgress(event) => typed(serializer, "research_progress", event),
            Self::ResearchSources(event) => typed(serializer, "research_sources", event),
            Self::ResearchFindings(event) => typed(serializer, "research_findings", event),
            Self::ResearchDone(event) => typed(serializer, "research_done", event),
            Self::MessageSaved(event) => typed(serializer, "message_saved", event),
            Self::ChatTerminal(event) => typed(serializer, "chat_terminal", event),
            Self::ToolApprovalResolved(event) => typed(serializer, "tool_approval_resolved", event),
            Self::TeacherTakeover(event) => typed(serializer, "teacher_takeover", event),
            Self::EscalationFailed(event) => typed(serializer, "escalation_failed", event),
            Self::SkillSaveFailed(event) => typed(serializer, "skill_save_failed", event),
            Self::Delta(_) | Self::Error(_) | Self::Done | Self::Comment(_) => Err(
                serde::ser::Error::custom("this event has no `type` discriminator"),
            ),
        }
    }
}
