//! Pure Phase 21/23 decisions for integration route contracts, webhook
//! emitters, MCP authorisation and built-in server registration.
//!
//! Ported from `routes/webhook/webhook_routes.py`, `routes/mcp/mcp_routes.py`,
//! `routes/codex_routes.py`, `companion/routes.py`, `routes/session_routes.py`
//! and `routes/chat_helpers.py`. No route is mounted and no socket is opened:
//! the crate cannot import `axum`, so the route surface is data and every
//! outbound call is expressed as a [`PinnedTransport`] the transport layer must
//! honour (T4309).
//!
//! The four webhook emitters (F310) are also data: [`emit_decision`] decides
//! whether the manager must schedule a tracked delivery, and
//! [`emit_with_registry`] delegates the actual tracking to
//! [`webhook_policy::fire_and_forget`] so an emitter cannot bypass the manager.

use crate::webhook_policy::{
    HostResolver, PinnedConnect, PrivatePolicy, TaskId, TaskRegistry, ValidatedIp, WebhookUrl,
    check_outbound_url, fire_and_forget,
};

// ── T4424 — webhook event emitters ──────────────────────────────────────────

/// The four events `ALLOWED_EVENTS` accepts (`src/webhook_manager.py:22-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WebhookEvent {
    /// Fired after a session is created.
    SessionCreated,
    /// Fired for every non-compare user message.
    ChatMessage,
    /// Fired after a chat turn completes.
    ChatCompleted,
    /// Only fired by the explicit test route.
    WebhookTest,
}

impl WebhookEvent {
    /// The wire name sent in `X-Odysseus-Event`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::SessionCreated => "session.created",
            Self::ChatMessage => "chat.message",
            Self::ChatCompleted => "chat.completed",
            Self::WebhookTest => "webhook.test",
        }
    }
}

/// The lifecycle order of the three conversation events.
///
/// `webhook.test` is deliberately outside this sequence: it is delivered only
/// by `POST /api/webhooks/{id}/test`.
pub const CONVERSATION_EVENT_ORDER: [WebhookEvent; 3] = [
    WebhookEvent::SessionCreated,
    WebhookEvent::ChatMessage,
    WebhookEvent::ChatCompleted,
];

/// Resolve an event name, refusing anything outside `ALLOWED_EVENTS`.
#[must_use]
pub fn webhook_event(name: &str) -> Option<WebhookEvent> {
    [
        WebhookEvent::SessionCreated,
        WebhookEvent::ChatMessage,
        WebhookEvent::ChatCompleted,
        WebhookEvent::WebhookTest,
    ]
    .into_iter()
    .find(|event| event.name() == name)
}

/// A payload key carried by one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadField {
    /// `session_id`.
    SessionId,
    /// `name` — only on `session.created`.
    Name,
    /// `model`.
    Model,
    /// `message` — only on `chat.message`.
    Message,
    /// `user_message` — only on `chat.completed`.
    UserMessage,
    /// `response` — only on `chat.completed`.
    Response,
    /// `message` — only on the test ping.
    Ping,
}

/// Python's payload truncation limit (`message[:2000]`, `response[:2000]`).
pub const PAYLOAD_TEXT_LIMIT: usize = 2000;

/// The exact payload keys of one event, in Python insertion order.
#[must_use]
pub fn payload_fields(event: WebhookEvent) -> &'static [PayloadField] {
    match event {
        WebhookEvent::SessionCreated => &[
            PayloadField::SessionId,
            PayloadField::Name,
            PayloadField::Model,
        ],
        WebhookEvent::ChatMessage => &[
            PayloadField::SessionId,
            PayloadField::Model,
            PayloadField::Message,
        ],
        WebhookEvent::ChatCompleted => &[
            PayloadField::SessionId,
            PayloadField::Model,
            PayloadField::UserMessage,
            PayloadField::Response,
        ],
        WebhookEvent::WebhookTest => &[PayloadField::Ping],
    }
}

