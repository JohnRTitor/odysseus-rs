//! Behavioural tests for the pure auth plans in `odysseus_store::auth_ops`.
//!
//! The port is deliberately split: `auth_ops` decides *what* to execute, an
//! executor will do the IO. These tests therefore pin the ordering, the
//! parameterisation and the fail-closed branches that a stubbed planner would
//! get wrong — in particular that no username ever reaches SQL text and that
//! the reserved local owner is only assigned in single-user mode.

use {
    odysseus_domain::identity::DEFAULT_LOCAL_OWNER,
    odysseus_store::auth_ops::{
        AuthPlanError, EmailDefaults, OWNER_TABLES, OwnerFileStep, OwnerRewriteStep,
        OwnerSweepStep, OwnerTable, OwnerVacancy, OwnerlessRow, PYTHON_SWEEP_TABLES,
        SweepAuthority, owner_file_steps, plan_owner_rewrite, plan_owner_sweep, rename_prefs_owner,
        rewrite_owner_entries, rewrite_usage_keys,
    },
    serde_json::{Map, json},
};

const EXPECTED_OWNER_TABLES: &[&str] = &[
    "api_tokens",
    "caldav_deleted_events",
    "calendars",
    "comparisons",
    "crew_members",
    "documents",
    "editor_drafts",
    "email_accounts",
    "gallery_albums",
    "gallery_images",
    "integrations",
    "memories",
    "model_endpoints",
    "notes",
    "provider_auth_sessions",
    "scheduled_tasks",
    "sessions",
    "signatures",
    "user_tools",
];

#[test]
fn every_owner_bearing_table_is_planned_in_order_with_bound_values() {
    let names: Vec<&str> = OWNER_TABLES.iter().map(|row| row.table).collect();
    assert_eq!(names, EXPECTED_OWNER_TABLES);

    let plan = plan_owner_rewrite(OWNER_TABLES, "alice", "alice2", EmailDefaults::default())
        .expect("rename plan");
    assert_eq!(plan.steps.len(), OWNER_TABLES.len());
    for (row, step) in OWNER_TABLES.iter().zip(plan.steps.iter()) {
        assert!(
            matches!(step, OwnerRewriteStep::UpdateOwner(stmt)
                if stmt.sql == format!(
                    "UPDATE \"{}\" SET \"owner\" = ?1 WHERE lower(\"owner\") = ?2", row.table
                )
                && stmt.params.as_ref() == ["alice2", "alice"]),
            "wrong plan for {}: {step:?}",
            row.table
        );
    }
}

#[test]
fn mixed_case_legacy_owners_are_matched_case_insensitively() {
    let plan = plan_owner_rewrite(
        &[OwnerTable {
            table: "sessions",
            owner_column: "owner",
        }],
        "  AlIcE ",
        "  BoB  ",
        EmailDefaults::default(),
    )
    .expect("rename plan");
    assert!(matches!(&plan.steps[0], OwnerRewriteStep::UpdateOwner(stmt)
        if stmt.params.as_ref() == ["BoB", "alice"]));
}

#[test]
fn user_names_never_become_sql_text() {
    // Both attacker-shaped values must remain bound parameters. Formatting
    // either into the statement would turn the rename into a write primitive.
    let old = "alice'; DROP TABLE sessions; --";
    let new = "bob\" OR 1=1 --";
    let plan = plan_owner_rewrite(
        &[OwnerTable {
            table: "sessions",
            owner_column: "owner",
        }],
        old,
        new,
        EmailDefaults::default(),
    )
    .expect("rename plan");
    assert!(matches!(&plan.steps[0], OwnerRewriteStep::UpdateOwner(stmt)
        if !stmt.sql.contains("DROP TABLE")
            && !stmt.sql.contains("OR 1=1")
            && !stmt.sql.contains("alice")
            && !stmt.sql.contains("bob")
            && stmt.params.as_ref() == [new, &old.to_lowercase()]));
}

