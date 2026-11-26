//! Behavioural tests for the remaining pure skill decisions in
//! `odysseus_services::skills_more`.
//!
//! No test opens a socket, reads a clock or touches the filesystem. The
//! mutation-critical cases are written to fail if an audit can delete a skill,
//! if a static route loses to `/{skill_id}`, if an import accepts a hostile
//! URL/path/size, if the command table drifts from 59 entries, or if a built-in
//! wins against a same-named user override.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
};

use odysseus_services::{
    skill_policy::{
        AuditPolicy, AuditRun, Cancellation, FinalDecision, FinalStatus, Necessity, Skill,
        SkillSource, SkillStatus, StatusChange, Transition, Verdict,
    },
    skills_more::{
        AUDIT_EXHAUSTED_CONFIDENCE, AUTOCOMPLETE_EXCLUDED, AutocompleteEntry, BuiltinDef,
        BuiltinSource, DeviceAuthProvider, ImportSource, ImportUrlError, InvocationDecision,
        LEGACY_ALIASES, LegacyAlias, MAX_VISIBLE, NightlyDecision, SETUP_API_PROVIDERS,
        SETUP_DEVICE_AUTH_PROVIDERS, SKILL_ROUTE_ORDER, SkillRoute, SlashResolution,
        TOP_LEVEL_COMMANDS, ToolsetUnlock, UnlockDecision, after_github_redirect, authorize_fetch,
        autocomplete, autocomplete_entries, builtin_catalog, clean_builtin_text, effective_builtin,
        import_source, invocation_decision, merge_autocomplete_skills, mid_loop_unlock,
        nightly_decision, nightly_fixes, pin_identity, pinned_prompt, plan_bundle, preloop_unlock,
        resolve_route, resolve_slash_command, route_order, setup_wizard_step,
    },
};

fn skill(name: &str) -> Skill {
    Skill {
        name: name.to_owned(),
        ..Skill::default()
    }
}

#[expect(clippy::expect_used, reason = "proven invariant: literal address")]
fn ip(raw: &str) -> IpAddr {
    raw.parse().expect("literal address")
}

// ─── T1503 — invocation ──────────────────────────────────────────────────────

#[test]
fn invocation_pins_the_exact_markdown_and_request() {
    let entry = Skill {
        name: "deploy".to_owned(),
        owner: Some("alice".to_owned()),
        status: SkillStatus::Published,
        ..Skill::default()
    };
    let markdown = "---\nname: deploy\n---\n\n## Procedure\n\n1. Ship it";
    let decision = invocation_decision(
        &[entry],
        Some("alice"),
        None,
        None,
        Some(markdown),
        "deploy",
        "  ship the release  ",
    );
    let expected = format!(
        "Apply the skill below to my request, following its Procedure / Pitfalls / Verification.\n\n\
         --- BEGIN SKILL ---\n{markdown}\n--- END SKILL ---\n\nRequest: ship the release"
    );
    assert_eq!(
        decision,
        InvocationDecision::Ready(odysseus_services::skills_more::SkillInvocation {
            name: "deploy".to_owned(),
            command: "/deploy".to_owned(),
            message: expected,
        })
    );
}

#[test]
fn invocation_uses_the_default_request_when_none_was_typed() {
    let message = pinned_prompt("# Skill", "   ");
    assert!(message.ends_with("Request: (use the skill as appropriate)"));
    assert_eq!(
        message,
        "Apply the skill below to my request, following its Procedure / Pitfalls / Verification.\n\n--- BEGIN SKILL ---\n# Skill\n--- END SKILL ---\n\nRequest: (use the skill as appropriate)"
    );
}

