//! Pure email security and tenancy decisions shared by the storage and web
//! layers.
//!
//! This module ports the *decision* half of the Python email subsystem. Nothing
//! here opens a socket, reads a clock, reads a database or sends mail: callers
//! pass observed values in and apply the returned decision. Every security
//! choice is therefore testable with injected rows, principals and TTL ages.
//!
//! The behaviours pinned here are:
//!
//! * `email_accounts` and the partial unique index
//!   `ux_email_accounts_one_default_per_owner` — one default account *per
//!   normalized owner*, with `NULL` and `""` sharing the legacy scope
//!   (`core/database.py:400-470`);
//! * owner-scope locking — SQLite takes a writer reservation via
//!   `BEGIN IMMEDIATE`, row-locking databases take mutex rows `FOR UPDATE` in
//!   sorted owner order (`core/database.py:474-506`);
//! * the four AI operations (summary, translation, reply, style extraction) —
//!   mode parsing, endpoint preference and cache eligibility
//!   (`routes/email_routes.py:4774-5200`);
//! * the four cache layers — an 8-second list cache, a 60-second read cache,
//!   the pooled IMAP connection and bounded read prefetch
//!   (`routes/email_routes.py:1517-1702`);
//! * strict per-endpoint owner isolation — stronger than a bare
//!   `require_user`: an ownerless/shared row is never handed to a named user
//!   (`routes/email_helpers.py:440-520`);
//! * the sessionless OAuth callback, admitted only by an HMAC-signed `state`
//!   (`routes/email_helpers.py:68-98`, `routes/email_routes.py:6034-6115`).

#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};

/// `NULL` and the empty string are one legacy owner scope in SQL
/// (`COALESCE(owner, '')`). Every ownership decision in this module normalizes
/// through this function; dropping the owner from a key collapses all tenants.
fn normalized_owner(owner: Option<&str>) -> &str {
    owner.unwrap_or_default()
}

// ─── Signed-state primitives ───────────────────────────────────────────────

/// Lowercase hexadecimal digits, the representation produced by Python's
/// `hmac.hexdigest()`.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Base64url alphabet (`-` and `_` instead of `+` and `/`), as used by
/// `base64.urlsafe_b64encode`.
const BASE64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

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

const fn is_lowercase_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (byte >= b'a' && byte <= b'f')
}

fn to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().saturating_mul(2));
    for &byte in bytes {
        out.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

/// Constant-time comparison of two equal-length byte strings. Length mismatch
/// is not secret-dependent here: the expected length is a fixed digest size.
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

/// HMAC-SHA256 (RFC 2104) over a message with an explicit key.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0_u8; 64];
    if key.len() > 64 {
        key_block[..32].copy_from_slice(&sha256(key));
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

fn b64url_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3).saturating_mul(4));
    let (full_groups, remainder) = data.as_chunks::<3>();
    for [first, second, third] in full_groups {
        let (first, second, third) = (*first, *second, *third);
        out.push(char::from(BASE64URL[usize::from(first >> 2)]));
        out.push(char::from(
            BASE64URL[usize::from((first & 0x03) << 4 | second >> 4)],
        ));
        out.push(char::from(
            BASE64URL[usize::from((second & 0x0f) << 2 | third >> 6)],
        ));
        out.push(char::from(BASE64URL[usize::from(third & 0x3f)]));
    }
    match remainder {
        [first] => {
            let first = *first;
            out.push(char::from(BASE64URL[usize::from(first >> 2)]));
            out.push(char::from(BASE64URL[usize::from((first & 0x03) << 4)]));
            out.push_str("==");
        }
        [first, second] => {
            let (first, second) = (*first, *second);
            out.push(char::from(BASE64URL[usize::from(first >> 2)]));
            out.push(char::from(
                BASE64URL[usize::from((first & 0x03) << 4 | second >> 4)],
            ));
            out.push(char::from(BASE64URL[usize::from((second & 0x0f) << 2)]));
            out.push('=');
        }
        _ => {}
    }
    out
}

