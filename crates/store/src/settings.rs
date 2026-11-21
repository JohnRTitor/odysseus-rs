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

use serde_json::{Map, Value};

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
