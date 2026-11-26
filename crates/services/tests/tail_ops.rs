//! Behavioural tests for the pure system-tail decisions in `tail_ops.rs`
//! (T4436–T4447).
//!
//! The sources are included by path so this target compiles before the crate
//! root wires them up, exactly as `tests/tail_policy.rs` does. Everything is
//! injected: no clock, socket, filesystem, subprocess or network is used.
//!
//! The mutation-critical assertions are:
//!
//! * the 13-script table keeps its four PORT entries and its nine REMOVE
//!   reasons, so a table stubbed to one disposition fails;
//! * the shell guard reports Python's single guarded route truthfully while
//!   enforcing the stricter Rust rule on all six, including mixed-case
//!   `Sec-Fetch-Site` values;
//! * a non-admin HW-Fit probe is refused before host validation, with the
//!   ordered trace proving it;
//! * the diagnostics ladder is 4/8/10/14 s, the log tail is capped at 1000,
//!   and an expired probe is reported as down/timeout;
//! * a metadata or unresolvable embedding endpoint yields no plan, and an
//!   endpoint key is never stored in plaintext;
//! * local speech without an injected ready model is unavailable, never a
//!   silent CPU fallback;
//! * missing CoreML/DirectML EPs refuse rather than selecting CPU.

// The modules are included by path for narrow validation; the crate root
// exports them normally once wired.
#![allow(
    unreachable_pub,
    reason = "library modules included by path in a test binary"
)]

#[path = "../src/cookbook_policy.rs"]
pub mod cookbook_policy;
#[path = "../src/settings_policy.rs"]
pub mod settings_policy;
#[path = "../src/shell_policy.rs"]
pub mod shell_policy;
#[path = "../src/net/ssrf.rs"]
pub mod ssrf;
#[path = "../src/tail_more.rs"]
pub mod tail_more;
#[path = "../src/tail_ops.rs"]
pub mod tail_ops;
#[path = "../src/tail_policy.rs"]
pub mod tail_policy;

/// The library path is `net::ssrf`; re-export the path-included module under
/// that name so `tail_ops` resolves the same imports in this test binary.
pub mod net {
    pub use crate::ssrf;
}

use {
    cookbook_policy::{CallerRole, HwfitError, PlanStep},
    settings_policy::{BudgetError, DeadlineDecision, ErrorCategory, ServiceStatus, TimingBudget},
    ssrf::{Resolver, SsrfError},
    std::net::IpAddr,
    tail_ops::{
        CROSS_SITE_GUARD_DECISIONS, CrossSiteVerdict, DEV_OPS_SCRIPT_DECISIONS, DIAGNOSTICS_ROUTES,
        DiagnosticBudget, Disposition, EmbeddingKeyAction, ExecutionProviderDecision,
        HWFIT_GATE_DECISIONS, HwfitRoute, LAUNCHER_DECISION, MAX_DIAGNOSTICS_LOG_LINES,
        ML_CAPABILITY_DECISIONS, MlCapability, MlDisposition, PYTHON_HWFIT_ADMIN_GATE,
        ProviderAction, ProviderUse, SETUP_DECISION, SHELL_GUARD_FINDING, SHELL_GUARD_RULE,
        SHIM_DECISIONS, SPEECH_ROUTE_DECISIONS, ShellTouchingEndpoint, authorize_hwfit_route,
        checked_diagnostics_budget, cross_site_verdict, dev_ops_decision, diagnostics_budget,
        diagnostics_deadline_verdict, diagnostics_log_limit, embedding_key_action,
        execution_provider_decision, plan_embedding_endpoint, plan_hwfit_admin_probe,
        stt_selection, tts_selection,
    },
};

// ─── T4436 — 13 dev/ops script dispositions ────────────────────────────────

