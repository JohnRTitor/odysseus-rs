//! Pure decisions behind the integration HTTP surfaces.
//!
//! Ported from `routes/webhook/webhook_routes.py` (the synchronous chat
//! endpoint), `routes/codex_routes.py` (Codex and Claude routes),
//! `companion/routes.py` and `companion/pairing.py`, `routes/api_token_routes.py`
//! and `src/url_security.py` / `src/url_safety.py`. Nothing here opens a socket,
//! reads a clock, reads a file or resolves a hostname: callers inject the DNS
//! answers they observed and apply the returned decisions.
//!
//! The crate boundary forbids importing `axum`, so the route-registration
//! decision is represented as data: [`RouteSpec`] records that `POST
//! /api/v1/chat` is an explicit route rather than a server function. The web
//! crate owns the actual router; it cannot silently move this endpoint behind
//! a server function without contradicting [`api_chat_route`].
//!
//! Two URL guards must stay distinct. A token-supplied chat `base_url` follows
//! `url_security.validate_public_http_url` and always refuses private space.
//! A configured integration's `base_url` follows `url_safety.check_outbound_url`
//! and permits local network targets by default (metadata/link-local is always
//! refused), because local-first integrations are the primary use case.

use std::fmt;

use crate::webhook_policy::{
    OutboundRejection, PinnedConnect, UrlError, ValidatedIp, WebhookUrl, WebhookUrlError,
    check_outbound_url, join_integration_url, validate_api_path, validate_webhook_url,
};

// ── Route registration (T2208) ───────────────────────────────────────────────

/// HTTP method of a registered route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// A read request.
    Get,
    /// A create/action request.
    Post,
    /// A partial update request.
    Patch,
    /// A removal request.
    Delete,
}

/// How an HTTP path reaches a handler.
///
/// Server functions are deliberately represented: a caller can inspect the
/// registered surface and prove that no integration endpoint uses that path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    /// An explicit router entry, with a path and a method.
    ExplicitAxumRoute,
    /// A generated server-function endpoint (never used for these routes).
    ServerFunction,
}

/// One entry of the integration route table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteSpec {
    path: &'static str,
    method: HttpMethod,
    kind: RouteKind,
}

impl RouteSpec {
    /// Record an explicit registration decision.
    #[must_use]
    pub const fn new(path: &'static str, method: HttpMethod, kind: RouteKind) -> Self {
        Self { path, method, kind }
    }

    /// The URL path this route is mounted at.
    #[must_use]
    pub const fn path(self) -> &'static str {
        self.path
    }

    /// The accepted method.
    #[must_use]
    pub const fn method(self) -> HttpMethod {
        self.method
    }

    /// Whether this is an explicit router entry or a server function.
    #[must_use]
    pub const fn kind(self) -> RouteKind {
        self.kind
    }

    /// Whether this entry is an explicit router registration.
    #[must_use]
    pub const fn is_explicit_route(self) -> bool {
        matches!(self.kind, RouteKind::ExplicitAxumRoute)
    }
}

/// Path of the token-authenticated synchronous chat endpoint.
pub const API_CHAT_PATH: &str = "/api/v1/chat";

/// The synchronous chat route: an explicit route, never a server function.
pub const API_CHAT_ROUTE: RouteSpec = RouteSpec::new(
    API_CHAT_PATH,
    HttpMethod::Post,
    RouteKind::ExplicitAxumRoute,
);

/// The registration decision for `POST /api/v1/chat`.
#[must_use]
pub const fn api_chat_route() -> RouteSpec {
    API_CHAT_ROUTE
}

/// All integration routes owned by these decisions.
///
/// Every entry is an explicit route. There is no server-function entry for
/// `POST /api/v1/chat`, because a server function would replace the public API
/// route and bypass the API-token middleware that guards it.
pub const ROUTES: &[RouteSpec] = &[
    API_CHAT_ROUTE,
    RouteSpec::new(
        "/api/codex/plugin.zip",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/claude/plugin.zip",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/companion/ping",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/companion/info",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/companion/models",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/companion/pair",
        HttpMethod::Get,
        RouteKind::ExplicitAxumRoute,
    ),
    RouteSpec::new(
        "/api/companion/pair",
        HttpMethod::Post,
        RouteKind::ExplicitAxumRoute,
    ),
];

/// Every registered route is explicit; none comes from a server function.
#[must_use]
pub fn all_routes_are_explicit() -> bool {
    ROUTES.iter().all(|route| route.is_explicit_route())
}

// ── The three chat modes (T2208) ─────────────────────────────────────────────

/// How a synchronous chat call obtains its session and endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatMode {
    /// Case 1: resume an existing, strictly owned session.
    ResumeSession,
    /// Case 2: use the supplied key and either a validated `base_url` or a
    /// resolved provider default.
    DirectCredentials,
    /// Case 3: fall back to the first enabled owned/shared endpoint.
    ConfiguredEndpoint,
}

/// The exact set of chat modes (`sync_chat`'s three cases).
pub const CHAT_MODES: [ChatMode; 3] = [
    ChatMode::ResumeSession,
    ChatMode::DirectCredentials,
    ChatMode::ConfiguredEndpoint,
];

/// Fields of `SyncChatRequest` that select a chat mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatRequestFields<'a> {
    /// Requested session id.
    pub session: Option<&'a str>,
    /// Caller-supplied API key.
    pub api_key: Option<&'a str>,
    /// Caller-supplied endpoint; validated only when an API key is used.
    pub base_url: Option<&'a str>,
    /// Requested model, used for provider auto-detection.
    pub model: Option<&'a str>,
    /// Requested provider name, checked before model prefixes.
    pub provider: Option<&'a str>,
}

impl ChatRequestFields<'_> {
    /// Select the first matching case, in the Python handler's order.
    #[must_use]
    pub fn mode(self) -> ChatMode {
        if present(self.session) {
            ChatMode::ResumeSession
        } else if present(self.api_key) {
            ChatMode::DirectCredentials
        } else {
            ChatMode::ConfiguredEndpoint
        }
    }
}

fn present(value: Option<&str>) -> bool {
    value.is_some_and(|text| !text.trim().is_empty())
}

