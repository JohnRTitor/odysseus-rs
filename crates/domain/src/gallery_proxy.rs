//! Pure decisions for the gallery image proxies and the canvas editor.
//!
//! Ported from `routes/gallery/gallery_routes.py`, `src/url_safety.py`, and the
//! `static/js/editor/*` modules. Everything here is a decision over values that
//! have already been parsed or looked up by an IO-owning crate: no network, no
//! clock, no database, no image decoding, and no UI rendering.
//!
//! The load-bearing rules, each pinned by a test in `tests/gallery_proxy.rs`:
//!
//! * A proxy base must resolve to a *registered*, visible, enabled image
//!   endpoint row. The canonical URL comes from that row, never from the
//!   request body, and the caller's role is deliberately ignored — **admins
//!   are not exempt** (`gallery_routes.py:1291-1306`).
//! * An outbound URL is accepted only when every injected resolved address is
//!   globally routable; loopback, link-local (cloud metadata), private,
//!   shared and reserved addresses are refused. The accepted addresses are
//!   returned so the caller can pin the connection to them while keeping SNI
//!   and `Host` (`url_safety.py`, `webhook_manager.py:177`).
//! * History is bounded and deterministic; committing after an undo drops the
//!   redo branch, and clearing history makes a stale layer unreachable.
//! * The editor bundle loads lazily on first edit, and its import allowlist is
//!   client-only: a server module can never be imported by the bundle.

#![deny(missing_docs)]

use std::{
    collections::VecDeque,
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
};

/// Maximum number of undo snapshots kept by the editor (`MAX_HISTORY`).
pub const MAX_HISTORY: usize = 20;

/// Debounce window for editor draft autosave, in milliseconds
/// (`PERSIST_DEBOUNCE_MS`).
pub const AUTOSAVE_DEBOUNCE_MS: u64 = 800;

/// Version written into every editor draft payload (`_buildDraftPayload`).
pub const DRAFT_PAYLOAD_VERSION: u8 = 2;

/// Default magic-wand tolerance (`state.wandTolerance`).
pub const DEFAULT_WAND_TOLERANCE: u8 = 24;

/// Default denoising strength of `/api/gallery/style-transfer` (`0.55`).
pub const DEFAULT_STYLE_STRENGTH: f64 = 0.55;

/// Default sharpen amount from `ge-sharpen-amount` (`50`, i.e. 50%).
pub const DEFAULT_SHARPEN_AMOUNT: f64 = 50.0;

// ─────────────────────────────────────────────────────────────────────────────
// Proxy target: registered endpoints only, admins not exempt (T1805/T1806)
// ─────────────────────────────────────────────────────────────────────────────

/// The caller's privilege. Deliberately *not* consulted when resolving a
/// proxy target: an admin supplying an unregistered URL is refused exactly as
/// a regular user is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRole {
    /// An administrator.
    Admin,
    /// A regular user.
    User,
}

/// Model family of an endpoint row. Only image rows are proxy targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointModel {
    /// An image generation / editing endpoint.
    Image,
    /// Any other model family.
    Other,
}

/// Enabled state of an endpoint row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointState {
    /// Available.
    Enabled,
    /// Disabled; invisible to the proxy.
    Disabled,
}

/// An endpoint row as seen by the proxy registration check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegisteredEndpoint<'a> {
    /// Canonical base URL from the database row, never from the request body.
    pub base_url: &'a str,
    /// Row owner. `None` is a shared row visible to every caller.
    pub owner: Option<&'a str>,
    /// Model family of the row.
    pub model: EndpointModel,
    /// Enabled state of the row.
    pub state: EndpointState,
}

impl<'a> RegisteredEndpoint<'a> {
    /// Build a registered, enabled image endpoint row.
    #[must_use]
    pub const fn image(base_url: &'a str, owner: Option<&'a str>) -> Self {
        Self {
            base_url,
            owner,
            model: EndpointModel::Image,
            state: EndpointState::Enabled,
        }
    }
}

/// The client's endpoint selection in a proxy request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProxyRequest<'a> {
    /// Client-supplied `_endpoint` value.
    requested_base: &'a str,
    /// The viewer, used only to prefer their own row over a shared one.
    viewer: Option<&'a str>,
    /// The caller's privilege; ignored by resolution on purpose.
    role: CallerRole,
}

