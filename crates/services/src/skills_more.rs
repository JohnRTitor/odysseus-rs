//! Remaining pure skill decisions: slash invocation, the nightly audit,
//! import URLs, built-in overrides, route order, mid-loop toolset unlocks and
//! the slash-command/autocomplete tables.
//!
//! Like [`crate::skill_policy`], this module does no IO: callers supply the
//! already-loaded skills, observed tool results and resolved addresses, and
//! apply the returned decisions. Nothing here reads a clock, opens a socket or
//! touches the filesystem.
//!
//! Two guarantees are structural. A nightly audit can only produce
//! [`NightlyFix`] values, none of which can delete a skill, and every fetch
//! needs a [`FetchAuthorization`] built from a validated, public IP snapshot.
//!
//! # Slash-command parity
//!
//! [`TOP_LEVEL_COMMANDS`] mirrors all 59 entries of Python's
//! `static/js/slashCommands.js:5754-6158`, including the twelve hidden easter
//! eggs. One Python field is deliberately absent: `noUserBubble` (on
//! `workspace`, `todo`, `event` and `search`) is a rendering instruction for
//! the chat transcript, not part of command resolution, help or autocomplete.
//! The UI layer owns bubble rendering; adding that flag here would make a
//! non-decision part of this crate's contract.

#![deny(missing_docs)]

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt::{Display, Formatter, Result as FmtResult},
    net::IpAddr,
};

use crate::skill_policy::{
    EXHAUSTED_CONFIDENCE, FinalDecision, FinalStatus, HostClass, ImportError as PolicyImportError,
    Necessity, Skill, assert_github_url, classify_host, index_visible, is_text_file, safe_relpath,
    search, visible_to_owner,
};

// ─── T1503 — skill-pinned invocation ─────────────────────────────────────────

/// Fixed preamble of a skill-pinned prompt, from `skills_routes.py`.
pub const INVOCATION_PREAMBLE: &str =
    "Apply the skill below to my request, following its Procedure / Pitfalls / Verification.";
/// Request text used when the user supplied nothing after the slash command.
pub const INVOCATION_EMPTY_REQUEST: &str = "(use the skill as appropriate)";

/// A ready-to-submit skill invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillInvocation {
    /// Canonical skill name, used both in the response and in usage accounting.
    pub name: String,
    /// The slash token shown in the response.
    pub command: String,
    /// The exact prompt the caller must send as the next agent turn.
    pub message: String,
}

/// Why an invocation was refused, or the prompt to submit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvocationDecision {
    /// No indexed, owner-visible skill carries the requested id.
    Unavailable,
    /// The skill is invokable but its `SKILL.md` could not be read.
    SourceUnavailable,
    /// A pinned prompt is ready.
    Ready(SkillInvocation),
}

/// Builds the exact fenced prompt used by `POST /api/skills/{skill_id}/invoke`.
#[must_use]
pub fn pinned_prompt(markdown: &str, request: &str) -> String {
    let request = request.trim();
    let request = if request.is_empty() {
        INVOCATION_EMPTY_REQUEST
    } else {
        request
    };
    format!(
        "{INVOCATION_PREAMBLE}\n\n--- BEGIN SKILL ---\n{markdown}\n--- END SKILL ---\n\nRequest: {request}"
    )
}

/// Decides whether a slash invocation may proceed and, if so, its prompt.
///
/// `skills` is the caller's full skill list; ownership and index visibility (the
/// same gates as `index_for`) are applied here so a draft or another user's
/// skill can never be invoked. `markdown` is the source the caller read for the
/// matched skill; supplying `None` models a read failure.
#[must_use]
pub fn invocation_decision(
    skills: &[Skill],
    owner: Option<&str>,
    platform: Option<&str>,
    active_toolsets: Option<&[String]>,
    markdown: Option<&str>,
    skill_id: &str,
    request: &str,
) -> InvocationDecision {
    let Some(skill) = skills.iter().find(|skill| {
        skill.name == skill_id
            && visible_to_owner(skill.owner.as_deref(), owner)
            && index_visible(skill, platform, active_toolsets)
    }) else {
        return InvocationDecision::Unavailable;
    };
    let Some(markdown) = markdown else {
        return InvocationDecision::SourceUnavailable;
    };
    InvocationDecision::Ready(SkillInvocation {
        name: skill.name.clone(),
        command: format!("/{}", skill.name),
        message: pinned_prompt(markdown, request),
    })
}

// ─── T1507 — nightly audit ───────────────────────────────────────────────────

/// Default batch size of the nightly rotation, from `run_scheduled_skill_audit`.
pub const NIGHTLY_DEFAULT_MAX: usize = 8;
/// A batch cap of zero still audits one skill: Python uses `max(1, max_skills)`.
pub const NIGHTLY_MIN_BATCH: usize = 1;
/// Confidence written when the full audit pipeline still fails.
pub const AUDIT_EXHAUSTED_CONFIDENCE: f64 = EXHAUSTED_CONFIDENCE;

/// One candidate for the nightly rotation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AuditedSkill<'a> {
    /// Skill slug used by the audit job.
    pub name: &'a str,
    /// Timestamp of the last audit; `None` sorts to the very front as `-1.0`.
    pub audited_at: Option<f64>,
}

/// Scope recorded in the shared audit job store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditScope {
    /// A manual "Audit all" run.
    Manual,
    /// The nightly rotation.
    Scheduled,
}

/// A bounded nightly batch, in the exact order the audit job must process it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NightlyBatch {
    /// Skill names, oldest audit first.
    pub names: Vec<String>,
    /// Number of skills selected.
    pub total: usize,
    /// Scope tag for the job status response.
    pub scope: AuditScope,
}

/// The pure scheduling decision for one nightly tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NightlyDecision {
    /// A run for this owner is already active; do not start another.
    AlreadyRunning,
    /// No worker model resolved; skip without touching any skill.
    NoWorkerModel,
    /// No named skills were available.
    Done,
    /// Start this batch.
    Start(NightlyBatch),
}

/// Decides which skills the nightly audit should process.
///
/// An already-running job and a missing worker model veto the run before any
/// skill is read. Otherwise candidates are sorted by `audited_at` ascending
/// (never-audited skills, represented by `None`, sort first) with a stable tie
/// order, then truncated to `max(1, max_skills)`.
#[must_use]
pub fn nightly_decision(
    running: bool,
    worker_available: bool,
    skills: &[AuditedSkill<'_>],
    max_skills: usize,
) -> NightlyDecision {
    if running {
        return NightlyDecision::AlreadyRunning;
    }
    if !worker_available {
        return NightlyDecision::NoWorkerModel;
    }
    let mut ordered = skills
        .iter()
        .filter(|skill| !skill.name.is_empty())
        .collect::<Vec<_>>();
    ordered.sort_by(|left, right| {
        left.audited_at
            .unwrap_or(-1.0)
            .total_cmp(&right.audited_at.unwrap_or(-1.0))
    });
    let names = ordered
        .into_iter()
        .take(max_skills.max(NIGHTLY_MIN_BATCH))
        .map(|skill| skill.name.to_owned())
        .collect::<Vec<_>>();
    if names.is_empty() {
        return NightlyDecision::Done;
    }
    let total = names.len();
    NightlyDecision::Start(NightlyBatch {
        names,
        total,
        scope: AuditScope::Scheduled,
    })
}

/// The only effects an automated audit may apply. Deletion is not a variant.
#[derive(Debug, Clone, PartialEq)]
pub enum NightlyFix {
    /// Persist a fixer/teacher rewrite, with the original name pinned.
    Rewrite {
        /// Skill whose document changes.
        name: String,
        /// Pinned markdown to write.
        markdown: String,
    },
    /// Write the confidence chosen by the audit pipeline.
    Confidence {
        /// Skill being updated.
        name: String,
        /// New confidence in `[0, 1]`.
        value: f64,
    },
    /// Write a publication status; only publish or draft exist.
    Status {
        /// Skill being updated.
        name: String,
        /// New status.
        status: FinalStatus,
    },
    /// Record an advisory necessity judgment.
    Necessity {
        /// Skill being updated.
        name: String,
        /// Whether the reviewer judged the skill worth keeping.
        necessary: bool,
        /// Names of skills this one duplicates.
        redundant_with: Vec<String>,
        /// Short reason.
        reason: String,
    },
}

/// Pins a rewritten document to the audited skill's name.
///
/// The Python fixer may edit frontmatter metadata but must never rename the
/// skill: a rename would move the directory and orphan the usage sidecar.
/// Returns `None` when the rewrite is not a parseable `SKILL.md`.
#[must_use]
pub fn pin_identity(name: &str, markdown: &str) -> Option<String> {
    let mut parsed = Skill::from_markdown(markdown).ok()?;
    name.clone_into(&mut parsed.name);
    Some(parsed.to_markdown())
}

/// Turns a completed audit into the fixes a nightly run may apply.
///
/// A failed pipeline becomes a draft at [`EXHAUSTED_CONFIDENCE`] — never a
/// deletion — and a rewrite is only emitted after [`pin_identity`] succeeded.
#[must_use]
pub fn nightly_fixes(
    name: &str,
    decision: FinalDecision,
    rewrite: Option<&str>,
    necessity: Option<&Necessity>,
) -> Vec<NightlyFix> {
    let mut fixes = Vec::new();
    if let Some(markdown) = rewrite
        && let Some(pinned) = pin_identity(name, markdown)
    {
        fixes.push(NightlyFix::Rewrite {
            name: name.to_owned(),
            markdown: pinned,
        });
    }
    fixes.push(NightlyFix::Confidence {
        name: name.to_owned(),
        value: decision.confidence,
    });
    fixes.push(NightlyFix::Status {
        name: name.to_owned(),
        status: decision.status,
    });
    if let Some(judgment) = necessity {
        fixes.push(NightlyFix::Necessity {
            name: name.to_owned(),
            necessary: judgment.necessary,
            redundant_with: judgment.redundant_with.clone(),
            reason: judgment.reason.clone(),
        });
    }
    fixes
}

// ─── T1508 — import URL / traversal decisions ────────────────────────────────

/// A refusal produced by the pure import checks in this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportUrlError {
    /// The caller supplied an empty URL.
    EmptyUrl,
    /// A scheme other than HTTP(S) was used explicitly.
    UnsupportedScheme(String),
    /// The host is not on the exact GitHub/skills.sh allowlist.
    HostNotAllowed(String),
    /// The URL carried userinfo, which would defeat the pinned authority.
    UserInfoNotAllowed,
    /// A skills.sh link did not redirect to an allowlisted GitHub host.
    SkillsShRedirectRequired(String),
    /// The GitHub URL did not contain owner/repo/ref/path in a known shape.
    InvalidGitHubUrl(String),
    /// A bundle path attempted traversal or was otherwise unusable.
    UnsafePath(String),
    /// A bundle file did not have an allowlisted suffix/name.
    SuffixNotAllowed(String),
    /// More than 64 files were supplied.
    TooManyFiles(usize),
    /// One file exceeded the 400 KB cap.
    FileTooLarge {
        /// Relative path of the offending file.
        path: String,
        /// Size in UTF-8 bytes.
        bytes: usize,
    },
    /// The bundle exceeded the 2 MB cap.
    BundleTooLarge(usize),
    /// No files were supplied.
    EmptyBundle,
    /// The bundle had no `SKILL.md` entry.
    MissingSkillMd,
    /// No resolved address was usable for a pinned connection.
    NoPublicAddress,
}

