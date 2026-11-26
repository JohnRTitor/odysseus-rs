//! Final Phase 24 tail decisions: message projection, auth route contracts,
//! shell launch, `YouTube` capability, task lifecycle and router-test planning.
//!
//! This module performs no IO, reads no clock, opens no socket and spawns no
//! process. Every caller supplies what it observed — messages, roles, headers,
//! parsed URLs, resolved ids — and applies the returned decision or plan. It
//! is the decision layer for the boxes that remained after T4436–T4448:
//!
//! * **T4366** — the agent-loop producer rule: a tool-call-only assistant turn
//!   carries `content: null`, never `""`, and reasoning is kept only on the
//!   newest assistant turn (payload-level null preservation already exists in
//!   `odysseus-agent`, but the producer was unported).
//! * **T4431** — `Session.get_context_messages()` (`core/models.py:153-183`):
//!   drop slash-command chatter and project the HMAC grant onto a *copy* of
//!   the latest user turn; the durable transcript is never mutated. Signature
//!   verification itself stays in `odysseus-agent::approval_scopes` — this
//!   crate receives a verifier closure and decides where the proof is checked.
//! * **T4434** — the 29 `/api/auth` contracts from `routes/auth_routes.py`
//!   with their exact admin gates.
//! * **T4440** — the two shell routes through `shell_policy::authorize_shell`
//!   and a typed launch plan consuming the authorization proof; the 200,000
//!   character output cap is applied on decoded text.
//! * **T4444** — `YouTube`: pure URL/id/format decisions are ported; the two
//!   IO-backed capabilities are explicitly `Disabled`, never advertised.
//! * **T4449** — `bg_jobs`/`bg_monitor`/`event_bus` and the startup loops get a
//!   cancellation-order table; Python's untracked `create_task` is recorded as
//!   a defect the Rust plan must not reproduce.
//! * **T4475** — the per-family real-router test plan as data only. This crate
//!   owns no web files, so the tests themselves stay with the web worker.
//!
//! Security decisions fail closed: an unverifiable grant marks no message, a
//! non-admin is refused before a shell plan exists, and a disabled capability
//! can never be mistaken for a working one (N2).

#![deny(missing_docs)]

use {
    crate::shell_policy::{
        CommandTimeout, HostOs, ShellAuthorization, ShellPlan, ShellRequest, SseEvent,
        StreamBackend,
    },
    serde_json::{Map as JsonMap, Value, json},
    std::fmt::Write as _,
};

// ─── T4366 — assistant-turn producer rule ───────────────────────────────────

/// Metadata key carrying a thinking model's reasoning tokens.
pub const REASONING_CONTENT_KEY: &str = "reasoning_content";

/// `round_response if round_response.strip() else None` from
/// `_append_tool_results` (`agent_loop.py:3029`).
///
/// Gemini's OpenAI-compatible endpoint and Ollama reject an assistant message
/// that carries `tool_calls` with empty-string content, so whitespace-only
/// prose maps to `None`, not `""`.
#[must_use]
pub fn tool_call_content(round_response: &str) -> Option<String> {
    if round_response.trim().is_empty() {
        None
    } else {
        Some(round_response.to_owned())
    }
}

/// Python's `if round_response.strip() or round_reasoning` gate on appending a
/// prose assistant turn (`agent_loop.py:3093`).
///
/// Reasoning uses raw truthiness here — a whitespace-only reasoning string is
/// attached — while the end-of-loop fallback uses `.strip()` (see
/// [`reasoning_is_final`]). The two rules are deliberately distinct.
#[must_use]
pub fn assistant_turn_has_content(round_response: &str, round_reasoning: &str) -> bool {
    !round_response.trim().is_empty() || !round_reasoning.is_empty()
}

/// Whether a whitespace-only reasoning string counts as a final answer.
///
/// Matches `_empty_response_fallback`'s `if round_reasoning.strip()`; a
/// whitespace-only string is not a answer even though it is attached to a
/// follow-up message.
#[must_use]
pub fn reasoning_is_final(round_reasoning: &str) -> bool {
    !round_reasoning.trim().is_empty()
}

/// Whether reasoning that would be downgraded to a plain follow-up turn still
/// counts as a final answer in `_empty_response_fallback`.
///
/// This is the positive form of the downgrade check: a whitespace-only
/// reasoning string is attached to a follow-up message but is *not* a final
/// answer, so the caller must fall through to the empty-response error.
#[must_use]
pub fn reason_downgrade_is_not_final(round_reasoning: &str) -> bool {
    reasoning_is_final(round_reasoning)
}

/// Remove `reasoning_content` from every assistant turn already in the list.
///
/// The loop runs this at the start of each round and then appends the newest
/// assistant turn with its own reasoning. The invariant after two rounds is
/// therefore exactly one holder — the newest — which is the whole point of
/// the port (Nemotron re-injects every prior `reasoning_content`).
pub fn strip_reasoning_from_history(messages: &mut [Value]) {
    for message in messages.iter_mut() {
        if message.get("role").and_then(Value::as_str) == Some("assistant")
            && let Value::Object(fields) = message
        {
            fields.remove(REASONING_CONTENT_KEY);
        }
    }
}

