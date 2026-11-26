//! Pure system-tail decisions: script dispositions, shell cross-site guard,
//! HW-Fit/admin gates, diagnostics budgets, embedding endpoint validation,
//! speech provider selection and ML capability decisions (T4436–T4447).
//!
//! This module performs no IO, reads no clock, opens no socket and spawns no
//! process. Every caller supplies the values it observed: roles, header values,
//! resolver answers, elapsed milliseconds and provider readiness flags. The
//! tables are the recorded port/REMOVE decisions for the Python files with no
//! prior mapping (`INCOMPLETE.md` §9.1 M1–M6); they are constants here because
//! the removal register itself is owned by the documentation worker.
//!
//! Security decisions fail closed: a non-admin is refused before a probe is
//! built, a cross-site browser request is refused on every shell-touching
//! route, an unvalidated embedding URL produces no plan, and a missing local
//! speech model never silently becomes a CPU inference.

#![deny(missing_docs)]

use {
    crate::{
        cookbook_policy::{
            AdminAuthorized, AuthError, CallerRole, HwfitProbePlan, RefusedPlan, plan_hwfit_probe,
            require_admin,
        },
        net::ssrf::{Policy as SsrfPolicy, Resolver, SsrfError, ValidatedUrl, validate},
        settings_policy::{
            BudgetError, Deadline, DeadlineDecision, Millis, TimingBudget, check_deadline,
        },
        shell_policy::SecFetchSite,
        tail_more::ENCRYPTED_PREFIX,
        tail_policy::{SttProvider, TtsProvider, select_stt_provider, select_tts_provider},
    },
    std::net::IpAddr,
};

// ─── T4436–T4438 — script and shim dispositions ────────────────────────────

/// The recorded decision for one Python script or compatibility shim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Port the user-visible behaviour into the Rust CLI or service.
    Port,
    /// Do not port; the reason is recorded in [`ScriptDecision::reason`].
    Remove,
}

/// One script disposition, with the source path and the reason it was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScriptDecision {
    /// Python path, relative to the application root.
    pub source: &'static str,
    /// Short script name used in the decision table and CLI notes.
    pub name: &'static str,
    /// Whether the behaviour is ported or removed.
    pub disposition: Disposition,
    /// Why this disposition was chosen, not merely what it is.
    pub reason: &'static str,
}

impl ScriptDecision {
    /// Whether this script is deliberately not ported.
    #[must_use]
    pub const fn is_removed(self) -> bool {
        matches!(self.disposition, Disposition::Remove)
    }
}

