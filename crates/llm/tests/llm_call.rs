//! The call layer: the retry wrapper, and the request that goes on the wire.
//!
//! Ports the retry behaviour of Python's `llm_call_async`
//! (`src/llm_core.py:2262`), whose loop is the specification for what is
//! retried and what is not.
//!
//! No network, no clock, no database: the transport is a fake that scripts
//! its answers, and the backoff records the delay instead of waiting for it.

use std::{collections::BTreeMap, sync::Mutex, time::Duration};

use serde_json::{Value, json};

use odysseus_llm::llm_call::{
    Backoff, LlmError, LlmRequest, LlmResponse, LlmTransport, RequestBody, TransportError,
    UnavailableTransport, llm_call_with_backoff, normalize_anthropic_url, normalize_ollama_url,
    normalize_openai_chat_url,
};

/// What the fake transport answers with.
#[derive(Debug, Clone)]
enum Outcome {
    /// The provider answered with this status and body.
    Answer(u16, String),
    /// The request never reached the provider.
    Failed(TransportError),
}

/// A request the fake transport received.
#[derive(Debug, Clone)]
struct Recorded {
    url: String,
    headers: BTreeMap<String, String>,
    body: Value,
    timeout: Duration,
}

/// A transport that answers from a script and records what it was asked.
#[derive(Debug)]
struct FakeTransport {
    outcomes: Mutex<Vec<Outcome>>,
    requests: Mutex<Vec<Recorded>>,
}

