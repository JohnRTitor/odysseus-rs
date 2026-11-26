//! Behavioural tests for the pure Notes decisions in
//! `odysseus_services::notes_policy`.
//!
//! Ports the decision halves of `static/js/notes.js` (panel presentation,
//! headless agent solve, reminder keys, confetti, fullscreen) and
//! `routes/note/note_routes.py` (dispatch outcomes). Every input here is a
//! constant: no clock is read, no pane is mounted, no stream is opened and no
//! storage is touched. The assertions are written so a stub, an early `EOF`, a
//! rendered chunk, a global reminder key or a modal panel fails them.

use std::collections::HashSet;

use odysseus_services::notes_policy::{
    AgentExecution, Celebration, CompletionAction, DockSide, DrainReport, FrameDisposition,
    FullscreenState, GENERATION_DISABLED_TOOLS, GENERATION_MODE, GenerationPlan,
    MOBILE_BREAKPOINT_PX, PanelMode, REMINDER_KEY_PREFIX, REMINDER_OUTCOMES, REMINDER_STATE_KINDS,
    ReminderOutcome, ReminderStateKind, Rendering, SourceNotePolicy, SseFrame, StreamDisposition,
    VIEWPORTS, Viewport, WindowPlacement, completion_action, confetti_decision, drain_headless,
    fullscreen_placement, generation_plan, headless_frame_disposition, panel_mode,
    panel_mode_for_width, reminder_state_key, toggle_fullscreen,
};

// ─── T1302 — sidebar, never a modal ─────────────────────────────────────────

#[test]
fn desktop_notes_pane_is_a_sidebar_not_a_modal() {
    let mode = panel_mode(Viewport::Desktop);
    assert_eq!(mode, PanelMode::Sidebar);
    assert!(!mode.is_modal(), "Notes must not fall back to a modal");
    assert!(
        PanelMode::Modal.is_modal(),
        "the forbidden variant is observable"
    );
}

#[test]
fn narrow_viewport_is_a_bottom_sheet_still_not_a_modal() {
    let mode = panel_mode(Viewport::Mobile);
    assert_eq!(mode, PanelMode::BottomSheet);
    assert!(!mode.is_modal(), "the bottom sheet is a pane, not a dialog");
}

#[test]
fn every_viewport_presents_a_non_modal_surface() {
    for viewport in VIEWPORTS {
        let mode = panel_mode(viewport);
        assert!(!mode.is_modal(), "viewport {viewport:?} produced {mode:?}");
        assert!(
            matches!(mode, PanelMode::Sidebar | PanelMode::BottomSheet),
            "viewport {viewport:?} produced the forbidden {mode:?}",
        );
    }
}

#[test]
fn width_boundary_is_inclusive_and_never_produces_a_modal() {
    assert_eq!(MOBILE_BREAKPOINT_PX, 768);
    for (width, expected) in [
        (0, PanelMode::BottomSheet),
        (320, PanelMode::BottomSheet),
        (768, PanelMode::BottomSheet),
        (769, PanelMode::Sidebar),
        (1920, PanelMode::Sidebar),
    ] {
        let mode = panel_mode_for_width(width);
        assert_eq!(mode, expected, "width {width}");
        assert!(!mode.is_modal(), "width {width} produced {mode:?}");
    }
}

// ─── T1303 — headless background generation ────────────────────────────────

#[test]
fn generation_plan_is_headless_read_only_and_drains_to_eof() {
    let plan: GenerationPlan = generation_plan();
    assert_eq!(plan.execution, AgentExecution::HeadlessBackground);
    assert_eq!(plan.stream, StreamDisposition::DrainToEof);
    assert_eq!(plan.rendering, Rendering::None);
    assert_eq!(plan.source_note, SourceNotePolicy::ReadOnly);
    assert_eq!(plan.disabled_tools, GENERATION_DISABLED_TOOLS);
    assert_eq!(plan.disabled_tools, &["manage_notes"]);
    assert_eq!(GENERATION_MODE, "agent");
}

#[test]
fn every_streamed_chunk_is_discarded() {
    for text in ["hello", "{", "\"token\":", "partial answer", "", "\n"] {
        assert_eq!(
            headless_frame_disposition(SseFrame::Chunk(text)),
            FrameDisposition::Discard,
            "chunk {text:?} must not be rendered",
        );
    }
    assert_eq!(
        headless_frame_disposition(SseFrame::Eof),
        FrameDisposition::Complete,
    );
}

