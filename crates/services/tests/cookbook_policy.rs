//! Behavioural tests for `odysseus_services::cookbook_policy`.
//!
//! Every test is pure: no clock, socket, filesystem, subprocess or network.
//! The mutation-critical cases are shaped so that a removed or reordered guard
//! fails them:
//!
//! * an invalid SSH host must be refused with no `CommandBuilt` step;
//! * a non-admin must be refused at the HW-Fit gate before any target step;
//! * ports outside `1..=65535` are refused;
//! * every bandwidth / core / quant constant is pinned by an exhaustive table
//!   assertion, so changing one number fails a test.

use std::collections::BTreeMap;

use odysseus_services::cookbook_policy::{
    APPLE_BANDWIDTH_BY_CORES, APPLE_BANDWIDTH_FIXED, AdminAuthorized, AmdCard, AuthError, Backend,
    CONTEXT_TARGET, CallerRole, ClientState, CookbookState, EnvState, FALLBACK_K, FitCandidate,
    GPU_BANDWIDTH, GpuDetection, GpuFamily, HwfitError, KnownHostsTargets, PlanStep,
    QUANT_BYTES_PER_PARAM, QUANT_HIERARCHY, QUANT_QUALITY_PENALTY, QUANT_SPEED_MULT, RunMode,
    SPEED_TARGET, StateMerge, StorageAction, SystemSpec, TargetError, TaskRecord, USE_CASE_WEIGHTS,
    UseCase, classify_amd_gfx, client_view, context_score, estimate_speed, fit_score, group_gpus,
    infer_use_case, lookup_apple_bandwidth, lookup_bandwidth, mask_secret, merge_state_for_storage,
    parse_amd_cards, parse_nvidia_smi, plan_hwfit_probe, plan_model_probe, quality_score,
    quant_bytes_per_param, quant_quality_penalty, quant_speed_multiplier, rank_candidates,
    require_admin, shell_quote, speed_score, ssh_host_key_changed, ssh_keygen_args,
    ssh_keyscan_args, validate_remote_host, validate_ssh_port,
};

fn close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

fn strings(values: &[String]) -> Vec<&str> {
    values.iter().map(String::as_str).collect()
}

fn task(id: &str, kind: &str, status: &str, output: &str, ts: u64) -> TaskRecord {
    TaskRecord {
        session_id: id.to_owned(),
        task_type: kind.to_owned(),
        status: status.to_owned(),
        output: output.to_owned(),
        ts,
    }
}

// ─── T1900 / T1916 — host and port validation before command construction ───

#[test]
fn invalid_host_is_rejected_before_any_command_is_built() {
    const INJECTIVE_HOSTS: &[&str] = &[
        "host; rm -rf /",
        "host\nrm -rf /",
        "host`id`",
        "$(id)",
        "user name@host",
        "-oProxyCommand=id",
        "host&&id",
        "host|id",
        "host>file",
        "host\ttab",
        "user@@host",
        "@host",
        "host@",
        "host\r",
        "host\n",
        ".host",
        "user@-host",
    ];
    for host in INJECTIVE_HOSTS {
        let refusal = plan_model_probe(host, "", "/models").expect_err(host);
        assert_eq!(
            refusal.reason,
            HwfitError::InvalidTarget(TargetError::InvalidRemoteHost),
            "host {host:?} must be refused"
        );
        assert_eq!(refusal.steps.first(), Some(&PlanStep::HostRejected));
        assert!(
            !refusal.steps.contains(&PlanStep::CommandBuilt),
            "no command may exist for {host:?}; got {:?}",
            refusal.steps
        );
    }
}

#[test]
fn valid_host_forms_are_accepted_and_keep_the_host_part() {
    for host in ["server", "user@server", "gpu-01.example.com", "a_b.c-9"] {
        let validated = validate_remote_host(host).expect(host).expect(host);
        assert_eq!(validated.as_str(), host);
        assert_eq!(validated.host_name(), host.rsplit('@').next().expect(host));
    }
    assert!(validate_remote_host("").expect("empty is valid").is_none());
    let user_host = validate_remote_host("alice@gpu.example.org")
        .expect("valid")
        .expect("valid");
    assert_eq!(user_host.host_name(), "gpu.example.org");

    let plan = plan_model_probe("alice@gpu.example.org", "", "/models/share").expect("valid plan");
    assert_eq!(plan.host.expect("host").host_name(), "gpu.example.org");
    assert!(!plan.local);
    assert_eq!(
        plan.command,
        "test -d /models/share && printf found || printf missing"
    );
    assert_eq!(plan.steps.last(), Some(&PlanStep::CommandBuilt));
}

