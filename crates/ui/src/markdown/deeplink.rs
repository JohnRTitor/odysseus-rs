//! Deep-link anchor repair — pass 3 of the ported pipeline, the deep-link
//! contract from `UI_MIGRATION.md` §5.
//!
//! Agents reliably emit `[Name](#kind-id)` but slip into three other forms
//! when listing many entities in a table. The four regexes below upgrade those
//! forms to ordinary markdown links *before* the link pass runs, so every
//! repaired anchor picks up the standard handler. Their order is load-bearing:
//! case A consumes the two-part form, case B the remaining bare bracket form,
//! case C bare text anchors, and case D legacy bare session UUIDs.

#![expect(
    clippy::expect_used,
    reason = "the four deep-link patterns are compile-time constants pinned by the unit tests"
)]

use std::sync::LazyLock;

use regex::Regex;

const ANCHOR_KIND: &str = "(?:session|document|note|image|email|event|task|skill|research)";

static CASE_A: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"\[([^\]\n]+?)\]\s*\[#({ANCHOR_KIND}-[A-Za-z0-9_-]+)\]"
    ))
    .expect("deep-link case A is a compile-time constant")
});

static CASE_B: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"\[#({ANCHOR_KIND}-[A-Za-z0-9_-]+)\]"))
        .expect("deep-link case B is a compile-time constant")
});

static CASE_C: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(^|[^\[(])#({ANCHOR_KIND}-[A-Za-z0-9_-]+)\b"))
        .expect("deep-link case C is a compile-time constant")
});

static CASE_D: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(^|[^\[(])#([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\b")
        .expect("deep-link case D is a compile-time constant")
});

/// Repair agent-mangled entity anchors, preserving the exact pass order.
#[must_use]
pub(crate) fn repair_deep_links(input: &str) -> String {
    let paired = CASE_A.replace_all(input, "[$1](#$2)");
    let bracketed = CASE_B.replace_all(&paired, "[→ open](#$1)");
    let bare = CASE_C.replace_all(&bracketed, "$1[#$2](#$2)");
    CASE_D
        .replace_all(&bare, "$1[#session-$2](#session-$2)")
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_a_pairs_label_and_bracketed_target() {
        assert_eq!(
            repair_deep_links("[My note] [#note-123]"),
            "[My note](#note-123)"
        );
        assert_eq!(
            repair_deep_links("| Title | Ref |\n| A | [#document-7] |"),
            "| Title | Ref |\n| A | [→ open](#document-7) |"
        );
    }

    #[test]
    fn case_b_gives_bare_bracketed_targets_a_label() {
        assert_eq!(repair_deep_links("[#task-9]"), "[→ open](#task-9)");
    }

    #[test]
    fn case_c_wraps_bare_text_anchors() {
        assert_eq!(
            repair_deep_links("See #note-123 now"),
            "See [#note-123](#note-123) now"
        );
        assert_eq!(
            repair_deep_links("#session-abc_DEF"),
            "[#session-abc_DEF](#session-abc_DEF)"
        );
    }

    #[test]
    fn case_d_upgrades_legacy_session_uuids() {
        assert_eq!(
            repair_deep_links("old #550e8400-e29b-41d4-a716-446655440000 end"),
            "old [#session-550e8400-e29b-41d4-a716-446655440000](#session-550e8400-e29b-41d4-a716-446655440000) end"
        );
    }

    #[test]
    fn already_valid_links_and_unrelated_hashes_are_untouched() {
        assert_eq!(repair_deep_links("[Fine](#note-1)"), "[Fine](#note-1)");
        assert_eq!(repair_deep_links("#algorithm"), "#algorithm");
        assert_eq!(repair_deep_links("#not-a-kind-1"), "#not-a-kind-1");
    }
}
