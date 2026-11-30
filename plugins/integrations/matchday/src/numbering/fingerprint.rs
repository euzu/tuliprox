//! The layout signature of the numbering settings.
//!
//! Only a full re-layout re-grids channels in the sticky modes; a changed
//! setting therefore stays ineffective until the next one. The plan of a
//! destination stores this signature, and the next run arms a one-shot
//! re-layout when it differs. The signature covers every setting that shapes
//! placement — range, stability, spacing, order, priorities and pins — and
//! leaves out the daily-reset clock, which does not change a layout.

use super::{ChannelKind, ChannelOrderMode, NumberingSettings, PinScope, PriorityScope, StabilityMode};
use sha2::{Digest, Sha256};

fn scope_name(scope: PinScope) -> &'static str {
    match scope {
        PinScope::Team => "team",
        PinScope::League => "league",
        PinScope::Sport => "sport",
    }
}

fn stability_name(mode: StabilityMode) -> &'static str {
    match mode {
        StabilityMode::Compact => "compact",
        StabilityMode::Gap => "gap",
        StabilityMode::Strict => "strict",
    }
}

fn order_name(mode: ChannelOrderMode) -> &'static str {
    match mode {
        ChannelOrderMode::SportLeague => "sport_league",
        ChannelOrderMode::StartTime => "start_time",
    }
}

fn priority_scope_name(scope: PriorityScope) -> &'static str {
    match scope {
        PriorityScope::All => "all",
        PriorityScope::Sport => "sport",
        PriorityScope::League => "league",
    }
}

fn channel_kind_name(kind: ChannelKind) -> &'static str {
    match kind {
        ChannelKind::Team => "team",
        ChannelKind::Event => "event",
    }
}

fn push_line(out: &mut String, name: &str, value: impl std::fmt::Display) {
    let value = value.to_string();
    out.push_str(name);
    out.push('=');
    out.push_str(&value);
    out.push('\n');
}

fn push_optional(out: &mut String, name: &str, value: Option<&str>) { push_line(out, name, value.unwrap_or("")); }

fn push_pins(out: &mut String, settings: &NumberingSettings) {
    for (index, pin) in settings.pins.iter().enumerate() {
        let prefix = format!("pin.{index}");
        push_line(out, &format!("{prefix}.scope"), scope_name(pin.scope));
        push_line(out, &format!("{prefix}.sport"), pin.sport.trim().to_ascii_lowercase());
        push_optional(out, &format!("{prefix}.league"), pin.league_code.as_deref());
        push_optional(out, &format!("{prefix}.team"), pin.team_name.as_deref());
        push_line(out, &format!("{prefix}.start"), pin.start);
        push_line(out, &format!("{prefix}.end"), pin.end.map_or_else(|| "-".to_string(), |end| end.to_string()));
        push_optional(out, &format!("{prefix}.label"), pin.label.as_deref());
        push_line(out, &format!("{prefix}.sort_order"), pin.sort_order);
        push_line(out, &format!("{prefix}.enabled"), pin.enabled);
        push_optional(out, &format!("{prefix}.season"), pin.season_type.as_deref());
        push_line(out, &format!("{prefix}.segments"), pin.segments.join(","));
        push_optional(out, &format!("{prefix}.keyword"), pin.keyword.as_deref());
        push_optional(out, &format!("{prefix}.kind"), pin.channel_kind.map(channel_kind_name));
        push_optional(out, &format!("{prefix}.group_mode"), pin.channel_group_mode.as_deref());
        push_optional(out, &format!("{prefix}.group_static"), pin.channel_group_static.as_deref());
    }
}

/// A stable signature of every numbering setting that shapes the layout.
///
/// Two runs with the same signature place the same channels in the same
/// numbers; a changed signature asks for one full re-layout.
#[must_use]
pub fn settings_fingerprint(settings: &NumberingSettings) -> String {
    let mut text = String::new();
    push_line(&mut text, "range_start", settings.range_start);
    push_line(&mut text, "range_end", settings.range_end.map_or_else(|| "-".to_string(), |end| end.to_string()));
    push_line(&mut text, "stability", stability_name(settings.stability));
    push_line(&mut text, "gap_size", settings.gap_size);
    push_line(&mut text, "order", order_name(settings.order));
    for (sport, priority) in &settings.sport_order {
        push_line(&mut text, &format!("sport_order.{sport}"), priority);
    }
    for ((sport, league), priority) in &settings.league_order {
        push_line(&mut text, &format!("league_order.{sport}|{league}"), priority);
    }
    for team in &settings.priority_teams {
        push_line(
            &mut text,
            "priority_team",
            format!(
                "{}|{}|{}",
                team.sport.trim().to_ascii_lowercase(),
                team.team_name.trim().to_ascii_lowercase(),
                priority_scope_name(team.scope)
            ),
        );
    }
    push_pins(&mut text, settings);
    for ((league, keyword), key) in &settings.race_feed_keys {
        push_line(&mut text, &format!("race_feed.{league}|{keyword}"), key);
    }
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().take(8).map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::numbering::{NumberingPin, PriorityTeam};

    fn pin(start: i64) -> NumberingPin {
        NumberingPin {
            scope: PinScope::League,
            sport: "basketball".to_string(),
            league_code: Some("nba".to_string()),
            start,
            ..NumberingPin::default()
        }
    }

    #[test]
    fn the_signature_is_stable_for_equal_settings() {
        let settings = NumberingSettings { gap_size: 5, ..NumberingSettings::default() };
        assert_eq!(settings_fingerprint(&settings), settings_fingerprint(&settings.clone()));
        assert_eq!(settings_fingerprint(&settings).len(), 16);
    }

    #[test]
    fn every_layout_setting_changes_the_signature() {
        let base = NumberingSettings::default();
        let reference = settings_fingerprint(&base);

        let gap = NumberingSettings { gap_size: base.gap_size + 1, ..base.clone() };
        assert_ne!(settings_fingerprint(&gap), reference, "gap size");
        let stability = NumberingSettings { stability: StabilityMode::Gap, ..base.clone() };
        assert_ne!(settings_fingerprint(&stability), reference, "stability mode");
        let order = NumberingSettings { order: ChannelOrderMode::StartTime, ..base.clone() };
        assert_ne!(settings_fingerprint(&order), reference, "order mode");
        let range = NumberingSettings { range_start: base.range_start + 1, ..base.clone() };
        assert_ne!(settings_fingerprint(&range), reference, "range start");
        let pins = NumberingSettings { pins: vec![pin(900)], ..base.clone() };
        assert_ne!(settings_fingerprint(&pins), reference, "a pin");
        let priority = NumberingSettings {
            priority_teams: vec![PriorityTeam {
                sport: "basketball".to_string(),
                team_name: "Detroit Pistons".to_string(),
                scope: PriorityScope::All,
            }],
            ..base.clone()
        };
        assert_ne!(settings_fingerprint(&priority), reference, "a priority team");
    }

    #[test]
    fn a_pin_edit_changes_the_signature() {
        let before = NumberingSettings { pins: vec![pin(900)], ..NumberingSettings::default() };
        let moved = NumberingSettings { pins: vec![pin(950)], ..NumberingSettings::default() };
        assert_ne!(settings_fingerprint(&before), settings_fingerprint(&moved));
    }

    #[test]
    fn the_reset_clock_is_not_a_layout_setting() {
        let base = NumberingSettings::default();
        let later = NumberingSettings { reset_time_minutes: base.reset_time_minutes + 60, ..base.clone() };
        assert_eq!(settings_fingerprint(&later), settings_fingerprint(&base));
    }
}
