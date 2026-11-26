//! Per-session stream state and the send generation counter.
//!
//! Ported from the six maps in `static/js/chat.js:621-629` and the reservation
//! at `:1457`. A Leptos app can have several sends in flight for different
//! sessions, and a user can send again while the previous stream is still open.
//! Without a generation, the superseded send's cleanup can delete the NEW
//! send's identity and its queued Stop, and its stale run id can point a Stop at
//! the wrong detached run.
//!
//! The invariant is that the generation is reserved **synchronously, before
//! the first await**. From that instant only the latest generation may clean
//! session state, register a run, or POST. A queued Stop from the superseded
//! send is deliberately kept, tagged with ITS generation: that send's still-alive
//! POST is the only channel that can name its run, so the Stop fires from its
//! own header arrival even if this replacement never gets there.

use std::collections::HashMap;

/// Opaque identity of a detached run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunId(pub String);

/// State of one send, installed synchronously at send commit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendState {
    /// The generation this send owns.
    pub generation: u64,
    /// Whether a Stop was requested while awaiting headers.
    pub stop_requested: bool,
}

/// The stream registry for all sessions.
#[derive(Debug, Default, Clone)]
pub struct StreamState {
    /// Latest generation per session.
    generations: HashMap<String, u64>,
    /// Current send per session.
    sends: HashMap<String, SendState>,
    /// Run id of the current send, cleared when a new generation is reserved.
    run_ids: HashMap<String, RunId>,
    /// Queued Stops, keyed by `session:generation` so concurrent sends cannot
    /// displace each other's cancellation intent.
    pending_stops: HashMap<(String, u64), bool>,
}

impl StreamState {
    /// Reserves the next generation for `session` and installs its send state.
    ///
    /// Call this BEFORE the first await. It clears the previous run's identity
    /// but deliberately leaves its queued Stop in place.
    pub fn begin_send(&mut self, session: &str) -> u64 {
        let generation = self.generations.get(session).copied().unwrap_or(0) + 1;
        self.generations.insert(session.to_owned(), generation);
        self.sends.insert(
            session.to_owned(),
            SendState {
                generation,
                stop_requested: false,
            },
        );
        self.run_ids.remove(session);
        generation
    }

    /// Whether `generation` still owns `session`.
    #[must_use]
    pub fn is_current(&self, session: &str, generation: u64) -> bool {
        self.generations.get(session) == Some(&generation)
    }

    /// Registers a detached run's id, but only for the current generation.
    ///
    /// A superseded send that finally gets its headers must not repopulate the
    /// new send's run identity — that is the stale-generation bug this prevents.
    pub fn remember_run(&mut self, session: &str, generation: u64, run: RunId) -> bool {
        if !self.is_current(session, generation) {
            return false;
        }
        self.run_ids.insert(session.to_owned(), run);
        true
    }

    /// Queues Stop for a specific send, not for a session generally.
    pub fn queue_stop(&mut self, session: &str, generation: u64) {
        self.pending_stops
            .insert((session.to_owned(), generation), true);
        if let Some(state) = self.sends.get_mut(session)
            && state.generation == generation
        {
            state.stop_requested = true;
        }
    }

    /// Consumes a queued Stop for a send that has received its headers.
    ///
    /// Returns true when the detached run should be cancelled.
    pub fn take_stop(&mut self, session: &str, generation: u64) -> bool {
        self.pending_stops
            .remove(&(session.to_owned(), generation))
            .unwrap_or(false)
    }

    /// The run id of the current send, if it has arrived.
    #[must_use]
    pub fn current_run(&self, session: &str) -> Option<&RunId> {
        self.run_ids.get(session)
    }

    /// Cleans up a send's session state. A superseded generation is ignored —
    /// only the current send may delete identity and send state.
    pub fn finish(&mut self, session: &str, generation: u64) -> bool {
        if !self.is_current(session, generation) {
            return false;
        }
        self.sends.remove(session);
        self.run_ids.remove(session);
        true
    }

