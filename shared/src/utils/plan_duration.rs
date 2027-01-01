use chrono::{DateTime, Months, TimeDelta};
use std::fmt::Write;

pub const MAX_PLAN_DURATION_PART: u32 = 10_000;

/// Parsed plan trial duration: either unlimited or a compound calendar span.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanDuration {
    Unlimited,
    Span { years: u32, months: u32, weeks: u32, days: u32, hours: u32, minutes: u32 },
}

/// Error returned when parsing a plan trial duration string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PlanDurationError {
    #[error("duration is empty")]
    Empty,
    #[error("invalid duration format")]
    InvalidFormat,
    #[error("duration number must be between 1 and 10000")]
    OutOfRange,
    #[error("invalid unit (expected y, M, w, d, h, or m)")]
    InvalidUnit,
    #[error("units must appear at most once in order y, M, w, d, h, m")]
    InvalidOrderOrDuplicate,
}

impl PlanDuration {
    pub const fn is_unlimited(self) -> bool { matches!(self, Self::Unlimited) }

    /// Validates and builds a compound span from individual unit counts.
    /// Rejects all-zero spans and values above `MAX_PLAN_DURATION_PART`.
    pub const fn from_parts(
        years: u32,
        months: u32,
        weeks: u32,
        days: u32,
        hours: u32,
        minutes: u32,
    ) -> Result<Self, PlanDurationError> {
        if years > MAX_PLAN_DURATION_PART
            || months > MAX_PLAN_DURATION_PART
            || weeks > MAX_PLAN_DURATION_PART
            || days > MAX_PLAN_DURATION_PART
            || hours > MAX_PLAN_DURATION_PART
            || minutes > MAX_PLAN_DURATION_PART
        {
            return Err(PlanDurationError::OutOfRange);
        }
        if years == 0 && months == 0 && weeks == 0 && days == 0 && hours == 0 && minutes == 0 {
            return Err(PlanDurationError::Empty);
        }
        Ok(Self::Span { years, months, weeks, days, hours, minutes })
    }

    /// Formats the duration into canonical compact syntax (`unlimited` or `<n><unit>` parts without spaces).
    pub fn to_canonical_string(self) -> String {
        match self {
            Self::Unlimited => "unlimited".to_string(),
            Self::Span { years, months, weeks, days, hours, minutes } => {
                let mut out = String::new();
                for (value, unit) in
                    [(years, 'y'), (months, 'M'), (weeks, 'w'), (days, 'd'), (hours, 'h'), (minutes, 'm')]
                {
                    if value >= 1 {
                        let _ = write!(out, "{value}{unit}");
                    }
                }
                out
            }
        }
    }

    /// Computes the UTC expiry timestamp starting from `now_ts`.
    /// Returns `None` for `Unlimited` or when the resulting date overflows chrono limits.
    pub fn expiry_from(self, now_ts: i64) -> Option<i64> {
        let Self::Span { years, months, weeks, days, hours, minutes } = self else {
            return None;
        };
        let dt = DateTime::from_timestamp(now_ts, 0)?;
        let total_months = years.checked_mul(12)?.checked_add(months)?;
        let after_months = if total_months > 0 { dt.checked_add_months(Months::new(total_months))? } else { dt };
        let total_minutes = i64::from(weeks)
            .checked_mul(7)?
            .checked_add(i64::from(days))?
            .checked_mul(24)?
            .checked_add(i64::from(hours))?
            .checked_mul(60)?
            .checked_add(i64::from(minutes))?;
        let delta = TimeDelta::try_minutes(total_minutes)?;
        let result = after_months.checked_add_signed(delta)?;
        Some(result.timestamp())
    }
}

