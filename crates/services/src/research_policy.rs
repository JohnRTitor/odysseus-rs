//! Pure research policies: source extraction, job clamps, endpoint fallback,
//! report-HTML allowlisting and SSE delivery.
//!
//! This module ports only the *decision* half of the deep-research stack. The
//! Python engine (`src/deep_research.py`) owns the search/read/synthesise loop
//! and the LLM calls; the handler (`src/research_handler.py`) owns the task
//! registry and the wall clock; the panel route
//! (`routes/research/research_routes.py`) owns the database. None of that is
//! reproduced here. Every function takes the values it needs as arguments and
//! returns a decision the owning layer applies, so nothing here reads a clock,
//! sleeps, spawns, queries a database or makes a network call.
//!
//! The behaviours pinned here are:
//!
//! * [`parse_sources`] — the `### Sources` section parser from
//!   `services/research/service.py:114-146`; only markdown links under a
//!   `##`/`### Sources` heading count, and duplicates are removed by URL;
//! * [`clamp_job_params`] and [`clamp_engine_params`] — the exact bounds and
//!   defaults from `ResearchStartRequest` (`research_routes.py:480-490`),
//!   `_bounded_int` (`src/research_handler.py:27-32,792-815`) and the
//!   `DeepResearcher` constructor (`src/deep_research.py:223-226`);
//! * [`select_endpoint`] — the ordered fallback chain at
//!   `research_routes.py:529-557`, including the owner-scoped explicit-id
//!   branch and its 404/400 outcomes;
//! * [`tag_decision`], [`attribute_decision`], [`url_is_safe`] and
//!   [`sanitize_report_html_policy`] — the report-HTML allowlist from
//!   `src/visual_report.py:32-47,68-100`. This is a *policy model*: the real
//!   renderer uses `ammonia` with this allowlist, not this small scanner;
//! * [`stream_decision`] — the broadcast-versus-poll decision behind the
//!   `< 200 ms` latency budget (the old 1.5 s poll is gone).

#![deny(missing_docs)]

// ─── T1200 — `### Sources` section parsing ──────────────────────────────────

/// One curated source link from the report's `### Sources` section.
///
/// The handler emits `- [title](url)` bullets; markdown source links carry no
/// snippet, so [`ResearchSource::snippet`] is empty just as it is on the
/// Python service's dict path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResearchSource {
    /// The deduplicated, trimmed link target.
    pub url: String,
    /// The trimmed link label.
    pub title: String,
    /// Always empty for markdown source links.
    pub snippet: String,
}

/// Heading text that switches source extraction on or off.
const SOURCES_HEADING: &str = "sources";

/// True when a stripped markdown line is a heading that controls whether
/// subsequent lines are sources.
///
/// Python tests `stripped.startswith("###") or stripped.startswith("##")`, so
/// a single-`#` heading is deliberately not a section boundary; two or more
/// hashes are, whatever follows them.
fn is_section_heading(stripped: &str) -> bool {
    stripped.starts_with("##")
}

/// Extracts curated sources from the `### Sources` section of a report.
///
/// Mirrors `ResearchService._parse_sources`: every `##`/`###` heading resets
/// the in-section flag (case-insensitively), so multiple sections work and a
/// later non-sources section stops extraction. Inline links in the body are
/// never mistaken for sources. Lines are matched as
/// `^\s*-\s*\[title\]\((url)\)\s*$`; malformed lines are skipped, and a URL
/// that is empty after trimming or already seen is dropped.
#[must_use]
pub fn parse_sources(report: &str) -> Vec<ResearchSource> {
    let mut sources = Vec::new();
    let mut seen: Vec<&str> = Vec::new();
    let mut in_sources = false;

    for line in report.lines() {
        let stripped = line.trim();
        if is_section_heading(stripped) {
            in_sources = heading_is_sources(stripped);
            continue;
        }
        if !in_sources {
            continue;
        }
        let Some((title, url)) = parse_source_link(stripped) else {
            continue;
        };
        let url = url.trim();
        if url.is_empty() || seen.contains(&url) {
            continue;
        }
        seen.push(url);
        sources.push(ResearchSource {
            url: url.to_owned(),
            title: title.trim().to_owned(),
            snippet: String::new(),
        });
    }
    sources
}

/// Compares a heading with `sources` the way Python's
/// `stripped.lower().lstrip("#").strip()` does.
fn heading_is_sources(stripped: &str) -> bool {
    stripped
        .trim_start_matches('#')
        .trim()
        .eq_ignore_ascii_case(SOURCES_HEADING)
}

