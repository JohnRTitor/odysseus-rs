//! Pure tail-of-project policy decisions for backup import, cleanup preview,
//! TTS/STT provider selection and signature verification.
//!
//! Ports the decision halves of `routes/backup_routes.py`,
//! `src/cleanup_service.py`, `services/tts/tts_service.py`,
//! `services/stt/stt_service.py` and `routes/signature_routes.py`. This module
//! performs no IO, reads no clock, spawns nothing and makes no network calls:
//! callers pass in the rows, byte slices and settings they observed and apply
//! the returned decisions. It is deliberately std-only.
//!
//! Four properties are structural rather than conventional:
//!
//! * Every backup dedup key carries the **owner**, so an identical skill or
//!   memory belonging to another user can never suppress the importer's row.
//! * [`cleanup_preview`] takes an immutable session slice and returns inert
//!   descriptions. It has no way to delete anything; deletion is a separate
//!   decision the caller must act on.
//! * A TTS cache key is exactly `sha256(provider|model|voice|speed|text)`, and
//!   the cache extension is derived from the audio's magic bytes, never from
//!   the requested output format.
//! * Signature verification returns `Ok` only for a strict, size-bounded,
//!   PNG-headed payload; every malformed or unknown input is `Err`.

#![deny(missing_docs)]

use std::{collections::BTreeSet, error::Error, fmt};

// ─── SHA-256 and formatting helpers ──────────────────────────────────────────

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
///
/// Kept in `std` only: the services crate declares no crypto dependency. Tests
/// pin the FIPS vectors below, plus the Python cache-key oracle.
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

/// Lowercase hex encoding of a digest.
fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(DIGITS[(byte >> 4) as usize]));
        out.push(char::from(DIGITS[(byte & 0x0f) as usize]));
    }
    out
}

/// Lowercase hex SHA-256 of a byte slice.
#[must_use]
pub fn sha256_hex(data: &[u8]) -> String {
    to_hex(&sha256(data))
}

/// Python's `str(float)` for the finite values settings can hold, including
/// the explicit exponent sign and two-digit exponent Python prints.
#[must_use]
pub fn python_float_str(value: f64) -> String {
    if value.is_nan() {
        return "nan".to_owned();
    }
    if value == f64::INFINITY {
        return "inf".to_owned();
    }
    if value == f64::NEG_INFINITY {
        return "-inf".to_owned();
    }
    let rendered = format!("{value:?}");
    let Some((mantissa, exponent)) = rendered.split_once('e') else {
        return rendered;
    };
    let negative = exponent.starts_with('-');
    let digits = exponent.strip_prefix('-').unwrap_or(exponent);
    let padded = if digits.len() < 2 {
        format!("0{digits}")
    } else {
        digits.to_owned()
    };
    format!("{mantissa}e{}{padded}", if negative { '-' } else { '+' })
}

fn round_2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

// ─── Backup export/import dedup (T2305) ──────────────────────────────────────

/// The backup file format version written by `/api/export`.
pub const BACKUP_FORMAT_VERSION: u8 = 1;

/// Which field of an incoming row a [`DedupKey`] identifies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DedupField {
    /// A memory's whitespace-trimmed, lowercased text.
    MemoryText,
    /// A skill's stored id.
    SkillId,
    /// A skill's stored name.
    SkillName,
    /// A skill's title (or description, or name), trimmed and lowercased.
    SkillTitle,
}

/// An owner-scoped identity used by backup import dedup.
///
/// The owner is a field of the key, not an external filter: two users' rows
/// with the same text, id, name or title produce different keys. A member of
/// the import set therefore cannot be suppressed by another tenant's row even
/// if a caller builds the index over the entire store.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DedupKey {
    owner: String,
    field: DedupField,
    value: String,
}

impl DedupKey {
    /// Build a key from an owner, a field and a field value.
    #[must_use]
    pub fn new(owner: &str, field: DedupField, value: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            field,
            value: value.to_owned(),
        }
    }

    /// Key for a memory row (`owner` plus `text.strip().lower()`).
    #[must_use]
    pub fn memory(owner: &str, text: &str) -> Self {
        Self::new(owner, DedupField::MemoryText, &normalize_dedup_text(text))
    }

    /// Key for one field of a skill row.
    #[must_use]
    pub fn skill(owner: &str, field: DedupField, value: &str) -> Self {
        Self::new(owner, field, value)
    }

    /// The owner this key belongs to.
    #[must_use]
    pub fn owner(&self) -> &str {
        self.owner.as_str()
    }

    /// The field this key identifies.
    #[must_use]
    pub const fn field(&self) -> DedupField {
        self.field
    }

    /// The normalised field value.
    #[must_use]
    pub fn value(&self) -> &str {
        self.value.as_str()
    }
}

/// Python's `str(value).strip().lower()` for dedup comparisons.
#[must_use]
pub fn normalize_dedup_text(value: &str) -> String {
    value.trim().to_lowercase()
}

/// A memory already present in the store, with its real owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRow {
    /// Owner of the stored row; may be empty in single-user mode.
    pub owner: String,
    /// Stored memory text.
    pub text: String,
}

impl MemoryRow {
    /// Build a stored memory row.
    #[must_use]
    pub fn new(owner: &str, text: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            text: text.to_owned(),
        }
    }
}

