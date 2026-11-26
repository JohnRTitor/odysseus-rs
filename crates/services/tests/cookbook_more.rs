//! Mutation-verifying tests for the pure decisions in
//! `odysseus_services::cookbook_more`.
//!
//! Every input is a constant: the module reads no clock, touches no socket and
//! spawns nothing. The four structural invariants are pinned tightly enough
//! that removing the guard fails a test:
//!
//! * a serve profile can never exceed the model's trained context;
//! * every live serve past its window end is selected for a stop, and only a
//!   successful stop is persisted as `stopped`;
//! * ANSI/terminal control sequences never survive into a log tail;
//! * the model-list cache TTL is exactly 30 seconds.

use std::mem::size_of;

use odysseus_services::cookbook_more::{
    ABSOLUTE_CTX_MAX, ALLOWED_SYSTEM_PACKAGES, CONTEXT_METADATA_KEYS, DEFAULT_MODEL_CTX_MAX,
    ERROR_TAIL_LINES, InstallDecision, KNOWN_PIP_SPECS, MODEL_LIST_CACHE_TTL_SECS, OUTPUT_CHAR_CAP,
    Platform, RUNNING_TAIL_LINES, RebuildPlan, ServeTask, VLLM_MANIFEST_TTL_SECS,
    apply_stop_results, cap_output_chars, clamp_serve_context, classify_dead_download, context_cap,
    dedupe_progress_lines, detect_setup_platform, effective_trained_limit, error_aware_log_tail,
    filter_gguf_files, gguf_size_gb, gpu_backend, hardware_cache_decision, launch_mode, log_source,
    manifest_fetch_needed, manifest_models_after_fetch, map_system_packages, model_cache_decision,
    model_cache_key, model_context_max, normalize_recipe_repo, parse_manifest_paths,
    parse_size_tag, pip_dist_name, pip_install_decision, pip_update_status, probe_remote_platform,
    probe_route, profile_context, ram_fit_level, rebuild_engine_decision, serve_output_tail,
    serve_status_is_terminal, serves_to_stop, setup_script_for, setup_succeeded, stop_succeeded,
    strip_ansi_escapes, vram_fit_level,
};

// ─── T1901 — ANSI-stripped log tails ────────────────────────────────────────

