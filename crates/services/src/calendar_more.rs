//! More pure calendar decisions, ported from `src/tools/calendar.py`,
//! `routes/calendar_routes.py`, `src/caldav_sync.py`, `src/builtin_actions.py`
//! and `src/task_scheduler.py`.
//!
//! Like `calendar_policy`, this module never reads a clock, opens a socket or
//! touches a database. The current time, generated IDs, DNS answers and the
//! remote calendar content all arrive as arguments or injected closures. That
//! keeps the five most easily regressed decisions directly testable:
//!
//! 1. `scope=series` removes every row of a recurring series; an occurrence
//!    delete only adds an EXDATE and never removes another occurrence.
//! 2. A pull covers exactly 90 days back and 365 days forward, and the local
//!    calendar ID is a hash of URL + owner + account, never a raw URL.
//! 3. A repeated UID is kept in the pending map with its latest payload; it is
//!    never silently dropped on the floor.
//! 4. Migration from the legacy single `caldav` key keeps every configured
//!    account row.
//! 5. Note pings run on a 60-second cadence with a 25-minute cooldown keyed by
//!    occurrence, so one occurrence of a series cannot suppress the next.

#![deny(missing_docs)]

use std::collections::{BTreeMap, BTreeSet};

use crate::calendar_policy::{
    CalendarDateTime, EventTime, RecurringEvent, Window, expand_recurrence, occurrence_exdate_key,
    resolve_base_uid, should_prune_window, stable_calendar_id,
};

// ─── T1704 — pull window and stable IDs ──────────────────────────────────────

/// Days of history included in a CalDAV `date_search` (`_LOOKBACK_DAYS`).
pub const LOOKBACK_DAYS: i64 = 90;

/// Days of future events included in a CalDAV `date_search`
/// (`_LOOKAHEAD_DAYS`).
pub const LOOKAHEAD_DAYS: i64 = 365;

/// Period of the background note-ping loop (`_note_pings_loop`).
pub const NOTE_PING_INTERVAL_SECS: i64 = 60;

/// A due note is eligible for a ping within ±90 seconds of its due time. The
/// window is wider than the 60-second tick so no due time can fall between
/// two ticks.
pub const NOTE_PING_WINDOW_SECS: i64 = 90;

/// A note or occurrence is not pinged again within 25 minutes (`REPING_MIN`).
pub const REPING_COOLDOWN_SECS: i64 = 25 * 60;

/// The inclusive start / exclusive end of a pull, computed from an injected
/// `now` so a test never needs the wall clock.
#[must_use]
pub fn pull_window(now: CalendarDateTime) -> Window {
    Window {
        start: now.add_days(-LOOKBACK_DAYS),
        end: now.add_days(LOOKAHEAD_DAYS),
    }
}

/// Local calendar ID for a remote collection. The URL is hashed together with
/// its owner and account, so two users (or two accounts of one user) pointing
/// at the same URL get distinct rows, and no raw URL is persisted in the ID.
#[must_use]
pub fn calendar_id(remote_url: &str, owner: &str, account_id: &str) -> String {
    stable_calendar_id(remote_url, owner, account_id)
}

// ─── T1700 — event CRUD and delete scope ─────────────────────────────────────

/// The normalised `manage_calendar` action. Python also accepts hyphenated
/// names and short aliases such as `create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventAction {
    /// `list_calendars`.
    ListCalendars,
    /// `list_events`.
    ListEvents,
    /// `create_event`.
    CreateEvent,
    /// `update_event`.
    UpdateEvent,
    /// `delete_event`.
    DeleteEvent,
}

/// An `action` value that the Python tool would reject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownEventAction(pub String);

impl std::fmt::Display for UnknownEventAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown calendar action: {}", self.0)
    }
}

impl std::error::Error for UnknownEventAction {}

/// Maps an agent-supplied action string to a known action. An empty value
/// defaults to `list_events`, hyphens become underscores, and the short forms
/// `create`/`update`/`delete`/`list` are accepted.
///
/// # Errors
/// Returns [`UnknownEventAction`] for any other value.
pub fn parse_event_action(raw: &str) -> Result<EventAction, UnknownEventAction> {
    let normalized = if raw.trim().is_empty() {
        "list_events".to_owned()
    } else {
        raw.trim().to_ascii_lowercase().replace('-', "_")
    };
    let action = match normalized.as_str() {
        "list_calendars" => EventAction::ListCalendars,
        "list_events" | "list" => EventAction::ListEvents,
        "create_event" | "create" => EventAction::CreateEvent,
        "update_event" | "update" => EventAction::UpdateEvent,
        "delete_event" | "delete" => EventAction::DeleteEvent,
        _ => return Err(UnknownEventAction(normalized)),
    };
    Ok(action)
}

/// Scope of a delete request. Python treats `occurrence` and `instance` as
/// synonyms; every other value means a whole-series delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteScope {
    /// Delete the series and every stored occurrence belonging to it.
    Series,
    /// Delete one generated occurrence by adding an EXDATE (or, for a plain
    /// UID, remove exactly that one row).
    Occurrence,
}

/// Parses the `scope` query parameter exactly as the route does: only the
/// lowercase strings `occurrence` and `instance` select an occurrence.
#[must_use]
pub fn parse_delete_scope(raw: &str) -> DeleteScope {
    if matches!(raw, "occurrence" | "instance") {
        DeleteScope::Occurrence
    } else {
        DeleteScope::Series
    }
}

/// Lifecycle of a stored event, mirroring the `status` column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventStatus {
    /// A live event.
    Active,
    /// A cancelled event, excluded from dedup checks.
    Cancelled,
}

