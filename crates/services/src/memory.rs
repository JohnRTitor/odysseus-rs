//! Pure helpers for memory CRUD, retrieval, extraction and tidy policy.
//!
//! Ported from `src/memory.py`, `src/chat_processor.py`,
//! `services/memory/memory_extractor.py` and `routes/memory/memory_routes.py`.
//! Only side-effect-free decisions and formatting live here: file IO, LLM
//! calls, embedding generation and the wall clock all stay in the callers and
//! are injected as values. That is what makes the thresholds below testable —
//! in particular the `0.55 / 0.40 / 0.05` mix calibrated by spike S11 (F118).
//!
//! The Python stores hand-editable dictionaries, so its helpers skip malformed
//! rows and backfill missing fields. Rust callers cross that boundary once:
//! [`LooseEntry`] models a row whose fields may be absent, [`MemoryRecord`] is
//! the validated value, and [`normalize_entries`] performs the transition.

use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    hash::BuildHasher,
};

/// Weight of vector similarity in hybrid retrieval. Calibrated against the
/// ChromaDB golden set (S11/F118); changing it changes retrieval quality.
pub const VECTOR_WEIGHT: f64 = 0.55;
/// Weight of the normalised BM25 keyword score in hybrid retrieval.
pub const KEYWORD_WEIGHT: f64 = 0.40;
/// Weight of recency in hybrid retrieval. A tiebreaker only.
pub const RECENCY_WEIGHT: f64 = 0.05;
/// Keyword weight when no vector index is available.
pub const KEYWORD_ONLY_WEIGHT: f64 = 0.95;
/// Divisor that maps a raw BM25 score into roughly `0..=1`.
pub const KEYWORD_NORMALIZER: f64 = 6.0;
/// Recency decay per day (`1 / (1 + days_old * 0.05)`).
pub const RECENCY_DECAY: f64 = 0.05;
/// Seconds in a day, matching Python's `86400` denominator.
pub const SECONDS_PER_DAY: f64 = 86_400.0;
/// A hybrid candidate must clear this vector score ...
pub const VECTOR_GATE: f64 = 0.20;
/// ... or this keyword score before it can be scored at all.
pub const KEYWORD_GATE: f64 = 0.08;
/// A scored candidate must clear this final score to be injected.
pub const FINAL_GATE: f64 = 0.12;
/// Jaccard threshold of the extraction duplicate guard.
pub const TEXT_DUPLICATE_THRESHOLD: f64 = 0.6;
/// The audit LLM call's own timeout, in seconds (`llm_call_async(timeout=120)`).
/// Only the policy is ported; the timer belongs to the async caller.
pub const AUDIT_TIMEOUT_SECS: u64 = 120;
/// Extraction window: the last six messages of a conversation.
pub const CONTEXT_WINDOW: usize = 6;
/// Merge no more than five memories into one context preface.
pub const MEMORY_CONTEXT_LIMIT: usize = 5;

/// Maximum number of memories selected for pinned context.
pub const PINNED_MEMORY_LIMIT: usize = MEMORY_CONTEXT_LIMIT;
/// Number of new memories between automatic audits.
pub const AUDIT_INTERVAL: usize = 5;

/// A fully validated memory entry, reduced to the fields the ported
/// decisions read. `metadata` is kept by the caller alongside this value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRecord {
    /// Stable identifier, injected by the caller (`uuid4` in Python).
    pub id: String,
    /// Stored text, already trimmed by [`new_entry`] or [`apply_update`].
    pub text: String,
    /// Unix timestamp, injected by the caller (`time.time()` in Python).
    pub timestamp: i64,
    /// Free-text category; `"fact"` is the default.
    pub category: String,
    /// Where the memory came from: `"user"`, `"auto"`, `"unknown"`, ...
    pub source: String,
    /// Owning user, or `None` for a legacy ownerless entry.
    pub owner: Option<String>,
    /// Session this memory was extracted from, if any.
    pub session_id: Option<String>,
    /// Whether this memory is always considered for context injection.
    pub pinned: bool,
    /// Number of times this memory was injected into a chat context.
    pub uses: u64,
}

impl MemoryRecord {
    /// Build a plain, unpinned entry from validated parts.
    #[must_use]
    pub fn new(id: String, text: String, timestamp: i64, category: String, source: String) -> Self {
        Self {
            id,
            text,
            timestamp,
            category,
            source,
            owner: None,
            session_id: None,
            pinned: false,
            uses: 0,
        }
    }
}

/// A memory row as read from a hand-editable store, before validation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LooseEntry {
    /// Missing id; backfilled by the caller.
    pub id: Option<String>,
    /// Memory text.
    pub text: String,
    /// Missing timestamp; backfilled by the caller.
    pub timestamp: Option<i64>,
    /// Missing source.
    pub source: Option<String>,
    /// Missing category.
    pub category: Option<String>,
    /// Missing use counter.
    pub uses: Option<u64>,
    /// Owner, if any.
    pub owner: Option<String>,
    /// Session association, if any.
    pub session_id: Option<String>,
    /// Pin flag.
    pub pinned: bool,
}

/// Why an `add_entry` call was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddError {
    /// The trimmed text was empty (`ValueError` in Python).
    EmptyText,
}

impl fmt::Display for AddError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyText => formatter.write_str("Memory text cannot be empty"),
        }
    }
}

impl std::error::Error for AddError {}

/// Which read path is backfilling defaults.
///
/// `_validate_entries` (load) defaults `source` to `"unknown"` while `save`
/// defaults it to `"user"`. The two are deliberately not unified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NormalizeContext {
    /// Reading the store for display, search or context injection.
    Load,
    /// Preparing entries for an atomic write.
    Save,
}

impl NormalizeContext {
    /// The source value Python writes when the field is absent.
    #[must_use]
    pub const fn default_source(self) -> &'static str {
        match self {
            Self::Load => "unknown",
            Self::Save => "user",
        }
    }
}

/// A pin/unpin intent, replacing Python's `pinned: bool` form field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinState {
    /// Always available in the context preface.
    Pinned,
    /// Retrieved only when relevant.
    Unpinned,
}

impl PinState {
    /// The value written to the `pinned` field.
    #[must_use]
    pub const fn as_bool(self) -> bool {
        matches!(self, Self::Pinned)
    }
}

/// Why a read-modify-write mutation could not be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MutationError {
    /// No entry carried the requested id. Both this and an owner mismatch are
    /// HTTP 404 in Python, but they are distinct decisions here.
    NotFound,
    /// The caller is authenticated and does not own the entry.
    Forbidden,
}

/// Outcome of the strict load that must precede any rewrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreView {
    /// The store genuinely does not exist yet; an empty view is safe.
    Empty,
    /// The store was read successfully.
    Loaded(Vec<MemoryRecord>),
    /// The store exists but could not be parsed: never overwrite it.
    Unreadable,
}

