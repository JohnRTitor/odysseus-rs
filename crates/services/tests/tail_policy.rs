//! Behavioural tests for `tail_policy`.
//!
//! Every test is pure: no clock, socket, filesystem, subprocess or network.
//! The module is included by path so this target runs before the crate root
//! wires it up; once wired, the same tests can be run against the crate module.
//!
//! The mutation-critical cases are shaped so a removed or reordered guard
//! fails them:
//!
//! * a dedup key missing its owner collapses another user's skill or memory;
//! * a preview that mutates its input fails the snapshot assertion;
//! * a cache key with a reordered field misses its Python oracle digest;
//! * extension detection that trusts the requested format fails both ways;
//! * signature verification that accepts unknown input fails the closed set.

// `unreachable_pub` is an artefact of including the library module by path in
// a test binary: the crate root will export it normally once it is wired up.
#[expect(
    unreachable_pub,
    reason = "library API included by path for narrow validation"
)]
#[path = "../src/tail_policy.rs"]
mod tail_policy;

use tail_policy::{
    ARCHIVE_AFTER_DAYS, ArchiveDecision, AudioExtension, BACKUP_FORMAT_VERSION, CacheEntry,
    CleanupSession, DELETE_AFTER_DAYS, DedupField, DedupKey, DeletionDecision,
    ESTIMATED_MESSAGE_SIZE_BYTES, IncomingMemory, IncomingSkill, MAX_SIGNATURE_B64,
    MAX_SIGNATURE_BYTES, MAX_SIGNATURE_DIMENSION, MIN_MESSAGES_TO_KEEP, MemoryAction, MemoryRow,
    OwnerFilter, PNG_DATA_URL_PREFIX, PNG_MAGIC, PRESERVE_RECENT_COUNT, PROTECTED_KEYWORDS,
    PreserveReason, Recency, RequestedAudioFormat, SignatureError, SkillAction, SkillRow,
    SttProvider, TtsProvider, archive_decision, cleanup_preview, deletion_decision,
    effective_stt_provider, memory_import_plan, normalize_dedup_text, python_float_str, safe_speed,
    select_stt_provider, select_tts_provider, sha256_hex, skill_import_plan, tts_audio_extension,
    tts_cache_filename, tts_cache_key, tts_cache_key_raw, tts_eviction_plan, validate_dimension,
    verify_signature_png,
};

const PNG_B64: &str = "iVBORw0KGgpzaWduYXR1cmUtYnl0ZXM=";

// ─── SHA-256 oracle ──────────────────────────────────────────────────────────

#[test]
fn sha256_matches_fips_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );
}

// ─── T2305 — owner-scoped backup dedup ───────────────────────────────────────

#[test]
fn dedup_key_includes_owner_and_normalized_value() {
    let alice = DedupKey::memory("alice", "  Buy Milk ");
    let bob = DedupKey::memory("bob", "buy milk");
    assert_ne!(
        alice, bob,
        "identical text for two owners must never collapse"
    );
    assert_eq!(alice, DedupKey::memory("alice", "buy milk"));
    assert_eq!(alice.owner(), "alice");
    assert_eq!(alice.field(), DedupField::MemoryText);
    assert_eq!(alice.value(), "buy milk");
    assert_eq!(normalize_dedup_text("  Deploy "), "deploy");
    assert_eq!(BACKUP_FORMAT_VERSION, 1);
}

#[test]
fn cross_user_identical_memory_is_imported_and_other_tenant_preserved() {
    let existing = [MemoryRow::new("bob", "buy milk")];
    let incoming = [IncomingMemory::new("Buy Milk", None)];
    let plan = memory_import_plan("alice", &existing, &incoming);

    assert_eq!(plan.accepted().len(), 1);
    assert_eq!(plan.accepted()[0].owner, "alice");
    assert_eq!(plan.skipped(), 0);
    let merged = plan.merged_with(&existing);
    assert!(merged.contains(&MemoryRow::new("bob", "buy milk")));
    assert!(merged.contains(&MemoryRow::new("alice", "Buy Milk")));
}

