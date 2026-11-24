//! Pure helpers for the skills subsystem, ported from
//! `odysseus/services/memory/skills.py` and `odysseus/routes/skills_routes.py`.
//!
//! Only the side-effect-free relevance and confidence helpers live here. File
//! storage (`SKILL.md` frontmatter and the `_usage.json` sidecar), CRUD routes
//! and the audit jobs remain unported; keeping them out means this module has
//! no IO and no dependency on the web crate.
//!
//! Every function is total: malformed frontmatter values fall back instead of
//! panicking, matching the Python's `try/except (TypeError, ValueError)`.

use std::{collections::HashSet, hash::BuildHasher};

/// Characters stripped from each end of a token by Python's
/// `str.strip('.,!?";:()[]')`.
const PUNCTUATION: &[char] = &['.', ',', '!', '?', '"', ';', ':', '(', ')', '[', ']'];

/// Port of `_tokenize` from `services/memory/skills.py`.
///
/// Lowercases, splits on whitespace, drops tokens whose **pre-strip** length
/// is one or less, then strips punctuation from both ends. The length check
/// happening before the strip is load-bearing: a token such as `..` has length
/// two, survives the filter, and strips to the empty string — which Python
/// keeps in the set, so an empty token is deliberately not removed here.
/// Lengths count Unicode scalar values, matching Python's code-point `len()`.
#[must_use]
pub fn tokenize(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split_whitespace()
        .filter(|word| word.chars().count() > 1)
        .map(|word| {
            word.trim_matches(|character| PUNCTUATION.contains(&character))
                .to_owned()
        })
        .collect()
}

/// Port of `_jaccard` from `services/memory/skills.py`.
///
/// Returns `0.0` when either set is empty; otherwise the size of the
/// intersection over the size of the union. Used both for the ≥0.82 duplicate
/// guard and for the relevance fallback, so the empty-set rule is shared.
#[must_use]
pub fn jaccard<S: BuildHasher>(left: &HashSet<String, S>, right: &HashSet<String, S>) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let intersection = left.intersection(right).count();
    let union = left.union(right).count();
    #[expect(
        clippy::cast_precision_loss,
        reason = "token-set cardinalities are bounded by input length; an f64 mantissa is far wider"
    )]
    let result = intersection as f64 / union as f64;
    result
}

/// Port of `_to_float` from `services/memory/skills.py`.
///
/// Coerces a possibly hand-edited frontmatter value to `f64` without raising;
/// a blank or non-numeric `confidence:` must not break retrieval. `None`
/// represents an absent value and falls back like Python's `float(None)`.
/// Surrounding whitespace is trimmed because Python's `float()` tolerates it.
#[must_use]
pub fn to_float(raw: Option<&str>, default: f64) -> f64 {
    raw.and_then(|value| value.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

/// Result of a skill test or audit, as judged by the LLM.
///
/// Mirrors the verdict spellings accepted by `routes/skills_routes.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The skill passed its procedure checks.
    Pass,
    /// The skill needs work but is not a failure.
    NeedsWork,
    /// The skill failed its procedure checks.
    Fail,
    /// No conclusion could be reached.
    Inconclusive,
    /// The evaluation itself failed.
    Unknown,
}

/// Nudges a skill's confidence to match a verdict, from
/// `routes/skills_routes.py:535` and `:1484`.
///
/// `pass → 0.95`, `needs_work → 0.6`, `fail → 0.4`. `inconclusive` and `unknown`
/// leave the stored confidence untouched (`None`), because a missing fixture
/// or a parse failure must not punish the skill. A verdict never changes the
/// skill's published/draft status — this is advisory only.
#[must_use]
pub const fn confidence_for_verdict(verdict: Verdict) -> Option<f64> {
    match verdict {
        Verdict::Pass => Some(0.95),
        Verdict::NeedsWork => Some(0.6),
        Verdict::Fail => Some(0.4),
        Verdict::Inconclusive | Verdict::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{Verdict, confidence_for_verdict, jaccard, to_float, tokenize},
        std::collections::HashSet,
    };

    #[test]
    fn tokenisation_matches_the_python_oracle() {
        assert_eq!(
            tokenize("Hello, World! this is a TEST."),
            ["hello", "is", "test", "this", "world"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        );
        // Single characters are dropped before stripping, so "a" and "I" go.
        assert_eq!(
            tokenize("a an I to"),
            ["an", "to"].into_iter().map(str::to_owned).collect()
        );
        // A punctuation-only token has pre-strip length 2, survives the filter
        // and strips to "" — Python keeps that empty string in the set.
        let punctuation_only = tokenize(".. !! ??");
        assert_eq!(punctuation_only.len(), 1);
        assert!(punctuation_only.contains(""));
    }

    // The expected values are exact literal constants from the Python source,
    // so exact equality is the right assertion here (not a tolerance).
    #[expect(
        clippy::float_cmp,
        reason = "expectations are exact literal constants copied from the Python source"
    )]
    #[test]
    fn jaccard_matches_the_python_oracle() {
        let left = ["a", "b"].into_iter().map(str::to_owned).collect();
        let right = ["b", "c"].into_iter().map(str::to_owned).collect();
        assert!((jaccard(&left, &right) - 1.0 / 3.0).abs() < f64::EPSILON);

        let empty = HashSet::new();
        assert_eq!(jaccard(&empty, &right), 0.0);
        assert_eq!(jaccard(&left, &empty), 0.0);

        let same = left.clone();
        assert_eq!(jaccard(&left, &same), 1.0);
    }

    #[expect(
        clippy::float_cmp,
        reason = "expectations are exact literal constants copied from the Python source"
    )]
    #[test]
    fn frontmatter_float_coercion_fails_closed() {
        assert_eq!(to_float(Some("0.75"), 0.0), 0.75);
        assert_eq!(to_float(Some(" 0.5 "), 0.0), 0.5);
        assert_eq!(to_float(Some("abc"), 0.0), 0.0);
        assert_eq!(to_float(Some(""), 0.0), 0.0);
        assert_eq!(to_float(None, 0.0), 0.0);
        assert_eq!(to_float(None, 1.0), 1.0);
    }

    #[test]
    fn confidence_nudges_match_the_python_table() {
        assert_eq!(confidence_for_verdict(Verdict::Pass), Some(0.95));
        assert_eq!(confidence_for_verdict(Verdict::NeedsWork), Some(0.6));
        assert_eq!(confidence_for_verdict(Verdict::Fail), Some(0.4));
        // These two must leave the stored score alone, not reset it to zero.
        assert_eq!(confidence_for_verdict(Verdict::Inconclusive), None);
        assert_eq!(confidence_for_verdict(Verdict::Unknown), None);
    }
}
