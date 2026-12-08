//! Calendar helpers: the configured timezone, local days and their UTC bounds.
//!
//! Every instant the plugin stores is UTC unix seconds. A *day* is a calendar day
//! in the configured timezone, so the day a schedule belongs to survives DST and
//! users far from the provider's own calendar (ESPN buckets around US Eastern).

use chrono::{DateTime, Datelike, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Tz;

/// Where ESPN's "start time not announced" placeholder sits: midnight Eastern.
pub const PLACEHOLDER_TZ: &str = "America/New_York";

/// The default timezone name.
pub const DEFAULT_TZ: &str = "UTC";

/// Parses an IANA timezone name or a whole-hour UTC offset (`UTC+1`, `GMT-5`, `+01:00`).
/// Empty reads as [`DEFAULT_TZ`].
pub fn resolve_tz(name: &str) -> Result<Tz, String> {
    let name = name.trim();
    let name = if name.is_empty() { DEFAULT_TZ } else { name };
    name.parse::<Tz>().ok().or_else(|| fixed_offset_tz(name)).ok_or_else(|| {
        format!("`{name}` is neither an IANA timezone name (e.g. Europe/Berlin) nor a whole-hour offset (e.g. UTC+1)")
    })
}

/// A whole-hour offset as its `Etc/GMT` zone. Those names flip the sign: `Etc/GMT-1` is one
/// hour ahead of UTC. Fixed offsets never follow daylight saving time.
fn fixed_offset_tz(name: &str) -> Option<Tz> {
    let upper = name.to_ascii_uppercase();
    let rest = upper.strip_prefix("UTC").or_else(|| upper.strip_prefix("GMT")).unwrap_or(&upper).trim();
    let (sign, digits) =
        if let Some(digits) = rest.strip_prefix('+') { (1, digits) } else { (-1, rest.strip_prefix('-')?) };
    let (hours, minutes) = digits.split_once(':').unwrap_or((digits, "00"));
    let all_digits = |part: &str| !part.is_empty() && part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit());
    if !all_digits(hours) || !all_digits(minutes) || minutes.parse::<u8>().ok()? != 0 {
        return None;
    }
    let offset = sign * hours.parse::<i32>().ok()?;
    if !(-12..=14).contains(&offset) {
        return None;
    }
    if offset == 0 {
        return Some(Tz::UTC);
    }
    format!("Etc/GMT{:+}", -offset).parse().ok()
}

/// The calendar date `unix` falls on in `tz`.
#[must_use]
pub fn local_date(tz: &Tz, unix: i64) -> Option<NaiveDate> {
    DateTime::from_timestamp(unix, 0).map(|instant| instant.with_timezone(tz).date_naive())
}

/// The date `unix` falls on in `tz`, as `YYYYMMDD`.
///
/// This integer is the day key of the schedule cache and the `dates` parameter of
/// the ESPN scoreboard request.
#[must_use]
pub fn day_key(tz: &Tz, unix: i64) -> Option<i64> { local_date(tz, unix).map(key_of) }

/// `YYYYMMDD` of `date`.
#[must_use]
pub fn key_of(date: NaiveDate) -> i64 {
    i64::from(date.year()) * 10_000 + i64::from(date.month()) * 100 + i64::from(date.day())
}

/// The date a `YYYYMMDD` key names.
#[must_use]
pub fn date_of_key(key: i64) -> Option<NaiveDate> {
    let year = i32::try_from(key / 10_000).ok()?;
    let month = u32::try_from((key / 100) % 100).ok()?;
    let day = u32::try_from(key % 100).ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}

/// The `dates` parameter ESPN expects for a day key.
#[must_use]
pub fn day_param(key: i64) -> String { format!("{key:08}") }

/// `date` moved by `days` (negative moves back).
#[must_use]
pub fn shift(date: NaiveDate, days: i64) -> Option<NaiveDate> {
    if days >= 0 {
        date.checked_add_days(chrono::Days::new(days.unsigned_abs()))
    } else {
        date.checked_sub_days(chrono::Days::new(days.unsigned_abs()))
    }
}

