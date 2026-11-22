//! Shared directory-walk pruning for personal-document indexing.
//!
//! Ported from `odysseus/src/index_walk.py`. This is the single source of the
//! hidden-dir / junk-dir / hidden-file skip so the vector index and the keyword
//! index apply the exact same policy and cannot drift. The set below is kept
//! deliberately small: over-pruning would silently drop a user's real content
//! (for example a notes directory legitimately named `build`).

/// Well-known non-hidden junk directories to skip. Matched case-insensitively
/// so a `Node_Modules` on a case-insensitive filesystem (macOS default) is
/// still pruned. Deliberately small — see the module docs on over-pruning.
const EXCLUDED_DIR_NAMES: [&str; 3] = ["node_modules", "__pycache__", "venv"];

/// Whether `name` is a known junk directory, matched case-insensitively the
/// same way Python's `name.lower() in EXCLUDED_DIR_NAMES` matches.
fn is_excluded_dir_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    EXCLUDED_DIR_NAMES.contains(&lower.as_str())
}

/// Whether a directory should be descended into during indexing.
///
/// Hidden (dot-prefixed) directories and known junk directories are skipped;
/// everything else — including legitimate names such as `build` — is kept.
fn is_indexable_dir(name: &str) -> bool {
    !name.starts_with('.') && !is_excluded_dir_name(name)
}

/// In-place `os.walk` (topdown) directory prune, matching Python's
/// `prune_index_dirs`: drop hidden and known junk directories so the walk
/// never descends into them.
///
/// The explicitly-targeted walk root is never a member of `dirs` (it is the
/// `dirpath` argument), so it stays exempt — a user who deliberately points
/// indexing at a hidden directory gets its contents, minus nested junk.
///
/// Uses [`std::mem::take`] plus an iterator/filter so no kept name is cloned.
pub fn prune_index_dirs(dirs: &mut Vec<String>) {
    *dirs = core::mem::take(dirs)
        .into_iter()
        .filter(|d| is_indexable_dir(d))
        .collect();
}

/// A file is indexable only if it is not hidden (dot-prefixed).
#[must_use]
pub fn is_indexable_file(name: &str) -> bool {
    !name.starts_with('.')
}

#[cfg(test)]
mod tests {
    use super::{is_indexable_file, prune_index_dirs};

    fn owned(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    fn pruned(names: &[&str]) -> Vec<String> {
        let mut dirs = owned(names);
        prune_index_dirs(&mut dirs);
        dirs
    }

    #[test]
    fn hidden_and_junk_dirs_are_pruned() {
        assert_eq!(
            pruned(&[".git", ".obsidian", "src", "docs"]),
            owned(&["src", "docs"])
        );
        // `.` and `..` are dot-prefixed too.
        assert_eq!(pruned(&[".", "..", "build"]), owned(&["build"]));
        assert_eq!(
            pruned(&[".venv", ".node_modules", "..git", "..."]),
            owned(&[])
        );
        assert_eq!(pruned(&["..hidden"]), owned(&[]));
    }

    #[test]
    fn junk_names_are_matched_case_insensitively() {
        for spelling in [
            "node_modules",
            "Node_Modules",
            "NODE_MODULES",
            "nOdE_mOdUlEs",
        ] {
            assert_eq!(pruned(&[spelling, "src"]), owned(&["src"]));
        }
        for spelling in ["__pycache__", "__PYCACHE__"] {
            assert_eq!(pruned(&[spelling, "src"]), owned(&["src"]));
        }
        for spelling in ["venv", "Venv", "VENV"] {
            assert_eq!(pruned(&[spelling, "src"]), owned(&["src"]));
        }
    }

    #[test]
    fn legitimate_names_are_kept_not_over_pruned() {
        let names = ["build", "src", "dist", "docs", "tests", "lib", "app"];
        assert_eq!(pruned(&names), owned(&names));
        // `build` is a real notes directory in the regression this policy fixes.
        assert_eq!(pruned(&["build"]), owned(&["build"]));
        // Near misses are not exact matches.
        let near = ["venv2", "__pycache__old", "node_modules_backup", "my.venv"];
        assert_eq!(pruned(&near), owned(&near));
    }

    #[test]
    fn empty_list_and_all_removed() {
        assert_eq!(pruned(&[]), owned(&[]));
        assert_eq!(
            pruned(&[".git", "node_modules", "__pycache__", "venv", ".env"]),
            owned(&[])
        );
    }

    #[test]
    fn unicode_dotfiles_and_spaced_names() {
        // A fullwidth dot is not an ASCII dot, so it is not hidden.
        assert_eq!(
            pruned(&["über", "café", "日本語", ".hidden"]),
            owned(&["über", "café", "日本語"])
        );
        let spaced = ["my notes", "node modules", "v env", " build "];
        assert_eq!(pruned(&spaced), owned(&spaced));
        let padded = [" node_modules", "node_modules ", " venv"];
        assert_eq!(pruned(&padded), owned(&padded));
        assert_eq!(
            pruned(&["．git", "．node_modules"]),
            owned(&["．git", "．node_modules"])
        );
        // The empty string is neither hidden nor a junk name.
        assert_eq!(pruned(&["", ".", "src"]), owned(&["", "src"]));
    }

    #[test]
    fn order_and_duplicates_are_preserved() {
        assert_eq!(
            pruned(&["src", "src", ".git", "node_modules", "src"]),
            owned(&["src", "src", "src"])
        );
        assert_eq!(
            pruned(&["z", ".a", "a", "NODE_MODULES", "m"]),
            owned(&["z", "a", "m"])
        );
    }

    #[test]
    fn file_indexability_only_checks_the_hidden_prefix() {
        for hidden in [
            ".env",
            ".",
            "..",
            ".hidden",
            ". my notes",
            ".git",
            "..hidden",
        ] {
            assert!(!is_indexable_file(hidden), "{hidden} must not be indexable");
        }
        for visible in [
            "notes.md",
            "my notes.txt",
            "café.txt",
            "über.notes",
            "．hidden",
            "",
            "build",
            "node_modules",
            "a.b.c",
            " .hidden",
            "…hidden",
        ] {
            assert!(is_indexable_file(visible), "{visible} must be indexable");
        }
    }
}
