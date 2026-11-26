//! Behavioural tests for the pure upload/attachment decisions in `upload_more.rs`.
//!
//! The source is included by path so these tests compile before the crate's
//! module list is wired up. Every fact (timestamps, paths, cache text, model
//! capability, network payloads) is injected: no clock, no file, no socket and
//! no image decoder is used.
//!
//! The mutation-sensitive assertions are:
//! * T1001 — 3 burst events and 61 sliding-window files are refused;
//! * T1006 — a user edit outranks both a cached and a fresh model caption;
//! * T1007 — exactly 24 000 characters are shared, never more;
//! * T1008 — an escaping attachment path is refused before any bytes are read;
//! * T1011 — a disabled vision feature is a visible refusal, not a silent drop;
//! * T1014 — an owner mismatch is a 404-equivalent, never a 403.

#[path = "../src/upload_more.rs"]
pub mod upload_more;

use {
    std::path::Path,
    upload_more::{
        Admission, AdmissionRejection, AttachmentAccess, AttachmentMedia, AttachmentPayload,
        AttachmentSkip, CacheSource, CaptionSource, Confinement, ConfinementRefusal,
        ContentAttachment, DecisionStatus, MAX_COMMENTS, MAX_INLINE_ATTACHMENT_CHARS, ModelVision,
        OwnerAccess, Privilege, PromotionDecision, PromotionInput, PromotionSkip,
        TranscriptContext, TranscriptData, UserContent, VisionCacheEntry, VisionCaption,
        VisionFeature, VisionInput, VlFallback, VlRefusal, VlResult, YouTubeComment,
        admission_decision, assemble_user_content, attachment_access_decision, bounded_transcript,
        classify_attachment, comment_context, confinement_decision, count_in_window,
        extract_youtube_id, is_vision_model, is_youtube_url, owner_access, promotion_decision,
        promotion_extension, should_cache_vl_result, transcript_context, vision_cache_path,
        vision_caption_decision, vl_fallback_decision, youtube_fetch_plan,
    },
};

// ─── T1001 — admission ──────────────────────────────────────────────────────

#[test]
fn admission_counts_prior_events_not_the_current_batch() {
    let now = 1_000.0;
    let two_recent = [999.0, 998.0];
    assert_eq!(
        admission_decision(&two_recent, now, 10),
        Admission::Admitted
    );
    let three_recent = [999.0, 998.0, 997.0];
    assert_eq!(
        admission_decision(&three_recent, now, 1),
        Admission::Rejected(AdmissionRejection::TooManyConcurrent)
    );
    assert_eq!(
        admission_decision(&three_recent, now, 1).status().as_u16(),
        429
    );

    // 950s is inside the 60-second window but outside the 10-second burst.
    let fifty = vec![950.0; 50];
    assert_eq!(admission_decision(&fifty, now, 10), Admission::Admitted);
    let fifty_one = vec![950.0; 51];
    assert_eq!(
        admission_decision(&fifty_one, now, 10),
        Admission::Rejected(AdmissionRejection::RateLimitExceeded)
    );
    let sixty = vec![950.0; 60];
    assert_eq!(
        admission_decision(&sixty, now, 1),
        Admission::Rejected(AdmissionRejection::RateLimitExceeded)
    );
}

#[test]
fn admission_windows_have_exact_cutoffs() {
    let now = 1_000.0;
    assert_eq!(count_in_window(&[990.0], now, 10.0), 0);
    assert_eq!(count_in_window(&[990.01], now, 10.0), 1);
    assert_eq!(count_in_window(&[1_001.0], now, 10.0), 1);
    // The 60-second rate window is wider than the 10-second burst window.
    assert_eq!(count_in_window(&[950.0], now, 10.0), 0);
    assert_eq!(count_in_window(&[950.0], now, 60.0), 1);
}

