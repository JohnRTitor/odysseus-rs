//! Behavioural tests for the pure gallery-serving decisions.
//!
//! The module is included by path so this target stays runnable before the
//! orchestrator wires `pub mod gallery_serving;` into `domain/src/lib.rs`; the
//! code under test is exactly the file that will be wired in.

#[path = "../src/gallery_serving.rs"]
pub mod gallery_serving;

use std::path::{Component, Path};

use gallery_serving::*;

fn album<'a>(id: &'a str, owner: Option<&'a str>) -> Album<'a> {
    Album { id, owner }
}

fn image<'a>(
    id: &'a str,
    owner: Option<&'a str>,
    album_id: Option<&'a str>,
    filename: &'a str,
    active: bool,
) -> AlbumImage<'a> {
    AlbumImage {
        id,
        filename,
        owner,
        album_id,
        active,
    }
}

fn hash(len: usize, byte: char) -> String {
    std::iter::repeat_n(byte, len).collect()
}

// ── T1801: albums are owner-gated, and so is every image they touch ─────────

#[test]
fn t1801_album_access_requires_a_matching_owner() {
    assert_eq!(
        album_access(Some(&album("a1", Some("alice"))), Some("alice")),
        AlbumAccess::Allowed
    );
    for (owner, viewer) in [
        (Some("alice"), Some("bob")),
        (Some("alice"), None),
        (None, Some("alice")),
    ] {
        assert_eq!(
            album_access(Some(&album("a1", owner)), viewer),
            AlbumAccess::NotFound,
            "owner={owner:?} viewer={viewer:?}"
        );
    }
    assert_eq!(album_access(None, Some("alice")), AlbumAccess::NotFound);
}

#[test]
fn t1801_add_only_moves_images_the_caller_owns() {
    let owned = album("a1", Some("alice"));
    let images = [
        image("i1", Some("alice"), None, "one.png", true),
        image("i2", Some("alice"), Some("other"), "two.png", true),
        image("i3", Some("bob"), None, "three.png", true),
        image("i4", None, None, "shared.png", true),
    ];

    assert_eq!(
        album_membership_decision(
            Some(&owned),
            Some("alice"),
            &images,
            AlbumMembershipAction::Add
        ),
        AlbumMembershipDecision::Updated {
            image_ids: vec!["i1", "i2"]
        }
    );
    let bob_owned = album("a1", Some("bob"));
    assert_eq!(
        album_membership_decision(
            Some(&bob_owned),
            Some("bob"),
            &images,
            AlbumMembershipAction::Add
        ),
        AlbumMembershipDecision::Updated {
            image_ids: vec!["i3"]
        }
    );

    // A foreign or missing album denies the whole operation, even though
    // there are rows the caller owns.
    let foreign = album("a1", Some("bob"));
    assert_eq!(
        album_membership_decision(
            Some(&foreign),
            Some("alice"),
            &images,
            AlbumMembershipAction::Add
        ),
        AlbumMembershipDecision::Denied
    );
    assert_eq!(
        album_membership_decision(None, Some("alice"), &images, AlbumMembershipAction::Add),
        AlbumMembershipDecision::Denied
    );
    assert_eq!(
        album_membership_decision(Some(&owned), None, &images, AlbumMembershipAction::Add),
        AlbumMembershipDecision::Denied
    );
}

#[test]
fn t1801_remove_only_touches_owned_members_of_that_album() {
    let owned = album("a1", Some("alice"));
    let images = [
        image("i1", Some("alice"), Some("a1"), "one.png", true),
        image("i2", Some("alice"), Some("other"), "two.png", true),
        image("i3", Some("bob"), Some("a1"), "three.png", true),
    ];
    assert_eq!(
        album_membership_decision(
            Some(&owned),
            Some("alice"),
            &images,
            AlbumMembershipAction::Remove
        ),
        AlbumMembershipDecision::Updated {
            image_ids: vec!["i1"]
        }
    );
    let foreign = album("a1", Some("bob"));
    assert_eq!(
        album_membership_decision(
            Some(&foreign),
            Some("bob"),
            &images,
            AlbumMembershipAction::Remove
        ),
        AlbumMembershipDecision::Updated {
            image_ids: vec!["i3"]
        }
    );
}

