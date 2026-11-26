use std::fmt;
use std::time::Duration;

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, NaiveDate, NaiveDateTime,
    NaiveTime, TimeZone, Timelike, Utc, Weekday,
};
use chrono_tz::Tz;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const USEC_PER_MSEC: u128 = 1_000;
const USEC_PER_SEC: u128 = 1_000_000;
const USEC_PER_MIN: u128 = 60 * USEC_PER_SEC;
const USEC_PER_HOUR: u128 = 3_600 * USEC_PER_SEC;
const USEC_PER_DAY: u128 = 86_400 * USEC_PER_SEC;
const USEC_PER_WEEK: u128 = 604_800 * USEC_PER_SEC;
/// Matches systemd `USEC_PER_YEAR = 365.25 * 86400s`.
const USEC_PER_YEAR: u128 = 31_557_600 * USEC_PER_SEC;
/// Matches systemd `USEC_PER_MONTH = USEC_PER_YEAR / 12 = 30.4375 * 86400s`.
const USEC_PER_MONTH: u128 = USEC_PER_YEAR / 12;

/// Bound parsed durations to `i64::MAX` microseconds so conversions to both
/// `std::time::Duration` and `chrono::Duration` are always infallible.
const MAX_TIMESPAN_MICROS: u128 = i64::MAX as u128;

const YEAR_MIN: i32 = 1970;
const YEAR_MAX: i32 = 2199;
const SEC_US_MAX: i32 = 59_999_999;
const SEC_UNIT_US: i32 = 1_000_000;
const ALL_WEEKDAYS_MASK: u8 = 0x7f;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeParseError {
    pub input: String,
    pub reason: String,
}

impl TimeParseError {
    fn new(input: &str, reason: impl Into<String>) -> Self {
        Self {
            input: input.to_owned(),
            reason: reason.into(),
        }
    }
}

impl fmt::Display for TimeParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid systemd.time specification {:?}: {}",
            self.input, self.reason
        )
    }
}

impl std::error::Error for TimeParseError {}

/// A `systemd.time(7)` time span duration with microsecond precision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TimeSpan(Duration);

impl TimeSpan {
    pub const ZERO: Self = Self(Duration::ZERO);

    pub const fn from_secs(secs: u64) -> Self {
        Self(Duration::from_secs(secs))
    }

    pub const fn from_micros(micros: u64) -> Self {
        Self(Duration::from_micros(micros))
    }

    pub const fn as_duration(self) -> Duration {
        self.0
    }

    pub const fn as_secs(self) -> u64 {
        self.0.as_secs()
    }

    pub fn as_secs_f64(self) -> f64 {
        self.0.as_secs_f64()
    }

    pub const fn is_zero(self) -> bool {
        self.0.is_zero()
    }

    pub fn to_chrono_duration(self) -> ChronoDuration {
        let micros = self.0.as_micros().min(MAX_TIMESPAN_MICROS) as i64;
        ChronoDuration::microseconds(micros)
    }
}

impl fmt::Display for TimeSpan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_time_span(self.0))
    }
}

impl Serialize for TimeSpan {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for TimeSpan {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct TimeSpanVisitor;

        impl Visitor<'_> for TimeSpanVisitor {
            type Value = TimeSpan;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(r#"a systemd.time time span string (e.g. "10s", "1min", "1h 30m")"#)
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                parse_time_span(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(TimeSpanVisitor)
    }
}

/// Parses a `systemd.time(7)` time span string (e.g. `"10s"`, `"1min"`, `"1h 30m"`,
/// `"55s500ms"`, `"1.5h"`, `"1d"`, `"1w"`, `"3600"`).
pub fn parse_time_span(input: &str) -> Result<TimeSpan, TimeParseError> {
    if input.contains('\0') {
        return Err(TimeParseError::new(input, "must not contain NUL bytes"));
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(TimeParseError::new(input, "must not be empty"));
    }

    if trimmed == "infinity" {
        return Err(TimeParseError::new(
            input,
            "`infinity` is not supported for sisyphus intervals",
        ));
    }

    let mut rest = trimmed;
    let mut total_us: u128 = 0;
    let mut components = 0usize;

    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }

        if let Some(after_plus) = rest.strip_prefix('+') {
            if components > 0 {
                return Err(TimeParseError::new(
                    input,
                    "unexpected `+` inside time span",
                ));
            }
            rest = after_plus;
        } else if rest.starts_with('-') {
            return Err(TimeParseError::new(input, "time span must not be negative"));
        }

        // Parse numeric literal: DIGITS | DIGITS.DIGITS | .DIGITS (reject trailing dot like `1.s`).
        let num_start = rest;
        let mut idx = 0;
        let bytes = rest.as_bytes();
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let whole_str = &num_start[..idx];

        let frac_str = if idx < bytes.len() && bytes[idx] == b'.' {
            idx += 1;
            let frac_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == frac_start {
                return Err(TimeParseError::new(
                    input,
                    "decimal point must be followed by digits",
                ));
            }
            &num_start[frac_start..idx]
        } else {
            ""
        };

        if whole_str.is_empty() && frac_str.is_empty() {
            return Err(TimeParseError::new(input, "expected numeric value"));
        }

        rest = rest[idx..].trim_start();

        // Parse optional unit token (stop before whitespace, digits, '.', '+', '-').
        let mut unit_end = 0;
        for (pos, ch) in rest.char_indices() {
            if ch.is_ascii_whitespace() || ch.is_ascii_digit() || matches!(ch, '.' | '+' | '-') {
                break;
            }
            unit_end = pos + ch.len_utf8();
        }
        let unit_str = &rest[..unit_end];
        rest = &rest[unit_end..];

        let unit_us: u128 = match unit_str {
            "" => USEC_PER_SEC,
            "usec" | "us" | "μs" | "µs" => 1,
            "msec" | "ms" => USEC_PER_MSEC,
            "seconds" | "second" | "sec" | "s" => USEC_PER_SEC,
            "minutes" | "minute" | "min" | "m" => USEC_PER_MIN,
            "hours" | "hour" | "hr" | "h" => USEC_PER_HOUR,
            "days" | "day" | "d" => USEC_PER_DAY,
            "weeks" | "week" | "w" => USEC_PER_WEEK,
            "months" | "month" | "M" => USEC_PER_MONTH,
            "years" | "year" | "y" => USEC_PER_YEAR,
            other => {
                return Err(TimeParseError::new(
                    input,
                    format!("unknown time span unit {other:?}"),
                ));
            }
        };

        let whole_us = if whole_str.is_empty() {
            0u128
        } else {
            let whole: u128 = whole_str
                .parse()
                .map_err(|_| TimeParseError::new(input, "numeric value overflow"))?;
            whole
                .checked_mul(unit_us)
                .ok_or_else(|| TimeParseError::new(input, "time span overflow"))?
        };

        let frac_us = if frac_str.is_empty() {
            0u128
        } else {
            // 15 fractional digits * USEC_PER_YEAR (~3.16e13) < 3.2e28 << u128::MAX (~3.4e38).
            let take = frac_str.len().min(15);
            let frac_num: u128 = frac_str[..take]
                .parse()
                .map_err(|_| TimeParseError::new(input, "invalid fractional digits"))?;
            let denom = 10u128.pow(take as u32);
            let scaled = frac_num
                .checked_mul(unit_us)
                .ok_or_else(|| TimeParseError::new(input, "time span overflow"))?;
            (scaled + denom / 2) / denom
        };

        let comp_us = whole_us
            .checked_add(frac_us)
            .ok_or_else(|| TimeParseError::new(input, "time span overflow"))?;
        total_us = total_us
            .checked_add(comp_us)
            .ok_or_else(|| TimeParseError::new(input, "time span overflow"))?;

        if total_us > MAX_TIMESPAN_MICROS {
            return Err(TimeParseError::new(
                input,
                "time span exceeds maximum supported duration",
            ));
        }

        components += 1;
    }

    if components == 0 {
        return Err(TimeParseError::new(input, "must not be empty"));
    }

    Ok(TimeSpan(Duration::from_micros(total_us as u64)))
}

