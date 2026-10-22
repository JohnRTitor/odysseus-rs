//! Naive-UTC datetime conversion: the one place the store turns an instant
//! into the text a `DateTime` column holds, and back again.
//!
//! # The format, and why it is not ISO-8601
//!
//! The Python stores every timestamp as a **naive UTC** `datetime`:
//! `utcnow_naive()` (`core/database.py:23-25`) is
//! `datetime.now(timezone.utc).replace(tzinfo=None)`, and every `DateTime`
//! column takes it as its default (`core/database.py:28-36`).
//!
//! SQLAlchemy's SQLite dialect binds a `DateTime` with
//!
//! ```text
//! "%(year)04d-%(month)02d-%(day)02d %(hour)02d:%(minute)02d:%(second)02d.%(microsecond)06d"
//! ```
//!
//! which is `YYYY-MM-DD HH:MM:SS.ffffff` — and the details matter more than
//! they look:
//!
//! * the separator is a **space**, not `T`;
//! * there are **six** fractional digits (microseconds), not three;
//! * there is **no** timezone marker at all — not `Z`, not `+00:00`.
//!
//! A reader that assumes `...Z` is a reader that is silently wrong about the
//! offset; a writer that emits `T` produces rows the Python's
//! `datetime.fromisoformat()` happens to accept but that no other tool in the
//! stack will. This module writes exactly what SQLAlchemy writes.
//!
//! # The unit is microseconds, not seconds and not `f64`
//!
//! The Python's clock has microsecond resolution and the storage format keeps
//! all six digits, so **seconds** would throw away information the column
//! actually stores, and `f64` cannot represent a microsecond-resolution instant
//! near 2026 without a rounding step. The canonical unit here is therefore
//! **microseconds since the Unix epoch**, an exact `i64`.
//!
//! # What the reader accepts
//!
//! The writer is strict. The reader is liberal, because the Python's own reader
//! is: SQLAlchemy hands the stored text to `datetime.fromisoformat()`
//! (`sqlalchemy/dialects/sqlite/base.py`, `DATETIME.result_processor`), which
//! accepts a `T` separator, a missing fractional part, a `Z` suffix and a
//! numeric offset. Everything this module's reader accepts, `fromisoformat`
//! accepts too — so a row this module can read is a row the Python can read.
//!
//! Two things it does **not** accept:
//!
//! * a value whose day is not valid for its month (`2026-02-30`). The Python
//!   rejects it too, and accepting it would mean normalising a broken value
//!   into a different instant;
//! * a **non-UTC** offset. The app only ever writes UTC, and a row carrying
//!   `+02:00` is either corrupt or written by something that does not share
//!   this store's clock. This one is *stricter* than `fromisoformat`, which
//!   would read it as an instant in that zone. A `Z` or a `+00:00` offset *is*
//!   accepted, because those name UTC exactly.
//!
//! # The column reader
//!
//! [`column_micros`] reads a value straight out of a SQLite column and accepts
//! all three storage classes a timestamp may arrive in:
//!
//! * **TEXT** — the Python's format (the normal case),
//! * **INTEGER** — whole epoch seconds, the convention the `memories.timestamp`
//!   column uses (`core/database.py:857`),
//! * **REAL** — epoch seconds as a float, which is what this crate's own
//!   session writes put there.
//!
//! The last one matters: a store that can only read its own format cannot read
//! a database the Python wrote, and a store that can only read TEXT cannot read
//! its own earlier rows.
//!
//! # What this crate writes today, and the gap that leaves
//!
//! The `api_tokens` and `model_endpoints` stores write the **text** form, and
//! the Python reads those rows. The **session** store writes epoch seconds as a
//! **number** into `sessions.created_at` and its siblings, and the Python
//! cannot read those rows: SQLAlchemy's SQLite `DATETIME` result processor
//! calls `str.strip()` on the stored value before parsing it
//! (`sqlalchemy/dialects/sqlite/base.py`, `processors.str_to_datetime`), and
//! that raises `AttributeError` on a float. A database written by this crate's
//! session store is therefore not readable by the Python's session routes.
//!
//! Closing that gap means two things, and the second is why it is not done
//! here:
//!
//! 1. the session store must write the text form — [`format_micros`] — rather
//!    than a number;
//! 2. everything that reads those columns **numerically** must change with
//!    it: `session_actions.rs` takes a `MAX()` over four of them and reads
//!    the result as an `f64`, and `session_search.rs` reads
//!    `chat_messages.timestamp` as an `f64`. SQLite orders a `TEXT` value after
//!    a `REAL` one, so a table holding both sorts wrongly, and a `MAX()` over
//!    mixed types returns the text.
//!
//! That is a change across three modules, so it is recorded here rather than
//! half-made. The **reader** side is fixed: [`column_micros`] reads the text
//! the Python wrote, so this crate can open a Python-written database.