impl StoreView {
    /// Whether a read-modify-write caller may persist a new view.
    #[must_use]
    pub const fn may_rewrite(&self) -> bool {
        !matches!(self, Self::Unreadable)
    }
}

/// `MemoryManager.add_entry`, with id and timestamp injected.
///
/// # Errors
///
/// Returns [`AddError::EmptyText`] when `text.trim()` is empty. An empty
/// `owner` is treated as absent, mirroring Python's `if owner:`.
pub fn new_entry(
    id: String,
    text: &str,
    timestamp: i64,
    source: &str,
    category: &str,
    owner: Option<String>,
) -> Result<MemoryRecord, AddError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(AddError::EmptyText);
    }
    let mut record = MemoryRecord::new(
        id,
        trimmed.to_owned(),
        timestamp,
        category.to_owned(),
        source.to_owned(),
    );
    record.owner = owner.filter(|value| !value.is_empty());
    Ok(record)
}

/// Backfill one loose row, skipping rows that are not dictionaries in Python.
///
/// `None` in `rows` represents such a malformed row: it is dropped rather than
/// defaulted, so a hand-edited `memory.json` cannot turn into a phantom entry.
#[must_use]
pub fn normalize_entries(
    rows: &[Option<LooseEntry>],
    context: NormalizeContext,
    injected_id: &str,
    injected_timestamp: i64,
) -> Vec<MemoryRecord> {
    rows.iter()
        .filter_map(|row| row.as_ref())
        .map(|row| MemoryRecord {
            id: row.id.clone().unwrap_or_else(|| injected_id.to_owned()),
            text: row.text.clone(),
            timestamp: row.timestamp.unwrap_or(injected_timestamp),
            category: row.category.clone().unwrap_or_else(|| "fact".to_owned()),
            source: row
                .source
                .clone()
                .unwrap_or_else(|| context.default_source().to_owned()),
            owner: row.owner.clone().filter(|value| !value.is_empty()),
            session_id: row.session_id.clone().filter(|value| !value.is_empty()),
            pinned: row.pinned,
            uses: row.uses.unwrap_or(0),
        })
        .collect()
}

/// Exact duplicate lookup: trimmed, lowercase text equality.
#[must_use]
pub fn find_duplicates<'a>(text: &str, entries: &'a [MemoryRecord]) -> Vec<&'a MemoryRecord> {
    let needle = text.trim().to_lowercase();
    entries
        .iter()
        .filter(|entry| entry.text.to_lowercase() == needle)
        .collect()
}

/// Bump `uses` for every id in `ids`, once per id per matching entry.
#[must_use]
pub fn increment_uses(entries: &[MemoryRecord], ids: &BTreeSet<String>) -> Vec<MemoryRecord> {
    entries
        .iter()
        .map(|entry| {
            if ids.contains(&entry.id) {
                MemoryRecord {
                    uses: entry.uses.saturating_add(1),
                    ..entry.clone()
                }
            } else {
                entry.clone()
            }
        })
        .collect()
}

/// Assign every ownerless entry to `owner`.
#[must_use]
pub fn claim_ownerless(entries: &[MemoryRecord], owner: &str) -> Vec<MemoryRecord> {
    entries
        .iter()
        .map(|entry| match entry.owner.as_deref() {
            None | Some("") => MemoryRecord {
                owner: Some(owner.to_owned()),
                ..entry.clone()
            },
            Some(_) => entry.clone(),
        })
        .collect()
}

/// Owner filter used by `load(owner=...)`: `None` means unfiltered.
#[must_use]
pub fn filter_by_owner<'a>(
    entries: &'a [MemoryRecord],
    owner: Option<&str>,
) -> Vec<&'a MemoryRecord> {
    match owner {
        None => entries.iter().collect(),
        Some(owner) => entries
            .iter()
            .filter(|entry| entry.owner.as_deref() == Some(owner))
            .collect(),
    }
}

/// Apply a mutation to the first entry with `id`, checking ownership first.
///
/// `user == None` means authentication is disabled, so every entry is
/// reachable — the same as `_verify_memory_owner` in Python.
fn mutate_first(
    entries: &[MemoryRecord],
    id: &str,
    user: Option<&str>,
    change: impl Fn(&MemoryRecord) -> MemoryRecord,
) -> Result<Vec<MemoryRecord>, MutationError> {
    let position = entries
        .iter()
        .position(|entry| entry.id == id)
        .ok_or(MutationError::NotFound)?;
    if let Some(user) = user
        && entries[position].owner.as_deref() != Some(user)
    {
        return Err(MutationError::Forbidden);
    }
    Ok(entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            if index == position {
                change(entry)
            } else {
                entry.clone()
            }
        })
        .collect())
}

/// Pin or unpin one memory. A mismatch is reported as `Forbidden` and the
/// route maps both failure modes to 404.
///
/// # Errors
///
/// [`MutationError::NotFound`] when no id matches, [`MutationError::Forbidden`]
/// when the authenticated caller does not own it.
pub fn apply_pin(
    entries: &[MemoryRecord],
    id: &str,
    state: PinState,
    user: Option<&str>,
) -> Result<Vec<MemoryRecord>, MutationError> {
    mutate_first(entries, id, user, |entry| MemoryRecord {
        pinned: state.as_bool(),
        ..entry.clone()
    })
}

/// Update one memory's text (always), category (when supplied) and timestamp.
///
/// # Errors
///
/// [`MutationError::NotFound`] when no id matches, [`MutationError::Forbidden`]
/// when the authenticated caller does not own it.
pub fn apply_update(
    entries: &[MemoryRecord],
    id: &str,
    text: &str,
    category: Option<&str>,
    timestamp: i64,
    user: Option<&str>,
) -> Result<Vec<MemoryRecord>, MutationError> {
    mutate_first(entries, id, user, |entry| MemoryRecord {
        text: text.trim().to_owned(),
        category: category
            .filter(|value| !value.is_empty())
            .unwrap_or(&entry.category)
            .to_owned(),
        timestamp,
        ..entry.clone()
    })
}

/// Delete one memory, retaining every other entry in its original order.
///
/// Python finds the first match for the ownership check and then filters by
/// id, so duplicate ids are all removed once the check passes.
///
/// # Errors
///
/// [`MutationError::NotFound`] when no id matches, [`MutationError::Forbidden`]
/// when the authenticated caller does not own it.
pub fn apply_delete(
    entries: &[MemoryRecord],
    id: &str,
    user: Option<&str>,
) -> Result<Vec<MemoryRecord>, MutationError> {
    let found = entries
        .iter()
        .find(|entry| entry.id == id)
        .ok_or(MutationError::NotFound)?;
    if let Some(user) = user
        && found.owner.as_deref() != Some(user)
    {
        return Err(MutationError::Forbidden);
    }
    Ok(entries
        .iter()
        .filter(|entry| entry.id != id)
        .cloned()
        .collect())
}

