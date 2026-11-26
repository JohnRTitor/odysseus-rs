//! Behavioural tests for the pure search decisions in
//! `odysseus_services::search::more`.
//!
//! These pin the load-bearing invariants: exactly seven providers with exact
//! per-provider `SafeSearch` values; the `SearXNG` ladder's exact order with no
//! stage skipped; the comprehensive pipeline's chain × 2 → rank → filter →
//! fetch order; the one-based `source_index` that survives filtering, parallel
//! completion and redirects; the HTML/PDF/text/JSON branch; the secret-free
//! config and query-route decisions; and the per-hop re-validation and
//! re-pinning of every redirect. A stubbed, reordered or simplified decision
//! fails at least one test in every group.

use std::{
    cell::RefCell,
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};

use odysseus_services::{
    net::{
        ssrf::{Policy, SsrfError},
        web_fetch_policy::MAX_REDIRECTS,
    },
    search::more::{
        ATTEMPTS_PER_PROVIDER, AttemptOutcome, ConfigValue, ContentFormat, ContentLabel,
        FetchedBlock, IndexedResult, NEWS_HINTS, PdfOutcome, PipelineStage,
        Provider::{self, *},
        QueryRejection, RedirectError, SafeSearchLevel, SafeSearchScheme, SearxngPhase,
        SourceIndex, THIN_CONTENT_CHARS,
        TimeFilter::*,
        available_providers, build_provider_chain, classify_content, degradation_phases,
        fetch_count, is_news_query, is_secret_key, json_phases, label_fetched_blocks,
        needs_body_fallback, next_phase, pdf_outcome, plan_for_phase, plan_pipeline,
        query_route_decision, resolve_location, safe_search_for, sanitize_config,
        search_config_view, time_range_for, validate_redirect_chain,
    },
};

// ── T1100: exactly seven providers, exact per-provider SafeSearch ──────────

#[test]
fn there_are_exactly_seven_providers_with_exact_ids_and_labels() {
    assert_eq!(Provider::ALL.len(), 7);
    let ids: Vec<&str> = Provider::ALL.iter().map(|p| p.id()).collect();
    assert_eq!(
        ids,
        [
            "searxng",
            "brave",
            "duckduckgo",
            "google_pse",
            "tavily",
            "serper",
            "disabled"
        ]
    );
    let labels: Vec<&str> = Provider::ALL.iter().map(|p| p.label()).collect();
    assert_eq!(
        labels,
        [
            "SearXNG",
            "Brave Search",
            "DuckDuckGo",
            "Google PSE",
            "Tavily",
            "Serper",
            "Disabled"
        ]
    );
    for provider in Provider::ALL {
        assert_eq!(Provider::from_id(provider.id()), Some(provider));
    }
    assert_eq!(Provider::from_id("bogus"), None);
}

#[test]
fn provider_key_and_url_requirements_are_exact() {
    let needs_key: Vec<bool> = Provider::ALL.iter().map(|p| p.needs_key()).collect();
    assert_eq!(needs_key, [false, true, false, true, true, true, false]);
    let needs_url: Vec<bool> = Provider::ALL.iter().map(|p| p.needs_url()).collect();
    assert_eq!(needs_url, [true, false, false, false, false, false, false]);
}

#[test]
fn safesearch_aliases_normalise_and_unknowns_fail_closed_to_strict() {
    for raw in ["strict", "on", "high", "2", "STRICT", " strict "] {
        assert_eq!(
            SafeSearchLevel::parse(raw),
            SafeSearchLevel::Strict,
            "{raw}"
        );
    }
    for raw in ["moderate", "medium", "1", "default", "MODERATE"] {
        assert_eq!(
            SafeSearchLevel::parse(raw),
            SafeSearchLevel::Moderate,
            "{raw}"
        );
    }
    for raw in ["off", "none", "disabled", "0", "OFF"] {
        assert_eq!(SafeSearchLevel::parse(raw), SafeSearchLevel::Off, "{raw}");
    }
    assert_eq!(SafeSearchLevel::parse("garbage"), SafeSearchLevel::Strict);
    assert_eq!(SafeSearchLevel::parse(""), SafeSearchLevel::Strict);
    assert_eq!(SafeSearchLevel::ALL.len(), 3);
}

