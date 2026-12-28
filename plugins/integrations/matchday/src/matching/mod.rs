//! Stream-name classification and matching of provider streams to events.
//!
//! The pipeline has three pure stages:
//!
//! | Stage | Module | What it does |
//! | --- | --- | --- |
//! | normalize | [`normalizer`] | repairs mojibake, strips provider and status prefixes, translates cities, extracts date/time/timezone |
//! | classify | [`classifier`] | picks the matching strategy and extracts the two sides (teams, fighters, a single team) |
//! | result | [`result`] | the outcome types and failure reasons the matcher reports |
//! | score | [`fuzz`] | token-set, ratio and partial-ratio scores |
//! | identify | [`identity`] | team identity index: fixture veto and side refinement |
//! | route | [`matcher`] | classify, route, and remember a verdict |
//!
//! Scoring runs on [`fuzz`] (normalized Indel similarity and the token-set
//! score built on it), and [`identity`] answers the prior question — do these
//! two sides name teams that could meet? — with a veto-only team index.
//! [`candidate_index`] narrows the events a stream is scored against,
//! [`country`] resolves localized country names, and [`stream_filter`] decides
//! which streams enter matching at all. [`team_matcher`] scores a matchup,
//! [`event_matcher`] a fight card, [`racing_matcher`] a race weekend,
//! [`tennis_matcher`] a tennis match or day feed, and [`matcher`] routes one
//! stream end to end, with the match caches. [`mma_segments`] and
//! [`racing_segments`] split a matched card or weekend into its segment
//! channels.
//!
//! Keyword and alias tables live in [`detection`] and are compiled from
//! `data/matching/*.json`; user keywords are passed in and take precedence.

pub mod candidate_index;
pub mod classifier;
pub mod constants;
pub mod country;
pub mod detection;
pub mod event_matcher;
pub mod feed;
pub mod fuzz;
pub mod identity;
pub mod matcher;
pub mod mma_segments;
pub mod normalizer;
pub mod racing_matcher;
pub mod racing_segments;
pub mod result;
pub mod stream_filter;
pub mod team_matcher;
pub mod tennis_matcher;

/// A hint that names either one value or several.
///
/// Umbrella brands resolve to more than one league (`NCAAB` -> both college
/// basketball leagues) and ambiguous sport words to more than one sport
/// (`football` -> soccer and American football).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hint {
    One(String),
    Many(Vec<String>),
}

impl Hint {
    /// Builds a hint from the codes a detection produced: none, one, or many.
    #[must_use]
    pub fn from_codes(codes: Vec<String>) -> Option<Self> {
        match codes.len() {
            0 => None,
            1 => codes.into_iter().next().map(Hint::One),
            _ => Some(Hint::Many(codes)),
        }
    }

    /// The single value, when this hint is not an umbrella.
    #[must_use]
    pub fn as_single(&self) -> Option<&str> {
        match self {
            Hint::One(value) => Some(value),
            Hint::Many(_) => None,
        }
    }

    /// Every value the hint names, in detection order.
    pub fn iter(&self) -> Box<dyn Iterator<Item = &str> + '_> {
        match self {
            Hint::One(value) => Box::new(std::iter::once(value.as_str())),
            Hint::Many(values) => Box::new(values.iter().map(String::as_str)),
        }
    }

    /// The number of values the hint names.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Hint::One(_) => 1,
            Hint::Many(values) => values.len(),
        }
    }

    /// Whether the hint names no value at all. A detection never produces an
    /// empty umbrella, so this is false in practice; it exists so `len` reads
    /// as a normal size accessor.
    #[must_use]
    pub fn is_empty(&self) -> bool { self.len() == 0 }

    /// Whether the hint names a single value equal to `other`, ignoring case.
    #[must_use]
    pub fn eq_ignore_case(&self, other: &str) -> bool {
        self.as_single().is_some_and(|value| value.eq_ignore_ascii_case(other))
    }
}

/// The zone a stream's written date and clock are in: the zone the name states,
/// else the configured source zone. `None` means unknown, which is not the user
/// timezone — a stated-time gate only acts on a known zone.
#[must_use]
pub fn stream_timezone(extracted: Option<&str>, configured: Option<chrono_tz::Tz>) -> Option<chrono_tz::Tz> {
    extracted.and_then(|name| name.parse::<chrono_tz::Tz>().ok()).or(configured)
}

#[cfg(test)]
mod tests;
