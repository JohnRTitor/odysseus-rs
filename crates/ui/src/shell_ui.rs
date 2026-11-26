//! Pure shell, navigation and interaction decisions.
//!
//! This module owns the *decision* half of T4314–T4336: the login surface,
//! deep links, sidebar modes and gestures, the Escape cascade, transient menu
//! and modal registries, toasts/dialogs, tile and edge-dock geometry, the
//! inline head scripts, the per-user state wipe, the activity heartbeat, the
//! per-route head blob and the typed persistence/import-cache wrappers.
//!
//! Nothing here touches the DOM, storage, a clock, the network or the wall
//! clock: callers pass in the values they already read and apply the returned
//! decision. That split is what makes the security-relevant answers —
//! reserved usernames, the Escape priority, the user-switch wipe, the 401
//! redirect and the failed-load cache invalidation — testable without a
//! browser or a live server.
//!
//! The specifications are `static/login.html`, `static/index.html`,
//! `static/js/{sidebar-layout,escMenuStack,modalManager,ui,tileManager,
//! modalSnap,toolWindowZOrder,appConfig,panels,init,storage}.js`,
//! `static/app.js` and `app.py`. Where the JS documents a cycle but
//! implements a simpler toggle (the hamburger) the Rust pins the *effective*
//! behaviour and says so on the item.

use {
    serde::{Deserialize, Serialize},
    std::collections::BTreeMap,
};

// ---------------------------------------------------------------------------
// T4314 — the /login surface
// ---------------------------------------------------------------------------

/// The `odysseus-last-user` key written after a successful remembered login.
pub const LAST_USER_KEY: &str = "odysseus-last-user";
/// The `ody-session-active` key cleared before the prefetch handoff.
pub const SESSION_ACTIVE_KEY: &str = "ody-session-active";

/// The three client modes of `login.html:318`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMode {
    /// Ordinary sign-in.
    Login,
    /// Self-service account creation when `signup_enabled`.
    Signup,
    /// First-time admin creation when `configured` is false.
    Setup,
}

/// The status response that selects the initial login mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthStatus {
    /// An already-authenticated browser is sent straight to `/`.
    pub authenticated: bool,
    /// False means no admin exists yet, so setup must run.
    pub configured: bool,
    /// Whether the sign-up link is offered.
    pub signup_enabled: bool,
}

/// The password policy from `/api/auth/policy`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginPolicy {
    /// `login.html:317` default is 8 when the policy fetch fails.
    pub min_length: usize,
    /// Lower-case reserved names, compared against `username.to_lowercase()`.
    pub reserved_usernames: Vec<String>,
}

impl Default for LoginPolicy {
    fn default() -> Self {
        Self {
            min_length: 8,
            reserved_usernames: Vec::new(),
        }
    }
}

/// What the login page must show, as a pure decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginSurface {
    /// The active mode.
    pub mode: LoginMode,
    /// Whether the sign-up toggle row is visible.
    pub signup_allowed: bool,
    /// The footer text, `'v' + version` (`login.html:322-328`).
    pub version_label: String,
    /// Prefill from `odysseus-last-user`, if present.
    pub prefill_user: Option<String>,
}

/// The bootstrap decision: either redirect, or render a configured surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginBootstrap {
    /// `data.authenticated` — `window.location.replace('/')`.
    RedirectToApp,
    /// Render the login form in this state.
    Surface(LoginSurface),
}

/// Choose the login surface from `/api/auth/status`, the version and the
/// stored last user. `login.html:361-383` — a failed status request falls
/// back to plain login mode, never to setup.
#[must_use]
pub fn login_bootstrap(
    status: Option<AuthStatus>,
    version: Option<&str>,
    last_user: Option<&str>,
) -> LoginBootstrap {
    let Some(status) = status else {
        return LoginBootstrap::Surface(LoginSurface {
            mode: LoginMode::Login,
            signup_allowed: false,
            version_label: version_label(version.unwrap_or("")),
            prefill_user: last_user.map(str::to_owned),
        });
    };
    if status.authenticated {
        return LoginBootstrap::RedirectToApp;
    }
    let mode = if status.configured {
        LoginMode::Login
    } else {
        LoginMode::Setup
    };
    LoginBootstrap::Surface(LoginSurface {
        mode,
        signup_allowed: status.signup_enabled,
        version_label: version_label(version.unwrap_or("")),
        prefill_user: last_user.map(str::to_owned),
    })
}

/// `'v' + version`; an empty version leaves the footer blank.
#[must_use]
pub fn version_label(version: &str) -> String {
    if version.is_empty() {
        String::new()
    } else {
        format!("v{version}")
    }
}

/// The visibility and labels controlled by `setMode()` (`login.html:337-360`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoginFields {
    /// Confirm-password row.
    pub confirm: bool,
    /// Remember-me toggle.
    pub remember: bool,
    /// The mode-switch row.
    pub toggle: bool,
    /// Submit button text.
    pub submit_text: &'static str,
    /// The toggle's leading sentence.
    pub toggle_text: &'static str,
    /// The toggle's link text.
    pub toggle_link: &'static str,
    /// The setup note.
    pub note: &'static str,
}

/// `setMode()` in pure form. The toggle row is hidden in setup and in login
/// when sign-up is disabled; remember-me is login-only.
#[must_use]
pub fn login_fields(mode: LoginMode, signup_allowed: bool) -> LoginFields {
    match mode {
        LoginMode::Setup => LoginFields {
            confirm: true,
            remember: false,
            toggle: false,
            submit_text: "Create Admin Account",
            toggle_text: "Don't have an account? ",
            toggle_link: "Sign up",
            note: "First-time setup — create your admin account",
        },
        LoginMode::Signup => LoginFields {
            confirm: true,
            remember: false,
            toggle: true,
            submit_text: "Create Account",
            toggle_text: "Already have an account? ",
            toggle_link: "Sign in",
            note: "",
        },
        LoginMode::Login => LoginFields {
            confirm: false,
            remember: true,
            toggle: signup_allowed,
            submit_text: "Sign In",
            toggle_text: "Don't have an account? ",
            toggle_link: "Sign up",
            note: "",
        },
    }
}

/// The next mode after the toggle link is clicked.
#[must_use]
pub fn toggled_login_mode(mode: LoginMode) -> LoginMode {
    if mode == LoginMode::Login {
        LoginMode::Signup
    } else {
        LoginMode::Login
    }
}

/// Why a setup/sign-up submission is refused, in the source's check order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginValidation {
    /// `login.html:434-438`.
    PasswordMismatch,
    /// `login.html:439-444`, carrying the policy minimum.
    TooShort(usize),
    /// `login.html:445-450`.
    Reserved,
}

/// Validate the account-creation half of the form. Login mode has none of
/// these checks (`login.html:432`); the TOTP step has its own empty-code
/// guard instead.
///
/// # Errors
///
/// Returns the first failed check in source order: mismatched confirmation,
/// a too-short password, then a reserved username.
pub fn validate_new_account(
    mode: LoginMode,
    username: &str,
    password: &str,
    confirm: &str,
    policy: &LoginPolicy,
) -> Result<(), LoginValidation> {
    if !matches!(mode, LoginMode::Setup | LoginMode::Signup) {
        return Ok(());
    }
    if password != confirm {
        return Err(LoginValidation::PasswordMismatch);
    }
    if password.len() < policy.min_length {
        return Err(LoginValidation::TooShort(policy.min_length));
    }
    let lower = username.trim().to_lowercase();
    if policy
        .reserved_usernames
        .iter()
        .any(|name| name.to_lowercase() == lower)
    {
        return Err(LoginValidation::Reserved);
    }
    Ok(())
}

/// The second-factor step of `login.html:424-432,486-510`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TotpStep {
    /// No second factor was requested: finish the login.
    Finish,
    /// `requires_totp` and the input is not in the DOM yet: insert and focus it.
    ShowInput,
    /// The input exists but is empty: focus it and re-enable submit.
    NeedCode,
    /// A code is present: POST it with `remember`.
    Verify,
}

/// Decide the TOTP step. `totp_mode` is the form's `_totpMode` flag and
/// `input_present` mirrors `document.getElementById('totp-input')`.
#[must_use]
pub fn totp_step(
    requires_totp: bool,
    totp_mode: bool,
    input_present: bool,
    code: &str,
) -> TotpStep {
    if totp_mode {
        if code.trim().is_empty() {
            TotpStep::NeedCode
        } else {
            TotpStep::Verify
        }
    } else if requires_totp && !input_present {
        TotpStep::ShowInput
    } else {
        TotpStep::Finish
    }
}

/// The password field state after an eye toggle (`login.html:537-548`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PasswordVisibility {
    /// True means the input type is `text`.
    pub shown: bool,
    /// The button's aria-label.
    pub aria_label: &'static str,
}

/// Toggle show/hide password. The click always refocuses the input.
#[must_use]
pub fn password_visibility(currently_hidden: bool) -> PasswordVisibility {
    if currently_hidden {
        PasswordVisibility {
            shown: true,
            aria_label: "Hide password",
        }
    } else {
        PasswordVisibility {
            shown: false,
            aria_label: "Show password",
        }
    }
}

/// The `odysseus-last-user` write decision from `finishLogin()`
/// (`login.html:465-471`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RememberUser {
    /// Remember the trimmed username.
    Store(String),
    /// Remove the key.
    Forget,
}

/// Remember-me decision. The username is trimmed exactly as the form does.
#[must_use]
pub fn remember_user(remember: bool, username: &str) -> RememberUser {
    if remember {
        RememberUser::Store(username.trim().to_owned())
    } else {
        RememberUser::Forget
    }
}

// ---------------------------------------------------------------------------
// T4315 — prefetch handoff, visualViewport shift, canvas bootstrap
// ---------------------------------------------------------------------------

/// The three session-storage keys written before the post-login redirect.
pub const PREFETCH_SESSIONS_KEY: &str = "ody-prefetch-sessions";
/// See [`PREFETCH_SESSIONS_KEY`].
pub const PREFETCH_FEATURES_KEY: &str = "ody-prefetch-features";
/// Prefetch key consumed once by `appConfig.js` (`appConfig.js:30`).
pub const PREFETCH_SETTINGS_KEY: &str = "ody-prefetch-settings";

/// One of the three parallel fetches in `finishLogin()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefetchKey {
    /// `/api/sessions`.
    Sessions,
    /// `/api/auth/features`.
    Features,
    /// `/api/auth/settings`.
    Settings,
}

impl PrefetchKey {
    /// The sessionStorage key for this payload.
    #[must_use]
    pub const fn storage_key(self) -> &'static str {
        match self {
            Self::Sessions => PREFETCH_SESSIONS_KEY,
            Self::Features => PREFETCH_FEATURES_KEY,
            Self::Settings => PREFETCH_SETTINGS_KEY,
        }
    }
}

/// The three already-serialized responses, in fetch order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchPayloads {
    /// `/api/sessions` body.
    pub sessions: Option<String>,
    /// `/api/auth/features` body.
    pub features: Option<String>,
    /// `/api/auth/settings` body.
    pub settings: Option<String>,
}

/// The write plan handed to the storage caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchHandoff {
    /// Successful payloads to write, in source order.
    pub writes: Vec<(PrefetchKey, String)>,
    /// `ody-session-active` is always removed.
    pub clear_session_active: bool,
    /// `window.location.replace(appUrl('/'))` always runs, even on failure.
    pub redirect_to: &'static str,
}

/// Build the handoff. A failed fetch contributes no write but does not stop
/// the redirect (`.catch(() => {}).finally(...)` in `login.html:478-492`).
#[must_use]
pub fn prefetch_handoff(payloads: PrefetchPayloads) -> PrefetchHandoff {
    let mut writes = Vec::with_capacity(3);
    for (key, value) in [
        (PrefetchKey::Sessions, payloads.sessions),
        (PrefetchKey::Features, payloads.features),
        (PrefetchKey::Settings, payloads.settings),
    ] {
        if let Some(value) = value {
            writes.push((key, value));
        }
    }
    PrefetchHandoff {
        writes,
        clear_session_active: true,
        redirect_to: "/",
    }
}

/// The `visualViewport` resize decision (`login.html:555-568`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardShift {
    /// `body.style.paddingTop`, either `5vh` or empty.
    pub padding_top: &'static str,
    /// Whether the focused input must be scrolled into view.
    pub scroll_focused_input: bool,
}

/// Keyboard shift. The 0.8 ratio is compared without floats:
/// `vvh < wh * 0.8` ⟺ `5 * vvh < 4 * wh`.
#[must_use]
pub fn visual_viewport_shift(viewport_height: u32, inner_height: u32) -> KeyboardShift {
    if 5_u64 * u64::from(viewport_height) < 4_u64 * u64::from(inner_height) {
        KeyboardShift {
            padding_top: "5vh",
            scroll_focused_input: true,
        }
    } else {
        KeyboardShift {
            padding_top: "",
            scroll_focused_input: false,
        }
    }
}

/// A dynamic background needing the deferred `theme.js` canvas import.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasPattern {
    /// `_initSynapse`.
    Synapse,
    /// `_initRain`.
    Rain,
    /// `_initConstellations`.
    Constellations,
    /// `_initPerlinFlow`.
    PerlinFlow,
    /// `_initPetals`.
    Petals,
    /// `_initSparkles`.
    Sparkles,
    /// `_initEmbers`.
    Embers,
}

impl CanvasPattern {
    /// The CSS class suffix used by the bootstrap.
    #[must_use]
    pub const fn class_suffix(self) -> &'static str {
        match self {
            Self::Synapse => "synapse",
            Self::Rain => "rain",
            Self::Constellations => "constellations",
            Self::PerlinFlow => "perlin-flow",
            Self::Petals => "petals",
            Self::Sparkles => "sparkles",
            Self::Embers => "embers",
        }
    }
}