impl<'a> ProxyRequest<'a> {
    /// Build a proxy request from a client-supplied base and its caller.
    #[must_use]
    pub const fn new(requested_base: &'a str, viewer: Option<&'a str>, role: CallerRole) -> Self {
        Self {
            requested_base,
            viewer,
            role,
        }
    }
}

/// Why a proxy request could not be given a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyRefusal {
    /// No `_endpoint` was supplied and no registered row could be used.
    MissingBase,
    /// The supplied base matched no registered, visible, enabled image row.
    Unregistered,
}

/// Outcome of proxy target resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyTarget<'a> {
    /// Use the canonical base URL taken from the registered row.
    Use {
        /// Canonical base URL from the database row.
        base_url: &'a str,
    },
    /// Refuse the request; no outbound request may be issued.
    Refused(ProxyRefusal),
}

/// Normalize an endpoint base like `_normalize_image_endpoint_base`: trim,
/// drop trailing slashes, then drop a trailing `/v1`.
fn normalize_base(base: &str) -> &str {
    let base = base.trim().trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    base.trim_end_matches('/')
}

/// Mirror Python's `owner_filter(..., include_shared=True)`.
fn visible_to(endpoint_owner: Option<&str>, viewer: Option<&str>) -> bool {
    viewer.is_none_or(|user| endpoint_owner.is_none_or(|owner| owner == user))
}

/// Resolve an explicit client-supplied base against the registered rows.
///
/// Only exact matches of normalized bases count. The caller's role is ignored:
/// there is no admin bypass. Ties prefer the viewer's own row over a shared
/// one, mirroring `_visible_image_endpoint_for_base`.
#[must_use]
pub fn resolve_proxy_target<'a>(
    endpoints: &'a [RegisteredEndpoint<'a>],
    request: &ProxyRequest<'_>,
) -> ProxyTarget<'a> {
    // Destructure so it is explicit that `role` is never read.
    let ProxyRequest {
        requested_base,
        viewer,
        role: _,
    } = request;

    let target = normalize_base(requested_base);
    if target.is_empty() {
        return ProxyTarget::Refused(ProxyRefusal::MissingBase);
    }

    let mut fallback: Option<&'a RegisteredEndpoint<'a>> = None;
    for endpoint in endpoints {
        if endpoint.model != EndpointModel::Image || endpoint.state == EndpointState::Disabled {
            continue;
        }
        if !visible_to(endpoint.owner, *viewer) {
            continue;
        }
        if normalize_base(endpoint.base_url) != target {
            continue;
        }
        if let Some(user) = viewer
            && endpoint.owner == Some(*user)
        {
            return ProxyTarget::Use {
                base_url: endpoint.base_url.trim_end_matches('/'),
            };
        }
        if fallback.is_none() {
            fallback = Some(endpoint);
        }
    }

    match fallback {
        Some(endpoint) => ProxyTarget::Use {
            base_url: endpoint.base_url.trim_end_matches('/'),
        },
        None => ProxyTarget::Refused(ProxyRefusal::Unregistered),
    }
}

/// Pick the first visible registered endpoint when the client supplied no
/// `_endpoint` (`_first_visible_image_endpoint`), preferring the viewer's own
/// row. This is still a database row: a client-supplied string is never used
/// as the outbound base.
#[must_use]
pub fn resolve_default_target<'a>(
    endpoints: &'a [RegisteredEndpoint<'a>],
    viewer: Option<&str>,
) -> ProxyTarget<'a> {
    let mut fallback: Option<&'a RegisteredEndpoint<'a>> = None;
    for endpoint in endpoints {
        if endpoint.model != EndpointModel::Image || endpoint.state == EndpointState::Disabled {
            continue;
        }
        if !visible_to(endpoint.owner, viewer) {
            continue;
        }
        if let Some(user) = viewer
            && endpoint.owner == Some(user)
        {
            return ProxyTarget::Use {
                base_url: endpoint.base_url.trim_end_matches('/'),
            };
        }
        if fallback.is_none() {
            fallback = Some(endpoint);
        }
    }
    match fallback {
        Some(endpoint) => ProxyTarget::Use {
            base_url: endpoint.base_url.trim_end_matches('/'),
        },
        None => ProxyTarget::Refused(ProxyRefusal::MissingBase),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SSRF hardening and pinned targets (T1805/T1806)
// ─────────────────────────────────────────────────────────────────────────────

/// The only schemes an outbound proxy request may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlScheme {
    /// Plain HTTP (the local-first default).
    Http,
    /// TLS HTTP.
    Https,
}

