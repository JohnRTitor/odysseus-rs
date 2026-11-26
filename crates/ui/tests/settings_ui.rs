//! Integration tests for the DOM-free theme picker, settings shell and widget
//! decisions in `crates/ui/src/settings_ui.rs`.
//!
//! Every rule has an independent expected value from the Python/JS source, so
//! stubbing a decision — accepting a raw URL for a non-admin, letting `AltGr`
//! fire `ctrl+alt+d`, persisting a width past 340, allowing a second bad
//! compare endpoint to leave a half-populated session — fails a test.

use {
    odysseus_ui::{
        settings_ui::*,
        theme::{THEMES, syntax_vars, theme},
    },
    serde_json::Value,
    std::collections::{BTreeMap, BTreeSet},
};

fn colors() -> ThemeColors {
    ThemeColors {
        bg: "#282c34".to_owned(),
        fg: "#9cdef2".to_owned(),
        panel: "#111111".to_owned(),
        border: "#355a66".to_owned(),
        red: "#e06c75".to_owned(),
        advanced: None,
    }
}

// --- T4326: theme picker ---------------------------------------------------

#[test]
fn the_palette_has_sixteen_themes_and_the_two_renames_are_pinned() {
    assert_eq!(THEMES.len(), 16);
    assert_eq!(theme("gpt").map(|t| t.red), Some("#949494"));
    assert_eq!(theme("ume").map(|t| t.red), Some("#f5a0c0"));
    assert_eq!(migrate_theme_name("chatgpt"), "gpt");
    assert_eq!(migrate_theme_name("sakura"), "ume");
    assert_eq!(migrate_theme_name("midnight"), "midnight");
}

#[test]
fn advanced_defaults_cover_fourteen_keys_and_match_the_syntax_background() {
    for (name, palette) in &THEMES {
        let derived = advanced_defaults(&ThemeColors::from(palette));
        assert_eq!(derived.len(), 14, "{name}");
        let expected_bg = syntax_vars(palette).expect("palette derives").bg;
        assert_eq!(
            derived[&AdvancedKey::CodeBg],
            expected_bg,
            "{name}: advanced CodeBg must be the syntax background"
        );
        assert_eq!(derived[&AdvancedKey::BrandColor], palette.accent());
    }
}

#[test]
fn advanced_css_pairs_are_in_picker_order_and_empty_overrides_fall_back() {
    let base = colors();
    let pairs = resolved_advanced(&base, &BTreeMap::new());
    assert_eq!(pairs.len(), 14);
    assert_eq!(pairs[0].0, "--user-bubble-bg");
    assert_eq!(pairs[13].0, "--toggle-active");

    let defaults = advanced_defaults(&base);
    let mut overrides = BTreeMap::new();
    overrides.insert(AdvancedKey::SendBtnBg, "#ffffff".to_owned());
    overrides.insert(AdvancedKey::CodeFg, String::new());
    let with_overrides = resolved_advanced(&base, &overrides);
    let lookup: BTreeMap<_, _> = with_overrides.into_iter().collect();
    assert_eq!(lookup["--send-btn-bg"], "#ffffff");
    assert_eq!(lookup["--code-fg"], defaults[&AdvancedKey::CodeFg]);
}

#[test]
fn advanced_keys_round_trip_their_json_names() {
    for key in AdvancedKey::ALL {
        let json = serde_json::to_string(&key).expect("serializes");
        let back: AdvancedKey = serde_json::from_str(&json).expect("deserializes");
        assert_eq!(back, key);
    }
    assert_eq!(
        serde_json::to_string(&AdvancedKey::UserBubbleBg).expect("serializes"),
        "\"userBubbleBg\""
    );
}

#[test]
fn harmony_generator_pins_four_modes_and_both_lightness_branches() {
    let accent = "#e06c75";
    let expected: [(HarmonyType, ColorMode, &str); 8] = [
        (HarmonyType::Complementary, ColorMode::Dark, "#241e1e"),
        (HarmonyType::Complementary, ColorMode::Light, "#f3f1f1"),
        (HarmonyType::Analogous, ColorMode::Dark, "#262124"),
        (HarmonyType::Analogous, ColorMode::Light, "#f3f1f2"),
        (HarmonyType::Triadic, ColorMode::Dark, "#1f1f23"),
        (HarmonyType::Triadic, ColorMode::Light, "#f4f4f5"),
        (HarmonyType::Monochromatic, ColorMode::Dark, "#201d1d"),
        (HarmonyType::Monochromatic, ColorMode::Light, "#f5f4f4"),
    ];
    for (kind, mode, bg) in expected {
        let generated = harmony_colors(accent, kind, mode).expect("accent parses");
        assert_eq!(generated.bg, bg, "{kind:?} {mode:?}");
        assert_eq!(generated.red, accent);
        assert!(is_hex_color(&generated.fg) && is_hex_color(&generated.panel));
    }
    assert_eq!(
        harmony_colors(accent, HarmonyType::Complementary, ColorMode::Dark)
            .expect("derives")
            .fg,
        "#ded4d5"
    );
    assert!(harmony_colors("#fff", HarmonyType::Triadic, ColorMode::Dark).is_none());
}

#[test]
fn background_patterns_have_seven_animated_members_and_two_static_ones() {
    assert_eq!(BgPattern::ALL.len(), 9);
    assert_eq!(BgPattern::ANIMATED.len(), 7);
    assert!(
        BgPattern::ANIMATED
            .iter()
            .all(|pattern| pattern.effect_sliders_visible())
    );
    assert!(!BgPattern::None.effect_sliders_visible());
    assert!(!BgPattern::Dots.effect_sliders_visible());
    assert_eq!(
        BgPattern::PerlinFlow.canvas_id(),
        Some("perlin-flow-canvas")
    );
    assert_eq!(BgPattern::None.canvas_id(), None);
    assert_eq!(BgPattern::parse("perlin-flow"), BgPattern::PerlinFlow);
    assert_eq!(BgPattern::parse("unknown"), BgPattern::None);
}

#[test]
fn effect_sliders_clamp_to_the_executable_python_bounds() {
    assert_eq!(bg_effect_intensity(None), 1.0);
    assert_eq!(bg_effect_intensity(Some(f64::NAN)), 1.0);
    assert_eq!(bg_effect_intensity(Some(-2.0)), 0.0);
    assert_eq!(bg_effect_intensity(Some(0.5)), 0.5);
    assert_eq!(bg_effect_intensity(Some(9.0)), 1.0);
    assert_eq!(bg_effect_size(None), 1.0);
    assert_eq!(bg_effect_size(Some(f64::INFINITY)), 1.0);
    assert_eq!(bg_effect_size(Some(0.1)), 0.2);
    assert_eq!(bg_effect_size(Some(9.0)), 3.0);
}

