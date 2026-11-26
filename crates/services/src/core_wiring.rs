//! Pure Phase 24 core-wiring decisions (T4300–T4313).
//!
//! This module is the *decision layer* for the remaining wiring tasks. It
//! models the choices a production caller must make — which transport is
//! installed, which routes exist, which guards apply, which defaults are
//! seeded, which audit behaviours are ported — without performing any of the
//! side effects: no HTTP, no socket, no process, no clock, no filesystem and
//! no route is mounted. `odysseus-services` cannot import `axum`, so the route
//! surface is data that `odysseus-web` must consume; a stub presented as a
//! mounted route would be a fake completeness (N2).
//!
//! Every public decision is covered by a test in
//! `crates/services/tests/core_wiring.rs` that would fail if the decision were
//! replaced by an always-ok stub. Python sources are cited at each section.

#![deny(missing_docs)]

use std::{
    collections::BTreeSet,
    fmt::{Display, Formatter},
};

// ═══════════════════════════════════════════════════════════════════════════
// T4300 — Outbound::production transport + CallContext assembly
// ═══════════════════════════════════════════════════════════════════════════

/// Which HTTP transport a production `Outbound` installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboundTransport {
    /// The failing transport — the current, unfinished production default.
    Unavailable,
    /// The real `HttpTransport` that T4300 must install.
    Http,
}

/// The transport decision for `Outbound::production()`.
///
/// The provider chat seam is already real (`provider_transport()` in
/// `crates/web/src/routes/mod.rs`); this is the *separate* `Outbound` seam,
/// whose production default still fails every call.
#[must_use]
pub const fn production_outbound_transport() -> OutboundTransport {
    OutboundTransport::Http
}

/// Whether a transport is usable by a capability probe or model discovery.
#[must_use]
pub const fn transport_is_usable(transport: OutboundTransport) -> bool {
    matches!(transport, OutboundTransport::Http)
}

/// The collaborators a real `CallContext` must carry for a chat call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallContextAssembly {
    /// Whether the dead-host cooldown is attached.
    pub cooldown: bool,
    /// Whether the response cache is attached.
    pub cache: bool,
    /// The backoff the call uses.
    pub backoff: CallBackoff,
}

/// The backoff selected for a production call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallBackoff {
    /// The blocking `ThreadBackoff` — correct in `spawn_blocking`, not on the runtime.
    Thread,
    /// A no-wait backoff, used only by tests.
    Immediate,
}

/// The `CallContext` a production chat route must pass to `llm_call_with`.
///
/// `CallContext::default()` carries neither cooldown nor cache, so a chat call
/// that uses it silently skips both Python behaviours.
#[must_use]
pub const fn production_call_context() -> CallContextAssembly {
    CallContextAssembly {
        cooldown: true,
        cache: true,
        backoff: CallBackoff::Thread,
    }
}

/// The context of the current call site, before the fix.
#[must_use]
pub const fn legacy_call_context() -> CallContextAssembly {
    CallContextAssembly {
        cooldown: false,
        cache: false,
        backoff: CallBackoff::Thread,
    }
}

/// Whether an assembled context actually changes behaviour from the default.
#[must_use]
pub const fn context_is_wired(context: CallContextAssembly) -> bool {
    context.cooldown && context.cache
}

// ═══════════════════════════════════════════════════════════════════════════
// T4301 — chat stream route contracts and SSE framing
// ═══════════════════════════════════════════════════════════════════════════

/// The five chat-stream endpoints Python exposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRouteKind {
    /// Start a streaming turn.
    Stream,
    /// Reconnect to a detached run.
    Resume,
    /// Cancel a detached run.
    Stop,
    /// Ask whether a session's stream is active.
    Status,
    /// Rewrite the last assistant message.
    Rewrite,
}

/// The HTTP method a chat route answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMethod {
    /// `GET`.
    Get,
    /// `POST`.
    Post,
}

impl RouteMethod {
    /// The uppercase wire token.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// One chat-stream route contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatRouteContract {
    /// Which endpoint this is.
    pub kind: ChatRouteKind,
    /// Its method.
    pub method: RouteMethod,
    /// Its path template.
    pub path: &'static str,
    /// Whether the body is an SSE stream.
    pub sse: bool,
    /// Whether the path carries an explicit run/session id.
    pub explicit_id: bool,
}

/// The closed set of chat-stream routes.
///
/// Paths follow `crates/agent/src/loop_decisions.rs:754-760`. Python's rewrite
/// route is `/api/rewrite`; the contract table uses the explicit
/// `/api/chat/rewrite` name from the task and records the alias separately.
pub const CHAT_ROUTE_CONTRACTS: [ChatRouteContract; 5] = [
    ChatRouteContract {
        kind: ChatRouteKind::Stream,
        method: RouteMethod::Post,
        path: "/api/chat/stream",
        sse: true,
        explicit_id: false,
    },
    ChatRouteContract {
        kind: ChatRouteKind::Resume,
        method: RouteMethod::Get,
        path: "/api/chat/resume/{session_id}",
        sse: true,
        explicit_id: true,
    },
    ChatRouteContract {
        kind: ChatRouteKind::Stop,
        method: RouteMethod::Post,
        path: "/api/chat/stop/{session_id}",
        sse: false,
        explicit_id: true,
    },
    ChatRouteContract {
        kind: ChatRouteKind::Status,
        method: RouteMethod::Get,
        path: "/api/chat/stream_status/{session_id}",
        sse: false,
        explicit_id: true,
    },
    ChatRouteContract {
        kind: ChatRouteKind::Rewrite,
        method: RouteMethod::Post,
        path: "/api/chat/rewrite",
        sse: false,
        explicit_id: false,
    },
];

/// Python's rewrite path alias.
pub const REWRITE_PATH_ALIAS: &str = "/api/rewrite";

/// Look up a chat route by its exact path template.
#[must_use]
pub fn chat_route(path: &str) -> Option<&'static ChatRouteContract> {
    CHAT_ROUTE_CONTRACTS.iter().find(|route| route.path == path)
}

/// The SSE wire framing carried by `odysseus-domain::events::StreamEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseFrameKind {
    /// A plain `data: <json>` event.
    Payload,
    /// A named event such as `skill_saved` or `probe_start`.
    Named(&'static str),
    /// The terminal error event.
    Error,
    /// The end-of-stream sentinel.
    Done,
}

