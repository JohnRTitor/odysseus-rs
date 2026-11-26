//! Pure Cookbook / HW-Fit policy decisions, ported from `routes/_validators.py`,
//! `routes/cookbook_routes.py`, `routes/hwfit_routes.py`,
//! `services/hwfit/hardware.py`, `services/hwfit/fit.py` and
//! `services/hwfit/models.py`.
//!
//! This module performs no IO, spawns nothing, reads no clock and makes no
//! network calls. Callers pass in the text/output/roles they observed and apply
//! the returned decisions. In particular:
//!
//! * A [`RemoteHost`] and an [`SshPort`] can only be obtained from the
//!   validating constructors, and every command-building entry point takes
//!   those validated types. The ordered [`PlanStep`] trace makes
//!   "validated *before* construction" observable, so a regression that builds
//!   a command first cannot pass the tests.
//! * `plan_hwfit_probe` requires an [`AdminAuthorized`] token that only
//!   [`require_admin`] can issue. An admin-only HW-Fit gate is mandatory, not
//!   an optional flag: without it the route would shell out over SSH for any
//!   authenticated caller.
//! * The bandwidth, core-count and quantization constants are reproduced
//!   exactly from the Python implementation; the accompanying tests pin every
//!   entry so a silent constant change fails.

#![deny(missing_docs)]

use std::{collections::BTreeMap, error::Error, fmt};

// ─── Remote target validation (T1900, T1916) ─────────────────────────────────

/// Why a remote host/port value was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetError {
    /// The host is not a plain `host` or `user@host`.
    InvalidRemoteHost,
    /// The port is not a decimal number in `1..=65535`.
    InvalidSshPort,
    /// A port was supplied without a host, which OpenSSH cannot target.
    PortRequiresHost,
}

impl TargetError {
    /// A stable, secret-free explanation of the refusal.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::InvalidRemoteHost => {
                "Invalid remote_host — must be host or user@host, no SSH option syntax"
            }
            Self::InvalidSshPort => "Invalid ssh_port",
            Self::PortRequiresHost => "ssh_port requires host",
        }
    }
}

impl fmt::Display for TargetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl Error for TargetError {}

/// A host that passed the strict Cookbook host grammar.
///
/// The tuple field is private: the only public way to build one is
/// [`validate_remote_host`]. Callers cannot interpolate an unchecked string
/// into a command because the command builders below require this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHost(String);

/// A port that passed the `1..=65535` bound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SshPort(u16);

fn valid_label(label: &str) -> bool {
    let mut chars = label.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// Validate a remote host exactly as Cookbook's route validator does.
///
/// An empty value means "no remote host" and is accepted as `None`. Anything
/// else must match `host` or `user@host` where both parts begin with an ASCII
/// alphanumeric and contain only ASCII alphanumerics, `.`, `_` or `-`. This
/// rejects shell metacharacters, whitespace, backticks, `$(`, `;`, newlines and
/// SSH option syntax (e.g. `-oProxyCommand=...`) before a command can exist.
///
/// Unlike Python's `$`-anchored regex this also rejects a trailing newline:
/// Python's `$` matches just before a final `\n`, which is unsafe for a value
/// later interpolated into a shell command.
///
/// # Errors
///
/// Returns [`TargetError::InvalidRemoteHost`] when the value is not a plain
/// host or `user@host`.
pub fn validate_remote_host(input: &str) -> Result<Option<RemoteHost>, TargetError> {
    if input.is_empty() {
        return Ok(None);
    }
    let (user, host) = match input.split_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, input),
    };
    if let Some(user) = user
        && !valid_label(user)
    {
        return Err(TargetError::InvalidRemoteHost);
    }
    if !valid_label(host) {
        return Err(TargetError::InvalidRemoteHost);
    }
    Ok(Some(RemoteHost(input.to_owned())))
}

impl RemoteHost {
    /// The validated text, including an optional `user@` prefix.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The host part OpenSSH and `known_hosts` key on (no username).
    #[must_use]
    pub fn host_name(&self) -> &str {
        match self.0.rsplit_once('@') {
            Some((_, host)) => host,
            None => &self.0,
        }
    }
}

/// Validate an SSH port: empty means unset, otherwise 1-5 ASCII digits whose
/// value is in `1..=65535`.
///
/// # Errors
///
/// Returns [`TargetError::InvalidSshPort`] for non-digits, more than five
/// digits, `0` or anything above `65535`.
pub fn validate_ssh_port(input: &str) -> Result<Option<SshPort>, TargetError> {
    if input.is_empty() {
        return Ok(None);
    }
    if input.len() > 5 || !input.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TargetError::InvalidSshPort);
    }
    let mut value = 0_u32;
    for byte in input.bytes() {
        value = value * 10 + u32::from(byte - b'0');
    }
    if value == 0 {
        return Err(TargetError::InvalidSshPort);
    }
    let Ok(port) = u16::try_from(value) else {
        return Err(TargetError::InvalidSshPort);
    };
    Ok(Some(SshPort(port)))
}

impl SshPort {
    /// The numeric port.
    #[must_use]
    pub const fn number(self) -> u16 {
        self.0
    }

    /// The canonical decimal text (leading zeroes removed).
    #[must_use]
    pub fn text(self) -> String {
        self.0.to_string()
    }

    /// Whether this is the OpenSSH default port, which needs no bracket form.
    #[must_use]
    pub const fn is_default(self) -> bool {
        self.0 == 22
    }
}

/// POSIX single-quote a value for interpolation into a remote shell command.
///
/// This mirrors Python's `shlex.quote`: safe characters pass through, anything
/// else is wrapped in single quotes with embedded quotes written as `'\"'\"'`.
#[must_use]
pub fn shell_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    if value.bytes().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
            )
    }) {
        return value.to_owned();
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\"'\"'");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// The `known_hosts` targets for a validated Cookbook host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownHostsTargets {
    /// Targets in removal order: the port-specific form precedes the bare host.
    pub targets: Vec<String>,
    /// The bare host name used as the final `ssh-keyscan` argument.
    pub host_name: String,
}

impl KnownHostsTargets {
    /// Build the `known_hosts` removal/scan targets from validated inputs.
    #[must_use]
    pub fn for_target(host: &RemoteHost, port: Option<SshPort>) -> Self {
        let name = host.host_name().to_owned();
        let mut targets = Vec::with_capacity(2);
        if let Some(port) = port
            && !port.is_default()
        {
            targets.push(format!("[{name}]:{}", port.number()));
        }
        targets.push(name.clone());
        Self {
            targets,
            host_name: name,
        }
    }
}

