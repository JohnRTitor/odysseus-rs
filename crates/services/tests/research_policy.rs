//! Behavioural tests for the pure research policies in
//! `odysseus_services::research_policy`.
//!
//! Every value here is a constant: no clock is read, no task is spawned, no
//! network call is made and no database is opened. The assertions are written
//! to fail if a policy is stubbed or subtly changed: the exact five-step
//! endpoint order, every clamp bound and default from the Python constants,
//! removal of active HTML, and the strict `< 200 ms` stream budget are all
//! pinned directly.

use odysseus_services::research_policy::{
    AUTO_MAX_ROUNDS, CLEAN_CONTENT_TAGS, CONCURRENCY_DEFAULT, CONCURRENCY_MAX, CONCURRENCY_MIN,
    ENDPOINT_FALLBACK_ORDER, EXTRACTION_TIMEOUT_DEFAULT_SECS, GENERIC_ALLOWED_ATTRS,
    HARD_TIMEOUT_DEFAULT_SECS, HARD_TIMEOUT_MAX_SECS, HARD_TIMEOUT_MIN_SECS, HtmlAttrDecision,
    HtmlTagDecision, JobEvent, JobPhase, LEGACY_POLL_INTERVAL_MS, MAX_ROUNDS_CEILING,
    MAX_TIME_DEFAULT_SECS, MAX_TIME_MAX_SECS, MAX_TIME_MIN_SECS, MIN_ROUNDS_FLOOR,
    PLANNING_TIMEOUT_DEFAULT_SECS, PartialResult, ProgressDelivery, ProgressPhase,
    QUERY_TIMEOUT_DEFAULT_SECS, REPORT_ALLOWED_ATTRS, REPORT_ALLOWED_TAGS, REPORT_URL_SCHEMES,
    RawJobParams, RestartDecision, RunningJob, STREAM_LATENCY_BUDGET_MS, StreamDecision,
    TIMEOUT_MAX_SECS, TIMEOUT_MIN_SECS, attribute_decision, clamp_engine_concurrency,
    clamp_engine_params, clamp_engine_timeout, clamp_job_params, parse_sources,
    poll_violates_budget, restart_decision, sanitize_report_html_policy, select_endpoint,
    stream_decision, tag_decision, url_is_safe,
};

use odysseus_services::research_policy::{
    CompletionGuard, EndpointAvailability, EndpointDecision, EndpointSource, EndpointState,
    HardTimeout,
};

// ─── T1200 — `### Sources` parsing ──────────────────────────────────────────

#[test]
fn sources_are_taken_only_from_the_sources_section() {
    let report = concat!(
        "Intro [body link](https://body.example)\n",
        "\n",
        "## Summary\n",
        "- [Body bullet](https://body.example)\n",
        "\n",
        "### Sources\n",
        "\n",
        "- [Alpha](https://a.example)\n",
        "- [Beta](https://b.example/page)\n",
        "\n",
        "## Notes\n",
        "- [Ignored](https://ignored.example)\n",
    );

    let sources = parse_sources(report);
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0].url, "https://a.example");
    assert_eq!(sources[0].title, "Alpha");
    assert_eq!(sources[0].snippet, "");
    assert_eq!(sources[1].url, "https://b.example/page");
    assert_eq!(sources[1].title, "Beta");
    assert_eq!(sources[1].snippet, "");
}

#[test]
fn multiple_sections_toggle_the_parser_and_single_hash_is_not_a_boundary() {
    let report = concat!(
        "### Sources\n",
        "- [First](https://first.example)\n",
        "### Findings\n",
        "- [Skipped](https://skipped.example)\n",
        "# Sources\n",
        "- [Still skipped](https://skipped-again.example)\n",
        "### sources  \n",
        "- [Second](https://second.example)\n",
        "#### SOURCES\n",
        "- [Third](https://third.example)\n",
        "# Not a heading for the parser\n",
        "- [Still in sources](https://fourth.example)\n",
    );

    let sources = parse_sources(report);
    let urls: Vec<&str> = sources.iter().map(|source| source.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://first.example",
            "https://second.example",
            "https://third.example",
            "https://fourth.example",
        ]
    );
}