/// The 13 dev/ops script groups in `INCOMPLETE.md` §9.1 (M1).
///
/// The demo-email entry covers two files (`demo_account.py` and
/// `seed_demo_emails.py`) as the single group the register lists.
pub const DEV_OPS_SCRIPT_DECISIONS: [ScriptDecision; 13] = [
    ScriptDecision {
        source: "scripts/index_documents.py",
        name: "index_documents",
        disposition: Disposition::Port,
        reason: "Bulk personal-docs indexing is a real CLI operation; its pure chunking and owner rules are already in personal_docs, so it can be mounted once the F124 embedding runtime exists.",
    },
    ScriptDecision {
        source: "scripts/migrate_faiss_to_chroma.py",
        name: "migrate_faiss_to_chroma",
        disposition: Disposition::Remove,
        reason: "One-time FAISS-to-ChromaDB migration; Rust stores vectors in sqlite-vec, so porting it would add a target backend the app does not use. DATA_MIGRATION.md owns the equivalent.",
    },
    ScriptDecision {
        source: "scripts/migrate_searxng_settings.py",
        name: "migrate_searxng_settings",
        disposition: Disposition::Remove,
        reason: "One-shot YAML rewrite of a SearXNG config file; Rust config comes from figment/clap and never reads that YAML, leaving no caller for the script.",
    },
    ScriptDecision {
        source: "scripts/fix_paths.py",
        name: "fix_paths",
        disposition: Disposition::Remove,
        reason: "Nine-line historical in-place patch of app.py's BASE_DIR; there is no app.py and no path-rewrite bootstrap step in the Rust app.",
    },
    ScriptDecision {
        source: "scripts/hf_download.py",
        name: "hf_download",
        disposition: Disposition::Port,
        reason: "Downloading a Hugging Face model into the local cache is the only way to populate the embedding store; port as a CLI command rather than dropping the capability.",
    },
    ScriptDecision {
        source: "scripts/add_hwfit_models.py",
        name: "add_hwfit_models",
        disposition: Disposition::Remove,
        reason: "Developer catalog curation against the HF Hub that writes hf_models.json; it is offline data generation, not app behaviour, and the JSON is consumed as authored data.",
    },
    ScriptDecision {
        source: "scripts/claim_ownerless.py",
        name: "claim_ownerless",
        disposition: Disposition::Port,
        reason: "One-time assignment of ownerless rows to a named user has no UI path and would silently expose data if skipped after enabling multi-user auth; port as a CLI command.",
    },
    ScriptDecision {
        source: "scripts/update_database.py",
        name: "update_database",
        disposition: Disposition::Remove,
        reason: "Ad-hoc ALTER TABLE patch for the sessions table; superseded by the versioned store::schema migrations behind `odysseus migrate`.",
    },
    ScriptDecision {
        source: "scripts/backfill_model_release_dates.py",
        name: "backfill_model_release_dates",
        disposition: Disposition::Remove,
        reason: "HF API backfill of release_date into the static hwfit catalog; developer data maintenance with --dry-run/--limit flags, not a runtime operation.",
    },
    ScriptDecision {
        source: "scripts/import_from_vllm_recipes.py",
        name: "import_from_vllm_recipes",
        disposition: Disposition::Remove,
        reason: "Imports the upstream vllm/recipes catalog into hf_models.json; a developer data-generation helper whose output is already authored catalog data.",
    },
    ScriptDecision {
        source: "scripts/agent_migration_manifest.py",
        name: "agent_migration_manifest",
        disposition: Disposition::Port,
        reason: "Read-only, offline conversion of agent exports into a portable JSON manifest; a real user utility that touches no app state and belongs in the CLI.",
    },
    ScriptDecision {
        source: "scripts/_lib/cli.py",
        name: "_lib/cli",
        disposition: Disposition::Remove,
        reason: "Python-only shared CLI scaffolding (quiet_logs/emit/fail/argparse); the Rust CLI has clap and its own single emit helper, so there is no behaviour to port.",
    },
    ScriptDecision {
        source: "scripts/demo_email/demo_account.py + seed_demo_emails.py",
        name: "demo_email",
        disposition: Disposition::Remove,
        reason: "Demo fixture for a throwaway local Dovecot mailbox with seeded fake mail; it demonstrates the email UI but is not product behaviour, and deterministic email tests cover the flows.",
    },
];

/// `launcher.py` disposition (M2): Windows splash/tray/browser auto-open is
/// packaging glue, not server behaviour; `odysseus-server` and the service
/// units are the Rust entry points.
pub const LAUNCHER_DECISION: ScriptDecision = ScriptDecision {
    source: "launcher.py",
    name: "launcher",
    disposition: Disposition::Remove,
    reason: "Windows splash/tray/browser auto-open is desktop packaging glue for the Python app; the headless Rust server plus service units are the launch path, so no app capability is lost.",
};

/// `setup.py` disposition (M3): first-run files are opened and migrated by the
/// store, and the first admin is minted atomically by `/api/auth/setup`.
pub const SETUP_DECISION: ScriptDecision = ScriptDecision {
    source: "setup.py",
    name: "setup",
    disposition: Disposition::Remove,
    reason: "First-run dirs/DB are covered by Store::open/migrate and admin creation by the rate-limited, atomic setup_first_admin route; a standalone credential script would bypass those guards.",
};

/// The two compatibility shims from `INCOMPLETE.md` §9.1 (M4–M5).
pub const SHIM_DECISIONS: [ScriptDecision; 2] = [
    ScriptDecision {
        source: "src/assistant_log.py",
        name: "assistant_log",
        disposition: Disposition::Remove,
        reason: "log_to_assistant is an explicit no-op: activity moved to Tasks/notifications, and the shim exists only to stop legacy callers creating sidebar-log sessions. Nothing to port.",
    },
    ScriptDecision {
        source: "src/youtube_handler.py",
        name: "youtube_handler",
        disposition: Disposition::Remove,
        reason: "sys.modules alias re-exporting services.youtube.youtube_handler; it has no logic of its own, and the canonical handler is tracked separately as F341/T4444.",
    },
];

