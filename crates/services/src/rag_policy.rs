//! Pure decisions for personal-document RAG, memory import and teacher escalation.
//!
//! Ported from `routes/memory/memory_routes.py`, `routes/personal_routes.py`,
//! `src/personal_docs.py` and `src/teacher_escalation.py`. Everything here is a
//! **decision** over values supplied by the caller: no database, no clock, no
//! network, no filesystem walk, no locks and no model call.
//!
//! Four security properties are structural rather than conventional:
//!
//! * a `.json` memory import is routed straight to the entry parser; there is
//!   no path from that extension to the LLM extraction step;
//! * a directory is accepted only when both the root and the candidate have
//!   been resolved by the injected `realpath` resolver and the resolved
//!   candidate lies on a component boundary under the resolved root, so a
//!   symlink that escapes the root is refused;
//! * every RAG route except upload requires admin authority; upload requires
//!   only the `can_use_documents` privilege;
//! * an escalation that is already inside the teacher's recursive run is
//!   refused, and an accepted escalation has exactly one visible channel —
//!   the inline SSE stream. There is no background-learning surface.

#![deny(missing_docs)]

use std::path::{Path, PathBuf};

// ── T0810: memory import format detection ───────────────────────────────────

/// Extensions accepted by the memory-import endpoint (Python's `allowed` set).
pub const MEMORY_IMPORT_EXTENSIONS: &[&str] = &[
    ".txt", ".md", ".pdf", ".csv", ".log", ".json", ".py", ".js", ".html",
];
/// Category assigned to entries the fast path reads directly.
pub const DEFAULT_CATEGORY: &str = "fact";

/// The pipeline a memory-import upload takes after format detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportRoute {
    /// A `.json` memories export: read its entries directly, never call a model.
    DirectJson,
    /// An unstructured document: extract its text and send it to the model.
    LlmExtraction,
}

/// The work the caller is authorised to perform for an [`ImportRoute`].
///
/// Keeping the work in the decision makes "the fast path never calls an LLM"
/// assertable: the two variants are disjoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportWork {
    /// Parse the already-structured entries; no model call is permitted.
    ParseEntries,
    /// Run the memory-extraction prompt against the document's text.
    CallModel,
}

/// Lower-cased comparison of a filename's extension against the allow-list.
///
/// A name with no extension, or a leading-dot name such as `.json`, has no
/// extension — matching `os.path.splitext` in the Python route.
#[must_use]
pub fn extension_of(filename: &str) -> Option<&str> {
    let name = filename.rsplit(['/', '\\']).next()?;
    let (stem, extension) = name.rsplit_once('.')?;
    if stem.is_empty() || extension.is_empty() {
        return None;
    }
    // Keep the leading dot, as `os.path.splitext` does.
    Some(&name[stem.len()..])
}

/// Detects the import pipeline from the upload's filename AND parsed JSON.
///
/// Returns `None` for an extension the endpoint does not accept at all. A
/// `.json` upload takes the fast path ONLY when Python's condition holds: the
/// parsed document is a non-empty JSON list that yields at least one usable
/// entry (a dict with a non-empty `text`, or a non-blank string). A critic
/// found that the port used to send EVERY `.json` straight to the fast path,
/// so `{"text": "My name is Alice"}` (a valid object, not a memories-export
/// list) returned no suggestions instead of falling through to extraction as
/// Python does at `memory_routes.py:415-491`.
#[must_use]
pub fn import_route(filename: &str, parsed: Option<&serde_json::Value>) -> Option<ImportRoute> {
    let extension = extension_of(filename)?;
    if !MEMORY_IMPORT_EXTENSIONS
        .iter()
        .any(|allowed| extension.eq_ignore_ascii_case(allowed))
    {
        return None;
    }
    if extension.eq_ignore_ascii_case(".json") && json_yields_entries(parsed) {
        Some(ImportRoute::DirectJson)
    } else {
        Some(ImportRoute::LlmExtraction)
    }
}