#[test]
fn source_links_are_deduped_by_trimmed_url_and_malformed_lines_are_skipped() {
    let report = concat!(
        "### Sources\n",
        "- [One]( https://dup.example )\n",
        "- [Two](https://dup.example)\n",
        "- [  Spaced title  ](https://spaced.example)\n",
        "- [Trailing](https://trailing.example) extra\n",
        "- [Empty](   )\n",
        "* [Wrong bullet](https://wrong.example)\n",
        "- [Unclosed](https://unclosed.example\n",
        "- [Double](https://double.example))\n",
        "- [Last](https://last.example) \n",
    );

    let sources = parse_sources(report);
    let urls: Vec<&str> = sources.iter().map(|source| source.url.as_str()).collect();
    assert_eq!(
        urls,
        [
            "https://dup.example",
            "https://spaced.example",
            "https://last.example",
        ]
    );
    // A second `)` after the link is not `\s*$` in Python's source-link regex.
    assert!(!urls.contains(&"https://double.example"));
    assert_eq!(sources[1].title, "Spaced title");
    assert_eq!(sources[2].title, "Last");
    assert!(sources.iter().all(|source| source.snippet.is_empty()));
}

#[test]
fn source_parser_never_panics_on_malformed_markdown() {
    let inputs = [
        "",
        "###",
        "##",
        "### Sources",
        "### Sources\n- [",
        "### Sources\n- []()\n",
        "### Sources\n- [title](\n",
        "### Sources\n- [title](url) )\n",
        "### Sources\n---\n```\n- [code](https://code.example)\n```\n",
        "### Sources\n- [é](https://ü.example)\n",
        "#### Sources\n- [t](u)\n##### sources\n- [t2](u2)\n",
        "not a heading\n- [t](u)\n",
    ];
    for input in inputs {
        let sources = parse_sources(input);
        assert!(sources.iter().all(|source| !source.url.is_empty()));
    }
}

// ─── T1201 — clamps and job lifecycle ───────────────────────────────────────

#[test]
fn clamp_constants_match_the_python_source_exactly() {
    assert_eq!(AUTO_MAX_ROUNDS, 20);
    assert_eq!(MAX_ROUNDS_CEILING, 20);
    assert_eq!(MAX_TIME_DEFAULT_SECS, 300);
    assert_eq!(MAX_TIME_MIN_SECS, 60);
    assert_eq!(MAX_TIME_MAX_SECS, 1800);
    assert_eq!(TIMEOUT_MIN_SECS, 15);
    assert_eq!(TIMEOUT_MAX_SECS, 3600);
    assert_eq!(EXTRACTION_TIMEOUT_DEFAULT_SECS, 90);
    assert_eq!(PLANNING_TIMEOUT_DEFAULT_SECS, 90);
    assert_eq!(QUERY_TIMEOUT_DEFAULT_SECS, 120);
    assert_eq!(CONCURRENCY_MIN, 1);
    assert_eq!(CONCURRENCY_MAX, 12);
    assert_eq!(CONCURRENCY_DEFAULT, 3);
    assert_eq!(HARD_TIMEOUT_DEFAULT_SECS, 1800);
    assert_eq!(HARD_TIMEOUT_MIN_SECS, 60);
    assert_eq!(HARD_TIMEOUT_MAX_SECS, 86_400);
    assert_eq!(MIN_ROUNDS_FLOOR, 2);
}

#[test]
fn job_params_defaults_match_the_handler_setting_defaults() {
    let params = clamp_job_params(RawJobParams::default());
    assert_eq!(params.max_rounds, 20);
    assert_eq!(params.min_rounds, 18);
    assert_eq!(params.max_time_secs, 300);
    assert_eq!(params.extraction_timeout_secs, 90);
    assert_eq!(params.planning_timeout_secs, 90);
    assert_eq!(params.query_timeout_secs, 90);
    assert_eq!(params.extraction_concurrency, 3);
    assert_eq!(params.hard_timeout, HardTimeout::Bounded(1800));
}

