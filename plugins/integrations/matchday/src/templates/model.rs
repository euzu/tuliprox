//! The template data model and the built-in starter set.
//!
//! A template carries the field formats, the conditional rows that may win a
//! field, the programme and channel art, XMLTV metadata and the filler
//! registers. `data/templates/defaults.json` is the built-in starter set.

use crate::templates::conditions::ConditionRow;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

const DEFAULTS_JSON: &str = include_str!("../../data/templates/defaults.json");

/// What a template renders: a team channel's model or a single event's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateType {
    #[default]
    Team,
    Event,
}

/// XMLTV novelty flags for event programmes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateFlags {
    #[serde(default)]
    pub new: bool,
    #[serde(default)]
    pub live: bool,
    #[serde(default)]
    pub date: bool,
}

/// XMLTV video metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemplateVideo {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_quality")]
    pub quality: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aspect: Option<String>,
}

fn default_quality() -> String { "HDTV".to_string() }

impl Default for TemplateVideo {
    fn default() -> Self { Self { enabled: false, quality: default_quality(), aspect: None } }
}

/// One filler register (pregame, postgame or idle).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "FillerTemplateRepr")]
pub struct FillerTemplate {
    pub title: String,
    pub subtitle: Option<String>,
    pub description: Option<String>,
    pub art_url: Option<String>,
    /// Ordered cascade tried when the description resolves empty.
    pub description_fallbacks: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct FillerTemplateRepr {
    #[serde(default)]
    title: String,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    art_url: Option<String>,
    #[serde(default)]
    description_fallback: Option<String>,
    #[serde(default)]
    description_fallbacks: Vec<String>,
}

impl From<FillerTemplateRepr> for FillerTemplate {
    fn from(repr: FillerTemplateRepr) -> Self {
        let mut fallbacks = Vec::new();
        if let Some(single) = repr.description_fallback.filter(|value| !value.is_empty()) {
            fallbacks.push(single);
        }
        fallbacks.extend(repr.description_fallbacks.into_iter().filter(|value| !value.is_empty()));
        Self {
            title: repr.title,
            subtitle: repr.subtitle,
            description: repr.description,
            art_url: repr.art_url,
            description_fallbacks: fallbacks,
        }
    }
}

/// Idle overrides used when no future game is scheduled.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OffseasonTemplate {
    #[serde(default)]
    pub title_enabled: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub subtitle_enabled: bool,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub description_enabled: bool,
    #[serde(default)]
    pub description: Option<String>,
}

impl OffseasonTemplate {
    /// Whether any field override is active.
    #[must_use]
    pub fn enabled(&self) -> bool { self.title_enabled || self.subtitle_enabled || self.description_enabled }
}

/// One template, as stored and as seeded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Template {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub template_type: TemplateType,
    #[serde(default)]
    pub title_format: String,
    #[serde(default)]
    pub subtitle_template: String,
    #[serde(default)]
    pub team_channel_name: String,
    #[serde(default)]
    pub team_channel_logo_url: Option<String>,
    #[serde(default)]
    pub event_channel_name: Option<String>,
    #[serde(default)]
    pub event_channel_logo_url: Option<String>,
    #[serde(default)]
    pub program_art_url: Option<String>,
    #[serde(default = "default_duration_mode")]
    pub game_duration_mode: String,
    #[serde(default)]
    pub game_duration_override: Option<f64>,
    #[serde(default)]
    pub pregame_enabled: bool,
    #[serde(default)]
    pub postgame_enabled: bool,
    #[serde(default)]
    pub idle_enabled: bool,
    #[serde(default)]
    pub xmltv_flags: TemplateFlags,
    #[serde(default)]
    pub xmltv_video: TemplateVideo,
    #[serde(default)]
    pub xmltv_categories: Vec<String>,
    #[serde(default)]
    pub xmltv_filler_categories: Vec<String>,
    #[serde(default)]
    pub pregame_fallback: FillerTemplate,
    #[serde(default)]
    pub postgame_fallback: FillerTemplate,
    #[serde(default)]
    pub idle_content: FillerTemplate,
    #[serde(default)]
    pub idle_offseason: OffseasonTemplate,
    /// Conditional rows that may win the title, subtitle, description and art.
    #[serde(default)]
    pub conditional_descriptions: Vec<ConditionRow>,
    #[serde(default)]
    pub pregame_conditional_rows: Vec<ConditionRow>,
    #[serde(default)]
    pub postgame_conditional_rows: Vec<ConditionRow>,
    #[serde(default)]
    pub idle_conditional_rows: Vec<ConditionRow>,
}