/// The `ssh-keygen` argv used to create the Cookbook key.
///
/// The empty passphrase is a separate empty argument passed with `-N`; no
/// secret is ever placed in argv.
#[must_use]
pub fn ssh_keygen_args(key_path: &str) -> Vec<String> {
    vec![
        "-t".to_owned(),
        "ed25519".to_owned(),
        "-N".to_owned(),
        String::new(),
        "-C".to_owned(),
        "odysseus-cookbook".to_owned(),
        "-f".to_owned(),
        key_path.to_owned(),
    ]
}

/// The `ssh-keyscan` argv used to refresh a changed `known_hosts` entry.
#[must_use]
pub fn ssh_keyscan_args(targets: &KnownHostsTargets, port: Option<SshPort>) -> Vec<String> {
    let mut args = vec![
        "-H".to_owned(),
        "-t".to_owned(),
        "ed25519,ecdsa,rsa".to_owned(),
    ];
    if let Some(port) = port
        && !port.is_default()
    {
        args.push("-p".to_owned());
        args.push(port.text());
    }
    args.push(targets.host_name.clone());
    args
}

/// Whether OpenSSH stderr reports a changed host key.
#[must_use]
pub fn ssh_host_key_changed(stderr: &str) -> bool {
    stderr.contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || (stderr.contains("Host key verification failed") && stderr.contains("Offending"))
}

// ─── Mandatory admin gate and ordered probe planning (T1910) ─────────────────

/// The caller of an HW-Fit probe route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallerRole {
    /// An authenticated administrator.
    Admin,
    /// A logged-in, non-administrator user.
    AuthenticatedUser,
    /// A caller with no authenticated session.
    Anonymous,
}

/// Refusal from the admin gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// The caller is not an administrator.
    Forbidden,
}

/// Proof that the admin gate was passed.
///
/// The field is private and the type is only issued by [`require_admin`].
/// Command-planning functions require this value, so shelling out over SSH
/// without an admin gate is not representable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdminAuthorized {
    _issued_by_gate: (),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("admin privileges required")
    }
}

impl Error for AuthError {}

/// Decide whether a caller may pass the HW-Fit admin gate.
///
/// # Errors
///
/// Returns [`AuthError::Forbidden`] for every non-admin role. There is no
/// "optional gate" mode: the only successful outcome is an actual admin.
pub fn require_admin(role: CallerRole) -> Result<AdminAuthorized, AuthError> {
    if role == CallerRole::Admin {
        Ok(AdminAuthorized {
            _issued_by_gate: (),
        })
    } else {
        Err(AuthError::Forbidden)
    }
}

/// One ordered decision taken while planning a remote probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStep {
    /// The admin gate admitted the caller.
    AdminGatePassed,
    /// The admin gate refused the caller; no further step ran.
    AdminGateRefused,
    /// The host string passed validation.
    HostAccepted,
    /// The host string failed validation; no command was built.
    HostRejected,
    /// The port string passed validation.
    PortAccepted,
    /// The port string failed validation; no command was built.
    PortRejected,
    /// A port was given with no host.
    PortRequiresHost,
    /// The target is the local machine; no host/port is interpolated.
    LocalTarget,
    /// The command text was assembled from validated values.
    CommandBuilt,
}

/// Why a probe plan was refused, together with the steps actually taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPlan {
    /// Ordered decisions, ending at the refusal.
    pub steps: Vec<PlanStep>,
    /// The reason for refusal.
    pub reason: HwfitError,
}

/// Why an HW-Fit probe was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwfitError {
    /// The caller failed the mandatory admin gate.
    Forbidden,
    /// The remote target failed validation.
    InvalidTarget(TargetError),
}

impl From<AuthError> for HwfitError {
    fn from(error: AuthError) -> Self {
        match error {
            AuthError::Forbidden => Self::Forbidden,
        }
    }
}

impl From<TargetError> for HwfitError {
    fn from(error: TargetError) -> Self {
        Self::InvalidTarget(error)
    }
}

impl fmt::Display for HwfitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Forbidden => f.write_str("admin privileges required"),
            Self::InvalidTarget(error) => f.write_str(error.message()),
        }
    }
}

impl Error for HwfitError {}

/// A probe command built only from validated host/port values and a quoted path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteProbe {
    /// The validated remote host, or `None` for a local probe.
    pub host: Option<RemoteHost>,
    /// The validated port, or `None` for the default/local path.
    pub port: Option<SshPort>,
    /// The command text, available only after validation succeeded.
    pub command: String,
    /// The ordered decisions, ending with [`PlanStep::CommandBuilt`].
    pub steps: Vec<PlanStep>,
    /// Whether this probe targets the local machine.
    pub local: bool,
}

/// An HW-Fit probe plan that carries proof of the admin gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HwfitProbePlan {
    /// Proof the caller passed the mandatory admin gate.
    pub authorization: AdminAuthorized,
    /// The validated target and its command.
    pub probe: RemoteProbe,
}

fn build_probe(
    host: &str,
    port: &str,
    path: &str,
    mut steps: Vec<PlanStep>,
) -> Result<RemoteProbe, RefusedPlan> {
    let host = match validate_remote_host(host) {
        Ok(Some(host)) => {
            steps.push(PlanStep::HostAccepted);
            Some(host)
        }
        Ok(None) => None,
        Err(reason) => {
            steps.push(PlanStep::HostRejected);
            return Err(RefusedPlan {
                steps,
                reason: HwfitError::InvalidTarget(reason),
            });
        }
    };
    let port = match validate_ssh_port(port) {
        Ok(Some(port)) => {
            if host.is_none() {
                steps.push(PlanStep::PortRequiresHost);
                return Err(RefusedPlan {
                    steps,
                    reason: HwfitError::InvalidTarget(TargetError::PortRequiresHost),
                });
            }
            steps.push(PlanStep::PortAccepted);
            Some(port)
        }
        Ok(None) => None,
        Err(reason) => {
            steps.push(PlanStep::PortRejected);
            return Err(RefusedPlan {
                steps,
                reason: HwfitError::InvalidTarget(reason),
            });
        }
    };
    let local = host.is_none();
    if local {
        steps.push(PlanStep::LocalTarget);
    }
    let command = format!(
        "test -d {} && printf found || printf missing",
        shell_quote(path)
    );
    steps.push(PlanStep::CommandBuilt);
    Ok(RemoteProbe {
        host,
        port,
        command,
        steps,
        local,
    })
}