#[test]
fn port_bounds_are_enforced_before_command_construction() {
    for port in ["0", "65536", "70000", "99999"] {
        let refusal = plan_model_probe("host", port, "/models").expect_err(port);
        assert_eq!(
            refusal.reason,
            HwfitError::InvalidTarget(TargetError::InvalidSshPort)
        );
        assert!(!refusal.steps.contains(&PlanStep::CommandBuilt));
    }
    for bad in ["-1", "+22", "22 ", "2 2", "22\n", "abcdef", "123456"] {
        assert!(
            validate_ssh_port(bad).is_err(),
            "port {bad:?} must be rejected"
        );
    }
    let one = validate_ssh_port("1").expect("valid").expect("valid");
    let max = validate_ssh_port("65535").expect("valid").expect("valid");
    assert_eq!((one.number(), max.number()), (1, 65535));
    assert_eq!(
        validate_ssh_port("00022")
            .expect("valid")
            .expect("valid")
            .text(),
        "22"
    );
    assert!(validate_ssh_port("").expect("empty is valid").is_none());

    let plan = plan_model_probe("host", "2222", "/models").expect("valid plan");
    assert_eq!(plan.port.expect("port").number(), 2222);
}

#[test]
fn a_port_without_a_host_is_refused() {
    let refusal = plan_model_probe("", "2222", "/models").expect_err("port needs host");
    assert_eq!(
        refusal.reason,
        HwfitError::InvalidTarget(TargetError::PortRequiresHost)
    );
    assert_eq!(refusal.steps.last(), Some(&PlanStep::PortRequiresHost));
    assert!(!refusal.steps.contains(&PlanStep::CommandBuilt));
}

#[test]
fn a_local_probe_interpolates_no_host_and_still_quotes_the_path() {
    let plan = plan_model_probe("", "", "/tmp/a path;rm").expect("local plan");
    assert!(plan.local);
    assert!(plan.host.is_none());
    assert!(plan.port.is_none());
    assert!(plan.steps.contains(&PlanStep::LocalTarget));
    assert_eq!(
        plan.command,
        "test -d '/tmp/a path;rm' && printf found || printf missing"
    );
}

#[test]
fn shell_quoting_neutralizes_every_metacharacter_class() {
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("/plain/path:1"), "/plain/path:1");
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("a'b"), "'a'\"'\"'b'");
    assert_eq!(shell_quote("a$(id)"), "'a$(id)'");
    assert_eq!(shell_quote("a`id`"), "'a`id`'");
    assert_eq!(shell_quote("a\nb"), "'a\nb'");
    assert_eq!(shell_quote("a;b"), "'a;b'");
}

#[test]
fn ssh_key_helpers_only_accept_validated_targets() {
    let host = validate_remote_host("alice@gpu.example.org")
        .expect("valid")
        .expect("valid");
    let port = validate_ssh_port("2222").expect("valid").expect("valid");
    let targets = KnownHostsTargets::for_target(&host, Some(port));
    assert_eq!(
        strings(&targets.targets),
        ["[gpu.example.org]:2222", "gpu.example.org"]
    );
    assert_eq!(targets.host_name, "gpu.example.org");

    let default_port = validate_ssh_port("22").expect("valid").expect("valid");
    let targets = KnownHostsTargets::for_target(&host, Some(default_port));
    assert_eq!(strings(&targets.targets), ["gpu.example.org"]);
    let scan = ssh_keyscan_args(&targets, Some(default_port));
    assert_eq!(
        strings(&scan),
        ["-H", "-t", "ed25519,ecdsa,rsa", "gpu.example.org"]
    );
    let port_scan = ssh_keyscan_args(
        &KnownHostsTargets::for_target(&host, Some(port)),
        Some(port),
    );
    assert_eq!(
        strings(&port_scan),
        [
            "-H",
            "-t",
            "ed25519,ecdsa,rsa",
            "-p",
            "2222",
            "gpu.example.org"
        ]
    );

    let argv = ssh_keygen_args("/app/.ssh/id_ed25519");
    assert_eq!(
        strings(&argv),
        [
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "odysseus-cookbook",
            "-f",
            "/app/.ssh/id_ed25519"
        ]
    );
    assert!(argv.iter().all(|arg| !arg.contains("password")));
}

#[test]
fn host_key_change_detection_matches_openssh_stderr() {
    assert!(ssh_host_key_changed(
        "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!"
    ));
    assert!(ssh_host_key_changed(
        "Host key verification failed.\nOffending ED25519 key in /app/.ssh/known_hosts:3"
    ));
    assert!(!ssh_host_key_changed("Host key verification failed."));
    assert!(!ssh_host_key_changed("Offending key in known_hosts:3"));
    assert!(!ssh_host_key_changed(""));
}

// ─── T1910 — the HW-Fit admin gate is mandatory ─────────────────────────────

#[test]
fn non_admin_is_refused_before_any_host_or_command_step() {
    for role in [CallerRole::AuthenticatedUser, CallerRole::Anonymous] {
        let refusal = plan_hwfit_probe(role, "host; id", "", "/models").expect_err("gated");
        assert_eq!(refusal.reason, HwfitError::Forbidden);
        assert_eq!(refusal.steps, vec![PlanStep::AdminGateRefused]);
        assert!(!refusal.steps.contains(&PlanStep::HostRejected));
        assert!(!refusal.steps.contains(&PlanStep::CommandBuilt));
        assert_eq!(require_admin(role), Err(AuthError::Forbidden));
    }
}

