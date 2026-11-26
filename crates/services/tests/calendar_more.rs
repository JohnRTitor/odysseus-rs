//! Behavioural tests for the remaining pure calendar decisions in
//! `calendar_more.rs` (T1700, T1703, T1704, T1708, T1710).
//!
//! As in `tests/calendar_policy.rs`, the sources are included by path so the
//! tests compile independently of the crate's module list. Every asserted
//! value comes from the Python sources named in the module docs: no clock,
//! socket, database or sleep is involved. Several tests deliberately target a
//! single mutation of the ported decision (a series delete that removes one
//! row, a dedupe that drops a UID, a migration that loses a row, a reminder
//! that re-alerts the same occurrence).

#[path = "../src/calendar_policy.rs"]
pub mod calendar_policy;

#[path = "../src/calendar_more.rs"]
pub mod calendar_more;

use {
    calendar_more::{
        AccountMigration, AccountPrefs, CalDavConfigAccount, CalendarRef, DeleteOutcome,
        DeleteScope, EventAction, EventStatus, LegacyCalDavAccount, LocalWriteState, PingState,
        PullDecision, PullTracker, QuickParseError, ReminderArgs, ReminderOccurrence,
        ReminderValue, SecretText, StoredEvent, calendar_id, create_end, duration_seconds,
        event_description, extract_json_object, is_duplicate_event, migrate_accounts,
        occurrence_reminders, parse_clock_time, parse_delete_scope, parse_event_action,
        parse_relative_datetime, plan_delete, plan_note_pings, prune_allowed, pull_window,
        quick_parse_decision, quick_parse_from_json, quick_parse_input, reminder_minutes,
        remove_account, safe_account, sanitize_summary, strip_timezone, upsert_first_account,
    },
    calendar_policy::{CalendarDateTime, EventFields, EventTime, RecurringEvent, Window},
};

