//! Deterministic generated preview, composed only from typed event facts.

use crate::{
    model::{Event, SeasonType, Team},
    templates::{
        context::{GameContext, RenderSettings, TemplateContext},
        variables::util,
    },
};

const SUPPORTED_SPORTS: &[&str] = &["baseball", "football", "basketball"];

fn field(event: &Event, name: &str) -> String {
    let value = match name {
        "series_summary" => &event.series_summary,
        "home_last_five" => &event.home_last_five,
        "away_last_five" => &event.away_last_five,
        "home_team_record" => &event.home_team_record,
        "away_team_record" => &event.away_team_record,
        "home_probable_starter" => &event.home_probable_starter,
        "away_probable_starter" => &event.away_probable_starter,
        "home_home_runs_leader" => &event.home_home_runs_leader,
        "away_home_runs_leader" => &event.away_home_runs_leader,
        "home_batting_average_leader" => &event.home_batting_average_leader,
        "away_batting_average_leader" => &event.away_batting_average_leader,
        "home_rbi_leader" => &event.home_rbi_leader,
        "away_rbi_leader" => &event.away_rbi_leader,
        "home_passing_leader" => &event.home_passing_leader,
        "away_passing_leader" => &event.away_passing_leader,
        "home_rushing_leader" => &event.home_rushing_leader,
        "away_rushing_leader" => &event.away_rushing_leader,
        "home_receiving_leader" => &event.home_receiving_leader,
        "away_receiving_leader" => &event.away_receiving_leader,
        "home_total_yards_per_game" => &event.home_total_yards_per_game,
        "away_total_yards_per_game" => &event.away_total_yards_per_game,
        "home_rushing_yards_per_game" => &event.home_rushing_yards_per_game,
        "away_rushing_yards_per_game" => &event.away_rushing_yards_per_game,
        "home_points_leader" => &event.home_points_leader,
        "away_points_leader" => &event.away_points_leader,
        "home_rebounds_leader" => &event.home_rebounds_leader,
        "away_rebounds_leader" => &event.away_rebounds_leader,
        "home_assists_leader" => &event.home_assists_leader,
        "away_assists_leader" => &event.away_assists_leader,
        "home_team_ppg" => &event.home_team_ppg,
        "away_team_ppg" => &event.away_team_ppg,
        "home_points_allowed_per_game" => &event.home_points_allowed_per_game,
        "away_points_allowed_per_game" => &event.away_points_allowed_per_game,
        _ => return String::new(),
    };
    value.clone()
}

const DETAIL_FIELDS: &[&str] = &[
    "series_summary",
    "home_last_five",
    "away_last_five",
    "home_team_record",
    "away_team_record",
    "home_probable_starter",
    "away_probable_starter",
    "home_home_runs_leader",
    "away_home_runs_leader",
    "home_batting_average_leader",
    "away_batting_average_leader",
    "home_rbi_leader",
    "away_rbi_leader",
    "home_passing_leader",
    "away_passing_leader",
    "home_rushing_leader",
    "away_rushing_leader",
    "home_receiving_leader",
    "away_receiving_leader",
    "home_total_yards_per_game",
    "away_total_yards_per_game",
    "home_rushing_yards_per_game",
    "away_rushing_yards_per_game",
    "home_points_leader",
    "away_points_leader",
    "home_rebounds_leader",
    "away_rebounds_leader",
    "home_assists_leader",
    "away_assists_leader",
    "home_team_ppg",
    "away_team_ppg",
    "home_points_allowed_per_game",
    "away_points_allowed_per_game",
];

const ENRICHED_FIELDS: &[&str] = &[
    "series_summary",
    "home_probable_starter",
    "away_probable_starter",
    "home_home_runs_leader",
    "away_home_runs_leader",
    "home_batting_average_leader",
    "away_batting_average_leader",
    "home_rbi_leader",
    "away_rbi_leader",
    "home_passing_leader",
    "away_passing_leader",
    "home_rushing_leader",
    "away_rushing_leader",
    "home_receiving_leader",
    "away_receiving_leader",
    "home_total_yards_per_game",
    "away_total_yards_per_game",
    "home_rushing_yards_per_game",
    "away_rushing_yards_per_game",
    "home_points_leader",
    "away_points_leader",
    "home_rebounds_leader",
    "away_rebounds_leader",
    "home_assists_leader",
    "away_assists_leader",
    "home_team_ppg",
    "away_team_ppg",
    "home_points_allowed_per_game",
    "away_points_allowed_per_game",
];