/// Where a chat call will send its completion request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEndpoint {
    /// An existing session already carries its endpoint.
    ExistingSession,
    /// A token-supplied endpoint that passed the public-URL guard.
    ValidatedDirect(ValidatedChatBaseUrl),
    /// A known provider's fixed public base URL, resolved from name or model.
    ProviderDefault(&'static str),
    /// An administrator-configured endpoint (allowed to be on the local network).
    ConfiguredEndpoint,
}

/// Why a chat plan could not be produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatPlanError {
    /// The caller-supplied `base_url` failed validation.
    BaseUrl(ChatBaseUrlError),
    /// No API key plus neither a `base_url` nor a recognizable provider.
    UnknownProvider,
}

/// The pure mode-and-endpoint decision for one chat request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPlan {
    /// The selected case.
    pub mode: ChatMode,
    /// The endpoint the handler must use.
    pub endpoint: ChatEndpoint,
}

/// Decide the chat mode and endpoint without creating a session or calling out.
///
/// # Errors
///
/// Returns [`ChatPlanError::BaseUrl`] when a caller-supplied endpoint is not a
/// public HTTP(S) URL, and [`ChatPlanError::UnknownProvider`] when direct
/// credentials were supplied but neither `base_url` nor a provider could be
/// determined.
pub fn chat_plan(
    fields: ChatRequestFields<'_>,
    resolver: &impl crate::webhook_policy::HostResolver,
) -> Result<ChatPlan, ChatPlanError> {
    match fields.mode() {
        ChatMode::ResumeSession => Ok(ChatPlan {
            mode: ChatMode::ResumeSession,
            endpoint: ChatEndpoint::ExistingSession,
        }),
        ChatMode::ConfiguredEndpoint => Ok(ChatPlan {
            mode: ChatMode::ConfiguredEndpoint,
            endpoint: ChatEndpoint::ConfiguredEndpoint,
        }),
        ChatMode::DirectCredentials => {
            if present(fields.base_url) {
                let base = validate_chat_base_url(fields.base_url.unwrap_or_default(), resolver)
                    .map_err(ChatPlanError::BaseUrl)?;
                return Ok(ChatPlan {
                    mode: ChatMode::DirectCredentials,
                    endpoint: ChatEndpoint::ValidatedDirect(base),
                });
            }
            let Some(base) = resolve_provider_base_url(fields.model, fields.provider) else {
                return Err(ChatPlanError::UnknownProvider);
            };
            Ok(ChatPlan {
                mode: ChatMode::DirectCredentials,
                endpoint: ChatEndpoint::ProviderDefault(base),
            })
        }
    }
}

// ── Provider resolution (T2208) ──────────────────────────────────────────────

/// A provider with a known public base URL.
///
/// The two `kimi` spellings are separate entries because both are accepted as
/// request values even though they resolve to the same endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// `deepseek`.
    DeepSeek,
    /// `openai`.
    OpenAI,
    /// `mistral`.
    Mistral,
    /// `groq`.
    Groq,
    /// `together`.
    Together,
    /// `openrouter`.
    OpenRouter,
    /// `ollama`.
    Ollama,
    /// `opencode-zen`.
    OpenCodeZen,
    /// `opencode-go`.
    OpenCodeGo,
    /// `fireworks`.
    Fireworks,
    /// `venice`.
    Venice,
    /// `kimi-code`.
    KimiCode,
    /// `kimicode`.
    KimiCodeAlias,
}

/// The exact thirteen provider keys, in the handler's declaration order.
pub const PROVIDERS: [Provider; 13] = [
    Provider::DeepSeek,
    Provider::OpenAI,
    Provider::Mistral,
    Provider::Groq,
    Provider::Together,
    Provider::OpenRouter,
    Provider::Ollama,
    Provider::OpenCodeZen,
    Provider::OpenCodeGo,
    Provider::Fireworks,
    Provider::Venice,
    Provider::KimiCode,
    Provider::KimiCodeAlias,
];

impl Provider {
    /// The lowercase request value for this provider.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::DeepSeek => "deepseek",
            Self::OpenAI => "openai",
            Self::Mistral => "mistral",
            Self::Groq => "groq",
            Self::Together => "together",
            Self::OpenRouter => "openrouter",
            Self::Ollama => "ollama",
            Self::OpenCodeZen => "opencode-zen",
            Self::OpenCodeGo => "opencode-go",
            Self::Fireworks => "fireworks",
            Self::Venice => "venice",
            Self::KimiCode => "kimi-code",
            Self::KimiCodeAlias => "kimicode",
        }
    }

    /// The fixed public base URL for this provider.
    #[must_use]
    pub const fn base_url(self) -> &'static str {
        match self {
            Self::DeepSeek => "https://api.deepseek.com/v1",
            Self::OpenAI => "https://api.openai.com/v1",
            Self::Mistral => "https://api.mistral.ai/v1",
            Self::Groq => "https://api.groq.com/openai/v1",
            Self::Together => "https://api.together.xyz/v1",
            Self::OpenRouter => "https://openrouter.ai/api/v1",
            Self::Ollama => "https://ollama.com/api",
            Self::OpenCodeZen => "https://opencode.ai/zen/v1",
            Self::OpenCodeGo => "https://opencode.ai/zen/go/v1",
            Self::Fireworks => "https://api.fireworks.ai/inference/v1",
            Self::Venice => "https://api.venice.ai/api/v1",
            Self::KimiCode | Self::KimiCodeAlias => "https://api.kimi.com/coding/v1",
        }
    }

    /// Look up a provider by its case-insensitive request key.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        let lower = key.trim().to_ascii_lowercase();
        PROVIDERS.iter().copied().find(|p| p.key() == lower)
    }
}

/// Model-prefix to provider mapping, in the handler's insertion order.
///
/// `kimi-for-coding` precedes `kimi` so the more specific prefix wins.
pub const MODEL_PROVIDER_PREFIXES: [(&str, Provider); 10] = [
    ("deepseek", Provider::DeepSeek),
    ("gpt-", Provider::OpenAI),
    ("o1", Provider::OpenAI),
    ("o3", Provider::OpenAI),
    ("o4", Provider::OpenAI),
    ("mistral", Provider::Mistral),
    ("llama", Provider::Groq),
    ("mixtral", Provider::Groq),
    ("kimi-for-coding", Provider::KimiCode),
    ("kimi", Provider::KimiCode),
];

