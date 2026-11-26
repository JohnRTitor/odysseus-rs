//! Pure decisions for the remaining editor, gallery, MCP and compare surfaces.
//!
//! This module owns the *decision* half of T0901, T0902, T0903, T1816, T2010,
//! T2011, T2303 and T2308. It never touches the DOM, a database, a clock or the
//! network: a caller asks a question, gets a closed-set answer, and performs any
//! mutation itself. That split is what makes the security-relevant answers —
//! the typed wipe confirmation, the local-host redirect, the native tool
//! registration and the compare run's attachment — testable without a browser.
//!
//! The Python specifications are `static/js/document.js`,
//! `static/js/dragSort.js`, `static/js/documentLibrary.js`, `static/js/gallery.js`,
//! `routes/mcp/mcp_routes.py`, `routes/admin_wipe/admin_wipe_routes.py` and
//! `static/js/compare/`. Where the Rust deliberately tightens a Python check
//! (`is_local` in `mcp_routes.py:478` used `startswith`) the reason is given on
//! the function and pinned by a test: an ambiguous `Host` must fail closed.

use {
    crate::{
        stream_state::{ChatRunMode, DetachDecision, detach_decision},
        theme::SyntaxVars,
    },
    std::{collections::BTreeSet, fmt},
};

// ---------------------------------------------------------------------------
// T0901 — the tabbed editor: order, inline title edit, drag reorder
// ---------------------------------------------------------------------------

/// The stable identity of one open editor tab.
///
/// The Python keys its `docs` map by document id and every tab, click and drag
/// carries that id around. A newtype keeps a tab id from being confused with a
/// session id or a file path, and `Box<str>` keeps an immutable id at one word
/// (`AGENTS.md` §12.1, rule 1).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TabId(Box<str>);

impl TabId {
    /// A tab id from a string.
    #[must_use]
    pub fn new(id: impl Into<Box<str>>) -> Self {
        Self(id.into())
    }

    /// The id as a string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for TabId {
    fn from(id: &str) -> Self {
        Self::new(id)
    }
}

impl From<String> for TabId {
    fn from(id: String) -> Self {
        Self::new(id)
    }
}

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Titles longer than this are shortened the way `document.js:303` shortens them.
pub const TAB_TITLE_MAX_CHARS: usize = 24;
/// How many characters of a shortened title are kept before the ellipsis.
pub const TAB_TITLE_KEEP_CHARS: usize = 22;
/// The display title when a document has no title (`document.js:302`).
pub const UNTITLED_TITLE: &str = "Untitled";

/// Shortens a title for a tab, exactly as `title.length > 24 ? slice(0, 22) + '...'`.
///
/// The Python counts UTF-16 code units; here a `char` is one unit. For ASCII —
/// the case the UI actually renders in a tab — the two agree, and a caller only
/// slices at a boundary this function emits.
#[must_use]
pub fn short_tab_title(title: &str) -> String {
    let mut chars = title.chars();
    if chars.clone().count() <= TAB_TITLE_MAX_CHARS {
        return title.to_owned();
    }
    let mut short: String = chars.by_ref().take(TAB_TITLE_KEEP_CHARS).collect();
    short.push_str("...");
    short
}

/// One open tab: an immutable id and the title the user can edit inline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditorTab {
    id: TabId,
    title: Box<str>,
}

impl EditorTab {
    /// A tab with the given id and title.
    #[must_use]
    pub fn new(id: TabId, title: impl Into<Box<str>>) -> Self {
        Self {
            id,
            title: title.into(),
        }
    }

    /// The tab's stable id.
    #[must_use]
    pub fn id(&self) -> &TabId {
        &self.id
    }

    /// The stored title, before shortening and before the untitled fallback.
    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    /// The title a tab renders: `Untitled` when the stored title is blank.
    #[must_use]
    pub fn display_title(&self) -> &str {
        if self.title.trim().is_empty() {
            UNTITLED_TITLE
        } else {
            &self.title
        }
    }

    /// The shortened title a tab renders.
    #[must_use]
    pub fn short_title(&self) -> String {
        short_tab_title(self.display_title())
    }
}

/// The ordered tab strip, mirroring the insertion order of the Python `docs` map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabStrip {
    tabs: Vec<EditorTab>,
    active: Option<TabId>,
}