#[test]
fn empty_batch_is_a_400_not_a_throttle() {
    assert_eq!(
        admission_decision(&[], 1_000.0, 0),
        Admission::Rejected(AdmissionRejection::EmptyBatch)
    );
    assert_eq!(
        AdmissionRejection::EmptyBatch.status(),
        DecisionStatus::BadRequest
    );
    assert_eq!(Admission::Admitted.status().as_u16(), 200);
}

// ─── T1003 — promotion ──────────────────────────────────────────────────────

fn promotion_input<'a>(
    name: &'a str,
    mime: &'a str,
    existing: Option<&'a str>,
    session: Option<&'a str>,
    session_owner: Option<&'a str>,
) -> PromotionInput<'a> {
    PromotionInput {
        name,
        mime,
        source_present: true,
        existing_gallery_id: existing,
        session_id: session,
        session_owner,
        owner: Some("alice"),
    }
}

#[test]
fn promotion_reuses_an_existing_gallery_row() {
    let decision = promotion_decision(promotion_input(
        "photo.jpg",
        "image/jpeg",
        Some("gallery-1"),
        None,
        None,
    ));
    assert_eq!(
        decision,
        PromotionDecision::ReuseGalleryImage("gallery-1".to_owned())
    );
}

#[test]
fn promotion_creates_a_row_with_the_mime_extension_and_session() {
    let decision = promotion_decision(promotion_input(
        "photo.jpeg",
        "image/jpeg",
        None,
        Some("session-1"),
        None,
    ));
    assert_eq!(
        decision,
        PromotionDecision::Create {
            extension: ".jpg",
            prompt: "photo.jpeg".to_owned(),
            model: "chat-upload",
            session_id: Some("session-1"),
        }
    );
    assert_eq!(promotion_extension("photo.webp", ""), ".webp");
    assert_eq!(promotion_extension("odd.bin", "image/gif"), ".gif");
    assert_eq!(promotion_extension("", "application/octet-stream"), ".png");
}

#[test]
fn promotion_drops_a_session_owned_by_someone_else() {
    let decision = promotion_decision(promotion_input(
        "photo.png",
        "image/png",
        None,
        Some("session-2"),
        Some("bob"),
    ));
    assert_eq!(
        decision,
        PromotionDecision::Create {
            extension: ".png",
            prompt: "photo.png".to_owned(),
            model: "chat-upload",
            session_id: None,
        }
    );
}

#[test]
fn promotion_skips_non_images_and_missing_sources() {
    assert_eq!(
        promotion_decision(promotion_input(
            "notes.pdf",
            "application/pdf",
            None,
            None,
            None
        )),
        PromotionDecision::Skip(PromotionSkip::NotAnImage)
    );
    let mut input = promotion_input("photo.png", "image/png", None, None, None);
    input.source_present = false;
    assert_eq!(
        promotion_decision(input),
        PromotionDecision::Skip(PromotionSkip::SourceUnavailable)
    );
    assert_eq!(classify_attachment("clip.mp3", ""), AttachmentMedia::Audio);
    assert_eq!(
        classify_attachment("notes.md", ""),
        AttachmentMedia::Document
    );
    assert_eq!(classify_attachment("data.bin", ""), AttachmentMedia::Opaque);
}

// ─── T1008 — path confinement ───────────────────────────────────────────────

const ROOT: &str = "/srv/odysseus/uploads";
const HEX: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn confinement_refuses_every_escaping_or_noncanonical_path() {
    let root = Path::new(ROOT);
    assert_eq!(
        confinement_decision(
            root,
            Some(Path::new("/srv/odysseus/uploads/2026/26/26/a.png"))
        ),
        Confinement::Allowed
    );
    assert_eq!(
        confinement_decision(root, None),
        Confinement::Refused(ConfinementRefusal::Unresolved)
    );
    assert_eq!(
        confinement_decision(
            root,
            Some(Path::new("/srv/odysseus/uploads/../secrets/a.png"))
        ),
        Confinement::Refused(ConfinementRefusal::NotCanonical)
    );
    assert_eq!(
        confinement_decision(root, Some(Path::new("./uploads/a.png"))),
        Confinement::Refused(ConfinementRefusal::NotCanonical)
    );
    // A canonical symlink target outside the root is refused; a sibling whose
    // name merely starts with the root string cannot fool component matching.
    assert_eq!(
        confinement_decision(root, Some(Path::new("/tmp/secret.png"))),
        Confinement::Refused(ConfinementRefusal::OutsideRoot)
    );
    assert_eq!(
        confinement_decision(root, Some(Path::new("/srv/odysseus/uploads-evil/a.png"))),
        Confinement::Refused(ConfinementRefusal::OutsideRoot)
    );
    assert_eq!(
        confinement_decision(root, Some(root)),
        Confinement::Refused(ConfinementRefusal::OutsideRoot)
    );
}

