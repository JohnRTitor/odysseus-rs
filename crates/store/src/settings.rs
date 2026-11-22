//! Secret scrubbing for settings exposed to non-admin callers.
//!
//! Ported from `src/settings_scrub.py`. `GET /api/auth/settings` is
//! auth-exempt — the frontend and the pre-login page read keybinds and TTS
//! preferences from it — so every caller who is not an admin must receive a
//! *scrubbed* copy. Provider keys, IMAP/SMTP passwords and OAuth tokens must
//! never reach that caller, especially when the app sits behind a tunnel.
//!
//! The scrub is deep (it recurses through nested objects and arrays) and keyed
//! on secret-shaped names so a secret under a harmless parent such as
//! `email_account` is still blanked. Only non-empty **string** values are
//! masked: presence, types and empty values are preserved.

use {
    serde_json::{Map, Value, json},
    std::path::{Path, PathBuf},
    thiserror::Error,
};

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

/// Handles that are not secret-shaped but still grant a capability.
const SENSITIVE_KEY_EXACT: [&str; 1] = ["reminder_webhook_integration_id"];

/// Insert `_` before an uppercase word following any character: the Python's
/// `(.)([A-Z][a-z]+)` substitution, non-overlapping and left to right.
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

/// Insert `_` between a lowercase letter or digit and an uppercase letter:
/// the Python's `([a-z0-9])([A-Z])` substitution.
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

/// Normalize JS-style key names so secret matching is style-agnostic.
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

/// Mask secret-shaped leaves in one value, recursing into objects and arrays.
fn scrub_value(key: &str, value: &Value) -> Value {
    if let Some(object) = value.as_object() {
        let scrubbed: Map<String, Value> = object
            .iter()
            .map(|(child_key, child)| {
                let child = if is_secret_key(child_key)
                    && child.as_str().is_some_and(|text| !text.is_empty())
                {
                    Value::String(String::new())
                } else {
                    scrub_value(child_key, child)
                };
                (child_key.clone(), child)
            })
            .collect();
        return Value::Object(scrubbed);
    }
    if let Some(items) = value.as_array() {
        return Value::Array(items.iter().map(|item| scrub_value(key, item)).collect());
    }
    if is_secret_key(key) && value.as_str().is_some_and(|text| !text.is_empty()) {
        return Value::String(String::new());
    }
    value.clone()
}

