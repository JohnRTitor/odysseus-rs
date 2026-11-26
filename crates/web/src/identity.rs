//! Request identity resolution.
//!
//! Ports `src/auth_helpers.py`. The distinction this module exists to protect:
//! a bearer `ody_` token arrives as the sandboxed pseudo-user `"api"`, but the
//! token was minted by a real person, and routes that attribute data must
//! resolve back to that person. [`AuthContext::effective_user`] does that.
//! [`AuthContext::is_delegated`] exists because resolving to the owner is
//! *correct for data and wrong for authority* — only admins may mint tokens, so
//! a token resolves to an admin, and an authority gate that asks "is the owner an
//! admin?" would hand the shell to any credential the owner gave away.
//!
//! Every gate here **fails closed**: an ambiguous identity is denied rather than
//! defaulted.

use odysseus_store::{api_tokens::Scope, auth::AuthStore};

use crate::error::AppError;

/// The pseudo-user a bearer API token authenticates as.
///
/// Present so a token cannot wander into a cookie/user route by default. It is
/// **never** the value used for ownership — see [`AuthContext::effective_user`].
pub const API_PSEUDO_USER: &str = "api";

/// The user stamped on an in-process internal-tool loopback call.
pub const INTERNAL_TOOL_USER: &str = "internal-tool";

/// Which of the documented bypasses are active.
///
/// Split out so [`AuthContext::require_user`] stays a pure function of its
/// inputs and can be tested without environment mutation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BypassConfig {
    /// `AUTH_ENABLED=false` — the operator explicitly turned auth off.
    pub auth_disabled: bool,
    /// `LOCALHOST_BYPASS=true` — the documented dev-only skip.
    pub localhost_bypass: bool,
    /// Whether `auth.json` has at least one user.
    pub is_configured: bool,
}

impl BypassConfig {
    /// Reads both switches from the environment, mirroring `app.py`.
    ///
    /// **`AUTH_ENABLED` is opt-OUT, not opt-in.** The Python is
    /// `os.getenv("AUTH_ENABLED", "true").strip().lower() == "false"`
    /// (`owner_identity.py:19`) — authentication is disabled only when the
    /// operator *explicitly* sets it to `false`. The previous Rust read
    /// `!flag("AUTH_ENABLED")`, where `flag` was true only for the literal
    /// `"true"`: with the variable **unset** — the normal case — that evaluated
    /// to `auth_disabled = true`, so the server would have run with
    /// authentication off by default.
    ///
    /// It was latent rather than live: every call site constructs
    /// `BypassConfig` explicitly and `from_env` was never called. But a public
    /// helper whose only sensible use disables authentication by default is a
    /// trap for whoever wires it up next, so the semantics are fixed here and
    /// pinned by a test.
    #[must_use]
    pub fn from_env(is_configured: bool) -> Self {
        Self {
            auth_disabled: auth_disabled_from(std::env::var("AUTH_ENABLED").ok().as_deref()),
            localhost_bypass: localhost_bypass_from(
                std::env::var("LOCALHOST_BYPASS").ok().as_deref(),
            ),
            is_configured,
        }
    }
}

/// Whether the operator has explicitly turned authentication off.
///
/// Split out from [`BypassConfig::from_env`] so the decision is a pure function
/// of its input and can be tested without mutating the process environment —
/// which is what the struct's own doc comment asks for, and what keeps these
/// tests independent of each other's execution order.
///
/// `None` (the variable is unset) means authentication is **on**. Only the
/// literal `false`, case-insensitively and after trimming, turns it off.
#[must_use]
pub fn auth_disabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("false"))
}

/// Whether a boolean environment switch is set to the literal `true`.
///
/// Anything else — unset, `1`, `yes`, `false` — is false.
///
/// **Not trimmed**, and that is the point. The Python reads the switch as
/// `os.getenv("LOCALHOST_BYPASS", "false").lower() == "true"`
/// (`auth_helpers.py:153`, `app.py:259`) — no `.strip()`, unlike `AUTH_ENABLED`,
/// whose Python read *does* strip (`owner_identity.py:19`). Trimming here would
/// read `" true "` as `true` where the reference implementation reads it as
/// `false`, and the divergence is in the dangerous direction: this switch skips
/// authentication for loopback callers.
///
/// Split out from [`BypassConfig::from_env`] so the decision is a pure function
/// of its input and can be tested without mutating the process environment —
/// which is what keeps these tests independent of each other's execution order.
#[must_use]
pub fn localhost_bypass_from(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.eq_ignore_ascii_case("true"))
}