#[test]
fn theme_specific_defaults_match_the_python_tables() {
    assert_eq!(theme_defaults("dark").pattern, BgPattern::None);
    assert_eq!(theme_defaults("light").pattern, BgPattern::Dots);
    assert_eq!(theme_defaults("midnight").pattern, BgPattern::Rain);
    assert_eq!(theme_defaults("midnight").effect_color, Some("#ffffff"));
    assert_eq!(theme_defaults("midnight").intensity, 0.5);
    assert!(theme_defaults("lavender").frosted);
    assert!(!theme_defaults("forest").frosted);
    assert_eq!(theme_defaults("unknown"), ThemeDefaults::default());
}

#[test]
fn font_resolution_prefers_builtins_then_discovered_custom_then_mono() {
    let mut custom = BTreeSet::new();
    custom.insert("My Font".to_owned());
    assert_eq!(
        font_resolution(None, &custom).family,
        "'Fira Code', monospace"
    );
    assert_eq!(
        font_resolution(Some("sans"), &custom).family,
        "system-ui, -apple-system, 'Segoe UI', sans-serif"
    );
    assert_eq!(
        font_resolution(Some("opendyslexic"), &custom).family,
        "'OpenDyslexic', sans-serif"
    );
    assert_eq!(
        font_resolution(Some("My Font"), &custom),
        FontResolution {
            family: "'My Font', sans-serif".to_owned(),
            inject_face: Some("My Font".to_owned()),
        }
    );
    let unknown = font_resolution(Some("');alert(1)//"), &custom);
    assert_eq!(unknown.family, "'Fira Code', monospace");
    assert_eq!(unknown.inject_face, None);
    assert_eq!(font_format("woff2"), Some("woff2"));
    assert_eq!(font_format("ttf"), Some("truetype"));
    assert_eq!(font_format("exe"), None);
}

#[test]
fn density_and_scale_only_emit_the_live_classes() {
    assert_eq!(Density::parse("compact").class(), Some("density-compact"));
    assert_eq!(Density::parse("spacious").class(), Some("density-spacious"));
    assert_eq!(Density::parse("comfortable").class(), None);
    assert_eq!(Density::parse("bogus").class(), None);
    assert_eq!(ui_scale_class("125"), Some("ui-scale-125"));
    assert_eq!(ui_scale_class("110"), None);
    assert_eq!(ui_scale_class("140"), None);
    assert_eq!(UI_SCALE_LEGACY_CLASSES.len(), 3);
}

#[test]
fn saved_themes_omit_default_options_and_wrap_the_sync_body() {
    let opts = ThemeOptions {
        font: Some("sans"),
        density: Some("comfortable"),
        bg_pattern: Some("none"),
        bg_effect_intensity: Some(1.0),
        bg_effect_size: Some(1.4),
        frosted: Some(false),
        ..ThemeOptions::default()
    };
    let saved = save_theme("gpt", &colors(), &opts);
    let json: Value =
        serde_json::from_str(&serde_json::to_string(&saved).expect("serializes")).expect("parses");
    assert_eq!(json["name"], "gpt");
    assert_eq!(json["font"], "sans");
    assert!(json.get("density").is_none());
    assert!(json.get("bgPattern").is_none());
    assert!(json.get("bgEffectIntensity").is_none());
    assert_eq!(json["bgEffectSize"], 1.4);
    assert!(json.get("frosted").is_none());

    let body: Value =
        serde_json::from_str(&theme_sync_body(&saved).expect("serializes")).expect("parses");
    assert_eq!(body["value"]["name"], "gpt");
}

#[test]
fn load_migrates_renamed_presets_and_rejects_corrupt_json() {
    let raw = r##"{"name":"chatgpt","colors":{"bg":"#282c34","fg":"#9cdef2","panel":"#111111","border":"#355a66","red":"#e06c75"}}"##;
    assert_eq!(
        load_saved_theme(raw).expect("parses").name,
        "gpt",
        "the source writes chatgpt to storage before the rename"
    );
    let sakura = raw.replace("chatgpt", "sakura");
    assert_eq!(load_saved_theme(&sakura).expect("parses").name, "ume");
    assert!(load_saved_theme("not json").is_none());
}

#[test]
fn custom_theme_limit_refuses_new_but_allows_overwrite() {
    let mut map = CustomThemeMap::new();
    for i in 0..MAX_CUSTOM_THEMES {
        let name = format!("theme-{i}");
        assert_eq!(
            save_custom_theme(&mut map, &name, &colors(), &ThemeOptions::default()),
            CustomThemeSave::Saved
        );
    }
    assert_eq!(
        save_custom_theme(&mut map, "theme-9", &colors(), &ThemeOptions::default()),
        CustomThemeSave::Limit,
        "the ninth theme must be refused"
    );
    assert_eq!(map.len(), MAX_CUSTOM_THEMES);
    assert_eq!(
        save_custom_theme(&mut map, "theme-0", &colors(), &ThemeOptions::default()),
        CustomThemeSave::Saved,
        "overwriting an existing name never counts against the cap"
    );
    let body: Value =
        serde_json::from_str(&custom_themes_sync_body(&map).expect("serializes")).expect("parses");
    assert_eq!(body["value"].as_object().expect("object").len(), 8);
    delete_custom_theme(&mut map, "theme-0");
    assert!(!map.contains_key("theme-0"));
}

