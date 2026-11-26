//! Pure decisions for the document code-runner button and PDF import,
//! rasterisation, annotation and export, ported from `static/js/codeRunner.js`,
//! `static/js/document.js`, `src/pdf_forms.py`, `src/pdf_form_doc.py`,
//! `src/pdf_runtime.py` and `routes/document/document_routes.py`.
//!
//! Everything here is a **decision** over values supplied by the caller: no PDF
//! rendering, DB, network, clock or filesystem IO. The PDF reader (`lopdf`),
//! the raster backend (`mupdf`/`poppler`) and the route own the IO; this module
//! decides which language may run, whether an import is a form, which fields
//! survive extraction, which backend may be used, which `{{annot:…}}` markers
//! are well formed, and what an export must stamp and clean up. Keeping those
//! decisions pure makes the load-bearing invariants testable without a PDF:
//! foreign signatures are never stamped, every allocated temporary path is
//! always present in the cleanup plan, malformed markers are refused whole,
//! unknown run languages are refused, and rasterisation fails closed when no
//! backend is available.

#![deny(missing_docs)]

use std::{collections::HashMap, fmt};

// ── T0908: code-runner button ───────────────────────────────────────────────

/// The languages the Python editor accepts for its Run button.
///
/// The aliases are exactly those used by `codeRunner.js` and `document.js`;
/// every other document language is previewed or edited, never executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunLanguage {
    /// `python` / `py`, executed as a server-side script.
    Python,
    /// `bash` / `sh` / `shell` / `zsh`, executed as a server-side script.
    Bash,
    /// `javascript` / `js`, executed in the browser.
    JavaScript,
    /// `html` / `svg` / `xml`, rendered in the sandboxed preview.
    Html,
}

/// How an accepted language is dispatched by the editor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// `POST /api/shell/exec` with a Python wrapper.
    ServerPython,
    /// `POST /api/shell/exec` with a bash wrapper.
    ServerBash,
    /// The in-browser JavaScript runner.
    BrowserJavaScript,
    /// The sandboxed HTML/SVG/XML iframe.
    PreviewHtml,
}

/// The pure decision for one Run-button click.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunDecision {
    /// The canonical language, independent of the alias used.
    pub language: RunLanguage,
    /// Where the code is executed or previewed.
    pub mode: RunMode,
}

/// A language that is not on the Python code-runner allow-list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedLanguage {
    /// The language exactly as supplied by the caller.
    pub language: String,
}

impl fmt::Display for UnsupportedLanguage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unsupported run language: {}", self.language)
    }
}

impl std::error::Error for UnsupportedLanguage {}

/// Decide whether the Run button may act on `language`.
///
/// Matching is ASCII case-insensitive and ignores surrounding whitespace, but
/// is exact otherwise: an unknown language (including a near miss such as
/// `python3`, `typescript` or `bash -c`) is refused rather than guessed.
///
/// # Errors
///
/// Returns [`UnsupportedLanguage`] when `language` is not one of the aliases
/// accepted by the Python editor.
pub fn code_runner_decision(language: &str) -> Result<RunDecision, UnsupportedLanguage> {
    let decision = match language.trim().to_ascii_lowercase().as_str() {
        "python" | "py" => RunDecision {
            language: RunLanguage::Python,
            mode: RunMode::ServerPython,
        },
        "bash" | "sh" | "shell" | "zsh" => RunDecision {
            language: RunLanguage::Bash,
            mode: RunMode::ServerBash,
        },
        "javascript" | "js" => RunDecision {
            language: RunLanguage::JavaScript,
            mode: RunMode::BrowserJavaScript,
        },
        "html" | "svg" | "xml" => RunDecision {
            language: RunLanguage::Html,
            mode: RunMode::PreviewHtml,
        },
        _ => {
            return Err(UnsupportedLanguage {
                language: language.to_owned(),
            });
        }
    };
    Ok(decision)
}

// ── T0909: PDF import → form fields ─────────────────────────────────────────

/// The `AcroForm` widget types, mirroring `PyMuPDF`'s `PDF_WIDGET_TYPE_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidgetType {
    /// An unrecognised widget type.
    Unknown,
    /// A push button.
    Button,
    /// A checkbox.
    Checkbox,
    /// A radio button.
    Radio,
    /// A text field.
    Text,
    /// A list box.
    ListBox,
    /// A combo box.
    ComboBox,
    /// A signature field.
    Signature,
}

impl WidgetType {
    /// Parse a field type name as emitted by the PDF reader.
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "button" => Self::Button,
            "checkbox" => Self::Checkbox,
            "radio" => Self::Radio,
            "text" => Self::Text,
            "listbox" => Self::ListBox,
            "combobox" => Self::ComboBox,
            "signature" => Self::Signature,
            _ => Self::Unknown,
        }
    }

    /// The Python-side name of this type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Button => "button",
            Self::Checkbox => "checkbox",
            Self::Radio => "radio",
            Self::Text => "text",
            Self::ListBox => "listbox",
            Self::ComboBox => "combobox",
            Self::Signature => "signature",
        }
    }
}