fn supported(event: &Event) -> bool { SUPPORTED_SPORTS.contains(&event.sport.as_str()) }

/// Whether the event carries enough detail to build a preview.
#[must_use]
pub fn has_generated_preview_detail(event: Option<&Event>) -> bool {
    let Some(event) = event else {
        return false;
    };
    if !supported(event) {
        return !event.away.name.is_empty() && !event.home.name.is_empty();
    }
    DETAIL_FIELDS.iter().any(|name| !field(event, name).is_empty()) || event.week.is_some()
}

/// Whether the event has facts beyond basic record and form.
#[must_use]
pub fn has_generated_preview_enrichment(event: Option<&Event>) -> bool {
    let Some(event) = event else {
        return false;
    };
    supported(event) && ENRICHED_FIELDS.iter().any(|name| !field(event, name).is_empty())
}

fn clean_number(value: &str) -> &str { value.strip_suffix(".0").unwrap_or(value) }

fn team_subject(team: &Team) -> String {
    let short = team.short_name.trim();
    let full = team.name.trim();
    if !short.is_empty() && full.to_lowercase().ends_with(&format!(" {}", short.to_lowercase())) {
        return full[..full.len() - short.len() - 1].to_string();
    }
    full.to_string()
}

fn mascot(team: &Team) -> String {
    let short = team.short_name.trim();
    if !short.is_empty() && team.name.trim().to_lowercase().ends_with(&format!(" {}", short.to_lowercase())) {
        short.to_string()
    } else {
        String::new()
    }
}

fn matchup_name(team: &Team, article: &str) -> (String, bool) {
    let mascot = mascot(team);
    let word = mascot.split_whitespace().last().unwrap_or("").to_lowercase();
    if word.ends_with('s') || word == "sox" {
        (format!("{article} {mascot}"), true)
    } else {
        (team.name.trim().to_string(), false)
    }
}

fn recent_phrase(value: &str) -> String {
    let Some((wins, losses)) = value.split_once('-') else {
        return String::new();
    };
    let (Ok(wins_num), Ok(losses_num)) = (wins.parse::<i64>(), losses.parse::<i64>()) else {
        return String::new();
    };
    format!("after going {wins}-{losses} in its last {} games", wins_num + losses_num)
}

fn record_intro(name: &str, record: &str, recent: &str) -> String {
    let mut pieces = Vec::new();
    if !record.is_empty() {
        pieces.push(format!("enters at {record}"));
    }
    let recent = recent_phrase(recent);
    if !recent.is_empty() {
        pieces.push(recent);
    }
    if pieces.is_empty() {
        name.to_string()
    } else {
        format!("{name} {}", pieces.join(" "))
    }
}

fn leader_clause(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    match value.split_once(" — ") {
        Some((name, detail)) => format!("led by {name} with {detail}"),
        None => format!("led by {value}"),
    }
}

fn join_phrases(values: &[String]) -> String {
    match values.len() {
        0 => String::new(),
        1 => values.first().cloned().unwrap_or_default(),
        2 => values.join(" and "),
        _ => format!("{}, and {}", values[..values.len() - 1].join(", "), values[values.len() - 1]),
    }
}

fn leaders_sentence(values: &[String]) -> String {
    let mut grouped: Vec<(String, Vec<String>)> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        let (name, detail) = value.split_once(" — ").map_or((value.as_str(), ""), |(n, d)| (n, d));
        let entry = match grouped.iter_mut().find(|(key, _)| key == name) {
            Some(entry) => entry,
            None => {
                grouped.push((name.to_string(), Vec::new()));
                grouped.last_mut().expect("just pushed")
            }
        };
        if !detail.is_empty() && !entry.1.iter().any(|existing| existing == detail) {
            entry.1.push(detail.to_string());
        }
    }
    if grouped.is_empty() {
        return String::new();
    }
    let athlete_facts: Vec<String> = grouped
        .iter()
        .map(
            |(name, details)| {
                if details.is_empty() {
                    name.clone()
                } else {
                    format!("{name} with {}", join_phrases(details))
                }
            },
        )
        .collect();
    if grouped.len() == 1 {
        let (name, details) = &grouped[0];
        let suffix = if details.is_empty() { String::new() } else { format!(" with {}", join_phrases(details)) };
        return format!("{name} leads the team{suffix}.");
    }
    format!("Team leaders include {}.", athlete_facts.join("; "))
}

