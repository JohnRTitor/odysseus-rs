//! The local-model priority gate.
//!
//! Ports `_local_model_slot` (`src/llm_core.py:81`), `_gate_workload`
//! (`:77`) and `_local_model_gate_enabled` (`:73`).
//!
//! # What the gate is for
//!
//! Most local servers expose one generation pipe even when their HTTP API
//! accepts several requests. Letting a scheduled email summary and the
//! foreground chat hit that pipe together creates the user-visible "the
//! streams crossed" and "the prompt waited behind a task" failure mode. Cloud
//! providers are left alone: their capacity is not one pipe.
//!
//! So the gate does two things:
//!
//! * **It serialises local traffic.** One local model call at a time.
//! * **It lets the foreground go first.** A foreground request does not queue
//!   behind a running background request — it asks that background request to
//!   stop. A background request, in turn, does not start while a foreground
//!   request is waiting, or while the browser is busy.
//!
//! # The switch
//!
//! `ODYSSEUS_LOCAL_MODEL_GATE` turns the gate off. The Python reads it as
//! `os.getenv("ODYSSEUS_LOCAL_MODEL_GATE", "true").lower() not in {"0",
//! "false", "no", "off"}` (`src/llm_core.py:74`), so:
//!
//! * the default — the variable is not set — is **on**,
//! * `"0"`, `"false"`, `"no"` and `"off"` are **off**, in any case,
//! * everything else is **on**, including an empty value and a value with
//!   surrounding spaces (the Python does not trim it).
//!
//! That is not the same test as "is this true?": a value the Python has
//! never heard of leaves the gate **on**.
//!
//! # The foreground counter
//!
//! The counter is the number of foreground requests *waiting* for the slot.
//! A foreground request adds itself when it arrives and takes itself off
//! again once it holds the slot, so a background request that arrives while
//! one is waiting waits too — which is the Python's rule
//! (`while _LOCAL_MODEL_WAITING_FOREGROUND > 0 or has_foreground_activity()`,
//! `src/llm_core.py:115`).
//!
//! The Python decrements the counter a second time when the foreground
//! request finishes (`src/llm_core.py:135`), which can drop it below the
//! number of requests that are still waiting. That second decrement is not
//! reproduced here: the counter is the count of the requests that are
//! waiting, and nothing else.
//!
//! # Why the gate is synchronous here
//!
//! The Python's gate is an `asyncio` context manager: a background request
//! waits without occupying a thread, and the foreground cancels the running
//! background task, which aborts its in-flight HTTP request.
//!
//! This crate has no async runtime — the transport it calls is a blocking one
//! (`AGENTS.md` §6 puts the call on a blocking task) — so the gate is a
//! mutex and a condition variable. Two consequences, stated plainly:
//!
//! * A background request that waits for the slot **occupies a thread** while
//!   it waits.
//! * The foreground cannot *abort* a running background call: the call
//!   belongs to a transport this crate does not own. What the gate does is
//!   **ask** the background holder to stop, through
//!   [`SlotPermit::cancel_requested`]. A transport that can be interrupted —
//!   or a holder that polls the permit between its own steps — can honour the
//!   request exactly; one that cannot finishes its call first.

