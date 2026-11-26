//! Pure command and route-contract decisions for the CLI surface (T4448,
//! T4412–T4415).
//!
//! The Python application ships 21 `odysseus-*` shims in `scripts/`. Two of
//! them map onto commands the Rust binary already has; the other 19 are
//! recorded here as **disabled with a reason**, never as fake commands. The
//! four real commands are the ones in `src/main.rs`: `version`, `migrate`,
//! `sessions` (list by owner) and `endpoints` (list by owner). This module is
//! std-only: it does not open the store, mount a route, read a file, spawn a
//! process or touch a clock.
//!
//! The second half pins the route contracts behind those shims. A contract is
//! a decision about method, path, gate and backing — not a mounted Axum
//! route. Web mounting stays with `odysseus-web`; these tables keep the CLI
//! from advertising an operation the server does not have. The skill table
//! pins disk storage and the importer limits, the settings table reuses the
//! metadata ids and audiences from `services/settings_policy.rs`, and the
//! admin table carries the `WipeArmed`→`WipeConfirmed` typestate.

#![deny(missing_docs)]

// ─── T4448 — command → handler decisions ───────────────────────────────────

/// Whether a command has a real handler in the Rust binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// A real `clap` subcommand with a handler in `src/main.rs`.
    Real,
    /// Not mounted; [`CommandDecision::reason`] says why.
    Disabled,
}

/// One CLI command decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDecision {
    /// Name a user would type after `odysseus`.
    pub name: &'static str,
    /// Python shims this decision covers; empty for Rust-only commands.
    pub python_shims: &'static [&'static str],
    /// Real handler or honest refusal.
    pub availability: Availability,
    /// The existing handler, only for [`Availability::Real`].
    pub handler: Option<&'static str>,
    /// Why the command exists or is disabled.
    pub reason: &'static str,
}

impl CommandDecision {
    /// Whether this entry can be advertised as a working command.
    #[must_use]
    pub const fn is_real(self) -> bool {
        matches!(self.availability, Availability::Real)
    }

    /// Whether this entry is an honest, reasoned refusal.
    #[must_use]
    pub const fn is_disabled(self) -> bool {
        matches!(self.availability, Availability::Disabled)
    }
}

/// The four handlers that actually exist in `apps/odysseus-cli/src/main.rs`.
pub const REAL_HANDLERS: [&str; 4] = ["version", "migrate", "sessions", "endpoints"];

/// Every Python CLI shim in `scripts/`, including the top-level dispatcher.
pub const PYTHON_SHIMS: [&str; 21] = [
    "odysseus",
    "odysseus-backup",
    "odysseus-calendar",
    "odysseus-contacts",
    "odysseus-cookbook",
    "odysseus-docs",
    "odysseus-gallery",
    "odysseus-logs",
    "odysseus-mail",
    "odysseus-mcp",
    "odysseus-memory",
    "odysseus-notes",
    "odysseus-personal",
    "odysseus-preset",
    "odysseus-research",
    "odysseus-sessions",
    "odysseus-signature",
    "odysseus-skills",
    "odysseus-tasks",
    "odysseus-theme",
    "odysseus-webhook",
];