fn count_phrase(count: &str, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == "1" { singular } else { plural })
}

fn parse_ratio(value: &str) -> Option<(&str, &str)> {
    let (first, second) = value.split_once('/')?;
    if first.chars().all(|ch| ch.is_ascii_digit())
        && second.chars().all(|ch| ch.is_ascii_digit())
        && !first.is_empty()
        && !second.is_empty()
    {
        Some((first, second))
    } else {
        None
    }
}

fn parse_number_suffix<'a>(value: &'a str, suffix: &str) -> Option<&'a str> {
    let value = value.trim();
    let prefix = value.strip_suffix(suffix)?;
    let prefix = prefix.trim_end();
    (!prefix.is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit() || ch == '.')).then_some(prefix)
}

fn football_leader_prose(value: &str, role: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let (name, detail) = value.split_once(" — ").map_or((value, ""), |(n, d)| (n, d));
    let parts: Vec<&str> = detail.split(',').map(str::trim).filter(|part| !part.is_empty()).collect();
    let mut expanded = Vec::new();
    for part in parts {
        if let Some((completed, attempted)) = parse_ratio(part) {
            expanded.push(format!("{completed}/{attempted} completions"));
        } else if let Some(count) = parse_number_suffix(part, "CAR") {
            expanded.push(count_phrase(count, "carry", "carries"));
        } else if let Some(count) = parse_number_suffix(part, "REC") {
            expanded.push(count_phrase(count, "reception", "receptions"));
        } else if let Some(yards) = parse_number_suffix(part, "YDS").or_else(|| parse_number_suffix(part, "YD")) {
            expanded.push(format!("{yards} {role} yards"));
        } else if let Some(count) = parse_number_suffix(part, "TD") {
            expanded.push(count_phrase(count, &format!("{role} touchdown"), &format!("{role} touchdowns")));
        } else {
            expanded.push(part.to_string());
        }
    }
    let detail = if expanded.len() >= 2
        && (expanded[0].ends_with(" completion")
            || expanded[0].ends_with(" completions")
            || expanded[0].ends_with(" carry")
            || expanded[0].ends_with(" carries")
            || expanded[0].ends_with(" reception")
            || expanded[0].ends_with(" receptions"))
        && expanded[1].ends_with(&format!("{role} yards"))
    {
        let mut joined = format!("{} for {}", expanded[0], expanded[1]);
        if expanded.len() > 2 {
            joined.push_str(&format!(" and {}", join_phrases(&expanded[2..])));
        }
        joined
    } else {
        join_phrases(&expanded)
    };
    if detail.is_empty() {
        name.to_string()
    } else {
        format!("{name} — {detail}")
    }
}

fn is_word_char(ch: char) -> bool { ch.is_alphanumeric() || ch == '_' }

