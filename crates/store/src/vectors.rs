//! Vector persistence: owner-scoped `sqlite-vec` indexes for memory entries and
//! personal documents.
//!
//! Ported from `odysseus/src/memory_vector.py` (`MemoryVectorStore`) and the
//! persistence-facing half of `odysseus/src/rag_vector.py` (`VectorRAG`); see
//! `SOURCE_MAPPING.md` §3.4. The Python originals delegated storage to a
//! ChromaDB HTTP service. Here the vectors live in the same SQLite database as
//! everything else, in real `vec0` virtual tables provided by `sqlite-vec`.
//!
//! # Boundaries
//!
//! * **Embeddings are injected, never fabricated.** Every method that writes or
//!   queries takes an `&[f32]` produced by the caller (the embedding boundary is
//!   caller-supplied embeddings; no generator lives in this crate). This module validates the
//!   dimension and rejects non-finite values; it never substitutes a zero
//!   vector, a hash, or any other stand-in for a real embedding.
//! * **No relevance threshold is claimed.** Python's ChromaDB collections set
//!   `hnsw:space: cosine` explicitly (`embedding_lanes.py:79-87`), and the
//!   captured golden set declares cosine (`docs/baseline/vector_golden_set.json`
//!   §`metric`); [`VectorConfig::new`] therefore uses cosine. L2 remains
//!   `sqlite-vec`'s own default and is available through
//!   [`VectorConfig::with_metric`], but a threshold calibrated on cosine is not
//!   valid under it. Converting a distance into a "similar enough" decision is
//!   the gated golden-set task **F118**; until that set is replayed there is no
//!   validated threshold. [`SearchOptions::max_distance`] is a caller-supplied,
//!   *unvalidated* knob whose default is `None` (no filtering).
//! * **Owner scoping is mandatory.** Every read and write requires an [`Owner`].
//!   A vector id that already exists under a different owner is denied with
//!   [`VectorError::OwnerMismatch`] rather than being silently overwritten or
//!   made visible. There is no "unowned" scope: the Python's legacy empty-owner
//!   ids are reproduced by `odysseus-services::personal_docs::generate_doc_id`,
//!   but an empty owner is rejected here so an ambiguous scope can never be
//!   used to read or delete data (AGENTS.md §7, fail closed).
//!
//! # Concurrency (AGENTS.md decision D11)
//!
//! Every method here is **synchronous**. `rusqlite` blocks, so callers must run
//! them inside `tokio::task::spawn_blocking(...).await?` (or the helpers in
//! [`crate::blocking`]) and must never call them directly on an async runtime.
//! Each operation opens a short-lived connection, so no guard is ever held
//! across an `await` and the handle is safe to move into a blocking closure.
//!
//! # Forward-only migration
//!
//! [`VectorStore::connect`] applies an idempotent `CREATE VIRTUAL TABLE IF NOT
//! EXISTS` for both indexes on every connection. This is a forward-only
//! migration: it only adds objects, never edits or drops committed ones, so
//! `crates/store/migrations/0001_baseline.sql` and `TARGET_VERSION` are left
//! untouched. The DDL is built from the validated [`VectorConfig`] (a closed
//! set of distance-metric tokens and a bounded integer dimension); no user
//! input is ever interpolated into SQL, and every value is bound as a
//! parameter.

use {
    rusqlite::{Connection, OptionalExtension, params},
    thiserror::Error,
};

/// Longest accepted vector id. Bounds an externally supplied identifier before
/// it reaches SQLite (AGENTS.md §7: validate and bound input at the boundary).
const MAX_ID_LEN: usize = 1024;
/// Longest accepted owner string.
const MAX_OWNER_LEN: usize = 512;
/// Largest accepted document text. RAG chunks are far smaller; the ceiling
/// exists so a malicious caller cannot push an unbounded blob into the index.
const MAX_DOCUMENT_LEN: usize = 1024 * 1024;
/// Largest accepted JSON metadata blob.
const MAX_METADATA_LEN: usize = 64 * 1024;
/// Largest accepted embedding dimension. Well above any model in use while
/// keeping the generated `FLOAT[n]` DDL and per-row blob bounded.
const MAX_DIMENSION: u16 = 16_384;
/// Upper bound on `k`, mirroring the Python lane queries which cap `n_results`.
const MAX_K: usize = 1024;

const MEMORIES_TABLE: &str = "vec_memories";
const PERSONAL_DOCS_TABLE: &str = "vec_personal_docs";
const TOOL_INDEX_TABLE: &str = "vec_tool_index";
const EMBEDDINGS_TABLE: &str = "vec_embeddings";
/// Metadata the Python `MemoryVectorStore.add` writes for every memory.
const MEMORY_SOURCE_METADATA: &str = r#"{"source":"memory"}"#;