#[test]
fn invocation_refuses_unavailable_drafts_other_owners_and_gated_toolsets() {
    let published = Skill {
        name: "deploy".to_owned(),
        owner: Some("alice".to_owned()),
        status: SkillStatus::Published,
        ..Skill::default()
    };
    let draft = Skill {
        name: "draft".to_owned(),
        owner: Some("alice".to_owned()),
        status: SkillStatus::Draft,
        source: SkillSource::Learned,
        ..Skill::default()
    };
    let gated = Skill {
        name: "gated".to_owned(),
        owner: Some("alice".to_owned()),
        status: SkillStatus::Published,
        requires_toolsets: vec!["grep".to_owned()],
        ..Skill::default()
    };
    let skills = [published, draft, gated];
    let active = vec!["bash".to_owned()];

    assert_eq!(
        invocation_decision(
            &skills,
            Some("alice"),
            None,
            None,
            Some("md"),
            "missing",
            ""
        ),
        InvocationDecision::Unavailable
    );
    assert_eq!(
        invocation_decision(&skills, Some("alice"), None, None, Some("md"), "draft", ""),
        InvocationDecision::Unavailable
    );
    assert_eq!(
        invocation_decision(&skills, Some("bob"), None, None, Some("md"), "deploy", ""),
        InvocationDecision::Unavailable
    );
    assert_eq!(
        invocation_decision(
            &skills,
            Some("alice"),
            None,
            Some(&active),
            Some("md"),
            "gated",
            ""
        ),
        InvocationDecision::Unavailable
    );
    // An explicit empty active set still gates; None means the caller does not
    // know the toolsets and must not hide the skill.
    assert!(matches!(
        invocation_decision(&skills, Some("alice"), None, None, Some("md"), "gated", ""),
        InvocationDecision::Ready(_)
    ));
    assert_eq!(
        invocation_decision(&skills, Some("alice"), None, None, None, "deploy", ""),
        InvocationDecision::SourceUnavailable
    );
}

// ─── T1507 — nightly audit ───────────────────────────────────────────────────

#[test]
fn nightly_audits_oldest_first_with_a_bounded_rotation() {
    use odysseus_services::skills_more::AuditedSkill;

    let candidates = [
        AuditedSkill {
            name: "fresh",
            audited_at: Some(90.0),
        },
        AuditedSkill {
            name: "never",
            audited_at: None,
        },
        AuditedSkill {
            name: "middle",
            audited_at: Some(5.0),
        },
        AuditedSkill {
            name: "",
            audited_at: None,
        },
        AuditedSkill {
            name: "oldest",
            audited_at: Some(1.0),
        },
    ];
    let NightlyDecision::Start(batch) = nightly_decision(false, true, &candidates, 2) else {
        unreachable!("expected a scheduled batch");
    };
    assert_eq!(batch.names, ["never", "oldest"]);
    assert_eq!(batch.total, 2);
    assert_eq!(
        batch.scope,
        odysseus_services::skills_more::AuditScope::Scheduled
    );

    let NightlyDecision::Start(batch) = nightly_decision(false, true, &candidates, 0) else {
        unreachable!("a zero cap must still audit one skill");
    };
    assert_eq!(batch.names, ["never"]);
}

#[test]
fn nightly_skips_when_a_run_is_active_or_no_model_is_configured() {
    use odysseus_services::skills_more::AuditedSkill;

    let candidates = [AuditedSkill {
        name: "one",
        audited_at: None,
    }];
    assert_eq!(
        nightly_decision(true, true, &candidates, 8),
        NightlyDecision::AlreadyRunning
    );
    assert_eq!(
        nightly_decision(false, false, &candidates, 8),
        NightlyDecision::NoWorkerModel
    );
    assert_eq!(nightly_decision(false, true, &[], 8), NightlyDecision::Done);
}

/// Exhaustive on purpose: adding a destructive variant to `NightlyFix` makes
/// this test stop compiling, so a delete cannot sneak into the audit path.
fn exhaustive_non_destructive(fixes: &[odysseus_services::skills_more::NightlyFix]) -> bool {
    use odysseus_services::skills_more::NightlyFix;

    fixes.iter().all(|fix| match fix {
        NightlyFix::Rewrite { name, .. }
        | NightlyFix::Confidence { name, .. }
        | NightlyFix::Status { name, .. }
        | NightlyFix::Necessity { name, .. } => !name.is_empty(),
    })
}

