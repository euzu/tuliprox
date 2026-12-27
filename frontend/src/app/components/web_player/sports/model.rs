use crate::services::{PlayerEventsError, SportsChannel, SportsEvent, SportsEventsAnswer, SportsLeague};
use chrono::NaiveDate;
use std::collections::HashSet;

/// First day chip: yesterday.
pub const DAY_MIN_OFFSET: i32 = -1;
/// Last day chip: five days ahead.
pub const DAY_MAX_OFFSET: i32 = 5;
/// Age at which a shown today is read again. Shorter than the minute timer, because the
/// answer arrives a moment after the tick that asked for it.
pub const REFRESH_AFTER_MS: i64 = 50_000;

/// One day chip: a calendar day and its offset from the plugin's today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SportsDay {
    pub date: NaiveDate,
    pub offset: i32,
}

impl SportsDay {
    /// The `YYYY-MM-DD` key a request and the guard compare by.
    pub fn day_key(&self) -> String { self.date.format("%Y-%m-%d").to_string() }

    /// Label key for the relative names, `None` for a plain weekday chip.
    pub const fn relative_label_key(self) -> Option<&'static str> {
        match self.offset {
            -1 => Some("LABEL.WEB_PLAYER_SPORTS_YESTERDAY"),
            0 => Some("LABEL.WEB_PLAYER_TODAY"),
            1 => Some("LABEL.WEB_PLAYER_SPORTS_TOMORROW"),
            _ => None,
        }
    }
}

/// The plugin's today: the first day of its dateless answer, which the plugin itself
/// derives from its `now` and `timezone`.
pub fn plugin_today(answer: &SportsEventsAnswer) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(&answer.from, "%Y-%m-%d").ok()
}

/// Yesterday through five days ahead of the plugin's today, in chip order.
pub fn sports_days(today: NaiveDate) -> Vec<SportsDay> {
    (DAY_MIN_OFFSET..=DAY_MAX_OFFSET)
        .map(|offset| SportsDay { date: today + chrono::Duration::days(i64::from(offset)), offset })
        .collect()
}

/// The local date of the unix second `now` in the named time zone.
pub fn local_today(now: i64, timezone: &str) -> Option<NaiveDate> {
    let tz: chrono_tz::Tz = timezone.trim().parse().ok()?;
    chrono::TimeZone::timestamp_opt(&tz, now, 0).single().map(|time| time.date_naive())
}

/// The plugin's today of one answer, from its `now` and `timezone`; an answer
/// without a usable clock reading keeps the day in its `from` field.
pub fn answer_today(answer: &SportsEventsAnswer) -> Option<NaiveDate> {
    local_today(answer.now, &answer.timezone).or_else(|| plugin_today(answer))
}

/// The shown day after the plugin day moved from `previous_today` to `new_today`:
/// today moves on to the new today, a hand-picked day keeps its date.
pub fn rolled_selection(selected: SportsDay, previous_today: NaiveDate, new_today: NaiveDate) -> SportsDay {
    if selected.date == previous_today {
        return SportsDay { date: new_today, offset: 0 };
    }
    let days = (selected.date - new_today).num_days();
    let offset = i32::try_from(days).unwrap_or(if days < 0 { i32::MIN } else { i32::MAX });
    SportsDay { date: selected.date, offset }
}

/// The known status of one event. Unknown text stays unknown so one odd event cannot break sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusKind {
    Scheduled,
    Live,
    Final,
    Postponed,
    Cancelled,
    Unknown,
}

pub fn status_kind(status: &str) -> StatusKind {
    match status.trim().to_ascii_lowercase().as_str() {
        "scheduled" => StatusKind::Scheduled,
        "live" => StatusKind::Live,
        "final" => StatusKind::Final,
        "postponed" => StatusKind::Postponed,
        "cancelled" => StatusKind::Cancelled,
        _ => StatusKind::Unknown,
    }
}

/// One shown group of a day, in page order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventGroup {
    Live,
    Later,
    Finished,
}

impl EventGroup {
    pub const ORDER: [Self; 3] = [Self::Live, Self::Later, Self::Finished];

    pub const fn title_key(self) -> &'static str {
        match self {
            Self::Live => "LABEL.LIVE",
            Self::Later => "LABEL.WEB_PLAYER_SPORTS_LATER",
            Self::Finished => "LABEL.WEB_PLAYER_SPORTS_FINISHED",
        }
    }
}