#[test]
fn import_validates_missing_keys_hex_and_generates_the_slug() {
    assert!(
        matches!(import_theme("not json"), Err(ImportError::InvalidJson)),
        "malformed JSON must be refused"
    );
    let missing =
        import_theme(r##"{"name":"X","colors":{"bg":"#282c34"}}"##).expect_err("most keys missing");
    assert_eq!(
        missing,
        ImportError::Missing(vec!["fg", "panel", "border", "red"])
    );
    let bad = r##"{"colors":{"bg":"red","fg":"#9cdef2","panel":"#111111","border":"#355a66","red":"#e06c75"}}"##;
    assert_eq!(
        import_theme(bad).expect_err("bad hex"),
        ImportError::BadHex("bg")
    );

    let good = r##"{
        "name":"My Cool Theme (v2)!",
        "colors":{"bg":"#282c34","fg":"#9cdef2","panel":"#111111","border":"#355a66","red":"#e06c75",
                  "advanced":{"sendBtnBg":"#ffffff","notAKey":"#000000"}},
        "font":"sans","density":"compact","bgPattern":"rain","bgEffectColor":"#ffffff"
    }"##;
    let imported = import_theme(good).expect("valid");
    assert_eq!(imported.slug, "my-cool-theme-v2");
    assert_eq!(imported.saved.name, imported.slug);
    assert_eq!(imported.saved.font.as_deref(), Some("sans"));
    assert_eq!(imported.saved.bg_pattern.as_deref(), Some("rain"));
    let advanced = imported.saved.colors.advanced.expect("advanced kept");
    assert_eq!(advanced.len(), 1, "unknown keys are dropped");
    assert_eq!(advanced[&AdvancedKey::SendBtnBg], "#ffffff");
    assert_eq!(theme_slug("!!!"), "imported");
}

#[test]
fn export_keeps_only_the_fields_theme_js_reads() {
    let mut current = save_theme(
        "dark",
        &colors(),
        &ThemeOptions {
            font: Some("serif"),
            bg_pattern: Some("rain"),
            bg_effect_intensity: Some(0.4),
            frosted: Some(true),
            ..ThemeOptions::default()
        },
    );
    current.bg_effect_intensity = Some(0.4);
    current.frosted = Some(true);
    let mut advanced = BTreeMap::new();
    advanced.insert(AdvancedKey::SendBtnBg, "#ffffff".to_owned());
    let exported = export_theme(Some(&current), &colors(), Some(&advanced));
    assert_eq!(exported.name, "dark");
    assert_eq!(exported.font.as_deref(), Some("serif"));
    assert_eq!(exported.bg_pattern.as_deref(), Some("rain"));
    assert_eq!(
        exported.colors.advanced.as_ref().expect("advanced")[&AdvancedKey::SendBtnBg],
        "#ffffff"
    );
    assert!(exported.bg_effect_intensity.is_none());
    assert!(exported.frosted.is_none());
    assert_eq!(export_theme(None, &colors(), None).name, "custom");
    assert!(
        serde_json::from_str::<SavedTheme>(&export_theme_json(&exported).expect("serializes"))
            .is_ok()
    );
}

#[test]
fn zone_map_pins_its_22_pairs_and_hides_zero_size_highlights() {
    assert_eq!(THEME_ZONE_MAP.len(), 22);
    assert_eq!(zone_selector("clr-bg"), Some("body"));
    assert_eq!(zone_selector("adv-brandColor"), Some("#sidebar-brand-btn"));
    assert_eq!(zone_selector("adv-sectionAccent"), Some(".sidebar h4"));
    assert_eq!(zone_selector("unknown"), None);
    assert!(zone_highlight_visible(false, 20.0, 10.0));
    assert!(!zone_highlight_visible(true, 20.0, 10.0));
    assert!(!zone_highlight_visible(false, 1.0, 10.0));
}

// --- T4329: settings sidebar and rail -------------------------------------

#[test]
fn sidebar_width_clamp_rejects_nonfinite_and_out_of_range_values() {
    assert_eq!(clamp_settings_sidebar_width(f64::NAN), 220.0);
    assert_eq!(clamp_settings_sidebar_width(f64::INFINITY), 220.0);
    assert_eq!(clamp_settings_sidebar_width(10.0), 150.0);
    assert_eq!(clamp_settings_sidebar_width(999.0), 340.0);
    assert_eq!(clamp_settings_sidebar_width(235.5), 235.5);
}

#[test]
fn stored_sidebar_keys_are_strict() {
    assert_eq!(stored_settings_sidebar_width(None), 220.0);
    assert_eq!(stored_settings_sidebar_width(Some("")), 220.0);
    assert_eq!(stored_settings_sidebar_width(Some("  ")), 220.0);
    assert_eq!(stored_settings_sidebar_width(Some("abc")), 220.0);
    assert_eq!(stored_settings_sidebar_width(Some("400")), 340.0);
    assert_eq!(stored_settings_sidebar_width(Some("180")), 180.0);
    assert!(stored_settings_sidebar_collapsed(Some("1")));
    assert!(!stored_settings_sidebar_collapsed(Some("true")));
    assert!(!stored_settings_sidebar_collapsed(Some("0")));
    assert!(!stored_settings_sidebar_collapsed(None));
    assert_eq!(settings_sidebar_width_storage_value(219.6), "220");
    assert_eq!(settings_sidebar_collapsed_storage_value(true), "1");
    assert_eq!(settings_sidebar_collapsed_storage_value(false), "0");
}

#[test]
fn aria_slider_reports_the_minimum_while_collapsed() {
    assert_eq!(
        settings_sidebar_aria(true, Some(300.0)),
        AriaSlider {
            min: 150.0,
            max: 340.0,
            now: 150.0,
        }
    );
    assert_eq!(settings_sidebar_aria(false, Some(1234.0)).now, 340.0);
    assert_eq!(settings_sidebar_aria(false, None).now, 220.0);
    assert_eq!(
        settings_sidebar_toggle_labels(true),
        ("false", "Expand settings navigation")
    );
    assert_eq!(
        settings_sidebar_toggle_labels(false),
        ("true", "Collapse settings navigation")
    );
    assert!(desktop_settings_sidebar(621.0));
    assert!(!desktop_settings_sidebar(620.0));
}

#[test]
fn resize_preview_never_persists_and_release_below_threshold_collapses() {
    assert_eq!(sidebar_resize_move(90.0), SidebarResizeMove::Preview(90.0));
    assert_eq!(sidebar_resize_move(20.0), SidebarResizeMove::Preview(34.0));
    assert_eq!(sidebar_resize_move(200.0), SidebarResizeMove::Apply(200.0));
    assert_eq!(sidebar_resize_move(500.0), SidebarResizeMove::Apply(340.0));
    assert_eq!(sidebar_resize_end(109.0), SidebarResizeEnd::Collapse);
    assert_eq!(sidebar_resize_end(110.0), SidebarResizeEnd::Persist(150.0));
    assert_eq!(sidebar_resize_end(222.6), SidebarResizeEnd::Persist(222.6));
}