fn stamp(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> CalendarDateTime {
    CalendarDateTime::new(year, month, day, hour, minute, 0)
        .unwrap_or_else(|| CalendarDateTime::from_secs(0))
}

fn utc(year: i64, month: u32, day: u32, hour: u32, minute: u32) -> EventTime {
    EventTime::Utc(stamp(year, month, day, hour, minute))
}

fn all_day(year: i64, month: u32, day: u32) -> EventTime {
    EventTime::AllDay(
        CalendarDateTime::from_ymd(year, month, day)
            .unwrap_or_else(|| CalendarDateTime::from_secs(0)),
    )
}

fn event(uid: &str, summary: &str, start: EventTime, rrule: &str) -> StoredEvent {
    StoredEvent {
        uid: uid.to_owned(),
        summary: summary.to_owned(),
        start,
        rrule: rrule.to_owned(),
        all_day: false,
        exdates: Vec::new(),
        status: EventStatus::Active,
        calendar_id: "cal-1".to_owned(),
        owner: "alice".to_owned(),
    }
}

fn account(id: &str, label: &str, url: &str) -> CalDavConfigAccount {
    CalDavConfigAccount {
        id: id.to_owned(),
        label: label.to_owned(),
        url: url.to_owned(),
        username: "user".to_owned(),
        password: SecretText::new("s3cret".to_owned()),
    }
}

// ─── T1700 — CRUD and scope decisions ───────────────────────────────────────

#[test]
fn action_and_scope_normalization_matches_the_tool_and_route() {
    assert_eq!(parse_event_action(""), Ok(EventAction::ListEvents));
    assert_eq!(parse_event_action("create"), Ok(EventAction::CreateEvent));
    assert_eq!(
        parse_event_action(" Delete-Event "),
        Ok(EventAction::DeleteEvent)
    );
    assert_eq!(parse_event_action("list"), Ok(EventAction::ListEvents));
    assert_eq!(
        parse_event_action("list_calendars"),
        Ok(EventAction::ListCalendars)
    );
    assert!(parse_event_action("frobnicate").is_err());

    assert_eq!(parse_delete_scope("occurrence"), DeleteScope::Occurrence);
    assert_eq!(parse_delete_scope("instance"), DeleteScope::Occurrence);
    assert_eq!(parse_delete_scope("series"), DeleteScope::Series);
    assert_eq!(parse_delete_scope("Occurrence"), DeleteScope::Series);
}

#[test]
fn series_delete_removes_every_row_while_single_delete_keeps_siblings() {
    let series = vec![
        event(
            "s1",
            "Standup",
            utc(2026, 6, 15, 9, 0),
            "FREQ=DAILY;COUNT=3",
        ),
        event(
            "s1::2026-06-16T09:00",
            "Standup",
            utc(2026, 6, 16, 9, 0),
            "",
        ),
        event(
            "s1::2026-06-17T09:00",
            "Standup",
            utc(2026, 6, 17, 9, 0),
            "",
        ),
        event("s2", "Other", utc(2026, 6, 15, 10, 0), ""),
    ];

    let from_occurrence = plan_delete(&series, "s1::2026-06-16T09:00", DeleteScope::Series);
    assert_eq!(
        from_occurrence,
        DeleteOutcome::DeleteSeries {
            series_uid: "s1".to_owned(),
            uids: vec![
                "s1".to_owned(),
                "s1::2026-06-16T09:00".to_owned(),
                "s1::2026-06-17T09:00".to_owned(),
            ],
        }
    );
    assert_eq!(
        plan_delete(&series, "s1", DeleteScope::Series),
        from_occurrence
    );

    // A single occurrence gets an EXDATE and deletes no row at all. If the
    // implementation started deleting siblings here, this assertion fails.
    assert_eq!(
        plan_delete(&series, "s1::2026-06-16T09:00", DeleteScope::Occurrence),
        DeleteOutcome::ExcludeOccurrence {
            series_uid: "s1".to_owned(),
            exdate: "2026-06-16T09:00".to_owned(),
        }
    );
    // A plain UID with occurrence scope is a plain single-event delete.
    assert_eq!(
        plan_delete(&series, "s1", DeleteScope::Occurrence),
        DeleteOutcome::DeleteSingle {
            uid: "s1".to_owned()
        }
    );
    assert_eq!(
        plan_delete(&series, "s2", DeleteScope::Series),
        DeleteOutcome::DeleteSeries {
            series_uid: "s2".to_owned(),
            uids: vec!["s2".to_owned()],
        }
    );
    assert!(matches!(
        plan_delete(&series, "::bad", DeleteScope::Series),
        DeleteOutcome::Invalid(_)
    ));
    assert!(matches!(
        plan_delete(&series, "", DeleteScope::Series),
        DeleteOutcome::Invalid(_)
    ));
}

#[test]
fn all_day_occurrence_delete_uses_the_date_width_exdate_key() {
    let mut base = event("a1", "Holiday", all_day(2026, 6, 15), "FREQ=DAILY");
    base.all_day = true;
    assert_eq!(
        plan_delete(&[base], "a1::2026-06-20", DeleteScope::Occurrence),
        DeleteOutcome::ExcludeOccurrence {
            series_uid: "a1".to_owned(),
            exdate: "2026-06-20".to_owned(),
        }
    );
}

#[test]
fn calendar_selection_accepts_id_name_and_short_prefix() {
    let calendars = [
        CalendarRef {
            id: "id-aaaa",
            name: "Work",
        },
        CalendarRef {
            id: "id-bbbb",
            name: "Personal",
        },
    ];
    assert_eq!(select_calendar_name(&calendars, "id-aaaa"), Some("Work"));
    assert_eq!(select_calendar_name(&calendars, "work"), Some("Work"));
    assert_eq!(select_calendar_name(&calendars, "id-bb"), Some("Personal"));
    assert_eq!(select_calendar_name(&calendars, "missing"), None);
    assert_eq!(select_calendar_name(&calendars, ""), None);
}

fn select_calendar_name<'a>(calendars: &'a [CalendarRef<'a>], requested: &str) -> Option<&'a str> {
    calendar_more::select_calendar(calendars, Some(requested)).map(|calendar| calendar.name)
}

#[test]
fn create_end_defaults_and_dedup_use_the_python_keys() {
    assert_eq!(duration_seconds("1h"), Some(3_600));
    assert_eq!(duration_seconds("30m"), Some(1_800));
    assert_eq!(duration_seconds("90min"), Some(5_400));
    assert_eq!(duration_seconds("1hr30m"), Some(5_400));
    assert_eq!(duration_seconds("0m"), None);
    assert_eq!(duration_seconds("garbage"), None);

    let start = utc(2026, 6, 15, 9, 0);
    assert_eq!(create_end(start, false, "1h30m"), utc(2026, 6, 15, 10, 30));
    assert_eq!(create_end(start, false, ""), utc(2026, 6, 15, 10, 0));
    assert_eq!(
        create_end(all_day(2026, 6, 15), true, ""),
        all_day(2026, 6, 16)
    );

    let existing = vec![event("e1", "Standup", start, "")];
    assert!(is_duplicate_event(&existing, "standup", start));
    assert!(is_duplicate_event(&existing, "STANDUP", start));
    assert!(!is_duplicate_event(
        &existing,
        "Standup",
        utc(2026, 6, 15, 10, 0)
    ));
    let cancelled = vec![StoredEvent {
        status: EventStatus::Cancelled,
        ..existing[0].clone()
    }];
    assert!(!is_duplicate_event(&cancelled, "Standup", start));
}

#[test]
fn reminder_minutes_reads_every_alias_and_description_phrase() {
    let base = ReminderArgs {
        description: "Team sync".to_owned(),
        ..ReminderArgs::default()
    };
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            reminder_minutes: Some(ReminderValue::Number(15)),
            ..base.clone()
        }),
        Some(15)
    );
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            remind_before_minutes: Some(ReminderValue::Text("2 hours before".to_owned())),
            ..base.clone()
        }),
        Some(120)
    );
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            alarm_minutes: Some(ReminderValue::Boolean(true)),
            ..base.clone()
        }),
        Some(10)
    );
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            reminder: Some(ReminderValue::Number(-5)),
            ..base.clone()
        }),
        Some(0)
    );
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            alarm: Some(ReminderValue::Text("off".to_owned())),
            ..base.clone()
        }),
        None
    );
    assert_eq!(
        reminder_minutes(&ReminderArgs {
            description: "Remind me in 15 minutes".to_owned(),
            ..ReminderArgs::default()
        }),
        Some(15)
    );
    assert_eq!(reminder_minutes(&base), None);

    let reminder_only = ReminderArgs {
        description: "Reminder: 15 minutes before".to_owned(),
        ..base
    };
    assert_eq!(event_description(&reminder_only, Some(15)), "");
    assert_eq!(
        event_description(&reminder_only, None),
        "Reminder: 15 minutes before"
    );
    let mixed = ReminderArgs {
        description: "Bring slides".to_owned(),
        ..ReminderArgs::default()
    };
    assert_eq!(event_description(&mixed, Some(15)), "Bring slides");
}