impl From<PolicyImportError> for ImportUrlError {
    fn from(error: PolicyImportError) -> Self {
        match error {
            PolicyImportError::HostNotAllowed(host) => Self::HostNotAllowed(host),
            PolicyImportError::UnsupportedScheme(scheme) => Self::UnsupportedScheme(scheme),
            PolicyImportError::UnsafePath(path) => Self::UnsafePath(path),
            PolicyImportError::SuffixNotAllowed(name) => Self::SuffixNotAllowed(name),
            PolicyImportError::TooManyFiles(count) => Self::TooManyFiles(count),
            PolicyImportError::FileTooLarge { path, bytes } => Self::FileTooLarge { path, bytes },
            PolicyImportError::BundleTooLarge(bytes) => Self::BundleTooLarge(bytes),
            PolicyImportError::EmptyBundle => Self::EmptyBundle,
        }
    }
}

impl Display for ImportUrlError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> FmtResult {
        match self {
            Self::EmptyUrl => formatter.write_str("URL is required"),
            Self::UnsupportedScheme(scheme) => {
                write!(formatter, "unsupported URL scheme: {scheme}")
            }
            Self::HostNotAllowed(host) => write!(formatter, "host not allowed: {host}"),
            Self::UserInfoNotAllowed => {
                formatter.write_str("userinfo is not allowed in import URLs")
            }
            Self::SkillsShRedirectRequired(url) => {
                write!(formatter, "skills.sh did not redirect to GitHub: {url}")
            }
            Self::InvalidGitHubUrl(url) => write!(formatter, "invalid GitHub URL: {url}"),
            Self::UnsafePath(path) => write!(formatter, "unsafe path: {path}"),
            Self::SuffixNotAllowed(name) => write!(formatter, "file type not allowed: {name}"),
            Self::TooManyFiles(count) => write!(formatter, "too many files: {count}"),
            Self::FileTooLarge { path, bytes } => {
                write!(formatter, "file too large: {path} ({bytes} bytes)")
            }
            Self::BundleTooLarge(bytes) => write!(formatter, "bundle too large: {bytes} bytes"),
            Self::EmptyBundle => formatter.write_str("empty bundle"),
            Self::MissingSkillMd => formatter.write_str("bundle has no SKILL.md"),
            Self::NoPublicAddress => {
                formatter.write_str("host did not resolve to a public address")
            }
        }
    }
}

impl Error for ImportUrlError {}

/// Owner/repo/ref/path extracted from a GitHub URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSource {
    /// Repository owner.
    pub owner: String,
    /// Repository name.
    pub repo: String,
    /// Branch or commit ref; web URLs without `tree`/`blob` default to `main`.
    pub ref_name: String,
    /// Path inside the repository, without a leading slash.
    pub path: String,
}

/// What the caller may do with an import URL before any network access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportSource {
    /// A GitHub URL that can be parsed and fetched directly.
    GitHub(ResolvedSource),
    /// A skills.sh entry point; its redirect target must be re-validated.
    AwaitingRedirect {
        /// The original URL, to fetch with a pinned connection.
        url: String,
    },
}

/// URL pieces needed for pinning, without any DNS or socket work.
#[derive(Debug, Clone, PartialEq, Eq)]
struct UrlParts {
    scheme: String,
    authority: String,
    host: String,
    path: String,
}

fn url_parts(url: &str) -> Result<UrlParts, ImportUrlError> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err(ImportUrlError::EmptyUrl);
    }
    let (scheme, rest) = match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
                return Err(ImportUrlError::UnsupportedScheme(scheme.to_owned()));
            }
            (scheme.to_ascii_lowercase(), rest)
        }
        None => ("https".to_owned(), trimmed),
    };
    let authority = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .trim();
    if authority.is_empty() {
        return Err(ImportUrlError::HostNotAllowed("unknown host".to_owned()));
    }
    if authority.contains('@') {
        return Err(ImportUrlError::UserInfoNotAllowed);
    }
    let host = authority_host(authority);
    if host.is_empty() {
        return Err(ImportUrlError::HostNotAllowed("unknown host".to_owned()));
    }
    let after_authority = &rest[authority.len()..];
    let path = after_authority
        .split(['?', '#'])
        .next()
        .unwrap_or_default()
        .to_owned();
    Ok(UrlParts {
        scheme,
        authority: authority.to_owned(),
        host: host.to_ascii_lowercase(),
        path,
    })
}

fn authority_host(authority: &str) -> &str {
    if let Some(stripped) = authority.strip_prefix('[')
        && let Some(end) = stripped.find(']')
    {
        return &stripped[..end];
    }
    authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host)
}

fn parse_github_source(url: &str) -> Result<ResolvedSource, ImportUrlError> {
    let parts = url_parts(url)?;
    let bits = parts
        .path
        .split('/')
        .filter(|bit| !bit.is_empty())
        .collect::<Vec<_>>();
    if parts.host == "raw.githubusercontent.com" {
        if bits.len() < 4 {
            return Err(ImportUrlError::InvalidGitHubUrl(url.to_owned()));
        }
        return Ok(ResolvedSource {
            owner: bits[0].to_owned(),
            repo: bits[1].to_owned(),
            ref_name: bits[2].to_owned(),
            path: bits[3..].join("/"),
        });
    }
    if bits.len() < 2 {
        return Err(ImportUrlError::InvalidGitHubUrl(url.to_owned()));
    }
    let (ref_name, path) = if bits.len() >= 4 && matches!(bits[2], "tree" | "blob") {
        (bits[3].to_owned(), bits[4..].join("/"))
    } else if bits.len() == 2 {
        ("main".to_owned(), String::new())
    } else {
        return Err(ImportUrlError::InvalidGitHubUrl(url.to_owned()));
    };
    Ok(ResolvedSource {
        owner: bits[0].to_owned(),
        repo: bits[1].to_owned(),
        ref_name,
        path,
    })
}

/// Classifies an import URL without any network access.
///
/// Hosts are checked with the exact allowlist in [`crate::skill_policy`]:
/// `github.com.evil.example` is refused, and skills.sh is only an entry point.
///
/// # Errors
///
/// Returns [`ImportUrlError`] for an empty URL, a non-HTTP(S) scheme, an
/// off-allowlist host or a malformed GitHub path.
pub fn import_source(url: &str) -> Result<ImportSource, ImportUrlError> {
    url_parts(url)?;
    match classify_host(url).map_err(ImportUrlError::from)? {
        HostClass::GitHub => Ok(ImportSource::GitHub(parse_github_source(url)?)),
        HostClass::SkillsSh => Ok(ImportSource::AwaitingRedirect {
            url: url.trim().to_owned(),
        }),
    }
}

