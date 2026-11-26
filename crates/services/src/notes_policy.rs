//! Pure Notes UI and agent-generation decisions, ported from
//! `static/js/notes.js` and `routes/note/note_routes.py`.
//!
//! Nothing here opens a pane, reads `localStorage`, reads a clock, spawns a
//! task, opens a socket or touches a database. Callers observe the viewport,
//! the stream frames, the dispatch outcome and the current window state, pass
//! them into these functions, and apply the returned decisions. That keeps the
//! four security- and UX-critical properties testable without a DOM:
//!
//! 1. The Notes pane is a **sidebar** (a bottom sheet on narrow viewports),
//!    never a modal. [`PanelMode::Modal`] exists only so tests can detect a
//!    regression that reintroduces it.
//! 2. A generated note runs a `headless` background agent. Every SSE frame is
//!    discarded and the stream is drained to `EOF`; no chunk is ever rendered
//!    into the chat UI. The source note is read-only (`manage_notes` disabled).
//! 3. Reminder-state keys carry both the owner and the note id, length-prefixed
//!    so delimiters inside either component cannot forge another owner's key.
//! 4. Confetti fires only for a completed reminder; failures and skipped
//!    dispatches are silent.

#![deny(missing_docs)]

/// CSS-pixel breakpoint from `notes.js`: `window.innerWidth <= 768` selects the
/// bottom-sheet presentation instead of the docked sidebar.
pub const MOBILE_BREAKPOINT_PX: u32 = 768;

/// Prefix shared by the five `localStorage` reminder-state keys in `notes.js`.
///
/// The Rust keys append an owner-and-note scope to this prefix; the Python
/// frontend used a global key per kind, which leaked state between accounts
/// sharing a browser profile.
pub const REMINDER_KEY_PREFIX: &str = "odysseus-notes-reminder-";

/// Chat-stream mode used by the headless note agent (`fd.append('mode', ...)`).
pub const GENERATION_MODE: &str = "agent";

/// Tools disabled for a note-generation run.
///
/// `notes.js` passes `['manage_notes']` so the agent cannot edit the source
/// note it was asked to help with.
pub const GENERATION_DISABLED_TOOLS: &[&str] = &["manage_notes"];

/// Where the Notes pane is presented when it is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PanelMode {
    /// Desktop: docked to the right sidebar, as `_restoreNotesSidebarDock`
    /// does with `applyEdgeDock(pane, 'right')`.
    Sidebar,
    /// Narrow viewport: full-screen bottom sheet (still not a modal dialog).
    BottomSheet,
    /// Legacy modal presentation, which `notes.js` explicitly does not use.
    /// [`panel_mode`] must never return this variant.
    Modal,
}

impl PanelMode {
    /// Whether this mode is a modal dialog.
    ///
    /// The Notes pane must answer `false`; the variant is kept so a regression
    /// that swaps the sidebar for a modal is observable in a test.
    #[must_use]
    pub const fn is_modal(self) -> bool {
        matches!(self, Self::Modal)
    }
}

/// Viewport class used by the pure panel decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Viewport {
    /// A wide viewport; the pane docks beside the conversation.
    Desktop,
    /// A narrow viewport (`<= 768` px); the pane becomes a bottom sheet.
    Mobile,
}

/// Every viewport class, for exhaustive mutation checks.
pub const VIEWPORTS: [Viewport; 2] = [Viewport::Desktop, Viewport::Mobile];

/// Decides how the Notes pane is presented for a viewport class.
///
/// Mirrors `openPanel()` in `notes.js`: the pane is never constructed as a
/// `.modal`, and exiting fullscreen restores the sidebar dock.
#[must_use]
pub const fn panel_mode(viewport: Viewport) -> PanelMode {
    match viewport {
        Viewport::Desktop => PanelMode::Sidebar,
        Viewport::Mobile => PanelMode::BottomSheet,
    }
}

/// Decides the panel mode from a measured viewport width in CSS pixels.
///
/// The boundary is inclusive, matching Python's `window.innerWidth <= 768`.
#[must_use]
pub const fn panel_mode_for_width(width_px: u32) -> PanelMode {
    if width_px <= MOBILE_BREAKPOINT_PX {
        PanelMode::BottomSheet
    } else {
        PanelMode::Sidebar
    }
}

/// How an agent run is scheduled relative to the notes UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentExecution {
    /// The run continues in the background while the user stays in Notes.
    HeadlessBackground,
    /// The run takes over the chat UI and streams tokens to the user.
    ForegroundChat,
}

/// What happens to one decoded SSE frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameDisposition {
    /// Consume the frame without showing it anywhere.
    Discard,
    /// Append the frame to a visible chat transcript.
    Render,
    /// The stream reached `EOF`; mark the background run complete.
    Complete,
}

