//! Saved channel order of one target group, as edited in the Playlist Explorer.
//!
//! One entry names a channel by its canonical override identity: the parent input name, the item
//! kind and the stable override id. The display name is not stored, so a provider rename of the
//! channel keeps its saved place.

use crate::model::{OverrideItemKind, TargetGroupCluster, XtreamCluster};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const CHANNEL_ORDER_SCHEMA_VERSION: u32 = 1;

/// Upper bound of channel entries one stored group order holds.
pub const MAX_CHANNEL_ORDER_ENTRIES: usize = 10_000;

impl From<XtreamCluster> for TargetGroupCluster {
    fn from(cluster: XtreamCluster) -> Self {
        match cluster {
            XtreamCluster::Live => Self::Live,
            XtreamCluster::Video => Self::Vod,
            XtreamCluster::Series => Self::Series,
        }
    }
}

impl From<TargetGroupCluster> for XtreamCluster {
    fn from(cluster: TargetGroupCluster) -> Self {
        match cluster {
            TargetGroupCluster::Live => Self::Live,
            TargetGroupCluster::Vod => Self::Video,
            TargetGroupCluster::Series => Self::Series,
        }
    }
}

/// One channel of a saved group order, by parent input, kind and stable id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ChannelOrderEntryDto {
    pub input: String,
    pub kind: OverrideItemKind,
    pub id: String,
}

/// The saved order of one group of one cluster.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOrderGroupDto {
    pub cluster: TargetGroupCluster,
    pub group: String,
    #[serde(default)]
    pub channels: Vec<ChannelOrderEntryDto>,
}

/// Content of `<override_dir>/channel_order/<target>.yml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelOrderFileDto {
    pub schema_version: u32,
    #[serde(default)]
    pub groups: Vec<ChannelOrderGroupDto>,
}

impl Default for ChannelOrderFileDto {
    fn default() -> Self { Self { schema_version: CHANNEL_ORDER_SCHEMA_VERSION, groups: Vec::new() } }
}

impl ChannelOrderFileDto {
    #[must_use]
    pub fn group(&self, cluster: TargetGroupCluster, group: &str) -> Option<&ChannelOrderGroupDto> {
        self.groups.iter().find(|stored| stored.cluster == cluster && stored.group == group)
    }

    #[must_use]
    pub fn group_channels(&self, cluster: TargetGroupCluster, group: &str) -> Vec<ChannelOrderEntryDto> {
        self.group(cluster, group).map_or_else(Vec::new, |stored| dedupe_channel_entries(&stored.channels))
    }

    /// Sets the order of one group. An empty order removes the group from the file.
    pub fn set_group(&mut self, cluster: TargetGroupCluster, group: &str, channels: Vec<ChannelOrderEntryDto>) {
        self.groups.retain(|stored| !(stored.cluster == cluster && stored.group == group));
        if !channels.is_empty() {
            self.groups.push(ChannelOrderGroupDto { cluster, group: group.to_string(), channels });
        }
        self.groups.sort_by(|left, right| {
            (left.cluster.as_str(), left.group.as_str()).cmp(&(right.cluster.as_str(), right.group.as_str()))
        });
    }
}

/// Drops duplicate entries; the first occurrence of an entry wins.
#[must_use]
pub fn dedupe_channel_entries(entries: &[ChannelOrderEntryDto]) -> Vec<ChannelOrderEntryDto> {
    let mut seen: HashSet<&ChannelOrderEntryDto> = HashSet::with_capacity(entries.len());
    entries.iter().filter(|entry| seen.insert(entry)).cloned().collect()
}

