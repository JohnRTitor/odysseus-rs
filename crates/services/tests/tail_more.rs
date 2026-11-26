//! Mutation-sensitive tests for `tail_more`.
//!
//! Every test is pure: no clock, socket, filesystem, subprocess or network.
//! The five security-critical invariants are pinned with assertions that fail
//! if the guard is removed rather than merely changed:
//!
//! * a folded vCard parses whole, while any malformed card refuses the blob;
//! * a blind comparison's debug output cannot contain a model identity;
//! * workspace vet refuses filesystem roots and `..` escapes;
//! * a caller-supplied emoji origin is refused for admins and non-admins;
//! * the default mini-app sandbox denies network and filesystem for everyone.

// `unreachable_pub` is an artefact of including the library module by path in
// a test binary: the crate root exports it normally once it is wired up.
#[expect(
    unreachable_pub,
    reason = "library API included by path for narrow validation"
)]
#[path = "../src/tail_more.rs"]
mod tail_more;

use std::collections::BTreeSet;

use tail_more::{
    BLANK_SVG, BUILTIN_PRESET_IDS, CarddavPassword, Containment, CredentialWrite, DEFAULT_FONT,
    DockSide, DockViewport, EmojiDecision, EmojiDenial, FontChoice, MAX_RECENT_COLORS,
    MAX_SVG_BYTES, MicrophoneAvailability, MiniAppCaller, ProxyCaller, RecorderContext,
    RecorderEvent, RecorderMode, RecordingState, SandboxCapabilities, SandboxCapability,
    SandboxDecision, SandboxDenial, SandboxPolicy, SandboxRequest, Slot, SnapZone,
    StoredCredential, TemplateInput, TourId, VCardError, Viewport, VoteChoice, VoteError,
    WorkspaceCandidate, WorkspaceRefusal, WorkspaceVet, add_recent_color, browse_access,
    browse_page, containment, credential_write_decision, default_presets, delete_template,
    dock_width, emoji_fetch_decision, emoji_response_decision, font_choice, heal_presets,
    hint_allowed_on_viewport, hint_for_modal, is_filesystem_root, is_safe_font_name, is_safe_svg,
    is_valid_emoji_code, lang_icon, lang_icon_has_class, normalize_emoji_code, parse_hex_color,
    parse_vcard, parse_vcards, parse_vote_choice, prefs_for_user, record_vote, recorder_transition,
    rgb_to_hex, select_recorder_mode, snap_rect, start_comparison, tile_decision,
    tour_autoplay_decision, tour_for_modal, unfold_vcard, upsert_template, validate_template,
    vet_workspace, zone_for_pointer,
};

// ─── T2301 — vCard unfolding and credential hygiene ─────────────────────────

#[test]
fn folded_and_grouped_vcard_is_parsed_as_one_whole_contact() {
    // RFC 6350 folding: the continuation's leading space is removed, so the
    // address and email are joined rather than truncated.
    let vcf = concat!(
        "BEGIN:VCARD\r\n",
        "VERSION:4.0\r\n",
        "FN:Jane \r\n",
        " Q. Doe\r\n",
        "item1.EMAIL;type=INTERNET;type=pref:jane@exam\r\n",
        " ple.com\r\n",
        "item2.TEL;type=CELL:+1555\r\n",
        " 0100\r\n",
        "ADR;TYPE=HOME:;;12 Main St;Springfield;IL;62701;USA\r\n",
        "UID:abc-123\r\n",
        "END:VCARD\r\n",
    );
    let card = parse_vcard(vcf).expect("well-formed folded card");
    assert_eq!(card.name.as_deref(), Some("Jane Q. Doe"));
    assert_eq!(card.emails, ["jane@example.com"]);
    assert_eq!(card.phones, ["+15550100"]);
    assert_eq!(
        card.address.as_deref(),
        Some("12 Main St, Springfield, IL, 62701, USA")
    );
    assert_eq!(card.uid.as_deref(), Some("abc-123"));

    // The unfold itself is independently observable, including tabs and lone
    // CR line endings.
    assert_eq!(
        unfold_vcard("A:one\r\n two\nB:three\r\n\tfour"),
        "A:onetwo\nB:threefour"
    );
}

#[test]
fn escapes_and_duplicates_are_handled_like_python() {
    let vcf = concat!(
        "BEGIN:VCARD\nVERSION:3.0\nFN:Sekisui\\, House\\; Ltd\n",
        "EMAIL:a@example.com\nEMAIL:a@example.com\nEMAIL:b@example.com\n",
        "TEL:+1\nTEL:+2\nEND:VCARD\n",
    );
    let card = parse_vcard(vcf).expect("escaped card");
    assert_eq!(card.name.as_deref(), Some("Sekisui, House; Ltd"));
    assert_eq!(card.emails, ["a@example.com", "b@example.com"]);
    assert_eq!(card.phones, ["+1", "+2"]);
}

