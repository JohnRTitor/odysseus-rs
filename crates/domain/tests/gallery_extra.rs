//! Behavioural tests for the remaining gallery decisions in
//! `odysseus_domain::gallery_extra`.
//!
//! These pin four load-bearing rules: `POST /api/gallery/ai-upscale` stays a
//! proxied capability and is never mapped to the removed local upscaler;
//! OpenAI inpaint inverts the SD luminance mask into alpha and sends a fixed
//! multipart shape; generated images are served only under owner scoping with
//! immutable headers; and the outbound SSRF policy is permissive by default
//! while still refusing metadata/loopback/multicast targets. A stubbed,
//! reordered or simplified decision fails at least one test in every group.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use odysseus_domain::{
    gallery_extra::{
        AI_UPSCALE_ROUTE, AiUpscaleForm, AiUpscaleOutcome, CallerPrivilege, DEFAULT_UPSCALE_SCALE,
        GeneratedImageRoute, GeneratedImageRow, IMAGE_GENERATION_PRIVILEGE, InpaintError,
        InpaintResultPlan, InpaintSize, OpenAiInpaintInput, OutboundSafetyMode,
        REMOVED_LOCAL_UPSCALE_ROUTE, UpscaleError, UpscaleRoute, UrlSafetyDecision,
        UrlSafetyRejection, ai_upscale_outcome, classify_upscale_route, generated_image_route,
        invert_mask_alpha, outbound_url_safety, plan_ai_upscale, plan_inpaint_result,
        plan_openai_inpaint, select_inpaint_size,
    },
    gallery_serving,
};

// ── T4380: the proxied upscale route is not the REMOVED local upscaler ─────

#[test]
fn ai_upscale_is_not_mapped_to_the_removed_local_upscaler() {
    assert_eq!(IMAGE_GENERATION_PRIVILEGE, "can_generate_images");
    assert_eq!(
        classify_upscale_route("POST", AI_UPSCALE_ROUTE),
        UpscaleRoute::AiUpscaleProxied
    );
    assert_ne!(
        classify_upscale_route("POST", AI_UPSCALE_ROUTE),
        UpscaleRoute::RemovedLocalUpscaler
    );

    // The other route stays in the removed-capability table with its reason;
    // the preserved route is deliberately absent from it.
    assert_eq!(
        classify_upscale_route("POST", REMOVED_LOCAL_UPSCALE_ROUTE),
        UpscaleRoute::RemovedLocalUpscaler
    );
    let removed = gallery_serving::removed_endpoint(REMOVED_LOCAL_UPSCALE_ROUTE)
        .expect("local upscaler must remain in the removed table");
    assert!(removed.reason.contains("Real-ESRGAN"));
    assert!(gallery_serving::removed_endpoint(AI_UPSCALE_ROUTE).is_none());
    assert_eq!(
        gallery_serving::endpoint_capability(AI_UPSCALE_ROUTE),
        gallery_serving::EndpointCapability::Available
    );
}

#[test]
fn upscale_route_classification_is_exact_on_method_and_path() {
    assert_eq!(
        classify_upscale_route("get", AI_UPSCALE_ROUTE),
        UpscaleRoute::Unrelated
    );
    assert_eq!(
        classify_upscale_route("POST", "/api/gallery/ai-upscale/"),
        UpscaleRoute::Unrelated
    );
    assert_eq!(
        classify_upscale_route("POST", "/api/gallery/ai-upscale-local"),
        UpscaleRoute::Unrelated
    );
    assert_eq!(
        classify_upscale_route("post", AI_UPSCALE_ROUTE),
        UpscaleRoute::AiUpscaleProxied
    );
}

