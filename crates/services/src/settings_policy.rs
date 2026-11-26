//! Pure settings, censor, health-budget and settings-registry decisions.
//!
//! Ports the decision halves of `src/settings.py`, `src/settings_scrub.py`,
//! `src/service_health.py` and `static/js/settings/registry.js`. This module
//! performs no IO, reads no clock, spawns nothing and makes no network calls:
//! callers pass in the bytes/values/elapsed times they observed and apply the
//! returned decisions. It is deliberately std-only — the services crate has no
//! runtime dependencies — so a minimal JSON reader lives here rather than
//! pulling in a serialiser.
//!
//! Three properties are structural rather than conventional:
//!
//! * [`SettingsResponse`] has a private payload and can only be built by
//!   [`SettingsResponse::for_caller`], which censors every role except
//!   [`CallerRole::Admin`]. A handler cannot return a secret to a non-admin by
//!   forgetting to scrub at the end.
//! * `is_setting_overridden` is decided from the **raw** document text, never
//!   from defaults merged over it: a value equal to its default is still an
//!   explicit override when the key is physically present.
//! * [`check_deadline`] is the only way to consume an elapsed probe time; an
//!   expired layer yields [`DeadlineDecision::Abort`] with a controlled,
//!   secret-free status instead of waiting longer.

#![deny(missing_docs)]

use std::collections::BTreeSet;

// ─── Minimal JSON value/reader ───────────────────────────────────────────────

/// The JSON-shaped value carried by the settings store.
///
/// A `Vec` of pairs is used for objects so insertion order (the order of the
/// raw file and of the response) is preserved without a map dependency.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingValue {
    /// A JSON `null`.
    Null,
    /// A JSON boolean.
    Bool(bool),
    /// A JSON number.
    Number(f64),
    /// A JSON string.
    String(String),
    /// A JSON array.
    Array(Vec<SettingValue>),
    /// A JSON object, in source order.
    Object(Vec<(String, SettingValue)>),
}

impl SettingValue {
    /// The string contents, when this value is a string.
    #[must_use]
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text),
            _ => None,
        }
    }

    /// The members of an object, when this value is an object.
    #[must_use]
    pub fn as_object(&self) -> Option<&[(String, SettingValue)]> {
        match self {
            Self::Object(entries) => Some(entries),
            _ => None,
        }
    }

    /// The named member of an object, if it is present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_object()?
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }
}