/// One locally stored row, including generated occurrence rows whose UID has
/// the form `{series_uid}::{date}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// Primary key, possibly a compound occurrence UID.
    pub uid: String,
    /// Title compared case-insensitively by create-time dedup.
    pub summary: String,
    /// Start used by create-time dedup.
    pub start: EventTime,
    /// Raw recurrence rule; empty for a one-off event.
    pub rrule: String,
    /// Whether the row is an all-day event (selects the EXDATE key width).
    pub all_day: bool,
    /// EXDATE keys already recorded on the series.
    pub exdates: Vec<String>,
    /// Cancellation state.
    pub status: EventStatus,
    /// Owning calendar ID.
    pub calendar_id: String,
    /// Owning user.
    pub owner: String,
}

/// The pure result of a delete request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// Remove every row in the series (the `scope=series` behaviour).
    DeleteSeries {
        /// Series UID recovered from the requested UID.
        series_uid: String,
        /// Every row to delete, sorted for deterministic application.
        uids: Vec<String>,
    },
    /// Remove exactly one row; siblings are untouched.
    DeleteSingle {
        /// The row to delete.
        uid: String,
    },
    /// Add an EXDATE to the series; no row is deleted.
    ExcludeOccurrence {
        /// Series UID recovered from the requested UID.
        series_uid: String,
        /// The EXDATE key to append.
        exdate: String,
    },
    /// The requested UID cannot be resolved.
    Invalid(String),
}

/// Plans a delete without mutating anything.
///
/// `scope=series` (and any unrecognised scope) resolves the base UID and
/// selects all rows whose base UID matches. An occurrence delete is only
/// available for a compound UID whose base row has an RRULE; it adds an EXDATE
/// and deletes nothing. A plain UID with occurrence scope removes just that
/// row, so a single-event delete can never remove a sibling.
#[must_use]
pub fn plan_delete(events: &[StoredEvent], uid: &str, scope: DeleteScope) -> DeleteOutcome {
    let Ok(base) = resolve_base_uid(uid) else {
        return DeleteOutcome::Invalid("invalid or empty uid".to_owned());
    };
    let base_event = events.iter().find(|event| event.uid == base);
    let is_occurrence = uid.contains("::")
        && base_event.is_some_and(|event| {
            event.status == EventStatus::Active && !event.rrule.trim().is_empty()
        });

    if scope == DeleteScope::Occurrence && is_occurrence {
        let Some(event) = base_event else {
            return DeleteOutcome::Invalid("recurring series not found".to_owned());
        };
        let exdate = occurrence_exdate_key(uid, event.all_day);
        if exdate.is_empty() {
            return DeleteOutcome::Invalid("invalid recurring occurrence uid".to_owned());
        }
        return DeleteOutcome::ExcludeOccurrence {
            series_uid: base.to_owned(),
            exdate,
        };
    }

    if scope == DeleteScope::Occurrence {
        return DeleteOutcome::DeleteSingle {
            uid: uid.to_owned(),
        };
    }

    let uids: BTreeSet<&str> = events
        .iter()
        .filter(|event| resolve_base_uid(&event.uid).is_ok_and(|candidate| candidate == base))
        .map(|event| event.uid.as_str())
        .collect();
    DeleteOutcome::DeleteSeries {
        series_uid: base.to_owned(),
        uids: uids.into_iter().map(str::to_owned).collect(),
    }
}

/// A calendar candidate for the `calendar_href` / `calendar` args.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CalendarRef<'a> {
    /// Stable local ID (href).
    pub id: &'a str,
    /// User-facing name.
    pub name: &'a str,
}

/// Resolves a calendar by exact ID, then case-insensitive name, then ID
/// prefix, exactly in the order used by `create_event`. `None` means the
/// caller should fall back to the default calendar.
#[must_use]
pub fn select_calendar<'a>(
    calendars: &'a [CalendarRef<'a>],
    requested: Option<&str>,
) -> Option<&'a CalendarRef<'a>> {
    let wanted = requested?.trim();
    if wanted.is_empty() {
        return None;
    }
    calendars
        .iter()
        .find(|calendar| calendar.id == wanted)
        .or_else(|| {
            calendars
                .iter()
                .find(|calendar| calendar.name.eq_ignore_ascii_case(wanted))
        })
        .or_else(|| {
            calendars
                .iter()
                .find(|calendar| calendar.id.starts_with(wanted))
        })
}

/// Parses a duration such as `1h`, `30m`, `90min` or `1hr30m` into seconds.
/// Returns `None` when no positive duration is present, matching Python's
/// `secs > 0` guard.
#[must_use]
pub fn duration_seconds(raw: &str) -> Option<i64> {
    let lower = raw.trim().to_ascii_lowercase();
    let mut seconds = 0_i64;
    let mut cursor = 0_usize;
    let bytes = lower.as_bytes();
    while cursor < bytes.len() {
        while bytes.get(cursor).is_some_and(u8::is_ascii_whitespace) {
            cursor += 1;
        }
        let digits_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
        if digits_start == cursor {
            cursor += 1;
            continue;
        }
        let number = lower[digits_start..cursor].parse::<i64>().ok()?;
        let unit_start = cursor;
        while bytes.get(cursor).is_some_and(u8::is_ascii_alphabetic) {
            cursor += 1;
        }
        let unit = &lower[unit_start..cursor];
        let unit_seconds = if unit.starts_with('h') {
            3_600
        } else if unit.starts_with('m') {
            60
        } else {
            continue;
        };
        seconds = seconds.saturating_add(number.saturating_mul(unit_seconds));
    }
    (seconds > 0).then_some(seconds)
}