#[test]
fn all_thirteen_dev_ops_scripts_have_a_reasoned_decision() {
    assert_eq!(DEV_OPS_SCRIPT_DECISIONS.len(), 13);
    let expected = [
        ("index_documents", Disposition::Port),
        ("migrate_faiss_to_chroma", Disposition::Remove),
        ("migrate_searxng_settings", Disposition::Remove),
        ("fix_paths", Disposition::Remove),
        ("hf_download", Disposition::Port),
        ("add_hwfit_models", Disposition::Remove),
        ("claim_ownerless", Disposition::Port),
        ("update_database", Disposition::Remove),
        ("backfill_model_release_dates", Disposition::Remove),
        ("import_from_vllm_recipes", Disposition::Remove),
        ("agent_migration_manifest", Disposition::Port),
        ("_lib/cli", Disposition::Remove),
        ("demo_email", Disposition::Remove),
    ];
    for (decision, (name, disposition)) in DEV_OPS_SCRIPT_DECISIONS.iter().zip(expected) {
        assert_eq!(decision.name, name);
        assert_eq!(decision.disposition, disposition, "{name} disposition");
        assert!(
            decision.reason.len() > 40,
            "{name} must record a reason, not just a verdict"
        );
        assert_ne!(decision.source, "");
    }
    assert_eq!(
        DEV_OPS_SCRIPT_DECISIONS
            .iter()
            .filter(|decision| decision.disposition == Disposition::Port)
            .count(),
        4
    );
    assert_eq!(
        dev_ops_decision("claim_ownerless").map(|decision| decision.disposition),
        Some(Disposition::Port)
    );
    assert_eq!(dev_ops_decision("not_a_script"), None);
}

#[test]
fn removed_scripts_name_the_superseding_path_or_spike() {
    let by_name = |name: &str| {
        DEV_OPS_SCRIPT_DECISIONS
            .iter()
            .find(|decision| decision.name == name)
            .expect("script must be in the table")
    };
    assert!(by_name("update_database").reason.contains("store::schema"));
    assert!(
        by_name("migrate_faiss_to_chroma")
            .reason
            .contains("sqlite-vec")
    );
    assert!(by_name("fix_paths").reason.contains("app.py"));
    assert!(by_name("demo_email").reason.contains("Dovecot"));
    assert!(by_name("index_documents").reason.contains("F124"));
    assert!(by_name("claim_ownerless").reason.contains("multi-user"));
}

// ─── T4437/T4438 — launcher, setup and shims ───────────────────────────────

#[test]
fn launcher_and_setup_are_recorded_with_their_replacements() {
    assert_eq!(LAUNCHER_DECISION.disposition, Disposition::Remove);
    assert_eq!(LAUNCHER_DECISION.name, "launcher");
    assert!(LAUNCHER_DECISION.reason.contains("desktop packaging"));
    assert!(LAUNCHER_DECISION.reason.contains("headless Rust server"));

    assert_eq!(SETUP_DECISION.disposition, Disposition::Remove);
    assert_eq!(SETUP_DECISION.name, "setup");
    assert!(SETUP_DECISION.reason.contains("Store::open/migrate"));
    assert!(SETUP_DECISION.reason.contains("atomic"));
}

#[test]
fn both_python_shims_are_recorded_as_no_behaviour_to_port() {
    assert_eq!(SHIM_DECISIONS.len(), 2);
    assert_eq!(SHIM_DECISIONS[0].source, "src/assistant_log.py");
    assert_eq!(SHIM_DECISIONS[0].disposition, Disposition::Remove);
    assert!(SHIM_DECISIONS[0].reason.contains("no-op"));
    assert_eq!(SHIM_DECISIONS[1].source, "src/youtube_handler.py");
    assert_eq!(SHIM_DECISIONS[1].disposition, Disposition::Remove);
    assert!(SHIM_DECISIONS[1].reason.contains("sys.modules"));
    assert!(SHIM_DECISIONS[1].reason.contains("F341"));
}

// ─── T4439 — shell cross-site guard truth ──────────────────────────────────