/// Infer a provider from the start of a model id.
#[must_use]
pub fn provider_for_model(model: &str) -> Option<Provider> {
    let lower = model.trim().to_ascii_lowercase();
    MODEL_PROVIDER_PREFIXES
        .iter()
        .find_map(|(prefix, provider)| lower.starts_with(prefix).then_some(*provider))
}

/// Resolve a known base URL from a provider key, then from a model prefix.
#[must_use]
pub fn resolve_provider_base_url(
    model: Option<&str>,
    provider: Option<&str>,
) -> Option<&'static str> {
    if let Some(name) = provider
        && let Some(found) = Provider::from_key(name)
    {
        return Some(found.base_url());
    }
    model.and_then(provider_for_model).map(Provider::base_url)
}

// ── Token-supplied chat base URL (T2208) ─────────────────────────────────────

/// Maximum length of a caller-supplied `base_url` (`MAX_URL_LEN`).
pub const MAX_CHAT_BASE_URL_CHARS: usize = 2048;

/// A chat base URL that passed the public-HTTP guard, with its approved IPs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedChatBaseUrl {
    raw: String,
    ips: Vec<ValidatedIp>,
}

impl ValidatedChatBaseUrl {
    /// The trimmed URL the handler must use.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The addresses approved by the single resolution.
    #[must_use]
    pub fn validated_ips(&self) -> &[ValidatedIp] {
        &self.ips
    }
}

/// Why a caller-supplied chat `base_url` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatBaseUrlError {
    /// More than [`MAX_CHAT_BASE_URL_CHARS`] characters.
    TooLong,
    /// The URL was malformed or used a non-HTTP(S) scheme.
    Invalid(WebhookUrlError),
}

impl fmt::Display for ChatBaseUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => f.write_str("URL is too long"),
            Self::Invalid(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ChatBaseUrlError {}

/// Validate a token-supplied chat endpoint as a public HTTP(S) URL.
///
/// Private, loopback, link-local, internal-hostname and non-HTTP(S) targets are
/// refused before any session is created. DNS answers are injected; a failed
/// resolution fails closed.
///
/// # Errors
///
/// Returns [`ChatBaseUrlError`] when the URL is overlong or fails the
/// public-endpoint guard.
pub fn validate_chat_base_url(
    url: &str,
    resolver: &impl crate::webhook_policy::HostResolver,
) -> Result<ValidatedChatBaseUrl, ChatBaseUrlError> {
    let cleaned = url.trim();
    if cleaned.chars().count() > MAX_CHAT_BASE_URL_CHARS {
        return Err(ChatBaseUrlError::TooLong);
    }
    let target = validate_webhook_url(cleaned, resolver).map_err(ChatBaseUrlError::Invalid)?;
    Ok(ValidatedChatBaseUrl {
        raw: target.url().as_str().to_owned(),
        ips: target.validated_ips().to_vec(),
    })
}

// ── Direct service dispatch (T2209, T2210) ───────────────────────────────────

/// A service that an integration route calls directly.
///
/// There is deliberately no variant for looking up a handler by path: the
/// route table resolves to a service, never to a string to re-invoke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceTarget {
    /// The capability inventory.
    Capabilities,
    /// A bundled plugin or skill archive.
    PluginBundle(PluginKind),
    /// Notes and todos.
    Notes,
    /// Email.
    Email,
    /// Documents.
    Documents,
    /// Memory.
    Memory,
    /// Calendar.
    Calendar,
    /// Cookbook tasks and model serving.
    Cookbook,
}

/// Authentication required before a service call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteAuth {
    /// Any authenticated cookie or bearer credential.
    Authenticated,
    /// A scoped API token or a cookie session with the matching user.
    ScopedTokenOrSession,
    /// An administrator cookie session only.
    AdminSession,
}

/// One Codex route's dispatch decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DispatchPlan {
    /// The route being dispatched.
    pub route: DispatchRoute,
    /// The service called directly.
    pub service: ServiceTarget,
    /// The scope predicate applied to API-token callers.
    pub scope_rule: ScopeRule,
    /// Authentication required for the call.
    pub auth: RouteAuth,
}

/// A Codex or Claude integration route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRoute {
    /// `GET /api/codex/capabilities`.
    Capabilities,
    /// `GET /api/codex/plugin.zip`.
    CodexPluginZip,
    /// `GET /api/codex/todos`.
    TodoList,
    /// `POST /api/codex/todos`.
    TodoWrite,
    /// `GET /api/codex/emails`.
    EmailList,
    /// `GET /api/codex/emails/{uid}`.
    EmailRead,
    /// `POST /api/codex/emails/draft-document`.
    EmailDraftDocument,
    /// `POST /api/codex/emails/draft`.
    EmailDraft,
    /// `POST /api/codex/emails/send`.
    EmailSend,
    /// `GET /api/codex/memory`.
    MemoryList,
    /// `POST /api/codex/memory`.
    MemoryAdd,
    /// `DELETE /api/codex/memory/{id}`.
    MemoryDelete,
    /// `GET /api/codex/calendar/events`.
    CalendarList,
    /// `POST /api/codex/calendar/events`.
    CalendarCreate,
    /// `DELETE /api/codex/calendar/events/{uid}`.
    CalendarDelete,
    /// `GET /api/codex/documents`.
    DocumentsList,
    /// `GET /api/codex/documents/{id}`.
    DocumentRead,
    /// `POST /api/codex/documents`.
    DocumentCreate,
    /// `DELETE /api/codex/documents/{id}`.
    DocumentDelete,
    /// `GET /api/codex/cookbook/tasks`.
    CookbookTasks,
    /// `GET /api/codex/cookbook/servers`.
    CookbookServers,
    /// `GET /api/codex/cookbook/output/{session}`.
    CookbookOutput,
    /// `POST /api/codex/cookbook/serve`.
    CookbookServe,
    /// `POST /api/codex/cookbook/stop/{session}`.
    CookbookStop,
    /// `GET /api/codex/cookbook/cached`.
    CookbookCached,
    /// `GET /api/codex/cookbook/presets`.
    CookbookPresets,
    /// `POST /api/codex/cookbook/preset/{name}`.
    CookbookPreset,
    /// `POST /api/codex/cookbook/adopt`.
    CookbookAdopt,
    /// `GET /api/claude/plugin.zip`.
    ClaudePluginZip,
}

