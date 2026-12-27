//! Parsing of a league standings payload into the player table.
//!
//! The payload is a tree: `children[]` nodes, each able to carry its own
//! `children` and a `standings` block with `entries[]`. Every node that
//! carries entries becomes one group of the table. The parse is bounded
//! (depth, groups, rows and stats per row) and a payload short of what a row
//! needs yields fewer rows, never an error.
//!
//! Each row keeps a fixed, small, ordered set of stats: the soccer set for a
//! soccer league, the other-sports set elsewhere, with the hockey extras when
//! the sport is hockey. Only stats the answer carries are kept, and `ties`
//! only when some row of the league did not tie none. The value of a stat is
//! the provider's display text. A row without a rank takes its playoff seed
//! as its rank. Rows sort by their rank, else the provider's order.

use crate::{
    model::{StandingsGroup, StandingsNote, StandingsRow, StandingsStat, StandingsTable, StandingsTeam},
    providers::{self, espn::parse::logo},
};
use serde_json::Value;
use std::collections::BTreeMap;

/// The deepest `children` nesting a standings tree may grow while parsing.
const MAX_DEPTH: usize = 8;
/// The most groups one table carries.
pub const MAX_GROUPS: usize = 40;
/// The most rows one table carries, over all groups.
pub const MAX_ROWS: usize = 400;
/// The most stats of one entry looked at while parsing.
const MAX_STATS_SCANNED: usize = 128;

/// One output stat key and the provider stat names (or types) that fill it,
/// first match wins.
type StatKeys = &'static [(&'static str, &'static [&'static str])];

const SOCCER_KEYS: StatKeys = &[
    ("played", &["gamesPlayed"]),
    ("wins", &["wins"]),
    ("draws", &["ties"]),
    ("losses", &["losses"]),
    ("goals_for", &["pointsFor"]),
    ("goals_against", &["pointsAgainst"]),
    ("diff", &["pointDifferential"]),
    ("points", &["points"]),
];

const OTHER_KEYS: StatKeys = &[
    ("wins", &["wins"]),
    ("losses", &["losses"]),
    ("ties", &["ties"]),
    ("pct", &["winPercent"]),
    ("gb", &["gamesBehind"]),
    ("diff", &["pointDifferential"]),
    ("streak", &["streak"]),
];

const HOCKEY_EXTRA_KEYS: StatKeys = &[("points", &["points"]), ("ot_losses", &["otLosses", "overtimeLosses"])];

/// The stat keys of one sport: soccer its set, hockey the other set with its
/// extras appended, every other sport the other set.
fn stat_keys(sport: &str) -> Vec<(&'static str, &'static [&'static str])> {
    if sport.eq_ignore_ascii_case("soccer") {
        return SOCCER_KEYS.to_vec();
    }
    let mut keys = OTHER_KEYS.to_vec();
    if sport.eq_ignore_ascii_case("hockey") {
        keys.extend_from_slice(HOCKEY_EXTRA_KEYS);
    }
    keys
}

/// One provider stat of an entry, by its two spellings.
struct ProviderStat {
    display: String,
    number: Option<f64>,
}

/// The stats of one entry by provider name, and by provider type beneath it.
struct EntryStats {
    by_name: BTreeMap<String, ProviderStat>,
    by_type: BTreeMap<String, ProviderStat>,
}

impl EntryStats {
    /// The stat behind any of `aliases`, by name first and by type second.
    fn find(&self, aliases: &[&str]) -> Option<&ProviderStat> {
        aliases
            .iter()
            .find_map(|alias| self.by_name.get(*alias))
            .or_else(|| aliases.iter().find_map(|alias| self.by_type.get(&alias.to_ascii_lowercase())))
    }
}

fn entry_stats(entry: &Value) -> EntryStats {
    let mut stats = EntryStats { by_name: BTreeMap::new(), by_type: BTreeMap::new() };
    let Some(list) = entry.get("stats").and_then(Value::as_array) else {
        return stats;
    };
    for item in list.iter().take(MAX_STATS_SCANNED) {
        let stat = ProviderStat {
            display: providers::text(item, "displayValue"),
            number: item.get("value").and_then(Value::as_f64).filter(|number| number.is_finite()),
        };
        if let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty()) {
            stats.by_name.entry(name.to_string()).or_insert_with(|| clone_stat(&stat));
        }
        if let Some(kind) = item.get("type").and_then(Value::as_str).map(str::trim).filter(|kind| !kind.is_empty()) {
            stats.by_type.entry(kind.to_ascii_lowercase()).or_insert_with(|| clone_stat(&stat));
        }
    }
    stats
}