#[test]
fn a_failed_full_audit_keeps_the_skill_as_a_low_confidence_draft() {
    let started = AuditRun::start("deploy", SkillStatus::Published, 0.92);
    let Transition::Continue(awaiting_self_edit) =
        started.after_test(Verdict::Fail, Cancellation::Active)
    else {
        unreachable!("a failing test must enter the self-edit phase, not finalise");
    };
    let Transition::Finish(done) =
        awaiting_self_edit.after_self_edit(None, false, Cancellation::Active)
    else {
        unreachable!("with no teacher the pipeline must finish");
    };
    let final_decision = done.finalize(AuditPolicy::default(), None);

    assert_eq!(final_decision.status, FinalStatus::Draft);
    assert_eq!(final_decision.change, StatusChange::DemoteToDraft);
    assert_eq!(final_decision.confidence, AUDIT_EXHAUSTED_CONFIDENCE);

    let necessity = Necessity {
        necessary: false,
        redundant_with: vec!["other".to_owned()],
        reason: "duplicate".to_owned(),
    };
    let fixes = nightly_fixes(
        "deploy",
        final_decision,
        Some("---\nname: wrong\n---\n"),
        Some(&necessity),
    );
    assert!(exhaustive_non_destructive(&fixes));
    assert!(fixes.iter().any(|fix| matches!(
        fix,
        odysseus_services::skills_more::NightlyFix::Status {
            status: FinalStatus::Draft,
            ..
        }
    )));
    assert!(fixes.iter().any(|fix| matches!(
        fix,
        odysseus_services::skills_more::NightlyFix::Rewrite { markdown, .. }
            if markdown.contains("name: deploy")
    )));
    assert_eq!(fixes.len(), 4);
}

#[test]
fn rewriting_an_audited_skill_never_renames_it() {
    let mut source = skill("wrong-name");
    source.body.procedure.push("step one".to_owned());
    let pinned = pin_identity("deploy", &source.to_markdown()).expect("valid markdown");
    let parsed = Skill::from_markdown(&pinned).expect("pinned markdown parses");
    assert_eq!(parsed.name, "deploy");
    assert_eq!(parsed.body.procedure, ["step one"]);
    assert_eq!(pin_identity("deploy", "not markdown"), None);
}

// ─── T1508 — import URL, traversal and caps ──────────────────────────────────

#[test]
fn github_web_and_raw_urls_resolve_to_owner_repo_ref_path() {
    let ImportSource::GitHub(source) =
        import_source("https://github.com/acme/skills/tree/v1.2.3/skills/deploy")
            .expect("GitHub web URL")
    else {
        unreachable!("expected a direct GitHub source");
    };
    assert_eq!(source.owner, "acme");
    assert_eq!(source.repo, "skills");
    assert_eq!(source.ref_name, "v1.2.3");
    assert_eq!(source.path, "skills/deploy");

    let ImportSource::GitHub(source) =
        import_source("https://raw.githubusercontent.com/acme/skills/main/skills/deploy/SKILL.md")
            .expect("raw URL")
    else {
        unreachable!("expected a raw GitHub source");
    };
    assert_eq!(source.path, "skills/deploy/SKILL.md");

    let ImportSource::GitHub(source) = import_source("github.com/acme/skills").expect("schemeless")
    else {
        unreachable!("expected a schemeless GitHub source");
    };
    assert_eq!(source.ref_name, "main");
    assert_eq!(source.path, "");
}

#[test]
fn skills_sh_is_only_an_entry_point_to_github() {
    let ImportSource::AwaitingRedirect { url } =
        import_source("https://skills.sh/acme/deploy").expect("skills.sh entry")
    else {
        unreachable!("skills.sh must require a redirect");
    };
    assert!(url.contains("skills.sh"));
    assert_eq!(
        after_github_redirect("https://evil.example/github.com/acme/skills"),
        Err(ImportUrlError::HostNotAllowed("evil.example".to_owned()))
    );
    let source = after_github_redirect("https://github.com/acme/skills/tree/main/skills/deploy")
        .expect("redirect landed on GitHub");
    assert_eq!(source.owner, "acme");
    assert_eq!(source.path, "skills/deploy");
}

#[test]
fn import_refuses_hosts_outside_the_allowlist_and_non_http_schemes() {
    for url in [
        "https://github.com.evil.example/acme/skills",
        "https://evil.example/acme/skills",
        "https://not-github.com/acme/skills",
        "javascript:alert(1)",
    ] {
        assert!(
            matches!(
                import_source(url),
                Err(ImportUrlError::HostNotAllowed(_) | ImportUrlError::UnsupportedScheme(_))
            ),
            "{url}"
        );
    }
    assert_eq!(
        import_source("file:///etc/passwd"),
        Err(ImportUrlError::UnsupportedScheme("file".to_owned()))
    );
    assert_eq!(import_source("   "), Err(ImportUrlError::EmptyUrl));
}

