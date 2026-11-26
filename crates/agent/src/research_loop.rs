//! Pure decisions for the deep-research loop (T1203–T1208).
//!
//! The Python research stack spans a polling SSE generator
//! (`routes/research/research_routes.py:579-611`), a set of Library routes
//! (`research_routes.py:323-474`), a deliberately relaxed CSP branch
//! (`core/middleware.py:100-123`), an HTML report built from untrusted LLM
//! output over crawled pages (`src/visual_report.py:68-100,1728-1918`), a
//! spin-off endpoint that grounds a new chat on the report alone
//! (`research_routes.py:635-781`, `routes/chat_helpers.py:582-605,694-736`) and
//! an SVG visualiser (`static/js/researchSynapse.js`).
//!
//! This module owns only the **decisions**: every function takes the values it
//! needs as arguments and returns a typed value the owning layer applies. No
//! clock, sleep, channel, database, HTTP client or model call happens here.
//! In particular the real `broadcast` channel is owned by the transport layer
//! and the real `ammonia` allowlist is applied by the HTML renderer; this
//! module makes it impossible to choose the removed poll or to emit an
//! unsanitized fragment.

// ─── T1203 — broadcast-only progress stream ──────────────────────────────

/// Interval of the removed `asyncio.sleep(1.5)` status poll, in milliseconds.
pub const LEGACY_POLL_INTERVAL_MS: u32 = 1_500;

/// The only mechanism allowed to feed a research-progress stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressSource {
    /// One state change fans out to every live subscriber at once.
    Broadcast,
}

/// The fate of the retired 1.5 s status poll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollDelivery {
    /// Polling never drives a research stream again.
    Forbidden,
}

/// The complete, IO-free policy for the progress stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamPolicy {
    /// The sole permitted source of progress events.
    pub source: ProgressSource,
    /// Polling is explicitly outlawed.
    pub poll: PollDelivery,
}

/// The one stream policy research is allowed to use.
#[must_use]
pub const fn stream_policy() -> StreamPolicy {
    StreamPolicy {
        source: ProgressSource::Broadcast,
        poll: PollDelivery::Forbidden,
    }
}

/// A comparable snapshot of the progress a broadcast event carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressSnapshot {
    /// Phase label, for example `searching`.
    pub phase: String,
    /// Number of completed research rounds.
    pub round: u32,
    /// Number of sources collected so far.
    pub sources: u32,
}

/// Job state that decides whether a terminal event is emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    /// More progress events may follow.
    Running,
    /// The job finished successfully.
    Done,
    /// The job failed.
    Error,
}

/// What a subscriber receives for one state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroadcastDecision {
    /// The snapshot equals the previous one: the Python loop's
    /// `progress != last_progress` guard suppresses it.
    Suppressed,
    /// Publish the changed snapshot to every subscriber.
    Publish,
    /// Publish the terminal event, then end the stream.
    Final,
}

/// Decide the broadcast emission for one transition without a clock or sleep.
#[must_use]
pub fn broadcast_decision(
    previous: Option<&ProgressSnapshot>,
    state: JobState,
    current: &ProgressSnapshot,
) -> BroadcastDecision {
    if state != JobState::Running {
        return BroadcastDecision::Final;
    }
    if previous == Some(current) {
        return BroadcastDecision::Suppressed;
    }
    BroadcastDecision::Publish
}

// ─── T1204 — library, detail, archive, delete and image hiding ───────────

/// Which side of the archive boundary a library view selects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveState {
    /// A live report, shown by the default view.
    Active,
    /// An archived report, shown only by the archived view.
    Archived,
}

/// Sort orders accepted by the library endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySort {
    /// Most recently completed first.
    Recent,
    /// Oldest completed first.
    Oldest,
    /// Descending source count.
    MostSources,
    /// Case-insensitive query order.
    Alpha,
}