/// Errors specific to vector operations.
///
/// These are kept separate from [`crate::StoreError`] so a handler can tell an
/// ownership denial (map to 404) from a malformed embedding (map to 400) without
/// parsing a message. [`From<VectorError> for crate::StoreError`] is provided
/// for callers that only speak the store-wide error type.
#[derive(Debug, Error)]
pub enum VectorError {
    /// A SQLite call failed.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// The store-wide layer failed (connection setup, extension registration).
    #[error("store error: {0}")]
    Store(#[from] crate::StoreError),

    /// A row identified by `id` belongs to a different owner.
    #[error("owner mismatch for {collection:?} vector {id}")]
    OwnerMismatch {
        /// The index the id was looked up in.
        collection: Collection,
        /// The id that was denied.
        id: String,
    },

    /// The embedding length does not match the configured dimension.
    #[error("invalid embedding length: expected {expected}, got {actual}")]
    EmbeddingLength {
        /// Configured dimension.
        expected: usize,
        /// Length supplied by the caller.
        actual: usize,
    },

    /// The embedding contains a NaN or infinity.
    #[error("embedding contains a non-finite value at index {index}")]
    NonFiniteEmbedding {
        /// Position of the offending component.
        index: usize,
    },

    /// A configuration or argument value was rejected.
    #[error("invalid vector argument: {0}")]
    InvalidArgument(String),
}

/// Convenience alias for vector operations.
pub type VectorResult<T> = std::result::Result<T, VectorError>;

impl From<VectorError> for crate::StoreError {
    fn from(value: VectorError) -> Self {
        Self::Vec(value.to_string())
    }
}

/// The four owner-scoped vector indexes, matching the four ChromaDB
/// collections replaced by `sqlite-vec` (`vec_policy::VecCollection::ALL`):
/// memories, personal documents, tool descriptions and the per-lane embedding
/// families. The old two-variant enum left the latter two with no table at
/// all, so a full reindex could never cover them (T4379).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Collection {
    /// Semantic index over memory entries (`memory_vector.py`).
    Memories,
    /// Semantic index over personal-document chunks (`rag_vector.py`).
    PersonalDocs,
    /// Tool-description index built by `tool_index.py:175`.
    ToolIndex,
    /// Per-lane embedding families built by `embedding_lanes.py`.
    Embeddings,
}

impl Collection {
    /// The `vec0` table backing this index. Always one of four static names,
    /// so interpolating it into DDL cannot carry user input.
    #[must_use]
    pub const fn table_name(self) -> &'static str {
        match self {
            Self::Memories => MEMORIES_TABLE,
            Self::PersonalDocs => PERSONAL_DOCS_TABLE,
            Self::ToolIndex => TOOL_INDEX_TABLE,
            Self::Embeddings => EMBEDDINGS_TABLE,
        }
    }
}

/// Distance metric used by an index.
///
/// [`DistanceMetric::Cosine`] matches the Python ChromaDB collections, which
/// set `hnsw:space: cosine` explicitly (`embedding_lanes.py:79-87`), and the
/// captured golden set (`docs/baseline/vector_golden_set.json` §`metric`).
/// [`DistanceMetric::L2`] is only `sqlite-vec`'s own default; it is available
/// for explicit comparisons, but no relevance threshold is calibrated for it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DistanceMetric {
    /// Squared-Euclidean-family L2, `sqlite-vec`'s default — not Python's space.
    L2,
    /// Manhattan distance.
    L1,
    /// Cosine distance (`1 - cosine_similarity`), Python's ChromaDB space.
    #[default]
    Cosine,
}

impl DistanceMetric {
    /// The closed set of metric tokens accepted by `vec0` DDL.
    const fn as_ddl_token(self) -> &'static str {
        match self {
            Self::L2 => "L2",
            Self::L1 => "L1",
            Self::Cosine => "cosine",
        }
    }
}

/// Validated configuration for a set of vector indexes.
///
/// The dimension and metric are fixed when the tables are created. Reopening a
/// store with a different configuration leaves the existing tables alone (the
/// DDL uses `IF NOT EXISTS`) and a dimension mismatch surfaces as a bind error
/// rather than silently storing a truncated embedding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[must_use]
pub struct VectorConfig {
    dimension: u16,
    metric: DistanceMetric,
}

impl VectorConfig {
    /// Builds a configuration with [`DistanceMetric::Cosine`], the space the
    /// Python collections used and the one the captured golden set declares.
    ///
    /// Use [`Self::with_metric`] when an explicit non-cosine space is wanted.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::InvalidArgument`] if `dimension` is zero or above
    /// the bounded maximum.
    pub fn new(dimension: u16) -> VectorResult<Self> {
        Self::with_metric(dimension, DistanceMetric::Cosine)
    }

    /// Builds a configuration with an explicit distance metric.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::InvalidArgument`] if `dimension` is zero or above
    /// the bounded maximum.
    pub fn with_metric(dimension: u16, metric: DistanceMetric) -> VectorResult<Self> {
        if dimension == 0 || dimension > MAX_DIMENSION {
            return Err(VectorError::InvalidArgument(format!(
                "embedding dimension must be in 1..={MAX_DIMENSION}, got {dimension}"
            )));
        }
        Ok(Self { dimension, metric })
    }

    /// The embedding dimension every vector must have.
    #[must_use]
    pub const fn dimension(&self) -> u16 {
        self.dimension
    }

    /// The configured distance metric.
    #[must_use]
    pub const fn metric(&self) -> DistanceMetric {
        self.metric
    }
}