/// Plan a Cookbook model-path probe from raw route inputs.
///
/// The host is validated, then the port, and only then is the command text
/// built. An invalid host therefore produces a refusal with no command.
///
/// # Errors
///
/// Returns [`RefusedPlan`] with the ordered steps when host/port validation
/// fails.
pub fn plan_model_probe(host: &str, port: &str, path: &str) -> Result<RemoteProbe, RefusedPlan> {
    build_probe(host, port, path, Vec::new())
}

/// Plan an HW-Fit probe, passing the mandatory admin gate first.
///
/// A non-admin is refused before any host or port is even examined; the trace
/// proves it. Shelling out over SSH without this gate is not representable
/// because a successful plan carries [`AdminAuthorized`].
///
/// # Errors
///
/// Returns [`RefusedPlan`] for a non-admin caller or an invalid remote target.
pub fn plan_hwfit_probe(
    role: CallerRole,
    host: &str,
    port: &str,
    path: &str,
) -> Result<HwfitProbePlan, RefusedPlan> {
    let mut steps = Vec::with_capacity(6);
    let authorization = match require_admin(role) {
        Ok(authorization) => {
            steps.push(PlanStep::AdminGatePassed);
            authorization
        }
        Err(error) => {
            steps.push(PlanStep::AdminGateRefused);
            return Err(RefusedPlan {
                steps,
                reason: HwfitError::from(error),
            });
        }
    };
    let probe = build_probe(host, port, path, steps)?;
    Ok(HwfitProbePlan {
        authorization,
        probe,
    })
}

// ─── GPU inventory parsing (T1904) ──────────────────────────────────────────

/// Backend labels understood by the ranking code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    /// NVIDIA CUDA.
    Cuda,
    /// AMD `ROCm` / HIP.
    Rocm,
    /// Apple Metal.
    Metal,
    /// Mesa Vulkan (AMD cards without `ROCm` tooling).
    Vulkan,
    /// x86 CPU.
    #[default]
    CpuX86,
    /// ARM CPU.
    CpuArm,
}

impl Backend {
    /// Parse a backend label; unknown labels fall back to `cpu_x86`.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "cuda" => Self::Cuda,
            "rocm" => Self::Rocm,
            "metal" => Self::Metal,
            "vulkan" => Self::Vulkan,
            "cpu_arm" => Self::CpuArm,
            _ => Self::CpuX86,
        }
    }

    /// The canonical label used as a key in the fallback table.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cuda => "cuda",
            Self::Rocm => "rocm",
            Self::Metal => "metal",
            Self::Vulkan => "vulkan",
            Self::CpuX86 => "cpu_x86",
            Self::CpuArm => "cpu_arm",
        }
    }
}

/// AMD ISA family, used to steer vLLM (CDNA) versus GGUF (RDNA/GCN).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GpuFamily {
    /// Consumer Radeon RDNA cards.
    Rdna,
    /// Datacenter Instinct CDNA cards.
    Cdna,
    /// Older GCN/Vega cards.
    Gcn,
    /// Empty or unrecognised: callers must treat this conservatively.
    #[default]
    Unknown,
}

/// One detected GPU.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuDevice {
    /// The device index (CUDA/DRM ordinal).
    pub index: usize,
    /// The reported GPU name.
    pub name: String,
    /// VRAM in GiB.
    pub vram_gb: f64,
}

/// A homogeneous pool of identical GPUs; vLLM can only tensor-parallel within one.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuGroup {
    /// The shared GPU name.
    pub name: String,
    /// Per-GPU VRAM in GiB.
    pub vram_each: f64,
    /// Number of devices in the pool.
    pub count: usize,
    /// The device indices in this pool.
    pub indices: Vec<usize>,
    /// Total VRAM of the pool in GiB.
    pub vram_total: f64,
}

/// A complete detected GPU inventory.
#[derive(Debug, Clone, PartialEq)]
pub struct GpuInventory {
    /// Name of the first GPU.
    pub gpu_name: String,
    /// Total VRAM in GiB.
    pub gpu_vram_gb: f64,
    /// Number of GPUs.
    pub gpu_count: usize,
    /// Per-device details.
    pub gpus: Vec<GpuDevice>,
    /// Homogeneous pools, largest first.
    pub groups: Vec<GpuGroup>,
    /// Whether all devices form a single pool.
    pub homogeneous: bool,
    /// Runtime backend.
    pub backend: Backend,
    /// Whether VRAM is shared with system memory.
    pub unified_memory: bool,
    /// The AMD ISA string, when known.
    pub gpu_arch: String,
    /// The AMD ISA family.
    pub gpu_family: GpuFamily,
}

/// The outcome of parsing `nvidia-smi --query-gpu` text.
#[derive(Debug, Clone, PartialEq)]
pub enum GpuDetection {
    /// `nvidia-smi` reported a driver/library error.
    DriverError(String),
    /// Discrete GPUs were parsed from the CSV rows.
    Discrete(GpuInventory),
    /// Unified-memory CUDA devices backed by system RAM.
    Unified(GpuInventory),
    /// No usable GPU row was found.
    NoGpu,
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round_ties_even() / 10.0
}

fn rounded_bytes(value: f64) -> u64 {
    let rounded = value.round_ties_even();
    if rounded <= 0.0 || rounded.is_nan() {
        return 0;
    }
    // VRAM values are small, non-negative GiB counts, so this is exact.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded VRAM in GiB is a small non-negative integer"
    )]
    let result = rounded as u64;
    result
}

