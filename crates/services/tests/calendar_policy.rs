//! Behavioural tests for the pure calendar policies in `calendar_policy.rs`.
//!
//! The test module includes the source by path so these tests also compile
//! before the crate's module list is wired up. Everything is a constant:
//! no clock, no socket, no database and no sleep. The asserted values come
//! from the Python suite (`test_caldav_prune_parse_failure.py`,
//! `test_caldav_url_hardening.py`, `test_caldav_writeback.py`,
//! `test_calendar_recurrence.py`, `test_calendar_rrule_until_utc.py`,
//! `test_ics_export_escaping.py`).

#[path = "../src/calendar_policy.rs"]
pub mod calendar_policy;

use {
    calendar_policy::{
        ALLOW_PRIVATE_CALDAV_ENV, BLOCKED_CALDAV_HOSTS, CalDavAccount, CalDavUrlError,
        CalendarDateTime, CalendarSource, Classification, ClassificationDecision, EventFields,
        EventTime, ExistingEvent, ExportEvent, Frequency, Importance, LocalEventState, Occurrence,
        PreparedWriteback, PrunePlan, RRule, RecurringEvent, RemoteCalendar, RemoteEventHandle,
        SkipReason, SyncPending, Window, WritableEvent, WriteMode, WritebackResult,
        WritebackStatus, apply_writeback_result, build_event_ical, classification_decision,
        classify_event_heuristic, color_for_type, ensure_positive_duration, expand_recurrence,
        export_ics, find_remote_calendar, hardened_dav_client_config, ics_escape,
        ics_naive_dtstart, ics_unescape, import_display_name, import_ics, merge_llm_classification,
        occurrence_exdate_key, parse_ics_time, parse_llm_classifications, perform_writeback,
        prepare_writeback, private_allowed_from_env_value, prune_plan, push_event,
        redirect_decision, resolve_base_uid, safe_ics_filename, should_prune_window,
        stable_calendar_id, validate_caldav_url,
    },
    std::{cell::RefCell, collections::BTreeSet, rc::Rc},
};

fn stamp(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> CalendarDateTime {
    // Every call in this file uses a valid date; the fallback only exists so
    // the helper never needs `unwrap` in a test crate compiled with the
    // workspace's `unwrap_used = "deny"`.
    CalendarDateTime::new(year, month, day, hour, minute, 0)
        .unwrap_or(CalendarDateTime::from_secs(0))
}

fn all_day(year: i64, month: u32, day: u32) -> EventTime {
    EventTime::AllDay(
        CalendarDateTime::from_ymd(year, month, day).unwrap_or(stamp(1970, 1, 1, 0, 0)),
    )
}

fn utc(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> EventTime {
    EventTime::Utc(stamp(year, month, day, hour, minute))
}

fn window(start: CalendarDateTime, end: CalendarDateTime) -> Window {
    Window { start, end }
}

// ─── time primitives ────────────────────────────────────────────────────────

#[test]
fn civil_arithmetic_round_trips_across_leap_days() {
    let epoch = stamp(1970, 1, 1, 0, 0);
    assert_eq!(epoch.ymd(), (1970, 1, 1));
    // 1970-01-01 was a Thursday; ISO weekday is 4.
    assert_eq!(epoch.weekday(), 4);
    assert_eq!(epoch.add_days(-1).ymd(), (1969, 12, 31));
    assert_eq!(stamp(2024, 2, 28, 0, 0).add_days(1).ymd(), (2024, 2, 29));
    assert_eq!(
        stamp(2024, 2, 28, 0, 0).add_months(12).unwrap().ymd(),
        (2025, 2, 28)
    );
    assert_eq!(stamp(2024, 2, 29, 0, 0).add_years(1), None);
    let instant = stamp(2026, 6, 15, 9, 30);
    assert_eq!(instant.weekday(), 1);
    assert_eq!(CalendarDateTime::from_secs(instant.as_secs()), instant);
    assert_eq!(instant.format_key(), "2026-06-15T09:30");
    assert_eq!(instant.format_compact(), "20260615T093000");
}

#[test]
fn event_time_formats_all_day_utc_and_floating_distinctly() {
    assert_eq!(all_day(2026, 6, 15).format_api(), "2026-06-15");
    assert_eq!(all_day(2026, 6, 15).format_ics(), "20260615");
    assert_eq!(all_day(2026, 6, 15).ics_parameter(), Some(";VALUE=DATE"));
    assert_eq!(utc(2026, 6, 15, 9, 30).format_api(), "2026-06-15T09:30:00Z");
    assert_eq!(utc(2026, 6, 15, 9, 30).format_ics(), "20260615T093000Z");
    let floating = EventTime::Floating(stamp(2026, 6, 15, 9, 30));
    assert_eq!(floating.format_api(), "2026-06-15T09:30:00");
    assert_eq!(floating.format_ics(), "20260615T093000");
    assert!(!floating.is_utc());
}

#[test]
fn imported_ics_values_carry_their_zone_kind() {
    let params = Vec::new();
    assert_eq!(
        parse_ics_time("20260610", &["VALUE=DATE".to_owned()]),
        Some(all_day(2026, 6, 10))
    );
    assert_eq!(
        parse_ics_time("20260610T140000Z", &params),
        Some(utc(2026, 6, 10, 14, 0))
    );
    assert_eq!(
        parse_ics_time("2026-06-10T14:00", &params),
        Some(EventTime::Floating(stamp(2026, 6, 10, 14, 0)))
    );
    // A +0900 local time is stored as naive UTC (05:00) and flagged UTC.
    assert_eq!(
        parse_ics_time("20260610T140000+0900", &params),
        Some(utc(2026, 6, 10, 5, 0))
    );
    assert_eq!(parse_ics_time("not-a-date", &params), None);
}

#[test]
fn non_positive_durations_are_clamped_by_kind() {
    let start = all_day(2026, 6, 10);
    assert_eq!(ensure_positive_duration(start, start), all_day(2026, 6, 11));
    let timed = utc(2026, 6, 10, 14, 0);
    assert_eq!(
        ensure_positive_duration(timed, timed),
        utc(2026, 6, 10, 15, 0)
    );
    assert_eq!(
        ensure_positive_duration(timed, utc(2026, 6, 10, 16, 0)),
        utc(2026, 6, 10, 16, 0)
    );
}

// ─── T1701 — RRULE expansion ────────────────────────────────────────────────

fn recurring(rrule: &str, start: EventTime, end: EventTime) -> RecurringEvent {
    RecurringEvent {
        uid: "evt-1".to_owned(),
        fields: EventFields {
            summary: "Test Event".to_owned(),
            rrule: rrule.to_owned(),
            ..EventFields::default()
        },
        start,
        end,
        exdates: Vec::new(),
    }
}

fn uids(occurrences: &[Occurrence]) -> Vec<String> {
    occurrences.iter().map(|item| item.uid.clone()).collect()
}

#[test]
fn non_recurring_event_passes_through_as_a_single_base_occurrence() {
    let event = recurring("", utc(2026, 6, 1, 9, 0), utc(2026, 6, 1, 10, 0));
    let results = expand_recurrence(
        &event,
        &window(stamp(2026, 5, 1, 0, 0), stamp(2026, 7, 1, 0, 0)),
    );
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].uid, "evt-1");
    assert_eq!(results[0].series_uid, "evt-1");
    assert!(!results[0].is_recurrence);
}

