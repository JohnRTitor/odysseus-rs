//! Pure scheduling decisions for scheduled tasks.
//!
//! Ports the decision half of `src/task_scheduler.py` (`compute_next_run`, the
//! `TaskScheduler._loop` timing policy and the create-route validation) into
//! functions that read **no clock, spawn no task and start no loop**. The
//! caller injects `after` (an observed instant) and decides when to wake up;
//! this module only decides *what* the answer is.
//!
//! # Why there is no `async` here
//!
//! `AGENTS.md` §6 requires structured concurrency and cancellation-safe loops.
//! A background loop needs a `CancellationToken`, tracked handles and a real
//! clock. None of that belongs in a decision function, so this module exposes
//! [`SchedulerState`] and [`SchedulerState::sleep_secs`] instead of a loop.
//! Wiring them into a task is a separate, explicitly-owned change.
//!
//! # Behaviour pinned by the Python suite
//!
//! * monthly clamping (`test_compute_next_run_monthly_clamp.py`): a task on
//!   day 31 fires on the last day of a short month, and rolls to the next
//!   month when that clamped slot has already passed;
//! * fail-closed `scheduled_time` (`test_scheduler_scheduled_time_validation.py`):
//!   a malformed `HH:MM` returns `None` instead of raising out of the create
//!   route or the loop;
//! * the loop's adaptive sleep is `max(1.0, min(60.0, delta))` with a 60 s
//!   default and a 10 s startup grace (`task_scheduler.py:673-699`).
//!
//! These cases were recorded from the real Python function with `rust-anything`
//! (82 cases; `diff` 82/82, `gate` pass) and are reproduced in [`tests`].

use std::{
    cmp::Reverse,
    error::Error,
    fmt::{Display, Formatter},
};

/// Seconds the Python loop waits before its first due-task scan.
pub const STARTUP_GRACE_SECS: f64 = 10.0;
/// Sleep used when no active task has a `next_run` (and the lower clamp).
pub const DEFAULT_SLEEP_SECS: f64 = 60.0;
/// Upper bound of the adaptive sleep.
pub const MAX_SLEEP_SECS: f64 = 60.0;
/// Lower bound of the adaptive sleep.
pub const MIN_SLEEP_SECS: f64 = 1.0;

// ─── Time value ────────────────────────────────────────────────────────────

/// A wall-clock date/time with no timezone marker.
///
/// This is the shape of a naive-UTC `DateTime` column in the SQLite store and
/// of the `datetime` values `compute_next_run` takes in Python. It is a value
/// type: converting to and from epoch seconds is explicit, and no function
/// here reads the system clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct NaiveDateTime {
    /// Four-digit year.
    year: i32,
    /// Month, 1 through 12.
    month: u32,
    /// Day of month, 1 through [`Self::days_in_month`].
    day: u32,
    /// Hour, 0 through 23.
    hour: u32,
    /// Minute, 0 through 59.
    minute: u32,
    /// Second, 0 through 59.
    second: u32,
}

impl NaiveDateTime {
    /// Builds a validated date/time, rejecting out-of-range components.
    ///
    /// Fields are private so this is the only way to construct an arbitrary
    /// value: a caller cannot build `month: 13` and hand a corrupt `next_run`
    /// to the store, which writes the value verbatim.
    #[must_use]
    pub fn new(
        year: i32,
        month: u32,
        day: u32,
        hour: u32,
        minute: u32,
        second: u32,
    ) -> Option<Self> {
        if !(1..=12).contains(&month)
            || day < 1
            || day > Self::days_in_month(year, month)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    /// The four-digit year.
    #[must_use]
    pub const fn year(self) -> i32 {
        self.year
    }

    /// The month, 1 through 12.
    #[must_use]
    pub const fn month(self) -> u32 {
        self.month
    }

    /// The day of the month, 1 through [`Self::days_in_month`].
    #[must_use]
    pub const fn day(self) -> u32 {
        self.day
    }

    /// The hour, 0 through 23.
    #[must_use]
    pub const fn hour(self) -> u32 {
        self.hour
    }

    /// The minute, 0 through 59.
    #[must_use]
    pub const fn minute(self) -> u32 {
        self.minute
    }

    /// The second, 0 through 59.
    #[must_use]
    pub const fn second(self) -> u32 {
        self.second
    }

    /// Parses the ISO shape (`YYYY-MM-DDTHH:MM:SS`) the scheduler records use.
    ///
    /// Like `datetime.fromisoformat`, a space separator, a fractional part and
    /// `Z` / `+00:00` are accepted. A non-UTC offset is refused rather than
    /// silently reinterpreted.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (date_text, time_text) = match text.find([' ', 'T']) {
            Some(index) => (&text[..index], &text[index + 1..]),
            None => (text, "00:00:00"),
        };
        let mut date = date_text.split('-');
        let year = i32::try_from(parse_digits(date.next()?)?).ok()?;
        let month = u32::try_from(parse_digits(date.next()?)?).ok()?;
        let day = u32::try_from(parse_digits(date.next()?)?).ok()?;
        if date.next().is_some()
            || !(1..=12).contains(&month)
            || day < 1
            || day > Self::days_in_month(year, month)
        {
            return None;
        }
        let time = time_text.strip_suffix('Z').unwrap_or(time_text);
        let time = time.strip_suffix("+00:00").unwrap_or(time);
        let mut parts = time.split(':');
        let hour = u32::try_from(parse_digits(parts.next()?)?).ok()?;
        let minute = u32::try_from(parse_digits(parts.next()?)?).ok()?;
        let seconds_field = parts.next().unwrap_or("0");
        let seconds_field = seconds_field
            .split_once('.')
            .map_or(seconds_field, |(whole, _)| whole);
        let second = u32::try_from(parse_digits(seconds_field)?).ok()?;
        if parts.next().is_some() || hour > 23 || minute > 59 || second > 59 {
            return None;
        }
        Some(Self {
            year,
            month,
            day,
            hour,
            minute,
            second,
        })
    }

    /// Renders the value as `YYYY-MM-DDTHH:MM:SS`, as Python's `isoformat()`.
    #[must_use]
    pub fn iso(self) -> String {
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Renders the value in SQLAlchemy's naive-UTC `DateTime` text format.
    ///
    /// The store compares `next_run` lexicographically against the current
    /// timestamp, so a value handed to it must use this exact shape — the
    /// space separator and the six fractional digits matter.
    #[must_use]
    pub fn sql_text(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.000000",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }

    /// Builds a value from whole seconds since the Unix epoch.
    #[must_use]
    pub fn from_epoch_secs(secs: i64) -> Self {
        let days = secs.div_euclid(SECS_PER_DAY);
        let rest = secs.rem_euclid(SECS_PER_DAY);
        let (year, month, day) = civil_from_days(days);
        // `rest` is `rem_euclid(SECS_PER_DAY)`, so every field is 0..=86_399.
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "rest is rem_euclid(86400), so each quotient below fits in u32"
        )]
        Self {
            year,
            month,
            day,
            hour: (rest / 3_600) as u32,
            minute: ((rest % 3_600) / 60) as u32,
            second: (rest % 60) as u32,
        }
    }

    /// Whole seconds since the Unix epoch for this wall-clock value.
    #[must_use]
    pub fn epoch_secs(self) -> i64 {
        days_from_civil(self.year, self.month, self.day) * SECS_PER_DAY
            + i64::from(self.hour) * 3_600
            + i64::from(self.minute) * 60
            + i64::from(self.second)
    }

    /// How many days the given month has in the given year.
    #[must_use]
    pub fn days_in_month(year: i32, month: u32) -> u32 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if is_leap_year(year) => 29,
            2 => 28,
            _ => 0,
        }
    }
}

const SECS_PER_DAY: i64 = 86_400;

fn parse_digits(text: &str) -> Option<i64> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