/// A frame handed to the headless SSE drainer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SseFrame<'a> {
    /// A streamed text chunk (`reader.read()` returned a non-empty value).
    Chunk(&'a str),
    /// The end of the stream (`reader.read()` returned `done: true`).
    Eof,
}

/// Whether the agent stream must be consumed to `EOF` or may stop early.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamDisposition {
    /// Read until `done`, so the server finishes and persists the agent run.
    DrainToEof,
    /// Stop once the first answer chunk has arrived.
    StopAfterFirstChunk,
}

/// Whether streamed text is shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Rendering {
    /// No chunk is rendered; the notes pane stays unchanged.
    None,
    /// Chunks are appended to the chat transcript.
    Live,
}

/// Whether the agent may modify the note it was generated from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceNotePolicy {
    /// The source is context only, never a write target.
    ReadOnly,
    /// The agent may update the source note.
    Editable,
}

/// The immutable description of a note-generation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GenerationPlan {
    /// Whether the run is foregrounded or headless.
    pub execution: AgentExecution,
    /// How far the SSE body is read.
    pub stream: StreamDisposition,
    /// Whether chunks are displayed.
    pub rendering: Rendering,
    /// Whether the agent may write back to the source note.
    pub source_note: SourceNotePolicy,
    /// Tools withheld from the run; always [`GENERATION_DISABLED_TOOLS`].
    pub disabled_tools: &'static [&'static str],
}

/// Builds the pure plan for an AI-generated note.
///
/// This is the decision half of `_agentSolveNote`: create a session, link it
/// to the note, then `fetch('/api/chat_stream', ...)` with mode `agent` and
/// drain the body without rendering a single chunk.
#[must_use]
pub const fn generation_plan() -> GenerationPlan {
    GenerationPlan {
        execution: AgentExecution::HeadlessBackground,
        stream: StreamDisposition::DrainToEof,
        rendering: Rendering::None,
        source_note: SourceNotePolicy::ReadOnly,
        disabled_tools: GENERATION_DISABLED_TOOLS,
    }
}

/// Decides what the headless reader does with a single frame.
///
/// A chunk is always discarded: rendering it would switch the user out of the
/// notes pane and break the headless contract. Only `EOF` produces a visible
/// state change (the background run is marked complete).
#[must_use]
pub const fn headless_frame_disposition(frame: SseFrame<'_>) -> FrameDisposition {
    match frame {
        SseFrame::Chunk(_) => FrameDisposition::Discard,
        SseFrame::Eof => FrameDisposition::Complete,
    }
}

/// What the caller does once the stream ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionAction {
    /// Mark the linked agent session complete and persist the run.
    MarkComplete,
    /// Leave the session in its running state.
    Ignore,
}

/// Decides whether to mark the background run complete.
///
/// An incomplete stream fails closed: without `EOF` the server may still be
/// writing the run, so no completion is recorded.
#[must_use]
pub const fn completion_action(reached_eof: bool) -> CompletionAction {
    if reached_eof {
        CompletionAction::MarkComplete
    } else {
        CompletionAction::Ignore
    }
}

/// Observable result of draining a stream headlessly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainReport<'a> {
    /// Number of chunk frames consumed, including the last one before `EOF`.
    pub chunks_seen: usize,
    /// Chunks for which [`FrameDisposition::Render`] was chosen.
    ///
    /// Always empty for a correct headless drain; the field exists so a
    /// regression that starts rendering chunks fails a test instead of being
    /// invisible to the caller.
    pub rendered: Vec<&'a str>,
    /// Whether an [`SseFrame::Eof`] frame was consumed.
    pub reached_eof: bool,
}

/// Drains an SSE frame sequence exactly as `notes.js` does: read every frame,
/// discard every chunk, and stop only at `EOF`.
///
/// The frames are supplied by the caller; this function performs no IO. It is
/// deliberately exhaustive over [`FrameDisposition`] so that changing a
/// disposition to [`FrameDisposition::Render`] is caught by the tests.
#[must_use]
pub fn drain_headless<'a>(frames: impl IntoIterator<Item = SseFrame<'a>>) -> DrainReport<'a> {
    let mut report = DrainReport::default();
    for frame in frames {
        if let SseFrame::Chunk(_) = frame {
            report.chunks_seen += 1;
        }
        match headless_frame_disposition(frame) {
            FrameDisposition::Discard => {}
            FrameDisposition::Render => {
                if let SseFrame::Chunk(text) = frame {
                    report.rendered.push(text);
                }
            }
            FrameDisposition::Complete => report.reached_eof = true,
        }
    }
    report
}