/// A strict, small JSON reader. Malformed input is rejected, never partially
/// accepted: an unreadable raw settings file must not look "overridden".
#[derive(Debug)]
struct JsonReader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> JsonReader<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            bytes: text.as_bytes(),
            at: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, expected: u8) -> Option<()> {
        self.skip_space();
        if self.peek() == Some(expected) {
            self.at += 1;
            Some(())
        } else {
            None
        }
    }

    fn parse(mut self) -> Option<SettingValue> {
        let value = self.value()?;
        self.skip_space();
        (self.at == self.bytes.len()).then_some(value)
    }

    fn value(&mut self) -> Option<SettingValue> {
        self.skip_space();
        match self.peek()? {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(SettingValue::String),
            b't' => {
                self.literal(b"true")?;
                Some(SettingValue::Bool(true))
            }
            b'f' => {
                self.literal(b"false")?;
                Some(SettingValue::Bool(false))
            }
            b'n' => {
                self.literal(b"null")?;
                Some(SettingValue::Null)
            }
            b'-' | b'0'..=b'9' => self.number(),
            _ => None,
        }
    }

    fn literal(&mut self, word: &[u8]) -> Option<()> {
        if self.bytes.get(self.at..self.at + word.len()) == Some(word) {
            self.at += word.len();
            Some(())
        } else {
            None
        }
    }

    fn number(&mut self) -> Option<SettingValue> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let integer_start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        let integer_len = self.at - integer_start;
        if integer_len == 0 || (integer_len > 1 && self.bytes[integer_start] == b'0') {
            return None;
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            let fraction_start = self.at;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
            if self.at == fraction_start {
                return None;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            let exponent_start = self.at;
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.at += 1;
            }
            if self.at == exponent_start {
                return None;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.at]).ok()?;
        raw.parse::<f64>().ok().map(SettingValue::Number)
    }

    fn hex_quad(&mut self) -> Option<u16> {
        let digits = self.bytes.get(self.at..self.at + 4)?;
        let text = std::str::from_utf8(digits).ok()?;
        let value = u16::from_str_radix(text, 16).ok()?;
        self.at += 4;
        Some(value)
    }

    fn string(&mut self) -> Option<String> {
        self.eat(b'"')?;
        let mut decoded = Vec::new();
        loop {
            let byte = self.peek()?;
            self.at += 1;
            match byte {
                b'"' => break,
                b'\\' => {
                    let escape = self.peek()?;
                    self.at += 1;
                    match escape {
                        b'"' | b'\\' | b'/' => decoded.push(escape),
                        b'b' => decoded.push(0x08),
                        b'f' => decoded.push(0x0c),
                        b'n' => decoded.push(b'\n'),
                        b'r' => decoded.push(b'\r'),
                        b't' => decoded.push(b'\t'),
                        b'u' => {
                            let first = self.hex_quad()?;
                            let point = if (0xd800..=0xdbff).contains(&first) {
                                if self.bytes.get(self.at..self.at + 2) != Some(b"\\u") {
                                    return None;
                                }
                                self.at += 2;
                                let second = self.hex_quad()?;
                                if !(0xdc00..=0xdfff).contains(&second) {
                                    return None;
                                }
                                0x10000
                                    + ((u32::from(first) - 0xd800) << 10)
                                    + (u32::from(second) - 0xdc00)
                            } else if (0xdc00..=0xdfff).contains(&first) {
                                return None;
                            } else {
                                u32::from(first)
                            };
                            let character = char::from_u32(point)?;
                            let mut buffer = [0_u8; 4];
                            decoded
                                .extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
                        }
                        _ => return None,
                    }
                }
                control if control < 0x20 => return None,
                other => decoded.push(other),
            }
        }
        String::from_utf8(decoded).ok()
    }

    fn array(&mut self) -> Option<SettingValue> {
        self.eat(b'[')?;
        let mut items = Vec::new();
        self.skip_space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Some(SettingValue::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_space();
            match self.peek()? {
                b',' => self.at += 1,
                b']' => {
                    self.at += 1;
                    return Some(SettingValue::Array(items));
                }
                _ => return None,
            }
        }
    }

    fn object(&mut self) -> Option<SettingValue> {
        self.eat(b'{')?;
        let mut entries = Vec::new();
        self.skip_space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Some(SettingValue::Object(entries));
        }
        loop {
            self.skip_space();
            let key = self.string()?;
            self.eat(b':')?;
            let value = self.value()?;
            entries.push((key, value));
            self.skip_space();
            match self.peek()? {
                b',' => self.at += 1,
                b'}' => {
                    self.at += 1;
                    return Some(SettingValue::Object(entries));
                }
                _ => return None,
            }
        }
    }
}

/// Parses the raw document into ordered top-level entries.
///
/// `None` means the file is missing, unreadable, malformed or not an object —
/// exactly the cases in which Python's `is_setting_overridden` returns `False`.
#[must_use]
pub fn parse_settings(raw: &str) -> Option<Vec<(String, SettingValue)>> {
    match JsonReader::new(raw).parse()? {
        SettingValue::Object(entries) => Some(entries),
        _ => None,
    }
}

// ─── T2100 — retired-key tombstone and raw-file overrides ───────────────────

/// Keys retained in the raw file for rollback but hidden from generic APIs.
///
/// Ported from `RETIRED_SETTING_KEYS`. They remain in the default document so
/// old files keep loading without data loss; only presentation/mutation of
/// them is tombstoned.
pub const RETIRED_SETTING_KEYS: [&str; 1] = ["default_model_fallbacks"];

/// Whether `key` is a retired setting that must not cross a generic interface.
#[must_use]
pub fn is_retired_setting(key: &str) -> bool {
    RETIRED_SETTING_KEYS.contains(&key)
}

/// A shallow copy suitable for generic settings interfaces.
///
/// Retired keys are dropped from the copy but are left untouched in whatever
/// store the caller holds, so rollback data is preserved.
#[must_use]
pub fn without_retired_settings(
    settings: &[(String, SettingValue)],
) -> Vec<(String, SettingValue)> {
    settings
        .iter()
        .filter(|(key, _)| !is_retired_setting(key))
        .cloned()
        .collect()
}