/// Validates the observed final URL of a skills.sh redirect.
///
/// # Errors
///
/// Returns [`ImportUrlError`] when the final host is not GitHub or the path is
/// not a usable GitHub skill location.
pub fn after_github_redirect(final_url: &str) -> Result<ResolvedSource, ImportUrlError> {
    assert_github_url(final_url).map_err(ImportUrlError::from)?;
    parse_github_source(final_url)
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => {
            let octets = address.octets();
            !(address.is_unspecified()
                || address.is_loopback()
                || address.is_private()
                || address.is_link_local()
                || address.is_multicast()
                || address.is_broadcast()
                || octets[0] == 0
                || (octets[0] == 100 && (0x40..=0x7f).contains(&octets[1]))
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 0)
                || (octets[0] == 192 && octets[1] == 0 && octets[2] == 2)
                || (octets[0] == 198 && matches!(octets[1], 18 | 19))
                || (octets[0] == 203 && octets[1] == 0 && octets[2] == 113)
                || octets[0] >= 240)
        }
        IpAddr::V6(address) => {
            if address.is_unspecified()
                || address.is_loopback()
                || address.is_multicast()
                || address.is_unicast_link_local()
                || address.is_unique_local()
            {
                return false;
            }
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public_ip(IpAddr::V4(mapped));
            }
            let segments = address.segments();
            !(segments[0] == 0x2001 && segments[1] == 0xdb8)
        }
    }
}

/// Proof that one fetch hop may connect, with the addresses it may connect to.
///
/// The fields are private on purpose: callers cannot construct an unpinned
/// authorization. The authority (not an IP) is kept so `Host` and TLS SNI stay
/// the validated hostname while the socket connects to a pinned address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchAuthorization {
    url: String,
    host: String,
    authority: String,
    port: u16,
    pinned_ips: Vec<IpAddr>,
}

impl FetchAuthorization {
    /// The URL of this hop, unchanged.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The validated hostname, preserved for `Host` and TLS SNI.
    #[must_use]
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The original authority (hostname plus explicit port, if any).
    #[must_use]
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Port the pinned connect must use.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// The exact, deduplicated addresses the caller may connect to.
    #[must_use]
    pub fn pinned_ips(&self) -> &[IpAddr] {
        &self.pinned_ips
    }
}

/// Authorizes one fetch hop against the allowlist and a resolver snapshot.
///
/// Every redirect hop must be passed through this function again. Private,
/// loopback, link-local, multicast and IPv4-mapped-private addresses are
/// refused before a socket can be opened, and the returned address list is
/// non-empty. No DNS lookup happens here: `resolved_ips` is supplied by the
/// caller's recording resolver.
///
/// # Errors
///
/// Returns [`ImportUrlError`] for a bad URL/host or when no resolved address
/// is public.
pub fn authorize_fetch(
    url: &str,
    resolved_ips: &[IpAddr],
) -> Result<FetchAuthorization, ImportUrlError> {
    let parts = url_parts(url)?;
    match classify_host(url).map_err(ImportUrlError::from)? {
        HostClass::GitHub | HostClass::SkillsSh => {}
    }
    let explicit_port = if authority_host(&parts.authority).len() < parts.authority.len() {
        parts
            .authority
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
    } else {
        None
    };
    let port = explicit_port.unwrap_or(if parts.scheme == "https" { 443 } else { 80 });
    let mut pinned_ips = Vec::new();
    for address in resolved_ips {
        if !is_public_ip(*address) {
            return Err(ImportUrlError::NoPublicAddress);
        }
        if !pinned_ips.contains(address) {
            pinned_ips.push(*address);
        }
    }
    if pinned_ips.is_empty() {
        return Err(ImportUrlError::NoPublicAddress);
    }
    Ok(FetchAuthorization {
        url: url.trim().to_owned(),
        host: parts.host,
        authority: parts.authority,
        port,
        pinned_ips,
    })
}

/// A validated, normalized import bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundlePlan {
    /// Relative path to UTF-8 text, in the order supplied.
    pub files: Vec<(String, String)>,
}

/// Validates bundle paths, suffixes and the three size caps.
///
/// This delegates the numeric caps and suffix table to
/// [`crate::skill_policy::validate_bundle`], then returns the normalized paths
/// the importer must write. Traversal (`..`, absolute paths and backslashes)
/// is refused by [`crate::skill_policy::safe_relpath`].
///
/// # Errors
///
/// Returns [`ImportUrlError`] for an empty bundle, an unsafe path, a
/// disallowed suffix, an over-cap file/bundle or a missing `SKILL.md`.
pub fn plan_bundle<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<BundlePlan, ImportUrlError> {
    let mut files = Vec::new();
    let mut total = 0_usize;
    let mut has_skill_md = false;
    for (path, content) in entries {
        let safe = safe_relpath(path).map_err(ImportUrlError::from)?;
        if !is_text_file(&safe) {
            return Err(ImportUrlError::SuffixNotAllowed(safe));
        }
        let bytes = content.len();
        if bytes > crate::skill_policy::MAX_FILE_BYTES {
            return Err(ImportUrlError::FileTooLarge { path: safe, bytes });
        }
        total = total.saturating_add(bytes);
        if total > crate::skill_policy::MAX_TOTAL_BYTES {
            return Err(ImportUrlError::BundleTooLarge(total));
        }
        if files.len() + 1 > crate::skill_policy::MAX_FILES {
            return Err(ImportUrlError::TooManyFiles(files.len() + 1));
        }
        has_skill_md |= safe.to_ascii_lowercase().ends_with("skill.md");
        files.push((safe, content.to_owned()));
    }
    if files.is_empty() {
        return Err(ImportUrlError::EmptyBundle);
    }
    if !has_skill_md {
        return Err(ImportUrlError::MissingSkillMd);
    }
    Ok(BundlePlan { files })
}

// ─── T1509 — built-in skills and per-user overrides ──────────────────────────

/// Which text won for a built-in capability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuiltinSource {
    /// The shipped instruction block.
    Shipped,
    /// The per-user override stored in settings.
    UserOverride,
}

/// One built-in capability with its shipped instruction block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltinDef {
    /// Tool/skill name used as the override key.
    pub name: String,
    /// Shipped instruction text.
    pub default: String,
}

/// The instruction block after applying the per-user override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveBuiltin<'a> {
    /// Capability name.
    pub name: String,
    /// The text to inject into the prompt.
    pub text: Cow<'a, str>,
    /// Which source won.
    pub source: BuiltinSource,
}

/// Resolves one built-in's text: a non-blank per-user override wins.
#[must_use]
pub fn effective_builtin<'a>(
    name: &str,
    default: &'a str,
    overrides: &'a BTreeMap<String, String>,
) -> EffectiveBuiltin<'a> {
    match overrides
        .get(name)
        .map(String::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        Some(text) => EffectiveBuiltin {
            name: name.to_owned(),
            text: Cow::Borrowed(text),
            source: BuiltinSource::UserOverride,
        },
        None => EffectiveBuiltin {
            name: name.to_owned(),
            text: Cow::Borrowed(default),
            source: BuiltinSource::Shipped,
        },
    }
}

/// Applies per-user overrides to the whole built-in catalogue, in order.
///
/// A user skill with the same name as a built-in wins: the built-in entry is
/// replaced rather than duplicated, so the prompt never contains both.
#[must_use]
pub fn builtin_catalog<'a>(
    builtins: &'a [BuiltinDef],
    overrides: &'a BTreeMap<String, String>,
) -> Vec<EffectiveBuiltin<'a>> {
    builtins
        .iter()
        .map(|builtin| effective_builtin(&builtin.name, &builtin.default, overrides))
        .collect()
}

/// Cleans a built-in description the way the `/api/skills/builtin` route does:
/// drop fenced code, collapse whitespace, remove bullet prefixes and cap at
/// 240 characters.
#[must_use]
pub fn clean_builtin_text(raw: &str) -> String {
    let mut without_fences = String::with_capacity(raw.len());
    let mut fence_start: Option<usize> = None;
    let mut skip_until = 0;
    for (index, character) in raw.char_indices() {
        if index < skip_until {
            continue;
        }
        if fence_start.is_none() && raw[index..].starts_with("```") {
            fence_start = Some(index);
            continue;
        }
        if fence_start.is_some() && raw[index..].starts_with("```") {
            skip_until = index + 3;
            fence_start = None;
            continue;
        }
        if fence_start.is_none() {
            without_fences.push(character);
        }
    }
    if let Some(start) = fence_start {
        without_fences.push_str(&raw[start..]);
    }
    let collapsed = without_fences
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let trimmed = collapsed.trim_start_matches(|character: char| {
        character.is_whitespace() || matches!(character, '-' | '–' | '—' | ':')
    });
    trimmed.chars().take(240).collect()
}

// ─── T1510 — static routes before the dynamic skill id ───────────────────────

