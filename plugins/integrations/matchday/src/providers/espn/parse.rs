//! Parsing of the ESPN payloads into the plugin's model.
//!
//! Everything here is a pure function of the JSON: a payload the provider did not
//! fill in yields fewer events, never an error. An event needs an id, a date, one
//! home and one away competitor; anything short of that is skipped.

use crate::{
    model::{Broadcast, Event, SeasonType, Status, StatusState, Team, TeamStats, Venue},
    providers::espn::PROVIDER,
    time,
};
use chrono_tz::Tz;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};

/// The AP poll wins ties in a merged poll set.
const RANKING_PRIMARY_POLL_TYPE: &str = "ap";
/// Tournament seeding is not a ranking.
const RANKING_SEEDING_POLL_TYPE: &str = "tournament";
/// The polls ESPN publishes are top-25 lists.
const RANKING_MAX: i64 = 25;
/// A poll whose newest entry is older than this is last season's leftover.
const RANKING_POLL_MAX_AGE_DAYS: i64 = 45;

/// Every event of a scoreboard or team-schedule payload, in payload order.
///
/// An event id that appears twice is kept once: a merged multi-group scoreboard
/// can repeat a fixture.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Vec<Event> {
    let Some(list) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| event(entry, league, sport, tz))
        .filter(|event| seen.insert(event.id.clone()))
        .collect()
}

/// One event, or `None` when the payload lacks what an event needs.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str, tz: &Tz) -> Option<Event> {
    let id = non_empty(payload, "id")?;
    let competition = payload.get("competitions")?.as_array()?.first()?;
    let competitors = competition.get("competitors")?.as_array()?;
    if competitors.len() < 2 {
        return None;
    }
    let (home, away) = sides(competitors)?;

    let date = non_empty(payload, "date").or_else(|| non_empty(competition, "date"))?;
    let mut start_unix = time::rfc3339_unix(&date)?;
    // ESPN states an unannounced start time outright. The timestamp it sends with
    // it is midnight Eastern, not a kickoff, so the event is anchored to the start
    // of that date in the configured timezone.
    let time_tbd = payload.get("timeValid").and_then(Value::as_bool) == Some(false)
        || competition.get("timeValid").and_then(Value::as_bool) == Some(false);
    if time_tbd {
        if let Some(anchored) = time::placeholder_day_start(start_unix, tz) {
            start_unix = anchored;
        }
    }

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: text(payload, "name"),
        short_name: text(payload, "shortName"),
        start_unix,
        home: team(home, league, sport),
        away: team(away, league, sport),
        status: status(competition.get("status").or_else(|| payload.get("status"))),
        venue: venue(competition.get("venue")),
        broadcasts: broadcasts(competition.get("broadcasts")),
        home_score: number(home.get("score")),
        away_score: number(away.get("score")),
        season_type: season_type(payload.get("season")),
        neutral_site: competition.get("neutralSite").and_then(Value::as_bool).unwrap_or(false),
        time_tbd,
        ..Event::default()
    })
}

/// The teams of a `/teams` payload.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str) -> Vec<Team> {
    let Some(list) = team_list(payload) else {
        return Vec::new();
    };
    list.iter()
        .map(|entry| entry.get("team").unwrap_or(entry))
        .map(|data| team_from_data(data, league, sport))
        .filter(|team| !team.id.is_empty())
        .collect()
}

/// The event described by a `/summary` payload.
///
/// The summary nests the competition below `header` and the venue below
/// `gameInfo`; the event itself is the same shape as on the scoreboard, so it is
/// reshaped and parsed once. The summary's odds, preview prose, series state and
/// per-team leaders are not read.
#[must_use]
pub fn summary_event(payload: &Value, league: &str, sport: &str, event_id: &str, tz: &Tz) -> Option<Event> {
    let header = payload.get("header")?;
    let mut competition = header.get("competitions")?.as_array()?.first()?.clone();
    if let Some(venue) = payload.pointer("/gameInfo/venue") {
        if let Some(competition) = competition.as_object_mut() {
            competition.insert("venue".to_string(), venue.clone());
        }
    }

    let mut event_data = Map::new();
    event_data.insert("id".to_string(), Value::String(event_id.to_string()));
    event_data.insert("name".to_string(), Value::String(text(header, "gameNote")));
    event_data.insert("shortName".to_string(), Value::String(short_name_of(&competition)));
    if let Some(date) = competition.get("date") {
        event_data.insert("date".to_string(), date.clone());
    }
    if let Some(season) = header.get("season") {
        event_data.insert("season".to_string(), season.clone());
    }
    if let Some(time_valid) = header.get("timeValid") {
        event_data.insert("timeValid".to_string(), time_valid.clone());
    }
    event_data.insert("competitions".to_string(), Value::Array(vec![competition]));

    event(&Value::Object(event_data), league, sport, tz)
}

/// The season statistics of one team from a `/teams/<id>` payload.
///
/// The overall record row is the source of the record, streak, seed and scoring
/// averages; the home and road rows give the split records and, when the provider
/// omits them, the same stats are summed per side. A payload without an overall
/// record row has no statistics.
#[must_use]
pub fn team_stats(payload: &Value) -> Option<TeamStats> {
    let team_data = payload.get("team")?;
    let record_items = team_data.pointer("/record/items")?.as_array()?;
    let overall = record_items.iter().find(|item| text(item, "type") == "total")?;

    let stats = stat_map(overall.get("stats"));
    let record_str = non_empty(overall, "summary").unwrap_or_else(|| "0-0".to_string());
    let (wins, losses, ties) = parse_record(&record_str);

    let summary_of = |kind: &str| {
        record_items.iter().find(|item| text(item, "type") == kind).and_then(|item| non_empty(item, "summary"))
    };
    let home_record = summary_of("home").or_else(|| record_from_stats(&stats, "home", &record_str));
    let away_record = summary_of("road").or_else(|| record_from_stats(&stats, "away", &record_str));

    let streak_count = stat(&stats, "streak").map_or(0, |value| value as i64);
    let (conference_id, division_id) = parse_groups(team_data.get("groups"));
    let standing_group = non_empty(team_data, "standingSummary").and_then(|line| standing_group_name(&line));
    let is_conference =
        team_data.get("groups").and_then(|groups| groups.get("isConference")).and_then(Value::as_bool).unwrap_or(false);
    let (conference, division) = if is_conference { (standing_group, None) } else { (None, standing_group) };

    Some(TeamStats {
        record: record_str,
        wins,
        losses,
        ties,
        home_record,
        away_record,
        streak: format_streak(streak_count),
        streak_count,
        rank: None,
        playoff_seed: stat(&stats, "playoffSeed").map(|value| value as i64).filter(|seed| *seed > 0),
        games_back: stat(&stats, "gamesBehind").filter(|value| *value != 0.0),
        conference: conference.clone(),
        conference_abbrev: conference,
        division,
        conference_id,
        division_id,
        ppg: stat(&stats, "avgPointsFor").filter(|value| *value != 0.0),
        papg: stat(&stats, "avgPointsAgainst").filter(|value| *value != 0.0),
    })
}