#[test]
fn import_refuses_path_traversal_and_disallowed_suffixes() {
    for path in [
        "../secret.md",
        "templates/../../secret.md",
        "/etc/passwd.md",
        "templates\\..\\secret.md",
    ] {
        let result = plan_bundle([("SKILL.md", "# Skill"), (path, "secret")]);
        assert!(
            matches!(result, Err(ImportUrlError::UnsafePath(_))),
            "{path}"
        );
    }
    assert_eq!(
        plan_bundle([("SKILL.md", "# Skill"), ("payload.exe", "bad")]),
        Err(ImportUrlError::SuffixNotAllowed("payload.exe".to_owned()))
    );
    assert!(
        plan_bundle([
            ("SKILL.md", "# Skill"),
            ("LICENSE", "MIT"),
            ("notes.txt", "ok")
        ])
        .is_ok()
    );
    assert_eq!(plan_bundle([]), Err(ImportUrlError::EmptyBundle));
    assert_eq!(
        plan_bundle([("README.md", "no skill here")]),
        Err(ImportUrlError::MissingSkillMd)
    );
}

#[test]
fn import_enforces_all_three_size_caps_at_their_boundaries() {
    let big = "x".repeat(400_000);
    let mut files = vec![("SKILL.md", big.as_str())];
    let siblings = (0..4).map(|_| big.as_str()).collect::<Vec<_>>();
    files.extend(siblings.iter().copied().map(|text| ("sibling.txt", text)));
    let plan = plan_bundle(files).expect("exactly 2 MB passes");
    assert_eq!(plan.files.len(), 5);

    let mut over = vec![("SKILL.md", big.as_str())];
    over.extend(siblings.iter().copied().map(|text| ("sibling.txt", text)));
    over.push(("extra.txt", "x"));
    assert!(matches!(
        plan_bundle(over),
        Err(ImportUrlError::BundleTooLarge(_))
    ));

    assert!(matches!(
        plan_bundle([("SKILL.md", "# Skill"), ("big.txt", format!("{big}x").as_str())]),
        Err(ImportUrlError::FileTooLarge { bytes, .. }) if bytes == 400_001
    ));

    let many = (0..65)
        .map(|index| (format!("f{index}.md"), "# Skill".to_owned()))
        .collect::<Vec<_>>();
    let borrowed = many
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()))
        .collect::<Vec<_>>();
    assert!(matches!(
        plan_bundle(borrowed),
        Err(ImportUrlError::TooManyFiles(65))
    ));
}

#[test]
fn fetch_authorization_pins_public_addresses_and_preserves_authority() {
    let auth = authorize_fetch(
        "https://raw.githubusercontent.com:8443/acme/skills/main/SKILL.md",
        &[ip("8.8.8.8"), ip("1.1.1.1"), ip("8.8.8.8")],
    )
    .expect("public addresses");
    assert_eq!(auth.host(), "raw.githubusercontent.com");
    assert_eq!(auth.authority(), "raw.githubusercontent.com:8443");
    assert_eq!(auth.port(), 8443);
    assert_eq!(auth.pinned_ips(), &[ip("8.8.8.8"), ip("1.1.1.1")]);
    assert_eq!(
        auth.url(),
        "https://raw.githubusercontent.com:8443/acme/skills/main/SKILL.md"
    );

    let default_port = authorize_fetch("https://github.com/acme/skills", &[ip("8.8.8.8")])
        .expect("public address");
    assert_eq!(default_port.port(), 443);

    for address in [
        "127.0.0.1",
        "10.0.0.5",
        "169.254.169.254",
        "::1",
        "fd00::1",
        "::ffff:127.0.0.1",
    ] {
        assert_eq!(
            authorize_fetch("https://github.com/acme/skills", &[ip(address)]),
            Err(ImportUrlError::NoPublicAddress),
            "{address} must not be pinnable"
        );
    }
    assert_eq!(
        authorize_fetch("https://github.com/acme/skills", &[]),
        Err(ImportUrlError::NoPublicAddress)
    );
    assert!(matches!(
        authorize_fetch("https://evil.example/a", &[ip("8.8.8.8")]),
        Err(ImportUrlError::HostNotAllowed(_))
    ));
    assert!(matches!(
        authorize_fetch("https://user@github.com/acme", &[ip("8.8.8.8")]),
        Err(ImportUrlError::UserInfoNotAllowed)
    ));
}

// ─── T1509 — built-ins and per-user overrides ────────────────────────────────