#[test]
fn every_safesearch_scheme_has_the_exact_provider_values() {
    // strict, moderate, off — one exact table for all six knobs.
    let expected: Vec<[Option<&str>; 3]> = vec![
        [Some("2"), Some("1"), Some("0")],               // searxng
        [Some("strict"), Some("moderate"), Some("off")], // brave
        [Some("on"), Some("moderate"), Some("off")],     // ddg library
        [Some("1"), Some("-1"), Some("-2")],             // ddg html
        [Some("active"), Some("active"), None],          // google pse
        [Some("active"), Some("active"), None],          // serper
    ];
    assert_eq!(SafeSearchScheme::ALL.len(), 6);
    for (scheme, values) in SafeSearchScheme::ALL.into_iter().zip(expected) {
        for (level, want) in SafeSearchLevel::ALL.into_iter().zip(values) {
            assert_eq!(scheme.value(level), want, "{scheme:?} / {level:?}");
        }
    }
}

#[test]
fn provider_safesearch_uses_the_ddg_library_scheme_and_omits_tavily() {
    let expected: Vec<[Option<&str>; 3]> = vec![
        [Some("2"), Some("1"), Some("0")],               // searxng
        [Some("strict"), Some("moderate"), Some("off")], // brave
        [Some("on"), Some("moderate"), Some("off")],     // duckduckgo (library path)
        [Some("active"), Some("active"), None],          // google_pse
        [None, None, None],                              // tavily has no knob
        [Some("active"), Some("active"), None],          // serper
        [None, None, None],                              // disabled
    ];
    for (provider, values) in Provider::ALL.into_iter().zip(expected) {
        for (level, want) in SafeSearchLevel::ALL.into_iter().zip(values) {
            assert_eq!(
                safe_search_for(provider, level),
                want,
                "{provider:?} / {level:?}"
            );
        }
    }
}

// ── T1101: SearXNG's exact degradation ladder ──────────────────────────────

#[test]
fn news_detection_uses_freshness_or_a_hint_substring() {
    assert!(!is_news_query("weather in Berlin", None));
    assert!(is_news_query("weather in Berlin", Some(Day)));
    assert!(is_news_query("Canada LATEST news", None));
    assert!(is_news_query("nyheter idag", None));
    assert_eq!(NEWS_HINTS.len(), 7);
}

#[test]
fn day_and_week_widen_to_a_week_and_month_year_pass_through() {
    assert_eq!(time_range_for(Day), Some("week"));
    assert_eq!(time_range_for(Week), Some("week"));
    assert_eq!(time_range_for(Month), Some("month"));
    assert_eq!(time_range_for(Year), Some("year"));
}

#[test]
fn the_news_ladder_and_plain_ladder_have_exact_unskipped_orders() {
    assert_eq!(
        degradation_phases("Canada latest news", Some(Day)),
        [
            SearxngPhase::Initial,
            SearxngPhase::General,
            SearxngPhase::DropLanguage,
            SearxngPhase::DropEngines,
            SearxngPhase::HtmlScrape,
        ]
    );
    assert_eq!(
        degradation_phases("weather in Berlin", None),
        [
            SearxngPhase::Initial,
            SearxngPhase::DropLanguage,
            SearxngPhase::DropEngines,
            SearxngPhase::HtmlScrape,
        ]
    );
    assert_eq!(
        json_phases("Canada latest news", Some(Day)),
        degradation_phases("Canada latest news", Some(Day))[..4]
    );
}

