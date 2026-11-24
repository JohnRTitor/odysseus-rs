//! Search-result ranking, ported from `odysseus/services/search/ranking.py`.
//!
//! The score is a weighted sum of title relevance, snippet quality, domain
//! authority and recency, plus a news-specific adjustment. Every decision is a
//! pure function of the query, the results and an injected `now`; the only
//! wall-clock read is in [`rank_search_results`], the boundary convenience
//! wrapper. Tests call [`rank_search_results_at`] with a fixed instant.
//!
//! Python's `re` word boundaries are reproduced with a forward-only scanner
//! over Unicode scalar values, so no backtracking regex is needed and
//! `odysseus-services` stays dependency-free.

use crate::tasks::NaiveDateTime;

/// Score assigned to a fresh result (≤7 days old).
const FRESH_DAYS: i64 = 7;
/// Score assigned to a stale result (≥30 days old).
const STALE_DAYS: i64 = 30;
/// Length of the decay window between the two thresholds.
const DECAY_DAYS: i64 = STALE_DAYS - FRESH_DAYS;
/// Seconds in a day, for converting the injected instant to whole days.
const SECS_PER_DAY: i64 = 86_400;

/// Query words that mark a news query.
const NEWS_HINTS: &[&str] = &[
    "news",
    "nyheter",
    "headlines",
    "breaking",
    "latest",
    "today",
    "idag",
];

/// Whole-word sports hints. A word-boundary match is essential: `sport` is a
/// substring of `transport`, `passport` and `sportswear` (#1473).
const SPORTS_HINTS: &[&str] = &[
    "sport",
    "sports",
    "soccer",
    "football",
    "hockey",
    "nba",
    "nfl",
    "mlb",
    "fifa",
    "world cup",
    "championship",
    "quarterfinal",
    "eliminates",
];

/// Domains that attract the news-quality bonus.
const TRUSTED_NEWS_DOMAINS: &[&str] = &[
    "apnews.com",
    "www.apnews.com",
    "reuters.com",
    "www.reuters.com",
    "bbc.com",
    "www.bbc.com",
    "cbc.ca",
    "www.cbc.ca",
    "ctvnews.ca",
    "www.ctvnews.ca",
    "globalnews.ca",
    "www.globalnews.ca",
    "theguardian.com",
    "www.theguardian.com",
    "euronews.com",
    "www.euronews.com",
    "dw.com",
    "www.dw.com",
    "government.se",
    "www.government.se",
];

/// Domains that attract the low-value-news penalty.
const LOW_VALUE_NEWS_DOMAINS: &[&str] = &[
    "facebook.com",
    "www.facebook.com",
    "sports.yahoo.com",
    "yahoo.com",
    "www.yahoo.com",
    "msn.com",
    "www.msn.com",
];

/// The positive phrases in the news-quality adjustment.
const QUALITY_PHRASES: &[&str] = &[
    "latest news",
    "breaking news",
    "daily coverage",
    "news from",
];

/// One search hit to rank. Unknown fields are ignored, matching the dict the
/// Python route passes through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    /// Display title.
    pub title: String,
    /// Result snippet.
    pub snippet: String,
    /// Result URL, whose host is scored.
    pub url: String,
    /// Published/age text, if any.
    pub age: Option<String>,
}

impl SearchResult {
    /// Builds a result from borrowed fields.
    #[must_use]
    pub fn new(title: &str, snippet: &str, url: &str, age: Option<&str>) -> Self {
        Self {
            title: title.to_owned(),
            snippet: snippet.to_owned(),
            url: url.to_owned(),
            age: age.map(str::to_owned),
        }
    }
}

/// A ranked result and the score that placed it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Ranked<'a> {
    /// The weighted score.
    pub score: f64,
    /// The original result, in descending score order. Ties keep input order.
    pub result: &'a SearchResult,
}

