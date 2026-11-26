//! More pure Cookbook decisions: log hygiene, launch mode, platform detection,
//! hardware-fit gating, caches, package admission and serve lifecycle.
//!
//! Ports the decision halves of `routes/cookbook_output.py`,
//! `routes/cookbook_routes.py`, `routes/cookbook_helpers.py`,
//! `routes/model_routes.py`, `routes/shell_routes.py`,
//! `src/cookbook_serve_lifecycle.py`, `services/hwfit/hardware.py`,
//! `static/js/cookbookServe.js` and `static/js/cookbook-hwfit.js`.
//! Like [`crate::cookbook_policy`] this module performs no IO, spawns nothing,
//! reads no clock and makes no network calls: callers supply the observed
//! strings/counters and apply the returned decision.
//!
//! Four properties are structural and are pinned by mutation tests:
//!
//! * a serve profile is clamped to the model's trained context — the clamp is
//!   exact, so no requested context can ever exceed the model's limit;
//! * every serve whose scheduled window has ended is selected for a stop, and
//!   only a successful stop is persisted as `stopped`;
//! * log tails are ANSI-sanitised *before* they are sliced, so a model cannot
//!   smuggle a terminal control sequence into a status response or agent tool;
//! * the model-list cache TTL is exactly 30 seconds — one second more or less
//!   fails the boundary assertions.
//!
//! No shell command is built here. Every value that would end up in a command
//! is still validated by [`crate::cookbook_policy`] before construction.

#![deny(missing_docs)]

use std::collections::BTreeSet;

// ─── T1901 — ANSI-sanitised log tailing ──────────────────────────────────────

/// Number of trailing lines returned for a failed task.
pub const ERROR_TAIL_LINES: usize = 50;
/// Number of trailing lines returned for running and other non-error tasks.
pub const RUNNING_TAIL_LINES: usize = 12;
/// Hard cap on the characters of an agent-facing output tail.
pub const OUTPUT_CHAR_CAP: usize = 8_000;

/// Skip a CSI sequence starting just after `ESC [`; returns the next index.
///
/// The sequence ends at a final byte (`0x40..=0x7E`). A line break or a new
/// escape terminates the scan early so malformed output cannot swallow the
/// following line.
fn skip_csi(chars: &[char], mut index: usize) -> usize {
    while let Some(&ch) = chars.get(index) {
        index += 1;
        if ('\u{40}'..='\u{7e}').contains(&ch) {
            return index;
        }
        if matches!(ch, '\n' | '\r' | '\u{1b}') {
            return index - 1;
        }
    }
    index
}

/// Skip a string-bodied sequence (`OSC`, `DCS`, `SOS`, `PM`, `APC`).
fn skip_string(chars: &[char], mut index: usize) -> usize {
    while let Some(&ch) = chars.get(index) {
        if ch == '\u{7}' {
            return index + 1;
        }
        if ch == '\u{1b}' && chars.get(index + 1) == Some(&'\\') {
            return index + 2;
        }
        if matches!(ch, '\n' | '\r') {
            return index;
        }
        index += 1;
    }
    index
}

/// Skip the sequence body that follows an `ESC` byte.
fn skip_escape(chars: &[char], index: usize) -> usize {
    let Some(&next) = chars.get(index) else {
        return index;
    };
    if matches!(next, '\n' | '\r') {
        return index;
    }
    match next {
        '[' => skip_csi(chars, index + 1),
        ']' | 'P' | 'X' | '^' | '_' => skip_string(chars, index + 1),
        // Intermediate bytes (0x20..=0x2F), e.g. the `ESC ( B` charset select.
        '\u{20}'..='\u{2f}' => {
            let mut cursor = index;
            while chars
                .get(cursor)
                .is_some_and(|ch| ('\u{20}'..='\u{2f}').contains(ch))
            {
                cursor += 1;
            }
            if cursor < chars.len() {
                cursor + 1
            } else {
                cursor
            }
        }
        // Single-character escapes such as `ESC c` (full reset) or `ESC 7`.
        _ => index + 1,
    }
}

/// Remove every terminal-control sequence from untrusted model output.
///
/// Strips `CSI`/`OSC`/`DCS`/`SOS`/`PM`/`APC` sequences, charset-select and
/// single-character escapes, the remaining `C0`/`C1` control bytes and
/// bidirectional text overrides. Line breaks are normalised to `\n` and tabs
/// are kept; everything else is preserved verbatim. Sanitising before slicing
/// is essential: a truncated escape sequence must never survive into a tail.
#[must_use]
pub fn strip_ansi_escapes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut output = String::with_capacity(input.len());
    let mut index = 0;
    while let Some(&ch) = chars.get(index) {
        index += 1;
        match ch {
            '\u{1b}' => index = skip_escape(&chars, index),
            '\r' => {
                output.push('\n');
                if chars.get(index) == Some(&'\n') {
                    index += 1;
                }
            }
            '\u{0}'..='\u{8}'
            | '\u{b}'..='\u{c}'
            | '\u{e}'..='\u{1f}'
            | '\u{7f}'
            | '\u{80}'..='\u{9f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {}
            _ => output.push(ch),
        }
    }
    output
}

