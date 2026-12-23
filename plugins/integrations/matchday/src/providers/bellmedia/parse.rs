//! Parsing of Bell Media competitor, calendar and schedule payloads.

use crate::{
    model::{Broadcast, Event, SeasonType, Status, StatusState, Team, Venue},
    providers::{
        bellmedia::{client::logo_url, PROVIDER},
        id_text, non_empty, text,
    },
    time,
};
use chrono::NaiveDate;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet};

/// The schedule groupings of a calendar payload that overlap `start..=end`,
/// with the calendar season. Weekly groups win; only a calendar without
/// weekly groups falls back to the monthly display dates, which the schedule
/// endpoint also accepts as groupings for the daily leagues.
#[must_use]
pub fn calendar_groups(payload: &Value, start: NaiveDate, end: NaiveDate) -> (Option<i64>, Vec<String>) {
    let season = parse_i64(payload.get("season"));
    let start_text = start.format("%Y-%m-%d").to_string();
    let end_text = end.format("%Y-%m-%d").to_string();
    let weekly = payload.get("weeklyCalendar").and_then(Value::as_object);
    let mut groups = BTreeSet::new();
    if let Some(weekly) = weekly.filter(|groups| !groups.is_empty()) {
        for (grouping, group) in weekly {
            if text(group, "startDate") <= end_text && text(group, "endDate") >= start_text {
                groups.insert(grouping.clone());
            }
        }
    } else if let Some(monthly) = payload.get("monthlyCalendar").and_then(Value::as_object) {
        for month in monthly.values() {
            if let Some(dates) = month.get("calendarDates").and_then(Value::as_array) {
                for date in dates.iter().filter_map(Value::as_str) {
                    if start_text.as_str() <= date && date <= end_text.as_str() {
                        groups.insert(date.to_string());
                    }
                }
            }
        }
    }
    (season, groups.into_iter().collect())
}

/// Every event of one schedule payload, in payload order and deduplicated by
/// event id. The payload groups its rows by their display label.
#[must_use]
pub fn events(
    payload: &Value,
    league: &str,
    sport: &str,
    provider_league_id: &str,
    teams_by_id: &HashMap<String, Team>,
) -> Vec<Event> {
    let Some(groups) = payload.as_object() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for rows in groups.values().filter_map(Value::as_array) {
        for entry in rows {
            let Some(event) = event(entry, league, sport, provider_league_id, teams_by_id) else {
                continue;
            };
            if seen.insert(event.id.clone()) {
                out.push(event);
            }
        }
    }
    out
}

/// One schedule row, or `None` when required fields are absent or broken.
#[must_use]
pub fn event(
    payload: &Value,
    league: &str,
    sport: &str,
    provider_league_id: &str,
    teams_by_id: &HashMap<String, Team>,
) -> Option<Event> {
    let raw_id = payload.get("eventId").and_then(id_text)?;
    let id = format!("bellmedia-{raw_id}");
    crate::providers::validate_path_id(&id).ok()?;
    let inner = payload.get("event").filter(|value| value.is_object())?;
    if inner.as_object().is_some_and(|map| map.is_empty()) || truthy(inner.get("noTimeSet")) {
        return None;
    }
    let start_unix = time::rfc3339_unix(&text(inner, "dateGMT"))?;
    let away = event_team(inner.get("top"), league, sport, provider_league_id, teams_by_id)?;
    let home = event_team(inner.get("bottom"), league, sport, provider_league_id, teams_by_id)?;
    let status = parse_status(inner);
    let (home_score, away_score) = if status.state == StatusState::Scheduled {
        (None, None)
    } else {
        (parse_score(inner.get("bottom")), parse_score(inner.get("top")))
    };
    let venue_name = text(inner, "venue");
    let venue = (!venue_name.is_empty()).then_some(Venue { name: venue_name, ..Venue::default() });

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: format!("{} at {}", away.name, home.name),
        short_name: format!("{} at {}", away.abbreviation, home.abbreviation),
        start_unix,
        home,
        away,
        status,
        venue,
        broadcasts: parse_broadcasts(inner),
        home_score,
        away_score,
        season_type: parse_season_type(payload, inner, league),
        ..Event::default()
    })
}

