//! More pure document decisions, ported from
//! `routes/document/document_routes.py`, `src/agent_loop.py`,
//! `core/middleware.py` and `static/js/document.js`.
//!
//! Every item here is a **decision** over values supplied by the caller: no DB,
//! no clock, no network, no PDF rendering. The store owns the version table
//! and the ZIP writer; this module decides what must be written and in which
//! order. Keeping those decisions pure lets the load-bearing invariants be
//! pinned by deterministic tests (a no-op save still writes a version row,
//! stream events are emitted before `doc_update`, export names are sanitized
//! and owner-scoped, and the PDF preview gets its own exact CSP).

#![deny(missing_docs)]

use std::collections::BTreeSet;

// ── T0900: every update writes a version row ────────────────────────────────

/// The path through which a document update arrived.
///
/// Each route that can change a document maps to one variant; all of them
/// funnel through [`plan_update`], which always returns a version row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateSource {
    /// A user's manual editor save.
    User,
    /// An agent document-tool edit.
    Agent,
    /// Restoring an earlier version.
    Restore,
    /// Re-extracting OCR text from the linked PDF.
    Ocr,
    /// Merging a reply into an existing email draft.
    EmailDraft,
}

impl UpdateSource {
    /// Every update path, so callers (and tests) can cover them exhaustively.
    pub const ALL: [Self; 5] = [
        Self::User,
        Self::Agent,
        Self::Restore,
        Self::Ocr,
        Self::EmailDraft,
    ];

    /// Summary recorded for this path when the caller supplies none.
    #[must_use]
    pub const fn default_summary(self) -> &'static str {
        match self {
            Self::User => "Manual edit",
            Self::Agent => "Agent edit",
            Self::Restore => "Restored version",
            Self::Ocr => "PDF text re-extracted (OCR)",
            Self::EmailDraft => "Updated existing email draft",
        }
    }
}

/// Whether an update changed the document bytes.
///
/// This is descriptive only: [`ContentChange::Unchanged`] still produces a
/// version row, because a checkpoint save is part of the document's history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentChange {
    /// The incoming content differs from the stored content.
    Changed,
    /// The incoming content is byte-identical to the stored content.
    Unchanged,
}

/// A row that must be inserted into the document-version table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionRow {
    /// One-based version number assigned to the row.
    pub version_number: u64,
    /// Full content snapshot stored in the row.
    pub content: String,
    /// Why the version was written.
    pub summary: String,
    /// Which update path produced the version.
    pub source: UpdateSource,
}

/// The complete pure outcome of an update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateDecision {
    /// Content the document must hold after the update.
    pub document_content: String,
    /// Version count the document must hold after the update.
    pub version_count: u64,
    /// Version row that must be written in the same transaction.
    ///
    /// Always present — including for byte-identical saves — so no update
    /// path can silently drop history.
    pub version: VersionRow,
    /// Whether the update changed the document bytes.
    pub change: ContentChange,
}

/// Decide the state transition for any document update.
///
/// Every call returns exactly one [`VersionRow`], even when
/// `incoming_content` equals `current_content`. The store owns the
/// transaction; this function only decides what must be written.
#[must_use]
pub fn plan_update(
    current_content: &str,
    current_version_count: u64,
    incoming_content: &str,
    source: UpdateSource,
    summary: Option<&str>,
) -> UpdateDecision {
    let change = if current_content == incoming_content {
        ContentChange::Unchanged
    } else {
        ContentChange::Changed
    };
    let version_number = current_version_count.saturating_add(1);
    let summary = summary
        .filter(|text| !text.trim().is_empty())
        .unwrap_or_else(|| source.default_summary());
    UpdateDecision {
        document_content: incoming_content.to_owned(),
        version_count: version_number,
        version: VersionRow {
            version_number,
            content: incoming_content.to_owned(),
            summary: summary.to_owned(),
            source,
        },
        change,
    }
}

/// The pure outcome of creating a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreateDecision {
    /// Version count the new document starts with.
    pub version_count: u64,
    /// Initial version row written alongside the document.
    pub version: VersionRow,
}

