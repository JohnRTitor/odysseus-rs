//! Behavioural tests for the pure upload policies in `upload_policy.rs`.
//!
//! The source is included by path so these tests compile before the crate's
//! module list is wired up. Everything is a constant: no clock, no socket, no
//! database, no random id. The cases come from the Python sources named in the
//! module docs, especially `tests/test_upload_multifile.py`,
//! `tests/test_upload_content_detection_magic.py` and
//! `tests/test_attachment_refs.py`.
//!
//! The five critical invariants each have a test that would fail if the policy
//! were stubbed: owner mismatch is 404 (never 403), a missing referenced upload
//! raises, unverified integrity is 503 (never a partial cleanup), magic bytes
//! beat a misleading extension, and the rate limit has one documented value.

#[path = "../src/upload_policy.rs"]
pub mod upload_policy;

use {
    std::collections::{BTreeMap, BTreeSet},
    upload_policy::{
        AcceptedUpload, AccessDecision, CLEANUP_DAYS, CleanupIndexRow, CleanupVerdict, DedupeRow,
        IndexIntegrity, MAX_CONCURRENT_UPLOADS, MAX_FILES_PER_BATCH, MediaTypeError,
        NOSNIFF_HEADER_NAME, NOSNIFF_HEADER_VALUE, PathState, PolicyStatus, Privilege,
        ReferenceError, ReferenceSnapshot, Reservation, SkipReason, SniffedFormat, StoredUpload,
        THUMBNAIL_JPEG_QUALITY, THUMBNAIL_MAX_PX, ThrottleDecision, ThumbnailDecision,
        UPLOAD_RATE_LIMIT, UPLOAD_RATE_WINDOW_SECS, UnavailableReason, UploadRejection,
        access_decision, cleanup_verdict, concurrency_decision, count_recent_uploads, dedupe_plan,
        detect_content_type, extract_internal_upload_ids, extract_upload_ids, is_safe_file_type,
        is_valid_upload_id, media_type_for, new_upload_id, parse_upload_id, rate_limit_decision,
        reserve_references, reserve_upload_references, secure_filename, sniff_format,
        thumbnail_decision, validate_upload,
    },
};