impl TabStrip {
    /// An empty strip.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens a tab. An id already open is not duplicated.
    pub fn open(&mut self, tab: EditorTab) -> bool {
        if self.tabs.iter().any(|open| open.id() == tab.id()) {
            return false;
        }
        let first = self.tabs.is_empty();
        self.tabs.push(tab);
        if first {
            self.active = self.tabs.first().map(|tab| tab.id().clone());
        }
        true
    }

    /// Closes a tab, moving the active tab to its neighbour.
    ///
    /// `document.js` closes the tab and picks an adjacent one; there is never an
    /// active id that is not in the strip.
    pub fn close(&mut self, id: &TabId) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.id() == id) else {
            return false;
        };
        self.tabs.remove(index);
        let was_active = self.active.as_ref() == Some(id);
        if was_active {
            self.active = self
                .tabs
                .get(index)
                .or_else(|| {
                    index
                        .checked_sub(1)
                        .and_then(|before| self.tabs.get(before))
                })
                .map(|tab| tab.id().clone());
        }
        true
    }

    /// Makes a tab active; an unknown id is refused.
    pub fn activate(&mut self, id: &TabId) -> bool {
        if !self.tabs.iter().any(|tab| tab.id() == id) {
            return false;
        }
        self.active = Some(id.clone());
        true
    }

    /// Renames a tab from a committed inline edit; an unknown id is refused.
    pub fn rename(&mut self, id: &TabId, title: &str) -> bool {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id() == id) else {
            return false;
        };
        tab.title = title.trim().into();
        true
    }

    /// Applies a drag reorder; `false` when either id is not open.
    pub fn reorder(&mut self, dragged: &TabId, target: &TabId) -> bool {
        let ids: Vec<TabId> = self.tabs.iter().map(|tab| tab.id().clone()).collect();
        let Some(reordered) = reorder_tabs(&ids, dragged, target) else {
            return false;
        };
        let mut ordered = Vec::with_capacity(self.tabs.len());
        for id in reordered {
            let Some(index) = self.tabs.iter().position(|tab| tab.id() == &id) else {
                return false;
            };
            ordered.push(self.tabs.remove(index));
        }
        self.tabs = ordered;
        true
    }

    /// The tabs in display order.
    #[must_use]
    pub fn tabs(&self) -> &[EditorTab] {
        &self.tabs
    }

    /// The active tab id, if any.
    #[must_use]
    pub fn active(&self) -> Option<&TabId> {
        self.active.as_ref()
    }

    /// The ids in display order.
    pub fn ids(&self) -> impl Iterator<Item = &TabId> {
        self.tabs.iter().map(EditorTab::id)
    }
}

/// Reorders ids the way `document.js:536-545` rebuilds its `docs` map.
///
/// The drop and insert indices are both taken from the *original* order, so
/// dropping a tab onto a later tab places it after that tab. The result is
/// always a permutation: no id is duplicated and none is lost. `None` is
/// returned only when an id is absent; dropping a tab on itself is a no-op.
#[must_use]
pub fn reorder_tabs(ids: &[TabId], dragged: &TabId, target: &TabId) -> Option<Vec<TabId>> {
    let from = ids.iter().position(|id| id == dragged)?;
    let to = ids.iter().position(|id| id == target)?;
    let mut reordered = ids.to_vec();
    if from == to {
        return Some(reordered);
    }
    let moved = reordered.remove(from);
    reordered.insert(to, moved);
    Some(reordered)
}

/// The key that ended an inline title edit (`document.js:486-497`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitleEditKey {
    /// Enter: commit.
    Enter,
    /// Focus loss: commit.
    Blur,
    /// Escape: cancel.
    Escape,
}

/// The outcome of an inline title edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleEdit {
    /// Keep the old title.
    Cancel,
    /// Store the draft, trimmed the way `input.value.trim()` trims it.
    Commit {
        /// The trimmed new title; empty is allowed and renders as `Untitled`.
        title: String,
    },
}

/// Decides an inline title edit without an input element or a browser event.
#[must_use]
pub fn title_edit_decision(draft: &str, key: TitleEditKey) -> TitleEdit {
    match key {
        TitleEditKey::Escape => TitleEdit::Cancel,
        TitleEditKey::Enter | TitleEditKey::Blur => TitleEdit::Commit {
            title: draft.trim().to_owned(),
        },
    }
}