/// Formats a `Duration` as a canonical `systemd.time(7)` time span string.
pub fn format_time_span(duration: Duration) -> String {
    let total_us = duration.as_micros();
    if total_us == 0 {
        return "0s".to_owned();
    }
    if total_us.is_multiple_of(USEC_PER_YEAR) {
        return format!("{}y", total_us / USEC_PER_YEAR);
    }
    if total_us.is_multiple_of(USEC_PER_MONTH) {
        return format!("{}month", total_us / USEC_PER_MONTH);
    }

    let mut rem = total_us;
    let mut parts = Vec::new();
    for (unit_us, suffix) in [
        (USEC_PER_WEEK, "w"),
        (USEC_PER_DAY, "d"),
        (USEC_PER_HOUR, "h"),
        (USEC_PER_MIN, "min"),
        (USEC_PER_SEC, "s"),
        (USEC_PER_MSEC, "ms"),
        (1u128, "us"),
    ] {
        if rem >= unit_us {
            let qty = rem / unit_us;
            rem %= unit_us;
            parts.push(format!("{qty}{suffix}"));
        }
    }
    parts.join(" ")
}

/// Timezone for evaluating a `systemd.time(7)` calendar expression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalendarTimezone {
    /// Host local timezone (default when omitted in `systemd.time(7)`).
    Local,
    /// Coordinated Universal Time (`UTC`).
    Utc,
    /// Explicit IANA timezone (e.g. `Asia/Shanghai`, `America/New_York`).
    Iana(Tz),
}

impl CalendarTimezone {
    fn utc_to_local_components(self, dt: DateTime<Utc>) -> (i32, i32, i32, i32, i32, i32) {
        match self {
            Self::Local => {
                let l = dt.with_timezone(&Local);
                (
                    l.year(),
                    l.month() as i32,
                    l.day() as i32,
                    l.hour() as i32,
                    l.minute() as i32,
                    (l.second() as i32) * SEC_UNIT_US + (l.nanosecond() as i32) / 1_000,
                )
            }
            Self::Utc => (
                dt.year(),
                dt.month() as i32,
                dt.day() as i32,
                dt.hour() as i32,
                dt.minute() as i32,
                (dt.second() as i32) * SEC_UNIT_US + (dt.nanosecond() as i32) / 1_000,
            ),
            Self::Iana(tz) => {
                let l = dt.with_timezone(&tz);
                (
                    l.year(),
                    l.month() as i32,
                    l.day() as i32,
                    l.hour() as i32,
                    l.minute() as i32,
                    (l.second() as i32) * SEC_UNIT_US + (l.nanosecond() as i32) / 1_000,
                )
            }
        }
    }

    /// Resolves a local wall-clock time to UTC matching systemd's DST semantics:
    /// - Spring-forward gap (`LocalResult::None`): returns `None` (skipped).
    /// - Fall-back overlap (`LocalResult::Ambiguous(earliest, _)`): picks `earliest`
    ///   so calendar events fire once per wall-clock date/time, not twice.
    fn resolve_local(self, naive: NaiveDateTime) -> Option<DateTime<Utc>> {
        match self {
            Self::Utc => Some(Utc.from_utc_datetime(&naive)),
            Self::Local => match Local.from_local_datetime(&naive) {
                LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => {
                    Some(dt.with_timezone(&Utc))
                }
                LocalResult::None => None,
            },
            Self::Iana(tz) => match tz.from_local_datetime(&naive) {
                LocalResult::Single(dt) | LocalResult::Ambiguous(dt, _) => {
                    Some(dt.with_timezone(&Utc))
                }
                LocalResult::None => None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct CalendarItem {
    start: i32,
    stop: i32,
    /// `0` for single point (`start == stop`); `> 0` for range or repetition.
    repeat: i32,
    /// `true` when parsed from `start..stop[/repeat]`; `false` for single point or open-ended `start/repeat`.
    explicit_stop: bool,
}

/// A parsed `systemd.time(7)` calendar event specification (`OnCalendar=`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarSpec {
    /// Bitmask for Mon=bit0 .. Sun=bit6 (`0x7f` = any weekday).
    weekdays_bits: u8,
    end_of_month: bool,
    /// `None` means wildcard `*`.
    year: Option<Vec<CalendarItem>>,
    month: Option<Vec<CalendarItem>>,
    day: Option<Vec<CalendarItem>>,
    hour: Option<Vec<CalendarItem>>,
    minute: Option<Vec<CalendarItem>>,
    /// Stored in microseconds `0..=59_999_999`. `None` means wildcard `*` (whole seconds `0..=59`).
    second: Option<Vec<CalendarItem>>,
    timezone: CalendarTimezone,
}

impl CalendarSpec {
    /// Returns the timezone associated with this calendar event.
    pub const fn timezone(&self) -> CalendarTimezone {
        self.timezone
    }

    /// Computes the next occurrence strictly after `after` (at microsecond granularity),
    /// matching `systemd-analyze calendar --base-time`.
    ///
    /// Returns `None` if no future occurrence exists before year 2200.
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        // Advance strictly past `after` at microsecond granularity (rounding up any sub-microsecond nanos).
        let sub_us_nanos = after.timestamp_subsec_nanos() % 1_000;
        let bump_nanos = if sub_us_nanos == 0 {
            1_000
        } else {
            1_000 - sub_us_nanos
        };
        let search_start = after + ChronoDuration::nanoseconds(i64::from(bump_nanos));

        let (mut cur_year, mut cur_month, mut cur_day, mut cur_hour, mut cur_min, mut cur_sec_us) =
            self.timezone.utc_to_local_components(search_start);

        if cur_year < YEAR_MIN {
            cur_year = YEAR_MIN;
            cur_month = 1;
            cur_day = 1;
            cur_hour = 0;
            cur_min = 0;
            cur_sec_us = 0;
        }

        loop {
            if cur_year > YEAR_MAX {
                return None;
            }

            // 1. Year
            let y = next_component_match(self.year.as_deref(), cur_year, YEAR_MIN, YEAR_MAX, 1)?;
            if y > cur_year {
                cur_year = y;
                cur_month = 1;
                cur_day = 1;
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            }

            // 2. Month
            let Some(m) = next_component_match(self.month.as_deref(), cur_month, 1, 12, 1) else {
                cur_year += 1;
                cur_month = 1;
                cur_day = 1;
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            };
            if m > cur_month {
                cur_month = m;
                cur_day = 1;
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            }

            // 3. Day (including `~` end-of-month reversal and weekday mask)
            let Some(d) = self.next_matching_day(cur_year, cur_month, cur_day) else {
                if cur_month == 12 {
                    cur_year += 1;
                    cur_month = 1;
                } else {
                    cur_month += 1;
                }
                cur_day = 1;
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            };
            if d > cur_day {
                cur_day = d;
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            }

            // 4. Hour
            let Some(h) = next_component_match(self.hour.as_deref(), cur_hour, 0, 23, 1) else {
                advance_one_day(&mut cur_year, &mut cur_month, &mut cur_day);
                cur_hour = 0;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            };
            if h > cur_hour {
                cur_hour = h;
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            }

            // 5. Minute
            let Some(min) = next_component_match(self.minute.as_deref(), cur_min, 0, 59, 1) else {
                advance_one_hour(&mut cur_year, &mut cur_month, &mut cur_day, &mut cur_hour);
                cur_min = 0;
                cur_sec_us = 0;
                continue;
            };
            if min > cur_min {
                cur_min = min;
                cur_sec_us = 0;
                continue;
            }

            // 6. Second (in microseconds)
            let Some(sec_us) = next_component_match(
                self.second.as_deref(),
                cur_sec_us,
                0,
                SEC_US_MAX,
                SEC_UNIT_US,
            ) else {
                advance_one_minute(
                    &mut cur_year,
                    &mut cur_month,
                    &mut cur_day,
                    &mut cur_hour,
                    &mut cur_min,
                );
                cur_sec_us = 0;
                continue;
            };
            cur_sec_us = sec_us;

            let date = NaiveDate::from_ymd_opt(cur_year, cur_month as u32, cur_day as u32)?;
            let time = NaiveTime::from_hms_micro_opt(
                cur_hour as u32,
                cur_min as u32,
                (cur_sec_us / SEC_UNIT_US) as u32,
                (cur_sec_us % SEC_UNIT_US) as u32,
            )?;
            let naive = NaiveDateTime::new(date, time);

            if let Some(utc_dt) = self.timezone.resolve_local(naive)
                && utc_dt > after
            {
                return Some(utc_dt);
            }

            // Nonexistent spring-forward time or repeated fall-back wall time already <= `after`:
            // step forward by 1 microsecond and re-match.
            if cur_sec_us < SEC_US_MAX {
                cur_sec_us += 1;
            } else {
                advance_one_minute(
                    &mut cur_year,
                    &mut cur_month,
                    &mut cur_day,
                    &mut cur_hour,
                    &mut cur_min,
                );
                cur_sec_us = 0;
            }
        }
    }

    fn next_matching_day(&self, year: i32, month: i32, min_day: i32) -> Option<i32> {
        let dim = days_in_month(year, month);
        if min_day > dim {
            return None;
        }

        let mut day_mask: u32 = 0;
        match self.day.as_deref() {
            None => {
                for d in 1..=dim {
                    day_mask |= 1u32 << d;
                }
            }
            Some(items) if !self.end_of_month => {
                for item in items {
                    if item.repeat == 0 {
                        if item.start >= 1 && item.start <= dim {
                            day_mask |= 1u32 << item.start;
                        }
                    } else {
                        let upper = item.stop.min(dim);
                        let mut v = item.start;
                        while v <= upper {
                            if v >= 1 {
                                day_mask |= 1u32 << v;
                            }
                            v += item.repeat;
                        }
                    }
                }
            }
            Some(items) => {
                // `end_of_month == true` (`~`): offsets count backwards from the last day of month.
                for item in items {
                    if item.repeat == 0 {
                        if item.start >= 1 && item.start <= dim {
                            let cal_day = dim + 1 - item.start;
                            day_mask |= 1u32 << cal_day;
                        }
                    } else if item.explicit_stop {
                        // Range `~a..b[/r]`: offsets a, a+r, ... <= b.
                        let mut offset = item.start;
                        while offset <= item.stop {
                            if offset >= 1 && offset <= dim {
                                let cal_day = dim + 1 - offset;
                                day_mask |= 1u32 << cal_day;
                            }
                            offset += item.repeat;
                        }
                    } else {
                        // Open-ended `~a/r`: offsets a, a-r, ... >= 1 (stepping forward toward month end).
                        let mut offset = item.start;
                        while offset >= 1 {
                            if offset <= dim {
                                let cal_day = dim + 1 - offset;
                                day_mask |= 1u32 << cal_day;
                            }
                            offset -= item.repeat;
                        }
                    }
                }
            }
        }

        for d in min_day..=dim {
            if (day_mask & (1u32 << d)) == 0 {
                continue;
            }
            if self.weekdays_bits != ALL_WEEKDAYS_MASK {
                let date = NaiveDate::from_ymd_opt(year, month as u32, d as u32)?;
                let bit = weekday_bit(date.weekday());
                if (self.weekdays_bits & bit) == 0 {
                    continue;
                }
            }
            return Some(d);
        }

        None
    }
}

impl fmt::Display for CalendarSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.weekdays_bits != ALL_WEEKDAYS_MASK {
            write_weekdays(f, self.weekdays_bits)?;
            f.write_str(" ")?;
        }
        write_int_component(f, self.year.as_deref(), 4)?;
        f.write_str("-")?;
        write_int_component(f, self.month.as_deref(), 2)?;
        f.write_str(if self.end_of_month { "~" } else { "-" })?;
        write_int_component(f, self.day.as_deref(), 2)?;
        f.write_str(" ")?;
        write_int_component(f, self.hour.as_deref(), 2)?;
        f.write_str(":")?;
        write_int_component(f, self.minute.as_deref(), 2)?;
        f.write_str(":")?;
        write_second_component(f, self.second.as_deref())?;
        match self.timezone {
            CalendarTimezone::Local => {}
            CalendarTimezone::Utc => f.write_str(" UTC")?,
            CalendarTimezone::Iana(tz) => write!(f, " {}", tz.name())?,
        }
        Ok(())
    }
}

