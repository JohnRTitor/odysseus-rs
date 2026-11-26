//! Pure `sqlite-vec` policy: the four vector collections, a full reindex from
//! source records, the single-crate embedding-backend isolation rule, and the
//! S11 golden-set gates.
//!
//! Ported from `src/rag_vector.py`, `src/memory_vector.py`,
//! `src/embedding_lanes.py` and `src/tool_index.py`; the decisions themselves
//! are recorded in `DATA_MIGRATION.md` §5.1–§5.4 and `SPIKE_RESULTS.md` §S11.
//! Nothing here opens a database, calls an embedding endpoint, loads an ONNX
//! graph, or reads the clock. Every fact is supplied by the caller and this
//! module only decides.
//!
//! Three rules are load-bearing and mutation-checked by
//! `crates/services/tests/vec_policy.rs`:
//!
//! 1. There are **exactly four** collections to migrate. Adding, dropping or
//!    renaming one is a policy change, not a data change.
//! 2. A full reindex reads **source records** (documents, memory entries and
//!    tool descriptions), never the existing index: exported vectors are
//!    useless across a metric change (`DATA_MIGRATION.md` §5.4).
//! 3. The ONNX runtime is owned by `odysseus-ml` alone, so swapping the
//!    embedding backend stays a one-crate change (`AGENTS.md` §8/§9).
//!
//! The golden-set constants below are the recorded S11 calibration: 200
//! queries, `top-10` results, an explicitly declared `cosine` metric, and a
//! minimum agreement gate. `DATA_MIGRATION.md` §5.3 requires chosen thresholds
//! to live as constants with a citation rather than be hand-tuned later.
//!
//! # T4463 — the metric is cosine, not L2
//!
//! Python declares `hnsw:space: cosine` on every embedding lane
//! (`src/embedding_lanes.py:81`) and the fixture records the same. The
//! `sqlite-vec` L2 default is a library default, **not** the metric the Python
//! collections used: building `VectorConfig` with L2 would invalidate the S11
//! thresholds calibrated on cosine. [`PINNED_VECTOR_METRIC`] is the policy the
//! store-side configuration must honor; this module holds the decision even
//! though the `VectorConfig` constructor lives in `odysseus-store`.
#![deny(missing_docs)]

use std::collections::BTreeSet;

// ── T0811: the four collections and the full reindex decision ───────────────

/// The four ChromaDB collections that the in-process `sqlite-vec` indexes
/// replace (`DATA_MIGRATION.md` §5.1 and the collection inventory at line 42).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VecCollection {
    /// Tool-selection RAG, built by `tool_index.py:175`.
    ToolIndex,
    /// Personal-document RAG, built by `rag_vector.py`.
    PersonalDocs,
    /// Semantic memory, built by `memory_vector.py`.
    Memories,
    /// Per-lane embedding collections, built by `embedding_lanes.py`.
    Embeddings,
}

impl VecCollection {
    /// The closed set of collections. Its length is part of the contract: a
    /// missing or extra collection must break a caller, not pass unnoticed.
    pub const ALL: [Self; 4] = [
        Self::ToolIndex,
        Self::PersonalDocs,
        Self::Memories,
        Self::Embeddings,
    ];

    /// The collection's short name, as used by the migration documents.
    ///
    /// The physical ChromaDB names are `odysseus_{name}_fastembed` for the
    /// captured lanes; `memories` is plural there, matching the fixture.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolIndex => "tool_index",
            Self::PersonalDocs => "rag",
            Self::Memories => "memories",
            Self::Embeddings => "embeddings",
        }
    }
}

/// Where a rebuild gets its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReindexSource {
    /// Original records: documents, memory entries and tool descriptions.
    /// These still exist after ChromaDB is removed and can be re-embedded.
    SourceRecords,
    /// Rows already in the vector index. Never a valid reindex source: it
    /// would preserve vectors calibrated against the old metric.
    ExistingIndex,
}

/// Why a reindex request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReindexRefusal {
    /// Reindexing from the index itself was requested.
    IndexAsSource,
}

/// A validated decision to rebuild all four collections from source records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReindexPlan {
    source: ReindexSource,
    collections: [VecCollection; 4],
}

impl ReindexPlan {
    /// The rows the rebuild must read. Always [`ReindexSource::SourceRecords`].
    #[must_use]
    pub const fn source(self) -> ReindexSource {
        self.source
    }

    /// The collections the rebuild covers. Always [`VecCollection::ALL`].
    #[must_use]
    pub const fn collections(self) -> [VecCollection; 4] {
        self.collections
    }

    /// Whether this plan rebuilds `collection`.
    #[must_use]
    pub fn covers(self, collection: VecCollection) -> bool {
        self.collections.contains(&collection)
    }
}

