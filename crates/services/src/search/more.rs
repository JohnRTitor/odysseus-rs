//! More pure search decisions, ported from `services/search/providers.py`,
//! `services/search/core.py`, `services/search/content.py`,
//! `routes/search/search_routes.py` and `src/outbound_fetch.py`.
//!
//! Everything here is a **decision** over values supplied by the caller: no
//! network, no clock, no HTML parsing and no database. The HTTP adapters own
//! the sockets; this module owns the exact provider registry, the SafeSearch
//! translation, the SearXNG degradation ladder, the comprehensive-search
//! pipeline order, the citation-index bookkeeping, the content-format branch
//! and the per-hop redirect pinning contract. Keeping those decisions pure lets
//! the load-bearing invariants be pinned by deterministic tests.

#![deny(missing_docs)]

use {
    crate::net::{
        ssrf::{self, Policy, Resolver, SsrfError, ValidatedUrl},
        web_fetch_policy::may_redirect,
    },
    std::{collections::BTreeMap, net::IpAddr},
};

// ── T1100: the seven providers and their SafeSearch knobs ───────────────────

/// The seven entries of `PROVIDER_INFO`, in registry order.
///
/// The six real providers are usable by callers; [`Self::Disabled`] is the
/// explicit "search is off" setting. It is part of the registry (so a config
/// value is never silently misread as an unknown provider) but is filtered out
/// of the public provider list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    /// Self-hosted `SearXNG` JSON/HTML search; the only provider that needs a URL.
    Searxng,
    /// `Brave Search` API.
    Brave,
    /// `DuckDuckGo`, library path with an HTML fallback.
    DuckDuckGo,
    /// `Google PSE` (Programmable Search Engine).
    GooglePse,
    /// `Tavily` API.
    Tavily,
    /// `Serper` API.
    Serper,
    /// Search intentionally disabled by the administrator.
    Disabled,
}

impl Provider {
    /// Every registry entry, in the exact order of Python's `PROVIDER_INFO`.
    pub const ALL: [Self; 7] = [
        Self::Searxng,
        Self::Brave,
        Self::DuckDuckGo,
        Self::GooglePse,
        Self::Tavily,
        Self::Serper,
        Self::Disabled,
    ];

    /// The config value / route `id` for this provider.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Searxng => "searxng",
            Self::Brave => "brave",
            Self::DuckDuckGo => "duckduckgo",
            Self::GooglePse => "google_pse",
            Self::Tavily => "tavily",
            Self::Serper => "serper",
            Self::Disabled => "disabled",
        }
    }

    /// The human label shown in the admin UI and `/api/search/providers`.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Searxng => "SearXNG",
            Self::Brave => "Brave Search",
            Self::DuckDuckGo => "DuckDuckGo",
            Self::GooglePse => "Google PSE",
            Self::Tavily => "Tavily",
            Self::Serper => "Serper",
            Self::Disabled => "Disabled",
        }
    }

    /// Whether this provider needs an API key to be available.
    #[must_use]
    pub const fn needs_key(self) -> bool {
        matches!(
            self,
            Self::Brave | Self::GooglePse | Self::Tavily | Self::Serper
        )
    }

    /// Whether this provider needs a configured instance URL.
    #[must_use]
    pub const fn needs_url(self) -> bool {
        matches!(self, Self::Searxng)
    }

    /// Parse a config value into a registry entry, or `None` if unknown.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|provider| provider.id() == id)
    }
}

/// The three canonical `SafeSearch` levels, matching `_SAFESEARCH_LEVELS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSearchLevel {
    /// Strongest filtering (the default).
    Strict,
    /// Middle setting.
    Moderate,
    /// No filtering.
    Off,
}

impl SafeSearchLevel {
    /// Every level, in canonical order.
    pub const ALL: [Self; 3] = [Self::Strict, Self::Moderate, Self::Off];

