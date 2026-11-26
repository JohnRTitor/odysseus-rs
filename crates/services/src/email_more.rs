//! Pure Phase 15/21/23 decisions for the calendar and email HTTP surfaces and
//! the agent tool plans.
//!
//! Ported from `routes/email_routes.py`, `routes/calendar_routes.py`,
//! `src/tool_security.py` and
//! `integrations/claude/skills/odysseus/scripts/odysseus_api.py`. Everything
//! here is a decision over already-collected inputs: no socket, file, clock,
//! database or process is touched. In particular the route tables describe the
//! handler boundary the web crate must implement — they do not mount anything.
//!
//! Two corrections are pinned here (I10/I11). The F258 urgency state is a
//! **per-owner JSON file**, not the `email_urgency_alerts` sidecar table. And
//! the Claude plugin's `emails` command has exactly three subcommands (`list`,
//! `read`, `draft-doc`), not five.

use serde_json::Value;

// ── T4405 — F258 urgency state mapping ──────────────────────────────────────

/// Where the urgency checkpoint is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrgencyStorage {
    /// A JSON file per owner under `DATA_DIR`, as read by
    /// `email_routes.py:5582-5597`.
    PerOwnerJsonFile,
    /// The sidecar table F258 incorrectly named as the source.
    SidecarTable,
}

/// The correct urgency-state store: a per-owner JSON file.
pub const URGENCY_STORAGE: UrgencyStorage = UrgencyStorage::PerOwnerJsonFile;

/// Filename prefix from `email_routes.py:5587`.
pub const URGENCY_FILE_PREFIX: &str = "email_urgency_state_";

/// Filename suffix from `email_routes.py:5587`.
pub const URGENCY_FILE_SUFFIX: &str = ".json";

/// Owner used when the caller has no owner (`owner or "default"`).
pub const URGENCY_DEFAULT_OWNER: &str = "default";

/// Internal scheduler debounce key that must never reach the UI payload.
pub const URGENCY_INTERNAL_KEY: &str = "notified_uids";