fn b64url_value(byte: u8) -> Option<u8> {
    BASE64URL
        .iter()
        .position(|&candidate| candidate == byte)
        .and_then(|index| u8::try_from(index).ok())
}

/// Strict base64url decoder: rejects non-alphabet bytes, misplaced padding and
/// non-canonical encodings instead of guessing.
fn b64url_decode(token: &str) -> Option<Vec<u8>> {
    let bytes = token.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = bytes.iter().rev().take_while(|&&byte| byte == b'=').count();
    if padding > 2 || bytes[..bytes.len() - padding].contains(&b'=') {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len().saturating_mul(3) / 4);
    let groups = bytes.as_chunks::<4>().0;
    for (group_index, group) in groups.iter().enumerate() {
        // Only the final group can carry padding; earlier groups are four
        // data characters even when the token as a whole ends with `=`.
        let group_padding = if group_index + 1 == groups.len() {
            padding
        } else {
            0
        };
        let mut value = 0_u32;
        let mut available = 0_u32;
        for (index, &byte) in group.iter().enumerate() {
            if index < 4 - group_padding {
                value = value << 6 | u32::from(b64url_value(byte)?);
                available += 6;
            } else if byte != b'=' {
                return None;
            }
        }
        let full_bytes = usize::try_from(available / 8).unwrap_or(0);
        let octets = value << (24 - available);
        for index in 0..full_bytes {
            let shift = 16_usize.saturating_sub(index.saturating_mul(8));
            out.push(u8::try_from((octets >> shift) & 0xff).unwrap_or(0));
        }
    }
    Some(out)
}

// ─── T1602 — accounts and the partial unique index ─────────────────────────

/// The two database families supported by the startup migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlDialect {
    /// SQLite: a partial functional index with `WHERE is_default = 1`.
    Sqlite,
    /// PostgreSQL: a partial functional index with `WHERE is_default IS TRUE`.
    Postgresql,
}

/// Name of the partial unique index that enforces one default per owner.
pub const DEFAULT_INDEX_NAME: &str = "ux_email_accounts_one_default_per_owner";

/// Dialect-specific DDL for the partial unique index. Returns text only; the
/// caller decides when and whether to execute it.
#[must_use]
pub fn default_index_ddl(dialect: SqlDialect) -> &'static str {
    match dialect {
        SqlDialect::Sqlite => {
            "CREATE UNIQUE INDEX IF NOT EXISTS \
            ux_email_accounts_one_default_per_owner \
            ON email_accounts (COALESCE(owner, '')) WHERE is_default = 1"
        }
        SqlDialect::Postgresql => {
            "CREATE UNIQUE INDEX IF NOT EXISTS \
            ux_email_accounts_one_default_per_owner \
            ON email_accounts ((COALESCE(owner, ''))) WHERE is_default IS TRUE"
        }
    }
}

/// One `email_accounts` row, reduced to the fields the default decision needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountRow {
    /// Primary key of the account.
    pub id: String,
    /// Owning user; `None` is the legacy/ownerless scope.
    pub owner: Option<String>,
    /// Whether this row is marked as the owner's default.
    pub is_default: bool,
}

/// A violation of the one-default-per-normalized-owner invariant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultIndexViolation {
    /// Normalized owner scope (`""` for `NULL`/empty).
    pub owner: String,
    /// Lowest id of the conflicting rows, used as a stable diagnostic.
    pub first_id: String,
    /// Next lowest id, which the partial index would reject on write.
    pub duplicate_id: String,
}

