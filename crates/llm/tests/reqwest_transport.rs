//! The real transport: HTTP over `reqwest`'s blocking client.
//!
//! The tests talk to a server this file starts on the loopback interface, so
//! there is no external network, no provider and no credential in play. What
//! they pin is the contract the call layer depends on:
//!
//! * the provider's status and body come back untouched,
//! * the headers and the body go out as they were given,
//! * the deadline is the caller's own, not the client's,
//! * a redirect is answered, not followed,
//! * and a failure is reported as one of the [`TransportError`] variants the
//!   retry policy is keyed on.

#![expect(
    clippy::expect_used,
    reason = "test helper: the loopback listener and the request stream are there"
)]

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use {
    odysseus_llm::llm_call::{
        Backoff, DEFAULT_CONNECT_TIMEOUT, DEFAULT_TIMEOUT, LlmError, LlmRequest, LlmTransport,
        RETRY_DELAY, RequestBody, ReqwestTransport, TransportError, connect_timeout,
        is_connect_failure, llm_call_with_backoff,
    },
    serde_json::{Value, json},
};

/// One request the test server received.
#[derive(Clone, Debug)]
struct Received {
    /// The request line, such as `POST /chat/completions HTTP/1.1`.
    line: String,
    /// The header names and values, as they arrived.
    headers: Vec<(String, String)>,
    /// The request body.
    body: String,
}

impl Received {
    /// The value of a header, matched without regard to case.
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// What the test server answers.
#[derive(Clone)]
enum Reply {
    /// The same answer for every request.
    Always(String),
    /// One answer per request, in order; the last one repeats.
    Sequence(Vec<String>),
    /// Take the request and never answer it.
    Silence,
    /// Take the request and hang up without answering it.
    Hangup,
}

/// A local HTTP server the transport can talk to.
struct TestServer {
    /// The server's base URL, without a path.
    base_url: String,
    /// The requests the server received, in order.
    received: Arc<Mutex<Vec<Received>>>,
    /// The thread the server runs on.
    ///
    /// The server blocks on `accept()` until the process exits; the handle is
    /// kept so the thread is not detached twice.
    _worker: JoinHandle<()>,
}

impl TestServer {
    /// Starts a server on the loopback interface.
    fn start(reply: Reply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("the loopback interface is free");
        let port = listener
            .local_addr()
            .expect("the listener has an address")
            .port();
        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);

        let worker = std::thread::spawn(move || {
            let mut served = 0usize;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else {
                    break;
                };
                match read_request(&stream) {
                    Ok(request) => {
                        let mut guard = match sink.lock() {
                            Ok(guard) => guard,
                            Err(poisoned) => poisoned.into_inner(),
                        };
                        guard.push(request);
                    }
                    // The client went away mid-request. There is nothing to
                    // answer and nothing to record, so the next connection is
                    // served instead.
                    Err(_) => continue,
                }
                if let Some(answer) = answer_for(&reply, served) {
                    served += 1;
                    let _ = stream.write_all(answer.as_bytes());
                    let _ = stream.flush();
                } else if matches!(reply, Reply::Hangup) {
                    // Hang up without answering: the client sees a broken
                    // connection, not a timeout.
                    drop(stream);
                } else {
                    // Hold the connection open without answering: the client
                    // has to time out on its own.
                    let mut buffer = [0u8; 256];
                    loop {
                        match stream.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                    }
                }
            }
        });

        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            received,
            _worker: worker,
        }
    }

    /// The requests the server received.
    fn requests(&self) -> Vec<Received> {
        match self.received.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// How many requests the server received.
    fn request_count(&self) -> usize {
        self.requests().len()
    }
}

