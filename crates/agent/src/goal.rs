//! Goal-based content-extraction prompt.
//!
//! Ported from `src/goal_based_extractor.py`. That module defined a single
//! prompt template, `EXTRACTOR_SYSTEM`, which callers rendered with
//! `str.format(goal=goal)`. Python's `str.format` and Rust's `format!` share
//! the `{{` / `}}` brace-escape convention, so the template below reproduces
//! the Python source verbatim: `format!` collapses the doubled braces to the
//! single braces of the JSON example and inserts `goal` literally.

/// Render the system prompt that asks a model to extract the webpage content
/// relevant to a research goal.
///
/// The goal is inserted verbatim: braces it contains are **not** reinterpreted,
/// which matches Python's `str.format(goal=goal)`. The JSON example braces are
/// emitted as single braces in the output, as in the original template.
#[must_use]
pub fn extractor_system(goal: &str) -> String {
    format!(
        r#"Extract relevant information from a webpage for a given research goal.

Goal: {goal}

Task guidelines:
1. Locate the specific sections directly related to the goal within the provided webpage content.
2. Identify and extract the most relevant information; output full original context where possible, up to three or more paragraphs.
3. Organize into a concise paragraph with logical flow, judging each piece of information's contribution to the goal.

Respond in JSON with exactly these fields: "rational", "evidence", "summary".

Example:
{{
    "rational": "This section discusses X which directly relates to the goal of understanding Y",
    "evidence": "Full quotes and context from the page...",
    "summary": "Concise summary of how this information answers the goal"
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::extractor_system;

    /// Full, independently written expected output for one recorded goal.
    /// This asserts every byte of the template, so a stubbed or truncated
    /// template cannot pass.
    const EXPECTED_UNDERSTANDING_Y: &str = r#"Extract relevant information from a webpage for a given research goal.

Goal: understanding Y

Task guidelines:
1. Locate the specific sections directly related to the goal within the provided webpage content.
2. Identify and extract the most relevant information; output full original context where possible, up to three or more paragraphs.
3. Organize into a concise paragraph with logical flow, judging each piece of information's contribution to the goal.

Respond in JSON with exactly these fields: "rational", "evidence", "summary".

Example:
{
    "rational": "This section discusses X which directly relates to the goal of understanding Y",
    "evidence": "Full quotes and context from the page...",
    "summary": "Concise summary of how this information answers the goal"
}
"#;

    #[test]
    fn renders_exact_template_for_normal_goal() {
        assert_eq!(
            extractor_system("understanding Y"),
            EXPECTED_UNDERSTANDING_Y
        );
    }

    #[test]
    fn inserts_empty_goal_verbatim() {
        assert_eq!(
            extractor_system(""),
            EXPECTED_UNDERSTANDING_Y.replacen("understanding Y", "", 1)
        );
    }

    #[test]
    fn does_not_reinterpret_braces_in_the_goal() {
        let out = extractor_system("compare {a} with {{b}} and {goal}");
        assert!(out.contains("Goal: compare {a} with {{b}} and {goal}\n"));
        assert_eq!(
            out.matches("Goal: compare {a} with {{b}} and {goal}")
                .count(),
            1
        );
    }

    #[test]
    fn example_braces_are_single_and_template_is_intact() {
        let out = extractor_system("anything");
        assert!(!out.contains("{{"), "doubled braces must be collapsed");
        assert!(!out.contains("}}"), "doubled braces must be collapsed");
        assert!(out.contains("Example:\n{\n"));
        assert!(out.ends_with("}\n"));
        assert_eq!(
            out.matches("Respond in JSON with exactly these fields: \"rational\", \"evidence\", \"summary\".").count(),
            1
        );
    }

    #[test]
    fn preserves_unicode_emoji_and_whitespace_in_goal() {
        let goal = "宇宙の歴史 🚀🌌\nline two\t";
        let out = extractor_system(goal);
        assert!(out.contains(&format!("Goal: {goal}\n\nTask guidelines:")));
    }

    #[test]
    fn preserves_quotes_and_newlines_in_goal() {
        let goal = "say \"hello\" and 'goodbye'\nnext line";
        let out = extractor_system(goal);
        assert!(out.contains(&format!("Goal: {goal}\n\nTask guidelines:")));
    }

    #[test]
    fn handles_very_long_goal() {
        let goal = "x".repeat(5000);
        let out = extractor_system(&goal);
        assert!(out.contains(&format!("Goal: {goal}\n\nTask guidelines:")));
        assert_eq!(
            out.len(),
            EXPECTED_UNDERSTANDING_Y.len() - "understanding Y".len() + goal.len()
        );
    }
}