/// Whether a scalar is a word character, matching Python's Unicode `\w`.
fn is_word_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Splits text on word boundaries and lowercases the words, porting
/// `re.findall(r"\b\w+\b", query)`.
fn words(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for character in text.chars() {
        if is_word_char(character) {
            current.extend(character.to_lowercase());
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Whole-word containment, porting `re.search(rf"\b{term}\b", text)`.
///
/// Boundary checks use the first and last scalar of `term`, so multi-word
/// terms such as `world cup` work as they do in Python. Both sides are
/// compared case-insensitively; callers pass already-lowercased text.
fn has_word(text: &str, term: &str) -> bool {
    if term.is_empty() {
        return false;
    }
    let lowered = text.to_lowercase();
    let lowered_term = term.to_lowercase();
    let mut offset = 0usize;
    while let Some(position) = lowered[offset..].find(&lowered_term) {
        let start = offset + position;
        let end = start + lowered_term.len();
        let before = lowered[..start].chars().next_back();
        let after = lowered[end..].chars().next();
        let starts_on_boundary = before.is_none_or(|character| !is_word_char(character));
        let ends_on_boundary = after.is_none_or(|character| !is_word_char(character));
        if starts_on_boundary && ends_on_boundary {
            return true;
        }
        // Advance by one scalar, not by one byte: `position` is a byte index
        // and a multibyte character must not be split.
        offset = start + lowered[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Whether any whole-word sports hint occurs in `text`.
fn has_sports_hint(text: &str) -> bool {
    SPORTS_HINTS.iter().any(|hint| has_word(text, hint))
}

/// The host portion of `url`, lowercased, porting `urlparse(url).netloc`.
///
/// A malformed URL yields an empty host rather than an error, so the scoring
/// functions stay total on attacker-supplied search results.
fn domain(url: &str) -> String {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    host.to_lowercase()
}

/// Recency score: 1.0 for ≤7 days old, 0.0 for ≥30, linear in between.
///
/// `now_secs` is injected so tests never touch the wall clock. An absent,
/// empty or unparseable age scores 0.0 — the same fail-closed default as the
/// Python helper.
#[must_use]
pub fn recency_score(age: Option<&str>, now_secs: i64) -> f64 {
    let Some(age) = age.filter(|age| !age.is_empty()) else {
        return 0.0;
    };
    let Some(published) = NaiveDateTime::parse(age) else {
        return 0.0;
    };
    // Python's `timedelta.days` floors towards negative infinity, which is
    // exactly Euclidean division for a positive divisor.
    let days_old = (now_secs - published.epoch_secs()).div_euclid(SECS_PER_DAY);
    if days_old <= FRESH_DAYS {
        return 1.0;
    }
    if days_old >= STALE_DAYS {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "the decay window is bounded to 22 days, exactly representable in f64"
    )]
    let remaining = (STALE_DAYS - days_old) as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "the decay window length is a small constant, exactly representable in f64"
    )]
    let window = DECAY_DAYS as f64;
    remaining / window
}

/// Fraction of the query's words that appear as whole words in `text`.
fn term_coverage(query_terms: &[String], text: &str) -> f64 {
    let lowered = text.to_lowercase();
    let matches = query_terms
        .iter()
        .filter(|term| has_word(&lowered, term))
        .count();
    #[expect(
        clippy::cast_precision_loss,
        reason = "term counts are bounded by query length, far below the f64 mantissa"
    )]
    let matches = matches as f64;
    #[expect(
        clippy::cast_precision_loss,
        reason = "term counts are bounded by query length, far below the f64 mantissa"
    )]
    let total = query_terms.len() as f64;
    if total == 0.0 { 0.0 } else { matches / total }
}

/// Whole-word title relevance.
fn title_score(query_terms: &[String], title: &str) -> f64 {
    if title.is_empty() {
        0.0
    } else {
        term_coverage(query_terms, title)
    }
}

/// Snippet quality: the mean of a capped length factor and term coverage.
fn snippet_score(query_terms: &[String], snippet: &str) -> f64 {
    if snippet.is_empty() {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        reason = "the snippet length is capped at 200 before the cast"
    )]
    let length_factor = snippet.chars().count().min(200) as f64 / 200.0;
    f64::midpoint(length_factor, term_coverage(query_terms, snippet))
}