/// Build the assistant turn produced for a native tool-call round.
///
/// `content` is `None` when the model emitted no prose; `reasoning_content` is
/// included only when the accumulated reasoning is non-empty (raw truthiness,
/// matching Python). Callers must call [`strip_reasoning_from_history`] first
/// so this remains the only reasoning holder.
#[must_use]
pub fn tool_call_assistant_message(
    round_response: &str,
    round_reasoning: &str,
    tool_calls: Value,
) -> Value {
    let mut fields = JsonMap::new();
    fields.insert("role".to_owned(), json!("assistant"));
    fields.insert(
        "content".to_owned(),
        tool_call_content(round_response).map_or(Value::Null, Value::String),
    );
    if !round_reasoning.is_empty() {
        fields.insert(REASONING_CONTENT_KEY.to_owned(), json!(round_reasoning));
    }
    fields.insert("tool_calls".to_owned(), tool_calls);
    Value::Object(fields)
}

// ─── T4431 — context-message projection ────────────────────────────────────

/// Message metadata value that marks slash-command UI chatter.
pub const SLASH_SOURCE: &str = "slash";
/// `ask_user.kind` on a chat-session approval card.
pub const APPROVAL_EVENT_KIND: &str = "tool_approval";
/// Resolved decision that constitutes a chat-session grant.
pub const APPROVAL_DECISION: &str = "approve";
/// Server-owned marker added to the projected context, never to the transcript.
pub const CHAT_SESSION_APPROVAL_MARKER: &str = "_tool_approval_chat_session_granted";
/// Server signature field on a resolved approval card.
pub const CHAT_SESSION_GRANT_SIGNATURE_FIELD: &str = "_server_grant";

/// One durable chat message, as supplied by the caller.
#[derive(Debug, Clone, PartialEq)]
pub struct ContextMessage {
    /// Wire role (`user`, `assistant`, `system`, …).
    pub role: String,
    /// Message body.
    pub content: String,
    /// Optional metadata object. Truthy (non-empty) metadata is emitted.
    pub metadata: Option<Value>,
}

impl ContextMessage {
    /// Python's `ChatMessage.to_dict()`: metadata is present only when truthy.
    #[must_use]
    pub fn to_dict(&self) -> Value {
        let mut fields = JsonMap::new();
        fields.insert("role".to_owned(), json!(self.role));
        fields.insert("content".to_owned(), json!(self.content));
        if let Some(Value::Object(metadata)) = self.metadata.as_ref()
            && !metadata.is_empty()
        {
            fields.insert("metadata".to_owned(), Value::Object(metadata.clone()));
        }
        Value::Object(fields)
    }
}

/// Python's `str(value or "")` for the id-bearing JSON values on a card.
fn py_str_or_empty(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

/// Whether the history holds a resolved, signed chat-session grant for exactly
/// this session.
///
/// Iteration is from the newest message and newest tool event, as in Python.
/// Shape alone proves nothing: `resolved == "approve"` and a matching session
/// id are necessary but not sufficient — the caller-supplied verifier must
/// accept the server's signature for that exact approval id.
fn history_grants_chat_session_approval<F>(
    history: &[ContextMessage],
    session_id: &str,
    verify: &F,
) -> bool
where
    F: Fn(&Value, &str, &Value) -> bool,
{
    if session_id.is_empty() {
        return false;
    }
    for message in history.iter().rev() {
        let Some(Value::Object(metadata)) = message.metadata.as_ref() else {
            continue;
        };
        let Some(Value::Array(tool_events)) = metadata.get("tool_events") else {
            continue;
        };
        for event in tool_events.iter().rev() {
            let Some(Value::Object(ask_user)) = event.get("ask_user") else {
                continue;
            };
            if ask_user.get("kind").and_then(Value::as_str) != Some(APPROVAL_EVENT_KIND)
                || ask_user.get("resolved").and_then(Value::as_str) != Some(APPROVAL_DECISION)
                || py_str_or_empty(ask_user.get("session_id")) != session_id
            {
                continue;
            }
            let signature = ask_user
                .get(CHAT_SESSION_GRANT_SIGNATURE_FIELD)
                .unwrap_or(&Value::Null);
            let approval_id = ask_user.get("approval_id").unwrap_or(&Value::Null);
            if verify(signature, session_id, approval_id) {
                return true;
            }
        }
    }
    false
}

/// Project the LLM context from a durable history.
///
/// Slash-command replies are excluded so they never reach the model. When a
/// signed grant exists, the marker is written to a **copy** of the newest
/// surviving user turn; the input history is untouched, so a later history
/// load or transcript render still sees the original messages.
#[must_use]
pub fn context_messages<F>(history: &[ContextMessage], session_id: &str, verify: F) -> Vec<Value>
where
    F: Fn(&Value, &str, &Value) -> bool,
{
    let mut messages: Vec<Value> = history
        .iter()
        .filter(|message| {
            message
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("source"))
                .and_then(Value::as_str)
                != Some(SLASH_SOURCE)
        })
        .map(ContextMessage::to_dict)
        .collect();

    if !history_grants_chat_session_approval(history, session_id, &verify) {
        return messages;
    }

    let Some(latest_user) = messages
        .iter_mut()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("user"))
    else {
        return messages;
    };
    let mut metadata = match latest_user.get("metadata") {
        Some(Value::Object(existing)) if !existing.is_empty() => existing.clone(),
        _ => JsonMap::new(),
    };
    metadata.insert(CHAT_SESSION_APPROVAL_MARKER.to_owned(), json!(true));
    if let Value::Object(fields) = latest_user {
        fields.insert("metadata".to_owned(), Value::Object(metadata));
    }
    messages
}