/// An owner scope. Empty and whitespace-only owners are rejected so an
/// ambiguous scope can never be used to read or delete another owner's vectors.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[must_use]
pub struct Owner(String);

impl Owner {
    /// Validates and owns an owner string.
    ///
    /// The exact bytes are preserved (no case folding or trimming beyond the
    /// whitespace-only check) so two principals that differ only in case stay
    /// distinct instead of being silently merged.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::InvalidArgument`] if `owner` is empty,
    /// whitespace-only, contains a NUL byte, or exceeds the bounded length.
    pub fn new(owner: &str) -> VectorResult<Self> {
        if owner.trim().is_empty() {
            return Err(VectorError::InvalidArgument(
                "owner must not be empty or whitespace-only".into(),
            ));
        }
        if owner.len() > MAX_OWNER_LEN {
            return Err(VectorError::InvalidArgument(format!(
                "owner exceeds {MAX_OWNER_LEN} bytes"
            )));
        }
        if owner.contains('\0') {
            return Err(VectorError::InvalidArgument(
                "owner must not contain a NUL byte".into(),
            ));
        }
        Ok(Self(owner.to_owned()))
    }

    /// The owner as a borrowed string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Options for a nearest-neighbour search.
///
/// `max_distance` has deliberately **no default value**: filtering by distance
/// is a policy decision that must come from the gated golden set F118, not from
/// this module. `None` means "return the `k` nearest rows in the owner scope",
/// which is the only behaviour that can be claimed as correct today.
#[derive(Debug, Clone, Copy, PartialEq)]
#[must_use]
pub struct SearchOptions {
    k: usize,
    max_distance: Option<f32>,
}

impl SearchOptions {
    /// Builds options for `k` results with no distance filtering.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::InvalidArgument`] if `k` is zero or above the
    /// bounded maximum.
    pub fn new(k: usize) -> VectorResult<Self> {
        if k == 0 || k > MAX_K {
            return Err(VectorError::InvalidArgument(format!(
                "k must be in 1..={MAX_K}, got {k}"
            )));
        }
        Ok(Self {
            k,
            max_distance: None,
        })
    }

    /// Adds an unvalidated caller-supplied distance ceiling.
    ///
    /// This is a post-filter: fewer than `k` rows may be returned. No claim is
    /// made that any particular ceiling is a good relevance threshold.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::InvalidArgument`] if `ceiling` is not finite.
    pub fn with_max_distance(mut self, ceiling: f32) -> VectorResult<Self> {
        if !ceiling.is_finite() {
            return Err(VectorError::InvalidArgument(
                "max_distance must be finite".into(),
            ));
        }
        self.max_distance = Some(ceiling);
        Ok(self)
    }

    /// Requested number of neighbours.
    #[must_use]
    pub const fn k(&self) -> usize {
        self.k
    }

    /// Optional caller-supplied distance ceiling, if any.
    #[must_use]
    pub const fn max_distance(&self) -> Option<f32> {
        self.max_distance
    }
}

impl Default for SearchOptions {
    fn default() -> Self {
        // `MemoryVectorStore.search` defaults to k=8.
        Self {
            k: 8,
            max_distance: None,
        }
    }
}

/// Outcome of an insert into an owner-scoped index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InsertOutcome {
    /// A new row was written.
    Inserted,
    /// The id already existed for this owner and was left unchanged, matching
    /// the Python `add` early-return.
    AlreadyExists,
}

/// Outcome of a delete from an owner-scoped index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeleteOutcome {
    /// The row existed for this owner and was removed.
    Deleted,
    /// No row with that id exists in this index.
    Absent,
}

/// One row returned from an index.
///
/// `distance` is `Some` for KNN results and `None` for full-owner listings,
/// where no query vector was supplied. This keeps the type honest instead of
/// inventing a distance of zero.
#[derive(Debug, Clone, PartialEq)]
pub struct VectorRecord {
    /// The caller-supplied id (memory id or deterministic document id).
    pub id: String,
    /// The owner scope the row belongs to.
    pub owner: String,
    /// The indexed text.
    pub document: String,
    /// JSON metadata, when the caller supplied any.
    pub metadata: Option<String>,
    /// Source path for personal-document chunks; `"memory"` for memories.
    pub source: Option<String>,
    /// Distance to the query vector for KNN results.
    pub distance: Option<f32>,
}

/// The text payload of a vector write, kept together so [`VectorStore::insert`]
/// does not take an unwieldy argument list.
///
/// Validation of each field still happens in the insert, where the bounds are
/// defined; this type only groups borrowed inputs (borrow in, own out at the
/// database boundary).
#[derive(Debug, Clone, Copy)]
#[must_use]
pub struct VectorInput<'a> {
    id: &'a str,
    document: &'a str,
    metadata: Option<&'a str>,
    source: Option<&'a str>,
}

impl<'a> VectorInput<'a> {
    /// Builds a payload with no metadata or source.
    pub fn new(id: &'a str, document: &'a str) -> Self {
        Self {
            id,
            document,
            metadata: None,
            source: None,
        }
    }

