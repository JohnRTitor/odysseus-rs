//! Pure calendar decisions and policies, ported from the Python calendar and
//! CalDAV code (`routes/calendar_routes.py`, `src/caldav_sync.py`,
//! `src/caldav_writeback.py`, `src/builtin_actions.py`).
//!
//! Nothing in this module reads a clock, opens a socket, touches a database or
//! generates a random identifier. Every external service is injected: the DNS
//! answers come from a [`Resolver`], new UIDs from a caller-supplied closure,
//! and remote CalDAV operations from [`RemoteCalendar`] / [`RemoteEventHandle`].
//! That makes the security-critical decisions — prune safety, URL hardening,
//! non-raising write-back and EXDATE handling — directly testable.
//!
//! The three invariants that must never regress:
//!
//! 1. A failed or partial parse produces an incomplete UID view;
//!    [`prune_plan`] then returns [`PrunePlan::Skip`], so no event is deleted.
//! 2. A write-back reports failures as data ([`WritebackResult`]) and only
//!    [`apply_writeback_result`] may mutate local state, after a success.
//! 3. Every A/AAAA answer is vetted, redirects are disabled and
//!    `metadata.google.internal` is blocked by [`validate_caldav_url`].

#![deny(missing_docs)]

use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    net::{IpAddr, Ipv4Addr},
    panic::{AssertUnwindSafe, catch_unwind},
};

// ─── Naive civil time ────────────────────────────────────────────────────────

/// A timezone-free civil instant, stored as a day count plus a time of day.
///
/// The SQLite columns are naive; UTC-ness is carried separately by
/// [`EventTime::Utc`]. Representing the two cases as enum variants makes the
/// illegal "all-day but UTC" state unrepresentable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CalendarDateTime {
    day: i64,
    minute: u32,
    second: u32,
}

impl CalendarDateTime {
    /// Builds a validated civil instant. Returns `None` for an invalid date or
    /// an out-of-range time component (Python's `datetime` raises there).
    #[must_use]
    pub fn new(
        year: i64,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Self> {
        if !(1..=12).contains(&month)
            || day < 1
            || day > days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        Some(Self {
            day: days_from_civil(year, month, day),
            minute: hour * 60 + minute,
            second,
        })
    }

    /// Midnight on the given civil date.
    #[must_use]
    pub fn from_ymd(year: i64, month: u32, day: u32) -> Option<Self> {
        Self::new(year, month, day, 0, 0, 0)
    }

    /// Rebuilds an instant from whole seconds since the civil epoch.
    #[must_use]
    pub fn from_secs(secs: i64) -> Self {
        let day = secs.div_euclid(86_400);
        let rest = secs.rem_euclid(86_400);
        Self {
            day,
            minute: u32::try_from(rest / 60).unwrap_or(0),
            second: u32::try_from(rest % 60).unwrap_or(0),
        }
    }

    /// Whole seconds since the civil epoch, for duration arithmetic.
    #[must_use]
    pub const fn as_secs(self) -> i64 {
        self.day * 86_400 + self.minute as i64 * 60 + self.second as i64
    }

    /// Adds whole civil days.
    #[must_use]
    pub fn add_days(self, days: i64) -> Self {
        Self {
            day: self.day.saturating_add(days),
            minute: self.minute,
            second: self.second,
        }
    }

    /// Adds whole months, keeping the day of month when it exists. A month
    /// where that day does not exist (e.g. 31 January + 1 month) yields `None`,
    /// matching `dateutil`'s behaviour of skipping such occurrences.
    #[must_use]
    pub fn add_months(self, months: i64) -> Option<Self> {
        let (year, month, day) = self.ymd();
        let index = year * 12 + i64::from(month) - 1 + months;
        let new_year = index.div_euclid(12);
        let new_month = u32::try_from(index.rem_euclid(12) + 1).unwrap_or(1);
        if day > days_in_month(new_year, new_month) {
            return None;
        }
        Self::new(
            new_year,
            new_month,
            day,
            self.minute / 60,
            self.minute % 60,
            self.second,
        )
    }

    /// Adds whole years, skipping 29 February in non-leap years.
    #[must_use]
    pub fn add_years(self, years: i64) -> Option<Self> {
        let (year, month, day) = self.ymd();
        Self::new(
            year.saturating_add(years),
            month,
            day,
            self.minute / 60,
            self.minute % 60,
            self.second,
        )
    }

    /// `(year, month, day)` in the proleptic Gregorian calendar.
    #[must_use]
    pub fn ymd(self) -> (i64, u32, u32) {
        civil_from_days(self.day)
    }

    /// ISO weekday: 1 = Monday through 7 = Sunday.
    #[must_use]
    pub fn weekday(self) -> u32 {
        u32::try_from((self.day + 3).rem_euclid(7)).unwrap_or(0) + 1
    }

    /// Python's `datetime.isoformat()`: `YYYY-MM-DDTHH:MM:SS`.
    #[must_use]
    pub fn format_iso(self) -> String {
        let (year, month, day) = self.ymd();
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
            self.minute / 60,
            self.minute % 60,
            self.second
        )
    }

    /// The `YYYY-MM-DDTHH:MM` key used for compound UIDs and EXDATE matching.
    #[must_use]
    pub fn format_key(self) -> String {
        let (year, month, day) = self.ymd();
        format!(
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}",
            self.minute / 60,
            self.minute % 60
        )
    }

    /// Python's `%Y-%m-%d` formatting.
    #[must_use]
    pub fn format_date(self) -> String {
        let (year, month, day) = self.ymd();
        format!("{year:04}-{month:02}-{day:02}")
    }

    /// Python's `%Y%m%d` formatting.
    #[must_use]
    pub fn format_compact_date(self) -> String {
        let (year, month, day) = self.ymd();
        format!("{year:04}{month:02}{day:02}")
    }

    /// Python's `%Y%m%dT%H%M%S` formatting.
    #[must_use]
    pub fn format_compact(self) -> String {
        let (year, month, day) = self.ymd();
        format!(
            "{year:04}{month:02}{day:02}T{:02}{:02}{:02}",
            self.minute / 60,
            self.minute % 60,
            self.second
        )
    }
}

/// Howard Hinnant's `days_from_civil`, used by every date helper here.
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if month > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    (
        y + i64::from(month <= 2),
        u32::try_from(month).unwrap_or(0),
        u32::try_from(day).unwrap_or(0),
    )
}

/// Number of days in a civil month (1-based).
fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// ─── Event time (all-day vs UTC vs floating) ─────────────────────────────────

/// How an event's start or end is interpreted, mirroring the DB's `all_day`
/// and `is_utc` columns without allowing their invalid combinations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EventTime {
    /// A date-only event; the inner instant is midnight of that date.
    AllDay(CalendarDateTime),
    /// A naive instant that represents UTC; serializers append `Z`.
    Utc(CalendarDateTime),
    /// A legacy naive "floating" instant with no timezone semantics.
    Floating(CalendarDateTime),
}

impl EventTime {
    /// The underlying naive value, used for duration and overlap checks.
    #[must_use]
    pub const fn naive(self) -> CalendarDateTime {
        match self {
            Self::AllDay(value) | Self::Utc(value) | Self::Floating(value) => value,
        }
    }

    /// True for a date-only event.
    #[must_use]
    pub const fn is_all_day(self) -> bool {
        matches!(self, Self::AllDay(_))
    }

    /// True for a naive-UTC instant.
    #[must_use]
    pub const fn is_utc(self) -> bool {
        matches!(self, Self::Utc(_))
    }

    /// Rebuilds the same kind of value at a different instant.
    #[must_use]
    pub fn at(self, value: CalendarDateTime) -> Self {
        match self {
            Self::AllDay(_) => Self::AllDay(value),
            Self::Utc(_) => Self::Utc(value),
            Self::Floating(_) => Self::Floating(value),
        }
    }

    /// Python's API serializer: `YYYY-MM-DD` for all-day, ISO plus `Z` for UTC.
    #[must_use]
    pub fn format_api(self) -> String {
        match self {
            Self::AllDay(value) => value.format_date(),
            Self::Utc(value) => format!("{}Z", value.format_iso()),
            Self::Floating(value) => value.format_iso(),
        }
    }

    /// The RFC 5545 property parameters needed for this value, if any.
    #[must_use]
    pub fn ics_parameter(self) -> Option<&'static str> {
        match self {
            Self::AllDay(_) => Some(";VALUE=DATE"),
            Self::Utc(_) | Self::Floating(_) => None,
        }
    }

    /// The RFC 5545 value, with a trailing `Z` only for UTC instants.
    #[must_use]
    pub fn format_ics(self) -> String {
        match self {
            Self::AllDay(value) => value.format_compact_date(),
            Self::Utc(value) => format!("{}Z", value.format_compact()),
            Self::Floating(value) => value.format_compact(),
        }
    }
}

/// Normalises an imported end so the event has a positive duration.
///
/// Some exporters write `DTEND == DTSTART` for a single-day all-day event.
/// Stored verbatim, the overlap filter (`dtstart < end AND dtend > start`)
/// silently hides it. Python defaults to one day for all-day and one hour
/// otherwise; this is that clamp.
#[must_use]
pub fn ensure_positive_duration(start: EventTime, end: EventTime) -> EventTime {
    if end.naive().as_secs() > start.naive().as_secs() {
        return end;
    }
    let span = if start.is_all_day() { 86_400 } else { 3600 };
    start.at(CalendarDateTime::from_secs(start.naive().as_secs() + span))
}