#[test]
fn weekly_byday_expansion_respects_exdate_and_exclusive_end() {
    let mut event = recurring(
        "FREQ=WEEKLY;BYDAY=WE",
        utc(2026, 7, 1, 14, 0),
        utc(2026, 7, 1, 15, 0),
    );
    event.exdates = vec!["2026-07-08T14:00".to_owned()];
    let results = expand_recurrence(
        &event,
        &window(stamp(2026, 7, 1, 0, 0), stamp(2026, 7, 22, 0, 0)),
    );
    assert_eq!(
        uids(&results),
        ["evt-1::2026-07-01T14:00", "evt-1::2026-07-15T14:00"]
    );
    assert!(results.iter().all(|item| item.is_recurrence));

    let daily = recurring("FREQ=DAILY", utc(2026, 6, 1, 9, 0), utc(2026, 6, 1, 10, 0));
    let results = expand_recurrence(
        &daily,
        &window(stamp(2026, 6, 1, 0, 0), stamp(2026, 6, 5, 0, 0)),
    );
    assert_eq!(results.len(), 4);
    assert!(!uids(&results).contains(&"evt-1::2026-06-05T09:00".to_owned()));
}

#[test]
fn all_day_exdate_uses_the_date_key() {
    let mut event = recurring("FREQ=MONTHLY", all_day(2026, 1, 1), all_day(2026, 1, 2));
    event.exdates = vec!["2026-02-01".to_owned()];
    let results = expand_recurrence(
        &event,
        &window(stamp(2026, 1, 1, 0, 0), stamp(2026, 4, 1, 0, 0)),
    );
    assert_eq!(uids(&results), ["evt-1::2026-01-01", "evt-1::2026-03-01"]);
    assert!(results.iter().all(|item| item.start.is_all_day()));
    assert_eq!(
        occurrence_exdate_key("evt-1::2026-01-01", true),
        "2026-01-01"
    );
    assert_eq!(
        occurrence_exdate_key("evt-1::2026-01-01T09:00", false),
        "2026-01-01T09:00"
    );
    assert_eq!(occurrence_exdate_key("evt-1", false), "");
}

#[test]
fn utc_until_with_trailing_z_keeps_every_daily_occurrence() {
    let event = recurring(
        "FREQ=DAILY;UNTIL=20240105T090000Z",
        utc(2024, 1, 1, 9, 0),
        utc(2024, 1, 1, 9, 30),
    );
    let results = expand_recurrence(
        &event,
        &window(stamp(2024, 1, 1, 0, 0), stamp(2024, 1, 10, 0, 0)),
    );
    assert_eq!(results.len(), 5);
    assert_eq!(results[0].uid, "evt-1::2024-01-01T09:00");
    assert_eq!(results[4].uid, "evt-1::2024-01-05T09:00");
    assert_eq!(results[4].start.format_api(), "2024-01-05T09:00:00Z");
    assert!(results.iter().all(|item| item.is_recurrence));
}

#[test]
fn yearly_series_from_an_old_dtstart_yields_one_occurrence_in_a_later_window() {
    let event = recurring(
        "FREQ=YEARLY",
        utc(2020, 4, 15, 10, 0),
        utc(2020, 4, 15, 11, 0),
    );
    let results = expand_recurrence(
        &event,
        &window(stamp(2028, 1, 1, 0, 0), stamp(2029, 1, 1, 0, 0)),
    );
    assert_eq!(uids(&results), ["evt-1::2028-04-15T10:00"]);
    assert_eq!(results[0].fields.summary, "Test Event");
}

