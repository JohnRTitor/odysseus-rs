//! Pure shell-navigation, admin-panel, config-cache, shortcut and accessibility decisions.
//!
//! Ports the decision halves of `static/js/settings/registry.js`,
//! `static/js/settings/navigation.js`, `static/js/admin.js`,
//! `static/js/appConfig.js`, `static/js/keyboard-shortcuts.js`,
//! `static/js/platform.js`, `static/js/a11y.js` and the readable-text helper in
//! `static/js/calendar/utils.js`. Like [`crate::settings_policy`] this module
//! performs no IO, reads no clock and touches no UI: callers supply the values
//! they observed and apply the returned decisions.
//!
//! The registry *data* and its component-tree validation already live in
//! [`crate::settings_policy`]. This module adds the decision layered on top of
//! them: whether a shell may mount at all, where a navigation request goes, and
//! which controller owns it. Nothing here restates the panel table.
//!
//! Three properties are structural:
//!
//! * An [`AdminSession`] can only be produced by [`AdminSession::authorize`],
//!   so no caller can open an admin section without carrying the result of the
//!   admin gate.
//! * [`CacheToken`] fields are private and [`ConfigCache::decide`] refuses a
//!   token whose generation predates a write, so a stale config snapshot can
//!   never be served.
//! * [`is_altgr_event`] is checked before combo matching, so an `AltGr` keystroke
//!   on a non-Mac platform cannot fire a `ctrl+alt` shortcut.

#![deny(missing_docs)]

use crate::settings_policy::{
    DEFAULT_SETTINGS_PANEL_ID, PanelAudience, PanelController, SETTINGS_GROUPS, SETTINGS_PANELS,
    panel, registry_is_valid,
};

// ─── T2104 / T2105 — registry decision and panel navigation ───────────────────

/// The number of sidebar groups in the shipped information architecture.
pub const EXPECTED_GROUP_COUNT: usize = 5;

/// The number of panels in the shipped information architecture.
pub const EXPECTED_PANEL_COUNT: usize = 13;

/// Why the Settings shell must not be mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryBlocker {
    /// A group or panel was added or dropped from the shipped tree.
    WrongShape,
    /// The registry and the mounted component tree disagree.
    Inconsistent,
    /// The default panel id no longer names a registered panel.
    MissingDefaultPanel,
}

/// Whether the registry is coherent enough to mount the Settings shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellDecision {
    /// Mount the shell and allow navigation.
    Mount,
    /// Do not mount; navigation would target missing or duplicated panels.
    Blocked(RegistryBlocker),
}

/// Decides whether the Settings shell may be mounted for `component_ids`.
///
/// This composes the group/panel counts, the default panel and the existing
/// registry-vs-component validation in [`crate::settings_policy`]; it does not
/// re-implement any of those checks. A broken tree fails closed to
/// [`ShellDecision::Blocked`].
#[must_use]
pub fn registry_decision(component_ids: &[&str]) -> ShellDecision {
    if SETTINGS_GROUPS.len() != EXPECTED_GROUP_COUNT
        || SETTINGS_PANELS.len() != EXPECTED_PANEL_COUNT
    {
        return ShellDecision::Blocked(RegistryBlocker::WrongShape);
    }
    if panel(DEFAULT_SETTINGS_PANEL_ID).is_none() {
        return ShellDecision::Blocked(RegistryBlocker::MissingDefaultPanel);
    }
    if !registry_is_valid(component_ids) {
        return ShellDecision::Blocked(RegistryBlocker::Inconsistent);
    }
    ShellDecision::Mount
}

/// The caller of a Settings navigation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// An administrator.
    Admin,
    /// Any authenticated non-administrator.
    NonAdmin,
}

/// Whether the lazy admin controller is loaded and can accept a tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminController {
    /// `adminModule.open(tab)` can take ownership of activation.
    Available,
    /// The module is absent; the shell must handle the tab itself.
    Unavailable,
}