#[test]
fn python_guards_one_route_but_rust_guards_all_six() {
    assert_eq!(CROSS_SITE_GUARD_DECISIONS.len(), 6);
    let python_paths: Vec<&str> = CROSS_SITE_GUARD_DECISIONS
        .iter()
        .filter(|decision| decision.python_guarded)
        .map(|decision| decision.endpoint.path())
        .collect();
    assert_eq!(python_paths, ["/api/cookbook/packages"]);
    assert!(
        CROSS_SITE_GUARD_DECISIONS
            .iter()
            .all(|decision| decision.rust_guarded && decision.enforced)
    );

    let paths: Vec<&str> = ShellTouchingEndpoint::CookbookPackages
        .path()
        .split_whitespace()
        .collect();
    assert_eq!(paths, ["/api/cookbook/packages"]);
    assert_eq!(
        SHELL_GUARD_FINDING,
        "shell_routes.py:1201 calls _reject_cross_site only in GET /api/cookbook/packages"
    );
    assert!(SHELL_GUARD_RULE.contains("fail closed"));
}

#[test]
fn cross_site_header_is_case_insensitive_and_missing_is_allowed() {
    for endpoint in [
        ShellTouchingEndpoint::ShellExec,
        ShellTouchingEndpoint::ShellStream,
        ShellTouchingEndpoint::CookbookPackages,
        ShellTouchingEndpoint::PackagesInstall,
        ShellTouchingEndpoint::InstallSystemDeps,
        ShellTouchingEndpoint::RebuildEngine,
    ] {
        assert_eq!(
            cross_site_verdict(endpoint, Some("cross-site")),
            CrossSiteVerdict::Refused,
            "{} must refuse a cross-site browser request",
            endpoint.path()
        );
        assert_eq!(
            cross_site_verdict(endpoint, Some("CrOsS-SiTe")),
            CrossSiteVerdict::Refused,
            "Python's case-sensitive check would miss this"
        );
        assert_eq!(
            cross_site_verdict(endpoint, Some(" same-origin ")),
            CrossSiteVerdict::Allowed
        );
        assert_eq!(
            cross_site_verdict(endpoint, None),
            CrossSiteVerdict::Allowed
        );
    }
}

// ─── T4441 — HW-Fit admin gate ─────────────────────────────────────────────

#[test]
fn all_four_hwfit_routes_are_admin_gated_and_remote_capable() {
    assert_eq!(HWFIT_GATE_DECISIONS.len(), 4);
    let paths: Vec<&str> = HWFIT_GATE_DECISIONS
        .iter()
        .map(|decision| decision.route.path())
        .collect();
    assert_eq!(
        paths,
        [
            "/api/hwfit/system",
            "/api/hwfit/models",
            "/api/hwfit/profiles",
            "/api/hwfit/image-models"
        ]
    );
    assert!(
        HWFIT_GATE_DECISIONS
            .iter()
            .all(|decision| decision.admin_gate && decision.remote_capable)
    );
    const {
        assert!(!PYTHON_HWFIT_ADMIN_GATE, "Python really has no gate here");
    };
}

#[test]
fn non_admin_hwfit_probe_is_refused_before_the_host_is_examined() {
    let refused = plan_hwfit_admin_probe(
        CallerRole::AuthenticatedUser,
        "--no-such-host--",
        "not-a-port",
        "/models",
    )
    .expect_err("a non-admin must never reach validation");
    assert_eq!(refused.reason, HwfitError::Forbidden);
    assert_eq!(refused.steps, vec![PlanStep::AdminGateRefused]);

    assert!(authorize_hwfit_route(CallerRole::Admin, HwfitRoute::System).is_ok());
    assert!(authorize_hwfit_route(CallerRole::Anonymous, HwfitRoute::Models).is_err());

    let plan = plan_hwfit_admin_probe(CallerRole::Admin, "gpu.example", "22", "/models/Qwen")
        .expect("an admin with a valid target gets a plan");
    assert_eq!(
        plan.probe.steps,
        vec![
            PlanStep::AdminGatePassed,
            PlanStep::HostAccepted,
            PlanStep::PortAccepted,
            PlanStep::CommandBuilt
        ]
    );
}

// ─── T4442 — diagnostics budget ladder ─────────────────────────────────────