/// Outcome of a reminder dispatch, as returned by `dispatch_reminder`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReminderOutcome {
    /// The reminder completed and was delivered.
    Completed,
    /// Dispatch failed (for example, SMTP was unavailable).
    Failed,
    /// Dispatch was suppressed by the dedupe cache or an owner gate.
    Skipped,
}

/// Every dispatch outcome, for exhaustive mutation checks.
pub const REMINDER_OUTCOMES: [ReminderOutcome; 3] = [
    ReminderOutcome::Completed,
    ReminderOutcome::Failed,
    ReminderOutcome::Skipped,
];

/// Whether the UI celebrates an outcome with confetti.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Celebration {
    /// Fire the confetti burst.
    Fire,
    /// Do nothing.
    Suppress,
}

/// Decides whether a reminder outcome earns confetti.
///
/// Only [`ReminderOutcome::Completed`] celebrates. A failed send or a skipped
/// dispatch must not look like a finished task to the user.
#[must_use]
pub const fn confetti_decision(outcome: ReminderOutcome) -> Celebration {
    match outcome {
        ReminderOutcome::Completed => Celebration::Fire,
        ReminderOutcome::Failed | ReminderOutcome::Skipped => Celebration::Suppress,
    }
}

/// The kind of per-note reminder state being read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReminderStateKind {
    /// The reminder has already fired (`REMINDER_FIRED_KEY`).
    Fired,
    /// The entry glow has been shown (`REMINDER_GLOWED_KEY`).
    Glowed,
    /// A firing happened while the pane was closed.
    PendingHighlight,
    /// The card is currently glowing (`REMINDER_ACTIVE_HIGHLIGHT_KEY`).
    ActiveHighlight,
    /// Last time the fired badge was dismissed.
    DismissedAt,
}

/// Every reminder-state key kind, for exhaustive mutation checks.
pub const REMINDER_STATE_KINDS: [ReminderStateKind; 5] = [
    ReminderStateKind::Fired,
    ReminderStateKind::Glowed,
    ReminderStateKind::PendingHighlight,
    ReminderStateKind::ActiveHighlight,
    ReminderStateKind::DismissedAt,
];

impl ReminderStateKind {
    /// The Python key suffix for this state kind.
    #[must_use]
    pub const fn key_segment(self) -> &'static str {
        match self {
            Self::Fired => "fired",
            Self::Glowed => "glowed",
            Self::PendingHighlight => "pending-highlight",
            Self::ActiveHighlight => "active-highlight",
            Self::DismissedAt => "dismissed-at",
        }
    }
}

/// Builds an unambiguous reminder-state key for one owner and one note.
///
/// `owner: None` is the auth-disabled / single-user scope (Python's
/// `"default"` slug) and is encoded distinctly from `Some("default")` and
/// `Some("")`. Both the owner and the note id are length-prefixed, so
/// `("a:b", "c")` and `("a", "b:c")` cannot produce the same key.
#[must_use]
pub fn reminder_state_key(kind: ReminderStateKind, owner: Option<&str>, note_id: &str) -> String {
    let owner_scope = match owner {
        None => "local".to_owned(),
        Some(owner) => format!("{}:{}", owner.len(), owner),
    };
    format!(
        "{REMINDER_KEY_PREFIX}{}.owner[{owner_scope}].note[{}:{note_id}]",
        kind.key_segment(),
        note_id.len(),
    )
}

/// Window state of the Notes pane outside fullscreen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FullscreenState {
    /// The normal docked or sheet presentation.
    Windowed,
    /// The pane fills the safe rectangle reserved by the surrounding chrome.
    Fullscreen,
}

/// Side of the main sidebar, mirrored when chrome is on the right.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockSide {
    /// Sidebar on the left.
    Left,
    /// Sidebar on the right (the desktop Notes default).
    Right,
}

/// Where the pane is placed after a state change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WindowPlacement {
    /// Snap to the rectangle that excludes the sidebar, rail and hamburger.
    SafeRect,
    /// Restore the previous edge dock instead of returning to a neutral window.
    SidebarDock(DockSide),
}

/// Toggles the fullscreen state.
#[must_use]
pub const fn toggle_fullscreen(state: FullscreenState) -> FullscreenState {
    match state {
        FullscreenState::Windowed => FullscreenState::Fullscreen,
        FullscreenState::Fullscreen => FullscreenState::Windowed,
    }
}

/// Decides the pane's placement for a fullscreen state.
///
/// Entering fullscreen snaps to the safe rectangle; leaving it restores the
/// sidebar dock (on the right by default), never a modal layer.
#[must_use]
pub const fn fullscreen_placement(
    state: FullscreenState,
    sidebar_side: DockSide,
) -> WindowPlacement {
    match state {
        FullscreenState::Fullscreen => WindowPlacement::SafeRect,
        FullscreenState::Windowed => WindowPlacement::SidebarDock(sidebar_side),
    }
}
