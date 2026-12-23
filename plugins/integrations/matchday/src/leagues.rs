//! The built-in league table: every league the ESPN provider can be pointed at.
//!
//! `data/leagues.json` is compiled into the plugin. It holds the ESPN rows of
//! the league seed (code, provider path, display name, sport, logos, aliases,
//! event type, EPG genre), which later versions use for matching, naming and
//! guide categories.

use crate::model::League;
use std::sync::OnceLock;
use tuliprox_plugin_sdk::prelude::*;

const LEAGUES_JSON: &str = include_str!("../data/leagues.json");

static LEAGUES: OnceLock<Vec<League>> = OnceLock::new();

/// Every known league. Parsed once; an unreadable table is logged and reads as
/// empty, so the plugin keeps loading and only its league lookups fail.
fn table() -> &'static [League] {
    LEAGUES.get_or_init(|| match serde_json::from_str::<Vec<League>>(LEAGUES_JSON) {
        Ok(leagues) => leagues,
        Err(err) => {
            error!("the built-in league table is unreadable: {err}");
            Vec::new()
        }
    })
}

/// Every known league, in seed order.
#[must_use]
pub fn all() -> &'static [League] { table() }

/// The league with `code`, compared case-insensitively.
#[must_use]
pub fn get(code: &str) -> Option<&'static League> {
    let code = code.trim();
    table().iter().find(|league| league.league_code.eq_ignore_ascii_case(code))
}

/// Where the ESPN API path for `code` starts: the sport and the league slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// The ESPN sport segment of the URL (`football`, `soccer`).
    pub sport: String,
    /// The ESPN league segment of the URL (`nfl`, `eng.1`).
    pub league: String,
}

/// The ESPN API path for `code`.
///
/// The built-in table answers first: an ESPN row splits its `sport/slug` path,
/// while a row served by another provider returns `None`. A dotted code that the
/// table does not know is a soccer slug (`eng.2`, `bra.carioca.groupa`) and
/// routes as one: ESPN spells every soccer league that way, so the sport needs
/// no table row. Any other unknown code is `None`, because a bare code (`epl`)
/// carries no sport to build the path from.
#[must_use]
pub fn route(code: &str) -> Option<Route> { route_in(table(), code) }