/// Every competitor of a `competitor/{sport}/{league}` payload, deduplicated
/// by team id.
#[must_use]
pub fn teams(payload: &Value, league: &str, sport: &str, provider_league_id: &str) -> Vec<Team> {
    let Some(list) = payload.as_array() else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter()
        .filter_map(|entry| team(entry, league, sport, provider_league_id))
        .filter(|tm| seen.insert(tm.id.clone()))
        .collect()
}

/// The competitor payload as a lookup by team id, for [`events`].
#[must_use]
pub fn teams_by_id(payload: &Value, league: &str, sport: &str, provider_league_id: &str) -> HashMap<String, Team> {
    teams(payload, league, sport, provider_league_id).into_iter().map(|tm| (tm.id.clone(), tm)).collect()
}

fn team(data: &Value, league: &str, sport: &str, provider_league_id: &str) -> Option<Team> {
    if !data.is_object() {
        return None;
    }
    let id = data.get("competitorId").and_then(id_text)?;
    crate::providers::validate_path_id(&id).ok()?;
    let name = non_empty(data, "name")?;
    let abbreviation = {
        let given = text(data, "shortName");
        if given.is_empty() {
            abbrev_of(&name)
        } else {
            given
        }
    };
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name: name.clone(),
        short_name: non_empty(data, "club").unwrap_or(name),
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: logo_of(data, provider_league_id),
        color: non_empty(data, "primaryColor"),
        ..Team::default()
    })
}

fn event_team(
    data: Option<&Value>,
    league: &str,
    sport: &str,
    provider_league_id: &str,
    teams_by_id: &HashMap<String, Team>,
) -> Option<Team> {
    let data = data.filter(|value| value.is_object())?;
    let known = data.get("competitorId").and_then(id_text).and_then(|id| teams_by_id.get(&id).cloned());
    if let Some(tm) = known {
        return Some(tm);
    }
    let location = text(data, "location");
    let nickname = text(data, "name");
    let name = match (location.is_empty(), nickname.is_empty()) {
        (false, false) => format!("{location} {nickname}"),
        (false, true) => location,
        (true, false) => nickname.clone(),
        (true, true) => return None,
    };
    let seo = text(data, "seoIdentifier");
    let logo = (!seo.is_empty()).then(|| logo_url(provider_league_id, &seo));
    // Home and away feeds are told apart by the team id, so it is never empty.
    let id = data.get("competitorId").and_then(id_text).unwrap_or_else(|| {
        if seo.is_empty() {
            name.to_lowercase()
        } else {
            seo
        }
    });
    Some(Team {
        id,
        provider: PROVIDER.to_string(),
        name: name.clone(),
        short_name: if nickname.is_empty() { name.clone() } else { nickname },
        abbreviation: {
            let given = text(data, "shortName");
            if given.is_empty() {
                abbrev_of(&name)
            } else {
                given
            }
        },
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: logo,
        color: non_empty(data, "primaryColor"),
        ..Team::default()
    })
}

fn logo_of(data: &Value, provider_league_id: &str) -> Option<String> {
    let seo = text(data, "seoIdentifier");
    (!seo.is_empty()).then(|| logo_url(provider_league_id, &seo))
}

fn abbrev_of(name: &str) -> String { name.chars().take(3).flat_map(char::to_uppercase).collect() }

/// Whether a JSON value counts as set: `true`, a non-zero number or a
/// non-empty string.
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|found| found != 0.0),
        Some(Value::String(text)) => !text.trim().is_empty(),
        _ => false,
    }
}

/// The sport status. A called-off game reads postponed or cancelled before
/// anything else, so it never reads as final.
fn parse_status(inner: &Value) -> Status {
    let raw = text(inner, "status").to_ascii_lowercase();
    let detail = non_empty(inner, "formattedTime");
    if raw.contains("postpon") {
        return Status { state: StatusState::Postponed, detail, ..Status::default() };
    }
    if raw.contains("cancel") {
        return Status { state: StatusState::Cancelled, detail, ..Status::default() };
    }
    if raw.contains("final") {
        return Status {
            state: StatusState::Final,
            detail: Some(detail.unwrap_or_else(|| "Final".to_string())),
            ..Status::default()
        };
    }
    if ["in-progress", "in progress", "live"].contains(&raw.as_str()) {
        return Status { state: StatusState::Live, detail, ..Status::default() };
    }
    Status { state: StatusState::Scheduled, detail, ..Status::default() }
}