/// Render one SSE frame, exactly as `StreamEvent::as_sse` does.
#[must_use]
pub fn sse_frame(kind: SseFrameKind, data: &str) -> String {
    match kind {
        SseFrameKind::Payload => format!("data: {data}\n\n"),
        SseFrameKind::Named(name) => format!("event: {name}\ndata: {data}\n\n"),
        SseFrameKind::Error => format!("event: error\ndata: {data}\n\n"),
        SseFrameKind::Done => "data: [DONE]\n\n".to_owned(),
    }
}

/// Whether resume/stop may fall back to the newest run when no id is given.
#[must_use]
pub const fn resume_stop_requires_explicit_id() -> bool {
    true
}

// ═══════════════════════════════════════════════════════════════════════════
// T4302 — agent/tools dependencies and real tool registration
// ═══════════════════════════════════════════════════════════════════════════

/// A built-in server id bound to a native `Tool` implementation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeToolBinding {
    /// The built-in server id.
    pub server_id: &'static str,
    /// The canonical tool name in `ToolRegistry`.
    pub tool_name: &'static str,
    /// The handler implementation that must be registered.
    pub handler: &'static str,
}

/// The five native tools that have a Rust backend.
///
/// `image_gen` is deliberately absent: no Rust backend exists, so advertising
/// it would be a stub (T1809). `ToolRegistry::default` currently registers
/// zero of these.
pub const NATIVE_TOOL_BINDINGS: [NativeToolBinding; 5] = [
    NativeToolBinding {
        server_id: "bash",
        tool_name: "bash",
        handler: "odysseus_tools::shell::BashTool",
    },
    NativeToolBinding {
        server_id: "python",
        tool_name: "python",
        handler: "odysseus_tools::python::PythonTool",
    },
    NativeToolBinding {
        server_id: "filesystem",
        tool_name: "read_file",
        handler: "odysseus_tools::filesystem::ReadFileTool",
    },
    NativeToolBinding {
        server_id: "web_search",
        tool_name: "web_search",
        handler: "odysseus_tools::web::WebSearchTool",
    },
    NativeToolBinding {
        server_id: "web_fetch",
        tool_name: "web_fetch",
        handler: "odysseus_tools::web::WebFetchTool",
    },
];

/// The native binding for a built-in server id, if one exists.
#[must_use]
pub fn native_binding(server_id: &str) -> Option<&'static NativeToolBinding> {
    NATIVE_TOOL_BINDINGS
        .iter()
        .find(|binding| binding.server_id == server_id)
}

/// Outcome of planning one tool registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationOutcome {
    /// A new name→handler binding was added.
    Registered,
    /// The name was already bound: a duplicate registration was detected.
    Duplicate,
}

/// A duplicate-free registration plan for the five native tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRegistrationPlan {
    /// Names registered in insertion order.
    pub registered: Vec<&'static str>,
    /// Names that collided with an earlier binding.
    pub duplicates: Vec<&'static str>,
}

/// Plan registration of native tools, detecting duplicate names.
///
/// This is a pure decision: the caller still has to construct the concrete
/// `Box<dyn Tool>` values and register them in the real registry.
#[must_use]
pub fn plan_native_registrations(server_ids: &[&str]) -> ToolRegistrationPlan {
    let mut seen = BTreeSet::new();
    let mut plan = ToolRegistrationPlan {
        registered: Vec::new(),
        duplicates: Vec::new(),
    };
    for id in server_ids {
        if let Some(binding) = native_binding(id) {
            if seen.insert(binding.tool_name) {
                plan.registered.push(binding.tool_name);
            } else {
                plan.duplicates.push(binding.tool_name);
            }
        }
    }
    plan
}

/// Decide one registration against an already-occupied name set.
#[must_use]
pub fn registration_outcome(
    occupied: &BTreeSet<&'static str>,
    name: &'static str,
) -> RegistrationOutcome {
    if occupied.contains(name) {
        RegistrationOutcome::Duplicate
    } else {
        RegistrationOutcome::Registered
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// T4303 — page routes for every app.py:892-949 path
// ═══════════════════════════════════════════════════════════════════════════

/// What a page route serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageKind {
    /// The single-page app shell (`static/index.html`).
    Spa,
    /// A standalone bundled HTML file.
    StaticHtml,
    /// The login surface.
    Login,
    /// A JSON version response, not an HTML page.
    Json,
}

/// One page route from `app.py:892-949`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageRoute {
    /// The exact path.
    pub path: &'static str,
    /// What it serves.
    pub kind: PageKind,
}

/// The closed page table: every path is served, so no deep link 404s.
pub const PAGE_ROUTES: [PageRoute; 12] = [
    PageRoute {
        path: "/",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/notes",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/calendar",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/cookbook",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/email",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/memory",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/gallery",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/tasks",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/library",
        kind: PageKind::Spa,
    },
    PageRoute {
        path: "/backgrounds",
        kind: PageKind::StaticHtml,
    },
    PageRoute {
        path: "/login",
        kind: PageKind::Login,
    },
    PageRoute {
        path: "/api/version",
        kind: PageKind::Json,
    },
];

/// Resolve a deep link to a page, or `None` if it would fall through to 404.
#[must_use]
pub fn page_route(path: &str) -> Option<&'static PageRoute> {
    PAGE_ROUTES.iter().find(|route| route.path == path)
}

/// What the login route does for a given `AUTH_ENABLED` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginRouteOutcome {
    /// Serve `static/login.html`.
    ServeLogin,
    /// Redirect to `/` with a 302 when auth is disabled.
    RedirectRoot,
}

/// Decide the `/login` response.
#[must_use]
pub const fn login_route_outcome(auth_enabled: bool) -> LoginRouteOutcome {
    if auth_enabled {
        LoginRouteOutcome::ServeLogin
    } else {
        LoginRouteOutcome::RedirectRoot
    }
}

/// What to do with the boot overlay at hydration time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BootLoaderAction {
    /// The shell is not hydrated yet; the overlay stays.
    KeepWaiting,
    /// Hydration finished but the stop hook is missing: make it inert.
    MakeInert,
    /// Call `__odysseusLoaderWaveStop()` and remove `#app-loader` now.
    StopAndRemove,
}

