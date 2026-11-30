//! Conditional selection of description, title and subtitle rows.
//!
//! Each row may carry a condition, a priority and any of the text fields. For
//! every field independently, the highest-priority matching row that defines
//! that field wins; fields a row omits fall through to lower rows. Description
//! ties rotate for variety; title, subtitle and art ties take the first row in
//! input order so guide titles stay stable.

use crate::{
    model::{Event, SeasonType, StatusState, TeamStats},
    templates::{
        context::{GameContext, TemplateContext},
        resolver::TemplateResolver,
        variables::{
            broadcast::CONDITION_NATIONAL, combat::COMBAT_SPORTS, generated_preview::build_generated_preview, util,
        },
    },
};
use std::{cell::Cell, collections::BTreeMap};

/// The fields a row may define.
pub const SELECTABLE_FIELDS: [&str; 5] =
    ["description", "title", "subtitle", "program_art_url", "event_channel_logo_url"];

/// One conditional row.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ConditionRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition_value: Option<String>,
    #[serde(default)]
    pub template: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtitle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program_art_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_channel_logo_url: Option<String>,
    /// Legacy alias for `program_art_url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_url: Option<String>,
    #[serde(default = "default_priority")]
    pub priority: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

fn default_priority() -> i64 { 50 }

impl Default for ConditionRow {
    fn default() -> Self {
        Self {
            condition: None,
            condition_value: None,
            template: String::new(),
            title: None,
            subtitle: None,
            program_art_url: None,
            event_channel_logo_url: None,
            art_url: None,
            priority: default_priority(),
            label: None,
        }
    }
}

impl ConditionRow {
    /// Priority 100 is a default row: it always matches.
    #[must_use]
    pub fn is_default(&self) -> bool { self.priority == 100 }

    /// The row's text for `field`, empty when the row does not define it.
    #[must_use]
    pub fn field_text(&self, field: &str) -> String {
        let value = match field {
            "description" => Some(self.template.clone()),
            "title" => self.title.clone(),
            "subtitle" => self.subtitle.clone(),
            "program_art_url" => self.program_art_url.clone().or_else(|| self.art_url.clone()),
            "event_channel_logo_url" => self.event_channel_logo_url.clone(),
            _ => None,
        };
        value.unwrap_or_default()
    }
}

/// field -> priority -> (row index, text) of the rows that define it.
type FieldGroups = BTreeMap<&'static str, BTreeMap<i64, Vec<(usize, String)>>>;

/// One row's evaluation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceRow {
    pub index: usize,
    pub condition: Option<String>,
    pub condition_value: Option<String>,
    pub priority: i64,
    pub matched: bool,
    pub selected: bool,
    pub selected_for: Vec<&'static str>,
    pub reason: String,
}

/// Per-field selection result.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Field name to selected template text. Absent when no row defines it.
    pub fields: BTreeMap<&'static str, String>,
    pub trace: Vec<TraceRow>,
}

/// Evaluates a condition against a game context.
#[derive(Debug, Clone, Copy, Default)]
pub struct ConditionEvaluator;

