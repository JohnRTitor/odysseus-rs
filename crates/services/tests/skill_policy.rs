//! Behavioural tests for the pure skill policies in
//! `odysseus_services::skill_policy`.
//!
//! No test reads a clock, opens a socket or touches the filesystem. The
//! mutation-critical cases are written so that a stubbed policy fails them:
//! frontmatter errors must be total, every failed-test path must be advisory,
//! and every import cap is checked exactly at its boundary.

use std::fmt::Write;

use odysseus_services::{
    skill_policy::{
        AddDecision, AdvisoryOutcome, AuditPolicy, AuditRun, Body, Cancellation,
        EXHAUSTED_CONFIDENCE, FinalStatus, HostClass, ImportError, JudgeReport, MAX_FILE_BYTES,
        MAX_FILES, MAX_TOTAL_BYTES, Necessity, PASS_CONFIDENCE, RewriteEffect,
        SELF_EDIT_PASS_CONFIDENCE, Skill, SkillFormatError, SkillSource, SkillStatus, StatusChange,
        StatusEffect, TEACHER_PASS_CONFIDENCE, Transition, UsageEntry, UsageSidecar, Verdict,
        add_decision, advisory_outcome, assert_github_url, check_file_bytes, classify_host,
        clip_transcript, emit_body, index_visible, is_text_file, parse_body, parse_frontmatter,
        parse_verdict, pick_skill_md, safe_relpath, search, slugify, unique_name, usage_key,
        validate_bundle, visible_to_owner,
    },
    skills::search_relevant_skills,
};

fn skill(name: &str) -> Skill {
    Skill {
        name: name.to_owned(),
        ..Skill::default()
    }
}

fn all_verdicts() -> [Verdict; 5] {
    [
        Verdict::Pass,
        Verdict::NeedsWork,
        Verdict::Fail,
        Verdict::Inconclusive,
        Verdict::Unknown,
    ]
}

// ─── T1500 — SKILL.md format and _usage.json ─────────────────────────────────

#[test]
fn slugify_collapses_runs_and_caps_at_sixty() {
    assert_eq!(slugify("  Hello, World!  ", "skill"), "hello-world");
    assert_eq!(slugify("a---b_c", "skill"), "a-b-c");
    assert_eq!(slugify("!!!", "fallback"), "fallback");
    let long = "a".repeat(100);
    assert_eq!(slugify(&long, "skill").len(), 60);
    assert_eq!(slugify("-&-&-", "skill"), "skill");
}

#[test]
fn frontmatter_scalars_cover_the_python_subset() {
    let (entries, body) = parse_frontmatter(
        "---\nname: demo\nversion: 1.0.0\nconfidence: 0.8\npublished: true\nmissing: null\ntags: [git, \"github\", 2]\n---\n\ntext",
    )
    .expect("well-formed frontmatter");
    assert_eq!(body, "text");
    assert_eq!(entries.len(), 6);
    assert_eq!(entries[2].1.to_f64_or(0.0), 0.8);
    assert_eq!(
        entries[3].1,
        odysseus_services::skill_policy::Scalar::Bool(true)
    );
    assert_eq!(entries[4].1, odysseus_services::skill_policy::Scalar::Null);
    assert_eq!(entries[5].1.as_list().len(), 3);

    let (block, _) = parse_frontmatter("---\ntags:\n  - git\n  - github\n---\n")
        .expect("block list frontmatter");
    assert_eq!(block[0].1.as_list().len(), 2);
}

#[test]
fn quoted_frontmatter_round_trips_unicode_and_line_separators() {
    let descriptions = [
        "Einstiegs- und Prüfungslinie für AGB, Datenschutz",
        "スキル: テスト用の説明",
        "Use the \"grep\" tool, then summarise",
        "before\u{0085}after, x",
        "before\u{2028}after, x",
        "before\u{2029}after, x",
    ];
    for description in descriptions {
        let mut original = skill("demo");
        original.description = description.to_owned();
        let markdown = original.to_markdown();
        let parsed = Skill::from_markdown(&markdown).expect("emitted markdown must parse");
        assert_eq!(parsed.description, description, "round trip failed");

        // Five cycles must not double any backslash, as in issue #5210.
        let mut current = parsed;
        for _ in 0..5 {
            current = Skill::from_markdown(&current.to_markdown()).expect("stable round trip");
        }
        assert_eq!(current.description, description);
    }
    let markdown = skill("demo").to_markdown();
    assert!(markdown.contains("name: demo"));
    assert!(
        !markdown.contains("created:"),
        "empty fields must not be emitted"
    );
}

