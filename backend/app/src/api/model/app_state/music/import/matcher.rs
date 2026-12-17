//! Title and artist normalization plus deterministic catalog
//! matching for imported tracks. The index is built once over the
//! visible catalog; each lookup then scores exact title hits first,
//! fuzzy title hits second, and a unique exact hit without source
//! artists last.

use super::spotify::SpotifyTrack;
use std::collections::{BTreeMap, HashMap};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Minimum Jaro-Winkler similarity for a fuzzy title candidate.
pub const TITLE_FUZZY_MIN: f64 = 0.92;
/// Minimum Jaro-Winkler similarity for a fuzzy artist candidate.
pub const ARTIST_FUZZY_MIN: f64 = 0.90;
/// Minimum total score for a match to be returned.
pub const MATCH_THRESHOLD: f64 = 0.60;
/// Duration difference in seconds that still earns the bonus.
pub const DURATION_BONUS_MAX_SECS: u64 = 3;
/// Duration difference in seconds above which the penalty applies.
pub const DURATION_PENALTY_AFTER_SECS: u64 = 20;
/// Duration difference in seconds for the no-artist fallback.
pub const FALLBACK_MAX_DIFF_SECS: u64 = 2;

const TITLE_WEIGHT: f64 = 0.55;
const ARTIST_WEIGHT: f64 = 0.35;
const DURATION_WEIGHT: f64 = 0.10;

/// One catalog track the matcher runs against.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogTrack {
    pub id: String,
    pub title: String,
    /// Every credited track artist, in credit order.
    pub artists: Vec<String>,
    pub album_artist: String,
    pub duration_secs: Option<u32>,
}

/// The winning catalog candidate for one imported track.
#[derive(Debug, Clone, PartialEq)]
pub struct Match {
    pub id: String,
    pub score: f64,
}

struct IndexedTrack {
    id: String,
    norm_title: String,
    norm_artists: Vec<String>,
    norm_album_artist: String,
    duration_secs: Option<u64>,
}

/// Normalized title and artist index over a catalog snapshot.
pub struct MatchIndex {
    by_title: HashMap<String, Vec<usize>>,
    by_length: BTreeMap<usize, Vec<usize>>,
    entries: Vec<IndexedTrack>,
}

/// Char length of one normalized title.
fn title_chars(title: &str) -> usize { title.chars().count() }

impl MatchIndex {
    /// Builds the index. Titles and artists are normalized once;
    /// lookups reuse the stored forms.
    #[must_use]
    pub fn build(tracks: &[CatalogTrack]) -> Self {
        let mut by_title: HashMap<String, Vec<usize>> = HashMap::new();
        let mut by_length: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        let mut entries = Vec::with_capacity(tracks.len());
        for track in tracks {
            let position = entries.len();
            let norm_title = normalize_title(&track.title);
            let chars = title_chars(&norm_title);
            by_title.entry(norm_title.clone()).or_default().push(position);
            by_length.entry(chars).or_default().push(position);
            entries.push(IndexedTrack {
                id: track.id.clone(),
                norm_title,
                norm_artists: track.artists.iter().map(|artist| normalize_artist(artist)).collect(),
                norm_album_artist: normalize_artist(&track.album_artist),
                duration_secs: track.duration_secs.map(u64::from),
            });
        }
        Self { by_title, by_length, entries }
    }