/// The type of an extracted field, after signature-name and checkbox-group
/// normalisation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormFieldType {
    /// An unrecognised field type.
    Unknown,
    /// A push button.
    Button,
    /// A single checkbox.
    Checkbox,
    /// A radio button.
    Radio,
    /// A text field (or a text widget that names a signature).
    Text,
    /// A list box.
    ListBox,
    /// A combo box.
    ComboBox,
    /// Several checkboxes sharing a name, with distinct on-states.
    Choice,
    /// A signature placeholder.
    Signature,
}

impl FormFieldType {
    /// The Python-side name of this type.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Button => "button",
            Self::Checkbox => "checkbox",
            Self::Radio => "radio",
            Self::Text => "text",
            Self::ListBox => "listbox",
            Self::ComboBox => "combobox",
            Self::Choice => "choice",
            Self::Signature => "signature",
        }
    }

    const fn from_widget(widget: WidgetType) -> Self {
        match widget {
            WidgetType::Unknown => Self::Unknown,
            WidgetType::Button => Self::Button,
            WidgetType::Checkbox => Self::Checkbox,
            WidgetType::Radio => Self::Radio,
            WidgetType::Text => Self::Text,
            WidgetType::ListBox => Self::ListBox,
            WidgetType::ComboBox => Self::ComboBox,
            WidgetType::Signature => Self::Signature,
        }
    }
}

/// One `AcroForm` widget as read from the PDF by the caller.
///
/// This is already-parsed data: the PDF reader owns the page and widget tree.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Widget<'a> {
    /// The `AcroForm` field name; unnamed widgets are skipped on extraction.
    pub name: &'a str,
    /// The widget's declared type.
    pub field_type: WidgetType,
    /// The field label, when the PDF carries one.
    pub label: &'a str,
    /// The current field value.
    pub value: &'a str,
    /// The checkbox/radio "on" state, or an empty string.
    pub on_state: &'a str,
    /// Choice values for a list/combo widget.
    pub choice_values: &'a [&'a str],
    /// One-based page number of the widget.
    pub page: u32,
    /// The widget rectangle as `[x0, y0, x1, y1]` in PDF user units.
    pub rect: [f64; 4],
    /// Whether `AcroForm` flag bit 2 (required) is set.
    pub required: bool,
}

/// One deduplicated field ready for the editor's markdown rendering.
#[derive(Debug, Clone, PartialEq)]
pub struct FormField {
    /// The `AcroForm` field name.
    pub name: String,
    /// The normalised field type.
    pub field_type: FormFieldType,
    /// A label supplied by the PDF, or empty when none was found.
    pub label: String,
    /// The current value.
    pub value: String,
    /// Selectable options, including distinct checkbox on-states.
    pub options: Vec<String>,
    /// One-based page number of the first widget in the group.
    pub page: u32,
    /// Rectangle of the first widget in the group.
    pub rect: [f64; 4],
    /// Whether the field is required.
    pub required: bool,
}

/// The Python `sign(?:ed|ature)` name test, without a regex dependency.
fn names_a_signature(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    lowered.contains("signed") || lowered.contains("signature")
}

