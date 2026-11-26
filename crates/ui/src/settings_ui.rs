//! Pure decisions for the theme picker, settings shell and remaining widgets.
//!
//! This module owns the *decision* half of T4326, T4329, T4334, T4410 and
//! T4411. It never touches the DOM, local storage, a clock, a database or the
//! network: a caller supplies the already-read values, gets a closed-set answer
//! back, and performs any mutation itself. That split is what makes the
//! security-relevant answers — the censor policy, the AltGr guard, the
//! one-shot tour markers and the two-endpoint compare pre-validation —
//! testable without a browser or a live server.
//!
//! The Python specifications are `static/js/theme.js`,
//! `static/js/settings/sidebar.js`, `static/js/app.js:165-194`,
//! `static/js/{censor,a11y,keyboard-shortcuts,tourHints,tourAutoplay,
//! windowDrag,windowResize,spinner,ui_visibility,section-management,
//! emojiPicker,colorPicker}.js`, `routes/font_routes.py` and
//! `routes/compare/compare_routes.py`. Where the source has a dead branch
//! (top-edge fullscreen in `windowDrag.js:66`, tour autoplay in
//! `tourAutoplay.js:117-123`) the Rust pins the *effective* behaviour rather
//! than the documented one, and says so on the item.
//!
//! The colour arithmetic reuses [`crate::theme`]'s parser and HSL→hex
//! converter instead of re-deriving it: the palette and the syntax colours
//! already live there, and two implementations of the same conversion would
//! drift in the last bit.

use {
    crate::theme::{Theme, hex_to_hsl, hsl_to_hex},
    std::{
        collections::{BTreeMap, BTreeSet},
        fmt,
    },
};

// ---------------------------------------------------------------------------
// T4326 — theme picker: palette, advanced colours, harmony, export/import
// ---------------------------------------------------------------------------

/// The theme selected when nothing is stored (`theme.js:34`).
pub const DEFAULT_THEME_NAME: &str = "dark";
/// `theme.js:35`.
pub const THEME_STORAGE_KEY: &str = "odysseus-theme";
/// `theme.js:36`.
pub const CUSTOM_THEMES_STORAGE_KEY: &str = "odysseus-custom-themes";
/// `theme.js:46` — new themes past this many are refused, overwrites are not.
pub const MAX_CUSTOM_THEMES: usize = 8;
/// `theme.js:44`.
pub const DEFAULT_FONT: &str = "mono";
/// `theme.js:45`.
pub const DEFAULT_DENSITY: &str = "comfortable";
/// `theme.js:394`.
pub const UI_SCALE_STORAGE_KEY: &str = "odysseus-ui-scale";
/// `theme.js:395`; only `125` has a live class, the rest are legacy values.
pub const DEFAULT_UI_SCALE: &str = "100";
/// The accent used when a theme has none (`theme.js:263`).
pub const FALLBACK_ACCENT: &str = "#e06c75";

/// The five editable base colours.
///
/// Owned strings because the picker edits them as JSON; [`From<&Theme>`]
/// converts the static palette without a second source of truth.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ThemeColors {
    /// Page background.
    pub bg: String,
    /// Primary text.
    pub fg: String,
    /// Panel background.
    pub panel: String,
    /// Border colour.
    pub border: String,
    /// Accent hue.
    pub red: String,
    /// User-set advanced overrides, kept verbatim for export/import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advanced: Option<BTreeMap<AdvancedKey, String>>,
}

impl ThemeColors {
    /// Validates five `#rrggbb` values at the boundary.
    ///
    /// Keeping the original casing is deliberate: the browser uses the string
    /// verbatim as a CSS value, and the export bytes are part of the format.
    #[must_use]
    pub fn parse(bg: &str, fg: &str, panel: &str, border: &str, red: &str) -> Option<Self> {
        let values = [bg, fg, panel, border, red];
        if !values.iter().all(|value| is_hex_color(value)) {
            return None;
        }
        Some(Self {
            bg: bg.to_owned(),
            fg: fg.to_owned(),
            panel: panel.to_owned(),
            border: border.to_owned(),
            red: red.to_owned(),
            advanced: None,
        })
    }

    /// The accent, with the JS `c.red || '#e06c75'` fallback.
    #[must_use]
    pub fn accent(&self) -> &str {
        if self.red.is_empty() {
            FALLBACK_ACCENT
        } else {
            &self.red
        }
    }
}

impl From<&Theme> for ThemeColors {
    fn from(theme: &Theme) -> Self {
        Self {
            bg: theme.bg.to_owned(),
            fg: theme.fg.to_owned(),
            panel: theme.panel.to_owned(),
            border: theme.border.to_owned(),
            red: theme.red.to_owned(),
            advanced: None,
        }
    }
}

/// A `const` string comparison for [`AdvancedKey::parse_key`].
const fn eq_str(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if left[i] != right[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// The exact hex test used by the import validator (`theme.js:1322`).
#[must_use]
pub fn is_hex_color(value: &str) -> bool {
    let Some(body) = value.strip_prefix('#') else {
        return false;
    };
    body.len() == 6 && body.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The 14 advanced picker keys in `ADV_KEYS` order (`theme.js:182-197`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum AdvancedKey {
    /// `--user-bubble-bg`.
    UserBubbleBg,
    /// `--ai-bubble-bg`.
    AiBubbleBg,
    /// `--bubble-border`.
    BubbleBorder,
    /// `--sidebar-bg`.
    SidebarBg,
    /// `--brand-color`.
    BrandColor,
    /// `--brand-mix-to`.
    BrandMixTo,
    /// `--hamburger-color`.
    HamburgerColor,
    /// `--input-bg`.
    InputBg,
    /// `--input-border`.
    InputBorder,
    /// `--send-btn-bg`.
    SendBtnBg,
    /// `--send-btn-hover`.
    SendBtnHover,
    /// `--code-bg`.
    CodeBg,
    /// `--code-fg`.
    CodeFg,
    /// `--toggle-active`.
    ToggleActive,
}

impl AdvancedKey {
    /// All 14 keys, in the order the JS applies them.
    pub const ALL: [Self; 14] = [
        Self::UserBubbleBg,
        Self::AiBubbleBg,
        Self::BubbleBorder,
        Self::SidebarBg,
        Self::BrandColor,
        Self::BrandMixTo,
        Self::HamburgerColor,
        Self::InputBg,
        Self::InputBorder,
        Self::SendBtnBg,
        Self::SendBtnHover,
        Self::CodeBg,
        Self::CodeFg,
        Self::ToggleActive,
    ];

    /// The picker id suffix / JSON key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserBubbleBg => "userBubbleBg",
            Self::AiBubbleBg => "aiBubbleBg",
            Self::BubbleBorder => "bubbleBorder",
            Self::SidebarBg => "sidebarBg",
            Self::BrandColor => "brandColor",
            Self::BrandMixTo => "brandMixTo",
            Self::HamburgerColor => "hamburgerColor",
            Self::InputBg => "inputBg",
            Self::InputBorder => "inputBorder",
            Self::SendBtnBg => "sendBtnBg",
            Self::SendBtnHover => "sendBtnHover",
            Self::CodeBg => "codeBg",
            Self::CodeFg => "codeFg",
            Self::ToggleActive => "toggleActive",
        }
    }

    /// The CSS custom property this key writes.
    #[must_use]
    pub const fn css_var(self) -> &'static str {
        match self {
            Self::UserBubbleBg => "--user-bubble-bg",
            Self::AiBubbleBg => "--ai-bubble-bg",
            Self::BubbleBorder => "--bubble-border",
            Self::SidebarBg => "--sidebar-bg",
            Self::BrandColor => "--brand-color",
            Self::BrandMixTo => "--brand-mix-to",
            Self::HamburgerColor => "--hamburger-color",
            Self::InputBg => "--input-bg",
            Self::InputBorder => "--input-border",
            Self::SendBtnBg => "--send-btn-bg",
            Self::SendBtnHover => "--send-btn-hover",
            Self::CodeBg => "--code-bg",
            Self::CodeFg => "--code-fg",
            Self::ToggleActive => "--toggle-active",
        }
    }

    /// Parses a JSON key, ignoring keys outside the 14-key set.
    #[must_use]
    pub const fn parse_key(key: &str) -> Option<Self> {
        let mut i = 0;
        while i < Self::ALL.len() {
            let candidate = Self::ALL[i];
            if eq_str(candidate.as_str(), key) {
                return Some(candidate);
            }
            i += 1;
        }
        None
    }

    /// The settings-group label shown next to the picker.
    #[must_use]
    pub const fn group(self) -> &'static str {
        match self {
            Self::UserBubbleBg | Self::AiBubbleBg | Self::BubbleBorder => "Chat Bubbles",
            Self::SidebarBg | Self::BrandColor | Self::BrandMixTo | Self::HamburgerColor => {
                "Sidebar"
            }
            Self::InputBg | Self::InputBorder | Self::SendBtnBg | Self::SendBtnHover => {
                "Chat Input / Prompt Area"
            }
            Self::CodeBg | Self::CodeFg => "Code Blocks",
            Self::ToggleActive => "Controls",
        }
    }
}

/// The defaults `computeAdvancedDefaults` derives from the five base colours.
///
/// `codeBg` is the only derived value: it is the syntax background, i.e. the
/// page background nudged 4 lightness points away from itself. An unparsable
/// background takes the JS `hexToRgb` fallback of black, hence `#000000`.
#[must_use]
pub fn advanced_defaults(colors: &ThemeColors) -> BTreeMap<AdvancedKey, String> {
    let code_bg = hex_to_hsl(&colors.bg).map_or_else(
        || "#000000".to_owned(),
        |[h, s, l]| {
            let code_l = if l < 50.0 {
                (l - 4.0).max(0.0)
            } else {
                (l + 4.0).min(100.0)
            };
            hsl_to_hex(h, s, code_l)
        },
    );
    let accent = colors.accent().to_owned();

    BTreeMap::from([
        (AdvancedKey::UserBubbleBg, colors.bg.clone()),
        (AdvancedKey::AiBubbleBg, colors.panel.clone()),
        (AdvancedKey::BubbleBorder, colors.border.clone()),
        (AdvancedKey::SidebarBg, colors.panel.clone()),
        (AdvancedKey::BrandColor, accent.clone()),
        (AdvancedKey::BrandMixTo, colors.fg.clone()),
        (AdvancedKey::HamburgerColor, colors.fg.clone()),
        (AdvancedKey::InputBg, colors.panel.clone()),
        (AdvancedKey::InputBorder, colors.border.clone()),
        (AdvancedKey::SendBtnBg, accent.clone()),
        (AdvancedKey::SendBtnHover, accent.clone()),
        (AdvancedKey::CodeBg, code_bg),
        (AdvancedKey::CodeFg, colors.fg.clone()),
        (AdvancedKey::ToggleActive, accent),
    ])
}

/// Resolves every advanced key to the CSS property/value pair the theme
/// picker writes, in `ADV_KEYS` order.
///
/// A caller-supplied empty string is *not* an override: `theme.js:287` uses
/// `adv[key] || defaults[key]`, so `""` falls back to the derived default.
#[must_use]
pub fn resolved_advanced(
    colors: &ThemeColors,
    overrides: &BTreeMap<AdvancedKey, String>,
) -> Vec<(&'static str, String)> {
    let defaults = advanced_defaults(colors);
    AdvancedKey::ALL
        .iter()
        .map(|key| {
            let value = overrides
                .get(key)
                .filter(|value| !value.is_empty())
                .cloned()
                .or_else(|| defaults.get(key).cloned())
                .unwrap_or_default();
            (key.css_var(), value)
        })
        .collect()
}

/// The four generator modes of `generateHarmonyColors` (`theme.js:220-255`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HarmonyType {
    /// Opposite hue on the wheel.
    Complementary,
    /// Hue shifted ±30°.
    Analogous,
    /// Hue shifted ±120°.
    Triadic,
    /// The accent hue throughout.
    Monochromatic,
}

impl HarmonyType {
    /// Select values from the picker (`theme.js:1232`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "complementary" => Some(Self::Complementary),
            "analogous" => Some(Self::Analogous),
            "triadic" => Some(Self::Triadic),
            "monochromatic" => Some(Self::Monochromatic),
            _ => None,
        }
    }
}

/// The light/dark half of the harmony generator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMode {
    /// Dark background, light text.
    Dark,
    /// Light background, dark text.
    Light,
}

impl ColorMode {
    /// Select values from the picker (`theme.js:1233`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            _ => None,
        }
    }
}