/// Why a stored report is excluded from a library listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryExclusion {
    /// The record is not owned by the caller; owner-less legacy records count.
    ForeignOwner,
    /// The record is on the wrong side of the archived view.
    WrongArchiveState,
    /// The search term does not occur in the query.
    SearchMiss,
}

/// A stored report as the library filter sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    /// Stable research id (the persisted JSON stem).
    pub id: String,
    /// Owner recorded in the JSON; legacy files have none.
    pub owner: Option<String>,
    /// The original research query.
    pub query: String,
    /// Whether the record is archived.
    pub archive: ArchiveState,
    /// Completion timestamp used by the time-based sorts.
    pub completed_at: u64,
    /// Number of curated sources, used by `most-messages`.
    pub source_count: usize,
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Decide whether one stored report belongs in a library view.
///
/// # Errors
///
/// Returns the first reason the entry is excluded: ownership is checked before
/// the archive view, which is checked before the search term.
pub fn library_visibility(
    entry: &LibraryEntry,
    user: &str,
    view: ArchiveState,
    search: Option<&str>,
) -> Result<(), LibraryExclusion> {
    if user.is_empty() || entry.owner.as_deref() != Some(user) {
        return Err(LibraryExclusion::ForeignOwner);
    }
    if entry.archive != view {
        return Err(LibraryExclusion::WrongArchiveState);
    }
    if let Some(term) = search
        && !contains_ci(&entry.query, term)
    {
        return Err(LibraryExclusion::SearchMiss);
    }
    Ok(())
}

/// Sort library entries in place using one of the endpoint's four orders.
///
/// Ties are broken by id so the result does not depend on directory iteration
/// order, which the Python `glob` loop left unspecified.
pub fn sort_library(entries: &mut [LibraryEntry], sort: LibrarySort) {
    match sort {
        LibrarySort::Recent => {
            entries.sort_by_key(|entry| std::cmp::Reverse(entry.completed_at));
        }
        LibrarySort::Oldest => entries.sort_by_key(|entry| entry.completed_at),
        LibrarySort::MostSources => entries.sort_by(|a, b| {
            b.source_count
                .cmp(&a.source_count)
                .then_with(|| a.id.cmp(&b.id))
        }),
        LibrarySort::Alpha => entries.sort_by(|a, b| {
            a.query
                .to_lowercase()
                .cmp(&b.query.to_lowercase())
                .then_with(|| a.id.cmp(&b.id))
        }),
    }
}

/// The result of the 404-not-403 ownership gate shared by every library route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDecision {
    /// The caller owns the report; the route may proceed.
    Allowed,
    /// Deny as *not found* so the report's existence is not leaked.
    NotFound,
}

/// Apply the ownership gate before any read or mutation.
///
/// A missing owner (legacy JSON) and an anonymous caller are always denied.
#[must_use]
pub fn owner_decision(user: &str, owner: Option<&str>) -> AccessDecision {
    if user.is_empty() || owner != Some(user) {
        return AccessDecision::NotFound;
    }
    AccessDecision::Allowed
}

/// A write a caller requests against one stored report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryAction {
    /// Flip `archived` and persist the same JSON.
    Archive(ArchiveState),
    /// Unlink the report's JSON file.
    Delete,
    /// Persist one rejected image URL so later renders skip it.
    HideImage(String),
    /// Clear the persisted hidden-image list.
    UnhideAllImages,
    /// Archive/restore and hide one image in the same JSON save.
    ArchiveAndHideImage {
        /// The archive state to persist.
        state: ArchiveState,
        /// The image URL to hide.
        url: String,
    },
}

/// What the library does with a requested write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryDecision {
    /// Refuse with 404; never reveal that the report exists.
    NotFound,
    /// Apply exactly this write.
    Apply(LibraryAction),
}

/// Gate a library write on ownership before any read or mutation happens.
#[must_use]
pub fn library_write_decision(
    user: &str,
    owner: Option<&str>,
    action: LibraryAction,
) -> LibraryDecision {
    if owner_decision(user, owner) == AccessDecision::NotFound {
        return LibraryDecision::NotFound;
    }
    LibraryDecision::Apply(action)
}

