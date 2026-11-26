//! Filesystem path confinement and write guards for the agent's file tools.
//!
//! Ported from `src/tool_execution.py` (`_is_sensitive_path`,
//! `_is_app_state_path`, `_is_hardlinked_regular_file`, `_resolve_tool_path`,
//! `_resolve_tool_path_in_workspace`, `vet_workspace`) and from
//! `src/agent_tools/filesystem_tools.py` (`_write_new_file_without_overwrite`,
//! `_EmptyBodyWouldTruncate`, `WriteFileTool`).
//!
//! All policy decisions are pure functions of an injected [`Candidate`] and a
//! caller-supplied [`PathPolicy`]. Nothing in the decision layer touches the
//! filesystem or an environment variable, so a test can pin every input,
//! including inode facts that would be awkward to manufacture on disk.
//!
//! The order of the denials is a security property, not a presentation detail:
//! a sensitive name is refused **before** an application-state location, which
//! is refused **before** a hard-link check, which is refused before containment
//! is even consulted. A path that satisfies several denials therefore reports
//! the one an attacker is least able to argue about, and no allow decision is
//! ever returned while any deny applies.

use std::{
    error::Error,
    fmt,
    fs::{self, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

/// Names that are refused wherever they appear in a path.
///
/// Mirrors `_SENSITIVE_BASENAMES`: matching is case-insensitive because on
/// Windows and default macOS `.SSH/AUTHORIZED_KEYS` opens the same file as the
/// lowercase spelling.
const SENSITIVE_NAMES: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".gitconfig",
    ".bashrc",
    ".bash_profile",
    ".bash_logout",
    ".zshrc",
    ".zprofile",
    ".zshenv",
    ".profile",
    ".tcshrc",
    ".cshrc",
    ".env",
    ".netrc",
];

/// Sensitive final components; mirrors `_SENSITIVE_FILE_PATTERNS`.
const SENSITIVE_FILE_NAMES: &[&str] = &[
    "authorized_keys",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "known_hosts",
];

/// The kind of directory entry a resolved path names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A socket, device, FIFO, or anything else that is neither.
    Other,
}

/// Inode facts read at a resolved path, supplied to the decision layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathFacts {
    /// What the entry is (Python's `stat.S_ISREG` / `os.path.isdir`).
    pub kind: EntryKind,
    /// The inode's link count (Python's `st_nlink`), when the platform can
    /// report it. `None` fails closed for files: see [`Self::is_hardlinked_file`].
    pub link_count: Option<u64>,
}

impl PathFacts {
    /// Whether this entry is a regular file with more than one hard link.
    ///
    /// An unknown link count on a regular file is treated as hard-linked: a
    /// policy that cannot inspect an inode must not allow that inode to be
    /// read or written.
    #[must_use]
    pub const fn is_hardlinked_file(&self) -> bool {
        match self.link_count {
            Some(count) => matches!(self.kind, EntryKind::File) && count > 1,
            None => matches!(self.kind, EntryKind::File),
        }
    }
}

/// A canonical path plus the inode facts needed by the deny decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The symlink-resolved absolute path (Python's `os.path.realpath`).
    pub canonical: PathBuf,
    /// Facts at `canonical`, or `None` when the path does not exist.
    pub facts: Option<PathFacts>,
}

/// A path that has passed [`classify_candidate`] or [`vet_workspace`].
///
/// The write primitives take this type rather than a bare `Path`, so a tool
/// cannot reach the filesystem without first going through the gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowedPath(PathBuf);

impl AllowedPath {
    /// The canonical path that was approved.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    /// Take ownership of the approved path.
    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

/// Roots and denylists supplied by the caller, never read from globals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathPolicy<'a> {
    /// Directories a tool path may land in; an active workspace replaces these.
    pub roots: &'a [PathBuf],
    /// Application-state roots that no tool path may enter.
    pub app_state_roots: &'a [PathBuf],
    /// Carve-outs inside `app_state_roots` that the application hands to the model.
    pub readable_roots: &'a [PathBuf],
    /// Home directory, when known. A workspace at or above it is too broad to
    /// bind; supplying this keeps the policy free of environment access.
    pub home_dir: Option<&'a Path>,
}