/// Who the request is, as decided by the auth gate.
///
/// Inserted into request extensions by [`crate::middleware::auth`]. Layout
/// follows `AGENTS.md` §12.1: the scope list is a `Box<[Scope]>` because it is
/// immutable once the request is in flight, and the three `Option<String>`
/// fields are each genuinely optional — "same as parent" is `None`, never an
/// empty string.
#[derive(Debug, Clone, Default)]
pub struct AuthContext {
    current_user: Option<String>,
    api_token: bool,
    api_token_id: Option<String>,
    api_token_owner: Option<String>,
    api_token_scopes: Box<[Scope]>,
}

impl AuthContext {
    /// A browser session authenticated against `auth.json`.
    #[must_use]
    pub fn cookie_session(user: impl Into<String>) -> Self {
        Self {
            current_user: Some(user.into()),
            ..Self::default()
        }
    }

    /// A bearer API token. `owner` is the account the token belongs to.
    #[must_use]
    pub fn bearer(
        token_id: impl Into<String>,
        owner: impl Into<String>,
        scopes: Box<[Scope]>,
    ) -> Self {
        Self {
            current_user: Some(String::from(API_PSEUDO_USER)),
            api_token: true,
            api_token_id: Some(token_id.into()),
            api_token_owner: Some(owner.into()),
            api_token_scopes: scopes,
        }
    }

    /// An in-process internal-tool call, optionally impersonating `owner`.
    ///
    /// Mirrors `app.py:381-390`: impersonation applies only when the named
    /// account exists, and authorization is checked separately — this is owner
    /// *attribution* for notes and calendar, not authority.
    #[must_use]
    pub fn internal_tool(impersonated: Option<String>) -> Self {
        Self {
            current_user: Some(impersonated.unwrap_or_else(|| String::from(INTERNAL_TOOL_USER))),
            ..Self::default()
        }
    }

    /// The raw authenticated identity, i.e. Python's `get_current_user`.
    ///
    /// For a bearer token this is the `"api"` pseudo-user. Use it only where
    /// sandboxing is the intent; use [`Self::effective_user`] for ownership.
    #[must_use]
    pub fn current_user(&self) -> Option<&str> {
        self.current_user.as_deref()
    }

    /// True when a bearer API token authenticated this request.
    #[must_use]
    pub fn is_api_token(&self) -> bool {
        self.api_token
    }

    /// The matched token's row id, when [`Self::is_api_token`].
    #[must_use]
    pub fn api_token_id(&self) -> Option<&str> {
        self.api_token_id.as_deref()
    }

    /// The token's granted scopes.
    #[must_use]
    pub fn api_token_scopes(&self) -> &[Scope] {
        &self.api_token_scopes
    }

    /// The real human behind the request, for ownership and attribution.
    ///
    /// A cookie session resolves to the logged-in username. A bearer caller
    /// resolves back to the token's owner, so a paired client sees the *same*
    /// data as the owner's desktop UI rather than a separate `"api"`-owned silo.
    ///
    /// A token with no owner falls back to the raw identity, so it degrades to
    /// the sandboxed pseudo-user and never escalates.
    #[must_use]
    pub fn effective_user(&self) -> Option<&str> {
        if self.api_token && self.api_token_owner.is_some() {
            return self.api_token_owner.as_deref();
        }
        self.current_user.as_deref()
    }

    /// Whether this request arrived on a credential acting *for* a human.
    ///
    /// Security decisions about what the agent may do must ask this rather than
    /// "is the owner an admin?", so a token cannot inherit the shell merely
    /// because its owner could use one (`AGENTS.md` §7).
    #[must_use]
    pub fn is_delegated(&self) -> bool {
        self.api_token
    }