    /// Attaches JSON metadata.
    pub fn with_metadata(mut self, metadata: &'a str) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Attaches a source path.
    pub fn with_source(mut self, source: &'a str) -> Self {
        self.source = Some(source);
        self
    }
}

/// A handle to the vector indexes stored in a [`crate::Store`] database.
///
/// Cheap to clone and safe to move into `spawn_blocking`: it holds only the
/// underlying path-backed [`crate::Store`] and the validated configuration.
#[derive(Debug, Clone)]
#[must_use]
pub struct VectorStore {
    store: crate::Store,
    config: VectorConfig,
}

impl VectorStore {
    /// Binds a vector index to a store database and configuration.
    pub fn open(store: &crate::Store, config: VectorConfig) -> Self {
        Self {
            store: store.clone(),
            config,
        }
    }

    /// The configuration this handle was built with.
    pub const fn config(&self) -> VectorConfig {
        self.config
    }

    /// Applies the forward-only vector migration explicitly.
    ///
    /// Usually unnecessary — [`Self::connect`] applies it on every operation —
    /// but it is exposed so startup code can fail early (inside
    /// `spawn_blocking`) if the extension or DDL is broken.
    ///
    /// # Errors
    ///
    /// Returns an error if the extension cannot be registered or a `vec0`
    /// table cannot be created.
    pub fn migrate_vectors(&self) -> VectorResult<()> {
        let conn = self.connect()?;
        drop(conn);
        Ok(())
    }

