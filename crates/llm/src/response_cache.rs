//! The response cache: the key, the credential identity, and the store.
//!
//! Ports the cache of `src/llm_core.py`: `_cache_header_identity` (`:177`),
//! `_get_cache_key` (`:196`), `_get_cached_response` (`:520`),
//! `_get_cached_response_model` (`:525`) and `_set_cached_response` (`:531`).
//!
//! # The key
//!
//! The key is a SHA-256 digest of a canonical JSON document with six fields:
//!
//! | Field | What it holds |
//! |---|---|
//! | `url` | the endpoint the caller configured |
//! | `model` | the model id |
//! | `messages` | the sanitised, consolidated conversation |
//! | `temp` | the sampling temperature |
//! | `max_tokens` | the output cap |
//! | `header_identity` | the digest of the caller's headers |
//!
//! The document is written with sorted object keys and no insignificant
//! whitespace, so the same request always produces the same digest.
//!
//! # The credential identity is a digest, never the secret
//!
//! This is the security property of the whole module. A cache keyed on a
//! request that does not include the caller's identity serves one account's
//! reply to another: the same URL, the same model and the same prompt reach
//! two different configured accounts, and the second one gets the first one's
//! answer.
//!
//! So the key includes a **credential identity**, and that identity is a
//! SHA-256 digest of the caller's headers — canonicalised as a sorted list of
//! `(lower-cased name, value)` pairs. The credential itself never enters the
//! key, the store or a `Debug` output; only its digest does. A key dump, a log
//! line or a core file therefore carries a digest and not an API key.
//!
//! # The store
//!
//! The cache is in-memory and process-scoped, so it is guarded by a lock —
//! the Python's two module-level dicts are mutated from `FastAPI`'s threadpool
//! (the synchronous `llm_call`) and from the event loop (`llm_call_async`) at
//! the same time, which is issue #659. The lock is never held across an
//! `.await`: the cache is consulted and written outside any await point.
//!
//! Eviction is the Python's: the store keeps growing until it holds more than
//! [`CACHE_CAPACITY`] entries, and then the oldest [`CACHE_EVICTION_BATCH`]
//! entries are dropped, so the cache oscillates around the cap instead of
//! growing without bound.
//!
//! # Why the digest is computed here
//!
//! The Python hashes with `hashlib.sha256`. The `sha2` crate is already in
//! this workspace's dependency graph (through `fernet`), but depending on it
//! from this crate is a `Cargo.lock` change, and the lockfile is not this
//! crate's to edit. The digest is therefore computed by the small
//! implementation below, which is checked against the published SHA-256 test
//! vectors in `tests/response_cache.rs`. It can be swapped for the `sha2`
//! crate the next time the lockfile is touched; the digest is the same either
//! way.

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fmt,
    sync::Mutex,
};

use serde_json::Value;

/// The number of entries the cache holds before it starts evicting.
pub const CACHE_CAPACITY: usize = 128;

/// The number of entries dropped when the cache overflows.
///
/// Ports the `list(_response_cache.keys())[:64]` half of `_set_cached_response`
/// (`src/llm_core.py:538`).
pub const CACHE_EVICTION_BATCH: usize = 64;

/// The parts of a request the cache key is computed from.
///
/// The field names are the Python's (`src/llm_core.py:204`): `url`, `model`,
/// `messages`, `temp`, `max_tokens` and `header_identity`.
pub struct CacheKeyParts<'a> {
    /// The endpoint the caller configured, before any normalisation.
    pub url: &'a str,
    /// The model id.
    pub model: &'a str,
    /// The conversation, sanitised and consolidated.
    pub messages: &'a [Value],
    /// The sampling temperature, if the caller set one.
    pub temperature: Option<f64>,
    /// The output cap, if the caller set one.
    pub max_tokens: Option<i64>,
    /// The provider headers, including the credential.
    pub headers: &'a BTreeMap<String, String>,
}

impl<'a> CacheKeyParts<'a> {
    /// The parts of a request, with no temperature and no output cap.
    #[must_use]
    pub fn new(
        url: &'a str,
        model: &'a str,
        messages: &'a [Value],
        headers: &'a BTreeMap<String, String>,
    ) -> Self {
        Self {
            url,
            model,
            messages,
            temperature: None,
            max_tokens: None,
            headers,
        }
    }
}

impl fmt::Debug for CacheKeyParts<'_> {
    /// The headers are redacted: they carry the credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheKeyParts")
            .field("url", &self.url)
            .field("model", &self.model)
            .field("messages", &self.messages.len())
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("headers", &"<redacted>")
            .finish()
    }
}

