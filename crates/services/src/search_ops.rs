//! Search-analytics, cache-invalidation and task-endpoint decisions from the
//! Python search/task helpers. Pure: no clock, no files, no network.

use std::collections::BTreeMap;

/// Analytics counters from `services/search/analytics.py`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchAnalytics {
    /// Total executions.
    pub total_queries: u64,
    /// Successful executions.
    pub successful_queries: u64,
    /// Failed executions.
    pub failed_queries: u64,
    /// Cache hits.
    pub cache_hits: u64,
    /// Cache misses.
    pub cache_misses: u64,
    /// Per-query (count, successes).
    pub query_patterns: BTreeMap<String, (u64, u64)>,
}

impl SearchAnalytics {
    /// Applies `_record_query` exactly: every execution increments total and
    /// one of success/failure, and one of hits/misses; a query pattern keeps
    /// its own count and successes.
    pub fn record(&mut self, query: &str, success: bool, cache_hit: bool) {
        self.total_queries += 1;
        if success {
            self.successful_queries += 1;
        } else {
            self.failed_queries += 1;
        }
        if cache_hit {
            self.cache_hits += 1;
        } else {
            self.cache_misses += 1;
        }
        let entry = self.query_patterns.entry(query.to_owned()).or_default();
        entry.0 += 1;
        if success {
            entry.1 += 1;
        }
    }

    /// Aggregated stats from `get_search_stats`. A denominator of zero is
    /// replaced with 1 (Python's `or 1`), never divided by zero.
    #[must_use]
    pub fn stats(&self, runtime_hits: u64, runtime_misses: u64, evictions: u64) -> SearchStats {
        // Bounded counters fit f64 exactly; cast once through u32 so clippy
        // can prove there is no precision loss on a 52-bit mantissa.
        let total = f64::from(u32::try_from(self.total_queries.max(1)).unwrap_or(u32::MAX));
        let hits = f64::from(u32::try_from(self.successful_queries).unwrap_or(u32::MAX));
        let cache_hits = f64::from(u32::try_from(self.cache_hits).unwrap_or(u32::MAX));
        let cache_total = f64::from(
            u32::try_from(self.cache_hits.saturating_add(self.cache_misses).max(1))
                .unwrap_or(u32::MAX),
        );
        let mut patterns: Vec<(&str, u64)> = self
            .query_patterns
            .iter()
            .map(|(query, (count, _))| (query.as_str(), *count))
            .collect();
        // Python's Counter.most_common breaks ties by first insertion order;
        // BTreeMap sorts by key, so sort by descending count then key for a
        // deterministic, documented tie-break.
        patterns.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        SearchStats {
            most_common_queries: patterns
                .into_iter()
                .take(5)
                .map(|(query, _)| query.to_owned())
                .collect(),
            success_rate: hits / total,
            cache_hit_rate: cache_hits / cache_total,
            total_queries: self.total_queries,
            successful_queries: self.successful_queries,
            failed_queries: self.failed_queries,
            cache_hits: self.cache_hits,
            cache_misses: self.cache_misses,
            cache_evictions: evictions,
            runtime_cache_hits: runtime_hits,
            runtime_cache_misses: runtime_misses,
        }
    }
}

/// The aggregated report shape from `get_search_stats`.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchStats {
    /// The five most frequent queries.
    pub most_common_queries: Vec<String>,
    /// Successful / total.
    pub success_rate: f64,
    /// Hits / (hits + misses).
    pub cache_hit_rate: f64,
    /// Total executions.
    pub total_queries: u64,
    /// Successful executions.
    pub successful_queries: u64,
    /// Failed executions.
    pub failed_queries: u64,
    /// Cache hits.
    pub cache_hits: u64,
    /// Cache misses.
    pub cache_misses: u64,
    /// Runtime evictions.
    pub cache_evictions: u64,
    /// Runtime hits.
    pub runtime_cache_hits: u64,
    /// Runtime misses.
    pub runtime_cache_misses: u64,
}

/// The cache-invalidation decision from `services/search/core.py:220-245`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidateScope {
    /// Drop every cache entry (`query is None`).
    All,
    /// Drop only the key for this query, built with Python's
    /// `f"{query}|{result_count}|None"` — the write path's default count.
    Query {
        /// The configured result count (default 5).
        result_count: u32,
    },
}

/// Builds the cache key for a scoped invalidation.
#[must_use]
pub fn cache_invalidation_key(query: &str, scope: InvalidateScope) -> Option<String> {
    match scope {
        InvalidateScope::All => None,
        InvalidateScope::Query { result_count } => Some(format!("{query}|{result_count}|None")),
    }
}

/// One ordered LLM candidate, from `src/task_endpoint.py:11-73`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCandidate {
    /// Endpoint URL.
    pub url: String,
    /// Model id.
    pub model: String,
}