/// Decide whether an imported PDF is a fillable form rather than content.
///
/// Port of `has_form_fields`: require at least three widgets that are not real
/// signature widgets, so a stray stamp box in an exported invoice cannot
/// hijack the chat with a form-fill prompt. Unnamed widgets count here, as they
/// do in Python.
#[must_use]
pub fn has_form_fields(widgets: &[Widget<'_>]) -> bool {
    widgets
        .iter()
        .filter(|widget| widget.field_type != WidgetType::Signature)
        .take(3)
        .count()
        == 3
}

#[derive(Debug, Clone)]
struct FieldGroup {
    field: FormField,
    on_states: Vec<String>,
    last_widget_type: WidgetType,
}

/// Extract one field per unique name, preserving first-seen order.
///
/// Port of `extract_fields`: text widgets named like signatures become
/// `signature` fields, and several checkbox widgets sharing a name collapse to
/// one `choice` field whose options are their distinct on-states. Widgets whose
/// name is empty are skipped. Label inference from nearby page text needs the
/// rendered page and therefore belongs to the reader; here an empty label is
/// filled from a later widget in the same group when one carries one.
#[must_use]
pub fn extract_fields(widgets: &[Widget<'_>]) -> Vec<FormField> {
    let mut groups: HashMap<String, usize> = HashMap::new();
    let mut order: Vec<FieldGroup> = Vec::new();

    for widget in widgets {
        if widget.name.is_empty() {
            continue;
        }
        let on_state = widget.on_state.to_owned();
        if let Some(&index) = groups.get(widget.name) {
            let group = &mut order[index];
            let label = widget.label.trim();
            if group.field.label.is_empty() && !label.is_empty() {
                label.clone_into(&mut group.field.label);
            }
            if group.field.value.is_empty() && !widget.value.is_empty() {
                widget.value.clone_into(&mut group.field.value);
            }
            if !on_state.is_empty() && !group.on_states.contains(&on_state) {
                group.on_states.push(on_state.clone());
                group.field.options.push(on_state);
            }
            if widget.field_type == WidgetType::Checkbox && group.on_states.len() > 1 {
                group.field.field_type = FormFieldType::Choice;
            }
            group.last_widget_type = widget.field_type;
            continue;
        }

        let field_type = if widget.field_type == WidgetType::Text && names_a_signature(widget.name)
        {
            FormFieldType::Signature
        } else {
            FormFieldType::from_widget(widget.field_type)
        };
        let mut options: Vec<String> = widget
            .choice_values
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        if options.is_empty() && !on_state.is_empty() {
            options.push(on_state.clone());
        }
        let on_states = if on_state.is_empty() {
            Vec::new()
        } else {
            vec![on_state]
        };
        groups.insert(widget.name.to_owned(), order.len());
        order.push(FieldGroup {
            field: FormField {
                name: widget.name.to_owned(),
                field_type,
                label: widget.label.trim().to_owned(),
                value: widget.value.to_owned(),
                options,
                page: widget.page,
                rect: widget.rect,
                required: widget.required,
            },
            on_states,
            last_widget_type: widget.field_type,
        });
    }

    order.into_iter().map(|group| group.field).collect()
}

// ── T0910: PDF rasterisation backend ────────────────────────────────────────

/// The optional native PDF raster backends, both with recorded licences.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterBackend {
    /// The `mupdf` backend.
    Mupdf,
    /// The `poppler` backend.
    Poppler,
}

impl RasterBackend {
    /// Every backend, so callers can probe them exhaustively.
    pub const ALL: [Self; 2] = [Self::Mupdf, Self::Poppler];

    /// The short name used in diagnostics and configuration.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mupdf => "mupdf",
            Self::Poppler => "poppler",
        }
    }
}

/// Which backends the current binary can actually load.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BackendAvailability {
    /// Whether the `mupdf` backend is compiled in and loadable.
    pub mupdf: bool,
    /// Whether the `poppler` backend is compiled in and loadable.
    pub poppler: bool,
}

impl BackendAvailability {
    /// Whether `backend` is loadable.
    #[must_use]
    pub const fn available(self, backend: RasterBackend) -> bool {
        match backend {
            RasterBackend::Mupdf => self.mupdf,
            RasterBackend::Poppler => self.poppler,
        }
    }
}

/// Whether a caller may accept a different backend from the preferred one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendRequirement {
    /// Any working backend is acceptable.
    AnyAvailable,
    /// Only the preferred backend is acceptable; no fallback is permitted.
    Exact,
}

/// Why rasterisation must be refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendRefusal {
    /// Neither backend is available, so rendering must fail closed.
    NoBackend,
    /// The required backend is unavailable; the other one must not be used.
    RequiredUnavailable(RasterBackend),
}

/// Whether the selected backend was the caller's preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendSelection {
    /// The preferred backend is available and was selected.
    Preferred,
    /// The preferred backend is missing and the other backend was selected.
    Fallback,
}

/// The pure backend-selection decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RasterDecision {
    /// The backend the renderer must use.
    pub backend: RasterBackend,
    /// Whether this was a fallback from the caller's preference.
    pub selection: BackendSelection,
}

/// Select a raster backend, failing closed when none can be used.
///
/// With [`BackendRequirement::Exact`] a missing preferred backend is an error
/// even if the other backend is present: there is no silent substitution where
/// the caller requires a particular renderer.
///
/// # Errors
///
/// Returns [`BackendRefusal::NoBackend`] when neither backend is loadable, or
/// [`BackendRefusal::RequiredUnavailable`] when an exact backend is required
/// but missing.
pub fn choose_raster_backend(
    preference: RasterBackend,
    requirement: BackendRequirement,
    availability: BackendAvailability,
) -> Result<RasterDecision, BackendRefusal> {
    if !availability.mupdf && !availability.poppler {
        return Err(BackendRefusal::NoBackend);
    }
    if requirement == BackendRequirement::Exact && !availability.available(preference) {
        return Err(BackendRefusal::RequiredUnavailable(preference));
    }
    if availability.available(preference) {
        return Ok(RasterDecision {
            backend: preference,
            selection: BackendSelection::Preferred,
        });
    }
    let other = RasterBackend::ALL
        .into_iter()
        .find(|backend| availability.available(*backend))
        .ok_or(BackendRefusal::NoBackend)?;
    Ok(RasterDecision {
        backend: other,
        selection: BackendSelection::Fallback,
    })
}