#[test]
fn attachment_access_fails_closed_before_reading_bytes() {
    let root = Path::new(ROOT);
    let inside = Path::new("/srv/odysseus/uploads/2026/26/26/a.png");
    assert_eq!(
        attachment_access_decision(root, Some(inside), true),
        AttachmentAccess::Allowed
    );
    assert_eq!(
        attachment_access_decision(root, Some(inside), false),
        AttachmentAccess::Skipped(AttachmentSkip::NotARegularFile)
    );
    assert_eq!(
        attachment_access_decision(root, Some(Path::new("/etc/passwd")), true),
        AttachmentAccess::Skipped(AttachmentSkip::EscapesRoot)
    );
    assert_eq!(
        attachment_access_decision(root, None, true),
        AttachmentAccess::Skipped(AttachmentSkip::Unresolved)
    );
}

#[test]
fn vision_cache_path_refuses_ids_that_could_escape() {
    let root = Path::new(ROOT);
    let path = vision_cache_path(root, HEX).expect("canonical id yields a cache path");
    assert!(path.starts_with(root.join(".vision")));
    assert!(path.ends_with(format!("{HEX}.txt")));
    assert!(vision_cache_path(root, "../etc/passwd").is_none());
    assert!(vision_cache_path(root, &format!("{HEX}/evil")).is_none());
    assert!(vision_cache_path(root, "short").is_none());
}

// ─── T1006 — caption precedence ─────────────────────────────────────────────

#[test]
fn user_edited_caption_always_wins_over_cached_and_fresh_model_text() {
    let user = VisionCacheEntry {
        text: "[hand corrected by alice]",
        source: CacheSource::UserEdit,
    };
    let fresh = VlResult {
        text: "fresh model caption",
        model: "qwen2-vl",
    };
    // A precedence flip (cache or fresh result first) fails this assertion.
    let decision = vision_caption_decision(VisionInput {
        cache: Some(user),
        model_vision: ModelVision::Native,
        vl_result: Some(fresh),
    });
    assert_eq!(
        decision,
        VisionCaption::Use {
            text: "[hand corrected by alice]",
            source: CaptionSource::UserEdit,
            model: "",
        }
    );
    let decision = vision_caption_decision(VisionInput {
        cache: Some(VisionCacheEntry {
            text: "[hand corrected by alice]",
            source: CacheSource::UserEdit,
        }),
        model_vision: ModelVision::TextOnly,
        vl_result: Some(fresh),
    });
    assert_eq!(
        decision,
        VisionCaption::Use {
            text: "[hand corrected by alice]",
            source: CaptionSource::UserEdit,
            model: "",
        }
    );
}

#[test]
fn cached_model_caption_avoids_a_new_vl_call() {
    let decision = vision_caption_decision(VisionInput {
        cache: Some(VisionCacheEntry {
            text: "  cached caption  ",
            source: CacheSource::Model,
        }),
        model_vision: ModelVision::TextOnly,
        vl_result: Some(VlResult {
            text: "fresh caption",
            model: "gpt-4o",
        }),
    });
    assert_eq!(
        decision,
        VisionCaption::Use {
            text: "cached caption",
            source: CaptionSource::CachedModel,
            model: "",
        }
    );
    let hint = vision_caption_decision(VisionInput {
        cache: Some(VisionCacheEntry {
            text: "[anything non-empty is a hint for a native model]",
            source: CacheSource::Model,
        }),
        model_vision: ModelVision::Native,
        vl_result: None,
    });
    assert!(matches!(hint, VisionCaption::Use { .. }));
}

