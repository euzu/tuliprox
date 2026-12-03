//! Sorting channels and placing them on numbers.
//!
//! The global sort is deterministic: a priority team (its float scope), sport
//! order, league order, start time, event id, then the main channel before its
//! keyword variants. `start_time` order moves the start time ahead of sport
//! and league. Feeds and keyword variants of one event always stay adjacent.
//!
//! Placement happens inside each lane. `compact` re-numbers every run in sort
//! order. `gap` and `strict` are sticky: a channel that already holds a valid
//! number never moves, and only unplaced channels are assigned — `gap` into a
//! free slot near their neighbours, `strict` at the end of the used range. A
//! full re-layout (the daily reset) re-grids every channel by priority; it is
//! the only time a held number moves.

use super::lanes::{
    ChannelKey, ChannelKind, ChannelOrderMode, Lane, LaneResolver, NumberingSettings, PriorityScope, StabilityMode,
    DEFAULT_SORT_PRIORITY, MAX_CHANNEL,
};
use crate::time::resolve_tz;
use chrono::DateTime;
use std::collections::{BTreeMap, BTreeSet};

/// One channel as the number allocator sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NumberingChannel {
    /// The stable channel id (its tvg id).
    pub id: String,
    /// The event id with its segment; channels of one event share it.
    pub event_id: String,
    /// The event's start, unix seconds; `None` sorts last.
    pub event_start_unix: Option<i64>,
    pub sport: String,
    pub league: String,
    pub home_team: String,
    pub away_team: String,
    pub keyword: Option<String>,
    pub season_type: Option<String>,
    pub segment: Option<String>,
    pub kind: Option<ChannelKind>,
}

impl NumberingChannel {
    /// The lane-resolution key of this channel.
    fn lane_key(&self) -> ChannelKey<'_> {
        ChannelKey {
            sport: &self.sport,
            league: &self.league,
            home_team: &self.home_team,
            away_team: &self.away_team,
            season_type: self.season_type.as_deref(),
            segment: self.segment.as_deref(),
            keyword: self.keyword.as_deref(),
            kind: self.kind,
        }
    }
}

/// A previous number of one channel.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviousNumber {
    /// The number the channel held, if any.
    pub number: Option<i64>,
    /// Whether the number was locked (sticky modes keep it).
    pub locked: bool,
}

/// The number a channel was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberAssignment {
    pub id: String,
    pub number: i64,
    pub locked: bool,
}

/// A channel whose number changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumberMove {
    pub id: String,
    pub old_number: Option<i64>,
    pub new_number: i64,
}

/// The result of one numbering pass.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NumberingOutcome {
    pub assignments: Vec<NumberAssignment>,
    pub moves: Vec<NumberMove>,
    /// Channels the range could not hold.
    pub unplaced: Vec<String>,
    /// Whether a full re-layout ran.
    pub reset: bool,
}

impl NumberingOutcome {
    /// The assigned number of a channel.
    #[must_use]
    pub fn number_of(&self, id: &str) -> Option<i64> {
        self.assignments.iter().find(|assignment| assignment.id == id).map(|assignment| assignment.number)
    }
}

#[derive(Debug, Clone)]
struct Entry<'a> {
    channel: &'a NumberingChannel,
    old_number: Option<i64>,
    locked: bool,
}

impl Entry<'_> {
    fn id(&self) -> &str { &self.channel.id }
}

/// Priority-team tiers for one channel: (all, sport, league), 0 for floating.
fn priority_tiers(channel: &NumberingChannel, scopes: &BTreeMap<(String, String), PriorityScope>) -> (i64, i64, i64) {
    let sport = channel.sport.trim().to_ascii_lowercase();
    let home = scopes.get(&(sport.clone(), channel.home_team.trim().to_ascii_lowercase()));
    let away = scopes.get(&(sport, channel.away_team.trim().to_ascii_lowercase()));
    let matched: Vec<PriorityScope> = home.into_iter().chain(away).copied().collect();
    let all = i64::from(!matched.contains(&PriorityScope::All));
    let sport_tier = i64::from(!matched.iter().any(|scope| matches!(scope, PriorityScope::All | PriorityScope::Sport)));
    let league_tier = i64::from(matched.is_empty());
    (all, sport_tier, league_tier)
}

fn sort_key(
    channel: &NumberingChannel,
    settings: &NumberingSettings,
    scopes: &BTreeMap<(String, String), PriorityScope>,
) -> (i64, i64, i64, i64, i64, i64, String, (i64, String)) {
    let sport = channel.sport.trim().to_ascii_lowercase();
    let league = channel.league.trim().to_ascii_lowercase();
    let (all_tier, sport_tier, league_tier) = priority_tiers(channel, scopes);
    let sport_priority = settings.sport_order.get(&sport).copied().unwrap_or(DEFAULT_SORT_PRIORITY);
    let league_priority = settings.league_order.get(&(sport, league.clone())).copied().unwrap_or(DEFAULT_SORT_PRIORITY);
    let start = channel.event_start_unix.unwrap_or(i64::MAX);
    let keyword_sort = match channel.keyword.as_deref().map(str::trim).filter(|keyword| !keyword.is_empty()) {
        Some(keyword) => (1, keyword.to_string()),
        None => (0, String::new()),
    };
    if settings.order == ChannelOrderMode::StartTime {
        (
            all_tier,
            start,
            sport_priority,
            sport_tier,
            league_priority,
            league_tier,
            channel.event_id.clone(),
            keyword_sort,
        )
    } else {
        (
            all_tier,
            sport_priority,
            sport_tier,
            league_priority,
            league_tier,
            start,
            channel.event_id.clone(),
            keyword_sort,
        )
    }
}

/// Channels in global numbering order.
#[must_use]
pub fn sort_channels<'a>(settings: &NumberingSettings, channels: &'a [NumberingChannel]) -> Vec<&'a NumberingChannel> {
    let scopes = settings.priority_team_scopes();
    let mut sorted: Vec<&NumberingChannel> = channels.iter().collect();
    sorted.sort_by_key(|channel| sort_key(channel, settings, &scopes));
    sorted
}

/// The partition key of a lane: its start, with the default lane kept apart
/// even when a pinned block starts at the same number.
fn lane_slot(lane: &Lane) -> Option<i64> {
    if lane.is_default() {
        None
    } else {
        Some(lane.start)
    }
}

/// The last number a lane may use.
#[must_use]
pub fn lane_end(settings: &NumberingSettings, lane: &Lane) -> i64 {
    if let Some(end) = lane.end {
        return end.min(MAX_CHANNEL);
    }
    if lane.is_default() {
        settings.range_end.unwrap_or(MAX_CHANNEL).min(MAX_CHANNEL)
    } else {
        MAX_CHANNEL
    }
}

/// The lowest free number in `[start, end]`.
#[must_use]
pub fn first_free(start: i64, end: i64, used: &BTreeSet<i64>) -> Option<i64> {
    let mut number = start;
    while used.contains(&number) {
        number = number.saturating_add(1);
        if number > end {
            return None;
        }
    }
    (number <= end).then_some(number)
}

