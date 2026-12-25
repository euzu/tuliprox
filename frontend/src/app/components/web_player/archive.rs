use super::channels::GuideWindow;
use shared::model::{UserLiveChannelDto, WebPlayerArchiveDto};
use std::rc::Rc;

/// Seconds of one guide day step.
pub(super) const DAY_SECS: i64 = 24 * 3600;
/// The guide starts this far before now on the shown day.
pub(super) const GUIDE_BEFORE_SECS: i64 = 2 * 3600;
/// The guide ends this far after now on the shown day.
pub(super) const GUIDE_AFTER_SECS: i64 = 24 * 3600;
/// Most days back the guide steps, however far an archive reaches.
const MAX_BACK_DAYS: i64 = 14;
/// Days back when no loaded channel says how far its archive reaches.
const DEFAULT_BACK_DAYS: i64 = 1;

/// A past programme the user chose to play from the archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PastProgramme {
    pub channel: Rc<UserLiveChannelDto>,
    pub title: String,
    pub start_ts: i64,
    pub stop_ts: i64,
}

impl PastProgramme {
    /// The whole programme as the server plays it.
    pub fn archive(&self) -> WebPlayerArchiveDto {
        let duration = self.stop_ts.saturating_sub(self.start_ts).clamp(0, i64::from(u32::MAX));
        #[allow(clippy::cast_sign_loss)]
        let duration_secs = duration as u32;
        WebPlayerArchiveDto { virtual_id: self.channel.virtual_id, start_ts: self.start_ts, duration_secs }
    }
}

/// Whether the guide may step back: `0` is today, negative values are past days.
pub(super) fn max_back_days(days: impl IntoIterator<Item = Option<u32>>) -> i64 {
    match days.into_iter().flatten().max() {
        Some(days) => i64::from(days).min(MAX_BACK_DAYS),
        None => DEFAULT_BACK_DAYS,
    }
}

/// One day step from `day`, held between the furthest past day and today.
pub(super) fn stepped_day(day: i64, step: i64, max_back_days: i64) -> i64 {
    let furthest = -max_back_days.max(0);
    day.saturating_add(step).clamp(furthest, 0)
}

/// The window of one shown day: the length stays the same, so it never passes the server limit.
pub(super) fn guide_day_window(now_ts: i64, day: i64) -> GuideWindow {
    let shift = day.saturating_mul(DAY_SECS);
    (now_ts - GUIDE_BEFORE_SECS + shift, now_ts + GUIDE_AFTER_SECS + shift)
}