/// Parses one `- [title](url)` bullet.
///
/// The first `]` delimits the title and the first `)` after `(` delimits the
/// URL, which makes embedded brackets on either side malformed rather than
/// greedy. Anything trailing the closing parenthesis (other than whitespace)
/// fails the match.
fn parse_source_link(line: &str) -> Option<(&str, &str)> {
    let after_dash = line.strip_prefix('-')?.trim_start();
    let (title, after_title) = after_dash.strip_prefix('[')?.split_once(']')?;
    let url_and_tail = after_title.strip_prefix('(')?;
    let (url, tail) = url_and_tail.split_once(')')?;
    if !tail.trim().is_empty() {
        return None;
    }
    Some((title, url))
}

// ─── T1201 — job lifecycle and parameter clamps ─────────────────────────────

/// `max_rounds = 0` means "auto": the engine gets the safety cap.
pub const AUTO_MAX_ROUNDS: u32 = 20;
/// Largest `max_rounds` accepted by the panel request (`le=20`).
pub const MAX_ROUNDS_CEILING: u32 = 20;
/// Default `max_time` from `ResearchStartRequest`.
pub const MAX_TIME_DEFAULT_SECS: u32 = 300;
/// Lower bound of `max_time` (`ge=60`).
pub const MAX_TIME_MIN_SECS: u32 = 60;
/// Upper bound of `max_time` (`le=1800`).
pub const MAX_TIME_MAX_SECS: u32 = 1800;
/// Lower bound of every LLM timeout (`minimum=15`).
pub const TIMEOUT_MIN_SECS: u32 = 15;
/// Upper bound of every LLM timeout (`maximum=3600`).
pub const TIMEOUT_MAX_SECS: u32 = 3600;
/// Handler/setting default for the extraction timeout.
pub const EXTRACTION_TIMEOUT_DEFAULT_SECS: u32 = 90;
/// `DeepResearcher` default for the planning timeout.
pub const PLANNING_TIMEOUT_DEFAULT_SECS: u32 = 90;
/// `DeepResearcher` default for the query timeout.
pub const QUERY_TIMEOUT_DEFAULT_SECS: u32 = 120;
/// Lower bound of page extraction concurrency.
pub const CONCURRENCY_MIN: u32 = 1;
/// Upper bound of page extraction concurrency.
pub const CONCURRENCY_MAX: u32 = 12;
/// Default page extraction concurrency.
pub const CONCURRENCY_DEFAULT: u32 = 3;
/// Setting default for the whole-run hard timeout.
pub const HARD_TIMEOUT_DEFAULT_SECS: u32 = 1800;
/// Smallest positive hard timeout; anything smaller is clamped up.
pub const HARD_TIMEOUT_MIN_SECS: u32 = 60;
/// Largest hard timeout; anything larger is clamped down.
pub const HARD_TIMEOUT_MAX_SECS: u32 = 86_400;
/// Floor of the engine's `min_rounds` (`max(2, max_rounds - 2)`).
pub const MIN_ROUNDS_FLOOR: u32 = 2;

/// Whole-run wall-clock cap; zero/negative settings disable it entirely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HardTimeout {
    /// No cap (`asyncio.wait_for(..., timeout=None)`).
    Unlimited,
    /// A positive cap, already clamped to `[60, 86400]` seconds.
    Bounded(u32),
}

/// All clamped parameters the research engine is started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobParams {
    /// Effective round cap; `20` for auto mode.
    pub max_rounds: u32,
    /// Earliest round at which the stop decision may fire.
    pub min_rounds: u32,
    /// Per-run soft time budget.
    pub max_time_secs: u32,
    /// Time allowed for one page extraction.
    pub extraction_timeout_secs: u32,
    /// Time allowed for the planning call.
    pub planning_timeout_secs: u32,
    /// Time allowed for a query-generation call.
    pub query_timeout_secs: u32,
    /// Number of pages read in parallel.
    pub extraction_concurrency: u32,
    /// Whole-run hard wall-clock cap.
    pub hard_timeout: HardTimeout,
}

/// Unclamped inputs at the API/setting boundary.
///
/// `None` means the field was omitted (a Python `None` or an unparseable
/// setting), which selects that field's default. Values are signed because
/// callers can supply zero and negatives; every one is clamped, never
/// rejected outright.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RawJobParams {
    /// Requested round cap; `0` means auto.
    pub max_rounds: Option<i64>,
    /// Requested soft time budget.
    pub max_time_secs: Option<i64>,
    /// Requested extraction timeout.
    pub extraction_timeout_secs: Option<i64>,
    /// Requested planning timeout.
    pub planning_timeout_secs: Option<i64>,
    /// Requested query timeout.
    pub query_timeout_secs: Option<i64>,
    /// Requested extraction concurrency.
    pub extraction_concurrency: Option<i64>,
    /// Setting for the whole-run hard timeout; `<= 0` disables it.
    pub hard_timeout_secs: Option<i64>,
}