/// The boot loader must be stopped at hydration, never after a ~5.3 s timer.
#[must_use]
pub const fn boot_loader_action(hydrated: bool, stop_hook_available: bool) -> BootLoaderAction {
    if !hydrated {
        BootLoaderAction::KeepWaiting
    } else if stop_hook_available {
        BootLoaderAction::StopAndRemove
    } else {
        BootLoaderAction::MakeInert
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// T4304 — shell widget order and the 12 persistence keys
// ═══════════════════════════════════════════════════════════════════════════

/// The mandated wiring order for shell widgets.
///
/// `F008` and `F009` are wired together as one step, so the order has seven
/// entries.
pub const WIDGET_WIRE_ORDER: [&str; 7] = ["F003", "F007", "F006", "F004", "F008", "F009", "F005"];

/// Position of a widget in the wiring order.
#[must_use]
pub fn widget_position(id: &str) -> Option<usize> {
    WIDGET_WIRE_ORDER.iter().position(|widget| *widget == id)
}

/// The 12 persistence keys the re-audit found missing from the docs.
///
/// Template entries carry their Python placeholder verbatim. The prefetch
/// entry groups the two literal keys pinned by [`PREFETCH_PERSISTENCE_KEYS`].
pub const PERSISTENCE_KEYS: [&str; 12] = [
    "sidebar-side",
    "odysseus-auth-user",
    "odysseus-last-user",
    "odysseus-default-chat-cache",
    "odysseus-custom-themes",
    "odysseus.mobileDockState.v1",
    "odysseus-modal-remembered-dock-<id>",
    "odysseus-edge-dock-width:<side>:<id>",
    "odysseus-email-doc-split-width",
    "odysseus-settings-sidebar-width",
    "odysseus-settings-sidebar-collapsed",
    "ody-prefetch-sessions/ody-prefetch-features",
];

/// The two literal `sessionStorage` keys behind the prefetch entry.
pub const PREFETCH_PERSISTENCE_KEYS: [&str; 2] = ["ody-prefetch-sessions", "ody-prefetch-features"];

/// Whether a key is one of the 12 pinned persistence keys.
#[must_use]
pub fn is_pinned_persistence_key(key: &str) -> bool {
    PERSISTENCE_KEYS.contains(&key) || PREFETCH_PERSISTENCE_KEYS.contains(&key)
}

/// Python wraps every `localStorage`/`sessionStorage` write in try/catch; the
/// typed accessor must absorb a failure rather than panic.
#[must_use]
pub const fn storage_write_is_best_effort() -> bool {
    true
}

// ═══════════════════════════════════════════════════════════════════════════
// T4305 — document, editor-draft, upload, gallery and image proxy routes
// ═══════════════════════════════════════════════════════════════════════════

/// The resource route families T4305 must wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceFamily {
    /// Documents and editor drafts.
    Document,
    /// Uploaded files and vision.
    Upload,
    /// Gallery images, albums and tags.
    Gallery,
    /// The four live image-proxy endpoints.
    ImageProxy,
}

/// One resource route contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceRoute {
    /// Method.
    pub method: RouteMethod,
    /// Path template.
    pub path: &'static str,
    /// Family.
    pub family: ResourceFamily,
}

/// A representative closed set of the routes T4305 must wire.
pub const RESOURCE_ROUTES: [ResourceRoute; 12] = [
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/documents/library",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/document/{doc_id}",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Post,
        path: "/api/document",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/document/{doc_id}/export-pdf",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/editor-drafts",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Post,
        path: "/api/editor-drafts",
        family: ResourceFamily::Document,
    },
    ResourceRoute {
        method: RouteMethod::Post,
        path: "/api/upload",
        family: ResourceFamily::Upload,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/upload/{file_id}",
        family: ResourceFamily::Upload,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/gallery/library",
        family: ResourceFamily::Gallery,
    },
    ResourceRoute {
        method: RouteMethod::Post,
        path: "/api/gallery/upload",
        family: ResourceFamily::Gallery,
    },
    ResourceRoute {
        method: RouteMethod::Get,
        path: "/api/gallery/{image_id}",
        family: ResourceFamily::Gallery,
    },
    ResourceRoute {
        method: RouteMethod::Post,
        path: "/api/gallery/{image_id}/favorite",
        family: ResourceFamily::Gallery,
    },
];

/// The four live image-proxy endpoints, each resolving a visible image
/// endpoint (`gallery_routes.py:577,621,1283,1548`).
pub const LIVE_IMAGE_PROXY_ENDPOINTS: [&str; 4] = [
    "/api/gallery/ai-upscale",
    "/api/gallery/style-transfer",
    "/api/image/inpaint",
    "/api/image/harmonize",
];

/// `ai-upscale` (G1) is one of the four and must not be dropped.
pub const AI_UPSCALE_PATH: &str = "/api/gallery/ai-upscale";

/// An owner mismatch must answer 404, never 403 (`upload_routes.py:353`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerMismatchStatus {
    /// Not found — the invariant.
    NotFound,
    /// Forbidden — the wrong, leaky answer.
    Forbidden,
}

/// Decide the status for an owner mismatch on a stored file.
#[must_use]
pub const fn owner_mismatch_status() -> OwnerMismatchStatus {
    OwnerMismatchStatus::NotFound
}

/// Whether a client-supplied image endpoint base is admitted.
///
/// The base must resolve to an enabled, visible, *registered* image endpoint;
/// admins are not exempt.
#[must_use]
pub fn proxy_target_admitted(registered: bool, visible: bool, enabled: bool) -> bool {
    registered && visible && enabled
}

// ═══════════════════════════════════════════════════════════════════════════
// T4306 — memory/RAG/skill routes, migrate_vectors, owner and cosine
// ═══════════════════════════════════════════════════════════════════════════

/// Where an `Owner` for a memory/vector call comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerSource {
    /// `AuthContext::effective_user` — the correct source.
    EffectiveUser,
    /// The literal `"api"` — never an owner identity.
    ApiLiteral,
}

/// Decide the owner source for a memory/RAG/skill route.
#[must_use]
pub const fn memory_owner_source() -> OwnerSource {
    OwnerSource::EffectiveUser
}

/// The distance metric pinned by the golden set and Python's `hnsw:space`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorMetric {
    /// Cosine — the pinned value.
    Cosine,
    /// L2 — the defect the golden set caught.
    L2,
}

/// The metric a production `VectorConfig` must set explicitly.
#[must_use]
pub const fn pinned_vector_metric() -> VectorMetric {
    VectorMetric::Cosine
}

