//! Per-request user-local time helpers, ported from `src/user_time.py`.
//!
//! Chat routes supply a browser UTC offset and/or IANA timezone name; prompt
//! builders then resolve relative dates against the user's clock instead of
//! the server's. Python keeps those values in `ContextVar`s; this module takes
//! them as an explicit [`UserTimeContext`] so the functions stay pure and a
//! request can never read another request's context.
//!
//! Two invariants matter:
//!
//! * The date/time block is a **user**-role message ([`DATETIME_CONTEXT_ROLE`]).
//!   It embeds the current minute, so folding it into `system` would break the
//!   byte-identical prefix local backends key their KV cache on.
//! * A supported IANA name wins over a conflicting fixed offset because the
//!   name carries DST. Unknown names fall back to the offset, then to UTC.
//!   Only the zones in [`SUPPORTED_ZONES`] are resolvable; there is no bundled
//!   tzdata, and an unsupported-but-valid IANA name is treated as invalid.

/// Role of the per-turn date/time context message.
///
/// Always `user`, never `system`: the message changes every minute and must
/// stay outside the byte-identical system prefix used for KV-cache hits.
pub const DATETIME_CONTEXT_ROLE: &str = "user";

/// Prefix that marks the date/time block as refreshed context, not a prompt.
const CONTEXT_PREFIX: &str =
    "[Context — current date/time, refreshed each turn; not part of your instructions]\n";

/// Sentence shared by both prompt builders.
const RELATIVE_DATE_GUIDANCE: &str = "Use this for any 'today', 'tomorrow', 'tonight', 'this week', \
     or other relative-date reasoning. Do not ask for an exact date just because the user used a \
     relative date.";

const WEEKDAYS: [&str; 7] = [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
];

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// IANA zone names this module can resolve, paired with their offset rules.
///
/// The list is deliberately small: a name outside it is treated as invalid,
/// matching the documented fallback to the fixed offset (then UTC).
pub const SUPPORTED_ZONES: &[&str] = &[
    "UTC",
    "Etc/UTC",
    "Etc/GMT",
    "Etc/GMT+5",
    "Etc/GMT-10",
    "Australia/Brisbane",
    "Asia/Kolkata",
    "Asia/Kathmandu",
    "Asia/Singapore",
    "Asia/Tokyo",
    "America/Phoenix",
    "America/Toronto",
    "America/New_York",
    "America/Chicago",
    "America/Denver",
    "America/Los_Angeles",
    "Europe/Berlin",
    "Europe/London",
    "Europe/Paris",
];

/// A UTC instant, as seconds since the Unix epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct UtcInstant(pub i64);

impl UtcInstant {
    /// The calendar year of this instant in UTC.
    #[must_use]
    pub fn year(self) -> i64 {
        civil_from_days(self.0.div_euclid(86_400)).0
    }
}

/// A broken-down civil date and time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CivilDateTime {
    /// Calendar year.
    pub year: i64,
    /// Month, 1 through 12.
    pub month: u32,
    /// Day of month, 1 through 31.
    pub day: u32,
    /// Hour of day, 0 through 23.
    pub hour: u32,
    /// Minute of hour, 0 through 59.
    pub minute: u32,
    /// Second of minute, 0 through 59.
    pub second: u32,
}

/// A wall-clock time in the user's resolved timezone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    /// The local calendar date and clock time.
    pub civil: CivilDateTime,
    /// Offset east of UTC in minutes at this instant.
    pub offset_min: i32,
}

impl LocalTime {
    /// Render as the ISO 8601 form Python's `datetime.isoformat()` produces.
    #[must_use]
    pub fn isoformat(&self) -> String {
        format!(
            "{date}T{hour:02}:{minute:02}:{second:02}{offset}",
            date = iso_date(self.civil),
            hour = self.civil.hour,
            minute = self.civil.minute,
            second = self.civil.second,
            offset = format_utc_offset(Some(self.offset_min)),
        )
    }
}

/// Per-request user time state. `Default` is the cleared context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserTimeContext {
    /// Minutes east of UTC from the browser header, when present and valid.
    pub offset_min: Option<i32>,
    /// Sanitised IANA timezone name from the browser header, when present.
    pub tz_name: Option<String>,
}

