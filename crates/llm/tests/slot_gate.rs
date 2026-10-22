//! The local-model priority gate.
//!
//! Ports `_local_model_slot` (`src/llm_core.py:81`), `_gate_workload`
//! (`:77`) and `_local_model_gate_enabled` (`:73`), with the locality rule of
//! `is_local_endpoint` (`src/model_context.py:90`).
//!
//! The specification is the Python's own docstring: *"Serialize local model
//! traffic, with foreground chat taking priority."* The switch is
//! `ODYSSEUS_LOCAL_MODEL_GATE`, and the Python's reading of it is not the
//! same as "is this true?" — a value it has never heard of leaves the gate
//! **on**.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use odysseus_llm::slot_gate::{
    EndpointKind, FixedGateSwitch, ForegroundActivity, GATE_ENV_VAR, GateSwitch,
    NoForegroundActivity, SlotGate, Workload, gate_enabled, gate_enabled_from_env, gate_workload,
    is_local_endpoint,
};

/// The endpoint the gate tests use.
const URL: &str = "http://192.168.1.50:1234/v1";

/// The model the gate tests use.
const MODEL: &str = "local-model";

/// How long a test waits for a thread to say something.
const PATIENCE: Duration = Duration::from_secs(5);

/// The gate is on when the variable is not set.
///
/// The Python reads `os.getenv("ODYSSEUS_LOCAL_MODEL_GATE", "true")`, so an
/// unset variable means "true".
#[test]
fn the_gate_is_on_when_the_variable_is_not_set() {
    assert!(gate_enabled(None), "the default is on");
}

/// The four values the Python reads as "off".
#[test]
fn the_off_values_are_off() {
    for value in ["0", "false", "no", "off"] {
        assert!(!gate_enabled(Some(value)), "{value} must be off");
    }
}

/// The off values are read case-insensitively.
#[test]
fn the_off_values_are_read_case_insensitively() {
    for value in ["0", "FALSE", "False", "No", "NO", "Off", "OFF"] {
        assert!(!gate_enabled(Some(value)), "{value} must be off");
    }
}

/// Everything else is on.
///
/// The Python's test is a membership test, not a truth test: a value it has
/// never heard of leaves the gate on — including an empty one, and one with
/// surrounding spaces, which the Python does not trim.
#[test]
fn everything_else_is_on() {
    for value in [
        "", " ", "true", "TRUE", "1", "yes", "on", " enabled", " off ",
    ] {
        assert!(gate_enabled(Some(value)), "{value:?} must be on");
    }
}

/// The switch reads the environment variable.
///
/// The variable cannot be set from a test — `std::env::set_var` is unsafe in
/// edition 2024, and this workspace denies unsafe code — so the *reading* is
/// pinned here and the *value* is pinned by the pure function above.
#[test]
fn the_switch_reads_the_environment_variable() {
    assert_eq!(GATE_ENV_VAR, "ODYSSEUS_LOCAL_MODEL_GATE");
    assert_eq!(
        odysseus_llm::slot_gate::EnvGateSwitch.enabled(),
        gate_enabled_from_env()
    );
}

/// The workload is foreground unless it says background.
///
/// Ports `_gate_workload` (`src/llm_core.py:77`).
#[test]
fn the_workload_is_foreground_unless_it_says_background() {
    assert_eq!(gate_workload(None), Workload::Foreground);
    assert_eq!(gate_workload(Some("foreground")), Workload::Foreground);
    assert_eq!(gate_workload(Some("anything else")), Workload::Foreground);
    assert_eq!(gate_workload(Some("background")), Workload::Background);
    assert_eq!(gate_workload(Some("Background")), Workload::Background);
    assert_eq!(gate_workload(Some("BACKGROUND")), Workload::Background);
}

/// The endpoint's configured kind decides.
///
/// Ports `is_local_endpoint` (`src/model_context.py:90`): an endpoint
/// configured as `api` or `proxy` is never local, one configured as `local`
/// always is, and only the unknown kind is decided by the host.
#[test]
fn the_endpoints_configured_kind_decides() {
    assert!(is_local_endpoint(
        "http://api.example.com/v1",
        EndpointKind::Local
    ));
    assert!(!is_local_endpoint(
        "http://api.example.com/v1",
        EndpointKind::Cloud
    ));
    assert!(!is_local_endpoint(
        "http://api.example.com/v1",
        EndpointKind::Auto
    ));
    assert!(is_local_endpoint(
        "http://192.168.1.50:1234/v1",
        EndpointKind::Auto
    ));
}

