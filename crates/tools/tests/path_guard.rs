//! Integration coverage for filesystem path confinement and write guards
//! (T0610–T0612).
//!
//! Every assertion is a port of a Python test in
//! `tests/test_workspace_confine.py`, `tests/test_agent_state_dir_confinement.py`,
//! or `tests/test_write_file_empty_body.py`. Real filesystem cases use a unique
//! temporary directory derived from the process id and the test name; a guard
//! removes it on both the success and panic paths. No external crate is used.

use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process,
    time::{SystemTime, UNIX_EPOCH},
};

use odysseus_tools::path_guard::{
    AllowedPath, Candidate, EmptyBodyWouldTruncate, EntryKind, PathFacts, PathPolicy, PathVerdict,
    WorkspaceVerdict, WriteAction, WriteError, WriteVerdict, apply_write, classify_candidate,
    classify_request, classify_write, fs_candidate, is_filesystem_root, is_sensitive_path,
    overwrite_checked, stage_and_publish, vet_workspace, within, within_folded,
};

/// A per-test scratch directory that is always removed.
struct TempDir {
    root: PathBuf,
}

impl TempDir {
    #[expect(
        clippy::expect_used,
        reason = "test fixture setup must fail loudly when a scratch directory cannot be created"
    )]
    fn new(name: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock is after the epoch")
            .as_nanos();
        let root = env::temp_dir().join(format!(
            "odysseus-path-guard-{}-{name}-{nanos:x}",
            process::id()
        ));
        if root.exists() {
            fs::remove_dir_all(&root).expect("stale scratch directory is removable");
        }
        fs::create_dir_all(&root).expect("scratch directory is creatable");
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn policy<'a>(
    roots: &'a [PathBuf],
    state: &'a [PathBuf],
    readable: &'a [PathBuf],
    home: Option<&'a Path>,
) -> PathPolicy<'a> {
    PathPolicy {
        roots,
        app_state_roots: state,
        readable_roots: readable,
        home_dir: home,
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "test helper supplies the Option<Candidate> consumed by the injected resolver API"
)]
fn candidate(path: &Path, kind: EntryKind, links: u64) -> Option<Candidate> {
    Some(Candidate {
        canonical: path.to_path_buf(),
        facts: Some(PathFacts {
            kind,
            link_count: Some(links),
        }),
    })
}

#[expect(
    clippy::expect_used,
    reason = "the assertion above pins the variant; this only unwraps the payload"
)]
fn approved(verdict: PathVerdict, context: &str) -> AllowedPath {
    assert!(verdict.is_allowed(), "{context}: {verdict:?}");
    match verdict {
        PathVerdict::Allowed(path) => Some(path),
        _ => None,
    }
    .expect("asserted allowed above")
}

#[expect(
    clippy::expect_used,
    reason = "the assertion above pins the variant; this only unwraps the payload"
)]
fn accepted(verdict: WorkspaceVerdict, context: &str) -> AllowedPath {
    assert!(verdict.is_accepted(), "{context}: {verdict:?}");
    match verdict {
        WorkspaceVerdict::Accepted(path) => Some(path),
        _ => None,
    }
    .expect("asserted accepted above")
}

#[expect(
    clippy::expect_used,
    reason = "the assertion above pins the variant; this only borrows the payload"
)]
fn refused(outcome: &Result<WriteAction, WriteError>) -> &EmptyBodyWouldTruncate {
    assert!(
        matches!(outcome, Err(WriteError::EmptyBodyWouldTruncate(_))),
        "an undeclared empty body must be refused: {outcome:?}"
    );
    match outcome {
        Err(WriteError::EmptyBodyWouldTruncate(guard)) => Some(guard),
        _ => None,
    }
    .expect("asserted the truncation variant above")
}

fn allowed(policy: &PathPolicy<'_>, base: &Path, raw: &str) -> AllowedPath {
    approved(
        classify_request(raw, Some(base), policy, fs_candidate),
        &format!("expected an allowed path for {raw:?}"),
    )
}

// ── T0610: sensitive denylist ─────────────────────────────────────────────

