use crate::model::{OverrideEntryState, OverrideItemKind, PlaylistClusterBouquetDto, XtreamCluster};
use std::collections::BTreeMap;

pub const TARGET_BOUQUET_VERSION: u8 = 2;

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TargetBouquetMode {
    #[default]
    Whitelist,
    Blacklist,
}

/// Single channels of one input: the override id and the name the channel had when it was chosen.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ChosenChannelsDto {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub live: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vod: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub series: BTreeMap<String, String>,
}

impl ChosenChannelsDto {
    pub fn is_empty(&self) -> bool { self.live.is_empty() && self.vod.is_empty() && self.series.is_empty() }

    pub fn of_kind(&self, kind: OverrideItemKind) -> &BTreeMap<String, String> {
        match kind {
            OverrideItemKind::Live => &self.live,
            OverrideItemKind::Vod => &self.vod,
            OverrideItemKind::Series => &self.series,
        }
    }

    pub fn of_kind_mut(&mut self, kind: OverrideItemKind) -> &mut BTreeMap<String, String> {
        match kind {
            OverrideItemKind::Live => &mut self.live,
            OverrideItemKind::Vod => &mut self.vod,
            OverrideItemKind::Series => &mut self.series,
        }
    }

    pub fn len(&self) -> usize { self.live.len() + self.vod.len() + self.series.len() }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct TargetBouquetDto {
    pub mode: TargetBouquetMode,
    pub groups: PlaylistClusterBouquetDto,
    /// Single channels next to the groups, by parent input name. Only a whitelist has them. They do not narrow the
    /// groups: `null` still means all groups of the kind, an empty list none.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub channels: BTreeMap<String, ChosenChannelsDto>,
}

impl TargetBouquetDto {
    pub fn new(mode: TargetBouquetMode, mut groups: PlaylistClusterBouquetDto) -> Self {
        groups.canonicalize_for_target();
        Self { mode, groups, channels: BTreeMap::new() }
    }

    pub fn whitelist(groups: PlaylistClusterBouquetDto) -> Self { Self::new(TargetBouquetMode::Whitelist, groups) }

    #[inline]
    pub fn is_unrestricted(&self) -> bool { self.channels.is_empty() && self.groups.is_target_unrestricted() }

    pub fn canonicalize(&mut self) {
        self.channels.retain(|_, chosen| !chosen.is_empty());
        if self.channels.is_empty() {
            self.groups.canonicalize_for_target();
        } else {
            // With single channels an empty group list still leaves its kind out.
            self.groups.sort_and_dedup();
        }
    }

    fn groups_of_mut(&mut self, kind: OverrideItemKind) -> &mut Option<Vec<String>> {
        match kind {
            OverrideItemKind::Live => &mut self.groups.live,
            OverrideItemKind::Vod => &mut self.groups.vod,
            OverrideItemKind::Series => &mut self.groups.series,
        }
    }

    /// Adds and removes single channels. `Err` tells why the change is refused, the bouquet is not usable then.
    pub fn change_channels(&mut self, change: ChangeBouquetChannelsDto) -> Result<(), &'static str> {
        self.canonicalize();
        if self.mode == TargetBouquetMode::Blacklist {
            if !change.replace || !self.is_unrestricted() {
                return Err("The bouquet of this target leaves groups out. Single channels need the mode 'whitelist'");
            }
            self.mode = TargetBouquetMode::Whitelist;
        }
        for kind in OverrideItemKind::ALL {
            if change.add.values().all(|chosen| chosen.of_kind(kind).is_empty()) {
                continue;
            }
            if change.replace {
                self.channels.values_mut().for_each(|chosen| chosen.of_kind_mut(kind).clear());
                *self.groups_of_mut(kind) = None;
            } else if self.groups_of_mut(kind).is_none() {
                return Err("The target publishes everything of this kind already. Use 'replace' to publish only the \
                            chosen channels");
            }
            // From now on this kind is a choice, also when its last channel is removed again.
            self.groups_of_mut(kind).get_or_insert_default();
        }
        for (input, added) in change.add {
            let chosen = self.channels.entry(input).or_default();
            for kind in OverrideItemKind::ALL {
                chosen.of_kind_mut(kind).extend(added.of_kind(kind).clone());
            }
        }
        for (input, removed) in &change.remove {
            let Some(chosen) = self.channels.get_mut(input) else { continue };
            for kind in OverrideItemKind::ALL {
                chosen.of_kind_mut(kind).retain(|id, _| !removed.of_kind(kind).contains_key(id));
            }
        }
        let had_choice = !self.is_unrestricted();
        self.canonicalize();
        if had_choice && self.is_unrestricted() && !change.allow_everything {
            return Err("Without this choice the target would publish everything. Confirm with 'allow_everything'");
        }
        Ok(())
    }

    pub fn channel_count(&self) -> usize { self.channels.values().map(ChosenChannelsDto::len).sum() }
}

