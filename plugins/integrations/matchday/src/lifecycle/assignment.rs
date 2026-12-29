//! Which template an event's channel is rendered with.
//!
//! Assignments are resolved most-specific first: a league match, then a sport
//! match, then the default assignment that names neither. The caller's
//! fallback template covers the rest. Names and titles are rendered later; this
//! module only decides *which* template owns the channel, and hands the render
//! step the template's channel-name and logo fields plus its custom duration.

use crate::templates::model::Template;

/// One template assignment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateAssignment {
    /// The template's name.
    pub template: String,
    /// Sports the assignment covers; `None` means "not restricted by sport".
    pub sports: Option<Vec<String>>,
    /// Leagues the assignment covers; `None` means "not restricted by league".
    pub leagues: Option<Vec<String>>,
}

/// Why a template won.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssignmentScope {
    /// A league match on the assignment.
    League,
    /// A sport match on the assignment.
    Sport,
    /// The assignment that names neither a sport nor a league.
    Default,
    /// The caller's fallback template.
    Fallback,
}

/// The chosen template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateSelection {
    pub template: String,
    pub scope: AssignmentScope,
}

/// The render inputs the plan carries for the template step.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EventTemplate {
    pub selection: TemplateSelection,
    /// `event_channel_name`, unresolved.
    pub channel_name_format: Option<String>,
    /// `event_channel_logo_url`, unresolved.
    pub logo_template: Option<String>,
    /// The template's custom game duration in hours, when it asks for one.
    pub duration_override: Option<f64>,
}

impl Default for TemplateSelection {
    fn default() -> Self { Self { template: String::new(), scope: AssignmentScope::Default } }
}

/// The most specific assignment for an event.
#[must_use]
pub fn select_template(assignments: &[TemplateAssignment], sport: &str, league: &str) -> Option<TemplateSelection> {
    let sport = sport.trim();
    let league = league.trim();
    let contains = |values: &[String], needle: &str| {
        !needle.is_empty() && values.iter().any(|value| value.trim().eq_ignore_ascii_case(needle))
    };
    let league_match = assignments
        .iter()
        .find(|assignment| assignment.leagues.as_deref().is_some_and(|leagues| contains(leagues, league)));
    if let Some(assignment) = league_match {
        return Some(TemplateSelection { template: assignment.template.clone(), scope: AssignmentScope::League });
    }
    let sport_match = assignments
        .iter()
        .find(|assignment| assignment.sports.as_deref().is_some_and(|sports| contains(sports, sport)));
    if let Some(assignment) = sport_match {
        return Some(TemplateSelection { template: assignment.template.clone(), scope: AssignmentScope::Sport });
    }
    assignments
        .iter()
        .find(|assignment| assignment.sports.is_none() && assignment.leagues.is_none())
        .map(|assignment| TemplateSelection { template: assignment.template.clone(), scope: AssignmentScope::Default })
}

/// A template's custom duration: only `game_duration_mode = "custom"` with a
/// numeric override has an opinion.
#[must_use]
pub fn template_duration_override(template: &Template) -> Option<f64> {
    if !template.game_duration_mode.eq_ignore_ascii_case("custom") {
        return None;
    }
    template
        .game_duration_override
        .filter(|hours| crate::lifecycle::timing::positive_duration_seconds(*hours).is_some())
}