// ---------------------------------------------------------------------------
// T0902 — syntax highlighting: grammar and theme variables
// ---------------------------------------------------------------------------

/// The grammar a document's editor asks its highlighter for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightGrammar {
    /// No grammar: plain text.
    Plain,
    /// Markdown, with the bracket and heading post-processing of `document.js`.
    Markdown,
    /// HTML, including SVG and XML markup rendered as `xml`.
    Html,
    /// CSV, whose "run" view is the table.
    Csv,
    /// Any other code language, named by [`HighlightDecision::language_class`].
    Code,
}

/// One token class the highlighter colours from a `--hl-*` variable.
///
/// The first eight map straight to the ten variables in `theme.rs`; the others
/// are the extra classes `document.js:7424-7462` and the CSV table add.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HighlightToken {
    /// A language keyword.
    Keyword,
    /// A string literal.
    String,
    /// A comment.
    Comment,
    /// A function name.
    Function,
    /// A numeric literal.
    Number,
    /// A built-in identifier.
    Builtin,
    /// A variable.
    Variable,
    /// A function parameter.
    Parameter,
    /// The `#` run of a Markdown heading.
    HeadingMarker,
    /// A standalone `[bracketed]` Markdown label.
    Bracket,
    /// An HTML tag name.
    Tag,
    /// An HTML attribute name.
    Attribute,
    /// A CSV header cell.
    HeaderCell,
    /// A quoted CSV field.
    Field,
}

impl HighlightToken {
    /// The theme custom property this token reads.
    #[must_use]
    pub const fn theme_var(self) -> &'static str {
        match self {
            Self::Keyword | Self::HeadingMarker | Self::HeaderCell | Self::Tag => "--hl-keyword",
            Self::String | Self::Bracket | Self::Field => "--hl-string",
            Self::Comment => "--hl-comment",
            Self::Function => "--hl-function",
            Self::Number => "--hl-number",
            Self::Builtin => "--hl-builtin",
            Self::Variable | Self::Attribute => "--hl-variable",
            Self::Parameter => "--hl-params",
        }
    }
}

/// The pure highlighting decision for one document language.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightDecision {
    grammar: HighlightGrammar,
    language_class: Box<str>,
    tokens: Vec<HighlightToken>,
}

impl HighlightDecision {
    /// The grammar to request from the highlighter.
    #[must_use]
    pub const fn grammar(&self) -> HighlightGrammar {
        self.grammar
    }

    /// The class to put on the code element, e.g. `language-xml` for `svg`.
    #[must_use]
    pub fn language_class(&self) -> &str {
        &self.language_class
    }

    /// The token classes this language colours, in application order.
    #[must_use]
    pub fn tokens(&self) -> &[HighlightToken] {
        &self.tokens
    }

    /// Resolves the decision against a theme.
    ///
    /// The colours come from [`SyntaxVars::iter`] only; there is no second
    /// palette here. A variable the theme does not publish is skipped, so a
    /// token can never pick up a hard-coded fallback colour.
    #[must_use]
    pub fn resolve<'a>(
        &self,
        theme: &'a SyntaxVars,
    ) -> Vec<(HighlightToken, &'static str, &'a str)> {
        self.tokens
            .iter()
            .filter_map(|token| {
                let var = token.theme_var();
                theme
                    .iter()
                    .find(|(name, _)| *name == var)
                    .map(|(_, value)| (*token, var, value))
            })
            .collect()
    }
}