#[test]
fn sensitive_denylist_matches_python_names_and_case_variants() {
    for path in [
        "/ws/.ssh/authorized_keys",
        "/ws/.gnupg/key",
        "/ws/.gitconfig",
        "/ws/.bashrc",
        "/ws/.zshrc",
        "/ws/.profile",
        "/ws/.env",
        "/ws/.netrc",
        "/ws/id_rsa",
        "/ws/id_ed25519",
        "/ws/id_ecdsa",
        "/ws/known_hosts",
        "/ws/authorized_keys",
        "/ws/sub/.SSH/AUTHORIZED_KEYS",
        "/ws/SUB/ID_RSA",
        "/ws/Sub/.Env",
    ] {
        assert!(is_sensitive_path(Path::new(path)), "{path}");
    }
    for path in [
        "/ws/notes.txt",
        "/ws/id_rsa_backup",
        "/ws/ssh/keys",
        "/ws/env",
        "/ws/.sshkeys",
        "/ws/deep/dir/README.md",
    ] {
        assert!(!is_sensitive_path(Path::new(path)), "{path}");
    }
}

#[test]
fn pure_containment_matches_commonpath_semantics() {
    let root = Path::new("/ws/project");
    assert!(within(Path::new("/ws/project"), root));
    assert!(within(Path::new("/ws/project/a/b.txt"), root));
    assert!(!within(Path::new("/ws/projected"), root));
    assert!(!within(Path::new("/ws"), root));

    // Deny-side containment folds case so a case-variant state root cannot slip
    // through; allow-side containment does not fold, so /DATA is not in /data.
    assert!(within_folded(
        Path::new("/DATA/sessions.json"),
        Path::new("/data")
    ));
    assert!(!within(
        Path::new("/DATA/sessions.json"),
        Path::new("/data")
    ));
}

#[test]
fn empty_and_parent_traversal_are_refused_before_resolution() {
    let scratch = TempDir::new("empty-and-traversal");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    for raw in ["", "   ", "\t\n"] {
        assert_eq!(
            classify_request(raw, Some(&ws), &policy, fs_candidate),
            PathVerdict::Empty,
            "{raw:?}"
        );
    }
    // Even though the resolver would approve whatever it is given, the lexical
    // guard must reject `..` before any filesystem call.
    let applier = |_path: &Path| candidate(&ws, EntryKind::Directory, 1);
    assert_eq!(
        classify_request("../../etc/passwd", Some(&ws), &policy, applier),
        PathVerdict::Traversal
    );
}

// ── T0610: denial ordering ────────────────────────────────────────────────

#[test]
fn sensitive_beats_app_state_beats_hardlink() {
    let scratch = TempDir::new("deny-ordering");
    let ws = scratch.path().join("ws");
    let state = scratch.path().join("data");
    fs::create_dir(&ws).expect("workspace");
    fs::create_dir(&state).expect("state root");
    let roots = [ws.clone()];
    let state_roots = [state.clone()];
    let readable = [];
    let policy = policy(&roots, &state_roots, &readable, None);

    // A sensitive name inside application state with two links: the first
    // denial wins, as in `_is_denied_tool_path` / `_resolve_tool_path`.
    let both = state.join(".ssh").join("id_rsa");
    assert_eq!(
        classify_candidate(candidate(&both, EntryKind::File, 2), &policy),
        PathVerdict::Sensitive
    );

    // Application state with two links reports state, not the link.
    let state_link = state.join("sessions.json");
    assert_eq!(
        classify_candidate(candidate(&state_link, EntryKind::File, 2), &policy),
        PathVerdict::AppState
    );

    // A case variant of the state root is still state (deny-side casefold).
    let shouty = scratch.path().join("DATA").join("SESSIONS.JSON");
    assert_eq!(
        classify_candidate(candidate(&shouty, EntryKind::File, 2), &policy),
        PathVerdict::AppState
    );

    // Outside the roots, a hard-linked file still reports the link.
    let escaped = scratch.path().join("outside").join("alias.txt");
    assert_eq!(
        classify_candidate(candidate(&escaped, EntryKind::File, 2), &policy),
        PathVerdict::HardLinked
    );

    // A single-link file outside the roots is refused only at containment.
    assert_eq!(
        classify_candidate(candidate(&escaped, EntryKind::File, 1), &policy),
        PathVerdict::OutsideRoot
    );
}

