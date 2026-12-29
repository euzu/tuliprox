//! Template variable resolution.
//!
//! `{variable}` placeholders are replaced from a materialised name/value map.
//! Unknown variables stay literal so a typo is visible; known variables whose
//! data is absent render empty and the surrounding whitespace and empty
//! wrappers are cleaned up. `|filter` chains apply left to right.

use crate::templates::{
    context::{RenderSettings, TemplateContext},
    filters,
    variables::{self, SuffixRules, VariableDefinition},
};
use std::collections::BTreeMap;

/// Retired pure-transform variables that resolve forever as `base|filter`.
const LEGACY_ALIASES: &[(&str, &str, &str)] = &[
    ("team_name_pascal", "team_name", "pascal"),
    ("home_team_pascal", "home_team", "pascal"),
    ("away_team_pascal", "away_team", "pascal"),
    ("team_abbrev_lower", "team_abbrev", "lower"),
    ("home_team_abbrev_lower", "home_team_abbrev", "lower"),
    ("away_team_abbrev_lower", "away_team_abbrev", "lower"),
    ("opponent_abbrev_lower", "opponent_abbrev", "lower"),
    ("feed_team_abbrev_lower", "feed_team_abbrev", "lower"),
    ("result_lower", "result", "lower"),
    ("sport_lower", "sport", "slug"),
];

/// Resolves template text against a context.
#[derive(Debug, Clone, Default)]
pub struct TemplateResolver {
    settings: RenderSettings,
}

impl TemplateResolver {
    /// A resolver with the given render settings.
    #[must_use]
    pub fn new(settings: RenderSettings) -> Self { Self { settings } }

    /// The settings this resolver renders with.
    #[must_use]
    pub fn settings(&self) -> &RenderSettings { &self.settings }

    /// Materialises the full variable map for `ctx`.
    #[must_use]
    pub fn build_variables(&self, ctx: &TemplateContext) -> BTreeMap<String, String> {
        let mut variables = BTreeMap::new();
        for definition in variables::all() {
            self.insert_variable(&mut variables, ctx, definition);
        }
        for (key, value) in &ctx.extra_vars {
            variables.insert(key.to_ascii_lowercase(), value.clone());
        }
        variables
    }

    fn insert_variable(
        &self,
        variables: &mut BTreeMap<String, String>,
        ctx: &TemplateContext,
        definition: &VariableDefinition,
    ) {
        let rules = definition.suffix_rules;
        if rules != SuffixRules::LastOnly {
            let value = (definition.extractor)(ctx, ctx.game_context.as_ref(), &self.settings);
            variables.insert(definition.name.to_string(), value);
        }
        if matches!(rules, SuffixRules::All | SuffixRules::BaseNextOnly) {
            if let Some(game) = ctx.next_game.as_ref() {
                let value = (definition.extractor)(ctx, Some(game), &self.settings);
                variables.insert(format!("{}.next", definition.name), value);
            }
        }
        if matches!(rules, SuffixRules::All | SuffixRules::LastOnly) {
            if let Some(game) = ctx.last_game.as_ref() {
                let value = (definition.extractor)(ctx, Some(game), &self.settings);
                variables.insert(format!("{}.last", definition.name), value);
            }
        }
    }

    /// Resolves every placeholder in `template` for `ctx`.
    #[must_use]
    pub fn resolve(&self, template: &str, ctx: &TemplateContext) -> String {
        if template.is_empty() {
            return String::new();
        }
        let variables = self.build_variables(ctx);
        self.resolve_with_map(template, &variables)
    }

    /// Resolves placeholders from a pre-built variable map.
    #[must_use]
    pub fn resolve_with_map(&self, template: &str, variables: &BTreeMap<String, String>) -> String {
        let replaced = substitute(template, variables, |name| self.is_contextless_suffix(name));
        cleanup(&replaced)
    }

    /// Resolves an art/icon field and prefixes the configured base URL.
    #[must_use]
    pub fn resolve_art(&self, template: &str, ctx: &TemplateContext) -> String {
        apply_art_base_url(&self.resolve(template, ctx), &self.settings.art_base_url)
    }

    fn is_contextless_suffix(&self, name: &str) -> bool {
        let Some((base, suffix)) = name.split_once('.') else {
            return false;
        };
        if suffix != "next" && suffix != "last" {
            return false;
        }
        let Some(definition) = variables::get(base) else {
            return false;
        };
        if suffix == "next" {
            matches!(definition.suffix_rules, SuffixRules::All | SuffixRules::BaseNextOnly)
        } else {
            matches!(definition.suffix_rules, SuffixRules::All | SuffixRules::LastOnly)
        }
    }
}