// ── T0911: markdown-embedded `{{annot:…}}` markers ──────────────────────────

/// The maximum accepted length of an annotation id.
pub const MAX_ANNOTATION_ID_LEN: usize = 128;

/// The prefix of a freeform-annotation marker.
const ANNOT_PREFIX: &str = "{{annot:";
/// The suffix of a freeform-annotation marker.
const ANNOT_SUFFIX: &str = "}}";

/// The supported freeform annotation kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationKind {
    /// A text box.
    Text,
    /// A check mark.
    Check,
    /// A signature stamp.
    Signature,
}

impl AnnotationKind {
    /// The Python-side name of this kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Check => "check",
            Self::Signature => "signature",
        }
    }
}

/// A validated `{{annot:…}}` marker.
///
/// Coordinates are page percentages in `0..=100`, as in the Python annotation
/// pane; the renderer scales them to PDF user units when stamping.
#[derive(Debug, Clone, PartialEq)]
pub struct AnnotMarker {
    /// A safe identifier: ASCII letters, digits, `_` and `-` only.
    pub id: String,
    /// One-based page number.
    pub page: u32,
    /// Left edge as a page percentage.
    pub x: f64,
    /// Top edge as a page percentage.
    pub y: f64,
    /// Width as a page percentage.
    pub width: f64,
    /// Height as a page percentage.
    pub height: f64,
    /// What the annotation draws.
    pub kind: AnnotationKind,
    /// Text line-height multiplier.
    pub line_height: f64,
    /// The annotation's text, or `signature:<id>` for a signature.
    pub value: String,
}

/// Why a marker was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerRefusal {
    /// The marker has a stray brace or no closing `}}`.
    UnbalancedBraces,
    /// A field is missing its `key=value` shape or has an unknown key.
    InvalidField,
    /// A field appeared more than once.
    DuplicateField(&'static str),
    /// A required field is absent.
    MissingField(&'static str),
    /// The id looks like a path traversal (`.`, `/`, `\` or percent-encoded).
    Traversal,
    /// The id is empty, over-long or contains an unsafe character.
    InvalidId,
    /// A numeric field is not a finite number.
    InvalidNumber(&'static str),
    /// A numeric field is outside its accepted range.
    OutOfRange(&'static str),
    /// The `kind` field is not a known annotation kind.
    InvalidKind,
}

impl fmt::Display for MarkerRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnbalancedBraces => formatter.write_str("unbalanced marker braces"),
            Self::InvalidField => formatter.write_str("invalid annotation field"),
            Self::DuplicateField(field) => write!(formatter, "duplicate field: {field}"),
            Self::MissingField(field) => write!(formatter, "missing field: {field}"),
            Self::Traversal => formatter.write_str("traversal in annotation id"),
            Self::InvalidId => formatter.write_str("invalid annotation id"),
            Self::InvalidNumber(field) => write!(formatter, "invalid number for {field}"),
            Self::OutOfRange(field) => write!(formatter, "out-of-range value for {field}"),
            Self::InvalidKind => formatter.write_str("unknown annotation kind"),
        }
    }
}

impl std::error::Error for MarkerRefusal {}

/// One candidate marker: either fully parsed or fully refused.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedMarker {
    /// Every field was present and valid.
    Accepted(AnnotMarker),
    /// The marker was malformed; no partial marker was emitted.
    Refused(MarkerRefusal),
}

impl ParsedMarker {
    /// The marker, when it was accepted.
    #[must_use]
    pub const fn marker(&self) -> Option<&AnnotMarker> {
        match self {
            Self::Accepted(marker) => Some(marker),
            Self::Refused(_) => None,
        }
    }

    /// The refusal reason, when the marker was rejected.
    #[must_use]
    pub const fn refusal(&self) -> Option<MarkerRefusal> {
        match self {
            Self::Accepted(_) => None,
            Self::Refused(reason) => Some(*reason),
        }
    }
}

/// Validate an annotation id, rejecting anything that could address a path.
fn validate_annotation_id(id: &str) -> Result<(), MarkerRefusal> {
    if id.is_empty() || id.len() > MAX_ANNOTATION_ID_LEN {
        return Err(MarkerRefusal::InvalidId);
    }
    let lowered = id.to_ascii_lowercase();
    if id.contains('.')
        || id.contains('/')
        || id.contains('\\')
        || lowered.contains("%2e")
        || lowered.contains("%2f")
        || lowered.contains("%5c")
    {
        return Err(MarkerRefusal::Traversal);
    }
    if id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        Ok(())
    } else {
        Err(MarkerRefusal::InvalidId)
    }
}