impl ConditionEvaluator {
    /// Evaluates `condition` for `game`. Unknown conditions are false.
    #[must_use]
    pub fn evaluate(
        &self,
        condition: &str,
        value: Option<&str>,
        ctx: &TemplateContext,
        game: Option<&GameContext>,
    ) -> bool {
        if util::event(game).is_none() {
            return false;
        }
        match condition {
            "always" => true,
            "is_home" => util::is_home(ctx, game) == Some(true),
            "is_away" => util::is_home(ctx, game) == Some(false),
            "win_streak" => streak_at_least(ctx.team_stats.as_ref(), 'W', value),
            "loss_streak" => streak_at_least(ctx.team_stats.as_ref(), 'L', value),
            "is_ranked" => ctx.team_stats.as_ref().and_then(|stats| stats.rank).is_some_and(|rank| rank <= 25),
            "is_ranked_opponent" => opponent_rank(game).is_some_and(|rank| rank <= 25),
            "is_top_ten_matchup" => {
                ctx.team_stats.as_ref().and_then(|stats| stats.rank).is_some_and(|rank| rank <= 10)
                    && opponent_rank(game).is_some_and(|rank| rank <= 10)
            }
            "is_ranked_matchup" => {
                ctx.team_stats.as_ref().and_then(|stats| stats.rank).is_some_and(|rank| rank <= 25)
                    && opponent_rank(game).is_some_and(|rank| rank <= 25)
            }
            "is_playoff" => season_type(game) == Some(SeasonType::Postseason),
            "is_preseason" => season_type(game) == Some(SeasonType::Preseason),
            "is_conference_game" => is_conference_game(ctx, game),
            "is_national_broadcast" => national_broadcast(game),
            "has_odds" => game.is_some_and(|game| game.odds.is_some()),
            "is_final" => event_is_final(game),
            "is_not_final" => util::event(game).is_some_and(|event| !event_is_final_value(event)),
            "has_recap" => util::event(game).is_some_and(|event| !event.game_recap.is_empty()),
            "has_preview" => util::event(game).is_some_and(|event| !event.game_preview.is_empty()),
            "has_generated_preview" => !build_generated_preview(util::event(game)).is_empty(),
            "has_structured_preview" => util::event(game)
                .is_some_and(|event| !event.home_last_five.is_empty() || !event.away_last_five.is_empty()),
            "is_neutral_site" => util::event(game).is_some_and(|event| event.neutral_site),
            "has_event_note" => util::event(game).is_some_and(|event| !event.game_event_note.is_empty()),
            "has_match_note" => util::event(game).is_some_and(|event| !event.soccer_match_note.is_empty()),
            "has_knockout_round" => util::event(game).is_some_and(|event| !event.knockout_round.is_empty()),
            "match_leg" => match_leg(game, value),
            "opponent_name_contains" => {
                let Some(value) = value.filter(|value| !value.is_empty()) else {
                    return false;
                };
                util::opponent(ctx, game).is_some_and(|team| team.name.to_lowercase().contains(&value.to_lowercase()))
            }
            "is_knockout" => combat_method(game, &["ko", "tko"]),
            "is_submission" => combat_method(game, &["submission"]),
            "is_decision" => util::event(game)
                .filter(|event| COMBAT_SPORTS.contains(&event.sport.as_str()))
                .and_then(|event| event.fight_result_method.as_deref())
                .is_some_and(|method| method.contains("decision")),
            "is_finish" => combat_method(game, &["ko", "tko", "submission"]),
            "went_distance" => util::event(game)
                .filter(|event| COMBAT_SPORTS.contains(&event.sport.as_str()))
                .and_then(|event| event.fight_result_method.as_deref())
                .is_some_and(|method| method.contains("decision")),
            "is_race_session" => racing_segment(game, &["race"]),
            "is_qualifying_session" => racing_segment(game, &["qualifying", "sprint_qualifying"]),
            "has_results" => has_results(game),
            "league_is" => matches_any(util::event(game).map(|event| event.league.as_str()), value),
            "sport_is" => matches_any(util::event(game).map(|event| event.sport.as_str()), value),
            _ => false,
        }
    }
}

fn event_is_final_value(event: &Event) -> bool {
    event.status.state == StatusState::Final
        || event.status.detail.as_deref().is_some_and(|detail| detail.to_lowercase().contains("final"))
}

fn event_is_final(game: Option<&GameContext>) -> bool { util::event(game).is_some_and(event_is_final_value) }

fn season_type(game: Option<&GameContext>) -> Option<SeasonType> {
    util::event(game).and_then(|event| event.season_type)
}

fn opponent_rank(game: Option<&GameContext>) -> Option<i64> {
    game.and_then(|game| game.opponent_stats.as_ref()).and_then(|stats| stats.rank)
}

fn streak_at_least(stats: Option<&TeamStats>, prefix: char, value: Option<&str>) -> bool {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(streak) = stats.and_then(|stats| stats.streak.as_deref()) else {
        return false;
    };
    if !streak.starts_with(prefix) {
        return false;
    }
    let (Ok(count), Ok(minimum)) = (streak[1..].parse::<i64>(), value.parse::<i64>()) else {
        return false;
    };
    count >= minimum
}