/// A change of the single channels of a target, by parent input name.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields, default)]
pub struct ChangeBouquetChannelsDto {
    /// Publish only the added channels of the kinds that `add` has. Chosen groups of these kinds are dropped.
    pub replace: bool,
    /// Accept that nothing is chosen any more, which publishes everything.
    pub allow_everything: bool,
    pub add: BTreeMap<String, ChosenChannelsDto>,
    pub remove: BTreeMap<String, ChosenChannelsDto>,
}

/// What the bouquet editor saves. Without `channels` the stored single channels stay. `base` is the bouquet as
/// loaded: the save is refused when something changed since that it would overwrite. Without it there is no check.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Default)]
#[serde(deny_unknown_fields)]
pub struct SaveTargetBouquetDto {
    pub mode: TargetBouquetMode,
    pub groups: PlaylistClusterBouquetDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<BTreeMap<String, ChosenChannelsDto>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<TargetBouquetDto>,
}

/// One single channel of a target and whether its input still has it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ChosenChannelDto {
    pub input: String,
    pub kind: OverrideItemKind,
    pub id: String,
    pub name: String,
    pub state: OverrideEntryState,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TargetBouquetFileDto {
    pub version: u8,
    pub target: String,
    #[serde(flatten)]
    pub bouquet: TargetBouquetDto,
}

impl TargetBouquetFileDto {
    pub fn new(target: impl Into<String>, bouquet: TargetBouquetDto) -> Self {
        let mut file = Self { version: TARGET_BOUQUET_VERSION, target: target.into(), bouquet };
        file.canonicalize();
        file
    }

    #[inline]
    pub fn is_unrestricted(&self) -> bool { self.bouquet.is_unrestricted() }