/// Inverse of the editor's `_escapeAnnotationValue`: `\\n` → newline,
/// `\\\\` → `\\`, and any other escape yields the escaped character.
fn unescape_annotation_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            match next {
                'n' => out.push('\n'),
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn set_once<T>(slot: &mut Option<T>, value: T, field: &'static str) -> Result<(), MarkerRefusal> {
    if slot.replace(value).is_some() {
        Err(MarkerRefusal::DuplicateField(field))
    } else {
        Ok(())
    }
}

fn parse_percentage(raw: &str, field: &'static str) -> Result<f64, MarkerRefusal> {
    let value = raw
        .trim()
        .parse::<f64>()
        .map_err(|_| MarkerRefusal::InvalidNumber(field))?;
    if !value.is_finite() {
        return Err(MarkerRefusal::InvalidNumber(field));
    }
    if (0.0..=100.0).contains(&value) {
        Ok(value)
    } else {
        Err(MarkerRefusal::OutOfRange(field))
    }
}

/// Parse one marker body, refusing the whole marker if any field is bad.
fn parse_marker_body(body: &str) -> Result<AnnotMarker, MarkerRefusal> {
    let mut id: Option<&str> = None;
    let mut page: Option<u32> = None;
    let mut x: Option<f64> = None;
    let mut y: Option<f64> = None;
    let mut width: Option<f64> = None;
    let mut height: Option<f64> = None;
    let mut kind: Option<AnnotationKind> = None;
    let mut line_height: Option<f64> = None;
    let mut value: Option<String> = None;

    let mut segments = body.split(';');
    while let Some(segment) = segments.next() {
        let Some((key, raw)) = segment.split_once('=') else {
            return Err(MarkerRefusal::InvalidField);
        };
        match key.trim() {
            "id" => set_once(&mut id, raw, "id")?,
            "page" => {
                let parsed = raw
                    .trim()
                    .parse::<u32>()
                    .map_err(|_| MarkerRefusal::InvalidNumber("page"))?;
                if parsed == 0 {
                    return Err(MarkerRefusal::OutOfRange("page"));
                }
                set_once(&mut page, parsed, "page")?;
            }
            "x" => set_once(&mut x, parse_percentage(raw, "x")?, "x")?,
            "y" => set_once(&mut y, parse_percentage(raw, "y")?, "y")?,
            "w" => set_once(&mut width, parse_percentage(raw, "w")?, "w")?,
            "h" => set_once(&mut height, parse_percentage(raw, "h")?, "h")?,
            "kind" => {
                let parsed = match raw.trim() {
                    "text" => AnnotationKind::Text,
                    "check" => AnnotationKind::Check,
                    "signature" => AnnotationKind::Signature,
                    _ => return Err(MarkerRefusal::InvalidKind),
                };
                set_once(&mut kind, parsed, "kind")?;
            }
            "lh" => {
                let parsed = raw
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| MarkerRefusal::InvalidNumber("lh"))?;
                if !parsed.is_finite() {
                    return Err(MarkerRefusal::InvalidNumber("lh"));
                }
                if !(0.1..=10.0).contains(&parsed) {
                    return Err(MarkerRefusal::OutOfRange("lh"));
                }
                set_once(&mut line_height, parsed, "lh")?;
            }
            "value" => {
                let mut raw_value = raw.to_owned();
                for rest in segments.by_ref() {
                    raw_value.push(';');
                    raw_value.push_str(rest);
                }
                set_once(&mut value, raw_value, "value")?;
                break;
            }
            _ => return Err(MarkerRefusal::InvalidField),
        }
    }

    let id = id.ok_or(MarkerRefusal::MissingField("id"))?;
    validate_annotation_id(id)?;
    let page = page.ok_or(MarkerRefusal::MissingField("page"))?;
    let x = x.ok_or(MarkerRefusal::MissingField("x"))?;
    let y = y.ok_or(MarkerRefusal::MissingField("y"))?;
    let width = width.ok_or(MarkerRefusal::MissingField("w"))?;
    let height = height.ok_or(MarkerRefusal::MissingField("h"))?;
    let value = unescape_annotation_value(&value.unwrap_or_default());
    Ok(AnnotMarker {
        id: id.to_owned(),
        page,
        x,
        y,
        width,
        height,
        kind: kind.unwrap_or(AnnotationKind::Text),
        line_height: line_height.unwrap_or(1.3),
        value,
    })
}