#[test]
fn t1801_patch_cannot_file_an_image_into_a_foreign_album() {
    let albums = [
        album("mine", Some("alice")),
        album("theirs", Some("bob")),
        album("shared", None),
    ];
    assert_eq!(
        album_patch_decision(&albums, Some("alice"), None),
        AlbumPatchDecision::Unchanged
    );
    assert_eq!(
        album_patch_decision(&albums, Some("alice"), Some("")),
        AlbumPatchDecision::Clear
    );
    assert_eq!(
        album_patch_decision(&albums, Some("alice"), Some("mine")),
        AlbumPatchDecision::Set { album_id: "mine" }
    );
    for target in [Some("theirs"), Some("shared"), Some("missing")] {
        assert_eq!(
            album_patch_decision(&albums, Some("alice"), target),
            AlbumPatchDecision::Denied,
            "target={target:?}"
        );
    }
}

#[test]
fn t1801_members_cover_and_delete_are_owner_scoped() {
    assert_eq!(album_name_decision("  "), AlbumNameDecision::Missing);
    assert_eq!(
        album_name_decision("  Trip  "),
        AlbumNameDecision::Valid { name: "Trip" }
    );

    let images = [
        image("i1", Some("alice"), Some("a1"), "new.png", true),
        image("i2", Some("bob"), Some("a1"), "bob-new.png", true),
        image("i3", Some("alice"), Some("a1"), "old.png", false),
        image("i4", Some("alice"), Some("other"), "other.png", true),
    ];
    assert_eq!(
        album_members(&images, Some("alice"), "a1"),
        vec!["i1"],
        "only active rows owned by the viewer count"
    );
    assert_eq!(album_members(&images, Some("bob"), "a1"), vec!["i2"]);
    assert_eq!(
        album_members(&images, Some("nobody"), "a1"),
        Vec::<&str>::new()
    );

    // An explicit cover from another owner must not leak its filename.
    assert_eq!(
        album_cover(&images, Some("alice"), "a1", Some("i2")),
        Some("new.png")
    );
    assert_eq!(
        album_cover(&images, Some("alice"), "a1", Some("i1")),
        Some("new.png")
    );
    assert_eq!(
        album_cover(&images, Some("bob"), "a1", Some("i2")),
        Some("bob-new.png")
    );
    assert_eq!(
        album_cover(&images, Some("alice"), "a1", None),
        Some("new.png")
    );

    assert_eq!(
        unlink_on_album_delete(Some("alice"), "a1", &images),
        vec!["i1", "i3"],
        "deleting an album must not rewrite another owner's rows"
    );
    assert_eq!(
        unlink_on_album_delete(Some("bob"), "a1", &images),
        vec!["i2"]
    );
}

// ── T1802: content-hash names, confinement, immutable cache, row ownership ──

#[test]
fn t1802_filename_grammar_matches_python_regex() {
    for len in [GENERATED_HASH_MIN_LEN, 12, GENERATED_HASH_MAX_LEN] {
        for extension in GENERATED_IMAGE_EXTENSIONS {
            let name = format!("{}.{extension}", hash(len, 'a'));
            assert!(valid_generated_filename(&name), "{name}");
        }
    }
    for name in [
        format!("{}.png", hash(7, 'a')),
        format!("{}.png", hash(65, 'a')),
        format!("{}.png", hash(12, 'A')),
        format!("{}.png", hash(12, 'g')),
        format!("{}.bmp", hash(12, 'a')),
        format!("{}.png.jpg", hash(12, 'a')),
        format!("{}.PNG", hash(12, 'a')),
        format!("{}.png", "z".repeat(12)),
        String::new(),
        "..".to_owned(),
        "abcdef12 .png".to_owned(),
        "abcdef12é.png".to_owned(),
    ] {
        assert!(
            !valid_generated_filename(&name),
            "accepted invalid name {name:?}"
        );
    }
}