/// Decide whether a configured metric is admissible.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorMetricDecision {
    /// Accept the pinned cosine configuration.
    Accept,
    /// Refuse L2: thresholds calibrated on cosine are invalid.
    RefuseL2,
}

/// Validate a configured distance metric.
#[must_use]
pub const fn validate_vector_metric(metric: VectorMetric) -> VectorMetricDecision {
    match metric {
        VectorMetric::Cosine => VectorMetricDecision::Accept,
        VectorMetric::L2 => VectorMetricDecision::RefuseL2,
    }
}

/// The memory/RAG/skill route contracts T4306 must wire.
pub const MEMORY_ROUTE_PATHS: [&str; 6] = [
    "/api/memory",
    "/api/memory/add",
    "/api/rag/search",
    "/api/rag/import",
    "/api/skills",
    "/api/skills/save",
];

/// The startup vector migration that must be called.
pub const VECTOR_MIGRATION_NAME: &str = "migrate_vectors";

/// The golden-set replay fixture that must be exercised.
pub const VECTOR_REPLAY_FIXTURE: &str = "docs/baseline/vector_golden_set.json";

/// The full wiring decision for T4306.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryWiringDecision {
    /// Whether `migrate_vectors()` runs at startup.
    pub migrate_vectors: bool,
    /// The owner source.
    pub owner_source: OwnerSource,
    /// The pinned metric.
    pub metric: VectorMetric,
    /// Whether the golden set is replayed.
    pub replay_golden_set: bool,
}

/// The production T4306 wiring contract.
#[must_use]
pub const fn memory_wiring_decision() -> MemoryWiringDecision {
    MemoryWiringDecision {
        migrate_vectors: true,
        owner_source: OwnerSource::EffectiveUser,
        metric: VectorMetric::Cosine,
        replay_golden_set: true,
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// T4307 — search/research/notes/task/event-bus and the 11 defaults
// ═══════════════════════════════════════════════════════════════════════════

/// How a housekeeping default is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// Triggered by an event after a count.
    Event,
    /// Triggered by a cron expression.
    Cron,
}

/// One canonical housekeeping default from `task_scheduler.py:251-263`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HousekeepingDefault {
    /// The action key.
    pub action: &'static str,
    /// The display name.
    pub name: &'static str,
    /// How it is triggered.
    pub trigger: TriggerKind,
    /// Event or cron detail.
    pub trigger_detail: &'static str,
    /// Event count, or `0` for cron.
    pub trigger_count: u32,
    /// Whether the built-in is shipped paused.
    pub ship_paused: bool,
}

/// The five event-triggered defaults.
pub const EVENT_TRIGGERED_DEFAULTS: [HousekeepingDefault; 5] = [
    HousekeepingDefault {
        action: "tidy_sessions",
        name: "Chat Sessions Tidy",
        trigger: TriggerKind::Event,
        trigger_detail: "session_created",
        trigger_count: 5,
        ship_paused: false,
    },
    HousekeepingDefault {
        action: "tidy_documents",
        name: "Documents Tidy",
        trigger: TriggerKind::Event,
        trigger_detail: "document_created",
        trigger_count: 5,
        ship_paused: false,
    },
    HousekeepingDefault {
        action: "consolidate_memory",
        name: "Memory Tidy",
        trigger: TriggerKind::Event,
        trigger_detail: "memory_added",
        trigger_count: 5,
        ship_paused: false,
    },
    HousekeepingDefault {
        action: "tidy_research",
        name: "Research Tidy",
        trigger: TriggerKind::Event,
        trigger_detail: "research_completed",
        trigger_count: 5,
        ship_paused: false,
    },
    HousekeepingDefault {
        action: "audit_skills",
        name: "Skills Audit",
        trigger: TriggerKind::Event,
        trigger_detail: "skill_added",
        trigger_count: 5,
        ship_paused: false,
    },
];

/// The six cron defaults, all shipped paused.
pub const CRON_DEFAULTS: [HousekeepingDefault; 6] = [
    HousekeepingDefault {
        action: "summarize_emails",
        name: "Email (Summary)",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 */2 * * *",
        trigger_count: 0,
        ship_paused: true,
    },
    HousekeepingDefault {
        action: "draft_email_replies",
        name: "Email AI Auto Reply",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 */2 * * *",
        trigger_count: 0,
        ship_paused: true,
    },
    HousekeepingDefault {
        action: "email_auto_translate",
        name: "Email Auto Translate",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 */2 * * *",
        trigger_count: 0,
        ship_paused: true,
    },
    HousekeepingDefault {
        action: "extract_email_events",
        name: "Email Calendar Events",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 */1 * * *",
        trigger_count: 0,
        ship_paused: true,
    },
    HousekeepingDefault {
        action: "classify_events",
        name: "Calendar Classify Events",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 6,18 * * *",
        trigger_count: 0,
        ship_paused: true,
    },
    HousekeepingDefault {
        action: "check_email_urgency",
        name: "Email Tags",
        trigger: TriggerKind::Cron,
        trigger_detail: "0 * * * *",
        trigger_count: 0,
        ship_paused: true,
    },
];

/// The correct total: 11, not the stale "12".
pub const HOUSEKEEPING_DEFAULT_COUNT: usize = 11;

/// Actions retired from the housekeeping seed.
pub const RETIRED_HOUSEKEEPING_ACTIONS: [&str; 3] =
    ["tidy_calendar", "tidy_email_inbox", "mark_email_boundaries"];

/// Look up a default by action across both trigger families.
#[must_use]
pub fn housekeeping_default(action: &str) -> Option<&'static HousekeepingDefault> {
    EVENT_TRIGGERED_DEFAULTS
        .iter()
        .chain(CRON_DEFAULTS.iter())
        .find(|default| default.action == action)
}

/// The five event names the event bus must carry.
pub const EVENT_BUS_EVENTS: [&str; 5] = [
    "session_created",
    "document_created",
    "memory_added",
    "research_completed",
    "skill_added",
];

// ═══════════════════════════════════════════════════════════════════════════
// T4308 — calendar/email routes, spawn_blocking, prune and guards
// ═══════════════════════════════════════════════════════════════════════════

/// Operations that must run in `spawn_blocking` (D11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingOperation {
    /// SMTP send via `lettre`.
    SmtpSend,
    /// IMAP read via `async-imap`.
    ImapRead,
    /// MIME parse via `mailparse`.
    MimeParse,
    /// CalDAV network request.
    CalDavSync,
}