#[test]
fn malformed_rrule_falls_back_only_when_the_base_event_overlaps() {
    let event = recurring(
        "FREQ=GARBAGE",
        utc(2026, 6, 1, 9, 0),
        utc(2026, 6, 1, 10, 0),
    );
    let inside = expand_recurrence(
        &event,
        &window(stamp(2026, 1, 1, 0, 0), stamp(2026, 12, 31, 0, 0)),
    );
    assert_eq!(uids(&inside), ["evt-1"]);
    assert!(!inside[0].is_recurrence);
    let outside = expand_recurrence(
        &event,
        &window(stamp(2030, 1, 1, 0, 0), stamp(2030, 2, 1, 0, 0)),
    );
    assert_eq!(outside.len(), 0);
}

#[test]
fn large_recurring_window_is_capped_at_one_thousand_and_marked_truncated() {
    let event = recurring("FREQ=DAILY", utc(2020, 1, 1, 9, 0), utc(2020, 1, 1, 10, 0));
    let results = expand_recurrence(
        &event,
        &window(stamp(2020, 1, 1, 0, 0), stamp(2030, 1, 1, 0, 0)),
    );
    assert_eq!(results.len(), 1000);
    assert_eq!(results[999].uid, "evt-1::2022-09-26T09:00");
    assert!(results.iter().all(|item| item.truncated));
}

#[test]
fn recurrence_rules_parse_the_supported_components() {
    let rule =
        RRule::parse("FREQ=WEEKLY;INTERVAL=2;BYDAY=MO,WE;COUNT=4;UNTIL=20261231T235959Z").unwrap();
    assert_eq!(rule.frequency, Frequency::Weekly);
    assert_eq!(rule.interval, 2);
    assert_eq!(rule.byday, vec![1, 3]);
    assert_eq!(rule.count, Some(4));
    assert_eq!(
        rule.until,
        Some(CalendarDateTime::new(2026, 12, 31, 23, 59, 59).unwrap())
    );
    assert!(RRule::parse("FREQ=GARBAGE").is_err());
    assert!(RRule::parse("").is_err());
    assert!(RRule::parse("FREQ=DAILY;INTERVAL=0").is_err());

    assert_eq!(resolve_base_uid("evt-123::2026-06-15"), Ok("evt-123"));
    assert_eq!(resolve_base_uid("evt-123"), Ok("evt-123"));
    assert!(resolve_base_uid("").is_err());
    assert!(resolve_base_uid("::2026-06-15").is_err());
}

#[test]
fn multi_day_occurrence_starting_before_the_window_is_included() {
    let event = recurring(
        "FREQ=WEEKLY",
        utc(2026, 5, 29, 18, 0),
        utc(2026, 6, 1, 12, 0),
    );
    let results = expand_recurrence(
        &event,
        &window(stamp(2026, 6, 1, 0, 0), stamp(2026, 6, 2, 0, 0)),
    );
    assert_eq!(uids(&results), ["evt-1::2026-05-29T18:00"]);
}

// ─── T1702 — ICS import/export ──────────────────────────────────────────────

#[test]
fn ics_text_escaping_matches_rfc_5545_order() {
    assert_eq!(
        ics_escape("C:\\Users; a,b\r\nnext"),
        "C:\\\\Users\\; a\\,b\\nnext"
    );
    assert_eq!(ics_escape("a\rb\nc"), "a\\nb\\nc");
    assert_eq!(
        ics_unescape("C:\\\\Users\\; a\\,b\\nnext"),
        "C:\\Users; a,b\nnext"
    );
}

#[test]
fn exported_filename_is_conservative() {
    assert_eq!(safe_ics_filename("Work,Home"), "Work_Home.ics");
    assert_eq!(safe_ics_filename("  My/Cal:2026!  "), "My_Cal_2026.ics");
    assert_eq!(safe_ics_filename("..."), "calendar.ics");
    assert_eq!(safe_ics_filename("a".repeat(200).as_str()).len(), 132);
}

#[test]
fn import_display_name_uses_filename_fallback_and_caps_length() {
    assert_eq!(
        import_display_name("", Some("team_events.ics")),
        "team events"
    );
    assert_eq!(import_display_name("", None), "Imported");
    let noisy = format!("\u{0001}{}\u{200b}", "x".repeat(200));
    let result = import_display_name(&noisy, None);
    assert_eq!(result.chars().count(), 120);
    assert!(result.chars().all(|ch| ch == 'x'));
}