#[test]
fn every_job_parameter_is_clamped_instead_of_rejected_or_passed_through() {
    let high = clamp_job_params(
        RawJobParams::default()
            .with_max_rounds(999)
            .with_max_time_secs(9999)
            .with_extraction_timeout_secs(5000)
            .with_planning_timeout_secs(5000)
            .with_query_timeout_secs(5000)
            .with_extraction_concurrency(99)
            .with_hard_timeout_secs(100_000),
    );
    assert_eq!(high.max_rounds, 20);
    assert_eq!(high.min_rounds, 18);
    assert_eq!(high.max_time_secs, 1800);
    assert_eq!(high.extraction_timeout_secs, 3600);
    assert_eq!(high.planning_timeout_secs, 3600);
    assert_eq!(high.query_timeout_secs, 3600);
    assert_eq!(high.extraction_concurrency, 12);
    assert_eq!(high.hard_timeout, HardTimeout::Bounded(86_400));

    let low = clamp_job_params(
        RawJobParams::default()
            .with_max_rounds(-7)
            .with_max_time_secs(1)
            .with_extraction_timeout_secs(2)
            .with_planning_timeout_secs(0)
            .with_query_timeout_secs(14)
            .with_extraction_concurrency(0)
            .with_hard_timeout_secs(59),
    );
    assert_eq!(low.max_rounds, 20);
    assert_eq!(low.max_time_secs, 60);
    assert_eq!(low.extraction_timeout_secs, 15);
    assert_eq!(low.planning_timeout_secs, 15);
    assert_eq!(low.query_timeout_secs, 15);
    assert_eq!(low.extraction_concurrency, 1);
    assert_eq!(low.hard_timeout, HardTimeout::Bounded(60));

    let in_range = clamp_job_params(
        RawJobParams::default()
            .with_max_rounds(7)
            .with_max_time_secs(301)
            .with_extraction_timeout_secs(123)
            .with_planning_timeout_secs(456)
            .with_query_timeout_secs(789)
            .with_extraction_concurrency(7)
            .with_hard_timeout_secs(1234),
    );
    assert_eq!(in_range.max_rounds, 7);
    assert_eq!(in_range.min_rounds, 5);
    assert_eq!(in_range.max_time_secs, 301);
    assert_eq!(in_range.extraction_timeout_secs, 123);
    assert_eq!(in_range.planning_timeout_secs, 456);
    assert_eq!(in_range.query_timeout_secs, 789);
    assert_eq!(in_range.extraction_concurrency, 7);
    assert_eq!(in_range.hard_timeout, HardTimeout::Bounded(1234));
}

#[test]
fn min_rounds_is_max_two_of_max_rounds_minus_two() {
    for (requested, expected_rounds, expected_min) in [
        (0_i64, 20_u32, 18_u32),
        (1, 1, 2),
        (2, 2, 2),
        (3, 3, 2),
        (4, 4, 2),
        (5, 5, 3),
        (20, 20, 18),
    ] {
        let params = clamp_job_params(RawJobParams::default().with_max_rounds(requested));
        assert_eq!(params.max_rounds, expected_rounds);
        assert_eq!(params.min_rounds, expected_min);
    }
}

#[test]
fn a_non_positive_hard_timeout_disables_the_wall_clock_cap() {
    assert_eq!(
        clamp_job_params(RawJobParams::default().with_hard_timeout_secs(0)).hard_timeout,
        HardTimeout::Unlimited
    );
    assert_eq!(
        clamp_job_params(RawJobParams::default().with_hard_timeout_secs(-1)).hard_timeout,
        HardTimeout::Unlimited
    );
    assert_eq!(
        clamp_job_params(RawJobParams::default().with_hard_timeout_secs(60)).hard_timeout,
        HardTimeout::Bounded(60)
    );
}