/// The typed verdict for a tool-supplied path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathVerdict {
    /// The path is allowed; the carrying value is the canonical path.
    Allowed(AllowedPath),
    /// The caller supplied an empty or whitespace-only path.
    Empty,
    /// The caller supplied a `..` component.
    Traversal,
    /// The path could not be canonicalized (missing, dangling link, permission).
    Unverifiable,
    /// A component matches the sensitive denylist.
    Sensitive,
    /// The path lies in application state and is not a readable carve-out.
    AppState,
    /// The path names a regular file with more than one link.
    HardLinked,
    /// The path does not land under any allowed root.
    OutsideRoot,
}

impl PathVerdict {
    /// Whether the path may be used.
    #[must_use]
    pub const fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed(_))
    }

    /// A stable, secret-free explanation, matching the Python `ValueError` text.
    #[must_use]
    pub const fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Allowed(_) => None,
            Self::Empty => Some("path is required"),
            Self::Traversal => Some("path contains a parent traversal"),
            Self::Unverifiable => Some("path could not be resolved"),
            Self::Sensitive => {
                Some("path is inside a sensitive directory or matches a sensitive filename")
            }
            Self::AppState => Some("path is inside the application state directory"),
            Self::HardLinked => Some("path is a hard-linked file"),
            Self::OutsideRoot => Some("path is outside the allowed roots"),
        }
    }
}

/// Port of `_is_sensitive_path`: any sensitive component or sensitive filename.
///
/// Matching is case-insensitive for the same reason as in Python: a
/// case-variant path reaches the same inode on a case-insensitive volume.
#[must_use]
pub fn is_sensitive_path(path: &Path) -> bool {
    let mut last = String::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            let folded = part.to_string_lossy().to_lowercase();
            if SENSITIVE_NAMES
                .iter()
                .chain(SENSITIVE_FILE_NAMES.iter())
                .any(|name| *name == folded)
            {
                return true;
            }
            last = folded;
        }
    }
    SENSITIVE_FILE_NAMES.contains(&last.as_str())
}

/// Component-wise containment, the equivalent of `os.path.commonpath`.
///
/// Used for allow decisions, so it deliberately does **not** fold case: a
/// distinct `/DATA` tree must not masquerade as a child of `/data` on a
/// case-sensitive filesystem. The caller passes a canonical path, so `.` and
/// `..` have already been resolved.
#[must_use]
pub fn within(path: &Path, root: &Path) -> bool {
    path == root || path.starts_with(root)
}

/// Deny-side containment with case folding, port of `_path_within_conservative`.
///
/// A deny rule that misses fails open, so a case variant of a protected root is
/// treated as inside it even on a case-sensitive filesystem.
#[must_use]
pub fn within_folded(path: &Path, root: &Path) -> bool {
    let fold = |component: Component<'_>| component.as_os_str().to_string_lossy().to_lowercase();
    let path: Vec<String> = path.components().map(fold).collect();
    let root: Vec<String> = root.components().map(fold).collect();
    path.len() >= root.len() && path.iter().zip(root.iter()).all(|(p, r)| p == r)
}

/// Port of `_is_app_state_path`, with the readable carve-outs injected.
#[must_use]
pub fn is_app_state_path(path: &Path, policy: &PathPolicy<'_>) -> bool {
    if !policy
        .app_state_roots
        .iter()
        .any(|root| within_folded(path, root))
    {
        return false;
    }
    !policy
        .readable_roots
        .iter()
        .any(|readable| within(path, readable))
}

/// Whether a path's spelling is a Windows drive or UNC share root.
///
/// Checked lexically so a `C:\` bind attempt is refused on every host, not only
/// when `Path` happens to recognize the prefix as a Windows prefix.
fn has_windows_root_shape(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('/', "\\");
    let trimmed = normalized.trim_end_matches('\\');
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("\\\\") {
        return rest.split('\\').filter(|part| !part.is_empty()).count() == 2;
    }
    false
}

/// Whether `path` is a filesystem root such as `/` or a Windows drive root.
///
/// Python detects these with `dirname(resolved) == resolved`; comparing
/// components rather than strings also catches drive prefixes and UNC roots
/// without a platform-specific list.
#[must_use]
pub fn is_filesystem_root(path: &Path) -> bool {
    let mut components = path.components();
    let first = components.next();
    let second = components.next();
    let third = components.next();
    matches!(
        (first, second, third),
        (Some(Component::RootDir | Component::Prefix(_)), None, None)
            | (Some(Component::Prefix(_)), Some(Component::RootDir), None)
    ) || path.parent().is_some_and(|parent| parent == path)
        || has_windows_root_shape(path)
}

