//! Behavioural tests for the pure document decisions in
//! `odysseus_services::doc_ops`.
//!
//! These pin the format→extractor fallback order (markitdown first, native
//! `.docx` only when markitdown is absent), the empty-body guard on Office
//! auto-documents, and the typed implementation-vs-REMOVE decisions for the
//! two outstanding PDF capabilities. A stubbed, reordered or simplified
//! decision fails at least one test in every group.

use odysseus_services::doc_ops::{
    CapabilityDisposition, Extractor, MARKITDOWN_EXTENSIONS, MARKITDOWN_MISSING, MarkdownResult,
    PDF_NEW_DEPENDENCIES, PdfCapability, extracted_text, extractor_for, is_markitdown_format,
    is_removed_pdf_capability, native_docx_text, native_fallback_text, pdf_capability_decision,
    plan_office_document,
};

// ── T4384: Office/EPUB routing and the native .docx fallback ────────────────

#[test]
fn markitdown_format_set_is_exact_and_extension_driven() {
    assert_eq!(
        MARKITDOWN_EXTENSIONS,
        &[".docx", ".pptx", ".xlsx", ".xls", ".epub"]
    );
    for path in [
        "a.docx",
        "/tmp/Doc.DOCX",
        "sub\\book.EPUB",
        "slides.pptx",
        "sheet.XLSX",
        "legacy.xls",
    ] {
        assert!(
            is_markitdown_format(path),
            "{path} must route to markitdown"
        );
    }
    for path in [
        "a.pdf",
        "a.txt",
        "a.docx.txt",
        "a",
        ".bashrc",
        "no-extension/",
        "archive.docx.zip",
    ] {
        assert!(
            !is_markitdown_format(path),
            "{path} must not route to markitdown"
        );
    }
}

#[test]
fn extractor_fallback_order_is_markitdown_then_native_docx_only() {
    // An installed markitdown owns every routed format, including .docx.
    assert_eq!(extractor_for("letter.docx", true), Extractor::MarkItDown);
    assert_eq!(extractor_for("book.epub", true), Extractor::MarkItDown);

    // Missing markitdown falls back only for .docx; other formats and the
    // built-in text path get no extractor at all.
    assert_eq!(extractor_for("letter.docx", false), Extractor::NativeDocx);
    assert_eq!(extractor_for("letter.DOCX", false), Extractor::NativeDocx);
    assert_eq!(extractor_for("slides.pptx", false), Extractor::Unavailable);
    assert_eq!(extractor_for("book.epub", false), Extractor::Unavailable);
    assert_eq!(extractor_for("notes.txt", false), Extractor::Unavailable);
    assert_eq!(extractor_for("notes.txt", true), Extractor::Unavailable);

    assert!(MARKITDOWN_MISSING.contains("requirements-optional.txt"));
}

#[test]
fn converted_markdown_prefers_text_content_even_when_it_is_empty() {
    assert_eq!(
        extracted_text(MarkdownResult {
            text_content: Some("body"),
            markdown: Some("other"),
        }),
        Some("body")
    );
    assert_eq!(
        extracted_text(MarkdownResult {
            text_content: Some(""),
            markdown: Some("fallback"),
        }),
        Some("")
    );
    assert_eq!(
        extracted_text(MarkdownResult {
            text_content: None,
            markdown: Some("fallback"),
        }),
        Some("fallback")
    );
    assert_eq!(
        extracted_text(MarkdownResult {
            text_content: None,
            markdown: None,
        }),
        None
    );
}

#[test]
fn native_docx_text_drops_empty_paragraphs_and_empty_extractions() {
    assert_eq!(
        native_docx_text(&[" First ", "", "Second", "  ", "Third"]),
        Some("First\n\nSecond\n\nThird".to_owned())
    );
    assert_eq!(native_docx_text(&["", "  "]), None);
    assert_eq!(native_docx_text(&[]), None);

    // The fallback gate is .docx-only and an empty extraction is a failure.
    assert_eq!(
        native_fallback_text("letter.docx", Some("hello")),
        Some("hello")
    );
    assert_eq!(native_fallback_text("letter.docx", Some("")), None);
    assert_eq!(native_fallback_text("letter.docx", None), None);
    assert_eq!(native_fallback_text("slides.pptx", Some("hello")), None);
}

#[test]
fn office_document_plan_refuses_a_blank_body_and_pins_every_stored_field() {
    assert!(plan_office_document("session", "title", None, Some("alice")).is_none());
    assert!(plan_office_document("session", "title", Some(""), Some("alice")).is_none());
    assert!(plan_office_document("session", "title", Some(" \n\t "), Some("alice")).is_none());

    let plan = plan_office_document(
        "session-1",
        "Quarterly report",
        Some("full extracted body"),
        Some("alice"),
    )
    .expect("non-empty body creates a document");
    assert_eq!(plan.session_id, "session-1");
    assert_eq!(plan.title, "Quarterly report");
    assert_eq!(plan.body_text, "full extracted body");
    assert_eq!(plan.owner, Some("alice"));
    assert_eq!(plan.language, "markdown");
    assert_eq!(plan.version_count, 1);
    assert!(plan.is_active);
    assert_eq!(plan.version_summary, "Imported from Office attachment");
    assert_eq!(plan.version_source, "upload");

    let shared = plan_office_document("s", "t", Some("body"), None).expect("shared session row");
    assert_eq!(shared.owner, None);
}

// ── T4387: typed implementation-vs-REMOVE decisions for F146 and F148 ──────

#[test]
fn pdf_capabilities_are_planned_implementations_not_documented_removes() {
    const NO_NEW_DEPENDENCIES: &[&str] = &[];
    assert_eq!(PDF_NEW_DEPENDENCIES, NO_NEW_DEPENDENCIES);

    assert!(!is_removed_pdf_capability(PdfCapability::PageRasterization));
    let (crate_name, license, reason) =
        implementation(pdf_capability_decision(PdfCapability::PageRasterization));
    assert_eq!(crate_name, "mupdf");
    assert_eq!(license, "AGPL-3.0");
    assert!(reason.contains("AGPL-3.0-or-later"));
    assert!(reason.contains("poppler-rs"));

    assert!(!is_removed_pdf_capability(PdfCapability::AcroFormFill));
    let (crate_name, license, reason) =
        implementation(pdf_capability_decision(PdfCapability::AcroFormFill));
    assert_eq!(crate_name, "lopdf");
    assert_eq!(license, "MIT");
    assert!(reason.contains("zero C deps"));
    assert!(reason.contains("AcroForm"));
}

/// Unwrap an implementation decision without a test-only `panic!`.
///
/// A `Removed`/`Deferred` decision yields an empty crate name, so the caller's
/// `assert_eq!` on the crate name fails with the actual decision reason.
fn implementation(decision: CapabilityDisposition) -> (&'static str, &'static str, &'static str) {
    match decision {
        CapabilityDisposition::Implement {
            crate_name,
            license,
            reason,
        } => (crate_name, license, reason),
        CapabilityDisposition::Removed { reason } | CapabilityDisposition::Deferred { reason } => {
            ("", "", reason)
        }
    }
}