/// Decides grammar and token classes from a document's language id.
///
/// Unknown languages fall back to plain text: a document must not be coloured
/// with a grammar the highlighter does not have. `svg` is the one deliberate
/// alias — `document.js:7591` highlights it as `xml` while keeping the document's
/// own language for preview routing.
#[must_use]
pub fn highlight_decision(language: &str) -> HighlightDecision {
    let lower = language.trim().to_ascii_lowercase();
    let (grammar, class, tokens): (HighlightGrammar, &str, &[HighlightToken]) = match lower.as_str()
    {
        "md" | "markdown" => (
            HighlightGrammar::Markdown,
            "markdown",
            &[
                HighlightToken::HeadingMarker,
                HighlightToken::Bracket,
                HighlightToken::String,
                HighlightToken::Comment,
            ],
        ),
        "html" => (
            HighlightGrammar::Html,
            "html",
            &[
                HighlightToken::Tag,
                HighlightToken::Attribute,
                HighlightToken::String,
                HighlightToken::Comment,
            ],
        ),
        "svg" | "xml" => (
            HighlightGrammar::Html,
            "xml",
            &[
                HighlightToken::Tag,
                HighlightToken::Attribute,
                HighlightToken::String,
                HighlightToken::Comment,
            ],
        ),
        "csv" => (
            HighlightGrammar::Csv,
            "csv",
            &[
                HighlightToken::HeaderCell,
                HighlightToken::Field,
                HighlightToken::Number,
            ],
        ),
        "python" | "javascript" | "typescript" | "bash" | "sh" | "shell" | "css" | "json"
        | "yaml" | "sql" | "rust" | "go" | "java" | "c" | "cpp" => (
            HighlightGrammar::Code,
            match lower.as_str() {
                "sh" | "shell" => "bash",
                other => other,
            },
            &[
                HighlightToken::Keyword,
                HighlightToken::String,
                HighlightToken::Comment,
                HighlightToken::Number,
                HighlightToken::Function,
                HighlightToken::Builtin,
                HighlightToken::Variable,
                HighlightToken::Parameter,
            ],
        ),
        _ => (HighlightGrammar::Plain, "", &[]),
    };
    HighlightDecision {
        grammar,
        language_class: class.into(),
        tokens: tokens.to_vec(),
    }
}

// ---------------------------------------------------------------------------
// T0903 — the document library modal
// ---------------------------------------------------------------------------

/// The four sub-tabs of the library modal (`documentLibrary.js:1611-1614`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryTab {
    /// Chat sessions.
    Chats,
    /// Documents — the default tab.
    Documents,
    /// Completed research reports.
    Research,
    /// Archived documents and chats.
    Archive,
}

impl LibraryTab {
    /// Parses a tab id, refusing anything outside the closed set.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        let bytes = id.as_bytes();
        if bytes == b"chats" {
            Some(Self::Chats)
        } else if bytes == b"documents" {
            Some(Self::Documents)
        } else if bytes == b"research" {
            Some(Self::Research)
        } else if bytes == b"archive" {
            Some(Self::Archive)
        } else {
            None
        }
    }

    /// The tab id used in the DOM and in the header label map.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chats => "chats",
            Self::Documents => "documents",
            Self::Research => "research",
            Self::Archive => "archive",
        }
    }

    /// The header text shown for this tab.
    #[must_use]
    pub const fn header_label(self) -> &'static str {
        match self {
            Self::Chats => "Chats",
            Self::Documents => "Documents",
            Self::Research => "Research",
            Self::Archive => "Archive",
        }
    }
}

/// The four sort modes, spelled exactly as the Python select values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibrarySort {
    /// Most recently updated first — the default on open.
    Recent,
    /// Oldest first.
    Oldest,
    /// Most edits first (documents).
    Edits,
    /// Alphabetical.
    Alpha,
    /// Most messages first (chats).
    MostMessages,
}

impl LibrarySort {
    /// The value sent to the library endpoint.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Recent => "recent",
            Self::Oldest => "oldest",
            Self::Edits => "edits",
            Self::Alpha => "alpha",
            Self::MostMessages => "most-messages",
        }
    }
}

/// The DOM-free state of the library modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryView {
    open: bool,
    tab: LibraryTab,
    search: String,
    language: Option<Box<str>>,
    sort: LibrarySort,
}

/// Opens the library, resetting the filters the way `openLibrary` does.
#[must_use]
pub fn open_library(tab: LibraryTab) -> LibraryView {
    LibraryView {
        open: true,
        tab,
        search: String::new(),
        language: None,
        sort: LibrarySort::Recent,
    }
}

/// Closes the library. Closing an already-closed modal is a no-op.
pub fn close_library(view: &mut LibraryView) -> bool {
    if !view.open {
        return false;
    }
    view.open = false;
    true
}

impl LibraryView {
    /// Whether the modal is open.
    #[must_use]
    pub const fn is_open(&self) -> bool {
        self.open
    }

    /// The active sub-tab.
    #[must_use]
    pub const fn tab(&self) -> LibraryTab {
        self.tab
    }