#[test]
fn importing_users_own_memory_duplicate_is_still_skipped() {
    let existing = [MemoryRow::new("alice", "buy milk")];
    let incoming = [
        IncomingMemory::new("Buy Milk", None),
        IncomingMemory::new("  WRITE LETTER ", None),
        IncomingMemory::new("write letter", None),
        IncomingMemory::new("   ", None),
    ];
    let plan = memory_import_plan("alice", &existing, &incoming);

    assert_eq!(plan.accepted().len(), 1);
    assert_eq!(plan.skipped(), 3);
    assert_eq!(plan.accepted()[0].text, "  WRITE LETTER ");
    assert_eq!(plan.clone().into_accepted().len(), 1);
    assert_eq!(
        memory_action_for("alice", &existing, "buy milk"),
        MemoryAction::Skip
    );
}

fn memory_action_for(owner: &str, existing: &[MemoryRow], text: &str) -> MemoryAction {
    use tail_policy::BackupDedup;
    BackupDedup::new(owner, existing, &[]).memory_action(&IncomingMemory::new(text, None))
}

#[test]
fn cross_user_identical_skill_is_not_dropped() {
    // Python regression: Bob owns "Deploy"; Alice imports her own "Deploy".
    let existing = [SkillRow::new("bob", "bob-1", "Deploy", "Deploy")];
    let incoming = [IncomingSkill {
        id: Some("alice-1".to_owned()),
        name: Some("Deploy".to_owned()),
        title: Some("Deploy".to_owned()),
        ..IncomingSkill::default()
    }];
    let plan = skill_import_plan("alice", &existing, &incoming);

    assert_eq!(plan.skipped(), 0);
    assert_eq!(plan.accepted().len(), 1);
    assert_eq!(plan.accepted()[0].owner, "alice");
    assert_eq!(plan.accepted()[0].title, "Deploy");
}

#[test]
fn own_skill_duplicates_are_dropped_by_id_name_and_title() {
    let existing = [
        SkillRow::new("alice", "a-id", "Alpha", "Alpha title"),
        SkillRow::new("alice", "b-id", "Beta", "Beta title"),
        SkillRow::new("alice", "c-id", "Gamma", "Gamma title"),
        SkillRow::new("bob", "shared-id", "Shared", "Shared title"),
    ];
    let incoming = [
        IncomingSkill {
            id: Some("a-id".to_owned()),
            title: Some("Fresh".to_owned()),
            ..IncomingSkill::default()
        },
        IncomingSkill {
            name: Some("Beta".to_owned()),
            ..IncomingSkill::default()
        },
        IncomingSkill {
            title: Some("  gamma TITLE ".to_owned()),
            ..IncomingSkill::default()
        },
        IncomingSkill {
            id: Some("shared-id".to_owned()),
            title: Some("From Bob".to_owned()),
            ..IncomingSkill::default()
        },
        IncomingSkill {
            id: Some("new-id".to_owned()),
            title: Some("  New skill ".to_owned()),
            ..IncomingSkill::default()
        },
        IncomingSkill::default(),
    ];
    let plan = skill_import_plan("alice", &existing, &incoming);

    assert_eq!(plan.skipped(), 4);
    assert_eq!(plan.accepted().len(), 2);
    assert_eq!(plan.accepted()[0].title, "From Bob");
    assert_eq!(plan.accepted()[0].owner, "alice");
    assert_eq!(plan.accepted()[1].title, "New skill");
    assert_eq!(plan.accepted()[1].owner, "alice");
    assert_eq!(plan.into_accepted().len(), 2);
}

#[test]
fn skill_actions_are_distinct_for_duplicate_and_invalid_rows() {
    use tail_policy::BackupDedup;
    let dedup = BackupDedup::new("alice", &[], &[SkillRow::new("alice", "i", "n", "Title")]);
    assert_eq!(dedup.owner(), "alice");
    assert_eq!(
        dedup.skill_action(&IncomingSkill {
            id: Some("i".to_owned()),
            title: Some("Different".to_owned()),
            ..IncomingSkill::default()
        }),
        SkillAction::Duplicate
    );
    assert_eq!(
        dedup.skill_action(&IncomingSkill::default()),
        SkillAction::Invalid
    );
    assert_eq!(
        dedup.skill_action(&IncomingSkill {
            title: Some("Other".to_owned()),
            ..IncomingSkill::default()
        }),
        SkillAction::Import
    );
}

// ─── T2306 — cleanup preview never deletes ──────────────────────────────────