#[test]
fn export_writes_escaped_crlf_lines_with_all_day_and_utc_values() {
    let events = vec![
        ExportEvent {
            uid: "evt-1".to_owned(),
            fields: EventFields {
                summary: "Work,Home".to_owned(),
                description: "line1\nline2".to_owned(),
                location: "Room; 42".to_owned(),
                importance: "normal".to_owned(),
                rrule: "FREQ=WEEKLY;BYDAY=MO".to_owned(),
                ..EventFields::default()
            },
            start: utc(2026, 6, 2, 10, 0),
            end: utc(2026, 6, 2, 10, 30),
        },
        ExportEvent {
            uid: "evt-2".to_owned(),
            fields: EventFields {
                summary: "Holiday".to_owned(),
                ..EventFields::default()
            },
            start: all_day(2026, 6, 3),
            end: all_day(2026, 6, 4),
        },
    ];
    let ics = export_ics("Team;Project", &events);
    assert!(ics.starts_with(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Odysseus//Calendar//EN\r\nX-WR-CALNAME:Team\\;Project"
    ));
    assert!(ics.contains("SUMMARY:Work\\,Home"));
    assert!(ics.contains("DESCRIPTION:line1\\nline2"));
    assert!(ics.contains("LOCATION:Room\\; 42"));
    assert!(ics.contains("DTSTART:20260602T100000Z"));
    assert!(ics.contains("DTEND:20260602T103000Z"));
    assert!(ics.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"));
    assert!(ics.contains("DTSTART;VALUE=DATE:20260603"));
    assert!(!ics.ends_with("\r\n"));
}

#[test]
fn import_parses_folds_clamps_durations_and_dedups_zero_length_rows() {
    let source = concat!(
        "BEGIN:VCALENDAR\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:src-1\r\n",
        "SUMMARY:Dentist\r\n",
        "DTSTART:20260610T140000Z\r\n",
        "DTEND:20260610T150000Z\r\n",
        "END:VEVENT\r\n",
        "BEGIN:VEVENT\r\n",
        "SUMMARY:Missing start\r\n",
        "END:VEVENT\r\n",
        "BEGIN:VEVENT\r\n",
        "UID:src-3\r\n",
        "SUMMARY:Long\r\n  Standup\r\n",
        "DTSTART;VALUE=DATE:20260611\r\n",
        "DTEND;VALUE=DATE:20260611\r\n",
        "END:VEVENT\r\n",
        "END:VCALENDAR\r\n",
    );
    let existing = vec![ExistingEvent {
        start: stamp(2026, 6, 10, 14, 0),
        end: stamp(2026, 6, 10, 14, 0),
        summary: "Dentist".to_owned(),
    }];
    let mut next = 0;
    let result = import_ics(source, "", Some("team_events.ics"), &existing, || {
        next += 1;
        format!("fresh-{next}")
    });
    assert_eq!(result.calendar, "team events");
    assert_eq!(result.skipped, 2);
    assert_eq!(result.repaired, 1);
    assert_eq!(result.events.len(), 1);
    assert_eq!(result.events[0].uid, "fresh-1");
    assert_eq!(result.events[0].source_uid.as_deref(), Some("src-3"));
    assert_eq!(result.events[0].fields.summary, "Long Standup");
    assert_eq!(
        ics_naive_dtstart(result.events[0].start),
        stamp(2026, 6, 11, 0, 0)
    );
    assert_eq!(result.events[0].end, all_day(2026, 6, 12));
}

// ─── T1705 / T1712 — prune safety ───────────────────────────────────────────

#[test]
fn clean_reads_may_prune_but_parse_failures_never_do() {
    assert!(should_prune_window(false));
    assert!(!should_prune_window(true));

    let local = vec![
        "live-a".to_owned(),
        "live-b".to_owned(),
        "vanished".to_owned(),
    ];
    let seen: BTreeSet<String> = ["live-a".to_owned(), "live-b".to_owned()]
        .into_iter()
        .collect();
    assert_eq!(
        prune_plan(&local, &seen, false),
        PrunePlan::Delete {
            stale_uids: vec!["vanished".to_owned()]
        }
    );

    // The genuinely empty case is safe.
    assert_eq!(
        prune_plan(&local, &BTreeSet::new(), false),
        PrunePlan::Delete {
            stale_uids: local.clone()
        }
    );
}

#[test]
fn a_parse_failure_does_not_delete_events_even_with_a_partial_uid_set() {
    let local = vec![
        "parsed".to_owned(),
        "unreadable-but-upstream".to_owned(),
        "upstream-gone".to_owned(),
    ];
    let partial: BTreeSet<String> = ["parsed".to_owned()].into_iter().collect();
    assert_eq!(prune_plan(&local, &partial, true), PrunePlan::Skip);
    // A total failure leaves seen_uids empty; the match-all branch of the
    // Python query would wipe the window, so it must be skipped too.
    assert_eq!(prune_plan(&local, &BTreeSet::new(), true), PrunePlan::Skip);
}

// ─── T1707 / T1713 — CalDAV URL hardening ───────────────────────────────────

#[expect(
    clippy::unnecessary_wraps,
    reason = "the injected Resolver trait requires a Result for failure paths"
)]
fn public_dns(host: &str) -> Result<Vec<String>, String> {
    let _ = host;
    Ok(vec!["93.184.216.34".to_owned()])
}

#[test]
fn safe_urls_are_normalised_and_pinned_ips_returned() {
    let validated =
        validate_caldav_url(" https://calendar.example.com/dav/ ", &public_dns, false).unwrap();
    assert_eq!(validated.url, "https://calendar.example.com/dav");
    assert_eq!(validated.host, "calendar.example.com");
    assert_eq!(validated.resolved_ips.len(), 1);
}

