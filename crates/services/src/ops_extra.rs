//! Phase-24.8 decision layers for the search, research, task, topic and
//! email-output surfaces (T4394–T4398, T4407).
//!
//! Every item here is a **pure contract**: no socket is opened, no route is
//! mounted, no clock is read and no file is written. A route or transport
//! worker implements these decisions; the Python source is named on each item
//! so the decision can be re-verified against the original.

use std::collections::HashSet;

use crate::topic::{Session, TopicAnalysis, analyze_topics};

/// HTTP method of one Python `@router.<method>` decorator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMethod {
    /// `@router.get`.
    Get,
    /// `@router.post`.
    Post,
    /// `@router.delete`.
    Delete,
}

/// A method/path pair exactly as it appears in a Python router.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    /// The decorator's method.
    pub method: HttpMethod,
    /// The decorator's literal path.
    pub path: &'static str,
}

// ─── T4394 — search routes, pinned connect, identity encoding ───────────────

/// The four routes from `routes/search/search_routes.py:42-109`.
pub const SEARCH_ROUTES: [Route; 4] = [
    Route {
        method: HttpMethod::Get,
        path: "/api/search/config",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/search",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/search/providers",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/search/query",
    },
];

/// Provider ids from `services/search/providers.py`, in Python order.
pub const SEARCH_PROVIDER_IDS: [&str; 7] = [
    "searxng",
    "brave",
    "duckduckgo",
    "google_pse",
    "tavily",
    "serper",
    "disabled",
];

/// Default provider result count (`search_routes.py:94`).
pub const DEFAULT_SEARCH_COUNT: u32 = 10;
/// Hard cap passed to `_call_provider` (`search_routes.py:103`).
pub const MAX_SEARCH_COUNT: u32 = 20;

/// What a mounted search route must do before any outbound request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchRequirement {
    /// Settings/provider catalogue: no outbound request, so no socket policy.
    Local,
    /// Fetch through the validated IP, asking for an uncompressed body.
    PinnedIdentity,
}

/// Resolves the fetch requirement of a recorded search route.
///
/// An unknown route yields `None` so a caller cannot silently treat a typo as
/// a local route and skip the SSRF/identity gate.
#[must_use]
pub fn search_fetch_requirement(route: Route) -> Option<FetchRequirement> {
    if !SEARCH_ROUTES.contains(&route) {
        return None;
    }
    match route.path {
        "/api/search" | "/api/search/query" => Some(FetchRequirement::PinnedIdentity),
        _ => Some(FetchRequirement::Local),
    }
}

/// A header exactly as it would be sent on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header<'a> {
    /// Header name; matching is case-insensitive, as in HTTP.
    pub name: &'a str,
    /// Header value.
    pub value: &'a str,
}

/// Socket destination selected by the transport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectMode {
    /// Connect to the IP the SSRF guard validated; keep SNI/`Host` as the URL host.
    PinnedValidatedIp,
    /// Re-resolve at connect time: the DNS-rebinding race stays open.
    ResolveAtConnect,
}

/// The transport facts a mounted fetch route promises to enforce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FetchPlan<'a> {
    /// How the socket destination was chosen.
    pub connect: ConnectMode,
    /// Headers the transport will send.
    pub headers: &'a [Header<'a>],
    /// Whether a compressed response would be accepted.
    pub accepts_compressed_response: bool,
}

/// Why a fetch plan cannot be mounted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FetchPlanError {
    /// The route is not one of the Python search routes.
    UnknownRoute,
    /// The socket would re-resolve the host instead of using the pinned IP.
    UnpinnedConnect,
    /// No `Accept-Encoding` header was sent.
    MissingIdentityHeader,
    /// A preseeded gzip/br header survived, or two identity headers were sent.
    ConflictingIdentityHeader,
    /// A compressed body would be accepted, defeating the streamed byte cap.
    CompressedResponseAccepted,
}