    /// Finds the best catalog match for one imported track. Ties
    /// break by track id, so the result does not depend on catalog
    /// order. Returns None when no candidate reaches the threshold.
    #[must_use]
    pub fn best_match(&self, track: &SpotifyTrack) -> Option<Match> {
        let norm_title = normalize_title(&track.title);
        if norm_title.is_empty() {
            return None;
        }
        let artists: Vec<String> =
            track.artists.iter().map(|artist| normalize_artist(artist)).filter(|artist| !artist.is_empty()).collect();
        let spotify_secs = track.duration_ms.map(|ms| ms / 1000);
        let mut best: Option<Match> = None;

        if let Some(positions) = self.by_title.get(&norm_title) {
            for &position in positions {
                let entry = &self.entries[position];
                if let Some(artist_score) = artist_component(entry, &artists) {
                    let score = total_score(1.0, artist_score, entry, spotify_secs);
                    consider(&mut best, Match { id: entry.id.clone(), score });
                }
            }
        }
        if best.is_none() {
            // Prefilter before the quadratic similarity: a fuzzy
            // hit at the 0.92 gate needs a length ratio of at least
            // 0.8, so the 0.6 window below keeps every candidate
            // that can pass. No stronger rejection is sound: a
            // title pair can clear the gate with no shared trigram.
            let query_chars = title_chars(&norm_title);
            let low = (query_chars * 3).div_ceil(5);
            let high = query_chars * 5 / 3;
            for positions in self.by_length.range(low..=high).map(|(_, positions)| positions) {
                for &position in positions {
                    let entry = &self.entries[position];
                    if entry.norm_title.is_empty() {
                        continue;
                    }
                    let title_score = strsim::jaro_winkler(&norm_title, &entry.norm_title);
                    if title_score < TITLE_FUZZY_MIN {
                        continue;
                    }
                    if let Some(artist_score) = artist_component(entry, &artists) {
                        let score = total_score(title_score, artist_score, entry, spotify_secs);
                        consider(&mut best, Match { id: entry.id.clone(), score });
                    }
                }
            }
        }
        if best.is_none() && artists.is_empty() {
            best = fallback_match(self, &norm_title, spotify_secs);
        }
        best.filter(|candidate| candidate.score >= MATCH_THRESHOLD)
    }
}

fn consider(best: &mut Option<Match>, candidate: Match) {
    let replace = match best.as_ref() {
        None => true,
        Some(current) => match candidate.score.total_cmp(&current.score) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Equal => candidate.id < current.id,
            std::cmp::Ordering::Less => false,
        },
    };
    if replace {
        *best = Some(candidate);
    }
}

