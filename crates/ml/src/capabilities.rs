//! Pure capability decisions for the isolated ML crate (T4447).
//!
//! `crates/ml/src/lib.rs` is owned by another worker, so the decisions live in
//! this module rather than in the crate root. Nothing here constructs a
//! session, loads a model, reads a clock, opens a file or spawns a process:
//! callers supply the execution providers they observed and apply the returned
//! decision.
//!
//! Two properties are load-bearing:
//!
//! * The only capability this crate is responsible for **filling** is the
//!   ONNX runtime and its embeddings path (F124). This crate declares no
//!   `ort` dependency today, so `Fill` means "implement here, never stub",
//!   not "inference is already wired". `odysseus-store::vectors` injects
//!   embeddings; no stand-in vector is ever fabricated.
//! * The three local image capabilities are **REMOVED with their spike
//!   reasons** (SAM F168/S3, remove-bg F169/S5, diffusion F176/S9). They are
//!   not advertised as implemented, and the image routes that survive proxy
//!   to a registered `ModelEndpoint` instead.
//!
//! A missing `coreml`/`directml` execution provider is a refusal. There is no
//! CPU fallback, even when `cpu` is in the provider list (`AGENTS.md` §7).

#![deny(missing_docs)]

/// A capability that could live in the isolated ML crate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    /// The `ort`/`ort-sys` runtime boundary itself.
    OnnxRuntime,
    /// Local embeddings (F124), the one inference path to fill here.
    OnnxEmbeddings,
    /// CUDA execution provider (S1/T0020).
    CudaEp,
    /// `TensorRT` execution provider (S1/T0020).
    TensorRtEp,
    /// `CoreML` execution provider.
    CoreMlEp,
    /// `DirectML` execution provider.
    DirectMlEp,
    /// SAM image mask (F168, spike S3).
    SegmentAnythingMask,
    /// Local background removal (F169, spike S5).
    RemoveBackground,
    /// Local Stable Diffusion (F176, spike S9).
    LocalDiffusion,
    /// Apple's out-of-process MLX image bridge.
    MlxImageBridge,
    /// Local Kokoro TTS (F338).
    KokoroTts,
    /// Local Whisper STT (F339).
    WhisperStt,
}

/// Whether a capability is implemented here or deliberately not ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    /// Fill this capability in this crate when the runtime lands; never a stub.
    Fill,
    /// Do not port; [`CapabilityDecision::reason`] records the spike decision.
    Removed,
}

/// One capability's fill/REMOVE decision with its evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CapabilityDecision {
    /// Capability being decided.
    pub capability: Capability,
    /// Fill here, or removed with a reason.
    pub disposition: Disposition,
    /// Why this disposition was chosen, not merely what it is.
    pub reason: &'static str,
}