/// Split a log snapshot the way Python's `str.splitlines()` does for logs:
/// `\n`, `\r\n` and bare `\r`. A trailing newline does not add an empty line.
fn split_log_lines(input: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, ch) in input.char_indices() {
        if ch == '\n' || ch == '\r' {
            lines.push(&input[start..index]);
            start = index + 1;
            if ch == '\r' && input.as_bytes().get(start) == Some(&b'\n') {
                start += 1;
            }
        }
    }
    if start < input.len() {
        lines.push(&input[start..]);
    }
    lines
}

/// Return the trailing slice of a task log for the status response.
///
/// Failed tasks keep 50 lines (the "Copy last 50 lines" action needs the real
/// stack trace); every other status keeps 12. The snapshot is sanitised first,
/// so the returned tail contains no terminal control sequence.
#[must_use]
pub fn error_aware_log_tail(snapshot: &str, status: &str) -> String {
    let clean = strip_ansi_escapes(snapshot);
    let lines = split_log_lines(&clean);
    if lines.is_empty() {
        return String::new();
    }
    let cap = if status == "error" {
        ERROR_TAIL_LINES
    } else {
        RUNNING_TAIL_LINES
    };
    let start = lines.len().saturating_sub(cap);
    lines[start..].join("\n")
}

/// Which source a serve-output tail should read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogSource {
    /// The persistent `tee` log written by the runner wrapper.
    PersistedLogFile,
    /// The live `tmux capture-pane` fallback for older sessions.
    TmuxPane,
}

/// Choose the output source: prefer a non-empty persisted log over the pane.
#[must_use]
pub const fn log_source(log_file_nonempty: bool) -> LogSource {
    if log_file_nonempty {
        LogSource::PersistedLogFile
    } else {
        LogSource::TmuxPane
    }
}

/// Outcome of a dead download session's persisted runner markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DownloadOutcome {
    /// `DOWNLOAD_OK` with matching files.
    Completed,
    /// `DOWNLOAD_FAILED` reached the runner.
    Failed,
    /// `DOWNLOAD_OK` but the runner reported "Fetching 0 files".
    NoMatchingFiles,
    /// No marker: the caller has to probe the cache.
    Unknown,
}

fn has_fetching_zero_files(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.match_indices("fetching").any(|(index, _)| {
        let rest = &lower[index + "fetching".len()..];
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('0') else {
            return false;
        };
        let rest = rest.trim_start();
        rest.starts_with("files")
    })
}

/// Resolve a dead download's status from its runner markers (highest first).
///
/// `DOWNLOAD_OK` wins over `DOWNLOAD_FAILED`, but a "Fetching 0 files" run is
/// an error because nothing matched the include/quant pattern.
#[must_use]
pub fn classify_dead_download(snapshot: &str) -> DownloadOutcome {
    let clean = strip_ansi_escapes(snapshot);
    if clean.is_empty() {
        return DownloadOutcome::Unknown;
    }
    if clean.contains("DOWNLOAD_OK") {
        if has_fetching_zero_files(&clean) {
            return DownloadOutcome::NoMatchingFiles;
        }
        return DownloadOutcome::Completed;
    }
    if clean.contains("DOWNLOAD_FAILED") {
        return DownloadOutcome::Failed;
    }
    DownloadOutcome::Unknown
}

/// Keep one progress line per (file, ten-percent) bucket.
///
/// A large shard download emits thousands of near-identical progress lines;
/// this mirrors the agent tool's dedup so the real error stays visible.
#[must_use]
pub fn dedupe_progress_lines(lines: &[&str]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut output = Vec::with_capacity(lines.len());
    for line in lines {
        if let Some(key) = progress_key(line)
            && !seen.insert(key)
        {
            continue;
        }
        output.push((*line).to_owned());
    }
    output
}

fn progress_key(line: &str) -> Option<(String, u32)> {
    let (file, rest) = line.trim_start().split_once(':')?;
    if file.is_empty()
        || !file
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '/' | '-'))
    {
        return None;
    }
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if digits.is_empty() || !rest.trim_start()[digits.len()..].starts_with('%') {
        return None;
    }
    let percent = digits.parse::<u32>().ok()?;
    Some((file.to_owned(), percent / 10))
}

/// Cap an agent-facing output blob, keeping the newest characters.
#[must_use]
pub fn cap_output_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let reversed: Vec<char> = text.chars().rev().take(max_chars).collect();
    let tail: String = reversed.into_iter().rev().collect();
    String::from("…(earlier output truncated)…\n") + &tail
}

/// Sanitise, tail, deduplicate and cap a serve/download log snapshot.
#[must_use]
pub fn serve_output_tail(snapshot: &str, tail_lines: usize) -> String {
    let clean = strip_ansi_escapes(snapshot);
    let lines = split_log_lines(&clean);
    let start = lines.len().saturating_sub(tail_lines);
    let deduped = dedupe_progress_lines(&lines[start..]);
    cap_output_chars(&deduped.join("\n"), OUTPUT_CHAR_CAP)
}