#[test]
fn a_per_user_override_wins_over_a_same_named_builtin() {
    let builtins = [
        BuiltinDef {
            name: "bash".to_owned(),
            default: "shipped bash".to_owned(),
        },
        BuiltinDef {
            name: "python".to_owned(),
            default: "shipped python".to_owned(),
        },
    ];
    let overrides = BTreeMap::from([("bash".to_owned(), "user bash".to_owned())]);
    let catalog = builtin_catalog(&builtins, &overrides);
    assert_eq!(catalog[0].name, "bash");
    assert_eq!(catalog[0].text, "user bash");
    assert_eq!(catalog[0].source, BuiltinSource::UserOverride);
    assert_eq!(catalog[1].text, "shipped python");
    assert_eq!(catalog[1].source, BuiltinSource::Shipped);
    assert_eq!(catalog.len(), 2, "an override must replace, not duplicate");

    let blank = BTreeMap::from([
        ("bash".to_owned(), "   ".to_owned()),
        ("python".to_owned(), String::new()),
    ]);
    assert_eq!(
        effective_builtin("bash", "shipped", &blank).source,
        BuiltinSource::Shipped
    );
    assert_eq!(
        effective_builtin("python", "shipped", &blank).text,
        "shipped"
    );
}

#[test]
fn builtin_descriptions_are_cleaned_like_the_builtin_route() {
    assert_eq!(
        clean_builtin_text("```bash\nls -la\n```\n- Do a thing:  now"),
        "Do a thing: now"
    );
    assert_eq!(
        clean_builtin_text("— First line\n\nsecond line"),
        "First line second line"
    );
    assert_eq!(
        clean_builtin_text("x".repeat(500).as_str()).chars().count(),
        240
    );
}

// ─── T1510 — static route before the catch-all ───────────────────────────────

#[test]
fn audit_status_is_declared_before_the_dynamic_skill_id_route() {
    let order = route_order();
    assert_eq!(order, SKILL_ROUTE_ORDER);
    let status = order
        .iter()
        .position(|route| *route == SkillRoute::AuditAllStatus)
        .expect("status route");
    let by_id = order
        .iter()
        .position(|route| *route == SkillRoute::ByIdGet)
        .expect("id route");
    assert!(
        status < by_id,
        "/audit-all/status must resolve before /{{skill_id}}"
    );

    let last_static = order
        .iter()
        .position(|route| matches!(route, SkillRoute::AuditAllCancel))
        .expect("last static route");
    let first_dynamic = order
        .iter()
        .position(|route| matches!(route, SkillRoute::Invoke))
        .expect("first dynamic route");
    assert!(last_static < first_dynamic);
}

#[test]
fn resolving_audit_status_does_not_fall_through_to_skill_id() {
    assert_eq!(
        resolve_route("GET", "/audit-all/status"),
        Some(SkillRoute::AuditAllStatus)
    );
    assert_eq!(resolve_route("GET", "/deploy"), Some(SkillRoute::ByIdGet));
    assert_eq!(
        resolve_route("GET", "/builtin"),
        Some(SkillRoute::BuiltinList)
    );
    assert_eq!(
        resolve_route("POST", "/audit-all/cancel"),
        Some(SkillRoute::AuditAllCancel)
    );
    assert_eq!(
        resolve_route("POST", "/deploy/invoke"),
        Some(SkillRoute::Invoke)
    );
    assert_eq!(resolve_route("PATCH", "/audit-all/status"), None);
}

// ─── T1511 — mid-loop toolset unlock ─────────────────────────────────────────

#[test]
fn viewing_a_skill_unlocks_only_known_missing_toolsets() {
    let entry = Skill {
        name: "code-nav".to_owned(),
        requires_toolsets: vec!["grep".to_owned(), "python".to_owned(), "bogus".to_owned()],
        ..Skill::default()
    };
    let known = BTreeSet::from(["grep".to_owned(), "python".to_owned(), "glob".to_owned()]);
    let relevant = BTreeSet::from(["python".to_owned()]);
    let args = r#"{"action":"view","name":"code-nav"}"#;

    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            args,
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Unlock(ToolsetUnlock {
            tools: BTreeSet::from(["grep".to_owned()]),
        })
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            r#"{"action":"view_ref","name":"code-nav"}"#,
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Unlock(ToolsetUnlock {
            tools: BTreeSet::from(["grep".to_owned()]),
        })
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            args,
            std::slice::from_ref(&entry),
            &known,
            &known
        ),
        UnlockDecision::NoNewTools
    );
}

