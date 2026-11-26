//! Tests for the pure CLI command and route-contract decisions (T4448,
//! T4412–T4415).
//!
//! Sources are included by path so this target compiles before the binary's
//! module tree wires them up. The settings registry and the skill importer
//! are included from the services crate to check that route contracts reuse
//! the existing metadata rather than inventing a second set. Nothing here
//! opens the store, mounts a route, reads a file or spawns a process.

#![allow(
    unreachable_pub,
    reason = "library modules included by path in a test binary"
)]

#[path = "../src/commands.rs"]
pub mod commands;
#[path = "../../../crates/services/src/settings_policy.rs"]
pub mod settings_policy;
#[path = "../../../crates/services/src/skill_policy.rs"]
pub mod skill_policy;
#[path = "../../../crates/services/src/skills.rs"]
pub mod skills;

use {
    commands::{
        ADMIN_ROUTE_CONTRACTS, COLOUR_ROUTE_CONTRACTS, COMMAND_DECISIONS, ContractPanel,
        MISC_ROUTE_CONTRACTS, PYTHON_SHIMS, REAL_HANDLERS, RouteBacking, RouteGate,
        SETTINGS_ROUTE_CONTRACTS, SKILL_ROUTE_CONTRACTS, WIPE_KINDS, WipeArmed, WipeDecision,
        WipeKind, WipeRefusal, WipeTarget, command_decision,
    },
    settings_policy::{PanelAudience, panel},
};

#[test]
fn four_commands_are_real_and_every_other_entry_is_honestly_disabled() {
    assert_eq!(COMMAND_DECISIONS.len(), 23);
    let real: Vec<_> = COMMAND_DECISIONS
        .iter()
        .filter(|entry| entry.is_real())
        .collect();
    assert_eq!(real.len(), 4);
    for entry in &real {
        let handler = entry.handler.expect("a real command names its handler");
        let variant = handler.rsplit("::").next().unwrap_or(handler);
        assert_eq!(variant.to_ascii_lowercase(), entry.name, "{handler}");
        assert!(REAL_HANDLERS.contains(&entry.name), "{}", entry.name);
    }
    let disabled: Vec<_> = COMMAND_DECISIONS
        .iter()
        .filter(|entry| entry.is_disabled())
        .collect();
    assert_eq!(disabled.len(), 19);
    for entry in &disabled {
        assert_eq!(
            entry.handler, None,
            "{} must not claim a handler",
            entry.name
        );
        assert!(
            entry.reason.len() > 60,
            "{} has a placeholder reason",
            entry.name
        );
        assert!(
            !entry.reason.contains("TODO") && !entry.reason.contains("coming soon"),
            "{} is not honestly disabled",
            entry.name
        );
    }
}

#[test]
fn every_python_shim_is_accounted_for_exactly_once() {
    let covered: Vec<_> = COMMAND_DECISIONS
        .iter()
        .flat_map(|entry| entry.python_shims.iter().copied())
        .collect();
    let mut sorted = covered.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, PYTHON_SHIMS);
    assert_eq!(covered.len(), PYTHON_SHIMS.len(), "a shim is counted twice");
    assert_eq!(PYTHON_SHIMS.len(), 21);
}

#[test]
fn command_lookup_is_fail_closed_and_flags_agree_with_the_decision() {
    for entry in COMMAND_DECISIONS {
        let found = command_decision(entry.name).expect("every table row is findable");
        assert_eq!(found, &entry);
        assert_ne!(entry.is_real(), entry.is_disabled());
    }
    assert!(command_decision("not-a-command").is_none());
    assert!(command_decision("Show").is_none());
    assert!(command_decision("").is_none());
}

#[test]
fn all_22_skill_routes_are_pinned_in_python_order() {
    let expected = [
        ("GET", "/api/skills"),
        ("GET", "/api/skills/index"),
        ("GET", "/api/skills/slash-catalog"),
        ("GET", "/api/skills/builtin"),
        ("GET", "/api/skills/builtin/{name}"),
        ("PUT", "/api/skills/builtin/{name}"),
        ("DELETE", "/api/skills/builtin/{name}"),
        ("POST", "/api/skills/import-from-url"),
        ("POST", "/api/skills/add"),
        ("POST", "/api/skills/{skill_id}/invoke"),
        ("GET", "/api/skills/{skill_id}"),
        ("GET", "/api/skills/{skill_id}/markdown"),
        ("POST", "/api/skills/{skill_id}/test"),
        ("POST", "/api/skills/{skill_id}/test-approval"),
        ("GET", "/api/skills/{skill_id}/test-status"),
        ("POST", "/api/skills/audit-all"),
        ("GET", "/api/skills/audit-all/status"),
        ("POST", "/api/skills/audit-all/cancel"),
        ("POST", "/api/skills/{skill_id}/markdown"),
        ("PUT", "/api/skills/{skill_id}"),
        ("DELETE", "/api/skills/{skill_id}"),
        ("POST", "/api/skills/search"),
    ];
    assert_eq!(SKILL_ROUTE_CONTRACTS.len(), expected.len());
    for (contract, (method, path)) in SKILL_ROUTE_CONTRACTS.iter().zip(expected) {
        assert_eq!((contract.method, contract.path), (method, path));
        assert!(contract.note.len() > 20, "{path} has no decision note");
    }
    let admin: Vec<_> = SKILL_ROUTE_CONTRACTS
        .iter()
        .filter(|contract| contract.gate == RouteGate::Admin)
        .map(|contract| contract.path)
        .collect();
    assert_eq!(
        admin,
        [
            "/api/skills/builtin/{name}",
            "/api/skills/builtin/{name}",
            "/api/skills/import-from-url",
            "/api/skills/audit-all",
            "/api/skills/audit-all/status",
            "/api/skills/audit-all/cancel",
        ]
    );
}