/// Whether `key` is physically present in the raw saved document.
///
/// This deliberately reads the un-merged file, because a default value written
/// back by the save path is indistinguishable from an explicit choice once
/// defaults have been merged. `None` (missing/unreadable file) and malformed
/// documents fail closed to `false`.
#[must_use]
pub fn is_setting_overridden(raw: Option<&str>, key: &str) -> bool {
    raw.and_then(parse_settings)
        .is_some_and(|entries| entries.iter().any(|(name, _)| name == key))
}

// ─── T2102 — feature toggles ─────────────────────────────────────────────────

/// On/off state of a feature, rather than a bare boolean flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toggle {
    /// The feature is on.
    Enabled,
    /// The feature is off.
    Disabled,
}

impl Toggle {
    /// The boolean spelling used by the stored JSON document.
    #[must_use]
    pub const fn as_bool(self) -> bool {
        matches!(self, Self::Enabled)
    }

    /// Converts a stored boolean into a [`Toggle`].
    #[must_use]
    pub const fn from_bool(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

/// A feature flag and its shipped default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeatureToggle {
    /// The canonical key in `data/features.json`.
    pub name: &'static str,
    /// The value used when the key is absent from that file.
    pub default: Toggle,
}

/// The eight feature flags and their exact Python defaults, in source order.
pub const FEATURE_TOGGLES: [FeatureToggle; 8] = [
    FeatureToggle {
        name: "web_search",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "web_fetch",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "deep_research",
        default: Toggle::Disabled,
    },
    FeatureToggle {
        name: "memory",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "document_editor",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "rag",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "sensitive_filter",
        default: Toggle::Enabled,
    },
    FeatureToggle {
        name: "gallery",
        default: Toggle::Enabled,
    },
];

/// The shipped default of a known feature, or `None` for an unknown key.
#[must_use]
pub fn feature_default(name: &str) -> Option<Toggle> {
    FEATURE_TOGGLES
        .iter()
        .find(|feature| feature.name == name)
        .map(|feature| feature.default)
}

/// Saved values merged over the eight defaults.
///
/// Unknown keys in `saved` are ignored, so a crafted file cannot invent a
/// feature. The result always has exactly [`FEATURE_TOGGLES`] entries in the
/// canonical order.
#[must_use]
pub fn merge_features(saved: &[(String, Toggle)]) -> Vec<(&'static str, Toggle)> {
    FEATURE_TOGGLES
        .iter()
        .map(|feature| {
            let effective = saved
                .iter()
                .find(|(key, _)| key == feature.name)
                .map_or(feature.default, |(_, value)| *value);
            (feature.name, effective)
        })
        .collect()
}

// ─── T2109 — sensitive-content censor ────────────────────────────────────────

/// Suffixes that make a canonical key name secret-shaped.
const SECRET_KEY_PATTERNS: [&str; 14] = [
    "_api_key",
    "_apikey",
    "_password",
    "_passwd",
    "_pass",
    "_pwd",
    "_secret",
    "_client_secret",
    "_token",
    "_access_token",
    "_refresh_token",
    "_credential",
    "_credentials",
    "_key",
];

/// Public identifiers that happen to match a secret-shaped suffix.
const SECRET_KEY_ALLOW: [&str; 1] = ["google_pse_cx"];

/// Capability handles that are not secret-shaped but still must be hidden.
const SENSITIVE_KEY_EXACT: [&str; 1] = ["reminder_webhook_integration_id"];

/// Python's `(.)([A-Z][a-z]+)` substitution, applied left to right.
fn split_camel_words(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 8);
    let mut at = 0;
    while at < chars.len() {
        let after = at + 1;
        if chars[at] != '\n'
            && after + 1 < chars.len()
            && chars[after].is_ascii_uppercase()
            && chars[after + 1].is_ascii_lowercase()
        {
            out.push(chars[at]);
            out.push('_');
            out.push(chars[after]);
            at += 2;
            while at < chars.len() && chars[at].is_ascii_lowercase() {
                out.push(chars[at]);
                at += 1;
            }
            continue;
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// Python's `([a-z0-9])([A-Z])` substitution.
fn split_lower_upper(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 8);
    let mut at = 0;
    while at < chars.len() {
        let next = at + 1;
        if next < chars.len()
            && (chars[at].is_ascii_lowercase() || chars[at].is_ascii_digit())
            && chars[next].is_ascii_uppercase()
        {
            out.push(chars[at]);
            out.push('_');
            out.push(chars[next]);
            at += 2;
            continue;
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// Normalises JS-style key names so secret matching is style-agnostic.
fn canonical_key_name(name: &str) -> String {
    let dashed = name.replace('-', "_");
    let camel = split_camel_words(&dashed);
    split_lower_upper(&camel).to_lowercase()
}

/// Whether a settings key carries a secret that must be hidden.
#[must_use]
pub fn is_secret_key(name: &str) -> bool {
    let canonical = canonical_key_name(name);
    if SECRET_KEY_ALLOW.contains(&canonical.as_str()) {
        return false;
    }
    if SENSITIVE_KEY_EXACT.contains(&canonical.as_str()) {
        return true;
    }
    SECRET_KEY_PATTERNS
        .iter()
        .any(|pattern| canonical.ends_with(pattern) || canonical == pattern.trim_start_matches('_'))
}

fn scrub_value(key: &str, value: &SettingValue) -> SettingValue {
    if let Some(entries) = value.as_object() {
        return SettingValue::Object(
            entries
                .iter()
                .map(|(child_key, child)| {
                    let masked = is_secret_key(child_key)
                        && child.as_str().is_some_and(|text| !text.is_empty());
                    let child = if masked {
                        SettingValue::String(String::new())
                    } else {
                        scrub_value(child_key, child)
                    };
                    (child_key.clone(), child)
                })
                .collect(),
        );
    }
    if let SettingValue::Array(items) = value {
        return SettingValue::Array(items.iter().map(|item| scrub_value(key, item)).collect());
    }
    if is_secret_key(key) && value.as_str().is_some_and(|text| !text.is_empty()) {
        return SettingValue::String(String::new());
    }
    value.clone()
}

/// A deep copy with secret-shaped values masked.
///
/// Recurses through nested objects and arrays so a secret under a harmless
/// parent such as `email_account` is still blanked. Only non-empty strings are
/// masked; presence, types and empty values are preserved.
#[must_use]
pub fn scrub_settings(settings: &[(String, SettingValue)]) -> Vec<(String, SettingValue)> {
    settings
        .iter()
        .map(|(key, value)| (key.clone(), scrub_value(key, value)))
        .collect()
}

/// The caller of the auth-exempt settings endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRole {
    /// An administrator, who may see the full document.
    Admin,
    /// An authenticated non-administrator.
    NonAdmin,
    /// An unauthenticated caller, including the pre-login page.
    Anonymous,
}

/// The body of `GET /api/auth/settings`.
///
/// The payload is private: there is no constructor that accepts caller-supplied
/// entries, so a handler cannot accidentally return an un-censored body. Every
/// non-admin and anonymous caller gets the deep censor, including retired-key
/// removal.
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsResponse {
    entries: Vec<(String, SettingValue)>,
}

impl SettingsResponse {
    /// Builds the response for `role` from the visible settings document.
    #[must_use]
    pub fn for_caller(settings: &[(String, SettingValue)], role: CallerRole) -> Self {
        let visible = without_retired_settings(settings);
        let entries = match role {
            CallerRole::Admin => visible,
            CallerRole::NonAdmin | CallerRole::Anonymous => scrub_settings(&visible),
        };
        Self { entries }
    }

    /// The response entries, in source order.
    #[must_use]
    pub fn entries(&self) -> &[(String, SettingValue)] {
        &self.entries
    }

    /// One response entry by key, if present.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&SettingValue> {
        self.entries
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }
}

// ─── T2110 — service-health timing ladder ────────────────────────────────────

/// Milliseconds on the service-health timing ladder.
pub type Millis = u64;

/// The strict timing ladder from `service_health.py`, in milliseconds.
///
/// `probe < fanout < subsystem < aggregate`. Each layer must be shorter than
/// the one that wraps it, so a slow dependency is always aborted by an outer
/// deadline before the endpoint's own ceiling is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingBudget {
    /// One network operation.
    pub probe_timeout_ms: Millis,
    /// An entire fan-out, regardless of item count.
    pub fanout_ms: Millis,
    /// One subsystem, including its fan-out.
    pub subsystem_ms: Millis,
    /// The hard ceiling for the whole endpoint.
    pub aggregate_ms: Millis,
    /// Upper bound on concurrent probes in a fan-out.
    pub concurrency: usize,
}

impl Default for TimingBudget {
    fn default() -> Self {
        Self {
            probe_timeout_ms: 4_000,
            fanout_ms: 8_000,
            subsystem_ms: 10_000,
            aggregate_ms: 14_000,
            concurrency: 8,
        }
    }
}

/// Why a timing ladder cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetError {
    /// A single probe was given no time at all.
    ZeroProbeTimeout,
    /// The probe deadline is not shorter than the fan-out budget.
    ProbeNotBelowFanout,
    /// The fan-out budget is not shorter than the subsystem deadline.
    FanoutNotBelowSubsystem,
    /// The subsystem deadline is not shorter than the aggregate ceiling.
    SubsystemNotBelowAggregate,
    /// A fan-out with zero workers could never finish.
    ZeroConcurrency,
}

impl TimingBudget {
    /// Checks the strict ordering of the ladder.
    ///
    /// # Errors
    ///
    /// Returns the first broken rung in inner-to-outer order, or
    /// [`BudgetError::ZeroConcurrency`] when no probe could run.
    pub const fn validate(self) -> Result<(), BudgetError> {
        if self.probe_timeout_ms == 0 {
            return Err(BudgetError::ZeroProbeTimeout);
        }
        if self.probe_timeout_ms >= self.fanout_ms {
            return Err(BudgetError::ProbeNotBelowFanout);
        }
        if self.fanout_ms >= self.subsystem_ms {
            return Err(BudgetError::FanoutNotBelowSubsystem);
        }
        if self.subsystem_ms >= self.aggregate_ms {
            return Err(BudgetError::SubsystemNotBelowAggregate);
        }
        if self.concurrency == 0 {
            return Err(BudgetError::ZeroConcurrency);
        }
        Ok(())
    }
}

/// The four deadlines in inner-to-outer order.
#[must_use]
pub const fn deadlines(budget: TimingBudget) -> [Millis; 4] {
    [
        budget.probe_timeout_ms,
        budget.fanout_ms,
        budget.subsystem_ms,
        budget.aggregate_ms,
    ]
}

/// A layer of the timing ladder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deadline {
    /// One HTTP/IMAP/model-list operation.
    Probe,
    /// A whole provider or email-account fan-out.
    Fanout,
    /// One named subsystem.
    Subsystem,
    /// The whole health endpoint.
    Aggregate,
}

