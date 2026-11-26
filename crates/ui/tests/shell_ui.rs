//! Integration tests for the DOM-free shell/navigation decisions in
//! `crates/ui/src/shell_ui.rs`.
//!
//! Every expected value comes from the Python/JS source. Stubbing a rule —
//! accepting a reserved username, opening an unknown deep link, letting a
//! typing target close a modal, caching a failed lazy import, redirecting a
//! 401 from `/api/auth/login`, retaining a previous user's cached state —
//! fails at least one test here.

use {odysseus_ui::shell_ui::*, std::collections::BTreeSet};

// --- T4314: login surface --------------------------------------------------

#[test]
fn login_status_chooses_mode_and_authenticated_users_are_redirected() {
    let status = AuthStatus {
        authenticated: false,
        configured: false,
        signup_enabled: true,
    };
    let first = login_bootstrap(Some(status), Some("1.2.3"), Some("alice"));
    assert!(
        matches!(first, LoginBootstrap::Surface(_)),
        "unconfigured browser must see the setup surface"
    );
    let LoginBootstrap::Surface(surface) = first else {
        return;
    };
    assert_eq!(surface.mode, LoginMode::Setup);
    assert!(surface.signup_allowed);
    assert_eq!(surface.version_label, "v1.2.3");
    assert_eq!(surface.prefill_user.as_deref(), Some("alice"));
    assert_eq!(
        login_bootstrap(
            Some(AuthStatus {
                authenticated: true,
                configured: true,
                signup_enabled: false,
            }),
            None,
            None
        ),
        LoginBootstrap::RedirectToApp
    );
    let second = login_bootstrap(None, None, None);
    assert!(
        matches!(second, LoginBootstrap::Surface(_)),
        "a failed status fetch must still show the form"
    );
    let LoginBootstrap::Surface(fallback) = second else {
        return;
    };
    assert_eq!(fallback.mode, LoginMode::Login);
    assert!(!fallback.signup_allowed);
    assert_eq!(fallback.version_label, "");
}

#[test]
fn login_mode_fields_and_toggle_match_setmode() {
    let setup = login_fields(LoginMode::Setup, true);
    assert!(setup.confirm && !setup.remember && !setup.toggle);
    assert_eq!(setup.submit_text, "Create Admin Account");
    assert_eq!(setup.note, "First-time setup — create your admin account");
    let signup = login_fields(LoginMode::Signup, false);
    assert!(signup.confirm && signup.toggle && !signup.remember);
    assert_eq!(signup.submit_text, "Create Account");
    assert_eq!(signup.toggle_text, "Already have an account? ");
    assert_eq!(signup.toggle_link, "Sign in");
    let login = login_fields(LoginMode::Login, false);
    assert!(!login.confirm && login.remember && !login.toggle);
    assert_eq!(login.submit_text, "Sign In");
    assert!(login_fields(LoginMode::Login, true).toggle);
    assert_eq!(toggled_login_mode(LoginMode::Login), LoginMode::Signup);
    assert_eq!(toggled_login_mode(LoginMode::Setup), LoginMode::Login);
}

#[test]
fn new_account_validation_checks_match_min_length_and_reserved_order() {
    let policy = LoginPolicy {
        min_length: 8,
        reserved_usernames: vec!["admin".to_owned(), "root".to_owned()],
    };
    assert_eq!(
        validate_new_account(LoginMode::Setup, "bob", "short", "short", &policy),
        Err(LoginValidation::TooShort(8))
    );
    assert_eq!(
        validate_new_account(LoginMode::Signup, "bob", "abc", "xyz", &policy),
        Err(LoginValidation::PasswordMismatch)
    );
    assert_eq!(
        validate_new_account(LoginMode::Setup, " ADMIN ", "password", "password", &policy),
        Err(LoginValidation::Reserved)
    );
    assert_eq!(
        validate_new_account(LoginMode::Setup, "bob", "password", "password", &policy),
        Ok(())
    );
    // Login mode never runs these checks.
    assert_eq!(
        validate_new_account(LoginMode::Login, "ADMIN", "x", "y", &policy),
        Ok(())
    );
    assert_eq!(LoginPolicy::default().min_length, 8);
}

#[test]
fn totp_step_show_verify_and_empty_code_are_distinct() {
    assert_eq!(totp_step(true, false, false, ""), TotpStep::ShowInput);
    assert_eq!(totp_step(true, true, true, ""), TotpStep::NeedCode);
    assert_eq!(totp_step(true, true, true, " 123456 "), TotpStep::Verify);
    assert_eq!(totp_step(false, false, true, ""), TotpStep::Finish);
}

#[test]
fn password_eye_toggle_and_remember_user_are_pure() {
    let shown = password_visibility(true);
    assert!(shown.shown);
    assert_eq!(shown.aria_label, "Hide password");
    assert_eq!(password_visibility(false).aria_label, "Show password");
    assert_eq!(
        remember_user(true, "  alice "),
        RememberUser::Store("alice".to_owned())
    );
    assert_eq!(remember_user(false, "alice"), RememberUser::Forget);
    assert_eq!(version_label("2.0"), "v2.0");
}

// --- T4315: prefetch, viewport and canvas bootstrap -----------------------

#[test]
fn prefetch_handoff_writes_only_successes_and_always_redirects() {
    let plan = prefetch_handoff(PrefetchPayloads {
        sessions: Some("[1]".to_owned()),
        features: None,
        settings: Some("{}".to_owned()),
    });
    assert_eq!(
        plan.writes,
        vec![
            (PrefetchKey::Sessions, "[1]".to_owned()),
            (PrefetchKey::Settings, "{}".to_owned()),
        ]
    );
    assert!(plan.clear_session_active);
    assert_eq!(plan.redirect_to, "/");
    assert_eq!(PrefetchKey::Features.storage_key(), "ody-prefetch-features");
    assert_eq!(
        prefetch_handoff(PrefetchPayloads {
            sessions: None,
            features: None,
            settings: None,
        })
        .writes
        .len(),
        0
    );
}

#[test]
fn visual_viewport_keyboard_threshold_is_exact() {
    assert_eq!(
        visual_viewport_shift(300, 400),
        KeyboardShift {
            padding_top: "5vh",
            scroll_focused_input: true
        }
    );
    assert_eq!(
        visual_viewport_shift(320, 400),
        KeyboardShift {
            padding_top: "",
            scroll_focused_input: false
        }
    );
}

