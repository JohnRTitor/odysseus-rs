//! Pure auth/session decisions: ASGI root prefixes, key-file hygiene and route gates.
//!
//! Ported from `core/middleware.py:24-46`, `src/api_key_manager.py:11-114` and
//! `crates/web/src/identity.rs::{require_privilege,require_owner}`. There is no IO,
//! no clock and no cryptography here: the module decides *which* operation a
//! caller must perform and in what order, so the decision can be pinned by tests
//! while the executor stays outside this crate.
//!
//! Two security properties drive the shape of the API. A root prefix is only
//! accepted when every component is clean — an ambiguous prefix must not change
//! which auth policy applies to a route. And a route gate returns a 404-shaped
//! denial for a foreign owner, refuses delegated credentials before consulting
//! an owner, and never runs a destructive cleanup after a denial.

use std::fmt;

/// Longest accepted root prefix, in bytes. Bounds external input at the boundary.
pub const MAX_ROOT_PREFIX_LEN: usize = 512;

/// Why a root prefix or redirect path was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootPrefixError {
    /// The path did not start with `/`.
    NotAbsolute,
    /// The path contained an empty component (for example `//`).
    EmptyComponent,
    /// The path contained `.` or `..`, which could escape the mount point.
    DotComponent,
    /// The path contained a character that makes routing ambiguous.
    UnsafeCharacter,
    /// The prefix exceeded [`MAX_ROOT_PREFIX_LEN`].
    TooLong,
}

impl fmt::Display for RootPrefixError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::NotAbsolute => "root path must start with '/'",
            Self::EmptyComponent => "root path contains an empty component",
            Self::DotComponent => "root path contains '.' or '..'",
            Self::UnsafeCharacter => "root path contains an ambiguous character",
            Self::TooLong => "root path is too long",
        };
        f.write_str(message)
    }
}

impl std::error::Error for RootPrefixError {}

/// A validated ASGI `root_path` (or the absence of one).
///
/// `raw` is kept because Starlette's path stripping is defined in terms of the
/// configured string, including a possible trailing slash. `target` is the
/// slash-trimmed form used in client-facing redirect targets
/// (`core/middleware.py:35-40`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootPrefix {
    raw: String,
    target: String,
}

/// Validate the components of an absolute path without allocating.
fn check_clean_path(path: &str) -> Result<(), RootPrefixError> {
    if path.len() > MAX_ROOT_PREFIX_LEN {
        return Err(RootPrefixError::TooLong);
    }
    if !path.starts_with('/') {
        return Err(RootPrefixError::NotAbsolute);
    }
    if path != "/" && path.contains("//") {
        return Err(RootPrefixError::EmptyComponent);
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return Ok(());
    }
    for component in trimmed[1..].split('/') {
        if component.is_empty() {
            return Err(RootPrefixError::EmptyComponent);
        }
        if component == "." || component == ".." {
            return Err(RootPrefixError::DotComponent);
        }
        if component
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '%' | '?' | '#' | '\\'))
        {
            return Err(RootPrefixError::UnsafeCharacter);
        }
    }
    Ok(())
}

impl RootPrefix {
    /// An unmounted application: no prefix is added or stripped.
    #[must_use]
    pub fn none() -> Self {
        Self {
            raw: String::new(),
            target: String::new(),
        }
    }

    /// Parse a configured root prefix.
    ///
    /// An empty string is the normal unmounted case. A single `/` is the ASGI
    /// root mount: it keeps Starlette's strip semantics for doubled slashes but
    /// contributes nothing to redirect targets. Any other string must be an
    /// absolute path with clean, non-empty components.
    ///
    /// # Errors
    ///
    /// [`RootPrefixError`] for a relative, doubled-slash, dot-segment, encoded or
    /// control/whitespace-bearing prefix.
    pub fn parse(raw: &str) -> Result<Self, RootPrefixError> {
        if raw.is_empty() {
            return Ok(Self::none());
        }
        check_clean_path(raw)?;
        Ok(Self {
            target: raw.trim_end_matches('/').to_owned(),
            raw: raw.to_owned(),
        })
    }

