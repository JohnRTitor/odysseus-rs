//! The dead-host cooldown.
//!
//! Ports the cooldown of `src/llm_core.py`: `_host_key` (`:467`),
//! `_is_host_dead` (`:472`), `_mark_host_dead` (`:483`) and `_clear_host_dead`
//! (`:497`), together with the two constants that drive them
//! (`DEAD_HOST_COOLDOWN`, `:231`, and `_HOST_FAIL_THRESHOLD`, `:232`).
//!
//! # What it is for
//!
//! When a connect to a host fails, the Python marks that host dead for
//! [`DEAD_HOST_COOLDOWN`] seconds, so the next call fails instantly instead
//! of waiting out the connect timeout. One unreachable upstream must not jam
//! the chat across the rest of the app.
//!
//! A single transient blip — a local model briefly busy, a momentary
//! Tailscale hiccup — used to trip a full 60-second lockout, and the user saw
//! a 503 and thought the model had died when it was fine a second later. So
//! the cooldown needs [`HOST_FAIL_THRESHOLD`] **consecutive** failures before
//! it cools a host, and any success resets the counter immediately.
//!
//! # The semantics, exactly
//!
//! * A host is identified by `scheme://host:port`. The Python's `_host_key`
//!   builds that from `urlsplit`, and falls back to the raw URL when the URL
//!   has no scheme or no authority.
//! * `_mark_host_dead` counts the failure. Below the threshold it returns
//!   `false` — the failure is transient and the caller retries. At the
//!   threshold it sets the cooldown to *now* plus [`DEAD_HOST_COOLDOWN`] and
//!   returns `true` — the host is now dead.
//! * `_is_host_dead` is `true` while the cooldown has not expired. An expired
//!   cooldown is removed as it is read, so the host is alive again — but the
//!   failure counter is **not** reset by that, only by a success.
//! * `_clear_host_dead` — called when a call succeeds — drops both the
//!   cooldown and the failure counter.
//!
//! # The lock
//!
//! The Python guards the two maps with a `threading.Lock`, because the
//! synchronous `llm_call` runs in `FastAPI`'s threadpool while
//! `llm_call_async` runs on the event loop, and both mutate them. Without the
//! lock the `get()` + `1` + `set()` on the failure counter loses counts under
//! concurrent connect errors (issue #659). The same lock is here, and the
//! counter is read and written under it in one critical section.
//!
//! # The clock
//!
//! The cooldown is a duration, so it is measured with an injected
//! [`Clock`](crate::llm_call::Clock) rather than the wall clock: a test
//! asserts the twenty-second boundary without waiting for it, and a
//! wall-clock jump cannot shorten or extend a cooldown. The Python's
//! `time.time()` is a wall clock; the monotonic clock is the same arithmetic
//! with a better guarantee.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

use crate::llm_call::{Clock, SystemClock};

/// How long a host stays dead after it is cooled.
///
/// Ports `DEAD_HOST_COOLDOWN` (`src/llm_core.py:231`).
pub const DEAD_HOST_COOLDOWN: Duration = Duration::from_secs(20);

/// How many consecutive failures cool a host.
///
/// Ports `_HOST_FAIL_THRESHOLD` (`src/llm_core.py:232`).
///
/// One failure is not enough: a single blip is transient, and cooling on it
/// would lock a healthy host out for twenty seconds.
pub const HOST_FAIL_THRESHOLD: u32 = 2;

/// The dead-host cooldown.
///
/// The state is process-local, so it lives here rather than in the store: the
/// store owns the database, and this crate may not reach it (`AGENTS.md` §8).
#[derive(Debug)]
pub struct HostCooldown {
    state: Mutex<State>,
    clock: Box<dyn Clock>,
}

#[derive(Debug, Default)]
struct State {
    /// When each host's cooldown expires.
    dead_until: HashMap<String, Instant>,
    /// How many consecutive failures each host has seen.
    failures: HashMap<String, u32>,
}

impl HostCooldown {
    /// A cooldown that reads the system monotonic clock.
    #[must_use]
    pub fn new() -> Self {
        Self::with_clock(Box::new(SystemClock))
    }