/// The 23 command decisions: four real and 19 disabled with reasons.
///
/// A disabled entry never names a handler. The reason names the missing
/// backend so a stub cannot be mistaken for the Python command it replaces.
pub const COMMAND_DECISIONS: [CommandDecision; 23] = [
    CommandDecision {
        name: "version",
        python_shims: &["odysseus"],
        availability: Availability::Real,
        handler: Some("Cli::Command::Version"),
        reason: "The dispatcher's -v/--version branch is the existing Version command; its help-listing and execv delegate are Python process plumbing, not command behaviour.",
    },
    CommandDecision {
        name: "migrate",
        python_shims: &[],
        availability: Availability::Real,
        handler: Some("Cli::Command::Migrate"),
        reason: "scripts/update_database.py was removed by T4436; versioned store::schema migrations are real and report from/to/applied.",
    },
    CommandDecision {
        name: "sessions",
        python_shims: &["odysseus-sessions"],
        availability: Availability::Real,
        handler: Some("Cli::Command::Sessions"),
        reason: "Only the owner-filtered list is real; the shim's show/archive/unarchive/delete verbs are not advertised because no Rust handler exists for them.",
    },
    CommandDecision {
        name: "endpoints",
        python_shims: &[],
        availability: Availability::Real,
        handler: Some("Cli::Command::Endpoints"),
        reason: "Reads ModelEndpointStore with the credential key loaded from the data dir; sealed rows are never silently skipped.",
    },
    CommandDecision {
        name: "backup",
        python_shims: &["odysseus-backup"],
        availability: Availability::Disabled,
        handler: None,
        reason: "snapshot/list/verify/restore need tar IO and a destructive overwrite; only the import dedup and archive validation decisions exist in tail_policy, no CLI handler.",
    },
    CommandDecision {
        name: "calendar",
        python_shims: &["odysseus-calendar"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/calendars/create/delete need mounted calendar routes and a store-backed client; T4408 is still a route contract only.",
    },
    CommandDecision {
        name: "contacts",
        python_shims: &["odysseus-contacts"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/search/add/config need a CardDAV client and stored credentials; tail_more::parse_vcards is a pure parser, not a network client.",
    },
    CommandDecision {
        name: "cookbook",
        python_shims: &["odysseus-cookbook"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/gpus/cached/hf-latest/download/serve/kill/state/state-set drive tmux, SSH and the Hugging Face API; those stay outside the app process (REWRITE_PLAN.md section 1).",
    },
    CommandDecision {
        name: "docs",
        python_shims: &["odysseus-docs"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/versions/export/search/delete need the document routes and their store; no Rust handler is mounted.",
    },
    CommandDecision {
        name: "gallery",
        python_shims: &["odysseus-gallery"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/albums/search/delete need gallery routes and owner-scoped uploads; the ai-upscale proxy path is a decision, not a CLI handler.",
    },
    CommandDecision {
        name: "logs",
        python_shims: &["odysseus-logs"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/tail/cat/clean read and truncate server log files; no CLI handler owns that IO or its size cap.",
    },
    CommandDecision {
        name: "mail",
        python_shims: &["odysseus-mail"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/read/folders/accounts/send need IMAP/SMTP; spike S8 found libraries but no proven round-trip, so no mail handler is advertised.",
    },
    CommandDecision {
        name: "mcp",
        python_shims: &["odysseus-mcp"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/enable/disable/add/delete manage MCP servers; stdio subprocesses are external by protocol and no Rust registry is mounted for the CLI.",
    },
    CommandDecision {
        name: "memory",
        python_shims: &["odysseus-memory"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/search/show/add/delete/categories need the memory service and its owner-scoped vector lane; F124 has no wired embedding runtime.",
    },
    CommandDecision {
        name: "notes",
        python_shims: &["odysseus-notes"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/search/create/delete need note routes; no Rust handler is mounted.",
    },
    CommandDecision {
        name: "personal",
        python_shims: &["odysseus-personal"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/dirs/add-dir/remove-dir/reload/exclude need the personal-doc manager and its embeddings; no Rust handler owns those directories.",
    },
    CommandDecision {
        name: "preset",
        python_shims: &["odysseus-preset"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/get/set/delete need a preset manager; only settings metadata decisions exist, not a persisted preset store.",
    },
    CommandDecision {
        name: "research",
        python_shims: &["odysseus-research"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/report/search/delete need research routes and a renderer; T4395 is a route-contract decision with no CLI handler.",
    },
    CommandDecision {
        name: "signature",
        python_shims: &["odysseus-signature"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/export/delete need the signature routes; tail_policy only validates strict PNG bytes, it does not store or list signatures.",
    },
    CommandDecision {
        name: "skills",
        python_shims: &["odysseus-skills"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/categories/delete/export need the skill routes; the importer/storage decisions below are pure and no CLI handler reads the skills directory.",
    },
    CommandDecision {
        name: "tasks",
        python_shims: &["odysseus-tasks"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/pause/resume/runs need the task routes and scheduler; T4396 pins their contracts but mounts no CLI handler.",
    },
    CommandDecision {
        name: "theme",
        python_shims: &["odysseus-theme"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/users/get/set/export need per-user theme persistence; settings_ui decides the picker but no CLI handler writes the theme keys.",
    },
    CommandDecision {
        name: "webhook",
        python_shims: &["odysseus-webhook"],
        availability: Availability::Disabled,
        handler: None,
        reason: "list/show/rotate/revoke/url need the webhook manager and its Fernet store; only delivery-header and input-cap decisions are ported.",
    },
];

/// The decision for one command name, if it is in the table.
#[must_use]
pub fn command_decision(name: &str) -> Option<&'static CommandDecision> {
    COMMAND_DECISIONS.iter().find(|entry| entry.name == name)
}

// ─── T4412–T4414 — route contracts ────────────────────────────────────────

/// Who may call a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteGate {
    /// No caller identity needed (static, sanitised assets).
    Public,
    /// Owner-scoped; a missing or foreign owner is refused, never defaulted.
    Owner,
    /// Administrators only, including single-user mode.
    Admin,
}

/// What a handler would use to satisfy the contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteBacking {
    /// Files on disk (skills, emoji cache, custom fonts).
    Disk,
    /// The settings JSON document and its metadata decisions.
    Settings,
    /// A store table with owner scoping.
    Store,
    /// An external HTTP process: `CardDAV`, a model, the `bw` CLI.
    External,
    /// A tracked background job.
    Job,
    /// In-memory or purely derived data; no persistence.
    Memory,
}

/// One method/path/gate/backing decision. No route is mounted here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteContract {
    /// Uppercase HTTP method as Python declares it.
    pub method: &'static str,
    /// Full path including the router prefix.
    pub path: &'static str,
    /// Caller gate the web layer must enforce.
    pub gate: RouteGate,
    /// Backing the web layer must supply.
    pub backing: RouteBacking,
    /// The specific decision the contract pins.
    pub note: &'static str,
}

/// The 22 `/api/skills` routes of `routes/skills_routes.py`, in source order.
///
/// Skills live as `SKILL.md` files under the data directory; built-in tool
/// overrides live in the settings document. The URL importer is the pinned
/// one from `skill_policy`: GitHub hosts only, at most 64 files and 2 MB, at
/// most 400 KB per file, with `..`/backslash paths refused. Admin-only routes
/// are the built-in overrides, the importer and the audit job; every other
/// route resolves the caller's owner before touching a skill.
pub const SKILL_ROUTE_CONTRACTS: [RouteContract; 22] = [
    RouteContract {
        method: "GET",
        path: "/api/skills",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "skills_manager.load(owner=user); a skill with no owner is not owned by everybody",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/index",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "index_for(owner=user) publishes only visible skills",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/slash-catalog",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "intersects the visible index with slash-command names; no unpublished skill leaks",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/builtin",
        gate: RouteGate::Owner,
        backing: RouteBacking::Memory,
        note: "reads TOOL_SECTIONS descriptions and override flags; read-only",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/builtin/{name}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Memory,
        note: "returns override plus shipped default for the revert button; 404 for an unknown name",
    },
    RouteContract {
        method: "PUT",
        path: "/api/skills/builtin/{name}",
        gate: RouteGate::Admin,
        backing: RouteBacking::Settings,
        note: "writes builtin_tool_overrides in settings; admin-only because it changes tool instructions",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/skills/builtin/{name}",
        gate: RouteGate::Admin,
        backing: RouteBacking::Settings,
        note: "removes one override from builtin_tool_overrides; admin-only",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/import-from-url",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only fetch, then the pinned importer: GitHub hosts, 64 files/2 MB, 400 KB per file, safe relative paths, SKILL.md bundle",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/add",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "add_decision deduplicates at 0.82 and stamps the caller as owner",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/{skill_id}/invoke",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "builds a skill-pinned prompt server-side with the same owner and usage rules",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/{skill_id}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "_verify_owner treats a missing owner field as not owned (404, not 403)",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/{skill_id}/markdown",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "raw SKILL.md body behind the same strict owner check",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/{skill_id}/test",
        gate: RouteGate::Owner,
        backing: RouteBacking::External,
        note: "starts a model-backed test; the result is advisory, never an auto-publish",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/{skill_id}/test-approval",
        gate: RouteGate::Owner,
        backing: RouteBacking::External,
        note: "approves one test step for the owner's skill only",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/{skill_id}/test-status",
        gate: RouteGate::Owner,
        backing: RouteBacking::Memory,
        note: "returns tracked job status for the owner's skill",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/audit-all",
        gate: RouteGate::Admin,
        backing: RouteBacking::Job,
        note: "starts the nightly audit; its fixes are advisory and cannot delete a skill",
    },
    RouteContract {
        method: "GET",
        path: "/api/skills/audit-all/status",
        gate: RouteGate::Admin,
        backing: RouteBacking::Job,
        note: "reads audit job progress; admin-only",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/audit-all/cancel",
        gate: RouteGate::Admin,
        backing: RouteBacking::Job,
        note: "cancels the tracked audit; admin-only",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/{skill_id}/markdown",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "writes SKILL.md frontmatter and body behind the strict owner check",
    },
    RouteContract {
        method: "PUT",
        path: "/api/skills/{skill_id}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "updates one owner's skill metadata",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/skills/{skill_id}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "deletes one owner's skill; a foreign owner is 404",
    },
    RouteContract {
        method: "POST",
        path: "/api/skills/search",
        gate: RouteGate::Owner,
        backing: RouteBacking::Disk,
        note: "searches the owner's visible skills with the same relevance rules as the agent",
    },
];

/// The settings metadata id each contract's panel uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContractPanel {
    /// The appearance panel, owning themes, fonts and preferences.
    Appearance,
    /// The AI defaults panel, owning presets.
    Ai,
    /// The admin-only agent tools panel, owning workspace selection.
    Tools,
}

impl ContractPanel {
    /// The id in `settings_policy::SETTINGS_PANELS`.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Appearance => "appearance",
            Self::Ai => "ai",
            Self::Tools => "tools",
        }
    }
}

/// One prefs/presets/workspace route with its settings metadata decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SettingsRouteContract {
    /// Uppercase HTTP method.
    pub method: &'static str,
    /// Full path including the router prefix.
    pub path: &'static str,
    /// Caller gate the web layer must enforce.
    pub gate: RouteGate,
    /// Registry panel whose audience must agree with the gate.
    pub panel: ContractPanel,
    /// Backing the web layer must supply.
    pub backing: RouteBacking,
    /// The specific metadata decision the contract pins.
    pub note: &'static str,
}

/// The 13 prefs, presets and workspace routes, in source order.
///
/// Prefs are user JSON keys: reads go through `SettingsResponse::for_caller`
/// so secret values are censored for non-admins, and a physically present
/// retired key is still an override even when its value equals the default.
/// Workspace browsing and vetting are admin-only, matching the admin-only
/// `tools` panel and `tail_more::vet_workspace` refusing filesystem roots.
pub const SETTINGS_ROUTE_CONTRACTS: [SettingsRouteContract; 13] = [
    SettingsRouteContract {
        method: "GET",
        path: "/api/prefs",
        gate: RouteGate::Owner,
        panel: ContractPanel::Appearance,
        backing: RouteBacking::Settings,
        note: "_load_for_user(user); values are scrubbed before a non-admin sees them",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/prefs/{key}",
        gate: RouteGate::Owner,
        panel: ContractPanel::Appearance,
        backing: RouteBacking::Settings,
        note: "returns {key, value}; a missing key is null, not a default",
    },
    SettingsRouteContract {
        method: "PUT",
        path: "/api/prefs/{key}",
        gate: RouteGate::Owner,
        panel: ContractPanel::Appearance,
        backing: RouteBacking::Settings,
        note: "writes one user key; retired keys are refused and secret keys stay censored",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/presets",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "preset_manager read under the AI defaults panel",
    },
    SettingsRouteContract {
        method: "POST",
        path: "/api/presets/custom",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "creates a custom preset under the caller's owner",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/presets/templates",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "lists shipped templates; no user secret in the payload",
    },
    SettingsRouteContract {
        method: "POST",
        path: "/api/presets/templates",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "stores a user template",
    },
    SettingsRouteContract {
        method: "DELETE",
        path: "/api/presets/templates/{template_id}",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "deletes a user template by id; a foreign id is not found",
    },
    SettingsRouteContract {
        method: "POST",
        path: "/api/presets/expand",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "expands a template into settings without writing secrets",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/presets/groups",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "lists preset groups in the registry's order",
    },
    SettingsRouteContract {
        method: "POST",
        path: "/api/presets/groups",
        gate: RouteGate::Owner,
        panel: ContractPanel::Ai,
        backing: RouteBacking::Store,
        note: "stores a preset group",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/workspace/browse",
        gate: RouteGate::Admin,
        panel: ContractPanel::Tools,
        backing: RouteBacking::Disk,
        note: "admin-only filesystem enumeration; symlinks not followed when classifying, hidden dirs omitted",
    },
    SettingsRouteContract {
        method: "GET",
        path: "/api/workspace/vet",
        gate: RouteGate::Admin,
        panel: ContractPanel::Tools,
        backing: RouteBacking::Memory,
        note: "admin-only pure path validation; filesystem roots are refused, nothing is bound",
    },
];

/// The 26 vault, contacts, compare, signature, emoji and font routes.
///
/// Every vault and contacts route is admin-gated in the Python source, and
/// the contract keeps that gate. Vault passwords go to the `bw` child on
/// stdin, never in process arguments. Compare and signature rows are
/// owner-scoped with strict null-owner refusal. Emoji and custom-font assets
/// are public but sanitised/extension-checked.
pub const MISC_ROUTE_CONTRACTS: [RouteContract; 26] = [
    RouteContract {
        method: "GET",
        path: "/api/vault/config",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only; returns no session key or password",
    },
    RouteContract {
        method: "POST",
        path: "/api/vault/config",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only; server URL is trimmed of trailing slashes before bw config",
    },
    RouteContract {
        method: "POST",
        path: "/api/vault/login",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "master password on stdin, never argv",
    },
    RouteContract {
        method: "POST",
        path: "/api/vault/unlock",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "master password on stdin; an empty session key is refused",
    },
    RouteContract {
        method: "POST",
        path: "/api/vault/lock",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "clears the stored session before telling bw to lock",
    },
    RouteContract {
        method: "POST",
        path: "/api/vault/logout",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "clears session, email and unlock timestamp",
    },
    RouteContract {
        method: "GET",
        path: "/api/contacts/list",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only CardDAV fetch; the whole blob is refused if one vCard is malformed",
    },
    RouteContract {
        method: "GET",
        path: "/api/contacts/search",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "case-insensitive name/email match, capped at ten results",
    },
    RouteContract {
        method: "POST",
        path: "/api/contacts/add",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "dedupes by email and phone before a CardDAV PUT",
    },
    RouteContract {
        method: "POST",
        path: "/api/contacts/import",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "vCard or CSV text is coerced to a string before parsing",
    },
    RouteContract {
        method: "GET",
        path: "/api/contacts/export",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "format is restricted to vcf or csv",
    },
    RouteContract {
        method: "GET",
        path: "/api/contacts/config",
        gate: RouteGate::Admin,
        backing: RouteBacking::Settings,
        note: "admin-only; password is masked in the response",
    },
    RouteContract {
        method: "PUT",
        path: "/api/contacts/config",
        gate: RouteGate::Admin,
        backing: RouteBacking::Settings,
        note: "admin-only; credentials are stored encrypted at rest",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/contacts/clear",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only CardDAV clear",
    },
    RouteContract {
        method: "PUT",
        path: "/api/contacts/{uid}",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only CardDAV update",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/contacts/{uid}",
        gate: RouteGate::Admin,
        backing: RouteBacking::External,
        note: "admin-only CardDAV delete",
    },
    RouteContract {
        method: "POST",
        path: "/api/compare/start",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "prefers an owner-visible endpoint id; a raw URL is admin-only and both sides resolve before any session is created",
    },
    RouteContract {
        method: "POST",
        path: "/api/compare/{comp_id}/vote",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "a null-owner or foreign comparison is 404, never the caller's",
    },
    RouteContract {
        method: "POST",
        path: "/api/compare/record",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "records a vote with the caller's owner",
    },
    RouteContract {
        method: "GET",
        path: "/api/compare/history",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "lists only the caller's comparisons",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/compare/{comp_id}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "strict ownership check before deletion",
    },
    RouteContract {
        method: "GET",
        path: "/api/signatures",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "strict owner filter; null-owner rows are not returned to signed-in users",
    },
    RouteContract {
        method: "POST",
        path: "/api/signatures",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "strict PNG normalisation and bounded dimensions before storage",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/signatures/{sig_id}",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "a foreign signature is 404, not 403",
    },
    RouteContract {
        method: "GET",
        path: "/api/emoji/{code}.svg",
        gate: RouteGate::Public,
        backing: RouteBacking::Disk,
        note: "code regex, sanitised cached SVG, blank SVG for anything else; no caller-supplied origin",
    },
    RouteContract {
        method: "GET",
        path: "/api/fonts/custom",
        gate: RouteGate::Public,
        backing: RouteBacking::Disk,
        note: "sorted discovery of four allowed extensions, families derived from filenames",
    },
];

/// The colour picker has no dedicated route: it writes two generic prefs keys.
pub const COLOUR_ROUTE_CONTRACTS: [RouteContract; 4] = [
    RouteContract {
        method: "GET",
        path: "/api/prefs/theme",
        gate: RouteGate::Owner,
        backing: RouteBacking::Settings,
        note: "theme.js reads the per-user theme key through the generic prefs GET",
    },
    RouteContract {
        method: "PUT",
        path: "/api/prefs/theme",
        gate: RouteGate::Owner,
        backing: RouteBacking::Settings,
        note: "theme.js writes the per-user theme key through the generic prefs PUT",
    },
    RouteContract {
        method: "GET",
        path: "/api/prefs/custom-themes",
        gate: RouteGate::Owner,
        backing: RouteBacking::Settings,
        note: "custom themes are a prefs key with a hex-validated 8-theme cap, not a separate collection",
    },
    RouteContract {
        method: "PUT",
        path: "/api/prefs/custom-themes",
        gate: RouteGate::Owner,
        backing: RouteBacking::Settings,
        note: "writes the validated custom-theme object; a malformed hex is refused before storage",
    },
];

// ─── T4415 — backup, cleanup and danger-zone wipes ─────────────────────────

/// The five backup/cleanup/wipe routes of `tail_policy.py`'s counterparts.
///
/// Export and import are admin-only and keep the owner in every dedup key;
/// cleanup preview returns inert descriptions only. The wipe route accepts
/// only a [`WipeConfirmed`] target, so an armed-but-unconfirmed request cannot
/// reach a destructive handler.
pub const ADMIN_ROUTE_CONTRACTS: [RouteContract; 5] = [
    RouteContract {
        method: "GET",
        path: "/api/export",
        gate: RouteGate::Admin,
        backing: RouteBacking::Store,
        note: "admin-only; memories and skills are owner-filtered, presets/settings shared",
    },
    RouteContract {
        method: "POST",
        path: "/api/import",
        gate: RouteGate::Admin,
        backing: RouteBacking::Store,
        note: "admin-only; 503 on unreadable memory store, dedup keys carry the owner",
    },
    RouteContract {
        method: "GET",
        path: "/api/cleanup/preview",
        gate: RouteGate::Owner,
        backing: RouteBacking::Memory,
        note: "cleanup_preview returns inert descriptions and has no delete path",
    },
    RouteContract {
        method: "POST",
        path: "/api/cleanup",
        gate: RouteGate::Owner,
        backing: RouteBacking::Store,
        note: "archives/deletes only the caller's sessions",
    },
    RouteContract {
        method: "DELETE",
        path: "/api/admin/wipe/{kind}",
        gate: RouteGate::Admin,
        backing: RouteBacking::Store,
        note: "admin-only; requires an exact typed confirmation before a WipeConfirmed target exists",
    },
];

/// The eight wipe categories of `routes/admin_wipe/admin_wipe_routes.py:71-164`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WipeKind {
    /// Chat sessions and messages.
    Chats,
    /// Memory rows, memory files and the vector lane.
    Memory,
    /// Skill files on disk.
    Skills,
    /// Notes.
    Notes,
    /// Scheduled tasks and runs.
    Tasks,
    /// Documents and their versions.
    Documents,
    /// Gallery images, albums and uploads.
    Gallery,
    /// Calendar events and calendars.
    Calendar,
}

/// The wipe categories in danger-zone order.
pub const WIPE_KINDS: [WipeKind; 8] = [
    WipeKind::Chats,
    WipeKind::Memory,
    WipeKind::Skills,
    WipeKind::Notes,
    WipeKind::Tasks,
    WipeKind::Documents,
    WipeKind::Gallery,
    WipeKind::Calendar,
];

impl WipeKind {
    /// Parses a route kind after trimming and lowercasing, as Python does.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "chats" => Some(Self::Chats),
            "memory" => Some(Self::Memory),
            "skills" => Some(Self::Skills),
            "notes" => Some(Self::Notes),
            "tasks" => Some(Self::Tasks),
            "documents" => Some(Self::Documents),
            "gallery" => Some(Self::Gallery),
            "calendar" => Some(Self::Calendar),
            _ => None,
        }
    }

    /// The route segment and exact typed confirmation name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chats => "chats",
            Self::Memory => "memory",
            Self::Skills => "skills",
            Self::Notes => "notes",
            Self::Tasks => "tasks",
            Self::Documents => "documents",
            Self::Gallery => "gallery",
            Self::Calendar => "calendar",
        }
    }
}

/// What a wipe will target: one category or the UI's `__all__`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeTarget {
    /// One category.
    Category(WipeKind),
    /// All eight categories.
    All,
}

impl WipeTarget {
    /// Parses a target, accepting `__all__` and the eight category names.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.trim().eq_ignore_ascii_case("__all__") {
            return Some(Self::All);
        }
        WipeKind::parse(raw).map(Self::Category)
    }

    /// The exact string the operator must type to confirm this target.
    #[must_use]
    pub const fn confirmation_name(self) -> &'static str {
        match self {
            Self::All => "__all__",
            Self::Category(kind) => kind.as_str(),
        }
    }

    /// The categories a confirmed target may wipe, in danger-zone order.
    #[must_use]
    pub fn kinds(self) -> Vec<WipeKind> {
        match self {
            Self::All => WIPE_KINDS.to_vec(),
            Self::Category(kind) => vec![kind],
        }
    }
}