// ─── T1703 — natural-language parsing ───────────────────────────────────────

#[test]
fn relative_datetimes_are_anchored_on_the_injected_now() {
    let now = stamp(2026, 6, 15, 14, 0); // Monday
    let cases = [
        ("tomorrow at 9pm", (2026, 6, 16, 21, 0)),
        ("tmrw 14:00", (2026, 6, 16, 14, 0)),
        ("yesterday", (2026, 6, 14, 0, 0)),
        ("tonight 8pm", (2026, 6, 15, 20, 0)),
        ("3pm today", (2026, 6, 15, 15, 0)),
        ("9am tomorrow", (2026, 6, 16, 9, 0)),
        ("next friday 10:30am", (2026, 6, 19, 10, 30)),
        ("next monday 9am", (2026, 6, 22, 9, 0)),
        ("in 30 minutes", (2026, 6, 15, 14, 30)),
        ("in 2 hours", (2026, 6, 15, 16, 0)),
        ("in 1 day", (2026, 6, 16, 14, 0)),
        ("13:00", (2026, 6, 15, 13, 0)),
        ("2026-05-13", (2026, 5, 13, 0, 0)),
        ("2026-05-13T21:00:00Z", (2026, 5, 13, 21, 0)),
        ("2026-05-13T21:00:00+09:00", (2026, 5, 13, 12, 0)),
    ];
    for (text, expected) in cases {
        let parsed = parse_relative_datetime(text, now).unwrap_or_else(|| stamp(1970, 1, 1, 0, 0));
        let (year, month, day) = parsed.ymd();
        assert_eq!(
            (
                year,
                month,
                day,
                parsed.format_iso()[11..13].parse::<u32>().unwrap_or(0),
                parsed.format_iso()[14..16].parse::<u32>().unwrap_or(0)
            ),
            expected,
            "text: {text}"
        );
    }
    assert_eq!(parse_relative_datetime("gibberish", now), None);
    assert_eq!(parse_relative_datetime("", now), None);

    assert_eq!(parse_clock_time("9:30 p.m."), Some((21, 30)));
    assert_eq!(parse_clock_time("12am"), Some((0, 0)));
    assert_eq!(parse_clock_time("12pm"), Some((12, 0)));
    assert_eq!(parse_clock_time("25pm"), None);
}