/// Live now; postponed, cancelled and final under Finished; everything else waits under Later.
pub fn group_of(event: &SportsEvent) -> EventGroup {
    match status_kind(&event.status) {
        StatusKind::Live => EventGroup::Live,
        StatusKind::Final | StatusKind::Postponed | StatusKind::Cancelled => EventGroup::Finished,
        StatusKind::Scheduled | StatusKind::Unknown => EventGroup::Later,
    }
}

/// Label key of the state text for a postponed or cancelled event.
pub fn state_label_key(event: &SportsEvent) -> Option<&'static str> {
    match status_kind(&event.status) {
        StatusKind::Postponed => Some("LABEL.WEB_PLAYER_SPORTS_POSTPONED"),
        StatusKind::Cancelled => Some("LABEL.WEB_PLAYER_SPORTS_CANCELLED"),
        _ => None,
    }
}

/// Whether one side of the event is a favourite team.
pub fn is_favourite_event(event: &SportsEvent, favourite_ids: &HashSet<String>) -> bool {
    [&event.home, &event.away]
        .into_iter()
        .flatten()
        .any(|team| team.id.as_deref().is_some_and(|id| !id.is_empty() && favourite_ids.contains(id)))
}

/// One non-empty group with its events in display order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventGroupView {
    pub group: EventGroup,
    pub events: Vec<SportsEvent>,
}

/// Groups the events of one league filter: favourites first, then by start time.
/// Empty groups stay out.
pub fn group_events(
    events: &[SportsEvent],
    league: Option<&str>,
    favourite_ids: &HashSet<String>,
) -> Vec<EventGroupView> {
    let mut grouped: Vec<EventGroupView> =
        EventGroup::ORDER.iter().map(|group| EventGroupView { group: *group, events: Vec::new() }).collect();
    for event in events {
        if league.is_some_and(|code| event.league != code) {
            continue;
        }
        let group = group_of(event);
        if let Some(slot) = grouped.iter_mut().find(|slot| slot.group == group) {
            slot.events.push(event.clone());
        }
    }
    for slot in &mut grouped {
        slot.events.sort_by(|left, right| {
            is_favourite_event(right, favourite_ids)
                .cmp(&is_favourite_event(left, favourite_ids))
                .then_with(|| left.start.cmp(&right.start))
                .then_with(|| left.id.cmp(&right.id))
                .then_with(|| left.name.cmp(&right.name))
        });
    }
    grouped.into_iter().filter(|slot| !slot.events.is_empty()).collect()
}

/// The channels of the event the caller's playlist carries, in answer order, without repeats.
pub fn playable_channels(event: &SportsEvent) -> Vec<&SportsChannel> {
    let mut seen = HashSet::new();
    let mut channels = Vec::new();
    for reference in &event.channels {
        if let Some(channel) = reference.channel.as_ref().filter(|channel| channel.virtual_id > 0) {
            if seen.insert(channel.virtual_id) {
                channels.push(channel);
            }
        }
    }
    channels
}

/// What the channel line of a card says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelLine<'a> {
    One(&'a SportsChannel),
    Many(usize),
    None,
}

pub fn channel_line(event: &SportsEvent) -> ChannelLine<'_> {
    let channels = playable_channels(event);
    match channels.len() {
        0 => ChannelLine::None,
        1 => ChannelLine::One(channels[0]),
        count => ChannelLine::Many(count),
    }
}

/// Whether the event has two sides with names to show.
pub fn is_two_sided(event: &SportsEvent) -> bool { event.home.is_some() && event.away.is_some() }

fn trimmed_non_empty(text: Option<&str>) -> Option<String> {
    text.map(str::trim).filter(|text| !text.is_empty()).map(str::to_string)
}

/// The extra line of a single-entry event: its circuit, tournament, round or weight class.
pub fn extra_label(event: &SportsEvent) -> Option<String> {
    let mut parts = Vec::new();
    for text in
        [event.circuit.as_deref(), event.tournament.as_deref(), event.round.as_deref(), event.weight_class.as_deref()]
    {
        if let Some(part) = trimmed_non_empty(text) {
            parts.push(part);
        }
    }
    if parts.is_empty() {
        let sessions: Vec<String> =
            event.sessions.iter().filter_map(|session| trimmed_non_empty(Some(session))).collect();
        if !sessions.is_empty() {
            return Some(sessions.join(" - "));
        }
        return None;
    }
    Some(parts.join(" - "))
}