#[test]
fn unlock_refuses_ineligible_tool_results() {
    let entry = Skill {
        name: "code-nav".to_owned(),
        requires_toolsets: vec!["grep".to_owned()],
        ..Skill::default()
    };
    let known = BTreeSet::from(["grep".to_owned()]);
    let relevant = BTreeSet::new();
    let args = r#"{"action":"view","name":"code-nav"}"#;

    assert_eq!(
        mid_loop_unlock(
            "web_search",
            false,
            args,
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Ineligible
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            true,
            args,
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Ineligible
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            "not json",
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Ineligible
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            r#"{"action":"delete","name":"code-nav"}"#,
            std::slice::from_ref(&entry),
            &known,
            &relevant
        ),
        UnlockDecision::Ineligible
    );
    assert_eq!(
        mid_loop_unlock(
            "manage_skills",
            false,
            r#"{"action":"view","name":"unknown"}"#,
            &[entry],
            &known,
            &relevant
        ),
        UnlockDecision::Ineligible
    );
}

#[test]
fn preloop_unlock_uses_retrieved_skills_only() {
    let entry = Skill {
        name: "deploy".to_owned(),
        description: "deploy kubernetes cluster".to_owned(),
        requires_toolsets: vec!["grep".to_owned(), "bogus".to_owned()],
        ..Skill::default()
    };
    let known = BTreeSet::from(["grep".to_owned()]);
    assert_eq!(
        preloop_unlock(
            "deploy kubernetes cluster",
            &[entry],
            &known,
            &BTreeSet::new()
        ),
        ToolsetUnlock {
            tools: BTreeSet::from(["grep".to_owned()])
        }
    );
}

// ─── T1512 — 59 commands, two alias levels, legacy aliases, setup ─────────────

const EXPECTED_COMMANDS: &[&str] = &[
    "chats",
    "toggle",
    "workspace",
    "memory",
    "skills",
    "reload-skills",
    "rag",
    "todo",
    "event",
    "setup",
    "demo",
    "tour-compare",
    "tour-cookbook",
    "tour-research",
    "tour-library",
    "tour-theme",
    "tour-settings",
    "tour-gallery",
    "tour-brain",
    "tour-task-1",
    "tour-task-2",
    "prompt",
    "theme",
    "settings",
    "open",
    "cookbook",
    "email",
    "notes",
    "tasks",
    "brain",
    "library",
    "gallery",
    "research",
    "compare",
    "mcp",
    "model",
    "models",
    "search",
    "find",
    "stats",
    "usage",
    "compact",
    "sh",
    "shortcuts",
    "help",
    "note",
    "flip",
    "roll",
    "8ball",
    "fortune",
    "odyssey",
    "ascii",
    "matrix",
    "cowsay",
    "wisdom",
    "uptime",
    "ping",
    "probe",
    "color",
];

#[test]
fn there_are_exactly_59_top_level_commands() {
    assert_eq!(TOP_LEVEL_COMMANDS.len(), 59);
    assert_eq!(
        TOP_LEVEL_COMMANDS
            .iter()
            .map(|command| command.name)
            .collect::<Vec<_>>(),
        EXPECTED_COMMANDS
    );
}

#[test]
fn hidden_easter_eggs_resolve_but_are_not_autocompleted() {
    // All twelve trailing Python easter eggs are dispatchable under their
    // canonical name or an alias, yet stay out of the popup.
    for (input, name) in [
        ("/roll d20", "roll"),
        ("/dice d20", "roll"),
        ("/8ball will it work", "8ball"),
        ("/cookie", "fortune"),
        ("/homer", "odyssey"),
        ("/banner hi", "ascii"),
        ("/matrix", "matrix"),
        ("/moo", "cowsay"),
        ("/inspire", "wisdom"),
        ("/uptime", "uptime"),
        ("/ping", "ping"),
        ("/test-models", "probe"),
        ("/colour", "color"),
    ] {
        let SlashResolution::Command { command, .. } = resolve_slash_command(input, &[]) else {
            unreachable!("{input} must resolve");
        };
        assert_eq!(command.name, name, "{input}");
        assert!(command.hidden, "{input}");
    }
    let tokens = autocomplete_entries()
        .into_iter()
        .map(|entry| entry.token)
        .collect::<Vec<_>>();
    for name in [
        "roll", "8ball", "fortune", "odyssey", "ascii", "matrix", "cowsay", "wisdom", "uptime",
        "ping", "probe", "color",
    ] {
        assert!(
            !tokens.contains(&format!("/{name}")),
            "hidden easter egg /{name} leaked into autocomplete"
        );
    }
}