#[test]
fn unsafe_url_forms_are_rejected() {
    let cases: [(CalDavUrlError, &str); 9] = [
        (CalDavUrlError::Empty, "   "),
        (
            CalDavUrlError::InvalidScheme,
            "ftp://calendar.example.com/dav",
        ),
        (
            CalDavUrlError::CredentialsInUrl,
            "https://alice:secret@calendar.example.com/dav",
        ),
        (
            CalDavUrlError::FragmentNotAllowed,
            "https://calendar.example.com/dav#frag",
        ),
        (CalDavUrlError::BlockedHost, "http://localhost:5232/dav"),
        (CalDavUrlError::BlockedHost, "http://service.localhost/dav"),
        (CalDavUrlError::BlockedHost, "http://127.0.0.1:5232/dav"),
        (CalDavUrlError::BlockedHost, "http://[::1]:5232/dav"),
        (CalDavUrlError::BlockedHost, "http://169.254.169.254/latest"),
    ];
    for (expected, url) in cases {
        assert_eq!(
            validate_caldav_url(url, &public_dns, false),
            Err(expected),
            "{url}"
        );
    }
    assert!(BLOCKED_CALDAV_HOSTS.contains(&"metadata.google.internal"));
    assert_eq!(
        validate_caldav_url(
            "https://metadata.google.internal/computeMetadata/v1/",
            &public_dns,
            true
        ),
        Err(CalDavUrlError::BlockedHost)
    );
    assert_eq!(
        validate_caldav_url("https://calendar.example.com:99999/dav", &public_dns, false),
        Err(CalDavUrlError::InvalidPort)
    );
}

#[test]
fn a_private_ip_host_requires_the_explicit_environment_flag() {
    let literal = "http://10.0.0.5:5232/dav";
    assert_eq!(
        validate_caldav_url(literal, &public_dns, false),
        Err(CalDavUrlError::PrivateAddress)
    );
    assert_eq!(
        validate_caldav_url(literal, &public_dns, true).unwrap().url,
        "http://10.0.0.5:5232/dav"
    );
    let resolves_private = |host: &str| {
        let _ = host;
        Ok(vec!["10.0.0.5".to_owned()])
    };
    assert_eq!(
        validate_caldav_url("https://calendar.example.com/dav", &resolves_private, false),
        Err(CalDavUrlError::PrivateAddress)
    );
    assert!(
        validate_caldav_url("https://calendar.example.com/dav", &resolves_private, true).is_ok()
    );

    assert!(private_allowed_from_env_value("1"));
    assert!(private_allowed_from_env_value("TRUE"));
    assert!(private_allowed_from_env_value("yes"));
    assert!(!private_allowed_from_env_value("0"));
    assert!(!private_allowed_from_env_value("no"));
    assert_eq!(ALLOW_PRIVATE_CALDAV_ENV, "ODYSSEUS_ALLOW_PRIVATE_CALDAV");
}

#[test]
fn every_resolved_address_is_checked_in_either_order() {
    for order in [
        ["93.184.216.34", "127.0.0.1"],
        ["127.0.0.1", "93.184.216.34"],
    ] {
        let mixed = |host: &str| {
            let _ = host;
            Ok(vec![order[0].to_owned(), order[1].to_owned()])
        };
        assert_eq!(
            validate_caldav_url("https://calendar.example.com/dav", &mixed, false),
            Err(CalDavUrlError::BlockedHost)
        );
    }
    // Even with the private flag set, link-local metadata stays blocked.
    let link_local = |host: &str| {
        let _ = host;
        Ok(vec!["169.254.169.254".to_owned()])
    };
    assert_eq!(
        validate_caldav_url("https://calendar.example.com/dav", &link_local, true),
        Err(CalDavUrlError::BlockedHost)
    );
    // IPv4-mapped IPv6 loopback is judged by its embedded IPv4 address.
    assert_eq!(
        validate_caldav_url("https://[::ffff:127.0.0.1]:5232/dav", &public_dns, true),
        Err(CalDavUrlError::BlockedHost)
    );
}

#[test]
fn resolution_failures_and_empty_answers_fail_closed() {
    let failed = |host: &str| {
        let _ = host;
        Err("no such host".to_owned())
    };
    let empty = |host: &str| {
        let _ = host;
        Ok(Vec::new())
    };
    let unusable = |host: &str| {
        let _ = host;
        Ok(vec!["not-an-ip".to_owned()])
    };
    assert_eq!(
        validate_caldav_url("https://calendar.example.com/dav", &failed, false),
        Err(CalDavUrlError::Unresolved)
    );
    assert_eq!(
        validate_caldav_url("https://calendar.example.com/dav", &empty, false),
        Err(CalDavUrlError::Unresolved)
    );
    assert_eq!(
        validate_caldav_url("https://calendar.example.com/dav", &unusable, false),
        Err(CalDavUrlError::Unresolved)
    );
}

#[test]
fn dav_client_config_disables_redirects_and_env_trust() {
    let config = hardened_dav_client_config();
    assert_eq!(config.max_redirects, 0);
    assert!(!config.trust_env);
    assert!(!redirect_decision(
        calendar_policy::RedirectPolicy::Disabled
    ));
    assert!(redirect_decision(calendar_policy::RedirectPolicy::Follow));
}

// ─── T1706 / T1714 — write-back ─────────────────────────────────────────────

const REMOTE_URL: &str = "https://p69-caldav.icloud.com/123/calendars/home/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum FakeFault {
    #[default]
    None,
    FailSave,
    PanicOnDelete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EventState {
    href: String,
    etag: String,
    data: String,
    saved: bool,
    deleted: bool,
    fault: FakeFault,
}

impl EventState {
    fn new(href: &str) -> Self {
        Self {
            href: href.to_owned(),
            etag: "\"abc123\"".to_owned(),
            data: "OLD".to_owned(),
            saved: false,
            deleted: false,
            fault: FakeFault::None,
        }
    }
}

#[derive(Debug, Clone)]
struct FakeHandle {
    state: Rc<RefCell<EventState>>,
}

impl RemoteEventHandle for FakeHandle {
    fn href(&self) -> String {
        self.state.borrow().href.clone()
    }

