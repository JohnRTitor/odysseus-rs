//! Behavioural tests for the pure auth/session decisions in
//! `odysseus_services::auth_ops`.
//!
//! Every rule here is load-bearing: a doubled slash must not change which auth
//! policy applies, a world-readable `.key` must be healed before it is read,
//! and a route gate must answer 404 for a foreign row while keeping a
//! destructive cleanup sweep behind an allow. A stubbed planner fails at least
//! one test in each group.

use odysseus_services::auth_ops::{
    ApiKeyEntryKind, ApiKeysJsonState, FileModeDecision, KeyAction, KeyFileState, KeyLoadPlan,
    KeySource, PrivilegeLookup, RawKeysDecision, RootPrefix, RouteBypass, RouteCaller,
    RouteDecision, RouteGate, SECURE_FILE_MODE, file_mode_decision, path_is_route_or_child,
    plan_key_load, plan_raw_key_load, plan_save_api_key, route_gate_decision,
};

const STRICT: RouteBypass = RouteBypass::Strict;

#[test]
fn application_paths_match_starlette_semantics() {
    for (root, path, expected) in [
        ("", "/api/models", "/api/models"),
        ("/odysseus", "/odysseus/api/models", "/api/models"),
        ("/odysseus/", "/odysseus//api/models", "/api/models"),
        ("/", "//api/models", "/api/models"),
        ("/odysseus", "/odyssey/api/models", "/odyssey/api/models"),
        ("/app", "/application/api/models", "/application/api/models"),
        ("/odysseus", "/odysseus", ""),
    ] {
        let prefix = RootPrefix::parse(root).expect("valid prefix");
        assert_eq!(
            prefix.application_path(path),
            expected,
            "root={root:?}, path={path:?}"
        );
    }
}

#[test]
fn redirect_targets_include_the_root_prefix() {
    for (root, expected) in [
        ("", "/login"),
        ("/odysseus", "/odysseus/login"),
        ("/odysseus/", "/odysseus/login"),
        ("/", "/login"),
    ] {
        let prefix = RootPrefix::parse(root).expect("valid prefix");
        assert_eq!(prefix.redirect_path("/login").expect("redirect"), expected);
    }
    let prefix = RootPrefix::parse("/odysseus").expect("prefix");
    assert_eq!(prefix.raw(), "/odysseus");
    assert!(!prefix.is_empty());
    assert!(RootPrefix::none().is_empty());
}

#[test]
fn ambiguous_root_prefixes_are_refused() {
    for bad in [
        "odysseus",
        "//odysseus",
        "/odysseus//nested",
        "/odysseus/./x",
        "/..",
        "/odysseus/../etc",
        "/odysseus?x=1",
        "/odysseus#frag",
        "/odysseus%2fadmin",
        "/odysseus admin",
        "/odysseus\nadmin",
        "/odysseus\\admin",
        &"x".repeat(513),
    ] {
        assert!(
            RootPrefix::parse(bad).is_err(),
            "ambiguous prefix {bad:?} must be refused"
        );
    }
    let prefix = RootPrefix::parse("/odysseus").expect("prefix");
    assert!(prefix.redirect_path("login").is_err());
    assert!(prefix.redirect_path("/login?next=/admin").is_err());
}

#[test]
fn route_prefix_matching_is_component_aware() {
    assert!(path_is_route_or_child("/assets", "/assets"));
    assert!(path_is_route_or_child("/assets/app.js", "/assets"));
    assert!(!path_is_route_or_child("/assets-v2/app.js", "/assets"));
    assert!(!path_is_route_or_child("/asset", "/assets"));
}

#[test]
fn group_and_world_readable_key_files_are_always_healed() {
    for mode in [0o644, 0o640, 0o604, 0o660, 0o666, 0o777, 0o100_644] {
        assert_eq!(
            file_mode_decision(mode, true),
            FileModeDecision::HealTo0600,
            "mode {mode:o} is wider than owner-only"
        );
        let KeyLoadPlan { actions, source } = plan_key_load(KeyFileState::Present { mode }, true);
        assert_eq!(
            actions[0],
            KeyAction::RestrictKeyFile {
                mode: SECURE_FILE_MODE
            }
        );
        assert_eq!(actions[1], KeyAction::ReadKeyFile);
        assert_eq!(source, KeySource::FromDisk);
    }
    for mode in [0o600, 0o400] {
        assert_eq!(
            file_mode_decision(mode, true),
            FileModeDecision::AlreadyRestricted
        );
    }
    assert_eq!(
        file_mode_decision(0o644, false),
        FileModeDecision::NoOpOnWindows
    );
}

