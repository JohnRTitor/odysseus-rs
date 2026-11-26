//! Mutation-sensitive tests for the pure Settings shell decisions.
//!
//! Every invariant from the task is pinned with an explicit assertion over the
//! shipped data, not over a mock registry: a removed panel, a dropped admin
//! gate, a skipped cache invalidation or a removed `AltGr` guard fails here.

use odysseus_services::{
    settings_more::{
        ADMIN_SECTION_COUNT, AdminController, AdminNavigation, AdminRefusal, AdminSection,
        AdminSession, CacheDecision, Caller, ConfigCache, ConfigKind, ConfigWrite,
        DEFAULT_KEYBINDS, EXPECTED_GROUP_COUNT, EXPECTED_PANEL_COUNT, ElementKind, FocusDecision,
        KeyBinding, KeyEvent, Modifiers, NavigationDecision, NestedInteractive, Platform,
        RegistryBlocker, RowRole, ShellDecision, TextColor, admin_navigation, contrast_ratio,
        focus_decision, is_altgr_event, matched_action, matches_combo, navigate_panel,
        readable_text_color, registry_decision,
    },
    settings_policy::{
        DEFAULT_SETTINGS_PANEL_ID, PANEL_COMPONENT_IDS, SETTINGS_GROUPS, SETTINGS_PANELS, panel,
        registry_is_valid,
    },
};

fn event(key: &str, modifiers: Modifiers) -> KeyEvent<'_> {
    KeyEvent { key, modifiers }
}

/// Builds the event that would match `combo` if the `AltGr` guard were absent.
/// Deliberately independent of the library's parser: the test must still match
/// when the guard is the only thing being changed.
fn event_for_combo(combo: &str, alt_graph: bool) -> Option<KeyEvent<'_>> {
    let mut ctrl = false;
    let mut alt = false;
    let mut shift = false;
    let mut key = "";
    for part in combo.split('+') {
        match part {
            "ctrl" => ctrl = true,
            "alt" => alt = true,
            "shift" => shift = true,
            "" => return None,
            _ => key = part,
        }
    }
    let modifiers = Modifiers::empty()
        .ctrl(ctrl)
        .alt(alt)
        .shift(shift)
        .alt_graph(alt_graph);
    (ctrl || alt || shift).then_some(event(key, modifiers))
}

// ─── T2104 — five groups, thirteen panels, registry-level decision ───────────

#[test]
fn registry_has_exactly_five_groups_and_thirteen_panels() {
    assert_eq!(SETTINGS_GROUPS.len(), EXPECTED_GROUP_COUNT);
    assert_eq!(SETTINGS_GROUPS.len(), 5);
    assert_eq!(SETTINGS_PANELS.len(), EXPECTED_PANEL_COUNT);
    assert_eq!(SETTINGS_PANELS.len(), 13);
}