/// Whether a lowercased host ends in a given top-level domain.
///
/// `str::ends_with(".edu")` is what Python uses, but clippy classifies that
/// spelling as a case-sensitive file-extension comparison; comparing the last
/// dot segment expresses the same rule without the false positive.
fn has_tld(host: &str, tld: &str) -> bool {
    host.rsplit_once('.')
        .is_some_and(|(_, suffix)| suffix == tld)
}

/// Domain authority as the Python helper weights it.
fn domain_score(netloc: &str) -> f64 {
    if netloc.is_empty() {
        0.0
    } else if TRUSTED_NEWS_DOMAINS.contains(&netloc)
        || has_tld(netloc, "edu")
        || has_tld(netloc, "gov")
    {
        1.0
    } else if has_tld(netloc, "org") {
        0.7
    } else {
        0.4
    }
}

/// The hand-tuned news adjustment, applied only to news queries.
fn news_adjustment(
    query_terms: &[String],
    is_sports_query: bool,
    result: &SearchResult,
    netloc: &str,
) -> f64 {
    let is_news_query = query_terms
        .iter()
        .any(|term| NEWS_HINTS.contains(&term.as_str()));
    if !is_news_query {
        return 0.0;
    }
    let text = format!("{} {}", result.title, result.snippet).to_lowercase();
    let mut adjustment = 0.0;
    if TRUSTED_NEWS_DOMAINS.contains(&netloc) {
        adjustment += 1.2;
    }
    if QUALITY_PHRASES.iter().any(|phrase| text.contains(phrase)) {
        adjustment += 0.4;
    }
    if LOW_VALUE_NEWS_DOMAINS.contains(&netloc) {
        adjustment -= 0.8;
    }
    if !is_sports_query && (has_sports_hint(&text) || has_sports_hint(netloc)) {
        adjustment -= 1.5;
    }
    let subject_terms: Vec<&String> = query_terms
        .iter()
        .filter(|term| !NEWS_HINTS.contains(&term.as_str()))
        .collect();
    if !subject_terms.is_empty()
        && !subject_terms
            .iter()
            .any(|term| has_word(&text, term) || has_word(netloc, term))
    {
        adjustment -= 1.0;
    }
    adjustment
}

/// The weighted score of one result. Exposed for literal score assertions.
#[must_use]
pub fn score(query: &str, result: &SearchResult, now_secs: i64) -> f64 {
    let query_terms = words(query);
    let is_sports_query = has_sports_hint(&query.to_lowercase());
    let netloc = domain(&result.url);
    2.0 * title_score(&query_terms, &result.title)
        + snippet_score(&query_terms, &result.snippet)
        + 1.5 * domain_score(&netloc)
        + recency_score(result.age.as_deref(), now_secs)
        + news_adjustment(&query_terms, is_sports_query, result, &netloc)
}

/// Ranks results by score, descending, keeping input order on ties.
///
/// `now_secs` is the injected naive-UTC instant used for recency scoring.
#[must_use]
pub fn rank_search_results_at<'a>(
    query: &str,
    results: &'a [SearchResult],
    now_secs: i64,
) -> Vec<Ranked<'a>> {
    let mut ranked: Vec<Ranked<'a>> = results
        .iter()
        .map(|result| Ranked {
            score: score(query, result, now_secs),
            result,
        })
        .collect();
    // `sort_by` is stable, so an exact tie preserves Python's input order.
    ranked.sort_by(|left, right| {
        right
            .score
            .partial_cmp(&left.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked
}

/// Ranks results using the current time, porting the Python default `now`.
///
/// This is the only function in the module that reads the clock; callers that
/// need determinism should use [`rank_search_results_at`].
#[must_use]
pub fn rank_search_results<'a>(query: &str, results: &'a [SearchResult]) -> Vec<Ranked<'a>> {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs().cast_signed());
    rank_search_results_at(query, results, now_secs)
}