#[test]
fn unsafe_identifiers_are_refused() {
    let valid = OwnerTable {
        table: "sessions",
        owner_column: "owner",
    };
    for table in [
        "sessions; DROP TABLE users",
        "sessions owner",
        "1sessions",
        "",
        &"x".repeat(65),
    ] {
        let err = plan_owner_rewrite(
            &[OwnerTable {
                table,
                owner_column: "owner",
            }],
            "alice",
            "bob",
            EmailDefaults::default(),
        )
        .expect_err("unsafe table must be refused");
        assert!(matches!(err, AuthPlanError::UnsafeIdentifier(_)), "{err:?}");
    }
    let err = plan_owner_rewrite(
        &[OwnerTable {
            table: "sessions",
            owner_column: "owner = 1",
        }],
        "alice",
        "bob",
        EmailDefaults::default(),
    )
    .expect_err("unsafe column must be refused");
    assert!(matches!(err, AuthPlanError::UnsafeIdentifier(_)), "{err:?}");
    assert!(plan_owner_rewrite(&[valid], "alice", "bob", EmailDefaults::default()).is_ok());
}

#[test]
fn blank_or_equivalent_names_are_refused() {
    let row = [OwnerTable {
        table: "sessions",
        owner_column: "owner",
    }];
    for (old, new) in [("  ", "bob"), ("alice", " "), ("Alice", "alice")] {
        let err = plan_owner_rewrite(&row, old, new, EmailDefaults::default())
            .expect_err("blank/equivalent rename must be refused");
        assert!(matches!(err, AuthPlanError::InvalidOwnerName(_)), "{err:?}");
    }
}

#[test]
fn email_defaults_keep_one_and_clear_the_rest() {
    let row = [OwnerTable {
        table: "sessions",
        owner_column: "owner",
    }];

    // No destination default: the first source default survives.
    let plan = plan_owner_rewrite(
        &row,
        "alice",
        "bob",
        EmailDefaults {
            source_default_ids: &["s1", "s2", "s3"],
            destination_default_ids: &[],
        },
    )
    .expect("plan");
    assert!(
        matches!(&plan.steps[0], OwnerRewriteStep::ClearEmailDefaults(stmt)
        if stmt.sql == "UPDATE \"email_accounts\" SET \"is_default\" = 0 WHERE \"id\" IN (?1, ?2)"
            && stmt.params.as_ref() == ["s2", "s3"])
    );
    assert!(matches!(&plan.steps[1], OwnerRewriteStep::UpdateOwner(_)));

    // A destination default wins: all source defaults plus later destination
    // defaults are cleared.
    let plan = plan_owner_rewrite(
        &row,
        "alice",
        "bob",
        EmailDefaults {
            source_default_ids: &["s1", "s2"],
            destination_default_ids: &["d1", "d2"],
        },
    )
    .expect("plan");
    assert!(
        matches!(&plan.steps[0], OwnerRewriteStep::ClearEmailDefaults(stmt)
        if stmt.params.as_ref() == ["d2", "s1", "s2"])
    );
}

#[test]
fn rollback_reverses_the_owner_updates_and_swaps_the_names() {
    let rows = [
        OwnerTable {
            table: "sessions",
            owner_column: "owner",
        },
        OwnerTable {
            table: "documents",
            owner_column: "owner",
        },
    ];
    let plan = plan_owner_rewrite(&rows, "alice", "bob", EmailDefaults::default()).expect("plan");
    assert_eq!(plan.rollback_steps.len(), 2);
    assert!(matches!(&plan.steps[0], OwnerRewriteStep::UpdateOwner(stmt)
        if stmt.sql.contains("sessions") && stmt.params.as_ref() == ["bob", "alice"]));
    assert!(
        matches!(&plan.rollback_steps[1], OwnerRewriteStep::UpdateOwner(stmt)
        if stmt.sql.contains("sessions") && stmt.params.as_ref() == ["alice", "bob"])
    );
    // Default flags cannot be restored from an id list alone; the rollback
    // must not pretend otherwise.
    assert!(
        plan.rollback_steps
            .iter()
            .all(|step| matches!(step, OwnerRewriteStep::UpdateOwner(_)))
    );
}