impl Deadline {
    /// The deadline for this layer, in milliseconds.
    #[must_use]
    pub const fn millis(self, budget: TimingBudget) -> Millis {
        match self {
            Self::Probe => budget.probe_timeout_ms,
            Self::Fanout => budget.fanout_ms,
            Self::Subsystem => budget.subsystem_ms,
            Self::Aggregate => budget.aggregate_ms,
        }
    }
}

/// Health status of one subsystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceStatus {
    /// Reachable and working.
    Ok,
    /// Partly working (one of several components down).
    Degraded,
    /// Configured and enabled but unreachable or erroring.
    Down,
    /// Not configured or turned off; never counted as a failure.
    Disabled,
}

/// A controlled, secret-free failure category.
///
/// This is produced from exception *types*, never from exception text, because
/// `httpx`/`imaplib` messages can embed credential-bearing URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCategory {
    /// The probe exceeded its deadline.
    Timeout,
    /// The connection was refused.
    ConnectionRefused,
    /// The host could not be resolved.
    DnsError,
    /// The TLS handshake failed.
    TlsError,
    /// A transport-level failure.
    NetworkError,
    /// The server returned an error response.
    HttpError,
    /// An authentication or IMAP protocol failure.
    AuthOrProtocolError,
    /// The endpoint returned no models.
    NoModels,
    /// No host was configured.
    NoHost,
    /// An unclassified failure.
    Error,
}