/// Slugify an owner exactly as `email_routes.py:5586`: every character that
/// is not alphanumeric or one of `-_.@` becomes `_`.
#[must_use]
pub fn urgency_owner_slug(owner: &str) -> String {
    owner
        .chars()
        .map(|ch| {
            if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.' | '@') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// The `DATA_DIR`-relative filename for one owner's urgency state.
///
/// `None` and an empty owner both mean `default`, matching Python's
/// `(owner or "default")`.
#[must_use]
pub fn urgency_state_filename(owner: Option<&str>) -> String {
    let owner = owner
        .filter(|name| !name.is_empty())
        .unwrap_or(URGENCY_DEFAULT_OWNER);
    format!(
        "{URGENCY_FILE_PREFIX}{}{URGENCY_FILE_SUFFIX}",
        urgency_owner_slug(owner)
    )
}

/// The empty payload returned for a missing, malformed or non-object file.
#[must_use]
pub fn urgency_state_default() -> Value {
    serde_json::json!({
        "total_unread": 0,
        "total_urgent": 0,
        "max_score": 0,
        "per_uid": {},
    })
}

/// Project a stored urgency file onto the `/api/email/urgency-state` response.
///
/// A missing file, malformed JSON or a non-object root all produce the empty
/// payload instead of raising. A valid object keeps every UI field and drops
/// only `notified_uids`, the scheduler's internal debounce state.
#[must_use]
pub fn urgency_state_payload(raw: Option<&str>) -> Value {
    let Some(raw) = raw else {
        return urgency_state_default();
    };
    let Ok(Value::Object(mut data)) = serde_json::from_str::<Value>(raw) else {
        return urgency_state_default();
    };
    data.remove(URGENCY_INTERNAL_KEY);
    Value::Object(data)
}

/// A Claude plugin `emails` subcommand call, before any HTTP transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeEmailCall {
    /// The relative API path, including a query string when present.
    pub path: String,
    /// The HTTP verb the plugin CLI must use.
    pub method: HttpMethod,
    /// A request body, only for the draft-document subcommand.
    pub body: Option<String>,
}

/// The exact three `emails` subcommands in the Claude skill CLI (I11).
///
/// `draft_document` is an accepted alias of `draft-doc`, not a fourth
/// subcommand.
pub const CLAUDE_EMAIL_COMMANDS: [&str; 3] = ["list", "read", "draft-doc"];

/// Alias accepted for the draft-document subcommand.
pub const CLAUDE_EMAIL_DRAFT_ALIAS: &str = "draft_document";

/// Resolve a Claude plugin `emails <command> [args...]` call.
///
/// Unknown commands and missing arguments return `None`, so the CLI can show
/// usage instead of inventing a default mailbox or UID.
#[must_use]
pub fn claude_email_command(command: &str, args: &[&str]) -> Option<ClaudeEmailCall> {
    match command {
        "list" => {
            let limit = args.first().copied().unwrap_or("10");
            Some(ClaudeEmailCall {
                path: format!("/api/codex/emails?folder=INBOX&limit={limit}&offset=0&filter=all"),
                method: HttpMethod::Get,
                body: None,
            })
        }
        "read" => {
            let uid = args.first().copied()?;
            Some(ClaudeEmailCall {
                path: format!("/api/codex/emails/{uid}"),
                method: HttpMethod::Get,
                body: None,
            })
        }
        "draft-doc" | CLAUDE_EMAIL_DRAFT_ALIAS => {
            let text = args.join(" ");
            if text.is_empty() {
                return None;
            }
            Some(ClaudeEmailCall {
                path: "/api/codex/emails/draft-document".to_owned(),
                method: HttpMethod::Post,
                body: Some(text),
            })
        }
        _ => None,
    }
}

// ── T4408 — route contracts ─────────────────────────────────────────────────

/// HTTP verb of a mounted route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// A read request.
    Get,
    /// A create or action request.
    Post,
    /// A whole-resource replacement.
    Put,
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
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// How a handler obtains the caller's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerGate {
    /// `require_owner`: the account/payload must belong to this caller.
    RequireOwner,
    /// `require_user`: a signed-in identity, with account ownership checked
    /// per argument (`_assert_owns_account`).
    RequireUser,
    /// The Google callback is gated by a signed `state`, not a session.
    SignedState,
}

/// Blocking work a handler must move off the async runtime (D11).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailIo {
    /// No IMAP/SMTP call in this handler.
    None,
    /// IMAP work: `tokio::task::spawn_blocking` is mandatory.
    Imap,
    /// SMTP work: `tokio::task::spawn_blocking` is mandatory.
    Smtp,
    /// Both protocols are used by the handler.
    ImapAndSmtp,
}

impl MailIo {
    /// Whether the handler must offload its blocking work.
    #[must_use]
    pub const fn needs_spawn_blocking(self) -> bool {
        matches!(self, Self::Imap | Self::Smtp | Self::ImapAndSmtp)
    }
}

/// One entry of a route-contract table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteContract {
    method: HttpMethod,
    path: &'static str,
    owner_gate: OwnerGate,
    mail_io: MailIo,
}

impl RouteContract {
    /// Record one handler's contract.
    #[must_use]
    pub const fn new(
        method: HttpMethod,
        path: &'static str,
        owner_gate: OwnerGate,
        mail_io: MailIo,
    ) -> Self {
        Self {
            method,
            path,
            owner_gate,
            mail_io,
        }
    }

    /// The accepted verb.
    #[must_use]
    pub const fn method(self) -> HttpMethod {
        self.method
    }

    /// The path relative to the router prefix.
    #[must_use]
    pub const fn path(self) -> &'static str {
        self.path
    }

    /// The identity gate the handler boundary must apply.
    #[must_use]
    pub const fn owner_gate(self) -> OwnerGate {
        self.owner_gate
    }

    /// The blocking protocols the handler touches.
    #[must_use]
    pub const fn mail_io(self) -> MailIo {
        self.mail_io
    }
}