/// Where a Settings navigation request ends up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDecision {
    /// Hand the tab to the admin controller; it owns activation and rendering.
    DeferToAdmin(&'static str),
    /// Switch the settings shell to this panel locally.
    Activate(&'static str),
    /// The requested id is unknown; open the default panel instead.
    Fallback(&'static str),
    /// An admin-only tab was requested by a non-admin: refuse it.
    Refused,
    /// The registry is broken: neither mount nor navigate.
    Blocked,
}

/// Resolves a sidebar click to the controller that must handle it.
///
/// Admin-only panels are refused for non-admins before any controller lookup.
/// An admin-managed panel is deferred to the admin controller only when that
/// controller is available; otherwise the shell performs the local switch,
/// matching `bindSettingsNavigation`'s fall-through.
#[must_use]
pub fn navigate_panel(
    registry: ShellDecision,
    requested: &str,
    caller: Caller,
    admin_controller: AdminController,
) -> NavigationDecision {
    if registry != ShellDecision::Mount {
        return NavigationDecision::Blocked;
    }
    let Some(entry) = panel(requested) else {
        return NavigationDecision::Fallback(DEFAULT_SETTINGS_PANEL_ID);
    };
    if entry.audience == PanelAudience::AdminOnly && caller == Caller::NonAdmin {
        return NavigationDecision::Refused;
    }
    if entry.controller == PanelController::Admin && admin_controller == AdminController::Available
    {
        return NavigationDecision::DeferToAdmin(entry.id);
    }
    NavigationDecision::Activate(entry.id)
}

// ─── T2106 — admin sections ───────────────────────────────────────────────────

/// The number of sections owned by the admin controller.
pub const ADMIN_SECTION_COUNT: usize = 10;

/// One of the ten admin sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum AdminSection {
    /// User accounts and their admin flags.
    Users,
    /// API tokens and their permissions.
    Tokens,
    /// Outbound webhooks.
    Webhooks,
    /// MCP servers and tool visibility.
    Mcp,
    /// Built-in/tool providers.
    Providers,
    /// Local and API model endpoints.
    Endpoints,
    /// Database statistics.
    DbStats,
    /// Service diagnostics and logs.
    Diagnostics,
    /// Export/import backup.
    Backup,
    /// Danger-zone wipes.
    Wipe,
}

impl AdminSection {
    /// All ten sections, in navigation order.
    pub const ALL: [Self; ADMIN_SECTION_COUNT] = [
        Self::Users,
        Self::Tokens,
        Self::Webhooks,
        Self::Mcp,
        Self::Providers,
        Self::Endpoints,
        Self::DbStats,
        Self::Diagnostics,
        Self::Backup,
        Self::Wipe,
    ];

    /// The canonical section id used by the admin controller and the routes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Users => "users",
            Self::Tokens => "tokens",
            Self::Webhooks => "webhooks",
            Self::Mcp => "mcp",
            Self::Providers => "providers",
            Self::Endpoints => "endpoints",
            Self::DbStats => "db-stats",
            Self::Diagnostics => "diagnostics",
            Self::Backup => "backup",
            Self::Wipe => "wipe",
        }
    }

    /// Parses a section id; unknown ids are never coerced to a known section.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.as_str() == id)
    }
}

/// Why an admin navigation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminRefusal {
    /// The caller did not pass the admin gate.
    NotAdmin,
    /// The id did not name one of the ten sections.
    UnknownSection,
}

/// A caller that has passed the admin gate.
///
/// The only constructor is [`AdminSession::authorize`]; the field is private so
/// a non-admin cannot fabricate a session and reach a section directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminSession {
    _gate: (),
}

/// The result of navigating to one admin section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminNavigation {
    /// Open this section.
    Open(AdminSection),
    /// Do not open anything.
    Refused(AdminRefusal),
}

impl AdminSession {
    /// Runs the admin gate. A non-admin gets no session at all.
    ///
    /// # Errors
    ///
    /// Returns [`AdminRefusal::NotAdmin`] when `caller` is not an administrator.
    pub fn authorize(caller: Caller) -> Result<Self, AdminRefusal> {
        match caller {
            Caller::Admin => Ok(Self { _gate: () }),
            Caller::NonAdmin => Err(AdminRefusal::NotAdmin),
        }
    }