/// Return a copy of `settings` with secret-shaped values masked, deeply.
///
/// A non-object input yields an empty object, matching the Python's guard.
#[must_use]
pub fn scrub_settings(settings: &Value) -> Value {
    let Some(object) = settings.as_object() else {
        return Value::Object(Map::new());
    };
    Value::Object(
        object
            .iter()
            .map(|(key, value)| (key.clone(), scrub_value(key, value)))
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Defaults, overrides and persistence (src/settings.py)
// ---------------------------------------------------------------------------

/// Filename of the settings document inside the data directory.
pub const SETTINGS_FILE_NAME: &str = "settings.json";

/// Keys kept in the raw file for rollback but hidden from generic settings APIs.
///
/// Ported from `RETIRED_SETTING_KEYS`. A retired key is never accepted by an
/// update and never returned by [`without_retired_settings`].
pub const RETIRED_SETTING_KEYS: [&str; 1] = ["default_model_fallbacks"];

/// The complete set of default settings, mirroring `DEFAULT_SETTINGS`.
///
/// Every key present here is accepted by [`apply_update`]; every key absent here
/// is ignored, so an arbitrary body cannot invent new settings. Returning a
/// fresh map keeps the caller from mutating shared state.
#[must_use]
pub fn default_settings() -> Map<String, Value> {
    // Split into chunks only because one `json!` with all ~70 keys blows the
    // macro's default recursion limit; the resulting map is identical to the
    // single `DEFAULT_SETTINGS` literal in the Python source.
    let mut out = Map::new();
    out.extend(as_object(json!({
        "agent_email_confirm": true,
        "image_gen_enabled": false,
        "image_model": "",
        "image_quality": "medium",
        "vision_model": "",
        "vision_enabled": true,
        "vision_model_fallbacks": [],
        "app_public_url": "",
        "tts_enabled": true,
        "tts_provider": "disabled",
        "tts_model": "tts-1",
        "tts_voice": "alloy",
        "tts_speed": "1",
        "stt_enabled": false,
        "stt_provider": "disabled",
        "stt_model": "base",
        "stt_language": "",
        "search_provider": "searxng",
        "search_fallback_chain": ["duckduckgo"],
        "search_url": "",
        "search_result_count": 5,
        "search_safesearch": "strict",
    })));
    out.extend(as_object(json!({
        "brave_api_key": "",
        "google_pse_key": "",
        "google_pse_cx": "",
        "tavily_api_key": "",
        "serper_api_key": "",
        "research_endpoint_id": "",
        "research_model": "",
        "research_search_provider": "",
        "research_max_tokens": 16384,
        "research_extraction_timeout_seconds": 90,
        "research_planning_timeout_seconds": 90,
        "research_query_timeout_seconds": 90,
        "research_extraction_concurrency": 3,
        "research_run_timeout_seconds": 1800,
        "agent_max_tool_calls": 0,
        "agent_max_rounds": 20,
        "agent_input_token_budget": 6000,
        "agent_input_token_hard_max": 200_000,
        "agent_stream_timeout_seconds": 300,
        "tool_path_extra_roots": [],
    })));
    out.extend(as_object(json!({
        "task_endpoint_id": "",
        "task_model": "",
        "default_endpoint_id": "",
        "default_model": "",
        "document_writing_style": "",
        "default_model_fallbacks": [],
        "share_defaults_with_users": false,
        "utility_endpoint_id": "",
        "utility_model": "",
        "utility_model_fallbacks": [],
        "teacher_model": "",
        "teacher_enabled": false,
        "teacher_tier2_enabled": false,
        "skill_autosave_min_confidence": 0.85,
        "skill_max_injected": 3,
    })));
    out.extend(as_object(json!({
        "reminder_channel": "browser",
        "reminder_llm_synthesis": false,
        "reminder_llm_persona": "",
        "reminder_ntfy_topic": "Reminders",
        "reminder_email_to": "",
        "reminder_webhook_integration_id": "",
        "reminder_webhook_payload_template": "",
        "urgent_email_prompt": concat!(
            "Flag as urgent: explicit deadlines, time-sensitive requests, ",
            "work-blocking issues, messages from people I report to, or anything ",
            "where a delayed reply costs money/trust. Someone waiting outside, ",
            "at the door, locked out, or unable to get in is urgent now. ",
            "Newsletters, marketing, automated digests, and FYI-only updates are ",
            "NOT urgent."
        ),
        "keybinds": {
            "search": "ctrl+k",
            "toggle_sidebar": "ctrl+b",
            "new_session": "ctrl+alt+n",
            "star_session": "ctrl+alt+s",
            "delete_session": "ctrl+alt+d",
            "admin_panel": "ctrl+shift+u",
            "cancel": "escape",
        },
    })));
    out
}

/// Extracts the object from a `json!` literal, keeping [`default_settings`]
/// total without an `expect` in non-test code.
fn as_object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Returns a copy of `settings` without the retired keys.
///
/// Ported from `without_retired_settings`. A non-object yields an empty object.
#[must_use]
pub fn without_retired_settings(settings: &Value) -> Value {
    let Some(object) = settings.as_object() else {
        return Value::Object(Map::new());
    };
    Value::Object(
        object
            .iter()
            .filter(|(key, _)| !RETIRED_SETTING_KEYS.contains(&key.as_str()))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

/// A settings-store failure.
#[derive(Debug, Error)]
pub enum SettingsError {
    /// The settings file could not be read or written.
    #[error("io error at {path}: {source}")]
    Io {
        /// The path that failed.
        path: PathBuf,
        /// The underlying failure.
        #[source]
        source: std::io::Error,
    },

    /// A numeric setting was given a value that is not an integer.
    #[error("{0} must be an integer")]
    NotAnInteger(String),
}

/// Read/write access to one `settings.json` document.
///
/// Cheap to construct (it only holds a path), so a route can build one from the
/// app's data directory per request without holding state across an `await`.
/// The document itself is written through [`crate::atomic::atomic_write_json`],
/// which is atomic and creates the file with mode `0600`.
#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    /// Points at `path` (normally `<data dir>/settings.json`).
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The document path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads settings merged over the defaults.
    ///
    /// Missing, unreadable, non-object or malformed documents all yield the
    /// defaults, exactly as `load_settings()` does. The read is synchronous; an
    /// async caller must run it through `spawn_blocking`.
    ///
    /// # Errors
    ///
    /// This function does not fail: unreadable input falls back to defaults. The
    /// `Result` keeps the signature honest for a future strict mode.
    pub fn load(&self) -> Result<Value, SettingsError> {
        let saved = std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| match value {
                Value::Object(map) => Some(map),
                _ => None,
            });
        let mut merged = default_settings();
        if let Some(saved) = saved {
            merged.extend(saved);
        }
        Ok(Value::Object(merged))
    }

    /// Whether `key` is explicitly present in the saved document.
    ///
    /// Reads the raw file, so a value equal to its default is still "set",
    /// matching `is_setting_overridden`.
    #[must_use]
    pub fn is_overridden(&self, key: &str) -> bool {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value.as_object().map(|map| map.contains_key(key)))
            .unwrap_or(false)
    }

    /// Reads one setting, falling back to `default` when it is absent.
    ///
    /// # Errors
    ///
    /// Propagates [`Self::load`]; in practice it never fails.
    pub fn get_setting(&self, key: &str, default: Value) -> Result<Value, SettingsError> {
        let loaded = self.load()?;
        Ok(loaded
            .as_object()
            .and_then(|map| map.get(key))
            .cloned()
            .unwrap_or(default))
    }

    /// Applies a settings update in place, with the Python's numeric clamping.
    ///
    /// Only keys in [`default_settings`] (except retired ones) are applied;
    /// unknown keys are ignored. `agent_max_rounds` is clamped to `1..=200` and
    /// `agent_max_tool_calls` to `0..=1000`, matching `_INT_RANGES` in
    /// `auth_routes.py:736-739`.
    ///
    /// # Errors
    ///
    /// [`SettingsError::NotAnInteger`] when a numeric setting cannot be coerced
    /// to an integer.
    pub fn apply_update(
        &self,
        current: &mut Map<String, Value>,
        body: &Map<String, Value>,
    ) -> Result<(), SettingsError> {
        let defaults = default_settings();
        for key in defaults.keys() {
            if RETIRED_SETTING_KEYS.contains(&key.as_str()) {
                continue;
            }
            let Some(value) = body.get(key) else {
                continue;
            };
            let value = match int_range(key) {
                Some((lo, hi)) => Value::from(coerce_int(value, key)?.clamp(lo, hi)),
                None => value.clone(),
            };
            current.insert(key.clone(), value);
        }
        Ok(())
    }

    /// Persists a settings document atomically with owner-only permissions.
    ///
    /// # Errors
    ///
    /// [`SettingsError::Io`] if the file cannot be written.
    pub fn save(&self, settings: &Value) -> Result<(), SettingsError> {
        crate::atomic::atomic_write_json(&self.path, settings).map_err(|source| SettingsError::Io {
            path: self.path.clone(),
            source,
        })
    }
}

/// The inclusive clamp range for a numeric setting, when it has one.
fn int_range(key: &str) -> Option<(i64, i64)> {
    match key {
        "agent_max_rounds" => Some((1, 200)),
        "agent_max_tool_calls" => Some((0, 1000)),
        _ => None,
    }
}

/// Coerces a JSON value to an integer the way Python's `int()` does: integers
/// pass through, floats truncate toward zero, digit strings parse, and booleans
/// become 0/1. Anything else is an error.
fn coerce_int(value: &Value, key: &str) -> Result<i64, SettingsError> {
    let invalid = || SettingsError::NotAnInteger(key.to_owned());
    match value {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().and_then(truncate_float))
            .ok_or_else(invalid),
        Value::String(text) => text.trim().parse::<i64>().map_err(|_| invalid()),
        Value::Bool(flag) => Ok(i64::from(*flag)),
        _ => Err(invalid()),
    }
}