/// Reads one HTTP request off a connection.
fn read_request(stream: &TcpStream) -> std::io::Result<Received> {
    let mut reader = BufReader::new(stream);

    let mut line = String::new();
    reader.read_line(&mut line)?;

    let mut headers = Vec::new();
    let mut length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            let name = name.trim().to_owned();
            let value = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }

    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;

    Ok(Received {
        line: line.trim_end().to_owned(),
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

/// The answer the server gives for the n-th request.
fn answer_for(reply: &Reply, served: usize) -> Option<String> {
    match reply {
        Reply::Always(answer) => Some(answer.clone()),
        Reply::Sequence(answers) => answers.get(served).or_else(|| answers.last()).cloned(),
        Reply::Silence | Reply::Hangup => None,
    }
}

/// An HTTP response, as the bytes that go on the wire.
fn response(status: u16, reason: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}",
        length = body.len(),
    )
}

/// A URL whose port nothing listens on.
fn closed_port_url() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("the loopback interface is free");
    let port = listener
        .local_addr()
        .expect("the listener has an address")
        .port();
    drop(listener);
    format!("http://127.0.0.1:{port}")
}

/// A backoff that records the delay instead of waiting for it.
#[derive(Debug, Default)]
struct RecordingBackoff {
    delays: Mutex<Vec<Duration>>,
}

impl RecordingBackoff {
    /// The delays the call asked for.
    fn delays(&self) -> Vec<Duration> {
        match self.delays.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl Backoff for RecordingBackoff {
    fn wait(&self, delay: Duration) {
        match self.delays.lock() {
            Ok(mut guard) => guard.push(delay),
            Err(poisoned) => poisoned.into_inner().push(delay),
        }
    }
}

/// The connect budget comes from the environment variable, as the Python's
/// does.
///
/// Ports `float(os.getenv('LLM_CONNECT_TIMEOUT', '10') or '10')`
/// (`src/llm_core.py:157`).
#[test]
fn the_connect_budget_comes_from_the_environment() {
    assert_eq!(connect_timeout(None), DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(connect_timeout(Some("")), DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(connect_timeout(Some("   ")), DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(
        connect_timeout(Some("not a number")),
        DEFAULT_CONNECT_TIMEOUT,
        "a value the Python would raise on falls back to the default"
    );
    assert_eq!(connect_timeout(Some("-1")), DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(connect_timeout(Some("0")), DEFAULT_CONNECT_TIMEOUT);
    assert_eq!(connect_timeout(Some("4.5")), Duration::from_millis(4500));
    assert_eq!(connect_timeout(Some(" 12 ")), Duration::from_secs(12));
}

/// The connect budget is shorter than the read budget.
///
/// That is what keeps the host cooldown honest: a connect that runs out is a
/// connect failure, which cools the host down, and it has to arrive while
/// the caller is still waiting for the read budget to run out.
#[test]
fn the_connect_budget_is_shorter_than_the_read_budget() {
    assert!(
        DEFAULT_CONNECT_TIMEOUT < DEFAULT_TIMEOUT,
        "the connect budget is {DEFAULT_CONNECT_TIMEOUT:?} and the read budget is {DEFAULT_TIMEOUT:?}",
    );
}

/// The transport has to be usable wherever the trait is.
fn assert_transport<T: LlmTransport>() {}

/// The transport is a transport.
#[test]
fn the_transport_is_a_transport() {
    assert_transport::<ReqwestTransport>();
}

/// A provider's answer comes back with its status and its body.
#[test]
fn a_successful_post_returns_the_status_and_the_body() {
    let body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
    let server = TestServer::start(Reply::Always(response(200, "OK", body)));
    let transport = ReqwestTransport::new().expect("the transport builds");

    let answer = transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({"model": "gpt-4o"})),
            Duration::from_secs(5),
        )
        .expect("the provider answered");

    assert_eq!(answer.status, 200);
    assert_eq!(answer.body, body);
}

/// The headers and the body go out as they were given.
#[test]
fn the_request_carries_the_headers_and_the_body() {
    let server = TestServer::start(Reply::Always(response(200, "OK", "{}")));
    let transport = ReqwestTransport::new().expect("the transport builds");

    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_owned(),
        "Bearer sk-secret-value".to_owned(),
    );
    headers.insert("Content-Type".to_owned(), "application/json".to_owned());

    transport
        .post(
            &server.base_url,
            &headers,
            &RequestBody::new(json!({"model": "gpt-4o", "messages": []})),
            Duration::from_secs(5),
        )
        .expect("the provider answered");

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let request = &requests[0];
    assert!(
        request.line.starts_with("POST "),
        "the request must be a POST: {}",
        request.line
    );
    assert_eq!(
        request.header("authorization"),
        Some("Bearer sk-secret-value"),
        "{request:?}"
    );
    assert_eq!(
        request.header("content-type"),
        Some("application/json"),
        "{request:?}"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&request.body).expect("the body is JSON"),
        json!({"model": "gpt-4o", "messages": []}),
        "{request:?}"
    );
}

/// A body with no content type of its own still gets one.
///
/// `httpx.post(json=...)` sets it, so a transport that speaks JSON must too.
#[test]
fn a_json_body_gets_a_content_type() {
    let server = TestServer::start(Reply::Always(response(200, "OK", "{}")));
    let transport = ReqwestTransport::new().expect("the transport builds");

    transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({"model": "gpt-4o"})),
            Duration::from_secs(5),
        )
        .expect("the provider answered");

    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].header("content-type"),
        Some("application/json"),
        "{requests:?}"
    );
}

