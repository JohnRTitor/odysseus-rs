//! The Anthropic Opus version gate, against the Python's regex.
//!
//! `anthropic_rejects_temperature` is a hand-written parser for Python's
//! `(?<![a-z])opus[-_]?(\d{1,2})(?!\d)(?:[-_.](\d{1,2})(?!\d))?` search
//! (`src/llm_core.py:1423`). `AGENTS.md` §11 asks for a property test on a
//! parser, and hand-picked ids do not probe its edges: the one-or-two-digit
//! cap, the lookbehind and the optional minor group each have a boundary.
//!
//! The property compares the port against an independent transcription of the
//! regex — a matcher over characters, rather than the port's scan for `opus`
//! occurrences in bytes — over generated model ids.
//!
//! The generated ids are ASCII. Python's `\d` matches any Unicode decimal
//! digit and its `str.lower()` is Unicode-aware, so the reference below
//! implements the regex's ASCII semantics; the equivalence is claimed for the
//! model ids a provider actually issues, which are ASCII.

use {odysseus_llm::payloads::anthropic_rejects_temperature, proptest::prelude::*};

/// The characters a generated model id is built from.
///
/// The alphabet is deliberately narrow: the letters that spell `opus` and
/// `claude`, the digits, and the three separators the pattern treats
/// specially. A uniform alphabet over every letter would almost never spell
/// `opus`, and the property would then only ever compare two implementations
/// on the trivial "no match" case.
const ALPHABET: &[char] = &[
    'a', 'c', 'd', 'e', 'l', 'o', 'p', 'u', 's', 'x', 'A', 'C', 'D', 'E', 'L', 'O', 'P', 'U', 'S',
    'X', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '-', '_', '.', '/',
];

/// The separators the pattern treats specially: `-` and `_` between `opus`
/// and the major version, and `-`, `_` or `.` before an optional minor
/// version.
const SEPARATORS: &[char] = &['-', '_', '.'];

/// A version token: a major number and, most of the time, a minor one.
///
/// The shape is the one the pattern reads, so the property spends its cases
/// on the boundaries that matter: the one-or-two-digit cap, the separator
/// between the two versions, and the optional minor.
fn version_token() -> impl Strategy<Value = String> {
    let digits = || prop::collection::vec(prop::char::range('0', '9'), 1..3);
    let minor = prop::option::of((prop::sample::select(SEPARATORS.to_vec()), digits()));
    (digits(), minor).prop_map(|(major, minor)| {
        let mut token: String = major.into_iter().collect();
        if let Some((separator, digits)) = minor {
            token.push(separator);
            token.extend(digits);
        }
        token
    })
}

/// A model id: random characters, half the time with an `opus` and a version
/// token in the middle.
fn model_id() -> impl Strategy<Value = String> {
    let chunk = || prop::collection::vec(prop::sample::select(ALPHABET.to_vec()), 0..12);
    prop_oneof![
        chunk().prop_map(|chars: Vec<char>| chars.into_iter().collect()),
        (chunk(), version_token(), chunk()).prop_map(
            |(before, version, after): (Vec<char>, String, Vec<char>)| {
                let mut model: String = before.into_iter().collect();
                model.push_str("opus");
                model.push_str(&version);
                model.extend(after);
                model
            },
        ),
    ]
}

/// The Python's regex, transcribed as a matcher over characters.
///
/// `(?<![a-z])opus[-_]?(\d{1,2})(?!\d)(?:[-_.](\d{1,2})(?!\d))?`
///
/// The pieces, in order:
///
/// * `(?<![a-z])` — `opus` must not follow a lowercase ASCII letter.
/// * `opus` — the literal.
/// * `[-_]?` — an optional separator, greedy.
/// * `(\d{1,2})(?!\d)` — one or two digits, not followed by a digit.
/// * `(?:[-_.](\d{1,2})(?!\d))?` — an optional minor version, skipped when it
///   cannot match.
///
/// `re.search` takes the leftmost match, so the scan stops at the first
/// `opus` that carries a version.
fn python_regex_rejects_temperature(model: &str) -> bool {
    let chars: Vec<char> = model.to_lowercase().chars().collect();
    for start in 0..chars.len() {
        if !chars[start..].starts_with(&['o', 'p', 'u', 's']) {
            continue;
        }
        if start > 0 && chars[start - 1].is_ascii_lowercase() {
            continue;
        }
        if let Some((major, minor)) = match_version(&chars, start + 4) {
            return (major, minor) >= (4, 7);
        }
    }
    false
}