/// Parses an ICS `DTSTART` / `DTEND` value.
///
/// `VALUE=DATE` (or a date-only value) becomes [`EventTime::AllDay`], a
/// trailing `Z` or numeric UTC offset becomes [`EventTime::Utc`], and a
/// floating value stays [`EventTime::Floating`]. A `TZID` cannot be resolved
/// without a zone database, so such a value is kept floating rather than
/// silently shifted.
#[must_use]
pub fn parse_ics_time(value: &str, parameters: &[String]) -> Option<EventTime> {
    let value = value.trim();
    let is_date = parameters
        .iter()
        .any(|p| p.eq_ignore_ascii_case("VALUE=DATE") || p.starts_with("VALUE=DATE"));
    if is_date {
        return parse_date_only(value).map(EventTime::AllDay);
    }
    if let Some(date) = parse_date_only(value) {
        return Some(EventTime::AllDay(date));
    }
    if value.len() < 15 {
        return None;
    }
    let (body, zone) = if value.ends_with(['Z', 'z']) {
        (&value[..value.len() - 1], TimeZoneMark::Utc)
    } else if value.len() >= 19 && matches!(value.as_bytes()[value.len() - 5], b'+' | b'-') {
        let (body, offset) = value.split_at(value.len() - 5);
        let sign = if offset.starts_with('-') { -1 } else { 1 };
        let hours = i64::from(digits(&offset[1..3])?) * 60;
        let minutes = i64::from(digits(&offset[3..5])?);
        (body, TimeZoneMark::Offset(sign * (hours + minutes)))
    } else {
        (value, TimeZoneMark::Floating)
    };
    let compact = body.replace(['-', ':', 'T', 't'], "");
    let (date, time) = if compact.len() == 14 || compact.len() == 12 {
        (&compact[..8], &compact[8..])
    } else {
        return None;
    };
    let year = i64::from(digits(&date[..4])?);
    let month = digits(&date[4..6])?;
    let day = digits(&date[6..8])?;
    let hour = digits(&time[0..2])?;
    let minute = digits(&time[2..4])?;
    let second = if time.len() >= 6 {
        digits(&time[4..6])?
    } else {
        0
    };
    let instant = CalendarDateTime::new(year, month, day, hour, minute, second)?;
    match zone {
        TimeZoneMark::Utc => Some(EventTime::Utc(instant)),
        TimeZoneMark::Offset(minutes) => Some(EventTime::Utc(CalendarDateTime::from_secs(
            instant.as_secs() - minutes * 60,
        ))),
        TimeZoneMark::Floating => Some(EventTime::Floating(instant)),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimeZoneMark {
    Floating,
    Utc,
    Offset(i64),
}

fn parse_date_only(value: &str) -> Option<CalendarDateTime> {
    let compact = if value.len() == 10 && value.as_bytes()[4] == b'-' {
        value.replace('-', "")
    } else {
        value.to_owned()
    };
    if compact.len() != 8 {
        return None;
    }
    CalendarDateTime::from_ymd(
        i64::from(digits(&compact[0..4])?),
        digits(&compact[4..6])?,
        digits(&compact[6..8])?,
    )
}

fn parse_key(value: &str) -> Option<CalendarDateTime> {
    let compact = value.replace(['-', 'T', ':'], "");
    let (date, time) = if compact.len() >= 12 {
        (&compact[..8], &compact[8..])
    } else {
        return parse_date_only(value);
    };
    let hour = digits(&time[0..2])?;
    let minute = digits(&time[2..4])?;
    let second = if time.len() >= 6 {
        digits(&time[4..6])?
    } else {
        0
    };
    CalendarDateTime::new(
        i64::from(digits(&date[0..4])?),
        digits(&date[4..6])?,
        digits(&date[6..8])?,
        hour,
        minute,
        second,
    )
}

fn digits(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// The naive value matching how `import_ics` stores `CalendarEvent.dtstart`.
#[must_use]
pub fn ics_naive_dtstart(value: EventTime) -> CalendarDateTime {
    value.naive()
}

// ─── T1701 — RRULE expansion, EXDATE, all-day vs UTC ─────────────────────────

/// How often a recurrence repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frequency {
    /// Every `interval` days.
    Daily,
    /// Every `interval` weeks, optionally restricted by `BYDAY`.
    Weekly,
    /// Every `interval` months on the original day of month.
    Monthly,
    /// Every `interval` years on the original month and day.
    Yearly,
}

/// Why an RRULE could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RRuleError {
    /// The rule string was empty or malformed.
    Invalid(String),
    /// A required component such as `FREQ` was missing.
    MissingFrequency,
}

impl fmt::Display for RRuleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(why) => write!(f, "invalid rrule: {why}"),
            Self::MissingFrequency => f.write_str("rrule is missing FREQ"),
        }
    }
}

impl std::error::Error for RRuleError {}

/// The parsed subset of RFC 5545 recurrence rules that the Python port uses.
///
/// Unsupported keys are rejected so a malformed rule falls back to the base
/// event instead of silently producing an infinite series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RRule {
    /// Repeats per [`Frequency`] interval.
    pub frequency: Frequency,
    /// Positive interval between repeats; `INTERVAL=1` when absent.
    pub interval: u32,
    /// Inclusive occurrence cap (`COUNT`).
    pub count: Option<usize>,
    /// Inclusive end (`UNTIL`), with a trailing `Z` stripped for naive starts.
    pub until: Option<CalendarDateTime>,
    /// ISO weekdays from `BYDAY` (1 = Monday .. 7 = Sunday).
    pub byday: Vec<u32>,
    /// Signed days of month from `BYMONTHDAY`.
    pub bymonthday: Vec<i32>,
}

impl RRule {
    /// Parses a rule such as `FREQ=WEEKLY;BYDAY=MO,WE;UNTIL=20240105T090000Z`.
    ///
    /// # Errors
    /// Returns [`RRuleError`] for an empty rule, a missing `FREQ`, an unknown
    /// key, an invalid number, or an unparseable `UNTIL` / `BYDAY` value.
    pub fn parse(raw: &str) -> Result<Self, RRuleError> {
        let mut frequency = None;
        let mut interval = 1_u32;
        let mut count = None;
        let mut until = None;
        let mut byday = Vec::new();
        let mut bymonthday = Vec::new();
        for part in raw.split(';') {
            let Some((key, value)) = part.split_once('=') else {
                return Err(RRuleError::Invalid(part.to_owned()));
            };
            let number = || {
                value
                    .parse::<u32>()
                    .map_err(|_| RRuleError::Invalid(value.to_owned()))
            };
            match key.to_ascii_uppercase().as_str() {
                "FREQ" => {
                    frequency = Some(match value.to_ascii_uppercase().as_str() {
                        "DAILY" => Frequency::Daily,
                        "WEEKLY" => Frequency::Weekly,
                        "MONTHLY" => Frequency::Monthly,
                        "YEARLY" => Frequency::Yearly,
                        _ => return Err(RRuleError::Invalid(value.to_owned())),
                    });
                }
                "INTERVAL" => interval = number()?,
                "COUNT" => count = Some(number()? as usize),
                "UNTIL" => {
                    until = Some(
                        parse_until(value).ok_or_else(|| RRuleError::Invalid(value.to_owned()))?,
                    );
                }
                "BYDAY" => {
                    for token in value.split(',') {
                        let count = token.chars().count();
                        let weekday = token
                            .chars()
                            .skip(count.saturating_sub(2))
                            .collect::<String>()
                            .to_ascii_uppercase();
                        let index = match weekday.as_str() {
                            "MO" => 1,
                            "TU" => 2,
                            "WE" => 3,
                            "TH" => 4,
                            "FR" => 5,
                            "SA" => 6,
                            "SU" => 7,
                            _ => return Err(RRuleError::Invalid(value.to_owned())),
                        };
                        byday.push(index);
                    }
                }
                "BYMONTHDAY" => {
                    for token in value.split(',') {
                        bymonthday.push(
                            token
                                .parse::<i32>()
                                .map_err(|_| RRuleError::Invalid(value.to_owned()))?,
                        );
                    }
                }
                other => return Err(RRuleError::Invalid(other.to_owned())),
            }
        }
        if interval == 0 {
            return Err(RRuleError::Invalid("INTERVAL must be positive".to_owned()));
        }
        let Some(frequency) = frequency else {
            return Err(RRuleError::MissingFrequency);
        };
        byday.sort_unstable();
        byday.dedup();
        Ok(Self {
            frequency,
            interval,
            count,
            until,
            byday,
            bymonthday,
        })
    }
}

fn parse_until(value: &str) -> Option<CalendarDateTime> {
    let naive = if value.ends_with(['Z', 'z']) {
        &value[..value.len() - 1]
    } else {
        value
    };
    parse_key(naive).or_else(|| parse_compact_until(naive))
}

fn parse_compact_until(value: &str) -> Option<CalendarDateTime> {
    if value.len() == 8 {
        return parse_date_only(value);
    }
    if value.len() < 12 {
        return None;
    }
    let (date, time) = value.split_at(8);
    CalendarDateTime::new(
        i64::from(digits(&date[0..4])?),
        digits(&date[4..6])?,
        digits(&date[6..8])?,
        digits(&time[0..2])?,
        digits(&time[2..4])?,
        if time.len() >= 6 {
            digits(&time[4..6])?
        } else {
            0
        },
    )
}