use rusqlite::types::ValueRef;

/// Microseconds in one second.
const MICROS_PER_SEC: i64 = 1_000_000;

/// Microseconds in one day.
const MICROS_PER_DAY: i64 = 86_400 * MICROS_PER_SEC;

/// Seconds in one day.
const SECS_PER_DAY: i64 = 86_400;

/// The same constant as a float, for the `REAL` storage class.
///
/// Written out rather than cast: `i64 as f64` is a precision-losing cast that
/// clippy rightly refuses, and this value is exactly representable.
const MICROS_PER_SEC_F64: f64 = 1_000_000.0;

/// The text form a naive-UTC `DateTime` column holds, in the order the parts
/// appear.
///
/// This is documentation, not a parser: there is no `strftime` here, and the
/// format string exists so a reader of this file can see the shape at a glance
/// next to the code that produces it.
pub const STORAGE_FORMAT: &str = "YYYY-MM-DD HH:MM:SS.ffffff";

/// Formats an instant the way SQLAlchemy binds a naive-UTC `DateTime`.
///
/// `epoch_micros` is microseconds since the Unix epoch; the result is
/// `YYYY-MM-DD HH:MM:SS.ffffff` in UTC, with no timezone marker.
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::format_micros;
///
/// assert_eq!(
///     format_micros(1_757_937_600_123_456),
///     "2025-09-15 12:00:00.123456"
/// );
/// ```
#[must_use]
pub fn format_micros(epoch_micros: i64) -> String {
    let days = epoch_micros.div_euclid(MICROS_PER_DAY);
    let time_of_day = epoch_micros.rem_euclid(MICROS_PER_DAY);
    let (hour, minute, second) = (
        time_of_day / 3_600_000_000,
        (time_of_day % 3_600_000_000) / 60_000_000,
        (time_of_day % 60_000_000) / MICROS_PER_SEC,
    );
    let micros = time_of_day % MICROS_PER_SEC;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{micros:06}")
}

/// Formats an instant given in whole seconds since the Unix epoch.
///
/// The microseconds are zero, which is what the Python's own
/// `utcnow_naive()` produces only by accident — it carries real microseconds,
/// and a caller that has them should use [`format_micros`].
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::format;
///
/// assert_eq!(format(0), "1970-01-01 00:00:00.000000");
/// ```
#[must_use]
pub fn format(epoch_secs: i64) -> String {
    format_micros(epoch_secs.saturating_mul(MICROS_PER_SEC))
}

/// Parses the text form back to microseconds since the Unix epoch.
///
/// Returns `None` for anything that is not a timestamp this store wrote or the
/// Python wrote: a malformed value, an out-of-range field, a day that does not
/// exist in its month, or a non-UTC offset.
///
/// A `None` is a *refusal*, not a guess. Normalising a broken value into a
/// plausible instant — `2025-02-30` becoming the 2nd of March — is exactly the
/// "one second off" failure this module exists to prevent.
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::parse_micros;
///
/// assert_eq!(
///     parse_micros("2025-09-15 12:00:00.123456"),
///     Some(1_757_937_600_123_456)
/// );
/// assert_eq!(parse_micros("2025-02-30 00:00:00.000000"), None);
/// ```
#[must_use]
pub fn parse_micros(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    // A date with no time part is midnight, which is what `fromisoformat`
    // does with "2025-09-15".
    let (date_text, time_text) = match text.find([' ', 'T']) {
        Some(index) => (&text[..index], &text[index + 1..]),
        None => (text, "00:00:00"),
    };
    let (year, month, day) = parse_date(date_text)?;
    let (hour, minute, second, micros, offset_secs) = parse_time(time_text)?;
    let seconds =
        days_from_civil(year, month, day) * SECS_PER_DAY + hour * 3_600 + minute * 60 + second
            - offset_secs;
    Some(seconds * MICROS_PER_SEC + micros)
}