#[test]
fn sentinels_are_never_cached_or_used_as_captions() {
    let sentinel = "[VL model unavailable - image not analyzed]";
    let decision = vision_caption_decision(VisionInput {
        cache: Some(VisionCacheEntry {
            text: sentinel,
            source: CacheSource::Model,
        }),
        model_vision: ModelVision::TextOnly,
        vl_result: Some(VlResult {
            text: "real caption",
            model: "llava",
        }),
    });
    assert_eq!(
        decision,
        VisionCaption::Use {
            text: "real caption",
            source: CaptionSource::FreshVl,
            model: "llava",
        }
    );
    let unavailable = vision_caption_decision(VisionInput {
        cache: None,
        model_vision: ModelVision::TextOnly,
        vl_result: Some(VlResult {
            text: sentinel,
            model: "",
        }),
    });
    assert_eq!(unavailable, VisionCaption::Unavailable);
    assert!(!should_cache_vl_result(VlResult {
        text: sentinel,
        model: "",
    }));
    assert!(should_cache_vl_result(VlResult {
        text: " descriptive text ",
        model: "llava",
    }));
}

// ─── T1007/T1011 — inline budget and model assembly ────────────────────────

#[test]
fn inline_budget_is_exactly_24000_and_shared() {
    let first = "a".repeat(15_000);
    let second = "b".repeat(15_000);
    let third = "c".repeat(20);
    let assembled = assemble_user_content(
        "prompt",
        &[
            ContentAttachment {
                name: "first.txt",
                payload: AttachmentPayload::Document { text: &first },
            },
            ContentAttachment {
                name: "docs/second.txt",
                payload: AttachmentPayload::Document { text: &second },
            },
            ContentAttachment {
                name: "third.txt",
                payload: AttachmentPayload::Document { text: &third },
            },
        ],
    );
    assert_eq!(assembled.inline_chars_used, MAX_INLINE_ATTACHMENT_CHARS);
    assert!(assembled.text.contains(&"b".repeat(9_000)));
    assert!(assembled.text.contains(
        "[Attachment content truncated: second.txt. Only 9,000 characters of this attachment fit within the 24,000-character shared inline attachment budget."
    ));
    assert!(assembled.text.contains(
        "[Attachment omitted from inline context: third.txt. The 24,000-character shared inline attachment budget was already used by earlier attachments."
    ));
    assert!(!assembled.text.contains(&"b".repeat(9_001)));

    let exact = assemble_user_content(
        "prompt",
        &[ContentAttachment {
            name: "exact.txt",
            payload: AttachmentPayload::Document {
                text: &"x".repeat(MAX_INLINE_ATTACHMENT_CHARS),
            },
        }],
    );
    assert_eq!(exact.inline_chars_used, MAX_INLINE_ATTACHMENT_CHARS);
    assert!(!exact.text.contains("[Attachment content truncated"));
}

#[test]
fn inline_truncation_counts_characters_not_bytes() {
    let first = "a".repeat(23_500);
    let second = "日".repeat(600);
    let assembled = assemble_user_content(
        "",
        &[
            ContentAttachment {
                name: "ascii.txt",
                payload: AttachmentPayload::Document { text: &first },
            },
            ContentAttachment {
                name: "unicode.txt",
                payload: AttachmentPayload::Document { text: &second },
            },
        ],
    );
    assert_eq!(assembled.inline_chars_used, MAX_INLINE_ATTACHMENT_CHARS);
    assert!(assembled.text.contains(&"日".repeat(500)));
    assert!(!assembled.text.contains(&"日".repeat(501)));
    assert!(assembled.text.contains("Only 500 characters"));

    let small = "z".repeat(5_000);
    let two_small = assemble_user_content(
        "",
        &[
            ContentAttachment {
                name: "one.txt",
                payload: AttachmentPayload::Document { text: &small },
            },
            ContentAttachment {
                name: "two.txt",
                payload: AttachmentPayload::Document { text: &small },
            },
        ],
    );
    assert_eq!(two_small.inline_chars_used, 10_000);
    assert!(!two_small.text.contains("truncated"));
}