/// Finds a dev/ops decision by its short name.
#[must_use]
pub fn dev_ops_decision(name: &str) -> Option<ScriptDecision> {
    DEV_OPS_SCRIPT_DECISIONS
        .iter()
        .copied()
        .find(|decision| decision.name == name)
}

// ─── T4439 — shell cross-site guard mismatch (M6, F426) ────────────────────

/// Shell-touching endpoints named by the Python route module and F350.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellTouchingEndpoint {
    /// `POST /api/shell/exec`.
    ShellExec,
    /// `POST /api/shell/stream`.
    ShellStream,
    /// `GET /api/cookbook/packages` — the only Python-guarded route.
    CookbookPackages,
    /// `POST /api/cookbook/packages/install`.
    PackagesInstall,
    /// `POST /api/cookbook/install-system-deps`.
    InstallSystemDeps,
    /// `POST /api/cookbook/rebuild-engine`.
    RebuildEngine,
}

impl ShellTouchingEndpoint {
    /// The HTTP path this decision applies to.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::ShellExec => "/api/shell/exec",
            Self::ShellStream => "/api/shell/stream",
            Self::CookbookPackages => "/api/cookbook/packages",
            Self::PackagesInstall => "/api/cookbook/packages/install",
            Self::InstallSystemDeps => "/api/cookbook/install-system-deps",
            Self::RebuildEngine => "/api/cookbook/rebuild-engine",
        }
    }
}

/// The verdict for one observed `Sec-Fetch-Site` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrossSiteVerdict {
    /// The request may proceed to the admin/command gate.
    Allowed,
    /// A cross-site browser request; refused before any command exists.
    Refused,
}

/// The resolved guard decision for one shell-touching endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrossSiteGuardDecision {
    /// Endpoint the decision applies to.
    pub endpoint: ShellTouchingEndpoint,
    /// Whether the Python source actually calls `_reject_cross_site`.
    pub python_guarded: bool,
    /// Whether `shell_policy::authorize_shell`/the Rust route guard applies.
    pub rust_guarded: bool,
    /// The rule the Rust implementation must enforce.
    pub enforced: bool,
}

impl CrossSiteGuardDecision {
    /// Builds the decision from the endpoint's recorded facts.
    #[must_use]
    pub const fn new(endpoint: ShellTouchingEndpoint) -> Self {
        Self {
            python_guarded: matches!(endpoint, ShellTouchingEndpoint::CookbookPackages),
            rust_guarded: true,
            enforced: true,
            endpoint,
        }
    }
}

/// Truthful finding: `shell_routes.py:1201` guards only the packages listing.
///
/// F350's "cross-site guard on shell exec" is a documentation overstatement;
/// neither `/api/shell/exec` nor `/api/shell/stream` calls the Python helper.
pub const SHELL_GUARD_FINDING: &str =
    "shell_routes.py:1201 calls _reject_cross_site only in GET /api/cookbook/packages";

/// The chosen rule: keep Rust's stricter guard on every shell-touching route.
pub const SHELL_GUARD_RULE: &str =
    "reject Sec-Fetch-Site: cross-site on all shell-touching endpoints; fail closed";

/// All shell-touching endpoints and their Python/Rust/enforced guard facts.
pub const CROSS_SITE_GUARD_DECISIONS: [CrossSiteGuardDecision; 6] = [
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::ShellExec),
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::ShellStream),
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::CookbookPackages),
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::PackagesInstall),
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::InstallSystemDeps),
    CrossSiteGuardDecision::new(ShellTouchingEndpoint::RebuildEngine),
];

/// Decides whether an observed header is a cross-site browser request.
///
/// Parsing is delegated to [`SecFetchSite::from_header`], which is
/// case-insensitive: Python's exact `== "cross-site"` comparison lets a caller
/// send `Cross-Site` and bypass the guard. A missing header is allowed, since
/// non-browser clients do not send Fetch Metadata.
#[must_use]
pub fn cross_site_verdict(
    endpoint: ShellTouchingEndpoint,
    header: Option<&str>,
) -> CrossSiteVerdict {
    let decision = CrossSiteGuardDecision::new(endpoint);
    if decision.enforced
        && header.is_some_and(|value| SecFetchSite::from_header(value).is_cross_site())
    {
        CrossSiteVerdict::Refused
    } else {
        CrossSiteVerdict::Allowed
    }
}