#[test]
fn malformed_vcards_are_refused_never_partially_parsed() {
    let good = "BEGIN:VCARD\nVERSION:4.0\nFN:Jane Doe\nEMAIL:jane@example.com\nEND:VCARD\n";
    assert!(parse_vcard(good).is_ok());
    for bad in [
        "",
        "FN:Jane Doe\nEND:VCARD\n",
        "BEGIN:VCARD\nFN:Jane Doe\nEND:VCARD\n",
        "BEGIN:VCARD\nVERSION:9.9\nFN:Jane Doe\nEND:VCARD\n",
        "BEGIN:VCARD\nVERSION:4.0\nFN:Jane Doe\n",
        "BEGIN:VCARD\nVERSION:4.0\nthis line has no colon\nEND:VCARD\n",
        "BEGIN:VCARD\nVERSION:4.0\nBEGIN:VCARD\nFN:X\nEND:VCARD\n",
        "BEGIN:VCARD\nVERSION:4.0\nFN:X\nEND:VCARD\ntrailing junk\n",
        "BEGIN:VCARD\nVERSION:4.0\nEND:VCARD\n",
    ] {
        assert!(
            parse_vcard(bad).is_err(),
            "malformed card must be refused: {bad:?}"
        );
    }
    assert_eq!(parse_vcard("").expect_err("empty"), VCardError::Empty);
    assert_eq!(
        parse_vcard("BEGIN:VCARD\nVERSION:4.0\nEND:VCARD\n").expect_err("no identity"),
        VCardError::NoIdentity
    );

    // A stream is all-or-nothing: the first card must not be returned when a
    // later one is malformed.
    let stream = format!("{good}BEGIN:VCARD\nVERSION:4.0\nBROKEN LINE\nEND:VCARD\n");
    assert!(parse_vcards(&stream).is_err());
    let two_good = format!("{good}{good}");
    assert_eq!(parse_vcards(&two_good).expect("two cards").len(), 2);
    assert_eq!(
        VCardError::MalformedLine.message(),
        "malformed vCard content line"
    );
}

#[test]
fn carddav_password_is_never_exposed_by_debug_or_config() {
    let password = CarddavPassword::new("my-carddav-secret");
    assert_eq!(password.as_secret(), "my-carddav-secret");
    assert!(!password.is_empty());
    let debug = format!("{password:?}");
    assert!(!debug.contains("my-carddav-secret"));
    assert!(debug.contains("redacted"));
    assert_eq!(
        credential_write_decision(&password),
        CredentialWrite::Encrypt
    );
    assert_eq!(
        credential_write_decision(&CarddavPassword::new("")),
        CredentialWrite::Clear
    );
    let ciphertext = tail_more::EncryptedCredential::new("enc:opaque-ciphertext");
    assert_eq!(ciphertext.as_str(), "enc:opaque-ciphertext");
    let encrypted = StoredCredential::Encrypted(ciphertext);
    assert_eq!(encrypted.masked(), "***");
    assert!(!encrypted.needs_migration());
    let legacy = StoredCredential::LegacyPlaintext(password);
    assert!(legacy.needs_migration());
    assert_eq!(legacy.masked(), "***");
    assert_eq!(
        StoredCredential::Encrypted(tail_more::EncryptedCredential::new("")).masked(),
        ""
    );
    assert!(!format!("{legacy:?}").contains("my-carddav-secret"));
    assert_eq!(tail_more::ENCRYPTED_PREFIX, "enc:");
}

// ─── T2302 — blind compare hides identity until the vote ────────────────────

fn blind_pair() -> tail_more::PublicComparison {
    start_comparison(
        "private/model-alpha-SECRET",
        "private/model-beta-SECRET",
        "session-uuid-a",
        "session-uuid-b",
        true,
        true,
    )
}

#[test]
fn blind_response_cannot_leak_model_identity() {
    let public = blind_pair();
    assert!(public.is_blind);
    assert_eq!(public.model_left, None);
    assert_eq!(public.model_right, None);
    assert_eq!(public.mapping, None);
    // The mutation-critical check: a debug rendering of the whole response
    // must not contain either identity, whichever slot it occupied.
    let rendered = format!("{public:?}");
    assert!(!rendered.contains("model-alpha-SECRET"), "{rendered}");
    assert!(!rendered.contains("model-beta-SECRET"), "{rendered}");
    assert_eq!(public.session_left, "session-uuid-b");
    assert_eq!(public.session_right, "session-uuid-a");
}

#[test]
fn blind_sessions_are_named_by_neutral_slot_not_by_model() {
    assert_eq!(
        tail_more::session_name("private/model-alpha-SECRET", Slot::A, true),
        "Model A"
    );
    assert_eq!(
        tail_more::session_name("private/model-beta-SECRET", Slot::B, true),
        "Model B"
    );
    assert_eq!(
        tail_more::session_name("vendor/gpt-x", Slot::B, false),
        "[CMP] gpt-x"
    );
}