/// Asserts the §7 identity contract of `src/outbound_fetch.py:271-319`.
///
/// Exactly one `Accept-Encoding` header is allowed, its value must be
/// `identity` (case-insensitive), and compressed responses must be refused.
/// Headers are checked by name case-insensitively: leaving
/// `accept-encoding: gzip` beside `Accept-Encoding: identity` would send both
/// through a real `HeaderMap` and defeat the byte cap.
///
/// # Errors
///
/// Returns the first violated invariant as [`FetchPlanError`]; a compliant plan
/// returns `Ok(())`.
pub fn validate_identity_fetch(plan: FetchPlan<'_>) -> Result<(), FetchPlanError> {
    if plan.connect != ConnectMode::PinnedValidatedIp {
        return Err(FetchPlanError::UnpinnedConnect);
    }
    if plan.accepts_compressed_response {
        return Err(FetchPlanError::CompressedResponseAccepted);
    }
    let mut identity_headers = 0_u8;
    for header in plan.headers {
        if !header.name.eq_ignore_ascii_case("accept-encoding") {
            continue;
        }
        if !header.value.trim().eq_ignore_ascii_case("identity") {
            return Err(FetchPlanError::ConflictingIdentityHeader);
        }
        identity_headers += 1;
    }
    match identity_headers {
        1 => Ok(()),
        0 => Err(FetchPlanError::MissingIdentityHeader),
        _ => Err(FetchPlanError::ConflictingIdentityHeader),
    }
}

/// Enforces the fetch contract of one search route.
///
/// # Errors
///
/// Returns [`FetchPlanError`] for an unknown route or a broken fetch plan.
/// Local routes are deliberately exempt: they never open a socket.
pub fn validate_search_route(route: Route, plan: FetchPlan<'_>) -> Result<(), FetchPlanError> {
    let Some(requirement) = search_fetch_requirement(route) else {
        return Err(FetchPlanError::UnknownRoute);
    };
    match requirement {
        FetchRequirement::Local => Ok(()),
        FetchRequirement::PinnedIdentity => validate_identity_fetch(plan),
    }
}

/// Resolves the `query` / `q` alias of `_request_values` (`search_routes.py:53`).
///
/// Python uses truthiness, so a whitespace-only `query` is still the chosen
/// value and trims to an empty string — it does not fall through to `q`.
#[must_use]
pub fn search_query<'a>(query: Option<&'a str>, q: Option<&'a str>) -> &'a str {
    query
        .filter(|value| !value.is_empty())
        .or_else(|| q.filter(|value| !value.is_empty()))
        .unwrap_or("")
        .trim()
}

/// Resolves the `time_filter` / `freshness` alias (`search_routes.py:56-58`).
#[must_use]
pub fn search_time_filter<'a>(
    time_filter: Option<&'a str>,
    freshness: Option<&'a str>,
) -> Option<&'a str> {
    time_filter
        .filter(|value| !value.is_empty())
        .or_else(|| freshness.filter(|value| !value.is_empty()))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Whether a provider id may be passed to `_call_provider`.
///
/// `disabled` is excluded even though it is a key of `PROVIDER_INFO`, and an
/// unrecognised id fails closed (`search_routes.py:99-100`).
#[must_use]
pub fn search_provider_allowed(provider: &str) -> bool {
    provider != "disabled" && SEARCH_PROVIDER_IDS.contains(&provider)
}

/// Resolves `count` / `limit` with Python's default of 10 and cap of 20.
#[must_use]
pub fn search_count(count: Option<&str>, limit: Option<&str>) -> u32 {
    count
        .or(limit)
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_SEARCH_COUNT)
        .min(MAX_SEARCH_COUNT)
}

// ─── T4395 — research routes, broadcast stream, report provenance ──────────

/// The fifteen routes from `routes/research/research_routes.py:259-635`.
pub const RESEARCH_ROUTES: [Route; 15] = [
    Route {
        method: HttpMethod::Get,
        path: "/api/research/active",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/research/status/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/cancel/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/result/{session_id}",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/research/report/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/{session_id}/hide-image",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/{session_id}/unhide-images",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/research/library",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/research/detail/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/{session_id}/archive",
    },
    Route {
        method: HttpMethod::Delete,
        path: "/api/research/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/start",
    },
    Route {
        method: HttpMethod::Get,
        path: "/api/research/stream/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/result-peek/{session_id}",
    },
    Route {
        method: HttpMethod::Post,
        path: "/api/research/spinoff/{session_id}",
    },
];

/// The polling interval in `research_routes.py:605`, recorded for comparison.
pub const LEGACY_POLL_INTERVAL_MS: u32 = 1500;