#[test]
fn completion_is_recorded_only_after_eof() {
    assert_eq!(completion_action(true), CompletionAction::MarkComplete);
    assert_eq!(completion_action(false), CompletionAction::Ignore);
    assert_eq!(
        completion_action(drain_headless([SseFrame::Chunk("a"), SseFrame::Eof,]).reached_eof),
        CompletionAction::MarkComplete,
    );
}

#[test]
fn drain_reads_every_chunk_to_eof_without_rendering_any_of_it() {
    let report: DrainReport<'_> = drain_headless([
        SseFrame::Chunk("first"),
        SseFrame::Chunk("second"),
        SseFrame::Chunk("third"),
        SseFrame::Chunk("fourth"),
        SseFrame::Eof,
    ]);

    assert_eq!(
        report.chunks_seen, 4,
        "the reader must reach past the first chunk"
    );
    assert!(
        report.rendered.is_empty(),
        "a headless run rendered {report:?}"
    );
    assert!(report.reached_eof, "the stream was not drained to EOF");
    assert_eq!(
        completion_action(report.reached_eof),
        CompletionAction::MarkComplete
    );
}

#[test]
fn a_stream_that_stops_before_eof_reports_incomplete() {
    let report = drain_headless([SseFrame::Chunk("one"), SseFrame::Chunk("two")]);
    assert_eq!(report.chunks_seen, 2);
    assert!(
        report.rendered.is_empty(),
        "partial streams must not render either"
    );
    assert!(!report.reached_eof);
    assert_eq!(
        completion_action(report.reached_eof),
        CompletionAction::Ignore
    );
}

