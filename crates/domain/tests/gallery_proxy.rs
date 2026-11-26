//! Behaviour tests for the pure gallery proxy / editor decisions.
//!
//! The module is included by path so this target is self-contained until the
//! crate root wires `pub mod gallery_proxy;`. Once wired, the same source is
//! compiled into the library and these tests keep pinning it.

#[path = "../src/gallery_proxy.rs"]
pub mod gallery_proxy;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use gallery_proxy::*;

fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(a, b, c, d))
}

// ── Invariant 1: registered endpoints only, admins not exempt ───────────────

#[test]
fn unregistered_base_is_refused_for_regular_user() {
    let rows = [RegisteredEndpoint::image(
        "https://sd.local:7860",
        Some("alice"),
    )];
    let request = ProxyRequest::new(
        "http://169.254.169.254/latest",
        Some("alice"),
        CallerRole::User,
    );
    assert_eq!(
        resolve_proxy_target(&rows, &request),
        ProxyTarget::Refused(ProxyRefusal::Unregistered)
    );
}

#[test]
fn admin_is_not_exempt_from_registration() {
    // Mutation: adding an admin bypass that returns the requested base would
    // turn this assertion red. The role is deliberately never read.
    let rows = [RegisteredEndpoint::image("https://sd.local:7860", None)];
    for base in [
        "http://169.254.169.254/",
        "https://internal.example/v1",
        "https://evil.test",
    ] {
        let request = ProxyRequest::new(base, Some("root"), CallerRole::Admin);
        assert_eq!(
            resolve_proxy_target(&rows, &request),
            ProxyTarget::Refused(ProxyRefusal::Unregistered),
            "admin must not be able to use unregistered base {base}"
        );
    }
}

#[test]
fn admin_and_user_get_the_same_answer() {
    let rows = [RegisteredEndpoint::image("https://sd.local:7860", None)];
    let unregistered = "https://not-registered.local";
    let user = ProxyRequest::new(unregistered, Some("bob"), CallerRole::User);
    let admin = ProxyRequest::new(unregistered, Some("bob"), CallerRole::Admin);
    let user_verdict = resolve_proxy_target(&rows, &user);
    let admin_verdict = resolve_proxy_target(&rows, &admin);
    assert_eq!(user_verdict, admin_verdict);
    assert_eq!(
        user_verdict,
        ProxyTarget::Refused(ProxyRefusal::Unregistered)
    );
}

#[test]
fn registered_base_resolves_to_the_canonical_row_url() {
    let rows = [RegisteredEndpoint::image(
        "https://sd.local:7860/v1",
        Some("alice"),
    )];
    // The client may spell the same base with a trailing slash and no /v1;
    // the outbound base must still be the row's canonical string.
    let request = ProxyRequest::new("https://sd.local:7860/", Some("alice"), CallerRole::User);
    assert_eq!(
        resolve_proxy_target(&rows, &request),
        ProxyTarget::Use {
            base_url: "https://sd.local:7860/v1"
        }
    );
}

#[test]
fn requested_base_is_never_the_outbound_base() {
    let rows = [RegisteredEndpoint::image("https://sd.local:7860/v1", None)];
    let request = ProxyRequest::new("https://sd.local:7860/v1", None, CallerRole::Admin);
    assert_eq!(
        resolve_proxy_target(&rows, &request),
        ProxyTarget::Use {
            base_url: rows[0].base_url
        }
    );
}

#[test]
fn viewer_prefers_their_own_row_over_a_shared_one() {
    // Both rows normalize to the same base; the viewer's own row wins and its
    // canonical URL is what the caller must use.
    let rows = [
        RegisteredEndpoint::image("https://sd.local", None),
        RegisteredEndpoint::image("https://sd.local/v1", Some("alice")),
    ];
    let request = ProxyRequest::new("https://sd.local", Some("alice"), CallerRole::User);
    assert_eq!(
        resolve_proxy_target(&rows, &request),
        ProxyTarget::Use {
            base_url: "https://sd.local/v1"
        }
    );
}