// ─── T4434 — auth route contracts ──────────────────────────────────────────

/// HTTP verb of a pinned route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// GET.
    Get,
    /// POST.
    Post,
    /// PUT.
    Put,
    /// DELETE.
    Delete,
}

impl Verb {
    /// The wire spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Delete => "DELETE",
        }
    }
}

/// Who may call a pinned auth route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthGate {
    /// No identity required.
    Public,
    /// Public but behind the login rate limiter (15 requests / 60 seconds).
    RateLimited,
    /// Callable only while no account exists yet.
    SetupOnly,
    /// Requires a configured server with admin-enabled open signup.
    OpenSignup,
    /// Any signed-in caller.
    SignedIn,
    /// Administrator only.
    Admin,
}

/// One `/api/auth` route and its gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthRouteContract {
    /// HTTP verb.
    pub verb: Verb,
    /// Full path, including the `/api/auth` router prefix.
    pub path: &'static str,
    /// Gate applied before the handler body.
    pub gate: AuthGate,
    /// Whether the Python route is marked deprecated.
    pub deprecated: bool,
}

/// All 29 decorators in `routes/auth_routes.py`, in source order.
pub const AUTH_ROUTE_CONTRACTS: [AuthRouteContract; 29] = [
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/setup",
        gate: AuthGate::SetupOnly,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/signup",
        gate: AuthGate::OpenSignup,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/login",
        gate: AuthGate::RateLimited,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/logout",
        gate: AuthGate::Public,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/status",
        gate: AuthGate::Public,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/policy",
        gate: AuthGate::Public,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/change-password",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/2fa/setup",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/2fa/confirm",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/2fa/disable",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/2fa/status",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/users",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/users",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Put,
        path: "/api/auth/users/{username}/privileges",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Put,
        path: "/api/auth/users/{username}/rename",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Put,
        path: "/api/auth/users/{username}/admin",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/signup-toggle",
        gate: AuthGate::Admin,
        deprecated: true,
    },
    AuthRouteContract {
        verb: Verb::Put,
        path: "/api/auth/open-signup",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Delete,
        path: "/api/auth/users",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/features",
        gate: AuthGate::Public,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/features",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/settings",
        gate: AuthGate::SignedIn,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/settings",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/integrations",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Get,
        path: "/api/auth/integrations/presets",
        gate: AuthGate::Public,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/integrations",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Put,
        path: "/api/auth/integrations/{integration_id}",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Delete,
        path: "/api/auth/integrations/{integration_id}",
        gate: AuthGate::Admin,
        deprecated: false,
    },
    AuthRouteContract {
        verb: Verb::Post,
        path: "/api/auth/integrations/{integration_id}/test",
        gate: AuthGate::Admin,
        deprecated: false,
    },
];

/// Rate limiter shared by `/setup` and `/signup` (`_setup_limiter`,
/// `_signup_limiter`): three requests per 300-second window.
/// Rate limits from `routes/auth_routes.py:119-121,130,148,167`:
/// login = 15/60s; setup and signup = 3/300s. Never attach the setup limit
/// to login — a web implementer wiring from the contracts would do exactly
/// that if only one tier existed (critic finding).
pub const LOGIN_RATE_LIMIT: (u32, u64) = (15, 60);
/// Setup and signup limiter (`_setup_limiter`, `_signup_limiter`).
pub const SETUP_RATE_LIMIT: (u32, u64) = (3, 300);
/// Historical single-tier alias — equals the setup/signup limit.
pub const AUTH_RATE_LIMIT: (u32, u64) = SETUP_RATE_LIMIT;

/// Which rate limiter an injected transport must apply to a route.
///
/// This is independent of [`AuthGate`]: `/setup` is unconfigured-only *and*
/// limited to 3/300 s, `/signup` is configured-and-enabled *and* limited to
/// 3/300 s, and `/login` is public but limited to 15/60 s. Collapsing these
/// into one gate variant would lose one of the two checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitTier {
    /// No rate limiter.
    None,
    /// `_login_limiter`: 15 requests per 60 seconds.
    Login,
    /// `_setup_limiter` / `_signup_limiter`: 3 requests per 300 seconds.
    SetupSignup,
}

impl RateLimitTier {
    /// The `(max_requests, window_seconds)` pair, if this tier is limited.
    #[must_use]
    pub const fn limits(self) -> Option<(u32, u64)> {
        match self {
            Self::None => None,
            Self::Login => Some(LOGIN_RATE_LIMIT),
            Self::SetupSignup => Some(SETUP_RATE_LIMIT),
        }
    }
}

/// Resolve the rate-limit tier for a pinned auth path.
#[must_use]
pub fn rate_limit_tier(path: &str) -> RateLimitTier {
    match path {
        "/api/auth/login" => RateLimitTier::Login,
        "/api/auth/setup" | "/api/auth/signup" => RateLimitTier::SetupSignup,
        _ => RateLimitTier::None,
    }
}

/// The resolved caller identity used by the gate decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthCaller {
    /// No session cookie.
    Anonymous,
    /// Signed-in non-admin.
    User,
    /// Signed-in administrator.
    Admin,
}

/// Observed server state for a gate decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthContext {
    /// At least one account exists.
    pub configured: bool,
    /// The admin has enabled open registration.
    pub signup_enabled: bool,
}