/// The seven login patterns; `perlin-flow` is deliberately excluded as too
/// intense for a login screen (`login.html:89-90`).
pub const LOGIN_BACKGROUND_PATTERNS: [&str; 7] = [
    "dots",
    "synapse",
    "rain",
    "constellations",
    "petals",
    "sparkles",
    "embers",
];

/// The static patterns need no canvas (`theme.js:443`).
pub const STATIC_BACKGROUND_PATTERNS: [&str; 2] = ["none", "dots"];

/// The bootstrap decision for a selected background pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundBootstrap {
    /// Body class added before first paint.
    pub body_class: String,
    /// Dynamic pattern to hand to `applyBgPattern`, if any.
    pub canvas: Option<CanvasPattern>,
}

/// Resolve a pattern name. Unknown names are refused: the bootstrap never
/// paints a class the main app cannot reproduce.
#[must_use]
pub fn login_background_bootstrap(pattern: &str) -> Option<BackgroundBootstrap> {
    if !LOGIN_BACKGROUND_PATTERNS.contains(&pattern) {
        return None;
    }
    let canvas = match pattern {
        "synapse" => Some(CanvasPattern::Synapse),
        "rain" => Some(CanvasPattern::Rain),
        "constellations" => Some(CanvasPattern::Constellations),
        "petals" => Some(CanvasPattern::Petals),
        "sparkles" => Some(CanvasPattern::Sparkles),
        "embers" => Some(CanvasPattern::Embers),
        _ => None,
    };
    Some(BackgroundBootstrap {
        body_class: format!("bg-pattern-{pattern}"),
        canvas,
    })
}

/// Per-theme effect defaults (`login.html:46-59`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectDefaults {
    /// `bgEffectColor`, empty when the theme has no special tint.
    pub color: &'static str,
    /// `bgEffectIntensity`; absent means 1.
    pub intensity: f64,
}

/// The four themes with non-default effect settings (`login.html:57-59`).
pub const LOGIN_EFFECT_DEFAULTS: [(&str, EffectDefaults); 4] = [
    (
        "midnight",
        EffectDefaults {
            color: "#ffffff",
            intensity: 0.5,
        },
    ),
    (
        "organs",
        EffectDefaults {
            color: "#451616",
            intensity: 0.65,
        },
    ),
    (
        "cute",
        EffectDefaults {
            color: "#ff8cb8",
            intensity: 1.0,
        },
    ),
    (
        "terminal",
        EffectDefaults {
            color: "",
            intensity: 0.8,
        },
    ),
];

/// Resolve the effect defaults for a theme name.
#[must_use]
pub fn login_effect_defaults(theme: &str) -> EffectDefaults {
    LOGIN_EFFECT_DEFAULTS
        .iter()
        .find(|(name, _)| *name == theme)
        .map_or(
            EffectDefaults {
                color: "",
                intensity: 1.0,
            },
            |(_, defaults)| *defaults,
        )
}

// ---------------------------------------------------------------------------
// T4316 — closed page-route → panel table
// ---------------------------------------------------------------------------

/// What a deep link opens once wiring completes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteOpener {
    /// The notes pane, promoted to fullscreen with the rail visible.
    Notes,
    /// The calendar modal.
    Calendar,
    /// The cookbook tool button.
    Cookbook,
    /// The email library, snapped fullscreen after a fresh chat.
    Email,
    /// The memory tool button.
    Memory,
    /// The gallery tool button.
    Gallery,
    /// The tasks tool button.
    Tasks,
    /// The session library.
    Library,
    /// The standalone backgrounds sandbox page — no modal at all.
    Backgrounds,
}

/// A resolved deep link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteTarget {
    /// The exact pathname (`app.py:892-949`).
    pub path: &'static str,
    /// The panel id the surface hosts, when it is a modal.
    pub panel: Option<&'static str>,
    /// Which opener to invoke.
    pub opener: RouteOpener,
    /// Only `/email` waits for `/api/sessions` (`startupShell.js:18`).
    pub needs_sessions: bool,
    /// Notes and email collapse the wide sidebar to the icon rail.
    pub collapse_sidebar_to_rail: bool,
    /// Notes and email open fullscreen.
    pub fullscreen: bool,
}

/// The nine deep-link routes. Any other path is refused; there is no
/// permissive fallback that might silently open the wrong panel.
pub const PAGE_ROUTES: [RouteTarget; 9] = [
    RouteTarget {
        path: "/notes",
        panel: Some("notes-panel"),
        opener: RouteOpener::Notes,
        needs_sessions: false,
        collapse_sidebar_to_rail: true,
        fullscreen: true,
    },
    RouteTarget {
        path: "/calendar",
        panel: Some("calendar-modal"),
        opener: RouteOpener::Calendar,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/cookbook",
        panel: Some("cookbook-modal"),
        opener: RouteOpener::Cookbook,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/email",
        panel: Some("email-lib-modal"),
        opener: RouteOpener::Email,
        needs_sessions: true,
        collapse_sidebar_to_rail: true,
        fullscreen: true,
    },
    RouteTarget {
        path: "/memory",
        panel: Some("memory-modal"),
        opener: RouteOpener::Memory,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/gallery",
        panel: Some("gallery-modal"),
        opener: RouteOpener::Gallery,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/tasks",
        panel: Some("tasks-modal"),
        opener: RouteOpener::Tasks,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/library",
        panel: Some("doclib-modal"),
        opener: RouteOpener::Library,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
    RouteTarget {
        path: "/backgrounds",
        panel: None,
        opener: RouteOpener::Backgrounds,
        needs_sessions: false,
        collapse_sidebar_to_rail: false,
        fullscreen: false,
    },
];

/// Resolve a pathname to its route. Matching is exact: Python's route table
/// is case-sensitive and has no wildcard segment.
#[must_use]
pub fn page_route(path: &str) -> Option<&'static RouteTarget> {
    PAGE_ROUTES.iter().find(|route| route.path == path)
}

/// The deferred opener decision from `startupShell.js:104-110`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredRoute {
    /// No route was registered.
    None,
    /// Wiring is done but an `/email` opener still awaits session hydration.
    HoldForSessions,
    /// Fire the opener now.
    Fire(&'static str),
}

/// Decide whether a deferred opener can run.
#[must_use]
pub fn deferred_route(
    path: Option<&str>,
    wiring_done: bool,
    sessions_settled: bool,
) -> DeferredRoute {
    let Some(path) = path else {
        return DeferredRoute::None;
    };
    if !wiring_done {
        return DeferredRoute::None;
    }
    let Some(route) = page_route(path) else {
        return DeferredRoute::None;
    };
    if route.needs_sessions && !sessions_settled {
        return DeferredRoute::HoldForSessions;
    }
    DeferredRoute::Fire(route.path)
}

// ---------------------------------------------------------------------------
// T4317 — sidebar three-state mode and rail sync
// ---------------------------------------------------------------------------

/// The `odysseus-sidebar-mode` key.
pub const SIDEBAR_MODE_KEY: &str = "odysseus-sidebar-mode";
/// The `sidebar-side` key.
pub const SIDEBAR_SIDE_KEY: &str = "sidebar-side";

/// The three states of `sidebar-layout.js:40-89`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarMode {
    /// Wide sidebar visible, rail hidden.
    Full,
    /// Sidebar hidden, rail visible (`ody-sidebar-mini`).
    Mini,
    /// Both hidden (`ody-sidebar-off`).
    Off,
}

impl SidebarMode {
    /// Parse a stored value; anything unknown is `Full`, as in the JS fallback.
    #[must_use]
    pub fn parse(stored: Option<&str>) -> Self {
        match stored {
            Some("mini") => Self::Mini,
            Some("off") => Self::Off,
            _ => Self::Full,
        }
    }

    /// The value written to storage.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Mini => "mini",
            Self::Off => "off",
        }
    }

    /// Whether the wide sidebar is visible.
    #[must_use]
    pub const fn sidebar_visible(self) -> bool {
        matches!(self, Self::Full)
    }

    /// Whether the icon rail is visible.
    #[must_use]
    pub const fn rail_visible(self) -> bool {
        matches!(self, Self::Mini)
    }
}

/// Which edge the sidebar and its rail are pinned to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Left edge.
    Left,
    /// Right edge.
    Right,
}

impl Side {
    /// Parse the strict `left`/`right` storage value.
    #[must_use]
    pub fn parse(stored: Option<&str>) -> Self {
        if stored == Some("right") {
            Self::Right
        } else {
            Self::Left
        }
    }

    /// The stored value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
        }
    }
}

/// The effective hamburger transition. The file comment at
/// `sidebar-layout.js:142` says full → mini → off → full, but the actual
/// desktop handler toggles full↔mini and the mobile handler toggles
/// full↔off; the Rust pins that effective behaviour.
#[must_use]
pub fn hamburger_mode(current: SidebarMode, is_mobile: bool) -> SidebarMode {
    if is_mobile {
        if current == SidebarMode::Full {
            SidebarMode::Off
        } else {
            SidebarMode::Full
        }
    } else if current == SidebarMode::Full {
        SidebarMode::Mini
    } else {
        SidebarMode::Full
    }
}

/// The startup override at `sidebar-layout.js:46-54`: a small viewport still
/// showing the boot loader forces `off` and hides the rail.
#[must_use]
pub fn stored_mode_at_start(stored: Option<&str>, width: u32, loader_present: bool) -> SidebarMode {
    if width < 768 && loader_present {
        SidebarMode::Off
    } else {
        SidebarMode::parse(stored)
    }
}

/// The body/rail classes computed by `syncRailSideCore()`
/// (`sidebar-layout.js:91-126`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RailSync {
    /// `icon-rail.right-side`.
    pub rail_right: bool,
    /// Whether the rail is laid out at all.
    pub rail_displayed: bool,
    /// The body classes to set, in source order; unused slots are `None`.
    pub body_classes: [Option<&'static str>; 4],
    /// The mode re-derived from the classes.
    pub mode: SidebarMode,
}

/// Derive rail state from the DOM booleans the JS reads. `mobile_mini`
/// suppresses the display write because inline styles already own it.
#[must_use]
pub fn rail_sync(
    side: Side,
    sidebar_hidden: bool,
    rail_hidden: bool,
    mobile_mini: bool,
) -> RailSync {
    // A mobile-mini rail is an overlay whose inline styles already own its
    // visibility, so `syncRailSideCore` leaves it displayed without writing.
    let rail_displayed = mobile_mini || (sidebar_hidden && !rail_hidden);
    let mut classes = [None, None, None, None];
    let mut next = 0;
    classes[next] = Some(if side == Side::Right {
        "hamburger-right"
    } else {
        "hamburger-left"
    });
    next += 1;
    if sidebar_hidden && rail_hidden {
        classes[next] = Some("hamburger-only");
        next += 1;
    }
    if sidebar_hidden {
        classes[next] = Some("sidebar-collapsed");
    }
    RailSync {
        rail_right: side == Side::Right,
        rail_displayed,
        body_classes: classes,
        mode: if !sidebar_hidden {
            SidebarMode::Full
        } else if rail_hidden {
            SidebarMode::Off
        } else {
            SidebarMode::Mini
        },
    }
}

// ---------------------------------------------------------------------------
// T4318 — auto-collapse, backdrop, swipes and tool-tap restore
// ---------------------------------------------------------------------------

/// Below this width the sidebar auto-collapses (`sidebar-layout.js:264`).
pub const AUTO_COLLAPSE_WIDTH: u32 = 700;
/// A chat narrower than this triggers auto-collapse (`sidebar-layout.js:265`).
pub const MIN_CHAT_WIDTH: u32 = 380;
/// The mobile breakpoint for backdrop and tool-tap handling.
pub const MOBILE_BREAKPOINT: u32 = 768;
/// Sidebar swipe-to-close distance (`sidebar-layout.js:437`).
pub const SIDEBAR_SWIPE_CLOSE_PX: i32 = 60;
/// Vertical drift that cancels the close swipe.
pub const SIDEBAR_SWIPE_MAX_DRIFT_PX: i32 = 40;
/// Chat swipe-to-open distance (`sidebar-layout.js:550`).
pub const SIDEBAR_SWIPE_OPEN_PX: i32 = 40;

/// The auto-collapse action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCollapse {
    /// No state change.
    Hold,
    /// Add `.hidden` and remember that we did it.
    Collapse,
    /// Remove `.hidden` on a wide viewport after an auto-collapse.
    Restore,
    /// Restore was attempted but the chat is still too narrow: hide again.
    Recollapse,
}

/// Why the sidebar is currently hidden. A manual toggle disables
/// auto-collapse until the next resize; the auto variant can be restored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarVisibility {
    /// Wide sidebar visible.
    Visible,
    /// Hidden by the auto-collapse check.
    HiddenAuto,
    /// Hidden by an explicit hamburger/gesture toggle.
    HiddenManual,
}

/// Auto-collapse decision. A tile-snapped window suppresses the "chat too
/// narrow" trigger (`sidebar-layout.js:272-280`) so snap → narrow → hide →
/// re-clamp cannot loop.
#[must_use]
pub fn auto_collapse(
    viewport_width: u32,
    chat_width: u32,
    visibility: SidebarVisibility,
    tile_snapped: bool,
) -> AutoCollapse {
    if visibility == SidebarVisibility::HiddenManual {
        return AutoCollapse::Hold;
    }
    let sidebar_visible = visibility == SidebarVisibility::Visible;
    let chat_too_narrow = sidebar_visible && !tile_snapped && chat_width < MIN_CHAT_WIDTH;
    if (viewport_width < AUTO_COLLAPSE_WIDTH || chat_too_narrow) && sidebar_visible {
        return AutoCollapse::Collapse;
    }
    if viewport_width >= AUTO_COLLAPSE_WIDTH && visibility == SidebarVisibility::HiddenAuto {
        if chat_width < MIN_CHAT_WIDTH {
            return AutoCollapse::Recollapse;
        }
        return AutoCollapse::Restore;
    }
    AutoCollapse::Hold
}

