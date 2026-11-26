//! Behavioural tests for the pure gallery policy decisions.
//!
//! The module is included by path so this target stays runnable before the
//! orchestrator wires `pub mod gallery_policy;` into `domain/src/lib.rs`; the
//! code under test is exactly the file that will be wired in.

#[path = "../src/gallery_policy.rs"]
pub mod gallery_policy;

use std::collections::BTreeSet;

use gallery_policy::*;

const HASH: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

fn stored<'a>(
    id: &'a str,
    owner: Option<&'a str>,
    file_hash: &'a str,
    state: RecordState,
) -> StoredImage<'a> {
    StoredImage {
        id,
        filename: "stored.png",
        file_hash,
        owner,
        state,
    }
}

// ── T1800: exact 100 MiB cap, EXIF decision, media classification ────────────

#[test]
fn t1800_size_cap_is_exact() {
    assert_eq!(GALLERY_UPLOAD_MAX_BYTES, 104_857_600);
    assert_eq!(
        check_upload_size(GALLERY_UPLOAD_MAX_BYTES),
        SizeDecision::WithinCap
    );
    assert_eq!(
        check_upload_size(GALLERY_UPLOAD_MAX_BYTES - 1),
        SizeDecision::WithinCap
    );
    assert_eq!(
        check_upload_size(GALLERY_UPLOAD_MAX_BYTES + 1),
        SizeDecision::TooLarge {
            limit: 104_857_600,
            actual: 104_857_601,
        }
    );
    assert_eq!(check_upload_size(0), SizeDecision::WithinCap);
}

#[test]
fn t1800_media_classification_and_exif_strip_decision() {
    for image in [
        "photo.PNG",
        "photo.JpG",
        "photo.jpeg",
        "photo.webp",
        "photo.gif",
        "no-extension",
    ] {
        assert_eq!(classify_media(image), MediaKind::Image, "{image}");
        // Served image content strips EXIF rather than shipping it to clients.
        assert_eq!(
            exif_decision(classify_media(image)),
            ExifDecision::Strip,
            "{image}"
        );
    }
    for video in ["clip.mp4", "clip.MOV", "clip.webm", "clip.mkv", "clip.m4v"] {
        assert_eq!(classify_media(video), MediaKind::Video, "{video}");
        assert_eq!(
            exif_decision(classify_media(video)),
            ExifDecision::Skip,
            "{video}"
        );
    }
    assert_eq!(classify_media("notes.txt"), MediaKind::Unsupported);
    assert_eq!(exif_decision(MediaKind::Unsupported), ExifDecision::Skip);
}

#[test]
fn t1800_upload_decision_respects_python_order() {
    let rows = [stored("existing", Some("alice"), HASH, RecordState::Active)];

    // The size gate fires before the duplicate check.
    assert_eq!(
        upload_decision(
            GALLERY_UPLOAD_MAX_BYTES + 1,
            HASH,
            "photo.txt",
            Some("alice"),
            &rows
        ),
        UploadDecision::TooLarge {
            limit: 104_857_600,
            actual: 104_857_601,
        }
    );
    // A duplicate is reported before an unsupported extension.
    assert_eq!(
        upload_decision(12, HASH, "photo.txt", Some("alice"), &rows),
        UploadDecision::Duplicate {
            id: "existing",
            filename: "stored.png",
        }
    );
    assert_eq!(
        upload_decision(12, "some-other-hash", "photo.txt", Some("alice"), &rows),
        UploadDecision::Unsupported
    );
    assert_eq!(
        upload_decision(12, "some-other-hash", "photo.jpg", Some("alice"), &rows),
        UploadDecision::Accept {
            exif: ExifDecision::Strip
        }
    );
    assert_eq!(
        upload_decision(12, "some-other-hash", "clip.mp4", Some("alice"), &rows),
        UploadDecision::Accept {
            exif: ExifDecision::Skip
        }
    );
}