/// The identity of a caller's credentials.
///
/// A SHA-256 digest of the caller's canonicalised headers. The credential
/// itself is never stored, logged or printed — only this digest is, and the
/// digest cannot be turned back into the API key it was made from.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CredentialIdentity([u8; 32]);

impl CredentialIdentity {
    /// The digest, as lowercase hexadecimal.
    #[must_use]
    pub fn to_hex(self) -> String {
        to_hex(&self.0)
    }
}

impl fmt::Debug for CredentialIdentity {
    /// The digest, never the credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// A cache key: the digest of a whole request, plus the credential identity
/// it was computed from.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct CacheKey {
    /// The SHA-256 digest of the canonical request document.
    digest: [u8; 32],
    /// The identity of the caller's credentials.
    credential: CredentialIdentity,
}

impl CacheKey {
    /// The digest, as lowercase hexadecimal.
    ///
    /// This is what the Python logs at debug level
    /// (`src/llm_core.py:2006`); it is a digest, so it carries no secret.
    #[must_use]
    pub fn to_hex(self) -> String {
        to_hex(&self.digest)
    }

    /// The identity of the caller's credentials this key was built from.
    #[must_use]
    pub fn credential(self) -> CredentialIdentity {
        self.credential
    }
}

impl fmt::Debug for CacheKey {
    /// The digest and the credential digest, never a credential.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CacheKey")
            .field("digest", &self.to_hex())
            .field("credential", &self.credential)
            .finish()
    }
}

/// A cached provider reply.
#[derive(Clone, PartialEq, Eq)]
pub struct CachedResponse {
    /// The identity of the caller's credentials the entry is partitioned by.
    credential: CredentialIdentity,
    /// The provider's answer.
    text: Box<str>,
    /// The model the provider reported, if it reported one.
    model: Option<Box<str>>,
}

impl CachedResponse {
    /// The provider's answer.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The model the provider reported, if it reported one.
    #[must_use]
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// The identity of the caller's credentials this entry belongs to.
    #[must_use]
    pub fn credential(&self) -> CredentialIdentity {
        self.credential
    }
}

impl fmt::Debug for CachedResponse {
    /// The answer is redacted, always.
    ///
    /// A cached reply is the provider's own words, and it can carry the
    /// credential back out of a provider that quoted it — the same reason
    /// [`crate::llm_call::RequestBody`] redacts.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedResponse")
            .field("credential", &self.credential)
            .field("text", &"<redacted>")
            .field("model", &self.model)
            .finish()
    }
}

/// The in-memory response cache.
///
/// The Python's two module-level dicts (`_response_cache` and
/// `_response_model_cache`) become one map here: the model metadata belongs to
/// the reply it was reported with, so the two are stored together.
#[derive(Debug, Default)]
pub struct ResponseCache {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<CacheKey, CachedResponse>,
    /// The insertion order, so the oldest entries can be evicted.
    order: VecDeque<CacheKey>,
}

impl ResponseCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The cached reply for `key`, if there is one.
    #[must_use]
    pub fn get(&self, key: &CacheKey) -> Option<CachedResponse> {
        self.lock().entries.get(key).cloned()
    }

    /// Stores a reply under `key`.
    ///
    /// The Python's eviction runs *before* the insert and drops the oldest
    /// entries by insertion order; an entry that is written twice keeps its
    /// original position, exactly as a Python dict does.
    pub fn set(&self, key: &CacheKey, text: &str, model: Option<&str>) {
        let mut inner = self.lock();

        if inner.entries.len() > CACHE_CAPACITY {
            for _ in 0..CACHE_EVICTION_BATCH {
                let Some(oldest) = inner.order.pop_front() else {
                    break;
                };
                inner.entries.remove(&oldest);
            }
        }

        let response = CachedResponse {
            credential: key.credential,
            text: text.into(),
            model: model.map(Into::into),
        };
        if inner.entries.insert(*key, response).is_none() {
            inner.order.push_back(*key);
        }
    }

    /// How many replies the cache holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    /// Whether the cache holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Drops every reply.
    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.order.clear();
    }

    /// The lock, recovered from a poisoning panic.
    ///
    /// A panic in one thread must not take the cache down with it: the cache
    /// holds no invariant that a panic could have broken, and every entry is
    /// independently valid.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The key a request is cached under.