/// Router prefix of the calendar routes (`calendar_routes.py:806`).
pub const CALENDAR_PREFIX: &str = "/api/calendar";

/// Router prefix of the email routes (`email_routes.py:1515`).
pub const EMAIL_PREFIX: &str = "/api/email";

/// The 19 calendar routes, in Python declaration order.
pub const CALENDAR_ROUTES: [RouteContract; 19] = [
    RouteContract::new(
        HttpMethod::Get,
        "/config",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/config",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/config/accounts",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/config/accounts",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/config/accounts/{account_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/config/accounts/{account_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/test",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/sync",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/calendars/{cal_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/calendars",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/events",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/events",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/events/{uid}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/events/{uid}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/calendars",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/calendars/{cal_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/import",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/export/{cal_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/quick-parse",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
];

/// The 57 email routes, in Python declaration order.
pub const EMAIL_ROUTES: [RouteContract; 57] = [
    RouteContract::new(
        HttpMethod::Get,
        "/list",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/unread-state",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/{uid}/unflag-spam",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/unsubscribe/scan",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/unsubscribe/execute",
        OwnerGate::RequireOwner,
        MailIo::Smtp,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/unsubscribe/cleanup",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/contacts",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/search",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/read/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/attachments/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/attachment/{uid}/{index}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/attachments-download/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/inline-image/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/attachment-as-doc/{uid}/{index}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/attachment-path/{uid}/{index}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/mark-unread/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/flag/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/mark-read/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/archive/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/delete/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/delete-permanent/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/odysseus/reminders",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/move/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/folders",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/mark-answered/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/clear-answered/{uid}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/compose-upload",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/compose-from-odysseus",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/compose-from-odysseus-zip",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/compose-from-attachment/{uid}/{index}",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/compose-upload/{token}",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/schedule",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/scheduled",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/scheduled/{sid}",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/pending",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/pending/{sid}/approve",
        OwnerGate::RequireOwner,
        MailIo::Smtp,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/pending/{sid}",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/resolve-contact",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/send",
        OwnerGate::RequireOwner,
        MailIo::ImapAndSmtp,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/draft",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/extract-style",
        OwnerGate::RequireOwner,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/summarize",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/translate",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/ai-reply",
        OwnerGate::RequireOwner,
        MailIo::ImapAndSmtp,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/style",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/style",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/config",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/config",
        OwnerGate::RequireOwner,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/urgency-state",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/accounts",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/accounts",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Put,
        "/accounts/{account_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Delete,
        "/accounts/{account_id}",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/accounts/test",
        OwnerGate::RequireUser,
        MailIo::Imap,
    ),
    RouteContract::new(
        HttpMethod::Post,
        "/accounts/{account_id}/set-default",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/oauth/google/authorize",
        OwnerGate::RequireUser,
        MailIo::None,
    ),
    RouteContract::new(
        HttpMethod::Get,
        "/oauth/google/callback",
        OwnerGate::SignedState,
        MailIo::None,
    ),
];

/// Look up a calendar route by verb and relative path.
#[must_use]
pub fn calendar_route(method: HttpMethod, path: &str) -> Option<&'static RouteContract> {
    CALENDAR_ROUTES
        .iter()
        .find(|route| route.method == method && route.path == path)
}

/// Look up an email route by verb and relative path.
#[must_use]
pub fn email_route(method: HttpMethod, path: &str) -> Option<&'static RouteContract> {
    EMAIL_ROUTES
        .iter()
        .find(|route| route.method == method && route.path == path)
}

/// A handler-boundary invariant a calendar route must enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarGuard {
    /// Run `calendar_policy::prune_plan`: a parse failure skips the prune.
    Prune,
    /// Use `calendar_policy::hardened_dav_client_config`: no redirects and no
    /// proxy environment trust.
    HardenedDav,
    /// CalDAV write-back is best effort: the local commit stays authoritative.
    BestEffortWriteback,
}