/// Parses a `systemd.time(7)` calendar event specification (`OnCalendar=`).
pub fn parse_calendar_spec(input: &str) -> Result<CalendarSpec, TimeParseError> {
    if input.contains('\0') {
        return Err(TimeParseError::new(input, "must not contain NUL bytes"));
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(TimeParseError::new(input, "must not be empty"));
    }

    let tokens: Vec<&str> = trimmed.split_ascii_whitespace().collect();
    if tokens.is_empty() {
        return Err(TimeParseError::new(input, "must not be empty"));
    }

    // Check special shorthands (case-insensitive) with optional timezone.
    if let Some(mut spec) = parse_shorthand(tokens[0]) {
        match tokens.len() {
            1 => return Ok(spec),
            2 => {
                spec.timezone = parse_timezone(input, tokens[1])?;
                return Ok(spec);
            }
            _ => {
                return Err(TimeParseError::new(
                    input,
                    "unexpected extra tokens after calendar shorthand",
                ));
            }
        }
    }

    let mut idx = 0;
    let mut has_any_part = false;

    // 1. Optional weekday list (e.g. `Mon..Fri`, `Sat,Sun`, `Wed,`).
    let weekdays_bits = if idx < tokens.len() && looks_like_weekday_token(tokens[idx]) {
        let raw_wd = tokens[idx];
        let cleaned = if idx + 1 < tokens.len() {
            raw_wd.strip_suffix(',').unwrap_or(raw_wd)
        } else {
            raw_wd
        };
        if let Some(bits) = try_parse_weekdays(cleaned) {
            idx += 1;
            has_any_part = true;
            bits
        } else {
            return Err(TimeParseError::new(
                input,
                format!("invalid weekday specification {raw_wd:?}"),
            ));
        }
    } else {
        ALL_WEEKDAYS_MASK
    };

    // 2. Optional date (`YYYY-MM-DD`, `MM-DD`, `YYYY-MM~DD`, `MM~DD`).
    let mut year = None;
    let mut month = None;
    let mut day = None;
    let mut end_of_month = false;

    if idx < tokens.len()
        && !tokens[idx].contains(':')
        && (tokens[idx].contains('-') || tokens[idx].contains('~'))
    {
        let (y, m, d, eom) = parse_date_token(input, tokens[idx])?;
        year = y;
        month = m;
        day = d;
        end_of_month = eom;
        idx += 1;
        has_any_part = true;
    }

    // 3. Optional time (`HH:MM` or `HH:MM:SS[.ffffff]`).
    let (hour, minute, second) = if idx < tokens.len() && tokens[idx].contains(':') {
        let parsed = parse_time_token(input, tokens[idx])?;
        idx += 1;
        has_any_part = true;
        parsed
    } else {
        (
            Some(vec![CalendarItem {
                start: 0,
                stop: 0,
                repeat: 0,
                explicit_stop: false,
            }]),
            Some(vec![CalendarItem {
                start: 0,
                stop: 0,
                repeat: 0,
                explicit_stop: false,
            }]),
            Some(vec![CalendarItem {
                start: 0,
                stop: 0,
                repeat: 0,
                explicit_stop: false,
            }]),
        )
    };

    if !has_any_part {
        return Err(TimeParseError::new(
            input,
            "missing weekday, date, or time component",
        ));
    }

    // 4. Optional timezone (must be the final token).
    let timezone = if idx < tokens.len() {
        if idx + 1 != tokens.len() {
            return Err(TimeParseError::new(
                input,
                format!("unexpected trailing token {:?}", tokens[idx + 1]),
            ));
        }
        parse_timezone(input, tokens[idx])?
    } else {
        CalendarTimezone::Local
    };

    Ok(CalendarSpec {
        weekdays_bits,
        end_of_month,
        year,
        month,
        day,
        hour,
        minute,
        second,
        timezone,
    })
}

/// A repository sync schedule: either a fixed `systemd.time(7)` time span or a
/// `systemd.time(7)` calendar event (`OnCalendar=`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncInterval {
    TimeSpan(TimeSpan),
    Calendar(CalendarSpec),
}

