//! Reads the time of an event from the parts of a channel name.

use crate::ics::dummy::resolve_local_boundary;
use chrono::{
    format::{Parsed, StrftimeItems},
    DateTime, Datelike, Days, Duration, NaiveDate, NaiveTime,
};
use chrono_tz::{America, Europe, Tz};
use std::collections::HashMap;
use tuliprox_core::model::NamePatternStrategy;

/// A name without a date shows an event for at least this long after its start.
const MIN_LOOKBACK_MINUTES: i64 = 6 * 60;
/// Below a day, so that one time of day is one event.
const MAX_LOOKBACK_MINUTES: i64 = 23 * 60;

/// The non empty parts of a matched name.
pub(super) struct EventText<'a> {
    pub start: Option<&'a str>,
    pub end: Option<&'a str>,
    pub date: Option<&'a str>,
    pub zone: Option<&'a str>,
}

pub(super) struct EventTime {
    pub start: i64,
    pub stop: i64,
    /// The start as `HH:MM` in the timezone of the event.
    pub label: String,
}

/// `None` when a part cannot be read. A time is never guessed.
pub(super) fn event_time(strategy: &NamePatternStrategy, text: &EventText<'_>, now: i64) -> Option<EventTime> {
    let zone = match text.zone {
        Some(zone) => resolve_zone(zone, &strategy.tz_aliases)?,
        None => strategy.timezone,
    };
    let start_time = parse_time(text.start?, &strategy.time_format)?;
    let end_time = match text.end {
        Some(end) => Some(parse_time(end, &strategy.time_format)?),
        None => None,
    };
    let date = if let Some(date) = text.date {
        dated(zone, date, strategy.date_format.as_deref()?, start_time, now)?
    } else {
        let lookback_seconds = end_time.map_or_else(
            || i64::from(strategy.duration_minutes) * 60,
            |end| {
                let span = end.signed_duration_since(start_time)
                    + if end <= start_time { Duration::days(1) } else { Duration::zero() };
                span.num_seconds()
            },
        );
        undated(zone, start_time, lookback_seconds, now)?
    };
    let start = instant(zone, date, start_time)?;
    let duration_stop = start + i64::from(strategy.duration_minutes) * 60;
    let stop = match end_time {
        Some(end_time) => {
            let end_date = if end_time <= start_time { date.succ_opt()? } else { date };
            // Both ends of a very short event can fall into the skipped hour of a clock change.
            Some(instant(zone, end_date, end_time)?).filter(|stop| *stop > start).unwrap_or(duration_stop)
        }
        None => duration_stop,
    };
    let label = DateTime::from_timestamp(start, 0)?.with_timezone(&zone).format("%H:%M").to_string();
    Some(EventTime { start, stop, label })
}

/// Providers write `EST` in summer too, so the abbreviations name zones and not fixed offsets.
fn resolve_zone(name: &str, aliases: &HashMap<String, Tz>) -> Option<Tz> {
    let upper = name.to_uppercase();
    if let Some(zone) = aliases.get(&upper) {
        return Some(*zone);
    }
    let zone = match upper.as_str() {
        "ET" | "EST" | "EDT" => America::New_York,
        "CT" | "CST" | "CDT" => America::Chicago,
        "MT" | "MST" | "MDT" => America::Denver,
        "PT" | "PST" | "PDT" => America::Los_Angeles,
        "UK" | "BST" => Europe::London,
        "GMT" | "UTC" => Tz::UTC,
        "CET" | "CEST" => Europe::Berlin,
        "EET" | "EEST" => Europe::Athens,
        _ => return name.parse().ok(),
    };
    Some(zone)
}

fn parse_parts(value: &str, format: &str) -> Option<Parsed> {
    let mut parsed = Parsed::new();
    chrono::format::parse(&mut parsed, value, StrftimeItems::new(format)).ok()?;
    Some(parsed)
}

/// A time without minutes, like `8PM`, is a full hour.
fn parse_time(value: &str, format: &str) -> Option<NaiveTime> {
    let mut parsed = parse_parts(value, format)?;
    if parsed.minute().is_none() {
        parsed.set_minute(0).ok()?;
    }
    parsed.to_naive_time().ok()
}

fn instant(zone: Tz, date: NaiveDate, time: NaiveTime) -> Option<i64> {
    resolve_local_boundary(zone, date.and_time(time)).ok()
}

/// A date without a year is the one of last, this or next year that is closest to `now`.
fn dated(zone: Tz, value: &str, format: &str, time: NaiveTime, now: i64) -> Option<NaiveDate> {
    let parsed = parse_parts(value, format)?;
    if parsed.year().is_some() || parsed.year_mod_100().is_some() {
        return parsed.to_naive_date().ok();
    }
    let year = DateTime::from_timestamp(now, 0)?.with_timezone(&zone).year();
    (year - 1..=year + 1)
        .filter_map(|year| {
            let mut parsed = parsed.clone();
            parsed.set_year(i64::from(year)).ok()?;
            let date = parsed.to_naive_date().ok()?;
            Some((instant(zone, date, time)?.abs_diff(now), date))
        })
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, date)| date)
}

/// The first day whose `time` is not older than the lookback.
fn undated(zone: Tz, time: NaiveTime, lookback_seconds: i64, now: i64) -> Option<NaiveDate> {
    let lookback = lookback_seconds.clamp(MIN_LOOKBACK_MINUTES * 60, MAX_LOOKBACK_MINUTES * 60);
    let earliest = now - lookback;
    let day =
        DateTime::from_timestamp(earliest, 0)?.with_timezone(&zone).date_naive().checked_sub_days(Days::new(1))?;
    day.iter_days().take(4).find(|date| instant(zone, *date, time).is_some_and(|start| start >= earliest))
}