/// Group identical GPUs by `(name, rounded VRAM)`, largest pool first.
#[must_use]
pub fn group_gpus(gpus: &[GpuDevice]) -> Vec<GpuGroup> {
    let mut groups: Vec<GpuGroup> = Vec::new();
    for gpu in gpus {
        let vram_key = rounded_bytes(gpu.vram_gb);
        let Some(existing) = groups
            .iter_mut()
            .find(|group| group.name == gpu.name && rounded_bytes(group.vram_each) == vram_key)
        else {
            groups.push(GpuGroup {
                name: gpu.name.clone(),
                vram_each: round1(gpu.vram_gb),
                count: 1,
                indices: vec![gpu.index],
                vram_total: 0.0,
            });
            continue;
        };
        existing.count += 1;
        existing.indices.push(gpu.index);
    }
    for group in &mut groups {
        group.vram_total =
            round1(group.vram_each * f64::from(u32::try_from(group.count).unwrap_or(u32::MAX)));
    }
    groups.sort_by(|left, right| {
        right
            .vram_total
            .partial_cmp(&left.vram_total)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    groups
}

fn inventory(gpus: Vec<GpuDevice>, backend: Backend, unified_memory: bool) -> GpuInventory {
    let total: f64 = gpus.iter().map(|gpu| gpu.vram_gb).sum();
    let groups = group_gpus(&gpus);
    let homogeneous = groups.len() <= 1;
    let gpu_name = gpus
        .first()
        .map_or_else(String::new, |gpu| gpu.name.clone());
    GpuInventory {
        gpu_name,
        gpu_vram_gb: round1(total),
        gpu_count: gpus.len(),
        gpus,
        groups,
        homogeneous,
        backend,
        unified_memory,
        gpu_arch: String::new(),
        gpu_family: GpuFamily::Unknown,
    }
}

/// Parse the CSV output of `nvidia-smi --query-gpu=memory.total,name`.
///
/// `ram_gb` is supplied by the caller for unified-memory parts that report
/// `[N/A]` instead of a VRAM number; this function never reads system memory.
#[must_use]
pub fn parse_nvidia_smi(output: &str, ram_gb: f64) -> GpuDetection {
    let lowered = output.to_ascii_lowercase();
    let driver_error = lowered.contains("nvml")
        || lowered.contains("driver/library version mismatch")
        || lowered.contains("couldn't communicate")
        || lowered.contains("no devices were found")
        || lowered.contains("failed to initialize");
    if driver_error {
        let first_line = output.trim().lines().next().unwrap_or_default();
        let detail: String = first_line.chars().take(140).collect();
        return GpuDetection::DriverError(if detail.is_empty() {
            "NVIDIA driver error".to_owned()
        } else {
            detail
        });
    }

    let mut discrete = Vec::new();
    let mut unified = Vec::new();
    for (index, line) in output.trim().lines().enumerate() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 2 {
            continue;
        }
        if let Ok(vram_mb) = parts[0].parse::<f64>() {
            discrete.push(GpuDevice {
                index,
                name: parts[1].to_owned(),
                vram_gb: vram_mb / 1024.0,
            });
        } else if !parts[1].is_empty() {
            unified.push(GpuDevice {
                index,
                name: parts[1].to_owned(),
                vram_gb: ram_gb,
            });
        }
    }
    if discrete.is_empty() {
        return if unified.is_empty() {
            GpuDetection::NoGpu
        } else {
            GpuDetection::Unified(inventory(unified, Backend::Cuda, true))
        };
    }
    GpuDetection::Discrete(inventory(discrete, Backend::Cuda, false))
}

/// The VRAM fields exposed by one AMD `/sys/class/drm` card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AmdCard {
    /// `mem_info_vram_total`, in bytes.
    pub vram_bytes: Option<u64>,
    /// `mem_info_vis_vram_total`, in bytes.
    pub vis_vram_bytes: Option<u64>,
    /// `mem_info_gtt_total`, in bytes.
    pub gtt_bytes: Option<u64>,
}

/// Classify an AMD ISA target such as `gfx1200` into `(gfx, family)`.
#[must_use]
pub fn classify_amd_gfx(gfx: &str) -> (String, GpuFamily) {
    let lowered = gfx.trim().to_ascii_lowercase();
    let Some(digits) = lowered.strip_prefix("gfx") else {
        return (String::new(), GpuFamily::Unknown);
    };
    let digit_count = digits.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 {
        return (String::new(), GpuFamily::Unknown);
    }
    let tail = &digits[digit_count..];
    let capture_end = if tail.is_empty() {
        digit_count
    } else if tail.len() == 1 && tail.bytes().all(|b| (b'a'..=b'f').contains(&b)) {
        digit_count + 1
    } else {
        return (String::new(), GpuFamily::Unknown);
    };
    let number = &digits[..capture_end];
    let prefix = &number[..2.min(number.len())];
    let family = if matches!(prefix, "10" | "11" | "12") {
        GpuFamily::Rdna
    } else if matches!(number, "908" | "90a") || matches!(prefix, "94" | "95") {
        GpuFamily::Cdna
    } else if number.starts_with('9') {
        GpuFamily::Gcn
    } else {
        GpuFamily::Unknown
    };
    (lowered, family)
}

fn first_gfx_target(rocminfo: &str) -> String {
    let bytes = rocminfo.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start..].starts_with(b"gfx") {
            continue;
        }
        let digit_start = start + 3;
        let digit_end = digit_start
            + bytes[digit_start..]
                .iter()
                .take_while(|byte| byte.is_ascii_digit())
                .count();
        if digit_end == digit_start {
            continue;
        }
        let mut end = digit_end;
        if let Some(byte) = bytes.get(end)
            && (b'a'..=b'f').contains(byte)
        {
            end += 1;
        }
        return String::from_utf8_lossy(&bytes[start..end]).into_owned();
    }
    String::new()
}

/// Build an AMD inventory from DRM card VRAM fields and `rocminfo` text.
///
/// A card is counted when either VRAM field is positive, falling back to GTT.
/// `is_apu` is true when visible VRAM is at least as large as dedicated VRAM.
#[must_use]
pub fn parse_amd_cards(
    cards: &[AmdCard],
    rocminfo: &str,
    has_rocminfo: bool,
    has_vulkaninfo: bool,
) -> Option<GpuInventory> {
    let mut detected = Vec::new();
    let mut is_apu = false;
    for (index, card) in cards.iter().enumerate() {
        let vram = card.vram_bytes.unwrap_or(0);
        let vis = card.vis_vram_bytes.unwrap_or(0);
        let gtt = card.gtt_bytes.unwrap_or(0);
        let mut usable = vram.max(vis);
        if usable == 0 {
            usable = gtt;
        }
        if vis >= vram && vis > 0 {
            is_apu = true;
        }
        if usable == 0 {
            continue;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "GPU VRAM byte counts are far below the 53-bit f64 mantissa limit"
        )]
        let vram_gb = usable as f64 / (1024.0 * 1024.0 * 1024.0);
        detected.push(GpuDevice {
            index,
            name: format!("AMD GPU (card{index})"),
            vram_gb,
        });
    }
    if detected.is_empty() {
        return None;
    }
    let backend = if has_rocminfo || !has_vulkaninfo {
        Backend::Rocm
    } else {
        Backend::Vulkan
    };
    let arch = first_gfx_target(rocminfo);
    let (_, family) = classify_amd_gfx(&arch);
    let mut result = inventory(detected, backend, is_apu);
    result.gpu_arch = arch;
    result.gpu_family = family;
    Some(result)
}