use std::{
    fmt,
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use crate::cache_affinity::UrlParts;

/// The environment variable that switches the local-model gate off.
pub const GATE_ENV_VAR: &str = "ODYSSEUS_LOCAL_MODEL_GATE";

/// The values the Python reads as "off".
///
/// Ports the `{"0", "false", "no", "off"}` set of `_local_model_gate_enabled`
/// (`src/llm_core.py:74`).
const OFF_VALUES: [&str; 4] = ["0", "false", "no", "off"];

/// How long a background request waits before it looks again.
///
/// The Python polls every 0.25 s (`await asyncio.sleep(0.25)`,
/// `src/llm_core.py:116`); the condition variable waits the same length
/// before it re-checks the foreground-activity probe.
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The hosts `is_local_endpoint` treats as local without looking at the
/// address.
///
/// Ports `_LOCAL_HOSTS` (`src/model_context.py:19`).
const LOCAL_HOSTS: [&str; 5] = [
    "localhost",
    "127.0.0.1",
    "0.0.0.0",
    "::1",
    "host.docker.internal",
];

/// Whether the local-model gate is switched on.
pub trait GateSwitch: Send + Sync + fmt::Debug {
    /// Whether the gate applies.
    fn enabled(&self) -> bool;
}

/// The switch the Python reads: the environment variable.
///
/// The variable is read on every check, exactly as the Python reads it on
/// every `_local_model_slot` entry.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvGateSwitch;

impl GateSwitch for EnvGateSwitch {
    fn enabled(&self) -> bool {
        gate_enabled_from_env()
    }
}

/// A switch that is always on, or always off.
///
/// The environment variable cannot be set from a test — `std::env::set_var`
/// is unsafe in edition 2024, and this workspace denies unsafe code — so a
/// test injects the switch instead.
#[derive(Debug, Clone, Copy)]
pub struct FixedGateSwitch(pub bool);

impl GateSwitch for FixedGateSwitch {
    fn enabled(&self) -> bool {
        self.0
    }
}

/// Whether the browser is doing foreground work right now.
///
/// Ports the `has_foreground_activity` probe the Python's background branch
/// consults (`src/llm_core.py:112`).
pub trait ForegroundActivity: Send + Sync + fmt::Debug {
    /// Whether foreground work is happening.
    fn active(&self) -> bool;
}

/// The probe the Python falls back to when its tracker cannot be imported.
///
/// `src/llm_core.py:112` catches the import failure and answers "no".
#[derive(Debug, Clone, Copy, Default)]
pub struct NoForegroundActivity;

impl ForegroundActivity for NoForegroundActivity {
    fn active(&self) -> bool {
        false
    }
}

/// The workload a request belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Workload {
    /// The user is waiting for this request.
    Foreground,
    /// A scheduled task is running this request.
    Background,
}

/// The workload a request belongs to.
///
/// Ports `_gate_workload` (`src/llm_core.py:77`): anything that is not
/// `"background"` — including no workload at all — is foreground.
#[must_use]
pub fn gate_workload(workload: Option<&str>) -> Workload {
    match workload {
        Some(name) if name.to_lowercase() == "background" => Workload::Background,
        _ => Workload::Foreground,
    }
}

/// Whether the local-model gate is on, given the raw value of the
/// environment variable.
///
/// Ports `_local_model_gate_enabled` (`src/llm_core.py:74`).
///
/// `None` is the variable not being set, which the Python reads as `"true"`.
/// The value is **not** trimmed: the Python compares the raw value, so
/// `" off "` leaves the gate on.
#[must_use]
pub fn gate_enabled(value: Option<&str>) -> bool {
    let raw = value.unwrap_or("true");
    !OFF_VALUES.contains(&raw.to_lowercase().as_str())
}

/// Whether the local-model gate is on, as the environment has it now.
#[must_use]
pub fn gate_enabled_from_env() -> bool {
    let value = std::env::var_os(GATE_ENV_VAR).map(|value| value.to_string_lossy().into_owned());
    gate_enabled(value.as_deref())
}

/// How an endpoint's locality was configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// The endpoint is configured as a local one.
    Local,
    /// The endpoint is configured as a cloud API or a proxy.
    Cloud,
    /// The kind is not known, so the host decides.
    Auto,
}

/// Whether an endpoint is a local one.
///
/// Ports `is_local_endpoint` (`src/model_context.py:90`).
///
/// The Python asks the database for the endpoint's configured kind first: an
/// endpoint configured as `api` or `proxy` is never local, and one configured
/// as `local` always is. Only the remaining case — the kind is unknown — is
/// decided by the host. This crate may not touch a database (`AGENTS.md` §8),
/// so the kind is a parameter and the host rule is the same one the Python
/// applies:
///
/// * the loopback and container names of `_LOCAL_HOSTS`,
/// * a private IPv4 address (`10/8`, `172.16/12`, `192.168/16`),
/// * the Tailscale CGNAT range `100.64.0.0/10`.
///
/// An IPv6 address is not local here, exactly as in the Python: its private
/// ranges are IPv4 networks, and only `::1` is in the host list.
#[must_use]
pub fn is_local_endpoint(url: &str, kind: EndpointKind) -> bool {
    match kind {
        EndpointKind::Local => true,
        EndpointKind::Cloud => false,
        EndpointKind::Auto => {
            let Some(parts) = UrlParts::parse(url) else {
                return false;
            };
            is_local_host(&parts.host)
        }
    }
}