/// A memory supplied by the backup file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncomingMemory {
    /// Owner carried by the backup entry, when present.
    pub owner: Option<String>,
    /// Incoming memory text.
    pub text: String,
}

impl IncomingMemory {
    /// Build an incoming memory from text and an optional owner.
    #[must_use]
    pub fn new(text: &str, owner: Option<&str>) -> Self {
        Self {
            owner: owner.map(str::to_owned),
            text: text.to_owned(),
        }
    }

    /// Python's `if user and not mem.get("owner"): mem["owner"] = user`.
    #[must_use]
    pub fn resolved_owner(&self, importing_user: &str) -> String {
        self.owner
            .as_deref()
            .filter(|owner| !owner.is_empty())
            .unwrap_or(importing_user)
            .to_owned()
    }
}

/// A memory accepted by the import decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryImport {
    /// Owner assigned to the accepted row.
    pub owner: String,
    /// Text stored verbatim, as Python appends the incoming row unchanged.
    pub text: String,
}

/// A skill already present in the store, with its real owner.
///
/// `title` is the stored title-or-description already resolved by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillRow {
    /// Owner of the stored row; may be empty in single-user mode.
    pub owner: String,
    /// Stored skill id.
    pub id: String,
    /// Stored skill name.
    pub name: String,
    /// Stored skill title or description.
    pub title: String,
}

impl SkillRow {
    /// Build a stored skill row.
    #[must_use]
    pub fn new(owner: &str, id: &str, name: &str, title: &str) -> Self {
        Self {
            owner: owner.to_owned(),
            id: id.to_owned(),
            name: name.to_owned(),
            title: title.to_owned(),
        }
    }
}

/// A skill supplied by the backup file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IncomingSkill {
    /// Backup `id`, when present.
    pub id: Option<String>,
    /// Backup `name`, when present.
    pub name: Option<String>,
    /// Backup `title`, when present.
    pub title: Option<String>,
    /// Backup `description`, when present.
    pub description: Option<String>,
    /// Owner carried by the backup entry, when present.
    pub owner: Option<String>,
}

impl IncomingSkill {
    /// Python's `skill.get("id") or skill.get("name")`.
    #[must_use]
    pub fn resolved_id(&self) -> Option<&str> {
        self.id
            .as_deref()
            .filter(|id| !id.is_empty())
            .or_else(|| self.name.as_deref().filter(|name| !name.is_empty()))
    }

    /// Python's `skill.get("title") or skill.get("description") or skill.get("name")`, trimmed.
    #[must_use]
    pub fn resolved_title(&self) -> Option<&str> {
        self.title
            .as_deref()
            .filter(|title| !title.is_empty())
            .or_else(|| {
                self.description
                    .as_deref()
                    .filter(|description| !description.is_empty())
            })
            .or_else(|| self.name.as_deref().filter(|name| !name.is_empty()))
            .map(str::trim)
            .filter(|title| !title.is_empty())
    }

    /// Python's `if user and not owner: owner = user`.
    #[must_use]
    pub fn resolved_owner(&self, importing_user: &str) -> String {
        self.owner
            .as_deref()
            .filter(|owner| !owner.is_empty())
            .unwrap_or(importing_user)
            .to_owned()
    }
}

/// A skill accepted by the import decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillImport {
    /// Owner assigned to the accepted row.
    pub owner: String,
    /// Trimmed title passed to `add_skill`.
    pub title: String,
    /// Result id reported by `add_skill`, when it returns one.
    pub id: Option<String>,
    /// Result name reported by `add_skill`, when it returns one.
    pub name: Option<String>,
    /// Description from the backup entry.
    pub description: Option<String>,
}

/// Decision for one incoming memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryAction {
    /// Append this row under the resolved owner.
    Import,
    /// The importing user already has this text, or it is empty.
    Skip,
}

/// Decision for one incoming skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAction {
    /// Pass this skill to `add_skill`.
    Import,
    /// The importing user already has this id, name or title.
    Duplicate,
    /// No usable title; Python skips the row before any dedup check.
    Invalid,
}

/// Owner-scoped backup import dedup state.
///
/// Build it from *all* stored rows: keys carry each row's own owner, so another
/// tenant's data is retained but can never suppress this user's import.
#[derive(Debug, Clone)]
pub struct BackupDedup {
    owner: String,
    keys: BTreeSet<DedupKey>,
}

impl BackupDedup {
    /// Index every stored row under its own owner for an import by `owner`.
    #[must_use]
    pub fn new(owner: &str, memories: &[MemoryRow], skills: &[SkillRow]) -> Self {
        let mut keys = BTreeSet::new();
        for memory in memories {
            keys.insert(DedupKey::memory(&memory.owner, &memory.text));
        }
        for skill in skills {
            if !skill.id.is_empty() {
                keys.insert(DedupKey::skill(
                    &skill.owner,
                    DedupField::SkillId,
                    &skill.id,
                ));
            }
            if !skill.name.is_empty() {
                keys.insert(DedupKey::skill(
                    &skill.owner,
                    DedupField::SkillName,
                    &skill.name,
                ));
            }
            keys.insert(DedupKey::skill(
                &skill.owner,
                DedupField::SkillTitle,
                &normalize_dedup_text(&skill.title),
            ));
        }
        Self {
            owner: owner.to_owned(),
            keys,
        }
    }