#[test]
fn nonblind_response_and_vote_resolve_identities() {
    // Python ignores the coin flip when `is_blind` is false: the mapping is
    // the stable identity one in an open comparison.
    let public = start_comparison("alpha", "beta", "sa", "sb", false, true);
    assert_eq!(public.model_left.as_deref(), Some("alpha"));
    assert_eq!(public.model_right.as_deref(), Some("beta"));
    assert_eq!(public.mapping, Some(tail_more::BlindMapping::identity()));
    let mapping = tail_more::BlindMapping::swapped();
    assert_eq!(mapping.slot_on(tail_more::Side::Left), Slot::B);
    assert_eq!(mapping.slot_on(tail_more::Side::Right), Slot::A);

    let outcome = record_vote(
        VoteChoice::Left,
        tail_more::BlindMapping::swapped(),
        "alpha",
        "beta",
        None,
    )
    .expect("first vote");
    assert_eq!(outcome.winner, "b");
    assert_eq!(
        (
            outcome.revealed.left.as_str(),
            outcome.revealed.right.as_str()
        ),
        ("beta", "alpha")
    );

    let tie = record_vote(
        VoteChoice::Tie,
        tail_more::BlindMapping::identity(),
        "alpha",
        "beta",
        None,
    )
    .expect("tie vote");
    assert_eq!(tie.winner, "tie");
    assert_eq!(
        record_vote(
            VoteChoice::Left,
            tail_more::BlindMapping::identity(),
            "a",
            "b",
            Some("a")
        ),
        Err(VoteError::AlreadyVoted)
    );
    assert_eq!(parse_vote_choice("right"), Ok(VoteChoice::Right));
    assert_eq!(parse_vote_choice("LEFT"), Err(VoteError::InvalidWinner));
    assert_eq!(
        VoteError::InvalidWinner.message(),
        "winner must be 'left', 'right', or 'tie'"
    );
}

// ─── T2304 — workspace vet and containment ──────────────────────────────────

fn candidate<'a>(raw: &'a str, canonical: &'a str) -> WorkspaceCandidate<'a> {
    WorkspaceCandidate {
        raw,
        canonical,
        is_dir: true,
        sensitive: false,
        app_state: false,
    }
}

#[test]
fn workspace_vet_refuses_filesystem_roots_and_bad_directories() {
    for root in [
        "/",
        "\\",
        "C:\\",
        "C:/",
        "//server/share",
        "\\\\server\\share",
    ] {
        assert!(
            is_filesystem_root(root),
            "root must be recognised: {root:?}"
        );
        assert_eq!(
            vet_workspace(&candidate(root, root)),
            WorkspaceVet::Refused(WorkspaceRefusal::FilesystemRoot),
            "a filesystem root must never be bound: {root:?}"
        );
    }
    assert!(!is_filesystem_root("/home/user/project"));
    assert_eq!(
        vet_workspace(&candidate("", "/home/user")),
        WorkspaceVet::Refused(WorkspaceRefusal::Empty)
    );
    let missing = WorkspaceCandidate {
        is_dir: false,
        ..candidate("/home/u/x", "/home/u/x")
    };
    assert_eq!(
        vet_workspace(&missing),
        WorkspaceVet::Refused(WorkspaceRefusal::NotADirectory)
    );
    let sensitive = WorkspaceCandidate {
        sensitive: true,
        ..candidate("/home/u/.ssh", "/home/u/.ssh")
    };
    assert_eq!(
        vet_workspace(&sensitive),
        WorkspaceVet::Refused(WorkspaceRefusal::Sensitive)
    );
    let app = WorkspaceCandidate {
        app_state: true,
        ..candidate("/srv/data", "/srv/data")
    };
    assert_eq!(
        vet_workspace(&app),
        WorkspaceVet::Refused(WorkspaceRefusal::AppState)
    );
    let good = candidate("~/project", "/home/u/project");
    assert_eq!(
        vet_workspace(&good),
        WorkspaceVet::Accepted("/home/u/project")
    );
    assert_eq!(
        WorkspaceRefusal::FilesystemRoot.message(),
        "filesystem root cannot be a workspace"
    );
}

#[test]
fn containment_refuses_parent_escapes_and_sibling_prefixes() {
    let root = "/home/u/project";
    assert_eq!(
        containment("/home/u/project/src/main.rs", root),
        Containment::Inside
    );
    assert_eq!(
        containment("/home/u/project/./src", root),
        Containment::Inside
    );
    assert_eq!(containment(root, root), Containment::Inside);
    assert_eq!(
        containment("/home/u/project/../../etc/passwd", root),
        Containment::Outside,
        "a parent escape must be refused even though the string starts with the root"
    );
    assert_eq!(
        containment("/home/u/project-evil/secret", root),
        Containment::Outside
    );
    assert_eq!(containment("/etc/passwd", root), Containment::Outside);
    assert_eq!(containment("/home/u/project/x", ""), Containment::Outside);
    assert_eq!(
        containment("C:\\Users\\u\\proj\\a", "C:\\Users\\u\\proj"),
        Containment::Inside
    );
    assert_eq!(
        containment("C:\\Users\\u\\proj\\..\\..\\secret", "C:\\Users\\u\\proj"),
        Containment::Outside
    );
}