/// The ranking an AP-first poll set gives each team, as `{team id: rank}`.
///
/// Polls are read in order, the AP poll first; a team's first rank wins. Seeding
/// polls are not rankings. A poll whose newest entry predates `now_unix` by more
/// than [`RANKING_POLL_MAX_AGE_DAYS`] is the previous season's leftover and is
/// skipped. Only ranks 1 through [`RANKING_MAX`] count.
#[must_use]
pub fn rankings(payload: &Value, now_unix: i64) -> BTreeMap<String, i64> {
    let mut result = BTreeMap::new();
    let Some(list) = payload.get("rankings").and_then(Value::as_array) else {
        return result;
    };
    let mut polls: Vec<&Value> = list.iter().filter(|poll| poll.is_object()).collect();
    polls.sort_by_key(|poll| !text(poll, "type").eq_ignore_ascii_case(RANKING_PRIMARY_POLL_TYPE));
    for poll in polls {
        if text(poll, "type").eq_ignore_ascii_case(RANKING_SEEDING_POLL_TYPE) {
            continue;
        }
        let Some(entries) = poll.get("ranks").and_then(Value::as_array) else {
            continue;
        };
        if poll_is_stale(entries, now_unix) {
            continue;
        }
        for entry in entries.iter().filter(|entry| entry.is_object()) {
            let Some(team_id) = entry.pointer("/team/id").and_then(id_text) else {
                continue;
            };
            let Some(rank) = entry.get("current").and_then(|value| number(Some(value))) else {
                continue;
            };
            if (1..=RANKING_MAX).contains(&rank) {
                result.entry(team_id).or_insert(rank);
            }
        }
    }
    result
}

/// The home and away competitor. A competitor that is not the home side is the
/// away side.
fn sides(competitors: &[Value]) -> Option<(&Value, &Value)> {
    let mut home = None;
    let mut away = None;
    for competitor in competitors {
        if text(competitor, "homeAway") == "home" {
            home = Some(competitor);
        } else {
            away = Some(competitor);
        }
    }
    Some((home?, away?))
}

/// One competitor's team.
fn team(competitor: &Value, league: &str, sport: &str) -> Team {
    let data = competitor.get("team").unwrap_or(competitor);
    let mut team = team_from_data(data, league, sport);
    if team.id.is_empty() {
        team.id = non_empty(competitor, "id").unwrap_or_default();
    }
    team
}

fn team_from_data(data: &Value, league: &str, sport: &str) -> Team {
    Team {
        id: non_empty(data, "id").unwrap_or_default(),
        provider: PROVIDER.to_string(),
        name: text(data, "displayName"),
        // The summary endpoint omits `shortDisplayName`; `name` holds the short form there.
        short_name: non_empty(data, "shortDisplayName").or_else(|| non_empty(data, "name")).unwrap_or_default(),
        abbreviation: text(data, "abbreviation"),
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: logo(data),
        color: non_empty(data, "color"),
        location: non_empty(data, "location"),
        ..Team::default()
    }
}

/// The team logo: `logo` on the scoreboard, else the `logos` list of the API.
fn logo(data: &Value) -> Option<String> {
    if let Some(logo) = non_empty(data, "logo") {
        return Some(logo);
    }
    let logos = data.get("logos")?.as_array()?;
    let default = logos.iter().find(|logo| {
        logo.get("rel")
            .and_then(Value::as_array)
            .is_some_and(|rel| rel.iter().any(|relation| relation.as_str() == Some("default")))
    });
    default.or_else(|| logos.first()).and_then(|logo| non_empty(logo, "href"))
}

/// The teams list of a `/teams` payload: both response shapes ESPN serves.
fn team_list(payload: &Value) -> Option<&Vec<Value>> {
    if let Some(list) = payload.get("teams").and_then(Value::as_array) {
        return Some(list);
    }
    payload.pointer("/sports/0/leagues/0/teams").and_then(Value::as_array)
}

/// The state of an event, from the provider's status block.
pub(super) fn status(status: Option<&Value>) -> Status {
    let Some(status) = status else {
        return Status { state: StatusState::Scheduled, detail: None, period: None, clock: None };
    };
    let type_data = status.get("type");
    let name = type_data.map(|type_data| text(type_data, "name")).unwrap_or_default();
    Status {
        state: state_by_name(&name).unwrap_or_else(|| state_without_name(type_data, status)),
        detail: type_data.and_then(|type_data| non_empty(type_data, "description")),
        period: number(status.get("period")),
        clock: non_empty(status, "displayClock"),
    }
}

/// ESPN's `STATUS_*` names, normalized.
fn state_by_name(name: &str) -> Option<StatusState> {
    match name {
        // A delayed game has not started: it stays scheduled.
        "STATUS_SCHEDULED" | "STATUS_DELAYED" => Some(StatusState::Scheduled),
        "STATUS_IN_PROGRESS" | "STATUS_HALFTIME" | "STATUS_END_PERIOD" => Some(StatusState::Live),
        "STATUS_FINAL"
        | "STATUS_FINAL_OT"
        | "STATUS_FULL_TIME"
        | "STATUS_FULL_TIME_ET"
        | "STATUS_FINAL_PEN"
        | "STATUS_FULL_PEN" => Some(StatusState::Final),
        "STATUS_ABANDONED" | "STATUS_CANCELED" => Some(StatusState::Cancelled),
        "STATUS_POSTPONED" => Some(StatusState::Postponed),
        _ => None,
    }
}