    /// The identity of the user performing the import.
    #[must_use]
    pub fn owner(&self) -> &str {
        self.owner.as_str()
    }

    /// Decide whether one incoming memory may be imported.
    #[must_use]
    pub fn memory_action(&self, incoming: &IncomingMemory) -> MemoryAction {
        if incoming.text.trim().is_empty() {
            return MemoryAction::Skip;
        }
        let owner = incoming.resolved_owner(&self.owner);
        if self
            .keys
            .contains(&DedupKey::memory(&owner, &incoming.text))
        {
            MemoryAction::Skip
        } else {
            MemoryAction::Import
        }
    }

    /// Decide whether one incoming skill may be imported.
    #[must_use]
    pub fn skill_action(&self, incoming: &IncomingSkill) -> SkillAction {
        let Some(title) = incoming.resolved_title() else {
            return SkillAction::Invalid;
        };
        let owner = incoming.resolved_owner(&self.owner);
        if let Some(id) = incoming.resolved_id()
            && self
                .keys
                .contains(&DedupKey::skill(&owner, DedupField::SkillId, id))
        {
            return SkillAction::Duplicate;
        }
        if let Some(name) = incoming.name.as_deref().filter(|name| !name.is_empty())
            && self
                .keys
                .contains(&DedupKey::skill(&owner, DedupField::SkillName, name))
        {
            return SkillAction::Duplicate;
        }
        if self.keys.contains(&DedupKey::skill(
            &owner,
            DedupField::SkillTitle,
            &normalize_dedup_text(title),
        )) {
            return SkillAction::Duplicate;
        }
        SkillAction::Import
    }

    /// Record an accepted memory so later rows in the same file dedup against it.
    pub fn record_memory(&mut self, imported: &MemoryImport) {
        self.keys
            .insert(DedupKey::memory(&imported.owner, &imported.text));
    }

    /// Record the identity `add_skill` reported for an accepted skill.
    pub fn record_skill(&mut self, imported: &SkillImport) {
        let owner = &imported.owner;
        if let Some(id) = imported.id.as_deref().filter(|id| !id.is_empty()) {
            self.keys
                .insert(DedupKey::skill(owner, DedupField::SkillId, id));
        }
        if let Some(name) = imported.name.as_deref().filter(|name| !name.is_empty()) {
            self.keys
                .insert(DedupKey::skill(owner, DedupField::SkillName, name));
        }
        self.keys.insert(DedupKey::skill(
            owner,
            DedupField::SkillTitle,
            &normalize_dedup_text(&imported.title),
        ));
    }
}

/// Accepted memories and counts from one import pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryPlan {
    accepted: Vec<MemoryImport>,
    skipped: usize,
}

impl MemoryPlan {
    /// Rows the importer should append to the full store.
    #[must_use]
    pub fn accepted(&self) -> &[MemoryImport] {
        &self.accepted
    }

    /// Rows dropped as duplicates or empty text.
    #[must_use]
    pub const fn skipped(&self) -> usize {
        self.skipped
    }

    /// The full store after merging, preserving every other tenant's rows.
    #[must_use]
    pub fn merged_with(&self, existing: &[MemoryRow]) -> Vec<MemoryRow> {
        let mut rows: Vec<MemoryRow> = existing.to_vec();
        rows.extend(self.accepted.iter().map(|row| MemoryRow {
            owner: row.owner.clone(),
            text: row.text.clone(),
        }));
        rows
    }

    /// Consume the plan and return the accepted rows.
    #[must_use]
    pub fn into_accepted(self) -> Vec<MemoryImport> {
        self.accepted
    }
}

/// Decide a whole memory import in backup-file order.
#[must_use]
pub fn memory_import_plan(
    importing_user: &str,
    existing: &[MemoryRow],
    incoming: &[IncomingMemory],
) -> MemoryPlan {
    let mut dedup = BackupDedup::new(importing_user, existing, &[]);
    let mut accepted = Vec::new();
    let mut skipped = 0;
    for row in incoming {
        if dedup.memory_action(row) == MemoryAction::Import {
            let imported = MemoryImport {
                owner: row.resolved_owner(importing_user),
                text: row.text.clone(),
            };
            dedup.record_memory(&imported);
            accepted.push(imported);
        } else {
            skipped += 1;
        }
    }
    MemoryPlan { accepted, skipped }
}

/// Accepted skills and counts from one import pass.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SkillPlan {
    accepted: Vec<SkillImport>,
    skipped: usize,
}

impl SkillPlan {
    /// Skills the importer should pass to `add_skill`.
    #[must_use]
    pub fn accepted(&self) -> &[SkillImport] {
        &self.accepted
    }

    /// Rows dropped as duplicates or for having no title.
    #[must_use]
    pub const fn skipped(&self) -> usize {
        self.skipped
    }

    /// Consume the plan and return the accepted skills.
    #[must_use]
    pub fn into_accepted(self) -> Vec<SkillImport> {
        self.accepted
    }
}