/// Parses the text form back to whole seconds since the Unix epoch.
///
/// The seconds are the **floor** of the instant, so a whole-second value
/// round-trips exactly — including before 1970, where the floor and the
/// truncation-toward-zero of `int(dt.timestamp())` disagree. The floor is the
/// convention [`format`] round-trips under, which is the property that matters
/// for a timestamp column.
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::parse;
///
/// assert_eq!(parse("1970-01-01 00:00:00.000000"), Some(0));
/// assert_eq!(parse("1969-12-31 23:59:59.000000"), Some(-1));
/// ```
#[must_use]
pub fn parse(text: &str) -> Option<i64> {
    parse_micros(text).map(|micros| micros.div_euclid(MICROS_PER_SEC))
}

/// Reads a timestamp column, whatever storage class it holds.
///
/// Accepts the Python's TEXT form, an INTEGER number of epoch seconds and a
/// REAL number of epoch seconds. Returns `None` for `NULL`, for a BLOB, and
/// for a TEXT value that is not a timestamp.
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::column_micros;
/// use rusqlite::types::ValueRef;
///
/// assert_eq!(
///     column_micros(&ValueRef::Text(b"2025-09-15 12:00:00.000000".as_slice())),
///     Some(1_757_937_600_000_000)
/// );
/// assert_eq!(column_micros(&ValueRef::Integer(1_757_937_600)), Some(1_757_937_600_000_000));
/// ```
#[must_use]
pub fn column_micros(value: &ValueRef<'_>) -> Option<i64> {
    match value {
        ValueRef::Null | ValueRef::Blob(_) => None,
        // Whole epoch seconds, the convention `memories.timestamp` uses.
        ValueRef::Integer(seconds) => seconds.checked_mul(MICROS_PER_SEC),
        // Epoch seconds as a float: what this crate's session writes put there.
        ValueRef::Real(seconds) => micros_from_float(seconds * MICROS_PER_SEC_F64),
        ValueRef::Text(bytes) => std::str::from_utf8(bytes).ok().and_then(parse_micros),
    }
}

/// Reads a timestamp column as epoch seconds, for a field that holds a float.
///
/// The session metadata carries its timestamps as `f64`, and a sub-microsecond
/// remainder is below what that field can express anyway.
///
/// # Examples
///
/// ```
/// use odysseus_store::datetime::column_secs;
/// use rusqlite::types::ValueRef;
///
/// assert_eq!(
///     column_secs(&ValueRef::Text(b"2025-09-15 12:00:00.500000".as_slice())),
///     Some(1_757_937_600.5)
/// );
/// ```
#[must_use]
pub fn column_secs(value: &ValueRef<'_>) -> Option<f64> {
    let micros = column_micros(value)?;
    #[expect(
        clippy::cast_precision_loss,
        reason = "a timestamp in microseconds stays below 2^53 until the year 2255, so the \
                  conversion is exact for every instant this store can produce"
    )]
    let seconds = micros as f64 / MICROS_PER_SEC_F64;
    Some(seconds)
}

/// Converts a float number of microseconds into an `i64`, refusing a value that
/// does not fit.
///
/// The range check is what makes the cast below sound.
fn micros_from_float(value: f64) -> Option<i64> {
    if !value.is_finite() || value < -9.223_372_036_854_775e18 || value > 9.223_372_036_854_775e18 {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the range check above proves the value is inside i64"
    )]
    let micros = value.round() as i64;
    Some(micros)
}