#[test]
fn engine_clamps_use_python_or_default_semantics_not_handler_semantics() {
    assert_eq!(clamp_engine_timeout(None, 90), 90);
    assert_eq!(
        clamp_engine_timeout(Some(0), EXTRACTION_TIMEOUT_DEFAULT_SECS),
        90
    );
    assert_eq!(
        clamp_engine_timeout(Some(0), QUERY_TIMEOUT_DEFAULT_SECS),
        120
    );
    assert_eq!(
        clamp_engine_timeout(Some(-1), EXTRACTION_TIMEOUT_DEFAULT_SECS),
        15
    );
    assert_eq!(
        clamp_engine_timeout(Some(10_000), EXTRACTION_TIMEOUT_DEFAULT_SECS),
        3600
    );
    assert_eq!(
        clamp_engine_timeout(Some(123), EXTRACTION_TIMEOUT_DEFAULT_SECS),
        123
    );

    assert_eq!(clamp_engine_concurrency(None), 3);
    assert_eq!(clamp_engine_concurrency(Some(0)), 3);
    assert_eq!(clamp_engine_concurrency(Some(-4)), 1);
    assert_eq!(clamp_engine_concurrency(Some(99)), 12);
    assert_eq!(clamp_engine_concurrency(Some(7)), 7);

    let defaults = clamp_engine_params(RawJobParams::default());
    assert_eq!(defaults.extraction_timeout_secs, 90);
    assert_eq!(defaults.planning_timeout_secs, 90);
    assert_eq!(defaults.query_timeout_secs, 120);
    assert_eq!(defaults.extraction_concurrency, 3);

    // The engine's `value or default` rule differs from the handler's clamp:
    // an explicit zero selects 90/3 here but clamps to 15/1 there.
    let engine = clamp_engine_params(
        RawJobParams::default()
            .with_extraction_timeout_secs(0)
            .with_planning_timeout_secs(2)
            .with_query_timeout_secs(9_999)
            .with_extraction_concurrency(0),
    );
    assert_eq!(engine.extraction_timeout_secs, 90);
    assert_eq!(engine.planning_timeout_secs, 15);
    assert_eq!(engine.query_timeout_secs, 3600);
    assert_eq!(engine.extraction_concurrency, 3);
}

#[test]
fn job_lifecycle_maps_partial_results_and_failures_to_exact_phases() {
    assert_eq!(
        RunningJob::new().finish(JobEvent::Completed).phase(),
        JobPhase::Done
    );
    assert_eq!(
        RunningJob::new()
            .finish(JobEvent::TimedOut(PartialResult::Available))
            .phase(),
        JobPhase::Done
    );
    assert_eq!(
        RunningJob::new()
            .finish(JobEvent::TimedOut(PartialResult::Absent))
            .phase(),
        JobPhase::Error
    );
    assert_eq!(
        RunningJob::new()
            .finish(JobEvent::Failed(PartialResult::Available))
            .phase(),
        JobPhase::Done
    );
    assert_eq!(
        RunningJob::new()
            .finish(JobEvent::Failed(PartialResult::Absent))
            .phase(),
        JobPhase::Error
    );
    assert_eq!(
        RunningJob::new().finish(JobEvent::Cancelled).phase(),
        JobPhase::Cancelled
    );
}

#[test]
fn a_restart_cancels_only_a_previous_running_job() {
    assert_eq!(
        restart_decision(Some(JobPhase::Running)),
        RestartDecision::CancelPreviousThenStart
    );
    for previous in [
        None,
        Some(JobPhase::Done),
        Some(JobPhase::Error),
        Some(JobPhase::Cancelled),
    ] {
        assert_eq!(restart_decision(previous), RestartDecision::StartFresh);
    }

    let mut guard = CompletionGuard::default();
    assert!(guard.claim());
    assert!(!guard.claim());
    assert!(!guard.claim());
}

// ─── T1202 — endpoint fallback chain ────────────────────────────────────────

#[test]
fn endpoint_fallback_order_is_exactly_five_steps_in_priority_order() {
    assert_eq!(ENDPOINT_FALLBACK_ORDER.len(), 5);
    assert_eq!(
        ENDPOINT_FALLBACK_ORDER,
        [
            EndpointSource::Research,
            EndpointSource::Utility,
            EndpointSource::Default,
            EndpointSource::Chat,
            EndpointSource::OwnerScopedFirstEnabled,
        ]
    );
}

