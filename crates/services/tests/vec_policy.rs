//! Behavioural tests for the pure policies in `odysseus_services::vec_policy`.
//!
//! The module is included by path so this target stays self-contained while
//! `lib.rs` is wired by the integrator. Each group pins one of the four
//! load-bearing decisions: exactly four collections, a reindex that reads
//! source records rather than the index, an embedding backend owned by one
//! crate only, and a golden-set gate at top-10 / 0.90. A stubbed or weakened
//! policy fails at least one test in every group.

#[path = "../src/vec_policy.rs"]
pub mod vec_policy;

use vec_policy::{
    AgreementError, AgreementReport, AgreementVerdict, BackendReference, CaptureProvenance,
    CollectionState, EMBEDDING_BACKEND_CRATE, EmbeddingBackend, GOLDEN_AGREEMENT_THRESHOLD,
    GOLDEN_CAPTURED_COLLECTIONS, GOLDEN_QUERY_COUNT, GOLDEN_SCHEMA_VERSION, GOLDEN_TOP_K,
    GoldenCollection, GoldenManifest, GoldenMetric, ManifestRefusal, PINNED_METRIC_DDL_TOKEN,
    PINNED_VECTOR_METRIC, RankedIds, RecordedEvidence, ReindexRefusal, ReindexSource,
    VecCollection, VectorMetric, VectorMetricRefusal, agreement_verdict, backend_reference_allowed,
    evaluate_golden_agreement, full_reindex_plan, pin_vector_metric, plan_full_reindex,
    validate_golden_manifest,
};

// ── T0811: the closed set of four collections ───────────────────────────────

#[test]
fn there_are_exactly_four_vec_collections() {
    assert_eq!(VecCollection::ALL.len(), 4);
    assert_eq!(
        VecCollection::ALL,
        [
            VecCollection::ToolIndex,
            VecCollection::PersonalDocs,
            VecCollection::Memories,
            VecCollection::Embeddings,
        ],
        "adding, dropping or reordering a collection changes the migration contract"
    );
    assert_eq!(VecCollection::ToolIndex.as_str(), "tool_index");
    assert_eq!(VecCollection::PersonalDocs.as_str(), "rag");
    assert_eq!(VecCollection::Memories.as_str(), "memories");
    assert_eq!(VecCollection::Embeddings.as_str(), "embeddings");

    let names: std::collections::BTreeSet<_> =
        VecCollection::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(names.len(), 4, "collection names must be distinct");
}

#[test]
fn a_full_reindex_reads_source_records_and_covers_all_four_collections() {
    let plan = full_reindex_plan();
    assert_eq!(plan.source(), ReindexSource::SourceRecords);
    assert_eq!(plan.collections(), VecCollection::ALL);
    for collection in VecCollection::ALL {
        assert!(plan.covers(collection), "missing {collection:?}");
    }
    assert_eq!(plan_full_reindex(ReindexSource::SourceRecords), Ok(plan));
}

#[test]
fn reindexing_the_existing_index_is_refused() {
    assert_eq!(
        plan_full_reindex(ReindexSource::ExistingIndex),
        Err(ReindexRefusal::IndexAsSource),
        "a rebuild from the index would carry stale vectors across a metric change"
    );
    assert_ne!(ReindexSource::ExistingIndex, ReindexSource::SourceRecords);
}

// ── T4463: cosine is pinned; the L2 default is not Python's metric ──────────

#[test]
fn cosine_is_pinned_and_l2_is_refused() {
    assert_eq!(PINNED_VECTOR_METRIC, VectorMetric::Cosine);
    assert_eq!(PINNED_METRIC_DDL_TOKEN, "cosine");
    assert_eq!(
        pin_vector_metric(VectorMetric::Cosine),
        Ok(VectorMetric::Cosine)
    );
    for metric in [VectorMetric::L2, VectorMetric::Other] {
        assert_eq!(
            pin_vector_metric(metric),
            Err(VectorMetricRefusal::NotCosine),
            "{metric:?} would invalidate the cosine-calibrated golden set"
        );
    }
    // The fixture and the pinned policy agree.
    assert_eq!(captured_manifest().metric, GoldenMetric::Cosine);
}

// ── T0812: the backend swap is a one-crate change ───────────────────────────

#[test]
fn the_embedding_runtime_has_one_owner_crate() {
    assert_eq!(EMBEDDING_BACKEND_CRATE, "odysseus-ml");
    assert_eq!(EmbeddingBackend::ALL, [EmbeddingBackend::Ort]);
    assert_eq!(EmbeddingBackend::Ort.owning_crate(), "odysseus-ml");
    assert_eq!(EmbeddingBackend::Ort.dependency_name(), "ort");
    for backend in EmbeddingBackend::ALL {
        assert_eq!(backend.owning_crate(), EMBEDDING_BACKEND_CRATE);
    }
}