#[test]
fn every_non_sql_owner_store_is_named_in_the_file_plan() {
    let steps = owner_file_steps(" ALICE ", " bob ");
    assert_eq!(steps.len(), 10);
    for (index, step) in steps.iter().enumerate() {
        match step {
            OwnerFileStep::InvalidateTokenCache => assert_eq!(index, 9),
            other => {
                let (old, new) = match other {
                    OwnerFileStep::UserPrefsKey { old, new }
                    | OwnerFileStep::ActiveResearchOwner { old, new }
                    | OwnerFileStep::DeepResearchOwner { old, new }
                    | OwnerFileStep::MemoryOwner { old, new }
                    | OwnerFileStep::UploadOwner { old, new }
                    | OwnerFileStep::PersonalRagOwner { old, new }
                    | OwnerFileStep::SkillFrontmatter { old, new }
                    | OwnerFileStep::SkillUsageKeys { old, new }
                    | OwnerFileStep::SessionCacheOwner { old, new } => (old, new),
                    OwnerFileStep::InvalidateTokenCache => continue,
                };
                assert_eq!(old, "alice");
                assert_eq!(new, "bob");
            }
        }
    }
    let variants = steps
        .iter()
        .map(|step| match step {
            OwnerFileStep::UserPrefsKey { .. } => "prefs",
            OwnerFileStep::ActiveResearchOwner { .. } => "active",
            OwnerFileStep::DeepResearchOwner { .. } => "research",
            OwnerFileStep::MemoryOwner { .. } => "memory",
            OwnerFileStep::UploadOwner { .. } => "uploads",
            OwnerFileStep::PersonalRagOwner { .. } => "rag",
            OwnerFileStep::SkillFrontmatter { .. } => "frontmatter",
            OwnerFileStep::SkillUsageKeys { .. } => "usage",
            OwnerFileStep::SessionCacheOwner { .. } => "sessions",
            OwnerFileStep::InvalidateTokenCache => "tokens",
        })
        .collect::<Vec<_>>();
    assert_eq!(
        variants,
        [
            "prefs",
            "active",
            "research",
            "memory",
            "uploads",
            "rag",
            "frontmatter",
            "usage",
            "sessions",
            "tokens"
        ]
    );
}

#[test]
fn json_owner_rewrites_are_case_insensitive_and_leave_others_alone() {
    let mut documents = vec![
        json!({"owner": " ALICE "}),
        json!({"owner": "Bob"}),
        json!({"owner": 42}),
        json!({"title": "no owner"}),
    ];
    assert!(rewrite_owner_entries(&mut documents, "alice", "bob"));
    assert_eq!(documents[0]["owner"], "bob");
    assert_eq!(documents[1]["owner"], "Bob");
    assert_eq!(documents[2]["owner"], 42);
    assert!(documents[3].get("owner").is_none());
}

#[test]
fn prefs_rename_needs_a_free_destination_and_preserves_root_prefs() {
    let mut prefs = json!({
        "theme": "dark",
        "_users": {"Alice": {"sort": "asc"}, "bob": {"sort": "desc"}}
    });
    assert!(
        !rename_prefs_owner(&mut prefs, "alice", "bob"),
        "taken name wins"
    );
    assert_eq!(prefs["_users"]["Alice"]["sort"], "asc");

    assert!(rename_prefs_owner(&mut prefs, "alice", "bob2"));
    assert_eq!(prefs["theme"], "dark");
    assert!(prefs["_users"].get("Alice").is_none());
    assert_eq!(prefs["_users"]["bob2"]["sort"], "asc");
}

#[test]
fn usage_keys_rewrite_only_the_matching_owner_prefix() {
    let mut usage = Map::from_iter([
        ("Alice::chat".to_owned(), json!(3)),
        ("bob::chat".to_owned(), json!(4)),
        ("shared".to_owned(), json!(5)),
    ]);
    assert!(rewrite_usage_keys(&mut usage, "alice", "bob2"));
    assert_eq!(usage["bob2::chat"], 3);
    assert_eq!(usage["bob::chat"], 4);
    assert_eq!(usage["shared"], 5);
    assert!(!rewrite_usage_keys(&mut usage, "nobody", "x"));
}