#[test]
fn existing_keys_are_healed_then_read_without_rotation() {
    let plan = plan_key_load(KeyFileState::Present { mode: 0o644 }, true);
    assert_eq!(
        plan.actions.as_ref(),
        [
            KeyAction::RestrictKeyFile { mode: 0o600 },
            KeyAction::ReadKeyFile
        ]
    );
    assert_eq!(plan.source, KeySource::FromDisk);

    let secure = plan_key_load(KeyFileState::Present { mode: 0o600 }, true);
    assert_eq!(secure.actions.as_ref(), [KeyAction::ReadKeyFile]);

    let windows = plan_key_load(KeyFileState::Present { mode: 0o644 }, false);
    assert_eq!(windows.actions.as_ref(), [KeyAction::ReadKeyFile]);
}

#[test]
fn a_missing_key_is_generated_written_then_restricted() {
    let plan = plan_key_load(KeyFileState::Absent, true);
    assert_eq!(
        plan.actions.as_ref(),
        [
            KeyAction::GenerateFernetKey,
            KeyAction::WriteKeyFile,
            KeyAction::RestrictKeyFile {
                mode: SECURE_FILE_MODE
            },
        ]
    );
    assert_eq!(plan.source, KeySource::Generated);

    let windows = plan_key_load(KeyFileState::Absent, false);
    assert_eq!(
        windows.actions.as_ref(),
        [KeyAction::GenerateFernetKey, KeyAction::WriteKeyFile]
    );
}

#[test]
fn corrupt_and_wrong_shaped_key_files_decide_an_empty_map() {
    for state in [
        ApiKeysJsonState::Missing,
        ApiKeysJsonState::Unreadable,
        ApiKeysJsonState::MalformedJson,
        ApiKeysJsonState::WrongShape,
    ] {
        let plan = plan_raw_key_load(&state);
        assert_eq!(plan.decision, RawKeysDecision::UseEmptyMap);
        assert!(plan.kept_providers.is_empty());
        assert!(plan.skipped_providers.is_empty());
    }
}

#[test]
fn raw_key_loading_keeps_ciphertext_and_skips_wrong_types() {
    let state = ApiKeysJsonState::Valid {
        entries: vec![
            (
                "openai".to_owned(),
                ApiKeyEntryKind::EncryptedString("gAAA".to_owned()),
            ),
            ("bad".to_owned(), ApiKeyEntryKind::NonString),
            (
                "anthropic".to_owned(),
                ApiKeyEntryKind::EncryptedString("gBBB".to_owned()),
            ),
        ],
    };
    let plan = plan_raw_key_load(&state);
    assert_eq!(plan.decision, RawKeysDecision::LoadRawWithoutDecrypting);
    assert_eq!(plan.kept_providers.as_ref(), ["openai", "anthropic"]);
    assert_eq!(plan.skipped_providers.as_ref(), ["bad"]);
}

#[test]
fn saving_preserves_other_providers_ciphertext_and_is_atomic() {
    let state = ApiKeysJsonState::Valid {
        entries: vec![
            (
                "openai".to_owned(),
                ApiKeyEntryKind::EncryptedString("gAAA".to_owned()),
            ),
            ("bad".to_owned(), ApiKeyEntryKind::NonString),
            (
                "anthropic".to_owned(),
                ApiKeyEntryKind::EncryptedString("gBBB".to_owned()),
            ),
        ],
    };
    let plan = plan_save_api_key(&state, "openai");
    assert_eq!(plan.retained_ciphertext_providers.as_ref(), ["anthropic"]);
    assert!(plan.atomic_replace);
    assert!(plan.encrypt_before_write);

    let empty = plan_save_api_key(&ApiKeysJsonState::Missing, "openai");
    assert!(empty.retained_ciphertext_providers.is_empty());
    assert!(empty.atomic_replace);
}

#[test]
fn a_missing_privilege_key_permits_but_a_failed_lookup_denies() {
    let caller = RouteCaller {
        current_user: Some("alice"),
        is_api_token: false,
        is_delegated: false,
    };
    let gate = RouteGate::RequirePrivilege("can_use_agent");
    assert_eq!(
        route_gate_decision(gate, &caller, STRICT, None, PrivilegeLookup::Absent),
        RouteDecision::Allow {
            user: "alice".to_owned(),
            cleanup_sweep: false
        }
    );
    assert_eq!(
        route_gate_decision(gate, &caller, STRICT, None, PrivilegeLookup::Granted),
        RouteDecision::Allow {
            user: "alice".to_owned(),
            cleanup_sweep: false
        }
    );
    for lookup in [PrivilegeLookup::Denied, PrivilegeLookup::FailedLookup] {
        assert_eq!(
            route_gate_decision(gate, &caller, STRICT, None, lookup),
            RouteDecision::Forbidden,
            "a denied or unreadable privilege must fail closed"
        );
    }
}