/// Resolves the end of a new event. Python prefers an explicit `dtend`, then
/// a duration string, then one day for all-day events and one hour otherwise.
#[must_use]
pub fn create_end(start: EventTime, all_day: bool, duration: &str) -> EventTime {
    if let Some(seconds) = duration_seconds(duration) {
        return start.at(CalendarDateTime::from_secs(
            start.naive().as_secs() + seconds,
        ));
    }
    let default = if all_day { 86_400 } else { 3_600 };
    start.at(CalendarDateTime::from_secs(
        start.naive().as_secs() + default,
    ))
}

/// Whether an existing active event matches the create-time dedup key:
/// same start and a case-insensitive title.
#[must_use]
pub fn is_duplicate_event(events: &[StoredEvent], summary: &str, start: EventTime) -> bool {
    let wanted = start.naive().as_secs();
    events.iter().any(|event| {
        event.status == EventStatus::Active
            && event.start.naive().as_secs() == wanted
            && event.summary.eq_ignore_ascii_case(summary)
    })
}

/// A reminder value before normalisation. The agent tool accepts five aliases
/// and may put a number, boolean or phrase in any of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReminderValue {
    /// A JSON boolean (`true` means the Python default of 10 minutes).
    Boolean(bool),
    /// A JSON number, clamped at zero.
    Number(i64),
    /// Free text such as `remind me 45 minutes before`.
    Text(String),
}

/// The subset of tool arguments read by `_reminder_minutes`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReminderArgs {
    /// `reminder_minutes`.
    pub reminder_minutes: Option<ReminderValue>,
    /// `remind_before_minutes`.
    pub remind_before_minutes: Option<ReminderValue>,
    /// `alarm_minutes`.
    pub alarm_minutes: Option<ReminderValue>,
    /// `reminder`.
    pub reminder: Option<ReminderValue>,
    /// `alarm`.
    pub alarm: Option<ReminderValue>,
    /// Description, consulted only when no explicit value was supplied.
    pub description: String,
}

fn normalize_reminder(value: &ReminderValue) -> Option<u32> {
    match value {
        ReminderValue::Boolean(false) => None,
        ReminderValue::Boolean(true) => Some(10),
        ReminderValue::Number(number) => Some(u32::try_from((*number).max(0)).unwrap_or(u32::MAX)),
        ReminderValue::Text(text) => {
            let lower = text.trim().to_ascii_lowercase();
            if matches!(lower.as_str(), "none" | "no" | "off" | "false") || lower.is_empty() {
                return None;
            }
            if let Some(minutes) = find_number_unit(&lower, &["minute", "min", "m"]) {
                return Some(minutes);
            }
            if let Some(hours) = find_number_unit(&lower, &["hour", "hr", "h"]) {
                return Some(hours.saturating_mul(60));
            }
            lower.parse::<u32>().ok()
        }
    }
}

fn find_number_unit(text: &str, units: &[&str]) -> Option<u32> {
    let words: Vec<&str> = text.split_whitespace().collect();
    for pair in words.windows(2) {
        let Some(number) = ascii_number(pair[0]) else {
            continue;
        };
        let word = pair[1].trim_matches(|ch: char| !ch.is_ascii_alphanumeric());
        let singular = word.strip_suffix('s').unwrap_or(word);
        if units.contains(&singular) {
            return Some(number);
        }
    }
    None
}

/// Mirrors `_reminder_minutes`: the first non-empty alias wins, a reminder
/// mentioned only in the description is parsed from it, `true` becomes ten
/// minutes and negatives are clamped to zero.
#[must_use]
pub fn reminder_minutes(args: &ReminderArgs) -> Option<u32> {
    let explicit = [
        &args.reminder_minutes,
        &args.remind_before_minutes,
        &args.alarm_minutes,
        &args.reminder,
        &args.alarm,
    ]
    .into_iter()
    .flatten()
    .find_map(normalize_reminder);
    if explicit.is_some() {
        return explicit;
    }
    let lower = args.description.to_ascii_lowercase();
    if lower.split_whitespace().any(|word| {
        let bare = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        matches!(bare, "remind" | "reminder" | "alarm")
    }) {
        return normalize_reminder(&ReminderValue::Text(args.description.clone()));
    }
    None
}

/// Returns the event description with a reminder-only sentence removed, as
/// `_event_description` does so reminder text is not stored twice.
#[must_use]
pub fn event_description(args: &ReminderArgs, minutes: Option<u32>) -> String {
    if minutes.is_none() {
        return args.description.clone();
    }
    let lower = args.description.trim().to_ascii_lowercase();
    let Some(after) = lower
        .strip_prefix("remind:")
        .or_else(|| lower.strip_prefix("reminder:"))
        .or_else(|| lower.strip_prefix("alarm:"))
        .or_else(|| lower.strip_prefix("remind "))
        .or_else(|| lower.strip_prefix("reminder "))
        .or_else(|| lower.strip_prefix("alarm "))
    else {
        return args.description.clone();
    };
    let mut words = after.split_whitespace();
    if words
        .next()
        .is_some_and(|word| word.bytes().all(|byte| byte.is_ascii_digit()))
        && words.next().is_some_and(|word| {
            [
                "minutes", "minute", "mins", "min", "m", "hours", "hour", "hrs", "hr", "h",
            ]
            .contains(&word.trim_end_matches('s'))
                || [
                    "minutes", "minute", "mins", "min", "m", "hours", "hour", "hrs", "hr", "h",
                ]
                .contains(&word)
        })
    {
        return String::new();
    }
    args.description.clone()
}