#[test]
fn t1800_duplicate_requires_active_row_and_exact_hash() {
    let rows = [
        stored("trashed", Some("alice"), HASH, RecordState::Inactive),
        stored("other-hash", Some("alice"), "deadbeef", RecordState::Active),
    ];
    assert!(find_duplicate(&rows, HASH, Some("alice")).is_none());
    assert!(find_duplicate(&rows, "deadbeef", Some("alice")).is_some());

    // Single-user mode (owner = None) is not owner-filtered in Python.
    assert!(find_duplicate(&rows, "deadbeef", None).is_some());
}

// ── T1819: de-duplication must never cross owners ────────────────────────────

#[test]
fn t1819_dedupe_cannot_cross_owners() {
    // Alice's existing row. Bob uploads the very same SHA-256.
    let rows = [stored("alice-1", Some("alice"), HASH, RecordState::Active)];

    assert_eq!(
        find_duplicate(&rows, HASH, Some("alice")).map(|row| row.id),
        Some("alice-1")
    );
    assert!(find_duplicate(&rows, HASH, Some("bob")).is_none());
    assert!(
        find_duplicate(&rows, HASH, Some("bob")).is_none(),
        "dropping the owner from the dedupe key would leak Alice's row to Bob"
    );

    // The decision layer must preserve that separation, not just the lookup.
    assert_eq!(
        upload_decision(1024, HASH, "photo.png", Some("bob"), &rows),
        UploadDecision::Accept {
            exif: ExifDecision::Strip
        }
    );
    assert_eq!(
        upload_decision(1024, HASH, "photo.png", Some("alice"), &rows),
        UploadDecision::Duplicate {
            id: "alice-1",
            filename: "stored.png",
        }
    );

    // A named caller's row is never a duplicate for a different named caller.
    // Shared (owner-less) rows are likewise excluded from the upload dedupe:
    // Python filters `GalleryImage.owner == user` exactly here (unlike the
    // endpoint visibility query, which includes shared rows).
    let with_shared = [
        stored("shared", None, HASH, RecordState::Active),
        stored("bob-1", Some("bob"), HASH, RecordState::Active),
    ];
    assert!(find_duplicate(&with_shared, HASH, Some("alice")).is_none());
    assert_eq!(
        find_duplicate(&with_shared, HASH, Some("bob")).map(|row| row.id),
        Some("bob-1")
    );
    // Single-user mode (no owner) still sees the shared row.
    assert_eq!(
        find_duplicate(&with_shared, HASH, None).map(|row| row.id),
        Some("shared")
    );
}

// ── T1818: a proxy target must resolve to a registered endpoint ──────────────

fn endpoints<'a>() -> [ImageEndpoint<'a>; 4] {
    [
        ImageEndpoint {
            owner: Some("alice"),
            base_url: "http://localhost:7860/v1/",
            model: EndpointModel::Image,
            state: EndpointState::Enabled,
        },
        ImageEndpoint {
            owner: None,
            base_url: "https://shared.example/v1",
            model: EndpointModel::Image,
            state: EndpointState::Enabled,
        },
        ImageEndpoint {
            owner: Some("alice"),
            base_url: "http://disabled.example/v1",
            model: EndpointModel::Image,
            state: EndpointState::Disabled,
        },
        ImageEndpoint {
            owner: Some("alice"),
            base_url: "http://llm.example/v1",
            model: EndpointModel::Other,
            state: EndpointState::Enabled,
        },
    ]
}

#[test]
fn t1818_unregistered_endpoint_is_refused() {
    let endpoints = endpoints();
    // The raw request-body value is never treated as an outbound base.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "http://attacker.example/v1",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Unregistered
    );
    // Near misses must not resolve: host suffix, scheme change, empty base.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "http://localhost:7861",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Unregistered
    );
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "https://localhost:7860",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Unregistered
    );
    assert_eq!(
        resolve_proxy_target(&endpoints, "   ", Some("alice"), CallerRole::User),
        ProxyTargetDecision::Unregistered
    );

    // Disabled rows and non-image rows are not registered proxy targets.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "http://disabled.example",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Unregistered
    );
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "http://llm.example",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Unregistered
    );
}