/// Outcome of applying a route gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// The handler may run. Rate limiting is a separate injected check.
    Allow,
    /// The caller was refused before the handler ran.
    Deny {
        /// HTTP status the router must answer with.
        status: u16,
        /// Reason recorded by the Python route.
        reason: &'static str,
    },
}

impl GateDecision {
    /// The HTTP status a router must answer with for this decision.
    ///
    /// An allowed turn through the gate is a normal `200`; a denial carries
    /// the exact status recorded by the Python route.
    #[must_use]
    pub const fn to_string_status(self) -> u16 {
        match self {
            Self::Allow => 200,
            Self::Deny { status, .. } => status,
        }
    }
}

/// Apply one gate to one caller.
///
/// A delegated/bearer-only identity is passed as [`AuthCaller::Anonymous`] or
/// [`AuthCaller::User`] by the middleware, never as [`AuthCaller::Admin`], so
/// it can never inherit an admin gate.
#[must_use]
pub fn auth_gate_decision(
    gate: AuthGate,
    caller: AuthCaller,
    context: AuthContext,
) -> GateDecision {
    match gate {
        AuthGate::Public | AuthGate::RateLimited => GateDecision::Allow,
        AuthGate::SetupOnly => {
            if context.configured {
                GateDecision::Deny {
                    status: 400,
                    reason: "Already configured",
                }
            } else {
                GateDecision::Allow
            }
        }
        AuthGate::OpenSignup => {
            if !context.configured {
                GateDecision::Deny {
                    status: 400,
                    reason: "Run setup first",
                }
            } else if !context.signup_enabled {
                GateDecision::Deny {
                    status: 403,
                    reason: "Registration is disabled. Ask an admin for an account.",
                }
            } else {
                GateDecision::Allow
            }
        }
        AuthGate::SignedIn => match caller {
            AuthCaller::User | AuthCaller::Admin => GateDecision::Allow,
            AuthCaller::Anonymous => GateDecision::Deny {
                status: 401,
                reason: "Not authenticated",
            },
        },
        AuthGate::Admin => match caller {
            AuthCaller::Admin => GateDecision::Allow,
            AuthCaller::Anonymous => GateDecision::Deny {
                status: 401,
                reason: "Not authenticated",
            },
            AuthCaller::User => GateDecision::Deny {
                status: 403,
                reason: "Admin only",
            },
        },
    }
}

/// Find the pinned contract for a method and path.
#[must_use]
pub fn auth_route(verb: Verb, path: &str) -> Option<&'static AuthRouteContract> {
    AUTH_ROUTE_CONTRACTS
        .iter()
        .find(|contract| contract.verb == verb && contract.path == path)
}

/// Whether a known path is mounted under a different verb.
#[must_use]
pub fn auth_path_methods(path: &str) -> Vec<Verb> {
    AUTH_ROUTE_CONTRACTS
        .iter()
        .filter(|contract| contract.path == path)
        .map(|contract| contract.verb)
        .collect()
}

// ─── T4440 — shell exec/stream launch ──────────────────────────────────────

/// Python's `MAX_OUTPUT` (`routes/shell_routes.py:497`): decoded output is
/// sliced by characters, not bytes.
pub const MAX_SHELL_OUTPUT_CHARS: usize = 200_000;

/// Truncate decoded shell output at a Unicode scalar boundary.
#[must_use]
pub fn truncate_shell_output(text: &str) -> &str {
    text.char_indices()
        .nth(MAX_SHELL_OUTPUT_CHARS)
        .map_or(text, |(byte, _)| &text[..byte])
}

/// What a cancelled stream must do to its child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationPolicy {
    /// Kill and reap the child when the client disconnects or timeouts.
    KillOnDisconnect,
    /// Detached job outlives the browser; it stays tracked in the `JoinSet`.
    SurviveDisconnect,
}

/// An inert launch plan. It consumes the authorization proof, so a plan cannot
/// outlive a single gate check or be built without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellLaunchPlan {
    /// Trimmed command to hand to the runner.
    pub command: String,
    /// Effective timeout.
    pub timeout: CommandTimeout,
    /// Backend the runner must use.
    pub backend: StreamBackend,
    /// Cancellation contract for that backend.
    pub cancellation: CancellationPolicy,
    /// Cap applied to every decoded stdout/stderr chunk.
    pub output_cap_chars: usize,
}

impl ShellLaunchPlan {
    /// Build from an already authorised one-shot exec request.
    #[must_use]
    pub fn exec(auth: ShellAuthorization, request: &ShellRequest) -> Self {
        Self::from_plan(
            ShellPlan::exec_plan(auth, request),
            CancellationPolicy::KillOnDisconnect,
        )
    }

    /// Build from an already authorised stream request on this host.
    #[must_use]
    pub fn stream(auth: ShellAuthorization, os: HostOs, request: &ShellRequest) -> Self {
        let plan = ShellPlan::stream_plan(auth, os, request);
        let cancellation = match plan.backend {
            StreamBackend::Tmux | StreamBackend::WindowsDetached => {
                CancellationPolicy::SurviveDisconnect
            }
            StreamBackend::Pipe | StreamBackend::Pty => CancellationPolicy::KillOnDisconnect,
        };
        Self::from_plan(plan, cancellation)
    }