/// The state of a status that carries no `STATUS_*` name: ESPN's own pre/in/post
/// state, with the description deciding the exceptions a state alone gets wrong.
fn state_without_name(type_data: Option<&Value>, status: &Value) -> StatusState {
    let raw_state = type_data.map(|type_data| text(type_data, "state")).unwrap_or_default().to_ascii_lowercase();
    let description = type_data
        .and_then(|type_data| non_empty(type_data, "description").or_else(|| non_empty(type_data, "detail")))
        .unwrap_or_default()
        .to_ascii_lowercase();
    if description.contains("abandon") || description.contains("cancel") {
        return StatusState::Cancelled;
    }
    if description.contains("postpone") {
        return StatusState::Postponed;
    }
    match raw_state.as_str() {
        "post" => StatusState::Final,
        // A match ESPN marks as running whose summary still says when it starts
        // has not begun.
        "in" => {
            let summary = non_empty(status, "summary").unwrap_or_default().to_ascii_lowercase();
            if summary.starts_with("starts at") {
                StatusState::Scheduled
            } else {
                StatusState::Live
            }
        }
        _ => StatusState::Scheduled,
    }
}

/// The venue of a competition. An object with no name and no address is no venue.
pub(super) fn venue(venue: Option<&Value>) -> Option<Venue> {
    let venue = venue?;
    let address = venue.get("address");
    let city = address.and_then(|address| non_empty(address, "city"));
    let state = address.and_then(|address| non_empty(address, "state"));
    let country = address.and_then(|address| non_empty(address, "country"));
    let name = text(venue, "fullName");
    if name.is_empty() && city.is_none() && state.is_none() && country.is_none() {
        return None;
    }
    Some(Venue { name, city, state, country })
}

/// The broadcasts of an event, in the order the provider lists them.
///
/// The scoreboard lists `names` per broadcast with a market; the summary lists
/// `media.shortName`, which carries no market.
pub(super) fn broadcasts(broadcasts: Option<&Value>) -> Vec<Broadcast> {
    let Some(list) = broadcasts.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in list {
        let market = non_empty(entry, "market").map(|market| market.to_ascii_lowercase());
        if let Some(names) = entry.get("names").and_then(Value::as_array) {
            for name in names {
                if let Some(name) = name.as_str().map(str::trim).filter(|name| !name.is_empty()) {
                    found.push(Broadcast { name: name.to_string(), market: market.clone() });
                }
            }
        } else if let Some(name) =
            entry.pointer("/media/shortName").and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty())
        {
            found.push(Broadcast { name: name.to_string(), market });
        }
    }
    found
}

/// The part of the season an event belongs to: the slug first, because it is
/// meaningful in soccer too, then ESPN's numeric type for the US sports.
fn season_type(season: Option<&Value>) -> Option<SeasonType> {
    let season = season?;
    match text(season, "slug").to_ascii_lowercase().as_str() {
        "pre-season" | "preseason" => return Some(SeasonType::Preseason),
        "regular-season" | "regular" | "group-stage" | "league-phase" => return Some(SeasonType::Regular),
        "post-season"
        | "postseason"
        | "play-in-season"
        | "round-of-16"
        | "quarterfinals"
        | "semifinals"
        | "final"
        | "knockout-round-playoffs"
        | "round-of-32" => return Some(SeasonType::Postseason),
        "off-season" | "offseason" => return Some(SeasonType::Offseason),
        _ => {}
    }
    match number(season.get("type"))? {
        1 => Some(SeasonType::Preseason),
        2 => Some(SeasonType::Regular),
        3 => Some(SeasonType::Postseason),
        4 => Some(SeasonType::Offseason),
        _ => None,
    }
}

/// `AWAY @ HOME` from the competitors' abbreviations, as the summary's short name.
fn short_name_of(competition: &Value) -> String {
    let Some(competitors) = competition.get("competitors").and_then(Value::as_array) else {
        return String::new();
    };
    if competitors.len() < 2 {
        return String::new();
    }
    let mut home = None;
    let mut away = None;
    for competitor in competitors {
        let abbreviation = competitor.pointer("/team/abbreviation").and_then(Value::as_str).unwrap_or_default();
        if text(competitor, "homeAway") == "home" {
            home = Some(abbreviation);
        } else {
            away = Some(abbreviation);
        }
    }
    match (home, away) {
        (Some(home), Some(away)) if !home.is_empty() && !away.is_empty() => format!("{away} @ {home}"),
        _ => String::new(),
    }
}

/// A trimmed string field, empty when absent.
pub(super) fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

/// A string field, `None` when absent or blank.
pub(super) fn non_empty(value: &Value, key: &str) -> Option<String> {
    let value = text(value, key);
    (!value.is_empty()).then_some(value)
}

/// A number that ESPN writes as an integer, a float, a numeric string, or an
/// object with a `value` and a `displayValue` (a team-schedule score).
pub(super) fn number(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        return Some(number);
    }
    finite_number(value).map(|number| number as i64)
}

/// A decimal that ESPN writes as a number, a numeric string, or a score object.
pub(super) fn decimal(value: Option<&Value>) -> Option<f64> { finite_number(value?) }

/// A finite number. An object is read through `value`, then `displayValue`, so a
/// score whose `value` is null still reads its text. A non-finite parse (`NaN`,
/// `Infinity`) names no number and is rejected.
fn finite_number(value: &Value) -> Option<f64> {
    if let Some(fields) = value.as_object() {
        return fields
            .get("value")
            .and_then(finite_number)
            .or_else(|| fields.get("displayValue").and_then(finite_number));
    }
    let parsed = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(raw) => raw.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    parsed.is_finite().then_some(parsed)
}