fn preview_sessions() -> Vec<CleanupSession> {
    // Recency order (created_at DESC): the first ten owner-scoped rows are the
    // protected recent window, so the deletion candidates below are older.
    let mut sessions: Vec<CleanupSession> = (0..PRESERVE_RECENT_COUNT)
        .map(|index| {
            CleanupSession::new(
                &format!("recent-{index}"),
                Some("Fresh"),
                Some("alice"),
                1,
                2,
                false,
                false,
            )
        })
        .collect();
    sessions.extend([
        CleanupSession::new("inactive", Some("Old"), Some("alice"), 8, 3, false, false),
        CleanupSession::new(
            "gone",
            Some("Random notes"),
            Some("alice"),
            15,
            4,
            true,
            false,
        ),
        CleanupSession::new(
            "kept",
            Some("IMPORTANT notes"),
            Some("alice"),
            20,
            4,
            true,
            false,
        ),
        CleanupSession::new("other", Some("Bob"), Some("bob"), 30, 1, false, false),
        CleanupSession::new("unowned", None, None, 30, 1, false, false),
    ]);
    sessions
}

#[test]
fn preview_does_not_mutate_its_input_or_delete_sessions() {
    let sessions = preview_sessions();
    let before = sessions.clone();

    let preview = cleanup_preview(&sessions, OwnerFilter::Owner("alice"));

    assert_eq!(
        sessions, before,
        "preview must leave the session snapshot intact"
    );
    assert_eq!(preview.sessions_to_archive().len(), 1);
    assert_eq!(preview.sessions_to_archive()[0].id, "inactive");
    assert_eq!(preview.sessions_to_delete().len(), 1);
    assert_eq!(preview.sessions_to_delete()[0].session.id, "gone");
    assert_eq!(preview.preserved_sessions().len(), 1);
    assert_eq!(
        preview.preserved_sessions()[0].reason,
        PreserveReason::ProtectedKeyword("important")
    );
    assert_eq!(preview.estimated_space_freed_bytes(), 4 * 512);
    assert!((preview.sessions_to_delete()[0].estimated_size_kb - 2.0).abs() < 1e-9);
    assert_eq!(preview.estimated_space_freed_mb(), 0.0);
    assert!((preview.exact_space_freed_mb() - 0.001_953_125).abs() < 1e-12);
}

#[test]
fn preview_uses_strict_owner_equality_and_all_scope() {
    let sessions = preview_sessions();
    let scoped = cleanup_preview(&sessions, OwnerFilter::Owner("alice"));
    assert!(
        scoped
            .sessions_to_archive()
            .iter()
            .all(|session| session.id != "other" && session.id != "unowned")
    );

    let all = cleanup_preview(&sessions, OwnerFilter::All);
    assert_eq!(all.sessions_to_archive().len(), 3);
    assert!(
        all.sessions_to_archive()
            .iter()
            .any(|session| session.id == "unowned")
    );
}

#[test]
fn archive_and_deletion_decisions_match_python_conditions() {
    let session = CleanupSession::new("s", Some("keep this"), Some("alice"), 15, 3, true, false);
    assert_eq!(
        archive_decision(&session, OwnerFilter::Owner("alice")),
        ArchiveDecision::Keep
    );
    assert_eq!(
        deletion_decision(&session, Recency::Older, OwnerFilter::Owner("alice")),
        DeletionDecision::Preserved(PreserveReason::ProtectedKeyword("keep"))
    );
    assert_eq!(
        deletion_decision(&session, Recency::Recent, OwnerFilter::Owner("alice")),
        DeletionDecision::Preserved(PreserveReason::RecentSession)
    );
    assert_eq!(
        deletion_decision(&session, Recency::Older, OwnerFilter::Owner("bob")),
        DeletionDecision::Preserved(PreserveReason::OutOfScope)
    );

    let fresh = CleanupSession::new("f", None, Some("alice"), 5, 1, false, false);
    assert_eq!(
        archive_decision(&fresh, OwnerFilter::Owner("alice")),
        ArchiveDecision::Keep
    );
    assert_eq!(
        deletion_decision(
            &CleanupSession::new("busy", None, Some("alice"), 15, 20, true, false),
            Recency::Older,
            OwnerFilter::Owner("alice")
        ),
        DeletionDecision::Preserved(PreserveReason::TooManyMessages)
    );
}