/// Find the first owner scope that holds two or more default accounts.
///
/// `NULL` and `""` are one scope, exactly as `COALESCE(owner, '')` in the
/// index. Ids are compared in sorted order so the diagnostic is deterministic
/// regardless of row order.
#[must_use]
pub fn default_index_violation(rows: &[AccountRow]) -> Option<DefaultIndexViolation> {
    let mut defaults: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for row in rows {
        if row.is_default {
            defaults
                .entry(normalized_owner(row.owner.as_deref()).to_owned())
                .or_default()
                .push(&row.id);
        }
    }

    defaults.into_iter().find_map(|(owner, mut ids)| {
        ids.sort_unstable();
        let first = ids.first().copied()?;
        let duplicate = ids.get(1).copied()?;
        Some(DefaultIndexViolation {
            owner,
            first_id: first.to_owned(),
            duplicate_id: duplicate.to_owned(),
        })
    })
}

/// Outcome of a request to make one account the caller's default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetDefaultDecision {
    /// No other default exists in the caller's owner scope.
    Allow,
    /// Another account in the same owner scope is already the default; the
    /// caller must clear it in the same locked transaction.
    Conflict {
        /// Normalized owner scope of the conflict.
        owner: String,
        /// Id of the existing default account.
        existing_id: String,
    },
    /// The target is absent or belongs to a different owner scope.
    InvalidTarget,
}

/// Decide whether `target_id` may become the default in `caller_owner`'s scope.
///
/// The owner is part of every comparison: two different owners may each hold a
/// default, while `NULL` and `""` collide on the single legacy scope.
#[must_use]
pub fn set_default_decision(
    rows: &[AccountRow],
    target_id: &str,
    caller_owner: Option<&str>,
) -> SetDefaultDecision {
    let scope = normalized_owner(caller_owner);
    let Some(target) = rows.iter().find(|row| row.id == target_id) else {
        return SetDefaultDecision::InvalidTarget;
    };
    if normalized_owner(target.owner.as_deref()) != scope {
        return SetDefaultDecision::InvalidTarget;
    }

    let conflict = rows.iter().find(|row| {
        row.is_default && row.id != target_id && normalized_owner(row.owner.as_deref()) == scope
    });
    match conflict {
        Some(row) => SetDefaultDecision::Conflict {
            owner: scope.to_owned(),
            existing_id: row.id.clone(),
        },
        None => SetDefaultDecision::Allow,
    }
}

// ─── T1604 — owner lock ordering ───────────────────────────────────────────

/// How one mutation acquires its owner-scope locks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerLockPlan {
    /// SQLite ignores `SELECT ... FOR UPDATE`; one `BEGIN IMMEDIATE` writer
    /// reservation serializes every owner scope.
    SqliteImmediate,
    /// Row-locking databases lock one durable mutex row per scope, in this
    /// exact (sorted, deduplicated) order.
    RowLocks {
        /// Normalized owner keys, always sorted ascending.
        owner_keys: Box<[String]>,
    },
}

/// Build the lock plan for a mutation touching `owners`.
///
/// `None` and `""` normalize to the same legacy scope, duplicates collapse,
/// and an empty request still locks the `""` scope. Sorting is what prevents
/// two multi-owner mutations (e.g. a user rename) from deadlocking when they
/// request the same scopes in opposite orders.
#[must_use]
pub fn owner_lock_plan(dialect: SqlDialect, owners: &[Option<&str>]) -> OwnerLockPlan {
    let mut keys: BTreeSet<String> = owners
        .iter()
        .map(|owner| normalized_owner(*owner).to_owned())
        .collect();
    if keys.is_empty() {
        keys.insert(String::new());
    }
    match dialect {
        SqlDialect::Sqlite => OwnerLockPlan::SqliteImmediate,
        SqlDialect::Postgresql => OwnerLockPlan::RowLocks {
            owner_keys: keys.into_iter().collect(),
        },
    }
}

// ─── T1613 — AI mode decisions ─────────────────────────────────────────────