#[test]
fn ai_upscale_plan_fails_closed_before_any_outbound_call() {
    let form = AiUpscaleForm {
        image_present: true,
        scale: None,
    };
    assert_eq!(
        plan_ai_upscale(CallerPrivilege::Other, form, true),
        Err(UpscaleError::Forbidden)
    );
    assert_eq!(
        plan_ai_upscale(
            CallerPrivilege::CanGenerateImages,
            AiUpscaleForm {
                image_present: false,
                scale: None,
            },
            true
        ),
        Err(UpscaleError::NoImage)
    );
    for bad in ["0", "-1", "two", ""] {
        assert_eq!(
            plan_ai_upscale(
                CallerPrivilege::CanGenerateImages,
                AiUpscaleForm {
                    image_present: true,
                    scale: Some(bad),
                },
                true
            ),
            Err(UpscaleError::InvalidScale),
            "scale {bad:?} must fail closed"
        );
    }
    assert_eq!(
        plan_ai_upscale(CallerPrivilege::CanGenerateImages, form, false),
        Err(UpscaleError::NoEndpoint)
    );

    let plan = plan_ai_upscale(CallerPrivilege::CanGenerateImages, form, true)
        .expect("privileged request with an image and endpoint is valid");
    assert_eq!(plan.endpoint_path, "/images/upscale");
    assert_eq!(plan.scale, DEFAULT_UPSCALE_SCALE);
    let scaled = plan_ai_upscale(
        CallerPrivilege::CanGenerateImages,
        AiUpscaleForm {
            image_present: true,
            scale: Some("4"),
        },
        true,
    )
    .expect("explicit numeric scale");
    assert_eq!(scaled.scale, 4);
}

#[test]
fn ai_upscale_response_never_turns_a_failure_into_an_image() {
    assert_eq!(
        ai_upscale_outcome(200, Some("aGVsbG8=")),
        AiUpscaleOutcome::Image("aGVsbG8=")
    );
    assert_eq!(ai_upscale_outcome(200, None), AiUpscaleOutcome::Image(""));
    assert_eq!(
        ai_upscale_outcome(503, Some("aGVsbG8=")),
        AiUpscaleOutcome::Error
    );
}

// ── T4385: mask inversion, size snapping and the OpenAI multipart shape ────

#[test]
fn sd_luminance_mask_is_inverted_into_openai_alpha() {
    assert_eq!(invert_mask_alpha(255), 0); // white = regenerate = transparent
    assert_eq!(invert_mask_alpha(0), 255); // black = keep = opaque
    assert_eq!(invert_mask_alpha(128), 127);
    assert!((0..=u8::MAX).all(|pixel| invert_mask_alpha(invert_mask_alpha(pixel)) == pixel));
}

#[test]
fn inpaint_size_snaps_to_the_three_gpt_image_edit_dimensions() {
    assert_eq!(select_inpaint_size(1024, 1024), InpaintSize::Square);
    assert_eq!(select_inpaint_size(1024, 1536), InpaintSize::Portrait);
    assert_eq!(select_inpaint_size(1536, 1024), InpaintSize::Landscape);
    // The 1.15 boundary is strict on both sides.
    assert_eq!(select_inpaint_size(1150, 1000), InpaintSize::Square);
    assert_eq!(select_inpaint_size(1151, 1000), InpaintSize::Landscape);
    assert_eq!(select_inpaint_size(1000, 1151), InpaintSize::Portrait);
    assert_eq!(InpaintSize::Square.as_str(), "1024x1024");
    assert_eq!(InpaintSize::Portrait.as_str(), "1024x1536");
    assert_eq!(InpaintSize::Landscape.as_str(), "1536x1024");
}

fn openai_input<'a>(
    base_url: &'a str,
    api_key: Option<&'a str>,
    model: Option<&'a str>,
) -> OpenAiInpaintInput<'a> {
    OpenAiInpaintInput {
        base_url,
        api_key,
        chosen_model: model,
        width: 1536,
        height: 1024,
    }
}

#[test]
fn openai_inpaint_sends_a_fixed_multipart_shape() {
    let payload = plan_openai_inpaint(
        openai_input("https://api.openai.com/v1", Some("secret"), None),
        "make it sunny",
    )
    .expect("registered OpenAI endpoint with a key");
    assert_eq!(payload.endpoint_path, "/images/edits");
    assert_eq!(payload.image_field, "image");
    assert_eq!(payload.image_filename, "source.png");
    assert_eq!(payload.mask_field, "mask");
    assert_eq!(payload.mask_filename, "mask.png");
    assert_eq!(payload.media_type, "image/png");
    assert_eq!(payload.model, "gpt-image-1");
    assert_eq!(payload.prompt, "make it sunny");
    assert_eq!(payload.size, "1536x1024");
    assert_eq!(payload.n, "1");
    assert_eq!(payload.auth_scheme, "Bearer");
}

