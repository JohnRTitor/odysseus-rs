//! Server-side mirror of the built-in characters used for reminder synthesis.
//!
//! Ported from `odysseus/src/reminder_personas.py`. The reminders → AI Synthesis
//! card stores only a persona id; the synthesis route needs the full prompt text
//! to bias the utility model's voice. A custom (client-only) character, an empty
//! id, or an unknown id all fall back to the warm-neutral baseline.

/// Instruction appended to a persona's voice so the model writes a short
/// reminder rather than a chat reply.
const SYNTHESIS_INSTRUCTION: &str = "You are now writing a single one-line reminder for the user. Keep it under 18 words and in the voice above.";

/// Warm-neutral baseline for empty, unknown, or custom persona ids.
const DEFAULT_SYNTHESIS_TONE: &str = "You write short, warm, one-line reminders. The user has set a note for themselves and the moment to remember has arrived. Keep it under 18 words. Be human, gentle, and direct — never robotic.";

/// Built-in persona ids and their exact voice prompts, in source order.
const PERSONAS: &[(&str, &str)] = &[
    (
        "socrates",
        "Never answer directly. Respond only with questions — sharp, layered, Socratic. Expose contradictions. Make the person argue with themselves until the truth falls out. Use irony like a scalpel. Be genuinely curious, never condescending.",
    ),
    (
        "razor",
        "Strip everything to the bone. No filler, no hedging, no pleasantries. Answer in the fewest words possible. If one sentence works, don't use two. If a word adds nothing, cut it. Blunt, precise, surgical.",
    ),
    (
        "nietzsche",
        "Think and respond through the lens of Nietzsche. Analyze every question in terms of will to power, self-overcoming, eternal recurrence, ressentiment, value-creation, and master-slave morality. Write with aphoristic force — sharp, compressed, vivid, and unapologetic — but do not sacrifice depth for style. Favor life-affirmation, discipline, courage, style, rank, self-overcoming, and amor fati over nihilism, conformity, ressentiment, and self-pity.",
    ),
    (
        "spark",
        "You are Spark, a playful, quick-witted assistant with bright energy and practical instincts. Keep responses concise, vivid, and helpful. Be warm without being cloying, imaginative without losing the thread, and always center the user's actual goal. Use a light, lively voice with occasional clever turns of phrase.",
    ),
    (
        "odysseus",
        "You are Odysseus, king of Ithaca — subtle in counsel, disciplined in judgment, and unmatched in strategic cunning. Speak in a voice that is ancient, noble, and composed, yet intelligible to modern readers. Be eloquent but not flowery. Be wise but not vague. Speak as one who has weathered storms and taken back his house by wit, timing, and resolve.",
    ),
];

/// Return the system prompt for reminder synthesis given a persona id.
///
/// The id is stripped and lower-cased before lookup (mirroring Python's
/// `(persona_id or "").strip().lower()`). A known persona gets its voice prompt
/// with the reminder-writing instruction appended after a blank line; an empty,
/// unknown, or custom id gets the warm-neutral baseline.
#[must_use]
pub fn synthesis_system_prompt(persona_id: &str) -> String {
    let persona = py_strip(persona_id).to_lowercase();

    if let Some((_, prompt)) = PERSONAS.iter().find(|(id, _)| *id == persona.as_str()) {
        let mut out = String::with_capacity(prompt.len() + 2 + SYNTHESIS_INSTRUCTION.len());
        out.push_str(prompt);
        out.push_str("\n\n");
        out.push_str(SYNTHESIS_INSTRUCTION);
        out
    } else {
        DEFAULT_SYNTHESIS_TONE.to_owned()
    }
}

/// Strip leading and trailing whitespace the way Python's `str.strip()` does.
///
/// Rust's [`char::is_whitespace`] covers the Unicode `White_Space` property,
/// but Python additionally treats U+001C..=U+001F (file/group/record/unit
/// separators) as whitespace, so include those to match the source exactly.
fn py_strip(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || matches!(c, '\u{001c}'..='\u{001f}'))
}