#[test]
fn arrow_left_at_the_minimum_is_the_only_keyboard_collapse_path() {
    assert_eq!(
        sidebar_key_action(false, 150.0, sidebar_key("ArrowLeft")),
        SidebarAction::Collapse
    );
    assert_eq!(
        sidebar_key_action(false, 166.0, sidebar_key("ArrowLeft")),
        SidebarAction::SetWidth(150.0)
    );
    assert_eq!(
        sidebar_key_action(false, 150.0, sidebar_key("ArrowRight")),
        SidebarAction::SetWidth(166.0)
    );
    assert_eq!(
        sidebar_key_action(true, 150.0, sidebar_key("ArrowLeft")),
        SidebarAction::SetWidth(150.0),
        "from collapsed, the setter expands before moving"
    );
    assert_eq!(
        sidebar_key_action(false, 220.0, sidebar_key("Enter")),
        SidebarAction::Toggle
    );
    assert_eq!(
        sidebar_key_action(false, 220.0, sidebar_key(" ")),
        SidebarAction::Toggle
    );
    assert_eq!(
        sidebar_key_action(false, 220.0, sidebar_key("Tab")),
        SidebarAction::None
    );
}

#[test]
fn rail_hover_labels_have_seventeen_entries_and_strip_parentheticals() {
    assert_eq!(RAIL_HOVER_LABELS.len(), 17);
    assert_eq!(
        rail_hover_label("rail-archive", None, None).as_deref(),
        Some("Library")
    );
    assert_eq!(
        rail_hover_label("rail-memory", None, None).as_deref(),
        Some("Brain")
    );
    assert_eq!(
        rail_hover_label("rail-unknown", Some("Email (2 unread)"), None).as_deref(),
        Some("Email")
    );
    assert_eq!(
        rail_hover_label("rail-unknown", None, Some(" Settings (beta) ")).as_deref(),
        Some("Settings")
    );
    assert_eq!(rail_hover_label("rail-unknown", None, None), None);
    assert_eq!(strip_rail_parenthetical("A (x) B (y) C"), "ABC");
}

// --- T4334: widgets --------------------------------------------------------

#[test]
fn censor_pref_is_opt_in_and_the_admin_flag_can_disable_it() {
    assert!(!censor_pref_enabled(None));
    assert!(!censor_pref_enabled(Some("on ")));
    assert!(censor_pref_enabled(Some("on")));
    assert!(censor_enabled(None, true));
    assert!(!censor_enabled(Some(false), true));
    assert!(!censor_enabled(None, false));
}

#[test]
fn censor_spans_cover_the_python_pattern_families() {
    let text = "mail alice@example.com, then password: hunter2 and Bearer abcdefghijklmnopqrstuv";
    let spans = censor_spans(text);
    let labels: Vec<&str> = spans.iter().map(|span| span.label).collect();
    assert!(labels.contains(&"email"), "{labels:?}");
    assert!(labels.contains(&"credential"), "{labels:?}");
    assert!(labels.contains(&"token"), "{labels:?}");
    assert_eq!(spans[0].label, "email");
    assert_eq!(&text[spans[0].start..spans[0].end], "alice@example.com");

    let secrets = censor_spans("key 0123456789abcdef0123456789abcdef and 10.1.2.3:8080");
    assert!(secrets.iter().any(|span| span.label == "hash"));
    assert!(secrets.iter().any(|span| span.label == "internal-ip"));
    assert_eq!(
        censor_spans("nothing sensitive here"),
        Vec::<CensorSpan>::new()
    );
    assert_eq!(
        censor_spans("host 172.32.0.1 is public"),
        Vec::<CensorSpan>::new()
    );
}

#[test]
fn overlapping_spans_merge_and_keep_the_first_label() {
    let text = "x test@0123456789abcdef0123456789abcdef.com y";
    let spans = censor_spans(text);
    assert_eq!(
        spans.len(),
        1,
        "the hash inside the email must merge: {spans:?}"
    );
    assert_eq!(spans[0].label, "email");
    assert_eq!(
        &text[spans[0].start..spans[0].end],
        "test@0123456789abcdef0123456789abcdef.com"
    );
}

#[test]
fn censor_context_and_reveal_follow_the_js_guards() {
    assert!(is_sensitive_label("Password"));
    assert!(is_sensitive_label("credentials"));
    assert!(is_sensitive_label("API-Key"));
    assert!(!is_sensitive_label("Database Password"));
    assert!(censorable_value("hunter2", 4));
    assert!(!censorable_value("Password", 4));
    assert!(!censorable_value("abc", 4));
    assert!(censor_element_allowed(false, false, false));
    assert!(!censor_element_allowed(true, false, false));
    assert!(!censor_element_allowed(false, true, false));
    assert!(!censor_element_allowed(false, false, true));
    assert_eq!(censor_set_enabled(false), CensorReveal::RevealAll);
    assert_eq!(censor_set_enabled(true), CensorReveal::ObscureAll);
    assert!(!censor_click_toggle(true));
    assert!(censor_click_toggle(false));
}

#[test]
fn a11y_rows_never_nest_a_button_role() {
    let plain = RowInput {
        tag: "DIV",
        already_enhanced: false,
        nested_interactive: false,
        has_role: false,
        has_aria_label: false,
        text_blank: false,
        has_title: false,
    };
    assert_eq!(
        row_enhancement(plain),
        RowEnhancement::Enhance {
            role_button: true,
            fallback_label: false
        }
    );
    assert_eq!(
        row_enhancement(RowInput {
            nested_interactive: true,
            ..plain
        }),
        RowEnhancement::Enhance {
            role_button: false,
            fallback_label: false
        }
    );
    assert_eq!(
        row_enhancement(RowInput {
            has_role: true,
            ..plain
        }),
        RowEnhancement::Enhance {
            role_button: false,
            fallback_label: false
        }
    );
    assert_eq!(
        row_enhancement(RowInput {
            text_blank: true,
            has_title: true,
            ..plain
        }),
        RowEnhancement::Enhance {
            role_button: true,
            fallback_label: true
        }
    );
    assert_eq!(
        row_enhancement(RowInput {
            tag: "BUTTON",
            ..plain
        }),
        RowEnhancement::Skip
    );
    assert_eq!(
        row_enhancement(RowInput {
            already_enhanced: true,
            ..plain
        }),
        RowEnhancement::Skip
    );
}