#[test]
fn quick_parse_sanitizes_summary_strips_tz_and_defaults_end() {
    let json = r#"{
        "summary": "Lunch in 30 min with Sara @ 1pm (13:00) downtown",
        "dtstart": "2026-06-16T13:00:00Z",
        "dtend": "",
        "all_day": false,
        "location": "Cafe",
        "description": "",
        "confidence": 0.0
    }"#;
    let event = quick_parse_from_json(json, "fallback").expect("valid model output");
    assert_eq!(event.summary, "Lunch with Sara downtown");
    assert_eq!(event.dtstart, "2026-06-16T13:00:00");
    assert_eq!(event.dtend, "2026-06-16T14:00:00");
    assert!(!event.all_day);
    assert_eq!(event.confidence, 0.7);

    let all_day = quick_parse_input(
        &serde_json::json!({"dtstart": "2026-06-16", "all_day": true}),
        "fallback",
    );
    let parsed = quick_parse_decision(&all_day).expect("all-day start present");
    assert_eq!(parsed.dtstart, "2026-06-16");
    assert_eq!(parsed.dtend, "2026-06-16");
    assert_eq!(parsed.summary, "fallback");

    let with_end = quick_parse_input(
        &serde_json::json!({"dtstart": "2026-06-16T09:00", "dtend": "2026-06-16T10:30:00+09:00"}),
        "fallback",
    );
    assert_eq!(
        quick_parse_decision(&with_end)
            .expect("start present")
            .dtend,
        "2026-06-16T10:30:00"
    );

    let long = "x".repeat(250);
    let capped = quick_parse_input(
        &serde_json::json!({
            "summary": long,
            "dtstart": "2026-06-16T09:00",
            "location": "y".repeat(250),
            "description": "z".repeat(2_100)
        }),
        "fallback",
    );
    let capped = quick_parse_decision(&capped).expect("start present");
    assert_eq!(capped.summary.chars().count(), 200);
    assert_eq!(capped.location.chars().count(), 200);
    assert_eq!(capped.description.chars().count(), 2_000);

    assert_eq!(sanitize_summary("Team sync", "fallback"), "Team sync");
    assert_eq!(strip_timezone("2026-06-16T09:00-05:00"), "2026-06-16T09:00");
    assert_eq!(
        extract_json_object("prose ```json\n{\"a\":1}\n``` tail"),
        Some("{\"a\":1}")
    );
    assert_eq!(
        quick_parse_from_json("no json here", "fallback"),
        Err(QuickParseError::NoJsonObject)
    );
    assert_eq!(
        quick_parse_from_json("{oops}", "fallback"),
        Err(QuickParseError::InvalidJson)
    );
    assert_eq!(
        quick_parse_from_json("{}", "fallback"),
        Err(QuickParseError::MissingStart)
    );
}

// ─── T1704 — pull window, ID and pending map ─────────────────────────────────

#[test]
fn pull_window_is_exactly_90_days_back_and_365_days_forward() {
    let now = stamp(2026, 6, 15, 12, 0);
    let window = pull_window(now);
    assert_eq!(window.start.ymd(), (2026, 3, 17));
    assert_eq!(window.end.ymd(), (2027, 6, 15));
    assert_eq!(&window.start.format_iso()[11..], "12:00:00");
    assert_eq!(&window.end.format_iso()[11..], "12:00:00");
    assert_eq!(
        (window.end.as_secs() - window.start.as_secs()) / 86_400,
        455
    );
}

#[test]
fn calendar_id_is_a_stable_hash_of_url_owner_and_account() {
    let id = calendar_id("https://dav.example.com/cal/", "alice", "acct-1");
    // Cross-checked against Python's `_stable_cal_id` (sha256, first 24 hex).
    assert_eq!(id, "caldav-d7bbd7d97538eb51b4580e1a");
    assert_eq!(id.len(), 31);
    assert!(id[7..].bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!id.contains("dav.example.com"));
    assert_eq!(
        id,
        calendar_id("https://dav.example.com/cal/", "alice", "acct-1")
    );
    assert_ne!(
        id,
        calendar_id("https://dav.example.com/cal/", "bob", "acct-1")
    );
    assert_ne!(
        id,
        calendar_id("https://dav.example.com/cal/", "alice", "acct-2")
    );
    assert_ne!(
        id,
        calendar_id("https://dav.example.com/other", "alice", "acct-1")
    );
}