/// How a research SSE stream learns that progress changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamWake {
    /// Wake on a `broadcast` message from the research loop.
    BroadcastChannel,
    /// The Python 1.5-second polling loop — deliberately not the port.
    TimerPoll,
}

/// The chosen replacement for the Python poll (`research_routes.py:586-605`).
pub const RESEARCH_STREAM_WAKE: StreamWake = StreamWake::BroadcastChannel;

/// One status observation from `research_handler.get_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResearchStatus<'a> {
    /// `status.get("status", "")`.
    pub status: &'a str,
    /// Opaque serialised `status.get("progress", {})`, used for equality only.
    pub progress: &'a str,
    /// `research_handler._active_tasks[session_id]["result"]` on failure.
    pub result: Option<&'a str>,
}

/// One SSE frame from the Python stream generator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamFrame {
    /// `{"status": "not_found"}`, then the stream ends.
    NotFound,
    /// `{"status": st, **progress}` when progress changed.
    Progress {
        /// The current research status.
        status: String,
    },
    /// `{"status": st, "final": true}`, then the stream ends.
    Final {
        /// The terminal status.
        status: String,
        /// Error text on `status == "error"`, truncated to 500 characters.
        error: Option<String>,
    },
}

/// Python's `str(result)[:500]`, counted in characters, not UTF-8 bytes.
#[must_use]
pub fn final_error(result: &str) -> String {
    result.chars().take(500).collect()
}

/// The frames a stream emits for one observation, in Python order.
///
/// A running observation with unchanged progress emits nothing and then waits
/// on the broadcast channel; no timer is involved.
#[must_use]
pub fn stream_frames(
    current: Option<ResearchStatus<'_>>,
    previous_progress: Option<&str>,
) -> Vec<StreamFrame> {
    let Some(current) = current else {
        return vec![StreamFrame::NotFound];
    };
    let mut frames = Vec::with_capacity(2);
    if Some(current.progress) != previous_progress {
        frames.push(StreamFrame::Progress {
            status: current.status.to_owned(),
        });
    }
    if current.status != "running" {
        let error = if current.status == "error" {
            current.result.map(final_error)
        } else {
            None
        };
        frames.push(StreamFrame::Final {
            status: current.status.to_owned(),
            error,
        });
    }
    frames
}

/// Headings skipped by `_extract_report_title` (`visual_report.py:1675-1681`).
pub const GENERIC_REPORT_HEADINGS: [&str; 15] = [
    "report",
    "deep research report",
    "research",
    "executive summary",
    "summary",
    "tl;dr",
    "introduction",
    "overview",
    "abstract",
    "findings",
    "key findings",
    "results",
    "conclusion",
    "conclusions",
    "table of contents",
];

/// Maximum title length before Python appends `...` (`visual_report.py:1747`).
pub const REPORT_TITLE_MAX_CHARS: usize = 120;

/// Extracts the visual report title from the first non-generic h1/h2.
///
/// H1 wins over h2; within one level the earliest heading wins. The chosen
/// heading line is removed from the returned body so the hero does not repeat
/// it. A generic-only or empty report keeps `fallback` and its whole body.
#[must_use]
pub fn report_title(markdown: &str, fallback: &str) -> (String, String) {
    let mut best: Option<(u8, usize, &str)> = None;
    for (line_index, line) in markdown.lines().enumerate() {
        let Some((level, text)) = line
            .strip_prefix("# ")
            .map(|text| (1_u8, text))
            .or_else(|| line.strip_prefix("## ").map(|text| (2_u8, text)))
        else {
            continue;
        };
        let title = text.trim_end_matches('#').trim();
        if title.is_empty()
            || GENERIC_REPORT_HEADINGS.contains(&title.to_ascii_lowercase().as_str())
        {
            continue;
        }
        if best
            .is_none_or(|(best_level, best_line, _)| (level, line_index) < (best_level, best_line))
        {
            best = Some((level, line_index, title));
        }
    }
    let Some((_, chosen_line, title)) = best else {
        return (fallback.to_owned(), markdown.to_owned());
    };
    let mut short = title
        .chars()
        .take(REPORT_TITLE_MAX_CHARS)
        .collect::<String>();
    if title.chars().count() > REPORT_TITLE_MAX_CHARS {
        short.push_str("...");
    }
    let body = markdown
        .lines()
        .enumerate()
        .filter(|(line_index, _)| *line_index != chosen_line)
        .map(|(_, line)| line)
        .collect::<Vec<_>>()
        .join("\n");
    (short, body.trim_start().to_owned())
}