fn clone_stat(stat: &ProviderStat) -> ProviderStat {
    ProviderStat { display: stat.display.clone(), number: stat.number }
}

/// The display text of one stat: the provider text, else its number formatted
/// without a trailing `.0` for whole values.
fn display_of(stat: &ProviderStat) -> Option<String> {
    if !stat.display.is_empty() {
        return Some(stat.display.clone());
    }
    stat.number.map(|number| {
        if number == number.trunc() && number.abs() < 1.0e15 {
            format!("{}", number as i64)
        } else {
            format!("{number}")
        }
    })
}

/// Whether a colour text has the `#RRGGBB` shape.
fn note_color(text: &str) -> Option<String> {
    let text = text.trim();
    let hex = text.strip_prefix('#')?;
    (hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| text.to_string())
}

fn note_of(entry: &Value) -> Option<(StandingsNote, Option<i64>)> {
    let note = entry.get("note")?;
    let text = providers::non_empty(note, "description")?;
    let rank = note.get("rank").and_then(Value::as_i64).or_else(|| {
        note.get("rank").and_then(Value::as_f64).filter(|number| number.is_finite()).map(|number| number as i64)
    });
    Some((
        StandingsNote { text, color: providers::non_empty(note, "color").and_then(|color| note_color(&color)) },
        rank,
    ))
}

fn team_of(entry: &Value) -> Option<StandingsTeam> {
    let team = entry.get("team").unwrap_or(entry);
    let name = providers::non_empty(team, "displayName")
        .or_else(|| providers::non_empty(team, "shortDisplayName"))
        .or_else(|| providers::non_empty(team, "name"))
        .or_else(|| providers::non_empty(team, "abbreviation"))?;
    let id = team.get("id").and_then(providers::id_text).filter(|id| providers::validate_path_id(id).is_ok());
    Some(StandingsTeam { id, name, abbreviation: providers::non_empty(team, "abbreviation"), logo: logo(team) })
}

/// A whole-number stat of an entry (`rank`, `playoffSeed`), by any alias.
fn whole_stat(stats: &EntryStats, aliases: &[&str]) -> Option<i64> {
    let number = stats.find(aliases)?.number?;
    (number.fract() == 0.0 && number.abs() < 9.0e15).then_some(number as i64)
}

/// One row before the league-wide stat keys are applied.
struct RawRow {
    row: StandingsRow,
    stats: EntryStats,
}

fn raw_row(entry: &Value) -> Option<RawRow> {
    let team = team_of(entry)?;
    let (note, note_rank) = note_of(entry).map_or((None, None), |(note, rank)| (Some(note), rank));
    let stats = entry_stats(entry);
    // A league that only names a playoff seed still fills its rank column with it.
    let rank = note_rank.or_else(|| whole_stat(&stats, &["rank"])).or_else(|| whole_stat(&stats, &["playoffSeed"]));
    Some(RawRow { row: StandingsRow { rank, team, note, stats: Vec::new() }, stats })
}

/// The rows of one group node, bounded by what the table still allows.
fn group_rows(
    node: &Value,
    keys: &[(&str, &[&str])],
    show_ties: bool,
    budget: &mut usize,
    truncated: &mut bool,
) -> Vec<StandingsRow> {
    let Some(entries) = node.pointer("/standings/entries").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut raw: Vec<RawRow> = Vec::new();
    for entry in entries {
        if raw.len() >= *budget {
            *truncated = true;
            break;
        }
        if let Some(row) = raw_row(entry) {
            raw.push(row);
        }
    }
    *budget = budget.saturating_sub(raw.len());
    // Rank first, provider order last: a stable sort keeps the provider order
    // inside every equal key, and rows without a rank sort after the ranked ones.
    raw.sort_by_key(|row| (row.row.rank.is_none(), row.row.rank.unwrap_or(i64::MAX)));
    raw.into_iter()
        .map(|raw| {
            let mut row = raw.row;
            row.stats = keys
                .iter()
                .filter(|(key, _)| *key != "ties" || show_ties)
                .filter_map(|(key, aliases)| {
                    raw.stats
                        .find(aliases)
                        .and_then(display_of)
                        .map(|value| StandingsStat { key: (*key).to_string(), value })
                })
                .collect();
            row
        })
        .collect()
}

