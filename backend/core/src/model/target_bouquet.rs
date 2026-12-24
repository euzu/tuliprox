use crate::model::{override_key, InputAliasMap, OverrideKey};
use shared::model::{
    ChosenChannelsDto, OverrideItemKind, PlaylistItemHeader, TargetBouquetDto, TargetBouquetMode, XtreamCluster,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

/// Target-local compiled bouquet filter evaluated per item before transformation.
#[derive(Debug, Clone)]
pub struct TargetBouquetFilter {
    mode: TargetBouquetMode,
    live: Option<HashSet<String>>,
    vod: Option<HashSet<String>>,
    series: Option<HashSet<String>>,
    /// Single channels by parent input name.
    channels: HashMap<String, HashSet<OverrideKey>>,
    aliases: Arc<InputAliasMap>,
}

fn chosen_keys(chosen: &ChosenChannelsDto) -> HashSet<OverrideKey> {
    [OverrideItemKind::Live, OverrideItemKind::Vod, OverrideItemKind::Series]
        .into_iter()
        .flat_map(|kind| chosen.of_kind(kind).keys().map(move |id| OverrideKey::new(kind, id.as_str())))
        .collect()
}

impl TargetBouquetFilter {
    pub fn from_dto(mut bouquet: TargetBouquetDto, aliases: Arc<InputAliasMap>) -> Option<Self> {
        if bouquet.mode == TargetBouquetMode::Blacklist {
            bouquet.channels.clear();
        }
        bouquet.canonicalize();
        if bouquet.is_unrestricted() {
            return None;
        }
        let channels = bouquet.channels.iter().map(|(input, chosen)| (input.clone(), chosen_keys(chosen))).collect();
        let live = bouquet.groups.live.map(|v| v.into_iter().collect::<HashSet<String>>());
        let vod = bouquet.groups.vod.map(|v| v.into_iter().collect::<HashSet<String>>());
        let series = bouquet.groups.series.map(|v| v.into_iter().collect::<HashSet<String>>());
        Some(Self { mode: bouquet.mode, live, vod, series, channels, aliases })
    }

    #[inline]
    fn for_cluster(&self, cluster: XtreamCluster) -> Option<&HashSet<String>> {
        match cluster {
            XtreamCluster::Live => self.live.as_ref(),
            XtreamCluster::Video => self.vod.as_ref(),
            XtreamCluster::Series => self.series.as_ref(),
        }
    }

    #[inline]
    pub fn allows(&self, cluster: XtreamCluster, group: &str) -> bool {
        let groups = self.for_cluster(cluster);
        match self.mode {
            TargetBouquetMode::Whitelist => groups.is_none_or(|groups| groups.contains(group)),
            TargetBouquetMode::Blacklist => groups.is_none_or(|groups| !groups.contains(group)),
        }
    }

    /// Whether the target gets this item, by its group or as a single channel.
    pub fn allows_item(&self, header: &PlaylistItemHeader) -> bool {
        self.allows(header.xtream_cluster, &header.group) || self.is_chosen(header)
    }

    fn is_chosen(&self, header: &PlaylistItemHeader) -> bool {
        if self.channels.is_empty() {
            return false;
        }
        let Some(chosen) = self.aliases.parent_of(&header.input_name).and_then(|parent| self.channels.get(parent))
        else {
            return false;
        };
        override_key(header, &self.aliases).is_some_and(|key| chosen.contains(&key))
    }

    pub fn channel_count(&self) -> usize { self.channels.values().map(HashSet::len).sum() }

    pub fn cluster_counts(&self) -> (Option<usize>, Option<usize>, Option<usize>) {
        (
            self.live.as_ref().map(HashSet::len),
            self.vod.as_ref().map(HashSet::len),
            self.series.as_ref().map(HashSet::len),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConfigInput, ConfigInputAlias};
    use shared::model::{ConfigInputAliasDto, InputType, PlaylistClusterBouquetDto, PlaylistItemType};

    fn compiled(bouquet: TargetBouquetDto) -> Option<TargetBouquetFilter> {
        let input = |name: &str, aliases: Option<Vec<ConfigInputAlias>>| {
            Arc::new(ConfigInput {
                name: name.into(),
                input_type: InputType::Xtream,
                url: "http://p.invalid".to_string(),
                aliases,
                ..Default::default()
            })
        };
        let second = ConfigInputAlias::from(&ConfigInputAliasDto {
            name: "second".into(),
            url: "http://q.invalid".into(),
            ..Default::default()
        });
        let inputs = [input("first", Some(vec![second])), input("other", None)];
        TargetBouquetFilter::from_dto(bouquet, Arc::new(InputAliasMap::from_inputs(&inputs)))
    }

    fn whitelist(groups: PlaylistClusterBouquetDto) -> TargetBouquetDto {
        TargetBouquetDto::new(TargetBouquetMode::Whitelist, groups)
    }

    #[test]
    fn allows_all_when_cluster_is_none() {
        let filter = compiled(whitelist(PlaylistClusterBouquetDto {
            live: Some(vec!["News".to_string()]),
            vod: None,
            series: None,
        }))
        .expect("filter should be Some");

        assert!(filter.allows(XtreamCluster::Live, "News"));
        assert!(!filter.allows(XtreamCluster::Live, "Sports"));
        assert!(filter.allows(XtreamCluster::Video, "Any Movie"));
        assert!(filter.allows(XtreamCluster::Series, "Any Series"));
    }

    #[test]
    fn case_sensitive_exact_matching() {
        let filter = compiled(whitelist(PlaylistClusterBouquetDto {
            live: Some(vec!["news".to_string(), String::new()]),
            vod: None,
            series: None,
        }))
        .expect("filter should be Some");

        assert!(filter.allows(XtreamCluster::Live, "news"));
        assert!(!filter.allows(XtreamCluster::Live, "News"));
        assert!(filter.allows(XtreamCluster::Live, ""));
    }

    #[test]
    fn returns_none_when_unrestricted() {
        let filter = compiled(whitelist(PlaylistClusterBouquetDto { live: None, vod: None, series: None }));
        assert!(filter.is_none());

        let filter_empty =
            compiled(whitelist(PlaylistClusterBouquetDto { live: Some(vec![]), vod: None, series: None }));
        assert!(filter_empty.is_none());
    }

    #[test]
    fn empty_cluster_excludes_that_cluster_when_another_cluster_is_selected() {
        let filter = compiled(whitelist(PlaylistClusterBouquetDto {
            live: Some(vec!["News".to_string()]),
            vod: Some(vec![]),
            series: None,
        }))
        .expect("filter should be Some");

        assert!(filter.allows(XtreamCluster::Live, "News"));
        assert!(!filter.allows(XtreamCluster::Live, "Sports"));
        assert!(!filter.allows(XtreamCluster::Video, "Any Movie"));
    }

    #[test]
    fn blacklist_excludes_selected_groups_and_allows_everything_else() {
        let filter = compiled(TargetBouquetDto::new(
            TargetBouquetMode::Blacklist,
            PlaylistClusterBouquetDto { live: Some(vec!["Sports".to_string()]), vod: Some(Vec::new()), series: None },
        ))
        .expect("filter should be Some");

        assert!(!filter.allows(XtreamCluster::Live, "Sports"));
        assert!(filter.allows(XtreamCluster::Live, "News"));
        assert!(filter.allows(XtreamCluster::Video, "Any Movie"));
        assert!(filter.allows(XtreamCluster::Series, "Any Series"));
    }

    fn item(input: &str, id: &str, item_type: PlaylistItemType, group: &str) -> PlaylistItemHeader {
        PlaylistItemHeader {
            id: id.into(),
            input_name: input.into(),
            url: format!("http://p.invalid/live/u/p/{id}.ts").into(),
            group: group.into(),
            item_type,
            xtream_cluster: XtreamCluster::try_from(item_type).expect("cluster"),
            ..Default::default()
        }
    }

    /// The channel next to the live groups of the bouquet, or alone when it names none.
    fn with_live_channel(mut bouquet: TargetBouquetDto, input: &str, id: &str) -> TargetBouquetDto {
        bouquet.groups.live.get_or_insert_default();
        bouquet.channels.entry(input.to_string()).or_default().live.insert(id.to_string(), String::new());
        bouquet
    }

    #[test]
    fn a_single_channel_restricts_only_its_own_kind() {
        let filter = compiled(with_live_channel(TargetBouquetDto::default(), "first", "7")).expect("filter");

        assert!(filter.allows_item(&item("first", "7", PlaylistItemType::Live, "News")));
        assert!(!filter.allows_item(&item("first", "8", PlaylistItemType::Live, "News")));
        assert!(!filter.allows_item(&item("other", "7", PlaylistItemType::Live, "News")), "another provider");
        assert!(filter.allows_item(&item("first", "7", PlaylistItemType::Video, "Movies")), "movies are unrestricted");
        assert_eq!(filter.channel_count(), 1);
    }

    #[test]
    fn all_groups_stay_published_next_to_a_single_channel() {
        let mut bouquet = with_live_channel(TargetBouquetDto::default(), "first", "7");
        bouquet.groups.live = None;
        bouquet.groups.vod = Some(vec!["Movies".to_string()]);
        let filter = compiled(bouquet).expect("filter");
        assert!(filter.allows_item(&item("first", "8", PlaylistItemType::Live, "A group that is new")));
        assert!(!filter.allows_item(&item("first", "8", PlaylistItemType::Video, "Series")));
    }

    #[test]
    fn a_chosen_channel_is_found_on_every_account_of_its_input() {
        let filter = compiled(with_live_channel(TargetBouquetDto::default(), "first", "7")).expect("filter");
        assert!(filter.allows_item(&item("second", "7", PlaylistItemType::Live, "News")));
    }

    #[test]
    fn groups_and_single_channels_add_up() {
        let groups =
            PlaylistClusterBouquetDto { live: Some(vec!["News".to_string()]), vod: Some(Vec::new()), series: None };
        let filter = compiled(with_live_channel(whitelist(groups), "first", "7")).expect("filter");

        assert!(filter.allows_item(&item("other", "1", PlaylistItemType::Live, "News")));
        assert!(filter.allows_item(&item("first", "7", PlaylistItemType::Live, "Sports")));
        assert!(!filter.allows_item(&item("first", "8", PlaylistItemType::Live, "Sports")));
        assert!(!filter.allows_item(&item("first", "9", PlaylistItemType::Video, "Movies")), "movies are left out");
    }

    #[test]
    fn an_empty_group_list_stays_next_to_single_channels() {
        let groups = PlaylistClusterBouquetDto { live: None, vod: Some(Vec::new()), series: None };
        let mut bouquet = with_live_channel(TargetBouquetDto { groups, ..Default::default() }, "first", "7");
        bouquet.canonicalize();
        assert_eq!(bouquet.groups.vod, Some(Vec::new()));

        bouquet.channels.get_mut("first").expect("input").live.clear();
        bouquet.canonicalize();
        assert_eq!((bouquet.groups.vod.clone(), bouquet.channels.len()), (None, 0));
        assert!(compiled(bouquet).is_none(), "nothing chosen is unrestricted");
    }
}