    /// Normalise a raw config value, including the Python aliases.
    ///
    /// `"strict"`, `"on"`, `"high"` and `"2"` — like every unknown value —
    /// fail closed to [`Self::Strict`], as in `_get_safesearch_level`.
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_lowercase().as_str() {
            "moderate" | "medium" | "1" | "default" => Self::Moderate,
            "off" | "none" | "disabled" | "0" => Self::Off,
            _ => Self::Strict,
        }
    }

    /// The canonical spelling used verbatim by the `Brave` knob.
    #[must_use]
    pub const fn canonical(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Moderate => "moderate",
            Self::Off => "off",
        }
    }
}

/// A provider-specific `SafeSearch` value space.
///
/// `DuckDuckGo` has two distinct knobs: the library path uses
/// [`Self::DuckDuckGoLib`] and the HTML fallback uses
/// [`Self::DuckDuckGoHtml`]. Both are exposed so neither can drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSearchScheme {
    /// `searxng`: `"2"` / `"1"` / `"0"`.
    Searxng,
    /// `brave`: the canonical level verbatim.
    Brave,
    /// `duckduckgo-search` library: `"on"` / `"moderate"` / `"off"`.
    DuckDuckGoLib,
    /// `DuckDuckGo` HTML: `"1"` / `"-1"` / `"-2"`.
    DuckDuckGoHtml,
    /// `Google PSE`: `"active"`, or no parameter at all when off.
    GooglePse,
    /// `Serper`: `"active"`, or no parameter at all when off.
    Serper,
}

impl SafeSearchScheme {
    /// Every `SafeSearch` knob space, in the order of `_safesearch_for`.
    pub const ALL: [Self; 6] = [
        Self::Searxng,
        Self::Brave,
        Self::DuckDuckGoLib,
        Self::DuckDuckGoHtml,
        Self::GooglePse,
        Self::Serper,
    ];

    /// Translate a canonical level into this provider's value.
    ///
    /// `None` means "omit the parameter", which is how `Google PSE` and
    /// `Serper` express `SafeSearch` off.
    #[must_use]
    pub fn value(self, level: SafeSearchLevel) -> Option<&'static str> {
        match (self, level) {
            (Self::Searxng, SafeSearchLevel::Strict) => Some("2"),
            (Self::Searxng, SafeSearchLevel::Moderate)
            | (Self::DuckDuckGoHtml, SafeSearchLevel::Strict) => Some("1"),
            (Self::Searxng, SafeSearchLevel::Off) => Some("0"),
            (Self::Brave, level) => Some(level.canonical()),
            (Self::DuckDuckGoLib, SafeSearchLevel::Strict) => Some("on"),
            (Self::DuckDuckGoLib, SafeSearchLevel::Moderate) => Some("moderate"),
            (Self::DuckDuckGoLib, SafeSearchLevel::Off) => Some("off"),
            (Self::DuckDuckGoHtml, SafeSearchLevel::Moderate) => Some("-1"),
            (Self::DuckDuckGoHtml, SafeSearchLevel::Off) => Some("-2"),
            (Self::GooglePse | Self::Serper, SafeSearchLevel::Off) => None,
            (
                Self::GooglePse | Self::Serper,
                SafeSearchLevel::Strict | SafeSearchLevel::Moderate,
            ) => Some("active"),
        }
    }
}

/// The `SafeSearch` value a provider's primary path sends.
///
/// `Tavily` and `Disabled` have no knob in `_safesearch_for`, so they return
/// `None`. `DuckDuckGo` uses the library scheme here; the HTML fallback uses
/// [`SafeSearchScheme::DuckDuckGoHtml`] directly.
#[must_use]
pub fn safe_search_for(provider: Provider, level: SafeSearchLevel) -> Option<&'static str> {
    match provider {
        Provider::Searxng => SafeSearchScheme::Searxng.value(level),
        Provider::Brave => SafeSearchScheme::Brave.value(level),
        Provider::DuckDuckGo => SafeSearchScheme::DuckDuckGoLib.value(level),
        Provider::GooglePse => SafeSearchScheme::GooglePse.value(level),
        Provider::Tavily | Provider::Disabled => None,
        Provider::Serper => SafeSearchScheme::Serper.value(level),
    }
}

// ── T1101: SearXNG's degradation ladder ─────────────────────────────────────

