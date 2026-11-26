//! Pure decisions for document extraction and the two outstanding PDF
//! capability choices.
//!
//! Ported from `src/markitdown_runtime.py`, `src/office_doc.py` and the S10
//! findings recorded in `INCOMPLETE.md` §2.1. Every item here is a decision
//! over values that an IO-owning crate has already parsed: no network, no
//! clock, no database, no filesystem access and no document rendering. ZIP
//! reading, XML parsing, UUID generation and dependency linkage belong to the
//! crates that own those resources; they must call these functions rather
//! than re-implementing the rules.
//!
//! The load-bearing rules, each pinned by a test in `tests/doc_ops.rs`:
//!
//! * Only `.docx`, `.pptx`, `.xlsx`, `.xls` and `.epub` route through
//!   markitdown; the native extractor is a `.docx`-only fallback used *only*
//!   when markitdown is missing, never when a conversion fails.
//! * `text_content` wins over `markdown` even when it is an empty string, and
//!   an empty/whitespace Office body creates no Document row at all.
//! * F146 (PDF rasterisation) and F148 (`AcroForm` fill) are both **planned
//!   implementations**, not documented REMOVEs: `mupdf` is AGPL compatible by
//!   rung 1 and `lopdf` needs no C linkage. Neither dependency is declared by
//!   this module.

#![deny(missing_docs)]

// ─────────────────────────────────────────────────────────────────────────────
// T4384: Office/EPUB extractor selection and native .docx fallback
// ─────────────────────────────────────────────────────────────────────────────

/// Formats Python routes through markitdown (`MARKITDOWN_EXTS`).
///
/// PDFs stay on the PDF pipeline; plain text/code/csv/json/markdown/html stay
/// on the built-in text path. All comparisons are case-insensitive.
pub const MARKITDOWN_EXTENSIONS: &[&str] = &[".docx", ".pptx", ".xlsx", ".xls", ".epub"];

/// The user-facing setup hint raised when markitdown is not installed.
pub const MARKITDOWN_MISSING: &str = concat!(
    "Office/EPUB document extraction requires markitdown. Install optional ",
    "dependencies with `pip install -r requirements-optional.txt`."
);

/// Lowercase extension of a path, or `None` when it has none.
///
/// Mirrors `os.path.splitext`: a leading-dot basename such as `.bashrc` has no
/// extension, and both POSIX and Windows separators delimit the basename.
fn lower_extension(path: &str) -> Option<String> {
    let basename = path.rsplit(['/', '\\']).next()?;
    let (stem, extension) = basename.rsplit_once('.')?;
    if stem.is_empty() || extension.is_empty() {
        return None;
    }
    Some(extension.to_ascii_lowercase())
}

/// Whether the path's extension is one Python sends through markitdown.
#[must_use]
pub fn is_markitdown_format(path: &str) -> bool {
    let Some(extension) = lower_extension(path) else {
        return false;
    };
    MARKITDOWN_EXTENSIONS.iter().any(|candidate| {
        candidate
            .strip_prefix('.')
            .is_some_and(|candidate| candidate == extension)
    })
}

/// Which extractor owns a document, in Python's exact fallback order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extractor {
    /// Installed markitdown converts the Office/EPUB file to Markdown.
    MarkItDown,
    /// markitdown is absent and the file is a `.docx`: use the bundled
    /// pure-Rust-equivalent paragraph extractor.
    NativeDocx,
    /// No extractor applies: either the format is on the built-in text path,
    /// or a non-docx Office/EPUB file needs markitdown and it is missing.
    Unavailable,
}

/// Choose an extractor for a path.
///
/// The native fallback is reached only when markitdown is *unavailable* and
/// the extension is `.docx`. A markitdown conversion that throws does **not**
/// fall back to the native extractor; Python logs and returns `None` in that
/// case. A path outside [`MARKITDOWN_EXTENSIONS`] is never sent to either
/// extractor.
#[must_use]
pub fn extractor_for(path: &str, markitdown_available: bool) -> Extractor {
    if !is_markitdown_format(path) {
        return Extractor::Unavailable;
    }
    if markitdown_available {
        return Extractor::MarkItDown;
    }
    if lower_extension(path).is_some_and(|extension| extension == "docx") {
        return Extractor::NativeDocx;
    }
    Extractor::Unavailable
}

/// The two attributes Python reads from a markitdown conversion result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownResult<'a> {
    /// Preferred attribute (`result.text_content`).
    pub text_content: Option<&'a str>,
    /// Secondary attribute (`result.markdown`).
    pub markdown: Option<&'a str>,
}

/// Pick the converted Markdown from a markitdown result.
///
/// `text_content` is preferred, but a present empty string is returned as-is:
/// Python falls back only when the attribute is `None`, not when it is empty.
#[must_use]
pub fn extracted_text(result: MarkdownResult<'_>) -> Option<&str> {
    match result.text_content {
        Some(text) => Some(text),
        None => result.markdown,
    }
}

/// Join extracted `<w:p>` paragraph strings the way the native docx reader
/// does: strip each paragraph, drop the empty ones and separate the rest with
/// a blank line.
///
/// Reading `word/document.xml` and iterating `<w:t>` runs is IO and stays in
/// the caller; this is only the text-shaping decision.
#[must_use]
pub fn native_docx_text(paragraphs: &[&str]) -> Option<String> {
    let lines: Vec<&str> = paragraphs
        .iter()
        .map(|paragraph| paragraph.trim())
        .filter(|line| !line.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    Some(lines.join("\n\n"))
}

/// Gate the native fallback's output: an empty extraction is failure, not an
/// empty document.
#[must_use]
pub fn native_fallback_text<'a>(path: &str, text: Option<&'a str>) -> Option<&'a str> {
    if extractor_for(path, false) != Extractor::NativeDocx {
        return None;
    }
    text.filter(|text| !text.is_empty())
}