/// All listed operations are blocking and must be moved off the runtime.
#[must_use]
pub const fn must_spawn_blocking(operation: BlockingOperation) -> bool {
    match operation {
        BlockingOperation::SmtpSend
        | BlockingOperation::ImapRead
        | BlockingOperation::MimeParse
        | BlockingOperation::CalDavSync => true,
    }
}

/// The 14 raw tables in `data/scheduled_emails.db`.
///
/// `email_accounts` is in `app.db` and is deliberately absent.
pub const SIDECAR_TABLES: [&str; 14] = [
    "scheduled_emails",
    "email_urgency_alerts",
    "email_calendar_extractions",
    "email_tags",
    "email_translations",
    "email_ai_replies",
    "email_summaries",
    "sender_signatures",
    "email_boundaries",
    "email_attachment_metadata_cache",
    "email_body_preview_cache",
    "email_message_index",
    "email_event_seen",
    "email_away_replies",
];

/// What the CalDAV prune planner decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrunePlan {
    /// Prune the UID set.
    Prune,
    /// Skip: any parse failure would make the UID set incomplete.
    Skip,
    /// Skip: redirects are disabled and one was seen.
    SkipRedirect,
}

/// Any parse failure skips the prune; redirects are refused outright.
#[must_use]
pub const fn caldav_prune_plan(parse_ok: bool, redirect_seen: bool) -> PrunePlan {
    if redirect_seen {
        PrunePlan::SkipRedirect
    } else if !parse_ok {
        PrunePlan::Skip
    } else {
        PrunePlan::Prune
    }
}

/// What a writeback does when it fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritebackOutcome {
    /// The write happened.
    Applied,
    /// A failure is logged and swallowed: it must never raise to the caller.
    Ignored,
}

/// CalDAV/email writeback is best-effort and non-raising.
#[must_use]
pub const fn writeback_outcome(failed: bool) -> WritebackOutcome {
    if failed {
        WritebackOutcome::Ignored
    } else {
        WritebackOutcome::Applied
    }
}

/// A handler must require the owner from `AuthContext::effective_user`.
#[must_use]
pub const fn require_owner_on_calendar_email() -> bool {
    true
}

// ═══════════════════════════════════════════════════════════════════════════
// T4309 — integration route table and PinnedConnect
// ═══════════════════════════════════════════════════════════════════════════

/// One integration route family and its explicit count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntegrationRouteFamily {
    /// Family name.
    pub name: &'static str,
    /// Number of method+path contracts.
    pub count: usize,
}

/// The 51 explicit integration routes from `api_more.rs`.
pub const INTEGRATION_ROUTE_FAMILIES: [IntegrationRouteFamily; 6] = [
    IntegrationRouteFamily {
        name: "webhooks",
        count: 5,
    },
    IntegrationRouteFamily {
        name: "v1_chat",
        count: 1,
    },
    IntegrationRouteFamily {
        name: "mcp",
        count: 11,
    },
    IntegrationRouteFamily {
        name: "companion",
        count: 5,
    },
    IntegrationRouteFamily {
        name: "codex",
        count: 28,
    },
    IntegrationRouteFamily {
        name: "claude_plugin_zip",
        count: 1,
    },
];

/// Total explicit integration routes.
pub const INTEGRATION_ROUTE_TOTAL: usize = 51;

/// The plugin archive path.
pub const CLAUDE_PLUGIN_PATH: &str = "/api/claude/plugin.zip";

/// Decision for installing `PinnedConnect` at the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinnedTransportDecision {
    /// Keep the original Host/SNI and connect to the validated IP.
    Install,
    /// Fail closed: the DNS answer was not validated.
    Refuse,
}

/// Pin the connect target only after validation; never change Host or SNI.
#[must_use]
pub const fn pinned_transport_decision(
    validated_ips: bool,
    host_preserved: bool,
) -> PinnedTransportDecision {
    if validated_ips && host_preserved {
        PinnedTransportDecision::Install
    } else {
        PinnedTransportDecision::Refuse
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// T4310 — MCP OAuth path confinement and companion host grammar
// ═══════════════════════════════════════════════════════════════════════════

/// The symbolic base directory for MCP OAuth files.
///
/// The real caller resolves this to `DATA_DIR/mcp_oauth`; the decision layer
/// never touches the filesystem.
pub const MCP_OAUTH_BASE_TOKEN: &str = "$MCP_OAUTH_DIR";

/// Why an OAuth path was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OAuthPathError {
    /// A NUL, percent or backslash character was present.
    ForbiddenCharacter,
    /// A `~` expansion or absolute path pointed outside the base.
    EscapesBase,
    /// A `..` segment climbed above the base.
    Traversal,
}

impl Display for OAuthPathError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::ForbiddenCharacter => "forbidden character in OAuth path",
            Self::EscapesBase => "OAuth path must stay under the base directory",
            Self::Traversal => "OAuth path traversal refused",
        };
        f.write_str(message)
    }
}

/// Confine an OAuth file path lexically to the base directory.
///
/// Ports `_resolve_mcp_oauth_path` (`routes/mcp/mcp_routes.py:24-51`) without
/// filesystem access: an absolute path or a `~` expansion cannot be proven
/// inside the base and is refused, and `..` may not climb above it.
///
/// # Errors
///
/// Returns [`OAuthPathError`] when the path contains a forbidden character,
/// escapes the base through an absolute path or `~` expansion, or traverses
/// above the base with `..`.
pub fn confine_oauth_path(raw: &str) -> Result<String, OAuthPathError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.contains('\0') || trimmed.contains('%') || trimmed.contains('\\') {
        return Err(OAuthPathError::ForbiddenCharacter);
    }
    if trimmed.starts_with('~') || trimmed.starts_with('/') {
        return Err(OAuthPathError::EscapesBase);
    }
    let mut segments: Vec<&str> = Vec::new();
    for part in trimmed.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(OAuthPathError::Traversal);
                }
            }
            name => segments.push(name),
        }
    }
    let tail = segments.join("/");
    Ok(format!("{MCP_OAUTH_BASE_TOKEN}/{tail}"))
}

/// OAuth config fields that are confined to the base directory.
pub const OAUTH_PATH_FIELDS: [&str; 2] = ["keys_file", "token_file"];

/// How a companion client host is classified (`companion/pairing.py:40-64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionHostKind {
    /// An IPv4 address in a private LAN range.
    Ipv4Lan,
    /// A single DNS label.
    SingleLabel,
    /// A single-label `.local` domain.
    LocalDomain,
    /// Unsupported or ambiguous.
    Invalid,
}