/// All Codex routes (the Claude plugin route is listed separately).
pub const CODEX_ROUTES: [DispatchRoute; 28] = [
    DispatchRoute::Capabilities,
    DispatchRoute::CodexPluginZip,
    DispatchRoute::TodoList,
    DispatchRoute::TodoWrite,
    DispatchRoute::EmailList,
    DispatchRoute::EmailRead,
    DispatchRoute::EmailDraftDocument,
    DispatchRoute::EmailDraft,
    DispatchRoute::EmailSend,
    DispatchRoute::MemoryList,
    DispatchRoute::MemoryAdd,
    DispatchRoute::MemoryDelete,
    DispatchRoute::CalendarList,
    DispatchRoute::CalendarCreate,
    DispatchRoute::CalendarDelete,
    DispatchRoute::DocumentsList,
    DispatchRoute::DocumentRead,
    DispatchRoute::DocumentCreate,
    DispatchRoute::DocumentDelete,
    DispatchRoute::CookbookTasks,
    DispatchRoute::CookbookServers,
    DispatchRoute::CookbookOutput,
    DispatchRoute::CookbookServe,
    DispatchRoute::CookbookStop,
    DispatchRoute::CookbookCached,
    DispatchRoute::CookbookPresets,
    DispatchRoute::CookbookPreset,
    DispatchRoute::CookbookAdopt,
];

/// A token scope understood by the Codex and token-management surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// General chat.
    Chat,
    /// Todo read access.
    TodosRead,
    /// Todo write access.
    TodosWrite,
    /// Document read access.
    DocumentsRead,
    /// Document write access.
    DocumentsWrite,
    /// Email read access.
    EmailRead,
    /// Email draft access.
    EmailDraft,
    /// Email send access.
    EmailSend,
    /// Calendar read access.
    CalendarRead,
    /// Calendar write access.
    CalendarWrite,
    /// Memory read access.
    MemoryRead,
    /// Memory write access.
    MemoryWrite,
    /// Cookbook read access.
    CookbookRead,
    /// Cookbook launch access.
    CookbookLaunch,
}

impl TokenScope {
    /// The wire spelling of this scope.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::TodosRead => "todos:read",
            Self::TodosWrite => "todos:write",
            Self::DocumentsRead => "documents:read",
            Self::DocumentsWrite => "documents:write",
            Self::EmailRead => "email:read",
            Self::EmailDraft => "email:draft",
            Self::EmailSend => "email:send",
            Self::CalendarRead => "calendar:read",
            Self::CalendarWrite => "calendar:write",
            Self::MemoryRead => "memory:read",
            Self::MemoryWrite => "memory:write",
            Self::CookbookRead => "cookbook:read",
            Self::CookbookLaunch => "cookbook:launch",
        }
    }

    /// Look up a scope by its wire spelling.
    #[must_use]
    pub fn from_wire(value: &str) -> Option<Self> {
        ALL_TOKEN_SCOPES
            .iter()
            .copied()
            .find(|scope| scope.as_str() == value)
    }
}

/// The exact fourteen allowed scopes.
pub const ALL_TOKEN_SCOPES: [TokenScope; 14] = [
    TokenScope::Chat,
    TokenScope::TodosRead,
    TokenScope::TodosWrite,
    TokenScope::DocumentsRead,
    TokenScope::DocumentsWrite,
    TokenScope::EmailRead,
    TokenScope::EmailDraft,
    TokenScope::EmailSend,
    TokenScope::CalendarRead,
    TokenScope::CalendarWrite,
    TokenScope::MemoryRead,
    TokenScope::MemoryWrite,
    TokenScope::CookbookRead,
    TokenScope::CookbookLaunch,
];