/// One row of the `/api/memory/timeline` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineEntry<'a> {
    /// The underlying memory, newest first.
    pub memory: &'a MemoryRecord,
    /// `timestamp_str`; `"Unknown"` when the injected formatter declines.
    pub timestamp_str: String,
    /// `session_name`; `"Unknown"` when the session cannot be resolved.
    pub session_name: String,
}

/// Build the timeline rows, sorting newest first with a stable sort.
///
/// Both the session-name lookup and the timestamp formatter are injected:
/// this helper never reads a session store or the wall clock.
#[must_use]
pub fn timeline<'a>(
    entries: &'a [MemoryRecord],
    session_name: &dyn Fn(&str) -> Option<String>,
    timestamp_text: &dyn Fn(i64) -> Option<String>,
) -> Vec<TimelineEntry<'a>> {
    let mut ordered: Vec<&MemoryRecord> = entries.iter().collect();
    ordered.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    ordered
        .into_iter()
        .map(|memory| TimelineEntry {
            memory,
            timestamp_str: timestamp_text(memory.timestamp).unwrap_or_else(|| "Unknown".to_owned()),
            session_name: memory
                .session_id
                .as_deref()
                .and_then(session_name)
                .unwrap_or_else(|| "Unknown".to_owned()),
        })
        .collect()
}

/// Python's `session_id[:6]` fallback, by code point rather than byte.
#[must_use]
pub fn short_session_name(session_id: &str) -> String {
    let mut name = String::from("Session ");
    name.extend(session_id.chars().take(6));
    name
}

/// The `/api/memory/by-session/{id}` response shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMemories<'a> {
    /// Requested session id.
    pub session_id: &'a str,
    /// Resolved name, or `Session {first six chars}`.
    pub session_name: String,
    /// Matching memories, newest first.
    pub memories: Vec<&'a MemoryRecord>,
}

/// Filter by session, order newest first and label with the session name.
#[must_use]
pub fn session_memories<'a>(
    session_id: &'a str,
    entries: &'a [MemoryRecord],
    resolved_name: Option<String>,
) -> SessionMemories<'a> {
    let mut memories: Vec<&MemoryRecord> = entries
        .iter()
        .filter(|entry| entry.session_id.as_deref() == Some(session_id))
        .collect();
    memories.sort_by_key(|entry| std::cmp::Reverse(entry.timestamp));
    SessionMemories {
        session_id,
        session_name: resolved_name.unwrap_or_else(|| short_session_name(session_id)),
        memories,
    }
}

/// Tokenizer of `_content_tokens`: lowercase, words of `[a-z0-9]` optionally
/// joined by a single `-` or `_`, at least three characters, no stopwords.
#[must_use]
pub fn content_tokens(text: &str) -> Vec<String> {
    let lower = ascii_lower(text);
    let bytes = lower.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !is_ascii_alphanumeric(bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_ascii_alphanumeric(bytes[index]) {
            index += 1;
        }
        // A joined form is only one token when a separator is immediately
        // followed by another alphanumeric run. A trailing '-' is not part
        // of the token.
        loop {
            let separator = bytes.get(index).copied();
            if !matches!(separator, Some(b'-' | b'_')) {
                break;
            }
            let Some(next) = bytes.get(index + 1).copied() else {
                break;
            };
            if !is_ascii_alphanumeric(next) {
                break;
            }
            index += 1;
            while index < bytes.len() && is_ascii_alphanumeric(bytes[index]) {
                index += 1;
            }
        }
        if let Some(token) = lower.get(start..index)
            && token.chars().count() >= 3
            && !STOPWORDS.contains(&token)
        {
            tokens.push(token.to_owned());
        }
    }
    tokens
}

fn is_ascii_alphanumeric(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

/// ASCII-only lowercase that preserves UTF-8 byte offsets, so a match found
/// in the lowered text can be sliced out of the original.
fn ascii_lower(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    for byte in &mut bytes {
        byte.make_ascii_lowercase();
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The exact stopword set from `src/chat_processor.py`.
const STOPWORDS: &[&str] = &[
    "a",
    "an",
    "the",
    "is",
    "am",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "have",
    "has",
    "had",
    "do",
    "does",
    "did",
    "will",
    "would",
    "shall",
    "should",
    "can",
    "could",
    "may",
    "might",
    "must",
    "need",
    "ought",
    "dare",
    "i",
    "me",
    "my",
    "mine",
    "we",
    "us",
    "our",
    "ours",
    "you",
    "your",
    "yours",
    "he",
    "him",
    "his",
    "she",
    "her",
    "hers",
    "it",
    "its",
    "they",
    "them",
    "their",
    "theirs",
    "this",
    "that",
    "these",
    "those",
    "and",
    "but",
    "or",
    "nor",
    "not",
    "no",
    "so",
    "if",
    "then",
    "else",
    "than",
    "too",
    "also",
    "very",
    "in",
    "on",
    "at",
    "to",
    "for",
    "of",
    "by",
    "with",
    "from",
    "up",
    "out",
    "about",
    "into",
    "over",
    "after",
    "what",
    "when",
    "where",
    "which",
    "who",
    "whom",
    "how",
    "why",
    "all",
    "each",
    "every",
    "some",
    "any",
    "just",
    "really",
    "actually",
    "like",
    "well",
    "still",
    "already",
    "even",
    "oh",
    "ok",
    "okay",
    "yes",
    "yeah",
    "hey",
    "hi",
    "hello",
    "thanks",
    "thank",
    "please",
    "sorry",
    "much",
    "more",
    "most",
    "own",
    "other",
    "another",
    "such",
    "only",
    "same",
    "here",
    "there",
    "because",
    "while",
    "during",
    "before",
    "until",
    "since",
    "through",
    "between",
    "both",
    "few",
    "many",
    "several",
    "none",
    "nothing",
    "something",
    "anything",
    "everything",
    "get",
    "got",
    "make",
    "made",
    "go",
    "going",
    "went",
    "come",
    "came",
    "take",
    "took",
    "know",
    "think",
    "want",
    "let",
    "say",
    "tell",
    "give",
    "see",
    "look",
    "find",
    "way",
    "thing",
    "don",
    "doesn",
    "didn",
    "won",
    "wouldn",
    "couldn",
    "shouldn",
    "wasn",
    "weren",
    "isn",
    "aren",
    "haven",
    "hasn",
    "don't",
    "doesn't",
    "didn't",
    "won't",
    "wouldn't",
    "couldn't",
    "shouldn't",
    "it's",
    "i'm",
    "i've",
    "i'll",
    "i'd",
    "you're",
    "you've",
    "you'll",
    "he's",
    "she's",
    "we're",
    "we've",
    "they're",
    "they've",
    "that's",
    "there's",
    "here's",
    "what's",
    "who's",
    "how's",
    "let's",
    "can't",
];

/// BM25 corpus statistics built once from the injected candidate list.
#[derive(Debug)]
pub struct CorpusStats {
    doc_freq: HashMap<String, usize>,
    tokens_by_id: HashMap<String, BTreeSet<String>>,
    avg_len: f64,
    len: usize,
}

impl CorpusStats {
    /// Count document frequency and average token count exactly as Python.
    #[must_use]
    pub fn new(memories: &[MemoryRecord]) -> Self {
        let mut doc_freq: HashMap<String, usize> = HashMap::new();
        let mut tokens_by_id: HashMap<String, BTreeSet<String>> = HashMap::new();
        let mut total_len = 0_usize;
        for memory in memories {
            let tokens: BTreeSet<String> = content_tokens(&memory.text).into_iter().collect();
            for token in &tokens {
                *doc_freq.entry(token.clone()).or_insert(0) += 1;
            }
            total_len += tokens.len();
            tokens_by_id.insert(memory.id.clone(), tokens);
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "token counts are bounded by input length and fit the f64 mantissa"
        )]
        let raw_avg = total_len as f64 / memories.len() as f64;
        Self {
            doc_freq,
            tokens_by_id,
            avg_len: raw_avg.max(1.0),
            len: memories.len(),
        }
    }

    /// Binary-term BM25 with `k1 = 1.5`, `b = 0.75` and `tf = 1`.
    #[must_use]
    pub fn score(&self, query_tokens: &[String], memory_id: &str) -> f64 {
        let Some(memory_tokens) = self.tokens_by_id.get(memory_id) else {
            return 0.0;
        };
        if memory_tokens.is_empty() || query_tokens.is_empty() {
            return 0.0;
        }
        let k1 = 1.5_f64;
        let b = 0.75_f64;
        #[expect(
            clippy::cast_precision_loss,
            reason = "token counts are bounded by input length and fit the f64 mantissa"
        )]
        let mem_len = memory_tokens.len() as f64;
        let mut score = 0.0;
        for query_token in query_tokens {
            if !memory_tokens.contains(query_token) {
                continue;
            }
            let df = self.doc_freq.get(query_token).copied().unwrap_or(0);
            #[expect(
                clippy::cast_precision_loss,
                reason = "document counts are bounded by the corpus size and fit the f64 mantissa"
            )]
            let df_float = df as f64;
            #[expect(
                clippy::cast_precision_loss,
                reason = "document counts are bounded by the corpus size and fit the f64 mantissa"
            )]
            let corpus_len = self.len as f64;
            let idf = ((corpus_len - df_float + 0.5) / (df_float + 0.5) + 1.0).ln();
            let tf_norm = (k1 + 1.0) / (1.0 + k1 * (1.0 - b + b * mem_len / self.avg_len));
            score += idf * tf_norm;
        }
        score
    }
}