/// Whether a DNS label matches Python's `[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?`.
fn valid_dns_label(label: &str) -> bool {
    if label.is_empty() || label.len() > 63 {
        return false;
    }
    let bytes = label.as_bytes();
    let ascii_alnum = |byte: &u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    if !ascii_alnum(&bytes[0]) || !ascii_alnum(&bytes[bytes.len() - 1]) {
        return false;
    }
    bytes.iter().all(|byte| ascii_alnum(byte) || *byte == b'-')
}

/// Whether an IPv4 address is in one of the six companion LAN ranges.
fn is_lan_ipv4(host: &str) -> bool {
    let Some(octets) = host
        .split('.')
        .map(|part| part.parse::<u8>().ok())
        .collect::<Option<Vec<u8>>>()
    else {
        return false;
    };
    let [a, b, _, _] = octets.as_slice() else {
        return false;
    };
    matches!(*a, 10 | 127)
        || (*a == 100 && (64..=127).contains(b))
        || (*a == 169 && *b == 254)
        || (*a == 172 && (16..=31).contains(b))
        || (*a == 192 && *b == 168)
}

/// Classify a companion host with the v1 client grammar.
#[must_use]
pub fn classify_companion_host(host: &str) -> CompanionHostKind {
    if host.is_empty() || host.len() > 253 || !host.is_ascii() || host.contains('%') {
        return CompanionHostKind::Invalid;
    }
    if host.parse::<std::net::Ipv4Addr>().is_ok() {
        return if is_lan_ipv4(host) {
            CompanionHostKind::Ipv4Lan
        } else {
            CompanionHostKind::Invalid
        };
    }
    if host.contains(':') {
        return CompanionHostKind::Invalid;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels
        .iter()
        .any(|label| !valid_dns_label(label) || label.starts_with("xn--"))
    {
        return CompanionHostKind::Invalid;
    }
    if labels.len() == 1 {
        let label = labels[0];
        let decimal = label.bytes().all(|byte| byte.is_ascii_digit());
        let hex = label
            .strip_prefix("0x")
            .is_some_and(|rest| rest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if decimal || hex {
            return CompanionHostKind::Invalid;
        }
        CompanionHostKind::SingleLabel
    } else if labels.last() == Some(&"local") {
        CompanionHostKind::LocalDomain
    } else {
        CompanionHostKind::Invalid
    }
}

/// Whether the v1 client accepts a companion host.
#[must_use]
pub fn valid_companion_client_host(host: &str) -> bool {
    classify_companion_host(host) != CompanionHostKind::Invalid
}

/// Why a `COMPANION_BASE_URL` was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompanionUrlError {
    /// Empty or non-ASCII.
    InvalidText,
    /// A control character, backslash or percent was present.
    ForbiddenCharacter,
    /// The scheme was not `http`.
    BadScheme,
    /// Credentials were present.
    Credentials,
    /// A path, query or fragment was present.
    HasLocation,
    /// The port was missing, zero or too large.
    BadPort,
    /// The host is unsupported by companion v1.
    BadHost,
    /// The value was not the canonical origin string.
    NonCanonical,
}

/// Ports the v1 client grammar accepts.
pub const COMPANION_PORT_RANGE: std::ops::RangeInclusive<u16> = 1..=65535;

/// Validate a canonical `COMPANION_BASE_URL` into `(host, port)`.
///
/// # Errors
///
/// Returns [`CompanionUrlError`] when the text is empty or non-ASCII, contains
/// a forbidden character, uses a non-`http` scheme, carries credentials or a
/// path/query/fragment, has an out-of-range port, uses an unsupported host, or
/// is not the canonical origin string.
pub fn parse_companion_base_url(value: &str) -> Result<(&str, u16), CompanionUrlError> {
    if value.is_empty() || !value.is_ascii() {
        return Err(CompanionUrlError::InvalidText);
    }
    if value
        .bytes()
        .any(|byte| byte <= 32 || byte == 127 || byte == b'\\' || byte == b'%')
    {
        return Err(CompanionUrlError::ForbiddenCharacter);
    }
    let rest = value
        .strip_prefix("http://")
        .ok_or(CompanionUrlError::BadScheme)?;
    if rest.contains('@') {
        return Err(CompanionUrlError::Credentials);
    }
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err(CompanionUrlError::HasLocation);
    }
    let (host, port) = match rest.rsplit_once(':') {
        Some((host, raw_port)) => {
            let port = raw_port
                .parse::<u16>()
                .map_err(|_| CompanionUrlError::BadPort)?;
            (host, port)
        }
        None => (rest, 80),
    };
    if !COMPANION_PORT_RANGE.contains(&port) {
        return Err(CompanionUrlError::BadPort);
    }
    if !valid_companion_client_host(host) {
        return Err(CompanionUrlError::BadHost);
    }
    let canonical = if port == 80 {
        format!("http://{host}")
    } else {
        format!("http://{host}:{port}")
    };
    if canonical != value {
        return Err(CompanionUrlError::NonCanonical);
    }
    Ok((host, port))
}

// ═══════════════════════════════════════════════════════════════════════════
// T4311 — the 100 audit behaviours F400–F426
// ═══════════════════════════════════════════════════════════════════════════

/// What to do with an audit-discovered behaviour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditDisposition {
    /// Port the behaviour with a test.
    Port,
    /// Explicitly remove it, with a recorded reason.
    Remove,
    /// Keep the code but correct the documentation.
    Document,
}

/// A feature-level audit decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditFeatureDecision {
    /// Feature id, e.g. `F400`.
    pub feature: &'static str,
    /// The audit item codes it covers.
    pub items: &'static [&'static str],
    /// The default disposition for its items.
    pub disposition: AuditDisposition,
    /// Why that disposition was chosen.
    pub reason: &'static str,
}