// ─── T1902 / T1903 — platform detection and launch mode ─────────────────────

/// The three platforms Cookbook routes branch on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    /// Windows (`Windows_NT`), driven by PowerShell runners.
    Windows,
    /// Any ordinary POSIX host, including macOS (which uses the POSIX path).
    Linux,
    /// Termux on Android (`/data/data/com.termux`).
    Termux,
}

impl Platform {
    /// The wire value used by the Cookbook `platform` request field.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Windows => "windows",
            Self::Linux => "linux",
            Self::Termux => "termux",
        }
    }
}

/// Best-effort remote platform detection from already-captured probe output.
///
/// `Windows_NT` wins; macOS reports `linux` here because Apple Silicon is
/// detected later by the hardware probe on the POSIX path. A failed probe is
/// represented by empty strings and falls back to `Linux`.
#[must_use]
pub fn probe_remote_platform(os_marker: &str, uname: &str, termux_probe: &str) -> Platform {
    if os_marker.contains("Windows_NT") {
        return Platform::Windows;
    }
    let uname = uname.trim();
    if uname.eq_ignore_ascii_case("linux") && termux_probe.contains("termux") {
        return Platform::Termux;
    }
    Platform::Linux
}

/// Platform detection used by the remote-dependency setup route.
///
/// Unlike [`probe_remote_platform`] this route probes for Termux whenever the
/// Windows marker is absent, and any probe failure degrades to `Linux`.
#[must_use]
pub fn detect_setup_platform(os_marker: &str, termux_probe: &str, probe_failed: bool) -> Platform {
    if probe_failed {
        return Platform::Linux;
    }
    if os_marker.contains("Windows_NT") {
        return Platform::Windows;
    }
    if termux_probe.contains("termux") {
        return Platform::Termux;
    }
    Platform::Linux
}

/// How a serve or download task is launched and tracked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// POSIX/remote-POSIX: a named `tmux` session plus a persisted log.
    TmuxSession,
    /// Remote Windows: an `.ps1` runner launched with `Start-Process`.
    RemoteDetachedPowerShell,
    /// Local Windows: a detached Git Bash process using a log and PID file.
    LocalDetachedProcess,
}

/// Why a launch cannot proceed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchBlocker {
    /// The target has no `tmux` binary and no Windows detached path.
    MissingTmux,
    /// Remote Windows Diffusers serving is not supported yet.
    RemoteWindowsDiffusersUnsupported,
}

impl LaunchBlocker {
    /// A stable, secret-free explanation of the refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::MissingTmux => "tmux is not available on this target",
            Self::RemoteWindowsDiffusersUnsupported => {
                "Remote Windows Diffusers serving is not supported; use local Windows or a Linux remote server"
            }
        }
    }
}

/// Decide the launch mode for a serve/download request.
///
/// Remote Windows always uses a detached PowerShell runner; a native-Windows
/// host serving locally uses the detached log/PID path; every other target
/// needs `tmux`. Remote Windows plus a `diffusion_server.py` command is refused
/// before any command can be constructed.
///
/// # Errors
///
/// Returns [`LaunchBlocker::RemoteWindowsDiffusersUnsupported`] for the
/// unsupported remote-Windows Diffusers combination, or
/// [`LaunchBlocker::MissingTmux`] when a POSIX target lacks `tmux`.
pub fn launch_mode(
    platform: Platform,
    remote: bool,
    local_host_windows: bool,
    tmux_available: bool,
    command: &str,
) -> Result<LaunchMode, LaunchBlocker> {
    if platform == Platform::Windows && remote {
        if command.contains("diffusion_server.py") {
            return Err(LaunchBlocker::RemoteWindowsDiffusersUnsupported);
        }
        return Ok(LaunchMode::RemoteDetachedPowerShell);
    }
    if !remote && local_host_windows {
        return Ok(LaunchMode::LocalDetachedProcess);
    }
    if !tmux_available {
        return Err(LaunchBlocker::MissingTmux);
    }
    Ok(LaunchMode::TmuxSession)
}

/// Which dependency-setup script family a platform needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupScript {
    /// PowerShell: Python, pip and `huggingface-hub` under `%TEMP%`.
    WindowsPowerShell,
    /// Termux `pkg`/`pip` bootstrap (no native build toolchain).
    TermuxPackages,
    /// POSIX: auto-install `tmux` and the pip packages with PEP-668 fallbacks.
    LinuxTmuxBootstrap,
}

/// Choose the dependency-setup script family for a detected platform.
#[must_use]
pub const fn setup_script_for(platform: Platform) -> SetupScript {
    match platform {
        Platform::Windows => SetupScript::WindowsPowerShell,
        Platform::Termux => SetupScript::TermuxPackages,
        Platform::Linux => SetupScript::LinuxTmuxBootstrap,
    }
}