/// Whether a host is a local one, by the Python's `is_local_endpoint` rule.
fn is_local_host(host: &str) -> bool {
    if LOCAL_HOSTS.contains(&host) {
        return true;
    }
    let Ok(address) = host.parse::<std::net::IpAddr>() else {
        return false;
    };
    let std::net::IpAddr::V4(address) = address else {
        return false;
    };
    address.is_private() || in_tailscale_range(address)
}

/// Whether an address is in the Tailscale CGNAT range `100.64.0.0/10`.
///
/// Only that block is Tailscale; the rest of `100.0.0.0/8` is public.
fn in_tailscale_range(address: std::net::Ipv4Addr) -> bool {
    let octets = address.octets();
    octets[0] == 100 && (64..128).contains(&octets[1])
}

/// The local-model priority gate.
///
/// One gate per process: it holds the one local generation slot.
pub struct SlotGate {
    state: Mutex<GateState>,
    changed: Condvar,
    switch: Box<dyn GateSwitch>,
    activity: Box<dyn ForegroundActivity>,
    next_id: AtomicU64,
}

#[derive(Debug, Default)]
struct GateState {
    /// The request that holds the slot.
    holder: Option<Holder>,
    /// How many foreground requests are waiting for the slot.
    waiting_foreground: usize,
}

struct Holder {
    /// Which acquisition this is.
    id: u64,
    /// The workload of the holder.
    workload: Workload,
    /// The endpoint the holder is talking to.
    url: String,
    /// The model the holder is running.
    model: String,
    /// Whether a foreground request has asked this holder to stop.
    cancel_requested: bool,
}

impl fmt::Debug for Holder {
    /// The endpoint is shown without its query string: some providers take
    /// the credential there.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Holder")
            .field("id", &self.id)
            .field("workload", &self.workload)
            .field("url", &self.url)
            .field("model", &self.model)
            .field("cancel_requested", &self.cancel_requested)
            .finish()
    }
}

impl SlotGate {
    /// A gate that reads the environment variable, and sees no foreground
    /// activity.
    #[must_use]
    pub fn new() -> Self {
        Self::with_probes(Box::new(EnvGateSwitch), Box::new(NoForegroundActivity))
    }

    /// A gate with an injected switch and an injected activity probe.
    #[must_use]
    pub fn with_probes(switch: Box<dyn GateSwitch>, activity: Box<dyn ForegroundActivity>) -> Self {
        Self {
            state: Mutex::new(GateState::default()),
            changed: Condvar::new(),
            switch,
            activity,
            next_id: AtomicU64::new(1),
        }
    }

    /// Whether the gate applies to a request for `url`.
    ///
    /// The Python's condition is `not _local_model_gate_enabled() or not
    /// is_local_endpoint(target_url)` (`src/llm_core.py:90`): the gate is
    /// skipped when it is switched off **or** when the endpoint is not a
    /// local one.
    #[must_use]
    pub fn applies(&self, url: &str, kind: EndpointKind) -> bool {
        self.switch.enabled() && is_local_endpoint(url, kind)
    }

    /// Takes the local-model slot for a request.
    ///
    /// The returned permit holds the slot until it is dropped or released. A
    /// request the gate does not apply to gets an ungated permit: the same
    /// type, so the caller has one code path, and
    /// [`SlotPermit::is_gated`] says which kind it is.
    ///
    /// A foreground request waits for the slot, and asks a running background
    /// request to stop. A background request waits for the slot, for every
    /// waiting foreground request to be gone, and for the browser to be idle.
    #[must_use]
    pub fn acquire(
        &self,
        workload: Workload,
        url: &str,
        model: &str,
        kind: EndpointKind,
    ) -> SlotPermit<'_> {
        if !self.applies(url, kind) {
            return SlotPermit {
                gate: self,
                id: None,
            };
        }