/// Decide a whole skill import in backup-file order.
///
/// The plan uses each incoming row's own id/name as the identity recorded for
/// dedup. If the caller's `add_skill` allocates different values, it must also
/// call [`BackupDedup::record_skill`] with the returned identity.
#[must_use]
pub fn skill_import_plan(
    importing_user: &str,
    existing: &[SkillRow],
    incoming: &[IncomingSkill],
) -> SkillPlan {
    let mut dedup = BackupDedup::new(importing_user, &[], existing);
    let mut accepted = Vec::new();
    let mut skipped = 0;
    for row in incoming {
        if dedup.skill_action(row) != SkillAction::Import {
            skipped += 1;
            continue;
        }
        let imported = SkillImport {
            owner: row.resolved_owner(importing_user),
            title: row.resolved_title().unwrap_or_default().to_owned(),
            id: row.id.clone(),
            name: row.name.clone(),
            description: row.description.clone(),
        };
        dedup.record_skill(&imported);
        accepted.push(imported);
    }
    SkillPlan { accepted, skipped }
}

// ─── Cleanup preview (T2306) ─────────────────────────────────────────────────

/// Sessions older than this many days are archive candidates.
pub const ARCHIVE_AFTER_DAYS: u64 = 7;
/// Archived sessions older than this many days are deletion candidates.
pub const DELETE_AFTER_DAYS: u64 = 14;
/// Sessions with at least this many messages are never deleted.
pub const MIN_MESSAGES_TO_KEEP: u32 = 20;
/// This many most-recent sessions are never deleted.
pub const PRESERVE_RECENT_COUNT: usize = 10;
/// Bytes attributed to each message when estimating freed space.
pub const ESTIMATED_MESSAGE_SIZE_BYTES: u64 = 512;
/// Names containing one of these keywords are preserved.
pub const PROTECTED_KEYWORDS: [&str; 5] =
    ["important", "remember", "save this", "keep", "bookmark"];

/// Scope of a cleanup operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerFilter<'a> {
    /// Auth-disabled / single-user mode: every session is in scope.
    All,
    /// Strict equality: only sessions with this exact owner are in scope.
    ///
    /// Null-owner rows are deliberately excluded, matching Python's fixed
    /// `_apply_owner_filter` (the old null-OR predicate was a cross-tenant bug).
    Owner(&'a str),
}

impl OwnerFilter<'_> {
    /// Whether a session is in scope.
    #[must_use]
    pub fn includes(&self, session: &CleanupSession) -> bool {
        match self {
            Self::All => true,
            Self::Owner(owner) => session.owner.as_deref() == Some(*owner),
        }
    }
}

/// A session snapshot supplied by the caller; no clock or database is read here.
///
/// `days_since_access` is the whole-day age the caller observed for
/// `last_accessed`. The input slice to [`cleanup_preview`] must be in the
/// `created_at DESC` order Python uses to find the most recent sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupSession {
    /// Session id.
    pub id: String,
    /// Session name, when it has one.
    pub name: Option<String>,
    /// Row owner, when the deployment has owners.
    pub owner: Option<String>,
    /// Whole days since the session was last accessed.
    pub days_since_access: u64,
    /// Message count stored on the session row.
    pub message_count: u32,
    /// Whether the session is already archived.
    pub archived: bool,
    /// Whether the session was marked important.
    pub important: bool,
}

impl CleanupSession {
    /// Build a session snapshot.
    #[must_use]
    pub fn new(
        id: &str,
        name: Option<&str>,
        owner: Option<&str>,
        days_since_access: u64,
        message_count: u32,
        archived: bool,
        important: bool,
    ) -> Self {
        Self {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            owner: owner.map(str::to_owned),
            days_since_access,
            message_count,
            archived,
            important,
        }
    }

    /// Whether the name contains a protected keyword; returns the first match.
    #[must_use]
    pub fn protected_keyword(&self) -> Option<&'static str> {
        let name = self.name.as_deref()?.to_lowercase();
        PROTECTED_KEYWORDS
            .iter()
            .copied()
            .find(|keyword| name.contains(keyword))
    }
}

/// Whether an inactive session should be archived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveDecision {
    /// Set `archived = true` on this session.
    Archive,
    /// Leave the session alone.
    Keep,
}

/// Position of a session in the owner-scoped created-descending order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recency {
    /// One of the first [`PRESERVE_RECENT_COUNT`] sessions.
    Recent,
    /// Outside the preserved recent window.
    Older,
}

/// Why a deletion candidate was kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreserveReason {
    /// The caller's owner filter does not match this row.
    OutOfScope,
    /// Part of the most recent sessions.
    RecentSession,
    /// Has at least [`MIN_MESSAGES_TO_KEEP`] messages.
    TooManyMessages,
    /// Its name contains this protected keyword.
    ProtectedKeyword(&'static str),
}

impl PreserveReason {
    /// The reason string Python writes into its preview row.
    #[must_use]
    pub fn message(self) -> String {
        match self {
            Self::OutOfScope => "session is not owned by the caller".to_owned(),
            Self::RecentSession => format!("part of last {PRESERVE_RECENT_COUNT} sessions"),
            Self::TooManyMessages => format!("has {MIN_MESSAGES_TO_KEEP}+ messages"),
            Self::ProtectedKeyword(keyword) => format!("contains keyword: {keyword}"),
        }
    }
}

/// Decision for a row that passed the deletion candidate query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionDecision {
    /// Delete this session.
    Delete,
    /// Keep it for this reason.
    Preserved(PreserveReason),
}

/// Pure archive decision for one session.
#[must_use]
pub fn archive_decision(session: &CleanupSession, scope: OwnerFilter<'_>) -> ArchiveDecision {
    if scope.includes(session)
        && !session.archived
        && session.days_since_access > ARCHIVE_AFTER_DAYS
    {
        ArchiveDecision::Archive
    } else {
        ArchiveDecision::Keep
    }
}