#[test]
fn t1818_admins_are_not_exempt_from_registration() {
    let endpoints = endpoints();
    for role in [CallerRole::Admin, CallerRole::User] {
        assert_eq!(
            resolve_proxy_target(
                &endpoints,
                "http://attacker.example/v1",
                Some("alice"),
                role
            ),
            ProxyTargetDecision::Unregistered,
            "admin bypass must not resolve an unregistered URL"
        );
    }
    // Admin privilege does not widen visibility to another owner's row either.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "http://localhost:7860",
            Some("bob"),
            CallerRole::Admin
        ),
        ProxyTargetDecision::Unregistered
    );
}

#[test]
fn t1818_registered_target_uses_canonical_db_base() {
    let endpoints = endpoints();
    // `/v1`, trailing slash and surrounding whitespace all normalize away.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            " http://localhost:7860/v1/ ",
            Some("alice"),
            CallerRole::User
        ),
        ProxyTargetDecision::Registered {
            base_url: "http://localhost:7860/v1"
        }
    );
    // Shared row is a fallback for a viewer without a matching own row.
    assert_eq!(
        resolve_proxy_target(
            &endpoints,
            "https://shared.example",
            Some("bob"),
            CallerRole::User
        ),
        ProxyTargetDecision::Registered {
            base_url: "https://shared.example/v1"
        }
    );
    // A viewer's own row wins over a shared row with an identical base.
    let collision = [
        ImageEndpoint {
            owner: None,
            base_url: "http://same.example/v1",
            model: EndpointModel::Image,
            state: EndpointState::Enabled,
        },
        ImageEndpoint {
            owner: Some("alice"),
            base_url: "http://same.example/v1",
            model: EndpointModel::Image,
            state: EndpointState::Enabled,
        },
    ];
    assert_eq!(
        resolve_proxy_target(
            &collision,
            "http://same.example",
            Some("alice"),
            CallerRole::Admin
        ),
        ProxyTargetDecision::Registered {
            base_url: "http://same.example/v1"
        }
    );
}

#[test]
fn t1818_path_allowlist_blocks_unregistered_paths() {
    for path in GALLERY_ENDPOINT_PATHS {
        let joined = join_checked_endpoint("http://localhost:7860/v1", path);
        assert_eq!(joined, Ok(format!("http://localhost:7860/v1{path}")));
    }
    assert_eq!(
        join_checked_endpoint("http://localhost/v1", "/arbitrary/user/path"),
        Err(EndpointPathError::UnregisteredPath)
    );
    assert_eq!(
        join_checked_endpoint("http://localhost/v1", ""),
        Err(EndpointPathError::UnregisteredPath)
    );
    assert_eq!(
        join_checked_endpoint("http://localhost/v1", "https://evil.test/steal"),
        Err(EndpointPathError::UnregisteredPath)
    );
}

// ── T1804: AI tagging, deterministic tag dedupe and clear ────────────────────

#[test]
fn t1804_ai_tags_are_lowercased_stripped_and_capped() {
    let raw = "  DOG , , Cat , sunset  ";
    assert_eq!(ai_tags_from_model_output(raw), "dog, cat, sunset");
    assert_eq!(ai_tags_from_model_output("  , , "), "");

    let many = (0..35)
        .map(|i| format!(" tag{i} "))
        .collect::<Vec<_>>()
        .join(",");
    let cleaned = ai_tags_from_model_output(&many);
    let tags: Vec<&str> = cleaned.split(", ").collect();
    assert_eq!(tags.len(), MAX_AI_TAGS);
    assert_eq!(tags[0], "tag0");
    assert_eq!(tags[MAX_AI_TAGS - 1], "tag29");
}