/// Generates a complete palette from one accent, or `None` for a malformed
/// accent (a valid palette is better than black-on-black defaults).
#[must_use]
pub fn harmony_colors(accent: &str, kind: HarmonyType, mode: ColorMode) -> Option<ThemeColors> {
    let [h, s, _] = hex_to_hsl(accent)?;
    let dark = mode == ColorMode::Dark;
    let (bg_h, bg_s, bg_l, fg_s, fg_l, panel_l, border_h, border_s, border_l) = match kind {
        HarmonyType::Complementary => (
            h,
            (s * 0.15).max(3.0),
            if dark { 13.0 } else { 95.0 },
            (s * 0.2).max(5.0),
            if dark { 85.0 } else { 15.0 },
            if dark { 8.0 } else { 98.0 },
            h,
            (s * 0.25).max(8.0),
            if dark { 28.0 } else { 75.0 },
        ),
        HarmonyType::Analogous => (
            (h - 30.0).rem_euclid(360.0),
            (s * 0.12).max(3.0),
            if dark { 14.0 } else { 95.0 },
            (s * 0.15).max(5.0),
            if dark { 84.0 } else { 18.0 },
            if dark { 9.0 } else { 97.0 },
            (h + 30.0).rem_euclid(360.0),
            (s * 0.3).max(10.0),
            if dark { 30.0 } else { 72.0 },
        ),
        HarmonyType::Triadic => (
            (h + 240.0).rem_euclid(360.0),
            (s * 0.1).max(2.0),
            if dark { 13.0 } else { 96.0 },
            (s * 0.18).max(5.0),
            if dark { 86.0 } else { 14.0 },
            if dark { 8.0 } else { 99.0 },
            (h + 120.0).rem_euclid(360.0),
            (s * 0.2).max(8.0),
            if dark { 28.0 } else { 74.0 },
        ),
        HarmonyType::Monochromatic => (
            h,
            (s * 0.08).max(2.0),
            if dark { 12.0 } else { 96.0 },
            (s * 0.15).max(5.0),
            if dark { 87.0 } else { 13.0 },
            if dark { 7.0 } else { 99.0 },
            h,
            (s * 0.2).max(6.0),
            if dark { 26.0 } else { 76.0 },
        ),
    };

    Some(ThemeColors {
        bg: hsl_to_hex(bg_h, bg_s, bg_l),
        fg: hsl_to_hex(h, fg_s, fg_l),
        panel: hsl_to_hex(bg_h, bg_s * 0.6, panel_l),
        border: hsl_to_hex(border_h, border_s, border_l),
        red: accent.to_owned(),
        advanced: None,
    })
}

/// The nine background patterns: two static, seven animated
/// (`theme.js:405-411`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BgPattern {
    /// No pattern.
    None,
    /// CSS dots.
    Dots,
    /// Animated synapses.
    Synapse,
    /// Animated rain.
    Rain,
    /// Animated constellations.
    Constellations,
    /// Animated Perlin flow.
    PerlinFlow,
    /// Animated falling petals.
    Petals,
    /// Animated sparkles.
    Sparkles,
    /// Animated embers.
    Embers,
}

impl BgPattern {
    /// All nine, in the class-list order of `_BG_CLASSES`.
    pub const ALL: [Self; 9] = [
        Self::None,
        Self::Dots,
        Self::Synapse,
        Self::Rain,
        Self::Constellations,
        Self::PerlinFlow,
        Self::Petals,
        Self::Sparkles,
        Self::Embers,
    ];
    /// The seven canvas-driven patterns (`_CANVAS_PATTERNS`).
    pub const ANIMATED: [Self; 7] = [
        Self::Synapse,
        Self::Rain,
        Self::Constellations,
        Self::PerlinFlow,
        Self::Petals,
        Self::Sparkles,
        Self::Embers,
    ];

    /// The stored token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Dots => "dots",
            Self::Synapse => "synapse",
            Self::Rain => "rain",
            Self::Constellations => "constellations",
            Self::PerlinFlow => "perlin-flow",
            Self::Petals => "petals",
            Self::Sparkles => "sparkles",
            Self::Embers => "embers",
        }
    }

    /// Parses a stored token, falling back to `none` as `applyBgPattern` does.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "dots" => Self::Dots,
            "synapse" => Self::Synapse,
            "rain" => Self::Rain,
            "constellations" => Self::Constellations,
            "perlin-flow" => Self::PerlinFlow,
            "petals" => Self::Petals,
            "sparkles" => Self::Sparkles,
            "embers" => Self::Embers,
            _ => Self::None,
        }
    }

    /// Whether the intensity/size sliders do anything for this pattern.
    #[must_use]
    pub const fn effect_sliders_visible(self) -> bool {
        !matches!(self, Self::None | Self::Dots)
    }

    /// The canvas element an animated pattern installs.
    #[must_use]
    pub const fn canvas_id(self) -> Option<&'static str> {
        match self {
            Self::Synapse => Some("synapse-canvas"),
            Self::Rain => Some("rain-canvas"),
            Self::Constellations => Some("constellations-canvas"),
            Self::PerlinFlow => Some("perlin-flow-canvas"),
            Self::Petals => Some("petals-canvas"),
            Self::Sparkles => Some("sparkles-canvas"),
            Self::Embers => Some("embers-canvas"),
            Self::None | Self::Dots => None,
        }
    }
}

/// The three density classes (`theme.js:376-389`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Density {
    /// Compact rows.
    Compact,
    /// Default; has no class.
    Comfortable,
    /// Spacious rows.
    Spacious,
}

impl Density {
    /// Parses a stored density; unknown values use the default.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "compact" => Self::Compact,
            "spacious" => Self::Spacious,
            _ => Self::Comfortable,
        }
    }

    /// The class to add, if any.
    #[must_use]
    pub const fn class(self) -> Option<&'static str> {
        match self {
            Self::Compact => Some("density-compact"),
            Self::Comfortable => None,
            Self::Spacious => Some("density-spacious"),
        }
    }
}

/// Built-in font stacks in `FONT_MAP` order (`theme.js:38-43`).
pub const FONT_STACKS: [(&str, &str); 4] = [
    ("mono", "'Fira Code', monospace"),
    ("sans", "system-ui, -apple-system, 'Segoe UI', sans-serif"),
    ("serif", "Georgia, 'Times New Roman', serif"),
    ("opendyslexic", "'OpenDyslexic', sans-serif"),
];

/// How a font selection resolves, including any `@font-face` injection the
/// caller must perform before applying the family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FontResolution {
    /// The CSS `font-family` value.
    pub family: String,
    /// The custom family whose face must be injected, if any.
    pub inject_face: Option<String>,
}

/// Resolves a font choice against the discovered custom families.
///
/// Unknown fonts fall back to the built-in mono stack rather than emitting an
/// unquoted attacker-controlled CSS string (`theme.js:379-386`).
#[must_use]
pub fn font_resolution(font: Option<&str>, custom: &BTreeSet<String>) -> FontResolution {
    let Some(name) = font.filter(|name| !name.is_empty()) else {
        return FontResolution {
            family: FONT_STACKS[0].1.to_owned(),
            inject_face: None,
        };
    };
    if let Some((_, stack)) = FONT_STACKS.iter().find(|(id, _)| *id == name) {
        return FontResolution {
            family: (*stack).to_owned(),
            inject_face: None,
        };
    }
    if custom.contains(name) {
        return FontResolution {
            family: format!("'{name}', sans-serif"),
            inject_face: Some(name.to_owned()),
        };
    }
    FontResolution {
        family: FONT_STACKS[0].1.to_owned(),
        inject_face: None,
    }
}

/// The CSS `format()` token for a discovered font file (`theme.js:368`).
#[must_use]
pub fn font_format(ext: &str) -> Option<&'static str> {
    match ext {
        "woff2" => Some("woff2"),
        "woff" => Some("woff"),
        "ttf" => Some("truetype"),
        "otf" => Some("opentype"),
        _ => None,
    }
}

/// The legacy scale classes removed before applying the one live class
/// (`theme.js:400-402`).
pub const UI_SCALE_LEGACY_CLASSES: [&str; 3] = ["ui-scale-110", "ui-scale-125", "ui-scale-140"];

/// Only `125` still has a live class; a stored `110`/`140` applies nothing and
/// must not leave its old class behind.
#[must_use]
pub fn ui_scale_class(scale: &str) -> Option<&'static str> {
    match scale {
        "125" => Some("ui-scale-125"),
        _ => None,
    }
}

/// `applyBgEffectIntensity`: default 1, NaN → 1, clamped to `0..=1`.
#[must_use]
pub fn bg_effect_intensity(value: Option<f64>) -> f64 {
    match value {
        Some(v) if v.is_finite() => v.clamp(0.0, 1.0),
        _ => 1.0,
    }
}

/// `applyBgEffectSize`: default 1, NaN → 1, clamped to `0.2..=3`.
///
/// The comment in the JS says `0.3..2.5`, but the executable bound at
/// `theme.js:425` is `0.2..3`; the code is the specification.
#[must_use]
pub fn bg_effect_size(value: Option<f64>) -> f64 {
    match value {
        Some(v) if v.is_finite() => v.clamp(0.2, 3.0),
        _ => 1.0,
    }
}

/// Per-theme defaults from `THEME_DEFAULT_PATTERN`, `_EFFECT_COLOR`,
/// `_INTENSITY` and `_FROSTED` (`theme.js:49-82`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThemeDefaults {
    /// Pattern used when the saved theme has none.
    pub pattern: BgPattern,
    /// Effect colour overriding `--fg`, if any.
    pub effect_color: Option<&'static str>,
    /// Effect intensity, default 1.
    pub intensity: f64,
    /// Frosted glass on by default, for exactly one theme.
    pub frosted: bool,
}

impl Default for ThemeDefaults {
    fn default() -> Self {
        Self {
            pattern: BgPattern::None,
            effect_color: None,
            intensity: 1.0,
            frosted: false,
        }
    }
}

const THEME_DEFAULT_PATTERNS: [(&str, BgPattern); 12] = [
    ("dark", BgPattern::None),
    ("light", BgPattern::Dots),
    ("midnight", BgPattern::Rain),
    ("paper", BgPattern::Dots),
    ("cyberpunk", BgPattern::Synapse),
    ("retrowave", BgPattern::Embers),
    ("forest", BgPattern::Petals),
    ("ocean", BgPattern::Constellations),
    ("terminal", BgPattern::PerlinFlow),
    ("organs", BgPattern::Rain),
    ("ume", BgPattern::Petals),
    ("cute", BgPattern::Sparkles),
];

const THEME_DEFAULT_EFFECT_COLORS: [(&str, &str); 4] = [
    ("midnight", "#ffffff"),
    ("organs", "#451616"),
    ("cute", "#ff8cb8"),
    ("ume", "#f5a0c0"),
];

const THEME_DEFAULT_INTENSITIES: [(&str, f64); 3] =
    [("midnight", 0.5), ("terminal", 0.8), ("organs", 0.65)];

/// Looks up the defaults for a theme name; unlisted themes use
/// [`ThemeDefaults::default`].
#[must_use]
pub fn theme_defaults(name: &str) -> ThemeDefaults {
    ThemeDefaults {
        pattern: THEME_DEFAULT_PATTERNS
            .iter()
            .find(|(id, _)| *id == name)
            .map_or(BgPattern::None, |(_, pattern)| *pattern),
        effect_color: THEME_DEFAULT_EFFECT_COLORS
            .iter()
            .find(|(id, _)| *id == name)
            .map(|(_, color)| *color),
        intensity: THEME_DEFAULT_INTENSITIES
            .iter()
            .find(|(id, _)| *id == name)
            .map_or(1.0, |(_, value)| *value),
        frosted: name == "lavender",
    }
}

/// The two preset renames in `getSaved` (`theme.js:460-466`).
#[must_use]
pub fn migrate_theme_name(name: &str) -> &str {
    match name {
        "chatgpt" => "gpt",
        "sakura" => "ume",
        other => other,
    }
}

/// The persisted shape of a theme (`theme.js:469-482`).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SavedTheme {
    /// Preset name, or slug for an imported/custom theme.
    pub name: String,
    /// The five base colours plus optional advanced overrides.
    pub colors: ThemeColors,
    /// Non-default font, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    /// Non-default density, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub density: Option<String>,
    /// Non-`none` background pattern, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_pattern: Option<String>,
    /// Effect colour, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_effect_color: Option<String>,
    /// Any intensity other than 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_effect_intensity: Option<f64>,
    /// Any size other than 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg_effect_size: Option<f64>,
    /// Only `true` is stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frosted: Option<bool>,
}

/// The optional fields of `save(name, colors, opts)`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ThemeOptions {
    /// Font id or custom family.
    pub font: Option<&'static str>,
    /// Density id.
    pub density: Option<&'static str>,
    /// Background pattern id.
    pub bg_pattern: Option<&'static str>,
    /// Effect colour.
    pub bg_effect_color: Option<&'static str>,
    /// Effect intensity.
    pub bg_effect_intensity: Option<f64>,
    /// Effect size.
    pub bg_effect_size: Option<f64>,
    /// Frosted-glass toggle.
    pub frosted: Option<bool>,
}

/// Builds the persisted theme, omitting every default-valued option exactly as
/// `theme.js:469-482` does.
#[must_use]
#[expect(
    clippy::float_cmp,
    reason = "1.0 is the exact default sentinel written by theme.js:476-477; a tolerance would persist a value the JS omits"
)]
pub fn save_theme(name: &str, colors: &ThemeColors, options: &ThemeOptions) -> SavedTheme {
    SavedTheme {
        name: name.to_owned(),
        colors: colors.clone(),
        font: options
            .font
            .filter(|font| *font != DEFAULT_FONT)
            .map(str::to_owned),
        density: options
            .density
            .filter(|density| *density != DEFAULT_DENSITY)
            .map(str::to_owned),
        bg_pattern: options
            .bg_pattern
            .filter(|pattern| *pattern != BgPattern::None.as_str() && !pattern.is_empty())
            .map(str::to_owned),
        bg_effect_color: options
            .bg_effect_color
            .filter(|color| !color.is_empty())
            .map(str::to_owned),
        bg_effect_intensity: options.bg_effect_intensity.filter(|value| *value != 1.0),
        bg_effect_size: options.bg_effect_size.filter(|value| *value != 1.0),
        frosted: options.frosted.filter(|on| *on),
    }
}

/// Parses stored JSON and applies the two preset migrations. `None` mirrors
/// `Storage.getJSON` on malformed/absent data.
#[must_use]
pub fn load_saved_theme(json: &str) -> Option<SavedTheme> {
    let mut saved: SavedTheme = serde_json::from_str(json).ok()?;
    saved.name = migrate_theme_name(&saved.name).to_owned();
    Some(saved)
}