/// The transport reports the provider's status; it does not decide it.
#[test]
fn a_provider_error_status_is_reported_as_it_is() {
    let server = TestServer::start(Reply::Always(response(
        400,
        "Bad Request",
        r#"{"error":{"message":"nope"}}"#,
    )));
    let transport = ReqwestTransport::new().expect("the transport builds");

    let answer = transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({"model": "gpt-4o"})),
            Duration::from_secs(5),
        )
        .expect("the provider answered");

    assert_eq!(answer.status, 400);
    assert_eq!(answer.body, r#"{"error":{"message":"nope"}}"#);
}

/// A redirect is answered, not followed.
///
/// `httpx` does not follow a redirect unless it is told to, and a followed
/// redirect would replay the credential to a host the operator never chose.
#[test]
fn a_redirect_is_not_followed() {
    let server = TestServer::start(Reply::Always(response(302, "Found", "{}")));
    let transport = ReqwestTransport::new().expect("the transport builds");

    let answer = transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({"model": "gpt-4o"})),
            Duration::from_secs(5),
        )
        .expect("the provider answered");

    assert_eq!(answer.status, 302, "the redirect must not be followed");
    assert_eq!(server.request_count(), 1, "only one request may go out");
}

/// The call layer retries a `503` through the real transport.
#[test]
fn the_call_layer_retries_a_503_through_the_real_transport() {
    let server = TestServer::start(Reply::Sequence(vec![
        response(
            503,
            "Service Unavailable",
            r#"{"error":{"message":"busy"}}"#,
        ),
        response(
            200,
            "OK",
            r#"{"choices":[{"message":{"content":"hello there"}}]}"#,
        ),
    ]));
    let transport = ReqwestTransport::new().expect("the transport builds");
    let backoff = RecordingBackoff::default();

    let request = LlmRequest::new(
        "openai",
        &server.base_url,
        "gpt-4o",
        vec![json!({"role": "user", "content": "hi"})],
    );
    let answer =
        llm_call_with_backoff(&transport, &request, &backoff).expect("the second attempt answered");

    assert_eq!(answer, "hello there");
    assert_eq!(server.request_count(), 2, "the 503 must be retried once");
    assert_eq!(backoff.delays(), vec![RETRY_DELAY]);
}

/// The call layer does not retry a `400` through the real transport.
#[test]
fn a_400_is_not_retried_through_the_real_transport() {
    let server = TestServer::start(Reply::Always(response(
        400,
        "Bad Request",
        r#"{"error":{"message":"bad request"}}"#,
    )));
    let transport = ReqwestTransport::new().expect("the transport builds");
    let backoff = RecordingBackoff::default();

    let request = LlmRequest::new(
        "openai",
        &server.base_url,
        "gpt-4o",
        vec![json!({"role": "user", "content": "hi"})],
    );
    let error = llm_call_with_backoff(&transport, &request, &backoff)
        .expect_err("the provider rejected the request");

    assert_eq!(
        error,
        LlmError::Provider {
            status: 400,
            detail: "bad request".to_owned(),
        }
    );
    assert_eq!(server.request_count(), 1, "a 400 must not be retried");
    assert_eq!(backoff.delays().len(), 0, "a 400 must not wait");
}