    fn from_plan(plan: ShellPlan, cancellation: CancellationPolicy) -> Self {
        Self {
            command: plan.command,
            timeout: plan.timeout,
            backend: plan.backend,
            cancellation,
            output_cap_chars: MAX_SHELL_OUTPUT_CHARS,
        }
    }
}

/// The two shell paths the web worker must mount.
pub const SHELL_ROUTE_CONTRACTS: [(&str, &str); 2] =
    [("POST", "/api/shell/exec"), ("POST", "/api/shell/stream")];

/// Number of shell route contracts; pinned so a new mounted path has to be
/// added to the table and not just to the router.
pub const SHELL_ROUTE_COUNT_CHECK: usize = 2;

/// Number of shell contracts in the table.
#[must_use]
pub const fn shell_exec_and_stream_contracts() -> usize {
    SHELL_ROUTE_CONTRACTS.len()
}

/// The two SSE frames a timed-out stream emits, in Python order.
///
/// The streamed command reports the timeout on stderr and exits with `-1`;
/// the one-shot exec returns the same values in its JSON body. No timer is
/// started here — the caller supplies the effective timeout.
#[must_use]
pub fn timeout_events_for(timeout_secs: u64) -> [SseEvent; 2] {
    [
        SseEvent::Stderr(format!("Command timed out after {timeout_secs}s")),
        SseEvent::ExitCode(-1),
    ]
}

// ─── T4444 — YouTube capability decisions ──────────────────────────────────

/// Hosts accepted by `extract_youtube_id` (`youtube_handler.py:68`).
pub const YOUTUBE_HOSTS: [&str; 4] = [
    "www.youtube.com",
    "youtube.com",
    "m.youtube.com",
    "music.youtube.com",
];

/// Path prefixes whose next segment is the video id.
pub const YOUTUBE_PATH_PREFIXES: [&str; 4] = ["/embed/", "/shorts/", "/live/", "/v/"];

/// `extract_transcript_async` text cap.
pub const TRANSCRIPT_TEXT_LIMIT: usize = 8000;
/// `format_transcript_for_context` timestamped-context cap before plain fallback.
pub const TIMESTAMPED_CONTEXT_LIMIT: usize = 12000;
/// `fetch_youtube_comments` default cap.
pub const DEFAULT_MAX_COMMENTS: usize = 25;
/// `format_comments_for_context` cap.
pub const COMMENTS_CONTEXT_LIMIT: usize = 4000;

/// What one `YouTube` behaviour is allowed to do in this build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityStatus {
    /// Ported as a pure decision in this crate.
    Ported,
    /// Not available: the reason is recorded, never presented as working (N2).
    Disabled {
        /// HTTP status a route advertising this capability must answer with.
        status: u16,
        /// Why no Rust backend exists (F341 / D11).
        reason: &'static str,
    },
}

/// One `YouTube` capability decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YouTubeCapabilityDecision {
    /// Stable name used by the register.
    pub name: &'static str,
    /// Whether the capability is usable.
    pub status: CapabilityStatus,
}

/// Six decisions covering the whole Python handler.
///
/// The two network/process halves stay disabled: this crate cannot add
/// `youtube-transcript-api`'s Python runtime or spawn `yt-dlp` (D11), and
/// advertising them would be fake completeness.
pub const YOUTUBE_CAPABILITIES: [YouTubeCapabilityDecision; 6] = [
    YouTubeCapabilityDecision {
        name: "is_youtube_url",
        status: CapabilityStatus::Ported,
    },
    YouTubeCapabilityDecision {
        name: "extract_youtube_id",
        status: CapabilityStatus::Ported,
    },
    YouTubeCapabilityDecision {
        name: "transcript_formatting",
        status: CapabilityStatus::Ported,
    },
    YouTubeCapabilityDecision {
        name: "comments_formatting",
        status: CapabilityStatus::Ported,
    },
    YouTubeCapabilityDecision {
        name: "transcript_fetch",
        status: CapabilityStatus::Disabled {
            status: 501,
            reason: "youtube-transcript-api is a Python runtime dependency; no Rust API client is declared (F341)",
        },
    },
    YouTubeCapabilityDecision {
        name: "comment_fetch",
        status: CapabilityStatus::Disabled {
            status: 501,
            reason: "yt-dlp is a subprocess and needs spawn_blocking plus an explicit dependency decision (D11, F341)",
        },
    },
];

/// Look up a capability decision by name.
#[must_use]
pub fn youtube_capability(name: &str) -> Option<&'static YouTubeCapabilityDecision> {
    YOUTUBE_CAPABILITIES
        .iter()
        .find(|decision| decision.name == name)
}

/// Whether a capability is explicitly disabled rather than usable.
#[must_use]
pub const fn capability_is_disabled(decision: &YouTubeCapabilityDecision) -> bool {
    matches!(decision.status, CapabilityStatus::Disabled { .. })
}

/// Python's permissive substring test (`youtube_handler.py:61`).
#[must_use]
pub fn is_youtube_url(url: &str) -> bool {
    url.contains("youtube.com") || url.contains("youtu.be")
}

/// Percent-decode one query component, mapping `+` to a space as `parse_qs`
/// does.
fn query_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(value.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &value[index + 1..index + 3];
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(b'%');
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    // Percent escapes are UTF-8 octets: `%C3%A9` is one scalar, not two.
    String::from_utf8_lossy(&out).into_owned()
}