/// The host rule is the Python's.
///
/// The loopback and container names of `_LOCAL_HOSTS`, the private IPv4
/// ranges, and the Tailscale CGNAT range — and nothing else.
#[test]
fn the_host_rule_is_the_pythons() {
    for url in [
        "http://localhost:1234/v1",
        "http://127.0.0.1:1234/v1",
        "http://0.0.0.0:1234/v1",
        "http://[::1]:1234/v1",
        "http://host.docker.internal:1234/v1",
        "http://10.1.2.3:1234/v1",
        "http://172.16.0.1:1234/v1",
        "http://192.168.1.50:1234/v1",
        "http://100.64.0.1:1234/v1",
        "http://100.127.255.254:1234/v1",
    ] {
        assert!(
            is_local_endpoint(url, EndpointKind::Auto),
            "{url} must be local"
        );
    }

    for url in [
        "https://api.openai.com/v1",
        "http://8.8.8.8:1234/v1",
        "http://172.32.0.1:1234/v1",
        "http://203.0.113.7:1234/v1",
        "http://100.63.255.255:1234/v1",
        "http://100.128.0.1:1234/v1",
        "http://my-service:1234/v1",
        "http://printer.local:1234/v1",
        "http://[fd00::1]:1234/v1",
    ] {
        assert!(
            !is_local_endpoint(url, EndpointKind::Auto),
            "{url} must not be local"
        );
    }
}

/// The gate is skipped when it is switched off.
///
/// The Python's condition is `not _local_model_gate_enabled() or not
/// is_local_endpoint(target_url)` (`src/llm_core.py:90`).
#[test]
fn the_gate_is_skipped_when_it_is_switched_off() {
    let gate = SlotGate::with_probes(
        Box::new(FixedGateSwitch(false)),
        Box::new(NoForegroundActivity),
    );

    assert!(!gate.applies(URL, EndpointKind::Auto));
    let permit = gate.acquire(Workload::Foreground, URL, MODEL, EndpointKind::Auto);
    assert!(!permit.is_gated(), "the request is not gated at all");
}

/// The gate is skipped for an endpoint that is not local.
#[test]
fn the_gate_is_skipped_for_an_endpoint_that_is_not_local() {
    let gate = SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(NoForegroundActivity),
    );

    assert!(!gate.applies("https://api.openai.com/v1", EndpointKind::Auto));
    let permit = gate.acquire(
        Workload::Foreground,
        "https://api.openai.com/v1",
        MODEL,
        EndpointKind::Auto,
    );
    assert!(!permit.is_gated());
}

/// A gated request takes the slot.
#[test]
fn a_gated_request_takes_the_slot() {
    let gate = SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(NoForegroundActivity),
    );

    let permit = gate.acquire(Workload::Foreground, URL, MODEL, EndpointKind::Auto);
    assert!(permit.is_gated(), "the request holds the slot");
    assert!(!permit.cancel_requested(), "nobody asked it to stop");
}

/// The foreground asks a running background request to stop.
///
/// The Python cancels the background task outright
/// (`src/llm_core.py:102`); this port asks, because the call in flight
/// belongs to a transport it does not own.
#[test]
fn the_foreground_asks_a_running_background_request_to_stop() {
    let gate = Arc::new(SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(NoForegroundActivity),
    ));

    let (holding_tx, holding_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();

    let worker_gate = Arc::clone(&gate);
    let worker = thread::spawn(move || {
        let permit = worker_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        holding_tx
            .send("holding")
            .expect("the holder announced itself");
        while !permit.cancel_requested() {
            thread::yield_now();
        }
        stopped_tx
            .send("stopped")
            .expect("the holder reported the stop");
        drop(permit);
    });

    holding_rx
        .recv_timeout(PATIENCE)
        .expect("the background request holds the slot");

    let foreground_gate = Arc::clone(&gate);
    let foreground = thread::spawn(move || {
        let permit = foreground_gate.acquire(Workload::Foreground, URL, MODEL, EndpointKind::Auto);
        drop(permit);
    });

    stopped_rx
        .recv_timeout(PATIENCE)
        .expect("the foreground asked the background to stop");
    foreground.join().expect("the foreground finished");
    worker.join().expect("the background finished");
}