/// A setup run succeeded only when its probe printed the `OK` sentinel.
#[must_use]
pub fn setup_succeeded(output: &str) -> bool {
    output.contains("OK")
}

// ─── T1906 — HF catalog, GGUF listing and VRAM fit ───────────────────────────

/// Keep only Hugging Face sibling filenames that name a GGUF artifact.
#[must_use]
pub fn filter_gguf_files(siblings: &[String]) -> Vec<String> {
    siblings
        .iter()
        .filter(|name| name.to_ascii_lowercase().ends_with(".gguf"))
        .cloned()
        .collect()
}

/// Parse an Ollama size tag into billions of parameters.
///
/// `14b` → 14, `1.5b` → 1.5, `8x7b` → 56, `135m` → 0.135; anything else
/// (notably `latest`) has no usable size and returns `None`.
#[must_use]
pub fn parse_size_tag(tag: &str) -> Option<f64> {
    let tag = tag.trim().to_ascii_lowercase();
    if let Some(rest) = tag.strip_suffix('b')
        && let Some((left, right)) = rest.split_once('x')
    {
        let left = left.parse::<f64>().ok()?;
        let right = right.parse::<f64>().ok()?;
        return Some(left * right);
    }
    if let Some(rest) = tag.strip_suffix('b') {
        return rest.parse::<f64>().ok().filter(|value| *value > 0.0);
    }
    if let Some(rest) = tag.strip_suffix('m') {
        let value = rest.parse::<f64>().ok()? / 1_000.0;
        return (value > 0.0).then_some(value);
    }
    None
}

/// Categorical fit of a model's weight size against a memory budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FitLevel {
    /// Uses at most half the budget.
    Perfect,
    /// Uses at most 78% of the budget.
    Good,
    /// Fits but leaves little headroom.
    Marginal,
    /// Exceeds the budget.
    TooTight,
    /// No usable size was known.
    NoFit,
}

impl FitLevel {
    /// The wire value used by the HW Fit UI.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Perfect => "perfect",
            Self::Good => "good",
            Self::Marginal => "marginal",
            Self::TooTight => "too_tight",
            Self::NoFit => "no_fit",
        }
    }
}

/// Fit level for a model that must live entirely in system RAM.
#[must_use]
pub fn ram_fit_level(needed_gb: f64, budget_gb: f64) -> FitLevel {
    if needed_gb <= 0.0 || budget_gb <= 0.0 || needed_gb > budget_gb {
        return FitLevel::TooTight;
    }
    let ratio = needed_gb / budget_gb;
    if ratio <= 0.5 {
        FitLevel::Perfect
    } else if ratio <= 0.78 {
        FitLevel::Good
    } else {
        FitLevel::Marginal
    }
}

/// Fit level for an Ollama-style `Q4_K_M` estimate against VRAM then RAM.
///
/// VRAM below 60% utilisation is `perfect`, up to 100% is `good`; beyond VRAM
/// the model may spill into RAM, graded by [`ram_fit_level`]. Unknown VRAM
/// falls back to RAM alone.
#[must_use]
pub fn vram_fit_level(needed_gb: f64, vram_avail_gb: f64, ram_avail_gb: f64) -> FitLevel {
    if needed_gb <= 0.0 {
        return FitLevel::NoFit;
    }
    if vram_avail_gb > 0.0 {
        if needed_gb <= vram_avail_gb * 0.6 {
            return FitLevel::Perfect;
        }
        if needed_gb <= vram_avail_gb {
            return FitLevel::Good;
        }
    }
    if ram_avail_gb > 0.0 && needed_gb <= ram_avail_gb {
        return ram_fit_level(needed_gb, ram_avail_gb);
    }
    FitLevel::TooTight
}

/// Rough `Q4_K_M` VRAM estimate for a parameter count (0.6 GB per billion).
#[must_use]
pub fn estimated_vram_gb(params_b: f64) -> f64 {
    params_b * 0.6
}

/// Convert a GGUF `size_bytes` value to GiB; non-positive sizes have no fit.
///
/// `u64` has no lossless `From` conversion to `f64`, so the value is assembled
/// from two checked `u32` halves. Each half converts exactly; a file above
/// 2^53 bytes can only be rounded by `f64` itself, never by a truncating cast.
#[must_use]
pub fn gguf_size_gb(size_bytes: u64) -> f64 {
    let high = u32::try_from(size_bytes >> 32).unwrap_or(u32::MAX);
    let low = u32::try_from(size_bytes & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    let bytes = f64::from(high) * 4_294_967_296.0 + f64::from(low);
    bytes / (1_024.0 * 1_024.0 * 1_024.0)
}

// ─── T1907 — 30-second model-list cache ─────────────────────────────────────

/// Exact TTL of the per-user `/api/models` cache, in seconds.
pub const MODEL_LIST_CACHE_TTL_SECS: i64 = 30;

/// Whether a cache entry should be served or the value recomputed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheDecision {
    /// Return the cached payload.
    ServeCached,
    /// Recompute and replace the cached payload.
    Refresh,
}