    /// The configured ASGI string, including any trailing slash.
    #[must_use]
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Whether no prefix is configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// The application-relative path Starlette would route
    /// (`core/middleware.py:24-32`).
    ///
    /// A prefix is stripped only on a component boundary: `/app` does not strip
    /// from `/application`, and an exact match yields the empty path.
    #[must_use]
    pub fn application_path<'a>(&self, path: &'a str) -> &'a str {
        if self.raw.is_empty() || !path.starts_with(self.raw.as_str()) {
            return path;
        }
        let rest = &path[self.raw.len()..];
        if rest.is_empty() || rest.starts_with('/') {
            rest
        } else {
            path
        }
    }

    /// Prefix an application path for a client-facing redirect
    /// (`core/middleware.py:35-40`).
    ///
    /// # Errors
    ///
    /// [`RootPrefixError`] if `app_path` is not a clean absolute path. A redirect
    /// built from attacker-shaped input must be refused, not emitted.
    pub fn redirect_path(&self, app_path: &str) -> Result<String, RootPrefixError> {
        check_clean_path(app_path)?;
        if self.target.is_empty() {
            return Ok(app_path.to_owned());
        }
        Ok(format!("{}{app_path}", self.target))
    }
}

/// Whether `path` is `prefix` or lies below it on a component boundary.
#[must_use]
pub fn path_is_route_or_child(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_end_matches('/');
    path == prefix
        || path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Permissions applied to `.key` and `api_keys.json` on Unix.
pub const SECURE_FILE_MODE: u32 = 0o600;

/// What a credential file's current mode requires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileModeDecision {
    /// Owner-only already; no write needed.
    AlreadyRestricted,
    /// Group or other bits are set: heal to [`SECURE_FILE_MODE`].
    HealTo0600,
    /// Windows relies on ACLs; `safe_chmod` is a no-op there.
    NoOpOnWindows,
}

/// Decide whether a credential file must be re-restricted.
#[must_use]
pub fn file_mode_decision(mode: u32, unix: bool) -> FileModeDecision {
    if !unix {
        return FileModeDecision::NoOpOnWindows;
    }
    // The lowest set permission bit is at position 6 or above exactly when no
    // group/other bit is set — i.e. the file is owner-only.
    if mode.trailing_zeros() >= 6 {
        FileModeDecision::AlreadyRestricted
    } else {
        FileModeDecision::HealTo0600
    }
}

/// Whether `.key` exists, and if so its mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFileState {
    /// First run: a Fernet key must be generated.
    Absent,
    /// Existing install: the key is read from disk after healing its mode.
    Present {
        /// Mode observed with `stat` (including file-type bits, if supplied).
        mode: u32,
    },
}

/// One step of key acquisition (`api_key_manager.py:17-34`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// Call `Fernet.generate_key()` in the executor.
    GenerateFernetKey,
    /// Persist the freshly generated key before using it.
    WriteKeyFile,
    /// Apply [`SECURE_FILE_MODE`] to `.key`.
    RestrictKeyFile {
        /// Mode to apply.
        mode: u32,
    },
    /// Read the existing key bytes from `.key`.
    ReadKeyFile,
}

/// Where the key bytes come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeySource {
    /// Freshly generated on this call.
    Generated,
    /// Read from an existing `.key`.
    FromDisk,
}

/// Ordered key-loading decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyLoadPlan {
    /// Actions in execution order.
    pub actions: Box<[KeyAction]>,
    /// Source of the bytes returned to the caller.
    pub source: KeySource,
}

/// Build the key-loading state machine's transition for one observed state.
///
/// An existing `.key` is healed on read so old 0644 installs recover without
/// rotating the key that decrypts every stored credential. A missing key is
/// generated, written and only then restricted — never left at the umask mode.
#[must_use]
pub fn plan_key_load(state: KeyFileState, unix: bool) -> KeyLoadPlan {
    match state {
        KeyFileState::Absent => {
            let mut actions = vec![KeyAction::GenerateFernetKey, KeyAction::WriteKeyFile];
            if unix {
                actions.push(KeyAction::RestrictKeyFile {
                    mode: SECURE_FILE_MODE,
                });
            }
            KeyLoadPlan {
                actions: actions.into_boxed_slice(),
                source: KeySource::Generated,
            }
        }
        KeyFileState::Present { mode } => {
            let mut actions = Vec::with_capacity(2);
            if file_mode_decision(mode, unix) == FileModeDecision::HealTo0600 {
                actions.push(KeyAction::RestrictKeyFile {
                    mode: SECURE_FILE_MODE,
                });
            }
            actions.push(KeyAction::ReadKeyFile);
            KeyLoadPlan {
                actions: actions.into_boxed_slice(),
                source: KeySource::FromDisk,
            }
        }
    }
}