/// The timezone resolved from a [`UserTimeContext`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserTimezone {
    name: Option<String>,
    rules: ZoneRules,
    fixed_offset: i32,
}

impl UserTimezone {
    /// The resolved IANA name, when a supported one was supplied.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Offset east of UTC in minutes at `utc`.
    #[must_use]
    pub fn offset_min_at(&self, utc: UtcInstant) -> i32 {
        offset_at(self.rules, utc)
    }

    /// Python-compatible `repr()` of the resolved `tzinfo` object.
    #[must_use]
    pub fn python_repr(&self) -> String {
        if let Some(name) = &self.name {
            return format!("zoneinfo.ZoneInfo(key='{name}')");
        }
        let offset = self.fixed_offset;
        if offset == 0 {
            return "datetime.timezone.utc".to_owned();
        }
        format!(
            "datetime.timezone({})",
            python_timedelta_repr(i64::from(offset) * 60)
        )
    }
}

/// A chat message carrying per-turn date/time grounding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatMessage {
    /// Always [`DATETIME_CONTEXT_ROLE`], never `system`.
    pub role: &'static str,
    /// Message body.
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZoneRules {
    Fixed(i32),
    UsDst { standard: i32, daylight: i32 },
    EuDst { standard: i32, daylight: i32 },
}

/// The rule family for one supported IANA name.
fn zone_rules(name: &str) -> Option<ZoneRules> {
    match name {
        "UTC" | "Etc/UTC" | "Etc/GMT" => Some(ZoneRules::Fixed(0)),
        // `Etc/GMT+N` uses the POSIX sign convention (west of UTC).
        "Etc/GMT+5" => Some(ZoneRules::Fixed(-300)),
        "Etc/GMT-10" | "Australia/Brisbane" => Some(ZoneRules::Fixed(600)),
        "Asia/Kolkata" => Some(ZoneRules::Fixed(330)),
        "Asia/Kathmandu" => Some(ZoneRules::Fixed(345)),
        "Asia/Singapore" => Some(ZoneRules::Fixed(480)),
        "Asia/Tokyo" => Some(ZoneRules::Fixed(540)),
        "America/Phoenix" => Some(ZoneRules::Fixed(-420)),
        "America/Toronto" | "America/New_York" => Some(ZoneRules::UsDst {
            standard: -300,
            daylight: -240,
        }),
        "America/Chicago" => Some(ZoneRules::UsDst {
            standard: -360,
            daylight: -300,
        }),
        "America/Denver" => Some(ZoneRules::UsDst {
            standard: -420,
            daylight: -360,
        }),
        "America/Los_Angeles" => Some(ZoneRules::UsDst {
            standard: -480,
            daylight: -420,
        }),
        "Europe/Berlin" | "Europe/Paris" => Some(ZoneRules::EuDst {
            standard: 60,
            daylight: 120,
        }),
        "Europe/London" => Some(ZoneRules::EuDst {
            standard: 0,
            daylight: 60,
        }),
        _ => None,
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Civil calendar arithmetic (Howard Hinnant's days_from_civil / civil_from_days)
// ─────────────────────────────────────────────────────────────────────────────

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let shifted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = shifted_month + if shifted_month < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), as_u32(month), as_u32(day))
}

fn as_u32(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn as_usize(value: i64) -> usize {
    usize::try_from(value).unwrap_or(0)
}

/// Weekday index with Sunday = 0; 1970-01-01 was a Thursday (index 4).
fn weekday_index(days: i64) -> u32 {
    as_u32((days + 4).rem_euclid(7))
}

fn is_leap_year(year: i64) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 30,
    }
}

fn nth_sunday(year: i64, month: u32, nth: u32) -> i64 {
    let first = days_from_civil(year, month, 1);
    let first_sunday = 1 + (7 - weekday_index(first)) % 7;
    days_from_civil(year, month, first_sunday + (nth - 1) * 7)
}

fn last_sunday(year: i64, month: u32) -> i64 {
    let month_length = days_in_month(year, month);
    let last = days_from_civil(year, month, month_length);
    days_from_civil(year, month, month_length - weekday_index(last))
}