#[test]
fn malformed_frontmatter_fails_closed() {
    let bad = [
        "just text without a fence",
        "---\nname: demo\nno closing fence",
        "---\nname: demo\nname: other\n---\n",
        "---\nname: demo\nbroken line\n---\n",
        "---\nname: demo\n- orphan\n---\n",
        "---\nname: demo\ntags: [a, b\n---\n",
        "---\nname: demo\ndescription: \"unterminated\n---\n",
        "---\nname: demo\ntags:\n  - [unterminated\n---\n",
        "---\ndescription: \n---\n",
    ];
    for document in bad {
        assert!(
            Skill::from_markdown(document).is_err(),
            "malformed document was partly accepted: {document:?}"
        );
    }
    // A good document with a deliberately broken extra line must not yield a
    // partial skill: no name, no body, no fields at all.
    let partial = "---\nname: demo\ndescription: fine\ngarbage: [oops\n---\n\n## Procedure\n1. x\n";
    assert_eq!(
        Skill::from_markdown(partial),
        Err(SkillFormatError::MalformedScalar("[oops".to_owned()))
    );
}

#[test]
fn body_sections_parse_and_emit() {
    let body = parse_body(
        "Intro paragraph.\n\n## When to Use\nWhen emailing a client.\n\n## Steps\n1. Draft\n2. Review\n\n## Pitfalls\n- Tone\n\n## Verification\n- Sent?\n\n## Notes\nfree form",
    );
    assert_eq!(body.when_to_use, "When emailing a client.");
    assert_eq!(body.procedure, ["Draft", "Review"]);
    assert_eq!(body.pitfalls, ["Tone"]);
    assert_eq!(body.verification, ["Sent?"]);
    assert!(body.body_extra.contains("Intro paragraph."));
    assert!(body.body_extra.contains("free form"));

    let emitted = emit_body(&Body {
        when_to_use: "  x  ".to_owned(),
        procedure: vec!["one".to_owned(), "two".to_owned()],
        pitfalls: vec!["p".to_owned()],
        verification: Vec::new(),
        body_extra: "tail".to_owned(),
    });
    assert!(emitted.starts_with("## When to Use\n\nx\n\n## Procedure\n\n1. one\n2. two"));
    assert!(emitted.contains("## Pitfalls\n\n- p"));
    assert!(!emitted.contains("Verification"));
    assert_eq!(parse_body(&emitted).procedure, ["one", "two"]);
}

#[test]
fn usage_sidecar_keys_entries_and_rejects_bad_json() {
    assert_eq!(usage_key("demo", None), "demo");
    assert_eq!(usage_key("demo", Some("alice")), "alice::demo");
    assert_eq!(usage_key("demo", Some("")), "demo");

    let mut sidecar = UsageSidecar::default();
    sidecar.set_entry(
        "demo",
        Some("alice"),
        UsageEntry {
            uses: 3,
            last_used: Some(1_700_000_000),
            audit_verdict: Some(Verdict::Fail),
            audit_by_teacher: false,
            audit_worker_model: Some("worker".to_owned()),
            audit_teacher_model: None,
            audited_at: Some(1_700_000_001.5),
            necessity: Some(Necessity {
                necessary: false,
                redundant_with: vec!["other".to_owned()],
                reason: "duplicate".to_owned(),
            }),
        },
    );
    let json = sidecar.to_json();
    let reparsed = UsageSidecar::parse(&json).expect("emitted sidecar must parse");
    assert_eq!(reparsed, sidecar);
    assert_eq!(reparsed.entry("demo", Some("alice")).unwrap().uses, 3);
    assert!(reparsed.entry("demo", None).is_none(), "owner scoping");

    for malformed in ["{", "[]", "{\"a\": 3}", "{\"a\": {\"uses\": \"three\"}}"] {
        assert!(
            UsageSidecar::parse(malformed).is_err(),
            "accepted malformed sidecar: {malformed}"
        );
    }
    let legacy = UsageSidecar::parse("{\"demo\": {\"uses\": 2, \"audit_verdict\": \"pass\"}}")
        .expect("sparse sidecar entry");
    assert_eq!(legacy.entry("demo", None).unwrap().uses, 2);
    assert_eq!(
        legacy.entry("demo", None).unwrap().audit_verdict,
        Some(Verdict::Pass)
    );
}