#[test]
fn admin_gate_comes_first_even_when_the_target_is_invalid() {
    let refusal =
        plan_hwfit_probe(CallerRole::Admin, "host; id", "", "/models").expect_err("invalid host");
    assert_eq!(
        refusal.reason,
        HwfitError::InvalidTarget(TargetError::InvalidRemoteHost)
    );
    assert_eq!(
        refusal.steps,
        vec![PlanStep::AdminGatePassed, PlanStep::HostRejected]
    );
    assert!(!refusal.steps.contains(&PlanStep::CommandBuilt));
}

#[test]
fn an_admin_plan_carries_unforgeable_authorization() {
    let authorization: AdminAuthorized = require_admin(CallerRole::Admin).expect("admin");
    assert_eq!(
        authorization,
        require_admin(CallerRole::Admin).expect("admin")
    );
    let plan =
        plan_hwfit_probe(CallerRole::Admin, "gpu.example.org", "", "/models").expect("admin plan");
    assert_eq!(plan.authorization, authorization);
    assert_eq!(plan.probe.steps.first(), Some(&PlanStep::AdminGatePassed));
    assert_eq!(plan.probe.steps.last(), Some(&PlanStep::CommandBuilt));
}

// ─── T1904 — pure GPU inventory parsing ─────────────────────────────────────

#[test]
fn nvidia_csv_creates_homogeneous_pools_largest_first() {
    let output =
        "8192, NVIDIA GeForce RTX 4090\n24576, NVIDIA RTX A6000\n8192, NVIDIA GeForce RTX 4090";
    let detection = parse_nvidia_smi(output, 0.0);
    assert!(matches!(detection, GpuDetection::Discrete(_)));
    let GpuDetection::Discrete(inventory) = detection else {
        return;
    };
    assert_eq!(inventory.gpu_name, "NVIDIA GeForce RTX 4090");
    assert_eq!(inventory.gpu_vram_gb, 40.0);
    assert_eq!(inventory.gpu_count, 3);
    assert!(!inventory.homogeneous);
    assert_eq!(inventory.backend, Backend::Cuda);
    assert_eq!(inventory.gpus[0].vram_gb, 8.0);
    assert_eq!(inventory.gpus[1].name, "NVIDIA RTX A6000");
    assert_eq!(inventory.groups.len(), 2);
    assert_eq!(inventory.groups[0].name, "NVIDIA RTX A6000");
    assert_eq!(inventory.groups[0].vram_total, 24.0);
    assert_eq!(inventory.groups[1].indices, [0, 2]);
    assert_eq!(inventory.groups[1].count, 2);

    let single = group_gpus(&[]);
    assert_eq!(single.len(), 0);
}

#[test]
fn nvidia_driver_errors_are_not_reported_as_no_gpu() {
    let detection = parse_nvidia_smi("NVML Shared Library Not Found\n", 0.0);
    assert_eq!(
        detection,
        GpuDetection::DriverError("NVML Shared Library Not Found".to_owned())
    );
    let detection = parse_nvidia_smi(
        "Couldn't communicate with the NVIDIA driver; update the driver",
        0.0,
    );
    assert!(matches!(detection, GpuDetection::DriverError(_)));
    assert_eq!(parse_nvidia_smi("", 0.0), GpuDetection::NoGpu);
}

#[test]
fn nvidia_unified_memory_rows_use_the_supplied_ram_total() {
    let detection = parse_nvidia_smi("[N/A], NVIDIA GB10\n", 128.0);
    assert!(matches!(detection, GpuDetection::Unified(_)));
    let GpuDetection::Unified(inventory) = detection else {
        return;
    };
    assert_eq!(inventory.gpu_name, "NVIDIA GB10");
    assert_eq!(inventory.gpu_vram_gb, 128.0);
    assert_eq!(inventory.gpu_count, 1);
    assert!(inventory.homogeneous);
    assert!(inventory.unified_memory);
    assert_eq!(inventory.backend, Backend::Cuda);
}

#[test]
fn amd_gfx_classification_matches_python() {
    let cases = [
        ("gfx1200", GpuFamily::Rdna),
        ("gfx1100", GpuFamily::Rdna),
        ("gfx90a", GpuFamily::Cdna),
        ("gfx942", GpuFamily::Cdna),
        ("gfx908", GpuFamily::Cdna),
        ("gfx900", GpuFamily::Gcn),
        ("GFX1200", GpuFamily::Rdna),
        ("gfx12000", GpuFamily::Rdna),
        ("gfx", GpuFamily::Unknown),
        ("gfx1200x", GpuFamily::Unknown),
    ];
    for (input, family) in cases {
        let (gfx, actual) = classify_amd_gfx(input);
        assert_eq!(actual, family, "input {input:?}");
        if family == GpuFamily::Unknown {
            assert_eq!(gfx, "");
        } else {
            assert_eq!(gfx, input.to_ascii_lowercase());
        }
    }
}