/// The freshness window an agent layer can request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeFilter {
    /// Last day (widened to a week on `SearXNG` news).
    Day,
    /// Last week.
    Week,
    /// Last month.
    Month,
    /// Last year.
    Year,
}

/// Substrings that make `SearXNG` treat a query as a news lookup.
pub const NEWS_HINTS: &[&str] = &[
    "news",
    "nyheter",
    "headlines",
    "breaking",
    "latest",
    "today",
    "idag",
];

/// Engines that actually respond on the pinned instance, unless overridden.
pub const DEFAULT_GENERAL_ENGINES: &str = "bing,mojeek,presearch";

/// Whether a query takes the news path.
///
/// A freshness filter alone is enough; otherwise any `NEWS_HINTS` substring
/// (case-insensitive) fires, matching Python's `h in query.lower()`.
#[must_use]
pub fn is_news_query(query: &str, time_filter: Option<TimeFilter>) -> bool {
    if time_filter.is_some() {
        return true;
    }
    let lowered = query.to_lowercase();
    NEWS_HINTS.iter().any(|hint| lowered.contains(hint))
}

/// The `time_range` value for a freshness filter.
///
/// `Day` and `Week` both widen to `"week"`, because a one-day window is too
/// sparse on most `SearXNG` news engines.
#[must_use]
pub const fn time_range_for(filter: TimeFilter) -> Option<&'static str> {
    match filter {
        TimeFilter::Day | TimeFilter::Week => Some("week"),
        TimeFilter::Month => Some("month"),
        TimeFilter::Year => Some("year"),
    }
}

/// One rung of the `SearXNG` ladder, in the exact order the Python retries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearxngPhase {
    /// First JSON attempt: news (when fresh) or general with pinned engines.
    Initial,
    /// Stage 1: news returned nothing, retry the general category.
    General,
    /// Stage 2: drop the pinned `language`.
    DropLanguage,
    /// Stage 3: drop the pinned `engines`.
    DropEngines,
    /// Final fallback after a JSON failure: scrape the HTML results page.
    HtmlScrape,
}

/// The JSON rungs tried on successive empty results.
///
/// The news→general rung exists only when the query took the news path;
/// the language and engine rungs are always present in that order.
#[must_use]
pub fn json_phases(query: &str, time_filter: Option<TimeFilter>) -> Vec<SearxngPhase> {
    let mut phases = vec![SearxngPhase::Initial];
    if is_news_query(query, time_filter) {
        phases.push(SearxngPhase::General);
    }
    phases.push(SearxngPhase::DropLanguage);
    phases.push(SearxngPhase::DropEngines);
    phases
}

/// The complete ladder: every JSON rung, then the HTML scrape.
#[must_use]
pub fn degradation_phases(query: &str, time_filter: Option<TimeFilter>) -> Vec<SearxngPhase> {
    let mut phases = json_phases(query, time_filter);
    phases.push(SearxngPhase::HtmlScrape);
    phases
}

/// Why a JSON attempt did not produce usable results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Results were parsed; stop the ladder.
    Results,
    /// The JSON call succeeded but parsed to zero results; try the next rung.
    Empty,
    /// The JSON call failed; go straight to the HTML scrape.
    Error,
}

/// Decide the next rung after the current one.
///
/// Empty results advance one JSON rung at a time (never skipping and never
/// reordering); an error jumps straight to [`SearxngPhase::HtmlScrape`].
/// The HTML scrape is terminal, and empty results never trigger it.
#[must_use]
pub fn next_phase(
    phases: &[SearxngPhase],
    current: SearxngPhase,
    outcome: AttemptOutcome,
) -> Option<SearxngPhase> {
    match outcome {
        AttemptOutcome::Results => None,
        AttemptOutcome::Error => {
            (current != SearxngPhase::HtmlScrape).then_some(SearxngPhase::HtmlScrape)
        }
        AttemptOutcome::Empty => {
            let position = phases.iter().position(|phase| *phase == current)?;
            phases
                .iter()
                .skip(position + 1)
                .copied()
                .find(|phase| *phase != SearxngPhase::HtmlScrape)
        }
    }
}