#[test]
fn verdict_spellings_are_total() {
    for (raw, expected) in [
        ("pass", Verdict::Pass),
        ("NEEDS_WORK", Verdict::NeedsWork),
        ("fail", Verdict::Fail),
        (" inconclusive ", Verdict::Inconclusive),
        ("unknown", Verdict::Unknown),
    ] {
        assert_eq!(parse_verdict(raw), Some(expected));
    }
    assert_eq!(parse_verdict("nonsense"), None);
}

// ─── T1502 — CRUD, indexing and search decisions ─────────────────────────────

#[test]
fn unique_name_suffixes_from_two() {
    assert_eq!(unique_name("demo", &[]), "demo");
    assert_eq!(unique_name("demo", &["demo"]), "demo-2");
    assert_eq!(unique_name("demo", &["demo", "demo-2"]), "demo-3");
    assert_eq!(unique_name("demo", &["other"]), "demo");
}

#[test]
fn near_duplicate_guard_skips_only_learned_skills() {
    let mut existing = skill("draft-emails");
    existing.description = "draft emails quickly".to_owned();
    existing.body.when_to_use = "compose email".to_owned();
    let skills = [existing];
    let text = "draft-emails";
    let learned = add_decision(
        text,
        "draft emails quickly",
        "compose email",
        &[],
        "learned",
        &skills,
    );
    assert_eq!(
        learned,
        AddDecision::Duplicate {
            original: "draft-emails".to_owned()
        }
    );
    let user = add_decision(
        text,
        "draft emails quickly",
        "compose email",
        &[],
        "user",
        &skills,
    );
    assert_eq!(
        user,
        AddDecision::Create {
            name: "draft-emails-2".to_owned()
        }
    );
    let unrelated = add_decision("star", "count stars", "", &[], "learned", &skills);
    assert!(matches!(unrelated, AddDecision::Create { .. }));
}

#[test]
fn owner_filter_is_strict() {
    assert!(visible_to_owner(None, None));
    assert!(visible_to_owner(Some("alice"), Some("alice")));
    assert!(!visible_to_owner(Some("alice"), Some("bob")));
    assert!(
        !visible_to_owner(None, Some("bob")),
        "ownerless skills are hidden"
    );
}

#[test]
fn index_gate_honours_status_platform_and_toolsets() {
    let mut published = skill("demo");
    published.status = SkillStatus::Published;
    assert!(index_visible(&published, None, None));

    let mut draft = skill("draft");
    assert!(!index_visible(&draft, None, None));
    draft.source = SkillSource::TeacherEscalation;
    assert!(
        index_visible(&draft, None, None),
        "teacher drafts are injected"
    );

    published.platforms = vec!["linux".to_owned()];
    assert!(index_visible(&published, Some("linux"), None));
    assert!(!index_visible(&published, Some("macos"), None));
    assert!(
        index_visible(&published, None, None),
        "unknown platform does not gate"
    );

    published.platforms.clear();
    published.requires_toolsets = vec!["git".to_owned()];
    assert!(!index_visible(&published, None, Some(&[])));
    assert!(index_visible(&published, None, Some(&["git".to_owned()])));
    published.requires_toolsets.clear();
    published.fallback_for_toolsets = vec!["git".to_owned()];
    assert!(index_visible(&published, None, Some(&[])));
    assert!(!index_visible(&published, None, Some(&["git".to_owned()])));
}