#[test]
fn amd_vram_prefers_visible_memory_and_falls_back_to_gtt() {
    let cards = [
        AmdCard {
            vram_bytes: Some(8 * 1024 * 1024 * 1024),
            vis_vram_bytes: Some(2 * 1024 * 1024 * 1024),
            gtt_bytes: Some(16 * 1024 * 1024 * 1024),
        },
        AmdCard {
            vram_bytes: Some(1024 * 1024 * 1024),
            vis_vram_bytes: Some(16 * 1024 * 1024 * 1024),
            gtt_bytes: Some(4 * 1024 * 1024 * 1024),
        },
    ];
    let inventory = parse_amd_cards(&cards, "Name: gfx1200", true, true).expect("amd cards");
    assert_eq!(inventory.gpu_count, 2);
    assert_eq!(inventory.gpu_vram_gb, 24.0);
    assert_eq!(inventory.gpus[0].vram_gb, 8.0);
    assert_eq!(inventory.gpus[1].vram_gb, 16.0);
    assert!(inventory.unified_memory);
    assert_eq!(inventory.backend, Backend::Rocm);
    assert_eq!(inventory.gpu_arch, "gfx1200");
    assert_eq!(inventory.gpu_family, GpuFamily::Rdna);

    let gtt_only = [AmdCard {
        vram_bytes: Some(0),
        vis_vram_bytes: Some(0),
        gtt_bytes: Some(4 * 1024 * 1024 * 1024),
    }];
    let inventory = parse_amd_cards(&gtt_only, "", true, false).expect("gtt card");
    assert_eq!(inventory.gpus[0].vram_gb, 4.0);
    assert_eq!(inventory.gpu_family, GpuFamily::Unknown);
    assert!(parse_amd_cards(&[AmdCard::default()], "", true, false).is_none());
}

#[test]
fn amd_backend_falls_back_to_vulkan_without_rocm_tools() {
    let cards = [AmdCard {
        vram_bytes: Some(8 * 1024 * 1024 * 1024),
        ..AmdCard::default()
    }];
    let inventory = parse_amd_cards(&cards, "gfx90a", false, true).expect("cards");
    assert_eq!(inventory.backend, Backend::Vulkan);
    assert_eq!(inventory.gpu_family, GpuFamily::Cdna);
}

// ─── T1905 — Cookbook state transition decisions ────────────────────────────

fn disk_state() -> CookbookState {
    CookbookState {
        env: Some(EnvState {
            servers: vec!["host-a".to_owned(), "host-b".to_owned()],
            hf_token: Some("encrypted".to_owned()),
            host_platform: None,
        }),
        tasks: vec![task("recent", "serve", "running", "", 1_699_970_000_000)],
        removed_tasks: BTreeMap::new(),
    }
}

#[test]
fn state_merge_preserves_servers_and_token_against_an_anti_wipe_post() {
    let now = 1_700_000_000_000;
    let incoming = CookbookState {
        env: Some(EnvState::default()),
        ..CookbookState::default()
    };
    let merged: StateMerge = merge_state_for_storage(incoming, &disk_state(), now, 60_000);
    let env = merged.state.env.expect("env preserved");
    assert_eq!(strings(&env.servers), ["host-a", "host-b"]);
    assert_eq!(env.hf_token.as_deref(), Some("encrypted"));
    assert_eq!(merged.action, StorageAction::Write);

    let no_env = merge_state_for_storage(CookbookState::default(), &disk_state(), now, 60_000);
    assert_eq!(no_env.state.env, disk_state().env);
}

#[test]
fn state_merge_rejects_stale_done_downloads() {
    let now = 1_700_000_000_000;
    let incoming = CookbookState {
        tasks: vec![
            task(
                "shard",
                "download",
                "done",
                "model-3-of-10.safetensors",
                now,
            ),
            task(
                "ok",
                "download",
                "done",
                "save model-3-of-10.safetensors\nDOWNLOAD_OK",
                now,
            ),
            task(
                "snap",
                "download",
                "done",
                "save model-3-of-10.safetensors\n/snapshots/main",
                now,
            ),
            task(
                "files",
                "download",
                "done",
                "Downloading 'a'\nDownloading 'b'\nDownload complete",
                now,
            ),
            task("complete", "download", "done", "Download complete", now),
            task("other", "serve", "done", "model-1-of-9.safetensors", now),
        ],
        ..CookbookState::default()
    };
    let merged = merge_state_for_storage(incoming, &CookbookState::default(), now, 60_000);
    let statuses: Vec<&str> = merged
        .state
        .tasks
        .iter()
        .map(|task| task.status.as_str())
        .collect();
    assert_eq!(
        statuses,
        ["running", "done", "done", "running", "done", "done"]
    );
}