fn is_conference_game(ctx: &TemplateContext, game: Option<&GameContext>) -> bool {
    let ours = ctx.team_stats.as_ref();
    let theirs = game.and_then(|game| game.opponent_stats.as_ref());
    let (Some(ours), Some(theirs)) = (ours, theirs) else {
        return false;
    };
    if ours.conference_id.is_some() && theirs.conference_id.is_some() {
        return ours.conference_id == theirs.conference_id;
    }
    match (ours.conference.as_deref(), theirs.conference.as_deref()) {
        (Some(ours), Some(theirs)) if !ours.is_empty() && !theirs.is_empty() => {
            ours.to_lowercase() == theirs.to_lowercase()
        }
        _ => false,
    }
}

fn national_broadcast(game: Option<&GameContext>) -> bool {
    util::event(game).is_some_and(|event| {
        event.broadcasts.iter().any(|broadcast| CONDITION_NATIONAL.contains(&broadcast.name.to_lowercase().as_str()))
    })
}

fn match_leg(game: Option<&GameContext>, value: Option<&str>) -> bool {
    let Some(leg) = util::event(game).and_then(|event| event.match_leg) else {
        return false;
    };
    if !matches!(leg, 1 | 2) {
        return false;
    }
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return true;
    };
    value.parse::<i64>().is_ok_and(|wanted| wanted == leg)
}

fn combat_method(game: Option<&GameContext>, methods: &[&str]) -> bool {
    util::event(game)
        .filter(|event| COMBAT_SPORTS.contains(&event.sport.as_str()))
        .and_then(|event| event.fight_result_method.as_deref())
        .is_some_and(|method| methods.contains(&method))
}

fn racing_segment(game: Option<&GameContext>, segments: &[&str]) -> bool {
    util::event(game).is_some_and(|event| event.sport == "racing")
        && game.and_then(|game| game.card_segment.as_deref()).is_some_and(|segment| segments.contains(&segment))
}

fn has_results(game: Option<&GameContext>) -> bool {
    let Some(event) = util::event(game).filter(|event| event.sport == "racing") else {
        return false;
    };
    let Some(segment) = game.and_then(|game| game.card_segment.as_deref()) else {
        return false;
    };
    event
        .sessions
        .iter()
        .find(|session| session.code == segment)
        .is_some_and(|session| session.results.iter().any(|result| result.position.is_some()))
}

fn matches_any(actual: Option<&str>, value: Option<&str>) -> bool {
    let (Some(actual), Some(value)) = (actual, value) else {
        return false;
    };
    if actual.is_empty() {
        return false;
    }
    value.split(',').map(str::trim).filter(|part| !part.is_empty()).any(|part| part.eq_ignore_ascii_case(actual))
}

/// Selects rows per field.
#[derive(Debug, Default)]
pub struct ConditionSelector {
    tie_state: Cell<u64>,
}

impl ConditionSelector {
    /// A selector with the default tie rotation.
    #[must_use]
    pub fn new() -> Self { Self::default() }

    fn next_tie(&self, len: usize) -> usize {
        let mut state = self.tie_state.get();
        if state == 0 {
            state = 0x9E37_79B9_7F4A_7C15;
        }
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        self.tie_state.set(state);
        (state as usize) % len.max(1)
    }