#[test]
fn ort_types_outside_the_ml_crate_are_refused() {
    let allowed = BackendReference {
        backend: EmbeddingBackend::Ort,
        from_crate: "odysseus-ml",
    };
    assert!(backend_reference_allowed(allowed));

    for from_crate in [
        "odysseus-services",
        "odysseus-store",
        "odysseus-agent",
        "odysseus-web",
        "apps/odysseus-server",
        "odysseus-ml-extra",
    ] {
        let reference = BackendReference {
            backend: EmbeddingBackend::Ort,
            from_crate,
        };
        assert!(
            !backend_reference_allowed(reference),
            "{from_crate} must not name the runtime's types"
        );
    }
}

// ── T0813: golden-set manifest validation ───────────────────────────────────

const CAPTURED_COLLECTIONS: [GoldenCollection<'static>; 3] = [
    GoldenCollection {
        name: "odysseus_rag_fastembed",
        state: CollectionState::EmptyAtCapture,
    },
    GoldenCollection {
        name: "odysseus_memories_fastembed",
        state: CollectionState::EmptyAtCapture,
    },
    GoldenCollection {
        name: "odysseus_tool_index_fastembed",
        state: CollectionState::PopulatedAtCapture,
    },
];

fn captured_manifest() -> GoldenManifest<'static> {
    GoldenManifest {
        schema_version: 1,
        query_count: 200,
        top_k: 10,
        metric: GoldenMetric::Cosine,
        provenance: CaptureProvenance::BeforeRemoval,
        evidence: RecordedEvidence::Complete,
        collections: &CAPTURED_COLLECTIONS,
    }
}

#[test]
fn the_recorded_s11_manifest_validates() {
    assert_eq!(GOLDEN_SCHEMA_VERSION, 1);
    assert_eq!(GOLDEN_QUERY_COUNT, 200);
    assert_eq!(GOLDEN_CAPTURED_COLLECTIONS.len(), 3);
    assert_eq!(
        validate_golden_manifest(&captured_manifest()),
        Ok(()),
        "the captured fixture is the calibration baseline"
    );
}

#[test]
fn manifest_shape_drift_is_refused_field_by_field() {
    let mut manifest = captured_manifest();
    manifest.schema_version = 2;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::SchemaVersion)
    );

    let mut manifest = captured_manifest();
    manifest.query_count = 199;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::QueryCount)
    );

    let mut manifest = captured_manifest();
    manifest.top_k = 9;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::TopK)
    );
}

#[test]
fn manifest_requires_cosine_pre_removal_capture_and_full_evidence() {
    let mut manifest = captured_manifest();
    manifest.metric = GoldenMetric::Other;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Metric)
    );

    let mut manifest = captured_manifest();
    manifest.provenance = CaptureProvenance::AfterRemoval;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Provenance)
    );

    let mut manifest = captured_manifest();
    manifest.evidence = RecordedEvidence::Incomplete;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Evidence)
    );
}

#[test]
fn manifest_rejects_missing_extra_duplicate_and_unknown_collections() {
    let missing = [CAPTURED_COLLECTIONS[0], CAPTURED_COLLECTIONS[1]];
    let mut manifest = captured_manifest();
    manifest.collections = &missing;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Collections)
    );

    let duplicated = [
        CAPTURED_COLLECTIONS[0],
        CAPTURED_COLLECTIONS[1],
        CAPTURED_COLLECTIONS[1],
    ];
    let mut manifest = captured_manifest();
    manifest.collections = &duplicated;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Collections)
    );

    let unknown = [
        CAPTURED_COLLECTIONS[0],
        GoldenCollection {
            name: "odysseus_unknown_fastembed",
            state: CollectionState::PopulatedAtCapture,
        },
        CAPTURED_COLLECTIONS[2],
    ];
    let mut manifest = captured_manifest();
    manifest.collections = &unknown;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Collections)
    );

    let mut extra = CAPTURED_COLLECTIONS.to_vec();
    extra.push(CAPTURED_COLLECTIONS[2]);
    let mut manifest = captured_manifest();
    manifest.collections = &extra;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::Collections)
    );
}

#[test]
fn an_entirely_empty_capture_cannot_be_a_baseline() {
    let empty = [
        GoldenCollection {
            name: "odysseus_rag_fastembed",
            state: CollectionState::EmptyAtCapture,
        },
        GoldenCollection {
            name: "odysseus_memories_fastembed",
            state: CollectionState::EmptyAtCapture,
        },
        GoldenCollection {
            name: "odysseus_tool_index_fastembed",
            state: CollectionState::EmptyAtCapture,
        },
    ];
    let mut manifest = captured_manifest();
    manifest.collections = &empty;
    assert_eq!(
        validate_golden_manifest(&manifest),
        Err(ManifestRefusal::NoPopulatedCollection)
    );
}

// ── T0819: top-10 agreement at the agreed threshold ─────────────────────────