#[test]
fn openai_inpaint_refuses_dall_e3_and_non_openai_or_keyless_rows() {
    assert_eq!(
        plan_openai_inpaint(
            openai_input(
                "https://api.openai.com/v1",
                Some("secret"),
                Some("dall-e-3")
            ),
            "p"
        ),
        Err(InpaintError::UnsupportedEditModel)
    );
    let dall_e_2 = plan_openai_inpaint(
        openai_input(
            "https://api.openai.com/v1",
            Some("secret"),
            Some("dall-e-2"),
        ),
        "p",
    )
    .expect("dall-e-2 supports edits");
    assert_eq!(dall_e_2.model, "dall-e-2");

    assert_eq!(
        plan_openai_inpaint(
            openai_input("https://evil.test/v1", Some("secret"), None),
            "p"
        ),
        Err(InpaintError::NotOpenAiEndpoint)
    );
    // Userinfo before '@' is not part of the host: the lookalike is refused.
    assert_eq!(
        plan_openai_inpaint(
            openai_input("https://api.openai.com@evil.test/v1", Some("secret"), None),
            "p"
        ),
        Err(InpaintError::NotOpenAiEndpoint)
    );
    // Python prepends https:// when the stored base has no scheme.
    assert!(plan_openai_inpaint(openai_input("api.openai.com", Some("secret"), None), "p").is_ok());
    assert_eq!(
        plan_openai_inpaint(openai_input("https://api.openai.com/v1", None, None), "p"),
        Err(InpaintError::MissingApiKey)
    );
}

#[test]
fn inpaint_result_composites_through_the_original_mask_with_a_raw_fallback() {
    assert_eq!(
        plan_inpaint_result((1024, 1024), (512, 512), true),
        InpaintResultPlan::Composite {
            resize_generated: true
        }
    );
    assert_eq!(
        plan_inpaint_result((1024, 1024), (1024, 1024), true),
        InpaintResultPlan::Composite {
            resize_generated: false
        }
    );
    assert_eq!(
        plan_inpaint_result((1024, 1024), (512, 512), false),
        InpaintResultPlan::RawOutput
    );
    // The composite mask is the original luminance mask, not the inverted
    // alpha sent to OpenAI: white still means "use generated pixels".
    assert_eq!(invert_mask_alpha(255), 0);
}

// ── T4386: generated-image owner lookup keyed by filename ──────────────────

const HASH_PNG: &str = "0123456789abcdef0123456789abcdef.png";

#[test]
fn generated_image_route_scopes_the_filename_row_to_the_viewer() {
    let owned = GeneratedImageRow {
        filename: HASH_PNG,
        owner: Some("alice"),
    };
    assert_eq!(
        generated_image_route(HASH_PNG, Some("alice"), Some(owned)),
        GeneratedImageRoute::Serve {
            filename: HASH_PNG,
            media_type: "image/png"
        }
    );
    assert_eq!(
        generated_image_route(HASH_PNG, Some("bob"), Some(owned)),
        GeneratedImageRoute::NotFound
    );
    // An anonymous request for an owned row fails closed rather than relying
    // on Python's `if _user:` short-circuit.
    assert_eq!(
        generated_image_route(HASH_PNG, None, Some(owned)),
        GeneratedImageRoute::NotFound
    );
    // A shared or not-yet-imported image has no owner to check.
    assert_eq!(
        generated_image_route(HASH_PNG, Some("bob"), None),
        GeneratedImageRoute::Serve {
            filename: HASH_PNG,
            media_type: "image/png"
        }
    );
    // A row looked up under a different name is never trusted.
    assert_eq!(
        generated_image_route(
            HASH_PNG,
            Some("alice"),
            Some(GeneratedImageRow {
                filename: "ffffffffffffffff.png",
                owner: Some("alice")
            })
        ),
        GeneratedImageRoute::NotFound
    );
}

#[test]
fn generated_image_route_validates_the_name_and_pins_the_immutable_headers() {
    let owned = GeneratedImageRow {
        filename: HASH_PNG,
        owner: Some("alice"),
    };
    assert_eq!(
        generated_image_route("../../etc/passwd.png", Some("alice"), Some(owned)),
        GeneratedImageRoute::BadRequest
    );
    assert_eq!(
        generated_image_route("0123456789ABCDEF.png", Some("alice"), None),
        GeneratedImageRoute::BadRequest
    );
    assert_eq!(
        generated_image_route("0123456789abcdef.mp4", Some("alice"), None),
        GeneratedImageRoute::Serve {
            filename: "0123456789abcdef.mp4",
            media_type: "video/mp4"
        }
    );
    let headers = gallery_serving::GENERATED_IMAGE_HEADERS;
    assert!(
        headers
            .iter()
            .any(|(name, value)| *name == "Cache-Control" && value.contains("immutable"))
    );
    assert!(
        headers
            .iter()
            .any(|(name, value)| *name == "X-Content-Type-Options" && *value == "nosniff")
    );
}