/// The authority of a parsed outbound URL (no IO performed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutboundUrl<'a> {
    /// Validated scheme.
    pub scheme: UrlScheme,
    /// Host after userinfo has been stripped — never a substring of the path.
    pub host: &'a str,
    /// Explicit port, if present.
    pub port: Option<u16>,
}

/// Parse the scheme, host and port of an outbound URL.
///
/// Userinfo is discarded so `https://api.openai.com@evil.test/v1` resolves to
/// host `evil.test`, not `api.openai.com`. An unbracketed IPv6 literal or a
/// malformed port is rejected.
#[must_use]
pub fn parse_outbound_url(raw: &str) -> Option<OutboundUrl<'_>> {
    let raw = raw.trim();
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "http" => UrlScheme::Http,
        "https" => UrlScheme::Https,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    // Anything before the last '@' is userinfo, never part of the host.
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']')?;
        let host = &stripped[..end];
        let tail = &stripped[end + 1..];
        let port = match tail.strip_prefix(':') {
            Some(port) => Some(port.parse::<u16>().ok()?),
            None if tail.is_empty() => None,
            None => return None,
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port.parse::<u16>().ok()?)),
            None => (authority, None),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some(OutboundUrl { scheme, host, port })
}

/// Exact-hostname check for the OpenAI image API (`_is_openai_api_base`).
///
/// A path or userinfo containing `api.openai.com` does not match; neither does
/// a lookalike subdomain or suffix.
#[must_use]
pub fn is_openai_api_base(url: OutboundUrl<'_>) -> bool {
    url.host.eq_ignore_ascii_case("api.openai.com")
}

/// Reasons an outbound URL may not be fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlRejection {
    /// The URL could not be parsed (bad scheme, host, or port).
    InvalidUrl,
    /// The resolved address list was empty.
    Unresolved,
    /// At least one resolved address is not globally routable.
    BlockedAddress(IpAddr),
}

/// A validated target whose connection is pinned to the given addresses.
///
/// The caller connects only to `addresses` while preserving the original
/// `host` for SNI and the `Host` header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTarget<'a> {
    /// Original host, retained for SNI and `Host`.
    pub host: &'a str,
    /// Explicit port, if the URL carried one.
    pub port: Option<u16>,
    /// Deduplicated, deterministically sorted validated addresses.
    pub addresses: Box<[IpAddr]>,
}

/// Whether an IPv4 address is globally routable.
///
/// Blocks `0.0.0.0/8`, private ranges, loopback, link-local metadata
/// (`169.254.0.0/16`), RFC 6598 shared space (`100.64.0.0/10`), multicast,
/// documentation and reserved space.
fn allowed_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    if o[0] == 0 || o[0] == 127 {
        return false;
    }
    if o[0] == 10 || (o[0] == 172 && (16..=31).contains(&o[1])) || (o[0] == 192 && o[1] == 168) {
        return false;
    }
    if o[0] == 169 && o[1] == 254 {
        return false;
    }
    if o[0] == 100 && (64..=127).contains(&o[1]) {
        return false;
    }
    if (o[0] == 192 && o[1] == 0 && o[2] == 2)
        || (o[0] == 198 && o[1] == 51 && o[2] == 100)
        || (o[0] == 203 && o[1] == 0 && o[2] == 113)
    {
        return false;
    }
    !(224..=255).contains(&o[0])
}

/// Whether an IPv6 address is globally routable.
fn allowed_v6(ip: Ipv6Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_multicast()
        && !ip.is_unicast_link_local()
        && !ip.is_unique_local()
}

/// Judge an address, reducing IPv4-mapped and compatible IPv6 to their v4 form.
fn allowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => allowed_v4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped().or_else(|| v6.to_ipv4()) {
            Some(v4) => allowed_v4(v4),
            None => allowed_v6(v6),
        },
    }
}