    /// Navigates to a section by id. Unknown ids fail closed.
    #[must_use]
    pub fn navigate(self, section_id: &str) -> AdminNavigation {
        match AdminSection::parse(section_id) {
            Some(section) => AdminNavigation::Open(section),
            None => AdminNavigation::Refused(AdminRefusal::UnknownSection),
        }
    }
}

/// Authorizes and resolves an admin-section navigation in one step.
///
/// The gate runs first: a non-admin is refused without revealing whether the
/// requested id exists.
#[must_use]
pub fn admin_navigation(caller: Caller, section_id: &str) -> AdminNavigation {
    match AdminSession::authorize(caller) {
        Ok(session) => session.navigate(section_id),
        Err(reason) => AdminNavigation::Refused(reason),
    }
}

// ─── T2107 — shared config cache ──────────────────────────────────────────────

/// One of the two shared config endpoints in `appConfig.js`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigKind {
    /// `GET /api/auth/settings`.
    Settings,
    /// `GET /api/tools`.
    Tools,
}

/// A write that can change a shared config snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigWrite {
    /// A settings patch was `POST`ed.
    Settings,
    /// The tools route was `POST`ed; it also persists `disabled_tools` into the
    /// settings store, so both snapshots must be invalidated.
    Tools,
}

/// A handle to a snapshot the caller has fetched.
///
/// Tokens are only issued by [`ConfigCache::fetched`]; their fields are private
/// so a caller cannot claim a generation it did not observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheToken {
    kind: ConfigKind,
    generation: u64,
}

impl CacheToken {
    /// The endpoint this token refers to.
    #[must_use]
    pub const fn kind(self) -> ConfigKind {
        self.kind
    }

    /// The generation observed when the snapshot was fetched.
    #[must_use]
    pub const fn generation(self) -> u64 {
        self.generation
    }
}

/// The decision for a read made with a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheDecision {
    /// Serve the previously fetched snapshot.
    Serve(CacheToken),
    /// No snapshot has been fetched for this endpoint at this generation.
    Refetch,
    /// A write superseded the snapshot: it must not be served.
    Stale(CacheToken),
}

/// Pure generation state of the two shared config slots.
///
/// No data and no clock live here: `fetched` means "the caller has completed a
/// fetch", and `record_write` means "a writer has committed". Both are
/// deterministic state transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigCache {
    settings_version: u64,
    tools_version: u64,
    settings_held: Option<u64>,
    tools_held: Option<u64>,
}

impl Default for ConfigCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ConfigCache {
    /// An empty cache with no snapshots.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            settings_version: 0,
            tools_version: 0,
            settings_held: None,
            tools_held: None,
        }
    }

    /// Records a committed write and invalidates every affected slot.
    ///
    /// A tools write deliberately invalidates settings too: that route writes
    /// `disabled_tools` into the same settings document.
    pub fn record_write(&mut self, write: ConfigWrite) {
        match write {
            ConfigWrite::Settings => {
                self.settings_version += 1;
                self.settings_held = None;
            }
            ConfigWrite::Tools => {
                self.tools_version += 1;
                self.tools_held = None;
                self.settings_version += 1;
                self.settings_held = None;
            }
        }
    }

    /// Records a completed fetch for `kind` and returns its token.
    pub fn fetched(&mut self, kind: ConfigKind) -> CacheToken {
        let generation = match kind {
            ConfigKind::Settings => self.settings_version,
            ConfigKind::Tools => self.tools_version,
        };
        match kind {
            ConfigKind::Settings => self.settings_held = Some(generation),
            ConfigKind::Tools => self.tools_held = Some(generation),
        }
        CacheToken { kind, generation }
    }

    /// Decides whether a token may be used for a read.
    ///
    /// A token whose generation is no longer current is refused as
    /// [`CacheDecision::Stale`], even if a newer snapshot has since been
    /// fetched. This is what makes a late-arriving fetch from before a write
    /// harmless.
    #[must_use]
    pub fn decide(&self, token: CacheToken) -> CacheDecision {
        let (version, held) = match token.kind {
            ConfigKind::Settings => (self.settings_version, self.settings_held),
            ConfigKind::Tools => (self.tools_version, self.tools_held),
        };
        if token.generation != version {
            return CacheDecision::Stale(token);
        }
        if held == Some(token.generation) {
            CacheDecision::Serve(token)
        } else {
            CacheDecision::Refetch
        }
    }
}