/// Pure deletion decision for one deletion candidate.
#[must_use]
pub fn deletion_decision(
    session: &CleanupSession,
    recency: Recency,
    scope: OwnerFilter<'_>,
) -> DeletionDecision {
    if !scope.includes(session) {
        return DeletionDecision::Preserved(PreserveReason::OutOfScope);
    }
    if recency == Recency::Recent {
        return DeletionDecision::Preserved(PreserveReason::RecentSession);
    }
    if session.message_count >= MIN_MESSAGES_TO_KEEP {
        return DeletionDecision::Preserved(PreserveReason::TooManyMessages);
    }
    if let Some(keyword) = session.protected_keyword() {
        return DeletionDecision::Preserved(PreserveReason::ProtectedKeyword(keyword));
    }
    DeletionDecision::Delete
}

/// Shared preview fields for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPreview {
    /// Session id.
    pub id: String,
    /// Session name, when it has one.
    pub name: Option<String>,
    /// Observed whole-day age.
    pub days_since_access: u64,
    /// Message count.
    pub message_count: u32,
}

impl SessionPreview {
    fn from_session(session: &CleanupSession) -> Self {
        Self {
            id: session.id.clone(),
            name: session.name.clone(),
            days_since_access: session.days_since_access,
            message_count: session.message_count,
        }
    }
}

/// A session the preview says would be deleted.
#[derive(Debug, Clone, PartialEq)]
pub struct DeletionPreview {
    /// The session being described.
    pub session: SessionPreview,
    /// `message_count * 512 / 1024`, rounded to two decimals.
    pub estimated_size_kb: f64,
}

/// A candidate the preview says would be preserved, with the reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedPreview {
    /// The session being described.
    pub session: SessionPreview,
    /// Why cleanup would leave it alone.
    pub reason: PreserveReason,
}

/// Inert description of the cleanup that *would* happen.
///
/// There is no delete method on this type and [`cleanup_preview`] accepts only
/// an immutable slice: producing a preview cannot change a session.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CleanupPreview {
    sessions_to_archive: Vec<SessionPreview>,
    sessions_to_delete: Vec<DeletionPreview>,
    preserved_sessions: Vec<PreservedPreview>,
    estimated_space_freed_bytes: u64,
}

impl CleanupPreview {
    /// Sessions that would be archived.
    #[must_use]
    pub fn sessions_to_archive(&self) -> &[SessionPreview] {
        &self.sessions_to_archive
    }

    /// Sessions that would be deleted.
    #[must_use]
    pub fn sessions_to_delete(&self) -> &[DeletionPreview] {
        &self.sessions_to_delete
    }

    /// Candidates that would be preserved, each with its reason.
    #[must_use]
    pub fn preserved_sessions(&self) -> &[PreservedPreview] {
        &self.preserved_sessions
    }

    /// Sum of `message_count * 512` over the deletion candidates.
    #[must_use]
    pub const fn estimated_space_freed_bytes(&self) -> u64 {
        self.estimated_space_freed_bytes
    }

    /// Python's preview value: freed bytes in MiB, rounded to two decimals.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only MiB estimate; Python divides ints into f64 too"
    )]
    pub fn estimated_space_freed_mb(&self) -> f64 {
        round_2(self.estimated_space_freed_bytes as f64 / (1024.0 * 1024.0))
    }

    /// Unrounded MiB value, as returned by Python's cleanup operation.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "display-only MiB estimate; Python divides ints into f64 too"
    )]
    pub fn exact_space_freed_mb(&self) -> f64 {
        self.estimated_space_freed_bytes as f64 / (1024.0 * 1024.0)
    }
}

/// Build a cleanup preview without changing any session.
///
/// `sessions` must be in `created_at DESC` order: the first
/// [`PRESERVE_RECENT_COUNT`] owner-scoped rows form the protected recent set.
#[must_use]
pub fn cleanup_preview(sessions: &[CleanupSession], scope: OwnerFilter<'_>) -> CleanupPreview {
    let scoped: Vec<&CleanupSession> = sessions
        .iter()
        .filter(|session| scope.includes(session))
        .collect();
    let recent_ids: BTreeSet<&str> = scoped
        .iter()
        .take(PRESERVE_RECENT_COUNT)
        .map(|session| session.id.as_str())
        .collect();

    let sessions_to_archive: Vec<SessionPreview> = scoped
        .iter()
        .filter(|session| !session.archived && session.days_since_access > ARCHIVE_AFTER_DAYS)
        .map(|session| SessionPreview::from_session(session))
        .collect();

    let mut sessions_to_delete = Vec::new();
    let mut preserved_sessions = Vec::new();
    let mut estimated_space_freed_bytes = 0_u64;
    for session in &scoped {
        if !session.archived
            || session.days_since_access <= DELETE_AFTER_DAYS
            || session.important
            || session.message_count >= MIN_MESSAGES_TO_KEEP
        {
            continue;
        }
        let recency = if recent_ids.contains(session.id.as_str()) {
            Recency::Recent
        } else {
            Recency::Older
        };
        let preview = SessionPreview::from_session(session);
        match deletion_decision(session, recency, scope) {
            DeletionDecision::Delete => {
                let bytes = u64::from(session.message_count) * ESTIMATED_MESSAGE_SIZE_BYTES;
                estimated_space_freed_bytes = estimated_space_freed_bytes.saturating_add(bytes);
                sessions_to_delete.push(DeletionPreview {
                    session: preview,
                    #[expect(
                        clippy::cast_precision_loss,
                        reason = "display-only KB estimate; Python divides ints into f64 too"
                    )]
                    estimated_size_kb: round_2(bytes as f64 / 1024.0),
                });
            }
            DeletionDecision::Preserved(reason) => {
                preserved_sessions.push(PreservedPreview {
                    session: preview,
                    reason,
                });
            }
        }
    }

    CleanupPreview {
        sessions_to_archive,
        sessions_to_delete,
        preserved_sessions,
        estimated_space_freed_bytes,
    }
}