/// Validate an outbound URL against the addresses supplied by an injected
/// resolver (no DNS is performed here).
///
/// The gallery proxy runs in the hardened mode: unlike the default
/// local-first embedding endpoint, *every* loopback, private, link-local and
/// shared address is refused. Returned addresses are sorted and deduplicated
/// so the decision is independent of resolver ordering.
///
/// # Errors
///
/// Returns [`UrlRejection::InvalidUrl`] when the URL cannot be parsed,
/// [`UrlRejection::Unresolved`] when no addresses were supplied, and
/// [`UrlRejection::BlockedAddress`] naming the first disallowed address.
pub fn validate_outbound_url<'a>(
    raw: &'a str,
    resolved_ips: &[IpAddr],
) -> Result<PinnedTarget<'a>, UrlRejection> {
    let url = parse_outbound_url(raw).ok_or(UrlRejection::InvalidUrl)?;
    if resolved_ips.is_empty() {
        return Err(UrlRejection::Unresolved);
    }
    for ip in resolved_ips {
        if !allowed_ip(*ip) {
            return Err(UrlRejection::BlockedAddress(*ip));
        }
    }
    let mut addresses = resolved_ips.to_vec();
    addresses.sort_unstable();
    addresses.dedup();
    Ok(PinnedTarget {
        host: url.host,
        port: url.port,
        addresses: addresses.into_boxed_slice(),
    })
}

/// Endpoint path suffixes a proxy may append to a validated base URL.
///
/// Python's `_GALLERY_ENDPOINT_PATHS`. Taking this enum (rather than a string)
/// means no caller-controlled path can ever be spliced into an outbound URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GalleryEndpointPath {
    /// `/images/edits`.
    Edits,
    /// `/images/generations`.
    Generations,
    /// `/images/harmonize`.
    Harmonize,
    /// `/images/img2img`.
    Img2Img,
    /// `/images/inpaint`.
    Inpaint,
    /// `/images/upscale`.
    Upscale,
    /// `/images/variations`.
    Variations,
    /// `/sdapi/v1/img2img`.
    SdApiImg2Img,
}

impl GalleryEndpointPath {
    /// Every registered path, in the order of the Python frozenset.
    pub const ALL: &'static [Self] = &[
        Self::Edits,
        Self::Generations,
        Self::Harmonize,
        Self::Img2Img,
        Self::Inpaint,
        Self::Upscale,
        Self::Variations,
        Self::SdApiImg2Img,
    ];

    /// The URL suffix this registered path represents.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Edits => "/images/edits",
            Self::Generations => "/images/generations",
            Self::Harmonize => "/images/harmonize",
            Self::Img2Img => "/images/img2img",
            Self::Inpaint => "/images/inpaint",
            Self::Upscale => "/images/upscale",
            Self::Variations => "/images/variations",
            Self::SdApiImg2Img => "/sdapi/v1/img2img",
        }
    }
}

/// Parse a path only if it is on the registered allowlist.
#[must_use]
pub fn parse_gallery_endpoint_path(path: &str) -> Option<GalleryEndpointPath> {
    GalleryEndpointPath::ALL
        .iter()
        .copied()
        .find(|candidate| candidate.as_str() == path)
}

/// Append a registered path to a validated base (`_join_checked_gallery_endpoint`).
#[must_use]
pub fn join_checked_endpoint(base: &str, path: GalleryEndpointPath) -> String {
    format!("{}{}", base.trim_end_matches('/'), path.as_str())
}

/// Image operations that proxy to a registered endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyOperation {
    /// `/api/image/inpaint`.
    Inpaint,
    /// `/api/image/harmonize` (img2img).
    Harmonize,
    /// `/api/gallery/style-transfer`.
    StyleTransfer,
}