/// Parse every `{{annot:…}}` candidate in markdown, in source order.
///
/// A candidate with unbalanced braces, a path-like id or any malformed field
/// yields exactly one [`ParsedMarker::Refused`] and never a truncated marker.
/// The scan resumes after the whole candidate, so a well-formed marker later
/// in the document is still returned.
#[must_use]
pub fn parse_annot_markers(content: &str) -> Vec<ParsedMarker> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(relative) = content[cursor..].find(ANNOT_PREFIX) {
        let start = cursor + relative;
        let body_start = start + ANNOT_PREFIX.len();
        let Some(end_relative) = content[body_start..].find(ANNOT_SUFFIX) else {
            out.push(ParsedMarker::Refused(MarkerRefusal::UnbalancedBraces));
            break;
        };
        let body_end = body_start + end_relative;
        let after = body_end + ANNOT_SUFFIX.len();
        let unbalanced = content[body_start..body_end]
            .bytes()
            .any(|byte| matches!(byte, b'{' | b'}'))
            || content[after..].starts_with('}');
        let parsed = if unbalanced {
            Err(MarkerRefusal::UnbalancedBraces)
        } else {
            parse_marker_body(&content[body_start..body_end])
        };
        out.push(match parsed {
            Ok(marker) => ParsedMarker::Accepted(marker),
            Err(reason) => ParsedMarker::Refused(reason),
        });
        cursor = after;
        while content[cursor..].starts_with('}') {
            cursor += 1;
        }
    }
    out
}

/// Return only the well-formed annotation markers in markdown.
#[must_use]
pub fn accepted_annotations(content: &str) -> Vec<AnnotMarker> {
    parse_annot_markers(content)
        .into_iter()
        .filter_map(|parsed| match parsed {
            ParsedMarker::Accepted(marker) => Some(marker),
            ParsedMarker::Refused(_) => None,
        })
        .collect()
}

// ── T0912: AcroForm fill + export ───────────────────────────────────────────

/// The `signature:<id>` prefix stored in a signature field's markdown value.
const SIGNATURE_PREFIX: &str = "signature:";

/// One value recovered from the editor's markdown, keyed by field name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FieldValue<'a> {
    /// The `AcroForm` field name.
    pub name: &'a str,
    /// The edited value.
    pub value: &'a str,
}

/// A field's selection of a stored signature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureSelection<'a> {
    /// The field whose value names a signature.
    pub field_name: &'a str,
    /// The signature id after the `signature:` prefix.
    pub signature_id: &'a str,
}

/// A signature row as returned by the store, already PNG-verified.
///
/// The owner is the account that uploaded the signature; a row without an
/// owner can never match a signed-in user and is therefore never stamped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignatureRow<'a> {
    /// The signature id.
    pub id: &'a str,
    /// The owning account, when the row has one.
    pub owner: Option<&'a str>,
    /// Canonical base64 PNG data.
    pub png_b64: &'a str,
}

/// The `signature:<id>` value parser, returning `None` for unusable values.
#[must_use]
pub fn signature_id_from_value(value: &str) -> Option<&str> {
    let id = value.strip_prefix(SIGNATURE_PREFIX)?.trim();
    (!id.is_empty()).then_some(id)
}

/// The split of markdown values into fill values and signature selections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueSplit<'a> {
    /// Values to write back into ordinary `AcroForm` fields.
    pub fill: Vec<(&'a str, &'a str)>,
    /// Signature selections to resolve against the store.
    pub signatures: Vec<SignatureSelection<'a>>,
    /// Signature fields whose value is not a usable `signature:<id>`.
    pub ignored: Vec<&'a str>,
}

/// Split edited values by the schema's signature field names.
///
/// A signature field is never written as ordinary field text: its value is
/// either a selection to resolve or is ignored.
#[must_use]
pub fn split_field_values<'a>(
    signature_fields: &[&str],
    values: &'a [FieldValue<'a>],
) -> ValueSplit<'a> {
    let mut split = ValueSplit {
        fill: Vec::with_capacity(values.len()),
        signatures: Vec::new(),
        ignored: Vec::new(),
    };
    for value in values {
        if signature_fields.contains(&value.name) {
            if let Some(id) = signature_id_from_value(value.value) {
                split.signatures.push(SignatureSelection {
                    field_name: value.name,
                    signature_id: id,
                });
            } else {
                split.ignored.push(value.name);
            }
        } else {
            split.fill.push((value.name, value.value));
        }
    }
    split
}

/// Why a signature selection produced no stamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureDrop {
    /// There is no authenticated owner context, so ownership cannot be proven.
    NoOwnerContext,
    /// Rows with this id exist, but none belongs to the current user.
    ForeignOwner,
    /// No row has this id.
    UnknownId,
    /// The owned row has no PNG data.
    EmptyPng,
}

/// A selection that was refused, for diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DroppedSelection {
    /// The field whose selection was refused.
    pub field_name: String,
    /// The signature id that was requested.
    pub signature_id: String,
    /// Why no stamp was produced.
    pub reason: SignatureDrop,
}