/// The season part of a schedule row. The CFL scoreboard labels its playoff
/// games regular, so a playoff round title corrects the type for that league.
fn parse_season_type(row: &Value, inner: &Value, league: &str) -> Option<SeasonType> {
    let mut season_type = match parse_i64(row.get("seasonTypeId")) {
        Some(0) => Some(SeasonType::Preseason),
        Some(1) => Some(SeasonType::Regular),
        Some(2) => Some(SeasonType::Postseason),
        _ => None,
    };
    if league.eq_ignore_ascii_case("cfl") {
        let title = text(inner, "title").to_ascii_lowercase().replace('-', " ");
        let markers =
            ["semi final", "semifinal", "eastern final", "western final", "east final", "west final", "grey cup"];
        if markers.iter().any(|marker| title.contains(marker)) {
            season_type = Some(SeasonType::Postseason);
        }
    }
    season_type
}

fn parse_broadcasts(inner: &Value) -> Vec<Broadcast> {
    let mut out: Vec<Broadcast> = Vec::new();
    let mut push = |name: String| {
        if !out.iter().any(|known| known.name == name) {
            out.push(Broadcast { name, market: None });
        }
    };
    if let Some(name) = non_empty(inner, "broadcast") {
        push(name);
    }
    if let Some(stations) = inner.get("broadcastStations").and_then(Value::as_array) {
        for station in stations {
            if let Some(name) = non_empty(station, "callLetters").or_else(|| non_empty(station, "name")) {
                push(name);
            }
        }
    }
    out
}

fn parse_score(team: Option<&Value>) -> Option<i64> {
    let team = team?;
    if !team.is_object() {
        return None;
    }
    parse_i64(team.get("score"))
}