    /// Authenticate the caller, returning the username.
    ///
    /// Rejects a bearer token outright: owner-scoped routes must go through
    /// [`Self::require_api_token_scope`] so that resolving a token back to its
    /// owner never also grants the owner's interactive-session authority.
    ///
    /// The empty-string cases are the three documented in `auth_helpers.py`:
    /// auth disabled, `LOCALHOST_BYPASS` on loopback, and unconfigured
    /// first-run on loopback.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] for a bearer token, [`AppError::Unauthenticated`]
    /// when no documented bypass applies.
    pub fn require_user(&self, bypass: BypassConfig, is_loopback: bool) -> Result<&str, AppError> {
        if self.is_api_token() {
            return Err(AppError::Forbidden(String::from(
                "API tokens must use a scope-aware API route",
            )));
        }
        if let Some(user) = self.current_user() {
            return Ok(user);
        }
        if bypass.auth_disabled {
            return Ok("");
        }
        if is_loopback && bypass.localhost_bypass {
            return Ok("");
        }
        if bypass.is_configured {
            return Err(AppError::Unauthenticated);
        }
        if is_loopback {
            return Ok("");
        }
        Err(AppError::Unauthenticated)
    }

    /// Require a scope when the request is authenticated by an API token.
    ///
    /// Browser sessions pass through untouched.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] when the token lacks `scope`, or when it has no
    /// owner to attribute the action to.
    pub fn require_api_token_scope(&self, scope: &Scope) -> Result<&str, AppError> {
        self.require_api_token_scope_named(scope.as_str())
    }

    /// Require a scope, named rather than typed.
    ///
    /// The store's [`Scope`] has no infallible constructor — it can only be built
    /// by parsing a name — so a route that needs a scope would otherwise have to
    /// unwrap a parse that cannot fail. Naming the scope keeps the route free of
    /// a panic path and of a duplicated list of scope names.
    ///
    /// The semantics are exactly [`Self::require_api_token_scope`]: browser
    /// sessions pass through, a token must carry the scope, and a token with no
    /// owner is refused rather than attributed to nobody.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] when the token lacks `scope`, or when it has no
    /// owner to attribute the action to.
    pub fn require_api_token_scope_named(&self, scope: &str) -> Result<&str, AppError> {
        if !self.is_api_token() {
            return Ok(self.current_user().unwrap_or(""));
        }
        if !self
            .api_token_scopes
            .iter()
            .any(|granted| granted.as_str() == scope)
        {
            return Err(AppError::Forbidden(format!(
                "API token missing required scope: {scope}"
            )));
        }
        self.api_token_owner
            .as_deref()
            .ok_or_else(|| AppError::Forbidden(String::from("API token has no owner")))
    }

    /// The account an administrator gate would act on.
    ///
    /// A delegated credential is refused **before** the owner is consulted, so
    /// handing a token to a third party never hands them the shell
    /// (`AGENTS.md` §7). The user is then resolved through the documented
    /// bypasses, exactly as [`Self::require_user`] does.
    ///
    /// The administrator flag itself is *not* consulted here: reading it means
    /// reading `auth.json`, which is blocking file IO, and the caller decides how
    /// to do that. [`crate::AppState::require_admin`] does it on the blocking
    /// pool; [`Self::require_admin`] does it inline, for a caller that is
    /// already off the runtime.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] for a bearer token — including one whose owner
    /// is an administrator — and [`AppError::Unauthenticated`] when no
    /// documented bypass applies.
    pub fn admin_candidate(
        &self,
        bypass: BypassConfig,
        is_loopback: bool,
    ) -> Result<&str, AppError> {
        if self.is_delegated() {
            return Err(AppError::Forbidden(String::from(
                "API tokens may not act with administrator authority",
            )));
        }
        self.require_user(bypass, is_loopback)
    }

    /// Require `privilege` for the resolved user.
    ///
    /// Two cases that Python conflates in one `try` block, kept apart here
    /// because they mean opposite things:
    ///
    /// * **A missing privilege key permits.** `auth_helpers.py:184` reads
    ///   `privs.get(key, True)` — "this user was never granted this flag". The UI
    ///   gates display-side, so a flag nobody has heard of is not a denial. This
    ///   part is faithful parity and stays.
    /// * **A failed lookup denies.** This is a **deliberate deviation** from
    ///   `auth_helpers.py:178-181`, which catches `Exception` and returns the
    ///   user. Python's failure means "we could not determine what this user was
    ///   granted", not "they were granted it", and `AGENTS.md` §5 requires that
    ///   ambiguous input be denied.
    ///
    /// The reachable path is not hypothetical: `AuthStore::privileges` calls
    /// `self.user(username)?`, which returns `Err(NoSuchUser)` for an account
    /// deleted between the session resolving and this lookup. Python hands that
    /// request the privilege it was just revoked, and `require_admin` two
    /// functions below denies the identical failure — so the asymmetry was a
    /// genuine escalation path, not a style mismatch.
    ///
    /// An explicit `false` denies. Admins hold every privilege via
    /// [`AuthStore::privileges`], so this is a no-op for them.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] when the flag is explicitly false, when the lookup
    /// fails, or on an unauthenticated caller.
    pub fn require_privilege(
        &self,
        auth: &AuthStore,
        key: &str,
        bypass: BypassConfig,
        is_loopback: bool,
    ) -> Result<&str, AppError> {
        let user = self.require_user(bypass, is_loopback)?;
        if user.is_empty() {
            return Ok(user);
        }
        let denied = || {
            AppError::Forbidden(format!(
                "Your account is not allowed to {}.",
                key.replace('_', " ")
            ))
        };
        let privileges = auth.privileges(user).map_err(|e| {
            tracing::warn!(user, error = %e, "privilege lookup failed; denying");
            denied()
        })?;
        if !privileges.get(key) {
            return Err(denied());
        }
        Ok(user)
    }