/// The `PUT /api/prefs/theme` body; a pure serialisation helper.
///
/// # Errors
/// Returns the serializer error if the theme cannot be encoded as JSON.
pub fn theme_sync_body(saved: &SavedTheme) -> Result<String, serde_json::Error> {
    serde_json::to_string(&serde_json::json!({ "value": saved }))
}

/// Custom themes, keyed by name as in `CUSTOM_THEMES_KEY`.
pub type CustomThemeMap = BTreeMap<String, SavedTheme>;

/// The result of `saveCustomTheme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CustomThemeSave {
    /// Written and synced.
    Saved,
    /// A new theme past [`MAX_CUSTOM_THEMES`] was refused.
    Limit,
}

/// Saves a custom theme; an existing name may always be overwritten
/// (`theme.js:91-112`).
#[must_use]
pub fn save_custom_theme(
    themes: &mut CustomThemeMap,
    name: &str,
    colors: &ThemeColors,
    options: &ThemeOptions,
) -> CustomThemeSave {
    if !themes.contains_key(name) && themes.len() >= MAX_CUSTOM_THEMES {
        return CustomThemeSave::Limit;
    }
    let mut entry = save_theme(name, colors, options);
    // Unlike `save`, `saveCustomTheme` keeps an explicit `frosted: false` and
    // keeps intensity/size 1.0 — the entry is the whole user-edited object.
    entry.frosted = options.frosted;
    entry.bg_effect_intensity = options.bg_effect_intensity;
    entry.bg_effect_size = options.bg_effect_size;
    themes.insert(name.to_owned(), entry);
    CustomThemeSave::Saved
}

/// Deletes a custom theme; deleting a missing name is a no-op.
pub fn delete_custom_theme(themes: &mut CustomThemeMap, name: &str) {
    themes.remove(name);
}

/// The `PUT /api/prefs/custom-themes` body (`theme.js:120-129`).
///
/// # Errors
/// Returns the serializer error if the theme map cannot be encoded as JSON.
pub fn custom_themes_sync_body(themes: &CustomThemeMap) -> Result<String, serde_json::Error> {
    serde_json::to_string(&serde_json::json!({ "value": themes }))
}

/// Why an imported theme was refused, in the order the JS checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportError {
    /// `JSON.parse` failed.
    InvalidJson,
    /// One or more of `bg`, `fg`, `panel`, `border`, `red`.
    Missing(Vec<&'static str>),
    /// The named field is not `#rrggbb`.
    BadHex(&'static str),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson => f.write_str("Invalid JSON."),
            Self::Missing(keys) => write!(f, "Missing: {}", keys.join(", ")),
            Self::BadHex(key) => write!(f, "Bad hex for {key}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// A validated import, ready for `saveCustomTheme` and `save`.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedTheme {
    /// The generated slug, also used as the saved name.
    pub slug: String,
    /// The accepted colours and options.
    pub saved: SavedTheme,
}

/// `name.toLowerCase().replace(/\s+/g,'-').replace(/[^a-z0-9-]/g,'') || 'imported'`.
#[must_use]
pub fn theme_slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut pending_dash = false;
    for ch in name.to_lowercase().chars() {
        if ch.is_whitespace() {
            pending_dash = !out.is_empty();
        } else if ch.is_ascii_alphanumeric() || ch == '-' {
            if pending_dash {
                out.push('-');
                pending_dash = false;
            }
            out.push(ch);
        }
    }
    if out.is_empty() {
        "imported".to_owned()
    } else {
        out
    }
}

/// Validates the import text at `theme.js:1312-1340`.
///
/// Extra keys are ignored: only the five required colours and an object-valued
/// `advanced` block are copied into the resulting theme.
///
/// # Errors
/// Returns [`ImportError::InvalidJson`], [`ImportError::Missing`] or
/// [`ImportError::BadHex`] in the same order the JS validator checks them.
pub fn import_theme(text: &str) -> Result<ImportedTheme, ImportError> {
    use serde_json::Value;

    let parsed: Value = serde_json::from_str(text.trim()).map_err(|_| ImportError::InvalidJson)?;
    let root = match &parsed {
        Value::Object(map) => Some(map),
        _ => None,
    };
    let colors_obj = match parsed.get("colors") {
        Some(Value::Object(map)) => Some(map),
        Some(_) => None,
        None => root,
    };
    let Some(colors_obj) = colors_obj else {
        return Err(ImportError::Missing(vec![
            "bg", "fg", "panel", "border", "red",
        ]));
    };
    let keys = ["bg", "fg", "panel", "border", "red"];
    let missing: Vec<&'static str> = keys
        .iter()
        .copied()
        .filter(|key| {
            colors_obj
                .get(*key)
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
        })
        .collect();
    if !missing.is_empty() {
        return Err(ImportError::Missing(missing));
    }
    let values: BTreeMap<&'static str, String> = keys
        .iter()
        .map(|key| {
            (
                *key,
                colors_obj[*key].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    for key in keys {
        if !is_hex_color(&values[key]) {
            return Err(ImportError::BadHex(key));
        }
    }

    let mut color_data = ThemeColors {
        bg: values["bg"].clone(),
        fg: values["fg"].clone(),
        panel: values["panel"].clone(),
        border: values["border"].clone(),
        red: values["red"].clone(),
        advanced: None,
    };
    if let Some(Value::Object(advanced)) = colors_obj.get("advanced") {
        for (key, value) in advanced {
            if let (Some(key), Some(value)) = (
                AdvancedKey::parse_key(key),
                value.as_str().filter(|v| is_hex_color(v)),
            ) {
                color_data
                    .advanced
                    .get_or_insert_with(BTreeMap::new)
                    .insert(key, value.to_owned());
            }
        }
    }

    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("imported");
    let slug = theme_slug(name);
    let saved = SavedTheme {
        name: slug.clone(),
        colors: color_data,
        font: parsed
            .get("font")
            .and_then(Value::as_str)
            .filter(|font| !font.is_empty())
            .map(str::to_owned),
        density: parsed
            .get("density")
            .and_then(Value::as_str)
            .filter(|density| !density.is_empty())
            .map(str::to_owned),
        bg_pattern: parsed
            .get("bgPattern")
            .and_then(Value::as_str)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_owned),
        bg_effect_color: parsed
            .get("bgEffectColor")
            .and_then(Value::as_str)
            .filter(|color| !color.is_empty())
            .map(str::to_owned),
        bg_effect_intensity: None,
        bg_effect_size: None,
        frosted: None,
    };
    Ok(ImportedTheme { slug, saved })
}

/// Builds the exported object (`theme.js:1272-1295`).
///
/// Intensity and frosted state are deliberately not exported: the JS reads
/// only name, colours, font, density, pattern and effect colour.
#[must_use]
pub fn export_theme(
    current: Option<&SavedTheme>,
    colors: &ThemeColors,
    advanced: Option<&BTreeMap<AdvancedKey, String>>,
) -> SavedTheme {
    let mut colors = colors.clone();
    if let Some(advanced) = advanced.filter(|map| !map.is_empty()) {
        colors.advanced = Some(advanced.clone());
    }
    SavedTheme {
        name: current.map_or_else(|| "custom".to_owned(), |saved| saved.name.clone()),
        colors,
        font: current.and_then(|saved| saved.font.clone()),
        density: current.and_then(|saved| saved.density.clone()),
        bg_pattern: current.and_then(|saved| saved.bg_pattern.clone()),
        bg_effect_color: current.and_then(|saved| saved.bg_effect_color.clone()),
        bg_effect_intensity: None,
        bg_effect_size: None,
        frosted: None,
    }
}

/// Serialises an export as the pretty JSON the browser downloads.
///
/// # Errors
/// Returns the serializer error if the theme cannot be encoded as JSON.
pub fn export_theme_json(theme: &SavedTheme) -> Result<String, serde_json::Error> {
    serde_json::to_string_pretty(theme)
}

/// The 22 hover-to-highlight mappings (`theme.js:1364-1387`).
///
/// Note that four ids (`sectionAccent`, `toggleBg`, `accentPrimary`,
/// `accentError`) name pickers outside the 14-key advanced set; the map is
/// transcribed as-is rather than silently narrowed.
pub const THEME_ZONE_MAP: [(&str, &str); 22] = [
    ("clr-bg", "body"),
    ("clr-fg", ".msg .body, .chat-input-bar"),
    ("clr-panel", ".sidebar"),
    ("clr-border", ".chat-input-bar, .sidebar, .msg .body"),
    ("clr-red", ".send-btn, .icon-rail-btn.active"),
    ("theme-bg-effect-color", "body"),
    ("adv-userBubbleBg", ".msg.msg-user .body"),
    ("adv-aiBubbleBg", ".msg.msg-ai .body"),
    ("adv-bubbleBorder", ".msg .body"),
    ("adv-sidebarBg", ".sidebar"),
    ("adv-sectionAccent", ".sidebar h4"),
    ("adv-brandColor", "#sidebar-brand-btn"),
    ("adv-inputBg", "#message"),
    ("adv-inputBorder", ".chat-input-bar"),
    ("adv-sendBtnBg", ".send-btn"),
    ("adv-sendBtnHover", ".send-btn"),
    ("adv-codeBg", "pre, code"),
    ("adv-codeFg", "pre code, p code"),
    ("adv-toggleBg", ".mode-toggle, .admin-switch"),
    (
        "adv-toggleActive",
        ".mode-toggle-btn.active, .admin-switch input:checked + .admin-slider",
    ),
    ("adv-accentPrimary", ".send-btn, .icon-rail-btn.active"),
    ("adv-accentError", ".toast.error"),
];

/// Looks up the selector for a colour-input id.
#[must_use]
pub fn zone_selector(input_id: &str) -> Option<&'static str> {
    THEME_ZONE_MAP
        .iter()
        .find(|(id, _)| *id == input_id)
        .map(|(_, selector)| *selector)
}

/// Whether an overlay should be drawn: never inside the theme modal itself,
/// and never for a zero-size element (`theme.js:1393-1400`).
#[must_use]
pub fn zone_highlight_visible(inside_theme_modal: bool, width: f64, height: f64) -> bool {
    !inside_theme_modal && width >= 2.0 && height >= 2.0
}

// ---------------------------------------------------------------------------
// T4329 — settings sidebar width/collapse, ARIA slider, rail hover labels
// ---------------------------------------------------------------------------

/// `settings/sidebar.js:1-2`.
pub const SETTINGS_SIDEBAR_WIDTH_KEY: &str = "odysseus-settings-sidebar-width";
/// `settings/sidebar.js:2`.
pub const SETTINGS_SIDEBAR_COLLAPSED_KEY: &str = "odysseus-settings-sidebar-collapsed";
/// `settings/sidebar.js:4`.
pub const SETTINGS_SIDEBAR_DEFAULT_WIDTH: f64 = 220.0;
/// `settings/sidebar.js:5`.
pub const SETTINGS_SIDEBAR_MIN_WIDTH: f64 = 150.0;
/// `settings/sidebar.js:6`.
pub const SETTINGS_SIDEBAR_MAX_WIDTH: f64 = 340.0;
/// `settings/sidebar.js:7`.
pub const SETTINGS_SIDEBAR_COLLAPSE_THRESHOLD: f64 = 110.0;
/// The narrowest width shown while dragging below the collapse threshold
/// (`settings/sidebar.js:180`).
pub const SETTINGS_SIDEBAR_GHOST_MIN_WIDTH: f64 = 34.0;
/// The container breakpoint above which the sidebar is vertical
/// (`settings/sidebar.js:78`).
pub const SETTINGS_SIDEBAR_DESKTOP_BREAKPOINT: f64 = 620.0;
/// Keyboard resize step (`settings/sidebar.js:222`).
pub const SETTINGS_SIDEBAR_KEYBOARD_STEP: f64 = 16.0;

/// Clamps a width like `clampWidth`: non-finite values mean "use the default",
/// not the minimum (`settings/sidebar.js:11-18`).
#[must_use]
pub fn clamp_settings_sidebar_width(value: f64) -> f64 {
    if !value.is_finite() {
        return SETTINGS_SIDEBAR_DEFAULT_WIDTH;
    }
    value.clamp(SETTINGS_SIDEBAR_MIN_WIDTH, SETTINGS_SIDEBAR_MAX_WIDTH)
}

/// Reads a stored width: blank, absent and unparsable all use the default.
#[must_use]
pub fn stored_settings_sidebar_width(stored: Option<&str>) -> f64 {
    let Some(raw) = stored else {
        return SETTINGS_SIDEBAR_DEFAULT_WIDTH;
    };
    if raw.trim().is_empty() {
        return SETTINGS_SIDEBAR_DEFAULT_WIDTH;
    }
    clamp_settings_sidebar_width(raw.trim().parse().unwrap_or(f64::NAN))
}

/// Only the literal `"1"` means collapsed; `"true"` and `"0"` do not
/// (`settings/sidebar.js:32-38`).
#[must_use]
pub fn stored_settings_sidebar_collapsed(stored: Option<&str>) -> bool {
    matches!(stored, Some("1"))
}

/// `String(Math.round(width))` — Rust's `round` has the same half-away-from-zero
/// behaviour as JS for non-negative widths.
#[must_use]
pub fn settings_sidebar_width_storage_value(width: f64) -> String {
    format!("{}", width.round())
}

/// `collapsed ? '1' : '0'`.
#[must_use]
pub const fn settings_sidebar_collapsed_storage_value(collapsed: bool) -> &'static str {
    if collapsed { "1" } else { "0" }
}

/// The ARIA slider attributes of the resize handle
/// (`settings/sidebar.js:52-69`). A collapsed sidebar reports the minimum
/// regardless of its stored width.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AriaSlider {
    /// `aria-valuemin`.
    pub min: f64,
    /// `aria-valuemax`.
    pub max: f64,
    /// `aria-valuenow`.
    pub now: f64,
}