/// How a route's required scopes are combined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeRule {
    /// No scope is needed beyond authentication.
    None,
    /// Any one of the listed scopes grants access.
    Any(&'static [TokenScope]),
    /// Every listed scope is required.
    All(&'static [TokenScope]),
}

impl ScopeRule {
    /// Evaluate the rule against a token's granted scopes.
    #[must_use]
    pub fn is_satisfied_by(self, granted: &[TokenScope]) -> bool {
        match self {
            Self::None => true,
            Self::Any(required) => required.iter().any(|scope| granted.contains(scope)),
            Self::All(required) => required.iter().all(|scope| granted.contains(scope)),
        }
    }
}

/// Todo read scopes (`TODO_READ_SCOPES`).
pub const TODO_READ_SCOPES: &[TokenScope] = &[TokenScope::TodosRead, TokenScope::TodosWrite];
/// Todo write scopes (`TODO_WRITE_SCOPES`).
pub const TODO_WRITE_SCOPES: &[TokenScope] = &[TokenScope::TodosWrite];
/// Email read scopes (`EMAIL_READ_SCOPES`).
pub const EMAIL_READ_SCOPES: &[TokenScope] = &[
    TokenScope::EmailRead,
    TokenScope::EmailDraft,
    TokenScope::EmailSend,
];
/// Email draft scopes (`EMAIL_DRAFT_SCOPES`).
pub const EMAIL_DRAFT_SCOPES: &[TokenScope] = &[TokenScope::EmailDraft, TokenScope::EmailSend];
/// Email send scopes (`EMAIL_SEND_SCOPES`).
pub const EMAIL_SEND_SCOPES: &[TokenScope] = &[TokenScope::EmailSend];
/// Memory read scopes (`MEMORY_READ_SCOPES`).
pub const MEMORY_READ_SCOPES: &[TokenScope] = &[TokenScope::MemoryRead, TokenScope::MemoryWrite];
/// Memory write scopes (`MEMORY_WRITE_SCOPES`).
pub const MEMORY_WRITE_SCOPES: &[TokenScope] = &[TokenScope::MemoryWrite];
/// Calendar read scopes (`CALENDAR_READ_SCOPES`).
pub const CALENDAR_READ_SCOPES: &[TokenScope] =
    &[TokenScope::CalendarRead, TokenScope::CalendarWrite];
/// Calendar write scopes (`CALENDAR_WRITE_SCOPES`).
pub const CALENDAR_WRITE_SCOPES: &[TokenScope] = &[TokenScope::CalendarWrite];
/// Document read scopes (`DOCS_READ_SCOPES`).
pub const DOCUMENTS_READ_SCOPES: &[TokenScope] =
    &[TokenScope::DocumentsRead, TokenScope::DocumentsWrite];
/// Document write scopes (`DOCS_WRITE_SCOPES`).
pub const DOCUMENTS_WRITE_SCOPES: &[TokenScope] = &[TokenScope::DocumentsWrite];
/// Cookbook read scopes (`COOKBOOK_READ_SCOPES`).
pub const COOKBOOK_READ_SCOPES: &[TokenScope] =
    &[TokenScope::CookbookRead, TokenScope::CookbookLaunch];
/// Cookbook launch scopes (`COOKBOOK_LAUNCH_SCOPES`).
pub const COOKBOOK_LAUNCH_SCOPES: &[TokenScope] = &[TokenScope::CookbookLaunch];

const DRAFT_DOCUMENT_SCOPES: &[TokenScope] = &[TokenScope::EmailDraft, TokenScope::DocumentsWrite];

impl DispatchRoute {
    /// The service this route calls, without an intermediate path lookup.
    #[must_use]
    pub const fn service(self) -> ServiceTarget {
        match self {
            Self::Capabilities => ServiceTarget::Capabilities,
            Self::CodexPluginZip => ServiceTarget::PluginBundle(PluginKind::Codex),
            Self::ClaudePluginZip => ServiceTarget::PluginBundle(PluginKind::ClaudeSkill),
            Self::TodoList | Self::TodoWrite => ServiceTarget::Notes,
            Self::EmailList
            | Self::EmailRead
            | Self::EmailDraftDocument
            | Self::EmailDraft
            | Self::EmailSend => ServiceTarget::Email,
            Self::DocumentsList
            | Self::DocumentRead
            | Self::DocumentCreate
            | Self::DocumentDelete => ServiceTarget::Documents,
            Self::MemoryList | Self::MemoryAdd | Self::MemoryDelete => ServiceTarget::Memory,
            Self::CalendarList | Self::CalendarCreate | Self::CalendarDelete => {
                ServiceTarget::Calendar
            }
            Self::CookbookTasks
            | Self::CookbookServers
            | Self::CookbookOutput
            | Self::CookbookServe
            | Self::CookbookStop
            | Self::CookbookCached
            | Self::CookbookPresets
            | Self::CookbookPreset
            | Self::CookbookAdopt => ServiceTarget::Cookbook,
        }
    }

    /// The scope predicate for this route.
    #[must_use]
    pub const fn scope_rule(self) -> ScopeRule {
        match self {
            Self::Capabilities | Self::CodexPluginZip | Self::ClaudePluginZip => ScopeRule::None,
            Self::TodoList => ScopeRule::Any(TODO_READ_SCOPES),
            Self::TodoWrite => ScopeRule::Any(TODO_WRITE_SCOPES),
            Self::EmailList | Self::EmailRead => ScopeRule::Any(EMAIL_READ_SCOPES),
            Self::EmailDraftDocument => ScopeRule::All(DRAFT_DOCUMENT_SCOPES),
            Self::EmailDraft => ScopeRule::Any(EMAIL_DRAFT_SCOPES),
            Self::EmailSend => ScopeRule::Any(EMAIL_SEND_SCOPES),
            Self::MemoryList => ScopeRule::Any(MEMORY_READ_SCOPES),
            Self::MemoryAdd | Self::MemoryDelete => ScopeRule::Any(MEMORY_WRITE_SCOPES),
            Self::CalendarList => ScopeRule::Any(CALENDAR_READ_SCOPES),
            Self::CalendarCreate | Self::CalendarDelete => ScopeRule::Any(CALENDAR_WRITE_SCOPES),
            Self::DocumentsList | Self::DocumentRead => ScopeRule::Any(DOCUMENTS_READ_SCOPES),
            Self::DocumentCreate | Self::DocumentDelete => ScopeRule::Any(DOCUMENTS_WRITE_SCOPES),
            Self::CookbookTasks
            | Self::CookbookServers
            | Self::CookbookOutput
            | Self::CookbookCached => ScopeRule::Any(COOKBOOK_READ_SCOPES),
            Self::CookbookServe
            | Self::CookbookStop
            | Self::CookbookPresets
            | Self::CookbookPreset
            | Self::CookbookAdopt => ScopeRule::Any(COOKBOOK_LAUNCH_SCOPES),
        }
    }

    /// The credential required before the service is called.
    #[must_use]
    pub const fn auth(self) -> RouteAuth {
        match self {
            Self::Capabilities | Self::CodexPluginZip | Self::ClaudePluginZip => {
                RouteAuth::Authenticated
            }
            _ if self.is_cookbook() => RouteAuth::AdminSession,
            _ => RouteAuth::ScopedTokenOrSession,
        }
    }

    /// Whether cookie callers need administrator privileges.
    #[must_use]
    pub const fn is_cookbook(self) -> bool {
        matches!(
            self,
            Self::CookbookTasks
                | Self::CookbookServers
                | Self::CookbookOutput
                | Self::CookbookServe
                | Self::CookbookStop
                | Self::CookbookCached
                | Self::CookbookPresets
                | Self::CookbookPreset
                | Self::CookbookAdopt
        )
    }
}

/// Build the direct-call decision for a route.
#[must_use]
pub const fn codex_dispatch(route: DispatchRoute) -> DispatchPlan {
    DispatchPlan {
        route,
        service: route.service(),
        scope_rule: route.scope_rule(),
        auth: route.auth(),
    }
}

/// The Claude router's only route: it serves skills, and all runtime data
/// access goes through the canonical Codex service routes.
pub const CLAUDE_ROUTES: [DispatchRoute; 1] = [DispatchRoute::ClaudePluginZip];

/// Build the Claude plugin route's direct-call decision.
#[must_use]
pub const fn claude_dispatch(route: DispatchRoute) -> DispatchPlan {
    codex_dispatch(route)
}

// ── Plugin bundles (T2211) ───────────────────────────────────────────────────

/// Which plugin archive is being built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginKind {
    /// The Codex plugin bundle, rooted at `odysseus/`.
    Codex,
    /// The Claude skill bundle, containing only the `skills/` subtree.
    ClaudeSkill,
}