/// Whether vector scores are available. Python's `has_vector` boolean.
#[derive(Debug)]
pub enum RetrievalMode<'a, S: BuildHasher> {
    /// Vector search succeeded; scores are keyed by memory id.
    Hybrid(&'a HashMap<String, f64, S>),
    /// No healthy vector index: keyword plus recency only.
    KeywordOnly,
}

/// How one candidate was scored, or why it was dropped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ScoreDecision {
    /// Relevance gate rejected the candidate.
    Skip,
    /// Final score, with all three weights already applied.
    Score(f64),
}

/// Apply the relevance gate, then the weight mix.
///
/// The gates and weights are the S11/F118-calibrated values; the arithmetic
/// order is the Python order (`(w_v*vs + w_k*kw) + w_r*recency`).
#[must_use]
pub fn score_decision<S: BuildHasher>(
    mode: &RetrievalMode<'_, S>,
    vs: f64,
    kw_norm: f64,
    recency: f64,
) -> ScoreDecision {
    let final_score = match mode {
        RetrievalMode::Hybrid(_) => {
            if vs < VECTOR_GATE && kw_norm < KEYWORD_GATE {
                return ScoreDecision::Skip;
            }
            (VECTOR_WEIGHT * vs + KEYWORD_WEIGHT * kw_norm) + RECENCY_WEIGHT * recency
        }
        RetrievalMode::KeywordOnly => {
            if kw_norm < KEYWORD_GATE {
                return ScoreDecision::Skip;
            }
            KEYWORD_ONLY_WEIGHT * kw_norm + RECENCY_WEIGHT * recency
        }
    };
    if final_score > FINAL_GATE {
        ScoreDecision::Score(final_score)
    } else {
        ScoreDecision::Skip
    }
}

/// Normalise a raw BM25 score and apply the category boost, capped at one.
#[must_use]
pub fn normalize_keyword(raw: f64, boost: f64) -> f64 {
    let normalized = if raw > 0.0 {
        (raw / KEYWORD_NORMALIZER).min(1.0)
    } else {
        0.0
    };
    (normalized * boost).min(1.0)
}

/// `1 / (1 + max((now - timestamp) / 86400, 0) * 0.05)`.
#[must_use]
pub fn recency_score(now: f64, timestamp: i64) -> f64 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "Unix timestamps are far below the f64 mantissa limit"
    )]
    let timestamp_float = timestamp as f64;
    let days_old = ((now - timestamp_float) / SECONDS_PER_DAY).max(0.0);
    1.0 / (1.0 + days_old * RECENCY_DECAY)
}

/// Category-aware boost, with Python's identity → contact → preference
/// precedence. Only the query decides which branch is active.
#[must_use]
pub fn category_boost(message: &str, category: &str, memory_text: &str) -> f64 {
    let query = ascii_lower(message);
    let text = ascii_lower(memory_text);
    if contains_any(&query, &["name", "who am i", "my name"])
        && (category == "identity" || contains_any(&text, &["name is", "i am", "called"]))
    {
        return 1.4;
    }
    if contains_any(&query, &["phone", "email", "address", "contact"])
        && (category == "contact" || text.contains('@'))
    {
        return 1.3;
    }
    if contains_any(&query, &["like", "prefer", "favorite"]) && category == "preference" {
        return 1.2;
    }
    1.0
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

/// Score one candidate, including boosts, recency and the relevance gate.
fn score_candidate<S: BuildHasher>(
    memory: &MemoryRecord,
    message: &str,
    query_tokens: &[String],
    corpus: &CorpusStats,
    mode: &RetrievalMode<'_, S>,
    now: f64,
) -> ScoreDecision {
    let vs = match mode {
        RetrievalMode::Hybrid(scores) => scores.get(&memory.id).copied().unwrap_or(0.0).max(0.0),
        RetrievalMode::KeywordOnly => 0.0,
    };
    let boost = category_boost(message, &memory.category, &memory.text);
    let kw_norm = normalize_keyword(corpus.score(query_tokens, &memory.id), boost);
    let recency = recency_score(now, memory.timestamp);
    score_decision(mode, vs, kw_norm, recency)
}

/// `_hybrid_retrieve`: score, gate, order by score and take the first `k`.
///
/// A query with no content tokens falls back to vector-only when a vector
/// index exists, and returns nothing otherwise. Ties keep input order.
#[must_use]
pub fn hybrid_retrieve<'a, S: BuildHasher>(
    message: &str,
    memories: &'a [MemoryRecord],
    mode: &RetrievalMode<'_, S>,
    now: f64,
    k: usize,
) -> Vec<&'a MemoryRecord> {
    if memories.is_empty() || message.trim().is_empty() {
        return Vec::new();
    }
    let query_tokens = content_tokens(message);
    if query_tokens.is_empty() && matches!(mode, RetrievalMode::KeywordOnly) {
        return Vec::new();
    }
    let corpus = CorpusStats::new(memories);
    let mut scored: Vec<(f64, &'a MemoryRecord)> = memories
        .iter()
        .filter_map(|memory| {
            match score_candidate(memory, message, &query_tokens, &corpus, mode, now) {
                ScoreDecision::Score(score) => Some((score, memory)),
                ScoreDecision::Skip => None,
            }
        })
        .collect();
    scored.sort_by(|left, right| right.0.total_cmp(&left.0));
    scored
        .into_iter()
        .take(k)
        .map(|(_, memory)| memory)
        .collect()
}