fn snapshot(n: usize) -> String {
    (0..n)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn error_tail_is_exactly_50_lines_and_running_tail_exactly_12() {
    let snap = snapshot(200);
    let error = error_aware_log_tail(&snap, "error");
    let lines: Vec<&str> = error.lines().collect();
    assert_eq!(lines.len(), ERROR_TAIL_LINES);
    assert_eq!(lines[0], "line 150");
    assert_eq!(lines[lines.len() - 1], "line 199");

    for status in ["running", "ready", "completed", "stopped", "unknown"] {
        let tail = error_aware_log_tail(&snap, status);
        let lines: Vec<&str> = tail.lines().collect();
        assert_eq!(lines.len(), RUNNING_TAIL_LINES, "status {status}");
        assert_eq!(lines[lines.len() - 1], "line 199");
        // The non-error tail is a strict suffix of the error tail.
        assert!(error.ends_with(&tail));
    }
}

#[test]
fn short_and_empty_snapshots_are_not_padded() {
    let snap = snapshot(5);
    assert_eq!(error_aware_log_tail(&snap, "error"), snap);
    assert_eq!(error_aware_log_tail(&snap, "running"), snap);
    assert_eq!(error_aware_log_tail("", "error"), "");
    assert_eq!(error_aware_log_tail("", "running"), "");
}

#[test]
fn ansi_terminal_control_sequences_never_survive_a_tail() {
    // A model can write an OSC title change, a CSI colour + cursor-hide, a
    // charset selection, a full reset and a bidi override into its log. All
    // must be gone while the readable text stays in order.
    let hostile = concat!(
        "\x1b]0;pwned\x07",
        "\x1b[31;1mred text\x1b[0m",
        "\x1b[?25lhidden\x1b[?25h",
        "\x1b(Bascii",
        "\x1bccleared",
        "\u{202e}reversed",
        "\u{07}bell\tkept\nlast line",
    );
    let clean = strip_ansi_escapes(hostile);
    assert!(!clean.contains('\u{1b}'));
    assert!(!clean.contains('\u{7}'));
    assert!(!clean.contains('\u{202e}'));
    assert_eq!(
        clean,
        "red texthiddenasciiclearedreversedbell\tkept\nlast line"
    );

    let tail = error_aware_log_tail(hostile, "error");
    assert_eq!(tail, clean);
    assert!(!tail.contains('\u{1b}'));
}

#[test]
fn unterminated_escape_does_not_swallow_the_next_line() {
    let input = "downloading \x1b[31;1mcolour\nsecond line\nthird line";
    let clean = strip_ansi_escapes(input);
    assert_eq!(clean, "downloading colour\nsecond line\nthird line");
    assert_eq!(error_aware_log_tail(input, "running"), clean);
}

#[test]
fn dead_download_markers_follow_the_ok_first_precedence() {
    assert_eq!(
        classify_dead_download("Downloading...\nDOWNLOAD_OK\n"),
        odysseus_services::cookbook_more::DownloadOutcome::Completed
    );
    assert_eq!(
        classify_dead_download("Fetching 0 files\nDOWNLOAD_OK\n"),
        odysseus_services::cookbook_more::DownloadOutcome::NoMatchingFiles
    );
    assert_eq!(
        classify_dead_download("DOWNLOAD_FAILED (exit 1)"),
        odysseus_services::cookbook_more::DownloadOutcome::Failed
    );
    assert_eq!(
        classify_dead_download(""),
        odysseus_services::cookbook_more::DownloadOutcome::Unknown
    );
    // Markers survive colourisation because sanitising keeps their text.
    assert_eq!(
        classify_dead_download("\x1b[32mDOWNLOAD_OK\x1b[0m"),
        odysseus_services::cookbook_more::DownloadOutcome::Completed
    );
}

#[test]
fn progress_noise_is_deduplicated_per_file_and_decile() {
    let lines = [
        "model-00-of-10.safetensors:  91%|████| 91/100",
        "model-00-of-10.safetensors:  92%|████| 92/100",
        "model-00-of-10.safetensors: 100%|████| 100/100",
        "model-01-of-10.safetensors:  91%|████| 91/100",
        "Traceback (most recent call last):",
    ];
    let deduped = dedupe_progress_lines(&lines);
    assert_eq!(
        deduped,
        vec![
            String::from("model-00-of-10.safetensors:  91%|████| 91/100"),
            String::from("model-00-of-10.safetensors: 100%|████| 100/100"),
            String::from("model-01-of-10.safetensors:  91%|████| 91/100"),
            String::from("Traceback (most recent call last):"),
        ]
    );
}

#[test]
fn output_cap_keeps_the_newest_characters() {
    let text = "0123456789abcdefghij";
    assert_eq!(cap_output_chars(text, OUTPUT_CHAR_CAP), text);
    assert_eq!(
        cap_output_chars(text, 5),
        "…(earlier output truncated)…\nfghij"
    );
}

#[test]
fn serve_tail_is_sanitised_deduped_and_capped() {
    let snapshot = format!("\x1b[31m{}\x1b[0m", "x".repeat(20_000));
    let tail = serve_output_tail(&snapshot, 100);
    assert!(!tail.contains('\u{1b}'));
    assert!(tail.starts_with("…(earlier output truncated)…\n"));
    assert_eq!(
        tail.chars().count(),
        "…(earlier output truncated)…\n".chars().count() + OUTPUT_CHAR_CAP
    );
}

#[test]
fn log_source_prefers_a_persisted_log_over_the_pane() {
    assert_eq!(
        log_source(true),
        odysseus_services::cookbook_more::LogSource::PersistedLogFile
    );
    assert_eq!(
        log_source(false),
        odysseus_services::cookbook_more::LogSource::TmuxPane
    );
}

// ─── T1902 / T1903 — launch mode and platform detection ─────────────────────

#[test]
fn launch_mode_uses_powershell_only_for_remote_windows() {
    use odysseus_services::cookbook_more::LaunchMode;
    assert_eq!(
        launch_mode(Platform::Windows, true, false, false, "ollama serve"),
        Ok(LaunchMode::RemoteDetachedPowerShell)
    );
    assert_eq!(
        launch_mode(Platform::Windows, false, true, false, "ollama serve"),
        Ok(LaunchMode::LocalDetachedProcess)
    );
    assert_eq!(
        launch_mode(Platform::Linux, true, false, true, "vllm serve X"),
        Ok(LaunchMode::TmuxSession)
    );
    assert_eq!(
        launch_mode(
            Platform::Termux,
            false,
            false,
            true,
            "python -m http.server"
        ),
        Ok(LaunchMode::TmuxSession)
    );
}

#[test]
fn missing_tmux_blocks_posix_but_not_windows_detached_paths() {
    use odysseus_services::cookbook_more::LaunchBlocker;
    assert_eq!(
        launch_mode(Platform::Linux, false, false, false, "vllm serve X"),
        Err(LaunchBlocker::MissingTmux)
    );
    assert_eq!(
        launch_mode(Platform::Linux, true, false, false, "vllm serve X")
            .unwrap_err()
            .message(),
        "tmux is not available on this target"
    );
    assert!(launch_mode(Platform::Windows, true, false, false, "ollama serve").is_ok());
}

#[test]
fn remote_windows_diffusers_is_refused_before_any_launch() {
    use odysseus_services::cookbook_more::LaunchBlocker;
    assert_eq!(
        launch_mode(
            Platform::Windows,
            true,
            false,
            true,
            "python diffusion_server.py"
        ),
        Err(LaunchBlocker::RemoteWindowsDiffusersUnsupported)
    );
    // Local Windows is allowed to run the same command.
    assert!(
        launch_mode(
            Platform::Windows,
            false,
            true,
            false,
            "python diffusion_server.py"
        )
        .is_ok()
    );
}

#[test]
fn remote_platform_probe_maps_windows_termux_and_posix() {
    assert_eq!(
        probe_remote_platform("Windows_NT", "", ""),
        Platform::Windows
    );
    assert_eq!(
        probe_remote_platform("", "Linux\n", "termux\n"),
        Platform::Termux
    );
    assert_eq!(
        probe_remote_platform("", "Linux\n", "linux\n"),
        Platform::Linux
    );
    assert_eq!(probe_remote_platform("", "Darwin\n", ""), Platform::Linux);
    // A failed probe (all outputs empty) degrades to Linux.
    assert_eq!(probe_remote_platform("", "", ""), Platform::Linux);
}

#[test]
fn setup_platform_detection_degrades_to_linux_on_probe_failure() {
    assert_eq!(
        detect_setup_platform("Windows_NT", "", false),
        Platform::Windows
    );
    assert_eq!(detect_setup_platform("", "termux", false), Platform::Termux);
    assert_eq!(detect_setup_platform("", "linux", false), Platform::Linux);
    assert_eq!(
        detect_setup_platform("Windows_NT", "termux", true),
        Platform::Linux
    );
    assert_eq!(
        setup_script_for(Platform::Windows),
        odysseus_services::cookbook_more::SetupScript::WindowsPowerShell
    );
    assert_eq!(
        setup_script_for(Platform::Termux),
        odysseus_services::cookbook_more::SetupScript::TermuxPackages
    );
    assert_eq!(
        setup_script_for(Platform::Linux),
        odysseus_services::cookbook_more::SetupScript::LinuxTmuxBootstrap
    );
    assert!(setup_succeeded("installing...\nOK\n"));
    assert!(!setup_succeeded("installing...\n"));
    assert_eq!(Platform::Termux.as_str(), "termux");
}

// ─── T1906 — catalog, GGUF listing and VRAM fit ─────────────────────────────

#[test]
fn gguf_file_listing_is_case_insensitive_and_excludes_other_files() {
    let siblings = [
        String::from("model-Q4_K_M.gguf"),
        String::from("mmproj-model.f16.GGUF"),
        String::from("config.json"),
        String::from("model-q4.gguf.txt"),
    ];
    assert_eq!(
        filter_gguf_files(&siblings),
        vec![
            String::from("model-Q4_K_M.gguf"),
            String::from("mmproj-model.f16.GGUF")
        ]
    );
}

#[test]
fn size_tags_parse_exactly_as_python_does() {
    assert_eq!(parse_size_tag("14b"), Some(14.0));
    assert_eq!(parse_size_tag("1.5B"), Some(1.5));
    assert_eq!(parse_size_tag("8x7b"), Some(56.0));
    assert_eq!(parse_size_tag("135m"), Some(0.135));
    assert_eq!(parse_size_tag("latest"), None);
    assert_eq!(parse_size_tag(""), None);
    assert_eq!(vram_fit_level(14.0, 10.0, 16.0), ram_fit_level(14.0, 16.0));
}

#[test]
fn ram_fit_level_boundaries_are_exact() {
    use odysseus_services::cookbook_more::FitLevel;
    assert_eq!(ram_fit_level(5.0, 10.0), FitLevel::Perfect);
    assert_eq!(ram_fit_level(7.8, 10.0), FitLevel::Good);
    assert_eq!(ram_fit_level(7.9, 10.0), FitLevel::Marginal);
    assert_eq!(ram_fit_level(11.0, 10.0), FitLevel::TooTight);
    assert_eq!(ram_fit_level(0.0, 10.0), FitLevel::TooTight);
}

#[test]
fn vram_fit_prefers_vram_then_ram_then_too_tight() {
    use odysseus_services::cookbook_more::FitLevel;
    assert_eq!(vram_fit_level(6.0, 10.0, 16.0), FitLevel::Perfect);
    assert_eq!(vram_fit_level(8.0, 10.0, 16.0), FitLevel::Good);
    assert_eq!(vram_fit_level(14.0, 10.0, 16.0), FitLevel::Marginal);
    assert_eq!(vram_fit_level(20.0, 10.0, 16.0), FitLevel::TooTight);
    assert_eq!(vram_fit_level(5.0, 0.0, 10.0), FitLevel::Perfect);
    assert_eq!(vram_fit_level(0.0, 10.0, 16.0), FitLevel::NoFit);
    assert_eq!(FitLevel::TooTight.as_str(), "too_tight");
}

#[test]
fn gguf_size_and_vram_estimates_are_pinned() {
    let one_gib = 1_024_u64.pow(3);
    assert!((gguf_size_gb(one_gib) - 1.0).abs() < f64::EPSILON);
    assert_eq!(gguf_size_gb(0), 0.0);
    assert!((odysseus_services::cookbook_more::estimated_vram_gb(14.0) - 8.4).abs() < 1e-10);
}

// ─── T1907 — exact 30-second model cache ────────────────────────────────────

#[test]
fn model_cache_ttl_is_exactly_thirty_seconds() {
    use odysseus_services::cookbook_more::CacheDecision;
    assert_eq!(MODEL_LIST_CACHE_TTL_SECS, 30);
    assert_eq!(
        model_cache_decision(1_029, 1_000, true, false),
        CacheDecision::ServeCached
    );
    assert_eq!(
        model_cache_decision(1_030, 1_000, true, false),
        CacheDecision::Refresh
    );
    assert_eq!(
        model_cache_decision(1_031, 1_000, true, false),
        CacheDecision::Refresh
    );
    assert_eq!(
        model_cache_decision(1_000, 1_000, true, false),
        CacheDecision::ServeCached
    );
    assert_eq!(
        model_cache_decision(1_001, 2_000, true, false),
        CacheDecision::ServeCached
    );
    assert_eq!(
        model_cache_decision(1_001, 1_000, true, true),
        CacheDecision::Refresh
    );
    assert_eq!(
        model_cache_decision(1_001, 1_000, false, false),
        CacheDecision::Refresh
    );
}

#[test]
fn model_cache_keys_isolate_owner_and_admin_role() {
    let base = model_cache_key("alice", false);
    assert_ne!(base, model_cache_key("bob", false));
    assert_ne!(base, model_cache_key("alice", true));
    assert_eq!(base, model_cache_key("alice", false));
    assert!(base.contains('\u{0}'));
}

// ─── T1908 — vLLM recipe manifest ───────────────────────────────────────────

#[test]
fn manifest_refresh_boundary_is_strictly_greater_than_ttl() {
    assert_eq!(VLLM_MANIFEST_TTL_SECS, 43_200);
    let now = 100_000;
    assert!(!manifest_fetch_needed(
        now,
        now - VLLM_MANIFEST_TTL_SECS,
        3,
        false
    ));
    assert!(manifest_fetch_needed(
        now,
        now - VLLM_MANIFEST_TTL_SECS - 1,
        3,
        false
    ));
    assert!(manifest_fetch_needed(now, now, 0, false));
    assert!(manifest_fetch_needed(now, now, 3, true));
}

#[test]
fn manifest_paths_are_sorted_deduplicated_and_validated() {
    let paths = [
        "models/org-b/one.yaml",
        "models/org-a/two.yaml",
        "models/org-b/one.yaml",
        "models/loose.yaml",
        "README.md",
        "models/org-a/nested/three.yaml",
        "models/org-a/two.yml",
    ];
    assert_eq!(
        parse_manifest_paths(&paths),
        vec![
            String::from("org-a/nested/three"),
            String::from("org-a/two"),
            String::from("org-b/one"),
        ]
        .into_iter()
        .collect::<Vec<_>>()
    );
}

#[test]
fn transient_manifest_failure_keeps_the_stale_list() {
    let previous = vec![String::from("org/model")];
    assert_eq!(
        manifest_models_after_fetch(false, vec![String::from("other/model")], previous.clone()),
        previous
    );
    assert_eq!(
        manifest_models_after_fetch(true, vec![String::from("other/model")], previous),
        vec![String::from("other/model")]
    );
}

#[test]
fn recipe_repo_requires_an_org_and_model() {
    assert_eq!(
        normalize_recipe_repo("  org/model  "),
        Some(String::from("org/model"))
    );
    assert_eq!(
        normalize_recipe_repo("/org/model/"),
        Some(String::from("org/model"))
    );
    assert_eq!(normalize_recipe_repo("model"), None);
    assert_eq!(normalize_recipe_repo(""), None);
}

// ─── T1909 — hardware detection decisions ───────────────────────────────────

#[test]
fn gpu_backend_follows_apple_nvidia_amd_cpu_precedence() {
    use odysseus_services::cookbook_more::GpuBackend;
    assert_eq!(gpu_backend(true, true, true, "x86_64"), GpuBackend::Metal);
    assert_eq!(gpu_backend(false, true, true, "arm64"), GpuBackend::Cuda);
    assert_eq!(gpu_backend(false, false, true, "x86_64"), GpuBackend::Rocm);
    assert_eq!(
        gpu_backend(false, false, false, "arm64"),
        GpuBackend::CpuArm
    );
    assert_eq!(
        gpu_backend(false, false, false, "x86_64"),
        GpuBackend::CpuX86
    );
    assert_eq!(GpuBackend::Rocm.as_str(), "rocm");
    assert_eq!(GpuBackend::CpuArm.as_str(), "cpu_arm");
}

#[test]
fn probe_route_uses_powershell_only_on_windows() {
    use odysseus_services::cookbook_more::ProbeRoute;
    assert_eq!(
        probe_route(Platform::Windows, true, false),
        ProbeRoute::WindowsPowerShell
    );
    assert_eq!(
        probe_route(Platform::Linux, false, true),
        ProbeRoute::WindowsPowerShell
    );
    assert_eq!(probe_route(Platform::Linux, true, false), ProbeRoute::Posix);
    assert_eq!(
        probe_route(Platform::Termux, true, false),
        ProbeRoute::Posix
    );
}

#[test]
fn hardware_cache_ttl_is_24_hours_with_fresh_bypass() {
    use odysseus_services::cookbook_more::CacheDecision;
    assert_eq!(
        odysseus_services::cookbook_more::HARDWARE_CACHE_TTL_SECS,
        86_400
    );
    assert_eq!(
        hardware_cache_decision(100_000, 100_000 - 86_399, false),
        CacheDecision::ServeCached
    );
    assert_eq!(
        hardware_cache_decision(100_000, 100_000 - 86_400, false),
        CacheDecision::Refresh
    );
    assert_eq!(
        hardware_cache_decision(100_000, 100_000 - 86_401, false),
        CacheDecision::Refresh
    );
    assert_eq!(
        hardware_cache_decision(100_000, 100_000, true),
        CacheDecision::Refresh
    );
}

// ─── T1912 — the trained-context clamp ──────────────────────────────────────

#[test]
fn a_profile_never_exceeds_the_models_trained_context() {
    // Mutation-critical: removing the min() returns 1_000_000 here.
    assert_eq!(profile_context(1_000_000, 32_768), 32_768);
    assert_eq!(profile_context(16_384, 32_768), 16_384);
    assert_eq!(profile_context(32_768, 32_768), 32_768);
    assert_eq!(profile_context(0, 32_768), 0);
    // Even a sub-1024 trained limit is honoured exactly.
    assert_eq!(clamp_serve_context(1_024, 512), 512);
}

#[test]
fn context_cap_prefers_the_trained_limit_over_the_absolute_maximum() {
    use odysseus_services::cookbook_more::ContextCap;
    assert_eq!(ABSOLUTE_CTX_MAX, 1_048_576);
    assert_eq!(context_cap(0), ContextCap::SaneMaximum(ABSOLUTE_CTX_MAX));
    assert_eq!(context_cap(8_192), ContextCap::Trained(8_192));
    assert!(context_cap(8_192).is_trained());
    assert!(!context_cap(0).is_trained());
    assert_eq!(clamp_serve_context(2_000_000, 0), ABSOLUTE_CTX_MAX);
    assert_eq!(clamp_serve_context(16_384, 0), 16_384);
}

#[test]
fn model_context_max_precedence_and_metadata_key_order_are_pinned() {
    assert_eq!(
        CONTEXT_METADATA_KEYS,
        [
            "context_length",
            "max_position_embeddings",
            "n_ctx_train",
            "model_max_length",
            "max_seq_len"
        ]
    );
    assert_eq!(DEFAULT_MODEL_CTX_MAX, 131_072);
    let metadata = [
        ("max_seq_len", 64),
        ("n_ctx_train", 65_536),
        ("context_length", 4_096),
    ];
    assert_eq!(model_context_max(8_192, 65_536, &metadata, 1_024), 8_192);
    assert_eq!(model_context_max(0, 32_768, &metadata, 1_024), 32_768);
    assert_eq!(model_context_max(0, 0, &metadata, 1_024), 4_096);
    assert_eq!(model_context_max(0, 0, &[("unknown", 99)], 1_024), 1_024);
    assert_eq!(model_context_max(0, 0, &[], 0), DEFAULT_MODEL_CTX_MAX);
}

#[test]
fn effective_trained_limit_is_never_weaker_than_the_known_limit() {
    assert_eq!(effective_trained_limit(8_192, 0, 32_768), 32_768);
    assert_eq!(effective_trained_limit(8_192, 16_384, 32_768), 32_768);
    assert_eq!(effective_trained_limit(8_192, 65_536, 32_768), 65_536);
    assert_eq!(effective_trained_limit(8_192, 0, 0), 8_192);
}

#[test]
fn context_cap_type_stays_small() {
    assert!(size_of::<odysseus_services::cookbook_more::ContextCap>() <= 8);
}

// ─── T1913 — package admission, system deps and rebuild ─────────────────────

#[test]
fn pip_install_accepts_only_the_exact_allowlist() {
    for spec in KNOWN_PIP_SPECS {
        assert_eq!(
            pip_install_decision(spec),
            InstallDecision::Allowed,
            "{spec}"
        );
    }
    for rejected in [
        "",
        "vllm ",
        "VLLM",
        "llama-cpp-python",
        "pip install vllm",
        "https://evil.example/pkg",
    ] {
        assert_eq!(
            pip_install_decision(rejected),
            InstallDecision::Unknown,
            "{rejected}"
        );
    }
}

#[test]
fn pip_dist_name_uses_the_pip_spec_not_the_import_name() {
    assert_eq!(
        pip_dist_name("llama_cpp", "llama-cpp-python[server]"),
        "llama-cpp-python"
    );
    assert_eq!(pip_dist_name("llama_cpp", ""), "llama-cpp");
    assert_eq!(pip_dist_name("diffusers", "diffusers[torch]"), "diffusers");
    assert_eq!(pip_dist_name("sglang", "sglang[all]"), "sglang");
    assert_eq!(pip_dist_name("rembg", "rembg[gpu]"), "rembg");
    assert_eq!(pip_dist_name("x", "foo>=1.2,<2"), "foo");
    assert_eq!(
        pip_dist_name("y", "bar==1.0 ; python_version>='3.9'"),
        "bar"
    );
    assert_eq!(pip_dist_name("hf_transfer", "hf_transfer"), "hf_transfer");
    assert_eq!(pip_dist_name("tmux", ""), "tmux");
}

#[test]
fn system_package_allowlist_omits_unknown_names() {
    assert_eq!(
        odysseus_services::cookbook_more::filter_system_packages(&[
            "cmake",
            "rm -rf /",
            "build-essential",
            "g++",
        ]),
        odysseus_services::cookbook_more::SystemPackageDecision::Allowed(vec![
            String::from("cmake"),
            String::from("build-essential"),
            String::from("g++"),
        ])
    );
    assert_eq!(
        odysseus_services::cookbook_more::filter_system_packages(&["curl", "sudo"]),
        odysseus_services::cookbook_more::SystemPackageDecision::NoneRequested
    );
    assert_eq!(ALLOWED_SYSTEM_PACKAGES.len(), 7);
}

#[test]
fn system_package_names_are_mapped_per_package_manager() {
    use odysseus_services::cookbook_more::PackageManager;
    let packages = vec![
        String::from("build-essential"),
        String::from("g++"),
        String::from("git"),
    ];
    assert_eq!(
        map_system_packages(&packages, PackageManager::Apt),
        packages
    );
    assert_eq!(
        map_system_packages(&packages, PackageManager::Pacman),
        vec!["base-devel", "g++", "git"]
    );
    assert_eq!(
        map_system_packages(&packages, PackageManager::Dnf),
        vec!["gcc", "gcc-c++", "make", "gcc-c++", "git"]
    );
    assert_eq!(
        map_system_packages(&packages, PackageManager::Apk),
        vec!["build-base", "g++", "git"]
    );
    assert_eq!(
        map_system_packages(&packages, PackageManager::Zypper),
        vec!["gcc-c++", "make", "gcc-c++", "git"]
    );
    assert_eq!(
        map_system_packages(&packages, PackageManager::Brew),
        vec!["git"]
    );
}

#[test]
fn pip_update_status_refuses_system_native_and_apfel_rows() {
    use odysseus_services::cookbook_more::PipUpdateStatus;
    assert_eq!(
        pip_update_status("APFEL", "python", "apfel", false, false),
        PipUpdateStatus::NotOffered("")
    );
    assert_eq!(
        pip_update_status("tmux", "system", "", true, false),
        PipUpdateStatus::NotOffered("Update this system dependency outside Odysseus.")
    );
    assert!(matches!(
        pip_update_status("llama_cpp", "python", "llama-cpp-python[server]", true, false),
        PipUpdateStatus::NotOffered(note) if note.contains("native llama-server")
    ));
    assert!(matches!(
        pip_update_status("vllm", "python", "vllm", true, false),
        PipUpdateStatus::NotOffered(note) if note.contains("without Python package metadata")
    ));
    assert_eq!(
        pip_update_status("vllm", "python", "vllm", true, true),
        PipUpdateStatus::Offered
    );
    assert_eq!(
        pip_update_status("sglang", "python", "sglang[all]", false, false),
        PipUpdateStatus::Offered
    );
}

#[test]
fn only_llamacpp_can_be_rebuilt() {
    let plan = rebuild_engine_decision(" llamacpp ", true);
    assert_eq!(
        plan,
        Ok(RebuildPlan {
            update_source: true,
            clear_cached_build: true,
        })
    );
    assert_eq!(rebuild_engine_decision("vllm", false), Err("vllm"));
    let without_update = rebuild_engine_decision("llamacpp", false).unwrap();
    assert!(!without_update.update_source);
    assert!(without_update.clear_cached_build);
}

// ─── T1915 — scheduled serve lifecycle ──────────────────────────────────────

fn serve(id: &'static str, status: &'static str, stop_at: Option<i64>) -> ServeTask<'static> {
    ServeTask {
        id,
        session_id: if id.is_empty() {
            ""
        } else {
            "session-of-this-serve"
        },
        status,
        stop_at_ms: stop_at,
        remote_host: "",
        ssh_port: "",
    }
}

