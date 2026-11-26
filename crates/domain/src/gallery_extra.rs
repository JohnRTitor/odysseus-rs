//! Pure route decisions for the remaining gallery image features.
//!
//! Ported from `routes/gallery/gallery_routes.py` (`/api/gallery/ai-upscale` and
//! the OpenAI inpaint branch), `app.py:513-550` (generated-image serving) and
//! `src/url_safety.py` (outbound URL mode). Every item here is a decision over
//! values an IO-owning crate has already parsed or looked up: no network, no
//! clock, no database, no filesystem access and no image decoding. The
//! transport layer owns the request/response bodies and performs the calls;
//! it must call these functions rather than re-implementing the rules.
//!
//! The load-bearing rules, each pinned by a test in `tests/gallery_extra.rs`:
//!
//! * `/api/gallery/ai-upscale` is a **proxied** capability against a registered
//!   image endpoint. It is not the removed local Real-ESRGAN upscaler
//!   (`/api/image/upscale-local`, F167), which stays in the removed table.
//! * OpenAI inpaint needs the SD luminance mask inverted into an alpha channel
//!   (`alpha = 255 - luminance`), a fixed multipart shape and a size snapped to
//!   the three `gpt-image-1` edit dimensions. `dall-e-3` has no edit endpoint.
//! * Generated images are keyed by filename only and served only when the
//!   owning gallery row (if any) belongs to the authenticated viewer; the
//!   immutable cache headers are part of the decision.
//! * The gallery proxy deliberately has a **permissive** SSRF default, matching
//!   `url_safety.py`: loopback/private/LAN endpoints are a normal local-first
//!   setup. Link-local metadata, multicast, reserved and unspecified targets
//!   are refused in both modes; strict mode adds the private/loopback/shared
//!   lockdown used by the hardened `gallery_proxy.rs` validator.

#![deny(missing_docs)]

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use crate::{
    gallery_proxy::{GalleryEndpointPath, is_openai_api_base, parse_outbound_url},
    gallery_serving::{GalleryOwnership, generated_image_decision},
};

// ─────────────────────────────────────────────────────────────────────────────
// T4380: /api/gallery/ai-upscale is proxied, not the removed local upscaler
// ─────────────────────────────────────────────────────────────────────────────

/// The preserved proxied upscale route (`gallery_routes.py:560`).
pub const AI_UPSCALE_ROUTE: &str = "/api/gallery/ai-upscale";
/// The removed local Real-ESRGAN upscaler (`gallery_routes.py:1791`, F167).
pub const REMOVED_LOCAL_UPSCALE_ROUTE: &str = "/api/image/upscale-local";
/// Python's `form.get("scale", "2")`.
pub const DEFAULT_UPSCALE_SCALE: u32 = 2;
/// Privilege required by `require_privilege(request, "can_generate_images")`.
pub const IMAGE_GENERATION_PRIVILEGE: &str = "can_generate_images";

/// Classification of the two similarly named upscale routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleRoute {
    /// `POST /api/gallery/ai-upscale`: proxied to a registered image endpoint.
    AiUpscaleProxied,
    /// `POST /api/image/upscale-local`: removed, no maintained Rust path.
    RemovedLocalUpscaler,
    /// A different route or HTTP method; carries no upscale capability.
    Unrelated,
}

/// Classify an upscale route by exact method and path.
///
/// Only the exact POST forms map to the two capabilities; a GET on either path
/// or a lookalike path is `Unrelated`, never an enabled upscale capability.
#[must_use]
pub fn classify_upscale_route(method: &str, path: &str) -> UpscaleRoute {
    if !method.eq_ignore_ascii_case("post") {
        return UpscaleRoute::Unrelated;
    }
    match path {
        AI_UPSCALE_ROUTE => UpscaleRoute::AiUpscaleProxied,
        REMOVED_LOCAL_UPSCALE_ROUTE => UpscaleRoute::RemovedLocalUpscaler,
        _ => UpscaleRoute::Unrelated,
    }
}

/// The caller's relevant privilege for a generation route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerPrivilege {
    /// `can_generate_images` is granted.
    CanGenerateImages,
    /// The privilege is absent; generation routes must refuse.
    Other,
}

/// The parsed form fields of an AI-upscale request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiUpscaleForm<'a> {
    /// Whether a non-empty `image` upload was supplied.
    pub image_present: bool,
    /// Raw `scale` value; `None` means Python's default of `"2"`.
    pub scale: Option<&'a str>,
}