#[test]
fn search_delegates_to_the_existing_scoring_primitive() {
    let mut matching = skill("email drafts");
    matching.description = "draft emails quickly".to_owned();
    matching.tags = vec!["email".to_owned()];
    matching.status = SkillStatus::Published;
    matching.uses = 3;
    let unrelated = skill("star count");
    let skills = [unrelated, matching.clone()];

    let found = search("email draft", &skills, 0.3, 5, 0.0);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].name, "email drafts");

    let views = skills.iter().map(Skill::search_view).collect::<Vec<_>>();
    let expected = search_relevant_skills("email draft", &views, 0.3, 5, 0.0);
    assert_eq!(expected.len(), found.len());
    assert_eq!(found[0].name, expected[0].name);
    assert_eq!(
        search("email draft", &skills, 9.0, 5, 0.0),
        Vec::<&Skill>::new()
    );
    assert_eq!(search("   ", &skills, 0.0, 5, 0.0), Vec::<&Skill>::new());
}

// ─── T1504 / T1515 — advisory verdicts ───────────────────────────────────────

#[test]
fn judge_report_scans_all_json_objects_and_strips_thinking() {
    let raw = "<think>partial reasoning with {bad json</think>\n\
        {\"tool\": \"grep\", \"verdict\": \"pass\"}\n\
        {\"verdict\": \"fail\", \"confidence\": 2.5, \"summary\": \"broken steps\", \
         \"issues\": [\"missing tool\", \"\", \"too vague\"],}";
    let report = JudgeReport::parse(raw).expect("last balanced object wins");
    assert_eq!(report.verdict, Verdict::Fail);
    assert_eq!(report.confidence, 1.0, "confidence is clamped");
    assert_eq!(report.summary, "broken steps");
    assert_eq!(report.issues, ["missing tool", "too vague"]);

    // Python drops everything from an unclosed <think> onward so stray braces
    // cannot poison extraction; no verdict survives, and the caller records an
    // advisory unknown.
    let truncated = JudgeReport::parse("<think>never closed {\"verdict\": \"pass\"");
    assert_eq!(truncated, None);
    assert_eq!(
        advisory_outcome(truncated.as_ref()).verdict,
        Verdict::Unknown
    );
}

#[test]
fn judge_report_falls_back_to_prose_and_clamps_unparseable_output() {
    let prose = JudgeReport::parse("The reviewer said Verdict: needs_work after the run.")
        .expect("prose fallback");
    assert_eq!(prose.verdict, Verdict::NeedsWork);
    assert_eq!(prose.confidence, 0.0);

    let nonsense = JudgeReport::parse("no verdict here at all");
    assert_eq!(nonsense, None);
    assert_eq!(
        advisory_outcome(nonsense.as_ref()),
        AdvisoryOutcome::from_verdict(Verdict::Unknown)
    );
}

#[test]
fn transcript_clip_keeps_head_and_tail() {
    let text = (0..100).fold(String::new(), |mut text, index| {
        let _ = writeln!(text, "line-{index}");
        text
    });
    let clipped = clip_transcript(&text, 40);
    assert!(clipped.contains("line-0"));
    assert!(clipped.contains("line-99"));
    assert!(clipped.contains("transcript trimmed"));
    assert_eq!(clip_transcript("   ", 40), "(no output produced)");
}