/// Shared metadata for an event on each side of the ICS boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventFields {
    /// `SUMMARY` (and the API's `summary`).
    pub summary: String,
    /// `DESCRIPTION`.
    pub description: String,
    /// `LOCATION`.
    pub location: String,
    /// Tag/category such as `work`.
    pub event_type: Option<String>,
    /// `low` / `normal` / `high` / `critical`.
    pub importance: String,
    /// Raw recurrence rule, empty for a one-off event.
    pub rrule: String,
}

/// Inclusive query window for recurrence expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    /// Start of the window (inclusive).
    pub start: CalendarDateTime,
    /// End of the window (exclusive).
    pub end: CalendarDateTime,
}

/// A stored event with recurrence metadata, as consumed by [`expand_recurrence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringEvent {
    /// Series UID; occurrences get `uid::suffix`.
    pub uid: String,
    /// Shared event metadata.
    pub fields: EventFields,
    /// Series start.
    pub start: EventTime,
    /// Series end; the duration is copied to every occurrence.
    pub end: EventTime,
    /// Exdate strings in the API's `YYYY-MM-DD[THH:MM]` form.
    pub exdates: Vec<String>,
}

/// One expanded occurrence (or the unchanged base event).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occurrence {
    /// Compound UID for a recurrence, base UID otherwise.
    pub uid: String,
    /// UID of the series this occurrence belongs to.
    pub series_uid: String,
    /// Shared event metadata.
    pub fields: EventFields,
    /// Occurrence start.
    pub start: EventTime,
    /// Occurrence end.
    pub end: EventTime,
    /// True for a generated occurrence, false for the base event fallback.
    pub is_recurrence: bool,
    /// True when the 1000-occurrence cap was hit.
    pub truncated: bool,
}

/// Python's `_RRULE_EXPANSION_LIMIT`.
pub const RRULE_EXPANSION_LIMIT: usize = 1000;

/// Extracts the series UID from a compound occurrence UID.
///
/// # Errors
/// Returns [`RRuleError::Invalid`] for an empty UID or one starting with `::`.
pub fn resolve_base_uid(uid: &str) -> Result<&str, RRuleError> {
    if uid.is_empty() {
        return Err(RRuleError::Invalid("empty uid".to_owned()));
    }
    let Some((base, _)) = uid.split_once("::") else {
        return Ok(uid);
    };
    if base.is_empty() {
        return Err(RRuleError::Invalid(
            "malformed compound UID: missing base before ::".to_owned(),
        ));
    }
    Ok(base)
}

/// The EXDATE key Python derives from a compound occurrence UID.
#[must_use]
pub fn occurrence_exdate_key(uid: &str, all_day: bool) -> String {
    let Some((_, suffix)) = uid.split_once("::") else {
        return String::new();
    };
    let width = if all_day { 10 } else { 16 };
    suffix.chars().take(width).collect()
}

fn exdate_keys(raw: &[String], all_day: bool) -> HashSet<String> {
    raw.iter()
        .filter_map(|value| {
            let prefix: String = value.chars().take(if all_day { 10 } else { 16 }).collect();
            if all_day {
                parse_date_only(&prefix).map(CalendarDateTime::format_date)
            } else {
                parse_key(&prefix).map(CalendarDateTime::format_key)
            }
        })
        .collect()
}

/// Expands one event into the occurrences overlapping `window`.
///
/// This mirrors `routes/calendar_routes.py:_expand_rrule`: the scan starts at
/// `window.start - duration` so multi-day events that begin earlier are kept;
/// the end bound is exclusive; EXDATE values are compared as `YYYY-MM-DD` for
/// all-day events and `YYYY-MM-DDTHH:MM` otherwise; a malformed rule degrades
/// to the base event only when that event overlaps the window.
#[must_use]
pub fn expand_recurrence(event: &RecurringEvent, window: &Window) -> Vec<Occurrence> {
    let base = || Occurrence {
        uid: event.uid.clone(),
        series_uid: event.uid.clone(),
        fields: event.fields.clone(),
        start: event.start,
        end: event.end,
        is_recurrence: false,
        truncated: false,
    };
    if event.fields.rrule.trim().is_empty() {
        return vec![base()];
    }
    let Ok(rule) = RRule::parse(&event.fields.rrule) else {
        if event.start.naive().as_secs() < window.end.as_secs()
            && event.end.naive().as_secs() > window.start.as_secs()
        {
            return vec![base()];
        }
        return Vec::new();
    };
    let duration = event.end.naive().as_secs() - event.start.naive().as_secs();
    let scan_from = window.start.as_secs().saturating_sub(duration);
    let exdates = exdate_keys(&event.exdates, event.start.is_all_day());
    let mut results = Vec::new();
    let mut truncated = false;
    for candidate in recurrence_candidates(event, &rule, window.end.as_secs()) {
        if candidate.as_secs() < scan_from {
            continue;
        }
        if candidate.as_secs() >= window.end.as_secs() {
            break;
        }
        let occ_end = candidate.as_secs().saturating_add(duration);
        if occ_end <= window.start.as_secs() {
            continue;
        }
        if results.len() >= RRULE_EXPANSION_LIMIT {
            truncated = true;
            break;
        }
        let suffix = if event.start.is_all_day() {
            candidate.format_date()
        } else {
            candidate.format_key()
        };
        if exdates.contains(&suffix) {
            continue;
        }
        results.push(Occurrence {
            uid: format!("{}::{}", event.uid, suffix),
            series_uid: event.uid.clone(),
            fields: event.fields.clone(),
            start: event.start.at(candidate),
            end: event.start.at(CalendarDateTime::from_secs(occ_end)),
            is_recurrence: true,
            truncated: false,
        });
    }
    if truncated {
        for occurrence in &mut results {
            occurrence.truncated = true;
        }
    }
    results
}

fn recurrence_candidates(
    event: &RecurringEvent,
    rule: &RRule,
    end_secs: i64,
) -> Vec<CalendarDateTime> {
    const MAX_CANDIDATES: usize = 200_000;
    let start = event.start.naive();
    let mut candidates = Vec::new();
    let step = i64::from(rule.interval);
    match rule.frequency {
        Frequency::Daily => {
            let mut current = start;
            while current.as_secs() < end_secs && candidates.len() < MAX_CANDIDATES {
                if rule_matches(current, rule) {
                    candidates.push(current);
                }
                current = current.add_days(step);
            }
        }
        Frequency::Weekly => {
            if rule.byday.is_empty() {
                let mut current = start;
                while current.as_secs() < end_secs && candidates.len() < MAX_CANDIDATES {
                    if rule_matches(current, rule) {
                        candidates.push(current);
                    }
                    current = current.add_days(step * 7);
                }
            } else {
                let week_start = start.add_days(-i64::from(start.weekday() - 1));
                let mut week = week_start;
                let mut index = 0_i64;
                while week.as_secs() < end_secs && candidates.len() < MAX_CANDIDATES {
                    if index % step == 0 {
                        for weekday in &rule.byday {
                            let candidate = week.add_days(i64::from(*weekday - 1));
                            if candidate.as_secs() >= start.as_secs()
                                && candidate.as_secs() < end_secs
                                && rule_matches(candidate, rule)
                            {
                                candidates.push(candidate);
                            }
                        }
                    }
                    week = week.add_days(7);
                    index += 1;
                }
            }
        }
        Frequency::Monthly => {
            let mut index = 0_i64;
            while candidates.len() < MAX_CANDIDATES {
                let Some(candidate) = start.add_months(index * step) else {
                    break;
                };
                if candidate.as_secs() >= end_secs {
                    break;
                }
                if candidate.as_secs() >= start.as_secs() && rule_matches(candidate, rule) {
                    candidates.push(candidate);
                }
                index += 1;
            }
        }
        Frequency::Yearly => {
            let mut index = 0_i64;
            while candidates.len() < MAX_CANDIDATES {
                let Some(candidate) = start.add_years(index * step) else {
                    break;
                };
                if candidate.as_secs() >= end_secs {
                    break;
                }
                if candidate.as_secs() >= start.as_secs() && rule_matches(candidate, rule) {
                    candidates.push(candidate);
                }
                index += 1;
            }
        }
    }
    if let Some(until) = rule.until {
        let bound = until.as_secs();
        candidates.retain(|candidate| candidate.as_secs() <= bound);
    }
    if let Some(count) = rule.count {
        candidates.truncate(count);
    }
    candidates
}

fn rule_matches(candidate: CalendarDateTime, rule: &RRule) -> bool {
    if !rule.bymonthday.is_empty() {
        let (_, _, day) = candidate.ymd();
        let matches = rule.bymonthday.iter().any(|wanted| {
            if *wanted > 0 {
                i64::from(*wanted) == i64::from(day)
            } else {
                let last = i64::from(days_in_month(candidate.ymd().0, candidate.ymd().1));
                last + i64::from(*wanted) + 1 == i64::from(day)
            }
        });
        if !matches {
            return false;
        }
    }
    true
}

// ─── T1702 — ICS import/export and sanitised filename ────────────────────────

/// Escapes a value for an RFC 5545 `TEXT` field.
///
/// Backslash is replaced first so the escapes added afterwards are not
/// re-escaped; newlines (all three forms) become the literal `\n`.
#[must_use]
pub fn ics_escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace(['\n', '\r'], "\\n")
}