    /// Switches sub-tab, refusing an unknown one.
    pub fn switch_tab(&mut self, tab: LibraryTab) {
        self.tab = tab;
    }

    /// Sets the search text.
    pub fn set_search(&mut self, search: &str) {
        search.clone_into(&mut self.search);
    }

    /// Sets the language chip filter; `None` clears it.
    pub fn set_language(&mut self, language: Option<&str>) {
        self.language = language.map(Into::into);
    }

    /// Sets the sort mode.
    pub fn set_sort(&mut self, sort: LibrarySort) {
        self.sort = sort;
    }

    /// The query parameters for one library fetch, in Python's insertion order.
    ///
    /// The archive flag is derived from the active tab rather than stored as a
    /// second boolean that could disagree with it.
    #[must_use]
    pub fn query_params(&self, offset: usize, limit: usize) -> Vec<(&'static str, String)> {
        let mut params = vec![
            ("sort", self.sort.as_str().to_owned()),
            ("offset", offset.to_string()),
            ("limit", limit.to_string()),
        ];
        if !self.search.is_empty() {
            params.push(("search", self.search.clone()));
        }
        if let Some(language) = &self.language {
            params.push(("language", language.to_string()));
        }
        if self.tab == LibraryTab::Archive {
            params.push(("archived", "true".to_owned()));
        }
        params
    }
}

/// Splits a library search into the terms `_hlSearch` marks, longest first.
///
/// The Python deduplicates with a `Set` and sorts by length descending; ties
/// have no defined order there, so this keeps first-appearance order for them
/// to stay deterministic.
#[must_use]
pub fn search_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for term in query.split_whitespace() {
        if !terms.iter().any(|seen| seen == term) {
            terms.push(term.to_owned());
        }
    }
    terms.sort_by_key(|term| std::cmp::Reverse(term.chars().count()));
    terms
}

// ---------------------------------------------------------------------------
// T1816 — the gallery grid and selection
// ---------------------------------------------------------------------------

/// Column width from `gallery.js:103` (160px tile plus an 8px gap).
pub const GALLERY_COLUMN_WIDTH_PX: usize = 168;
/// Row height from `gallery.js:104`.
pub const GALLERY_ROW_HEIGHT_PX: usize = 200;
/// The grid never has fewer than two columns.
pub const GALLERY_MIN_COLUMNS: usize = 2;
/// The smallest page `_computeFetchLimit` returns.
pub const GALLERY_MIN_LIMIT: usize = 24;
/// The backend's page-size cap.
pub const GALLERY_MAX_LIMIT: usize = 100;

/// Computes the gallery page size from the grid width and viewport height.
///
/// The Python reads both from the DOM; the arithmetic is the pure part. Two
/// buffer rows are added so a scroll does not immediately need another fetch.
#[must_use]
pub fn gallery_fetch_limit(grid_width_px: usize, viewport_height_px: usize) -> usize {
    let columns = (grid_width_px / GALLERY_COLUMN_WIDTH_PX).max(GALLERY_MIN_COLUMNS);
    let rows = viewport_height_px / GALLERY_ROW_HEIGHT_PX
        + usize::from(!viewport_height_px.is_multiple_of(GALLERY_ROW_HEIGHT_PX))
        + 2;
    columns
        .saturating_mul(rows)
        .clamp(GALLERY_MIN_LIMIT, GALLERY_MAX_LIMIT)
}

/// Whether a gallery grid accepts thumbnail clicks as selections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GalleryMode {
    /// Clicks open the item.
    #[default]
    Browse,
    /// Clicks toggle selection and the bulk bar is shown.
    Select,
}

/// The gallery's multi-selection state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GallerySelection {
    mode: GalleryMode,
    selected: BTreeSet<Box<str>>,
}

impl GallerySelection {
    /// Enters select mode without clearing what was already selected.
    pub fn enter_select_mode(&mut self) {
        self.mode = GalleryMode::Select;
    }

    /// Leaves select mode and clears the selection, as the Select button does.
    pub fn exit_select_mode(&mut self) {
        self.mode = GalleryMode::Browse;
        self.selected.clear();
    }

    /// Toggles one item; a browse-mode click never changes the selection.
    pub fn toggle(&mut self, id: &str) -> bool {
        if self.mode != GalleryMode::Select {
            return false;
        }
        let id: Box<str> = id.into();
        if !self.selected.remove(&id) {
            self.selected.insert(id);
        }
        true
    }