#[test]
fn every_single_source_is_reachable_by_the_chain() {
    let cases = [
        (
            EndpointSource::Research,
            EndpointAvailability {
                research: EndpointState::Available,
                ..EndpointAvailability::default()
            },
        ),
        (
            EndpointSource::Utility,
            EndpointAvailability {
                utility: EndpointState::Available,
                ..EndpointAvailability::default()
            },
        ),
        (
            EndpointSource::Default,
            EndpointAvailability {
                default: EndpointState::Available,
                ..EndpointAvailability::default()
            },
        ),
        (
            EndpointSource::Chat,
            EndpointAvailability {
                chat: EndpointState::Available,
                ..EndpointAvailability::default()
            },
        ),
        (
            EndpointSource::OwnerScopedFirstEnabled,
            EndpointAvailability {
                owner_scoped_first_enabled: EndpointState::Available,
                ..EndpointAvailability::default()
            },
        ),
    ];
    for (expected, availability) in cases {
        assert_eq!(
            select_endpoint(availability, None),
            EndpointDecision::Chosen(expected)
        );
    }
    assert_eq!(
        select_endpoint(EndpointAvailability::default(), None),
        EndpointDecision::NoneConfigured
    );
}

#[test]
fn endpoint_selection_never_skips_an_earlier_available_step() {
    let mut availability = EndpointAvailability {
        research: EndpointState::Available,
        utility: EndpointState::Available,
        default: EndpointState::Available,
        chat: EndpointState::Available,
        owner_scoped_first_enabled: EndpointState::Available,
    };
    for expected in ENDPOINT_FALLBACK_ORDER {
        assert_eq!(
            select_endpoint(availability, None),
            EndpointDecision::Chosen(expected)
        );
        match expected {
            EndpointSource::Research => availability.research = EndpointState::Unavailable,
            EndpointSource::Utility => availability.utility = EndpointState::Unavailable,
            EndpointSource::Default => availability.default = EndpointState::Unavailable,
            EndpointSource::Chat => availability.chat = EndpointState::Unavailable,
            EndpointSource::OwnerScopedFirstEnabled => {
                availability.owner_scoped_first_enabled = EndpointState::Unavailable;
            }
        }
    }
    assert_eq!(
        select_endpoint(availability, None),
        EndpointDecision::NoneConfigured
    );
}

#[test]
fn an_explicit_endpoint_id_is_owner_scoped_and_never_falls_back() {
    let other_sources = EndpointAvailability {
        research: EndpointState::Available,
        utility: EndpointState::Available,
        default: EndpointState::Available,
        chat: EndpointState::Available,
        ..EndpointAvailability::default()
    };
    assert_eq!(
        select_endpoint(other_sources, Some("ep-private")),
        EndpointDecision::ExplicitNotFound
    );

    let scoped = EndpointAvailability {
        owner_scoped_first_enabled: EndpointState::Available,
        ..EndpointAvailability::default()
    };
    assert_eq!(
        select_endpoint(scoped, Some("ep-owned")),
        EndpointDecision::ExplicitId
    );
    assert_eq!(
        select_endpoint(scoped, Some("")),
        EndpointDecision::Chosen(EndpointSource::OwnerScopedFirstEnabled)
    );

    assert!(EndpointState::Available.is_available());
    assert!(!EndpointState::Unavailable.is_available());
}

// ─── T1210 — report HTML sanitisation ───────────────────────────────────────