/// The next free number for one new channel.
///
/// A full bounded block overflows into the default lane rather than failing.
#[must_use]
pub fn allocate(settings: &NumberingSettings, key: &ChannelKey, used: &BTreeSet<i64>) -> Option<i64> {
    let resolver = LaneResolver::new(settings);
    let lane = resolver.resolve(key);
    if let Some(number) = first_free(lane.start, lane_end(settings, lane), used) {
        return Some(number);
    }
    if lane.is_default() {
        return None;
    }
    let default = resolver.default_lane();
    first_free(default.start, lane_end(settings, default), used)
}

/// Whether the daily full re-layout should run now.
///
/// Only the sticky modes reset, and only once per local day at or after the
/// configured time. An armed one-shot re-layout bypasses both the time gate
/// and the enabled toggle.
#[must_use]
pub fn should_run_reset(
    settings: &NumberingSettings,
    now_unix: i64,
    last_reset_unix: Option<i64>,
    relayout_pending: bool,
) -> bool {
    if !settings.stability.is_sticky() {
        return false;
    }
    if relayout_pending {
        return true;
    }
    if !settings.reset_enabled {
        return false;
    }
    let tz = resolve_tz(&settings.timezone).unwrap_or(chrono_tz::Tz::UTC);
    let Some(now_local) = DateTime::from_timestamp(now_unix, 0).map(|instant| instant.with_timezone(&tz)) else {
        return false;
    };
    let hour = (settings.reset_time_minutes / 60).min(23);
    let minute = (settings.reset_time_minutes % 60).min(59);
    let Some(naive) = now_local.date_naive().and_hms_opt(hour, minute, 0) else {
        return false;
    };
    // A reset time inside a spring-forward gap does not exist as written; it
    // resolves to the first instant after the gap so the reset still runs.
    let Some(boundary_unix) = crate::time::local_to_unix(&tz, naive) else {
        return false;
    };
    if now_unix < boundary_unix {
        return false;
    }
    last_reset_unix.is_none_or(|last| last < boundary_unix)
}

fn is_anchor(entry: &Entry, lane_start: i64, end: i64, ext: &BTreeSet<i64>) -> bool {
    match entry.old_number {
        Some(number) => entry.locked && !ext.contains(&number) && lane_start <= number && number <= end,
        None => false,
    }
}

fn free_run(used: &BTreeSet<i64>, start: i64, count: i64, end: i64) -> bool {
    start.saturating_add(count - 1) <= end && (0..count).all(|offset| !used.contains(&start.saturating_add(offset)))
}

fn first_free_run(used: &BTreeSet<i64>, start: i64, hi: i64, count: i64, range_start: i64, end: i64) -> Option<i64> {
    let mut candidate = start.max(range_start);
    while candidate.saturating_add(count - 1) < hi && candidate.saturating_add(count - 1) <= end {
        if free_run(used, candidate, count, end) {
            return Some(candidate);
        }
        candidate = candidate.saturating_add(1);
    }
    None
}

fn gap_start(range_start: i64, previous_end: i64, step: i64) -> i64 {
    if previous_end < range_start {
        range_start
    } else {
        previous_end.saturating_add(step)
    }
}

fn append_block(
    used: &BTreeSet<i64>,
    locked: &BTreeSet<i64>,
    range_start: i64,
    end: i64,
    step: i64,
    on_grid: bool,
    count: i64,
) -> Option<i64> {
    let base = locked.iter().max().copied().unwrap_or(range_start - 1);
    let mut start = if on_grid { gap_start(range_start, base, step) } else { base.saturating_add(1).max(range_start) };
    while start <= end {
        if free_run(used, start, count, end) {
            return Some(start);
        }
        start = start.saturating_add(if on_grid { step } else { 1 });
    }
    None
}

/// Consecutive runs of channels sharing an event id, in sorted order.
fn group_consecutive(entries: &[Entry]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match groups.last_mut() {
            Some(group)
                if group
                    .first()
                    .and_then(|first| entries.get(*first))
                    .is_some_and(|first| first.channel.event_id == entry.channel.event_id) =>
            {
                group.push(index);
            }
            _ => groups.push(vec![index]),
        }
    }
    groups
}

struct Placed {
    index: usize,
    number: i64,
}

fn place_compact(entries: &[Entry], start: i64, end: i64, used: &mut BTreeSet<i64>) -> (Vec<Placed>, Vec<usize>) {
    let mut placed = Vec::new();
    let mut leftover = Vec::new();
    let mut next = start;
    while used.contains(&next) {
        next = next.saturating_add(1);
    }
    for (index, _) in entries.iter().enumerate() {
        if next > end {
            leftover = (index..entries.len()).collect();
            break;
        }
        used.insert(next);
        placed.push(Placed { index, number: next });
        next = next.saturating_add(1);
        while used.contains(&next) {
            next = next.saturating_add(1);
        }
    }
    (placed, leftover)
}

fn place_sticky(
    entries: &[Entry],
    mode: StabilityMode,
    gap_size: i64,
    range_start: i64,
    end: i64,
    used: &mut BTreeSet<i64>,
    ext: &BTreeSet<i64>,
) -> (Vec<Placed>, Vec<usize>) {
    let step = if mode == StabilityMode::Gap && gap_size > 0 { gap_size } else { 1 };
    let mut lock_numbers: BTreeSet<i64> = entries
        .iter()
        .filter_map(|entry| is_anchor(entry, range_start, end, ext).then_some(entry.old_number).flatten())
        .collect();

    let groups = group_consecutive(entries);
    let group_count = groups.len();
    let mut next_anchor_after: Vec<Option<i64>> = vec![None; group_count];
    let mut upcoming: Option<i64> = None;
    for (group_index, next_anchor) in next_anchor_after.iter_mut().enumerate().rev() {
        *next_anchor = upcoming;
        let anchor_min = groups
            .get(group_index)
            .into_iter()
            .flatten()
            .filter_map(|index| entries.get(*index))
            .filter(|entry| is_anchor(entry, range_start, end, ext))
            .filter_map(|entry| entry.old_number)
            .min();
        if anchor_min.is_some() {
            upcoming = anchor_min;
        }
    }

    let mut placed: Vec<Placed> = Vec::new();
    let mut leftover: Vec<usize> = Vec::new();
    let mut lo = range_start - 1;
    let mut stopped = false;

    for (group_index, group) in groups.iter().enumerate() {
        let anchors: Vec<usize> = group
            .iter()
            .copied()
            .filter(|index| entries.get(*index).is_some_and(|entry| is_anchor(entry, range_start, end, ext)))
            .collect();
        let unplaced: Vec<usize> = group.iter().copied().filter(|index| !anchors.contains(index)).collect();
        if unplaced.is_empty() {
            if let Some(number) =
                anchors.iter().filter_map(|index| entries.get(*index)).filter_map(|entry| entry.old_number).max()
            {
                lo = lo.max(number);
            }
            continue;
        }
        let hi = next_anchor_after.get(group_index).copied().flatten().unwrap_or(end.saturating_add(1));

        if !anchors.is_empty() {
            if let Some(number) =
                anchors.iter().filter_map(|index| entries.get(*index)).filter_map(|entry| entry.old_number).max()
            {
                lo = lo.max(number);
            }
            for (position, index) in unplaced.iter().enumerate() {
                let target = first_free_run(used, lo.saturating_add(1), hi, 1, range_start, end).or_else(|| {
                    append_block(used, &lock_numbers, range_start, end, step, mode == StabilityMode::Gap, 1)
                });
                let Some(target) = target.filter(|target| *target <= end) else {
                    leftover = unplaced.get(position..).unwrap_or_default().to_vec();
                    for later in groups.iter().skip(group_index + 1).flatten() {
                        leftover.push(*later);
                    }
                    stopped = true;
                    break;
                };
                used.insert(target);
                lock_numbers.insert(target);
                placed.push(Placed { index: *index, number: target });
                lo = lo.max(target);
            }
            if stopped {
                break;
            }
            continue;
        }

        let count = i64::try_from(group.len()).unwrap_or(i64::MAX);
        let start = if mode == StabilityMode::Strict {
            append_block(used, &lock_numbers, range_start, end, step, false, count)
        } else {
            first_free_run(used, gap_start(range_start, lo, step), hi, count, range_start, end)
                .or_else(|| first_free_run(used, lo.saturating_add(1), hi, count, range_start, end))
                .or_else(|| append_block(used, &lock_numbers, range_start, end, step, true, count))
        };
        let Some(start) = start.filter(|start| start.saturating_add(count - 1) <= end) else {
            leftover = groups.iter().skip(group_index).flatten().copied().collect();
            break;
        };
        for (offset, index) in group.iter().enumerate() {
            let target = start.saturating_add(i64::try_from(offset).unwrap_or(0));
            used.insert(target);
            lock_numbers.insert(target);
            placed.push(Placed { index: *index, number: target });
        }
        lo = start.saturating_add(count - 1);
    }
    (placed, leftover)
}