#[test]
fn login_background_bootstrap_excludes_perlin_flow_and_static_patterns() {
    assert_eq!(LOGIN_BACKGROUND_PATTERNS.len(), 7);
    assert!(!LOGIN_BACKGROUND_PATTERNS.contains(&"perlin-flow"));
    assert_eq!(
        login_background_bootstrap("dots"),
        Some(BackgroundBootstrap {
            body_class: "bg-pattern-dots".to_owned(),
            canvas: None
        })
    );
    assert_eq!(
        login_background_bootstrap("synapse").and_then(|b| b.canvas),
        Some(CanvasPattern::Synapse)
    );
    assert_eq!(CanvasPattern::PerlinFlow.class_suffix(), "perlin-flow");
    assert_eq!(login_background_bootstrap("perlin-flow"), None);
    assert_eq!(login_background_bootstrap("unknown"), None);
    assert_eq!(login_effect_defaults("midnight").intensity, 0.5);
    assert_eq!(login_effect_defaults("terminal").intensity, 0.8);
    assert_eq!(login_effect_defaults("unknown").intensity, 1.0);
}

// --- T4316: page routes ----------------------------------------------------

#[test]
fn the_nine_deep_links_resolve_to_the_right_panels() {
    assert_eq!(PAGE_ROUTES.len(), 9);
    let notes = page_route("/notes").expect("notes route");
    assert_eq!(notes.panel, Some("notes-panel"));
    assert!(notes.collapse_sidebar_to_rail && notes.fullscreen);
    assert!(!notes.needs_sessions);
    let email = page_route("/email").expect("email route");
    assert_eq!(email.panel, Some("email-lib-modal"));
    assert!(email.needs_sessions);
    let backgrounds = page_route("/backgrounds").expect("backgrounds route");
    assert_eq!(backgrounds.panel, None);
    assert_eq!(backgrounds.opener, RouteOpener::Backgrounds);
    for path in [
        "/calendar",
        "/cookbook",
        "/memory",
        "/gallery",
        "/tasks",
        "/library",
    ] {
        assert!(
            page_route(path).is_some_and(|route| route.panel.is_some()),
            "{path}"
        );
    }
    assert_eq!(page_route("/Notes"), None);
    assert_eq!(page_route("/bogus"), None);
}

#[test]
fn deferred_routes_wait_only_for_email_sessions() {
    assert_eq!(deferred_route(None, true, false), DeferredRoute::None);
    assert_eq!(
        deferred_route(Some("/notes"), false, false),
        DeferredRoute::None
    );
    assert_eq!(
        deferred_route(Some("/email"), true, false),
        DeferredRoute::HoldForSessions
    );
    assert_eq!(
        deferred_route(Some("/email"), true, true),
        DeferredRoute::Fire("/email")
    );
    assert_eq!(
        deferred_route(Some("/bogus"), true, true),
        DeferredRoute::None
    );
}

// --- T4317: sidebar modes and rail ----------------------------------------

#[test]
fn sidebar_modes_are_a_closed_set_with_a_startup_override() {
    assert_eq!(SidebarMode::parse(Some("mini")), SidebarMode::Mini);
    assert_eq!(SidebarMode::parse(Some("off")), SidebarMode::Off);
    assert_eq!(SidebarMode::parse(Some("bogus")), SidebarMode::Full);
    assert_eq!(SidebarMode::Mini.as_str(), "mini");
    assert!(SidebarMode::Mini.rail_visible() && !SidebarMode::Mini.sidebar_visible());
    assert_eq!(hamburger_mode(SidebarMode::Full, false), SidebarMode::Mini);
    assert_eq!(hamburger_mode(SidebarMode::Mini, false), SidebarMode::Full);
    assert_eq!(hamburger_mode(SidebarMode::Full, true), SidebarMode::Off);
    assert_eq!(hamburger_mode(SidebarMode::Off, true), SidebarMode::Full);
    assert_eq!(
        stored_mode_at_start(Some("full"), 600, true),
        SidebarMode::Off
    );
    assert_eq!(
        stored_mode_at_start(Some("full"), 600, false),
        SidebarMode::Full
    );
    assert_eq!(Side::parse(Some("right")), Side::Right);
    assert_eq!(Side::parse(Some("left")), Side::Left);
    assert_eq!(Side::parse(None), Side::Left);
    assert_eq!(SIDEBAR_MODE_KEY, "odysseus-sidebar-mode");
    assert_eq!(SIDEBAR_SIDE_KEY, "sidebar-side");
}

#[test]
fn rail_sync_derives_body_classes_and_mode() {
    let mini = rail_sync(Side::Right, true, false, false);
    assert!(mini.rail_displayed && mini.rail_right);
    assert_eq!(mini.mode, SidebarMode::Mini);
    assert_eq!(mini.body_classes[0], Some("hamburger-right"));
    assert_eq!(mini.body_classes[1], Some("sidebar-collapsed"));
    let off = rail_sync(Side::Left, true, true, false);
    assert!(!off.rail_displayed);
    assert_eq!(off.mode, SidebarMode::Off);
    assert!(off.body_classes.contains(&Some("hamburger-only")));
    assert!(off.body_classes.contains(&Some("hamburger-left")));
    let full = rail_sync(Side::Left, false, true, false);
    assert_eq!(full.mode, SidebarMode::Full);
    assert!(!full.body_classes.contains(&Some("sidebar-collapsed")));
    let mobile_mini = rail_sync(Side::Left, true, true, true);
    assert!(mobile_mini.rail_displayed);
}

// --- T4318: auto-collapse, backdrop, swipes, tool-tap ---------------------

#[test]
fn auto_collapse_suppresses_tile_snapped_narrow_chat() {
    assert_eq!(
        auto_collapse(600, 1000, SidebarVisibility::Visible, false),
        AutoCollapse::Collapse
    );
    assert_eq!(
        auto_collapse(800, 300, SidebarVisibility::Visible, true),
        AutoCollapse::Hold
    );
    assert_eq!(
        auto_collapse(800, 300, SidebarVisibility::Visible, false),
        AutoCollapse::Collapse
    );
    assert_eq!(
        auto_collapse(800, 300, SidebarVisibility::HiddenAuto, false),
        AutoCollapse::Recollapse
    );
    assert_eq!(
        auto_collapse(800, 500, SidebarVisibility::HiddenAuto, false),
        AutoCollapse::Restore
    );
    assert_eq!(
        auto_collapse(600, 500, SidebarVisibility::HiddenManual, false),
        AutoCollapse::Hold
    );
}