/// The search parameters for one rung of the ladder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearxngPlan {
    /// Which rung this is.
    pub phase: SearxngPhase,
    /// `news` or `general`.
    pub category: &'static str,
    /// The pinned language, if still present.
    pub language: Option<&'static str>,
    /// The pinned engine list, if still present.
    pub engines: Option<String>,
    /// The recency constraint on the news rung.
    pub time_range: Option<&'static str>,
    /// Whether this rung scrapes HTML instead of the JSON API.
    pub html: bool,
}

/// Compute the exact parameters for a rung.
///
/// Each rung removes exactly one thing relative to the previous one, so no
/// degradation stage can be skipped or silently merged.
#[must_use]
pub fn plan_for_phase(
    query: &str,
    time_filter: Option<TimeFilter>,
    phase: SearxngPhase,
    general_engines: &str,
) -> SearxngPlan {
    let news = is_news_query(query, time_filter);
    let pinned_engines = (!general_engines.is_empty()).then(|| general_engines.to_owned());
    match phase {
        SearxngPhase::Initial if news => SearxngPlan {
            phase,
            category: "news",
            language: Some("en"),
            engines: None,
            time_range: time_filter.and_then(time_range_for),
            html: false,
        },
        SearxngPhase::Initial | SearxngPhase::General => SearxngPlan {
            phase,
            category: "general",
            language: Some("en"),
            engines: pinned_engines,
            time_range: None,
            html: false,
        },
        SearxngPhase::DropLanguage => SearxngPlan {
            phase,
            category: "general",
            language: None,
            engines: pinned_engines,
            time_range: None,
            html: false,
        },
        SearxngPhase::DropEngines | SearxngPhase::HtmlScrape => SearxngPlan {
            phase,
            category: "general",
            language: None,
            engines: None,
            time_range: None,
            html: phase == SearxngPhase::HtmlScrape,
        },
    }
}

// ── T1102: comprehensive-search pipeline order ─────────────────────────────

/// The four stages of `comprehensive_web_search`, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipelineStage {
    /// Provider chain, two attempts each, until a provider returns results.
    ProviderChain,
    /// Rank the successful provider's results with the scoring formula.
    Rank,
    /// Apply domain / content-type / language filters without renumbering.
    Filter,
    /// Fetch the surviving pages in parallel.
    ParallelFetch,
}

impl PipelineStage {
    /// Every stage, in the exact order Python executes them.
    pub const ALL: [Self; 4] = [
        Self::ProviderChain,
        Self::Rank,
        Self::Filter,
        Self::ParallelFetch,
    ];
}

/// Attempts made per provider before moving to the next chain entry.
pub const ATTEMPTS_PER_PROVIDER: usize = 2;

/// Provider tried after the primary when the admin configured no chain.
pub const DEFAULT_FALLBACK: &str = "duckduckgo";

/// Build the ordered provider chain.
///
/// The primary comes first; a comma-separated configured chain replaces the
/// default. Empty entries, the primary itself, `disabled` and duplicates are
/// all skipped, so a provider is never tried twice.
#[must_use]
pub fn build_provider_chain(primary: &str, configured_fallbacks: Option<&str>) -> Vec<String> {
    let fallbacks: Vec<&str> = match configured_fallbacks {
        Some(raw) if !raw.trim().is_empty() => raw
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .collect(),
        _ => vec![DEFAULT_FALLBACK],
    };
    let mut chain = vec![primary.to_owned()];
    for name in fallbacks {
        let usable = name != primary && name != Provider::Disabled.id();
        if usable && !chain.iter().any(|entry| entry == name) {
            chain.push(name.to_owned());
        }
    }
    chain
}

/// The pure decision describing a comprehensive-search run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelinePlan {
    /// Stages in execution order, empty when search is disabled.
    pub stages: Vec<PipelineStage>,
    /// Number of attempts per provider.
    pub attempts_per_provider: usize,
    /// Ordered providers to attempt.
    pub provider_chain: Vec<String>,
    /// Whether the disabled setting stopped the pipeline before stage 1.
    pub stopped_early: bool,
}

