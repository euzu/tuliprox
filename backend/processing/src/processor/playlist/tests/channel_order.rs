//! The saved channel order of a group is applied as the last step of the sort plan: listed
//! channels first in saved order, unlisted channels keep their planned order behind them, and
//! the group order computed before it does not move.

use super::target::{finalize_playlist_view, PlaylistViewKind};
use crate::processor::{playlist::overrides::ChannelOrderSet, sort::sort_playlist};
use shared::{
    model::{
        ChannelOrderEntryDto, ChannelOrderFileDto, ChannelOrderGroupDto, ConfigTargetDto, FieldDelta, ItemOverride,
        NoPlugins, OverrideItemKind, PlaylistGroup, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
        PluginRunReport, TargetGroupCluster, XtreamCluster,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::{
    model::{ConfigInput, ConfigTarget, InputAliasMap},
    utils::StepMeasure,
};

const NAME_ASC_SORT: &str = "\
name: Sorted
output:
  - type: m3u
    filename: sorted.m3u
sort:
  rules:
    - target: channel
      field: title
      order: asc
      filter: 'Type = live'
";

const GROUP_ORDER_SORT: &str = "\
name: Grouped
output:
  - type: m3u
    filename: grouped.m3u
sort:
  rules:
    - target: group
      field: group
      order: none
      filter: 'Type = live'
      sequence:
        - '^News$'
        - '^Sports$'
";

fn channel(name: &str, id: &str, group: &str, ordinal: u32) -> PlaylistItem {
    let mut header = PlaylistItemHeader {
        id: id.intern(),
        input_stream_id: id.intern(),
        input_name: "provider-a".intern(),
        name: name.intern(),
        title: name.intern(),
        group: group.intern(),
        url: format!("http://example.com/stream/{id}").intern(),
        item_type: PlaylistItemType::Live,
        xtream_cluster: XtreamCluster::Live,
        source_ordinal: ordinal,
        ..Default::default()
    };
    header.gen_uuid();
    PlaylistItem { header }
}

fn group(title: &str, channels: Vec<PlaylistItem>) -> PlaylistGroup {
    PlaylistGroup { id: 0, title: title.intern(), xtream_cluster: XtreamCluster::Live, channels }
}

fn aliases() -> Arc<InputAliasMap> {
    Arc::new(InputAliasMap::from_inputs(&[Arc::new(ConfigInput {
        name: "provider-a".intern(),
        ..ConfigInput::default()
    })]))
}

fn saved_order(group_title: &str, ids: &[&str]) -> ChannelOrderFileDto {
    ChannelOrderFileDto {
        schema_version: 1,
        groups: vec![ChannelOrderGroupDto {
            cluster: TargetGroupCluster::Live,
            group: group_title.to_string(),
            channels: ids
                .iter()
                .map(|id| ChannelOrderEntryDto {
                    input: "provider-a".to_string(),
                    kind: OverrideItemKind::Live,
                    id: (*id).to_string(),
                })
                .collect(),
        }],
    }
}

fn saved_set(group_title: &str, ids: &[&str]) -> Arc<ChannelOrderSet> {
    ChannelOrderSet::from_file(&saved_order(group_title, ids), aliases()).expect("saved order set")
}

fn flat_names(groups: &[PlaylistGroup]) -> Vec<String> {
    groups.iter().flat_map(|group| &group.channels).map(|item| item.header.name.to_string()).collect()
}

fn group_titles(groups: &[PlaylistGroup]) -> Vec<String> {
    groups.iter().map(|group| group.title.to_string()).collect()
}

fn news_playlist() -> Vec<PlaylistGroup> {
    vec![group(
        "News",
        vec![
            channel("b", "b", "News", 1),
            channel("a", "a", "News", 2),
            channel("c", "c", "News", 3),
            channel("d", "d", "News", 4),
        ],
    )]
}

fn target_from_yaml(yaml: &str) -> ConfigTarget {
    let mut dto: ConfigTargetDto = shared::utils::yaml_from_str(yaml).expect("target fixture");
    dto.prepare(1, None, None).expect("prepared target");
    ConfigTarget::from(&dto)
}

#[test]
fn saved_order_publishes_listed_channels_first_without_rules() {
    let mut playlist = news_playlist();
    let set = saved_set("News", &["c", "a"]);

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["c", "a", "b", "d"]);
}

#[test]
fn saved_order_wins_over_the_name_rule_and_unlisted_keep_the_rule_order() {
    let target = target_from_yaml(NAME_ASC_SORT);
    let set = saved_set("News", &["c", "a"]);

    let mut playlist = news_playlist();
    assert!(sort_playlist(&target, &mut playlist, None, Some(&set)));
    assert_eq!(flat_names(&playlist), ["c", "a", "b", "d"]);

    let mut rule_only = news_playlist();
    assert!(sort_playlist(&target, &mut rule_only, None, None));
    assert_eq!(flat_names(&rule_only), ["a", "b", "c", "d"]);
}

#[test]
fn renamed_channel_keeps_its_saved_position() {
    let mut playlist = vec![group(
        "News",
        vec![
            channel("b", "b", "News", 1),
            channel("a2", "a", "News", 2),
            channel("c", "c", "News", 3),
            channel("d", "d", "News", 4),
        ],
    )];
    let set = saved_set("News", &["c", "a"]);

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["c", "a2", "b", "d"]);
}