#[test]
fn cleanup_constants_are_pinned_to_the_python_config() {
    assert_eq!(ARCHIVE_AFTER_DAYS, 7);
    assert_eq!(DELETE_AFTER_DAYS, 14);
    assert_eq!(MIN_MESSAGES_TO_KEEP, 20);
    assert_eq!(PRESERVE_RECENT_COUNT, 10);
    assert_eq!(ESTIMATED_MESSAGE_SIZE_BYTES, 512);
    assert_eq!(
        PROTECTED_KEYWORDS,
        ["important", "remember", "save this", "keep", "bookmark"]
    );
    assert_eq!(
        PreserveReason::RecentSession.message(),
        "part of last 10 sessions"
    );
    assert_eq!(
        PreserveReason::TooManyMessages.message(),
        "has 20+ messages"
    );
    assert_eq!(
        PreserveReason::ProtectedKeyword("keep").message(),
        "contains keyword: keep"
    );
}

// ─── T2309 — TTS cache key, extension and LRU ────────────────────────────────

#[test]
fn cache_key_matches_python_oracle_and_every_field_matters() {
    assert_eq!(
        tts_cache_key("local", "tts-1", "alloy", 1.0, "hello"),
        "095f30fc28a7c78e36353a636567555ea54030e175eb012faa77b00942ed86c6"
    );
    assert_eq!(
        tts_cache_key("local", "tts-1", "alloy", 0.5, "hello"),
        "e6bf5f6eb08180102caa96600eb88982f5c34eddac5696218787a6b9913f7333"
    );
    assert_eq!(
        tts_cache_key("endpoint:7", "tts-1", "af_heart", 2.0, "Hello, world!"),
        "54a1600decf98a646cb43c296b8072a94eae0ea4973e5d32a838b6cf0d668b95"
    );
    assert_eq!(
        tts_cache_key("browser", "tts-1", "alloy", 1.0, ""),
        "bac4153acb90b8986c56d4f8581bf1182d48d518d7ff658066968bb43b9f2d6c"
    );

    let baseline = tts_cache_key("local", "tts-1", "alloy", 1.0, "hello");
    assert_ne!(
        tts_cache_key("local2", "tts-1", "alloy", 1.0, "hello"),
        baseline
    );
    assert_ne!(
        tts_cache_key("local", "tts-2", "alloy", 1.0, "hello"),
        baseline
    );
    assert_ne!(
        tts_cache_key("local", "tts-1", "nova", 1.0, "hello"),
        baseline
    );
    assert_ne!(
        tts_cache_key("local", "tts-1", "alloy", 1.5, "hello"),
        baseline
    );
    assert_ne!(
        tts_cache_key("local", "tts-1", "alloy", 1.0, "Hello"),
        baseline
    );
    // Swapping adjacent fields must not produce the same raw string.
    assert_ne!(
        tts_cache_key_raw("tts-1", "local", "alloy", "1.0", "hello"),
        baseline
    );
    assert_eq!(
        tts_cache_key_raw("local", "tts-1", "alloy", "1.0", "hello"),
        baseline
    );
}

#[test]
fn python_float_str_matches_python_str() {
    for (value, expected) in [
        (1.0_f64, "1.0"),
        (0.5, "0.5"),
        (1.25, "1.25"),
        (2.0, "2.0"),
        (1e20, "1e+20"),
        (1e-7, "1e-07"),
        (f64::INFINITY, "inf"),
        (f64::NEG_INFINITY, "-inf"),
    ] {
        assert_eq!(python_float_str(value), expected, "value {value}");
    }
    assert_eq!(python_float_str(f64::NAN), "nan");
}

#[test]
fn extension_comes_from_magic_bytes_not_the_requested_format() {
    let id3 = b"ID3\x03\x00\x00\x00";
    let frame_sync = b"\xff\xfb\x90\x00";
    let wav = b"RIFF\x24\x00\x00\x00WAVEfmt ";

    for data in [id3.as_slice(), frame_sync.as_slice()] {
        assert_eq!(
            tts_audio_extension(data, RequestedAudioFormat::Wav),
            AudioExtension::Mp3
        );
    }
    for data in [wav.as_slice(), b"\xff\x00\x00".as_slice(), b"".as_slice()] {
        assert_eq!(
            tts_audio_extension(data, RequestedAudioFormat::Mp3),
            AudioExtension::Wav
        );
    }
    assert_eq!(
        tts_cache_filename("abc", id3, RequestedAudioFormat::Wav),
        "abc.mp3"
    );
    assert_eq!(
        tts_cache_filename("abc", wav, RequestedAudioFormat::Mp3),
        "abc.wav"
    );
}