/// Decide the initial version state for a newly created document.
///
/// Creation is version 1 with an "Initial version" snapshot, so the first
/// edit can increment to 2 without a special case.
#[must_use]
pub fn plan_create(content: &str, summary: Option<&str>) -> CreateDecision {
    let summary = summary
        .filter(|text| !text.trim().is_empty())
        .unwrap_or("Initial version");
    CreateDecision {
        version_count: 1,
        version: VersionRow {
            version_number: 1,
            content: content.to_owned(),
            summary: summary.to_owned(),
            source: UpdateSource::User,
        },
    }
}

// ── T0904: document ↔ chat streaming bridge ────────────────────────────────

/// Whether a document tool result may affect the editor at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolResultStatus {
    /// Successful and authorized: editor events are allowed.
    Successful,
    /// Failed or unauthorized: the editor must not be touched.
    Rejected,
}

/// The document tool that produced a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentTool {
    /// `create_document`.
    Create,
    /// `update_document`.
    Update,
}

/// The completed-document payload carried by a `doc_update` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocUpdate {
    /// Persisted document id.
    pub doc_id: String,
    /// Persisted content.
    pub content: String,
    /// Persisted version number.
    pub version: u64,
    /// Persisted title (empty when unchanged).
    pub title: String,
    /// Persisted language (empty when unchanged).
    pub language: String,
}

/// A single editor-facing SSE event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    /// Opens a streaming placeholder in the editor.
    DocStreamOpen {
        /// Title to show while streaming.
        title: String,
        /// Language to show while streaming (empty when unknown).
        language: String,
    },
    /// Appends content to the streaming placeholder.
    DocStreamDelta {
        /// Content streamed so far.
        content: String,
    },
    /// Finalizes the stream and installs the persisted document.
    DocUpdate(DocUpdate),
}

/// Split a `create_document` tool body into title, language and content.
///
/// Mirrors `_document_stream_events`: the first line is the title, and the
/// second line is the language only when it is alphabetic and shorter than 20
/// characters; the rest is the streamed body.
fn split_create_body(block_content: &str) -> (String, String, String) {
    let lines: Vec<&str> = block_content.trim().lines().collect();
    let title = lines
        .first()
        .map_or(String::new(), |line| line.trim().to_owned());
    let (language, body) = if let Some(second) = lines.get(1) {
        let candidate = second.trim();
        if !candidate.is_empty()
            && candidate.chars().count() < 20
            && candidate.chars().all(char::is_alphabetic)
        {
            (candidate.to_owned(), lines[2..].join("\n"))
        } else {
            (String::new(), lines[1..].join("\n"))
        }
    } else {
        (String::new(), String::new())
    };
    (title, language, body)
}

/// Build the authorized stream events for a tool block.
fn stream_events(tool: DocumentTool, block_content: &str) -> Vec<StreamEvent> {
    match tool {
        DocumentTool::Create => {
            let (title, language, body) = split_create_body(block_content);
            let mut events = vec![StreamEvent::DocStreamOpen { title, language }];
            if !body.is_empty() {
                events.push(StreamEvent::DocStreamDelta { content: body });
            }
            events
        }
        DocumentTool::Update => vec![
            StreamEvent::DocStreamOpen {
                title: String::new(),
                language: String::new(),
            },
            StreamEvent::DocStreamDelta {
                content: block_content.trim().to_owned(),
            },
        ],
    }
}

/// Decide the ordered editor events for a completed document tool call.
///
/// The `doc_stream_open` / `doc_stream_delta` events are always placed before
/// `doc_update`: the frontend's `streamDocFinalize()` runs on `doc_update`, so
/// a reversed order leaves the stream open and makes the editor enter diff
/// mode against the stale pre-update document. A rejected or unauthorized
/// result emits nothing at all.
#[must_use]
pub fn plan_tool_events(
    status: ToolResultStatus,
    tool: DocumentTool,
    block_content: &str,
    update: Option<DocUpdate>,
) -> Vec<StreamEvent> {
    if status == ToolResultStatus::Rejected {
        return Vec::new();
    }
    let mut events = stream_events(tool, block_content);
    if let Some(update) = update {
        events.push(StreamEvent::DocUpdate(update));
    }
    events
}

/// Whether an event sequence puts `doc_update` ahead of a stream event.
///
/// This is the exact ordering hazard that makes the editor enter diff mode;
/// it is exposed so the hazard can be asserted independently of the planner.
#[must_use]
pub fn enters_diff_mode(events: &[StreamEvent]) -> bool {
    let mut seen_update = false;
    for event in events {
        if matches!(event, StreamEvent::DocUpdate(_)) {
            seen_update = true;
        } else if seen_update {
            return true;
        }
    }
    false
}