/// Select the native endpoint path for a proxy operation.
#[must_use]
pub const fn proxy_path(operation: ProxyOperation) -> GalleryEndpointPath {
    match operation {
        ProxyOperation::Inpaint => GalleryEndpointPath::Inpaint,
        ProxyOperation::Harmonize => GalleryEndpointPath::Harmonize,
        ProxyOperation::StyleTransfer => GalleryEndpointPath::Generations,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Pure image-operation parameters and dispatch (T1807/T1808/T1810-T1812)
// ─────────────────────────────────────────────────────────────────────────────

/// Parameters for the `image` crate's `UnsharpMask`.
///
/// The values are kept as `f64` so the pure decision is independent of the
/// image crate; the IO-bearing caller converts them with
/// `UnsharpMask::new(radius as f32, strength as f32, threshold as f32)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnsharpParams {
    /// Blur radius in pixels; Python fixes this at `2`.
    pub radius: f64,
    /// Mask strength; Python's `percent / 100.0` (`percent = amount * 2`).
    pub strength: f64,
    /// Minimum luminance delta before a pixel is sharpened; Python uses `3`.
    pub threshold: f64,
}

/// Decide `UnsharpMask` parameters from the editor's 0–100 `amount` slider.
///
/// Mirrors `gallery_routes.py:1721-1730`: `amount / 100` becomes the fraction,
/// `percent = int(fraction * 200)`, radius is `2`, threshold is `3`. Values
/// outside 0–100 are clamped; a non-finite value falls back to 50%.
#[must_use]
pub fn sharpen_params(amount: f64) -> UnsharpParams {
    let amount = if amount.is_finite() {
        amount.clamp(0.0, 100.0)
    } else {
        DEFAULT_SHARPEN_AMOUNT
    };
    // `trunc` is Python's `int()` on the positive fraction.
    let percent = ((amount / 100.0) * 200.0).trunc();
    UnsharpParams {
        radius: 2.0,
        strength: percent / 100.0,
        threshold: 3.0,
    }
}

/// Decide the denoising strength of a style-transfer request.
///
/// Python defaults to `0.55` and parses the form value without clamping; a
/// strength outside 0–1 would be meaningless to an img2img backend, so the
/// pure decision clamps it and falls back to the default on invalid input.
#[must_use]
pub fn style_transfer_strength(raw: Option<f64>) -> f64 {
    raw.filter(|value| value.is_finite())
        .unwrap_or(DEFAULT_STYLE_STRENGTH)
        .clamp(0.0, 1.0)
}

/// Stages of the two-graph SAM pipeline proved by spike S3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SamStage {
    /// ViT-B image encoder.
    ImageEncoder,
    /// Prompt encoder plus mask decoder.
    MaskDecoder,
}

/// Input tensor shape of the SAM image encoder (`[1,3,1024,1024]`).
pub const SAM_IMAGE_INPUT_SHAPE: [u32; 4] = [1, 3, 1024, 1024];

/// Output tensor shape of the SAM image encoder (`[1,256,64,64]`).
pub const SAM_EMBEDDING_SHAPE: [u32; 4] = [1, 256, 64, 64];

/// A feature whose Rust backend is unavailable in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnavailableFeature {
    /// F168: SAM needs a one-time `PyTorch` ONNX export before `ort` can run.
    SamMask,
    /// F169: `rembg-rs` does not compile against current `ort`.
    RemoveBackground,
    /// F176: local Stable Diffusion is deliberately out of process.
    LocalDiffusion,
    /// No registered image endpoint is available for a proxy operation.
    NoEndpoint,
}

impl UnavailableFeature {
    /// A short, client-safe reason (never an exception string or a URL).
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::SamMask => "SAM export pending; use a registered mask endpoint",
            Self::RemoveBackground => "rembg-rs is unavailable; use a registered endpoint",
            Self::LocalDiffusion => "local diffusion is out of process; use a registered endpoint",
            Self::NoEndpoint => "no registered image endpoint configured",
        }
    }
}

/// Dispatch decision for a local or proxied image operation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ImageDispatch {
    /// Proxy to a registered endpoint at the selected path.
    Proxy {
        /// Registered path suffix to append to the canonical base.
        path: GalleryEndpointPath,
    },
    /// Sharpen locally with these `UnsharpMask` parameters.
    Sharpen {
        /// Parameters handed to the image crate.
        params: UnsharpParams,
    },
    /// Run the named `ort` graph stages.
    Ort {
        /// Ordered graph stages.
        stages: &'static [SamStage],
    },
    /// Refuse with a documented reason; the feature is not stubbed as working.
    Unavailable {
        /// Feature and its client-safe reason.
        feature: UnavailableFeature,
    },
}

/// Dispatch SAM masking.
///
/// The encoder/decoder contract is pinned by S3, but the ONNX export still
/// needs a `PyTorch` host (F168), so the decision is `Unavailable` rather than
/// presenting an unexported model as usable.
#[must_use]
pub const fn sam_dispatch() -> ImageDispatch {
    ImageDispatch::Unavailable {
        feature: UnavailableFeature::SamMask,
    }
}