fn default_duration_mode() -> String { "sport".to_string() }

fn parse_defaults(json: &str) -> Vec<Template> {
    serde_json::from_str::<Vec<Template>>(json).unwrap_or_else(|err| {
        tuliprox_plugin_sdk::prelude::error!("the default templates are unreadable: {err}");
        Vec::new()
    })
}

impl Template {
    /// The built-in starter set, parsed once.
    #[must_use]
    pub fn defaults() -> &'static [Template] {
        static DEFAULTS: OnceLock<Vec<Template>> = OnceLock::new();
        DEFAULTS.get_or_init(|| parse_defaults(DEFAULTS_JSON))
    }

    /// The starter template with `name`.
    #[must_use]
    pub fn default_named(name: &str) -> Option<&'static Template> {
        Self::defaults().iter().find(|template| template.name == name)
    }

    /// The programme art template.
    #[must_use]
    pub fn art(&self) -> &str { self.program_art_url.as_deref().unwrap_or("") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_starter_set_parses() {
        let defaults = Template::defaults();
        assert_eq!(defaults.len(), 10);
        let names: Vec<&str> = defaults.iter().map(|template| template.name.as_str()).collect();
        for expected in [
            "Default Team (Starter)",
            "Soccer Team (Starter)",
            "College Team (Starter)",
            "Default Event (Starter)",
            "College Event (Starter)",
            "Soccer Club Event (Starter)",
            "Combat Event (Starter)",
            "International Event (Starter)",
            "Tennis Event (Starter)",
            "Racing Event (Starter)",
        ] {
            assert!(names.contains(&expected), "{expected} missing");
        }
    }

    #[test]
    fn a_starter_keeps_its_fields_and_rows() {
        let team = Template::default_named("Default Team (Starter)").expect("starter");
        assert_eq!(team.template_type, TemplateType::Team);
        assert_eq!(team.title_format, "{gracenote_category}");
        assert_eq!(team.subtitle_template, "{team1} {at_vs} {team2}");
        assert_eq!(team.team_channel_name, "{league} | {team_name}");
        assert!(team.pregame_enabled && team.postgame_enabled && team.idle_enabled);
        assert!(team.xmltv_flags.new && team.xmltv_flags.live && team.xmltv_flags.date);
        assert_eq!(team.xmltv_categories, vec!["Sports", "{sport}", "Sports event"]);
        assert!(team.xmltv_filler_categories.is_empty());
        assert_eq!(team.pregame_fallback.title, "Coming up: {gracenote_category} at {game_time.next}");
        assert_eq!(team.pregame_fallback.description.as_deref(), Some("{game_preview.next}"));
        assert_eq!(
            team.pregame_fallback.description_fallbacks,
            vec![
                "{home_team_the.next} ({home_team_record.next}) host {away_team_the.next} ({away_team_record.next}) {today_tonight.next} at {game_time.next}."
                    .to_string()
            ]
        );
        assert_eq!(team.postgame_conditional_rows.len(), 2);
        assert_eq!(team.postgame_conditional_rows[0].condition.as_deref(), Some("has_recap"));
        assert_eq!(team.postgame_conditional_rows[0].priority, 10);
        assert_eq!(team.idle_conditional_rows.len(), 2);
        assert_eq!(team.conditional_descriptions.last().map(|row| row.priority), Some(100));
        assert!(team.idle_offseason.enabled());
    }

    #[test]
    fn event_starters_carry_the_expected_registers() {
        let event = Template::default_named("Default Event (Starter)").expect("starter");
        assert_eq!(event.template_type, TemplateType::Event);
        assert_eq!(event.event_channel_name.as_deref(), Some("{league} | {team1_abbrev}/{team2_abbrev}"));
        assert!(!event.idle_enabled);
        assert_eq!(event.postgame_fallback.description.as_deref(), Some("{event_result_text}"));

        let tennis = Template::default_named("Tennis Event (Starter)").expect("starter");
        assert_eq!(tennis.title_format, "{year} {tournament_name}");
        assert_eq!(tennis.subtitle_template, "{tennis_round} - {player1} vs. {player2}");
        assert_eq!(tennis.event_channel_name.as_deref(), Some("{player1_last} v {player2_last}"));

        let racing = Template::default_named("Racing Event (Starter)").expect("starter");
        assert_eq!(racing.subtitle_template, "{race_name}, {session_name}");
        assert_eq!(racing.program_art_url.as_deref(), Some(""));
    }

    #[test]
    fn an_unknown_name_has_no_template() {
        assert!(Template::default_named("Nope").is_none());
    }
}