/// Reverses [`ics_escape`] for imported text values.
#[must_use]
pub fn ics_unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'N') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// Python's `_safe_ics_filename`: replace anything outside ASCII
/// alphanumerics, dot, underscore and hyphen, trim separators, cap at 128
/// characters and append `.ics`.
#[must_use]
pub fn safe_ics_filename(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let stem = replaced.trim_matches(|ch| matches!(ch, '.' | '_' | '-'));
    let stem: String = stem.chars().take(128).collect();
    if stem.is_empty() {
        return "calendar.ics".to_owned();
    }
    format!("{stem}.ics")
}

/// Python's import target calendar name: explicit name, else the upload
/// filename (with `.ics` removed and underscores turned into spaces), else
/// `Imported`; control characters are stripped and the result capped at 120
/// characters.
#[must_use]
pub fn import_display_name(calendar_name: &str, filename: Option<&str>) -> String {
    let trimmed = calendar_name.trim();
    let raw = if trimmed.is_empty() {
        let stem = filename.unwrap_or("").replace(".ics", "").replace('_', " ");
        let stem = stem.trim();
        if stem.is_empty() {
            "Imported".to_owned()
        } else {
            stem.to_owned()
        }
    } else {
        trimmed.to_owned()
    };
    let filtered: String = raw
        .chars()
        .filter(|ch| python_printable(*ch))
        .take(120)
        .collect();
    if filtered.is_empty() {
        "Imported".to_owned()
    } else {
        filtered
    }
}

fn python_printable(ch: char) -> bool {
    if ch.is_control() {
        return false;
    }
    if ch.is_whitespace() && ch != ' ' {
        return false;
    }
    !matches!(ch, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// An event already stored in the target calendar, used for import dedup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingEvent {
    /// The stored naive `dtstart`.
    pub start: CalendarDateTime,
    /// The stored naive `dtend`, used to repair a zero-duration row.
    pub end: CalendarDateTime,
    /// The stored summary (case-sensitive, as in Python).
    pub summary: String,
}

/// A parsed and clamped VEVENT ready for insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedEvent {
    /// Fresh, owner-scoped UID supplied by the caller.
    pub uid: String,
    /// The UID inside the file, used only for dedup diagnostics.
    pub source_uid: Option<String>,
    /// Shared event metadata.
    pub fields: EventFields,
    /// Parsed start.
    pub start: EventTime,
    /// Parsed and clamped end.
    pub end: EventTime,
}

/// Outcome of a pure ICS import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResult {
    /// Sanitised target calendar name.
    pub calendar: String,
    /// Events to insert.
    pub events: Vec<ImportedEvent>,
    /// Number of events skipped (missing start or duplicate).
    pub skipped: usize,
    /// Number of existing rows whose non-positive duration was repaired.
    pub repaired: usize,
}

/// Parses an ICS document without IO.
///
/// `new_uid` is injected so no UUID generator or clock is touched here.
/// Dedup is against the supplied `existing` rows only, scoped to the target
/// calendar by the caller (as the Python import is).
#[must_use]
pub fn import_ics<F: FnMut() -> String>(
    text: &str,
    calendar_name: &str,
    filename: Option<&str>,
    existing: &[ExistingEvent],
    mut new_uid: F,
) -> ImportResult {
    let calendar = import_display_name(calendar_name, filename);
    let lines = unfold_ics(text);
    let mut events = Vec::new();
    let mut skipped = 0;
    let mut repaired = 0;
    let mut current: Option<RawEvent> = None;
    for line in &lines {
        if line.eq_ignore_ascii_case("BEGIN:VEVENT") {
            current = Some(RawEvent::default());
            continue;
        }
        if line.eq_ignore_ascii_case("END:VEVENT") {
            let Some(raw) = current.take() else {
                continue;
            };
            let Some(start) = raw.dtstart else {
                skipped += 1;
                continue;
            };
            let end = raw.dtend.unwrap_or_else(|| {
                let span = if start.is_all_day() { 86_400 } else { 3600 };
                start.at(CalendarDateTime::from_secs(start.naive().as_secs() + span))
            });
            let end = ensure_positive_duration(start, end);
            let source_uid = raw.uid.filter(|uid| !uid.is_empty());
            let duplicate = existing.iter().find(|row| {
                row.start == ics_naive_dtstart(start) && row.summary == raw.fields.summary
            });
            if source_uid.is_some()
                && let Some(duplicate) = duplicate
            {
                if duplicate.end.as_secs() <= duplicate.start.as_secs() {
                    repaired += 1;
                }
                skipped += 1;
                continue;
            }
            events.push(ImportedEvent {
                uid: new_uid(),
                source_uid,
                fields: raw.fields,
                start,
                end,
            });
            continue;
        }
        let Some(raw) = current.as_mut() else {
            continue;
        };
        let Some((name, parameters, value)) = parse_property(line) else {
            continue;
        };
        match name.as_str() {
            "DTSTART" => raw.dtstart = parse_ics_time(&value, &parameters),
            "DTEND" => raw.dtend = parse_ics_time(&value, &parameters),
            "UID" => raw.uid = Some(ics_unescape(&value)),
            "SUMMARY" => raw.fields.summary = ics_unescape(&value),
            "DESCRIPTION" => raw.fields.description = ics_unescape(&value),
            "LOCATION" => raw.fields.location = ics_unescape(&value),
            "RRULE" => raw.fields.rrule = value,
            _ => {}
        }
    }
    ImportResult {
        calendar,
        events,
        skipped,
        repaired,
    }
}

#[derive(Debug, Default)]
struct RawEvent {
    dtstart: Option<EventTime>,
    dtend: Option<EventTime>,
    uid: Option<String>,
    fields: EventFields,
}

/// RFC 5545 line folding: a continuation starts with a space or tab, which is
/// removed before the lines are joined.
fn unfold_ics(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for raw in text.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let (Some(continuation), Some(previous)) =
            (line.strip_prefix([' ', '\t']), lines.last_mut())
        {
            previous.push_str(continuation);
        } else {
            lines.push(line.to_owned());
        }
    }
    lines
}

/// Splits an unfolded property into an upper-case name, its parameters and
/// its value.
fn parse_property(line: &str) -> Option<(String, Vec<String>, String)> {
    let colon = line.find(':')?;
    let head = &line[..colon];
    let value = &line[colon + 1..];
    let mut pieces = head.split(';');
    let name = pieces.next()?.to_ascii_uppercase();
    Some((name, pieces.map(str::to_owned).collect(), value.to_owned()))
}

/// An event to serialise as a `VEVENT` in an exported calendar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportEvent {
    /// Stable UID.
    pub uid: String,
    /// Shared metadata, including an optional RRULE.
    pub fields: EventFields,
    /// Start.
    pub start: EventTime,
    /// End.
    pub end: EventTime,
}

/// Serialises a calendar to the exact CRLF-joined form used by the Python
/// export route (no trailing newline).
#[must_use]
pub fn export_ics(calendar_name: &str, events: &[ExportEvent]) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "VERSION:2.0".to_owned(),
        "PRODID:-//Odysseus//Calendar//EN".to_owned(),
        format!("X-WR-CALNAME:{}", ics_escape(calendar_name)),
    ];
    for event in events {
        lines.push("BEGIN:VEVENT".to_owned());
        lines.push(format!("UID:{}", event.uid));
        lines.push(format!("SUMMARY:{}", ics_escape(&event.fields.summary)));
        lines.push(format!(
            "DTSTART{}:{}",
            event.start.ics_parameter().unwrap_or(""),
            event.start.format_ics()
        ));
        lines.push(format!(
            "DTEND{}:{}",
            event.end.ics_parameter().unwrap_or(""),
            event.end.format_ics()
        ));
        if !event.fields.description.is_empty() {
            lines.push(format!(
                "DESCRIPTION:{}",
                ics_escape(&event.fields.description)
            ));
        }
        if !event.fields.location.is_empty() {
            lines.push(format!("LOCATION:{}", ics_escape(&event.fields.location)));
        }
        if !event.fields.rrule.is_empty() {
            lines.push(format!("RRULE:{}", event.fields.rrule));
        }
        lines.push("END:VEVENT".to_owned());
    }
    lines.push("END:VCALENDAR".to_owned());
    lines.join("\r\n")
}

// ─── T1705 — prune safety ────────────────────────────────────────────────────

/// The safe outcome of a post-sync prune.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrunePlan {
    /// Delete precisely these stale UIDs.
    Delete {
        /// UIDs present in the local window but absent from a complete read.
        stale_uids: Vec<String>,
    },
    /// Delete nothing: the server view was incomplete.
    Skip,
}

/// Whether the prune is safe for this read.
///
/// An empty `seen_uids` is safe only when the read itself succeeded: an empty
/// but complete window is genuinely empty, while an empty set after a parse
/// failure would match every row and wipe the window. The decision therefore
/// depends on `parse_failed` alone.
#[must_use]
pub fn should_prune_window(parse_failed: bool) -> bool {
    !parse_failed
}