/// The guards a calendar handler must apply, or an empty slice for a purely
/// local route.
#[must_use]
pub fn calendar_guards(method: HttpMethod, path: &str) -> &'static [CalendarGuard] {
    match (method, path) {
        (HttpMethod::Post, "/test") => &[CalendarGuard::HardenedDav],
        (HttpMethod::Post, "/sync") => &[
            CalendarGuard::Prune,
            CalendarGuard::HardenedDav,
            CalendarGuard::BestEffortWriteback,
        ],
        (HttpMethod::Post, "/events") | (HttpMethod::Put | HttpMethod::Delete, "/events/{uid}") => {
            &[
                CalendarGuard::HardenedDav,
                CalendarGuard::BestEffortWriteback,
            ]
        }
        _ => &[],
    }
}

/// Whether a calendar route must plan its stale-UID prune before deleting.
#[must_use]
pub fn prune_plan_required(method: HttpMethod, path: &str) -> bool {
    calendar_guards(method, path).contains(&CalendarGuard::Prune)
}

/// Whether a calendar route must use the hardened DAV client config.
#[must_use]
pub fn hardened_dav_required(method: HttpMethod, path: &str) -> bool {
    calendar_guards(method, path).contains(&CalendarGuard::HardenedDav)
}

/// Whether a CalDAV write-back failure must be logged, never raised to the
/// caller after the local write committed.
#[must_use]
pub fn best_effort_writeback_required(method: HttpMethod, path: &str) -> bool {
    calendar_guards(method, path).contains(&CalendarGuard::BestEffortWriteback)
}

/// Resolve the owner gate for an email route, failing closed on an unknown or
/// wrongly-methoded route.
#[must_use]
pub fn email_owner_gate(method: HttpMethod, path: &str) -> Option<OwnerGate> {
    email_route(method, path).map(|route| route.owner_gate())
}

/// Whether an email handler must offload blocking protocol work.
///
/// An unknown route returns `false`: it is not a registered handler at all, so
/// the caller must reject it before it reaches this decision.
#[must_use]
pub fn email_needs_spawn_blocking(method: HttpMethod, path: &str) -> bool {
    email_route(method, path).is_some_and(|route| route.mail_io().needs_spawn_blocking())
}

// ── T4409 — tool registration plans ─────────────────────────────────────────

/// The concrete handler a tool name resolves to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ToolHandler {
    /// `list_email_accounts`.
    ListEmailAccounts,
    /// `list_emails`.
    ListEmails,
    /// `read_email`.
    ReadEmail,
    /// `search_emails`.
    SearchEmails,
    /// `scan_email_unsubscribes`.
    ScanEmailUnsubscribes,
    /// `unsubscribe_email`.
    UnsubscribeEmail,
    /// `send_email`.
    SendEmail,
    /// `reply_to_email`.
    ReplyToEmail,
    /// `draft_email`.
    DraftEmail,
    /// `draft_email_reply`.
    DraftEmailReply,
    /// `ai_draft_email_reply`.
    AiDraftEmailReply,
    /// `archive_email`.
    ArchiveEmail,
    /// `delete_email`.
    DeleteEmail,
    /// `mark_email_read`.
    MarkEmailRead,
    /// `bulk_email`.
    BulkEmail,
    /// `download_attachment`.
    DownloadAttachment,
    /// `manage_calendar`.
    ManageCalendar,
}

/// The backend a handler would need before it can execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    /// IMAP read path.
    Imap,
    /// SMTP send/draft path.
    Smtp,
    /// CalDAV client and write-back.
    CalendarDav,
}

/// Whether a tool is allowed to be registered with `ToolRegistry::register`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistrationState {
    /// A real `Tool` implementation exists and can be registered.
    Ready,
    /// No executing backend is ported; the schema must stay advertised as
    /// unavailable rather than registered with a fake handler (N2).
    Disabled {
        /// Short reason recorded for `INCOMPLETE.md` (F262/F262b).
        reason: &'static str,
    },
}

