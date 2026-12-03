//! Naming conventions used by the prose variables.
//!
//! Club and franchise teams take a definite article ("the Detroit Pistons"),
//! national teams and individual competitors do not ("Netherlands", "Carlos
//! Alcaraz"). Soccer clubs are proper nouns in the match register and never
//! take one. Matchups follow each sport's convention: the visitor first with
//! `@` for US team sports, the home side first with `v` for soccer, rugby and
//! cricket, and the provider's title order for individual sports.

/// ESPN league-code fragments that identify national-team competitions.
const NATIONAL_LEAGUE_FRAGMENTS: &[&str] = &[
    "fifa.",
    "uefa.euro",
    "uefa.nations",
    "uefa.wnations",
    "conmebol.america",
    "concacaf.gold",
    "concacaf.nations",
    "afc.asian",
    "caf.nations",
    ".friendly",
    "worldq",
];

/// Club competitions whose slugs would otherwise match a national fragment.
const CLUB_LEAGUE_EXCEPTIONS: &[&str] = &["fifa.cwc"];

/// Exact league codes that are national-team competitions in other sports.
const NATIONAL_LEAGUE_CODES: &[&str] = &["itm"];

/// Sports where the competitor is a person or pairing.
const INDIVIDUAL_SPORTS: &[&str] = &["tennis", "mma", "boxing", "racing", "golf"];

/// Tournament-name words that read as ordinary nouns and take "the".
const TOURNAMENT_ARTICLE_WORDS: &[&str] = &[
    "open",
    "championship",
    "championships",
    "cup",
    "masters",
    "classic",
    "invitational",
    "finals",
    "series",
    "games",
    "grand",
    "tour",
];

/// Sports whose matchup convention is "away at home".
const AT_SPORTS: &[&str] = &["football", "basketball", "baseball", "hockey"];

/// Sports whose matchup convention lists the home side first.
const HOME_FIRST_SPORTS: &[&str] = &["soccer", "rugby", "cricket", "australian-football"];

/// How a matchup orders its two sides.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MatchupOrder {
    /// Follow the sport's convention.
    #[default]
    Auto,
    /// The visitor is named first whatever the sport.
    AwayFirst,
    /// The home side is named first whatever the sport.
    HomeFirst,
}

impl MatchupOrder {
    /// Parses the setting value; unknown text reads as [`Self::Auto`].
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "home_first" => Self::HomeFirst,
            "away_first" => Self::AwayFirst,
            _ => Self::Auto,
        }
    }
}

fn contains_fragment(code: &str, fragments: &[&str]) -> bool {
    fragments.iter().any(|fragment| code.contains(fragment))
}

/// True when the league is a national-team competition.
#[must_use]
pub fn is_national_team_league(league: Option<&str>) -> bool {
    let code = league.unwrap_or("").to_ascii_lowercase();
    if code.is_empty() {
        return false;
    }
    if NATIONAL_LEAGUE_CODES.contains(&code.as_str()) {
        return true;
    }
    if contains_fragment(&code, CLUB_LEAGUE_EXCEPTIONS) {
        return false;
    }
    contains_fragment(&code, NATIONAL_LEAGUE_FRAGMENTS)
}

/// True when a team of this league and sport takes a definite article.
#[must_use]
pub fn team_takes_article(league: Option<&str>, sport: Option<&str>) -> bool {
    let sport_code = sport.unwrap_or("").to_ascii_lowercase();
    if INDIVIDUAL_SPORTS.contains(&sport_code.as_str()) {
        return false;
    }
    if sport_code == "soccer" {
        return false;
    }
    !is_national_team_league(league)
}

/// `name` with the Gracenote-convention article: "the Detroit Pistons",
/// "Netherlands". The article is lowercase; the resolver capitalizes it when
/// it opens the rendered text.
#[must_use]
pub fn team_with_article(name: &str, league: Option<&str>, sport: Option<&str>) -> String {
    if name.is_empty() {
        return String::new();
    }
    if has_article(name) {
        return name.to_string();
    }
    if team_takes_article(league, sport) {
        format!("the {name}")
    } else {
        name.to_string()
    }
}

fn has_article(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.starts_with("the ")
}

/// Splits a leading article off a named team, keeping its case.
fn split_article(named: &str) -> Option<(&str, &str)> {
    ["the ", "The "].iter().find_map(|prefix| named.strip_prefix(*prefix).map(|rest| (&named[..prefix.len()], rest)))
}