fn is_leap_year(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_prime = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The inverse of [`days_from_civil`].
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    // Hinnant's algorithm bounds the result to the years this type stores;
    // the caller rejects a parsed year outside that range at the boundary.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the calendar algorithm yields a year that fits in i32"
    )]
    let mut year = (year_of_era + era * 400) as i32;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "day and month are bounded to 1..=31 and 1..=12 by the algorithm"
    )]
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "month_prime is in 0..=11, so both branches are in 1..=12"
    )]
    let month = (if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    }) as u32;
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

/// Python's `weekday()`: Monday = 0 … Sunday = 6. 1970-01-01 was a Thursday.
fn weekday(value: NaiveDateTime) -> i64 {
    (days_from_civil(value.year, value.month, value.day) + 3).rem_euclid(7)
}

fn add_days(value: NaiveDateTime, days: i64) -> Option<NaiveDateTime> {
    let total = days_from_civil(value.year, value.month, value.day).checked_add(days)?;
    let (year, month, day) = civil_from_days(total);
    Some(NaiveDateTime {
        year,
        month,
        day,
        ..value
    })
}

// ─── Schedule vocabulary ───────────────────────────────────────────────────

/// The six `schedule` shapes a task row can have.
///
/// Five are time-based (`compute_next_run` handles them); [`Self::Unscheduled`]
/// is Python's `schedule = NULL` on an event- or webhook-triggered task, for
/// which `next_run` is always `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ScheduleKind {
    /// Fire once at `date`.
    Once,
    /// Fire every day at `time`.
    Daily,
    /// Fire weekly on `day` (0 = Monday) at `time`.
    Weekly,
    /// Fire monthly on `day`, clamped to short months.
    Monthly,
    /// Fire on a five-field cron expression.
    Cron,
    /// No time schedule: event or webhook triggered.
    Unscheduled,
}

impl ScheduleKind {
    /// The value stored in the `schedule` column (`None` for unscheduled).
    #[must_use]
    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Self::Once => Some("once"),
            Self::Daily => Some("daily"),
            Self::Weekly => Some("weekly"),
            Self::Monthly => Some("monthly"),
            Self::Cron => Some("cron"),
            Self::Unscheduled => None,
        }
    }

    /// Parses a stored `schedule` value; absent or unknown values are
    /// unscheduled, matching the Python's `task.schedule or ""` comparisons.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or_default() {
            "once" => Self::Once,
            "daily" => Self::Daily,
            "weekly" => Self::Weekly,
            "monthly" => Self::Monthly,
            "cron" => Self::Cron,
            _ => Self::Unscheduled,
        }
    }
}

/// How a task is triggered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TriggerType {
    /// A `next_run` drives execution.
    Schedule,
    /// An event counter drives execution.
    Event,
    /// An inbound webhook drives execution.
    Webhook,
}

impl TriggerType {
    /// The value stored in the `trigger_type` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Event => "event",
            Self::Webhook => "webhook",
        }
    }

    /// Parses a stored value; an absent value is `schedule`, as in Python.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or_default() {
            "event" => Self::Event,
            "webhook" => Self::Webhook,
            _ => Self::Schedule,
        }
    }
}

/// The three `task_type` values the create route accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TaskType {
    /// An LLM prompt is executed by the agent loop.
    Llm,
    /// A built-in action is executed directly.
    Action,
    /// A research prompt is executed by the research loop.
    Research,
}

impl TaskType {
    /// The value stored in the `task_type` column.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::Action => "action",
            Self::Research => "research",
        }
    }

    /// Parses a stored value, defaulting to `llm` as the ORM does.
    #[must_use]
    pub fn parse(value: Option<&str>) -> Self {
        match value.unwrap_or_default() {
            "action" => Self::Action,
            "research" => Self::Research,
            _ => Self::Llm,
        }
    }
}

/// The scheduling fields of a task, borrowed from the caller's row or request.
///
/// All optional fields map one-to-one to the Python `compute_next_run`
/// parameters. `timezone` is an IANA name; an unknown one falls back to the
/// legacy naive-UTC reading, exactly as Python does when `ZoneInfo` raises.
#[derive(Debug, Clone, Copy)]
pub struct TaskSchedule<'a> {
    /// The schedule kind.
    pub kind: ScheduleKind,
    /// `HH:MM` wall-clock time for daily/weekly/monthly.
    pub time: Option<&'a str>,
    /// Day of week (0 = Monday) or day of month.
    pub day: Option<i64>,
    /// Exact instant for a `once` task, in naive UTC.
    pub date: Option<NaiveDateTime>,
    /// Five-field cron expression for a `cron` task.
    pub cron: Option<&'a str>,
    /// IANA timezone name for local wall-clock interpretation.
    pub timezone: Option<&'a str>,
}

// ─── Create-route validation ───────────────────────────────────────────────

/// The fields the Python `POST /api/tasks` handler checks before it writes.
#[derive(Debug, Clone, Copy)]
pub struct TaskFields<'a> {
    /// `llm`, `action` or `research`.
    pub task_type: TaskType,
    /// The agent prompt (required for llm/research).
    pub prompt: Option<&'a str>,
    /// The built-in action name (required for action tasks).
    pub action: Option<&'a str>,
    /// Schedule, event or webhook trigger.
    pub trigger_type: TriggerType,
    /// Event name (required for event tasks).
    pub trigger_event: Option<&'a str>,
    /// Fire every N events (required for event tasks).
    pub trigger_count: Option<i64>,
    /// The task's schedule fields.
    pub schedule: TaskSchedule<'a>,
}

/// Why a create request was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum TaskValidationError {
    /// `llm`/`research` tasks need a prompt.
    MissingPrompt,
    /// `action` tasks need an action name.
    MissingAction,
    /// Schedule-triggered tasks need a schedule kind.
    MissingSchedule,
    /// Cron tasks need a non-empty expression.
    MissingCron,
    /// A non-empty cron expression failed to parse.
    InvalidCron,
    /// Event tasks need an event name.
    MissingEvent,
    /// Event tasks need a trigger count.
    MissingTriggerCount,
}

impl Display for TaskValidationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::MissingPrompt => "Prompt is required for LLM/research tasks",
            Self::MissingAction => "Action name is required for action tasks",
            Self::MissingSchedule => "Schedule is required for schedule-triggered tasks",
            Self::MissingCron => "Cron expression is required for cron schedule",
            Self::InvalidCron => "Invalid cron expression",
            Self::MissingEvent => "Event name is required for event-triggered tasks",
            Self::MissingTriggerCount => "Trigger count is required for event-triggered tasks",
        };
        formatter.write_str(message)
    }
}

impl Error for TaskValidationError {}

/// Applies the Python create route's field checks.
///
/// This is deliberately only the shape validation: privilege checks and
/// chained-task ownership are transport/authorisation concerns and belong in
/// the web layer.
///
/// # Errors
///
/// Returns the first violated rule as a [`TaskValidationError`], matching the
/// order of the Python route's 400 responses.
pub fn validate_task(fields: &TaskFields<'_>) -> Result<(), TaskValidationError> {
    let has_prompt = fields.prompt.is_some_and(|prompt| !prompt.is_empty());
    match fields.task_type {
        TaskType::Llm | TaskType::Research if !has_prompt => {
            return Err(TaskValidationError::MissingPrompt);
        }
        TaskType::Action if fields.action.is_none_or(str::is_empty) => {
            return Err(TaskValidationError::MissingAction);
        }
        TaskType::Llm | TaskType::Action | TaskType::Research => {}
    }
    match fields.trigger_type {
        TriggerType::Schedule => {
            if fields.schedule.kind == ScheduleKind::Unscheduled {
                return Err(TaskValidationError::MissingSchedule);
            }
            if fields.schedule.kind == ScheduleKind::Cron {
                let Some(expression) = fields.schedule.cron.filter(|cron| !cron.is_empty()) else {
                    return Err(TaskValidationError::MissingCron);
                };
                // Python's create route runs `croniter(...)` and rejects a
                // malformed expression with 400. Without this check an invalid
                // expression is stored, `compute_next_run` fails closed and the
                // task silently never fires.
                if parse_cron(expression).is_none() {
                    return Err(TaskValidationError::InvalidCron);
                }
            }
        }
        TriggerType::Event => {
            if fields.trigger_event.is_none_or(str::is_empty) {
                return Err(TaskValidationError::MissingEvent);
            }
            if fields.trigger_count.is_none_or(|count| count == 0) {
                return Err(TaskValidationError::MissingTriggerCount);
            }
        }
        TriggerType::Webhook => {}
    }
    Ok(())
}