/// Every skill route that can shadow another one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillRoute {
    /// `GET /api/skills`.
    List,
    /// `GET /api/skills/index`.
    Index,
    /// `GET /api/skills/slash-catalog`.
    SlashCatalog,
    /// `GET /api/skills/builtin`.
    BuiltinList,
    /// `GET /api/skills/builtin/{name}`.
    BuiltinGet,
    /// `PUT /api/skills/builtin/{name}`.
    BuiltinPut,
    /// `DELETE /api/skills/builtin/{name}`.
    BuiltinDelete,
    /// `POST /api/skills/import-from-url`.
    ImportFromUrl,
    /// `POST /api/skills/add`.
    Add,
    /// `POST /api/skills/audit-all`.
    AuditAll,
    /// `GET /api/skills/audit-all/status`.
    AuditAllStatus,
    /// `POST /api/skills/audit-all/cancel`.
    AuditAllCancel,
    /// `POST /api/skills/{skill_id}/invoke`.
    Invoke,
    /// `GET /api/skills/{skill_id}/markdown`.
    MarkdownGet,
    /// `POST /api/skills/{skill_id}/markdown`.
    MarkdownPost,
    /// `POST /api/skills/{skill_id}/test`.
    Test,
    /// `POST /api/skills/{skill_id}/test-approval`.
    TestApproval,
    /// `GET /api/skills/{skill_id}/test-status`.
    TestStatus,
    /// `GET /api/skills/{skill_id}`.
    ByIdGet,
    /// `PUT /api/skills/{skill_id}`.
    ByIdPut,
    /// `DELETE /api/skills/{skill_id}`.
    ByIdDelete,
}

/// Declaration order the Axum router must use.
///
/// All literal routes precede the `/{skill_id}` family: in particular
/// [`SkillRoute::AuditAllStatus`] is matched before [`SkillRoute::ByIdGet`].
pub const SKILL_ROUTE_ORDER: &[SkillRoute] = &[
    SkillRoute::List,
    SkillRoute::Index,
    SkillRoute::SlashCatalog,
    SkillRoute::BuiltinList,
    SkillRoute::BuiltinGet,
    SkillRoute::BuiltinPut,
    SkillRoute::BuiltinDelete,
    SkillRoute::ImportFromUrl,
    SkillRoute::Add,
    SkillRoute::AuditAll,
    SkillRoute::AuditAllStatus,
    SkillRoute::AuditAllCancel,
    SkillRoute::Invoke,
    SkillRoute::MarkdownGet,
    SkillRoute::MarkdownPost,
    SkillRoute::Test,
    SkillRoute::TestApproval,
    SkillRoute::TestStatus,
    SkillRoute::ByIdGet,
    SkillRoute::ByIdPut,
    SkillRoute::ByIdDelete,
];

/// The route declaration order as an immutable slice.
#[must_use]
pub const fn route_order() -> &'static [SkillRoute] {
    SKILL_ROUTE_ORDER
}

fn segments(path: &str) -> Vec<&str> {
    path.trim_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn is_static_segment(segment: &str, expected: &str) -> bool {
    segment == expected
}

fn route_matches(route: SkillRoute, method: &str, parts: &[&str]) -> bool {
    match route {
        SkillRoute::List => method == "GET" && parts.is_empty(),
        SkillRoute::Index => method == "GET" && parts == ["index"],
        SkillRoute::SlashCatalog => method == "GET" && parts == ["slash-catalog"],
        SkillRoute::BuiltinList => method == "GET" && parts == ["builtin"],
        SkillRoute::BuiltinGet => {
            method == "GET"
                && parts
                    .first()
                    .is_some_and(|p| is_static_segment(p, "builtin"))
                && parts.len() == 2
        }
        SkillRoute::BuiltinPut => {
            method == "PUT"
                && parts
                    .first()
                    .is_some_and(|p| is_static_segment(p, "builtin"))
                && parts.len() == 2
        }
        SkillRoute::BuiltinDelete => {
            method == "DELETE"
                && parts
                    .first()
                    .is_some_and(|p| is_static_segment(p, "builtin"))
                && parts.len() == 2
        }
        SkillRoute::ImportFromUrl => method == "POST" && parts == ["import-from-url"],
        SkillRoute::Add => method == "POST" && parts == ["add"],
        SkillRoute::AuditAll => method == "POST" && parts == ["audit-all"],
        SkillRoute::AuditAllStatus => method == "GET" && parts == ["audit-all", "status"],
        SkillRoute::AuditAllCancel => method == "POST" && parts == ["audit-all", "cancel"],
        SkillRoute::Invoke => method == "POST" && parts.len() == 2 && parts[1] == "invoke",
        SkillRoute::MarkdownGet => method == "GET" && parts.len() == 2 && parts[1] == "markdown",
        SkillRoute::MarkdownPost => method == "POST" && parts.len() == 2 && parts[1] == "markdown",
        SkillRoute::Test => method == "POST" && parts.len() == 2 && parts[1] == "test",
        SkillRoute::TestApproval => {
            method == "POST" && parts.len() == 2 && parts[1] == "test-approval"
        }
        SkillRoute::TestStatus => method == "GET" && parts.len() == 2 && parts[1] == "test-status",
        SkillRoute::ByIdGet => method == "GET" && parts.len() == 1 && parts[0] != "builtin",
        SkillRoute::ByIdPut => method == "PUT" && parts.len() == 1 && parts[0] != "builtin",
        SkillRoute::ByIdDelete => method == "DELETE" && parts.len() == 1 && parts[0] != "builtin",
    }
}

/// Resolves a method and path against [`SKILL_ROUTE_ORDER`].
#[must_use]
pub fn resolve_route(method: &str, path: &str) -> Option<SkillRoute> {
    let method = method.to_ascii_uppercase();
    let parts = segments(path);
    SKILL_ROUTE_ORDER
        .iter()
        .copied()
        .find(|route| route_matches(*route, &method, &parts))
}

// ─── T1511 — mid-loop toolset unlock ─────────────────────────────────────────

/// The toolsets a successful unlock adds to the next agent round.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolsetUnlock {
    /// Names of the newly available toolsets, in sorted order.
    pub tools: BTreeSet<String>,
}

/// Why an unlock did (or did not) happen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlockDecision {
    /// The tool result was not an eligible `manage_skills` view.
    Ineligible,
    /// Eligible, but every declared toolset was already selected or unknown.
    NoNewTools,
    /// These toolsets must be unioned into all three selection sets.
    Unlock(ToolsetUnlock),
}

fn manage_skills_args(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let object = value.as_object()?;
    let action = object.get("action")?.as_str()?.to_owned();
    let name = object.get("name")?.as_str()?.trim().to_owned();
    (!name.is_empty()).then_some((name, action))
}

/// Decides the mid-loop unlock after a `manage_skills` tool result.
///
/// Mirrors the agent loop: only a successful `view`/`view_ref` of a skill the
/// caller loaded for this owner can unlock toolsets, and only toolsets that
/// are known executables and not already in the relevant set.
#[must_use]
pub fn mid_loop_unlock(
    tool_name: &str,
    result_has_error: bool,
    block_content: &str,
    skills: &[Skill],
    known_tools: &BTreeSet<String>,
    relevant_tools: &BTreeSet<String>,
) -> UnlockDecision {
    if tool_name != "manage_skills" || result_has_error {
        return UnlockDecision::Ineligible;
    }
    let Some((name, action)) = manage_skills_args(block_content) else {
        return UnlockDecision::Ineligible;
    };
    if !matches!(action.as_str(), "view" | "view_ref") {
        return UnlockDecision::Ineligible;
    }
    let Some(skill) = skills.iter().find(|skill| skill.name == name) else {
        return UnlockDecision::Ineligible;
    };
    let tools = skill
        .requires_toolsets
        .iter()
        .filter(|tool| known_tools.contains(*tool) && !relevant_tools.contains(*tool))
        .cloned()
        .collect::<BTreeSet<_>>();
    if tools.is_empty() {
        UnlockDecision::NoNewTools
    } else {
        UnlockDecision::Unlock(ToolsetUnlock { tools })
    }
}

/// Toolsets unlocked before the first round by Jaccard-retrieved skills.
///
/// The caller supplies the already-known tool names; the retrieval threshold
/// (0.25) and maximum (3) match the agent loop's skill-aware tool include.
#[must_use]
pub fn preloop_unlock(
    query: &str,
    skills: &[Skill],
    known_tools: &BTreeSet<String>,
    relevant_tools: &BTreeSet<String>,
) -> ToolsetUnlock {
    let tools = search(query, skills, 0.25, 3, 0.0)
        .into_iter()
        .flat_map(|skill| skill.requires_toolsets.iter().cloned())
        .filter(|tool| known_tools.contains(tool) && !relevant_tools.contains(tool))
        .collect::<BTreeSet<_>>();
    ToolsetUnlock { tools }
}

// ─── T1512 — slash command table ─────────────────────────────────────────────