fn place_reset(
    entries: &[Entry],
    mode: StabilityMode,
    gap_size: i64,
    range_start: i64,
    end: i64,
    used: &mut BTreeSet<i64>,
) -> (Vec<Placed>, Vec<usize>) {
    let step = if mode == StabilityMode::Gap && gap_size > 0 { gap_size } else { 1 };
    let groups = group_consecutive(entries);
    let mut placed = Vec::new();
    let mut leftover = Vec::new();
    let mut frontier = range_start;
    for (group_index, group) in groups.iter().enumerate() {
        let count = i64::try_from(group.len()).unwrap_or(i64::MAX);
        let mut start = frontier;
        while start.saturating_add(count - 1) <= end && !free_run(used, start, count, end) {
            start = start.saturating_add(1);
        }
        if start.saturating_add(count - 1) > end {
            leftover = groups.iter().skip(group_index).flatten().copied().collect();
            break;
        }
        for (offset, index) in group.iter().enumerate() {
            let target = start.saturating_add(i64::try_from(offset).unwrap_or(0));
            used.insert(target);
            placed.push(Placed { index: *index, number: target });
        }
        frontier = start.saturating_add(count - 1).saturating_add(step);
    }
    (placed, leftover)
}

/// Numbers every channel, lane by lane.
///
/// `previous` carries the numbers (and sticky locks) of the last run;
/// `occupied` carries the numbers of channels this module does not own. A
/// bounded pinned block that runs out of room overflows into the default lane.
#[must_use]
pub fn assign_numbers(
    settings: &NumberingSettings,
    channels: &[NumberingChannel],
    previous: &BTreeMap<String, PreviousNumber>,
    occupied: &BTreeSet<i64>,
    force_reset: bool,
) -> NumberingOutcome {
    let resolver = LaneResolver::new(settings);
    let sorted = sort_channels(settings, channels);
    let entries: Vec<Entry> = sorted
        .into_iter()
        .map(|channel| {
            let prior = previous.get(&channel.id);
            Entry {
                channel,
                old_number: prior.and_then(|prior| prior.number),
                locked: prior.is_some_and(|prior| prior.locked),
            }
        })
        .collect();
    let mut outcome = NumberingOutcome { reset: settings.stability.is_sticky() && force_reset, ..Default::default() };
    if entries.is_empty() {
        return outcome;
    }

    let mut by_lane: BTreeMap<Option<i64>, Vec<usize>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let slot = lane_slot(resolver.resolve(&entry.channel.lane_key()));
        by_lane.entry(slot).or_default().push(index);
    }

    let sticky_mode = settings.stability.is_sticky();
    let sticky = sticky_mode && !force_reset;
    let mut used: BTreeSet<i64> = occupied.clone();
    if sticky {
        for lane in resolver.lanes() {
            let end = lane_end(settings, lane);
            for index in by_lane.get(&lane_slot(lane)).into_iter().flatten() {
                if let Some(entry) = entries.get(*index) {
                    if is_anchor(entry, lane.start, end, occupied) {
                        if let Some(number) = entry.old_number {
                            used.insert(number);
                        }
                    }
                }
            }
        }
    }

    let mut placed_by_index: BTreeMap<usize, i64> = BTreeMap::new();
    // External numbers plus every number an earlier lane placed or committed as an
    // anchor; an anchor whose old number is in here is no longer an anchor.
    let mut taken: BTreeSet<i64> = occupied.clone();
    let mut unplaced_indices: Vec<usize> = Vec::new();
    let lanes: Vec<Lane> = resolver.lanes().to_vec();
    for lane in &lanes {
        let Some(indices) = by_lane.remove(&lane_slot(lane)) else { continue };
        let lane_entries: Vec<Entry> = indices.iter().filter_map(|index| entries.get(*index).cloned()).collect();
        if lane_entries.is_empty() {
            continue;
        }
        let start = lane.start;
        let end = lane_end(settings, lane);
        let (placed, leftover_indices) = if sticky_mode && force_reset {
            place_reset(&lane_entries, settings.stability, settings.effective_gap_size(), start, end, &mut used)
        } else if sticky_mode {
            place_sticky(
                &lane_entries,
                settings.stability,
                settings.effective_gap_size(),
                start,
                end,
                &mut used,
                &taken,
            )
        } else {
            place_compact(&lane_entries, start, end, &mut used)
        };
        if sticky {
            for (position, entry) in lane_entries.iter().enumerate() {
                if is_anchor(entry, start, end, &taken) {
                    if let (Some(original), Some(number)) = (indices.get(position), entry.old_number) {
                        // A number this lane's placement already handed out stays with
                        // that channel; two channels never share a number.
                        if !placed_by_index.values().any(|held| *held == number) {
                            placed_by_index.insert(*original, number);
                            taken.insert(number);
                        }
                    }
                }
            }
        }
        for entry_placed in placed {
            if let Some(original) = indices.get(entry_placed.index) {
                placed_by_index.insert(*original, entry_placed.number);
                taken.insert(entry_placed.number);
            }
        }
        let leftover: Vec<usize> = leftover_indices.iter().filter_map(|index| indices.get(*index).copied()).collect();
        if leftover.is_empty() {
            continue;
        }
        if !lane.is_default() && lane.end.is_some() {
            // An overflowed channel keeps its old number when it is still a valid
            // anchor for the default lane. Reserve that number before the default
            // lane places anyone, so a new channel cannot take it.
            if sticky {
                let default = resolver.default_lane();
                let default_end = lane_end(settings, default);
                for index in &leftover {
                    if let Some(entry) = entries.get(*index) {
                        if is_anchor(entry, default.start, default_end, &taken) {
                            if let Some(number) = entry.old_number {
                                used.insert(number);
                            }
                        }
                    }
                }
            }
            by_lane.entry(None).or_default().extend(leftover);
        } else {
            unplaced_indices.extend(leftover);
        }
    }
    unplaced_indices.extend(by_lane.into_values().flatten());

    for (index, entry) in entries.iter().enumerate() {
        match placed_by_index.get(&index) {
            Some(number) => {
                if entry.old_number != Some(*number) {
                    outcome.moves.push(NumberMove {
                        id: entry.id().to_string(),
                        old_number: entry.old_number,
                        new_number: *number,
                    });
                }
                outcome.assignments.push(NumberAssignment {
                    id: entry.id().to_string(),
                    number: *number,
                    locked: if sticky || force_reset { true } else { entry.locked },
                });
            }
            None => outcome.unplaced.push(entry.id().to_string()),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::numbering::lanes::{NumberingPin, PinScope};

    fn ts(text: &str) -> Option<i64> { crate::time::rfc3339_unix(text) }

    #[allow(clippy::too_many_arguments)]
    fn channel(
        id: &str,
        _name: &str,
        number: Option<i64>,
        locked: bool,
        start: &str,
        event_id: &str,
        sport: &str,
        league: &str,
        home: &str,
        away: &str,
        keyword: Option<&str>,
    ) -> (NumberingChannel, PreviousNumber) {
        (
            NumberingChannel {
                id: id.to_string(),
                event_id: event_id.to_string(),
                event_start_unix: ts(start),
                sport: sport.to_string(),
                league: league.to_string(),
                home_team: home.to_string(),
                away_team: away.to_string(),
                keyword: keyword.map(str::to_string),
                ..NumberingChannel::default()
            },
            PreviousNumber { number, locked },
        )
    }

    type Row<'a> = (&'a str, &'a str, &'a str, &'a str, &'a str, &'a str, &'a str, &'a str, Option<&'a str>);

    /// The 11-channel slate shared by the golden tests: id, name, date,
    /// event id, sport, league, home, away, keyword.
    const SLATE: &[Row] = &[
        (
            "1",
            "Lions @ Packers",
            "2026-09-13T17:00:00Z",
            "nfl1",
            "football",
            "nfl",
            "Green Bay Packers",
            "Detroit Lions",
            None,
        ),
        (
            "2",
            "Lions @ Packers [HOME]",
            "2026-09-13T17:00:00Z",
            "nfl1",
            "football",
            "nfl",
            "Green Bay Packers",
            "Detroit Lions",
            None,
        ),
        (
            "3",
            "Bears @ Vikings",
            "2026-09-13T20:00:00Z",
            "nfl2",
            "football",
            "nfl",
            "Minnesota Vikings",
            "Chicago Bears",
            None,
        ),
        (
            "4",
            "Bears @ Vikings ES",
            "2026-09-13T20:00:00Z",
            "nfl2",
            "football",
            "nfl",
            "Minnesota Vikings",
            "Chicago Bears",
            Some("spanish"),
        ),
        (
            "5",
            "Pistons @ Bulls",
            "2026-09-13T19:00:00Z",
            "nba1",
            "basketball",
            "nba",
            "Chicago Bulls",
            "Detroit Pistons",
            None,
        ),
        (
            "6",
            "Celtics @ Heat",
            "2026-09-14T19:00:00Z",
            "nba2",
            "basketball",
            "nba",
            "Miami Heat",
            "Boston Celtics",
            None,
        ),
        (
            "7",
            "Red Wings @ Leafs",
            "2026-09-13T19:00:00Z",
            "nhl1",
            "hockey",
            "nhl",
            "Toronto Maple Leafs",
            "Detroit Red Wings",
            None,
        ),
        (
            "8",
            "Tigers @ Yankees",
            "2026-09-13T13:00:00Z",
            "mlb1",
            "baseball",
            "mlb",
            "New York Yankees",
            "Detroit Tigers",
            None,
        ),
        (
            "9",
            "Tigers @ Yankees G2",
            "2026-09-13T18:00:00Z",
            "mlb2",
            "baseball",
            "mlb",
            "New York Yankees",
            "Detroit Tigers",
            None,
        ),
        (
            "10",
            "Michigan @ Ohio State",
            "2026-09-12T12:00:00Z",
            "cfb1",
            "football",
            "ncaaf",
            "Ohio State Buckeyes",
            "Michigan Wolverines",
            None,
        ),
        ("11", "World Cup: USA v MEX", "2026-09-15T15:00:00Z", "wc1", "soccer", "fifa.world", "USA", "Mexico", None),
    ];

    fn golden(
        stability: StabilityMode,
        gap: i64,
        locked: &[(usize, i64)],
        range_start: i64,
        occupied: &[i64],
        reset: bool,
    ) -> BTreeMap<String, i64> {
        let mut settings = NumberingSettings { stability, gap_size: gap, range_start, ..NumberingSettings::default() };
        settings.sport_order.insert("football".to_string(), 0);
        settings.sport_order.insert("basketball".to_string(), 1);
        settings.sport_order.insert("hockey".to_string(), 2);
        settings.league_order.insert(("football".to_string(), "nfl".to_string()), 0);
        settings.league_order.insert(("football".to_string(), "ncaaf".to_string()), 1);
        let mut channels = Vec::new();
        let mut previous = BTreeMap::new();
        for (index, row) in SLATE.iter().enumerate() {
            let id = (index + 1).to_string();
            let (channel, prior) = channel(&id, row.1, None, false, row.2, row.3, row.4, row.5, row.6, row.7, row.8);
            let mut prior = prior;
            if let Some((_, number)) = locked.iter().find(|(locked_index, _)| *locked_index == index + 1) {
                prior.number = Some(*number);
                prior.locked = true;
            }
            channels.push(channel);
            previous.insert(id, prior);
        }
        let outcome = assign_numbers(&settings, &channels, &previous, &occupied.iter().copied().collect(), reset);
        assert!(outcome.unplaced.is_empty());
        outcome.assignments.into_iter().map(|a| (a.id, a.number)).collect()
    }

    fn expected(pairs: &[(usize, i64)]) -> BTreeMap<String, i64> {
        pairs.iter().map(|(id, number)| (id.to_string(), *number)).collect()
    }

    #[test]
    fn golden_auto_compact() {
        assert_eq!(
            golden(StabilityMode::Compact, 3, &[], 101, &[], false),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 103),
                (4, 104),
                (5, 106),
                (6, 107),
                (7, 108),
                (8, 109),
                (9, 110),
                (10, 105),
                (11, 111),
            ])
        );
    }

    #[test]
    fn golden_auto_compact_skips_external_numbers() {
        assert_eq!(
            golden(StabilityMode::Compact, 3, &[], 500, &[501, 502, 507], false),
            expected(&[
                (1, 500),
                (2, 503),
                (3, 504),
                (4, 505),
                (5, 508),
                (6, 509),
                (7, 510),
                (8, 511),
                (9, 512),
                (10, 506),
                (11, 513),
            ])
        );
    }

    #[test]
    fn golden_gap_first_placement() {
        assert_eq!(
            golden(StabilityMode::Gap, 3, &[], 101, &[], false),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 105),
                (4, 106),
                (5, 112),
                (6, 115),
                (7, 118),
                (8, 121),
                (9, 124),
                (10, 109),
                (11, 127),
            ])
        );
    }

    #[test]
    fn golden_gap_sticky_with_anchors() {
        assert_eq!(
            golden(StabilityMode::Gap, 3, &[(1, 101), (2, 102), (3, 105), (4, 106), (5, 120)], 101, &[], false),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 105),
                (4, 106),
                (5, 120),
                (6, 123),
                (7, 126),
                (8, 129),
                (9, 132),
                (10, 109),
                (11, 135),
            ])
        );
    }

    #[test]
    fn golden_gap_reset() {
        assert_eq!(
            golden(StabilityMode::Gap, 3, &[(1, 140), (2, 141), (5, 101), (7, 110)], 101, &[], true),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 105),
                (4, 106),
                (5, 112),
                (6, 115),
                (7, 118),
                (8, 121),
                (9, 124),
                (10, 109),
                (11, 127),
            ])
        );
    }

    #[test]
    fn golden_strict_sticky_with_anchors() {
        assert_eq!(
            golden(StabilityMode::Strict, 3, &[(1, 101), (2, 102), (5, 103)], 101, &[], false),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 104),
                (4, 105),
                (5, 103),
                (6, 107),
                (7, 108),
                (8, 109),
                (9, 110),
                (10, 106),
                (11, 111),
            ])
        );
    }

    #[test]
    fn golden_strict_reset() {
        assert_eq!(
            golden(StabilityMode::Strict, 3, &[(1, 140), (2, 141), (5, 101)], 101, &[], true),
            expected(&[
                (1, 101),
                (2, 102),
                (3, 103),
                (4, 104),
                (5, 106),
                (6, 107),
                (7, 108),
                (8, 109),
                (9, 110),
                (10, 105),
                (11, 111),
            ])
        );
    }

    fn slate() -> (NumberingSettings, Vec<NumberingChannel>, BTreeMap<String, PreviousNumber>) {
        let mut settings = NumberingSettings::default();
        settings.sport_order.insert("football".to_string(), 0);
        settings.sport_order.insert("basketball".to_string(), 1);
        settings.sport_order.insert("hockey".to_string(), 2);
        settings.league_order.insert(("football".to_string(), "nfl".to_string()), 0);
        settings.league_order.insert(("football".to_string(), "ncaaf".to_string()), 1);
        let mut channels = Vec::new();
        let mut previous = BTreeMap::new();
        for row in SLATE {
            let (channel, prior) = channel(row.0, row.1, None, false, row.2, row.3, row.4, row.5, row.6, row.7, row.8);
            channels.push(channel);
            previous.insert(row.0.to_string(), prior);
        }
        (settings, channels, previous)
    }

    fn numbers(
        settings: &NumberingSettings,
        channels: &[NumberingChannel],
        previous: &BTreeMap<String, PreviousNumber>,
        occupied: &[i64],
        reset: bool,
    ) -> BTreeMap<String, i64> {
        let occupied: BTreeSet<i64> = occupied.iter().copied().collect();
        let outcome = assign_numbers(settings, channels, previous, &occupied, reset);
        outcome.assignments.into_iter().map(|a| (a.id, a.number)).collect()
    }

    fn team_pin(sport: &str, team: &str, start: i64) -> NumberingPin {
        NumberingPin {
            scope: PinScope::Team,
            sport: sport.to_string(),
            team_name: Some(team.to_string()),
            start,
            ..NumberingPin::default()
        }
    }

    fn league_pin(league: &str, sport: &str, start: i64) -> NumberingPin {
        NumberingPin {
            scope: PinScope::League,
            sport: sport.to_string(),
            league_code: Some(league.to_string()),
            start,
            ..NumberingPin::default()
        }
    }

    #[test]
    fn golden_next_channel_after_compact() {
        let (mut settings, channels, previous) = slate();
        settings.stability = StabilityMode::Compact;
        let outcome = assign_numbers(&settings, &channels, &previous, &BTreeSet::new(), false);
        let used: BTreeSet<i64> = outcome.assignments.iter().map(|a| a.number).collect();
        assert_eq!(allocate(&settings, &ChannelKey::event("soccer", "fifa.world", "USA", "Mexico"), &used), Some(112));
    }

    #[test]
    fn a_team_pin_covers_both_sides_and_feeds() {
        let (mut settings, channels, previous) = slate();
        settings.pins = vec![team_pin("football", "Detroit Lions", 800)];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("1"), got.get("2")), (Some(&800), Some(&801)));
        assert_eq!(got.get("3"), Some(&101));
        assert_eq!(got.get("10"), Some(&103));
        assert_eq!(got.get("5"), Some(&104));
    }

    #[test]
    fn the_detroit_layout_places_four_teams_a_group_and_the_rest() {
        let (mut settings, channels, previous) = slate();
        settings.range_start = 8000;
        settings.pins = vec![
            team_pin("football", "Detroit Lions", 800),
            team_pin("basketball", "Detroit Pistons", 810),
            team_pin("hockey", "Detroit Red Wings", 820),
            team_pin("baseball", "Detroit Tigers", 830),
            NumberingPin {
                scope: PinScope::League,
                sport: "soccer".to_string(),
                league_code: Some("fifa.world".to_string()),
                start: 850,
                label: Some("Big events".to_string()),
                ..NumberingPin::default()
            },
            league_pin("nfl", "football", 1700),
        ];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("1"), got.get("2")), (Some(&800), Some(&801)));
        assert_eq!(got.get("5"), Some(&810));
        assert_eq!(got.get("7"), Some(&820));
        assert_eq!((got.get("8"), got.get("9")), (Some(&830), Some(&831)));
        assert_eq!(got.get("11"), Some(&850));
        assert_eq!((got.get("3"), got.get("4")), (Some(&1700), Some(&1701)));
        assert_eq!((got.get("10"), got.get("6")), (Some(&8000), Some(&8001)));
    }

    #[test]
    fn a_home_team_pin_beats_an_away_team_pin() {
        let (mut settings, channels, previous) = slate();
        settings.pins =
            vec![team_pin("football", "Detroit Lions", 800), team_pin("football", "Green Bay Packers", 900)];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("1"), got.get("2")), (Some(&900), Some(&901)));
    }

    #[test]
    fn a_bounded_block_overflows_into_the_default_lane() {
        let (mut settings, channels, previous) = slate();
        settings.range_start = 5000;
        let mut nfl = league_pin("nfl", "football", 100);
        nfl.end = Some(101);
        settings.pins = vec![nfl];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("1"), got.get("2")), (Some(&100), Some(&101)));
        let mut other: Vec<i64> = got.values().copied().filter(|number| *number >= 5000).collect();
        other.sort_unstable();
        assert_eq!(other.first(), Some(&5000));
        assert_eq!(got.get("4").copied(), got.get("3").map(|number| *number + 1));
    }

    fn plain(id: &str, start: i64, sport: &str, league: &str) -> NumberingChannel {
        NumberingChannel {
            id: id.to_string(),
            event_id: id.to_string(),
            event_start_unix: Some(start),
            sport: sport.to_string(),
            league: league.to_string(),
            home_team: format!("Home {id}"),
            away_team: format!("Away {id}"),
            ..NumberingChannel::default()
        }
    }

    #[test]
    fn an_overflowed_anchor_whose_number_an_earlier_lane_took_is_placed_on_a_free_number() {
        let mut settings = NumberingSettings {
            stability: StabilityMode::Gap,
            gap_size: 3,
            range_start: 101,
            ..NumberingSettings::default()
        };
        let mut nba = league_pin("nba", "basketball", 104);
        nba.end = Some(106);
        let mut nfl = league_pin("nfl", "football", 200);
        nfl.end = Some(200);
        settings.pins = vec![nba, nfl];

        let base = ts("2026-09-13T15:00:00Z").expect("the base time parses");
        let mut previous: BTreeMap<String, PreviousNumber> = BTreeMap::new();
        for (id, number) in [("n1", 200), ("n2", 104)] {
            previous.insert(id.to_string(), PreviousNumber { number: Some(number), locked: true });
        }
        let channels = vec![
            plain("n1", base, "football", "nfl"),
            plain("n2", base + 600, "football", "nfl"),
            plain("a1", base + 1200, "basketball", "nba"),
        ];

        let outcome = assign_numbers(&settings, &channels, &previous, &BTreeSet::new(), false);
        let numbers: BTreeMap<&str, i64> =
            outcome.assignments.iter().map(|assignment| (assignment.id.as_str(), assignment.number)).collect();
        assert!(outcome.unplaced.is_empty(), "nobody is left unnumbered: {:?}", outcome.unplaced);
        assert_eq!(numbers.get("a1"), Some(&104));
        assert_eq!(numbers.get("n1"), Some(&200));
        assert_eq!(numbers.get("n2"), Some(&101));
    }

    #[test]
    fn an_overflowed_anchor_keeps_its_number_across_runs() {
        let mut settings = NumberingSettings {
            stability: StabilityMode::Gap,
            gap_size: 3,
            range_start: 101,
            ..NumberingSettings::default()
        };
        let mut nfl = league_pin("nfl", "football", 200);
        nfl.end = Some(200);
        settings.pins = vec![nfl];

        let base = ts("2026-09-13T15:00:00Z").expect("the base time parses");
        let mut previous: BTreeMap<String, PreviousNumber> = BTreeMap::new();
        for (id, number) in [("d0", 101), ("n2", 104), ("d2", 107), ("n1", 200)] {
            previous.insert(id.to_string(), PreviousNumber { number: Some(number), locked: true });
        }
        let mut added: Vec<NumberingChannel> = Vec::new();

        for run in 0..4 {
            let mut channels = vec![
                plain("d0", base, "basketball", "nba"),
                plain("n1", base + 600, "football", "nfl"),
                plain("n2", base + 1200, "football", "nfl"),
                plain("d2", base + 3600, "basketball", "nba"),
            ];
            channels.extend(added.iter().cloned());

            let outcome = assign_numbers(&settings, &channels, &previous, &BTreeSet::new(), false);
            let numbers: BTreeMap<&str, i64> =
                outcome.assignments.iter().map(|assignment| (assignment.id.as_str(), assignment.number)).collect();
            let distinct: BTreeSet<i64> = numbers.values().copied().collect();
            assert_eq!(numbers.len(), channels.len(), "every channel is numbered in run {run}");
            assert_eq!(distinct.len(), numbers.len(), "no two channels share a number in run {run}");
            assert_eq!(numbers.get("n1"), Some(&200), "the pinned channel keeps its number in run {run}");
            assert_eq!(numbers.get("n2"), Some(&104), "the overflowed channel keeps its number in run {run}");
            assert_ne!(numbers.get("d1-0"), Some(&104), "a new default channel never takes the overflowed number");

            previous = outcome
                .assignments
                .iter()
                .map(|assignment| {
                    (assignment.id.clone(), PreviousNumber { number: Some(assignment.number), locked: true })
                })
                .collect();
            let start = base + 1800 + i64::from(run) * 60;
            added.push(plain(&format!("d1-{run}"), start, "basketball", "nba"));
        }
    }

    #[test]
    fn a_full_bounded_block_overflows_the_next_allocation() {
        let (mut settings, channels, previous) = slate();
        settings.range_start = 5000;
        let mut nfl = league_pin("nfl", "football", 100);
        nfl.end = Some(101);
        settings.pins = vec![nfl];
        let mut used = BTreeSet::new();
        used.insert(100);
        used.insert(101);
        let number = allocate(&settings, &ChannelKey::event("football", "nfl", "A", "B"), &used);
        assert_eq!(number, Some(5000));
        let _ = (channels, previous);
    }

    #[test]
    fn spill_forward_reserves_the_pinned_block() {
        let (mut settings, channels, previous) = slate();
        settings.range_start = 5000;
        settings.pins = vec![league_pin("nfl", "football", 100), league_pin("nba", "basketball", 102)];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!(
            [got.get("1"), got.get("2"), got.get("3"), got.get("4")],
            [Some(&100), Some(&101), Some(&102), Some(&103)]
        );
        assert_eq!((got.get("5"), got.get("6")), (Some(&104), Some(&105)));
    }

    #[test]
    fn a_grouped_lane_orders_its_members() {
        let (mut settings, channels, previous) = slate();
        let mut soccer = league_pin("fifa.world", "soccer", 850);
        soccer.label = Some("Big events".to_string());
        let mut hockey = league_pin("nhl", "hockey", 850);
        hockey.label = Some("Big events".to_string());
        hockey.id = 2;
        settings.pins = vec![soccer, hockey];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("7"), got.get("11")), (Some(&850), Some(&851)));
    }

    #[test]
    fn gap_mode_spaces_events_inside_a_lane() {
        let (mut settings, channels, previous) = slate();
        settings.stability = StabilityMode::Gap;
        settings.gap_size = 3;
        settings.range_start = 5000;
        settings.pins = vec![league_pin("nfl", "football", 800)];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!(
            [got.get("1"), got.get("2"), got.get("3"), got.get("4")],
            [Some(&800), Some(&801), Some(&804), Some(&805)]
        );
        assert_eq!(got.get("10"), Some(&5000));
    }

    #[test]
    fn a_sticky_anchor_outside_its_moved_lane_is_replaced() {
        let (mut settings, channels, mut previous) = slate();
        settings.stability = StabilityMode::Gap;
        settings.gap_size = 3;
        settings.range_start = 5000;
        settings.pins = vec![league_pin("nfl", "football", 900)];
        previous.entry("1".to_string()).or_default().number = Some(800);
        previous.entry("2".to_string()).or_default().number = Some(801);
        previous.entry("1".to_string()).or_default().locked = true;
        previous.entry("2".to_string()).or_default().locked = true;
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!((got.get("1"), got.get("2")), (Some(&900), Some(&901)));
    }

    #[test]
    fn a_locked_number_outside_the_default_lane_is_replaced() {
        let (mut settings, channels, mut previous) = slate();
        settings.stability = StabilityMode::Strict;
        settings.range_start = 5000;
        previous.entry("5".to_string()).or_default().number = Some(103);
        previous.entry("5".to_string()).or_default().locked = true;
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert!(got.get("5").is_some_and(|number| *number >= 5000));
    }

    #[test]
    fn a_disabled_pin_is_ignored() {
        let (mut settings, channels, previous) = slate();
        let mut lions = team_pin("football", "Detroit Lions", 800);
        lions.enabled = false;
        settings.pins = vec![lions];
        let got = numbers(&settings, &channels, &previous, &[], false);
        assert_eq!(got.get("1"), Some(&101));
    }

    #[test]
    fn a_new_channel_numbers_from_its_lane() {
        let (mut settings, channels, previous) = slate();
        settings.pins = vec![team_pin("football", "Detroit Lions", 800)];
        let got = numbers(&settings, &channels, &previous, &[], false);
        let used: BTreeSet<i64> = got.values().copied().collect();
        let key = ChannelKey::event("football", "nfl", "Detroit Lions", "X");
        assert_eq!(allocate(&settings, &key, &used), Some(802));
        let other = ChannelKey::event("football", "nfl", "A", "B");
        assert_eq!(allocate(&settings, &other, &used), Some(110));
    }

    // --- Stability ------------------------------------------------------

    #[allow(clippy::type_complexity)]
    fn stability_channels(
        rows: &[(&str, &str, &str, Option<i64>, bool, &str, &str)],
    ) -> (Vec<NumberingChannel>, BTreeMap<String, PreviousNumber>) {
        let mut channels = Vec::new();
        let mut previous = BTreeMap::new();
        for (id, event_id, start, number, locked, _name, keyword) in rows {
            channels.push(NumberingChannel {
                id: (*id).to_string(),
                event_id: (*event_id).to_string(),
                event_start_unix: ts(start),
                sport: "football".to_string(),
                league: "nfl".to_string(),
                home_team: "A".to_string(),
                away_team: "B".to_string(),
                keyword: (*keyword != "none").then(|| (*keyword).to_string()),
                ..NumberingChannel::default()
            });
            previous.insert((*id).to_string(), PreviousNumber { number: *number, locked: *locked });
        }
        (channels, previous)
    }

    fn mode_settings(mode: StabilityMode, gap: i64) -> NumberingSettings {
        NumberingSettings { stability: mode, gap_size: gap, ..NumberingSettings::default() }
    }

    #[test]
    fn gap_slots_a_new_channel_into_its_neighbourhood() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(101), true, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(104), true, "B", "none"),
            ("NEW", "e3", "2026-06-18T11:00:00Z", Some(500), false, "NEW", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], false);
        assert_eq!(got.get("A"), Some(&101));
        assert_eq!(got.get("B"), Some(&104));
        let new = got.get("NEW").copied().expect("placed");
        assert!(101 < new && new < 104, "NEW = {new}");
    }

    #[test]
    fn gap_reuses_a_freed_slot() {
        let (channels, previous) = stability_channels(&[
            ("B", "e2", "2026-06-18T12:00:00Z", Some(104), true, "B", "none"),
            ("NEW", "e3", "2026-06-18T09:00:00Z", Some(500), false, "NEW", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], false);
        assert_eq!(got.get("NEW"), Some(&101));
        assert_eq!(got.get("B"), Some(&104));
    }

    #[test]
    fn gap_locked_channels_never_move_on_sticky() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(101), true, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(104), true, "B", "none"),
        ]);
        let settings = mode_settings(StabilityMode::Gap, 3);
        let outcome = assign_numbers(&settings, &channels, &previous, &BTreeSet::new(), false);
        assert!(outcome.moves.is_empty());
        assert_eq!(outcome.number_of("A"), Some(101));
        assert_eq!(outcome.number_of("B"), Some(104));
    }

    #[test]
    fn gap_initial_placement_leaves_gaps() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(500), false, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(501), false, "B", "none"),
            ("C", "e3", "2026-06-18T14:00:00Z", Some(502), false, "C", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], false);
        assert_eq!((got.get("A"), got.get("B"), got.get("C")), (Some(&101), Some(&104), Some(&107)));
    }

    #[test]
    fn gap_reset_regrids_by_priority() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(120), true, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(101), true, "B", "none"),
            ("C", "e3", "2026-06-18T14:00:00Z", Some(150), true, "C", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], true);
        assert_eq!(got.get("A"), Some(&101));
        assert_eq!(got.get("B"), Some(&104));
        assert_eq!(got.get("C"), Some(&107));
    }

    #[test]
    fn strict_new_channel_appends_to_the_end() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(101), true, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(102), true, "B", "none"),
            ("NEW", "e3", "2026-06-18T08:00:00Z", Some(500), false, "NEW", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Strict, 1), &channels, &previous, &[], false);
        assert_eq!(got.get("A"), Some(&101));
        assert_eq!(got.get("B"), Some(&102));
        assert_eq!(got.get("NEW"), Some(&103));
    }

    #[test]
    fn strict_feeds_append_contiguously() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(101), true, "A", "none"),
            ("HOME", "e2", "2026-06-18T12:00:00Z", Some(500), false, "Home", "none"),
            ("AWAY", "e2", "2026-06-18T12:00:00Z", Some(501), false, "Away", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Strict, 1), &channels, &previous, &[], false);
        assert_eq!(got.get("A"), Some(&101));
        assert_eq!((got.get("HOME"), got.get("AWAY")), (Some(&102), Some(&103)));
    }

    #[test]
    fn strict_reset_is_contiguous() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(120), true, "A", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(101), true, "B", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Strict, 1), &channels, &previous, &[], true);
        assert_eq!((got.get("A"), got.get("B")), (Some(&101), Some(&102)));
    }

    #[test]
    fn gap_sticky_places_feeds_as_one_block() {
        let (channels, previous) = stability_channels(&[
            ("A", "e1", "2026-06-18T10:00:00Z", Some(101), true, "A", "none"),
            ("NEW-Home", "e3", "2026-06-18T11:00:00Z", Some(500), false, "NEW-Home", "none"),
            ("NEW-Away", "e3", "2026-06-18T11:00:00Z", Some(501), false, "NEW-Away", "none"),
            ("B", "e2", "2026-06-18T12:00:00Z", Some(104), true, "B", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], false);
        assert_eq!((got.get("A"), got.get("B")), (Some(&101), Some(&104)));
        let mut feeds = [got.get("NEW-Home").copied(), got.get("NEW-Away").copied()];
        feeds.sort_unstable();
        assert_eq!(feeds, [Some(102), Some(103)]);
    }

    #[test]
    fn gap_reset_places_keyword_variants_then_a_full_gap() {
        let (channels, previous) = stability_channels(&[
            ("Main", "e1", "2026-06-18T10:00:00Z", Some(200), true, "Main", "none"),
            ("MainES", "e1", "2026-06-18T10:00:00Z", Some(201), true, "Main (Spanish)", "Spanish"),
            ("Solo", "e2", "2026-06-18T12:00:00Z", Some(150), true, "Solo", "none"),
        ]);
        let got = numbers(&mode_settings(StabilityMode::Gap, 3), &channels, &previous, &[], true);
        assert_eq!((got.get("Main"), got.get("MainES")), (Some(&101), Some(&102)));
        assert_eq!(got.get("Solo"), Some(&105));
    }

    // --- Order modes and priority teams ---------------------------------

    fn order_fixture(time_first: bool) -> (NumberingSettings, Vec<NumberingChannel>) {
        let mut settings = NumberingSettings::default();
        if time_first {
            settings.order = ChannelOrderMode::StartTime;
        }
        settings.sport_order.insert("football".to_string(), 0);
        settings.sport_order.insert("basketball".to_string(), 2);
        settings.league_order.insert(("football".to_string(), "nfl".to_string()), 1);
        settings.league_order.insert(("basketball".to_string(), "nba".to_string()), 3);
        let make =
            |id: &str, event: &str, sport: &str, league: &str, start: &str, keyword: Option<&str>| NumberingChannel {
                id: id.to_string(),
                event_id: event.to_string(),
                event_start_unix: ts(start),
                sport: sport.to_string(),
                league: league.to_string(),
                home_team: "A".to_string(),
                away_team: "B".to_string(),
                keyword: keyword.map(str::to_string),
                ..NumberingChannel::default()
            };
        let channels = vec![
            make("nfl_late", "1", "football", "nfl", "2026-10-04T20:00:00Z", None),
            make("nba_early", "2", "basketball", "nba", "2026-10-04T18:00:00Z", None),
            make("nba_late", "3", "basketball", "nba", "2026-10-04T20:00:00Z", None),
            make("nba_early_4k", "2", "basketball", "nba", "2026-10-04T18:00:00Z", Some("4K")),
        ];
        (settings, channels)
    }

    #[test]
    fn the_default_order_is_sport_and_league_first() {
        let (settings, channels) = order_fixture(false);
        let ids: Vec<&str> = sort_channels(&settings, &channels).iter().map(|channel| channel.id.as_str()).collect();
        assert_eq!(ids, vec!["nfl_late", "nba_early", "nba_early_4k", "nba_late"]);
    }

    #[test]
    fn start_time_order_lists_games_as_they_begin() {
        let (settings, channels) = order_fixture(true);
        let ids: Vec<&str> = sort_channels(&settings, &channels).iter().map(|channel| channel.id.as_str()).collect();
        assert_eq!(ids, vec!["nba_early", "nba_early_4k", "nfl_late", "nba_late"]);
    }

    #[test]
    fn numbers_follow_the_order() {
        let (settings, channels) = order_fixture(true);
        let got = numbers(&settings, &channels, &BTreeMap::new(), &[], false);
        assert_eq!(got.get("nba_early"), Some(&101));
        assert_eq!(got.get("nba_early_4k"), Some(&102));
        assert_eq!(got.get("nfl_late"), Some(&103));
        assert_eq!(got.get("nba_late"), Some(&104));
    }

    fn priority_fixture(scope: PriorityScope) -> (NumberingSettings, Vec<NumberingChannel>) {
        let mut settings = NumberingSettings::default();
        settings.sport_order.insert("football".to_string(), 0);
        settings.sport_order.insert("football".to_string(), 0);
        settings.sport_order.insert("soccer".to_string(), 1);
        settings.league_order.insert(("football".to_string(), "nfl".to_string()), 0);
        settings.league_order.insert(("soccer".to_string(), "usa.1".to_string()), 0);
        settings.league_order.insert(("soccer".to_string(), "eng.1".to_string()), 1);
        settings.priority_teams = vec![crate::numbering::lanes::PriorityTeam {
            sport: "soccer".to_string(),
            team_name: "Liverpool".to_string(),
            scope,
        }];
        let make = |id: &str, sport: &str, league: &str, home: &str, away: &str, start: &str| NumberingChannel {
            id: id.to_string(),
            event_id: id.to_string(),
            event_start_unix: ts(start),
            sport: sport.to_string(),
            league: league.to_string(),
            home_team: home.to_string(),
            away_team: away.to_string(),
            ..NumberingChannel::default()
        };
        let channels = vec![
            make("1", "football", "nfl", "Lions", "Bears", "2026-02-01T12:00:00Z"),
            make("2", "soccer", "usa.1", "LAFC", "Galaxy", "2026-02-01T12:00:00Z"),
            make("3", "soccer", "eng.1", "Arsenal", "Chelsea", "2026-02-01T12:00:00Z"),
            make("4", "soccer", "eng.1", "Liverpool", "Everton", "2026-02-09T12:00:00Z"),
        ];
        (settings, channels)
    }

    fn order_of(settings: &NumberingSettings, channels: &[NumberingChannel]) -> Vec<String> {
        sort_channels(settings, channels).iter().map(|channel| channel.id.clone()).collect()
    }

    #[test]
    fn a_league_scoped_priority_team_floats_within_its_league() {
        let (settings, channels) = priority_fixture(PriorityScope::League);
        assert_eq!(order_of(&settings, &channels), vec!["1", "2", "4", "3"]);
    }

    #[test]
    fn a_sport_scoped_priority_team_floats_above_other_leagues() {
        let (settings, channels) = priority_fixture(PriorityScope::Sport);
        assert_eq!(order_of(&settings, &channels), vec!["1", "4", "2", "3"]);
    }

    #[test]
    fn an_all_scoped_priority_team_floats_above_everything() {
        let (settings, channels) = priority_fixture(PriorityScope::All);
        assert_eq!(order_of(&settings, &channels), vec!["4", "1", "2", "3"]);
    }

    #[test]
    fn the_reset_gate_fires_once_per_local_day() {
        // 2026-06-18T03:00Z is 05:00 in Berlin; the boundary is 04:00 local.
        let settings = NumberingSettings {
            stability: StabilityMode::Gap,
            timezone: "Europe/Berlin".to_string(),
            ..NumberingSettings::default()
        };
        let now = ts("2026-06-18T03:00:00Z").unwrap();
        assert!(should_run_reset(&settings, now, None, false));
        assert!(!should_run_reset(&settings, now, Some(now - 3600), false));
        assert!(should_run_reset(&settings, now, Some(now - 26 * 3600), false));
        // 02:30 local is before the boundary.
        assert!(!should_run_reset(&settings, ts("2026-06-18T00:30:00Z").unwrap(), None, false));
        // Compact never resets; an armed re-grid bypasses the disabled toggle.
        let compact = NumberingSettings { stability: StabilityMode::Compact, ..settings.clone() };
        assert!(!should_run_reset(&compact, now, None, true));
        let disabled = NumberingSettings { reset_enabled: false, ..settings.clone() };
        assert!(!should_run_reset(&disabled, now, None, false));
        assert!(should_run_reset(&disabled, now, None, true));
    }

    #[test]
    fn a_reset_time_inside_the_spring_forward_gap_runs_after_the_gap() {
        let settings = NumberingSettings {
            stability: StabilityMode::Gap,
            timezone: "Europe/Berlin".to_string(),
            reset_time_minutes: 2 * 60 + 30,
            reset_enabled: true,
            ..NumberingSettings::default()
        };
        // 2026-03-29 is the last Sunday of March: 02:30 local does not exist and
        // the clocks jump 02:00 -> 03:00, so the boundary is 01:00Z (03:00 CEST).
        let after_gap = ts("2026-03-29T01:00:00Z").expect("a valid instant");
        assert!(should_run_reset(&settings, after_gap, None, false), "the gap resolves to the first instant after it");
        assert!(
            !should_run_reset(&settings, ts("2026-03-29T00:59:59Z").expect("a valid instant"), None, false),
            "before the gap the reset has not run"
        );
        assert!(!should_run_reset(&settings, after_gap, Some(after_gap), false), "once per local day");
    }
}
