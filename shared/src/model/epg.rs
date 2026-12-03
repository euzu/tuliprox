use crate::model::VirtualId;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    cmp::{max, min},
    sync::Arc,
};

fn get_epg_interval(channels: &Vec<EpgChannel>) -> (i64, i64) {
    if channels.is_empty() {
        return (0, 0);
    }
    let mut epg_start = i64::MAX;
    let mut epg_stop = i64::MIN;
    for channel in channels {
        for programme in &channel.programmes {
            epg_start = min(epg_start, programme.start);
            epg_stop = max(epg_stop, programme.stop);
        }
    }
    // Handle case where channels exist but have no programmes
    if epg_start == i64::MAX {
        return (0, 0);
    }
    (epg_start, epg_stop)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EpgTv {
    pub start: i64,
    pub stop: i64,
    pub channels: Vec<EpgChannel>,
}

impl EpgTv {
    pub fn new(channels: Vec<EpgChannel>) -> Self {
        let (start, stop) = get_epg_interval(&channels);
        Self { start, stop, channels }
    }
}

impl PartialEq for EpgTv {
    fn eq(&self, other: &Self) -> bool {
        self.start == other.start && self.stop == other.stop
        // Note: self.channels is skipped
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EpgChannel {
    pub id: Arc<str>,
    pub title: Option<Arc<str>>,
    pub icon: Option<Arc<str>>,
    pub programmes: Vec<EpgProgramme>,
}

/// How to combine source rows with identical start and stop times.
#[derive(Clone, Copy)]
pub enum ExactIntervalPolicy {
    /// Keep the priority winner and backfill missing provider metadata from its siblings.
    SourcePriority,
    /// An interval is not a movie identity. Keep competing airings until replay is resolved for a viewer.
    PreserveDistinctAirings,
}

impl ExactIntervalPolicy {
    fn matching_row<'a>(self, rows: &'a mut [EpgProgramme], incoming: &EpgProgramme) -> Option<&'a mut EpgProgramme> {
        match self {
            Self::SourcePriority => rows.first_mut(),
            Self::PreserveDistinctAirings => match incoming.tmdb_movie_id() {
                Some(id) => rows.iter_mut().find(|row| row.tmdb_movie_id() == Some(id)),
                // Equal episode numbers already imply the same absence of a movie ID.
                None if incoming.title.is_some() => rows.iter_mut().find(|row| {
                    row.title == incoming.title
                        && row.sub_title == incoming.sub_title
                        && row.episode_nums == incoming.episode_nums
                }),
                None => None,
            },
        }
    }
}

impl EpgChannel {
    pub fn new(id: Arc<str>) -> Self { Self { id, title: None, icon: None, programmes: Vec::new() } }

    pub fn has_exact_interval_duplicates(&self) -> bool {
        self.programmes.windows(2).any(|w| (w[0].start, w[0].stop) == (w[1].start, w[1].stop))
    }

    /// Rows must be in (start, stop, source priority) order.
    pub fn merge_exact_intervals(&mut self, policy: ExactIntervalPolicy) {
        if !self.has_exact_interval_duplicates() {
            return;
        }
        let rows = std::mem::take(&mut self.programmes);
        let mut merged: Vec<EpgProgramme> = Vec::with_capacity(rows.len());
        let mut first = 0;
        for row in rows {
            if merged.last().is_none_or(|p| (p.start, p.stop) != (row.start, row.stop)) {
                first = merged.len();
            } else if let Some(winner) = policy.matching_row(&mut merged[first..], &row) {
                winner.backfill(row);
                continue;
            }
            merged.push(row);
        }
        self.programmes = merged;
    }

    pub fn get_programme_with_limit(&self, limit: u32) -> Vec<&EpgProgramme> {
        let now = Utc::now().timestamp();
        self.get_programme_with_limit_at(limit, now)
    }

    /// Programmes in start order whose stop time is at or after `now`, at most `limit` entries.
    pub fn get_programme_with_limit_at(&self, limit: u32, now: i64) -> Vec<&EpgProgramme> {
        // Programmes are sorted by start, not by stop. Use binary search only
        // for the first future entry, then scan the earlier prefix for an
        // overlapping programme whose stop time has not passed.
        let first_future = self.programmes.partition_point(|programme| programme.start < now);
        let start_idx =
            self.programmes[..first_future].iter().position(|programme| programme.stop >= now).unwrap_or(first_future);
        self.programmes.iter().skip(start_idx).filter(|programme| programme.stop >= now).take(limit as usize).collect()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct EpgCategory {
    pub value: Arc<str>,
    #[serde(default)]
    pub lang: Option<Arc<str>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct EpgEpisodeNum {
    #[serde(default)]
    pub system: Option<Arc<str>>,
    pub value: Arc<str>,
}

/// Published editions of one TMDB movie, in catalogue order. The common single-edition
/// case keeps the compact integer encoding.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum VodMovieIds {
    One(VirtualId),
    Multiple(Arc<Vec<VirtualId>>),
}

impl VodMovieIds {
    pub fn as_slice(&self) -> &[VirtualId] {
        match self {
            Self::One(id) => std::slice::from_ref(id),
            Self::Multiple(ids) => ids.as_slice(),
        }
    }

    pub fn add_edition(&mut self, id: VirtualId) {
        if !self.as_slice().contains(&id) {
            match self {
                Self::One(first) => *self = Self::Multiple(Arc::new(vec![*first, id])),
                Self::Multiple(ids) => Arc::make_mut(ids).push(id),
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct EpgProgramme {
    pub start: i64,
    pub stop: i64,
    pub title: Option<Arc<str>>,
    pub desc: Option<Arc<str>>,
    #[serde(default)]
    pub catchup_id: Option<Arc<str>>,
    #[serde(default)]
    pub categories: Vec<EpgCategory>,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub is_new: bool,
    /// XMLTV `<previously-shown>` flag. Required for the
    /// tri-state `AiringStatus` (Unknown / New / Repeat) used by
    /// new-episode rules. The legacy `is_new` field stays
    /// serialized for backward compatibility; new code should
    /// derive `airing_status()` from both flags.
    #[serde(default)]
    pub previously_shown: bool,
    #[serde(default)]
    pub icon: Option<Arc<str>>,
    #[serde(default)]
    pub sub_title: Option<Arc<str>>,
    #[serde(default)]
    pub episode_nums: Vec<EpgEpisodeNum>,
    /// Assigned by the target writer, never taken from the XMLTV `catchup-id` attribute.
    #[serde(default)]
    pub vod_movie_ids: Option<VodMovieIds>,
    #[serde(skip)]
    channel: Arc<str>,
}

impl EpgProgramme {
    // the channel_id is only available when read from xml file, reading from db do not return any epg_id
    pub fn get_transient_channel_id(&self) -> &Arc<str> { &self.channel }

    /// Restores the channel id of a programme read back from a store, where it is not serialised.
    pub fn set_transient_channel_id(&mut self, channel: Arc<str>) { self.channel = channel; }
}

impl EpgProgramme {
    pub fn new(start: i64, stop: i64, channel: Arc<str>) -> Self {
        Self::new_all(start, stop, channel, None, None, None)
    }
    pub fn new_all(
        start: i64,
        stop: i64,
        channel: Arc<str>,
        title: Option<Arc<str>>,
        desc: Option<Arc<str>>,
        catchup_id: Option<Arc<str>>,
    ) -> Self {
        Self {
            start,
            stop,
            channel,
            title,
            desc,
            catchup_id,
            categories: Vec::new(),
            is_live: false,
            is_new: false,
            previously_shown: false,
            icon: None,
            sub_title: None,
            episode_nums: Vec::new(),
            vod_movie_ids: None,
        }
    }

    /// An exact TMDB movie reference. TV IDs, `IMDb` IDs and ambiguous movie references do not name a movie.
    pub fn tmdb_movie_id(&self) -> Option<u32> {
        let mut movie = None;
        for entry in &self.episode_nums {
            if !entry.system.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("themoviedb.org")) {
                continue;
            }
            let Some(id) = entry.value.trim().strip_prefix("movie/") else { continue };
            if !id.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let id = id.parse::<u32>().ok().filter(|v| *v > 0)?;
            if movie.is_some_and(|previous| previous != id) {
                return None;
            }
            movie = Some(id);
        }
        movie
    }

    /// Fold one lower-priority source row into the winning row for this exact interval.
    pub fn backfill(&mut self, incoming: Self) {
        if self.title.is_none() {
            self.title = incoming.title;
        }
        if self.sub_title.is_none() {
            self.sub_title = incoming.sub_title;
        }
        if self.desc.is_none() {
            self.desc = incoming.desc;
        }
        if self.icon.is_none() {
            self.icon = incoming.icon;
        }
        if self.catchup_id.is_none() {
            self.catchup_id = incoming.catchup_id;
        }
        if self.categories.is_empty() {
            self.categories = incoming.categories;
        }
        if self.episode_nums.is_empty() {
            self.episode_nums = incoming.episode_nums;
        }
        self.is_live |= incoming.is_live;
        self.is_new |= incoming.is_new;
        self.previously_shown |= incoming.previously_shown;
    }

    /// Pure: collapse the two XMLTV booleans into the tri-state
    /// `AiringStatus`. Never infer `Repeat` only from old
    /// `is_new == false`. Both `false` means `Unknown`; `is_new`
    /// wins over `previously_shown` so an
    /// explicit `<new>` survives a merged `<previously-shown>`
    /// from another source.
    pub fn airing_status(&self) -> crate::model::recording::AiringStatus {
        use crate::model::recording::AiringStatus;
        if self.is_new {
            AiringStatus::New
        } else if self.previously_shown {
            AiringStatus::Repeat
        } else {
            AiringStatus::Unknown
        }
    }
}

/// Request DTO for per-stream EPG lookup.
/// The Vec allows future batch expansion (multiple `epg_channel_ids`) without a redesign.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamEpgRequest {
    pub items: Vec<StreamEpgItemRequest>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEpgItemRequest {
    pub epg_channel_id: String,
    #[serde(default)]
    pub target_id: Option<u16>,
    #[serde(default)]
    pub reference_ts: Option<i64>,
}

/// Response DTO for per-stream EPG lookup.
/// Contains entries per unique `epg_channel_id`, programmes already filtered to 8h window.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StreamEpgResponse {
    pub entries: Vec<StreamEpgEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEpgEntry {
    pub epg_channel_id: String,
    #[serde(default)]
    pub target_id: Option<u16>,
    pub programmes: Vec<EpgProgrammeDto>,
}

/// Programme DTO with timeshift-adjusted display strings and raw timestamps for local current/next computation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpgProgrammeDto {
    /// Raw UTC start timestamp — use for local current/next computation.
    pub start_timestamp: i64,
    /// Raw UTC stop timestamp.
    pub stop_timestamp: i64,
    /// Timeshift-adjusted display string, e.g. "20260421090000 +0200".
    pub start: String,
    /// Timeshift-adjusted display string.
    pub stop: String,
    pub title: String,
}

#[cfg(test)]
mod tests {
    use super::{EpgChannel, EpgProgramme};
    use crate::utils::Internable;

    #[test]
    fn vod_catchup_requires_an_unambiguous_positive_tmdb_movie_reference() {
        let mut p = EpgProgramme::new(0, 1, "festival".intern());
        let entry =
            |system: &str, value: &str| super::EpgEpisodeNum { system: Some(system.intern()), value: value.intern() };
        for (system, value) in [
            ("imdb.com", "movie/1"),
            ("themoviedb.org", "tv/1"),
            ("themoviedb.org", "movie/0"),
            ("themoviedb.org", "movie/+1"),
            ("themoviedb.org", "movie/1/credits"),
            ("themoviedb.org", "movie/4294967296"),
        ] {
            p.episode_nums = vec![entry(system, value)];
            assert_eq!(p.tmdb_movie_id(), None, "{system}: {value}");
        }
        p.episode_nums = vec![entry("imdb.com", "title/tt32204858"), entry("themoviedb.org", "movie/1356670")];
        assert_eq!(p.tmdb_movie_id(), Some(1_356_670));
        p.episode_nums.push(entry("themoviedb.org", "movie/7"));
        assert_eq!(p.tmdb_movie_id(), None);
    }

    #[test]
    fn vod_catchup_keeps_an_unidentified_programme_separate_from_a_movie_in_either_priority_order() {
        let id = "festival".intern();
        let news = EpgProgramme::new_all(10, 20, id.clone(), Some("Noticias".intern()), None, None);
        let mut film = EpgProgramme::new_all(10, 20, id.clone(), Some("Película B".intern()), None, None);
        film.episode_nums
            .push(super::EpgEpisodeNum { system: Some("themoviedb.org".into()), value: "movie/42".into() });
        let mut repeat = film.clone();
        repeat.desc = Some("Synopsis".intern());
        for rows in [vec![news.clone(), film.clone()], vec![film, news]] {
            let mut channel = EpgChannel::new(id.clone());
            channel.programmes = rows;
            channel.programmes.push(repeat.clone());
            channel.merge_exact_intervals(super::ExactIntervalPolicy::PreserveDistinctAirings);
            assert_eq!(channel.programmes.len(), 2);
            let news = channel.programmes.iter().find(|p| p.title.as_deref() == Some("Noticias")).unwrap();
            assert_eq!((news.tmdb_movie_id(), news.desc.as_deref()), (None, None));
            let film = channel.programmes.iter().find(|p| p.title.as_deref() == Some("Película B")).unwrap();
            assert_eq!((film.tmdb_movie_id(), film.desc.as_deref()), (Some(42), Some("Synopsis")));
        }
    }

    #[test]
    fn vod_catchup_merges_non_movies_only_with_matching_title_and_episode_metadata() {
        let mut channel = EpgChannel::new("festival".intern());
        let untitled = EpgProgramme::new(10, 20, channel.id.clone());
        let mut first = untitled.clone();
        first.title = Some("Festival".intern());
        first.episode_nums.push(super::EpgEpisodeNum { system: None, value: "1".intern() });
        let mut other = first.clone();
        other.episode_nums[0].value = "2".intern();
        let mut duplicate = first.clone();
        duplicate.desc = Some("Synopsis".intern());
        channel.programmes = vec![untitled.clone(), first, other, untitled, duplicate];

        channel.merge_exact_intervals(super::ExactIntervalPolicy::PreserveDistinctAirings);

        let [untitled, first, other, next_untitled] = channel.programmes.as_slice() else {
            panic!("expected one merge")
        };
        assert!(untitled.title.is_none() && next_untitled.title.is_none());
        assert_eq!(first.desc.as_deref(), Some("Synopsis"));
        assert_eq!(other.episode_nums[0].value.as_ref(), "2");
        assert!(other.desc.is_none());
    }

    #[test]
    fn exact_interval_merge_keeps_repeat_evidence_without_overriding_new() {
        use super::ExactIntervalPolicy::{PreserveDistinctAirings, SourcePriority};
        use crate::model::recording::AiringStatus;

        for policy in [SourcePriority, PreserveDistinctAirings] {
            for (is_new, expected) in [(false, AiringStatus::Repeat), (true, AiringStatus::New)] {
                let mut channel = EpgChannel::new("film".intern());
                let mut preferred =
                    EpgProgramme::new_all(10, 20, channel.id.clone(), Some("Film".intern()), None, None);
                preferred.is_new = is_new;
                let mut repeat = preferred.clone();
                repeat.is_new = false;
                repeat.previously_shown = true;
                channel.programmes = vec![preferred, repeat];

                channel.merge_exact_intervals(policy);

                let [merged] = channel.programmes.as_slice() else { panic!("expected one airing") };
                assert!(merged.previously_shown);
                assert_eq!(merged.airing_status(), expected);
            }
        }
    }

    #[test]
    fn vod_catchup_reads_old_guide_rows_and_round_trips_ordered_editions() {
        use super::{VirtualId, VodMovieIds};
        let p = EpgProgramme::new(0, 1, "festival".intern());
        // B+Tree values are positional MessagePack: `vod_movie_ids` always occupies slot 12.
        let none_bytes = rmp_serde::to_vec(&p).unwrap();
        let none_fields: Vec<serde_json::Value> = rmp_serde::from_slice(&none_bytes).unwrap();
        assert_eq!(none_fields.len(), 13);
        assert_eq!(none_fields[12], serde_json::Value::Null);
        let none_row: EpgProgramme = rmp_serde::from_slice(&none_bytes).unwrap();
        assert_eq!(none_row.vod_movie_ids, None);

        // Pre-upgrade rows have 12 positional fields without `vod_movie_ids`.
        let old_row: EpgProgramme = rmp_serde::from_slice(&rmp_serde::to_vec(&none_fields[..12]).unwrap()).unwrap();
        assert_eq!(old_row.vod_movie_ids, None);

        let one = EpgProgramme { vod_movie_ids: Some(VodMovieIds::One(VirtualId::new(17))), ..p.clone() };
        let one_bytes = rmp_serde::to_vec(&one).unwrap();
        let one_fields: Vec<serde_json::Value> = rmp_serde::from_slice(&one_bytes).unwrap();
        assert_eq!(one_fields.len(), 13);
        assert_eq!(one_fields[12], serde_json::json!(17));
        let one_row: EpgProgramme = rmp_serde::from_slice(&one_bytes).unwrap();
        assert_eq!(one_row.vod_movie_ids, Some(VodMovieIds::One(VirtualId::new(17))));

        let mut ids = VodMovieIds::One(VirtualId::new(17));
        for id in [8, 17, 4] {
            ids.add_edition(VirtualId::new(id));
        }
        let multi_bytes = rmp_serde::to_vec(&EpgProgramme { vod_movie_ids: Some(ids), ..p }).unwrap();
        let multi_fields: Vec<serde_json::Value> = rmp_serde::from_slice(&multi_bytes).unwrap();
        assert_eq!(multi_fields.len(), 13);
        let row: EpgProgramme = rmp_serde::from_slice(&multi_bytes).unwrap();
        assert_eq!(row.vod_movie_ids.unwrap().as_slice(), [17, 8, 4].map(VirtualId::new));

        let alias_ignored: EpgProgramme = serde_json::from_str(r#"{"start":0,"stop":1,"vod_virtual_id":17}"#).unwrap();
        assert_eq!(alias_ignored.vod_movie_ids, None);
    }

    #[test]
    fn programme_limit_handles_non_monotonic_stop_times() {
        let channel = EpgChannel {
            id: "channel".intern(),
            title: None,
            icon: None,
            programmes: vec![
                EpgProgramme::new(0, 100, "channel".intern()),
                EpgProgramme::new(10, 20, "channel".intern()),
                EpgProgramme::new(30, 40, "channel".intern()),
            ],
        };

        let programmes = channel.get_programme_with_limit_at(1, 50);
        assert_eq!(programmes.len(), 1);
        assert_eq!(programmes[0].start, 0);
    }

    #[test]
    fn programme_limit_excludes_expired_entries_after_current_programme() {
        let channel = EpgChannel {
            id: "channel".intern(),
            title: None,
            icon: None,
            programmes: vec![
                EpgProgramme::new(0, 100, "channel".intern()),
                EpgProgramme::new(10, 20, "channel".intern()),
                EpgProgramme::new(60, 80, "channel".intern()),
            ],
        };

        let programmes = channel.get_programme_with_limit_at(2, 50);
        assert_eq!(programmes.len(), 2);
        assert_eq!(programmes[0].start, 0);
        assert_eq!(programmes[1].start, 60);
    }

    #[test]
    fn airing_status_uses_is_new_for_new() {
        let mut p = EpgProgramme::new(0, 1, "c".intern());
        p.is_new = true;
        p.previously_shown = false;
        assert!(matches!(p.airing_status(), crate::model::recording::AiringStatus::New));
    }

    #[test]
    fn airing_status_uses_previously_shown_for_repeat() {
        let mut p = EpgProgramme::new(0, 1, "c".intern());
        p.is_new = false;
        p.previously_shown = true;
        assert!(matches!(p.airing_status(), crate::model::recording::AiringStatus::Repeat));
    }

    #[test]
    fn airing_status_unknown_when_neither_flag_set() {
        let p = EpgProgramme::new(0, 1, "c".intern());
        assert!(matches!(p.airing_status(), crate::model::recording::AiringStatus::Unknown));
    }

    #[test]
    fn airing_status_is_new_wins_over_previously_shown() {
        // An explicit `<new>` survives a merged `<previously-shown>`
        // from another source.
        let mut p = EpgProgramme::new(0, 1, "c".intern());
        p.is_new = true;
        p.previously_shown = true;
        assert!(matches!(p.airing_status(), crate::model::recording::AiringStatus::New));
    }
}