impl RawJobParams {
    /// Sets the requested round cap.
    #[must_use]
    pub const fn with_max_rounds(mut self, value: i64) -> Self {
        self.max_rounds = Some(value);
        self
    }

    /// Sets the requested soft time budget.
    #[must_use]
    pub const fn with_max_time_secs(mut self, value: i64) -> Self {
        self.max_time_secs = Some(value);
        self
    }

    /// Sets the requested extraction timeout.
    #[must_use]
    pub const fn with_extraction_timeout_secs(mut self, value: i64) -> Self {
        self.extraction_timeout_secs = Some(value);
        self
    }

    /// Sets the requested planning timeout.
    #[must_use]
    pub const fn with_planning_timeout_secs(mut self, value: i64) -> Self {
        self.planning_timeout_secs = Some(value);
        self
    }

    /// Sets the requested query timeout.
    #[must_use]
    pub const fn with_query_timeout_secs(mut self, value: i64) -> Self {
        self.query_timeout_secs = Some(value);
        self
    }

    /// Sets the requested extraction concurrency.
    #[must_use]
    pub const fn with_extraction_concurrency(mut self, value: i64) -> Self {
        self.extraction_concurrency = Some(value);
        self
    }

    /// Sets the whole-run hard timeout setting.
    #[must_use]
    pub const fn with_hard_timeout_secs(mut self, value: i64) -> Self {
        self.hard_timeout_secs = Some(value);
        self
    }
}

/// Clamps a signed boundary value to `[minimum, maximum]`, using `default`
/// only when the value is absent.
fn bounded(value: Option<i64>, default: u32, minimum: u32, maximum: u32) -> u32 {
    let signed = value.unwrap_or(i64::from(default));
    let clamped = signed.clamp(i64::from(minimum), i64::from(maximum));
    u32::try_from(clamped).unwrap_or(default)
}

/// Clamps all handler/route parameters into the values the engine receives.
///
/// Defaults and bounds are the Python ones: `max_time` is `300` in `[60,
/// 1800]`, the timeouts are `90` in `[15, 3600]`, concurrency is `3` in `[1,
/// 12]`, and `max_rounds = 0` becomes the `20`-round auto cap. Planning and
/// query timeouts default to the *clamped* extraction timeout, as in
/// `research_handler.py:804-815`.
#[must_use]
pub fn clamp_job_params(raw: RawJobParams) -> JobParams {
    let requested_rounds = bounded(raw.max_rounds, 0, 0, MAX_ROUNDS_CEILING);
    let max_rounds = if requested_rounds == 0 {
        AUTO_MAX_ROUNDS
    } else {
        requested_rounds
    };
    let extraction_timeout_secs = bounded(
        raw.extraction_timeout_secs,
        EXTRACTION_TIMEOUT_DEFAULT_SECS,
        TIMEOUT_MIN_SECS,
        TIMEOUT_MAX_SECS,
    );
    JobParams {
        max_rounds,
        min_rounds: max_rounds.saturating_sub(2).max(MIN_ROUNDS_FLOOR),
        max_time_secs: bounded(
            raw.max_time_secs,
            MAX_TIME_DEFAULT_SECS,
            MAX_TIME_MIN_SECS,
            MAX_TIME_MAX_SECS,
        ),
        extraction_timeout_secs,
        planning_timeout_secs: bounded(
            raw.planning_timeout_secs,
            extraction_timeout_secs,
            TIMEOUT_MIN_SECS,
            TIMEOUT_MAX_SECS,
        ),
        query_timeout_secs: bounded(
            raw.query_timeout_secs,
            extraction_timeout_secs,
            TIMEOUT_MIN_SECS,
            TIMEOUT_MAX_SECS,
        ),
        extraction_concurrency: bounded(
            raw.extraction_concurrency,
            CONCURRENCY_DEFAULT,
            CONCURRENCY_MIN,
            CONCURRENCY_MAX,
        ),
        hard_timeout: match raw
            .hard_timeout_secs
            .unwrap_or(i64::from(HARD_TIMEOUT_DEFAULT_SECS))
        {
            value if value <= 0 => HardTimeout::Unlimited,
            value => HardTimeout::Bounded(bounded(
                Some(value),
                HARD_TIMEOUT_DEFAULT_SECS,
                HARD_TIMEOUT_MIN_SECS,
                HARD_TIMEOUT_MAX_SECS,
            )),
        },
    }
}