/// A subcommand, including its own second-level aliases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Subcommand {
    /// Canonical subcommand token.
    pub name: &'static str,
    /// Aliases accepted in the same position.
    pub aliases: &'static [&'static str],
    /// Short help line.
    pub help: &'static str,
    /// Usage string shown in help and autocomplete.
    pub usage: &'static str,
}

/// A top-level slash command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandDef {
    /// Canonical command name, without the leading slash.
    pub name: &'static str,
    /// Top-level aliases.
    pub aliases: &'static [&'static str],
    /// Help category.
    pub category: &'static str,
    /// Short help line.
    pub help: &'static str,
    /// Usage string.
    pub usage: &'static str,
    /// Subcommand used when the command is invoked bare.
    pub default_sub: Option<&'static str>,
    /// Second-level commands, or an empty slice for a flat command.
    pub subs: &'static [Subcommand],
    /// Whether the command has its own handler in addition to its subs.
    ///
    /// Only `setup` is both flat-callable and grouped, which is why autocomplete
    /// shows a `/setup` row as well as the provider rows.
    pub has_handler: bool,
    /// Hidden commands stay dispatchable but do not appear in help/autocomplete.
    pub hidden: bool,
}

const NO_SUBS: &[Subcommand] = &[];
const NO_ALIASES: &[&str] = &[];

const CHATS_SUBS: &[Subcommand] = &[
    Subcommand {
        name: "new",
        aliases: &["create", "mkdir"],
        help: "Create new chat",
        usage: "/chats new [name]",
    },
    Subcommand {
        name: "delete",
        aliases: &["del", "rm"],
        help: "Delete chat",
        usage: "/chats delete [id]",
    },
    Subcommand {
        name: "archive",
        aliases: &["tar"],
        help: "Archive chat",
        usage: "/chats archive [id]",
    },
    Subcommand {
        name: "rename",
        aliases: &["mv"],
        help: "Rename current chat",
        usage: "/chats rename Name",
    },
    Subcommand {
        name: "favorite",
        aliases: &["pin", "important"],
        help: "Mark as favorite",
        usage: "/chats favorite",
    },
    Subcommand {
        name: "unfavorite",
        aliases: &["unpin", "unimportant"],
        help: "Unmark favorite",
        usage: "/chats unfavorite",
    },
    Subcommand {
        name: "fork",
        aliases: &["cp"],
        help: "Fork chat (keep first N msgs)",
        usage: "/chats fork [N]",
    },
    Subcommand {
        name: "truncate",
        aliases: NO_ALIASES,
        help: "Delete older messages, keep last N",
        usage: "/chats truncate N",
    },
    Subcommand {
        name: "switch",
        aliases: &["goto", "cd"],
        help: "Switch to chat by name/id",
        usage: "/chats switch name",
    },
    Subcommand {
        name: "sort",
        aliases: NO_ALIASES,
        help: "Auto-sort into folders",
        usage: "/chats sort",
    },
    Subcommand {
        name: "info",
        aliases: &["stat"],
        help: "Show chat details",
        usage: "/chats info",
    },
    Subcommand {
        name: "clear",
        aliases: NO_ALIASES,
        help: "Clear chat display",
        usage: "/chats clear",
    },
    Subcommand {
        name: "export",
        aliases: &["cat"],
        help: "Download as markdown",
        usage: "/chats export",
    },
];

const TOGGLE_SUBS: &[Subcommand] = &[
    Subcommand {
        name: "web",
        aliases: &["search", "s", "w"],
        help: "Toggle web search",
        usage: "/toggle web",
    },
    Subcommand {
        name: "bash",
        aliases: &["b", "shell"],
        help: "Toggle bash/shell",
        usage: "/toggle bash",
    },
    Subcommand {
        name: "research",
        aliases: &["r"],
        help: "Toggle deep research",
        usage: "/toggle research",
    },
    Subcommand {
        name: "doc",
        aliases: NO_ALIASES,
        help: "Toggle document editor",
        usage: "/toggle doc",
    },
    Subcommand {
        name: "sidebar",
        aliases: &["sb"],
        help: "Cycle sidebar (full/mini/off)",
        usage: "/toggle sidebar [1|2|3]",
    },
    Subcommand {
        name: "_show",
        aliases: NO_ALIASES,
        help: "Show all toggle states",
        usage: "/toggle",
    },
];

const MEMORY_SUBS: &[Subcommand] = &[
    Subcommand {
        name: "list",
        aliases: &["ls"],
        help: "List all memories",
        usage: "/memory list",
    },
    Subcommand {
        name: "add",
        aliases: &["echo"],
        help: "Save a memory",
        usage: "/memory add text",
    },
    Subcommand {
        name: "delete",
        aliases: &["del", "rm"],
        help: "Delete by ID",
        usage: "/memory delete id",
    },
    Subcommand {
        name: "search",
        aliases: &["grep"],
        help: "Search memories",
        usage: "/memory search q",
    },
];

const RAG_SUBS: &[Subcommand] = &[
    Subcommand {
        name: "list",
        aliases: &["ls"],
        help: "List indexed files",
        usage: "/rag list",
    },
    Subcommand {
        name: "add",
        aliases: NO_ALIASES,
        help: "Add directory",
        usage: "/rag add /path",
    },
    Subcommand {
        name: "remove",
        aliases: &["rm"],
        help: "Remove directory",
        usage: "/rag remove /path",
    },
];

const SETUP_SUBS: &[Subcommand] = &[
    Subcommand {
        name: "deepseek",
        aliases: NO_ALIASES,
        help: "DeepSeek",
        usage: "/setup deepseek sk-...",
    },
    Subcommand {
        name: "openai",
        aliases: NO_ALIASES,
        help: "OpenAI",
        usage: "/setup openai sk-proj-...",
    },
    Subcommand {
        name: "anthropic",
        aliases: NO_ALIASES,
        help: "Anthropic",
        usage: "/setup anthropic sk-ant-...",
    },
    Subcommand {
        name: "openrouter",
        aliases: NO_ALIASES,
        help: "OpenRouter",
        usage: "/setup openrouter sk-or-...",
    },
    Subcommand {
        name: "groq",
        aliases: NO_ALIASES,
        help: "Groq",
        usage: "/setup groq gsk_...",
    },
    Subcommand {
        name: "gemini",
        aliases: &["google"],
        help: "Google Gemini",
        usage: "/setup gemini AIza...",
    },
    Subcommand {
        name: "xai",
        aliases: &["grok"],
        help: "xAI (Grok)",
        usage: "/setup xai xai-...",
    },
    Subcommand {
        name: "ollama",
        aliases: NO_ALIASES,
        help: "Ollama Cloud",
        usage: "/setup ollama KEY",
    },
    Subcommand {
        name: "copilot",
        aliases: NO_ALIASES,
        help: "GitHub Copilot",
        usage: "/setup copilot",
    },
    Subcommand {
        name: "chatgpt-subscription",
        aliases: &["codex"],
        help: "ChatGPT Subscription",
        usage: "/setup chatgpt-subscription",
    },
    Subcommand {
        name: "local",
        aliases: NO_ALIASES,
        help: "Local model server (vLLM / LM Studio / llama.cpp / Ollama)",
        usage: "/setup local http://localhost:8000/v1",
    },
    Subcommand {
        name: "endpoint",
        aliases: NO_ALIASES,
        help: "Open the endpoint manager in Settings",
        usage: "/setup endpoint",
    },
];

