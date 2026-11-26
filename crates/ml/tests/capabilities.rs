//! Tests for the pure ML capability decisions (T4447).
//!
//! The module is included by path so this target compiles before the crate
//! root wires it up. No model, runtime, socket, clock or file is touched: the
//! tests pin the fill/REMOVE table and the fail-closed EP selection.

#![allow(
    unreachable_pub,
    reason = "library module included by path in a test binary"
)]

#[path = "../src/capabilities.rs"]
pub mod capabilities;

use capabilities::{
    CAPABILITY_DECISIONS, CORE_ML_EP, CPU_EP, Capability, DIRECT_ML_EP, Disposition,
    ExecutionProviderDecision, decision, execution_provider_decision,
};

#[test]
fn embeddings_is_the_capability_filled_here_and_is_not_a_fake_implementation() {
    let entry = decision(Capability::OnnxEmbeddings).expect("embeddings decision");
    assert_eq!(entry.disposition, Disposition::Fill);
    assert!(entry.reason.contains("F124"));
    assert!(entry.reason.contains("ort"));
    assert!(entry.reason.contains("no ort dependency is declared today"));
}

#[test]
fn the_three_local_image_capabilities_are_removed_with_their_spike_reasons() {
    for (capability, feature, spike) in [
        (Capability::SegmentAnythingMask, "F168", "S3"),
        (Capability::RemoveBackground, "F169", "S5"),
        (Capability::LocalDiffusion, "F176", "S9"),
    ] {
        let entry = decision(capability).expect("removed capability decision");
        assert_eq!(entry.disposition, Disposition::Removed, "{feature}");
        assert!(
            entry.reason.contains(feature),
            "{feature}: {reason}",
            reason = entry.reason
        );
        assert!(
            entry.reason.contains(spike),
            "{feature}: {reason}",
            reason = entry.reason
        );
    }
}

#[test]
fn every_capability_has_exactly_one_decision_with_a_specific_reason() {
    assert_eq!(CAPABILITY_DECISIONS.len(), 12);
    let mut seen = std::collections::BTreeSet::new();
    for entry in CAPABILITY_DECISIONS {
        assert!(
            seen.insert(entry.capability),
            "duplicate {:?}",
            entry.capability
        );
        assert!(
            entry.reason.len() > 40,
            "{:?} has a placeholder reason",
            entry.capability
        );
    }
    assert_eq!(seen.len(), 12);
    assert_eq!(
        CAPABILITY_DECISIONS
            .iter()
            .filter(|entry| entry.disposition == Disposition::Fill)
            .count(),
        6
    );
    assert_eq!(
        CAPABILITY_DECISIONS
            .iter()
            .filter(|entry| entry.disposition == Disposition::Removed)
            .count(),
        6
    );
}

#[test]
fn missing_coreml_refuses_even_when_cpu_is_available() {
    let verdict = execution_provider_decision(CORE_ML_EP, &[CPU_EP]);
    assert_eq!(
        verdict,
        ExecutionProviderDecision::Refuse {
            requested: CORE_ML_EP.to_owned(),
            cpu_available: true,
        }
    );
    assert!(!verdict.allowed());
}

#[test]
fn missing_directml_refuses_even_when_cpu_is_available() {
    let verdict = execution_provider_decision(DIRECT_ML_EP, &[CPU_EP, "cuda"]);
    assert_eq!(
        verdict,
        ExecutionProviderDecision::Refuse {
            requested: DIRECT_ML_EP.to_owned(),
            cpu_available: true,
        }
    );
    assert!(!verdict.allowed());
}

#[test]
fn an_available_provider_is_selected_verbatim_and_case_insensitively() {
    let verdict = execution_provider_decision(" CoreML ", &[CPU_EP, "coreml"]);
    assert_eq!(
        verdict,
        ExecutionProviderDecision::Use {
            name: "CoreML".to_owned(),
        }
    );
    assert!(verdict.allowed());
    let direct = execution_provider_decision("DiReCtMl", &["directml"]);
    assert_eq!(
        direct,
        ExecutionProviderDecision::Use {
            name: "DiReCtMl".to_owned(),
        }
    );
}

#[test]
fn empty_unknown_and_cpu_free_requests_fail_closed() {
    for requested in ["", "   ", "metal", "cpu"] {
        let verdict = execution_provider_decision(requested, &["cuda", "tensorrt"]);
        assert!(!verdict.allowed(), "{requested:?} must not be selected");
    }
    let cpu = execution_provider_decision("cpu", &["cpu"]);
    assert_eq!(
        cpu,
        ExecutionProviderDecision::Use {
            name: CPU_EP.to_owned(),
        }
    );
}

#[test]
fn no_unavailable_request_can_start_inference_on_cpu() {
    for requested in [CORE_ML_EP, DIRECT_ML_EP, "cuda", "tensorrt"] {
        let verdict = execution_provider_decision(requested, &[CPU_EP]);
        assert!(!verdict.allowed(), "{requested} silently fell back to CPU");
        assert!(
            matches!(
                verdict,
                ExecutionProviderDecision::Refuse {
                    cpu_available: true,
                    ..
                }
            ),
            "{requested} silently fell back to CPU"
        );
    }
}