/// Truncates a finite float toward zero; non-finite values have no integer form
/// (Python's `int(float('nan'))` raises `ValueError`).
fn truncate_float(value: f64) -> Option<i64> {
    if !value.is_finite() {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Python's int() truncates floats toward zero; a saturating cast matches the range behaviour"
    )]
    let truncated = value as i64;
    Some(truncated)
}

#[cfg(test)]
mod persistence_tests {
    use {super::*, std::os::unix::fs::PermissionsExt as _};

    fn store() -> (tempfile::TempDir, SettingsStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let settings = SettingsStore::new(dir.path().join(SETTINGS_FILE_NAME));
        (dir, settings)
    }

    #[test]
    fn defaults_are_complete_and_pinned() {
        let defaults = default_settings();
        assert_eq!(defaults["agent_email_confirm"], json!(true));
        assert_eq!(defaults["image_quality"], json!("medium"));
        assert_eq!(defaults["search_fallback_chain"], json!(["duckduckgo"]));
        assert_eq!(defaults["search_result_count"], json!(5));
        assert_eq!(defaults["search_safesearch"], json!("strict"));
        assert_eq!(defaults["agent_max_rounds"], json!(20));
        assert_eq!(defaults["agent_max_tool_calls"], json!(0));
        assert_eq!(defaults["agent_input_token_budget"], json!(6000));
        assert_eq!(defaults["skill_autosave_min_confidence"], json!(0.85));
        assert_eq!(defaults["reminder_ntfy_topic"], json!("Reminders"));
        assert_eq!(defaults["keybinds"]["search"], json!("ctrl+k"));
        assert!(defaults.contains_key("default_model_fallbacks"));
        // A fresh map on every call: a caller mutating one cannot poison another.
        let mut first = default_settings();
        first.insert(String::from("x"), json!(1));
        assert!(!default_settings().contains_key("x"));
    }