// 1x1 PNG from tests/test_upload_content_detection_magic.py:20-24.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\
                    \x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc\x00\
                    \x01\x00\x00\x05\x00\x01\r\n-\xb4\x00\x00\x00\x00IEND\xaeB`\x82";
const JPEG: &[u8] = b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00";
const HEX: &str = "0123456789abcdef0123456789abcdef";
const OTHER_HEX: &str = "fedcba9876543210fedcba9876543210";

fn row<'a>(
    key: &'a str,
    id: &'a str,
    path: &'a str,
    owner: Option<&'a str>,
    checksum: Option<&'a str>,
) -> CleanupIndexRow<'a> {
    CleanupIndexRow {
        key,
        id,
        path,
        owner,
        checksum,
        lifecycle_complete: true,
        recently_active: false,
    }
}

// ─── T1002 — one documented rate limit ──────────────────────────────────────

#[test]
fn rate_limit_is_single_documented_value_of_sixty() {
    // The stale config.py:96 value of 5 is NOT the authoritative one. This
    // assertion flips if anyone reintroduces the inconsistency.
    assert_eq!(UPLOAD_RATE_LIMIT, 60);
    assert_eq!(UPLOAD_RATE_WINDOW_SECS, 60.0);
    assert_eq!(MAX_CONCURRENT_UPLOADS, 3);
    assert_eq!(MAX_FILES_PER_BATCH, 10);
    // A full composer batch must fit inside one window (issue #1346).
    const { assert!(UPLOAD_RATE_LIMIT >= MAX_FILES_PER_BATCH) };

    assert_eq!(rate_limit_decision(59), ThrottleDecision::Allowed);
    assert_eq!(rate_limit_decision(60), ThrottleDecision::Rejected);
    assert_eq!(rate_limit_decision(59).status().as_u16(), 200);
    assert_eq!(rate_limit_decision(60).status().as_u16(), 429);

    assert_eq!(concurrency_decision(2), ThrottleDecision::Allowed);
    assert_eq!(concurrency_decision(3), ThrottleDecision::Rejected);
    assert_eq!(concurrency_decision(3).status().as_u16(), 429);
}

#[test]
fn concurrency_count_ignores_the_current_batch_size() {
    // test_upload_multifile.py:34-41 — only genuine prior events count.
    assert_eq!(count_recent_uploads(&[], 1_000.0, 10.0), 0);
    assert_eq!(
        count_recent_uploads(&[999.0, 998.0, 997.0], 1_000.0, 10.0),
        3
    );
    assert_eq!(count_recent_uploads(&[999.0, 950.0], 1_000.0, 10.0), 1);
    assert_eq!(count_recent_uploads(&[989.0], 1_000.0, 10.0), 0);
}

// ─── T1004 — download / thumbnail / owner mismatch ──────────────────────────

#[test]
fn owner_mismatch_is_404_never_403() {
    let mismatch = access_decision(true, Some("alice"), Some("bob"), Privilege::Caller);
    assert_eq!(mismatch, AccessDecision::OwnerMismatch);
    assert_eq!(mismatch.status().as_u16(), 404);
    assert_ne!(mismatch.status().as_u16(), 403);
    assert!(!mismatch.is_allowed());

    // Missing metadata is indistinguishable from a foreign owner.
    let no_metadata = access_decision(true, Some("alice"), None, Privilege::Caller);
    assert_eq!(no_metadata.status().as_u16(), 404);

    // The only 403 is a caller with no identity at all, decided before lookup.
    let anonymous = access_decision(true, None, None, Privilege::Caller);
    assert_eq!(anonymous, AccessDecision::Unauthenticated);
    assert_eq!(anonymous.status().as_u16(), 403);

    assert_eq!(
        access_decision(true, Some("alice"), Some("bob"), Privilege::Administrator),
        AccessDecision::Allowed
    );
    assert_eq!(
        access_decision(true, Some("alice"), Some("alice"), Privilege::Caller),
        AccessDecision::Allowed
    );
    assert_eq!(
        access_decision(false, None, Some("bob"), Privilege::Caller),
        AccessDecision::Allowed
    );
}

#[test]
fn thumbnails_are_generated_only_for_images_and_marked_nosniff() {
    assert_eq!(
        thumbnail_decision(true, "image/png"),
        ThumbnailDecision::GenerateJpeg
    );
    assert_eq!(
        thumbnail_decision(true, "image/jpeg"),
        ThumbnailDecision::GenerateJpeg
    );
    assert_eq!(
        thumbnail_decision(false, "image/png"),
        ThumbnailDecision::FullSize
    );
    assert_eq!(
        thumbnail_decision(true, "application/pdf"),
        ThumbnailDecision::FullSize
    );
    assert_eq!(THUMBNAIL_MAX_PX, 320);
    assert_eq!(THUMBNAIL_JPEG_QUALITY, 80);
    assert_eq!(NOSNIFF_HEADER_NAME, "x-content-type-options");
    assert_eq!(NOSNIFF_HEADER_VALUE, "nosniff");
}

// ─── T1000 — ids, filenames, magic bytes, save decisions, dedupe ─────────────

#[test]
fn upload_ids_require_thirty_two_hex_digits_and_an_alnum_extension() {
    assert!(is_valid_upload_id(HEX));
    assert!(is_valid_upload_id(&format!("{HEX}.png")));
    assert!(is_valid_upload_id(&format!("{HEX}.PNG1")));
    assert!(!is_valid_upload_id(&format!("{HEX}.jpg-1")));
    assert!(!is_valid_upload_id(&format!("{HEX}.")));
    assert!(!is_valid_upload_id("0123456789abcdef"));
    assert!(!is_valid_upload_id(""));
    assert!(!is_valid_upload_id("../../etc/passwd"));

    assert_eq!(
        parse_upload_id(HEX).map(|id| id.as_str().to_owned()),
        Some(HEX.to_owned())
    );
    assert!(parse_upload_id("not-an-id").is_none());
}

#[test]
fn new_upload_id_sanitizes_the_extension_so_the_id_stays_valid() {
    assert_eq!(
        new_upload_id(HEX, "diagram.png").map(|id| id.as_str().to_owned()),
        Some(format!("{HEX}.png"))
    );
    assert_eq!(
        new_upload_id(HEX, "photo.jpg-1").map(|id| id.as_str().to_owned()),
        Some(format!("{HEX}.jpg1"))
    );
    assert_eq!(
        new_upload_id(HEX, "draft.v1_final").map(|id| id.as_str().to_owned()),
        Some(format!("{HEX}.v1final"))
    );
    // Extensionless files get a bare hex id that still passes validation.
    let bare = new_upload_id(HEX, "Dockerfile");
    assert_eq!(
        bare.as_ref().map(upload_policy::UploadId::as_str),
        Some(HEX)
    );
    assert!(bare.is_some_and(|id| is_valid_upload_id(id.as_str())));
    assert!(new_upload_id("too-short", "x.png").is_none());
}

#[test]
fn secure_filename_follows_the_python_sanitiser() {
    assert_eq!(secure_filename("diagram.png"), "diagram.png");
    assert_eq!(secure_filename("my photo.PNG"), "my_photo.PNG");
    assert_eq!(secure_filename("..hidden"), "hidden");
    assert_eq!(secure_filename("../../etc/passwd"), "_.._etc_passwd");
    assert_eq!(secure_filename("résumé.png"), "resume.png");
    assert_eq!(secure_filename("   "), "unnamed");
    assert_eq!(secure_filename(""), "unnamed");
}

#[test]
fn magic_bytes_override_a_misleading_extension() {
    assert_eq!(sniff_format(PNG), Some(SniffedFormat::Png));
    assert_eq!(sniff_format(JPEG), Some(SniffedFormat::Jpeg));
    assert_eq!(sniff_format(b"plain text"), None);
    // test_upload_content_detection_magic.py:38-46.
    assert_eq!(detect_content_type(PNG, "payload.bin"), "image/png");
    assert_eq!(detect_content_type(JPEG, "photo.png"), "image/jpeg");
    assert_eq!(media_type_for(PNG, "payload.bin"), Ok("image/png"));
}

#[test]
fn png_extension_over_jpeg_bytes_is_refused_not_served_as_png() {
    assert_eq!(
        media_type_for(JPEG, "photo.png"),
        Err(MediaTypeError::Mismatch {
            declared: "image/png",
            detected: "image/jpeg",
        })
    );
    // The bytes still decide the real type for callers that only sniff.
    assert_eq!(detect_content_type(JPEG, "photo.png"), "image/jpeg");
}

#[test]
fn unsafe_types_and_extensions_are_refused() {
    assert!(!is_safe_file_type("application/javascript", "payload.txt"));
    assert!(!is_safe_file_type(
        "application/x-executable",
        "payload.bin"
    ));
    assert!(!is_safe_file_type("text/plain", "payload.exe"));
    assert!(is_safe_file_type("image/png", "diagram.png"));
    assert_eq!(
        media_type_for(b"MZ\x90\x00", "payload.exe"),
        Err(MediaTypeError::Unsafe {
            mime: "application/octet-stream",
            filename: "payload.exe".to_owned(),
        })
    );
}

#[test]
fn save_validation_rejects_empty_oversized_and_misleading_uploads() {
    assert_eq!(
        validate_upload(b"", "empty.txt", 100),
        Err(UploadRejection::Empty)
    );
    assert_eq!(
        validate_upload(b"12345", "big.txt", 4),
        Err(UploadRejection::TooLarge { size: 5, limit: 4 })
    );
    assert_eq!(
        validate_upload(PNG, "diagram.png", 4096),
        Ok(AcceptedUpload {
            safe_name: "diagram.png".to_owned(),
            content_type: "image/png",
        })
    );
    assert_eq!(
        validate_upload(JPEG, "diagram.png", 4096),
        Err(UploadRejection::Media(MediaTypeError::Mismatch {
            declared: "image/png",
            detected: "image/jpeg",
        }))
    );
    assert_eq!(UploadRejection::Empty.status().as_u16(), 400);
}

#[test]
fn dedupe_reuses_live_rows_and_drops_stale_ones_for_the_same_owner() {
    let duplicate = vec![DedupeRow {
        key: "alice:hash",
        id: HEX,
        hash: "hash",
        owner: Some("alice"),
        path_state: PathState::PresentInRoot,
    }];
    assert_eq!(
        dedupe_plan("hash", Some("alice"), duplicate),
        upload_policy::DedupePlan::Duplicate {
            key: "alice:hash".to_owned(),
            id: HEX.to_owned(),
        }
    );

    let mixed = vec![
        DedupeRow {
            key: "bob:hash",
            id: OTHER_HEX,
            hash: "hash",
            owner: Some("bob"),
            path_state: PathState::PresentInRoot,
        },
        DedupeRow {
            key: "alice:missing",
            id: HEX,
            hash: "hash",
            owner: Some("alice"),
            path_state: PathState::Missing,
        },
        DedupeRow {
            key: "alice:outside",
            id: HEX,
            hash: "hash",
            owner: Some("alice"),
            path_state: PathState::OutsideRoot,
        },
    ];
    assert_eq!(
        dedupe_plan("hash", Some("alice"), mixed),
        upload_policy::DedupePlan::New {
            stale_keys: vec!["alice:missing".to_owned(), "alice:outside".to_owned()],
        }
    );
    assert_eq!(
        dedupe_plan("hash", Some("alice"), Vec::<DedupeRow<'_>>::new()),
        upload_policy::DedupePlan::New {
            stale_keys: Vec::new()
        }
    );
}

// ─── T1009 — reference extraction and reservation ────────────────────────────

#[test]
fn extraction_distinguishes_explicit_references_from_bare_checksums() {
    let text = format!("See odysseus://attachment/{HEX}.png and /api/upload/{OTHER_HEX}");
    let internal = extract_internal_upload_ids(&text);
    assert!(internal.contains(&format!("{HEX}.png")));
    assert!(internal.contains(OTHER_HEX));

    let prose = format!("sha256 checksum {HEX} in ordinary prose");
    // Cleanup's conservative scan keeps it...
    assert!(extract_upload_ids(&prose).contains(HEX));
    // ...but write-time reservation does not treat a random digest as a ref.
    assert!(extract_internal_upload_ids(&prose).is_empty());

    let pdf = format!(r#"<!-- pdf_form_source upload_id="{HEX}" >"#);
    assert!(extract_internal_upload_ids(&pdf).contains(HEX));
    let attachment_line = format!("[Attachment: report.pdf | id={HEX} | mime=application/pdf]");
    assert!(extract_internal_upload_ids(&attachment_line).contains(HEX));
    let legacy = format!("<!-- pdf_source upload_id='{OTHER_HEX}' -->");
    assert!(extract_internal_upload_ids(&legacy).contains(OTHER_HEX));
}

#[test]
fn missing_referenced_upload_raises_instead_of_being_dropped() {
    let referenced = BTreeSet::from([HEX.to_owned(), OTHER_HEX.to_owned()]);
    let live = BTreeMap::from([
        (
            HEX.to_owned(),
            StoredUpload {
                owner: Some("alice".to_owned()),
            },
        ),
        (
            OTHER_HEX.to_owned(),
            StoredUpload {
                owner: Some("alice".to_owned()),
            },
        ),
    ]);
    let all = reserve_references(&referenced, Some("alice"), |id| live.get(id).cloned());
    assert_eq!(all.as_ref().map(Reservation::ids).map(BTreeSet::len), Ok(2));

    // One upload vanished: reservation must fail, never return a partial set.
    let partial = BTreeMap::from([(
        HEX.to_owned(),
        StoredUpload {
            owner: Some("alice".to_owned()),
        },
    )]);
    let error = reserve_references(&referenced, Some("alice"), |id| partial.get(id).cloned())
        .expect_err("a missing reference must refuse the write");
    assert_eq!(error, ReferenceError::Missing(OTHER_HEX.to_owned()));
    assert_eq!(error.status().as_u16(), 404);

    // The same refusal propagates from persisted-text extraction.
    let text = format!("odysseus://attachment/{OTHER_HEX}");
    let from_text =
        reserve_upload_references(&[&text], Some("alice"), |id| partial.get(id).cloned())
            .expect_err("a referenced upload gone from the index must raise");
    assert_eq!(from_text, ReferenceError::Missing(OTHER_HEX.to_owned()));
}

#[test]
fn reservation_refuses_invalid_ids_and_foreign_owners() {
    let bad = BTreeSet::from(["not-canonical".to_owned()]);
    let error = reserve_references(&bad, Some("alice"), |_| None)
        .expect_err("non-canonical references must be refused");
    assert_eq!(error, ReferenceError::Invalid("not-canonical".to_owned()));
    assert_eq!(error.status().as_u16(), 400);

    let referenced = BTreeSet::from([HEX.to_owned()]);
    let foreign = BTreeMap::from([(
        HEX.to_owned(),
        StoredUpload {
            owner: Some("bob".to_owned()),
        },
    )]);
    let error = reserve_references(&referenced, Some("alice"), |id| foreign.get(id).cloned())
        .expect_err("a foreign upload must not be reserved");
    assert_eq!(error, ReferenceError::OwnerMismatch(HEX.to_owned()));
    assert_eq!(error.status().as_u16(), 404);
}

// ─── T1005 — reference-safe cleanup ─────────────────────────────────────────

fn snapshot(ids: &[&str], hashes: &[&str]) -> ReferenceSnapshot {
    ReferenceSnapshot::Complete {
        ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        hashes: hashes.iter().map(|hash| (*hash).to_owned()).collect(),
    }
}

#[test]
fn deletable_candidate_is_only_removed_with_complete_truth() {
    let path = format!("/data/uploads/2026/11/26/{HEX}");
    let rows = [row("alice:sha", HEX, &path, Some("alice"), Some("sha"))];
    let empty = snapshot(&[], &[]);
    let deletable = cleanup_verdict(IndexIntegrity::Verified, &empty, HEX, &path, &rows);
    assert_eq!(
        deletable,
        CleanupVerdict::Delete {
            keys: vec!["alice:sha".to_owned()]
        }
    );
    assert_eq!(deletable.status().as_u16(), 200);
    assert_eq!(CLEANUP_DAYS, 30);
}

#[test]
fn unverified_index_integrity_is_503_not_a_partial_cleanup() {
    let path = format!("/data/uploads/2026/11/26/{HEX}");
    let rows = [row("alice:sha", HEX, &path, Some("alice"), Some("sha"))];
    // The same candidate is deletable with verified truth — so a stub that
    // always returns Unavailable would fail the sibling test above.
    let degraded = cleanup_verdict(
        IndexIntegrity::Unverified,
        &snapshot(&[], &[]),
        HEX,
        &path,
        &rows,
    );
    assert_eq!(
        degraded,
        CleanupVerdict::Unavailable(UnavailableReason::IndexIntegrity)
    );
    assert_eq!(degraded.status().as_u16(), 503);
    assert_ne!(degraded.status().as_u16(), 200);
}

#[test]
fn unavailable_reference_snapshot_is_503_not_a_partial_cleanup() {
    let path = format!("/data/uploads/2026/11/26/{HEX}");
    let rows = [row("alice:sha", HEX, &path, Some("alice"), Some("sha"))];
    let degraded = cleanup_verdict(
        IndexIntegrity::Verified,
        &ReferenceSnapshot::Unavailable,
        HEX,
        &path,
        &rows,
    );
    assert_eq!(
        degraded,
        CleanupVerdict::Unavailable(UnavailableReason::ReferenceDiscovery)
    );
    assert_eq!(degraded.status().as_u16(), 503);
}

#[test]
fn ambiguous_or_recent_or_referenced_rows_are_kept() {
    let path = format!("/data/uploads/2026/11/26/{HEX}");
    let other_path = "/data/uploads/2026/11/25/other";
    let clean = snapshot(&[], &[]);

    assert_eq!(
        cleanup_verdict(IndexIntegrity::Verified, &clean, "bad-id", &path, &[]),
        CleanupVerdict::Keep(SkipReason::InvalidId)
    );
    assert_eq!(
        cleanup_verdict(IndexIntegrity::Verified, &clean, HEX, &path, &[]),
        CleanupVerdict::Keep(SkipReason::NoAuthoritativeRows)
    );

    let referenced_by_id = snapshot(&[HEX], &[]);
    assert_eq!(
        cleanup_verdict(
            IndexIntegrity::Verified,
            &referenced_by_id,
            HEX,
            &path,
            &[row("alice:sha", HEX, &path, Some("alice"), Some("sha"))],
        ),
        CleanupVerdict::Keep(SkipReason::Referenced)
    );
    let referenced_by_hash = snapshot(&[], &["sha"]);
    assert_eq!(
        cleanup_verdict(
            IndexIntegrity::Verified,
            &referenced_by_hash,
            HEX,
            &path,
            &[row("alice:sha", HEX, &path, Some("alice"), Some("sha"))],
        ),
        CleanupVerdict::Keep(SkipReason::Referenced)
    );

    let mut recent = row("alice:sha", HEX, &path, Some("alice"), Some("sha"));
    recent.recently_active = true;
    assert_eq!(
        cleanup_verdict(IndexIntegrity::Verified, &clean, HEX, &path, &[recent]),
        CleanupVerdict::Keep(SkipReason::RecentlyActive)
    );

    let incomplete = row("alice:sha", HEX, &path, None, Some("sha"));
    assert_eq!(
        cleanup_verdict(IndexIntegrity::Verified, &clean, HEX, &path, &[incomplete]),
        CleanupVerdict::Keep(SkipReason::IncompleteRow)
    );
    let mut no_lifecycle = row("alice:sha", HEX, &path, Some("alice"), Some("sha"));
    no_lifecycle.lifecycle_complete = false;
    assert_eq!(
        cleanup_verdict(
            IndexIntegrity::Verified,
            &clean,
            HEX,
            &path,
            &[no_lifecycle]
        ),
        CleanupVerdict::Keep(SkipReason::IncompleteRow)
    );

    let mismatched_path = [row(
        "alice:sha",
        HEX,
        other_path,
        Some("alice"),
        Some("sha"),
    )];
    assert_eq!(
        cleanup_verdict(
            IndexIntegrity::Verified,
            &clean,
            HEX,
            &path,
            &mismatched_path
        ),
        CleanupVerdict::Keep(SkipReason::ConflictingRows)
    );
    let conflicting = [
        row("alice:sha", HEX, &path, Some("alice"), Some("sha")),
        row("other:sha", HEX, &path, Some("bob"), Some("sha")),
    ];
    assert_eq!(
        cleanup_verdict(IndexIntegrity::Verified, &clean, HEX, &path, &conflicting),
        CleanupVerdict::Keep(SkipReason::ConflictingRows)
    );
    let conflicting_checksum = [
        row("alice:sha", HEX, &path, Some("alice"), Some("sha")),
        row("alice:other", HEX, &path, Some("alice"), Some("other")),
    ];
    assert_eq!(
        cleanup_verdict(
            IndexIntegrity::Verified,
            &clean,
            HEX,
            &path,
            &conflicting_checksum
        ),
        CleanupVerdict::Keep(SkipReason::ConflictingRows)
    );
}

#[test]
fn policy_statuses_have_distinct_wire_numbers() {
    assert_eq!(PolicyStatus::Ok.as_u16(), 200);
    assert_eq!(PolicyStatus::BadRequest.as_u16(), 400);
    assert_eq!(PolicyStatus::NotFound.as_u16(), 404);
    assert_eq!(PolicyStatus::Forbidden.as_u16(), 403);
    assert_eq!(PolicyStatus::TooManyRequests.as_u16(), 429);
    assert_eq!(PolicyStatus::Unavailable.as_u16(), 503);
}
