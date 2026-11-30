//! The channel id of a team channel.
//!
//! The id is rendered from the `channel_id_format` setting, whose default is
//! `{team_name|pascal}.{league_id}` (`DetroitLions.nfl`). A template that names a
//! mixed-case token (the PascalCase team name, or the league's display name)
//! keeps its casing and only drops illegal characters; a template made of
//! lowercase tokens is slugified with dashes.

/// The default format: the PascalCase team name, a dot, the league code.
pub const DEFAULT_FORMAT: &str = "{team_name|pascal}.{league_id}";

/// PascalCase a team name, dropping non-alphanumeric separators.
///
/// Every word is capitalized the way Python's `str.capitalize` does it: the
/// first character is upper-cased, the rest lower-cased.
#[must_use]
pub fn to_pascal_case(name: &str) -> String {
    let cleaned: String =
        name.chars().filter(|character| character.is_alphanumeric() || character.is_whitespace()).collect();
    let mut out = String::with_capacity(cleaned.len());
    for word in cleaned.split_whitespace() {
        let mut characters = word.chars();
        if let Some(first) = characters.next() {
            out.extend(first.to_uppercase());
            out.extend(characters.flat_map(char::to_lowercase));
        }
    }
    out
}

/// The values a channel id template interpolates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChannelIdParts<'a> {
    pub team_name: &'a str,
    pub team_abbrev: Option<&'a str>,
    pub provider_team_id: Option<&'a str>,
    /// The league code (`nfl`).
    pub league_id: &'a str,
    /// The league's display name (`NFL`).
    pub league_display: &'a str,
    pub sport: Option<&'a str>,
}

/// Renders a channel id from `format_template`.
///
/// Supported tokens: `{team_name|pascal}` (and its legacy alias
/// `{team_name_pascal}`), `{team_abbrev}`, `{team_name}`, `{provider_team_id}`,
/// `{league_id}`, `{league}` and `{sport}`. A template that renders empty is
/// returned empty; the caller decides the fallback.
#[must_use]
pub fn render(format_template: &str, parts: &ChannelIdParts<'_>) -> String {
    let mut rendered = format_template.to_string();
    for (token, value) in [
        ("{team_name|pascal}", to_pascal_case(parts.team_name)),
        ("{team_name_pascal}", to_pascal_case(parts.team_name)),
        ("{team_abbrev}", parts.team_abbrev.unwrap_or_default().to_lowercase()),
        ("{team_name}", parts.team_name.to_lowercase().replace(' ', "-")),
        ("{provider_team_id}", parts.provider_team_id.unwrap_or_default().to_string()),
        ("{league_id}", parts.league_id.to_string()),
        ("{league}", parts.league_display.to_string()),
        ("{sport}", parts.sport.unwrap_or_default().to_lowercase()),
    ] {
        rendered = rendered.replace(token, &value);
    }
    let mixed_case = format_template.contains("{team_name|pascal}")
        || format_template.contains("{team_name_pascal}")
        || format_template.contains("{league}");
    if mixed_case {
        rendered.retain(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'));
        rendered
    } else {
        let mut slug = String::with_capacity(rendered.len());
        for character in rendered.chars() {
            if character.is_ascii_lowercase() || character.is_ascii_digit() || matches!(character, '.' | '-') {
                slug.push(character);
            } else if !slug.is_empty() {
                slug.push('-');
            }
        }
        slug.split('-').filter(|part| !part.is_empty()).collect::<Vec<_>>().join("-")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_format_matches_the_pascal_name_and_the_league_code() {
        assert_eq!(
            render(
                DEFAULT_FORMAT,
                &ChannelIdParts { team_name: "Michigan Wolverines", league_id: "ncaam", ..ChannelIdParts::default() }
            ),
            "MichiganWolverines.ncaam"
        );
        assert_eq!(
            render(
                "{team_name|pascal}.{league_id}",
                &ChannelIdParts { team_name: "Detroit Lions", league_id: "nfl", ..ChannelIdParts::default() }
            ),
            "DetroitLions.nfl"
        );
    }

    #[test]
    fn the_legacy_pascal_alias_still_works() {
        assert_eq!(
            render(
                "{team_name_pascal}.{league_id}",
                &ChannelIdParts { team_name: "Chicago Cubs", league_id: "mlb", ..ChannelIdParts::default() }
            ),
            "ChicagoCubs.mlb"
        );
    }

    #[test]
    fn a_lowercase_template_is_slugified() {
        assert_eq!(
            render(
                "{team_name}-{league_id}",
                &ChannelIdParts { team_name: "Chicago Cubs", league_id: "mlb", ..ChannelIdParts::default() }
            ),
            "chicago-cubs-mlb"
        );
        assert_eq!(
            render(
                "{team_name}-{league_id}",
                &ChannelIdParts { team_name: "  Chicago   Cubs!! ", league_id: "mlb", ..ChannelIdParts::default() }
            ),
            "chicago-cubs-mlb",
            "runs of illegal characters collapse to one dash"
        );
    }

    #[test]
    fn a_mixed_case_template_keeps_its_casing() {
        assert_eq!(
            render(
                "{league}.{team_abbrev}",
                &ChannelIdParts {
                    team_name: "Chicago Cubs",
                    team_abbrev: Some("CHC"),
                    league_display: "MLB",
                    ..ChannelIdParts::default()
                }
            ),
            "MLB.chc"
        );
    }

    #[test]
    fn all_tokens_render() {
        assert_eq!(
            render(
                "{team_name}.{team_abbrev}.{provider_team_id}.{league_id}.{sport}",
                &ChannelIdParts {
                    team_name: "Chicago Cubs",
                    team_abbrev: Some("CHC"),
                    provider_team_id: Some("16"),
                    league_id: "mlb",
                    league_display: "MLB",
                    sport: Some("Baseball"),
                }
            ),
            "chicago-cubs.chc.16.mlb.baseball"
        );
        assert_eq!(
            render(
                "{league}.{league_id}.{team_name|pascal}",
                &ChannelIdParts {
                    team_name: "Bayern München",
                    league_id: "ger.1",
                    league_display: "German Bundesliga",
                    ..ChannelIdParts::default()
                }
            ),
            "GermanBundesliga.ger.1.BayernMnchen",
            "non-ascii characters are dropped, never replaced"
        );
    }

    #[test]
    fn an_empty_render_is_reported_as_empty() {
        assert_eq!(
            render("{team_abbrev}", &ChannelIdParts { team_name: "Chicago Cubs", ..ChannelIdParts::default() }),
            "",
            "the caller decides the fallback"
        );
        assert_eq!(render("", &ChannelIdParts { team_name: "Chicago Cubs", ..ChannelIdParts::default() }), "");
    }

    #[test]
    fn pascal_case_capitalizes_each_word_and_drops_separators() {
        assert_eq!(to_pascal_case("Detroit Lions"), "DetroitLions");
        assert_eq!(to_pascal_case("  detroit   LIONS "), "DetroitLions");
        assert_eq!(to_pascal_case("St. Louis Blues"), "StLouisBlues");
        assert_eq!(to_pascal_case("44"), "44");
        assert_eq!(to_pascal_case(""), "");
    }
}