    /// Require administrator authority.
    ///
    /// A delegated credential is refused **before** the owner is consulted, so
    /// handing a token to a third party never hands them the shell
    /// (`AGENTS.md` §7).
    ///
    /// **Blocking.** `AuthStore::is_admin` reads and parses `auth.json`, and
    /// `AuthStore` has no cache, so this is a fresh read per call. A request
    /// handler must not call it on the async runtime — use
    /// [`crate::AppState::require_admin`], which does the same lookup on the
    /// blocking pool.
    ///
    /// # Errors
    ///
    /// [`AppError::Forbidden`] for a non-admin, including any bearer token.
    pub fn require_admin(
        &self,
        auth: &AuthStore,
        bypass: BypassConfig,
        is_loopback: bool,
    ) -> Result<&str, AppError> {
        let user = self.admin_candidate(bypass, is_loopback)?;
        if user.is_empty() {
            return Ok(user);
        }
        let Ok(is_admin) = auth.is_admin(user) else {
            tracing::warn!(user, "admin lookup failed; denying");
            return Err(AppError::Forbidden(String::from("Not an administrator")));
        };
        if is_admin {
            Ok(user)
        } else {
            Err(AppError::Forbidden(String::from("Not an administrator")))
        }
    }
}

/// Whether a row belongs to the caller, under the Python's session rule.
///
/// The Python's `_verify_session_owner` (`routes/session_routes.py:104-130`)
///
/// ```python
/// if row is not None:
///     if user and row.owner != user:
///         raise HTTPException(404, f"Session {session_id} not found")
///     return
/// ```
///
/// Two consequences, and both matter:
///
/// * **A shared row is not the caller's.** `row.owner` is `NULL` for a shared
///   row, and `None != user` — so a signed-in caller is refused a shared
///   session with a **404**, exactly as it is refused somebody else's. The
///   earlier version of this function admitted a null owner to everybody,
///   which contradicted the store's own filter (`owner = :owner`, strict) and
///   the Python's.
/// * **An empty caller owns everything.** With no user there is no comparison
///   at all, which is the Python's single-user mode (`auth_disabled`, the
///   loopback bypass, an unconfigured first run). The store's owner scope
///   behaves the same way: an empty owner filters nothing.
///
/// The `owner_filter` helper (`src/auth_helpers.py:191-199`) is a *different*
/// rule — `owner = :user OR owner IS NULL` — and it is used for the documents
/// and images the session list reaches, not for the session rows themselves.
/// The store applies that one itself, inside [`SessionStore::list_enriched`];
/// this function is the strict one, and the two are deliberately not flattened
/// into a single rule.
///
/// [`SessionStore::list_enriched`]: odysseus_store::sessions::SessionStore::list_enriched
#[must_use]
pub fn owner_matches(row_owner: Option<&str>, owner: &str) -> bool {
    owner.is_empty() || row_owner == Some(owner)
}