#[test]
fn an_empty_stream_does_not_claim_a_completed_run() {
    let report = drain_headless(std::iter::empty::<SseFrame<'_>>());
    assert_eq!(report, DrainReport::default());
    assert!(!report.reached_eof);
}

#[test]
fn an_eof_after_rendered_chunks_still_counts_the_tail() {
    // The sentinel is only meaningful once the reader has consumed the last
    // chunk; the report must not stop at the first data frame.
    let report = drain_headless([
        SseFrame::Chunk("a"),
        SseFrame::Chunk("b"),
        SseFrame::Chunk("tail"),
        SseFrame::Eof,
    ]);
    assert_eq!(report.chunks_seen, 3);
    assert!(
        report.rendered.is_empty(),
        "the tail chunk was rendered: {report:?}"
    );
    assert!(report.reached_eof);
}

// ─── T1304 — confetti and owner-scoped reminder keys ───────────────────────

#[test]
fn confetti_fires_only_for_a_completed_reminder() {
    for outcome in REMINDER_OUTCOMES {
        let expected = if outcome == ReminderOutcome::Completed {
            Celebration::Fire
        } else {
            Celebration::Suppress
        };
        assert_eq!(confetti_decision(outcome), expected, "outcome {outcome:?}");
    }
}

#[test]
fn failed_and_skipped_dispatches_are_silent() {
    assert_eq!(
        confetti_decision(ReminderOutcome::Failed),
        Celebration::Suppress
    );
    assert_eq!(
        confetti_decision(ReminderOutcome::Skipped),
        Celebration::Suppress
    );
    assert_eq!(
        confetti_decision(ReminderOutcome::Completed),
        Celebration::Fire,
    );
}

#[test]
fn reminder_keys_are_stable_for_the_same_owner_and_note() {
    let first = reminder_state_key(ReminderStateKind::Fired, Some("alice"), "note-1");
    let second = reminder_state_key(ReminderStateKind::Fired, Some("alice"), "note-1");
    assert_eq!(first, second);
    assert!(first.starts_with(REMINDER_KEY_PREFIX));
}

#[test]
fn reminder_keys_are_namespaced_per_owner_and_per_note() {
    let alice = reminder_state_key(ReminderStateKind::Glowed, Some("alice"), "note-1");
    let bob = reminder_state_key(ReminderStateKind::Glowed, Some("bob"), "note-1");
    let other_note = reminder_state_key(ReminderStateKind::Glowed, Some("alice"), "note-2");
    assert_ne!(alice, bob, "two owners must not share a reminder key");
    assert_ne!(alice, other_note);
    assert_ne!(bob, other_note);
}

#[test]
fn delimiters_in_owner_or_note_cannot_forge_another_owners_key() {
    let ambiguous = reminder_state_key(ReminderStateKind::Fired, Some("a:b"), "c");
    let split = reminder_state_key(ReminderStateKind::Fired, Some("a"), "b:c");
    assert_ne!(ambiguous, split, "an embedded delimiter must not collide");

    assert_ne!(
        reminder_state_key(ReminderStateKind::Fired, Some("alice"), "note-1"),
        reminder_state_key(ReminderStateKind::Fired, Some("alice:note-1"), ""),
    );
    assert_ne!(
        reminder_state_key(ReminderStateKind::Fired, Some("a\n"), "b"),
        reminder_state_key(ReminderStateKind::Fired, Some("a"), "\nb"),
    );
}

#[test]
fn anonymous_scope_is_distinct_from_named_scopes() {
    let anonymous = reminder_state_key(ReminderStateKind::DismissedAt, None, "n1");
    assert_ne!(
        anonymous,
        reminder_state_key(ReminderStateKind::DismissedAt, Some("local"), "n1"),
    );
    assert_ne!(
        anonymous,
        reminder_state_key(ReminderStateKind::DismissedAt, Some(""), "n1"),
    );
    assert_ne!(
        reminder_state_key(ReminderStateKind::DismissedAt, Some(""), "n1"),
        reminder_state_key(ReminderStateKind::DismissedAt, Some("default"), "n1"),
    );
}

#[test]
fn exact_reminder_state_keys_pin_every_kind() {
    let expected = [
        (ReminderStateKind::Fired, "fired"),
        (ReminderStateKind::Glowed, "glowed"),
        (ReminderStateKind::PendingHighlight, "pending-highlight"),
        (ReminderStateKind::ActiveHighlight, "active-highlight"),
        (ReminderStateKind::DismissedAt, "dismissed-at"),
    ];
    for (kind, suffix) in expected {
        assert_eq!(
            reminder_state_key(kind, Some("alice"), "n1"),
            format!("odysseus-notes-reminder-{suffix}.owner[5:alice].note[2:n1]"),
        );
    }
}

#[test]
fn all_five_state_kinds_are_distinct_for_one_scope() {
    let keys: Vec<String> = REMINDER_STATE_KINDS
        .iter()
        .map(|kind| reminder_state_key(*kind, Some("alice"), "n1"))
        .collect();
    let unique: HashSet<&str> = keys.iter().map(String::as_str).collect();
    assert_eq!(unique.len(), REMINDER_STATE_KINDS.len());
}

// ─── T1304 — fullscreen toggle ─────────────────────────────────────────────

#[test]
fn fullscreen_toggles_in_both_directions() {
    assert_eq!(
        toggle_fullscreen(FullscreenState::Windowed),
        FullscreenState::Fullscreen,
    );
    assert_eq!(
        toggle_fullscreen(FullscreenState::Fullscreen),
        FullscreenState::Windowed,
    );
}

#[test]
fn entering_fullscreen_snaps_to_the_safe_rectangle() {
    for side in [DockSide::Left, DockSide::Right] {
        assert_eq!(
            fullscreen_placement(FullscreenState::Fullscreen, side),
            WindowPlacement::SafeRect,
        );
    }
}

#[test]
fn exiting_fullscreen_restores_the_sidebar_dock() {
    assert_eq!(
        fullscreen_placement(FullscreenState::Windowed, DockSide::Right),
        WindowPlacement::SidebarDock(DockSide::Right),
    );
    assert_eq!(
        fullscreen_placement(FullscreenState::Windowed, DockSide::Left),
        WindowPlacement::SidebarDock(DockSide::Left),
    );
}

#[test]
fn a_fullscreen_round_trip_returns_to_the_sidebar_not_a_modal() {
    let starting = FullscreenState::Windowed;
    let entered = toggle_fullscreen(starting);
    let exited = toggle_fullscreen(entered);
    assert_eq!(exited, starting);
    assert_eq!(
        fullscreen_placement(exited, DockSide::Right),
        WindowPlacement::SidebarDock(DockSide::Right),
    );
    assert_eq!(
        fullscreen_placement(entered, DockSide::Right),
        WindowPlacement::SafeRect,
    );
}