/// Parses a plan trial duration string (`unlimited` or `<n><unit>` parts in order `y`, `M`, `w`, `d`, `h`, `m`).
pub fn parse_plan_duration(value: &str) -> Result<PlanDuration, PlanDurationError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(PlanDurationError::Empty);
    }
    if trimmed.eq_ignore_ascii_case("unlimited") {
        return Ok(PlanDuration::Unlimited);
    }

    let bytes = trimmed.as_bytes();
    let mut pos = 0;
    let mut min_unit_idx = 0usize;
    let mut years = 0u32;
    let mut months = 0u32;
    let mut weeks = 0u32;
    let mut days = 0u32;
    let mut hours = 0u32;
    let mut minutes = 0u32;

    while pos < bytes.len() {
        let digit_start = pos;
        let mut num = 0u32;
        let mut out_of_range = false;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            let digit = u32::from(bytes[pos] - b'0');
            match num.checked_mul(10).and_then(|n| n.checked_add(digit)) {
                Some(n) if n <= MAX_PLAN_DURATION_PART => num = n,
                _ => out_of_range = true,
            }
            pos += 1;
        }
        if pos == digit_start {
            return Err(PlanDurationError::InvalidFormat);
        }
        if out_of_range || num == 0 {
            return Err(PlanDurationError::OutOfRange);
        }
        if pos >= bytes.len() {
            return Err(PlanDurationError::InvalidFormat);
        }

        let unit_byte = bytes[pos];
        pos += 1;
        let unit_idx = match unit_byte {
            b'y' => 0,
            b'M' => 1,
            b'w' => 2,
            b'd' => 3,
            b'h' => 4,
            b'm' => 5,
            _ => return Err(PlanDurationError::InvalidUnit),
        };
        if unit_idx < min_unit_idx {
            return Err(PlanDurationError::InvalidOrderOrDuplicate);
        }
        min_unit_idx = unit_idx + 1;

        match unit_idx {
            0 => years = num,
            1 => months = num,
            2 => weeks = num,
            3 => days = num,
            4 => hours = num,
            5 => minutes = num,
            _ => {}
        }

        // Spaces are allowed only between parts, never between number and unit.
        while pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        }
    }

    Ok(PlanDuration::Span { years, months, weeks, days, hours, minutes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc_ts(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(year, month, day)
            .expect("valid date")
            .and_hms_opt(hour, min, sec)
            .expect("valid time")
            .and_utc()
            .timestamp()
    }

    #[test]
    fn parses_valid_examples_and_unlimited_cases() {
        assert_eq!(
            parse_plan_duration("30m"),
            Ok(PlanDuration::Span { years: 0, months: 0, weeks: 0, days: 0, hours: 0, minutes: 30 })
        );
        assert_eq!(
            parse_plan_duration("6h"),
            Ok(PlanDuration::Span { years: 0, months: 0, weeks: 0, days: 0, hours: 6, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("1w"),
            Ok(PlanDuration::Span { years: 0, months: 0, weeks: 1, days: 0, hours: 0, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("14d"),
            Ok(PlanDuration::Span { years: 0, months: 0, weeks: 0, days: 14, hours: 0, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("2M"),
            Ok(PlanDuration::Span { years: 0, months: 2, weeks: 0, days: 0, hours: 0, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("1y"),
            Ok(PlanDuration::Span { years: 1, months: 0, weeks: 0, days: 0, hours: 0, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("1y1M"),
            Ok(PlanDuration::Span { years: 1, months: 1, weeks: 0, days: 0, hours: 0, minutes: 0 })
        );
        assert_eq!(
            parse_plan_duration("1y6M10d6h30m"),
            Ok(PlanDuration::Span { years: 1, months: 6, weeks: 0, days: 10, hours: 6, minutes: 30 })
        );
        assert_eq!(
            parse_plan_duration("1y 6M 10d 6h 30m"),
            Ok(PlanDuration::Span { years: 1, months: 6, weeks: 0, days: 10, hours: 6, minutes: 30 })
        );
        assert_eq!(
            parse_plan_duration("  1y  2M   3w 4d 5h 6m  "),
            Ok(PlanDuration::Span { years: 1, months: 2, weeks: 3, days: 4, hours: 5, minutes: 6 })
        );
        assert_eq!(
            parse_plan_duration("10000d"),
            Ok(PlanDuration::Span { years: 0, months: 0, weeks: 0, days: 10_000, hours: 0, minutes: 0 })
        );

        for input in ["unlimited", "UNLIMITED", "Unlimited", "  uNlImItEd  "] {
            assert_eq!(parse_plan_duration(input), Ok(PlanDuration::Unlimited), "{input:?}");
        }
    }

    #[test]
    fn rejects_invalid_durations() {
        for input in [
            "",
            "   ",
            "0d",
            "1x",
            "60s",
            "1m1M",
            "1d1M",
            "1d1y",
            "1d1d",
            "1 y",
            "1 d",
            "1 M",
            "-1d",
            "+1d",
            "1Y",
            "1W",
            "1D",
            "1H",
            "d",
            "1",
            "1y\t6M",
            "10001d",
            "99999999999999999999d",
            "1y99999999h",
            "unlimited1d",
        ] {
            assert!(parse_plan_duration(input).is_err(), "expected error for {input:?}");
        }
    }

    #[test]
    fn computes_calendar_exact_utc_expiry() {
        let thirty_mins = parse_plan_duration("30m").expect("valid");
        assert_eq!(thirty_mins.expiry_from(utc_ts(2027, 1, 1, 0, 0, 0)), Some(utc_ts(2027, 1, 1, 0, 30, 0)));

        let two_months = parse_plan_duration("2M").expect("valid");
        assert_eq!(two_months.expiry_from(utc_ts(2027, 1, 31, 12, 0, 0)), Some(utc_ts(2027, 3, 31, 12, 0, 0)));

        let one_month = parse_plan_duration("1M").expect("valid");
        assert_eq!(one_month.expiry_from(utc_ts(2027, 1, 31, 12, 0, 0)), Some(utc_ts(2027, 2, 28, 12, 0, 0)));
        assert_eq!(one_month.expiry_from(utc_ts(2028, 1, 31, 12, 0, 0)), Some(utc_ts(2028, 2, 29, 12, 0, 0)));

        let one_year = parse_plan_duration("1y").expect("valid");
        assert_eq!(one_year.expiry_from(utc_ts(2028, 2, 29, 12, 0, 0)), Some(utc_ts(2029, 2, 28, 12, 0, 0)));

        let one_week = parse_plan_duration("1w").expect("valid");
        assert_eq!(one_week.expiry_from(utc_ts(2027, 1, 1, 0, 0, 0)), Some(utc_ts(2027, 1, 8, 0, 0, 0)));

        let six_hours = parse_plan_duration("6h").expect("valid");
        assert_eq!(six_hours.expiry_from(utc_ts(2027, 1, 1, 20, 0, 0)), Some(utc_ts(2027, 1, 2, 2, 0, 0)));

        let combined = parse_plan_duration("1y6M10d6h30m").expect("valid");
        assert_eq!(combined.expiry_from(utc_ts(2027, 1, 15, 10, 0, 0)), Some(utc_ts(2028, 7, 25, 16, 30, 0)));

        let spaced = parse_plan_duration("1y 6M 10d 6h 30m").expect("valid");
        assert_eq!(spaced.expiry_from(utc_ts(2027, 1, 15, 10, 0, 0)), Some(utc_ts(2028, 7, 25, 16, 30, 0)));

        assert_eq!(PlanDuration::Unlimited.expiry_from(utc_ts(2027, 1, 1, 0, 0, 0)), None);
        assert_eq!(one_year.expiry_from(i64::MAX), None);
    }

    #[test]
    fn formats_canonical_string_and_round_trips_examples() {
        for (input, expected) in [
            ("30m", "30m"),
            ("6h", "6h"),
            ("1w", "1w"),
            ("14d", "14d"),
            ("2M", "2M"),
            ("1y", "1y"),
            ("1y1M", "1y1M"),
            ("1y6M10d6h30m", "1y6M10d6h30m"),
            ("1y 6M 10d", "1y6M10d"),
            ("1y 6M 10d 6h 30m", "1y6M10d6h30m"),
            ("  1y  2M   3w 4d 5h 6m  ", "1y2M3w4d5h6m"),
            ("10000d", "10000d"),
            ("unlimited", "unlimited"),
            ("UNLIMITED", "unlimited"),
        ] {
            let parsed = parse_plan_duration(input).expect("valid example");
            let canonical = parsed.to_canonical_string();
            assert_eq!(canonical, expected, "canonical for {input:?}");
            assert_eq!(parse_plan_duration(&canonical), Ok(parsed), "round trip for {input:?}");
        }
    }

    #[test]
    fn from_parts_validates_zero_and_upper_bound() {
        assert_eq!(PlanDuration::from_parts(0, 0, 0, 0, 0, 0), Err(PlanDurationError::Empty));
        assert_eq!(PlanDuration::from_parts(10_001, 0, 0, 0, 0, 0), Err(PlanDurationError::OutOfRange));
        assert_eq!(PlanDuration::from_parts(0, 0, 0, 0, 0, 10_001), Err(PlanDurationError::OutOfRange));

        let span = PlanDuration::from_parts(1, 6, 0, 10, 0, 0).expect("valid parts");
        assert_eq!(span.to_canonical_string(), "1y6M10d");
    }
}
