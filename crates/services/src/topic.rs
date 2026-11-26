//! Topic keyword analysis for conversation histories.
//!
//! Ported from `odysseus/src/topic_analyzer.py`. This is the single source of
//! the keyword table and the aggregation rules used by the conversation-topics
//! endpoint. It is deliberately pure: loading history (the Python
//! `get_session` hydration branch) and authenticating the caller belong to the
//! caller, and the owner guard below fails closed when no owner is supplied.

use std::collections::HashSet;

/// Keyword lists in Python dict insertion order. That order is observable:
/// results with equal frequency stay in this order because Python's `sort`
/// is stable.
const TOPIC_KEYWORDS: [(&str, &[&str]); 8] = [
    (
        "Technology",
        &[
            "ai",
            "machine learning",
            "python",
            "code",
            "programming",
            "computer",
            "software",
            "hardware",
            "algorithm",
        ],
    ),
    (
        "Science",
        &[
            "science",
            "physics",
            "chemistry",
            "biology",
            "math",
            "mathematics",
            "research",
            "experiment",
        ],
    ),
    (
        "Work",
        &[
            "work",
            "job",
            "career",
            "project",
            "task",
            "deadline",
            "meeting",
            "colleague",
            "manager",
        ],
    ),
    (
        "Personal",
        &[
            "personal",
            "family",
            "friend",
            "relationship",
            "health",
            "wellness",
            "exercise",
            "diet",
        ],
    ),
    (
        "Learning",
        &[
            "learn",
            "study",
            "education",
            "course",
            "tutorial",
            "guide",
            "how to",
            "explain",
        ],
    ),
    (
        "Creativity",
        &[
            "write", "story", "create", "design", "art", "music", "draw", "paint",
        ],
    ),
    (
        "Planning",
        &[
            "plan",
            "schedule",
            "organize",
            "arrange",
            "coordinate",
            "timeline",
            "calendar",
        ],
    ),
    (
        "Troubleshooting",
        &[
            "error",
            "bug",
            "fix",
            "problem",
            "issue",
            "debug",
            "troubleshoot",
        ],
    ),
];

/// The `name` field of a session record, preserving Python's distinction
/// between a missing key and a key whose value is null: both produce a
/// different `session_name` in an example.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionName {
    /// No `name` key: derive `Session {id[:6]}`.
    Absent,
    /// A `name` key explicitly set to null.
    Null,
    /// An explicit name.
    Value(String),
}

/// One message in a hydrated session history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Raw message content. Empty content is skipped, as in Python's
    /// `if not content_raw`.
    pub content: String,
    /// Message role; `None` covers both a missing and a null `role` key.
    pub role: Option<String>,
}

/// A session record as scanned by the analyzer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Session id, used in examples and the `Session {id[:6]}` fallback.
    pub id: String,
    /// Owning user. `None` (including an empty owner) never matches a real
    /// caller, which is how ownerless legacy sessions stay excluded.
    pub owner: Option<String>,
    /// Session name field; see [`SessionName`].
    pub name: SessionName,
    /// Whether the session is archived. Archived sessions are never scanned.
    pub archived: bool,
    /// Hydrated history. The caller obtains this from the store; the
    /// analyzer itself performs no I/O.
    pub history: Vec<Message>,
}

/// One matching snippet, corresponding to one entry of Python's
/// `topic_matches` list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicExample {
    /// Id of the session the snippet came from.
    pub session_id: String,
    /// Resolved session name; `None` is an explicit null `name` field.
    pub session_name: Option<String>,
    /// Role of the matching message.
    pub role: Option<String>,
    /// First sentence containing the keyword, trimmed but otherwise
    /// unchanged (original case included).
    pub snippet: String,
    /// Keyword that matched.
    pub keyword: String,
}

/// Aggregated frequency data for one topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicResult {
    /// Topic name from the keyword table.
    pub topic: String,
    /// Number of keyword matches across all matching messages, including
    /// duplicates that are later collapsed into examples.
    pub frequency: usize,
    /// At most five unique examples, first seen wins.
    pub examples: Vec<TopicExample>,
    /// Distinct sessions among *all* unique examples, not just the five
    /// returned in [`TopicResult::examples`].
    pub session_count: usize,
}

