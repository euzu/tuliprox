use crate::services::{StandingsAnswer, StandingsGroup, StandingsRow};
use std::{collections::VecDeque, rc::Rc};

/// Tables kept in page memory for quick switching.
pub const STANDINGS_CACHE_MAX: usize = 8;
/// Shortest gap between two automatic table reads of one league.
pub const STANDINGS_REFRESH_AFTER_MS: i64 = 600_000;

/// The short and full column head keys of one provider stat key, when the UI knows the key.
pub fn stat_label_keys(key: &str) -> Option<(&'static str, &'static str)> {
    match key {
        "played" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_PLAYED_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_PLAYED")),
        "wins" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_WINS_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_WINS")),
        "draws" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_DRAWS_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_DRAWS")),
        "losses" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_LOSSES_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_LOSSES")),
        "goals_for" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_GOALS_FOR_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_GOALS_FOR")),
        "goals_against" => {
            Some(("LABEL.WEB_PLAYER_SPORTS_STAT_GOALS_AGAINST_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_GOALS_AGAINST"))
        }
        "diff" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_DIFF_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_DIFF")),
        "points" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_POINTS_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_POINTS")),
        "ties" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_TIES_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_TIES")),
        "pct" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_PCT_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_PCT")),
        "gb" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_GB_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_GB")),
        "streak" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_STREAK_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_STREAK")),
        "ot_losses" => Some(("LABEL.WEB_PLAYER_SPORTS_STAT_OT_LOSSES_SHORT", "LABEL.WEB_PLAYER_SPORTS_STAT_OT_LOSSES")),
        _ => None,
    }
}

/// One stat column of a table: the provider key, in first-appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatColumn {
    pub key: String,
}

impl StatColumn {
    /// Short head key for a known stat; an unknown key shows its own text.
    pub fn short_key(&self) -> Option<&'static str> { stat_label_keys(&self.key).map(|(short, _)| short) }

    /// Full head key for a known stat; an unknown key shows its own text.
    pub fn full_key(&self) -> Option<&'static str> { stat_label_keys(&self.key).map(|(_, full)| full) }
}

/// The stat columns of one answer: every key the rows carry, in the order first seen.
pub fn stat_columns(groups: &[StandingsGroup]) -> Vec<StatColumn> {
    let mut columns: Vec<StatColumn> = Vec::new();
    for group in groups {
        for row in &group.rows {
            for stat in &row.stats {
                let key = stat.key.trim();
                if !key.is_empty() && !columns.iter().any(|column| column.key == key) {
                    columns.push(StatColumn { key: key.to_string() });
                }
            }
        }
    }
    columns
}

/// Whether any row of the table carries a rank; a table without one leaves the rank column out.
pub fn table_has_rank(groups: &[StandingsGroup]) -> bool {
    groups.iter().flat_map(|group| group.rows.iter()).any(|row| row.rank.is_some())
}

/// The display text of one stat of a row; empty when the row does not carry the key.
pub fn stat_value<'a>(row: &'a StandingsRow, key: &str) -> &'a str {
    row.stats.iter().find(|stat| stat.key.trim() == key).map_or("", |stat| stat.value.as_str())
}

/// A note color the client may use as a style value: `#` followed by six hex digits.
pub fn valid_note_color(color: Option<&str>) -> Option<String> {
    let text = color.map(str::trim)?;
    let mut chars = text.chars();
    if chars.next() != Some('#') || text.len() != 7 || !chars.all(|ch| ch.is_ascii_hexdigit()) {
        return None;
    }
    Some(text.to_string())
}

/// One legend line of a group: a note text once, with its validated color when it has one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegendEntry {
    pub text: String,
    pub color: Option<String>,
}

/// The legend of one group: each note text once, in row order.
pub fn legend_entries(rows: &[StandingsRow]) -> Vec<LegendEntry> {
    let mut entries: Vec<LegendEntry> = Vec::new();
    for row in rows {
        let Some(note) = row.note.as_ref() else {
            continue;
        };
        let text = note.text.trim();
        if text.is_empty() || entries.iter().any(|entry| entry.text == text) {
            continue;
        }
        entries.push(LegendEntry { text: text.to_string(), color: valid_note_color(note.color.as_deref()) });
    }
    entries
}