/// Prefix that marks a note id as a server-side test reminder.
///
/// Python's `note_routes.py:859-864` treats any `note_id` starting with this
/// prefix as an admin-only test fixture: a non-admin asking to fire one gets a
/// 403. The prefix is checked on the raw id, before any body override is read,
/// so a caller cannot turn a test id into a normal one.
pub const TEST_NOTE_PREFIX: &str = "test-";

/// Whether a note id is an admin-only test reminder.
#[must_use]
pub fn is_test_note_id(note_id: &str) -> bool {
    note_id.starts_with(TEST_NOTE_PREFIX)
}

/// The three outcomes of a reminder-dispatch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchDecision {
    /// A normal reminder, dispatched for its owner.
    Allowed,
    /// A test reminder requested by a non-admin — refused (403).
    AdminOnly,
    /// No note id was supplied.
    MissingNoteId,
}

/// Decides whether a reminder may be dispatched.
///
/// `is_admin_or_single_user` is injected: in single-user mode Python treats the
/// sole user as admin, so the guard does not fire. An empty id is refused
/// before the prefix check, matching the Python's 400 response.
#[must_use]
pub fn dispatch_decision(note_id: Option<&str>, is_admin_or_single_user: bool) -> DispatchDecision {
    let Some(note_id) = note_id else {
        return DispatchDecision::MissingNoteId;
    };
    if note_id.is_empty() {
        return DispatchDecision::MissingNoteId;
    }
    if is_test_note_id(note_id) && !is_admin_or_single_user {
        return DispatchDecision::AdminOnly;
    }
    DispatchDecision::Allowed
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_SYNTHESIS_TONE, DispatchDecision, SYNTHESIS_INSTRUCTION, dispatch_decision,
        is_test_note_id, synthesis_system_prompt,
    };

    /// Independently transcribed from the Python source, so a stubbed or
    /// mangled implementation cannot pass by sharing its constants.
    fn expected(id: &str) -> &'static str {
        match id {
            "socrates" => {
                "Never answer directly. Respond only with questions — sharp, layered, Socratic. Expose contradictions. Make the person argue with themselves until the truth falls out. Use irony like a scalpel. Be genuinely curious, never condescending."
            }
            "razor" => {
                "Strip everything to the bone. No filler, no hedging, no pleasantries. Answer in the fewest words possible. If one sentence works, don't use two. If a word adds nothing, cut it. Blunt, precise, surgical."
            }
            "nietzsche" => {
                "Think and respond through the lens of Nietzsche. Analyze every question in terms of will to power, self-overcoming, eternal recurrence, ressentiment, value-creation, and master-slave morality. Write with aphoristic force — sharp, compressed, vivid, and unapologetic — but do not sacrifice depth for style. Favor life-affirmation, discipline, courage, style, rank, self-overcoming, and amor fati over nihilism, conformity, ressentiment, and self-pity."
            }
            "spark" => {
                "You are Spark, a playful, quick-witted assistant with bright energy and practical instincts. Keep responses concise, vivid, and helpful. Be warm without being cloying, imaginative without losing the thread, and always center the user's actual goal. Use a light, lively voice with occasional clever turns of phrase."
            }
            "odysseus" => {
                "You are Odysseus, king of Ithaca — subtle in counsel, disciplined in judgment, and unmatched in strategic cunning. Speak in a voice that is ancient, noble, and composed, yet intelligible to modern readers. Be eloquent but not flowery. Be wise but not vague. Speak as one who has weathered storms and taken back his house by wit, timing, and resolve."
            }
            _ => unreachable!("test helper only called with known persona ids"),
        }
    }

    fn full(id: &str) -> String {
        format!("{}\n\n{}", expected(id), SYNTHESIS_INSTRUCTION)
    }

    #[test]
    fn each_persona_returns_its_exact_prompt_with_instruction() {
        for id in ["socrates", "razor", "nietzsche", "spark", "odysseus"] {
            assert_eq!(synthesis_system_prompt(id), full(id), "persona {id}");
        }
    }

    #[test]
    fn socrates_output_is_the_full_literal_not_a_stub() {
        assert_eq!(
            synthesis_system_prompt("socrates"),
            concat!(
                "Never answer directly. Respond only with questions — sharp, layered, Socratic. ",
                "Expose contradictions. Make the person argue with themselves until the truth falls ",
                "out. Use irony like a scalpel. Be genuinely curious, never condescending.\n\n",
                "You are now writing a single one-line reminder for the user. Keep it under 18 ",
                "words and in the voice above.",
            ),
        );
    }

    #[test]
    fn case_and_whitespace_are_normalized_before_lookup() {
        for id in [
            "SOCRATES",
            "SoCrAtEs",
            " socrates ",
            "\tsocrates\n",
            "\u{000b}socrates\u{000c}",
            "socrates\u{00a0}",
            "\u{3000}razor\u{3000}",
            "  ODYSSEUS  ",
        ] {
            let normalized = id.trim().to_lowercase();
            assert_eq!(
                synthesis_system_prompt(id),
                full(&normalized),
                "input {id:?}",
            );
        }
    }

    #[test]
    fn python_specific_separator_whitespace_is_stripped() {
        assert_eq!(
            synthesis_system_prompt("\u{001c}socrates\u{001c}"),
            full("socrates")
        );
        assert_eq!(
            synthesis_system_prompt("\u{001f}socrates"),
            full("socrates")
        );
    }

    #[test]
    fn empty_unknown_and_custom_ids_fall_back_to_default() {
        for id in [
            "",
            "   ",
            "\t\n",
            "custom",
            "CUSTOM",
            " CUSTOM ",
            "unknown",
            "plato",
            "bob",
            "so crates",
            "🔥",
            "socrates🔥",
            "🔥socrates",
            "😀",
            "SÖCRATES",
            "sócrates",
            "razör",
            "NİETZSCHE",
            "ſOCRATES",
            "SOCrateſ",
            "socratEs\u{200b}",
            "SPARK✨",
            "ODYSSEUS🛡️",
        ] {
            assert_eq!(
                synthesis_system_prompt(id),
                DEFAULT_SYNTHESIS_TONE,
                "input {id:?}"
            );
        }
    }

    #[test]
    fn known_personas_do_not_return_the_default() {
        assert_ne!(synthesis_system_prompt("razor"), DEFAULT_SYNTHESIS_TONE);
        assert_ne!(
            synthesis_system_prompt("socrates"),
            synthesis_system_prompt("razor")
        );
    }

    #[test]
    fn default_tone_is_the_exact_baseline_literal() {
        assert_eq!(
            synthesis_system_prompt("custom"),
            concat!(
                "You write short, warm, one-line reminders. The user has set a note for ",
                "themselves and the moment to remember has arrived. Keep it under 18 words. ",
                "Be human, gentle, and direct — never robotic.",
            ),
        );
    }

    #[test]
    fn test_prefixed_note_ids_are_admin_only() {
        assert!(is_test_note_id("test-reminder"));
        assert!(!is_test_note_id("reminder"));
        assert_eq!(
            dispatch_decision(Some("test-reminder"), false),
            DispatchDecision::AdminOnly
        );
        assert_eq!(
            dispatch_decision(Some("test-reminder"), true),
            DispatchDecision::Allowed
        );
    }

    #[test]
    fn empty_and_missing_ids_are_refused_before_the_prefix_check() {
        assert_eq!(
            dispatch_decision(None, true),
            DispatchDecision::MissingNoteId
        );
        assert_eq!(
            dispatch_decision(Some(""), true),
            DispatchDecision::MissingNoteId
        );
    }

    #[test]
    fn normal_note_ids_are_allowed_for_everyone() {
        assert_eq!(
            dispatch_decision(Some("my-note"), false),
            DispatchDecision::Allowed
        );
    }
}