#[test]
fn backdrop_tap_prioritizes_dropdowns_and_inline_rename() {
    assert_eq!(
        backdrop_tap(BackdropGate::Ready, BackdropTarget::Sidebar),
        BackdropTap::Close
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Ready, BackdropTarget::Rail),
        BackdropTap::Close
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Ready, BackdropTarget::Dropdown),
        BackdropTap::CloseDropdowns
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Ready, BackdropTarget::Submenu),
        BackdropTap::CloseDropdowns
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Suppressed, BackdropTarget::Sidebar),
        BackdropTap::Ignore
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Renaming, BackdropTarget::Sidebar),
        BackdropTap::Ignore
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Desktop, BackdropTarget::Sidebar),
        BackdropTap::Ignore
    );
    assert_eq!(
        backdrop_tap(BackdropGate::Ready, BackdropTarget::None),
        BackdropTap::Ignore
    );
    assert!(backdrop_visible(600, true, false));
    assert!(!backdrop_visible(800, true, false));
}

#[test]
fn sidebar_and_chat_swipes_have_source_thresholds_and_direction() {
    assert!(sidebar_swipe_closes(Side::Left, -61, 10));
    assert!(!sidebar_swipe_closes(Side::Left, -61, 41));
    assert!(!sidebar_swipe_closes(Side::Left, 61, 0));
    assert!(sidebar_swipe_closes(Side::Right, 61, 0));
    assert_eq!(sidebar_swipe_open_side(-45, 10), Some(Side::Right));
    assert_eq!(sidebar_swipe_open_side(45, 10), Some(Side::Left));
    assert_eq!(sidebar_swipe_open_side(45, 50), None);
    assert_eq!(sidebar_swipe_open_side(10, 10), None);
}

#[test]
fn tool_tap_remembers_state_and_only_a_full_close_restores() {
    assert_eq!(
        tool_tap(600, true, true, true),
        ToolTap::CloseAndRemember {
            sidebar: true,
            rail: true
        }
    );
    assert_eq!(tool_tap(800, true, true, true), ToolTap::Ignore);
    assert_eq!(tool_tap(600, false, true, true), ToolTap::Ignore);
    assert_eq!(tool_tap(600, true, false, false), ToolTap::Ignore);
    assert_eq!(
        tool_restore(RememberedPanels::Both, false, false, false),
        ToolRestore::Restore {
            sidebar: true,
            rail: true
        }
    );
    assert_eq!(
        tool_restore(RememberedPanels::Rail, false, false, false),
        ToolRestore::Restore {
            sidebar: false,
            rail: true
        }
    );
    assert_eq!(
        tool_restore(RememberedPanels::Sidebar, false, true, false),
        ToolRestore::DropIntent
    );
    assert_eq!(
        tool_restore(RememberedPanels::Both, true, false, false),
        ToolRestore::DropIntent
    );
    assert_eq!(
        tool_restore(RememberedPanels::Both, false, false, true),
        ToolRestore::DropIntent
    );
    assert_eq!(
        tool_restore(RememberedPanels::None, false, false, false),
        ToolRestore::DropIntent
    );
}

// --- T4319: Escape cascade ------------------------------------------------

#[test]
fn escape_priority_matches_the_python_cascade() {
    assert_eq!(
        escape_cascade(&EscapeInput::default()),
        EscapeAction::Unhandled
    );
    let all = EscapeInput {
        hovered_window: true,
        open_menu: true,
        typing_target: true,
        expanded_doclib_card: true,
        expanded_thinking: true,
        thinking_header: true,
        gallery_editing: true,
        settings_inner_form: true,
        top_modal: true,
        top_modal_close_button: true,
    };
    assert_eq!(escape_cascade(&all), EscapeAction::CloseHoveredWindow);
    let menu_over_typing = EscapeInput {
        hovered_window: false,
        ..all
    };
    assert_eq!(
        escape_cascade(&menu_over_typing),
        EscapeAction::DismissTopMenu
    );
    let typing = EscapeInput {
        hovered_window: false,
        open_menu: false,
        ..all
    };
    assert_eq!(escape_cascade(&typing), EscapeAction::LetInputHandle);
    let base = EscapeInput {
        hovered_window: false,
        open_menu: false,
        typing_target: false,
        ..all
    };
    assert_eq!(escape_cascade(&base), EscapeAction::CollapseDoclibCard);
    assert_eq!(
        escape_cascade(&EscapeInput {
            expanded_doclib_card: false,
            top_modal_close_button: false,
            ..base
        }),
        EscapeAction::CollapseThinking { via_header: true }
    );
    assert_eq!(
        escape_cascade(&EscapeInput {
            expanded_doclib_card: false,
            expanded_thinking: false,
            thinking_header: false,
            ..base
        }),
        EscapeAction::BlockGalleryEditor
    );
    assert_eq!(
        escape_cascade(&EscapeInput {
            expanded_doclib_card: false,
            expanded_thinking: false,
            gallery_editing: false,
            top_modal_close_button: false,
            ..base
        }),
        EscapeAction::CloseSettingsForm
    );
    assert_eq!(
        escape_cascade(&EscapeInput {
            expanded_doclib_card: false,
            expanded_thinking: false,
            gallery_editing: false,
            settings_inner_form: false,
            top_modal_close_button: false,
            ..base
        }),
        EscapeAction::CloseTopModal { via_button: false }
    );
    assert_eq!(
        escape_cascade(&EscapeInput {
            expanded_doclib_card: false,
            expanded_thinking: false,
            gallery_editing: false,
            settings_inner_form: false,
            top_modal: false,
            ..base
        }),
        EscapeAction::Unhandled
    );
}

// --- T4320: menu dismiss registry -----------------------------------------

#[test]
fn menu_dismiss_registry_is_lifo_and_pop_before_callback() {
    let mut registry = MenuDismissRegistry::default();
    let first = registry.register("first");
    let second = registry.register("second");
    assert_eq!(registry.len(), 2);
    assert_eq!(registry.dismiss_top(), Some("second"));
    assert_eq!(registry.dismiss_top(), Some("first"));
    assert_eq!(registry.dismiss_top(), None);
    assert!(registry.is_empty());
    assert!(!registry.unregister(first));
    assert!(!registry.unregister(second));
}