    #[test]
    fn load_merges_saved_overrides_over_defaults() {
        let (_dir, settings) = store();
        settings
            .save(&json!({"agent_max_rounds": 77, "vision_model": "llava"}))
            .expect("save");
        let loaded = settings.load().expect("load");
        assert_eq!(loaded["agent_max_rounds"], json!(77));
        assert_eq!(loaded["vision_model"], json!("llava"));
        // Untouched keys still come from the defaults.
        assert_eq!(loaded["tts_voice"], json!("alloy"));
        assert!(settings.is_overridden("agent_max_rounds"));
        assert!(!settings.is_overridden("ts_model"));
    }

    #[test]
    fn missing_unreadable_and_non_object_files_fall_back_to_defaults() {
        let (dir, settings) = store();
        assert_eq!(
            settings.load().expect("missing"),
            Value::Object(default_settings())
        );

        std::fs::write(settings.path(), b"not json").expect("write garbage");
        assert_eq!(
            settings.load().expect("garbage"),
            Value::Object(default_settings())
        );

        std::fs::write(dir.path().join(SETTINGS_FILE_NAME), b"[1, 2, 3]").expect("write array");
        assert_eq!(
            settings.load().expect("array"),
            Value::Object(default_settings())
        );
    }

    #[test]
    fn saving_is_atomic_and_owner_only() {
        let (_dir, settings) = store();
        settings.save(&json!({"a": 1})).expect("save");
        let mode = std::fs::metadata(settings.path())
            .expect("stat")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "settings.json must not be world-readable");
        let raw = std::fs::read_to_string(settings.path()).expect("read");
        assert!(raw.contains("\"a\""), "unexpected content: {raw}");
    }

    #[test]
    fn numeric_settings_are_coerced_and_clamped_like_python() {
        let (_dir, settings) = store();
        let mut current = default_settings();

        settings
            .apply_update(
                &mut current,
                &json!({
                    "agent_max_rounds": 500,
                    "agent_max_tool_calls": -4,
                    "search_result_count": 99
                })
                .as_object()
                .expect("object")
                .clone(),
            )
            .expect("apply");
        assert_eq!(current["agent_max_rounds"], json!(200), "clamped to hi");
        assert_eq!(current["agent_max_tool_calls"], json!(0), "clamped to lo");
        assert_eq!(
            current["search_result_count"],
            json!(99),
            "unranged numeric keys are taken verbatim"
        );

        // Python's int() coercion: strings, floats and booleans.
        settings
            .apply_update(
                &mut current,
                &json!({"agent_max_rounds": "7", "agent_max_tool_calls": 12.9})
                    .as_object()
                    .expect("object")
                    .clone(),
            )
            .expect("apply");
        assert_eq!(current["agent_max_rounds"], json!(7));
        assert_eq!(current["agent_max_tool_calls"], json!(12));

        let bad = settings.apply_update(
            &mut current,
            json!({"agent_max_rounds": "not-an-int"})
                .as_object()
                .expect("object"),
        );
        assert!(matches!(bad, Err(SettingsError::NotAnInteger(key)) if key == "agent_max_rounds"));
    }

    #[test]
    fn unknown_and_retired_keys_are_ignored() {
        let (_dir, settings) = store();
        let mut current = default_settings();
        settings
            .apply_update(
                &mut current,
                &json!({"invented_key": 1, "default_model_fallbacks": ["evil"], "tts_voice": "nova"})
                    .as_object()
                    .expect("object")
                    .clone(),
            )
            .expect("apply");
        assert!(!current.contains_key("invented_key"));
        assert_eq!(
            current["default_model_fallbacks"],
            json!([]),
            "retired key untouched"
        );
        assert_eq!(current["tts_voice"], json!("nova"));
        assert!(
            !without_retired_settings(&Value::Object(current.clone()))
                .as_object()
                .expect("object")
                .contains_key("default_model_fallbacks")
        );
    }

    /// A test that would fail the moment an update path stored a secret and a
    /// non-admin response skipped the scrubber.
    #[test]
    fn a_saved_secret_is_blanked_for_a_non_admin_reader() {
        let (_dir, settings) = store();
        let mut current = default_settings();
        settings
            .apply_update(
                &mut current,
                &json!({"brave_api_key": "SECRET-VALUE", "serper_api_key": "HUNTER2"})
                    .as_object()
                    .expect("object")
                    .clone(),
            )
            .expect("apply");
        settings
            .save(&Value::Object(current.clone()))
            .expect("save");

        let reloaded = settings.load().expect("load");
        let visible = without_retired_settings(&reloaded);
        let scrubbed = scrub_settings(&visible);
        assert_eq!(scrubbed["brave_api_key"], json!(""));
        assert_eq!(scrubbed["serper_api_key"], json!(""));
        let serialised = serde_json::to_string(&scrubbed).expect("serialise");
        assert!(
            !serialised.contains("SECRET-VALUE"),
            "secret leaked: {serialised}"
        );
        assert!(
            !serialised.contains("HUNTER2"),
            "secret leaked: {serialised}"
        );
    }
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json};

    #[test]
    fn canonicalisation_matches_the_python_including_its_double_underscore() {
        assert_eq!(canonical_key_name("apiKey"), "api_key");
        assert_eq!(canonical_key_name("accessToken"), "access_token");
        // The Python's two substitutions run in sequence, so the underscore
        // inserted for the hyphen is itself the `.` of the first pattern on
        // the next pass. The doubled separator is its behaviour, not a typo.
        assert_eq!(canonical_key_name("my-API-Key"), "my_api__key");
        assert_eq!(canonical_key_name("XMLHttpRequest"), "xml_http_request");
    }

    #[test]
    fn classifies_secret_and_public_keys() {
        for secret in [
            "search_api_key",
            "smtp_password",
            "smtp_pass",
            "db_pwd",
            "oauth_client_secret",
            "gh_access_token",
            "refresh_token",
            "x_credential",
            "z_apikey",
            "api_key",
            "password",
            "token",
            "secret",
            "apikey",
            "key",
            "apiKey",
            "accessToken",
            "refreshToken",
            "clientSecret",
            "hfToken",
            "privateKey",
            "reminder_webhook_integration_id",
        ] {
            assert!(is_secret_key(secret), "{secret} must be secret-shaped");
        }
        for public in [
            "google_pse_cx",
            "tokenId",
            "keyId",
            "image_model",
            "default_endpoint_id",
            "search_result_count",
            "tts_enabled",
            "keybinds",
            "reminder_webhook_payload_template",
        ] {
            assert!(!is_secret_key(public), "{public} must be public");
        }
    }

    #[test]
    fn blanks_top_level_secrets() {
        let input = json!({"search_api_key": "S", "openai_api_key": "K", "smtp_password": "P"});
        let out = scrub_settings(&input);
        assert_eq!(out["search_api_key"], "");
        assert_eq!(out["openai_api_key"], "");
        assert_eq!(out["smtp_password"], "");
    }

    #[test]
    fn blanks_nested_secrets_without_touching_siblings() {
        let input = json!({"email_account": {"host": "imap", "smtp_password": "NESTED"}});
        let out = scrub_settings(&input);
        assert_eq!(out["email_account"]["host"], "imap");
        assert_eq!(out["email_account"]["smtp_password"], "");
    }

    #[test]
    fn blanks_secrets_in_lists_of_objects() {
        let input = json!({"providers": [
            {"name": "a", "api_key": "P1"},
            {"name": "b", "access_token": "T2"}
        ]});
        let out = scrub_settings(&input);
        assert_eq!(out["providers"][0]["name"], "a");
        assert_eq!(out["providers"][0]["api_key"], "");
        assert_eq!(out["providers"][1]["access_token"], "");
    }

    #[test]
    fn preserves_preferences_and_non_string_values() {
        let input = json!({
            "keybinds": {"send": "Enter"},
            "theme": "dark",
            "image_model": "x",
            "default_endpoint_id": "ep1",
            "search_result_count": 5,
            "tts_enabled": true,
            "tokenId": "public-id",
            "api_key": "",
            "feature_key": 7,
            "x_token": null,
            "google_pse_cx": "cx123"
        });
        assert_eq!(scrub_settings(&input), input);
    }

    #[test]
    fn non_object_settings_yield_an_empty_object() {
        assert_eq!(scrub_settings(&json!(["not", "settings"])), json!({}));
        assert_eq!(scrub_settings(&json!("not settings")), json!({}));
    }

    #[test]
    fn blanks_the_webhook_handle_but_not_its_template() {
        let input = json!({
            "reminder_webhook_integration_id": "global-webhook",
            "reminder_webhook_payload_template": "{\"content\":\"{{message}}\"}"
        });
        let out = scrub_settings(&input);
        assert_eq!(out["reminder_webhook_integration_id"], "");
        assert_eq!(
            out["reminder_webhook_payload_template"],
            "{\"content\":\"{{message}}\"}"
        );
    }
}