/// Decide whether to serve a cached model list.
///
/// The entry is reused only when `refresh` is false, data is present and the
/// entry is strictly younger than 30 seconds. A missing entry, an explicit
/// refresh or an entry at/after the TTL forces a refresh.
#[must_use]
pub fn model_cache_decision(
    now_secs: i64,
    fetched_at_secs: i64,
    has_data: bool,
    refresh: bool,
) -> CacheDecision {
    if !refresh && has_data && now_secs - fetched_at_secs < MODEL_LIST_CACHE_TTL_SECS {
        CacheDecision::ServeCached
    } else {
        CacheDecision::Refresh
    }
}

/// Build the cache key that keeps owner/admin scopes isolated.
///
/// A demotion or promotion changes the key, so one user's scoped view can
/// never be served to another (or to the same user after a role change).
#[must_use]
pub fn model_cache_key(owner: &str, is_admin: bool) -> String {
    String::from(owner) + "\u{0}" + if is_admin { "admin" } else { "user" }
}

// ─── T1908 — vLLM recipe manifest ───────────────────────────────────────────

/// TTL of the vLLM recipe manifest, in seconds (12 hours).
pub const VLLM_MANIFEST_TTL_SECS: i64 = 12 * 60 * 60;

/// Whether the manifest needs another GitHub tree fetch.
#[must_use]
pub fn manifest_fetch_needed(
    now_secs: i64,
    fetched_at_secs: i64,
    count: usize,
    refresh: bool,
) -> bool {
    refresh || now_secs - fetched_at_secs > VLLM_MANIFEST_TTL_SECS || count == 0
}

/// Normalise a Hugging Face `org/model` id for recipe lookup.
#[must_use]
pub fn normalize_recipe_repo(repo: &str) -> Option<String> {
    let repo = repo.trim().trim_matches('/');
    if repo.contains('/') {
        Some(repo.to_owned())
    } else {
        None
    }
}

/// Extract sorted, deduplicated `<org>/<model>` ids from recipe tree paths.
///
/// Only `models/<org>/<model>.yaml` paths count; a file directly under
/// `models/` is not a model id.
#[must_use]
pub fn parse_manifest_paths(paths: &[&str]) -> Vec<String> {
    let models: BTreeSet<&str> = paths
        .iter()
        .filter_map(|path| {
            let body = path.strip_prefix("models/")?.strip_suffix(".yaml")?;
            body.contains('/').then_some(body)
        })
        .collect();
    models.into_iter().map(str::to_owned).collect()
}

/// Resolve the model set after a manifest fetch attempt.
///
/// A transient failure must not clobber an already-populated (stale but
/// usable) manifest; an empty manifest stays empty until a fetch succeeds.
#[must_use]
pub fn manifest_models_after_fetch(
    fetch_ok: bool,
    fetched: Vec<String>,
    previous: Vec<String>,
) -> Vec<String> {
    if fetch_ok { fetched } else { previous }
}

// ─── T1909 — hardware detection decisions ───────────────────────────────────

/// Which execution backend a detected machine should use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuBackend {
    /// NVIDIA CUDA.
    Cuda,
    /// AMD `ROCm`.
    Rocm,
    /// Apple Metal (unified memory).
    Metal,
    /// Generic x86 CPU.
    CpuX86,
    /// Generic ARM CPU.
    CpuArm,
}

impl GpuBackend {
    /// The wire value used by the HW Fit ranking code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cuda => "cuda",
            Self::Rocm => "rocm",
            Self::Metal => "metal",
            Self::CpuX86 => "cpu_x86",
            Self::CpuArm => "cpu_arm",
        }
    }
}

/// Choose the backend from successful probes, in detection precedence order.
///
/// Apple Silicon wins over NVIDIA, which wins over AMD; with no GPU the CPU
/// architecture decides between `cpu_arm` and `cpu_x86`.
#[must_use]
pub fn gpu_backend(
    apple_silicon: bool,
    nvidia_ok: bool,
    amd_ok: bool,
    cpu_arch: &str,
) -> GpuBackend {
    if apple_silicon {
        return GpuBackend::Metal;
    }
    if nvidia_ok {
        return GpuBackend::Cuda;
    }
    if amd_ok {
        return GpuBackend::Rocm;
    }
    if cpu_arch.eq_ignore_ascii_case("arm64") {
        GpuBackend::CpuArm
    } else {
        GpuBackend::CpuX86
    }
}

/// Where a hardware probe runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeRoute {
    /// Local or remote Windows: one PowerShell/WMI command.
    WindowsPowerShell,
    /// Linux, Termux and macOS: POSIX `/proc`/`/sys` commands.
    Posix,
}

/// Choose the hardware probe route.
#[must_use]
pub fn probe_route(platform: Platform, remote_host: bool, local_host_windows: bool) -> ProbeRoute {
    if (remote_host && platform == Platform::Windows) || (!remote_host && local_host_windows) {
        ProbeRoute::WindowsPowerShell
    } else {
        ProbeRoute::Posix
    }
}