// ─── T4441 — four HW-Fit routes, mandatory admin gate ──────────────────────

/// The four `/api/hwfit/*` routes in `routes/hwfit_routes.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwfitRoute {
    /// `GET /api/hwfit/system`.
    System,
    /// `GET /api/hwfit/models`.
    Models,
    /// `GET /api/hwfit/serve-profiles`.
    ServeProfiles,
    /// `GET /api/hwfit/image-models`.
    ImageModels,
}

impl HwfitRoute {
    /// The route path.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::System => "/api/hwfit/system",
            Self::Models => "/api/hwfit/models",
            Self::ServeProfiles => "/api/hwfit/profiles",
            Self::ImageModels => "/api/hwfit/image-models",
        }
    }
}

/// Python's HW-Fit routes have no admin gate at all.
pub const PYTHON_HWFIT_ADMIN_GATE: bool = false;

/// Why the Rust route must supply the gate the Python source lacks.
pub const HWFIT_GATE_REASON: &str = "all four hwfit routes can detect_system() over SSH on a caller-supplied host; AGENTS.md section 7 makes the admin gate mandatory in Rust";

/// The recorded gate and remote-probe facts for one HW-Fit route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwfitGateDecision {
    /// Route this decision applies to.
    pub route: HwfitRoute,
    /// Whether an admin proof is required before any work runs.
    pub admin_gate: bool,
    /// Whether the route accepts a remote detection target.
    pub remote_capable: bool,
}

impl HwfitGateDecision {
    /// Builds the decision for one route.
    #[must_use]
    pub const fn new(route: HwfitRoute) -> Self {
        Self {
            route,
            admin_gate: true,
            remote_capable: true,
        }
    }
}

/// All four HW-Fit routes require the gate before host/port validation.
pub const HWFIT_GATE_DECISIONS: [HwfitGateDecision; 4] = [
    HwfitGateDecision::new(HwfitRoute::System),
    HwfitGateDecision::new(HwfitRoute::Models),
    HwfitGateDecision::new(HwfitRoute::ServeProfiles),
    HwfitGateDecision::new(HwfitRoute::ImageModels),
];

/// A route admitted by the mandatory admin gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HwfitRouteAccess {
    /// The admitted route.
    pub route: HwfitRoute,
    /// Proof the caller is an administrator.
    pub authorization: AdminAuthorized,
}

/// Decides whether a caller may enter any of the four HW-Fit routes.
///
/// # Errors
///
/// Returns [`AuthError::Forbidden`] for every non-admin role, before a host or
/// port is examined.
pub fn authorize_hwfit_route(
    role: CallerRole,
    route: HwfitRoute,
) -> Result<HwfitRouteAccess, AuthError> {
    let authorization = require_admin(role)?;
    Ok(HwfitRouteAccess {
        route,
        authorization,
    })
}

/// Plans an admin-gated HW-Fit model-path probe from raw route inputs.
///
/// Delegates to `cookbook_policy::plan_hwfit_probe`: the admin gate runs before
/// host/port validation, and a successful plan carries the gate's proof.
///
/// # Errors
///
/// Returns [`RefusedPlan`] for a non-admin caller or an invalid remote target.
pub fn plan_hwfit_admin_probe(
    role: CallerRole,
    host: &str,
    port: &str,
    path: &str,
) -> Result<HwfitProbePlan, RefusedPlan> {
    plan_hwfit_probe(role, host, port, path)
}

// ─── T4442 — six diagnostics routes with a timing ladder ───────────────────

/// The six routes in `routes/diagnostics_routes.py` (F358).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticsRoute {
    /// `GET /api/diagnostics/services` — the consolidated health probe.
    Services,
    /// `GET /api/diagnostics/logs` — bounded log tail.
    Logs,
    /// `GET /api/db/stats`.
    DatabaseStats,
    /// `GET /api/rag/stats`.
    RagStats,
    /// `GET /api/test/youtube`.
    YoutubeTest,
    /// `POST /api/test-research`.
    ResearchTest,
}