#[test]
fn six_diagnostics_routes_cover_admin_endpoints_and_test_probes() {
    assert_eq!(DIAGNOSTICS_ROUTES.len(), 6);
    let paths: Vec<&str> = DIAGNOSTICS_ROUTES
        .iter()
        .map(|route| route.path())
        .collect();
    assert_eq!(
        paths,
        [
            "/api/diagnostics/services",
            "/api/diagnostics/logs",
            "/api/db/stats",
            "/api/rag/stats",
            "/api/test/youtube",
            "/api/test-research"
        ]
    );
    assert_eq!(
        DIAGNOSTICS_ROUTES
            .iter()
            .filter(|route| route.is_network_probe())
            .count(),
        3
    );
    assert!(
        DIAGNOSTICS_ROUTES
            .iter()
            .all(|route| diagnostics_budget(*route, TimingBudget::default()).admin_gate)
    );
}

#[test]
fn health_endpoint_uses_the_full_ladder_and_other_routes_are_bounded() {
    use tail_ops::DiagnosticsRoute;

    let budget = TimingBudget::default();
    let services = diagnostics_budget(DiagnosticsRoute::Services, budget);
    assert_eq!(
        services,
        DiagnosticBudget {
            route: DiagnosticsRoute::Services,
            admin_gate: true,
            probe_timeout_ms: Some(4_000),
            fanout_ms: Some(8_000),
            subsystem_ms: Some(10_000),
            aggregate_ms: Some(14_000),
            max_log_lines: None,
        }
    );
    let youtube = diagnostics_budget(DiagnosticsRoute::YoutubeTest, budget);
    assert_eq!(youtube.probe_timeout_ms, Some(4_000));
    assert_eq!(youtube.fanout_ms, None);
    assert_eq!(youtube.subsystem_ms, Some(10_000));
    let logs = diagnostics_budget(DiagnosticsRoute::Logs, budget);
    assert_eq!(logs.probe_timeout_ms, None);
    assert_eq!(logs.max_log_lines, Some(MAX_DIAGNOSTICS_LOG_LINES));

    assert_eq!(diagnostics_log_limit(-5), 1);
    assert_eq!(diagnostics_log_limit(0), 1);
    assert_eq!(diagnostics_log_limit(200), 200);
    assert_eq!(diagnostics_log_limit(1_001), 1_000);
    assert_eq!(diagnostics_log_limit(i64::MAX), 1_000);
}

#[test]
fn invalid_ladders_are_rejected_and_expired_probes_are_down() {
    use tail_ops::DiagnosticsRoute;

    let budget = TimingBudget::default();
    let broken = TimingBudget {
        probe_timeout_ms: 9_000,
        ..budget
    };
    assert!(matches!(
        checked_diagnostics_budget(DiagnosticsRoute::Services, broken),
        Err(BudgetError::ProbeNotBelowFanout)
    ));
    assert!(checked_diagnostics_budget(DiagnosticsRoute::Logs, budget).is_ok());

    assert_eq!(
        diagnostics_deadline_verdict(DiagnosticsRoute::Services, 3_999, budget),
        Some(DeadlineDecision::Within)
    );
    assert_eq!(
        diagnostics_deadline_verdict(DiagnosticsRoute::Services, 4_000, budget),
        Some(DeadlineDecision::Abort {
            status: ServiceStatus::Down,
            category: ErrorCategory::Timeout,
        })
    );
    assert_eq!(
        diagnostics_deadline_verdict(DiagnosticsRoute::Logs, u64::MAX, budget),
        None
    );
}

// ─── T4443 — embedding SSRF and encrypted keys ─────────────────────────────

struct Answers(&'static [&'static str]);

impl Resolver for Answers {
    fn resolve(&self, _host: &str) -> Result<Vec<String>, String> {
        Ok(self.0.iter().map(|ip| (*ip).to_owned()).collect())
    }
}