/// The first instant of `date` in `tz`, as UTC unix seconds.
///
/// A zone can skip its own midnight (a DST change at 00:00); the first hour that
/// exists on that date is then the start of the day.
#[must_use]
pub fn day_start_unix(tz: &Tz, date: NaiveDate) -> Option<i64> {
    for hour in 0..=3 {
        let naive = date.and_hms_opt(hour, 0, 0)?;
        match tz.from_local_datetime(&naive) {
            LocalResult::Single(instant) => return Some(instant.timestamp()),
            LocalResult::Ambiguous(earliest, _) => return Some(earliest.timestamp()),
            LocalResult::None => {}
        }
    }
    None
}

/// The unix seconds of a local wall time in `tz`.
///
/// A wall time skipped by a spring-forward does not exist; it resolves to the
/// first instant after the gap, so a schedule that names it still runs that day.
/// A wall time repeated by a fall-back resolves to its earlier mapping.
#[must_use]
pub fn local_to_unix(tz: &Tz, naive: NaiveDateTime) -> Option<i64> {
    let mut candidate = naive;
    // A gap is at most a few hours; walk forward a minute at a time until the zone
    // maps the wall time again.
    for _ in 0..=4 * 60 {
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(instant) => return Some(instant.timestamp()),
            LocalResult::Ambiguous(earliest, _) => return Some(earliest.timestamp()),
            LocalResult::None => candidate = candidate.checked_add_signed(chrono::Duration::minutes(1))?,
        }
    }
    None
}

/// The start of the calendar day an unannounced start time falls on.
///
/// ESPN sends midnight Eastern for a game whose time it does not know. Only the
/// date in that timestamp means anything, so the event is anchored to midnight of
/// that same date where the user is.
#[must_use]
pub fn placeholder_day_start(instant_unix: i64, tz: &Tz) -> Option<i64> {
    let placeholder = PLACEHOLDER_TZ.parse::<Tz>().ok()?;
    let date = local_date(&placeholder, instant_unix)?;
    day_start_unix(tz, date)
}

/// Unix seconds of a timestamp.
///
/// ESPN usually omits the seconds (`2023-09-08T00:15Z`), which strict RFC 3339
/// parsers reject, so the shorter forms are accepted too. A timestamp without an
/// offset is read as UTC.
#[must_use]
pub fn rfc3339_unix(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(instant) = DateTime::parse_from_rfc3339(text) {
        return Some(instant.with_timezone(&Utc).timestamp());
    }
    if let Ok(instant) = DateTime::parse_from_str(text, "%Y-%m-%dT%H:%M%z") {
        return Some(instant.with_timezone(&Utc).timestamp());
    }
    let naive_text = text.strip_suffix(['Z', 'z']).unwrap_or(text);
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(naive_text, format) {
            return Some(naive.and_utc().timestamp());
        }
    }
    None
}