#[test]
fn single_user_sweep_assigns_only_the_reserved_local_sentinel() {
    let rows = [
        OwnerlessRow {
            table: "sessions",
            owner_column: "owner",
            vacancy: OwnerVacancy::Null,
        },
        OwnerlessRow {
            table: "notes",
            owner_column: "owner",
            vacancy: OwnerVacancy::Empty,
        },
    ];
    let plan = plan_owner_sweep(&rows, SweepAuthority::SingleUser).expect("sweep");
    assert_eq!(plan.target.as_deref(), Some(DEFAULT_LOCAL_OWNER));
    assert_eq!(plan.steps.len(), 4);
    for step in &plan.steps[..2] {
        assert!(matches!(step, OwnerSweepStep::Update(stmt)
            if !stmt.sql.contains(DEFAULT_LOCAL_OWNER)
                && stmt.params[0] == DEFAULT_LOCAL_OWNER
                && stmt.params.iter().all(|p| p == DEFAULT_LOCAL_OWNER || p.is_empty())));
    }
    assert_eq!(plan.steps[2], OwnerSweepStep::MemoryJson);
    assert_eq!(plan.steps[3], OwnerSweepStep::UserPrefsJson);
}

#[test]
fn multi_user_sweep_uses_the_admin_and_never_the_sentinel() {
    let rows = [OwnerlessRow {
        table: "sessions",
        owner_column: "owner",
        vacancy: OwnerVacancy::Null,
    }];
    let plan =
        plan_owner_sweep(&rows, SweepAuthority::MultiUser { admin: "  root " }).expect("sweep");
    assert_eq!(plan.target.as_deref(), Some("root"));
    assert!(matches!(&plan.steps[0], OwnerSweepStep::Update(stmt)
        if stmt.params.as_ref() == ["root"]));
    let debug = format!("{plan:?}");
    assert!(!debug.contains(DEFAULT_LOCAL_OWNER));
}

#[test]
fn ownerless_rows_are_not_assigned_when_no_admin_exists() {
    let rows = [OwnerlessRow {
        table: "sessions",
        owner_column: "owner",
        vacancy: OwnerVacancy::Null,
    }];
    for authority in [
        SweepAuthority::Unavailable,
        SweepAuthority::MultiUser { admin: "  " },
        SweepAuthority::MultiUser {
            admin: DEFAULT_LOCAL_OWNER,
        },
        SweepAuthority::MultiUser {
            admin: "internal-tool",
        },
    ] {
        let plan = plan_owner_sweep(&rows, authority).expect("sweep");
        assert_eq!(plan.target, None);
        assert!(plan.steps.is_empty());
    }
}

#[test]
fn empty_owner_vacancy_binds_an_empty_string_parameter() {
    let rows = [OwnerlessRow {
        table: "notes",
        owner_column: "owner",
        vacancy: OwnerVacancy::Empty,
    }];
    let plan = plan_owner_sweep(&rows, SweepAuthority::MultiUser { admin: "root" }).expect("sweep");
    assert!(matches!(&plan.steps[0], OwnerSweepStep::Update(stmt)
        if stmt.sql == "UPDATE \"notes\" SET \"owner\" = ?1 WHERE \"owner\" = ?2"
            && stmt.params.as_ref() == ["root", ""]));
}

#[test]
fn the_python_sweep_list_skips_tables_without_an_owner_column() {
    let owner_tables: Vec<&str> = OWNER_TABLES.iter().map(|row| row.table).collect();
    let swept: Vec<&str> = PYTHON_SWEEP_TABLES
        .iter()
        .copied()
        .filter(|table| owner_tables.contains(table))
        .collect();
    assert_eq!(swept.len(), 14);
    for inert in [
        "calendar_events",
        "gallery_people",
        "task_runs",
        "user_tool_data",
        "webhooks",
    ] {
        assert!(!swept.contains(&inert), "{inert} has no owner column");
    }
    for missing in [
        "caldav_deleted_events",
        "editor_drafts",
        "email_accounts",
        "model_endpoints",
        "provider_auth_sessions",
    ] {
        assert!(owner_tables.contains(&missing));
        assert!(!PYTHON_SWEEP_TABLES.contains(&missing));
    }
}