/// Exact image URL blocklisted at `visual_report.py:1764-1766`.
pub const IMAGE_BLOCKLIST: [&str; 1] = ["cdn.shopify.com/s/files/1/0179/4388/7926/files/icon.png"];

/// Image suffixes skipped verbatim at `visual_report.py:1774`.
pub const REPORT_IMAGE_SKIP_SUFFIXES: [&str; 3] = [".svg", ".ico", ".gif"];

/// One source's OG image (`sources[i]["image"]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReportSource<'a> {
    /// The source's image URL; an empty value contributes no provenance.
    pub image: &'a str,
}

/// Whether a URL points at an icon/logo/favicon asset.
///
/// The token must end at a path-segment or basename boundary, so a photo whose
/// slug contains `icon` or `logo` is kept (`visual_report.py:1714-1725`).
#[must_use]
pub fn is_icon_logo_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    for token in ["/icon", "/logo", "/favicon"] {
        let mut offset = 0;
        while let Some(relative) = lower[offset..].find(token) {
            let start = offset + relative;
            let after = start + token.len();
            if lower[after..]
                .chars()
                .next()
                .is_none_or(|c| matches!(c, '.' | '_' | '/' | '-'))
            {
                return true;
            }
            offset = after;
        }
    }
    false
}

/// Images eligible for the visual report, in source order and deduplicated.
///
/// Only HTTPS source images are eligible: the report renders untrusted crawled
/// content, so an inferred or user-invented image is not provenance. Explicitly
/// hidden images, raster-only junk suffixes, the exact blocklist and icon/logo
/// URLs are skipped (`visual_report.py:1763-1778`).
#[must_use]
pub fn provenance_images<'a>(sources: &'a [ReportSource<'a>], hidden: &[&str]) -> Vec<&'a str> {
    let mut accepted: Vec<&'a str> = Vec::new();
    for source in sources {
        let image = source.image;
        if !image.starts_with("https://")
            || hidden.contains(&image)
            || REPORT_IMAGE_SKIP_SUFFIXES
                .iter()
                .any(|suffix| image.ends_with(suffix))
            || IMAGE_BLOCKLIST
                .iter()
                .any(|blocked| image.contains(blocked))
            || is_icon_logo_url(image)
            || accepted.contains(&image)
        {
            continue;
        }
        accepted.push(image);
    }
    accepted
}

/// The hero is the first provenance image, never an invented one.
#[must_use]
pub fn hero_image<'a>(images: &[&'a str]) -> Option<&'a str> {
    images.first().copied()
}

/// How untrusted report markdown becomes the served HTML page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportHtmlPolicy {
    /// Markdown conversion followed by the `nh3`/`ammonia` allowlist.
    SanitizeAllowlist,
    /// Serve generated markup verbatim — forbidden for LLM/crawled content.
    Raw,
}

/// The report policy required by `src/visual_report.py` (F196).
pub const REPORT_HTML_POLICY: ReportHtmlPolicy = ReportHtmlPolicy::SanitizeAllowlist;

// ─── T4396 — the 11 housekeeping defaults and scheduler loops ──────────────

/// How one built-in housekeeping task is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HousekeepingTrigger<'a> {
    /// `trigger_type: "event"` with a threshold of five observations.
    Event {
        /// `trigger_event`, e.g. `session_created`.
        event: &'a str,
        /// `trigger_count`, always five in the canonical set.
        count: u8,
    },
    /// `schedule: "cron"` with a cron expression and `ship_paused: True`.
    Cron {
        /// `cron_expression`.
        expression: &'a str,
    },
}

/// One row of `HOUSEKEEPING_DEFAULTS` (`src/task_scheduler.py:251-263`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HousekeepingDefault<'a> {
    /// The action, which is the built-in's identity.
    pub action: &'a str,
    /// The display name.
    pub name: &'a str,
    /// The trigger definition.
    pub trigger: HousekeepingTrigger<'a>,
    /// Older display names that must be renamed to `name`.
    pub legacy_names: &'a [&'a str],
    /// Deprecated cron expressions that must be migrated.
    pub old_cron_expressions: &'a [&'a str],
}