/// An armed wipe. Arming alone carries no authority to delete anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WipeArmed {
    target: WipeTarget,
}

impl WipeArmed {
    /// Arms a wipe; this is not a confirmation.
    #[must_use]
    pub const fn new(target: WipeTarget) -> Self {
        Self { target }
    }

    /// The target this arm refers to.
    #[must_use]
    pub const fn target(self) -> WipeTarget {
        self.target
    }

    /// Requires the target's exact name, with no trimming or case folding.
    ///
    /// This is the only way to obtain a [`WipeConfirmed`], so a destructive
    /// handler that accepts that type cannot be called with a merely armed
    /// request.
    #[must_use]
    pub fn confirm(self, typed: &str) -> WipeDecision {
        let expected = self.target.confirmation_name();
        if typed == expected {
            WipeDecision::Confirmed(WipeConfirmed {
                target: self.target,
            })
        } else {
            WipeDecision::Refused(WipeRefusal::NameMismatch { expected })
        }
    }
}

/// Why a wipe was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeRefusal {
    /// The typed name did not match the armed target exactly.
    NameMismatch {
        /// The only name that would have been accepted.
        expected: &'static str,
    },
}

/// A wipe whose target name was typed exactly.
///
/// The constructor is private to this module. A destructive caller should
/// accept this type rather than [`WipeArmed`], making an unconfirmed wipe a
/// compile error rather than a runtime check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WipeConfirmed {
    target: WipeTarget,
}

impl WipeConfirmed {
    /// The confirmed target.
    #[must_use]
    pub const fn target(self) -> WipeTarget {
        self.target
    }

    /// The categories the caller may now wipe.
    #[must_use]
    pub fn kinds(self) -> Vec<WipeKind> {
        self.target.kinds()
    }
}

/// The result of attempting to confirm an armed wipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeDecision {
    /// Nothing may be wiped.
    Refused(WipeRefusal),
    /// The exact name was typed; the target is usable.
    Confirmed(WipeConfirmed),
}