/// Plans a prune over the locally cached UIDs.
///
/// `parse_failed` covers total and partial failures. Either way a UID missing
/// from `seen_uids` may still exist upstream; the only safe action is to skip
/// the entire prune, keeping the local copies.
#[must_use]
pub fn prune_plan(
    local_uids: &[String],
    seen_uids: &BTreeSet<String>,
    parse_failed: bool,
) -> PrunePlan {
    if parse_failed {
        return PrunePlan::Skip;
    }
    let stale_uids = local_uids
        .iter()
        .filter(|uid| !seen_uids.contains(*uid))
        .cloned()
        .collect();
    PrunePlan::Delete { stale_uids }
}

// ─── T1707 — CalDAV URL hardening ────────────────────────────────────────────

/// Environment variable a caller must set to allow private CalDAV IPs.
pub const ALLOW_PRIVATE_CALDAV_ENV: &str = "ODYSSEUS_ALLOW_PRIVATE_CALDAV";

/// Hosts rejected by exact name in `caldav_sync.py`.
pub const BLOCKED_CALDAV_HOSTS: [&str; 4] = [
    "localhost",
    "localhost.",
    "ip6-localhost",
    "metadata.google.internal",
];

/// Pure interpretation of the explicit private-IP opt-in flag.
///
/// The caller reads the environment; this function never does. Python accepts
/// `1`, `true` and `yes` case-insensitively and nothing else.
#[must_use]
pub fn private_allowed_from_env_value(value: &str) -> bool {
    matches!(value.to_lowercase().as_str(), "1" | "true" | "yes")
}

/// Why a CalDAV URL was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalDavUrlError {
    /// Empty or whitespace-only input.
    Empty,
    /// Scheme was not `http` or `https`.
    InvalidScheme,
    /// No host in the authority.
    MissingHost,
    /// Credentials were embedded in the URL.
    CredentialsInUrl,
    /// A fragment was present.
    FragmentNotAllowed,
    /// Port was not a valid `u16`.
    InvalidPort,
    /// A blocked host name or disallowed IP address.
    BlockedHost,
    /// Resolution failed or produced no A/AAAA answers.
    Unresolved,
    /// A private address was found without the explicit flag.
    PrivateAddress,
}

impl fmt::Display for CalDavUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Empty => "CalDAV URL is required",
            Self::InvalidScheme => "CalDAV URL must start with http:// or https://",
            Self::MissingHost => "CalDAV URL must include a host",
            Self::CredentialsInUrl => {
                "Put CalDAV credentials in the username/password fields, not the URL"
            }
            Self::FragmentNotAllowed => "CalDAV URL fragments are not allowed",
            Self::InvalidPort => "CalDAV URL has an invalid port",
            Self::BlockedHost => "CalDAV URL host is not allowed",
            Self::Unresolved => "CalDAV URL host does not resolve",
            Self::PrivateAddress => "Private CalDAV IPs require ODYSSEUS_ALLOW_PRIVATE_CALDAV=1",
        };
        f.write_str(message)
    }
}

impl std::error::Error for CalDavUrlError {}

/// Injects DNS resolution into URL validation.
pub trait Resolver {
    /// Resolves `host` to its A/AAAA address strings.
    ///
    /// # Errors
    /// A resolution failure is an error message; validation fails closed.
    fn resolve(&self, host: &str) -> Result<Vec<String>, String>;
}

impl<F> Resolver for F
where
    F: Fn(&str) -> Result<Vec<String>, String>,
{
    fn resolve(&self, host: &str) -> Result<Vec<String>, String> {
        self(host)
    }
}

/// A validated URL together with every address that was vetted.
///
/// A transport must connect to one of [`ValidatedCalDavUrl::resolved_ips`]
/// while preserving the original host for `Host` and TLS SNI; re-resolving at
/// connect time would re-open the DNS-rebinding race.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedCalDavUrl {
    /// Trimmed URL with no fragment and no trailing slash.
    pub url: String,
    /// Lower-cased host from the authority.
    pub host: String,
    /// Every A/AAAA answer that was checked, in resolver order, de-duplicated.
    pub resolved_ips: Vec<IpAddr>,
}

/// Validates and normalises a user-supplied CalDAV URL.
///
/// Every A/AAAA answer is checked: one internal answer is enough to reject a
/// host that also resolves publicly. Redirects are not handled here — a DAV
/// client must additionally use [`hardened_dav_client_config`].
///
/// # Errors
/// Returns [`CalDavUrlError`] for an unusable scheme, host, credentials,
/// fragment, port, blocked name, failed/empty resolution, disallowed address,
/// or a private address without `allow_private`.
pub fn validate_caldav_url<R: Resolver + ?Sized>(
    raw_url: &str,
    resolver: &R,
    allow_private: bool,
) -> Result<ValidatedCalDavUrl, CalDavUrlError> {
    let cleaned = raw_url.trim();
    if cleaned.is_empty() {
        return Err(CalDavUrlError::Empty);
    }
    let (scheme, after_scheme) = split_scheme(cleaned).ok_or(CalDavUrlError::InvalidScheme)?;
    if !matches!(scheme.as_str(), "http" | "https") {
        return Err(CalDavUrlError::InvalidScheme);
    }
    let authority_and_rest = after_scheme
        .strip_prefix("//")
        .ok_or(CalDavUrlError::MissingHost)?;
    let end = authority_and_rest
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_rest.len());
    let authority = &authority_and_rest[..end];
    let tail = &authority_and_rest[end..];
    let hostport = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if hostport.is_empty() {
        return Err(CalDavUrlError::MissingHost);
    }
    if authority.contains('@') {
        return Err(CalDavUrlError::CredentialsInUrl);
    }
    if tail.contains('#') || authority.contains('#') || after_scheme.contains('#') {
        return Err(CalDavUrlError::FragmentNotAllowed);
    }
    let (host, _) = split_host_port(hostport).ok_or(CalDavUrlError::InvalidPort)?;
    if host.is_empty() {
        return Err(CalDavUrlError::MissingHost);
    }
    let host = host.to_lowercase();
    if BLOCKED_CALDAV_HOSTS.contains(&host.as_str()) || host.ends_with(".localhost") {
        return Err(CalDavUrlError::BlockedHost);
    }
    let mut resolved_ips = Vec::new();
    if let Some(literal) = parse_ip(&host) {
        validate_address(literal, allow_private)?;
        resolved_ips.push(literal);
    } else {
        let answers = resolver
            .resolve(&host)
            .map_err(|_| CalDavUrlError::Unresolved)?;
        for answer in &answers {
            let Some(ip) = parse_ip(answer) else {
                continue;
            };
            validate_address(ip, allow_private)?;
            if !resolved_ips.contains(&ip) {
                resolved_ips.push(ip);
            }
        }
        if resolved_ips.is_empty() {
            return Err(CalDavUrlError::Unresolved);
        }
    }
    let mut normalized = format!("{scheme}://{hostport}{tail}");
    while normalized.ends_with('/') {
        normalized.pop();
    }
    Ok(ValidatedCalDavUrl {
        url: normalized,
        host,
        resolved_ips,
    })
}

fn split_scheme(value: &str) -> Option<(String, &str)> {
    let (scheme, rest) = value.split_once(':')?;
    if scheme.is_empty()
        || !scheme.as_bytes()[0].is_ascii_alphabetic()
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return None;
    }
    Some((scheme.to_lowercase(), rest))
}

fn split_host_port(hostport: &str) -> Option<(&str, Option<u16>)> {
    if hostport.starts_with('[') {
        let close = hostport.find(']')?;
        let host = &hostport[1..close];
        let rest = &hostport[close + 1..];
        let port = match rest.strip_prefix(':') {
            Some("") | None => None,
            Some(raw) => Some(raw.parse::<u16>().ok()?),
        };
        return Some((host, port));
    }
    if let Some((host, raw)) = hostport.rsplit_once(':') {
        if host.contains(':') {
            return None;
        }
        let port = if raw.is_empty() {
            None
        } else {
            Some(raw.parse::<u16>().ok()?)
        };
        return Some((host, port));
    }
    Some((hostport, None))
}

fn parse_ip(raw: &str) -> Option<IpAddr> {
    let stripped = raw.trim_matches(['[', ']']);
    let address = if stripped.contains(':') {
        stripped.split_once('%').map_or(stripped, |(ip, _)| ip)
    } else {
        stripped
    };
    address.parse::<IpAddr>().ok()
}

fn validate_address(ip: IpAddr, allow_private: bool) -> Result<(), CalDavUrlError> {
    let effective = match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
        IpAddr::V4(_) => ip,
    };
    let blocked = match effective {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_unspecified()
                || v4.octets()[0] >= 240
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_multicast()
                || v6.is_unspecified()
                || v6.octets()[0] == 0x01
        }
    };
    if blocked {
        return Err(CalDavUrlError::BlockedHost);
    }
    let private = match effective {
        IpAddr::V4(v4) => is_private_v4(v4),
        IpAddr::V6(v6) => {
            let first = v6.octets()[0];
            (first & 0xfe) == 0xfc || v6.octets().starts_with(&[0x20, 0x01, 0x0d, 0xb8])
        }
    };
    if private && !allow_private {
        return Err(CalDavUrlError::PrivateAddress);
    }
    Ok(())
}

fn is_private_v4(v4: Ipv4Addr) -> bool {
    let [a, b, _, _] = v4.octets();
    a == 10
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 168)
        || (a == 127)
        || (a == 169 && b == 254)
        || (a == 100 && (64..=127).contains(&b))
        || (a == 192 && (b == 0 || b == 2))
        || (a == 198 && (b == 18 || b == 19))
        || (a == 203 && b == 113)
        || a == 0
}