/// Tokenize for the text-similarity helpers in `src/memory.py`: split on
/// whitespace, then strip punctuation from each end.
#[must_use]
pub fn memory_tokenize(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c| matches!(c, '.' | ',' | '!' | '?' | '"' | ';')))
        .map(str::to_owned)
        .collect()
}

/// Jaccard similarity over [`memory_tokenize`] sets. Empty inputs score zero;
/// two empty token sets score one, matching `get_text_similarity`.
#[must_use]
pub fn text_similarity(first: &str, second: &str) -> f64 {
    if first.is_empty() || second.is_empty() {
        return 0.0;
    }
    let left: BTreeSet<String> = memory_tokenize(&first.to_lowercase()).into_iter().collect();
    let right: BTreeSet<String> = memory_tokenize(&second.to_lowercase())
        .into_iter()
        .collect();
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "token counts are bounded by input length and fit the f64 mantissa"
    )]
    let ratio = left.intersection(&right).count() as f64 / left.union(&right).count() as f64;
    ratio
}

/// The four buckets of `categorize_memory_by_relevance`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RelevanceCategories<'a> {
    /// Contact details, when the query asks for a contact.
    pub contacts: Vec<&'a MemoryRecord>,
    /// Preferences, when the query asks about likes or preferences.
    pub preferences: Vec<&'a MemoryRecord>,
    /// General facts that clear the `> 0.4` similarity bar.
    pub facts: Vec<&'a MemoryRecord>,
    /// Tasks and reminders.
    pub tasks: Vec<&'a MemoryRecord>,
}

/// Categorise memories by text markers and Jaccard similarity.
#[must_use]
pub fn relevance_categories<'a>(
    message: &str,
    memories: &'a [MemoryRecord],
) -> RelevanceCategories<'a> {
    let mut categories = RelevanceCategories::default();
    let query = ascii_lower(message);
    for memory in memories {
        let text = ascii_lower(&memory.text);
        if contains_any(&text, &["phone", "email", "address", "lives", "works"]) {
            if contains_any(&query, &["contact", "phone", "address", "email"]) {
                categories.contacts.push(memory);
            }
        } else if contains_any(&text, &["likes", "dislikes", "prefers", "favorite"]) {
            if contains_any(&query, &["like", "prefer", "favorite", "want"]) {
                categories.preferences.push(memory);
            }
        } else if contains_any(&text, &["todo", "task", "remind", "meeting"]) {
            if contains_any(&query, &["todo", "task", "schedule", "remind"]) {
                categories.tasks.push(memory);
            }
        } else if text_similarity(message, &memory.text) > 0.4 {
            categories.facts.push(memory);
        }
    }
    categories
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueryType {
    Identity,
    Contact,
    Preference,
    Task,
    Fact,
}

fn query_type(query: &str) -> Option<QueryType> {
    let lower = ascii_lower(query);
    if contains_any(
        &lower,
        &[
            "name", "who", "i", "am", "called", "identity", "myself", "me", "my",
        ],
    ) {
        Some(QueryType::Identity)
    } else if contains_any(
        &lower,
        &[
            "phone", "email", "address", "contact", "number", "where", "located", "reach",
        ],
    ) {
        Some(QueryType::Contact)
    } else if contains_any(
        &lower,
        &[
            "like",
            "prefer",
            "favorite",
            "want",
            "love",
            "hate",
            "dislike",
            "enjoy",
            "interested",
        ],
    ) {
        Some(QueryType::Preference)
    } else if contains_any(
        &lower,
        &[
            "todo",
            "task",
            "remind",
            "meeting",
            "appointment",
            "schedule",
            "deadline",
        ],
    ) {
        Some(QueryType::Task)
    } else if contains_any(
        &lower,
        &[
            "what",
            "when",
            "where",
            "how",
            "why",
            "explain",
            "describe",
            "information",
            "know",
        ],
    ) {
        Some(QueryType::Fact)
    } else {
        None
    }
}

/// Detect an identity memory: two capitalised words, or one of Python's
/// explicit identity phrases.
fn is_identity_memory(memory: &MemoryRecord) -> bool {
    let text = ascii_lower(&memory.text);
    has_two_capitalized_words(&memory.text)
        || contains_any(
            &text,
            &[
                "name is", "i'm", "i am", "called", "my name", "named", "call me",
            ],
        )
}

fn has_two_capitalized_words(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    (1..chars.len().saturating_sub(1)).any(|index| {
        chars[index] == ' '
            && is_capitalized_word_at(&chars, index - 1)
            && is_capitalized_word_at(&chars, index + 1)
    })
}

fn is_capitalized_word_at(chars: &[char], start: usize) -> bool {
    let Some(&first) = chars.get(start) else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    if start > 0 && (chars[start - 1].is_alphanumeric() || chars[start - 1] == '_') {
        return false;
    }
    let mut end = start + 1;
    while chars.get(end).is_some_and(char::is_ascii_lowercase) {
        end += 1;
    }
    end > start + 1
        && !chars
            .get(end)
            .is_some_and(|c| c.is_alphanumeric() || *c == '_')
}