impl SyncInterval {
    pub const fn from_secs(secs: u64) -> Self {
        Self::TimeSpan(TimeSpan::from_secs(secs))
    }

    pub const fn as_time_span(&self) -> Option<TimeSpan> {
        match self {
            Self::TimeSpan(span) => Some(*span),
            Self::Calendar(_) => None,
        }
    }

    pub const fn as_calendar(&self) -> Option<&CalendarSpec> {
        match self {
            Self::TimeSpan(_) => None,
            Self::Calendar(spec) => Some(spec),
        }
    }

    /// Computes the next scheduled run timestamp after `last_invoke_time`.
    pub fn next_run_after(&self, last_invoke_time: DateTime<Utc>) -> Option<DateTime<Utc>> {
        match self {
            Self::TimeSpan(span) => Some(last_invoke_time + span.to_chrono_duration()),
            Self::Calendar(spec) => spec.next_after(last_invoke_time),
        }
    }

    /// Returns `true` if a run is due at `now` given `last_invoke_time`.
    pub fn is_due(&self, last_invoke_time: DateTime<Utc>, now: DateTime<Utc>) -> bool {
        self.next_run_after(last_invoke_time)
            .is_some_and(|next| now >= next)
    }

    /// Returns fixed interval seconds (`0` for calendar schedules).
    pub const fn fixed_interval_secs(&self) -> u64 {
        match self {
            Self::TimeSpan(span) => span.as_secs(),
            Self::Calendar(_) => 0,
        }
    }

    /// Returns fixed interval seconds as `f64` (`0.0` for calendar schedules).
    pub fn fixed_interval_secs_f64(&self) -> f64 {
        match self {
            Self::TimeSpan(span) => span.as_secs_f64(),
            Self::Calendar(_) => 0.0,
        }
    }
}

impl fmt::Display for SyncInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimeSpan(span) => fmt::Display::fmt(span, f),
            Self::Calendar(spec) => fmt::Display::fmt(spec, f),
        }
    }
}

impl Serialize for SyncInterval {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for SyncInterval {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SyncIntervalVisitor;

        impl Visitor<'_> for SyncIntervalVisitor {
            type Value = SyncInterval;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    r#"a systemd.time time span string (e.g. "1h", "6h") or calendar event string (e.g. "daily", "*-*-* 04:00:00")"#,
                )
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                parse_sync_interval(v).map_err(E::custom)
            }
        }

        deserializer.deserialize_str(SyncIntervalVisitor)
    }
}

/// Parses a `sync.interval` string as either a `systemd.time(7)` time span or
/// a `systemd.time(7)` calendar event.
///
/// The two grammars are strictly disjoint: time spans never contain `:`, `-`, `~`,
/// weekday names, or calendar shorthands, while calendar events always contain at
/// least one of those markers.
pub fn parse_sync_interval(input: &str) -> Result<SyncInterval, TimeParseError> {
    if input.contains('\0') {
        return Err(TimeParseError::new(input, "must not contain NUL bytes"));
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(TimeParseError::new(input, "must not be empty"));
    }

    if let Ok(span) = parse_time_span(trimmed) {
        return Ok(SyncInterval::TimeSpan(span));
    }

    match parse_calendar_spec(trimmed) {
        Ok(spec) => Ok(SyncInterval::Calendar(spec)),
        Err(cal_err) => {
            if trimmed == "infinity" {
                Err(TimeParseError::new(
                    input,
                    "`infinity` is not supported for sisyphus intervals",
                ))
            } else {
                Err(TimeParseError::new(
                    input,
                    format!(
                        "expected a systemd.time time span (e.g. \"1h\", \"30min\") or calendar event (e.g. \"daily\", \"*-*-* 04:00:00\"): {}",
                        cal_err.reason
                    ),
                ))
            }
        }
    }
}

fn single_item(v: i32) -> Option<Vec<CalendarItem>> {
    Some(vec![CalendarItem {
        start: v,
        stop: v,
        repeat: 0,
        explicit_stop: false,
    }])
}

fn parse_shorthand(token: &str) -> Option<CalendarSpec> {
    let base = |weekdays_bits, month, day, hour, minute| CalendarSpec {
        weekdays_bits,
        end_of_month: false,
        year: None,
        month,
        day,
        hour,
        minute,
        second: single_item(0),
        timezone: CalendarTimezone::Local,
    };

    if token.eq_ignore_ascii_case("minutely") {
        Some(base(ALL_WEEKDAYS_MASK, None, None, None, None))
    } else if token.eq_ignore_ascii_case("hourly") {
        Some(base(ALL_WEEKDAYS_MASK, None, None, None, single_item(0)))
    } else if token.eq_ignore_ascii_case("daily") {
        Some(base(
            ALL_WEEKDAYS_MASK,
            None,
            None,
            single_item(0),
            single_item(0),
        ))
    } else if token.eq_ignore_ascii_case("monthly") {
        Some(base(
            ALL_WEEKDAYS_MASK,
            None,
            single_item(1),
            single_item(0),
            single_item(0),
        ))
    } else if token.eq_ignore_ascii_case("weekly") {
        Some(base(
            1u8 << 0, // Monday
            None,
            None,
            single_item(0),
            single_item(0),
        ))
    } else if token.eq_ignore_ascii_case("yearly") || token.eq_ignore_ascii_case("annually") {
        Some(base(
            ALL_WEEKDAYS_MASK,
            single_item(1),
            single_item(1),
            single_item(0),
            single_item(0),
        ))
    } else if token.eq_ignore_ascii_case("quarterly") {
        Some(base(
            ALL_WEEKDAYS_MASK,
            Some(vec![
                CalendarItem {
                    start: 1,
                    stop: 1,
                    repeat: 0,
                    explicit_stop: false,
                },
                CalendarItem {
                    start: 4,
                    stop: 4,
                    repeat: 0,
                    explicit_stop: false,
                },
                CalendarItem {
                    start: 7,
                    stop: 7,
                    repeat: 0,
                    explicit_stop: false,
                },
                CalendarItem {
                    start: 10,
                    stop: 10,
                    repeat: 0,
                    explicit_stop: false,
                },
            ]),
            single_item(1),
            single_item(0),
            single_item(0),
        ))
    } else if token.eq_ignore_ascii_case("semiannually")
        || token.eq_ignore_ascii_case("semi-annually")
    {
        Some(base(
            ALL_WEEKDAYS_MASK,
            Some(vec![
                CalendarItem {
                    start: 1,
                    stop: 1,
                    repeat: 0,
                    explicit_stop: false,
                },
                CalendarItem {
                    start: 7,
                    stop: 7,
                    repeat: 0,
                    explicit_stop: false,
                },
            ]),
            single_item(1),
            single_item(0),
            single_item(0),
        ))
    } else {
        None
    }
}

fn looks_like_weekday_token(token: &str) -> bool {
    let first = token.as_bytes().first().copied();
    first.is_some_and(|b| b.is_ascii_alphabetic())
        && !token.contains(':')
        && !token.contains('-')
        && !token.contains('~')
        && !token.contains('/')
        && !token.contains('*')
}

fn weekday_name_index(name: &str) -> Option<u8> {
    if name.eq_ignore_ascii_case("mon") || name.eq_ignore_ascii_case("monday") {
        Some(0)
    } else if name.eq_ignore_ascii_case("tue") || name.eq_ignore_ascii_case("tuesday") {
        Some(1)
    } else if name.eq_ignore_ascii_case("wed") || name.eq_ignore_ascii_case("wednesday") {
        Some(2)
    } else if name.eq_ignore_ascii_case("thu") || name.eq_ignore_ascii_case("thursday") {
        Some(3)
    } else if name.eq_ignore_ascii_case("fri") || name.eq_ignore_ascii_case("friday") {
        Some(4)
    } else if name.eq_ignore_ascii_case("sat") || name.eq_ignore_ascii_case("saturday") {
        Some(5)
    } else if name.eq_ignore_ascii_case("sun") || name.eq_ignore_ascii_case("sunday") {
        Some(6)
    } else {
        None
    }
}