/// Computes `aria-valuemin/max/now` from the collapse state and width.
#[must_use]
pub fn settings_sidebar_aria(collapsed: bool, width: Option<f64>) -> AriaSlider {
    let now = if collapsed {
        SETTINGS_SIDEBAR_MIN_WIDTH
    } else {
        clamp_settings_sidebar_width(width.unwrap_or(SETTINGS_SIDEBAR_DEFAULT_WIDTH))
    };
    AriaSlider {
        min: SETTINGS_SIDEBAR_MIN_WIDTH,
        max: SETTINGS_SIDEBAR_MAX_WIDTH,
        now: now.round(),
    }
}

/// The toggle's `aria-expanded`, `aria-label` and `title`
/// (`settings/sidebar.js:88-97`).
#[must_use]
pub const fn settings_sidebar_toggle_labels(collapsed: bool) -> (&'static str, &'static str) {
    if collapsed {
        ("false", "Expand settings navigation")
    } else {
        ("true", "Collapse settings navigation")
    }
}

/// Width/collapse changes only apply to the vertical desktop layout.
#[must_use]
pub const fn desktop_settings_sidebar(content_width: f64) -> bool {
    content_width > SETTINGS_SIDEBAR_DESKTOP_BREAKPOINT
}

/// What a pointer-move during a sidebar resize should do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SidebarResizeMove {
    /// Below the threshold: draw a ghost rail without persisting anything.
    Preview(f64),
    /// Above the threshold: clamp, expand and do not persist yet.
    Apply(f64),
}

/// `onPointerMove` (`settings/sidebar.js:174-187`).
#[must_use]
pub fn sidebar_resize_move(raw_width: f64) -> SidebarResizeMove {
    if raw_width < SETTINGS_SIDEBAR_COLLAPSE_THRESHOLD {
        SidebarResizeMove::Preview(raw_width.max(SETTINGS_SIDEBAR_GHOST_MIN_WIDTH))
    } else {
        SidebarResizeMove::Apply(clamp_settings_sidebar_width(raw_width))
    }
}

/// What releasing the resize handle commits (`settings/sidebar.js:163-171`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SidebarResizeEnd {
    /// Under 110 px: collapse and persist the collapsed state.
    Collapse,
    /// Keep the expanded rail and persist this width.
    Persist(f64),
}

/// Drag release commits the *measured* width, including widths below the
/// CSS minimum — the setter clamps them, so the stored value is the clamped
/// one while the collapse decision uses the raw measurement.
#[must_use]
pub fn sidebar_resize_end(final_width: f64) -> SidebarResizeEnd {
    if final_width < SETTINGS_SIDEBAR_COLLAPSE_THRESHOLD {
        SidebarResizeEnd::Collapse
    } else {
        SidebarResizeEnd::Persist(clamp_settings_sidebar_width(final_width))
    }
}

/// The three keys the sidebar resize handle reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebarKey {
    /// Move left / collapse at the minimum.
    ArrowLeft,
    /// Move right.
    ArrowRight,
    /// Toggle collapse.
    Enter,
    /// Toggle collapse (Space alias).
    Space,
    /// Anything else: no action.
    Other,
}

/// Maps `event.key` to a decision key.
#[must_use]
pub fn sidebar_key(key: &str) -> SidebarKey {
    match key {
        "ArrowLeft" => SidebarKey::ArrowLeft,
        "ArrowRight" => SidebarKey::ArrowRight,
        "Enter" => SidebarKey::Enter,
        " " => SidebarKey::Space,
        _ => SidebarKey::Other,
    }
}

/// A keyboard action on the resize handle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SidebarAction {
    /// No action.
    None,
    /// Toggle the collapsed state (Enter/Space).
    Toggle,
    /// Collapse, used when `ArrowLeft` is pressed at the minimum.
    Collapse,
    /// Set this width (the caller persists it).
    SetWidth(f64),
}

/// `handle.keydown` (`settings/sidebar.js:204-237`).
///
/// The explicit `current <= MIN && ArrowLeft` branch exists because the width
/// setter clamps 134 px back to 150 px forever: without it keyboard collapse
/// is unreachable.
#[must_use]
pub fn sidebar_key_action(collapsed: bool, current_width: f64, key: SidebarKey) -> SidebarAction {
    match key {
        SidebarKey::Enter | SidebarKey::Space => SidebarAction::Toggle,
        SidebarKey::ArrowLeft if collapsed => {
            SidebarAction::SetWidth(clamp_settings_sidebar_width(
                SETTINGS_SIDEBAR_MIN_WIDTH - SETTINGS_SIDEBAR_KEYBOARD_STEP,
            ))
        }
        SidebarKey::ArrowLeft if current_width <= SETTINGS_SIDEBAR_MIN_WIDTH => {
            SidebarAction::Collapse
        }
        SidebarKey::ArrowLeft => SidebarAction::SetWidth(clamp_settings_sidebar_width(
            current_width - SETTINGS_SIDEBAR_KEYBOARD_STEP,
        )),
        SidebarKey::ArrowRight => SidebarAction::SetWidth(clamp_settings_sidebar_width(
            current_width + SETTINGS_SIDEBAR_KEYBOARD_STEP,
        )),
        SidebarKey::Other => SidebarAction::None,
    }
}

/// The 17 rail-button hover labels in `app.js:165-184`.
pub const RAIL_HOVER_LABELS: [(&str, &str); 17] = [
    ("rail-search-btn", "Search"),
    ("rail-new-session", "New"),
    ("rail-delete-session", "Delete"),
    ("rail-chats", "Chat"),
    ("rail-documents", "Docs"),
    ("rail-calendar", "Calendar"),
    ("rail-compare", "Compare"),
    ("rail-cookbook", "Cookbook"),
    ("rail-research", "Research"),
    ("rail-email", "Email"),
    ("rail-gallery", "Gallery"),
    ("rail-archive", "Library"),
    ("rail-memory", "Brain"),
    ("rail-notes", "Notes"),
    ("rail-tasks", "Tasks"),
    ("rail-theme", "Theme"),
    ("rail-settings", "Settings"),
];

/// Removes `/\s*\([^)]*\)\s*/g` and trims, as `app.js:191` does.
#[must_use]
pub fn strip_rail_parenthetical(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    let mut chars = label.chars().peekable();
    let mut in_parens = false;
    while let Some(ch) = chars.next() {
        if in_parens {
            if ch == ')' {
                in_parens = false;
                while chars.peek().is_some_and(|ch| ch.is_whitespace()) {
                    chars.next();
                }
            }
            continue;
        }
        if ch == '(' {
            while out.ends_with(char::is_whitespace) {
                out.pop();
            }
            in_parens = true;
            continue;
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// Resolves a rail button's hover label with the JS fallback chain:
/// map → `aria-label` → `title` → none, then strips parenthetical suffixes.
#[must_use]
pub fn rail_hover_label(
    button_id: &str,
    aria_label: Option<&str>,
    title: Option<&str>,
) -> Option<String> {
    let label = RAIL_HOVER_LABELS
        .iter()
        .find(|(id, _)| *id == button_id)
        .map(|(_, label)| *label)
        .or(aria_label)
        .or(title)?;
    let cleaned = strip_rail_parenthetical(label);
    (!cleaned.is_empty()).then_some(cleaned)
}

// ---------------------------------------------------------------------------
// T4334 — the remaining UI widgets
// ---------------------------------------------------------------------------

/// An axis-aligned rectangle, in CSS pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub left: f64,
    /// Top edge.
    pub top: f64,
    /// Width.
    pub width: f64,
    /// Height.
    pub height: f64,
}

impl Rect {
    /// Right edge.
    #[must_use]
    pub const fn right(self) -> f64 {
        self.left + self.width
    }

    /// Bottom edge.
    #[must_use]
    pub const fn bottom(self) -> f64 {
        self.top + self.height
    }
}

// --- censor.js -------------------------------------------------------------

/// `censor.js:10`.
pub const CENSOR_PREF_KEY: &str = "odysseus-sensitive-blur";

/// `localStorage.getItem(PREF_KEY) === 'on'` with the throwing-storage
/// fallback of `false` (`censor.js:11-17`).
#[must_use]
pub fn censor_pref_enabled(stored: Option<&str>) -> bool {
    matches!(stored, Some("on"))
}

/// `_loadState`: the admin flag wins, but only an opted-in user gets censoring.
/// A failed feature fetch passes `None` and leaves the preference in charge.
#[must_use]
pub fn censor_enabled(feature_sensitive_filter: Option<bool>, pref_enabled: bool) -> bool {
    feature_sensitive_filter != Some(false) && pref_enabled
}

/// A region of text to blur. Offsets are byte offsets into an ASCII-safe
/// string; the patterns themselves are the JS ones verbatim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CensorSpan {
    /// Start offset.
    pub start: usize,
    /// End offset (exclusive).
    pub end: usize,
    /// The label of the first matching pattern.
    pub label: &'static str,
}

/// The ten `PATTERNS` of `censor.js:20-42`, in priority order.
pub const CENSOR_PATTERNS: [(&str, &str); 10] = [
    (
        r"\b[a-zA-Z0-9._%+\-]+@[a-zA-Z0-9.\-]+\.[a-zA-Z]{2,}\b",
        "email",
    ),
    (
        r"\b(sk-[a-zA-Z0-9]{20,}|pk-[a-zA-Z0-9]{20,}|ghp_[a-zA-Z0-9]{36,}|gho_[a-zA-Z0-9]{36,}|glpat-[a-zA-Z0-9\-_]{20,}|xox[bpras]-[a-zA-Z0-9\-]{10,}|npm_[a-zA-Z0-9]{36,}|AKIA[A-Z0-9]{12,})\b",
        "api-key",
    ),
    (r"Bearer\s+[A-Za-z0-9._\-]{20,}", "token"),
    (
        r#"(?i)(?:password|passwd|secret|api[_\-]?key|access[_\-]?token|auth[_\-]?token|private[_\-]?key|client[_\-]?secret)[\s]*[:=]\s*["']?[^\s"'<]{4,}["']?"#,
        "credential",
    ),
    (
        r"(?i)(?:password|passwd|secret|api[_\-]?key|access[_\-]?token|auth[_\-]?token|private[_\-]?key|client[_\-]?secret)\s{2,}[^\s<]{4,}",
        "credential",
    ),
    (
        r"(?im)(?:^|\n)\s*(?:password|passwd|secret|api[_\-]?key|token|private[_\-]?key)[\t ]*\n\s*([^\s<]{4,})",
        "credential",
    ),
    (
        r"-----BEGIN\s[\w\s]*PRIVATE KEY-----[\s\S]*?-----END\s[\w\s]*PRIVATE KEY-----",
        "private-key",
    ),
    (r"(?i)\b[0-9a-f]{32,}\b", "hash"),
    (
        r"\beyJ[A-Za-z0-9_\-]{10,}\.eyJ[A-Za-z0-9_\-]{10,}\.[A-Za-z0-9_\-]{10,}\b",
        "jwt",
    ),
    (
        r"\b(?:10\.\d{1,3}|172\.(?:1[6-9]|2\d|3[01])|192\.168)\.\d{1,3}\.\d{1,3}(?::\d+)?\b",
        "internal-ip",
    ),
];

/// Pass 1 of `_processElement`: find every sensitive span, sort by start and
/// merge overlaps keeping the first pattern's label (`censor.js:150-169`).
#[must_use]
pub fn censor_spans(text: &str) -> Vec<CensorSpan> {
    let mut matches = Vec::new();
    for (source, label) in CENSOR_PATTERNS {
        let Ok(regex) = regex::Regex::new(source) else {
            continue;
        };
        matches.extend(regex.find_iter(text).map(|found| CensorSpan {
            start: found.start(),
            end: found.end(),
            label,
        }));
    }
    matches.sort_by_key(|span| span.start);
    let mut deduped: Vec<CensorSpan> = Vec::with_capacity(matches.len());
    for span in matches {
        if let Some(previous) = deduped.last_mut()
            && span.start < previous.end
        {
            previous.end = previous.end.max(span.end);
            continue;
        }
        deduped.push(span);
    }
    deduped
}

/// `SENSITIVE_LABELS` (`censor.js:130`) — an exact match, so "Database Password"
/// is not a label and can itself be censored as a value.
#[must_use]
pub fn is_sensitive_label(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    matches!(
        lowered.as_str(),
        "password"
            | "passwd"
            | "secret"
            | "api_key"
            | "api-key"
            | "apikey"
            | "access_token"
            | "access-token"
            | "accesstoken"
            | "auth_token"
            | "auth-token"
            | "authtoken"
            | "private_key"
            | "private-key"
            | "privatekey"
            | "client_secret"
            | "client-secret"
            | "clientsecret"
            | "token"
            | "credential"
            | "credentials"
    )
}

/// A sibling value is only censored when it is long enough and is not itself a
/// label (`censor.js:215,227,242,258`).
#[must_use]
pub fn censorable_value(value: &str, min_len: usize) -> bool {
    let trimmed = value.trim();
    trimmed.chars().count() >= min_len && !is_sensitive_label(trimmed)
}

/// `pre` blocks, already-censored spans and the setup-guide exemption all
/// suppress processing (`censor.js:134,141-142,202-203`).
#[must_use]
pub const fn censor_element_allowed(no_censor: bool, in_pre: bool, already_censored: bool) -> bool {
    !no_censor && !in_pre && !already_censored
}

/// What disabling/enabling the module does to existing spans
/// (`censor.js:339-348`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CensorReveal {
    /// Add `.revealed` to every span.
    RevealAll,
    /// Remove `.revealed` from every span.
    ObscureAll,
}

