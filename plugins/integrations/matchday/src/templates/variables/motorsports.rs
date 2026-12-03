//! Motorsports variables: race identity, sessions, grid and results.

use crate::{
    model::{Event, RacingResult, RacingSession},
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::util,
    },
};

const SESSION_DISPLAY_NAMES: &[(&str, &str)] = &[
    ("fp1", "Practice 1"),
    ("fp2", "Practice 2"),
    ("fp3", "Practice 3"),
    ("fp4", "Practice 4"),
    ("sprint_qualifying", "Sprint Qualifying"),
    ("sprint", "Sprint"),
    ("qualifying", "Qualifying"),
    ("race", "Race"),
];

fn racing_event(game: Option<&GameContext>) -> Option<&Event> {
    let event = util::event(game)?;
    (event.sport == "racing").then_some(event)
}

fn title_words(code: &str) -> String {
    code.replace('_', " ").split_whitespace().map(title_word).collect::<Vec<_>>().join(" ")
}

fn title_word(word: &str) -> String {
    let mut chars = word.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase(),
        None => String::new(),
    }
}

fn session_display_name(code: &str, event: Option<&Event>) -> String {
    if let Some(event) = event {
        if let Some(session) = event.sessions.iter().find(|session| session.code == code && !session.name.is_empty()) {
            return session.name.clone();
        }
    }
    SESSION_DISPLAY_NAMES
        .iter()
        .find_map(|(key, name)| (*key == code).then_some(*name).map(str::to_string))
        .unwrap_or_else(|| title_words(code))
}

fn find_session<'a>(event: &'a Event, code: &str) -> Option<&'a RacingSession> {
    event.sessions.iter().find(|session| session.code == code)
}

fn qualifying_session(event: &Event) -> Option<&RacingSession> {
    find_session(event, "qualifying").or_else(|| find_session(event, "sprint_qualifying"))
}

fn format_result_line(result: &RacingResult) -> String {
    let position = if result.position.is_none() { result.grid_position } else { result.position };
    let prefix = position.map(|position| format!("{position}. ")).unwrap_or_default();
    match result.team_name.as_deref().filter(|team| !team.is_empty()) {
        Some(team) => format!("{prefix}{} ({team})", result.driver_name),
        None => format!("{prefix}{}", result.driver_name),
    }
}

fn sorted_sessions(event: &Event) -> Vec<&RacingSession> {
    let mut sessions: Vec<&RacingSession> = event.sessions.iter().collect();
    sessions.sort_by_key(|session| session.start_unix);
    sessions
}

fn next_session<'a>(event: &'a Event, segment: &str) -> Option<&'a RacingSession> {
    let sessions = sorted_sessions(event);
    let index = sessions.iter().position(|session| session.code == segment)?;
    sessions.get(index + 1).copied()
}

pub fn race_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).map(|event| event.name.clone()).unwrap_or_default()
}

pub fn circuit_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).and_then(|event| event.circuit_name.clone()).unwrap_or_default()
}

pub fn session_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    if event.sessions.is_empty() {
        return String::new();
    }
    game.and_then(|game| game.card_segment.clone())
        .map(|segment| session_display_name(&segment, Some(event)))
        .unwrap_or_default()
}

pub fn session_type(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    if event.sessions.is_empty() {
        return String::new();
    }
    game.and_then(|game| game.card_segment.clone()).unwrap_or_default()
}

pub fn next_session_name(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    let Some(segment) = game.and_then(|game| game.card_segment.clone()) else {
        return String::new();
    };
    next_session(event, &segment).map(|session| session_display_name(&session.code, None)).unwrap_or_default()
}

pub fn next_session_time(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    let Some(segment) = game.and_then(|game| game.card_segment.clone()) else {
        return String::new();
    };
    let Some(next) = next_session(event, &segment) else {
        return String::new();
    };
    chrono::DateTime::from_timestamp(next.start_unix, 0)
        .map(|instant| instant.with_timezone(&s.timezone).format("%-I:%M %p").to_string())
        .unwrap_or_default()
}

pub fn race_laps(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).and_then(|event| event.race_laps).map(|laps| laps.to_string()).unwrap_or_default()
}

pub fn race_distance(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game)
        .and_then(|event| event.race_distance_miles.clone())
        .map(|miles| {
            miles
                .parse::<f64>()
                .map(|value| if value.fract() == 0.0 { (value as i64).to_string() } else { value.to_string() })
                .unwrap_or(miles)
        })
        .unwrap_or_default()
}

fn cumulative_stage_laps(event: &Event) -> Vec<i64> {
    let mut total = 0;
    event
        .stage_laps
        .iter()
        .map(|laps| {
            total += laps;
            total
        })
        .collect()
}

fn stage_laps(event: Option<&GameContext>, index: usize) -> String {
    let Some(event) = racing_event(event) else {
        return String::new();
    };
    cumulative_stage_laps(event).get(index).map(|laps| laps.to_string()).unwrap_or_default()
}