/// Why a backdrop tap was ignored, or what it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropTap {
    /// Desktop keeps the sidebar open, and a suppressed tap is ignored.
    Ignore,
    /// First tap only hides an open dropdown/submenu.
    CloseDropdowns,
    /// Close the sidebar or mini rail.
    Close,
}

/// Why a backdrop tap may be ignored before it reaches the close logic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropGate {
    /// Mobile, no in-progress interaction: proceed.
    Ready,
    /// Desktop keeps the sidebar open.
    Desktop,
    /// A drop-down action suppressed the close.
    Suppressed,
    /// An inline session rename owns the tap.
    Renaming,
}

/// What the tap landed on, from the backdrop's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropTarget {
    /// Nothing closeable.
    None,
    /// An open session drop-down.
    Dropdown,
    /// An open folder submenu.
    Submenu,
    /// The wide sidebar.
    Sidebar,
    /// The mobile-mini rail overlay.
    Rail,
}

/// Backdrop tap decision (`sidebar-layout.js:365-396`).
#[must_use]
pub fn backdrop_tap(gate: BackdropGate, target: BackdropTarget) -> BackdropTap {
    if gate != BackdropGate::Ready {
        return BackdropTap::Ignore;
    }
    if matches!(target, BackdropTarget::Dropdown | BackdropTarget::Submenu) {
        return BackdropTap::CloseDropdowns;
    }
    if matches!(target, BackdropTarget::Sidebar | BackdropTarget::Rail) {
        BackdropTap::Close
    } else {
        BackdropTap::Ignore
    }
}

/// Whether the backdrop is visibly covering the shell.
#[must_use]
pub fn backdrop_visible(viewport_width: u32, sidebar_visible: bool, rail_mini: bool) -> bool {
    viewport_width < MOBILE_BREAKPOINT && (sidebar_visible || rail_mini)
}

/// Whether a sidebar drag closes it, given the signed horizontal travel and
/// the vertical drift.
#[must_use]
pub fn sidebar_swipe_closes(side: Side, dx: i32, dy: i32) -> bool {
    if dy.abs() > SIDEBAR_SWIPE_MAX_DRIFT_PX {
        return false;
    }
    match side {
        Side::Left => dx < -SIDEBAR_SWIPE_CLOSE_PX,
        Side::Right => dx > SIDEBAR_SWIPE_CLOSE_PX,
    }
}

/// Side selected by the chat swipe-to-open gesture. A leftward finger motion
/// opens the sidebar on the right (`sidebar-layout.js:552-557`).
#[must_use]
pub fn sidebar_swipe_open_side(dx: i32, dy: i32) -> Option<Side> {
    if dx.abs() < SIDEBAR_SWIPE_OPEN_PX || dy.abs() >= dx.abs() {
        return None;
    }
    Some(if dx < 0 { Side::Right } else { Side::Left })
}

/// What a tool-tap does to the sidebar on mobile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolTap {
    /// Desktop or an unrelated target: leave the layout alone.
    Ignore,
    /// Hide the sidebar and/or rail, remembering what was open.
    CloseAndRemember {
        /// Remember that the wide sidebar was open.
        sidebar: bool,
        /// Remember that the mini rail was open.
        rail: bool,
    },
}

/// Tool-tap decision from `sidebar-layout.js:470-506`.
#[must_use]
pub fn tool_tap(
    viewport_width: u32,
    is_tool_button: bool,
    sidebar_visible: bool,
    rail_mini: bool,
) -> ToolTap {
    if viewport_width >= MOBILE_BREAKPOINT || !is_tool_button {
        return ToolTap::Ignore;
    }
    if !sidebar_visible && !rail_mini {
        return ToolTap::Ignore;
    }
    ToolTap::CloseAndRemember {
        sidebar: sidebar_visible,
        rail: rail_mini,
    }
}

/// Restore decision once a tool modal changes class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRestore {
    /// Nothing was remembered, or a tool is still around.
    DropIntent,
    /// Reopen the remembered sidebar and mini rail.
    Restore {
        /// Restore the wide sidebar.
        sidebar: bool,
        /// Restore the mini rail.
        rail: bool,
    },
}

/// What was open when the tool button was tapped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RememberedPanels {
    /// Nothing open; no restore intent.
    None,
    /// The wide sidebar was open.
    Sidebar,
    /// The mobile-mini rail was open.
    Rail,
    /// Both were open.
    Both,
}

impl RememberedPanels {
    /// Whether the wide sidebar must be restored.
    #[must_use]
    pub const fn sidebar(self) -> bool {
        matches!(self, Self::Sidebar | Self::Both)
    }

    /// Whether the mini rail must be restored.
    #[must_use]
    pub const fn rail(self) -> bool {
        matches!(self, Self::Rail | Self::Both)
    }
}

/// A swipe dismissal clears the restore intent; a minimized or docked tool
/// also prevents it (`sidebar-layout.js:511-555`).
#[must_use]
pub fn tool_restore(
    remembered: RememberedPanels,
    any_open_or_minimized: bool,
    any_docked: bool,
    swipe_dismissed: bool,
) -> ToolRestore {
    if remembered == RememberedPanels::None
        || swipe_dismissed
        || any_open_or_minimized
        || any_docked
    {
        return ToolRestore::DropIntent;
    }
    ToolRestore::Restore {
        sidebar: remembered.sidebar(),
        rail: remembered.rail(),
    }
}

// ---------------------------------------------------------------------------
// T4319 — the global Escape cascade
// ---------------------------------------------------------------------------

/// The state read by the Escape arbiter (`ui.js:1211-1329`). All fields are
/// caller-supplied booleans; nothing here inspects the DOM.
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent named observation feeding a documented priority order; a bitfield would obscure that order"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EscapeInput {
    /// A visible tool window under the pointer or last hovered.
    pub hovered_window: bool,
    /// A transient menu registered in `escMenuStack`.
    pub open_menu: bool,
    /// The event target is an input, textarea or contenteditable.
    pub typing_target: bool,
    /// An expanded document-library card.
    pub expanded_doclib_card: bool,
    /// An expanded thinking block.
    pub expanded_thinking: bool,
    /// A `data-thinking-id` header was available to collapse it.
    pub thinking_header: bool,
    /// The gallery editor is open and visible.
    pub gallery_editing: bool,
    /// A settings integration/email-account inner form is open.
    pub settings_inner_form: bool,
    /// A visible top modal exists.
    pub top_modal: bool,
    /// That modal has a close button.
    pub top_modal_close_button: bool,
}

/// The single thing an Escape press acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeAction {
    /// No handler claimed the key.
    Unhandled,
    /// Close the hovered window first.
    CloseHoveredWindow,
    /// Dismiss one menu, LIFO.
    DismissTopMenu,
    /// The typing guard: let the input keep the character.
    LetInputHandle,
    /// Click the expanded card to collapse it.
    CollapseDoclibCard,
    /// Collapse the thinking block via its header when present.
    CollapseThinking {
        /// Whether a header click is available.
        via_header: bool,
    },
    /// Swallow Escape so the editor keeps ownership.
    BlockGalleryEditor,
    /// Hide and empty the inner settings form.
    CloseSettingsForm,
    /// Close the topmost visible modal.
    CloseTopModal {
        /// Whether a close button exists (otherwise add `.hidden`).
        via_button: bool,
    },
}

/// Resolve Escape in the Python order. The hovered window and the LIFO menu
/// both run *before* the typing guard: a search dropdown may own the focused
/// input, so guarding on typing first would strand it open.
#[must_use]
pub fn escape_cascade(input: &EscapeInput) -> EscapeAction {
    if input.hovered_window {
        return EscapeAction::CloseHoveredWindow;
    }
    if input.open_menu {
        return EscapeAction::DismissTopMenu;
    }
    if input.typing_target {
        return EscapeAction::LetInputHandle;
    }
    if input.expanded_doclib_card {
        return EscapeAction::CollapseDoclibCard;
    }
    if input.expanded_thinking {
        return EscapeAction::CollapseThinking {
            via_header: input.thinking_header,
        };
    }
    if input.gallery_editing {
        return EscapeAction::BlockGalleryEditor;
    }
    if input.settings_inner_form {
        return EscapeAction::CloseSettingsForm;
    }
    if input.top_modal {
        return EscapeAction::CloseTopModal {
            via_button: input.top_modal_close_button,
        };
    }
    EscapeAction::Unhandled
}

// ---------------------------------------------------------------------------
// T4320 — LIFO transient-menu registry
// ---------------------------------------------------------------------------

/// A handle returned by [`MenuDismissRegistry::register`]. Calling
/// `unregister` twice, or after a `dismiss_top` popped the entry, is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuHandle(u64);

/// One registered menu. The action is an opaque token the caller maps to its
/// own teardown callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuSlot {
    /// Registration order id.
    pub id: u64,
    /// The teardown token.
    pub action: &'static str,
}

/// The DOM-free registry from `escMenuStack.js:22-63`.
#[derive(Debug, Default)]
pub struct MenuDismissRegistry {
    slots: Vec<MenuSlot>,
    next_id: u64,
}

impl MenuDismissRegistry {
    /// Register a menu's dismiss action and return its idempotent handle.
    pub fn register(&mut self, action: &'static str) -> MenuHandle {
        self.next_id += 1;
        let id = self.next_id;
        self.slots.push(MenuSlot { id, action });
        MenuHandle(id)
    }

    /// Number of open menus.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    /// Whether no menu is registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Dismiss the newest menu. The slot is popped *before* the action is
    /// returned, so a forgotten or throwing teardown cannot wedge the stack.
    pub fn dismiss_top(&mut self) -> Option<&'static str> {
        self.slots.pop().map(|slot| slot.action)
    }

    /// Unregister one menu. False means it was already gone.
    pub fn unregister(&mut self, handle: MenuHandle) -> bool {
        let Some(index) = self.slots.iter().position(|slot| slot.id == handle.0) else {
            return false;
        };
        self.slots.remove(index);
        true
    }

    /// The decision for `dismissOrRemove`: a registered menu must be torn
    /// down through its dismiss action so its Escape entry is released.
    #[must_use]
    pub fn dismiss_or_remove(&self, handle: Option<MenuHandle>) -> MenuRemoval {
        match handle.and_then(|h| self.slots.iter().find(|slot| slot.id == h.0)) {
            Some(slot) => MenuRemoval::UseDismiss(slot.action),
            None => MenuRemoval::RemoveNode,
        }
    }
}

/// What `dismissOrRemove` should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRemoval {
    /// Call this registered dismiss action.
    UseDismiss(&'static str),
    /// No registration: remove the node directly.
    RemoveNode,
}

/// The state of `bindMenuDismiss` (`escMenuStack.js:79-102`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MenuBinding {
    /// The registered handle.
    pub handle: MenuHandle,
    /// Idempotent close flag.
    pub done: bool,
    /// Whether the deferred outside-click listener has been attached.
    pub outside_attached: bool,
}

/// Decide whether an outside click closes the menu. The listener is only
/// attached after the opening tick, but the decision itself is pure.
#[must_use]
pub fn menu_outside_click(binding: &MenuBinding, is_outside: bool) -> bool {
    !binding.done && binding.outside_attached && is_outside
}

/// Deferred listener attachment: skip it when `close()` already ran in this
/// tick, so an instant Escape never leaves a dangling listener.
#[must_use]
pub fn menu_deferred_attach(binding: &MenuBinding) -> bool {
    !binding.done && !binding.outside_attached
}

/// Close a bound menu once, releasing its registry entry.
pub fn menu_binding_close(
    registry: &mut MenuDismissRegistry,
    binding: &mut MenuBinding,
) -> Option<&'static str> {
    if binding.done {
        return None;
    }
    binding.done = true;
    binding.outside_attached = false;
    let action = match registry.dismiss_or_remove(Some(binding.handle)) {
        MenuRemoval::UseDismiss(action) => Some(action),
        MenuRemoval::RemoveNode => None,
    };
    registry.unregister(binding.handle);
    action
}

/// Bind an action to both the Escape stack and (later) outside-click.
pub fn bind_menu_dismiss(registry: &mut MenuDismissRegistry, action: &'static str) -> MenuBinding {
    let handle = registry.register(action);
    MenuBinding {
        handle,
        done: false,
        outside_attached: false,
    }
}

// ---------------------------------------------------------------------------
// T4321 — modal lifecycle and monotonic z order
// ---------------------------------------------------------------------------

/// The lifecycle states of a registered tool modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalPhase {
    /// Not registered; a click must build it fresh.
    Unregistered,
    /// Visible.
    Open,
    /// Hidden with JS state preserved; a dock chip exists.
    Minimized,
}

/// The per-modal state held by `modalManager.js`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModalEntry {
    /// Current phase.
    pub phase: ModalPhase,
    /// Edge dock suspended on minimize, remembered on close.
    pub dock_suspended: Option<Side>,
    /// Height captured before minimizing.
    pub restore_min_height: Option<u32>,
}

/// `odysseus:modal-opened` detail (`modalManager.js:77-83`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModalOpenedEvent {
    /// The modal id.
    pub id: &'static str,
    /// The z-index assigned by `bring_toFront`.
    pub z: u32,
}

/// The initial bring-to-front counter (`modalManager.js:59`: `let _modalTopZ = 300`).
pub const MODAL_TOP_Z_FLOOR: u32 = 300;