#[test]
fn state_merge_rescues_only_recent_unremoved_tasks() {
    let now = 1_700_000_000_000;
    let mut disk = disk_state();
    disk.tasks = vec![
        task("fresh", "serve", "running", "", now - 30_000),
        task("stale", "serve", "running", "", now - 120_000),
        task("removed", "serve", "running", "", now - 1_000),
    ];
    disk.removed_tasks.insert("removed".to_owned(), now);
    let incoming = CookbookState::default();
    let merged = merge_state_for_storage(incoming, &disk, now, 60_000);
    assert_eq!(merged.preserved, 1);
    let ids: Vec<&str> = merged
        .state
        .tasks
        .iter()
        .map(|task| task.session_id.as_str())
        .collect();
    assert_eq!(ids, ["fresh"]);
    assert!(merged.state.removed_tasks.contains_key("removed"));
}

#[test]
fn state_merge_marks_unchanged_documents_and_drops_removed_tasks() {
    let now = 1_700_000_000_000;
    let disk = disk_state();
    let unchanged = merge_state_for_storage(disk.clone(), &disk, now, 60_000);
    assert_eq!(unchanged.action, StorageAction::SkipUnchanged);
    assert_eq!(unchanged.preserved, 0);

    let mut incoming = disk.clone();
    incoming.removed_tasks.insert("recent".to_owned(), now);
    let merged = merge_state_for_storage(incoming, &disk, now, 60_000);
    assert_eq!(merged.state.tasks.len(), 0);
    assert_eq!(merged.action, StorageAction::Write);
}

#[test]
fn client_view_has_no_field_for_a_raw_token() {
    let state = disk_state();
    let view: ClientState = client_view(&state, Some("abcd-efgh-ijkl-mnop"), false);
    assert!(view.hf_token_configured);
    assert_eq!(view.hf_token_masked, "abcd...mnop");
    assert_eq!(view.host_platform, "");
    assert!(!format!("{view:?}").contains("efgh-ijkl"));

    assert_eq!(mask_secret(""), "");
    assert_eq!(mask_secret("short"), "stored");
    assert_eq!(mask_secret("12345678"), "stored");
    assert_eq!(mask_secret("123456789"), "1234...6789");

    let view = client_view(&state, None, true);
    assert!(!view.hf_token_configured);
    assert_eq!(view.hf_token_masked, "");
    assert_eq!(view.host_platform, "windows");
}

// ─── T1911 — exact tables, harmonic offload blend and ranking ───────────────

#[test]
fn gpu_bandwidth_table_is_exactly_the_python_table() {
    assert_eq!(
        GPU_BANDWIDTH,
        [
            ("4070 ti super", 672),
            ("4080 super", 736),
            ("4070 super", 504),
            ("2080 super", 496),
            ("2070 super", 448),
            ("2060 super", 448),
            ("1660 super", 336),
            ("1650 super", 192),
            ("h100 sxm", 3350),
            ("a100 sxm", 2039),
            ("v100 sxm", 900),
            ("7900 xtx", 960),
            ("7900 gre", 576),
            ("5070 ti", 896),
            ("5060 ti", 448),
            ("4070 ti", 504),
            ("4060 ti", 288),
            ("3090 ti", 1008),
            ("3080 ti", 912),
            ("3070 ti", 608),
            ("3060 ti", 448),
            ("3050 ti", 192),
            ("2080 ti", 616),
            ("1660 ti", 288),
            ("7900 xt", 800),
            ("7800 xt", 624),
            ("7700 xt", 432),
            ("6950 xt", 576),
            ("6900 xt", 512),
            ("6800 xt", 512),
            ("6700 xt", 384),
            ("6600 xt", 256),
            ("9070 xt", 624),
            ("9060 xt", 322),
            ("mi300x", 5300),
            ("mi250x", 3277),
            ("a6000", 768),
            ("a5000", 768),
            ("a4000", 448),
            ("mi300", 5300),
            ("mi250", 3277),
            ("mi210", 1638),
            ("mi100", 1229),
            ("5090", 1792),
            ("5080", 960),
            ("5070", 672),
            ("5060", 256),
            ("4090", 1008),
            ("4080", 717),
            ("4070", 504),
            ("4060", 272),
            ("3090", 936),
            ("3080", 760),
            ("3070", 448),
            ("3060", 360),
            ("3050", 224),
            ("2080", 448),
            ("2070", 448),
            ("2060", 336),
            ("1660", 192),
            ("1650", 128),
            ("h100", 2039),
            ("h200", 4800),
            ("a100", 1555),
            ("l40s", 864),
            ("a10g", 600),
            ("v100", 897),
            ("7600", 288),
            ("6800", 512),
            ("6600", 224),
            ("9070", 488),
            ("9060", 322),
            ("gb10", 273),
            ("l40", 864),
            ("a10", 600),
            ("l4", 300),
            ("t4", 320),
        ]
    );
}