/// `get_relevant_memories`: Jaccard with category boosts, a `0.8` exact-phrase
/// floor and a `0.9` identity fast path.
#[must_use]
pub fn legacy_relevant_memories<'a>(
    query: &str,
    memories: &'a [MemoryRecord],
    threshold: f64,
    max_items: usize,
) -> Vec<&'a MemoryRecord> {
    if memories.is_empty() || query.trim().is_empty() {
        return Vec::new();
    }
    let kind = query_type(query);
    let query_tokens: BTreeSet<String> = memory_tokenize(&ascii_lower(query)).into_iter().collect();
    let query_lower = ascii_lower(query);
    let mut scored: Vec<(f64, &'a MemoryRecord)> = Vec::new();
    let mut others = Vec::new();
    for memory in memories {
        if is_identity_memory(memory) {
            if kind == Some(QueryType::Identity) {
                scored.push((0.9, memory));
            }
        } else {
            others.push(memory);
        }
    }
    for memory in others {
        let text = ascii_lower(&memory.text);
        let memory_tokens: BTreeSet<String> = memory_tokenize(&text).into_iter().collect();
        if query_tokens.is_empty() || memory_tokens.is_empty() {
            continue;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "token counts are bounded by input length and fit the f64 mantissa"
        )]
        let mut score = query_tokens.intersection(&memory_tokens).count() as f64
            / query_tokens.union(&memory_tokens).count() as f64;
        match kind {
            Some(QueryType::Contact)
                if contains_any(
                    &text,
                    &[
                        "@gmail.com",
                        "@",
                        ".com",
                        "phone",
                        "number",
                        "address",
                        "http",
                        "www",
                        "tel:",
                    ],
                ) =>
            {
                score *= 1.4;
            }
            Some(QueryType::Preference)
                if contains_any(
                    &text,
                    &[
                        "like",
                        "love",
                        "hate",
                        "dislike",
                        "prefer",
                        "favorite",
                        "enjoy",
                        "interested",
                    ],
                ) =>
            {
                score *= 1.3;
            }
            Some(QueryType::Task)
                if contains_any(
                    &text,
                    &[
                        "todo",
                        "task",
                        "remind",
                        "meeting",
                        "appointment",
                        "schedule",
                        "deadline",
                        "need to",
                    ],
                ) =>
            {
                score *= 1.3;
            }
            _ => {}
        }
        if text.contains(&query_lower) {
            score = score.max(0.8);
        }
        if score >= threshold {
            scored.push((score, memory));
        }
    }
    scored.sort_by(|left, right| right.0.total_cmp(&left.0));
    scored
        .into_iter()
        .take(max_items)
        .map(|(_, memory)| memory)
        .collect()
}

/// A fact candidate extracted without an LLM call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryCandidate {
    /// The stored sentence.
    pub text: String,
    /// One of `identity`, `preference`, `goal`, ...
    pub category: &'static str,
}

/// A chat message with its already-normalised content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Lowercased by [`message_role`] before comparison.
    pub role: String,
    /// Text content, or the text parts of a multimodal message.
    pub content: MessageContent,
}

/// Text content of a message, as accepted by `_message_text`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageContent {
    /// A plain string.
    Text(String),
    /// The text blocks of a multimodal message, in order.
    Parts(Vec<String>),
}

/// Port of `_message_text`.
#[must_use]
pub fn message_text(message: &ChatMessage) -> String {
    match &message.content {
        MessageContent::Text(text) => text.trim().to_owned(),
        MessageContent::Parts(parts) => parts
            .iter()
            .filter(|part| !part.is_empty())
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_owned(),
    }
}

/// Port of `_message_role`.
#[must_use]
pub fn message_role(message: &ChatMessage) -> String {
    message.role.to_lowercase()
}

/// `_clean_memory_value`: collapse whitespace, trim punctuation and articles,
/// bound the length and reject links and markup.
#[must_use]
pub fn clean_memory_value(value: &str, max_len: usize) -> String {
    let collapsed = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c| {
        matches!(
            c,
            ' ' | '.' | ',' | '!' | '?' | ':' | ';' | '"' | '\'' | '`' | '“' | '”' | '‘' | '’'
        )
    });
    let without_article = {
        let lower = trimmed.to_lowercase();
        let stripped = ["the ", "a ", "an "]
            .iter()
            .find_map(|article| {
                lower
                    .strip_prefix(article)
                    .map(|rest| (article.len(), rest))
            })
            .map_or(trimmed, |(len, _)| &trimmed[len..]);
        stripped.to_owned()
    };
    if without_article.is_empty() || without_article.chars().count() > max_len {
        return String::new();
    }
    if without_article.contains("http://")
        || without_article.contains("https://")
        || without_article.contains('@')
        || without_article.contains('{')
        || without_article.contains('<')
        || without_article.contains('>')
    {
        return String::new();
    }
    without_article
}

/// Find a word-boundary phrase in the ASCII-lowered text; returns the byte
/// offset just after the phrase.
fn phrase_start(lower: &str, phrase: &str) -> Option<usize> {
    lower.match_indices(phrase).find_map(|(index, _)| {
        let boundary_ok = index == 0
            || lower[..index]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphanumeric() && c != '_');
        if boundary_ok {
            Some(index + phrase.len())
        } else {
            None
        }
    })
}

fn skip_ascii_whitespace(text: &str, mut index: usize) -> usize {
    while text
        .as_bytes()
        .get(index)
        .is_some_and(u8::is_ascii_whitespace)
    {
        index += 1;
    }
    index
}

/// Capture the `[^.!?\n]{min,max}` payload after a phrase.
fn capture_free_text(text: &str, start: usize, min_len: usize, max_len: usize) -> Option<String> {
    let start = skip_ascii_whitespace(text, start);
    let mut captured = String::new();
    for character in text[start..].chars() {
        if matches!(character, '.' | '!' | '?' | '\n') {
            break;
        }
        if captured.chars().count() >= max_len {
            break;
        }
        captured.push(character);
    }
    (captured.chars().count() >= min_len).then_some(captured)
}

/// Capture a name-like payload: ASCII letters, digits, spaces, apostrophes,
/// dots and hyphens, ending on a word character as the Python `\b` requires.
fn capture_name(text: &str, start: usize) -> Option<String> {
    let start = skip_ascii_whitespace(text, start);
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '\'' | '-');
    let mut captured = String::new();
    for character in text[start..].chars() {
        if captured.is_empty() && !character.is_ascii_alphabetic() {
            return None;
        }
        if !allowed(character) || captured.chars().count() >= 51 {
            break;
        }
        captured.push(character);
    }
    while captured
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_alphanumeric() && c != '_')
    {
        captured.pop();
    }
    (captured.chars().count() >= 2).then_some(captured)
}

fn preference_verb(lower: &str, start: usize) -> Option<(&'static str, usize)> {
    [
        "do not like",
        "don't like",
        "prefer",
        "like",
        "love",
        "hate",
    ]
    .iter()
    .find_map(|verb| {
        let tail = lower.get(start..)?;
        if tail.starts_with(verb)
            && tail
                .as_bytes()
                .get(verb.len())
                .is_some_and(u8::is_ascii_whitespace)
        {
            Some((*verb, start + verb.len()))
        } else {
            None
        }
    })
}