/// Why an AI-upscale request cannot be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpscaleError {
    /// No `can_generate_images` privilege (Python `require_privilege`).
    Forbidden,
    /// The form carried no `image` (400 "No image").
    NoImage,
    /// The supplied scale is not an integer (Python `int(...)` failure).
    InvalidScale,
    /// No visible image endpoint row is registered (400).
    NoEndpoint,
}

/// The validated plan for the proxied AI upscale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiUpscalePlan {
    /// The registered endpoint suffix Python posts to.
    pub endpoint_path: &'static str,
    /// Validated positive scale factor.
    pub scale: u32,
}

/// Plan the proxied `POST /api/gallery/ai-upscale` request.
///
/// Privilege, image presence, scale parsing and endpoint registration are all
/// checked before any outbound call. A zero/negative/non-numeric scale fails
/// closed rather than being clamped to the default.
///
/// # Errors
///
/// One of [`UpscaleError`] in the same order Python rejects: privilege, image,
/// scale, then endpoint.
pub fn plan_ai_upscale(
    privilege: CallerPrivilege,
    form: AiUpscaleForm<'_>,
    endpoint_available: bool,
) -> Result<AiUpscalePlan, UpscaleError> {
    if privilege != CallerPrivilege::CanGenerateImages {
        return Err(UpscaleError::Forbidden);
    }
    if !form.image_present {
        return Err(UpscaleError::NoImage);
    }
    let scale = match form.scale {
        Some(raw) => raw.parse::<u32>().map_err(|_| UpscaleError::InvalidScale)?,
        None => DEFAULT_UPSCALE_SCALE,
    };
    // Python's int() would accept "0", but a zero upscale factor is degenerate
    // and must not be sent to the diffusion endpoint.
    if scale == 0 {
        return Err(UpscaleError::InvalidScale);
    }
    if !endpoint_available {
        return Err(UpscaleError::NoEndpoint);
    }
    Ok(AiUpscalePlan {
        endpoint_path: GalleryEndpointPath::Upscale.as_str(),
        scale,
    })
}

/// The response shape of the proxied upscale call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiUpscaleOutcome<'a> {
    /// A 200 response yields the `b64_json` value, or `""` when it is absent.
    Image(&'a str),
    /// Any non-200 response is returned as an error, never as an image.
    Error,
}

/// Decide the response shape from the diffusion server's status code.
#[must_use]
pub fn ai_upscale_outcome(status: u16, b64_json: Option<&str>) -> AiUpscaleOutcome<'_> {
    if status == 200 {
        AiUpscaleOutcome::Image(b64_json.unwrap_or(""))
    } else {
        AiUpscaleOutcome::Error
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T4385: OpenAI inpaint mask inversion, size snapping and multipart payload
// ─────────────────────────────────────────────────────────────────────────────

/// Default model for an OpenAI image edit (`chosen_model or "gpt-image-1"`).
pub const OPENAI_EDIT_MODEL: &str = "gpt-image-1";
/// The aspect ratio boundary used to snap an edit size
/// (`width > height * 1.15`, `height > width * 1.15`).
pub const INPAINT_SIZE_ASPECT_THRESHOLD: f64 = 1.15;

/// Invert an SD luminance mask pixel into an OpenAI mask alpha value.
///
/// SD uses white = regenerate and black = keep; OpenAI uses transparent alpha
/// = regenerate and opaque = keep, so every pixel becomes `255 - luminance`.
#[must_use]
pub const fn invert_mask_alpha(luminance: u8) -> u8 {
    u8::MAX - luminance
}

/// The three sizes `gpt-image-1` accepts for edits (there is no `auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InpaintSize {
    /// Balanced request: `1024x1024`.
    Square,
    /// Taller request: `1024x1536`.
    Portrait,
    /// Wider request: `1536x1024`.
    Landscape,
}

impl InpaintSize {
    /// The wire value sent in the `size` form field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Square => "1024x1024",
            Self::Portrait => "1024x1536",
            Self::Landscape => "1536x1024",
        }
    }
}

/// Snap an inpaint request's dimensions to the closest supported edit size.
#[must_use]
pub fn select_inpaint_size(width: u32, height: u32) -> InpaintSize {
    let width = f64::from(width);
    let height = f64::from(height);
    if width > height * INPAINT_SIZE_ASPECT_THRESHOLD {
        InpaintSize::Landscape
    } else if height > width * INPAINT_SIZE_ASPECT_THRESHOLD {
        InpaintSize::Portrait
    } else {
        InpaintSize::Square
    }
}