// ── T0907: export ZIP filename/manifest decision ───────────────────────────

/// Maximum number of characters kept from a title for an archive filename.
pub const ZIP_NAME_LIMIT: usize = 60;

/// Sanitize a title into a safe archive filename stem.
///
/// Preserves letters, digits, `_`, `-`, `.` and spaces (the Python
/// `[^\w\-. ]+` allow-list), truncates to [`ZIP_NAME_LIMIT`] characters,
/// trims the edges and falls back to the (also sanitized) document id when
/// nothing usable remains. A stem made only of dots is treated as empty so a
/// title like `..` cannot become a parent-directory path.
#[must_use]
pub fn sanitize_zip_basename(title: &str, fallback_id: &str) -> String {
    let kept: String = title
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ' '))
        .take(ZIP_NAME_LIMIT)
        .collect();
    let trimmed = kept.trim();
    if trimmed.is_empty() || trimmed.chars().all(|c| c == '.') {
        let fallback: String = fallback_id
            .chars()
            .filter(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.'))
            .take(ZIP_NAME_LIMIT)
            .collect();
        return if fallback.is_empty() || fallback.chars().all(|c| c == '.') {
            "document".to_owned()
        } else {
            fallback
        };
    }
    trimmed.to_owned()
}

/// Archive extension selected by a document language.
///
/// `text` and every unrecognised language use `.txt`.
#[must_use]
pub fn extension_for_language(language: &str) -> &'static str {
    match language {
        "javascript" => ".js",
        "python" => ".py",
        "html" => ".html",
        "css" => ".css",
        "markdown" => ".md",
        "json" => ".json",
        "yaml" => ".yml",
        "bash" => ".sh",
        "sql" => ".sql",
        "rust" => ".rs",
        "go" => ".go",
        "java" => ".java",
        "c" => ".c",
        "cpp" => ".cpp",
        "typescript" => ".ts",
        "ruby" => ".rb",
        "php" => ".php",
        "xml" => ".xml",
        "toml" => ".toml",
        "ini" => ".ini",
        _ => ".txt",
    }
}

/// One document considered for a bulk ZIP export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportDocument {
    /// Stable document id, used as the filename fallback.
    pub id: String,
    /// User-facing title used to build the filename.
    pub title: String,
    /// Language key selecting the extension.
    pub language: String,
    /// Document body, copied verbatim into the archive.
    pub content: String,
    /// Owner stamp; only documents owned by the requester are exported.
    pub owner: Option<String>,
}

/// A single file to write into the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipEntry {
    /// Sanitized, de-duplicated path inside the archive.
    pub filename: String,
    /// File contents.
    pub content: String,
}

/// Pure outcome of a bulk ZIP export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZipManifest {
    /// At least one owned document will be written.
    Ready {
        /// Archive entries, in request order.
        entries: Vec<ZipEntry>,
    },
    /// The caller selected no document ids.
    NoDocumentsSelected,
    /// Every selected document belonged to another owner.
    NoOwnedDocuments,
}

/// Decide which files a bulk ZIP export must contain.
///
/// `effective_user` must be the resolved owning user (never a role name such
/// as `api`): a document is exported only when its owner stamp matches
/// exactly. Names are sanitized and de-duplicated before the archive writer
/// sees them, so no caller-supplied title can escape the archive root.
#[must_use]
pub fn plan_zip_manifest<'a>(
    documents: impl IntoIterator<Item = &'a ExportDocument>,
    effective_user: &str,
) -> ZipManifest {
    let mut documents = documents.into_iter().peekable();
    if documents.peek().is_none() {
        return ZipManifest::NoDocumentsSelected;
    }

    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut entries = Vec::new();
    for doc in documents {
        if doc.owner.as_deref() != Some(effective_user) {
            continue;
        }
        let base = sanitize_zip_basename(&doc.title, &doc.id);
        let extension = extension_for_language(&doc.language);
        let has_extension = base.contains('.');
        let mut name = if has_extension {
            base.clone()
        } else {
            format!("{base}{extension}")
        };
        let mut index = 1usize;
        while !used.insert(name.clone()) {
            name = if has_extension {
                format!("{base}-{index}")
            } else {
                format!("{base}-{index}{extension}")
            };
            index += 1;
        }
        entries.push(ZipEntry {
            filename: name,
            content: doc.content.clone(),
        });
    }

    if entries.is_empty() {
        ZipManifest::NoOwnedDocuments
    } else {
        ZipManifest::Ready { entries }
    }
}