#[test]
fn lan_endpoints_are_allowed_but_private_lockdown_and_metadata_fail_closed() {
    let lan = Answers(&["192.168.1.10"]);
    let plan = plan_embedding_endpoint(
        "  http://nas.local:11434/v1  ",
        false,
        Some("sk-secret"),
        &lan,
    )
    .expect("local-first mode permits a LAN embedding server");
    assert_eq!(plan.url, "http://nas.local:11434/v1");
    assert_eq!(plan.host, "nas.local");
    assert_eq!(
        plan.resolved_ips,
        vec!["192.168.1.10".parse::<IpAddr>().expect("valid IP")]
    );

    assert!(matches!(
        plan_embedding_endpoint("http://nas.local:11434", true, None, &lan),
        Err(SsrfError::Private(_))
    ));
    let metadata = Answers(&["169.254.169.254"]);
    assert!(matches!(
        plan_embedding_endpoint("http://metadata.example", false, None, &metadata),
        Err(SsrfError::LinkLocal(_))
    ));
    let mapped = Answers(&["::ffff:169.254.169.254"]);
    assert!(matches!(
        plan_embedding_endpoint("http://metadata.example", false, None, &mapped),
        Err(SsrfError::LinkLocal(_))
    ));
    let empty = Answers(&[]);
    assert!(matches!(
        plan_embedding_endpoint("http://nothing.example", false, None, &empty),
        Err(SsrfError::UnresolvableHost)
    ));
    let public = Answers(&["93.184.216.34"]);
    assert!(matches!(
        plan_embedding_endpoint("file:///etc/passwd", false, None, &public),
        Err(SsrfError::InvalidScheme(scheme)) if scheme == "file"
    ));
}

#[test]
fn embedding_keys_are_omitted_or_encrypted_never_stored_as_plaintext() {
    assert_eq!(embedding_key_action(None), EmbeddingKeyAction::Omit);
    assert_eq!(embedding_key_action(Some("")), EmbeddingKeyAction::Omit);
    assert_eq!(
        embedding_key_action(Some("sk-secret")),
        EmbeddingKeyAction::EncryptBeforePersist
    );
    assert_eq!(
        embedding_key_action(Some("enc:opaque-token")),
        EmbeddingKeyAction::PreserveEncrypted
    );

    let lan = Answers(&["127.0.0.1"]);
    let plan = plan_embedding_endpoint("http://127.0.0.1:11434", false, Some("sk-secret"), &lan)
        .expect("loopback is allowed in local-first mode");
    assert_eq!(plan.key_action, EmbeddingKeyAction::EncryptBeforePersist);
    assert!(
        !format!("{plan:?}").contains("sk-secret"),
        "no secret in Debug"
    );
}

// ─── T4446 — TTS/STT provider selection ────────────────────────────────────

#[test]
fn provider_is_required_only_for_synthesis_and_transcription() {
    assert_eq!(SPEECH_ROUTE_DECISIONS.len(), 5);
    let needing: Vec<&str> = SPEECH_ROUTE_DECISIONS
        .iter()
        .filter(|route| route.needs_server_provider())
        .map(|route| route.path())
        .collect();
    assert_eq!(needing, ["/api/tts/synthesize", "/api/stt/transcribe"]);
}

#[test]
fn local_speech_is_unavailable_until_readiness_is_injected() {
    let local_unready = tts_selection(true, Some("local"), false);
    assert_eq!(local_unready.provider, ProviderUse::Local);
    assert_eq!(local_unready.action, ProviderAction::Unavailable);
    let local_ready = tts_selection(true, Some("local"), true);
    assert_eq!(local_ready.action, ProviderAction::RunOnServer);

    let endpoint = tts_selection(true, Some("endpoint:ep-1"), false);
    assert_eq!(endpoint.provider, ProviderUse::Endpoint("ep-1".to_owned()));
    assert_eq!(endpoint.action, ProviderAction::RunOnServer);

    assert_eq!(
        tts_selection(true, Some("browser"), true),
        tail_ops::SpeechSelection {
            provider: ProviderUse::BrowserOnly,
            action: ProviderAction::Unavailable,
        }
    );
    for provider in [None, Some("unknown"), Some("endpoint:")] {
        let selection = tts_selection(true, provider, true);
        assert_eq!(selection.provider, ProviderUse::Disabled);
        assert_eq!(selection.action, ProviderAction::Unavailable);
    }
    assert_eq!(
        tts_selection(false, Some("local"), true).action,
        ProviderAction::Unavailable
    );
}

