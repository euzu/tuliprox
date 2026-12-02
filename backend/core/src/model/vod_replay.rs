//! A replay key identifies a start on a channel, not an arbitrary programme at that time.
//! The caller resolves each published movie link to its visible preferred edition before the decision.
use shared::model::{EpgProgramme, VirtualId, VodMovieIds};
use std::{borrow::Cow, collections::HashSet};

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

/// Resolve the whole start slot before checking coverage: two visible editions
/// do not become unambiguous when the shorter row ends.
fn resolve_slot(
    rows: &[LinkedAiring],
    visible: &impl Fn(&MovieLink) -> Option<VirtualId>,
) -> Result<(VirtualId, i64), NoReplay> {
    let mut resolved = rows.iter().filter_map(|row| visible(&row.movie).map(|id| (row, id)));
    let (first, edition) = resolved.next().ok_or(NoReplay::Unavailable)?;
    let mut stop = first.stop;
    for (row, id) in resolved {
        if id != edition {
            return Err(NoReplay::Ambiguous);
        }
        stop = stop.max(row.stop);
    }
    Ok((edition, stop))
}

/// The replay window is inclusive at both ends and is measured from the end of each airing.
fn linked_airings(programmes: &[EpgProgramme], days: u16, now: i64) -> Vec<LinkedAiring> {
    if days == 0 {
        return Vec::new();
    }
    let window = now.saturating_sub(i64::from(days) * 86_400)..=now;
    programmes
        .iter()
        .filter(|p| p.start < p.stop && window.contains(&p.stop))
        .filter_map(LinkedAiring::from_programme)
        .collect()
}

/// Both replay lookup and advertising group airings by start. Published guides are already
/// ordered; normalize an out-of-order guide once rather than splitting equal starts into different slots.
pub struct ReplaySchedule<'a>(Cow<'a, [EpgProgramme]>);

impl<'a> ReplaySchedule<'a> {
    pub fn new(rows: &'a [EpgProgramme]) -> Self {
        let mut rows = Cow::Borrowed(rows);
        if !rows.is_sorted_by_key(|p| p.start) {
            rows.to_mut().sort_by_key(|p| p.start);
        }
        Self(rows)
    }

    pub fn candidates(&self, days: u16, now: i64) -> ReplayCandidates {
        ReplayCandidates(linked_airings(&self.0, days, now))
    }
}

/// Only linked, ended airings whose stop is inside the window, in published start order.
/// Retains no guide text, user configuration or movie URLs.
pub struct ReplayCandidates(Vec<LinkedAiring>);

impl ReplayCandidates {
    pub fn is_empty(&self) -> bool { self.0.is_empty() }

    pub fn movies(&self) -> impl Iterator<Item = &MovieLink> { self.0.iter().map(|row| &row.movie) }

    fn playable_slots<'a>(
        &'a self,
        visible: &'a impl Fn(&MovieLink) -> Option<VirtualId>,
    ) -> impl Iterator<Item = (&'a [LinkedAiring], VirtualId)> {
        self.0
            .chunk_by(|a, b| a.start == b.start)
            .filter_map(move |slot| resolve_slot(slot, visible).ok().map(|(edition, _)| (slot, edition)))
    }

    pub fn has_playable(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> bool {
        self.playable_slots(&visible).next().is_some()
    }

    pub fn advertised(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> AdvertisedAirings {
        let mut airings = HashSet::new();
        for (slot, edition) in self.playable_slots(&visible) {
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

impl ReplaySchedule<'_> {
    /// Choose the key from the whole schedule before filtering movies. A hidden or unidentified
    /// airing must not make a minute precise or redirect it to an older movie.
    pub fn select(&self, start: ReplayStart, days: u16, now: i64) -> Result<ReplaySlot, NoReplay> {
        let programmes = self.0.as_ref();
        let at = match start {
            ReplayStart::Minute(minute) => {
                let lo = programmes.partition_point(|p| p.start < minute);
                let hi = programmes.partition_point(|p| p.start <= minute.saturating_add(59));
                match &programmes[lo..hi] {
                    [first, .., last] if first.start != last.start => return Err(NoReplay::Ambiguous),
                    [first, ..] => first.start,
                    [] => minute,
                }
            }
            ReplayStart::Second(ts) => ts,
        };
        let prefix = &programmes[..programmes.partition_point(|p| p.start <= at)];
        let key = prefix.iter().rev().find(|p| p.start == at || at < p.stop).ok_or(NoReplay::Unavailable)?.start;
        let lo = prefix.partition_point(|p| p.start < key);
        let hi = prefix.partition_point(|p| p.start <= key);
        Ok(ReplaySlot { at, airings: linked_airings(&prefix[lo..hi], days, now) })
    }
}

pub struct ReplaySlot {
    // Selection guarantees the slot starts at or before this time.
    at: i64,
    airings: Vec<LinkedAiring>,
}

impl ReplaySlot {
    pub fn movies(&self) -> impl Iterator<Item = &MovieLink> { self.airings.iter().map(|row| &row.movie) }

    pub fn decide(&self, visible: impl Fn(&MovieLink) -> Option<VirtualId>) -> ReplayDecision {
        let (edition, stop) = resolve_slot(&self.airings, &visible)?;
        (self.at < stop).then_some(edition).ok_or(NoReplay::Unavailable)
    }
}

#[cfg(test)]
mod tests;