/// Prefixes a relative art path with the configured base URL. Relative
/// values return empty when `base_url` is empty, so a relative starter path
/// never reaches the guide or playlist without a host. Absolute URLs pass
/// through unchanged (a leading `/` is stripped first).
#[must_use]
pub fn apply_art_base_url(value: &str, base_url: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let stripped = value.trim_start_matches('/');
    if stripped.is_empty() {
        return String::new();
    }
    if is_absolute_url(stripped) {
        return stripped.to_string();
    }
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return String::new();
    }
    format!("{base}/{stripped}")
}

fn is_absolute_url(value: &str) -> bool {
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    !scheme.is_empty()
        && scheme.chars().next().is_some_and(|ch| ch.is_ascii_alphabetic())
        && scheme.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
        && !rest.is_empty()
}

struct Token<'a> {
    raw: &'a str,
    whole: &'a str,
    next: usize,
}

fn token_at(text: &str, start: usize) -> Option<Token<'_>> {
    let bytes = text.as_bytes();
    if bytes.get(start) != Some(&b'{') {
        return None;
    }
    let mut index = start + 1;
    let name_start = index;
    if !bytes.get(index).is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_') {
        return None;
    }
    index += 1;
    while bytes.get(index).is_some_and(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'_' | b'@')) {
        index += 1;
    }
    if bytes.get(index) == Some(&b'.') {
        let suffix_start = index + 1;
        let mut suffix_end = suffix_start;
        while bytes.get(suffix_end).is_some_and(u8::is_ascii_alphabetic) {
            suffix_end += 1;
        }
        if suffix_end == suffix_start {
            return None;
        }
        index = suffix_end;
    }
    while bytes.get(index) == Some(&b'|') {
        let filter_start = index + 1;
        if !bytes.get(filter_start).is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_') {
            return None;
        }
        let mut filter_end = filter_start + 1;
        while bytes.get(filter_end).is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_') {
            filter_end += 1;
        }
        index = filter_end;
    }
    let name_end = index;
    if bytes.get(index) != Some(&b'}') {
        return None;
    }
    Some(Token { raw: text.get(name_start..name_end)?, whole: text.get(start..=index)?, next: index + 1 })
}