// ─── T1703 — natural-language parsing ────────────────────────────────────────

fn ascii_number(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Splits a trailing `Z` / `+HH:MM` / `-HH:MM` UTC marker off a timestamp and
/// returns the offset in minutes, if any. A marker is never treated as part of
/// the civil datetime.
fn split_timezone(value: &str) -> (String, Option<i64>) {
    let trimmed = value.trim();
    if trimmed.ends_with(['Z', 'z']) {
        return (trimmed[..trimmed.len() - 1].trim().to_owned(), Some(0));
    }
    let bytes = trimmed.as_bytes();
    // `+HH:MM` is six bytes including the sign; `+HHMM` is five.
    for (index, width) in [
        (bytes.len().saturating_sub(6), 6),
        (bytes.len().saturating_sub(5), 5),
    ] {
        if index == 0 || index > bytes.len() || !matches!(bytes.get(index), Some(b'+' | b'-')) {
            continue;
        }
        let (hours, minutes) = if width == 6 && bytes.get(index + 3) == Some(&b':') {
            let (Some(hours), Some(minutes)) = (
                trimmed.get(index + 1..index + 3),
                trimmed.get(index + 4..index + 6),
            ) else {
                continue;
            };
            (hours, minutes)
        } else if width == 5 {
            let (Some(hours), Some(minutes)) = (
                trimmed.get(index + 1..index + 3),
                trimmed.get(index + 3..index + 5),
            ) else {
                continue;
            };
            (hours, minutes)
        } else {
            continue;
        };
        let (Some(hours), Some(minutes)) = (ascii_number(hours), ascii_number(minutes)) else {
            continue;
        };
        let sign = if bytes[index] == b'-' { -1 } else { 1 };
        return (
            trimmed[..index].trim().to_owned(),
            Some(sign * (i64::from(hours) * 60 + i64::from(minutes))),
        );
    }
    (trimmed.to_owned(), None)
}

fn parse_iso_like(raw: &str) -> Option<CalendarDateTime> {
    let (body, offset) = split_timezone(raw);
    if body.len() == 10 && body.as_bytes()[4] == b'-' {
        return CalendarDateTime::from_ymd(
            i64::from(ascii_number(&body[..4])?),
            ascii_number(&body[5..7])?,
            ascii_number(&body[8..10])?,
        );
    }
    let compact = body.replace(['-', ':', 'T', 't', ' '], "");
    if compact.len() != 12 && compact.len() != 14 {
        return None;
    }
    let (date, time) = compact.split_at(8);
    let instant = CalendarDateTime::new(
        i64::from(ascii_number(&date[..4])?),
        ascii_number(&date[4..6])?,
        ascii_number(&date[6..8])?,
        ascii_number(&time[..2])?,
        ascii_number(&time[2..4])?,
        if time.len() == 14 - 8 {
            ascii_number(&time[4..6])?
        } else {
            0
        },
    )?;
    Some(CalendarDateTime::from_secs(
        instant.as_secs() - offset.unwrap_or(0) * 60,
    ))
}

/// Parses a bare clock time such as `9pm`, `9:30 p.m.`, `13:00` or `7 AM`.
#[must_use]
pub fn parse_clock_time(raw: &str) -> Option<(u32, u32)> {
    let cleaned = raw.trim().to_ascii_lowercase().replace('.', "");
    let cleaned = cleaned.trim();
    let (body, marker) = if let Some(rest) = cleaned.strip_suffix("pm") {
        (rest.trim(), Some(true))
    } else if let Some(rest) = cleaned.strip_suffix("am") {
        (rest.trim(), Some(false))
    } else {
        (cleaned, None)
    };
    let (hour, minute) = if let Some((hour, minute)) = body.split_once(':') {
        if hour.len() > 2 || minute.len() != 2 {
            return None;
        }
        (ascii_number(hour)?, ascii_number(minute)?)
    } else {
        if body.len() > 2 {
            return None;
        }
        (ascii_number(body)?, 0)
    };
    let mut hour = hour;
    if marker == Some(true) && hour < 12 {
        hour += 12;
    } else if marker == Some(false) && hour == 12 {
        hour = 0;
    }
    (hour < 24 && minute < 60).then_some((hour, minute))
}

const DAY_WORDS: [&str; 5] = ["tomorrow", "yesterday", "tonight", "today", "tmrw"];

fn day_offset(word: &str) -> i64 {
    match word {
        "tomorrow" | "tmrw" => 1,
        "yesterday" => -1,
        _ => 0,
    }
}

fn with_time(base: CalendarDateTime, rest: &str) -> Option<CalendarDateTime> {
    let rest = rest.trim();
    if rest.is_empty() {
        return Some(base);
    }
    let rest = rest.strip_prefix("at ").unwrap_or(rest).trim();
    let (hour, minute) = parse_clock_time(rest)?;
    CalendarDateTime::new(base.ymd().0, base.ymd().1, base.ymd().2, hour, minute, 0)
}

/// Parses the natural-language phrases emitted by LLMs against an injected
/// `now`: ISO timestamps, `today/tomorrow/yesterday [at] TIME`, time-first
/// forms (`3pm today`), `next <weekday> [at] TIME`, `in N units`, and a bare
/// clock time for today.
///
/// Python falls back to `dateutil` for arbitrary absolute formats; this pure
/// decision deliberately returns `None` for anything outside that grammar
/// rather than guessing or consulting a clock.
#[must_use]
pub fn parse_relative_datetime(raw: &str, now: CalendarDateTime) -> Option<CalendarDateTime> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(iso) = parse_iso_like(trimmed) {
        return Some(iso);
    }
    let lower = trimmed.to_ascii_lowercase();
    let today = CalendarDateTime::from_ymd(now.ymd().0, now.ymd().1, now.ymd().2)?;

    if let Some(word) = DAY_WORDS
        .iter()
        .find(|word| lower.starts_with(**word))
        .copied()
    {
        return with_time(today.add_days(day_offset(word)), &lower[word.len()..]);
    }
    if let Some(word) = DAY_WORDS
        .iter()
        .find(|word| lower.ends_with(**word))
        .copied()
    {
        let prefix = lower[..lower.len() - word.len()].trim();
        let (hour, minute) = parse_clock_time(prefix)?;
        return CalendarDateTime::new(today.ymd().0, today.ymd().1, today.ymd().2, hour, minute, 0)
            .map(|base| base.add_days(day_offset(word)));
    }
    if let Some(rest) = lower.strip_prefix("next ") {
        let (word, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let weekday = match word {
            "monday" => 1,
            "tuesday" => 2,
            "wednesday" => 3,
            "thursday" => 4,
            "friday" => 5,
            "saturday" => 6,
            "sunday" => 7,
            _ => 0,
        };
        if weekday != 0 {
            let days = (weekday + 7 - now.weekday()) % 7;
            let days = if days == 0 { 7 } else { days };
            return with_time(today.add_days(i64::from(days)), tail);
        }
    }
    let tokens: Vec<&str> = lower.split_whitespace().collect();
    if tokens.first() == Some(&"in")
        && tokens.len() == 3
        && let Some(amount) = ascii_number(tokens[1])
    {
        let unit = tokens[2].trim_end_matches('s');
        let delta = match unit {
            "hour" | "hr" => i64::from(amount) * 3_600,
            "minute" | "min" => i64::from(amount) * 60,
            "day" => i64::from(amount) * 86_400,
            _ => 0,
        };
        if delta != 0 {
            return Some(CalendarDateTime::from_secs(now.as_secs() + delta));
        }
    }
    let (hour, minute) = parse_clock_time(&lower)?;
    CalendarDateTime::new(today.ymd().0, today.ymd().1, today.ymd().2, hour, minute, 0)
}

fn strip_trailing_token(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

/// Removes stale relative-time tokens that an LLM leaks into a summary,
/// collapses whitespace and caps the result at Python's 200 characters.
#[must_use]
pub fn sanitize_summary(raw: &str, fallback: &str) -> String {
    let source = if raw.trim().is_empty() { fallback } else { raw };
    let tokens: Vec<&str> = source.split_whitespace().collect();
    let mut kept: Vec<&str> = Vec::with_capacity(tokens.len());
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        let lower = token.to_ascii_lowercase();
        let bare: String = lower
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == ':')
            .collect();
        if bare == "in"
            && index + 2 < tokens.len()
            && ascii_number(&bare_at(tokens[index + 1])).is_some()
            && is_duration_unit(&bare_at(tokens[index + 2]))
        {
            index += 3;
            continue;
        }
        if lower.starts_with('(') && lower.ends_with(')') && is_bare_clock(&bare) {
            index += 1;
            continue;
        }
        if is_clock_with_marker(&bare) {
            index += 1;
            continue;
        }
        if is_bare_clock(&bare)
            && tokens
                .get(index + 1)
                .is_some_and(|next| matches!(next.to_ascii_lowercase().as_str(), "am" | "pm"))
        {
            index += 2;
            continue;
        }
        if token.trim() == "@"
            && tokens
                .get(index + 1)
                .is_some_and(|next| next.starts_with(|ch: char| ch.is_ascii_digit()))
        {
            index += 1;
            continue;
        }
        kept.push(token);
        index += 1;
    }
    let joined = kept.join(" ");
    let trimmed = joined.trim_matches(|ch: char| matches!(ch, ' ' | '-' | '—' | ',' | '@'));
    strip_trailing_token(trimmed, 200)
}