/// The already-parsed values an OpenAI inpaint plan needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiInpaintInput<'a> {
    /// Endpoint base URL from the registered DB row, never from the request.
    pub base_url: &'a str,
    /// Stored API key; absent means 400 "OpenAI endpoint has no `api_key` stored".
    pub api_key: Option<&'a str>,
    /// Model chosen in the editor, falling back to [`OPENAI_EDIT_MODEL`].
    pub chosen_model: Option<&'a str>,
    /// Requested output width.
    pub width: u32,
    /// Requested output height.
    pub height: u32,
}

/// Why an OpenAI inpaint request cannot be planned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InpaintError {
    /// The endpoint base is not `api.openai.com` (the self-hosted branch owns it).
    NotOpenAiEndpoint,
    /// The OpenAI row has no stored API key (400).
    MissingApiKey,
    /// `dall-e-3` has no edits endpoint (400 "pick gpt-image-1 or dall-e-2").
    UnsupportedEditModel,
}

/// The fixed multipart shape sent to `/v1/images/edits`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiEditPayload<'a> {
    /// Registered endpoint suffix; caller-controlled paths are impossible.
    pub endpoint_path: &'static str,
    /// Source image field name (`"image"`).
    pub image_field: &'static str,
    /// Filename of the source image part (`"source.png"`).
    pub image_filename: &'static str,
    /// Mask field name (`"mask"`).
    pub mask_field: &'static str,
    /// Filename of the inverted-alpha mask part (`"mask.png"`).
    pub mask_filename: &'static str,
    /// Both uploaded parts are PNGs regardless of the source format.
    pub media_type: &'static str,
    /// Resolved model value.
    pub model: &'a str,
    /// Prompt copied from the editor.
    pub prompt: &'a str,
    /// Snapped `size` value.
    pub size: &'static str,
    /// Python sends `n` as the string `"1"`.
    pub n: &'static str,
    /// Authorization scheme; the caller supplies the secret value separately.
    pub auth_scheme: &'static str,
}

/// Plan the OpenAI inpaint multipart request.
///
/// The base URL must resolve to exactly `api.openai.com` (userinfo and
/// lookalike hosts are rejected by [`is_openai_api_base`]). The mask sent in
/// this payload is the inverted-alpha PNG; the original luminance mask is
/// retained for the final composite.
///
/// # Errors
///
/// [`InpaintError::NotOpenAiEndpoint`] for a non-OpenAI base, then
/// [`InpaintError::MissingApiKey`], then [`InpaintError::UnsupportedEditModel`].
pub fn plan_openai_inpaint<'a>(
    input: OpenAiInpaintInput<'a>,
    prompt: &'a str,
) -> Result<OpenAiEditPayload<'a>, InpaintError> {
    let candidate = if input.base_url.contains("://") {
        input.base_url.to_owned()
    } else {
        format!("https://{}", input.base_url)
    };
    let Some(parsed) = parse_outbound_url(&candidate) else {
        return Err(InpaintError::NotOpenAiEndpoint);
    };
    if !is_openai_api_base(parsed) {
        return Err(InpaintError::NotOpenAiEndpoint);
    }
    if input.api_key.is_none() {
        return Err(InpaintError::MissingApiKey);
    }
    let model = input.chosen_model.unwrap_or(OPENAI_EDIT_MODEL);
    if model.contains("dall-e-3") {
        return Err(InpaintError::UnsupportedEditModel);
    }
    Ok(OpenAiEditPayload {
        endpoint_path: GalleryEndpointPath::Edits.as_str(),
        image_field: "image",
        image_filename: "source.png",
        mask_field: "mask",
        mask_filename: "mask.png",
        media_type: "image/png",
        model,
        prompt,
        size: select_inpaint_size(input.width, input.height).as_str(),
        n: "1",
        auth_scheme: "Bearer",
    })
}

/// What to do with the model's returned image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InpaintResultPlan {
    /// Composite the generated pixels through the original SD mask so only the
    /// masked region changes; resize first when dimensions differ.
    Composite {
        /// Whether the generated image must be resized to the source size.
        resize_generated: bool,
    },
    /// Compositing failed: return the raw model output rather than blocking.
    RawOutput,
}