/// The minimal modal registry. Rendering and the actual `closeFn` stay in the
/// component; the registry owns only the state transition decisions.
#[derive(Debug)]
pub struct ModalRegistry {
    entries: BTreeMap<String, ModalEntry>,
    top_z: u32,
}

impl Default for ModalRegistry {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            top_z: MODAL_TOP_Z_FLOOR,
        }
    }
}

/// Whether a close should remember the dock side (`modalManager.js:1314-1320`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DockPersistence {
    /// Re-apply this side on the next open.
    Remember(Side),
    /// Drop the remembered dock.
    Forget,
}

/// Dock persistence decision: only a minimized, suspended window is
/// remembered; an open or undocked close forgets it.
#[must_use]
pub fn dock_persistence(phase: ModalPhase, suspended: Option<Side>) -> DockPersistence {
    if phase == ModalPhase::Minimized {
        suspended.map_or(DockPersistence::Forget, DockPersistence::Remember)
    } else {
        DockPersistence::Forget
    }
}

impl ModalRegistry {
    /// Register a modal, idempotently. Re-registering does not reset a
    /// minimized state.
    pub fn register(&mut self, id: &str) -> bool {
        if self.entries.contains_key(id) {
            return false;
        }
        self.entries.insert(
            id.to_owned(),
            ModalEntry {
                phase: ModalPhase::Open,
                dock_suspended: None,
                restore_min_height: None,
            },
        );
        true
    }

    /// The current phase of a modal.
    #[must_use]
    pub fn phase(&self, id: &str) -> ModalPhase {
        self.entries
            .get(id)
            .map_or(ModalPhase::Unregistered, |entry| entry.phase)
    }

    /// Minimize a registered modal. False means it was not registered.
    pub fn minimize(&mut self, id: &str, height: Option<u32>, suspended: Option<Side>) -> bool {
        let Some(entry) = self.entries.get_mut(id) else {
            return false;
        };
        entry.phase = ModalPhase::Minimized;
        entry.restore_min_height = height;
        entry.dock_suspended = suspended;
        true
    }

    /// Restore a minimized modal. False when unknown or already open.
    pub fn restore(&mut self, id: &str) -> bool {
        let Some(entry) = self.entries.get_mut(id) else {
            return false;
        };
        if entry.phase != ModalPhase::Minimized {
            return false;
        }
        entry.phase = ModalPhase::Open;
        true
    }

    /// Close and unregister. Returns whether the dock side must be persisted.
    pub fn close(&mut self, id: &str) -> Option<DockPersistence> {
        let entry = self.entries.remove(id)?;
        Some(dock_persistence(entry.phase, entry.dock_suspended))
    }

    /// The monotonic bring-to-front counter (`modalManager.js:59-71`).
    #[must_use]
    pub fn top_z(&self) -> u32 {
        self.top_z
    }

    /// Compute and record the new z. `current` is the modal's computed
    /// z-index and `live_top` the highest z of other visible tool windows.
    pub fn bring_to_front(&mut self, current: Option<u32>, live_top: u32) -> u32 {
        let top = self.top_z.max(live_top);
        let z = current.filter(|z| *z > top).unwrap_or_else(|| top + 1);
        self.top_z = self.top_z.max(z);
        self.top_z
    }
}

/// Build the opened event after a bring-to-front.
#[must_use]
pub fn modal_opened_event(id: &'static str, z: u32) -> ModalOpenedEvent {
    ModalOpenedEvent { id, z }
}

// ---------------------------------------------------------------------------
// T4322 — dock keys, auto-wire table and swipe-down allowlist
// ---------------------------------------------------------------------------

/// The mobile dock snapshot key.
pub const MOBILE_DOCK_STATE_KEY: &str = "odysseus.mobileDockState.v1";
/// Prefix of the per-modal remembered-dock key.
pub const REMEMBERED_DOCK_PREFIX: &str = "odysseus-modal-remembered-dock-";
/// Prefix of the per-modal per-side edge-width key.
pub const EDGE_DOCK_WIDTH_PREFIX: &str = "odysseus-edge-dock-width";
/// Default edge-dock width band from `modalSnap.js:61-62`.
pub const DOCK_WIDTH_MAX: u32 = 640;
/// See [`DOCK_WIDTH_MAX`].
pub const DOCK_WIDTH_MIN: u32 = 420;
/// Minimum chat width used by the clamp (`modalSnap.js:22`).
pub const DOCK_MIN_CHAT_WIDTH: u32 = 380;
/// The narrow-viewport dock minimum (`modalSnap.js:90`).
pub const NARROW_DOCK_MIN_WIDTH: u32 = 280;

/// The `odysseus-modal-remembered-dock-<id>` key for a modal.
#[must_use]
pub fn remembered_dock_key(id: &str) -> String {
    format!("{REMEMBERED_DOCK_PREFIX}{id}")
}

/// The `odysseus-edge-dock-width:<side>:<id>` key.
#[must_use]
pub fn edge_dock_width_key(side: Side, id: &str) -> String {
    format!("{EDGE_DOCK_WIDTH_PREFIX}:{}:{id}", side.as_str())
}

/// Parse a remembered dock value; invalid values are ignored.
#[must_use]
pub fn parse_remembered_dock(raw: Option<&str>) -> Option<Side> {
    match raw {
        Some("left") => Some(Side::Left),
        Some("right") => Some(Side::Right),
        _ => None,
    }
}

/// A free-floating dock position.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DockPoint {
    /// Viewport x.
    pub left: f64,
    /// Viewport y.
    pub top: f64,
}

/// The parsed, clamped dock snapshot.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct DockState {
    /// The dock-pad position, or the CSS default.
    #[serde(rename = "dockPos")]
    pub dock_pos: Option<DockPoint>,
    /// Free-floating chip positions by modal id.
    pub chips: BTreeMap<String, DockPoint>,
}

/// Read a dock snapshot, clamping every coordinate into the current viewport
/// and tolerating corrupt JSON (`modalManager.js:198-240`).
#[must_use]
pub fn read_dock_state(raw: Option<&str>, width: u32, height: u32) -> DockState {
    let Some(raw) = raw else {
        return DockState::default();
    };
    let Ok(stored) = serde_json::from_str::<serde_json::Value>(raw) else {
        return DockState::default();
    };
    let point = |value: &serde_json::Value| -> Option<DockPoint> {
        let left = value.get("left")?.as_f64()?;
        let top = value.get("top")?.as_f64()?;
        (left.is_finite() && top.is_finite()).then_some(DockPoint { left, top })
    };
    let chip_max_x = f64::from(width.saturating_sub(44)).max(4.0);
    let chip_max_y = f64::from(height.saturating_sub(44)).max(4.0);
    // Skip each malformed chip independently: a single bad entry must not
    // discard every valid position, which is what the JS `for` loop does.
    let chips = stored
        .get("chips")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flat_map(serde_json::Map::iter)
        .filter_map(|(id, value)| {
            let pos = point(value)?;
            Some((
                id.clone(),
                DockPoint {
                    left: pos.left.clamp(4.0, chip_max_x),
                    top: pos.top.clamp(4.0, chip_max_y),
                },
            ))
        })
        .collect();
    let legacy = stored
        .get("dockLeft")
        .and_then(serde_json::Value::as_str)
        .zip(stored.get("dockTop").and_then(serde_json::Value::as_str))
        .and_then(|(left, top)| {
            let left = left.parse::<f64>().ok()?;
            let top = top.parse::<f64>().ok()?;
            (left.is_finite() && top.is_finite()).then_some(DockPoint { left, top })
        });
    let max_x = f64::from(width.saturating_sub(60)).max(8.0);
    let max_y = f64::from(height.saturating_sub(40)).max(8.0);
    let dock_pos = stored
        .get("dockPos")
        .and_then(point)
        .or(legacy)
        .map(|pos| DockPoint {
            left: pos.left.clamp(8.0, max_x),
            top: pos.top.clamp(8.0, max_y),
        });
    DockState { dock_pos, chips }
}

/// Serialize a dock snapshot. The emitted key order matches the JS object.
#[must_use]
pub fn dock_state_json(state: &DockState) -> String {
    serde_json::to_string(state).unwrap_or_else(|_| "{}".to_owned())
}

/// A modal's rail/sidebar button ids for lazy auto-registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoWire {
    /// The modal id.
    pub modal_id: &'static str,
    /// Icon-rail button, if any.
    pub rail: Option<&'static str>,
    /// Sidebar tool button, if any.
    pub sidebar: Option<&'static str>,
}

/// The auto-wire map from `modalManager.js:1404-1421`. The task text says
/// "13-entry", but the source has 14 keys (`custom-preset-modal` is the
/// fourteenth); porting all 14 keeps every swipe-dismissable tool wired.
pub const AUTO_WIRE: [AutoWire; 14] = [
    AutoWire {
        modal_id: "cookbook-modal",
        rail: Some("rail-cookbook"),
        sidebar: Some("tool-cookbook-btn"),
    },
    AutoWire {
        modal_id: "calendar-modal",
        rail: Some("rail-calendar"),
        sidebar: Some("tool-calendar-btn"),
    },
    AutoWire {
        modal_id: "gallery-modal",
        rail: Some("rail-gallery"),
        sidebar: Some("tool-gallery-btn"),
    },
    AutoWire {
        modal_id: "tasks-modal",
        rail: Some("rail-tasks"),
        sidebar: Some("tool-tasks-btn"),
    },
    AutoWire {
        modal_id: "doclib-modal",
        rail: Some("rail-archive"),
        sidebar: Some("tool-library-btn"),
    },
    AutoWire {
        modal_id: "memory-modal",
        rail: None,
        sidebar: Some("tool-memory-btn"),
    },
    AutoWire {
        modal_id: "notes-panel",
        rail: Some("rail-notes"),
        sidebar: Some("tool-notes-btn"),
    },
    AutoWire {
        // Email has its own unread dot; a second badge would double up.
        modal_id: "email-lib-modal",
        rail: None,
        sidebar: None,
    },
    AutoWire {
        modal_id: "research-overlay",
        rail: Some("rail-research"),
        sidebar: Some("tool-research-btn"),
    },
    AutoWire {
        modal_id: "theme-modal",
        rail: None,
        sidebar: Some("tool-theme-btn"),
    },
    AutoWire {
        modal_id: "settings-modal",
        rail: None,
        sidebar: Some("tool-settings-btn"),
    },
    AutoWire {
        modal_id: "compare-model-overlay",
        rail: Some("rail-compare"),
        sidebar: Some("tool-compare-btn"),
    },
    AutoWire {
        modal_id: "ge-shortcuts-modal",
        rail: None,
        sidebar: None,
    },
    AutoWire {
        modal_id: "custom-preset-modal",
        rail: None,
        sidebar: None,
    },
];

/// Look up an auto-wire entry by modal id.
#[must_use]
pub fn auto_wire(id: &str) -> Option<&'static AutoWire> {
    AUTO_WIRE.iter().find(|wire| wire.modal_id == id)
}

/// The ids that survive a swipe-down as dock chips (`modalManager.js:1472`).
pub const SWIPE_DOWN_MINIMIZES: [&str; 3] = ["cookbook-modal", "calendar-modal", "email-lib-modal"];
/// Dynamic per-email reader tabs also survive a swipe-down.
pub const SWIPE_DOWN_PREFIXES: [&str; 1] = ["email-reader-"];

/// Whether a swipe-down minimizes rather than closes the tool.
#[must_use]
pub fn swipe_down_minimizes(id: &str) -> bool {
    SWIPE_DOWN_MINIMIZES.contains(&id)
        || SWIPE_DOWN_PREFIXES
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

/// Default edge-dock width: 38% of the viewport in a 420–640 band.
#[must_use]
pub fn default_dock_width(viewport_width: u32) -> u32 {
    let target = u64::from(viewport_width) * 38 / 100;
    let target = u32::try_from(target.min(u64::from(DOCK_WIDTH_MAX))).unwrap_or(DOCK_WIDTH_MAX);
    target.clamp(DOCK_WIDTH_MIN, DOCK_WIDTH_MAX)
}

/// The minimum dock width for the current viewport.
#[must_use]
pub fn min_dock_width(viewport_width: u32) -> u32 {
    if viewport_width < 900 {
        NARROW_DOCK_MIN_WIDTH
    } else {
        320
    }
}

/// Clamp a stored right-dock width against the nav, left dock and chat floor.
#[must_use]
pub fn clamp_right_dock_width(
    requested: u32,
    viewport_width: u32,
    nav_right: u32,
    left_dock_width: u32,
) -> u32 {
    let available = viewport_width
        .saturating_sub(nav_right)
        .saturating_sub(left_dock_width);
    let max_by_chat = available.saturating_sub(DOCK_MIN_CHAT_WIDTH);
    let wide = u64::from(viewport_width) * 82 / 100;
    let max = max_by_chat.min(u32::try_from(wide).unwrap_or(u32::MAX));
    let floor = min_dock_width(viewport_width).min(max.max(220));
    requested.clamp(floor, max.max(floor))
}

// ---------------------------------------------------------------------------
// T4323 — toasts, styled dialogs and Space activation
// ---------------------------------------------------------------------------

/// Plain `showToast('x')` duration (`ui.js:301`).
pub const TOAST_DEFAULT_MS: u32 = 1200;
/// `showToast(msg, opts)` duration (`ui.js:305`).
pub const TOAST_OPTIONS_DEFAULT_MS: u32 = 5000;
/// `showError` duration (`ui.js:445`).
pub const TOAST_ERROR_MS: u32 = 6000;
/// Horizontal swipe that dismisses a toast (`ui.js:243`).
pub const TOAST_DISMISS_PX: f64 = 70.0;
/// The keyboard breakpoint for the Ctrl-Z hint (`ui.js:354`).
pub const TOAST_HINT_MIN_WIDTH: u32 = 769;

/// The leading icon of a toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastIcon {
    /// Checkmark.
    Check,
    /// Whirlpool spinner.
    Spinner,
}