        let id = self.enter(workload, url, model);
        SlotPermit {
            gate: self,
            id: Some(id),
        }
    }

    /// Wakes every waiter.
    ///
    /// A background request re-checks the foreground-activity probe when it
    /// is woken, so a caller that knows the browser just went idle can say
    /// so instead of waiting for the poll interval.
    pub fn notify_waiters(&self) {
        self.changed.notify_all();
    }

    /// Takes the slot, and returns the acquisition's id.
    fn enter(&self, workload: Workload, url: &str, model: &str) -> u64 {
        match workload {
            Workload::Foreground => self.enter_foreground(url, model),
            Workload::Background => self.enter_background(url, model),
        }
    }

    /// The foreground path: take the slot, ahead of any background holder.
    fn enter_foreground(&self, url: &str, model: &str) -> u64 {
        let mut state = self.lock();
        state.waiting_foreground += 1;

        // The foreground does not queue behind a background request: it asks
        // that request to stop.
        if let Some(holder) = state.holder.as_mut()
            && holder.workload == Workload::Background
        {
            holder.cancel_requested = true;
        }
        self.changed.notify_all();

        while state.holder.is_some() {
            state = self.wait(state);
        }
        state.waiting_foreground -= 1;

        self.install(&mut state, Workload::Foreground, url, model)
    }

    /// The background path: wait for the slot, and for the foreground to be
    /// done.
    fn enter_background(&self, url: &str, model: &str) -> u64 {
        loop {
            // The probe is read outside the lock: it is the caller's code, and
            // it must not run while this crate holds a lock.
            let active = self.activity.active();
            let mut state = self.lock();

            if state.holder.is_none() && state.waiting_foreground == 0 && !active {
                return self.install(&mut state, Workload::Background, url, model);
            }
            state = self.wait_timeout(state);
        }
    }

    /// Makes this acquisition the holder of the slot.
    fn install(
        &self,
        state: &mut MutexGuard<'_, GateState>,
        workload: Workload,
        url: &str,
        model: &str,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        state.holder = Some(Holder {
            id,
            workload,
            url: url_without_query(url),
            model: model.to_owned(),
            cancel_requested: false,
        });
        id
    }

    /// Releases the slot, if this acquisition still holds it.
    fn release(&self, id: u64) {
        let mut state = self.lock();
        if state.holder.as_ref().is_some_and(|holder| holder.id == id) {
            state.holder = None;
            self.changed.notify_all();
        }
    }

    /// Whether the holder with this id has been asked to stop.
    fn cancel_requested(&self, id: u64) -> bool {
        let state = self.lock();
        state
            .holder
            .as_ref()
            .is_some_and(|holder| holder.id == id && holder.cancel_requested)
    }

    /// The lock, recovered from a poisoning panic.
    ///
    /// A panic in one thread must not take the gate down with it: the state
    /// holds no invariant that a panic could have broken.
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Waits for the slot to change.
    fn wait<'a>(&self, guard: MutexGuard<'a, GateState>) -> MutexGuard<'a, GateState> {
        match self.changed.wait(guard) {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Waits for the poll interval, or until the slot changes.
    fn wait_timeout<'a>(&self, guard: MutexGuard<'a, GateState>) -> MutexGuard<'a, GateState> {
        match self.changed.wait_timeout(guard, POLL_INTERVAL) {
            Ok((guard, _)) => guard,
            Err(poisoned) => poisoned.into_inner().0,
        }
    }
}

impl Default for SlotGate {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for SlotGate {
    /// The holder's endpoint is shown without its query string: some providers
    /// take the credential there.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.lock();
        f.debug_struct("SlotGate")
            .field("holder", &state.holder)
            .field("waiting_foreground", &state.waiting_foreground)
            .finish()
    }
}

/// The right to use the local model's one generation slot.
///
/// The permit holds the slot until it is dropped. A foreground request that
/// arrives while a background request holds the slot asks that holder to
/// stop; the holder sees it through [`SlotPermit::cancel_requested`].
#[derive(Debug)]
pub struct SlotPermit<'a> {
    gate: &'a SlotGate,
    /// The acquisition, or `None` when the gate did not apply.
    id: Option<u64>,
}

impl SlotPermit<'_> {
    /// Whether the gate applied and this permit holds the slot.
    #[must_use]
    pub fn is_gated(&self) -> bool {
        self.id.is_some()
    }

    /// Whether a foreground request has asked this holder to stop.
    ///
    /// A background holder that sees this should abandon its work: the user
    /// is waiting. The Python cancels the background task outright; this port
    /// can only ask, because the call in flight belongs to a transport it
    /// does not own.
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.id.is_some_and(|id| self.gate.cancel_requested(id))
    }

    /// Releases the slot.
    ///
    /// Dropping the permit does the same thing; this is for a caller that
    /// wants to hand the slot over without ending its scope.
    pub fn release(&mut self) {
        if let Some(id) = self.id.take() {
            self.gate.release(id);
        }
    }
}

impl Drop for SlotPermit<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

/// A URL without its query string, for a log line.
fn url_without_query(url: &str) -> String {
    url.split_once('?')
        .map_or_else(|| url.to_owned(), |(before, _)| before.to_owned())
}