/// Decide how an OpenAI inpaint result is assembled.
///
/// `compose_available` is false when decoding/compositing threw; Python logs a
/// warning and returns the raw base64 in that case. The mask used for a
/// successful composite is the **original** luminance mask, not the inverted
/// alpha sent to OpenAI.
#[must_use]
pub fn plan_inpaint_result(
    source: (u32, u32),
    generated: (u32, u32),
    compose_available: bool,
) -> InpaintResultPlan {
    if !compose_available {
        return InpaintResultPlan::RawOutput;
    }
    InpaintResultPlan::Composite {
        resize_generated: source != generated,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T4386: generated-image owner lookup keyed by filename (app.py:513-550)
// ─────────────────────────────────────────────────────────────────────────────

/// A gallery row as returned by the filename lookup in `app.py:527`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GeneratedImageRow<'a> {
    /// The row's `filename`; it must equal the requested name.
    pub filename: &'a str,
    /// Row owner; `None` is a shared or auth-disabled row.
    pub owner: Option<&'a str>,
}

/// Transport outcome of a generated-image request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GeneratedImageRoute<'a> {
    /// Serve the confined filename with this media type and the immutable
    /// headers from [`crate::gallery_serving::GENERATED_IMAGE_HEADERS`].
    Serve {
        /// The validated single-component filename.
        filename: &'a str,
        /// Media type derived from the validated extension.
        media_type: &'static str,
    },
    /// The name is not a content hash (400).
    BadRequest,
    /// An owned row belongs to somebody else, the request is anonymous, or a
    /// row was looked up under a different filename (404, fail closed).
    NotFound,
}

/// Decide a generated-image response using the shared serving validator.
///
/// Filename validation runs first, so an invalid name is always 400. The row
/// lookup is IO and belongs to the caller, which must query by `filename`; a
/// row carrying a different key is refused rather than trusted. Ownership is
/// checked with [`generated_image_decision`] so a guess at another owner's hash
/// is indistinguishable from a missing image (404). Unlike Python's
/// `if _user:` short-circuit, an anonymous request for an owned row is refused
/// here: security decisions fail closed.
#[must_use]
pub fn generated_image_route<'a>(
    filename: &'a str,
    viewer: Option<&str>,
    row: Option<GeneratedImageRow<'a>>,
) -> GeneratedImageRoute<'a> {
    // Python resolves/validates the name before it looks up the gallery row,
    // so an invalid name is always 400 even when a row was supplied.
    if !crate::gallery_serving::valid_generated_filename(filename) {
        return GeneratedImageRoute::BadRequest;
    }
    let ownership = match row {
        Some(row) if row.filename == filename => Some(GalleryOwnership { owner: row.owner }),
        Some(_) => return GeneratedImageRoute::NotFound,
        None => None,
    };
    match generated_image_decision(filename, viewer, ownership.as_ref()) {
        crate::gallery_serving::GeneratedImageDecision::Serve {
            filename,
            media_type,
        } => GeneratedImageRoute::Serve {
            filename,
            media_type,
        },
        crate::gallery_serving::GeneratedImageDecision::InvalidFilename => {
            GeneratedImageRoute::BadRequest
        }
        crate::gallery_serving::GeneratedImageDecision::NotFound => GeneratedImageRoute::NotFound,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// T4388: permissive-by-default outbound safety (url_safety.py)
// ─────────────────────────────────────────────────────────────────────────────

/// Outbound URL policy. [`OutboundSafetyMode::Permissive`] is the **default**,
/// matching Python's `block_private: bool = False`: a LAN/loopback embedding
/// endpoint is the intended local-first setup.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OutboundSafetyMode {
    /// Only schemes, link-local metadata, multicast/reserved and unspecified
    /// addresses are blocked; private/loopback/shared targets are allowed.
    #[default]
    Permissive,
    /// Full SSRF lockdown: additionally blocks private, loopback and RFC 6598
    /// shared addresses (`EMBEDDING_BLOCK_PRIVATE_IPS=true`).
    Strict,
}

/// Why an outbound URL is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlSafetyRejection<'a> {
    /// The URL was empty or whitespace only (Python "URL is required").
    EmptyUrl,
    /// The scheme was neither `http` nor `https`.
    BadScheme(&'a str),
    /// No hostname could be parsed.
    NoHost,
    /// The URL could not be parsed at all.
    InvalidUrl,
    /// The injected resolver supplied no usable addresses.
    Unresolved,
    /// Link-local address: the cloud metadata SSRF vector, always refused.
    LinkLocal(IpAddr),
    /// Multicast, reserved or unspecified address, always refused.
    Disallowed(IpAddr),
    /// Private, loopback or RFC 6598 shared address in strict mode.
    PrivateOrLoopback(IpAddr),
}