#[test]
fn foreign_disabled_and_non_image_rows_are_not_registrations() {
    let shared = RegisteredEndpoint::image("https://registered.local", None);
    let foreign = RegisteredEndpoint::image("https://foreign.local", Some("bob"));
    let disabled = RegisteredEndpoint {
        state: EndpointState::Disabled,
        ..RegisteredEndpoint::image("https://disabled.local", None)
    };
    let other_model = RegisteredEndpoint {
        model: EndpointModel::Other,
        ..RegisteredEndpoint::image("https://llm.local", None)
    };
    let rows = [foreign, disabled, other_model];
    for base in [
        "https://foreign.local",
        "https://disabled.local",
        "https://llm.local",
    ] {
        let request = ProxyRequest::new(base, Some("alice"), CallerRole::Admin);
        assert_eq!(
            resolve_proxy_target(&rows, &request),
            ProxyTarget::Refused(ProxyRefusal::Unregistered),
            "{base} must not resolve"
        );
    }
    // A shared row is still visible and resolves for any viewer.
    let shared_rows = [shared];
    let request = ProxyRequest::new("https://registered.local", None, CallerRole::User);
    assert_eq!(
        resolve_proxy_target(&shared_rows, &request),
        ProxyTarget::Use {
            base_url: "https://registered.local"
        }
    );
}

#[test]
fn default_target_comes_from_a_registered_row_or_refuses() {
    assert_eq!(
        resolve_default_target(&[], Some("alice")),
        ProxyTarget::Refused(ProxyRefusal::MissingBase)
    );
    let rows = [
        RegisteredEndpoint::image("https://shared.local", None),
        RegisteredEndpoint::image("https://mine.local", Some("alice")),
    ];
    assert_eq!(
        resolve_default_target(&rows, Some("alice")),
        ProxyTarget::Use {
            base_url: "https://mine.local"
        }
    );
    assert_eq!(
        resolve_default_target(&rows, Some("carol")),
        ProxyTarget::Use {
            base_url: "https://shared.local"
        }
    );
}

#[test]
fn empty_requested_base_is_refused_by_explicit_resolution() {
    let rows = [RegisteredEndpoint::image("https://sd.local", None)];
    let request = ProxyRequest::new("   ", None, CallerRole::Admin);
    assert_eq!(
        resolve_proxy_target(&rows, &request),
        ProxyTarget::Refused(ProxyRefusal::MissingBase)
    );
}

// ── Invariant 2: SSRF validation and IP pinning ─────────────────────────────

#[test]
fn cloud_metadata_address_is_refused() {
    let metadata = v4(169, 254, 169, 254);
    assert_eq!(
        validate_outbound_url("http://169.254.169.254/latest/meta-data", &[metadata]),
        Err(UrlRejection::BlockedAddress(metadata))
    );
}

#[test]
fn loopback_private_and_shared_addresses_are_refused() {
    for ip in [
        v4(127, 0, 0, 1),
        v4(10, 1, 2, 3),
        v4(172, 16, 0, 1),
        v4(192, 168, 1, 2),
        v4(100, 64, 0, 1),
        v4(0, 0, 0, 0),
        v4(224, 0, 0, 1),
        v4(240, 0, 0, 1),
    ] {
        assert_eq!(
            validate_outbound_url("https://endpoint.local/v1", &[ip]),
            Err(UrlRejection::BlockedAddress(ip)),
            "{ip} must be refused"
        );
    }
}

