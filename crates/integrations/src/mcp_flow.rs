//! Pure MCP connection flow decisions: transports, retry, blocks, export and OAuth.
//!
//! This module deliberately owns no transport, clock, network or database. It is
//! the decision half of `src/mcp_manager.py` (`connect_server`, `_connect_stdio`,
//! `_connect_sse`, `_start_http_connect`, `_do_call`, `_reconnect_builtin`,
//! `get_all_openai_schemas`) and `src/mcp_oauth.py` (`build_provider`,
//! `redirect_handler`, `callback_handler`, `DbTokenStorage`). The caller runs the
//! actual stdio process, SSE/HTTP client, browser redirect and encrypted store;
//! it feeds observations in and applies the verdicts below. Keeping the decisions
//! here makes the security-relevant distinctions testable without a live server:
//!
//! * an interrupted handshake always unwinds the exit stack — a half-open
//!   transport never reaches the session registry;
//! * only reconnectable builtin servers get a retry after a failed tool call —
//!   a user server is never silently reconnected;
//! * namespace export skips builtin servers but always exports `builtin_browser`;
//! * OAuth artifacts are wrapped in a redacting secret type, so no token or
//!   dynamic-client registration can leak through a decision's `Debug` output.

use std::{
    collections::{HashMap, HashSet},
    fmt::{self, Debug, Formatter},
    hash::BuildHasher,
};

// --- T2000: transport selection, status and exit-stack safety ---

/// The three transports the Python manager dispatches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// A locally spawned stdio MCP server (`stdio_client`).
    Stdio,
    /// Server-sent events (`sse_client`).
    Sse,
    /// Streamable HTTP, with automatic OAuth (`streamablehttp_client`).
    Http,
}

impl Transport {
    /// Parses the transport name stored in the server row.
    ///
    /// Unknown names return `None` so the caller fails closed, matching
    /// `connect_server`'s `else: return False` branch.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "stdio" => Some(Self::Stdio),
            "sse" => Some(Self::Sse),
            "http" => Some(Self::Http),
            _ => None,
        }
    }

    /// The name written into a connection-status row.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Sse => "sse",
            Self::Http => "http",
        }
    }

    /// Whether this transport's handshake runs on a background task.
    ///
    /// Only Streamable HTTP does: `_start_http_connect` publishes `connecting`
    /// immediately and fills in `needs_auth` later, from the redirect callback.
    #[must_use]
    pub const fn is_background(self) -> bool {
        matches!(self, Self::Http)
    }
}

/// Connection states published by the manager, spelling matching the Python rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionStatus {
    /// No entry for this server.
    Disconnected,
    /// A connect (possibly the background HTTP one) is in flight.
    Connecting,
    /// The browser must authorize before the handshake can continue.
    NeedsAuth,
    /// The session is live and its tools are indexed.
    Connected,
    /// The connect raised an error.
    Error,
    /// The bounded connect wait elapsed (`_connect_with_timeout`).
    TimedOut,
}

/// An externally observed connection event, independent of the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectEvent {
    /// `connect_server` started the handshake.
    Started,
    /// The OAuth provider published an authorization URL (`_on_redirect`).
    RedirectPublished,
    /// The session returned its tool list.
    Connected {
        /// Number of tools the server advertised.
        tool_count: usize,
    },
    /// The handshake raised.
    Failed,
    /// The caller's connect timeout fired.
    TimedOut,
}

/// The status to publish before an HTTP handshake starts in the background.
///
/// stdio and SSE publish no early row in the Python; only HTTP sets
/// `connecting` before the task finishes.
#[must_use]
pub const fn initial_status(transport: Transport) -> Option<ConnectionStatus> {
    if transport.is_background() {
        Some(ConnectionStatus::Connecting)
    } else {
        None
    }
}