/// The registration decision for one tool name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolRegistrationPlan {
    /// Canonical tool name.
    pub name: &'static str,
    /// Handler the tool must dispatch to once its backend exists.
    pub handler: ToolHandler,
    /// Backend capability required by the handler.
    pub backend: BackendKind,
    /// Current registration state.
    pub state: RegistrationState,
}

const EMAIL_BACKEND_REASON: &str = "F262/F262b: IMAP/SMTP backend not ported";
const CALENDAR_BACKEND_REASON: &str = "F262b: CalDAV tool transport not ported";

/// The 16 email tools plus the calendar tool, in canonical name order for the
/// email set (`src/tool_security.py:17`) followed by `manage_calendar`.
pub const TOOL_REGISTRATION_PLANS: [ToolRegistrationPlan; 17] = [
    ToolRegistrationPlan {
        name: "list_email_accounts",
        handler: ToolHandler::ListEmailAccounts,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "list_emails",
        handler: ToolHandler::ListEmails,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "read_email",
        handler: ToolHandler::ReadEmail,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "search_emails",
        handler: ToolHandler::SearchEmails,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "scan_email_unsubscribes",
        handler: ToolHandler::ScanEmailUnsubscribes,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "unsubscribe_email",
        handler: ToolHandler::UnsubscribeEmail,
        backend: BackendKind::Smtp,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "send_email",
        handler: ToolHandler::SendEmail,
        backend: BackendKind::Smtp,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "reply_to_email",
        handler: ToolHandler::ReplyToEmail,
        backend: BackendKind::Smtp,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "draft_email",
        handler: ToolHandler::DraftEmail,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "draft_email_reply",
        handler: ToolHandler::DraftEmailReply,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "ai_draft_email_reply",
        handler: ToolHandler::AiDraftEmailReply,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "archive_email",
        handler: ToolHandler::ArchiveEmail,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "delete_email",
        handler: ToolHandler::DeleteEmail,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "mark_email_read",
        handler: ToolHandler::MarkEmailRead,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "bulk_email",
        handler: ToolHandler::BulkEmail,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "download_attachment",
        handler: ToolHandler::DownloadAttachment,
        backend: BackendKind::Imap,
        state: RegistrationState::Disabled {
            reason: EMAIL_BACKEND_REASON,
        },
    },
    ToolRegistrationPlan {
        name: "manage_calendar",
        handler: ToolHandler::ManageCalendar,
        backend: BackendKind::CalendarDav,
        state: RegistrationState::Disabled {
            reason: CALENDAR_BACKEND_REASON,
        },
    },
];

/// MCP alias prefix of a built-in email tool (`mcp__email__<name>`).
pub const EMAIL_TOOL_MCP_PREFIX: &str = "mcp__email__";

/// Resolve a bare or MCP-qualified tool name to its registration plan.
///
/// An unknown name — including a tool outside the email/calendar set — has no
/// plan, so a caller cannot accidentally register a permissive handler.
#[must_use]
pub fn tool_registration_plan(name: &str) -> Option<&'static ToolRegistrationPlan> {
    let bare = name.strip_prefix(EMAIL_TOOL_MCP_PREFIX).unwrap_or(name);
    TOOL_REGISTRATION_PLANS
        .iter()
        .find(|plan| plan.name == bare)
}

/// Whether `name` is one of the 16 email tools plus the calendar tool.
#[must_use]
pub fn is_planned_tool(name: &str) -> bool {
    tool_registration_plan(name).is_some()
}

// ── tests (inline so the pure module is testable without a router) ──────────

#[cfg(test)]
mod tests {
    use {super::*, std::collections::BTreeSet};

    #[test]
    fn urgency_state_is_a_per_owner_json_file_not_a_sidecar() {
        assert_eq!(URGENCY_STORAGE, UrgencyStorage::PerOwnerJsonFile);
        assert_ne!(URGENCY_STORAGE, UrgencyStorage::SidecarTable);
        assert_eq!(
            urgency_state_filename(Some("alice@example.com")),
            "email_urgency_state_alice@example.com.json"
        );
        assert_eq!(
            urgency_state_filename(Some("team/a b")),
            "email_urgency_state_team_a_b.json"
        );
        assert_eq!(
            urgency_state_filename(None),
            "email_urgency_state_default.json"
        );
        assert_eq!(
            urgency_state_filename(Some("")),
            "email_urgency_state_default.json"
        );
    }