/// Period and clock of a live event, whichever the provider sent.
pub fn live_clock_text(event: &SportsEvent) -> Option<String> {
    if status_kind(&event.status) != StatusKind::Live {
        return None;
    }
    let clock = trimmed_non_empty(event.clock.as_deref());
    match (event.period, clock) {
        (Some(period), Some(clock)) => Some(format!("{period} - {clock}")),
        (Some(period), None) => Some(period.to_string()),
        (None, clock) => clock,
    }
}

/// One live event as a home card: title, score, picture and the channel it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSportCard {
    pub title: String,
    pub subtitle: Option<String>,
    pub image_url: Option<String>,
    pub virtual_id: u32,
    pub channel_name: String,
    pub start: i64,
}

fn score_subtitle(home_score: Option<i64>, away_score: Option<i64>) -> Option<String> {
    match (home_score, away_score) {
        (Some(home), Some(away)) => Some(format!("{home} - {away}")),
        (Some(score), None) | (None, Some(score)) => Some(score.to_string()),
        (None, None) => None,
    }
}

/// Live events with at least one channel: favourites first, then by start time.
/// A two-sided event reads as its teams, any other live event by its own name;
/// scores and logos are whatever sides the event carries.
pub fn live_sport_cards(events: &[SportsEvent], favourite_ids: &HashSet<String>) -> Vec<LiveSportCard> {
    let mut decorated: Vec<(bool, LiveSportCard)> = Vec::new();
    for event in events {
        if status_kind(&event.status) != StatusKind::Live {
            continue;
        }
        let channels = playable_channels(event);
        let Some(channel) = channels.first() else {
            continue;
        };
        let parts = match (&event.home, &event.away) {
            (Some(home), Some(away)) => Some((
                format!("{} - {}", home.name, away.name),
                score_subtitle(home.score, away.score),
                trimmed_non_empty(home.logo.as_deref()).or_else(|| trimmed_non_empty(away.logo.as_deref())),
            )),
            (home, away) => trimmed_non_empty(Some(event.name.as_str())).map(|name| {
                let image_url = trimmed_non_empty(home.as_ref().and_then(|team| team.logo.as_deref()))
                    .or_else(|| trimmed_non_empty(away.as_ref().and_then(|team| team.logo.as_deref())));
                let subtitle = score_subtitle(
                    home.as_ref().and_then(|team| team.score),
                    away.as_ref().and_then(|team| team.score),
                );
                (name, subtitle, image_url)
            }),
        };
        let Some((title, subtitle, image_url)) = parts else {
            continue;
        };
        decorated.push((
            is_favourite_event(event, favourite_ids),
            LiveSportCard {
                title,
                subtitle,
                image_url,
                virtual_id: channel.virtual_id,
                channel_name: channel.name.clone(),
                start: event.start,
            },
        ));
    }
    decorated.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.start.cmp(&right.1.start))
            .then_with(|| left.1.title.cmp(&right.1.title))
    });
    decorated.into_iter().map(|(_, card)| card).collect()
}

/// Whether a refresh of the shown day is due now. A hidden document, playback, another day
/// than the plugin's today and a running `429` wait all hold it back.
pub fn refresh_due(
    now_ms: i64,
    last_loaded_ms: Option<i64>,
    visible: bool,
    playing: bool,
    shown_is_today: bool,
    blocked_until_ms: i64,
) -> bool {
    if !visible || playing || !shown_is_today || now_ms < blocked_until_ms {
        return false;
    }
    match last_loaded_ms {
        None => true,
        Some(loaded_at) => now_ms.saturating_sub(loaded_at) >= REFRESH_AFTER_MS,
    }
}

/// The end of a `429` wait, in the same millisecond clock as [`refresh_due`].
pub fn blocked_until(now_ms: i64, retry_after_secs: u64) -> i64 {
    now_ms.saturating_add(i64::try_from(retry_after_secs).unwrap_or(i64::MAX).saturating_mul(1000))
}

/// Whether choosing a league must ask the server again: only a cut-short answer needs it.
pub fn must_ask_league(selected_league: Option<&str>, answer_truncated: bool) -> bool {
    selected_league.is_some_and(|league| !league.is_empty()) && answer_truncated
}