#[test]
fn delegated_credentials_are_refused_before_ownership_is_consulted() {
    // The token's owner owns the row and is an admin; neither fact may help it
    // through an interactive route gate (AGENTS.md §7).
    let caller = RouteCaller {
        current_user: Some("api"),
        is_api_token: true,
        is_delegated: true,
    };
    assert_eq!(
        route_gate_decision(
            RouteGate::RequirePrivilege("can_use_agent"),
            &caller,
            STRICT,
            None,
            PrivilegeLookup::Absent
        ),
        RouteDecision::Forbidden
    );
    assert_eq!(
        route_gate_decision(
            RouteGate::RequireOwner,
            &caller,
            STRICT,
            Some("alice"),
            PrivilegeLookup::Absent
        ),
        RouteDecision::Forbidden
    );
}

#[test]
fn a_foreign_or_ownerless_row_answers_404_not_403() {
    let caller = RouteCaller {
        current_user: Some("alice"),
        is_api_token: false,
        is_delegated: false,
    };
    assert_eq!(
        route_gate_decision(
            RouteGate::RequireOwner,
            &caller,
            STRICT,
            Some("alice"),
            PrivilegeLookup::Absent
        ),
        RouteDecision::Allow {
            user: "alice".to_owned(),
            cleanup_sweep: false
        }
    );
    for row in [Some("bob"), Some(""), None] {
        assert_eq!(
            route_gate_decision(
                RouteGate::RequireOwner,
                &caller,
                STRICT,
                row,
                PrivilegeLookup::Absent
            ),
            RouteDecision::NotFound,
            "row owner {row:?} is not alice's"
        );
    }
}

#[test]
fn single_user_mode_matches_any_row_but_remote_anonymous_still_denies() {
    let anonymous = RouteCaller {
        current_user: None,
        is_api_token: false,
        is_delegated: false,
    };
    let disabled = RouteBypass::AuthDisabled;
    assert_eq!(
        route_gate_decision(
            RouteGate::RequireOwner,
            &anonymous,
            disabled,
            Some("bob"),
            PrivilegeLookup::Absent
        ),
        RouteDecision::Allow {
            user: String::new(),
            cleanup_sweep: false
        }
    );
    for bypass in [
        RouteBypass::LocalhostBypass,
        RouteBypass::UnconfiguredLoopback,
    ] {
        assert!(matches!(
            route_gate_decision(
                RouteGate::RequireOwner,
                &anonymous,
                bypass,
                None,
                PrivilegeLookup::Absent
            ),
            RouteDecision::Allow { user, .. } if user.is_empty()
        ));
    }
    for bypass in [STRICT, RouteBypass::UnconfiguredRemote] {
        assert_eq!(
            route_gate_decision(
                RouteGate::RequireOwner,
                &anonymous,
                bypass,
                None,
                PrivilegeLookup::Absent
            ),
            RouteDecision::Unauthenticated
        );
    }
}

#[test]
fn session_cleanup_only_runs_after_an_allowed_gate() {
    let alice = RouteCaller {
        current_user: Some("alice"),
        is_api_token: false,
        is_delegated: false,
    };
    let token = RouteCaller {
        current_user: Some("api"),
        is_api_token: true,
        is_delegated: true,
    };
    assert_eq!(
        route_gate_decision(
            RouteGate::RequireOwnerWithCleanup,
            &alice,
            STRICT,
            Some("alice"),
            PrivilegeLookup::Absent
        ),
        RouteDecision::Allow {
            user: "alice".to_owned(),
            cleanup_sweep: true
        }
    );
    assert_eq!(
        route_gate_decision(
            RouteGate::RequirePrivilegeWithCleanup("can_use_agent"),
            &alice,
            STRICT,
            None,
            PrivilegeLookup::FailedLookup
        ),
        RouteDecision::Forbidden
    );
    for (caller, row) in [(&alice, Some("bob")), (&token, Some("api"))] {
        let decision = route_gate_decision(
            RouteGate::RequireOwnerWithCleanup,
            caller,
            STRICT,
            row,
            PrivilegeLookup::Absent,
        );
        assert!(
            !matches!(decision, RouteDecision::Allow { .. }),
            "{decision:?}"
        );
    }
}