impl HousekeepingDefault<'_> {
    /// All six cron defaults ship paused; none of the event defaults do.
    #[must_use]
    pub const fn ship_paused(&self) -> bool {
        matches!(self.trigger, HousekeepingTrigger::Cron { .. })
    }
}

/// The canonical eleven defaults, in Python insertion order.
pub const HOUSEKEEPING_DEFAULTS: [HousekeepingDefault<'static>; 11] = [
    HousekeepingDefault {
        action: "tidy_sessions",
        name: "Chat Sessions Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "session_created",
            count: 5,
        },
        legacy_names: &["Tidy Chat Sessions"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "tidy_documents",
        name: "Documents Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "document_created",
            count: 5,
        },
        legacy_names: &["Tidy Documents"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "consolidate_memory",
        name: "Memory Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "memory_added",
            count: 5,
        },
        legacy_names: &["Tidy Memory"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "tidy_research",
        name: "Research Tidy",
        trigger: HousekeepingTrigger::Event {
            event: "research_completed",
            count: 5,
        },
        legacy_names: &["Tidy Research"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "summarize_emails",
        name: "Email (Summary)",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 */2 * * *",
        },
        legacy_names: &["Tidy Email (Summary)"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "draft_email_replies",
        name: "Email AI Auto Reply",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 */2 * * *",
        },
        legacy_names: &["Tidy Email (Replies)", "AI Auto Reply"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "email_auto_translate",
        name: "Email Auto Translate",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 */2 * * *",
        },
        legacy_names: &["Auto-translate Emails", "Auto Translate Email"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "extract_email_events",
        name: "Email Calendar Events",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 */1 * * *",
        },
        legacy_names: &["Email → Calendar Events"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "classify_events",
        name: "Calendar Classify Events",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 6,18 * * *",
        },
        legacy_names: &["Classify Calendar Events"],
        old_cron_expressions: &[],
    },
    HousekeepingDefault {
        action: "check_email_urgency",
        name: "Email Tags",
        trigger: HousekeepingTrigger::Cron {
            expression: "0 * * * *",
        },
        legacy_names: &["Email Triage", "Urgent Email"],
        old_cron_expressions: &["*/15 * * * *"],
    },
    HousekeepingDefault {
        action: "audit_skills",
        name: "Skills Audit",
        trigger: HousekeepingTrigger::Event {
            event: "skill_added",
            count: 5,
        },
        legacy_names: &["Audit Skills"],
        old_cron_expressions: &[],
    },
];

/// The five event-triggered actions, in Python order.
pub const HOUSEKEEPING_EVENT_ACTIONS: [&str; 5] = [
    "tidy_sessions",
    "tidy_documents",
    "consolidate_memory",
    "tidy_research",
    "audit_skills",
];

/// The six cron actions, in Python order; every one ships paused.
pub const HOUSEKEEPING_CRON_ACTIONS: [&str; 6] = [
    "summarize_emails",
    "draft_email_replies",
    "email_auto_translate",
    "extract_email_events",
    "classify_events",
    "check_email_urgency",
];

/// Actions retired by `RETIRED_HOUSEKEEPING_ACTIONS` (`task_scheduler.py:265-269`).
pub const RETIRED_HOUSEKEEPING_ACTIONS: [&str; 3] =
    ["tidy_calendar", "tidy_email_inbox", "mark_email_boundaries"];

/// Which family a task action belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerClassification {
    /// One of the five threshold-driven defaults.
    Event,
    /// One of the six cron defaults.
    Cron,
    /// Explicitly retired; never re-seeded.
    Retired,
    /// Not a canonical action; fail closed rather than guessing.
    Unknown,
}

/// Classifies a task action without reading settings or the database.
#[must_use]
pub fn classify_housekeeping(action: &str) -> TriggerClassification {
    if RETIRED_HOUSEKEEPING_ACTIONS.contains(&action) {
        return TriggerClassification::Retired;
    }
    let Some(default) = HOUSEKEEPING_DEFAULTS
        .iter()
        .find(|default| default.action == action)
    else {
        return TriggerClassification::Unknown;
    };
    match default.trigger {
        HousekeepingTrigger::Event { .. } => TriggerClassification::Event,
        HousekeepingTrigger::Cron { .. } => TriggerClassification::Cron,
    }
}