// ─── TTS provider, cache and eviction decisions (T2309) ──────────────────────

/// The four TTS providers accepted by `services/tts/tts_service.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TtsProvider {
    /// No synthesis, either by configuration or by malformed input.
    Disabled,
    /// Client-side Web Speech API; no server synthesis.
    Browser,
    /// Local Kokoro-82M pipeline.
    Local,
    /// OpenAI-compatible endpoint with this endpoint id.
    Endpoint(String),
}

impl TtsProvider {
    /// Endpoint id for the endpoint provider.
    #[must_use]
    pub fn endpoint_id(&self) -> Option<&str> {
        match self {
            Self::Endpoint(id) => Some(id),
            _ => None,
        }
    }

    /// Whether this provider can synthesise audio on the server.
    #[must_use]
    pub const fn server_synthesis(&self) -> bool {
        matches!(self, Self::Local | Self::Endpoint(_))
    }
}

/// Select a TTS provider from settings. Unknown, missing or malformed values
/// fail closed to [`TtsProvider::Disabled`].
#[must_use]
pub fn select_tts_provider(enabled: bool, provider: Option<&str>) -> TtsProvider {
    let Some(raw) = provider.filter(|_| enabled) else {
        return TtsProvider::Disabled;
    };
    if raw == "browser" {
        TtsProvider::Browser
    } else if raw == "local" {
        TtsProvider::Local
    } else if let Some(id) = raw.strip_prefix("endpoint:").filter(|id| !id.is_empty()) {
        TtsProvider::Endpoint(id.to_owned())
    } else {
        TtsProvider::Disabled
    }
}

/// Python's `_safe_speed`: malformed or non-positive settings fall back to 1.0.
#[must_use]
pub fn safe_speed(value: Option<&str>) -> f64 {
    value
        .unwrap_or("1")
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|speed| *speed > 0.0)
        .unwrap_or(1.0)
}

/// Exact Python cache key: hex SHA-256 of `provider|model|voice|speed|text`.
///
/// `speed_text` is the already-formatted speed (`1.0`, `0.5`, …); use
/// [`python_float_str`] to reproduce Python's `f"{speed}"`.
#[must_use]
pub fn tts_cache_key_raw(
    provider: &str,
    model: &str,
    voice: &str,
    speed_text: &str,
    text: &str,
) -> String {
    let raw = format!("{provider}|{model}|{voice}|{speed_text}|{text}");
    sha256_hex(raw.as_bytes())
}

/// Cache key for a synthesis request, with the speed formatted as Python does.
#[must_use]
pub fn tts_cache_key(provider: &str, model: &str, voice: &str, speed: f64, text: &str) -> String {
    tts_cache_key_raw(provider, model, voice, &python_float_str(speed), text)
}

/// A format the caller asked for; deliberately ignored by extension detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestedAudioFormat {
    /// The OpenAI-compatible endpoint asks for mp3.
    Mp3,
    /// The local pipeline returns WAV.
    Wav,
}

/// The cache file extension, decided from the audio's magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioExtension {
    /// An `ID3` tag or an MPEG frame sync was present.
    Mp3,
    /// Anything else, including empty and truncated byte strings.
    Wav,
}

impl AudioExtension {
    /// The Python suffix including the leading dot.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mp3 => ".mp3",
            Self::Wav => ".wav",
        }
    }
}

/// Decide the cache extension from magic bytes only.
///
/// `requested` is accepted for API fidelity (the endpoint always asks for mp3)
/// but never influences the decision: a WAV body must be cached as `.wav` even
/// when mp3 was requested, or a later cache lookup would miss.
#[must_use]
pub fn tts_audio_extension(data: &[u8], _requested: RequestedAudioFormat) -> AudioExtension {
    let mp3 = data.len() >= 3
        && (data.starts_with(b"ID3") || (data[0] == 0xff && (data[1] & 0xe0) == 0xe0));
    if mp3 {
        AudioExtension::Mp3
    } else {
        AudioExtension::Wav
    }
}

/// Cache filename for a key and a byte body, using the detected extension.
#[must_use]
pub fn tts_cache_filename(key: &str, data: &[u8], requested: RequestedAudioFormat) -> String {
    format!("{key}{}", tts_audio_extension(data, requested).as_str())
}

/// One file in the TTS cache, with the values the LRU decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheEntry<'a> {
    /// Cache key without extension.
    pub key: &'a str,
    /// Extension derived from the file's magic bytes.
    pub extension: AudioExtension,
    /// File size in bytes.
    pub size_bytes: u64,
    /// Monotonic last-use rank; smaller means older.
    pub last_used_rank: u64,
}