fn bare_at(value: &str) -> String {
    value
        .to_ascii_lowercase()
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect()
}

fn is_duration_unit(value: &str) -> bool {
    let singular = value.strip_suffix('s').unwrap_or(value);
    matches!(singular, "min" | "minute" | "hour" | "hr" | "day")
}

fn is_bare_clock(value: &str) -> bool {
    let Some((hour, minute)) = value.split_once(':') else {
        return !value.is_empty() && value.len() <= 2 && value.bytes().all(|b| b.is_ascii_digit());
    };
    hour.len() <= 2
        && minute.len() == 2
        && hour.bytes().all(|b| b.is_ascii_digit())
        && minute.bytes().all(|b| b.is_ascii_digit())
}

fn is_clock_with_marker(value: &str) -> bool {
    let Some(stem) = value
        .strip_suffix("pm")
        .or_else(|| value.strip_suffix("am"))
    else {
        return false;
    };
    is_bare_clock(stem)
}

/// Removes a trailing `Z` or numeric offset from an LLM-produced datetime.
/// The model is already anchored to the user's wall clock, so keeping the
/// marker would incorrectly stamp the row as UTC.
#[must_use]
pub fn strip_timezone(raw: &str) -> String {
    split_timezone(raw).0
}

/// An error from the pure quick-parse decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickParseError {
    /// No JSON object could be extracted from the model output.
    NoJsonObject,
    /// The extracted object was not valid JSON.
    InvalidJson,
    /// The model did not produce a start time.
    MissingStart,
}