/// A background request does not start while a foreground request is waiting.
///
/// The Python's background branch waits while
/// `_LOCAL_MODEL_WAITING_FOREGROUND > 0` (`src/llm_core.py:115`), so the
/// foreground goes first even when the slot is free.
#[test]
fn a_background_request_does_not_start_while_a_foreground_is_waiting() {
    let gate = Arc::new(SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(NoForegroundActivity),
    ));

    let (holding_tx, holding_rx) = mpsc::channel();
    let (stopped_tx, stopped_rx) = mpsc::channel();
    let (foreground_tx, foreground_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (background_tx, background_rx) = mpsc::channel();

    // A background request holds the slot.
    let worker_gate = Arc::clone(&gate);
    let worker = thread::spawn(move || {
        let permit = worker_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        holding_tx
            .send("holding")
            .expect("the holder announced itself");
        while !permit.cancel_requested() {
            thread::yield_now();
        }
        stopped_tx
            .send("stopped")
            .expect("the holder reported the stop");
        drop(permit);
    });

    holding_rx
        .recv_timeout(PATIENCE)
        .expect("the background request holds the slot");

    // A foreground request arrives and waits for the slot.
    let foreground_gate = Arc::clone(&gate);
    let foreground = thread::spawn(move || {
        let permit = foreground_gate.acquire(Workload::Foreground, URL, MODEL, EndpointKind::Auto);
        foreground_tx
            .send("acquired")
            .expect("the foreground announced itself");
        release_rx
            .recv_timeout(PATIENCE)
            .expect("the foreground was released");
        drop(permit);
    });

    // The foreground is now waiting: the holder has been asked to stop.
    stopped_rx
        .recv_timeout(PATIENCE)
        .expect("the foreground asked the background to stop");

    // A second background request queues up behind the foreground.
    let second_gate = Arc::clone(&gate);
    let second = thread::spawn(move || {
        let permit = second_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        background_tx
            .send("acquired")
            .expect("the background announced itself");
        drop(permit);
    });

    // The foreground goes first: it holds the slot, and the background has
    // not taken it.
    foreground_rx
        .recv_timeout(PATIENCE)
        .expect("the foreground took the slot");
    assert!(
        background_rx.try_recv().is_err(),
        "the background must not take the slot while the foreground waits"
    );

    release_tx
        .send("release")
        .expect("the foreground was released");
    background_rx
        .recv_timeout(PATIENCE)
        .expect("the background took the slot once the foreground was done");

    foreground.join().expect("the foreground finished");
    worker.join().expect("the background finished");
    second.join().expect("the second background finished");
}

/// The slot is serialised: two requests do not overlap.
#[test]
fn the_slot_is_serialised() {
    let gate = Arc::new(SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(NoForegroundActivity),
    ));

    let (entered_tx, entered_rx) = mpsc::channel();
    let (leave_tx, leave_rx) = mpsc::channel();

    let first_gate = Arc::clone(&gate);
    let first_entered = entered_tx.clone();
    let first = thread::spawn(move || {
        let permit = first_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        first_entered
            .send("entered")
            .expect("the first request announced itself");
        leave_rx
            .recv_timeout(PATIENCE)
            .expect("the first request was released");
        drop(permit);
    });

    entered_rx
        .recv_timeout(PATIENCE)
        .expect("the first request holds the slot");

    let second_gate = Arc::clone(&gate);
    let second = thread::spawn(move || {
        let permit = second_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        entered_tx
            .send("entered")
            .expect("the second request announced itself");
        drop(permit);
    });

    // The second request cannot be in the slot while the first one is.
    assert!(
        entered_rx.try_recv().is_err(),
        "the second request must wait for the slot"
    );

    leave_tx
        .send("leave")
        .expect("the first request was released");
    entered_rx
        .recv_timeout(PATIENCE)
        .expect("the second request took the slot");

    first.join().expect("the first request finished");
    second.join().expect("the second request finished");
}

/// A background request waits while the browser is busy.
///
/// The Python's background branch also waits while
/// `has_foreground_activity()` is true (`src/llm_core.py:115`).
#[test]
fn a_background_request_waits_while_the_browser_is_busy() {
    let busy = Arc::new(AtomicBool::new(true));
    let gate = Arc::new(SlotGate::with_probes(
        Box::new(FixedGateSwitch(true)),
        Box::new(ActivityProbe {
            busy: Arc::clone(&busy),
        }),
    ));

    let (entered_tx, entered_rx) = mpsc::channel();
    let worker_gate = Arc::clone(&gate);
    let worker = thread::spawn(move || {
        let permit = worker_gate.acquire(Workload::Background, URL, MODEL, EndpointKind::Auto);
        entered_tx
            .send("entered")
            .expect("the background announced itself");
        drop(permit);
    });

    assert!(
        entered_rx.try_recv().is_err(),
        "the background must wait while the browser is busy"
    );

    busy.store(false, Ordering::SeqCst);
    gate.notify_waiters();

    entered_rx
        .recv_timeout(PATIENCE)
        .expect("the background took the slot once the browser was idle");
    worker.join().expect("the background finished");
}

/// A probe that answers whether the browser is busy.
#[derive(Debug)]
struct ActivityProbe {
    /// Whether the browser is busy.
    busy: Arc<AtomicBool>,
}

impl ForegroundActivity for ActivityProbe {
    fn active(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }
}