/// The complete capability table for `crates/ml`.
///
/// Six fill decisions (the runtime, embeddings and four EPs) and six REMOVE
/// decisions. Every removal names the spike that decided it; a table stubbed
/// to a single disposition cannot pass the tests in `tests/capabilities.rs`.
pub const CAPABILITY_DECISIONS: [CapabilityDecision; 12] = [
    CapabilityDecision {
        capability: Capability::OnnxRuntime,
        disposition: Disposition::Fill,
        reason: "Own the isolated ort/ort-sys boundary so swapping the inference backend is a single-crate change (AGENTS.md section 8); fill it with real inference, never a stub.",
    },
    CapabilityDecision {
        capability: Capability::OnnxEmbeddings,
        disposition: Disposition::Fill,
        reason: "F124: the one inference capability to implement here. The store takes caller-supplied &[f32] vectors and fabricates none; no ort dependency is declared today, so this is a fill decision, not a claim of wired inference.",
    },
    CapabilityDecision {
        capability: Capability::CudaEp,
        disposition: Disposition::Fill,
        reason: "S1/T0020 found CUDA in the OSS ort package; fill when a model actually selects it, and refuse at runtime if it was not compiled in.",
    },
    CapabilityDecision {
        capability: Capability::TensorRtEp,
        disposition: Disposition::Fill,
        reason: "S1/T0020 found TensorRT in the OSS ort package; recorded as fillable, not as an unconditional dependency.",
    },
    CapabilityDecision {
        capability: Capability::CoreMlEp,
        disposition: Disposition::Fill,
        reason: "Fillable through ort on Apple hosts; if coreml is missing the request must refuse, never fall back to CPU (AGENTS.md section 7).",
    },
    CapabilityDecision {
        capability: Capability::DirectMlEp,
        disposition: Disposition::Fill,
        reason: "Fillable through ort on Windows hosts; if directml is missing the request must refuse, never fall back to CPU (AGENTS.md section 7).",
    },
    CapabilityDecision {
        capability: Capability::SegmentAnythingMask,
        disposition: Disposition::Removed,
        reason: "F168 REMOVED: spike S3 confirmed the upstream export omits the ViT image encoder, needing two graphs plus pre/post wrappers, and no timing was measured; the surviving image paths proxy to a ModelEndpoint.",
    },
    CapabilityDecision {
        capability: Capability::RemoveBackground,
        disposition: Disposition::Removed,
        reason: "F169 REMOVED: spike S5 found rembg-rs 0.1.4 does not compile against ort rc.13 and, when pinned, emits a 0/255 threshold rather than an alpha matte for 240 transitive packages.",
    },
    CapabilityDecision {
        capability: Capability::LocalDiffusion,
        disposition: Disposition::Removed,
        reason: "F176 REMOVED: spike S9 settled this as a scope decision, not a dependency failure; diffusion_server.py and the MLX bridge are optional out-of-process backends, and inpaint/harmonize already proxy to a ModelEndpoint.",
    },
    CapabilityDecision {
        capability: Capability::MlxImageBridge,
        disposition: Disposition::Removed,
        reason: "REWRITE_PLAN.md section 1 places the Apple MLX bridge outside the application process; the in-process path, where viable, is the CoreML execution provider.",
    },
    CapabilityDecision {
        capability: Capability::KokoroTts,
        disposition: Disposition::Removed,
        reason: "F338 belongs behind the TTS provider interface: any-tts uses candle, not ort, so adding it here would introduce a second runtime into the isolated crate.",
    },
    CapabilityDecision {
        capability: Capability::WhisperStt,
        disposition: Disposition::Removed,
        reason: "F339 belongs behind the STT provider interface, where local readiness is injected; it is not part of the shared ONNX runtime boundary.",
    },
];

/// The canonical name of the CPU execution provider.
pub const CPU_EP: &str = "cpu";
/// The canonical name of the Apple execution provider.
pub const CORE_ML_EP: &str = "coreml";
/// The canonical name of the Windows execution provider.
pub const DIRECT_ML_EP: &str = "directml";

/// The decision for one requested execution provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutionProviderDecision {
    /// The requested provider is available and may be selected.
    Use {
        /// Canonical provider name to pass to the runtime.
        name: String,
    },
    /// The request is refused; inference must not start on CPU.
    Refuse {
        /// Name that was requested, trimmed but otherwise unchanged.
        requested: String,
        /// Whether CPU happened to be available. It is recorded, not used.
        cpu_available: bool,
    },
}

impl ExecutionProviderDecision {
    /// Whether inference is allowed to start under this decision.
    #[must_use]
    pub const fn allowed(self: &Self) -> bool {
        matches!(self, Self::Use { .. })
    }
}

/// The recorded decision for a capability, if it is in the table.
#[must_use]
pub fn decision(capability: Capability) -> Option<&'static CapabilityDecision> {
    CAPABILITY_DECISIONS
        .iter()
        .find(|entry| entry.capability == capability)
}

/// Decides whether a requested execution provider may be used.
///
/// `available` is injected by the caller: this module never probes the host.
/// A requested provider that is not present is refused regardless of whether
/// CPU is present; a missing `coreml`/`directml` never silently becomes
/// `cpu`. Empty, whitespace-only and unknown names also refuse (fail closed).
#[must_use]
pub fn execution_provider_decision(
    requested: &str,
    available: &[&str],
) -> ExecutionProviderDecision {
    let requested = requested.trim();
    let matched = !requested.is_empty()
        && available
            .iter()
            .any(|provider| provider.eq_ignore_ascii_case(requested));
    if matched {
        ExecutionProviderDecision::Use {
            name: requested.to_owned(),
        }
    } else {
        ExecutionProviderDecision::Refuse {
            requested: requested.to_owned(),
            cpu_available: available
                .iter()
                .any(|provider| provider.eq_ignore_ascii_case(CPU_EP)),
        }
    }
}
