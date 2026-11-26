//! Oracle tests for the pure memory helpers.
//!
//! The numeric expectations were derived from the Python sources named in
//! each test: `src/chat_processor.py`, `src/memory.py` and
//! `services/memory/memory_extractor.py`. They are written as literals (not in
//! terms of the production constants) so changing a weight or a threshold
//! fails the suite instead of moving both sides of an assertion together.

use std::collections::{BTreeSet, HashMap};

use odysseus_services::memory::{
    AUDIT_TIMEOUT_SECS, AddError, AppliedAudit, AuditItem, AuditOutcome, ChatMessage, CorpusStats,
    LooseEntry, MemoryCandidate, MemoryRecord, MessageContent, MutationError, NormalizeContext,
    PinState, RetrievalMode, ScoreDecision, StoreView, apply_audit_items, apply_delete, apply_pin,
    apply_update, audit_outcome, category_boost, clean_memory_value, content_tokens,
    fallback_memory_candidates, filter_by_owner, find_duplicates, fingerprint, fingerprint_matches,
    hybrid_retrieve, increment_uses, is_text_duplicate, is_unsafe_removal,
    legacy_relevant_memories, merge_audited, new_entry, normalize_entries, normalize_keyword,
    relevance_categories, score_decision, session_memories, short_session_name, text_similarity,
    timeline,
};

fn record(id: &str, text: &str, timestamp: i64, category: &str) -> MemoryRecord {
    MemoryRecord::new(
        id.to_owned(),
        text.to_owned(),
        timestamp,
        category.to_owned(),
        "user".to_owned(),
    )
}

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-12,
        "expected {expected}, got {actual}"
    );
}

fn keyword_only() -> RetrievalMode<'static, std::hash::RandomState> {
    RetrievalMode::KeywordOnly
}

fn score(actual: ScoreDecision) -> f64 {
    let ScoreDecision::Score(value) = actual else {
        unreachable!("candidate was skipped");
    };
    value
}

// ── T0805: CRUD, pin, timeline, per-session ───────────────────────────────

#[test]
fn add_entry_trims_text_and_rejects_empty() {
    let entry = new_entry(
        "id-1".to_owned(),
        "  User likes coffee.  ",
        42,
        "user",
        "fact",
        Some("alice".to_owned()),
    )
    .expect("valid text");
    assert_eq!(entry.text, "User likes coffee.");
    assert_eq!(entry.timestamp, 42);
    assert_eq!(entry.owner.as_deref(), Some("alice"));
    assert_eq!(entry.uses, 0);
    assert!(!entry.pinned);

    assert_eq!(
        new_entry("id-2".to_owned(), "  ", 1, "user", "fact", None),
        Err(AddError::EmptyText)
    );
    let ownerless = new_entry(
        "id-3".to_owned(),
        "fact",
        1,
        "user",
        "fact",
        Some(String::new()),
    )
    .expect("valid text");
    assert_eq!(ownerless.owner, None);
}

#[test]
fn normalize_entries_backfills_defaults_and_skips_malformed_rows() {
    let rows = vec![
        Some(LooseEntry {
            text: "real memory".to_owned(),
            ..LooseEntry::default()
        }),
        None,
        Some(LooseEntry {
            id: Some("given".to_owned()),
            text: "second".to_owned(),
            source: Some("auto".to_owned()),
            ..LooseEntry::default()
        }),
    ];
    let loaded = normalize_entries(&rows, NormalizeContext::Load, "injected", 99);
    assert_eq!(loaded.len(), 2);
    assert_eq!(loaded[0].id, "injected");
    assert_eq!(loaded[0].timestamp, 99);
    assert_eq!(loaded[0].source, "unknown");
    assert_eq!(loaded[0].category, "fact");
    assert_eq!(loaded[1].source, "auto");

    let saved = normalize_entries(&rows, NormalizeContext::Save, "injected", 99);
    assert_eq!(saved[0].source, "user");
    assert_eq!(saved[1].id, "given");
}