impl std::fmt::Display for QuickParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::NoJsonObject => "could not extract JSON",
            Self::InvalidJson => "invalid JSON",
            Self::MissingStart => "model did not produce a start time",
        };
        f.write_str(message)
    }
}

impl std::error::Error for QuickParseError {}

/// Fields of the model's JSON event object, already read as strings/bools.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickParseInput {
    /// Proposed title.
    pub summary: String,
    /// Proposed start (`YYYY-MM-DD[THH:MM:SS]`).
    pub dtstart: String,
    /// Proposed end; empty means "derive it".
    pub dtend: String,
    /// Whether the event is all-day.
    pub all_day: bool,
    /// Proposed location.
    pub location: String,
    /// Proposed description.
    pub description: String,
    /// Model confidence; `None` means Python's default of 0.7.
    pub confidence: Option<f64>,
}

/// A validated quick-parse result safe for the frontend to consume.
#[derive(Debug, Clone, PartialEq)]
pub struct QuickParseEvent {
    /// Sanitised title.
    pub summary: String,
    /// Naive start, with any timezone marker stripped.
    pub dtstart: String,
    /// Naive end, defaulted to 60 minutes later for timed events.
    pub dtend: String,
    /// Whether the event is all-day.
    pub all_day: bool,
    /// Location capped at 200 characters.
    pub location: String,
    /// Description capped at 2000 characters.
    pub description: String,
    /// Model confidence (zero is treated as the 0.7 default).
    pub confidence: f64,
}

fn json_truthy(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(value)) => *value,
        Some(serde_json::Value::Number(value)) => value.as_f64().is_some_and(|n| n != 0.0),
        Some(serde_json::Value::String(value)) => !value.is_empty(),
        Some(serde_json::Value::Array(value)) => !value.is_empty(),
        Some(serde_json::Value::Object(value)) => !value.is_empty(),
        Some(serde_json::Value::Null) | None => false,
    }
}

fn json_string(value: Option<&serde_json::Value>) -> String {
    value
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// Reads a model JSON object into typed fields, using `fallback_text` when the
/// summary is missing or blank.
#[must_use]
pub fn quick_parse_input(value: &serde_json::Value, fallback_text: &str) -> QuickParseInput {
    let summary = json_string(value.get("summary"));
    QuickParseInput {
        summary: if summary.trim().is_empty() {
            fallback_text.to_owned()
        } else {
            summary
        },
        dtstart: json_string(value.get("dtstart")),
        dtend: json_string(value.get("dtend")),
        all_day: json_truthy(value.get("all_day")),
        location: json_string(value.get("location")),
        description: json_string(value.get("description")),
        confidence: value.get("confidence").and_then(serde_json::Value::as_f64),
    }
}

/// Extracts the first complete JSON object from a fenced or prose-wrapped
/// model response.
#[must_use]
pub fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed)
        .trim();
    let trimmed = trimmed.strip_suffix("```").unwrap_or(trimmed).trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    (end > start).then(|| &trimmed[start..=end])
}

/// Applies the validation and defaults from `quick-parse` to a model result.
///
/// # Errors
/// Returns [`QuickParseError::MissingStart`] when no start time was produced.
pub fn quick_parse_decision(input: &QuickParseInput) -> Result<QuickParseEvent, QuickParseError> {
    let dtstart = strip_timezone(&input.dtstart);
    if dtstart.trim().is_empty() {
        return Err(QuickParseError::MissingStart);
    }
    let dtend = if input.dtend.trim().is_empty() {
        if input.all_day {
            dtstart.clone()
        } else {
            parse_iso_like(&dtstart).map_or_else(
                || dtstart.clone(),
                |start| CalendarDateTime::from_secs(start.as_secs() + 3_600).format_iso(),
            )
        }
    } else {
        strip_timezone(&input.dtend)
    };
    let confidence = input
        .confidence
        .filter(|value| *value != 0.0)
        .unwrap_or(0.7);
    Ok(QuickParseEvent {
        summary: sanitize_summary(&input.summary, ""),
        dtstart,
        dtend,
        all_day: input.all_day,
        location: strip_trailing_token(&input.location, 200),
        description: strip_trailing_token(&input.description, 2_000),
        confidence,
    })
}

/// Parses a fenced JSON model response and validates it in one step.
///
/// # Errors
/// Returns a [`QuickParseError`] for malformed output or a missing start.
pub fn quick_parse_from_json(
    raw: &str,
    fallback_text: &str,
) -> Result<QuickParseEvent, QuickParseError> {
    let object = extract_json_object(raw).ok_or(QuickParseError::NoJsonObject)?;
    let value: serde_json::Value =
        serde_json::from_str(object).map_err(|_| QuickParseError::InvalidJson)?;
    quick_parse_decision(&quick_parse_input(&value, fallback_text))
}

// ─── T1704 — duplicate-UID pending map ───────────────────────────────────────

/// State of a local row with the same UID during a pull. Local pending writes
/// win over the remote copy, as in `_find_existing_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalWriteState {
    /// No unsent local write.
    Clean,
    /// A local create has not yet been pushed.
    PendingCreate,
    /// A local update has not yet been pushed.
    PendingUpdate,
}

impl LocalWriteState {
    /// Whether a remote event must not overwrite this local row.
    #[must_use]
    pub const fn is_pending(self) -> bool {
        matches!(self, Self::PendingCreate | Self::PendingUpdate)
    }
}

