//! The dead-host cooldown.
//!
//! Ports the cooldown of Python's `src/llm_core.py`: `_is_host_dead`
//! (`:472`), `_mark_host_dead` (`:483`) and `_clear_host_dead` (`:497`), with
//! the constants `DEAD_HOST_COOLDOWN` (`:231`) and `_HOST_FAIL_THRESHOLD`
//! (`:232`).
//!
//! The specification is the Python's own comment above the maps
//! (`src/llm_core.py:220`): a host that cannot be reached is put aside for
//! twenty seconds, but only after **two consecutive** failures, and any
//! success resets the counter.
//!
//! No sleeps and no wall clock: the cooldown reads an injected clock, so the
//! twenty-second boundary is asserted by advancing it.

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::json;

use odysseus_llm::{
    cooldown::{DEAD_HOST_COOLDOWN, HOST_FAIL_THRESHOLD, HostCooldown, host_key},
    llm_call::{
        Backoff, CallContext, Clock, LlmError, LlmRequest, LlmResponse, LlmTransport, RequestBody,
        TransportError, llm_call_with,
    },
};

/// A clock the test advances by hand.
#[derive(Debug, Clone)]
struct TestClock {
    base: Instant,
    offset: Arc<Mutex<Duration>>,
}

impl TestClock {
    /// A clock that starts now.
    fn new() -> Self {
        Self {
            base: Instant::now(),
            offset: Arc::new(Mutex::new(Duration::ZERO)),
        }
    }

    /// Moves the clock forward.
    fn advance(&self, delta: Duration) {
        let mut offset = match self.offset.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        *offset += delta;
    }
}

impl Clock for TestClock {
    fn now(&self) -> Instant {
        let offset = match self.offset.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        };
        self.base + offset
    }
}

/// A cooldown and the clock it reads, so a test can advance the clock the
/// cooldown sees.
struct Fixture {
    /// The cooldown under test.
    cooldown: HostCooldown,
    /// The clock the cooldown reads.
    clock: TestClock,
}

impl Fixture {
    /// A cooldown whose clock the test can advance.
    fn new() -> Self {
        let clock = TestClock::new();
        let cooldown = HostCooldown::with_clock(Box::new(clock.clone()));
        Self { cooldown, clock }
    }
}

/// The URL the cooldown tests use.
const URL: &str = "http://race.example:1234/v1/chat/completions";

/// The cooldown is twenty seconds.
#[test]
fn the_cooldown_is_twenty_seconds() {
    assert_eq!(DEAD_HOST_COOLDOWN, Duration::from_secs(20));
    assert_eq!(HOST_FAIL_THRESHOLD, 2, "the Python's threshold");
}

/// One failure is not enough to cool a host.
///
/// The Python's own comment: a single transient blip used to trip a full
/// lockout, so the threshold is two *consecutive* failures.
#[test]
fn one_failure_is_not_enough_to_cool_a_host() {
    let fixture = Fixture::new();

    assert!(
        !fixture.cooldown.mark_host_dead(URL),
        "the first failure is transient"
    );
    assert!(
        !fixture.cooldown.is_host_dead(URL),
        "the host is still alive"
    );
    assert_eq!(fixture.cooldown.failure_count(URL), 1);
}

/// The second failure cools the host.
#[test]
fn the_second_failure_cools_the_host() {
    let fixture = Fixture::new();

    assert!(!fixture.cooldown.mark_host_dead(URL));
    assert!(
        fixture.cooldown.mark_host_dead(URL),
        "the second failure cools the host"
    );
    assert!(fixture.cooldown.is_host_dead(URL), "the host is dead");
    assert_eq!(fixture.cooldown.failure_count(URL), 2);
}

/// The cooldown expires after twenty seconds.
#[test]
fn the_cooldown_expires_after_twenty_seconds() {
    let fixture = Fixture::new();

    fixture.cooldown.mark_host_dead(URL);
    fixture.cooldown.mark_host_dead(URL);
    assert!(fixture.cooldown.is_host_dead(URL));

    fixture.clock.advance(Duration::from_millis(19_999));
    assert!(
        fixture.cooldown.is_host_dead(URL),
        "one millisecond before the end, the host is still dead"
    );

    fixture.clock.advance(Duration::from_millis(1));
    assert!(
        !fixture.cooldown.is_host_dead(URL),
        "at twenty seconds the host is alive again"
    );
}