/// One cached table with the moment it was read, in the page millisecond clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StandingsCacheEntry {
    pub answer: Rc<StandingsAnswer>,
    pub loaded_at_ms: i64,
}

/// The tables kept for quick switching: the newest reads, at most eight leagues.
#[derive(Debug, Default)]
pub struct StandingsCache {
    entries: VecDeque<(String, StandingsCacheEntry)>,
}

impl StandingsCache {
    pub fn new() -> Self { Self::default() }

    #[cfg(test)]
    pub const fn len(&self) -> usize { self.entries.len() }

    #[cfg(test)]
    pub const fn is_empty(&self) -> bool { self.entries.is_empty() }

    /// The cached leagues, oldest read first.
    #[cfg(test)]
    pub fn leagues(&self) -> Vec<String> { self.entries.iter().map(|(league, _)| league.clone()).collect() }

    /// The cached table of a league; reading it makes it the newest entry.
    pub fn get(&mut self, league: &str) -> Option<StandingsCacheEntry> {
        let position = self.entries.iter().position(|(cached, _)| cached == league)?;
        let (league, entry) = self.entries.remove(position)?;
        self.entries.push_back((league, entry.clone()));
        Some(entry)
    }

    /// Stores a table as the newest entry and evicts the oldest beyond the keeping count.
    pub fn put(&mut self, league: &str, entry: StandingsCacheEntry) {
        self.entries.retain(|(cached, _)| cached != league);
        self.entries.push_back((league.to_string(), entry));
        while self.entries.len() > STANDINGS_CACHE_MAX {
            self.entries.pop_front();
        }
    }
}

/// Whether the shown table is read again: only while visible and ten minutes old at least.
pub fn standings_refresh_due(now_ms: i64, loaded_at_ms: Option<i64>, visible: bool) -> bool {
    if !visible {
        return false;
    }
    match loaded_at_ms {
        None => true,
        Some(loaded_at) => now_ms.saturating_sub(loaded_at) >= STANDINGS_REFRESH_AFTER_MS,
    }
}

/// Generation fence of the table and season loads: an answer lands only for the newest
/// load of its key (the league, or the team and league).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadGuard<K: Clone + PartialEq> {
    generation: u64,
    key: Option<K>,
}

impl<K: Clone + PartialEq> LoadGuard<K> {
    /// Begins a load and returns the generation its answer belongs to.
    pub fn begin(&mut self, key: K) -> u64 {
        self.generation = self.generation.wrapping_add(1).max(1);
        self.key = Some(key);
        self.generation
    }

    pub fn is_current(&self, generation: u64, key: &K) -> bool {
        generation != 0 && generation == self.generation && self.key.as_ref() == Some(key)
    }

    /// Makes every open answer stale.
    pub fn invalidate(&mut self) { self.generation = self.generation.wrapping_add(1).max(1); }