/// The toast call shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// A plain message or an explicit numeric duration.
    Plain(Option<u32>),
    /// The options-object form.
    Options {
        /// Overrides [`TOAST_OPTIONS_DEFAULT_MS`].
        duration: Option<u32>,
        /// Whether an action button is present.
        action: bool,
        /// Whether a Ctrl-Z-style hint was supplied.
        hint: bool,
        /// Leading icon.
        icon: Option<ToastIcon>,
    },
    /// `showError`.
    Error,
}

/// The resolved toast decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastDecision {
    /// Auto-hide timer in milliseconds.
    pub duration_ms: u32,
    /// The hint is desktop-only.
    pub show_hint: bool,
    /// Action toasts intercept clicks at the top-right.
    pub pointer_events_auto: bool,
    /// Leading icon.
    pub icon: Option<ToastIcon>,
    /// Error styling.
    pub error: bool,
}

/// Resolve a toast's duration, hint visibility and pass-through state.
#[must_use]
pub fn toast_decision(kind: &ToastKind, viewport_width: u32) -> ToastDecision {
    match *kind {
        ToastKind::Plain(duration) => ToastDecision {
            duration_ms: duration.unwrap_or(TOAST_DEFAULT_MS),
            show_hint: false,
            pointer_events_auto: false,
            icon: None,
            error: false,
        },
        ToastKind::Options {
            duration,
            action,
            hint,
            icon,
        } => ToastDecision {
            duration_ms: duration.unwrap_or(TOAST_OPTIONS_DEFAULT_MS),
            show_hint: action && hint && viewport_width >= TOAST_HINT_MIN_WIDTH,
            pointer_events_auto: action,
            icon,
            error: false,
        },
        ToastKind::Error => ToastDecision {
            duration_ms: TOAST_ERROR_MS,
            show_hint: false,
            pointer_events_auto: false,
            icon: None,
            error: true,
        },
    }
}

/// Toast opacity while dragged (`ui.js:263`): `max(0.2, 1 - |dx|/200)`.
#[must_use]
pub fn toast_opacity(dx: f64) -> f64 {
    (1.0 - dx.abs() / 200.0).max(0.2)
}

/// The end-of-swipe decision (`ui.js:268-286`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastSwipe {
    /// Fling right off screen.
    DismissRight,
    /// Fling left off screen.
    DismissLeft,
    /// Return to rest.
    SnapBack,
}

/// Decide the toast fling.
#[must_use]
pub fn toast_swipe_end(dx: f64) -> ToastSwipe {
    if dx > TOAST_DISMISS_PX {
        ToastSwipe::DismissRight
    } else if dx < -TOAST_DISMISS_PX {
        ToastSwipe::DismissLeft
    } else {
        ToastSwipe::SnapBack
    }
}

/// A key delivered to a styled dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogKey {
    /// Move focus between fields.
    Tab {
        /// Shift+Tab reverses the cycle.
        shift: bool,
    },
    /// Left arrow in a confirm dialog.
    ArrowLeft,
    /// Right arrow in a confirm dialog.
    ArrowRight,
    /// Enter in the prompt input.
    Enter,
    /// Escape cancels any styled dialog.
    Escape,
    /// Other keys do nothing.
    Other,
}

/// The dialog's result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogResult {
    /// OK.
    Confirm,
    /// Cancel, backdrop or Escape.
    Cancel,
    /// The third confirm button.
    Alternate,
    /// The trimmed prompt text, or `None` on cancel.
    Prompt(Option<String>),
}

/// The action a styled dialog takes for one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAction {
    /// No-op, let the key through.
    Ignore,
    /// Focus this index in the field order; `None` for an empty field list.
    Focus(Option<usize>),
    /// Resolve the dialog with this result.
    Resolve(DialogResult),
}

/// Move through a focus cycle, wrapping at both ends.
#[must_use]
pub fn focus_cycle(current: Option<usize>, len: usize, shift: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let index = current.map_or(if shift { len - 1 } else { 0 }, |i| {
        if shift {
            if i == 0 { len - 1 } else { i - 1 }
        } else {
            i.saturating_add(1) % len
        }
    });
    Some(index)
}

/// The confirm focus order (`ui.js:616,638`): Cancel, optional Alt, OK.
#[must_use]
pub fn confirm_focus_order(has_alternate: bool) -> &'static [&'static str] {
    if has_alternate {
        &["cancel", "alternate", "ok"]
    } else {
        &["cancel", "ok"]
    }
}

/// Resolve a confirm key. Arrow keys and Tab both wrap within the field
/// order; Escape and backdrop clicks resolve to cancel.
#[must_use]
pub fn styled_confirm_key(
    key: DialogKey,
    has_alternate: bool,
    focus: Option<usize>,
) -> DialogAction {
    let fields = confirm_focus_order(has_alternate);
    match key {
        DialogKey::Tab { shift } => DialogAction::Focus(focus_cycle(focus, fields.len(), shift)),
        DialogKey::ArrowLeft => DialogAction::Focus(focus_cycle(focus, fields.len(), true)),
        DialogKey::ArrowRight => DialogAction::Focus(focus_cycle(focus, fields.len(), false)),
        DialogKey::Escape => DialogAction::Resolve(DialogResult::Cancel),
        DialogKey::Enter | DialogKey::Other => DialogAction::Ignore,
    }
}

/// The prompt focus order is input → Cancel → OK (`ui.js:739`).
pub const PROMPT_FIELDS: [&str; 3] = ["input", "cancel", "ok"];

/// Resolve a prompt key. Enter submits the input regardless of focus;
/// Tab traps inside the three fields.
#[must_use]
pub fn styled_prompt_key(key: DialogKey, focus: Option<usize>) -> DialogAction {
    match key {
        DialogKey::Tab { shift } => {
            DialogAction::Focus(focus_cycle(focus, PROMPT_FIELDS.len(), shift))
        }
        DialogKey::Escape => DialogAction::Resolve(DialogResult::Cancel),
        DialogKey::Enter => DialogAction::Resolve(DialogResult::Confirm),
        DialogKey::ArrowLeft | DialogKey::ArrowRight | DialogKey::Other => DialogAction::Ignore,
    }
}

/// Trim the prompt value on OK; cancel returns `None` (`ui.js:723`).
#[must_use]
pub fn prompt_value(confirmed: bool, value: &str) -> DialogResult {
    if confirmed {
        DialogResult::Prompt(Some(value.trim().to_owned()))
    } else {
        DialogResult::Prompt(None)
    }
}

/// The ten card selectors that respond to Space (`ui.js:30-41`).
pub const SPACE_CARD_SELECTORS: [&str; 10] = [
    "#email-lib-modal .doclib-card",
    "#doclib-modal .doclib-card",
    "#doclib-modal .doclib-chat-row",
    "#memory-modal .doclib-card",
    "#tasks-modal .task-card",
    "#tasks-modal .task-log-row",
    "#research-overlay [data-job-id]",
    "#cookbook-modal .doclib-card",
    ".email-reader-tab-modal .doclib-card",
    ".email-window-modal .doclib-card",
];

/// Elements where Space must keep its native meaning (`ui.js:43-56`).
pub const SPACE_BLOCKED_SELECTORS: [&str; 10] = [
    "button",
    "a",
    "input",
    "textarea",
    "select",
    "[contenteditable=\"true\"]",
    "[contenteditable=\"\"]",
    ".recipient-chip",
    ".doclib-card-dropdown",
    ".email-card-dropdown",
];

/// The hovered Space target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceTarget {
    /// A card; the flag marks a task card with a title row.
    Card {
        /// `#tasks-modal .task-card` uses its title row.
        task_card: bool,
    },
    /// A minimized dock chip.
    DockChip,
    /// A visible tool window.
    Window,
    /// Nothing hovered.
    None,
}

/// The Space action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceAction {
    /// Let Space scroll/press natively.
    Ignore,
    /// Click the hovered card.
    ActivateCard {
        /// Click the task title row instead of the card itself.
        via_title_row: bool,
    },
    /// Restore a minimized tool from its chip.
    RestoreChip,
    /// Minimize the hovered tool window.
    MinimizeWindow,
}

/// Space activation order: card, then dock chip, then window
/// (`ui.js:194-215`); a blocked target always yields to the browser.
#[must_use]
pub fn space_action(target: SpaceTarget, blocked: bool) -> SpaceAction {
    if blocked {
        return SpaceAction::Ignore;
    }
    match target {
        SpaceTarget::Card { task_card } => SpaceAction::ActivateCard {
            via_title_row: task_card,
        },
        SpaceTarget::DockChip => SpaceAction::RestoreChip,
        SpaceTarget::Window => SpaceAction::MinimizeWindow,
        SpaceTarget::None => SpaceAction::Ignore,
    }
}

// ---------------------------------------------------------------------------
// T4324 — sheet swipe, keyboard scroll, backdrop and z promotion
// ---------------------------------------------------------------------------

/// Distance that dismisses a bottom sheet (`ui.js:880`).
pub const SHEET_DISMISS_PX: i32 = 50;
/// Flick velocity in px/ms (`ui.js:881`).
pub const SHEET_VELOCITY_THRESHOLD: f64 = 0.3;
/// Resistance when dragging above the origin (`ui.js:882`).
pub const SHEET_RUBBER_RESISTANCE: f64 = 0.35;
/// Minimum travel for a velocity-only dismissal (`ui.js:1035`).
pub const SHEET_FLICK_MIN_PX: i32 = 20;
/// Horizontal travel that cancels the vertical gesture (`ui.js:994`).
pub const SHEET_CANCEL_X_PX: i32 = 40;
/// Minimum animation speed in px/ms (`ui.js:1043`).
pub const SHEET_MIN_SPEED: f64 = 0.8;
/// The z-index floor for the `MutationObserver` promoter (`ui.js:1161`).
pub const MODAL_PROMOTION_FLOOR: u32 = 1000;

/// Exponential moving average of the drag velocity (`ui.js:1025-1029`).
#[must_use]
pub fn smoothed_velocity(previous: f64, delta_px: i32, dt_ms: f64) -> f64 {
    if dt_ms <= 0.0 {
        return previous;
    }
    let instant = f64::from(delta_px) / dt_ms;
    previous * 0.6 + instant * 0.4
}

/// Whether releasing the sheet dismisses it.
#[must_use]
pub fn sheet_dismisses(dy: i32, velocity: f64) -> bool {
    dy > SHEET_DISMISS_PX || (dy > SHEET_FLICK_MIN_PX && velocity > SHEET_VELOCITY_THRESHOLD)
}

/// The drag transform: direct below, rubber-banded above the origin.
#[must_use]
pub fn sheet_transform(dy: i32) -> f64 {
    if dy > 0 {
        f64::from(dy)
    } else {
        f64::from(dy) * SHEET_RUBBER_RESISTANCE
    }
}

/// Cancel the gesture for horizontal scrolling, a scrollable child, or a
/// content scroll that should stay native (`ui.js:992-1018`).
#[must_use]
pub fn sheet_cancel(
    dx: i32,
    dy: i32,
    scrollable_child: bool,
    content_scrollable: bool,
    content_scroll_top: i32,
) -> bool {
    let horizontal = dx > SHEET_CANCEL_X_PX && dx > dy.abs() * 2;
    let child = dy.abs() > 8 && scrollable_child;
    let upward_scroll = dy < 0 && content_scrollable;
    let downward_scroll = dy > 0 && content_scroll_top > 0;
    horizontal || child || upward_scroll || downward_scroll
}

/// Exit animation duration in ms, clamped to 120–300 (`ui.js:1041-1045`).
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "remaining_px is clamped non-negative and speed has a positive floor, so the rounded quotient is a bounded positive value"
)]
#[must_use]
pub fn sheet_exit_ms(remaining_px: i32, velocity: f64) -> u32 {
    let speed = velocity.abs().max(SHEET_MIN_SPEED);
    let duration = (f64::from(remaining_px.max(0)) / speed).round() as u32;
    duration.clamp(120, 300)
}

/// Input types that do not summon a virtual keyboard (`ui.js:1182-1188`).
pub const NON_KEYBOARD_INPUT_TYPES: [&str; 8] = [
    "button", "submit", "reset", "checkbox", "radio", "range", "color", "file",
];

/// Whether focusing this element can summon the keyboard.
#[must_use]
pub fn keyboard_input(tag: &str, input_type: &str) -> bool {
    match tag {
        "INPUT" => {
            let lowered = input_type.to_ascii_lowercase();
            let kind = if input_type.is_empty() {
                "text"
            } else {
                lowered.as_str()
            };
            !NON_KEYBOARD_INPUT_TYPES.contains(&kind)
        }
        // The caller has already checked `isContentEditable` for DIVs.
        "TEXTAREA" | "DIV" => true,
        _ => false,
    }
}

/// Whether a focused input needs the 300 ms keyboard scroll. The comfort
/// margin is 24 px (`ui.js:1210-1216`).
#[must_use]
pub fn keyboard_scroll_needed(top: f64, bottom: f64, viewport_height: f64) -> bool {
    let margin = 24.0;
    !(top >= margin && bottom <= viewport_height - margin)
}

/// Delegated modal-backdrop close (`ui.js:1110-1131`). Synthetic events
/// following an in-content touch are suppressed, as are hidden modals.
#[must_use]
pub fn backdrop_closes(touch_inside_modal: bool, is_modal_node: bool, hidden: bool) -> bool {
    !touch_inside_modal && is_modal_node && !hidden
}