/// Split an absolute URL into lowercase host, path and raw query.
fn split_url(url: &str) -> Option<(String, String, String)> {
    let (_, after_scheme) = url.split_once("://")?;
    let authority_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let remainder = &after_scheme[authority_end..];
    let path = remainder.split(['?', '#']).next().unwrap_or("").to_owned();
    let query = remainder
        .split_once('?')
        .map_or("", |(_, query)| query.split('#').next().unwrap_or(""))
        .to_owned();
    let host_port = authority.rsplit('@').next().unwrap_or(authority);
    let host = host_port
        .split(':')
        .next()
        .unwrap_or(host_port)
        .to_lowercase();
    Some((host, path, query))
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (query_decode(name) == key).then(|| query_decode(value))
    })
}

/// Extract a video id from the URL shapes the Python handler accepts.
#[must_use]
pub fn extract_youtube_id(url: &str) -> Option<String> {
    let (host, path, query) = split_url(url)?;
    if YOUTUBE_HOSTS.contains(&host.as_str()) {
        if path == "/watch" {
            return query_value(&query, "v").filter(|id| !id.is_empty());
        }
        for prefix in YOUTUBE_PATH_PREFIXES {
            if let Some(rest) = path.strip_prefix(prefix) {
                let id = rest.split('/').next().unwrap_or("");
                if !id.is_empty() {
                    return Some(id.to_owned());
                }
            }
        }
    } else if host == "youtu.be" {
        let id = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if !id.is_empty() {
            return Some(id.to_owned());
        }
    }
    None
}

/// One timestamped transcript segment supplied by an injected provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptSegment<'a> {
    /// `MM:SS` label.
    pub timestamp: &'a str,
    /// Trimmed segment text.
    pub text: &'a str,
}

/// The injected result of a transcript fetch attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptData<'a> {
    /// Whether the provider succeeded.
    pub success: bool,
    /// Error text on failure.
    pub error: Option<&'a str>,
    /// Video title from the provider, if any.
    pub title: &'a str,
    /// Channel name from the provider, if any.
    pub channel: &'a str,
    /// Full joined transcript text.
    pub transcript: &'a str,
    /// Extracted video id.
    pub video_id: &'a str,
    /// Language label.
    pub language: &'a str,
    /// Whether the captions were auto-generated.
    pub is_generated: bool,
    /// Timestamped segments, if the provider supplied them.
    pub segments: &'a [TranscriptSegment<'a>],
}

/// Truncate a joined transcript to 8000 Unicode scalar values.
#[must_use]
pub fn truncate_transcript(text: &str) -> String {
    text.chars().take(TRANSCRIPT_TEXT_LIMIT).collect()
}

/// Whether a timestamped transcript block must be replaced by the plain text.
///
/// Python compares `len(ctx) > 12000` *after* assembling the timestamped
/// block. The caller injects that measured length; the boundary is strict, so
/// exactly 12000 characters keep the timestamps.
#[must_use]
pub const fn transcript_context_falls_back_to_plain_text(context_len: usize) -> bool {
    context_len > TIMESTAMPED_CONTEXT_LIMIT
}

/// Format transcript data for LLM context, including the plain-text fallback
/// when the timestamped block would exceed 12000 characters.
#[must_use]
pub fn format_transcript_context(data: &TranscriptData<'_>, url: &str) -> String {
    if !data.success {
        let mut header = String::new();
        if !data.title.is_empty() {
            let _ = write!(header, " \"{}\"", data.title);
            if !data.channel.is_empty() {
                let _ = write!(header, " by {}", data.channel);
            }
        }
        return format!(
            "\n[YouTube Video{header}: Transcript unavailable ({}). Use the comments below if available, do NOT web search for this video.]",
            data.error.unwrap_or("Unknown error")
        );
    }

    let mut context = String::from("\n[YOUTUBE VIDEO TRANSCRIPT]\n");
    if !data.title.is_empty() {
        let _ = writeln!(context, "Title: {}", data.title);
    }
    if !data.channel.is_empty() {
        let _ = writeln!(context, "Channel: {}", data.channel);
    }
    let _ = writeln!(context, "Video ID: {}", data.video_id);
    let _ = writeln!(context, "Language: {}", data.language);
    let source = if data.is_generated {
        "Auto-generated"
    } else {
        "Manual"
    };
    let _ = writeln!(context, "Source: {source}");
    let _ = write!(context, "URL: {url}\n\n");
    if data.segments.is_empty() {
        context.push_str("Transcript:\n");
        context.push_str(data.transcript);
    } else {
        context.push_str("Timestamped Transcript:\n");
        for segment in data.segments {
            let _ = writeln!(context, "[{}] {}", segment.timestamp, segment.text);
        }
        if transcript_context_falls_back_to_plain_text(context.chars().count()) {
            let keep = context
                .find("Timestamped Transcript:\n")
                .unwrap_or(context.len());
            context.truncate(keep);
            context.push_str("Transcript:\n");
            context.push_str(data.transcript);
        }
    }
    context.push_str("\n[END TRANSCRIPT]\n");
    context
}

/// One comment supplied by an injected provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct YouTubeComment<'a> {
    /// Display name.
    pub author: &'a str,
    /// Trimmed comment body.
    pub text: &'a str,
    /// Like count; zero omits the suffix.
    pub likes: u64,
}

