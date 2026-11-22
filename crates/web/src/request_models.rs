//! Typed inbound request models ported from `src/request_models.py`.
//!
//! Pydantic applies field constraints *before* `@field_validator(..., mode="after")`,
//! so the observable contract has a few non-obvious corners that are pinned here:
//!
//! * `ChatRequest.message` is length-checked as received, then trimmed — a
//!   whitespace-only message of 1..=50000 characters is therefore **accepted**
//!   and normalised to `""` (an actually empty message is rejected).
//! * an invalid `time_filter` is normalised to `None`, not rejected, whereas an
//!   invalid `MemoryUpdateRequest.category` (a `pattern` constraint) *is*
//!   rejected; `MemoryAddRequest.category` instead normalises to `"fact"`.
//! * extra keys are ignored (pydantic's default `extra="ignore"`), so this module
//!   deliberately does **not** use `#[serde(deny_unknown_fields)]`.
//! * `bool`, `int` and `float` fields follow pydantic's lax coercion: `1`/`"yes"`
//!   are booleans, `"5"` is an integer, `"0.5"` is a float. Strings are never
//!   coerced to other string-like fields.
//!
//! Only the accept/reject decision and the normalized value are part of the
//! contract; pydantic's error *text* is not reproduced.

use {
    serde::{Deserialize, Deserializer, Serialize},
    serde_json::{Map, Value},
};

/// The field pydantic would have blamed for a rejected request.
///
/// Callers map this to a `400` in the web crate; the message is intentionally
/// field-scoped so it never echoes the submitted value (which may be secret).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid request field: {field}")]
pub struct RequestValidationError {
    field: &'static str,
}

impl RequestValidationError {
    /// The name of the field that failed validation.
    ///
    /// `"unknown"` means pydantic reported a model-level error (for example a
    /// non-object body), which has no field in its error location.
    #[must_use]
    pub const fn field(&self) -> &'static str {
        self.field
    }
}

const fn invalid(field: &'static str) -> RequestValidationError {
    RequestValidationError { field }
}

type Fields = Map<String, Value>;

/// Pydantic reports a model-level error with an empty location for a non-object
/// body; the oracle records that as the field `"unknown"`.
fn fields(value: &Value) -> Result<&Fields, RequestValidationError> {
    value.as_object().ok_or_else(|| invalid("unknown"))
}

/// A required string field: missing, null and non-strings are all rejected.
fn required_string<'a>(
    fields: &'a Fields,
    field: &'static str,
) -> Result<&'a str, RequestValidationError> {
    let value = fields.get(field).ok_or_else(|| invalid(field))?;
    value.as_str().ok_or_else(|| invalid(field))
}

/// A required string with a `min_length`/`max_length` constraint.
///
/// Length is counted in Unicode scalar values, matching Python's `len(str)`,
/// not in UTF-8 bytes. The validator runs afterwards, so callers trim the
/// returned slice themselves when the model has a `clean_*` validator.
fn bounded_string<'a>(
    fields: &'a Fields,
    field: &'static str,
    min: usize,
    max: usize,
) -> Result<&'a str, RequestValidationError> {
    let value = required_string(fields, field)?;
    let length = value.chars().count();
    if !(min..=max).contains(&length) {
        return Err(invalid(field));
    }
    Ok(value)
}

/// A required-but-defaulted `str` field: a missing key yields the default, but
/// an explicit `null` is rejected (the field is not `Optional`).
fn defaulted_string<'a>(
    fields: &'a Fields,
    field: &'static str,
    default: &'static str,
) -> Result<&'a str, RequestValidationError> {
    match fields.get(field) {
        None => Ok(default),
        Some(Value::String(value)) => Ok(value),
        Some(_) => Err(invalid(field)),
    }
}

/// An `Optional[str]` field whose default is a non-null string: an explicit
/// `null` yields `None`, a missing key yields the default.
fn optional_string_default<'a>(
    fields: &'a Fields,
    field: &'static str,
    default: &'static str,
) -> Result<Option<&'a str>, RequestValidationError> {
    match fields.get(field) {
        None => Ok(Some(default)),
        Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(field)),
    }
}