/// Decide the pipeline for a primary provider.
#[must_use]
pub fn plan_pipeline(primary: &str, configured_fallbacks: Option<&str>) -> PipelinePlan {
    if primary == Provider::Disabled.id() {
        return PipelinePlan {
            stages: Vec::new(),
            attempts_per_provider: ATTEMPTS_PER_PROVIDER,
            provider_chain: Vec::new(),
            stopped_early: true,
        };
    }
    PipelinePlan {
        stages: PipelineStage::ALL.to_vec(),
        attempts_per_provider: ATTEMPTS_PER_PROVIDER,
        provider_chain: build_provider_chain(primary, configured_fallbacks),
        stopped_early: false,
    }
}

/// Fetch count: the configured result count, or `max_pages`, whichever is larger.
#[must_use]
pub const fn fetch_count(result_count: usize, max_pages: usize) -> usize {
    if result_count > max_pages {
        result_count
    } else {
        max_pages
    }
}

// ── T1103: citation indices survive ranking, filtering and redirects ────────

/// A ranked result as it appears in the sources list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedResult {
    /// Result URL, used as the lookup key for a fetch.
    pub url: String,
    /// Display title shown as `[n] <title>`.
    pub title: String,
}

/// One numbered entry of the `[n]` sources list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceEntry {
    /// One-based index the model cites.
    pub index: usize,
    /// Source URL.
    pub url: String,
    /// Source title.
    pub title: String,
}

/// The one-based source index built from the ranked result list.
///
/// It is built **before** filtering and kept unchanged afterwards, so a
/// surviving source keeps the number the model saw in the sources block.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SourceIndex {
    entries: Vec<SourceEntry>,
    by_url: BTreeMap<String, usize>,
}

impl SourceIndex {
    /// Number every result with a non-empty URL, starting at 1.
    ///
    /// Duplicate URLs keep the last index, matching Python's dict-comprehension
    /// semantics for `_url_index`.
    #[must_use]
    pub fn from_results(results: &[IndexedResult]) -> Self {
        let mut entries = Vec::with_capacity(results.len());
        let mut by_url = BTreeMap::new();
        for (position, result) in results.iter().enumerate() {
            if result.url.is_empty() {
                continue;
            }
            let index = position + 1;
            entries.push(SourceEntry {
                index,
                url: result.url.clone(),
                title: result.title.clone(),
            });
            by_url.insert(result.url.clone(), index);
        }
        Self { entries, by_url }
    }

    /// The cited index for the URL a page was requested with.
    #[must_use]
    pub fn index_for(&self, requested_url: &str) -> Option<usize> {
        self.by_url.get(requested_url).copied()
    }

    /// The full sources list, in citation order.
    #[must_use]
    pub fn entries(&self) -> &[SourceEntry] {
        &self.entries
    }

    /// Filter sources without renumbering the survivors.
    #[must_use]
    pub fn retained(&self, keep: impl Fn(&SourceEntry) -> bool) -> Vec<SourceEntry> {
        self.entries
            .iter()
            .filter(|entry| keep(entry))
            .cloned()
            .collect()
    }
}

/// A page fetch, keyed by the URL that was requested.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedBlock {
    /// URL handed to the fetcher: this is what identifies the source.
    pub requested_url: String,
    /// Final URL after redirects; it may differ from the requested one.
    pub final_url: String,
    /// Extracted page content.
    pub content: String,
}

/// The label a fetched content block receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentLabel {
    /// A block tied to source `[n]`.
    Numbered(usize),
    /// A block whose source could not be identified.
    Unnumbered,
}

impl ContentLabel {
    /// Render the exact `[CONTENT n]` / `[CONTENT]` marker.
    #[must_use]
    pub fn render(self) -> String {
        match self {
            Self::Numbered(index) => format!("[CONTENT {index}]"),
            Self::Unnumbered => "[CONTENT]".to_owned(),
        }
    }
}