#[test]
fn tts_provider_selection_covers_four_providers_and_fails_closed() {
    assert_eq!(
        select_tts_provider(true, Some("disabled")),
        TtsProvider::Disabled
    );
    assert_eq!(
        select_tts_provider(true, Some("browser")),
        TtsProvider::Browser
    );
    assert_eq!(select_tts_provider(true, Some("local")), TtsProvider::Local);
    assert_eq!(
        select_tts_provider(true, Some("endpoint:42")),
        TtsProvider::Endpoint("42".to_owned())
    );
    assert_eq!(
        select_tts_provider(true, Some("endpoint:42")).endpoint_id(),
        Some("42")
    );
    assert!(select_tts_provider(true, Some("local")).server_synthesis());
    assert!(!select_tts_provider(true, Some("browser")).server_synthesis());
    assert_eq!(
        select_tts_provider(true, Some("nonsense")),
        TtsProvider::Disabled
    );
    assert_eq!(
        select_tts_provider(true, Some("endpoint:")),
        TtsProvider::Disabled
    );
    assert_eq!(
        select_tts_provider(false, Some("local")),
        TtsProvider::Disabled
    );
    assert_eq!(select_tts_provider(true, None), TtsProvider::Disabled);
}

#[test]
fn malformed_speed_falls_back_to_one() {
    for bad in ["fast", "", "0", "-1", "not-a-number"] {
        assert_eq!(safe_speed(Some(bad)), 1.0, "speed {bad:?}");
    }
    assert_eq!(safe_speed(None), 1.0);
    assert_eq!(safe_speed(Some("2")), 2.0);
    assert_eq!(safe_speed(Some(" 1.5 ")), 1.5);
}

#[test]
fn lru_eviction_trims_oldest_down_to_eighty_percent() {
    let entries = [
        CacheEntry {
            key: "oldest",
            extension: AudioExtension::Wav,
            size_bytes: 40,
            last_used_rank: 1,
        },
        CacheEntry {
            key: "middle",
            extension: AudioExtension::Wav,
            size_bytes: 40,
            last_used_rank: 2,
        },
        CacheEntry {
            key: "newest",
            extension: AudioExtension::Mp3,
            size_bytes: 40,
            last_used_rank: 3,
        },
    ];
    let plan = tts_eviction_plan(&entries, 100);
    assert_eq!(plan.evict(), ["oldest"]);
    assert_eq!(plan.remaining_bytes(), 80);

    let under = tts_eviction_plan(&entries, 120);
    assert_eq!(under.evict(), [] as [String; 0]);
    assert_eq!(under.remaining_bytes(), 120);

    let disabled = tts_eviction_plan(&entries, 0);
    assert_eq!(disabled.evict(), [] as [String; 0]);
    assert_eq!(disabled.remaining_bytes(), 120);
}

#[test]
fn lru_eviction_ties_are_broken_deterministically_by_key() {
    let entries = [
        CacheEntry {
            key: "z",
            extension: AudioExtension::Wav,
            size_bytes: 40,
            last_used_rank: 1,
        },
        CacheEntry {
            key: "a",
            extension: AudioExtension::Wav,
            size_bytes: 40,
            last_used_rank: 1,
        },
        CacheEntry {
            key: "new",
            extension: AudioExtension::Wav,
            size_bytes: 40,
            last_used_rank: 2,
        },
    ];
    assert_eq!(tts_eviction_plan(&entries, 100).evict(), ["a"]);
}

// ─── T2310 — STT provider selection ─────────────────────────────────────────

#[test]
fn stt_provider_selection_covers_four_providers_and_fails_closed() {
    assert_eq!(
        select_stt_provider(true, Some("disabled")),
        SttProvider::Disabled
    );
    assert_eq!(
        select_stt_provider(true, Some("browser")),
        SttProvider::Browser
    );
    assert_eq!(select_stt_provider(true, Some("local")), SttProvider::Local);
    assert_eq!(
        select_stt_provider(true, Some("endpoint:9")),
        SttProvider::Endpoint("9".to_owned())
    );
    assert_eq!(
        select_stt_provider(true, Some("endpoint:9")).endpoint_id(),
        Some("9")
    );
    assert!(select_stt_provider(true, Some("local")).server_transcription());
    assert!(!select_stt_provider(true, Some("browser")).server_transcription());
    assert_eq!(
        select_stt_provider(true, Some("bogus")),
        SttProvider::Disabled
    );
    assert_eq!(
        select_stt_provider(true, Some("endpoint:")),
        SttProvider::Disabled
    );
    assert_eq!(
        select_stt_provider(false, Some("browser")),
        SttProvider::Disabled
    );
    assert_eq!(select_stt_provider(true, None), SttProvider::Disabled);
    assert_eq!(
        effective_stt_provider(false, Some("endpoint:9")),
        SttProvider::Disabled
    );
    assert_eq!(
        effective_stt_provider(true, Some("endpoint:9")),
        SttProvider::Endpoint("9".to_owned())
    );
}