/// A stamp to burn into a named signature field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureStamp<'a> {
    /// The field to stamp.
    pub field_name: String,
    /// The owner's canonical base64 PNG data.
    pub png_b64: &'a str,
}

/// The result of resolving signature selections against stored rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureResolution<'a> {
    /// Stamps that the renderer may write, all owned by `effective_user`.
    pub stamps: Vec<SignatureStamp<'a>>,
    /// Selections that were refused, in input order.
    pub dropped: Vec<DroppedSelection>,
}

/// Resolve selections against signature rows, filtering strictly by owner.
///
/// Even when two rows share an id, only the row whose owner equals a non-empty
/// `effective_user` can become a stamp; ambiguous or missing ownership fails
/// closed. This is the security gate that stops a crafted markdown id from
/// exporting someone else's signature.
#[must_use]
pub fn resolve_signatures<'a>(
    rows: &'a [SignatureRow<'a>],
    selections: &[SignatureSelection<'_>],
    effective_user: Option<&str>,
) -> SignatureResolution<'a> {
    let user = effective_user.filter(|name| !name.trim().is_empty());
    let mut stamps = Vec::new();
    let mut dropped = Vec::new();

    for selection in selections {
        let Some(user) = user else {
            dropped.push(DroppedSelection {
                field_name: selection.field_name.to_owned(),
                signature_id: selection.signature_id.to_owned(),
                reason: SignatureDrop::NoOwnerContext,
            });
            continue;
        };
        let owned = rows.iter().find(|row| {
            row.id == selection.signature_id && row.owner == Some(user) && !row.png_b64.is_empty()
        });
        if let Some(row) = owned {
            stamps.push(SignatureStamp {
                field_name: selection.field_name.to_owned(),
                png_b64: row.png_b64,
            });
            continue;
        }
        let reason = if rows
            .iter()
            .any(|row| row.id == selection.signature_id && row.owner == Some(user))
        {
            SignatureDrop::EmptyPng
        } else if rows.iter().any(|row| row.id == selection.signature_id) {
            SignatureDrop::ForeignOwner
        } else {
            SignatureDrop::UnknownId
        };
        dropped.push(DroppedSelection {
            field_name: selection.field_name.to_owned(),
            signature_id: selection.signature_id.to_owned(),
            reason,
        });
    }

    SignatureResolution { stamps, dropped }
}

/// The three write stages of a PDF export, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportStage {
    /// Write the ordinary field values into a fresh PDF.
    Fill,
    /// Stamp the owner-filtered signatures.
    StampSignatures,
    /// Burn the freeform annotations on top.
    StampAnnotations,
}

impl ExportStage {
    /// Every stage, in order.
    pub const ALL: [Self; 3] = [Self::Fill, Self::StampSignatures, Self::StampAnnotations];
}

/// An injected failure used to exercise the cleanup decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportRun {
    /// Every attempted stage succeeds.
    Succeeds,
    /// The named stage fails when it is attempted.
    FailsAt(ExportStage),
}

/// One PDF write the route must perform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportStep {
    /// The stage to run.
    pub stage: ExportStage,
    /// The temporary path the stage writes to.
    pub output_path: String,
}

/// When the temporary files must be unlinked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupTiming {
    /// Success: after the response has been fully sent.
    AfterResponse,
    /// Failure: before the error leaves the handler.
    BeforeError,
}

/// The temp files that must be unlinked, on every exit path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupPlan {
    /// Every path allocated during this request.
    pub paths: Vec<String>,
    /// When the route must unlink them.
    pub timing: CleanupTiming,
}

impl CleanupPlan {
    /// Whether `path` is included in the cleanup plan.
    #[must_use]
    pub fn covers(&self, path: &str) -> bool {
        self.paths.iter().any(|allocated| allocated == path)
    }
}

/// The terminal outcome of an export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportOutcome {
    /// The PDF is ready to be sent.
    Delivered {
        /// The path of the final PDF.
        path: String,
        /// The sanitized download name.
        file_name: String,
    },
    /// Filling failed, so no PDF may be sent.
    Failed {
        /// The stage that failed.
        stage: ExportStage,
    },
}

/// The complete pure decision for one export request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan<'a> {
    /// The writes the route must perform, in order.
    pub steps: Vec<ExportStep>,
    /// Owner-filtered stamps to apply in the stamp stage.
    pub stamps: Vec<SignatureStamp<'a>>,
    /// Signature selections that were refused.
    pub dropped_signatures: Vec<DroppedSelection>,
    /// Stages that failed but were non-fatal, as in the Python route.
    pub warnings: Vec<ExportStage>,
    /// The terminal outcome.
    pub outcome: ExportOutcome,
    /// The unconditional cleanup of every allocated temp file.
    pub cleanup: CleanupPlan,
}