/// A fetch annotated with the source it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabeledBlock {
    /// Marker matching the model's citation numbering.
    pub label: ContentLabel,
    /// The preserved source index, if identified.
    pub source_index: Option<usize>,
    /// Final URL after redirects, for display.
    pub final_url: String,
    /// Extracted page content.
    pub content: String,
}

/// Attach source indices and emit blocks in source order.
///
/// The index is looked up from [`FetchedBlock::requested_url`], never from the
/// redirected final URL and never from completion order. The stable sort puts
/// unlabelled blocks at the end without disturbing their relative order.
#[must_use]
pub fn label_fetched_blocks(index: &SourceIndex, fetched: &[FetchedBlock]) -> Vec<LabeledBlock> {
    let mut blocks: Vec<LabeledBlock> = fetched
        .iter()
        .map(|block| {
            let source_index = index.index_for(&block.requested_url);
            LabeledBlock {
                label: source_index.map_or(ContentLabel::Unnumbered, ContentLabel::Numbered),
                source_index,
                final_url: block.final_url.clone(),
                content: block.content.clone(),
            }
        })
        .collect();
    blocks.sort_by_key(|block| block.source_index.unwrap_or(usize::MAX));
    blocks
}

// ── T1105: content-format decision ──────────────────────────────────────────

/// Which extraction branch a fetched response takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentFormat {
    /// Parse the body as HTML.
    Html,
    /// Extract text from a PDF, with a whole-body budget.
    Pdf,
    /// Return a plain-text or Markdown body verbatim.
    Text,
    /// Return a JSON body verbatim.
    Json,
}

/// Extensions that mark a URL as a text-ish file even if the server mislabels it.
const TEXT_FILE_EXTENSIONS: &[&str] = &["md", "markdown", "txt", "text", "json", "jsonl"];

/// Case-insensitive extension check over an already lower-cased URL path.
fn has_extension(path: &str, extension: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|actual| actual.eq_ignore_ascii_case(extension))
}

/// Below this many characters, HTML extraction falls back to cleaned body text.
pub const THIN_CONTENT_CHARS: usize = 600;

/// Decide the extraction branch from a content type and URL.
///
/// The PDF test comes first, then the `is_html` guard keeps real HTML (including
/// XHTML) on the parsing path; text and JSON bodies are returned verbatim.
#[must_use]
pub fn classify_content(content_type: &str, url: &str) -> ContentFormat {
    let mime = content_type.to_lowercase();
    let lowered_url = url.to_lowercase();
    if mime.contains("application/pdf") || has_extension(&lowered_url, "pdf") {
        return ContentFormat::Pdf;
    }
    let is_html = mime.contains("html");
    let is_json = mime.contains("json");
    let without_query = match lowered_url.split_once('?') {
        Some((path, _)) => path,
        None => &lowered_url,
    };
    let path = match without_query.split_once('#') {
        Some((path, _)) => path,
        None => without_query,
    };
    let text_file = TEXT_FILE_EXTENSIONS
        .iter()
        .any(|ext| has_extension(path, ext));
    if !is_html && (mime.starts_with("text/") || is_json || text_file) {
        return if is_json || has_extension(path, "json") || has_extension(path, "jsonl") {
            ContentFormat::Json
        } else {
            ContentFormat::Text
        };
    }
    ContentFormat::Html
}

/// What to do with a PDF after the byte budget is known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfOutcome {
    /// The whole body was fetched; extract text from it.
    Extract,
    /// The body was cut mid-stream; refuse, since a partial PDF is unparseable.
    RefuseTooLarge,
}

/// Decide whether a PDF is parseable.
#[must_use]
pub const fn pdf_outcome(truncated: bool) -> PdfOutcome {
    if truncated {
        PdfOutcome::RefuseTooLarge
    } else {
        PdfOutcome::Extract
    }
}

/// Whether the HTML heuristic is too thin and should use cleaned body text.
#[must_use]
pub const fn needs_body_fallback(main_content_len: usize) -> bool {
    main_content_len < THIN_CONTENT_CHARS
}

// ── T1109: config view, provider availability and query route ───────────────

