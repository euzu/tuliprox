//! Channel group names: static, legacy sport/league, or a wildcard pattern.
//!
//! A pattern interpolates `{sport}`, `{league}`, `{league_id}`,
//! `{league_abbrev}` and `{exception_keyword}`, each optionally chained with
//! template filters (`{league|lower}`). A token whose value is unknown stays
//! literal, and a pattern that still carries a known token after resolution
//! falls back to the configured static group: a half-named group is worse than
//! the group the user picked. Tokens this plugin has no data for
//! (`{conference}`, `{division}`, `{conference_abbrev}`) always stay literal
//! and therefore always fall back.

use crate::templates::{filters, league_info};
use std::collections::BTreeMap;

/// Wildcard names the resolver understands.
pub const WILDCARDS: &[&str] = &[
    "sport",
    "league_abbrev",
    "league_id",
    "league",
    "conference_abbrev",
    "conference",
    "division",
    "exception_keyword",
];

/// The event facts a group pattern interpolates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupContext<'a> {
    pub sport: Option<&'a str>,
    pub league: Option<&'a str>,
    /// The display value of `{exception_keyword}`: the matched keyword, else
    /// the configured untagged label.
    pub exception_keyword: Option<&'a str>,
}

impl<'a> GroupContext<'a> {
    fn value(&self, name: &str) -> Option<String> {
        let non_empty = |value: &str| (!value.trim().is_empty()).then(|| value.to_string());
        match name {
            "sport" => self.sport.and_then(non_empty).map(|value| league_info::sport_display_name(&value)),
            "league" => self.league.and_then(non_empty).map(|value| league_info::league_alias(&value)),
            "league_id" => self.league.and_then(non_empty).map(|value| league_info::league_id(&value)),
            "league_abbrev" => self.league.and_then(non_empty).map(|code| league_info::league_id(&code).to_uppercase()),
            "exception_keyword" => self.exception_keyword.and_then(non_empty),
            _ => None,
        }
    }
}

/// Channel group configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSettings {
    /// `static`, the legacy `sport`/`league`, a literal group name, or a
    /// pattern carrying wildcards.
    pub mode: String,
    /// The group a static channel goes to, and the fallback of a pattern.
    pub static_group: String,
    /// Per-league override of `mode`, keyed by league code.
    pub league_overrides: BTreeMap<String, String>,
}

impl Default for GroupSettings {
    fn default() -> Self {
        Self { mode: "static".to_string(), static_group: String::new(), league_overrides: BTreeMap::new() }
    }
}

impl GroupSettings {
    /// The mode that applies to `league`.
    #[must_use]
    pub fn mode_for(&self, league: &str) -> &str {
        self.league_overrides.get(&league.trim().to_ascii_lowercase()).map_or(self.mode.as_str(), String::as_str)
    }
}

/// Whether a pattern carries `{name}`, filtered or not.
#[must_use]
pub fn pattern_uses(pattern: &str, name: &str) -> bool { tokens(pattern).any(|(token, _)| token == name) }

/// Whether text still carries a wildcard this resolver recognises.
#[must_use]
pub fn has_unresolved_wildcard(text: &str) -> bool { tokens(text).any(|(token, _)| WILDCARDS.contains(&token)) }

/// Walks `{token|filter}` spans, yielding the token name and its filter chain.
fn tokens(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        let open = rest.find('{')?;
        let after = rest.get(open + 1..)?;
        let close = after.find('}')?;
        let body = after.get(..close)?;
        rest = after.get(close + 1..)?;
        let (name, chain) = body.split_once('|').map_or((body, ""), |(name, chain)| (name, chain));
        Some((name.trim(), chain))
    })
}

fn apply_chain(value: &str, chain: &str) -> Option<String> {
    let mut value = value.to_string();
    for name in chain.split('|').map(|name| name.trim().to_ascii_lowercase()).filter(|name| !name.is_empty()) {
        value = filters::apply(&name, &value)?;
    }
    Some(value)
}

/// Interpolates the pattern's wildcards, leaving unknown tokens literal.
#[must_use]
pub fn resolve_pattern(pattern: &str, context: &GroupContext) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut rest = pattern;
    while let Some(open) = rest.find('{') {
        out.push_str(rest.get(..open).unwrap_or(""));
        let after = rest.get(open + 1..).unwrap_or("");
        let Some(close) = after.find('}') else {
            out.push('{');
            out.push_str(after);
            return out;
        };
        let body = after.get(..close).unwrap_or("");
        rest = after.get(close + 1..).unwrap_or("");
        let (name, chain) = body.split_once('|').map_or((body, ""), |(name, chain)| (name, chain));
        match context.value(name.trim()).and_then(|value| apply_chain(&value, chain)) {
            Some(value) => out.push_str(&value),
            None => {
                out.push('{');
                out.push_str(body);
                out.push('}');
            }
        }
    }
    out.push_str(rest);
    out
}