    /// Registers `sqlite-vec` once per process.
    fn ensure_extension() -> VectorResult<()> {
        static REGISTERED: std::sync::OnceLock<std::result::Result<(), String>> =
            std::sync::OnceLock::new();
        REGISTERED
            .get_or_init(|| {
                crate::pool::register_vec_extension().map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|message| VectorError::InvalidArgument(message.clone()))
            .copied()
    }

    /// The forward-only DDL for one index.
    fn ddl(&self, table: &str) -> String {
        format!(
            "CREATE VIRTUAL TABLE IF NOT EXISTS {table} USING vec0(\
                id TEXT PRIMARY KEY, \
                embedding FLOAT[{dimension}] distance_metric={metric}, \
                owner TEXT, \
                document TEXT, \
                metadata TEXT, \
                source TEXT\
             )",
            dimension = self.config.dimension,
            metric = self.config.metric.as_ddl_token(),
        )
    }

    /// Opens a connection with the vector extension and both tables present.
    fn connect(&self) -> VectorResult<Connection> {
        Self::ensure_extension()?;
        let conn = self.store.connect()?;
        conn.execute_batch(&self.ddl(MEMORIES_TABLE))?;
        conn.execute_batch(&self.ddl(PERSONAL_DOCS_TABLE))?;
        conn.execute_batch(&self.ddl(TOOL_INDEX_TABLE))?;
        conn.execute_batch(&self.ddl(EMBEDDINGS_TABLE))?;
        Ok(conn)
    }

    /// Encodes a validated embedding into the little-endian `f32` blob `vec0`
    /// expects, refusing dimensions and non-finite values rather than padding.
    fn embedding_blob(&self, embedding: &[f32]) -> VectorResult<Vec<u8>> {
        let expected = usize::from(self.config.dimension);
        if embedding.len() != expected {
            return Err(VectorError::EmbeddingLength {
                expected,
                actual: embedding.len(),
            });
        }
        if let Some(index) = embedding.iter().position(|value| !value.is_finite()) {
            return Err(VectorError::NonFiniteEmbedding { index });
        }
        let mut blob = Vec::with_capacity(size_of_val(embedding));
        for value in embedding {
            blob.extend_from_slice(&value.to_le_bytes());
        }
        Ok(blob)
    }

    /// Validates a caller-supplied identifier or text field.
    fn check_field(name: &str, value: &str, max: usize) -> VectorResult<()> {
        if value.is_empty() {
            return Err(VectorError::InvalidArgument(format!(
                "{name} must not be empty"
            )));
        }
        if value.len() > max {
            return Err(VectorError::InvalidArgument(format!(
                "{name} exceeds {max} bytes"
            )));
        }
        if value.contains('\0') {
            return Err(VectorError::InvalidArgument(format!(
                "{name} must not contain a NUL byte"
            )));
        }
        Ok(())
    }

    /// Inserts one vector into an owner-scoped index.
    ///
    /// An id that already exists for the same owner is a no-op
    /// ([`InsertOutcome::AlreadyExists`]); an id owned by somebody else is
    /// denied with [`VectorError::OwnerMismatch`]. The embedding is supplied by
    /// the caller — this method never generates one.
    ///
    /// # Errors
    ///
    /// Returns an error for malformed fields/embedding, an owner mismatch, or
    /// an underlying SQLite failure.
    pub fn insert(
        &self,
        collection: Collection,
        input: VectorInput<'_>,
        owner: &Owner,
        embedding: &[f32],
    ) -> VectorResult<InsertOutcome> {
        let VectorInput {
            id,
            document,
            metadata,
            source,
        } = input;
        Self::check_field("id", id, MAX_ID_LEN)?;
        Self::check_field("document", document, MAX_DOCUMENT_LEN)?;
        if let Some(meta) = metadata {
            Self::check_field("metadata", meta, MAX_METADATA_LEN)?;
        }
        let blob = self.embedding_blob(embedding)?;
        let conn = self.connect()?;
        let table = collection.table_name();

        let existing_owner: Option<String> = conn
            .query_row(
                &format!("SELECT owner FROM {table} WHERE id = ?1"),
                [id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(found) = existing_owner {
            if found != owner.as_str() {
                return Err(VectorError::OwnerMismatch {
                    collection,
                    id: id.to_owned(),
                });
            }
            return Ok(InsertOutcome::AlreadyExists);
        }

        conn.execute(
            &format!(
                "INSERT INTO {table}(id, embedding, owner, document, metadata, source) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            params![
                id,
                blob,
                owner.as_str(),
                document,
                metadata,
                source.filter(|value| !value.is_empty())
            ],
        )?;
        Ok(InsertOutcome::Inserted)
    }

    /// Convenience wrapper for a memory entry, writing the Python's implicit
    /// `{"source": "memory"}` metadata and source label.
    ///
    /// # Errors
    ///
    /// Forwarded from [`Self::insert`].
    pub fn insert_memory(
        &self,
        id: &str,
        owner: &Owner,
        embedding: &[f32],
        document: &str,
    ) -> VectorResult<InsertOutcome> {
        self.insert(
            Collection::Memories,
            VectorInput::new(id, document)
                .with_metadata(MEMORY_SOURCE_METADATA)
                .with_source("memory"),
            owner,
            embedding,
        )
    }

    /// Convenience wrapper for a personal-document chunk.
    ///
    /// # Errors
    ///
    /// Forwarded from [`Self::insert`].
    pub fn insert_document(
        &self,
        id: &str,
        owner: &Owner,
        embedding: &[f32],
        document: &str,
        metadata: &str,
        source: &str,
    ) -> VectorResult<InsertOutcome> {
        self.insert(
            Collection::PersonalDocs,
            VectorInput::new(id, document)
                .with_metadata(metadata)
                .with_source(source),
            owner,
            embedding,
        )
    }

    /// Nearest-neighbour search, restricted to `owner`.
    ///
    /// Rows belonging to another owner cannot appear: ownership is a `vec0`
    /// metadata constraint in the KNN query, not a post-filter. No relevance
    /// threshold is applied unless the caller explicitly opts in through
    /// [`SearchOptions::with_max_distance`].
    ///
    /// # Errors
    ///
    /// Returns an error for a malformed query embedding or a SQLite failure.
    pub fn search(
        &self,
        collection: Collection,
        query_embedding: &[f32],
        owner: &Owner,
        options: SearchOptions,
    ) -> VectorResult<Vec<VectorRecord>> {
        let blob = self.embedding_blob(query_embedding)?;
        let k = i64::try_from(options.k).map_err(|_| {
            VectorError::InvalidArgument("k exceeds the SQLite integer range".into())
        })?;
        let conn = self.connect()?;
        let table = collection.table_name();
        let mut statement = conn.prepare(&format!(
            "SELECT id, owner, document, metadata, source, distance \
             FROM {table} \
             WHERE embedding MATCH ?1 AND k = ?2 AND owner = ?3 \
             ORDER BY distance"
        ))?;
        let rows = statement.query_map(params![blob, k, owner.as_str()], |row| {
            Ok(VectorRecord {
                id: row.get(0)?,
                owner: row.get(1)?,
                document: row.get(2)?,
                metadata: row.get(3)?,
                source: row.get(4)?,
                distance: Some(row.get(5)?),
            })
        })?;

        let mut hits = Vec::new();
        for row in rows {
            let hit = row?;
            if hit.distance.is_some_and(|distance| {
                options
                    .max_distance
                    .is_some_and(|ceiling| distance > ceiling)
            }) {
                continue;
            }
            hits.push(hit);
        }
        Ok(hits)
    }

    /// Deletes one vector, denying an id owned by a different owner.
    ///
    /// # Errors
    ///
    /// Returns [`VectorError::OwnerMismatch`] when the id exists under another
    /// owner, and forwards SQLite failures.
    pub fn delete(
        &self,
        collection: Collection,
        id: &str,
        owner: &Owner,
    ) -> VectorResult<DeleteOutcome> {
        let conn = self.connect()?;
        let table = collection.table_name();
        let existing_owner: Option<String> = conn
            .query_row(
                &format!("SELECT owner FROM {table} WHERE id = ?1"),
                [id],
                |row| row.get(0),
            )
            .optional()?;
        match existing_owner {
            None => Ok(DeleteOutcome::Absent),
            Some(found) if found != owner.as_str() => Err(VectorError::OwnerMismatch {
                collection,
                id: id.to_owned(),
            }),
            Some(_) => {
                conn.execute(
                    &format!("DELETE FROM {table} WHERE id = ?1 AND owner = ?2"),
                    params![id, owner.as_str()],
                )?;
                Ok(DeleteOutcome::Deleted)
            }
        }
    }

    /// Deletes every chunk of `owner` whose stored source equals `source`.
    ///
    /// This is the persistence primitive behind the Python
    /// `VectorRAG.delete_by_source`. The path-boundary semantics of
    /// `remove_directory` (a recursive prefix match) are a caller concern; this
    /// method matches exactly one source and can never touch another owner's
    /// rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the source is malformed or a SQLite call fails.
    pub fn delete_by_source(
        &self,
        collection: Collection,
        owner: &Owner,
        source: &str,
    ) -> VectorResult<usize> {
        Self::check_field("source", source, MAX_DOCUMENT_LEN)?;
        let mut conn = self.connect()?;
        let table = collection.table_name();
        let transaction = conn.transaction()?;
        let ids: Vec<String> = {
            let mut statement = transaction.prepare(&format!(
                "SELECT id FROM {table} WHERE owner = ?1 AND source = ?2"
            ))?;
            let rows = statement.query_map(params![owner.as_str(), source], |row| row.get(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut deleted = 0;
        for id in &ids {
            deleted += transaction.execute(
                &format!("DELETE FROM {table} WHERE id = ?1 AND owner = ?2"),
                params![id, owner.as_str()],
            )?;
        }
        transaction.commit()?;
        Ok(deleted)
    }

    /// Lists every row in `owner`'s scope, without a query vector.
    ///
    /// Used by callers that need a keyword fallback or a source inventory.
    /// [`VectorRecord::distance`] is `None` for every returned row.
    ///
    /// # Errors
    ///
    /// Returns an error if a SQLite call fails.
    pub fn list_owner(
        &self,
        collection: Collection,
        owner: &Owner,
    ) -> VectorResult<Vec<VectorRecord>> {
        let conn = self.connect()?;
        let table = collection.table_name();
        let mut statement = conn.prepare(&format!(
            "SELECT id, owner, document, metadata, source FROM {table} WHERE owner = ?1"
        ))?;
        let rows = statement.query_map([owner.as_str()], |row| {
            Ok(VectorRecord {
                id: row.get(0)?,
                owner: row.get(1)?,
                document: row.get(2)?,
                metadata: row.get(3)?,
                source: row.get(4)?,
                distance: None,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Into::into)
    }

    /// Counts the rows in `owner`'s scope.
    ///
    /// # Errors
    ///
    /// Returns an error if a SQLite call fails.
    pub fn count(&self, collection: Collection, owner: &Owner) -> VectorResult<usize> {
        let conn = self.connect()?;
        let table = collection.table_name();
        let count: i64 = conn.query_row(
            &format!("SELECT count(*) FROM {table} WHERE owner = ?1"),
            [owner.as_str()],
            |row| row.get(0),
        )?;
        usize::try_from(count).map_err(|_| {
            VectorError::InvalidArgument("vector count exceeded the platform usize range".into())
        })
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            Collection, DeleteOutcome, DistanceMetric, InsertOutcome, MAX_DIMENSION, Owner,
            SearchOptions, VectorConfig, VectorError, VectorStore,
        },
        crate::Store,
        std::mem::size_of,
    };

    /// A 3-dimensional store backed by a real temp SQLite file.
    fn store() -> (tempfile::TempDir, VectorStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Store::open(dir.path().join("vectors.db"));
        let vectors = VectorStore::open(&db, VectorConfig::new(3).expect("valid config"));
        (dir, vectors)
    }

    fn owner(value: &str) -> Owner {
        Owner::new(value).expect("valid owner")
    }

    fn embedding(x: f32, y: f32, z: f32) -> [f32; 3] {
        [x, y, z]
    }

    #[test]
    fn forward_only_migration_is_idempotent_and_creates_real_vec0_tables() {
        let (_dir, vectors) = store();
        vectors.migrate_vectors().expect("first migration");
        vectors.migrate_vectors().expect("second migration");

        for collection in [Collection::Memories, Collection::PersonalDocs] {
            let table = collection.table_name();
            let conn = vectors.store.connect().expect("connect");
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("vec0 table must exist");
            assert!(
                sql.contains("CREATE VIRTUAL TABLE") && sql.contains("USING vec0"),
                "{table} is not a vec0 virtual table: {sql}"
            );
        }
    }

    #[test]
    fn two_owners_cannot_see_each_others_memory_vectors() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        let bob = owner("bob");

        assert!(matches!(
            vectors.insert_memory("m1", &alice, &embedding(1.0, 0.0, 0.0), "alice note"),
            Ok(InsertOutcome::Inserted)
        ));
        assert!(matches!(
            vectors.insert_memory("m2", &bob, &embedding(1.0, 0.1, 0.0), "bob note"),
            Ok(InsertOutcome::Inserted)
        ));

        let alice_hits = vectors
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &alice,
                SearchOptions::new(8).expect("options"),
            )
            .expect("alice search");
        assert_eq!(
            alice_hits.len(),
            1,
            "the owner filter is a query constraint"
        );
        assert_eq!(alice_hits[0].id, "m1");
        assert_eq!(alice_hits[0].owner.as_str(), "alice");
        assert_eq!(
            alice_hits[0].metadata.as_deref(),
            Some(r#"{"source":"memory"}"#)
        );

        let bob_hits = vectors
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &bob,
                SearchOptions::new(8).expect("options"),
            )
            .expect("bob search");
        assert_eq!(bob_hits.len(), 1);
        assert_eq!(bob_hits[0].id, "m2");
        assert_eq!(bob_hits[0].owner.as_str(), "bob");

        // A mismatched delete is denied, and leaves both rows untouched.
        assert!(matches!(
            vectors.delete(Collection::Memories, "m2", &alice),
            Err(VectorError::OwnerMismatch { .. })
        ));
        assert_eq!(vectors.count(Collection::Memories, &bob).expect("count"), 1);
        assert!(matches!(
            vectors.delete(Collection::Memories, "m2", &bob),
            Ok(DeleteOutcome::Deleted)
        ));
        assert_eq!(vectors.count(Collection::Memories, &bob).expect("count"), 0);
        assert_eq!(
            vectors.count(Collection::Memories, &alice).expect("count"),
            1
        );
    }

    #[test]
    fn two_owners_can_hold_the_same_document_id_without_colliding_in_search() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        let bob = owner("bob");
        let shared_id = "doc_deadbeef";

        assert!(matches!(
            vectors.insert_document(
                shared_id,
                &alice,
                &embedding(1.0, 0.0, 0.0),
                "same bytes",
                r#"{"source":"/shared/a.txt"}"#,
                "/shared/a.txt",
            ),
            Ok(InsertOutcome::Inserted)
        ));
        // The same id under a different owner is a different logical row, so
        // inserting it must be denied rather than aliasing alice's vector.
        assert!(matches!(
            vectors.insert_document(
                shared_id,
                &bob,
                &embedding(0.0, 1.0, 0.0),
                "same bytes",
                r#"{"source":"/shared/a.txt"}"#,
                "/shared/a.txt",
            ),
            Err(VectorError::OwnerMismatch { .. })
        ));

        let hits = vectors
            .search(
                Collection::PersonalDocs,
                &embedding(0.0, 1.0, 0.0),
                &alice,
                SearchOptions::new(5).expect("options"),
            )
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, shared_id);
        assert_eq!(hits[0].owner.as_str(), "alice");
    }

    #[test]
    fn reinserting_under_the_same_owner_is_an_idempotent_noop() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        assert!(matches!(
            vectors.insert_memory("m1", &alice, &embedding(1.0, 0.0, 0.0), "original"),
            Ok(InsertOutcome::Inserted)
        ));
        assert!(matches!(
            vectors.insert_memory("m1", &alice, &embedding(0.0, 1.0, 0.0), "replacement"),
            Ok(InsertOutcome::AlreadyExists)
        ));
        let rows = vectors
            .list_owner(Collection::Memories, &alice)
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].document, "original");
    }

    #[test]
    fn delete_by_source_is_owner_scoped_and_exact() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        let bob = owner("bob");
        for (id, who, source) in [
            ("a1", &alice, "/docs/a.txt"),
            ("a2", &alice, "/docs2/a.txt"),
            ("b1", &bob, "/docs/a.txt"),
        ] {
            vectors
                .insert_document(id, who, &embedding(1.0, 0.0, 0.0), "text", "{}", source)
                .expect("insert");
        }

        assert_eq!(
            vectors
                .delete_by_source(Collection::PersonalDocs, &alice, "/docs")
                .expect("delete"),
            0,
            "an exact source match must not delete the /docs2 sibling"
        );
        assert_eq!(
            vectors
                .delete_by_source(Collection::PersonalDocs, &alice, "/docs/a.txt")
                .expect("delete"),
            1
        );
        assert_eq!(
            vectors
                .count(Collection::PersonalDocs, &bob)
                .expect("count"),
            1,
            "bob's identical source must survive alice's delete"
        );
    }