/// Clamps one `DeepResearcher` timeout using Python's `min(max_, max(min_,
/// int(value or default)))` semantics.
///
/// Unlike the handler's `_bounded_int`, an explicit `0` is falsy in Python and
/// therefore selects the constructor default (`90`/`90`/`120`) rather than the
/// lower bound.
#[must_use]
pub fn clamp_engine_timeout(value: Option<i64>, default_secs: u32) -> u32 {
    match value {
        None | Some(0) => default_secs,
        Some(_) => bounded(value, default_secs, TIMEOUT_MIN_SECS, TIMEOUT_MAX_SECS),
    }
}

/// Clamps page extraction concurrency the way the `DeepResearcher`
/// constructor does: `0` means the default `3`, not the lower bound.
#[must_use]
pub fn clamp_engine_concurrency(value: Option<i64>) -> u32 {
    match value {
        None | Some(0) => CONCURRENCY_DEFAULT,
        Some(_) => bounded(value, CONCURRENCY_DEFAULT, CONCURRENCY_MIN, CONCURRENCY_MAX),
    }
}

/// Engine-level defaults and bounds applied by the `DeepResearcher`
/// constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineParams {
    /// Extraction timeout in seconds.
    pub extraction_timeout_secs: u32,
    /// Planning timeout in seconds.
    pub planning_timeout_secs: u32,
    /// Query-generation timeout in seconds.
    pub query_timeout_secs: u32,
    /// Page extraction concurrency.
    pub extraction_concurrency: u32,
}

/// Clamps the four constructor values with `int(value or default)` semantics.
#[must_use]
pub fn clamp_engine_params(raw: RawJobParams) -> EngineParams {
    EngineParams {
        extraction_timeout_secs: clamp_engine_timeout(
            raw.extraction_timeout_secs,
            EXTRACTION_TIMEOUT_DEFAULT_SECS,
        ),
        planning_timeout_secs: clamp_engine_timeout(
            raw.planning_timeout_secs,
            PLANNING_TIMEOUT_DEFAULT_SECS,
        ),
        query_timeout_secs: clamp_engine_timeout(
            raw.query_timeout_secs,
            QUERY_TIMEOUT_DEFAULT_SECS,
        ),
        extraction_concurrency: clamp_engine_concurrency(raw.extraction_concurrency),
    }
}

/// Terminal or in-flight phase of a background research job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobPhase {
    /// The background task is still running.
    Running,
    /// The report (possibly partial) was saved.
    Done,
    /// No partial report existed when the job failed or timed out.
    Error,
    /// The job was cancelled by the caller.
    Cancelled,
}

/// Whether a failed/timed-out job has an evolving report worth saving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartialResult {
    /// A partial report exists: save it and mark the job `Done`.
    Available,
    /// Nothing usable was produced: mark the job `Error`.
    Absent,
}

/// How a running job ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobEvent {
    /// The engine returned a full report.
    Completed,
    /// The wait-for timeout expired.
    TimedOut(PartialResult),
    /// The engine raised an exception.
    Failed(PartialResult),
    /// Cancellation was requested.
    Cancelled,
}

/// A job that can still be terminated.
///
/// The type has no public constructor beyond [`RunningJob::new`] and every
/// transition consumes it, so a finished job cannot be finished twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RunningJob {
    complete: (),
}

impl RunningJob {
    /// Starts a fresh running job.
    #[must_use]
    pub const fn new() -> Self {
        Self { complete: () }
    }

    /// Consumes the running job and records its terminal phase.
    ///
    /// A timeout or exception with a usable evolving report is saved and
    /// becomes `Done`; without one it becomes `Error`. This mirrors
    /// `research_handler.py:356-401`.
    #[must_use]
    pub const fn finish(self, event: JobEvent) -> FinishedJob {
        let phase = match event {
            JobEvent::Completed
            | JobEvent::TimedOut(PartialResult::Available)
            | JobEvent::Failed(PartialResult::Available) => JobPhase::Done,
            JobEvent::TimedOut(PartialResult::Absent) | JobEvent::Failed(PartialResult::Absent) => {
                JobPhase::Error
            }
            JobEvent::Cancelled => JobPhase::Cancelled,
        };
        FinishedJob { phase }
    }
}

/// A job whose terminal phase has already been recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FinishedJob {
    phase: JobPhase,
}

impl FinishedJob {
    /// The recorded terminal phase.
    #[must_use]
    pub const fn phase(self) -> JobPhase {
        self.phase
    }
}

/// One-shot guard around the persistence callback.
///
/// The handler's `_guarded_complete` ignores every call after the first, so a
/// timeout branch and an exception branch cannot persist the same job twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CompletionGuard {
    fired: bool,
}

impl CompletionGuard {
    /// Claims the single permitted completion; later claims return `false`.
    #[must_use]
    pub const fn claim(&mut self) -> bool {
        if self.fired {
            false
        } else {
            self.fired = true;
            true
        }
    }
}