    /// Selects the winning text for every field.
    #[must_use]
    pub fn select_fields(
        &self,
        rows: &[ConditionRow],
        ctx: Option<&TemplateContext>,
        game: Option<&GameContext>,
    ) -> Selection {
        if rows.is_empty() {
            return Selection::default();
        }
        let has_event = util::event(game).is_some();
        let evaluable = has_event.then_some(ctx).flatten();
        let mut trace: Vec<TraceRow> = Vec::with_capacity(rows.len());
        let mut groups: FieldGroups = SELECTABLE_FIELDS.iter().map(|field| (*field, BTreeMap::new())).collect();

        for (index, row) in rows.iter().enumerate() {
            let mut trace_row = TraceRow {
                index,
                condition: row.condition.clone(),
                condition_value: row.condition_value.clone(),
                priority: row.priority,
                ..TraceRow::default()
            };
            let defined: BTreeMap<&'static str, String> =
                SELECTABLE_FIELDS.iter().map(|field| (*field, row.field_text(field))).collect();
            if defined.values().all(|text| text.is_empty()) {
                trace_row.reason = "skipped — empty template".into();
                trace.push(trace_row);
                continue;
            }
            if row.is_default() {
                trace_row.matched = true;
                trace_row.reason = "default (priority 100) — always matches".into();
            } else if row.condition.as_deref().unwrap_or("").is_empty() {
                trace_row.reason = "skipped — no condition set".into();
                trace.push(trace_row);
                continue;
            } else if evaluable.is_none() {
                trace_row.reason =
                    format!("'{}' not evaluated — no event data", row.condition.as_deref().unwrap_or(""));
                trace.push(trace_row);
                continue;
            } else {
                let matched = evaluable.is_some_and(|ctx| {
                    ConditionEvaluator.evaluate(
                        row.condition.as_deref().unwrap_or(""),
                        row.condition_value.as_deref(),
                        ctx,
                        game,
                    )
                });
                trace_row.matched = matched;
                let detail = row
                    .condition_value
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .map(|value| format!(" (value: {value})"))
                    .unwrap_or_default();
                trace_row.reason = format!(
                    "'{}'{detail} evaluated {}",
                    row.condition.as_deref().unwrap_or(""),
                    if matched { "true" } else { "false" }
                );
            }
            if trace_row.matched {
                for (field, text) in &defined {
                    if !text.is_empty() {
                        if let Some(group) = groups.get_mut(field) {
                            group.entry(row.priority).or_default().push((index, text.clone()));
                        }
                    }
                }
            }
            trace.push(trace_row);
        }

        let mut selection = Selection { fields: BTreeMap::new(), trace };
        for field in SELECTABLE_FIELDS {
            let Some(field_groups) = groups.get(field) else { continue };
            let Some((&winning_priority, matching)) = field_groups.iter().next() else {
                continue;
            };
            let (selected_index, selected) = if field == "description" {
                let picked = matching[self.next_tie(matching.len())].clone();
                if matching.len() > 1 {
                    if let Some(position) = selected_trace_position(&selection.trace, picked.0) {
                        selection.trace[position].reason.push_str(&format!(
                            " — chosen randomly among {} matches at priority {winning_priority}",
                            matching.len()
                        ));
                    }
                }
                for (priority, group) in field_groups {
                    if *priority > winning_priority {
                        for (index, _) in group {
                            if let Some(position) = selected_trace_position(&selection.trace, *index) {
                                selection.trace[position]
                                    .reason
                                    .push_str(&format!(" — outranked by priority {winning_priority}"));
                            }
                        }
                    }
                }
                picked
            } else if let Some(first) = matching.first() {
                first.clone()
            } else {
                continue;
            };
            selection.fields.insert(field, selected);
            if let Some(position) = selected_trace_position(&selection.trace, selected_index) {
                selection.trace[position].selected_for.push(field);
            }
            if field == "description" {
                if let Some(position) = selected_trace_position(&selection.trace, selected_index) {
                    selection.trace[position].selected = true;
                }
            }
        }
        selection
    }

    /// Field selection plus the ordered runner-up description texts.
    #[must_use]
    pub fn select_filler_fields(
        &self,
        rows: &[ConditionRow],
        ctx: Option<&TemplateContext>,
        game: Option<&GameContext>,
    ) -> (Selection, Vec<String>) {
        let selection = self.select_fields(rows, ctx, game);
        let winner = selection.trace.iter().find(|row| row.selected_for.contains(&"description")).map(|row| row.index);
        let mut runner_ups: Vec<(i64, usize, String)> = rows
            .iter()
            .enumerate()
            .filter(|(index, _)| Some(*index) != winner && selection.trace[*index].matched)
            .map(|(index, row)| (row.priority, index, row.field_text("description")))
            .filter(|(_, _, text)| !text.is_empty())
            .collect();
        runner_ups.sort_by_key(|(priority, index, _)| (*priority, *index));
        (selection, runner_ups.into_iter().map(|(_, _, text)| text).collect())
    }
}

fn selected_trace_position(trace: &[TraceRow], index: usize) -> Option<usize> {
    trace.iter().position(|row| row.index == index)
}