// ─── Timezone rules ─────────────────────────────────────────────────────────
//
// `odysseus-services` has no dependencies, so there is no tzdb crate here.
// These are the rules behind the IANA names the crew-member picker exposes;
// the same names Python resolves through `zoneinfo.ZoneInfo`. An unrecognised
// name returns `None`, which the caller treats as the legacy naive reading.

#[derive(Debug, Clone, Copy)]
enum ZoneRule {
    Utc,
    Fixed(i32),
    Us(i32),
    Eu(i32),
    Aus(i32),
}

fn zone_rule(name: &str) -> Option<ZoneRule> {
    Some(match name {
        "UTC" | "Etc/UTC" | "Etc/GMT" | "GMT" | "Zulu" | "Etc/Zulu" => ZoneRule::Utc,
        "America/New_York"
        | "America/Detroit"
        | "America/Toronto"
        | "America/Indiana/Indianapolis" => ZoneRule::Us(-5 * 3_600),
        "America/Chicago" | "America/Winnipeg" => ZoneRule::Us(-6 * 3_600),
        "America/Denver" | "America/Edmonton" => ZoneRule::Us(-7 * 3_600),
        "America/Los_Angeles" | "America/Vancouver" | "America/Tijuana" => ZoneRule::Us(-8 * 3_600),
        "America/Anchorage" => ZoneRule::Us(-9 * 3_600),
        "America/Phoenix" => ZoneRule::Fixed(-7 * 3_600),
        "Pacific/Honolulu" => ZoneRule::Fixed(-10 * 3_600),
        "Europe/London" | "Europe/Dublin" | "Europe/Lisbon" => ZoneRule::Eu(0),
        "Europe/Berlin" | "Europe/Paris" | "Europe/Amsterdam" | "Europe/Rome" | "Europe/Madrid"
        | "Europe/Stockholm" | "Europe/Warsaw" | "Europe/Vienna" | "Europe/Brussels"
        | "Europe/Copenhagen" | "Europe/Oslo" | "Europe/Zurich" | "Europe/Prague"
        | "Europe/Budapest" => ZoneRule::Eu(3_600),
        "Europe/Athens" | "Europe/Helsinki" | "Europe/Bucharest" => ZoneRule::Eu(7_200),
        "Europe/Moscow" | "Europe/Istanbul" => ZoneRule::Fixed(3 * 3_600),
        "Asia/Tokyo" | "Asia/Seoul" => ZoneRule::Fixed(9 * 3_600),
        "Asia/Shanghai" | "Asia/Singapore" | "Asia/Hong_Kong" | "Asia/Taipei" => {
            ZoneRule::Fixed(8 * 3_600)
        }
        "Asia/Kolkata" | "Asia/Calcutta" => ZoneRule::Fixed(5 * 3_600 + 1_800),
        "Asia/Dubai" => ZoneRule::Fixed(4 * 3_600),
        "Australia/Sydney" | "Australia/Melbourne" | "Australia/Hobart" => {
            ZoneRule::Aus(10 * 3_600)
        }
        "Australia/Brisbane" | "Australia/Adelaide" => ZoneRule::Fixed(10 * 3_600),
        "Pacific/Auckland" => ZoneRule::Aus(12 * 3_600),
        _ => return None,
    })
}

fn sunday(year: i32, month: u32, nth: Option<u32>) -> NaiveDateTime {
    let first_weekday = weekday(NaiveDateTime {
        year,
        month,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0,
    });
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "weekday returns 0..=6, so 6 - first_weekday is 0..=6"
    )]
    let first_sunday = 1 + (6 - first_weekday) as u32;
    let day = match nth {
        Some(number) => first_sunday + (number - 1) * 7,
        None => first_sunday + ((NaiveDateTime::days_in_month(year, month) - first_sunday) / 7) * 7,
    };
    NaiveDateTime {
        year,
        month,
        day,
        hour: 0,
        minute: 0,
        second: 0,
    }
}

fn offset_at(rule: ZoneRule, utc_secs: i64) -> i32 {
    match rule {
        ZoneRule::Utc => 0,
        ZoneRule::Fixed(offset) => offset,
        ZoneRule::Us(standard) => {
            let year = NaiveDateTime::from_epoch_secs(utc_secs).year;
            let daylight = standard + 3_600;
            let start = sunday(year, 3, Some(2)).epoch_secs() + 2 * 3_600 - i64::from(standard);
            let end = sunday(year, 11, Some(1)).epoch_secs() + 2 * 3_600 - i64::from(daylight);
            if (start..end).contains(&utc_secs) {
                daylight
            } else {
                standard
            }
        }
        ZoneRule::Eu(standard) => {
            let year = NaiveDateTime::from_epoch_secs(utc_secs).year;
            let daylight = standard + 3_600;
            let start = sunday(year, 3, None).epoch_secs() + 3_600;
            let end = sunday(year, 10, None).epoch_secs() + 3_600;
            if (start..end).contains(&utc_secs) {
                daylight
            } else {
                standard
            }
        }
        ZoneRule::Aus(standard) => {
            let year = NaiveDateTime::from_epoch_secs(utc_secs).year;
            let daylight = standard + 3_600;
            let start = sunday(year, 10, Some(1)).epoch_secs() + 2 * 3_600 - i64::from(standard);
            let end = sunday(year, 4, Some(1)).epoch_secs() + 3 * 3_600 - i64::from(daylight);
            if utc_secs >= start || utc_secs < end {
                daylight
            } else {
                standard
            }
        }
    }
}

/// Converts a local wall time to naive UTC with Python's `fold=0` choice: the
/// earlier instant for an ambiguous time, the pre-transition offset inside a
/// spring-forward gap.
fn local_to_utc(local: NaiveDateTime, rule: Option<ZoneRule>) -> i64 {
    let Some(rule) = rule else {
        return local.epoch_secs();
    };
    let (standard, daylight) = match rule {
        ZoneRule::Utc => (0, 0),
        ZoneRule::Fixed(offset) => (offset, offset),
        ZoneRule::Us(offset) | ZoneRule::Eu(offset) | ZoneRule::Aus(offset) => {
            (offset, offset + 3_600)
        }
    };
    let local_secs = local.epoch_secs();
    let mut candidates = [
        local_secs - i64::from(standard),
        local_secs - i64::from(daylight),
    ];
    candidates.sort_unstable_by_key(|candidate| Reverse(offset_at(rule, *candidate)));
    for utc in candidates {
        if utc + i64::from(offset_at(rule, utc)) == local_secs {
            return utc;
        }
    }
    local_secs.saturating_sub(i64::from(standard))
}

// ─── Five-field cron ───────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct Cron {
    minute: [bool; 60],
    hour: [bool; 24],
    day: [bool; 32],
    month: [bool; 13],
    dow: [bool; 7],
    day_of_month_any: bool,
    day_of_week_any: bool,
}