/// What to do with a previous job for the same session when starting a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartDecision {
    /// Nothing was running; start immediately.
    StartFresh,
    /// Cancel the previous running task before starting the new one.
    CancelPreviousThenStart,
}

/// Decides whether starting a job must cancel the previous one.
#[must_use]
pub const fn restart_decision(previous: Option<JobPhase>) -> RestartDecision {
    match previous {
        Some(JobPhase::Running) => RestartDecision::CancelPreviousThenStart,
        _ => RestartDecision::StartFresh,
    }
}

// ─── T1202 — endpoint fallback chain ────────────────────────────────────────

/// The five endpoint sources, in the exact order the panel route tries them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndpointSource {
    /// `resolve_endpoint("research", owner=...)`.
    Research,
    /// `resolve_endpoint("utility", owner=...)`.
    Utility,
    /// `resolve_endpoint("default", owner=...)` — the default chat model.
    Default,
    /// `resolve_endpoint("chat", owner=...)`.
    Chat,
    /// The caller's own enabled endpoint (plus legacy shared rows).
    OwnerScopedFirstEnabled,
}

/// The complete ordered fallback chain from `research_routes.py:529-555`.
pub const ENDPOINT_FALLBACK_ORDER: [EndpointSource; 5] = [
    EndpointSource::Research,
    EndpointSource::Utility,
    EndpointSource::Default,
    EndpointSource::Chat,
    EndpointSource::OwnerScopedFirstEnabled,
];

/// Whether one configured source yielded a usable endpoint and model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EndpointState {
    /// No usable endpoint/model from this source.
    #[default]
    Unavailable,
    /// Usable endpoint and model resolved.
    Available,
}

impl EndpointState {
    /// Whether this source resolved.
    #[must_use]
    pub const fn is_available(self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Which configured sources actually yielded a usable endpoint and model.
///
/// A source is only available when it is enabled, visible to the caller's
/// owner and has a usable chat model; those checks belong to the resolving
/// layer, so this struct just carries their result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EndpointAvailability {
    /// Research setting resolved.
    pub research: EndpointState,
    /// Utility setting resolved.
    pub utility: EndpointState,
    /// Default chat setting resolved.
    pub default: EndpointState,
    /// Chat setting resolved.
    pub chat: EndpointState,
    /// An owner-scoped enabled endpoint was found.
    pub owner_scoped_first_enabled: EndpointState,
}

impl EndpointAvailability {
    /// Whether one specific source resolved.
    #[must_use]
    pub const fn enabled(self, source: EndpointSource) -> bool {
        match source {
            EndpointSource::Research => self.research.is_available(),
            EndpointSource::Utility => self.utility.is_available(),
            EndpointSource::Default => self.default.is_available(),
            EndpointSource::Chat => self.chat.is_available(),
            EndpointSource::OwnerScopedFirstEnabled => {
                self.owner_scoped_first_enabled.is_available()
            }
        }
    }
}

/// Outcome of resolving the endpoint for a research job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointDecision {
    /// A configured source in the fallback chain won.
    Chosen(EndpointSource),
    /// The caller supplied an endpoint id that resolved in their owner scope.
    ExplicitId,
    /// The caller supplied an endpoint id that was not visible/enabled (404).
    ExplicitNotFound,
    /// Nothing resolved at all (400: "No endpoints configured").
    NoneConfigured,
}

/// Chooses an endpoint from the exact fallback chain.
///
/// A caller-supplied endpoint id takes the dedicated owner-scoped branch: it
/// either resolves or is a 404. It never falls through to another source, and
/// in particular never borrows another user's private endpoint or API key.
#[must_use]
pub fn select_endpoint(
    availability: EndpointAvailability,
    explicit_endpoint_id: Option<&str>,
) -> EndpointDecision {
    if explicit_endpoint_id.is_some_and(|id| !id.is_empty()) {
        return if availability.owner_scoped_first_enabled.is_available() {
            EndpointDecision::ExplicitId
        } else {
            EndpointDecision::ExplicitNotFound
        };
    }
    ENDPOINT_FALLBACK_ORDER
        .into_iter()
        .find(|source| availability.enabled(*source))
        .map_or(EndpointDecision::NoneConfigured, EndpointDecision::Chosen)
}

// ─── T1210 — report HTML sanitisation policy ────────────────────────────────

/// Elements kept by the report renderer.
///
/// This is `nh3.ALLOWED_TAGS` plus the report's own formatting; active and
/// embedded-content elements are absent by construction.
pub const REPORT_ALLOWED_TAGS: &[&str] = &[
    "a",
    "abbr",
    "acronym",
    "area",
    "article",
    "aside",
    "b",
    "bdi",
    "bdo",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "dd",
    "del",
    "details",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hgroup",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "map",
    "mark",
    "nav",
    "ol",
    "p",
    "pre",
    "q",
    "rp",
    "rt",
    "rtc",
    "ruby",
    "s",
    "samp",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "th",
    "thead",
    "time",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
];