/// Redirect policy for the injected DAV client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectPolicy {
    /// Never follow a 3xx response (the CalDAV requirement).
    Disabled,
    /// Follow redirects; never safe for user-supplied CalDAV URLs.
    Follow,
}

/// The client settings required by both the pull and write-back paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DavClientConfig {
    /// Maximum redirects; zero makes a 3xx raise instead of being followed.
    pub max_redirects: u32,
    /// Whether proxy environment settings are trusted.
    pub trust_env: bool,
}

/// The hardened DAV client configuration used by sync and write-back.
#[must_use]
pub const fn hardened_dav_client_config() -> DavClientConfig {
    DavClientConfig {
        max_redirects: 0,
        trust_env: false,
    }
}

/// Policy decision for applying a redirect response to a CalDAV request.
#[must_use]
pub const fn redirect_decision(policy: RedirectPolicy) -> bool {
    matches!(policy, RedirectPolicy::Follow)
}

// ─── T1706 — write-back ──────────────────────────────────────────────────────

/// One remote VEVENT handle, as returned by an injected calendar.
pub trait RemoteEventHandle {
    /// The resource URL stored as `remote_href`.
    fn href(&self) -> String;

    /// The `ETag` stored as `remote_etag`.
    fn etag(&self) -> String;

    /// Replaces the remote resource body.
    ///
    /// # Errors
    /// A remote failure is reported as a message and becomes a
    /// [`WritebackStatus::Failed`] result.
    fn save(&mut self, ical: &str) -> Result<(), String>;

    /// Deletes the remote resource.
    ///
    /// # Errors
    /// A remote failure is reported as a message and becomes a
    /// [`WritebackStatus::Failed`] result.
    fn delete(&mut self) -> Result<(), String>;
}

/// An injected remote calendar collection.
pub trait RemoteCalendar {
    /// The collection URL used to find the calendar by its stable hash.
    fn url(&self) -> &str;

    /// Looks up a VEVENT by UID; a lookup error is treated as "absent".
    fn event_by_uid(&self, uid: &str) -> Option<Box<dyn RemoteEventHandle + '_>>;

    /// Creates a VEVENT and returns its handle.
    ///
    /// # Errors
    /// A remote failure is reported as a message.
    fn save_event(&self, ical: &str) -> Result<Box<dyn RemoteEventHandle + '_>, String>;
}

/// The write operation requested for a local event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Create or update the remote VEVENT.
    Upsert,
    /// Remove the remote VEVENT (tombstone).
    Delete,
}

/// Outcome of a write-back attempt, always returned as a value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritebackResult {
    /// What happened.
    pub status: WritebackStatus,
    /// Discovered remote calendar URL, when one was found.
    pub calendar_url: Option<String>,
    /// Remote resource URL returned by the server.
    pub remote_href: Option<String>,
    /// Remote `ETag` returned by the server.
    pub remote_etag: Option<String>,
    /// Human-readable failure or skip reason, when applicable.
    pub error: Option<String>,
}

impl WritebackResult {
    /// Builds a success result.
    #[must_use]
    pub fn success(
        status: WritebackStatus,
        calendar_url: Option<String>,
        remote_href: Option<String>,
        remote_etag: Option<String>,
    ) -> Self {
        Self {
            status,
            calendar_url,
            remote_href,
            remote_etag,
            error: None,
        }
    }

    /// Builds a failure result; this is the only "error path" a caller sees.
    #[must_use]
    pub fn failed(error: impl Into<String>) -> Self {
        Self {
            status: WritebackStatus::Failed,
            calendar_url: None,
            remote_href: None,
            remote_etag: None,
            error: Some(error.into()),
        }
    }

    /// Builds a skipped result (not a CalDAV calendar, or missing config).
    #[must_use]
    pub fn skipped(reason: impl Into<String>) -> Self {
        Self {
            status: WritebackStatus::Skipped,
            calendar_url: None,
            remote_href: None,
            remote_etag: None,
            error: Some(reason.into()),
        }
    }

    /// True when the remote state now matches the local intent.
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(
            self.status,
            WritebackStatus::Created
                | WritebackStatus::Updated
                | WritebackStatus::Deleted
                | WritebackStatus::AlreadyAbsent
        )
    }
}

/// Fine-grained status of a write-back attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WritebackStatus {
    /// A new remote VEVENT was created.
    Created,
    /// An existing remote VEVENT was overwritten.
    Updated,
    /// An existing remote VEVENT was deleted.
    Deleted,
    /// There was nothing to delete remotely.
    AlreadyAbsent,
    /// The operation was not attempted.
    Skipped,
    /// The operation failed; local state remains authoritative.
    Failed,
}

/// A local event serialised for a remote write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritableEvent {
    /// VEVENT UID.
    pub uid: String,
    /// Shared metadata.
    pub fields: EventFields,
    /// Start.
    pub start: EventTime,
    /// End.
    pub end: EventTime,
    /// EXDATE strings in the API's key format.
    pub exdates: Vec<String>,
}

/// Serialises a local event to the VCALENDAR string used by write-back.
///
/// Mirrors `build_event_ical`: all-day values become `VALUE=DATE`, naive-UTC
/// values get `Z`, floating values stay naive, unparseable RRULE/EXDATE
/// values are skipped and TEXT values are escaped.
#[must_use]
pub fn build_event_ical(event: &WritableEvent) -> String {
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_owned(),
        "PRODID:-//Odysseus//CalDAV write-back//EN".to_owned(),
        "VERSION:2.0".to_owned(),
        "BEGIN:VEVENT".to_owned(),
        format!("UID:{}", ics_escape(&event.uid)),
        format!("SUMMARY:{}", ics_escape(&event.fields.summary)),
    ];
    if !event.fields.description.is_empty() {
        lines.push(format!(
            "DESCRIPTION:{}",
            ics_escape(&event.fields.description)
        ));
    }
    if !event.fields.location.is_empty() {
        lines.push(format!("LOCATION:{}", ics_escape(&event.fields.location)));
    }
    lines.push(format!(
        "DTSTART{}:{}",
        event.start.ics_parameter().unwrap_or(""),
        event.start.format_ics()
    ));
    lines.push(format!(
        "DTEND{}:{}",
        event.end.ics_parameter().unwrap_or(""),
        event.end.format_ics()
    ));
    if RRule::parse(&event.fields.rrule).is_ok() {
        lines.push(format!("RRULE:{}", event.fields.rrule));
    }
    for raw in &event.exdates {
        let Some(formatted) = format_exdate(raw, event.start) else {
            continue;
        };
        lines.push(formatted);
    }
    lines.push("END:VEVENT".to_owned());
    lines.push("END:VCALENDAR".to_owned());
    lines.join("\r\n")
}

fn format_exdate(raw: &str, start: EventTime) -> Option<String> {
    let prefix: String = raw
        .chars()
        .take(if start.is_all_day() { 10 } else { 16 })
        .collect();
    if start.is_all_day() {
        let date = parse_date_only(&prefix)?;
        return Some(format!("EXDATE;VALUE=DATE:{}", date.format_compact_date()));
    }
    let date = parse_key(&prefix)?;
    let suffix = if start.is_utc() { "Z" } else { "" };
    Some(format!("EXDATE:{}{suffix}", date.format_compact()))
}

/// Stable local calendar ID: `caldav-` plus the first 24 hex digits of
/// `sha256("{owner}\n{account_id}\n{remote_url}")`.
#[must_use]
pub fn stable_calendar_id(remote_url: &str, owner: &str, account_id: &str) -> String {
    let key = format!("{owner}\n{account_id}\n{remote_url}");
    format!("caldav-{}", &sha256_hex(key.as_bytes())[..24])
}

/// Finds the remote calendar whose URL hashes to `local_cal_id`.
#[must_use]
pub fn find_remote_calendar<'a, C: RemoteCalendar>(
    calendars: &'a [C],
    local_cal_id: &str,
    owner: &str,
    account_id: &str,
) -> Option<&'a C> {
    calendars
        .iter()
        .find(|calendar| stable_calendar_id(calendar.url(), owner, account_id) == local_cal_id)
}

/// Pushes one event to the injected remote calendar.
///
/// This function never panics or raises to its caller: even a panicking fake
/// client is caught and converted into [`WritebackStatus::Failed`].
#[must_use]
pub fn push_event<C: RemoteCalendar>(
    calendars: &[C],
    local_cal_id: &str,
    event: &WritableEvent,
    mode: WriteMode,
    owner: &str,
    account_id: &str,
) -> WritebackResult {
    match catch_unwind(AssertUnwindSafe(|| {
        push_event_inner(calendars, local_cal_id, event, mode, owner, account_id)
    })) {
        Ok(result) => result,
        Err(_) => WritebackResult::failed("write-back panicked"),
    }
}