// ─── Cookbook state transition decisions (T1905) ─────────────────────────────

/// The `env` portion of Cookbook state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EnvState {
    /// Saved server profiles.
    pub servers: Vec<String>,
    /// Encrypted-at-rest Hugging Face token, when present.
    pub hf_token: Option<String>,
    /// `hostPlatform`, a client-only field that must not be stored.
    pub host_platform: Option<String>,
}

/// A Cookbook task record, limited to fields the merge decision reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRecord {
    /// Stable browser task id.
    pub session_id: String,
    /// Task type, e.g. `download`.
    pub task_type: String,
    /// Current status.
    pub status: String,
    /// Captured command output.
    pub output: String,
    /// Last-write timestamp in milliseconds.
    pub ts: u64,
}

/// A document in the shape of `cookbook_state.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CookbookState {
    /// The `env` object, when present.
    pub env: Option<EnvState>,
    /// The task list.
    pub tasks: Vec<TaskRecord>,
    /// Explicit cross-device task removals, keyed by session id.
    pub removed_tasks: BTreeMap<String, u64>,
}

/// Whether the caller needs to perform an atomic write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageAction {
    /// Persist the merged document with an atomic replace.
    Write,
    /// The merged document equals what is already on disk.
    SkipUnchanged,
}

/// Result of applying Cookbook's state POST guards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateMerge {
    /// The document to persist.
    pub state: CookbookState,
    /// Number of recent on-disk tasks rescued from a stale browser POST.
    pub preserved: usize,
    /// Whether an atomic write is needed.
    pub action: StorageAction,
}

fn count_occurrences(haystack: &str, needle: &str) -> usize {
    haystack.match_indices(needle).count()
}

fn last_shard_pair(output: &str) -> Option<(u64, u64)> {
    let mut found = None;
    let mut rest = output;
    while let Some(at) = rest.find("model-") {
        rest = &rest[at + "model-".len()..];
        let n_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if n_digits == 0 {
            continue;
        }
        let Ok(n) = rest[..n_digits].parse::<u64>() else {
            continue;
        };
        let after_n = &rest[n_digits..];
        let Some(after_of) = after_n.strip_prefix("-of-") else {
            continue;
        };
        let total_digits = after_of.bytes().take_while(u8::is_ascii_digit).count();
        if total_digits == 0 {
            continue;
        }
        let Ok(total) = after_of[..total_digits].parse::<u64>() else {
            continue;
        };
        if !after_of[total_digits..].starts_with(".safetensors") {
            continue;
        }
        found = Some((n, total));
        rest = &after_of[total_digits..];
    }
    found
}

fn stale_done_download(task: &mut TaskRecord) {
    if task.task_type != "download" || task.status != "done" {
        return;
    }
    let output = task.output.as_str();
    if output.contains("DOWNLOAD_OK")
        || output.contains("DOWNLOAD_FAILED")
        || output.contains("/snapshots/")
    {
        return;
    }
    let stale = match last_shard_pair(output) {
        Some((n, total)) => n < total,
        None => {
            count_occurrences(output, "Downloading '")
                > count_occurrences(output, "Download complete")
        }
    };
    if stale {
        "running".clone_into(&mut task.status);
    }
}

/// Apply Cookbook's anti-wipe, removal, stale-download and race guards to an
/// incoming state document before it is atomically written.
///
/// `now_ms` is supplied by the caller; this function never reads a clock.
#[must_use]
pub fn merge_state_for_storage(
    incoming: CookbookState,
    disk: &CookbookState,
    now_ms: u64,
    race_window_ms: u64,
) -> StateMerge {
    let mut state = incoming;
    match (state.env.as_mut(), disk.env.as_ref()) {
        (None, Some(disk_env)) => state.env = Some(disk_env.clone()),
        (Some(incoming_env), Some(disk_env)) => {
            if incoming_env.servers.is_empty() {
                incoming_env.servers.clone_from(&disk_env.servers);
            }
            if incoming_env.hf_token.is_none() {
                incoming_env.hf_token.clone_from(&disk_env.hf_token);
            }
        }
        (Some(_) | None, None) => {}
    }

    let mut removed = disk.removed_tasks.clone();
    for (id, ts) in &state.removed_tasks {
        removed.insert(id.clone(), *ts);
    }
    state.removed_tasks = removed;
    state
        .tasks
        .retain(|task| !state.removed_tasks.contains_key(&task.session_id));
    for task in &mut state.tasks {
        stale_done_download(task);
    }

    let incoming_ids: std::collections::BTreeSet<&str> = state
        .tasks
        .iter()
        .map(|task| task.session_id.as_str())
        .collect();
    let mut preserved = Vec::new();
    for task in &disk.tasks {
        if task.session_id.is_empty()
            || incoming_ids.contains(task.session_id.as_str())
            || state.removed_tasks.contains_key(&task.session_id)
        {
            continue;
        }
        if now_ms.saturating_sub(task.ts) <= race_window_ms {
            preserved.push(task.clone());
        }
    }
    let preserved_count = preserved.len();
    state.tasks.extend(preserved);

    StateMerge {
        action: if &state == disk {
            StorageAction::SkipUnchanged
        } else {
            StorageAction::Write
        },
        state,
        preserved: preserved_count,
    }
}

/// Mask a stored secret the way the Cookbook state GET route does.
#[must_use]
pub fn mask_secret(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    if value.chars().count() <= 8 {
        return "stored".to_owned();
    }
    let chars: Vec<char> = value.chars().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    let prefix: String = chars[..4].iter().collect();
    format!("{prefix}...{suffix}")
}

/// Browser-facing state: it has no field that can carry a raw token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientState {
    /// Saved server profiles.
    pub servers: Vec<String>,
    /// Tasks with `hf_token` payloads stripped.
    pub tasks: Vec<TaskRecord>,
    /// Whether a token is configured.
    pub hf_token_configured: bool,
    /// The masked token, for display only.
    pub hf_token_masked: String,
    /// `windows` on Windows, empty elsewhere.
    pub host_platform: &'static str,
}