/// Folds a connection event into the published status.
///
/// A `needs_auth` row already published with its authorization URL is kept when
/// the bounded wait ends or times out: overwriting it would drop the only URL
/// the user can follow. A successful connect always wins.
#[must_use]
pub fn publish_status(current: ConnectionStatus, event: ConnectEvent) -> ConnectionStatus {
    match event {
        ConnectEvent::Started => {
            if current == ConnectionStatus::NeedsAuth {
                current
            } else {
                ConnectionStatus::Connecting
            }
        }
        ConnectEvent::RedirectPublished => ConnectionStatus::NeedsAuth,
        ConnectEvent::Connected { .. } => ConnectionStatus::Connected,
        ConnectEvent::Failed => ConnectionStatus::Error,
        ConnectEvent::TimedOut => {
            if current == ConnectionStatus::NeedsAuth {
                current
            } else {
                ConnectionStatus::TimedOut
            }
        }
    }
}

/// A resource entered into the handshake's exit stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeResource {
    /// The transport context (`stdio_client` / `sse_client` / `streamablehttp_client`).
    Transport,
    /// The `ClientSession` entered on top of the transport.
    Session,
}

/// How far a handshake got, in the order the Python enters its contexts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeStage {
    /// Nothing entered yet.
    Idle,
    /// Transport entered; it must be closed on failure.
    Transport,
    /// Session entered; both session and transport must be closed on failure.
    Session,
    /// `session.initialize()` done; the stack is still unregistered.
    Initialized,
    /// `session.list_tools()` done; the stack may be published.
    ToolsListed,
}

/// Why the handshake ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandshakeOutcome {
    /// An error interrupted the handshake at the recorded stage.
    Failed,
    /// Initialization and tool discovery both completed.
    Ready,
}

/// What the caller must do with the exit stack after a handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitStackPlan {
    /// Hand the live stack, session and tools to the registry.
    Register,
    /// Close exactly these resources, in this order, and publish nothing.
    Unwind {
        /// Resources to close, innermost first (the exit-stack LIFO order).
        close: Box<[HandshakeResource]>,
    },
}

impl ExitStackPlan {
    /// Whether this plan leaves a live transport in the registry.
    #[must_use]
    pub const fn registers(&self) -> bool {
        matches!(self, Self::Register)
    }
}

/// Decides whether a handshake's exit stack is kept or unwound.
///
/// Python's `registered` flag flips only after initialize *and* `list_tools` and
/// the registry writes. Any failure before that point runs `stack.aclose()` in
/// the `finally` block; a `Ready` outcome at an earlier stage is likewise not a
/// completed handshake. The returned close list is in reverse acquisition order
/// so the session is closed before the transport it borrowed.
#[must_use]
pub fn stack_plan(stage: HandshakeStage, outcome: HandshakeOutcome) -> ExitStackPlan {
    let entered: &[HandshakeResource] = match stage {
        HandshakeStage::Idle => &[],
        HandshakeStage::Transport => &[HandshakeResource::Transport],
        HandshakeStage::Session | HandshakeStage::Initialized | HandshakeStage::ToolsListed => {
            &[HandshakeResource::Session, HandshakeResource::Transport]
        }
    };
    if outcome == HandshakeOutcome::Ready && stage == HandshakeStage::ToolsListed {
        ExitStackPlan::Register
    } else {
        ExitStackPlan::Unwind {
            close: Box::from(entered),
        }
    }
}

// --- T2002: builtin-only reconnect and single retry ---

/// Server IDs whose reconnect path is implemented by `_reconnect_builtin`.
const BUILTIN_STDIO_SERVERS: &[&str] = &["image_gen", "memory", "rag", "email"];
/// The NPX-builtin browser, exported as a tool but not reconnectable as a Python server.
const BUILTIN_BROWSER: &str = "builtin_browser";

/// Whether a server was auto-registered by Odysseus (Python's `is_builtin`).
#[must_use]
pub fn is_builtin(server_id: &str) -> bool {
    server_id.starts_with("builtin_") || BUILTIN_STDIO_SERVERS.contains(&server_id)
}

/// Which reconnect path, if any, owns a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerKind {
    /// A Python builtin with a known script and environment: reconnectable.
    BuiltinStdio,
    /// An NPX-builtin (notably the browser): builtin, but no Python script to restart.
    BuiltinNpx,
    /// A user-added server: never auto-reconnected.
    User,
}