#[cfg(test)]
mod tests {
    use {
        super::{
            NEWS_HINTS, SearchResult, domain, has_sports_hint, has_word, rank_search_results_at,
            recency_score, score, words,
        },
        crate::tasks::NaiveDateTime,
    };

    const NOW: i64 = 1_767_657_600; // 2026-01-05T00:00:00Z

    fn at(text: &str) -> i64 {
        NaiveDateTime::parse(&format!("{text}T00:00:00"))
            .expect("test instant")
            .epoch_secs()
    }

    fn result(title: &str, snippet: &str, url: &str) -> SearchResult {
        SearchResult::new(title, snippet, url, None)
    }

    // These are exact literal constants from the Python test suite, not
    // computed values, so exact equality is the intended assertion.
    #[expect(
        clippy::float_cmp,
        reason = "expectations are exact literals from the Python test suite"
    )]
    #[test]
    fn recency_matches_the_python_oracle() {
        assert_eq!(recency_score(None, NOW), 0.0);
        assert_eq!(recency_score(Some(""), NOW), 0.0);
        assert_eq!(recency_score(Some("not-a-date"), NOW), 0.0);
        assert_eq!(recency_score(Some("2026-01-01"), at("2026-01-05")), 1.0);
        assert_eq!(recency_score(Some("2026-01-01"), at("2026-03-01")), 0.0);
        assert_eq!(
            recency_score(Some("2026-01-01"), at("2026-01-20")),
            (30.0 - 19.0) / 23.0
        );
        // All three accepted timestamp shapes give the same fresh score.
        assert_eq!(recency_score(Some("2026-01-01T08:30:00"), NOW), 1.0);
        assert_eq!(recency_score(Some("2026-01-01 08:30:00"), NOW), 1.0);
    }

    #[test]
    fn word_matching_rejects_substring_false_positives() {
        assert!(!has_word("business and music", "us"));
        assert!(!has_word("transport and support", "port"));
        assert!(!has_word("passport office", "sport"));
        assert!(has_word("the us economy", "us"));
        assert!(has_word("port forwarding guide", "port"));
    }

    #[test]
    fn sports_hints_are_whole_word_only() {
        for word in ["transport", "passport", "sportswear", "transportation"] {
            assert!(!has_sports_hint(word), "{word}");
        }
        for word in [
            "sport",
            "sports",
            "world cup",
            "the nba finals",
            "soccer match",
        ] {
            assert!(has_sports_hint(word), "{word}");
        }
    }

    #[test]
    fn query_words_and_netloc_follow_python() {
        assert_eq!(
            words("Port forwarding, US news!"),
            ["port", "forwarding", "us", "news"]
        );
        assert_eq!(domain("https://www.reuters.com/world"), "www.reuters.com");
        assert_eq!(domain("not a url"), "not a url");
        assert!(NEWS_HINTS.contains(&"nyheter"));
    }

    /// Oracle: `tests/test_search_ranking.py`. Trusted news sources must take
    /// the top three despite a Reuters result whose URL mentions "sports".
    #[test]
    fn news_query_prefers_trusted_sources_over_sports_and_social() {
        let results = [
            result(
                "Chicago Stars fire GM Richard Feuz",
                "The Chicago Stars fired their general manager.",
                "https://www.reuters.com/sports/soccer/chicago-stars-fire-gm-richard-feuz--flm-2026-05-27/",
            ),
            result(
                "United States Eliminates Canada In Quarterfinals",
                "United States eliminated Canada in hockey.",
                "https://sports.yahoo.com/articles/united-states-vs-canada-live-updates-170747222.html",
            ),
            result(
                "Canada - AP News",
                "Stay up to date on the latest Canada news coverage from AP News.",
                "https://apnews.com/hub/canada",
            ),
            result(
                "CBC News - Canada",
                "Your source for Canadian news in English.",
                "https://www.cbc.ca/news/canada",
            ),
            result(
                "CTV News - Canada",
                "Latest news, travel, politics, money, jobs and more.",
                "https://www.ctvnews.ca/canada",
            ),
        ];
        let ranked = rank_search_results_at("Canada news today", &results, NOW);
        let top: Vec<&str> = ranked[..3]
            .iter()
            .map(|ranked| ranked.result.url.as_str())
            .collect();
        assert!(top.contains(&"https://apnews.com/hub/canada"), "{top:?}");
        assert!(top.contains(&"https://www.cbc.ca/news/canada"), "{top:?}");
        assert!(top.contains(&"https://www.ctvnews.ca/canada"), "{top:?}");
        assert!(
            ranked
                .last()
                .expect("ranked")
                .result
                .url
                .starts_with("https://sports.yahoo.com/")
        );
    }

    /// Oracle: `tests/test_search_ranking_subject_substring.py`.
    #[test]
    fn a_substring_term_does_not_inflate_snippet_relevance() {
        let results = [
            result(
                "Networking notes",
                "weather updates today",
                "https://example.org/c",
            ),
            result(
                "Networking notes",
                "transport and support",
                "https://example.org/b",
            ),
        ];
        let ranked = rank_search_results_at("port forwarding", &results, NOW);
        assert_eq!(ranked[0].result.url, "https://example.org/c");
    }

    #[test]
    fn an_offtopic_subject_substring_does_not_escape_the_penalty() {
        let filler = "regional market report covered many provincial topics and figures in detail over the period with extra commentary and analysis written for readers wanting more depth on the matter at hand and well into the following week ahead";
        let results = [
            result(
                "Daily roundup",
                &format!("business economy and policy. {filler}"),
                "https://example.org/b",
            ),
            result(
                "Daily roundup",
                &format!("us economy and policy. {filler}"),
                "https://example.org/a",
            ),
        ];
        let ranked = rank_search_results_at("us news", &results, NOW);
        assert_eq!(ranked[0].result.url, "https://example.org/a");
    }

    /// Oracle: `tests/test_search_ranking_sports_substring.py`.
    #[test]
    fn transport_is_not_penalised_as_a_sports_page() {
        let results = [
            result(
                "City transport plan",
                "the transport plan details and sport",
                "https://example.org/b",
            ),
            result(
                "City transport plan",
                "the transport plan details",
                "https://example.org/a",
            ),
        ];
        let ranked = rank_search_results_at("latest transport news", &results, NOW);
        assert_eq!(ranked[0].result.url, "https://example.org/a");
    }

    #[test]
    fn recency_breaks_an_otherwise_identical_tie() {
        let mut older = result("Report", "x", "https://example.org/a");
        let mut newer = result("Report", "x", "https://example.org/b");
        older.age = Some("2026-01-01".to_owned());
        newer.age = Some("2026-01-29".to_owned());
        let results = [older, newer];
        let ranked = rank_search_results_at("report", &results, at("2026-01-31"));
        assert_eq!(ranked[0].result.url, "https://example.org/b");
        assert_eq!(ranked[1].result.url, "https://example.org/a");
        assert!(
            score("report", &results[1], at("2026-01-31"))
                > score("report", &results[0], at("2026-01-31"))
        );
    }

    // These are exact literal constants from the Python test suite, not
    // computed values, so exact equality is the intended assertion.
    #[expect(
        clippy::float_cmp,
        reason = "expectations are exact literals from the Python test suite"
    )]
    #[test]
    fn equal_scores_keep_input_order() {
        let results = [
            result("Same", "x", "https://example.org/first"),
            result("Same", "x", "https://example.org/second"),
        ];
        let ranked = rank_search_results_at("nothing matches", &results, NOW);
        assert_eq!(ranked[0].result.url, "https://example.org/first");
        assert_eq!(ranked[1].result.url, "https://example.org/second");
        assert_eq!(ranked[0].score, ranked[1].score);
    }
}