/// Capabilities a valid plugin manifest must advertise.
pub const REQUIRED_PLUGIN_CAPABILITIES: [&str; 3] = ["todos", "email", "scoped-api"];

/// The typed fields of a plugin manifest.
///
/// This mirrors `integrations/codex/.codex-plugin/plugin.json`; validation is
/// pure so a malformed or unsafe manifest can never be packaged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginManifest<'a> {
    /// The manifest name.
    pub name: &'a str,
    /// A dotted numeric version.
    pub version: &'a str,
    /// A non-empty description.
    pub description: &'a str,
    /// The author's display name.
    pub author_name: &'a str,
    /// The relative path to the bundled skills.
    pub skills_path: &'a str,
    /// Interface display name.
    pub display_name: &'a str,
    /// Interface short description.
    pub short_description: &'a str,
    /// Interface long description.
    pub long_description: &'a str,
    /// Interface developer name.
    pub developer_name: &'a str,
    /// Interface category.
    pub category: &'a str,
    /// Advertised capabilities.
    pub capabilities: &'a [&'a str],
    /// The default prompt given to the agent.
    pub default_prompt: &'a str,
}

/// Why a plugin manifest was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestError {
    /// The name is not `odysseus`.
    Name,
    /// The version is not a dotted numeric triple.
    Version,
    /// A required descriptive string is empty.
    EmptyField,
    /// The skills path is not the canonical relative directory.
    SkillsPath,
    /// The interface category is unexpected.
    Category,
    /// A required capability is missing.
    MissingCapability,
    /// The prompt does not require scoped access.
    Prompt,
}

impl PluginManifest<'_> {
    /// Validate a manifest before any archive is produced.
    ///
    /// # Errors
    ///
    /// Returns the first violated [`ManifestError`].
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.name != "odysseus" {
            return Err(ManifestError::Name);
        }
        if !is_dotted_version(self.version) {
            return Err(ManifestError::Version);
        }
        if self.description.trim().is_empty()
            || self.author_name.trim().is_empty()
            || self.display_name.trim().is_empty()
            || self.short_description.trim().is_empty()
            || self.long_description.trim().is_empty()
            || self.developer_name.trim().is_empty()
        {
            return Err(ManifestError::EmptyField);
        }
        if self.skills_path != "./skills/" {
            return Err(ManifestError::SkillsPath);
        }
        if self.category != "Productivity" {
            return Err(ManifestError::Category);
        }
        if !REQUIRED_PLUGIN_CAPABILITIES
            .iter()
            .all(|required| self.capabilities.iter().any(|cap| cap == required))
        {
            return Err(ManifestError::MissingCapability);
        }
        let prompt = self.default_prompt.to_ascii_lowercase();
        if !prompt.contains("scoped") {
            return Err(ManifestError::Prompt);
        }
        // The long description is where the manifest pins the canonical
        // scope-gated route family; a bundle that omits it cannot teach an
        // agent to stay off direct/private endpoints.
        if !self.long_description.contains("/api/codex/") {
            return Err(ManifestError::Prompt);
        }
        Ok(())
    }
}

fn is_dotted_version(version: &str) -> bool {
    let parts: Vec<&str> = version.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// What to do with one candidate archive entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipEntryDecision {
    /// Include the file at the computed archive path.
    Include {
        /// The path written into the archive.
        archive_path: String,
    },
    /// Skip the file.
    Exclude,
}

/// Decide whether a candidate file belongs in a plugin archive.
///
/// Directories, caches, byte-compiled files and path escapes are excluded. The
/// Claude archive contains only the skills subtree; the Codex archive prefixes
/// each accepted path with `odysseus/`.
#[must_use]
pub fn zip_entry_decision(kind: PluginKind, relative_path: &str) -> ZipEntryDecision {
    if relative_path.is_empty()
        || relative_path.starts_with('/')
        || relative_path.contains('\\')
        || std::path::Path::new(relative_path)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("pyc"))
    {
        return ZipEntryDecision::Exclude;
    }
    let components: Vec<&str> = relative_path.split('/').collect();
    if components
        .iter()
        .any(|part| part.is_empty() || matches!(*part, "." | ".." | "__pycache__"))
    {
        return ZipEntryDecision::Exclude;
    }
    match kind {
        PluginKind::Codex => ZipEntryDecision::Include {
            archive_path: format!("odysseus/{relative_path}"),
        },
        PluginKind::ClaudeSkill => {
            if relative_path.starts_with("skills/") {
                ZipEntryDecision::Include {
                    archive_path: relative_path.to_owned(),
                }
            } else {
                ZipEntryDecision::Exclude
            }
        }
    }
}

/// The download filename of a plugin archive.
#[must_use]
pub const fn plugin_archive_filename(kind: PluginKind) -> &'static str {
    match kind {
        PluginKind::Codex => "odysseus-codex-plugin.zip",
        PluginKind::ClaudeSkill => "odysseus-claude-skill.zip",
    }
}

// ── Companion bridge (T2212) ─────────────────────────────────────────────────

/// The companion HTTP surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionRoute {
    /// `GET /api/companion/ping`.
    Ping,
    /// `GET /api/companion/info`.
    Info,
    /// `GET /api/companion/models`.
    Models,
    /// `GET /api/companion/pair` — renders a form and never mints.
    PairGet,
    /// `POST /api/companion/pair` — the only minting endpoint.
    PairPost,
}

