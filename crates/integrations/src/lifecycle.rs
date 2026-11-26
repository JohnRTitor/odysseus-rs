//! MCP lifecycle counters: tool-cache generation and OAuth state pruning.
//!
//! Ported from `src/mcp_manager.py:150-180,380-417,666` and
//! `src/mcp_oauth.py:44-80`. Two module-level registries in Python grow or go
//! stale unless actively maintained:
//!
//! * `_generation` is bumped whenever the tool set may have changed — a
//!   successful connect, a failed connect, and a background OAuth completion
//!   that lands after `connect_server` already returned. A cached tool prompt
//!   is valid only for the generation it was built at.
//! * `_pending_ts` records when each OAuth `state` was registered; flows older
//!   than 300 s are pruned so abandoned browser steps do not leak futures.
//!
//! Rust holds both as values with injected clocks — no `static mut`, no global
//! registry, no wall-clock reads (AGENTS.md §8).

use std::collections::HashMap;

/// Authorization window, from `src/mcp_oauth.py:47`.
pub const AUTH_WAIT_SECONDS: u64 = 300;

/// A monotonic tool-generation counter.
///
/// The counter starts at 0 and every structural change bumps it. A snapshot is
/// valid only against the generation it was taken at, so a background OAuth
/// completion cannot leave a stale tool prompt in the model context.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Generation(u64);

impl Generation {
    /// A fresh manager's generation (Python's `self._generation = 0`).
    #[must_use]
    pub const fn initial() -> Self {
        Self(0)
    }

    /// Records a tool-set change: connect success, connect failure, or a late
    /// background OAuth completion.
    pub fn bump(&mut self) {
        self.0 = self.0.saturating_add(1);
    }

    /// The raw counter value, for cache keys and logs.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }

    /// Whether a snapshot taken at `other` is still valid.
    #[must_use]
    pub const fn is_current(self, other: Self) -> bool {
        self.0 == other.0
    }
}

/// Why the generation changed. Distinct variants make an accidental "bump on
/// read" unrepresentable in the caller's decision code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GenerationEvent {
    /// A transport connected and its tools were re-indexed.
    ConnectSucceeded,
    /// A connect failed; the status row still changed the tool surface.
    ConnectFailed,
    /// A background OAuth completion landed after `connect_server` returned.
    LateOAuthCompletion,
}

/// Applies an event to a generation, returning the new value.
#[must_use]
pub fn apply_event(mut generation: Generation, event: GenerationEvent) -> Generation {
    // Python bumps on ALL three paths — including failure. Skipping the bump
    // on failure is the mutation this guards against.
    let _ = event;
    generation.bump();
    generation
}

/// One pending OAuth state, keyed by the signed `state` value.
#[derive(Debug, Default, Clone)]
pub struct PendingFlows {
    registrations: HashMap<String, u64>,
}

/// What pruning did to one state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneAction {
    /// The state was kept (still inside the 300 s window).
    Kept,
    /// The state was removed and its future must be cancelled.
    Cancelled,
}

impl PendingFlows {
    /// A fresh registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a state at `now` (monotonic seconds), pruning stale entries
    /// first as Python's `register_pending` does.
    pub fn register(&mut self, state: &str, now: u64) {
        self.prune(now);
        self.registrations.insert(state.to_owned(), now);
    }

    /// Drops a state when a flow finishes normally.
    pub fn discard(&mut self, state: Option<&str>) {
        if let Some(state) = state {
            self.registrations.remove(state);
        }
    }

    /// Prunes every state older than [`AUTH_WAIT_SECONDS`] and returns the
    /// states whose futures the caller must cancel.
    pub fn prune(&mut self, now: u64) -> Vec<String> {
        let stale: Vec<String> = self
            .registrations
            .iter()
            .filter(|(_, ts)| now.saturating_sub(**ts) > AUTH_WAIT_SECONDS)
            .map(|(state, _)| state.clone())
            .collect();
        for state in &stale {
            self.registrations.remove(state);
        }
        stale
    }

    /// Decides a single state at `now` without mutating — useful at the
    /// boundary that checks a completing callback.
    #[must_use]
    pub fn action_for(&self, state: &str, now: u64) -> Option<PruneAction> {
        self.registrations.get(state).map(|ts| {
            if now.saturating_sub(*ts) > AUTH_WAIT_SECONDS {
                PruneAction::Cancelled
            } else {
                PruneAction::Kept
            }
        })
    }

    /// Number of live registrations, for the leak test.
    #[must_use]
    pub fn len(&self) -> usize {
        self.registrations.len()
    }

    /// Whether the registry is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.registrations.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_generation_starts_at_zero() {
        assert_eq!(Generation::initial(), Generation(0));
        assert_eq!(Generation::initial().value(), 0);
    }

    #[test]
    fn every_event_bumps_the_generation_including_failure() {
        let generation = Generation::initial();
        for event in [
            GenerationEvent::ConnectSucceeded,
            GenerationEvent::ConnectFailed,
            GenerationEvent::LateOAuthCompletion,
        ] {
            let next = apply_event(generation, event);
            assert_eq!(next.value(), generation.value() + 1, "{event:?}");
        }
    }

    #[test]
    fn a_snapshot_is_invalidated_by_a_late_oauth_completion() {
        let taken_at = Generation::initial();
        let next = apply_event(taken_at, GenerationEvent::LateOAuthCompletion);
        assert!(taken_at.is_current(taken_at));
        assert!(!taken_at.is_current(next));
    }

    #[test]
    fn the_authorization_window_is_exactly_five_minutes() {
        assert_eq!(AUTH_WAIT_SECONDS, 300);
    }

    #[test]
    fn registration_prunes_flows_older_than_the_window() {
        let mut flows = PendingFlows::new();
        flows.register("old", 0);
        // A manual prune at 200 keeps both (200 - 0 < 300), so we can then
        // register a fresh one inside the same window.
        assert_eq!(flows.prune(200), Vec::<String>::new());
        flows.register("fresh", 200);
        // At 500 exactly: old (ts 0) is 500 s old → cancelled; fresh (ts 200)
        // is exactly 300 s old → still inside the strict `>` window.
        let cancelled = flows.prune(200 + AUTH_WAIT_SECONDS);
        assert_eq!(cancelled, ["old"]);
        assert_eq!(
            flows.action_for("fresh", 500),
            Some(PruneAction::Kept)
        );
        assert_eq!(flows.action_for("old", 500), None);
    }

    #[test]
    fn the_boundary_itself_is_still_live() {
        // Python uses `now - ts > AUTH_WAIT_SECONDS` (strictly greater).
        let mut flows = PendingFlows::new();
        flows.register("boundary", 10);
        assert_eq!(flows.prune(10 + AUTH_WAIT_SECONDS), Vec::<String>::new());
        assert_eq!(
            flows.action_for("boundary", 10 + AUTH_WAIT_SECONDS),
            Some(PruneAction::Kept)
        );
    }

    #[test]
    fn registering_prunes_before_inserting() {
        let mut flows = PendingFlows::new();
        flows.register("old", 0);
        flows.register("new", 1000);
        assert_eq!(flows.len(), 1, "register_pending prunes stale flows first");
        assert!(flows.action_for("old", 1000).is_none());
        assert!(flows.action_for("new", 1000).is_some());
    }

    #[test]
    fn a_completed_flow_is_discarded_without_cancellation() {
        let mut flows = PendingFlows::new();
        flows.register("done", 100);
        flows.discard(Some("done"));
        flows.discard(None);
        assert_eq!(flows.len(), 0);
        assert_eq!(flows.prune(100_000), Vec::<String>::new());
    }
}