#[test]
fn a_skill_test_failure_never_deletes_or_demotes() {
    for verdict in all_verdicts() {
        let outcome = AdvisoryOutcome::from_verdict(verdict);
        assert_eq!(outcome.verdict, verdict);
        // The advisory type exposes no status field and no delete operation;
        // these two accessors are the only effects it can produce.
        assert_eq!(outcome.status_effect(), StatusEffect::Unchanged);
        assert_eq!(outcome.rewrite_effect(), RewriteEffect::None);
        // Exhaustive match proves the effect enums have no other variants.
        match outcome.status_effect() {
            StatusEffect::Unchanged => {}
        }
        match outcome.rewrite_effect() {
            RewriteEffect::None => {}
        }
    }
    let failed = AdvisoryOutcome::from_verdict(Verdict::Fail);
    assert_eq!(failed.confidence, Some(0.4));
    assert_eq!(
        AdvisoryOutcome::from_verdict(Verdict::Inconclusive).confidence,
        None
    );
    assert_eq!(
        AdvisoryOutcome::from_verdict(Verdict::Unknown).confidence,
        None
    );

    // Even a judge that calls it a hard failure stays advisory, and an
    // unparseable judge response cannot invent a destructive effect.
    let report = JudgeReport::parse("{\"verdict\": \"fail\", \"issues\": [\"bad\"]}")
        .expect("parsed failure");
    assert_eq!(
        advisory_outcome(Some(&report)).status_effect(),
        StatusEffect::Unchanged
    );
    assert_eq!(advisory_outcome(None).rewrite_effect(), RewriteEffect::None);
}

// ─── T1506 — audit state machine ─────────────────────────────────────────────

#[test]
fn a_failed_test_only_opens_self_edit() {
    let run = AuditRun::start("demo", SkillStatus::Published, 0.9);
    let Transition::Continue(next) = run.after_test(Verdict::Fail, Cancellation::Active) else {
        unreachable!("a failing test must not finalise the skill");
    };
    assert_eq!(next.name(), "demo");
    assert_eq!(next.verdict(), Verdict::Fail);
    assert_eq!(*next.status(), SkillStatus::Published);
    assert_eq!(
        next.confidence(),
        0.9,
        "a failed test does not change confidence"
    );
    // `finalize` exists only on AuditRun<Complete>, so this phase cannot
    // produce a status decision at all.
}

#[test]
fn clean_audit_pass_publishes_at_the_policy_threshold() {
    let run = AuditRun::start("demo", SkillStatus::Draft, 0.5);
    let Transition::Finish(done) = run.after_test(Verdict::Pass, Cancellation::Active) else {
        unreachable!("a pass finishes the pipeline");
    };
    assert_eq!(done.confidence(), PASS_CONFIDENCE);
    assert!(!done.exhausted());
    let decision = done.finalize(AuditPolicy::default(), None);
    assert_eq!(decision.status, FinalStatus::Published);
    assert_eq!(decision.change, StatusChange::PromoteToPublished);
    assert_eq!(decision.confidence, PASS_CONFIDENCE);
}

#[test]
fn self_edit_and_teacher_passes_keep_their_confidence_ladder() {
    let run = AuditRun::start("demo", SkillStatus::Draft, 0.5);
    let Transition::Continue(waiting) = run.after_test(Verdict::Fail, Cancellation::Active) else {
        unreachable!("expected self-edit phase");
    };
    let Transition::Finish(done) =
        waiting.after_self_edit(Some(Verdict::Pass), true, Cancellation::Active)
    else {
        unreachable!("self-edit pass finishes");
    };
    assert_eq!(done.confidence(), SELF_EDIT_PASS_CONFIDENCE);
    assert_eq!(
        done.finalize(AuditPolicy::default(), None).status,
        FinalStatus::Published
    );

    let run = AuditRun::start("demo", SkillStatus::Draft, 0.5);
    let Transition::Continue(waiting) = run.after_test(Verdict::Fail, Cancellation::Active) else {
        unreachable!("expected self-edit phase");
    };
    let Transition::Continue(teacher) =
        waiting.after_self_edit(Some(Verdict::Fail), true, Cancellation::Active)
    else {
        unreachable!("expected teacher phase");
    };
    let Transition::Finish(done) =
        teacher.after_teacher(true, Some(Verdict::Pass), Cancellation::Active)
    else {
        unreachable!("teacher retry pass finishes");
    };
    assert_eq!(done.confidence(), TEACHER_PASS_CONFIDENCE);
    // skills_routes.py:1015-1021 passes 0.8 to _audit_finalize_status, which
    // is below the default 0.85 threshold: the teacher's fix is recorded but
    // the skill is finalised to draft for manual review.
    let decision = done.finalize(AuditPolicy::default(), None);
    assert_eq!(decision.status, FinalStatus::Draft);
    assert_eq!(
        decision.change,
        StatusChange::Unchanged,
        "the skill was already a draft"
    );
    assert_eq!(decision.verdict, Verdict::Pass);

    let run = AuditRun::start("demo", SkillStatus::Draft, 0.5);
    let Transition::Continue(waiting) = run.after_test(Verdict::Fail, Cancellation::Active) else {
        unreachable!("expected self-edit phase");
    };
    let Transition::Continue(teacher) =
        waiting.after_self_edit(Some(Verdict::Fail), true, Cancellation::Active)
    else {
        unreachable!("expected teacher phase");
    };
    let Transition::Finish(done) =
        teacher.after_teacher(true, Some(Verdict::Pass), Cancellation::Active)
    else {
        unreachable!("teacher retry pass finishes");
    };
    let lenient = AuditPolicy {
        auto_publish: true,
        min_confidence: 0.8,
    };
    assert_eq!(done.finalize(lenient, None).status, FinalStatus::Published);
}