fn push_event_inner<C: RemoteCalendar>(
    calendars: &[C],
    local_cal_id: &str,
    event: &WritableEvent,
    mode: WriteMode,
    owner: &str,
    account_id: &str,
) -> WritebackResult {
    if event.uid.is_empty() {
        return WritebackResult::failed("event uid is required");
    }
    let Some(remote) = find_remote_calendar(calendars, local_cal_id, owner, account_id) else {
        return WritebackResult::failed("remote calendar not found");
    };
    let calendar_url = remote.url().to_owned();
    let Ok(existing) = catch_unwind(AssertUnwindSafe(|| remote.event_by_uid(&event.uid))) else {
        return WritebackResult::failed("remote lookup panicked");
    };
    if mode == WriteMode::Delete {
        let Some(mut existing) = existing else {
            return WritebackResult::success(
                WritebackStatus::AlreadyAbsent,
                Some(calendar_url),
                None,
                None,
            );
        };
        return match catch_unwind(AssertUnwindSafe(|| existing.delete())) {
            Ok(Ok(())) => WritebackResult::success(
                WritebackStatus::Deleted,
                Some(calendar_url),
                Some(existing.href()),
                Some(existing.etag()),
            ),
            Ok(Err(error)) => WritebackResult::failed(error),
            Err(_) => WritebackResult::failed("remote delete panicked"),
        };
    }
    let ical = build_event_ical(event);
    if let Some(mut existing) = existing {
        return match catch_unwind(AssertUnwindSafe(|| existing.save(&ical))) {
            Ok(Ok(())) => WritebackResult::success(
                WritebackStatus::Updated,
                Some(calendar_url),
                Some(existing.href()),
                Some(existing.etag()),
            ),
            Ok(Err(error)) => WritebackResult::failed(error),
            Err(_) => WritebackResult::failed("remote save panicked"),
        };
    }
    match catch_unwind(AssertUnwindSafe(|| remote.save_event(&ical))) {
        Ok(Ok(created)) => WritebackResult::success(
            WritebackStatus::Created,
            Some(calendar_url),
            Some(created.href()),
            Some(created.etag()),
        ),
        Ok(Err(error)) => WritebackResult::failed(error),
        Err(_) => WritebackResult::failed("remote create panicked"),
    }
}

/// Pending remote write state of a local event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncPending {
    /// Nothing queued.
    #[default]
    None,
    /// A create is queued.
    Create,
    /// An update is queued.
    Update,
}

/// The local metadata a successful write-back may change.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LocalEventState {
    /// Pending operation marker.
    pub sync_pending: SyncPending,
    /// URL of the remote resource, once known.
    pub remote_href: Option<String>,
    /// `ETag` of the remote resource, once known.
    pub remote_etag: Option<String>,
}

/// Applies a successful result to local metadata.
///
/// This is the only function that mutates [`LocalEventState`]. A failed or
/// skipped result leaves every field untouched, so a remote outage can never
/// discard local state.
#[must_use]
pub fn apply_writeback_result(
    local: &mut LocalEventState,
    result: &WritebackResult,
    mode: WriteMode,
) -> bool {
    if !result.is_ok() {
        return false;
    }
    local.sync_pending = SyncPending::None;
    if mode == WriteMode::Upsert {
        if let Some(href) = &result.remote_href {
            local.remote_href = Some(href.clone());
        }
        if let Some(etag) = &result.remote_etag {
            local.remote_etag = Some(etag.clone());
        }
    }
    true
}

/// Runs a write-back and applies only a successful result to local state.
///
/// The remote operation completes before `local` is touched, so a failure —
/// including a panic inside an injected client — cannot discard local state.
#[must_use]
pub fn perform_writeback<C: RemoteCalendar>(
    local: &mut LocalEventState,
    calendars: &[C],
    local_cal_id: &str,
    event: &WritableEvent,
    mode: WriteMode,
    owner: &str,
    account_id: &str,
) -> WritebackResult {
    let result = push_event(calendars, local_cal_id, event, mode, owner, account_id);
    let _ = apply_writeback_result(local, &result, mode);
    result
}

/// Why a write-back was skipped before any remote call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The local calendar is not backed by CalDAV.
    NotCalDav,
    /// No CalDAV account is configured for this owner.
    NotConfigured,
    /// URL, username or password is missing.
    IncompleteCredentials,
}

/// The kind of a local calendar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarSource {
    /// A locally created calendar.
    Local,
    /// A calendar mirrored from CalDAV.
    CalDav,
}

/// Credentials supplied by the caller; no password is stored in this module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalDavAccount {
    /// Saved server URL.
    pub url: String,
    /// Saved username.
    pub username: String,
    /// Stable account ID used in the hash.
    pub account_id: String,
    /// Whether a decrypted password is available.
    pub has_password: bool,
}

/// The result of preparing a write-back before any remote operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreparedWriteback {
    /// No remote call is needed.
    Skipped(SkipReason),
    /// The saved URL failed hardening.
    Rejected(String),
    /// The call may proceed with this validated URL.
    Ready {
        /// Validated and normalised URL.
        url: String,
        /// Username for the DAV client.
        username: String,
        /// Account ID for the calendar hash.
        account_id: String,
    },
}

/// Prepares a write-back without touching the network or a database.
///
/// `validate_url` is injected so the same hardening policy as the pull path
/// can be used without this module performing DNS itself.
#[must_use]
pub fn prepare_writeback<F: FnOnce(&str) -> Result<String, String>>(
    source: CalendarSource,
    account: Option<&CalDavAccount>,
    validate_url: F,
) -> PreparedWriteback {
    if source != CalendarSource::CalDav {
        return PreparedWriteback::Skipped(SkipReason::NotCalDav);
    }
    let Some(account) = account else {
        return PreparedWriteback::Skipped(SkipReason::NotConfigured);
    };
    let url = account.url.trim();
    if url.is_empty() || account.username.trim().is_empty() || !account.has_password {
        return PreparedWriteback::Skipped(SkipReason::IncompleteCredentials);
    }
    match validate_url(url) {
        Ok(url) => PreparedWriteback::Ready {
            url,
            username: account.username.trim().to_owned(),
            account_id: account.account_id.clone(),
        },
        Err(error) => PreparedWriteback::Rejected(error),
    }
}

// ─── T1709 — event classification ────────────────────────────────────────────

/// The eight event types accepted by the classifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventType {
    /// Job/career commitment.
    Work,
    /// Family, errands and home life.
    Personal,
    /// Doctor, therapy, gym.
    Health,
    /// Flights, trips, hotels.
    Travel,
    /// Lunch, dinner, coffee.
    Meal,
    /// Friends, parties, birthdays.
    Social,
    /// Bills, taxes, paperwork.
    Admin,
    /// Anything else.
    Other,
}

impl EventType {
    /// The lowercase value used in the DB and the LLM prompt.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Personal => "personal",
            Self::Health => "health",
            Self::Travel => "travel",
            Self::Meal => "meal",
            Self::Social => "social",
            Self::Admin => "admin",
            Self::Other => "other",
        }
    }

    /// Parses a lowercase or mixed-case type string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_lowercase().as_str() {
            "work" => Some(Self::Work),
            "personal" => Some(Self::Personal),
            "health" => Some(Self::Health),
            "travel" => Some(Self::Travel),
            "meal" => Some(Self::Meal),
            "social" => Some(Self::Social),
            "admin" => Some(Self::Admin),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

/// Importance levels accepted by the classifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Importance {
    /// Routine, recurring events.
    Low,
    /// Ordinary meetings and appointments.
    Normal,
    /// Flights, interviews, big presentations.
    High,
    /// Surgery, court, wedding day.
    Critical,
}

impl Importance {
    /// The lowercase value used in the DB and the LLM prompt.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }

    /// Parses a lowercase or mixed-case importance string.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

/// The heuristic keyword table, in the exact order of `_HEURISTIC_TYPES`.
const HEURISTIC_TYPES: [(EventType, &[&str]); 6] = [
    (
        EventType::Health,
        &[
            "doctor",
            "dentist",
            "clinic",
            "hospital",
            "appointment",
            "checkup",
            "therapy",
            "physio",
            "chiropract",
            "vaccine",
            "blood test",
            "xray",
            "scan",
            "surgery",
        ],
    ),
    (
        EventType::Travel,
        &[
            "flight",
            "airport",
            "train",
            "shinkansen",
            "boarding",
            "uber",
            "taxi",
            "trip",
            "hotel",
            "airbnb",
            "depart",
            "arrival",
            "check-in",
            "checkout",
        ],
    ),
    (
        EventType::Meal,
        &[
            "lunch",
            "dinner",
            "breakfast",
            "brunch",
            "coffee",
            "drinks",
            "restaurant",
            "reservation",
            "bar",
            "cafe",
        ],
    ),
    (
        EventType::Social,
        &[
            "birthday",
            "party",
            "hangout",
            "wedding",
            "date with",
            "drinks with",
            "anniversary",
            "baby shower",
            "graduation",
            "picnic",
            "bbq",
        ],
    ),
    (
        EventType::Admin,
        &[
            "bill",
            "renewal",
            "tax",
            "deadline",
            "filing",
            "submit",
            "due date",
            "registration",
            "license",
            "passport",
            "visa",
            "form",
        ],
    ),
    (
        EventType::Work,
        &[
            "meeting",
            "standup",
            "sync",
            "1:1",
            "1on1",
            "review",
            "interview",
            "demo",
            "presentation",
            "kickoff",
            "retro",
            "all-hands",
            "town hall",
            "call with",
            "client",
            "deck",
        ],
    ),
];

/// Critical keywords are checked before the high-importance list.
const HEURISTIC_CRITICAL: [&str; 5] = [
    "surgery",
    "court",
    "wedding day",
    "funeral",
    "delivery date",
];
const HEURISTIC_HIGH: [&str; 11] = [
    "flight",
    "interview",
    "wedding",
    "surgery",
    "exam",
    "deadline",
    "court",
    "presentation",
    "demo",
    "kickoff",
    "launch",
];

/// Fast heuristic classification from a summary alone.
///
/// Returns `(event_type, importance)`; either half may be `None`. The first
/// matching type wins, critical beats high, and a non-string Python summary is
/// treated as empty (here: callers pass only strings).
#[must_use]
pub fn classify_event_heuristic(summary: &str) -> (Option<EventType>, Option<Importance>) {
    let lowered = summary.to_lowercase();
    let event_type = HEURISTIC_TYPES
        .iter()
        .find(|(_, keywords)| keywords.iter().any(|word| lowered.contains(word)))
        .map(|(event_type, _)| *event_type);
    let importance = if HEURISTIC_CRITICAL.iter().any(|word| lowered.contains(word)) {
        Some(Importance::Critical)
    } else if HEURISTIC_HIGH.iter().any(|word| lowered.contains(word)) {
        Some(Importance::High)
    } else {
        None
    };
    (event_type, importance)
}

/// The colour assigned to each event type in `_TYPE_COLORS`.
#[must_use]
pub const fn color_for_type(event_type: EventType) -> &'static str {
    match event_type {
        EventType::Work => "#5b8abf",
        EventType::Personal => "#a07ae0",
        EventType::Health => "#e06c75",
        EventType::Travel => "#e5a33a",
        EventType::Meal => "#d8b974",
        EventType::Social => "#82c882",
        EventType::Admin => "#888888",
        EventType::Other => "#6b9cb5",
    }
}