/// Trim a raw path and resolve a relative path against its workspace or cwd.
///
/// A parent component is refused here rather than being allowed to resolve to
/// a symlink target outside the root: `..` is ambiguous until canonicalized,
/// and the fail-closed choice is to deny it.
///
/// # Errors
///
/// Returns [`PathVerdict::Empty`] for blank input and
/// [`PathVerdict::Traversal`] when a `..` component is present.
pub fn prepare_request(raw: &str, base: Option<&Path>) -> Result<PathBuf, PathVerdict> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PathVerdict::Empty);
    }
    let path = Path::new(trimmed);
    if path
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return Err(PathVerdict::Traversal);
    }
    Ok(base.map_or_else(|| path.to_path_buf(), |root| root.join(path)))
}

/// Apply the deny ordering to an already-canonicalized candidate.
///
/// The sequence is sensitive → application state → hard link → containment,
/// exactly as in `_resolve_tool_path` and `_resolve_tool_path_in_workspace`.
#[must_use]
pub fn classify_candidate(candidate: Option<Candidate>, policy: &PathPolicy<'_>) -> PathVerdict {
    let Some(candidate) = candidate else {
        return PathVerdict::Unverifiable;
    };
    if !candidate.canonical.is_absolute() {
        return PathVerdict::Unverifiable;
    }
    if is_sensitive_path(&candidate.canonical) {
        return PathVerdict::Sensitive;
    }
    if is_app_state_path(&candidate.canonical, policy) {
        return PathVerdict::AppState;
    }
    if candidate
        .facts
        .is_some_and(|facts| facts.is_hardlinked_file())
    {
        return PathVerdict::HardLinked;
    }
    if policy
        .roots
        .iter()
        .any(|root| within(&candidate.canonical, root))
    {
        return PathVerdict::Allowed(AllowedPath(candidate.canonical));
    }
    PathVerdict::OutsideRoot
}

/// Resolve a raw tool path through an injected filesystem resolver.
///
/// `resolver` is responsible for canonicalization and for reading inode facts;
/// see [`fs_candidate`] for the real implementation. Ordering matters: a
/// symlink is resolved *before* any deny check, so a link that points into a
/// sensitive directory or an application-state root is refused at the target,
/// and a dangling link (`resolver` returns `None`) fails closed.
#[must_use]
pub fn classify_request(
    raw: &str,
    base: Option<&Path>,
    policy: &PathPolicy<'_>,
    resolver: impl FnOnce(&Path) -> Option<Candidate>,
) -> PathVerdict {
    let prepared = match prepare_request(raw, base) {
        Ok(path) => path,
        Err(verdict) => return verdict,
    };
    classify_candidate(resolver(&prepared), policy)
}

/// The verdict for a requested workspace root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceVerdict {
    /// The root is usable; the carrying value is its canonical path.
    Accepted(AllowedPath),
    /// No usable path was supplied.
    Empty,
    /// A `..` component was supplied.
    Traversal,
    /// The path could not be canonicalized.
    Unverifiable,
    /// The path is not an existing directory.
    NotADirectory,
    /// The path is itself sensitive.
    Sensitive,
    /// The path is application state.
    AppState,
    /// The path is a filesystem root such as `/` or `C:\`.
    FilesystemRoot,
    /// The path is the home directory or one of its ancestors.
    ForbiddenRoot,
}

impl WorkspaceVerdict {
    /// Whether the root may be bound.
    #[must_use]
    pub const fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted(_))
    }

    /// A stable, secret-free explanation.
    #[must_use]
    pub const fn reason(&self) -> Option<&'static str> {
        match self {
            Self::Accepted(_) => None,
            Self::Empty => Some("workspace path is required"),
            Self::Traversal => Some("workspace path contains a parent traversal"),
            Self::Unverifiable => Some("workspace path could not be resolved"),
            Self::NotADirectory => Some("workspace is not a directory"),
            Self::Sensitive => Some("workspace is a sensitive directory"),
            Self::AppState => Some("workspace is the application state directory"),
            Self::FilesystemRoot => Some("workspace is a filesystem root"),
            Self::ForbiddenRoot => Some("workspace is a home directory or its ancestor"),
        }
    }
}