#[test]
fn apple_tables_and_fallbacks_are_exact() {
    assert_eq!(
        APPLE_BANDWIDTH_FIXED,
        [
            ("m1 ultra", 800),
            ("m2 ultra", 800),
            ("m3 ultra", 800),
            ("m1 max", 400),
            ("m1 pro", 200),
            ("m2 max", 400),
            ("m2 pro", 200),
            ("m3 pro", 150),
            ("m4 pro", 273),
            ("m5 pro", 307),
            ("m1", 68),
            ("m2", 100),
            ("m3", 100),
            ("m4", 120),
            ("m5", 153),
        ]
    );
    assert_eq!(
        APPLE_BANDWIDTH_BY_CORES,
        [
            ("m3 max", &[(30, 300), (40, 400)][..]),
            ("m4 max", &[(32, 410), (40, 546)][..]),
            ("m5 max", &[(32, 460), (40, 614)][..]),
        ]
    );
    assert_eq!(
        FALLBACK_K,
        [
            ("cuda", 220),
            ("rocm", 180),
            ("metal", 150),
            ("cpu_x86", 70),
            ("cpu_arm", 90)
        ]
    );

    assert_eq!(lookup_apple_bandwidth("Apple M4 Max", Some(32)), Some(410));
    assert_eq!(lookup_apple_bandwidth("Apple M4 Max", Some(40)), Some(546));
    assert_eq!(lookup_apple_bandwidth("Apple M4 Max", None), Some(410));
    assert_eq!(lookup_bandwidth("Apple M3 Max", None), Some(300));
    assert_eq!(lookup_bandwidth("NVIDIA H100 SXM", None), Some(3350));
    assert_eq!(
        lookup_bandwidth("NVIDIA GeForce RTX 4090", None),
        Some(1008)
    );
    // Guard against non-Apple names containing mN strings.
    assert_eq!(
        lookup_apple_bandwidth("NVIDIA Quadro M4000", Some(30)),
        None
    );
    assert_eq!(lookup_bandwidth("unknown gpu", None), None);
}

#[test]
fn quant_bytes_per_param_table_is_exact() {
    assert_eq!(
        QUANT_BYTES_PER_PARAM,
        [
            ("F16", 2.0),
            ("BF16", 2.0),
            ("FP8", 1.0),
            ("FP4", 0.5),
            ("NVFP4", 0.5),
            ("MXFP4", 0.5),
            ("NF4", 0.5),
            ("INT4", 0.5),
            ("INT8", 1.0),
            ("W4A16", 0.5),
            ("W8A8", 1.0),
            ("W8A16", 1.0),
            ("Q8_0", 1.0),
            ("Q6_K", 0.75),
            ("Q5_K_M", 0.625),
            ("Q4_K_M", 0.5),
            ("Q4_0", 0.5),
            ("Q3_K_M", 0.375),
            ("Q2_K", 0.25),
            ("AWQ-4bit", 0.5),
            ("AWQ-8bit", 1.0),
            ("GPTQ-Int4", 0.5),
            ("GPTQ-Int8", 1.0),
            ("QAT-INT4", 0.5),
            ("QAT-INT8", 1.0),
            ("mlx-3bit", 0.375),
            ("mlx-4bit", 0.5),
            ("mlx-5bit", 0.625),
            ("mlx-6bit", 0.75),
            ("mlx-8bit", 1.0),
            ("FP4-MoE-Mixed", 0.55),
            ("FP8-Mixed", 1.0),
        ]
    );
}

#[test]
fn quant_speed_multiplier_table_is_exact() {
    assert_eq!(
        QUANT_SPEED_MULT,
        [
            ("F16", 0.6),
            ("BF16", 0.6),
            ("FP8", 0.85),
            ("FP4", 1.15),
            ("NVFP4", 1.15),
            ("MXFP4", 1.15),
            ("NF4", 1.1),
            ("INT4", 1.15),
            ("INT8", 0.85),
            ("W4A16", 1.15),
            ("W8A8", 0.85),
            ("W8A16", 0.85),
            ("Q8_0", 0.8),
            ("Q6_K", 0.95),
            ("Q5_K_M", 1.0),
            ("Q4_K_M", 1.15),
            ("Q4_0", 1.15),
            ("Q3_K_M", 1.25),
            ("Q2_K", 1.35),
            ("AWQ-4bit", 1.2),
            ("AWQ-8bit", 0.85),
            ("GPTQ-Int4", 1.2),
            ("GPTQ-Int8", 0.85),
            ("QAT-INT4", 1.15),
            ("QAT-INT8", 0.85),
            ("mlx-3bit", 1.25),
            ("mlx-4bit", 1.15),
            ("mlx-5bit", 1.05),
            ("mlx-6bit", 1.0),
            ("mlx-8bit", 0.85),
            ("FP4-MoE-Mixed", 1.1),
            ("FP8-Mixed", 0.85),
        ]
    );
}