/// One VEVENT returned by the remote calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PulledEvent {
    /// The VEVENT UID (generated by the caller when absent).
    pub uid: String,
    /// Event start, already converted by the caller.
    pub start: EventTime,
    /// Event end, clamped to a positive duration.
    pub end: EventTime,
    /// `SUMMARY`.
    pub summary: String,
    /// State of the matching local row.
    pub local_write: LocalWriteState,
}

/// Result of observing one remote event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullDecision {
    /// Staged in the pending map for upsert.
    Staged,
    /// An earlier event with this UID was replaced by a newer one.
    Replaced,
    /// The local pending write wins; no remote data was applied.
    KeptLocalPending,
}

#[derive(Debug, Clone)]
struct PendingEntry {
    event: PulledEvent,
    observations: usize,
}

/// Accumulates one calendar's pull before the caller commits it. A repeated
/// UID updates the existing entry instead of inserting a second row, but the
/// entry (and its observation count) is retained: a duplicate is data, not
/// something to drop.
#[derive(Debug, Default, Clone)]
pub struct PullTracker {
    pending: BTreeMap<String, PendingEntry>,
    seen_uids: BTreeSet<String>,
    duplicate_count: usize,
    parse_failed: bool,
}

impl PullTracker {
    /// Creates an empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of distinct UIDs currently held in the pending map.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    /// How many times a UID was observed in this batch (zero if unseen).
    #[must_use]
    pub fn observations_for(&self, uid: &str) -> usize {
        self.pending.get(uid).map_or(0, |entry| entry.observations)
    }

    /// Records one VEVENT. Every UID is added to `seen_uids`, even when a
    /// local pending write prevents the remote payload from being applied.
    pub fn observe(&mut self, event: PulledEvent) -> PullDecision {
        self.seen_uids.insert(event.uid.clone());
        if event.local_write.is_pending() {
            return PullDecision::KeptLocalPending;
        }
        if let Some(existing) = self.pending.get_mut(&event.uid) {
            existing.event = event;
            existing.observations += 1;
            self.duplicate_count += 1;
            return PullDecision::Replaced;
        }
        self.pending.insert(
            event.uid.clone(),
            PendingEntry {
                event,
                observations: 1,
            },
        );
        PullDecision::Staged
    }

    /// Records a parse failure. Any failure makes the UID view incomplete, so
    /// the post-sync prune must be skipped.
    pub fn note_parse_failure(&mut self) {
        self.parse_failed = true;
    }

    /// Freezes the tracker into the batch the caller will commit.
    #[must_use]
    pub fn finish(self) -> PullBatch {
        PullBatch {
            upserts: self
                .pending
                .into_values()
                .map(|entry| entry.event)
                .collect(),
            seen_uids: self.seen_uids,
            duplicate_count: self.duplicate_count,
            parse_failed: self.parse_failed,
        }
    }
}

/// The committed result of one calendar's pull.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullBatch {
    /// Upserts, one per UID, holding the latest observed payload.
    pub upserts: Vec<PulledEvent>,
    /// Every UID seen, including duplicates and local-pending skips.
    pub seen_uids: BTreeSet<String>,
    /// Number of repeated UID observations.
    pub duplicate_count: usize,
    /// Whether any VEVENT failed to parse.
    pub parse_failed: bool,
}

/// Whether the prune of vanished remote events is safe for this batch.
#[must_use]
pub fn prune_allowed(parse_failed: bool) -> bool {
    should_prune_window(parse_failed)
}

// ─── T1708 — CalDAV accounts and legacy migration ────────────────────────────

/// A password that never appears in `Debug` output or error messages.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretText(String);

impl SecretText {
    /// Wraps a password (already encrypted by the caller, if applicable).
    #[must_use]
    pub const fn new(value: String) -> Self {
        Self(value)
    }

    /// Reveals the value to the caller that must persist or decrypt it.
    #[must_use]
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SecretText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretText([redacted])")
    }
}

/// The legacy single `caldav` preference row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyCalDavAccount {
    /// Server URL.
    pub url: String,
    /// Login name.
    pub username: String,
    /// Stored (encrypted) password.
    pub password: SecretText,
}

/// One row of the `caldav_accounts` preference list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDavConfigAccount {
    /// Stable account ID used in the calendar-ID hash.
    pub id: String,
    /// User-facing label.
    pub label: String,
    /// Server URL.
    pub url: String,
    /// Login name.
    pub username: String,
    /// Stored (encrypted) password.
    pub password: SecretText,
}

/// The two possible preference keys for CalDAV credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountPrefs {
    /// The `caldav_accounts` key, when present (even if empty).
    pub accounts: Option<Vec<CalDavConfigAccount>>,
    /// The legacy `caldav` key, when present.
    pub legacy: Option<LegacyCalDavAccount>,
}

/// What `_load_caldav_accounts` decided to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountMigration {
    /// The list key was present; all of its rows are kept, legacy untouched.
    AlreadyConfigured(Vec<CalDavConfigAccount>),
    /// The legacy row was converted into one account.
    Migrated(Vec<CalDavConfigAccount>),
    /// Neither key held a usable configuration.
    NotConfigured,
}