/// An `Optional[str]` field whose default is `None`.
fn optional_string<'a>(
    fields: &'a Fields,
    field: &'static str,
) -> Result<Option<&'a str>, RequestValidationError> {
    match fields.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(_) => Err(invalid(field)),
    }
}

/// Pydantic's lax boolean coercion. String matching is case-insensitive but
/// does **not** strip whitespace: `" true "` is rejected, `"TRUE"` is not.
fn parse_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(boolean) => Some(*boolean),
        Value::Number(number) => match number.as_f64() {
            Some(0.0) => Some(false),
            Some(1.0) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "0" | "f" | "false" | "n" | "no" | "off" => Some(false),
            "1" | "t" | "true" | "y" | "yes" | "on" => Some(true),
            _ => None,
        },
        _ => None,
    }
}

/// An `Optional[bool]` field: explicit `null` yields `None`.
fn optional_bool(
    fields: &Fields,
    field: &'static str,
    default: bool,
) -> Result<Option<bool>, RequestValidationError> {
    match fields.get(field) {
        None => Ok(Some(default)),
        Some(Value::Null) => Ok(None),
        Some(value) => parse_bool(value).map(Some).ok_or_else(|| invalid(field)),
    }
}

/// A non-optional `bool` field with a default; `null` is rejected.
fn defaulted_bool(
    fields: &Fields,
    field: &'static str,
    default: bool,
) -> Result<bool, RequestValidationError> {
    match fields.get(field) {
        None => Ok(default),
        Some(value) => parse_bool(value).ok_or_else(|| invalid(field)),
    }
}

/// A float that is exactly integral and representable as an `i64`.
fn integral(value: f64) -> Option<i64> {
    // 2^63 is exactly representable as f64 and is the first value out of range.
    const I64_RANGE: std::ops::Range<f64> =
        -9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0;
    if !value.is_finite() || value.fract() != 0.0 || !I64_RANGE.contains(&value) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "value was just checked to be finite, integral and within the exact f64 bounds of i64"
    )]
    Some(value as i64)
}

/// Pydantic's lax integer coercion: integers, integral floats, numeric strings
/// (with surrounding whitespace) and booleans.
fn parse_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(boolean) => Some(i64::from(*boolean)),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                return Some(integer);
            }
            if let Some(unsigned) = number.as_u64() {
                return i64::try_from(unsigned).ok();
            }
            integral(number.as_f64()?)
        }
        Value::String(text) => {
            let text = text.trim();
            if let Ok(integer) = text.parse::<i64>() {
                return Some(integer);
            }
            integral(text.parse::<f64>().ok()?)
        }
        _ => None,
    }
}

/// Pydantic's lax float coercion: numbers, numeric strings and booleans.
fn parse_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Bool(boolean) => Some(if *boolean { 1.0 } else { 0.0 }),
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// A non-optional numeric field with a default; `null` is rejected.
fn defaulted_number<T>(
    fields: &Fields,
    field: &'static str,
    default: T,
    parse: fn(&Value) -> Option<T>,
) -> Result<T, RequestValidationError> {
    match fields.get(field) {
        None => Ok(default),
        Some(value) => parse(value).ok_or_else(|| invalid(field)),
    }
}

/// Generate the `Deserialize` impl from the validating `TryFrom<&Value>` impl.
///
/// Going through `Value` keeps all seven models on one validation path and
/// means extra keys are ignored exactly as pydantic ignores them.
macro_rules! impl_deserialize {
    ($model:ty) => {
        impl<'de> Deserialize<'de> for $model {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = Value::deserialize(deserializer)?;
                Self::try_from(&value).map_err(serde::de::Error::custom)
            }
        }

        impl TryFrom<Value> for $model {
            type Error = RequestValidationError;

            fn try_from(value: Value) -> Result<Self, Self::Error> {
                Self::try_from(&value)
            }
        }
    };
}