    #[test]
    fn urgency_payload_drops_only_the_internal_debounce_key() {
        let raw = r#"{"total_unread":5,"total_urgent":2,"max_score":3,"per_uid":{"a":3},"notified_uids":["a"],"extra":"kept"}"#;
        let payload = urgency_state_payload(Some(raw));
        assert_eq!(payload["total_unread"], 5);
        assert_eq!(payload["per_uid"]["a"], 3);
        assert_eq!(payload["extra"], "kept");
        assert!(payload.get(URGENCY_INTERNAL_KEY).is_none());
    }

    #[test]
    fn urgency_payload_fails_closed_on_missing_malformed_or_non_object() {
        assert_eq!(urgency_state_payload(None), urgency_state_default());
        assert_eq!(
            urgency_state_payload(Some("not json")),
            urgency_state_default()
        );
        assert_eq!(
            urgency_state_payload(Some("[1,2]")),
            urgency_state_default()
        );
        let default = urgency_state_default();
        assert_eq!(default["total_unread"], 0);
        assert_eq!(default["total_urgent"], 0);
        assert_eq!(default["max_score"], 0);
        assert_eq!(default["per_uid"], serde_json::json!({}));
    }

    #[test]
    fn claude_plugin_has_exactly_three_email_subcommands() {
        assert_eq!(CLAUDE_EMAIL_COMMANDS, ["list", "read", "draft-doc"]);
        assert_eq!(CLAUDE_EMAIL_COMMANDS.len(), 3);
    }

    #[test]
    fn claude_email_calls_match_the_skill_cli_paths() {
        let list = claude_email_command("list", &[]).expect("list");
        assert_eq!(list.method, HttpMethod::Get);
        assert_eq!(
            list.path,
            "/api/codex/emails?folder=INBOX&limit=10&offset=0&filter=all"
        );
        let custom = claude_email_command("list", &["25"]).expect("list with limit");
        assert!(custom.path.contains("limit=25"));
        let read = claude_email_command("read", &["uid-9"]).expect("read");
        assert_eq!(read.path, "/api/codex/emails/uid-9");
        assert_eq!(read.body, None);
        let draft = claude_email_command("draft_document", &["hello", "world"]).expect("draft");
        assert_eq!(draft.method, HttpMethod::Post);
        assert_eq!(draft.path, "/api/codex/emails/draft-document");
        assert_eq!(draft.body.as_deref(), Some("hello world"));
    }

    #[test]
    fn claude_email_unknown_or_incomplete_commands_fail_closed() {
        assert!(claude_email_command("send", &["x"]).is_none());
        assert!(claude_email_command("read", &[]).is_none());
        assert!(claude_email_command("draft-doc", &[]).is_none());
    }

    #[test]
    fn calendar_and_email_route_counts_are_exact() {
        assert_eq!(CALENDAR_ROUTES.len(), 19);
        assert_eq!(EMAIL_ROUTES.len(), 57);
        assert!(
            CALENDAR_ROUTES
                .iter()
                .all(|route| route.owner_gate() == OwnerGate::RequireUser)
        );
    }

    #[test]
    fn route_lookup_is_method_sensitive_and_fails_closed() {
        let sync = calendar_route(HttpMethod::Post, "/sync").expect("sync");
        assert_eq!(sync.path(), "/sync");
        assert!(calendar_route(HttpMethod::Get, "/sync").is_none());
        let urgency = email_route(HttpMethod::Get, "/urgency-state").expect("urgency-state");
        assert_eq!(urgency.owner_gate(), OwnerGate::RequireUser);
        assert_eq!(
            email_owner_gate(HttpMethod::Put, "/config"),
            Some(OwnerGate::RequireOwner)
        );
        assert_eq!(email_owner_gate(HttpMethod::Get, "/missing"), None);
    }