/// What the first classification pass should do for one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassificationDecision {
    /// Both fields are already set to non-normal values.
    Unchanged,
    /// The heuristic supplied both fields.
    Heuristic(EventType, Importance),
    /// Only the type could be inferred and no LLM is available.
    Partial(EventType),
    /// The event needs (or may benefit from) the LLM batch.
    NeedsLlm(Option<EventType>),
    /// Nothing can be inferred and no LLM is available.
    Nothing,
}

/// Decides whether an event is already classified, fully classified by the
/// heuristic, partially classified, or queued for the LLM.
#[must_use]
pub fn classification_decision(
    summary: &str,
    current_type: Option<EventType>,
    current_importance: Option<Importance>,
    llm_available: bool,
) -> ClassificationDecision {
    if current_type.is_some() && current_importance.is_some_and(|value| value != Importance::Normal)
    {
        return ClassificationDecision::Unchanged;
    }
    let (event_type, importance) = classify_event_heuristic(summary);
    match (event_type, importance) {
        (Some(event_type), Some(importance)) => {
            ClassificationDecision::Heuristic(event_type, importance)
        }
        (event_type, _) if llm_available => ClassificationDecision::NeedsLlm(event_type),
        (Some(event_type), None) => ClassificationDecision::Partial(event_type),
        (None, _) => ClassificationDecision::Nothing,
    }
}

/// One validated entry from an LLM classification batch response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LlmClassification {
    /// The zero-based index of the event within its batch.
    pub index: usize,
    /// A valid type, if the model supplied one.
    pub event_type: Option<EventType>,
    /// A valid importance, if the model supplied one.
    pub importance: Option<Importance>,
}

/// Extracts a JSON array of classifications from an LLM response.
///
/// Python strips prose and fences, then matches the first `[` through the
/// last `]`. Objects without a numeric `i`, or with unknown `type` /
/// `importance` values, are skipped rather than written to the DB.
#[must_use]
pub fn parse_llm_classifications(raw: &str) -> Vec<LlmClassification> {
    let Some(start) = raw.find('[') else {
        return Vec::new();
    };
    let Some(relative_end) = raw.rfind(']') else {
        return Vec::new();
    };
    if relative_end < start {
        return Vec::new();
    }
    let array = &raw[start..=relative_end];
    let mut results = Vec::new();
    let mut depth = 0_usize;
    let mut object_start = None;
    let mut in_string = false;
    let mut escaped = false;
    for (position, ch) in array.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' => {
                if depth == 0 {
                    object_start = Some(position);
                }
                depth += 1;
            }
            '}' if depth > 0 => {
                depth -= 1;
                if depth == 0
                    && let Some(begin) = object_start.take()
                    && let Some(classification) =
                        parse_classification_object(&array[begin..=position])
                {
                    results.push(classification);
                }
            }
            _ => {}
        }
    }
    results
}

fn parse_classification_object(object: &str) -> Option<LlmClassification> {
    let index = find_json_field(object, "i")?.parse::<usize>().ok()?;
    let event_type = find_json_field(object, "type").and_then(|value| EventType::parse(&value));
    let importance =
        find_json_field(object, "importance").and_then(|value| Importance::parse(&value));
    Some(LlmClassification {
        index,
        event_type,
        importance,
    })
}

fn find_json_field(object: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut offset = 0;
    while let Some(relative) = object[offset..].find(&needle) {
        let position = offset + relative;
        let rest = object[position + needle.len()..].trim_start();
        let Some(value) = rest.strip_prefix(':') else {
            offset = position + needle.len();
            continue;
        };
        let value = value.trim_start();
        if let Some(quoted) = value.strip_prefix('"') {
            let mut result = String::new();
            let mut escaped = false;
            for ch in quoted.chars() {
                if escaped {
                    result.push(ch);
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    return Some(result);
                } else {
                    result.push(ch);
                }
            }
            return None;
        }
        let end = value.find([',', '}']).unwrap_or(value.len());
        return Some(value[..end].trim().to_owned());
    }
    None
}

/// Current classification fields of one event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Classification {
    /// Assigned type, if any.
    pub event_type: Option<EventType>,
    /// Assigned importance, if any.
    pub importance: Option<Importance>,
}

/// Merges a validated LLM classification into local fields.
///
/// Invalid or missing fields are ignored, so a malformed model response can
/// never overwrite a good heuristic result. Returns whether anything changed.
pub fn merge_llm_classification(
    current: &mut Classification,
    llm: Option<LlmClassification>,
) -> bool {
    let Some(llm) = llm else {
        return false;
    };
    let mut changed = false;
    if let Some(event_type) = llm.event_type
        && current.event_type != Some(event_type)
    {
        current.event_type = Some(event_type);
        changed = true;
    }
    if let Some(importance) = llm.importance
        && current.importance != Some(importance)
    {
        current.importance = Some(importance);
        changed = true;
    }
    changed
}

// ─── SHA-256 (no new dependency) ─────────────────────────────────────────────

const SHA256_K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn sha256_hex(input: &[u8]) -> String {
    let mut state = [
        0x6a09_e667_u32,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];
    let mut message = input.to_vec();
    let bit_length = (input.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_length.to_be_bytes());
    for chunk in message.as_chunks::<64>().0 {
        let mut words = [0_u32; 64];
        for (index, word) in words.iter_mut().enumerate().take(16) {
            *word = be_u32(&chunk[index * 4..index * 4 + 4]);
        }
        for index in 16..64 {
            let s0 = words[index - 15].rotate_right(7)
                ^ words[index - 15].rotate_right(18)
                ^ (words[index - 15] >> 3);
            let s1 = words[index - 2].rotate_right(17)
                ^ words[index - 2].rotate_right(19)
                ^ (words[index - 2] >> 10);
            words[index] = words[index - 16]
                .wrapping_add(s0)
                .wrapping_add(words[index - 7])
                .wrapping_add(s1);
        }
        let [
            mut w0,
            mut w1,
            mut w2,
            mut w3,
            mut w4,
            mut w5,
            mut w6,
            mut w7,
        ] = state;
        for (index, word) in words.iter().enumerate() {
            let upper = w4.rotate_right(6) ^ w4.rotate_right(11) ^ w4.rotate_right(25);
            let choice = (w4 & w5) ^ ((!w4) & w6);
            let temp1 = w7
                .wrapping_add(upper)
                .wrapping_add(choice)
                .wrapping_add(SHA256_K[index])
                .wrapping_add(*word);
            let lower = w0.rotate_right(2) ^ w0.rotate_right(13) ^ w0.rotate_right(22);
            let majority = (w0 & w1) ^ (w0 & w2) ^ (w1 & w2);
            let temp2 = lower.wrapping_add(majority);
            w7 = w6;
            w6 = w5;
            w5 = w4;
            w4 = w3.wrapping_add(temp1);
            w3 = w2;
            w2 = w1;
            w1 = w0;
            w0 = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(w0);
        state[1] = state[1].wrapping_add(w1);
        state[2] = state[2].wrapping_add(w2);
        state[3] = state[3].wrapping_add(w3);
        state[4] = state[4].wrapping_add(w4);
        state[5] = state[5].wrapping_add(w5);
        state[6] = state[6].wrapping_add(w6);
        state[7] = state[7].wrapping_add(w7);
    }
    let mut hex = String::with_capacity(64);
    for word in state {
        for shift in [24, 16, 8, 0] {
            let byte = u8::try_from((word >> shift) & 0xff).unwrap_or(0);
            hex.push(char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0'));
            hex.push(char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0'));
        }
    }
    hex
}

fn be_u32(bytes: &[u8]) -> u32 {
    (u32::from(bytes[0]) << 24)
        | (u32::from(bytes[1]) << 16)
        | (u32::from(bytes[2]) << 8)
        | u32::from(bytes[3])
}