/// Controlled phrasing for a failure category, safe to put in a response.
#[must_use]
pub const fn error_detail(category: ErrorCategory) -> &'static str {
    match category {
        ErrorCategory::Timeout => "probe timed out",
        ErrorCategory::ConnectionRefused => "connection refused",
        ErrorCategory::DnsError => "host could not be resolved",
        ErrorCategory::TlsError => "TLS handshake failed",
        ErrorCategory::NetworkError => "network error",
        ErrorCategory::HttpError => "server returned an error response",
        ErrorCategory::AuthOrProtocolError => "authentication or protocol error",
        ErrorCategory::NoModels => "endpoint returned no models",
        ErrorCategory::NoHost => "no host configured",
        ErrorCategory::Error => "probe failed",
    }
}

/// The decision a caller must apply after observing one probe's elapsed time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadlineDecision {
    /// The probe finished within budget; its result may be used.
    Within,
    /// Abort and report the carried status/category instead of waiting.
    Abort {
        /// The status to report for the expired probe.
        status: ServiceStatus,
        /// The controlled failure category.
        category: ErrorCategory,
    },
}

/// Decides whether a probe may still be used, or must be aborted.
///
/// An elapsed time at or beyond the layer's deadline is [`DeadlineDecision::Abort`]
/// with `Down`/`Timeout`, so an expired dependency can never be reported as
/// healthy and can never extend the endpoint's response.
#[must_use]
pub fn check_deadline(
    deadline: Deadline,
    elapsed_ms: Millis,
    budget: TimingBudget,
) -> DeadlineDecision {
    if elapsed_ms >= deadline.millis(budget) {
        DeadlineDecision::Abort {
            status: ServiceStatus::Down,
            category: ErrorCategory::Timeout,
        }
    } else {
        DeadlineDecision::Within
    }
}

