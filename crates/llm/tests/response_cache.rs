//! The response cache: the key, the credential identity, and the store.
//!
//! Ports the cache of Python's `src/llm_core.py`:
//! `_cache_header_identity` (`:177`), `_get_cache_key` (`:196`),
//! `_get_cached_response` (`:520`), `_get_cached_response_model` (`:525`)
//! and `_set_cached_response` (`:531`).
//!
//! The specification is `tests/test_llm_core_fallback.py`: the partition test
//! (`test_response_cache_is_partitioned_by_non_secret_header_identity`, `:501`)
//! and the model-metadata round trip
//! (`test_nonstream_model_metadata_round_trips_through_response_cache`, `:785`).
//!
//! **This is a security test.** A cache keyed on a request that does not
//! include the caller's identity serves one account's reply to another. The
//! key therefore includes a credential identity, and that identity is a
//! SHA-256 digest — never the credential itself.

use std::{collections::BTreeMap, sync::Mutex, time::Duration};

use serde_json::{Value, json};

use odysseus_llm::{
    llm_call::{
        CallContext, LlmRequest, LlmResponse, LlmTransport, RequestBody, TransportError,
        llm_call_with,
    },
    response_cache::{
        CACHE_CAPACITY, CACHE_EVICTION_BATCH, CacheKey, CacheKeyParts, CachedResponse,
        ResponseCache, cache_key, credential_identity,
    },
};

/// The headers of a request that carries one credential.
fn headers_with(credential: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {credential}"));
    headers
}

/// The conversation every test in this file uses.
fn messages() -> Vec<Value> {
    vec![json!({"role": "user", "content": "same prompt"})]
}

/// The key of a request, with the Python's own fields.
fn key_for(headers: &BTreeMap<String, String>) -> CacheKey {
    cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.7),
        max_tokens: Some(4096),
        headers,
    })
}

/// A transport that answers with the account the credential belongs to, and
/// records the credential it was given.
///
/// The answer names the account, not the credential: a credential is scrubbed
/// out of an answer before it is returned or cached, so an answer that
/// repeated it would come back redacted, and the two accounts could not be
/// told apart.
#[derive(Debug, Default)]
struct ScriptedTransport {
    calls: Mutex<Vec<String>>,
}

impl ScriptedTransport {
    /// A transport that has not been called yet.
    fn new() -> Self {
        Self::default()
    }

    /// The credentials the transport was called with, in order.
    fn calls(&self) -> Vec<String> {
        match self.calls.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// The answer the provider gives for a credential.
    fn answer_for(credential: &str) -> String {
        match credential {
            "Bearer one" => "the answer for the first account".to_owned(),
            "Bearer two" => "the answer for the second account".to_owned(),
            _ => "the answer for an unknown account".to_owned(),
        }
    }
}

impl LlmTransport for ScriptedTransport {
    fn post(
        &self,
        _url: &str,
        headers: &BTreeMap<String, String>,
        _body: &RequestBody,
        _timeout: Duration,
    ) -> Result<LlmResponse, TransportError> {
        let credential = headers.get("Authorization").cloned().unwrap_or_default();
        match self.calls.lock() {
            Ok(mut guard) => guard.push(credential.clone()),
            Err(poisoned) => poisoned.into_inner().push(credential.clone()),
        }
        Ok(LlmResponse::new(
            200,
            json!({
                "model": "provider-model-alias",
                "choices": [{"message": {"content": Self::answer_for(&credential)}}],
            })
            .to_string(),
        ))
    }
}

/// A transport that answers every request with the same text, and counts the
/// requests it was given.
#[derive(Debug, Default)]
struct FixedAnswerTransport {
    answer: String,
    calls: Mutex<usize>,
}

impl FixedAnswerTransport {
    /// A transport that answers every request with `answer`.
    fn new(answer: &str) -> Self {
        Self {
            answer: answer.to_owned(),
            calls: Mutex::new(0),
        }
    }