#[test]
fn menu_binding_is_idempotent_and_defers_outside_click() {
    let mut registry = MenuDismissRegistry::default();
    let mut binding = bind_menu_dismiss(&mut registry, "menu");
    assert!(!binding.outside_attached);
    assert!(menu_deferred_attach(&binding));
    binding.outside_attached = true;
    assert!(!menu_deferred_attach(&binding));
    assert!(menu_outside_click(&binding, true));
    assert!(!menu_outside_click(&binding, false));
    assert_eq!(
        menu_binding_close(&mut registry, &mut binding),
        Some("menu")
    );
    assert_eq!(menu_binding_close(&mut registry, &mut binding), None);
    assert!(registry.is_empty());
    assert!(!menu_deferred_attach(&binding));
}

#[test]
fn dismiss_or_remove_uses_the_registered_teardown() {
    let mut registry = MenuDismissRegistry::default();
    let handle = registry.register("popup");
    assert_eq!(
        registry.dismiss_or_remove(Some(handle)),
        MenuRemoval::UseDismiss("popup")
    );
    assert_eq!(registry.dismiss_or_remove(None), MenuRemoval::RemoveNode);
    assert!(registry.unregister(handle));
    assert_eq!(
        registry.dismiss_or_remove(Some(handle)),
        MenuRemoval::RemoveNode
    );
}

// --- T4321: modal lifecycle and z counter ---------------------------------

#[test]
fn modal_lifecycle_minimize_restore_and_dock_persistence() {
    let mut modals = ModalRegistry::default();
    assert!(modals.register("gallery-modal"));
    assert!(!modals.register("gallery-modal"));
    assert_eq!(modals.phase("gallery-modal"), ModalPhase::Open);
    assert!(modals.minimize("gallery-modal", Some(320), Some(Side::Right)));
    assert_eq!(modals.phase("gallery-modal"), ModalPhase::Minimized);
    assert!(modals.restore("gallery-modal"));
    assert!(!modals.restore("gallery-modal"));
    assert!(modals.minimize("gallery-modal", Some(320), Some(Side::Right)));
    assert_eq!(
        modals.close("gallery-modal"),
        Some(DockPersistence::Remember(Side::Right))
    );
    assert_eq!(modals.phase("gallery-modal"), ModalPhase::Unregistered);
    assert_eq!(modals.close("gallery-modal"), None);
    assert_eq!(
        dock_persistence(ModalPhase::Open, Some(Side::Left)),
        DockPersistence::Forget
    );
    assert_eq!(
        dock_persistence(ModalPhase::Minimized, None),
        DockPersistence::Forget
    );
}

#[test]
fn modal_z_counter_is_monotonic_and_events_carry_it() {
    let mut modals = ModalRegistry::default();
    let first = modals.bring_to_front(None, 200);
    assert_eq!(first, 301);
    let kept = modals.bring_to_front(Some(500), 200);
    assert_eq!(kept, 500);
    let above_live = modals.bring_to_front(None, 520);
    assert_eq!(above_live, 521);
    assert_eq!(modals.top_z(), 521);
    assert_eq!(modal_opened_event("gallery-modal", 521).z, 521);
}

// --- T4322: dock keys, auto-wire and swipe allowlist ----------------------

#[test]
fn dock_and_width_keys_have_the_python_spelling() {
    assert_eq!(MOBILE_DOCK_STATE_KEY, "odysseus.mobileDockState.v1");
    assert_eq!(
        remembered_dock_key("theme-modal"),
        "odysseus-modal-remembered-dock-theme-modal"
    );
    assert_eq!(
        edge_dock_width_key(Side::Left, "email-lib-modal"),
        "odysseus-edge-dock-width:left:email-lib-modal"
    );
    assert_eq!(parse_remembered_dock(Some("right")), Some(Side::Right));
    assert_eq!(parse_remembered_dock(Some("middle")), None);
}

#[test]
fn auto_wire_table_has_every_source_entry_including_custom_preset() {
    assert_eq!(AUTO_WIRE.len(), 14);
    let wired: BTreeSet<&str> = AUTO_WIRE.iter().map(|entry| entry.modal_id).collect();
    for id in [
        "cookbook-modal",
        "calendar-modal",
        "gallery-modal",
        "tasks-modal",
        "doclib-modal",
        "memory-modal",
        "notes-panel",
        "email-lib-modal",
        "research-overlay",
        "theme-modal",
        "settings-modal",
        "compare-model-overlay",
        "ge-shortcuts-modal",
        "custom-preset-modal",
    ] {
        assert!(wired.contains(id), "{id}");
    }
    let email = auto_wire("email-lib-modal").expect("email entry");
    assert_eq!(email.rail, None);
    assert_eq!(email.sidebar, None);
    assert_eq!(
        auto_wire("gallery-modal").and_then(|entry| entry.rail),
        Some("rail-gallery")
    );
    assert!(auto_wire("bogus").is_none());
}

#[test]
fn swipe_down_minimize_allowlist_matches_ids_and_prefix() {
    assert!(swipe_down_minimizes("cookbook-modal"));
    assert!(swipe_down_minimizes("calendar-modal"));
    assert!(swipe_down_minimizes("email-lib-modal"));
    assert!(swipe_down_minimizes("email-reader-7"));
    assert!(!swipe_down_minimizes("notes-panel"));
    assert!(!swipe_down_minimizes("email-reader"));
}