/// Which cache files should be evicted.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EvictionPlan {
    evict: Vec<String>,
    remaining_bytes: u64,
}

impl EvictionPlan {
    /// Keys to evict, oldest first.
    #[must_use]
    pub fn evict(&self) -> &[String] {
        &self.evict
    }

    /// Bytes left after eviction.
    #[must_use]
    pub const fn remaining_bytes(&self) -> u64 {
        self.remaining_bytes
    }
}

/// Choose the oldest files to evict down to Python's 80% target capacity.
///
/// Ties in `last_used_rank` are broken by key so the decision is deterministic;
/// Python's `mtime` sort was stable only over directory iteration order.
/// `max_bytes == 0` disables eviction.
#[must_use]
pub fn tts_eviction_plan(entries: &[CacheEntry<'_>], max_bytes: u64) -> EvictionPlan {
    let total = entries
        .iter()
        .fold(0_u64, |sum, entry| sum.saturating_add(entry.size_bytes));
    if max_bytes == 0 || total <= max_bytes {
        return EvictionPlan {
            evict: Vec::new(),
            remaining_bytes: total,
        };
    }
    // Python compares the total against `max_bytes * 0.8`. Comparing
    // `total * 10` against `max_bytes * 8` is the exact integer equivalent and
    // avoids a lossy float round-trip on large caches.
    let target_tenths = u128::from(max_bytes) * 8;
    let mut oldest_first: Vec<&CacheEntry<'_>> = entries.iter().collect();
    oldest_first.sort_by(|left, right| {
        left.last_used_rank
            .cmp(&right.last_used_rank)
            .then_with(|| left.key.cmp(right.key))
    });
    let mut evict = Vec::new();
    let mut remaining = total;
    for entry in oldest_first {
        if u128::from(remaining) * 10 <= target_tenths {
            break;
        }
        evict.push(entry.key.to_owned());
        remaining = remaining.saturating_sub(entry.size_bytes);
    }
    EvictionPlan {
        evict,
        remaining_bytes: remaining,
    }
}

// ─── STT provider selection (T2310) ──────────────────────────────────────────

/// The four STT providers accepted by `services/stt/stt_service.py`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SttProvider {
    /// No transcription, either by configuration or by malformed input.
    Disabled,
    /// Client-side Web Speech API; no server transcription.
    Browser,
    /// Local faster-whisper model.
    Local,
    /// OpenAI-compatible endpoint with this endpoint id.
    Endpoint(String),
}

impl SttProvider {
    /// Endpoint id for the endpoint provider.
    #[must_use]
    pub fn endpoint_id(&self) -> Option<&str> {
        match self {
            Self::Endpoint(id) => Some(id),
            _ => None,
        }
    }

    /// Whether this provider can transcribe on the server.
    #[must_use]
    pub const fn server_transcription(&self) -> bool {
        matches!(self, Self::Local | Self::Endpoint(_))
    }
}

/// Select an STT provider from settings. Missing, unknown, malformed and
/// disabled settings all fail closed to [`SttProvider::Disabled`].
#[must_use]
pub fn select_stt_provider(enabled: bool, provider: Option<&str>) -> SttProvider {
    let Some(raw) = provider.filter(|_| enabled) else {
        return SttProvider::Disabled;
    };
    if raw == "browser" {
        SttProvider::Browser
    } else if raw == "local" {
        SttProvider::Local
    } else if let Some(id) = raw.strip_prefix("endpoint:").filter(|id| !id.is_empty()) {
        SttProvider::Endpoint(id.to_owned())
    } else {
        SttProvider::Disabled
    }
}

/// Provider reported by `/api/stt/stats`: disabled when the toggle is off.
#[must_use]
pub fn effective_stt_provider(enabled: bool, provider: Option<&str>) -> SttProvider {
    select_stt_provider(enabled, provider)
}

// ─── Signature verification (T2313) ──────────────────────────────────────────

/// The eight-byte PNG signature every accepted payload must start with.
pub const PNG_MAGIC: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
/// Maximum decoded signature PNG size in bytes.
pub const MAX_SIGNATURE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum base64 text length accepted before decoding.
pub const MAX_SIGNATURE_B64: usize = MAX_SIGNATURE_BYTES.div_ceil(3) * 4;
/// Largest accepted width or height.
pub const MAX_SIGNATURE_DIMENSION: i64 = 4096;
/// The only image data URL prefix that is accepted.
pub const PNG_DATA_URL_PREFIX: &str = "data:image/png;base64,";

/// Why a signature image was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    /// Empty input or empty decoded payload.
    Empty,
    /// A data URL that names a non-PNG image.
    NonPngDataUrl,
    /// Base64 text or decoded bytes exceed the configured bounds.
    TooLarge,
    /// The payload is not strict base64.
    InvalidBase64,
    /// The decoded bytes do not begin with the PNG signature.
    NotPng,
    /// A dimension is absent-but-invalid, negative, zero or over the bound.
    InvalidDimension,
}

impl SignatureError {
    /// Stable, secret-free explanation matching the Python HTTP error text.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty => "Signature PNG is empty",
            Self::TooLarge => "Signature PNG is too large",
            Self::InvalidBase64 => "Signature data must be base64-encoded PNG bytes",
            Self::NonPngDataUrl | Self::NotPng => "Signature data must be a PNG image",
            Self::InvalidDimension => "Signature dimensions are invalid",
        }
    }
}