// ─── T1205 — standalone report CSP branch ────────────────────────────────

/// Request classes the security middleware distinguishes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CspRoute {
    /// `/api/research/report/{id}` — a self-contained standalone HTML page.
    ResearchReport,
    /// A tool-rendered response: no framing or `Content-Security-Policy`.
    ToolRender,
    /// A document `PDF` preview: `default-src 'none'`.
    DocumentPdfPreview,
    /// The app shell, login page and ordinary APIs.
    AppShell,
}

/// How inline script is authorised by a response's `Content-Security-Policy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineScriptPolicy {
    /// Only inline script carrying the per-response nonce executes.
    NonceOnly,
    /// Any inline script executes; permitted on standalone reports only.
    UnsafeInline,
    /// No `Content-Security-Policy` header is emitted.
    HeaderOmitted,
    /// `default-src 'none'` — no script sources at all.
    NoSources,
}

/// Whether the deliberate relaxation is in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CspRelaxation {
    /// The narrow branch used for standalone reports only.
    ReportOnly,
    /// Not relaxed: the default hardening applies.
    None,
}

/// The complete `Content-Security-Policy` decision for one response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CspDecision {
    /// The matched route class.
    pub route: CspRoute,
    /// How inline script is treated.
    pub scripts: InlineScriptPolicy,
    /// Whether the relaxation branch was taken.
    pub relaxation: CspRelaxation,
}

/// The exact relaxed header served on standalone report pages.
///
/// This module is the **single owner** of both CSP header values (T4467).
/// `odysseus-services::document_more` needs the same values for its own
/// security-header branches and mirrors them; tests in both crates assert the
/// two definitions stay byte-identical so a security boundary cannot drift
/// silently. Keep these literals on one line for that gate.
pub const REPORT_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob: https:; connect-src 'self'; frame-ancestors 'none'";

/// The exact locked-down header served on document `PDF` previews.
///
/// Owned here for the same reason as [`REPORT_CSP`]; see its documentation.
pub const PDF_PREVIEW_CSP: &str = "default-src 'none'; frame-ancestors 'self'";

/// Classify a request path into the path-derived `CSP` branches.
///
/// Tool renders and `PDF` previews need response metadata, so the caller
/// supplies those two classes directly rather than deriving them from a path.
#[must_use]
pub fn csp_route(path: &str) -> CspRoute {
    if path.starts_with("/api/research/report/") {
        return CspRoute::ResearchReport;
    }
    CspRoute::AppShell
}

/// Resolve the `CSP` decision for a route class.
#[must_use]
pub const fn csp_decision(route: CspRoute) -> CspDecision {
    match route {
        CspRoute::ResearchReport => CspDecision {
            route,
            scripts: InlineScriptPolicy::UnsafeInline,
            relaxation: CspRelaxation::ReportOnly,
        },
        CspRoute::ToolRender => CspDecision {
            route,
            scripts: InlineScriptPolicy::HeaderOmitted,
            relaxation: CspRelaxation::None,
        },
        CspRoute::DocumentPdfPreview => CspDecision {
            route,
            scripts: InlineScriptPolicy::NoSources,
            relaxation: CspRelaxation::None,
        },
        CspRoute::AppShell => CspDecision {
            route,
            scripts: InlineScriptPolicy::NonceOnly,
            relaxation: CspRelaxation::None,
        },
    }
}

/// Build the default app-shell `Content-Security-Policy` for one nonce.
#[must_use]
pub fn app_shell_csp(nonce: &str) -> String {
    format!(
        "default-src 'self'; script-src 'self' 'nonce-{nonce}' https://cdn.jsdelivr.net; \
         style-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; \
         font-src 'self' https://cdn.jsdelivr.net; img-src 'self' data: blob: https:; \
         media-src 'self' blob:; connect-src 'self'; frame-src 'self'; \
         frame-ancestors 'none'"
    )
}