/// Classifies a server ID for the reconnect decision.
#[must_use]
pub fn server_kind(server_id: &str) -> ServerKind {
    if BUILTIN_STDIO_SERVERS.contains(&server_id) {
        ServerKind::BuiltinStdio
    } else if is_builtin(server_id) {
        ServerKind::BuiltinNpx
    } else {
        ServerKind::User
    }
}

/// Whether a failed tool call may trigger reconnect for this server.
///
/// This is deliberately narrower than [`is_builtin`]: the reconnect helper only
/// knows how to restart the four Python builtins. NPX builtins and every user
/// server — even one whose name merely starts with `builtin_` — are never
/// reconnected implicitly.
#[must_use]
pub fn may_auto_reconnect(server_id: &str) -> bool {
    server_kind(server_id) == ServerKind::BuiltinStdio
}

/// The action to take after a failed MCP tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// Return the failure to the caller; do not touch the connection.
    NoRetry,
    /// Tear down the builtin, reconnect it and repeat the call exactly once.
    ReconnectAndRetry,
}

/// Decides a retry for a failed call.
///
/// `prior_retries` is the number of retries already spent on this call; only a
/// reconnectable builtin on its first failure is retried, so a second failure
/// cannot loop forever and a user server is never reconnected implicitly.
#[must_use]
pub fn retry_on_call_failure(server_id: &str, prior_retries: u8) -> RetryDecision {
    if may_auto_reconnect(server_id) && prior_retries == 0 {
        RetryDecision::ReconnectAndRetry
    } else {
        RetryDecision::NoRetry
    }
}

// --- T2003: content blocks to text + image attachments ---

/// JSON key the agent loop reads for an image's MIME type.
pub const MIME_TYPE_KEY: &str = "mimeType";
/// MIME type assumed when an image block omits `mimeType` (Python's default).
pub const DEFAULT_IMAGE_MIME: &str = "image/png";

/// One content block returned by `session.call_tool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentBlock<'a> {
    /// A text block, appended to the result text.
    Text(&'a str),
    /// An image block: base64 `data` plus an optional MIME type.
    Image {
        /// Base64 image payload.
        data: &'a str,
        /// The block's `mimeType`, when the server supplied one.
        mime_type: Option<&'a str>,
    },
    /// Another block carrying a data payload; Python stringifies it into the text.
    Data(&'a str),
    /// A block with neither text nor data; contributes nothing.
    Empty,
}

/// An image attachment in the shape `agent_loop.py` consumes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAttachment {
    /// Base64 image payload.
    pub data: String,
    /// MIME type, defaulting to [`DEFAULT_IMAGE_MIME`].
    pub mime_type: String,
}

impl ImageAttachment {
    /// The two JSON fields to serialize, with the exact Python key spellings.
    #[must_use]
    pub fn as_fields(&self) -> [(&str, &str); 2] {
        [("data", &self.data), (MIME_TYPE_KEY, &self.mime_type)]
    }
}

/// The text and image halves of a converted MCP tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockConversion {
    /// Content text joined with newlines, including screenshot placeholders.
    pub output: String,
    /// Image attachments to pass through as `images: [{data, mimeType}]`.
    pub images: Vec<ImageAttachment>,
}

/// Converts MCP content blocks into the tool result's text and `images` list.
///
/// Text (including the `[Screenshot captured (...)]` placeholder for each image)
/// goes into `output`; the caller routes that text through
/// `mcp_policy::adapt_call_result` with the server's `isError` status. Image
/// payloads are kept only in the `images` list, never interpolated into the text.
#[must_use]
pub fn convert_content_blocks(blocks: &[ContentBlock<'_>]) -> BlockConversion {
    let mut output_parts = Vec::with_capacity(blocks.len());
    let mut images = Vec::new();
    for block in blocks {
        match *block {
            ContentBlock::Text(text) => output_parts.push(text.to_owned()),
            ContentBlock::Image { data, mime_type } => {
                // `Some("")` is an explicitly supplied empty MIME type in the
                // Python object and is NOT replaced by the default.
                let mime = mime_type.unwrap_or(DEFAULT_IMAGE_MIME);
                images.push(ImageAttachment {
                    data: data.to_owned(),
                    mime_type: mime.to_owned(),
                });
                output_parts.push(format!("[Screenshot captured ({mime})]"));
            }
            ContentBlock::Data(data) => output_parts.push(data.to_owned()),
            ContentBlock::Empty => {}
        }
    }
    BlockConversion {
        output: output_parts.join("\n"),
        images,
    }
}

// --- T2005: OpenAI namespace export ---

/// The minimal tool metadata needed to export a namespace entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportTool<'a> {
    /// Bare tool name advertised by the server.
    pub name: &'a str,
    /// Server description, already trusted enough for the prompt label.
    pub description: &'a str,
}