#[test]
fn duplicates_and_use_bumps_are_exact() {
    let entries = vec![
        record("a", "User likes coffee", 1, "fact"),
        record("b", " user likes coffee ", 2, "fact"),
        record("c", "User likes tea", 3, "fact"),
    ];
    let duplicates = find_duplicates("  USER LIKES COFFEE ", &entries);
    assert_eq!(
        duplicates.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(),
        ["a"]
    );

    let ids = BTreeSet::from(["a".to_owned(), "c".to_owned()]);
    let bumped = increment_uses(&entries, &ids);
    assert_eq!(bumped.iter().map(|e| e.uses).collect::<Vec<_>>(), [1, 0, 1]);
    assert_eq!(entries[0].uses, 0);
}

#[test]
fn pin_is_owner_checked_and_uses_an_enum() {
    let mut memory = record("m", "User likes coffee", 1, "fact");
    memory.owner = Some("alice".to_owned());

    assert_eq!(
        apply_pin(&[memory.clone()], "m", PinState::Pinned, Some("bob")),
        Err(MutationError::Forbidden)
    );
    assert_eq!(
        apply_pin(&[memory.clone()], "missing", PinState::Pinned, None),
        Err(MutationError::NotFound)
    );
    let pinned = apply_pin(&[memory], "m", PinState::Pinned, Some("alice")).expect("owned");
    assert!(pinned[0].pinned);
    let unpinned = apply_pin(&pinned, "m", PinState::Unpinned, None).expect("auth disabled");
    assert!(!unpinned[0].pinned);
}

#[test]
fn update_and_delete_keep_every_other_entry() {
    let mut first = record("a", "old text", 1, "fact");
    first.owner = Some("alice".to_owned());
    let entries = vec![first, record("b", "keep me", 2, "fact")];

    assert_eq!(
        apply_update(&entries, "a", "new text", None, 7, Some("bob")),
        Err(MutationError::Forbidden)
    );
    let updated = apply_update(&entries, "a", "  new text ", Some("identity"), 7, None)
        .expect("auth disabled");
    assert_eq!(updated[0].text, "new text");
    assert_eq!(updated[0].category, "identity");
    assert_eq!(updated[0].timestamp, 7);
    assert_eq!(updated[1].text, "keep me");

    let deleted = apply_delete(&updated, "a", None).expect("auth disabled");
    assert_eq!(deleted.len(), 1);
    assert_eq!(deleted[0].id, "b");
    assert_eq!(
        apply_delete(&updated, "a", Some("bob")),
        Err(MutationError::Forbidden)
    );
    assert_eq!(
        apply_delete(&updated, "missing", None),
        Err(MutationError::NotFound)
    );
}

#[test]
fn strict_load_refuses_to_rewrite_an_unreadable_store() {
    assert!(!StoreView::Unreadable.may_rewrite());
    assert!(StoreView::Empty.may_rewrite());
    assert!(StoreView::Loaded(Vec::new()).may_rewrite());
}

#[test]
fn timeline_sorts_newest_first_and_labels_sessions() {
    let mut first = record("a", "one", 1, "fact");
    first.session_id = Some("s1".to_owned());
    let mut second = record("b", "two", 3, "fact");
    second.session_id = Some("s2".to_owned());
    let all = [first, second, record("c", "three", 2, "fact")];
    let rows = timeline(
        &all,
        &|session| (session == "s1").then(|| "Chat one".to_owned()),
        &|timestamp| (timestamp == 3).then(|| "2026-01-01 00:00:00".to_owned()),
    );
    assert_eq!(
        rows.iter()
            .map(|row| row.memory.id.as_str())
            .collect::<Vec<_>>(),
        ["b", "c", "a"]
    );
    assert_eq!(rows[0].timestamp_str, "2026-01-01 00:00:00");
    assert_eq!(rows[1].timestamp_str, "Unknown");
    assert_eq!(rows[2].session_name, "Chat one");
    assert_eq!(rows[1].session_name, "Unknown");
}

#[test]
fn session_view_filters_orders_and_falls_back_to_short_id() {
    let id = "abcdef123456";
    let mut older = record("a", "one", 1, "fact");
    older.session_id = Some(id.to_owned());
    let mut newer = record("b", "two", 5, "fact");
    newer.session_id = Some(id.to_owned());
    let other = record("c", "three", 9, "fact");
    let all = [older, newer, other];
    let view = session_memories(id, &all, None);
    assert_eq!(view.session_name, "Session abcdef");
    assert_eq!(
        view.memories
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["b", "a"]
    );
    assert_eq!(short_session_name("xy"), "Session xy");
    assert_eq!(
        filter_by_owner(
            &[record("a", "one", 1, "fact"), record("b", "two", 1, "fact")],
            None
        )
        .len(),
        2
    );
}