#[test]
fn readable_carve_out_inside_state_is_not_app_state() {
    let scratch = TempDir::new("state-carve-out");
    let state = scratch.path().join("data");
    let readable_dir = state.join("agent_workspace");
    fs::create_dir_all(&readable_dir).expect("readable carve-out");
    let roots = [readable_dir.clone()];
    let state_roots = [state.clone()];
    let readable = [readable_dir.clone()];
    let policy = policy(&roots, &state_roots, &readable, None);

    let visible = readable_dir.join("note.txt");
    let verdict = classify_candidate(candidate(&visible, EntryKind::File, 1), &policy);
    let path = approved(verdict, "a readable carve-out must be allowed");
    assert_eq!(path.as_path(), visible);
    let hidden = state.join("settings.json");
    assert_eq!(
        classify_candidate(candidate(&hidden, EntryKind::File, 1), &policy),
        PathVerdict::AppState
    );
}

// ── T0610: real filesystem confinement ────────────────────────────────────

#[test]
fn relative_and_absolute_paths_inside_the_workspace_are_allowed() {
    let scratch = TempDir::new("workspace-containment");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    fs::write(ws.join("a.txt"), "x").expect("seed file");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    let relative = classify_request("a.txt", Some(&ws), &policy, fs_candidate);
    let absolute = classify_request(
        ws.join("a.txt").to_str().expect("utf-8 path"),
        Some(&ws),
        &policy,
        fs_candidate,
    );
    let expected = fs::canonicalize(ws.join("a.txt")).expect("canonical seed file");
    for verdict in [relative, absolute] {
        assert!(verdict.is_allowed());
        assert_eq!(verdict.reason(), None);
        let path = approved(verdict, "a path inside the workspace must be allowed");
        assert_eq!(path.as_path(), expected);
    }

    let outside = scratch.path().join("outside");
    fs::create_dir(&outside).expect("outside directory");
    let escaped = classify_request(
        outside.join("secret.txt").to_str().expect("utf-8 path"),
        Some(&ws),
        &policy,
        fs_candidate,
    );
    assert_eq!(escaped, PathVerdict::OutsideRoot);
    assert_eq!(escaped.reason(), Some("path is outside the allowed roots"));
}

#[test]
fn hardlink_to_a_file_outside_the_workspace_is_denied_inside_it() {
    let scratch = TempDir::new("external-hardlink");
    let ws = scratch.path().join("ws");
    let outside = scratch.path().join("outside");
    fs::create_dir(&ws).expect("workspace");
    fs::create_dir(&outside).expect("outside directory");
    let secret = outside.join("secret.txt");
    fs::write(&secret, "LIVE_ADMIN_SESSION\n").expect("source file");
    // The pathname says `ws/notes.txt`; the inode is still the secret file.
    let alias = ws.join("notes.txt");
    fs::hard_link(&secret, &alias).expect("hardlink is supported on this filesystem");
    assert_eq!(fs::metadata(&alias).expect("alias metadata").nlink(), 2);

    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let verdict = classify_request("notes.txt", Some(&ws), &policy, fs_candidate);
    assert_eq!(verdict, PathVerdict::HardLinked);
    assert_eq!(verdict.reason(), Some("path is a hard-linked file"));
}

#[test]
fn benign_hardlink_between_two_workspace_files_is_intentionally_rejected() {
    let scratch = TempDir::new("benign-hardlink");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let original = ws.join("original.txt");
    fs::write(&original, "benign\n").expect("original");
    let alias = ws.join("copy.txt");
    fs::hard_link(&original, &alias).expect("hardlink is supported on this filesystem");

    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    assert_eq!(
        classify_request("copy.txt", Some(&ws), &policy, fs_candidate),
        PathVerdict::HardLinked
    );
}

#[test]
fn symlink_escape_and_dangling_symlink_fail_closed() {
    let scratch = TempDir::new("symlinks");
    let ws = scratch.path().join("ws");
    let outside = scratch.path().join("outside");
    fs::create_dir(&ws).expect("workspace");
    fs::create_dir(&outside).expect("outside directory");
    fs::write(outside.join("secret.txt"), "nope").expect("outside secret");
    std::os::unix::fs::symlink(&outside, ws.join("shortcut")).expect("symlink");

    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let escape = classify_request("shortcut/secret.txt", Some(&ws), &policy, fs_candidate);
    assert_eq!(escape, PathVerdict::OutsideRoot);

    std::os::unix::fs::symlink(outside.join("missing-target"), ws.join("dangling"))
        .expect("dangling symlink");
    assert_eq!(
        classify_request("dangling", Some(&ws), &policy, fs_candidate),
        PathVerdict::Unverifiable
    );
}