/// One connected server's contribution to the tool namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportServer<'a> {
    /// Server ID used in the qualified name.
    pub server_id: &'a str,
    /// Display name from the connection status row.
    pub display_name: &'a str,
    /// Optional identity hint (e.g. an email address) appended to the label.
    pub identity: Option<&'a str>,
    /// Tools discovered on this server.
    pub tools: &'a [ExportTool<'a>],
}

/// One tool in the exported namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceTool {
    /// Owning server ID.
    pub server_id: String,
    /// Bare tool name.
    pub tool_name: String,
    /// `mcp__{server_id}__{tool_name}` name used by the executor.
    pub qualified_name: String,
    /// Description prefixed with the `[MCP:label]` marker.
    pub description: String,
}

/// Whether a server's tools appear in the function-calling namespace.
///
/// Python-builtin tools are already native tools and are skipped, with one
/// exception: `builtin_browser` is an NPX server whose tools are only reachable
/// through this namespace, so it is always included.
#[must_use]
pub fn exportable_server(server_id: &str) -> bool {
    !is_builtin(server_id) || server_id == BUILTIN_BROWSER
}

/// Builds the `mcp__{server}__{tool}` qualified name.
#[must_use]
pub fn namespace_qualifier(server_id: &str, tool_name: &str) -> String {
    format!("mcp__{server_id}__{tool_name}")
}

/// Exports tools in discovery order, skipping builtins and disabled tools.
///
/// `disabled` maps a server ID to the bare names hidden from the prompt. The
/// caller attaches each tool's JSON-Schema `parameters` to the exported entry.
#[must_use]
pub fn export_namespace<S, T>(
    servers: &[ExportServer<'_>],
    disabled: &HashMap<&str, HashSet<&str, T>, S>,
) -> Vec<NamespaceTool>
where
    S: BuildHasher,
    T: BuildHasher,
{
    let mut exported = Vec::new();
    for server in servers {
        if !exportable_server(server.server_id) {
            continue;
        }
        let hidden = disabled.get(server.server_id);
        let label = match server.identity {
            Some(identity) if !identity.is_empty() => {
                format!("{} ({identity})", server.display_name)
            }
            _ => server.display_name.to_owned(),
        };
        for tool in server.tools {
            if hidden.is_some_and(|names| names.contains(tool.name)) {
                continue;
            }
            exported.push(NamespaceTool {
                server_id: server.server_id.to_owned(),
                tool_name: tool.name.to_owned(),
                qualified_name: namespace_qualifier(server.server_id, tool.name),
                description: format!("[MCP:{label}] {}", tool.description),
            });
        }
    }
    exported
}

/// Alias of [`exportable_server`] used by the prompt-description call site.
#[must_use]
pub fn include_in_prompt(server_id: &str) -> bool {
    exportable_server(server_id)
}

// --- T2008: OAuth flow decisions and secret handling ---

/// Callback path registered with every authorization server via DCR.
pub const OAUTH_CALLBACK_PATH: &str = "/api/mcp/oauth/callback";
/// Redirect base used when the deployment supplies no env override.
pub const DEFAULT_REDIRECT_BASE: &str = "http://localhost:7000";

/// Builds the fixed redirect URI, avoiding a double slash on a trailing `/`.
#[must_use]
pub fn redirect_uri(base: &str) -> String {
    format!("{}{OAUTH_CALLBACK_PATH}", base.trim_end_matches('/'))
}

/// The DCR client metadata sent by the SDK, with no secret material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientMetadata {
    /// Registered client name.
    pub client_name: &'static str,
    /// Loopback/public callback URI.
    pub redirect_uri: String,
    /// OAuth grant types requested.
    pub grant_types: &'static [&'static str],
    /// OAuth response types requested.
    pub response_types: &'static [&'static str],
    /// Scope is left to the SDK, which selects it from protected-resource metadata.
    pub scope: Option<String>,
    /// Public client: no token-endpoint secret.
    pub token_endpoint_auth_method: &'static str,
}