#[test]
fn each_rung_removes_exactly_one_constraint_in_order() {
    let query = "Canada latest news";
    let filter = Some(Day);
    let initial = plan_for_phase(
        query,
        filter,
        SearxngPhase::Initial,
        "bing,mojeek,presearch",
    );
    assert_eq!(initial.category, "news");
    assert_eq!(initial.language, Some("en"));
    assert_eq!(initial.engines, None);
    assert_eq!(initial.time_range, Some("week"));
    assert!(!initial.html);

    let general = plan_for_phase(
        query,
        filter,
        SearxngPhase::General,
        "bing,mojeek,presearch",
    );
    assert_eq!(general.category, "general");
    assert_eq!(general.language, Some("en"));
    assert_eq!(general.engines.as_deref(), Some("bing,mojeek,presearch"));
    assert_eq!(general.time_range, None);

    let no_language = plan_for_phase(
        query,
        filter,
        SearxngPhase::DropLanguage,
        "bing,mojeek,presearch",
    );
    assert_eq!(no_language.language, None);
    assert_eq!(
        no_language.engines.as_deref(),
        Some("bing,mojeek,presearch")
    );

    let no_engines = plan_for_phase(
        query,
        filter,
        SearxngPhase::DropEngines,
        "bing,mojeek,presearch",
    );
    assert_eq!(no_engines.language, None);
    assert_eq!(no_engines.engines, None);

    let html = plan_for_phase(
        query,
        filter,
        SearxngPhase::HtmlScrape,
        "bing,mojeek,presearch",
    );
    assert!(html.html);
    assert_eq!(html.engines, None);
}

#[test]
fn empty_results_advance_one_rung_and_errors_jump_straight_to_html() {
    let phases = degradation_phases("Canada latest news", Some(Day));
    let mut current = SearxngPhase::Initial;
    for want in [
        SearxngPhase::General,
        SearxngPhase::DropLanguage,
        SearxngPhase::DropEngines,
    ] {
        current = next_phase(&phases, current, AttemptOutcome::Empty).expect("another rung");
        assert_eq!(current, want);
    }
    assert_eq!(next_phase(&phases, current, AttemptOutcome::Empty), None);
    assert_eq!(
        next_phase(&phases, SearxngPhase::Initial, AttemptOutcome::Error),
        Some(SearxngPhase::HtmlScrape)
    );
    assert_eq!(
        next_phase(&phases, current, AttemptOutcome::Error),
        Some(SearxngPhase::HtmlScrape)
    );
    assert_eq!(next_phase(&phases, current, AttemptOutcome::Results), None);
    assert_eq!(
        next_phase(&phases, SearxngPhase::HtmlScrape, AttemptOutcome::Error),
        None
    );
}

// ── T1102: chain × 2 → rank → filter → parallel fetch ──────────────────────

#[test]
fn pipeline_stages_are_in_the_exact_execution_order() {
    assert_eq!(
        PipelineStage::ALL,
        [
            PipelineStage::ProviderChain,
            PipelineStage::Rank,
            PipelineStage::Filter,
            PipelineStage::ParallelFetch,
        ]
    );
    let plan = plan_pipeline("searxng", None);
    assert_eq!(plan.stages, PipelineStage::ALL);
    assert_eq!(plan.attempts_per_provider, 2);
    assert_eq!(ATTEMPTS_PER_PROVIDER, 2);
}

/// Python's `services/search/core.py` has exactly four distinct phases: the
/// provider loop at `:283-302` (whose two attempts are nested *inside* the
/// chain loop, so they are not a separate stage), `rank_search_results` at
/// `:318`, the URL filters at `:321-347` and the `ThreadPoolExecutor` fetch at
/// `:365-383`. A fifth stage would misdescribe the source.
#[test]
fn pipeline_stages_have_four_phases_not_five() {
    assert_eq!(PipelineStage::ALL.len(), 4);
    assert_eq!(plan_pipeline("searxng", None).stages.len(), 4);
    assert_eq!(ATTEMPTS_PER_PROVIDER, 2, "retries stay inside stage 1");
}

#[test]
fn provider_chain_starts_with_primary_dedups_and_skips_disabled() {
    assert_eq!(
        build_provider_chain("searxng", None),
        ["searxng", "duckduckgo"]
    );
    assert_eq!(
        build_provider_chain("brave", Some("tavily, brave, disabled, tavily, , serper")),
        ["brave", "tavily", "serper"]
    );
    assert_eq!(
        build_provider_chain("duckduckgo", Some("duckduckgo")),
        ["duckduckgo"]
    );
}