impl fmt::Display for SignatureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl Error for SignatureError {}

/// A verified signature image, stored as canonical base64 PNG bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureImage {
    /// Canonical base64 of the decoded PNG bytes.
    pub png_b64: String,
    /// Validated width, when the caller supplied one.
    pub width: Option<u32>,
    /// Validated height, when the caller supplied one.
    pub height: Option<u32>,
}

impl SignatureImage {
    /// The `data:` URL form returned to the browser.
    #[must_use]
    pub fn data_url(&self) -> String {
        format!("{PNG_DATA_URL_PREFIX}{}", self.png_b64)
    }
}

fn is_image_data_url(raw: &str) -> bool {
    const HEAD: &str = "data:image/";
    const MARKER: &str = "base64,";
    let Some(rest) = raw.get(HEAD.len()..) else {
        return false;
    };
    if !raw
        .get(..HEAD.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(HEAD))
    {
        return false;
    }
    let Some((mime, tail)) = rest.split_once(';') else {
        return false;
    };
    !mime.is_empty()
        && tail
            .get(..MARKER.len())
            .is_some_and(|marker| marker.eq_ignore_ascii_case(MARKER))
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Strict base64 decoder: no whitespace, no interior padding, whole quads.
fn decode_base64_strict(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    if padding > 2 {
        return None;
    }
    let data_len = bytes.len().saturating_sub(padding);
    if data_len == 0
        || bytes[..data_len]
            .iter()
            .any(|byte| base64_value(*byte).is_none())
    {
        return None;
    }
    let mut out = Vec::with_capacity(data_len / 4 * 3);
    let mut accumulator = 0_u32;
    let mut bits = 0_u8;
    for &byte in bytes {
        let Some(value) = base64_value(byte) else {
            continue; // trailing padding only
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from(accumulator >> bits).ok()?);
            accumulator &= if bits == 0 { 0 } else { (1_u32 << bits) - 1 };
        }
    }
    Some(out)
}

/// Canonical base64 encoding, matching Python's `b64encode`.
fn encode_base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let (full, remainder) = data.as_chunks::<3>();
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    let mut push_word = |word: u32, count: usize| {
        // The top `count` six-bit groups of a 24-bit word; a partial final
        // group is left-shifted, so the low groups are padding, not output.
        for shift in (4 - count..4).rev() {
            let index = usize::try_from((word >> (shift * 6)) & 63).unwrap_or(0);
            out.push(char::from(ALPHABET[index]));
        }
    };
    for [first, second, third] in full {
        let word = (u32::from(*first) << 16) | (u32::from(*second) << 8) | u32::from(*third);
        push_word(word, 4);
    }
    if let [first] = remainder {
        let word = u32::from(*first) << 16;
        push_word(word, 2);
        out.push_str("==");
    } else if let [first, second] = remainder {
        let word = (u32::from(*first) << 16) | (u32::from(*second) << 8);
        push_word(word, 3);
        out.push('=');
    }
    out
}

/// Validate one optional signature dimension against Python's bounds.
///
/// # Errors
///
/// Returns [`SignatureError::InvalidDimension`] when `value` is present but
/// outside `1..=MAX_SIGNATURE_DIMENSION`.
pub fn validate_dimension(value: Option<i64>) -> Result<Option<u32>, SignatureError> {
    let Some(value) = value else {
        return Ok(None);
    };
    if !(1..=MAX_SIGNATURE_DIMENSION).contains(&value) {
        return Err(SignatureError::InvalidDimension);
    }
    Ok(Some(u32::try_from(value).unwrap_or(0)))
}

/// Verify a signature PNG and its dimensions, failing closed on every problem.
///
/// Accepts raw strict base64 or an `data:image/png;base64,` URL (case
/// insensitive), re-encodes the bytes canonically and checks the PNG magic.
///
/// # Errors
///
/// Returns a [`SignatureError`] for empty input, a non-PNG data URL, oversized
/// input, non-strict base64, a missing PNG signature or an invalid dimension.
pub fn verify_signature_png(
    raw: &str,
    width: Option<i64>,
    height: Option<i64>,
) -> Result<SignatureImage, SignatureError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SignatureError::Empty);
    }
    let encoded = if let Some(rest) = trimmed.get(PNG_DATA_URL_PREFIX.len()..).filter(|_| {
        trimmed
            .get(..PNG_DATA_URL_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PNG_DATA_URL_PREFIX))
    }) {
        rest
    } else if is_image_data_url(trimmed) {
        return Err(SignatureError::NonPngDataUrl);
    } else {
        trimmed
    };
    if encoded.len() > MAX_SIGNATURE_B64 {
        return Err(SignatureError::TooLarge);
    }
    let payload = decode_base64_strict(encoded).ok_or(SignatureError::InvalidBase64)?;
    if payload.is_empty() {
        return Err(SignatureError::Empty);
    }
    if payload.len() > MAX_SIGNATURE_BYTES {
        return Err(SignatureError::TooLarge);
    }
    if !payload.starts_with(&PNG_MAGIC) {
        return Err(SignatureError::NotPng);
    }
    Ok(SignatureImage {
        png_b64: encode_base64(&payload),
        width: validate_dimension(width)?,
        height: validate_dimension(height)?,
    })
}