/// The 47 dispatchable top-level commands, in registry order.
///
/// The main registry block declares 47 keys: the functional commands plus the
/// leading `flip` easter egg. The remaining easter eggs (`roll`, `8ball`,
/// `fortune`, `odyssey`, `ascii`, `matrix`, `cowsay`, `wisdom`, `uptime`,
/// `ping`, `probe`, `color`) live in the trailing hidden block and are not
/// part of this table.
pub const TOP_LEVEL_COMMANDS: &[CommandDef] = &[
    CommandDef {
        name: "chats",
        aliases: &["chat", "session", "sessions", "s"],
        category: "Chats",
        help: "Manage chat sessions",
        usage: "/chats [sub]",
        default_sub: Some("info"),
        subs: CHATS_SUBS,
        has_handler: false,
        hidden: false,
    },
    CommandDef {
        name: "toggle",
        aliases: &["t"],
        category: "Quick toggles",
        help: "Toggle features on/off",
        usage: "/toggle [sub]",
        default_sub: Some("_show"),
        subs: TOGGLE_SUBS,
        has_handler: false,
        hidden: true,
    },
    CommandDef {
        name: "workspace",
        aliases: &["ws"],
        category: "Agent",
        help: "Set the folder the agent works in",
        usage: "/workspace [set <path> | clear | pick]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "memory",
        aliases: &["m"],
        category: "Memory",
        help: "Manage persistent memories",
        usage: "/memory [sub]",
        default_sub: Some("list"),
        subs: MEMORY_SUBS,
        has_handler: false,
        hidden: false,
    },
    CommandDef {
        name: "skills",
        aliases: &["skill"],
        category: "Memory",
        help: "List, search, inspect, or run skills",
        usage: "/skills list | search query | view name | use name request",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "reload-skills",
        aliases: &["reload_skills"],
        category: "Memory",
        help: "Refresh the slash skill catalog",
        usage: "/reload-skills",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "rag",
        aliases: NO_ALIASES,
        category: "RAG",
        help: "Manage document indexing",
        usage: "/rag [sub]",
        default_sub: Some("list"),
        subs: RAG_SUBS,
        has_handler: false,
        hidden: true,
    },
    CommandDef {
        name: "todo",
        aliases: &["td"],
        category: "Productivity",
        help: "Add or list todos",
        usage: "/todo Your task  ·  /todo list",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "event",
        aliases: &["ev"],
        category: "Productivity",
        help: "Create a calendar event",
        usage: "/event tomorrow 14:00 Team call",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "setup",
        aliases: &["su", "seutp"],
        category: "Getting started",
        help: "Add local or API model endpoints",
        usage: "/setup local URL  ·  /setup groq KEY  ·  /setup copilot  ·  /setup chatgpt-subscription",
        default_sub: None,
        subs: SETUP_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "demo",
        aliases: &["tour"],
        category: "Tours",
        help: "Full guided product tour",
        usage: "/demo",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-compare",
        aliases: &["compare-tour"],
        category: "Tours",
        help: "Model comparison tour",
        usage: "/tour-compare",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-cookbook",
        aliases: &["cookbook-tour"],
        category: "Tours",
        help: "Cookbook tour: hardware, downloads, serving",
        usage: "/tour-cookbook",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-research",
        aliases: &["research-tour"],
        category: "Tours",
        help: "Deep Research tour",
        usage: "/tour-research",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-library",
        aliases: &[
            "library-tour",
            "tour-doc",
            "tour-document",
            "doc-tour",
            "document-tour",
        ],
        category: "Tours",
        help: "Library and document editor tour",
        usage: "/tour-library",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-theme",
        aliases: &["theme-tour"],
        category: "Tours",
        help: "Theme editor tour",
        usage: "/tour-theme",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-settings",
        aliases: &["tour-setting", "settings-tour"],
        category: "Tours",
        help: "Settings tour: models, integrations, appearance",
        usage: "/tour-settings",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-gallery",
        aliases: &["gallery-tour"],
        category: "Tours",
        help: "Gallery tour: photos, albums, editor",
        usage: "/tour-gallery",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-brain",
        aliases: &["brain-tour", "tour-memory", "memory-tour"],
        category: "Tours",
        help: "Brain tour: memories, tidy, skills, settings",
        usage: "/tour-brain",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-task-1",
        aliases: &[
            "tour-task",
            "tour-tasks",
            "tour-tasks-1",
            "tasks-tour",
            "tasks-tour-1",
        ],
        category: "Tours",
        help: "Tasks tour: built-ins, runs, pause controls",
        usage: "/tour-task-1",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tour-task-2",
        aliases: &["tour-tasks-2", "tasks-tour-2"],
        category: "Tours",
        help: "Tasks tour: adding and managing tasks",
        usage: "/tour-task-2",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "prompt",
        aliases: NO_ALIASES,
        category: "Getting started",
        help: "Send a random starter prompt",
        usage: "/prompt",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "theme",
        aliases: NO_ALIASES,
        category: "Settings",
        help: "Change color theme",
        usage: "/theme name",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "settings",
        aliases: &["cfg", "preferences", "config"],
        category: "Settings",
        help: "Open the Settings panel",
        usage: "/settings [tab]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "open",
        aliases: &["show"],
        category: "Utility",
        help: "Open a tool panel",
        usage: "/open Cookbook",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "cookbook",
        aliases: &["cook"],
        category: "Tools",
        help: "Open Cookbook; use \"serve\" to jump to model serving",
        usage: "/cookbook  ·  /cookbook serve qwen",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "email",
        aliases: &["mail", "inbox"],
        category: "Tools",
        help: "Open Email",
        usage: "/email",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "notes",
        aliases: NO_ALIASES,
        category: "Tools",
        help: "Open Notes",
        usage: "/notes",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "tasks",
        aliases: NO_ALIASES,
        category: "Tools",
        help: "Open Tasks",
        usage: "/tasks",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "brain",
        aliases: &["memories"],
        category: "Tools",
        help: "Open Brain",
        usage: "/brain",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "library",
        aliases: &["docs", "documents"],
        category: "Tools",
        help: "Open Library",
        usage: "/library",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "gallery",
        aliases: &["photos"],
        category: "Tools",
        help: "Open Gallery",
        usage: "/gallery",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "research",
        aliases: NO_ALIASES,
        category: "Tools",
        help: "Open Deep Research",
        usage: "/research",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "compare",
        aliases: NO_ALIASES,
        category: "Tools",
        help: "Open Compare",
        usage: "/compare",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "mcp",
        aliases: NO_ALIASES,
        category: "Tools",
        help: "Show MCP server status",
        usage: "/mcp",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "model",
        aliases: NO_ALIASES,
        category: "Settings",
        help: "Show current chat model",
        usage: "/model  ·  /model list",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "models",
        aliases: NO_ALIASES,
        category: "Settings",
        help: "List available models",
        usage: "/models",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "search",
        aliases: &["ws", "websearch"],
        category: "Utility",
        help: "Web search (sends query with web enabled)",
        usage: "/search query",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "find",
        aliases: &["search-history"],
        category: "Utility",
        help: "Search all conversations",
        usage: "/find query",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "stats",
        aliases: &["df"],
        category: "Utility",
        help: "Database statistics",
        usage: "/stats",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "usage",
        aliases: &["cost", "tokens"],
        category: "Utility",
        help: "Show local usage for the current chat",
        usage: "/usage",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "compact",
        aliases: NO_ALIASES,
        category: "Utility",
        help: "Compact older chat messages",
        usage: "/compact",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "sh",
        aliases: &["exec", "run", "shell"],
        category: "Utility",
        help: "Run a shell command",
        usage: "/sh command",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "shortcuts",
        aliases: &["keys", "keybinds", "bind"],
        category: "Utility",
        help: "Show keyboard shortcuts",
        usage: "/shortcuts",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "help",
        aliases: &["?", "man", "commands"],
        category: "Utility",
        help: "This help",
        usage: "/help",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "note",
        aliases: &["n"],
        category: "Memory",
        help: "Quick-save a note",
        usage: "/note text",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: false,
    },
    CommandDef {
        name: "flip",
        aliases: &["coin"],
        category: "",
        help: "",
        usage: "/flip",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    // ── Easter eggs (hidden from /help and the popup) ──
    // `static/js/slashCommands.js:6146-6158`. They are dispatchable like any
    // other command; only their visibility differs.
    CommandDef {
        name: "roll",
        aliases: &["dice", "r"],
        category: "",
        help: "",
        usage: "/roll [NdN|sides]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "8ball",
        aliases: &["8-ball"],
        category: "",
        help: "",
        usage: "/8ball question",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "fortune",
        aliases: &["cookie"],
        category: "",
        help: "",
        usage: "/fortune",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "odyssey",
        aliases: &["homer", "quote"],
        category: "",
        help: "",
        usage: "/odyssey",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "ascii",
        aliases: &["banner"],
        category: "",
        help: "",
        usage: "/ascii [text]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "matrix",
        aliases: NO_ALIASES,
        category: "",
        help: "",
        usage: "/matrix",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "cowsay",
        aliases: &["moo", "say"],
        category: "",
        help: "",
        usage: "/cowsay [text]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "wisdom",
        aliases: &["inspire"],
        category: "",
        help: "",
        usage: "/wisdom",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "uptime",
        aliases: NO_ALIASES,
        category: "",
        help: "",
        usage: "/uptime",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "ping",
        aliases: &["pong"],
        category: "Utility",
        help: "Check if model endpoints are alive",
        usage: "/ping",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "probe",
        aliases: &["test-models"],
        category: "Utility",
        help: "Test which models actually respond",
        usage: "/probe [endpoint]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
    CommandDef {
        name: "color",
        aliases: &["colour"],
        category: "",
        help: "",
        usage: "/color [hex]",
        default_sub: None,
        subs: NO_SUBS,
        has_handler: true,
        hidden: true,
    },
];

/// A legacy flat command that still maps onto a grouped command/subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacyAlias {
    /// Old flat spelling, without the slash.
    pub alias: &'static str,
    /// Canonical parent command.
    pub parent: &'static str,
    /// Canonical subcommand.
    pub sub: &'static str,
}

/// Legacy aliases accepted for backwards compatibility.
pub const LEGACY_ALIASES: &[LegacyAlias] = &[
    LegacyAlias {
        alias: "new",
        parent: "chats",
        sub: "new",
    },
    LegacyAlias {
        alias: "create",
        parent: "chats",
        sub: "new",
    },
    LegacyAlias {
        alias: "delete",
        parent: "chats",
        sub: "delete",
    },
    LegacyAlias {
        alias: "del",
        parent: "chats",
        sub: "delete",
    },
    LegacyAlias {
        alias: "archive",
        parent: "chats",
        sub: "archive",
    },
    LegacyAlias {
        alias: "rename",
        parent: "chats",
        sub: "rename",
    },
    LegacyAlias {
        alias: "favorite",
        parent: "chats",
        sub: "favorite",
    },
    LegacyAlias {
        alias: "important",
        parent: "chats",
        sub: "favorite",
    },
    LegacyAlias {
        alias: "star",
        parent: "chats",
        sub: "favorite",
    },
    LegacyAlias {
        alias: "unfavorite",
        parent: "chats",
        sub: "unfavorite",
    },
    LegacyAlias {
        alias: "unimportant",
        parent: "chats",
        sub: "unfavorite",
    },
    LegacyAlias {
        alias: "unstar",
        parent: "chats",
        sub: "unfavorite",
    },
    LegacyAlias {
        alias: "fork",
        parent: "chats",
        sub: "fork",
    },
    LegacyAlias {
        alias: "truncate",
        parent: "chats",
        sub: "truncate",
    },
    LegacyAlias {
        alias: "sessions",
        parent: "chats",
        sub: "info",
    },
    LegacyAlias {
        alias: "switch",
        parent: "chats",
        sub: "switch",
    },
    LegacyAlias {
        alias: "goto",
        parent: "chats",
        sub: "switch",
    },
    LegacyAlias {
        alias: "sort",
        parent: "chats",
        sub: "sort",
    },
    LegacyAlias {
        alias: "info",
        parent: "chats",
        sub: "info",
    },
    LegacyAlias {
        alias: "clear",
        parent: "chats",
        sub: "clear",
    },
    LegacyAlias {
        alias: "export",
        parent: "chats",
        sub: "export",
    },
    LegacyAlias {
        alias: "web",
        parent: "toggle",
        sub: "web",
    },
    LegacyAlias {
        alias: "bash",
        parent: "toggle",
        sub: "bash",
    },
    LegacyAlias {
        alias: "research",
        parent: "toggle",
        sub: "research",
    },
    LegacyAlias {
        alias: "doc",
        parent: "toggle",
        sub: "doc",
    },
    LegacyAlias {
        alias: "sidebar",
        parent: "toggle",
        sub: "sidebar",
    },
    LegacyAlias {
        alias: "memories",
        parent: "memory",
        sub: "list",
    },
    LegacyAlias {
        alias: "forget",
        parent: "memory",
        sub: "delete",
    },
    LegacyAlias {
        alias: "rm",
        parent: "chats",
        sub: "delete",
    },
    LegacyAlias {
        alias: "mv",
        parent: "chats",
        sub: "rename",
    },
    LegacyAlias {
        alias: "cd",
        parent: "chats",
        sub: "switch",
    },
    LegacyAlias {
        alias: "cp",
        parent: "chats",
        sub: "fork",
    },
    LegacyAlias {
        alias: "cat",
        parent: "chats",
        sub: "export",
    },
    LegacyAlias {
        alias: "stat",
        parent: "chats",
        sub: "info",
    },
    LegacyAlias {
        alias: "tar",
        parent: "chats",
        sub: "archive",
    },
    LegacyAlias {
        alias: "mkdir",
        parent: "chats",
        sub: "new",
    },
    LegacyAlias {
        alias: "status",
        parent: "toggle",
        sub: "_show",
    },
];

/// A setup-wizard provider with a device-auth (sign-in) flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceAuthProvider {
    /// Canonical provider key.
    pub key: &'static str,
    /// Display name.
    pub name: &'static str,
    /// Accepted spellings in addition to the key and display name.
    pub aliases: &'static [&'static str],
}