    /// Makes an open answer of another key stale; an open load of `key` stays current.
    pub fn invalidate_other(&mut self, key: &K) {
        if self.key.as_ref() != Some(key) {
            self.invalidate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::{StandingsNote, StandingsStat, StandingsTeam};

    fn stat(key: &str, value: &str) -> StandingsStat {
        StandingsStat { key: key.to_string(), value: value.to_string() }
    }

    fn row(name: &str, note: Option<StandingsNote>, stats: Vec<StandingsStat>) -> StandingsRow {
        StandingsRow {
            team: StandingsTeam { name: name.to_string(), ..StandingsTeam::default() },
            note,
            stats,
            ..StandingsRow::default()
        }
    }

    fn note(text: &str, color: Option<&str>) -> Option<StandingsNote> {
        Some(StandingsNote { text: text.to_string(), color: color.map(str::to_string) })
    }

    fn answer(league: &str) -> StandingsAnswer {
        StandingsAnswer { league: league.to_string(), ..StandingsAnswer::default() }
    }

    #[test]
    fn columns_are_the_union_in_first_seen_order_without_empty_keys() {
        let groups = vec![
            StandingsGroup {
                name: "A".to_string(),
                rows: vec![
                    row("One", None, vec![stat("wins", "1"), stat("losses", "0")]),
                    row("Two", None, vec![stat("pct", ".5"), stat("wins", "2"), stat("", "x")]),
                ],
            },
            StandingsGroup {
                name: "B".to_string(),
                rows: vec![row("Three", None, vec![stat("streak", "W2"), stat("losses", "1")])],
            },
        ];
        let columns = stat_columns(&groups);
        assert_eq!(
            columns.iter().map(|column| column.key.as_str()).collect::<Vec<_>>(),
            vec!["wins", "losses", "pct", "streak"]
        );
        assert_eq!(columns[0].short_key(), Some("LABEL.WEB_PLAYER_SPORTS_STAT_WINS_SHORT"));
        assert_eq!(columns[0].full_key(), Some("LABEL.WEB_PLAYER_SPORTS_STAT_WINS"));
        assert_eq!(columns[2].full_key(), Some("LABEL.WEB_PLAYER_SPORTS_STAT_PCT"));
        assert_eq!(stat_columns(&[]), Vec::new());
        assert_eq!(stat_value(&groups[0].rows[1], "wins"), "2");
        assert_eq!(stat_value(&groups[0].rows[0], "pct"), "", "a row without the key reads empty");
    }

    #[test]
    fn a_table_has_a_rank_column_only_when_some_row_carries_a_rank() {
        let ranked = StandingsGroup {
            name: "A".to_string(),
            rows: vec![StandingsRow { rank: Some(2), ..row("One", None, vec![]) }, row("Two", None, vec![])],
        };
        let unranked = StandingsGroup { name: "B".to_string(), rows: vec![row("Three", None, vec![])] };
        assert!(table_has_rank(&[ranked.clone(), unranked.clone()]), "one ranked row keeps the column for the table");
        assert!(!table_has_rank(&[unranked]), "no rank anywhere leaves the column out");
        assert!(!table_has_rank(&[]), "an empty table has no rank column");
        assert!(!table_has_rank(&[StandingsGroup::default()]));
        assert_eq!(ranked.rows[0].rank, Some(2));
    }

    #[test]
    fn known_stat_keys_have_both_heads_and_unknown_keys_have_none() {
        for key in [
            "played",
            "wins",
            "draws",
            "losses",
            "goals_for",
            "goals_against",
            "diff",
            "points",
            "ties",
            "pct",
            "gb",
            "streak",
            "ot_losses",
        ] {
            let column = StatColumn { key: key.to_string() };
            assert!(column.short_key().is_some(), "{key} short head");
            assert!(column.full_key().is_some(), "{key} full head");
            assert_ne!(column.short_key(), column.full_key(), "{key} heads differ or streak shares its word");
        }
        let unknown = StatColumn { key: "assists".to_string() };
        assert_eq!(unknown.short_key(), None);
        assert_eq!(unknown.full_key(), None);
    }

    #[test]
    fn only_hash_plus_six_hex_digits_is_a_usable_note_color() {
        assert_eq!(valid_note_color(Some("#00ff00")).as_deref(), Some("#00ff00"));
        assert_eq!(valid_note_color(Some("#A1b2C3")).as_deref(), Some("#A1b2C3"));
        assert_eq!(valid_note_color(Some("  #123abc  ")).as_deref(), Some("#123abc"));
        assert_eq!(valid_note_color(Some("#12345")), None);
        assert_eq!(valid_note_color(Some("#1234567")), None);
        assert_eq!(valid_note_color(Some("#GGGGGG")), None);
        assert_eq!(valid_note_color(Some("red")), None);
        assert_eq!(valid_note_color(Some("00ff00")), None);
        assert_eq!(valid_note_color(Some("#00ff0g")), None);
        assert_eq!(valid_note_color(Some("")), None);
        assert_eq!(valid_note_color(None), None);
    }

    #[test]
    fn the_legend_keeps_each_text_once_in_row_order() {
        let rows = vec![
            row("One", note("Clinched", Some("#00ff00")), vec![]),
            row("Two", None, vec![]),
            row("Three", note("Clinched", Some("#ff0000")), vec![]),
            row("Four", note("  ", None), vec![]),
            row("Five", note("Out", Some("red")), vec![]),
            row("Six", note("Out", None), vec![]),
        ];
        assert_eq!(
            legend_entries(&rows),
            vec![
                LegendEntry { text: "Clinched".to_string(), color: Some("#00ff00".to_string()) },
                LegendEntry { text: "Out".to_string(), color: None },
            ],
            "the first color of a text wins and an invalid color reads as none"
        );
        assert_eq!(legend_entries(&[]), Vec::new());
    }

    #[test]
    fn the_cache_keeps_the_newest_eight_and_reading_refreshes() {
        let mut cache = StandingsCache::new();
        assert!(cache.is_empty());
        for index in 0..9 {
            let league = format!("league-{index}");
            cache
                .put(&league, StandingsCacheEntry { answer: Rc::new(answer(&league)), loaded_at_ms: i64::from(index) });
        }
        assert_eq!(cache.len(), 8);
        assert_eq!(
            cache.leagues(),
            (1..9).map(|index| format!("league-{index}")).collect::<Vec<_>>(),
            "the oldest read goes when the ninth arrives"
        );
        let read = cache.get("league-1").expect("the league is cached");
        assert_eq!(read.answer.league, "league-1");
        assert_eq!(read.loaded_at_ms, 1);
        assert_eq!(cache.leagues().last().map(String::as_str), Some("league-1"), "reading makes it newest");
        assert_eq!(cache.get("league-0"), None, "the evicted league reads as missing");
        cache.put("league-9", StandingsCacheEntry { answer: Rc::new(answer("league-9")), loaded_at_ms: 9 });
        assert_eq!(cache.leagues().first().map(String::as_str), Some("league-3"), "the oldest read goes next");
        assert!(cache.leagues().iter().any(|league| league == "league-1"), "the refreshed league survives");
        cache.put("league-1", StandingsCacheEntry { answer: Rc::new(answer("league-1")), loaded_at_ms: 100 });
        assert_eq!(cache.len(), 8, "storing a cached league again counts once");
        assert_eq!(cache.get("league-1").map(|entry| entry.loaded_at_ms), Some(100));
    }

    #[test]
    fn refresh_waits_ten_minutes_and_a_hidden_page() {
        assert!(standings_refresh_due(600_000, Some(0), true), "exactly ten minutes old");
        assert!(!standings_refresh_due(599_999, Some(0), true));
        assert!(standings_refresh_due(0, None, true), "never read");
        assert!(!standings_refresh_due(600_000, Some(0), false), "hidden");
        assert!(!standings_refresh_due(600_000, None, false), "hidden covers never read");
        assert_eq!(STANDINGS_CACHE_MAX, 8);
        assert_eq!(STANDINGS_REFRESH_AFTER_MS, 600_000);
    }

    #[test]
    fn the_guard_keeps_only_the_newest_load_of_its_key() {
        let mut guard: LoadGuard<String> = LoadGuard::default();
        let first = guard.begin("nfl".to_string());
        let second = guard.begin("nba".to_string());
        assert_ne!(first, second);
        assert!(!guard.is_current(first, &"nfl".to_string()), "a newer league makes the older answer stale");
        assert!(guard.is_current(second, &"nba".to_string()));
        assert!(!guard.is_current(second, &"nfl".to_string()), "the league moved on");
        assert!(!guard.is_current(0, &"nba".to_string()), "generation zero never applies");
        let mut season_guard: LoadGuard<(String, String)> = LoadGuard::default();
        let season = season_guard.begin(("espn:football:8".to_string(), "nfl".to_string()));
        assert!(season_guard.is_current(season, &("espn:football:8".to_string(), "nfl".to_string())));
        assert!(!season_guard.is_current(season, &("espn:football:9".to_string(), "nfl".to_string())));
        season_guard.invalidate();
        assert!(!season_guard.is_current(season, &("espn:football:8".to_string(), "nfl".to_string())));
    }

    #[test]
    fn invalidating_for_another_key_keeps_the_open_load_of_the_same_key() {
        let mut guard: LoadGuard<String> = LoadGuard::default();
        let nba = guard.begin("nba".to_string());
        guard.invalidate_other(&"nfl".to_string());
        assert!(!guard.is_current(nba, &"nba".to_string()), "switching the league makes its open load stale");
        let nfl = guard.begin("nfl".to_string());
        guard.invalidate_other(&"nfl".to_string());
        assert!(guard.is_current(nfl, &"nfl".to_string()), "a same-league rerun keeps its open load");
    }
}