/// Elements whose entire content is discarded, not merely unwrapped.
pub const CLEAN_CONTENT_TAGS: &[&str] = &[
    "script", "style", "iframe", "object", "embed", "svg", "math", "template", "link", "meta",
    "base", "form", "input", "button", "video", "audio", "source", "track", "canvas", "noscript",
];

/// Attributes allowed on every element (`nh3`'s generic attributes).
pub const GENERIC_ALLOWED_ATTRS: &[&str] = &["lang", "title"];

/// Per-element attribute additions made by `src/visual_report.py:39-47`.
///
/// Every element also accepts [`GENERIC_ALLOWED_ATTRS`]. `id`, `class` and
/// `align` are added for heading anchors, codehilite/table styling and table
/// alignment; `a` and `img` keep their link/image attributes.
pub const REPORT_ALLOWED_ATTRS: &[(&str, &[&str])] = &[
    ("a", &["href", "hreflang", "title", "target", "rel"]),
    ("h1", &["id"]),
    ("h2", &["id"]),
    ("h3", &["id"]),
    ("h4", &["id"]),
    ("h5", &["id"]),
    ("h6", &["id"]),
    ("span", &["class"]),
    ("code", &["class"]),
    ("pre", &["class"]),
    ("div", &["class"]),
    ("table", &["class", "align", "char", "charoff", "summary"]),
    (
        "td",
        &[
            "class", "align", "char", "charoff", "colspan", "headers", "rowspan",
        ],
    ),
    (
        "th",
        &[
            "class", "align", "char", "charoff", "colspan", "headers", "rowspan", "scope",
        ],
    ),
    ("img", &["align", "alt", "height", "src", "width", "title"]),
    ("bdo", &["dir"]),
    ("blockquote", &["cite"]),
    ("col", &["align", "char", "charoff", "span"]),
    ("colgroup", &["align", "char", "charoff", "span"]),
    ("del", &["cite", "datetime"]),
    ("hr", &["align", "size", "width"]),
    ("ins", &["cite", "datetime"]),
    ("ol", &["start"]),
    ("q", &["cite"]),
    ("tbody", &["align", "char", "charoff"]),
    ("tfoot", &["align", "char", "charoff"]),
    ("thead", &["align", "char", "charoff"]),
    ("tr", &["align", "char", "charoff"]),
];

/// URL schemes `nh3` accepts in `href`/`src`-style attributes.
pub const REPORT_URL_SCHEMES: &[&str] = &[
    "bitcoin",
    "ftp",
    "ftps",
    "geo",
    "http",
    "https",
    "im",
    "irc",
    "ircs",
    "magnet",
    "mailto",
    "mms",
    "mx",
    "news",
    "nntp",
    "openpgp4fpr",
    "sip",
    "sms",
    "smsto",
    "ssh",
    "tel",
    "url",
    "webcal",
    "wtai",
    "xmpp",
];

/// HTML elements that never carry a closing tag.
const VOID_TAGS: &[&str] = &["area", "br", "col", "hr", "img", "wbr"];

/// Attributes whose value is a URL and must pass [`url_is_safe`].
const URL_ATTRS: &[&str] = &[
    "href",
    "src",
    "cite",
    "action",
    "formaction",
    "poster",
    "background",
    "xlink:href",
];

/// What to do with one element of untrusted report HTML.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlTagDecision {
    /// Keep the element (attributes are filtered separately).
    Keep,
    /// Drop the element and everything inside it.
    DropElementAndContent,
    /// Drop the tag but keep its children.
    Unwrap,
}

/// Decides the fate of one HTML element.
#[must_use]
pub const fn tag_decision(tag: &str) -> HtmlTagDecision {
    if contains_ci(CLEAN_CONTENT_TAGS, tag) {
        HtmlTagDecision::DropElementAndContent
    } else if contains_ci(REPORT_ALLOWED_TAGS, tag) {
        HtmlTagDecision::Keep
    } else {
        HtmlTagDecision::Unwrap
    }
}

/// What to do with one attribute of an allowed element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HtmlAttrDecision {
    /// Keep the attribute and its value.
    Keep,
    /// Drop the attribute; the element itself survives.
    Drop,
}