const fn severity(status: ServiceStatus) -> u8 {
    match status {
        ServiceStatus::Ok | ServiceStatus::Disabled => 0,
        ServiceStatus::Degraded => 1,
        ServiceStatus::Down => 2,
    }
}

/// Rolls subsystem statuses into one overall verdict.
///
/// `Disabled` is excluded: a turned-off feature must never drag the overall
/// status down. An empty list is `Ok`, matching Python's `_rollup`.
#[must_use]
pub fn rollup_status(statuses: impl IntoIterator<Item = ServiceStatus>) -> ServiceStatus {
    statuses
        .into_iter()
        .fold(ServiceStatus::Ok, |worst, status| {
            if severity(status) > severity(worst) {
                status
            } else {
                worst
            }
        })
}

/// Maps an exception type name and module to a secret-free category.
///
/// Deliberately accepts no message text: the only inputs are values derived
/// from the exception's class, so a URL or server-supplied detail in the
/// message cannot be echoed back.
#[must_use]
pub fn classify_error(type_name: &str, module: &str) -> ErrorCategory {
    if type_name.contains("SSL") || type_name.contains("Certificate") {
        return ErrorCategory::TlsError;
    }
    if matches!(type_name, "gaierror" | "herror") {
        return ErrorCategory::DnsError;
    }
    if type_name.contains("ConnectionRefused") || type_name == "ConnectError" {
        return ErrorCategory::ConnectionRefused;
    }
    if type_name.contains("Timeout") || type_name == "socket.timeout" {
        return ErrorCategory::Timeout;
    }
    if module.starts_with("imaplib") || matches!(type_name, "error" | "abort" | "readonly") {
        return ErrorCategory::AuthOrProtocolError;
    }
    if type_name == "HTTPStatusError" {
        return ErrorCategory::HttpError;
    }
    if matches!(
        type_name,
        "ConnectTimeout"
            | "ReadTimeout"
            | "ReadError"
            | "WriteError"
            | "PoolTimeout"
            | "RemoteProtocolError"
            | "NetworkError"
            | "ProxyError"
            | "ProtocolError"
    ) {
        return ErrorCategory::NetworkError;
    }
    ErrorCategory::Error
}

// ─── T2104 / T2113 — settings registry ───────────────────────────────────────

/// The five groups of the Settings modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsGroupId {
    /// Models & AI.
    Models,
    /// Communications.
    Communications,
    /// Experience.
    Experience,
    /// Account.
    Account,
    /// Administration.
    Administration,
}

impl SettingsGroupId {
    /// The canonical id used by the registry and the DOM.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Models => "models",
            Self::Communications => "communications",
            Self::Experience => "experience",
            Self::Account => "account",
            Self::Administration => "administration",
        }
    }
}

/// One sidebar group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsGroup {
    /// Stable id.
    pub id: SettingsGroupId,
    /// Human-readable label.
    pub label: &'static str,
}