impl FakeTransport {
    /// A transport that answers with the given outcomes, in order.
    fn new(outcomes: Vec<Outcome>) -> Self {
        Self {
            outcomes: Mutex::new(outcomes),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// The requests the transport received.
    fn requests(&self) -> Vec<Recorded> {
        match self.requests.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// How many times the transport was called.
    fn attempts(&self) -> usize {
        self.requests().len()
    }
}

impl LlmTransport for FakeTransport {
    fn post(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: &RequestBody,
        timeout: Duration,
    ) -> Result<LlmResponse, TransportError> {
        match self.requests.lock() {
            Ok(mut guard) => guard.push(Recorded {
                url: url.to_owned(),
                headers: headers.clone(),
                body: body.as_value().clone(),
                timeout,
            }),
            Err(poisoned) => poisoned.into_inner().push(Recorded {
                url: url.to_owned(),
                headers: headers.clone(),
                body: body.as_value().clone(),
                timeout,
            }),
        }

        let mut outcomes = match self.outcomes.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if outcomes.is_empty() {
            // The script ran out. A request that cannot be configured is not
            // retried, so the call stops here rather than looping.
            return Err(TransportError::Request);
        }
        let outcome = outcomes.remove(0);

        match outcome {
            Outcome::Answer(status, body) => Ok(LlmResponse::new(status, body)),
            Outcome::Failed(kind) => Err(kind),
        }
    }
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

/// The answer a provider gives when it is happy.
fn answer() -> Outcome {
    Outcome::Answer(
        200,
        json!({"choices": [{"message": {"content": "hello there"}}]}).to_string(),
    )
}

/// The request every case starts from.
fn request() -> LlmRequest {
    let mut request = LlmRequest::new(
        "openai",
        "https://api.openai.com/v1",
        "gpt-4o",
        vec![json!({"role": "user", "content": "hi"})],
    );
    request.temperature = Some(0.7);
    request.max_tokens = Some(512);
    request
}

/// A rate-limited answer.
fn rate_limited() -> Outcome {
    Outcome::Answer(429, json!({"error": {"message": "slow down"}}).to_string())
}

/// A rejected request.
fn bad_request() -> Outcome {
    Outcome::Answer(400, json!({"error": {"message": "bad model"}}).to_string())
}

/// A rate-limited request is retried, and the third attempt's answer is used.
#[test]
fn a_rate_limited_request_is_retried() {
    let transport = FakeTransport::new(vec![rate_limited(), rate_limited(), answer()]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(result.as_deref(), Ok("hello there"), "{result:?}");
    assert_eq!(
        transport.attempts(),
        3,
        "the call must be attempted three times"
    );
}

/// A rejected request is not retried.
///
/// The Python's retry clause is `status_code in (429, 502, 503, 504)`
/// (`llm_core.py:2423`). A 400 is the provider saying the request is wrong;
/// sending it again would only waste the provider's time.
#[test]
fn a_rejected_request_is_not_retried() {
    let transport = FakeTransport::new(vec![bad_request(), answer()]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Provider {
            status: 400,
            detail: "bad model".to_owned(),
        }),
        "{result:?}"
    );
    assert_eq!(transport.attempts(), 1, "a 400 must not be retried");
    assert_eq!(backoff.delays().len(), 0, "a 400 must not wait");
}

/// A 500 is not retried either.
///
/// The Python's list is `429, 502, 503, 504` — a plain 500 is not in it, and
/// the port must not widen the list.
#[test]
fn a_plain_server_error_is_not_retried() {
    let transport = FakeTransport::new(vec![Outcome::Answer(500, "boom".to_owned()), answer()]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Provider {
            status: 500,
            detail: "boom".to_owned(),
        }),
        "{result:?}"
    );
    assert_eq!(transport.attempts(), 1, "a 500 must not be retried");
}

/// The retry stops after three attempts.
///
/// `LLMConfig.MAX_RETRIES` is 3 and the Python's loop is
/// `while attempt < max_retries`, so three is the total number of attempts.
#[test]
fn the_retry_stops_after_three_attempts() {
    let transport = FakeTransport::new(vec![
        Outcome::Answer(503, "unavailable".to_owned()),
        Outcome::Answer(503, "unavailable".to_owned()),
        Outcome::Answer(503, "unavailable".to_owned()),
        answer(),
    ]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Provider {
            status: 503,
            detail: "unavailable".to_owned(),
        }),
        "{result:?}"
    );
    assert_eq!(
        transport.attempts(),
        3,
        "the call must stop at three attempts"
    );
}

/// The backoff is the Python's half second.
#[test]
fn the_backoff_is_the_pythons_half_second() {
    let transport = FakeTransport::new(vec![
        rate_limited(),
        rate_limited(),
        Outcome::Answer(503, "unavailable".to_owned()),
    ]);
    let backoff = RecordingBackoff::default();

    let _ = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(backoff.delays(), vec![Duration::from_millis(500); 2]);
}

/// A connect failure is retried.
///
/// The Python retries a connect error until the attempts run out, and then
/// reports HTTP 503.
#[test]
fn a_connect_failure_is_retried() {
    let transport = FakeTransport::new(vec![
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::ConnectTimeout),
        answer(),
    ]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(result.as_deref(), Ok("hello there"), "{result:?}");
    assert_eq!(transport.attempts(), 3);
}

/// A connect failure that never clears is reported as a 503.
#[test]
fn a_connect_failure_that_never_clears_is_a_503() {
    let transport = FakeTransport::new(vec![
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::Connect),
        Outcome::Failed(TransportError::Connect),
    ]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Connect
        }),
        "{result:?}"
    );
    assert_eq!(transport.attempts(), 3);
    assert_eq!(result.err().map(|error| error.status()), Some(503));
}

/// A request that cannot be configured is not retried.
///
/// The Python's `except httpx.RequestError` clause is the last one and does
/// not retry: a malformed request stays malformed.
#[test]
fn a_request_that_cannot_be_configured_is_not_retried() {
    let transport = FakeTransport::new(vec![Outcome::Failed(TransportError::Request), answer()]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Request
        }),
        "{result:?}"
    );
    assert_eq!(transport.attempts(), 1, "a bad request must not be retried");
}