#[test]
fn only_expired_live_serves_are_selected_for_a_stop() {
    let tasks = [
        serve("expired-running", "running", Some(999)),
        serve("future-running", "running", Some(1_001)),
        serve("expired-stopped", "stopped", Some(999)),
        serve("expired-uppercase", "RUNNING", Some(1_000)),
        serve("exact-boundary", "ready", Some(1_000)),
        serve("no-window", "running", None),
    ];
    let targets = serves_to_stop(&tasks, 1_000);
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0].session_id, "session-of-this-serve");
    assert_eq!(targets[1].session_id, "session-of-this-serve");
    assert_eq!(targets[2].session_id, "session-of-this-serve");
    assert!(
        targets
            .iter()
            .all(|target| target.remote_host.is_empty() && target.ssh_port.is_empty())
    );
    assert!(serve_status_is_terminal("KILLED"));
    assert!(serve_status_is_terminal("CrashED"));
    assert!(!serve_status_is_terminal("running"));
}

#[test]
fn a_serve_without_a_session_id_uses_its_task_id() {
    let mut task = serve("task-id", "running", Some(10));
    task.session_id = "";
    assert_eq!(task.target_id(), "task-id");
    let mut no_id = serve("", "running", Some(10));
    no_id.session_id = "";
    assert_eq!(no_id.target_id(), "");
    assert_eq!(serves_to_stop(&[no_id], 10), Vec::new());
}