#[test]
fn t1804_patch_dedupes_with_python_case_folding() {
    let state = TagState {
        user_tags: String::new(),
        ai_tags: "Dog, sunset".to_owned(),
    };
    let patched = patch_user_tags(&state, " DOG , Beach, beach, SUNSET ,Cat ");
    assert_eq!(patched.user_tags, "Beach, Cat");
    assert_eq!(patched.ai_tags, "Dog, sunset");

    // PATCH still de-duplicates internally with no AI tags present.
    let empty_ai = TagState {
        user_tags: String::new(),
        ai_tags: String::new(),
    };
    assert_eq!(
        patch_user_tags(&empty_ai, "Café, café, CAFÉ").user_tags,
        "Café"
    );
    // Python uses str.lower(), which distinguishes these from casefold().
    let sharp_s = patch_user_tags(&empty_ai, "STRASSE, Straße");
    assert_eq!(sharp_s.user_tags, "STRASSE, Straße");
}

#[test]
fn t1804_dedupe_tags_is_deterministic_and_counts_removed() {
    let state = TagState {
        user_tags: " DOG , Beach, dog, sunset , BEACH ".to_owned(),
        ai_tags: "dog, Sunset".to_owned(),
    };
    let result = dedupe_tags(&state);
    assert_eq!(result.state.user_tags, "Beach");
    assert_eq!(result.state.ai_tags, "dog, Sunset");
    assert_eq!(result.tags_removed, 4);
    // Repeat passes are stable: the tag state is unchanged and nothing more is
    // removed (the removal count deliberately describes only this pass).
    let again = dedupe_tags(&result.state);
    assert_eq!(again.state, result.state);
    assert_eq!(again.tags_removed, 0);

    // With no AI tags the row is skipped entirely (internal dupes survive).
    let no_ai = TagState {
        user_tags: "dog, DOG".to_owned(),
        ai_tags: " , ".to_owned(),
    };
    let skipped = dedupe_tags(&no_ai);
    assert_eq!(
        skipped,
        DedupeResult {
            state: no_ai,
            tags_removed: 0
        }
    );
}

#[test]
fn t1804_clear_one_field_leaves_the_other_intact() {
    let state = TagState {
        user_tags: "beach, cat".to_owned(),
        ai_tags: "sunset".to_owned(),
    };
    assert_eq!(
        clear_tags(&state, TagField::User),
        TagState {
            user_tags: String::new(),
            ai_tags: "sunset".to_owned(),
        }
    );
    assert_eq!(
        clear_tags(&state, TagField::Ai),
        TagState {
            user_tags: "beach, cat".to_owned(),
            ai_tags: String::new(),
        }
    );

    // Clearing an already-empty field is a no-op for both fields.
    let empty = TagState::default();
    assert_eq!(clear_tags(&empty, TagField::User), empty);
    assert_eq!(clear_tags(&empty, TagField::Ai), empty);
}

// ── T1809: generate_image is a fenced tag, never a native schema ─────────────

// Read as source text: the domain crate must not depend on the tools crate.
const TOOLS_SCHEMAS: &str = include_str!("../../tools/src/schemas.rs");

#[test]
fn t1809_generate_image_is_absent_from_native_schemas() {
    // Native schemas are declared as `ToolSchema { name: "..." }`. None may be
    // `generate_image`: it has no Rust backend, so advertising it would present
    // a stub as working (N2). It stays a fenced tag only.
    assert!(!TOOLS_SCHEMAS.contains("name: \"generate_image\""));
    assert!(TOOLS_SCHEMAS.contains("\"generate_image\""));

    // Every other native schema name is still present, so this pin cannot be
    // satisfied by emptying the table.
    let names: BTreeSet<&str> = TOOLS_SCHEMAS
        .lines()
        .filter_map(|line| line.trim().strip_prefix("name: \""))
        .filter_map(|rest| rest.split_once('"').map(|(name, _)| name))
        .collect();
    assert!(names.contains("bash"));
    assert!(names.contains("edit_image"));
    assert!(!names.contains("generate_image"));
}

// ── layout guard for the borrowed endpoint view ──────────────────────────────

#[test]
fn endpoint_view_stays_small() {
    assert!(std::mem::size_of::<ImageEndpoint<'_>>() <= 64);
}