/// Truncate by Unicode scalar values, matching Python's string slicing rather
/// than byte slicing.
#[must_use]
pub fn truncate_payload_text(text: &str) -> String {
    text.chars().take(PAYLOAD_TEXT_LIMIT).collect()
}

/// Why an emitter did not schedule a delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmitDecision {
    /// No manager was injected: the call is a no-op, not a panic.
    NoManager,
    /// Compare mode must not emit chat events.
    CompareMode,
    /// The event is not in `ALLOWED_EVENTS`.
    UnknownEvent,
    /// The manager must schedule a tracked fire-and-forget delivery.
    TrackDelivery,
}

/// Decide whether a call site must go through `WebhookManager`.
///
/// `fire_and_forget` is synchronous-safe and must be the only scheduling
/// path: a bare `create_task(manager.fire(...))` is collectable mid-flight.
#[must_use]
pub fn emit_decision(
    event: WebhookEvent,
    manager_available: bool,
    compare_mode: bool,
) -> EmitDecision {
    let chat_event = matches!(
        event,
        WebhookEvent::ChatMessage | WebhookEvent::ChatCompleted
    );
    if !manager_available {
        EmitDecision::NoManager
    } else if compare_mode && chat_event {
        EmitDecision::CompareMode
    } else {
        EmitDecision::TrackDelivery
    }
}

/// Apply an emitter decision to the tracked task registry.
///
/// Returns the id of the task a caller must now spawn and later release. No
/// registry entry is created for a disallowed or suppressed event.
#[must_use]
pub fn emit_with_registry(
    registry: &mut TaskRegistry,
    event: WebhookEvent,
    manager_available: bool,
    compare_mode: bool,
) -> Option<TaskId> {
    match emit_decision(event, manager_available, compare_mode) {
        EmitDecision::TrackDelivery => fire_and_forget(registry, event.name()),
        EmitDecision::NoManager | EmitDecision::CompareMode | EmitDecision::UnknownEvent => None,
    }
}

// ── T4309 — integration route contracts ────────────────────────────────────

/// HTTP verb of an integration route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// A read request.
    Get,
    /// A create or action request.
    Post,
    /// A partial update.
    Patch,
    /// A removal.
    Delete,
}

impl HttpMethod {
    /// The canonical uppercase spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// Route family owning a contract entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiFamily {
    /// `/api/webhooks*` and the synchronous chat endpoint.
    Webhooks,
    /// `/api/v1/chat`.
    Chat,
    /// The 11 `/api/mcp` routes.
    Mcp,
    /// The five `/api/companion` routes.
    Companion,
    /// The 28 `/api/codex` routes.
    Codex,
    /// The single `/api/claude/plugin.zip` route.
    ClaudePlugin,
}

/// Identity gate at the route boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    /// `require_admin`.
    Admin,
    /// An API token whose scopes include chat.
    ChatToken,
    /// A signed OAuth `state` instead of a session.
    SignedState,
    /// The companion pairing methods: GET renders, POST mints.
    CompanionPair,
    /// A signed-in session (companion ping/info/models, codex and plugins).
    Session,
}

/// Outbound transport obligation of a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportRequirement {
    /// No outbound HTTPS call: an explicit in-process route is enough.
    Local,
    /// Every outbound call must pin the TCP connect to a validated IP and
    /// keep the original `Host`/SNI (`PinnedConnect`).
    PinnedConnect,
}

/// One integration route the web crate must mount explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApiRoute {
    /// Owning family.
    pub family: ApiFamily,
    /// Accepted verb.
    pub method: HttpMethod,
    /// Full mounted path, including the router prefix.
    pub path: &'static str,
    /// Identity gate.
    pub auth: RouteAuth,
    /// Outbound transport obligation.
    pub transport: TransportRequirement,
}