    /// How many requests the transport was given.
    fn calls(&self) -> usize {
        match self.calls.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }
}

impl LlmTransport for FixedAnswerTransport {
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
        Ok(LlmResponse::new(
            200,
            json!({"choices": [{"message": {"content": self.answer}}]}).to_string(),
        ))
    }
}

/// A request to the same endpoint, with the same model and the same prompt,
/// under one credential.
fn request_with(credential: &str) -> LlmRequest {
    let mut request = LlmRequest::new(
        "openai",
        "https://same.example/v1",
        "same-model",
        messages(),
    );
    request.headers = headers_with(credential);
    request.temperature = Some(0.7);
    request.max_tokens = Some(4096);
    request
}

/// The credential identity is the digest the Python computes.
///
/// The expected value is `hashlib.sha256` over the canonical header list the
/// Python's `_cache_header_identity` builds:
/// `[["authorization","Bearer one"]]`.
#[test]
fn the_credential_identity_is_the_digest_the_python_computes() {
    assert_eq!(
        credential_identity(&headers_with("one")).to_hex(),
        "73038a1f65f3ca9729ff10b315c1adea6da983388c6bcb31850084b1876d5171"
    );
    assert_eq!(
        credential_identity(&headers_with("two")).to_hex(),
        "5e84f3c03a377747a417df9a7d504a68af7d45ff9a7ed1ca0918a35ccc064a3b"
    );
}

/// A request with no headers at all has the identity of the empty list.
#[test]
fn a_request_with_no_headers_has_the_empty_identity() {
    assert_eq!(
        credential_identity(&BTreeMap::new()).to_hex(),
        "4f53cda18c2baa0c0354bb5f9a3ecbe5ed12ab4d8e11ba873c2f11161202b945"
    );
}

/// The identity does not depend on the order the headers arrive in.
#[test]
fn the_identity_does_not_depend_on_the_order_of_the_headers() {
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), "Bearer one".to_owned());
    headers.insert("X-Title".to_owned(), "Odysseus".to_owned());

    let mut reversed = BTreeMap::new();
    reversed.insert("X-Title".to_owned(), "Odysseus".to_owned());
    reversed.insert("Authorization".to_owned(), "Bearer one".to_owned());

    assert_eq!(
        credential_identity(&headers),
        credential_identity(&reversed)
    );
    assert_eq!(
        credential_identity(&headers).to_hex(),
        "836ebf94a4cef51532ff0b37157fb4badb16720b690208791fcc1c78869b129a"
    );
}

/// The header *name* is compared case-insensitively; the value is not.
#[test]
fn the_header_name_is_case_insensitive_and_the_value_is_not() {
    let mut shouted = BTreeMap::new();
    shouted.insert("AUTHORIZATION".to_owned(), "Bearer one".to_owned());

    assert_eq!(
        credential_identity(&shouted),
        credential_identity(&headers_with("one"))
    );

    let mut other_value = BTreeMap::new();
    other_value.insert("Authorization".to_owned(), "Bearer ONE".to_owned());
    assert_ne!(
        credential_identity(&other_value),
        credential_identity(&headers_with("one"))
    );
}

/// The cache key is the key the Python computes.
///
/// The expected value is `hashlib.sha256` over the document
/// `_get_cache_key` builds — the same six fields, in the same sorted order,
/// with the same separators.
#[test]
fn the_cache_key_is_the_key_the_python_computes() {
    assert_eq!(
        key_for(&headers_with("one")).to_hex(),
        "ade377e789b4a5f81282a803a60c21e6af479bef54671cf2f7fdf47f081383e6"
    );
    assert_eq!(
        key_for(&headers_with("two")).to_hex(),
        "4b3219cbd830dfbcef47705fa60200cdfd2f040afd882df8f35832ce25ade9f1"
    );
    assert_eq!(
        key_for(&BTreeMap::new()).to_hex(),
        "6bbdd88ab20fa1263dbae9a08a77f75edebb5db8f51715e6e1d5ceff63de1f9b"
    );
}