#[test]
fn a_disabled_provider_stops_before_the_first_stage() {
    let plan = plan_pipeline("disabled", None);
    assert!(plan.stopped_early);
    assert_eq!(plan.stages, Vec::<PipelineStage>::new());
    assert_eq!(plan.provider_chain, Vec::<String>::new());
    assert_eq!(plan.attempts_per_provider, 2);
}

#[test]
fn fetch_count_is_the_larger_of_result_count_and_max_pages() {
    assert_eq!(fetch_count(5, 3), 5);
    assert_eq!(fetch_count(3, 10), 10);
    assert_eq!(fetch_count(7, 7), 7);
}

// ── T1103: source_index survives filtering, fetching and redirects ─────────

fn ranked() -> Vec<IndexedResult> {
    [
        ("http://one.example/a", "One"),
        ("http://two.example/b", "Two"),
        ("http://three.example/c", "Three"),
        ("http://four.example/d", "Four"),
    ]
    .into_iter()
    .map(|(url, title)| IndexedResult {
        url: url.to_owned(),
        title: title.to_owned(),
    })
    .collect()
}

#[test]
fn source_indices_are_one_based_and_filtering_does_not_renumber() {
    let index = SourceIndex::from_results(&ranked());
    assert_eq!(index.entries().len(), 4);
    assert_eq!(index.entries()[0].index, 1);
    assert_eq!(index.entries()[3].index, 4);
    assert_eq!(index.index_for("http://three.example/c"), Some(3));

    // Only sources 1 and 3 survive, but they stay [1] and [3] — never [1]/[2].
    let kept = index.retained(|entry| matches!(entry.index, 1 | 3));
    assert_eq!(kept.iter().map(|e| e.index).collect::<Vec<_>>(), [1, 3]);
    assert_eq!(kept[1].url, "http://three.example/c");
}

#[test]
fn duplicate_urls_keep_the_last_index_like_the_python_dict_comprehension() {
    let results = [
        IndexedResult {
            url: "http://dup.example/x".to_owned(),
            title: "first".to_owned(),
        },
        IndexedResult {
            url: "http://other.example/y".to_owned(),
            title: "other".to_owned(),
        },
        IndexedResult {
            url: "http://dup.example/x".to_owned(),
            title: "last".to_owned(),
        },
    ];
    let index = SourceIndex::from_results(&results);
    assert_eq!(index.entries().len(), 3);
    assert_eq!(index.index_for("http://dup.example/x"), Some(3));
}

#[test]
fn content_blocks_are_labelled_by_source_not_completion_order() {
    let index = SourceIndex::from_results(&ranked());
    // The second source finishes first, then the first — the reverse of the
    // order the model saw in the sources block.
    let fetched = [
        FetchedBlock {
            requested_url: "http://two.example/b".to_owned(),
            final_url: "http://two.example/b".to_owned(),
            content: "second".to_owned(),
        },
        FetchedBlock {
            requested_url: "http://one.example/a".to_owned(),
            final_url: "http://one.example/a".to_owned(),
            content: "first".to_owned(),
        },
    ];
    let blocks = label_fetched_blocks(&index, &fetched);
    assert_eq!(blocks.len(), 2);
    assert_eq!(blocks[0].label.render(), "[CONTENT 1]");
    assert_eq!(blocks[1].label.render(), "[CONTENT 2]");
    assert_eq!(blocks[0].content, "first");
    assert_eq!(blocks[1].content, "second");
    assert_eq!(blocks[0].source_index, Some(1));
    assert_eq!(blocks[1].source_index, Some(2));
}

#[test]
fn a_redirected_fetch_keeps_the_index_of_the_url_it_was_requested_with() {
    let index = SourceIndex::from_results(&ranked());
    let fetched = [FetchedBlock {
        requested_url: "http://two.example/b".to_owned(),
        final_url: "http://final.example/landing".to_owned(),
        content: "redirected body".to_owned(),
    }];
    let blocks = label_fetched_blocks(&index, &fetched);
    assert_eq!(blocks[0].label, ContentLabel::Numbered(2));
    assert_eq!(blocks[0].label.render(), "[CONTENT 2]");
    assert_eq!(blocks[0].final_url, "http://final.example/landing");
    assert_eq!(index.index_for("http://final.example/landing"), None);
}

