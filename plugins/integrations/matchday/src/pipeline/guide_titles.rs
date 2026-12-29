//! Events on linear channels, found through the titles of the stored guide.
//!
//! A channel such as "ESPN 2" never names a game, but its guide does. For the
//! channels a source lists as `linear` the reconciler asks the host for the
//! stored programmes, matches each title against the events that start with the
//! programme, and hands the channel to the event as one more stream.
//!
//! The guide is the one the previous update stored, so a new title counts one
//! update later. A missing guide never fails the update.

use crate::{
    lifecycle::{
        identity::event_identity_text, ordering::has_local_broadcast, KeywordSet, MatchedStream, StreamMatchType,
    },
    matching::{
        detection::DetectionKeywords,
        matcher::{MatcherConfig, StreamMatchCache, StreamMatcher},
        result::MatchMethod,
        team_matcher::UserAlias,
    },
    model::Event,
    state::inventory::InventoryStream,
    time, Settings,
};
use std::collections::{BTreeMap, BTreeSet};
use tuliprox_plugin_sdk::{
    guide::{self, GuideProgramme},
    prelude::*,
};

/// The most linear channels one target reads a guide for: one host call.
const MAX_LINEAR_CHANNELS: usize = 200;
/// The host ends an answer after this many programmes.
const HOST_ANSWER_LIMIT: usize = 5000;
/// A running game keeps its programme although the programme began before now.
const LOOK_BACK_SECS: i64 = 12 * 60 * 60;
/// The host reads at most 14 days per call.
const MAX_RANGE_SECS: i64 = 14 * 24 * 60 * 60;
/// How long before the start of a game its programme may begin: the pregame show.
const PREGAME_SECS: i64 = 60 * 60;
/// How long after the start of a game its programme may begin.
const LATE_START_SECS: i64 = 30 * 60;
/// Titles with one of these words are not the game itself.
const NOT_LIVE_WORDS: [&str; 6] = ["replay", "repeat", "encore", "highlights", "wiederholung", "rediffusion"];

/// One linear channel of a source, with the leagues the source searches.
pub struct LinearChannel<'a> {
    pub stream: &'a InventoryStream,
    pub leagues: Vec<String>,
}

/// What the title match reads besides the channels.
pub struct TitleMatchInput<'a> {
    pub settings: &'a Settings,
    pub target: &'a str,
    pub events: &'a BTreeMap<String, Event>,
    pub aliases: &'a [UserAlias],
    pub now: i64,
    pub deadline_unix: i64,
}

/// Whether `programme` can be the broadcast of a game that starts at `start_unix`.
fn covers_start(programme: &GuideProgramme, start_unix: i64) -> bool {
    start_unix < programme.stop
        && programme.start >= start_unix.saturating_sub(PREGAME_SECS)
        && programme.start <= start_unix.saturating_add(LATE_START_SECS)
}

fn is_live_showing(programme: &GuideProgramme) -> bool {
    let text = format!("{} {}", programme.title, programme.sub_title.as_deref().unwrap_or_default()).to_lowercase();
    !programme.previously_shown
        && !text.split(|c: char| !c.is_alphanumeric()).any(|word| NOT_LIVE_WORDS.contains(&word))
}

/// The texts that may name the game: many guides write "NBA Basketball" as the
/// title and the two teams as the subtitle.
fn texts_of(programme: &GuideProgramme) -> Vec<String> {
    let title = programme.title.trim();
    match programme.sub_title.as_deref().map(str::trim).filter(|sub_title| !sub_title.is_empty()) {
        Some(sub_title) => vec![format!("{title}: {sub_title}"), sub_title.to_string(), title.to_string()],
        None => vec![title.to_string()],
    }
}

/// The programmes of `count` channels, read with `ask`, which gets the position of
/// the first channel to answer. An answer that hit the host's limit is continued
/// from the channel it ended in; its first rows then come twice. When the time is
/// spent or a later answer fails, the programmes read so far count.
fn read_programmes(
    count: usize,
    mut ask: impl FnMut(usize) -> Result<Vec<GuideProgramme>, String>,
    out_of_time: impl Fn() -> bool,
) -> Result<Vec<GuideProgramme>, String> {
    let mut found = Vec::new();
    let mut offset = 0usize;
    while offset < count && (offset == 0 || !out_of_time()) {
        let rows = match ask(offset) {
            Ok(rows) => rows,
            Err(err) if offset == 0 => return Err(err),
            Err(_) => break,
        };
        let cut = rows.len() >= HOST_ANSWER_LIMIT;
        let last = rows.last().map_or(0, |row| row.channel as usize);
        found.extend(rows.into_iter().map(|row| GuideProgramme { channel: row.channel + offset as u32, ..row }));
        if !cut {
            break;
        }
        // One channel that fills a whole answer is not asked for again.
        offset += last.max(1);
    }
    Ok(found)
}