/// All companion routes.
pub const COMPANION_ROUTES: [CompanionRoute; 5] = [
    CompanionRoute::Ping,
    CompanionRoute::Info,
    CompanionRoute::Models,
    CompanionRoute::PairGet,
    CompanionRoute::PairPost,
];

/// Credentials accepted by the companion routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionCredential<'a> {
    /// A cookie session, with or without administrator privileges.
    Session {
        /// Whether the session belongs to an administrator.
        is_admin: bool,
    },
    /// A bearer token with its granted scopes.
    Bearer {
        /// Scope strings stamped on the token.
        scopes: &'a [&'a str],
    },
}

/// What a request to a companion route is allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionAccess {
    /// Read-only, no minting.
    ReadOnly,
    /// Read-only model inventory.
    Models,
    /// Render the pairing form; no credential is created.
    PairForm,
    /// Mint a pairing credential and return it once.
    MintPairingToken,
}

impl CompanionRoute {
    /// The access a permitted request gets.
    #[must_use]
    pub const fn access(self) -> CompanionAccess {
        match self {
            Self::Ping | Self::Info => CompanionAccess::ReadOnly,
            Self::Models => CompanionAccess::Models,
            Self::PairGet => CompanionAccess::PairForm,
            Self::PairPost => CompanionAccess::MintPairingToken,
        }
    }

    /// Whether this route can ever mint a credential.
    #[must_use]
    pub const fn mints(self) -> bool {
        matches!(self.access(), CompanionAccess::MintPairingToken)
    }

    /// Check the credential gate for this route.
    #[must_use]
    pub fn permits(self, credential: CompanionCredential<'_>) -> bool {
        match self {
            Self::Ping | Self::Info => true,
            Self::Models => match credential {
                CompanionCredential::Session { .. } => true,
                CompanionCredential::Bearer { scopes } => scopes.iter().any(|scope| {
                    scope.trim() == COMPANION_SCOPE || scope.trim() == TokenScope::Chat.as_str()
                }),
            },
            Self::PairGet | Self::PairPost => match credential {
                CompanionCredential::Session { is_admin } => is_admin,
                CompanionCredential::Bearer { .. } => false,
            },
        }
    }
}

/// The scope a pairing token receives.
pub const COMPANION_SCOPE: &str = "chat";

/// Version of the pairing payload understood by the companion client.
pub const PAIRING_VERSION: u8 = 1;

/// The access decision for a request to `/api/companion/pair`.
#[must_use]
pub const fn pair_request(method: HttpMethod) -> CompanionAccess {
    match method {
        HttpMethod::Post => CompanionAccess::MintPairingToken,
        HttpMethod::Get | HttpMethod::Patch | HttpMethod::Delete => CompanionAccess::PairForm,
    }
}

/// The read-scope predicate for companion model endpoints.
///
/// A caller may see their own rows and legacy unowned rows, never another
/// owner's rows.
#[must_use]
pub fn owner_can_see(row_owner: Option<&str>, owner: Option<&str>) -> bool {
    match row_owner {
        None => true,
        Some(row) => owner.is_some_and(|value| value == row),
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                let _ = fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Render the exact compact JSON payload a paired device scans.
#[must_use]
pub fn pairing_payload_json(host: &str, port: u16, token: &str) -> String {
    format!(
        "{{\"v\":{},\"host\":{},\"port\":{},\"token\":{}}}",
        PAIRING_VERSION,
        json_string(host),
        port,
        json_string(token)
    )
}

/// Prefix that distinguishes a generated QR image from any other URI.
pub const QR_DATA_URI_PREFIX: &str = "data:image/png;base64,";

/// A validated QR image data URI, safe to put in an image source attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrDataUri(String);

impl QrDataUri {
    /// Validate an encoder's output before it reaches the pairing page.
    ///
    /// # Errors
    ///
    /// Returns [`QrError`] when the value is not a non-empty PNG data URI with
    /// valid base64 characters.
    pub fn from_png_data_uri(value: &str) -> Result<Self, QrError> {
        let Some(encoded) = value.strip_prefix(QR_DATA_URI_PREFIX) else {
            return Err(QrError::MissingPrefix);
        };
        if encoded.is_empty() {
            return Err(QrError::EmptyPayload);
        }
        let body = encoded.trim_end_matches('=');
        if body.is_empty()
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'))
        {
            return Err(QrError::InvalidBase64);
        }
        Ok(Self(value.to_owned()))
    }

    /// The full data URI.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Why a QR encoder's output could not be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrError {
    /// The value did not start with the PNG data URI prefix.
    MissingPrefix,
    /// There were no encoded bytes.
    EmptyPayload,
    /// The encoded part contained characters base64 cannot produce.
    InvalidBase64,
}

/// Where the pairing page gets its QR image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrSource<'a> {
    /// A validated PNG data URI.
    DataUri(&'a str),
    /// Rendering failed; the page offers manual entry instead.
    Unavailable,
}

/// Decide what the pairing page may put in the image source.
#[must_use]
pub fn qr_source(encoded: Option<&str>) -> QrSource<'_> {
    let Some(value) = encoded else {
        return QrSource::Unavailable;
    };
    if QrDataUri::from_png_data_uri(value).is_err() {
        return QrSource::Unavailable;
    }
    QrSource::DataUri(value)
}

// ── Token management UI scope decision (T2213) ───────────────────────────────

/// The default scope assigned to a new token.
pub const DEFAULT_TOKEN_SCOPE: &str = "chat";

/// A named scope preset offered by the token management UI.
pub const TOKEN_PROFILES: [(&str, &[TokenScope]); 4] = [
    ("chat", &[TokenScope::Chat]),
    (
        "codex_todos",
        &[TokenScope::TodosRead, TokenScope::TodosWrite],
    ),
    (
        "codex_documents",
        &[TokenScope::DocumentsRead, TokenScope::DocumentsWrite],
    ),
    (
        "codex_email_drafts",
        &[
            TokenScope::EmailRead,
            TokenScope::EmailDraft,
            TokenScope::DocumentsRead,
            TokenScope::DocumentsWrite,
        ],
    ),
];

/// Where scope values come from in the token creation form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeInput<'a> {
    /// No value: use [`DEFAULT_TOKEN_SCOPE`].
    Default,
    /// A list of scope strings, as sent by the UI.
    List(&'a [&'a str]),
    /// A comma- and/or space-separated string.
    Delimited(&'a str),
}

