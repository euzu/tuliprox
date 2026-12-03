//! Six-hour time blocks (00/06/12/18) and local-time helpers.

use chrono::{DateTime, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use chrono_tz::Tz;

/// Filler programmes align to these local hours.
pub const TIME_BLOCK_HOURS: [u32; 4] = [0, 6, 12, 18];

/// Splits a UTC range into block-aligned chunks without a local wall-time round trip.
///
/// The range bounds stay instants. On a fall-back day a span inside the repeated
/// hour keeps its length instead of collapsing into an inverted local range, and
/// a block ends at the same instant its local 00/06/12/18 boundary names.
#[must_use]
pub fn filler_chunks_unix(tz: &Tz, start_unix: i64, end_unix: i64) -> Vec<(i64, i64)> {
    let mut chunks = Vec::new();
    let mut current = start_unix;
    while current < end_unix {
        let Some(boundary) = next_block_boundary(tz, current) else { break };
        let chunk_end = boundary.min(end_unix);
        if chunk_end <= current {
            break;
        }
        chunks.push((current, chunk_end));
        current = chunk_end;
    }
    chunks
}

/// The first instant after `unix` at which the guide's local clock reaches
/// 00:00, 06:00, 12:00 or 18:00.
fn next_block_boundary(tz: &Tz, unix: i64) -> Option<i64> {
    let local = DateTime::from_timestamp(unix, 0)?.with_timezone(tz);
    let (date, hour) = match TIME_BLOCK_HOURS.iter().copied().find(|hour| *hour > local.hour()) {
        Some(hour) => (local.date_naive(), hour),
        None => (local.date_naive().checked_add_days(chrono::Days::new(1))?, 0),
    };
    let naive = date.and_hms_opt(hour, 0, 0)?;
    unix_from_local_after(tz, naive, unix.saturating_add(1))
}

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

    #[test]
    fn chunks_align_to_six_hour_blocks() {
        let utc = tz("UTC");
        // 2026-02-15 14:00Z -> 22:00Z splits at 18:00Z.
        assert_eq!(
            filler_chunks_unix(&utc, 1_771_164_000, 1_771_192_800),
            vec![(1_771_164_000, 1_771_178_400), (1_771_178_400, 1_771_192_800)]
        );
    }

    #[test]
    fn a_late_start_rolls_to_the_next_midnight() {
        let utc = tz("UTC");
        // 2026-02-15 19:00Z -> 2026-02-16 01:00Z splits at midnight.
        assert_eq!(
            filler_chunks_unix(&utc, 1_771_182_000, 1_771_203_600),
            vec![(1_771_182_000, 1_771_200_000), (1_771_200_000, 1_771_203_600)]
        );
    }

    #[test]
    fn an_empty_or_inverted_range_has_no_chunks() {
        let utc = tz("UTC");
        assert!(filler_chunks_unix(&utc, 1_771_164_000, 1_771_164_000).is_empty());
        assert!(filler_chunks_unix(&utc, 1_771_167_600, 1_771_164_000).is_empty());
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
        assert_eq!(
            unix_from_local_after(&et, repeated, i64::MIN),
            Some(1_793_511_000),
            "the earlier mapping is 05:30Z"
        );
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
    fn unix_chunks_keep_a_fall_back_span_whole() {
        let et = tz("America/New_York");
        // 2026-11-01 05:30Z (01:30 EDT) to 06:15Z (01:15 EST): no boundary inside.
        assert_eq!(filler_chunks_unix(&et, 1_793_511_000, 1_793_513_700), vec![(1_793_511_000, 1_793_513_700)]);
        // 04:00Z (00:00 EDT) to 06:30Z (01:30 EST): the next boundary is 06:00 EST.
        assert_eq!(filler_chunks_unix(&et, 1_793_505_600, 1_793_514_600), vec![(1_793_505_600, 1_793_514_600)]);
    }

    #[test]
    fn unix_chunks_split_on_local_boundaries_across_a_fall_back() {
        let et = tz("America/New_York");
        // 2026-11-01: 00:00 EDT (04:00Z) to 12:00 EST (17:00Z) splits at 06:00 EST.
        assert_eq!(
            filler_chunks_unix(&et, 1_793_505_600, 1_793_552_400),
            vec![(1_793_505_600, 1_793_530_800), (1_793_530_800, 1_793_552_400)]
        );
    }

    #[test]
    fn filler_after_a_game_ending_in_the_fall_back_hour_starts_at_the_game_end() {
        let et = tz("America/New_York");
        // The game ends at 01:30 EST (06:30Z); filler runs to 06:00 EST (11:00Z).
        let game_end = 1_793_514_600;
        assert_eq!(
            filler_chunks_unix(&et, game_end, 1_793_530_800),
            vec![(game_end, 1_793_530_800)],
            "the span stays one block and starts at the game end"
        );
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