#[test]
fn ipv6_loopback_link_local_and_mapped_v4_are_refused() {
    let unspecified = IpAddr::V6(Ipv6Addr::UNSPECIFIED);
    let loopback = IpAddr::V6(Ipv6Addr::LOCALHOST);
    let link_local = IpAddr::V6(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1));
    let unique_local = IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1));
    let mapped_metadata = IpAddr::V6(Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0xa9fe, 0xa9fe));
    for ip in [
        unspecified,
        loopback,
        link_local,
        unique_local,
        mapped_metadata,
    ] {
        assert_eq!(
            validate_outbound_url("https://endpoint.local/v1", &[ip]),
            Err(UrlRejection::BlockedAddress(ip)),
            "{ip} must be refused"
        );
    }
}

#[test]
fn globally_routable_target_is_pinned_to_sorted_unique_addresses() {
    let first = v4(93, 184, 216, 34);
    let second = IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111));
    // Deliberately unsorted, with a duplicate, to pin deterministic output.
    let resolved = [second, first, first];
    let pinned = validate_outbound_url("https://sd.example:8443/v1", &resolved)
        .expect("globally routable addresses must be accepted");
    assert_eq!(pinned.host, "sd.example");
    assert_eq!(pinned.port, Some(8443));
    assert_eq!(&*pinned.addresses, &[first, second]);
}

#[test]
fn unresolved_and_invalid_urls_are_refused() {
    assert_eq!(
        validate_outbound_url("https://sd.example", &[]),
        Err(UrlRejection::Unresolved)
    );
    assert_eq!(
        validate_outbound_url("file:///etc/passwd", &[v4(93, 184, 216, 34)]),
        Err(UrlRejection::InvalidUrl)
    );
    assert_eq!(
        validate_outbound_url("https://", &[v4(93, 184, 216, 34)]),
        Err(UrlRejection::InvalidUrl)
    );
}

#[test]
fn userinfo_and_path_cannot_impersonate_openai() {
    let exact = parse_outbound_url("https://api.openai.com/v1").expect("valid URL");
    assert!(is_openai_api_base(exact));
    let userinfo = parse_outbound_url("https://api.openai.com@evil.test/v1").expect("valid URL");
    assert!(!is_openai_api_base(userinfo));
    let path = parse_outbound_url("https://evil.test/api.openai.com/v1").expect("valid URL");
    assert!(!is_openai_api_base(path));
    let suffix = parse_outbound_url("https://api.openai.com.evil.test/v1").expect("valid URL");
    assert!(!is_openai_api_base(suffix));
    assert!(parse_outbound_url("ftp://api.openai.com").is_none());
}

#[test]
fn only_registered_paths_can_be_appended() {
    assert_eq!(
        parse_gallery_endpoint_path("/images/inpaint"),
        Some(GalleryEndpointPath::Inpaint)
    );
    assert_eq!(
        parse_gallery_endpoint_path("/sdapi/v1/img2img"),
        Some(GalleryEndpointPath::SdApiImg2Img)
    );
    assert_eq!(parse_gallery_endpoint_path("/arbitrary/user/path"), None);
    assert_eq!(parse_gallery_endpoint_path("https://evil.test/steal"), None);
    assert_eq!(parse_gallery_endpoint_path(""), None);
    assert_eq!(
        join_checked_endpoint("http://localhost:7860/v1", GalleryEndpointPath::Img2Img),
        "http://localhost:7860/v1/images/img2img"
    );
    assert_eq!(GalleryEndpointPath::ALL.len(), 8);
}

// ── Invariant 3: deterministic, bounded history ─────────────────────────────

#[test]
fn history_is_bounded_and_undo_is_deterministic() {
    let mut history = EditorHistory::with_capacity(3);
    for state in ["s1", "s2", "s3", "s4", "s5"] {
        history.commit(state);
    }
    assert_eq!(history.undo_len(), 3);
    assert_eq!(history.undo("current"), Ok("s5"));
    assert_eq!(history.undo("s5"), Ok("s4"));
    assert_eq!(history.undo("s4"), Ok("s3"));
    assert!(!history.can_undo());
    assert_eq!(history.undo("s3"), Err(HistoryError::EmptyUndo));
    // The evicted snapshot never reappears.
    assert!(history.redo_len() <= 3);
}