/// TTL of a per-host hardware detection cache, in seconds (24 hours).
pub const HARDWARE_CACHE_TTL_SECS: i64 = 24 * 60 * 60;

/// Decide whether a cached hardware snapshot may be reused.
#[must_use]
pub fn hardware_cache_decision(now_secs: i64, fetched_at_secs: i64, fresh: bool) -> CacheDecision {
    if !fresh && now_secs - fetched_at_secs < HARDWARE_CACHE_TTL_SECS {
        CacheDecision::ServeCached
    } else {
        CacheDecision::Refresh
    }
}

// ─── T1912 — serve profiles never exceed trained context ────────────────────

/// Hard sanity cap used when a model's trained limit is unknown.
pub const ABSOLUTE_CTX_MAX: u32 = 1_048_576;
/// Fallback trained-context limit when no metadata is available.
pub const DEFAULT_MODEL_CTX_MAX: u32 = 131_072;
/// Smallest useful context value.
pub const MIN_CONTEXT: u32 = 1_024;

/// Model metadata keys consulted for the trained context, in priority order.
pub const CONTEXT_METADATA_KEYS: [&str; 5] = [
    "context_length",
    "max_position_embeddings",
    "n_ctx_train",
    "model_max_length",
    "max_seq_len",
];

/// Resolve a model's trained context limit from explicit/profile metadata.
///
/// An explicit positive value wins, then a known model limit, then the first
/// positive metadata value in [`CONTEXT_METADATA_KEYS`], then a catalog value,
/// finally [`DEFAULT_MODEL_CTX_MAX`]. Supply metadata as key/value pairs; the
/// argument order does not affect the result.
#[must_use]
pub fn model_context_max(
    explicit_max: u32,
    known_max: u32,
    metadata: &[(&str, u32)],
    catalog_ctx: u32,
) -> u32 {
    if explicit_max > 0 {
        return explicit_max;
    }
    if known_max > 0 {
        return known_max;
    }
    for key in CONTEXT_METADATA_KEYS {
        if let Some((_, value)) = metadata.iter().find(|(name, _)| *name == key)
            && *value > 0
        {
            return *value;
        }
    }
    if catalog_ctx > 0 {
        return catalog_ctx;
    }
    DEFAULT_MODEL_CTX_MAX
}

/// Combine a fetched profile's context ceiling with the known model limit.
///
/// A positive profile ceiling replaces the previous value but still cannot be
/// lower than the model's known limit; a zero ceiling leaves the previous
/// value in place, raised to the known limit when one exists.
#[must_use]
pub fn effective_trained_limit(previous_max: u32, profile_ctx_max: u32, known_max: u32) -> u32 {
    if profile_ctx_max > 0 {
        profile_ctx_max.max(known_max)
    } else {
        previous_max.max(known_max)
    }
}

/// The ceiling a requested context is clamped to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextCap {
    /// The model's trained limit (the tighter, model-specific ceiling).
    Trained(u32),
    /// The sane maximum used when the trained limit is unknown.
    SaneMaximum(u32),
}

impl ContextCap {
    /// The numeric value of the cap.
    #[must_use]
    pub const fn value(self) -> u32 {
        match self {
            Self::Trained(value) | Self::SaneMaximum(value) => value,
        }
    }

    /// Whether the cap came from the model's trained limit.
    #[must_use]
    pub const fn is_trained(self) -> bool {
        matches!(self, Self::Trained(_))
    }
}

/// Select the applicable context ceiling: a known trained limit always wins.
#[must_use]
pub const fn context_cap(trained_limit: u32) -> ContextCap {
    if trained_limit > 0 {
        ContextCap::Trained(trained_limit)
    } else {
        ContextCap::SaneMaximum(ABSOLUTE_CTX_MAX)
    }
}

/// Clamp a requested context exactly to the applicable ceiling.
///
/// This is the single clamp every serve-profile path goes through. It never
/// rounds *up*: a profile asking for 1M tokens against a 32k-trained model
/// yields exactly 32k.
#[must_use]
pub fn clamp_serve_context(requested: u32, trained_limit: u32) -> u32 {
    requested.min(context_cap(trained_limit).value())
}

/// Resolve a serve profile's context against the model's trained limit.
///
/// A profile with no context value yields 0 (the caller keeps its fallback);
/// every positive value is clamped by [`clamp_serve_context`].
#[must_use]
pub fn profile_context(profile_ctx: u32, trained_limit: u32) -> u32 {
    if profile_ctx == 0 {
        0
    } else {
        clamp_serve_context(profile_ctx, trained_limit)
    }
}

// ─── T1913 — package admission, system deps and engine rebuild ──────────────