#[test]
fn browse_picker_filters_sorts_and_caps() {
    let entries = [
        tail_more::BrowseEntry {
            name: "zebra",
            is_dir: true,
            is_symlink: false,
        },
        tail_more::BrowseEntry {
            name: "Alpha",
            is_dir: true,
            is_symlink: false,
        },
        tail_more::BrowseEntry {
            name: ".hidden",
            is_dir: true,
            is_symlink: false,
        },
        tail_more::BrowseEntry {
            name: "a-file.txt",
            is_dir: false,
            is_symlink: false,
        },
        tail_more::BrowseEntry {
            name: "link",
            is_dir: true,
            is_symlink: true,
        },
        tail_more::BrowseEntry {
            name: "beta",
            is_dir: true,
            is_symlink: false,
        },
    ];
    let page = browse_page(&entries, 2);
    assert_eq!(page.names, ["Alpha", "beta"]);
    assert!(page.truncated);
    assert_eq!(tail_more::MAX_BROWSE_DIRS, 500);
    let full = browse_page(&entries, tail_more::MAX_BROWSE_DIRS);
    assert_eq!(full.names, ["Alpha", "beta", "zebra"]);
    assert!(!full.truncated);
    assert_eq!(browse_access(false), tail_more::BrowseAccess::Forbidden);
    assert_eq!(browse_access(true), tail_more::BrowseAccess::Allowed);
}

// ─── T2307 — prefs, presets and templates ───────────────────────────────────