/// The 27 features covering all 100 audit behaviours.
pub const AUDIT_FEATURES: [AuditFeatureDecision; 27] = [
    AuditFeatureDecision {
        feature: "F400",
        items: &["A1"],
        disposition: AuditDisposition::Port,
        reason: "login UI is a critical user surface; /login must not 404",
    },
    AuditFeatureDecision {
        feature: "F401",
        items: &["A2", "A3", "A4", "A5"],
        disposition: AuditDisposition::Port,
        reason: "shell layout interactions are user-facing and already partly decided in shell_ui",
    },
    AuditFeatureDecision {
        feature: "F402",
        items: &["A6"],
        disposition: AuditDisposition::Port,
        reason: "custom-theme workflow needs a route and typed persistence",
    },
    AuditFeatureDecision {
        feature: "F403",
        items: &["A7", "A8", "A9"],
        disposition: AuditDisposition::Port,
        reason: "inline shell scripts own persistence keys and auth-user wipe",
    },
    AuditFeatureDecision {
        feature: "F404",
        items: &["A10", "A11", "A12"],
        disposition: AuditDisposition::Port,
        reason: "prefetch handoff and heartbeat are user-visible shell behaviour",
    },
    AuditFeatureDecision {
        feature: "F405",
        items: &["B1", "B2"],
        disposition: AuditDisposition::Port,
        reason: "thinking gate and SSE variants belong in the event stream",
    },
    AuditFeatureDecision {
        feature: "F406",
        items: &["B3"],
        disposition: AuditDisposition::Port,
        reason: "group chat is a supported mode, not a dev script",
    },
    AuditFeatureDecision {
        feature: "F407",
        items: &["B4", "B5"],
        disposition: AuditDisposition::Port,
        reason: "chat metrics and resume bookkeeping are needed for reliable streams",
    },
    AuditFeatureDecision {
        feature: "F408",
        items: &["B6", "B7"],
        disposition: AuditDisposition::Port,
        reason: "stream interception and provenance affect correctness of displayed answers",
    },
    AuditFeatureDecision {
        feature: "F409",
        items: &["B8", "B9"],
        disposition: AuditDisposition::Port,
        reason: "59 commands and the escalation regex are real command surface",
    },
    AuditFeatureDecision {
        feature: "F410",
        items: &["C1", "C2"],
        disposition: AuditDisposition::Port,
        reason: "inline memory and owner-scoped injection are chat backend behaviour",
    },
    AuditFeatureDecision {
        feature: "F411",
        items: &["C3", "C4", "C5", "C6"],
        disposition: AuditDisposition::Port,
        reason: "history cascade and workspace invariant protect data integrity",
    },
    AuditFeatureDecision {
        feature: "F412",
        items: &["D1", "D2", "D3", "D4"],
        disposition: AuditDisposition::Port,
        reason: "agent routing and normalization are part of the round loop",
    },
    AuditFeatureDecision {
        feature: "F413",
        items: &["D5", "D6", "D7", "D8", "D9"],
        disposition: AuditDisposition::Port,
        reason: "tool internals are required once real handlers are registered",
    },
    AuditFeatureDecision {
        feature: "F414",
        items: &["D10", "D11"],
        disposition: AuditDisposition::Port,
        reason: "concrete tool bodies are the point of T4302; 0/33 handlers is a stub",
    },
    AuditFeatureDecision {
        feature: "F415",
        items: &["E1", "E2", "E3", "E4", "E5", "E6"],
        disposition: AuditDisposition::Port,
        reason: "model route and shaping gaps; E5 is Rust-only and needs an explicit entry",
    },
    AuditFeatureDecision {
        feature: "F416",
        items: &["F1", "F2", "F3", "F4", "F5", "F6", "F7"],
        disposition: AuditDisposition::Port,
        reason: "memory extraction and embedding lanes are core RAG behaviour",
    },
    AuditFeatureDecision {
        feature: "F417",
        items: &["G1", "G2", "G3", "G4", "G5", "G6", "G7"],
        disposition: AuditDisposition::Port,
        reason: "ai-upscale and the 404-not-403 owner invariant are security-relevant",
    },
    AuditFeatureDecision {
        feature: "F418",
        items: &["H1", "H2", "H3"],
        disposition: AuditDisposition::Port,
        reason: "search analytics and cache invalidation are search correctness",
    },
    AuditFeatureDecision {
        feature: "F419",
        items: &["H4", "H5", "H6"],
        disposition: AuditDisposition::Port,
        reason: "admin gate and corrected 11-default count are required by T4307",
    },
    AuditFeatureDecision {
        feature: "F420",
        items: &[
            "I1", "I2", "I3", "I4", "I5", "I6", "I7", "I8", "I9", "I10", "I11", "I12", "I13",
        ],
        disposition: AuditDisposition::Port,
        reason: "calendar/email behaviours include security pinning and away replies",
    },
    AuditFeatureDecision {
        feature: "F421",
        items: &["J1", "J2"],
        disposition: AuditDisposition::Port,
        reason: "font discovery and compare pre-validation are small, real behaviours",
    },
    AuditFeatureDecision {
        feature: "F422",
        items: &["K1", "K2", "K3", "K4"],
        disposition: AuditDisposition::Port,
        reason: "OAuth path and companion host grammar are credential boundaries (T4310)",
    },
    AuditFeatureDecision {
        feature: "F423",
        items: &["K5", "K6", "K7", "K8", "K9"],
        disposition: AuditDisposition::Port,
        reason: "MCP/webhook delivery details; K9 needs a generate_image REMOVED entry",
    },
    AuditFeatureDecision {
        feature: "F424",
        items: &["L1", "L2", "L3", "L4", "L5", "L6"],
        disposition: AuditDisposition::Port,
        reason: "auth internals include owner rewrite and URL redaction",
    },
    AuditFeatureDecision {
        feature: "F425",
        items: &["M1", "M2", "M3", "M4", "M5"],
        disposition: AuditDisposition::Remove,
        reason: "dev/ops scripts, desktop shell and re-export shims are not runtime features; record in INCOMPLETE §3 removal register",
    },
    AuditFeatureDecision {
        feature: "F426",
        items: &["M6"],
        disposition: AuditDisposition::Port,
        reason: "adopt the stricter Rust cookbook-only guard and document the divergence",
    },
];

/// The four audit items the task calls out explicitly.
pub const AUDIT_ITEM_OVERRIDES: [(&str, AuditDisposition, &str); 4] = [
    (
        "L1",
        AuditDisposition::Port,
        "auth user-rename must rewrite owner in ~10 tables, JSON/SKILL files, uploads, RAG and caches with rollback",
    ),
    (
        "L4",
        AuditDisposition::Port,
        "redact_url must be ported with production callers so logs never leak tokens or credentials",
    ),
    (
        "I1",
        AuditDisposition::Port,
        "fixture-email mode short-circuits list/unread/scan/move and needs a fixture gate",
    ),
    (
        "I2",
        AuditDisposition::Port,
        "away-reply automation and the email_away_replies table must be wired with cooldowns",
    ),
];