const MONTH_NAMES: [(&str, usize); 12] = [
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

const DAY_NAMES: [(&str, usize); 7] = [
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

fn parse_cron_field(
    text: &str,
    low: usize,
    high: usize,
    names: &[(&str, usize)],
) -> Option<Vec<bool>> {
    let mut values = vec![false; high + 1];
    for part in text.split(',') {
        let (range, step) = match part.split_once('/') {
            Some((range, step)) => (range, step.parse::<usize>().ok()?),
            None => (part, 1),
        };
        if step == 0 {
            return None;
        }
        let resolve = |word: &str| -> Option<usize> {
            word.parse::<usize>().ok().or_else(|| {
                names
                    .iter()
                    .find(|(name, _)| *name == word.to_ascii_lowercase())
                    .map(|(_, value)| *value)
            })
        };
        let (start, finish) = if range == "*" {
            (low, high)
        } else if let Some((first, last)) = range.split_once('-') {
            (resolve(first)?, resolve(last)?)
        } else {
            let value = resolve(range)?;
            (value, value)
        };
        if start < low || finish > high || start > finish {
            return None;
        }
        for value in (start..=finish).step_by(step) {
            values[value] = true;
        }
    }
    Some(values)
}

fn parse_cron(expression: &str) -> Option<Cron> {
    let fields: Vec<&str> = expression.split_whitespace().collect();
    if fields.len() != 5 {
        return None;
    }
    let minutes = parse_cron_field(fields[0], 0, 59, &[])?;
    let hours = parse_cron_field(fields[1], 0, 23, &[])?;
    let days = parse_cron_field(fields[2], 1, 31, &[])?;
    let months = parse_cron_field(fields[3], 1, 12, &MONTH_NAMES)?;
    let days_of_week = parse_cron_field(fields[4], 0, 7, &DAY_NAMES)?;
    let mut dow_bits = [false; 7];
    for (index, set) in days_of_week.iter().enumerate().take(8) {
        if *set {
            dow_bits[index % 7] = true;
        }
    }
    Some(Cron {
        minute: minutes.try_into().ok()?,
        hour: hours.try_into().ok()?,
        day: days.try_into().ok()?,
        month: months.try_into().ok()?,
        dow: dow_bits,
        day_of_month_any: fields[2] == "*",
        day_of_week_any: fields[4] == "*",
    })
}

fn cron_next(cron: &Cron, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let base = NaiveDateTime { second: 0, ..now };
    // croniter steps in whole minutes; cap the search at five years so a
    // satisfiable-but-rare expression cannot hang the caller.
    for step in 1..=(5 * 366 * 24 * 60) {
        let candidate = NaiveDateTime::from_epoch_secs(base.epoch_secs() + step * 60);
        #[expect(
            clippy::cast_sign_loss,
            reason = "weekday is 0..=6, so this index is 0..=6"
        )]
        let dow = ((weekday(candidate) + 1) % 7) as usize;
        let day_of_month_ok = cron.day[candidate.day as usize];
        let day_of_week_ok = cron.dow[dow];
        // croniter's default `day_or = true`: two restricted day fields are OR'ed.
        let day_ok = if cron.day_of_month_any && cron.day_of_week_any {
            true
        } else if cron.day_of_month_any {
            day_of_week_ok
        } else if cron.day_of_week_any {
            day_of_month_ok
        } else {
            day_of_month_ok || day_of_week_ok
        };
        if cron.month[candidate.month as usize]
            && day_ok
            && cron.hour[candidate.hour as usize]
            && cron.minute[candidate.minute as usize]
        {
            return Some(candidate);
        }
    }
    None
}

// ─── The decision ──────────────────────────────────────────────────────────

/// Python's `int()` on the two `HH:MM` fields: surrounding whitespace and a
/// sign are accepted; anything else fails closed.
fn parse_py_int(text: &str) -> Option<i64> {
    let text = text.trim();
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'+') => (false, &text[1..]),
        Some(b'-') => (true, &text[1..]),
        _ => (false, text),
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value: i64 = digits.parse().ok()?;
    Some(if negative { -value } else { value })
}

fn parse_hh_mm(text: &str) -> Option<(u32, u32)> {
    let mut parts = text.split(':');
    let hour = parse_py_int(parts.next()?)?;
    let minute = parse_py_int(parts.next()?)?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "hour and minute were range-checked against 0..=23 and 0..=59"
    )]
    Some((hour as u32, minute as u32))
}

/// Computes the next run of a task, or `None` when there is no next run.
///
/// This is the pure port of Python's `compute_next_run`: `after` is the
/// injected current instant (naive UTC), and no clock, database or task is
/// touched. Malformed input fails closed — a bad `HH:MM`, an invalid cron
/// expression, an impossible date, an overflowing day count or a corrupt
/// stored instant all yield `None` rather than a guess or a panic.
///
/// A `timezone` makes `time` / `day` local wall-clock values; the returned
/// instant is always naive UTC for storage. An unknown zone falls back to the
/// legacy naive-UTC reading, as Python does when `ZoneInfo` cannot resolve it.
#[must_use]
pub fn compute_next_run(
    schedule: &TaskSchedule<'_>,
    after: NaiveDateTime,
) -> Option<NaiveDateTime> {
    let rule = schedule
        .timezone
        .filter(|name| !name.is_empty())
        .and_then(zone_rule);
    let now_local = match rule {
        Some(rule) => NaiveDateTime::from_epoch_secs(
            after.epoch_secs() + i64::from(offset_at(rule, after.epoch_secs())),
        ),
        None => after,
    };
    let to_utc = |local: NaiveDateTime| NaiveDateTime::from_epoch_secs(local_to_utc(local, rule));

    if schedule.kind == ScheduleKind::Cron && schedule.cron.is_some_and(|cron| !cron.is_empty()) {
        let cron = parse_cron(schedule.cron?)?;
        return cron_next(&cron, now_local).map(to_utc);
    }

    if schedule.kind == ScheduleKind::Once {
        return schedule.date.filter(|date| *date > after);
    }

    let time = schedule.time.filter(|time| !time.is_empty())?;
    let (hour, minute) = parse_hh_mm(time)?;

    match schedule.kind {
        ScheduleKind::Daily => {
            let mut candidate = NaiveDateTime {
                hour,
                minute,
                second: 0,
                ..now_local
            };
            if to_utc(candidate) <= after {
                candidate = add_days(candidate, 1)?;
            }
            Some(to_utc(candidate))
        }
        ScheduleKind::Weekly => {
            let day = schedule.day.unwrap_or(0);
            let candidate = NaiveDateTime {
                hour,
                minute,
                second: 0,
                ..now_local
            };
            let mut days_ahead = day - weekday(candidate);
            if days_ahead < 0 || (days_ahead == 0 && to_utc(candidate) <= after) {
                days_ahead = days_ahead.checked_add(7)?;
            }
            Some(to_utc(add_days(candidate, days_ahead)?))
        }
        ScheduleKind::Monthly => {
            let day = schedule.day.unwrap_or(1);
            let clamp = |base: NaiveDateTime| -> Option<NaiveDateTime> {
                let last = NaiveDateTime::days_in_month(base.year, base.month);
                let resolved = u32::try_from(day)
                    .ok()
                    .filter(|value| *value >= 1 && *value <= last)
                    .unwrap_or(last);
                Some(NaiveDateTime {
                    day: resolved,
                    hour,
                    minute,
                    second: 0,
                    ..base
                })
            };
            let mut candidate = clamp(now_local)?;
            if to_utc(candidate) <= after {
                let (year, month) = if now_local.month == 12 {
                    (now_local.year + 1, 1)
                } else {
                    (now_local.year, now_local.month + 1)
                };
                candidate = clamp(NaiveDateTime {
                    year,
                    month,
                    day: 1,
                    ..now_local
                })?;
            }
            Some(to_utc(candidate))
        }
        ScheduleKind::Once | ScheduleKind::Cron | ScheduleKind::Unscheduled => None,
    }
}

// ─── Scheduler-loop timing policy ──────────────────────────────────────────