#[test]
fn commit_after_undo_drops_the_redo_branch() {
    let mut history = EditorHistory::new();
    history.commit("base");
    history.commit("edited");
    // `current` is the state after the last commit: undo returns "edited".
    assert_eq!(history.undo("current"), Ok("edited"));
    assert!(history.can_redo());
    history.commit("new-branch");
    assert_eq!(history.redo("edited"), Err(HistoryError::EmptyRedo));
    assert_eq!(history.undo_len(), 2);
}

#[test]
fn clearing_history_cannot_redo_into_a_stale_layer() {
    let mut history = EditorHistory::new();
    history.commit("layer-A");
    history.commit("layer-B");
    assert_eq!(history.undo("stale-layer-B"), Ok("layer-B"));
    assert!(history.can_redo());
    let generation = history.generation();
    history.clear();
    assert_eq!(history.generation(), generation.wrapping_add(1));
    assert_eq!(history.redo_len(), 0);
    assert!(!history.can_redo());
    assert_eq!(history.redo("stale-layer-B"), Err(HistoryError::EmptyRedo));
}

// ── Invariant 4: client-only, lazily loaded bundle ──────────────────────────

#[test]
fn every_allowlisted_module_is_client_safe() {
    for module in CLIENT_BUNDLE_MODULES {
        assert_eq!(
            classify_bundle_import(module),
            BundleImportDecision::ClientSafe,
            "{module} must be client-safe"
        );
    }
    // Cache-busting query strings are ignored.
    assert_eq!(
        classify_bundle_import("./editor/build/toolbar.js?v=20260708sam3"),
        BundleImportDecision::ClientSafe
    );
}

#[test]
fn server_modules_are_never_client_safe() {
    for module in SERVER_ONLY_MODULES {
        assert_eq!(
            classify_bundle_import(module),
            BundleImportDecision::RejectedServerOnly,
            "{module} is server-only"
        );
    }
    assert_eq!(
        classify_bundle_import("../../server/database.js"),
        BundleImportDecision::RejectedServerOnly
    );
}

#[test]
fn client_allowlist_is_pinned_and_contains_no_server_module() {
    // A literal copy pins the allowlist: adding a module requires updating
    // this expectation, so a server module cannot be smuggled in.
    let expected: &[&str] = &[
        "./colorPicker.js",
        "./dragSort.js",
        "./editor/ai-inpaint.js",
        "./editor/ai-models.js",
        "./editor/ai-rembg.js",
        "./editor/ai-tool-runner.js",
        "./editor/ai-tools-misc.js",
        "./editor/build/controls.js",
        "./editor/build/popups.js",
        "./editor/build/right-panel.js",
        "./editor/build/toolbar.js",
        "./editor/build/topbar.js",
        "./editor/build/transform-popup.js",
        "./editor/canvas-coords.js",
        "./editor/canvas-events.js",
        "./editor/canvas-transforms.js",
        "./editor/checkerboard.js",
        "./editor/clipboard-and-drop.js",
        "./editor/composite-helpers.js",
        "./editor/filters/blur.js",
        "./editor/filters/edge-feather.js",
        "./editor/fx/adj-popup.js",
        "./editor/fx/filter-string.js",
        "./editor/fx/histogram.js",
        "./editor/fx/pixel-pass.js",
        "./editor/harmonize-masks.js",
        "./editor/history-panel.js",
        "./editor/keyboard-shortcuts.js",
        "./editor/layer-helpers.js",
        "./editor/layer-panel.js",
        "./editor/mask-utils.js",
        "./editor/shortcuts-popover.js",
        "./editor/slider-ux.js",
        "./editor/snap.js",
        "./editor/state.js",
        "./editor/stroke-pipeline.js",
        "./editor/stroke-tool-sliders.js",
        "./editor/tools/clone.js",
        "./editor/tools/crop.js",
        "./editor/tools/flood-fill.js",
        "./editor/tools/lasso-mask.js",
        "./editor/tools/lasso.js",
        "./editor/tools/move.js",
        "./editor/tools/stroke.js",
        "./editor/tools/transform-drag.js",
        "./editor/tools/transform-handles.js",
        "./editor/tools/transform-session.js",
        "./editor/tools/wand.js",
        "./editor/wire-import.js",
        "./editor/wire-inpaint-controls.js",
        "./editor/wire-merge-buttons.js",
        "./editor/wire-selection-controls.js",
        "./editor/wire-topbar-menus.js",
        "./editor/wire-topbar-overflow.js",
        "./editor/wire-topbar.js",
        "./galleryEditor.js",
        "./modalManager.js",
        "./spinner.js",
        "./ui.js",
    ];
    assert_eq!(CLIENT_BUNDLE_MODULES, expected);
    for module in CLIENT_BUNDLE_MODULES {
        assert!(
            !SERVER_ONLY_MODULES.contains(module),
            "{module} is server-only"
        );
    }
}