/// Port of `vet_workspace`, with the filesystem facts injected.
///
/// A root is vetted before it is bound: the empty-path search root is the
/// workspace itself, so a sensitive or overly broad root would be reachable
/// without ever resolving a model-supplied path. Filesystem roots are refused
/// because binding `/` makes every absolute path "inside" the workspace; a
/// home directory is refused for the same reason.
#[must_use]
pub fn vet_workspace(
    raw: &str,
    candidate: Option<Candidate>,
    policy: &PathPolicy<'_>,
) -> WorkspaceVerdict {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return WorkspaceVerdict::Empty;
    }
    if Path::new(trimmed)
        .components()
        .any(|component| component == Component::ParentDir)
    {
        return WorkspaceVerdict::Traversal;
    }
    // Roots are refused from the lexical path, before any entry facts: a
    // `C:\` or UNC root need not be an absolute path on the host platform to
    // be rejected as a bind target.
    if is_filesystem_root(Path::new(trimmed)) {
        return WorkspaceVerdict::FilesystemRoot;
    }
    let Some(candidate) = candidate else {
        return WorkspaceVerdict::Unverifiable;
    };
    if !candidate.canonical.is_absolute() {
        return WorkspaceVerdict::Unverifiable;
    }
    let Some(facts) = candidate.facts else {
        return WorkspaceVerdict::Unverifiable;
    };
    if facts.kind != EntryKind::Directory {
        return WorkspaceVerdict::NotADirectory;
    }
    if is_sensitive_path(&candidate.canonical) {
        return WorkspaceVerdict::Sensitive;
    }
    if is_app_state_path(&candidate.canonical, policy) {
        return WorkspaceVerdict::AppState;
    }
    if is_filesystem_root(&candidate.canonical) {
        return WorkspaceVerdict::FilesystemRoot;
    }
    if let Some(home) = policy.home_dir
        && within_folded(home, &candidate.canonical)
    {
        return WorkspaceVerdict::ForbiddenRoot;
    }
    WorkspaceVerdict::Accepted(AllowedPath(candidate.canonical))
}

/// Read the link count of a regular file, if the platform exposes it.
#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the non-unix arm must return None so files fail closed there"
)]
fn link_count(metadata: &fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.nlink())
}

/// `std` exposes no link count on non-POSIX platforms, so files there fail closed.
#[cfg(not(unix))]
fn link_count(_metadata: &fs::Metadata) -> Option<u64> {
    None
}

/// Resolve the longest existing ancestor, returning it with the missing tail.
///
/// `std::fs::canonicalize` requires the whole path to exist, unlike Python's
/// `os.path.realpath`; write tools legitimately receive paths for new files.
fn canonical_ancestor(path: &Path) -> Option<(PathBuf, Vec<PathBuf>)> {
    let mut tail = Vec::new();
    let mut current = path;
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            tail.reverse();
            return Some((canonical, tail));
        }
        let name = current.file_name()?.to_os_string();
        let parent = current.parent()?;
        if parent == current {
            return None;
        }
        tail.push(PathBuf::from(name));
        current = parent;
    }
}

/// Resolve a path with `realpath` semantics and read inode facts without following links.
///
/// An unresolved symlink in the non-existing tail fails closed, as does any
/// path whose ancestor chain cannot be resolved. `symlink_metadata` on the
/// *canonical* path means the facts describe the target rather than a link
/// swapped at the original pathname.
#[must_use]
pub fn fs_candidate(path: &Path) -> Option<Candidate> {
    let lexical = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let (ancestor, tail) = canonical_ancestor(&lexical)?;
    let mut walked = ancestor.clone();
    for part in &tail {
        walked.push(part);
        if fs::symlink_metadata(&walked).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return None;
        }
    }
    let canonical = tail
        .into_iter()
        .fold(ancestor, |base, part| base.join(part));
    let facts = fs::symlink_metadata(&canonical).ok().map(|metadata| {
        let kind = if metadata.is_dir() {
            EntryKind::Directory
        } else if metadata.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        PathFacts {
            kind,
            link_count: link_count(&metadata),
        }
    });
    Some(Candidate { canonical, facts })
}