/// The request the transport receives carries the consolidated conversation.
///
/// The system message is hoisted to index 0 — the consolidation every call
/// site performs. The two user messages stay apart, because the Python
/// sanitises *before* it consolidates, and they were not consecutive when the
/// sanitiser ran.
#[test]
fn the_request_carries_the_consolidated_messages() {
    let transport = FakeTransport::new(vec![answer()]);
    let backoff = RecordingBackoff::default();

    let mut request = request();
    request.messages = vec![
        json!({"role": "user", "content": "first"}),
        json!({"role": "system", "content": "policy"}),
        json!({"role": "user", "content": "second"}),
        json!({"role": "tool", "content": "orphan", "tool_call_id": "c1"}),
    ];

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert!(result.is_ok(), "{result:?}");
    let requests = transport.requests();
    let messages = requests[0].body["messages"].as_array().expect("messages");
    assert_eq!(
        messages,
        &vec![
            json!({"role": "system", "content": "policy"}),
            json!({"role": "user", "content": "first"}),
            json!({"role": "user", "content": "second"}),
        ],
        "the system message comes first and the orphan tool message is gone"
    );
}

/// Consecutive user messages are merged before the request goes out.
#[test]
fn consecutive_user_messages_are_merged_in_the_request() {
    let transport = FakeTransport::new(vec![answer()]);
    let backoff = RecordingBackoff::default();

    let mut request = request();
    request.messages = vec![
        json!({"role": "user", "content": "first"}),
        json!({"role": "user", "content": "second"}),
    ];

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert!(result.is_ok(), "{result:?}");
    let requests = transport.requests();
    let messages = requests[0].body["messages"].as_array().expect("messages");
    assert_eq!(
        messages,
        &vec![json!({"role": "user", "content": "first\n\nsecond"})],
    );
}

/// The transport is given the request's timeout, so a call cannot hang.
#[test]
fn the_transport_is_given_the_timeout() {
    let transport = FakeTransport::new(vec![answer()]);
    let backoff = RecordingBackoff::default();

    let mut request = request();
    request.timeout = Duration::from_secs(7);

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert!(result.is_ok(), "{result:?}");
    let requests = transport.requests();
    assert_eq!(requests[0].timeout, Duration::from_secs(7));
}

/// The Anthropic branch builds the Anthropic request.
#[test]
fn the_anthropic_branch_builds_the_anthropic_request() {
    let transport = FakeTransport::new(vec![Outcome::Answer(
        200,
        json!({"content": [{"type": "text", "text": "hi"}]}).to_string(),
    )]);
    let backoff = RecordingBackoff::default();

    let mut request = LlmRequest::new(
        "anthropic",
        "https://api.anthropic.com",
        "claude-3-5-sonnet",
        vec![json!({"role": "user", "content": "hi"})],
    );
    request
        .headers
        .insert("Authorization".to_owned(), "Bearer sk-secret".to_owned());

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert_eq!(result.as_deref(), Ok("hi"), "{result:?}");
    let requests = transport.requests();
    assert_eq!(requests[0].url, "https://api.anthropic.com/v1/messages");
    assert_eq!(
        requests[0].headers.get("x-api-key").map(String::as_str),
        Some("sk-secret"),
        "the bearer token becomes the Anthropic key: {:?}",
        requests[0].headers
    );
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(requests[0].body["model"], json!("claude-3-5-sonnet"));
    assert_eq!(requests[0].body["max_tokens"], json!(4096));
}