/// Re-entry-safe z promotion (`ui.js:1161-1181`). `None` means the element
/// is already pinned and the `MutationObserver` must not write again.
#[must_use]
pub fn promotion_z(current: Option<u32>, counter: u32, other_top: u32) -> Option<u32> {
    let current = current.unwrap_or(0);
    if current == counter && current > other_top {
        return None;
    }
    let top = counter.max(other_top);
    let z = if current > top { current } else { top + 1 };
    (z != current).then_some(z)
}

// ---------------------------------------------------------------------------
// T4325 — tile zones, portal z floor, edge-dock widths, email/doc split
// ---------------------------------------------------------------------------

/// How close to an edge a drag must be (`tileManager.js:23`).
pub const EDGE_THRESHOLD_PX: f64 = 24.0;
/// The top strip that maximizes rather than fullscreens (`tileManager.js:24`).
pub const TOP_FULL_STRIP_PX: f64 = 8.0;

/// The six snap zones, in the priority order of `_zoneForPointer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapZone {
    /// Covers the whole viewport, including the sidebar.
    Fullscreen,
    /// Fills the safe area next to the navigation.
    Maximize,
    /// Top half of the safe area.
    TopHalf,
    /// Left half of the safe area.
    LeftHalf,
    /// Right half of the safe area.
    RightHalf,
    /// Bottom half of the safe area.
    BottomHalf,
}

impl SnapZone {
    /// The value stored in `data-_tile-zone`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fullscreen => "fullscreen",
            Self::Maximize => "maximize",
            Self::TopHalf => "top-half",
            Self::LeftHalf => "left-half",
            Self::RightHalf => "right-half",
            Self::BottomHalf => "bottom-half",
        }
    }
}

/// A safe rectangle derived from the viewport and navigation strips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SafeRect {
    /// Left edge, usually after the sidebar/rail.
    pub left: u32,
    /// Top edge.
    pub top: u32,
    /// Right edge.
    pub right: u32,
    /// Bottom edge.
    pub bottom: u32,
}

/// The rectangle a snapped window takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZoneRect {
    /// Left coordinate.
    pub left: u32,
    /// Top coordinate.
    pub top: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// A resolved snap zone and its ghost rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapTarget {
    /// The zone name.
    pub zone: SnapZone,
    /// The ghost preview rectangle.
    pub rect: ZoneRect,
}

/// Resolve a pointer position into a snap zone. `y <= 0` is the over-the-top
/// fullscreen gesture; the 8 px strip below it maximizes into the safe area.
#[must_use]
pub fn snap_zone_at(
    x: i32,
    y: i32,
    safe: SafeRect,
    viewport_width: u32,
    viewport_height: u32,
) -> Option<SnapTarget> {
    let half_w = safe.right.saturating_sub(safe.left) / 2;
    let half_h = safe.bottom.saturating_sub(safe.top) / 2;
    let width = safe.right.saturating_sub(safe.left);
    let height = safe.bottom.saturating_sub(safe.top);
    let target = |zone, rect: ZoneRect| SnapTarget { zone, rect };
    if y <= 0 {
        return Some(target(
            SnapZone::Fullscreen,
            ZoneRect {
                left: 0,
                top: 0,
                width: viewport_width,
                height: viewport_height,
            },
        ));
    }
    let y = f64::from(y);
    let x = f64::from(x);
    let safe_top = f64::from(safe.top);
    if y <= safe_top + TOP_FULL_STRIP_PX {
        return Some(target(
            SnapZone::Maximize,
            ZoneRect {
                left: safe.left,
                top: safe.top,
                width,
                height,
            },
        ));
    }
    if y <= safe_top + EDGE_THRESHOLD_PX {
        return Some(target(
            SnapZone::TopHalf,
            ZoneRect {
                left: safe.left,
                top: safe.top,
                width,
                height: half_h,
            },
        ));
    }
    if x <= f64::from(safe.left) + EDGE_THRESHOLD_PX {
        return Some(target(
            SnapZone::LeftHalf,
            ZoneRect {
                left: safe.left,
                top: safe.top,
                width: half_w,
                height,
            },
        ));
    }
    if x >= f64::from(safe.right) - EDGE_THRESHOLD_PX {
        return Some(target(
            SnapZone::RightHalf,
            ZoneRect {
                left: safe.left + half_w,
                top: safe.top,
                width: width - half_w,
                height,
            },
        ));
    }
    if y >= f64::from(safe.bottom) - EDGE_THRESHOLD_PX {
        return Some(target(
            SnapZone::BottomHalf,
            ZoneRect {
                left: safe.left,
                top: safe.top + half_h,
                width,
                height: height - half_h,
            },
        ));
    }
    None
}

/// Per-modal zone restrictions (`tileManager.js:129-136`): settings may only
/// take the right half; cookbook and theme only fullscreen.
#[must_use]
pub fn zone_allowed_for(modal_id: &str, zone: SnapZone) -> bool {
    match modal_id {
        "settings-modal" => zone == SnapZone::RightHalf,
        "cookbook-modal" | "theme-modal" => zone == SnapZone::Fullscreen,
        _ => true,
    }
}

/// The floor a body-portaled dropdown must clear (`toolWindowZOrder.js:42`).
pub const DOCK_OVERLAY_FLOOR: u32 = 10030;

/// `topPortalZ()`: one above the higher of the live tool windows and the
/// dock-chip floor, so a chip never covers its own menu (`#4720`).
#[must_use]
pub fn top_portal_z(live_top: u32) -> u32 {
    live_top.max(DOCK_OVERLAY_FLOOR) + 1
}

/// `nextToolWindowZ()`: keep an already-higher current z, otherwise step one
/// above the live stack.
#[must_use]
pub fn next_tool_window_z(current: Option<u32>, live_top: u32, floor: u32) -> u32 {
    let top = live_top.max(floor);
    current.filter(|z| *z > top).unwrap_or_else(|| top + 1)
}

/// Clamp a stored edge-dock width to the 420–640 band
/// (`modalSnap.js:61-63,109-115`).
#[must_use]
pub fn clamp_dock_width(requested: u32) -> u32 {
    requested.clamp(DOCK_WIDTH_MIN, DOCK_WIDTH_MAX)
}

/// The email/document split geometry (`modalSnap.js:190-199`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmailSplitGeometry {
    /// The email pane width.
    pub email_width: u32,
    /// The document pane's left edge.
    pub right_x: u32,
    /// Whether the compact (sub-760 px) minima apply.
    pub compact: bool,
}

/// Clamp the split width so both panes keep their minimum.
#[must_use]
pub fn email_doc_split(width: u32, left: u32, viewport_width: u32) -> EmailSplitGeometry {
    let available = viewport_width.saturating_sub(left);
    let compact = available < 760;
    let min_email = if compact { 260 } else { 340 };
    let min_doc = if compact { 260 } else { 360 };
    let max_email = min_email.max(available.saturating_sub(min_doc));
    let email_width = width.clamp(min_email, max_email);
    EmailSplitGeometry {
        email_width,
        right_x: left + email_width,
        compact,
    }
}

// ---------------------------------------------------------------------------
// T4327 — welcome tips, default-chat preference, scroll-to-bottom button
// ---------------------------------------------------------------------------

/// Desktop tips, in the source order (`index.html:998-1005`).
pub const WELCOME_TIPS_DESKTOP: [&str; 5] = [
    "Tip: Press Ctrl+K to search across all your conversations.",
    "Tip: Press Ctrl+B to quickly toggle the sidebar.",
    "Tip: Shift-click the sidebar toggle to swap it to the other side.",
    "Tip: Drag and drop files onto the chat to attach them.",
    "Tip: Right-click a session for rename, delete, and memory options.",
];

/// Phone tips, in the source order (`index.html:1006-1012`).
pub const WELCOME_TIPS_PHONE: [&str; 5] = [
    "Tip: Long-press a session for rename, delete, and memory options.",
    "Tip: Tap the eye icon for Nobody mode — no history saved.",
    "Tip: Switch to Agent mode for web search and code execution.",
    "Tip: Use Compare mode to test different models side by side.",
    "Tip: Attach images or files using the + button next to the input.",
];

/// Select one tip from the right list. The random index is supplied by the
/// caller so the decision itself stays deterministic.
#[must_use]
pub fn welcome_tip(mobile: bool, index: usize) -> &'static str {
    let tips = if mobile {
        &WELCOME_TIPS_PHONE
    } else {
        &WELCOME_TIPS_DESKTOP
    };
    tips[index % tips.len()]
}

/// A validated default-chat preference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DefaultChat {
    /// Endpoint URL from `/api/default-chat`.
    pub endpoint_url: String,
    /// Fully qualified model id.
    pub model: String,
}

/// Parse a cached or fetched default-chat object. Both fields are required
/// (`app.js:222-226`); a half-populated cache is ignored.
#[must_use]
pub fn parse_default_chat(raw: Option<&str>) -> Option<DefaultChat> {
    let raw = raw?;
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let endpoint_url = value.get("endpoint_url")?.as_str()?;
    let model = value.get("model")?.as_str()?;
    if endpoint_url.is_empty() || model.is_empty() {
        return None;
    }
    Some(DefaultChat {
        endpoint_url: endpoint_url.to_owned(),
        model: model.to_owned(),
    })
}

/// The picker label: the last path segment of the model id.
#[must_use]
pub fn default_chat_label(model: &str) -> &str {
    model.rsplit('/').next().unwrap_or(model)
}

/// The result of applying a default chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultChatDecision {
    /// The config to install.
    pub chat: DefaultChat,
    /// Serialized value to write to `odysseus-default-chat-cache`, if fetched.
    pub cache_write: Option<String>,
}

/// Cached preference wins; a valid fetch is applied and cached. An invalid
/// cache never blocks the network fallback.
#[must_use]
pub fn default_chat_decision(
    cached: Option<&str>,
    fetched: Option<&str>,
) -> Option<DefaultChatDecision> {
    if let Some(chat) = parse_default_chat(cached) {
        return Some(DefaultChatDecision {
            chat,
            cache_write: None,
        });
    }
    let chat = parse_default_chat(fetched)?;
    let serialized = serde_json::to_string(&chat).unwrap_or_else(|_| "{}".to_owned());
    Some(DefaultChatDecision {
        chat,
        cache_write: Some(serialized),
    })
}

/// A scroll is "at bottom" within this slack (`index.html:1310`).
pub const SCROLL_AT_BOTTOM_PX: u32 = 300;
/// Fraction of the remaining distance covered per frame (`index.html:1341`).
pub const SCROLL_STEP_FACTOR: f64 = 0.2;
/// Distance at which the rAF loop snaps to the target (`index.html:1340`).
pub const SCROLL_TOLERANCE_PX: u32 = 8;
/// Hard timeout for the scroll animation (`index.html:1345`).
pub const SCROLL_TIMEOUT_MS: u32 = 1500;

/// Whether the scroll-to-bottom button should be shown.
#[must_use]
pub fn scroll_button_visible(scroll_height: u32, scroll_top: u32, client_height: u32) -> bool {
    let scrollable = scroll_height > client_height + 10;
    let distance = scroll_height
        .saturating_sub(scroll_top)
        .saturating_sub(client_height);
    scrollable && distance >= SCROLL_AT_BOTTOM_PX
}

/// One rAF step toward the bottom. `None` means the loop is finished.
#[must_use]
pub fn scroll_step(current: u32, target: u32) -> Option<u32> {
    let diff = target.saturating_sub(current);
    if diff <= SCROLL_TOLERANCE_PX {
        return None;
    }
    // Integer equivalent of JS `Math.round(diff * 0.2)` for a u32 diff:
    // round(diff / 5) = (2 * diff + 5) / 10, computed in u64 to avoid overflow.
    let step = (2 * u64::from(diff) + 5) / 10;
    let step = u32::try_from(step).unwrap_or(0);
    Some(current + step)
}

// ---------------------------------------------------------------------------
// T4328 — user-switch state wipe, composer restore and privilege hiding
// ---------------------------------------------------------------------------

/// The authenticated-user marker key.
pub const AUTH_USER_KEY: &str = "odysseus-auth-user";

/// Keys kept across a user switch (`init.js:46-49`).
pub const KEPT_ON_USER_SWITCH: [&str; 2] = [LAST_USER_KEY, AUTH_USER_KEY];

/// The decision when `/api/auth/status` resolves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserSwitch {
    /// Anonymous/loopback mode, or an unreadable status: do nothing.
    NoLiveUser,
    /// No previous user was recorded: just record the live one.
    Record(String),
    /// Same user: nothing to wipe.
    Unchanged(String),
    /// Different user: wipe everything except the keep-list.
    Wipe {
        /// The live username to record afterwards.
        live_user: String,
        /// Session storage must be cleared too.
        clear_session_storage: bool,
    },
}

/// Determine whether cached state belongs to a different user.
#[must_use]
pub fn user_switch(cached: Option<&str>, live_user: &str) -> UserSwitch {
    if live_user.is_empty() {
        return UserSwitch::NoLiveUser;
    }
    match cached {
        None => UserSwitch::Record(live_user.to_owned()),
        Some(cached) if cached == live_user => UserSwitch::Unchanged(live_user.to_owned()),
        Some(_) => UserSwitch::Wipe {
            live_user: live_user.to_owned(),
            clear_session_storage: true,
        },
    }
}

/// The exact local-storage removal list for a wipe. The keep-list is matched
/// on the literal key, so a different user's last name survives and every
/// other cached value is dropped.
#[must_use]
pub fn keys_to_wipe(all_keys: &[String]) -> Vec<String> {
    all_keys
        .iter()
        .filter(|key| !KEPT_ON_USER_SWITCH.contains(&key.as_str()))
        .cloned()
        .collect()
}

/// `#entity-id` prefixes that keep a restored composer draft (`init.js:15`).
const ENTITY_HASH_PREFIXES: [&str; 8] = [
    "document-",
    "note-",
    "image-",
    "email-",
    "event-",
    "task-",
    "skill-",
    "research-",
];

