//! Builders shared by the matching tests.

use crate::{
    matching::identity::{TeamIdentityIndex, TeamRow},
    model::{Event, Status, StatusState, Team},
};
use chrono::{NaiveDate, TimeZone, Utc};

/// A calendar day; panics only on an invalid literal in a test.
pub(crate) fn day(year: i32, month: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(year, month, day).expect("a valid test date")
}

/// The unix second of `date` at `hour:minute` UTC.
pub(crate) fn unix(date: NaiveDate, hour: u32, minute: u32) -> i64 {
    Utc.from_utc_datetime(&date.and_hms_opt(hour, minute, 0).expect("a valid test time")).timestamp()
}

/// A team with a display name, a short name and a code.
pub(crate) fn team(name: &str, short_name: &str, abbreviation: &str, league: &str, sport: &str) -> Team {
    Team {
        id: format!("t-{abbreviation}"),
        provider: "espn".to_string(),
        name: name.to_string(),
        short_name: short_name.to_string(),
        abbreviation: abbreviation.to_string(),
        league: league.to_string(),
        sport: sport.to_string(),
        ..Team::default()
    }
}

/// A scheduled event.
pub(crate) fn event(id: &str, home: Team, away: Team, start_unix: i64, league: &str, sport: &str) -> Event {
    Event {
        id: id.to_string(),
        league: league.to_string(),
        sport: sport.to_string(),
        name: format!("{} at {}", away.name, home.name),
        short_name: format!("{} @ {}", away.abbreviation, home.abbreviation),
        start_unix,
        home,
        away,
        status: Status { state: StatusState::Scheduled, ..Status::default() },
        ..Event::default()
    }
}

/// The team rows the identity tests use.
pub(crate) const CACHED_TEAMS: [(&str, &str, &str, &str, &str); 20] = [
    ("Indiana Hoosiers", "Indiana", "IU", "college-football", "football"),
    ("Illinois Fighting Illini", "Illinois", "ILL", "college-football", "football"),
    ("Indiana State Sycamores", "Indiana St", "INST", "college-football", "football"),
    ("Illinois State Redbirds", "Illinois St", "ILST", "college-football", "football"),
    ("Howard Bison", "Howard", "HOW", "college-football", "football"),
    ("Toledo Rockets", "Toledo", "TOL", "college-football", "football"),
    ("Iowa Hawkeyes", "Iowa", "IOWA", "college-football", "football"),
    ("Wisconsin Badgers", "Wisconsin", "WIS", "college-football", "football"),
    ("Tampa Bay Lightning", "Lightning", "TB", "nhl", "hockey"),
    ("Detroit Red Wings", "Red Wings", "DET", "nhl", "hockey"),
    ("Tampa Bay Rays", "Rays", "TB", "mlb", "baseball"),
    ("Detroit Tigers", "Tigers", "DET", "mlb", "baseball"),
    ("New York Giants", "Giants", "NYG", "nfl", "football"),
    ("San Francisco Giants", "Giants", "SF", "mlb", "baseball"),
    ("Arizona Diamondbacks", "D-backs", "ARI", "mlb", "baseball"),
    ("Colorado Rockies", "Rockies", "COL", "mlb", "baseball"),
    ("St. Louis Cardinals", "Cardinals", "STL", "mlb", "baseball"),
    ("Seattle Mariners", "Mariners", "SEA", "mlb", "baseball"),
    ("Portland Sea Dogs", "Sea Dogs", "POR", "milb-aa", "baseball"),
    ("Somerset Patriots", "Patriots", "SOM", "milb-aa", "baseball"),
];

/// The team index built from [`CACHED_TEAMS`].
pub(crate) fn identity_index() -> TeamIdentityIndex {
    let rows: Vec<TeamRow> = CACHED_TEAMS
        .iter()
        .map(|(name, short, abbreviation, league, sport)| {
            TeamRow::new(name, Some(short), Some(abbreviation), league, sport)
        })
        .collect();
    TeamIdentityIndex::new(&rows, &["NCAA Football".to_string(), "Big Ten".to_string(), "Football".to_string()])
}