impl ExportPlan<'_> {
    /// The path of the delivered PDF, or `None` on a failed fill.
    #[must_use]
    pub fn final_path(&self) -> Option<&str> {
        match &self.outcome {
            ExportOutcome::Delivered { path, .. } => Some(path),
            ExportOutcome::Failed { .. } => None,
        }
    }
}

/// All inputs to [`plan_export`], supplied by the route after parsing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportInputs<'a> {
    /// Temp path for `fill_fields` output; always allocated.
    pub filled_temp: &'a str,
    /// Temp path for `stamp_signatures` output; allocated only if stamps exist.
    pub stamped_temp: &'a str,
    /// Temp path for `stamp_annotations` output; allocated only if markers exist.
    pub annotated_temp: &'a str,
    /// Signature rows returned by the store.
    pub signature_rows: &'a [SignatureRow<'a>],
    /// Field names of signature fields in the sidecar schema.
    pub signature_fields: &'a [&'a str],
    /// Edited values recovered from the markdown.
    pub values: &'a [FieldValue<'a>],
    /// Freeform annotation markers recovered from the markdown.
    pub annotations: &'a [AnnotMarker],
    /// The authenticated user used for signature ownership checks.
    pub effective_user: Option<&'a str>,
    /// Document title used for the download name.
    pub download_title: &'a str,
    /// Injected failure point, used to verify failure-path cleanup.
    pub run: ExportRun,
}

/// Build the sanitized `<slug>_annotated.pdf` download name.
#[must_use]
pub fn export_file_name(title: &str) -> String {
    let mut slug = String::with_capacity(title.len().min(80));
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.ends_with('_') {
            slug.push('_');
        }
    }
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() {
        "form_annotated.pdf".to_owned()
    } else {
        format!("{}_annotated.pdf", &trimmed[..trimmed.len().min(80)])
    }
}

/// Decide the export stages, filtered stamps and temp-file cleanup.
///
/// Every allocated path is recorded in [`CleanupPlan::paths`] before any stage
/// runs, so the route has an explicit, observable list to unlink on both the
/// success and the failure exit. A fill failure is fatal; signature and
/// annotation failures are warnings and keep the previous output path, exactly
/// as the Python export route does.
#[must_use]
pub fn plan_export<'a>(inputs: &ExportInputs<'a>) -> ExportPlan<'a> {
    let split = split_field_values(inputs.signature_fields, inputs.values);
    let signatures = resolve_signatures(
        inputs.signature_rows,
        &split.signatures,
        inputs.effective_user,
    );

    let mut steps = Vec::with_capacity(ExportStage::ALL.len());
    let mut cleanup_paths = Vec::with_capacity(ExportStage::ALL.len());
    let mut warnings = Vec::new();
    let mut current = inputs.filled_temp;

    steps.push(ExportStep {
        stage: ExportStage::Fill,
        output_path: current.to_owned(),
    });
    cleanup_paths.push(current.to_owned());
    if inputs.run == ExportRun::FailsAt(ExportStage::Fill) {
        return ExportPlan {
            steps,
            stamps: signatures.stamps,
            dropped_signatures: signatures.dropped,
            warnings,
            outcome: ExportOutcome::Failed {
                stage: ExportStage::Fill,
            },
            cleanup: CleanupPlan {
                paths: cleanup_paths,
                timing: CleanupTiming::BeforeError,
            },
        };
    }

    if !signatures.stamps.is_empty() {
        steps.push(ExportStep {
            stage: ExportStage::StampSignatures,
            output_path: inputs.stamped_temp.to_owned(),
        });
        cleanup_paths.push(inputs.stamped_temp.to_owned());
        if inputs.run == ExportRun::FailsAt(ExportStage::StampSignatures) {
            warnings.push(ExportStage::StampSignatures);
        } else {
            current = inputs.stamped_temp;
        }
    }

    if !inputs.annotations.is_empty() {
        steps.push(ExportStep {
            stage: ExportStage::StampAnnotations,
            output_path: inputs.annotated_temp.to_owned(),
        });
        cleanup_paths.push(inputs.annotated_temp.to_owned());
        if inputs.run == ExportRun::FailsAt(ExportStage::StampAnnotations) {
            warnings.push(ExportStage::StampAnnotations);
        } else {
            current = inputs.annotated_temp;
        }
    }

    ExportPlan {
        steps,
        stamps: signatures.stamps,
        dropped_signatures: signatures.dropped,
        warnings,
        outcome: ExportOutcome::Delivered {
            path: current.to_owned(),
            file_name: export_file_name(inputs.download_title),
        },
        cleanup: CleanupPlan {
            paths: cleanup_paths,
            timing: CleanupTiming::AfterResponse,
        },
    }
}