/// The chat endpoint's request body (Python `ChatRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChatRequest {
    /// The chat message, length-checked as received and then trimmed.
    pub message: String,
    /// The session identifier.
    pub session: String,
    /// Attachment identifiers; `null` is preserved, a missing key means `[]`.
    pub attachments: Option<Vec<String>>,
    /// Whether web search is enabled; `null` is preserved.
    pub use_web: Option<bool>,
    /// Whether deep research is enabled; `null` is preserved.
    pub use_research: Option<bool>,
    /// One of `day`/`week`/`month`/`year`; any other string becomes `None`.
    pub time_filter: Option<String>,
    /// The selected preset identifier.
    pub preset_id: Option<String>,
    /// The selected model endpoint identifier.
    pub selected_endpoint_id: Option<String>,
}

impl TryFrom<&Value> for ChatRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let fields = fields(value)?;
        let raw = bounded_string(fields, "message", 1, 50_000)?;
        let message = raw.trim().to_owned();
        let session = required_string(fields, "session")?.to_owned();

        let attachments = match fields.get("attachments") {
            None => Some(Vec::new()),
            Some(Value::Null) => None,
            Some(Value::Array(items)) => Some(
                items
                    .iter()
                    .map(|item| {
                        item.as_str()
                            .map(str::to_owned)
                            .ok_or_else(|| invalid("attachments"))
                    })
                    .collect::<Result<Vec<_>, _>>()?,
            ),
            Some(_) => return Err(invalid("attachments")),
        };

        let time_filter = optional_string(fields, "time_filter")?
            .filter(|value| matches!(*value, "day" | "week" | "month" | "year"))
            .map(str::to_owned);

        Ok(Self {
            message,
            session,
            attachments,
            use_web: optional_bool(fields, "use_web", false)?,
            use_research: optional_bool(fields, "use_research", false)?,
            time_filter,
            preset_id: optional_string(fields, "preset_id")?.map(str::to_owned),
            selected_endpoint_id: optional_string(fields, "selected_endpoint_id")?
                .map(str::to_owned),
        })
    }
}

impl_deserialize!(ChatRequest);

/// The session-creation request body (Python `SessionCreateRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionCreateRequest {
    /// Session name, at most 200 characters; `null` is preserved.
    pub name: Option<String>,
    /// The LLM endpoint URL.
    pub endpoint_url: String,
    /// The model identifier; `null` is preserved.
    pub model: Option<String>,
    /// Whether retrieval-augmented generation is enabled; `null` is preserved.
    pub rag: Option<bool>,
}

impl TryFrom<&Value> for SessionCreateRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let fields = fields(value)?;
        let name = optional_string_default(fields, "name", "")?;
        if name.is_some_and(|name| name.chars().count() > 200) {
            return Err(invalid("name"));
        }
        Ok(Self {
            name: name.map(str::to_owned),
            endpoint_url: required_string(fields, "endpoint_url")?.to_owned(),
            model: optional_string_default(fields, "model", "")?.map(str::to_owned),
            rag: optional_bool(fields, "rag", false)?,
        })
    }
}

impl_deserialize!(SessionCreateRequest);

/// The memory-creation request body (Python `MemoryAddRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryAddRequest {
    /// Memory text, 1..=5000 characters and not trimmed.
    pub text: String,
    /// One of the seven memory categories; anything else becomes `"fact"`.
    pub category: String,
    /// Where the memory came from, defaulting to `"user"`.
    pub source: String,
    /// The associated session identifier.
    pub session_id: Option<String>,
}