pub(crate) fn route_in(leagues: &[League], code: &str) -> Option<Route> {
    let code = code.trim();
    if code.is_empty() {
        return None;
    }
    if let Some(league) = leagues.iter().find(|league| league.league_code.eq_ignore_ascii_case(code)) {
        if !league.is_espn() {
            return None;
        }
        if let Some((sport, slug)) = league.provider_league_id.split_once('/') {
            return Some(Route { sport: sport.to_string(), league: slug.to_string() });
        }
        return None;
    }
    if code.contains('.') {
        return Some(Route { sport: "soccer".to_string(), league: code.to_ascii_lowercase() });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::EventType;

    #[test]
    fn the_seed_holds_the_espn_leagues() {
        let all = all();
        assert_eq!(all.len(), 139);
        assert!(all.iter().all(|league| !league.provider_league_id.is_empty()));
        assert_eq!(all.iter().filter(|league| league.sport == "soccer").count(), 51);
        assert_eq!(all.iter().filter(|league| league.event_type != EventType::TeamVsTeam).count(), 10);
        assert_eq!(all.iter().filter(|league| league.is_espn()).count(), 109);
        assert_eq!(get("ger.3").map(|league| league.provider.as_str()), Some("openligadb"));
        assert_eq!(get("ger.w.1").map(|league| league.provider.as_str()), Some("openligadb"));
        assert_eq!(get("f1-jolpica").map(|league| league.provider.as_str()), Some("jolpica"));
        let sl = get("super-league").expect("super-league is in the seed");
        assert_eq!(sl.provider, "thesportsdb");
        assert_eq!(sl.provider_league_id, "4415");
        assert_eq!(sl.provider_league_name.as_deref(), Some("English Rugby League Super League"));
        assert_eq!(sl.sport, "rugby");
        let rfl = get("rfl-championship").expect("rfl-championship is in the seed");
        assert_eq!(rfl.provider, "thesportsdb");
        assert_eq!(rfl.provider_league_id, "4589");
        assert_eq!(rfl.provider_league_name.as_deref(), Some("English RFL Championship"));
        assert_eq!(rfl.league_alias.as_deref(), Some("RFL Championship"));
        // The keyless providers ported from the Python seed.
        let echl = get("echl").expect("echl is in the seed");
        assert_eq!(echl.provider, "hockeytech");
        assert_eq!(echl.provider_league_id, "echl");
        assert_eq!(echl.sport, "hockey");
        assert_eq!(get("gohl").expect("gohl is in the seed").provider_league_id, "gojhl");
        let afl = get("afl").expect("afl is in the seed");
        assert_eq!(afl.provider, "squiggle");
        assert_eq!(afl.sport, "australian-football");
        assert_eq!(afl.gracenote_category.as_deref(), Some("AFL"));
        let aaa = get("milb-aaa").expect("milb-aaa is in the seed");
        assert_eq!(aaa.provider, "mlbstats");
        assert_eq!(aaa.provider_league_id, "11");
        assert_eq!(aaa.display_name, "Triple-A");
        assert_eq!(get("rookie").expect("rookie is in the seed").provider_league_id, "16");
        let cup = get("nascar-cup").expect("nascar-cup is in the seed");
        assert_eq!(cup.provider, "nascar");
        assert_eq!(cup.provider_league_id, "1");
        assert_eq!(cup.display_name, "NASCAR Cup Series");
        assert_eq!(cup.event_type, EventType::Event);
        assert_eq!(get("nascar-truck").expect("nascar-truck is in the seed").provider_league_id, "3");
        let cfl = get("cfl").expect("cfl is in the seed");
        assert_eq!(cfl.provider, "bellmedia");
        assert_eq!(cfl.provider_league_id, "cfl");
        assert_eq!(cfl.sport, "football");
        assert_eq!(cfl.gracenote_category.as_deref(), Some("CFL Football"));
        let ohl = get("ohl").expect("ohl is in the seed");
        assert_eq!(ohl.provider, "bellmedia");
        assert_eq!(ohl.provider_league_id, "ohl");
        assert_eq!(get("qmjhl").expect("qmjhl is in the seed").provider_league_id, "lhjmq");
        assert_eq!(get("chl").expect("chl is in the seed").provider, "bellmedia");
        assert_eq!(get("whl").expect("whl is in the seed").provider, "bellmedia");
        assert_eq!(get("ahl").expect("ahl is in the seed").provider, "bellmedia");
        assert_eq!(get("pwhl").expect("pwhl is in the seed").sport, "hockey");
        // Leagues only the excluded providers serve stay out of the table.
        assert_eq!(get("cbl"), None);
    }

    #[test]
    fn a_league_is_found_case_insensitively_and_routes_by_its_provider_path() {
        let nfl = get("NFL").expect("nfl is in the seed");
        assert_eq!(nfl.display_name, "National Football League");
        assert_eq!(nfl.sport, "football");
        assert_eq!(nfl.display(), "National Football League");
        assert_eq!(route("nfl"), Some(Route { sport: "football".to_string(), league: "nfl".to_string() }));
        assert_eq!(route("eng.1"), Some(Route { sport: "soccer".to_string(), league: "eng.1".to_string() }));
        assert_eq!(get("eng.1").map(|league| league.display_name.as_str()), Some("English Premier League"));
        assert_eq!(get("ufc").map(|league| league.event_type), Some(EventType::EventCard));
    }

    #[test]
    fn an_unknown_code_routes_only_when_it_looks_like_a_soccer_slug() {
        assert_eq!(route("eng.2"), Some(Route { sport: "soccer".to_string(), league: "eng.2".to_string() }));
        assert_eq!(route("epl"), None);
        assert_eq!(route(""), None);
        assert_eq!(route("  "), None);
        assert_eq!(get("nope"), None);
    }

    #[test]
    fn a_non_espn_row_has_no_espn_route_while_unknown_dotted_codes_still_route() {
        assert_eq!(route("ger.3"), None);
        assert_eq!(route("ger.w.1"), None);
        assert_eq!(route("f1-jolpica"), None);
        assert_eq!(route("super-league"), None);
        assert_eq!(route("rfl-championship"), None);
        assert_eq!(route("echl"), None);
        assert_eq!(route("afl"), None);
        assert_eq!(route("milb-aaa"), None);
        assert_eq!(route("nascar-cup"), None);
        assert_eq!(route("cfl"), None);
        assert_eq!(route("ohl"), None);

        let rows: Vec<League> = serde_json::from_str(
            r#"[
                {"league_code": "ger.3", "provider": "openligadb", "provider_league_id": "bl3"},
                {"league_code": "ger.w.1", "provider": "openligadb", "provider_league_id": "soccer/ffb1"},
                {"league_code": "ger.1", "provider_league_id": "soccer/ger.1"}
            ]"#,
        )
        .expect("rows parse");
        assert_eq!(route_in(&rows, "ger.3"), None);
        assert_eq!(route_in(&rows, "GER.W.1"), None);
        assert_eq!(route_in(&rows, "ger.1"), Some(Route { sport: "soccer".to_string(), league: "ger.1".to_string() }));
        assert_eq!(route_in(&rows, "ger.2"), Some(Route { sport: "soccer".to_string(), league: "ger.2".to_string() }));
    }
}