/// Toggle decision for the delegated click handler (`censor.js:51-57`).
#[must_use]
pub const fn censor_set_enabled(enabled: bool) -> CensorReveal {
    if enabled {
        CensorReveal::ObscureAll
    } else {
        CensorReveal::RevealAll
    }
}

/// One click toggles only the clicked item.
#[must_use]
pub const fn censor_click_toggle(was_revealed: bool) -> bool {
    !was_revealed
}

// --- a11y.js ---------------------------------------------------------------

/// What to do with one click-only sidebar row (`a11y.js:30-52`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowEnhancement {
    /// Native controls and already-enhanced rows are left alone.
    Skip,
    /// Make the row focusable, optionally announcing it as a button.
    Enhance {
        /// Set `role="button"` only when safe.
        role_button: bool,
        /// Copy `title` into `aria-label` for icon-only rows.
        fallback_label: bool,
    },
}

/// The inputs to [`row_enhancement`], all already read from the DOM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the fields mirror the DOM state a11y.js reads; grouping them adds no invariant"
)]
pub struct RowInput {
    /// Uppercase tag name.
    pub tag: &'static str,
    /// `data-a11y-enhanced === '1'`.
    pub already_enhanced: bool,
    /// Contains a link/button/input/select/textarea/contenteditable/tabindex.
    pub nested_interactive: bool,
    /// Already has any `role`.
    pub has_role: bool,
    /// Already has an `aria-label`.
    pub has_aria_label: bool,
    /// Has no visible text.
    pub text_blank: bool,
    /// Has a `title` to fall back to.
    pub has_title: bool,
}

/// Enhances a row without ever nesting a button in a button.
#[must_use]
pub fn row_enhancement(input: RowInput) -> RowEnhancement {
    if input.already_enhanced
        || matches!(input.tag, "BUTTON" | "A" | "INPUT" | "SELECT" | "TEXTAREA")
    {
        return RowEnhancement::Skip;
    }
    RowEnhancement::Enhance {
        role_button: !input.nested_interactive && !input.has_role,
        fallback_label: !input.has_aria_label && input.text_blank && input.has_title,
    }
}

/// The two modal kinds of `MODAL_KINDS` (`a11y.js:68-75`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModalKind {
    /// The standard `.modal-content` frame.
    Standard,
    /// The docked notes pane.
    NotesPane,
}

impl ModalKind {
    /// Container selector.
    #[must_use]
    pub const fn selector(self) -> &'static str {
        match self {
            Self::Standard => ".modal-content",
            Self::NotesPane => ".notes-pane",
        }
    }

    /// Heading selector for the accessible name.
    #[must_use]
    pub const fn heading_selector(self) -> &'static str {
        match self {
            Self::Standard => {
                ".modal-header h1, .modal-header h2, .modal-header h3, \
                 .modal-header h4, .modal-header h5, .modal-header h6"
            }
            Self::NotesPane => ".notes-pane-title",
        }
    }
}

/// The ARIA attributes to set on a modal (`a11y.js:78-94`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModalEnhancement {
    /// `dialog` for a fresh modal; `None` when the markup already has a role.
    pub role: Option<&'static str>,
    /// Always `"true"`.
    pub aria_modal: &'static str,
    /// Generated heading id to point `aria-labelledby` at, if a heading exists.
    pub labelledby: Option<String>,
    /// Modal titles are normalized to level 2.
    pub heading_level: &'static str,
}

/// Builds the modal enhancement from already-read state. `heading_id` is
/// generated by the caller, so this decision touches no counter or clock.
#[must_use]
pub fn modal_enhancement(
    already_enhanced: bool,
    has_role: bool,
    heading_id: Option<&str>,
    has_labelledby: bool,
) -> Option<ModalEnhancement> {
    if already_enhanced {
        return None;
    }
    Some(ModalEnhancement {
        role: (!has_role).then_some("dialog"),
        aria_modal: "true",
        labelledby: heading_id.filter(|_| !has_labelledby).map(str::to_owned),
        heading_level: "2",
    })
}

/// `Enter`, `Space` and the legacy `Spacebar` activate an enhanced row;
/// everything else is left to the browser (`a11y.js:113-119`).
#[must_use]
pub fn activation_key(key: &str) -> bool {
    matches!(key, "Enter" | " " | "Spacebar")
}

// --- keyboard-shortcuts.js -------------------------------------------------

/// The modifier state a shortcut decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "these are the six browser modifier flags isAltGrEvent and _matchesCombo inspect"
)]
pub struct KeyState {
    /// `event.key`.
    pub key: &'static str,
    /// `event.ctrlKey`.
    pub ctrl: bool,
    /// `event.altKey`.
    pub alt: bool,
    /// `event.shiftKey`.
    pub shift: bool,
    /// `event.metaKey` (the Ctrl side of a Mac combo).
    pub meta: bool,
    /// `event.getModifierState('AltGraph')`.
    pub alt_graph: bool,
    /// Apple platform, iPad and iPhone included (`platform.js:18-20`).
    pub is_mac: bool,
}

/// `isAltGrEvent` (`platform.js:40-47`): only a non-Mac Ctrl+Alt event that
/// actually asserts `AltGraph`. A stray `AltGraph` without Ctrl+Alt is left alone.
#[must_use]
pub const fn is_alt_gr(event: &KeyState) -> bool {
    !event.is_mac && event.ctrl && event.alt && event.alt_graph
}

/// `_matchesCombo` (`keyboard-shortcuts.js:19-33`).
///
/// The `AltGr` guard runs *before* any parsing, so typing `@` on an AZERTY
/// layout can never fire the destructive `ctrl+alt+d` delete shortcut.
#[must_use]
pub fn matches_combo(event: &KeyState, combo: &str) -> bool {
    if combo.is_empty() || is_alt_gr(event) {
        return false;
    }
    let parts: Vec<&str> = combo.split('+').collect();
    let need_ctrl = parts.contains(&"ctrl");
    let need_alt = parts.contains(&"alt");
    let need_shift = parts.contains(&"shift");
    let key = parts
        .iter()
        .copied()
        .find(|part| !matches!(*part, "ctrl" | "alt" | "shift"))
        .unwrap_or("");
    if need_ctrl != (event.ctrl || event.meta) {
        return false;
    }
    if need_alt != event.alt || need_shift != event.shift {
        return false;
    }
    event.key.eq_ignore_ascii_case(key)
}

/// The 20 default keybinds (`keyboard-shortcuts.js:8-17`), in source order.
pub const DEFAULT_KEYBINDS: [(&str, &str); 20] = [
    ("search", "ctrl+k"),
    ("toggle_sidebar", "ctrl+alt+b"),
    ("new_session", "ctrl+alt+n"),
    ("fav_session", "ctrl+alt+f"),
    ("delete_session", "ctrl+alt+d"),
    ("cancel", "escape"),
    ("tts", "alt+shift+t"),
    ("incognito", "ctrl+alt+i"),
    ("settings", "ctrl+,"),
    ("focus_input", "ctrl+/"),
    ("open_calendar", "ctrl+alt+c"),
    ("open_compare", ""),
    ("open_cookbook", ""),
    ("open_research", ""),
    ("open_gallery", ""),
    ("open_library", ""),
    ("open_memory", ""),
    ("open_notes", ""),
    ("open_tasks", ""),
    ("open_theme", ""),
];

/// Merges saved keybinds over the defaults, dropping unknown action names.
#[must_use]
pub fn keybinds_with_defaults(saved: &BTreeMap<String, String>) -> BTreeMap<&'static str, String> {
    DEFAULT_KEYBINDS
        .iter()
        .map(|(action, default)| {
            (
                *action,
                saved
                    .get(*action)
                    .filter(|value| !value.is_empty())
                    .cloned()
                    .unwrap_or_else(|| (*default).to_owned()),
            )
        })
        .collect()
}

/// The action a keydown dispatches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shortcut {
    /// No binding matched.
    None,
    /// Search.
    Search,
    /// Show/hide sidebar and rail.
    ToggleSidebar,
    /// Read the last AI reply aloud.
    Tts,
    /// Star/unstar the current session.
    FavouriteSession,
    /// Delete the current session.
    DeleteSession,
    /// Start a new session (never fires while compare is active).
    NewSession,
    /// Abort the current stream.
    Cancel,
    /// Toggle incognito.
    Incognito,
    /// Toggle the active tool window.
    Settings,
    /// Focus the composer.
    FocusInput,
    /// Open one of the tool windows.
    OpenTool(&'static str),
}

/// The dispatch order of `keyboard-shortcuts.js:147-290`.
const SHORTCUT_ORDER: [(&str, Shortcut); 21] = [
    ("search", Shortcut::Search),
    ("toggle_sidebar", Shortcut::ToggleSidebar),
    ("tts", Shortcut::Tts),
    ("fav_session", Shortcut::FavouriteSession),
    ("delete_session", Shortcut::DeleteSession),
    ("new_session", Shortcut::NewSession),
    ("cancel", Shortcut::Cancel),
    ("incognito", Shortcut::Incognito),
    ("settings", Shortcut::Settings),
    ("open_calendar", Shortcut::OpenTool("open_calendar")),
    ("open_compare", Shortcut::OpenTool("open_compare")),
    ("open_cookbook", Shortcut::OpenTool("open_cookbook")),
    ("open_research", Shortcut::OpenTool("open_research")),
    ("open_gallery", Shortcut::OpenTool("open_gallery")),
    ("open_library", Shortcut::OpenTool("open_library")),
    ("open_memory", Shortcut::OpenTool("open_memory")),
    ("open_notes", Shortcut::OpenTool("open_notes")),
    ("open_tasks", Shortcut::OpenTool("open_tasks")),
    ("open_theme", Shortcut::OpenTool("open_theme")),
    ("focus_input", Shortcut::FocusInput),
    // A sentinel so the array length documents the 20 real bindings plus one.
    ("", Shortcut::None),
];

/// Resolves a keydown against the active bindings, first match winning.
#[must_use]
pub fn shortcut_decision(event: &KeyState, bindings: &BTreeMap<&'static str, String>) -> Shortcut {
    for (action, decision) in SHORTCUT_ORDER.iter().take(SHORTCUT_ORDER.len() - 1) {
        let Some(combo) = bindings.get(action) else {
            continue;
        };
        if matches_combo(event, combo) {
            return *decision;
        }
    }
    Shortcut::None
}

/// The 12 windows `_toggleActiveWindow` knows (`keyboard-shortcuts.js:98-111`),
/// in the order it checks them.
pub const WINDOW_TRIGGERS: [(&str, &str); 12] = [
    ("settings-modal", "user-bar-settings"),
    ("theme-modal", "tool-theme-btn"),
    ("tasks-modal", "tool-tasks-btn"),
    ("notes-panel", "tool-notes-btn"),
    ("memory-modal", "tool-memory-btn"),
    ("doclib-modal", "tool-library-btn"),
    ("gallery-modal", "tool-gallery-btn"),
    ("research-overlay", "tool-research-btn"),
    ("cookbook-modal", "tool-cookbook-btn"),
    ("compare-model-overlay", "tool-compare-btn"),
    ("calendar-modal", "tool-calendar-btn"),
    ("email-lib-modal", "email-section-title"),
];

/// What the "toggle window" shortcut does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowToggle {
    /// Close this window and remember it as the last one.
    Close(&'static str),
    /// Reopen this remembered window via its trigger.
    Reopen(String),
    /// Open settings.
    OpenSettings,
}

/// Closes the first visible window, else reopens `last_window`
/// (`keyboard-shortcuts.js:122-142`).
#[must_use]
pub fn window_toggle_decision(visible: &BTreeSet<&str>, last_window: &str) -> WindowToggle {
    for (id, _) in WINDOW_TRIGGERS {
        if visible.contains(id) {
            return WindowToggle::Close(id);
        }
    }
    if last_window == "settings-modal" {
        WindowToggle::OpenSettings
    } else if WINDOW_TRIGGERS.iter().any(|(id, _)| *id == last_window) {
        WindowToggle::Reopen(last_window.to_owned())
    } else {
        WindowToggle::OpenSettings
    }
}

// --- tourHints.js / tourAutoplay.js ----------------------------------------

/// The ten modals where the snap hint makes sense (`tourHints.js:16-27`).
pub const HINT_MODALS: [&str; 10] = [
    "email-lib-modal",
    "calendar-modal",
    "compare-modal",
    "cookbook-modal",
    "gallery-modal",
    "doclib-modal",
    "library-modal",
    "memory-modal",
    "tasks-modal",
    "theme-modal",
];

/// Dynamic-id families that also qualify (`tourHints.js:31`).
pub const HINT_MODAL_PREFIXES: [&str; 1] = ["email-window-"];

/// `_modalShouldShowHint` (`tourHints.js:33-37`).
#[must_use]
pub fn hint_modal_allowed(modal_id: &str) -> bool {
    HINT_MODALS.contains(&modal_id)
        || HINT_MODAL_PREFIXES
            .iter()
            .any(|prefix| modal_id.starts_with(prefix))
}

/// A first-run hint is global, desktop-only and must not interrupt a tour
/// (`tourHints.js:53-65`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HintDecision {
    /// Show the hint.
    Show,
    /// Do nothing.
    Skip,
}

/// The `_onModalOpened` gate. `shown` is the in-process latch and `seen` the
/// persisted one; either suppresses the hint.
#[must_use]
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "the five flags are the independent gates in tourHints.js:53-65"
)]
pub fn hint_decision(
    modal_id: &str,
    shown: bool,
    seen: bool,
    tour_active: bool,
    tour_tooltip: bool,
    viewport_width: f64,
) -> HintDecision {
    if shown || seen || !hint_modal_allowed(modal_id) || tour_active || tour_tooltip {
        return HintDecision::Skip;
    }
    if viewport_width <= 768.0 {
        return HintDecision::Skip;
    }
    HintDecision::Show
}