/// `unix` as an RFC 3339 UTC timestamp, for display.
#[must_use]
pub fn iso8601(unix: i64) -> Option<String> {
    DateTime::from_timestamp(unix, 0).map(|instant| instant.format("%Y-%m-%dT%H:%M:%SZ").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tz(name: &str) -> Tz { resolve_tz(name).expect("the test timezone resolves") }

    #[test]
    fn whole_hour_offsets_resolve_to_their_fixed_zone() {
        let offset_secs = |name: &str| {
            let instant = tz(name).timestamp_opt(1_700_000_000, 0).single().expect("instant");
            instant.naive_local().and_utc().timestamp() - 1_700_000_000
        };
        assert_eq!(offset_secs("UTC+1"), 3600);
        assert_eq!(offset_secs("utc+01:00"), 3600);
        assert_eq!(offset_secs("GMT-5"), -5 * 3600);
        assert_eq!(offset_secs("+02"), 2 * 3600);
        assert_eq!(offset_secs("UTC+14"), 14 * 3600);
        assert_eq!(offset_secs("UTC-12"), -12 * 3600);
        assert_eq!(tz("UTC+0"), Tz::UTC);
        assert_eq!(tz("Europe/Berlin"), Tz::Europe__Berlin);
    }

    #[test]
    fn offsets_that_no_fixed_zone_covers_are_rejected() {
        for name in ["UTC+5:30", "UTC+15", "UTC-13", "UTC+", "UTC+1h", "UTC 1", "Mars/Olympus", "+123"] {
            let err = resolve_tz(name).expect_err(name);
            assert!(err.contains("Europe/Berlin"), "{err}");
        }
    }

    #[test]
    fn a_day_key_round_trips() {
        let date = date_of_key(20261129).expect("2026-11-29 is a valid date");
        assert_eq!(key_of(date), 20261129);
        assert_eq!(day_param(20261129), "20261129");
        assert_eq!(day_param(key_of(date_of_key(20260101).unwrap())), "20260101");
        assert_eq!(date_of_key(20261332), None, "no month 13");
        assert_eq!(date_of_key(0), None);
    }

    #[test]
    fn the_local_day_follows_the_timezone() {
        // 2026-11-29T23:30Z is already 2026-11-30 in Berlin, still the 29th in UTC.
        let instant = 1_795_995_000;
        assert_eq!(day_key(&tz("UTC"), instant), Some(20261129));
        assert_eq!(day_key(&tz("Europe/Berlin"), instant), Some(20261130));
        assert_eq!(key_of(local_date(&tz("Pacific/Auckland"), instant).unwrap()), 20261130);
    }

    #[test]
    fn a_day_window_is_dst_safe() {
        // Berlin: the spring-forward day is 23 hours long, the autumn day 25.
        let spring = date_of_key(20270328).unwrap();
        let autumn = date_of_key(20261025).unwrap();
        let spring_start = day_start_unix(&tz("Europe/Berlin"), spring).unwrap();
        let next = day_start_unix(&tz("Europe/Berlin"), shift(spring, 1).unwrap()).unwrap();
        assert_eq!(next - spring_start, 23 * 3600);
        let autumn_start = day_start_unix(&tz("Europe/Berlin"), autumn).unwrap();
        let autumn_next = day_start_unix(&tz("Europe/Berlin"), shift(autumn, 1).unwrap()).unwrap();
        assert_eq!(autumn_next - autumn_start, 25 * 3600);
        assert_eq!(day_start_unix(&tz("UTC"), spring), Some(1_806_192_000));
    }

    #[test]
    fn an_unannounced_time_is_anchored_to_the_local_day() {
        // ESPN's placeholder: 2026-10-17T04:00Z is midnight Eastern on the 17th.
        let instant = rfc3339_unix("2026-10-17T04:00Z").unwrap();
        assert_eq!(instant, 1_792_209_600);
        let utc_day = day_start_unix(&tz("UTC"), date_of_key(20261017).unwrap()).unwrap();
        assert_eq!(placeholder_day_start(instant, &tz("UTC")), Some(utc_day));
        // In Berlin that same date starts two hours earlier.
        assert_eq!(placeholder_day_start(instant, &tz("Europe/Berlin")), Some(utc_day - 7200));
    }

    #[test]
    fn times_parse_and_render_as_rfc3339() {
        assert_eq!(rfc3339_unix("2026-03-10T17:45Z"), Some(1_773_164_700), "espn omits the seconds");
        assert_eq!(rfc3339_unix("2026-03-10T17:45:00Z"), Some(1_773_164_700));
        assert_eq!(rfc3339_unix("2026-03-10T18:45+01:00"), Some(1_773_164_700));
        assert_eq!(rfc3339_unix("2026-03-10T18:45:00+01:00"), Some(1_773_164_700));
        assert_eq!(rfc3339_unix("2026-03-10T17:45:00"), Some(1_773_164_700), "no offset is utc");
        assert_eq!(rfc3339_unix(""), None);
        assert_eq!(rfc3339_unix("tomorrow"), None);
        assert_eq!(iso8601(1_773_164_700).as_deref(), Some("2026-03-10T17:45:00Z"));
    }

    #[test]
    fn a_bad_timezone_is_an_error_that_names_it() {
        assert!(resolve_tz("Europe/Berlin").is_ok());
        assert_eq!(resolve_tz(" ").unwrap(), Tz::UTC);
        let err = resolve_tz("Mars/Olympus").unwrap_err();
        assert!(err.contains("Mars/Olympus"));
    }
}
