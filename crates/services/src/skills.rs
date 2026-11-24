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

/// A skill as stored in `SKILL.md` frontmatter, reduced to the fields the
/// relevance search reads. Status and source are kept as strings because the
/// Python accepts arbitrary frontmatter values; an unrecognised status is
/// excluded rather than guessed at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    /// Skill name.
    pub name: String,
    /// One-line description.
    pub description: String,
    /// Free-text "when to use" guidance.
    pub when_to_use: String,
    /// Whole-word tags.
    pub tags: Vec<String>,
    /// Ordered procedure steps.
    pub procedure: Vec<String>,
    /// Frontmatter status; only `published` and `draft` are searchable.
    pub status: String,
    /// Frontmatter source; `teacher-escalation` gets a stricter gate.
    pub source: Option<String>,
    /// Raw confidence text from frontmatter.
    pub confidence: Option<String>,
    /// Number of recorded uses.
    pub uses: u64,
}

/// Whether a skill is allowed into the model's prompt when `min_confidence`
/// is non-zero.
///
/// Published skills are already vetted. A `teacher-escalation` draft is written
/// from untrusted trace data, so it must carry an *explicit, parseable*
/// confidence that clears the bar — a missing or garbage value fails closed.
/// A hand-authored legacy draft keeps the lenient "unset → keep" behaviour so
/// it does not silently vanish.
fn passes_confidence_gate(skill: &Skill, min_confidence: f64) -> bool {
    if skill.status == "published" {
        return true;
    }
    if skill.source.as_deref() == Some("teacher-escalation") {
        return skill
            .confidence
            .as_deref()
            .is_some_and(|raw| to_float(Some(raw), 0.0) >= min_confidence);
    }
    skill
        .confidence
        .as_deref()
        .is_none_or(|raw| to_float(Some(raw), 1.0) >= min_confidence)
}

/// The relevance score of one skill against a query.
///
/// The tag and description boosts are the hand-tuned parts: a tag is boosted
/// only when *all* its tokenised words appear in the query as whole tokens, so
/// a tag `ai` cannot fire for a query about `email`.
#[must_use]
pub fn relevance_score(query: &str, skill: &Skill) -> f64 {
    let query_tokens = tokenize(query);
    let text = [
        skill.name.as_str(),
        skill.description.as_str(),
        skill.when_to_use.as_str(),
        &skill.tags.join(" "),
        &skill.procedure.join(" "),
    ]
    .join(" ");
    let mut score = jaccard(&query_tokens, &tokenize(&text));
    for tag in &skill.tags {
        let tag_tokens = tokenize(tag);
        if !tag_tokens.is_empty() && tag_tokens.is_subset(&query_tokens) {
            score = score.max(0.3) * 1.3;
        }
    }
    if skill
        .description
        .to_lowercase()
        .contains(&query.to_lowercase())
        && !skill.description.is_empty()
    {
        score = score.max(0.6);
    }
    score *= 1.0 + to_float(skill.confidence.as_deref(), 0.5) * 0.1;
    if skill.uses > 0 {
        score *= 1.05;
    }
    score
}