#[test]
fn t1802_confined_path_is_under_root_and_stable() {
    let root = Path::new("/srv/odysseus/data/generated_images");
    for name in [
        "../../secret.png",
        "../generated_images/secret.png",
        "/etc/passwd.png",
        "..\\..\\secret.png",
        "abcdef12/secret.png",
        "abcdef12..png",
        "abcdef12%2Fsecret.png",
        "abcdef12\0.png",
        "abcdef12.png/../secret.png",
        ".abcdef12.png",
        "ABCDEF12.png",
    ] {
        assert!(
            confined_generated_image_path(root, name).is_err(),
            "accepted escaping name {name:?}"
        );
    }

    let name = format!("{}.png", hash(12, 'b'));
    let path = confined_generated_image_path(root, &name).expect("valid name");
    let again = confined_generated_image_path(root, &name).expect("valid name");
    assert_eq!(path, again, "a content hash must always map to one path");
    assert_eq!(
        path.strip_prefix(root).expect("under root"),
        Path::new(&name)
    );
    assert!(
        path.components().all(|part| part != Component::ParentDir),
        "path escaped the generated-images root"
    );

    let other =
        confined_generated_image_path(root, &format!("{}.png", hash(12, 'c'))).expect("valid");
    assert_ne!(path, other, "different hashes must not alias");
    // A trailing separator on the configured root does not change the name.
    let with_slash =
        confined_generated_image_path(Path::new("/srv/odysseus/data/generated_images/"), &name)
            .expect("valid name");
    assert_eq!(
        with_slash
            .strip_prefix("/srv/odysseus/data/generated_images")
            .expect("under root"),
        Path::new(&name)
    );
}

#[test]
fn t1802_owner_is_verified_via_the_gallery_row() {
    let guessed = format!("{}.png", hash(12, 'f'));
    let bob_row = GalleryOwnership { owner: Some("bob") };

    // Alice guessed Bob's content hash: refuse, and do not confirm that a row
    // exists. Dropping the row check would serve the bytes here.
    assert_eq!(
        generated_image_decision(&guessed, Some("alice"), Some(&bob_row)),
        GeneratedImageDecision::NotFound
    );
    assert_eq!(
        generated_image_decision(&guessed, None, Some(&bob_row)),
        GeneratedImageDecision::NotFound,
        "an anonymous caller cannot claim an owned row"
    );
    assert_eq!(
        generated_image_decision(&guessed, Some("bob"), Some(&bob_row)),
        GeneratedImageDecision::Serve {
            filename: &guessed,
            media_type: "image/png"
        }
    );

    // Generated-but-not-yet-imported files have no row and stay reachable;
    // shared rows are visible to any named viewer.
    assert_eq!(
        generated_image_decision(&guessed, Some("alice"), None),
        GeneratedImageDecision::Serve {
            filename: &guessed,
            media_type: "image/png"
        }
    );
    let shared = GalleryOwnership { owner: None };
    assert_eq!(
        generated_image_decision(&guessed, Some("alice"), Some(&shared)),
        GeneratedImageDecision::Serve {
            filename: &guessed,
            media_type: "image/png"
        }
    );

    // Filename validation wins over the row check: invalid names are 400.
    assert_eq!(
        generated_image_decision("../../secret.png", Some("alice"), Some(&bob_row)),
        GeneratedImageDecision::InvalidFilename
    );
}

#[test]
fn t1802_headers_pin_immutable_cache_and_media_types() {
    assert_eq!(
        GENERATED_IMAGE_HEADERS,
        &[
            ("Cache-Control", "public, max-age=31536000, immutable"),
            ("X-Content-Type-Options", "nosniff"),
        ]
    );
    assert!(GENERATED_CACHE_CONTROL.contains("immutable"));
    assert!(GENERATED_CACHE_CONTROL.contains("max-age=31536000"));
    assert_eq!(GENERATED_NO_SNIFF, "nosniff");

    for (name, expected) in [
        ("abcdef12.png", "image/png"),
        ("abcdef12.jpg", "image/jpeg"),
        ("abcdef12.jpeg", "image/jpeg"),
        ("abcdef12.webp", "image/webp"),
        ("abcdef12.gif", "image/gif"),
        ("abcdef12.mp4", "video/mp4"),
        ("abcdef12.m4v", "video/mp4"),
        ("abcdef12.mov", "video/quicktime"),
        ("abcdef12.webm", "video/webm"),
        ("abcdef12.mkv", "video/x-matroska"),
        ("unexpected.txt", "application/octet-stream"),
    ] {
        assert_eq!(generated_media_type(name), expected, "{name}");
    }
}