/// Builds the client metadata used for Dynamic Client Registration.
///
/// Scope is intentionally `None`: the SDK overwrites it from the server's
/// `WWW-Authenticate` / RFC 9728 metadata, so hardcoding a scope here would
/// break MCP servers that are not `OpenID` providers.
#[must_use]
pub fn client_metadata(redirect: &str) -> ClientMetadata {
    ClientMetadata {
        client_name: "Odysseus",
        redirect_uri: redirect.to_owned(),
        grant_types: &["authorization_code", "refresh_token"],
        response_types: &["code"],
        scope: None,
        token_endpoint_auth_method: "none",
    }
}

/// Decodes the percent escapes and `+` that `parse_qs` handles in a query value.
///
/// Returns `None` on malformed escapes or non-UTF-8 bytes, so a hostile URL can
/// never be compared loosely against a pending `state`.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' => {
                let high = *bytes.get(index + 1)?;
                let low = *bytes.get(index + 2)?;
                let pair = [high, low];
                let hex = std::str::from_utf8(&pair).ok()?;
                decoded.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            b'+' => {
                decoded.push(b' ');
                index += 1;
            }
            byte => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

/// Extracts the `state` parameter from an authorization URL.
///
/// The Python `redirect_handler` and `callback_handler` both read the state
/// from the stored URL with `parse_qs`; the future for the flow is keyed by it.
#[must_use]
pub fn oauth_state(authorization_url: &str) -> Option<String> {
    let before_fragment = authorization_url
        .split_once('#')
        .map_or(authorization_url, |(head, _)| head);
    let query = before_fragment.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        if percent_decode(key)?.as_str() != "state" {
            return None;
        }
        let state = percent_decode(value)?;
        (!state.is_empty()).then_some(state)
    })
}

/// Text that must never be printed or embedded in a decision's output.
///
/// A hand-written redacting `Debug` is used instead of a dependency: anyone
/// logging a value that contains this type sees `[redacted]`, never the token
/// or client registration JSON.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(String);

impl SecretText {
    /// Wraps a secret value at the IO boundary.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the value only to the caller that will encrypt or transmit it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl Debug for SecretText {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// The PKCE pair: a secret verifier retained locally and a public challenge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pkce {
    /// Code verifier, sent only to the token endpoint.
    pub verifier: SecretText,
    /// Derived challenge, sent in the authorization URL.
    pub challenge: String,
}

/// Inputs to the callback decision at the end of the browser step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallbackInput<'a> {
    /// State parsed from the authorization URL that was published.
    pub expected_state: &'a str,
    /// State returned by the authorization server.
    pub received_state: &'a str,
    /// Authorization code returned by the authorization server.
    pub code: &'a str,
    /// Whether a PKCE verifier is held for this flow.
    pub has_pkce_verifier: bool,
}

/// Whether the callback may proceed to the token exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallbackDecision {
    /// Resolve the pending future and exchange the code.
    Accept,
    /// No matching pending flow: fail closed without exchanging anything.
    Reject,
}

/// Decides a callback with the same lookup key the Python handler uses.
///
/// `callback_handler` resolves `_pending[state]` using the state from the
/// stored auth URL; a different state finds no future and raises. A missing
/// code or a missing PKCE verifier is likewise refused rather than guessed.
#[must_use]
pub fn decide_callback(input: &CallbackInput<'_>) -> CallbackDecision {
    if !input.expected_state.is_empty()
        && input.expected_state == input.received_state
        && !input.code.is_empty()
        && input.has_pkce_verifier
    {
        CallbackDecision::Accept
    } else {
        CallbackDecision::Reject
    }
}