/// Applies the loop's adaptive sleep: `max(1.0, min(60.0, delta))`.
///
/// A missing `next_run` means the Python's default full minute. `NaN` maps to
/// the upper bound, matching Python's `min(60.0, nan) == 60.0` rather than
/// `f64::clamp`, which would propagate the NaN and spin the loop.
#[must_use]
pub fn adaptive_sleep_secs(seconds_until_next: Option<f64>) -> f64 {
    match seconds_until_next {
        None => DEFAULT_SLEEP_SECS,
        Some(delta) if delta.is_nan() => MAX_SLEEP_SECS,
        Some(delta) => delta.clamp(MIN_SLEEP_SECS, MAX_SLEEP_SECS),
    }
}

/// Where the (external) scheduler loop is in its lifecycle.
///
/// The loop itself is deliberately absent: it needs cancellation and tokio
/// wiring. This type makes the two timing phases representable without any
/// clock access here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SchedulerPhase {
    /// The 10 s startup grace is still running.
    StartupGrace,
    /// Due-task scans may run.
    Running,
}

/// Typed state for the scheduler loop's timing decisions.
///
/// Construct it with [`SchedulerState::default`], call
/// [`SchedulerState::sleep_secs`] to decide how long to wait, and transition
/// to [`SchedulerPhase::Running`] with [`SchedulerState::ready`] once the
/// caller has actually waited out the grace period (using its own clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerState {
    /// The current phase.
    pub phase: SchedulerPhase,
}

impl Default for SchedulerState {
    fn default() -> Self {
        Self {
            phase: SchedulerPhase::StartupGrace,
        }
    }
}

impl SchedulerState {
    /// True once the startup grace has elapsed and scans may run.
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self.phase, SchedulerPhase::Running)
    }

    /// Consumes the grace phase, returning a ready state.
    #[must_use]
    pub const fn ready(self) -> Self {
        Self {
            phase: SchedulerPhase::Running,
        }
    }

    /// How long the caller should sleep before its next action.
    ///
    /// `seconds_until_next` is the delta to the earliest active `next_run`,
    /// supplied by the caller from a clock; this function never reads one.
    #[must_use]
    pub fn sleep_secs(&self, seconds_until_next: Option<f64>) -> f64 {
        match self.phase {
            SchedulerPhase::StartupGrace => STARTUP_GRACE_SECS,
            SchedulerPhase::Running => adaptive_sleep_secs(seconds_until_next),
        }
    }
}

#[cfg(test)]
mod tests {
    use {
        super::{
            DEFAULT_SLEEP_SECS, MAX_SLEEP_SECS, MIN_SLEEP_SECS, NaiveDateTime, STARTUP_GRACE_SECS,
            ScheduleKind, SchedulerPhase, SchedulerState, TaskFields, TaskSchedule, TaskType,
            TaskValidationError, TriggerType, adaptive_sleep_secs, compute_next_run, validate_task,
        },
        std::error::Error,
    };