// ── T0913: PDF CSP branch ───────────────────────────────────────────────────

// The two values below are a deliberate mirror of the single owner at
// `crates/agent/src/research_loop.rs` (`REPORT_CSP`, `PDF_PREVIEW_CSP`). The
// services and agent crates do not depend on each other, so a `pub use` would
// need a Cargo.toml edge; instead `services/tests/document_more.rs` and
// `agent/tests/research_loop.rs` `include_str!` the owner's source and assert
// byte equality. Changing either literal without the other fails those tests.

/// Exact CSP for the document-library PDF preview branch.
///
/// Mirrors `odysseus_agent::research_loop::PDF_PREVIEW_CSP`; see the note
/// above.
pub const PDF_PREVIEW_CSP: &str = "default-src 'none'; frame-ancestors 'self'";

/// CSP for self-contained research report pages.
///
/// Mirrors `odysseus_agent::research_loop::REPORT_CSP`; see the note above.
pub const REPORT_CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; font-src 'self'; img-src 'self' data: blob: https:; connect-src 'self'; frame-ancestors 'none'";

/// Default CSP template; the web layer substitutes the per-request nonce.
pub const DEFAULT_CSP_TEMPLATE: &str = "default-src 'self'; script-src 'self' 'nonce-{nonce}' https://cdn.jsdelivr.net; style-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; font-src 'self' https://cdn.jsdelivr.net; img-src 'self' data: blob: https:; media-src 'self' blob:; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'";

/// The security-header branch a request path falls into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CspBranch {
    /// A self-contained visual report page.
    Report,
    /// A tool render endpoint, which emits no framing headers at all.
    ToolRender,
    /// The document-library PDF preview iframe.
    DocumentPdfPreview,
    /// Every other route.
    Default,
}

/// The exact `X-Frame-Options` value for branches that emit one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOptions {
    /// `DENY`, for every route except the PDF preview.
    Deny,
    /// `SAMEORIGIN`, only for the PDF preview.
    SameOrigin,
}

/// Pure framing/CSP decision for a request path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecurityHeaders {
    /// The matched branch.
    pub branch: CspBranch,
    /// The exact CSP value, or `None` when the branch sets no CSP.
    pub csp: Option<&'static str>,
    /// The frame-options value, or `None` when the branch sets no framing header.
    pub frame_options: Option<FrameOptions>,
}

/// Classify a request path into a security-header branch.
///
/// The prefix/suffix checks mirror the middleware: `render-pdf` must be an
/// exact suffix under `/api/document/`, so `export-pdf`, `render-pdfx` and
/// `/api/documents/…` stay on the strict default branch.
#[must_use]
pub fn classify_path(path: &str) -> CspBranch {
    if path.starts_with("/api/research/report/") {
        CspBranch::Report
    } else if path.starts_with("/api/tools/") && path.ends_with("/render") {
        CspBranch::ToolRender
    } else if path.starts_with("/api/document/") && path.ends_with("/render-pdf") {
        CspBranch::DocumentPdfPreview
    } else {
        CspBranch::Default
    }
}

/// Decide the framing and CSP headers for a request path.
#[must_use]
pub fn security_headers_for(path: &str) -> SecurityHeaders {
    match classify_path(path) {
        CspBranch::Report => SecurityHeaders {
            branch: CspBranch::Report,
            csp: Some(REPORT_CSP),
            frame_options: Some(FrameOptions::Deny),
        },
        CspBranch::ToolRender => SecurityHeaders {
            branch: CspBranch::ToolRender,
            csp: None,
            frame_options: None,
        },
        CspBranch::DocumentPdfPreview => SecurityHeaders {
            branch: CspBranch::DocumentPdfPreview,
            csp: Some(PDF_PREVIEW_CSP),
            frame_options: Some(FrameOptions::SameOrigin),
        },
        CspBranch::Default => SecurityHeaders {
            branch: CspBranch::Default,
            csp: Some(DEFAULT_CSP_TEMPLATE),
            frame_options: Some(FrameOptions::Deny),
        },
    }
}