    /// Selects exactly the visible ids, replacing any prior selection.
    pub fn select_all(&mut self, ids: &[&str]) {
        if self.mode != GalleryMode::Select {
            return;
        }
        self.selected = ids.iter().map(|id| (*id).into()).collect();
    }

    /// Whether an item is selected.
    #[must_use]
    pub fn is_selected(&self, id: &str) -> bool {
        self.selected.contains(id)
    }

    /// The selected ids in stable order.
    pub fn selected(&self) -> impl Iterator<Item = &str> {
        self.selected.iter().map(std::convert::AsRef::as_ref)
    }

    /// How many items are selected.
    #[must_use]
    pub fn count(&self) -> usize {
        self.selected.len()
    }

    /// The current mode.
    #[must_use]
    pub const fn mode(&self) -> GalleryMode {
        self.mode
    }
}

// ---------------------------------------------------------------------------
// T2010 — MCP routes and the authorize response
// ---------------------------------------------------------------------------

/// The three OAuth routes under `/api/mcp/oauth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpOAuthRoute {
    /// `GET /oauth/authorize/{server_id}`.
    Authorize,
    /// `GET /oauth/callback`.
    Callback,
    /// `POST /oauth/exchange/{server_id}`.
    Exchange,
    /// Not one of the OAuth routes.
    Other,
}

/// Classifies an MCP OAuth route by method and path, ignoring the server id.
///
/// A closed set matters here: a typo must land in [`McpOAuthRoute::Other`],
/// never in the route that returns a redirect.
#[must_use]
pub fn oauth_route(method: &str, path: &str) -> McpOAuthRoute {
    let Some(rest) = path.strip_prefix("/api/mcp/oauth/") else {
        return McpOAuthRoute::Other;
    };
    let has_server = |prefix: &str| {
        rest.strip_prefix(prefix)
            .is_some_and(|id| !id.is_empty() && !id.contains('/') && !id.contains('?'))
    };
    if method.eq_ignore_ascii_case("get") && has_server("authorize/") {
        McpOAuthRoute::Authorize
    } else if method.eq_ignore_ascii_case("get") && rest == "callback" {
        McpOAuthRoute::Callback
    } else if method.eq_ignore_ascii_case("post") && has_server("exchange/") {
        McpOAuthRoute::Exchange
    } else {
        McpOAuthRoute::Other
    }
}

/// What `/api/mcp/oauth/authorize` returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorizeResponse {
    /// A 302 to the provider, for a request from the same machine.
    Redirect302,
    /// An HTML page with the URL paste-back form, for a remote device.
    HtmlPasteBack,
}

/// Decides the authorize response from the request's `Host` header.
///
/// The Python used `host.startswith("localhost") or host.startswith("127.0.0.1")`,
/// which also classifies `localhost.example.com` as local and redirects a
/// remote user into a callback that cannot reach them. Here the authority is
/// parsed first: only an exact loopback name, with an optional port, is local.
/// An empty, malformed or spoofed header fails closed to the paste-back page.
#[must_use]
pub fn authorize_response(host: &str) -> AuthorizeResponse {
    if is_local_authority(host) {
        AuthorizeResponse::Redirect302
    } else {
        AuthorizeResponse::HtmlPasteBack
    }
}

/// Whether an authority names the local machine, with an optional port.
fn is_local_authority(authority: &str) -> bool {
    if authority.is_empty()
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'@' | b'/' | b'?' | b'#'))
    {
        return false;
    }
    if let Some(inner) = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        let (host, tail) = inner;
        return host.eq_ignore_ascii_case("::1")
            && (tail.is_empty() || tail.strip_prefix(':').is_some_and(|port| !port.is_empty()));
    }
    if authority.bytes().filter(|byte| *byte == b':').count() > 1 {
        return false; // an unbracketed IPv6 literal is ambiguous
    }
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

/// The relative form action on the paste-back page (`mcp_routes.py:680`).
///
/// Relative on purpose: an absolute `http://` action is blocked as mixed
/// content on the HTTPS deployments that need paste-back.
pub const OAUTH_EXCHANGE_ACTION: &str = "/api/mcp/oauth/exchange/";