/// Build the masked browser view of a state document.
///
/// The decrypted token is accepted only long enough to answer the two
/// boolean/display questions; it is never copied into the returned value.
#[must_use]
pub fn client_view(
    state: &CookbookState,
    decrypted_token: Option<&str>,
    is_windows: bool,
) -> ClientState {
    ClientState {
        servers: state
            .env
            .as_ref()
            .map_or_else(Vec::new, |env| env.servers.clone()),
        tasks: state.tasks.clone(),
        hf_token_configured: decrypted_token.is_some_and(|token| !token.is_empty()),
        hf_token_masked: decrypted_token.map_or_else(String::new, mask_secret),
        host_platform: if is_windows { "windows" } else { "" },
    }
}

// ─── Model fit tables and ranking (T1911) ────────────────────────────────────

/// GPU memory bandwidth in GB/s, ordered by key length descending so the
/// longest (most specific) name wins a substring match.
pub const GPU_BANDWIDTH: &[(&str, u16)] = &[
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
];

/// Apple Silicon unified-memory bandwidth for chips with a single published
/// tier, ordered by key length descending.
pub const APPLE_BANDWIDTH_FIXED: &[(&str, u16)] = &[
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
];

/// Apple Silicon variants with binned and full GPU-core configurations.
/// The lower value is used when the core count is unknown.
pub const APPLE_BANDWIDTH_BY_CORES: &[(&str, &[(u16, u16)])] = &[
    ("m3 max", &[(30, 300), (40, 400)]),
    ("m4 max", &[(32, 410), (40, 546)]),
    ("m5 max", &[(32, 460), (40, 614)]),
];

/// Conservative bandwidth stand-ins when no GPU name is known.
pub const FALLBACK_K: &[(&str, u16)] = &[
    ("cuda", 220),
    ("rocm", 180),
    ("metal", 150),
    ("cpu_x86", 70),
    ("cpu_arm", 90),
];

/// Bytes (not bits) per parameter for each quantization label.
pub const QUANT_BYTES_PER_PARAM: &[(&str, f64)] = &[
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
];

/// Relative generation-speed multiplier for each quantization.
pub const QUANT_SPEED_MULT: &[(&str, f64)] = &[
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
];

/// Quality penalty in score points for each quantization.
pub const QUANT_QUALITY_PENALTY: &[(&str, f64)] = &[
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
];

/// The GGUF quant hierarchy, best quality first.
pub const QUANT_HIERARCHY: &[&str] = &["Q8_0", "Q6_K", "Q5_K_M", "Q4_K_M", "Q3_K_M", "Q2_K"];

/// Weights applied to the quality, speed, fit and context sub-scores.
pub type UseCaseWeights = (f64, f64, f64, f64);

/// The four weights per use case.
pub const USE_CASE_WEIGHTS: &[(&str, UseCaseWeights)] = &[
    ("general", (0.45, 0.3, 0.15, 0.1)),
    ("coding", (0.5, 0.2, 0.15, 0.15)),
    ("reasoning", (0.55, 0.15, 0.15, 0.15)),
    ("chat", (0.4, 0.35, 0.15, 0.1)),
    ("multimodal", (0.5, 0.2, 0.15, 0.15)),
    ("embedding", (0.3, 0.4, 0.2, 0.1)),
    ("tts", (0.4, 0.35, 0.15, 0.1)),
    ("stt", (0.4, 0.35, 0.15, 0.1)),
];

/// Target tokens/second used to normalise the speed sub-score.
pub const SPEED_TARGET: &[(&str, u16)] = &[
    ("general", 40),
    ("coding", 40),
    ("multimodal", 40),
    ("chat", 40),
    ("reasoning", 25),
    ("embedding", 200),
    ("tts", 40),
    ("stt", 40),
];

/// Target context length used by the context sub-score.
pub const CONTEXT_TARGET: &[(&str, u32)] = &[
    ("general", 4096),
    ("chat", 4096),
    ("coding", 8192),
    ("reasoning", 8192),
    ("multimodal", 4096),
    ("embedding", 512),
    ("tts", 2048),
    ("stt", 2048),
];

/// A model use case, with the same names as the Python route accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UseCase {
    /// Default scan.
    #[default]
    General,
    /// Code generation.
    Coding,
    /// Reasoning / chain of thought.
    Reasoning,
    /// Chat and instruction following.
    Chat,
    /// Vision and multimodal models.
    Multimodal,
    /// Embeddings.
    Embedding,
    /// Text to speech.
    Tts,
    /// Speech to text.
    Stt,
}

impl UseCase {
    /// Parse a use-case name; unknown names fall back to `general`.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        match text.trim().to_ascii_lowercase().as_str() {
            "coding" => Self::Coding,
            "reasoning" => Self::Reasoning,
            "chat" => Self::Chat,
            "multimodal" => Self::Multimodal,
            "embedding" => Self::Embedding,
            "tts" => Self::Tts,
            "stt" => Self::Stt,
            _ => Self::General,
        }
    }

    /// The Python table key.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Coding => "coding",
            Self::Reasoning => "reasoning",
            Self::Chat => "chat",
            Self::Multimodal => "multimodal",
            Self::Embedding => "embedding",
            Self::Tts => "tts",
            Self::Stt => "stt",
        }
    }
}

fn table_lookup<T: Copy>(table: &[(&str, T)], key: &str, default: T) -> T {
    table
        .iter()
        .find(|(name, _)| *name == key)
        .map_or(default, |(_, value)| *value)
}

/// Look up bytes per parameter, defaulting to `0.5` for unknown labels.
#[must_use]
pub fn quant_bytes_per_param(quant: &str) -> f64 {
    table_lookup(QUANT_BYTES_PER_PARAM, quant, 0.5)
}

/// Look up the speed multiplier, defaulting to `1.0` for unknown labels.
#[must_use]
pub fn quant_speed_multiplier(quant: &str) -> f64 {
    table_lookup(QUANT_SPEED_MULT, quant, 1.0)
}

/// Look up the quality penalty, defaulting to `0.0` for unknown labels.
#[must_use]
pub fn quant_quality_penalty(quant: &str) -> f64 {
    table_lookup(QUANT_QUALITY_PENALTY, quant, 0.0)
}

/// Apple-specific bandwidth lookup, requiring an `apple` GPU name.
#[must_use]
pub fn lookup_apple_bandwidth(gpu_name: &str, gpu_cores: Option<u32>) -> Option<u16> {
    let lowered = gpu_name.to_ascii_lowercase();
    if !lowered.contains("apple") {
        return None;
    }
    for (name, tiers) in APPLE_BANDWIDTH_BY_CORES {
        if !lowered.contains(name) {
            continue;
        }
        if let Some(cores) = gpu_cores
            && let Some((_, bandwidth)) = tiers.iter().find(|(count, _)| u32::from(*count) == cores)
        {
            return Some(*bandwidth);
        }
        return tiers.iter().map(|(_, bandwidth)| *bandwidth).min();
    }
    for (name, bandwidth) in APPLE_BANDWIDTH_FIXED {
        if lowered.contains(name) {
            return Some(*bandwidth);
        }
    }
    None
}