#[test]
fn demotion_requires_the_full_pipeline_to_be_exhausted() {
    let run = AuditRun::start("demo", SkillStatus::Published, 0.95);
    let Transition::Continue(waiting) = run.after_test(Verdict::Fail, Cancellation::Active) else {
        unreachable!("expected self-edit phase");
    };
    let Transition::Continue(teacher) =
        waiting.after_self_edit(Some(Verdict::NeedsWork), true, Cancellation::Active)
    else {
        unreachable!("expected teacher phase");
    };
    let Transition::Finish(done) = teacher.after_teacher(false, None, Cancellation::Active) else {
        unreachable!("exhausted audit finishes");
    };
    assert!(done.exhausted());
    assert_eq!(done.confidence(), EXHAUSTED_CONFIDENCE);
    let decision = done.finalize(AuditPolicy::default(), None);
    assert_eq!(decision.status, FinalStatus::Draft);
    assert_eq!(decision.change, StatusChange::DemoteToDraft);

    // Exhaustive match: deletion is not representable in the final status.
    match decision.status {
        FinalStatus::Published | FinalStatus::Draft => {}
    }
}

#[test]
fn cancellation_stops_before_any_effect() {
    let pending = AuditRun::start("demo", SkillStatus::Published, 0.9);
    assert!(matches!(
        pending.after_test(Verdict::Fail, Cancellation::Requested),
        Transition::Cancelled
    ));

    let pending = AuditRun::start("demo", SkillStatus::Published, 0.9);
    let Transition::Continue(waiting) = pending.after_test(Verdict::Fail, Cancellation::Active)
    else {
        unreachable!("expected self-edit phase");
    };
    assert!(matches!(
        waiting.after_self_edit(Some(Verdict::Pass), true, Cancellation::Requested),
        Transition::Cancelled
    ));

    let pending = AuditRun::start("demo", SkillStatus::Published, 0.9);
    let Transition::Continue(waiting) = pending.after_test(Verdict::Fail, Cancellation::Active)
    else {
        unreachable!("expected self-edit phase");
    };
    let Transition::Continue(teacher) =
        waiting.after_self_edit(Some(Verdict::Fail), true, Cancellation::Active)
    else {
        unreachable!("expected teacher phase");
    };
    assert_eq!(
        *teacher.status(),
        SkillStatus::Published,
        "cancelled run keeps status"
    );
    assert!(matches!(
        teacher.after_teacher(true, Some(Verdict::Pass), Cancellation::Requested),
        Transition::Cancelled
    ));
}