fn expand_team_abbreviations(summary: &str, event: &Event) -> String {
    let mut replacements = vec![(event.home.abbreviation.to_lowercase(), &event.home.name)];
    replacements.push((event.away.abbreviation.to_lowercase(), &event.away.name));
    replacements.retain(|(code, _)| !code.is_empty());
    if replacements.is_empty() {
        return summary.to_string();
    }
    replacements.sort_by_key(|(code, _)| std::cmp::Reverse(code.len()));
    let chars: Vec<char> = summary.chars().collect();
    let lower: Vec<char> = summary.to_lowercase().chars().collect();
    let mut out = String::new();
    let mut index = 0;
    'outer: while index < chars.len() {
        if index == 0 || !is_word_char(chars[index - 1]) {
            for (code, name) in &replacements {
                let length = code.chars().count();
                if lower.len() >= index + length
                    && lower[index..index + length].iter().collect::<String>() == *code
                    && (index + length == chars.len() || !is_word_char(chars[index + length]))
                {
                    out.push_str(name);
                    index += length;
                    continue 'outer;
                }
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn series_clause(value: &str) -> String {
    let summary = value.trim().trim_end_matches('.').to_string();
    let lower = summary.to_lowercase();
    for keyword in [" leads ", " lead "] {
        if let Some(index) = lower.find(keyword) {
            let team = summary[..index].trim();
            let mut remainder = summary[index + keyword.len()..].trim().to_string();
            if let Some(rest) = remainder.to_lowercase().strip_prefix("the ") {
                remainder = rest.to_string();
            }
            return format!("the {team} leading the {remainder}");
        }
    }
    if let Some(rest) = summary.to_lowercase().strip_prefix("series ") {
        return format!("the series {rest}");
    }
    summary
}

fn probable_starter_sentence(value: &str) -> String {
    let probable = value.trim();
    if let Some(open) = probable.rfind(" (") {
        if probable.ends_with(')') {
            let inside = &probable[open + 2..probable.len() - 1];
            if let Some((record, era_part)) = inside.split_once(',') {
                let era = era_part.trim();
                if let Some(era) = era.strip_suffix(" ERA") {
                    if era.chars().all(|ch| ch.is_ascii_digit() || ch == '.') {
                        return format!(
                            "Probable starter {} is {} with a {era} ERA.",
                            &probable[..open],
                            record.trim()
                        );
                    }
                }
            }
        }
    }
    format!("Probable starter {probable}.")
}

fn base_sentence(event: &Event) -> String {
    let (away, away_plural) = matchup_name(&event.away, "The");
    let (home, _) = matchup_name(&event.home, "the");
    let away_verb = if away_plural { "visit" } else { "visits" };
    let venue = event.venue.as_ref().map(|venue| venue.name.clone()).unwrap_or_default();
    let location = if venue.is_empty() { String::new() } else { format!(" at {venue}") };
    if event.sport == "football" && event.week.is_some() {
        let phase = if event.season_type == Some(SeasonType::Preseason) { "preseason " } else { "" };
        return format!(
            "{away} {away_verb} {home}{location} for a Week {} {phase}matchup.",
            event.week.unwrap_or_default()
        );
    }
    if event.sport == "baseball" && !event.series_summary.is_empty() {
        let summary = series_clause(&expand_team_abbreviations(&event.series_summary, event));
        return format!("{away} {away_verb} {home}{location}, with {summary}.");
    }
    format!("{away} {away_verb} {home}{location}.")
}

fn side<'a>(event: &'a Event, side: &str) -> &'a Team {
    if side == "home" {
        &event.home
    } else {
        &event.away
    }
}

fn baseball_sentence(event: &Event, side_name: &str) -> String {
    let team = side(event, side_name);
    let mut text = record_intro(
        &team_subject(team),
        &field(event, &format!("{side_name}_team_record")),
        &field(event, &format!("{side_name}_last_five")),
    );
    let leader = ["home_runs_leader", "batting_average_leader", "rbi_leader"]
        .iter()
        .map(|name| field(event, &format!("{side_name}_{name}")))
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let clause = leader_clause(&leader);
    if !clause.is_empty() {
        text.push_str(&format!(", {clause}"));
    }
    let mut sentences = vec![format!("{text}.")];
    let starter = field(event, &format!("{side_name}_probable_starter"));
    if !starter.is_empty() {
        sentences.push(probable_starter_sentence(&starter));
    }
    sentences.join(" ")
}

fn football_sentence(event: &Event, side_name: &str) -> String {
    let team = side(event, side_name);
    let mut text = record_intro(
        &team_subject(team),
        &field(event, &format!("{side_name}_team_record")),
        &field(event, &format!("{side_name}_last_five")),
    );
    let total = field(event, &format!("{side_name}_total_yards_per_game"));
    let rushing = field(event, &format!("{side_name}_rushing_yards_per_game"));
    if !total.is_empty() {
        text.push_str(&format!(", producing {} total yards per game", clean_number(&total)));
        if !rushing.is_empty() {
            text.push_str(&format!(", including {} rushing yards per game", clean_number(&rushing)));
        }
    }
    let leaders: Vec<String> = ["passing_leader", "rushing_leader", "receiving_leader"]
        .iter()
        .map(|name| football_leader_prose(&field(event, &format!("{side_name}_{name}")), &name.replace("_leader", "")))
        .collect();
    let leader_sentence = leaders_sentence(&leaders);
    [format!("{text}."), leader_sentence].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

fn basketball_sentence(event: &Event, side_name: &str) -> String {
    let team = side(event, side_name);
    let mut text = record_intro(
        &team_subject(team),
        &field(event, &format!("{side_name}_team_record")),
        &field(event, &format!("{side_name}_last_five")),
    );
    let scored = field(event, &format!("{side_name}_team_ppg"));
    let allowed = field(event, &format!("{side_name}_points_allowed_per_game"));
    if !scored.is_empty() {
        text.push_str(&format!(", averaging {} points", clean_number(&scored)));
        if !allowed.is_empty() {
            text.push_str(&format!(" while allowing {} per game", clean_number(&allowed)));
        } else {
            text.push_str(" per game");
        }
    } else if !allowed.is_empty() {
        text.push_str(&format!(", allowing {} points per game", clean_number(&allowed)));
    }
    let leaders: Vec<String> = ["points_leader", "rebounds_leader", "assists_leader"]
        .iter()
        .map(|name| field(event, &format!("{side_name}_{name}")))
        .collect();
    let leader_sentence = leaders_sentence(&leaders);
    [format!("{text}."), leader_sentence].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// Builds source-grounded prose for supported sports, or returns empty.
#[must_use]
pub fn build_generated_preview(event: Option<&Event>) -> String {
    if !has_generated_preview_detail(event) {
        return String::new();
    }
    let Some(event) = event else {
        return String::new();
    };
    if !supported(event) {
        return base_sentence(event);
    }
    let render: fn(&Event, &str) -> String = match event.sport.as_str() {
        "baseball" => baseball_sentence,
        "football" => football_sentence,
        "basketball" => basketball_sentence,
        _ => return base_sentence(event),
    };
    [base_sentence(event), render(event, "away"), render(event, "home")]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `{generated_preview}`.
pub fn preview_variable(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    build_generated_preview(util::event(game))
}

fn public_field(game: Option<&GameContext>, name: &str) -> String {
    util::event(game).map(|event| field(event, name)).unwrap_or_default()
}

/// `{week}`.
pub fn week(_: &TemplateContext, game: Option<&GameContext>, _: &RenderSettings) -> String {
    util::event(game).and_then(|event| event.week).map(|week| week.to_string()).unwrap_or_default()
}

/// `{home_total_yards_per_game}`.
pub fn home_total_yards_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "home_total_yards_per_game")
}

/// `{away_total_yards_per_game}`.
pub fn away_total_yards_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "away_total_yards_per_game")
}