/// Dispatch background removal. Spike S5 failed: `rembg-rs` does not compile
/// against current `ort` and only emits a binary threshold (F169).
#[must_use]
pub const fn remove_bg_dispatch() -> ImageDispatch {
    ImageDispatch::Unavailable {
        feature: UnavailableFeature::RemoveBackground,
    }
}

/// Dispatch local diffusion. Spike S9 scoped it out of process (F176); the
/// capability remains reachable through a registered `ModelEndpoint`.
#[must_use]
pub const fn local_diffusion_dispatch() -> ImageDispatch {
    ImageDispatch::Unavailable {
        feature: UnavailableFeature::LocalDiffusion,
    }
}

/// Decide a proxy operation's dispatch given whether a registered endpoint is
/// available. With no row, the operation is refused with a documented reason.
#[must_use]
pub const fn proxy_dispatch(
    operation: ProxyOperation,
    has_registered_endpoint: bool,
) -> ImageDispatch {
    if has_registered_endpoint {
        ImageDispatch::Proxy {
            path: proxy_path(operation),
        }
    } else {
        ImageDispatch::Unavailable {
            feature: UnavailableFeature::NoEndpoint,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Canvas editor operations (T1814)
// ─────────────────────────────────────────────────────────────────────────────

/// Tools exposed by the editor toolbar (`state.tool`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorTool {
    /// Move a layer.
    Move,
    /// Crop the canvas.
    Crop,
    /// Resize / rotate / flip a layer.
    Transform,
    /// Paint with the brush.
    Brush,
    /// Erase pixels.
    Eraser,
    /// Clone-stamp pixels.
    Clone,
    /// Freehand polygon selection.
    Lasso,
    /// Contiguous colour selection.
    Wand,
    /// Paint an inpaint mask.
    Inpaint,
    /// Background removal.
    RemoveBackground,
    /// img2img harmonize.
    Harmonize,
    /// Unsharp-mask sharpening.
    Sharpen,
    /// AI upscale.
    Upscale,
    /// Style transfer.
    StyleTransfer,
}

/// The layer attributes a composite decision needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayerView<'a> {
    /// Stable layer id.
    pub id: &'a str,
    /// Whether the layer is visible.
    pub visible: bool,
    /// Layer opacity; clamped to 0–1, non-finite means invisible.
    pub opacity: f32,
}

/// Decide which layers participate in the composite, bottom to top.
///
/// Hidden and fully transparent layers are skipped. The input order is kept,
/// so the decision is deterministic without a wall clock.
#[must_use]
pub fn composite_order<'a>(layers: &[LayerView<'a>]) -> Vec<&'a str> {
    layers
        .iter()
        .filter(|layer| layer.visible && layer.opacity.is_finite() && layer.opacity > 0.0)
        .map(|layer| layer.id)
        .collect()
}

/// A crop rectangle in canvas pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width in pixels.
    pub width: i32,
    /// Height in pixels.
    pub height: i32,
}

/// Whether a crop rectangle is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropDecision {
    /// Apply the crop.
    Accept,
    /// Refuse a zero-sized or out-of-bounds crop.
    Reject,
}

/// Validate a crop against the canvas dimensions.
#[must_use]
pub fn crop_decision(rect: CropRect, canvas_width: i32, canvas_height: i32) -> CropDecision {
    if canvas_width <= 0
        || canvas_height <= 0
        || rect.width <= 0
        || rect.height <= 0
        || rect.x < 0
        || rect.y < 0
        || rect.x.saturating_add(rect.width) > canvas_width
        || rect.y.saturating_add(rect.height) > canvas_height
    {
        CropDecision::Reject
    } else {
        CropDecision::Accept
    }
}

/// Clamp a magic-wand tolerance to the byte range used by the flood fill.
#[must_use]
pub fn wand_tolerance(raw: i32) -> u8 {
    let clamped = raw.clamp(i32::from(u8::MIN), i32::from(u8::MAX));
    // The clamp guarantees the value fits; the fallback is unreachable.
    u8::try_from(clamped).unwrap_or_default()
}

/// Whether a lasso polygon lies entirely inside the canvas.
#[must_use]
pub fn lasso_within_bounds(points: &[(i32, i32)], width: i32, height: i32) -> bool {
    width > 0
        && height > 0
        && points
            .iter()
            .all(|&(x, y)| x >= 0 && y >= 0 && x < width && y < height)
}