fn try_parse_weekdays(spec: &str) -> Option<u8> {
    if spec.is_empty() {
        return None;
    }
    let mut bits = 0u8;
    for part in spec.split(',') {
        if part.is_empty() {
            return None;
        }
        if let Some((start_str, end_str)) = part.split_once("..") {
            if end_str.contains("..") {
                return None;
            }
            let start = weekday_name_index(start_str)?;
            let end = weekday_name_index(end_str)?;
            if start > end {
                return None;
            }
            for d in start..=end {
                bits |= 1u8 << d;
            }
        } else {
            let idx = weekday_name_index(part)?;
            bits |= 1u8 << idx;
        }
    }
    if bits == 0 { None } else { Some(bits) }
}

fn parse_timezone(full_input: &str, token: &str) -> Result<CalendarTimezone, TimeParseError> {
    if token.eq_ignore_ascii_case("utc") {
        return Ok(CalendarTimezone::Utc);
    }
    match token.parse::<Tz>() {
        Ok(tz) => Ok(CalendarTimezone::Iana(tz)),
        Err(_) => Err(TimeParseError::new(
            full_input,
            format!("unknown timezone {token:?}"),
        )),
    }
}

#[allow(clippy::type_complexity)]
fn parse_date_token(
    full_input: &str,
    token: &str,
) -> Result<
    (
        Option<Vec<CalendarItem>>,
        Option<Vec<CalendarItem>>,
        Option<Vec<CalendarItem>>,
        bool,
    ),
    TimeParseError,
> {
    let (year_str, month_str, day_str, end_of_month) =
        if let Some((before, day_part)) = token.split_once('~') {
            if day_part.contains('~') || day_part.contains('-') {
                return Err(TimeParseError::new(
                    full_input,
                    format!("invalid date specification {token:?}"),
                ));
            }
            let parts: Vec<&str> = before.split('-').collect();
            match parts.as_slice() {
                [m] => (None, *m, day_part, true),
                [y, m] => (Some(*y), *m, day_part, true),
                _ => {
                    return Err(TimeParseError::new(
                        full_input,
                        format!("invalid date specification {token:?}"),
                    ));
                }
            }
        } else {
            let parts: Vec<&str> = token.split('-').collect();
            match parts.as_slice() {
                [m, d] => (None, *m, *d, false),
                [y, m, d] => (Some(*y), *m, *d, false),
                _ => {
                    return Err(TimeParseError::new(
                        full_input,
                        format!("invalid date specification {token:?}"),
                    ));
                }
            }
        };

    let year = match year_str {
        Some(y) => parse_int_component(full_input, y, YEAR_MIN, YEAR_MAX, true)?,
        None => None,
    };
    let month = parse_int_component(full_input, month_str, 1, 12, false)?;
    let day = parse_int_component(full_input, day_str, 1, 31, false)?;

    Ok((year, month, day, end_of_month))
}

#[allow(clippy::type_complexity)]
fn parse_time_token(
    full_input: &str,
    token: &str,
) -> Result<
    (
        Option<Vec<CalendarItem>>,
        Option<Vec<CalendarItem>>,
        Option<Vec<CalendarItem>>,
    ),
    TimeParseError,
> {
    let parts: Vec<&str> = token.split(':').collect();
    match parts.as_slice() {
        [h, m] => {
            let hour = parse_int_component(full_input, h, 0, 23, false)?;
            let minute = parse_int_component(full_input, m, 0, 59, false)?;
            Ok((hour, minute, single_item(0)))
        }
        [h, m, s] => {
            let hour = parse_int_component(full_input, h, 0, 23, false)?;
            let minute = parse_int_component(full_input, m, 0, 59, false)?;
            let second = parse_second_component(full_input, s)?;
            Ok((hour, minute, second))
        }
        _ => Err(TimeParseError::new(
            full_input,
            format!("invalid time specification {token:?}"),
        )),
    }
}

fn parse_component_uint(
    full_input: &str,
    raw: &str,
    min: i32,
    max: i32,
    expand_two_digit_year: bool,
) -> Result<i32, TimeParseError> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TimeParseError::new(
            full_input,
            format!("invalid numeric component {raw:?}"),
        ));
    }
    let mut val: i32 = raw
        .parse()
        .map_err(|_| TimeParseError::new(full_input, format!("integer overflow in {raw:?}")))?;
    if expand_two_digit_year && raw.len() <= 2 && val < 100 {
        val += if val < 70 { 2000 } else { 1900 };
    }
    if val < min || val > max {
        return Err(TimeParseError::new(
            full_input,
            format!("value {val} out of range {min}..={max}"),
        ));
    }
    Ok(val)
}

fn parse_int_component(
    full_input: &str,
    spec: &str,
    min: i32,
    max: i32,
    is_year: bool,
) -> Result<Option<Vec<CalendarItem>>, TimeParseError> {
    if spec == "*" {
        return Ok(None);
    }
    if spec.is_empty() {
        return Err(TimeParseError::new(full_input, "empty calendar component"));
    }

    let mut items = Vec::new();
    for seg in spec.split(',') {
        if seg.is_empty() {
            return Err(TimeParseError::new(
                full_input,
                format!("empty item in calendar component {spec:?}"),
            ));
        }

        let (range_part, repeat_part) = match seg.split_once('/') {
            Some((lhs, rhs)) => {
                if rhs.contains('/') {
                    return Err(TimeParseError::new(
                        full_input,
                        format!("multiple `/` in calendar component {seg:?}"),
                    ));
                }
                (lhs, Some(rhs))
            }
            None => (seg, None),
        };

        if range_part == "*" {
            if repeat_part.is_some() {
                return Err(TimeParseError::new(
                    full_input,
                    format!(
                        "`*/step` is not valid in systemd.time ({seg:?}); use `0/step` or `start/step`"
                    ),
                ));
            }
            return Ok(None);
        }

        let repeat = match repeat_part {
            Some(r_str) => {
                let r = parse_component_uint(full_input, r_str, 1, max, false)?;
                Some(r)
            }
            None => None,
        };

        if let Some((start_str, stop_str)) = range_part.split_once("..") {
            if stop_str.contains("..") {
                return Err(TimeParseError::new(
                    full_input,
                    format!("invalid range {range_part:?}"),
                ));
            }
            let start = parse_component_uint(full_input, start_str, min, max, is_year)?;
            let stop = parse_component_uint(full_input, stop_str, min, max, is_year)?;
            if start > stop {
                return Err(TimeParseError::new(
                    full_input,
                    format!("range start {start} exceeds stop {stop}"),
                ));
            }
            let step = repeat.unwrap_or(1);
            let clamped_stop = start + ((stop - start) / step) * step;
            if clamped_stop == start {
                items.push(CalendarItem {
                    start,
                    stop: start,
                    repeat: 0,
                    explicit_stop: false,
                });
            } else {
                items.push(CalendarItem {
                    start,
                    stop: clamped_stop,
                    repeat: step,
                    explicit_stop: true,
                });
            }
        } else {
            let start = parse_component_uint(full_input, range_part, min, max, is_year)?;
            match repeat {
                Some(r) => items.push(CalendarItem {
                    start,
                    stop: max,
                    repeat: r,
                    explicit_stop: false,
                }),
                None => items.push(CalendarItem {
                    start,
                    stop: start,
                    repeat: 0,
                    explicit_stop: false,
                }),
            }
        }
    }

    items.sort();
    items.dedup();
    Ok(Some(items))
}