/// Builds the paste-back form action for one server id.
///
/// The id is HTML-attribute escaped, so a server id from the database cannot
/// close the attribute and inject markup into the page.
#[must_use]
pub fn paste_back_action(server_id: &str) -> String {
    let mut out = String::with_capacity(OAUTH_EXCHANGE_ACTION.len() + server_id.len());
    out.push_str(OAUTH_EXCHANGE_ACTION);
    for ch in server_id.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// T2011 — built-in servers as native tools
// ---------------------------------------------------------------------------

/// One built-in server that is registered as a native Rust tool.
///
/// The Python keeps qualified MCP names for these (`tool_execution.py:563`);
/// the Rust registry owns them in-process, so the bare tool name is what a
/// caller sees and no subprocess or network handshake is involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeTool {
    /// The Python server id this tool replaces.
    pub server_id: &'static str,
    /// The bare native tool name.
    pub tool_name: &'static str,
}

impl NativeTool {
    /// The name the tool registry must register.
    #[must_use]
    pub const fn name(self) -> &'static str {
        self.tool_name
    }
}

/// The closed set of built-in servers folded into native tools.
///
/// These are the server entries of `_MCP_TOOL_MAP` in `tool_execution.py`. The
/// stdio-only servers (`image_gen`, `memory`, `rag`, `email`) and the NPX
/// browser are not in this set: they are not folded into native execution.
/// In particular `image_gen` MUST NOT appear — `generate_image` has no Rust
/// backend and is deliberately absent from `FUNCTION_TOOL_SCHEMAS` (T1809).
/// Registering it natively would advertise a tool that cannot run (N2).
pub const BUILTIN_NATIVE_TOOLS: [NativeTool; 5] = [
    NativeTool {
        server_id: "bash",
        tool_name: "bash",
    },
    NativeTool {
        server_id: "python",
        tool_name: "python",
    },
    NativeTool {
        server_id: "filesystem",
        tool_name: "read_file",
    },
    NativeTool {
        server_id: "web_search",
        tool_name: "web_search",
    },
    NativeTool {
        server_id: "web_fetch",
        tool_name: "web_fetch",
    },
];

/// Looks up the native tool owned by a built-in server id.
#[must_use]
pub fn native_tool_for(server_id: &str) -> Option<&'static NativeTool> {
    BUILTIN_NATIVE_TOOLS
        .iter()
        .find(|tool| tool.server_id == server_id)
}

/// How a server id is registered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// Registered in-process under this native tool.
    Native(&'static NativeTool),
    /// Not a folded built-in: no native tool is registered for it.
    External,
}

/// Decides registration for one server id, without contacting anything.
#[must_use]
pub fn builtin_registration(server_id: &str) -> Registration {
    native_tool_for(server_id).map_or(Registration::External, Registration::Native)
}

/// Registers the native tools for these server ids, in caller order.
///
/// Unknown ids are skipped rather than invented; a duplicate id registers its
/// tool once, which is what a tool registry with unique names requires.
#[must_use]
pub fn register_native_tools(server_ids: &[&str]) -> Vec<&'static NativeTool> {
    let mut registered = Vec::with_capacity(server_ids.len().min(BUILTIN_NATIVE_TOOLS.len()));
    for id in server_ids {
        if let Some(tool) = native_tool_for(id)
            && !registered.contains(&tool)
        {
            registered.push(tool);
        }
    }
    registered
}

// ---------------------------------------------------------------------------
// T2303 — the compare layout, reusing the existing detach decision
// ---------------------------------------------------------------------------

/// The largest number of panes the compare grid supports (`compare/index.js:4`).
pub const MAX_COMPARE_PANES: usize = 8;
/// The largest number of columns (`compare/index.js:347`).
pub const MAX_COMPARE_COLUMNS: usize = 4;

/// How many columns a compare grid of `pane_count` panes uses.
///
/// `None` for zero panes or more than [`MAX_COMPARE_PANES`] — there is no
/// permissive fallback that would render a single pane as "side by side".
#[must_use]
pub fn compare_columns(pane_count: usize) -> Option<usize> {
    if pane_count == 0 || pane_count > MAX_COMPARE_PANES {
        return None;
    }
    Some(pane_count.min(MAX_COMPARE_COLUMNS))
}