/// The hint's four-step placement fallback (`tourHints.js:98-115`):
/// right → left → below → above, with 8 px viewport and 14 px gap margins.
#[must_use]
pub fn hint_placement(
    rect: Rect,
    pop: Rect,
    viewport_width: f64,
    viewport_height: f64,
) -> (f64, f64) {
    let mut left = rect.right() + 14.0;
    let mut top = rect.top;
    if left + pop.width > viewport_width - 8.0 {
        left = rect.left - pop.width - 14.0;
        if left < 8.0 {
            left = 8.0_f64.max(rect.left + (rect.width - pop.width) / 2.0);
            top = rect.bottom() + 14.0;
            if top + pop.height > viewport_height - 8.0 {
                top = 8.0_f64.max(rect.top - pop.height - 14.0);
            }
        }
    }
    (left, top)
}

/// The seven modal→tour bindings (`tourAutoplay.js:15-23`).
pub const TOUR_FOR_MODAL: [(&str, &str); 7] = [
    ("doclib-modal", "tour-library"),
    ("cookbook-modal", "tour-cookbook"),
    ("research-overlay", "tour-research"),
    ("compare-model-overlay", "tour-compare"),
    ("theme-modal", "tour-theme"),
    ("settings-modal", "tour-settings"),
    ("gallery-modal", "tour-gallery"),
];

/// The persisted marker for a tour (`tourAutoplay.js:25`).
#[must_use]
pub fn tour_seen_key(tour: &str) -> String {
    format!("odysseus-tour-autoplay-seen-{tour}")
}

/// `init()` is a no-op in the shipped source: autoplay is disabled for v1
/// stability even though the bindings and one-shot logic exist
/// (`tourAutoplay.js:117-123`). Manual slash tours are unaffected.
pub const TOUR_AUTOPLAY_ENABLED: bool = false;

/// The one-shot `_maybeFire` decision. Even with the flag forced on by a
/// caller, an unknown modal, a hidden modal, an active tour or a seen marker
/// refuses to fire.
#[must_use]
pub fn tour_autoplay_decision(
    enabled: bool,
    modal_id: &str,
    visible: bool,
    tour_active: bool,
    seen: &BTreeSet<String>,
) -> Option<String> {
    if !enabled || !visible || tour_active {
        return None;
    }
    let tour = TOUR_FOR_MODAL
        .iter()
        .find(|(id, _)| *id == modal_id)
        .map(|(_, tour)| *tour)?;
    if seen.contains(&tour_seen_key(tour)) {
        return None;
    }
    Some(tour.to_owned())
}

// --- windowDrag.js / windowResize.js --------------------------------------

/// Cursor distance from the top edge for fullscreen snap (`windowDrag.js:42`).
pub const DRAG_SNAP_PX: f64 = 6.0;
/// Cursor distance from the top before fullscreen exits (`windowDrag.js:43`).
pub const DRAG_UNSNAP_PX: f64 = 24.0;
/// Cursor distance from a side edge for an edge dock (`windowDrag.js:44`).
pub const DRAG_DOCK_EDGE_PX: f64 = 60.0;
/// Pointer travel that turns the following synthetic click into a no-op
/// (`windowDrag.js:104`).
pub const DRAG_MOVE_THRESHOLD: f64 = 4.0;
/// Default drag handle exclusions (`windowDrag.js:67`).
pub const DRAG_SKIP_SELECTOR: &str = "button, input, select";
/// Drag is disabled at or below this viewport width (`windowDrag.js:68-71`).
pub const WINDOW_MOBILE_SKIP_PX: f64 = 768.0;

/// The source hard-codes `const enableFullscreen = false` at
/// `windowDrag.js:66`; the option is accepted but never used. Pinned so a
/// future "fix" cannot silently change a gesture that users rely on.
pub const FULLSCREEN_SNAP_ENABLED: bool = false;

/// A completed drag gesture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DragSnap {
    /// Snap to the top edge.
    Fullscreen,
    /// Dock to the right edge.
    DockRight,
    /// Dock to the left edge.
    DockLeft,
    /// Keep the window where it was released.
    Free,
}

/// Whether the cursor is in the top snap band.
#[must_use]
pub const fn in_top_band(cursor_y: f64) -> bool {
    cursor_y <= DRAG_SNAP_PX
}

/// `_onEnd` priority: top edge beats side edges; right beats left
/// (`windowDrag.js:244-269`).
#[must_use]
pub fn drag_snap_decision(
    cursor_y: f64,
    right_hovering: bool,
    left_hovering: bool,
    dock_enabled: bool,
) -> DragSnap {
    if FULLSCREEN_SNAP_ENABLED && in_top_band(cursor_y) {
        return DragSnap::Fullscreen;
    }
    if dock_enabled && right_hovering {
        return DragSnap::DockRight;
    }
    if dock_enabled && left_hovering {
        return DragSnap::DockLeft;
    }
    DragSnap::Free
}

/// How a cursor still inside a fullscreen window is interpreted
/// (`windowDrag.js:183-214`). A side edge arms the dock *without* unsnapping
/// the window; only a downward drag restores the windowed layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenDragMove {
    /// Arm the right dock while staying fullscreen.
    DockRight,
    /// Arm the left dock while staying fullscreen.
    DockLeft,
    /// Leave the fullscreen state.
    Unsnap,
    /// Stay as-is.
    Stay,
}

/// Fullscreen drag-out decision.
#[must_use]
pub fn fullscreen_drag_move(
    cursor_x: f64,
    cursor_y: f64,
    viewport_width: f64,
    left_nav_width: f64,
    dock_enabled: bool,
) -> FullscreenDragMove {
    let top_band = in_top_band(cursor_y);
    if dock_enabled && !top_band && viewport_width - cursor_x <= DRAG_DOCK_EDGE_PX {
        return FullscreenDragMove::DockRight;
    }
    if dock_enabled && !top_band && cursor_x - left_nav_width <= DRAG_DOCK_EDGE_PX {
        return FullscreenDragMove::DockLeft;
    }
    if cursor_y > DRAG_UNSNAP_PX {
        FullscreenDragMove::Unsnap
    } else {
        FullscreenDragMove::Stay
    }
}

/// Proximity to a border that arms a resize grip (`windowResize.js:25`).
pub const RESIZE_EDGE_PX: f64 = 7.0;
/// Default minimum dimensions (`windowResize.js:26-27`).
pub const RESIZE_MIN_WIDTH: f64 = 320.0;
/// Default minimum height.
pub const RESIZE_MIN_HEIGHT: f64 = 200.0;
/// Controls that keep their own gestures near a border (`windowResize.js:30`).
pub const RESIZE_INTERACTIVE_SELECTOR: &str =
    "button, input, select, textarea, a, [contenteditable=\"\"], [contenteditable=\"true\"]";

/// Which borders a pointer grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "the four borders are independent edgesAt outputs, not mutually exclusive states"
)]
pub struct ResizeEdges {
    /// Left border.
    pub left: bool,
    /// Right border.
    pub right: bool,
    /// Top border.
    pub top: bool,
    /// Bottom border.
    pub bottom: bool,
}

impl ResizeEdges {
    /// Whether any edge is armed.
    #[must_use]
    pub const fn any(self) -> bool {
        self.left || self.right || self.top || self.bottom
    }
}

/// `edgesAt`: only counts a border when the pointer is also within the
/// window's span on the perpendicular axis (`windowResize.js:40-52`).
#[must_use]
pub fn resize_edges_at(rect: Rect, cursor_x: f64, cursor_y: f64) -> ResizeEdges {
    let within = cursor_x >= rect.left - RESIZE_EDGE_PX
        && cursor_x <= rect.right() + RESIZE_EDGE_PX
        && cursor_y >= rect.top - RESIZE_EDGE_PX
        && cursor_y <= rect.bottom() + RESIZE_EDGE_PX;
    if !within {
        return ResizeEdges {
            left: false,
            right: false,
            top: false,
            bottom: false,
        };
    }
    // `on_x`/`on_y` are the expanded-span checks, *not* distance-to-edge
    // checks: a mid-side grab must arm `ew-resize`/`ns-resize`.
    let on_x = cursor_x >= rect.left - RESIZE_EDGE_PX && cursor_x <= rect.right() + RESIZE_EDGE_PX;
    let on_y = cursor_y >= rect.top - RESIZE_EDGE_PX && cursor_y <= rect.bottom() + RESIZE_EDGE_PX;
    ResizeEdges {
        left: (cursor_x - rect.left).abs() <= RESIZE_EDGE_PX && on_y,
        right: (cursor_x - rect.right()).abs() <= RESIZE_EDGE_PX && on_y,
        top: (cursor_y - rect.top).abs() <= RESIZE_EDGE_PX && on_x,
        bottom: (cursor_y - rect.bottom()).abs() <= RESIZE_EDGE_PX && on_x,
    }
}

/// The CSS resize cursor for a set of grabbed edges (`windowResize.js:56-63`).
#[must_use]
pub const fn resize_cursor(edges: ResizeEdges) -> &'static str {
    if (edges.left && edges.top) || (edges.right && edges.bottom) {
        "nwse-resize"
    } else if (edges.right && edges.top) || (edges.left && edges.bottom) {
        "nesw-resize"
    } else if edges.left || edges.right {
        "ew-resize"
    } else if edges.top || edges.bottom {
        "ns-resize"
    } else {
        ""
    }
}

/// The resized geometry after a pointer move (`windowResize.js:120-138`).
#[must_use]
pub fn resize_geometry(
    start: Rect,
    edges: ResizeEdges,
    dx: f64,
    dy: f64,
    viewport: (f64, f64),
    min: (f64, f64),
) -> Rect {
    let (mut left, mut top) = (start.left, start.top);
    let mut width = start.width;
    let mut height = start.height;
    if edges.right {
        width = start.width + dx;
    }
    if edges.bottom {
        height = start.height + dy;
    }
    if edges.left {
        width = start.width - dx;
        left = start.left + dx;
    }
    if edges.top {
        height = start.height - dy;
        top = start.top + dy;
    }
    // Pin the opposite edge when the minimum is reached.
    if width < min.0 {
        if edges.left {
            left = start.left + (start.width - min.0);
        }
        width = min.0;
    }
    if height < min.1 {
        if edges.top {
            top = start.top + (start.height - min.1);
        }
        height = min.1;
    }
    if edges.left && left < 0.0 {
        width += left;
        left = 0.0;
    }
    if edges.top && top < 0.0 {
        height += top;
        top = 0.0;
    }
    if left + width > viewport.0 {
        width = min.0.max(viewport.0 - left);
    }
    if top + height > viewport.1 {
        height = min.1.max(viewport.1 - top);
    }
    Rect {
        left,
        top,
        width,
        height,
    }
}

// --- spinner.js ------------------------------------------------------------

/// `spinner.js:17-20`.
pub const SPINNER_FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
/// The nine wave frames (`spinner.js:21`).
pub const WAVE_FRAMES: [&str; 9] = [
    "▁▂▃",
    "▂▃▄",
    "▃▄▅",
    "▄▅▆",
    "▅▆▅",
    "▆▅▄",
    "▅▄▃",
    "▄▃▂",
    "▃▂▁",
];
/// A canvas spinner that was never inserted stops after this long
/// (`spinner.js:12`).
pub const SPINNER_UNATTACHED_GRACE_MS: f64 = 2000.0;

/// The frame list for an animation; unknown names use the ASCII spinner
/// (`spinner.js:28`).
#[must_use]
pub fn spinner_frames(animation: &str) -> &'static [&'static str] {
    if animation == "wave" {
        &WAVE_FRAMES
    } else {
        &SPINNER_FRAMES
    }
}

/// Whether this animation draws on a canvas instead of stepping text frames.
#[must_use]
pub fn is_canvas_spinner(animation: &str) -> bool {
    matches!(animation, "sinewave" | "whirlpool")
}

/// `updateDisplay` (`spinner.js:318-336`).
#[must_use]
pub fn spinner_display(animation: &str, style: &str, message: &str, frame: usize) -> String {
    let frames = spinner_frames(animation);
    let glyph = frames[frame % frames.len()];
    match style {
        "left" => format!("{glyph} {message}"),
        "right" => format!("{message} {glyph}"),
        _ => message.to_owned(), // "clean"
    }
}

/// The canvas lifetime decision (`spinner.js:245-270`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpinnerLifecycle {
    /// Keep requesting frames.
    Continue,
    /// Stop: the element was detached or the grace window expired.
    Stop,
}

/// A canvas spinner may run while detached only within the grace window;
/// once it has *ever* been connected, detachment stops it immediately.
#[must_use]
pub fn spinner_lifecycle(
    connected: bool,
    was_connected: bool,
    elapsed_ms: f64,
) -> SpinnerLifecycle {
    if connected {
        return SpinnerLifecycle::Continue;
    }
    if was_connected || elapsed_ms > SPINNER_UNATTACHED_GRACE_MS {
        SpinnerLifecycle::Stop
    } else {
        SpinnerLifecycle::Continue
    }
}

/// What a visibility change does to the canvas frame loop
/// (`spinner.js:286-306`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpinnerVisibility {
    /// Cancel the pending frame; a hidden tab draws nothing.
    CancelFrame,
    /// Reset the wave clock and resume drawing.
    Resume,
    /// Nothing to do.
    Idle,
}

/// Visibility decision for a running canvas spinner.
#[must_use]
pub const fn spinner_visibility(
    hidden: bool,
    running: bool,
    frame_pending: bool,
) -> SpinnerVisibility {
    if hidden {
        if frame_pending {
            SpinnerVisibility::CancelFrame
        } else {
            SpinnerVisibility::Idle
        }
    } else if running && !frame_pending {
        SpinnerVisibility::Resume
    } else {
        SpinnerVisibility::Idle
    }
}