#[test]
fn an_attachment_is_omitted_below_the_minimum_slice() {
    let first = "a".repeat(23_900);
    let second = "short".repeat(40);
    let assembled = assemble_user_content(
        "",
        &[
            ContentAttachment {
                name: "first.txt",
                payload: AttachmentPayload::Document { text: &first },
            },
            ContentAttachment {
                name: "second.txt",
                payload: AttachmentPayload::Document { text: &second },
            },
        ],
    );
    // Python's omit branch sets remaining=0, so the FULL 24,000 budget is
    // consumed — not merely the 23,900 chars of the first attachment.
    assert_eq!(assembled.inline_chars_used, 24_000);
    assert!(
        assembled
            .text
            .contains("The 24,000-character shared inline attachment budget was already used")
    );
    assert!(!assembled.text.contains(&"short".repeat(40)));
}

#[test]
fn vision_model_detection_errs_toward_true() {
    for name in [
        "gpt-4o-mini",
        "Qwen2.5-VL-7B",
        "gemma3:4b",
        "gemma-3-27b",
        "llama4:scout",
        "phi4-multimodal-instruct",
        "glm-5v-turbo",
        "devlm",
        "my-vl-model",
    ] {
        assert!(is_vision_model(name), "expected vision model: {name}");
    }
    for name in ["mixtral-8x7b", "deepseek-r1", "qwen2.5-coder"] {
        assert!(!is_vision_model(name), "expected text-only model: {name}");
    }
}

#[test]
fn non_vision_models_get_a_vl_fallback_and_no_silent_drop() {
    assert_eq!(
        vl_fallback_decision(ModelVision::TextOnly, VisionFeature::Enabled, true),
        VlFallback::DescribeWithVl
    );
    assert_eq!(
        vl_fallback_decision(ModelVision::Native, VisionFeature::Enabled, true),
        VlFallback::NativeImages
    );
    assert_eq!(
        vl_fallback_decision(ModelVision::Native, VisionFeature::Enabled, false),
        VlFallback::NoImages
    );
    assert_eq!(
        vl_fallback_decision(ModelVision::Native, VisionFeature::Disabled, true),
        VlFallback::Refused(VlRefusal::VisionDisabled)
    );

    let attachments = [
        ContentAttachment {
            name: "photo.png",
            payload: AttachmentPayload::Image {
                data_url: "data:image/png;base64,AAAA",
            },
        },
        ContentAttachment {
            name: "clip.wav",
            payload: AttachmentPayload::Audio {
                data_url: "data:audio/wav;base64,BBBB",
            },
        },
    ];
    let assembled = assemble_user_content("look", &attachments);
    let native = assembled.clone().finalize(VlFallback::NativeImages);
    assert_eq!(native.dropped_media, 0);
    assert!(matches!(native.content, UserContent::Multimodal { .. }));

    let described = assembled.clone().finalize(VlFallback::DescribeWithVl);
    assert_eq!(described.dropped_media, 0);
    assert!(matches!(described.content, UserContent::Text(_)));

    let refused = assembled.finalize(VlFallback::Refused(VlRefusal::VisionDisabled));
    assert_eq!(refused.dropped_media, 2, "disabled vision must be visible");
    assert!(matches!(refused.content, UserContent::Text(_)));
}

// ─── T1012 — YouTube parsing ────────────────────────────────────────────────