/// `_fallback_memory_candidates`, capped at two facts as in Python.
#[must_use]
pub fn fallback_memory_candidates(messages: &[ChatMessage]) -> Vec<MemoryCandidate> {
    let mut candidates = Vec::new();
    let mut seen = BTreeSet::new();
    for message in messages {
        if message_role(message) != "user" {
            continue;
        }
        let text = message_text(message);
        if text.is_empty() {
            continue;
        }
        let lower = ascii_lower(&text);
        if let Some(offset) = phrase_start(&lower, "my name is")
            && let Some(name) = capture_name(&text, offset)
            && let Some(name) = clean_name(&name)
        {
            add_candidate(
                &mut candidates,
                &mut seen,
                &format!("User's name is {name}."),
                "identity",
            );
        }
        if let Some(offset) = phrase_start(&lower, "call me")
            && let Some(name) = capture_name(&text, offset)
            && let Some(name) = clean_name(&name)
        {
            add_candidate(
                &mut candidates,
                &mut seen,
                &format!("User wants to be called {name}."),
                "identity",
            );
        }
        for phrase in ["i live in", "i am from"] {
            if let Some(offset) = phrase_start(&lower, phrase)
                && let Some(place) = capture_free_text(&text, offset, 2, 80)
                && let Some(place) = non_empty(clean_memory_value(&place, 80))
            {
                add_candidate(
                    &mut candidates,
                    &mut seen,
                    &format!("User lives in {place}."),
                    "identity",
                );
                break;
            }
        }
        if let Some(offset) = phrase_start(&lower, "i ")
            && let Some((verb, offset)) = preference_verb(&lower, offset)
            && let Some(object) = capture_free_text(&text, offset, 4, 100)
            && let Some(object) = non_empty(clean_memory_value(&object, 100))
        {
            let dislike = matches!(verb, "hate" | "do not like" | "don't like");
            let sentence = if dislike {
                format!("User dislikes {object}.")
            } else {
                format!("User prefers {object}.")
            };
            add_candidate(&mut candidates, &mut seen, &sentence, "preference");
        }
        if let Some(offset) = travel_phrase(&lower)
            && let Some(destination) = capture_free_text(&text, offset, 2, 80)
            && let Some(destination) = non_empty(clean_memory_value(&destination, 80))
        {
            add_candidate(
                &mut candidates,
                &mut seen,
                &format!("User wants to visit {destination}."),
                "goal",
            );
        }
    }
    candidates.truncate(2);
    candidates
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn clean_name(name: &str) -> Option<String> {
    non_empty(clean_memory_value(name, 50))
}

fn travel_phrase(lower: &str) -> Option<usize> {
    ["want", "would like", "plan", "hope"]
        .iter()
        .flat_map(|verb| {
            ["go", "travel", "move", "visit"]
                .iter()
                .map(move |action| format!("i {verb} to {action} to"))
        })
        .chain(
            [
                "i wanna go to",
                "i wanna travel to",
                "i wanna move to",
                "i wanna visit to",
            ]
            .iter()
            .map(|s| (*s).to_owned()),
        )
        .find_map(|phrase| {
            phrase_start(lower, &phrase).filter(|offset| {
                lower
                    .as_bytes()
                    .get(*offset)
                    .is_some_and(u8::is_ascii_whitespace)
            })
        })
}

fn add_candidate(
    candidates: &mut Vec<MemoryCandidate>,
    seen: &mut BTreeSet<String>,
    sentence: &str,
    category: &'static str,
) {
    let text = clean_memory_value(sentence, 120);
    if text.is_empty() || !seen.insert(text.to_lowercase()) {
        return;
    }
    candidates.push(MemoryCandidate { text, category });
}

/// `_is_text_duplicate`: Jaccard over whitespace-split lowercase words.
#[must_use]
pub fn is_text_duplicate(new_text: &str, existing: &[MemoryRecord], threshold: f64) -> bool {
    let new_tokens: BTreeSet<String> = new_text
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if new_tokens.is_empty() {
        return false;
    }
    existing.iter().any(|entry| {
        let old_tokens: BTreeSet<String> = entry
            .text
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        if old_tokens.is_empty() {
            return false;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "token counts are bounded by input length and fit the f64 mantissa"
        )]
        let ratio = new_tokens.intersection(&old_tokens).count() as f64
            / new_tokens.union(&old_tokens).count() as f64;
        ratio >= threshold
    })
}

/// Lowercase hexadecimal digits, used to render the SHA-256 digest.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// SHA-256 round constants.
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