// ── T0806: hybrid retrieval arithmetic ────────────────────────────────────

#[test]
fn content_tokens_match_the_python_tokenizer() {
    assert_eq!(
        content_tokens("I'm learning RAG-systems in 2026!"),
        ["learning", "rag-systems", "2026"]
    );
    assert_eq!(content_tokens("Who am I?"), Vec::<String>::new());
    assert_eq!(
        content_tokens("likes coffee roast"),
        ["likes", "coffee", "roast"]
    );
}

#[test]
fn bm25_matches_the_python_oracle() {
    let memories = vec![
        record("a", "User likes dark roast coffee.", 1, "fact"),
        record("b", "User is a Python developer in Berlin.", 2, "fact"),
        record("c", "User prefers tea with honey.", 3, "fact"),
    ];
    let corpus = CorpusStats::new(&memories);
    let query = content_tokens("likes coffee roast");
    close(corpus.score(&query, "a"), 2.751_966_968_881_822_2);
    close(corpus.score(&query, "b"), 0.0);
    close(corpus.score(&query, "unknown-id"), 0.0);
}

#[test]
fn hybrid_formula_pins_all_three_load_bearing_weights() {
    let scores = HashMap::new();
    let mode = RetrievalMode::Hybrid(&scores);
    // A full mix: literals here are independent of the production constants.
    close(
        score(score_decision(&mode, 0.6, 0.5, 0.8)),
        0.55_f64 * 0.6 + 0.40_f64 * 0.5 + 0.05_f64 * 0.8,
    );
    // Each contribution in isolation: changing any one weight fails one of
    // these assertions even if the others stay put.
    close(score(score_decision(&mode, 1.0, 0.0, 0.0)), 0.55);
    close(score(score_decision(&mode, 0.0, 1.0, 0.0)), 0.40);
    let base = score(score_decision(&mode, 0.0, 0.5, 0.0));
    let with_recency = score(score_decision(&mode, 0.0, 0.5, 1.0));
    close(base, 0.40 * 0.5);
    close(with_recency - base, 0.05);
}

#[test]
fn keyword_only_formula_pins_the_0_95_weight() {
    let mode = keyword_only();
    close(
        score(score_decision(&mode, 0.0, 0.5, 0.8)),
        0.95 * 0.5 + 0.05 * 0.8,
    );
    let base = score(score_decision(&mode, 0.0, 0.2, 0.0));
    close(base, 0.95 * 0.2);
    close(score(score_decision(&mode, 0.0, 0.2, 1.0)) - base, 0.05);
}

#[test]
fn relevance_gates_use_the_calibrated_thresholds() {
    let scores = HashMap::new();
    let mode = RetrievalMode::Hybrid(&scores);
    // Vector gate: 0.19 fails even with perfect recency; 0.20 passes.
    assert_eq!(score_decision(&mode, 0.19, 0.0, 1.0), ScoreDecision::Skip);
    assert!(matches!(
        score_decision(&mode, 0.20, 0.0, 1.0),
        ScoreDecision::Score(_)
    ));
    // Keyword gate is the deciding factor only in keyword-only mode, where
    // 0.079 * 0.95 + 0.05 would otherwise clear the final gate.
    assert_eq!(
        score_decision(&keyword_only(), 0.0, 0.079, 1.0),
        ScoreDecision::Skip
    );
    assert!(matches!(
        score_decision(&keyword_only(), 0.0, 0.080, 1.0),
        ScoreDecision::Score(_)
    ));
    // Final gate is strict: exactly 0.12 does not pass.
    assert_eq!(
        score_decision(&keyword_only(), 0.0, 0.12 / 0.95, 0.0),
        ScoreDecision::Skip
    );
    assert!(matches!(
        score_decision(&keyword_only(), 0.0, 0.14, 0.0),
        ScoreDecision::Score(_)
    ));
}

#[test]
fn recency_alone_never_promotes_an_irrelevant_memory() {
    let scores = HashMap::new();
    let mode = RetrievalMode::Hybrid(&scores);
    assert_eq!(score_decision(&mode, 0.0, 0.0, 1.0), ScoreDecision::Skip);
}