/// Entity deep links where the composer's restored draft must be kept.
#[must_use]
pub fn is_entity_hash(hash: &str) -> bool {
    let Some(rest) = hash.strip_prefix('#') else {
        return false;
    };
    rest.starts_with("open=notes&note=")
        || ENTITY_HASH_PREFIXES
            .iter()
            .any(|prefix| rest.starts_with(prefix))
}

/// Whether the fresh-page composer restore must clear the textarea
/// (`init.js:10-26`). A session deep link or user edit keeps it.
#[must_use]
pub fn composer_restore(hash: &str, user_edited: bool, focused: bool) -> bool {
    let has_session_target = !hash.is_empty() && !is_entity_hash(hash);
    !has_session_target && !user_edited && !focused
}

/// The privilege flags read from `/api/auth/status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Privileges {
    /// Document editor and docs panel.
    pub can_use_documents: Option<bool>,
    /// Research sidebar tool and in-input toggle.
    pub can_use_research: Option<bool>,
    /// Memory and skills entry.
    pub can_manage_memory: Option<bool>,
    /// Agent mode toggle.
    pub can_use_agent: Option<bool>,
}

/// What the UI does with one privilege.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivilegeAction {
    /// Leave the control visible.
    Show,
    /// Set `display: none` on the matching selector.
    Hide,
    /// Hide the Agent toggle and force chat mode.
    ForceChatMode,
}

/// The privilege-driven hiding table (`init.js:62-77`). Missing privileges
/// default to visible; only an explicit `false` hides a control.
#[must_use]
pub fn privilege_action(privileges: Privileges, selector: &str) -> PrivilegeAction {
    if selector == "#mode-agent-btn" && privileges.can_use_agent == Some(false) {
        return PrivilegeAction::ForceChatMode;
    }
    let allowed = if selector.contains("doc-btn") || selector.contains("#tool-doc-btn") {
        privileges.can_use_documents
    } else if selector.contains("research") {
        privileges.can_use_research
    } else if selector.contains("memory") {
        privileges.can_manage_memory
    } else {
        return PrivilegeAction::Show;
    };
    if allowed == Some(false) {
        PrivilegeAction::Hide
    } else {
        PrivilegeAction::Show
    }
}

// ---------------------------------------------------------------------------
// T4330 — foreground activity heartbeat
// ---------------------------------------------------------------------------

/// Minimum gap between passive heartbeats (`app.js:129`).
pub const HEARTBEAT_MIN_GAP_MS: u64 = 12000;
/// Passive interval (`app.js:160`).
pub const HEARTBEAT_INTERVAL_MS: u64 = 15000;
/// The heartbeat endpoint.
pub const HEARTBEAT_PATH: &str = "/api/activity/heartbeat";

/// The events that can send a heartbeat (`app.js:151-159`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatTrigger {
    /// The initial `send(true)` on load.
    Initial,
    /// Window focus always forces a send.
    Focus,
    /// Becoming visible again forces a send.
    Visible,
    /// Passive pointer/key/touch/scroll activity.
    Activity,
    /// The 15 s timer.
    Interval,
}

/// The transport fallback (`app.js:135-149`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeartbeatTransport {
    /// `sendBeacon` accepted the body; nothing else is needed.
    Beacon,
    /// Beacon unavailable or refused: POST with `keepalive: true`.
    KeepaliveFetch,
}

/// Beacon first, fetch second. A refused beacon falls through to the
/// keepalive POST; the two are never both sent unnecessarily.
#[must_use]
pub fn heartbeat_transport(beacon_supported: bool, beacon_accepted: bool) -> HeartbeatTransport {
    if beacon_supported && beacon_accepted {
        HeartbeatTransport::Beacon
    } else {
        HeartbeatTransport::KeepaliveFetch
    }
}

/// Whether a trigger bypasses the 12 s gap.
#[must_use]
pub fn heartbeat_forced(trigger: HeartbeatTrigger) -> bool {
    matches!(
        trigger,
        HeartbeatTrigger::Initial | HeartbeatTrigger::Focus | HeartbeatTrigger::Visible
    )
}

/// The decision to send or skip. Hidden documents never send, and a passive
/// event inside the minimum gap is dropped.
#[must_use]
pub fn heartbeat_send(
    trigger: HeartbeatTrigger,
    visible: bool,
    now_ms: u64,
    last_sent_ms: u64,
) -> bool {
    if !visible {
        return false;
    }
    if heartbeat_forced(trigger) {
        return true;
    }
    now_ms.saturating_sub(last_sent_ms) >= HEARTBEAT_MIN_GAP_MS
}

// ---------------------------------------------------------------------------
// T4331 — per-route favicon, title and manifest decision
// ---------------------------------------------------------------------------

/// The fallback accent when the stored theme has none (`index.html:122`).
pub const FALLBACK_ACCENT: &str = "#e06c75";
/// The default boat favicon body (`theme.js:347`).
pub const DEFAULT_FAVICON_SHAPE: &str = "<path d='M16 4L16 22L6 22Z' fill='__C__'/><path d='M16 8L16 22L24 22Z' fill='__C__' opacity='0.6'/><path d='M4 24Q10 20 16 24Q22 28 28 24' stroke='__C__' stroke-width='2.5' fill='none' stroke-linecap='round'/>";

/// The eight route-specific favicon bodies, in source order
/// (`index.html:123-159`). `__C__` is replaced by the current accent.
pub const ROUTE_FAVICON_SHAPES: [(&str, &str); 8] = [
    (
        "/calendar",
        "<rect x='4' y='6' width='24' height='22' rx='2' fill='none' stroke='__C__' stroke-width='2.5'/><line x1='4' y1='12' x2='28' y2='12' stroke='__C__' stroke-width='2.5'/><line x1='10' y1='3' x2='10' y2='9' stroke='__C__' stroke-width='2.5' stroke-linecap='round'/><line x1='22' y1='3' x2='22' y2='9' stroke='__C__' stroke-width='2.5' stroke-linecap='round'/>",
    ),
    (
        "/notes",
        "<rect x='6' y='4' width='20' height='24' rx='2' fill='none' stroke='__C__' stroke-width='2.5'/><line x1='10' y1='10' x2='22' y2='10' stroke='__C__' stroke-width='2'/><line x1='10' y1='15' x2='22' y2='15' stroke='__C__' stroke-width='2'/><line x1='10' y1='20' x2='18' y2='20' stroke='__C__' stroke-width='2'/>",
    ),
    (
        "/cookbook",
        "<path d='M5 8 L5 26 A2 2 0 0 0 7 28 L25 28 A2 2 0 0 0 27 26 L27 8' fill='none' stroke='__C__' stroke-width='2.5' stroke-linejoin='round'/><path d='M9 4 L23 4 L23 8 L9 8 Z' fill='none' stroke='__C__' stroke-width='2.5' stroke-linejoin='round'/><line x1='11' y1='14' x2='21' y2='14' stroke='__C__' stroke-width='2'/><line x1='11' y1='19' x2='17' y2='19' stroke='__C__' stroke-width='2'/>",
    ),
    (
        "/email",
        "<rect x='4' y='7' width='24' height='18' rx='2' fill='none' stroke='__C__' stroke-width='2.5'/><path d='M5 9 L16 17 L27 9' fill='none' stroke='__C__' stroke-width='2.5' stroke-linecap='round' stroke-linejoin='round'/>",
    ),
    (
        "/memory",
        "<path d='M16 5 C10 5 6 9 6 14 C6 19 10 21 11 22 L11 26 L21 26 L21 22 C22 21 26 19 26 14 C26 9 22 5 16 5 Z' fill='none' stroke='__C__' stroke-width='2.5' stroke-linejoin='round'/><line x1='12' y1='28' x2='20' y2='28' stroke='__C__' stroke-width='2'/>",
    ),
    (
        "/gallery",
        "<rect x='4' y='4' width='24' height='24' rx='2' fill='none' stroke='__C__' stroke-width='2.5'/><circle cx='12' cy='12' r='2.5' fill='__C__'/><path d='M4 22 L11 16 L18 21 L23 17 L28 22' fill='none' stroke='__C__' stroke-width='2.5' stroke-linejoin='round'/>",
    ),
    (
        "/tasks",
        "<rect x='4' y='4' width='24' height='24' rx='3' fill='none' stroke='__C__' stroke-width='2.5'/><path d='M9 16 L14 21 L23 11' fill='none' stroke='__C__' stroke-width='2.5' stroke-linecap='round' stroke-linejoin='round'/>",
    ),
    (
        "/library",
        "<rect x='5' y='5' width='5' height='22' rx='1' fill='none' stroke='__C__' stroke-width='2.5'/><rect x='13' y='5' width='5' height='22' rx='1' fill='none' stroke='__C__' stroke-width='2.5'/><rect x='21' y='8' width='6' height='19' rx='1' fill='none' stroke='__C__' stroke-width='2.5' transform='rotate(8 24 17)'/>",
    ),
];

/// The eight bookmark titles (`index.html:177-186`).
pub const ROUTE_TITLES: [(&str, &str); 8] = [
    ("/calendar", "Calendar — Odysseus"),
    ("/notes", "Notes — Odysseus"),
    ("/cookbook", "Cookbook — Odysseus"),
    ("/email", "Email — Odysseus"),
    ("/memory", "Memory — Odysseus"),
    ("/gallery", "Gallery — Odysseus"),
    ("/tasks", "Tasks — Odysseus"),
    ("/library", "Library — Odysseus"),
];

/// One manifest icon entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ManifestIcon {
    /// The data URI of the per-route SVG.
    pub src: String,
    /// Declared size.
    pub sizes: &'static str,
    /// MIME type.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Purpose flags.
    pub purpose: &'static str,
}

/// The per-route web-app manifest (`index.html:195-211`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteManifest {
    /// Full app name for this route.
    pub name: String,
    /// Home-screen label: the title before the em dash.
    pub short_name: String,
    /// Deep link that opens this tool.
    pub start_url: &'static str,
    /// Manifest scope.
    pub scope: &'static str,
    /// Display mode.
    pub display: &'static str,
    /// Fixed background colour.
    pub background_color: &'static str,
    /// Current theme accent.
    pub theme_color: String,
    /// The two SVG icon entries.
    pub icons: [ManifestIcon; 2],
}

/// The complete head decision for a route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteHead {
    /// Document title.
    pub title: String,
    /// `link[rel=icon]` data URI.
    pub favicon: String,
    /// Route-specific manifest JSON, absent on the root path.
    pub manifest_json: Option<String>,
}

/// `encodeURIComponent`: unreserved bytes pass through, everything else is
/// percent-encoded. Bytes are taken from UTF-8, so non-ASCII works too.
#[must_use]
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            out.push(char::from(byte));
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
    }
    out
}

/// Build the `data:image/svg+xml,` href for an SVG body.
#[must_use]
pub fn favicon_data_uri(svg: &str) -> String {
    format!("data:image/svg+xml,{}", encode_uri_component(svg))
}

/// Lowercase the path as the inline head script does, then resolve shapes,
/// titles and the manifest. The root path keeps the boat icon and has no
/// per-route manifest.
#[must_use]
pub fn route_head(path: &str, accent: Option<&str>) -> RouteHead {
    let path_lower = path.to_ascii_lowercase();
    let accent = accent
        .filter(|value| !value.is_empty())
        .unwrap_or(FALLBACK_ACCENT);
    let shape = ROUTE_FAVICON_SHAPES
        .iter()
        .find(|(route, _)| *route == path_lower)
        .map(|(_, shape)| *shape);
    let inner = shape.unwrap_or(DEFAULT_FAVICON_SHAPE);
    let svg = format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'>{}</svg>",
        inner.replace("__C__", accent)
    );
    let favicon = favicon_data_uri(&svg);
    let Some(title) = ROUTE_TITLES
        .iter()
        .find(|(route, _)| *route == path_lower)
        .map(|(_, title)| *title)
    else {
        return RouteHead {
            title: "Odysseus".to_owned(),
            favicon,
            manifest_json: None,
        };
    };
    let short_name = title.split('—').next().unwrap_or(title).trim();
    let icons = [
        ManifestIcon {
            src: favicon.clone(),
            sizes: "192x192",
            kind: "image/svg+xml",
            purpose: "any maskable",
        },
        ManifestIcon {
            src: favicon.clone(),
            sizes: "512x512",
            kind: "image/svg+xml",
            purpose: "any maskable",
        },
    ];
    let manifest = RouteManifest {
        name: title.to_owned(),
        short_name: short_name.to_owned(),
        start_url: ROUTE_FAVICON_SHAPES
            .iter()
            .find(|(route, _)| *route == path_lower)
            .map_or("/", |(route, _)| *route),
        scope: "/",
        display: "standalone",
        background_color: "#0e0e10",
        theme_color: accent.to_owned(),
        icons,
    };
    RouteHead {
        title: title.to_owned(),
        favicon,
        manifest_json: serde_json::to_string(&manifest).ok(),
    }
}

// ---------------------------------------------------------------------------
// T4332 — typed accessors for the twelve missing persistence keys
// ---------------------------------------------------------------------------

/// Which browser storage area owns a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageArea {
    /// `localStorage`, survives sign-out.
    Local,
    /// `sessionStorage`, cleared per tab.
    Session,
}

/// A failure reported by the storage boundary. Python wraps every access in
/// try/catch, so the Rust wrapper must turn these into fallbacks, never panics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageFailure {
    /// Storage is unavailable (private browsing, quota, disabled API).
    Unavailable,
    /// Stored JSON could not be parsed.
    Parse,
}