fn parse_second_micros(
    full_input: &str,
    raw: &str,
    min_us: i32,
    max_us: i32,
) -> Result<i32, TimeParseError> {
    if raw.is_empty() {
        return Err(TimeParseError::new(full_input, "empty seconds component"));
    }
    let (whole_str, frac_str) = match raw.split_once('.') {
        Some((w, f)) => {
            if f.is_empty() || f.contains('.') {
                return Err(TimeParseError::new(
                    full_input,
                    format!("invalid fractional seconds {raw:?}"),
                ));
            }
            (w, Some(f))
        }
        None => (raw, None),
    };

    if whole_str.is_empty() || !whole_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TimeParseError::new(
            full_input,
            format!("invalid seconds value {raw:?}"),
        ));
    }

    let whole: i64 = whole_str.parse().map_err(|_| {
        TimeParseError::new(full_input, format!("seconds value overflow in {raw:?}"))
    })?;

    let mut total_us = whole.saturating_mul(i64::from(SEC_UNIT_US));

    if let Some(frac) = frac_str {
        if !frac.bytes().all(|b| b.is_ascii_digit()) {
            return Err(TimeParseError::new(
                full_input,
                format!("invalid fractional seconds {raw:?}"),
            ));
        }
        // Round to 6 decimal places (microseconds), matching systemd.time(7).
        let bytes = frac.as_bytes();
        let mut us: i64 = 0;
        for i in 0..6 {
            let digit = if i < bytes.len() {
                i64::from(bytes[i] - b'0')
            } else {
                0
            };
            us = us * 10 + digit;
        }
        if bytes.len() > 6 && bytes[6] >= b'5' {
            us += 1;
        }
        total_us = total_us.saturating_add(us);
    }

    if total_us < i64::from(min_us) || total_us > i64::from(max_us) {
        return Err(TimeParseError::new(
            full_input,
            format!("seconds value {raw:?} out of range"),
        ));
    }

    Ok(total_us as i32)
}

fn parse_second_component(
    full_input: &str,
    spec: &str,
) -> Result<Option<Vec<CalendarItem>>, TimeParseError> {
    if spec == "*" {
        return Ok(None);
    }
    if spec.is_empty() {
        return Err(TimeParseError::new(full_input, "empty seconds component"));
    }

    let mut items = Vec::new();
    for seg in spec.split(',') {
        if seg.is_empty() {
            return Err(TimeParseError::new(
                full_input,
                format!("empty item in seconds component {spec:?}"),
            ));
        }

        let (range_part, repeat_part) = match seg.split_once('/') {
            Some((lhs, rhs)) => {
                if rhs.contains('/') {
                    return Err(TimeParseError::new(
                        full_input,
                        format!("multiple `/` in seconds component {seg:?}"),
                    ));
                }
                (lhs, Some(rhs))
            }
            None => (seg, None),
        };

        if range_part == "*" {
            if repeat_part.is_some() {
                return Err(TimeParseError::new(
                    full_input,
                    format!(
                        "`*/step` is not valid in systemd.time ({seg:?}); use `0/step` or `start/step`"
                    ),
                ));
            }
            return Ok(None);
        }

        let repeat = match repeat_part {
            Some(r_str) => Some(parse_second_micros(full_input, r_str, 1, SEC_US_MAX)?),
            None => None,
        };

        if let Some((start_str, stop_str)) = range_part.split_once("..") {
            if stop_str.contains("..") {
                return Err(TimeParseError::new(
                    full_input,
                    format!("invalid seconds range {range_part:?}"),
                ));
            }
            let start = parse_second_micros(full_input, start_str, 0, SEC_US_MAX)?;
            let stop = parse_second_micros(full_input, stop_str, 0, SEC_US_MAX)?;
            if start > stop {
                return Err(TimeParseError::new(
                    full_input,
                    format!("seconds range start exceeds stop in {range_part:?}"),
                ));
            }
            let step = repeat.unwrap_or(SEC_UNIT_US);
            let clamped_stop = start + ((stop - start) / step) * step;
            if clamped_stop == start {
                items.push(CalendarItem {
                    start,
                    stop: start,
                    repeat: 0,
                    explicit_stop: false,
                });
            } else {
                items.push(CalendarItem {
                    start,
                    stop: clamped_stop,
                    repeat: step,
                    explicit_stop: true,
                });
            }
        } else {
            let start = parse_second_micros(full_input, range_part, 0, SEC_US_MAX)?;
            match repeat {
                Some(r) => items.push(CalendarItem {
                    start,
                    stop: SEC_US_MAX,
                    repeat: r,
                    explicit_stop: false,
                }),
                None => items.push(CalendarItem {
                    start,
                    stop: start,
                    repeat: 0,
                    explicit_stop: false,
                }),
            }
        }
    }

    items.sort();
    items.dedup();
    Ok(Some(items))
}

fn next_component_match(
    items: Option<&[CalendarItem]>,
    min_needed: i32,
    field_min: i32,
    field_max: i32,
    wildcard_step: i32,
) -> Option<i32> {
    let Some(items) = items else {
        let clamped = min_needed.max(field_min);
        let aligned = if wildcard_step == 1 {
            clamped
        } else {
            let offset = clamped - field_min;
            let steps = (offset + wildcard_step - 1) / wildcard_step;
            field_min + steps * wildcard_step
        };
        return (aligned <= field_max).then_some(aligned);
    };

    let mut best: Option<i32> = None;
    for item in items {
        let cand = if item.repeat == 0 {
            (item.start >= min_needed && item.start <= field_max).then_some(item.start)
        } else {
            let upper = item.stop.min(field_max);
            if min_needed > upper {
                None
            } else if min_needed <= item.start {
                (item.start <= upper).then_some(item.start)
            } else {
                let diff = min_needed - item.start;
                let steps = (diff + item.repeat - 1) / item.repeat;
                let val = item.start + steps * item.repeat;
                (val <= upper).then_some(val)
            }
        };
        if let Some(c) = cand {
            best = Some(best.map_or(c, |b| b.min(c)));
        }
    }
    best
}

fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i32, month: i32) -> i32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

fn weekday_bit(wd: Weekday) -> u8 {
    match wd {
        Weekday::Mon => 1 << 0,
        Weekday::Tue => 1 << 1,
        Weekday::Wed => 1 << 2,
        Weekday::Thu => 1 << 3,
        Weekday::Fri => 1 << 4,
        Weekday::Sat => 1 << 5,
        Weekday::Sun => 1 << 6,
    }
}

fn advance_one_day(year: &mut i32, month: &mut i32, day: &mut i32) {
    let dim = days_in_month(*year, *month);
    if *day < dim {
        *day += 1;
    } else {
        *day = 1;
        if *month < 12 {
            *month += 1;
        } else {
            *month = 1;
            *year += 1;
        }
    }
}

fn advance_one_hour(year: &mut i32, month: &mut i32, day: &mut i32, hour: &mut i32) {
    if *hour < 23 {
        *hour += 1;
    } else {
        *hour = 0;
        advance_one_day(year, month, day);
    }
}

fn advance_one_minute(
    year: &mut i32,
    month: &mut i32,
    day: &mut i32,
    hour: &mut i32,
    minute: &mut i32,
) {
    if *minute < 59 {
        *minute += 1;
    } else {
        *minute = 0;
        advance_one_hour(year, month, day, hour);
    }
}

fn write_weekdays(f: &mut fmt::Formatter<'_>, bits: u8) -> fmt::Result {
    const NAMES: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut first = true;
    let mut i = 0usize;
    while i < 7 {
        if (bits & (1u8 << i)) == 0 {
            i += 1;
            continue;
        }
        let start = i;
        while i + 1 < 7 && (bits & (1u8 << (i + 1))) != 0 {
            i += 1;
        }
        let end = i;
        if !first {
            f.write_str(",")?;
        }
        first = false;
        if end >= start + 2 {
            write!(f, "{}..{}", NAMES[start], NAMES[end])?;
        } else if end == start + 1 {
            write!(f, "{},{}", NAMES[start], NAMES[end])?;
        } else {
            f.write_str(NAMES[start])?;
        }
        i += 1;
    }
    Ok(())
}

fn write_int_component(
    f: &mut fmt::Formatter<'_>,
    items: Option<&[CalendarItem]>,
    width: usize,
) -> fmt::Result {
    let Some(items) = items else {
        return f.write_str("*");
    };
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            f.write_str(",")?;
        }
        if item.repeat == 0 {
            write!(f, "{:0width$}", item.start, width = width)?;
        } else if item.explicit_stop {
            write!(
                f,
                "{:0width$}..{:0width$}",
                item.start,
                item.stop,
                width = width
            )?;
            if item.repeat != 1 {
                write!(f, "/{}", item.repeat)?;
            }
        } else {
            write!(f, "{:0width$}/{}", item.start, item.repeat, width = width)?;
        }
    }
    Ok(())
}