/// The group a channel goes to.
///
/// A pattern with an unresolved wildcard falls back to `static_group`, as does
/// a legacy `sport`/`league` mode without the value it needs.
#[must_use]
pub fn resolve_group(mode: &str, static_group: &str, context: &GroupContext) -> String {
    let mode = mode.trim();
    let fallback = static_group.trim().to_string();
    if mode.is_empty() || mode.eq_ignore_ascii_case("static") {
        return fallback;
    }
    if mode.eq_ignore_ascii_case("sport") {
        return context.value("sport").filter(|name| !name.is_empty()).unwrap_or(fallback);
    }
    if mode.eq_ignore_ascii_case("league") {
        return context.value("league").filter(|name| !name.is_empty()).unwrap_or(fallback);
    }
    if mode.contains('{') {
        let resolved = resolve_pattern(mode, context);
        if has_unresolved_wildcard(&resolved) {
            return fallback;
        }
        return resolved;
    }
    mode.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context<'a>() -> GroupContext<'a> {
        GroupContext { sport: Some("hockey"), league: Some("eng.1"), exception_keyword: None }
    }

    #[test]
    fn sport_and_league_tokens_resolve_to_display_names() {
        let nfl = GroupContext { sport: Some("hockey"), league: Some("nfl"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league}", &nfl), "NFL");
        assert_eq!(resolve_pattern("{sport} | {league}", &nfl), "Hockey | NFL");
        assert_eq!(resolve_pattern("{league_abbrev}", &context()), "EPL");
        assert_eq!(resolve_pattern("{league_id}", &context()), "epl");
    }

    #[test]
    fn league_codes_do_not_collapse_to_a_letter() {
        let bundesliga = GroupContext { sport: Some("soccer"), league: Some("ger.1"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league_abbrev}", &bundesliga), "BUNDESLIGA");
        let hockey =
            GroupContext { sport: Some("hockey"), league: Some("mens-college-hockey"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league}", &hockey), "NCAA Hockey");
        assert_eq!(resolve_pattern("{league_abbrev}", &hockey), "NCAAH");
        // A league the built-in table does not carry keeps its own code.
        let discovered = GroupContext { sport: Some("soccer"), league: Some("swe.2"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league_id}", &discovered), "swe.2");
        assert_eq!(resolve_pattern("{league_abbrev}", &discovered), "SWE.2");
    }

    #[test]
    fn all_three_league_tokens_resolve_side_by_side() {
        let nfl = GroupContext { sport: Some("football"), league: Some("nfl"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league}|{league_abbrev}|{league_id}", &nfl), "NFL|NFL|nfl");
    }

    #[test]
    fn a_filter_chain_applies_left_to_right() {
        let nfl = GroupContext { sport: Some("football"), league: Some("nfl"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league_abbrev|lower}", &nfl), "nfl");
        assert_eq!(resolve_pattern("{league|slug}", &nfl), "nfl");
        assert_eq!(resolve_pattern("{sport|upper}", &nfl), "FOOTBALL");
    }

    #[test]
    fn an_unknown_filter_leaves_the_token_literal() {
        let nfl = GroupContext { sport: Some("football"), league: Some("nfl"), exception_keyword: None };
        assert_eq!(resolve_pattern("{league|nope}", &nfl), "{league|nope}");
        assert!(has_unresolved_wildcard(&resolve_pattern("{league|nope}", &nfl)));
    }

    #[test]
    fn an_unknown_league_leaves_the_token_unresolved() {
        let empty = GroupContext::default();
        assert_eq!(resolve_pattern("{league_abbrev}", &empty), "{league_abbrev}");
        assert!(has_unresolved_wildcard(&resolve_pattern("{league_abbrev}", &empty)));
        assert_eq!(resolve_group("{league_abbrev}", "Static", &empty), "Static");
    }

    #[test]
    fn the_exception_keyword_token_resolves_or_falls_back() {
        let with_keyword =
            GroupContext { sport: Some("rugby"), exception_keyword: Some("Spanish"), ..GroupContext::default() };
        assert_eq!(resolve_group("{exception_keyword}: {sport}", "7", &with_keyword), "Spanish: Rugby");
        let no_keyword = GroupContext { league: Some("eng.1"), ..GroupContext::default() };
        assert_eq!(resolve_group("{exception_keyword}: {league}", "7", &no_keyword), "7");
    }

    #[test]
    fn static_and_legacy_modes_resolve() {
        let ctx = GroupContext { sport: Some("rugby"), league: None, exception_keyword: None };
        assert_eq!(resolve_group("static", "  Sports  ", &ctx), "Sports");
        assert_eq!(resolve_group("", "Sports", &ctx), "Sports");
        assert_eq!(resolve_group("sport", "Sports", &ctx), "Rugby");
        assert_eq!(resolve_group("league", "Sports", &ctx), "Sports");
        let with_league = GroupContext { sport: Some("soccer"), league: Some("eng.1"), exception_keyword: None };
        assert_eq!(resolve_group("league", "Sports", &with_league), "EPL");
        assert_eq!(resolve_group("Favourite Teams", "Sports", &ctx), "Favourite Teams");
    }

    #[test]
    fn pattern_uses_distinguishes_extended_tokens() {
        assert!(pattern_uses("x {league_abbrev} y", "league_abbrev"));
        assert!(!pattern_uses("x {league_abbrev} y", "league"));
        assert!(pattern_uses("x {league_id} y", "league_id"));
        assert!(!pattern_uses("x {league_id} y", "league"));
        assert!(pattern_uses("x {league} y", "league"));
        assert!(!pattern_uses("x {other} y", "league"));
    }

    #[test]
    fn per_league_overrides_are_case_insensitive() {
        let mut settings = GroupSettings::default();
        settings.league_overrides.insert("eng.1".to_string(), "Soccer | {sport}".to_string());
        assert_eq!(settings.mode_for("ENG.1"), "Soccer | {sport}");
        assert_eq!(settings.mode_for("nfl"), "static");
    }
}