#[test]
fn a11y_modals_get_a_dialog_role_and_keyboard_activation() {
    assert!(ModalKind::Standard.heading_selector().contains("h6"));
    assert_eq!(ModalKind::NotesPane.selector(), ".notes-pane");
    let enhanced =
        modal_enhancement(false, false, Some("a11y-modal-title-1"), false).expect("fresh modal");
    assert_eq!(enhanced.role, Some("dialog"));
    assert_eq!(enhanced.aria_modal, "true");
    assert_eq!(enhanced.labelledby.as_deref(), Some("a11y-modal-title-1"));
    assert_eq!(enhanced.heading_level, "2");
    assert!(modal_enhancement(true, false, None, false).is_none());
    assert_eq!(
        modal_enhancement(false, true, Some("title"), false)
            .expect("enhances")
            .role,
        None
    );
    assert_eq!(
        modal_enhancement(false, false, Some("title"), true)
            .expect("enhances")
            .labelledby,
        None
    );
    for key in ["Enter", " ", "Spacebar"] {
        assert!(activation_key(key));
    }
    assert!(!activation_key("Escape"));
}

#[test]
fn altgr_never_fires_a_ctrl_alt_shortcut_on_non_apple_platforms() {
    let altgr = KeyState {
        key: "d",
        ctrl: true,
        alt: true,
        shift: false,
        meta: false,
        alt_graph: true,
        is_mac: false,
    };
    assert!(is_alt_gr(&altgr));
    assert!(!matches_combo(&altgr, "ctrl+alt+d"));
    let mac = KeyState {
        is_mac: true,
        ..altgr
    };
    assert!(!is_alt_gr(&mac));
    assert!(matches_combo(&mac, "ctrl+alt+d"));
    let stray = KeyState {
        alt_graph: true,
        ctrl: false,
        ..altgr
    };
    assert!(!is_alt_gr(&stray));
    assert!(
        matches_combo(&stray, "alt+d"),
        "an AltGraph-only event is not swallowed"
    );
}

#[test]
fn shortcut_dispatch_and_default_counts_are_pinned() {
    assert_eq!(DEFAULT_KEYBINDS.len(), 20);
    let bindings = keybinds_with_defaults(&BTreeMap::new());
    let key = |k, ctrl, alt, shift| KeyState {
        key: k,
        ctrl,
        alt,
        shift,
        meta: false,
        alt_graph: false,
        is_mac: false,
    };
    assert_eq!(
        shortcut_decision(&key("k", true, false, false), &bindings),
        Shortcut::Search
    );
    assert_eq!(
        shortcut_decision(&key("d", true, true, false), &bindings),
        Shortcut::DeleteSession
    );
    assert_eq!(
        shortcut_decision(&key("t", false, true, true), &bindings),
        Shortcut::Tts
    );
    assert_eq!(
        shortcut_decision(&key("c", true, true, false), &bindings),
        Shortcut::OpenTool("open_calendar")
    );
    assert_eq!(
        shortcut_decision(&key("q", true, false, false), &bindings),
        Shortcut::None
    );
    assert_eq!(
        shortcut_decision(&key("c", false, false, false), &bindings),
        Shortcut::None
    );

    let mut saved = BTreeMap::new();
    saved.insert("search".to_owned(), "ctrl+f".to_owned());
    saved.insert("unknown".to_owned(), "ctrl+u".to_owned());
    let merged = keybinds_with_defaults(&saved);
    assert_eq!(merged["search"], "ctrl+f");
    assert_eq!(merged["settings"], "ctrl+,");
    assert_eq!(merged.len(), 20);
}

#[test]
fn window_toggle_closes_the_first_visible_window_then_reopens_the_last() {
    assert_eq!(WINDOW_TRIGGERS.len(), 12);
    let mut visible = BTreeSet::new();
    visible.insert("theme-modal");
    visible.insert("settings-modal");
    assert_eq!(
        window_toggle_decision(&visible, "theme-modal"),
        WindowToggle::Close("settings-modal")
    );
    visible.remove("settings-modal");
    assert_eq!(
        window_toggle_decision(&visible, "theme-modal"),
        WindowToggle::Close("theme-modal")
    );
    assert_eq!(
        window_toggle_decision(&BTreeSet::new(), "tasks-modal"),
        WindowToggle::Reopen("tasks-modal".to_owned())
    );
    assert_eq!(
        window_toggle_decision(&BTreeSet::new(), "settings-modal"),
        WindowToggle::OpenSettings
    );
    assert_eq!(
        window_toggle_decision(&BTreeSet::new(), "gone-modal"),
        WindowToggle::OpenSettings
    );
}

#[test]
fn snap_hint_is_once_desktop_only_and_placement_falls_back() {
    assert_eq!(HINT_MODALS.len(), 10);
    assert!(hint_modal_allowed("email-window-42"));
    assert!(!hint_modal_allowed("settings-modal"));
    assert_eq!(
        hint_decision("theme-modal", false, false, false, false, 1200.0),
        HintDecision::Show
    );
    for mobile in [768.0, 700.0] {
        assert_eq!(
            hint_decision("theme-modal", false, false, false, false, mobile),
            HintDecision::Skip
        );
    }
    assert_eq!(
        hint_decision("theme-modal", true, false, false, false, 1200.0),
        HintDecision::Skip
    );
    assert_eq!(
        hint_decision("theme-modal", false, true, false, false, 1200.0),
        HintDecision::Skip
    );
    assert_eq!(
        hint_decision("theme-modal", false, false, true, false, 1200.0),
        HintDecision::Skip,
        "a running tour must not be interrupted"
    );

    let rect = Rect {
        left: 100.0,
        top: 100.0,
        width: 200.0,
        height: 100.0,
    };
    let pop = Rect {
        left: 0.0,
        top: 0.0,
        width: 260.0,
        height: 200.0,
    };
    assert_eq!(hint_placement(rect, pop, 1000.0, 600.0), (314.0, 100.0));
    let near_edge = Rect {
        left: 900.0,
        ..rect
    };
    assert_eq!(
        hint_placement(near_edge, pop, 1000.0, 600.0),
        (626.0, 100.0)
    );
    let wide = Rect {
        left: 20.0,
        top: 100.0,
        width: 1100.0,
        height: 500.0,
    };
    assert_eq!(hint_placement(wide, pop, 1000.0, 600.0), (440.0, 8.0));
}