#[test]
fn youtube_ids_are_extracted_from_every_supported_shape() {
    let url_id_pairs = [
        ("https://www.youtube.com/watch?v=abc123&t=42", "abc123"),
        ("https://youtube.com/watch?t=42&v=xyz", "xyz"),
        ("https://m.youtube.com/watch?v=short", "short"),
        ("https://music.youtube.com/watch?v=music", "music"),
        ("https://youtu.be/deadbeef?t=3", "deadbeef"),
        ("https://youtu.be/deadbeef/", "deadbeef"),
        ("https://www.youtube.com/embed/embed1", "embed1"),
        ("https://www.youtube.com/shorts/short1?feature=x", "short1"),
        ("https://www.youtube.com/live/live1", "live1"),
        ("https://www.youtube.com/v/v1", "v1"),
    ];
    for (url, id) in url_id_pairs {
        assert!(is_youtube_url(url));
        assert_eq!(extract_youtube_id(url).as_deref(), Some(id), "url: {url}");
    }
    assert_eq!(extract_youtube_id("https://example.com/watch?v=nope"), None);
    assert_eq!(extract_youtube_id("https://youtube.com/watch?t=42"), None);
    assert_eq!(extract_youtube_id("https://youtube.com/"), None);
    // The Python recognition check is a substring test, but id extraction
    // still refuses a URL whose actual host is not YouTube.
    let embedded = "https://example.com/?next=https://youtube.com/watch?v=x";
    assert!(is_youtube_url(embedded));
    assert_eq!(extract_youtube_id(embedded), None);
}

#[test]
fn youtube_fetch_plan_ignores_invalid_links_and_injects_once() {
    let plan = youtube_fetch_plan([
        "https://www.youtube.com/watch?v=one",
        "plain text",
        "https://youtu.be/two",
        "https://youtube.com/watch?t=10",
    ]);
    assert_eq!(plan.videos.len(), 2);
    assert_eq!(plan.videos[0].id, "one");
    assert_eq!(plan.videos[1].id, "two");
    assert!(plan.inject_instruction);
    let empty = youtube_fetch_plan(["plain text"]);
    assert_eq!(empty.videos.len(), 0);
    assert!(!empty.inject_instruction);
}

#[test]
fn transcript_context_bounds_plain_text_and_falls_back_from_segments() {
    let long = "x".repeat(9_000);
    let data = TranscriptData {
        success: true,
        transcript: &long,
        video_id: "abc",
        language: "en",
        is_generated: false,
        segments: &[],
        error: "",
    };
    let plain = transcript_context(&data, "https://youtu.be/abc", "", "");
    assert!(matches!(plain, TranscriptContext::Plain(_)));
    let TranscriptContext::Plain(text) = plain else {
        return;
    };
    assert!(text.contains(&"x".repeat(8_000)));
    assert!(text.contains("... [transcript truncated]"));
    assert!(!text.contains(&"x".repeat(8_001)));
    assert!(text.contains("Video ID: abc"));
    assert!(text.contains("[END TRANSCRIPT]"));

    let segment_text = "t".repeat(60);
    let segments = vec![
        upload_more::TranscriptSegment {
            timestamp: "01:23",
            text: &segment_text,
        };
        300
    ];
    let timestamped = TranscriptData {
        success: true,
        transcript: "short",
        video_id: "abc",
        language: "en",
        is_generated: true,
        segments: &segments,
        error: "",
    };
    let fallback = transcript_context(&timestamped, "https://youtu.be/abc", "Title", "Channel");
    assert!(matches!(fallback, TranscriptContext::Plain(_)));
    let TranscriptContext::Plain(text) = fallback else {
        return;
    };
    assert!(text.contains("Transcript:\nshort"));
    assert!(!text.contains("Timestamped Transcript:"));
    assert!(text.contains("Channel: Channel"));
    assert_eq!(bounded_transcript("short"), "short");
}