/// What a filesystem write must do after the empty-body guard passes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteAction {
    /// Open an existing target, check it again, and replace its contents.
    Overwrite,
    /// Write a fresh stage file and publish it with an atomic hard link.
    StageAndPublish,
    /// Create an empty target exclusively, never writing through it.
    CreateEmptyExclusive,
    /// Nothing is at risk and nothing was requested: leave the target alone.
    NoOp,
}

/// A refused empty body, carrying the byte count it would have destroyed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyBodyWouldTruncate {
    /// The approved path that would have been truncated.
    pub path: AllowedPath,
    /// Its size at the moment of refusal.
    pub existing_bytes: u64,
}

impl EmptyBodyWouldTruncate {
    /// The explicit JSON call the model can resend to clear the file on purpose.
    ///
    /// Quotes, backslashes, and control characters are escaped so the
    /// suggestion stays valid JSON even for unusual filenames.
    #[must_use]
    pub fn explicit_clear_call(&self) -> String {
        let mut out = String::from("{\"path\": \"");
        for ch in self.path.as_path().to_string_lossy().chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c < '\u{20}' => {
                    out.push_str("\\u00");
                    let value = u32::from(c);
                    for shift in [4, 0] {
                        let digit = (value >> shift) & 0xf;
                        out.push(char::from_digit(digit, 16).unwrap_or('0'));
                    }
                }
                c => out.push(c),
            }
        }
        out.push_str("\", \"content\": \"\"}");
        out
    }
}

/// The result of applying `_EmptyBodyWouldTruncate` to a write request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteVerdict {
    /// The write may proceed with this action.
    Allowed(WriteAction),
    /// An undeclared empty body would destroy bytes at the target.
    WouldTruncate(EmptyBodyWouldTruncate),
}

/// Pure port of the write guard in `WriteFileTool.execute`.
///
/// Only the fenced inline-JSON form can declare an empty file (`declared_clear`):
/// a text call with no body is indistinguishable from a parser that dropped
/// the content. `existing_bytes` is taken from metadata, never from a decoded
/// read, so a non-UTF-8 file is refused on its size rather than looking empty.
#[must_use]
pub fn classify_write(
    path: &AllowedPath,
    body: &str,
    declared_clear: bool,
    existing_bytes: Option<u64>,
) -> WriteVerdict {
    if body.trim().is_empty() && !declared_clear {
        return match existing_bytes {
            Some(size) if size > 0 => WriteVerdict::WouldTruncate(EmptyBodyWouldTruncate {
                path: path.clone(),
                existing_bytes: size,
            }),
            Some(_) => WriteVerdict::Allowed(WriteAction::NoOp),
            None if body.is_empty() => WriteVerdict::Allowed(WriteAction::CreateEmptyExclusive),
            None => WriteVerdict::Allowed(WriteAction::StageAndPublish),
        };
    }
    WriteVerdict::Allowed(WriteAction::Overwrite)
}

/// A failure while performing an approved write.
#[derive(Debug)]
pub enum WriteError {
    /// A filesystem operation failed.
    Io(io::Error),
    /// The refusal produced by [`classify_write`].
    EmptyBodyWouldTruncate(EmptyBodyWouldTruncate),
    /// Another writer created the destination after the guard checked it.
    DestinationExists,
    /// The open target was hard-linked or was not a regular file.
    UnsafeTarget,
    /// The target exists but is not a regular file.
    NotARegularFile,
}

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "filesystem error: {error}"),
            Self::EmptyBodyWouldTruncate(guard) => write!(
                f,
                "refused to write an empty body over {} — it holds {} bytes, which the write would have destroyed, so the file is unchanged. To clear it on purpose, resend with an explicit empty content: {}",
                guard.path.as_path().display(),
                guard.existing_bytes,
                guard.explicit_clear_call()
            ),
            Self::DestinationExists => {
                f.write_str("destination was created by another writer after the check")
            }
            Self::UnsafeTarget => f.write_str("target is a hard-linked file"),
            Self::NotARegularFile => f.write_str("target is not a regular file"),
        }
    }
}

impl Error for WriteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for WriteError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<EmptyBodyWouldTruncate> for WriteError {
    fn from(guard: EmptyBodyWouldTruncate) -> Self {
        Self::EmptyBodyWouldTruncate(guard)
    }
}