    fn etag(&self) -> String {
        self.state.borrow().etag.clone()
    }

    fn save(&mut self, ical: &str) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        if state.fault == FakeFault::FailSave {
            return Err("remote save failed".to_owned());
        }
        state.data.clear();
        state.data.push_str(ical);
        state.saved = true;
        Ok(())
    }

    fn delete(&mut self) -> Result<(), String> {
        let mut state = self.state.borrow_mut();
        if state.fault == FakeFault::PanicOnDelete {
            std::panic::resume_unwind(Box::new("fake client panicked"));
        }
        state.deleted = true;
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct FakeCalendar {
    url: String,
    existing: Option<Rc<RefCell<EventState>>>,
    created: Rc<RefCell<EventState>>,
    saved_ical: Rc<RefCell<Option<String>>>,
    fail_create: bool,
    panic_lookup: bool,
}

impl FakeCalendar {
    fn new(url: &str) -> Self {
        Self {
            url: url.to_owned(),
            existing: None,
            created: Rc::new(RefCell::new(EventState::new("https://dav/created.ics"))),
            saved_ical: Rc::new(RefCell::new(None)),
            fail_create: false,
            panic_lookup: false,
        }
    }

    fn with_existing(mut self, state: &Rc<RefCell<EventState>>) -> Self {
        self.existing = Some(Rc::clone(state));
        self
    }
}

impl RemoteCalendar for FakeCalendar {
    fn url(&self) -> &str {
        &self.url
    }

    fn event_by_uid(&self, _uid: &str) -> Option<Box<dyn RemoteEventHandle + '_>> {
        if self.panic_lookup {
            std::panic::resume_unwind(Box::new("fake lookup panicked"));
        }
        self.existing.as_ref().map(|state| {
            Box::new(FakeHandle {
                state: Rc::clone(state),
            }) as Box<dyn RemoteEventHandle + '_>
        })
    }

    fn save_event(&self, ical: &str) -> Result<Box<dyn RemoteEventHandle + '_>, String> {
        if self.fail_create {
            return Err("remote create failed".to_owned());
        }
        *self.saved_ical.borrow_mut() = Some(ical.to_owned());
        Ok(Box::new(FakeHandle {
            state: Rc::clone(&self.created),
        }))
    }
}

fn writable() -> WritableEvent {
    WritableEvent {
        uid: "evt-1".to_owned(),
        fields: EventFields {
            summary: "Dentist".to_owned(),
            description: "bring x-rays".to_owned(),
            location: "Clinic".to_owned(),
            rrule: "FREQ=WEEKLY;BYDAY=MO".to_owned(),
            ..EventFields::default()
        },
        start: utc(2026, 6, 10, 14, 0),
        end: utc(2026, 6, 10, 15, 0),
        exdates: vec!["2026-06-17T14:00".to_owned()],
    }
}

#[test]
fn stable_calendar_id_matches_the_python_hash() {
    assert_eq!(
        stable_calendar_id(REMOTE_URL, "", ""),
        "caldav-82b613f9fcdb6cd286a9ba0c"
    );
    assert_eq!(
        stable_calendar_id("https://dav.example.com/calendars/home/", "alice", "acc-1"),
        "caldav-e0122ae4085e6e46fa7cab64"
    );
}

#[test]
fn build_event_ical_encodes_all_day_utc_rrule_and_exdate() {
    let ical = build_event_ical(&writable());
    assert!(ical.starts_with(
        "BEGIN:VCALENDAR\r\nPRODID:-//Odysseus//CalDAV write-back//EN\r\nVERSION:2.0"
    ));
    assert!(ical.contains("UID:evt-1"));
    assert!(ical.contains("SUMMARY:Dentist"));
    assert!(ical.contains("DESCRIPTION:bring x-rays"));
    assert!(ical.contains("LOCATION:Clinic"));
    assert!(ical.contains("DTSTART:20260610T140000Z"));
    assert!(ical.contains("DTEND:20260610T150000Z"));
    assert!(ical.contains("RRULE:FREQ=WEEKLY;BYDAY=MO"));
    assert!(ical.contains("EXDATE:20260617T140000Z"));

    let mut all_day_event = writable();
    all_day_event.start = all_day(2026, 6, 10);
    all_day_event.end = all_day(2026, 6, 11);
    all_day_event.exdates = vec!["2026-06-17".to_owned(), "garbage".to_owned()];
    let ical = build_event_ical(&all_day_event);
    assert!(ical.contains("DTSTART;VALUE=DATE:20260610"));
    assert!(ical.contains("DTEND;VALUE=DATE:20260611"));
    assert!(ical.contains("EXDATE;VALUE=DATE:20260617"));
    assert!(!ical.contains("garbage"));

    let mut broken = writable();
    broken.fields.rrule = "FREQ=NOPE".to_owned();
    assert!(!build_event_ical(&broken).contains("RRULE:"));
}

