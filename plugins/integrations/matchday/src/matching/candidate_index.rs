//! A token -> candidate inverted index that narrows the events a stream is
//! scored against.
//!
//! An event can only clear a token-set floor against a stream it shares a word
//! with, so indexing the identity-bearing words of every candidate lets a
//! stream visit only the events that share one. The index narrows; it never
//! decides a match. When it cannot speak — no tokens on the stream — the caller
//! keeps the full candidate list, because matching nothing would be a worse
//! answer than matching everything.
//!
//! What is indexed is load-bearing: full names alone lose abbreviation streams
//! ("MORG vs. ASU" shares no word with "Arizona State Sun Devils"), so short
//! names and abbreviations are indexed too. Two-letter codes are added
//! explicitly, because the general tokenizer drops fragments that short.

use crate::{
    matching::{constants::is_abbreviation_stopword, normalizer::normalize_text},
    model::Event,
};
use std::collections::{BTreeMap, BTreeSet};

/// Words that carry no identity and would drag in huge postings lists: most
/// matchup streams contain "vs" or "at" somewhere.
const STOPWORDS: [&str; 10] = ["vs", "v", "at", "the", "and", "de", "fc", "sc", "afc", "cf"];

/// Two-character fragments ("st", "fc", a stray initial) match far too much to
/// narrow anything.
const MIN_TOKEN_LEN: usize = 3;

fn is_stopword(token: &str) -> bool { STOPWORDS.contains(&token) }

/// The identity-bearing words of `text`, normalized the way scoring sees them.
#[must_use]
pub fn tokenize(text: &str) -> BTreeSet<String> {
    if text.is_empty() {
        return BTreeSet::new();
    }
    normalize_text(text)
        .split_whitespace()
        .filter(|token| token.chars().count() >= MIN_TOKEN_LEN && !is_stopword(token))
        .map(str::to_string)
        .collect()
}

/// Every word an event could be recognized by: both teams' full names, short
/// names and abbreviations, plus their two-letter codes.
#[must_use]
pub fn event_tokens(event: &Event) -> BTreeSet<String> {
    let mut tokens = BTreeSet::new();
    for side in [&event.home, &event.away] {
        tokens.extend(tokenize(&side.name));
        tokens.extend(tokenize(&side.short_name));
        tokens.extend(tokenize(&side.abbreviation));
        let abbreviation = normalize_text(&side.abbreviation);
        let letters = abbreviation.chars().count();
        if letters == 2
            && abbreviation.chars().all(char::is_alphabetic)
            && !is_stopword(&abbreviation)
            && !is_abbreviation_stopword(&abbreviation)
        {
            tokens.insert(abbreviation);
        }
    }
    tokens
}

/// Token -> positions in one fixed candidate sequence.
#[derive(Debug, Clone, Default)]
pub struct CandidateTokenIndex {
    postings: BTreeMap<String, Vec<usize>>,
    candidate_count: usize,
}

impl CandidateTokenIndex {
    /// Builds the index over `(league, event)` candidates.
    #[must_use]
    pub fn new(candidates: &[(String, Event)]) -> Self {
        Self::from_events(candidates.iter().map(|(_league, event)| event))
    }