/// Format comments for LLM context, with the 4000-character cap.
#[must_use]
pub fn format_comments_context(comments: &[YouTubeComment<'_>], url: &str) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut context = format!(
        "\n[YOUTUBE VIDEO COMMENTS — Top {} by popularity]\nURL: {url}\n\n",
        comments.len()
    );
    for (index, comment) in comments.iter().enumerate() {
        let likes = if comment.likes == 0 {
            String::new()
        } else {
            format!(" [{} likes]", comment.likes)
        };
        let _ = write!(
            context,
            "{}. @{}{}: {}\n\n",
            index + 1,
            comment.author,
            likes,
            comment.text
        );
    }
    if context.chars().count() > COMMENTS_CONTEXT_LIMIT {
        let byte_end = context
            .char_indices()
            .nth(COMMENTS_CONTEXT_LIMIT)
            .map_or(context.len(), |(byte, _)| byte);
        context.truncate(byte_end);
        context.push_str("\n[Comments truncated]\n");
    }
    context.push_str("[END COMMENTS]\n");
    context
}

// ─── T4449 — lifecycle and cancellation ordering ───────────────────────────

/// Lifetime of one tracked task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopKind {
    /// Runs until cancelled (`bg_monitor`, keepalive, sweeps).
    LongLived,
    /// A bounded task that finishes on its own (warmups, MCP connect).
    OneShot,
    /// Spawned per event; must still be tracked until it completes.
    EventDriven,
}

/// How a second start request is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartPolicy {
    /// Return the existing handle instead of spawning a duplicate.
    Idempotent,
    /// Every call creates a fresh tracked task.
    Fresh,
}

/// One startup/background task and its lifecycle contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LifecycleDecision {
    /// Stable name from `app.py` / `bg_monitor.py` / `event_bus.py`.
    pub name: &'static str,
    /// Lifetime class.
    pub kind: LoopKind,
    /// Duplicate-start behaviour.
    pub start: StartPolicy,
    /// Must be owned by a `JoinSet` (never fire-and-forget).
    pub tracked: bool,
    /// Higher phases are cancelled later; ties break by name.
    pub cancel_phase: u8,
}

/// All tasks wired at startup or spawned by events.
///
/// Phase 0 stops new event work, phase 1 cancels monitors and long-lived
/// loops, phase 2 cancels one-shot startup work, phase 3 awaits the `JoinSet`.
/// Python's `event_bus.fire_event` and the foreground stopper use untracked
/// `asyncio.create_task`; the `tracked: true` entries are an explicit refusal
/// to reproduce that GC hazard (AGENTS.md §6).
pub const LIFECYCLE_DECISIONS: [LifecycleDecision; 12] = [
    LifecycleDecision {
        name: "event_bus.dispatch",
        kind: LoopKind::EventDriven,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 0,
    },
    LifecycleDecision {
        name: "foreground.stop_background",
        kind: LoopKind::EventDriven,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 0,
    },
    LifecycleDecision {
        name: "bg_monitor.loop",
        kind: LoopKind::LongLived,
        start: StartPolicy::Idempotent,
        tracked: true,
        cancel_phase: 1,
    },
    LifecycleDecision {
        name: "upload_cleanup",
        kind: LoopKind::OneShot,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 2,
    },
    LifecycleDecision {
        name: "mcp_connections",
        kind: LoopKind::OneShot,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 2,
    },
    LifecycleDecision {
        name: "warmup_tool_index",
        kind: LoopKind::OneShot,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 2,
    },
    LifecycleDecision {
        name: "warmup_endpoints",
        kind: LoopKind::OneShot,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 2,
    },
    LifecycleDecision {
        name: "keepalive_loop",
        kind: LoopKind::LongLived,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 1,
    },
    LifecycleDecision {
        name: "null_owner_sweep_loop",
        kind: LoopKind::LongLived,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 1,
    },
    LifecycleDecision {
        name: "skill_audit_nightly_loop",
        kind: LoopKind::LongLived,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 1,
    },
    LifecycleDecision {
        name: "cookbook_serve_lifecycle_loop",
        kind: LoopKind::LongLived,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 1,
    },
    LifecycleDecision {
        name: "webhook_manager.loop",
        kind: LoopKind::EventDriven,
        start: StartPolicy::Fresh,
        tracked: true,
        cancel_phase: 0,
    },
];

/// A deterministic shutdown step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ShutdownStep {
    /// Stop accepting new event dispatches before cancelling workers.
    StopEventDispatch,
    /// Cancel every tracked token, event producers first.
    CancelTrackedTasks,
    /// Await the `JoinSet` with a bounded timeout; handle `JoinError`.
    AwaitJoinSet,
    /// Drain `bg_jobs.pending_followups()` (mark success or leave for retry).
    DrainFollowUps,
    /// Only now close the store and drop the cancellation token.
    CloseStore,
}

/// Number of shutdown steps; pinned so adding a step updates the test too.
pub const SHUTDOWN_STEP_COUNT_CHECK: usize = 5;

/// The exact shutdown order, independent of any wall clock.
#[must_use]
pub fn shutdown_plan() -> [ShutdownStep; 5] {
    [
        ShutdownStep::StopEventDispatch,
        ShutdownStep::CancelTrackedTasks,
        ShutdownStep::AwaitJoinSet,
        ShutdownStep::DrainFollowUps,
        ShutdownStep::CloseStore,
    ]
}