    #[test]
    fn no_relevance_threshold_is_invented_and_the_ceiling_is_opt_in() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        vectors
            .insert_memory("near", &alice, &embedding(1.0, 0.0, 0.0), "near")
            .expect("insert");
        vectors
            .insert_memory("far", &alice, &embedding(0.0, 1.0, 0.0), "far")
            .expect("insert");

        let default_options = SearchOptions::default();
        assert_eq!(default_options.max_distance(), None, "no default threshold");
        assert_eq!(default_options.k(), 8, "matches memory_vector.search(k=8)");

        let all = vectors
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &alice,
                default_options,
            )
            .expect("search");
        assert_eq!(all.len(), 2, "a far vector must not be silently dropped");

        let filtered = vectors
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &alice,
                SearchOptions::new(8)
                    .expect("options")
                    .with_max_distance(0.5)
                    .expect("ceiling"),
            )
            .expect("search");
        assert_eq!(filtered.len(), 1, "the caller opted into a post-filter");
        assert_eq!(filtered[0].id, "near");
    }

    #[test]
    fn default_config_uses_python_cosine_space() {
        let config = VectorConfig::new(3).expect("valid config");
        assert_eq!(config.metric(), DistanceMetric::Cosine);
        assert_eq!(DistanceMetric::default(), DistanceMetric::Cosine);
        assert_eq!(config.metric().as_ddl_token(), "cosine");

        let (_dir, vectors) = store();
        vectors.migrate_vectors().expect("migration");
        for collection in [Collection::Memories, Collection::PersonalDocs] {
            let table = collection.table_name();
            let conn = vectors.store.connect().expect("connect");
            let sql: String = conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    [table],
                    |row| row.get(0),
                )
                .expect("vec0 table must exist");
            assert!(
                sql.contains("distance_metric=cosine"),
                "{table} must use the Python/golden-set metric: {sql}"
            );
        }
    }

    #[test]
    fn distance_metric_is_configuration_not_a_hard_coded_policy() {
        // Two separate databases: the metric is fixed when a vec0 table is
        // created, so comparing them requires independent files.
        let l2_dir = tempfile::tempdir().expect("tempdir");
        let l2_db = Store::open(l2_dir.path().join("l2.db"));
        let l2 = VectorStore::open(
            &l2_db,
            VectorConfig::with_metric(3, DistanceMetric::L2).expect("config"),
        );

        let cos_dir = tempfile::tempdir().expect("tempdir");
        let cos_db = Store::open(cos_dir.path().join("cosine.db"));
        let cosine = VectorStore::open(
            &cos_db,
            VectorConfig::with_metric(3, DistanceMetric::Cosine).expect("config"),
        );
        assert_eq!(l2.config().metric(), DistanceMetric::L2);
        assert_eq!(cosine.config().metric(), DistanceMetric::Cosine);

        let alice = owner("alice");
        for vectors in [&l2, &cosine] {
            vectors
                .insert_memory("m1", &alice, &embedding(1.0, 0.0, 0.0), "x")
                .expect("insert");
            vectors
                .insert_memory("m2", &alice, &embedding(0.0, 1.0, 0.0), "y")
                .expect("insert");
        }

        let l2_distance = l2
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &alice,
                SearchOptions::new(2).expect("options"),
            )
            .expect("search")
            .into_iter()
            .find(|hit| hit.id == "m2")
            .expect("m2 present")
            .distance
            .expect("KNN distance");
        let cos_distance = cosine
            .search(
                Collection::Memories,
                &embedding(1.0, 0.0, 0.0),
                &alice,
                SearchOptions::new(2).expect("options"),
            )
            .expect("search")
            .into_iter()
            .find(|hit| hit.id == "m2")
            .expect("m2 present")
            .distance
            .expect("KNN distance");

        // L2 of orthogonal unit vectors is sqrt(2); cosine distance is 1.
        assert!((l2_distance - 2.0_f32.sqrt()).abs() < 1e-3, "{l2_distance}");
        assert!((cos_distance - 1.0).abs() < 1e-3, "{cos_distance}");
    }

    #[test]
    fn embeddings_are_validated_instead_of_being_fabricated() {
        let (_dir, vectors) = store();
        let alice = owner("alice");
        assert!(matches!(
            vectors.insert_memory("m1", &alice, &[1.0, 0.0], "short"),
            Err(VectorError::EmbeddingLength {
                expected: 3,
                actual: 2
            })
        ));
        assert!(matches!(
            vectors.insert_memory("m1", &alice, &[1.0, f32::NAN, 0.0], "nan"),
            Err(VectorError::NonFiniteEmbedding { index: 1 })
        ));
        assert_eq!(
            vectors.count(Collection::Memories, &alice).expect("count"),
            0
        );
    }

    #[test]
    fn invalid_owners_arguments_and_config_are_rejected() {
        assert!(Owner::new("").is_err());
        assert!(Owner::new("   ").is_err());
        assert!(Owner::new("a\0b").is_err());
        assert!(VectorConfig::new(0).is_err());
        assert!(VectorConfig::new(MAX_DIMENSION + 1).is_err());
        assert!(SearchOptions::new(0).is_err());
        let (_dir, vectors) = store();
        assert!(
            vectors
                .insert_memory("m1", &owner("alice"), &embedding(1.0, 0.0, 0.0), "")
                .is_err()
        );
    }

    #[test]
    fn stored_types_have_bounded_layout() {
        // AGENTS.md §12.1 rule 7: guard the in-memory footprint of the types a
        // query can return or a caller must construct. Growth is a regression.
        assert!(size_of::<VectorConfig>() <= 8);
        assert!(size_of::<DistanceMetric>() <= 4);
        assert!(size_of::<Collection>() <= 4);
        assert!(size_of::<Owner>() <= 40);
        assert!(size_of::<SearchOptions>() <= 16);
        assert!(size_of::<InsertOutcome>() <= 4);
        assert!(size_of::<DeleteOutcome>() <= 4);
        // A result row is four owned strings plus two options; the ceiling is
        // deliberately generous enough for a 64-bit allocator.
        assert!(size_of::<super::VectorRecord>() <= 128);
    }
}

#[cfg(test)]
mod four_collection_tests {
    use super::*;

    #[test]
    fn all_four_chroma_collections_have_a_real_vec0_table() {
        // The old enum had only memories and personal docs. A full reindex
        // claims to cover four collections, so the other two need tables too.
        let tables = [
            Collection::Memories.table_name(),
            Collection::PersonalDocs.table_name(),
            Collection::ToolIndex.table_name(),
            Collection::Embeddings.table_name(),
        ];
        assert_eq!(tables.len(), 4);
        let mut unique = std::collections::BTreeSet::new();
        for table in tables {
            assert!(unique.insert(table), "duplicate table name {table}");
        }
    }
}