/// Bandwidth in GB/s for a GPU name, or `None` when the name is unknown.
#[must_use]
pub fn lookup_bandwidth(gpu_name: &str, gpu_cores: Option<u32>) -> Option<u16> {
    if let Some(bandwidth) = lookup_apple_bandwidth(gpu_name, gpu_cores) {
        return Some(bandwidth);
    }
    let lowered = gpu_name.to_ascii_lowercase();
    for (name, bandwidth) in GPU_BANDWIDTH {
        if lowered.contains(name) {
            return Some(*bandwidth);
        }
    }
    None
}

/// The observed hardware fields the speed estimator reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SystemSpec {
    /// Raw backend label from detection or manual simulation.
    pub backend: String,
    /// Raw CPU architecture alias.
    pub cpu_arch: String,
    /// Raw CPU brand string.
    pub cpu_name: String,
    /// Raw GPU name.
    pub gpu_name: String,
    /// GPU core count, when detection supplied one.
    pub gpu_cores: Option<u32>,
}

/// How a model is placed for a serve run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunMode {
    /// All active weights fit in VRAM.
    Gpu,
    /// Part of the weights spill to system RAM.
    CpuOffload,
    /// The whole run is on the CPU.
    CpuOnly,
}

impl RunMode {
    /// The Python string used for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::CpuOffload => "cpu_offload",
            Self::CpuOnly => "cpu_only",
        }
    }
}

/// Normalise an observed system to the CPU backend used for fallback speed.
#[must_use]
pub fn canonical_cpu_backend(system: &SystemSpec) -> Backend {
    let backend = system.backend.trim().to_ascii_lowercase();
    let cpu_arch = system.cpu_arch.trim().to_ascii_lowercase();
    let cpu_name = system.cpu_name.to_ascii_lowercase();
    let gpu_name = system.gpu_name.to_ascii_lowercase();
    if backend == "cpu_x86" || backend == "cpu_arm" {
        return Backend::parse(&backend);
    }
    if matches!(backend.as_str(), "x86_64" | "amd64" | "i386" | "i686") {
        return Backend::CpuX86;
    }
    if matches!(backend.as_str(), "arm64" | "aarch64") {
        return Backend::CpuArm;
    }
    if matches!(
        cpu_arch.as_str(),
        "x86_64" | "amd64" | "x86" | "i386" | "i686"
    ) {
        return Backend::CpuX86;
    }
    if matches!(cpu_arch.as_str(), "arm64" | "aarch64") {
        return Backend::CpuArm;
    }
    if matches!(backend.as_str(), "metal" | "mps" | "apple")
        || cpu_name.contains("apple")
        || gpu_name.contains("apple")
    {
        return Backend::CpuArm;
    }
    Backend::CpuX86
}

/// Estimate generated tokens/second.
///
/// GPU and offload modes use the tabulated bandwidth with a `0.55` efficiency
/// factor; offload blends GPU and CPU bandwidth harmonically by the fraction
/// of weights in system RAM. CPU-only modes use the conservative fallback
/// constant and the quant speed multiplier.
#[must_use]
pub fn estimate_speed(
    system: &SystemSpec,
    active_params_b: f64,
    quant: &str,
    mode: RunMode,
    is_moe: bool,
    offload_frac: f64,
) -> f64 {
    let moe_factor = if is_moe { 0.8 } else { 1.0 };
    let bandwidth = lookup_bandwidth(&system.gpu_name, system.gpu_cores);
    if let Some(bandwidth) = bandwidth
        && matches!(mode, RunMode::Gpu | RunMode::CpuOffload)
    {
        let model_gb = active_params_b * quant_bytes_per_param(quant);
        if model_gb <= 0.0 {
            return 0.0;
        }
        let efficiency = 0.55;
        if mode == RunMode::CpuOffload {
            const CPU_BANDWIDTH: f64 = 55.0;
            let fraction = offload_frac.clamp(0.0, 1.0);
            let fraction = if fraction <= 0.0 { 0.5 } else { fraction };
            let effective =
                1.0 / (fraction / CPU_BANDWIDTH + (1.0 - fraction) / f64::from(bandwidth));
            return (effective / model_gb) * efficiency * moe_factor;
        }
        return (f64::from(bandwidth) / model_gb) * efficiency * moe_factor;
    }
    let backend = if mode == RunMode::CpuOnly {
        canonical_cpu_backend(system)
    } else {
        Backend::parse(&system.backend)
    };
    let constant = table_lookup(FALLBACK_K, backend.as_str(), 70);
    if active_params_b <= 0.0 {
        return 0.0;
    }
    f64::from(constant) / active_params_b * quant_speed_multiplier(quant)
}

/// Fit sub-score: how comfortably a model fits the available budget.
#[must_use]
pub fn fit_score(required_gb: f64, available_gb: f64) -> f64 {
    if required_gb > available_gb || available_gb <= 0.0 {
        return 0.0;
    }
    let ratio = required_gb / available_gb;
    if ratio <= 0.5 {
        60.0 + (ratio / 0.5) * 40.0
    } else if ratio <= 0.8 {
        100.0
    } else if ratio <= 0.9 {
        70.0
    } else {
        50.0
    }
}

/// Speed sub-score, normalised against the use case's target tokens/second.
#[must_use]
pub fn speed_score(tokens_per_second: f64, use_case: UseCase) -> f64 {
    let target = table_lookup(SPEED_TARGET, use_case.as_str(), 40);
    (tokens_per_second / f64::from(target) * 100.0).clamp(0.0, 100.0)
}

/// Context sub-score for a candidate context length.
#[must_use]
pub fn context_score(context: u32, use_case: UseCase) -> f64 {
    let target = table_lookup(CONTEXT_TARGET, use_case.as_str(), 4096);
    if context >= target {
        100.0
    } else if context >= target / 2 {
        70.0
    } else {
        30.0
    }
}