/// Every field of the key changes it.
#[test]
fn every_field_of_the_key_changes_it() {
    let headers = headers_with("one");
    let base = key_for(&headers);

    let other_url = cache_key(&CacheKeyParts {
        url: "https://other.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.7),
        max_tokens: Some(4096),
        headers: &headers,
    });
    let other_model = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "other-model",
        messages: &messages(),
        temperature: Some(0.7),
        max_tokens: Some(4096),
        headers: &headers,
    });
    let other_messages = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &[json!({"role": "user", "content": "other prompt"})],
        temperature: Some(0.7),
        max_tokens: Some(4096),
        headers: &headers,
    });
    let other_temperature = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.2),
        max_tokens: Some(4096),
        headers: &headers,
    });
    let other_cap = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.7),
        max_tokens: Some(1024),
        headers: &headers,
    });

    for other in [
        other_url,
        other_model,
        other_messages,
        other_temperature,
        other_cap,
    ] {
        assert_ne!(base, other);
    }
}

/// An unset temperature is not the same as a temperature of zero.
#[test]
fn an_unset_temperature_is_not_a_temperature_of_zero() {
    let headers = headers_with("one");
    let unset = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: None,
        max_tokens: Some(4096),
        headers: &headers,
    });
    let zero = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.0),
        max_tokens: Some(4096),
        headers: &headers,
    });
    assert_ne!(unset, zero);
}

/// The raw credential is nowhere in the key.
///
/// The Python's own test asserts `"Bearer one" not in key`
/// (`tests/test_llm_core_fallback.py:551`); this asserts the same for a
/// credential that looks like a real one, and for the `Debug` output as well.
#[test]
fn the_raw_credential_is_nowhere_in_the_key() {
    let secret = "sk-live-0123456789abcdef";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {secret}"));

    let key = key_for(&headers);

    assert!(!key.to_hex().contains(secret), "the key is a digest");
    assert!(!format!("{key:?}").contains(secret), "the key is a digest");
    assert!(
        !key.credential().to_hex().contains(secret),
        "the credential identity is a digest"
    );
}

/// The raw credential is nowhere in the cache's state.
///
/// The only credential-derived material the cache holds is the digest: the
/// key is a digest, the entry records the credential *identity* it belongs
/// to, and the `Debug` output redacts the reply.
#[test]
fn the_raw_credential_is_nowhere_in_the_cache_state() {
    let secret = "sk-live-0123456789abcdef";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {secret}"));

    let key = key_for(&headers);
    let cache = ResponseCache::new();
    cache.set(&key, "the answer", None);

    assert!(!format!("{cache:?}").contains(secret), "the cache");

    let entry = cache.get(&key);
    assert!(!format!("{entry:?}").contains(secret), "the entry");
    let stored = entry.as_ref().map(|entry| entry.text().to_owned());
    assert_eq!(stored.as_deref(), Some("the answer"));
    assert!(
        !stored.is_some_and(|stored| stored.contains(secret)),
        "the stored reply carries no credential"
    );
    assert!(
        entry.is_some_and(|entry| entry.credential() == key.credential()),
        "the entry records the credential identity it belongs to"
    );
}