pub fn stage_1_laps(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    stage_laps(game, 0)
}

pub fn stage_2_laps(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    stage_laps(game, 1)
}

pub fn stage_3_laps(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    stage_laps(game, 2)
}

pub fn stage_summary(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game)
        .map(|event| cumulative_stage_laps(event).iter().map(i64::to_string).collect::<Vec<_>>().join("/"))
        .unwrap_or_default()
}

fn pole_result(event: &Event) -> Option<&RacingResult> {
    let session = qualifying_session(event)?;
    session.results.iter().find(|result| result.grid_position == Some(1) || result.position == Some(1))
}

pub fn pole_position(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).and_then(pole_result).map(|result| result.driver_name.clone()).unwrap_or_default()
}

pub fn pole_team(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).and_then(pole_result).and_then(|result| result.team_name.clone()).unwrap_or_default()
}

pub fn grid(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    let Some(session) = qualifying_session(event) else {
        return String::new();
    };
    if session.results.is_empty() {
        return String::new();
    }
    let mut results: Vec<&RacingResult> = session.results.iter().collect();
    results.sort_by_key(|result| {
        (result.grid_position.is_none(), result.grid_position, result.position.is_none(), result.position)
    });
    results.iter().map(|result| format_result_line(result)).collect::<Vec<_>>().join("\n")
}

fn race_result_at(event: &Event, position: i64) -> String {
    find_session(event, "race")
        .and_then(|session| session.results.iter().find(|result| result.position == Some(position)))
        .map(|result| result.driver_name.clone())
        .unwrap_or_default()
}

pub fn race_winner(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).map(|event| race_result_at(event, 1)).unwrap_or_default()
}

pub fn podium_2(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).map(|event| race_result_at(event, 2)).unwrap_or_default()
}

pub fn podium_3(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game).map(|event| race_result_at(event, 3)).unwrap_or_default()
}