///
/// Ports `_get_cache_key` (`src/llm_core.py:196`).
///
/// The document is the Python's, field for field and byte for byte:
///
/// * the conversation's messages become lists of `(name, value)` pairs sorted
///   by name,
/// * the credential contributes its [`CredentialIdentity`] digest and nothing
///   else,
/// * the object keys are written in sorted order, and the separators are the
///   ones `json.dumps` writes by default.
///
/// The result is that this port and the Python produce the **same digest**
/// for the same request — the tests assert it against a digest computed with
/// Python's own `hashlib`.
#[must_use]
pub fn cache_key(parts: &CacheKeyParts<'_>) -> CacheKey {
    let credential = credential_identity(parts.headers);

    let mut document = String::new();
    document.push('{');
    document.push_str("\"header_identity\": ");
    write_json_string(&credential.to_hex(), &mut document);
    document.push_str(", \"max_tokens\": ");
    match parts.max_tokens {
        Some(limit) => document.push_str(&limit.to_string()),
        None => document.push_str("null"),
    }
    document.push_str(", \"messages\": ");
    write_messages(parts.messages, &mut document);
    document.push_str(", \"model\": ");
    write_json_string(parts.model, &mut document);
    document.push_str(", \"temp\": ");
    write_temperature(parts.temperature, &mut document);
    document.push_str(", \"url\": ");
    write_json_string(parts.url, &mut document);
    document.push('}');

    CacheKey {
        digest: sha256(document.as_bytes()),
        credential,
    }
}

/// The identity of a caller's credentials.
///
/// Ports `_cache_header_identity` (`src/llm_core.py:177`).
///
/// The header names are trimmed and lower-cased, the values are left alone,
/// and the pairs are sorted — so the same credential sent with the headers in
/// a different order is the same identity, and a different credential is a
/// different one.
#[must_use]
pub fn credential_identity(headers: &BTreeMap<String, String>) -> CredentialIdentity {
    let mut canonical: Vec<(String, &str)> = headers
        .iter()
        .map(|(name, value)| (name.trim().to_lowercase(), value.as_str()))
        .collect();
    canonical.sort();

    let mut encoded = String::new();
    encoded.push('[');
    for (index, (name, value)) in canonical.iter().enumerate() {
        if index > 0 {
            encoded.push(',');
        }
        encoded.push('[');
        write_json_string(name, &mut encoded);
        encoded.push(',');
        write_json_string(value, &mut encoded);
        encoded.push(']');
    }
    encoded.push(']');

    CredentialIdentity(sha256(encoded.as_bytes()))
}

/// Writes the conversation as the Python's hashable message list.
///
/// Each message becomes a list of `(name, value)` pairs sorted by name; a
/// message that is not an object is written as it is.
fn write_messages(messages: &[Value], out: &mut String) {
    out.push('[');
    for (index, message) in messages.iter().enumerate() {
        if index > 0 {
            out.push_str(", ");
        }
        let Value::Object(fields) = message else {
            write_canonical(message, out);
            continue;
        };

        let mut entries: Vec<(&String, &Value)> = fields.iter().collect();
        entries.sort_by(|left, right| left.0.cmp(right.0));

        out.push('[');
        for (position, (name, value)) in entries.iter().enumerate() {
            if position > 0 {
                out.push_str(", ");
            }
            out.push('[');
            write_json_string(name, out);
            out.push_str(", ");
            write_canonical(value, out);
            out.push(']');
        }
        out.push(']');
    }
    out.push(']');
}

/// Writes a temperature as a JSON value.
///
/// A temperature that is not a finite number is not a JSON number, so it is
/// written as a quoted token — which keeps it distinct from "no temperature
/// at all" rather than collapsing the two.
fn write_temperature(temperature: Option<f64>, out: &mut String) {
    let Some(value) = temperature else {
        out.push_str("null");
        return;
    };
    let Some(number) = serde_json::Number::from_f64(value) else {
        out.push('"');
        out.push_str(&value.to_string());
        out.push('"');
        return;
    };
    out.push_str(&number.to_string());
}

/// Writes a value as canonical JSON: object keys sorted, and the separators
/// `json.dumps` writes by default.
///
/// The separators are the ones the Python's `json.dumps` uses when it is not
/// told otherwise — `", "` between items and `": "` between a key and its
/// value — so a document written here is byte-for-byte the document the
/// Python writes, and the two implementations produce the same digest.
fn write_canonical(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => write_json_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_canonical(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            let mut entries: Vec<(&String, &Value)> = fields.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));

            out.push('{');
            for (index, (name, item)) in entries.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json_string(name, out);
                out.push_str(": ");
                write_canonical(item, out);
            }
            out.push('}');
        }
    }
}