#[test]
fn failed_transcript_fetch_says_comments_may_help() {
    let data = TranscriptData {
        success: false,
        transcript: "",
        video_id: "",
        language: "",
        is_generated: false,
        segments: &[],
        error: "boom",
    };
    let context = transcript_context(&data, "https://youtu.be/abc", "Title", "Channel");
    assert_eq!(
        context,
        TranscriptContext::Unavailable(
            "\n[YouTube Video \"Title\" by Channel: Transcript unavailable (boom). Use the comments below if available, do NOT web search for this video.]"
                .to_owned()
        )
    );
}

#[test]
fn comments_are_sorted_capped_and_bounded() {
    let texts: Vec<String> = (0..30)
        .map(|index| {
            if index == 3 {
                String::new()
            } else {
                format!("comment {index}")
            }
        })
        .collect();
    let comments: Vec<YouTubeComment<'_>> = texts
        .iter()
        .enumerate()
        .map(|(index, text)| YouTubeComment {
            author: "alice",
            text,
            likes: u64::try_from(index).unwrap_or(0),
        })
        .collect();
    let context = comment_context(&comments, "https://youtu.be/abc", MAX_COMMENTS);
    assert!(context.contains("Top 24 by popularity"));
    assert!(context.contains("1. @alice [24 likes]: comment 24"));
    assert!(!context.contains("comment 29"));
    assert!(!context.contains("comment 3\n"));
    assert!(context.ends_with("[END COMMENTS]\n"));

    let huge = "z".repeat(5_000);
    let one = [YouTubeComment {
        author: "bob",
        text: &huge,
        likes: 0,
    }];
    let capped = comment_context(&one, "https://youtu.be/abc", MAX_COMMENTS);
    assert!(capped.contains("[Comments truncated]"));
    assert_eq!(
        comment_context(&[], "https://youtu.be/abc", MAX_COMMENTS),
        ""
    );
}

// ─── T1014 — owner mismatch returns 404 ─────────────────────────────────────

#[test]
fn owner_mismatch_is_404_never_403() {
    let mismatch = owner_access(true, Some("alice"), Some("bob"), Privilege::Caller);
    assert_eq!(mismatch, OwnerAccess::OwnerMismatch);
    assert_eq!(mismatch.status().as_u16(), 404);
    assert_ne!(mismatch.status().as_u16(), 403);
    assert!(!mismatch.is_allowed());

    assert_eq!(
        owner_access(true, None, Some("bob"), Privilege::Caller)
            .status()
            .as_u16(),
        403
    );
    assert!(owner_access(true, Some("bob"), Some("bob"), Privilege::Caller).is_allowed());
    assert!(owner_access(true, Some("alice"), Some("bob"), Privilege::Administrator).is_allowed());
    assert!(owner_access(false, None, Some("bob"), Privilege::Caller).is_allowed());
}

#[test]
fn an_omitted_attachment_consumes_the_remaining_budget() {
    // The critic's finding: a 200-char file omitted with 100 chars left must
    // leave 0, so a later 50-char file is also omitted. Returning `used = 0`
    // contradicted the "budget already used" marker and under-reported usage.
    use odysseus_services::upload_more::{
        AttachmentPayload, ContentAttachment, MAX_INLINE_ATTACHMENT_CHARS, assemble_user_content,
    };
    let text = "x".repeat(23_900);
    let y = "y".repeat(200);
    let z = "z".repeat(50);
    let plan = assemble_user_content(
        "",
        &[
            ContentAttachment {
                name: "a.txt",
                payload: AttachmentPayload::Document { text: &text },
            },
            ContentAttachment {
                name: "b.txt",
                payload: AttachmentPayload::Document { text: &y },
            },
            ContentAttachment {
                name: "c.txt",
                payload: AttachmentPayload::Document { text: &z },
            },
        ],
    );
    assert!(
        !plan.text.contains("zzzz"),
        "the third file must not be inlined"
    );
    assert!(plan.text.contains("budget was already used"));
    assert_eq!(plan.inline_chars_used, MAX_INLINE_ATTACHMENT_CHARS);
}