/// The cache cannot serve one account's reply under another's route.
///
/// The specification is the Python's
/// `test_response_cache_is_partitioned_by_non_secret_header_identity`
/// (`tests/test_llm_core_fallback.py:501`): the same URL, the same model and
/// the same prompt reach two configured accounts, and the second one must not
/// be given the first one's answer.
#[test]
fn the_response_cache_cannot_serve_one_accounts_reply_under_anothers_route() {
    let transport = ScriptedTransport::new();
    let cache = ResponseCache::new();
    let context = CallContext {
        cache: Some(&cache),
        ..CallContext::default()
    };

    let first = llm_call_with(&transport, &request_with("one"), &context);
    let second = llm_call_with(&transport, &request_with("two"), &context);
    let first_again = llm_call_with(&transport, &request_with("one"), &context);

    assert_eq!(
        first.as_deref(),
        Ok("the answer for the first account"),
        "{first:?}"
    );
    assert_eq!(
        second.as_deref(),
        Ok("the answer for the second account"),
        "{second:?}"
    );
    assert_eq!(
        first_again.as_deref(),
        Ok("the answer for the first account"),
        "{first_again:?}"
    );

    // The two credentials produced two requests: the second one was not
    // answered out of the first one's cache entry.
    assert_eq!(
        transport.calls(),
        vec!["Bearer one".to_owned(), "Bearer two".to_owned()],
        "a second credential must not be answered from the first one's entry"
    );

    // And the first credential was answered from the cache: no third request.
    assert_eq!(transport.calls().len(), 2, "the same credential hits");
    assert_eq!(cache.len(), 2, "one entry per credential");
}

/// A provider that quotes the key back does not get it into the cache.
///
/// The answer is scrubbed of the credential before it is returned and before
/// it is stored, so a cached reply cannot carry the key into the next
/// caller's session — and into whichever log line prints it.
#[test]
fn a_provider_that_quotes_the_key_does_not_get_it_into_the_cache() {
    let secret = "sk-live-0123456789abcdef";
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {secret}"));

    let transport = FixedAnswerTransport::new(&format!("your key is {secret}"));
    let cache = ResponseCache::new();
    let context = CallContext {
        cache: Some(&cache),
        ..CallContext::default()
    };

    let mut request = request_with("one");
    request.headers = headers;

    let answer = llm_call_with(&transport, &request, &context);

    assert_eq!(
        answer.as_deref(),
        Ok("your key is <redacted>"),
        "{answer:?}"
    );

    let key = cache_key(&CacheKeyParts {
        url: "https://same.example/v1",
        model: "same-model",
        messages: &messages(),
        temperature: Some(0.7),
        max_tokens: Some(4096),
        headers: &request.headers,
    });
    let entry = cache.get(&key);
    let text = entry.as_ref().map(|entry| entry.text().to_owned());
    assert_eq!(text.as_deref(), Some("your key is <redacted>"));
    assert!(!format!("{entry:?}").contains(secret));
}

/// The model the provider reported round-trips through the cache.
///
/// The specification is the Python's
/// `test_nonstream_model_metadata_round_trips_through_response_cache`
/// (`tests/test_llm_core_fallback.py:785`).
#[test]
fn the_model_metadata_round_trips_through_the_cache() {
    let transport = ScriptedTransport::new();
    let cache = ResponseCache::new();
    let context = CallContext {
        cache: Some(&cache),
        ..CallContext::default()
    };

    let request = request_with("one");
    let first = llm_call_with(&transport, &request, &context);
    let second = llm_call_with(&transport, &request, &context);

    assert_eq!(
        first.as_deref(),
        Ok("the answer for the first account"),
        "{first:?}"
    );
    assert_eq!(
        second.as_deref(),
        Ok("the answer for the first account"),
        "{second:?}"
    );
    assert_eq!(
        transport.calls().len(),
        1,
        "the second call is answered from the cache"
    );

    let key = key_for(&request.headers);
    let entry = cache.get(&key);
    assert_eq!(
        entry.as_ref().and_then(|entry| entry.model()),
        Some("provider-model-alias"),
        "the provider's own model id is kept with the reply"
    );
}

/// An empty reply is a miss, not a hit.
///
/// The Python's `if cached_response:` (`src/llm_core.py:2298`) treats an
/// empty string as no reply at all.
#[test]
fn an_empty_reply_is_a_miss() {
    let transport = FixedAnswerTransport::new("");
    let cache = ResponseCache::new();
    let context = CallContext {
        cache: Some(&cache),
        ..CallContext::default()
    };

    let request = request_with("one");
    let _ = llm_call_with(&transport, &request, &context);
    let _ = llm_call_with(&transport, &request, &context);

    assert_eq!(
        transport.calls(),
        2,
        "an empty reply is cached, but it is not a hit"
    );
}

