//! Summary variables: provider copy, series state and recent form.

use crate::{
    model::{Event, SeasonType, Team},
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        naming,
        variables::util,
    },
};

pub fn game_recap(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.game_recap.clone()).unwrap_or_default()
}

pub fn game_event_note(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.game_event_note.clone()).unwrap_or_default()
}

pub fn game_preview(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.game_preview.clone()).unwrap_or_default()
}

pub fn series_summary(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.series_summary.clone()).unwrap_or_default()
}

/// The `Game N` designation of a playoff note, when one is present.
pub fn series_game(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.season_type != Some(SeasonType::Postseason) {
        return String::new();
    }
    let note = &event.game_event_note;
    if note.is_empty() {
        return String::new();
    }
    let tokens: Vec<&str> = note.split_whitespace().collect();
    for pair in tokens.windows(2) {
        if let [first, second] = pair {
            if first.eq_ignore_ascii_case("game") {
                let number: String = second.chars().take_while(char::is_ascii_digit).collect();
                if !number.is_empty() {
                    return format!("Game {number}");
                }
            }
        }
    }
    String::new()
}

fn parse_two_numbers(text: &str) -> Option<(i64, i64)> {
    let start = text.find(|ch: char| ch.is_ascii_digit())?;
    let rest = text.get(start..)?;
    let digits_first: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits_first.is_empty() {
        return None;
    }
    let after_first = rest.get(digits_first.len()..)?;
    let mut chars = after_first.chars();
    let separator = chars.next()?;
    if separator != '-' && separator != '\u{2013}' {
        return None;
    }
    let digits_second: String = chars.take_while(char::is_ascii_digit).collect();
    if digits_second.is_empty() {
        return None;
    }
    Some((digits_first.parse().ok()?, digits_second.parse().ok()?))
}

fn team_matches(team: &Team, text: &str) -> bool {
    for attribute in [&team.abbreviation, &team.name, &team.short_name] {
        let attribute = attribute.to_lowercase();
        if !attribute.is_empty() && (attribute == text || attribute.contains(text) || text.contains(&attribute)) {
            return true;
        }
    }
    false
}

/// Parses `(away_wins, home_wins)` out of a provider series summary.
fn parse_series_state(event: &Event) -> Option<(i64, i64)> {
    let summary = event.series_summary.trim().trim_end_matches('.').to_string();
    if summary.is_empty() {
        return None;
    }
    let lower = summary.to_ascii_lowercase();
    if let Some(index) = lower.find("tied") {
        if let Some((first, second)) = summary.get(index + 4..).and_then(parse_two_numbers) {
            return Some((first, second));
        }
    }
    let keywords = [" leads ", " lead ", " wins ", " win ", " won "];
    for keyword in keywords {
        if let Some(index) = lower.find(keyword) {
            let Some(leader_raw) = summary.get(..index) else { continue };
            let Some(remainder) = summary.get(index + keyword.len()..) else { continue };
            let leader_text = leader_raw.trim().to_lowercase();
            let (Some(high), Some(low)) = (
                parse_two_numbers(remainder).map(|(first, _)| first),
                parse_two_numbers(remainder).map(|(_, second)| second),
            ) else {
                continue;
            };
            let home_match = team_matches(&event.home, &leader_text);
            let away_match = team_matches(&event.away, &leader_text);
            if home_match && !away_match {
                return Some((low, high));
            }
            if away_match && !home_match {
                return Some((high, low));
            }
            if event.home.abbreviation.to_lowercase() == leader_text {
                return Some((low, high));
            }
            if event.away.abbreviation.to_lowercase() == leader_text {
                return Some((high, low));
            }
            return Some(if home_match { (low, high) } else { (high, low) });
        }
    }
    None
}

/// `(team1_wins, team2_wins, team1, team2)` in matchup order.
fn ordered_series_wins<'a>(
    event: &'a Event,
    settings: &RenderSettings,
) -> Option<(i64, i64, Option<&'a Team>, Option<&'a Team>)> {
    let (away_wins, home_wins) = parse_series_state(event)?;
    if naming::matchup_home_first(Some(&event.sport), settings.matchup_order) {
        Some((home_wins, away_wins, Some(&event.home), Some(&event.away)))
    } else {
        Some((away_wins, home_wins, Some(&event.away), Some(&event.home)))
    }
}

pub fn series_score(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.season_type != Some(SeasonType::Postseason) {
        return String::new();
    }
    ordered_series_wins(event, s).map(|(first, second, _, _)| format!("{first}-{second}")).unwrap_or_default()
}

pub fn series_summary_short(_: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    if event.season_type != Some(SeasonType::Postseason) {
        return String::new();
    }
    let Some((first, second, team1, team2)) = ordered_series_wins(event, s) else {
        return String::new();
    };
    if first == second {
        return format!("Tied {first}-{second}");
    }
    let abbrev = |team: Option<&Team>, fallback: &str| {
        team.map(|team| {
            if !team.abbreviation.is_empty() {
                team.abbreviation.clone()
            } else if !team.short_name.is_empty() {
                team.short_name.clone()
            } else {
                fallback.to_string()
            }
        })
        .unwrap_or_else(|| fallback.to_string())
    };
    format!("{} {first} - {} {second}", abbrev(team1, "Team 1"), abbrev(team2, "Team 2"))
}

pub fn home_last_five(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.home_last_five.clone()).unwrap_or_default()
}

pub fn away_last_five(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).map(|event| event.away_last_five.clone()).unwrap_or_default()
}

