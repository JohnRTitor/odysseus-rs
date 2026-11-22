//! HMAC-signed chat-session approval grants.
//!
//! Ported from `src/tool_approval_scopes.py`. This is a trust boundary: the
//! server signs a resolved approval card so a client cannot mint a chat-session
//! gate bypass by writing approval-shaped metadata into its own transcript.
//!
//! Three properties are load-bearing and must not be relaxed:
//!
//! * the signed payload is the NUL-joined session id, approval id and
//!   **normalized** decision (Python `str(x or "")` then `strip().lower()`);
//! * verification fails closed on any missing or malformed signature, and
//!   binds the session id, approval id and decision so a grant cannot be
//!   replayed into another chat;
//! * the key is never included in a log message, an error, or any `Debug`
//!   output. It is read from the environment on demand and held only for the
//!   duration of one operation.
//!
//! HMAC-SHA256 is implemented here in `std` only: `hmac`/`sha2` are already in
//! `Cargo.lock` but are not declared for this crate, and `Cargo.toml` is
//! outside this port's file scope. The implementation is covered by RFC 4231
//! vectors below and by the recorded Python-oracle cases.

use serde_json::{Value, json};

/// Wire value selecting a task-scoped continuation (`approve_task`).
pub const TASK_APPROVAL_DECISION: &str = "approve_task";
/// Wire value selecting a chat-session-scoped continuation (`approve`).
pub const CHAT_SESSION_APPROVAL_DECISION: &str = "approve";
/// Wire value denying an approval (`deny`).
pub const DENY_APPROVAL_DECISION: &str = "deny";
/// Metadata marker projected onto a turn once a grant is found.
pub const CHAT_SESSION_APPROVAL_CONTEXT_MARKER: &str = "_tool_approval_chat_session_granted";
/// Message-metadata field holding the server's grant signature.
pub const CHAT_SESSION_APPROVAL_SIGNATURE_FIELD: &str = "_server_grant";

/// Environment variable carrying the persistent application key used for
/// grant signatures. Absent or empty means no key is available (fail closed).
const GRANT_KEY_ENV: &str = "ODYSSEUS_APP_KEY";

/// Holds the raw key bytes, deliberately redacted in `Debug`.
#[derive(Clone)]
struct GrantKey(Vec<u8>);

impl std::fmt::Debug for GrantKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("GrantKey([REDACTED])")
    }
}

/// Read the signing key from the environment, or `None` when unavailable.
fn grant_key() -> Option<GrantKey> {
    let raw = std::env::var(GRANT_KEY_ENV).ok()?;
    (!raw.is_empty()).then(|| GrantKey(raw.into_bytes()))
}

/// Python's `str(value or "")` for the JSON types crossed by this protocol.
///
/// Falsy JSON values (`null`, `false`, numeric zero, empty arrays/objects and
/// the empty string) map to `""`; containers use a Python-style `repr` so a
/// nested value used as an id produces the same payload as the source module.
fn py_str_or_empty(value: &Value) -> String {
    match value {
        Value::Bool(true) => String::from("True"),
        Value::Null | Value::Bool(false) => String::new(),
        Value::Number(number) if number.as_f64() == Some(0.0) => String::new(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) if items.is_empty() => String::new(),
        Value::Object(fields) if fields.is_empty() => String::new(),
        other => py_repr(other),
    }
}

/// Python-style `repr` for a JSON string, choosing quotes as Python does.
fn py_string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for character in text.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            matched if matched == quote => {
                out.push('\\');
                out.push(matched);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out.push(quote);
    out
}