/// The groups, in sidebar order.
pub const SETTINGS_GROUPS: [SettingsGroup; 5] = [
    SettingsGroup {
        id: SettingsGroupId::Models,
        label: "Models & AI",
    },
    SettingsGroup {
        id: SettingsGroupId::Communications,
        label: "Communications",
    },
    SettingsGroup {
        id: SettingsGroupId::Experience,
        label: "Experience",
    },
    SettingsGroup {
        id: SettingsGroupId::Account,
        label: "Account",
    },
    SettingsGroup {
        id: SettingsGroupId::Administration,
        label: "Administration",
    },
];

/// Which controller owns a panel's behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelController {
    /// The settings shell itself.
    Settings,
    /// The admin controller.
    Admin,
}

/// Who may see a panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelAudience {
    /// Every signed-in user.
    All,
    /// Administrators only.
    AdminOnly,
}

/// One registry panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsPanel {
    /// Stable id, shared with the DOM's `data-settings-panel`.
    pub id: &'static str,
    /// Human-readable label.
    pub label: &'static str,
    /// The group this panel belongs to.
    pub group: SettingsGroupId,
    /// The controller that owns it.
    pub controller: PanelController,
    /// Whether the panel is hidden from non-admins.
    pub audience: PanelAudience,
    /// Search keywords, lowercased before matching.
    pub keywords: &'static [&'static str],
}

/// The thirteen panels, in sidebar order.
pub const SETTINGS_PANELS: [SettingsPanel; 13] = [
    SettingsPanel {
        id: "services",
        label: "Add Models",
        group: SettingsGroupId::Models,
        controller: PanelController::Admin,
        audience: PanelAudience::All,
        keywords: &["models", "provider", "endpoint"],
    },
    SettingsPanel {
        id: "added-models",
        label: "Added Models",
        group: SettingsGroupId::Models,
        controller: PanelController::Admin,
        audience: PanelAudience::All,
        keywords: &["models", "configured", "provider", "endpoint"],
    },
    SettingsPanel {
        id: "ai",
        label: "AI Defaults",
        group: SettingsGroupId::Models,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["ai", "defaults", "model", "vision", "image", "tts", "stt"],
    },
    SettingsPanel {
        id: "search",
        label: "Search",
        group: SettingsGroupId::Models,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["search", "research", "provider"],
    },
    SettingsPanel {
        id: "integrations",
        label: "Integrations",
        group: SettingsGroupId::Communications,
        controller: PanelController::Admin,
        audience: PanelAudience::All,
        keywords: &["integrations", "connections", "services"],
    },
    SettingsPanel {
        id: "email",
        label: "Email",
        group: SettingsGroupId::Communications,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["email", "imap", "smtp", "oauth"],
    },
    SettingsPanel {
        id: "reminders",
        label: "Reminders",
        group: SettingsGroupId::Communications,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["reminders", "notifications", "alerts"],
    },
    SettingsPanel {
        id: "appearance",
        label: "Appearance",
        group: SettingsGroupId::Experience,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["appearance", "theme", "font", "density", "peek"],
    },
    SettingsPanel {
        id: "shortcuts",
        label: "Shortcuts",
        group: SettingsGroupId::Experience,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["shortcuts", "keyboard", "hotkeys"],
    },
    SettingsPanel {
        id: "account",
        label: "Account",
        group: SettingsGroupId::Account,
        controller: PanelController::Settings,
        audience: PanelAudience::All,
        keywords: &["account", "password", "logout"],
    },
    SettingsPanel {
        id: "tools",
        label: "Agent Tools",
        group: SettingsGroupId::Administration,
        controller: PanelController::Admin,
        audience: PanelAudience::AdminOnly,
        keywords: &["agent", "tools"],
    },
    SettingsPanel {
        id: "users",
        label: "Users",
        group: SettingsGroupId::Administration,
        controller: PanelController::Admin,
        audience: PanelAudience::AdminOnly,
        keywords: &["users", "accounts", "admin"],
    },
    SettingsPanel {
        id: "system",
        label: "System",
        group: SettingsGroupId::Administration,
        controller: PanelController::Admin,
        audience: PanelAudience::AdminOnly,
        keywords: &["system", "admin", "server"],
    },
];

/// The panel opened when the modal has no explicit target.
pub const DEFAULT_SETTINGS_PANEL_ID: &str = "services";

/// Panel ids for which the UI mounts a component.
///
/// This is a literal list, not derived from [`SETTINGS_PANELS`]: a panel added
/// to the registry without a matching component is a defect, not something to
/// paper over by regenerating this list.
pub const PANEL_COMPONENT_IDS: [&str; 13] = [
    "services",
    "added-models",
    "ai",
    "search",
    "integrations",
    "email",
    "reminders",
    "appearance",
    "shortcuts",
    "account",
    "tools",
    "users",
    "system",
];