/// Decides the fate of one attribute, failing closed on unknowns.
///
/// Inline event handlers (`on*`), `style`, `srcset` and unsafe URL schemes are
/// always dropped. Every other attribute must be on the per-element list or
/// in [`GENERIC_ALLOWED_ATTRS`].
#[must_use]
pub fn attribute_decision(tag: &str, attr: &str, value: &str) -> HtmlAttrDecision {
    let name = attr.trim();
    if name.len() >= 2 && name.as_bytes()[..2].eq_ignore_ascii_case(b"on") {
        return HtmlAttrDecision::Drop;
    }
    if name.eq_ignore_ascii_case("style") || name.eq_ignore_ascii_case("srcset") {
        return HtmlAttrDecision::Drop;
    }
    if contains_ci(URL_ATTRS, name) && !url_is_safe(value) {
        return HtmlAttrDecision::Drop;
    }
    if contains_ci(GENERIC_ALLOWED_ATTRS, name) {
        return HtmlAttrDecision::Keep;
    }
    let allowed = REPORT_ALLOWED_ATTRS
        .iter()
        .find(|(element, _)| element.eq_ignore_ascii_case(tag))
        .map_or(&[][..], |(_, attrs)| *attrs);
    if contains_ci(allowed, name) {
        HtmlAttrDecision::Keep
    } else {
        HtmlAttrDecision::Drop
    }
}

/// True when a URL cannot smuggle script execution into the report page.
///
/// Relative URLs are safe. A colon introduces a scheme: it must be a plain
/// ASCII scheme from [`REPORT_URL_SCHEMES`], so `javascript:`, `data:` and
/// whitespace/control-character obfuscations are refused.
#[must_use]
pub fn url_is_safe(value: &str) -> bool {
    let Some(colon) = value.find(':') else {
        return !value.chars().any(char::is_control);
    };
    let scheme = &value[..colon];
    if scheme.is_empty()
        || scheme
            .chars()
            .any(|c| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
    {
        return false;
    }
    contains_ci(REPORT_URL_SCHEMES, scheme)
}

/// Case-insensitive membership test without allocating.
const fn contains_ci(haystack: &[&str], needle: &str) -> bool {
    let mut i = 0;
    while i < haystack.len() {
        if eq_ci(haystack[i], needle) {
            return true;
        }
        i += 1;
    }
    false
}

/// Case-insensitive ASCII equality.
const fn eq_ci(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    if left.len() != right.len() {
        return false;
    }
    let mut i = 0;
    while i < left.len() {
        if !left[i].eq_ignore_ascii_case(&right[i]) {
            return false;
        }
        i += 1;
    }
    true
}

/// Applies the report-HTML allowlist to a fragment.
///
/// This is a deliberately small *policy-model* scanner: it keeps allowed
/// elements and attributes, unwraps other tags, and discards active-content
/// elements together with their bodies. Attribute values are escaped on the
/// way out so entity-encoded schemes cannot be revived by the browser. The
/// production renderer must use `ammonia` with [`REPORT_ALLOWED_TAGS`] and
/// [`REPORT_ALLOWED_ATTRS`] for full HTML5 parsing; this function exists so the
/// policy itself can be pinned by dependency-free tests.
#[must_use]
pub fn sanitize_report_html_policy(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let Some(end) = after.find('>') else {
            // Unclosed markup: fail closed and discard the remainder.
            return out;
        };
        let token = &after[1..end];
        rest = &rest[open + end + 1..];
        if token.starts_with('!') || token.starts_with('?') {
            // Comment, doctype or processing instruction.
            continue;
        }
        let closing = token.starts_with('/');
        let body = token.trim_start().trim_start_matches('/');
        let name = element_name(body);
        if name.is_empty() {
            continue;
        }
        match tag_decision(name) {
            HtmlTagDecision::DropElementAndContent => {
                rest = skip_element_body(rest, name);
            }
            HtmlTagDecision::Unwrap => {}
            HtmlTagDecision::Keep => {
                if closing {
                    out.push_str("</");
                    out.push_str(name);
                    out.push('>');
                } else {
                    push_allowed_tag(
                        &mut out,
                        name,
                        body[name.len()..].trim(),
                        VOID_TAGS.contains(&name),
                    );
                }
            }
        }
    }
    out.push_str(rest);
    out
}

/// Returns the leading ASCII element name of a tag token.
fn element_name(token: &str) -> &str {
    let end = token
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .unwrap_or(token.len());
    &token[..end]
}

/// Skips past the closing tag of a discarded element.
fn skip_element_body<'a>(mut rest: &'a str, name: &str) -> &'a str {
    let mut depth = 1_usize;
    while let Some(open) = rest.find('<') {
        let after = &rest[open..];
        let Some(end) = after.find('>') else {
            return "";
        };
        let token = &after[1..end];
        let closing = token.starts_with('/');
        let body = token.trim_start().trim_start_matches('/');
        if eq_ci(element_name(body), name) {
            if closing {
                depth -= 1;
                if depth == 0 {
                    return &rest[open + end + 1..];
                }
            } else if !token.trim_end().ends_with('/') {
                depth += 1;
            }
        }
        rest = &rest[open + end + 1..];
    }
    ""
}