#[test]
fn skill_storage_and_pinned_importer_limits_are_not_guessed() {
    let user_skill = SKILL_ROUTE_CONTRACTS
        .iter()
        .find(|contract| {
            contract.path == "/api/skills/{skill_id}/markdown" && contract.method == "GET"
        })
        .expect("markdown route");
    assert_eq!(user_skill.backing, RouteBacking::Disk);
    assert_eq!(user_skill.gate, RouteGate::Owner);
    let builtin_put = SKILL_ROUTE_CONTRACTS
        .iter()
        .find(|contract| contract.path == "/api/skills/builtin/{name}" && contract.method == "PUT")
        .expect("builtin override route");
    assert_eq!(builtin_put.backing, RouteBacking::Settings);
    assert_eq!(builtin_put.gate, RouteGate::Admin);
    let importer = SKILL_ROUTE_CONTRACTS
        .iter()
        .find(|contract| contract.path == "/api/skills/import-from-url")
        .expect("importer route");
    assert_eq!(importer.backing, RouteBacking::External);
    assert!(importer.note.contains(&skill_policy::MAX_FILES.to_string()));
    assert!(
        importer
            .note
            .contains(&format!("{} MB", skill_policy::MAX_TOTAL_BYTES / 1_000_000))
    );
    assert!(
        importer
            .note
            .contains(&format!("{} KB", skill_policy::MAX_FILE_BYTES / 1_000))
    );
}

#[test]
fn settings_contracts_reuse_the_registered_panel_metadata_and_audience() {
    let expected = [
        ("GET", "/api/prefs"),
        ("GET", "/api/prefs/{key}"),
        ("PUT", "/api/prefs/{key}"),
        ("GET", "/api/presets"),
        ("POST", "/api/presets/custom"),
        ("GET", "/api/presets/templates"),
        ("POST", "/api/presets/templates"),
        ("DELETE", "/api/presets/templates/{template_id}"),
        ("POST", "/api/presets/expand"),
        ("GET", "/api/presets/groups"),
        ("POST", "/api/presets/groups"),
        ("GET", "/api/workspace/browse"),
        ("GET", "/api/workspace/vet"),
    ];
    assert_eq!(SETTINGS_ROUTE_CONTRACTS.len(), expected.len());
    for (contract, (method, path)) in SETTINGS_ROUTE_CONTRACTS.iter().zip(expected) {
        assert_eq!((contract.method, contract.path), (method, path));
        let metadata = panel(contract.panel.id()).expect("panel id exists in the registry");
        assert_eq!(
            metadata.audience == PanelAudience::AdminOnly,
            contract.gate == RouteGate::Admin,
            "{path}"
        );
    }
    assert_eq!(ContractPanel::Appearance.id(), "appearance");
    assert_eq!(ContractPanel::Ai.id(), "ai");
    assert_eq!(ContractPanel::Tools.id(), "tools");
    let put = SETTINGS_ROUTE_CONTRACTS
        .iter()
        .find(|contract| contract.method == "PUT" && contract.path == "/api/prefs/{key}")
        .expect("prefs put");
    assert!(put.note.contains("retired"));
    assert!(put.note.contains("secret"));
    assert_eq!(put.backing, RouteBacking::Settings);
}

#[test]
fn misc_routes_keep_the_python_owner_and_admin_gates() {
    assert_eq!(MISC_ROUTE_CONTRACTS.len(), 26);
    for contract in MISC_ROUTE_CONTRACTS {
        let gate = if contract.path.starts_with("/api/vault/")
            || contract.path.starts_with("/api/contacts/")
        {
            RouteGate::Admin
        } else if contract.path.starts_with("/api/compare/")
            || contract.path.starts_with("/api/signatures")
        {
            RouteGate::Owner
        } else {
            RouteGate::Public
        };
        assert_eq!(contract.gate, gate, "{}", contract.path);
    }
    let unlock = MISC_ROUTE_CONTRACTS
        .iter()
        .find(|contract| contract.path == "/api/vault/unlock")
        .expect("vault unlock");
    assert!(unlock.note.contains("stdin"));
    assert!(!unlock.note.contains("argv"));
    for contract in MISC_ROUTE_CONTRACTS
        .iter()
        .filter(|contract| contract.path.starts_with("/api/signatures"))
    {
        assert_eq!(contract.backing, RouteBacking::Store);
    }
}