#[test]
fn the_report_allowlist_is_the_python_allowlist_plus_report_formatting() {
    for tag in [
        "a", "h2", "table", "td", "details", "summary", "code", "span",
    ] {
        assert!(
            REPORT_ALLOWED_TAGS.contains(&tag),
            "{tag} must stay available to the report renderer"
        );
    }
    for tag in [
        "script", "style", "iframe", "object", "embed", "svg", "form", "button",
    ] {
        assert!(
            !REPORT_ALLOWED_TAGS.contains(&tag),
            "{tag} must never be an allowed report tag"
        );
    }
    assert_eq!(GENERIC_ALLOWED_ATTRS, ["lang", "title"]);
    assert!(CLEAN_CONTENT_TAGS.contains(&"script"));
    assert!(CLEAN_CONTENT_TAGS.contains(&"style"));
    assert!(REPORT_URL_SCHEMES.contains(&"https"));
    assert!(REPORT_URL_SCHEMES.contains(&"http"));
    assert!(!REPORT_URL_SCHEMES.contains(&"javascript"));
    assert!(!REPORT_URL_SCHEMES.contains(&"data"));
    let a_attrs = REPORT_ALLOWED_ATTRS
        .iter()
        .find(|(element, _)| *element == "a")
        .map(|(_, attrs)| *attrs);
    assert_eq!(
        a_attrs,
        Some(&["href", "hreflang", "title", "target", "rel"][..])
    );
}

#[test]
fn active_content_elements_are_removed_together_with_their_bodies() {
    let dirty = concat!(
        "Safe <b>bold</b>",
        "<script>alert('x')</script>",
        "<style>body{color:red}</style>",
        "<iframe src=\"https://evil.example\">click</iframe>",
        "<object data=\"x\"><b>payload</b></object>",
    );
    let clean = sanitize_report_html_policy(dirty);
    assert_eq!(clean, "Safe <b>bold</b>");
    assert!(!clean.contains("alert"));
    assert!(!clean.contains("color:red"));
    assert!(!clean.contains("click"));
    assert!(!clean.contains("payload"));
    assert!(!clean.contains("<script"));
    assert!(!clean.contains("<iframe"));
    assert!(!clean.contains("<object"));
}

#[test]
fn event_handlers_and_script_urls_are_stripped_from_allowed_tags() {
    let dirty = concat!(
        "<a href=\"javascript:alert(1)\" onclick=\"steal()\" title=\"ok\">link</a>",
        "<img src=\"javascript:x\" onerror=\"bad()\" alt=\"pic\">",
    );
    let clean = sanitize_report_html_policy(dirty);
    assert_eq!(clean, "<a title=\"ok\">link</a><img alt=\"pic\" />");
    assert!(!clean.contains("javascript"));
    assert!(!clean.contains("onclick"));
    assert!(!clean.contains("onerror"));
}

#[test]
fn report_formatting_tags_and_their_allowed_attributes_survive() {
    let html = concat!(
        "<h2 id=\"overview\">Overview</h2>",
        "<p>text</p>",
        "<table><thead><tr><th align=\"center\">A</th></tr></thead>",
        "<tbody><tr><td class=\"num\">1</td></tr></tbody></table>",
        "<details><summary>Sources</summary><p>ok</p></details>",
        "<a target=\"_blank\" rel=\"noopener noreferrer\" href=\"https://example.com/a\">doc</a>",
    );
    assert_eq!(sanitize_report_html_policy(html), html);
}