fn fallback_match(index: &MatchIndex, norm_title: &str, spotify_secs: Option<u64>) -> Option<Match> {
    let positions = index.by_title.get(norm_title)?;
    let mut found: Option<&IndexedTrack> = None;
    for &position in positions {
        let entry = &index.entries[position];
        let Some(diff) = duration_diff(spotify_secs, entry.duration_secs) else {
            continue;
        };
        if diff > FALLBACK_MAX_DIFF_SECS {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some(entry);
    }
    let entry = found?;
    Some(Match { id: entry.id.clone(), score: total_score(1.0, 0.0, entry, spotify_secs) })
}

fn artist_component(entry: &IndexedTrack, artists: &[String]) -> Option<f64> {
    let mut best: Option<f64> = None;
    for artist in artists {
        for candidate in entry.norm_artists.iter().chain(std::iter::once(&entry.norm_album_artist)) {
            if candidate.is_empty() {
                continue;
            }
            if artist == candidate {
                return Some(1.0);
            }
            let similarity = strsim::jaro_winkler(artist, candidate);
            if similarity >= ARTIST_FUZZY_MIN {
                best = Some(best.map_or(similarity, |current: f64| current.max(similarity)));
            }
        }
    }
    best
}

fn total_score(title: f64, artist: f64, entry: &IndexedTrack, spotify_secs: Option<u64>) -> f64 {
    TITLE_WEIGHT * title + ARTIST_WEIGHT * artist + DURATION_WEIGHT * duration_component(entry, spotify_secs)
}

fn duration_component(entry: &IndexedTrack, spotify_secs: Option<u64>) -> f64 {
    match duration_diff(spotify_secs, entry.duration_secs) {
        Some(diff) if diff <= DURATION_BONUS_MAX_SECS => 1.0,
        Some(diff) if diff > DURATION_PENALTY_AFTER_SECS => -1.0,
        _ => 0.0,
    }
}

fn duration_diff(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    let (left, right) = (left?, right?);
    Some(left.abs_diff(right))
}

/// Normalizes a title for comparison. Version and featuring
/// suffixes are removed, letters fold to plain ASCII where the
/// script allows it, punctuation drops, and spaces collapse. When
/// folding leaves nothing, the raw lowercased title is kept.
#[must_use]
pub fn normalize_title(title: &str) -> String {
    let lowered = title.trim().to_lowercase();
    let stripped = strip_suffix_tags(&lowered);
    let folded = fold_to_ascii(&stripped);
    if folded.is_empty() {
        stripped.split_whitespace().collect::<Vec<_>>().join(" ")
    } else {
        folded
    }
}

/// Normalizes an artist name like a title, without a leading
/// article.
#[must_use]
pub fn normalize_artist(artist: &str) -> String {
    let normalized = normalize_title(artist);
    match normalized.strip_prefix("the ") {
        Some(rest) if !rest.is_empty() => rest.to_string(),
        _ => normalized,
    }
}

fn fold_to_ascii(input: &str) -> String {
    let mut folded = String::new();
    for ch in input.nfkd() {
        if ch.is_ascii_alphanumeric() {
            folded.push(ch);
        } else if is_latin_letter(ch) {
            let mut buffer = [0_u8; 4];
            for folded_ch in deunicode::deunicode(ch.encode_utf8(&mut buffer)).chars() {
                if folded_ch.is_ascii_alphanumeric() {
                    folded.push(folded_ch.to_ascii_lowercase());
                }
            }
        } else if ch.is_alphabetic() && !is_combining_mark(ch) {
            folded.push(ch);
        } else if !is_combining_mark(ch) {
            folded.push(' ');
        }
    }
    folded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_latin_letter(ch: char) -> bool {
    ('\u{00c0}'..='\u{024f}').contains(&ch) || ('\u{1e00}'..='\u{1eff}').contains(&ch)
}

fn strip_suffix_tags(input: &str) -> String {
    let mut text = input.trim().to_string();
    loop {
        text = text.trim_end().to_string();
        if text.is_empty() {
            break;
        }
        if text.ends_with(')') || text.ends_with(']') {
            if let Some(open) = text.rfind(['(', '[']) {
                let inner = &text[open + 1..text.len() - 1];
                if contains_tag(inner) {
                    text.truncate(open);
                    continue;
                }
            }
        }
        if let Some((index, length)) = dash_suffix(&text) {
            let segment = &text[index + length..];
            if contains_tag(segment) {
                text.truncate(index);
                continue;
            }
        }
        if let Some(index) = bare_feat_index(&text) {
            text.truncate(index);
            continue;
        }
        break;
    }
    text.trim().to_string()
}

fn dash_suffix(text: &str) -> Option<(usize, usize)> {
    [" - ", " \u{2013} ", " \u{2014} "]
        .iter()
        .filter_map(|pattern| text.rfind(pattern).map(|index| (index, pattern.len())))
        .max_by_key(|(index, _)| *index)
}

fn bare_feat_index(text: &str) -> Option<usize> {
    [" feat.", " ft.", " featuring ", " feat ", " ft "].iter().filter_map(|marker| text.find(marker)).min()
}

fn contains_tag(segment: &str) -> bool {
    if segment.contains("radio edit") || segment.contains("single version") || segment.contains("album version") {
        return true;
    }
    segment.split(|ch: char| !ch.is_alphanumeric()).any(|token| {
        matches!(
            token,
            "feat" | "ft" | "featuring" | "remaster" | "remastered" | "explicit" | "mono" | "stereo" | "live"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::{
        normalize_artist, normalize_title, CatalogTrack, MatchIndex, ARTIST_FUZZY_MIN, DURATION_BONUS_MAX_SECS,
        DURATION_PENALTY_AFTER_SECS, FALLBACK_MAX_DIFF_SECS, MATCH_THRESHOLD, TITLE_FUZZY_MIN,
    };
    use crate::api::model::app_state::music::import::spotify::SpotifyTrack;

    fn catalog(id: &str, title: &str, artist: &str, album_artist: &str, duration_secs: Option<u32>) -> CatalogTrack {
        CatalogTrack {
            id: id.to_string(),
            title: title.to_string(),
            artists: vec![artist.to_string()],
            album_artist: album_artist.to_string(),
            duration_secs,
        }
    }

    fn spotify(title: &str, artists: &[&str], duration_ms: Option<u64>) -> SpotifyTrack {
        SpotifyTrack {
            title: title.to_string(),
            artists: artists.iter().copied().map(ToString::to_string).collect(),
            duration_ms,
        }
    }

    fn matched_id(index: &MatchIndex, track: &SpotifyTrack) -> Option<String> {
        index.best_match(track).map(|found| found.id)
    }

    #[test]
    fn constants_match_spec() {
        assert_eq!(TITLE_FUZZY_MIN, 0.92);
        assert_eq!(ARTIST_FUZZY_MIN, 0.90);
        assert_eq!(MATCH_THRESHOLD, 0.60);
        assert_eq!(DURATION_BONUS_MAX_SECS, 3);
        assert_eq!(DURATION_PENALTY_AFTER_SECS, 20);
        assert_eq!(FALLBACK_MAX_DIFF_SECS, 2);
    }

    #[test]
    fn normalize_title_table() {
        let cases: Vec<(&str, &str)> = vec![
            ("Song (feat. Artist)", "song"),
            ("Song feat. Artist", "song"),
            ("Song - feat. Artist", "song"),
            ("Song (Remastered 2011)", "song"),
            ("SONG - REMASTERED", "song"),
            ("Song - Radio Edit", "song"),
            ("Song (Live)", "song"),
            ("Song - Live", "song"),
            ("Live Forever", "live forever"),
            ("Song (Explicit)", "song"),
            ("Song - Single Version", "song"),
            ("Song (Album Version)", "song"),
            ("Song - Mono", "song"),
            ("Song (Stereo)", "song"),
            ("Song (feat. A) - Remastered 2020", "song"),
            ("Beyonc\u{00e9}", "beyonce"),
            ("Caf\u{00e9} del Mar", "cafe del mar"),
            ("\u{00c6}ther", "aether"),
            ("Song (Acoustic)", "song acoustic"),
            ("Harmony - Song", "harmony song"),
            ("The Song", "the song"),
            ("  Spaced   Out  ", "spaced out"),
            ("Don\u{2019}t Stop!", "don t stop"),
            ("Song [Remastered]", "song"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_title(input), expected, "input: {input}");
        }
    }

    #[test]
    fn normalize_fallback_keeps_raw_title() {
        assert_eq!(normalize_title("\u{5317}\u{4eb0}"), "\u{5317}\u{4eb0}");
        assert_eq!(
            normalize_title("\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}"),
            "\u{0645}\u{0631}\u{062d}\u{0628}\u{0627}"
        );
    }

    #[test]
    fn normalize_artist_table() {
        let cases: Vec<(&str, &str)> = vec![
            ("The Beatles", "beatles"),
            ("the Rolling Stones", "rolling stones"),
            ("Beyonc\u{00e9}", "beyonce"),
            ("Earth, Wind & Fire", "earth wind fire"),
            ("The", "the"),
            ("JVKE", "jvke"),
        ];
        for (input, expected) in cases {
            assert_eq!(normalize_artist(input), expected, "input: {input}");
        }
    }

    #[test]
    fn exact_match_wins_over_fuzzy() {
        let index = MatchIndex::build(&[
            catalog("b-fuzzy", "Golden Hours", "JVKE", "JVKE", Some(189)),
            catalog("a-exact", "Golden Hour", "JVKE", "JVKE", Some(189)),
        ]);
        let found = index.best_match(&spotify("Golden Hour", &["JVKE"], Some(189_000))).unwrap();
        assert_eq!(found.id, "a-exact");
        assert_eq!((found.score * 1000.0).round(), 1000.0);
    }

    #[test]
    fn right_artist_wins_same_title() {
        let index = MatchIndex::build(&[
            catalog("wrong", "Song", "Other Artist", "Other Artist", Some(200)),
            catalog("right", "Song", "Right Artist", "Right Artist", Some(200)),
        ]);
        assert_eq!(matched_id(&index, &spotify("Song", &["Right Artist"], Some(200_000))), Some("right".to_string()));
    }

    #[test]
    fn album_artist_matches() {
        let index = MatchIndex::build(&[catalog("t1", "Song", "Someone Else", "Right Artist", Some(200))]);
        assert_eq!(matched_id(&index, &spotify("Song", &["Right Artist"], Some(200_000))), Some("t1".to_string()));
    }

    #[test]
    fn duration_fit_wins_over_penalty() {
        let index = MatchIndex::build(&[
            catalog("off", "Song", "Artist", "Artist", Some(250)),
            catalog("fits", "Song", "Artist", "Artist", Some(275)),
        ]);
        let found = index.best_match(&spotify("Song", &["Artist"], Some(275_000))).unwrap();
        assert_eq!(found.id, "fits");
        assert_eq!((found.score * 1000.0).round(), 1000.0);
    }

    #[test]
    fn duration_penalty_alone_still_matches() {
        let index = MatchIndex::build(&[catalog("off", "Song", "Artist", "Artist", Some(250))]);
        let found = index.best_match(&spotify("Song", &["Artist"], Some(275_000))).unwrap();
        assert_eq!(found.id, "off");
        assert_eq!((found.score * 1000.0).round(), 800.0);
    }

    #[test]
    fn artist_mismatch_has_no_fallback_match() {
        let index = MatchIndex::build(&[catalog("t1", "Song", "Other Artist", "Other Artist", Some(200))]);
        assert_eq!(index.best_match(&spotify("Song", &["Different Artist"], Some(201_000))), None);
    }

    #[test]
    fn mixed_script_titles_stay_distinct() {
        assert_eq!(normalize_title("\u{6771}\u{4eac} 2024"), "\u{6771}\u{4eac} 2024");
        assert_eq!(normalize_title("\u{5927}\u{962a} 2024"), "\u{5927}\u{962a} 2024");
        assert_ne!(normalize_title("\u{6771}\u{4eac} 2024"), normalize_title("\u{5927}\u{962a} 2024"));
        assert_eq!(normalize_artist("The \u{6771}\u{4eac} Band"), "\u{6771}\u{4eac} band");
        let index =
            MatchIndex::build(&[catalog("osaka", "\u{5927}\u{962a} 2024", "Same Artist", "Same Artist", Some(200))]);
        assert_eq!(index.best_match(&spotify("\u{6771}\u{4eac} 2024", &["Same Artist"], Some(200_000))), None);
        assert_eq!(
            matched_id(&index, &spotify("\u{5927}\u{962a} 2024", &["Same Artist"], Some(200_000))),
            Some("osaka".to_string())
        );
    }

    #[test]
    fn fallback_rejects_multiple_candidates() {
        let index = MatchIndex::build(&[
            catalog("a", "Song", "Other One", "Other One", Some(200)),
            catalog("b", "Song", "Other Two", "Other Two", Some(200)),
        ]);
        assert_eq!(index.best_match(&spotify("Song", &["Different Artist"], Some(200_000))), None);
    }

    #[test]
    fn fallback_rejects_three_second_gap() {
        let index = MatchIndex::build(&[catalog("t1", "Song", "Other Artist", "Other Artist", Some(200))]);
        assert_eq!(index.best_match(&spotify("Song", &["Different Artist"], Some(203_000))), None);
    }

    #[test]
    fn second_credited_artist_matches() {
        let mut track = catalog("t1", "Song", "Artist A", "", Some(200));
        track.artists.push("Artist B".to_string());
        let index = MatchIndex::build(&[track]);
        assert_eq!(matched_id(&index, &spotify("Song", &["Artist B"], Some(200_000))), Some("t1".to_string()));
    }

    #[test]
    fn fallback_without_spotify_artists() {
        let index = MatchIndex::build(&[catalog("t1", "Song", "Other Artist", "Other Artist", Some(201))]);
        assert_eq!(matched_id(&index, &spotify("Song", &[], Some(200_000))), Some("t1".to_string()));
        assert_eq!(index.best_match(&spotify("Song", &[], Some(210_000))), None);
    }

    #[test]
    fn tie_breaks_by_id() {
        let index = MatchIndex::build(&[
            catalog("b-id", "Song", "Artist", "Artist", Some(200)),
            catalog("a-id", "Song", "Artist", "Artist", Some(200)),
        ]);
        assert_eq!(matched_id(&index, &spotify("Song", &["Artist"], Some(200_000))), Some("a-id".to_string()));
    }

    #[test]
    fn empty_catalog_has_no_match() {
        let index = MatchIndex::build(&[]);
        assert_eq!(index.best_match(&spotify("Song", &["Artist"], Some(200_000))), None);
    }

    #[test]
    fn fuzzy_title_and_artist_match() {
        let index = MatchIndex::build(&[catalog("t1", "Golden Hour", "JVKE", "JVKE", Some(189))]);
        assert_eq!(matched_id(&index, &spotify("Golder Hour", &["JVKE"], Some(189_000))), Some("t1".to_string()));
        let artists = MatchIndex::build(&[catalog("t2", "Song", "Jonas Brother", "Jonas Brother", Some(200))]);
        assert_eq!(matched_id(&artists, &spotify("Song", &["Jonas Brothers"], Some(200_000))), Some("t2".to_string()));
    }

    #[test]
    fn swapped_title_without_shared_trigram_still_matches() {
        // Both titles share no trigram, but Jaro-Winkler stays above
        // the fuzzy gate, so no prefilter may reject the pair.
        let similarity = strsim::jaro_winkler("abcdefgh", "abdcefhg");
        assert_eq!((similarity * 10000.0).round(), 9333.0);
        let index = MatchIndex::build(&[catalog("t1", "abdcefhg", "Artist", "Artist", Some(200))]);
        let found = index.best_match(&spotify("abcdefgh", &["Artist"], Some(200_000))).expect("fuzzy pair matches");
        assert_eq!(found.id, "t1");
        assert_eq!((found.score * 10000.0).round(), 9633.0);
    }

    #[test]
    fn featuring_suffix_matches_plain_title() {
        let index = MatchIndex::build(&[catalog("t1", "Song", "Artist A", "Artist A", Some(200))]);
        assert_eq!(
            matched_id(&index, &spotify("Song (feat. Artist B)", &["Artist A"], Some(200_000))),
            Some("t1".to_string())
        );
        let remastered = MatchIndex::build(&[catalog("t2", "Song", "Artist A", "Artist A", Some(200))]);
        assert_eq!(
            matched_id(&remastered, &spotify("Song - Remastered 2011", &["Artist A"], Some(200_000))),
            Some("t2".to_string())
        );
    }

    #[test]
    fn fuzzy_prefilter_keeps_every_gate_passing_mutation() {
        for base in ["golden hour vibes", "silver lining tonight", "midnight city lights", "crimson"] {
            let index = MatchIndex::build(&[catalog("only", base, "Test Artist", "Test Artist", Some(200))]);
            let chars: Vec<char> = base.chars().collect();
            let mut mutations: Vec<String> = Vec::new();
            for at in 0..chars.len().saturating_sub(1) {
                let mut swapped = chars.clone();
                swapped.swap(at, at + 1);
                mutations.push(swapped.iter().collect());
            }
            for at in 0..chars.len() {
                let mut substituted = chars.clone();
                substituted[at] = if substituted[at] == 'x' { 'z' } else { 'x' };
                mutations.push(substituted.iter().collect());
            }
            for first in (0..chars.len().saturating_sub(3)).step_by(3) {
                let mut twice = chars.clone();
                twice.swap(first, first + 1);
                twice.swap(first + 2, first + 3);
                mutations.push(twice.iter().collect());
            }
            mutations.push("abcd".to_string());
            for mutated in mutations {
                let score = strsim::jaro_winkler(&normalize_title(&mutated), &normalize_title(base));
                let found = matched_id(&index, &spotify(&mutated, &["Test Artist"], Some(200_000)));
                if score >= TITLE_FUZZY_MIN {
                    assert_eq!(found.as_deref(), Some("only"), "base {base:?} mutated {mutated:?} score {score}");
                } else if mutated != base {
                    assert_eq!(found, None, "base {base:?} mutated {mutated:?} score {score}");
                }
            }
        }
        let short = MatchIndex::build(&[catalog("short", "Abcd", "Test Artist", "Test Artist", Some(200))]);
        assert!(strsim::jaro_winkler("acbd", "abcd") >= TITLE_FUZZY_MIN);
        assert_eq!(matched_id(&short, &spotify("Acbd", &["Test Artist"], Some(200_000))), Some("short".to_string()));
    }

    #[test]
    fn unrelated_title_has_no_match() {
        let index = MatchIndex::build(&[catalog("t1", "Alpha", "Artist", "Artist", Some(200))]);
        assert_eq!(index.best_match(&spotify("Omega", &["Artist"], Some(200_000))), None);
        let wrong_artist_only = MatchIndex::build(&[catalog("t2", "Alpha", "Other", "Other", Some(200))]);
        assert_eq!(wrong_artist_only.best_match(&spotify("Omega", &["Artist"], Some(200_000))), None);
    }
}