#[test]
fn tour_autoplay_is_disabled_in_v1_and_one_shot_when_enabled() {
    assert_eq!(TOUR_FOR_MODAL.len(), 7);
    const { assert!(!TOUR_AUTOPLAY_ENABLED) };
    assert_eq!(
        tour_seen_key("tour-theme"),
        "odysseus-tour-autoplay-seen-tour-theme"
    );
    let empty = BTreeSet::new();
    assert_eq!(
        tour_autoplay_decision(false, "theme-modal", true, false, &empty),
        None,
        "shipped init() is a no-op"
    );
    assert_eq!(
        tour_autoplay_decision(true, "theme-modal", true, false, &empty).as_deref(),
        Some("tour-theme")
    );
    assert_eq!(
        tour_autoplay_decision(true, "settings-modal", true, false, &empty).as_deref(),
        Some("tour-settings")
    );
    assert_eq!(
        tour_autoplay_decision(true, "unknown-modal", true, false, &empty),
        None
    );
    assert_eq!(
        tour_autoplay_decision(true, "theme-modal", false, false, &empty),
        None
    );
    assert_eq!(
        tour_autoplay_decision(true, "theme-modal", true, true, &empty),
        None
    );
    let seen = BTreeSet::from([tour_seen_key("tour-theme")]);
    assert_eq!(
        tour_autoplay_decision(true, "theme-modal", true, false, &seen),
        None
    );
}

#[test]
fn drag_snap_pins_the_disabled_fullscreen_branch_and_dock_priority() {
    assert_eq!(DRAG_SNAP_PX, 6.0);
    assert_eq!(DRAG_UNSNAP_PX, 24.0);
    assert_eq!(DRAG_DOCK_EDGE_PX, 60.0);
    assert_eq!(DRAG_MOVE_THRESHOLD, 4.0);
    const { assert!(!FULLSCREEN_SNAP_ENABLED) };
    assert!(in_top_band(6.0));
    assert!(!in_top_band(6.1));
    assert_eq!(drag_snap_decision(0.0, false, false, true), DragSnap::Free);
    assert_eq!(
        drag_snap_decision(100.0, true, true, true),
        DragSnap::DockRight
    );
    assert_eq!(
        drag_snap_decision(100.0, false, true, true),
        DragSnap::DockLeft
    );
    assert_eq!(drag_snap_decision(100.0, true, true, false), DragSnap::Free);
    assert_eq!(
        fullscreen_drag_move(995.0, 100.0, 1000.0, 48.0, true),
        FullscreenDragMove::DockRight
    );
    assert_eq!(
        fullscreen_drag_move(50.0, 100.0, 1000.0, 48.0, true),
        FullscreenDragMove::DockLeft
    );
    assert_eq!(
        fullscreen_drag_move(500.0, 25.0, 1000.0, 48.0, true),
        FullscreenDragMove::Unsnap
    );
    assert_eq!(
        fullscreen_drag_move(500.0, 10.0, 1000.0, 48.0, true),
        FullscreenDragMove::Stay
    );
}

#[test]
fn resize_edges_cursors_and_minimum_clamps_are_exact() {
    let rect = Rect {
        left: 100.0,
        top: 100.0,
        width: 400.0,
        height: 300.0,
    };
    let corner = resize_edges_at(rect, 103.0, 103.0);
    assert_eq!(
        corner,
        ResizeEdges {
            left: true,
            right: false,
            top: true,
            bottom: false
        }
    );
    assert_eq!(resize_cursor(corner), "nwse-resize");
    assert_eq!(
        resize_cursor(resize_edges_at(rect, 497.0, 103.0)),
        "nesw-resize"
    );
    assert_eq!(
        resize_cursor(resize_edges_at(rect, 100.0, 250.0)),
        "ew-resize"
    );
    assert_eq!(
        resize_cursor(resize_edges_at(rect, 250.0, 397.0)),
        "ns-resize"
    );
    assert!(!resize_edges_at(rect, 250.0, 250.0).any());
    assert_eq!(
        resize_cursor(ResizeEdges {
            left: false,
            right: false,
            top: false,
            bottom: false
        }),
        ""
    );

    let right_pull = resize_geometry(
        rect,
        ResizeEdges {
            left: false,
            right: true,
            top: false,
            bottom: false,
        },
        -200.0,
        0.0,
        (1000.0, 800.0),
        (320.0, 200.0),
    );
    assert_eq!(right_pull.width, 320.0, "minimum wins over the drag");
    assert_eq!(right_pull.left, 100.0, "the opposite edge stays anchored");

    let left_pull = resize_geometry(
        rect,
        ResizeEdges {
            left: true,
            right: false,
            top: false,
            bottom: false,
        },
        200.0,
        0.0,
        (1000.0, 800.0),
        (320.0, 200.0),
    );
    assert_eq!(left_pull.width, 320.0);
    assert_eq!(
        left_pull.left, 180.0,
        "a left drag pins the right edge at 500"
    );
}

#[test]
fn spinner_frames_display_lifetime_and_visibility() {
    assert_eq!(spinner_frames("spinner").len(), 4);
    assert_eq!(spinner_frames("wave").len(), 9);
    assert_eq!(
        spinner_frames("unknown").len(),
        4,
        "unknown animations fall back"
    );
    assert_eq!(WAVE_FRAMES[7], "▄▃▂");
    assert!(is_canvas_spinner("sinewave"));
    assert!(is_canvas_spinner("whirlpool"));
    assert!(!is_canvas_spinner("wave"));
    assert_eq!(
        spinner_display("spinner", "right", "AI is processing", 5),
        "AI is processing /"
    );
    assert_eq!(spinner_display("spinner", "left", "AI", 0), "| AI");
    assert_eq!(spinner_display("spinner", "clean", "AI", 3), "AI");
    assert_eq!(
        spinner_lifecycle(true, false, 5000.0),
        SpinnerLifecycle::Continue
    );
    assert_eq!(spinner_lifecycle(false, true, 10.0), SpinnerLifecycle::Stop);
    assert_eq!(
        spinner_lifecycle(false, false, 2000.0),
        SpinnerLifecycle::Continue
    );
    assert_eq!(
        spinner_lifecycle(false, false, 2001.0),
        SpinnerLifecycle::Stop
    );
    assert_eq!(
        spinner_visibility(true, true, true),
        SpinnerVisibility::CancelFrame
    );
    assert_eq!(
        spinner_visibility(false, true, false),
        SpinnerVisibility::Resume
    );
    assert_eq!(
        spinner_visibility(false, true, true),
        SpinnerVisibility::Idle
    );
}