/// The cache evicts the oldest entries once it is full.
///
/// The Python's `_set_cached_response` (`src/llm_core.py:538`) drops the
/// oldest 64 entries once the cache holds more than 128 — the check runs
/// *before* the insert, so the cache only starts evicting on the entry after
/// the cap is crossed.
#[test]
fn the_cache_evicts_the_oldest_entries_once_it_is_full() {
    let cache = ResponseCache::new();
    let headers = headers_with("one");

    let key_for_prompt = |prompt: &str| {
        cache_key(&CacheKeyParts {
            url: "https://same.example/v1",
            model: "same-model",
            messages: &[json!({"role": "user", "content": prompt})],
            temperature: Some(0.7),
            max_tokens: Some(4096),
            headers: &headers,
        })
    };

    // One more than the cap, and then one more: the last insert is the one
    // that finds the cache over the cap.
    for index in 0..=CACHE_CAPACITY + 1 {
        cache.set(
            &key_for_prompt(&format!("prompt {index}")),
            "an answer",
            None,
        );
    }

    assert_eq!(
        cache.len(),
        CACHE_CAPACITY + 1 - CACHE_EVICTION_BATCH + 1,
        "the oldest batch was dropped and the newest entry kept"
    );
    assert!(
        cache.get(&key_for_prompt("prompt 0")).is_none(),
        "the oldest entry was evicted"
    );
    assert!(
        cache
            .get(&key_for_prompt(&format!("prompt {}", CACHE_CAPACITY + 1)))
            .is_some(),
        "the newest entry is still there"
    );
    assert_eq!(CACHE_EVICTION_BATCH, 64, "the Python's batch size");
}

/// The cached types stay small.
///
/// `AGENTS.md` §11: a new stored or cached type gets a layout test, so that
/// silent growth is caught rather than discovered in a memory profile.
///
/// The entry holds a 32-byte credential digest, a `Box<str>` for the reply and
/// a `Box<str>` for the model — the reply's bytes are borrowed from the
/// allocator once, never copied into a `Vec` that keeps a capacity field.
#[test]
fn the_cached_types_stay_small() {
    assert!(
        size_of::<CachedResponse>() <= 64,
        "the cached entry grew: {} bytes",
        size_of::<CachedResponse>()
    );
    assert!(
        size_of::<CacheKey>() <= 64,
        "the cache key grew: {} bytes",
        size_of::<CacheKey>()
    );
}

/// The cache is safe under concurrency.
///
/// The Python's two module-level dicts are mutated from `FastAPI`'s threadpool
/// and from the event loop at the same time (issue #659).
#[test]
fn the_cache_is_safe_under_concurrency() {
    let cache = std::sync::Arc::new(ResponseCache::new());
    let headers = headers_with("one");

    let mut handles = Vec::new();
    for index in 0..8 {
        let cache = std::sync::Arc::clone(&cache);
        let headers = headers.clone();
        handles.push(std::thread::spawn(move || {
            for round in 0..32 {
                let key = cache_key(&CacheKeyParts {
                    url: "https://same.example/v1",
                    model: "same-model",
                    messages: &[
                        json!({"role": "user", "content": format!("prompt {index}")}),
                        json!({"role": "user", "content": format!("round {round}")}),
                    ],
                    temperature: Some(0.7),
                    max_tokens: Some(4096),
                    headers: &headers,
                });
                cache.set(&key, "an answer", None);
                let _ = cache.get(&key);
            }
        }));
    }
    for handle in handles {
        handle.join().expect("the writer thread finished");
    }

    assert!(!cache.is_empty(), "the writers stored their replies");
}