#[test]
fn quant_quality_penalty_table_is_exact() {
    assert_eq!(
        QUANT_QUALITY_PENALTY,
        [
            ("F16", 0.0),
            ("BF16", 0.0),
            ("FP8", 0.0),
            ("FP4", -3.0),
            ("NVFP4", -3.0),
            ("MXFP4", -3.0),
            ("NF4", -4.0),
            ("INT4", -4.0),
            ("INT8", 0.0),
            ("W4A16", -4.0),
            ("W8A8", 0.0),
            ("W8A16", 0.0),
            ("Q8_0", 0.0),
            ("Q6_K", -1.0),
            ("Q5_K_M", -2.0),
            ("Q4_K_M", -5.0),
            ("Q4_0", -5.0),
            ("Q3_K_M", -8.0),
            ("Q2_K", -12.0),
            ("AWQ", -1.0),
            ("AWQ-4bit", -4.0),
            ("AWQ-8bit", -1.0),
            ("GPTQ", -1.0),
            ("GPTQ-Int4", -4.0),
            ("GPTQ-Int8", -1.0),
            ("QAT-INT4", -1.0),
            ("QAT-INT8", 0.0),
            ("mlx-3bit", -8.0),
            ("mlx-4bit", -4.0),
            ("mlx-5bit", -2.5),
            ("mlx-6bit", -1.5),
            ("mlx-8bit", -0.5),
            ("FP4-MoE-Mixed", -0.5),
            ("FP8-Mixed", 0.0),
        ]
    );
    assert_eq!(
        QUANT_HIERARCHY,
        ["Q8_0", "Q6_K", "Q5_K_M", "Q4_K_M", "Q3_K_M", "Q2_K"]
    );
    assert_eq!(quant_bytes_per_param("Q4_K_M"), 0.5);
    assert_eq!(quant_speed_multiplier("Q4_K_M"), 1.15);
    assert_eq!(quant_quality_penalty("Q4_K_M"), -5.0);
    assert_eq!(quant_bytes_per_param("unknown"), 0.5);
    assert_eq!(quant_speed_multiplier("unknown"), 1.0);
    assert_eq!(quant_quality_penalty("unknown"), 0.0);
}

#[test]
fn use_case_weight_and_target_tables_are_exact() {
    assert_eq!(
        USE_CASE_WEIGHTS,
        [
            ("general", (0.45, 0.3, 0.15, 0.1)),
            ("coding", (0.5, 0.2, 0.15, 0.15)),
            ("reasoning", (0.55, 0.15, 0.15, 0.15)),
            ("chat", (0.4, 0.35, 0.15, 0.1)),
            ("multimodal", (0.5, 0.2, 0.15, 0.15)),
            ("embedding", (0.3, 0.4, 0.2, 0.1)),
            ("tts", (0.4, 0.35, 0.15, 0.1)),
            ("stt", (0.4, 0.35, 0.15, 0.1)),
        ]
    );
    assert_eq!(
        SPEED_TARGET,
        [
            ("general", 40),
            ("coding", 40),
            ("multimodal", 40),
            ("chat", 40),
            ("reasoning", 25),
            ("embedding", 200),
            ("tts", 40),
            ("stt", 40),
        ]
    );
    assert_eq!(
        CONTEXT_TARGET,
        [
            ("general", 4096),
            ("chat", 4096),
            ("coding", 8192),
            ("reasoning", 8192),
            ("multimodal", 4096),
            ("embedding", 512),
            ("tts", 2048),
            ("stt", 2048),
        ]
    );
}

fn rx9060xt() -> SystemSpec {
    SystemSpec {
        backend: "cuda".to_owned(),
        gpu_name: "NVIDIA GeForce RTX 9060 XT".to_owned(),
        ..SystemSpec::default()
    }
}

#[test]
fn speed_matches_the_python_reference_values() {
    let system = rx9060xt();
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::Gpu, true, 0.0),
        118.066_666_666_666_7,
    );
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.0),
        34.449_160_035_366_94,
    );
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.1),
        79.481_844_145_246_85,
    );
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.25),
        53.336_071_184_120_47,
    );
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 1.0),
        20.166_666_666_666_67,
    );
    close(
        estimate_speed(&system, 0.0, "Q4_K_M", RunMode::Gpu, true, 0.0),
        0.0,
    );
}

#[test]
fn offload_blend_is_harmonic_not_a_flat_halving() {
    let system = rx9060xt();
    let full = estimate_speed(&system, 2.4, "Q4_K_M", RunMode::Gpu, true, 0.0);
    let light = estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.1);
    let heavy = estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.9);
    assert!(light < full);
    assert!(heavy < light);
    let half = estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOffload, true, 0.5);
    assert!(half < full / 2.0, "the slow CPU path must dominate");
    // A non-MoE model gets the full multiplier, not the 0.8 MoE discount.
    let dense = estimate_speed(&system, 2.4, "Q4_K_M", RunMode::Gpu, false, 0.0);
    close(dense, full / 0.8);
}