const TOP_IDS: [&str; 10] = ["a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9"];
const TOP_IDS_PLUS_RANK_ELEVEN: [&str; 11] = [
    "a0", "a1", "a2", "a3", "a4", "a5", "a6", "a7", "a8", "a9", "a10",
];
const OTHER_TOP_IDS: [&str; 10] = ["b0", "b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8", "b9"];
const DUPLICATED_TOP_IDS: [&str; 10] = ["a0", "a0", "a0", "a0", "a0", "a0", "a0", "a0", "a0", "a0"];

fn golden_rows(count: usize) -> Vec<RankedIds<'static>> {
    (0..count)
        .map(|_| RankedIds {
            query_id: "q000",
            ids: &TOP_IDS,
        })
        .collect()
}

#[test]
fn the_gate_is_top_ten_at_the_agreed_threshold() {
    assert_eq!(GOLDEN_TOP_K, 10);
    assert_eq!(GOLDEN_AGREEMENT_THRESHOLD.to_bits(), 0.90_f64.to_bits());
    assert_eq!(agreement_verdict(0.90), AgreementVerdict::Pass);
    assert_eq!(
        agreement_verdict(0.899_999),
        AgreementVerdict::BelowThreshold
    );
    assert_eq!(
        agreement_verdict(f64::NAN),
        AgreementVerdict::BelowThreshold
    );
    assert_eq!(
        agreement_verdict(f64::INFINITY),
        AgreementVerdict::BelowThreshold
    );
}

#[test]
fn only_the_first_ten_ranks_are_compared() {
    let golden = [RankedIds {
        query_id: "q000",
        ids: &TOP_IDS,
    }];
    let replayed = [RankedIds {
        query_id: "q000",
        ids: &TOP_IDS_PLUS_RANK_ELEVEN,
    }];
    let report = evaluate_golden_agreement(&golden, &replayed).unwrap();
    assert_eq!(report.agreements, 10);
    assert!(f64_near(report.ratio, 1.0));
    assert_eq!(report.verdict, AgreementVerdict::Pass);
}

#[test]
fn duplicate_replayed_ids_cannot_inflate_agreement() {
    let golden = [RankedIds {
        query_id: "q000",
        ids: &TOP_IDS,
    }];
    let replayed = [RankedIds {
        query_id: "q000",
        ids: &DUPLICATED_TOP_IDS,
    }];
    let report = evaluate_golden_agreement(&golden, &replayed).unwrap();
    assert_eq!(report.agreements, 1);
    assert_eq!(report.verdict, AgreementVerdict::BelowThreshold);
}

#[test]
fn agreement_cannot_be_evaluated_on_empty_or_mismatched_sets() {
    assert_eq!(
        evaluate_golden_agreement(&[], &[]),
        Err(AgreementError::EmptyGoldenSet)
    );
    let golden = [RankedIds {
        query_id: "q000",
        ids: &TOP_IDS,
    }];
    assert_eq!(
        evaluate_golden_agreement(&golden, &[]),
        Err(AgreementError::QuerySetMismatch)
    );
    let wrong_id = [RankedIds {
        query_id: "q001",
        ids: &TOP_IDS,
    }];
    assert_eq!(
        evaluate_golden_agreement(&golden, &wrong_id),
        Err(AgreementError::QuerySetMismatch)
    );
}

#[test]
fn ninety_percent_top_ten_agreement_passes_and_one_slot_less_fails() {
    let golden = golden_rows(200);
    assert_eq!(golden.len(), GOLDEN_QUERY_COUNT);

    // 20 of 200 queries miss all ten top-10 ids: (2000 - 200) / 2000 = 0.90.
    let mut replayed = golden_rows(200);
    for row in replayed.iter_mut().take(20) {
        row.ids = &OTHER_TOP_IDS;
    }
    let report = evaluate_golden_agreement(&golden, &replayed).unwrap();
    assert_eq!(report.queries, 200);
    assert_eq!(report.agreements, 1800);
    assert!(f64_near(report.ratio, 0.90));
    assert_eq!(report.verdict, AgreementVerdict::Pass);

    // One more miss drops the ratio below the agreed gate.
    replayed[20].ids = &OTHER_TOP_IDS;
    let report = evaluate_golden_agreement(&golden, &replayed).unwrap();
    assert_eq!(report.agreements, 1790);
    assert!(f64_near(report.ratio, 0.895));
    assert_eq!(report.verdict, AgreementVerdict::BelowThreshold);
}

#[test]
fn the_report_is_pure_and_repeatable() {
    let golden = golden_rows(8);
    let first = evaluate_golden_agreement(&golden, &golden);
    let second = evaluate_golden_agreement(&golden, &golden);
    assert_eq!(first, second);
    let expected = AgreementReport {
        queries: 8,
        agreements: 80,
        ratio: 1.0,
        verdict: AgreementVerdict::Pass,
    };
    assert_eq!(first, Ok(expected));
}

fn f64_near(left: f64, right: f64) -> bool {
    (left - right).abs() < 1e-12
}