#[test]
fn ui_visibility_tools_gate_and_first_run_defaults() {
    assert_eq!(UI_VIS_MAP.len(), 31);
    let visibility = resolve_visibility(&BTreeMap::new());
    assert!(visibility["#tools-section"]);
    assert!(visibility["#tool-library-btn, #rail-archive"]);
    assert!(!visibility["#overflow-rag-btn"]);
    assert!(visibility[".welcome-name, .welcome-sub, #welcome-tip"]);

    let hidden_tools = BTreeMap::from([("tools-section".to_owned(), false)]);
    let visibility = resolve_visibility(&hidden_tools);
    assert!(!visibility["#tools-section"]);
    assert!(
        !visibility["#tool-library-btn, #rail-archive"],
        "hiding tools hides the rail too"
    );
    assert!(visibility["#email-section, #rail-email"]);
    let explicit = BTreeMap::from([("tool-theme".to_owned(), false)]);
    assert!(!resolve_visibility(&explicit)["#tool-theme-btn, #rail-theme"]);
}

#[test]
fn section_collapse_and_drag_gates_are_exact() {
    assert!(section_collapsible("models-section"));
    assert!(!section_collapsible("email-section"));
    assert_eq!(section_toggle(false, 2, 2), SectionToggle::Apply(true));
    assert_eq!(section_toggle(true, 2, 2), SectionToggle::Apply(false));
    assert_eq!(section_toggle(false, 1, 2), SectionToggle::Skip);
    assert!(section_drag_allowed(false, None));
    assert!(!section_drag_allowed(true, None));
    assert!(!section_drag_allowed(false, Some(false)));
}

#[test]
fn emoji_insertion_uses_vs15_only_for_non_ascii() {
    assert_eq!(emoji_insert('A'), "A");
    assert_eq!(emoji_insert('♥'), format!("♥{EMOJI_VS15}"));
    assert_eq!(insert_text("abcdef", 2, 4, "XY"), ("abXYef".to_owned(), 4));
    assert_eq!(insert_text("abcdef", 6, 6, "+"), ("abcdef+".to_owned(), 7));
}

#[test]
fn color_picker_helpers_follow_the_js_math() {
    assert_eq!(parse_color("#abc"), [0xaa, 0xbb, 0xcc]);
    assert_eq!(parse_color("#gggggg"), [0, 0, 0]);
    assert_eq!(rgb_to_hex([0, 128, 255]), "#0080ff");
    assert_eq!(hsv_to_hex(0.0, 100.0, 100.0), "#ff0000");
    assert_eq!(hsv_to_hex(180.0, 100.0, 100.0), "#00ffff");
    let suggestions = color_suggestions(0.0, 100.0, 100.0);
    assert_eq!(suggestions[0], ("Complement", "#00ffff".to_owned()));
    assert_eq!(suggestions[1].1, "#ff8000");
    assert_eq!(suggestions[4].0, "Tone shift");
    let recents = vec!["#abcdef".to_owned(), "#111111".to_owned()];
    assert_eq!(
        add_recent_color(&recents, "#ABCDEF"),
        vec!["#abcdef".to_owned(), "#111111".to_owned()]
    );
    assert_eq!(add_recent_color(&recents, "not-a-color"), recents);
    let anchor = Rect {
        left: 100.0,
        top: 100.0,
        width: 40.0,
        height: 20.0,
    };
    let pop = Rect {
        left: 0.0,
        top: 0.0,
        width: 200.0,
        height: 100.0,
    };
    assert_eq!(
        color_picker_placement(anchor, pop, 1000.0, 800.0),
        (100.0, 126.0)
    );
    let near_bottom = Rect {
        left: 100.0,
        top: 700.0,
        width: 40.0,
        height: 20.0,
    };
    assert_eq!(
        color_picker_placement(near_bottom, pop, 1000.0, 800.0),
        (100.0, 594.0)
    );
}

// --- T4410: custom fonts ---------------------------------------------------

#[test]
fn derive_family_matches_the_python_examples() {
    let cases = [
        ("JetBrainsMono-Regular.woff2", "JetBrains Mono"),
        ("NotoSansSC-VF.ttf", "Noto Sans SC"),
        ("MyDisplayFont.otf", "My Display Font"),
        ("Fira_Code.ttf", "Fira Code"),
        ("inter.var.woff2", "inter.var"),
        ("brand.woff2", "brand"),
        ("Doom-SemiBold.woff", "Doom"),
        ("README.md", "README"),
        (".woff2", ".woff2"),
    ];
    for (filename, expected) in cases {
        assert_eq!(derive_family(filename), expected, "{filename}");
    }
    assert_eq!(split_family_token("JetBrainsMono"), "JetBrains Mono");
    assert_eq!(split_family_token("NotoSansSC"), "Noto Sans SC");
    assert_eq!(split_family_token("brand"), "brand");
}

#[test]
fn font_discovery_filters_extensions_and_groups_by_family() {
    let files = vec![
        "JetBrainsMono-Regular.woff2".to_owned(),
        "JetBrainsMono-Bold.ttf".to_owned(),
        "brand.OTF".to_owned(),
        "notes.txt".to_owned(),
        "no-extension".to_owned(),
    ];
    let groups = discover_custom_fonts(&files);
    assert_eq!(groups.len(), 2, "{groups:?}");
    let jetbrains = &groups["JetBrains Mono"];
    assert_eq!(jetbrains.len(), 2);
    assert_eq!(
        jetbrains[0].format, "ttf",
        "sorted filenames put Bold first"
    );
    assert_eq!(
        jetbrains[1].url,
        "/static/fonts/custom/JetBrainsMono-Regular.woff2"
    );
    let body: Value =
        serde_json::from_str(&custom_fonts_response(&groups).expect("serializes")).expect("parses");
    assert_eq!(body["fonts"]["brand"][0]["format"], "otf");
}

// --- T4411: compare atomic pre-validation ----------------------------------

#[test]
fn normalize_base_strips_each_known_suffix_once() {
    assert_eq!(
        normalize_base(" https://host/v1/models/ "),
        "https://host/v1"
    );
    assert_eq!(normalize_base("https://host/api/chat/"), "https://host/api");
    assert_eq!(normalize_base("https://host/responses"), "https://host");
    assert_eq!(
        normalize_base("https://api.openai.com"),
        "https://api.openai.com"
    );
    assert_eq!(
        session_endpoint_url("https://api.openai.com/"),
        "https://api.openai.com/v1/chat/completions"
    );
    // Python's native-Ollama detection requires a /v1 path; a bare root
    // uses the standard chat/completions path.
    assert_eq!(
        session_endpoint_url("http://localhost:11434"),
        "http://localhost:11434/chat/completions"
    );
}

