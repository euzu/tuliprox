//! International cricket: the matches of one class over every current tour.
//!
//! ESPN has no league that holds all Tests, ODIs or T20Is. Every tour is a league
//! of its own with a numeric id, and the ids change with the calendar. The table's
//! `cricket/panel:<class>` rows therefore name a class and no path: the scoreboard
//! header lists the tours of a day, and each tour that plays the class is read
//! through its own scoreboard.

use crate::{
    model::{Event, RacingSession},
    providers::espn::parse,
    time,
};
use chrono_tz::Tz;
use serde_json::Value;

/// The league part of a table row that names a class instead of a path.
const PANEL_PREFIX: &str = "panel:";
const DAY_SECONDS: i64 = 86_400;
/// A Test is scheduled for five days at most.
const MAX_TEST_DAYS: i64 = 5;

/// A class of men's international cricket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Test,
    Odi,
    T20i,
}

impl Class {
    /// The class a table row's league part names (`panel:test`), or `None` for a
    /// league with a path of its own (`8048`).
    #[must_use]
    pub fn of_league(league: &str) -> Option<Self> {
        match league.strip_prefix(PANEL_PREFIX)? {
            "test" => Some(Self::Test),
            "odi" => Some(Self::Odi),
            "t20i" => Some(Self::T20i),
            _ => None,
        }
    }

    /// ESPN's `internationalClassId`. Domestic matches carry `0` and women's
    /// internationals ids of their own.
    fn id(self) -> &'static str {
        match self {
            Self::Test => "1",
            Self::Odi => "2",
            Self::T20i => "3",
        }
    }

    fn matches(self, entry: &Value) -> bool {
        entry.pointer("/class/internationalClassId").and_then(Value::as_str) == Some(self.id())
    }
}

/// The league ids of the tours in a scoreboard header that play `class`, in
/// payload order. `None` when the payload is no scoreboard header; a day without
/// cricket still lists the sport, without `leagues`.
#[must_use]
pub fn tours(header: &Value, class: Class) -> Option<Vec<String>> {
    let sports = header.get("sports")?.as_array()?;
    let mut ids: Vec<String> = Vec::new();
    for league in sports.iter().flat_map(|sport| list(sport, "leagues")) {
        let Some(id) = league.get("id").and_then(Value::as_str) else { continue };
        let is_id = !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit());
        if is_id && !ids.iter().any(|known| known == id) && list(league, "events").iter().any(|e| class.matches(e)) {
            ids.push(id.to_string());
        }
    }
    Some(ids)
}

/// The matches of `class` in one tour's scoreboard. A tour mixes classes, so the
/// others are left out. A Test carries one session per day of play. `None` when the
/// payload has no event list.
#[must_use]
pub fn events(payload: &Value, class: Class, league: &str, sport: &str, tz: &Tz) -> Option<Vec<Event>> {
    let entries = payload.get("events")?.as_array()?;
    let events = entries
        .iter()
        .filter(|entry| list(entry, "competitions").first().is_some_and(|competition| class.matches(competition)))
        .filter_map(|entry| {
            let mut event = parse::event(entry, league, sport, tz)?;
            if class == Class::Test {
                event.sessions = test_days(event.start_unix, entry.get("endDate").and_then(Value::as_str));
            }
            Some(event)
        })
        .collect();
    Some(events)
}

/// The days of a Test (`day1` ..), each starting at the hour of the first. The end
/// ESPN states lies after the last day's play and before one more day would end.
fn test_days(start_unix: i64, end: Option<&str>) -> Vec<RacingSession> {
    let days = end
        .and_then(time::rfc3339_unix)
        .map_or(MAX_TEST_DAYS, |end| (end.saturating_sub(start_unix) / DAY_SECONDS).clamp(1, MAX_TEST_DAYS));
    (0..days)
        .map(|day| RacingSession {
            code: format!("day{}", day + 1),
            name: format!("Day {}", day + 1),
            start_unix: start_unix.saturating_add(day * DAY_SECONDS),
            results: Vec::new(),
        })
        .collect()
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_a_panel_league_names_a_class() {
        assert_eq!(Class::of_league("panel:test"), Some(Class::Test));
        assert_eq!(Class::of_league("panel:odi"), Some(Class::Odi));
        assert_eq!(Class::of_league("panel:t20i"), Some(Class::T20i));
        assert_eq!(Class::of_league("panel:other"), None);
        assert_eq!(Class::of_league("8048"), None);
    }

    #[test]
    fn a_day_without_cricket_is_empty_and_another_payload_is_none() {
        assert_eq!(tours(&json!({"sports": [{"slug": "cricket", "events": []}]}), Class::Test), Some(Vec::new()));
        assert_eq!(tours(&json!({}), Class::Test), None);
        assert_eq!(events(&json!({"events": []}), Class::Test, "cricket-test", "cricket", &Tz::UTC), Some(Vec::new()));
        assert_eq!(events(&json!({}), Class::Test, "cricket-test", "cricket", &Tz::UTC), None);
    }

    #[test]
    fn a_malformed_tour_id_is_never_used() {
        let class = json!({"internationalClassId": "1"});
        let header = json!({"sports": [{"leagues": [
            {"id": "../8048", "events": [{"class": class}]},
            {"id": "", "events": [{"class": class}]},
            {"events": [{"class": class}]},
        ]}]});
        assert_eq!(tours(&header, Class::Test), Some(Vec::new()));
    }

    #[test]
    fn the_stated_end_decides_the_days_of_a_test() {
        let start = time::rfc3339_unix("2026-12-25T23:00Z").expect("the start parses");
        let days = |end| test_days(start, end).len();
        assert_eq!(days(Some("2026-12-30T23:59Z")), 5);
        assert_eq!(days(Some("2026-12-29T23:59Z")), 4);
        assert_eq!(days(Some("2027-01-09T23:59Z")), 5);
        assert_eq!(days(Some("2026-12-25T23:00Z")), 1);
        assert_eq!(days(None), 5);
    }
}
