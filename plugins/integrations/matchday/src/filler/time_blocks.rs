//! Six-hour time blocks (00/06/12/18) and local-time helpers.

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;

/// Filler programmes align to these local hours.
pub const TIME_BLOCK_HOURS: [u32; 4] = [0, 6, 12, 18];

fn next_time_block(value: NaiveDateTime) -> Option<NaiveDateTime> {
    for hour in TIME_BLOCK_HOURS {
        if value.hour() < hour {
            return value
                .with_hour(hour)
                .and_then(|value| value.with_minute(0))
                .and_then(|value| value.with_second(0))
                .and_then(|value| value.with_nanosecond(0));
        }
    }
    let next_day = value.date().checked_add_days(chrono::Days::new(1))?;
    next_day.and_hms_opt(0, 0, 0)
}

/// Splits a local time range into block-aligned chunks.
#[must_use]
pub fn create_filler_chunks(start: NaiveDateTime, end: NaiveDateTime) -> Vec<(NaiveDateTime, NaiveDateTime)> {
    if start >= end {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut current = start;
    while current < end {
        let Some(block) = next_time_block(current) else {
            break;
        };
        let chunk_end = block.min(end);
        if chunk_end <= current {
            break;
        }
        chunks.push((current, chunk_end));
        current = chunk_end;
    }
    chunks
}

/// The local wall time of `unix` in `tz`.
#[must_use]
pub fn local_naive(tz: &Tz, unix: i64) -> Option<NaiveDateTime> {
    DateTime::from_timestamp(unix, 0).map(|instant| instant.with_timezone(tz).naive_local())
}

/// The UTC unix seconds of a local wall time, resolving a skipped hour forward.
#[must_use]
pub fn unix_from_local(tz: &Tz, naive: NaiveDateTime) -> Option<i64> { unix_from_local_after(tz, naive, i64::MIN) }

/// The UTC unix seconds of a local wall time in `tz`, resolving a skipped hour
/// forward and a repeated hour to the first mapping at or after `not_before`.
///
/// During a DST fall-back a wall time occurs twice. Picking the earlier mapping
/// alone would place a range before an instant already known to be later — a
/// filler block starting in the repeated hour would begin before the game it
/// follows. A caller that knows the instant the range must not precede passes it
/// as `not_before`, and the later mapping is used when the earlier one precedes
/// it. Without a meaningful bound, the earlier mapping is kept.
#[must_use]
pub fn unix_from_local_after(tz: &Tz, naive: NaiveDateTime, not_before: i64) -> Option<i64> {
    for offset in 0..=3 {
        let candidate = naive.checked_add_signed(chrono::Duration::hours(offset))?;
        match tz.from_local_datetime(&candidate) {
            LocalResult::Single(instant) => return Some(instant.timestamp()),
            LocalResult::Ambiguous(earliest, latest) => {
                let earliest = earliest.timestamp();
                let latest = latest.timestamp();
                return Some(if earliest >= not_before { earliest } else { latest });
            }
            LocalResult::None => {}
        }
    }
    None
}

/// The unix seconds of midnight starting `date` in `tz`.
#[must_use]
pub fn day_start(tz: &Tz, date: NaiveDate) -> Option<i64> { crate::time::day_start_unix(tz, date) }

/// Whether a unix range spans two local dates.
#[must_use]
pub fn crosses_midnight(start_unix: i64, end_unix: i64, tz: &Tz) -> bool {
    match (crate::time::local_date(tz, start_unix), crate::time::local_date(tz, end_unix)) {
        (Some(start), Some(end)) => start != end,
        _ => false,
    }
}

/// `date` moved by `days`.
#[must_use]
pub fn shift(date: NaiveDate, days: i64) -> Option<NaiveDate> { crate::time::shift(date, days) }

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn tz(name: &str) -> Tz { name.parse().expect("tz") }

    fn naive(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 2, 15).expect("date").and_hms_opt(hour, minute, 0).expect("time")
    }

    #[test]
    fn chunks_align_to_six_hour_blocks() {
        let chunks = create_filler_chunks(naive(14, 0), naive(22, 0));
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], (naive(14, 0), naive(18, 0)));
        assert_eq!(chunks[1], (naive(18, 0), naive(22, 0)));
    }

    #[test]
    fn a_late_start_rolls_to_the_next_midnight() {
        let chunks = create_filler_chunks(
            naive(19, 0),
            NaiveDate::from_ymd_opt(2026, 2, 16).unwrap().and_hms_opt(1, 0, 0).unwrap(),
        );
        assert_eq!(
            chunks[0],
            (naive(19, 0), NaiveDate::from_ymd_opt(2026, 2, 16).unwrap().and_hms_opt(0, 0, 0).unwrap())
        );
        assert_eq!(chunks[1].1, NaiveDate::from_ymd_opt(2026, 2, 16).unwrap().and_hms_opt(1, 0, 0).unwrap());
    }

    #[test]
    fn an_empty_or_inverted_range_has_no_chunks() {
        assert!(create_filler_chunks(naive(12, 0), naive(12, 0)).is_empty());
        assert!(create_filler_chunks(naive(13, 0), naive(12, 0)).is_empty());
    }

    #[test]
    fn midnight_crossing_uses_the_local_date() {
        let et = tz("America/New_York");
        // 2026-02-16T04:00Z is 23:00 on the 15th in New York; +2h is 01:00 on the 16th.
        let start = 1_771_214_400;
        assert!(crosses_midnight(start, start + 7200, &et));
        assert!(!crosses_midnight(start, start + 600, &et));
        assert!(!crosses_midnight(start, start, &et));
    }

    #[test]
    fn a_local_time_in_the_fall_back_hour_maps_after_the_known_instant() {
        let et = tz("America/New_York");
        // 2026-11-01 01:30 happens twice in New York: 05:30Z (EDT) and 06:30Z (EST).
        let repeated = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap().and_hms_opt(1, 30, 0).unwrap();
        assert_eq!(unix_from_local(&et, repeated), Some(1_793_511_000), "the earlier mapping is 05:30Z");
        assert_eq!(
            unix_from_local_after(&et, repeated, 1_793_511_000),
            Some(1_793_511_000),
            "a bound at the earlier mapping keeps it"
        );
        assert_eq!(
            unix_from_local_after(&et, repeated, 1_793_514_600),
            Some(1_793_514_600),
            "a bound after the earlier mapping picks the later one"
        );
    }

    #[test]
    fn filler_after_a_game_ending_in_the_fall_back_hour_starts_at_the_game_end() {
        let et = tz("America/New_York");
        // The game ends at 01:30 EST (06:30Z); filler runs to 06:00 EST (11:00Z).
        let game_end = 1_793_514_600;
        let start = local_naive(&et, game_end).expect("the local start");
        let end = local_naive(&et, 1_793_530_800).expect("the local end");
        assert_eq!(create_filler_chunks(start, end), vec![(start, end)]);
        assert_eq!(unix_from_local_after(&et, start, game_end), Some(game_end), "filler starts at the game end");
        assert_eq!(unix_from_local_after(&et, end, game_end), Some(1_793_530_800));
    }

    #[test]
    fn a_day_start_survives_a_dst_change() {
        let berlin = tz("Europe/Berlin");
        let date = NaiveDate::from_ymd_opt(2026, 3, 29).expect("date");
        let start = day_start(&berlin, date).expect("start");
        let next = day_start(&berlin, shift(date, 1).expect("next")).expect("next");
        assert_eq!(next - start, 23 * 3600);
    }
}