/// Validates a proposed reindex source.
///
/// Only [`ReindexSource::SourceRecords`] is accepted. A rebuild that reads the
/// existing index is refused rather than silently preserving stale vectors
/// (`DATA_MIGRATION.md` §5.4: *"Exported vectors are useless across a metric
/// change"*).
///
/// # Errors
///
/// Returns [`ReindexRefusal::IndexAsSource`] when `source` is
/// [`ReindexSource::ExistingIndex`].
pub fn plan_full_reindex(source: ReindexSource) -> Result<ReindexPlan, ReindexRefusal> {
    if source == ReindexSource::ExistingIndex {
        return Err(ReindexRefusal::IndexAsSource);
    }
    Ok(ReindexPlan {
        source,
        collections: VecCollection::ALL,
    })
}

/// The canonical full reindex: all four collections, built from source.
///
/// This is the decision callers should use; [`plan_full_reindex`] is the
/// validating form for a source supplied by configuration.
#[must_use]
pub fn full_reindex_plan() -> ReindexPlan {
    ReindexPlan {
        source: ReindexSource::SourceRecords,
        collections: VecCollection::ALL,
    }
}

// ── T4463: the pinned distance metric ───────────────────────────────────────

/// A distance metric a caller might propose for a ported index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorMetric {
    /// Cosine distance (`1 - cosine_similarity`), the pinned policy.
    Cosine,
    /// Squared-Euclidean L2: `sqlite-vec`'s default, but not the baseline metric.
    L2,
    /// Any other metric; it cannot be scored against the golden set.
    Other,
}

/// The metric every ported vector index must be configured with.
///
/// Python's ChromaDB lanes declare `hnsw:space: cosine`
/// (`src/embedding_lanes.py:81`) and `docs/baseline/vector_golden_set.json`
/// records the same. The claim that L2 is what the Python collections used is
/// false: thresholds calibrated on cosine are invalid under L2, so an explicit
/// cosine configuration is required rather than the `sqlite-vec` default.
pub const PINNED_VECTOR_METRIC: VectorMetric = VectorMetric::Cosine;

/// The `vec0` DDL token matching [`PINNED_VECTOR_METRIC`].
pub const PINNED_METRIC_DDL_TOKEN: &str = "cosine";

/// Why a proposed vector metric was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorMetricRefusal {
    /// Only cosine can be compared against the recorded golden set.
    NotCosine,
}

/// Validate a proposed metric against the pinned policy.
///
/// # Errors
///
/// Returns [`VectorMetricRefusal::NotCosine`] for L2 or any other metric, so a
/// configuration change cannot silently invalidate the S11 agreement gate.
pub fn pin_vector_metric(metric: VectorMetric) -> Result<VectorMetric, VectorMetricRefusal> {
    if metric == VectorMetric::Cosine {
        Ok(metric)
    } else {
        Err(VectorMetricRefusal::NotCosine)
    }
}

// ── T0812: single-crate embedding backend isolation ─────────────────────────

/// The only crate allowed to declare the ONNX runtime as a dependency.
pub const EMBEDDING_BACKEND_CRATE: &str = "odysseus-ml";

/// The embedding runtime behind the policy.
///
/// There is exactly one backend today. Swapping it replaces this variant and
/// its owner; nothing outside the owning crate may name the runtime's types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EmbeddingBackend {
    /// ONNX Runtime, declared only in `odysseus-ml` (`AGENTS.md` §8/§9).
    Ort,
}

impl EmbeddingBackend {
    /// The closed set of supported backends.
    pub const ALL: [Self; 1] = [Self::Ort];

    /// The crate that owns this backend's types and dependency declaration.
    #[must_use]
    pub const fn owning_crate(self) -> &'static str {
        match self {
            Self::Ort => EMBEDDING_BACKEND_CRATE,
        }
    }

    /// The dependency's name, held as a string: this crate must never import
    /// the runtime, so there is no type to refer to here.
    #[must_use]
    pub const fn dependency_name(self) -> &'static str {
        match self {
            Self::Ort => "ort",
        }
    }
}

/// A proposed reference to a backend type from a crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendReference<'a> {
    /// Backend whose type is referenced.
    pub backend: EmbeddingBackend,
    /// Crate containing the reference.
    pub from_crate: &'a str,
}

/// Whether a backend reference stays inside the owning crate.
///
/// The policy is the authority for backend references: a reference from any
/// other crate is refused, which is what makes the runtime a single-crate swap
/// instead of a dependency sprinkled through the workspace.
#[must_use]
pub fn backend_reference_allowed(reference: BackendReference<'_>) -> bool {
    reference.from_crate == reference.backend.owning_crate()
}

// ── T0813: golden-set manifest validation ───────────────────────────────────