/// Team name with rank and article composed: "the No. 16 Commodores",
/// "the Michigan Wolverines", "No. 3 Spain", "Spain".
#[must_use]
pub fn ranked_with_article(name: &str, league: Option<&str>, sport: Option<&str>, rank: Option<i64>) -> String {
    let named = team_with_article(name, league, sport);
    let Some(rank) = rank else {
        return named;
    };
    if named.is_empty() {
        return named;
    }
    match split_article(&named) {
        Some((article, rest)) => format!("{article}No. {rank} {rest}"),
        None => format!("No. {rank} {named}"),
    }
}

/// "the US Open" / "the French Open" but "Wimbledon" / "Roland Garros".
#[must_use]
pub fn tournament_takes_article(name: &str) -> bool {
    name.to_ascii_lowercase().split_whitespace().any(|word| {
        let word = word.trim_matches(|c: char| matches!(c, '.' | ',' | '\'' | '\u{2019}'));
        TOURNAMENT_ARTICLE_WORDS.contains(&word)
    })
}

/// Tournament name with its natural article.
#[must_use]
pub fn tournament_with_article(name: &str) -> String {
    if name.is_empty() {
        return String::new();
    }
    if has_article(name) {
        return name.to_string();
    }
    if tournament_takes_article(name) {
        format!("the {name}")
    } else {
        name.to_string()
    }
}

/// Perspective-free matchup connector: "at" for US team sports, "vs."
/// otherwise. A neutral-site game always reads "vs.".
#[must_use]
pub fn matchup_connector(sport: Option<&str>, neutral_site: bool) -> &'static str {
    let away_at_home = !neutral_site && AT_SPORTS.contains(&sport.unwrap_or("").to_ascii_lowercase().as_str());
    if away_at_home {
        "at"
    } else {
        "vs."
    }
}

/// Does the matchup name the home side first?
#[must_use]
pub fn matchup_home_first(sport: Option<&str>, order: MatchupOrder) -> bool {
    match order {
        MatchupOrder::HomeFirst => true,
        MatchupOrder::AwayFirst => false,
        MatchupOrder::Auto => {
            let sport = sport.unwrap_or("").to_ascii_lowercase();
            HOME_FIRST_SPORTS.contains(&sport.as_str())
        }
    }
}

/// Sport-conventional matchup string for the `{matchup*}` variables.
#[must_use]
pub fn format_matchup(away: &str, home: &str, sport: Option<&str>, neutral_site: bool, order: MatchupOrder) -> String {
    let symbol = if matchup_connector(sport, neutral_site) == "at" { "@" } else { "v" };
    let (first, second) = if matchup_home_first(sport, order) { (home, away) } else { (away, home) };
    format!("{first} {symbol} {second}")
}