/// How one `api_keys.json` entry was parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeyEntryKind {
    /// Still-encrypted value; safe to keep in the raw on-dict.
    EncryptedString(String),
    /// Wrong JSON type; ignored by `_load_raw`.
    NonString,
}

/// Observed state of `api_keys.json`, as far as a caller can tell without IO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeysJsonState {
    /// No file: `_load_raw` returns an empty dict.
    Missing,
    /// Read failed: tolerated as an empty dict at startup.
    Unreadable,
    /// Truncated or malformed JSON: tolerated as an empty dict.
    MalformedJson,
    /// A list (or other non-object): ignored as an empty dict.
    WrongShape,
    /// Parsed object with its raw values.
    Valid {
        /// Provider name and raw value.
        entries: Vec<(String, ApiKeyEntryKind)>,
    },
}

/// What `_load_raw` decided to do about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawKeysDecision {
    /// Treat a missing/corrupt/wrong-shape file as no stored keys.
    UseEmptyMap,
    /// Keep ciphertext as-is; decryption happens per provider later.
    LoadRawWithoutDecrypting,
}

/// The raw key-loading state machine's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawKeyLoadPlan {
    /// File-level action.
    pub decision: RawKeysDecision,
    /// Providers whose encrypted values are retained.
    pub kept_providers: Box<[String]>,
    /// Providers whose values were ignored (wrong JSON type).
    pub skipped_providers: Box<[String]>,
}

/// Build the raw load decision (`api_key_manager.py:50-75`).
#[must_use]
pub fn plan_raw_key_load(state: &ApiKeysJsonState) -> RawKeyLoadPlan {
    let ApiKeysJsonState::Valid { entries } = state else {
        return RawKeyLoadPlan {
            decision: RawKeysDecision::UseEmptyMap,
            kept_providers: Box::new([]),
            skipped_providers: Box::new([]),
        };
    };
    let mut kept_providers = Vec::with_capacity(entries.len());
    let mut skipped_providers = Vec::new();
    for (provider, kind) in entries {
        match kind {
            ApiKeyEntryKind::EncryptedString(_) => kept_providers.push(provider.clone()),
            ApiKeyEntryKind::NonString => skipped_providers.push(provider.clone()),
        }
    }
    RawKeyLoadPlan {
        decision: RawKeysDecision::LoadRawWithoutDecrypting,
        kept_providers: kept_providers.into_boxed_slice(),
        skipped_providers: skipped_providers.into_boxed_slice(),
    }
}

/// The save decision (`api_key_manager.py:77-103`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveKeyPlan {
    /// Other providers whose *ciphertext* must be copied through unchanged.
    pub retained_ciphertext_providers: Box<[String]>,
    /// Write to `<file>.tmp`, `fsync`, then `os.replace`.
    pub atomic_replace: bool,
    /// Encrypt the new value before it reaches the file: `load()` must never
    /// see plaintext and write it back as though it were ciphertext.
    pub encrypt_before_write: bool,
}

/// Build the save decision for one provider.
#[must_use]
pub fn plan_save_api_key(state: &ApiKeysJsonState, provider: &str) -> SaveKeyPlan {
    let retained_ciphertext_providers: Box<[String]> = match state {
        ApiKeysJsonState::Valid { entries } => entries
            .iter()
            .filter(|(name, kind)| {
                name != provider && matches!(kind, ApiKeyEntryKind::EncryptedString(_))
            })
            .map(|(name, _)| name.clone())
            .collect(),
        _ => Box::new([]),
    };
    SaveKeyPlan {
        retained_ciphertext_providers,
        atomic_replace: true,
        encrypt_before_write: true,
    }
}

/// Which documented bypass, if any, applies to a request.
///
/// An enum rather than four booleans: `LOCALHOST_BYPASS` on a remote request and
/// an unconfigured install reached remotely are both *no bypass*, and a struct
/// of independent flags makes that easy to get wrong. The caller resolves the
/// environment and loopback/proxy checks and passes one state here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteBypass {
    /// Auth enabled, configured install: the ordinary deployed state.
    Strict,
    /// `AUTH_ENABLED=false`.
    AuthDisabled,
    /// `LOCALHOST_BYPASS=true` on a trusted loopback request.
    LocalhostBypass,
    /// Unconfigured first run on loopback, before any account exists.
    UnconfiguredLoopback,
    /// Unconfigured install reached remotely: no bypass.
    UnconfiguredRemote,
}