#[test]
fn colour_picker_uses_the_generic_prefs_keys_with_no_dedicated_handler() {
    let expected = [
        ("GET", "/api/prefs/theme"),
        ("PUT", "/api/prefs/theme"),
        ("GET", "/api/prefs/custom-themes"),
        ("PUT", "/api/prefs/custom-themes"),
    ];
    assert_eq!(COLOUR_ROUTE_CONTRACTS.len(), expected.len());
    for (contract, (method, path)) in COLOUR_ROUTE_CONTRACTS.iter().zip(expected) {
        assert_eq!((contract.method, contract.path), (method, path));
        assert_eq!(contract.gate, RouteGate::Owner);
        assert_eq!(contract.backing, RouteBacking::Settings);
    }
}

#[test]
fn admin_contracts_pin_export_import_cleanup_and_wipe() {
    let expected = [
        ("GET", "/api/export"),
        ("POST", "/api/import"),
        ("GET", "/api/cleanup/preview"),
        ("POST", "/api/cleanup"),
        ("DELETE", "/api/admin/wipe/{kind}"),
    ];
    assert_eq!(ADMIN_ROUTE_CONTRACTS.len(), expected.len());
    for (contract, (method, path)) in ADMIN_ROUTE_CONTRACTS.iter().zip(expected) {
        assert_eq!((contract.method, contract.path), (method, path));
    }
    assert_eq!(ADMIN_ROUTE_CONTRACTS[0].gate, RouteGate::Admin);
    assert_eq!(ADMIN_ROUTE_CONTRACTS[1].gate, RouteGate::Admin);
    assert_eq!(ADMIN_ROUTE_CONTRACTS[2].gate, RouteGate::Owner);
    assert_eq!(ADMIN_ROUTE_CONTRACTS[2].backing, RouteBacking::Memory);
    assert_eq!(ADMIN_ROUTE_CONTRACTS[4].gate, RouteGate::Admin);
    assert!(ADMIN_ROUTE_CONTRACTS[1].note.contains("owner"));
    assert!(ADMIN_ROUTE_CONTRACTS[4].note.contains("WipeConfirmed"));
}

#[test]
fn wipe_kinds_are_the_eight_python_routes_in_order() {
    let names: Vec<_> = WIPE_KINDS.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(
        names,
        [
            "chats",
            "memory",
            "skills",
            "notes",
            "tasks",
            "documents",
            "gallery",
            "calendar"
        ]
    );
    assert_eq!(WipeKind::parse(" Gallery "), Some(WipeKind::Gallery));
    assert_eq!(WipeKind::parse("unknown"), None);
}

#[test]
fn an_armed_wipe_requires_the_exact_typed_name_before_it_is_confirmed() {
    let armed = WipeArmed::new(WipeTarget::Category(WipeKind::Skills));
    assert_eq!(armed.target(), WipeTarget::Category(WipeKind::Skills));
    for wrong in ["Skills", " skills", "skills ", "skill", ""] {
        assert_eq!(
            armed.confirm(wrong),
            WipeDecision::Refused(WipeRefusal::NameMismatch { expected: "skills" }),
            "{wrong:?} must not confirm a wipe"
        );
    }
    let confirmed = match armed.confirm("skills") {
        WipeDecision::Confirmed(confirmed) => confirmed,
        WipeDecision::Refused(_) => unreachable!("exact name must confirm"),
    };
    assert_eq!(confirmed.target(), WipeTarget::Category(WipeKind::Skills));
    assert_eq!(confirmed.kinds(), vec![WipeKind::Skills]);
}

#[test]
fn the_all_target_confirms_only_with_its_literal_name_and_wipes_eight_kinds() {
    assert_eq!(WipeTarget::parse(" __ALL__ "), Some(WipeTarget::All));
    let armed = WipeArmed::new(WipeTarget::All);
    assert_eq!(
        armed.confirm("all"),
        WipeDecision::Refused(WipeRefusal::NameMismatch {
            expected: "__all__"
        })
    );
    let confirmed = match armed.confirm("__all__") {
        WipeDecision::Confirmed(confirmed) => confirmed,
        WipeDecision::Refused(_) => unreachable!("exact __all__ must confirm"),
    };
    assert_eq!(confirmed.kinds(), WIPE_KINDS.to_vec());
}