// ── T1803: ZIP selection refuses foreign, hidden and unsafe files ───────────

#[test]
fn t1803_zip_requires_a_user_and_at_least_one_id() {
    let candidates = [ZipCandidate {
        id: "i1",
        owner: Some("alice"),
        filename: "one.png",
        prompt: "One",
    }];
    assert_eq!(
        select_zip_files(None, &["i1"], &candidates),
        Err(ZipError::Unauthenticated)
    );
    assert_eq!(
        select_zip_files(Some("alice"), &[], &candidates),
        Err(ZipError::NoIds)
    );
}

#[test]
fn t1803_zip_excludes_non_owned_hidden_and_unsafe_files() {
    let candidates = [
        ZipCandidate {
            id: "mine",
            owner: Some("alice"),
            filename: "mine.png",
            prompt: "Mine",
        },
        ZipCandidate {
            id: "theirs",
            owner: Some("bob"),
            filename: "theirs.png",
            prompt: "Theirs",
        },
        ZipCandidate {
            id: "hidden",
            owner: Some("alice"),
            filename: ".env.png",
            prompt: "Secret",
        },
        ZipCandidate {
            id: "traversal",
            owner: Some("alice"),
            filename: "../../etc/passwd.png",
            prompt: "Escape",
        },
        ZipCandidate {
            id: "shared",
            owner: None,
            filename: "shared.png",
            prompt: "Shared",
        },
    ];
    let all = ["mine", "theirs", "hidden", "traversal", "shared"];

    let selected = select_zip_files(Some("alice"), &all, &candidates).expect("one safe file");
    assert_eq!(selected.len(), 1, "only Alice's safe file may be packed");
    assert_eq!(selected[0].image_id, "mine");
    assert_eq!(selected[0].source_filename, "mine.png");
    assert_eq!(selected[0].archive_filename, "Mine.png");

    for excluded in ["theirs", "hidden", "traversal", "shared"] {
        assert_eq!(
            select_zip_files(Some("alice"), &[excluded], &candidates),
            Err(ZipError::NoFiles),
            "a request for only {excluded} must not produce a ZIP"
        );
    }
    assert_eq!(
        select_zip_files(Some("bob"), &["theirs"], &candidates)
            .expect("Bob's own file")
            .len(),
        1
    );
}

#[test]
fn t1803_gallery_filename_rejects_hidden_and_escaping_names() {
    assert_eq!(gallery_filename("photo-1.png"), Ok("photo-1.png"));
    assert_eq!(gallery_filename("photo.webp"), Ok("photo.webp"));
    for hidden in [".secret.png", "..", ".", "../secret.png"] {
        assert_eq!(
            gallery_filename(hidden),
            Err(GalleryFilenameError::Hidden),
            "{hidden:?}"
        );
    }
    for name in ["", "a/b.png", "a\\b.png", "naïve.png", "a\0.png"] {
        assert_eq!(
            gallery_filename(name),
            Err(GalleryFilenameError::Unsafe),
            "{name:?}"
        );
    }
    assert_eq!(
        gallery_filename(&"a".repeat(GALLERY_FILENAME_MAX_LEN + 1)),
        Err(GalleryFilenameError::TooLong)
    );
}