/// Every audit item code, in the order of [`AUDIT_FEATURES`].
pub const AUDIT_ITEM_CODES: [&str; 100] = [
    "A1", "A2", "A3", "A4", "A5", "A6", "A7", "A8", "A9", "A10", "A11", "A12", "B1", "B2", "B3",
    "B4", "B5", "B6", "B7", "B8", "B9", "C1", "C2", "C3", "C4", "C5", "C6", "D1", "D2", "D3", "D4",
    "D5", "D6", "D7", "D8", "D9", "D10", "D11", "E1", "E2", "E3", "E4", "E5", "E6", "F1", "F2",
    "F3", "F4", "F5", "F6", "F7", "G1", "G2", "G3", "G4", "G5", "G6", "G7", "H1", "H2", "H3", "H4",
    "H5", "H6", "I1", "I2", "I3", "I4", "I5", "I6", "I7", "I8", "I9", "I10", "I11", "I12", "I13",
    "J1", "J2", "K1", "K2", "K3", "K4", "K5", "K6", "K7", "K8", "K9", "L1", "L2", "L3", "L4", "L5",
    "L6", "M1", "M2", "M3", "M4", "M5", "M6",
];

/// The disposition for one audit item code.
#[must_use]
pub fn audit_disposition(code: &str) -> Option<AuditDisposition> {
    if let Some((_, disposition, _)) = AUDIT_ITEM_OVERRIDES
        .iter()
        .find(|(item, _, _)| *item == code)
    {
        return Some(*disposition);
    }
    AUDIT_FEATURES
        .iter()
        .find(|feature| feature.items.contains(&code))
        .map(|feature| feature.disposition)
}

/// The recorded reason for one audit item code.
#[must_use]
pub fn audit_reason(code: &str) -> Option<&'static str> {
    if let Some((_, _, reason)) = AUDIT_ITEM_OVERRIDES
        .iter()
        .find(|(item, _, _)| *item == code)
    {
        return Some(*reason);
    }
    AUDIT_FEATURES
        .iter()
        .find(|feature| feature.items.contains(&code))
        .map(|feature| feature.reason)
}

// ═══════════════════════════════════════════════════════════════════════════
// T4312 — status-register reconciliation report
// ═══════════════════════════════════════════════════════════════════════════

/// A feature's status in the registers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterStatus {
    /// No implementation.
    Unimplemented,
    /// A decision layer exists but no production caller.
    Partial,
    /// Fully wired with a production caller and tests.
    Complete,
}

/// The marker every decision-only row must carry.
pub const PARTIAL_MARKER: &str = "pure decision layer, no production caller";

/// One status correction for `INCOMPLETE.md` §9.2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCorrection {
    /// Feature id.
    pub feature: &'static str,
    /// The stale status.
    pub from: RegisterStatus,
    /// The corrected status.
    pub to: RegisterStatus,
    /// Why the status changed.
    pub note: &'static str,
}

/// The reconciled rows. No row is promoted to `Complete` without a caller.
pub const STATUS_CORRECTIONS: [StatusCorrection; 8] = [
    StatusCorrection {
        feature: "F400",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F401",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F403",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F404",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F414",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F417",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F422",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
    StatusCorrection {
        feature: "F424",
        from: RegisterStatus::Unimplemented,
        to: RegisterStatus::Partial,
        note: PARTIAL_MARKER,
    },
];

/// Look up a correction by feature id.
#[must_use]
pub fn status_correction(feature: &str) -> Option<&'static StatusCorrection> {
    STATUS_CORRECTIONS
        .iter()
        .find(|correction| correction.feature == feature)
}

// ═══════════════════════════════════════════════════════════════════════════
// T4313 — real-router integration test plan (decision table only)
// ═══════════════════════════════════════════════════════════════════════════

/// One planned real-router integration test family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouterTestPlan {
    /// Route family under test.
    pub family: &'static str,
    /// Example paths the test must exercise over the production router.
    pub paths: &'static [&'static str],
    /// Which task owns the mount.
    pub owner: &'static str,
}

/// The per-family test plan. No test is added here: this crate owns no web
/// files, so the actual `oneshot` tests belong to `odysseus-web`.
pub const ROUTER_TEST_PLAN: [RouterTestPlan; 8] = [
    RouterTestPlan {
        family: "chat-stream",
        paths: &[
            "/api/chat/stream",
            "/api/chat/resume/{session_id}",
            "/api/chat/stop/{session_id}",
            "/api/chat/stream_status/{session_id}",
            "/api/chat/rewrite",
        ],
        owner: "T4301",
    },
    RouterTestPlan {
        family: "pages",
        paths: &["/", "/notes", "/login", "/backgrounds", "/api/version"],
        owner: "T4303",
    },
    RouterTestPlan {
        family: "documents-upload-gallery",
        paths: &[
            "/api/documents/library",
            "/api/editor-drafts",
            "/api/upload",
            "/api/gallery/ai-upscale",
        ],
        owner: "T4305",
    },
    RouterTestPlan {
        family: "memory-rag-skills",
        paths: &["/api/memory", "/api/rag/search", "/api/skills"],
        owner: "T4306",
    },
    RouterTestPlan {
        family: "search-task-events",
        paths: &["/api/search", "/api/research", "/api/tasks"],
        owner: "T4307",
    },
    RouterTestPlan {
        family: "calendar-email",
        paths: &["/api/calendar", "/api/email"],
        owner: "T4308",
    },
    RouterTestPlan {
        family: "integrations",
        paths: &[
            "/api/webhooks",
            "/api/v1/chat",
            "/api/mcp",
            "/api/claude/plugin.zip",
        ],
        owner: "T4309",
    },
    RouterTestPlan {
        family: "auth-boundaries",
        paths: &["/api/mcp/oauth/exchange/", "/login"],
        owner: "T4310",
    },
];

/// The gate statement: a route count alone never closes Phase 24.
pub const PHASE_24_GATE: &str = "real-router integration test per route family plus the full §13 gate before Phase 23 completes";

/// Look up the test plan for a family.
#[must_use]
pub fn router_test_plan(family: &str) -> Option<&'static RouterTestPlan> {
    ROUTER_TEST_PLAN.iter().find(|plan| plan.family == family)
}