impl TryFrom<&Value> for MemoryAddRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        const CATEGORIES: &[&str] = &[
            "fact",
            "contact",
            "task",
            "preference",
            "identity",
            "project",
            "goal",
        ];

        let fields = fields(value)?;
        let text = bounded_string(fields, "text", 1, 5_000)?.to_owned();
        let requested = defaulted_string(fields, "category", "fact")?;
        let category = if CATEGORIES.contains(&requested) {
            requested
        } else {
            "fact"
        }
        .to_owned();

        Ok(Self {
            text,
            category,
            source: defaulted_string(fields, "source", "user")?.to_owned(),
            session_id: optional_string(fields, "session_id")?.map(str::to_owned),
        })
    }
}

impl_deserialize!(MemoryAddRequest);

/// The memory-update request body (Python `MemoryUpdateRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct MemoryUpdateRequest {
    /// Replacement memory text, 1..=5000 characters and not trimmed.
    pub text: String,
    /// A valid memory category; an invalid one is rejected (unlike `MemoryAddRequest`).
    pub category: Option<String>,
}

impl TryFrom<&Value> for MemoryUpdateRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        const CATEGORIES: &[&str] = &[
            "fact",
            "contact",
            "task",
            "preference",
            "identity",
            "project",
            "goal",
        ];

        let fields = fields(value)?;
        let text = bounded_string(fields, "text", 1, 5_000)?.to_owned();
        let category = optional_string(fields, "category")?;
        if category.is_some_and(|category| !CATEGORIES.contains(&category)) {
            return Err(invalid("category"));
        }
        Ok(Self {
            text,
            category: category.map(str::to_owned),
        })
    }
}

impl_deserialize!(MemoryUpdateRequest);

/// The custom-preset update body (Python `PresetUpdateRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PresetUpdateRequest {
    /// Character display name, at most 50 characters.
    pub name: String,
    /// Whether the character is active.
    pub enabled: bool,
    /// Sampling temperature in `0.0..=2.0`.
    pub temperature: f64,
    /// Token cap in `0..=8192`; zero means no limit.
    pub max_tokens: i64,
    /// System prompt, at most 10000 characters.
    pub system_prompt: String,
    /// Text prepended to each outgoing message, at most 5000 characters.
    pub inject_prefix: String,
    /// Text appended to each outgoing message, at most 5000 characters.
    pub inject_suffix: String,
}

impl TryFrom<&Value> for PresetUpdateRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let fields = fields(value)?;
        let name = defaulted_string(fields, "name", "")?;
        if name.chars().count() > 50 {
            return Err(invalid("name"));
        }
        let system_prompt = defaulted_string(fields, "system_prompt", "")?;
        if system_prompt.chars().count() > 10_000 {
            return Err(invalid("system_prompt"));
        }
        let inject_prefix = defaulted_string(fields, "inject_prefix", "")?;
        if inject_prefix.chars().count() > 5_000 {
            return Err(invalid("inject_prefix"));
        }
        let inject_suffix = defaulted_string(fields, "inject_suffix", "")?;
        if inject_suffix.chars().count() > 5_000 {
            return Err(invalid("inject_suffix"));
        }

        let temperature = defaulted_number(fields, "temperature", 1.0, parse_f64)?;
        if !(0.0..=2.0).contains(&temperature) {
            return Err(invalid("temperature"));
        }
        let max_tokens = defaulted_number(fields, "max_tokens", 0, parse_i64)?;
        if !(0..=8192).contains(&max_tokens) {
            return Err(invalid("max_tokens"));
        }

        Ok(Self {
            name: name.to_owned(),
            enabled: defaulted_bool(fields, "enabled", true)?,
            temperature,
            max_tokens,
            system_prompt: system_prompt.to_owned(),
            inject_prefix: inject_prefix.to_owned(),
            inject_suffix: inject_suffix.to_owned(),
        })
    }
}

impl_deserialize!(PresetUpdateRequest);

/// The directory-operation request body (Python `DirectoryRequest`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DirectoryRequest {
    /// Directory path, 1..=500 characters and not trimmed.
    pub directory: String,
}

impl TryFrom<&Value> for DirectoryRequest {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let fields = fields(value)?;
        Ok(Self {
            directory: bounded_string(fields, "directory", 1, 500)?.to_owned(),
        })
    }
}