/// The league a chip change must ask for now, given the filter of the shown answer.
/// `None` also when the shown answer already is that league or a complete unfiltered one.
pub fn league_request_for_chip(
    selected_league: Option<&str>,
    asked_league: Option<&str>,
    answer_truncated: bool,
) -> Option<String> {
    match (selected_league, asked_league) {
        (Some(selected), None) if must_ask_league(Some(selected), answer_truncated) => Some(selected.to_string()),
        (Some(selected), Some(asked)) if selected != asked => Some(selected.to_string()),
        _ => None,
    }
}

/// The league a cut-short unfiltered answer is followed up with: the league chosen
/// meanwhile, asked once on its own. `None` keeps the shown answer as the last one.
pub fn follow_up_league(asked: Option<&str>, truncated: bool, chosen: Option<&str>) -> Option<String> {
    match (asked, chosen) {
        (None, Some(league)) if truncated && !league.is_empty() => Some(league.to_string()),
        _ => None,
    }
}

/// The chips of the leagues that can have tables and team seasons.
pub fn table_leagues(chips: &[SportsLeague]) -> Vec<SportsLeague> {
    chips.iter().filter(|league| league.team_data).cloned().collect()
}

/// The table league to show: the shared choice when it can have a table, else the
/// first league that can. `None` when no league can.
pub fn effective_table_league(selected: Option<&str>, chips: &[SportsLeague]) -> Option<String> {
    let tables = table_leagues(chips);
    tables
        .iter()
        .find(|league| selected == Some(league.code.as_str()))
        .or_else(|| tables.first())
        .map(|league| league.code.clone())
}

/// The chips to show after an answer: an answer asked with a league lists only that league,
/// so the chips of the last unfiltered answer stay. An older plugin sends no league list at
/// all; its chips come from the events, with the code as the name.
pub fn chip_leagues(
    asked_league: Option<&str>,
    answer: &SportsEventsAnswer,
    kept: &[SportsLeague],
) -> Vec<SportsLeague> {
    if asked_league.is_some() {
        return kept.to_vec();
    }
    if !answer.leagues.is_empty() {
        return answer.leagues.clone();
    }
    let mut seen = HashSet::new();
    answer
        .events
        .iter()
        .map(|event| event.league.as_str())
        .filter(|code| !code.is_empty() && seen.insert(*code))
        .map(|code| SportsLeague { code: code.to_string(), name: code.to_string(), ..SportsLeague::default() })
        .collect()
}

/// Generation fence of the day loads: an answer lands only for the newest load of the shown
/// day and request league.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DayLoadGuard {
    generation: u64,
    day_key: String,
    league: Option<String>,
}

impl DayLoadGuard {
    /// Begins a load and returns the generation its answer belongs to.
    pub fn begin(&mut self, day_key: &str, league: Option<&str>) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.day_key = day_key.to_string();
        self.league = league.map(str::to_string);
        self.generation
    }

    pub fn is_current(&self, generation: u64, day_key: &str, league: Option<&str>) -> bool {
        generation != 0 && generation == self.generation && self.day_key == day_key && self.league.as_deref() == league
    }

    /// Makes every open answer stale.
    pub fn invalidate(&mut self) { self.generation = self.generation.wrapping_add(1).max(1); }
}