impl ApiRoute {
    /// Record one explicit route.
    #[must_use]
    pub const fn new(
        family: ApiFamily,
        method: HttpMethod,
        path: &'static str,
        auth: RouteAuth,
        transport: TransportRequirement,
    ) -> Self {
        Self {
            family,
            method,
            path,
            auth,
            transport,
        }
    }

    /// Whether this route is served by an explicit router entry.
    ///
    /// No server function may replace any of these paths (`API_MIGRATION.md` §1.2).
    #[must_use]
    pub const fn is_explicit_route(self) -> bool {
        true
    }
}

/// `GET /api/webhooks` and the four mutations from `webhook_routes.py:71-179`.
pub const WEBHOOK_ROUTES: [ApiRoute; 5] = [
    ApiRoute::new(
        ApiFamily::Webhooks,
        HttpMethod::Get,
        "/api/webhooks",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Webhooks,
        HttpMethod::Post,
        "/api/webhooks",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Webhooks,
        HttpMethod::Post,
        "/api/webhooks/{webhook_id}/test",
        RouteAuth::Admin,
        TransportRequirement::PinnedConnect,
    ),
    ApiRoute::new(
        ApiFamily::Webhooks,
        HttpMethod::Patch,
        "/api/webhooks/{webhook_id}",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Webhooks,
        HttpMethod::Delete,
        "/api/webhooks/{webhook_id}",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
];

/// The token-authenticated chat endpoint: an explicit route, never a server
/// function, with a strictly owner-resumed session (`webhook_routes.py:237`).
pub const API_CHAT_ROUTE: ApiRoute = ApiRoute::new(
    ApiFamily::Chat,
    HttpMethod::Post,
    "/api/v1/chat",
    RouteAuth::ChatToken,
    TransportRequirement::PinnedConnect,
);

/// The 11 `/api/mcp` routes from `routes/mcp/mcp_routes.py`.
pub const MCP_ROUTES: [ApiRoute; 11] = [
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Get,
        "/api/mcp/servers",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Post,
        "/api/mcp/servers",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Post,
        "/api/mcp/servers/{server_id}/reconnect",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Patch,
        "/api/mcp/servers/{server_id}",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Delete,
        "/api/mcp/servers/{server_id}",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Get,
        "/api/mcp/tools",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Get,
        "/api/mcp/servers/{server_id}/tools",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Patch,
        "/api/mcp/servers/{server_id}/tools",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Get,
        "/api/mcp/oauth/authorize/{server_id}",
        RouteAuth::Admin,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Get,
        "/api/mcp/oauth/callback",
        RouteAuth::SignedState,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Mcp,
        HttpMethod::Post,
        "/api/mcp/oauth/exchange/{server_id}",
        RouteAuth::Admin,
        TransportRequirement::PinnedConnect,
    ),
];

/// The five companion routes from `companion/routes.py:83-195`.
pub const COMPANION_ROUTES: [ApiRoute; 5] = [
    ApiRoute::new(
        ApiFamily::Companion,
        HttpMethod::Get,
        "/api/companion/ping",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Companion,
        HttpMethod::Get,
        "/api/companion/info",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Companion,
        HttpMethod::Get,
        "/api/companion/models",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Companion,
        HttpMethod::Get,
        "/api/companion/pair",
        RouteAuth::CompanionPair,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Companion,
        HttpMethod::Post,
        "/api/companion/pair",
        RouteAuth::CompanionPair,
        TransportRequirement::Local,
    ),
];