pub fn podium(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    let Some(session) = find_session(event, "race") else {
        return String::new();
    };
    let mut lines: Vec<(i64, String)> = session
        .results
        .iter()
        .filter_map(|result| {
            result
                .position
                .filter(|position| (1..=3).contains(position))
                .map(|position| (position, result.driver_name.clone()))
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    lines.sort_by_key(|(position, _)| *position);
    lines.iter().map(|(position, driver)| format!("{position}. {driver}")).collect::<Vec<_>>().join(", ")
}

pub fn results(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = racing_event(game) else {
        return String::new();
    };
    let Some(session) = find_session(event, "race") else {
        return String::new();
    };
    if !session.results.iter().any(|result| result.position.is_some()) {
        return String::new();
    }
    let mut results: Vec<&RacingResult> = session.results.iter().collect();
    results.sort_by_key(|result| {
        (result.position.is_none(), result.position, result.grid_position.is_none(), result.grid_position)
    });
    results.iter().map(|result| format_result_line(result)).collect::<Vec<_>>().join("\n")
}

pub fn fastest_lap_driver(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    racing_event(game)
        .and_then(|event| find_session(event, "race"))
        .and_then(|session| session.results.iter().find(|result| result.fastest_lap))
        .map(|result| result.driver_name.clone())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, racing_result, racing_session, team};

    fn f1_event(sessions: Vec<RacingSession>) -> crate::model::Event {
        let mut ev = event(
            team("h", "Monaco Grand Prix", "Monaco GP", "MGP", "f1", "racing"),
            team("a", "Monaco Grand Prix", "Monaco GP", "MGP", "f1", "racing"),
            "f1",
            "racing",
            1_779_620_400,
        );
        ev.name = "Monaco Grand Prix".into();
        ev.circuit_name = Some("Circuit de Monaco".into());
        ev.sessions = sessions;
        ev
    }

    fn finished() -> crate::model::Event {
        f1_event(vec![
            racing_session("fp1", "Practice 1", 1_779_620_400, vec![]),
            racing_session(
                "qualifying",
                "Qualifying",
                1_779_663_600,
                vec![
                    racing_result("Charles Leclerc", Some("Ferrari"), Some(1), false),
                    racing_result("Max Verstappen", Some("Red Bull Racing"), Some(2), false),
                    racing_result("Lando Norris", Some("McLaren"), Some(3), false),
                ],
            ),
            racing_session(
                "race",
                "Race",
                1_779_750_400,
                vec![
                    racing_result("Max Verstappen", Some("Red Bull Racing"), Some(1), true),
                    racing_result("Charles Leclerc", Some("Ferrari"), Some(2), false),
                    racing_result("Lando Norris", Some("McLaren"), Some(3), false),
                ],
            ),
        ])
    }

    #[test]
    fn race_identity_and_sessions() {
        let s = RenderSettings::default();
        let mut game = GameContext::event(finished());
        game.card_segment = Some("qualifying".into());
        let game = Some(game);
        let ctx = TemplateContext::empty();
        assert_eq!(race_name(&ctx, game.as_ref(), &s), "Monaco Grand Prix");
        assert_eq!(circuit_name(&ctx, game.as_ref(), &s), "Circuit de Monaco");
        assert_eq!(session_name(&ctx, game.as_ref(), &s), "Qualifying");
        assert_eq!(session_type(&ctx, game.as_ref(), &s), "qualifying");
        let mut practice = GameContext::event(finished());
        practice.card_segment = Some("fp1".into());
        assert_eq!(session_name(&ctx, Some(&practice), &s), "Practice 1");
        assert_eq!(next_session_name(&ctx, Some(&practice), &s), "Qualifying");
        assert!(!next_session_time(&ctx, Some(&practice), &s).is_empty());
        let mut race = GameContext::event(finished());
        race.card_segment = Some("race".into());
        assert_eq!(next_session_name(&ctx, Some(&race), &s), "");
        assert_eq!(next_session_time(&ctx, Some(&race), &s), "");
    }

    #[test]
    fn grid_and_pole() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(finished()));
        let ctx = TemplateContext::empty();
        assert_eq!(pole_position(&ctx, game.as_ref(), &s), "Charles Leclerc");
        assert_eq!(pole_team(&ctx, game.as_ref(), &s), "Ferrari");
        let grid_text = grid(&ctx, game.as_ref(), &s);
        let lines: Vec<&str> = grid_text.lines().collect();
        assert_eq!(lines[0], "1. Charles Leclerc (Ferrari)");
        assert_eq!(lines[1], "2. Max Verstappen (Red Bull Racing)");
        assert_eq!(lines[2], "3. Lando Norris (McLaren)");
    }

    #[test]
    fn race_results() {
        let s = RenderSettings::default();
        let game = Some(GameContext::event(finished()));
        let ctx = TemplateContext::empty();
        assert_eq!(race_winner(&ctx, game.as_ref(), &s), "Max Verstappen");
        assert_eq!(podium_2(&ctx, game.as_ref(), &s), "Charles Leclerc");
        assert_eq!(podium_3(&ctx, game.as_ref(), &s), "Lando Norris");
        assert_eq!(podium(&ctx, game.as_ref(), &s), "1. Max Verstappen, 2. Charles Leclerc, 3. Lando Norris");
        let results_text = results(&ctx, game.as_ref(), &s);
        let lines: Vec<&str> = results_text.lines().collect();
        assert_eq!(lines[0], "1. Max Verstappen (Red Bull Racing)");
        assert_eq!(lines[2], "3. Lando Norris (McLaren)");
        assert_eq!(fastest_lap_driver(&ctx, game.as_ref(), &s), "Max Verstappen");
    }

    #[test]
    fn a_pre_race_weekend_has_no_results() {
        let s = RenderSettings::default();
        let mut underway = finished();
        if let Some(race) = underway.sessions.iter_mut().find(|session| session.code == "race") {
            for (index, result) in race.results.iter_mut().enumerate() {
                result.position = None;
                result.grid_position = Some(index as i64 + 1);
                result.fastest_lap = false;
            }
        }
        let game = Some(GameContext::event(underway));
        let ctx = TemplateContext::empty();
        assert_eq!(race_winner(&ctx, game.as_ref(), &s), "");
        assert_eq!(podium(&ctx, game.as_ref(), &s), "");
        assert_eq!(results(&ctx, game.as_ref(), &s), "");
        assert_eq!(fastest_lap_driver(&ctx, game.as_ref(), &s), "");
    }

    #[test]
    fn race_format_values() {
        let s = RenderSettings::default();
        let mut ev = finished();
        ev.race_laps = Some(267);
        ev.race_distance_miles = Some("228.5".into());
        ev.stage_laps = vec![85, 95, 87];
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        assert_eq!(race_laps(&ctx, game.as_ref(), &s), "267");
        assert_eq!(race_distance(&ctx, game.as_ref(), &s), "228.5");
        assert_eq!(stage_1_laps(&ctx, game.as_ref(), &s), "85");
        assert_eq!(stage_2_laps(&ctx, game.as_ref(), &s), "180");
        assert_eq!(stage_3_laps(&ctx, game.as_ref(), &s), "267");
        assert_eq!(stage_summary(&ctx, game.as_ref(), &s), "85/180/267");
    }

    #[test]
    fn non_racing_events_are_empty() {
        let s = RenderSettings::default();
        let ev = event(
            team("1", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            team("2", "Chicago Bears", "Bears", "CHI", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        let game = Some(GameContext::event(ev));
        assert_eq!(race_name(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(race_laps(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(podium(&TemplateContext::empty(), game.as_ref(), &s), "");
    }
}