/// The wait the next load respects after an error: the `Retry-After` delay of a `429`, else none.
pub fn error_blocked_until(now_ms: i64, error: &PlayerEventsError) -> i64 {
    match error {
        PlayerEventsError::RateLimited { retry_after_secs } => blocked_until(now_ms, *retry_after_secs),
        PlayerEventsError::Failed => now_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{SportsChannel, SportsChannelRef, SportsTeam};
    use chrono::NaiveDate;

    fn day(year: i32, month: u32, day: u32) -> NaiveDate { NaiveDate::from_ymd_opt(year, month, day).expect("a date") }

    fn team(id: Option<&str>, name: &str, score: Option<i64>) -> SportsTeam {
        SportsTeam {
            id: id.map(str::to_string),
            name: name.to_string(),
            abbreviation: String::new(),
            logo: None,
            score,
        }
    }

    fn event(id: &str, league: &str, start: i64, status: &str) -> SportsEvent {
        SportsEvent {
            id: id.to_string(),
            league: league.to_string(),
            name: format!("Event {id}"),
            start,
            status: status.to_string(),
            home: Some(team(Some("espn:football:12"), "Home FC", Some(2))),
            away: Some(team(Some("espn:football:8"), "Away FC", Some(1))),
            ..SportsEvent::default()
        }
    }

    fn with_channel(event: &mut SportsEvent, virtual_id: u32, name: &str) {
        event.channels.push(SportsChannelRef {
            channel: Some(SportsChannel { virtual_id, name: name.to_string(), logo: None }),
            ..SportsChannelRef::default()
        });
    }

    #[test]
    fn days_run_from_yesterday_to_five_ahead_of_the_plugin_today() {
        let answer = SportsEventsAnswer { from: "2026-11-29".to_string(), ..SportsEventsAnswer::default() };
        let today = plugin_today(&answer).expect("the plugin day parses");
        assert_eq!(today, day(2026, 11, 29));
        let days = sports_days(today);
        assert_eq!(
            days.iter().map(|day| (day.offset, day.day_key())).collect::<Vec<_>>(),
            vec![
                (-1, "2026-11-28".to_string()),
                (0, "2026-11-29".to_string()),
                (1, "2026-11-30".to_string()),
                (2, "2026-12-01".to_string()),
                (3, "2026-12-02".to_string()),
                (4, "2026-12-03".to_string()),
                (5, "2026-12-04".to_string()),
            ]
        );
        assert_eq!(days[0].relative_label_key(), Some("LABEL.WEB_PLAYER_SPORTS_YESTERDAY"));
        assert_eq!(days[1].relative_label_key(), Some("LABEL.WEB_PLAYER_TODAY"));
        assert_eq!(days[2].relative_label_key(), Some("LABEL.WEB_PLAYER_SPORTS_TOMORROW"));
        assert_eq!(days[3].relative_label_key(), None);
        // Month and year borders move with the calendar, not with fixed seconds.
        let new_year = sports_days(day(2026, 12, 31));
        assert_eq!(new_year.first().map(SportsDay::day_key).as_deref(), Some("2026-12-30"));
        assert_eq!(new_year.last().map(SportsDay::day_key).as_deref(), Some("2027-01-05"));
        assert_eq!(plugin_today(&SportsEventsAnswer::default()), None);
    }

    #[test]
    fn groups_split_live_later_and_finished_with_postponed_states() {
        let events = vec![
            event("1", "nfl", 300, "scheduled"),
            event("2", "nfl", 100, "live"),
            event("3", "nfl", 200, "final"),
            event("4", "nfl", 400, "postponed"),
            event("5", "nfl", 250, "cancelled"),
            event("6", "nfl", 150, "mystery"),
        ];
        let grouped = group_events(&events, None, &HashSet::new());
        assert_eq!(
            grouped
                .iter()
                .map(|slot| (slot.group, slot.events.iter().map(|event| event.id.as_str()).collect::<Vec<_>>()))
                .collect::<Vec<_>>(),
            vec![
                (EventGroup::Live, vec!["2"]),
                (EventGroup::Later, vec!["6", "1"]),
                (EventGroup::Finished, vec!["3", "5", "4"]),
            ]
        );
        assert_eq!(state_label_key(&events[3]), Some("LABEL.WEB_PLAYER_SPORTS_POSTPONED"));
        assert_eq!(state_label_key(&events[4]), Some("LABEL.WEB_PLAYER_SPORTS_CANCELLED"));
        assert_eq!(state_label_key(&events[1]), None);
        assert_eq!(EventGroup::Live.title_key(), "LABEL.LIVE");
    }

    #[test]
    fn favourites_come_first_then_start_time_and_league_filters() {
        let mut favourite_game = event("9", "nba", 900, "scheduled");
        favourite_game.away = Some(team(Some("espn:basketball:3"), "Fav Away", None));
        let events = vec![event("1", "nfl", 100, "scheduled"), favourite_game, event("2", "nfl", 50, "scheduled")];
        let favourites: HashSet<String> = ["espn:basketball:3".to_string()].into_iter().collect();

        let all = group_events(&events, None, &favourites);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].events.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(), vec!["9", "2", "1"]);

        let nfl_only = group_events(&events, Some("nfl"), &favourites);
        assert_eq!(nfl_only[0].events.iter().map(|event| event.id.as_str()).collect::<Vec<_>>(), vec!["2", "1"]);
        assert_eq!(group_events(&events, Some("nhl"), &favourites).len(), 0);
        assert!(is_favourite_event(&events[1], &favourites));
        assert!(!is_favourite_event(&events[0], &favourites));
    }

    #[test]
    fn channels_dedupe_and_the_line_counts_what_plays() {
        let mut event = event("1", "nfl", 100, "scheduled");
        assert_eq!(channel_line(&event), ChannelLine::None);
        with_channel(&mut event, 7, "Main TV");
        with_channel(&mut event, 7, "Main TV again");
        with_channel(&mut event, 0, "No id");
        event.channels.push(SportsChannelRef::default());
        assert_eq!(playable_channels(&event).len(), 1);
        assert_eq!(
            channel_line(&event),
            ChannelLine::One(&SportsChannel { virtual_id: 7, name: "Main TV".to_string(), logo: None })
        );
        with_channel(&mut event, 9, "Second TV");
        assert_eq!(channel_line(&event), ChannelLine::Many(2));
    }

    #[test]
    fn single_entry_events_carry_their_place_and_live_events_their_clock() {
        let mut race = event("1", "f1", 100, "scheduled");
        race.home = None;
        race.away = None;
        race.circuit = Some("  Spa  ".to_string());
        race.sessions = vec!["Qualifying".to_string(), "Race".to_string()];
        assert!(!is_two_sided(&race));
        assert_eq!(extra_label(&race).as_deref(), Some("Spa"));

        let mut tennis = event("2", "atp", 100, "scheduled");
        tennis.home = None;
        tennis.away = None;
        tennis.tournament = Some("Wimbledon".to_string());
        tennis.round = Some("Final".to_string());
        assert_eq!(extra_label(&tennis).as_deref(), Some("Wimbledon - Final"));

        let mut sessions_only = event("3", "f1", 100, "scheduled");
        sessions_only.sessions = vec!["Qualifying".to_string(), " ".to_string(), "Race".to_string()];
        assert_eq!(extra_label(&sessions_only).as_deref(), Some("Qualifying - Race"));
        assert_eq!(extra_label(&event("4", "nfl", 100, "scheduled")), None);

        let mut live = event("5", "nfl", 100, "live");
        live.period = Some(2);
        live.clock = Some("03:12".to_string());
        assert_eq!(live_clock_text(&live).as_deref(), Some("2 - 03:12"));
        live.clock = None;
        assert_eq!(live_clock_text(&live).as_deref(), Some("2"));
        live.period = None;
        live.clock = Some(" 04:00 ".to_string());
        assert_eq!(live_clock_text(&live).as_deref(), Some("04:00"));
        live.status = "scheduled".to_string();
        assert_eq!(live_clock_text(&live), None);
    }

    #[test]
    fn live_home_cards_carry_two_sides_or_the_event_name() {
        let mut live = event("1", "nfl", 200, "live");
        with_channel(&mut live, 7, "Main TV");
        let mut no_channel = event("2", "nfl", 100, "live");
        no_channel.home.as_mut().expect("a side").logo = Some("https://img.example/gone.png".to_string());
        let mut single = event("3", "f1", 50, "live");
        single.away = None;
        with_channel(&mut single, 8, "Race TV");
        let mut finished = event("4", "nfl", 10, "final");
        with_channel(&mut finished, 9, "Old TV");
        let mut favourite_live = event("5", "nfl", 900, "live");
        favourite_live.away = Some(team(Some("espn:football:99"), "Fav Away", None));
        with_channel(&mut favourite_live, 11, "Fav TV");
        let mut race = event("6", "f1", 75, "live");
        race.name = "Grand Prix of Spa".to_string();
        race.home = None;
        race.away = None;
        with_channel(&mut race, 12, "Race TV");

        let favourites: HashSet<String> = ["espn:football:99".to_string()].into_iter().collect();
        let cards = live_sport_cards(&[live.clone(), no_channel, single, finished, favourite_live, race], &favourites);
        assert_eq!(cards.len(), 4, "no-channel and finished events stay out, single-entry events join in");
        assert_eq!(cards[0].title, "Home FC - Fav Away");
        assert_eq!(cards[0].subtitle.as_deref(), Some("2"), "only the home side carries a score");
        assert_eq!(cards[0].virtual_id, 11);
        assert_eq!(cards[1].title, "Event 3", "a one-sided event reads by its own name");
        assert_eq!(cards[1].subtitle.as_deref(), Some("2"));
        assert_eq!(cards[1].virtual_id, 8);
        assert_eq!(cards[2].title, "Grand Prix of Spa");
        assert_eq!(cards[2].subtitle, None, "a single-entry event carries no score");
        assert_eq!(cards[2].image_url, None, "a single-entry event carries no logo");
        assert_eq!(cards[2].virtual_id, 12);
        assert_eq!(cards[3].title, "Home FC - Away FC");
        assert_eq!(cards[3].subtitle.as_deref(), Some("2 - 1"));
        assert_eq!(cards[3].channel_name, "Main TV");
    }

    #[test]
    fn refresh_waits_visible_idle_today_unblocked_and_sixty_seconds_old() {
        assert!(refresh_due(50_000, Some(0), true, false, true, 0), "exactly old enough");
        assert!(!refresh_due(49_999, Some(0), true, false, true, 0));
        assert!(refresh_due(0, None, true, false, true, 0), "never loaded");
        assert!(!refresh_due(120_000, Some(0), false, false, true, 0), "hidden");
        assert!(!refresh_due(120_000, Some(0), true, true, true, 0), "playing");
        assert!(!refresh_due(120_000, Some(0), true, false, false, 0), "another day");
        assert!(!refresh_due(59_999, Some(0), true, false, true, 60_000), "inside the wait");
        assert!(refresh_due(60_000, Some(0), true, false, true, 60_000), "the wait is over");
        assert_eq!(blocked_until(1_000, 60), 61_000);
        assert_eq!(error_blocked_until(1_000, &PlayerEventsError::RateLimited { retry_after_secs: 12 }), 13_000);
        assert_eq!(error_blocked_until(1_000, &PlayerEventsError::Failed), 1_000);
    }

    #[test]
    fn a_league_is_asked_again_only_after_a_cut_short_answer() {
        assert!(!must_ask_league(Some("nfl"), false));
        assert!(must_ask_league(Some("nfl"), true));
        assert!(!must_ask_league(None, true));
        assert!(!must_ask_league(Some(""), true));

        let all = vec![SportsLeague { code: "nfl".to_string(), name: "NFL".to_string(), ..SportsLeague::default() }];
        let asked = vec![SportsLeague { code: "nba".to_string(), name: "NBA".to_string(), ..SportsLeague::default() }];
        let answer = SportsEventsAnswer { leagues: asked.clone(), ..SportsEventsAnswer::default() };
        assert_eq!(chip_leagues(None, &answer, &all), asked, "an unfiltered answer replaces the chips");
        assert_eq!(chip_leagues(Some("nba"), &answer, &all), all, "a filtered answer keeps the chips");

        // Chip changes against the shown answer: complete data filters locally, cut or
        // other-league data is asked again, back to All is asked unfiltered by the caller.
        assert_eq!(league_request_for_chip(Some("nfl"), None, false), None);
        assert_eq!(league_request_for_chip(Some("nfl"), None, true).as_deref(), Some("nfl"));
        assert_eq!(league_request_for_chip(Some("nba"), Some("nfl"), false).as_deref(), Some("nba"));
        assert_eq!(league_request_for_chip(Some("nfl"), Some("nfl"), true), None);
        assert_eq!(league_request_for_chip(None, Some("nfl"), true), None);
    }

    #[test]
    fn an_answer_without_a_league_list_takes_the_chips_from_its_events() {
        let answer = SportsEventsAnswer {
            events: vec![
                event("1", "nfl", 1, "live"),
                event("2", "nba", 2, "live"),
                event("3", "nfl", 3, "live"),
                event("4", "", 4, "live"),
            ],
            ..SportsEventsAnswer::default()
        };
        let chips = chip_leagues(None, &answer, &[]);
        assert_eq!(
            chips.iter().map(|league| (league.code.as_str(), league.short_label())).collect::<Vec<_>>(),
            vec![("nfl", "nfl"), ("nba", "nba")]
        );
        assert_eq!(chip_leagues(None, &SportsEventsAnswer::default(), &[]), Vec::new());
    }

    #[test]
    fn the_guard_keeps_only_the_newest_day_and_league_answer() {
        let mut guard = DayLoadGuard::default();
        let first = guard.begin("2026-11-29", None);
        let second = guard.begin("2026-11-30", None);
        assert_ne!(first, second);
        assert!(!guard.is_current(first, "2026-11-29", None), "a newer day load makes the older answer stale");
        assert!(guard.is_current(second, "2026-11-30", None));
        assert!(!guard.is_current(second, "2026-11-29", None), "the day moved on");
        assert!(!guard.is_current(second, "2026-11-30", Some("nfl")), "the request league moved on");
        assert!(!guard.is_current(0, "2026-11-30", None), "generation zero never applies");
        let league_load = guard.begin("2026-11-30", Some("nfl"));
        assert!(guard.is_current(league_load, "2026-11-30", Some("nfl")));
        assert!(!guard.is_current(second, "2026-11-30", None));
        guard.invalidate();
        assert!(!guard.is_current(league_load, "2026-11-30", Some("nfl")), "unmounting stale-ifies the answer");
    }

    #[test]
    fn the_answer_today_comes_from_its_clock_and_time_zone() {
        use chrono::TimeZone;
        let late_utc = chrono::Utc.with_ymd_and_hms(2026, 11, 29, 23, 30, 0).single().expect("a time").timestamp();
        let berlin = SportsEventsAnswer {
            now: late_utc,
            timezone: "Europe/Berlin".to_string(),
            from: "2026-11-29".to_string(),
            ..SportsEventsAnswer::default()
        };
        assert_eq!(answer_today(&berlin), Some(day(2026, 11, 30)), "Berlin is already on the next day");
        let utc = SportsEventsAnswer { timezone: "UTC".to_string(), ..berlin.clone() };
        assert_eq!(answer_today(&utc), Some(day(2026, 11, 29)));
        let dateless = SportsEventsAnswer { from: "2026-11-29".to_string(), ..SportsEventsAnswer::default() };
        assert_eq!(answer_today(&dateless), Some(day(2026, 11, 29)), "an answer without a clock keeps its from day");
        let odd_zone = SportsEventsAnswer { timezone: "Nowhere/Special".to_string(), ..berlin.clone() };
        assert_eq!(answer_today(&odd_zone), Some(day(2026, 11, 29)), "an unknown zone falls back to the from day");
    }

    #[test]
    fn a_rolled_over_day_moves_today_and_keeps_a_hand_picked_date() {
        let previous = day(2026, 11, 29);
        let next = day(2026, 11, 30);
        assert_eq!(
            rolled_selection(SportsDay { date: previous, offset: 0 }, previous, next),
            SportsDay { date: next, offset: 0 },
            "looking at today moves on to the new today"
        );
        assert_eq!(
            rolled_selection(SportsDay { date: next, offset: 1 }, previous, next),
            SportsDay { date: next, offset: 0 },
            "a hand-picked tomorrow keeps its date and becomes today"
        );
        assert_eq!(
            rolled_selection(SportsDay { date: day(2026, 11, 28), offset: -1 }, previous, next),
            SportsDay { date: day(2026, 11, 28), offset: -2 },
            "a hand-picked yesterday keeps its date"
        );
    }

    #[test]
    fn a_cut_short_answer_is_followed_by_the_chosen_league() {
        assert_eq!(follow_up_league(None, true, Some("nfl")).as_deref(), Some("nfl"));
        assert_eq!(follow_up_league(None, false, Some("nfl")), None, "a complete answer filters locally");
        assert_eq!(follow_up_league(Some("nba"), true, Some("nfl")), None, "a filtered answer is not followed up");
        assert_eq!(follow_up_league(None, true, None), None);
        assert_eq!(follow_up_league(None, true, Some("")), None);
    }

    #[test]
    fn only_leagues_with_team_data_feed_the_tables() {
        let chips = vec![
            SportsLeague { code: "nfl".to_string(), team_data: true, ..SportsLeague::default() },
            SportsLeague { code: "ufc".to_string(), ..SportsLeague::default() },
            SportsLeague { code: "nba".to_string(), team_data: true, ..SportsLeague::default() },
        ];
        assert_eq!(
            table_leagues(&chips).iter().map(|league| league.code.as_str()).collect::<Vec<_>>(),
            vec!["nfl", "nba"]
        );
        assert_eq!(effective_table_league(Some("ufc"), &chips).as_deref(), Some("nfl"), "falls back to the first");
        assert_eq!(effective_table_league(Some("nba"), &chips).as_deref(), Some("nba"));
        assert_eq!(effective_table_league(None, &chips).as_deref(), Some("nfl"));
        assert_eq!(effective_table_league(None, &chips[1..2]), None, "no league with team data, no table league");
    }
}