/// The identity facts a route gate sees, mirroring `AuthContext`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteCaller<'a> {
    /// Raw authenticated identity (`"api"` for bearer tokens).
    pub current_user: Option<&'a str>,
    /// Whether a bearer credential authenticated this request.
    pub is_api_token: bool,
    /// Whether the credential acts for a human rather than being that human.
    pub is_delegated: bool,
}

/// Result of looking up a privilege for the resolved user.
///
/// A missing key is the Python default (`privs.get(key, True)`); a failed lookup
/// is different — it means "cannot tell", which fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeLookup {
    /// Key absent: permitted, matching Python's UI-side gating.
    Absent,
    /// Explicitly granted.
    Granted,
    /// Explicitly denied.
    Denied,
    /// The lookup itself failed (for example the account was deleted).
    FailedLookup,
}

/// Which gate a route applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteGate {
    /// `AuthContext::require_privilege`.
    RequirePrivilege(&'static str),
    /// `identity::require_owner`.
    RequireOwner,
    /// Privilege gate followed by the `session_cleanup` sweep on success.
    RequirePrivilegeWithCleanup(&'static str),
    /// Owner gate followed by the `session_cleanup` sweep on success.
    RequireOwnerWithCleanup,
}

impl RouteGate {
    fn wants_cleanup(self) -> bool {
        matches!(
            self,
            Self::RequirePrivilegeWithCleanup(_) | Self::RequireOwnerWithCleanup
        )
    }
}

/// Outcome a route applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    /// The call is admitted; `cleanup_sweep` says whether cleanup may run.
    Allow {
        /// Resolved user; empty in single-user mode.
        user: String,
        /// Whether the session-cleanup sweep may run for this request.
        cleanup_sweep: bool,
    },
    /// 403: forbidden, including every delegated credential.
    Forbidden,
    /// 404: the row is not the caller's (no existence oracle).
    NotFound,
    /// 401: no authenticated caller and no documented bypass.
    Unauthenticated,
}

fn resolve_user(caller: &RouteCaller<'_>, bypass: RouteBypass) -> Result<String, RouteDecision> {
    if caller.is_api_token || caller.is_delegated {
        return Err(RouteDecision::Forbidden);
    }
    if let Some(user) = caller.current_user.filter(|user| !user.is_empty()) {
        return Ok(user.to_owned());
    }
    match bypass {
        RouteBypass::AuthDisabled
        | RouteBypass::LocalhostBypass
        | RouteBypass::UnconfiguredLoopback => Ok(String::new()),
        RouteBypass::Strict | RouteBypass::UnconfiguredRemote => {
            Err(RouteDecision::Unauthenticated)
        }
    }
}

/// Decide a route gate without touching identity stores or the database.
///
/// The caller supplies the privilege lookup and the row owner, then applies the
/// returned decision: both gates refuse bearer credentials before consulting
/// ownership, an owner mismatch is a 404 rather than a 403, and the destructive
/// cleanup sweep is only ever scheduled after an allow.
#[must_use]
pub fn route_gate_decision(
    gate: RouteGate,
    caller: &RouteCaller<'_>,
    bypass: RouteBypass,
    row_owner: Option<&str>,
    privilege: PrivilegeLookup,
) -> RouteDecision {
    let user = match resolve_user(caller, bypass) {
        Ok(user) => user,
        Err(decision) => return decision,
    };
    let cleanup_sweep = gate.wants_cleanup();
    let allow = || RouteDecision::Allow {
        user: user.clone(),
        cleanup_sweep,
    };

    match gate {
        RouteGate::RequirePrivilege(_) | RouteGate::RequirePrivilegeWithCleanup(_) => {
            if user.is_empty() {
                return allow();
            }
            match privilege {
                PrivilegeLookup::Absent | PrivilegeLookup::Granted => allow(),
                PrivilegeLookup::Denied | PrivilegeLookup::FailedLookup => RouteDecision::Forbidden,
            }
        }
        RouteGate::RequireOwner | RouteGate::RequireOwnerWithCleanup => {
            if user.is_empty() || row_owner == Some(user.as_str()) {
                allow()
            } else {
                RouteDecision::NotFound
            }
        }
    }
}