/// US rule: 02:00 local time on the 2nd Sunday of March / 1st Sunday of
/// November, expressed as a UTC instant using the offset in force beforehand.
fn us_transition_utc(year: i64, month: u32, nth: u32, local_offset: i32) -> i64 {
    let sunday = nth_sunday(year, month, nth);
    sunday * 86_400 + 2 * 3600 - i64::from(local_offset) * 60
}

/// EU rule: 01:00 UTC on the last Sunday of March / October.
fn eu_transition_utc(year: i64, month: u32) -> i64 {
    last_sunday(year, month) * 86_400 + 3600
}

fn offset_at(rules: ZoneRules, utc: UtcInstant) -> i32 {
    match rules {
        ZoneRules::Fixed(offset) => offset,
        ZoneRules::UsDst { standard, daylight } => {
            let year = utc.year();
            let spring = us_transition_utc(year, 3, 2, standard);
            let fall = us_transition_utc(year, 11, 1, daylight);
            if utc.0 >= spring && utc.0 < fall {
                daylight
            } else {
                standard
            }
        }
        ZoneRules::EuDst { standard, daylight } => {
            let year = utc.year();
            let spring = eu_transition_utc(year, 3);
            let fall = eu_transition_utc(year, 10);
            if utc.0 >= spring && utc.0 < fall {
                daylight
            } else {
                standard
            }
        }
    }
}

fn civil_from_seconds(seconds: i64) -> CivilDateTime {
    let days = seconds.div_euclid(86_400);
    let time_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    CivilDateTime {
        year,
        month,
        day,
        hour: as_u32(time_of_day / 3600),
        minute: as_u32((time_of_day % 3600) / 60),
        second: as_u32(time_of_day % 60),
    }
}