#[test]
fn editor_bundle_is_lazy_and_client_only() {
    assert_eq!(EDITOR_LOAD_POLICY, EditorLoadPolicy::LazyOnFirstUse);
    assert!(!load_editor_on_page_start());
    assert!(load_editor_on_edit_open());
}

// ── Pure operation decisions ────────────────────────────────────────────────

#[test]
fn sharpen_parameters_follow_unsharp_mask_contract() {
    let params = sharpen_params(DEFAULT_SHARPEN_AMOUNT);
    assert_eq!(params.radius, 2.0);
    assert_eq!(params.strength, 1.0); // percent = int(0.5 * 200) = 100
    assert_eq!(params.threshold, 3.0);
    assert_eq!(sharpen_params(0.0).strength, 0.0);
    assert_eq!(sharpen_params(100.0).strength, 2.0);
    assert_eq!(sharpen_params(150.0).strength, 2.0); // clamped
    assert_eq!(sharpen_params(-5.0).strength, 0.0);
    assert_eq!(sharpen_params(f64::NAN).strength, 1.0); // default 50%
}

#[test]
fn style_transfer_strength_defaults_and_clamps() {
    assert_eq!(style_transfer_strength(None), 0.55);
    assert_eq!(style_transfer_strength(Some(0.2)), 0.2);
    assert_eq!(style_transfer_strength(Some(2.0)), 1.0);
    assert_eq!(style_transfer_strength(Some(-1.0)), 0.0);
    assert_eq!(style_transfer_strength(Some(f64::NAN)), 0.55);
}

#[test]
fn proxy_operations_map_to_registered_paths() {
    assert_eq!(
        proxy_path(ProxyOperation::Inpaint),
        GalleryEndpointPath::Inpaint
    );
    assert_eq!(
        proxy_path(ProxyOperation::Harmonize),
        GalleryEndpointPath::Harmonize
    );
    assert_eq!(
        proxy_path(ProxyOperation::StyleTransfer),
        GalleryEndpointPath::Generations
    );
    assert_eq!(
        proxy_dispatch(ProxyOperation::Inpaint, true),
        ImageDispatch::Proxy {
            path: GalleryEndpointPath::Inpaint
        }
    );
    assert_eq!(
        proxy_dispatch(ProxyOperation::Harmonize, false),
        ImageDispatch::Unavailable {
            feature: UnavailableFeature::NoEndpoint
        }
    );
}