/// The registry entry for an id, if it exists.
#[must_use]
pub fn panel(id: &str) -> Option<&'static SettingsPanel> {
    SETTINGS_PANELS.iter().find(|entry| entry.id == id)
}

/// All panels in one group, in sidebar order.
#[must_use]
pub fn panels_for_group(group: SettingsGroupId) -> Vec<&'static SettingsPanel> {
    SETTINGS_PANELS
        .iter()
        .filter(|entry| entry.group == group)
        .collect()
}

/// Whether a panel's behaviour lives in the admin controller.
#[must_use]
pub fn is_admin_managed_tab(id: &str) -> bool {
    panel(id).is_some_and(|entry| entry.controller == PanelController::Admin)
}

/// Whether a panel is hidden from non-admins.
#[must_use]
pub fn is_admin_only_tab(id: &str) -> bool {
    panel(id).is_some_and(|entry| entry.audience == PanelAudience::AdminOnly)
}

fn normalized_search(value: &str) -> Vec<String> {
    value
        .trim()
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// The lowercase searchable text of a panel: label followed by keywords.
#[must_use]
pub fn panel_search_text(entry: &SettingsPanel) -> String {
    std::iter::once(entry.label)
        .chain(entry.keywords.iter().copied())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Panels matching every whitespace-separated search term.
///
/// Admin-only panels are omitted unless `is_admin` is true, matching
/// `searchSettingsPanels`.
#[must_use]
pub fn search_panels(query: &str, is_admin: bool) -> Vec<&'static SettingsPanel> {
    let terms = normalized_search(query);
    if terms.is_empty() {
        return Vec::new();
    }
    SETTINGS_PANELS
        .iter()
        .filter(|entry| entry.audience != PanelAudience::AdminOnly || is_admin)
        .filter(|entry| {
            let text = panel_search_text(entry);
            terms.iter().all(|term| text.contains(term))
        })
        .collect()
}

/// A defect found by comparing the registry against the component tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegistryIssue {
    /// A registry panel has no matching component.
    MissingComponent(&'static str),
    /// A component has no matching registry panel.
    OrphanComponent(String),
    /// Two registry panels share one id.
    DuplicatePanel(&'static str),
    /// Two components share one id.
    DuplicateComponent(String),
    /// A panel refers to a group that was never declared.
    UnknownGroup(&'static str),
    /// An admin-only panel is not owned by the admin controller.
    AdminOnlyNotManaged(&'static str),
}

/// Validates the registry against the supplied component ids.
///
/// Mirrors `getSettingsRegistryIssues`: duplicate ids in either set, panels
/// without a component, components without a panel, unknown groups and
/// admin-only panels outside the admin controller are all reported. The
/// returned order is deterministic (registry order, then component order).
#[must_use]
pub fn registry_issues(component_ids: &[&str]) -> Vec<RegistryIssue> {
    let mut issues = Vec::new();
    let mut seen_panels = BTreeSet::new();
    let mut seen_components = BTreeSet::new();

    for entry in SETTINGS_PANELS {
        if !seen_panels.insert(entry.id) {
            issues.push(RegistryIssue::DuplicatePanel(entry.id));
        }
        if !SETTINGS_GROUPS.iter().any(|group| group.id == entry.group) {
            issues.push(RegistryIssue::UnknownGroup(entry.id));
        }
        if entry.audience == PanelAudience::AdminOnly && entry.controller != PanelController::Admin
        {
            issues.push(RegistryIssue::AdminOnlyNotManaged(entry.id));
        }
        if !component_ids.contains(&entry.id) {
            issues.push(RegistryIssue::MissingComponent(entry.id));
        }
    }
    for id in component_ids {
        if !seen_components.insert(*id) {
            issues.push(RegistryIssue::DuplicateComponent((*id).to_owned()));
        }
        if panel(id).is_none() {
            issues.push(RegistryIssue::OrphanComponent((*id).to_owned()));
        }
    }
    issues
}

/// Whether the registry and component tree agree.
#[must_use]
pub fn registry_is_valid(component_ids: &[&str]) -> bool {
    registry_issues(component_ids).is_empty()
}