/// Why scope normalization failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeError {
    /// The profile name is not in [`TOKEN_PROFILES`].
    UnknownProfile,
    /// One of the requested scopes is not in [`ALL_TOKEN_SCOPES`].
    UnknownScope,
}

/// Look up a named token profile.
#[must_use]
pub fn token_profile(name: &str) -> Option<&'static [TokenScope]> {
    TOKEN_PROFILES
        .iter()
        .find(|(key, _)| *key == name.trim())
        .map(|(_, scopes)| *scopes)
}

/// Normalize token scopes exactly as `_normalize_scopes` does.
///
/// Values are trimmed and deduplicated in first-seen order, each write scope
/// gains its read companion immediately before it, and an empty result falls
/// back to `chat`.
///
/// # Errors
///
/// Returns [`ScopeError::UnknownProfile`] or [`ScopeError::UnknownScope`];
/// unknown scopes never silently widen or narrow a token.
pub fn normalize_token_scopes(input: ScopeInput<'_>) -> Result<Vec<TokenScope>, ScopeError> {
    // Own the trimmed values: the delimited form allocates a normalized copy,
    // and a `Vec<&str>` would borrow from that temporary.
    let requested: Vec<String> = match input {
        ScopeInput::Default => vec![DEFAULT_TOKEN_SCOPE.to_owned()],
        ScopeInput::List(values) => values.iter().map(|value| value.trim().to_owned()).collect(),
        ScopeInput::Delimited(raw) => raw
            .replace(' ', ",")
            .split(',')
            .map(str::trim)
            .map(str::to_owned)
            .collect(),
    };
    let mut normalized: Vec<TokenScope> = Vec::with_capacity(requested.len());
    for value in &requested {
        if value.is_empty() {
            continue;
        }
        let Some(scope) = TokenScope::from_wire(value) else {
            return Err(ScopeError::UnknownScope);
        };
        if !normalized.contains(&scope) {
            normalized.push(scope);
        }
    }
    for (write, read) in [
        (TokenScope::TodosWrite, TokenScope::TodosRead),
        (TokenScope::DocumentsWrite, TokenScope::DocumentsRead),
        (TokenScope::CalendarWrite, TokenScope::CalendarRead),
        (TokenScope::MemoryWrite, TokenScope::MemoryRead),
        (TokenScope::EmailDraft, TokenScope::EmailRead),
        (TokenScope::CookbookLaunch, TokenScope::CookbookRead),
    ] {
        if normalized.contains(&write) && !normalized.contains(&read) {
            let index = normalized
                .iter()
                .position(|scope| *scope == write)
                .unwrap_or(normalized.len());
            normalized.insert(index, read);
        }
    }
    if normalized.is_empty() {
        normalized.push(TokenScope::Chat);
    }
    Ok(normalized)
}

/// Resolve a profile name to normalized scopes.
///
/// # Errors
///
/// Returns [`ScopeError`] for an unknown profile or an invalid scope inside it.
pub fn scopes_for_profile(name: &str) -> Result<Vec<TokenScope>, ScopeError> {
    let scopes = token_profile(name).ok_or(ScopeError::UnknownProfile)?;
    normalize_token_scopes(ScopeInput::List(
        &scopes
            .iter()
            .map(|scope| scope.as_str())
            .collect::<Vec<_>>(),
    ))
}

// ── Integration API call guard (T2215) ───────────────────────────────────────

/// Private-address policy for a configured integration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiCallPolicy {
    /// Local network integrations work; metadata/link-local is still refused.
    LocalFirst,
    /// The deployment opted into a full private/loopback block.
    BlockPrivate,
}

/// Why an integration API call never reached the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiCallRejection {
    /// The path was absolute, contained a scheme or a fragment.
    UnsafePath,
    /// The joined URL was malformed.
    Malformed(UrlError),
    /// Validation or resolution refused the target.
    UnsafeTarget(OutboundRejection),
}

/// An integration call that may proceed, pinned to validated addresses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiCallPlan {
    url: String,
    pinned: Vec<PinnedConnect>,
}

impl ApiCallPlan {
    /// The joined URL the caller may request.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The socket destinations the caller must connect to.
    #[must_use]
    pub fn pinned(&self) -> &[PinnedConnect] {
        &self.pinned
    }
}

/// Plan an `api_call` integration request without making it.
///
/// The guard runs on the **joined** URL, so a path cannot smuggle a different
/// host into the request. Every DNS answer must pass; the returned connects
/// carry exactly those validated IPs while the URL, `Host` and SNI keep the
/// original hostname.
///
/// # Errors
///
/// Returns [`ApiCallRejection`] for an unsafe path, a malformed URL, an empty
/// resolution or any address the guard refuses.
pub fn plan_api_call(
    base_url: &str,
    path: &str,
    resolver: &impl crate::webhook_policy::HostResolver,
    policy: ApiCallPolicy,
) -> Result<ApiCallPlan, ApiCallRejection> {
    validate_api_path(path).map_err(|_| ApiCallRejection::UnsafePath)?;
    let url = join_integration_url(base_url, path);
    let parsed = WebhookUrl::parse(&url).map_err(ApiCallRejection::Malformed)?;
    let private_policy = match policy {
        ApiCallPolicy::LocalFirst => crate::webhook_policy::PrivatePolicy::Allow,
        ApiCallPolicy::BlockPrivate => crate::webhook_policy::PrivatePolicy::Block,
    };
    let ips = check_outbound_url(&url, resolver, private_policy)
        .map_err(ApiCallRejection::UnsafeTarget)?;
    let pinned = ips
        .into_iter()
        .map(|ip| PinnedConnect::new(&parsed, ip))
        .collect();
    Ok(ApiCallPlan { url, pinned })
}