/// Writes one allowed opening tag with only its allowed attributes.
fn push_allowed_tag(out: &mut String, name: &str, attrs: &str, is_void: bool) {
    out.push('<');
    out.push_str(name);
    let mut remaining = attrs.trim();
    while !remaining.is_empty() {
        remaining = remaining.trim_start().trim_start_matches('/').trim_start();
        let name_end = remaining
            .find(|c: char| c.is_whitespace() || c == '=' || c == '/' || c == '>')
            .unwrap_or(remaining.len());
        if name_end == 0 {
            break;
        }
        let (attr, after_attr) = remaining.split_at(name_end);
        remaining = after_attr.trim_start();
        let (value, after_value) = if let Some(rest) = remaining.strip_prefix('=') {
            let rest = rest.trim_start();
            if let Some(quoted) = rest.strip_prefix('"') {
                let (value, tail) = quoted.split_once('"').unwrap_or((quoted, ""));
                (value, tail)
            } else if let Some(quoted) = rest.strip_prefix('\'') {
                let (value, tail) = quoted.split_once('\'').unwrap_or((quoted, ""));
                (value, tail)
            } else {
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '>')
                    .unwrap_or(rest.len());
                rest.split_at(end)
            }
        } else {
            ("", remaining)
        };
        remaining = after_value;
        if attribute_decision(name, attr, value) == HtmlAttrDecision::Keep {
            out.push(' ');
            out.push_str(attr);
            out.push_str("=\"");
            push_escaped_attr(out, value);
            out.push('"');
        }
    }
    if is_void {
        out.push_str(" />");
    } else {
        out.push('>');
    }
}

/// Escapes characters that could terminate an attribute or revive an entity.
fn push_escaped_attr(out: &mut String, value: &str) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

// ─── T1211 — SSE delivery policy ────────────────────────────────────────────

/// Maximum acceptable delay between a progress event and the client seeing it.
pub const STREAM_LATENCY_BUDGET_MS: u32 = 200;
/// Interval of the removed `asyncio.sleep(1.5)` polling loop.
pub const LEGACY_POLL_INTERVAL_MS: u32 = 1500;

/// How research progress reaches an SSE client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressDelivery {
    /// Push each event to subscribers over a broadcast channel.
    Broadcast,
    /// The removed 1.5 s status poll.
    Poll,
}

/// Decision for a proposed stream delivery mechanism.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamDecision {
    /// The delivery and observed latency fit the budget.
    Approved {
        /// The approved mechanism.
        delivery: ProgressDelivery,
    },
    /// Polling is forbidden regardless of timing.
    ForbiddenLegacyPoll,
    /// The mechanism is allowed but the observed latency misses the budget.
    BudgetExceeded {
        /// Measured one-way delivery latency.
        observed_ms: u32,
        /// The strict upper bound.
        budget_ms: u32,
    },
}

/// Applies the stream policy to an observed delivery latency.
///
/// The budget is strict: exactly `200 ms` fails, `199 ms` passes. Polling is
/// never admitted — its 1.5 s tick is an order of magnitude over the budget
/// and was replaced by broadcast fan-out.
#[must_use]
pub const fn stream_decision(
    delivery: ProgressDelivery,
    observed_latency_ms: u32,
) -> StreamDecision {
    match delivery {
        ProgressDelivery::Poll => StreamDecision::ForbiddenLegacyPoll,
        ProgressDelivery::Broadcast if observed_latency_ms < STREAM_LATENCY_BUDGET_MS => {
            StreamDecision::Approved {
                delivery: ProgressDelivery::Broadcast,
            }
        }
        ProgressDelivery::Broadcast => StreamDecision::BudgetExceeded {
            observed_ms: observed_latency_ms,
            budget_ms: STREAM_LATENCY_BUDGET_MS,
        },
    }
}

/// True when the removed poll could not possibly meet the latency budget.
#[must_use]
pub const fn poll_violates_budget() -> bool {
    LEGACY_POLL_INTERVAL_MS >= STREAM_LATENCY_BUDGET_MS
}

/// Progress phases emitted by the research loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressPhase {
    /// Endpoint probe before the run starts.
    Probing,
    /// Research-plan generation.
    Planning,
    /// Search-query round.
    Searching,
    /// Page fetch/extraction.
    Reading,
    /// Finding relevance analysis.
    Analyzing,
    /// Report synthesis.
    Writing,
    /// Non-fatal degradation notice.
    Warning,
    /// Fatal error notice.
    Error,
}

impl ProgressPhase {
    /// Whether a phase ends the stream rather than producing another event.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Error)
    }
}