/// Look up a lifecycle decision by its stable name.
#[must_use]
pub fn lifecycle_decision(name: &str) -> Option<&'static LifecycleDecision> {
    LIFECYCLE_DECISIONS
        .iter()
        .find(|decision| decision.name == name)
}

/// Order active tasks by cancellation phase, then by name for a stable tie.
///
/// Unknown names are dropped: a caller cannot inject an untracked task into
/// the shutdown contract by passing an arbitrary string.
#[must_use]
pub fn cancellation_order(active: &[&str]) -> Vec<&'static str> {
    let mut selected: Vec<&'static LifecycleDecision> = active
        .iter()
        .filter_map(|name| lifecycle_decision(name))
        .collect();
    selected.sort_by(|left, right| {
        left.cancel_phase
            .cmp(&right.cancel_phase)
            .then_with(|| left.name.cmp(right.name))
    });
    selected.into_iter().map(|decision| decision.name).collect()
}

// ─── T4475 — per-family real-router test plan (decisions only) ──────────────

/// A route family in the shipped router table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteFamily {
    /// `/api/auth*`.
    Auth,
    /// `/api/sessions*`.
    Sessions,
    /// `/api/chat*`.
    Chat,
    /// `/api/calendar*`.
    Calendar,
    /// `/api/email*`.
    Email,
    /// `/api/search*`.
    Search,
    /// `/api/tasks*`.
    Tasks,
    /// `/api/skills*`.
    Skills,
    /// settings/prefs/presets/workspace.
    Settings,
    /// `/api/integrations*`, MCP and companion.
    Integrations,
    /// `/api/webhooks*`.
    Webhooks,
    /// `/api/shell*`.
    Shell,
    /// documents/uploads/gallery.
    Documents,
    /// hwfit, diagnostics, embeddings, speech, system.
    System,
}

/// A concrete assertion a real-router test must make for a family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouterAssertion {
    /// `ServiceExt::oneshot` on the real router proves the route is mounted.
    RouteMounted,
    /// Anonymous/non-admin/admin requests answer the pinned statuses.
    GateMatrix,
    /// The SSE frame sequence is byte-exact.
    SseFrames,
    /// The handler delegates to the pinned decision table without reshaping.
    DecisionParity,
}

/// The test plan for one family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteFamilyPlan {
    /// Family under test.
    pub family: RouteFamily,
    /// Decision table the test compares against.
    pub contract: &'static str,
    /// Integration-test target the web worker owns.
    pub test_target: &'static str,
    /// Assertions that must all be present.
    pub assertions: &'static [RouterAssertion],
}

/// The 14-family plan. This is data only: no `axum` route is mounted here and
/// no test target is created in this crate (the web worker owns them).
pub const ROUTE_FAMILY_TEST_PLAN: [RouteFamilyPlan; 14] = [
    RouteFamilyPlan {
        family: RouteFamily::Auth,
        contract: "final_ops::AUTH_ROUTE_CONTRACTS",
        test_target: "web/tests/auth_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::GateMatrix,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Sessions,
        contract: "web::session_routes",
        test_target: "web/tests/session_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::Chat,
        contract: "web::chat_routes",
        test_target: "web/tests/api_v1_chat.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::GateMatrix,
            RouterAssertion::SseFrames,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Calendar,
        contract: "email_more::CALENDAR_ROUTE_CONTRACTS",
        test_target: "web/tests/calendar_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::GateMatrix,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Email,
        contract: "email_more::EMAIL_ROUTE_CONTRACTS",
        test_target: "web/tests/email_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::GateMatrix,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Search,
        contract: "ops_extra::SEARCH_ROUTE_CONTRACTS",
        test_target: "web/tests/search_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Tasks,
        contract: "task_more::TASK_ROUTE_CONTRACTS",
        test_target: "web/tests/task_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::Skills,
        contract: "commands::SKILL_ROUTE_CONTRACTS",
        test_target: "web/tests/skill_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::Settings,
        contract: "settings_policy::SETTINGS_ROUTE_CONTRACTS",
        test_target: "web/tests/settings_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::Integrations,
        contract: "api_more::INTEGRATION_ROUTE_CONTRACTS",
        test_target: "web/tests/integration_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::Webhooks,
        contract: "api_more::WEBHOOK_ROUTES",
        test_target: "web/tests/webhook_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Shell,
        contract: "final_ops::SHELL_ROUTE_CONTRACTS",
        test_target: "web/tests/shell_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::GateMatrix,
            RouterAssertion::DecisionParity,
        ],
    },
    RouteFamilyPlan {
        family: RouteFamily::Documents,
        contract: "document_policy::DOCUMENT_ROUTE_CONTRACTS",
        test_target: "web/tests/document_routes.rs",
        assertions: &[RouterAssertion::RouteMounted, RouterAssertion::GateMatrix],
    },
    RouteFamilyPlan {
        family: RouteFamily::System,
        contract: "tail_ops::DIAGNOSTICS_ROUTES",
        test_target: "web/tests/system_routes.rs",
        assertions: &[
            RouterAssertion::RouteMounted,
            RouterAssertion::DecisionParity,
        ],
    },
];

/// Look up a family's plan.
#[must_use]
pub fn route_family_plan(family: RouteFamily) -> Option<&'static RouteFamilyPlan> {
    ROUTE_FAMILY_TEST_PLAN
        .iter()
        .find(|plan| plan.family == family)
}