/// The four AI operations exposed by the email routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiMode {
    /// `/summarize`: short summary of one message body.
    Summarize,
    /// `/translate`: translation into a target language.
    Translate,
    /// `/ai-reply`: drafted reply in the account's writing style.
    Reply,
    /// `/extract-style`: derive a writing-style instruction from sent mail.
    ExtractStyle,
}

impl AiMode {
    /// All modes, in a stable order for exhaustive tests.
    pub const ALL: [Self; 4] = [
        Self::Summarize,
        Self::Translate,
        Self::Reply,
        Self::ExtractStyle,
    ];

    /// Parse a route name or its short alias into a mode.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "summarize" | "summary" => Some(Self::Summarize),
            "translate" => Some(Self::Translate),
            "reply" | "ai-reply" => Some(Self::Reply),
            "style" | "extract-style" => Some(Self::ExtractStyle),
            _ => None,
        }
    }
}

/// How a request refers to an email account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountRef<'a> {
    /// No account was named; the caller's default is resolved later.
    None,
    /// An account id and the owner observed on that account row.
    Named {
        /// Requested account id.
        id: &'a str,
        /// Owner stored on the row, if any.
        owner: Option<&'a str>,
    },
}

/// Everything the pure AI decision observes about one request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AiRequest<'a> {
    /// The selected operation.
    pub mode: AiMode,
    /// Body or sample material supplied by the caller.
    pub body: &'a str,
    /// Effective owner of the caller (`""` in single-user mode).
    pub caller_owner: &'a str,
    /// Optional account named by the request.
    pub account: AccountRef<'a>,
    /// Additional user instructions; invalidate a cached generic reply.
    pub user_hint: &'a str,
    /// Message id used for AI-result cache lookups, when known.
    pub message_id: &'a str,
}

/// Endpoint family resolved before a model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointKind {
    /// Utility endpoint, preferred for all four operations.
    Utility,
    /// General-purpose fallback when no utility endpoint is configured.
    Default,
}

/// Whether an AI result cache may be consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheUse {
    /// A cached result may satisfy the request.
    Consult,
    /// The request must go to the model (a hint or account scope changed it).
    Bypass,
}

/// Why an AI request is refused before any model call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiRefusal {
    /// The request carried no usable body material.
    MissingBody,
    /// The named account belongs to another owner scope.
    ForbiddenAccount,
}

/// Pure decision for one AI request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiDecision {
    /// The request must not reach a model.
    Refused(AiRefusal),
    /// The request may proceed with this endpoint preference and cache policy.
    Proceed {
        /// First endpoint family to resolve.
        first_endpoint: EndpointKind,
        /// Whether a cached result may be reused.
        cache: CacheUse,
    },
}

/// Decide how to handle one AI request.
///
/// A named account is ownership-checked against the caller before any model
/// call. A reply with a user hint or an explicit account scope bypasses the
/// generic reply cache, because that cache cannot reflect either input.
#[must_use]
pub fn ai_decision(request: &AiRequest<'_>) -> AiDecision {
    if request.body.trim().is_empty() {
        return AiDecision::Refused(AiRefusal::MissingBody);
    }
    if let AccountRef::Named { owner, .. } = request.account
        && normalized_owner(owner) != normalized_owner(Some(request.caller_owner))
    {
        return AiDecision::Refused(AiRefusal::ForbiddenAccount);
    }

    let no_cache_id = request.message_id.is_empty();
    let cache = match request.mode {
        AiMode::Reply if !request.user_hint.is_empty() => CacheUse::Bypass,
        AiMode::Reply if matches!(request.account, AccountRef::Named { .. }) => CacheUse::Bypass,
        AiMode::Summarize | AiMode::Reply if no_cache_id => CacheUse::Bypass,
        _ => CacheUse::Consult,
    };

    AiDecision::Proceed {
        first_endpoint: EndpointKind::Utility,
        cache,
    }
}

// ─── T1614 — four-layer cache decisions ────────────────────────────────────