/// The two scheduler loops the defaults require.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedulerLoop {
    /// `event_bus` threshold crossing writes `next_run`.
    EventThreshold,
    /// The cron tick evaluates an expression.
    CronTick,
}

/// Which loop services one canonical default.
#[must_use]
pub fn scheduler_loop(default: &HousekeepingDefault<'_>) -> SchedulerLoop {
    match default.trigger {
        HousekeepingTrigger::Event { .. } => SchedulerLoop::EventThreshold,
        HousekeepingTrigger::Cron { .. } => SchedulerLoop::CronTick,
    }
}

// ─── T4397 — GET /api/conversations/topics ──────────────────────────────────

/// The single route at `routes/history/history_routes.py:655-662`.
pub const CONVERSATIONS_TOPICS_ROUTE: Route = Route {
    method: HttpMethod::Get,
    path: "/api/conversations/topics",
};

/// Python's `HTTPException(500, f"Topic analysis failed: {e}")` prefix.
pub const TOPICS_FAILURE_PREFIX: &str = "Topic analysis failed: ";

/// What the handler forwards as `analyze_topics(..., owner=user or None)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopicsAuthorization<'a> {
    /// A resolved user is forwarded verbatim.
    Owner(&'a str),
    /// `require_user` returned no user: `None`, so `analyze_topics` fails closed.
    Anonymous,
}

/// Applies Python's `user or None` before the analyzer sees the owner.
#[must_use]
pub fn topics_authorization(user: Option<&str>) -> TopicsAuthorization<'_> {
    match user.filter(|name| !name.is_empty()) {
        Some(name) => TopicsAuthorization::Owner(name),
        None => TopicsAuthorization::Anonymous,
    }
}

/// The whole route decision: delegate to the existing pure analyzer.
///
/// Loading sessions and authenticating the caller belong to the route; this
/// function takes already-hydrated sessions and pins the owner forwarded to
/// [`analyze_topics`].
#[must_use]
pub fn conversations_topics(sessions: &[Session], user: Option<&str>) -> TopicAnalysis {
    let owner = match topics_authorization(user) {
        TopicsAuthorization::Owner(name) => Some(name),
        TopicsAuthorization::Anonymous => None,
    };
    analyze_topics(sessions, owner)
}

// ─── T4398 — typed email output-target capability ──────────────────────────

/// Whether an advertised output target can actually be delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputCapability {
    /// The target is deliverable in this build.
    Available,
    /// Deliberately disabled; callers get the status and reason, never success.
    Disabled {
        /// HTTP status returned when a caller selects this target.
        status: u16,
        /// Human-readable, secret-free reason.
        reason: &'static str,
    },
}

/// F204: the `email` target of `routes/task/task_routes.py:989`.
///
/// Phase 15 owns SMTP delivery; until it lands the honest answer is 501 with a
/// reason, not a stored task that claims to have sent mail.
pub const EMAIL_OUTPUT_CAPABILITY: OutputCapability = OutputCapability::Disabled {
    status: 501,
    reason: "Email task output needs Phase 15 SMTP delivery; not available in this build",
};

/// One row of `GET /meta/output-targets` (`task_routes.py:986-990`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputTargetSpec<'a> {
    /// The wire value.
    pub value: &'a str,
    /// UI label.
    pub label: &'a str,
    /// UI description.
    pub description: &'a str,
    /// Delivery capability in this build.
    pub capability: OutputCapability,
}

/// The three built-in targets from `task_routes.py`, with honest capabilities.
pub const OUTPUT_TARGETS: [OutputTargetSpec<'static>; 3] = [
    OutputTargetSpec {
        value: "session",
        label: "Session",
        description: "Save result to a chat session",
        capability: OutputCapability::Available,
    },
    OutputTargetSpec {
        value: "notification",
        label: "Notification",
        description: "Push a browser notification with the result (also saved to the session for history)",
        capability: OutputCapability::Available,
    },
    OutputTargetSpec {
        value: "email",
        label: "Email me",
        description: "Send result through your configured SMTP account",
        capability: EMAIL_OUTPUT_CAPABILITY,
    },
];

/// Delivery verbs from `task_routes.py:996`.
pub const DELIVERY_VERBS: [&str; 7] = [
    "send", "notify", "post", "publish", "draft", "dispatch", "deliver",
];