/// Stages of the HTTP/OAuth handshake, in the order the SDK drives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthStage {
    /// RFC 9728 protected-resource discovery (SDK-owned HTTP).
    Discovery,
    /// Dynamic Client Registration after discovery.
    Registration,
    /// Browser authorization with code + PKCE.
    Authorization,
    /// Exchanging the code with the retained PKCE verifier.
    TokenExchange,
    /// Tokens and registration are in the encrypted store.
    Ready,
    /// A rejected callback or other failed step; terminal.
    Failed,
}

/// Observations the caller feeds into [`oauth_stage_after`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthEvent {
    /// Protected-resource metadata was resolved.
    DiscoverySucceeded,
    /// DCR returned client credentials, which must be persisted.
    RegistrationSucceeded,
    /// The authorization URL was published for the browser.
    RedirectPublished,
    /// [`decide_callback`] accepted the code and state.
    CallbackAccepted,
    /// The callback state or code was invalid.
    CallbackRejected,
    /// Token storage committed.
    TokensPersisted,
}

/// Advances the OAuth flow, ignoring events that do not belong to the stage.
///
/// A rejected callback is terminal: discovery, registration and token exchange
/// cannot be skipped by an out-of-order event.
#[must_use]
pub fn oauth_stage_after(stage: OAuthStage, event: OAuthEvent) -> OAuthStage {
    match (stage, event) {
        (OAuthStage::Discovery, OAuthEvent::DiscoverySucceeded) => OAuthStage::Registration,
        (OAuthStage::Registration, OAuthEvent::RegistrationSucceeded)
        | (OAuthStage::Authorization, OAuthEvent::RedirectPublished) => OAuthStage::Authorization,
        (OAuthStage::Authorization, OAuthEvent::CallbackAccepted) => OAuthStage::TokenExchange,
        (OAuthStage::Authorization, OAuthEvent::CallbackRejected) => OAuthStage::Failed,
        (OAuthStage::TokenExchange, OAuthEvent::TokensPersisted) => OAuthStage::Ready,
        _ => stage,
    }
}

/// The two keys written into the encrypted `oauth_tokens` JSON column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistTarget {
    /// `OAuthToken.model_dump_json()`, stored under `tokens`.
    Tokens,
    /// `OAuthClientInformationFull.model_dump_json()`, stored under `client_info`.
    ClientInfo,
}

/// All keys the OAuth flow persists, so migrations cannot miss one.
#[must_use]
pub const fn persist_targets() -> [PersistTarget; 2] {
    [PersistTarget::Tokens, PersistTarget::ClientInfo]
}

/// The column that stores OAuth material. The store layer encrypts every write.
#[must_use]
pub const fn persist_column() -> &'static str {
    "oauth_tokens"
}

/// The JSON key for one persisted OAuth artifact.
#[must_use]
pub const fn persist_key(target: PersistTarget) -> &'static str {
    match target {
        PersistTarget::Tokens => "tokens",
        PersistTarget::ClientInfo => "client_info",
    }
}

/// Which artifact an event writes, if any.
///
/// A rejected callback writes nothing: no token may be persisted for a state
/// that never matched a pending flow.
#[must_use]
pub const fn persist_after(event: OAuthEvent) -> Option<PersistTarget> {
    match event {
        OAuthEvent::RegistrationSucceeded => Some(PersistTarget::ClientInfo),
        OAuthEvent::TokensPersisted => Some(PersistTarget::Tokens),
        _ => None,
    }
}

/// Secret artifacts handed to the encrypted store after a successful flow.
///
/// `Debug` prints `[redacted]` for each field; the only way to obtain the
/// plaintext is [`SecretText::expose`] at the store's encryption boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthArtifacts {
    /// Access and refresh token JSON.
    pub tokens: SecretText,
    /// Dynamic client registration JSON.
    pub client_info: SecretText,
}