#[test]
fn stt_selection_fails_closed_the_same_way() {
    assert_eq!(
        stt_selection(true, Some("local"), false).action,
        ProviderAction::Unavailable
    );
    assert_eq!(
        stt_selection(true, Some("local"), true).action,
        ProviderAction::RunOnServer
    );
    assert_eq!(
        stt_selection(true, Some("endpoint:stt-1"), false).provider,
        ProviderUse::Endpoint("stt-1".to_owned())
    );
    assert_eq!(
        stt_selection(true, Some("browser"), true).provider,
        ProviderUse::BrowserOnly
    );
    assert_eq!(
        stt_selection(true, Some("bogus"), true).action,
        ProviderAction::Unavailable
    );
    assert_eq!(
        stt_selection(false, Some("endpoint:stt-1"), true).provider,
        ProviderUse::Disabled
    );
}

// ─── T4447 — ML capabilities and EP refusal ────────────────────────────────

#[test]
fn ml_capabilities_record_fill_and_removed_spikes_with_reasons() {
    assert_eq!(ML_CAPABILITY_DECISIONS.len(), 10);
    let filled: Vec<MlCapability> = ML_CAPABILITY_DECISIONS
        .iter()
        .filter(|decision| decision.disposition == MlDisposition::Fill)
        .map(|decision| decision.capability)
        .collect();
    assert_eq!(
        filled,
        [
            MlCapability::OnnxRuntime,
            MlCapability::CudaEp,
            MlCapability::TensorRtEp,
            MlCapability::CoreMlEp,
            MlCapability::DirectMlEp
        ]
    );
    let removed: Vec<MlCapability> = ML_CAPABILITY_DECISIONS
        .iter()
        .filter(|decision| decision.disposition == MlDisposition::Remove)
        .map(|decision| decision.capability)
        .collect();
    assert_eq!(
        removed,
        [
            MlCapability::LocalDiffusion,
            MlCapability::RemoveBackground,
            MlCapability::MlxImageBridge,
            MlCapability::KokoroTts,
            MlCapability::WhisperStt
        ]
    );
    assert!(
        ML_CAPABILITY_DECISIONS
            .iter()
            .all(|decision| !decision.reason.is_empty())
    );

    let by_capability = |capability| {
        ML_CAPABILITY_DECISIONS
            .iter()
            .find(|decision| decision.capability == capability)
            .expect("capability must be recorded")
    };
    assert!(
        by_capability(MlCapability::LocalDiffusion)
            .reason
            .contains("S9")
    );
    assert!(
        by_capability(MlCapability::RemoveBackground)
            .reason
            .contains("S5")
    );
    assert!(by_capability(MlCapability::CoreMlEp).reason.contains("CPU"));
    assert!(
        by_capability(MlCapability::DirectMlEp)
            .reason
            .contains("CPU")
    );
}

#[test]
fn missing_coreml_and_directml_refuse_instead_of_falling_back_to_cpu() {
    for requested in ["coreml", "directml"] {
        assert_eq!(
            execution_provider_decision(requested, &["cpu"]),
            ExecutionProviderDecision::Refuse {
                name: requested.to_owned()
            },
            "a missing {requested} EP must never become a CPU run"
        );
        assert_eq!(
            execution_provider_decision(requested, &["cuda", "cpu"]),
            ExecutionProviderDecision::Refuse {
                name: requested.to_owned()
            }
        );
        assert_eq!(
            execution_provider_decision(requested, &[requested, "cpu"]),
            ExecutionProviderDecision::Use {
                name: requested.to_owned()
            }
        );
    }
    assert_eq!(
        execution_provider_decision("CUDA", &["cuda"]),
        ExecutionProviderDecision::Use {
            name: "CUDA".to_owned()
        }
    );
    assert_eq!(
        execution_provider_decision("", &["cpu"]),
        ExecutionProviderDecision::Refuse {
            name: String::new()
        }
    );
}