// ─── T2313 — signature verification fails closed ────────────────────────────

#[test]
fn signature_verify_accepts_raw_base64_and_png_data_url() {
    let url = format!("{PNG_DATA_URL_PREFIX}{PNG_B64}");
    let upper_prefix = format!("DATA:IMAGE/PNG;BASE64,{PNG_B64}");
    for raw in [PNG_B64, url.as_str(), upper_prefix.as_str()] {
        let image = verify_signature_png(raw, Some(320), Some(80)).expect("valid PNG");
        assert_eq!(image.png_b64, PNG_B64);
        assert_eq!(image.width, Some(320));
        assert_eq!(image.height, Some(80));
        assert_eq!(image.data_url(), url);
    }
    let no_dimensions =
        verify_signature_png(PNG_B64, None, None).expect("absent dimensions are valid");
    assert_eq!((no_dimensions.width, no_dimensions.height), (None, None));
}

#[test]
fn signature_verify_rejects_malformed_and_unknown_input() {
    assert_eq!(
        verify_signature_png("", None, None),
        Err(SignatureError::Empty)
    );
    assert_eq!(
        verify_signature_png("not base64!!!", None, None),
        Err(SignatureError::InvalidBase64)
    );
    assert_eq!(
        verify_signature_png(&base64_encode_for_tests::encode(b"not a png"), None, None),
        Err(SignatureError::NotPng)
    );
    assert_eq!(
        verify_signature_png(
            &format!(
                "data:image/jpeg;base64,{}",
                base64_encode_for_tests::encode(b"\xff\xd8jpeg")
            ),
            None,
            None
        ),
        Err(SignatureError::NonPngDataUrl)
    );
    assert_eq!(
        verify_signature_png("data:text/plain;base64,SGVsbG8=", None, None),
        Err(SignatureError::InvalidBase64)
    );
    assert_eq!(
        verify_signature_png(&"A".repeat(MAX_SIGNATURE_B64 + 4), None, None),
        Err(SignatureError::TooLarge)
    );
    let spaced = format!("{} {}", &PNG_B64[..4], &PNG_B64[4..]);
    assert_eq!(
        verify_signature_png(&spaced, None, None),
        Err(SignatureError::InvalidBase64)
    );
    assert_eq!(
        verify_signature_png("AB=A", None, None),
        Err(SignatureError::InvalidBase64)
    );
    assert_eq!(
        verify_signature_png("A", None, None),
        Err(SignatureError::InvalidBase64)
    );
}

#[test]
fn signature_dimensions_are_bounded() {
    assert_eq!(validate_dimension(None), Ok(None));
    assert_eq!(validate_dimension(Some(1)), Ok(Some(1)));
    assert_eq!(
        validate_dimension(Some(MAX_SIGNATURE_DIMENSION)),
        Ok(Some(4096))
    );
    for bad in [0, -1, MAX_SIGNATURE_DIMENSION + 1, i64::MAX] {
        assert_eq!(
            validate_dimension(Some(bad)),
            Err(SignatureError::InvalidDimension),
            "dimension {bad} must be refused"
        );
    }
    assert_eq!(
        verify_signature_png(PNG_B64, Some(0), None),
        Err(SignatureError::InvalidDimension)
    );
    assert_eq!(MAX_SIGNATURE_BYTES, 2 * 1024 * 1024);
    assert_eq!(PNG_MAGIC.len(), 8);
}

// Small independent base64 encoder used only to build malformed inputs.
mod base64_encode_for_tests {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub(crate) fn encode(data: &[u8]) -> String {
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let word = chunk
                .iter()
                .fold(0_u32, |acc, &byte| (acc << 8) | u32::from(byte))
                << (8 * (3 - chunk.len()));
            for index in 0..=chunk.len() {
                let shift = 18 - index * 6;
                out.push(char::from(ALPHABET[((word >> shift) & 63) as usize]));
            }
            for _ in 0..3 - chunk.len() {
                out.push('=');
            }
        }
        out
    }
}