fn substitute<F>(template: &str, variables: &BTreeMap<String, String>, contextless: F) -> String
where
    F: Fn(&str) -> bool,
{
    let mut out = String::with_capacity(template.len());
    let mut index = 0;
    while index < template.len() {
        if template.as_bytes().get(index) == Some(&b'{') {
            if let Some(token) = token_at(template, index) {
                if let Some(value) = resolve_token(token.raw, token.whole, variables, &contextless) {
                    out.push_str(&value);
                    index = token.next;
                    continue;
                }
            }
        }
        let ch = template.get(index..).and_then(|rest| rest.chars().next()).unwrap_or('\u{fffd}');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn resolve_token<F>(raw: &str, whole: &str, variables: &BTreeMap<String, String>, contextless: &F) -> Option<String>
where
    F: Fn(&str) -> bool,
{
    let (name_part, filter_part) = raw.split_once('|').map_or((raw, ""), |(name, filters)| (name, filters));
    let name = name_part.to_ascii_lowercase();
    let mut filter_names: Vec<String> =
        filter_part.split('|').filter(|filter| !filter.is_empty()).map(str::to_ascii_lowercase).collect();

    let value = if let Some(value) = variables.get(&name) {
        value.clone()
    } else if let Some((value, implied)) = legacy_alias(&name, variables, contextless) {
        filter_names.insert(0, implied.to_string());
        value
    } else if contextless(&name) {
        String::new()
    } else {
        return None;
    };

    let mut value = value;
    for filter in &filter_names {
        match filters::apply(filter, &value) {
            Some(transformed) => value = transformed,
            None => return Some(whole.to_string()),
        }
    }
    Some(value)
}

fn legacy_alias<F>(name: &str, variables: &BTreeMap<String, String>, contextless: &F) -> Option<(String, &'static str)>
where
    F: Fn(&str) -> bool,
{
    let base = name.split_once('.').map_or(name, |(base, _)| base);
    let (_, target, filter) = LEGACY_ALIASES.iter().find(|(old, _, _)| *old == base)?;
    let real_name = name.replacen(base, target, 1);
    if let Some(value) = variables.get(&real_name) {
        return Some((value.clone(), filter));
    }
    if contextless(&real_name) {
        return Some((String::new(), filter));
    }
    None
}

/// Rewrites retired transform tokens to their `base|filter` form.
#[must_use]
pub fn rewrite_legacy_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text.as_bytes().get(index) == Some(&b'{') {
            if let Some(token) = token_at(text, index) {
                if let Some(rewritten) = rewrite_token(token.raw) {
                    out.push('{');
                    out.push_str(&rewritten);
                    out.push('}');
                    index = token.next;
                    continue;
                }
            }
        }
        let ch = text.get(index..).and_then(|rest| rest.chars().next()).unwrap_or('\u{fffd}');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn rewrite_token(raw: &str) -> Option<String> {
    let (name_part, filter_part) = raw.split_once('|').map_or((raw, ""), |(name, filters)| (name, filters));
    let (base, suffix) = name_part.split_once('.').map_or((name_part, ""), |(base, suffix)| (base, suffix));
    let (_, target, filter) = LEGACY_ALIASES.iter().find(|(old, _, _)| old.eq_ignore_ascii_case(base))?;
    let mut rewritten = String::from(*target);
    if !suffix.is_empty() {
        rewritten.push('.');
        rewritten.push_str(suffix);
    }
    rewritten.push('|');
    rewritten.push_str(filter);
    if !filter_part.is_empty() {
        rewritten.push('|');
        rewritten.push_str(filter_part);
    }
    Some(rewritten)
}

/// Removes artifacts left by empty variables.
#[must_use]
pub fn cleanup(text: &str) -> String {
    let mut text = collapse_spaces(text);
    for pattern in [" ()", "( )", "()", " []", "[ ]", "[]"] {
        text = text.replace(pattern, "");
    }
    text = collapse_spaces(&text);

    // A variable closing a sentence and resolving empty strands its full stop.
    let mut from = 0;
    while let Some(offset) = text.get(from..).and_then(|rest| rest.find(". .")) {
        let index = from + offset;
        let after = text.get(index + 3..).and_then(|rest| rest.chars().next());
        if after.is_none() || after == Some(' ') {
            text.replace_range(index..index + 3, ".");
        } else {
            from = index + 2;
        }
    }
    let mut from = 0;
    while let Some(offset) = text.get(from..).and_then(|rest| rest.find(" .")) {
        let index = from + offset;
        let after = text.get(index + 2..).and_then(|rest| rest.chars().next());
        if after.is_none() || after == Some(' ') {
            text.replace_range(index..index + 2, ".");
        } else {
            from = index + 2;
        }
    }

    let mut text = text.trim().to_string();
    if let Some(rest) = text.strip_prefix("the ") {
        text = format!("The {rest}");
    }
    // `…Game 5. the Pistons…` takes its capital; `vs. the Senators` does not.
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < text.len() {
        if text.get(index..).is_some_and(|rest| rest.starts_with(". the ")) {
            let previous: String = out.chars().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect();
            if previous != "vs" {
                out.push_str(". The ");
                index += 6;
                continue;
            }
        }
        let ch = text.get(index..).and_then(|rest| rest.chars().next()).unwrap_or('\u{fffd}');
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn collapse_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last_space = false;
    for ch in text.chars() {
        if ch == ' ' {
            if !last_space {
                out.push(ch);
            }
            last_space = true;
        } else {
            out.push(ch);
            last_space = false;
        }
    }
    out
}

/// The variable names the engine knows, for validation and pickers.
#[must_use]
pub fn known(name: &str) -> bool { variables::get(name).is_some() }

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(key, value)| ((*key).to_string(), (*value).to_string())).collect()
    }

    fn resolve(template: &str, vars: &[(&str, &str)]) -> String {
        TemplateResolver::default().resolve_with_map(template, &map(vars))
    }

    #[test]
    fn variables_and_filters_chain_left_to_right() {
        assert_eq!(resolve("{team_name|pascal|urlencode}", &[("team_name", "Detroit Tigers")]), "DetroitTigers");
        assert_eq!(resolve("{home_team|slug|upper}", &[("home_team", "St. Louis Cardinals")]), "ST-LOUIS-CARDINALS");
        assert_eq!(resolve("{team_abbrev|lower}", &[("team_abbrev", "DET")]), "det");
        assert_eq!(resolve("{team_name|upper}", &[("team_name", "Detroit Tigers")]), "DETROIT TIGERS");
    }

    #[test]
    fn art_paths_keep_a_doubles_pairing() {
        let out = resolve(
            "{away_team|pascal}/{home_team|pascal}/logo.png",
            &[("away_team", "Isabelle Haverlag / Nika Radisic"), ("home_team", "Leylah Fernandez / Janice Tjen")],
        );
        assert_eq!(out, "IsabelleHaverlag+NikaRadisic/LeylahFernandez+JaniceTjen/logo.png");
    }

    #[test]
    fn unknown_filters_and_variables_stay_literal() {
        assert_eq!(resolve("{team_name|pascal|nope}", &[("team_name", "Detroit Tigers")]), "{team_name|pascal|nope}");
        assert_eq!(resolve("{nope|urlencode}", &[("race_name", "x")]), "{nope|urlencode}");
        assert_eq!(resolve("{race_name|urlencodee}", &[("race_name", "Monaco")]), "{race_name|urlencodee}");
    }

    #[test]
    fn legacy_aliases_resolve_forever() {
        let vars = &[
            ("team_name", "Detroit Tigers"),
            ("team_abbrev", "DET"),
            ("sport", "Australian Football"),
            ("result", "W"),
            ("home_team", "St. Louis Cardinals"),
            ("opponent_abbrev.next", "MIN"),
        ];
        assert_eq!(resolve("{team_name_pascal}", vars), "DetroitTigers");
        assert_eq!(resolve("{team_abbrev_lower}", vars), "det");
        assert_eq!(resolve("{result_lower}", vars), "w");
        assert_eq!(resolve("{home_team_pascal}", vars), "StLouisCardinals");
        assert_eq!(resolve("{sport_lower}", vars), "australian-football");
        assert_eq!(resolve("{opponent_abbrev_lower.next}", vars), "min");
        assert_eq!(resolve("{team_name_pascal|urlencode}", vars), "DetroitTigers");
        assert_eq!(resolve("{nope_pascal}", vars), "{nope_pascal}");
    }

    #[test]
    fn rewrite_legacy_tokens_rewrites_only_tokens() {
        assert_eq!(rewrite_legacy_tokens("{team_name_pascal}"), "{team_name|pascal}");
        assert_eq!(rewrite_legacy_tokens("{home_team_pascal.next|urlencode}"), "{home_team.next|pascal|urlencode}");
        let text = "{team_name} vs {opponent} (pascal) {team_name|pascal}";
        assert_eq!(rewrite_legacy_tokens(text), text);
    }

    #[test]
    fn contextless_suffixes_resolve_empty_but_typos_stay() {
        assert_eq!(
            resolve("Next game: {game_date.next} at {game_time.next} vs {opponent.next}", &[("team_name", "Spurs")]),
            "Next game: at vs"
        );
        assert_eq!(resolve("Last: {final_score.last}", &[]), "Last:");
        assert_eq!(resolve("{game_tmie.next} and {not_a_var}", &[]), "{game_tmie.next} and {not_a_var}");
        assert_eq!(resolve("{matchup_combat.next}", &[]), "{matchup_combat.next}");
        assert_eq!(resolve("Next: {opponent.next}", &[("opponent.next", "Lakers")]), "Next: Lakers");
        assert_eq!(resolve("Tonight ({game_time.next})", &[]), "Tonight");
    }

    #[test]
    fn cleanup_pulls_a_stranded_full_stop_back_in() {
        for (raw, cleaned) in [
            ("at Ford Field. .", "at Ford Field."),
            ("at Ford Field. Series tied 1-1.", "at Ford Field. Series tied 1-1."),
            ("the Lions lost, 32-26 .", "The Lions lost, 32-26."),
            ("the Lions lost, 32-26 in overtime.", "The Lions lost, 32-26 in overtime."),
            ("Lions vs. Panthers", "Lions vs. Panthers"),
            ("spread of .5 points", "spread of .5 points"),
            (
                "NBA Finals - Game 5. the Pistons and the Celtics meet.",
                "NBA Finals - Game 5. The Pistons and the Celtics meet.",
            ),
            ("Next game: vs. the Ottawa Senators", "Next game: vs. the Ottawa Senators"),
        ] {
            assert_eq!(cleanup(raw), cleaned, "{raw}");
        }
    }

    #[test]
    fn empty_wrappers_and_double_spaces_are_cleaned() {
        assert_eq!(cleanup("Tonight () [] at 7"), "Tonight at 7");
        assert_eq!(cleanup("a  b   c"), "a b c");
        assert_eq!(cleanup("  padded  "), "padded");
    }

    #[test]
    fn art_base_url_prefixes_only_relative_values_and_is_idempotent() {
        assert_eq!(
            apply_art_base_url("nba/A/B/cover.png", "https://art.example"),
            "https://art.example/nba/A/B/cover.png"
        );
        assert_eq!(apply_art_base_url("https://cdn/x.png", "https://art.example"), "https://cdn/x.png");
        assert_eq!(apply_art_base_url("/https://cdn/x.png", "https://art.example"), "https://cdn/x.png");
        assert_eq!(apply_art_base_url("nba/A/B/cover.png", ""), "");
        assert_eq!(apply_art_base_url("", "https://art.example"), "");
        assert_eq!(
            apply_art_base_url(&apply_art_base_url("x.png", "https://art.example/"), "https://art.example"),
            "https://art.example/x.png"
        );
    }

    #[test]
    fn art_base_url_omits_relative_values_for_an_empty_base() {
        for base in ["", "   ", "///"] {
            assert_eq!(apply_art_base_url("nba/A/B/cover.png", base), "", "base `{base}`");
        }
    }

    #[test]
    fn art_base_url_passes_absolute_urls_through_with_an_empty_base() {
        for (value, expected) in [
            ("http://cdn.example/x.png", "http://cdn.example/x.png"),
            ("https://cdn.example/x.png", "https://cdn.example/x.png"),
            ("/https://cdn.example/x.png", "https://cdn.example/x.png"),
        ] {
            assert_eq!(apply_art_base_url(value, ""), expected, "{value}");
        }
    }

    #[test]
    fn art_base_url_joins_paths_across_slash_variants() {
        for (value, base, expected) in [
            ("nba/A/B/cover.png", "https://art.example", "https://art.example/nba/A/B/cover.png"),
            ("/nba/A/B/cover.png", "https://art.example", "https://art.example/nba/A/B/cover.png"),
            ("nba/A/B/cover.png", "https://art.example/", "https://art.example/nba/A/B/cover.png"),
            ("/nba/A/B/cover.png", "https://art.example/", "https://art.example/nba/A/B/cover.png"),
        ] {
            assert_eq!(apply_art_base_url(value, base), expected, "{value} + {base}");
        }
    }

    #[test]
    fn art_base_url_returns_empty_for_whitespace_or_slash_only_values() {
        assert_eq!(apply_art_base_url("   ", "https://art.example"), "");
        assert_eq!(apply_art_base_url("/", "https://art.example"), "");
        assert_eq!(apply_art_base_url("///", "https://art.example"), "");
    }

    #[test]
    fn resolve_art_applies_the_art_base_url() {
        use crate::templates::context::{RenderSettings, TemplateContext};

        let context = TemplateContext::default();
        let render =
            |art_base_url: &str| RenderSettings { art_base_url: art_base_url.to_string(), ..RenderSettings::default() };

        assert_eq!(TemplateResolver::new(render("")).resolve_art("nba/A/B/cover.png", &context), "");
        assert_eq!(
            TemplateResolver::new(render("https://art.example")).resolve_art("nba/A/B/cover.png", &context),
            "https://art.example/nba/A/B/cover.png"
        );
        assert_eq!(
            TemplateResolver::new(render("")).resolve_art("https://cdn.example/x.png", &context),
            "https://cdn.example/x.png"
        );
        assert_eq!(
            TemplateResolver::new(render("https://art.example")).resolve_art("https://cdn.example/x.png", &context),
            "https://cdn.example/x.png"
        );
    }

    #[test]
    fn art_path_tokens_apply_their_filters() {
        let out = resolve(
            "{league_id}/{away_team|pascal}/cover.png",
            &[("league_id", "nba"), ("away_team", "Detroit Pistons")],
        );
        assert_eq!(out, "nba/DetroitPistons/cover.png");
    }

    #[test]
    fn filters_apply_case_insensitively() {
        assert_eq!(resolve("{race_name|URLENCODE}", &[("race_name", "A B")]), "A%20B");
    }

    #[test]
    fn known_names_are_looked_up_case_insensitively() {
        assert!(known("team_name"));
        assert!(known("TEAM_NAME"));
        assert!(!known("nope"));
    }

    #[test]
    fn cleanup_removes_stranded_full_stops_after_a_decimal_point() {
        assert_eq!(cleanup("spread of .5 points ."), "spread of .5 points.");
        assert_eq!(cleanup("spread of .5 points. ."), "spread of .5 points.");
        assert_eq!(cleanup("at 3. .5 points. ."), "at 3. .5 points.");
    }
}