fn parse_i64(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    if let Some(found) = value.as_i64() {
        return Some(found);
    }
    if let Some(found) = value.as_u64() {
        return i64::try_from(found).ok();
    }
    value.as_str().and_then(|text| text.trim().parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPETITORS: &str = include_str!("../../../tests/fixtures/bellmedia_competitors.json");
    const CALENDAR: &str = include_str!("../../../tests/fixtures/bellmedia_calendar.json");
    const SCHEDULE: &str = include_str!("../../../tests/fixtures/bellmedia_schedule.json");

    fn team_map() -> HashMap<String, Team> {
        teams_by_id(&serde_json::from_str(COMPETITORS).expect("fixture parses"), "cfl", "football", "cfl")
    }

    fn day(year: i32, month: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(year, month, day).expect("valid date")
    }

    #[test]
    fn schedule_fixture_parses_final_live_postponed_and_cancelled_games() {
        let payload: Value = serde_json::from_str(SCHEDULE).expect("fixture parses");
        let parsed = events(&payload, "cfl", "football", "cfl", &team_map());
        assert_eq!(parsed.len(), 4, "the no-time and broken-date rows are skipped");

        let final_game = &parsed[0];
        assert_eq!(final_game.id, "bellmedia-13419712");
        assert_eq!(final_game.league, "cfl");
        assert_eq!(final_game.sport, "football");
        // dateGMT carries no offset and reads as UTC.
        assert_eq!(final_game.start_unix, time::rfc3339_unix("2026-08-14T01:00:00Z").unwrap());
        assert_eq!(final_game.status.state, StatusState::Final);
        assert_eq!(final_game.status.detail.as_deref(), Some("Final"));
        assert_eq!(final_game.home_score, Some(26));
        assert_eq!(final_game.away_score, Some(30));
        assert_eq!(final_game.season_type, Some(SeasonType::Regular));
        assert_eq!(final_game.name, "BC Lions at Calgary Stampeders");
        assert_eq!(final_game.short_name, "BC at CGY");
        assert_eq!(final_game.home.provider, "bellmedia");
        assert_eq!(final_game.home.short_name, "Stampeders");
        assert_eq!(final_game.home.color.as_deref(), Some("E51937"));
        assert_eq!(
            final_game.home.logo_url.as_deref(),
            Some("https://widgets.sports.bellmedia.ca/img/cfl/calgary-stampeders.webp")
        );
        assert_eq!(final_game.venue, Some(Venue { name: "McMahon Stadium".to_string(), ..Venue::default() }));
        assert_eq!(
            final_game.broadcasts,
            [Broadcast { name: "TSN".to_string(), market: None }, Broadcast { name: "TSN1".to_string(), market: None },],
            "the broadcast station duplicate is dropped"
        );

        let live = &parsed[1];
        assert_eq!(live.status.state, StatusState::Live);
        assert_eq!(live.status.detail.as_deref(), Some("3rd 05:12"));
        assert_eq!(live.home_score, Some(20));
        assert_eq!(live.away_score, Some(17));
        assert_eq!(live.away.logo_url, None, "Winnipeg carries no SEO identifier in the fixture");

        let postponed = &parsed[2];
        assert_eq!(postponed.status.state, StatusState::Postponed);
        assert_eq!(postponed.home_score, None);
        assert_eq!(postponed.away_score, None);

        let cancelled = &parsed[3];
        assert_eq!(cancelled.status.state, StatusState::Cancelled, "a called-off game never reads as final");
        assert_eq!(cancelled.season_type, Some(SeasonType::Preseason));
        assert_eq!(cancelled.home_score, Some(7), "a score on a cancelled game still reads");
        assert_eq!(cancelled.away_score, Some(10));
    }

    #[test]
    fn teams_fixture_parses_and_skips_rows_without_id_or_name() {
        let payload: Value = serde_json::from_str(COMPETITORS).expect("fixture parses");
        let parsed = teams(&payload, "cfl", "football", "cfl");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "BC Lions");
        assert_eq!(parsed[0].short_name, "Lions");
        assert_eq!(parsed[0].abbreviation, "BC");
        assert_eq!(parsed[0].logo_url.as_deref(), Some("https://widgets.sports.bellmedia.ca/img/cfl/bc-lions.webp"));
        assert_eq!(parsed[2].logo_url, None, "no SEO identifier means no widget artwork");

        let broken = serde_json::json!([
            { "name": "No Ids Club" },
            { "competitorId": 5 },
            { "competitorId": 6, "name": "Abbotsford Canucks" },
            null
        ]);
        let parsed = teams(&broken, "ahl", "hockey", "ahl");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].abbreviation, "ABB", "an empty short name falls back to the name");
        assert_eq!(parsed[0].short_name, "Abbotsford Canucks");
    }

    #[test]
    fn calendar_groups_prefer_the_weekly_groups_and_fall_back_to_monthly_dates() {
        let payload: Value = serde_json::from_str(CALENDAR).expect("fixture parses");
        let (season, groups) = calendar_groups(&payload, day(2026, 8, 13), day(2026, 8, 15));
        assert_eq!(season, Some(2026));
        assert_eq!(groups, ["11"], "the monthly display dates stay unused");

        let (season, groups) = calendar_groups(&payload, day(2026, 8, 14), day(2026, 8, 21));
        assert_eq!(season, Some(2026));
        assert_eq!(groups, ["11", "12"]);

        let monthly = serde_json::json!({
            "season": 2026,
            "monthlyCalendar": { "2026-09": { "calendarDates": ["2026-09-12", "2026-09-13", "2026-09-14"] } }
        });
        let (_, groups) = calendar_groups(&monthly, day(2026, 9, 13), day(2026, 9, 14));
        assert_eq!(groups, ["2026-09-13", "2026-09-14"]);

        let (_, groups) = calendar_groups(&serde_json::json!({}), day(2026, 9, 13), day(2026, 9, 14));
        assert_eq!(groups, Vec::<String>::new());
    }

    #[test]
    fn status_reads_postponed_and_cancelled_before_final_and_live() {
        for (status_text, expected) in [
            ("Postponed", StatusState::Postponed),
            ("Postponed - make-up date TBD", StatusState::Postponed),
            ("Cancelled", StatusState::Cancelled),
            ("Game cancelled, final decision pending", StatusState::Cancelled),
            ("Final", StatusState::Final),
            ("In Progress", StatusState::Live),
            ("live", StatusState::Live),
            ("Scheduled", StatusState::Scheduled),
            ("", StatusState::Scheduled),
        ] {
            let inner = serde_json::json!({ "status": status_text, "formattedTime": status_text });
            assert_eq!(parse_status(&inner).state, expected, "status `{status_text}`");
        }
        let inner = serde_json::json!({ "status": "Final" });
        assert_eq!(parse_status(&inner).detail.as_deref(), Some("Final"));
    }

    #[test]
    fn a_team_without_ids_is_identified_by_its_name() {
        let team = |name: &str| {
            let data = serde_json::json!({ "location": "Bay", "name": name });
            event_team(Some(&data), "ohl", "hockey", "ohl", &HashMap::new()).expect("team parses").id
        };
        assert_eq!(team("Kings"), "bay kings");
        assert_ne!(team("Kings"), team("Queens"));
    }

    #[test]
    fn season_types_map_and_the_cfl_title_correction_applies() {
        for (season_type_id, expected) in [
            (0, Some(SeasonType::Preseason)),
            (1, Some(SeasonType::Regular)),
            (2, Some(SeasonType::Postseason)),
            (9, None),
        ] {
            let row = serde_json::json!({ "seasonTypeId": season_type_id, "event": {} });
            assert_eq!(parse_season_type(&row, &row["event"], "ohl"), expected, "id {season_type_id}");
        }
        let inner = serde_json::json!({ "title": "112th Grey Cup" });
        let row = serde_json::json!({ "seasonTypeId": 1 });
        assert_eq!(parse_season_type(&row, &inner, "cfl"), Some(SeasonType::Postseason));
        assert_eq!(parse_season_type(&row, &inner, "ohl"), Some(SeasonType::Regular));

        let inner = serde_json::json!({ "title": "Eastern Semi-Final" });
        assert_eq!(parse_season_type(&row, &inner, "cfl"), Some(SeasonType::Postseason));

        let inner = serde_json::json!({ "title": "Week 21" });
        assert_eq!(parse_season_type(&row, &inner, "cfl"), Some(SeasonType::Regular));
    }

    #[test]
    fn offsets_convert_to_utc_and_broken_rows_skip_or_read_empty() {
        // 03:00 at +02:00 is 01:00 UTC.
        let row = serde_json::json!({
            "eventId": 7,
            "seasonTypeId": 2,
            "event": {
                "status": "Final",
                "dateGMT": "2026-08-14T03:00:00+02:00",
                "top": { "location": "Toronto", "name": "Sceptres", "shortName": "TOR", "score": "4" },
                "bottom": { "competitorId": 112939, "score": "not-a-score" }
            }
        });
        let parsed = event(&row, "pwhl", "hockey", "pwhl", &team_map()).expect("event parses");
        assert_eq!(parsed.start_unix, time::rfc3339_unix("2026-08-14T01:00:00Z").unwrap());
        assert_eq!(parsed.away_score, Some(4), "a numeric string score reads");
        assert_eq!(parsed.home_score, None, "a broken score reads empty");
        assert_eq!(parsed.away.logo_url, None, "no SEO identifier on the event team either");
        assert_eq!(parsed.away.id, "toronto sceptres", "no competitor id and no SEO identifier");
        assert_eq!(parsed.away.name, "Toronto Sceptres");
        assert_eq!(parsed.home.name, "Calgary Stampeders", "the competitor lookup wins");

        assert_eq!(events(&serde_json::json!({}), "cfl", "football", "cfl", &HashMap::new()), Vec::<Event>::new());
        assert_eq!(
            events(&serde_json::json!({"Week 1": null}), "cfl", "football", "cfl", &HashMap::new()),
            Vec::<Event>::new()
        );
        assert_eq!(teams(&serde_json::json!({}), "cfl", "football", "cfl"), Vec::<Team>::new());
        for broken in [
            serde_json::json!({ "event": { "dateGMT": "2026-08-14T01:00:00Z" } }),
            serde_json::json!({ "eventId": 1 }),
            serde_json::json!({ "eventId": 1, "event": {} }),
            serde_json::json!({ "eventId": 1, "event": { "dateGMT": 42, "top": {}, "bottom": {} } }),
            serde_json::json!(null),
        ] {
            assert_eq!(event(&broken, "cfl", "football", "cfl", &HashMap::new()), None);
        }
    }
}