#[test]
fn t1803_archive_names_are_deterministic_and_collision_free() {
    let long_prompt = "x".repeat(ZIP_BASE_MAX_CHARS + 10);
    let candidates = [
        ZipCandidate {
            id: "i1",
            owner: Some("alice"),
            filename: "one.png",
            prompt: "same! name?",
        },
        ZipCandidate {
            id: "i2",
            owner: Some("alice"),
            filename: "two.png",
            prompt: "same! name?",
        },
        ZipCandidate {
            id: "i3",
            owner: Some("alice"),
            filename: "three.jpg",
            prompt: "same! name?",
        },
        ZipCandidate {
            id: "i4",
            owner: Some("alice"),
            filename: "four.png",
            prompt: &long_prompt,
        },
        ZipCandidate {
            id: "i5",
            owner: Some("alice"),
            filename: "five.png",
            prompt: "!!!",
        },
        ZipCandidate {
            id: "i6",
            owner: Some("alice"),
            filename: "six",
            prompt: "",
        },
    ];
    let ids = ["i1", "i2", "i3", "i4", "i5", "i6"];

    let first = select_zip_files(Some("alice"), &ids, &candidates).expect("selection");
    let second = select_zip_files(Some("alice"), &ids, &candidates).expect("selection");
    assert_eq!(
        first, second,
        "the same request must yield the same ZIP layout"
    );

    let names: Vec<&str> = first
        .iter()
        .map(|file| file.archive_filename.as_str())
        .collect();
    let long_name = format!("{}.png", "x".repeat(ZIP_BASE_MAX_CHARS));
    assert_eq!(
        names,
        vec![
            "same name.png",
            "same name-1.png",
            "same name.jpg",
            long_name.as_str(),
            "i5.png",
            "six.png",
        ]
    );

    // A requested id that is not present in the row set is simply skipped.
    assert_eq!(
        select_zip_files(Some("alice"), &["missing"], &candidates),
        Err(ZipError::NoFiles)
    );
}

// ── T1813: removed routes are disabled with a recorded reason ───────────────

#[test]
fn t1813_every_removed_endpoint_has_a_documented_reason() {
    let routes: Vec<&str> = REMOVED_ENDPOINTS.iter().map(|entry| entry.route).collect();
    assert_eq!(
        routes,
        vec![
            "/api/image/denoise",
            "/api/image/upscale-local",
            "/api/image/enhance-face",
        ]
    );

    let ids: Vec<&str> = REMOVED_ENDPOINTS
        .iter()
        .map(|entry| entry.feature_id)
        .collect();
    assert_eq!(ids, vec!["F166", "F167", "F170"]);

    for entry in REMOVED_ENDPOINTS {
        assert!(
            !entry.reason.is_empty(),
            "{} has no reason",
            entry.feature_id
        );
        assert!(
            entry.reason.len() > 100,
            "{} reason is too thin to document the removal",
            entry.feature_id
        );
        assert!(
            !entry.replacement.is_empty(),
            "{} must say what replaces it, even if the answer is nothing",
            entry.feature_id
        );
        let capability = endpoint_capability(entry.route);
        assert_eq!(
            capability,
            EndpointCapability::Disabled {
                reason: entry.reason,
                replacement: entry.replacement,
            },
            "{} must render disabled, not enabled",
            entry.feature_id
        );
        assert_eq!(
            removed_endpoint(entry.route).map(|found| found.feature_id),
            Some(entry.feature_id)
        );
    }
}

#[test]
fn t1813_reasons_name_the_missing_backend() {
    for (route, needle) in [
        ("/api/image/denoise", "Real-ESRGAN"),
        ("/api/image/upscale-local", "Real-ESRGAN"),
        ("/api/image/enhance-face", "GFPGAN"),
    ] {
        let endpoint = removed_endpoint(route).expect("removed route is in the table");
        assert!(
            endpoint.reason.contains(needle),
            "{route} must explain which backend is absent"
        );
        assert!(
            endpoint.reason.contains("Rust"),
            "{route} must state that no Rust path exists"
        );
        assert_ne!(endpoint_capability(route), EndpointCapability::Available);
    }
    // A route with no removal decision is genuinely available; the disabled
    // table does not blanket-disable the gallery.
    assert_eq!(
        endpoint_capability("/api/image/inpaint"),
        EndpointCapability::Available
    );
    assert_eq!(removed_endpoint("/api/image/inpaint"), None);
}