/// Surname portion of a person or pairing display name.
///
/// "Alex de Minaur" becomes "de Minaur"; a `/`-joined pairing keeps both
/// surnames ("Nys/Roger-Vasselin").
#[must_use]
pub fn surnames(name: &str) -> String {
    let parts: Vec<String> = name
        .split('/')
        .filter_map(|person| {
            let tokens: Vec<&str> = person.split_whitespace().collect();
            let surname = if tokens.len() > 1 {
                tokens[1..].join(" ")
            } else {
                tokens.first().copied().unwrap_or("").to_string()
            };
            (!surname.is_empty()).then_some(surname)
        })
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn national_team_leagues_are_recognized() {
        for code in [
            "fifa.world",
            "fifa.worldq.uefa",
            "uefa.euro",
            "uefa.nations",
            "conmebol.america",
            "concacaf.gold",
            "caf.nations",
            "fifa.friendly",
            "itm",
        ] {
            assert!(is_national_team_league(Some(code)), "{code}");
        }
        for code in ["fifa.cwc", "uefa.champions", "conmebol.libertadores", "eng.1", "nba"] {
            assert!(!is_national_team_league(Some(code)), "{code}");
        }
        assert!(!is_national_team_league(None));
    }

    #[test]
    fn the_article_rule_holds() {
        assert_eq!(team_with_article("Detroit Pistons", Some("nba"), Some("basketball")), "the Detroit Pistons");
        assert_eq!(team_with_article("Arsenal", Some("eng.1"), Some("soccer")), "Arsenal");
        assert_eq!(team_with_article("Manchester United", Some("eng.1"), Some("soccer")), "Manchester United");
        assert_eq!(team_with_article("LA Galaxy", Some("usa.1"), Some("soccer")), "LA Galaxy");
        assert_eq!(team_with_article("Netherlands", Some("fifa.world"), Some("soccer")), "Netherlands");
        assert_eq!(team_with_article("Carlos Alcaraz", Some("atp"), Some("tennis")), "Carlos Alcaraz");
        assert_eq!(team_with_article("Jon Jones", Some("ufc"), Some("mma")), "Jon Jones");
        assert_eq!(team_with_article("The Citadel Bulldogs", Some("ncaaf"), Some("football")), "The Citadel Bulldogs");
        assert_eq!(team_with_article("", Some("nba"), Some("basketball")), "");
    }

    #[test]
    fn tournaments_take_their_natural_article() {
        assert_eq!(tournament_with_article("Wimbledon"), "Wimbledon");
        assert_eq!(tournament_with_article("Roland Garros"), "Roland Garros");
        assert_eq!(tournament_with_article("US Open"), "the US Open");
        assert_eq!(tournament_with_article("Australian Open"), "the Australian Open");
        assert_eq!(tournament_with_article("Miami Masters"), "the Miami Masters");
        assert_eq!(tournament_with_article("Davis Cup"), "the Davis Cup");
        assert_eq!(tournament_with_article(""), "");
    }

    #[test]
    fn the_matchup_connector_follows_the_sport() {
        assert_eq!(matchup_connector(Some("basketball"), false), "at");
        assert_eq!(matchup_connector(Some("football"), false), "at");
        assert_eq!(matchup_connector(Some("soccer"), false), "vs.");
        assert_eq!(matchup_connector(Some("tennis"), false), "vs.");
        assert_eq!(matchup_connector(Some("mma"), false), "vs.");
        assert_eq!(matchup_connector(Some("basketball"), true), "vs.");
        assert_eq!(matchup_connector(Some("football"), true), "vs.");
        assert_eq!(matchup_connector(Some("soccer"), true), "vs.");
    }

    #[test]
    fn matchups_follow_the_sport_and_the_order_setting() {
        assert_eq!(format_matchup("Bears", "Lions", Some("football"), false, MatchupOrder::Auto), "Bears @ Lions");
        assert_eq!(
            format_matchup("Liverpool", "Ipswich Town", Some("soccer"), false, MatchupOrder::Auto),
            "Ipswich Town v Liverpool"
        );
        assert_eq!(
            format_matchup("Miami", "Ohio State", Some("football"), true, MatchupOrder::Auto),
            "Miami v Ohio State"
        );
        assert_eq!(format_matchup("Sinner", "Alcaraz", Some("tennis"), false, MatchupOrder::Auto), "Sinner v Alcaraz");
        assert_eq!(format_matchup("Bears", "Lions", Some("football"), false, MatchupOrder::HomeFirst), "Lions @ Bears");
        assert_eq!(format_matchup("Bears", "Lions", Some("football"), false, MatchupOrder::AwayFirst), "Bears @ Lions");
        assert!(matchup_home_first(Some("rugby"), MatchupOrder::Auto));
        assert!(matchup_home_first(Some("cricket"), MatchupOrder::Auto));
        assert!(!matchup_home_first(Some("hockey"), MatchupOrder::Auto));
        assert!(!matchup_home_first(None, MatchupOrder::Auto));
    }

    #[test]
    fn ranked_names_keep_the_article() {
        assert_eq!(
            ranked_with_article("Michigan Wolverines", Some("mens-college-basketball"), Some("basketball"), Some(25)),
            "the No. 25 Michigan Wolverines"
        );
        assert_eq!(
            ranked_with_article("Michigan Wolverines", Some("mens-college-basketball"), Some("basketball"), None),
            "the Michigan Wolverines"
        );
        assert_eq!(ranked_with_article("Spain", Some("fifa.world"), Some("soccer"), Some(3)), "No. 3 Spain");
        assert_eq!(ranked_with_article("Spain", Some("fifa.world"), Some("soccer"), None), "Spain");
        assert_eq!(
            ranked_with_article("The Citadel Bulldogs", Some("college-football"), Some("football"), Some(16)),
            "The No. 16 Citadel Bulldogs"
        );
        assert_eq!(ranked_with_article("", Some("nba"), Some("basketball"), Some(5)), "");
    }

    #[test]
    fn surnames_keep_pairings() {
        assert_eq!(surnames("Alex de Minaur"), "de Minaur");
        assert_eq!(surnames("Camilo Ugo Carabelli"), "Ugo Carabelli");
        assert_eq!(surnames("Hugo Nys / Edouard Roger-Vasselin"), "Nys/Roger-Vasselin");
        assert_eq!(surnames("Alcaraz"), "Alcaraz");
    }
}