#[test]
fn unavailable_backends_are_disabled_with_a_documented_reason() {
    let sam = sam_dispatch();
    let rembg = remove_bg_dispatch();
    let diffusion = local_diffusion_dispatch();
    assert_eq!(
        sam,
        ImageDispatch::Unavailable {
            feature: UnavailableFeature::SamMask
        }
    );
    assert_eq!(
        rembg,
        ImageDispatch::Unavailable {
            feature: UnavailableFeature::RemoveBackground
        }
    );
    assert_eq!(
        diffusion,
        ImageDispatch::Unavailable {
            feature: UnavailableFeature::LocalDiffusion
        }
    );
    for feature in [
        UnavailableFeature::SamMask,
        UnavailableFeature::RemoveBackground,
        UnavailableFeature::LocalDiffusion,
        UnavailableFeature::NoEndpoint,
    ] {
        assert_ne!(feature.reason(), "");
    }
    assert_eq!(SAM_IMAGE_INPUT_SHAPE, [1, 3, 1024, 1024]);
    assert_eq!(SAM_EMBEDDING_SHAPE, [1, 256, 64, 64]);
    assert_ne!(UnavailableFeature::SamMask.reason(), "");
}

#[test]
fn composite_skips_hidden_and_transparent_layers_bottom_to_top() {
    let layers = [
        LayerView {
            id: "bg",
            visible: true,
            opacity: 1.0,
        },
        LayerView {
            id: "hidden",
            visible: false,
            opacity: 1.0,
        },
        LayerView {
            id: "clear",
            visible: true,
            opacity: 0.0,
        },
        LayerView {
            id: "mask",
            visible: true,
            opacity: 0.5,
        },
    ];
    assert_eq!(composite_order(&layers), vec!["bg", "mask"]);
    let above_one = [LayerView {
        id: "over",
        visible: true,
        opacity: 2.0,
    }];
    assert_eq!(composite_order(&above_one), vec!["over"]);
}

#[test]
fn crop_wand_lasso_and_transform_decisions_are_deterministic() {
    let rect = CropRect {
        x: 2,
        y: 3,
        width: 4,
        height: 5,
    };
    assert_eq!(crop_decision(rect, 10, 10), CropDecision::Accept);
    assert_eq!(crop_decision(rect, 5, 10), CropDecision::Reject);
    assert_eq!(
        crop_decision(CropRect { x: -1, ..rect }, 10, 10),
        CropDecision::Reject
    );
    assert_eq!(
        crop_decision(CropRect { width: 0, ..rect }, 10, 10),
        CropDecision::Reject
    );
    assert_eq!(wand_tolerance(24), DEFAULT_WAND_TOLERANCE);
    assert_eq!(wand_tolerance(-2), 0);
    assert_eq!(wand_tolerance(300), 255);
    assert!(lasso_within_bounds(&[(0, 0), (9, 9)], 10, 10));
    assert!(!lasso_within_bounds(&[(0, 0), (10, 9)], 10, 10));
    assert!(!lasso_within_bounds(&[(0, 0)], 0, 10));

    let transform = transform_params(-4, 0, -30.0, true, true);
    assert_eq!(transform.width, 1);
    assert_eq!(transform.height, 1);
    assert_eq!(transform.rotation_degrees, 330.0);
    assert_eq!(transform.flip, TransformFlip::Both);
    assert_eq!(
        transform_params(10, 10, 0.0, false, false).flip,
        TransformFlip::None
    );
}

#[test]
fn autosave_coalesces_edits_and_draft_writes_pick_a_verb() {
    assert_eq!(autosave_decision(false, true, false), AutosaveAction::Skip);
    assert_eq!(autosave_decision(true, false, false), AutosaveAction::Skip);
    assert_eq!(
        autosave_decision(true, true, false),
        AutosaveAction::Schedule
    );
    assert_eq!(
        autosave_decision(true, true, true),
        AutosaveAction::Reschedule
    );
    assert_eq!(AUTOSAVE_DEBOUNCE_MS, 800);
    assert_eq!(DRAFT_PAYLOAD_VERSION, 2);
    assert_eq!(draft_write_decision(false), DraftWrite::Create);
    assert_eq!(draft_write_decision(true), DraftWrite::Update);
}