impl DiagnosticsRoute {
    /// The route path.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::Services => "/api/diagnostics/services",
            Self::Logs => "/api/diagnostics/logs",
            Self::DatabaseStats => "/api/db/stats",
            Self::RagStats => "/api/rag/stats",
            Self::YoutubeTest => "/api/test/youtube",
            Self::ResearchTest => "/api/test-research",
        }
    }

    /// Whether this route performs an outbound probe that needs a deadline.
    #[must_use]
    pub const fn is_network_probe(self) -> bool {
        matches!(
            self,
            Self::Services | Self::YoutubeTest | Self::ResearchTest
        )
    }
}

/// All six diagnostics routes, in `diagnostics_routes.py` declaration order.
pub const DIAGNOSTICS_ROUTES: [DiagnosticsRoute; 6] = [
    DiagnosticsRoute::Services,
    DiagnosticsRoute::Logs,
    DiagnosticsRoute::DatabaseStats,
    DiagnosticsRoute::RagStats,
    DiagnosticsRoute::YoutubeTest,
    DiagnosticsRoute::ResearchTest,
];

/// Python's `max(1, min(limit, 1000))` cap for the diagnostics log tail.
pub const MAX_DIAGNOSTICS_LOG_LINES: usize = 1_000;

/// The resolved budget for one diagnostics route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticBudget {
    /// The route this budget belongs to.
    pub route: DiagnosticsRoute,
    /// Every diagnostics route is admin-only in Python.
    pub admin_gate: bool,
    /// One outbound operation; `None` for in-process routes.
    pub probe_timeout_ms: Option<Millis>,
    /// Bounded provider/email fan-out; only the health endpoint fans out.
    pub fanout_ms: Option<Millis>,
    /// A single network subsystem's ceiling.
    pub subsystem_ms: Option<Millis>,
    /// The endpoint's hard ceiling.
    pub aggregate_ms: Option<Millis>,
    /// Log-tail line cap; `None` except for the logs route.
    pub max_log_lines: Option<usize>,
}

/// Resolves a route's deadlines from the validated `TimingBudget`.
#[must_use]
pub fn diagnostics_budget(route: DiagnosticsRoute, budget: TimingBudget) -> DiagnosticBudget {
    let (probe_timeout_ms, fanout_ms, subsystem_ms, aggregate_ms) = if route.is_network_probe() {
        (
            Some(budget.probe_timeout_ms),
            route_fanout(route, budget),
            Some(budget.subsystem_ms),
            Some(budget.aggregate_ms),
        )
    } else {
        (None, None, None, None)
    };
    DiagnosticBudget {
        route,
        admin_gate: true,
        probe_timeout_ms,
        fanout_ms,
        subsystem_ms,
        aggregate_ms,
        max_log_lines: matches!(route, DiagnosticsRoute::Logs).then_some(MAX_DIAGNOSTICS_LOG_LINES),
    }
}

fn route_fanout(route: DiagnosticsRoute, budget: TimingBudget) -> Option<Millis> {
    if matches!(route, DiagnosticsRoute::Services) {
        Some(budget.fanout_ms)
    } else {
        None
    }
}

/// Validates the ladder before resolving a route's budget.
///
/// # Errors
///
/// Returns [`BudgetError`] when the injected ladder is not strictly ordered.
pub fn checked_diagnostics_budget(
    route: DiagnosticsRoute,
    budget: TimingBudget,
) -> Result<DiagnosticBudget, BudgetError> {
    budget.validate()?;
    Ok(diagnostics_budget(route, budget))
}

/// Clamps a caller-supplied log line count to Python's `1..=1000`.
#[must_use]
pub fn diagnostics_log_limit(requested: i64) -> usize {
    let max = i64::try_from(MAX_DIAGNOSTICS_LOG_LINES).unwrap_or(i64::MAX);
    let clamped = requested.clamp(1, max);
    usize::try_from(clamped).unwrap_or(1)
}