// ─── T1206 — visual report provenance and sanitisation ───────────────────

/// Where a fragment of report HTML came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentProvenance {
    /// Crawled web-page text relayed by the model.
    CrawledPage,
    /// Narrative written by the model over crawled pages.
    LlmReport,
    /// Static template markup shipped with the application.
    Template,
}

impl ContentProvenance {
    /// Only hardcoded template markup is trusted before sanitisation.
    #[must_use]
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Template)
    }
}

/// State of the allowlist pass for one fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SanitizationPass {
    /// The fragment has not been through the allowlist.
    Pending,
    /// The allowlist sanitiser produced these exact bytes.
    Clean,
}

/// A proposed HTML fragment for the standalone report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportFragment<'a> {
    /// The bytes proposed for the page.
    pub html: &'a str,
    /// Their origin; trust comes from here, never from a tool's success status.
    pub provenance: ContentProvenance,
    /// Whether the allowlist pass ran on these bytes.
    pub pass: SanitizationPass,
}

/// The renderer's decision for one proposed fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FragmentDecision<'a> {
    /// Safe to write into the page.
    Emit(&'a str),
    /// Withhold untrusted bytes that never passed the allowlist.
    Withhold,
}

/// Decide whether a fragment may reach the page, failing closed.
///
/// The handler layer runs `ammonia` with [`REPORT_EXTRA_TAGS`],
/// [`REPORT_LINK_ATTRS`] and [`REPORT_IMAGE_ATTRS`] before it can mark a
/// fragment [`SanitizationPass::Clean`]; this function is the gate, not a
/// substitute for the HTML parser.
#[must_use]
pub fn fragment_decision<'a>(fragment: &ReportFragment<'a>) -> FragmentDecision<'a> {
    if fragment.provenance.is_trusted() || fragment.pass == SanitizationPass::Clean {
        return FragmentDecision::Emit(fragment.html);
    }
    FragmentDecision::Withhold
}

/// Extra tags the report allowlist adds to the sanitiser defaults.
pub const REPORT_EXTRA_TAGS: &[&str] = &["details", "summary"];
/// Attributes permitted on report links.
pub const REPORT_LINK_ATTRS: &[&str] = &["href", "title", "target", "rel"];
/// Attributes permitted on report images.
pub const REPORT_IMAGE_ATTRS: &[&str] = &["src", "alt", "title"];

/// Escape a value that lands in a quoted attribute or a text node.
///
/// Mirrors `html.escape` with `quote=True`, which the report template uses for
/// request-supplied fields such as `category` and `session_id`.
#[must_use]
pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

// ─── T1207 — spin-off context policy ─────────────────────────────────────

/// Role of a session message during spin-off detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    /// Seed primer; the only role that can mark a spin-off.
    System,
    /// User turn.
    User,
    /// Assistant turn.
    Assistant,
    /// Tool result.
    Tool,
}

/// A message's metadata keys as seen by spin-off detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionMessage<'a> {
    /// The message role.
    pub role: SessionRole,
    /// Metadata keys on the message.
    pub metadata_keys: &'a [&'a str],
}

/// The metadata key the spin-off primer carries.
pub const SPINOFF_MARKER: &str = "research_spinoff_from";

/// Detect a research spin-off from its seeded system message.
#[must_use]
pub fn is_research_spinoff(messages: &[SessionMessage<'_>]) -> bool {
    messages.iter().any(|message| {
        message.role == SessionRole::System && message.metadata_keys.contains(&SPINOFF_MARKER)
    })
}

/// The caller's explicit personal-document retrieval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RagRequest {
    /// Retrieval requested.
    On,
    /// Retrieval declined.
    Off,
}

/// Whether a context source is present in a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inclusion {
    /// Included in the assembled context.
    Included,
    /// Explicitly suppressed for this turn.
    Suppressed,
}