// ─── T2108 — keyboard shortcuts and the AltGr guard ───────────────────────────

/// The platform family a key event came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// macOS, iPhone or iPad: Option legitimately sets `AltGraph`.
    Mac,
    /// Every other platform: `AltGraph` means the `AltGr` key.
    Other,
}

/// The independent modifier flags of a keydown event.
///
/// Packed into one byte rather than five booleans (see `AGENTS.md` §12.1):
/// these flags travel with every event, and `alt_graph` is false whenever the
/// browser does not expose `getModifierState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers(u8);

impl Modifiers {
    const CTRL: u8 = 1;
    const ALT: u8 = 2;
    const SHIFT: u8 = 4;
    const META: u8 = 8;
    const ALT_GRAPH: u8 = 16;

    const fn set(self, bit: u8, on: bool) -> Self {
        if on {
            Self(self.0 | bit)
        } else {
            Self(self.0 & !bit)
        }
    }

    /// No modifiers held.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Sets or clears `ctrlKey`.
    #[must_use]
    pub const fn ctrl(self, on: bool) -> Self {
        self.set(Self::CTRL, on)
    }

    /// Sets or clears `altKey`.
    #[must_use]
    pub const fn alt(self, on: bool) -> Self {
        self.set(Self::ALT, on)
    }

    /// Sets or clears `shiftKey`.
    #[must_use]
    pub const fn shift(self, on: bool) -> Self {
        self.set(Self::SHIFT, on)
    }

    /// Sets or clears `metaKey` (Command on macOS).
    #[must_use]
    pub const fn meta(self, on: bool) -> Self {
        self.set(Self::META, on)
    }

    /// Sets or clears `getModifierState('AltGraph')`.
    #[must_use]
    pub const fn alt_graph(self, on: bool) -> Self {
        self.set(Self::ALT_GRAPH, on)
    }

    /// Whether Control is held.
    #[must_use]
    pub const fn has_ctrl(self) -> bool {
        self.0 & Self::CTRL != 0
    }

    /// Whether Alt is held.
    #[must_use]
    pub const fn has_alt(self) -> bool {
        self.0 & Self::ALT != 0
    }

    /// Whether Shift is held.
    #[must_use]
    pub const fn has_shift(self) -> bool {
        self.0 & Self::SHIFT != 0
    }

    /// Whether Meta (Command on macOS) is held.
    #[must_use]
    pub const fn has_meta(self) -> bool {
        self.0 & Self::META != 0
    }

    /// Whether `AltGraph` was reported.
    #[must_use]
    pub const fn has_alt_graph(self) -> bool {
        self.0 & Self::ALT_GRAPH != 0
    }
}

/// The modifier and key state of a keydown event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent<'a> {
    /// The `KeyboardEvent.key` value, compared case-insensitively.
    pub key: &'a str,
    /// Held modifiers, including the `AltGraph` state.
    pub modifiers: Modifiers,
}

/// A parsed key combination such as `ctrl+alt+d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedCombo<'a> {
    ctrl: bool,
    alt: bool,
    shift: bool,
    key: &'a str,
}

/// Parses a combo; empty, modifier-only and multi-key combos never match.
fn parse_combo(combo: &str) -> Option<ParsedCombo<'_>> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut key: Option<&str> = None;
    for part in combo.split('+') {
        match part {
            "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "" => return None,
            candidate if key.is_none() => key = Some(candidate),
            _ => return None,
        }
    }
    key.map(|key| ParsedCombo {
        ctrl,
        alt,
        shift,
        key,
    })
}

/// True when an event is an `AltGr` keystroke that must not fire a shortcut.
///
/// Mirrors `isAltGrEvent`: browsers report `AltGr` as `Ctrl+Alt` on non-US
/// layouts, and `getModifierState('AltGraph')` distinguishes it from a genuine
/// left `Ctrl+Alt`. macOS is excluded because its Option key sets the same
/// modifier state. An event that claims `AltGraph` without presenting as
/// `Ctrl+Alt` is left alone rather than swallowed.
#[must_use]
pub fn is_altgr_event(event: &KeyEvent<'_>, platform: Platform) -> bool {
    platform != Platform::Mac
        && event.modifiers.has_ctrl()
        && event.modifiers.has_alt()
        && event.modifiers.has_alt_graph()
}