#[test]
fn push_event_creates_updates_and_deletes_on_the_matching_calendar() {
    let cal_id = stable_calendar_id(REMOTE_URL, "", "");
    let other = FakeCalendar::new("https://different.example/");
    let cal = FakeCalendar::new(REMOTE_URL);
    let calendars = [other, cal];
    let result = push_event(&calendars, &cal_id, &writable(), WriteMode::Upsert, "", "");
    assert_eq!(result.status, WritebackStatus::Created);
    assert!(result.is_ok());
    assert_eq!(result.calendar_url.as_deref(), Some(REMOTE_URL));
    assert!(
        calendars[1]
            .saved_ical
            .borrow()
            .as_ref()
            .is_some_and(|ical| ical.contains("UID:evt-1"))
    );
    assert_eq!(
        find_remote_calendar(&calendars, &cal_id, "", "").map(FakeCalendar::url),
        Some(REMOTE_URL)
    );
    assert!(find_remote_calendar(&calendars, "caldav-nope", "", "").is_none());

    let state = Rc::new(RefCell::new(EventState::new("https://dav/evt-1.ics")));
    let cal = FakeCalendar::new(REMOTE_URL).with_existing(&state);
    let calendars = [cal];
    let result = push_event(&calendars, &cal_id, &writable(), WriteMode::Upsert, "", "");
    assert_eq!(result.status, WritebackStatus::Updated);
    assert_eq!(result.remote_etag.as_deref(), Some("\"abc123\""));
    assert!(state.borrow().saved);
    assert!(state.borrow().data.contains("SUMMARY:Dentist"));

    let result = push_event(&calendars, &cal_id, &writable(), WriteMode::Delete, "", "");
    assert_eq!(result.status, WritebackStatus::Deleted);
    assert!(state.borrow().deleted);

    let cal = FakeCalendar::new(REMOTE_URL);
    let calendars = [cal];
    let result = push_event(&calendars, &cal_id, &writable(), WriteMode::Delete, "", "");
    assert_eq!(result.status, WritebackStatus::AlreadyAbsent);
    assert!(result.is_ok());
}

#[test]
fn push_event_reports_input_and_remote_failures_as_values() {
    let cal_id = stable_calendar_id(REMOTE_URL, "", "");
    let mut event = writable();
    event.uid.clear();
    let cal = FakeCalendar::new(REMOTE_URL);
    let result = push_event(&[cal], &cal_id, &event, WriteMode::Upsert, "", "");
    assert_eq!(result, WritebackResult::failed("event uid is required"));

    let missing = FakeCalendar::new("https://different.example/");
    let result = push_event(&[missing], &cal_id, &writable(), WriteMode::Upsert, "", "");
    assert_eq!(result, WritebackResult::failed("remote calendar not found"));

    let mut failing = FakeCalendar::new(REMOTE_URL);
    failing.fail_create = true;
    let result = push_event(&[failing], &cal_id, &writable(), WriteMode::Upsert, "", "");
    assert_eq!(result, WritebackResult::failed("remote create failed"));

    let state = Rc::new(RefCell::new(EventState::new("https://dav/evt-1.ics")));
    state.borrow_mut().fault = FakeFault::FailSave;
    let cal = FakeCalendar::new(REMOTE_URL).with_existing(&state);
    let result = push_event(&[cal], &cal_id, &writable(), WriteMode::Upsert, "", "");
    assert_eq!(result, WritebackResult::failed("remote save failed"));
}

#[test]
fn writeback_never_raises_and_never_loses_local_state() {
    let cal_id = stable_calendar_id(REMOTE_URL, "", "");
    let mut panicking = FakeCalendar::new(REMOTE_URL);
    panicking.panic_lookup = true;
    // A panicking injected client is contained: the caller receives a value.
    let result = push_event(
        &[panicking],
        &cal_id,
        &writable(),
        WriteMode::Upsert,
        "",
        "",
    );
    assert_eq!(result.status, WritebackStatus::Failed);

    let state = Rc::new(RefCell::new(EventState::new("https://dav/evt-1.ics")));
    state.borrow_mut().fault = FakeFault::PanicOnDelete;
    let mut local = LocalEventState {
        sync_pending: SyncPending::Create,
        remote_href: Some("https://dav/old.ics".to_owned()),
        remote_etag: Some("\"old\"".to_owned()),
    };
    let cal = FakeCalendar::new(REMOTE_URL).with_existing(&state);
    let before = local.clone();
    let result = perform_writeback(
        &mut local,
        &[cal],
        &cal_id,
        &writable(),
        WriteMode::Delete,
        "",
        "",
    );
    assert_eq!(result.status, WritebackStatus::Failed);
    assert_eq!(local, before, "a failed write must not mutate local state");

    // A save failure also leaves the pending marker and metadata untouched.
    let state = Rc::new(RefCell::new(EventState::new("https://dav/evt-1.ics")));
    state.borrow_mut().fault = FakeFault::FailSave;
    let cal = FakeCalendar::new(REMOTE_URL).with_existing(&state);
    let result = perform_writeback(
        &mut local,
        &[cal],
        &cal_id,
        &writable(),
        WriteMode::Upsert,
        "",
        "",
    );
    assert!(!result.is_ok());
    assert_eq!(local, before);

    // Only a success clears the marker and stamps the returned metadata.
    let cal = FakeCalendar::new(REMOTE_URL);
    let result = perform_writeback(
        &mut local,
        &[cal],
        &cal_id,
        &writable(),
        WriteMode::Upsert,
        "",
        "",
    );
    assert!(result.is_ok());
    assert_eq!(local.sync_pending, SyncPending::None);
    assert_eq!(
        local.remote_href.as_deref(),
        Some("https://dav/created.ics")
    );
    assert_eq!(local.remote_etag.as_deref(), Some("\"abc123\""));

    let failed = WritebackResult::failed("boom");
    let mut fresh = LocalEventState {
        sync_pending: SyncPending::Update,
        remote_href: Some("https://dav/keep.ics".to_owned()),
        remote_etag: None,
    };
    assert!(!apply_writeback_result(
        &mut fresh,
        &failed,
        WriteMode::Upsert
    ));
    assert_eq!(fresh.sync_pending, SyncPending::Update);
    assert_eq!(fresh.remote_href.as_deref(), Some("https://dav/keep.ics"));
}