#[test]
fn a_path_that_does_not_exist_yet_is_still_confinable() {
    let scratch = TempDir::new("new-file-path");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    let verdict = classify_request("new/file.txt", Some(&ws), &policy, fs_candidate);
    let path = approved(
        verdict,
        "a new file inside the workspace must be approvable",
    );
    assert_eq!(path.as_path(), ws.join("new/file.txt"));
}

// ── T0611: vet_workspace ──────────────────────────────────────────────────

#[test]
fn vet_workspace_accepts_a_normal_directory() {
    let scratch = TempDir::new("vet-accept");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    let verdict = vet_workspace(ws.to_str().expect("utf-8 path"), fs_candidate(&ws), &policy);
    assert!(verdict.is_accepted());
    assert_eq!(verdict.reason(), None);
    let path = accepted(verdict, "a normal directory must be accepted");
    assert_eq!(
        path.as_path(),
        fs::canonicalize(&ws).expect("canonical workspace")
    );
}

#[test]
fn vet_workspace_refuses_filesystem_roots() {
    let scratch = TempDir::new("vet-roots");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    let dir = candidate(Path::new("/"), EntryKind::Directory, 1);
    assert!(is_filesystem_root(Path::new("/")));
    assert_eq!(
        vet_workspace("/", dir, &policy),
        WorkspaceVerdict::FilesystemRoot
    );
    assert_eq!(
        vet_workspace("/", fs_candidate(Path::new("/")), &policy),
        WorkspaceVerdict::FilesystemRoot
    );
    // Windows drive and UNC roots are caught by the same rule, without a
    // platform-specific list; no filesystem access is involved.
    let drive = candidate(Path::new(r"C:\"), EntryKind::Directory, 1);
    assert_eq!(
        vet_workspace(r"C:\", drive, &policy),
        WorkspaceVerdict::FilesystemRoot
    );
    let unc = candidate(Path::new(r"\\server\share"), EntryKind::Directory, 1);
    assert_eq!(
        vet_workspace(r"\\server\share", unc, &policy),
        WorkspaceVerdict::FilesystemRoot
    );
    // A normal (non-root) workspace is not affected by the root denial.
    assert!(
        vet_workspace(ws.to_str().expect("utf-8 path"), fs_candidate(&ws), &policy).is_accepted()
    );
}

#[test]
fn vet_workspace_refuses_the_home_directory_and_its_ancestors() {
    let scratch = TempDir::new("vet-home");
    let home = scratch.path().join("home").join("alice");
    let project = home.join("project");
    fs::create_dir_all(&project).expect("home and project");
    let roots = [project.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, Some(&home));

    assert_eq!(
        vet_workspace(
            home.to_str().expect("path"),
            candidate(&home, EntryKind::Directory, 1),
            &policy
        ),
        WorkspaceVerdict::ForbiddenRoot
    );
    let parent = home.parent().expect("home has a parent");
    assert_eq!(
        vet_workspace(
            parent.to_str().expect("path"),
            candidate(parent, EntryKind::Directory, 1),
            &policy
        ),
        WorkspaceVerdict::ForbiddenRoot
    );
    assert!(
        vet_workspace(
            project.to_str().expect("path"),
            fs_candidate(&project),
            &policy
        )
        .is_accepted(),
        "a project inside the home directory is still bindable"
    );
}

#[test]
fn vet_workspace_refuses_sensitive_state_nondir_empty_and_traversal() {
    let scratch = TempDir::new("vet-rejects");
    let ssh = scratch.path().join(".ssh");
    let state = scratch.path().join("data");
    let file = scratch.path().join("a.txt");
    fs::create_dir(&ssh).expect("sensitive directory");
    fs::create_dir(&state).expect("state root");
    fs::write(&file, "x").expect("plain file");
    let roots = [ssh.clone()];
    let state_roots = [state.clone()];
    let readable = [];
    let policy = policy(&roots, &state_roots, &readable, None);

    assert_eq!(
        vet_workspace(ssh.to_str().expect("path"), fs_candidate(&ssh), &policy),
        WorkspaceVerdict::Sensitive
    );
    assert_eq!(
        vet_workspace(state.to_str().expect("path"), fs_candidate(&state), &policy),
        WorkspaceVerdict::AppState
    );
    assert_eq!(
        vet_workspace(file.to_str().expect("path"), fs_candidate(&file), &policy),
        WorkspaceVerdict::NotADirectory
    );
    assert_eq!(
        vet_workspace(
            scratch.path().join("absent").to_str().expect("path"),
            fs_candidate(&scratch.path().join("absent")),
            &policy
        ),
        WorkspaceVerdict::Unverifiable
    );
    assert_eq!(vet_workspace("", None, &policy), WorkspaceVerdict::Empty);
    assert_eq!(vet_workspace("   ", None, &policy), WorkspaceVerdict::Empty);
    assert_eq!(
        vet_workspace("../escape", None, &policy),
        WorkspaceVerdict::Traversal
    );
    assert_eq!(
        WorkspaceVerdict::FilesystemRoot.reason(),
        Some("workspace is a filesystem root")
    );
}

// ── T0612: the empty-body guard ───────────────────────────────────────────

const RECIPE: &str = "# Classic banana cake\n\nMash 3 bananas. Bake 180C for 1 hour.\n";

#[test]
fn empty_body_over_a_file_with_bytes_is_refused_and_the_file_survives() {
    let scratch = TempDir::new("empty-body-refused");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let path = ws.join("classic-banana-cake.md");
    fs::write(&path, RECIPE).expect("seed recipe");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "classic-banana-cake.md");

    // Text form: path only, no content section, is what a parser failure leaves.
    let outcome = apply_write(&approved, "", false);
    let guard = refused(&outcome);
    assert_eq!(guard.existing_bytes, RECIPE.len() as u64);
    assert!(guard.explicit_clear_call().contains("\"content\": \"\""));
    let message = outcome.unwrap_err().to_string();
    assert!(message.contains(&RECIPE.len().to_string()), "{message}");
    assert_eq!(fs::read_to_string(&path).expect("recipe survives"), RECIPE);
    assert_eq!(
        fs::read_dir(&ws).expect("directory listing").count(),
        1,
        "the refusal must create no staging file"
    );
}

#[test]
fn non_utf8_target_is_refused_on_its_size_not_on_a_decoded_read() {
    let scratch = TempDir::new("binary-target");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let binary = b"\xc3\xa9\xe8\xaf\xad\xff\xfe\x00binary-ish payload";
    fs::write(ws.join("binary.dat"), binary).expect("binary seed");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "binary.dat");

    let outcome = apply_write(&approved, "", false);
    let guard = refused(&outcome);
    assert_eq!(guard.existing_bytes, binary.len() as u64);
    assert_eq!(
        fs::read(ws.join("binary.dat")).expect("bytes survive"),
        binary
    );
}

#[test]
fn guard_decisions_cover_every_documented_shape() {
    let scratch = TempDir::new("guard-decisions");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "target.md");

    let refused = classify_write(&approved, "   \n  ", false, Some(RECIPE.len() as u64));
    assert!(
        matches!(refused, WriteVerdict::WouldTruncate(guard) if guard.existing_bytes == RECIPE.len() as u64)
    );

    assert_eq!(
        classify_write(&approved, "", true, Some(RECIPE.len() as u64)),
        WriteVerdict::Allowed(WriteAction::Overwrite),
        "an explicit empty content is a declaration, not a lost body"
    );
    assert_eq!(
        classify_write(&approved, "  \t ", true, Some(3)),
        WriteVerdict::Allowed(WriteAction::Overwrite),
        "explicit whitespace content must be preserved"
    );
    assert_eq!(
        classify_write(&approved, "", false, Some(0)),
        WriteVerdict::Allowed(WriteAction::NoOp)
    );
    assert_eq!(
        classify_write(&approved, "", false, None),
        WriteVerdict::Allowed(WriteAction::CreateEmptyExclusive)
    );
    assert_eq!(
        classify_write(&approved, "   \n\t", false, None),
        WriteVerdict::Allowed(WriteAction::StageAndPublish)
    );
    assert_eq!(
        classify_write(&approved, "real body", false, Some(9)),
        WriteVerdict::Allowed(WriteAction::Overwrite)
    );
}