/// The 28 `/api/codex` routes, including the codex plugin archive.
pub const CODEX_ROUTES: [ApiRoute; 28] = [
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/capabilities",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/plugin.zip",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/todos",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/todos",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/emails",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/emails/{uid}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/emails/draft-document",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/emails/draft",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/emails/send",
        RouteAuth::Session,
        TransportRequirement::PinnedConnect,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/memory",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/memory",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Delete,
        "/api/codex/memory/{id}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/calendar/events",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/calendar/events",
        RouteAuth::Session,
        TransportRequirement::PinnedConnect,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Delete,
        "/api/codex/calendar/events/{uid}",
        RouteAuth::Session,
        TransportRequirement::PinnedConnect,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/documents",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/documents/{id}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/documents",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Delete,
        "/api/codex/documents/{id}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/cookbook/tasks",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/cookbook/servers",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/cookbook/output/{session}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/cookbook/serve",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/cookbook/stop/{session}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/cookbook/cached",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Get,
        "/api/codex/cookbook/presets",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/cookbook/preset/{name}",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
    ApiRoute::new(
        ApiFamily::Codex,
        HttpMethod::Post,
        "/api/codex/cookbook/adopt",
        RouteAuth::Session,
        TransportRequirement::Local,
    ),
];

/// `/api/claude/plugin.zip` from `codex_routes.py:891`.
pub const CLAUDE_PLUGIN_ROUTE: ApiRoute = ApiRoute::new(
    ApiFamily::ClaudePlugin,
    HttpMethod::Get,
    "/api/claude/plugin.zip",
    RouteAuth::Session,
    TransportRequirement::Local,
);

/// Every route contract in declaration order: 5 + 1 + 11 + 5 + 28 + 1.
pub fn all_routes() -> impl Iterator<Item = &'static ApiRoute> {
    WEBHOOK_ROUTES
        .iter()
        .chain(std::iter::once(&API_CHAT_ROUTE))
        .chain(MCP_ROUTES.iter())
        .chain(COMPANION_ROUTES.iter())
        .chain(CODEX_ROUTES.iter())
        .chain(std::iter::once(&CLAUDE_PLUGIN_ROUTE))
}

/// Total number of mounted route contracts.
pub const ROUTE_COUNT: usize = 51;

/// Look up a route by verb and full path, failing closed on an unknown path.
#[must_use]
pub fn api_route(method: HttpMethod, path: &str) -> Option<&'static ApiRoute> {
    all_routes().find(|route| route.method == method && route.path == path)
}

/// Whether a route is allowed to reach an outbound endpoint without a pinned
/// TCP connect.
#[must_use]
pub fn needs_pinned_connect(route: &ApiRoute) -> bool {
    route.transport == TransportRequirement::PinnedConnect
}

/// An outbound transport plan: the original URL plus every approved connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedTransport {
    url: String,
    pinned: Vec<PinnedConnect>,
}

impl PinnedTransport {
    /// The URL the caller may request, keeping the original hostname.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The socket destinations the transport may connect to.
    #[must_use]
    pub fn pinned(&self) -> &[PinnedConnect] {
        &self.pinned
    }
}

/// Why a route's outbound target never became a transport plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportRefusal {
    /// The supplied URL was malformed.
    Malformed,
    /// No resolver answer survived the SSRF guard.
    NoApprovedAddress,
    /// The route is not allowed to make an outbound call.
    NotAnOutboundRoute,
}

/// Build the pinned transport for an outbound route.
///
/// The caller supplies the DNS answers; this function never resolves. Every
/// approved answer becomes a [`PinnedConnect`] with the original host retained
/// for `Host` and TLS SNI, and an unapproved answer refuses the whole plan.
///
/// # Errors
///
/// Returns [`TransportRefusal`] for a local route, a malformed URL, or an
/// empty/unsafe resolution.
pub fn plan_pinned_transport(
    route: &ApiRoute,
    target: &str,
    resolver: &impl HostResolver,
    policy: PrivatePolicy,
) -> Result<PinnedTransport, TransportRefusal> {
    if !needs_pinned_connect(route) {
        return Err(TransportRefusal::NotAnOutboundRoute);
    }
    let url = WebhookUrl::parse(target).map_err(|_| TransportRefusal::Malformed)?;
    let ips: Vec<ValidatedIp> = check_outbound_url(target, resolver, policy)
        .map_err(|_| TransportRefusal::NoApprovedAddress)?;
    let pinned: Vec<PinnedConnect> = ips
        .into_iter()
        .map(|ip| PinnedConnect::new(&url, ip))
        .collect();
    if pinned.is_empty() {
        return Err(TransportRefusal::NoApprovedAddress);
    }
    Ok(PinnedTransport {
        url: url.as_str().to_owned(),
        pinned,
    })
}