// --- ui_visibility.js ------------------------------------------------------

/// `ui_visibility.js:13-46`: key → the CSS selector(s) it controls.
pub const UI_VIS_MAP: [(&str, &str); 31] = [
    ("sidebar-brand", ".sidebar-brand-title"),
    ("sidebar-new-chat", "#sidebar-new-chat-btn"),
    ("sidebar-search", "#sidebar-search-btn"),
    ("sessions-section", "#sessions-section"),
    ("email-section", "#email-section, #rail-email"),
    ("tools-section", "#tools-section"),
    ("tool-calendar", "#tool-calendar-btn, #rail-calendar"),
    ("tool-compare", "#tool-compare-btn, #rail-compare"),
    ("tool-cookbook", "#tool-cookbook-btn, #rail-cookbook"),
    ("tool-research", "#tool-research-btn, #rail-research"),
    ("tool-gallery", "#tool-gallery-btn, #rail-gallery"),
    ("tool-library", "#tool-library-btn, #rail-archive"),
    ("tool-memory", "#tool-memory-btn, #rail-memory"),
    ("tool-notes", "#tool-notes-btn, #rail-notes"),
    ("tool-tasks", "#tool-tasks-btn, #rail-tasks"),
    ("tool-theme", "#tool-theme-btn, #rail-theme"),
    ("user-bar", "#user-bar-profile"),
    ("sidebar-settings-btn", "#user-bar-settings"),
    ("chat-meta", ".chat-meta-overlay"),
    ("welcome-text", ".welcome-name, .welcome-sub, #welcome-tip"),
    ("incognito-btn", ".incognito-btn"),
    ("web-toggle-btn", "#web-toggle-btn"),
    ("doc-toggle-btn", "#overflow-doc-btn"),
    ("rag-toggle-btn", "#overflow-rag-btn"),
    ("bash-toggle-btn", "#bash-toggle-btn"),
    ("overflow-plus-btn", ".overflow-wrapper"),
    ("mode-toggle", ".mode-toggle"),
    ("preset-mini-btn", "#overflow-preset-btn"),
    ("attach-btn", "#overflow-attach-btn"),
    ("research-btn", "#overflow-research-btn"),
    ("rail-new-chat", "#rail-new-session"),
];

/// Keys hidden on first run (`ui_visibility.js:49`).
pub const UI_VIS_DEFAULT_OFF: [&str; 3] = ["rag-toggle-btn", "text-emojis", "chat-fullwidth"];

/// `resolveVisibility` (`ui_visibility.js:64-73`).
///
/// Hiding the Tools section hides every `tool-*` key too, because the icon
/// rail has no container element to inherit that state from.
#[must_use]
pub fn resolve_visibility(state: &BTreeMap<String, bool>) -> BTreeMap<&'static str, bool> {
    let tools_on = state.get("tools-section").is_none_or(|visible| *visible);
    UI_VIS_MAP
        .iter()
        .map(|(key, selector)| {
            let visible = state
                .get(*key)
                .copied()
                .unwrap_or(!UI_VIS_DEFAULT_OFF.contains(key));
            let visible = visible && (tools_on || !key.starts_with("tool-"));
            (*selector, visible)
        })
        .collect()
}

// --- section-management.js -------------------------------------------------

/// The collapse state storage key (`section-management.js:11`).
pub const SECTION_COLLAPSED_KEY: &str = "section-collapsed";
/// The UI-visibility flag that gates drag reorder (`section-management.js:145`).
pub const SECTION_DRAG_REORDER_KEY: &str = "section-drag-reorder";

/// The email section opens a popup rather than collapsing
/// (`section-management.js:17-18`).
#[must_use]
pub fn section_collapsible(section_id: &str) -> bool {
    section_id != "email-section"
}

/// A collapse toggle carries a generation token so a callback from a
/// superseded toggle is ignored (`section-management.js:35-82`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionToggle {
    /// Stale callback: do nothing.
    Skip,
    /// Apply this collapsed state.
    Apply(bool),
}

/// `toggleCollapse` with the generation guard.
#[must_use]
pub const fn section_toggle(
    current_collapsed: bool,
    generation: u64,
    current_generation: u64,
) -> SectionToggle {
    if generation != current_generation {
        return SectionToggle::Skip;
    }
    SectionToggle::Apply(!current_collapsed)
}

/// Desktop-only drag reorder, disabled on touch devices and by the
/// `section-drag-reorder` visibility flag (`section-management.js:125-145`).
#[must_use]
pub fn section_drag_allowed(touch_device: bool, ui_flag: Option<bool>) -> bool {
    !touch_device && ui_flag != Some(false)
}

// --- emojiPicker.js --------------------------------------------------------

/// `VS15` at `emojiPicker.js:19`.
pub const EMOJI_VS15: char = '\u{FE0E}';

/// `codePointAt(0) >= 0x80 ? char + VS15 : char` (`emojiPicker.js:280-281`).
#[must_use]
pub fn emoji_insert(char: char) -> String {
    if char as u32 >= 0x80 {
        format!("{char}{EMOJI_VS15}")
    } else {
        char.to_string()
    }
}

/// The value/caret result of an insertion into a text input
/// (`emojiPicker.js:303-308`).
#[must_use]
pub fn insert_text(text: &str, start: usize, end: usize, insertion: &str) -> (String, usize) {
    let start = start.min(text.len());
    let end = end.clamp(start, text.len());
    let mut out = String::with_capacity(text.len() + insertion.len());
    out.push_str(&text[..start]);
    out.push_str(insertion);
    out.push_str(&text[end..]);
    (out, start + insertion.len())
}

// --- colorPicker.js --------------------------------------------------------

/// `colorPicker.js:7-8`.
pub const RECENT_COLORS_KEY: &str = "odysseus-recent-colors";
/// `colorPicker.js:8`.
pub const MAX_RECENT_COLORS: usize = 12;

/// `hexToRgb`: `#rgb` is expanded, invalid input is black
/// (`colorPicker.js:19-25`).
#[must_use]
pub fn parse_color(hex: &str) -> [u8; 3] {
    let body = hex.strip_prefix('#').unwrap_or(hex);
    let expanded = if body.len() == 3 {
        body.bytes()
            .flat_map(|byte| [byte, byte])
            .collect::<Vec<u8>>()
    } else {
        body.as_bytes().to_vec()
    };
    if expanded.len() != 6 || !expanded.iter().all(u8::is_ascii_hexdigit) {
        return [0, 0, 0];
    }
    let mut bytes = [0_u8; 3];
    for (i, byte) in bytes.iter_mut().enumerate() {
        *byte = std::str::from_utf8(&expanded[i * 2..i * 2 + 2])
            .ok()
            .and_then(|pair| u8::from_str_radix(pair, 16).ok())
            .unwrap_or(0);
    }
    bytes
}

/// `rgbToHex` (`colorPicker.js:27-31`).
#[must_use]
pub fn rgb_to_hex(rgb: [u8; 3]) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb[0], rgb[1], rgb[2])
}

/// `hsvToHex` (`colorPicker.js:47-67`), with h in degrees and s/v in percent.
#[must_use]
#[expect(
    clippy::many_single_char_names,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the h/s/v/i/f/p/q/t names mirror colorPicker.js:47-64; hue is rem_euclid and channels are clamped before narrowing"
)]
pub fn hsv_to_hex(hue: f64, saturation: f64, value: f64) -> String {
    let hue = hue.rem_euclid(360.0) / 60.0;
    let s = saturation.clamp(0.0, 100.0) / 100.0;
    let v = value.clamp(0.0, 100.0) / 100.0;
    let i = hue.floor() as usize % 6;
    let f = hue - hue.floor();
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - f * s), v * (1.0 - (1.0 - f) * s));
    let rgb = [
        (v, t, p),
        (q, v, p),
        (p, v, t),
        (p, q, v),
        (t, p, v),
        (v, p, q),
    ][i];
    let channel = |value: f64| (value * 255.0).round().clamp(0.0, 255.0) as u8;
    rgb_to_hex([channel(rgb.0), channel(rgb.1), channel(rgb.2)])
}

/// The five harmony suggestions (`colorPicker.js:86-95`).
#[must_use]
pub fn color_suggestions(hue: f64, saturation: f64, value: f64) -> [(&'static str, String); 5] {
    let tone = if value > 50.0 {
        value - 30.0
    } else {
        value + 30.0
    }
    .clamp(10.0, 95.0);
    [
        ("Complement", hsv_to_hex(hue + 180.0, saturation, value)),
        ("Analogous +30°", hsv_to_hex(hue + 30.0, saturation, value)),
        ("Analogous -30°", hsv_to_hex(hue - 30.0, saturation, value)),
        (
            "Split-complement",
            hsv_to_hex(hue + 150.0, saturation, value),
        ),
        ("Tone shift", hsv_to_hex(hue, saturation, tone)),
    ]
}

/// `addRecent`: lowercase, dedupe ignoring case, most recent first, cap 12
/// (`colorPicker.js:77-83`).
#[must_use]
pub fn add_recent_color(recent: &[String], hex: &str) -> Vec<String> {
    if !is_hex_color(hex) {
        return recent.to_vec();
    }
    let lower = hex.to_ascii_lowercase();
    let mut out = vec![lower.clone()];
    out.extend(
        recent
            .iter()
            .filter(|existing| !existing.eq_ignore_ascii_case(&lower))
            .cloned(),
    );
    out.truncate(MAX_RECENT_COLORS);
    out
}

/// `position` (`colorPicker.js:293-304`): prefer below the anchor, flip above
/// when it would leave the viewport, then clamp to 8 px.
#[must_use]
pub fn color_picker_placement(
    anchor: Rect,
    pop: Rect,
    viewport_width: f64,
    viewport_height: f64,
) -> (f64, f64) {
    let mut left = anchor.left;
    let mut top = anchor.bottom() + 6.0;
    if left + pop.width > viewport_width - 8.0 {
        left = viewport_width - pop.width - 8.0;
    }
    if top + pop.height > viewport_height - 8.0 {
        top = anchor.top - pop.height - 6.0;
    }
    (left.max(8.0), top.max(8.0))
}

// ---------------------------------------------------------------------------
// T4410 — custom font discovery and `_derive_family` (font_routes.py)
// ---------------------------------------------------------------------------

/// `font_routes.py:6`.
pub const CUSTOM_FONTS_DIR: &str = "static/fonts/custom";
/// `font_routes.py:7`.
pub const FONT_EXTENSIONS: [&str; 4] = ["ttf", "otf", "woff", "woff2"];
/// `font_routes.py:8`, in the order the JS checks them.
pub const FAMILY_SUFFIX_WORDS: [&str; 7] = [
    "Display", "Rounded", "Serif", "Sans", "Mono", "Code", "Text",
];
/// The weight/style suffix stripped from a filename (`font_routes.py:23-26`).
pub const FONT_STYLE_SUFFIXES: [&str; 17] = [
    "Thin",
    "ExtraLight",
    "UltraLight",
    "Light",
    "Regular",
    "Medium",
    "SemiBold",
    "DemiBold",
    "Bold",
    "ExtraBold",
    "UltraBold",
    "Black",
    "Heavy",
    "Italic",
    "Oblique",
    "Variable",
    "VF",
];

/// `_split_family_token` (`font_routes.py:11-16`) without a regex dependency:
/// split a known compact suffix, otherwise split at lower→upper transitions.
#[must_use]
pub fn split_family_token(token: &str) -> String {
    for suffix in FAMILY_SUFFIX_WORDS {
        if token.ends_with(suffix) && token.chars().count() > suffix.chars().count() {
            let cut = token.len() - suffix.len();
            return format!("{} {}", &token[..cut], suffix);
        }
    }
    let mut out = String::with_capacity(token.len() + 4);
    let mut previous_lower = false;
    for ch in token.chars() {
        if previous_lower && ch.is_ascii_uppercase() {
            out.push(' ');
        }
        out.push(ch);
        previous_lower = ch.is_ascii_lowercase();
    }
    out
}

/// `_derive_family` (`font_routes.py:19-30`).
#[must_use]
pub fn derive_family(filename: &str) -> String {
    let stem = match filename.rfind('.') {
        Some(dot) if dot > 0 => &filename[..dot],
        _ => filename,
    };
    let lowered = stem.to_ascii_lowercase();
    let mut name = stem;
    for suffix in FONT_STYLE_SUFFIXES {
        let suffix_lower = suffix.to_ascii_lowercase();
        if lowered.ends_with(&suffix_lower) {
            let cut = name.len().saturating_sub(suffix.len());
            name = &name[..cut];
            if let Some(last) = name.chars().last()
                && matches!(last, '-' | '_' | ' ')
            {
                name = &name[..name.len() - last.len_utf8()];
            }
            break;
        }
    }
    let collapsed = name
        .split(['-', '_'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let derived = collapsed
        .split_whitespace()
        .map(split_family_token)
        .collect::<Vec<_>>()
        .join(" ");
    if derived.is_empty() {
        filename.to_owned()
    } else {
        derived
    }
}

/// One discovered font file, as returned by `GET /api/fonts/custom`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FontFile {
    /// Filename inside `static/fonts/custom/`.
    pub file: String,
    /// Path the browser fetches.
    pub url: String,
    /// CSS `format()` token (without the dot).
    pub format: String,
}

/// Groups directory entries by derived family (`font_routes.py:33-53`).
///
/// The caller supplies the already-listed filenames; this decision never
/// touches the filesystem. Sorting here makes the group order independent of
/// the listing source, matching Python's `sorted(os.listdir(...))`.
#[must_use]
pub fn discover_custom_fonts(filenames: &[String]) -> BTreeMap<String, Vec<FontFile>> {
    let mut sorted = filenames.to_vec();
    sorted.sort();
    let mut families: BTreeMap<String, Vec<FontFile>> = BTreeMap::new();
    for file in sorted {
        let Some((_, ext)) = file.rsplit_once('.') else {
            continue;
        };
        let ext = ext.to_ascii_lowercase();
        if !FONT_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        families
            .entry(derive_family(&file))
            .or_default()
            .push(FontFile {
                url: format!("/static/fonts/custom/{file}"),
                format: ext.clone(),
                file,
            });
    }
    families
}

/// Serialises the `{ "fonts": { family: [...] } }` response.
///
/// # Errors
/// Returns the serializer error if the font map cannot be encoded as JSON.
pub fn custom_fonts_response(
    families: &BTreeMap<String, Vec<FontFile>>,
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&serde_json::json!({ "fonts": families }))
}

// ---------------------------------------------------------------------------
// T4411 — atomic compare endpoint pre-validation (compare_routes.py:111-199)
// ---------------------------------------------------------------------------

/// One submitted side of a comparison (`endpoint_a`/`endpoint_a_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareEndpointInput {
    /// Raw URL, possibly empty when an id was supplied.
    pub endpoint: String,
    /// Registered endpoint id, possibly empty for legacy raw-URL callers.
    pub endpoint_id: String,
}