#[test]
fn an_unmatched_fetch_is_unnumbered_and_sorted_last() {
    let index = SourceIndex::from_results(&ranked());
    let fetched = [
        FetchedBlock {
            requested_url: "http://unknown.example/z".to_owned(),
            final_url: "http://unknown.example/z".to_owned(),
            content: "unknown".to_owned(),
        },
        FetchedBlock {
            requested_url: "http://one.example/a".to_owned(),
            final_url: "http://one.example/a".to_owned(),
            content: "known".to_owned(),
        },
    ];
    let blocks = label_fetched_blocks(&index, &fetched);
    assert_eq!(blocks[0].label.render(), "[CONTENT 1]");
    assert_eq!(blocks[1].label, ContentLabel::Unnumbered);
    assert_eq!(blocks[1].label.render(), "[CONTENT]");
    assert_eq!(blocks[1].source_index, None);
    assert_eq!(blocks[1].content, "unknown");
}

// ── T1105: the HTML/PDF/text/JSON branch ───────────────────────────────────

#[test]
fn content_format_matrix_is_exact() {
    let cases = [
        (
            "text/html; charset=utf-8",
            "http://a.example/page",
            ContentFormat::Html,
        ),
        (
            "application/xhtml+xml",
            "http://a.example/page",
            ContentFormat::Html,
        ),
        (
            "application/octet-stream",
            "http://a.example/page",
            ContentFormat::Html,
        ),
        (
            "application/pdf",
            "http://a.example/doc",
            ContentFormat::Pdf,
        ),
        (
            "application/octet-stream",
            "http://a.example/doc.PDF",
            ContentFormat::Pdf,
        ),
        (
            "text/plain",
            "http://a.example/notes.md",
            ContentFormat::Text,
        ),
        (
            "text/markdown",
            "http://a.example/notes",
            ContentFormat::Text,
        ),
        (
            "application/octet-stream",
            "http://a.example/file.txt",
            ContentFormat::Text,
        ),
        (
            "text/plain",
            "http://a.example/file.jsonl?x=1",
            ContentFormat::Json,
        ),
        (
            "application/json",
            "http://a.example/api",
            ContentFormat::Json,
        ),
        (
            "application/ld+json",
            "http://a.example/api#frag",
            ContentFormat::Json,
        ),
        (
            "text/plain",
            "http://a.example/api#notes.md",
            ContentFormat::Text,
        ),
    ];
    for (mime, url, want) in cases {
        assert_eq!(classify_content(mime, url), want, "{mime} / {url}");
    }
}

#[test]
fn a_truncated_pdf_is_refused_and_thin_html_uses_the_body_fallback() {
    assert_eq!(pdf_outcome(false), PdfOutcome::Extract);
    assert_eq!(pdf_outcome(true), PdfOutcome::RefuseTooLarge);
    assert_eq!(THIN_CONTENT_CHARS, 600);
    assert!(needs_body_fallback(599));
    assert!(!needs_body_fallback(600));
    assert!(!needs_body_fallback(1200));
}

// ── T1109: config, providers and the query route ───────────────────────────

#[test]
fn secret_strings_are_stripped_but_presence_flags_survive() {
    assert!(is_secret_key("brave_api_key"));
    assert!(is_secret_key("google_pse_key"));
    assert!(is_secret_key("search_token"));
    assert!(is_secret_key("client_secret"));
    // `has_api_key` is name-matched as a credential key, just like Python's
    // `_is_secret_key`; it survives only because its value is a boolean, and
    // the public config filter drops string-valued secret keys exclusively.
    assert!(is_secret_key("has_api_key"));
    assert!(!is_secret_key("search_url"));

    let mut raw = BTreeMap::new();
    raw.insert(
        "brave_api_key".to_owned(),
        ConfigValue::Text("s3cr3t".to_owned()),
    );
    raw.insert(
        "search_api_key".to_owned(),
        ConfigValue::Text("legacy".to_owned()),
    );
    raw.insert("has_api_key".to_owned(), ConfigValue::Flag(true));
    raw.insert("result_count".to_owned(), ConfigValue::Count(5));
    raw.insert(
        "search_url".to_owned(),
        ConfigValue::Text("http://searx".to_owned()),
    );
    let clean = sanitize_config(&raw);
    assert_eq!(clean.len(), 3);
    assert!(!clean.contains_key("brave_api_key"));
    assert!(!clean.contains_key("search_api_key"));
    assert_eq!(clean.get("has_api_key"), Some(&ConfigValue::Flag(true)));
    assert_eq!(clean.get("result_count"), Some(&ConfigValue::Count(5)));
    assert_eq!(
        clean.get("search_url"),
        Some(&ConfigValue::Text("http://searx".to_owned()))
    );
}