/// SHA-256 over the ordered bytes, matching `hashlib.sha256` byte for byte.
fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut state = [
        0x6a09_e667_u32,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let bit_len = u64::try_from(bytes.len())
        .unwrap_or(u64::MAX)
        .wrapping_mul(8);
    let mut padded = Vec::with_capacity(bytes.len().saturating_add(72).next_multiple_of(64));
    padded.extend_from_slice(bytes);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in padded.as_chunks::<64>().0 {
        let mut schedule = [0_u32; 64];
        for (index, slot) in schedule.iter_mut().enumerate().take(16) {
            let offset = index * 4;
            let word = [
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ];
            *slot = u32::from_be_bytes(word);
        }
        for index in 16..64 {
            let word15 = schedule[index - 15];
            let word2 = schedule[index - 2];
            let s0 = word15.rotate_right(7) ^ word15.rotate_right(18) ^ (word15 >> 3);
            let s1 = word2.rotate_right(17) ^ word2.rotate_right(19) ^ (word2 >> 10);
            schedule[index] = schedule[index - 16]
                .wrapping_add(s0)
                .wrapping_add(schedule[index - 7])
                .wrapping_add(s1);
        }
        let [
            mut ha,
            mut hb,
            mut hc,
            mut hd,
            mut he,
            mut hf,
            mut hg,
            mut hh,
        ] = state;
        for (index, word) in schedule.iter().enumerate() {
            let big_sigma1 = he.rotate_right(6) ^ he.rotate_right(11) ^ he.rotate_right(25);
            let choose = (he & hf) ^ ((!he) & hg);
            let temp1 = hh
                .wrapping_add(big_sigma1)
                .wrapping_add(choose)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(*word);
            let big_sigma0 = ha.rotate_right(2) ^ ha.rotate_right(13) ^ ha.rotate_right(22);
            let majority = (ha & hb) ^ (ha & hc) ^ (hb & hc);
            let temp2 = big_sigma0.wrapping_add(majority);
            hh = hg;
            hg = hf;
            hf = he;
            he = hd.wrapping_add(temp1);
            hd = hc;
            hc = hb;
            hb = ha;
            ha = temp1.wrapping_add(temp2);
        }
        state = [
            state[0].wrapping_add(ha),
            state[1].wrapping_add(hb),
            state[2].wrapping_add(hc),
            state[3].wrapping_add(hd),
            state[4].wrapping_add(he),
            state[5].wrapping_add(hf),
            state[6].wrapping_add(hg),
            state[7].wrapping_add(hh),
        ];
    }
    let mut digest = [0_u8; 32];
    for (slot, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
        slot.copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// Order-independent SHA-256 fingerprint of `id`, `text` and `category`.
///
/// Python sorts the triples first, then hashes `id \x1f text \x1f category
/// \x1e` for each; adding, editing or deleting any entry invalidates it, but
/// permuting the input does not. The empty fingerprint is SHA-256 of nothing.
#[must_use]
pub fn fingerprint(entries: &[MemoryRecord]) -> String {
    let mut triples: Vec<(&str, &str, &str)> = entries
        .iter()
        .map(|entry| {
            (
                entry.id.as_str(),
                entry.text.as_str(),
                entry.category.as_str(),
            )
        })
        .collect();
    triples.sort_unstable();
    let mut bytes = Vec::new();
    for (id, text, category) in triples {
        bytes.extend_from_slice(id.as_bytes());
        bytes.push(0x1f);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0x1f);
        bytes.extend_from_slice(category.as_bytes());
        bytes.push(0x1e);
    }
    let digest = sha256(&bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

/// Whether the tidy state still matches the current memory set.
#[must_use]
pub fn fingerprint_matches(current: &str, previous: Option<&str>) -> bool {
    previous == Some(current)
}

/// Why an audit call stopped before saving anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditError {
    /// The LLM reply could not be parsed as a list.
    BadJson,
    /// More than half the store would have been removed.
    UnsafeRemoval,
    /// A read-modify-write could not be performed safely.
    StoreUnreadable,
}

/// The complete decision of an audit pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuditOutcome {
    /// No memories for this owner.
    NothingToAudit,
    /// Fingerprint unchanged since the last successful tidy.
    AlreadyTidy {
        /// Number of memories left untouched.
        count: usize,
    },
    /// Audited entries saved (and the fingerprint advanced).
    Complete {
        /// Memories before the pass.
        before: usize,
        /// Memories after the pass.
        after: usize,
        /// The exact list to persist, including other tenants' entries.
        saved: Vec<MemoryRecord>,
    },
    /// No save; the caller surfaces the failure.
    Failed {
        /// Why no save happened.
        error: AuditError,
    },
}

impl AuditOutcome {
    /// The `(before, after)` counts used in the route response.
    #[must_use]
    pub const fn counts(&self) -> (usize, usize) {
        match self {
            Self::AlreadyTidy { count } => (*count, *count),
            Self::Complete { before, after, .. } => (*before, *after),
            Self::NothingToAudit | Self::Failed { .. } => (0, 0),
        }
    }
}

/// One `{id, text, category}` item returned by the audit LLM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditItem {
    /// Id of an existing memory; unknown ids are skipped.
    pub id: String,
    /// Replacement text; blank text is skipped.
    pub text: String,
    /// Replacement category, when the model supplied one.
    pub category: Option<String>,
}

/// Result of applying the model's cleaned list to the original entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedAudit {
    /// Entries to save for this owner.
    pub entries: Vec<MemoryRecord>,
    /// Items skipped because their id was unknown or their text was blank.
    pub skipped: usize,
}

/// Apply cleaned items without inventing entries or dropping metadata.
#[must_use]
pub fn apply_audit_items(originals: &[MemoryRecord], items: &[AuditItem]) -> AppliedAudit {
    let mut by_id: HashMap<&str, &MemoryRecord> = HashMap::new();
    for original in originals {
        by_id.insert(original.id.as_str(), original);
    }
    let mut entries = Vec::with_capacity(items.len());
    let mut skipped = 0;
    for item in items {
        let text = item.text.trim();
        let Some(original) = by_id.get(item.id.as_str()).filter(|_| !text.is_empty()) else {
            skipped += 1;
            continue;
        };
        let mut updated = (*original).clone();
        text.clone_into(&mut updated.text);
        if let Some(category) = item.category.as_deref()
            && !category.is_empty()
        {
            category.clone_into(&mut updated.category);
        }
        entries.push(updated);
    }
    AppliedAudit { entries, skipped }
}

/// Conservative-tidy safety net: never remove half or more of a large store.
#[must_use]
pub fn is_unsafe_removal(before: usize, after: usize) -> bool {
    if before < 8 {
        return false;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "store sizes are far below the f64 mantissa limit"
    )]
    let before_float = before as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "store sizes are far below the f64 mantissa limit"
    )]
    let after_float = after as f64;
    after_float < before_float * 0.5
}

/// Merge this owner's audited entries back with everyone else's.
///
/// Other tenants and legacy ownerless entries that were not part of the audit
/// survive. With no owner, the audited list is the whole store.
#[must_use]
pub fn merge_audited(
    owner: Option<&str>,
    audited: Vec<MemoryRecord>,
    all: &[MemoryRecord],
) -> Vec<MemoryRecord> {
    let Some(owner) = owner.filter(|name| !name.is_empty()) else {
        return audited;
    };
    let audited_ids: BTreeSet<String> = audited.iter().map(|entry| entry.id.clone()).collect();
    let mut others: Vec<MemoryRecord> = all
        .iter()
        .filter(|entry| entry.owner.as_deref().is_some_and(|value| value != owner))
        .cloned()
        .collect();
    let other_ids: BTreeSet<String> = others.iter().map(|entry| entry.id.clone()).collect();
    for entry in all {
        if entry.owner.is_none()
            && !audited_ids.contains(&entry.id)
            && !other_ids.contains(&entry.id)
        {
            others.push(entry.clone());
        }
    }
    let mut saved = audited;
    saved.extend(others);
    saved
}

/// The full audit policy, with IO and the LLM reply injected as values.
///
/// `parsed` is `None` for Python's `bad_json` branch. The fingerprint and the
/// post-tidy state are computed by the caller with [`fingerprint`].
#[must_use]
pub fn audit_outcome(
    before: usize,
    current_fingerprint: &str,
    previous_fingerprint: Option<&str>,
    parsed: Option<&[AuditItem]>,
    originals: &[MemoryRecord],
    all: &[MemoryRecord],
    owner: Option<&str>,
) -> AuditOutcome {
    if before == 0 {
        return AuditOutcome::NothingToAudit;
    }
    if fingerprint_matches(current_fingerprint, previous_fingerprint) {
        return AuditOutcome::AlreadyTidy { count: before };
    }
    let Some(items) = parsed else {
        return AuditOutcome::Failed {
            error: AuditError::BadJson,
        };
    };
    let applied = apply_audit_items(originals, items);
    if is_unsafe_removal(before, applied.entries.len()) {
        return AuditOutcome::Failed {
            error: AuditError::UnsafeRemoval,
        };
    }
    let saved = merge_audited(owner, applied.entries.clone(), all);
    AuditOutcome::Complete {
        before,
        after: applied.entries.len(),
        saved,
    }
}