/// Whether a programme can be told as playable from the archive: the channel has an archive,
/// the programme is over, and its start is not older than the archive reaches when that is known.
pub fn is_playable_past(
    has_catchup: bool,
    catchup_days: Option<u32>,
    start_ts: i64,
    stop_ts: i64,
    now_ts: i64,
) -> bool {
    if !has_catchup || stop_ts <= start_ts || start_ts >= now_ts || stop_ts > now_ts {
        return false;
    }
    catchup_days.is_none_or(|days| now_ts.saturating_sub(start_ts) <= i64::from(days).saturating_mul(DAY_SECS))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn channel(virtual_id: u32, has_catchup: bool, catchup_days: Option<u32>) -> Rc<UserLiveChannelDto> {
        Rc::new(UserLiveChannelDto {
            virtual_id,
            name: format!("Channel {virtual_id}"),
            channel_no: virtual_id,
            logo: String::new(),
            group: "News".to_string(),
            epg_channel_id: None,
            has_catchup,
            catchup_days,
        })
    }

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn back_limit_is_the_longest_archive_capped_at_fourteen() {
        assert_eq!(max_back_days([]), 1);
        assert_eq!(max_back_days([None, None]), 1);
        assert_eq!(max_back_days([Some(0)]), 0);
        assert_eq!(max_back_days([Some(3), None, Some(7)]), 7);
        assert_eq!(max_back_days([Some(30)]), 14);
        assert_eq!(max_back_days([Some(14), Some(2)]), 14);
    }

    #[test]
    fn a_step_moves_one_day_and_stops_at_both_ends() {
        assert_eq!(stepped_day(0, -1, 7), -1);
        assert_eq!(stepped_day(-3, -1, 7), -4);
        assert_eq!(stepped_day(-7, -1, 7), -7);
        assert_eq!(stepped_day(0, 1, 7), 0);
        assert_eq!(stepped_day(-1, 1, 7), 0);
        assert_eq!(stepped_day(-1, -1, 0), 0);
        assert_eq!(stepped_day(-2, 1, 1), -1);
    }

    #[test]
    fn a_day_window_is_the_today_window_shifted_by_whole_days() {
        assert_eq!(guide_day_window(NOW, 0), (NOW - 7_200, NOW + 86_400));
        assert_eq!(guide_day_window(NOW, -1), (NOW - 7_200 - DAY_SECS, NOW + 86_400 - DAY_SECS));
        assert_eq!(guide_day_window(NOW, -14), (NOW - 7_200 - 14 * DAY_SECS, NOW + 86_400 - 14 * DAY_SECS));
        let (from, to) = guide_day_window(NOW, -14);
        assert_eq!(to - from, GUIDE_BEFORE_SECS + GUIDE_AFTER_SECS);
        assert!(to - from <= 48 * 3600);
    }

    #[test]
    fn only_a_finished_programme_of_a_catchup_channel_is_playable() {
        let start = NOW - 7200;
        let stop = NOW - 3600;
        assert!(is_playable_past(true, Some(7), start, stop, NOW));
        assert!(!is_playable_past(false, Some(7), start, stop, NOW));
        assert!(!is_playable_past(true, Some(7), NOW - 600, NOW + 600, NOW), "running");
        assert!(!is_playable_past(true, Some(7), NOW + 600, NOW + 7200, NOW), "future");
        assert!(!is_playable_past(true, Some(7), NOW, NOW + 3600, NOW), "begins now");
        assert!(!is_playable_past(true, Some(7), stop, start, NOW), "stop before start");
    }

    #[test]
    fn the_age_rule_ends_exactly_at_catchup_days() {
        let limit = 3 * DAY_SECS;
        assert!(is_playable_past(true, Some(3), NOW - limit, NOW - limit + 1800, NOW), "exactly at the limit");
        assert!(!is_playable_past(true, Some(3), NOW - limit - 1, NOW - limit - 1 + 1800, NOW), "one second older");
        assert!(is_playable_past(true, None, NOW - 365 * DAY_SECS, NOW - 365 * DAY_SECS + 1800, NOW), "unknown age");
        assert!(!is_playable_past(true, Some(0), NOW - 1800, NOW - 60, NOW), "zero days");
    }

    #[test]
    fn a_programme_ending_now_is_past_and_starting_now_is_not() {
        assert!(is_playable_past(true, Some(7), NOW - 3600, NOW, NOW), "ends now");
        assert!(!is_playable_past(true, Some(7), NOW - 3600, NOW + 1, NOW), "ends in a second");
        assert!(!is_playable_past(true, Some(7), NOW - 1, NOW - 1, NOW), "empty span");
    }

    #[test]
    fn the_archive_request_carries_the_whole_programme() {
        let programme = PastProgramme {
            channel: channel(7, true, Some(7)),
            title: "News".to_string(),
            start_ts: NOW - 7200,
            stop_ts: NOW - 3600,
        };
        assert_eq!(
            programme.archive(),
            WebPlayerArchiveDto { virtual_id: 7, start_ts: NOW - 7200, duration_secs: 3600 }
        );
        let empty = PastProgramme { stop_ts: NOW - 7200, ..programme.clone() };
        assert_eq!(empty.archive().duration_secs, 0);
    }
}