/// The exact pip specifications the install route accepts.
pub const KNOWN_PIP_SPECS: [&str; 23] = [
    "rembg[gpu]",
    "hf_transfer",
    "llama-cpp-python[server]",
    "sglang[all]",
    "diffusers",
    "diffusers[torch]",
    "git+https://github.com/huggingface/diffusers.git",
    "mflux",
    "git+https://github.com/xocialize/boogu-image-mlx.git",
    "mlx-vlm",
    "transformers",
    "TTS",
    "bark",
    "faster-whisper",
    "playwright",
    "realesrgan",
    "gfpgan",
    "insightface",
    "onnxruntime-gpu",
    "onnxruntime",
    "hdbscan",
    "vllm",
    "mlx-lm",
];

/// Whether a pip spec may be installed through the Cookbook route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallDecision {
    /// The spec is on the allowlist.
    Allowed,
    /// The spec is not on the allowlist and must be refused.
    Unknown,
}

/// Admit only exact, allowlisted pip specifications.
///
/// No trimming, case folding or prefix matching is applied: the install route
/// hands the accepted string straight to `pip install`.
///
/// # Errors
///
/// Returns [`InstallDecision::Unknown`] for any spec outside
/// [`KNOWN_PIP_SPECS`].
#[must_use]
pub fn pip_install_decision(pip_name: &str) -> InstallDecision {
    if KNOWN_PIP_SPECS.contains(&pip_name) {
        InstallDecision::Allowed
    } else {
        InstallDecision::Unknown
    }
}

/// Derive the distribution name used for an import-name probe.
///
/// The pip spec wins over the import name: `llama_cpp` ships in the
/// `llama-cpp-python` distribution, not `llama-cpp`. Extras and version
/// markers are stripped; with no pip spec the import name's underscores become
/// dashes.
#[must_use]
pub fn pip_dist_name(import_name: &str, pip_spec: &str) -> String {
    let base = pip_spec
        .trim()
        .split(|ch: char| ['[', '<', '>', '=', '!', '~', ';', ' ', '\t'].contains(&ch))
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned();
    if !base.is_empty() {
        return base;
    }
    import_name.replace('_', "-")
}

/// Canonical OS package names the system-deps route accepts.
pub const ALLOWED_SYSTEM_PACKAGES: [&str; 7] = [
    "cmake",
    "build-essential",
    "g++",
    "gcc",
    "git",
    "tmux",
    "make",
];

/// Result of filtering system-package requests through the allowlist.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SystemPackageDecision {
    /// At least one allowed package, in request order.
    Allowed(Vec<String>),
    /// No requested name survived the allowlist.
    NoneRequested,
}

/// Filter system-package names, refusing unknown names by omission.
#[must_use]
pub fn filter_system_packages(requested: &[&str]) -> SystemPackageDecision {
    let allowed: Vec<String> = requested
        .iter()
        .filter(|name| ALLOWED_SYSTEM_PACKAGES.contains(name))
        .map(|name| (*name).to_owned())
        .collect();
    if allowed.is_empty() {
        SystemPackageDecision::NoneRequested
    } else {
        SystemPackageDecision::Allowed(allowed)
    }
}

/// The package manager whose native names are used for the install command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageManager {
    /// Homebrew (macOS); build meta-packages are not installable there.
    Brew,
    /// Debian/Ubuntu `apt`.
    Apt,
    /// Arch `pacman`.
    Pacman,
    /// Fedora/RHEL `dnf`.
    Dnf,
    /// Alpine `apk`.
    Apk,
    /// openSUSE `zypper`.
    Zypper,
}

/// Map canonical package names to one package manager's native names.
#[must_use]
pub fn map_system_packages(packages: &[String], manager: PackageManager) -> Vec<String> {
    packages
        .iter()
        .flat_map(|name| match manager {
            PackageManager::Brew => {
                if matches!(name.as_str(), "build-essential" | "g++" | "gcc" | "make") {
                    Vec::new()
                } else {
                    vec![name.clone()]
                }
            }
            PackageManager::Apt => vec![name.clone()],
            PackageManager::Pacman => vec![if name == "build-essential" {
                String::from("base-devel")
            } else {
                name.clone()
            }],
            PackageManager::Dnf => match name.as_str() {
                "build-essential" => vec![
                    String::from("gcc"),
                    String::from("gcc-c++"),
                    String::from("make"),
                ],
                "g++" => vec![String::from("gcc-c++")],
                _ => vec![name.clone()],
            },
            PackageManager::Apk => vec![if name == "build-essential" {
                String::from("build-base")
            } else {
                name.clone()
            }],
            PackageManager::Zypper => match name.as_str() {
                "build-essential" => vec![String::from("gcc-c++"), String::from("make")],
                "g++" => vec![String::from("gcc-c++")],
                _ => vec![name.clone()],
            },
        })
        .collect()
}

/// Whether the Dependencies UI should offer a generic pip update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipUpdateStatus {
    /// Offer "Update" (pip in the selected environment).
    Offered,
    /// Do not offer it; use the supplied note instead.
    NotOffered(&'static str),
}