/// The layout decision for a compare view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompareLayout {
    /// Number of panes, all visible at once.
    pub pane_count: usize,
    /// Columns in the grid; panes beyond four wrap but stay side by side.
    pub columns: usize,
    /// The send mode, used by `crate::stream_state` for detachment.
    pub run_mode: ChatRunMode,
    /// The decision from the existing `detach_decision`, never a second copy.
    pub detach: DetachDecision,
}

/// Decides the compare layout.
///
/// Compare mode is attached because [`crate::stream_state::detach_decision`]
/// says so — the detach rule is not restated here. A caller that changed that
/// rule would change this answer too.
#[must_use]
pub fn compare_layout(pane_count: usize) -> Option<CompareLayout> {
    let columns = compare_columns(pane_count)?;
    Some(CompareLayout {
        pane_count,
        columns,
        run_mode: ChatRunMode::Compare,
        detach: detach_decision(ChatRunMode::Compare),
    })
}

// ---------------------------------------------------------------------------
// T2308 — danger-zone wipes: typed confirmation and typestate
// ---------------------------------------------------------------------------

/// The eight wipe categories of `admin_wipe_routes.py:71-164`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeKind {
    /// Chat sessions and messages.
    Chats,
    /// Memory rows, files and vector store.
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

impl WipeKind {
    /// Parses a wipe kind, lowercasing and trimming as the Python route does.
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

    /// The route segment and the exact typed confirmation name.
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

    /// The plural label shown in the confirmation dialog.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Chats => "chats",
            Self::Memory => "memory entries",
            Self::Skills => "skills",
            Self::Notes => "notes",
            Self::Tasks => "tasks",
            Self::Documents => "documents",
            Self::Gallery => "gallery images",
            Self::Calendar => "calendar items",
        }
    }
}

/// Every wipe category, in the order the danger zone lists them.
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

/// What a wipe will target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeTarget {
    /// One category.
    Category(WipeKind),
    /// All categories, the Python UI's `__all__` button.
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

    /// The exact string the user must type to confirm this target.
    #[must_use]
    pub const fn confirmation_name(&self) -> &'static str {
        match self {
            Self::All => "__all__",
            Self::Category(kind) => kind.as_str(),
        }
    }

    /// The categories this target wipes, in order.
    #[must_use]
    pub fn kinds(&self) -> Vec<WipeKind> {
        match self {
            Self::All => WIPE_KINDS.to_vec(),
            Self::Category(kind) => vec![*kind],
        }
    }
}

/// Arms a wipe. Arming alone never authorises a destructive action.
#[must_use]
pub const fn arm_wipe(target: WipeTarget) -> WipeArmed {
    WipeArmed::new(target)
}

/// An armed wipe. It carries no authority to perform a wipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WipeArmed {
    target: WipeTarget,
}

impl WipeArmed {
    /// Arms a wipe; this alone never authorises it.
    #[must_use]
    pub const fn new(target: WipeTarget) -> Self {
        Self { target }
    }

    /// The target this arm refers to.
    #[must_use]
    pub const fn target(&self) -> WipeTarget {
        self.target
    }

    /// Requires an exact typed confirmation of [`WipeTarget::confirmation_name`].
    ///
    /// No trimming, case folding or prefix matching: `gallery images`,
    /// `Gallery` and `gallery ` all refuse. This is the only way to obtain a
    /// [`WipeConfirmed`], so a caller cannot wipe with just an armed request.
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
    /// The typed confirmation did not name the target exactly.
    NameMismatch {
        /// The name that would have been accepted.
        expected: &'static str,
    },
}

/// A wipe whose target name was typed exactly.
///
/// The constructor is private to this module. Consumers that perform a
/// destructive action should accept this type rather than [`WipeArmed`], so an
/// unconfirmed request cannot compile at the call site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WipeConfirmed {
    target: WipeTarget,
}

impl WipeConfirmed {
    /// The confirmed target.
    #[must_use]
    pub const fn target(&self) -> WipeTarget {
        self.target
    }

    /// The categories the caller may now wipe.
    #[must_use]
    pub fn kinds(&self) -> Vec<WipeKind> {
        self.target.kinds()
    }
}

/// The result of attempting to confirm an armed wipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WipeDecision {
    /// The typed name did not match; nothing may be wiped.
    Refused(WipeRefusal),
    /// The typed name matched exactly.
    Confirmed(WipeConfirmed),
}