/// Python's fast-path condition: a non-empty list with at least one usable
/// entry. A missing, malformed or non-list document falls through to the LLM.
#[must_use]
pub fn json_yields_entries(parsed: Option<&serde_json::Value>) -> bool {
    let Some(serde_json::Value::Array(items)) = parsed else {
        return false;
    };
    items.iter().any(|item| match item {
        serde_json::Value::Object(map) => map
            .get("text")
            .is_some_and(|text| !text.as_str().is_none_or(str::is_empty)),
        serde_json::Value::String(text) => !text.trim().is_empty(),
        _ => false,
    })
}

/// The work associated with a detected import route.
#[must_use]
pub const fn work_for(route: ImportRoute) -> ImportWork {
    match route {
        ImportRoute::DirectJson => ImportWork::ParseEntries,
        ImportRoute::LlmExtraction => ImportWork::CallModel,
    }
}

/// Removes one leading list marker (`1.`, `12)`, `3:`, `-`, `*`, `•`) and
/// surrounding whitespace, porting `_strip_list_prefix`.
///
/// Both the fast path and the extraction fallback peel numbering a model added
/// so the saved memory text does not begin with `"1. "`. A marker with no
/// following whitespace is not a marker; the input is still trimmed.
#[must_use]
pub fn strip_list_prefix(text: &str) -> &str {
    let trimmed = text.trim_start();
    let bytes = trimmed.as_bytes();
    let mut cursor = 0usize;
    let mut digits = 0usize;
    while cursor < bytes.len() && bytes[cursor].is_ascii_digit() && digits < 4 {
        digits += 1;
        cursor += 1;
    }

    let after_marker =
        if (1..=3).contains(&digits) && matches!(bytes.get(cursor), Some(b'.' | b')' | b':')) {
            Some(cursor + 1)
        } else if let Some(first) = trimmed.chars().next()
            && matches!(first, '-' | '*' | '•')
        {
            Some(first.len_utf8())
        } else {
            None
        };

    match after_marker {
        Some(start) if trimmed[start..].starts_with(char::is_whitespace) => trimmed[start..].trim(),
        _ => trimmed.trim(),
    }
}

// ── T0814: directory confinement and index-job serialisation ────────────────

/// Why a directory candidate was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathRefusal {
    /// The caller supplied no directory at all.
    Empty,
    /// The resolved path is not the root and does not lie beneath it.
    OutsideRoot,
}

/// The result of confining a directory candidate to the allowed root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfinedPath {
    /// The absolute, resolved path the caller may index or remove.
    Accepted(PathBuf),
    /// The candidate was refused before any indexing could happen.
    Refused(PathRefusal),
}

/// True when `path` is `root` itself or lies beneath it on a component
/// boundary — the pure equivalent of `os.path.commonpath([path, root]) == root`.
///
/// Both paths must be absolute and already resolved. A sibling with a shared
/// textual prefix (`/docs2` against `/docs`) is *not* inside, and a relative or
/// non-comparable path fails closed.
fn within_root(path: &Path, root: &Path) -> bool {
    if !path.is_absolute() || !root.is_absolute() {
        return false;
    }
    let mut candidate = path.components();
    let mut allowed = root.components();
    loop {
        match (candidate.next(), allowed.next()) {
            (Some(left), Some(right)) if left == right => {}
            // An ancestor of the root is not inside it; a descendant is.
            (_, Some(_)) => return false,
            (_, None) => return true,
        }
    }
}

/// Resolves `candidate` with the injected `realpath` resolver and confines it
/// to the resolved `root`.
///
/// `realpath` (not `abspath`) is essential: a symlink inside the root that
/// points outside it is resolved before the boundary check, so it is refused.
/// Relative candidates are interpreted against the resolved root, as in the
/// Python route.
#[must_use]
pub fn confine_directory<F>(root: &Path, candidate: &str, realpath: F) -> ConfinedPath
where
    F: Fn(&Path) -> PathBuf,
{
    if candidate.trim().is_empty() {
        return ConfinedPath::Refused(PathRefusal::Empty);
    }
    let base = realpath(root);
    let supplied = Path::new(candidate);
    let joined = if supplied.is_absolute() {
        supplied.to_path_buf()
    } else {
        base.join(supplied)
    };
    let resolved = realpath(&joined);
    if within_root(&resolved, &base) {
        ConfinedPath::Accepted(resolved)
    } else {
        ConfinedPath::Refused(PathRefusal::OutsideRoot)
    }
}