fn group_name(node: &Value) -> String {
    providers::non_empty(node, "name")
        .or_else(|| providers::non_empty(node, "shortName"))
        .or_else(|| providers::non_empty(node, "abbreviation"))
        .unwrap_or_else(|| "Standings".to_string())
}

fn season_of(payload: &Value) -> Option<String> {
    let season = payload.get("season")?;
    providers::non_empty(season, "displayName")
        .or_else(|| providers::non_empty(season, "name"))
        .or_else(|| season.get("year").and_then(Value::as_i64).map(|year| year.to_string()))
}

fn collect_groups(
    node: &Value,
    keys: &[(&str, &[&str])],
    show_ties: bool,
    depth: usize,
    budget: &mut usize,
    truncated: &mut bool,
    groups: &mut Vec<StandingsGroup>,
) {
    if groups.len() >= MAX_GROUPS {
        *truncated = true;
        return;
    }
    if node.pointer("/standings/entries").is_some_and(Value::is_array) {
        let rows = group_rows(node, keys, show_ties, budget, truncated);
        if !rows.is_empty() || groups.is_empty() {
            groups.push(StandingsGroup { name: group_name(node), rows });
        }
    }
    if depth >= MAX_DEPTH {
        if subtree_has_entries(node) {
            *truncated = true;
        }
        return;
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            collect_groups(child, keys, show_ties, depth + 1, budget, truncated, groups);
            if groups.len() >= MAX_GROUPS {
                *truncated = true;
                return;
            }
        }
    }
}

/// Whether a descendant below `node` carries entries a group would be left
/// out for. The scan is bounded; a subtree past the bound counts as carrying
/// entries, so the table is marked truncated rather than scanned without end.
fn subtree_has_entries(node: &Value) -> bool {
    let mut pending: Vec<&Value> =
        node.get("children").and_then(Value::as_array).map_or_else(Vec::new, |children| children.iter().collect());
    let mut visited = 0usize;
    while let Some(current) = pending.pop() {
        if current
            .pointer("/standings/entries")
            .is_some_and(|entries| entries.as_array().is_some_and(|list| !list.is_empty()))
        {
            return true;
        }
        visited += 1;
        if visited > MAX_ROWS * 16 {
            return true;
        }
        if let Some(children) = current.get("children").and_then(Value::as_array) {
            pending.extend(children.iter());
        }
    }
    false
}

/// Whether any entry of the tree carries a tie count other than zero. Only
/// then does the other-sports table serve its `ties` stat.
fn any_ties(node: &Value, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    if let Some(entries) = node.pointer("/standings/entries").and_then(Value::as_array) {
        for entry in entries.iter().take(MAX_ROWS) {
            let stats = entry_stats(entry);
            if let Some(stat) = stats.find(&["ties"]) {
                if stat.number.is_some_and(|number| number != 0.0)
                    || stat.display.trim().parse::<f64>().is_ok_and(|number| number != 0.0)
                {
                    return true;
                }
            }
        }
    }
    node.get("children")
        .and_then(Value::as_array)
        .is_some_and(|children| children.iter().any(|child| any_ties(child, depth + 1)))
}