#[test]
fn channel_order_leaves_the_group_order_without_group_rules() {
    let mut playlist = vec![
        group("Sports", vec![channel("s-high", "s-high", "Sports", 1), channel("s-low", "s-low", "Sports", 10)]),
        group("News", vec![channel("n1", "n1", "News", 5)]),
    ];
    let set = saved_set("Sports", &["s-low"]);

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(group_titles(&playlist), ["Sports", "News"]);
    assert_eq!(flat_names(&playlist), ["s-low", "s-high", "n1"]);
}

#[test]
fn channel_order_leaves_the_group_order_with_group_rules() {
    let target = target_from_yaml(GROUP_ORDER_SORT);
    let mut playlist = vec![
        group("Sports", vec![channel("s-a", "s-a", "Sports", 3), channel("s-b", "s-b", "Sports", 4)]),
        group("News", vec![channel("n-a", "n-a", "News", 1), channel("n-b", "n-b", "News", 2)]),
    ];
    let set = saved_set("News", &["n-b"]);

    assert!(sort_playlist(&target, &mut playlist, None, Some(&set)));

    assert_eq!(group_titles(&playlist), ["News", "Sports"]);
    assert_eq!(flat_names(&playlist), ["n-b", "n-a", "s-a", "s-b"]);
}

#[test]
fn without_a_saved_order_the_planned_order_is_unchanged() {
    let mut playlist = news_playlist();

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, None));

    assert_eq!(flat_names(&playlist), ["b", "a", "c", "d"]);
    assert!(ChannelOrderSet::from_file(&ChannelOrderFileDto::default(), aliases()).is_none());
}

#[test]
fn episodes_follow_their_show() {
    let show = |name: &str, id: &str| {
        let mut item = channel(name, id, "Drama", 1);
        item.header.item_type = PlaylistItemType::SeriesInfo;
        item.header.xtream_cluster = XtreamCluster::Series;
        item
    };
    // The episode has the same id as show 1, but it belongs to show 2.
    let mut episode = channel("episode of 2", "1", "Drama", 1);
    episode.header.item_type = PlaylistItemType::Series;
    episode.header.xtream_cluster = XtreamCluster::Series;
    episode.header.parent_code = "2".intern();
    let mut playlist = vec![PlaylistGroup {
        id: 0,
        title: "Drama".intern(),
        xtream_cluster: XtreamCluster::Series,
        channels: vec![episode, show("show 3", "3"), show("show 2", "2"), show("show 1", "1")],
    }];
    let mut file = saved_order("Drama", &["1", "2"]);
    file.groups[0].cluster = TargetGroupCluster::Series;
    for entry in &mut file.groups[0].channels {
        entry.kind = OverrideItemKind::Series;
    }
    let set = ChannelOrderSet::from_file(&file, aliases()).expect("saved order set");

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["show 1", "episode of 2", "show 2", "show 3"]);
}

#[test]
fn duplicate_saved_entries_first_wins() {
    let mut playlist = news_playlist();
    let set = saved_set("News", &["c", "a", "c"]);

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["c", "a", "b", "d"]);
}