/// Providers that use a browser/device-code sign-in instead of an API key.
pub const SETUP_DEVICE_AUTH_PROVIDERS: &[DeviceAuthProvider] = &[
    DeviceAuthProvider {
        key: "copilot",
        name: "GitHub Copilot",
        aliases: &["github"],
    },
    DeviceAuthProvider {
        key: "chatgpt-subscription",
        name: "ChatGPT Subscription",
        aliases: &["chatgptsubscription", "chatgpt-sub", "codex"],
    },
];

/// Providers that accept an API key in `/setup <provider> <key>`.
pub const SETUP_API_PROVIDERS: &[&str] = &[
    "deepseek",
    "openai",
    "openrouter",
    "ollama",
    "xai",
    "anthropic",
    "groq",
    "gemini",
    "opencode-zen",
    "opencode-go",
    "nvidia",
];

/// Non-provider setup wizard topics.
pub const SETUP_WIZARD_MODES: &[&str] = &["endpoint", "theme", "memory", "features"];

/// The decision produced by the setup wizard's topic parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupWizardStep {
    /// Prompt for (or save) an API key for this canonical provider.
    ApiKey {
        /// Canonical provider slug.
        provider: String,
        /// Credential supplied on the same line, if any.
        credential: String,
    },
    /// Start a device-auth sign-in.
    DeviceAuth {
        /// Canonical provider key.
        provider: &'static str,
    },
    /// Add a local endpoint; the URL may be empty to prompt for it.
    LocalEndpoint {
        /// Supplied endpoint URL.
        url: String,
    },
    /// Open one of the wizard's non-provider modes.
    Mode {
        /// Mode name (`endpoint`, `theme`, `memory` or `features`).
        mode: &'static str,
    },
    /// No recognizable topic: show the first-time setup guide.
    Guide,
}

fn normalize_setup_word(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .filter(|character| !character.is_whitespace())
        .map(|character| if character == '_' { '-' } else { character })
        .collect()
}

fn api_provider_slug(raw: &str) -> Option<&'static str> {
    let normalized = normalize_setup_word(raw);
    let aliases: &[(&str, &str)] = &[
        ("deepseekai", "deepseek"),
        ("deepseek", "deepseek"),
        ("openai", "openai"),
        ("chatgpt", "openai"),
        ("openrouter", "openrouter"),
        ("ollama", "ollama"),
        ("ollamacloud", "ollama"),
        ("anthropic", "anthropic"),
        ("claude", "anthropic"),
        ("groq", "groq"),
        ("gemini", "gemini"),
        ("google", "gemini"),
        ("xai", "xai"),
        ("grok", "xai"),
        ("nvidia", "nvidia"),
        ("opencodezen", "opencode-zen"),
        ("opencodego", "opencode-go"),
    ];
    if let Some((_, slug)) = aliases.iter().find(|(alias, _)| *alias == normalized) {
        return Some(slug);
    }
    SETUP_API_PROVIDERS
        .iter()
        .copied()
        .find(|provider| *provider == normalized)
}

/// Resolves the setup wizard's topic without running any of its side effects.
#[must_use]
pub fn setup_wizard_step(topic: &str, rest: &[String]) -> SetupWizardStep {
    let normalized = normalize_setup_word(topic);
    for provider in SETUP_DEVICE_AUTH_PROVIDERS {
        let mut candidates = vec![provider.key, provider.name];
        candidates.extend_from_slice(provider.aliases);
        if candidates
            .iter()
            .any(|candidate| normalize_setup_word(candidate) == normalized)
        {
            return SetupWizardStep::DeviceAuth {
                provider: provider.key,
            };
        }
    }
    if let Some(provider) = api_provider_slug(topic) {
        return SetupWizardStep::ApiKey {
            provider: provider.to_owned(),
            credential: rest.join(" ").trim().to_owned(),
        };
    }
    if normalized == "local" {
        return SetupWizardStep::LocalEndpoint {
            url: rest.join(" ").trim().to_owned(),
        };
    }
    let topic = topic.trim().to_ascii_lowercase();
    let mode = match topic.as_str() {
        "endpoint" | "api" | "key" => Some("endpoint"),
        "theme" | "themes" => Some("theme"),
        "memory" | "memories" => Some("memory"),
        "features" => Some("features"),
        _ => None,
    };
    match mode {
        Some(mode) => SetupWizardStep::Mode { mode },
        None => SetupWizardStep::Guide,
    }
}

/// What a typed slash command resolved to, before any handler runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashResolution<'a> {
    /// A canonical command, optional subcommand and remaining arguments.
    Command {
        /// Matched top-level command.
        command: &'static CommandDef,
        /// Matched subcommand, or `None` for a flat/default command.
        subcommand: Option<&'static Subcommand>,
        /// Arguments after the command (and subcommand) token.
        args: Vec<String>,
        /// Whether `--help`/`-h` was present.
        wants_help: bool,
    },
    /// A published skill invocation, with the request text after its name.
    Skill {
        /// Skill name from the slash catalog.
        name: String,
        /// Joined request text.
        request: String,
    },
    /// A misspelling with suggestions in registry order.
    Fuzzy {
        /// Suggested spellings.
        suggestions: Vec<&'a str>,
    },
    /// No match; pass the input through to the AI.
    Unknown,
}

fn canonical_command(name: &str) -> Option<&'static CommandDef> {
    TOP_LEVEL_COMMANDS
        .iter()
        .rev()
        .find(|command| command.name == name || command.aliases.contains(&name))
}