impl_deserialize!(DirectoryRequest);

/// The transport-level error body (Python `ErrorResponse`).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ErrorResponse {
    /// Machine-readable error code.
    pub error: String,
    /// Human-readable error message.
    pub message: String,
    /// Arbitrary additional details; `null` when absent.
    pub details: Option<Map<String, Value>>,
}

impl TryFrom<&Value> for ErrorResponse {
    type Error = RequestValidationError;

    fn try_from(value: &Value) -> Result<Self, Self::Error> {
        let fields = fields(value)?;
        let details = match fields.get("details") {
            None | Some(Value::Null) => None,
            Some(Value::Object(fields)) => Some(fields.clone()),
            Some(_) => return Err(invalid("details")),
        };
        Ok(Self {
            error: required_string(fields, "error")?.to_owned(),
            message: required_string(fields, "message")?.to_owned(),
            details,
        })
    }
}

impl_deserialize!(ErrorResponse);

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    fn rejected<T>(value: Value) -> &'static str
    where
        T: TryFrom<Value, Error = RequestValidationError> + std::fmt::Debug,
    {
        T::try_from(value).expect_err("expected rejection").field()
    }

    fn accepted<T>(value: Value) -> T
    where
        T: TryFrom<Value, Error = RequestValidationError>,
    {
        T::try_from(value).expect("expected acceptance")
    }

    fn normalized<T: TryFrom<Value, Error = RequestValidationError> + Serialize>(
        value: Value,
    ) -> Value {
        serde_json::to_value(accepted::<T>(value)).expect("serializable model")
    }

    #[test]
    fn chat_defaults_and_trims() {
        let value = normalized::<ChatRequest>(json!({"message": "  hello  ", "session": "s1"}));
        assert_eq!(
            value,
            json!({
                "message": "hello",
                "session": "s1",
                "attachments": [],
                "use_web": false,
                "use_research": false,
                "time_filter": null,
                "preset_id": null,
                "selected_endpoint_id": null,
            })
        );
        let full = normalized::<ChatRequest>(json!({
            "message": " all fields ", "session": "s1",
            "attachments": ["a1", "a2"], "use_web": true, "use_research": true,
            "time_filter": "week", "preset_id": "p1", "selected_endpoint_id": "e1",
        }));
        assert_eq!(full["message"], "all fields");
        assert_eq!(full["attachments"], json!(["a1", "a2"]));
        assert_eq!(full["time_filter"], "week");
    }

    #[test]
    fn chat_length_is_checked_before_trim() {
        // Whitespace-only survives min_length=1 and is trimmed to "".
        let whitespace = normalized::<ChatRequest>(json!({"message": "   ", "session": "s1"}));
        assert_eq!(whitespace["message"], "");
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "", "session": "s1"})),
            "message"
        );
        assert_eq!(
            accepted::<ChatRequest>(json!({"message": "a".repeat(50_000), "session": "s"}))
                .message
                .len(),
            50_000
        );
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "a".repeat(50_001), "session": "s"})),
            "message"
        );
        // 49 996 'a's wrapped in two spaces each is 50 000 raw characters: accepted.
        let at_limit = format!("  {}  ", "a".repeat(49_996));
        assert_eq!(
            accepted::<ChatRequest>(json!({"message": at_limit, "session": "s"})).message,
            "a".repeat(49_996)
        );
        // 50 000 'a's plus one space each side is 50 002 raw characters: rejected.
        let over_limit = format!(" {} ", "a".repeat(50_000));
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": over_limit, "session": "s"})),
            "message"
        );
        // Unicode length counts code points, not UTF-8 bytes.
        assert_eq!(
            accepted::<ChatRequest>(json!({"message": "😀", "session": "s"})).message,
            "😀"
        );
    }

    #[test]
    fn chat_normalizes_time_filter_and_coerces_types() {
        for valid in ["day", "week", "month", "year"] {
            let value = normalized::<ChatRequest>(json!({
                "message": "hi", "session": "s", "time_filter": valid,
            }));
            assert_eq!(value["time_filter"], valid);
        }
        for invalid in ["hour", "", " fact ", "goal\r"] {
            let value = normalized::<ChatRequest>(json!({
                "message": "hi", "session": "s", "time_filter": invalid,
            }));
            assert_eq!(value["time_filter"], Value::Null);
        }
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "hi", "session": "s", "time_filter": 123})),
            "time_filter"
        );
        for truthy in [
            json!(1),
            json!(1.0),
            json!("yes"),
            json!("TRUE"),
            json!("on"),
            json!("t"),
        ] {
            let value = normalized::<ChatRequest>(json!({
                "message": "hi", "session": "s", "use_web": truthy,
            }));
            assert_eq!(value["use_web"], true);
        }
        for falsy in [
            json!(0),
            json!(0.0),
            json!("no"),
            json!("false"),
            json!("off"),
            json!("n"),
        ] {
            let value = normalized::<ChatRequest>(json!({
                "message": "hi", "session": "s", "use_web": falsy,
            }));
            assert_eq!(value["use_web"], false);
        }
        for bad in [json!(2), json!(" true "), json!([]), json!({})] {
            assert_eq!(
                rejected::<ChatRequest>(json!({"message": "hi", "session": "s", "use_web": bad})),
                "use_web"
            );
        }
        let nullable = normalized::<ChatRequest>(json!({
            "message": "hi", "session": "s",
            "attachments": null, "use_web": null, "use_research": null,
        }));
        assert_eq!(nullable["attachments"], Value::Null);
        assert_eq!(nullable["use_web"], Value::Null);
        assert_eq!(nullable["use_research"], Value::Null);
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "hi", "session": "s", "attachments": [1]})),
            "attachments"
        );
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "hi", "session": "s", "attachments": "abc"})),
            "attachments"
        );
    }

    #[test]
    fn chat_rejects_missing_and_wrong_types_and_ignores_extras() {
        assert_eq!(rejected::<ChatRequest>(json!({"session": "s"})), "message");
        assert_eq!(rejected::<ChatRequest>(json!({"message": "hi"})), "session");
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": 123, "session": "s"})),
            "message"
        );
        assert_eq!(
            rejected::<ChatRequest>(json!({"message": "hi", "session": 123})),
            "session"
        );
        for body in [json!([]), json!(5), Value::Null, json!("text")] {
            assert_eq!(rejected::<ChatRequest>(body), "unknown");
        }
        let extra = normalized::<ChatRequest>(json!({
            "message": "hi", "session": "s", "extra": "ignored", "owner": "bob",
        }));
        assert_eq!(extra.as_object().expect("object").len(), 8);
    }

    #[test]
    fn session_create_defaults_and_bounds() {
        let minimal = normalized::<SessionCreateRequest>(json!({"endpoint_url": "http://x"}));
        assert_eq!(
            minimal,
            json!({"name": "", "endpoint_url": "http://x", "model": "", "rag": false})
        );
        let full = normalized::<SessionCreateRequest>(json!({
            "name": "My Session", "endpoint_url": "x", "model": "llama", "rag": 1,
        }));
        assert_eq!(full["rag"], true);
        assert_eq!(full["name"], "My Session");
        assert_eq!(
            accepted::<SessionCreateRequest>(json!({"name": "a".repeat(200), "endpoint_url": "x"}))
                .name
                .as_deref(),
            Some("a".repeat(200).as_str())
        );
        assert_eq!(
            rejected::<SessionCreateRequest>(json!({"name": "a".repeat(201), "endpoint_url": "x"})),
            "name"
        );
        let nulls = normalized::<SessionCreateRequest>(json!({
            "name": null, "model": null, "rag": null, "endpoint_url": "x",
        }));
        assert_eq!(nulls["name"], Value::Null);
        assert_eq!(nulls["model"], Value::Null);
        assert_eq!(nulls["rag"], Value::Null);
        assert_eq!(rejected::<SessionCreateRequest>(json!({})), "endpoint_url");
        assert_eq!(
            rejected::<SessionCreateRequest>(json!({"endpoint_url": 123})),
            "endpoint_url"
        );
    }

    #[test]
    fn memory_add_normalizes_category_but_not_text() {
        let minimal = normalized::<MemoryAddRequest>(json!({"text": "remember"}));
        assert_eq!(
            minimal,
            json!({"text": "remember", "category": "fact", "source": "user", "session_id": null})
        );
        for category in [
            "fact",
            "contact",
            "task",
            "preference",
            "identity",
            "project",
            "goal",
        ] {
            let value = normalized::<MemoryAddRequest>(json!({"text": "t", "category": category}));
            assert_eq!(value["category"], category);
        }
        for bad in ["bogus", ""] {
            let value = normalized::<MemoryAddRequest>(json!({"text": "t", "category": bad}));
            assert_eq!(value["category"], "fact");
        }
        assert_eq!(
            rejected::<MemoryAddRequest>(json!({"text": "t", "category": null})),
            "category"
        );
        // No trim validator here: whitespace is preserved.
        assert_eq!(
            accepted::<MemoryAddRequest>(json!({"text": "   "})).text,
            "   "
        );
        assert_eq!(rejected::<MemoryAddRequest>(json!({"text": ""})), "text");
        assert_eq!(
            accepted::<MemoryAddRequest>(json!({"text": "a".repeat(5_000)}))
                .text
                .len(),
            5_000
        );
        assert_eq!(
            rejected::<MemoryAddRequest>(json!({"text": "a".repeat(5_001)})),
            "text"
        );
        assert_eq!(
            rejected::<MemoryAddRequest>(json!({"text": "t", "source": null})),
            "source"
        );
    }

    #[test]
    fn memory_update_rejects_invalid_category() {
        let minimal = normalized::<MemoryUpdateRequest>(json!({"text": "updated"}));
        assert_eq!(minimal, json!({"text": "updated", "category": null}));
        for category in [
            "fact",
            "contact",
            "task",
            "preference",
            "identity",
            "project",
            "goal",
        ] {
            let value =
                normalized::<MemoryUpdateRequest>(json!({"text": "t", "category": category}));
            assert_eq!(value["category"], category);
        }
        for bad in ["bogus", "", "fact\n", "FACT", " fact", "goal\r"] {
            assert_eq!(
                rejected::<MemoryUpdateRequest>(json!({"text": "t", "category": bad})),
                "category"
            );
        }
        let null = normalized::<MemoryUpdateRequest>(json!({"text": "t", "category": null}));
        assert_eq!(null["category"], Value::Null);
        assert_eq!(rejected::<MemoryUpdateRequest>(json!({"text": ""})), "text");
        assert_eq!(
            rejected::<MemoryUpdateRequest>(json!({"text": "a".repeat(5_001)})),
            "text"
        );
    }

    #[test]
    fn preset_update_defaults_bounds_and_coercions() {
        let value = normalized::<PresetUpdateRequest>(json!({}));
        assert_eq!(
            value,
            json!({
                "name": "", "enabled": true, "temperature": 1.0, "max_tokens": 0,
                "system_prompt": "", "inject_prefix": "", "inject_suffix": "",
            })
        );
        assert_eq!(
            rejected::<PresetUpdateRequest>(json!({"temperature": -0.1})),
            "temperature"
        );
        assert_eq!(
            rejected::<PresetUpdateRequest>(json!({"temperature": 2.1})),
            "temperature"
        );
        assert_eq!(
            rejected::<PresetUpdateRequest>(json!({"temperature": "hot"})),
            "temperature"
        );
        for (input, expected) in [
            (json!(2), 2.0),
            (json!("0.5"), 0.5),
            (json!("1e-3"), 0.001),
            (json!(true), 1.0),
        ] {
            let value = normalized::<PresetUpdateRequest>(json!({"temperature": input}));
            assert_eq!(value["temperature"], expected);
        }
        assert_eq!(
            accepted::<PresetUpdateRequest>(json!({"temperature": 0.0, "max_tokens": 8192}))
                .max_tokens,
            8192
        );
        for bad in [json!(-1), json!(8193), json!(5.5), json!(u64::MAX)] {
            assert_eq!(
                rejected::<PresetUpdateRequest>(json!({"max_tokens": bad})),
                "max_tokens"
            );
        }
        for (input, expected) in [
            (json!(5.0), 5),
            (json!("5"), 5),
            (json!(" 5 "), 5),
            (json!("5.0"), 5),
            (json!("+5"), 5),
        ] {
            let value = normalized::<PresetUpdateRequest>(json!({"max_tokens": input}));
            assert_eq!(value["max_tokens"], expected);
        }
        for truthy in [json!(1), json!("true"), json!("True"), json!("yes")] {
            let value = normalized::<PresetUpdateRequest>(json!({"enabled": truthy}));
            assert_eq!(value["enabled"], true);
        }
        assert_eq!(
            rejected::<PresetUpdateRequest>(json!({"enabled": null})),
            "enabled"
        );
        let bounds = [
            ("name", 50),
            ("system_prompt", 10_000),
            ("inject_prefix", 5_000),
            ("inject_suffix", 5_000),
        ];
        for (field, limit) in bounds {
            let mut at = json!({});
            at[field] = json!("a".repeat(limit));
            assert_eq!(
                normalized::<PresetUpdateRequest>(at)[field],
                json!("a".repeat(limit))
            );
            let mut over = json!({});
            over[field] = json!("a".repeat(limit + 1));
            assert_eq!(rejected::<PresetUpdateRequest>(over), field);
        }
        assert_eq!(
            rejected::<PresetUpdateRequest>(json!({"name": 123})),
            "name"
        );
    }

    #[test]
    fn directory_and_error_response() {
        assert_eq!(
            normalized::<DirectoryRequest>(json!({"directory": "café/世界/😀"})),
            json!({"directory": "café/世界/😀"})
        );
        assert_eq!(
            accepted::<DirectoryRequest>(json!({"directory": " "})).directory,
            " "
        );
        assert_eq!(
            accepted::<DirectoryRequest>(json!({"directory": "a".repeat(500)}))
                .directory
                .len(),
            500
        );
        assert_eq!(
            rejected::<DirectoryRequest>(json!({"directory": "a".repeat(501)})),
            "directory"
        );
        assert_eq!(
            rejected::<DirectoryRequest>(json!({"directory": ""})),
            "directory"
        );
        assert_eq!(rejected::<DirectoryRequest>(json!({})), "directory");
        assert_eq!(
            rejected::<DirectoryRequest>(json!({"directory": 123})),
            "directory"
        );

        let minimal = normalized::<ErrorResponse>(json!({"error": "E", "message": "M"}));
        assert_eq!(
            minimal,
            json!({"error": "E", "message": "M", "details": null})
        );
        let details = normalized::<ErrorResponse>(json!({
            "error": "E", "message": "M", "details": {"code": 7, "tags": ["a"]},
        }));
        assert_eq!(details["details"], json!({"code": 7, "tags": ["a"]}));
        for bad in [json!([1, 2]), json!("text")] {
            assert_eq!(
                rejected::<ErrorResponse>(json!({"error": "E", "message": "M", "details": bad})),
                "details"
            );
        }
        assert_eq!(rejected::<ErrorResponse>(json!({"message": "M"})), "error");
        assert_eq!(rejected::<ErrorResponse>(json!({"error": "E"})), "message");
        assert_eq!(
            rejected::<ErrorResponse>(json!({"error": 123, "message": "M"})),
            "error"
        );
        let extra = normalized::<ErrorResponse>(json!({"error": "E", "message": "M", "extra": 1}));
        assert_eq!(extra.as_object().expect("object").len(), 3);
    }
}