/// List responses live just long enough to absorb burst polls, but not long
/// enough to hide a manual flag change.
pub const LIST_TTL_SECS: u64 = 8;
/// Parsed message bodies are effectively immutable for one read session.
pub const READ_TTL_SECS: u64 = 60;
/// An idle pooled IMAP connection is recycled at this age.
pub const IMAP_IDLE_MAX_SECS: u64 = 60;
/// Maximum number of visible UIDs warmed after a list load.
pub const PREFETCH_WARM_LIMIT: usize = 6;
/// Maximum total warm-fetch bytes after a list load.
pub const PREFETCH_MAX_BYTES: usize = 192 * 1024;

/// The four stacked layers of the email read path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheLayer {
    /// Keyed list-email responses (8 seconds).
    List,
    /// Parsed per-UID message bodies (60 seconds).
    Read,
    /// Live per-owner IMAP connections recycled after 60 idle seconds.
    ImapPool,
    /// Background reads that populate the read cache after a list load.
    Prefetch,
}

impl CacheLayer {
    /// All layers, in the order they are consulted by a cold click.
    pub const ALL: [Self; 4] = [Self::List, Self::Read, Self::ImapPool, Self::Prefetch];

    /// Lifetime of an entry in this layer, in seconds. Prefetch warms the read
    /// cache, so it inherits the read TTL; the pool uses an idle timeout.
    #[must_use]
    pub const fn lifetime_secs(self) -> u64 {
        match self {
            Self::List => LIST_TTL_SECS,
            Self::Read | Self::Prefetch => READ_TTL_SECS,
            Self::ImapPool => IMAP_IDLE_MAX_SECS,
        }
    }
}

/// Whether an observed cache entry may be used at an observed age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheDecision {
    /// The entry is live and may be reused.
    Hit,
    /// No entry is stored under this key.
    Miss,
    /// The entry exists but its lifetime elapsed; drop it and refill.
    Expired,
}

/// Decide whether a layer entry is usable after `age_secs`.
///
/// No clock is read here: the caller supplies the observed age. Expiry is
/// exclusive (`age < lifetime` hits), so an entry at exactly 8 or 60 seconds
/// is stale.
#[must_use]
pub fn cache_decision(layer: CacheLayer, has_entry: bool, age_secs: u64) -> CacheDecision {
    if !has_entry {
        return CacheDecision::Miss;
    }
    if age_secs < layer.lifetime_secs() {
        CacheDecision::Hit
    } else {
        CacheDecision::Expired
    }
}

/// Bounded set of UIDs to warm after a list response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefetchPlan {
    /// UIDs to read in the background, in visible order.
    pub uids: Box<[String]>,
}

/// Choose which visible UIDs to prefetch.
///
/// Already-cached UIDs are skipped, the warm limit is respected, and the byte
/// budget is never exceeded. A missing size observation counts as zero, so a
/// caller that cannot measure a body still gets deterministic behaviour.
#[must_use]
pub fn prefetch_plan(visible: &[&str], already_cached: &[&str], sizes: &[usize]) -> PrefetchPlan {
    let mut uids = Vec::with_capacity(visible.len().min(PREFETCH_WARM_LIMIT));
    let mut bytes = 0_usize;
    for (index, uid) in visible.iter().enumerate() {
        if uids.len() >= PREFETCH_WARM_LIMIT {
            break;
        }
        if already_cached.contains(uid) {
            continue;
        }
        let size = sizes.get(index).copied().unwrap_or(0);
        if bytes.saturating_add(size) > PREFETCH_MAX_BYTES {
            continue;
        }
        bytes = bytes.saturating_add(size);
        uids.push((*uid).to_owned());
    }
    PrefetchPlan {
        uids: uids.into_boxed_slice(),
    }
}

// ─── T1622 — strict owner isolation on every endpoint ──────────────────────