/// Splits `YYYY-MM-DD` into its three parts, rejecting an impossible date.
fn parse_date(text: &str) -> Option<(i64, i64, i64)> {
    let mut parts = text.split('-');
    let year = parse_digits(parts.next()?)?;
    let month = parse_digits(parts.next()?)?;
    let day = parse_digits(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    if !(1..=9999).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    if day < 1 || day > days_in_month(year, month) {
        return None;
    }
    Some((year, month, day))
}

/// Splits `HH:MM[:SS[.ffffff]]` into its parts, with any timezone offset.
fn parse_time(text: &str) -> Option<(i64, i64, i64, i64, i64)> {
    let (clock, offset_secs) = split_offset(text)?;
    let mut parts = clock.split(':');
    let hour = parse_digits(parts.next()?)?;
    let minute = parse_digits(parts.next()?)?;
    let seconds_text = parts.next().unwrap_or("0");
    if parts.next().is_some() {
        return None;
    }
    let (second, micros) = split_seconds(seconds_text)?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some((hour, minute, second, micros, offset_secs))
}

/// Splits the seconds field into whole seconds and a microsecond remainder.
///
/// A fraction longer than six digits is truncated, exactly as
/// `datetime.fromisoformat` truncates it.
fn split_seconds(text: &str) -> Option<(i64, i64)> {
    let Some((whole, fraction)) = text.split_once('.') else {
        return Some((parse_digits(text)?, 0));
    };
    let whole = parse_digits(whole)?;
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let digits = fraction.len().min(6);
    let head = fraction
        .get(..digits)
        .map_or(0, |head| parse_digits(head).unwrap_or(0));
    let scale = 10_i64.pow(6 - u32::try_from(digits).unwrap_or(6));
    Some((whole, head * scale))
}

/// Splits a trailing timezone offset off a time field.
///
/// Returns the offset in seconds east of UTC. `Z` and `+00:00` are UTC; any
/// other offset is refused, because this store only ever writes UTC and a row
/// carrying one is not a row this store produced.
fn split_offset(text: &str) -> Option<(&str, i64)> {
    if let Some(clock) = text.strip_suffix('Z').or_else(|| text.strip_suffix('z')) {
        return Some((clock, 0));
    }
    let Some(index) = text.rfind(['+', '-']) else {
        return Some((text, 0));
    };
    let (clock, tail) = text.split_at(index);
    let sign = if tail.starts_with('-') { -1 } else { 1 };
    let digits: String = tail[1..].chars().filter(|char| *char != ':').collect();
    let (hours, minutes) = match digits.len() {
        2 => (parse_digits(&digits)?, 0),
        4 => (
            parse_digits(digits.get(..2)?)?,
            parse_digits(digits.get(2..)?)?,
        ),
        _ => return None,
    };
    if hours > 23 || minutes > 59 {
        return None;
    }
    let offset = sign * (hours * 3_600 + minutes * 60);
    if offset != 0 {
        return None;
    }
    Some((clock, 0))
}

/// Parses a run of ASCII digits.
///
/// A sign is refused: `fromisoformat` refuses it too, and a negative year or a
/// negative hour is not a timestamp.
fn parse_digits(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// How many days a month has, in a given year.
fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => 0,
    }
}

/// Whether a year has a 29th of February.
fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days since 1970-01-01 to a civil `(year, month, day)`.
///
/// Howard Hinnant's `civil_from_days`, the algorithm every calendar library
/// that wants to be correct ends up copying.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Shift the epoch to 0000-03-01 so leap days land at the end of the cycle.
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = if month <= 2 { year + 1 } else { year };
    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "the month and day are both in 1..=12 and 1..=31 by construction"
    )]
    (year, month as u32, day as u32)
}