#[test]
fn aliases_resolve_at_both_levels() {
    let SlashResolution::Command {
        command,
        subcommand,
        ..
    } = resolve_slash_command("/s create new-chat", &[])
    else {
        unreachable!("top-level alias must resolve");
    };
    assert_eq!(command.name, "chats");
    assert_eq!(subcommand.map(|sub| sub.name), Some("new"));

    let SlashResolution::Command {
        command,
        subcommand,
        args,
        ..
    } = resolve_slash_command("/chats mkdir second", &[])
    else {
        unreachable!("second-level alias must resolve");
    };
    assert_eq!(command.name, "chats");
    assert_eq!(subcommand.map(|sub| sub.name), Some("new"));
    assert_eq!(args, ["second"]);

    let SlashResolution::Command { command, .. } = resolve_slash_command("/ws", &[]) else {
        unreachable!("alias must resolve");
    };
    assert_eq!(
        command.name, "search",
        "later declarations win alias collisions"
    );
}

#[test]
fn legacy_aliases_keep_the_old_flat_commands_working() {
    let cases: &[(&str, &str, Option<&str>)] = &[
        ("/new", "chats", Some("new")),
        ("/rm", "chats", Some("delete")),
        ("/forget", "memory", Some("delete")),
        ("/status", "toggle", Some("_show")),
        ("/star", "chats", Some("favorite")),
    ];
    for (input, parent, sub) in cases {
        let SlashResolution::Command {
            command,
            subcommand,
            ..
        } = resolve_slash_command(input, &[])
        else {
            unreachable!("{input} must resolve");
        };
        assert_eq!(command.name, *parent, "{input}");
        assert_eq!(subcommand.map(|found| found.name), *sub, "{input}");
    }
    assert!(
        LEGACY_ALIASES
            .iter()
            .any(|alias: &LegacyAlias| alias.alias == "mkdir")
    );
}

#[test]
fn setup_wizard_routes_providers_endpoints_and_modes() {
    use odysseus_services::skills_more::SetupWizardStep;

    assert_eq!(
        setup_wizard_step("grok", &["sk-key".to_owned()]),
        SetupWizardStep::ApiKey {
            provider: "xai".to_owned(),
            credential: "sk-key".to_owned()
        }
    );
    assert_eq!(
        setup_wizard_step("chatgpt-sub", &[]),
        SetupWizardStep::DeviceAuth {
            provider: "chatgpt-subscription"
        }
    );
    assert_eq!(
        setup_wizard_step("copilot", &[]),
        SetupWizardStep::DeviceAuth {
            provider: "copilot"
        }
    );
    assert_eq!(
        setup_wizard_step("local", &["http://localhost:8000/v1".to_owned()]),
        SetupWizardStep::LocalEndpoint {
            url: "http://localhost:8000/v1".to_owned()
        }
    );
    assert_eq!(
        setup_wizard_step("themes", &[]),
        SetupWizardStep::Mode { mode: "theme" }
    );
    assert_eq!(setup_wizard_step("", &[]), SetupWizardStep::Guide);

    let setup = TOP_LEVEL_COMMANDS
        .iter()
        .find(|command| command.name == "setup")
        .expect("setup command");
    let subs = setup.subs.iter().map(|sub| sub.name).collect::<Vec<_>>();
    assert_eq!(
        subs,
        [
            "deepseek",
            "openai",
            "anthropic",
            "openrouter",
            "groq",
            "gemini",
            "xai",
            "ollama",
            "copilot",
            "chatgpt-subscription",
            "local",
            "endpoint",
        ]
    );
    assert_eq!(SETUP_API_PROVIDERS.len(), 11);
    assert!(SETUP_DEVICE_AUTH_PROVIDERS.contains(&DeviceAuthProvider {
        key: "copilot",
        name: "GitHub Copilot",
        aliases: &["github"],
    }));
}

#[test]
fn dispatch_precedence_and_help_flag_match_the_js_dispatcher() {
    let skills = ["my-skill"];

    let SlashResolution::Command {
        command,
        wants_help,
        ..
    } = resolve_slash_command("/settings --help", &skills)
    else {
        unreachable!("command must win");
    };
    assert_eq!(command.name, "settings");
    assert!(wants_help);

    let SlashResolution::Skill { name, request } =
        resolve_slash_command("/my-skill do it", &skills)
    else {
        unreachable!("skill invocation must be tried after commands");
    };
    assert_eq!(name, "my-skill");
    assert_eq!(request, "do it");

    let SlashResolution::Fuzzy { suggestions } = resolve_slash_command("/togle", &skills) else {
        unreachable!("typo must produce suggestions");
    };
    assert!(suggestions.contains(&"toggle"));
    assert_eq!(
        resolve_slash_command("/zzzzzzzzzzzz", &skills),
        SlashResolution::Unknown
    );
}