impl UrlSafetyRejection<'_> {
    /// The stable, non-address part of Python's rejection reason.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::EmptyUrl => "URL is required",
            Self::BadScheme(_) => "scheme must be http or https",
            Self::NoHost => "URL has no host",
            Self::InvalidUrl => "unparseable URL",
            Self::Unresolved => "host does not resolve",
            Self::LinkLocal(_) => "link-local address blocked (SSRF metadata risk)",
            Self::Disallowed(_) => "disallowed address",
            Self::PrivateOrLoopback(_) => "private/shared/loopback address blocked",
        }
    }
}

/// Result of a pure outbound URL safety check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlSafetyDecision<'a> {
    /// Safe to fetch; the caller still pins the connection to the validated IPs.
    Allowed,
    /// Refused with a Python-shaped reason.
    Rejected(UrlSafetyRejection<'a>),
}

/// RFC 6598 carrier-grade NAT space (`100.64.0.0/10`).
fn is_shared_v4(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// Python's IPv4 `is_reserved` (`240.0.0.0/4`), which std exposes only as an
/// unstable method.
fn is_reserved_v4(ip: Ipv4Addr) -> bool {
    ip.octets()[0] >= 240
}

/// Python's IPv6 `is_reserved` (`0100::/8`), likewise unstable in std.
fn is_reserved_v6(ip: Ipv6Addr) -> bool {
    ip.segments()[0] >> 8 == 0x01
}

/// Classify a single address under a mode, reducing IPv4-mapped IPv6 to v4.
fn classify_ip(ip: IpAddr, mode: OutboundSafetyMode) -> Option<UrlSafetyRejection<'static>> {
    let ip = match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => ip,
        },
        IpAddr::V4(_) => ip,
    };
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_link_local() {
                return Some(UrlSafetyRejection::LinkLocal(ip));
            }
            if v4.is_multicast() || is_reserved_v4(v4) || v4.is_unspecified() {
                return Some(UrlSafetyRejection::Disallowed(ip));
            }
            if mode == OutboundSafetyMode::Strict
                && (v4.is_private() || v4.is_loopback() || is_shared_v4(v4))
            {
                return Some(UrlSafetyRejection::PrivateOrLoopback(ip));
            }
            None
        }
        IpAddr::V6(v6) => {
            if v6.is_unicast_link_local() {
                return Some(UrlSafetyRejection::LinkLocal(ip));
            }
            if v6.is_multicast() || is_reserved_v6(v6) || v6.is_unspecified() {
                return Some(UrlSafetyRejection::Disallowed(ip));
            }
            if mode == OutboundSafetyMode::Strict && (v6.is_unique_local() || v6.is_loopback()) {
                return Some(UrlSafetyRejection::PrivateOrLoopback(ip));
            }
            None
        }
    }
}

/// Validate an outbound URL against caller-supplied resolved IPs.
///
/// This is the `url_safety.py` policy with both `block_private` settings, not
/// the strict-only `gallery_proxy.rs::validate_outbound_url`. The default mode
/// is permissive; even there, link-local metadata and other non-global special
/// ranges are refused. Addresses are judged one by one and the first reason is
/// returned, matching Python's early exit.
#[must_use]
pub fn outbound_url_safety<'a>(
    raw: &'a str,
    resolved_ips: &[IpAddr],
    mode: OutboundSafetyMode,
) -> UrlSafetyDecision<'a> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::EmptyUrl);
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::BadScheme(trimmed));
    };
    if !matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::BadScheme(scheme));
    }
    if rest.split(['/', '?', '#']).next().is_none_or(str::is_empty) {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::NoHost);
    }
    if parse_outbound_url(trimmed).is_none() {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::InvalidUrl);
    }
    let mut saw_ip = false;
    for ip in resolved_ips {
        saw_ip = true;
        if let Some(rejection) = classify_ip(*ip, mode) {
            return UrlSafetyDecision::Rejected(rejection);
        }
    }
    if !saw_ip {
        return UrlSafetyDecision::Rejected(UrlSafetyRejection::Unresolved);
    }
    UrlSafetyDecision::Allowed
}