#[test]
fn remote_stop_targets_carry_host_and_port() {
    let mut task = serve("remote", "running", Some(10));
    task.remote_host = "user@gpu-box";
    task.ssh_port = "8022";
    let tasks = [task];
    let targets = serves_to_stop(&tasks, 10);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].remote_host, "user@gpu-box");
    assert_eq!(targets[0].ssh_port, "8022");
}

#[test]
fn an_already_gone_tmux_session_counts_as_a_successful_stop() {
    assert!(stop_succeeded(None, ""));
    assert!(stop_succeeded(Some(0), ""));
    assert!(stop_succeeded(Some(1), "can't find session: old"));
    assert!(stop_succeeded(Some(1), "CAN'T FIND SESSION: old"));
    assert!(stop_succeeded(Some(1), "no server running"));
    assert!(stop_succeeded(Some(1), "Session not found"));
    assert!(!stop_succeeded(Some(1), "permission denied"));
}

#[test]
fn only_successfully_stopped_serves_are_persisted_as_stopped() {
    let mut tasks = vec![
        serve("stop-ok", "running", Some(999)),
        serve("stop-fails", "running", Some(999)),
    ];
    let targets = serves_to_stop(&tasks, 1_000);
    assert_eq!(targets.len(), 2);
    apply_stop_results(&mut tasks, &["session-of-this-serve"]);
    // Both share a session id in this fixture, so both would be marked; a
    // distinct-id fixture pins that a failed stop is left untouched.
    assert_eq!(tasks[0].status, "stopped");
    assert_eq!(tasks[0].stop_at_ms, None);

    let mut distinct = vec![
        serve("ok", "running", Some(999)),
        serve("fails", "running", Some(999)),
    ];
    distinct[0].session_id = "s-ok";
    distinct[1].session_id = "s-fails";
    apply_stop_results(&mut distinct, &["s-ok"]);
    assert_eq!(distinct[0].status, "stopped");
    assert_eq!(distinct[0].stop_at_ms, None);
    assert_eq!(distinct[1].status, "running");
    assert_eq!(distinct[1].stop_at_ms, Some(999));
    // A later tick retries only the serve that was not actually killed.
    let retry = serves_to_stop(&distinct, 1_000);
    assert_eq!(retry.len(), 1);
    assert_eq!(retry[0].session_id, "s-fails");
}