/// `{home_rushing_yards_per_game}`.
pub fn home_rushing_yards_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "home_rushing_yards_per_game")
}

/// `{away_rushing_yards_per_game}`.
pub fn away_rushing_yards_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "away_rushing_yards_per_game")
}

/// `{home_points_allowed_per_game}`.
pub fn home_points_allowed_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "home_points_allowed_per_game")
}

/// `{away_points_allowed_per_game}`.
pub fn away_points_allowed_per_game(ctx: &TemplateContext, game: Option<&GameContext>, s: &RenderSettings) -> String {
    let _ = (ctx, s);
    public_field(game, "away_points_allowed_per_game")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::testing::{event, team, with_venue};

    #[test]
    fn a_bare_event_has_no_generated_preview() {
        let ev = event(
            team("1", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            team("2", "Chicago Bears", "Bears", "CHI", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        assert!(!has_generated_preview_detail(Some(&ev)));
        assert_eq!(build_generated_preview(Some(&ev)), "");
        assert_eq!(build_generated_preview(None), "");
    }

    #[test]
    fn a_football_preview_uses_record_and_form() {
        let mut ev = event(
            team("1", "Detroit Lions", "Lions", "DET", "nfl", "football"),
            team("2", "Chicago Bears", "Bears", "CHI", "nfl", "football"),
            "nfl",
            "football",
            1_800_000_000,
        );
        with_venue(&mut ev, "Ford Field", "Detroit", "MI");
        ev.home_team_record = "10-2".into();
        ev.week = Some(3);
        assert!(has_generated_preview_detail(Some(&ev)));
        assert_eq!(
            build_generated_preview(Some(&ev)),
            "The Bears visit the Lions at Ford Field for a Week 3 matchup. Chicago. Detroit enters at 10-2."
        );
    }

    #[test]
    fn a_non_supported_sport_gets_the_matchup_sentence() {
        let mut ev = event(
            team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball"),
            team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        with_venue(&mut ev, "TD Garden", "Boston", "MA");
        ev.week = Some(1);
        assert!(has_generated_preview_detail(Some(&ev)));
        assert_eq!(build_generated_preview(Some(&ev)), "The Pistons visit the Celtics at TD Garden. Detroit. Boston.");
    }

    #[test]
    fn leaders_are_grouped_by_athlete() {
        assert_eq!(
            leaders_sentence(&["Jared Goff — 3,500 PASS YDS".into()]),
            "Jared Goff leads the team with 3,500 PASS YDS."
        );
    }
}