/// The named stats of one record row. A stat without a value carries no number
/// and is skipped instead of failing the team.
fn stat_map(stats: Option<&Value>) -> BTreeMap<String, f64> {
    let mut map = BTreeMap::new();
    let Some(list) = stats.and_then(Value::as_array) else {
        return map;
    };
    for entry in list {
        let Some(name) = entry.get("name").and_then(Value::as_str) else {
            continue;
        };
        let name = name.trim();
        if let Some(value) = entry.get("value").and_then(|value| decimal(Some(value))) {
            map.insert(name.to_string(), value);
        }
    }
    map
}

fn stat(stats: &BTreeMap<String, f64>, name: &str) -> Option<f64> { stats.get(name).copied() }

/// `W-L` or `W-D-L` into wins, losses and ties.
fn parse_record(record: &str) -> (i64, i64, i64) {
    let parts: Vec<i64> =
        record.split('-').map(str::trim).map(str::parse::<i64>).collect::<Result<Vec<_>, _>>().unwrap_or_default();
    match parts.as_slice() {
        [wins, losses] => (*wins, *losses, 0),
        // A three-part record is wins, draws, losses.
        [wins, draws, losses] => (*wins, *losses, *draws),
        _ => (0, 0, 0),
    }
}

/// A side's record summed from the per-side stats, used when the payload has no
/// home or road record row.
fn record_from_stats(stats: &BTreeMap<String, f64>, prefix: &str, overall: &str) -> Option<String> {
    let count = |field: &str| stat(stats, &format!("{prefix}{field}")).map_or(0, |value| value as i64);
    let (wins, losses, ties) = (count("Wins"), count("Losses"), count("Ties"));
    if wins == 0 && losses == 0 && ties == 0 {
        return None;
    }
    let uses_draws = overall.split('-').count() == 3;
    Some(if uses_draws {
        format!("{wins}-{ties}-{losses}")
    } else if ties > 0 {
        format!("{wins}-{losses}-{ties}")
    } else {
        format!("{wins}-{losses}")
    })
}

fn format_streak(count: i64) -> Option<String> {
    match count {
        1.. => Some(format!("W{count}")),
        ..=-1 => Some(format!("L{}", count.unsigned_abs())),
        0 => None,
    }
}

/// `(conference id, division id)` from a team's group structure.
///
/// A college team's group is its conference and the parent the division; for a
/// professional team the group is the division and the parent the conference.
fn parse_groups(groups: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(groups) = groups else {
        return (None, None);
    };
    let key = |value: Option<&Value>| value.and_then(id_text);
    let group_id = key(groups.get("id"));
    let parent_id = key(groups.get("parent").and_then(|parent| parent.get("id")));
    if groups.get("isConference").and_then(Value::as_bool).unwrap_or(false) {
        (group_id, parent_id)
    } else {
        (parent_id, group_id)
    }
}

/// The group a standing line names: `12th in Big Ten` is `Big Ten`.
fn standing_group_name(summary: &str) -> Option<String> {
    let text = summary.trim();
    let rest = ["Tied for ", "Tied ", "T-", "T"].iter().find_map(|prefix| text.strip_prefix(prefix)).unwrap_or(text);
    let digits_end = rest.find(|character: char| !character.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let after_rank = ["st", "nd", "rd", "th"].iter().find_map(|suffix| rest[digits_end..].strip_prefix(suffix))?;
    let group = after_rank.trim_start().strip_prefix("in ")?.trim();
    (!group.is_empty()).then(|| group.to_string())
}

/// A team id written as a string or a number.
pub(super) fn id_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_string());
    }
    number(Some(value)).map(|id| id.to_string())
}

fn poll_date(entry: &Value) -> Option<i64> {
    ["lastUpdated", "date"]
        .iter()
        .find_map(|field| entry.get(*field).and_then(Value::as_str).and_then(time::rfc3339_unix))
}