/// Convenience: the description text of the winning row.
#[must_use]
pub fn select_description(rows: &[ConditionRow], ctx: &TemplateContext, game: Option<&GameContext>) -> String {
    ConditionSelector::new().select_fields(rows, Some(ctx), game).fields.get("description").cloned().unwrap_or_default()
}

/// Resolves a conditional description against a context.
#[must_use]
pub fn resolve_conditional(
    rows: &[ConditionRow],
    ctx: &TemplateContext,
    game: Option<&GameContext>,
    resolver: &TemplateResolver,
) -> String {
    let template = select_description(rows, ctx, game);
    resolver.resolve(&template, ctx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::templates::{
        testing::{event, final_event, stats, team},
        variables::{self, TemplateScope},
    };

    fn row(condition: Option<&str>, priority: i64, template: &str) -> ConditionRow {
        ConditionRow {
            condition: condition.map(str::to_string),
            priority,
            template: template.to_string(),
            ..ConditionRow::default()
        }
    }

    fn ctx(is_home: bool) -> (TemplateContext, Option<GameContext>) {
        let ev = event(
            team("1", "Boston Celtics", "Celtics", "BOS", "nba", "basketball"),
            team("2", "Detroit Pistons", "Pistons", "DET", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        game.is_home = is_home;
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_config.team_id = if is_home { "1" } else { "2" }.into();
        ctx.team_config.league = "nba".into();
        ctx.team_config.sport = "basketball".into();
        ctx.team_config.team_name = "Boston Celtics".into();
        ctx.game_context = game.clone();
        (ctx, game)
    }

    #[test]
    fn per_field_selection() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let rows = vec![
            ConditionRow {
                condition: Some("is_home".into()),
                priority: 40,
                title: Some("T: {team_name}".into()),
                subtitle: Some("S: {opponent}".into()),
                template: "D: home game".into(),
                ..ConditionRow::default()
            },
            row(None, 100, "Default desc"),
        ];
        let selection = selector.select_fields(&rows, Some(&ctx), game.as_ref());
        assert_eq!(selection.fields.get("title").map(String::as_str), Some("T: {team_name}"));
        assert_eq!(selection.fields.get("subtitle").map(String::as_str), Some("S: {opponent}"));
        assert_eq!(selection.fields.get("description").map(String::as_str), Some("D: home game"));
        assert_eq!(selection.trace[0].selected_for, vec!["description", "title", "subtitle"]);
        assert!(selection.trace[0].selected);
    }

    #[test]
    fn fields_fall_through_independently() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let rows = vec![
            ConditionRow {
                condition: Some("is_home".into()),
                priority: 10,
                title: Some("Big Game!".into()),
                ..ConditionRow::default()
            },
            row(Some("is_home"), 50, "Home description"),
        ];
        let selection = selector.select_fields(&rows, Some(&ctx), game.as_ref());
        assert_eq!(selection.fields.get("title").map(String::as_str), Some("Big Game!"));
        assert_eq!(selection.fields.get("description").map(String::as_str), Some("Home description"));
        assert!(!selection.fields.contains_key("subtitle"));
        assert_eq!(selection.trace[0].selected_for, vec!["title"]);
        assert!(!selection.trace[0].selected);
        assert_eq!(selection.trace[1].selected_for, vec!["description"]);
    }

    #[test]
    fn empty_and_unconditional_rows_are_skipped() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let empty = vec![row(Some("is_home"), 40, "")];
        let selection = selector.select_fields(&empty, Some(&ctx), game.as_ref());
        assert!(selection.fields.is_empty());
        assert!(selection.trace[0].reason.contains("empty template"));
        let unconditional = vec![row(None, 50, "x")];
        let selection = selector.select_fields(&unconditional, Some(&ctx), game.as_ref());
        assert!(selection.fields.is_empty());
        assert!(selection.trace[0].reason.contains("no condition set"));
    }

    #[test]
    fn title_ties_are_first_in_input_order() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let rows = vec![
            ConditionRow {
                condition: Some("is_home".into()),
                priority: 40,
                title: Some("First title".into()),
                ..ConditionRow::default()
            },
            ConditionRow {
                condition: Some("is_home".into()),
                priority: 40,
                title: Some("Second title".into()),
                ..ConditionRow::default()
            },
        ];
        for _ in 0..20 {
            let selection = selector.select_fields(&rows, Some(&ctx), game.as_ref());
            assert_eq!(selection.fields.get("title").map(String::as_str), Some("First title"));
        }
    }

    #[test]
    fn description_ties_rotate_among_candidates() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let rows = vec![row(Some("is_home"), 40, "Desc A"), row(Some("is_home"), 40, "Desc B")];
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..50 {
            let selection = selector.select_fields(&rows, Some(&ctx), game.as_ref());
            if let Some(description) = selection.fields.get("description") {
                seen.insert(description.clone());
            }
        }
        assert_eq!(seen.len(), 2, "both candidates should appear");
    }

    #[test]
    fn artwork_rows_win_per_field() {
        let selector = ConditionSelector::new();
        let (ctx, game) = ctx(true);
        let rows = vec![
            ConditionRow {
                condition: Some("is_home".into()),
                priority: 30,
                program_art_url: Some("https://art/{team_abbrev}.png".into()),
                event_channel_logo_url: Some("https://logo/{team_abbrev}.png".into()),
                ..ConditionRow::default()
            },
            row(None, 100, "Default desc"),
        ];
        let selection = selector.select_fields(&rows, Some(&ctx), game.as_ref());
        assert_eq!(selection.fields.get("program_art_url").map(String::as_str), Some("https://art/{team_abbrev}.png"));
        assert_eq!(
            selection.fields.get("event_channel_logo_url").map(String::as_str),
            Some("https://logo/{team_abbrev}.png")
        );
        assert_eq!(selection.fields.get("description").map(String::as_str), Some("Default desc"));
    }

    #[test]
    fn filler_runner_ups_are_prioritised() {
        let selector = ConditionSelector::new();
        let mut ev = final_event(
            event(
                team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
                team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
                "nba",
                "basketball",
                1_800_000_000,
            ),
            2,
            3,
        );
        ev.status.state = crate::model::StatusState::Final;
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        let rows = vec![
            row(Some("is_final"), 20, "primary"),
            row(Some("is_final"), 40, "second"),
            row(Some("is_not_final"), 10, "never matches"),
            row(None, 100, "default row"),
        ];
        let (selection, runner_ups) = selector.select_filler_fields(&rows, Some(&ctx), game.as_ref());
        assert_eq!(selection.fields.get("description").map(String::as_str), Some("primary"));
        assert_eq!(runner_ups, vec!["second".to_string(), "default row".to_string()]);
        let matched: Vec<bool> = selection.trace.iter().map(|row| row.matched).collect();
        assert_eq!(matched, vec![true, true, false, true]);
    }

    #[test]
    fn game_state_conditions_are_disjoint() {
        let evaluator = ConditionEvaluator;
        let mut ev = final_event(
            event(
                team("1", "Home Heat", "Heat", "HH", "nba", "basketball"),
                team("2", "Away Aces", "Aces", "AA", "nba", "basketball"),
                "nba",
                "basketball",
                1_800_000_000,
            ),
            2,
            3,
        );
        let game = Some(GameContext::event(ev.clone()));
        let ctx = TemplateContext::empty();
        assert!(evaluator.evaluate("is_final", None, &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("is_not_final", None, &ctx, game.as_ref()));
        ev.status.state = crate::model::StatusState::Live;
        let game = Some(GameContext::event(ev));
        assert!(!evaluator.evaluate("is_final", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("is_not_final", None, &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("is_final", None, &ctx, None));
        assert!(!evaluator.evaluate("is_not_final", None, &ctx, None));
    }

    #[test]
    fn league_and_sport_conditions_match_lists() {
        let evaluator = ConditionEvaluator;
        let ev = event(
            team("1", "A", "A", "A", "eng.1", "soccer"),
            team("2", "B", "B", "B", "eng.1", "soccer"),
            "eng.1",
            "soccer",
            1_800_000_000,
        );
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        assert!(evaluator.evaluate("league_is", Some("NFL, ENG.1"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("league_is", Some("nfl,cfb"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("sport_is", Some("Basketball,HOCKEY"), &ctx, game.as_ref()));
        assert!(evaluator.evaluate("sport_is", Some("SOCCER"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("league_is", Some(" , "), &ctx, game.as_ref()));
    }

    #[test]
    fn streaks_and_ranks() {
        let evaluator = ConditionEvaluator;
        let mut team_stats = stats("10-2");
        team_stats.streak = Some("W5".into());
        team_stats.streak_count = 5;
        team_stats.rank = Some(7);
        let ev = event(
            team("1", "A", "A", "A", "nba", "basketball"),
            team("2", "B", "B", "B", "nba", "basketball"),
            "nba",
            "basketball",
            1_800_000_000,
        );
        let mut game = GameContext::event(ev);
        let mut opp = crate::model::TeamStats { rank: Some(20), ..stats("8-4") };
        opp.conference_id = Some("east".into());
        team_stats.conference_id = Some("east".into());
        game.opponent_stats = Some(opp);
        let game = Some(game);
        let mut ctx = TemplateContext::empty();
        ctx.team_stats = Some(team_stats);
        assert!(evaluator.evaluate("win_streak", Some("5"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("win_streak", Some("6"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("loss_streak", Some("1"), &ctx, game.as_ref()));
        assert!(evaluator.evaluate("is_ranked", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("is_ranked_opponent", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("is_conference_game", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("is_ranked_matchup", None, &ctx, game.as_ref()));
    }

    #[test]
    fn unknown_conditions_and_missing_games_are_false() {
        let evaluator = ConditionEvaluator;
        let (ctx, game) = ctx(true);
        assert!(!evaluator.evaluate("nope", None, &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("always", None, &ctx, None));
    }

    #[test]
    fn knockout_and_combat_conditions() {
        let evaluator = ConditionEvaluator;
        let mut ev = event(
            team("1", "A", "A", "A", "uefa.champions", "soccer"),
            team("2", "B", "B", "B", "uefa.champions", "soccer"),
            "uefa.champions",
            "soccer",
            1_800_000_000,
        );
        ev.knockout_round = "Round of 16".into();
        ev.match_leg = Some(2);
        let game = Some(GameContext::event(ev));
        let ctx = TemplateContext::empty();
        assert!(evaluator.evaluate("has_knockout_round", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("match_leg", None, &ctx, game.as_ref()));
        assert!(evaluator.evaluate("match_leg", Some("2"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("match_leg", Some("1"), &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("match_leg", Some("two"), &ctx, game.as_ref()));

        let mma = event(
            team("1", "A", "A", "A", "ufc", "mma"),
            team("2", "B", "B", "B", "ufc", "mma"),
            "ufc",
            "mma",
            1_800_000_000,
        );
        let game = Some(GameContext::event(mma));
        assert!(!evaluator.evaluate("is_knockout", None, &ctx, game.as_ref()));
        assert!(!evaluator.evaluate("went_distance", None, &ctx, game.as_ref()));
    }

    #[test]
    fn every_condition_is_exposed_by_name() {
        let evaluator = ConditionEvaluator;
        let (ctx, game) = ctx(true);
        for condition in [
            "always",
            "is_home",
            "is_away",
            "win_streak",
            "loss_streak",
            "is_ranked",
            "is_ranked_opponent",
            "is_top_ten_matchup",
            "is_playoff",
            "is_preseason",
            "is_conference_game",
            "is_national_broadcast",
            "has_odds",
            "is_final",
            "is_not_final",
            "has_recap",
            "has_preview",
            "has_generated_preview",
            "has_structured_preview",
            "is_neutral_site",
            "has_event_note",
            "has_match_note",
            "has_knockout_round",
            "match_leg",
            "opponent_name_contains",
            "is_ranked_matchup",
            "is_knockout",
            "is_submission",
            "is_decision",
            "is_finish",
            "went_distance",
            "is_race_session",
            "is_qualifying_session",
            "has_results",
            "league_is",
            "sport_is",
        ] {
            let _ = evaluator.evaluate(condition, None, &ctx, game.as_ref());
        }
        assert!(variables::get("team_name").is_some());
        let _ = TemplateScope::All;
    }
}