/// The grounded-context policy for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextPolicy {
    /// A spin-off: the seeded report is the sole knowledge base.
    Spinoff,
    /// An ordinary turn with explicitly resolved source inclusions.
    Standard {
        /// Global memory / saved facts.
        memory: Inclusion,
        /// Personal-document retrieval.
        rag: Inclusion,
    },
}

/// The resolved context-source decisions for a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextSources {
    /// Global memory / saved facts.
    pub memory: Inclusion,
    /// Personal-document retrieval.
    pub rag: Inclusion,
}

/// Resolve a policy into the two context inclusions.
#[must_use]
pub const fn context_sources(policy: ContextPolicy) -> ContextSources {
    match policy {
        ContextPolicy::Spinoff => ContextSources {
            memory: Inclusion::Suppressed,
            rag: Inclusion::Suppressed,
        },
        ContextPolicy::Standard { memory, rag } => ContextSources { memory, rag },
    }
}

/// Choose a context policy for a session, ignoring `RagRequest::On` on spin-offs.
#[must_use]
pub fn context_policy(messages: &[SessionMessage<'_>], rag: RagRequest) -> ContextPolicy {
    if is_research_spinoff(messages) {
        return ContextPolicy::Spinoff;
    }
    ContextPolicy::Standard {
        memory: Inclusion::Included,
        rag: match rag {
            RagRequest::On => Inclusion::Included,
            RagRequest::Off => Inclusion::Suppressed,
        },
    }
}

// ─── T1208 — synapse visualiser graph decisions ──────────────────────────

/// Maximum number of sub-question nodes drawn on one graph.
pub const MAX_SUB_NODES: usize = 10;
/// Maximum number of source leaves added in one source-count update.
pub const MAX_LEAVES_PER_UPDATE: usize = 6;

/// What a node in the visualiser represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SynapseNodeKind {
    /// The central query node.
    Root,
    /// One research round's sub-question.
    SubQuestion,
    /// One crawled source.
    SourceLeaf,
}

/// Animation state of an edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeState {
    /// The brief pulse shown as a node appears.
    Firing,
    /// The steady state after the pulse.
    Settled,
}

/// A node in the research graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynapseNode {
    /// Stable index, also used as the edge endpoint.
    pub id: usize,
    /// What the node represents.
    pub kind: SynapseNodeKind,
    /// Optional display label on root and sub-question nodes.
    pub label: Option<String>,
}

/// An edge between two nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SynapseEdge {
    /// Parent node index.
    pub from: usize,
    /// Child node index.
    pub to: usize,
    /// Whether the firing animation is still active.
    pub state: EdgeState,
}

/// Whether a graph still accepts progress events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphState {
    /// More nodes may be added as events arrive.
    Live,
    /// The run ended; later events are ignored.
    Frozen,
}

/// A deterministic graph of research progress.
#[derive(Debug, Clone)]
pub struct SynapseGraph {
    nodes: Vec<SynapseNode>,
    edges: Vec<SynapseEdge>,
    round: u32,
    sources: u32,
    state: GraphState,
}

impl Default for SynapseGraph {
    fn default() -> Self {
        Self::new()
    }
}

impl SynapseGraph {
    /// Create a graph containing only the root query node.
    #[must_use]
    pub fn new() -> Self {
        Self {
            nodes: vec![SynapseNode {
                id: 0,
                kind: SynapseNodeKind::Root,
                label: None,
            }],
            edges: Vec::new(),
            round: 0,
            sources: 0,
            state: GraphState::Live,
        }
    }

    /// The nodes in insertion order, root first.
    #[must_use]
    pub fn nodes(&self) -> &[SynapseNode] {
        &self.nodes
    }

    /// The edges in insertion order.
    #[must_use]
    pub fn edges(&self) -> &[SynapseEdge] {
        &self.edges
    }

    /// The highest round observed.
    #[must_use]
    pub const fn round(&self) -> u32 {
        self.round
    }

    /// The highest source count observed.
    #[must_use]
    pub const fn sources(&self) -> u32 {
        self.sources
    }