/// Decide whether a package row gets a pip update action.
#[must_use]
pub fn pip_update_status(
    name: &str,
    kind: &str,
    pip_spec: &str,
    native_binary_present: bool,
    has_dist_metadata: bool,
) -> PipUpdateStatus {
    if name == "APFEL" {
        return PipUpdateStatus::NotOffered("");
    }
    if kind == "system" || pip_spec.is_empty() {
        return PipUpdateStatus::NotOffered("Update this system dependency outside Odysseus.");
    }
    if name == "llama_cpp" && native_binary_present {
        return PipUpdateStatus::NotOffered(
            "Using native llama-server on PATH; update it with its package manager or source checkout.",
        );
    }
    if name == "vllm" && native_binary_present && !has_dist_metadata {
        return PipUpdateStatus::NotOffered(
            "Using a vLLM CLI on PATH without Python package metadata; update it outside Odysseus.",
        );
    }
    PipUpdateStatus::Offered
}

/// The engine a rebuild request may target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildEngine {
    /// Cookbook-managed `llama.cpp` source build.
    LlamaCpp,
}

/// A validated rebuild request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildPlan {
    /// Whether to fast-forward the managed source checkout first.
    pub update_source: bool,
    /// Whether the cached `llama-server` symlink and build dirs are cleared.
    pub clear_cached_build: bool,
}

/// Validate a rebuild request; only `llamacpp` is supported.
///
/// # Errors
///
/// Returns the unsupported engine name for any value other than `llamacpp`.
pub fn rebuild_engine_decision(engine: &str, update_source: bool) -> Result<RebuildPlan, &str> {
    if engine.trim() != "llamacpp" {
        return Err(engine);
    }
    Ok(RebuildPlan {
        update_source,
        clear_cached_build: true,
    })
}

// ─── T1915 — scheduled serve lifecycle ──────────────────────────────────────

/// A task as the lifecycle tick sees it (already parsed from state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServeTask<'a> {
    /// The task id, used when no session id is present.
    pub id: &'a str,
    /// The tmux session name, preferred as the stop target.
    pub session_id: &'a str,
    /// The task's current status.
    pub status: &'a str,
    /// Absolute window-end in milliseconds, when scheduled.
    pub stop_at_ms: Option<i64>,
    /// The remote host, if the serve runs over SSH.
    pub remote_host: &'a str,
    /// The SSH port, if non-default.
    pub ssh_port: &'a str,
}

impl<'a> ServeTask<'a> {
    /// The session id used by the stop command.
    #[must_use]
    pub const fn target_id(&self) -> &'a str {
        if self.session_id.is_empty() {
            self.id
        } else {
            self.session_id
        }
    }
}

/// A serve selected for termination at its window end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopTarget<'a> {
    /// Session to kill.
    pub session_id: &'a str,
    /// Remote host, empty for a local serve.
    pub remote_host: &'a str,
    /// SSH port, empty when the default is used.
    pub ssh_port: &'a str,
}

/// Statuses that mean the serve has already ended.
const TERMINAL_SERVE_STATUSES: [&str; 4] = ["stopped", "ended", "killed", "crashed"];

/// Whether a status is already terminal (case-insensitive).
#[must_use]
pub fn serve_status_is_terminal(status: &str) -> bool {
    TERMINAL_SERVE_STATUSES
        .iter()
        .any(|terminal| status.eq_ignore_ascii_case(terminal))
}

/// Select every live serve whose scheduled window has ended.
///
/// A task qualifies when it has a numeric window-end not in the future, is not
/// already in a terminal status and has an id to stop. The order follows the
/// task slice, so the decision is deterministic.
#[must_use]
pub fn serves_to_stop<'a>(tasks: &'a [ServeTask<'a>], now_ms: i64) -> Vec<StopTarget<'a>> {
    tasks
        .iter()
        .filter(|task| {
            let Some(stop_at) = task.stop_at_ms else {
                return false;
            };
            stop_at <= now_ms
                && !serve_status_is_terminal(task.status)
                && !task.target_id().is_empty()
        })
        .map(|task| StopTarget {
            session_id: task.target_id(),
            remote_host: task.remote_host,
            ssh_port: task.ssh_port,
        })
        .collect()
}

/// Whether a stop command actually terminated the session.
///
/// A tmux session that is already gone is also a successful stop: a non-zero
/// exit code carrying "no server", "can't find session" or "session not found"
/// means the end state (no live session) has been reached.
#[must_use]
pub fn stop_succeeded(exit_code: Option<i32>, stderr: &str) -> bool {
    match exit_code {
        None | Some(0) => true,
        Some(_) => {
            let lower = stderr.to_ascii_lowercase();
            lower.contains("no server")
                || lower.contains("can't find session")
                || lower.contains("session not found")
        }
    }
}

/// Persist a stopped state for each successfully stopped session.
///
/// Only the ids that were actually stopped are mutated; a failed stop keeps
/// its original status and window-end so a later tick retries it.
pub fn apply_stop_results(tasks: &mut [ServeTask<'_>], stopped_ids: &[&str]) {
    for task in tasks {
        if stopped_ids.contains(&task.target_id()) {
            task.status = "stopped";
            task.stop_at_ms = None;
        }
    }
}