    pub fn canonicalize(&mut self) { self.bouquet.canonicalize(); }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TargetBouquetStreamEventDto {
    Selection { bouquet: Option<TargetBouquetDto> },
    InputStarted { input: String },
    InputChunk { input: String, cluster: XtreamCluster, groups: Vec<String>, is_last_for_cluster: bool },
    InputFinished { input: String, groups: usize },
    InputWarning { input: String, message: String },
    Complete,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct TargetBouquetStatusDto {
    pub name: String,
    pub mode: Option<TargetBouquetMode>,
    pub group_count: usize,
    #[serde(default)]
    pub channel_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_yaml_and_json() {
        let file = TargetBouquetFileDto::new(
            "family",
            TargetBouquetDto::new(
                TargetBouquetMode::Blacklist,
                PlaylistClusterBouquetDto {
                    live: Some(vec!["News".to_string(), "Kids".to_string()]),
                    vod: Some(vec!["Movies".to_string()]),
                    series: None,
                },
            ),
        );

        let json = serde_json::to_string(&file).expect("serialize json");
        let from_json: TargetBouquetFileDto = serde_json::from_str(&json).expect("deserialize json");
        assert_eq!(file, from_json);

        let yaml = serde_saphyr::to_string(&file).expect("serialize yaml");
        let from_yaml: TargetBouquetFileDto = serde_saphyr::from_str(&yaml).expect("deserialize yaml");
        assert_eq!(file, from_yaml);
    }

    #[test]
    fn rejects_unknown_fields() {
        let yaml = "version: 2\ntarget: family\nmode: whitelist\nextra_field: oops\ngroups:\n  live:\n    - Kids\n";
        let result: Result<TargetBouquetFileDto, _> = serde_saphyr::from_str(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_legacy_files_without_an_explicit_mode() {
        let yaml = "version: 1\ntarget: family\ngroups:\n  live:\n    - Kids\n";
        let result: Result<TargetBouquetFileDto, _> = serde_saphyr::from_str(yaml);
        assert!(result.is_err());
    }

    #[test]
    fn canonicalization_sorts_and_deduplicates_without_trimming_or_case_folding() {
        let mut dto = PlaylistClusterBouquetDto {
            live: Some(vec![
                " Zebra".to_string(),
                "news".to_string(),
                "News".to_string(),
                " Zebra".to_string(),
                String::new(),
            ]),
            vod: Some(vec![]),
            series: None,
        };

        dto.canonicalize_for_target();
        let live = dto.live.as_ref().expect("live should be Some");
        assert_eq!(live, &vec!["", " Zebra", "News", "news"]);
        assert_eq!(dto.vod, Some(Vec::new()));
        assert!(dto.series.is_none());
        assert!(!dto.is_target_unrestricted());
    }

    #[test]
    fn uncategorized_empty_string_is_restricted() {
        let mut file = TargetBouquetFileDto {
            version: TARGET_BOUQUET_VERSION,
            target: "test".to_string(),
            bouquet: TargetBouquetDto::whitelist(PlaylistClusterBouquetDto {
                live: Some(vec![String::new()]),
                vod: None,
                series: None,
            }),
        };
        file.canonicalize();
        assert!(!file.is_unrestricted());
        assert_eq!(file.bouquet.groups.live, Some(vec![String::new()]));
    }

    #[test]
    fn all_empty_is_unrestricted() {
        let mut file = TargetBouquetFileDto {
            version: TARGET_BOUQUET_VERSION,
            target: "test".to_string(),
            bouquet: TargetBouquetDto::new(
                TargetBouquetMode::Blacklist,
                PlaylistClusterBouquetDto { live: Some(vec![]), vod: Some(vec![]), series: None },
            ),
        };
        file.canonicalize();
        assert!(file.is_unrestricted());
        assert_eq!(file.bouquet.mode, TargetBouquetMode::Blacklist);
        assert_eq!(file.bouquet.groups.live, None);
        assert_eq!(file.bouquet.groups.vod, None);
        assert_eq!(file.bouquet.groups.series, None);
    }

    #[test]
    fn stream_event_serde_round_trip() {
        let event = TargetBouquetStreamEventDto::InputChunk {
            input: "provider_1".to_string(),
            cluster: XtreamCluster::Live,
            groups: vec!["News HD".to_string()],
            is_last_for_cluster: true,
        };
        let json = serde_json::to_string(&event).expect("serialize");
        let parsed: TargetBouquetStreamEventDto = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(event, parsed);
    }

    fn live(ids: &[&str]) -> BTreeMap<String, ChosenChannelsDto> {
        let live = ids.iter().map(|id| (id.to_string(), format!("name {id}"))).collect();
        BTreeMap::from([("provider".to_string(), ChosenChannelsDto { live, ..Default::default() })])
    }

    fn live_ids(bouquet: &TargetBouquetDto) -> Vec<&str> {
        bouquet.channels.values().flat_map(|chosen| chosen.live.keys()).map(String::as_str).collect()
    }

    #[test]
    fn channels_are_added_replaced_and_removed() {
        let mut bouquet = TargetBouquetDto::default();
        let add = |ids: &[&str]| ChangeBouquetChannelsDto { add: live(ids), ..Default::default() };
        assert!(bouquet.clone().change_channels(add(&["1"])).is_err(), "everything is published already");

        bouquet.change_channels(ChangeBouquetChannelsDto { replace: true, ..add(&["1", "2"]) }).expect("replace");
        assert_eq!((live_ids(&bouquet), bouquet.groups.vod.as_ref()), (vec!["1", "2"], None));
        bouquet.change_channels(add(&["3"])).expect("add");
        assert_eq!(live_ids(&bouquet), ["1", "2", "3"]);
        bouquet.change_channels(ChangeBouquetChannelsDto { replace: true, ..add(&["4"]) }).expect("replace again");
        assert_eq!(live_ids(&bouquet), ["4"]);

        let remove = ChangeBouquetChannelsDto { remove: live(&["4"]), ..Default::default() };
        assert!(bouquet.clone().change_channels(remove.clone()).is_err(), "the last one needs a confirmation");
        bouquet.change_channels(ChangeBouquetChannelsDto { allow_everything: true, ..remove }).expect("confirmed");
        assert!(bouquet.is_unrestricted());
    }

    #[test]
    fn a_kind_without_its_last_channel_stays_out_while_another_kind_is_chosen() {
        let vod = BTreeMap::from([("9".to_string(), "Film".to_string())]);
        let mut add = live(&["1"]);
        add.get_mut("provider").expect("input").vod = vod;
        let mut bouquet = TargetBouquetDto::default();
        bouquet.change_channels(ChangeBouquetChannelsDto { replace: true, add, ..Default::default() }).expect("choose");
        let remove = ChangeBouquetChannelsDto { remove: live(&["1"]), ..Default::default() };
        bouquet.change_channels(remove).expect("movies are still chosen");
        assert_eq!(bouquet.groups.live, Some(Vec::new()));
        assert_eq!(bouquet.channel_count(), 1);
    }

    #[test]
    fn a_blacklist_with_groups_takes_no_single_channels() {
        let groups = PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), ..Default::default() };
        let change = ChangeBouquetChannelsDto { replace: true, add: live(&["1"]), ..Default::default() };
        let mut blacklist = TargetBouquetDto::new(TargetBouquetMode::Blacklist, groups);
        assert!(blacklist.change_channels(change.clone()).is_err());
        let mut empty = TargetBouquetDto { mode: TargetBouquetMode::Blacklist, ..Default::default() };
        empty.change_channels(change).expect("nothing is left out yet");
        assert_eq!(empty.mode, TargetBouquetMode::Whitelist);
    }

    #[test]
    fn single_channels_are_stored_by_input_and_older_files_still_load() {
        let old = "version: 2\ntarget: family\nmode: whitelist\ngroups:\n  live:\n    - Kids\n";
        let mut file: TargetBouquetFileDto = serde_saphyr::from_str(old).expect("older file");
        assert!(file.bouquet.channels.is_empty());
        assert!(!serde_saphyr::to_string(&file).expect("yaml").contains("channels"), "no key without channels");

        let chosen = file.bouquet.channels.entry("provider".to_string()).or_default();
        chosen.of_kind_mut(OverrideItemKind::Live).insert("7".to_string(), "Kids One".to_string());
        let yaml = serde_saphyr::to_string(&file).expect("yaml");
        let loaded: TargetBouquetFileDto = serde_saphyr::from_str(&yaml).expect("round trip");
        assert_eq!(loaded, file);
        assert_eq!(loaded.bouquet.channel_count(), 1);
    }
}