/// Decides whether one observed elapsed time still fits the route's budget.
///
/// Network probes are judged at the probe deadline; the non-network routes
/// have no deadline and are always within budget.
#[must_use]
pub fn diagnostics_deadline_verdict(
    route: DiagnosticsRoute,
    elapsed_ms: Millis,
    budget: TimingBudget,
) -> Option<DeadlineDecision> {
    if route.is_network_probe() {
        Some(check_deadline(Deadline::Probe, elapsed_ms, budget))
    } else {
        None
    }
}

// ─── T4443 — embedding endpoint SSRF and encrypted-key decisions ───────────

/// Why the endpoint key must be persisted in a particular form (F124).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingKeyAction {
    /// No key was supplied; do not write a key field.
    Omit,
    /// Plaintext supplied: encrypt with the app key before persisting.
    EncryptBeforePersist,
    /// Already `enc:`-prefixed: persist as-is so re-encryption is idempotent.
    PreserveEncrypted,
}

/// Python `secret_storage.encrypt` is idempotent for `enc:` values.
pub const EMBEDDING_KEY_REASON: &str = "an embedding endpoint key is encrypted before it reaches the endpoint file; an enc: value is preserved and never re-encrypted, and the read path never returns it";

/// Decides how a supplied embedding endpoint key may be persisted.
///
/// The key itself is never copied into the decision or its `Debug` output.
#[must_use]
pub fn embedding_key_action(key: Option<&str>) -> EmbeddingKeyAction {
    match key {
        None | Some("") => EmbeddingKeyAction::Omit,
        Some(value) if value.starts_with(ENCRYPTED_PREFIX) => EmbeddingKeyAction::PreserveEncrypted,
        Some(_) => EmbeddingKeyAction::EncryptBeforePersist,
    }
}

/// An embedding endpoint URL that passed the SSRF guard.
///
/// The resolved addresses are the ones the transport must pin to; no second
/// DNS lookup may be performed at connect time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingEndpointPlan {
    /// Trimmed endpoint URL.
    pub url: String,
    /// Host to keep as `Host`/SNI when connecting to a pinned address.
    pub host: String,
    /// Validated addresses to connect to.
    pub resolved_ips: Vec<IpAddr>,
    /// How to persist the caller's API key, without carrying the key itself.
    pub key_action: EmbeddingKeyAction,
}

/// Validates a user-supplied embedding endpoint URL (F124).
///
/// Uses the same policy as Python's `check_outbound_url`: local-first by
/// default, with `block_private` for exposed deployments. Link-local,
/// multicast, reserved and unspecified addresses are always refused, and a
/// failed, empty or unusable resolution is an error rather than a permission.
///
/// # Errors
///
/// Returns [`SsrfError`] for any rejected URL or resolution answer. No HTTP
/// request is made here: the health check belongs to the transport, which
/// must connect to one of the returned pinned addresses.
pub fn plan_embedding_endpoint<R: Resolver + ?Sized>(
    url: &str,
    block_private: bool,
    api_key: Option<&str>,
    resolver: &R,
) -> Result<EmbeddingEndpointPlan, SsrfError> {
    let ValidatedUrl {
        url,
        host,
        resolved_ips,
    } = validate(url, &SsrfPolicy::outbound(block_private), resolver)?;
    Ok(EmbeddingEndpointPlan {
        url,
        host,
        resolved_ips,
        key_action: embedding_key_action(api_key),
    })
}

// ─── T4446 — TTS/STT provider selection decisions ──────────────────────────

/// The TTS/STT routes in `routes/tts_routes.py` and `routes/stt_routes.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechRoute {
    /// `GET /api/tts/stats`.
    TtsStats,
    /// `POST /api/tts/synthesize`.
    TtsSynthesize,
    /// `POST /api/tts/clear-cache`.
    TtsClearCache,
    /// `GET /api/stt/stats`.
    SttStats,
    /// `POST /api/stt/transcribe`.
    SttTranscribe,
}

impl SpeechRoute {
    /// The route path.
    #[must_use]
    pub const fn path(self) -> &'static str {
        match self {
            Self::TtsStats => "/api/tts/stats",
            Self::TtsSynthesize => "/api/tts/synthesize",
            Self::TtsClearCache => "/api/tts/clear-cache",
            Self::SttStats => "/api/stt/stats",
            Self::SttTranscribe => "/api/stt/transcribe",
        }
    }

    /// Whether this route needs a provider that can work on the server.
    #[must_use]
    pub const fn needs_server_provider(self) -> bool {
        matches!(self, Self::TtsSynthesize | Self::SttTranscribe)
    }
}