    /// Whether the graph is frozen.
    #[must_use]
    pub const fn state(&self) -> GraphState {
        self.state
    }

    fn add_sub(&mut self, label: Option<&str>) {
        let sub_count = self
            .nodes
            .iter()
            .filter(|node| node.kind == SynapseNodeKind::SubQuestion)
            .count();
        if sub_count >= MAX_SUB_NODES {
            return;
        }
        let id = self.nodes.len();
        self.nodes.push(SynapseNode {
            id,
            kind: SynapseNodeKind::SubQuestion,
            label: label.map(String::from),
        });
        self.edges.push(SynapseEdge {
            from: 0,
            to: id,
            state: EdgeState::Firing,
        });
    }

    fn add_leaf(&mut self) {
        let Some(parent) = self
            .nodes
            .iter()
            .rev()
            .find(|node| node.kind == SynapseNodeKind::SubQuestion)
            .map(|node| node.id)
        else {
            return;
        };
        let id = self.nodes.len();
        self.nodes.push(SynapseNode {
            id,
            kind: SynapseNodeKind::SourceLeaf,
            label: None,
        });
        self.edges.push(SynapseEdge {
            from: parent,
            to: id,
            state: EdgeState::Firing,
        });
    }

    /// Add one sub-question node per newly observed round, capped at ten.
    pub fn set_round(&mut self, round: u32, label: Option<&str>) {
        if self.state == GraphState::Frozen || round <= self.round {
            return;
        }
        for index in self.round..round {
            let generated = format!("R{}", index + 1);
            self.add_sub(Some(label.unwrap_or(&generated)));
        }
        self.round = round;
    }

    /// Add source leaves for newly observed sources, at most six at a time.
    ///
    /// Every new leaf attaches to the current round's sub-question, so sources
    /// are attributed to the round that found them rather than scattered.
    pub fn set_source_count(&mut self, total: u32) {
        if self.state == GraphState::Frozen || total <= self.sources {
            return;
        }
        if !self
            .nodes
            .iter()
            .any(|node| node.kind == SynapseNodeKind::SubQuestion)
        {
            self.add_sub(None);
        }
        let cap = u32::try_from(MAX_LEAVES_PER_UPDATE).unwrap_or(u32::MAX);
        let delta = total.saturating_sub(self.sources).min(cap);
        for _ in 0..delta {
            self.add_leaf();
        }
        self.sources = total;
    }

    /// End all firing animations; models the visualiser's timer callback.
    pub fn settle(&mut self) {
        for edge in &mut self.edges {
            edge.state = EdgeState::Settled;
        }
    }

    /// Freeze the graph and settle its edges; later events are ignored.
    pub fn freeze(&mut self) {
        self.state = GraphState::Frozen;
        self.settle();
    }
}

/// Phases the research loop reports to the visualiser.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResearchPhase {
    /// Endpoint probe before the run starts.
    Probing,
    /// Research-plan generation.
    Planning,
    /// Search-query round.
    Searching,
    /// Page fetch and extraction.
    Reading,
    /// Finding synthesis.
    Analyzing,
    /// Report writing.
    Writing,
    /// The run failed.
    Error,
    /// The run completed.
    Done,
}

/// Exact status labels from `PHASE_LABEL` in `researchSynapse.js`.
#[must_use]
pub const fn phase_label(phase: ResearchPhase) -> &'static str {
    match phase {
        ResearchPhase::Probing => "verifying model",
        ResearchPhase::Planning => "planning strategy",
        ResearchPhase::Searching => "searching",
        ResearchPhase::Reading => "reading sources",
        ResearchPhase::Analyzing => "analyzing findings",
        ResearchPhase::Writing => "writing report",
        ResearchPhase::Error => "error",
        ResearchPhase::Done => "complete",
    }
}

/// Collapse whitespace and truncate a label with a trailing ellipsis.
#[must_use]
pub fn concise_label(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let prefix: String = collapsed.chars().take(keep).collect();
    format!("{prefix}…")
}