/// A non-secret search-config value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigValue {
    /// A presence-only boolean such as `has_api_key`.
    Flag(bool),
    /// An integer setting such as `result_count`.
    Count(u64),
    /// A string setting such as `active_provider`.
    Text(String),
}

/// Whether a config key names a credential.
///
/// Mirrors `_is_secret_key`: secrets are dropped from the public config even
/// if a caller injects one, while boolean presence flags are preserved.
#[must_use]
pub fn is_secret_key(name: &str) -> bool {
    name.ends_with("_api_key")
        || name.ends_with("_key")
        || name.ends_with("_token")
        || name.ends_with("_secret")
}

/// Strip string-valued credentials from a raw config map.
#[must_use]
pub fn sanitize_config(raw: &BTreeMap<String, ConfigValue>) -> BTreeMap<String, ConfigValue> {
    raw.iter()
        .filter(|(name, value)| match *value {
            ConfigValue::Text(_) => !is_secret_key(name),
            _ => true,
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Build the public config view returned by `/api/search/config`.
///
/// API keys are represented only by `has_api_key`; no secret string is ever
/// included. The instance URL is present only for `SearXNG`.
#[must_use]
pub fn search_config_view(
    primary_provider: &str,
    active_provider: &str,
    has_api_key: bool,
    result_count: u64,
    search_url: Option<&str>,
) -> BTreeMap<String, ConfigValue> {
    let mut view = BTreeMap::new();
    view.insert(
        "primary_provider".to_owned(),
        ConfigValue::Text(primary_provider.to_owned()),
    );
    view.insert(
        "active_provider".to_owned(),
        ConfigValue::Text(active_provider.to_owned()),
    );
    view.insert("has_api_key".to_owned(), ConfigValue::Flag(has_api_key));
    view.insert("result_count".to_owned(), ConfigValue::Count(result_count));
    if let Some(url) = search_url {
        view.insert("search_url".to_owned(), ConfigValue::Text(url.to_owned()));
    }
    view
}

/// One entry of `/api/search/providers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderAvailability {
    /// Registry id.
    pub id: &'static str,
    /// Human label.
    pub label: &'static str,
    /// Whether the provider has its key and/or instance URL.
    pub available: bool,
}

/// Compute the public provider list, excluding `disabled`.
///
/// The caller injects key presence so no secret reaches this decision.
#[must_use]
pub fn available_providers(
    has_key: impl Fn(Provider) -> bool,
    has_search_url: bool,
) -> Vec<ProviderAvailability> {
    Provider::ALL
        .into_iter()
        .filter(|provider| *provider != Provider::Disabled)
        .map(|provider| ProviderAvailability {
            id: provider.id(),
            label: provider.label(),
            available: (!provider.needs_key() || has_key(provider))
                && (!provider.needs_url() || has_search_url),
        })
        .collect()
}

/// Default result count of the query route.
pub const DEFAULT_QUERY_COUNT: usize = 10;
/// Upper bound applied by the query route.
pub const MAX_QUERY_COUNT: usize = 20;

/// Why a query-route request was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryRejection {
    /// Neither `query` nor `q` supplied a non-empty value.
    MissingQuery,
    /// Unknown provider id, or the explicit `disabled` value.
    UnknownProvider,
}

/// A validated query-route request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryRequest {
    /// Trimmed query text.
    pub query: String,
    /// Selected provider.
    pub provider: Provider,
    /// Effective result count, capped at 20.
    pub count: usize,
}

/// Validate the input of `/api/search/query` and apply the count cap.
///
/// # Errors
///
/// Returns [`QueryRejection::MissingQuery`] for a blank query and
/// [`QueryRejection::UnknownProvider`] for an unknown or disabled provider.
pub fn query_route_decision(
    raw_query: &str,
    raw_provider: &str,
    raw_count: usize,
) -> Result<QueryRequest, QueryRejection> {
    let query = raw_query.trim();
    if query.is_empty() {
        return Err(QueryRejection::MissingQuery);
    }
    let Some(provider) = Provider::from_id(raw_provider.trim()) else {
        return Err(QueryRejection::UnknownProvider);
    };
    if provider == Provider::Disabled {
        return Err(QueryRejection::UnknownProvider);
    }
    let count = if raw_count == 0 {
        DEFAULT_QUERY_COUNT
    } else {
        raw_count.min(MAX_QUERY_COUNT)
    };
    Ok(QueryRequest {
        query: query.to_owned(),
        provider,
        count,
    })
}