/// A refused connection is a connect failure.
///
/// It is the one failure that cools the host down, so the mapping matters.
#[test]
fn a_refused_connection_is_a_connect_failure() {
    let transport = ReqwestTransport::new().expect("the transport builds");

    let error = transport
        .post(
            &closed_port_url(),
            &BTreeMap::new(),
            &RequestBody::new(json!({})),
            Duration::from_secs(5),
        )
        .expect_err("nothing listens on that port");

    assert_eq!(error, TransportError::Connect, "the failure was {error:?}");
    assert!(is_connect_failure(error), "the host must be cooled down");
    assert!(error.is_retriable(), "a connect failure is transient");
}

/// A URL that cannot be parsed is a request failure, and is not retried.
///
/// `httpx.InvalidURL` is a `RequestError`, and the Python does not retry a
/// bare `RequestError`.
#[test]
fn a_malformed_url_is_a_request_failure() {
    let transport = ReqwestTransport::new().expect("the transport builds");

    let error = transport
        .post(
            "not a url",
            &BTreeMap::new(),
            &RequestBody::new(json!({})),
            Duration::from_secs(5),
        )
        .expect_err("the URL is malformed");

    assert_eq!(error, TransportError::Request, "the failure was {error:?}");
    assert!(
        !error.is_retriable(),
        "a request that could not be configured is not transient"
    );
}

/// A connection that breaks mid-request is a network failure.
///
/// The Python's `httpx.NetworkError`: retried, and reported as HTTP 502.
#[test]
fn a_broken_connection_is_a_network_failure() {
    let server = TestServer::start(Reply::Hangup);
    let transport = ReqwestTransport::new().expect("the transport builds");

    let error = transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({})),
            Duration::from_secs(5),
        )
        .expect_err("the server hangs up without answering");

    assert_eq!(error, TransportError::Network, "the failure was {error:?}");
    assert!(error.is_retriable(), "a network failure is transient");
    assert_eq!(error.status(), 502, "the Python reports it as HTTP 502");
}

/// The caller's deadline is the deadline.
///
/// The client's own backstop is 30 seconds; a call that waited for that
/// instead of the caller's would hold the thread for half a minute.
#[test]
fn the_request_timeout_is_applied() {
    let server = TestServer::start(Reply::Silence);
    let transport = ReqwestTransport::new().expect("the transport builds");

    let started = Instant::now();
    let error = transport
        .post(
            &server.base_url,
            &BTreeMap::new(),
            &RequestBody::new(json!({})),
            Duration::from_millis(200),
        )
        .expect_err("the server never answers");
    let elapsed = started.elapsed();

    assert_eq!(
        error,
        TransportError::ReadTimeout,
        "the failure was {error:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "the call waited {elapsed:?} — the client's own deadline was used"
    );
}

/// No credential reaches a `Debug` or an error message.
#[test]
fn no_credential_reaches_a_debug_or_an_error() {
    let transport = ReqwestTransport::new().expect("the transport builds");

    let mut headers = BTreeMap::new();
    headers.insert(
        "Authorization".to_owned(),
        "Bearer sk-secret-value".to_owned(),
    );
    let body = RequestBody::new(json!({
        "messages": [{"role": "user", "content": "my bank code is 1234"}],
    }));

    assert!(!format!("{transport:?}").contains("sk-secret-value"));
    assert!(!format!("{body:?}").contains("1234"));

    let error = transport
        .post("not a url", &headers, &body, Duration::from_secs(5))
        .expect_err("the URL is malformed");
    assert!(!format!("{error:?}").contains("sk-secret-value"));
    assert!(!error.message().contains("sk-secret-value"));
}