    /// A cooldown that reads the given clock.
    ///
    /// A test passes a clock it can advance, so the twenty-second boundary is
    /// asserted without a sleep.
    #[must_use]
    pub fn with_clock(clock: Box<dyn Clock>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            clock,
        }
    }

    /// Whether the host of `url` is dead.
    ///
    /// Ports `_is_host_dead` (`src/llm_core.py:472`).
    ///
    /// A cooldown that has expired is removed as it is read, so the host is
    /// alive again — but its failure counter survives, so the next connect
    /// failure cools it again straight away. Only a success clears the
    /// counter.
    #[must_use]
    pub fn is_host_dead(&self, url: &str) -> bool {
        let key = host_key(url);
        let now = self.clock.now();
        let mut state = self.lock();

        let Some(expires) = state.dead_until.get(&key).copied() else {
            return false;
        };
        if now >= expires {
            state.dead_until.remove(&key);
            return false;
        }
        true
    }

    /// Records a connect failure against the host of `url`.
    ///
    /// Ports `_mark_host_dead` (`src/llm_core.py:483`).
    ///
    /// Returns whether the host is now cooled. `false` means the failure is
    /// still within the grace the threshold allows, and the caller should
    /// retry; `true` means the host is dead until the cooldown expires.
    pub fn mark_host_dead(&self, url: &str) -> bool {
        let key = host_key(url);
        let now = self.clock.now();
        let mut state = self.lock();

        // The read and the write are one critical section: the Python's
        // `get()` + `1` + `set()` loses counts when two threads fail at once.
        let failures = state.failures.entry(key.clone()).or_insert(0);
        *failures += 1;
        let count = *failures;

        if count >= HOST_FAIL_THRESHOLD {
            state.dead_until.insert(key, now + DEAD_HOST_COOLDOWN);
            return true;
        }
        false
    }

    /// How many consecutive failures the host of `url` has seen.
    ///
    /// The counter survives an expired cooldown: only a success clears it.
    #[must_use]
    pub fn failure_count(&self, url: &str) -> u32 {
        let key = host_key(url);
        let state = self.lock();
        state.failures.get(&key).copied().unwrap_or(0)
    }

    /// Clears the cooldown and the failure counter for the host of `url`.
    ///
    /// Ports `_clear_host_dead` (`src/llm_core.py:497`).
    ///
    /// This is what a successful call does: the host is alive, so the
    /// consecutive-failure count starts again from zero.
    pub fn clear_host_dead(&self, url: &str) {
        let key = host_key(url);
        let mut state = self.lock();
        state.dead_until.remove(&key);
        state.failures.remove(&key);
    }

    /// The lock, recovered from a poisoning panic.
    ///
    /// A panic in one thread must not take the cooldown down with it: the
    /// maps hold no invariant that a panic could have broken, and every
    /// entry is independently valid.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Default for HostCooldown {
    fn default() -> Self {
        Self::new()
    }
}

/// The key a host's cooldown is recorded under.
///
/// Ports `_host_key` (`src/llm_core.py:467`): the scheme and the authority,
/// so `http://host:1234/v1` and `http://host:1234/v1/chat/completions` are
/// the same host. A URL with no scheme or no authority is its own key.
///
/// Two deliberate differences from the Python's `urlsplit(...).netloc`:
///
/// * **The userinfo is dropped.** The Python's netloc carries it, which
///   would put a password into the cooldown's key. A connect failure is a
///   property of the host and the port, not of the credential, and the
///   comment above the Python's own maps says so — *"maps host
///   (scheme://host:port)"*.
/// * **The authority is lower-cased.** A hostname is case-insensitive, so
///   `http://Host:1234` and `http://host:1234` are one host.
#[must_use]
pub fn host_key(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    if !is_scheme(scheme) {
        return url.to_owned();
    }

    // The authority ends at the first path, query or fragment separator.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return url.to_owned();
    }

    // The userinfo is not part of the key.
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, after)| after);
    if host_port.is_empty() {
        return url.to_owned();
    }

    let mut key = String::with_capacity(scheme.len() + host_port.len() + 4);
    key.push_str(&scheme.to_ascii_lowercase());
    key.push_str("://");
    key.push_str(&host_port.to_ascii_lowercase());
    key
}

/// Whether `scheme` is a URL scheme.
///
/// The rule is the one `urllib.parse` applies: a letter, then letters,
/// digits, `+`, `-` or `.`.
fn is_scheme(scheme: &str) -> bool {
    let mut characters = scheme.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
}