/// Whether the poll's newest entry predates the staleness cutoff.
fn poll_is_stale(entries: &[Value], now_unix: i64) -> bool {
    let latest = entries.iter().filter_map(poll_date).max();
    latest.is_some_and(|latest| now_unix.saturating_sub(latest) > RANKING_POLL_MAX_AGE_DAYS * 86_400)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono_tz::Tz;
    use serde_json::json;

    const SCOREBOARD_NFL: &str = include_str!("../../../tests/fixtures/espn_scoreboard_nfl.json");
    const SCOREBOARD_SOCCER: &str = include_str!("../../../tests/fixtures/espn_scoreboard_soccer.json");
    const TEAMS_NFL: &str = include_str!("../../../tests/fixtures/espn_teams_nfl.json");
    const SUMMARY_NFL: &str = include_str!("../../../tests/fixtures/espn_summary_nfl.json");
    const UEFA: &str = include_str!("../../../tests/fixtures/espn_uefa_knockouts_2025-26.json");

    fn tz(name: &str) -> Tz { crate::time::resolve_tz(name).expect("the test timezone resolves") }

    fn parsed(source: &str) -> Vec<Event> {
        let payload: Value = serde_json::from_str(source).expect("the fixture is json");
        events(&payload, "nfl", "football", &tz("America/New_York"))
    }

    #[test]
    fn a_scoreboard_event_carries_teams_scores_status_venue_and_broadcasts() {
        let events = parsed(SCOREBOARD_NFL);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.id, "401671789");
        assert_eq!(event.league, "nfl");
        assert_eq!(event.sport, "football");
        assert_eq!(event.name, "Detroit Lions at Kansas City Chiefs");
        assert_eq!(event.short_name, "DET @ KC");
        assert_eq!(event.start_unix, 1_694_132_100, "2023-09-08T00:15Z");
        assert_eq!(event.home.id, "12");
        assert_eq!(event.home.provider, "espn");
        assert_eq!(event.home.name, "Kansas City Chiefs");
        assert_eq!(event.home.short_name, "Chiefs");
        assert_eq!(event.home.abbreviation, "KC");
        assert_eq!(event.home.location.as_deref(), Some("Kansas City"));
        assert_eq!(event.home.color.as_deref(), Some("e31837"));
        assert_eq!(event.home.logo_url.as_deref(), Some("https://a.espncdn.com/i/teamlogos/nfl/500/kc.png"));
        assert_eq!(event.away.id, "8");
        assert_eq!(event.away.name, "Detroit Lions");
        assert_eq!(event.home_score, Some(20));
        assert_eq!(event.away_score, Some(21));
        assert_eq!(event.status.state, StatusState::Final);
        assert_eq!(event.status.detail.as_deref(), Some("Final"));
        assert_eq!(event.status.period, Some(4));
        assert_eq!(event.status.clock.as_deref(), Some("0:00"));
        let venue = event.venue.as_ref().expect("the fixture has a venue");
        assert_eq!(venue.name, "GEHA Field at Arrowhead Stadium");
        assert_eq!(venue.city.as_deref(), Some("Kansas City"));
        assert_eq!(venue.state.as_deref(), Some("MO"));
        assert_eq!(
            event.broadcasts,
            [
                Broadcast { name: "NBC".to_string(), market: Some("national".to_string()) },
                Broadcast { name: "Peacock".to_string(), market: Some("national".to_string()) },
            ]
        );
        assert_eq!(event.season_type, Some(SeasonType::Regular));
        assert!(!event.neutral_site);
        assert!(!event.time_tbd);
        assert_eq!(event.end_unix(), event.start_unix + 3 * 3600 + 1800, "football runs 3.5 h");
    }

    #[test]
    fn a_soccer_scoreboard_keeps_the_away_side_and_the_per_market_broadcasts() {
        let payload: Value = serde_json::from_str(SCOREBOARD_SOCCER).expect("the fixture is json");
        let events = events(&payload, "eng.1", "soccer", &tz("Europe/London"));
        assert_eq!(events.len(), 2);

        let live = &events[0];
        assert_eq!(live.id, "704572");
        assert_eq!(live.start_unix, 1_795_962_000, "2026-11-29T14:20Z");
        assert_eq!(live.home.name, "Arsenal");
        assert_eq!(live.away.name, "Chelsea");
        assert_eq!(live.home_score, Some(1));
        assert_eq!(live.away_score, Some(1));
        assert_eq!(live.status.state, StatusState::Live);
        assert_eq!(live.status.detail.as_deref(), Some("45'+2'"));
        assert_eq!(live.status.clock.as_deref(), Some("45'+2'"));
        assert_eq!(
            live.broadcasts,
            [
                Broadcast { name: "Sky Sports Premier League".to_string(), market: Some("home".to_string()) },
                Broadcast { name: "NBC Sports".to_string(), market: Some("away".to_string()) },
            ]
        );
        assert_eq!(live.season_type, Some(SeasonType::Regular));
        assert_eq!(live.venue.as_ref().map(|venue| venue.name.as_str()), Some("Emirates Stadium"));

        let postponed = &events[1];
        assert_eq!(postponed.id, "704573");
        assert_eq!(postponed.status.state, StatusState::Postponed);
        assert_eq!(postponed.status.detail.as_deref(), Some("Postponed"));
        assert_eq!(postponed.home_score, None);
        assert_eq!(postponed.venue, None, "no venue block in the fixture");
        assert!(postponed.neutral_site);
    }

    #[test]
    fn an_unannounced_start_time_is_anchored_to_the_local_day() {
        let payload = json!({
            "events": [{
                "id": "401858490",
                "name": "Penn State Nittany Lions at Michigan Wolverines",
                "shortName": "PSU @ MICH",
                "date": "2026-10-17T04:00Z",
                "competitions": [{
                    "date": "2026-10-17T04:00Z",
                    "timeValid": false,
                    "competitors": [
                        {"homeAway": "home", "team": {"id": "130", "displayName": "Michigan Wolverines", "abbreviation": "MICH"}},
                        {"homeAway": "away", "team": {"id": "213", "displayName": "Penn State Nittany Lions", "abbreviation": "PSU"}},
                    ],
                    "status": {"type": {"name": "STATUS_SCHEDULED", "state": "pre", "shortDetail": "TBD"}},
                }],
            }],
        });
        let by_utc = events(&payload, "college-football", "football", &tz("UTC"));
        assert!(by_utc[0].time_tbd);
        assert_eq!(by_utc[0].start_unix, 1_792_195_200, "midnight UTC on 2026-10-17");
        let by_berlin = events(&payload, "college-football", "football", &tz("Europe/Berlin"));
        assert_eq!(by_berlin[0].start_unix, 1_792_188_000, "midnight Berlin, two hours earlier");

        let scheduled = json!({
            "events": [{
                "id": "1", "date": "2026-10-17T04:00Z",
                "competitions": [{
                    "timeValid": true,
                    "competitors": [
                        {"homeAway": "home", "team": {"id": "1"}},
                        {"homeAway": "away", "team": {"id": "2"}},
                    ],
                }],
            }],
        });
        let events = events(&scheduled, "college-football", "football", &tz("UTC"));
        assert!(!events[0].time_tbd);
        assert_eq!(events[0].start_unix, 1_792_209_600, "an announced time stands");
    }

    #[test]
    fn a_status_without_a_name_is_read_from_its_state_and_description() {
        let payload = json!({
            "events": [
                {"id": "a", "date": "2026-11-29T10:00Z", "competitions": [{"status": {"type": {"state": "in", "description": "Stumps"}}, "competitors": [
                    {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
                {"id": "b", "date": "2026-11-29T10:00Z", "competitions": [{"status": {"type": {"state": "in"}, "summary": "Starts at 10:00 local time"}, "competitors": [
                    {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
                {"id": "c", "date": "2026-11-29T10:00Z", "competitions": [{"status": {"type": {"state": "post", "description": "No result"}}, "competitors": [
                    {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
                {"id": "d", "date": "2026-11-29T10:00Z", "competitions": [{"status": {"type": {"state": "pre", "description": "Abandoned"}}, "competitors": [
                    {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
            ],
        });
        let events = events(&payload, "cricket", "cricket", &tz("UTC"));
        let states: Vec<StatusState> = events.iter().map(|event| event.status.state).collect();
        assert_eq!(states, [StatusState::Live, StatusState::Scheduled, StatusState::Final, StatusState::Cancelled]);
    }

    #[test]
    fn a_payload_without_events_or_with_incomplete_competitions_yields_nothing() {
        assert!(events(&json!({}), "nfl", "football", &tz("UTC")).is_empty());
        assert!(events(&json!({"events": []}), "nfl", "football", &tz("UTC")).is_empty());
        assert!(events(&json!({"events": "nope"}), "nfl", "football", &tz("UTC")).is_empty());
        let incomplete = json!({"events": [
            {"id": "", "date": "2026-11-29T10:00Z", "competitions": []},
            {"id": "no-competitions", "date": "2026-11-29T10:00Z"},
            {"id": "one-side", "date": "2026-11-29T10:00Z", "competitions": [{"competitors": [
                {"homeAway": "home", "team": {"id": "1"}}]}]},
            {"id": "no-home", "date": "2026-11-29T10:00Z", "competitions": [{"competitors": [
                {"homeAway": "away", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
            {"id": "no-date", "competitions": [{"competitors": [
                {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
            {"id": "bad-date", "date": "tomorrow", "competitions": [{"competitors": [
                {"homeAway": "home", "team": {"id": "1"}}, {"homeAway": "away", "team": {"id": "2"}}]}]},
        ]});
        assert!(events(&incomplete, "nfl", "football", &tz("UTC")).is_empty());
    }

    #[test]
    fn a_duplicate_event_id_is_kept_once() {
        let payload: Value = serde_json::from_str(SCOREBOARD_NFL).expect("the fixture is json");
        let mut events_list = payload["events"].as_array().expect("the fixture has events").clone();
        events_list.push(events_list[0].clone());
        let merged = json!({"events": events_list});
        assert_eq!(events(&merged, "nfl", "football", &tz("UTC")).len(), 1);
    }

    #[test]
    fn the_uefa_fixture_parses_as_a_postseason_soccer_event() {
        let fixture: Value = serde_json::from_str(UEFA).expect("the fixture is json");
        let event = event(&fixture["r16_leg1"]["event"], "uefa.champions", "soccer", &tz("Europe/London"))
            .expect("the leg is a complete event");
        assert_eq!(event.id, "401862667");
        assert_eq!(event.start_unix, 1_773_164_700, "2026-03-10T17:45Z");
        assert_eq!(event.home.name, "Galatasaray");
        assert_eq!(event.away.name, "Liverpool");
        assert_eq!(event.home_score, Some(1));
        assert_eq!(event.away_score, Some(0));
        assert_eq!(event.status.state, StatusState::Final);
        assert_eq!(event.status.detail.as_deref(), Some("Full Time"));
        assert_eq!(event.status.period, Some(2));
        assert_eq!(event.status.clock.as_deref(), Some("90'+6'"));
        assert_eq!(event.season_type, Some(SeasonType::Postseason), "the slug is round-of-16");
        assert!(event.broadcasts.is_empty());
        assert_eq!(event.venue, None);
    }

    #[test]
    fn the_teams_payload_parses_both_response_shapes() {
        let payload: Value = serde_json::from_str(TEAMS_NFL).expect("the fixture is json");
        let parsed = teams(&payload, "nfl", "football");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, "12");
        assert_eq!(parsed[0].name, "Kansas City Chiefs");
        assert_eq!(parsed[0].short_name, "Chiefs");
        assert_eq!(parsed[0].abbreviation, "KC");
        assert_eq!(parsed[0].provider, "espn");
        assert_eq!(parsed[0].league, "nfl");
        assert_eq!(parsed[0].sport, "football");
        assert_eq!(parsed[0].logo_url.as_deref(), Some("https://a.espncdn.com/i/teamlogos/nfl/500/kc.png"));
        assert_eq!(parsed[1].id, "8");
        assert_eq!(parsed[1].name, "Detroit Lions");

        let nested = json!({"sports": [{"name": "Football", "leagues": [{"teams": [
            {"team": {"id": "1", "displayName": "A", "shortDisplayName": "A", "logos": [
                {"rel": ["full", "default"], "href": "https://logo/default.png"},
                {"href": "https://logo/other.png"}]}}]}]}]});
        let parsed = teams(&nested, "nfl", "football");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "1");
        assert_eq!(parsed[0].logo_url.as_deref(), Some("https://logo/default.png"));
        assert!(teams(&json!({}), "nfl", "football").is_empty());
        assert!(
            teams(&json!({"teams": [{"team": {"abbreviation": "XX"}}]}), "nfl", "football").is_empty(),
            "an entry without an id is skipped"
        );
    }

    #[test]
    fn the_summary_payload_is_reshaped_into_the_scoreboard_shape() {
        let payload: Value = serde_json::from_str(SUMMARY_NFL).expect("the fixture is json");
        let event =
            summary_event(&payload, "nfl", "football", "401671789", &tz("UTC")).expect("the summary holds an event");
        assert_eq!(event.id, "401671789");
        assert_eq!(event.short_name, "DET @ KC");
        assert_eq!(event.home.name, "Kansas City Chiefs");
        assert_eq!(event.away.name, "Detroit Lions");
        assert_eq!(event.status.state, StatusState::Final);
        assert_eq!(event.venue.as_ref().map(|venue| venue.name.as_str()), Some("GEHA Field at Arrowhead Stadium"));
        assert_eq!(event.venue.as_ref().and_then(|venue| venue.city.as_deref()), Some("Kansas City"));
        assert_eq!(event.broadcasts, [Broadcast { name: "NBC".to_string(), market: None }]);
        assert_eq!(summary_event(&json!({"header": {}}), "nfl", "football", "1", &tz("UTC")), None);
        assert_eq!(summary_event(&json!({}), "nfl", "football", "1", &tz("UTC")), None);
    }

    #[test]
    fn the_sport_of_a_league_decides_the_event_length() {
        let payload: Value = serde_json::from_str(SCOREBOARD_SOCCER).expect("the fixture is json");
        let events = events(&payload, "eng.1", "soccer", &tz("UTC"));
        assert_eq!(events[0].end_unix(), events[0].start_unix + 2 * 3600 + 1800, "soccer runs 2.5 h");
    }

    const TEAM_STATS_NCAAF: &str = include_str!("../../../tests/fixtures/espn_team_stats_ncaaf.json");
    const RANKINGS_NCAAF: &str = include_str!("../../../tests/fixtures/espn_rankings_ncaaf.json");
    /// 2026-11-30T00:00Z.
    const NOW: i64 = 1_796_006_400;

    fn stats_payload(source: &str) -> Value { serde_json::from_str(source).expect("the fixture is json") }

    #[test]
    fn a_team_payload_yields_its_record_streak_and_scoring_averages() {
        let stats = team_stats(&stats_payload(TEAM_STATS_NCAAF)).expect("the fixture carries an overall record");
        assert_eq!(stats.record, "5-2");
        assert_eq!((stats.wins, stats.losses, stats.ties), (5, 2, 0));
        assert_eq!(stats.streak.as_deref(), Some("W4"));
        assert_eq!(stats.streak_count, 4);
        assert!((stats.ppg.unwrap_or_default() - 27.285_715).abs() < 0.01, "{:?}", stats.ppg);
        assert!((stats.papg.unwrap_or_default() - 22.714_285).abs() < 0.01, "{:?}", stats.papg);
        assert_eq!(stats.playoff_seed, Some(1));
        assert_eq!(stats.games_back, None, "zero games back names nothing");
        assert_eq!(stats.conference.as_deref(), Some("CUSA"));
        assert_eq!(stats.conference_abbrev.as_deref(), Some("CUSA"));
        assert_eq!(stats.conference_id.as_deref(), Some("12"));
        assert_eq!(stats.division_id.as_deref(), Some("80"));
        assert_eq!(stats.division, None, "the standing line names the college conference");
        assert_eq!(stats.rank, None, "the team payload carries no poll rank");
        assert_eq!(stats.home_record, None, "the fixture carries no per-side stats");
    }

    #[test]
    fn a_stat_without_a_value_is_skipped_and_the_rest_parse() {
        let payload = stats_payload(TEAM_STATS_NCAAF);
        let stats = team_stats(&payload).expect("the bare stat does not sink the team");
        assert_eq!(stats.record, "5-2");

        let mut null_value = stats_payload(TEAM_STATS_NCAAF);
        if let Some(stats_list) = null_value.pointer_mut("/team/record/items/0/stats") {
            if let Some(list) = stats_list.as_array_mut() {
                list.push(json!({"name": "wins", "value": null}));
            }
        }
        assert_eq!(team_stats(&null_value).map(|stats| stats.record), Some("5-2".to_string()));
    }

    #[test]
    fn a_home_and_road_record_row_is_read_directly() {
        let payload = json!({"team": {
            "record": {"items": [
                {"type": "total", "summary": "10-7", "stats": [
                    {"name": "streak", "value": -2.0},
                    {"name": "gamesBehind", "value": 1.5}
                ]},
                {"type": "home", "summary": "6-3"},
                {"type": "road", "summary": "4-4"}
            ]},
            "standingSummary": "3rd in NFC North",
            "groups": {"id": "10", "isConference": false, "parent": {"id": "7"}}
        }});
        let stats = team_stats(&payload).expect("the payload carries a record");
        assert_eq!(stats.record, "10-7");
        assert_eq!(stats.home_record.as_deref(), Some("6-3"));
        assert_eq!(stats.away_record.as_deref(), Some("4-4"));
        assert_eq!(stats.streak.as_deref(), Some("L2"));
        assert_eq!(stats.streak_count, -2);
        assert_eq!(stats.games_back, Some(1.5));
        assert_eq!(stats.division.as_deref(), Some("NFC North"));
        assert_eq!(stats.conference, None);
        assert_eq!(stats.conference_id.as_deref(), Some("7"));
        assert_eq!(stats.division_id.as_deref(), Some("10"));
    }

    #[test]
    fn a_missing_overall_record_has_no_statistics() {
        let payload = json!({"team": {"record": {"items": [
            {"type": "home", "summary": "1-0"}
        ]}}});
        assert_eq!(team_stats(&payload), None);
        assert_eq!(team_stats(&json!({"team": {}})), None);
        assert_eq!(team_stats(&json!({})), None);
    }

    #[test]
    fn a_three_part_record_is_wins_draws_losses() {
        assert_eq!(parse_record("8-3-1"), (8, 1, 3));
        assert_eq!(parse_record("10-2"), (10, 2, 0));
        assert_eq!(parse_record("x-y"), (0, 0, 0));
        assert_eq!(parse_record("9-4-1-0"), (0, 0, 0));
        assert_eq!(format_streak(3).as_deref(), Some("W3"));
        assert_eq!(format_streak(-2).as_deref(), Some("L2"));
        assert_eq!(format_streak(0), None);
    }

    #[test]
    fn a_side_record_is_built_from_the_per_side_stats() {
        let payload = json!({"team": {"record": {"items": [
            {"type": "total", "summary": "9-4-1", "stats": [
                {"name": "homeWins", "value": 5.0},
                {"name": "homeLosses", "value": 1.0},
                {"name": "homeTies", "value": 1.0},
                {"name": "awayWins", "value": 4.0},
                {"name": "awayLosses", "value": 3.0}
            ]}
        ]}}});
        let stats = team_stats(&payload).expect("the payload carries a record");
        assert_eq!(stats.record, "9-4-1", "a draw record keeps its order");
        assert_eq!(stats.home_record.as_deref(), Some("5-1-1"));
        assert_eq!(stats.away_record.as_deref(), Some("4-0-3"), "the draw record keeps its order");
    }

    #[test]
    fn a_college_group_is_the_conference_and_a_pro_group_the_division() {
        let college = json!({"id": "5", "parent": {"id": "80"}, "isConference": true});
        assert_eq!(parse_groups(Some(&college)), (Some("5".to_string()), Some("80".to_string())));
        let pro = json!({"id": "10", "parent": {"id": "7"}, "isConference": false});
        assert_eq!(parse_groups(Some(&pro)), (Some("7".to_string()), Some("10".to_string())));
        assert_eq!(parse_groups(None), (None, None));
        assert_eq!(parse_groups(Some(&json!({}))), (None, None));
    }

    #[test]
    fn a_standing_line_names_the_teams_own_group() {
        for (summary, expected) in [
            ("12th in Big Ten", Some("Big Ten")),
            ("3rd in NFC North", Some("NFC North")),
            ("1st in Central Division", Some("Central Division")),
            ("T-2nd in SEC", Some("SEC")),
            ("Tied for 4th in ACC", Some("ACC")),
            ("", None),
            ("Eliminated", None),
        ] {
            assert_eq!(standing_group_name(summary).as_deref(), expected, "{summary}");
        }
    }

    #[test]
    fn the_ap_poll_wins_over_the_coaches_poll_whatever_the_order() {
        let ranks = rankings(&stats_payload(RANKINGS_NCAAF), NOW);
        assert_eq!(ranks, BTreeMap::from([("194".to_string(), 1), ("61".to_string(), 3)]));
    }

    #[test]
    fn a_secondary_poll_fills_teams_the_ap_poll_never_covers() {
        let payload = json!({"rankings": [
            {"type": "ap", "ranks": [{"current": 1, "team": {"id": "194"}, "lastUpdated": "2026-11-24T08:00Z"}]},
            {"type": "fcs", "ranks": [{"current": 1, "team": {"id": "147"}, "lastUpdated": "2026-11-24T08:00Z"}]}
        ]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::from([("194".to_string(), 1), ("147".to_string(), 1)]));
    }

    #[test]
    fn tournament_seedings_are_not_ranks() {
        let payload = json!({"rankings": [
            {"type": "tournament", "ranks": [{"current": 1, "team": {"id": "41"}, "lastUpdated": "2026-11-24T08:00Z"}]},
            {"type": "USCHOMENSPOLL", "ranks": [{"current": 2, "team": {"id": "77"}, "lastUpdated": "2026-11-24T08:00Z"}]}
        ]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::from([("77".to_string(), 2)]));
    }

    #[test]
    fn an_offseason_poll_is_skipped() {
        let payload = json!({"rankings": [
            {"type": "ap", "ranks": [{"current": 1, "team": {"id": "194"}, "lastUpdated": "2026-06-01T08:00Z"}]}
        ]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::new());
    }

    #[test]
    fn ranks_outside_the_top_25_are_dropped() {
        let payload = json!({"rankings": [{"type": "ap", "ranks": [
            {"current": 26, "team": {"id": "194"}, "lastUpdated": "2026-11-24T08:00Z"},
            {"current": 0, "team": {"id": "61"}, "lastUpdated": "2026-11-24T08:00Z"},
            {"current": 25, "team": {"id": "2"}, "lastUpdated": "2026-11-24T08:00Z"}
        ]}]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::from([("2".to_string(), 25)]));
    }

    #[test]
    fn a_malformed_entry_does_not_sink_the_poll() {
        let payload = json!({"rankings": [
            "not-a-poll",
            {"type": "ap", "ranks": [
                {"current": "NR", "team": {"id": "1"}},
                {"current": 2, "team": {}},
                {"current": 3, "team": {"id": "61"}},
                null
            ]}
        ]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::from([("61".to_string(), 3)]));
    }

    #[test]
    fn a_missing_or_error_payload_has_no_ranks() {
        for payload in [json!({}), json!({"rankings": null}), json!({"code": 404, "message": "no"})] {
            assert_eq!(rankings(&payload, NOW), BTreeMap::new(), "{payload}");
        }
    }

    #[test]
    fn a_poll_entry_can_date_itself_with_the_date_field() {
        let payload = json!({"rankings": [{"type": "ap", "ranks": [
            {"current": 5, "team": {"id": "9"}, "date": "2026-11-20T00:00:00Z"}
        ]}]});
        assert_eq!(rankings(&payload, NOW), BTreeMap::from([("9".to_string(), 5)]));
    }

    #[test]
    fn object_scores_and_non_finite_numbers_are_handled() {
        assert_eq!(number(Some(&json!({"value": 27.0, "displayValue": "27"}))), Some(27));
        assert_eq!(number(Some(&json!({"displayValue": "14"}))), Some(14));
        assert_eq!(number(Some(&json!({"value": null, "displayValue": "9"}))), Some(9));
        assert_eq!(number(Some(&json!({"value": 0.0, "displayValue": "0"}))), Some(0));
        assert_eq!(decimal(Some(&json!({"value": 27.5, "displayValue": "27.5"}))), Some(27.5));
        assert_eq!(decimal(Some(&json!({"displayValue": "3.25"}))), Some(3.25));

        for bad in [json!("NaN"), json!("inf"), json!("-inf"), json!("Infinity"), json!("-Infinity")] {
            assert_eq!(number(Some(&bad)), None, "number must reject {bad}");
            assert_eq!(decimal(Some(&bad)), None, "decimal must reject {bad}");
        }
        assert_eq!(number(Some(&json!({"value": "NaN", "displayValue": "12"}))), Some(12));
        assert_eq!(decimal(Some(&json!({"value": "Infinity", "displayValue": "4.5"}))), Some(4.5));

        let payload = json!({
            "events": [{
                "id": "401700999",
                "date": "2026-11-22T18:00Z",
                "name": "Detroit Lions at Kansas City Chiefs",
                "shortName": "DET @ KC",
                "competitions": [{
                    "competitors": [
                        {"homeAway": "home", "score": {"value": 27.0, "displayValue": "27"}, "team": {"id": "12", "displayName": "Kansas City Chiefs"}},
                        {"homeAway": "away", "score": {"value": 24.0, "displayValue": "24"}, "team": {"id": "8", "displayName": "Detroit Lions"}},
                    ]
                }]
            }]
        });
        let parsed = events(&payload, "nfl", "football", &tz("UTC"));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].home_score, Some(27));
        assert_eq!(parsed[0].away_score, Some(24));
    }
}