/// Read/non-delivery words excluded at `task_routes.py:997-1000`.
pub const NON_DELIVERY_WORDS: [&str; 14] = [
    "search", "list", "get", "find", "read", "fetch", "view", "tag", "label", "move", "archive",
    "delete", "mark", "schedule",
];

/// Whether a dynamic MCP tool name is an outbound-delivery tool.
#[must_use]
pub fn is_delivery_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !NON_DELIVERY_WORDS.iter().any(|word| lower.contains(word))
        && DELIVERY_VERBS.iter().any(|verb| lower.contains(verb))
}

/// The resolved semantics of a task's `output_target` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputTarget {
    /// Built-in session target.
    Session,
    /// Built-in browser-notification target.
    Notification,
    /// Built-in email target, carrying its honest capability.
    Email(OutputCapability),
    /// A qualified MCP tool with a delivery verb.
    DeliveryTool,
    /// Unknown target: refuse it rather than treating it as success.
    Unknown,
}

/// Resolves an `output_target` value without contacting the tool registry.
#[must_use]
pub fn resolve_output_target(value: &str) -> OutputTarget {
    match value {
        "session" => OutputTarget::Session,
        "notification" => OutputTarget::Notification,
        "email" => OutputTarget::Email(EMAIL_OUTPUT_CAPABILITY),
        tool if is_delivery_tool(tool) => OutputTarget::DeliveryTool,
        _ => OutputTarget::Unknown,
    }
}

// ─── T4407 — the 14 sidecar tables and the DDL gap ──────────────────────────

/// The 14 raw tables created in `data/scheduled_emails.db`.
///
/// Thirteen are created by `routes/email_helpers.py:699-942`, `sender_signatures`
/// by `:636-682` and `email_away_replies` by `routes/email_pollers.py:207-227`.
/// `email_accounts` lives in `app.db` and must not be counted here.
pub const SIDECAR_TABLES: [&str; 14] = [
    "scheduled_emails",
    "email_summaries",
    "email_ai_replies",
    "email_translations",
    "email_tags",
    "email_calendar_extractions",
    "email_urgency_alerts",
    "email_event_seen",
    "email_message_index",
    "email_body_preview_cache",
    "email_attachment_metadata_cache",
    "email_boundaries",
    "sender_signatures",
    "email_away_replies",
];

/// The state of Rust DDL for the sidecar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidecarDdlStatus {
    /// A store migration creates all fourteen tables.
    Present,
    /// No Rust DDL/migration creates them.
    Missing {
        /// Why the gap is recorded rather than papered over.
        reason: &'static str,
    },
}

/// Honest current state: `crates/store/src/schema.rs:32-44` migrates `app.db`
/// only (steps 0001–0003) and owns no sidecar DDL (T4308/T4407).
pub const SIDECAR_DDL_STATUS: SidecarDdlStatus = SidecarDdlStatus::Missing {
    reason: "store schema.rs has only the 0001-0003 app.db migrations; no Rust DDL \
             creates the 14 scheduled_emails.db tables",
};

/// Names created by `CREATE TABLE [IF NOT EXISTS]` statements in `ddl`.
fn created_table_names(ddl: &str) -> HashSet<String> {
    let lower = ddl.to_ascii_lowercase();
    let tokens = lower
        .split(|c: char| c.is_ascii_whitespace() || c == '(')
        .collect::<Vec<_>>();
    tokens
        .iter()
        .enumerate()
        .filter_map(|(index, token)| {
            if *token != "create" || tokens.get(index + 1) != Some(&"table") {
                return None;
            }
            let name = tokens
                .get(index + 2..)?
                .iter()
                .find(|token| !matches!(**token, "if" | "not" | "exists"))?;
            Some(
                name.trim_matches(|c: char| matches!(c, '"' | '`' | '\'' | '[' | ']'))
                    .to_owned(),
            )
        })
        .collect()
}

/// The canonical tables a DDL script still has to create.
///
/// An empty result means complete coverage. Checking names rather than merely
/// counting statements catches a missing table that another statement
/// accidentally duplicates.
#[must_use]
pub fn sidecar_ddl_missing(ddl: &str) -> Vec<&'static str> {
    let present = created_table_names(ddl);
    SIDECAR_TABLES
        .iter()
        .copied()
        .filter(|table| !present.contains(*table))
        .collect()
}