/// Every email endpoint that touches an account, a message or a cached AI
/// result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EmailEndpoint {
    /// List configured accounts for the caller.
    AccountList,
    /// Create an account under the caller's owner scope.
    AccountCreate,
    /// Update an account's settings or credentials.
    AccountUpdate,
    /// Delete an account.
    AccountDelete,
    /// Make one account the owner's default.
    SetDefault,
    /// List IMAP folders.
    ListFolders,
    /// List messages in a folder.
    ListEmails,
    /// Read one message body.
    ReadEmail,
    /// Search messages.
    SearchEmails,
    /// Send a message.
    SendEmail,
    /// Change message flags, move or delete messages.
    ChangeFlags,
    /// Generate a draft reply.
    AiReply,
    /// Generate a summary.
    Summarize,
    /// Translate a body.
    Translate,
    /// Extract a writing style.
    ExtractStyle,
    /// The sessionless OAuth callback.
    OAuthCallback,
}

impl EmailEndpoint {
    /// All endpoints, for exhaustive isolation tests.
    pub const ALL: [Self; 16] = [
        Self::AccountList,
        Self::AccountCreate,
        Self::AccountUpdate,
        Self::AccountDelete,
        Self::SetDefault,
        Self::ListFolders,
        Self::ListEmails,
        Self::ReadEmail,
        Self::SearchEmails,
        Self::SendEmail,
        Self::ChangeFlags,
        Self::AiReply,
        Self::Summarize,
        Self::Translate,
        Self::ExtractStyle,
        Self::OAuthCallback,
    ];
}

/// The guard every email endpoint must use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointGuard {
    /// Authenticate *and* check the row's owner. A bare `require_user` is not
    /// sufficient for any endpoint.
    OwnerIsolated,
}

/// Guard required by an endpoint.
#[must_use]
pub const fn endpoint_guard(_endpoint: EmailEndpoint) -> EndpointGuard {
    EndpointGuard::OwnerIsolated
}

/// Where the caller's identity comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Principal<'a> {
    /// Single-user / unconfigured mode: no named owner.
    SingleUser,
    /// An authenticated named owner.
    User(&'a str),
    /// OAuth callback: no session at all, identity from a validated `state`.
    ValidatedState {
        /// Owner carried by the signed state token.
        owner: &'a str,
    },
}

impl Principal<'_> {
    /// Effective owner used for every row comparison.
    #[must_use]
    pub const fn effective_owner(&self) -> &str {
        match self {
            Self::SingleUser => "",
            Self::User(owner) | Self::ValidatedState { owner } => owner,
        }
    }
}

/// Observed ownership of the row an endpoint is about to touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowOwner<'a> {
    /// Stored owner; `None` and `""` are the shared legacy scope.
    pub owner: Option<&'a str>,
    /// Mailbox identities on a legacy (ownerless) row.
    ///
    /// Python's `_account_visible_to_owner` (`routes/email_helpers.py:499`)
    /// grants a named caller access when it equals the row's `imap_user` or
    /// `from_address` — legacy rows are deliberately excluded from the owner
    /// backfill, so this is the ONLY way their real owner can read them. A
    /// critic found that ignoring this field locked legitimate owners out;
    /// the match must be exact, and a row with no match is still denied to
    /// every named caller (stricter than `require_user`).
    pub mailbox_logins: &'a [&'a str],
}

/// Why an endpoint denied access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationDenial {
    /// A signed state is proof for the callback only, never a session.
    NoSession,
    /// The row's owner differs from the caller's scope, or the row is shared
    /// and the named caller matches none of its mailbox identities.
    NotOwner {
        /// Normalized owner of the row.
        owner: String,
    },
}

/// Outcome of an endpoint's owner check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsolationDecision {
    /// The caller may proceed.
    Allow,
    /// The caller must not see or mutate this row.
    Deny(IsolationDenial),
}