#[test]
fn hybrid_retrieve_ranks_by_score_and_caps_at_k() {
    let memories = vec![
        record("a", "User likes dark roast coffee.", 1, "fact"),
        record("b", "User is a Python developer in Berlin.", 2, "fact"),
        record("c", "User prefers tea with honey.", 3, "fact"),
    ];
    let scores = HashMap::from([("a".to_owned(), 0.9), ("b".to_owned(), 0.5)]);
    let mode = RetrievalMode::Hybrid(&scores);
    let selected = hybrid_retrieve("likes coffee roast", &memories, &mode, 100_000.0, 2);
    assert_eq!(
        selected.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["a", "b"]
    );
    let keyword_hits = hybrid_retrieve(
        "likes coffee roast",
        &memories,
        &keyword_only(),
        100_000.0,
        5,
    );
    assert_eq!(
        keyword_hits
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
    assert_eq!(
        hybrid_retrieve("who am i", &memories, &keyword_only(), 0.0, 5),
        Vec::<&MemoryRecord>::new()
    );
}

// ── T0807: category boosts and the legacy relevance gate ──────────────────

#[test]
fn category_boosts_follow_the_identity_contact_preference_order() {
    close(
        category_boost("what is my name", "fact", "His name is Sam"),
        1.4,
    );
    close(
        category_boost(
            "what is my name, email?",
            "contact",
            "name is Sam, <a@b.com>",
        ),
        1.4,
    );
    close(
        category_boost("phone number?", "contact", "reach me at a@b.com"),
        1.3,
    );
    close(
        category_boost("phone number?", "fact", "reach me at a@b.com"),
        1.3,
    );
    close(
        category_boost("do you like tea", "preference", "User likes tea"),
        1.2,
    );
    close(
        category_boost("do you like tea", "fact", "User likes tea"),
        1.0,
    );
}

#[test]
fn keyword_normalization_applies_the_boost_then_caps_at_one() {
    close(normalize_keyword(3.0, 1.4), 0.7);
    close(normalize_keyword(100.0, 1.4), 1.0);
    close(normalize_keyword(0.0, 1.4), 0.0);
}

#[test]
fn legacy_relevance_keeps_identity_fast_path_and_exact_match_floor() {
    let entries = vec![
        record("identity", "User's name is Alice Smith.", 1, "identity"),
        record("coffee", "User likes dark roast coffee.", 2, "fact"),
    ];
    let identity_hits = legacy_relevant_memories("who am i", &entries, 0.05, 8);
    assert_eq!(
        identity_hits
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["identity"]
    );
    let exact = legacy_relevant_memories("coffee", &entries, 0.05, 8);
    assert_eq!(
        exact.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["coffee"]
    );
    assert_eq!(
        legacy_relevant_memories("coffee", &entries, 0.9, 8),
        Vec::<&MemoryRecord>::new()
    );
}

#[test]
fn relevance_categories_use_first_matching_bucket() {
    let entries = vec![
        record("a", "User lives in Cairo", 1, "fact"),
        record("b", "User likes coffee", 2, "fact"),
        record("c", "Meeting at noon", 3, "fact"),
    ];
    let categories = relevance_categories("contact me", &entries);
    assert_eq!(
        categories
            .contacts
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["a"]
    );
    assert_eq!(categories.preferences, Vec::<&MemoryRecord>::new());
    let tasks = relevance_categories("schedule the task", &entries);
    assert_eq!(
        tasks
            .tasks
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        ["c"]
    );
    close(
        text_similarity("User likes coffee", "User likes coffee"),
        1.0,
    );
    close(text_similarity("", "User likes coffee"), 0.0);
}

// ── T0808: extraction and order-independent fingerprint ───────────────────

#[test]
fn fingerprint_matches_python_and_is_order_independent() {
    let first = record("b", "User likes small PRs.", 1, "preference");
    let second = record("a", "User lives in Cairo.", 2, "fact");
    let expected = "21f81109cf0302421d59625b87a9bbffada1e80a452dbb927bbc37d31d60f8fe";
    assert_eq!(fingerprint(&[first.clone(), second.clone()]), expected);
    assert_eq!(fingerprint(&[second, first]), expected);
    assert_eq!(
        fingerprint(&[]),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    let unicode = record("é", " naïve ", 1, "fáct");
    assert_eq!(
        fingerprint(&[unicode]),
        "24f5b032182fd6690f80e4795488d79c0ce97d4df5efd3513cd2e66290645961"
    );
}

#[test]
fn fingerprint_changes_on_id_text_or_category() {
    let base = record("1", "User likes small PRs.", 1, "preference");
    let oracle = "6c67fa49f737e46149d250a1bf4f209e6a5d916f5786702f25fef4a2bbbedded";
    assert_eq!(fingerprint(std::slice::from_ref(&base)), oracle);
    assert_ne!(
        fingerprint(&[record("2", &base.text, 1, "preference")]),
        oracle
    );
    assert_ne!(
        fingerprint(&[record("1", "changed text", 1, "preference")]),
        oracle
    );
    assert_ne!(fingerprint(&[record("1", &base.text, 1, "fact")]), oracle);
    // Timestamp and source are deliberately not part of the Python hash.
    let mut same_fact = base.clone();
    same_fact.timestamp = 999;
    same_fact.source = "auto".to_owned();
    assert_eq!(fingerprint(&[same_fact]), oracle);
    assert!(fingerprint_matches(oracle, Some(oracle)));
    assert!(!fingerprint_matches(oracle, None));
    assert!(!fingerprint_matches(oracle, Some("stale")));
}

#[test]
fn clean_memory_value_matches_python() {
    assert_eq!(clean_memory_value("  I   LIKE  tEA.  ", 80), "I LIKE tEA");
    assert_eq!(clean_memory_value("The user likes X", 80), "user likes X");
    assert_eq!(clean_memory_value("https://example.com foo", 80), "");
    assert_eq!(clean_memory_value("a cat", 80), "cat");
    assert_eq!(clean_memory_value("far too long ".repeat(9).trim(), 20), "");
}

#[test]
fn fallback_candidates_never_invert_dislikes() {
    let expectation = |content: &str| -> Vec<String> {
        fallback_memory_candidates(&[ChatMessage {
            role: "user".to_owned(),
            content: MessageContent::Text(content.to_owned()),
        }])
        .iter()
        .map(|candidate| candidate.text.clone())
        .collect()
    };
    assert_eq!(
        expectation("I hate cilantro in my food"),
        ["User dislikes cilantro in my food"]
    );
    assert_eq!(
        expectation("I don't like crowded trains"),
        ["User dislikes crowded trains"]
    );
    assert_eq!(
        expectation("I love spicy ramen noodles"),
        ["User prefers spicy ramen noodles"]
    );
    assert_eq!(
        expectation("My name is Alice Smith."),
        ["User's name is Alice Smith"]
    );
    assert_eq!(expectation("Call me Bob."), ["User wants to be called Bob"]);
    assert_eq!(expectation("I live in Berlin."), ["User lives in Berlin"]);
    assert_eq!(
        expectation("I plan to move to Lisbon."),
        ["User wants to visit Lisbon"]
    );
    // Python's regex requires "visit to", so "visit Tokyo" is not a match.
    assert_eq!(
        expectation("I want to visit Tokyo next spring"),
        Vec::<String>::new()
    );
    assert_eq!(expectation("I'm from Cairo."), Vec::<String>::new());
}

#[test]
fn fallback_candidates_use_user_text_only_and_cap_at_two() {
    let messages = vec![
        ChatMessage {
            role: "assistant".to_owned(),
            content: MessageContent::Text("My name is NotTheUser".to_owned()),
        },
        ChatMessage {
            role: "user".to_owned(),
            content: MessageContent::Parts(vec![
                "My name is Alice Smith.".to_owned(),
                "I love spicy ramen noodles".to_owned(),
                "I live in Berlin.".to_owned(),
            ]),
        },
    ];
    let candidates: Vec<MemoryCandidate> = fallback_memory_candidates(&messages);
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0].category, "identity");
    assert_eq!(candidates[1].category, "preference");
    assert!(!candidates.iter().any(|c| c.text.contains("NotTheUser")));
}

