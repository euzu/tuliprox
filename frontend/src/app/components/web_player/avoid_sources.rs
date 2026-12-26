//! Members this browser could not decode, remembered in local storage so the next start of the group skips them.

use crate::utils::{get_local_storage_item, set_local_storage_item};

/// localStorage key of the avoided members.
pub(super) const AVOID_SOURCES_KEY: &str = "tp-webplayer-avoid-sources";
/// How many avoided members are kept; the oldest leave first.
pub(super) const MAX_AVOID_SOURCES: usize = 64;
/// How long an avoided member counts.
pub(super) const AVOID_SOURCE_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
/// Seconds a member must play before it leaves the list again.
pub(super) const PLAYED_CLEAR_SECS: u32 = 5;

/// The stored list as `[member, unix seconds]` pairs. Damaged content counts as empty.
pub(super) fn parse_avoid_sources(stored: Option<&str>) -> Vec<(u32, u64)> {
    let Some(stored) = stored else { return Vec::new() };
    serde_json::from_str(stored).unwrap_or_default()
}

/// The stored form of the list.
pub(super) fn encode_avoid_sources(list: &[(u32, u64)]) -> String { serde_json::to_string(list).unwrap_or_default() }

fn counts(list: &[(u32, u64)], now: u64) -> Vec<(u32, u64)> {
    list.iter()
        .copied()
        .filter(|(_, seen_at)| *seen_at <= now && now <= seen_at.saturating_add(AVOID_SOURCE_MAX_AGE_SECS))
        .collect()
}

/// The members of `list` that still count at `now`, each once, oldest first. The server refuses a request with more
/// than [`MAX_AVOID_SOURCES`], so only the newest are named.
pub(super) fn avoid_source_ids(list: &[(u32, u64)], now: u64) -> Vec<u32> {
    let mut ids: Vec<u32> = Vec::new();
    for (member, _) in counts(list, now) {
        if !ids.contains(&member) {
            ids.push(member);
        }
    }
    ids.drain(..ids.len().saturating_sub(MAX_AVOID_SOURCES)).for_each(drop);
    ids
}

/// `list` with `member` noted at `now`: entries that no longer count leave, a member noted again takes the newest
/// time, and beyond [`MAX_AVOID_SOURCES`] the oldest entries leave.
pub(super) fn add_avoid_source(list: &[(u32, u64)], member: u32, now: u64) -> Vec<(u32, u64)> {
    let mut kept: Vec<(u32, u64)> = counts(list, now).into_iter().filter(|(stored, _)| *stored != member).collect();
    kept.push((member, now));
    kept.sort_by_key(|(_, seen_at)| *seen_at);
    let excess = kept.len().saturating_sub(MAX_AVOID_SOURCES);
    kept.drain(..excess).for_each(drop);
    kept
}

/// `list` without `member`.
pub(super) fn remove_avoid_source(list: &[(u32, u64)], member: u32) -> Vec<(u32, u64)> {
    list.iter().copied().filter(|(stored, _)| *stored != member).collect()
}

/// Whether `played_secs` of playing are enough to forget an avoided member.
pub(super) const fn played_long_enough(played_secs: u32) -> bool { played_secs >= PLAYED_CLEAR_SECS }

pub(super) fn now_secs() -> u64 { u64::try_from(chrono::Utc::now().timestamp()).unwrap_or(0) }

/// The avoided members kept in local storage.
pub(super) fn stored_avoid_sources() -> Vec<(u32, u64)> {
    parse_avoid_sources(get_local_storage_item(AVOID_SOURCES_KEY).as_deref())
}

/// The avoided members that count now, for the next start request.
pub(super) fn stored_avoid_source_ids() -> Vec<u32> { avoid_source_ids(&stored_avoid_sources(), now_secs()) }

/// Notes `member` as undecodable in this browser.
pub(super) fn remember_avoid_source(member: u32) {
    let list = add_avoid_source(&stored_avoid_sources(), member, now_secs());
    set_local_storage_item(AVOID_SOURCES_KEY, &encode_avoid_sources(&list));
}

/// Forgets `member`: it played, so the browser can decode it after all.
pub(super) fn forget_avoid_source(member: u32) {
    let list = remove_avoid_source(&stored_avoid_sources(), member);
    set_local_storage_item(AVOID_SOURCES_KEY, &encode_avoid_sources(&list));
}

#[cfg(test)]
mod tests {
    use super::{
        add_avoid_source, avoid_source_ids, encode_avoid_sources, parse_avoid_sources, played_long_enough,
        remove_avoid_source, AVOID_SOURCE_MAX_AGE_SECS, MAX_AVOID_SOURCES,
    };

    const NOW: u64 = 1_700_000_000;

    #[test]
    fn web_avoid_sources_round_trip_and_damaged_content_is_empty() {
        let list = vec![(201, NOW), (202, NOW + 60)];
        assert_eq!(parse_avoid_sources(Some(&encode_avoid_sources(&list))), list);
        for damaged in [None, Some(""), Some("nope"), Some("[1,2]"), Some(r#"{"a":1}"#), Some("[[201]]")] {
            assert_eq!(parse_avoid_sources(damaged), Vec::<(u32, u64)>::new(), "{damaged:?}");
        }
    }

    #[test]
    fn web_avoid_sources_count_at_exactly_seven_days_and_no_longer_after() {
        let list = vec![(201, NOW), (202, NOW + 1)];
        assert_eq!(avoid_source_ids(&list, NOW + AVOID_SOURCE_MAX_AGE_SECS), vec![201, 202]);
        assert_eq!(avoid_source_ids(&list, NOW + AVOID_SOURCE_MAX_AGE_SECS + 1), vec![202]);
        assert!(avoid_source_ids(&list, NOW - 1).is_empty(), "not from the future");
        assert_eq!(avoid_source_ids(&[(201, NOW), (201, NOW)], NOW), vec![201], "each member once");
        let many: Vec<(u32, u64)> = (1..=70).map(|member| (member, NOW)).collect();
        assert_eq!(avoid_source_ids(&many, NOW), (7..=70).collect::<Vec<u32>>());
    }

    #[test]
    fn web_avoid_sources_keep_at_most_64_and_the_oldest_leave() {
        let mut list = Vec::new();
        for member in 1..=65 {
            list = add_avoid_source(&list, member, NOW + u64::from(member));
        }
        assert_eq!(list.len(), MAX_AVOID_SOURCES);
        assert_eq!(list.first(), Some(&(2, NOW + 2)));
        assert_eq!(list.last(), Some(&(65, NOW + 65)));

        let refreshed = add_avoid_source(&list, 65, NOW + 1000);
        assert_eq!(refreshed.len(), 64);
        assert_eq!(refreshed.last(), Some(&(65, NOW + 1000)), "noted again takes the newest time");

        let pruned =
            add_avoid_source(&[(1, NOW), (2, NOW + AVOID_SOURCE_MAX_AGE_SECS)], 3, NOW + AVOID_SOURCE_MAX_AGE_SECS + 1);
        assert_eq!(pruned, vec![(2, NOW + AVOID_SOURCE_MAX_AGE_SECS), (3, NOW + AVOID_SOURCE_MAX_AGE_SECS + 1)]);
    }

    #[test]
    fn web_avoid_sources_remove_only_the_member_and_five_played_seconds_are_enough() {
        let list = vec![(201, NOW), (202, NOW)];
        assert_eq!(remove_avoid_source(&list, 201), vec![(202, NOW)]);
        assert_eq!(remove_avoid_source(&list, 999), list);
        assert!(!played_long_enough(4));
        assert!(played_long_enough(5));
    }
}