#[test]
fn necessity_and_policy_can_block_publication() {
    let run = AuditRun::start("demo", SkillStatus::Draft, 0.5);
    let Transition::Finish(done) = run.after_test(Verdict::Pass, Cancellation::Active) else {
        unreachable!("expected finish");
    };
    let unnecessary = Necessity {
        necessary: false,
        redundant_with: vec!["other".to_owned()],
        reason: "duplicate".to_owned(),
    };
    assert_eq!(
        done.finalize(AuditPolicy::default(), Some(&unnecessary))
            .status,
        FinalStatus::Draft
    );

    let run = AuditRun::start("demo", SkillStatus::Published, 0.9);
    let Transition::Finish(done) = run.after_test(Verdict::Pass, Cancellation::Active) else {
        unreachable!("expected finish");
    };
    let strict = AuditPolicy {
        auto_publish: false,
        min_confidence: 0.85,
    };
    assert_eq!(
        done.finalize(strict, None).change,
        StatusChange::DemoteToDraft,
        "_audit_finalize_status writes draft whenever policy is unmet"
    );
    let run = AuditRun::start("demo", SkillStatus::Draft, 0.9);
    let Transition::Finish(done) = run.after_test(Verdict::Pass, Cancellation::Active) else {
        unreachable!("expected finish");
    };
    assert_eq!(
        done.finalize(strict, None).change,
        StatusChange::Unchanged,
        "a draft stays a draft when auto-publish is disabled"
    );
    let run = AuditRun::start("demo", SkillStatus::Published, 0.9);
    let Transition::Finish(done) = run.after_test(Verdict::Pass, Cancellation::Active) else {
        unreachable!("expected finish");
    };
    let high_bar = AuditPolicy {
        auto_publish: true,
        min_confidence: 0.99,
    };
    assert_eq!(
        done.finalize(high_bar, None).change,
        StatusChange::DemoteToDraft
    );
}

// ─── T1516 — import caps, hosts and suffixes ──────────────────────────────────

#[test]
fn exact_import_caps_are_accepted() {
    assert_eq!(
        (MAX_FILES, MAX_FILE_BYTES, MAX_TOTAL_BYTES),
        (64, 400_000, 2_000_000)
    );
    let files = (0..MAX_FILES)
        .map(|index| {
            (
                format!("file{index}.md"),
                "x".repeat(MAX_TOTAL_BYTES / MAX_FILES),
            )
        })
        .collect::<Vec<_>>();
    let entries = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()));
    let stats = validate_bundle(entries).expect("cap boundary must be inclusive");
    assert_eq!(stats.files, MAX_FILES);
    assert_eq!(stats.bytes, MAX_TOTAL_BYTES);
    assert!(check_file_bytes("SKILL.md", MAX_FILE_BYTES).is_ok());
}

#[test]
fn import_refuses_more_than_sixty_four_files() {
    let files = (0..=MAX_FILES)
        .map(|index| (format!("f{index}.md"), "x".to_owned()))
        .collect::<Vec<_>>();
    let entries = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()));
    assert_eq!(
        validate_bundle(entries),
        Err(ImportError::TooManyFiles(MAX_FILES + 1))
    );
}

#[test]
fn import_refuses_more_than_two_megabytes() {
    // Six maximum-size files fit the per-file cap but exceed the bundle cap.
    let files = (0..6)
        .map(|index| (format!("f{index}.md"), "x".repeat(MAX_FILE_BYTES)))
        .collect::<Vec<_>>();
    let entries = files
        .iter()
        .map(|(path, text)| (path.as_str(), text.as_str()));
    assert_eq!(
        validate_bundle(entries),
        Err(ImportError::BundleTooLarge(2_400_000))
    );
}

#[test]
fn import_refuses_more_than_four_hundred_kilobytes_per_file() {
    let oversized = "x".repeat(MAX_FILE_BYTES + 1);
    assert_eq!(
        check_file_bytes("SKILL.md", oversized.len()),
        Err(ImportError::FileTooLarge {
            path: "SKILL.md".to_owned(),
            bytes: MAX_FILE_BYTES + 1,
        })
    );
    assert_eq!(
        validate_bundle([("SKILL.md", oversized.as_str())]),
        Err(ImportError::FileTooLarge {
            path: "SKILL.md".to_owned(),
            bytes: MAX_FILE_BYTES + 1,
        })
    );
}