#[test]
fn explicit_clear_suggestion_is_valid_for_a_path_with_quotes() {
    let scratch = TempDir::new("quoted-path");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let path = ws.join("recipe\"draft.md");
    fs::write(&path, RECIPE).expect("seed recipe");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "recipe\"draft.md");

    let outcome = apply_write(&approved, "", false);
    let guard = refused(&outcome);
    let suggestion = guard.explicit_clear_call();
    assert_eq!(
        suggestion,
        format!(
            "{{\"path\": \"{}\", \"content\": \"\"}}",
            path.to_str().expect("utf-8 path").replace('"', "\\\"")
        )
    );
    // The exact text printed in the refusal works when used as the next call.
    let cleared = apply_write(&approved, "", true).expect("explicit clear succeeds");
    assert_eq!(cleared, WriteAction::Overwrite);
    assert_eq!(fs::metadata(&path).expect("cleared file").len(), 0);
}

#[test]
fn empty_and_whitespace_bodies_on_new_paths_create_exactly_the_requested_bytes() {
    let scratch = TempDir::new("new-empty-files");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);

    let empty_path = allowed(&policy, &ws, "empty.md");
    assert_eq!(
        apply_write(&empty_path, "", false).expect("empty file creation"),
        WriteAction::CreateEmptyExclusive
    );
    assert_eq!(
        fs::metadata(empty_path.as_path())
            .expect("empty file")
            .len(),
        0
    );

    let whitespace = "   \n\t";
    let staged_path = allowed(&policy, &ws, "whitespace.md");
    assert_eq!(
        apply_write(&staged_path, whitespace, false).expect("staged whitespace"),
        WriteAction::StageAndPublish
    );
    assert_eq!(
        fs::read_to_string(staged_path.as_path()).expect("whitespace content"),
        whitespace
    );
    assert_eq!(
        fs::read_dir(&ws).expect("listing").count(),
        2,
        "no stage files remain"
    );

    let existing_empty = allowed(&policy, &ws, "empty.md");
    assert_eq!(
        apply_write(&existing_empty, "", false).expect("no-op on an empty file"),
        WriteAction::NoOp
    );
}