#[test]
fn cpu_only_never_inherits_a_discrete_gpu_fallback() {
    let system = rx9060xt();
    close(
        estimate_speed(&system, 2.4, "Q4_K_M", RunMode::CpuOnly, true, 0.0),
        33.541_666_666_666_664,
    );
    let metal = SystemSpec {
        backend: "metal".to_owned(),
        ..SystemSpec::default()
    };
    close(
        estimate_speed(&metal, 2.4, "Q4_K_M", RunMode::CpuOnly, true, 0.0),
        43.125,
    );
    let arm_arch = SystemSpec {
        cpu_arch: "aarch64".to_owned(),
        ..rx9060xt()
    };
    close(
        estimate_speed(&arm_arch, 2.4, "Q4_K_M", RunMode::CpuOnly, true, 0.0),
        43.125,
    );
}

#[test]
fn scoring_and_ranking_are_deterministic() {
    close(fit_score(10.0, 20.0), 100.0);
    close(fit_score(10.0, 12.0), 70.0);
    close(fit_score(10.0, 11.0), 50.0);
    close(fit_score(11.0, 10.0), 0.0);
    close(speed_score(20.0, UseCase::General), 50.0);
    close(speed_score(100.0, UseCase::Reasoning), 100.0);
    close(context_score(4096, UseCase::General), 100.0);
    close(context_score(2048, UseCase::General), 70.0);
    close(context_score(100, UseCase::General), 30.0);
    close(
        quality_score(
            20.0,
            "deepseek-ai/DeepSeek-R1",
            "Q4_K_M",
            UseCase::Reasoning,
        ),
        92.0,
    );
    close(
        quality_score(20.0, "deepseek-ai/DeepSeek-R1", "Q4_K_M", UseCase::General),
        87.0,
    );
    close(
        quality_score(32.0, "Qwen2.5-Coder-32B", "Q5_K_M", UseCase::Coding),
        97.0,
    );
    close(
        quality_score(32.0, "Qwen2.5-Coder-32B", "Q5_K_M", UseCase::General),
        81.0,
    );
    assert_eq!(infer_use_case("whisper-large-v3"), UseCase::Stt);
    assert_eq!(infer_use_case("bge-m3"), UseCase::Embedding);
    assert_eq!(infer_use_case("Qwen2.5-Coder-32B"), UseCase::Coding);

    let system = rx9060xt();
    let candidates = [
        FitCandidate {
            name: "zeta-model".to_owned(),
            total_params_b: 2.4,
            active_params_b: 2.4,
            quant: "Q4_K_M".to_owned(),
            context: 4096,
            required_gb: 5.0,
            available_gb: 16.0,
            is_moe: true,
            system: system.clone(),
            mode: RunMode::Gpu,
            offload_frac: 0.0,
        },
        FitCandidate {
            name: "alpha-model".to_owned(),
            total_params_b: 2.4,
            active_params_b: 2.4,
            quant: "Q4_K_M".to_owned(),
            context: 4096,
            required_gb: 5.0,
            available_gb: 16.0,
            is_moe: true,
            system,
            mode: RunMode::Gpu,
            offload_frac: 0.0,
        },
    ];
    let ranked = rank_candidates(&candidates, UseCase::General);
    assert_eq!(ranked.len(), 2);
    assert_eq!(ranked[0].name, "alpha-model");
    assert_eq!(ranked[1].name, "zeta-model");
    assert_eq!(ranked[0], rank_candidates(&candidates, UseCase::General)[0]);
    assert!(ranked[0].score >= 0.0 && ranked[0].score <= 100.0);
}

#[test]
fn quality_uses_total_params_not_active_params_for_moe_models() {
    // The critic's finding: DeepSeek-V3 has 671B total / 37B active.
    // Python's _quality_score selects the >=40B tier (95) from TOTAL params;
    // using active params selected the 20-40B tier (89) and reordered ranking.
    let base_from_total = quality_score(671.0, "DeepSeek-V3", "Q4_K_M", UseCase::General);
    let base_from_active = quality_score(37.0, "DeepSeek-V3", "Q4_K_M", UseCase::General);
    assert!(
        base_from_total > base_from_active,
        "total params must pick the higher tier"
    );

    let system = rx9060xt();
    let moe = FitCandidate {
        name: "DeepSeek-V3".to_owned(),
        total_params_b: 671.0,
        active_params_b: 37.0,
        quant: "Q4_K_M".to_owned(),
        context: 4096,
        // Same memory requirement as the dense candidate so the fit
        // sub-score cannot mask the quality difference under test.
        required_gb: 5.0,
        available_gb: 16.0,
        is_moe: true,
        system: system.clone(),
        mode: RunMode::Gpu,
        offload_frac: 0.0,
    };
    let dense = FitCandidate {
        name: "small-dense".to_owned(),
        total_params_b: 37.0,
        active_params_b: 37.0,
        quant: "Q4_K_M".to_owned(),
        context: 4096,
        required_gb: 5.0,
        available_gb: 16.0,
        is_moe: false,
        system,
        mode: RunMode::Gpu,
        offload_frac: 0.0,
    };
    let ranked = rank_candidates(&[moe, dense], UseCase::General);
    assert_eq!(ranked[0].name, "DeepSeek-V3");
}