/// A civil `(year, month, day)` to days since 1970-01-01.
///
/// The inverse of [`civil_from_days`].
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use {
        super::{STORAGE_FORMAT, column_micros, column_secs, format, format_micros, parse},
        crate::datetime::parse_micros,
        rusqlite::types::ValueRef,
    };

    /// The documented format is the format the code produces.
    #[test]
    fn the_format_is_the_one_the_python_writes() {
        assert_eq!(STORAGE_FORMAT, "YYYY-MM-DD HH:MM:SS.ffffff");
        assert_eq!(
            format_micros(1_757_937_600_123_456),
            "2025-09-15 12:00:00.123456",
            "a space separator, six fractional digits and no offset"
        );
        assert!(
            !format_micros(0).contains('Z'),
            "the Python writes no timezone marker"
        );
        assert!(
            !format_micros(0).contains('T'),
            "the Python writes a space, not `T`"
        );
    }

    /// The epoch, a leap day, and a moment with microseconds.
    #[test]
    fn known_instants_format_exactly() {
        assert_eq!(format_micros(0), "1970-01-01 00:00:00.000000");
        assert_eq!(
            format_micros(951_782_400_000_000),
            "2000-02-29 00:00:00.000000"
        );
        assert_eq!(
            format_micros(1_709_164_800_000_000),
            "2024-02-29 00:00:00.000000"
        );
        assert_eq!(
            format_micros(1_757_937_600_123_456),
            "2025-09-15 12:00:00.123456"
        );
    }

    /// A round trip keeps the instant, to the microsecond.
    #[test]
    fn a_round_trip_keeps_the_microsecond() {
        for micros in [
            0_i64,
            1,
            999_999,
            1_000_000,
            1_757_937_600_000_000,
            1_757_937_600_123_456,
            951_782_400_000_000,
        ] {
            let text = format_micros(micros);
            assert_eq!(
                parse_micros(&text),
                Some(micros),
                "{text} must parse back to the instant it came from"
            );
        }
    }

    /// The seconds form round-trips too, including before the epoch.
    #[test]
    fn a_round_trip_in_seconds_keeps_the_second() {
        for secs in [0_i64, 1, -1, -86_400, 1_757_937_600, 951_782_400] {
            let text = format(secs);
            assert_eq!(parse(&text), Some(secs), "{text}");
        }
    }

    /// A value the Python's `fromisoformat` accepts is accepted here too.
    #[test]
    fn the_reader_accepts_what_fromisoformat_accepts() {
        let expected = Some(1_757_937_600_000_000);
        assert_eq!(parse_micros("2025-09-15 12:00:00.000000"), expected);
        assert_eq!(parse_micros("2025-09-15T12:00:00.000000"), expected);
        assert_eq!(parse_micros("2025-09-15 12:00:00"), expected);
        assert_eq!(parse_micros("2025-09-15 12:00"), expected);
        assert_eq!(
            parse_micros("2025-09-15"),
            Some(1_757_894_400_000_000),
            "a date with no time is midnight, as fromisoformat reads it"
        );
        assert_eq!(parse_micros("2025-09-15 12:00:00.000000Z"), expected);
        assert_eq!(parse_micros("2025-09-15 12:00:00.000000+00:00"), expected);
        assert_eq!(
            parse_micros("2025-09-15 12:00:00.5"),
            Some(1_757_937_600_500_000)
        );
        assert_eq!(
            parse_micros("2025-09-15 12:00:00.1234567"),
            Some(1_757_937_600_123_456),
            "a longer fraction is truncated, as fromisoformat truncates it"
        );
    }

    /// An impossible or malformed value is refused, never normalised.
    #[test]
    fn a_broken_value_is_refused_rather_than_normalised() {
        for bad in [
            "",
            "   ",
            "nonsense",
            "2025-13-01 00:00:00.000000",
            "2025-00-01 00:00:00.000000",
            "2025-02-30 00:00:00.000000",
            "2025-04-31 00:00:00.000000",
            "2025-09-15 25:00:00.000000",
            "2025-09-15 12:60:00.000000",
            "2025-09-15 12:34:60.000000",
            "2025-09-15 12:34:56.",
            "2025-09-15 12:34:56.abc",
            "2025-09-15 12:34:56.000000+02:00",
            "1758000000",
            "0000-01-01 00:00:00.000000",
        ] {
            assert_eq!(parse_micros(bad), None, "{bad:?} must be refused");
        }
    }

    /// A column may hold text, an integer or a float.
    #[test]
    fn a_column_is_read_whatever_storage_class_it_holds() {
        let text = ValueRef::Text(b"2025-09-15 12:00:00.500000".as_slice());
        assert_eq!(column_micros(&text), Some(1_757_937_600_500_000));
        assert_eq!(column_secs(&text), Some(1_757_937_600.5));

        let integer = ValueRef::Integer(1_757_937_600);
        assert_eq!(column_micros(&integer), Some(1_757_937_600_000_000));

        let real = ValueRef::Real(1_757_937_600.5);
        assert_eq!(column_micros(&real), Some(1_757_937_600_500_000));

        assert_eq!(column_micros(&ValueRef::Null), None);
        assert_eq!(column_micros(&ValueRef::Blob(b"x".as_slice())), None);
    }
}