#[test]
fn staged_publish_is_atomic_and_never_overwrites_a_concurrent_destination() {
    let scratch = TempDir::new("staged-publish");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "published.txt");

    // Simulate a competing writer creating the destination after the guard.
    fs::write(approved.as_path(), "concurrent update").expect("competing writer");
    assert!(matches!(
        stage_and_publish(&approved, "staged body"),
        Err(WriteError::DestinationExists)
    ));
    assert_eq!(
        fs::read_to_string(approved.as_path()).expect("competitor survives"),
        "concurrent update"
    );
    assert_eq!(
        fs::read_dir(&ws).expect("listing").count(),
        1,
        "stage was removed"
    );
    assert!(fs::read_dir(&ws).expect("listing").all(|entry| {
        !entry
            .expect("entry")
            .file_name()
            .to_string_lossy()
            .contains(".odysseus-write")
    }));
}

#[test]
fn overwrite_rechecks_the_open_inode_after_a_symlink_swap() {
    let scratch = TempDir::new("overwrite-swap");
    let ws = scratch.path().join("ws");
    let outside = scratch.path().join("outside");
    fs::create_dir(&ws).expect("workspace");
    fs::create_dir(&outside).expect("outside directory");
    let target = ws.join("target.txt");
    fs::write(&target, "original\n").expect("target");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "target.txt");

    // After approval, swap the pathname for a link to a hard-linked file.
    let secret = outside.join("secret.txt");
    fs::write(&secret, "secret").expect("secret");
    fs::hard_link(&secret, outside.join("secret-alias.txt")).expect("hardlink");
    fs::remove_file(&target).expect("remove target");
    std::os::unix::fs::symlink(&secret, &target).expect("symlink swap");

    assert!(matches!(
        overwrite_checked(&approved, "clobber"),
        Err(WriteError::UnsafeTarget)
    ));
    assert_eq!(
        fs::read_to_string(&secret).expect("secret survives"),
        "secret"
    );
}

#[test]
fn a_real_body_still_overwrites_and_reports_the_action() {
    let scratch = TempDir::new("real-body");
    let ws = scratch.path().join("ws");
    fs::create_dir(&ws).expect("workspace");
    let path = ws.join("recipe.md");
    fs::write(&path, RECIPE).expect("seed recipe");
    let roots = [ws.clone()];
    let state = [];
    let readable = [];
    let policy = policy(&roots, &state, &readable, None);
    let approved = allowed(&policy, &ws, "recipe.md");

    let replacement = "# Classic banana cake\n\nMash 4 bananas.\n";
    assert_eq!(
        apply_write(&approved, replacement, false).expect("real write"),
        WriteAction::Overwrite
    );
    assert_eq!(fs::read_to_string(&path).expect("replacement"), replacement);
}