/// Horizontal / vertical flip state of a transform, as one enum rather than
/// two independent booleans.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformFlip {
    /// No flip.
    None,
    /// Mirror horizontally.
    Horizontal,
    /// Mirror vertically.
    Vertical,
    /// Mirror on both axes.
    Both,
}

/// Resolved transform parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransformParams {
    /// Target width, at least one pixel.
    pub width: u32,
    /// Target height, at least one pixel.
    pub height: u32,
    /// Rotation in degrees, normalized to `[0, 360)`.
    pub rotation_degrees: f32,
    /// Flip state.
    pub flip: TransformFlip,
}

/// Normalize transform inputs into the values applied on commit.
#[must_use]
pub fn transform_params(
    width: i32,
    height: i32,
    degrees: f32,
    flip_h: bool,
    flip_v: bool,
) -> TransformParams {
    let flip = match (flip_h, flip_v) {
        (true, true) => TransformFlip::Both,
        (true, false) => TransformFlip::Horizontal,
        (false, true) => TransformFlip::Vertical,
        (false, false) => TransformFlip::None,
    };
    TransformParams {
        // The max(1) guarantees the value fits; the fallback is unreachable.
        width: u32::try_from(width.max(1)).unwrap_or(1),
        height: u32::try_from(height.max(1)).unwrap_or(1),
        rotation_degrees: if degrees.is_finite() {
            degrees.rem_euclid(360.0)
        } else {
            0.0
        },
        flip,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Bounded, deterministic undo/redo (T1814)
// ─────────────────────────────────────────────────────────────────────────────

/// Why a history navigation was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryError {
    /// The undo stack is empty.
    EmptyUndo,
    /// The redo stack is empty, e.g. after `clear()` or a new commit.
    EmptyRedo,
}

/// Bounded snapshot history for the canvas editor.
///
/// There is no clock: callers supply the current snapshot when navigating, so
/// the same sequence of calls always yields the same snapshots. Both stacks
/// are bounded, a commit drops the redo branch, and `clear()` makes every
/// pre-clear snapshot unreachable.
#[derive(Debug)]
pub struct EditorHistory<T> {
    undo: VecDeque<T>,
    redo: VecDeque<T>,
    capacity: usize,
    generation: u64,
}

impl<T> Default for EditorHistory<T> {
    fn default() -> Self {
        Self {
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            capacity: MAX_HISTORY,
            generation: 0,
        }
    }
}

impl<T> EditorHistory<T> {
    /// Create an empty history with the standard [`MAX_HISTORY`] bound.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an empty history with an explicit bound of at least one entry.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            ..Self::default()
        }
    }

    /// Record a new state, evicting the oldest snapshot past the bound and
    /// dropping any redo branch.
    pub fn commit(&mut self, snapshot: T) {
        self.undo.push_back(snapshot);
        while self.undo.len() > self.capacity {
            self.undo.pop_front();
        }
        self.redo.clear();
    }

    /// Move back one step, returning the previous snapshot. `current` is
    /// pushed onto the redo stack so navigation is reversible.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::EmptyUndo`] and leaves both stacks untouched
    /// when there is nothing to undo.
    pub fn undo(&mut self, current: T) -> Result<T, HistoryError> {
        let Some(previous) = self.undo.pop_back() else {
            return Err(HistoryError::EmptyUndo);
        };
        self.redo.push_back(current);
        while self.redo.len() > self.capacity {
            self.redo.pop_front();
        }
        Ok(previous)
    }

    /// Move forward one step, returning the next snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`HistoryError::EmptyRedo`] and leaves both stacks untouched
    /// when there is no future state (including after `clear()`).
    pub fn redo(&mut self, current: T) -> Result<T, HistoryError> {
        let Some(next) = self.redo.pop_back() else {
            return Err(HistoryError::EmptyRedo);
        };
        self.undo.push_back(current);
        while self.undo.len() > self.capacity {
            self.undo.pop_front();
        }
        Ok(next)
    }

    /// Clear both stacks and bump the generation, invalidating any stale
    /// layer snapshot a caller might still hold.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// Current generation; changes only on `clear()`.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    /// Number of undo snapshots currently held.
    #[must_use]
    pub fn undo_len(&self) -> usize {
        self.undo.len()
    }

    /// Number of redo snapshots currently held.
    #[must_use]
    pub fn redo_len(&self) -> usize {
        self.redo.len()
    }

    /// Whether `undo()` would succeed.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Whether `redo()` would succeed.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Editor draft autosave (T1815)