#[test]
fn the_public_config_view_exposes_only_presence_and_the_instance_url() {
    let view = search_config_view("searxng", "brave", true, 5, None);
    let mut want = BTreeMap::new();
    want.insert(
        "primary_provider".to_owned(),
        ConfigValue::Text("searxng".to_owned()),
    );
    want.insert(
        "active_provider".to_owned(),
        ConfigValue::Text("brave".to_owned()),
    );
    want.insert("has_api_key".to_owned(), ConfigValue::Flag(true));
    want.insert("result_count".to_owned(), ConfigValue::Count(5));
    assert_eq!(view, want);

    let with_url = search_config_view("searxng", "searxng", false, 7, Some("http://searx/"));
    assert_eq!(
        with_url.get("search_url"),
        Some(&ConfigValue::Text("http://searx/".to_owned()))
    );
    assert_eq!(with_url.get("has_api_key"), Some(&ConfigValue::Flag(false)));
}

#[test]
fn the_provider_list_excludes_disabled_and_checks_key_or_url() {
    let providers = available_providers(|provider| provider == Brave, true);
    assert_eq!(providers.len(), 6);
    assert_eq!(providers[0].id, "searxng");
    assert!(providers[0].available);
    assert_eq!(providers[1].label, "Brave Search");
    assert!(providers[1].available);
    assert_eq!(providers[2].label, "DuckDuckGo");
    assert!(providers[2].available);
    assert!(!providers[3].available, "google_pse needs a key");
    assert!(!providers[4].available, "tavily needs a key");
    assert!(!providers[5].available, "serper needs a key");
    assert!(!providers.iter().any(|p| p.id == "disabled"));

    let no_url = available_providers(|_| false, false);
    assert!(!no_url[0].available, "searxng needs an instance URL");
}

#[test]
fn the_query_route_validates_provider_and_caps_count() {
    assert_eq!(
        query_route_decision("  python async  ", "brave", 50),
        Ok(odysseus_services::search::more::QueryRequest {
            query: "python async".to_owned(),
            provider: Brave,
            count: 20,
        })
    );
    assert_eq!(
        query_route_decision("x", "duckduckgo", 0).map(|r| r.count),
        Ok(10)
    );
    assert_eq!(
        query_route_decision("x", "google_pse", 3).map(|r| r.provider),
        Ok(GooglePse)
    );
    assert_eq!(
        query_route_decision("  ", "brave", 5),
        Err(QueryRejection::MissingQuery)
    );
    assert_eq!(
        query_route_decision("x", "bogus", 5),
        Err(QueryRejection::UnknownProvider)
    );
    assert_eq!(
        query_route_decision("x", "disabled", 5),
        Err(QueryRejection::UnknownProvider)
    );
}

// ── T1112: every redirect hop re-validated and re-pinned ───────────────────

fn resolver<'a>(
    entries: &'a [(&'a str, &'a [&'a str])],
    calls: &'a RefCell<Vec<String>>,
) -> impl Fn(&str) -> Result<Vec<String>, String> + 'a {
    move |host| {
        calls.borrow_mut().push(host.to_owned());
        entries
            .iter()
            .find(|(name, _)| *name == host)
            .map(|(_, ips)| ips.iter().map(|ip| (*ip).to_owned()).collect())
            .ok_or_else(|| format!("unresolvable: {host}"))
    }
}