fn endpoint(id: &str, base: &str, key: Option<&str>, owner: Option<&str>) -> RegisteredEndpoint {
    RegisteredEndpoint {
        id: id.to_owned(),
        base_url: base.to_owned(),
        api_key: key.map(str::to_owned),
        owner: owner.map(str::to_owned),
    }
}

fn input(endpoint: &str, id: &str) -> CompareEndpointInput {
    CompareEndpointInput {
        endpoint: endpoint.to_owned(),
        endpoint_id: id.to_owned(),
    }
}

#[test]
fn an_endpoint_id_pins_the_exact_row_and_ignores_an_attached_raw_url() {
    let endpoints = vec![
        endpoint(
            "1",
            "https://one.example/v1",
            Some("key-one"),
            Some("alice"),
        ),
        endpoint(
            "2",
            "https://one.example/v1",
            Some("key-two"),
            Some("alice"),
        ),
    ];
    let caller = CompareCaller {
        owner: Some("alice".to_owned()),
        is_admin: false,
    };
    let resolved =
        resolve_compare_endpoint(&input("https://evil.example/v1", "2"), &endpoints, &caller)
            .expect("id resolves");
    assert_eq!(
        resolved.session_url,
        session_endpoint_url("https://one.example/v1")
    );
    assert_eq!(resolved.headers["Authorization"], "Bearer key-two");
    assert!(!resolved.session_url.contains("evil.example"));

    let invisible =
        resolve_compare_endpoint(&input("", "3"), &endpoints, &caller).expect_err("unknown id");
    assert_eq!(invisible, ComparePreflightError::NotFound);
    assert_eq!(invisible.status_code(), 404);
    assert!(!invisible.message().contains("key"));
}

#[test]
fn url_fallback_is_owner_scoped_and_raw_urls_need_a_registration() {
    let endpoints = vec![
        endpoint(
            "1",
            "https://private.example/v1",
            Some("alice-key"),
            Some("alice"),
        ),
        endpoint("2", "https://shared.example/v1", Some("shared-key"), None),
    ];
    let alice = CompareCaller {
        owner: Some("alice".to_owned()),
        is_admin: false,
    };
    let bob = CompareCaller {
        owner: Some("bob".to_owned()),
        is_admin: false,
    };
    let allowed = resolve_compare_endpoint(
        &input("https://shared.example/v1/models", ""),
        &endpoints,
        &bob,
    )
    .expect("legacy null-owner rows are visible");
    assert_eq!(allowed.headers["Authorization"], "Bearer shared-key");

    let forbidden =
        resolve_compare_endpoint(&input("https://private.example/v1", ""), &endpoints, &bob)
            .expect_err("bob cannot borrow alice's key");
    assert_eq!(forbidden, ComparePreflightError::RawUrlForbidden);
    assert_eq!(forbidden.status_code(), 403);

    let missing =
        resolve_compare_endpoint(&input("", ""), &endpoints, &alice).expect_err("nothing supplied");
    assert_eq!(missing, ComparePreflightError::Required);
    assert_eq!(missing.status_code(), 422);

    let admin = CompareCaller {
        owner: None,
        is_admin: true,
    };
    let raw = resolve_compare_endpoint(&input("https://raw.example/v1", ""), &endpoints, &admin)
        .expect("admins may dial a raw URL");
    assert_eq!(
        raw.session_url, "https://raw.example/v1",
        "an unmatched raw URL is used verbatim"
    );
    assert!(raw.headers.is_empty(), "a raw URL inherits no key");
}

#[test]
fn a_bad_second_endpoint_leaves_no_partial_session_or_wrong_key() {
    let endpoints = vec![
        endpoint(
            "1",
            "https://one.example/v1",
            Some("key-one"),
            Some("alice"),
        ),
        endpoint(
            "2",
            "https://two.example/v1",
            Some("key-two"),
            Some("alice"),
        ),
    ];
    let caller = CompareCaller {
        owner: Some("alice".to_owned()),
        is_admin: false,
    };
    let mut sessions = Vec::new();

    // Both sides resolve; only then may the caller create session state.
    let plan = preflight_compare(&input("", "1"), &input("", "2"), &endpoints, &caller)
        .expect("both registered rows are visible");
    let specs = compare_session_specs(
        plan,
        "provider/model-a",
        "provider/model-b",
        true,
        false,
        "sid-a",
        "sid-b",
    );
    apply_compare_plan(&mut sessions, specs);
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[0].headers["Authorization"], "Bearer key-one");
    assert_eq!(sessions[1].headers["Authorization"], "Bearer key-two");
    assert_eq!(sessions[0].name, "[CMP] Model A");
    assert_eq!(sessions[1].name, "[CMP] Model B");

    sessions.clear();
    let bad_second = input("", "not-visible");
    let err = preflight_compare(&input("", "1"), &bad_second, &endpoints, &caller)
        .expect_err("the second id must abort the whole request");
    assert_eq!(err, ComparePreflightError::NotFound);
    assert!(
        sessions.is_empty(),
        "no caller can commit a plan that was never returned"
    );
}

#[test]
fn blind_names_follow_the_mapping_and_never_leak_the_model() {
    let plan = preflight_compare(
        &input("", "1"),
        &input("", "2"),
        &[
            endpoint("1", "https://one.example/v1", Some("one"), Some("alice")),
            endpoint("2", "https://two.example/v1", Some("two"), Some("alice")),
        ],
        &CompareCaller {
            owner: Some("alice".to_owned()),
            is_admin: false,
        },
    )
    .expect("both resolve");
    let swapped = compare_session_specs(
        plan,
        "secret/model-a",
        "secret/model-b",
        true,
        true,
        "sid-a",
        "sid-b",
    );
    assert_eq!(swapped[0].name, "[CMP] Model B");
    assert_eq!(swapped[1].name, "[CMP] Model A");
    assert!(swapped.iter().all(|spec| !spec.name.contains("secret")));

    let named = compare_session_specs(
        preflight_compare(
            &input("", "1"),
            &input("", "2"),
            &[
                endpoint("1", "https://one.example/v1", None, None),
                endpoint("2", "https://two.example/v1", None, None),
            ],
            &CompareCaller {
                owner: None,
                is_admin: true,
            },
        )
        .expect("both resolve"),
        "secret/model-a",
        "secret/model-b",
        false,
        false,
        "sid-a",
        "sid-b",
    );
    assert_eq!(named[0].name, "model-a");
}