/// Writes a string as a JSON string literal.
///
/// The escaping is the one `json.dumps(..., ensure_ascii=False)` uses: the
/// quote, the backslash and the control characters are escaped, and every
/// other character is written as it is.
fn write_json_string(text: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            control if (control as u32) < 0x20 => {
                let code = control as u32;
                out.push_str("\\u00");
                out.push(HEX[((code >> 4) & 0x0f) as usize] as char);
                out.push(HEX[(code & 0x0f) as usize] as char);
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// Writes bytes as lowercase hexadecimal.
fn to_hex(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// The SHA-256 round constants.
const ROUND_CONSTANTS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// The SHA-256 initial state.
const INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// The SHA-256 digest of `data`.
///
/// The implementation is the FIPS 180-4 one. It is checked against the
/// published test vectors in `tests/response_cache.rs`.
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;

    let (blocks, remainder) = data.as_chunks::<64>();
    for block in blocks {
        compress(&mut state, block);
    }

    // The padding: a `1` bit, then zeros, then the message length in bits.
    let mut tail = [0u8; 128];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    let padded_len = if remainder.len() + 9 <= 64 { 64 } else { 128 };
    let bit_len = (data.len() as u64).wrapping_mul(8);
    tail[padded_len - 8..padded_len].copy_from_slice(&bit_len.to_be_bytes());

    compress(&mut state, &tail[..64]);
    if padded_len == 128 {
        compress(&mut state, &tail[64..128]);
    }

    let mut digest = [0u8; 32];
    for (index, word) in state.iter().enumerate() {
        digest[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// One SHA-256 compression round over a 64-byte block.
#[expect(
    clippy::many_single_char_names,
    reason = "the round variables are named after the FIPS 180-4 specification"
)]
fn compress(state: &mut [u32; 8], block: &[u8]) {
    let mut schedule = [0u32; 64];
    for (index, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
        schedule[index] = u32::from_be_bytes(*chunk);
    }
    for index in 16..64 {
        let previous = schedule[index - 15];
        let recent = schedule[index - 2];
        let s0 = previous.rotate_right(7) ^ previous.rotate_right(18) ^ (previous >> 3);
        let s1 = recent.rotate_right(17) ^ recent.rotate_right(19) ^ (recent >> 10);
        schedule[index] = schedule[index - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[index - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for index in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(choose)
            .wrapping_add(ROUND_CONSTANTS[index])
            .wrapping_add(schedule[index]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(majority);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
mod tests {
    use super::{sha256, to_hex};

    /// The published SHA-256 test vectors.
    ///
    /// The digest is the one the Python computes with `hashlib.sha256`, so
    /// this port and the Python agree on the credential identity — and on the
    /// cache key that is built from it.
    #[test]
    fn the_digest_matches_the_published_test_vectors() {
        let cases: [(&str, &str); 5] = [
            (
                "",
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                "abc",
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
            (
                "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
            ),
            (
                "abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
                "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
            ),
            (
                "abcdefghijklmnopqrstuvwxyz",
                "71c480df93d6ae2f1efad1447c66c9525e316218cf51fc8d9ed832f2daf18b73",
            ),
        ];

        for (input, expected) in cases {
            assert_eq!(to_hex(&sha256(input.as_bytes())), expected, "{input}");
        }
    }

    /// The padding is right at every block boundary.
    ///
    /// A message that ends just before the length field, exactly on it, and
    /// exactly one byte over it exercise the three padding shapes.
    #[test]
    fn the_padding_is_right_at_every_block_boundary() {
        let cases: [(usize, &str); 8] = [
            (
                55,
                "9f4390f8d30c2dd92ec9f095b65e2b9ae9b0a925a5258e241c9f1e910f734318",
            ),
            (
                56,
                "b35439a4ac6f0948b6d6f9e3c6af0f5f590ce20f1bde7090ef7970686ec6738a",
            ),
            (
                63,
                "7d3e74a05d7db15bce4ad9ec0658ea98e3f06eeecf16b4c6fff2da457ddc2f34",
            ),
            (
                64,
                "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb",
            ),
            (
                119,
                "31eba51c313a5c08226adf18d4a359cfdfd8d2e816b13f4af952f7ea6584dcfb",
            ),
            (
                120,
                "2f3d335432c70b580af0e8e1b3674a7c020d683aa5f73aaaedfdc55af904c21c",
            ),
            (
                127,
                "c57e9278af78fa3cab38667bef4ce29d783787a2f731d4e12200270f0c32320a",
            ),
            (
                128,
                "6836cf13bac400e9105071cd6af47084dfacad4e5e302c94bfed24e013afb73e",
            ),
        ];

        for (length, expected) in cases {
            let message = vec![b'a'; length];
            assert_eq!(to_hex(&sha256(&message)), expected, "{length} bytes");
        }
    }

    /// A long message is hashed in blocks, not in one piece.
    #[test]
    fn a_long_message_is_hashed_in_blocks() {
        let message = vec![b'a'; 1_000_000];
        assert_eq!(
            to_hex(&sha256(&message)),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }
}