#[test]
fn fuzzy_duplicate_uses_the_0_6_jaccard_threshold() {
    let existing = vec![record("a", "User likes small pull requests.", 1, "fact")];
    assert!(is_text_duplicate(
        "User likes small pull requests.",
        &existing,
        0.6
    ));
    assert!(is_text_duplicate(
        "small pull requests User likes",
        &existing,
        0.6
    ));
    assert!(!is_text_duplicate(
        "unrelated words entirely",
        &existing,
        0.6
    ));
}

// ── T0809: audit/tidy policy ──────────────────────────────────────────────

#[test]
fn audit_timeout_is_its_own_120_seconds() {
    assert_eq!(AUDIT_TIMEOUT_SECS, 120);
}

#[test]
fn audit_short_circuits_on_an_unchanged_fingerprint() {
    let entries = vec![record("a", "stable", 1, "fact")];
    let current = fingerprint(&entries);
    assert_eq!(
        audit_outcome(1, &current, Some(&current), None, &entries, &entries, None),
        AuditOutcome::AlreadyTidy { count: 1 }
    );
    let bad_json = audit_outcome(1, &current, None, None, &entries, &entries, None);
    assert!(matches!(bad_json, AuditOutcome::Failed { .. }));
    assert_eq!(
        audit_outcome(0, &current, None, None, &[], &[], None),
        AuditOutcome::NothingToAudit
    );
}