/// True when a stored chunk path belongs to `directory` or a descendant.
///
/// This is the boundary rule used when un-excluding files on add and when
/// deleting chunks on remove: removing `/docs` must not touch `/docs2`.
#[must_use]
pub fn under_directory(path: &Path, directory: &Path) -> bool {
    within_root(path, directory)
}

/// Personal-documents jobs that touch the shared index and file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RagJob {
    /// A read-only listing; it does not take the job lock.
    List,
    /// Re-extracts every tracked directory.
    Reload,
    /// Indexes a directory and appends it to the tracking list.
    AddDirectory,
    /// Removes a directory from the tracking list and the vector store.
    RemoveDirectory,
    /// Deletes one file's chunks, disk copy and listing entry.
    DeleteFile,
    /// Uploads and indexes files into the owner's upload directory.
    Upload,
}

impl RagJob {
    /// Whether the job must hold the router's index lock for its whole
    /// mutation. The Python lock is created per router, not per module, so
    /// each app binds it to its own event loop.
    #[must_use]
    pub const fn needs_index_lock(self) -> bool {
        !matches!(self, Self::List)
    }
}

// ── T0816: RAG route authorization ──────────────────────────────────────────

/// The caller's `can_use_documents` privilege, as an enum rather than a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentAccess {
    /// The privilege is present.
    Allowed,
    /// The privilege was explicitly withheld.
    Denied,
}

/// Who is calling a RAG route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal {
    /// An administrator: every privilege is granted wholesale.
    Admin,
    /// An authenticated non-admin with the documented privilege state.
    Member {
        /// The `can_use_documents` privilege.
        can_use_documents: DocumentAccess,
    },
    /// Single-user or auth-disabled mode, where both gates step aside.
    Local,
    /// No authenticated caller at all.
    Unauthenticated,
}

/// The routes mounted under the personal/RAG API prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RagRoute {
    /// List indexed files and directories.
    List,
    /// Rebuild the in-memory index.
    Reload,
    /// Add a directory.
    AddDirectory,
    /// Remove a directory.
    RemoveDirectory,
    /// Delete a single file.
    DeleteFile,
    /// Upload files directly into RAG — the one non-admin route.
    Upload,
}

/// The authority a refusal asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequiredAuthority {
    /// Python's `require_admin` dependency.
    Admin,
    /// Python's `require_privilege(request, "can_use_documents")`.
    DocumentPrivilege,
    /// A recognised caller is required before any privilege is considered.
    Authentication,
}

/// The authorization verdict for one route and caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
    /// The route may run.
    Allowed,
    /// The route is refused for the recorded reason.
    Denied(RequiredAuthority),
}

/// Applies the RAG route gate.
///
/// Every route carries `Depends(require_admin)` except upload, which calls
/// `require_privilege(request, "can_use_documents")` instead. An admin has all
/// privileges, and an auth-disabled local caller bypasses both gates; an
/// unauthenticated caller fails closed on every route.
#[must_use]
pub fn authorize(route: RagRoute, principal: Principal) -> AuthOutcome {
    match principal {
        Principal::Admin | Principal::Local => AuthOutcome::Allowed,
        Principal::Unauthenticated => AuthOutcome::Denied(RequiredAuthority::Authentication),
        Principal::Member { can_use_documents } => match route {
            RagRoute::Upload => match can_use_documents {
                DocumentAccess::Allowed => AuthOutcome::Allowed,
                DocumentAccess::Denied => AuthOutcome::Denied(RequiredAuthority::DocumentPrivilege),
            },
            RagRoute::List
            | RagRoute::Reload
            | RagRoute::AddDirectory
            | RagRoute::RemoveDirectory
            | RagRoute::DeleteFile => AuthOutcome::Denied(RequiredAuthority::Admin),
        },
    }
}

// ── T0817: teacher escalation, inline SSE and recursion guard ───────────────

/// Where the end-of-turn hook is running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDepth {
    /// The student's original turn: escalation may fire once here.
    Student,
    /// Inside the teacher's recursive `stream_agent_loop` call.
    TeacherRun,
}

/// Why the escalation hook did not fire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// Chat mode, not agent mode.
    NotAgentMode,
    /// `teacher_enabled` is off.
    Disabled,
    /// No `teacher_model` endpoint is configured.
    NoTeacherModel,
    /// Tier-1 (or enabled Tier-2) evaluation found no failure.
    NoFailure,
    /// The guard: this is already the teacher's own run.
    RecursiveTeacherRun,
}