/// The ninth identity helper: `require_user` PLUS an ownership check that
/// answers 404 — never 403 — on a mismatch. A 403 would confirm the resource
/// exists, so it is an existence oracle (§7).
///
/// The row owner is supplied by the caller's store lookup
/// (`email_accounts`, `sessions`, …); this gate deliberately does not own SQL.
/// An empty owner means single-user mode and matches any row, exactly like
/// [`owner_matches`].
///
/// # Errors
///
/// Whatever [`AuthContext::require_user`] refuses, plus
/// [`AppError::NotFound`] when the caller is not the row's owner.
pub fn require_owner<'a>(
    ctx: &'a AuthContext,
    bypass: BypassConfig,
    is_loopback: bool,
    row_owner: Option<&str>,
) -> Result<&'a str, AppError> {
    let caller = ctx.require_user(bypass, is_loopback)?;
    if owner_matches(row_owner, caller) {
        Ok(caller)
    } else {
        Err(AppError::NotFound(String::from("resource not found")))
    }
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        odysseus_store::api_tokens::{Scope, TokenProfile},
    };

    /// `AUTH_ENABLED` is opt-OUT. The unset case is the one that matters: it is
    /// what a normal deployment looks like, and it must mean "authentication on".
    ///
    /// Pinned as a pure function of the value rather than by mutating the
    /// process environment, which would make these tests order-dependent.
    #[test]
    fn auth_is_on_unless_the_operator_explicitly_sets_it_off() {
        assert!(
            !auth_disabled_from(None),
            "an unset AUTH_ENABLED must leave authentication ON"
        );
        assert!(!auth_disabled_from(Some("true")));
        assert!(!auth_disabled_from(Some("TRUE")));
        assert!(!auth_disabled_from(Some("1")));
        assert!(!auth_disabled_from(Some("yes")));
        assert!(auth_disabled_from(Some("false")));
        assert!(auth_disabled_from(Some("False")));
        assert!(
            auth_disabled_from(Some("  false  ")),
            "the Python trims before comparing"
        );
    }

    /// `LOCALHOST_BYPASS` is read **without** trimming, unlike `AUTH_ENABLED`.
    ///
    /// The Python is `os.getenv("LOCALHOST_BYPASS", "false").lower() == "true"`
    /// (`auth_helpers.py:153`) — no `.strip()`, where the `AUTH_ENABLED` read
    /// does strip (`owner_identity.py:19`). A trim here would enable the
    /// loopback authentication bypass in a case the reference implementation
    /// would not, which is the dangerous direction for this particular switch.
    #[test]
    fn the_localhost_bypass_is_not_trimmed() {
        assert!(!localhost_bypass_from(None), "unset must mean off");
        assert!(localhost_bypass_from(Some("true")));
        assert!(localhost_bypass_from(Some("TRUE")));
        assert!(localhost_bypass_from(Some("True")));
        assert!(!localhost_bypass_from(Some("false")));
        assert!(!localhost_bypass_from(Some("1")));
        assert!(!localhost_bypass_from(Some("yes")));
        assert!(
            !localhost_bypass_from(Some(" true ")),
            "the Python does not trim LOCALHOST_BYPASS, so a padded value is not 'true'"
        );
        assert!(
            !localhost_bypass_from(Some("\ttrue\n")),
            "nor is a value with other whitespace"
        );
    }

    fn scope(name: &str) -> Scope {
        Scope::parse(name).unwrap()
    }

    /// Bypasses all off, auth configured — the normal deployed state.
    const STRICT: BypassConfig = BypassConfig {
        auth_disabled: false,
        localhost_bypass: false,
        is_configured: true,
    };

    #[test]
    fn a_cookie_session_is_its_own_effective_user() {
        let ctx = AuthContext::cookie_session("alice");
        assert_eq!(ctx.current_user(), Some("alice"));
        assert_eq!(ctx.effective_user(), Some("alice"));
        assert!(!ctx.is_delegated());
    }

    #[test]
    fn a_bearer_token_resolves_to_its_owner_not_the_pseudo_user() {
        let ctx = AuthContext::bearer("tid", "alice", Box::new([]));
        assert_eq!(ctx.current_user(), Some(API_PSEUDO_USER));
        assert_eq!(ctx.effective_user(), Some("alice"));
        assert!(ctx.is_delegated());
    }

    #[test]
    fn a_token_without_an_owner_degrades_to_the_pseudo_user_and_never_escalates() {
        let mut ctx = AuthContext::bearer("tid", "alice", Box::new([]));
        ctx.api_token_owner = None;
        assert_eq!(ctx.effective_user(), Some(API_PSEUDO_USER));
        assert_eq!(ctx.api_token_owner, None);
    }

    #[test]
    fn internal_tool_impersonation_only_when_a_user_is_named() {
        assert_eq!(
            AuthContext::internal_tool(Some(String::from("alice"))).current_user(),
            Some("alice")
        );
        assert_eq!(
            AuthContext::internal_tool(None).current_user(),
            Some(INTERNAL_TOOL_USER)
        );
    }

    #[test]
    fn require_user_refuses_a_bearer_token_before_resolving_its_owner() {
        let ctx = AuthContext::bearer("tid", "alice", Box::new([]));
        let err = ctx
            .require_user(STRICT, true)
            .expect_err("a token must not pass a user gate");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn require_user_denies_an_anonymous_caller_when_configured() {
        let ctx = AuthContext::default();
        assert!(matches!(
            ctx.require_user(STRICT, false),
            Err(AppError::Unauthenticated)
        ));
    }

    #[test]
    fn require_user_allows_the_three_documented_bypasses() {
        let ctx = AuthContext::default();
        let disabled = BypassConfig {
            auth_disabled: true,
            ..STRICT
        };
        assert_eq!(ctx.require_user(disabled, false).unwrap(), "");

        let bypass = BypassConfig {
            localhost_bypass: true,
            ..STRICT
        };
        assert_eq!(ctx.require_user(bypass, true).unwrap(), "");

        let unconfigured = BypassConfig {
            is_configured: false,
            ..STRICT
        };
        assert_eq!(ctx.require_user(unconfigured, true).unwrap(), "");
        // ...but an unconfigured install still denies a remote caller.
        assert!(matches!(
            ctx.require_user(unconfigured, false),
            Err(AppError::Unauthenticated)
        ));
    }

    #[test]
    fn a_scope_gate_admits_a_browser_session_untouched() {
        let ctx = AuthContext::cookie_session("alice");
        assert_eq!(
            ctx.require_api_token_scope(&scope("chat")).unwrap(),
            "alice"
        );
    }

    #[test]
    fn a_scope_gate_refuses_a_token_without_the_scope() {
        let ctx = AuthContext::bearer(
            "tid",
            "alice",
            Box::new([scope("calendar:read"), scope("chat")]),
        );
        let err = ctx
            .require_api_token_scope(&scope("memory:write"))
            .expect_err("a token without the scope must be refused");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn a_named_scope_gate_agrees_with_the_typed_one() {
        // The named form exists so a route need not build a `Scope`; it must not
        // be a second, laxer implementation of the same rule.
        let ctx = AuthContext::bearer("tid", "alice", Box::new([scope("chat")]));
        assert_eq!(
            ctx.require_api_token_scope_named("chat")
                .expect("chat scope"),
            "alice"
        );
        let err = ctx
            .require_api_token_scope_named("memory:write")
            .expect_err("a token without the scope must be refused");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");

        // A browser session passes through untouched, exactly as the typed gate.
        let session = AuthContext::cookie_session("alice");
        assert_eq!(
            session
                .require_api_token_scope_named("chat")
                .expect("session"),
            "alice"
        );
    }

    #[test]
    fn the_admin_candidate_refuses_a_delegated_credential_before_the_owner() {
        // The owner here *is* an administrator, and the candidate is still
        // refused: the refusal happens before the owner is consulted, which is
        // the whole point of the ordering.
        let ctx = AuthContext::bearer("tid", "alice", Box::new([scope("chat")]));
        let err = ctx
            .admin_candidate(STRICT, false)
            .expect_err("a delegated credential must never reach the admin gate");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");

        // A cookie session names its user.
        let session = AuthContext::cookie_session("alice");
        assert_eq!(
            session.admin_candidate(STRICT, false).expect("admin"),
            "alice"
        );
    }

    #[test]
    fn a_scope_gate_refuses_a_token_that_has_no_owner() {
        let mut ctx = AuthContext::bearer("tid", "alice", Box::new([scope("chat")]));
        ctx.api_token_owner = None;
        let err = ctx
            .require_api_token_scope(&scope("chat"))
            .expect_err("a token with no owner cannot be attributed");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn a_chat_profile_grants_chat_but_not_the_write_scopes() {
        let scopes: Box<[Scope]> = TokenProfile::Chat.scopes().into_boxed_slice();
        let ctx = AuthContext::bearer("tid", "alice", scopes);
        assert!(
            ctx.require_api_token_scope(&Scope::parse("chat").unwrap())
                .is_ok()
        );
        // A chat token must not reach a write surface. There is deliberately no
        // `admin` scope: authority over tokens comes from the *profile*, and
        // `require_admin` refuses every bearer credential outright.
        let err = ctx
            .require_api_token_scope(&Scope::parse("memory:write").unwrap())
            .expect_err("a chat token must not hold memory:write");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn there_is_no_admin_scope_to_grant() {
        // Pinning the absence: if a future `admin` scope appeared, the profile
        // tests above would silently stop proving anything.
        assert!(Scope::parse("admin").is_err());
        assert!(Scope::parse("shell").is_err());
        assert_eq!(Scope::ALL.len(), 14);
    }

    #[test]
    fn a_delegated_credential_is_refused_by_the_admin_gate() {
        // The `TempDir` is kept, not detached: `keep()` would leave an
        // `auth.json` and a `sessions.json` in `/tmp` for every test run,
        // forever.
        let dir = tempfile::tempdir().expect("tempdir");
        let auth = AuthStore::new(dir.path());
        auth.prepare().expect("prepare");
        auth.create_user("alice", "correct horse", true)
            .expect("create admin");

        // A token minted by an admin, carrying every scope that exists.
        let all: Box<[Scope]> = Scope::ALL
            .iter()
            .filter_map(|s| Scope::parse(s).ok())
            .collect();
        let ctx = AuthContext::bearer("tid", "alice", all);
        assert!(ctx.is_delegated());

        // The owner IS an admin, and the gate still refuses, because the refusal
        // happens before the owner is consulted.
        let err = ctx
            .require_admin(&auth, STRICT, false)
            .expect_err("a delegated credential must never reach the admin gate");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");

        // The same user through a cookie session passes.
        let session = AuthContext::cookie_session("alice");
        assert_eq!(
            session.require_admin(&auth, STRICT, false).expect("admin"),
            "alice"
        );
    }

    /// The owner rule the session routes apply.
    ///
    /// The Python's `_verify_session_owner` (`routes/session_routes.py:104-130`)
    /// compares the stored owner with the caller's and answers 404 when they
    /// differ. A **shared** row — one with no owner — differs from every user,
    /// so it is 404 as well.
    ///
    /// The earlier version of this test asserted the opposite for the shared
    /// row ("shared rows are visible to every owner"), which was the
    /// `owner_filter` rule (`src/auth_helpers.py:191-199`) applied to the wrong
    /// thing. It is pinned here in the Python's shape: strict for a signed-in
    /// caller, and no filter at all in single-user mode.
    #[test]
    fn the_owner_rule_is_strict_for_a_signed_in_caller() {
        assert!(owner_matches(Some("alice"), "alice"));
        assert!(!owner_matches(Some("bob"), "alice"));
        // A shared row belongs to nobody, so it is not the caller's.
        assert!(!owner_matches(None, "alice"));
        // An empty stored owner is the same row the store reads for a null
        // owner, and it is nobody's too.
        assert!(!owner_matches(Some(""), "alice"));
    }

    /// With no user there is no comparison at all, which is the Python's
    /// single-user mode.
    #[test]
    fn the_owner_rule_is_a_no_op_for_single_user_mode() {
        assert!(owner_matches(Some("alice"), ""));
        assert!(owner_matches(None, ""));
        assert!(owner_matches(Some(""), ""));
    }
}

#[cfg(test)]
mod privilege_tests {
    //! `require_privilege` had zero callers and zero tests, and its two fail-open
    //! branches were both unasserted — so "fails open" was a claim in a doc
    //! comment rather than a tested property.
    //!
    //! The distinction under test is Python's own conflation: a *missing key*
    //! means "never granted", which is a real default; a *failed lookup* means
    //! "cannot tell", which is not.

    use {
        super::{AppError, AuthContext, BypassConfig},
        odysseus_store::auth::AuthStore,
    };

    const STRICT: BypassConfig = BypassConfig {
        auth_disabled: false,
        localhost_bypass: false,
        is_configured: true,
    };

    fn auth_with(name: &str) -> (tempfile::TempDir, AuthStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let auth = AuthStore::new(dir.path());
        auth.prepare().expect("prepare");
        auth.create_user(name, "correct horse battery", false)
            .expect("create");
        (dir, auth)
    }

    #[test]
    fn a_missing_privilege_key_permits_which_is_python_parity() {
        let (_dir, auth) = auth_with("alice");
        let ctx = AuthContext::cookie_session("alice");
        assert!(
            ctx.require_privilege(&auth, "a_privilege_nobody_has_heard_of", STRICT, false)
                .is_ok(),
            "a key that was never granted is not a denial: the UI gates display-side, \
             which is the whole basis for this default (auth_helpers.py:184)"
        );
    }

    #[test]
    fn an_explicitly_false_privilege_denies() {
        let (_dir, auth) = auth_with("alice");
        // `can_use_bash` defaults to false, so it is a real stored denial rather
        // than an absent key — which is the distinction the previous test guards.
        let ctx = AuthContext::cookie_session("alice");
        let err = ctx
            .require_privilege(&auth, "can_use_bash", STRICT, false)
            .expect_err("can_use_bash defaults off, so it must deny");
        assert!(matches!(err, AppError::Forbidden(_)), "{err:?}");
    }

    #[test]
    fn an_account_deleted_mid_request_loses_its_privileges() {
        // The regression, and a reachable path rather than a hypothetical one.
        // Python catches the exception and returns the user, so a request whose
        // account vanished between the session resolving and the privilege lookup
        // keeps the privilege it was just revoked.
        let dir = tempfile::tempdir().expect("tempdir");
        let auth = AuthStore::new(dir.path());
        auth.prepare().expect("prepare");
        auth.create_user("alice", "correct horse battery", false)
            .expect("create");
        auth.create_user("root", "correct horse battery", true)
            .expect("create root");

        // The session resolved while alice still existed.
        let session = auth.issue_token("alice").expect("issue");
        assert_eq!(
            auth.username_for_token(&session)
                .expect("resolve")
                .as_deref(),
            Some("alice")
        );

        // Now she is deleted. `root` is the requester, so the self-delete and
        // last-admin rules do not fire. `delete_user` revokes the owner's API
        // tokens first, so the token store needs its table.
        let store = odysseus_store::Store::open(dir.path().join("app.db"));
        store.migrate().expect("migrate");
        let tokens = odysseus_store::api_tokens::ApiTokenStore::new(store);
        auth.delete_user("alice", "root", &tokens).expect("delete");

        let ctx = AuthContext::cookie_session("alice");
        let err = ctx
            .require_privilege(&auth, "can_use_agent", STRICT, false)
            .expect_err("a deleted account must not keep its privileges");
        assert!(
            matches!(err, AppError::Forbidden(_)),
            "expected a denial, got {err:?}"
        );
    }

    #[test]
    fn the_admin_gate_and_the_privilege_gate_now_agree_on_a_lookup_failure() {
        // The asymmetry that made this an escalation path rather than a style
        // mismatch: one denied, one granted, on the same failure.
        let (_dir, auth) = auth_with("alice");
        let ghost = AuthContext::cookie_session("nobody");

        let privilege = ghost
            .require_privilege(&auth, "can_use_agent", STRICT, false)
            .expect_err("privilege gate must deny");
        let admin = ghost
            .require_admin(&auth, STRICT, false)
            .expect_err("admin gate must deny");
        assert!(matches!(privilege, AppError::Forbidden(_)));
        assert!(matches!(admin, AppError::Forbidden(_)));
    }
}

#[cfg(test)]
mod require_owner_tests {
    use {super::*, axum::http::StatusCode};

    fn named() -> AuthContext {
        AuthContext::cookie_session("alice")
    }

    #[test]
    fn require_owner_returns_the_caller_for_their_own_row() {
        let ctx = named();
        let owner = require_owner(
            &ctx,
            BypassConfig {
                auth_disabled: false,
                localhost_bypass: false,
                is_configured: true,
            },
            false,
            Some("alice"),
        )
        .expect("owner matches");
        assert_eq!(owner, "alice");
    }

    #[test]
    fn require_owner_answers_404_not_403_for_a_foreign_row() {
        // A 403 would confirm the resource exists — the Python gate 404s.
        let ctx = named();
        let err = require_owner(
            &ctx,
            BypassConfig {
                auth_disabled: false,
                localhost_bypass: false,
                is_configured: true,
            },
            false,
            Some("bob"),
        )
        .expect_err("foreign row must be refused");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        assert_ne!(err.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn require_owner_refuses_an_ownerless_row_for_a_named_caller() {
        let ctx = named();
        assert!(
            require_owner(
                &ctx,
                BypassConfig {
                    auth_disabled: false,
                    localhost_bypass: false,
                    is_configured: true,
                },
                false,
                None,
            )
            .is_err()
        );
    }
}