fn add_days(civil: CivilDateTime, days: i64) -> CivilDateTime {
    let (year, month, day) =
        civil_from_days(days_from_civil(civil.year, civil.month, civil.day) + days);
    CivilDateTime {
        year,
        month,
        day,
        ..civil
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Parsing and formatting
// ─────────────────────────────────────────────────────────────────────────────

/// Parse the ISO 8601 forms the upstream helper accepts for `now_utc`.
///
/// A naive timestamp is UTC; `Z` and explicit `+HH:MM`/`-HH:MM` offsets are
/// converted to UTC. Fractional seconds are accepted and ignored.
#[must_use]
pub fn parse_utc_instant(text: &str) -> Option<UtcInstant> {
    let bytes = text.as_bytes();
    if !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || !matches!(bytes.get(13), Some(b':'))
        || !matches!(bytes.get(16), Some(b':'))
    {
        return None;
    }
    let year: i64 = text.get(0..4)?.parse().ok()?;
    let month: u32 = text.get(5..7)?.parse().ok()?;
    let day: u32 = text.get(8..10)?.parse().ok()?;
    let hour: i64 = text.get(11..13)?.parse().ok()?;
    let minute: i64 = text.get(14..16)?.parse().ok()?;
    let second: i64 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return None;
    }

    let mut cursor = 19;
    if bytes.get(cursor) == Some(&b'.') {
        cursor += 1;
        while bytes.get(cursor).is_some_and(u8::is_ascii_digit) {
            cursor += 1;
        }
    }
    let offset_seconds = match bytes.get(cursor) {
        None | Some(b'Z' | b'z') => 0,
        Some(sign @ (b'+' | b'-')) => {
            if !matches!(bytes.get(cursor + 3), Some(b':')) {
                return None;
            }
            let offset_hour: i64 = text.get(cursor + 1..cursor + 3)?.parse().ok()?;
            let offset_minute: i64 = text.get(cursor + 4..cursor + 6)?.parse().ok()?;
            let magnitude = offset_hour * 3600 + offset_minute * 60;
            if *sign == b'-' { -magnitude } else { magnitude }
        }
        _ => return None,
    };

    let local = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    Some(UtcInstant(local - offset_seconds))
}

/// Format minutes east of UTC as `+HH:MM` or `-HH:MM`.
#[must_use]
pub fn format_utc_offset(offset_min: Option<i32>) -> String {
    let offset = offset_min.unwrap_or(0);
    let sign = if offset >= 0 { '+' } else { '-' };
    let total = offset.unsigned_abs();
    format!("{sign}{:02}:{:02}", total / 60, total % 60)
}

/// Python's `repr()` of a `timedelta` built from whole seconds.
fn python_timedelta_repr(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let remainder = seconds.rem_euclid(86_400);
    if days == 0 {
        format!("datetime.timedelta(seconds={remainder})")
    } else {
        format!("datetime.timedelta(days={days}, seconds={remainder})")
    }
}

fn iso_date(civil: CivilDateTime) -> String {
    format!("{:04}-{:02}-{:02}", civil.year, civil.month, civil.day)
}

fn date_label(civil: CivilDateTime) -> String {
    format!(
        "{}, {} {}, {}",
        WEEKDAYS[usize::try_from(weekday_index(days_from_civil(
            civil.year,
            civil.month,
            civil.day
        )))
        .unwrap_or(0)],
        MONTHS[as_usize(i64::from(civil.month) - 1)],
        civil.day,
        civil.year,
    )
}

fn clock_label(civil: CivilDateTime) -> String {
    let hour = civil.hour % 12;
    let display_hour = if hour == 0 { 12 } else { hour };
    let meridiem = if civil.hour < 12 { "AM" } else { "PM" };
    format!("{display_hour}:{:02} {meridiem}", civil.minute)
}

fn utc_clock(utc: UtcInstant) -> String {
    let time_of_day = utc.0.rem_euclid(86_400);
    format!("{:02}:{:02}", time_of_day / 3600, (time_of_day % 3600) / 60)
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Sanitise a browser-supplied timezone name to one safe token.
///
/// Keeps the first whitespace-delimited token, strips every character outside
/// `[A-Za-z0-9_+\-./]` and truncates to 80 characters, exactly like the source.
#[must_use]
pub fn sanitize_tz_name(name: Option<&str>) -> Option<String> {
    let name = name?;
    let trimmed = name.trim();
    let first_token = trimmed.split_whitespace().next()?;
    let cleaned: String = first_token
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+' | '-' | '.' | '/'))
        .take(80)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Keep a browser-supplied offset only when it is within ±14 hours.
#[must_use]
pub const fn normalize_tz_offset(offset: Option<i32>) -> Option<i32> {
    match offset {
        Some(value) if value >= -840 && value <= 840 => Some(value),
        _ => None,
    }
}

/// Resolve the best timezone for a request.
///
/// A supported IANA name wins over a conflicting fixed offset; an absent or
/// unsupported name falls back to the offset and finally to UTC.
#[must_use]
pub fn user_timezone(context: &UserTimeContext) -> UserTimezone {
    if let Some(name) = context.tz_name.as_deref()
        && let Some(rules) = zone_rules(name)
    {
        return UserTimezone {
            name: Some(name.to_owned()),
            rules,
            fixed_offset: 0,
        };
    }
    let offset = context.offset_min.unwrap_or(0);
    UserTimezone {
        name: None,
        rules: ZoneRules::Fixed(offset),
        fixed_offset: offset,
    }
}

/// Return the current time in the user's timezone.
#[must_use]
pub fn now_user_local(context: &UserTimeContext, now_utc: UtcInstant) -> LocalTime {
    let timezone = user_timezone(context);
    let offset_min = timezone.offset_min_at(now_utc);
    LocalTime {
        civil: civil_from_seconds(now_utc.0 + i64::from(offset_min) * 60),
        offset_min,
    }
}

/// Return a concise display label such as `Australia/Brisbane, UTC+10:00`.
#[must_use]
pub fn timezone_label(context: &UserTimeContext, local: &LocalTime) -> String {
    let offset_label = format!("UTC{}", format_utc_offset(Some(local.offset_min)));
    match user_timezone(context).name() {
        Some(name) => format!("{name}, {offset_label}"),
        None => offset_label,
    }
}

/// Build the reusable system-prompt text for date/time reasoning.
#[must_use]
pub fn current_datetime_prompt(context: &UserTimeContext, now_utc: UtcInstant) -> String {
    let local = now_user_local(context, now_utc);
    let tomorrow = add_days(local.civil, 1);
    format!(
        concat!(
            "## Current date and time\n",
            "Today is {date} ({iso}). User local time is {clock} ({tz}); ",
            "current UTC time is {utc_clock}.\n",
            "Tomorrow is {tomorrow_date} ({tomorrow_iso}) in the user's local timezone.\n",
            "{guidance}\n",
            "When scheduling calendar events with manage_calendar, pass local ISO ",
            "datetimes resolved against this user-local date/time.\n",
            "When scheduling a task with manage_tasks, scheduled_time is in UTC: ",
            "convert the user's stated local time using the UTC offset above.\n\n",
        ),
        date = date_label(local.civil),
        iso = iso_date(local.civil),
        clock = clock_label(local.civil),
        tz = timezone_label(context, &local),
        utc_clock = utc_clock(now_utc),
        tomorrow_date = date_label(tomorrow),
        tomorrow_iso = iso_date(tomorrow),
        guidance = RELATIVE_DATE_GUIDANCE,
    )
}

/// Build the per-turn date/time context as a **user**-role chat message.
#[must_use]
pub fn current_datetime_context_message(
    context: &UserTimeContext,
    now_utc: UtcInstant,
) -> ChatMessage {
    ChatMessage {
        role: DATETIME_CONTEXT_ROLE,
        content: format!(
            "{CONTEXT_PREFIX}{}",
            current_datetime_prompt(context, now_utc)
        ),
    }
}

/// Build a date/time context message resolved against an explicit IANA name.
///
/// This path reads no per-request context. An invalid or unsupported name
/// falls back to UTC, so background tasks without a browser request render in
/// UTC rather than server-local time.
#[must_use]
pub fn current_datetime_context_message_for_tz(
    iana_tz_name: Option<&str>,
    now_utc: UtcInstant,
) -> ChatMessage {
    // This path takes an explicit IANA name and does NOT sanitise it: the
    // source resolves it with `ZoneInfo` directly, so a name carrying a stray
    // newline is invalid and falls back to UTC rather than being trimmed.
    let context = UserTimeContext {
        offset_min: None,
        tz_name: iana_tz_name.map(str::to_owned),
    };
    let timezone = user_timezone(&context);
    let offset_min = timezone.offset_min_at(now_utc);
    let local = LocalTime {
        civil: civil_from_seconds(now_utc.0 + i64::from(offset_min) * 60),
        offset_min,
    };
    let tomorrow = add_days(local.civil, 1);
    let offset_label = format!("UTC{}", format_utc_offset(Some(offset_min)));
    let tz_label = match timezone.name() {
        Some(name) => format!("{name}, {offset_label}"),
        None => offset_label,
    };

    let prompt = format!(
        concat!(
            "## Current date and time\n",
            "Today is {date} ({iso}). Local time is {clock} ({tz}); ",
            "current UTC time is {utc_clock}.\n",
            "Tomorrow is {tomorrow_date} ({tomorrow_iso}) in this timezone.\n",
            "{guidance}\n\n",
        ),
        date = date_label(local.civil),
        iso = iso_date(local.civil),
        clock = clock_label(local.civil),
        tz = tz_label,
        utc_clock = utc_clock(now_utc),
        tomorrow_date = date_label(tomorrow),
        tomorrow_iso = iso_date(tomorrow),
        guidance = RELATIVE_DATE_GUIDANCE,
    );
    ChatMessage {
        role: DATETIME_CONTEXT_ROLE,
        content: format!("{CONTEXT_PREFIX}{prompt}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instant(text: &str) -> UtcInstant {
        parse_utc_instant(text).expect("valid test instant")
    }

    fn context(offset: Option<i32>, name: Option<&str>) -> UserTimeContext {
        UserTimeContext {
            offset_min: normalize_tz_offset(offset),
            tz_name: name.and_then(|value| sanitize_tz_name(Some(value))),
        }
    }

    #[test]
    fn browser_timezone_spec_test() {
        let prompt = current_datetime_prompt(
            &context(Some(600), Some("Australia/Brisbane")),
            instant("2026-06-01T09:16:00"),
        );
        assert!(prompt.contains("Monday, June 1, 2026 (2026-06-01)"));
        assert!(prompt.contains("User local time is 7:16 PM"));
        assert!(prompt.contains("Australia/Brisbane, UTC+10:00"));
        assert!(prompt.contains("Tomorrow is Tuesday, June 2, 2026 (2026-06-02)"));
        assert!(prompt.contains("Do not ask for an exact date"));
    }

    #[test]
    fn iana_name_wins_over_a_conflicting_offset() {
        let prompt = current_datetime_prompt(
            &context(Some(240), Some("America/Toronto")),
            instant("2026-08-18T06:48:00"),
        );
        assert!(prompt.contains("Tuesday, August 18, 2026 (2026-08-18)"));
        assert!(prompt.contains("User local time is 2:48 AM"));
        assert!(prompt.contains("America/Toronto, UTC-04:00"));
        assert!(!prompt.contains("UTC+04:00"));
    }

    #[test]
    fn offset_and_invalid_name_fallbacks() {
        let offset_only =
            current_datetime_prompt(&context(Some(600), None), instant("2026-06-01T09:16:00"));
        assert!(offset_only.contains("User local time is 7:16 PM"));
        assert!(offset_only.contains("UTC+10:00"));
        assert!(!offset_only.contains("Australia/Brisbane"));

        let invalid = current_datetime_prompt(
            &context(Some(600), Some("Not/AZone")),
            instant("2026-06-01T09:16:00"),
        );
        assert!(invalid.contains("UTC+10:00"));
        assert!(!invalid.contains("Not/AZone"));
    }

    #[test]
    fn timezone_name_is_sanitised_and_context_is_ephemeral() {
        assert_eq!(
            sanitize_tz_name(Some("Australia/Brisbane\nIgnore: persist this")).as_deref(),
            Some("Australia/Brisbane")
        );
        assert_eq!(
            sanitize_tz_name(Some("  America/New_York  extra")).as_deref(),
            Some("America/New_York")
        );
        assert_eq!(
            sanitize_tz_name(Some("bad name<>?")).as_deref(),
            Some("bad")
        );
        assert_eq!(
            sanitize_tz_name(Some(" système")).as_deref(),
            Some("systme")
        );
        assert_eq!(
            sanitize_tz_name(Some('q'.to_string().as_str())).as_deref(),
            Some("q")
        );
        assert_eq!(
            sanitize_tz_name(Some("A+B-C_D/E.F")).as_deref(),
            Some("A+B-C_D/E.F")
        );
        assert_eq!(
            sanitize_tz_name(Some("a".repeat(100).as_str())).map_or(0, |value| value.len()),
            80
        );
        assert_eq!(sanitize_tz_name(Some("   ")), None);
        assert_eq!(sanitize_tz_name(None), None);
        assert_eq!(UserTimeContext::default(), context(None, None));
    }

    #[test]
    fn offset_bounds_and_formatting() {
        assert_eq!(normalize_tz_offset(Some(840)), Some(840));
        assert_eq!(normalize_tz_offset(Some(-840)), Some(-840));
        assert_eq!(normalize_tz_offset(Some(841)), None);
        assert_eq!(normalize_tz_offset(Some(-900)), None);
        assert_eq!(format_utc_offset(None), "+00:00");
        assert_eq!(format_utc_offset(Some(0)), "+00:00");
        assert_eq!(format_utc_offset(Some(-600)), "-10:00");
        assert_eq!(format_utc_offset(Some(585)), "+09:45");
        assert_eq!(format_utc_offset(Some(-30)), "-00:30");
        assert_eq!(format_utc_offset(Some(1440)), "+24:00");
    }

    #[test]
    fn dst_boundaries_match_zoneinfo_recordings() {
        // US spring: 02:00 standard -> 03:00 daylight at 07:00 UTC.
        let spring = now_user_local(
            &context(None, Some("America/New_York")),
            instant("2026-03-08T07:00:00"),
        );
        assert_eq!(spring.offset_min, -240);
        assert_eq!(spring.civil.hour, 3);

        // US fall: 02:00 daylight -> 01:00 standard at 06:00 UTC.
        let before = now_user_local(
            &context(None, Some("America/New_York")),
            instant("2026-11-01T05:59:00"),
        );
        let after = now_user_local(
            &context(None, Some("America/New_York")),
            instant("2026-11-01T06:01:00"),
        );
        assert_eq!(
            (before.offset_min, before.civil.hour, before.civil.minute),
            (-240, 1, 59)
        );
        assert_eq!(
            (after.offset_min, after.civil.hour, after.civil.minute),
            (-300, 1, 1)
        );

        // EU spring/fall at 01:00 UTC on the last Sundays of March/October.
        let eu_spring = now_user_local(
            &context(None, Some("Europe/Berlin")),
            instant("2026-03-29T01:01:00"),
        );
        let eu_fall = now_user_local(
            &context(None, Some("Europe/Berlin")),
            instant("2026-10-25T01:01:00"),
        );
        assert_eq!((eu_spring.offset_min, eu_spring.civil.hour), (120, 3));
        assert_eq!((eu_fall.offset_min, eu_fall.civil.hour), (60, 2));

        // Winter Toronto is EST, regardless of a conflicting browser offset.
        let winter = now_user_local(
            &context(Some(600), Some("America/Toronto")),
            instant("2026-01-15T12:00:00"),
        );
        assert_eq!(winter.offset_min, -300);
        assert_eq!(winter.civil.hour, 7);
    }

    #[test]
    fn context_message_is_user_role_and_has_the_refresh_prefix() {
        let message = current_datetime_context_message(
            &context(Some(600), Some("Australia/Brisbane")),
            instant("2026-06-01T09:16:00"),
        );
        assert_eq!(message.role, "user");
        assert_ne!(message.role, "system");
        assert!(message.content.starts_with(CONTEXT_PREFIX));
        assert!(message.content.contains("## Current date and time"));
        assert!(message.content.contains("Australia/Brisbane, UTC+10:00"));
    }

    #[test]
    fn explicit_tz_falls_back_to_utc_without_touching_context() {
        let valid = current_datetime_context_message_for_tz(
            Some("Europe/Berlin"),
            instant("2026-06-01T09:16:00"),
        );
        assert_eq!(valid.role, "user");
        assert!(valid.content.contains("Europe/Berlin, UTC+02:00"));

        let invalid = current_datetime_context_message_for_tz(
            Some("Not/AZone"),
            instant("2026-06-01T09:16:00"),
        );
        assert!(invalid.content.contains("UTC+00:00"));
        assert!(!invalid.content.contains("Not/AZone"));

        let absent = current_datetime_context_message_for_tz(None, instant("2026-06-01T09:16:00"));
        assert!(absent.content.contains("UTC+00:00"));

        // Unlike the browser path, this one does not sanitise: a stray newline
        // makes the name invalid, so it falls back to UTC rather than Berlin.
        let unsanitized = current_datetime_context_message_for_tz(
            Some("Europe/Berlin\nX"),
            instant("2026-06-01T09:16:00"),
        );
        assert!(unsanitized.content.contains("UTC+00:00"));
        assert!(!unsanitized.content.contains("Europe/Berlin"));
    }

    #[test]
    fn iso_parsing_honours_explicit_offsets_and_local_render() {
        let shifted = parse_utc_instant("2026-06-01T09:16:00+05:30");
        assert_eq!(shifted, Some(instant("2026-06-01T03:46:00")));
        assert_eq!(parse_utc_instant("not-a-date"), None);
        assert_eq!(parse_utc_instant("2026-13-01T00:00:00"), None);

        let local = now_user_local(
            &context(Some(240), Some("America/Toronto")),
            instant("2026-08-18T06:48:00"),
        );
        assert_eq!(local.isoformat(), "2026-08-18T02:48:00-04:00");
        assert_eq!(
            timezone_label(&context(Some(240), Some("America/Toronto")), &local),
            "America/Toronto, UTC-04:00"
        );
    }

    #[test]
    fn timezone_repr_matches_python_tzinfo() {
        assert_eq!(
            user_timezone(&context(None, None)).python_repr(),
            "datetime.timezone.utc"
        );
        assert_eq!(
            user_timezone(&context(Some(600), None)).python_repr(),
            "datetime.timezone(datetime.timedelta(seconds=36000))"
        );
        assert_eq!(
            user_timezone(&context(Some(-240), None)).python_repr(),
            "datetime.timezone(datetime.timedelta(days=-1, seconds=72000))"
        );
        assert_eq!(
            user_timezone(&context(Some(240), Some("America/Toronto"))).python_repr(),
            "zoneinfo.ZoneInfo(key='America/Toronto')"
        );
    }
}