/// The 12 lines of missing keys from `UI_MIGRATION.md`'s re-audit. The
/// `ody-prefetch-sessions` / `ody-prefetch-features` line contributes two
/// concrete keys, hence 13 variants covering all 12 lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiStorageKey {
    /// `sidebar-side`.
    SidebarSide,
    /// `odysseus-auth-user`.
    AuthUser,
    /// `odysseus-last-user`.
    LastUser,
    /// `odysseus-default-chat-cache`.
    DefaultChatCache,
    /// `odysseus-custom-themes`.
    CustomThemes,
    /// `odysseus.mobileDockState.v1`.
    MobileDockState,
    /// `odysseus-modal-remembered-dock-<id>` (one parameter).
    RememberedDock,
    /// `odysseus-edge-dock-width:<side>:<id>` (two parameters).
    EdgeDockWidth,
    /// `odysseus-email-doc-split-width`.
    EmailDocSplitWidth,
    /// `odysseus-settings-sidebar-width`.
    SettingsSidebarWidth,
    /// `odysseus-settings-sidebar-collapsed`.
    SettingsSidebarCollapsed,
    /// `ody-prefetch-sessions`.
    PrefetchSessions,
    /// `ody-prefetch-features`.
    PrefetchFeatures,
}

impl UiStorageKey {
    /// The literal key, with a `<…>` marker for parameterized keys.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SidebarSide => SIDEBAR_SIDE_KEY,
            Self::AuthUser => AUTH_USER_KEY,
            Self::LastUser => LAST_USER_KEY,
            Self::DefaultChatCache => "odysseus-default-chat-cache",
            Self::CustomThemes => "odysseus-custom-themes",
            Self::MobileDockState => MOBILE_DOCK_STATE_KEY,
            Self::RememberedDock => "odysseus-modal-remembered-dock-<id>",
            Self::EdgeDockWidth => "odysseus-edge-dock-width:<side>:<id>",
            Self::EmailDocSplitWidth => "odysseus-email-doc-split-width",
            Self::SettingsSidebarWidth => "odysseus-settings-sidebar-width",
            Self::SettingsSidebarCollapsed => "odysseus-settings-sidebar-collapsed",
            Self::PrefetchSessions => PREFETCH_SESSIONS_KEY,
            Self::PrefetchFeatures => PREFETCH_FEATURES_KEY,
        }
    }

    /// The owning storage area. Prefetches are session-scoped, everything
    /// else survives a reload.
    #[must_use]
    pub const fn area(self) -> StorageArea {
        match self {
            Self::PrefetchSessions | Self::PrefetchFeatures => StorageArea::Session,
            _ => StorageArea::Local,
        }
    }

    /// How many parameters the concrete key needs.
    #[must_use]
    pub const fn parameter_count(self) -> usize {
        match self {
            Self::RememberedDock => 1,
            Self::EdgeDockWidth => 2,
            _ => 0,
        }
    }
}

/// The closed table. A regression test asserts its length and every literal.
pub const MISSING_UI_STORAGE_KEYS: [UiStorageKey; 13] = [
    UiStorageKey::SidebarSide,
    UiStorageKey::AuthUser,
    UiStorageKey::LastUser,
    UiStorageKey::DefaultChatCache,
    UiStorageKey::CustomThemes,
    UiStorageKey::MobileDockState,
    UiStorageKey::RememberedDock,
    UiStorageKey::EdgeDockWidth,
    UiStorageKey::EmailDocSplitWidth,
    UiStorageKey::SettingsSidebarWidth,
    UiStorageKey::SettingsSidebarCollapsed,
    UiStorageKey::PrefetchSessions,
    UiStorageKey::PrefetchFeatures,
];

/// Build the concrete key string. Wrong parameter counts are refused rather
/// than producing a key that silently reads the wrong slot.
#[must_use]
pub fn concrete_storage_key(key: UiStorageKey, params: &[&str]) -> Option<String> {
    if params.len() != key.parameter_count() {
        return None;
    }
    match key {
        UiStorageKey::RememberedDock => Some(remembered_dock_key(params[0])),
        UiStorageKey::EdgeDockWidth => {
            let side = Side::parse(Some(params[0]));
            Some(edge_dock_width_key(side, params[1]))
        }
        _ => Some(key.name().to_owned()),
    }
}

/// `storage.js:49-57` — an unavailable or missing key yields the fallback.
#[must_use]
pub fn read_text(
    outcome: Result<Option<String>, StorageFailure>,
    fallback: Option<String>,
) -> Option<String> {
    match outcome {
        Ok(Some(value)) => Some(value),
        Ok(None) | Err(_) => fallback,
    }
}

/// `storage.js:35-46` — corrupt JSON yields the fallback instead of panicking.
#[must_use]
pub fn read_json<T: serde::de::DeserializeOwned>(
    outcome: Result<Option<String>, StorageFailure>,
    fallback: T,
) -> T {
    let Some(raw) = outcome.unwrap_or(None) else {
        return fallback;
    };
    serde_json::from_str(&raw).unwrap_or(fallback)
}

/// `storage.js:72-80` — a failed write is swallowed; the caller is told it
/// did not persist so it can avoid assuming otherwise.
#[must_use]
pub fn write_outcome(outcome: Result<(), StorageFailure>) -> bool {
    outcome.is_ok()
}

// ---------------------------------------------------------------------------
// T4333 — appConfig.js promise slots
// ---------------------------------------------------------------------------

/// The two shared config endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKey {
    /// `/api/auth/settings`.
    Settings,
    /// `/api/tools`.
    Tools,
}

impl ConfigKey {
    /// The URL fetched for this key.
    #[must_use]
    pub const fn url(self) -> &'static str {
        match self {
            Self::Settings => "/api/auth/settings",
            Self::Tools => "/api/tools",
        }
    }
}

/// The state of one promise slot.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum ConfigSlotState {
    /// No in-flight or resolved value.
    #[default]
    Empty,
    /// A fetch with this generation is pending.
    Pending(u64),
    /// A resolved JSON body, shared by reference in the JS.
    Ready(String),
}

/// The slot used by [`ConfigCache`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ConfigSlot {
    /// Current state.
    pub state: ConfigSlotState,
}

/// What a caller does after asking for a config object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigDecision {
    /// Reuse the resolved snapshot.
    UseCached(String),
    /// A fetch is already pending; await the same promise.
    JoinPending,
    /// Start a fetch, optionally resolving from the sessionStorage handoff.
    Start {
        /// Which endpoint.
        key: ConfigKey,
        /// Generations let late rejections be ignored after invalidation.
        generation: u64,
        /// A prefetched settings body, consumed exactly once when present.
        prefetched: Option<String>,
    },
}

/// The two slots plus a generation counter.
#[derive(Debug, Default)]
pub struct ConfigCache {
    settings: ConfigSlot,
    tools: ConfigSlot,
    generation: u64,
}

impl ConfigCache {
    /// Ask for a config object. A valid prefetch is consumed once and turns
    /// the settings slot ready without a request.
    pub fn get(&mut self, key: ConfigKey, prefetched: Option<&str>) -> ConfigDecision {
        let slot = match key {
            ConfigKey::Settings => &self.settings,
            ConfigKey::Tools => &self.tools,
        };
        match &slot.state {
            ConfigSlotState::Ready(body) => return ConfigDecision::UseCached(body.clone()),
            ConfigSlotState::Pending(_) => return ConfigDecision::JoinPending,
            ConfigSlotState::Empty => {}
        }
        self.generation += 1;
        let generation = self.generation;
        let slot = match key {
            ConfigKey::Settings => &mut self.settings,
            ConfigKey::Tools => &mut self.tools,
        };
        slot.state = ConfigSlotState::Pending(generation);
        let prefetched = if key == ConfigKey::Settings {
            prefetched
                .filter(|raw| serde_json::from_str::<serde_json::Value>(raw).is_ok())
                .map(str::to_owned)
        } else {
            None
        };
        ConfigDecision::Start {
            key,
            generation,
            prefetched,
        }
    }

    /// Settle a pending fetch. A stale generation never mutates a newer
    /// slot, so a late rejection cannot pin a fresh request to a failed one.
    pub fn settle(&mut self, key: ConfigKey, generation: u64, body: Result<String, ()>) -> bool {
        let slot = match key {
            ConfigKey::Settings => &mut self.settings,
            ConfigKey::Tools => &mut self.tools,
        };
        if !matches!(slot.state, ConfigSlotState::Pending(slot_gen) if slot_gen == generation) {
            return false;
        }
        slot.state = match body {
            Ok(body) => ConfigSlotState::Ready(body),
            // `appConfig.js:61-65` clears the slot on failure, allowing a retry.
            Err(()) => ConfigSlotState::Empty,
        };
        true
    }

    /// Apply a prefetched body directly to an empty settings slot.
    pub fn apply_prefetch(&mut self, body: String) -> bool {
        if self.settings.state != ConfigSlotState::Empty {
            return false;
        }
        self.settings.state = ConfigSlotState::Ready(body);
        true
    }

    /// Clear the settings slot after a write that changes settings.
    pub fn invalidate_settings(&mut self) {
        self.settings.state = ConfigSlotState::Empty;
    }

    /// Clear both slots: `/api/tools` persists `disabled_tools` into the same
    /// settings store, so a tools write invalidates settings too.
    pub fn invalidate_tools(&mut self) {
        self.tools.state = ConfigSlotState::Empty;
        self.settings.state = ConfigSlotState::Empty;
    }
}

// ---------------------------------------------------------------------------
// T4335 — panels.js memoising lazy import
// ---------------------------------------------------------------------------

/// The only registered lazy panel (`panels.js:17-19`).
pub const PANEL_LOADERS: [&str; 1] = ["editor"];

/// The registered panel names.
#[must_use]
pub const fn panel_names() -> [&'static str; 1] {
    PANEL_LOADERS
}

/// The decision for one `loadPanel(name)` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelLoad {
    /// Return the already-created promise.
    Cached,
    /// Call the import thunk; the returned promise will be memoised.
    Start {
        /// The panel name.
        name: &'static str,
        /// Generation for the settle call.
        generation: u64,
    },
    /// Not registered: throw rather than importing an arbitrary module.
    Unknown,
}

/// The memo state. A failed load is removed, never cached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelLoadState {
    InFlight(u64),
    Loaded,
}

/// The pure loader registry.
#[derive(Debug, Default)]
pub struct PanelLoader {
    entries: BTreeMap<&'static str, PanelLoadState>,
    generation: u64,
}

impl PanelLoader {
    /// Start or reuse a panel import.
    pub fn load(&mut self, name: &str) -> PanelLoad {
        let Some(registered) = PANEL_LOADERS.iter().find(|entry| **entry == name) else {
            return PanelLoad::Unknown;
        };
        if self.entries.contains_key(*registered) {
            return PanelLoad::Cached;
        }
        self.generation += 1;
        self.entries
            .insert(*registered, PanelLoadState::InFlight(self.generation));
        PanelLoad::Start {
            name: registered,
            generation: self.generation,
        }
    }

    /// Settle an import. `false` failures are not memoised; a successful
    /// promise is cached for the lifetime of the page.
    pub fn settle(&mut self, name: &str, generation: u64, ok: bool) -> bool {
        let Some(registered) = PANEL_LOADERS.iter().find(|entry| **entry == name) else {
            return false;
        };
        if self.entries.get(*registered).copied() != Some(PanelLoadState::InFlight(generation)) {
            return false;
        }
        if ok {
            self.entries.insert(*registered, PanelLoadState::Loaded);
        } else {
            self.entries.remove(*registered);
        }
        true
    }
}

// ---------------------------------------------------------------------------
// T4336 — global 401 interceptor and stream exemption
// ---------------------------------------------------------------------------

/// Where the interceptor sends an unauthenticated fetch.
pub const LOGIN_PATH: &str = "/login";
/// Auth endpoints must not bounce a login that is midway through.
pub const AUTH_API_PREFIX: &str = "/api/auth/";
/// The long-lived stream route.
pub const SHELL_STREAM_PATH: &str = "/api/shell/stream";

/// The path portion of a URL, with query and fragment removed. Relative
/// paths and absolute URLs are both accepted, as Python's `String(args[0])`
/// check was.
#[must_use]
pub fn fetch_path(url: &str) -> &str {
    let after_scheme = url
        .find("://")
        .and_then(|index| url[index + 3..].find('/').map(|rest| index + 3 + rest))
        .unwrap_or(0);
    let path = &url[after_scheme..];
    let end = path.find(['?', '#']).unwrap_or(path.len());
    let path = &path[..end];
    path.strip_suffix('/').unwrap_or(path)
}

/// Match `^/api/shell/stream/?$` without a regex dependency: one literal
/// path and an optional trailing slash, exactly as the auth exemption
/// matchers do.
#[must_use]
pub fn is_shell_stream_url(url: &str) -> bool {
    fetch_path(url) == SHELL_STREAM_PATH
}

/// Match `/api/auth/` children, which the Python interceptor exempts from
/// redirection (`app.js:200`).
#[must_use]
pub fn is_auth_api_url(url: &str) -> bool {
    fetch_path(url).starts_with(AUTH_API_PREFIX)
}

/// The interceptor decision. A 401 on a normal API call navigates to
/// `/login`; an auth endpoint or a live shell stream does not yank the user
/// out of an in-flight login/stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchDecision {
    /// Return the response unchanged.
    Pass,
    /// `window.location.href = '/login'`.
    RedirectToLogin,
}

/// Decide what the 401 interceptor does with a response.
#[must_use]
pub fn fetch_401_decision(status: u16, url: &str) -> FetchDecision {
    if status != 401 {
        return FetchDecision::Pass;
    }
    if is_auth_api_url(url) || is_shell_stream_url(url) {
        return FetchDecision::Pass;
    }
    FetchDecision::RedirectToLogin
}