fn canonical_subcommand<'a>(command: &'a CommandDef, name: &str) -> Option<&'a Subcommand> {
    command
        .subs
        .iter()
        .find(|sub| sub.name == name || sub.aliases.contains(&name))
}

fn levenshtein(left: &str, right: &str) -> usize {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    for (row, lhs) in left.iter().enumerate() {
        let mut current = vec![row + 1];
        for (column, rhs) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(lhs != rhs);
            current.push(
                (current[column] + 1)
                    .min(previous[column + 1] + 1)
                    .min(substitution),
            );
        }
        previous = current;
    }
    previous[right.len()]
}

/// Resolves slash input using the Python dispatcher's precedence: direct
/// command/alias, legacy alias, published skill, then fuzzy suggestions.
#[must_use]
pub fn resolve_slash_command<'a>(input: &str, skill_names: &'a [&'a str]) -> SlashResolution<'a> {
    let Some(body) = input.strip_prefix('/').or_else(|| input.strip_prefix('!')) else {
        return SlashResolution::Unknown;
    };
    let parts = body.split_whitespace().collect::<Vec<_>>();
    let Some(raw_command) = parts.first() else {
        return SlashResolution::Unknown;
    };
    let raw_command = raw_command.to_ascii_lowercase();
    let args = parts[1..]
        .iter()
        .map(|part| (*part).to_owned())
        .collect::<Vec<_>>();
    let wants_help = args.iter().any(|arg| arg == "--help" || arg == "-h");

    if let Some(command) = canonical_command(&raw_command) {
        let mut subcommand = None;
        let mut command_args = args.clone();
        if !command.subs.is_empty()
            && let Some(first) = args.first()
            && let Some(found) = canonical_subcommand(command, &first.to_ascii_lowercase())
        {
            subcommand = Some(found);
            command_args = args[1..].to_vec();
        }
        return SlashResolution::Command {
            command,
            subcommand,
            args: command_args,
            wants_help,
        };
    }

    if let Some(legacy) = LEGACY_ALIASES
        .iter()
        .find(|alias| alias.alias == raw_command)
        && let Some(command) = canonical_command(legacy.parent)
    {
        let subcommand = command.subs.iter().find(|sub| sub.name == legacy.sub);
        return SlashResolution::Command {
            command,
            subcommand,
            args,
            wants_help,
        };
    }

    if let Some(name) = skill_names.iter().find(|name| **name == raw_command) {
        return SlashResolution::Skill {
            name: (*name).to_owned(),
            request: args.join(" ").trim().to_owned(),
        };
    }

    let suggestions = TOP_LEVEL_COMMANDS
        .iter()
        .flat_map(|command| std::iter::once(command.name).chain(command.aliases.iter().copied()))
        .chain(LEGACY_ALIASES.iter().map(|alias| alias.alias))
        .filter(|candidate| {
            let distance = levenshtein(&raw_command, candidate);
            distance > 0 && distance <= 2
        })
        .collect::<Vec<_>>();
    if suggestions.is_empty() {
        SlashResolution::Unknown
    } else {
        SlashResolution::Fuzzy { suggestions }
    }
}

// ─── T1513 — slash autocomplete ──────────────────────────────────────────────

/// Maximum number of rows the autocomplete popup shows.
pub const MAX_VISIBLE: usize = 14;

/// Easter eggs excluded from the popup even when dispatchable.
pub const AUTOCOMPLETE_EXCLUDED: &[&str] =
    &["flip", "roll", "8ball", "fortune", "odyssey", "ascii"];

/// Legacy aliases promoted to their own popup rows.
pub const PROMOTED_ALIASES: &[&str] = &[
    "new",
    "clear",
    "rename",
    "fork",
    "export",
    "archive",
    "favorite",
    "unfavorite",
    "web",
    "bash",
    "research",
    "doc",
    "memories",
    "forget",
];

/// One searchable row in the autocomplete popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteEntry {
    /// Token inserted on selection.
    pub token: String,
    /// Aliases that also match this row.
    pub aliases: Vec<String>,
    /// Category header.
    pub category: String,
    /// Short help line.
    pub help: String,
    /// Usage hint.
    pub usage: String,
}

/// Flattens the registry into popup rows, including promoted legacy aliases.
#[must_use]
pub fn autocomplete_entries() -> Vec<AutocompleteEntry> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for command in TOP_LEVEL_COMMANDS {
        if command.hidden || AUTOCOMPLETE_EXCLUDED.contains(&command.name) {
            continue;
        }
        let aliases = command
            .aliases
            .iter()
            .map(|alias| format!("/{alias}"))
            .collect::<Vec<_>>();
        if command.has_handler {
            let token = format!("/{}", command.name);
            seen.insert(token.clone());
            entries.push(AutocompleteEntry {
                token,
                aliases: aliases.clone(),
                category: command.category.to_owned(),
                help: command.help.to_owned(),
                usage: command.usage.to_owned(),
            });
        }
        if command.subs.is_empty() {
            continue;
        }
        for sub in command.subs {
            if sub.name.starts_with('_') {
                continue;
            }
            let token = format!("/{} {}", command.name, sub.name);
            let sub_aliases = sub
                .aliases
                .iter()
                .map(|alias| format!("/{} {alias}", command.name))
                .collect::<Vec<_>>();
            seen.insert(token.clone());
            entries.push(AutocompleteEntry {
                token,
                aliases: sub_aliases,
                category: command.category.to_owned(),
                help: sub.help.to_owned(),
                usage: sub.usage.to_owned(),
            });
        }
    }
    for legacy in LEGACY_ALIASES {
        if !PROMOTED_ALIASES.contains(&legacy.alias) {
            continue;
        }
        let token = format!("/{}", legacy.alias);
        if seen.contains(&token) {
            continue;
        }
        let Some(command) = canonical_command(legacy.parent) else {
            continue;
        };
        let Some(sub) = command.subs.iter().find(|sub| sub.name == legacy.sub) else {
            continue;
        };
        seen.insert(token.clone());
        entries.push(AutocompleteEntry {
            token: token.clone(),
            aliases: Vec::new(),
            category: command.category.to_owned(),
            help: sub.help.to_owned(),
            usage: token,
        });
    }
    entries
}

fn match_score(entry: &AutocompleteEntry, query: &str) -> usize {
    let token = entry.token.to_ascii_lowercase();
    if token == query {
        return 1000;
    }
    if token.starts_with(query) {
        return 500 + (50 - 50.min(token.len() - query.len()));
    }
    for alias in &entry.aliases {
        let alias = alias.to_ascii_lowercase();
        if alias == query {
            return 900;
        }
        if alias.starts_with(query) {
            return 400;
        }
    }
    if token.contains(query) {
        return 100;
    }
    if entry.help.to_ascii_lowercase().contains(&query[1..]) {
        return 25;
    }
    0
}

/// Merges skill rows into the flattened command rows, skipping duplicates.
pub fn merge_autocomplete_skills(
    entries: &mut Vec<AutocompleteEntry>,
    skills: impl IntoIterator<Item = AutocompleteEntry>,
) {
    let mut seen = entries
        .iter()
        .map(|entry| entry.token.clone())
        .collect::<BTreeSet<_>>();
    for skill in skills {
        if seen.insert(skill.token.clone()) {
            entries.push(skill);
        }
    }
}

/// Pure prefix/substring scoring and group expansion for the popup.
///
/// An exact single-token group query (`/setup`) surfaces its children before
/// the parent row; everything else is scored token first, alias second, then
/// substring and help text. Results are stable within equal scores and
/// capped at [`MAX_VISIBLE`]. A query that cannot match and is longer than
/// `/` produces no rows, matching the popup's hide behaviour.
#[must_use]
pub fn autocomplete(query: &str, entries: &[AutocompleteEntry]) -> Vec<AutocompleteEntry> {
    let query = query.trim();
    if !query.starts_with('/') || query.contains('\n') {
        return Vec::new();
    }
    let lowered = query.to_ascii_lowercase();
    let is_group = lowered.len() > 1
        && lowered[1..]
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    if is_group
        && let Some(parent) = entries
            .iter()
            .find(|entry| entry.token.to_ascii_lowercase() == lowered)
    {
        let prefix = format!("{lowered} ");
        let mut children = entries
            .iter()
            .filter(|entry| entry.token.to_ascii_lowercase().starts_with(&prefix))
            .cloned()
            .collect::<Vec<_>>();
        if !children.is_empty() {
            children.push(parent.clone());
            children.truncate(MAX_VISIBLE);
            return children;
        }
    }
    let mut scored = entries
        .iter()
        .map(|entry| (entry, match_score(entry, &lowered)))
        .filter(|(_, score)| *score > 0)
        .collect::<Vec<_>>();
    scored.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut rows = scored
        .into_iter()
        .take(MAX_VISIBLE)
        .map(|(entry, _)| entry.clone())
        .collect::<Vec<_>>();
    if rows.is_empty() && lowered == "/" {
        rows.extend(entries.iter().take(MAX_VISIBLE).cloned());
    }
    rows
}