#[test]
fn duplicate_uid_stays_in_the_pending_map_with_its_latest_payload() {
    let mut tracker = PullTracker::new();
    let first = calendar_more::PulledEvent {
        uid: "u1".to_owned(),
        start: utc(2026, 6, 15, 9, 0),
        end: utc(2026, 6, 15, 10, 0),
        summary: "first".to_owned(),
        local_write: LocalWriteState::Clean,
    };
    let mut second = first.clone();
    second.summary = "second".to_owned();
    let mut local = first.clone();
    local.uid = "u3".to_owned();
    local.local_write = LocalWriteState::PendingUpdate;

    assert_eq!(tracker.observe(first), PullDecision::Staged);
    assert_eq!(tracker.observe(second), PullDecision::Replaced);
    assert_eq!(tracker.observe(local), PullDecision::KeptLocalPending);
    assert_eq!(tracker.pending_len(), 1);
    assert_eq!(tracker.observations_for("u1"), 2);

    // If dedupe deleted the repeated UID instead of retaining it, this fails.
    assert_eq!(tracker.observations_for("missing"), 0);
    let batch = tracker.finish();
    assert_eq!(batch.upserts.len(), 1);
    assert_eq!(batch.upserts[0].uid, "u1");
    assert_eq!(batch.upserts[0].summary, "second");
    assert_eq!(batch.duplicate_count, 1);
    assert!(batch.seen_uids.contains("u1"));
    assert!(batch.seen_uids.contains("u3"));
    assert!(!batch.seen_uids.contains("missing"));
    assert!(prune_allowed(batch.parse_failed));

    let mut failed = PullTracker::new();
    failed.note_parse_failure();
    assert!(!prune_allowed(failed.finish().parse_failed));
}

// ─── T1708 — multi-account migration ────────────────────────────────────────

#[test]
fn migration_preserves_every_existing_account_row() {
    let first = account("a1", "Work", "https://one.example");
    let second = account("a2", "Home", "https://two.example");
    let legacy = LegacyCalDavAccount {
        url: "https://legacy.example".to_owned(),
        username: "legacy-user".to_owned(),
        password: SecretText::new("old-password".to_owned()),
    };
    let prefs = AccountPrefs {
        accounts: Some(vec![first.clone(), second.clone()]),
        legacy: Some(legacy.clone()),
    };
    assert_eq!(
        migrate_accounts(&prefs, || "new-id".to_owned()),
        AccountMigration::AlreadyConfigured(vec![first.clone(), second.clone()])
    );

    let legacy_only = AccountPrefs {
        accounts: None,
        legacy: Some(legacy),
    };
    let migrated = migrate_accounts(&legacy_only, || "new-id".to_owned());
    assert_eq!(
        migrated,
        AccountMigration::Migrated(vec![CalDavConfigAccount {
            id: "new-id".to_owned(),
            label: "CalDAV".to_owned(),
            url: "https://legacy.example".to_owned(),
            username: "legacy-user".to_owned(),
            password: SecretText::new("old-password".to_owned()),
        }])
    );

    let empty_list = AccountPrefs {
        accounts: Some(Vec::new()),
        legacy: legacy_only.legacy.clone(),
    };
    assert_eq!(
        migrate_accounts(&empty_list, || "ignored".to_owned()),
        AccountMigration::AlreadyConfigured(Vec::new())
    );
    assert_eq!(
        migrate_accounts(&AccountPrefs::default(), || "ignored".to_owned()),
        AccountMigration::NotConfigured
    );

    assert!(!format!("{first:?}").contains("s3cret"));
    let safe = safe_account(&first);
    assert!(safe.has_password);
    assert_eq!(safe.id, "a1");
    assert!(!format!("{safe:?}").contains("s3cret"));

    let upserted = upsert_first_account(
        &[first.clone(), second.clone()],
        "https://new.example".to_owned(),
        "new-user".to_owned(),
        None,
        || "fresh-id".to_owned(),
    );
    assert_eq!(upserted.len(), 2);
    assert_eq!(upserted[0].url, "https://new.example");
    assert_eq!(upserted[0].username, "new-user");
    assert_eq!(upserted[1], second); // later rows are preserved

    let removed = remove_account(&[first.clone(), second.clone()], "a1").expect("row exists");
    assert_eq!(removed, vec![second.clone()]);
    assert_eq!(remove_account(&[first, second], "absent"), None);
}