/// Matches `[-_]?(\d{1,2})(?!\d)(?:[-_.](\d{1,2})(?!\d))?` at `at`.
fn match_version(chars: &[char], at: usize) -> Option<(u32, u32)> {
    // `[-_]?` is greedy, and skipping it can never help: a separator is not a
    // digit, so `\d{1,2}` fails either way.
    let after_separator = match chars.get(at) {
        Some('-' | '_') => at + 1,
        _ => at,
    };

    let (major, after_major) = match_number(chars, after_separator)?;

    // The minor group is optional: when the separator is there but the digits
    // are not, the group is skipped and the minor reads as zero.
    let minor = match chars.get(after_major) {
        Some('-' | '_' | '.') => match_number(chars, after_major + 1).map_or(0, |(minor, _)| minor),
        _ => 0,
    };

    Some((major, minor))
}

/// Matches `\d{1,2}(?!\d)` at `at`, returning the value and the end offset.
fn match_number(chars: &[char], at: usize) -> Option<(u32, usize)> {
    let first = *chars.get(at)?;
    let mut value = first.to_digit(10)?;
    let mut end = at + 1;

    if let Some(second) = chars.get(at + 1).filter(|digit| digit.is_ascii_digit()) {
        value = value * 10 + second.to_digit(10)?;
        end = at + 2;
        // `(?!\d)`: a third digit is not allowed, and the regex cannot fall
        // back to one digit either — the second digit is a digit too.
        if chars.get(at + 2).is_some_and(char::is_ascii_digit) {
            return None;
        }
    }

    Some((value, end))
}

proptest! {
    // The default 256 cases are too few for the shape of a version token:
    // the interesting ids are the ones with a separator and two numbers in
    // them, and they are a small share of the generated ids. The whole
    // property still runs in milliseconds.
    #![proptest_config(ProptestConfig {
        cases: 1024,
        .. ProptestConfig::default()
    })]

    /// The port and the regex must agree on every generated model id.
    #[test]
    fn the_version_gate_agrees_with_the_python_regex(model in model_id()) {
        prop_assert_eq!(
            anthropic_rejects_temperature(&model),
            python_regex_rejects_temperature(&model),
            "model id: {}",
            model
        );
    }
}

/// The ids the review named: the boundaries a hand-picked list had missed.
#[test]
fn the_boundary_ids_are_read_the_way_the_regex_reads_them() {
    for model in [
        "claude-opus-47",   // two digits, no separator
        "claude-opus-4_7",  // an underscore between the versions
        "claude-opus-4.7",  // a dot between the versions
        "claude-opus-04-7", // a leading zero in the major version
        "claude-opus-4-7x", // a trailing letter after the minor version
    ] {
        assert!(
            anthropic_rejects_temperature(model),
            "{model} must reject the temperature field"
        );
        assert!(
            python_regex_rejects_temperature(model),
            "{model} disagrees with the reference"
        );
    }
}

/// The Python's lookbehind is `(?<![a-z])`, which is ASCII-only: a non-ASCII
/// letter before `opus` does not hide it.
#[test]
fn a_non_ascii_letter_before_opus_does_not_hide_the_match() {
    assert!(anthropic_rejects_temperature("claude-éopus-4-7"));
    assert!(python_regex_rejects_temperature("claude-éopus-4-7"));
}