#[test]
fn import_rejects_non_allowlisted_hosts_and_schemes() {
    for url in [
        "https://evil.example/owner/repo",
        "https://skills.sh.attacker.com/o/r",
        "https://github.com.attacker.com/o/r",
        "https://evilskills.sh/o/r",
        "http://127.0.0.1/o/r",
        "github.com:443/o/r", // schemeless GitHub is allowed (checked below)
    ] {
        let result = classify_host(url);
        if url.starts_with("github.com:443") {
            assert_eq!(result, Ok(HostClass::GitHub));
        } else {
            assert!(
                matches!(result, Err(ImportError::HostNotAllowed(_))),
                "{url}"
            );
            assert!(
                assert_github_url(url).is_err(),
                "{url} must never be fetched"
            );
        }
    }
    for url in [
        "ftp://github.com/o/r",
        "file:///etc/passwd",
        "javascript:alert(1)",
    ] {
        assert!(classify_host(url).is_err(), "accepted {url}");
        assert!(assert_github_url(url).is_err(), "accepted {url}");
    }
    for url in [
        "https://github.com/o/r",
        "https://www.github.com/o/r",
        "https://api.github.com/repos/o/r/contents",
        "https://raw.githubusercontent.com/o/r/main/SKILL.md",
        "HTTPS://GITHUB.COM/o/r",
    ] {
        assert_eq!(classify_host(url), Ok(HostClass::GitHub), "rejected {url}");
        assert!(assert_github_url(url).is_ok(), "rejected {url}");
    }
    for url in [
        "https://skills.sh/owner/skill",
        "https://www.skills.sh/owner/skill",
    ] {
        assert_eq!(classify_host(url), Ok(HostClass::SkillsSh));
        assert!(
            matches!(assert_github_url(url), Err(ImportError::HostNotAllowed(_))),
            "skills.sh must redirect to GitHub before fetching"
        );
    }
}

#[test]
fn import_rejects_bad_suffixes_and_unsafe_paths() {
    for name in ["SKILL.md", "notes.txt", "LICENSE", "readme.md", "a/b.json"] {
        assert!(is_text_file(name), "rejected allowlisted name {name}");
    }
    for name in ["payload.exe", "virus.sh.exe", "archive.zip", "SKILL.md.bak"] {
        assert!(!is_text_file(name), "accepted suffix {name}");
    }
    for path in [
        "../SKILL.md",
        "a/../../b.md",
        "/etc/passwd",
        "..weird.md",
        "\\\\host\\SKILL.md",
        "   ",
    ] {
        assert!(
            matches!(safe_relpath(path), Err(ImportError::UnsafePath(_))),
            "accepted unsafe path {path}"
        );
    }
    assert_eq!(safe_relpath("a/./b.md").unwrap(), "a/b.md");
    assert!(matches!(
        safe_relpath("/SKILL.md"),
        Err(ImportError::UnsafePath(_))
    ));

    assert_eq!(
        validate_bundle([("SKILL.md", "# ok"), ("payload.exe", "MZ")]),
        Err(ImportError::SuffixNotAllowed("payload.exe".to_owned()))
    );
    assert_eq!(
        validate_bundle([("../SKILL.md", "# ok")]),
        Err(ImportError::UnsafePath("../SKILL.md".to_owned()))
    );
    assert_eq!(validate_bundle([]), Err(ImportError::EmptyBundle));
}

#[test]
fn pick_skill_md_is_case_insensitive_and_fails_closed() {
    assert_eq!(
        pick_skill_md([("notes.md", "n"), ("skill.MD", "# skill")])
            .unwrap()
            .0,
        "skill.MD"
    );
    assert_eq!(
        pick_skill_md([("notes.md", "n")]),
        Err(ImportError::EmptyBundle)
    );

    let bundle = [("SKILL.md", "# skill"), ("references/api.md", "# api")];
    let stats = validate_bundle(bundle).expect("valid bundle");
    assert!(stats.has_skill_md);
}