// ── T2010 — MCP `/authorize` response ───────────────────────────────────────

/// What `GET /api/mcp/oauth/authorize/{server_id}` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizeResponse {
    /// 302 to the provider: only for a genuine loopback authority.
    Redirect302,
    /// An HTML paste-back page for a remote device.
    HtmlPasteBack,
}

/// Decide the authorize response from the request's `Host` header.
///
/// Python's `startswith("localhost")` accepted `localhost.example.com` and
/// redirected a remote user into a callback they could not reach. Only an
/// exact loopback name with an optional port is local here; empty, malformed
/// and spoofed headers fail closed to the paste-back page.
#[must_use]
pub fn authorize_response(host: &str) -> AuthorizeResponse {
    if is_local_authority(host) {
        AuthorizeResponse::Redirect302
    } else {
        AuthorizeResponse::HtmlPasteBack
    }
}

fn is_local_authority(authority: &str) -> bool {
    if authority.is_empty()
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'@' | b'/' | b'?' | b'#'))
    {
        return false;
    }
    if let Some((host, tail)) = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        return host.eq_ignore_ascii_case("::1")
            && (tail.is_empty() || tail.strip_prefix(':').is_some_and(|port| !port.is_empty()));
    }
    if authority.bytes().filter(|byte| *byte == b':').count() > 1 {
        return false;
    }
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

/// The relative form action on the paste-back page (`mcp_routes.py:680`).
pub const OAUTH_EXCHANGE_ACTION: &str = "/api/mcp/oauth/exchange/";

/// Build the paste-back form action, escaping the server id as an attribute.
#[must_use]
pub fn paste_back_action(server_id: &str) -> String {
    let mut out = String::with_capacity(OAUTH_EXCHANGE_ACTION.len() + server_id.len());
    out.push_str(OAUTH_EXCHANGE_ACTION);
    for ch in server_id.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

// ── T2011 — built-in server registration ───────────────────────────────────

/// A built-in server folded into a native Rust tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeBuiltinTool {
    /// Python server id this tool replaces.
    pub server_id: &'static str,
    /// Bare tool name registered in the Rust registry.
    pub tool_name: &'static str,
}

/// The five native tools, not six: `image_gen` has no Rust backend and is not
/// in `FUNCTION_TOOL_SCHEMAS` (T1809), so registering it would advertise a
/// tool that cannot run (N2).
pub const BUILTIN_NATIVE_TOOLS: [NativeBuiltinTool; 5] = [
    NativeBuiltinTool {
        server_id: "bash",
        tool_name: "bash",
    },
    NativeBuiltinTool {
        server_id: "python",
        tool_name: "python",
    },
    NativeBuiltinTool {
        server_id: "filesystem",
        tool_name: "read_file",
    },
    NativeBuiltinTool {
        server_id: "web_search",
        tool_name: "web_search",
    },
    NativeBuiltinTool {
        server_id: "web_fetch",
        tool_name: "web_fetch",
    },
];

/// How a built-in server id is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinRegistration {
    /// Owned in-process by a native `Tool`.
    Native,
    /// Driven out-of-process; no native tool may be advertised.
    External,
}

/// Registration decision for a built-in server id.
///
/// Unknown ids, including `image_gen`, `email`, `memory`, `rag` and
/// `builtin_browser`, are external: a caller cannot turn an unknown id into a
/// native tool.
#[must_use]
pub fn builtin_registration(server_id: &str) -> BuiltinRegistration {
    if BUILTIN_NATIVE_TOOLS
        .iter()
        .any(|tool| tool.server_id == server_id)
    {
        BuiltinRegistration::Native
    } else {
        BuiltinRegistration::External
    }
}