#[test]
fn prepare_writeback_skips_non_caldav_and_rejects_unsafe_urls() {
    let account = CalDavAccount {
        url: " https://dav.example.com/calendars/home/ ".to_owned(),
        username: "alice".to_owned(),
        account_id: "acc-1".to_owned(),
        has_password: true,
    };
    let validate = |url: &str| {
        validate_caldav_url(url, &public_dns, false)
            .map(|validated| validated.url)
            .map_err(|error| error.to_string())
    };
    assert_eq!(
        prepare_writeback(CalendarSource::Local, Some(&account), validate),
        PreparedWriteback::Skipped(SkipReason::NotCalDav)
    );
    assert_eq!(
        prepare_writeback(CalendarSource::CalDav, None, validate),
        PreparedWriteback::Skipped(SkipReason::NotConfigured)
    );
    let mut incomplete = account.clone();
    incomplete.has_password = false;
    assert_eq!(
        prepare_writeback(CalendarSource::CalDav, Some(&incomplete), validate),
        PreparedWriteback::Skipped(SkipReason::IncompleteCredentials)
    );
    let mut unsafe_account = account.clone();
    unsafe_account.url = "http://10.0.0.5/dav".to_owned();
    let rejected = prepare_writeback(CalendarSource::CalDav, Some(&unsafe_account), validate);
    assert!(matches!(rejected, PreparedWriteback::Rejected(_)));
    assert_eq!(
        prepare_writeback(CalendarSource::CalDav, Some(&account), validate),
        PreparedWriteback::Ready {
            url: "https://dav.example.com/calendars/home".to_owned(),
            username: "alice".to_owned(),
            account_id: "acc-1".to_owned(),
        }
    );
}

// ─── T1709 — event classification ───────────────────────────────────────────

#[test]
fn heuristic_classification_matches_the_python_keyword_order() {
    assert_eq!(
        classify_event_heuristic("Dentist appointment"),
        (Some(calendar_policy::EventType::Health), None)
    );
    assert_eq!(
        classify_event_heuristic("Flight to Tokyo"),
        (
            Some(calendar_policy::EventType::Travel),
            Some(Importance::High)
        )
    );
    assert_eq!(
        classify_event_heuristic("Surgery follow-up"),
        (
            Some(calendar_policy::EventType::Health),
            Some(Importance::Critical)
        )
    );
    assert_eq!(
        classify_event_heuristic("Client meeting"),
        (Some(calendar_policy::EventType::Work), None)
    );
    assert_eq!(
        classify_event_heuristic("Wedding day"),
        (
            Some(calendar_policy::EventType::Social),
            Some(Importance::Critical)
        )
    );
    assert_eq!(classify_event_heuristic("Random thing"), (None, None));
    assert_eq!(classify_event_heuristic(""), (None, None));
}

#[test]
fn classification_decision_respects_existing_fields_and_llm_availability() {
    assert_eq!(
        classification_decision(
            "Flight to Tokyo",
            Some(calendar_policy::EventType::Work),
            Some(Importance::High),
            true
        ),
        ClassificationDecision::Unchanged
    );
    assert_eq!(
        classification_decision("Flight to Tokyo", None, None, true),
        ClassificationDecision::Heuristic(calendar_policy::EventType::Travel, Importance::High)
    );
    assert_eq!(
        classification_decision("Dentist appointment", None, None, false),
        ClassificationDecision::Partial(calendar_policy::EventType::Health)
    );
    assert_eq!(
        classification_decision("Random thing", None, None, true),
        ClassificationDecision::NeedsLlm(None)
    );
    assert_eq!(
        classification_decision("Random thing", None, None, false),
        ClassificationDecision::Nothing
    );
}

#[test]
fn colours_and_llm_merge_cover_all_eight_types() {
    assert_eq!(color_for_type(calendar_policy::EventType::Work), "#5b8abf");
    assert_eq!(
        color_for_type(calendar_policy::EventType::Personal),
        "#a07ae0"
    );
    assert_eq!(color_for_type(calendar_policy::EventType::Other), "#6b9cb5");

    let raw = concat!(
        "Here is the answer:\n```json\n",
        "[{\"i\":0,\"type\":\"personal\",\"importance\":\"low\"},",
        " {\"i\":1,\"type\":\"nonsense\",\"importance\":\"critical\"}]\n```"
    );
    let parsed = parse_llm_classifications(raw);
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].index, 0);
    assert_eq!(
        parsed[0].event_type,
        Some(calendar_policy::EventType::Personal)
    );
    assert_eq!(parsed[0].importance, Some(Importance::Low));
    assert_eq!(parsed[1].index, 1);
    assert_eq!(parsed[1].event_type, None);
    assert_eq!(parsed[1].importance, Some(Importance::Critical));

    let mut current = Classification::default();
    assert!(merge_llm_classification(
        &mut current,
        parsed.first().copied()
    ));
    assert_eq!(
        current,
        Classification {
            event_type: Some(calendar_policy::EventType::Personal),
            importance: Some(Importance::Low),
        }
    );
    assert!(!merge_llm_classification(&mut current, None));
    assert_eq!(parse_llm_classifications("no array here").len(), 0);
}