/// The standings table of one league payload for `sport`.
///
/// A payload without standings anywhere answers an empty table: the league
/// has no table to serve, and the caller caches that answer for its TTL.
#[must_use]
pub fn parse(payload: &Value, sport: &str) -> StandingsTable {
    let keys = stat_keys(sport);
    let show_ties = any_ties(payload, 0);
    let mut groups = Vec::new();
    let mut budget = MAX_ROWS;
    let mut truncated = false;
    collect_groups(payload, &keys, show_ties, 0, &mut budget, &mut truncated, &mut groups);
    StandingsTable { season: season_of(payload), groups, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NFL: &str = include_str!("../../../tests/fixtures/espn_standings_nfl.json");
    const BL: &str = include_str!("../../../tests/fixtures/espn_standings_bl.json");

    fn stat_values(row: &StandingsRow) -> Vec<(&str, &str)> {
        row.stats.iter().map(|stat| (stat.key.as_str(), stat.value.as_str())).collect()
    }

    #[test]
    fn the_nfl_table_parses_groups_teams_and_the_other_sports_stats() {
        let payload: Value = serde_json::from_str(NFL).expect("the fixture is json");
        let table = parse(&payload, "football");
        assert_eq!(table.season.as_deref(), Some("2026"));
        assert!(!table.truncated);
        assert_eq!(table.groups.len(), 2);
        assert_eq!(table.groups[0].name, "American Football Conference");
        assert_eq!(table.groups[1].name, "National Football Conference");
        let row = &table.groups[0].rows[0];
        assert_eq!(row.team.id.as_deref(), Some("2"));
        assert_eq!(row.team.name, "Buffalo Bills");
        assert_eq!(row.team.abbreviation.as_deref(), Some("BUF"));
        assert_eq!(row.team.logo.as_deref(), Some("https://a.espncdn.com/i/teamlogos/nfl/500/buf.png"));
        assert_eq!(row.rank, Some(1), "the NFL fixture names no rank, so the playoff seed is the rank");
        assert_eq!(row.note, None);
        // Every ties value of the fixture is 0, so the ties stat is not served.
        assert_eq!(
            stat_values(row),
            [("wins", "13"), ("losses", "2"), ("pct", ".867"), ("gb", "-"), ("diff", "+119"), ("streak", "W3"),]
        );
        let last = &table.groups[0].rows[2];
        assert_eq!(last.team.name, "Houston Texans");
        assert_eq!(last.rank, Some(9), "Houston's playoff seed is its rank");
        assert_eq!(
            stat_values(last),
            [("wins", "6"), ("losses", "9"), ("pct", ".400"), ("gb", "7"), ("diff", "+32"), ("streak", "W1"),]
        );
        assert_eq!(table.groups[1].rows.len(), 2);
        assert_eq!(table.groups[1].rows[0].team.abbreviation.as_deref(), Some("SF"));
        assert_eq!(table.groups[1].rows[0].rank, Some(1));
        assert_eq!(table.groups[1].rows[1].rank, Some(4));
    }

    #[test]
    fn the_soccer_table_parses_ranks_notes_and_the_soccer_stats() {
        let payload: Value = serde_json::from_str(BL).expect("the fixture is json");
        let table = parse(&payload, "soccer");
        assert_eq!(table.season.as_deref(), Some("2026-27 German Bundesliga"));
        assert_eq!(table.groups.len(), 1);
        assert_eq!(table.groups[0].name, "2026-27 German Bundesliga");
        let first = &table.groups[0].rows[0];
        assert_eq!(first.team.id.as_deref(), Some("131"));
        assert_eq!(first.team.name, "Bayer Leverkusen");
        assert_eq!(first.team.abbreviation.as_deref(), Some("B04"));
        assert_eq!(first.rank, Some(1));
        assert_eq!(
            first.note,
            Some(StandingsNote { text: "Champions League".to_string(), color: Some("#81D6AC".to_string()) })
        );
        assert_eq!(
            stat_values(first),
            [
                ("played", "14"),
                ("wins", "10"),
                ("draws", "1"),
                ("losses", "3"),
                ("goals_for", "36"),
                ("goals_against", "20"),
                ("diff", "+16"),
                ("points", "31"),
            ]
        );
        let last = &table.groups[0].rows[3];
        assert_eq!(last.team.name, "Borussia Mönchengladbach");
        assert_eq!(last.rank, Some(18));
        assert_eq!(
            last.note,
            Some(StandingsNote { text: "Relegation".to_string(), color: Some("#FF7F84".to_string()) })
        );
    }

    #[test]
    fn the_playoff_seed_is_the_rank_only_when_the_row_has_no_rank() {
        let entry = |stats: Vec<Value>| json!({"team": {"id": "1", "displayName": "Team One"}, "stats": stats});
        let stat = |name: &str, value: f64| json!({"name": name, "displayValue": value.to_string(), "value": value});
        let payload = json!({"children": [{"name": "G", "standings": {"entries": [
            entry(vec![stat("playoffSeed", 7.0)]),
            entry(vec![stat("rank", 3.0), stat("playoffSeed", 9.0)]),
            entry(vec![]),
        ]}}]});
        let table = parse(&payload, "football");
        assert_eq!(table.groups[0].rows[0].rank, Some(3), "the named rank wins over the seed");
        assert_eq!(table.groups[0].rows[1].rank, Some(7), "the seed stands in for a missing rank");
        assert_eq!(table.groups[0].rows[2].rank, None, "neither rank nor seed stays empty");
    }

    #[test]
    fn rows_sort_by_rank_then_provider_order() {
        // The NFL fixture presents Houston (seed 9, now its rank) before Buffalo (seed 1).
        let payload: Value = serde_json::from_str(NFL).expect("the fixture is json");
        let table = parse(&payload, "football");
        let names: Vec<&str> = table.groups[0].rows.iter().map(|row| row.team.name.as_str()).collect();
        assert_eq!(names, ["Buffalo Bills", "Jacksonville Jaguars", "Houston Texans"]);

        // The soccer fixture presents ranks 3, 1, 18, 2.
        let payload: Value = serde_json::from_str(BL).expect("the fixture is json");
        let table = parse(&payload, "soccer");
        let ranks: Vec<i64> = table.groups[0].rows.iter().filter_map(|row| row.rank).collect();
        assert_eq!(ranks, [1, 2, 3, 18]);
    }

    #[test]
    fn a_note_colour_only_survives_in_hash_hex_shape() {
        for (color, kept) in [
            ("#81D6AC", Some("#81D6AC")),
            ("#abcdef", Some("#abcdef")),
            ("81D6AC", None),
            ("#81D6A", None),
            ("#81D6ACG", None),
            ("#81D6AG", None),
            ("blue", None),
        ] {
            let payload = json!({
                "children": [{
                    "name": "Group",
                    "standings": {"entries": [{
                        "team": {"id": "1", "displayName": "Team One"},
                        "note": {"color": color, "description": "Some note", "rank": 1},
                        "stats": [{"name": "wins", "displayValue": "1", "value": 1.0}]
                    }]}
                }]
            });
            let table = parse(&payload, "football");
            let note = table.groups[0].rows[0].note.as_ref().expect("the note is served");
            assert_eq!(note.text, "Some note");
            assert_eq!(note.color.as_deref(), kept, "{color}");
        }
    }

    #[test]
    fn ties_are_served_only_when_some_row_did_not_tie_none() {
        let entry = |ties: f64| {
            json!({
                "team": {"id": "1", "displayName": "Team One"},
                "stats": [
                    {"name": "wins", "displayValue": "3", "value": 3.0},
                    {"name": "ties", "displayValue": ties.to_string(), "value": ties}
                ]
            })
        };
        let payload = json!({"children": [{"name": "G", "standings": {"entries": [entry(0.0), entry(0.0)]}}]});
        let table = parse(&payload, "football");
        assert_eq!(stat_values(&table.groups[0].rows[0]), [("wins", "3")]);

        let payload = json!({"children": [{"name": "G", "standings": {"entries": [entry(0.0), entry(2.0)]}}]});
        let table = parse(&payload, "football");
        assert_eq!(stat_values(&table.groups[0].rows[0]), [("wins", "3"), ("ties", "0")]);
        assert_eq!(stat_values(&table.groups[0].rows[1]), [("wins", "3"), ("ties", "2")]);
    }

    #[test]
    fn hockey_serves_points_and_overtime_losses_when_present() {
        let payload = json!({
            "children": [{
                "name": "League",
                "standings": {"entries": [{
                    "team": {"id": "1", "displayName": "Team One"},
                    "stats": [
                        {"name": "wins", "displayValue": "20", "value": 20.0},
                        {"name": "points", "displayValue": "45", "value": 45.0},
                        {"name": "otLosses", "displayValue": "5", "value": 5.0}
                    ]
                }]}
            }]
        });
        let table = parse(&payload, "hockey");
        assert_eq!(stat_values(&table.groups[0].rows[0]), [("wins", "20"), ("points", "45"), ("ot_losses", "5")]);
        let table = parse(&payload, "football");
        assert_eq!(stat_values(&table.groups[0].rows[0]), [("wins", "20")], "another sport serves neither extra");
    }

    #[test]
    fn a_payload_without_standings_answers_an_empty_table() {
        for payload in
            [json!({}), json!({"children": []}), json!({"children": [{"name": "Empty", "standings": {"entries": []}}]})]
        {
            let table = parse(&payload, "football");
            assert!(!table.has_rows(), "{payload}");
        }
        let odd = json!({"children": [{"standings": {"entries": [{"team": {}, "stats": "nope"}]}}]});
        let table = parse(&odd, "football");
        assert!(!table.has_rows(), "an entry without a team name yields no row");
    }

    #[test]
    fn the_parse_bounds_cut_groups_and_rows_and_say_so() {
        let entry = |id: i64| json!({"team": {"id": id.to_string(), "displayName": format!("Team {id}")}, "stats": []});
        let children: Vec<Value> = (0..45)
            .map(|group| json!({"name": format!("G{group}"), "standings": {"entries": [entry(group)]}}))
            .collect();
        let payload = json!({"children": children});
        let table = parse(&payload, "football");
        assert_eq!(table.groups.len(), MAX_GROUPS);
        assert!(table.truncated);

        let entries: Vec<Value> = (0..450).map(entry).collect();
        let payload = json!({"children": [{"name": "G", "standings": {"entries": entries}}]});
        let table = parse(&payload, "football");
        assert_eq!(table.groups[0].rows.len(), MAX_ROWS);
        assert!(table.truncated);
    }

    #[test]
    fn groups_below_the_depth_limit_mark_the_table_truncated() {
        let entry = json!({"team": {"id": "1", "displayName": "Team One"}, "stats": []});
        let wrap = |mut node: Value, levels: usize| {
            for _ in 0..levels {
                node = json!({"children": [node]});
            }
            node
        };

        // The entries node sits below the depth limit: its group is left out.
        let deep = wrap(json!({"name": "Deep", "standings": {"entries": [entry.clone()]}}), MAX_DEPTH + 1);
        let table = parse(&deep, "football");
        assert!(table.groups.is_empty(), "the deep group is not parsed");
        assert!(table.truncated, "the omitted group marks the table truncated");

        // The entries node sits at the depth limit as a leaf: nothing is left out.
        let leaf = wrap(json!({"name": "Leaf", "standings": {"entries": [entry.clone()]}}), MAX_DEPTH);
        let table = parse(&leaf, "football");
        assert_eq!(table.groups.len(), 1);
        assert!(!table.truncated, "a leaf at the depth limit omits nothing");

        // The shallow group is parsed, its child below the limit is left out.
        let shallow = wrap(
            json!({
                "name": "Shallow",
                "standings": {"entries": [entry.clone()]},
                "children": [{"name": "Deep", "standings": {"entries": [entry]}}],
            }),
            MAX_DEPTH,
        );
        let table = parse(&shallow, "football");
        assert_eq!(table.groups.len(), 1);
        assert_eq!(table.groups[0].name, "Shallow");
        assert!(table.truncated, "the omitted child group marks the table truncated");
    }

    #[test]
    fn stats_fall_back_to_the_provider_type_and_the_number() {
        let payload = json!({
            "children": [{
                "name": "G",
                "standings": {"entries": [{
                    "team": {"id": 7, "displayName": "Numeric Id"},
                    "stats": [
                        {"name": "renamed", "type": "wins", "value": 9.0},
                        {"name": "winPercent", "type": "winpercent", "value": 0.5}
                    ]
                }]}
            }]
        });
        let table = parse(&payload, "football");
        let row = &table.groups[0].rows[0];
        assert_eq!(row.team.id.as_deref(), Some("7"));
        assert_eq!(stat_values(row), [("wins", "9"), ("pct", "0.5")]);
    }
}