fn ip(octets: [u8; 4]) -> IpAddr {
    IpAddr::V4(Ipv4Addr::from(octets))
}

#[test]
fn every_redirect_hop_is_revalidated_and_repinned_to_its_own_ips() {
    let entries = [
        ("a.example", &["93.184.216.34"][..]),
        ("b.example", &["8.8.8.8"][..]),
        ("c.example", &["1.1.1.1"][..]),
    ];
    let calls = RefCell::new(Vec::new());
    let resolve = resolver(&entries, &calls);
    let locations = [
        "http://b.example/next".to_owned(),
        "http://c.example/final".to_owned(),
    ];
    let hops = validate_redirect_chain(
        "http://a.example/start",
        &locations,
        &Policy::public_only(),
        &resolve,
    )
    .expect("all hops are public");

    assert_eq!(hops.len(), 3);
    assert_eq!(
        hops.iter().map(|h| h.host.as_str()).collect::<Vec<_>>(),
        ["a.example", "b.example", "c.example"]
    );
    assert_eq!(hops[0].pinned_ips, [ip([93, 184, 216, 34])]);
    assert_eq!(hops[1].pinned_ips, [ip([8, 8, 8, 8])]);
    assert_eq!(hops[2].pinned_ips, [ip([1, 1, 1, 1])]);
    // A chain that reused the first validation would fail all three checks:
    // every hop must carry a pin from its own resolution, never the original.
    assert_ne!(hops[1].pinned_ips, hops[0].pinned_ips);
    assert_ne!(hops[2].pinned_ips, hops[0].pinned_ips);
    assert_eq!(
        calls.borrow().as_slice(),
        ["a.example", "b.example", "c.example"]
    );
}

#[test]
fn a_private_redirect_target_is_rejected_at_its_own_hop() {
    let entries = [
        ("a.example", &["93.184.216.34"][..]),
        ("b.example", &["10.0.0.5"][..]),
    ];
    let calls = RefCell::new(Vec::new());
    let resolve = resolver(&entries, &calls);
    let locations = ["http://b.example/internal".to_owned()];
    let outcome = validate_redirect_chain(
        "http://a.example/start",
        &locations,
        &Policy::public_only(),
        &resolve,
    );
    assert_eq!(
        outcome,
        Err(RedirectError::Rejected {
            hop: 1,
            url: "http://b.example/internal".to_owned(),
            reason: SsrfError::NotPublic,
        })
    );
    assert_eq!(calls.borrow().as_slice(), ["a.example", "b.example"]);
}

#[test]
fn redirect_hops_are_bounded_and_no_extra_hop_is_validated() {
    let calls = RefCell::new(Vec::new());
    let resolve = |host: &str| -> Result<Vec<String>, String> {
        calls.borrow_mut().push(host.to_owned());
        Ok(vec!["93.184.216.34".to_owned()])
    };
    let locations: Vec<String> = (1..=6)
        .map(|n| format!("http://h{n}.example/next"))
        .collect();
    let outcome = validate_redirect_chain(
        "http://h0.example/start",
        &locations,
        &Policy::public_only(),
        &resolve,
    );
    assert_eq!(MAX_REDIRECTS, 5);
    assert_eq!(
        outcome,
        Err(RedirectError::TooManyRedirects {
            hop: 6,
            url: "http://h5.example/next".to_owned(),
        })
    );
    assert_eq!(
        calls.borrow().as_slice(),
        [
            "h0.example",
            "h1.example",
            "h2.example",
            "h3.example",
            "h4.example",
            "h5.example"
        ]
    );
}

#[test]
fn location_resolution_handles_absolute_scheme_relative_root_relative_and_relative() {
    let base = "http://a.example/dir/page";
    assert_eq!(
        resolve_location(base, "https://b.example/x"),
        "https://b.example/x"
    );
    assert_eq!(
        resolve_location(base, "//b.example/x"),
        "http://b.example/x"
    );
    assert_eq!(resolve_location(base, "/root"), "http://a.example/root");
    assert_eq!(resolve_location(base, "next"), "http://a.example/dir/next");
    assert_eq!(resolve_location(base, "  "), base);
}