// ── T4388: permissive-by-default outbound safety with fail-closed metadata ─

const PUBLIC_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

#[test]
fn outbound_safety_default_is_permissive_not_strict_only() {
    assert_eq!(
        OutboundSafetyMode::default(),
        OutboundSafetyMode::Permissive
    );

    let lan = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
    assert_eq!(
        outbound_url_safety(
            "http://ollama.local:11434",
            &[lan],
            OutboundSafetyMode::default()
        ),
        UrlSafetyDecision::Allowed
    );
    assert_eq!(
        outbound_url_safety(
            "http://ollama.local:11434",
            &[lan],
            OutboundSafetyMode::Strict
        ),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::PrivateOrLoopback(lan))
    );

    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    assert_eq!(
        outbound_url_safety(
            "http://127.0.0.1:8080",
            &[loopback],
            OutboundSafetyMode::Permissive
        ),
        UrlSafetyDecision::Allowed
    );
    assert_eq!(
        outbound_url_safety(
            "http://127.0.0.1:8080",
            &[loopback],
            OutboundSafetyMode::Strict
        ),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::PrivateOrLoopback(loopback))
    );

    // RFC 6598 shared space is only blocked in Python's block_private mode.
    let shared = IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1));
    assert_eq!(
        outbound_url_safety(
            "https://cgnat.test",
            &[shared],
            OutboundSafetyMode::Permissive
        ),
        UrlSafetyDecision::Allowed
    );
    assert_eq!(
        outbound_url_safety("https://cgnat.test", &[shared], OutboundSafetyMode::Strict),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::PrivateOrLoopback(shared))
    );

    assert_eq!(
        outbound_url_safety(
            "https://example.test",
            &[PUBLIC_IP],
            OutboundSafetyMode::Permissive
        ),
        UrlSafetyDecision::Allowed
    );
}

#[test]
fn metadata_and_special_ranges_are_refused_in_both_modes() {
    let metadata = IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254));
    for mode in [OutboundSafetyMode::Permissive, OutboundSafetyMode::Strict] {
        assert_eq!(
            outbound_url_safety("http://metadata.test", &[metadata], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::LinkLocal(metadata))
        );
        let mapped = IpAddr::V6(
            "::ffff:169.254.169.254"
                .parse::<Ipv6Addr>()
                .expect("v6 literal"),
        );
        assert_eq!(
            outbound_url_safety("http://metadata.test", &[mapped], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::LinkLocal(IpAddr::V4(Ipv4Addr::new(
                169, 254, 169, 254
            ))))
        );
        let link_local_v6 = IpAddr::V6("fe80::1".parse::<Ipv6Addr>().expect("v6 literal"));
        assert!(matches!(
            outbound_url_safety("http://[fe80::1]", &[link_local_v6], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::LinkLocal(_))
        ));
        let multicast = IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1));
        assert_eq!(
            outbound_url_safety("http://mcast.test", &[multicast], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::Disallowed(multicast))
        );
        let unspecified = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        assert_eq!(
            outbound_url_safety("http://unspec.test", &[unspecified], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::Disallowed(unspecified))
        );
        let reserved = IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1));
        assert_eq!(
            outbound_url_safety("http://reserved.test", &[reserved], mode),
            UrlSafetyDecision::Rejected(UrlSafetyRejection::Disallowed(reserved))
        );
    }
    assert_eq!(
        UrlSafetyRejection::LinkLocal(metadata).reason(),
        "link-local address blocked (SSRF metadata risk)"
    );
}

#[test]
fn outbound_safety_rejects_bad_schemes_empty_urls_and_unresolved_hosts() {
    assert_eq!(
        outbound_url_safety(
            "file:///etc/passwd",
            &[PUBLIC_IP],
            OutboundSafetyMode::Permissive
        ),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::BadScheme("file"))
    );
    assert_eq!(
        outbound_url_safety("   ", &[PUBLIC_IP], OutboundSafetyMode::Permissive),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::EmptyUrl)
    );
    assert_eq!(
        outbound_url_safety(
            "http:///nohost",
            &[PUBLIC_IP],
            OutboundSafetyMode::Permissive
        ),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::NoHost)
    );
    assert_eq!(
        outbound_url_safety("https://example.test", &[], OutboundSafetyMode::Permissive),
        UrlSafetyDecision::Rejected(UrlSafetyRejection::Unresolved)
    );
}