/// The end-of-turn escalation decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EscalationDecision {
    /// Do not start an escalation.
    Skip(SkipReason),
    /// Take over this stream and run the teacher inline.
    Inline {
        /// The configured teacher model, trimmed.
        teacher_model: String,
        /// The failure reason from the turn evaluation.
        failure_reason: String,
    },
}

/// The only channel through which an escalation can be seen by the user.
///
/// There is deliberately no background-learning variant: the legacy
/// `escalate_and_learn` hook is retired because generated skills require an
/// interactive exact approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscalationChannel {
    /// The teacher's takeover, tool calls and reply stream into the open SSE
    /// response.
    InlineSse,
}

/// The first inline SSE event announcing a teacher takeover.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineSseEvent<'a> {
    /// The banner the frontend renders when the teacher takes over.
    TeacherTakeover {
        /// The configured teacher model.
        model: &'a str,
        /// Why the student's turn was judged a failure.
        failure_reason: &'a str,
    },
}

/// `_is_teacher_run`, passed to the nested agent-loop invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeacherRunFlag {
    /// The nested call is marked as the teacher's own run.
    Set,
    /// No nested call is made.
    Unset,
}

/// All gate inputs are supplied by the caller; nothing is read from config,
/// the network or the clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EscalationInput<'a> {
    /// Python's `mode`; escalation only applies to `"agent"`.
    pub mode: &'a str,
    /// The `teacher_enabled` toggle.
    pub enabled: bool,
    /// The raw `teacher_model` setting.
    pub teacher_model: &'a str,
    /// Whether this turn is the student's or the teacher's recursive run.
    pub depth: TurnDepth,
    /// The combined Tier-1/Tier-2 verdict: `Some(reason)` means failure.
    pub failure: Option<&'a str>,
}

/// Decides whether the end-of-turn hook escalates to the teacher.
///
/// The recursion guard is checked first, so a second nested escalation is
/// refused even when every other gate is open.
#[must_use]
pub fn decide_escalation(input: &EscalationInput<'_>) -> EscalationDecision {
    if input.depth == TurnDepth::TeacherRun {
        return EscalationDecision::Skip(SkipReason::RecursiveTeacherRun);
    }
    if input.mode != "agent" {
        return EscalationDecision::Skip(SkipReason::NotAgentMode);
    }
    if !input.enabled {
        return EscalationDecision::Skip(SkipReason::Disabled);
    }
    let model = input.teacher_model.trim();
    if model.is_empty() {
        return EscalationDecision::Skip(SkipReason::NoTeacherModel);
    }
    let Some(reason) = input.failure else {
        return EscalationDecision::Skip(SkipReason::NoFailure);
    };
    EscalationDecision::Inline {
        teacher_model: model.to_owned(),
        failure_reason: reason.to_owned(),
    }
}

/// The visible channel for a decision, if any.
#[must_use]
pub const fn visible_channel(decision: &EscalationDecision) -> Option<EscalationChannel> {
    match decision {
        EscalationDecision::Skip(_) => None,
        EscalationDecision::Inline { .. } => Some(EscalationChannel::InlineSse),
    }
}

/// The announcement event that makes an accepted escalation visible.
#[must_use]
pub fn opening_event(decision: &EscalationDecision) -> Option<InlineSseEvent<'_>> {
    match decision {
        EscalationDecision::Skip(_) => None,
        EscalationDecision::Inline {
            teacher_model,
            failure_reason,
        } => Some(InlineSseEvent::TeacherTakeover {
            model: teacher_model,
            failure_reason,
        }),
    }
}

/// The `_is_teacher_run` flag for the invocation the decision starts.
///
/// A student turn that escalates calls the nested loop with the flag set; a
/// teacher run that was refused starts no nested call at all.
#[must_use]
pub const fn nested_run_flag(depth: TurnDepth) -> TeacherRunFlag {
    match depth {
        TurnDepth::Student => TeacherRunFlag::Set,
        TurnDepth::TeacherRun => TeacherRunFlag::Unset,
    }
}