/// Migrates the legacy single key without losing any existing account row.
/// The generated ID comes from the caller so this stays deterministic.
#[must_use]
pub fn migrate_accounts(
    prefs: &AccountPrefs,
    mut new_id: impl FnMut() -> String,
) -> AccountMigration {
    if let Some(accounts) = &prefs.accounts {
        return AccountMigration::AlreadyConfigured(accounts.clone());
    }
    let Some(legacy) = &prefs.legacy else {
        return AccountMigration::NotConfigured;
    };
    if legacy.url.trim().is_empty() {
        return AccountMigration::NotConfigured;
    }
    AccountMigration::Migrated(vec![CalDavConfigAccount {
        id: new_id(),
        label: "CalDAV".to_owned(),
        url: legacy.url.clone(),
        username: legacy.username.clone(),
        password: legacy.password.clone(),
    }])
}

/// A credential-free view returned by the accounts API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SafeAccount {
    /// Account ID.
    pub id: String,
    /// Label or URL.
    pub label: String,
    /// Server URL.
    pub url: String,
    /// Login name.
    pub username: String,
    /// Whether a password is stored.
    pub has_password: bool,
}

/// Builds the safe account view used by `GET /config/accounts`.
#[must_use]
pub fn safe_account(account: &CalDavConfigAccount) -> SafeAccount {
    SafeAccount {
        id: account.id.clone(),
        label: if account.label.is_empty() {
            account.url.clone()
        } else {
            account.label.clone()
        },
        url: account.url.clone(),
        username: account.username.clone(),
        has_password: !account.password.reveal().is_empty(),
    }
}

/// Replaces the first account (legacy `POST /config`) while preserving every
/// later row. An empty list gains one freshly identified account.
#[must_use]
pub fn upsert_first_account(
    accounts: &[CalDavConfigAccount],
    url: String,
    username: String,
    password: Option<SecretText>,
    mut new_id: impl FnMut() -> String,
) -> Vec<CalDavConfigAccount> {
    let Some((first, rest)) = accounts.split_first() else {
        return vec![CalDavConfigAccount {
            id: new_id(),
            label: "CalDAV".to_owned(),
            url,
            username,
            password: password.unwrap_or_else(|| SecretText::new(String::new())),
        }];
    };
    let mut updated = first.clone();
    updated.url = url;
    updated.username = username;
    if let Some(password) = password {
        updated.password = password;
    }
    let mut result = vec![updated];
    result.extend_from_slice(rest);
    result
}

/// Removes an account by ID. `None` means no row matched (the route's 404).
#[must_use]
pub fn remove_account(
    accounts: &[CalDavConfigAccount],
    id: &str,
) -> Option<Vec<CalDavConfigAccount>> {
    let kept: Vec<CalDavConfigAccount> = accounts
        .iter()
        .filter(|account| account.id != id)
        .cloned()
        .collect();
    (kept.len() != accounts.len()).then_some(kept)
}

// ─── T1710 — recurring-event reminders ───────────────────────────────────────

/// A note or recurring occurrence that can fire a reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReminderOccurrence {
    /// Stable ping key: the note ID, or the compound UID of an occurrence.
    pub key: String,
    /// Due time in whole seconds since the naive epoch.
    pub due_secs: i64,
}

/// Last ping time per occurrence key, as persisted by `action_ping_notes`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PingState {
    /// ISO-equivalent epoch seconds of the last successful dispatch.
    pub last_ping: BTreeMap<String, i64>,
}

/// The pure result of one note-ping tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PingPlan {
    /// Occurrences that should be dispatched now.
    pub pings: Vec<ReminderOccurrence>,
    /// Keys inside the window but still in the cooldown.
    pub skipped_recent: Vec<String>,
    /// Keys whose cache entries survive this tick.
    pub retained: BTreeSet<String>,
    /// Stale cache entries that may be pruned.
    pub pruned: Vec<String>,
}

/// Decides which reminders fire on a tick, without clock, IO or dispatch.
/// The 90-second window covers the 60-second loop, and the 25-minute
/// cooldown is measured per *occurrence key* so tomorrow's occurrence of the
/// same series can still fire.
#[must_use]
pub fn plan_note_pings(
    occurrences: &[ReminderOccurrence],
    state: &PingState,
    now_secs: i64,
) -> PingPlan {
    let mut pings = Vec::new();
    let mut skipped_recent = Vec::new();
    let mut retained = BTreeSet::new();
    for occurrence in occurrences {
        retained.insert(occurrence.key.clone());
        let delta = occurrence
            .due_secs
            .saturating_sub(now_secs)
            .saturating_abs();
        if delta > NOTE_PING_WINDOW_SECS {
            continue;
        }
        if let Some(last) = state.last_ping.get(&occurrence.key)
            && *last >= now_secs.saturating_sub(REPING_COOLDOWN_SECS)
        {
            skipped_recent.push(occurrence.key.clone());
            continue;
        }
        pings.push(occurrence.clone());
    }
    let pruned = state
        .last_ping
        .keys()
        .filter(|key| !retained.contains(*key))
        .cloned()
        .collect();
    PingPlan {
        pings,
        skipped_recent,
        retained,
        pruned,
    }
}

/// Expands a recurring event into reminder due times, one per occurrence.
/// `minutes_before` is the validated result of [`reminder_minutes`].
#[must_use]
pub fn occurrence_reminders(
    event: &RecurringEvent,
    window: &Window,
    minutes_before: u32,
) -> Vec<ReminderOccurrence> {
    let lead = i64::from(minutes_before) * 60;
    expand_recurrence(event, window)
        .into_iter()
        .filter(|occurrence| !occurrence.is_recurrence || occurrence.uid.contains("::"))
        .map(|occurrence| ReminderOccurrence {
            key: occurrence.uid,
            due_secs: occurrence.start.naive().as_secs() - lead,
        })
        .collect()
}