/// Schema version of the captured fixture.
pub const GOLDEN_SCHEMA_VERSION: u32 = 1;
/// Number of queries captured by spike S11.
pub const GOLDEN_QUERY_COUNT: usize = 200;
/// Number of ranked ids compared per query (`top-10`).
pub const GOLDEN_TOP_K: usize = 10;
/// Minimum agreement recorded at the gate.
///
/// `DATA_MIGRATION.md` §5.3 step 3 chooses the threshold from the golden set;
/// step 4 requires it to be recorded as a constant. A replay must agree on at
/// least 90% of the compared top-`GOLDEN_TOP_K` slots.
pub const GOLDEN_AGREEMENT_THRESHOLD: f64 = 0.90;

/// The three collections the S11 capture actually recorded, by fixture name.
///
/// The RAG and memory lanes were empty at capture; they are recorded, not
/// omitted. The fourth collection to migrate is the per-lane embedding family,
/// whose rows live inside these three (`DATA_MIGRATION.md` §5.1–§5.3).
pub const GOLDEN_CAPTURED_COLLECTIONS: [&str; 3] = [
    "odysseus_rag_fastembed",
    "odysseus_memories_fastembed",
    "odysseus_tool_index_fastembed",
];

/// Distance metric declared on every captured ChromaDB lane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoldenMetric {
    /// Explicit `hnsw:space: cosine` (`src/embedding_lanes.py:81`).
    Cosine,
    /// Any other metric invalidates the calibrated thresholds.
    Other,
}

/// Whether the capture still had the live service available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureProvenance {
    /// Captured before ChromaDB was removed: the baseline is authentic.
    BeforeRemoval,
    /// Captured afterwards; the baseline cannot be regenerated and is void.
    AfterRemoval,
}

/// What the capture recorded for each hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordedEvidence {
    /// Distance, its `1.0 - distance` complement, and raw vectors.
    Complete,
    /// A missing field makes the fixture unfit for a gate.
    Incomplete,
}

/// Whether a recorded collection held rows at capture time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionState {
    /// Empty, but still recorded honestly in the fixture.
    EmptyAtCapture,
    /// Populated; agreement can be measured against it.
    PopulatedAtCapture,
}

/// One collection entry in the captured manifest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoldenCollection<'a> {
    /// The `collections[].name` value in the fixture.
    pub name: &'a str,
    /// Whether that collection held rows when the capture was taken.
    pub state: CollectionState,
}

/// The pure manifest shape checked before a golden set can be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GoldenManifest<'a> {
    /// Fixture schema version.
    pub schema_version: u32,
    /// Number of recorded queries.
    pub query_count: usize,
    /// Results per query captured by the generator.
    pub top_k: usize,
    /// Declared distance metric.
    pub metric: GoldenMetric,
    /// Capture-time provenance.
    pub provenance: CaptureProvenance,
    /// Whether distance/similarity and vectors were all recorded.
    pub evidence: RecordedEvidence,
    /// Collections recorded at capture, including the empty ones.
    pub collections: &'a [GoldenCollection<'a>],
}

/// Why a golden-set manifest was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestRefusal {
    /// Wrong schema version.
    SchemaVersion,
    /// Wrong number of queries.
    QueryCount,
    /// Wrong number of ranked results per query.
    TopK,
    /// The metric was not the explicitly declared cosine space.
    Metric,
    /// The capture did not happen while ChromaDB was still available.
    Provenance,
    /// Distance/similarity pairs or vectors were not all recorded.
    Evidence,
    /// A collection was missing, duplicated, extra or unknown.
    Collections,
    /// Every recorded collection was empty, so no agreement can be measured.
    NoPopulatedCollection,
}

/// Validates the S11 manifest before it is used as a gate.
///
/// The check is deliberately stricter than "the file parses": a golden set
/// whose provenance, metric, shape or collection set drifted is not a baseline
/// any more (`DATA_MIGRATION.md` §5.3 and `SPIKE_RESULTS.md` §S11). An empty
/// lane is valid; an entirely empty set is not.
///
/// # Errors
///
/// Returns the first failing [`ManifestRefusal`] in the order the fields are
/// listed above, so a caller can tell a shape change from a provenance change.
pub fn validate_golden_manifest(manifest: &GoldenManifest<'_>) -> Result<(), ManifestRefusal> {
    if manifest.schema_version != GOLDEN_SCHEMA_VERSION {
        return Err(ManifestRefusal::SchemaVersion);
    }
    if manifest.query_count != GOLDEN_QUERY_COUNT {
        return Err(ManifestRefusal::QueryCount);
    }
    if manifest.top_k != GOLDEN_TOP_K {
        return Err(ManifestRefusal::TopK);
    }
    if manifest.metric != GoldenMetric::Cosine {
        return Err(ManifestRefusal::Metric);
    }
    if manifest.provenance != CaptureProvenance::BeforeRemoval {
        return Err(ManifestRefusal::Provenance);
    }
    if manifest.evidence != RecordedEvidence::Complete {
        return Err(ManifestRefusal::Evidence);
    }

    let mut seen = BTreeSet::new();
    for collection in manifest.collections {
        if !GOLDEN_CAPTURED_COLLECTIONS.contains(&collection.name) || !seen.insert(collection.name)
        {
            return Err(ManifestRefusal::Collections);
        }
    }
    if seen.len() != GOLDEN_CAPTURED_COLLECTIONS.len() {
        return Err(ManifestRefusal::Collections);
    }
    if manifest
        .collections
        .iter()
        .all(|collection| collection.state == CollectionState::EmptyAtCapture)
    {
        return Err(ManifestRefusal::NoPopulatedCollection);
    }
    Ok(())
}