#[test]
fn every_shipped_panel_id_is_registered() {
    let expected = [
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
    assert_eq!(expected.len(), EXPECTED_PANEL_COUNT);
    for id in expected {
        assert!(panel(id).is_some(), "missing registry panel: {id}");
    }
}

#[test]
fn shipped_component_tree_mounts_the_shell() {
    assert!(registry_is_valid(&PANEL_COMPONENT_IDS));
    assert_eq!(
        registry_decision(&PANEL_COMPONENT_IDS),
        ShellDecision::Mount
    );
}

#[test]
fn missing_component_blocks_the_shell() {
    let reduced = &PANEL_COMPONENT_IDS[..PANEL_COMPONENT_IDS.len() - 1];
    assert_eq!(
        registry_decision(reduced),
        ShellDecision::Blocked(RegistryBlocker::Inconsistent)
    );
}

#[test]
fn duplicate_or_orphan_component_blocks_the_shell() {
    let mut duplicated = PANEL_COMPONENT_IDS.to_vec();
    duplicated.push("ai");
    assert_eq!(
        registry_decision(&duplicated),
        ShellDecision::Blocked(RegistryBlocker::Inconsistent)
    );
    let mut orphaned = PANEL_COMPONENT_IDS.to_vec();
    orphaned.push("not-a-panel");
    assert_eq!(
        registry_decision(&orphaned),
        ShellDecision::Blocked(RegistryBlocker::Inconsistent)
    );
}

#[test]
fn default_panel_is_registered_and_public() {
    let entry = panel(DEFAULT_SETTINGS_PANEL_ID).expect("default panel must be registered");
    assert_eq!(entry.id, "services");
    assert_ne!(entry.label, "");
}

// ─── T2105 — one shell, deferred admin panels ────────────────────────────────

#[test]
fn admin_managed_panels_defer_to_the_admin_controller() {
    let ids = [
        "services",
        "added-models",
        "integrations",
        "tools",
        "users",
        "system",
    ];
    for id in ids {
        assert_eq!(
            navigate_panel(
                ShellDecision::Mount,
                id,
                Caller::Admin,
                AdminController::Available
            ),
            NavigationDecision::DeferToAdmin(id),
            "expected admin controller to own {id}"
        );
    }
}

#[test]
fn settings_owned_panels_activate_inside_the_shell() {
    let ids = [
        "ai",
        "search",
        "email",
        "reminders",
        "appearance",
        "shortcuts",
        "account",
    ];
    for id in ids {
        assert_eq!(
            navigate_panel(
                ShellDecision::Mount,
                id,
                Caller::NonAdmin,
                AdminController::Available
            ),
            NavigationDecision::Activate(id),
            "expected local activation for {id}"
        );
    }
}

#[test]
fn unknown_panel_falls_back_to_the_default() {
    assert_eq!(
        navigate_panel(
            ShellDecision::Mount,
            "no-such-panel",
            Caller::Admin,
            AdminController::Available
        ),
        NavigationDecision::Fallback(DEFAULT_SETTINGS_PANEL_ID)
    );
}

#[test]
fn unavailable_admin_controller_falls_through_to_local_activation() {
    assert_eq!(
        navigate_panel(
            ShellDecision::Mount,
            "services",
            Caller::Admin,
            AdminController::Unavailable
        ),
        NavigationDecision::Activate("services")
    );
}

#[test]
fn broken_registry_refuses_every_navigation() {
    let broken = registry_decision(&[]);
    for id in ["services", "ai", "users", "no-such-panel"] {
        assert_eq!(
            navigate_panel(broken, id, Caller::Admin, AdminController::Available),
            NavigationDecision::Blocked
        );
    }
}

// ─── T2106 — ten admin sections, admin-only navigation ────────────────────────

#[test]
fn there_are_exactly_ten_admin_sections() {
    let expected = [
        "users",
        "tokens",
        "webhooks",
        "mcp",
        "providers",
        "endpoints",
        "db-stats",
        "diagnostics",
        "backup",
        "wipe",
    ];
    assert_eq!(ADMIN_SECTION_COUNT, 10);
    assert_eq!(AdminSection::ALL.len(), ADMIN_SECTION_COUNT);
    for (section, id) in AdminSection::ALL.into_iter().zip(expected) {
        assert_eq!(section.as_str(), id);
        assert_eq!(AdminSection::parse(id), Some(section));
    }
}

#[test]
fn admin_session_exists_only_for_an_admin_caller() {
    assert!(AdminSession::authorize(Caller::Admin).is_ok());
    assert_eq!(
        AdminSession::authorize(Caller::NonAdmin),
        Err(AdminRefusal::NotAdmin)
    );
}

#[test]
fn every_admin_section_refuses_a_non_admin() {
    for section in AdminSection::ALL {
        assert_eq!(
            admin_navigation(Caller::NonAdmin, section.as_str()),
            AdminNavigation::Refused(AdminRefusal::NotAdmin),
            "non-admin reached {}",
            section.as_str()
        );
    }
    assert_eq!(
        admin_navigation(Caller::NonAdmin, "not-a-section"),
        AdminNavigation::Refused(AdminRefusal::NotAdmin)
    );
}

#[test]
fn non_admin_navigation_refuses_admin_only_settings_panels() {
    for id in ["tools", "users", "system"] {
        assert_eq!(
            navigate_panel(
                ShellDecision::Mount,
                id,
                Caller::NonAdmin,
                AdminController::Available
            ),
            NavigationDecision::Refused,
            "non-admin navigated to {id}"
        );
    }
}

#[test]
fn admin_session_opens_every_known_section() {
    let session = AdminSession::authorize(Caller::Admin).expect("admin gate must pass");
    for section in AdminSection::ALL {
        assert_eq!(
            session.navigate(section.as_str()),
            AdminNavigation::Open(section)
        );
        assert_eq!(
            admin_navigation(Caller::Admin, section.as_str()),
            AdminNavigation::Open(section)
        );
    }
}

#[test]
fn unknown_admin_section_is_refused_even_for_an_admin() {
    let session = AdminSession::authorize(Caller::Admin).expect("admin gate must pass");
    assert_eq!(
        session.navigate("Users"),
        AdminNavigation::Refused(AdminRefusal::UnknownSection)
    );
    assert_eq!(
        admin_navigation(Caller::Admin, "settings"),
        AdminNavigation::Refused(AdminRefusal::UnknownSection)
    );
}

// ─── T2107 — shared config cache invalidation ────────────────────────────────

#[test]
fn fresh_snapshot_is_served() {
    let mut cache = ConfigCache::new();
    let token = cache.fetched(ConfigKind::Settings);
    assert_eq!(token.kind(), ConfigKind::Settings);
    assert_eq!(cache.decide(token), CacheDecision::Serve(token));
}

#[test]
fn settings_write_invalidates_the_settings_snapshot() {
    let mut cache = ConfigCache::new();
    let stale = cache.fetched(ConfigKind::Settings);
    cache.record_write(ConfigWrite::Settings);
    assert_eq!(cache.decide(stale), CacheDecision::Stale(stale));
    let fresh = cache.fetched(ConfigKind::Settings);
    assert_eq!(cache.decide(fresh), CacheDecision::Serve(fresh));
    assert_eq!(cache.decide(stale), CacheDecision::Stale(stale));
}

#[test]
fn settings_write_does_not_invalidate_the_tools_snapshot() {
    let mut cache = ConfigCache::new();
    let tools = cache.fetched(ConfigKind::Tools);
    cache.record_write(ConfigWrite::Settings);
    assert_eq!(cache.decide(tools), CacheDecision::Serve(tools));
}

#[test]
fn tools_write_invalidates_both_snapshots() {
    let mut cache = ConfigCache::new();
    let settings = cache.fetched(ConfigKind::Settings);
    let tools = cache.fetched(ConfigKind::Tools);
    cache.record_write(ConfigWrite::Tools);
    assert_eq!(cache.decide(settings), CacheDecision::Stale(settings));
    assert_eq!(cache.decide(tools), CacheDecision::Stale(tools));
}

#[test]
fn cache_without_a_fetch_refetches() {
    let cache = ConfigCache::default();
    let token = ConfigCache::new().fetched(ConfigKind::Settings);
    assert_eq!(cache.decide(token), CacheDecision::Refetch);
}

// ─── T2108 — shortcuts and the AltGr guard ───────────────────────────────────

#[test]
fn altgr_predicate_follows_the_platform_truth_table() {
    let altgr = event("n", Modifiers::empty().ctrl(true).alt(true).alt_graph(true));
    assert!(is_altgr_event(&altgr, Platform::Other));
    assert!(!is_altgr_event(&altgr, Platform::Mac));

    let real_ctrl_alt = event("n", Modifiers::empty().ctrl(true).alt(true));
    assert!(!is_altgr_event(&real_ctrl_alt, Platform::Other));

    let level3 = event("@", Modifiers::empty().alt_graph(true));
    assert!(!is_altgr_event(&level3, Platform::Other));
    let ctrl_only = event("@", Modifiers::empty().ctrl(true).alt_graph(true));
    assert!(!is_altgr_event(&ctrl_only, Platform::Other));
    let alt_only = event("@", Modifiers::empty().alt(true).alt_graph(true));
    assert!(!is_altgr_event(&alt_only, Platform::Other));
}

#[test]
fn altgr_never_matches_any_default_binding() {
    // The guard applies to events that browsers report as Ctrl+Alt+AltGraph;
    // an AltGraph flag on a plain Ctrl key is not an AltGr keystroke.
    let mut collisions = 0;
    for binding in DEFAULT_KEYBINDS {
        let Some(candidate) = event_for_combo(binding.combo, true) else {
            continue;
        };
        if !is_altgr_event(&candidate, Platform::Other) {
            continue;
        }
        collisions += 1;
        assert!(
            !matches_combo(&candidate, binding.combo, Platform::Other),
            "AltGr fired the default binding {}",
            binding.action
        );
        assert_eq!(
            matched_action(&candidate, &DEFAULT_KEYBINDS, Platform::Other),
            None,
            "AltGr resolved to an action for {}",
            binding.action
        );
    }
    assert!(
        collisions >= 6,
        "the destructive ctrl+alt defaults must be exercised"
    );
}

#[test]
fn genuine_ctrl_alt_still_fires_the_destructive_shortcut() {
    let real = event("n", Modifiers::empty().ctrl(true).alt(true));
    assert!(matches_combo(&real, "ctrl+alt+n", Platform::Other));
    assert_eq!(
        matched_action(&real, &DEFAULT_KEYBINDS, Platform::Other),
        Some("new_session")
    );
}

#[test]
fn mac_option_combo_still_matches_with_altgraph_set() {
    let mac = event("d", Modifiers::empty().ctrl(true).alt(true).alt_graph(true));
    assert!(matches_combo(&mac, "ctrl+alt+d", Platform::Mac));
    assert_eq!(
        matched_action(&mac, &DEFAULT_KEYBINDS, Platform::Mac),
        Some("delete_session")
    );
}

#[test]
fn ctrl_meta_and_plain_keys_still_match() {
    let search = event("K", Modifiers::empty().ctrl(true));
    assert!(matches_combo(&search, "ctrl+k", Platform::Other));
    let cmd = KeyEvent {
        key: "k",
        modifiers: Modifiers::empty().meta(true),
    };
    assert!(matches_combo(&cmd, "ctrl+k", Platform::Other));
    let escape = event("Escape", Modifiers::empty());
    assert_eq!(
        matched_action(&escape, &DEFAULT_KEYBINDS, Platform::Other),
        Some("cancel")
    );
}

#[test]
fn unbound_and_malformed_combos_never_match() {
    let any = event("k", Modifiers::empty().ctrl(true));
    assert!(!matches_combo(&any, "", Platform::Other));
    assert!(!matches_combo(&any, "ctrl+", Platform::Other));
    assert!(!matches_combo(&any, "ctrl+k+x", Platform::Other));
    let unbound: Vec<&KeyBinding> = DEFAULT_KEYBINDS
        .iter()
        .filter(|binding| binding.combo.is_empty())
        .collect();
    assert_eq!(unbound.len(), 9);
    assert_eq!(
        matched_action(&any, unbound.iter().copied(), Platform::Other),
        None
    );
}

#[test]
fn default_bindings_are_twenty_unique_actions() {
    assert_eq!(DEFAULT_KEYBINDS.len(), 20);
    let mut actions: Vec<&str> = DEFAULT_KEYBINDS
        .iter()
        .map(|binding| binding.action)
        .collect();
    actions.sort_unstable();
    let count = actions.len();
    actions.dedup();
    assert_eq!(actions.len(), count);
}

// ─── T2111 — focus and contrast decisions ────────────────────────────────────

#[test]
fn native_controls_are_left_alone() {
    for nested in [NestedInteractive::Absent, NestedInteractive::Present] {
        assert_eq!(
            focus_decision(ElementKind::NativeControl, nested, false),
            FocusDecision::LeaveAlone
        );
    }
}

#[test]
fn click_only_rows_become_focusable_and_activatable() {
    assert_eq!(
        focus_decision(ElementKind::GenericRow, NestedInteractive::Absent, true),
        FocusDecision::Enhance {
            role: RowRole::Button,
            needs_name: false
        }
    );
}

#[test]
fn nested_interactive_rows_do_not_get_a_button_role() {
    assert_eq!(
        focus_decision(ElementKind::GenericRow, NestedInteractive::Present, true),
        FocusDecision::Enhance {
            role: RowRole::None,
            needs_name: false
        }
    );
}

#[test]
fn unnamed_rows_need_an_accessible_name() {
    assert_eq!(
        focus_decision(ElementKind::GenericRow, NestedInteractive::Absent, false),
        FocusDecision::Enhance {
            role: RowRole::Button,
            needs_name: true
        }
    );
}

#[test]
fn readable_text_color_picks_the_higher_contrast_option() {
    assert_eq!(readable_text_color("#ffffff"), TextColor::Ink);
    assert_eq!(readable_text_color("#000000"), TextColor::White);
    assert_eq!(readable_text_color("#fff"), TextColor::Ink);
    assert_eq!(readable_text_color("#ff0000"), TextColor::Ink);
}

#[test]
fn invalid_background_keeps_the_theme_foreground() {
    for invalid in ["", "fff", "#12345", "#gggfff", "not-a-colour"] {
        assert_eq!(readable_text_color(invalid), TextColor::Fallback);
    }
    assert_eq!(TextColor::Fallback.as_str(), "var(--fg)");
}

#[test]
fn chosen_text_color_always_beats_the_alternative() {
    for background in [
        "#000000", "#ffffff", "#112233", "#ff0000", "#00ff00", "#808080",
    ] {
        let chosen = readable_text_color(background);
        let ink = contrast_ratio(TextColor::Ink.as_str(), background).expect("ink is valid");
        let white = contrast_ratio(TextColor::White.as_str(), background).expect("white is valid");
        let (own, other) = if chosen == TextColor::Ink {
            (ink, white)
        } else {
            assert_eq!(chosen, TextColor::White);
            (white, ink)
        };
        assert!(
            own >= other,
            "chosen {chosen:?} has less contrast on {background}"
        );
    }
    assert_eq!(contrast_ratio("#ffffff", "#ffffff"), Some(1.0));
    assert_eq!(contrast_ratio("#abc", "#aabbcc"), Some(1.0));
    assert_eq!(contrast_ratio("#zzzzzz", "#ffffff"), None);
}

#[test]
fn readable_text_color_matches_python_ink_luminance_and_boundary() {
    // The critic's finding: Python hardcodes ink luminance 0.006 and uses >=.
    // #7a7a7a (luminance ~0.1946) must choose Ink, not White.
    use odysseus_services::settings_more::{TextColor, readable_text_color};
    assert_eq!(readable_text_color("#7a7a7a"), TextColor::Ink);
    assert_eq!(readable_text_color("#ffffff"), TextColor::Ink);
    assert_eq!(readable_text_color("#000000"), TextColor::White);
}