/// A linear channel as one stream of `event`. A pinned one counts as a guide match too, so it keeps its place behind
/// the streams that name the game.
pub fn stream_of_event(
    keywords: &KeywordSet,
    stream: &InventoryStream,
    event: &Event,
    title: Option<&str>,
) -> MatchedStream {
    let keyword = keywords.match_stream(
        Some(&stream.stream_key),
        &stream.name,
        &event_identity_text(event),
        title,
        Some(&stream.group),
    );
    MatchedStream {
        stream_key: stream.stream_key.clone(),
        input_name: stream.input.clone(),
        group: stream.group.clone(),
        stream_name: stream.name.clone(),
        url: stream.url.clone(),
        local_broadcast: has_local_broadcast(event),
        event_id: event.id.clone(),
        segment: None,
        feed_side: None,
        feed_team_id: None,
        keyword: keyword.map(|keyword| keyword.label),
        match_type: StreamMatchType::Event,
        match_method: Some(MatchMethod::Epg.as_str().to_string()),
        program_title: title.map(str::to_string),
    }
}

/// The linear channels that show an event of their leagues, as streams of it.
pub fn match_titles(input: &TitleMatchInput<'_>, channels: &[LinearChannel<'_>]) -> Vec<MatchedStream> {
    let TitleMatchInput { settings, target, events, aliases, now, deadline_unix } = *input;
    let events: Vec<&Event> = events.values().filter(|event| !event.time_tbd).collect();
    if channels.is_empty() || events.is_empty() {
        return Vec::new();
    }
    if channels.len() > MAX_LINEAR_CHANNELS {
        warn!("`{target}`: {} linear channels, only the first {MAX_LINEAR_CHANNELS} are read", channels.len());
    }
    let channels = &channels[..channels.len().min(MAX_LINEAR_CHANNELS)];
    let ids: Vec<&str> = channels.iter().map(|channel| channel.stream.epg_id.as_str()).collect();
    let from = now.saturating_sub(LOOK_BACK_SECS);
    let ahead = i64::from(settings.days_ahead()).saturating_add(1).saturating_mul(24 * 60 * 60);
    let to = now.saturating_add(ahead).min(from.saturating_add(MAX_RANGE_SECS));
    let read = read_programmes(
        ids.len(),
        |offset| guide::programmes(target, &ids[offset..], from, to),
        || clock::now_unix() >= deadline_unix,
    );
    let programmes = match read {
        Ok(programmes) => programmes,
        Err(err) => {
            debug!("`{target}`: no guide titles for the linear channels ({err})");
            return Vec::new();
        }
    };

    // Channels of one start time and league list share the few events that can match.
    let mut slots: BTreeMap<(i64, &[String]), Vec<&GuideProgramme>> = BTreeMap::new();
    for programme in programmes.iter().filter(|programme| is_live_showing(programme)) {
        let Some(channel) = channels.get(programme.channel as usize) else { continue };
        slots.entry((programme.start, channel.leagues.as_slice())).or_default().push(programme);
    }

    let tz = settings.timezone_or_utc();
    let lifecycle = settings.lifecycle();
    let keyword_set = KeywordSet::new(&lifecycle.keywords);
    let mut streams = Vec::new();
    let mut seen: BTreeSet<(u32, String)> = BTreeSet::new();
    for ((_, leagues), programmes) in slots {
        if clock::now_unix() >= deadline_unix {
            warn!("`{target}`: the time for guide titles is spent; the rest waits for the next update");
            break;
        }
        let pool: BTreeMap<String, Event> = events
            .iter()
            .filter(|event| leagues.contains(&event.league))
            .filter(|event| programmes.iter().any(|programme| covers_start(programme, event.start_unix)))
            .map(|event| (event.id.clone(), (*event).clone()))
            .collect();
        // A pregame show can begin the day before its event.
        let days: BTreeSet<_> = pool.values().filter_map(|event| time::local_date(&tz, event.start_unix)).collect();
        if days.is_empty() {
            continue;
        }
        let config = MatcherConfig {
            search_leagues: leagues.to_vec(),
            user_tz: tz,
            sport_durations: lifecycle.timing.sport_durations.clone(),
            negative_cache_enabled: false,
            ..MatcherConfig::default()
        };
        let identity = super::team_index(&pool, leagues);
        let mut matcher = StreamMatcher::new(
            config,
            Some(identity),
            aliases,
            DetectionKeywords::builtin(),
            super::by_league(&pool),
            StreamMatchCache::new(),
        );
        for programme in programmes {
            let stream = channels[programme.channel as usize].stream;
            let texts = texts_of(programme);
            let event =
                texts.iter().flat_map(|text| days.iter().map(move |day| (text, *day))).find_map(|(text, day)| {
                    matcher
                        .match_stream(i64::from(programme.channel), text, day)
                        .into_iter()
                        .filter(|outcome| outcome.is_matched())
                        .find_map(|outcome| outcome.event)
                        .filter(|event| covers_start(programme, event.start_unix))
                });
            let Some(event) = event else { continue };
            if !seen.insert((programme.channel, event.id.clone())) {
                continue;
            }
            debug!("`{target}`: `{}` shows event `{}` as `{}`", stream.name, event.id, programme.title);
            streams.push(stream_of_event(&keyword_set, stream, &event, Some(&programme.title)));
        }
    }
    streams
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Team;
    use tuliprox_plugin_sdk::mock;

    /// 2026-11-29T18:00Z.
    const KICKOFF: i64 = 1_795_975_200;
    const HOUR: i64 = 3600;

    fn event(id: &str, start_unix: i64) -> Event {
        let team = |id: &str, name: &str| Team {
            id: id.to_string(),
            name: name.to_string(),
            short_name: name.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            ..Team::default()
        };
        Event {
            id: id.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            start_unix,
            home: team("12", "Kansas City Chiefs"),
            away: team("8", "Detroit Lions"),
            ..Event::default()
        }
    }

    /// An answer whose rows end in `channel`.
    fn answer(rows: usize, channel: u32) -> Vec<GuideProgramme> {
        let mut rows = vec![row(0, "x", None); rows];
        if let Some(last) = rows.last_mut() {
            last.channel = channel;
        }
        rows
    }

    #[test]
    fn a_cut_answer_continues_at_the_channel_it_ended_in() {
        let mut asked = Vec::new();
        let read = |asked: &mut Vec<usize>, late: bool, fail_at: usize| {
            asked.clear();
            read_programmes(
                10,
                |offset| {
                    asked.push(offset);
                    match offset {
                        _ if offset == fail_at => Err("unavailable".to_string()),
                        0 => Ok(answer(HOST_ANSWER_LIMIT, 3)),
                        3 => Ok(answer(HOST_ANSWER_LIMIT, 0)),
                        _ => Ok(answer(2, 5)),
                    }
                },
                || late,
            )
        };

        let rows = read(&mut asked, false, usize::MAX).expect("rows");
        assert_eq!(asked, [0, 3, 4], "a channel that fills an answer is not asked for again");
        assert_eq!(rows.len(), 2 * HOST_ANSWER_LIMIT + 2);
        assert_eq!(rows.last().map(|row| row.channel), Some(9), "positions count from the first channel");

        assert_eq!(read(&mut asked, true, usize::MAX).expect("rows").len(), HOST_ANSWER_LIMIT);
        assert_eq!(asked, [0], "no further call after the time is spent");

        assert_eq!(read(&mut asked, false, 3).expect("the first answer counts").len(), HOST_ANSWER_LIMIT);
        assert!(read(&mut asked, false, 0).is_err());
    }

    fn row(start: i64, title: &str, sub_title: Option<&str>) -> GuideProgramme {
        GuideProgramme {
            channel: 0,
            start,
            stop: start + 3 * HOUR,
            title: title.to_string(),
            sub_title: sub_title.map(str::to_string),
            is_live: false,
            previously_shown: false,
        }
    }

    /// The event ids the channel "ESPN 2" is matched to with these programmes.
    fn matched(events: &[Event], rows: Vec<GuideProgramme>) -> Vec<String> { matched_in("nfl", events, rows) }

    fn matched_in(league: &str, events: &[Event], rows: Vec<GuideProgramme>) -> Vec<String> {
        mock::reset();
        mock::set_now(KICKOFF - 5 * HOUR);
        for row in rows {
            mock::set_guide_programme("TV", "espn2.us", row);
        }
        let settings = Settings::parse(&format!(r#"{{"leagues":["{league}"],"timezone":"UTC","days_ahead":3}}"#))
            .expect("settings");
        let stream = InventoryStream {
            stream_key: "7".to_string(),
            name: "ESPN 2".to_string(),
            input: "Provider A".to_string(),
            epg_id: "ESPN2.us".to_string(),
            ..InventoryStream::default()
        };
        let events: BTreeMap<String, Event> = events.iter().map(|event| (event.id.clone(), event.clone())).collect();
        let input = TitleMatchInput {
            settings: &settings,
            target: "TV",
            events: &events,
            aliases: &[],
            now: clock::now_unix(),
            deadline_unix: clock::now_unix() + 2,
        };
        let found = match_titles(&input, &[LinearChannel { stream: &stream, leagues: vec![league.to_string()] }]);
        assert!(found.iter().all(|stream| stream.match_method.as_deref() == Some("epg") && stream.stream_key == "7"));
        found.into_iter().map(|stream| stream.event_id).collect()
    }

    #[test]
    fn a_title_or_a_subtitle_names_the_game() {
        let game = [event("evt-1", KICKOFF)];
        assert_eq!(matched(&game, vec![row(KICKOFF, "Detroit Lions at Kansas City Chiefs", None)]), ["evt-1"]);
        assert_eq!(
            matched(&game, vec![row(KICKOFF, "NFL Football", Some("Detroit Lions at Kansas City Chiefs"))]),
            ["evt-1"]
        );
        assert!(matched(&game, vec![row(KICKOFF, "NFL Football", None)]).is_empty());
        assert!(matched(&game, vec![row(KICKOFF, "Dallas Cowboys at Chicago Bears", None)]).is_empty());
    }

    #[test]
    fn the_programme_must_begin_around_the_start_of_the_game() {
        let title = "Detroit Lions at Kansas City Chiefs";
        let game = [event("evt-1", KICKOFF)];
        for (offset, expected) in [
            (-PREGAME_SECS - 60, false),
            (-PREGAME_SECS, true),
            (0, true),
            (LATE_START_SECS, true),
            (LATE_START_SECS + 60, false),
        ] {
            assert_eq!(!matched(&game, vec![row(KICKOFF + offset, title, None)]).is_empty(), expected, "{offset}");
        }
        // A preview that ends before the game is not the game.
        let preview = GuideProgramme { stop: KICKOFF, ..row(KICKOFF - 1800, title, None) };
        assert!(matched(&game, vec![preview]).is_empty());
    }

    #[test]
    fn a_programme_can_begin_the_day_before_the_event() {
        // 00:15 in the time zone of the user.
        let start = KICKOFF + 6 * HOUR + 900;
        let card = Event {
            league: "ufc".to_string(),
            sport: "mma".to_string(),
            name: "UFC 315: Muhammad vs. Della Maddalena".to_string(),
            short_name: "UFC 315".to_string(),
            ..event("evt-1", start)
        };
        let title = "UFC 315: Muhammad vs. Della Maddalena";
        assert_eq!(matched_in("ufc", std::slice::from_ref(&card), vec![row(start, title, None)]), ["evt-1"]);
        assert_eq!(matched_in("ufc", &[card], vec![row(start - 45 * 60, title, None)]), ["evt-1"]);
    }

    #[test]
    fn classic_is_part_of_event_names() {
        let game = [event("evt-1", KICKOFF)];
        let teams = Some("Detroit Lions at Kansas City Chiefs");
        assert_eq!(matched(&game, vec![row(KICKOFF, "NFL Winter Classic", teams)]), ["evt-1"]);
    }

    #[test]
    fn a_repeat_is_not_the_game() {
        let title = "Detroit Lions at Kansas City Chiefs";
        let game = [event("evt-1", KICKOFF)];
        assert!(matched(&game, vec![row(KICKOFF, &format!("{title} (Replay)"), None)]).is_empty());
        assert!(matched(&game, vec![row(KICKOFF, title, Some("Highlights"))]).is_empty());
        assert!(matched(&game, vec![GuideProgramme { previously_shown: true, ..row(KICKOFF, title, None) }]).is_empty());
    }

    #[test]
    fn two_games_of_the_same_teams_are_told_apart_by_time() {
        let title = "Detroit Lions at Kansas City Chiefs";
        let games = [event("evt-1", KICKOFF), event("evt-2", KICKOFF + 5 * HOUR)];
        assert_eq!(matched(&games, vec![row(KICKOFF + 5 * HOUR, title, None)]), ["evt-2"]);
        assert_eq!(
            matched(&games, vec![row(KICKOFF, title, None), row(KICKOFF + 5 * HOUR, title, None)]),
            ["evt-1", "evt-2"]
        );
    }

    #[test]
    fn an_event_without_a_known_start_is_left_out() {
        let game = [Event { time_tbd: true, ..event("evt-1", KICKOFF) }];
        assert!(matched(&game, vec![row(KICKOFF, "Detroit Lions at Kansas City Chiefs", None)]).is_empty());
    }

    #[test]
    fn a_missing_guide_matches_nothing() {
        assert!(matched(&[event("evt-1", KICKOFF)], Vec::new()).is_empty());
    }
}
