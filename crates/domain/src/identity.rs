//! Shared owner identity helpers, ported from `src/owner_identity.py`.
//!
//! Ownership decides who may read and write persisted data, so these helpers
//! fail closed: an absent or sentinel owner never becomes a real bucket, and a
//! reserved local owner is only substituted in the explicit no-login mode.
//! The auth flag is an **explicit parameter** here; reading configuration from
//! the environment belongs to the caller, never to this pure module.

/// Reserved owner for local, unauthenticated operator writes.
pub const DEFAULT_LOCAL_OWNER: &str = "__odysseus_local__";

/// Human-readable label for [`DEFAULT_LOCAL_OWNER`].
pub const DEFAULT_LOCAL_OWNER_LABEL: &str = "Local";

/// Owner used by the internal tool runner.
pub const INTERNAL_TOOL_USER: &str = "internal-tool";

/// Request-scoped sentinel owners; none of them identifies a storage bucket.
pub const REQUEST_SENTINEL_OWNERS: &[&str] = &[INTERNAL_TOOL_USER, "api", "demo", "system"];

/// All usernames reserved by the application.
pub const RESERVED_AUTH_USERNAMES: &[&str] = &[
    DEFAULT_LOCAL_OWNER,
    INTERNAL_TOOL_USER,
    "api",
    "demo",
    "system",
];

/// Whether auth is explicitly disabled by configuration.
///
/// `auth_env_value` is the value the caller read from `AUTH_ENABLED`; `None`
/// means the variable was unset, whose documented default is `"true"`. Only
/// the trimmed, case-insensitive value `"false"` disables auth.
#[must_use]
pub fn auth_disabled(auth_env_value: Option<&str>) -> bool {
    auth_env_value
        .unwrap_or("true")
        .trim()
        .eq_ignore_ascii_case("false")
}

/// Normalise an owner-like value without inventing a fallback identity.
///
/// Returns the trimmed value, or `None` when the value is absent or blank.
#[must_use]
pub fn normalize_owner(owner: Option<&str>) -> Option<&str> {
    let trimmed = owner.unwrap_or("").trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Return the case-folded comparison key for an owner, if it has one.
#[must_use]
pub fn owner_key(owner: Option<&str>) -> Option<String> {
    normalize_owner(owner).map(str::to_lowercase)
}

/// Whether the owner is one of the request-scoped sentinels.
#[must_use]
pub fn is_request_sentinel_owner(owner: Option<&str>) -> bool {
    owner_key(owner).is_some_and(|key| REQUEST_SENTINEL_OWNERS.contains(&key.as_str()))
}

/// Resolve the owner used for storage writes that need a real bucket.
///
/// A sentinel owner yields `None` even in no-login mode, so a delegated or
/// unauthenticated request can never borrow the reserved local bucket. When no
/// owner is present, [`DEFAULT_LOCAL_OWNER`] is used **only** if the caller
/// states that auth is disabled; `None` otherwise stands for "auth enabled".
#[must_use]
pub fn effective_storage_owner(
    owner: Option<&str>,
    auth_is_disabled: Option<bool>,
) -> Option<String> {
    if let Some(normalized) = normalize_owner(owner) {
        if is_request_sentinel_owner(Some(normalized)) {
            return None;
        }
        return Some(normalized.to_owned());
    }
    if auth_is_disabled.unwrap_or(false) {
        return Some(DEFAULT_LOCAL_OWNER.to_owned());
    }
    None
}

/// Whether the owner is the reserved local operator owner.
#[must_use]
pub fn is_default_local_owner(owner: Option<&str>) -> bool {
    owner_key(owner).is_some_and(|key| key == DEFAULT_LOCAL_OWNER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_flag_is_explicit_and_trimmed() {
        assert!(!auth_disabled(None));
        assert!(!auth_disabled(Some("true")));
        assert!(!auth_disabled(Some("1")));
        assert!(!auth_disabled(Some("")));
        assert!(auth_disabled(Some("false")));
        assert!(auth_disabled(Some("FALSE")));
        assert!(auth_disabled(Some(" False ")));
        assert!(auth_disabled(Some(" false\n")));
    }

    #[test]
    fn normalization_never_invents_an_owner() {
        assert_eq!(normalize_owner(None), None);
        assert_eq!(normalize_owner(Some("")), None);
        assert_eq!(normalize_owner(Some("  \t\n ")), None);
        assert_eq!(normalize_owner(Some("  bob  ")), Some("bob"));
        assert_eq!(normalize_owner(Some("\tAlice\n")), Some("Alice"));
        assert_eq!(normalize_owner(Some(" 张三😀  ")), Some("张三😀"));
    }

    #[test]
    fn owner_key_folds_case_without_losing_unicode() {
        assert_eq!(
            owner_key(Some(" InTeRnAl-ToOl ")).as_deref(),
            Some("internal-tool")
        );
        assert_eq!(
            owner_key(Some("İSTANBUL")).as_deref(),
            Some("i\u{307}stanbul")
        );
        assert_eq!(owner_key(None), None);
    }

    #[test]
    fn sentinels_are_distinct_from_the_local_owner() {
        for sentinel in REQUEST_SENTINEL_OWNERS {
            assert!(is_request_sentinel_owner(Some(sentinel)), "{sentinel}");
            assert!(!is_default_local_owner(Some(sentinel)), "{sentinel}");
        }
        assert!(is_request_sentinel_owner(Some(" API ")));
        assert!(!is_request_sentinel_owner(Some("bob")));
        assert!(!is_request_sentinel_owner(None));
        assert!(is_default_local_owner(Some(" __ODYSSEUS_LOCAL__ ")));
        assert!(is_default_local_owner(Some(DEFAULT_LOCAL_OWNER)));
        assert!(!is_default_local_owner(None));
    }

    #[test]
    fn storage_owner_fails_closed_for_sentinels_and_absent_owners() {
        assert_eq!(
            effective_storage_owner(Some("  bob "), None).as_deref(),
            Some("bob")
        );
        assert_eq!(effective_storage_owner(Some("api"), Some(true)), None);
        assert_eq!(effective_storage_owner(Some("SYSTEM"), Some(true)), None);
        assert_eq!(effective_storage_owner(None, None), None);
        assert_eq!(effective_storage_owner(None, Some(false)), None);
        assert_eq!(
            effective_storage_owner(None, Some(true)).as_deref(),
            Some(DEFAULT_LOCAL_OWNER)
        );
        assert_eq!(
            effective_storage_owner(Some("   "), Some(true)).as_deref(),
            Some(DEFAULT_LOCAL_OWNER)
        );
    }
}