/// Whether `event` matches `combo`, with the `AltGr` guard applied first.
///
/// This is `_matchesCombo` as a pure predicate; an empty or malformed combo
/// (the spelling of an unbound action) never matches anything.
#[must_use]
pub fn matches_combo(event: &KeyEvent<'_>, combo: &str, platform: Platform) -> bool {
    if is_altgr_event(event, platform) {
        return false;
    }
    let Some(parsed) = parse_combo(combo) else {
        return false;
    };
    parsed.ctrl == (event.modifiers.has_ctrl() || event.modifiers.has_meta())
        && parsed.alt == event.modifiers.has_alt()
        && parsed.shift == event.modifiers.has_shift()
        && event.key.eq_ignore_ascii_case(parsed.key)
}

/// A shipped shortcut action and its default combo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyBinding {
    /// Stable action name, used as the settings key.
    pub action: &'static str,
    /// Combo in `ctrl+alt+k` spelling; an empty string means unbound.
    pub combo: &'static str,
}

/// The twenty default bindings from `keyboard-shortcuts.js`, in source order.
pub const DEFAULT_KEYBINDS: [KeyBinding; 20] = [
    KeyBinding {
        action: "search",
        combo: "ctrl+k",
    },
    KeyBinding {
        action: "toggle_sidebar",
        combo: "ctrl+alt+b",
    },
    KeyBinding {
        action: "new_session",
        combo: "ctrl+alt+n",
    },
    KeyBinding {
        action: "fav_session",
        combo: "ctrl+alt+f",
    },
    KeyBinding {
        action: "delete_session",
        combo: "ctrl+alt+d",
    },
    KeyBinding {
        action: "cancel",
        combo: "escape",
    },
    KeyBinding {
        action: "tts",
        combo: "alt+shift+t",
    },
    KeyBinding {
        action: "incognito",
        combo: "ctrl+alt+i",
    },
    KeyBinding {
        action: "settings",
        combo: "ctrl+,",
    },
    KeyBinding {
        action: "focus_input",
        combo: "ctrl+/",
    },
    KeyBinding {
        action: "open_calendar",
        combo: "ctrl+alt+c",
    },
    KeyBinding {
        action: "open_compare",
        combo: "",
    },
    KeyBinding {
        action: "open_cookbook",
        combo: "",
    },
    KeyBinding {
        action: "open_research",
        combo: "",
    },
    KeyBinding {
        action: "open_gallery",
        combo: "",
    },
    KeyBinding {
        action: "open_library",
        combo: "",
    },
    KeyBinding {
        action: "open_memory",
        combo: "",
    },
    KeyBinding {
        action: "open_notes",
        combo: "",
    },
    KeyBinding {
        action: "open_tasks",
        combo: "",
    },
    KeyBinding {
        action: "open_theme",
        combo: "",
    },
];

/// The first action whose binding matches `event`, or `None`.
///
/// Iteration order is the binding table order, so overlapping user bindings
/// resolve deterministically as they do in the keydown listener.
#[must_use]
pub fn matched_action<'a>(
    event: &KeyEvent<'_>,
    bindings: impl IntoIterator<Item = &'a KeyBinding>,
    platform: Platform,
) -> Option<&'a str> {
    bindings
        .into_iter()
        .find(|binding| matches_combo(event, binding.combo, platform))
        .map(|binding| binding.action)
}

// ─── T2111 — accessibility decisions ──────────────────────────────────────────

/// The element under consideration for keyboard enhancement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElementKind {
    /// A genuine button, link or form control: the browser owns it already.
    NativeControl,
    /// A generic, click-only row such as a sidebar item.
    GenericRow,
}

/// Whether a row contains a nested native interactive descendant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedInteractive {
    /// It does: `role="button"` would create an invalid nested button.
    Present,
    /// It does not: the row may announce itself as a button.
    Absent,
}