/// Resolves the ordered background-task candidate chain, dropping incomplete
/// or duplicate `(url, model)` pairs while preserving first occurrence order.
///
/// Python's order is: configured-task (or caller fallback), utility, default,
/// then the utility fallback chain. Callers supply each stage as an `Option`
/// so this decision never reads settings or the network.
#[must_use]
pub fn resolve_task_candidates(stages: &[Option<TaskCandidate>]) -> Vec<TaskCandidate> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for stage in stages.iter().flatten() {
        if stage.url.is_empty() || stage.model.is_empty() {
            continue;
        }
        if seen.insert((stage.url.clone(), stage.model.clone())) {
            out.push(stage.clone());
        }
    }
    out
}

/// Whether an admin-only task action may run, from
/// `src/task_action_policy.py:5-47`. A non-admin is refused before any action
/// body, and an unknown action fails closed.
#[must_use]
pub fn task_action_allowed(action: &str, is_admin: bool, admin_only: &[&str]) -> bool {
    if !admin_only.contains(&action) {
        return true;
    }
    is_admin
}

/// Low-quality markers from `src/research_utils.py:30-63`, in Python order.
pub const LOW_QUALITY_MARKERS: [&str; 16] = [
    "insufficient to",
    "content is insufficient",
    "no substantive data",
    "does not contain",
    "not relevant to",
    "no relevant information",
    "unable to extract",
    "completely unrelated",
    "boilerplate",
    "footer text",
    "cookie consent",
    "cookie banner",
    "cookie notice",
    "copyright notice",
    "copyright footer",
    "all rights reserved",
];

/// `is_low_quality`: an empty/non-string summary is low quality; otherwise any
/// marker (case-insensitive) rejects it. A bare "cookie" or "copyright" is
/// deliberately NOT a marker — legitimate findings can discuss them.
#[must_use]
pub fn is_low_quality(summary: Option<&str>) -> bool {
    let Some(summary) = summary else {
        return true;
    };
    if summary.is_empty() {
        return true;
    }
    let lower = summary.to_ascii_lowercase();
    LOW_QUALITY_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analytics_record_and_stats_match_python() {
        let mut a = SearchAnalytics::default();
        a.record("weather", true, true);
        a.record("weather", false, false);
        a.record("news", true, false);
        assert_eq!(a.total_queries, 3);
        assert_eq!(a.successful_queries, 2);
        assert_eq!(a.failed_queries, 1);
        let stats = a.stats(4, 6, 1);
        assert_eq!(stats.total_queries, 3);
        assert!((stats.success_rate - 2.0 / 3.0).abs() < 1e-12);
        assert!((stats.cache_hit_rate - 1.0 / 3.0).abs() < 1e-12);
        assert_eq!(stats.most_common_queries, ["weather", "news"]);
        assert_eq!(stats.runtime_cache_hits, 4);

        // Zero counters must not produce NaN (Python's `or 1`).
        let empty = SearchAnalytics::default().stats(0, 0, 0);
        assert_eq!(empty.success_rate, 0.0);
        assert_eq!(empty.cache_hit_rate, 0.0);
    }

    #[test]
    fn cache_invalidation_uses_the_writers_default_count() {
        assert_eq!(cache_invalidation_key("x", InvalidateScope::All), None);
        assert_eq!(
            cache_invalidation_key("x", InvalidateScope::Query { result_count: 5 }),
            Some("x|5|None".to_owned())
        );
    }

    #[test]
    fn task_candidates_are_ordered_deduplicated_and_complete_only() {
        let candidate = |url: &str, model: &str| TaskCandidate {
            url: url.to_owned(),
            model: model.to_owned(),
        };
        let stages = [
            Some(candidate("task", "m1")),
            Some(candidate("task", "m1")), // duplicate dropped
            Some(candidate("utility", "m2")),
            Some(candidate("", "m3")), // incomplete dropped
            Some(candidate("default", "m4")),
        ];
        let out = resolve_task_candidates(&stages);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].url, "task");
        assert_eq!(out[1].url, "utility");
        assert_eq!(out[2].url, "default");
    }

    #[test]
    fn admin_only_task_actions_are_refused_for_non_admins() {
        assert!(task_action_allowed("ping", false, &["wipe"]));
        assert!(!task_action_allowed("wipe", false, &["wipe"]));
        assert!(task_action_allowed("wipe", true, &["wipe"]));
    }

    #[test]
    fn low_quality_markers_are_exact_phrases_not_bare_words() {
        assert!(is_low_quality(None));
        assert!(is_low_quality(Some("")));
        assert!(is_low_quality(Some(
            "The CONTENT IS INSUFFICIENT to answer"
        )));
        assert!(is_low_quality(Some("cookie banner text")));
        assert!(!is_low_quality(Some(
            "The site discusses cookies and copyright law"
        )));
    }
}