    /// Builds the index over events in the order they are given.
    #[must_use]
    pub fn from_events<'e>(events: impl IntoIterator<Item = &'e Event>) -> Self {
        let mut postings: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        let mut candidate_count = 0usize;
        for (position, event) in events.into_iter().enumerate() {
            for token in event_tokens(event) {
                postings.entry(token).or_default().push(position);
            }
            candidate_count += 1;
        }
        Self { postings, candidate_count }
    }

    /// The number of distinct tokens in the index.
    #[must_use]
    pub fn len(&self) -> usize { self.postings.len() }

    /// Whether the index holds no tokens at all.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.postings.is_empty() }

    /// Candidate positions sharing a token with `tokens`, in candidate order.
    ///
    /// `None` means the index cannot speak: the stream has no tokens, or the
    /// list handed back is not the one the index was built over. An empty
    /// vector is a real answer — the stream has tokens and no candidate shares
    /// one.
    #[must_use]
    pub fn narrow(&self, tokens: &BTreeSet<String>, candidates: &[(String, Event)]) -> Option<Vec<usize>> {
        if candidates.len() != self.candidate_count {
            return None;
        }
        self.positions(tokens)
    }

    /// Positions sharing a token with `tokens`, in indexed order.
    ///
    /// `None` means the stream has no tokens, so the index cannot speak. An
    /// empty vector is a real answer: the stream has tokens and no indexed
    /// event shares one. The caller is responsible for narrowing a sequence
    /// this index was built over.
    #[must_use]
    pub fn positions(&self, tokens: &BTreeSet<String>) -> Option<Vec<usize>> {
        if tokens.is_empty() {
            return None;
        }
        let mut positions: BTreeSet<usize> = BTreeSet::new();
        for token in tokens {
            if let Some(hits) = self.postings.get(token) {
                positions.extend(hits.iter().copied());
            }
        }
        Some(positions.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{event_tokens, tokenize, CandidateTokenIndex};

    fn event(home: &str, away: &str, home_abbr: &str) -> crate::model::Event {
        serde_json::from_value(serde_json::json!({
            "id": "e1",
            "league": "mlb",
            "sport": "baseball",
            "start_unix": 1_790_000_000_i64,
            "home": {"id": "h", "provider": "espn", "name": home, "short_name": home.split(' ').next_back().unwrap_or(""), "abbreviation": home_abbr, "league": "mlb", "sport": "baseball"},
            "away": {"id": "a", "provider": "espn", "name": away, "short_name": away.split(' ').next_back().unwrap_or(""), "abbreviation": "SEA", "league": "mlb", "sport": "baseball"},
            "status": {"state": "scheduled"}
        }))
        .expect("an event parses")
    }

    #[test]
    fn tokenize_drops_stopwords_and_short_fragments() {
        let tokens = tokenize("FC Barcelona vs. Real Madrid at the Bernabeu");
        assert!(tokens.contains("barcelona"));
        assert!(tokens.contains("madrid"));
        assert!(tokens.contains("bernabeu"));
        assert!(!tokens.contains("vs"));
        assert!(!tokens.contains("at"));
        assert!(!tokens.contains("fc"));
        assert!(!tokens.contains("the"));
        assert!(!tokens.contains("de"));
    }

    #[test]
    fn tokenize_normalizes_accents_and_punctuation() {
        let tokens = tokenize("Borussia Mönchengladbach");
        assert!(tokens.contains("monchengladbach"), "{tokens:?}");
    }

    #[test]
    fn tokenize_of_blank_text_is_empty() {
        assert!(tokenize("").is_empty());
        assert!(tokenize("   @ | ").is_empty());
    }

    #[test]
    fn event_tokens_include_short_names_and_two_letter_codes() {
        let tokens = event_tokens(&event("Kansas City Royals", "Seattle Mariners", "KC"));
        assert!(tokens.contains("kansas"));
        assert!(tokens.contains("royals"));
        assert!(tokens.contains("mariners"));
        // The two-letter code is indexed explicitly.
        assert!(tokens.contains("kc"), "{tokens:?}");
        assert!(tokens.contains("sea"), "{tokens:?}");
    }

    #[test]
    fn a_two_letter_stopword_code_is_never_indexed() {
        let tokens = event_tokens(&event("Dayton Flyers", "South Florida Bulls", "DE"));
        assert!(!tokens.contains("de"), "{tokens:?}");
    }

    #[test]
    fn narrowing_returns_shared_candidates_in_order() {
        let candidates = vec![
            ("mlb".to_string(), event("Kansas City Royals", "Seattle Mariners", "KC")),
            ("mlb".to_string(), event("Boston Red Sox", "New York Yankees", "BOS")),
            ("mlb".to_string(), event("Chicago Cubs", "Los Angeles Dodgers", "CHC")),
        ];
        let index = CandidateTokenIndex::new(&candidates);
        let tokens = tokenize("Royals");
        let positions = index.narrow(&tokens, &candidates).expect("tokens exist");
        assert_eq!(positions, vec![0]);
        let tokens = tokenize("Dodgers vs Yankees");
        assert_eq!(index.narrow(&tokens, &candidates).expect("tokens exist"), vec![1, 2]);
    }

    #[test]
    fn narrowing_cannot_speak_without_tokens() {
        let candidates = vec![("mlb".to_string(), event("Kansas City Royals", "Seattle Mariners", "KC"))];
        let index = CandidateTokenIndex::new(&candidates);
        assert_eq!(index.narrow(&tokenize(""), &candidates), None);
        assert_eq!(index.narrow(&tokenize("at vs the"), &candidates), None);
    }

    #[test]
    fn narrowing_an_unknown_shortlist_is_refused() {
        let candidates = vec![("mlb".to_string(), event("Kansas City Royals", "Seattle Mariners", "KC"))];
        let index = CandidateTokenIndex::new(&candidates);
        let other: Vec<(String, crate::model::Event)> = Vec::new();
        assert_eq!(index.narrow(&tokenize("royals"), &other), None);
    }

    #[test]
    fn a_stream_sharing_no_word_gets_an_empty_shortlist() {
        let candidates = vec![("mlb".to_string(), event("Kansas City Royals", "Seattle Mariners", "KC"))];
        let index = CandidateTokenIndex::new(&candidates);
        let tokens = tokenize("Arsenal");
        assert_eq!(index.narrow(&tokens, &candidates), Some(Vec::new()));
    }
}