/// Python-style `repr` for a JSON container, used only for unusual ids.
fn py_repr(value: &Value) -> String {
    match value {
        Value::String(text) => py_string_repr(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Object(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(key, field)| format!("{}: {}", py_string_repr(key), py_repr(field)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        scalar => py_str_or_empty(scalar),
    }
}

/// Normalize a decision the way the source does before comparing or signing.
fn normalized_decision(decision: &Value) -> String {
    py_str_or_empty(decision).trim().to_lowercase()
}

/// Return the server's signature for one resolved chat-session grant, using an
/// explicit key.
///
/// This is the pure form used by the oracle bridge and by tests; production
/// callers use [`sign_chat_session_grant`], which derives the key from the
/// environment.
#[must_use]
pub fn sign_chat_session_grant_with_key(
    session_id: &Value,
    approval_id: &Value,
    decision: &Value,
    key: &[u8],
) -> String {
    let payload = format!(
        "{}\0{}\0{}",
        py_str_or_empty(session_id),
        py_str_or_empty(approval_id),
        normalized_decision(decision)
    );
    to_hex(&hmac_sha256(key, payload.as_bytes()))
}

/// Return the server's signature for one resolved chat-session grant.
///
/// Returns `None` when the signing key is unavailable, so a missing key never
/// produces a signature a caller could persist.
#[must_use]
pub fn sign_chat_session_grant(
    session_id: &Value,
    approval_id: &Value,
    decision: &Value,
) -> Option<String> {
    let key = grant_key()?;
    Some(sign_chat_session_grant_with_key(
        session_id,
        approval_id,
        decision,
        &key.0,
    ))
}

/// Whether *signature* is this server's grant for that exact approval, using
/// an explicit key.
///
/// Fails closed: a missing, malformed or unverifiable signature is never a
/// grant. Session and approval ids are bound into the payload, so a signature
/// lifted from one chat cannot be replayed into another.
#[must_use]
pub fn verify_chat_session_grant_with_key(
    signature: &Value,
    session_id: &Value,
    approval_id: &Value,
    decision: &Value,
    key: &[u8],
) -> bool {
    // Compare digests accept only lowercase ASCII hex. Treat persisted
    // metadata as untrusted and require exactly the representation we sign.
    let Value::String(signature) = signature else {
        return false;
    };
    if signature.len() != 64 || !signature.bytes().all(is_lowercase_hex) {
        return false;
    }
    let expected = sign_chat_session_grant_with_key(session_id, approval_id, decision, key);
    constant_time_eq(signature.as_bytes(), expected.as_bytes())
}

/// Whether *signature* is this server's grant for that exact approval.
///
/// Fails closed when the signing key is unavailable as well as on any bad
/// signature.
#[must_use]
pub fn verify_chat_session_grant(
    signature: &Value,
    session_id: &Value,
    approval_id: &Value,
    decision: &Value,
) -> bool {
    let Some(key) = grant_key() else {
        return false;
    };
    verify_chat_session_grant_with_key(signature, session_id, approval_id, decision, &key.0)
}

/// Common implementation of the two stamping entry points.
fn stamp_impl(ask_user: &mut Value, session_id: &Value, decision: &Value, key: Option<&[u8]>) {
    let Value::Object(fields) = ask_user else {
        return;
    };
    if normalized_decision(decision) != CHAT_SESSION_APPROVAL_DECISION {
        fields.remove(CHAT_SESSION_APPROVAL_SIGNATURE_FIELD);
        return;
    }
    // The source signs only when a key is present; a non-approve decision has
    // already stripped the field above, so a downgrade cannot reuse a stamp.
    let Some(key) = key else {
        return;
    };
    let approval_id = fields.get("approval_id").cloned().unwrap_or(Value::Null);
    let signature = sign_chat_session_grant_with_key(
        session_id,
        &approval_id,
        &json!(CHAT_SESSION_APPROVAL_DECISION),
        key,
    );
    fields.insert(
        CHAT_SESSION_APPROVAL_SIGNATURE_FIELD.to_string(),
        Value::String(signature),
    );
}

/// Record the server's grant on a card it has just resolved, using an
/// explicit key.
///
/// Call only from the server-side resolve path. A decision that does not grant
/// chat-session scope leaves no signature behind, so downgrading a `deny` to an
/// `approve` in the transcript does not carry a usable one.
pub fn stamp_chat_session_grant_with_key(
    ask_user: &mut Value,
    session_id: &Value,
    decision: &Value,
    key: &[u8],
) {
    stamp_impl(ask_user, session_id, decision, Some(key));
}

/// Record the server's grant on a card it has just resolved.
///
/// A missing key leaves the card unstamped; a non-approve decision removes any
/// signature already present.
pub fn stamp_chat_session_grant(ask_user: &mut Value, session_id: &Value, decision: &Value) {
    let key = grant_key();
    stamp_impl(
        ask_user,
        session_id,
        decision,
        key.as_ref().map(|k| k.0.as_slice()),
    );
}

/// Drop server-owned keys from a caller-supplied message metadata blob.
///
/// This is defence in depth: the signature check is the actual control, but
/// keeping these keys out of the transcript stops a caller from writing the
/// shape of a resolved approval in the first place. Anything else is left
/// alone, and non-object metadata is returned unchanged.
#[must_use]
pub fn sanitize_client_message_metadata(metadata: Value) -> Value {
    let Value::Object(fields) = &metadata else {
        return metadata;
    };
    if !fields.contains_key("tool_events")
        && !fields.contains_key(CHAT_SESSION_APPROVAL_CONTEXT_MARKER)
    {
        return metadata;
    }
    let mut cleaned = fields.clone();
    cleaned.remove("tool_events");
    cleaned.remove(CHAT_SESSION_APPROVAL_CONTEXT_MARKER);
    Value::Object(cleaned)
}

/// Resumable approval scopes carried on a consumed grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolApprovalScope {
    /// One-use scope for surfaces without a resumable chat.
    SingleAction,
    /// Scope covering the resumed run of one task.
    Task,
    /// Scope covering every later turn in one chat session.
    ChatSession,
}

impl ToolApprovalScope {
    /// The wire value of this scope.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SingleAction => "single_action",
            Self::Task => "task",
            Self::ChatSession => "chat_session",
        }
    }
}