/// Relevance fallback over skills, ported from `SkillsManager.search`.
///
/// Both published and draft skills are considered: the teacher loop writes
/// drafts the student must still find. Results are ordered by descending score
/// with input order preserved on ties, and capped at `max_items`.
///
/// `min_confidence` gates *injection into the prompt*, not search visibility;
/// when it is zero no skill is filtered. See [`passes_confidence_gate`].
#[must_use]
pub fn search_relevant_skills<'a>(
    query: &str,
    skills: &'a [Skill],
    threshold: f64,
    max_items: usize,
    min_confidence: f64,
) -> Vec<&'a Skill> {
    if skills.is_empty() || query.trim().is_empty() {
        return Vec::new();
    }
    let candidates = skills.iter().filter(|skill| {
        (skill.status == "published" || skill.status == "draft")
            && (min_confidence <= 0.0 || passes_confidence_gate(skill, min_confidence))
    });
    let mut scored: Vec<(f64, &'a Skill)> = candidates
        .filter_map(|skill| {
            let score = relevance_score(query, skill);
            (score >= threshold).then_some((score, skill))
        })
        .collect();
    // Stable sort keeps Python's input order for equal scores.
    scored.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    scored
        .into_iter()
        .take(max_items)
        .map(|(_, skill)| skill)
        .collect()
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
        super::{
            Skill, Verdict, confidence_for_verdict, jaccard, relevance_score,
            search_relevant_skills, to_float, tokenize,
        },
        std::collections::HashSet,
    };

    fn skill(name: &str, description: &str, tags: &[&str]) -> Skill {
        Skill {
            name: name.to_owned(),
            description: description.to_owned(),
            when_to_use: String::new(),
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            procedure: Vec::new(),
            status: "published".to_owned(),
            source: None,
            confidence: None,
            uses: 0,
        }
    }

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

    /// Oracle: the scoring branch of `SkillsManager.search` for representative
    /// skills. The tag `ai` must not boost an `email` query, while a description
    /// containing the whole query gets the 0.6 floor and the 1.05 usage boost.
    #[expect(
        clippy::float_cmp,
        reason = "expectations are exact literals computed from the Python scoring branch"
    )]
    #[test]
    fn relevance_scores_match_the_python_oracle() {
        let mut matching = skill("email drafts", "draft emails quickly", &["email"]);
        matching.when_to_use = "compose email".to_owned();
        matching.uses = 3;
        assert!((relevance_score("email draft", &matching) - 0.47775).abs() < 1e-9);

        let unrelated = skill("star count", "count stars at night", &[]);
        assert_eq!(relevance_score("email draft", &unrelated), 0.0);

        let ai = skill("ai helper", "general assistant", &["ai"]);
        assert_eq!(relevance_score("email", &ai), 0.0);

        let in_description = skill("x", "Email management for teams", &[]);
        assert!((relevance_score("email", &in_description) - 0.63).abs() < 1e-9);
    }

    #[test]
    fn relevance_search_orders_filters_and_caps() {
        let mut matching = skill("email drafts", "draft emails quickly", &["email"]);
        matching.uses = 3;
        let unrelated = skill("star count", "count stars at night", &[]);
        let skills = [unrelated, matching.clone()];

        let selected = search_relevant_skills("email draft", &skills, 0.3, 5, 0.0);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "email drafts");
        assert!(search_relevant_skills("email draft", &skills, 9.0, 5, 0.0).is_empty());
        assert!(search_relevant_skills("   ", &skills, 0.0, 5, 0.0).is_empty());
        assert!(search_relevant_skills("email", &[], 0.0, 5, 0.0).is_empty());
        assert_eq!(
            search_relevant_skills("email draft", &skills, 0.0, 1, 0.0).len(),
            1
        );
    }

    /// A teacher-escalation draft is auto-written from untrusted trace data:
    /// it must carry an explicit, parseable confidence, while a hand-authored
    /// legacy draft with no confidence still passes.
    #[test]
    fn confidence_gate_fails_closed_only_for_teacher_drafts() {
        let mut teacher = skill("teacher", "guidance", &[]);
        teacher.status = "draft".to_owned();
        teacher.source = Some("teacher-escalation".to_owned());
        let mut legacy = skill("legacy", "guidance", &[]);
        legacy.status = "draft".to_owned();
        let skills = [teacher.clone(), legacy.clone()];

        let none = search_relevant_skills("guidance", &skills, 0.0, 5, 0.7);
        assert_eq!(none.len(), 1);
        assert_eq!(
            none[0].name, "legacy",
            "a teacher draft with no confidence is excluded"
        );

        teacher.confidence = Some("garbage".to_owned());
        legacy.confidence = Some("garbage".to_owned());
        let pair = [teacher.clone(), legacy];
        let garbage = search_relevant_skills("guidance", &pair, 0.0, 5, 0.7);
        assert_eq!(garbage.len(), 1);
        assert_eq!(
            garbage[0].name, "legacy",
            "unparseable confidence passes only for legacy"
        );

        teacher.confidence = Some("0.9".to_owned());
        let only_teacher = [teacher];
        let accepted = search_relevant_skills("guidance", &only_teacher, 0.0, 5, 0.7);
        assert_eq!(accepted.len(), 1, "an explicit high score earns injection");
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