// ── T0819: top-10 agreement gate ────────────────────────────────────────────

/// One query's ranked ids, captured or replayed, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RankedIds<'a> {
    /// Query identifier, used to pair captured and replayed rows.
    pub query_id: &'a str,
    /// Ranked result ids. Only the first [`GOLDEN_TOP_K`] are compared.
    pub ids: &'a [&'a str],
}

/// Whether the replay meets the agreed agreement gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgreementVerdict {
    /// Agreement clears [`GOLDEN_AGREEMENT_THRESHOLD`].
    Pass,
    /// Agreement is below the gate, non-finite, or unmeasurable.
    BelowThreshold,
}

/// Why agreement could not be evaluated at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgreementError {
    /// No queries were supplied.
    EmptyGoldenSet,
    /// Captured and replayed sets have different lengths, ids or order.
    QuerySetMismatch,
    /// The input is too large to count slots without overflowing.
    InputTooLarge,
}

/// The result of replaying the golden set.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgreementReport {
    /// Number of queries compared.
    pub queries: usize,
    /// Number of agreeing top-`GOLDEN_TOP_K` slots.
    pub agreements: usize,
    /// `agreements / (queries * GOLDEN_TOP_K)`.
    pub ratio: f64,
    /// Whether `ratio` clears the agreed gate.
    pub verdict: AgreementVerdict,
}

/// Applies the agreed gate to an agreement ratio.
///
/// A non-finite ratio fails closed: an unmeasurable replay must never be
/// reported as a pass.
#[must_use]
pub fn agreement_verdict(ratio: f64) -> AgreementVerdict {
    if ratio.is_finite() && ratio >= GOLDEN_AGREEMENT_THRESHOLD {
        AgreementVerdict::Pass
    } else {
        AgreementVerdict::BelowThreshold
    }
}

/// Compares captured and replayed rankings over the top-10 slots.
///
/// Only the first [`GOLDEN_TOP_K`] ids of each row are compared, and each side
/// is de-duplicated so a repeated id cannot inflate the score. Ids are matched
/// by value, not by rank position: a reordering inside the top ten is still a
/// full agreement, while an id that falls out of the top ten is not. Callers
/// pass only the populated-collection queries; empty lanes cannot be scored.
///
/// # Errors
///
/// Returns [`AgreementError::EmptyGoldenSet`] when no queries are supplied,
/// [`AgreementError::QuerySetMismatch`] when the captured and replayed rows do
/// not line up by id, and [`AgreementError::InputTooLarge`] when the slot count
/// would overflow.
#[expect(
    clippy::cast_precision_loss,
    reason = "agreement counts are bounded by the golden set's 200 * 10 slots, which f64 holds exactly"
)]
pub fn evaluate_golden_agreement(
    captured: &[RankedIds<'_>],
    replayed: &[RankedIds<'_>],
) -> Result<AgreementReport, AgreementError> {
    if captured.is_empty() {
        return Err(AgreementError::EmptyGoldenSet);
    }
    if captured.len() != replayed.len() {
        return Err(AgreementError::QuerySetMismatch);
    }
    let slots = captured
        .len()
        .checked_mul(GOLDEN_TOP_K)
        .ok_or(AgreementError::InputTooLarge)?;

    let mut agreements = 0usize;
    for (golden, candidate) in captured.iter().zip(replayed) {
        if golden.query_id != candidate.query_id {
            return Err(AgreementError::QuerySetMismatch);
        }
        let golden_top: BTreeSet<&str> = golden.ids.iter().take(GOLDEN_TOP_K).copied().collect();
        let candidate_top: BTreeSet<&str> =
            candidate.ids.iter().take(GOLDEN_TOP_K).copied().collect();
        agreements += golden_top.intersection(&candidate_top).count();
    }

    let ratio = agreements as f64 / slots as f64;
    Ok(AgreementReport {
        queries: captured.len(),
        agreements,
        ratio,
        verdict: agreement_verdict(ratio),
    })
}