/// A success resets the failure counter.
///
/// The Python's `_clear_host_dead` drops both the cooldown and the counter,
/// so the next failure is a first failure again.
#[test]
fn a_success_resets_the_failure_counter() {
    let fixture = Fixture::new();

    fixture.cooldown.mark_host_dead(URL);
    assert_eq!(fixture.cooldown.failure_count(URL), 1);

    fixture.cooldown.clear_host_dead(URL);
    assert_eq!(fixture.cooldown.failure_count(URL), 0);
    assert!(!fixture.cooldown.is_host_dead(URL));

    assert!(
        !fixture.cooldown.mark_host_dead(URL),
        "the next failure is the first one again"
    );
    assert!(!fixture.cooldown.is_host_dead(URL));
}

/// The counter survives an expired cooldown.
///
/// The Python's `_is_host_dead` removes the expired entry but not the
/// counter, so the next connect failure cools the host again straight away.
#[test]
fn the_failure_counter_survives_an_expired_cooldown() {
    let fixture = Fixture::new();

    fixture.cooldown.mark_host_dead(URL);
    fixture.cooldown.mark_host_dead(URL);
    assert!(fixture.cooldown.is_host_dead(URL));

    fixture.clock.advance(DEAD_HOST_COOLDOWN);
    assert!(!fixture.cooldown.is_host_dead(URL));
    assert_eq!(fixture.cooldown.failure_count(URL), 2);

    assert!(
        fixture.cooldown.mark_host_dead(URL),
        "the host is cooled again straight away"
    );
    assert!(fixture.cooldown.is_host_dead(URL));
}

/// One host's cooldown does not touch another's.
#[test]
fn one_hosts_cooldown_does_not_touch_anothers() {
    let fixture = Fixture::new();

    fixture.cooldown.mark_host_dead(URL);
    fixture.cooldown.mark_host_dead(URL);

    assert!(fixture.cooldown.is_host_dead(URL));
    assert!(
        !fixture
            .cooldown
            .is_host_dead("http://other.example:1234/v1"),
        "another host is untouched"
    );
}

/// The host key is the scheme and the authority.
#[test]
fn the_host_key_is_the_scheme_and_the_authority() {
    assert_eq!(host_key(URL), "http://race.example:1234");
    assert_eq!(
        host_key("https://api.example.com/v1/chat/completions"),
        "https://api.example.com"
    );
    assert_eq!(
        host_key("http://192.168.1.50:1234/v1"),
        "http://192.168.1.50:1234"
    );
    assert_eq!(host_key("http://[::1]:11434/api"), "http://[::1]:11434");
}

/// A URL with no scheme or no authority is its own key.
#[test]
fn a_url_with_no_scheme_is_its_own_key() {
    assert_eq!(host_key("not a url"), "not a url");
    assert_eq!(host_key(""), "");
}

/// The userinfo is not part of the key.
///
/// A connect failure is a property of the host and the port, and a password
/// has no business in a key.
#[test]
fn the_userinfo_is_not_part_of_the_key() {
    assert_eq!(
        host_key("http://user:password@race.example:1234/v1"),
        "http://race.example:1234"
    );
}

/// Concurrent failures are all counted.
///
/// The Python's `test_host_fail_counter_has_no_lost_updates`
/// (`tests/test_llm_core_concurrency.py:44`): the unguarded `get()` + `1` +
/// `set()` loses every update but one, so the lock has to serialise the
/// read-modify-write.
#[test]
fn concurrent_failures_are_all_counted() {
    let fixture = std::sync::Arc::new(Fixture::new());
    let threads = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(threads));

    let mut handles = Vec::new();
    for _ in 0..threads {
        let fixture = std::sync::Arc::clone(&fixture);
        let barrier = std::sync::Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            fixture.cooldown.mark_host_dead(URL);
        }));
    }
    for handle in handles {
        handle.join().expect("the failing thread finished");
    }

    assert_eq!(
        fixture.cooldown.failure_count(URL),
        u32::try_from(threads).expect("the thread count fits"),
        "no failure count may be lost"
    );
}

/// A transport that answers from a script.
#[derive(Debug)]
enum Outcome {
    /// The provider answered.
    Answer,
    /// The request never reached the provider.
    Failed(TransportError),
}

/// A transport that answers from a script and counts its calls.
#[derive(Debug)]
struct FakeTransport {
    outcomes: Mutex<Vec<Outcome>>,
    calls: Mutex<usize>,
}

impl FakeTransport {
    /// A transport that answers with the given outcomes, in order.
    fn new(outcomes: Vec<Outcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes),
            calls: Mutex::new(0),
        }
    }

    /// How many times the transport was called.
    fn calls(&self) -> usize {
        match self.calls.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }
}