/// The ARIA role a row may safely be given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowRole {
    /// Announce the row as a button.
    Button,
    /// Make it focusable and activatable, but do not add a role.
    None,
}

/// What the accessibility enhancer must do to one row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusDecision {
    /// Leave the element untouched.
    LeaveAlone,
    /// Add `tabindex`, activation and (when safe) a button role.
    Enhance {
        /// The role to apply, if any.
        role: RowRole,
        /// Whether no visible text or `title` supplies an accessible name.
        needs_name: bool,
    },
}

/// Decides how a row is made keyboard-reachable.
///
/// Native controls are never re-roled. Rows with a nested interactive child
/// are still made focusable and Enter/Space activatable, but keep their
/// existing semantics.
#[must_use]
pub fn focus_decision(
    kind: ElementKind,
    nested: NestedInteractive,
    has_name: bool,
) -> FocusDecision {
    match kind {
        ElementKind::NativeControl => FocusDecision::LeaveAlone,
        ElementKind::GenericRow => FocusDecision::Enhance {
            role: match nested {
                NestedInteractive::Absent => RowRole::Button,
                NestedInteractive::Present => RowRole::None,
            },
            needs_name: !has_name,
        },
    }
}

/// The text colour chosen for a background chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextColor {
    /// Dark ink on a light background.
    Ink,
    /// White on a dark background.
    White,
    /// Unparseable background; keep the theme's foreground.
    Fallback,
}

impl TextColor {
    /// The CSS spelling applied by the caller.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ink => "#111820",
            Self::White => "#ffffff",
            Self::Fallback => "var(--fg)",
        }
    }
}

fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let digits = hex.trim().strip_prefix('#')?;
    let expanded = match digits.len() {
        3 => digits
            .chars()
            .flat_map(|digit| [digit, digit])
            .collect::<String>(),
        6 => digits.to_owned(),
        _ => return None,
    };
    if !expanded.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut rgb = [0_u8; 3];
    for (slot, pair) in rgb.iter_mut().zip(expanded.as_bytes().as_chunks::<2>().0) {
        // The hex-digit check above makes every pair a valid two-digit number.
        let text = std::str::from_utf8(pair).ok()?;
        *slot = u8::from_str_radix(text, 16).ok()?;
    }
    Some(rgb)
}

fn relative_luminance([red, green, blue]: [u8; 3]) -> f64 {
    let channel = |value: u8| {
        let scaled = f64::from(value) / 255.0;
        if scaled <= 0.039_28 {
            scaled / 12.92
        } else {
            ((scaled + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(red) + 0.7152 * channel(green) + 0.0722 * channel(blue)
}

/// The WCAG contrast ratio of two hex colours, or `None` if either is invalid.
#[must_use]
pub fn contrast_ratio(foreground: &str, background: &str) -> Option<f64> {
    let lighter = relative_luminance(parse_hex_rgb(foreground)?);
    let darker = relative_luminance(parse_hex_rgb(background)?);
    let (high, low) = if lighter >= darker {
        (lighter, darker)
    } else {
        (darker, lighter)
    };
    Some((high + 0.05) / (low + 0.05))
}

/// Picks ink or white for a background using `_calReadableTextColor`.
///
/// Compares the background's contrast against white and against dark ink; an
/// invalid colour falls back to the theme foreground rather than guessing.
#[must_use]
pub fn readable_text_color(background: &str) -> TextColor {
    let Some(rgb) = parse_hex_rgb(background) else {
        return TextColor::Fallback;
    };
    let luminance = relative_luminance(rgb);
    let white = (1.0 + 0.05) / (luminance + 0.05);
    // Python's `_calReadableTextColor` hardcodes ink luminance = 0.006 and
    // uses >= (calendar/utils.js:123-124). Computing ink luminance from the
    // literal #111820 gave 0.00877 and a strict '>', shifting the crossover
    // and returning White for #7a7a7a where Python returns Ink.
    let ink = (luminance + 0.05) / (0.006 + 0.05);
    if ink >= white {
        TextColor::Ink
    } else {
        TextColor::White
    }
}