/// Merges a freshly saved visible order with the stored one.
///
/// Requested entries keep the requested order. A stored entry that the request does not contain
/// stays behind the requested entry it followed before, or in front when it followed none.
/// At [`MAX_CHANNEL_ORDER_ENTRIES`] the missing entries at the end of the stored order are dropped.
#[must_use]
pub fn merge_channel_order(
    stored: &[ChannelOrderEntryDto],
    requested: &[ChannelOrderEntryDto],
) -> Vec<ChannelOrderEntryDto> {
    let stored = dedupe_channel_entries(stored);
    let requested = dedupe_channel_entries(requested);
    let requested_set: HashSet<&ChannelOrderEntryDto> = requested.iter().collect();
    let mut room = MAX_CHANNEL_ORDER_ENTRIES.saturating_sub(requested.len());
    let mut front = Vec::new();
    let mut followers: HashMap<&ChannelOrderEntryDto, Vec<&ChannelOrderEntryDto>> = HashMap::new();
    let mut anchor = None;
    for entry in &stored {
        if requested_set.contains(entry) {
            anchor = Some(entry);
        } else if room > 0 {
            room -= 1;
            match anchor {
                Some(anchor) => followers.entry(anchor).or_default().push(entry),
                None => front.push(entry),
            }
        }
    }
    let mut result: Vec<ChannelOrderEntryDto> = front.into_iter().cloned().collect();
    for entry in &requested {
        result.push(entry.clone());
        result.extend(followers.remove(entry).into_iter().flatten().cloned());
    }
    result
}

/// Body of a successful `GET /playlist/channel_order`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOrderDto {
    pub target: String,
    pub cluster: TargetGroupCluster,
    pub group: String,
    /// Revision of the whole channel order file; a missing file carries the empty revision.
    pub revision: String,
    pub channels: Vec<ChannelOrderEntryDto>,
}

/// Body of `PUT /playlist/channel_order`.
///
/// `base_revision` is the revision the client read from the last `GET`. An empty `channels`
/// list removes the saved order of the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOrderSaveRequest {
    pub target: String,
    pub cluster: TargetGroupCluster,
    pub group: String,
    pub channels: Vec<ChannelOrderEntryDto>,
    pub base_revision: String,
}

/// Body of a successful `PUT /playlist/channel_order`, with the merged stored order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelOrderSaveResponse {
    pub channels: Vec<ChannelOrderEntryDto>,
    /// Revision of the channel order file after the save.
    pub revision: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str) -> ChannelOrderEntryDto {
        ChannelOrderEntryDto { input: "provider-a".to_string(), kind: OverrideItemKind::Live, id: id.to_string() }
    }

    fn ids(entries: &[ChannelOrderEntryDto]) -> Vec<&str> { entries.iter().map(|entry| entry.id.as_str()).collect() }

    #[test]
    fn merge_keeps_unseen_entries_behind_their_predecessor() {
        let stored = [entry("a"), entry("b"), entry("c"), entry("d")];
        assert_eq!(ids(&merge_channel_order(&stored, &[entry("d"), entry("a")])), ["d", "a", "b", "c"]);
    }

    #[test]
    fn merge_keeps_leading_unseen_entries_in_front() {
        let stored = [entry("x"), entry("a"), entry("b")];
        assert_eq!(ids(&merge_channel_order(&stored, &[entry("a"), entry("b")])), ["x", "a", "b"]);
    }

    #[test]
    fn merge_drops_unseen_entries_past_the_limit() {
        let stored: Vec<_> = (0..MAX_CHANNEL_ORDER_ENTRIES).map(|id| entry(&id.to_string())).collect();
        let merged = merge_channel_order(&stored, &[entry("new-1"), entry("new-2")]);
        assert_eq!(merged.len(), MAX_CHANNEL_ORDER_ENTRIES);
        assert_eq!(merged[0], stored[0]);
        assert_eq!(merged[merged.len() - 3], stored[MAX_CHANNEL_ORDER_ENTRIES - 3]);
        assert_eq!(ids(&merged[merged.len() - 2..]), ["new-1", "new-2"]);
    }

    #[test]
    fn merge_first_duplicate_wins() {
        let stored = [entry("a"), entry("a"), entry("b")];
        assert_eq!(ids(&merge_channel_order(&stored, &[entry("b")])), ["a", "b"]);
        assert_eq!(ids(&dedupe_channel_entries(&[entry("a"), entry("b"), entry("a")])), ["a", "b"]);
    }

    #[test]
    fn file_round_trips_through_yaml() {
        let mut file = ChannelOrderFileDto::default();
        file.set_group(TargetGroupCluster::Live, "News", vec![entry("80510")]);
        let yaml = serde_saphyr::to_string(&file).expect("yaml");
        let parsed: ChannelOrderFileDto = serde_saphyr::from_str(&yaml).expect("parse");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.group_channels(TargetGroupCluster::Live, "News"), [entry("80510")]);
        assert_eq!(parsed.group_channels(TargetGroupCluster::Live, "Sports"), Vec::<ChannelOrderEntryDto>::new());
    }
}