fn write_sec_value(f: &mut fmt::Formatter<'_>, us: i32, pad_whole: bool) -> fmt::Result {
    let whole = us / SEC_UNIT_US;
    let frac = us % SEC_UNIT_US;
    if pad_whole {
        write!(f, "{whole:02}")?;
    } else {
        write!(f, "{whole}")?;
    }
    if frac != 0 {
        write!(f, ".{frac:06}")?;
    }
    Ok(())
}

fn write_second_component(
    f: &mut fmt::Formatter<'_>,
    items: Option<&[CalendarItem]>,
) -> fmt::Result {
    let Some(items) = items else {
        return f.write_str("*");
    };
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            f.write_str(",")?;
        }
        if item.repeat == 0 {
            write_sec_value(f, item.start, true)?;
        } else if item.explicit_stop {
            write_sec_value(f, item.start, true)?;
            f.write_str("..")?;
            write_sec_value(f, item.stop, true)?;
            if item.repeat != SEC_UNIT_US {
                f.write_str("/")?;
                write_sec_value(f, item.repeat, false)?;
            }
        } else {
            write_sec_value(f, item.start, true)?;
            f.write_str("/")?;
            write_sec_value(f, item.repeat, false)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    #[test]
    fn parses_and_formats_systemd_time_spans() {
        assert_eq!(parse_time_span("0").unwrap(), TimeSpan::ZERO);
        assert_eq!(parse_time_span("0s").unwrap(), TimeSpan::ZERO);
        assert_eq!(parse_time_span("0s").unwrap().to_string(), "0s");

        assert_eq!(parse_time_span("10").unwrap(), TimeSpan::from_secs(10));
        assert_eq!(parse_time_span("10s").unwrap(), TimeSpan::from_secs(10));
        assert_eq!(parse_time_span("+10s").unwrap(), TimeSpan::from_secs(10));
        assert_eq!(parse_time_span("10sec").unwrap(), TimeSpan::from_secs(10));
        assert_eq!(
            parse_time_span("10seconds").unwrap(),
            TimeSpan::from_secs(10)
        );
        assert_eq!(parse_time_span("1m").unwrap(), TimeSpan::from_secs(60));
        assert_eq!(parse_time_span("1min").unwrap(), TimeSpan::from_secs(60));
        assert_eq!(parse_time_span("1minute").unwrap(), TimeSpan::from_secs(60));
        assert_eq!(
            parse_time_span("5minutes").unwrap(),
            TimeSpan::from_secs(300)
        );
        assert_eq!(parse_time_span("1h").unwrap(), TimeSpan::from_secs(3600));
        assert_eq!(parse_time_span("2 h").unwrap(), TimeSpan::from_secs(7200));
        assert_eq!(
            parse_time_span("2hours").unwrap(),
            TimeSpan::from_secs(7200)
        );
        assert_eq!(
            parse_time_span("48hr").unwrap(),
            TimeSpan::from_secs(172_800)
        );
        assert_eq!(parse_time_span("1d").unwrap(), TimeSpan::from_secs(86_400));
        assert_eq!(parse_time_span("1w").unwrap(), TimeSpan::from_secs(604_800));
        assert_eq!(
            parse_time_span("1M").unwrap(),
            TimeSpan::from_secs(2_629_800)
        );
        assert_eq!(
            parse_time_span("1month").unwrap(),
            TimeSpan::from_secs(2_629_800)
        );
        assert_eq!(
            parse_time_span("1y").unwrap(),
            TimeSpan::from_secs(31_557_600)
        );
        assert_eq!(
            parse_time_span("1h 30m").unwrap(),
            TimeSpan::from_secs(5400)
        );
        assert_eq!(parse_time_span("1.5h").unwrap(), TimeSpan::from_secs(5400));
        assert_eq!(parse_time_span("0.5m").unwrap(), TimeSpan::from_secs(30));
        assert_eq!(
            parse_time_span(".5s").unwrap(),
            TimeSpan::from_micros(500_000)
        );
        assert_eq!(
            parse_time_span("55s500ms").unwrap(),
            TimeSpan::from_micros(55_500_000)
        );
        assert_eq!(parse_time_span("1us").unwrap(), TimeSpan::from_micros(1));
        assert_eq!(parse_time_span("1μs").unwrap(), TimeSpan::from_micros(1));
        assert_eq!(parse_time_span("1µs").unwrap(), TimeSpan::from_micros(1));
        assert_eq!(parse_time_span("1h 30").unwrap(), TimeSpan::from_secs(3630));
        assert_eq!(
            parse_time_span("300ms20s 5day").unwrap(),
            TimeSpan::from_micros(5 * 86_400 * 1_000_000 + 20 * 1_000_000 + 300_000)
        );

        // Canonical formatting round-trips
        assert_eq!(TimeSpan::from_secs(10).to_string(), "10s");
        assert_eq!(TimeSpan::from_secs(60).to_string(), "1min");
        assert_eq!(TimeSpan::from_secs(3600).to_string(), "1h");
        assert_eq!(TimeSpan::from_secs(21600).to_string(), "6h");
        assert_eq!(TimeSpan::from_secs(86400).to_string(), "1d");
        assert_eq!(TimeSpan::from_secs(604800).to_string(), "1w");
        assert_eq!(TimeSpan::from_secs(40801).to_string(), "11h 20min 1s");
        assert_eq!(TimeSpan::from_secs(2_629_800).to_string(), "1month");
        assert_eq!(TimeSpan::from_secs(31_557_600).to_string(), "1y");
    }

    #[test]
    fn rejects_invalid_time_spans() {
        for bad in [
            "",
            "   ",
            "infinity",
            "-10s",
            "1H",
            "1S",
            "1D",
            "1W",
            "1Y",
            "1MIN",
            "1ns",
            "1usecs",
            "1.s",
            "1.",
            ".",
            "10foo",
            "10s\0",
            "1h +30m",
            "daily",
            "*-*-* 04:00:00",
        ] {
            assert!(
                parse_time_span(bad).is_err(),
                "expected time span error for {bad:?}"
            );
        }
    }

    #[test]
    fn normalizes_systemd_calendar_examples() {
        let cases = [
            ("minutely", "*-*-* *:*:00"),
            ("hourly", "*-*-* *:00:00"),
            ("daily", "*-*-* 00:00:00"),
            ("DAILY", "*-*-* 00:00:00"),
            ("daily utc", "*-*-* 00:00:00 UTC"),
            ("monthly", "*-*-01 00:00:00"),
            ("weekly", "Mon *-*-* 00:00:00"),
            ("yearly", "*-01-01 00:00:00"),
            ("annually", "*-01-01 00:00:00"),
            ("quarterly", "*-01,04,07,10-01 00:00:00"),
            ("semiannually", "*-01,07-01 00:00:00"),
            ("semi-annually", "*-01,07-01 00:00:00"),
            (
                "Sat,Thu,Mon..Wed,Sat..Sun",
                "Mon..Thu,Sat,Sun *-*-* 00:00:00",
            ),
            ("Mon..Sun 04:00", "*-*-* 04:00:00"),
            ("Mon,Sun 12-*-* 2,1:23", "Mon,Sun 2012-*-* 01,02:23:00"),
            ("Wed *-1", "Wed *-*-01 00:00:00"),
            ("Wed, 17:48", "Wed *-*-* 17:48:00"),
            (
                "Wed..Sat,Tue 12-10-15 1:2:3",
                "Tue..Sat 2012-10-15 01:02:03",
            ),
            ("*-*-7 0:0:0", "*-*-07 00:00:00"),
            ("10-15", "*-10-15 00:00:00"),
            ("monday *-12-* 17:00", "Mon *-12-* 17:00:00"),
            ("Mon,Fri *-*-3,1,2 *:30:45", "Mon,Fri *-*-01,02,03 *:30:45"),
            ("12,14,13,12:20,10,30", "*-*-* 12,13,14:10,20,30:00"),
            ("12..14:10,20,30", "*-*-* 12..14:10,20,30:00"),
            ("mon,fri *-1/2-1,3 *:30:45", "Mon,Fri *-01/2-01,03 *:30:45"),
            ("03-05 08:05:40", "*-03-05 08:05:40"),
            ("08:05:40", "*-*-* 08:05:40"),
            ("05:40", "*-*-* 05:40:00"),
            ("2003-03-05 05:40 UTC", "2003-03-05 05:40:00 UTC"),
            (
                "weekly Pacific/Auckland",
                "Mon *-*-* 00:00:00 Pacific/Auckland",
            ),
            ("*:2/3", "*-*-* *:02/3:00"),
            ("*:00..59/15", "*-*-* *:00..45/15:00"),
            ("*-05~02..07/3", "*-05~02..05/3 00:00:00"),
            (
                "05:40:23.4200004/3.1700005",
                "*-*-* 05:40:23.420000/3.170001",
            ),
            ("99-01-01", "1999-01-01 00:00:00"),
            ("69-01-01", "2069-01-01 00:00:00"),
        ];

        for (raw, expected) in cases {
            let parsed = parse_calendar_spec(raw)
                .unwrap_or_else(|e| panic!("failed to parse calendar {raw:?}: {e}"));
            assert_eq!(parsed.to_string(), expected, "raw={raw:?}");
            // Normalized form must round-trip identically.
            let reparsed = parse_calendar_spec(expected)
                .unwrap_or_else(|e| panic!("failed to reparse normalized {expected:?}: {e}"));
            assert_eq!(parsed, reparsed, "roundtrip mismatch for {raw:?}");
        }
    }

    #[test]
    fn computes_calendar_next_after_accurately() {
        // Basic daily UTC
        let daily = parse_calendar_spec("daily UTC").unwrap();
        assert_eq!(
            daily.next_after(utc(2026, 11, 26, 0, 0, 0)),
            Some(utc(2026, 11, 27, 0, 0, 0))
        );
        assert_eq!(
            daily.next_after(utc(2026, 11, 26, 23, 59, 59)),
            Some(utc(2026, 11, 27, 0, 0, 0))
        );

        // Every 6 hours UTC
        let every_6h = parse_calendar_spec("0/6:00 UTC").unwrap();
        assert_eq!(
            every_6h.next_after(utc(2026, 11, 26, 5, 59, 59)),
            Some(utc(2026, 11, 26, 6, 0, 0))
        );
        assert_eq!(
            every_6h.next_after(utc(2026, 11, 26, 18, 0, 0)),
            Some(utc(2026, 11, 27, 0, 0, 0))
        );

        // Asia/Shanghai (UTC+8): 04:00 CST == 20:00 UTC previous day
        let shanghai = parse_calendar_spec("04:00 Asia/Shanghai").unwrap();
        assert_eq!(
            shanghai.next_after(utc(2026, 11, 26, 19, 0, 0)),
            Some(utc(2026, 11, 26, 20, 0, 0))
        );

        // End-of-month `~` specs verified against systemd-analyze calendar
        let feb_tilde = parse_calendar_spec("*-02~03 UTC").unwrap();
        assert_eq!(
            feb_tilde.next_after(utc(2027, 1, 1, 0, 0, 0)),
            Some(utc(2027, 2, 26, 0, 0, 0))
        );
        // Leap year 2028: Feb has 29 days -> 29+1-3 = 27
        assert_eq!(
            feb_tilde.next_after(utc(2027, 3, 1, 0, 0, 0)),
            Some(utc(2028, 2, 27, 0, 0, 0))
        );

        // Last Monday in May 2027 -> Mon 2027-05-31
        let last_mon_may = parse_calendar_spec("Mon *-05~07/1 UTC").unwrap();
        assert_eq!(
            last_mon_may.next_after(utc(2027, 5, 1, 0, 0, 0)),
            Some(utc(2027, 5, 31, 0, 0, 0))
        );

        // Open-ended tilde step `*-05~07/3 UTC` -> May 25, 28, 31
        let tilde_step = parse_calendar_spec("*-05~07/3 UTC").unwrap();
        let t1 = tilde_step.next_after(utc(2027, 5, 1, 0, 0, 0)).unwrap();
        let t2 = tilde_step.next_after(t1).unwrap();
        let t3 = tilde_step.next_after(t2).unwrap();
        assert_eq!(t1, utc(2027, 5, 25, 0, 0, 0));
        assert_eq!(t2, utc(2027, 5, 28, 0, 0, 0));
        assert_eq!(t3, utc(2027, 5, 31, 0, 0, 0));

        // Range tilde step `*-05~02..07/3 UTC` -> clamped 02..05/3 -> May 27, May 30
        let tilde_range = parse_calendar_spec("*-05~02..07/3 UTC").unwrap();
        let r1 = tilde_range.next_after(utc(2027, 5, 1, 0, 0, 0)).unwrap();
        let r2 = tilde_range.next_after(r1).unwrap();
        assert_eq!(r1, utc(2027, 5, 27, 0, 0, 0));
        assert_eq!(r2, utc(2027, 5, 30, 0, 0, 0));

        // Impossible date returns None
        let impossible = parse_calendar_spec("2026-02-29 00:00 UTC").unwrap();
        assert_eq!(impossible.next_after(utc(2026, 1, 1, 0, 0, 0)), None);
    }

    #[test]
    fn calendar_dst_matches_systemd() {
        // Spring-forward gap: 2026-03-08 02:30 America/New_York does not exist -> skips to 2026-03-09 02:30 EDT (06:30 UTC).
        let spring = parse_calendar_spec("*-*-* 02:30:00 America/New_York").unwrap();
        assert_eq!(
            spring.next_after(utc(2026, 3, 8, 6, 0, 0)),
            Some(utc(2026, 3, 9, 6, 30, 0))
        );

        let spring_oneshot = parse_calendar_spec("2026-03-08 02:30:00 America/New_York").unwrap();
        assert_eq!(spring_oneshot.next_after(utc(2026, 3, 8, 6, 0, 0)), None);

        // Fall-back overlap: 2026-11-01 01:30 America/New_York occurs at 05:30 UTC (EDT) and 06:30 UTC (EST).
        // Systemd fires once at earliest (05:30 UTC) and next on 2026-11-02 06:30 UTC (EST).
        let fall = parse_calendar_spec("*-*-* 01:30:00 America/New_York").unwrap();
        let f1 = fall.next_after(utc(2026, 11, 1, 4, 30, 0)).unwrap();
        let f2 = fall.next_after(f1).unwrap();
        assert_eq!(f1, utc(2026, 11, 1, 5, 30, 0));
        assert_eq!(f2, utc(2026, 11, 2, 6, 30, 0));
    }

    #[test]
    fn rejects_invalid_calendar_specs() {
        for bad in [
            "",
            "   ",
            "3600",
            "1h",
            "UTC",
            "*/6:00",
            "*:*/15",
            "*:00/60",
            "*:00/0",
            "Sun..Mon 04:00",
            "Sat..Mon 04:00",
            "*-05~03..01",
            "2026-11-26T04:00:00",
            "04:00 +08:00",
            "04:00:00Z",
            "04:00 asia/shanghai",
            "04:00 Bogus/Zone",
            "24:00:00",
            "00:60:00",
            "00:00:60",
            "2026-13-01",
            "2026-01-32",
            "2026-01-00",
            "1969-01-01",
            "2200-01-01",
            "daily UTC extra",
            "daily\0",
        ] {
            assert!(
                parse_calendar_spec(bad).is_err(),
                "expected calendar error for {bad:?}"
            );
        }
    }

    #[test]
    fn sync_interval_dispatches_cleanly_between_timespan_and_calendar() {
        let span = parse_sync_interval("6h").unwrap();
        assert_eq!(span, SyncInterval::TimeSpan(TimeSpan::from_secs(21_600)));
        assert_eq!(span.to_string(), "6h");

        let cal = parse_sync_interval("daily UTC").unwrap();
        assert!(cal.as_calendar().is_some());
        assert_eq!(cal.to_string(), "*-*-* 00:00:00 UTC");
        assert_eq!(cal.fixed_interval_secs(), 0);

        let base = utc(2026, 11, 26, 12, 0, 0);
        assert!(!cal.is_due(base, utc(2026, 11, 26, 23, 59, 59)));
        assert!(cal.is_due(base, utc(2026, 11, 27, 0, 0, 0)));

        assert!(parse_sync_interval("not-a-time").is_err());
        assert!(parse_sync_interval("infinity").is_err());
    }
}