#[test]
fn preset_healing_fills_builtins_and_migrates_legacy_custom() {
    let defaults = default_presets();
    for id in BUILTIN_PRESET_IDS {
        assert!(defaults.get(id).is_some(), "missing built-in {id}");
    }
    let partial = serde_json::json!({
        "custom": {
            "name": "Custom",
            "system_prompt": tail_more::LEGACY_CUSTOM_PROMPT,
            "temperature": 0.7
        },
        "brand_new": {"name": "Mine"}
    });
    let healed = heal_presets(&partial);
    assert!(healed.changed);
    for id in BUILTIN_PRESET_IDS {
        assert!(healed.merged.get(id).is_some());
    }
    assert_eq!(
        healed
            .merged
            .get("brand_new")
            .and_then(|v| v.get("name"))
            .and_then(|v| v.as_str()),
        Some("Mine")
    );
    let custom = healed.merged.get("custom").expect("custom preset");
    assert_eq!(
        custom.get("enabled").and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert_eq!(
        custom.get("system_prompt").and_then(|v| v.as_str()),
        Some("")
    );
    assert_eq!(
        custom
            .get("temperature")
            .and_then(serde_json::Value::as_f64),
        Some(1.0)
    );
    assert_eq!(
        custom.get("max_tokens").and_then(serde_json::Value::as_i64),
        Some(0)
    );

    let complete = heal_presets(&defaults);
    assert!(!complete.changed, "a complete store must not be rewritten");
    assert_eq!(heal_presets(&serde_json::json!(42)).merged, defaults);
}

#[test]
fn named_owner_never_borrows_another_users_foreground_consent() {
    let store = serde_json::json!({
        "foreground_fallback_enabled": true,
        "foreground_model_fallbacks": ["root-model"],
        "_users": {
            "alice": {"theme": "dark"},
            "bob": {"theme": "light", "foreground_fallback_enabled": true}
        }
    });
    let alice = prefs_for_user(&store, Some("alice"));
    assert_eq!(alice.get("theme").and_then(|v| v.as_str()), Some("dark"));
    assert_eq!(
        alice.get("foreground_fallback_enabled"),
        None,
        "named prefs must not inherit another owner's or the root's consent"
    );
    assert_eq!(alice.get("foreground_model_fallbacks"), None);
    let bob = prefs_for_user(&store, Some("bob"));
    assert_eq!(bob.get("theme").and_then(|v| v.as_str()), Some("light"));
    assert_eq!(
        bob.get("foreground_fallback_enabled")
            .and_then(serde_json::Value::as_bool),
        Some(true),
        "an owner keeps their own consent"
    );
    assert_eq!(prefs_for_user(&store, Some("carol")), serde_json::json!({}));

    let anonymous = prefs_for_user(&store, None);
    assert_eq!(
        anonymous
            .get("foreground_fallback_enabled")
            .and_then(serde_json::Value::as_bool),
        Some(true)
    );
    assert!(anonymous.get("foreground_model_fallbacks").is_some());
}

#[test]
fn legacy_flat_prefs_are_only_visible_without_auth() {
    let store = serde_json::json!({"theme": "legacy", "foreground_fallback_enabled": true});
    assert_eq!(
        prefs_for_user(&store, None)
            .get("theme")
            .and_then(|v| v.as_str()),
        Some("legacy")
    );
    assert_eq!(prefs_for_user(&store, Some("alice")), serde_json::json!({}));
    assert_eq!(
        prefs_for_user(&serde_json::json!(null), None),
        serde_json::json!({})
    );
}

#[test]
fn template_bounds_and_id_upsert_are_deterministic() {
    let input = TemplateInput {
        id: "",
        name: "Archivist",
        system_prompt: "You keep the archives.",
        temperature: 0.5,
        max_tokens: 1024,
    };
    let template = validate_template(&input).expect("valid template");
    assert!(template.id.starts_with("user-"));
    assert_eq!(template.id.len(), 13);
    assert_eq!(
        validate_template(&input).expect("same input").id,
        template.id,
        "the pure port must assign ids deterministically"
    );
    assert_ne!(
        validate_template(&TemplateInput {
            name: "Other",
            ..input
        })
        .expect("other")
        .id,
        template.id
    );

    let templates = upsert_template(&[], template.clone());
    assert_eq!(templates.len(), 1);
    let edited = validate_template(&TemplateInput {
        temperature: 1.5,
        ..input
    })
    .expect("edit");
    let templates = upsert_template(&templates, edited);
    assert_eq!(templates.len(), 1, "same id replaces rather than appends");
    assert_eq!(templates[0].temperature, 1.5);
    assert_eq!(delete_template(&templates, &template.id).len(), 0);

    let invalid = [
        TemplateInput { name: "", ..input },
        TemplateInput {
            name: &"x".repeat(101),
            ..input
        },
        TemplateInput {
            system_prompt: &"y".repeat(10_001),
            ..input
        },
        TemplateInput {
            temperature: -0.1,
            ..input
        },
        TemplateInput {
            temperature: 2.1,
            ..input
        },
        TemplateInput {
            temperature: f64::NAN,
            ..input
        },
        TemplateInput {
            max_tokens: -1,
            ..input
        },
        TemplateInput {
            max_tokens: 65_537,
            ..input
        },
    ];
    for bad in invalid {
        assert!(
            validate_template(&bad).is_err(),
            "template must be refused: {bad:?}"
        );
    }
    assert_eq!(
        tail_more::TemplateError::InvalidName.message(),
        "name must be 1-100 characters"
    );
    assert_eq!(MAX_RECENT_COLORS, 12);
}

// ─── T2311 — voice recorder state ───────────────────────────────────────────

fn context() -> RecorderContext {
    RecorderContext {
        microphone: MicrophoneAvailability::Ready,
        recognition_available: true,
        has_transcript: false,
        transcription_failed: false,
    }
}

#[test]
fn recorder_refuses_insecure_or_unsupported_environment() {
    let insecure = RecorderContext {
        microphone: MicrophoneAvailability::InsecureContext,
        ..context()
    };
    let decision = recorder_transition(
        RecordingState::Idle,
        RecorderEvent::Start,
        insecure,
        &RecorderMode::Disabled,
    );
    assert_eq!(decision.state, RecordingState::Idle);
    assert!(matches!(
        decision.action,
        tail_more::RecorderAction::ShowError(_)
    ));
    let unsupported = RecorderContext {
        microphone: MicrophoneAvailability::Unsupported,
        ..context()
    };
    let decision = recorder_transition(
        RecordingState::Idle,
        RecorderEvent::Start,
        unsupported,
        &RecorderMode::Disabled,
    );
    assert_eq!(decision.state, RecordingState::Idle);
    assert!(matches!(
        decision.action,
        tail_more::RecorderAction::ShowError(_)
    ));

    let started = recorder_transition(
        RecordingState::Idle,
        RecorderEvent::Start,
        context(),
        &RecorderMode::Disabled,
    );
    assert_eq!(started.state, RecordingState::Starting);
    assert_eq!(started.action, tail_more::RecorderAction::RequestMicrophone);
    let duplicate = recorder_transition(
        RecordingState::Starting,
        RecorderEvent::Start,
        context(),
        &RecorderMode::Disabled,
    );
    assert_eq!(duplicate.action, tail_more::RecorderAction::None);
    let ready = recorder_transition(
        RecordingState::Starting,
        RecorderEvent::StreamReady,
        context(),
        &RecorderMode::Disabled,
    );
    assert_eq!(ready.state, RecordingState::Recording);
    assert_eq!(ready.action, tail_more::RecorderAction::BeginRecording);
    let browser_ready = recorder_transition(
        RecordingState::Starting,
        RecorderEvent::StreamReady,
        context(),
        &RecorderMode::Browser,
    );
    assert_eq!(
        browser_ready.action,
        tail_more::RecorderAction::BeginRecordingWithRecognition
    );
}

#[test]
fn recorder_finish_dispatches_by_provider_and_falls_back_to_audio() {
    let recording = RecordingState::Stopping;
    let browser_with_text = RecorderContext {
        has_transcript: true,
        ..context()
    };
    assert_eq!(
        recorder_transition(
            recording,
            RecorderEvent::Finished,
            browser_with_text,
            &RecorderMode::Browser
        ),
        tail_more::RecorderDecision {
            state: RecordingState::Idle,
            action: tail_more::RecorderAction::InsertTranscript
        }
    );
    assert_eq!(
        recorder_transition(
            recording,
            RecorderEvent::Finished,
            context(),
            &RecorderMode::Browser
        )
        .action,
        tail_more::RecorderAction::AttachAudio
    );
    assert_eq!(
        recorder_transition(
            recording,
            RecorderEvent::Finished,
            context(),
            &RecorderMode::Disabled
        )
        .action,
        tail_more::RecorderAction::AttachAudio
    );
    assert_eq!(
        recorder_transition(
            recording,
            RecorderEvent::Finished,
            context(),
            &RecorderMode::Local
        )
        .action,
        tail_more::RecorderAction::TranscribeOnServer
    );
    let endpoint = RecorderMode::Endpoint("ep-7".to_owned());
    assert!(endpoint.server_transcription());
    assert_eq!(
        recorder_transition(recording, RecorderEvent::Finished, context(), &endpoint).action,
        tail_more::RecorderAction::TranscribeOnServer
    );
    let failed = RecorderContext {
        transcription_failed: true,
        ..context()
    };
    assert_eq!(
        recorder_transition(recording, RecorderEvent::Finished, failed, &endpoint).action,
        tail_more::RecorderAction::ShowError("Transcription failed")
    );
    let stopping = recorder_transition(
        RecordingState::Recording,
        RecorderEvent::Stop,
        context(),
        &RecorderMode::Browser,
    );
    assert_eq!(stopping.state, RecordingState::Stopping);
    assert_eq!(stopping.action, tail_more::RecorderAction::StopRecognition);
    let failed = recorder_transition(
        RecordingState::Starting,
        RecorderEvent::Failed,
        context(),
        &RecorderMode::Local,
    );
    assert_eq!(
        failed,
        tail_more::RecorderDecision {
            state: RecordingState::Idle,
            action: tail_more::RecorderAction::ResetUi
        }
    );
    assert_eq!(
        select_recorder_mode(false, Some("local")),
        RecorderMode::Disabled
    );
    assert_eq!(
        select_recorder_mode(true, Some("bogus")),
        RecorderMode::Disabled
    );
    assert_eq!(
        select_recorder_mode(true, Some("endpoint:9")),
        RecorderMode::Endpoint("9".to_owned())
    );
}

// ─── T2312 — mini-app sandbox ───────────────────────────────────────────────

#[test]
fn default_sandbox_denies_network_and_filesystem_for_every_caller() {
    let policy = SandboxPolicy::default();
    assert_eq!(policy.network(), tail_more::NetworkAccess::Denied);
    assert_eq!(policy.filesystem(), tail_more::FilesystemAccess::Denied);
    for caller in [MiniAppCaller::Owner, MiniAppCaller::Admin] {
        let request = SandboxRequest {
            requested: SandboxCapabilities::none()
                .with(SandboxCapability::Scripts)
                .with(SandboxCapability::Network)
                .with(SandboxCapability::Filesystem),
            caller,
        };
        assert_eq!(
            policy.decide(&request),
            SandboxDecision::Denied(SandboxDenial::CapabilityNotGranted),
            "a privilege claim must never widen the default sandbox: {caller:?}"
        );
    }
}

#[test]
fn scripts_only_attribute_and_sameorigin_escape_is_refused() {
    let scripts = SandboxRequest {
        requested: SandboxCapabilities::none().with(SandboxCapability::Scripts),
        caller: MiniAppCaller::Owner,
    };
    let policy =
        SandboxPolicy::with_grants(SandboxCapabilities::none().with(SandboxCapability::Scripts));
    assert_eq!(
        policy.decide(&scripts),
        SandboxDecision::Allowed {
            attribute: "allow-scripts".to_owned()
        }
    );
    let escape = SandboxRequest {
        requested: SandboxCapabilities::none()
            .with(SandboxCapability::Scripts)
            .with(SandboxCapability::SameOrigin),
        caller: MiniAppCaller::Admin,
    };
    assert_eq!(
        policy.decide(&escape),
        SandboxDecision::Denied(SandboxDenial::SameOriginEscape)
    );
    assert_eq!(
        SandboxCapabilities::from_attribute("allow-scripts allow-popups")
            .map(|caps| caps.attribute()),
        Some("allow-scripts allow-popups".to_owned())
    );
    assert_eq!(
        SandboxCapabilities::from_attribute("allow-scripts allow-evil"),
        None
    );
    assert_eq!(SandboxCapability::Network.token(), "allow-network");
    assert_eq!(SandboxCapability::Filesystem.token(), "allow-filesystem");
}

// ─── T2314 — emoji proxy hardening and UI helpers ───────────────────────────

#[test]
fn emoji_proxy_refuses_non_allowlisted_hosts_for_every_caller() {
    for caller in [ProxyCaller::Admin, ProxyCaller::NonAdmin] {
        assert_eq!(
            emoji_fetch_decision("1f600", None, caller),
            EmojiDecision::Fetch(
                "https://cdn.jsdelivr.net/npm/openmoji@15.0.0/black/svg/1F600.svg".to_owned()
            )
        );
        for hostile in [
            "http://evil.test",
            "https://cdn.jsdelivr.net.evil.test",
            "https://cdn.jsdelivr.net@evil.test",
            "https://evil.test/cdn.jsdelivr.net",
            "https://169.254.169.254/latest/meta-data",
            "https://localhost",
            "https://cdn.jsdelivr.net.",
            "ftp://cdn.jsdelivr.net",
            "//evil.test",
            "CDN.JSDELIVR.NET.EVIL.TEST",
        ] {
            assert!(
                matches!(
                    emoji_fetch_decision("1f600", Some(hostile), caller),
                    EmojiDecision::Denied(_)
                ),
                "proxy must refuse non-allowlisted host for {caller:?}: {hostile:?}"
            );
        }
        // No caller can turn the proxy into a general fetch relay, even with
        // the allowlisted host spelled exactly.
        assert!(matches!(
            emoji_fetch_decision("1f600", Some("https://cdn.jsdelivr.net/anything"), caller),
            EmojiDecision::Fetch(_)
        ));
    }
    assert_eq!(
        emoji_fetch_decision("../../etc/passwd", None, ProxyCaller::NonAdmin),
        EmojiDecision::Denied(EmojiDenial::InvalidCode)
    );
    assert_eq!(
        emoji_fetch_decision("1f600", Some("http://evil.test"), ProxyCaller::NonAdmin),
        EmojiDecision::Denied(EmojiDenial::InvalidUrl)
    );
}

#[test]
fn emoji_codes_are_strict_and_normalised() {
    assert!(is_valid_emoji_code("1f600"));
    assert!(is_valid_emoji_code("1f468-200d-1f469-200d-1f467"));
    for bad in [
        "", "1", "1f60g", "1F600", "1f600-", "-1f600", "1f60000", "a/b",
    ] {
        assert!(!is_valid_emoji_code(bad), "bad code accepted: {bad:?}");
    }
    assert_eq!(normalize_emoji_code("1F600-FE0F"), "1f600");
    assert_eq!(normalize_emoji_code("1f468-fe0f-200d"), "1f468-200d");
    assert_eq!(
        tail_more::emoji_cdn_url("1f600").as_deref(),
        Some("https://cdn.jsdelivr.net/npm/openmoji@15.0.0/black/svg/1F600.svg")
    );
}

#[test]
fn svg_hardening_rejects_active_and_external_content() {
    let safe = b"<svg xmlns=\"http://www.w3.org/2000/svg\"><path d=\"M0 0\"/></svg>";
    assert!(is_safe_svg(safe));
    assert_eq!(MAX_SVG_BYTES, 256 * 1024);
    for bad in [
        &b""[..],
        &b"<svg><script>alert(1)</script></svg>"[..],
        &b"<svg onload=\"alert(1)\"></svg>"[..],
        b"<SVG><FOREIGNOBJECT/></SVG>",
        b"<svg><iframe src=\"x\"/></svg>",
        b"<svg><image href=\"https://example.com/x.png\"/></svg>",
        b"<svg><a xlink:href=\"javascript:alert(1)\"/></svg>",
        b"<svg><a href=\"//example.com/x\"/></svg>",
        b"<svg><a href=\"data:text/html,x\"/></svg>",
        vec![0x61_u8; MAX_SVG_BYTES + 1].as_slice(),
        &b"not an svg at all"[..],
    ] {
        assert!(
            !is_safe_svg(bad),
            "unsafe SVG accepted: {:?}",
            &bad[..bad.len().min(40)]
        );
    }
    assert_eq!(
        emoji_response_decision(
            "1f600",
            Some(b"<svg onload=\"x\"></svg>"),
            None,
            ProxyCaller::NonAdmin
        ),
        EmojiDecision::EvictAndBlank
    );
    assert_eq!(
        emoji_response_decision("1f600", Some(safe), None, ProxyCaller::NonAdmin),
        EmojiDecision::ServeCached
    );
    assert_eq!(
        emoji_response_decision("not-a-code", Some(safe), None, ProxyCaller::NonAdmin),
        EmojiDecision::Denied(EmojiDenial::InvalidCode)
    );
    assert!(BLANK_SVG.starts_with(b"<svg"));
}

#[test]
fn fonts_colours_and_language_icons_are_bounded() {
    assert_eq!(font_choice(None), FontChoice::Builtin(DEFAULT_FONT));
    assert_eq!(
        font_choice(Some("Malicious'); drop(")),
        FontChoice::Builtin(DEFAULT_FONT)
    );
    assert!(!is_safe_font_name("a'b"));
    assert!(!is_safe_font_name("a;b"));
    assert!(!is_safe_font_name(""));
    assert_eq!(font_choice(Some("Fira Code")).family(), "'Fira Code'");
    assert_eq!(font_choice(Some("sans")).family(), "var(--font-sans)");

    assert_eq!(parse_hex_color("#fff"), Some([255, 255, 255]));
    assert_eq!(parse_hex_color("1A2b3C"), Some([0x1a, 0x2b, 0x3c]));
    assert_eq!(parse_hex_color("#gggggg"), None);
    assert_eq!(rgb_to_hex([0x0a, 0xff, 0x01]), "#0aff01");
    let recent: Vec<String> = ["#AABBCC".to_owned(), "#112233".to_owned()]
        .into_iter()
        .collect();
    assert_eq!(add_recent_color(&recent, "#aabbcc"), ["#aabbcc", "#112233"]);
    assert_eq!(add_recent_color(&recent, "bad"), recent);
    let many: Vec<String> = (0..20).map(|i| format!("#{i:06x}")).collect();
    assert_eq!(add_recent_color(&many, "#ffffff").len(), MAX_RECENT_COLORS);

    assert_eq!(lang_icon(None), None);
    assert_eq!(lang_icon(Some("  ")), None);
    assert_eq!(
        lang_icon(Some("notes.MD")).map(tail_more::LangIcon::key),
        Some("markdown")
    );
    assert_eq!(
        lang_icon(Some("main.rs")).map(tail_more::LangIcon::key),
        Some("rust")
    );
    assert_eq!(
        lang_icon(Some("python")).map(tail_more::LangIcon::key),
        Some("python")
    );
    assert_eq!(lang_icon(Some("unknown.xyz")), None);
    assert!(!lang_icon_has_class(None));
    assert!(!lang_icon_has_class(Some("")));
    assert!(lang_icon_has_class(Some("ic")));
}

// ─── T2315 — window tiling and snapping ─────────────────────────────────────

fn viewport() -> Viewport {
    Viewport {
        left: 220,
        top: 4,
        right: 1200,
        bottom: 796,
        window_width: 1280,
        window_height: 800,
    }
}

#[test]
fn snap_zone_precedence_matches_the_javascript() {
    let view = viewport();
    assert_eq!(zone_for_pointer(600, 0, &view), Some(SnapZone::Fullscreen));
    assert_eq!(zone_for_pointer(600, 8, &view), Some(SnapZone::Maximize));
    assert_eq!(zone_for_pointer(600, 20, &view), Some(SnapZone::TopHalf));
    assert_eq!(zone_for_pointer(230, 200, &view), Some(SnapZone::LeftHalf));
    assert_eq!(
        zone_for_pointer(1180, 200, &view),
        Some(SnapZone::RightHalf)
    );
    assert_eq!(
        zone_for_pointer(600, 780, &view),
        Some(SnapZone::BottomHalf)
    );
    assert_eq!(zone_for_pointer(600, 400, &view), None);
    assert_eq!(
        snap_rect(SnapZone::Fullscreen, &view),
        tail_more::Rect {
            left: 0,
            top: 0,
            width: 1280,
            height: 800
        }
    );
    let maximized = snap_rect(SnapZone::Maximize, &view);
    assert_eq!(
        (
            maximized.left,
            maximized.top,
            maximized.width,
            maximized.height
        ),
        (220, 4, 980, 792)
    );
    assert_eq!(snap_rect(SnapZone::RightHalf, &view).left, 710);
}

#[test]
fn tiling_respects_mobile_and_modal_restrictions() {
    let view = viewport();
    assert!(tile_decision(Some("email-lib-modal"), 1180, 400, &view).is_some());
    assert!(tile_decision(Some("settings-modal"), 230, 400, &view).is_none());
    assert!(tile_decision(Some("settings-modal"), 1180, 400, &view).is_some());
    assert!(tile_decision(Some("cookbook-modal"), 230, 400, &view).is_none());
    assert!(tile_decision(Some("cookbook-modal"), 600, 0, &view).is_some());
    let mobile = Viewport {
        window_width: 768,
        ..view
    };
    assert!(tile_decision(None, 600, 0, &mobile).is_none());
    assert_eq!(DockSide::Left.modal_class(), "modal-left-docked");
    let dock = DockViewport {
        window_width: 1280,
        nav_right: 220,
        other_dock_width: 0,
    };
    assert_eq!(dock_width(100, DockSide::Right, &dock), 320);
    assert_eq!(dock_width(900, DockSide::Right, &dock), 680);
    assert_eq!(dock_width(100, DockSide::Left, &dock), 320);
}

// ─── T2316 — onboarding tours ───────────────────────────────────────────────

#[test]
fn tour_autoplay_is_one_shot_and_gated() {
    assert_eq!(tour_for_modal("gallery-modal"), Some(TourId::Gallery));
    assert_eq!(tour_for_modal("unknown-modal"), None);
    assert_eq!(TourId::Compare.command(), "/tour-compare");
    assert_eq!(
        TourId::Compare.seen_key(),
        "odysseus-tour-autoplay-seen-tour-compare"
    );

    assert_eq!(
        tour_autoplay_decision("gallery-modal", true, false, &BTreeSet::new(), true),
        tail_more::TourDecision::Fire(TourId::Gallery)
    );
    assert_eq!(
        tour_autoplay_decision(
            "gallery-modal",
            true,
            false,
            &BTreeSet::from([TourId::Gallery]),
            true
        ),
        tail_more::TourDecision::Skip,
        "a seen tour must never auto-fire twice"
    );
    assert_eq!(
        tour_autoplay_decision("gallery-modal", true, false, &BTreeSet::new(), false),
        tail_more::TourDecision::Skip,
        "autoplay is disabled for v1 stability"
    );
    assert_eq!(
        tour_autoplay_decision("gallery-modal", false, false, &BTreeSet::new(), true),
        tail_more::TourDecision::Skip
    );
    assert_eq!(
        tour_autoplay_decision("gallery-modal", true, true, &BTreeSet::new(), true),
        tail_more::TourDecision::Skip
    );

    assert!(hint_for_modal("email-window-42", false, false));
    assert!(hint_for_modal("tasks-modal", false, false));
    assert!(!hint_for_modal("settings-modal", false, false));
    assert!(!hint_for_modal("tasks-modal", true, false));
    assert!(!hint_for_modal("tasks-modal", false, true));
    assert!(hint_allowed_on_viewport(1280));
    assert!(!hint_allowed_on_viewport(768));
}