// ── T1112: every redirect hop is re-validated and re-pinned ─────────────────

/// One validated hop of a redirect chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectHop {
    /// Zero-based position in the chain; the original URL is hop 0.
    pub index: usize,
    /// The URL that was validated at this hop.
    pub url: String,
    /// The host that was validated at this hop.
    pub host: String,
    /// The IPs this hop is pinned to, from this hop's own resolution.
    pub pinned_ips: Vec<IpAddr>,
}

/// Why a redirect chain was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectError {
    /// A hop failed the SSRF policy; the URL and hop are reported.
    Rejected {
        /// Zero-based hop that failed.
        hop: usize,
        /// URL that failed validation.
        url: String,
        /// Reason from the injected guard.
        reason: SsrfError,
    },
    /// More than `MAX_REDIRECTS` hops were requested.
    TooManyRedirects {
        /// Zero-based hop that exceeded the bound.
        hop: usize,
        /// URL of the hop that could not be followed.
        url: String,
    },
}

/// Resolve a `Location` value against the current URL.
///
/// Absolute URLs are kept, scheme-relative URLs inherit the base scheme,
/// root-relative URLs keep the base authority, and relative URLs replace the
/// last path segment. Inputs are only strings supplied by the caller.
#[must_use]
pub fn resolve_location(base: &str, location: &str) -> String {
    let target = location.trim();
    if target.is_empty() {
        return base.to_owned();
    }
    if target.contains("://") {
        return target.to_owned();
    }
    if let Some(rest) = target.strip_prefix("//") {
        let scheme = base.split_once("://").map_or("https", |(scheme, _)| scheme);
        return format!("{scheme}://{rest}");
    }
    if let Some(path) = target.strip_prefix('/') {
        if let Some((scheme, rest)) = base.split_once("://") {
            let authority = rest.split('/').next().unwrap_or(rest);
            return format!("{scheme}://{authority}/{path}");
        }
        return target.to_owned();
    }
    match base.rfind('/') {
        Some(position) => format!("{}{}", &base[..=position], target),
        None => target.to_owned(),
    }
}

/// Validate and pin every hop of a redirect chain.
///
/// The resolver is injected, so no DNS or socket is touched. Crucially,
/// [`ssrf::validate`] is called afresh for **each** hop: a chain that moves
/// from one host to another gets a different pin set, never the pin of the
/// first URL. The first disallowed hop aborts the chain (fail closed).
///
/// # Errors
///
/// Returns [`RedirectError::Rejected`] when a hop fails the policy and
/// [`RedirectError::TooManyRedirects`] when the redirect bound is exceeded.
pub fn validate_redirect_chain<R: Resolver + ?Sized>(
    initial_url: &str,
    redirect_locations: &[String],
    policy: &Policy,
    resolver: &R,
) -> Result<Vec<RedirectHop>, RedirectError> {
    let mut current = initial_url.to_owned();
    let mut hops = Vec::with_capacity(redirect_locations.len() + 1);
    for position in 0..=redirect_locations.len() {
        let ValidatedUrl {
            url,
            host,
            resolved_ips,
        } = ssrf::validate(&current, policy, resolver).map_err(|reason| {
            RedirectError::Rejected {
                hop: position,
                url: current.clone(),
                reason,
            }
        })?;
        hops.push(RedirectHop {
            index: position,
            url: url.clone(),
            host,
            pinned_ips: resolved_ips,
        });
        if let Some(location) = redirect_locations.get(position) {
            if !may_redirect(position) {
                return Err(RedirectError::TooManyRedirects {
                    hop: position + 1,
                    url: current,
                });
            }
            current = resolve_location(&url, location);
        }
    }
    Ok(hops)
}