#[test]
fn tag_and_attribute_decisions_fail_closed_on_unknowns() {
    assert_eq!(tag_decision("a"), HtmlTagDecision::Keep);
    assert_eq!(tag_decision("SUMMARY"), HtmlTagDecision::Keep);
    assert_eq!(
        tag_decision("SCRIPT"),
        HtmlTagDecision::DropElementAndContent
    );
    assert_eq!(
        tag_decision("script"),
        HtmlTagDecision::DropElementAndContent
    );
    assert_eq!(
        tag_decision("style"),
        HtmlTagDecision::DropElementAndContent
    );
    assert_eq!(
        tag_decision("iframe"),
        HtmlTagDecision::DropElementAndContent
    );
    assert_eq!(tag_decision("marquee"), HtmlTagDecision::Unwrap);
    assert_eq!(tag_decision("custom-widget"), HtmlTagDecision::Unwrap);

    assert_eq!(
        attribute_decision("a", "onmouseover", "x"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("a", "ONCLICK", "x"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("a", "style", "x"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(attribute_decision("div", "id", "x"), HtmlAttrDecision::Drop);
    assert_eq!(
        attribute_decision("span", "data-x", "1"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("a", "srcset", "https://x 1x"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("a", "href", "javascript:alert(1)"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("img", "src", "data:text/html,x"),
        HtmlAttrDecision::Drop
    );
    assert_eq!(
        attribute_decision("a", "href", "https://x.example"),
        HtmlAttrDecision::Keep
    );
    assert_eq!(
        attribute_decision("div", "class", "codehilite"),
        HtmlAttrDecision::Keep
    );
    assert_eq!(
        attribute_decision("h3", "id", "anchor"),
        HtmlAttrDecision::Keep
    );
    assert_eq!(
        attribute_decision("td", "align", "right"),
        HtmlAttrDecision::Keep
    );
    assert_eq!(
        attribute_decision("span", "title", "hint"),
        HtmlAttrDecision::Keep
    );
    assert_eq!(
        attribute_decision("span", "lang", "en"),
        HtmlAttrDecision::Keep
    );
}

#[test]
fn url_scheme_checks_are_case_insensitive_and_reject_obfuscation() {
    assert!(url_is_safe("https://example.com/a?b=c"));
    assert!(url_is_safe("http://example.com"));
    assert!(url_is_safe("mailto:someone@example.com"));
    assert!(url_is_safe("/relative/path"));
    assert!(url_is_safe("#anchor"));
    assert!(!url_is_safe("javascript:alert(1)"));
    assert!(!url_is_safe("JaVaScRiPt:alert(1)"));
    assert!(!url_is_safe("vbscript:msgbox(1)"));
    assert!(!url_is_safe("data:text/html;base64,AAAA"));
    assert!(!url_is_safe("java\nscript:alert(1)"));
    assert!(!url_is_safe(" javascript:alert(1)"));

    // Entity-encoded colons cannot be revived: the policy escapes `&` when it
    // writes attributes back out.
    let clean = sanitize_report_html_policy("<a href=\"javascript&#58;alert(1)\">x</a>");
    assert!(!clean.contains("javascript&#58;"));
    assert!(clean.contains("javascript&amp;#58;"));
}

#[test]
fn unknown_tags_are_unwrapped_rather_than_kept_alive() {
    let dirty = "<marquee><b>ok</b></marquee><span data-x=\"1\">keep</span>";
    assert_eq!(
        sanitize_report_html_policy(dirty),
        "<b>ok</b><span>keep</span>"
    );
}

// ─── T1211 — stream delivery policy ─────────────────────────────────────────

#[test]
fn stream_budget_is_strictly_under_two_hundred_milliseconds() {
    assert_eq!(STREAM_LATENCY_BUDGET_MS, 200);
    for observed in [0_u32, 1, 50, 199] {
        assert_eq!(
            stream_decision(ProgressDelivery::Broadcast, observed),
            StreamDecision::Approved {
                delivery: ProgressDelivery::Broadcast,
            }
        );
    }
    for observed in [200_u32, 201, 1500, u32::MAX] {
        assert_eq!(
            stream_decision(ProgressDelivery::Broadcast, observed),
            StreamDecision::BudgetExceeded {
                observed_ms: observed,
                budget_ms: 200,
            }
        );
    }
}

#[test]
fn the_removed_poll_is_forbidden_regardless_of_its_timing() {
    assert_eq!(LEGACY_POLL_INTERVAL_MS, 1500);
    assert!(poll_violates_budget());
    for observed in [0_u32, 199, 200, LEGACY_POLL_INTERVAL_MS, u32::MAX] {
        assert_eq!(
            stream_decision(ProgressDelivery::Poll, observed),
            StreamDecision::ForbiddenLegacyPoll
        );
    }
    assert_ne!(ProgressDelivery::Poll, ProgressDelivery::Broadcast);
}

#[test]
fn only_terminal_progress_phases_end_the_stream() {
    for phase in [
        ProgressPhase::Probing,
        ProgressPhase::Planning,
        ProgressPhase::Searching,
        ProgressPhase::Reading,
        ProgressPhase::Analyzing,
        ProgressPhase::Writing,
        ProgressPhase::Warning,
    ] {
        assert!(!phase.is_terminal());
    }
    assert!(ProgressPhase::Error.is_terminal());
}