    #[test]
    fn dangerous_calendar_routes_carry_all_three_guards() {
        assert_eq!(
            calendar_guards(HttpMethod::Post, "/sync"),
            &[
                CalendarGuard::Prune,
                CalendarGuard::HardenedDav,
                CalendarGuard::BestEffortWriteback,
            ]
        );
        assert!(prune_plan_required(HttpMethod::Post, "/sync"));
        assert!(hardened_dav_required(HttpMethod::Post, "/events"));
        assert!(best_effort_writeback_required(
            HttpMethod::Delete,
            "/events/{uid}"
        ));
        // A local read never prunes stale cached UIDs.
        assert!(!prune_plan_required(HttpMethod::Get, "/events"));
        assert!(!hardened_dav_required(HttpMethod::Get, "/events"));
        assert!(!best_effort_writeback_required(
            HttpMethod::Post,
            "/quick-parse"
        ));
    }

    #[test]
    fn imap_and_smtp_handlers_require_spawn_blocking() {
        assert!(email_needs_spawn_blocking(HttpMethod::Get, "/list"));
        assert!(email_needs_spawn_blocking(HttpMethod::Post, "/send"));
        assert!(email_needs_spawn_blocking(
            HttpMethod::Post,
            "/accounts/test"
        ));
        assert!(!email_needs_spawn_blocking(
            HttpMethod::Get,
            "/urgency-state"
        ));
        assert!(!email_needs_spawn_blocking(
            HttpMethod::Post,
            "/compose-upload"
        ));
        assert!(!email_needs_spawn_blocking(
            HttpMethod::Post,
            "/not-a-route"
        ));
        assert!(MailIo::ImapAndSmtp.needs_spawn_blocking());
        assert!(!MailIo::None.needs_spawn_blocking());
    }

    #[test]
    fn all_seventeen_tools_map_to_distinct_handlers() {
        assert_eq!(TOOL_REGISTRATION_PLANS.len(), 17);
        let handlers: BTreeSet<ToolHandler> = TOOL_REGISTRATION_PLANS
            .iter()
            .map(|plan| plan.handler)
            .collect();
        assert_eq!(handlers.len(), 17);
        let names: BTreeSet<&str> = TOOL_REGISTRATION_PLANS
            .iter()
            .map(|plan| plan.name)
            .collect();
        assert_eq!(names.len(), 17);
    }

    #[test]
    fn tool_lookup_accepts_both_spellings_and_refuses_unknown() {
        let bare = tool_registration_plan("send_email").expect("bare");
        let qualified = tool_registration_plan("mcp__email__send_email").expect("qualified");
        assert_eq!(bare.handler, ToolHandler::SendEmail);
        assert_eq!(bare, qualified);
        assert_eq!(
            tool_registration_plan("manage_calendar").map(|plan| plan.handler),
            Some(ToolHandler::ManageCalendar)
        );
        assert!(tool_registration_plan("bash").is_none());
        assert!(tool_registration_plan("generate_image").is_none());
        assert!(tool_registration_plan("mcp__email__not_a_tool").is_none());
        assert!(!is_planned_tool(""));
    }

    #[test]
    fn no_tool_is_registered_without_a_real_backend() {
        let ready: Vec<_> = TOOL_REGISTRATION_PLANS
            .iter()
            .filter(|plan| matches!(plan.state, RegistrationState::Ready))
            .collect();
        assert!(ready.is_empty(), "no email/calendar backend is ported yet");
        for plan in TOOL_REGISTRATION_PLANS {
            if let RegistrationState::Disabled { reason } = plan.state {
                assert!(!reason.is_empty(), "{} needs a reason", plan.name);
            }
        }
        assert_eq!(
            tool_registration_plan("manage_calendar").map(|plan| plan.backend),
            Some(BackendKind::CalendarDav)
        );
        assert_eq!(HttpMethod::Patch.as_str(), "PATCH");
    }
}