/// Map a decision to its resumable scope, or `None` when it grants none.
///
/// `approve_task` selects [`ToolApprovalScope::Task`] and `approve` selects
/// [`ToolApprovalScope::ChatSession`]; every other value, including `deny`,
/// yields `None`.
#[must_use]
pub fn scope_for_decision(decision: &Value) -> Option<ToolApprovalScope> {
    match normalized_decision(decision).as_str() {
        TASK_APPROVAL_DECISION => Some(ToolApprovalScope::Task),
        CHAT_SESSION_APPROVAL_DECISION => Some(ToolApprovalScope::ChatSession),
        _ => None,
    }
}

/// Constant-time equality for two equal-length byte strings.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        difference |= a ^ b;
    }
    difference == 0
}

/// Whether a byte is one of the lowercase hexadecimal digits we sign with.
const fn is_lowercase_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (byte >= b'a' && byte <= b'f')
}

/// Lowercase hexadecimal encoding of a digest.
fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[(byte >> 4) as usize]));
        out.push(char::from(DIGITS[(byte & 0x0f) as usize]));
    }
    out
}

/// Round constants for SHA-256 (FIPS 180-4).
const SHA256_K: [u32; 64] = [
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

/// SHA-256 of one byte slice (FIPS 180-4).
#[expect(
    clippy::many_single_char_names,
    reason = "the eight working variables use the a..h notation of FIPS 180-4"
)]
fn sha256(data: &[u8]) -> [u8; 32] {
    let mut state: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let bit_length = u64::try_from(data.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len().saturating_add(72));
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (index, word) in block.as_chunks::<4>().0.iter().enumerate() {
            schedule[index] = u32::from_be_bytes(*word);
        }
        for index in 16..64 {
            let x = schedule[index - 15];
            let y = schedule[index - 2];
            let small_sigma_0 = x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3);
            let small_sigma_1 = y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(small_sigma_0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(small_sigma_1);
        }

        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h) = (
            state[0], state[1], state[2], state[3], state[4], state[5], state[6], state[7],
        );
        for (index, word) in schedule.iter().enumerate() {
            let big_sigma_1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ ((!e) & g);
            let temp_1 = h
                .wrapping_add(big_sigma_1)
                .wrapping_add(choose)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(*word);
            let big_sigma_0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp_2 = big_sigma_0.wrapping_add(majority);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp_1);
            d = c;
            c = b;
            b = a;
            a = temp_1.wrapping_add(temp_2);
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

    let mut digest = [0_u8; 32];
    for (index, word) in state.iter().enumerate() {
        let offset = index * 4;
        digest[offset..offset + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// HMAC-SHA256 (RFC 2104) over *message* with *key*.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0_u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }

    let mut inner_pad = [0_u8; 64];
    let mut outer_pad = [0_u8; 64];
    for (offset, byte) in key_block.iter().enumerate() {
        inner_pad[offset] = byte ^ 0x36;
        outer_pad[offset] = byte ^ 0x5c;
    }

    let mut inner = Vec::with_capacity(64_usize.saturating_add(message.len()));
    inner.extend_from_slice(&inner_pad);
    inner.extend_from_slice(message);
    let inner_digest = sha256(&inner);

    let mut outer = Vec::with_capacity(96);
    outer.extend_from_slice(&outer_pad);
    outer.extend_from_slice(&inner_digest);
    sha256(&outer)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "test-only-grant-key";

    fn key() -> Vec<u8> {
        KEY.as_bytes().to_vec()
    }

    fn s(text: &str) -> Value {
        Value::String(text.to_string())
    }

    #[test]
    fn sha256_matches_fips_vectors() {
        let vector = |data: &str, expected: &str| {
            assert_eq!(to_hex(&sha256(data.as_bytes())), expected);
        };
        vector(
            "",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        );
        vector(
            "abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        );
        vector(
            "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        );
    }

    #[test]
    fn hmac_matches_rfc4231_vectors() {
        let k = [0x0b_u8; 20];
        assert_eq!(
            to_hex(&hmac_sha256(&k, b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            to_hex(&hmac_sha256(
                b"key",
                b"The quick brown fox jumps over the lazy dog"
            )),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn sign_matches_recorded_oracle_values() {
        let k = key();
        assert_eq!(
            sign_chat_session_grant_with_key(&s("session-1"), &s("approval-1"), &s("approve"), &k),
            "85fc2569a91b915de89efe1c5a9494d7091ad5753c5d3c94cd2a573d43f15cbb"
        );
        assert_eq!(
            sign_chat_session_grant_with_key(
                &s("session-1"),
                &s("approval-1"),
                &s("approve_task"),
                &k
            ),
            "dd8878dce1fd89e83e01137f5a916970e581033b1af79caa7375ae908d518bb7"
        );
        // Empty and null ids canonicalize identically.
        assert_eq!(
            sign_chat_session_grant_with_key(&Value::Null, &Value::Null, &s("approve"), &k),
            sign_chat_session_grant_with_key(&s(""), &s(""), &s("approve"), &k)
        );
        // Decision is stripped and lowercased before signing.
        assert_eq!(
            sign_chat_session_grant_with_key(&Value::Null, &Value::Null, &s(" APPROVE "), &k),
            sign_chat_session_grant_with_key(&Value::Null, &Value::Null, &s("approve"), &k)
        );
    }

    #[test]
    fn verification_binds_ids_and_decision_and_fails_closed() {
        let k = key();
        let signature = s(&sign_chat_session_grant_with_key(
            &s("session-1"),
            &s("approval-1"),
            &s("approve"),
            &k,
        ));
        assert!(verify_chat_session_grant_with_key(
            &signature,
            &s("session-1"),
            &s("approval-1"),
            &s("approve"),
            &k
        ));
        assert!(!verify_chat_session_grant_with_key(
            &signature,
            &s("session-2"),
            &s("approval-1"),
            &s("approve"),
            &k
        ));
        assert!(!verify_chat_session_grant_with_key(
            &signature,
            &s("session-1"),
            &s("approval-2"),
            &s("approve"),
            &k
        ));
        assert!(!verify_chat_session_grant_with_key(
            &signature,
            &s("session-1"),
            &s("approval-1"),
            &s("deny"),
            &k
        ));
        assert!(!verify_chat_session_grant_with_key(
            &signature,
            &s("session-1"),
            &s("approval-1"),
            &s("approve"),
            b"other-key"
        ));
    }

    #[test]
    fn verification_rejects_malformed_signatures() {
        let k = key();
        let good =
            sign_chat_session_grant_with_key(&s("session-1"), &s("approval-1"), &s("approve"), &k);
        let bad = [
            Value::Null,
            s(""),
            s("a".repeat(63).as_str()),
            s("a".repeat(65).as_str()),
            s("g".repeat(64).as_str()),
            s(good.to_uppercase().as_str()),
            s("é".repeat(64).as_str()),
            s("😀".repeat(32).as_str()),
            json!(12_345),
            json!({"a": 1}),
        ];
        for candidate in bad {
            assert!(
                !verify_chat_session_grant_with_key(
                    &candidate,
                    &s("session-1"),
                    &s("approval-1"),
                    &s("approve"),
                    &k
                ),
                "accepted malformed signature: {candidate:?}"
            );
        }
        let mut tampered = good.into_bytes();
        tampered[0] = b'0';
        assert!(!verify_chat_session_grant_with_key(
            &s(std::str::from_utf8(&tampered).unwrap_or("bad")),
            &s("session-1"),
            &s("approval-1"),
            &s("approve"),
            &k
        ));
    }

    #[test]
    fn stamping_sets_and_strips_the_signature() {
        let k = key();
        let mut card = json!({"approval_id": "approval-1", "resolved": "approve"});
        stamp_chat_session_grant_with_key(&mut card, &s("session-1"), &s("approve"), &k);
        assert_eq!(
            card[CHAT_SESSION_APPROVAL_SIGNATURE_FIELD],
            json!("85fc2569a91b915de89efe1c5a9494d7091ad5753c5d3c94cd2a573d43f15cbb")
        );

        let mut downgraded = json!({"approval_id": "approval-1", "_server_grant": "forged"});
        stamp_chat_session_grant_with_key(&mut downgraded, &s("session-1"), &s("deny"), &k);
        assert!(
            downgraded
                .get(CHAT_SESSION_APPROVAL_SIGNATURE_FIELD)
                .is_none()
        );

        let mut non_card = json!(["not", "an", "object"]);
        stamp_chat_session_grant_with_key(&mut non_card, &s("session-1"), &s("approve"), &k);
        assert_eq!(non_card, json!(["not", "an", "object"]));
    }

    #[test]
    fn sanitize_drops_only_server_owned_keys() {
        let cleaned = sanitize_client_message_metadata(json!({
            "source": "slash",
            "tool_events": [{"ask_user": {"resolved": "approve"}}],
            "_tool_approval_chat_session_granted": true
        }));
        assert_eq!(cleaned, json!({"source": "slash"}));

        let ordinary = json!({"source": "slash", "attachments": [{"attachment_id": "abc"}]});
        assert_eq!(sanitize_client_message_metadata(ordinary.clone()), ordinary);
        assert_eq!(sanitize_client_message_metadata(Value::Null), Value::Null);
        assert_eq!(
            sanitize_client_message_metadata(json!("text")),
            json!("text")
        );
    }

    #[test]
    fn scope_mapping_matches_wire_values() {
        assert_eq!(
            scope_for_decision(&s("approve_task")),
            Some(ToolApprovalScope::Task)
        );
        assert_eq!(
            scope_for_decision(&s(" APPROVE ")),
            Some(ToolApprovalScope::ChatSession)
        );
        assert_eq!(scope_for_decision(&s("deny")), None);
        assert_eq!(scope_for_decision(&s("single_action")), None);
        assert_eq!(scope_for_decision(&Value::Null), None);
        assert_eq!(ToolApprovalScope::SingleAction.as_str(), "single_action");
        assert_eq!(ToolApprovalScope::Task.as_str(), "task");
        assert_eq!(ToolApprovalScope::ChatSession.as_str(), "chat_session");
    }

    #[test]
    fn debug_output_never_contains_the_key() {
        let key = GrantKey(key());
        assert!(!format!("{key:?}").contains(KEY));
    }

    #[test]
    fn scope_enum_is_small() {
        assert!(std::mem::size_of::<ToolApprovalScope>() <= 1);
    }
}