/// The native tool owned by `server_id`, if any.
#[must_use]
pub fn native_tool_for(server_id: &str) -> Option<&'static NativeBuiltinTool> {
    BUILTIN_NATIVE_TOOLS
        .iter()
        .find(|tool| tool.server_id == server_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_event_names_and_lifecycle_order_are_exact() {
        assert_eq!(WebhookEvent::SessionCreated.name(), "session.created");
        assert_eq!(WebhookEvent::ChatMessage.name(), "chat.message");
        assert_eq!(WebhookEvent::ChatCompleted.name(), "chat.completed");
        assert_eq!(WebhookEvent::WebhookTest.name(), "webhook.test");
        let names: Vec<_> = CONVERSATION_EVENT_ORDER
            .iter()
            .map(|event| event.name())
            .collect();
        assert_eq!(names, ["session.created", "chat.message", "chat.completed"]);
        assert_eq!(
            webhook_event("chat.completed"),
            Some(WebhookEvent::ChatCompleted)
        );
        assert_eq!(webhook_event("CHAT.COMPLETED"), None);
    }

    #[test]
    fn payload_fields_match_python_and_text_is_truncated_by_codepoints() {
        assert_eq!(payload_fields(WebhookEvent::SessionCreated).len(), 3);
        assert_eq!(
            payload_fields(WebhookEvent::WebhookTest),
            &[PayloadField::Ping]
        );
        assert!(payload_fields(WebhookEvent::ChatCompleted).contains(&PayloadField::Response));
        let long: String = "é".repeat(PAYLOAD_TEXT_LIMIT + 1);
        let truncated = truncate_payload_text(&long);
        assert_eq!(truncated.chars().count(), PAYLOAD_TEXT_LIMIT);
        assert_eq!(truncated.len(), PAYLOAD_TEXT_LIMIT * 2);
        assert_eq!(truncate_payload_text("short"), "short");
    }

    #[test]
    fn emitter_goes_through_the_tracked_manager_and_compare_mode_is_silent() {
        let mut registry = TaskRegistry::new();
        let id = emit_with_registry(&mut registry, WebhookEvent::SessionCreated, true, false)
            .expect("tracked");
        assert!(registry.contains(id));
        assert!(
            emit_with_registry(&mut registry, WebhookEvent::ChatMessage, false, false).is_none()
        );
        assert!(emit_with_registry(&mut registry, WebhookEvent::ChatMessage, true, true).is_none());
        assert!(
            emit_with_registry(&mut registry, WebhookEvent::ChatCompleted, true, true).is_none()
        );
        assert!(
            emit_with_registry(&mut registry, WebhookEvent::WebhookTest, true, false).is_some()
        );
        assert_eq!(registry.live_count(), 2);
        assert_eq!(
            emit_decision(WebhookEvent::SessionCreated, true, true),
            EmitDecision::TrackDelivery
        );
    }

    #[test]
    fn route_families_have_the_exact_python_counts() {
        assert_eq!(WEBHOOK_ROUTES.len(), 5);
        assert_eq!(MCP_ROUTES.len(), 11);
        assert_eq!(COMPANION_ROUTES.len(), 5);
        assert_eq!(CODEX_ROUTES.len(), 28);
        assert_eq!(all_routes().count(), ROUTE_COUNT);
        assert_eq!(ROUTE_COUNT, 51);
        assert!(all_routes().all(|route| route.is_explicit_route()));
        assert_eq!(
            api_route(HttpMethod::Post, "/api/v1/chat"),
            Some(&API_CHAT_ROUTE)
        );
        assert!(api_route(HttpMethod::Get, "/api/v1/chat").is_none());
    }

    #[test]
    fn webhook_crud_is_admin_only_and_chat_is_token_only() {
        for route in WEBHOOK_ROUTES {
            assert_eq!(route.auth, RouteAuth::Admin, "{}", route.path);
        }
        let test_route =
            api_route(HttpMethod::Post, "/api/webhooks/{webhook_id}/test").expect("test route");
        assert_eq!(test_route.transport, TransportRequirement::PinnedConnect);
        assert_eq!(API_CHAT_ROUTE.auth, RouteAuth::ChatToken);
        assert_eq!(
            API_CHAT_ROUTE.transport,
            TransportRequirement::PinnedConnect
        );
    }

    #[test]
    fn mcp_authorize_only_local_hosts_get_a_302() {
        assert_eq!(
            authorize_response("localhost"),
            AuthorizeResponse::Redirect302
        );
        assert_eq!(
            authorize_response("127.0.0.1:7000"),
            AuthorizeResponse::Redirect302
        );
        assert_eq!(
            authorize_response("[::1]:7000"),
            AuthorizeResponse::Redirect302
        );
        assert_eq!(
            authorize_response("LOCALHOST"),
            AuthorizeResponse::Redirect302
        );
        assert_eq!(
            authorize_response("localhost.example.com"),
            AuthorizeResponse::HtmlPasteBack
        );
        assert_eq!(authorize_response(""), AuthorizeResponse::HtmlPasteBack);
        assert_eq!(
            authorize_response("evil@localhost"),
            AuthorizeResponse::HtmlPasteBack
        );
        assert_eq!(
            paste_back_action("srv\" onerror=\"x"),
            "/api/mcp/oauth/exchange/srv&quot; onerror=&quot;x"
        );
    }

    #[test]
    fn five_native_tools_and_image_gen_external() {
        assert_eq!(BUILTIN_NATIVE_TOOLS.len(), 5);
        let names: Vec<_> = BUILTIN_NATIVE_TOOLS
            .iter()
            .map(|tool| tool.tool_name)
            .collect();
        assert_eq!(
            names,
            ["bash", "python", "read_file", "web_search", "web_fetch"]
        );
        assert_eq!(
            builtin_registration("filesystem"),
            BuiltinRegistration::Native
        );
        assert_eq!(
            native_tool_for("filesystem").map(|tool| tool.tool_name),
            Some("read_file")
        );
        assert_eq!(
            builtin_registration("image_gen"),
            BuiltinRegistration::External
        );
        assert_eq!(
            builtin_registration("not_a_server"),
            BuiltinRegistration::External
        );
        assert!(native_tool_for("image_gen").is_none());
    }

    #[test]
    fn pinned_transport_refuses_unapproved_targets_and_preserves_host() {
        let resolver = |host: &str| -> Vec<String> {
            match host {
                "api.example.test" => vec!["203.0.113.10".to_owned(), "203.0.113.10".to_owned()],
                "private.local" => vec!["10.0.0.7".to_owned()],
                _ => Vec::new(),
            }
        };
        let plan = plan_pinned_transport(
            &API_CHAT_ROUTE,
            "https://api.example.test:8443/v1/chat",
            &resolver,
            PrivatePolicy::Block,
        )
        .expect("pinned plan");
        assert_eq!(plan.pinned().len(), 1, "duplicate DNS answers collapse");
        let pin = &plan.pinned()[0];
        assert_eq!(pin.connect_tcp_target().0.to_string(), "203.0.113.10");
        assert_eq!(pin.connect_tcp_target().1, 8443);
        assert_eq!(pin.sni_hostname(), "api.example.test");
        assert_eq!(pin.host_header(), "api.example.test");
        assert_eq!(plan.url(), "https://api.example.test:8443/v1/chat");
        assert_eq!(
            plan_pinned_transport(
                &API_CHAT_ROUTE,
                "https://private.local/v1",
                &resolver,
                PrivatePolicy::Block,
            ),
            Err(TransportRefusal::NoApprovedAddress)
        );
        assert_eq!(
            plan_pinned_transport(
                &COMPANION_ROUTES[0],
                "https://api.example.test/v1",
                &resolver,
                PrivatePolicy::Block,
            ),
            Err(TransportRefusal::NotAnOutboundRoute)
        );
    }
}