// ─── T1710 — recurring reminder decisions ───────────────────────────────────

#[test]
fn note_pings_have_a_minute_cadence_and_a_cooldown_per_occurrence() {
    let due = 1_800_000_i64;
    let notes = vec![
        ReminderOccurrence {
            key: "note:a".to_owned(),
            due_secs: due,
        },
        ReminderOccurrence {
            key: "note:b".to_owned(),
            due_secs: due,
        },
    ];
    let first = plan_note_pings(&notes, &PingState::default(), due);
    assert_eq!(first.pings.len(), 2);

    let state = PingState {
        last_ping: first
            .pings
            .iter()
            .map(|note| (note.key.clone(), due))
            .collect(),
    };
    // A tick 60 s later sees the same window but must not re-alert.
    let next_tick = plan_note_pings(&notes, &state, due + 60);
    assert_eq!(next_tick.pings, Vec::new());
    assert_eq!(next_tick.skipped_recent.len(), 2);

    // The cooldown is 25 minutes exactly: just inside skips, just outside fires.
    let inside = PingState {
        last_ping: [("note:a".to_owned(), due - 25 * 60)].into_iter().collect(),
    };
    let outside = PingState {
        last_ping: [("note:a".to_owned(), due - 25 * 60 - 1)]
            .into_iter()
            .collect(),
    };
    assert_eq!(plan_note_pings(&notes[..1], &inside, due).pings.len(), 0);
    assert_eq!(plan_note_pings(&notes[..1], &outside, due).pings.len(), 1);

    let pruned_plan = plan_note_pings(&notes[..1], &state, due);
    assert_eq!(pruned_plan.pruned, vec!["note:b".to_owned()]);
    assert!(pruned_plan.retained.contains("note:a"));
}

#[test]
fn recurring_reminders_use_distinct_occurrence_keys() {
    let event = RecurringEvent {
        uid: "series-1".to_owned(),
        fields: EventFields {
            summary: "Standup".to_owned(),
            rrule: "FREQ=DAILY;COUNT=3".to_owned(),
            ..EventFields::default()
        },
        start: utc(2026, 6, 15, 9, 0),
        end: utc(2026, 6, 15, 9, 30),
        exdates: vec![],
    };
    let window = Window {
        start: stamp(2026, 6, 15, 0, 0),
        end: stamp(2026, 6, 18, 0, 0),
    };
    let reminders = occurrence_reminders(&event, &window, 10);
    assert_eq!(reminders.len(), 3);
    assert_eq!(reminders[0].key, "series-1::2026-06-15T09:00");
    assert_eq!(reminders[1].key, "series-1::2026-06-16T09:00");
    assert_eq!(
        reminders[0].due_secs,
        utc(2026, 6, 15, 8, 50).naive().as_secs()
    );

    let first = plan_note_pings(&reminders, &PingState::default(), reminders[0].due_secs);
    assert_eq!(first.pings.len(), 1);
    assert_eq!(first.pings[0].key, reminders[0].key);
    let state = PingState {
        last_ping: [(reminders[0].key.clone(), reminders[0].due_secs)]
            .into_iter()
            .collect(),
    };
    // The next occurrence is a different key, so it is not suppressed by the
    // first occurrence's ping.
    let second = plan_note_pings(&reminders, &state, reminders[1].due_secs);
    assert_eq!(second.pings.len(), 1);
    assert_eq!(second.pings[0].key, reminders[1].key);

    // Re-running at the same instant does not re-alert that occurrence.
    let state = PingState {
        last_ping: [(reminders[1].key.clone(), reminders[1].due_secs)]
            .into_iter()
            .collect(),
    };
    let repeated = plan_note_pings(&reminders, &state, reminders[1].due_secs);
    assert_eq!(repeated.pings, Vec::new());

    let skipped = RecurringEvent {
        exdates: vec!["2026-06-16T09:00".to_owned()],
        ..event
    };
    assert_eq!(occurrence_reminders(&skipped, &window, 10).len(), 2);
}