#[test]
fn a_twin_removed_by_the_persist_filter_frees_the_saved_rank() {
    // The persist filter drops d2 after the sort plan is built, so the Explorer counts the
    // dup key once and saves its rank; the sort must count the same list.
    let target = target_from_yaml(
        "\
name: Filtered
output:
  - type: m3u
    filename: filtered.m3u
filter:
  persist: 'Name != \"d2\"'
",
    );
    let mut playlist = vec![group(
        "News",
        vec![channel("u", "u", "News", 1), channel("d1", "dup", "News", 2), channel("d2", "dup", "News", 3)],
    )];
    let set = saved_set("News", &["dup", "u"]);

    assert!(sort_playlist(&target, &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["d1", "d2", "u"]);
}

#[test]
fn a_persist_filter_on_the_channel_number_counts_both_twins() {
    // At sort time the channels still carry the numbers from before the numbering,
    // so a persist filter on Chno counts nobody and both twins would take the rank.
    let target = target_from_yaml(
        "\
name: Numbered
output:
  - type: m3u
    filename: numbered.m3u
filter:
  persist: 'Chno > 0'
",
    );
    let mut playlist = vec![group(
        "News",
        vec![channel("u", "u", "News", 1), channel("d1", "dup", "News", 2), channel("d2", "dup", "News", 3)],
    )];
    let set = saved_set("News", &["dup", "u"]);

    assert!(sort_playlist(&target, &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["u", "d1", "d2"]);
}

#[test]
fn a_key_shared_by_two_channels_gets_no_rank() {
    let mut playlist = vec![group(
        "News",
        vec![channel("d1", "dup", "News", 1), channel("x", "x", "News", 2), channel("d2", "dup", "News", 3)],
    )];
    let set = saved_set("News", &["x", "dup"]);

    assert!(sort_playlist(&ConfigTarget::from(&ConfigTargetDto::default()), &mut playlist, None, Some(&set)));

    assert_eq!(flat_names(&playlist), ["x", "d1", "d2"]);
}

async fn finalize_news(
    playlist: Vec<PlaylistGroup>,
    locked: Option<&HashMap<shared::model::UUIDType, Arc<ItemOverride>>>,
    set: Option<&ChannelOrderSet>,
    view: PlaylistViewKind,
) -> Vec<PlaylistGroup> {
    let target = ConfigTarget::from(&ConfigTargetDto::default());
    let mut step = StepMeasure::new("test", |_, _| {});
    let mut chnos = None;
    let mut report = PluginRunReport::default();
    finalize_playlist_view(&NoPlugins, &target, playlist, &mut step, view, &mut chnos, &mut report, locked, set, &[])
        .await
        .expect("finalization succeeds")
}

#[tokio::test]
async fn manual_chno_stays_and_the_others_follow_the_saved_order() {
    let playlist = news_playlist();
    let c_uuid = playlist[0].channels[2].header.uuid;
    let locked: HashMap<_, Arc<ItemOverride>> =
        HashMap::from([(c_uuid, Arc::new(ItemOverride { chno: FieldDelta::Set(99), ..Default::default() }))]);
    let set = saved_set("News", &["c", "a"]);

    let finalized = finalize_news(playlist, Some(&locked), Some(&set), PlaylistViewKind::Base).await;

    let summary: Vec<(&str, u32)> = finalized
        .iter()
        .flat_map(|group| &group.channels)
        .map(|item| (item.header.name.as_ref(), item.header.chno))
        .collect();
    assert_eq!(summary, [("c", 99), ("a", 1), ("b", 2), ("d", 3)]);
}

#[tokio::test]
async fn the_saved_order_is_the_same_in_the_base_and_the_xtream_view() {
    let set = saved_set("News", &["c", "a"]);

    let base = finalize_news(news_playlist(), None, Some(&set), PlaylistViewKind::Base).await;
    let xtream = finalize_news(news_playlist(), None, Some(&set), PlaylistViewKind::Xtream).await;

    let summary = |groups: &[PlaylistGroup]| {
        groups
            .iter()
            .flat_map(|group| &group.channels)
            .map(|item| (item.header.name.to_string(), item.header.chno))
            .collect::<Vec<_>>()
    };
    let expected = vec![("c".to_string(), 1), ("a".to_string(), 2), ("b".to_string(), 3), ("d".to_string(), 4)];
    assert_eq!(summary(&base), expected);
    assert_eq!(summary(&xtream), expected);
}