impl LlmTransport for FakeTransport {
    fn post(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
        _body: &RequestBody,
        _timeout: Duration,
    ) -> Result<LlmResponse, TransportError> {
        match self.calls.lock() {
            Ok(mut guard) => *guard += 1,
            Err(poisoned) => *poisoned.into_inner() += 1,
        }
        let mut outcomes = match self.outcomes.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        match outcomes.remove(0) {
            Outcome::Answer => Ok(LlmResponse::new(
                200,
                json!({"choices": [{"message": {"content": "hello"}}]}).to_string(),
            )),
            Outcome::Failed(kind) => Err(kind),
        }
    }
}

/// A backoff that records the delay instead of waiting for it.
#[derive(Debug, Default)]
struct RecordingBackoff {
    delays: Mutex<Vec<Duration>>,
}

impl Backoff for RecordingBackoff {
    fn wait(&self, delay: Duration) {
        match self.delays.lock() {
            Ok(mut guard) => guard.push(delay),
            Err(poisoned) => poisoned.into_inner().push(delay),
        }
    }
}

/// The request the call-layer tests make.
fn request() -> LlmRequest {
    LlmRequest::new(
        "openai",
        "http://race.example:1234/v1",
        "same-model",
        vec![json!({"role": "user", "content": "hi"})],
    )
}

/// A dead host fails the call with HTTP 503, and nothing is sent.
///
/// The Python's `if _is_host_dead(target_url): raise HTTPException(503, ...)`
/// (`src/llm_core.py:2403`).
#[test]
fn a_dead_host_fails_the_call_without_sending_anything() {
    let fixture = Fixture::new();
    fixture
        .cooldown
        .mark_host_dead("http://race.example:1234/v1/chat/completions");
    fixture
        .cooldown
        .mark_host_dead("http://race.example:1234/v1/chat/completions");
    assert!(
        fixture
            .cooldown
            .is_host_dead("http://race.example:1234/v1/chat/completions")
    );

    let transport = FakeTransport::new(vec![Outcome::Answer]);
    let backoff = RecordingBackoff::default();
    let context = CallContext {
        cooldown: Some(&fixture.cooldown),
        backoff: Some(&backoff),
        ..CallContext::default()
    };

    let result = llm_call_with(&transport, &request(), &context);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Connect
        }),
        "{result:?}"
    );
    assert_eq!(transport.calls(), 0, "nothing was sent");
}

/// The second connect failure cools the host and stops the retry.
///
/// The Python's `if _cooled or attempt >= max_retries: raise HTTPException(503)`
/// (`src/llm_core.py:2484`): the second consecutive failure ends the call, so
/// there is no third attempt.
#[test]
fn the_second_connect_failure_cools_the_host_and_stops_the_retry() {
    let fixture = Fixture::new();
    let transport = FakeTransport::new(vec![
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::Connect),
        Outcome::Answer,
    ]);
    let backoff = RecordingBackoff::default();
    let context = CallContext {
        cooldown: Some(&fixture.cooldown),
        backoff: Some(&backoff),
        ..CallContext::default()
    };

    let result = llm_call_with(&transport, &request(), &context);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Connect
        }),
        "{result:?}"
    );
    assert_eq!(
        transport.calls(),
        2,
        "the call stopped at the second failure"
    );
    assert_eq!(
        fixture
            .cooldown
            .failure_count("http://race.example:1234/v1/chat/completions"),
        2
    );
    assert!(
        fixture
            .cooldown
            .is_host_dead("http://race.example:1234/v1/chat/completions")
    );
}

/// A successful call clears the host's failure count.
#[test]
fn a_successful_call_clears_the_failure_count() {
    let fixture = Fixture::new();
    fixture
        .cooldown
        .mark_host_dead("http://race.example:1234/v1/chat/completions");

    let transport = FakeTransport::new(vec![Outcome::Answer]);
    let backoff = RecordingBackoff::default();
    let context = CallContext {
        cooldown: Some(&fixture.cooldown),
        backoff: Some(&backoff),
        ..CallContext::default()
    };

    let result = llm_call_with(&transport, &request(), &context);

    assert_eq!(result.as_deref(), Ok("hello"), "{result:?}");
    assert_eq!(
        fixture
            .cooldown
            .failure_count("http://race.example:1234/v1/chat/completions"),
        0,
        "a success resets the counter"
    );
}

/// A call with no cooldown behaves as it did before.
///
/// The transport failure is retried until the attempts run out, and the
/// cooldown's absence must not change that.
#[test]
fn a_call_without_a_cooldown_retries_until_the_attempts_run_out() {
    let transport = FakeTransport::new(vec![
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::Connect),
    ]);
    let backoff = RecordingBackoff::default();
    let context = CallContext {
        backoff: Some(&backoff),
        ..CallContext::default()
    };

    let result = llm_call_with(&transport, &request(), &context);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Connect
        }),
        "{result:?}"
    );
    assert_eq!(transport.calls(), 3, "three attempts in total");
}