    type TimezoneCase<'a> = (
        ScheduleKind,
        Option<&'a str>,
        Option<i64>,
        Option<&'a str>,
        &'a str,
        &'a str,
    );

    fn date(text: &str) -> NaiveDateTime {
        NaiveDateTime::parse(text).expect("valid test date")
    }

    fn schedule<'a>(
        kind: ScheduleKind,
        time: Option<&'a str>,
        day: Option<i64>,
        date: Option<NaiveDateTime>,
        cron: Option<&'a str>,
        timezone: Option<&'a str>,
    ) -> TaskSchedule<'a> {
        TaskSchedule {
            kind,
            time,
            day,
            date,
            cron,
            timezone,
        }
    }

    fn check(
        kind: ScheduleKind,
        time: Option<&str>,
        day: Option<i64>,
        when: &str,
        expected: Option<&str>,
    ) {
        let spec = schedule(kind, time, day, None, None, None);
        assert_eq!(
            compute_next_run(&spec, date(when))
                .map(NaiveDateTime::iso)
                .as_deref(),
            expected,
            "{spec:?} after {when}"
        );
    }

    fn check_cron(expression: &str, when: &str, expected: &str, tz: Option<&str>) {
        let spec = schedule(ScheduleKind::Cron, None, None, None, Some(expression), tz);
        assert_eq!(
            compute_next_run(&spec, date(when))
                .map(NaiveDateTime::iso)
                .as_deref(),
            Some(expected),
            "{spec:?} after {when}"
        );
    }

    // Every vector below was recorded from the real Python `compute_next_run`
    // by the rust-anything oracle (`diff` 82/82, `gate` pass). A stubbed or
    // simplified implementation fails this table.

    #[test]
    fn monthly_vectors_clamp_to_short_months() {
        let m = ScheduleKind::Monthly;
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-02-15T12:00:00",
            Some("2026-02-28T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(30),
            "2026-02-01T12:00:00",
            Some("2026-02-28T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(29),
            "2026-02-01T12:00:00",
            Some("2026-02-28T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(29),
            "2028-02-01T12:00:00",
            Some("2028-02-29T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-04-01T12:00:00",
            Some("2026-04-30T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-02-28T10:00:00",
            Some("2026-03-31T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(15),
            "2026-06-10T12:00:00",
            Some("2026-06-15T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(15),
            "2026-06-20T12:00:00",
            Some("2026-07-15T09:00:00"),
        );
    }

    #[test]
    fn monthly_vectors_roll_forward_and_year_boundary() {
        let m = ScheduleKind::Monthly;
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-12-31T10:00:00",
            Some("2027-01-31T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-01-15T12:00:00",
            Some("2026-01-31T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2026-01-31T10:00:00",
            Some("2026-02-28T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2028-01-31T10:00:00",
            Some("2028-02-29T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "2000-01-31T10:00:00",
            Some("2000-02-29T09:00:00"),
        );
        check(
            m,
            Some("09:00"),
            Some(31),
            "1900-01-31T10:00:00",
            Some("1900-02-28T09:00:00"),
        );
        check(
            m,
            Some("00:00"),
            Some(31),
            "2026-03-31T00:00:01",
            Some("2026-04-30T00:00:00"),
        );
        check(
            m,
            Some("23:59"),
            Some(31),
            "2026-05-31T23:59:00",
            Some("2026-06-30T23:59:00"),
        );
    }

    #[test]
    fn malformed_input_vectors_fail_closed() {
        let d = ScheduleKind::Daily;
        for bad in ["9", "9am", "09", "9:", ":30", "abc", "25:00", "09:99", ""] {
            check(d, Some(bad), None, "2026-06-02T12:00:00", None);
        }
        check(
            ScheduleKind::Weekly,
            Some("9am"),
            Some(1),
            "2026-06-02T12:00:00",
            None,
        );
        check(
            ScheduleKind::Monthly,
            Some("25:00"),
            Some(1),
            "2026-06-02T12:00:00",
            None,
        );
        check(
            ScheduleKind::Monthly,
            Some("09:00"),
            Some(-5),
            "2026-02-15T12:00:00",
            Some("2026-02-28T09:00:00"),
        );
        check(
            ScheduleKind::Monthly,
            Some("09:00"),
            Some(99),
            "2026-02-15T12:00:00",
            Some("2026-02-28T09:00:00"),
        );
        let invalid = schedule(
            ScheduleKind::Cron,
            Some("09:00"),
            None,
            None,
            Some("garbage"),
            None,
        );
        assert_eq!(
            compute_next_run(&invalid, date("2026-06-02T12:34:00")),
            None
        );
        let no_expression = schedule(ScheduleKind::Cron, None, None, None, None, None);
        assert_eq!(
            compute_next_run(&no_expression, date("2026-06-02T12:34:00")),
            None
        );
        for bad in [
            "",
            "2025-02-30T00:00:00",
            "2026-13-01T00:00:00",
            "2026-06-02T25:00:00",
            "2026-06-02T00:00:00+02:00",
        ] {
            assert_eq!(NaiveDateTime::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn daily_and_weekly_vectors_match() {
        let d = ScheduleKind::Daily;
        check(
            d,
            Some("09:00"),
            None,
            "2026-06-02T08:00:00",
            Some("2026-06-02T09:00:00"),
        );
        check(
            d,
            Some("09:00"),
            None,
            "2026-06-02T09:00:00",
            Some("2026-06-03T09:00:00"),
        );
        check(
            d,
            Some("09:00"),
            None,
            "2026-06-02T09:00:01",
            Some("2026-06-03T09:00:00"),
        );
        check(
            d,
            Some("00:00"),
            None,
            "2026-12-31T23:59:59",
            Some("2027-01-01T00:00:00"),
        );
        check(
            d,
            Some("23:59"),
            None,
            "2024-02-28T12:00:00",
            Some("2024-02-28T23:59:00"),
        );
        let w = ScheduleKind::Weekly;
        check(
            w,
            Some("09:00"),
            Some(0),
            "2026-06-01T08:00:00",
            Some("2026-06-01T09:00:00"),
        );
        check(
            w,
            Some("09:00"),
            Some(0),
            "2026-06-01T09:00:00",
            Some("2026-06-08T09:00:00"),
        );
        check(
            w,
            Some("09:00"),
            Some(5),
            "2026-06-02T12:00:00",
            Some("2026-06-06T09:00:00"),
        );
        check(
            w,
            Some("09:00"),
            Some(6),
            "2026-06-07T12:00:00",
            Some("2026-06-14T09:00:00"),
        );
        check(
            w,
            Some("09:00"),
            None,
            "2026-06-02T12:00:00",
            Some("2026-06-08T09:00:00"),
        );
    }

    #[test]
    fn once_and_unscheduled_vectors_match() {
        let once = |value: &str| {
            schedule(
                ScheduleKind::Once,
                None,
                None,
                Some(date(value)),
                None,
                None,
            )
        };
        for (spec, when, expected) in [
            (
                once("2026-07-01T08:00:00"),
                "2026-06-02T12:00:00",
                Some("2026-07-01T08:00:00"),
            ),
            (once("2026-06-01T08:00:00"), "2026-06-02T12:00:00", None),
            (once("2026-06-02T12:00:00"), "2026-06-02T12:00:00", None),
        ] {
            assert_eq!(
                compute_next_run(&spec, date(when))
                    .map(NaiveDateTime::iso)
                    .as_deref(),
                expected
            );
        }
        check(
            ScheduleKind::Unscheduled,
            Some("09:00"),
            Some(1),
            "2026-06-02T12:00:00",
            None,
        );
    }

    #[test]
    fn cron_vectors_match_recorded_python_outputs() {
        check_cron(
            "0 * * * *",
            "2026-06-02T12:34:00",
            "2026-06-02T13:00:00",
            None,
        );
        check_cron(
            "*/5 * * * *",
            "2026-06-02T12:34:56",
            "2026-06-02T12:35:00",
            None,
        );
        check_cron(
            "0 */2 * * *",
            "2026-06-02T12:34:00",
            "2026-06-02T14:00:00",
            None,
        );
        check_cron(
            "30 2 * * 1-5",
            "2026-06-02T01:00:00",
            "2026-06-02T02:30:00",
            None,
        );
        check_cron(
            "30 2 * * 1-5",
            "2026-06-05T03:00:00",
            "2026-06-08T02:30:00",
            None,
        );
        check_cron(
            "0 0 1 * *",
            "2026-06-02T12:00:00",
            "2026-07-01T00:00:00",
            None,
        );
        check_cron(
            "0 0 1 1 *",
            "2026-12-31T12:00:00",
            "2027-01-01T00:00:00",
            None,
        );
        check_cron(
            "15 14 31 1,3,5 *",
            "2026-06-02T12:00:00",
            "2027-01-31T14:15:00",
            None,
        );
        check_cron(
            "0 6,18 * * *",
            "2026-06-02T12:00:00",
            "2026-06-02T18:00:00",
            None,
        );
    }

    #[test]
    fn timezone_vectors_match_recorded_python_outputs_including_dst() {
        let ny = Some("America/New_York");
        let berlin = Some("Europe/Berlin");
        let cases: &[TimezoneCase<'_>] = &[
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                ny,
                "2026-03-08T12:00:00",
                "2026-03-08T13:00:00",
            ),
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                ny,
                "2026-11-01T12:00:00",
                "2026-11-01T14:00:00",
            ),
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                berlin,
                "2026-03-29T12:00:00",
                "2026-03-30T07:00:00",
            ),
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                berlin,
                "2026-10-25T12:00:00",
                "2026-10-26T08:00:00",
            ),
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                Some("UTC"),
                "2026-06-02T12:00:00",
                "2026-06-03T09:00:00",
            ),
            (
                ScheduleKind::Daily,
                Some("09:00"),
                None,
                Some("Not/AZone"),
                "2026-06-02T12:00:00",
                "2026-06-03T09:00:00",
            ),
            (
                ScheduleKind::Weekly,
                Some("09:00"),
                Some(0),
                ny,
                "2026-06-02T12:00:00",
                "2026-06-08T13:00:00",
            ),
            (
                ScheduleKind::Monthly,
                Some("09:00"),
                Some(31),
                ny,
                "2026-02-15T12:00:00",
                "2026-02-28T14:00:00",
            ),
            (
                ScheduleKind::Monthly,
                Some("09:00"),
                Some(31),
                ny,
                "2026-02-28T15:00:00",
                "2026-03-31T13:00:00",
            ),
        ];
        for (kind, time, day, tz, when, expected) in cases {
            let spec = schedule(*kind, *time, *day, None, None, *tz);
            assert_eq!(
                compute_next_run(&spec, date(when))
                    .map(NaiveDateTime::iso)
                    .as_deref(),
                Some(*expected),
                "{spec:?} after {when}"
            );
        }
        check_cron(
            "0 * * * *",
            "2026-06-02T12:34:00",
            "2026-06-02T13:00:00",
            ny,
        );
    }

    /// A caller must not be able to build a corrupt instant and hand it to the
    /// store, which writes `next_run` verbatim.
    #[test]
    fn naive_datetime_cannot_be_built_in_an_invalid_state() {
        assert!(NaiveDateTime::new(2026, 2, 28, 9, 30, 0).is_some());
        assert!(NaiveDateTime::new(2024, 2, 29, 9, 30, 0).is_some());
        assert!(NaiveDateTime::new(2026, 2, 29, 9, 30, 0).is_none());
        assert!(NaiveDateTime::new(2026, 13, 1, 9, 30, 0).is_none());
        assert!(NaiveDateTime::new(2026, 0, 1, 9, 30, 0).is_none());
        assert!(NaiveDateTime::new(2026, 1, 0, 9, 30, 0).is_none());
        assert!(NaiveDateTime::new(2026, 1, 1, 24, 0, 0).is_none());
        assert!(NaiveDateTime::new(2026, 1, 1, 9, 60, 0).is_none());
        assert!(NaiveDateTime::new(2026, 1, 1, 9, 30, 60).is_none());
        let value = NaiveDateTime::new(2026, 6, 5, 8, 7, 6).expect("valid");
        assert_eq!((value.year(), value.month(), value.day()), (2026, 6, 5));
        assert_eq!((value.hour(), value.minute(), value.second()), (8, 7, 6));
    }

    #[test]
    fn stored_and_iso_shapes_round_trip() {
        let value = date("2026-02-28T09:00:00");
        assert_eq!(value.sql_text(), "2026-02-28 09:00:00.000000");
        assert_eq!(NaiveDateTime::parse(&value.sql_text()), Some(value));
        assert_eq!(
            NaiveDateTime::parse("2026-02-28 09:00:00.123456+00:00"),
            Some(value)
        );
        assert_eq!(NaiveDateTime::from_epoch_secs(value.epoch_secs()), value);
    }

    #[test]
    fn schedule_vocabulary_covers_all_six_kinds_and_three_task_types() {
        for (kind, text) in [
            (ScheduleKind::Once, Some("once")),
            (ScheduleKind::Daily, Some("daily")),
            (ScheduleKind::Weekly, Some("weekly")),
            (ScheduleKind::Monthly, Some("monthly")),
            (ScheduleKind::Cron, Some("cron")),
            (ScheduleKind::Unscheduled, None),
        ] {
            assert_eq!(ScheduleKind::parse(text), kind);
            assert_eq!(kind.as_str(), text);
        }
        assert_eq!(
            ScheduleKind::parse(Some("yearly")),
            ScheduleKind::Unscheduled
        );
        for (task_type, text) in [
            (TaskType::Llm, "llm"),
            (TaskType::Action, "action"),
            (TaskType::Research, "research"),
        ] {
            assert_eq!(TaskType::parse(Some(text)), task_type);
            assert_eq!(task_type.as_str(), text);
        }
        assert_eq!(TriggerType::parse(None), TriggerType::Schedule);
        assert_eq!(TriggerType::Webhook.as_str(), "webhook");
    }

    #[test]
    fn create_validation_matches_the_python_route() {
        let base = TaskFields {
            task_type: TaskType::Llm,
            prompt: Some("summarise"),
            action: None,
            trigger_type: TriggerType::Schedule,
            trigger_event: None,
            trigger_count: None,
            schedule: schedule(ScheduleKind::Daily, Some("09:00"), None, None, None, None),
        };
        assert!(validate_task(&base).is_ok());
        assert_eq!(
            validate_task(&TaskFields {
                prompt: None,
                ..base
            }),
            Err(TaskValidationError::MissingPrompt)
        );
        let action = TaskFields {
            task_type: TaskType::Action,
            prompt: None,
            action: Some("tidy_sessions"),
            ..base
        };
        assert!(validate_task(&action).is_ok());
        assert_eq!(
            validate_task(&TaskFields {
                action: None,
                ..action
            }),
            Err(TaskValidationError::MissingAction)
        );
        assert_eq!(
            validate_task(&TaskFields {
                schedule: schedule(ScheduleKind::Unscheduled, None, None, None, None, None),
                ..base
            }),
            Err(TaskValidationError::MissingSchedule)
        );
        assert_eq!(
            validate_task(&TaskFields {
                schedule: schedule(ScheduleKind::Cron, None, None, None, None, None),
                ..base
            }),
            Err(TaskValidationError::MissingCron)
        );
        let event = TaskFields {
            trigger_type: TriggerType::Event,
            trigger_event: Some("session_created"),
            trigger_count: Some(5),
            schedule: schedule(ScheduleKind::Unscheduled, None, None, None, None, None),
            ..base
        };
        assert!(validate_task(&event).is_ok());
        assert_eq!(
            validate_task(&TaskFields {
                trigger_event: None,
                ..event
            }),
            Err(TaskValidationError::MissingEvent)
        );
        assert_eq!(
            validate_task(&TaskFields {
                trigger_count: None,
                ..event
            }),
            Err(TaskValidationError::MissingTriggerCount)
        );
        assert!(
            TaskValidationError::MissingCron
                .to_string()
                .contains("Cron expression")
        );
        let boxed: Box<dyn Error> = Box::new(TaskValidationError::MissingCron);
        assert!(boxed.to_string().contains("Cron"));
    }

    /// Python's create route runs `croniter(...)` and rejects a malformed
    /// expression with 400 "Invalid cron expression" instead of storing a task
    /// whose `compute_next_run` fails closed and which therefore never fires.
    #[test]
    fn create_validation_rejects_malformed_cron() {
        let base = TaskFields {
            task_type: TaskType::Llm,
            prompt: Some("summarise"),
            action: None,
            trigger_type: TriggerType::Schedule,
            trigger_event: None,
            trigger_count: None,
            schedule: schedule(ScheduleKind::Daily, Some("09:00"), None, None, None, None),
        };
        assert_eq!(
            validate_task(&TaskFields {
                schedule: schedule(
                    ScheduleKind::Cron,
                    None,
                    None,
                    None,
                    Some("not a cron"),
                    None,
                ),
                ..base
            }),
            Err(TaskValidationError::InvalidCron)
        );
        assert_eq!(
            TaskValidationError::InvalidCron.to_string(),
            "Invalid cron expression"
        );
        assert!(
            validate_task(&TaskFields {
                schedule: schedule(
                    ScheduleKind::Cron,
                    None,
                    None,
                    None,
                    Some("0 9 * * 1-5"),
                    None,
                ),
                ..base
            })
            .is_ok()
        );
    }

    #[expect(
        clippy::float_cmp,
        reason = "the timing policy clamps to exact constants; a tolerance would hide a changed bound"
    )]
    #[test]
    fn timing_policy_is_pinned() {
        assert_eq!(adaptive_sleep_secs(None), DEFAULT_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(-100.0)), MIN_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(0.0)), MIN_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(1.5)), 1.5);
        assert_eq!(adaptive_sleep_secs(Some(13.4)), 13.4);
        assert_eq!(adaptive_sleep_secs(Some(60.0)), MAX_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(3_600.0)), MAX_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(f64::INFINITY)), MAX_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(f64::NEG_INFINITY)), MIN_SLEEP_SECS);
        assert_eq!(adaptive_sleep_secs(Some(f64::NAN)), MAX_SLEEP_SECS);
        assert_eq!(
            (
                MIN_SLEEP_SECS,
                MAX_SLEEP_SECS,
                DEFAULT_SLEEP_SECS,
                STARTUP_GRACE_SECS
            ),
            (1.0, 60.0, 60.0, 10.0)
        );
    }

    const ORACLE_CASES: &str = concat!(
        "monthly|09:00|31||2026-02-15T12:00:00|||2026-02-28T09:00:00\n",
        "monthly|09:00|30||2026-02-01T12:00:00|||2026-02-28T09:00:00\n",
        "monthly|09:00|29||2026-02-01T12:00:00|||2026-02-28T09:00:00\n",
        "monthly|09:00|29||2028-02-01T12:00:00|||2028-02-29T09:00:00\n",
        "monthly|09:00|31||2026-04-01T12:00:00|||2026-04-30T09:00:00\n",
        "monthly|09:00|31||2026-02-28T10:00:00|||2026-03-31T09:00:00\n",
        "monthly|09:00|15||2026-06-10T12:00:00|||2026-06-15T09:00:00\n",
        "monthly|09:00|15||2026-06-20T12:00:00|||2026-07-15T09:00:00\n",
        "monthly|09:00|31||2026-12-31T10:00:00|||2027-01-31T09:00:00\n",
        "monthly|09:00|31||2026-01-15T12:00:00|||2026-01-31T09:00:00\n",
        "monthly|09:00|31||2026-01-31T10:00:00|||2026-02-28T09:00:00\n",
        "monthly|09:00|31||2028-01-31T10:00:00|||2028-02-29T09:00:00\n",
        "monthly|09:00|31||2000-01-31T10:00:00|||2000-02-29T09:00:00\n",
        "monthly|09:00|31||1900-01-31T10:00:00|||1900-02-28T09:00:00\n",
        "monthly|00:00|31||2026-03-31T00:00:01|||2026-04-30T00:00:00\n",
        "monthly|23:59|31||2026-05-31T23:59:00|||2026-06-30T23:59:00\n",
        "monthly|09:00|-5||2026-02-15T12:00:00|||2026-02-28T09:00:00\n",
        "monthly|09:00|99||2026-02-15T12:00:00|||2026-02-28T09:00:00\n",
        "monthly||15||2026-02-15T12:00:00|||\n",
        "daily|9|-1||2026-06-02T12:00:00|||\n",
        "daily|9am|-1||2026-06-02T12:00:00|||\n",
        "daily|09|-1||2026-06-02T12:00:00|||\n",
        "daily|9:|-1||2026-06-02T12:00:00|||\n",
        "daily|:30|-1||2026-06-02T12:00:00|||\n",
        "daily|abc|-1||2026-06-02T12:00:00|||\n",
        "daily|25:00|-1||2026-06-02T12:00:00|||\n",
        "daily|09:99|-1||2026-06-02T12:00:00|||\n",
        "daily||-1||2026-06-02T12:00:00|||\n",
        "daily|09:00|-1||2026-06-02T08:00:00|||2026-06-02T09:00:00\n",
        "daily|09:00|-1||2026-06-02T09:00:00|||2026-06-03T09:00:00\n",
        "daily|09:00|-1||2026-06-02T09:00:01|||2026-06-03T09:00:00\n",
        "daily|00:00|-1||2026-12-31T23:59:59|||2027-01-01T00:00:00\n",
        "daily|23:59|-1||2024-02-28T12:00:00|||2024-02-28T23:59:00\n",
        "weekly|9am|1||2026-06-02T12:00:00|||\n",
        "monthly|25:00|1||2026-06-02T12:00:00|||\n",
        "weekly|09:00|0||2026-06-01T08:00:00|||2026-06-01T09:00:00\n",
        "weekly|09:00|0||2026-06-01T09:00:00|||2026-06-08T09:00:00\n",
        "weekly|09:00|5||2026-06-02T12:00:00|||2026-06-06T09:00:00\n",
        "weekly|09:00|6||2026-06-07T12:00:00|||2026-06-14T09:00:00\n",
        "weekly|09:00|-1||2026-06-02T12:00:00|||2026-06-08T09:00:00\n",
        "once||-1|2026-07-01T08:00:00|2026-06-02T12:00:00|||2026-07-01T08:00:00\n",
        "once||-1|2026-06-01T08:00:00|2026-06-02T12:00:00|||\n",
        "once||-1|2026-06-02T12:00:00|2026-06-02T12:00:00|||\n",
        "cron||-1||2026-06-02T12:34:00|||\n",
        "cron|09:00|-1||2026-06-02T12:34:00|garbage||\n",
        "yearly|09:00|1||2026-06-02T12:00:00|||\n",
        "|09:00|1||2026-06-02T12:00:00|||\n",
        "cron||-1||2026-06-02T12:34:00|0 * * * *||2026-06-02T13:00:00\n",
        "cron||-1||2026-06-02T12:34:56|*/5 * * * *||2026-06-02T12:35:00\n",
        "cron||-1||2026-06-02T12:34:00|0 */2 * * *||2026-06-02T14:00:00\n",
        "cron||-1||2026-06-02T01:00:00|30 2 * * 1-5||2026-06-02T02:30:00\n",
        "cron||-1||2026-06-05T03:00:00|30 2 * * 1-5||2026-06-08T02:30:00\n",
        "cron||-1||2026-06-02T12:00:00|0 0 1 * *||2026-07-01T00:00:00\n",
        "cron||-1||2026-12-31T12:00:00|0 0 1 1 *||2027-01-01T00:00:00\n",
        "cron||-1||2026-06-02T12:00:00|15 14 31 1,3,5 *||2027-01-31T14:15:00\n",
        "cron||-1||2026-06-02T12:00:00|0 6,18 * * *||2026-06-02T18:00:00\n",
        "daily|09:00|-1||2026-03-08T12:00:00||America/New_York|2026-03-08T13:00:00\n",
        "daily|09:00|-1||2026-11-01T12:00:00||America/New_York|2026-11-01T14:00:00\n",
        "daily|09:00|-1||2026-03-29T12:00:00||Europe/Berlin|2026-03-30T07:00:00\n",
        "daily|09:00|-1||2026-10-25T12:00:00||Europe/Berlin|2026-10-26T08:00:00\n",
        "daily|09:00|-1||2026-06-02T12:00:00||UTC|2026-06-03T09:00:00\n",
        "daily|09:00|-1||2026-06-02T12:00:00||Not/AZone|2026-06-03T09:00:00\n",
        "weekly|09:00|0||2026-06-02T12:00:00||America/New_York|2026-06-08T13:00:00\n",
        "monthly|09:00|31||2026-02-15T12:00:00||America/New_York|2026-02-28T14:00:00\n",
        "monthly|09:00|31||2026-02-28T15:00:00||America/New_York|2026-03-31T13:00:00\n",
        "once||-1|2026-07-01T08:00:00|2026-06-02T12:00:00||America/New_York|2026-07-01T08:00:00\n",
        "cron||-1||2026-06-02T12:34:00|0 * * * *|America/New_York|2026-06-02T13:00:00\n",
        "SLEEP|-100.0|1.0\n",
        "SLEEP|-1.0|1.0\n",
        "SLEEP|0.0|1.0\n",
        "SLEEP|0.5|1.0\n",
        "SLEEP|1.0|1.0\n",
        "SLEEP|1.5|1.5\n",
        "SLEEP|13.4|13.4\n",
        "SLEEP|59.9|59.9\n",
        "SLEEP|60.0|60.0\n",
        "SLEEP|60.1|60.0\n",
        "SLEEP|3600.0|60.0\n",
        "SLEEP|1000000000000.0|60.0\n",
        "SLEEP|Infinity|60.0\n",
        "SLEEP|-Infinity|1.0\n",
        "SLEEP|NaN|60.0\n",
    );

    #[test]
    #[expect(
        clippy::float_cmp,
        reason = "recorded outputs are exact constants; a tolerance would hide a changed bound"
    )]
    fn every_recorded_oracle_case_matches_production_code() {
        for line in ORACLE_CASES.lines() {
            let fields: Vec<&str> = line.split('|').collect();
            if fields[0] == "SLEEP" {
                let delta = match fields[1] {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    value => value.parse().expect("recorded delta"),
                };
                let expected: f64 = fields[2].parse().expect("recorded sleep");
                assert_eq!(adaptive_sleep_secs(Some(delta)), expected, "{line}");
                continue;
            }
            let [kind, time, day, stored_date, after, cron, tz, expected]: [&str; 8] =
                fields.try_into().expect("recorded case has eight fields");
            let spec = schedule(
                ScheduleKind::parse(Some(kind)),
                if time.is_empty() { None } else { Some(time) },
                (day != "-1").then(|| day.parse().expect("recorded day")),
                if stored_date.is_empty() {
                    None
                } else {
                    Some(date(stored_date))
                },
                if cron.is_empty() { None } else { Some(cron) },
                if tz.is_empty() { None } else { Some(tz) },
            );
            let actual = compute_next_run(&spec, date(after)).map(NaiveDateTime::iso);
            assert_eq!(
                actual.as_deref(),
                if expected.is_empty() {
                    None
                } else {
                    Some(expected)
                },
                "{line}"
            );
        }
    }

    #[test]
    #[expect(
        clippy::float_cmp,
        reason = "the state machine returns the exact grace and clamp constants"
    )]
    fn scheduler_state_is_a_clockless_two_phase_machine() {
        let initial = SchedulerState::default();
        assert_eq!(initial.phase, SchedulerPhase::StartupGrace);
        assert!(!initial.is_ready());
        assert_eq!(initial.sleep_secs(Some(0.2)), STARTUP_GRACE_SECS);
        let running = initial.ready();
        assert!(running.is_ready());
        assert_eq!(running.sleep_secs(Some(0.2)), MIN_SLEEP_SECS);
        assert_eq!(running.sleep_secs(Some(42.0)), 42.0);
        assert_eq!(running.sleep_secs(None), DEFAULT_SLEEP_SECS);
    }
}