/// Quality sub-score for a model name and quantization.
#[must_use]
pub fn quality_score(params_b: f64, name: &str, quant: &str, use_case: UseCase) -> f64 {
    let mut base = if params_b < 1.0 {
        30.0
    } else if params_b < 3.0 {
        45.0
    } else if params_b < 7.0 {
        60.0
    } else if params_b < 10.0 {
        75.0
    } else if params_b < 20.0 {
        82.0
    } else if params_b < 40.0 {
        89.0
    } else {
        95.0
    };
    let lowered = name.to_ascii_lowercase();
    if lowered.contains("qwen") || lowered.contains("llama") {
        base += 2.0;
    }
    if lowered.contains("deepseek") {
        base += 3.0;
    }
    if lowered.contains("mistral") || lowered.contains("mixtral") || lowered.contains("gemma") {
        base += 1.0;
    }
    if lowered.contains("qwen3.6") || lowered.contains("qwen3_6") {
        base += 9.0;
    } else if lowered.contains("qwen3.5") || lowered.contains("qwen3_5") {
        base += 8.0;
    } else if lowered.contains("qwen3-next") || lowered.contains("qwen3_next") {
        base += 6.0;
    } else if lowered.contains("qwen3") {
        base += 4.0;
    } else if lowered.contains("qwen2.5") || lowered.contains("qwen2_5") {
        base += 2.0;
    }
    base += quant_quality_penalty(quant);
    let model_use_case = infer_use_case(name);
    if model_use_case == UseCase::Coding && use_case == UseCase::Coding {
        base += 6.0;
    } else if model_use_case == UseCase::Coding
        && matches!(use_case, UseCase::General | UseCase::Chat)
    {
        base -= 10.0;
    }
    if model_use_case == UseCase::Reasoning && use_case == UseCase::Reasoning && params_b >= 13.0 {
        base += 5.0;
    } else if model_use_case == UseCase::Reasoning && use_case == UseCase::Chat {
        base -= 4.0;
    }
    if model_use_case == UseCase::Multimodal && use_case == UseCase::Multimodal {
        base += 6.0;
    }
    base.clamp(0.0, 100.0)
}

/// Infer a model's use case from its name, mirroring `infer_use_case`.
#[must_use]
pub fn infer_use_case(name: &str) -> UseCase {
    let lowered = name.to_ascii_lowercase();
    if ["embedding", "embed", "bge"]
        .iter()
        .any(|needle| lowered.contains(needle))
    {
        return UseCase::Embedding;
    }
    if [
        "tts",
        "text-to-speech",
        "speech-synthesis",
        "cosyvoice",
        "parler",
    ]
    .iter()
    .any(|needle| lowered.contains(needle))
    {
        return UseCase::Tts;
    }
    if ["stt", "speech-to-text", "whisper", "transcri", "asr"]
        .iter()
        .any(|needle| lowered.contains(needle))
    {
        return UseCase::Stt;
    }
    if lowered.contains("code") {
        return UseCase::Coding;
    }
    if ["vision", "multimodal", "vlm", "vl-"]
        .iter()
        .any(|needle| lowered.contains(needle))
    {
        return UseCase::Multimodal;
    }
    if ["reason", "chain-of-thought", "deepseek-r1"]
        .iter()
        .any(|needle| lowered.contains(needle))
    {
        return UseCase::Reasoning;
    }
    if lowered.contains("chat") || lowered.contains("instruction") {
        return UseCase::Chat;
    }
    UseCase::General
}

/// A scored model candidate, ready to be sorted into a ranked list.
#[derive(Debug, Clone, PartialEq)]
pub struct FitCandidate {
    /// Display name, used for deterministic tie-breaking.
    pub name: String,
    /// TOTAL parameter count in billions. Python's `_quality_score` uses
    /// `params_b(model)` (total), while only `_estimate_speed` uses the active
    /// count — using active here under-rates `MoE` models such as `DeepSeek-V3`
    /// (671B total, 37B active) and reorders the ranking (critic finding).
    pub total_params_b: f64,
    /// Active parameters per token (`MoE` aware).
    pub active_params_b: f64,
    /// The quantization label being evaluated.
    pub quant: String,
    /// Context length being evaluated.
    pub context: u32,
    /// Estimated memory requirement in GiB.
    pub required_gb: f64,
    /// Budget available to this run in GiB.
    pub available_gb: f64,
    /// Whether the model is a mixture of experts.
    pub is_moe: bool,
    /// The system this candidate is scored against.
    pub system: SystemSpec,
    /// How weights are placed.
    pub mode: RunMode,
    /// Fraction of weights in system RAM.
    pub offload_frac: f64,
}

/// A ranked result with its component sub-scores.
#[derive(Debug, Clone, PartialEq)]
pub struct FitResult {
    /// Candidate name.
    pub name: String,
    /// Composite score in `0..=100`.
    pub score: f64,
    /// Estimated tokens/second.
    pub speed_tps: f64,
    /// Quality sub-score.
    pub quality: f64,
    /// Speed sub-score.
    pub speed: f64,
    /// Fit sub-score.
    pub fit: f64,
    /// Context sub-score.
    pub context: f64,
}

impl FitResult {
    fn for_candidate(candidate: &FitCandidate, use_case: UseCase) -> Self {
        let speed_tps = estimate_speed(
            &candidate.system,
            candidate.active_params_b,
            &candidate.quant,
            candidate.mode,
            candidate.is_moe,
            candidate.offload_frac,
        );
        // Python's `_quality_score` selects the tier by TOTAL parameters;
        // only `_estimate_speed` above uses the active/MoE-aware count.
        let quality = quality_score(
            candidate.total_params_b,
            &candidate.name,
            &candidate.quant,
            use_case,
        );
        let speed = speed_score(speed_tps, use_case);
        let fit = fit_score(candidate.required_gb, candidate.available_gb);
        let context = context_score(candidate.context, use_case);
        let (wq, ws, wf, wc) =
            table_lookup(USE_CASE_WEIGHTS, use_case.as_str(), (0.45, 0.3, 0.15, 0.1));
        Self {
            name: candidate.name.clone(),
            score: quality * wq + speed * ws + fit * wf + context * wc,
            speed_tps,
            quality,
            speed,
            fit,
            context,
        }
    }
}

/// Rank candidates by composite score, then by name for stable ties.
#[must_use]
pub fn rank_candidates(candidates: &[FitCandidate], use_case: UseCase) -> Vec<FitResult> {
    let mut ranked: Vec<FitResult> = candidates
        .iter()
        .map(|candidate| FitResult::for_candidate(candidate, use_case))
        .collect();
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| left.name.cmp(&right.name))
    });
    ranked
}