/// Check owner isolation for one endpoint, principal and row.
///
/// This is stricter than `require_user` for a *named caller with no mailbox
/// match*: authentication alone never exposes a shared/ownerless row to them.
/// A named caller whose identity equals `imap_user` or `from_address` **is**
/// allowed — Python's `_account_visible_to_owner`
/// (`routes/email_helpers.py:488-505`) is the only way a legacy row's real
/// owner can read it, and that is exactly what [`RowOwner::mailbox_logins`]
/// carries. Only the callback accepts a sessionless principal, and even there
/// the owner from the signed state must match the row.
#[must_use]
pub fn endpoint_isolation(
    endpoint: EmailEndpoint,
    principal: &Principal<'_>,
    row: &RowOwner<'_>,
) -> IsolationDecision {
    let from_state = matches!(principal, Principal::ValidatedState { .. });
    if from_state != (endpoint == EmailEndpoint::OAuthCallback) {
        return IsolationDecision::Deny(IsolationDenial::NoSession);
    }

    let caller = principal.effective_owner();
    let row_owner = normalized_owner(row.owner);
    let allowed = if row_owner.is_empty() {
        // A legacy ownerless row is visible in single-user mode, or to a named
        // caller whose identity is one of the row's mailbox logins — Python's
        // _account_visible_to_owner. A named caller with NO mailbox match is
        // still denied (stricter than require_user).
        caller.is_empty() || (!caller.is_empty() && row.mailbox_logins.contains(&caller))
    } else {
        caller == row_owner
    };
    if allowed {
        IsolationDecision::Allow
    } else {
        IsolationDecision::Deny(IsolationDenial::NotOwner {
            owner: row_owner.to_owned(),
        })
    }
}

// ─── T1623 — sessionless OAuth callback with signed state ──────────────────

/// Identity and nonce carried by a validated OAuth state token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedState {
    /// Account the flow was initiated for.
    pub account_id: String,
    /// Owner who initiated the flow.
    pub owner: String,
    /// Per-flow nonce, so two states for the same account differ.
    pub nonce: String,
}

const STATE_VERSION: &str = "v1";

fn push_state_field(out: &mut String, value: &str) {
    out.push_str(&value.len().to_string());
    out.push(':');
    out.push_str(value);
}

fn take_state_field(input: &str) -> Option<(&str, &str)> {
    let colon = input.find(':')?;
    let length: usize = input[..colon].parse().ok()?;
    let start = colon.checked_add(1)?;
    let end = start.checked_add(length)?;
    let value = input.get(start..end)?;
    Some((value, &input[end..]))
}

fn parse_state_payload(payload: &str) -> Option<SignedState> {
    let mut rest = payload.strip_prefix(STATE_VERSION)?.strip_prefix('|')?;
    let (account_id, tail) = take_state_field(rest)?;
    rest = tail.strip_prefix('|')?;
    let (owner, tail) = take_state_field(rest)?;
    rest = tail.strip_prefix('|')?;
    let (nonce, tail) = take_state_field(rest)?;
    if !tail.is_empty() {
        return None;
    }
    Some(SignedState {
        account_id: account_id.to_owned(),
        owner: owner.to_owned(),
        nonce: nonce.to_owned(),
    })
}

/// Mint an HMAC-signed, base64url-encoded OAuth state token.
///
/// The nonce is injected by the caller (this crate never touches an RNG or a
/// clock). Length-prefixed fields make the payload injective, so no value can
/// smuggle a separator into another field.
#[must_use]
pub fn make_oauth_state(account_id: &str, owner: &str, nonce: &str, key: &[u8]) -> String {
    let mut payload = String::from(STATE_VERSION);
    payload.push('|');
    push_state_field(&mut payload, account_id);
    payload.push('|');
    push_state_field(&mut payload, owner);
    payload.push('|');
    push_state_field(&mut payload, nonce);

    let signature = to_hex(&hmac_sha256(key, payload.as_bytes()));
    let mut token = payload;
    token.push('|');
    token.push_str(&signature);
    b64url_encode(token.as_bytes())
}