    /// Number of generations reserved for a session (0 when never seen).
    #[must_use]
    pub fn generation(&self, session: &str) -> u64 {
        self.generations.get(session).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_send_supersedes_the_first() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        assert_eq!(first, 1);
        let second = state.begin_send("s1");
        assert_eq!(second, 2);
        assert!(!state.is_current("s1", first));
        assert!(state.is_current("s1", second));
    }

    #[test]
    fn a_superseded_send_cannot_register_its_run() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        let second = state.begin_send("s1");
        assert!(!state.remember_run("s1", first, RunId("old".into())));
        assert!(state.remember_run("s1", second, RunId("new".into())));
        assert_eq!(state.current_run("s1"), Some(&RunId("new".into())));
    }

    #[test]
    fn beginning_a_send_clears_the_old_run_identity() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        assert!(state.remember_run("s1", first, RunId("old".into())));
        let _ = state.begin_send("s1");
        assert_eq!(state.current_run("s1"), None);
    }

    #[test]
    fn a_stale_send_cannot_clean_up_the_new_sends_state() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        let second = state.begin_send("s1");
        assert!(state.remember_run("s1", second, RunId("new".into())));
        assert!(!state.finish("s1", first));
        assert_eq!(state.current_run("s1"), Some(&RunId("new".into())));
        assert!(state.finish("s1", second));
    }

    #[test]
    fn a_stale_queued_stop_survives_the_superseding_send() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        state.queue_stop("s1", first);
        let second = state.begin_send("s1");

        // The old Stop fires against the OLD run when its headers arrive; it
        // must not be mistaken for a Stop on the new send.
        assert!(state.take_stop("s1", first));
        assert!(!state.take_stop("s1", second));
        assert!(!state.sends.get("s1").expect("current send").stop_requested);
    }

    #[test]
    fn stops_for_different_sends_do_not_displace_each_other() {
        let mut state = StreamState::default();
        let first = state.begin_send("s1");
        state.queue_stop("s1", first);
        let second = state.begin_send("s1");
        state.queue_stop("s1", second);

        assert!(state.take_stop("s1", first));
        assert!(state.take_stop("s1", second));
    }

    #[test]
    fn sessions_are_independent() {
        let mut state = StreamState::default();
        let a = state.begin_send("alice");
        let b = state.begin_send("bob");
        assert_eq!((a, b), (1, 1));
        assert!(state.is_current("alice", a));
        assert!(state.is_current("bob", b));
    }
}

/// Whether a chat mode may detach its run from the client connection.
///
/// Compare mode sends the same message to several models and needs a single
/// ordered response stream so the user can watch them side by side. Detaching
/// would let each branch finish on its own schedule and replay independently,
/// which breaks the comparison — so it is deliberately forbidden here rather
/// than merely unused by the current UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRunMode {
    /// A single-model answer; may detach for background continuation.
    Single,
    /// Side-by-side model comparison; must stay attached.
    Compare,
}

/// The detachment decision for one send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetachDecision {
    /// The run may be detached and subscribed to later by run id.
    Allowed,
    /// The run must stay on the originating connection.
    AttachedOnly,
}

/// Decides detachment from the send mode.
///
/// This is deliberately a total function over a two-variant enum: there is no
/// "unknown" mode that could default to allowed, so compare mode can never
/// accidentally become detachable through a future caller.
#[must_use]
pub const fn detach_decision(mode: ChatRunMode) -> DetachDecision {
    match mode {
        ChatRunMode::Single => DetachDecision::Allowed,
        ChatRunMode::Compare => DetachDecision::AttachedOnly,
    }
}

#[cfg(test)]
mod detach_tests {
    use super::*;

    #[test]
    fn compare_mode_is_never_detached() {
        assert_eq!(
            detach_decision(ChatRunMode::Compare),
            DetachDecision::AttachedOnly
        );
    }

    #[test]
    fn a_single_model_run_may_detach() {
        assert_eq!(
            detach_decision(ChatRunMode::Single),
            DetachDecision::Allowed
        );
    }

    #[test]
    fn the_decision_is_total_over_the_mode_enum() {
        // A third variant would force this match to be updated — there is no
        // silent default that could make an unknown mode detachable.
        for mode in [ChatRunMode::Single, ChatRunMode::Compare] {
            let _ = detach_decision(mode);
        }
    }
}