/// The recorded route decisions; stats/cache routes never require a model.
pub const SPEECH_ROUTE_DECISIONS: [SpeechRoute; 5] = [
    SpeechRoute::TtsStats,
    SpeechRoute::TtsSynthesize,
    SpeechRoute::TtsClearCache,
    SpeechRoute::SttStats,
    SpeechRoute::SttTranscribe,
];

/// The fail-closed provider choice, independent of TTS versus STT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderUse {
    /// Toggle off, unknown or malformed provider.
    Disabled,
    /// Browser-only provider; no server synthesis/transcription.
    BrowserOnly,
    /// Local provider, only when the caller reports it ready.
    Local,
    /// Registered OpenAI-compatible endpoint.
    Endpoint(String),
}

/// What the route must do with the selected provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAction {
    /// Perform the operation on the server with this provider.
    RunOnServer,
    /// Refuse with a 503-equivalent "not available" outcome.
    Unavailable,
}

/// A provider selection and the action the route must take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpeechSelection {
    /// The provider selected from settings.
    pub provider: ProviderUse,
    /// Whether a server-side operation may run.
    pub action: ProviderAction,
}

fn resolve_provider(provider: ProviderUse, local_ready: bool) -> SpeechSelection {
    let action = match &provider {
        ProviderUse::Local if local_ready => ProviderAction::RunOnServer,
        ProviderUse::Endpoint(id) if !id.is_empty() => ProviderAction::RunOnServer,
        _ => ProviderAction::Unavailable,
    };
    SpeechSelection { provider, action }
}

/// Selects a TTS provider from live settings and injected model readiness.
///
/// `local_ready` must be supplied explicitly: with no local runtime wired in
/// Rust there is no silent CPU fallback to an unavailable Kokoro model.
#[must_use]
pub fn tts_selection(enabled: bool, provider: Option<&str>, local_ready: bool) -> SpeechSelection {
    let selected = match select_tts_provider(enabled, provider) {
        TtsProvider::Disabled => ProviderUse::Disabled,
        TtsProvider::Browser => ProviderUse::BrowserOnly,
        TtsProvider::Local => ProviderUse::Local,
        TtsProvider::Endpoint(id) => ProviderUse::Endpoint(id),
    };
    resolve_provider(selected, local_ready)
}

/// Selects an STT provider from live settings and injected model readiness.
#[must_use]
pub fn stt_selection(enabled: bool, provider: Option<&str>, local_ready: bool) -> SpeechSelection {
    let selected = match select_stt_provider(enabled, provider) {
        SttProvider::Disabled => ProviderUse::Disabled,
        SttProvider::Browser => ProviderUse::BrowserOnly,
        SttProvider::Local => ProviderUse::Local,
        SttProvider::Endpoint(id) => ProviderUse::Endpoint(id),
    };
    resolve_provider(selected, local_ready)
}

// ─── T4447 — ML capability fill/REMOVE and execution-provider refusal ──────

/// Capabilities that could plausibly live in `crates/ml/src/lib.rs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlCapability {
    /// The isolated ONNX runtime boundary itself.
    OnnxRuntime,
    /// CUDA execution provider (present in the OSS crate, S1/T0020).
    CudaEp,
    /// `TensorRT` execution provider (present in the OSS crate, S1/T0020).
    TensorRtEp,
    /// `CoreML` execution provider.
    CoreMlEp,
    /// `DirectML` execution provider.
    DirectMlEp,
    /// Local Stable Diffusion generation (F176).
    LocalDiffusion,
    /// Image remove-bg (F169).
    RemoveBackground,
    /// Apple MLX image bridge.
    MlxImageBridge,
    /// Local Kokoro TTS (F338).
    KokoroTts,
    /// Local Whisper STT (F339).
    WhisperStt,
}

/// The fill/REMOVE decision for an ML capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MlDisposition {
    /// Fill the capability in the Rust crate when its runtime lands.
    Fill,
    /// Do not fill it; the reason records why the capability is not wanted.
    Remove,
}