/// The row/version fields of an auto-created Office document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OfficeDocumentPlan<'a> {
    /// The chat session the attachment arrived in.
    pub session_id: &'a str,
    /// Document title supplied by the caller.
    pub title: &'a str,
    /// Full extracted body, stored as `current_content`.
    pub body_text: &'a str,
    /// Owner copied from the session row; `None` for shared/auth-disabled data.
    pub owner: Option<&'a str>,
    /// Python's fixed `language="markdown"`.
    pub language: &'static str,
    /// Python's `version_count=1`.
    pub version_count: u32,
    /// Python's `is_active=True`.
    pub is_active: bool,
    /// Summary of the single initial version row.
    pub version_summary: &'static str,
    /// Source of the single initial version row.
    pub version_source: &'static str,
}

/// Decide whether to create a Document for an Office attachment.
///
/// A missing, empty or whitespace-only body returns `None`: no stub Document
/// row is written. The UUIDs and the DB write belong to the caller; every
/// stored field is fixed here so a route cannot invent its own defaults.
#[must_use]
pub fn plan_office_document<'a>(
    session_id: &'a str,
    title: &'a str,
    body_text: Option<&'a str>,
    session_owner: Option<&'a str>,
) -> Option<OfficeDocumentPlan<'a>> {
    let body_text = body_text?;
    if body_text.trim().is_empty() {
        return None;
    }
    Some(OfficeDocumentPlan {
        session_id,
        title,
        body_text,
        owner: session_owner,
        language: "markdown",
        version_count: 1,
        is_active: true,
        version_summary: "Imported from Office attachment",
        version_source: "upload",
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// T4387: typed implementation-vs-REMOVE decisions for F146 and F148
// ─────────────────────────────────────────────────────────────────────────────

/// The two PDF capabilities left open by spike S10.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfCapability {
    /// F146: render a PDF page to an image (`mupdf`).
    PageRasterization,
    /// F148: fill `AcroForm` fields and stamp annotations (`lopdf`).
    AcroFormFill,
}

/// A typed decision with its reason, rather than a boolean "supported" flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityDisposition {
    /// Implement the capability; the named crate and licence are approved.
    Implement {
        /// Crate that will own the implementation.
        crate_name: &'static str,
        /// Declared licence of that crate.
        license: &'static str,
        /// Recorded reason (with the fallback ladder rung).
        reason: &'static str,
    },
    /// Deliberately removed; `reason` must be the recorded `INCOMPLETE.md`
    /// §3 entry. Neither F146 nor F148 takes this branch.
    Removed {
        /// Recorded removal reason.
        reason: &'static str,
    },
    /// Deferred for a non-licence reason.
    Deferred {
        /// Recorded deferral reason.
        reason: &'static str,
    },
}

/// Dependencies this module adds: none. Implementation must add the named
/// crate explicitly and run the licence gate at that time.
pub const PDF_NEW_DEPENDENCIES: &[&str] = &[];

/// Decide implementation vs documented REMOVE for a PDF capability.
///
/// F146 is licence-resolved, not blocked: the workspace is
/// `AGPL-3.0-or-later` so linking AGPL-3.0 `mupdf` is compatible by
/// construction (§12.3.1 rung 1). The `deny.toml` grant is deferred to
/// implementation time and must be a named `mupdf`-only exception, never a
/// global `AGPL-3.0` allowance. `poppler-rs` is rejected on evidence: an MIT
/// wrapper around GPL-2.0-or-later `libpoppler` via `poppler-sys-rs` (§12.3.2).
///
/// F148 needs no C linkage: `lopdf` 0.45.0 is MIT with zero C dependencies.
/// Spike S10 proved the object model supports a hand-built widget annotation
/// and `/AcroForm` with `/V` set, saved and read back, despite there being no
/// `AcroForm` API.
#[must_use]
pub const fn pdf_capability_decision(capability: PdfCapability) -> CapabilityDisposition {
    match capability {
        PdfCapability::PageRasterization => CapabilityDisposition::Implement {
            crate_name: "mupdf",
            license: "AGPL-3.0",
            reason: "AGENTS §12.3.1 rung 1: AGPL-3.0-or-later workspace may link AGPL-3.0 mupdf. Named deny.toml exception at implementation time; poppler-rs rejected as an MIT wrapper over GPL-2.0-or-later libpoppler (§12.3.2). Deferral is scheduling, not a REMOVE.",
        },
        PdfCapability::AcroFormFill => CapabilityDisposition::Implement {
            crate_name: "lopdf",
            license: "MIT",
            reason: "Spike S10: lopdf 0.45.0 is MIT with zero C deps; no AcroForm API, but a hand-built widget annotation plus /AcroForm /V was saved, reloaded and read back. Dependency risk retired, not a REMOVE.",
        },
    }
}

/// Whether a capability is a documented REMOVE rather than a planned feature.
///
/// Both outstanding PDF capabilities are planned implementations, so this is
/// always false for them; the round trip through the decision keeps a future
/// "removed" change from silently becoming an enabled stub.
#[must_use]
pub const fn is_removed_pdf_capability(capability: PdfCapability) -> bool {
    matches!(
        pdf_capability_decision(capability),
        CapabilityDisposition::Removed { .. }
    )
}