/// The result of [`analyze_topics`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TopicAnalysis {
    /// Topics with at least one match, sorted by descending frequency
    /// (stable on ties).
    pub topics: Vec<TopicResult>,
    /// Number of topics in [`TopicAnalysis::topics`].
    pub total_topics: usize,
}

/// Whether `char` is a Unicode word character, matching Python's `\w` for
/// the word-boundary assertion around a keyword.
fn is_word_char(c: char) -> bool {
    c == '_' || c.is_alphanumeric()
}

/// Python-style `value[:count]` slice, by code points rather than bytes.
fn first_chars(value: &str, count: usize) -> String {
    value.chars().take(count).collect()
}

/// Equivalent to Python's `re.search(rf"\b{re.escape(kw)}\b", content)` for
/// the literal, lowercase keywords in [`TOPIC_KEYWORDS`]. Every keyword both
/// starts and ends with a word character, so the boundaries require a
/// non-word character (or an edge of the string) on each side.
fn contains_keyword(content: &str, keyword: &str) -> bool {
    if keyword.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(relative) = content[offset..].find(keyword) {
        let start = offset + relative;
        let end = start + keyword.len();
        let before_ok = content[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = content[end..]
            .chars()
            .next()
            .is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        // Keywords are ASCII; advancing one byte therefore stays on a char
        // boundary and mirrors regex search from the next position.
        offset = start + 1;
    }
    false
}

/// Scan non-archived sessions belonging to `owner` and return topic
/// frequencies. `sessions` is the manager's `.sessions` collection in
/// insertion order.
///
/// An absent or empty `owner` fails closed: it returns an empty result rather
/// than aggregating every tenant's topics. Pass an explicit owner string
/// (including a documented pseudo-owner for system-wide aggregates).
///
/// # Examples
///
/// ```
/// use odysseus_services::topic::{analyze_topics, Message, Session, SessionName};
///
/// let sessions = [Session {
///     id: "s1".into(),
///     owner: Some("alice".into()),
///     name: SessionName::Value("S".into()),
///     archived: false,
///     history: vec![Message {
///         content: "I wrote some Python code.".into(),
///         role: Some("user".into()),
///     }],
/// }];
/// assert_eq!(analyze_topics(&sessions, Some("alice")).total_topics, 1);
/// assert_eq!(analyze_topics(&sessions, None).total_topics, 0);
/// ```
#[must_use]
pub fn analyze_topics(sessions: &[Session], owner: Option<&str>) -> TopicAnalysis {
    let Some(owner) = owner.filter(|value| !value.is_empty()) else {
        return TopicAnalysis::default();
    };

    let mut counts = [0usize; TOPIC_KEYWORDS.len()];
    let mut matches: Vec<Vec<TopicExample>> = TOPIC_KEYWORDS.iter().map(|_| Vec::new()).collect();

    for session in sessions {
        if session.archived || session.owner.as_deref() != Some(owner) {
            continue;
        }
        let session_name = match &session.name {
            SessionName::Value(name) => Some(name.clone()),
            SessionName::Null => None,
            SessionName::Absent => Some(format!("Session {}", first_chars(&session.id, 6))),
        };

        for message in &session.history {
            if message.content.is_empty() {
                continue;
            }
            let content = message.content.to_lowercase();
            for (index, (_, keywords)) in TOPIC_KEYWORDS.iter().enumerate() {
                for keyword in *keywords {
                    if !contains_keyword(&content, keyword) {
                        continue;
                    }
                    counts[index] += 1;
                    let Some(sentence) = message
                        .content
                        .split(['.', '!', '?'])
                        .find(|sentence| contains_keyword(&sentence.to_lowercase(), keyword))
                    else {
                        continue;
                    };
                    matches[index].push(TopicExample {
                        session_id: session.id.clone(),
                        session_name: session_name.clone(),
                        role: message.role.clone(),
                        snippet: sentence.trim().to_owned(),
                        keyword: (*keyword).to_owned(),
                    });
                }
            }
        }
    }

    let mut topics = Vec::new();
    for (index, (topic, _)) in TOPIC_KEYWORDS.iter().enumerate() {
        if counts[index] == 0 {
            continue;
        }
        let mut seen = HashSet::new();
        let mut unique = Vec::new();
        for example in &matches[index] {
            let key = format!(
                "{}-{}",
                example.session_id,
                first_chars(&example.snippet, 50)
            );
            if seen.insert(key) {
                unique.push(example.clone());
            }
        }
        let session_count = unique
            .iter()
            .map(|example| example.session_id.as_str())
            .collect::<HashSet<_>>()
            .len();
        topics.push(TopicResult {
            topic: (*topic).to_owned(),
            frequency: counts[index],
            examples: unique.into_iter().take(5).collect(),
            session_count,
        });
    }
    topics.sort_by_key(|topic| std::cmp::Reverse(topic.frequency));
    let total_topics = topics.len();
    TopicAnalysis {
        topics,
        total_topics,
    }
}

#[cfg(test)]
mod tests {
    use super::{Message, Session, SessionName, TopicAnalysis, analyze_topics, contains_keyword};

    fn session(id: &str, owner: Option<&str>, content: &[&str]) -> Session {
        Session {
            id: id.to_owned(),
            owner: owner.map(str::to_owned),
            name: SessionName::Value("S".to_owned()),
            archived: false,
            history: content
                .iter()
                .map(|text| Message {
                    content: (*text).to_owned(),
                    role: Some("user".to_owned()),
                })
                .collect(),
        }
    }

    fn frequencies(result: &TopicAnalysis) -> Vec<(&str, usize)> {
        result
            .topics
            .iter()
            .map(|topic| (topic.topic.as_str(), topic.frequency))
            .collect()
    }

    #[test]
    fn missing_or_empty_owner_returns_empty_result() {
        let sessions = [
            session("s-alice-1", Some("alice"), &["Let's discuss AI safety."]),
            session("s-bob-1", Some("bob"), &["I need to fix a python bug."]),
            session("s-carol-1", Some("carol"), &["Family dinner planning."]),
        ];
        for owner in [None, Some("")] {
            let result = analyze_topics(&sessions, owner);
            assert_eq!(result, TopicAnalysis::default());
            assert_eq!(result.topics.len(), 0);
            assert_eq!(result.total_topics, 0);
        }
    }

    #[test]
    fn ownerless_legacy_session_never_matches_a_real_owner() {
        let sessions = [session("s-legacy-1", None, &["Work deadline."])];
        assert_eq!(analyze_topics(&sessions, None), TopicAnalysis::default());
        assert_eq!(
            analyze_topics(&sessions, Some("alice")),
            TopicAnalysis::default()
        );
    }

    #[test]
    fn strict_owner_excludes_other_owners() {
        let sessions = [
            session("a1", Some("alice"), &["Python code"]),
            session("b1", Some("bob"), &["Python bug"]),
            session("a2", Some("alice"), &["Work deadline"]),
        ];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(result.total_topics, 2);
        assert_eq!(
            result
                .topics
                .iter()
                .map(|t| t.topic.as_str())
                .collect::<Vec<_>>(),
            // Equal frequency: Python's stable sort keeps keyword-table order.
            ["Technology", "Work"]
        );
    }

    #[test]
    fn archived_sessions_are_skipped() {
        let mut archived = session("a-archived", Some("alice"), &["Python code bug fix"]);
        archived.archived = true;
        let sessions = [archived, session("a-live", Some("alice"), &["Python code"])];
        assert_eq!(
            frequencies(&analyze_topics(&sessions, Some("alice"))),
            [("Technology", 2)]
        );
    }

    #[test]
    fn keyword_matching_uses_word_boundaries() {
        let sessions = [session(
            "s1",
            Some("alice"),
            &["Can you send me an email again about the rain? I will wait."],
        )];
        assert_eq!(analyze_topics(&sessions, Some("alice")).topics.len(), 0);

        let sessions = [session("s1", Some("alice"), &["pythonic coding"])];
        assert_eq!(analyze_topics(&sessions, Some("alice")).topics.len(), 0);

        let content = "épython and pythoné and python";
        assert!(contains_keyword(content, "python"));
        assert!(!contains_keyword("épython", "python"));
        assert!(!contains_keyword("pythoné", "python"));
    }

    #[test]
    fn real_and_multiword_keywords_match() {
        let sessions = [session(
            "s1",
            Some("alice"),
            &[
                "I wrote some Python code to test the algorithm.",
                "Can you explain how to set this up?",
                "machine learning",
            ],
        )];
        let result = analyze_topics(&sessions, Some("alice"));
        assert!(frequencies(&result).contains(&("Technology", 4)));
        assert!(frequencies(&result).contains(&("Learning", 2)));
    }

    #[test]
    fn frequency_counts_each_keyword_and_sorts_stably() {
        let sessions = [session("s1", Some("alice"), &["deadline", "python"])];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(frequencies(&result), [("Technology", 1), ("Work", 1)]);

        let sessions = [session(
            "s1",
            Some("alice"),
            &["python", "work meeting", "work project"],
        )];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(frequencies(&result), [("Work", 4), ("Technology", 1)]);
    }

    #[test]
    fn examples_are_unique_and_capped_at_five() {
        let content: Vec<String> = (0..7)
            .map(|i| format!("Python lesson number {i}."))
            .collect();
        let contents: Vec<&str> = content.iter().map(String::as_str).collect();
        let sessions = [session("s1", Some("alice"), &contents)];
        let result = analyze_topics(&sessions, Some("alice"));
        let technology = &result.topics[0];
        assert_eq!(technology.frequency, 7);
        assert_eq!(technology.examples.len(), 5);
        assert_eq!(technology.session_count, 1);
    }

    #[test]
    fn dedup_key_is_session_id_plus_first_fifty_snippet_chars() {
        let sessions = [session(
            "s1",
            Some("alice"),
            &[
                "Python is useful. More detail.",
                "Python is useful! Another detail?",
            ],
        )];
        let result = analyze_topics(&sessions, Some("alice"));
        let technology = &result.topics[0];
        assert_eq!(technology.frequency, 2);
        assert_eq!(technology.examples.len(), 1);
        assert_eq!(technology.examples[0].snippet, "Python is useful");
    }

    #[test]
    fn session_count_counts_all_unique_examples_not_just_the_capped_five() {
        let sessions = [session("s1", Some("alice"), &["Python code", "Python bug"])];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(
            frequencies(&result),
            [("Technology", 3), ("Troubleshooting", 1)]
        );
        let technology = &result.topics[0];
        assert_eq!(technology.frequency, 3);
        assert_eq!(technology.examples.len(), 2);
        assert_eq!(technology.session_count, 1);
    }

    #[test]
    fn session_count_is_distinct_sessions_after_dedup() {
        let sessions = [
            session("s1", Some("alice"), &["Python code"]),
            session("s2", Some("alice"), &["Python bug"]),
        ];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(result.topics[0].session_count, 2);

        let sessions = [
            session("s1", Some("alice"), &["Python code"]),
            session("s2", Some("alice"), &["Python code"]),
        ];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(result.topics[0].session_count, 2);
        assert_eq!(result.topics[0].examples.len(), 2);
    }

    #[test]
    fn name_fallback_and_null_and_role_are_preserved() {
        let mut absent = session("abcdefghij", Some("alice"), &["Python code"]);
        absent.name = SessionName::Absent;
        let mut null_name = session("s2", Some("alice"), &["Python code"]);
        null_name.name = SessionName::Null;
        let mut no_role = session("s3", Some("alice"), &["Python code"]);
        no_role.history[0].role = None;
        let mut unicode_id = session("日本語session", Some("alice"), &["Python code"]);
        unicode_id.name = SessionName::Absent;

        let result = analyze_topics(&[absent, null_name, no_role, unicode_id], Some("alice"));
        let examples = &result.topics[0].examples;
        assert_eq!(examples[0].session_name.as_deref(), Some("Session abcdef"));
        assert_eq!(examples[1].session_name, None);
        assert_eq!(examples[2].role, None);
        assert_eq!(
            examples[3].session_name.as_deref(),
            Some("Session 日本語ses")
        );
    }

    #[test]
    fn empty_and_missing_content_is_skipped() {
        let sessions = [session("s1", Some("alice"), &["", "   ", "python"])];
        let result = analyze_topics(&sessions, Some("alice"));
        assert_eq!(frequencies(&result), [("Technology", 1)]);
    }
}