/// A collision-resistant-enough staging name; `create_new` is the real guard.
fn staging_path(directory: &Path, destination: &Path, body: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let mut hasher = DefaultHasher::new();
    destination.hash(&mut hasher);
    body.hash(&mut hasher);
    nanos.hash(&mut hasher);
    process::id().hash(&mut hasher);
    directory.join(format!(
        ".odysseus-write-{}-{:x}-{:x}.tmp",
        process::id(),
        nanos,
        hasher.finish()
    ))
}

fn write_stage(stage: &Path, destination: &Path, body: &str) -> Result<(), WriteError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(stage)?;
    file.write_all(body.as_bytes())?;
    drop(file);
    fs::hard_link(stage, destination).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            WriteError::DestinationExists
        } else {
            WriteError::Io(error)
        }
    })
}

/// Publish a new file without exposing a writable placeholder at its path.
///
/// The body goes to a fresh file beside the destination; the atomic hard link
/// into place fails if another writer created the destination meanwhile. This
/// is why an empty body can never clobber a file that appeared after the size
/// check. The stage is removed on both the success and failure paths.
///
/// # Errors
///
/// Returns [`WriteError::Io`] if staging, linking, or cleanup fails, and
/// [`WriteError::DestinationExists`] if the destination appeared meanwhile.
pub fn stage_and_publish(path: &AllowedPath, body: &str) -> Result<(), WriteError> {
    let destination = path.as_path();
    let directory = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let stage = staging_path(directory, destination, body);
    let outcome = write_stage(&stage, destination, body);
    let cleanup = fs::remove_file(&stage);
    outcome?;
    cleanup?;
    Ok(())
}

/// Create an empty file exclusively, without ever writing through it.
///
/// # Errors
///
/// Returns [`WriteError::DestinationExists`] if the path appeared after the
/// guard checked it, or [`WriteError::Io`] for any other creation failure.
pub fn create_empty_exclusive(path: &AllowedPath) -> Result<(), WriteError> {
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path.as_path())
    {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(WriteError::DestinationExists)
        }
        Err(error) => Err(error.into()),
    }
}

/// Replace an existing file after re-checking the *open* inode.
///
/// The file is opened without truncation, so the descriptor pins the inode
/// before its link count is re-checked; a symlink swapped at the pathname after
/// classification cannot redirect this write. Only after the check does the
/// descriptor get truncated and rewritten.
///
/// # Errors
///
/// Returns [`WriteError::UnsafeTarget`] if the open inode is hard-linked or is
/// not a regular file, and [`WriteError::Io`] for open or write failures.
pub fn overwrite_checked(path: &AllowedPath, body: &str) -> Result<(), WriteError> {
    let mut file = OpenOptions::new().write(true).open(path.as_path())?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || link_count(&metadata).is_none_or(|count| count > 1) {
        return Err(WriteError::UnsafeTarget);
    }
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(body.as_bytes())?;
    Ok(())
}

/// Perform an approved write, returning the action actually taken.
///
/// Callers must obtain `path` from [`classify_request`] or [`vet_workspace`];
/// the `AllowedPath` parameter is what makes an unconfined write
/// unrepresentable. Parent directories are created before the write, as in
/// Python's `WriteFileTool`.
///
/// # Errors
///
/// Returns [`WriteError::EmptyBodyWouldTruncate`] when an undeclared empty
/// body would destroy bytes, [`WriteError::DestinationExists`] when another
/// writer won the race, [`WriteError::NotARegularFile`] or
/// [`WriteError::UnsafeTarget`] for an unsuitable target, and
/// [`WriteError::Io`] for other filesystem failures.
pub fn apply_write(
    path: &AllowedPath,
    body: &str,
    declared_clear: bool,
) -> Result<WriteAction, WriteError> {
    let existing_bytes = match fs::metadata(path.as_path()) {
        Ok(metadata) if metadata.is_file() => Some(metadata.len()),
        Ok(_) => return Err(WriteError::NotARegularFile),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let action = match classify_write(path, body, declared_clear, existing_bytes) {
        WriteVerdict::WouldTruncate(guard) => return Err(guard.into()),
        WriteVerdict::Allowed(action) => action,
    };
    if let Some(parent) = path.as_path().parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    match action {
        WriteAction::Overwrite => overwrite_checked(path, body)?,
        WriteAction::StageAndPublish => stage_and_publish(path, body)?,
        WriteAction::CreateEmptyExclusive => create_empty_exclusive(path)?,
        WriteAction::NoOp => {}
    }
    Ok(action)
}