/// The OpenAI branch builds the OpenAI request.
#[test]
fn the_openai_branch_builds_the_openai_request() {
    let transport = FakeTransport::new(vec![answer()]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert!(result.is_ok(), "{result:?}");
    let requests = transport.requests();
    assert_eq!(
        requests[0].url,
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(requests[0].body["model"], json!("gpt-4o"));
    assert_eq!(requests[0].body["temperature"], json!(0.7));
    assert_eq!(requests[0].body["max_tokens"], json!(512));
    assert_eq!(
        requests[0].headers.get("Content-Type").map(String::as_str),
        Some("application/json")
    );
}

/// The Ollama branch builds the native Ollama request.
#[test]
fn the_ollama_branch_builds_the_ollama_request() {
    let transport = FakeTransport::new(vec![Outcome::Answer(
        200,
        json!({"message": {"content": "hi"}}).to_string(),
    )]);
    let backoff = RecordingBackoff::default();

    let mut request = LlmRequest::new(
        "ollama",
        "http://127.0.0.1:11434",
        "qwen3:14b",
        vec![json!({"role": "user", "content": "hi"})],
    );
    request.temperature = Some(0.7);

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert_eq!(result.as_deref(), Ok("hi"), "{result:?}");
    let requests = transport.requests();
    assert_eq!(requests[0].url, "http://127.0.0.1:11434/api/chat");
    assert_eq!(requests[0].body["model"], json!("qwen3:14b"));
    assert_eq!(requests[0].body["stream"], json!(false));
    assert_eq!(requests[0].body["options"]["temperature"], json!(0.7));
}

/// An error the provider put in the body of a successful answer is reported
/// with the provider's own status.
#[test]
fn an_error_in_the_body_is_reported_with_the_providers_status() {
    let transport = FakeTransport::new(vec![Outcome::Answer(
        200,
        json!({"error": {"message": "Invalid API key", "status": 401}}).to_string(),
    )]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Provider {
            status: 401,
            detail: "Invalid API key".to_owned(),
        }),
        "{result:?}"
    );
    assert_eq!(transport.attempts(), 1, "an in-body error is not retried");
}

/// The credential never reaches an error message.
///
/// A provider's error text can quote the key it rejected, and that text ends
/// up in the chat.
#[test]
fn the_credential_is_redacted_from_an_error_detail() {
    let transport = FakeTransport::new(vec![Outcome::Answer(
        401,
        json!({"error": {"message": "Incorrect API key provided: sk-secret"}}).to_string(),
    )]);
    let backoff = RecordingBackoff::default();

    let mut request = request();
    request
        .headers
        .insert("Authorization".to_owned(), "Bearer sk-secret".to_owned());

    let result = llm_call_with_backoff(&transport, &request, &backoff);

    assert_eq!(
        result,
        Err(LlmError::Provider {
            status: 401,
            detail: "Incorrect API key provided: <redacted>".to_owned(),
        }),
        "the key must not survive in the error detail"
    );
}

/// The transport that is not configured fails loudly.
#[test]
fn an_unavailable_transport_fails_loudly() {
    let transport = UnavailableTransport;
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(
        result,
        Err(LlmError::Transport {
            kind: TransportError::Request
        }),
        "{result:?}"
    );
}

/// The `ChatGPT` Subscription provider is now served through the streaming
/// Responses path (`llm_core.py:2304`): `prepare()` accepts it and
/// `parse_chatgpt_subscription_response` collects the SSE deltas. The old
/// test pinned a rejection that the T4469 fix made obsolete.
#[test]
fn the_chatgpt_subscription_provider_uses_the_responses_path() {
    let transport = FakeTransport::new(vec![answer()]);
    let backoff = RecordingBackoff::default();

    let mut request = request();
    request.provider = "chatgpt-subscription".to_owned();

    let result = llm_call_with_backoff(&transport, &request, &backoff);
    assert!(result.is_ok(), "the provider must be accepted: {result:?}");
    assert_eq!(transport.attempts(), 1, "one request on the Responses path");
}

/// The endpoints are normalised like the Python's.
///
/// `_normalize_anthropic_url` (`llm_core.py:1816`),
/// `_normalize_ollama_url` (`llm_core.py:617`) and
/// `_normalize_openai_chat_url` (`llm_core.py:623`).
#[test]
fn the_endpoints_are_normalised_like_the_pythons() {
    assert_eq!(
        normalize_anthropic_url("https://api.anthropic.com"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        normalize_anthropic_url("https://api.anthropic.com/"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        normalize_anthropic_url("https://api.anthropic.com/v1"),
        "https://api.anthropic.com/v1/messages"
    );
    assert_eq!(
        normalize_anthropic_url("https://api.anthropic.com/v1/messages"),
        "https://api.anthropic.com/v1/messages"
    );

    assert_eq!(
        normalize_ollama_url("http://127.0.0.1:11434"),
        "http://127.0.0.1:11434/api/chat"
    );
    assert_eq!(
        normalize_ollama_url("http://127.0.0.1:11434/api/chat"),
        "http://127.0.0.1:11434/api/chat"
    );
    assert_eq!(
        normalize_ollama_url("http://localhost:11434/api/tags"),
        "http://localhost:11434/api/chat"
    );
    assert_eq!(
        normalize_ollama_url("https://ollama.com"),
        "https://ollama.com/api/chat"
    );
    assert_eq!(
        normalize_ollama_url("https://ollama.com/v1"),
        "https://ollama.com/api/chat"
    );

    assert_eq!(
        normalize_openai_chat_url("https://api.openai.com/v1"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        normalize_openai_chat_url("https://api.openai.com/v1/models"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        normalize_openai_chat_url("https://api.openai.com/v1/chat/completions"),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(
        normalize_openai_chat_url("https://api.openai.com"),
        "https://api.openai.com/chat/completions"
    );
}

/// The answer the transport gives for a body.
fn answered_with(body: &Value) -> Outcome {
    Outcome::Answer(200, body.to_string())
}

/// An empty answer falls back to the provider's reasoning.
///
/// The Python's `content or msg.get("reasoning_content") or ""`
/// (`llm_core.py:2461`), pinned by
/// `tests/test_llm_core_reasoning_content_fallback.py`.
#[test]
fn an_empty_answer_falls_back_to_the_reasoning() {
    let transport = FakeTransport::new(vec![answered_with(&json!({
        "choices": [{"message": {"content": "", "reasoning_content": "I reasoned through it"}}],
    }))]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(result.as_deref(), Ok("I reasoned through it"), "{result:?}");
}

/// The answer wins over the reasoning when both are there.
#[test]
fn the_answer_wins_over_the_reasoning() {
    let transport = FakeTransport::new(vec![answered_with(&json!({
        "choices": [{"message": {"content": "Normal answer", "reasoning_content": "some reasoning"}}],
    }))]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(result.as_deref(), Ok("Normal answer"), "{result:?}");
}

/// A Mistral structured answer is normalised to a plain string.
///
/// The Python's `llm_call_async` must not hand a list back to its callers
/// (`tests/test_llm_core_async_mistral_content.py`).
#[test]
fn a_mistral_structured_answer_is_normalised_to_a_string() {
    let transport = FakeTransport::new(vec![answered_with(&json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "thinking",
                        "thinking": [{"type": "text", "text": "Let me work through this..."}],
                        "closed": true,
                    },
                    {"type": "text", "text": "The answer is 42."},
                ],
            },
        }],
    }))]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    let text = result.expect("an answer");
    assert!(text.contains("The answer is 42."), "{text}");
    assert!(text.contains("Let me work through this..."), "{text}");
}

/// A thinking-only answer is still a string.
#[test]
fn a_thinking_only_answer_is_still_a_string() {
    let transport = FakeTransport::new(vec![answered_with(&json!({
        "choices": [{
            "message": {
                "role": "assistant",
                "content": [
                    {
                        "type": "thinking",
                        "thinking": [{"type": "text", "text": "still thinking"}],
                        "closed": true,
                    },
                ],
            },
        }],
    }))]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    let text = result.expect("an answer");
    assert!(text.contains("still thinking"), "{text}");
}

/// A plain string answer passes through.
#[test]
fn a_plain_string_answer_passes_through() {
    let transport = FakeTransport::new(vec![answered_with(&json!({
        "choices": [{"message": {"role": "assistant", "content": "plain answer"}}],
    }))]);
    let backoff = RecordingBackoff::default();

    let result = llm_call_with_backoff(&transport, &request(), &backoff);

    assert_eq!(result.as_deref(), Ok("plain answer"), "{result:?}");
}
