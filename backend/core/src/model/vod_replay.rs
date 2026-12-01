//! A replay key identifies a start on a channel, not an arbitrary programme at that time.
//! The caller resolves each published movie link to its visible preferred edition before the decision.
use shared::model::{EpgProgramme, VirtualId, VodMovieIds};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoReplay {
    Unavailable,
    Ambiguous,
}

/// The exact edition to serve, or why this key cannot offer replay.
pub type ReplayDecision = Result<VirtualId, NoReplay>;

#[derive(Clone, Eq, Hash, PartialEq)]
pub struct MovieLink {
    pub tmdb: u32,
    pub editions: VodMovieIds,
}

#[derive(Clone, Eq, Hash, PartialEq)]
struct LinkedAiring {
    start: i64,
    stop: i64,
    movie: MovieLink,
}

impl LinkedAiring {
    fn from_programme(row: &EpgProgramme) -> Option<Self> {
        let editions = row.vod_movie_ids.clone()?;
        Some(Self { start: row.start, stop: row.stop, movie: MovieLink { editions, tmdb: row.tmdb_movie_id()? } })
    }
}

/// All rows in a slot share a start. Resolve ambiguity before checking coverage:
/// two visible editions do not become unambiguous when the shorter row ends.
fn decide_slot(rows: &[LinkedAiring], at: i64, visible: &impl Fn(&MovieLink) -> Option<VirtualId>) -> ReplayDecision {
    let mut resolved = rows.iter().filter_map(|row| visible(&row.movie).map(|id| (row, id)));
    let (first, edition) = resolved.next().ok_or(NoReplay::Unavailable)?;
    let mut stop = first.stop;
    for (row, id) in resolved {
        if id != edition {
            return Err(NoReplay::Ambiguous);
        }
        stop = stop.max(row.stop);
    }
    (first.start..stop).contains(&at).then_some(edition).ok_or(NoReplay::Unavailable)
}

/// Only linked, ended airings whose stop is inside the window, in published start order.
/// Retains no guide text, user configuration or movie URLs.
pub struct ReplayCandidates(Vec<LinkedAiring>);

impl ReplayCandidates {
    pub fn new(programmes: &[EpgProgramme], days: u16, now: i64) -> Self {
        if days == 0 {
            return Self(Vec::new());
        }
        let window = now.saturating_sub(i64::from(days) * 86_400)..=now;
        Self(
            programmes
                .iter()
                .filter(|p| p.start < p.stop && window.contains(&p.stop))
                .filter_map(LinkedAiring::from_programme)
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub fn movies(&self) -> impl Iterator<Item = &MovieLink> { self.0.iter().map(|row| &row.movie) }

    fn playable_starts<'a>(
        &'a self,
        visible: &'a impl Fn(&MovieLink) -> Option<VirtualId>,
    ) -> impl Iterator<Item = (&'a [LinkedAiring], VirtualId)> {
        self.0
            .chunk_by(|a, b| a.start == b.start)
            .filter_map(move |slot| decide_slot(slot, slot[0].start, visible).ok().map(|edition| (slot, edition)))
    }

    pub fn has_playable(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> bool {
        self.playable_starts(&visible).next().is_some()
    }

    pub fn advertised(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> AdvertisedAirings {
        let mut airings = HashSet::new();
        for (slot, edition) in self.playable_starts(&visible) {
            airings.extend(slot.iter().filter(|row| visible(&row.movie) == Some(edition)).cloned());
        }
        AdvertisedAirings(airings)
    }
}

/// Row membership, not just start-key membership: a hidden or out-of-window sibling is not advertised.
#[derive(Default)]
pub struct AdvertisedAirings(HashSet<LinkedAiring>);

impl AdvertisedAirings {
    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub fn contains(&self, row: &EpgProgramme) -> bool {
        !self.0.is_empty() && LinkedAiring::from_programme(row).is_some_and(|airing| self.0.contains(&airing))
    }
}

/// UTC request time, retaining the precision of the player's key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReplayStart {
    Second(i64),
    Minute(i64),
}

impl ReplayStart {
    /// Choose the key from the whole, start-sorted schedule before filtering movies.
    /// A hidden or unidentified airing must not make a minute precise or redirect it to an older movie.
    pub fn select(self, programmes: &[EpgProgramme], days: u16, now: i64) -> Result<ReplaySlot, NoReplay> {
        let at = match self {
            Self::Minute(minute) => {
                let lo = programmes.partition_point(|p| p.start < minute);
                let hi = programmes.partition_point(|p| p.start <= minute.saturating_add(59));
                match &programmes[lo..hi] {
                    [first, .., last] if first.start != last.start => return Err(NoReplay::Ambiguous),
                    [first, ..] => first.start,
                    [] => minute,
                }
            }
            Self::Second(ts) => ts,
        };
        let prefix = &programmes[..programmes.partition_point(|p| p.start <= at)];
        let key = prefix.iter().rev().find(|p| p.start == at || at < p.stop).ok_or(NoReplay::Unavailable)?.start;
        let lo = prefix.partition_point(|p| p.start < key);
        let hi = prefix.partition_point(|p| p.start <= key);
        Ok(ReplaySlot { at, candidates: ReplayCandidates::new(&prefix[lo..hi], days, now) })
    }
}

pub struct ReplaySlot {
    at: i64,
    candidates: ReplayCandidates,
}

impl ReplaySlot {
    pub fn movies(&self) -> impl Iterator<Item = &MovieLink> { self.candidates.movies() }

    pub fn decide(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> ReplayDecision {
        decide_slot(&self.candidates.0, self.at, &visible)
    }
}

#[cfg(test)]
mod tests;