/// The owner-scoped endpoint row the resolver is allowed to read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredEndpoint {
    /// Stable id.
    pub id: String,
    /// Stored base URL.
    pub base_url: String,
    /// Decrypted key; never copied from a row the caller cannot see.
    pub api_key: Option<String>,
    /// `None` is the legacy shared row.
    pub owner: Option<String>,
}

/// The identity doing the comparison.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareCaller {
    /// `None` means legacy/single-user mode.
    pub owner: Option<String>,
    /// Admins may supply a raw URL; ordinary signed-in users may not.
    pub is_admin: bool,
}

/// Why endpoint resolution failed, before any session exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComparePreflightError {
    /// An invisible id, or a raw URL with no registered row for a non-admin.
    NotFound,
    /// Neither an id nor a URL was supplied.
    Required,
    /// A signed-in non-admin tried to use an unregistered raw URL.
    RawUrlForbidden,
}

impl ComparePreflightError {
    /// The HTTP status the Python route would return (phase 1 only).
    #[must_use]
    pub const fn status_code(self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::Required => 422,
            Self::RawUrlForbidden => 403,
        }
    }

    /// The Python message; it never contains a key or a URL.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotFound => "Model endpoint not found",
            Self::Required => "endpoint_a/endpoint_b or endpoint_a_id/endpoint_b_id is required",
            Self::RawUrlForbidden => "Choose a registered model endpoint",
        }
    }
}

impl fmt::Display for ComparePreflightError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ComparePreflightError {}

/// An endpoint that has passed owner scoping, raw-URL rejection and URL
/// resolution. It carries only the URL the session will dial and the headers
/// derived from that exact row's key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEndpoint {
    /// URL to store on the `[CMP]` session.
    pub session_url: String,
    /// Auth headers copied from the matched row, empty when it had none.
    pub headers: BTreeMap<String, String>,
}

/// Both resolved endpoints, in `a`, `b` order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparePlan {
    /// Resolved endpoint for model A.
    pub a: ResolvedEndpoint,
    /// Resolved endpoint for model B.
    pub b: ResolvedEndpoint,
}

/// `normalize_base` from `src/endpoint_resolver.py:225-234`.
///
/// Each suffix is stripped once, in order, then the `/api<path>` suffixes.
#[must_use]
pub fn normalize_base(url: &str) -> String {
    let mut base = url.trim().trim_end_matches('/').to_owned();
    for suffix in [
        "/models",
        "/chat/completions",
        "/completions",
        "/v1/messages",
        "/responses",
    ] {
        if base.ends_with(suffix) {
            base.truncate(base.len() - suffix.len());
            base = base.trim_end_matches('/').to_owned();
        }
    }
    for suffix in ["/chat", "/tags", "/generate"] {
        let pair = format!("/api{suffix}");
        if base.ends_with(&pair) {
            base.truncate(base.len() - suffix.len());
            base = base.trim_end_matches('/').to_owned();
        }
    }
    base
}

/// `build_chat_url` for the endpoint families compare supports.
#[must_use]
pub fn session_endpoint_url(base: &str) -> String {
    let base = normalize_base(base);
    // Exact host comparison, not substring: `anthropic.com.evil.example`
    // must not be routed as Anthropic (Python `_host_match`).
    let after_scheme = base
        .split_once("://")
        .map_or(base.as_str(), |(_, rest)| rest);
    let host = after_scheme.split('/').next().unwrap_or(after_scheme);
    let host = host
        .rsplit('@')
        .next()
        .unwrap_or(host)
        .split(':')
        .next()
        .unwrap_or(host);
    let host = host.to_ascii_lowercase();
    if host == "api.anthropic.com" || host == "anthropic.com" {
        // Python's `_anthropic_api_root` strips a trailing /v1 so it is not
        // duplicated in /v1/messages.
        let root = base.strip_suffix("/v1").unwrap_or(&base);
        return format!("{root}/v1/messages");
    }
    // chatgpt-subscription uses the Responses path, not chat/completions.
    if host == "chatgpt.com" && base.contains("/backend-api/codex") {
        return format!("{base}/responses");
    }
    // Python's native Ollama detection requires a /v1 path; a bare :11434
    // root still uses the standard chat/completions path.
    if base.ends_with("/api") {
        return format!("{base}/chat");
    }
    let after_scheme = base
        .split_once("://")
        .map_or(base.as_str(), |(_, rest)| rest);
    let (host, path) = after_scheme.split_once('/').unwrap_or((after_scheme, ""));
    if host.eq_ignore_ascii_case("api.openai.com") && path.is_empty() {
        return format!("{base}/v1/chat/completions");
    }
    format!("{base}/chat/completions")
}

/// `build_headers` for the resolved row (`endpoint_resolver.py:318-340`).
#[must_use]
pub fn resolved_headers(endpoint: &RegisteredEndpoint) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    let Some(key) = endpoint.api_key.as_ref().filter(|key| !key.is_empty()) else {
        return headers;
    };
    let lower = endpoint.base_url.to_ascii_lowercase();
    // Use the SAME authority parsing as session_endpoint_url — a substring
    // check would attach x-api-key to `https://evil.example/api.anthropic.com`.
    let after_scheme = lower
        .split_once("://")
        .map_or(lower.as_str(), |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '\\'])
        .next()
        .unwrap_or(after_scheme);
    let header_host = authority
        .rsplit('@')
        .next()
        .unwrap_or(authority)
        .split(':')
        .next()
        .unwrap_or(authority);
    if header_host == "api.anthropic.com" || header_host == "anthropic.com" {
        headers.insert("x-api-key".to_owned(), key.clone());
        headers.insert("anthropic-version".to_owned(), "2023-06-01".to_owned());
    } else if lower.contains("openrouter.ai") {
        headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
        headers.insert(
            "HTTP-Referer".to_owned(),
            "https://odysseus.local".to_owned(),
        );
        headers.insert(
            "X-OpenRouter-Title".to_owned(),
            "Odysseus Compare".to_owned(),
        );
    } else if lower.contains("api.githubcopilot.com") {
        headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
        headers.insert(
            "Copilot-Integration-Id".to_owned(),
            "vscode-chat".to_owned(),
        );
        headers.insert("Editor-Version".to_owned(), "vscode/1.95.0".to_owned());
    } else if lower.contains("chatgpt.com") {
        headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
    } else if lower.contains("kimi.com") {
        headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
        headers.insert("User-Agent".to_owned(), "claude-code/0.1.0".to_owned());
    } else {
        headers.insert("Authorization".to_owned(), format!("Bearer {key}"));
    }
    headers
}

/// `owner_filter`: a caller sees their own rows plus legacy null-owner rows.
#[must_use]
pub fn endpoint_visible(endpoint: &RegisteredEndpoint, caller: &CompareCaller) -> bool {
    match (&endpoint.owner, &caller.owner) {
        (Some(owner), Some(caller)) => owner == caller,
        (_, None) | (None, Some(_)) => true,
    }
}

/// `session_routes._reject_raw_endpoint_url_for_non_admin`, applied inside
/// phase 1 before any session is created.
#[must_use]
pub fn raw_url_allowed(caller: &CompareCaller, matched_id: Option<&str>, raw: &str) -> bool {
    if matched_id.is_some_and(|id| !id.trim().is_empty()) {
        return true;
    }
    if raw.is_empty() {
        return true;
    }
    caller.owner.is_none() || caller.is_admin
}

/// Resolves one side without touching any session state.
///
/// # Errors
/// [`ComparePreflightError::NotFound`] for an invisible id, [`Required`](ComparePreflightError::Required)
/// when neither id nor URL was given, and [`RawUrlForbidden`](ComparePreflightError::RawUrlForbidden)
/// for an unregistered raw URL from a signed-in non-admin.
pub fn resolve_compare_endpoint(
    input: &CompareEndpointInput,
    endpoints: &[RegisteredEndpoint],
    caller: &CompareCaller,
) -> Result<ResolvedEndpoint, ComparePreflightError> {
    let id = input.endpoint_id.trim();
    if !id.is_empty() {
        let Some(endpoint) = endpoints
            .iter()
            .find(|endpoint| endpoint.id == id && endpoint_visible(endpoint, caller))
        else {
            return Err(ComparePreflightError::NotFound);
        };
        // An id pins the exact row (and its key); a raw URL sent alongside it
        // is ignored instead of selecting a same-URL row with a different key.
        return Ok(ResolvedEndpoint {
            session_url: session_endpoint_url(&endpoint.base_url),
            headers: resolved_headers(endpoint),
        });
    }
    if input.endpoint.trim().is_empty() {
        return Err(ComparePreflightError::Required);
    }
    let base = normalize_base(&input.endpoint);
    let matched = endpoints
        .iter()
        .find(|endpoint| endpoint.base_url == base && endpoint_visible(endpoint, caller));
    if !raw_url_allowed(
        caller,
        matched.map(|endpoint| endpoint.id.as_str()),
        &input.endpoint,
    ) {
        return Err(ComparePreflightError::RawUrlForbidden);
    }
    match matched {
        Some(endpoint) => Ok(ResolvedEndpoint {
            session_url: session_endpoint_url(&endpoint.base_url),
            headers: resolved_headers(endpoint),
        }),
        None => Ok(ResolvedEndpoint {
            session_url: input.endpoint.trim().to_owned(),
            headers: BTreeMap::new(),
        }),
    }
}

/// The whole phase-1 loop of `compare_routes.py:119-181`.
///
/// Both sides are resolved into an owned plan *before* the caller is allowed
/// to create a single session or copy a single header. An error on side B
/// returns `Err` with no plan at all, so no caller can hold a half-populated
/// comparison.
///
/// # Errors
/// Propagates the first endpoint's [`ComparePreflightError`] and never returns
/// a partial plan.
pub fn preflight_compare(
    a: &CompareEndpointInput,
    b: &CompareEndpointInput,
    endpoints: &[RegisteredEndpoint],
    caller: &CompareCaller,
) -> Result<ComparePlan, ComparePreflightError> {
    let resolved_a = resolve_compare_endpoint(a, endpoints, caller)?;
    let resolved_b = resolve_compare_endpoint(b, endpoints, caller)?;
    Ok(ComparePlan {
        a: resolved_a,
        b: resolved_b,
    })
}

/// A `[CMP]` session derived from one resolved side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareSessionSpec {
    /// Caller-supplied session id (a UUID in Python).
    pub session_id: String,
    /// Neutral name in blind mode, model basename otherwise.
    pub name: String,
    /// The resolved endpoint URL, never the raw input for id-based callers.
    pub endpoint_url: String,
    /// Model this side runs.
    pub model: String,
    /// Headers copied from exactly one owner-visible row.
    pub headers: BTreeMap<String, String>,
}

/// Builds both session specs from a *completed* plan (`compare_routes.py:183-198`).
///
/// In blind mode the neutral slot names follow the left/right mapping so an
/// unvoted comparison cannot leak a model name through the sidebar.
#[must_use]
pub fn compare_session_specs(
    plan: ComparePlan,
    model_a: &str,
    model_b: &str,
    blind: bool,
    swap: bool,
    session_a: &str,
    session_b: &str,
) -> Vec<CompareSessionSpec> {
    let model_name = |model: &str| model.rsplit('/').next().unwrap_or(model).to_owned();
    // Python prefixes EVERY helper session with "[CMP] " (compare_routes.py:186).
    // `_public_model` blanks the real model only when the name has this
    // prefix — without it, blind comparison leaks model identity via
    // GET /api/sessions (issue #1285).
    let name_a = if blind {
        format!("[CMP] {}", if swap { "Model B" } else { "Model A" })
    } else {
        model_name(model_a)
    };
    let name_b = if blind {
        format!("[CMP] {}", if swap { "Model A" } else { "Model B" })
    } else {
        model_name(model_b)
    };
    [
        (session_a, model_a, plan.a, name_a),
        (session_b, model_b, plan.b, name_b),
    ]
    .into_iter()
    .map(|(session_id, model, resolved, name)| CompareSessionSpec {
        session_id: session_id.to_owned(),
        name,
        endpoint_url: resolved.session_url,
        model: model.to_owned(),
        headers: resolved.headers,
    })
    .collect()
}

/// The only place a plan becomes session state. Callers invoke it after
/// [`preflight_compare`] succeeds; a failed preflight never reaches it.
pub fn apply_compare_plan(state: &mut Vec<CompareSessionSpec>, specs: Vec<CompareSessionSpec>) {
    state.extend(specs);
}