#[test]
fn over_deletion_safety_net_boundary() {
    assert!(is_unsafe_removal(8, 3));
    assert!(!is_unsafe_removal(8, 4));
    assert!(!is_unsafe_removal(7, 3));
    assert!(is_unsafe_removal(20, 9));
    assert!(!is_unsafe_removal(20, 10));
}

#[test]
fn audit_items_preserve_original_metadata_and_skip_unknown_ids() {
    let mut original = record("a", "old text", 1, "fact");
    original.pinned = true;
    original.uses = 4;
    let items = vec![
        AuditItem {
            id: "a".to_owned(),
            text: "  new text  ".to_owned(),
            category: Some("identity".to_owned()),
        },
        AuditItem {
            id: "unknown".to_owned(),
            text: "invented".to_owned(),
            category: None,
        },
        AuditItem {
            id: "a".to_owned(),
            text: "   ".to_owned(),
            category: None,
        },
    ];
    let AppliedAudit { entries, skipped } = apply_audit_items(&[original], &items);
    assert_eq!(skipped, 2);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].text, "new text");
    assert_eq!(entries[0].category, "identity");
    assert!(entries[0].pinned);
    assert_eq!(entries[0].uses, 4);
}

#[test]
fn audit_merge_keeps_other_tenants_and_legacy_entries() {
    let audited = vec![record("alice-1", "audited", 1, "fact")];
    let all = vec![
        record("alice-1", "audited", 1, "fact"),
        record("bob-1", "bob secret", 2, "fact"),
        record("legacy", "legacy fact", 3, "fact"),
    ];
    let saved = merge_audited(Some("alice"), audited.clone(), &all);
    assert_eq!(
        saved.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["alice-1", "bob-1", "legacy"]
    );
    // With no owner the audited slice is the whole store.
    assert_eq!(merge_audited(None, audited.clone(), &all), audited);
    // An empty owner also means "all tenants", as in Python's `if owner:`.
    assert_eq!(merge_audited(Some(""), audited.clone(), &all), audited);
}

#[test]
fn audit_outcome_refuses_unsafe_removal_and_reports_counts() {
    let originals: Vec<MemoryRecord> = (0..8)
        .map(|index| {
            record(
                &format!("m{index}"),
                "distinct text",
                i64::from(index),
                "fact",
            )
        })
        .collect();
    let current = fingerprint(&originals);
    let items: Vec<AuditItem> = originals[..3]
        .iter()
        .map(|memory| AuditItem {
            id: memory.id.clone(),
            text: memory.text.clone(),
            category: None,
        })
        .collect();
    let outcome = audit_outcome(
        8,
        &current,
        None,
        Some(&items),
        &originals,
        &originals,
        None,
    );
    assert!(matches!(outcome, AuditOutcome::Failed { .. }));
    assert_eq!(outcome.counts(), (0, 0));

    let safe_items: Vec<AuditItem> = originals[..5]
        .iter()
        .map(|memory| AuditItem {
            id: memory.id.clone(),
            text: memory.text.clone(),
            category: None,
        })
        .collect();
    let outcome = audit_outcome(
        8,
        &current,
        None,
        Some(&safe_items),
        &originals,
        &originals,
        None,
    );
    assert_eq!(outcome.counts(), (8, 5));
    let saved = match outcome {
        AuditOutcome::Complete { saved, .. } => saved,
        _ => Vec::new(),
    };
    assert_eq!(saved.len(), 5);
}