// ─── T1513 — autocomplete ────────────────────────────────────────────────────

#[test]
fn autocomplete_flattens_commands_and_skips_hidden_easter_eggs() {
    let entries = autocomplete_entries();
    let tokens = entries
        .iter()
        .map(|entry| entry.token.as_str())
        .collect::<Vec<_>>();
    assert!(tokens.contains(&"/chats new"));
    assert!(tokens.contains(&"/setup deepseek"));
    assert!(tokens.contains(&"/setup"));
    assert!(tokens.contains(&"/new"), "promoted legacy alias");
    assert!(
        !tokens.contains(&"/toggle web"),
        "hidden groups are excluded"
    );
    assert!(
        AUTOCOMPLETE_EXCLUDED
            .iter()
            .all(|name| !tokens.contains(&format!("/{name}").as_str()))
    );
}

#[test]
fn an_exact_group_query_expands_children_before_the_parent_row() {
    let entries = autocomplete_entries();
    let rows = autocomplete("/setup", &entries);
    assert_eq!(
        rows.len(),
        13,
        "12 provider rows plus the group row fit in 14"
    );
    assert!(
        rows[..12]
            .iter()
            .all(|row| row.token.starts_with("/setup "))
    );
    assert_eq!(rows[12].token, "/setup");
    assert_eq!(rows[0].token, "/setup deepseek");
}

#[test]
fn group_expansion_is_capped_at_fourteen_rows() {
    let mut entries = autocomplete_entries();
    merge_autocomplete_skills(
        &mut entries,
        (0..20).map(|index| AutocompleteEntry {
            token: format!("/setup extra{index}"),
            aliases: Vec::new(),
            category: "Skills".to_owned(),
            help: "extra skill".to_owned(),
            usage: format!("/setup extra{index} <request>"),
        }),
    );
    let rows = autocomplete("/SETUP", &entries);
    assert_eq!(rows.len(), MAX_VISIBLE);
    assert!(
        rows.iter()
            .all(|row| row.token.to_ascii_lowercase().starts_with("/setup "))
    );
}

#[test]
fn prefix_alias_and_substring_scores_are_stable() {
    let entries = autocomplete_entries();
    assert_eq!(autocomplete("/web", &entries)[0].token, "/web");
    assert_eq!(autocomplete("/new", &entries)[0].token, "/new");
    assert!(
        autocomplete("/chats", &entries)
            .iter()
            .any(|row| row.token == "/chats new")
    );
    assert_eq!(autocomplete("/zzzzzzzzzz", &entries), Vec::new());
    assert_eq!(autocomplete("no slash", &entries), Vec::new());
    assert_eq!(autocomplete("/with\nnewline", &entries), Vec::new());
    assert_eq!(autocomplete("/", &entries).len(), MAX_VISIBLE);
}

#[test]
fn skill_entries_merge_without_duplicating_existing_tokens() {
    let mut entries = autocomplete_entries();
    let before = entries.len();
    merge_autocomplete_skills(
        &mut entries,
        [
            AutocompleteEntry {
                token: "/settings".to_owned(),
                aliases: Vec::new(),
                category: "Skills".to_owned(),
                help: "duplicate".to_owned(),
                usage: "/settings".to_owned(),
            },
            AutocompleteEntry {
                token: "/my-skill".to_owned(),
                aliases: Vec::new(),
                category: "Skills / general".to_owned(),
                help: "Run skill".to_owned(),
                usage: "/my-skill <request>".to_owned(),
            },
        ],
    );
    assert_eq!(entries.len(), before + 1);
    assert!(
        autocomplete("/my-skill", &entries)
            .iter()
            .any(|row| row.token == "/my-skill")
    );
}

#[test]
fn unused_final_decision_shape_remains_explicit() {
    let decision = FinalDecision {
        status: FinalStatus::Published,
        change: StatusChange::PromoteToPublished,
        confidence: 0.95,
        verdict: Verdict::Pass,
    };
    let fixes = nightly_fixes("deploy", decision, None, None);
    assert_eq!(fixes.len(), 2);
    assert!(exhaustive_non_destructive(&fixes));
}