/// One ML capability decision with its documented reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MlCapabilityDecision {
    /// Capability being decided.
    pub capability: MlCapability,
    /// Fill or REMOVE.
    pub disposition: MlDisposition,
    /// Why this disposition was chosen.
    pub reason: &'static str,
}

/// Per-capability fill/REMOVE decisions for `crates/ml/src/lib.rs`.
pub const ML_CAPABILITY_DECISIONS: [MlCapabilityDecision; 10] = [
    MlCapabilityDecision {
        capability: MlCapability::OnnxRuntime,
        disposition: MlDisposition::Fill,
        reason: "Keep the isolated ort/ort-sys boundary so swapping the inference backend is a single-crate change; fill it with real inference code, never a stub.",
    },
    MlCapabilityDecision {
        capability: MlCapability::CudaEp,
        disposition: MlDisposition::Fill,
        reason: "CUDA is an open-source ort feature (S1/T0020); fill it when a model actually uses it, and refuse at runtime if the EP was not compiled in.",
    },
    MlCapabilityDecision {
        capability: MlCapability::TensorRtEp,
        disposition: MlDisposition::Fill,
        reason: "TensorRT is likewise present in the OSS crate (S1/T0020); recorded as fillable, not as an unconditional dependency.",
    },
    MlCapabilityDecision {
        capability: MlCapability::CoreMlEp,
        disposition: MlDisposition::Fill,
        reason: "Fillable through ort, but missing CoreML must refuse rather than fall back to CPU (AGENTS.md section 7).",
    },
    MlCapabilityDecision {
        capability: MlCapability::DirectMlEp,
        disposition: MlDisposition::Fill,
        reason: "Fillable through ort, but missing DirectML must refuse rather than fall back to CPU (AGENTS.md section 7).",
    },
    MlCapabilityDecision {
        capability: MlCapability::LocalDiffusion,
        disposition: MlDisposition::Remove,
        reason: "F176 REMOVED by spike S9: an optional out-of-process backend, and inpaint/harmonize already proxy to ModelEndpoint. No Rust pipeline to fill.",
    },
    MlCapabilityDecision {
        capability: MlCapability::RemoveBackground,
        disposition: MlDisposition::Remove,
        reason: "F169 REMOVED by spike S5: rembg-rs does not compile against current ort and yields a threshold, not a matte.",
    },
    MlCapabilityDecision {
        capability: MlCapability::MlxImageBridge,
        disposition: MlDisposition::Remove,
        reason: "Apple-only MLX bridge is outside the app process; the CoreML EP is the in-process path where viable.",
    },
    MlCapabilityDecision {
        capability: MlCapability::KokoroTts,
        disposition: MlDisposition::Remove,
        reason: "F338 belongs behind the TTS provider interface (F337), not the shared ONNX crate; tail_ops only selects providers until a real runtime is wired.",
    },
    MlCapabilityDecision {
        capability: MlCapability::WhisperStt,
        disposition: MlDisposition::Remove,
        reason: "F339 belongs behind the STT provider interface, not the shared ONNX crate; local readiness is injected into the selection decision.",
    },
];

/// The decision for an execution provider requested at inference time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionProviderDecision {
    /// The requested EP is compiled in and selected.
    Use {
        /// Canonical EP name to select.
        name: String,
    },
    /// The requested EP is unavailable; inference must not start on CPU.
    Refuse {
        /// EP that was requested but is unavailable.
        name: String,
    },
}

/// Decides whether a requested execution provider may be used.
///
/// `available` is injected by the caller (no feature detection or IO here).
/// There is deliberately no fallback: asking for `coreml` or `directml` when
/// it is absent is a refusal, even when `cpu` is available.
#[must_use]
pub fn execution_provider_decision(
    requested: &str,
    available: &[&str],
) -> ExecutionProviderDecision {
    let name = requested.trim();
    if !name.is_empty() && available.iter().any(|ep| ep.eq_ignore_ascii_case(name)) {
        ExecutionProviderDecision::Use {
            name: name.to_owned(),
        }
    } else {
        ExecutionProviderDecision::Refuse {
            name: name.to_owned(),
        }
    }
}