pub fn last_five_summary(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    let Some(event) = util::event(game) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for (team, form) in [(&event.home, &event.home_last_five), (&event.away, &event.away_last_five)] {
        if !form.contains('-') {
            continue;
        }
        let wins = form.split('-').next().unwrap_or("");
        if wins.is_empty() {
            continue;
        }
        let name = naming::team_with_article(&team.name, Some(&event.league), Some(&event.sport));
        parts.push(format!("{name} have won {wins} of their last five"));
    }
    if parts.is_empty() {
        return String::new();
    }
    let text = format!("{}.", parts.join("; "));
    text.chars()
        .next()
        .map(|first| first.to_uppercase().collect::<String>() + text.get(first.len_utf8()..).unwrap_or_default())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team};

    fn baseball() -> crate::model::Event {
        event(
            team("1", "B", "B", "B", "mlb", "baseball"),
            team("2", "A", "A", "A", "mlb", "baseball"),
            "mlb",
            "baseball",
            1_800_000_000,
        )
    }

    #[test]
    fn series_game_reads_a_postseason_note() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Postseason);
        ev.game_event_note = "AL Wild Card - Game 2".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_game(&TemplateContext::empty(), game.as_ref(), &s), "Game 2");
    }

    #[test]
    fn series_game_is_regular_season_silent() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Regular);
        ev.game_event_note = "AL Wild Card - Game 2".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_game(&TemplateContext::empty(), game.as_ref(), &s), "");
    }

    #[test]
    fn series_score_localizes_to_away_first() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Postseason);
        ev.series_summary = "B leads 2-1".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_score(&TemplateContext::empty(), game.as_ref(), &s), "1-2");
        assert_eq!(series_summary_short(&TemplateContext::empty(), game.as_ref(), &s), "A 1 - B 2");
    }

    #[test]
    fn series_score_localizes_to_home_first() {
        let s = RenderSettings { matchup_order: naming::MatchupOrder::HomeFirst, ..RenderSettings::default() };
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Postseason);
        ev.series_summary = "B leads 2-1".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_score(&TemplateContext::empty(), game.as_ref(), &s), "2-1");
        assert_eq!(series_summary_short(&TemplateContext::empty(), game.as_ref(), &s), "B 2 - A 1");
    }

    #[test]
    fn a_tied_series_reads_tied() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Postseason);
        ev.series_summary = "Series tied 1-1".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_score(&TemplateContext::empty(), game.as_ref(), &s), "1-1");
        assert_eq!(series_summary_short(&TemplateContext::empty(), game.as_ref(), &s), "Tied 1-1");
    }

    #[test]
    fn regular_season_series_is_empty() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.season_type = Some(SeasonType::Regular);
        ev.series_summary = "B leads 2-1".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(series_score(&TemplateContext::empty(), game.as_ref(), &s), "");
        assert_eq!(series_summary_short(&TemplateContext::empty(), game.as_ref(), &s), "");
    }

    #[test]
    fn pass_through_copy_is_raw() {
        let s = RenderSettings::default();
        let mut ev = baseball();
        ev.game_recap = "Brunson scored 45.".into();
        ev.game_event_note = "NBA Finals - Game 5".into();
        ev.soccer_match_note = "FIFA World Cup, Group J".into();
        ev.game_preview = "Toronto Blue Jays vs. Boston Red Sox".into();
        ev.series_summary = "Series tied 1-1".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(game_recap(&TemplateContext::empty(), game.as_ref(), &s), "Brunson scored 45.");
        assert_eq!(game_event_note(&TemplateContext::empty(), game.as_ref(), &s), "NBA Finals - Game 5");
        assert_eq!(game_preview(&TemplateContext::empty(), game.as_ref(), &s), "Toronto Blue Jays vs. Boston Red Sox");
        assert_eq!(series_summary(&TemplateContext::empty(), game.as_ref(), &s), "Series tied 1-1");
    }

    #[test]
    fn recent_form_prose() {
        let s = RenderSettings::default();
        let mut ev = event(
            team("1", "Boston Red Sox", "Red Sox", "BOS", "mlb", "baseball"),
            team("2", "Tampa Bay Rays", "Rays", "TB", "mlb", "baseball"),
            "mlb",
            "baseball",
            1_800_000_000,
        );
        ev.home_last_five = "4-1".into();
        ev.away_last_five = "2-3".into();
        let game = Some(GameContext::event(ev));
        assert_eq!(
            last_five_summary(&TemplateContext::empty(), game.as_ref(), &s),
            "The Boston Red Sox have won 4 of their last five; the Tampa Bay Rays have won 2 of their last five."
        );
    }

    #[test]
    fn series_state_handles_case_changing_non_ascii_text() {
        let s = RenderSettings::default();
        let ctx = TemplateContext::empty();
        let mut ev = event(
            team("1", "İstanbul İdman", "İdman", "İST", "mlb", "baseball"),
            team("2", "Großaspach ẞ", "Großaspach", "GRO", "mlb", "baseball"),
            "mlb",
            "baseball",
            1_800_000_000,
        );
        ev.season_type = Some(SeasonType::Postseason);

        ev.series_summary = "İstanbul İdman leads 2-1".into();
        assert_eq!(series_score(&ctx, Some(GameContext::event(ev.clone())).as_ref(), &s), "1-2");

        ev.series_summary = "Großaspach ẞ leads 3-1".into();
        assert_eq!(series_score(&ctx, Some(GameContext::event(ev.clone())).as_ref(), &s), "3-1");

        ev.series_summary = "İstanbul tied 2-2".into();
        assert_eq!(series_score(&ctx, Some(GameContext::event(ev.clone())).as_ref(), &s), "2-2");

        ev.series_summary = "ẞtied".into();
        assert_eq!(series_score(&ctx, Some(GameContext::event(ev)).as_ref(), &s), "");
    }
}