/// The event template for a sport/league pair.
///
/// The assignment wins; the caller's fallback covers an unassigned event. The
/// template itself is looked up by name so its channel-name and logo fields
/// travel with the selection. A name the catalog does not hold still selects
/// (the render step may know it), it just carries no fields.
#[must_use]
pub fn resolve_event_template(
    assignments: &[TemplateAssignment],
    templates: &[Template],
    fallback: Option<&str>,
    sport: &str,
    league: &str,
) -> Option<EventTemplate> {
    let selection = select_template(assignments, sport, league).or_else(|| {
        fallback
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(|name| TemplateSelection { template: name.to_string(), scope: AssignmentScope::Fallback })
    })?;
    let template = templates.iter().find(|template| template.name == selection.template);
    Some(EventTemplate {
        channel_name_format: template.and_then(|template| template.event_channel_name.clone()),
        logo_template: template.and_then(|template| template.event_channel_logo_url.clone()),
        duration_override: template.and_then(template_duration_override),
        selection,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assignment(template: &str, sports: Option<&[&str]>, leagues: Option<&[&str]>) -> TemplateAssignment {
        TemplateAssignment {
            template: template.to_string(),
            sports: sports.map(|sports| sports.iter().map(|sport| (*sport).to_string()).collect()),
            leagues: leagues.map(|leagues| leagues.iter().map(|league| (*league).to_string()).collect()),
        }
    }

    #[test]
    fn a_league_assignment_wins_over_a_sport_assignment() {
        let assignments = [assignment("Sport", Some(&["soccer"]), None), assignment("League", None, Some(&["eng.1"]))];
        assert_eq!(
            select_template(&assignments, "soccer", "eng.1"),
            Some(TemplateSelection { template: "League".to_string(), scope: AssignmentScope::League })
        );
    }

    #[test]
    fn a_sport_assignment_wins_over_the_default() {
        let assignments = [assignment("Default", None, None), assignment("Sport", Some(&["soccer"]), None)];
        assert_eq!(
            select_template(&assignments, "soccer", "eng.1"),
            Some(TemplateSelection { template: "Sport".to_string(), scope: AssignmentScope::Sport })
        );
    }

    #[test]
    fn the_default_assignment_names_neither_a_sport_nor_a_league() {
        let assignments = [assignment("Default", None, None)];
        assert_eq!(
            select_template(&assignments, "soccer", "eng.1"),
            Some(TemplateSelection { template: "Default".to_string(), scope: AssignmentScope::Default })
        );
        assert_eq!(
            select_template(&assignments, "soccer", "zzz.9"),
            Some(TemplateSelection { template: "Default".to_string(), scope: AssignmentScope::Default })
        );
    }

    #[test]
    fn matching_ignores_case() {
        let assignments = [assignment("League", None, Some(&["ENG.1"]))];
        assert_eq!(
            select_template(&assignments, "soccer", "eng.1").map(|selection| selection.template),
            Some("League".to_string())
        );
        assert_eq!(select_template(&assignments, "soccer", ""), None);
    }

    #[test]
    fn an_unassigned_event_has_no_selection() {
        assert_eq!(select_template(&[], "soccer", "eng.1"), None);
        assert_eq!(select_template(&[assignment("X", Some(&["hockey"]), None)], "soccer", "eng.1"), None);
    }

    #[test]
    fn the_fallback_covers_an_unassigned_event() {
        let resolved = resolve_event_template(&[], &[], Some("Default Event (Starter)"), "soccer", "eng.1");
        assert_eq!(
            resolved.map(|template| template.selection),
            Some(TemplateSelection {
                template: "Default Event (Starter)".to_string(),
                scope: AssignmentScope::Fallback,
            })
        );
        assert!(resolve_event_template(&[], &[], None, "soccer", "eng.1").is_none());
    }

    #[test]
    fn the_selected_template_carries_its_render_fields() {
        let assignments = [assignment("Soccer Club Event (Starter)", None, Some(&["eng.1"]))];
        let some_template = Template::default_named("Soccer Club Event (Starter)").expect("starter");
        let templates = [some_template.clone()];
        let resolved = resolve_event_template(&assignments, &templates, None, "soccer", "eng.1").expect("a selection");
        assert_eq!(resolved.channel_name_format, some_template.event_channel_name);
        assert_eq!(resolved.logo_template, some_template.event_channel_logo_url);
        assert_eq!(resolved.duration_override, None);
    }

    #[test]
    fn only_a_custom_duration_has_an_opinion() {
        let mut template = Template::default_named("Default Event (Starter)").expect("starter").clone();
        template.game_duration_mode = "sport".to_string();
        template.game_duration_override = Some(11.0);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_mode = "custom".to_string();
        assert_eq!(template_duration_override(&template), Some(11.0));
        template.game_duration_override = None;
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(0.0);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(0.0001);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(-1.0);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(f64::NAN);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(f64::INFINITY);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(1e308);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(f64::MAX);
        assert_eq!(template_duration_override(&template), None);
        template.game_duration_override = Some(0.5);
        assert_eq!(template_duration_override(&template), Some(0.5));
    }
}