/// Verify an OAuth state token's HMAC signature.
///
/// Returns the decoded identity only for a well-formed token with a valid
/// signature under `key`. Missing, malformed, tampered or foreign-signed
/// tokens are all refused (`None`), never partially trusted.
#[must_use]
pub fn verify_oauth_state(token: &str, key: &[u8]) -> Option<SignedState> {
    let decoded = b64url_decode(token)?;
    let text = std::str::from_utf8(&decoded).ok()?;
    let separator = text.rfind('|')?;
    let (payload, signature) = text.split_at(separator);
    let signature = signature.strip_prefix('|')?;
    if signature.len() != 64 || !signature.bytes().all(is_lowercase_hex) {
        return None;
    }
    let expected = to_hex(&hmac_sha256(key, payload.as_bytes()));
    if !constant_time_eq(signature.as_bytes(), expected.as_bytes()) {
        return None;
    }
    parse_state_payload(payload)
}

/// Decision for a sessionless OAuth callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OAuthCallbackDecision {
    /// Google reported an error before a code was issued.
    ProviderError,
    /// No authorization code or no state was supplied.
    MissingCodeOrState,
    /// State was supplied but is missing, malformed, tampered or wrongly keyed.
    InvalidState,
    /// Signed state names an owner other than the target row's owner.
    OwnerMismatch,
    /// The flow is validated; the caller may exchange the code.
    Accepted {
        /// Account id bound into the state token.
        account_id: String,
        /// Owner bound into the state token.
        owner: String,
    },
}

/// Minimum HMAC key length, from Python's random 32-byte Fernet key
/// (`routes/email_helpers.py:68-99`). Both auth-exempt callback paths must
/// refuse a shorter key or the state becomes forgeable.
pub const OAUTH_KEY_MIN_BYTES: usize = 32;

/// Decide whether an OAuth callback may proceed without a session.
///
/// No session is consulted: the signed `state` is the only authority. A
/// provider error, missing code/state, invalid signature or owner mismatch
/// refuses the token write. `account_owner` is the owner observed on the
/// target row, supplied by the caller from storage.
#[must_use]
pub fn oauth_callback_decision(
    code: Option<&str>,
    state: Option<&str>,
    provider_error: Option<&str>,
    account_owner: Option<&str>,
    key: &[u8],
) -> OAuthCallbackDecision {
    if provider_error.is_some() {
        return OAuthCallbackDecision::ProviderError;
    }
    let (Some(code), Some(state)) = (code, state) else {
        return OAuthCallbackDecision::MissingCodeOrState;
    };
    if code.is_empty() || state.is_empty() {
        return OAuthCallbackDecision::MissingCodeOrState;
    }
    // The twin callback in email_lifecycle.rs refuses a weak key, but this
    // one did not — an unset config key (&[]) let an attacker mint a valid
    // state with the public make_oauth_state and write another user's tokens
    // through the auth-exempt callback. Both paths must use the same guard.
    if key.len() < OAUTH_KEY_MIN_BYTES {
        return OAuthCallbackDecision::InvalidState;
    }
    let Some(signed) = verify_oauth_state(state, key) else {
        return OAuthCallbackDecision::InvalidState;
    };

    let row_owner = normalized_owner(account_owner);
    // Python's callback rejects only when BOTH the signed owner and the row
    // owner are set and differ (email_routes.py:6097). For a legacy ownerless
    // row, the signed state plus the mailbox-identity check is the safeguard.
    let owners_match = row_owner.is_empty() || signed.owner == row_owner;
    if !owners_match {
        return OAuthCallbackDecision::OwnerMismatch;
    }

    OAuthCallbackDecision::Accepted {
        account_id: signed.account_id,
        owner: signed.owner,
    }
}