// ─────────────────────────────────────────────────────────────────────────────

/// What the editor should do after a mutating operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutosaveAction {
    /// Nothing to save: the editor is closed or has no layers.
    Skip,
    /// Start a fresh debounce timer.
    Schedule,
    /// Reset the pending debounce timer (coalesce a burst of edits).
    Reschedule,
}

/// Decide autosave scheduling after a mutation.
///
/// Python's `_schedulePersist` bails out unless the editor is open with at
/// least one layer, and clears an existing timer before setting a new one, so
/// a burst of edits collapses into a single draft write.
#[must_use]
pub const fn autosave_decision(
    editor_open: bool,
    has_layers: bool,
    timer_pending: bool,
) -> AutosaveAction {
    if !editor_open || !has_layers {
        return AutosaveAction::Skip;
    }
    if timer_pending {
        AutosaveAction::Reschedule
    } else {
        AutosaveAction::Schedule
    }
}

/// Whether a draft write creates a new row or updates an existing one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DraftWrite {
    /// No `draftId` yet: POST a new draft row.
    Create,
    /// A `draftId` exists: PUT the debounced payload.
    Update,
}

/// Decide the draft write verb from whether a draft id is present.
#[must_use]
pub const fn draft_write_decision(has_draft_id: bool) -> DraftWrite {
    if has_draft_id {
        DraftWrite::Update
    } else {
        DraftWrite::Create
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Client-only, lazy editor bundle (T1817)
// ─────────────────────────────────────────────────────────────────────────────

/// When the editor bundle is loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorLoadPolicy {
    /// Import on the first edit action (`panels.js` + `loadPanel('editor')`).
    LazyOnFirstUse,
    /// Import on every page load. Rejected: 54 modules / 576 KB on the
    /// critical path for sessions that never open the editor.
    EagerAtStartup,
}

/// The chosen editor loading policy.
pub const EDITOR_LOAD_POLICY: EditorLoadPolicy = EditorLoadPolicy::LazyOnFirstUse;

/// The editor bundle is never part of the page-start critical path.
#[must_use]
pub const fn load_editor_on_page_start() -> bool {
    false
}

/// The editor bundle loads on the first `openEditor()` call and is memoised.
#[must_use]
pub const fn load_editor_on_edit_open() -> bool {
    true
}

/// Client modules the editor bundle may import, as written in the JS source
/// (query strings such as `?v=20260708sam3` are ignored by the classifier).
pub const CLIENT_BUNDLE_MODULES: &[&str] = &[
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

/// Server-only modules that must never appear in the client bundle.
///
/// These are representative specifiers from the IO-owning layers; the
/// classifier is allowlist-based, so an unlisted module is rejected even if it
/// is not named here.
pub const SERVER_ONLY_MODULES: &[&str] = &[
    "odysseus_store",
    "odysseus_web",
    "odysseus_agent",
    "odysseus_llm",
    "odysseus_services",
    "rusqlite",
    "axum",
    "reqwest",
    "tokio",
    "ort",
    "ort_sys",
    "src/database.py",
    "core/auth.py",
    "routes/gallery/gallery_routes.py",
];

/// Verdict for an import reached from the editor bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleImportDecision {
    /// The specifier is on the client-only allowlist.
    ClientSafe,
    /// The specifier is not client-safe (including every server module).
    RejectedServerOnly,
}

/// Classify an editor-bundle import against the client-only allowlist.
///
/// Query strings are ignored so the cache-busted imports in
/// `galleryEditor.js` still resolve to their allowlisted module. Anything not
/// on the allowlist — including all server-only modules — is rejected.
#[must_use]
pub fn classify_bundle_import(specifier: &str) -> BundleImportDecision {
    let module = specifier.split('?').next().unwrap_or(specifier);
    if CLIENT_BUNDLE_MODULES.contains(&module) {
        BundleImportDecision::ClientSafe
    } else {
        BundleImportDecision::RejectedServerOnly
    }
}