#[test]
fn dock_state_read_tolerates_corruption_and_clamps_to_viewport() {
    assert_eq!(
        read_dock_state(Some("not json"), 1000, 800),
        DockState::default()
    );
    let state = read_dock_state(
        Some(
            r#"{"dockPos":{"left":-20,"top":900},"chips":{"a":{"left":-5,"top":4},"b":{"left":5000,"top":400},"c":{"left":"bad","top":1}}}"#,
        ),
        1000,
        800,
    );
    assert_eq!(state.dock_pos.expect("dock pos").left, 8.0);
    assert_eq!(state.dock_pos.expect("dock pos").top, 760.0);
    assert_eq!(state.chips["a"].left, 4.0);
    assert_eq!(state.chips["b"].left, 956.0);
    assert!(!state.chips.contains_key("c"));
    let legacy = read_dock_state(Some(r#"{"dockLeft":"20","dockTop":"30"}"#), 1000, 800);
    assert_eq!(
        legacy.dock_pos.expect("legacy pos"),
        DockPoint {
            left: 20.0,
            top: 30.0
        }
    );
    assert!(dock_state_json(&state).contains("\"chips\""));
    assert_eq!(default_dock_width(1000), 420);
    assert_eq!(default_dock_width(2000), 640);
    assert_eq!(min_dock_width(800), 280);
    assert_eq!(min_dock_width(1000), 320);
    assert_eq!(clamp_right_dock_width(900, 1200, 50, 0), 770);
    assert_eq!(clamp_right_dock_width(500, 1200, 50, 0), 500);
}

// --- T4323: toasts, styled dialogs and Space ------------------------------

#[test]
fn toast_durations_hint_and_swipe_thresholds() {
    assert_eq!(
        toast_decision(&ToastKind::Plain(None), 800).duration_ms,
        1200
    );
    assert_eq!(
        toast_decision(&ToastKind::Plain(Some(300)), 800).duration_ms,
        300
    );
    let opts = ToastKind::Options {
        duration: None,
        action: true,
        hint: true,
        icon: Some(ToastIcon::Check),
    };
    let desktop = toast_decision(&opts, 800);
    assert_eq!(desktop.duration_ms, 5000);
    assert!(desktop.show_hint && desktop.pointer_events_auto);
    assert_eq!(desktop.icon, Some(ToastIcon::Check));
    assert!(!toast_decision(&opts, 768).show_hint);
    let error = toast_decision(&ToastKind::Error, 800);
    assert_eq!(error.duration_ms, 6000);
    assert!(error.error);
    assert_eq!(toast_opacity(0.0), 1.0);
    assert_eq!(toast_opacity(400.0), 0.2);
    assert_eq!(toast_swipe_end(70.0), ToastSwipe::SnapBack);
    assert_eq!(toast_swipe_end(71.0), ToastSwipe::DismissRight);
    assert_eq!(toast_swipe_end(-71.0), ToastSwipe::DismissLeft);
}

#[test]
fn styled_dialog_focus_cycles_wrap_and_escape_cancels() {
    assert_eq!(focus_cycle(Some(0), 2, true), Some(1));
    assert_eq!(focus_cycle(None, 3, true), Some(2));
    assert_eq!(focus_cycle(None, 3, false), Some(0));
    assert_eq!(confirm_focus_order(true).len(), 3);
    assert_eq!(confirm_focus_order(false), &["cancel", "ok"]);
    assert_eq!(
        styled_confirm_key(DialogKey::ArrowLeft, false, Some(0)),
        DialogAction::Focus(Some(1))
    );
    assert_eq!(
        styled_confirm_key(DialogKey::ArrowRight, true, Some(2)),
        DialogAction::Focus(Some(0))
    );
    assert_eq!(
        styled_confirm_key(DialogKey::Escape, false, None),
        DialogAction::Resolve(DialogResult::Cancel)
    );
    assert_eq!(
        styled_prompt_key(DialogKey::Tab { shift: false }, Some(2)),
        DialogAction::Focus(Some(0))
    );
    assert_eq!(
        styled_prompt_key(DialogKey::Enter, None),
        DialogAction::Resolve(DialogResult::Confirm)
    );
    assert_eq!(
        styled_prompt_key(DialogKey::Escape, Some(0)),
        DialogAction::Resolve(DialogResult::Cancel)
    );
    assert_eq!(
        prompt_value(true, "  hi  "),
        DialogResult::Prompt(Some("hi".to_owned()))
    );
    assert_eq!(prompt_value(false, "hi"), DialogResult::Prompt(None));
}

#[test]
fn space_activation_uses_hover_priority_and_blocked_selector_guard() {
    assert_eq!(SPACE_CARD_SELECTORS.len(), 10);
    assert_eq!(SPACE_BLOCKED_SELECTORS.len(), 10);
    assert_eq!(
        space_action(SpaceTarget::Card { task_card: true }, false),
        SpaceAction::ActivateCard {
            via_title_row: true
        }
    );
    assert_eq!(
        space_action(SpaceTarget::Card { task_card: false }, true),
        SpaceAction::Ignore
    );
    assert_eq!(
        space_action(SpaceTarget::DockChip, false),
        SpaceAction::RestoreChip
    );
    assert_eq!(
        space_action(SpaceTarget::Window, false),
        SpaceAction::MinimizeWindow
    );
    assert_eq!(space_action(SpaceTarget::None, false), SpaceAction::Ignore);
}

// --- T4324: sheet swipe, keyboard scroll, backdrop and z promotion --------

#[test]
fn sheet_swipe_thresholds_velocity_and_rubber_are_exact() {
    assert!(!sheet_dismisses(50, 0.0));
    assert!(sheet_dismisses(51, 0.0));
    assert!(sheet_dismisses(25, 0.31));
    assert!(!sheet_dismisses(25, 0.3));
    assert!(sheet_dismisses(21, 0.31));
    assert!(!sheet_dismisses(20, 0.31));
    assert_eq!(smoothed_velocity(0.0, 10, 10.0), 0.4);
    assert_eq!(sheet_transform(10), 10.0);
    assert_eq!(sheet_transform(-10), -3.5);
    assert!(sheet_cancel(41, 5, false, false, 0));
    assert!(sheet_cancel(10, 10, true, false, 0));
    assert!(sheet_cancel(0, -10, false, true, 0));
    assert!(sheet_cancel(0, 10, false, false, 5));
    assert!(!sheet_cancel(10, 10, false, false, 0));
    assert_eq!(sheet_exit_ms(100, 1.0), 120);
    assert_eq!(sheet_exit_ms(1000, 0.8), 300);
}

#[test]
fn keyboard_input_and_visible_scroll_rules() {
    assert!(!keyboard_input("INPUT", "checkbox"));
    assert!(!keyboard_input("INPUT", "BUTTON"));
    assert!(keyboard_input("INPUT", ""));
    assert!(keyboard_input("TEXTAREA", ""));
    assert!(keyboard_input("DIV", ""));
    assert!(!keyboard_input("BUTTON", ""));
    assert!(!keyboard_scroll_needed(30.0, 600.0, 800.0));
    assert!(keyboard_scroll_needed(10.0, 600.0, 800.0));
    assert!(backdrop_closes(false, true, false));
    assert!(!backdrop_closes(true, true, false));
    assert!(!backdrop_closes(false, false, false));
    assert!(!backdrop_closes(false, true, true));
}

#[test]
fn modal_z_promotion_has_a_reentry_guard() {
    assert_eq!(promotion_z(Some(1000), 1000, 900), None);
    assert_eq!(promotion_z(Some(250), 1000, 900), Some(1001));
    assert_eq!(promotion_z(Some(1200), 1000, 900), None);
}

// --- T4325: tile zones, portal z and split geometry -----------------------

#[test]
fn snap_zones_are_detected_in_priority_order() {
    let safe = SafeRect {
        left: 50,
        top: 4,
        right: 1196,
        bottom: 796,
    };
    assert_eq!(
        snap_zone_at(600, 0, safe, 1200, 800).map(|target| (target.zone, target.rect)),
        Some((
            SnapZone::Fullscreen,
            ZoneRect {
                left: 0,
                top: 0,
                width: 1200,
                height: 800
            }
        ))
    );
    assert_eq!(
        snap_zone_at(16, 6, safe, 1200, 800).map(|target| target.zone),
        Some(SnapZone::Maximize)
    );
    assert_eq!(
        snap_zone_at(16, 20, safe, 1200, 800).map(|target| target.zone),
        Some(SnapZone::TopHalf)
    );
    assert_eq!(
        snap_zone_at(10, 400, safe, 1200, 800).map(|target| target.zone),
        Some(SnapZone::LeftHalf)
    );
    assert_eq!(
        snap_zone_at(1190, 400, safe, 1200, 800).map(|target| target.zone),
        Some(SnapZone::RightHalf)
    );
    assert_eq!(
        snap_zone_at(600, 795, safe, 1200, 800).map(|target| target.zone),
        Some(SnapZone::BottomHalf)
    );
    assert_eq!(snap_zone_at(600, 400, safe, 1200, 800), None);
    assert_eq!(SnapZone::RightHalf.as_str(), "right-half");
}

#[test]
fn per_modal_snap_restrictions_and_portal_z_floor() {
    assert!(!zone_allowed_for("settings-modal", SnapZone::Maximize));
    assert!(zone_allowed_for("settings-modal", SnapZone::RightHalf));
    assert!(zone_allowed_for("cookbook-modal", SnapZone::Fullscreen));
    assert!(!zone_allowed_for("cookbook-modal", SnapZone::LeftHalf));
    assert!(zone_allowed_for("notes-panel", SnapZone::BottomHalf));
    assert_eq!(top_portal_z(10029), 10031);
    assert_eq!(top_portal_z(20000), 20001);
    assert_eq!(next_tool_window_z(None, 200, 300), 301);
    assert_eq!(next_tool_window_z(Some(500), 200, 300), 500);
}

#[test]
fn edge_dock_widths_and_email_split_keep_both_panes_usable() {
    assert_eq!(clamp_dock_width(100), 420);
    assert_eq!(clamp_dock_width(1000), 640);
    let wide = email_doc_split(400, 50, 1200);
    assert_eq!(wide.email_width, 400);
    assert_eq!(wide.right_x, 450);
    assert!(!wide.compact);
    assert_eq!(email_doc_split(100, 50, 1200).email_width, 340);
    assert_eq!(email_doc_split(1200, 50, 1200).email_width, 790);
    let compact = email_doc_split(500, 50, 750);
    assert!(compact.compact);
    assert_eq!(compact.email_width, 440);
}

// --- T4327: inline head interactions -------------------------------------

#[test]
fn welcome_tips_are_distinct_for_desktop_and_phone() {
    assert_eq!(welcome_tip(false, 0), WELCOME_TIPS_DESKTOP[0]);
    assert_eq!(welcome_tip(true, 0), WELCOME_TIPS_PHONE[0]);
    assert_ne!(WELCOME_TIPS_DESKTOP[0], WELCOME_TIPS_PHONE[0]);
    assert_eq!(welcome_tip(false, 5), WELCOME_TIPS_DESKTOP[0]);
    assert_eq!(WELCOME_TIPS_DESKTOP.len(), 5);
    assert_eq!(WELCOME_TIPS_PHONE.len(), 5);
}

#[test]
fn default_chat_cache_wins_and_a_valid_fetch_is_cached() {
    assert!(parse_default_chat(Some(r#"{"model":"m"}"#)).is_none());
    let fetched = r#"{"endpoint_url":"https://x","model":"provider/gpt-4o"}"#;
    let decision = default_chat_decision(Some("bad json"), Some(fetched)).expect("fetched chat");
    assert_eq!(decision.chat.endpoint_url, "https://x");
    assert!(decision.cache_write.is_some());
    assert_eq!(default_chat_label(&decision.chat.model), "gpt-4o");
    let cached = default_chat_decision(Some(fetched), None).expect("cached chat");
    assert_eq!(cached.cache_write, None);
    assert!(default_chat_decision(None, None).is_none());
}

#[test]
fn scroll_button_and_raf_step_match_the_inline_script() {
    assert!(scroll_button_visible(1000, 0, 600));
    assert!(!scroll_button_visible(1000, 500, 600));
    assert!(!scroll_button_visible(605, 0, 600));
    assert_eq!(scroll_step(0, 100), Some(20));
    assert_eq!(scroll_step(96, 100), None);
    assert_eq!(SCROLL_TIMEOUT_MS, 1500);
}

// --- T4328: user switch wipe ----------------------------------------------

#[test]
fn a_user_switch_wipes_all_previous_state_except_the_keep_list() {
    assert_eq!(
        user_switch(None, "bob"),
        UserSwitch::Record("bob".to_owned())
    );
    assert_eq!(
        user_switch(Some("bob"), "bob"),
        UserSwitch::Unchanged("bob".to_owned())
    );
    assert_eq!(
        user_switch(Some("alice"), "bob"),
        UserSwitch::Wipe {
            live_user: "bob".to_owned(),
            clear_session_storage: true
        }
    );
    assert_eq!(user_switch(Some("alice"), ""), UserSwitch::NoLiveUser);
    let keys = vec![
        "odysseus-auth-user".to_owned(),
        "odysseus-last-user".to_owned(),
        "currentSessionId".to_owned(),
        "odysseus-toggles".to_owned(),
    ];
    assert_eq!(
        keys_to_wipe(&keys),
        vec!["currentSessionId".to_owned(), "odysseus-toggles".to_owned()]
    );
    assert_eq!(AUTH_USER_KEY, "odysseus-auth-user");
}

#[test]
fn composer_restore_and_entity_hashes_follow_init_js() {
    assert!(is_entity_hash("#note-1"));
    assert!(is_entity_hash("#email-abc"));
    assert!(is_entity_hash("#open=notes&note=42"));
    assert!(!is_entity_hash("#session-abc"));
    assert!(!is_entity_hash(""));
    assert!(composer_restore("", false, false));
    assert!(!composer_restore("#session-abc", false, false));
    assert!(!composer_restore("", true, false));
    assert!(!composer_restore("", false, true));
    assert!(composer_restore("#note-1", false, false));
}

#[test]
fn privilege_hiding_only_hides_explicit_false() {
    let privs = Privileges {
        can_use_documents: Some(false),
        can_use_research: Some(false),
        can_manage_memory: Some(false),
        can_use_agent: Some(false),
    };
    assert_eq!(
        privilege_action(privs, "#tool-doc-btn"),
        PrivilegeAction::Hide
    );
    assert_eq!(
        privilege_action(privs, "#overflow-doc-btn"),
        PrivilegeAction::Hide
    );
    assert_eq!(
        privilege_action(privs, "#tool-research-btn"),
        PrivilegeAction::Hide
    );
    assert_eq!(
        privilege_action(privs, "#tool-memory-btn"),
        PrivilegeAction::Hide
    );
    assert_eq!(
        privilege_action(privs, "#mode-agent-btn"),
        PrivilegeAction::ForceChatMode
    );
    assert_eq!(
        privilege_action(Privileges::default(), "#tool-doc-btn"),
        PrivilegeAction::Show
    );
    assert_eq!(
        privilege_action(privs, "#tool-gallery-btn"),
        PrivilegeAction::Show
    );
}

// --- T4330: heartbeat ------------------------------------------------------

#[test]
fn heartbeat_gap_and_forced_triggers() {
    assert_eq!(HEARTBEAT_MIN_GAP_MS, 12000);
    assert_eq!(HEARTBEAT_INTERVAL_MS, 15000);
    assert!(heartbeat_forced(HeartbeatTrigger::Initial));
    assert!(heartbeat_forced(HeartbeatTrigger::Focus));
    assert!(heartbeat_forced(HeartbeatTrigger::Visible));
    assert!(!heartbeat_forced(HeartbeatTrigger::Activity));
    assert!(!heartbeat_forced(HeartbeatTrigger::Interval));
    assert!(!heartbeat_send(HeartbeatTrigger::Activity, true, 11999, 0));
    assert!(heartbeat_send(HeartbeatTrigger::Activity, true, 12000, 0));
    assert!(heartbeat_send(HeartbeatTrigger::Focus, true, 1, 0));
    assert!(!heartbeat_send(HeartbeatTrigger::Focus, false, 1, 0));
    assert!(!heartbeat_send(HeartbeatTrigger::Interval, false, 20000, 0));
    assert_eq!(HEARTBEAT_PATH, "/api/activity/heartbeat");
}

#[test]
fn beacon_is_attempted_before_keepalive_fetch() {
    assert_eq!(heartbeat_transport(true, true), HeartbeatTransport::Beacon);
    assert_eq!(
        heartbeat_transport(true, false),
        HeartbeatTransport::KeepaliveFetch
    );
    assert_eq!(
        heartbeat_transport(false, false),
        HeartbeatTransport::KeepaliveFetch
    );
}

// --- T4331: route head -----------------------------------------------------

#[test]
fn favicon_encoding_is_deterministic_and_accent_is_applied() {
    assert_eq!(encode_uri_component("a b&c"), "a%20b%26c");
    assert_eq!(encode_uri_component("A-Z_0.1!~*'()"), "A-Z_0.1!~*'()");
    let uri = favicon_data_uri("<svg/>");
    assert_eq!(uri, "data:image/svg+xml,%3Csvg%2F%3E");
    let head = route_head("/notes", Some("#ff0000"));
    assert_eq!(head.title, "Notes — Odysseus");
    assert!(head.favicon.contains("ff0000"));
    let manifest = head.manifest_json.expect("route manifest");
    assert!(manifest.contains("\"short_name\":\"Notes\""));
    assert!(manifest.contains("\"start_url\":\"/notes\""));
    assert!(manifest.contains("\"theme_color\":\"#ff0000\""));
    assert!(manifest.contains("192x192") && manifest.contains("512x512"));
}

#[test]
fn root_keeps_the_boat_icon_and_has_no_route_manifest() {
    let head = route_head("/", None);
    assert_eq!(head.title, "Odysseus");
    assert!(head.favicon.contains("M16%204L16%2022L6%2022Z"));
    assert!(head.favicon.contains("e06c75"));
    assert_eq!(head.manifest_json, None);
    assert!(route_head("/backgrounds", None).manifest_json.is_none());
}

// --- T4332: typed persistence keys ----------------------------------------

#[test]
fn the_missing_key_table_covers_all_twelve_a_audit_lines() {
    assert_eq!(MISSING_UI_STORAGE_KEYS.len(), 13);
    let names: BTreeSet<&str> = MISSING_UI_STORAGE_KEYS
        .iter()
        .map(|key| key.name())
        .collect();
    for key in [
        "sidebar-side",
        "odysseus-auth-user",
        "odysseus-last-user",
        "odysseus-default-chat-cache",
        "odysseus-custom-themes",
        "odysseus.mobileDockState.v1",
        "odysseus-modal-remembered-dock-<id>",
        "odysseus-edge-dock-width:<side>:<id>",
        "odysseus-email-doc-split-width",
        "odysseus-settings-sidebar-width",
        "odysseus-settings-sidebar-collapsed",
        "ody-prefetch-sessions",
        "ody-prefetch-features",
    ] {
        assert!(names.contains(key), "{key}");
    }
    assert_eq!(UiStorageKey::PrefetchSessions.area(), StorageArea::Session);
    assert_eq!(UiStorageKey::SidebarSide.area(), StorageArea::Local);
    assert_eq!(UiStorageKey::EdgeDockWidth.parameter_count(), 2);
    assert_eq!(
        concrete_storage_key(UiStorageKey::RememberedDock, &["x"]),
        Some("odysseus-modal-remembered-dock-x".to_owned())
    );
    assert_eq!(
        concrete_storage_key(UiStorageKey::EdgeDockWidth, &["right", "y"]),
        Some("odysseus-edge-dock-width:right:y".to_owned())
    );
    assert_eq!(
        concrete_storage_key(UiStorageKey::EdgeDockWidth, &["right"]),
        None
    );
    assert_eq!(
        concrete_storage_key(UiStorageKey::SidebarSide, &[]),
        Some("sidebar-side".to_owned())
    );
}

#[test]
fn storage_accessors_tolerate_every_failure_mode() {
    assert_eq!(
        read_text(
            Err(StorageFailure::Unavailable),
            Some("fallback".to_owned())
        ),
        Some("fallback".to_owned())
    );
    assert_eq!(
        read_text(Ok(None), Some("x".to_owned())),
        Some("x".to_owned())
    );
    assert_eq!(
        read_text(Ok(Some("live".to_owned())), None),
        Some("live".to_owned())
    );
    assert_eq!(read_json::<i32>(Ok(Some("5".to_owned())), 0), 5);
    assert_eq!(read_json::<i32>(Ok(Some("bad".to_owned())), 7), 7);
    assert_eq!(read_json::<i32>(Err(StorageFailure::Parse), 9), 9);
    assert!(!write_outcome(Err(StorageFailure::Unavailable)));
    assert!(write_outcome(Ok(())));
}

// --- T4333: appConfig slots ------------------------------------------------

#[test]
fn config_promise_slots_memoise_and_clear_on_rejection() {
    let mut cache = ConfigCache::default();
    let cold = cache.get(ConfigKey::Settings, None);
    assert!(
        matches!(cold, ConfigDecision::Start { .. }),
        "cold settings read must fetch"
    );
    let ConfigDecision::Start {
        key,
        generation,
        prefetched,
    } = cold
    else {
        return;
    };
    assert_eq!(key, ConfigKey::Settings);
    assert_eq!(key.url(), "/api/auth/settings");
    assert_eq!(prefetched, None);
    assert!(cache.settle(key, generation, Ok("{}".to_owned())));
    assert_eq!(
        cache.get(ConfigKey::Settings, None),
        ConfigDecision::UseCached("{}".to_owned())
    );
    assert!(!cache.settle(key, generation, Err(())));
    cache.invalidate_settings();
    let refetched = cache.get(ConfigKey::Settings, None);
    assert!(
        matches!(refetched, ConfigDecision::Start { .. }),
        "invalidated settings must refetch"
    );
    let ConfigDecision::Start {
        generation: next, ..
    } = refetched
    else {
        return;
    };
    assert_ne!(next, generation);
    assert!(!cache.settle(key, generation, Err(())));
    assert!(cache.settle(key, next, Err(())));
    assert!(matches!(
        cache.get(ConfigKey::Settings, None),
        ConfigDecision::Start { .. }
    ));
}

#[test]
fn prefetch_is_consumed_once_and_tools_write_invalidates_settings() {
    let mut cache = ConfigCache::default();
    let handed_off = cache.get(ConfigKey::Settings, Some(r#"{"a":1}"#));
    assert!(
        matches!(handed_off, ConfigDecision::Start { .. }),
        "prefetched settings must start a slot"
    );
    let ConfigDecision::Start {
        prefetched,
        generation,
        ..
    } = handed_off
    else {
        return;
    };
    assert_eq!(prefetched.as_deref(), Some(r#"{"a":1}"#));
    assert!(cache.settle(ConfigKey::Settings, generation, Ok(r#"{"a":1}"#.to_owned())));
    cache.invalidate_tools();
    assert!(matches!(
        cache.get(ConfigKey::Tools, None),
        ConfigDecision::Start { .. }
    ));
    assert!(matches!(
        cache.get(ConfigKey::Settings, None),
        ConfigDecision::Start { .. }
    ));
    assert_eq!(ConfigKey::Tools.url(), "/api/tools");
}

// --- T4335: panel loader ---------------------------------------------------

#[test]
fn lazy_panel_imports_are_memoised_but_failures_are_not() {
    assert_eq!(panel_names(), ["editor"]);
    let mut loader = PanelLoader::default();
    let first = loader.load("editor");
    assert!(
        matches!(first, PanelLoad::Start { .. }),
        "first load must start"
    );
    let PanelLoad::Start { name, generation } = first else {
        return;
    };
    assert_eq!(name, "editor");
    assert_eq!(loader.load("editor"), PanelLoad::Cached);
    assert!(loader.settle("editor", generation, true));
    assert_eq!(loader.load("editor"), PanelLoad::Cached);
    assert_eq!(loader.load("bogus"), PanelLoad::Unknown);
    let mut loader = PanelLoader::default();
    let retry = loader.load("editor");
    assert!(
        matches!(retry, PanelLoad::Start { .. }),
        "first load must start"
    );
    let PanelLoad::Start { generation, .. } = retry else {
        return;
    };
    assert!(loader.settle("editor", generation, false));
    assert_eq!(
        loader.load("editor"),
        PanelLoad::Start {
            name: "editor",
            generation: 2
        }
    );
    assert!(!loader.settle("editor", generation, true));
}

// --- T4336: 401 interceptor ------------------------------------------------

#[test]
fn fetch_paths_are_extracted_from_relative_and_absolute_urls() {
    assert_eq!(fetch_path("/api/chat?x=1#f"), "/api/chat");
    assert_eq!(
        fetch_path("https://host.test/api/auth/login"),
        "/api/auth/login"
    );
    assert_eq!(fetch_path("/api/shell/stream/"), "/api/shell/stream");
    assert!(is_shell_stream_url("/api/shell/stream?token=x"));
    assert!(!is_shell_stream_url("/api/shell/streaming"));
    assert!(is_auth_api_url("/api/auth/status"));
    assert!(!is_auth_api_url("/api/authory"));
}

#[test]
fn a_401_redirects_except_for_auth_and_stream_paths() {
    assert_eq!(
        fetch_401_decision(401, "/api/chat"),
        FetchDecision::RedirectToLogin
    );
    assert_eq!(
        fetch_401_decision(401, "/api/auth/login"),
        FetchDecision::Pass
    );
    assert_eq!(
        fetch_401_decision(401, "/api/shell/stream"),
        FetchDecision::Pass
    );
    assert_eq!(fetch_401_decision(200, "/api/chat"), FetchDecision::Pass);
    assert_eq!(LOGIN_PATH, "/login");
}
