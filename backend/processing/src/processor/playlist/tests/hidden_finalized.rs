use super::{admitted_hidden_per_view, apply_persist_filter, finalized_hidden_items, target::PlaylistViewKind};
use shared::{
    foundation::get_filter,
    model::{
        ConfigTargetDto, FieldDelta, ItemOverride, NoPlugins, PlaylistGroup, PlaylistItem, PlaylistItemHeader,
        PlaylistItemType, PluginRunReport, XtreamCluster,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::{model::ConfigTarget, utils::StepMeasure};

fn item(name: &str, group: &str, chno: u32) -> PlaylistItem {
    let mut uuid = [0u8; 32];
    for (index, byte) in name.bytes().enumerate() {
        uuid[index % 32] = byte;
    }
    PlaylistItem {
        header: PlaylistItemHeader {
            id: name.to_lowercase().intern(),
            name: name.intern(),
            title: name.intern(),
            group: group.intern(),
            chno,
            uuid: shared::model::UUIDType(uuid),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..Default::default()
        },
    }
}

fn group(title: &str, channels: Vec<PlaylistItem>) -> PlaylistGroup {
    PlaylistGroup { id: 0, title: title.intern(), xtream_cluster: XtreamCluster::Live, channels }
}

fn with_uuid(mut item: PlaylistItem, seed: u8) -> PlaylistItem {
    let mut bytes = [0u8; 32];
    bytes[31] = seed;
    item.header.uuid = shared::model::UUIDType(bytes);
    item
}

#[test]
fn hidden_candidates_are_finalised_per_view() {
    let survivor = item("Survivor", "News", 1);
    let base = vec![group("News", vec![survivor.clone()])];
    let mut xtream_survivor = survivor;
    xtream_survivor.header.chno = 2;
    let xtream = vec![group("News", vec![xtream_survivor])];
    let hidden = vec![item("Hidden", "News", 0)];

    let (base_admitted, xtream_admitted) = admitted_hidden_per_view(&hidden, &base, Some(&xtream), None, None, None);

    assert_eq!(base_admitted.len(), 1);
    assert_eq!(base_admitted[0].header.name.as_ref(), "Hidden");
    assert_eq!(base_admitted[0].header.chno, 2, "base survivors hold channel 1");
    let xtream_admitted = xtream_admitted.expect("xtream view admitted candidates");
    assert_eq!(xtream_admitted.len(), 1);
    assert_eq!(xtream_admitted[0].header.name.as_ref(), "Hidden");
    assert_eq!(xtream_admitted[0].header.chno, 1, "xtream survivors hold channel 2, so the candidate takes 1");
}

#[test]
fn hidden_finalisation_returns_the_hidden_clone_not_a_same_uuid_survivor() {
    let first = with_uuid(item("FirstSurvivor", "News", 1), 7);
    let second = with_uuid(item("SecondSurvivor", "Sports", 2), 7);
    let survivors = vec![group("News", vec![first]), group("Sports", vec![second])];
    let hidden = vec![with_uuid(item("Hidden", "News", 0), 7)];

    let finalized = finalized_hidden_items(&hidden, &survivors, None, None);

    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].header.name.as_ref(), "Hidden");
    assert_eq!(finalized[0].header.chno, 3, "survivors hold 1 and 2");
    assert_eq!(survivors[0].channels[0].header.name.as_ref(), "FirstSurvivor", "survivors stay unchanged");
    assert_eq!(survivors[1].channels[0].header.name.as_ref(), "SecondSurvivor", "survivors stay unchanged");
}

#[test]
fn hidden_finalisation_applies_plugin_and_locked_numbers() {
    let survivors = vec![group("News", vec![item("Survivor", "News", 5)])];
    let plugin_item = with_uuid(item("PluginHidden", "News", 0), 9);
    let plugin_key = (*plugin_item.header.get_uuid(), 0);
    let mut numbers = HashMap::new();
    numbers.insert(plugin_key, 42u32);

    let finalized = finalized_hidden_items(&[plugin_item], &survivors, Some(&numbers), None);
    assert_eq!(finalized.len(), 1);
    assert_eq!(finalized[0].header.chno, 42, "the plugin number wins over sequential assignment");

    let locked_item = with_uuid(item("LockedHidden", "News", 0), 11);
    let locked_override = ItemOverride { chno: FieldDelta::Set(43), ..ItemOverride::default() };
    let mut locked = HashMap::new();
    locked.insert(locked_item.header.uuid, Arc::new(locked_override));

    let finalized = finalized_hidden_items(&[locked_item], &survivors, None, Some(&locked));
    assert_eq!(finalized[0].header.chno, 43, "the locked number wins over sequential assignment");
}

#[test]
fn hidden_finalisation_regroups_a_candidate_moved_by_a_locked_override() {
    let survivors =
        vec![group("News", vec![item("SurvivorA", "News", 1)]), group("Sports", vec![item("SurvivorB", "Sports", 2)])];
    let moved = with_uuid(item("MovedHidden", "News", 0), 21);
    let stayer = item("StayerHidden", "News", 0);
    let locked_override = ItemOverride { group: FieldDelta::Set("Sports".to_string()), ..ItemOverride::default() };
    let mut locked = HashMap::new();
    locked.insert(moved.header.uuid, Arc::new(locked_override));

    let finalized = finalized_hidden_items(&[moved, stayer], &survivors, None, Some(&locked));

    let summary: Vec<(&str, &str, u32)> = finalized
        .iter()
        .map(|item| (item.header.name.as_ref(), item.header.group.as_ref(), item.header.chno))
        .collect();
    assert_eq!(
        summary,
        vec![("StayerHidden", "News", 3), ("MovedHidden", "Sports", 4)],
        "the moved candidate takes its number at the end of its locked group"
    );
}

#[test]
fn hidden_finalisation_assigns_sequential_numbers_in_group_order() {
    let survivors =
        vec![group("News", vec![item("SurvivorA", "News", 2)]), group("Sports", vec![item("SurvivorB", "Sports", 4)])];
    let hidden =
        vec![item("SportsHidden", "Sports", 0), item("NewsHidden", "News", 0), item("LooseHidden", "Other", 0)];

    let finalized = finalized_hidden_items(&hidden, &survivors, None, None);

    let summary: Vec<(&str, u32)> =
        finalized.iter().map(|item| (item.header.name.as_ref(), item.header.chno)).collect();
    assert_eq!(
        summary,
        vec![("NewsHidden", 1), ("SportsHidden", 3), ("LooseHidden", 5)],
        "numbers skip survivor numbers in union group order"
    );
}

#[tokio::test]
async fn hidden_candidates_are_numbered_against_the_view_before_the_persist_filter() {
    use super::target::finalize_playlist_view;

    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.filter.persist = Some(get_filter(r#"Group = "News""#, None).expect("persist filter parses"));
    // The persist filter removes the Sports item, which holds
    // channel 1 before the filter. Numbering against the filtered
    // view would hand channel 1 to the hidden candidate instead.
    let playlist =
        vec![group("Sports", vec![item("Removed", "Sports", 0)]), group("News", vec![item("Keeper", "News", 0)])];
    let mut step = StepMeasure::new("test", |_, _| {});
    let mut chnos = None;
    let mut report = PluginRunReport::default();
    let unfiltered = finalize_playlist_view(
        &NoPlugins,
        &target,
        playlist,
        &mut step,
        PlaylistViewKind::Base,
        &mut chnos,
        &mut report,
        None,
        None,
        &[],
    )
    .await
    .expect("finalization succeeds");

    let xtream_playlist =
        vec![group("Sports", vec![item("Removed", "Sports", 0)]), group("News", vec![item("Keeper", "News", 0)])];
    let mut xtream_step = StepMeasure::new("test", |_, _| {});
    let mut xtream_chnos = None;
    let mut xtream_report = PluginRunReport::default();
    let xtream_unfiltered = finalize_playlist_view(
        &NoPlugins,
        &target,
        xtream_playlist,
        &mut xtream_step,
        PlaylistViewKind::Xtream,
        &mut xtream_chnos,
        &mut xtream_report,
        None,
        None,
        &[],
    )
    .await
    .expect("xtream finalization succeeds");

    let hidden = vec![item("Hidden", "News", 0)];
    let (admitted, xtream_admitted) = admitted_hidden_per_view(
        &hidden,
        &unfiltered,
        Some(&xtream_unfiltered),
        target.filter.persist.as_ref(),
        chnos.as_ref(),
        None,
    );
    assert_eq!(admitted.len(), 1);
    assert_eq!(admitted[0].header.name.as_ref(), "Hidden");
    assert_eq!(admitted[0].header.chno, 3, "the hidden candidate keeps the number from the unfiltered view");
    let xtream_admitted = xtream_admitted.expect("xtream view admitted candidates");
    assert_eq!(xtream_admitted.len(), 1);
    assert_eq!(xtream_admitted[0].header.name.as_ref(), "Hidden");
    assert_eq!(
        xtream_admitted[0].header.chno, 3,
        "the xtream candidate keeps the number from the unfiltered xtream view"
    );

    let mut filtered = unfiltered;
    apply_persist_filter(&target, &mut filtered);
    let summary: Vec<(&str, u32)> = filtered
        .iter()
        .flat_map(|group| &group.channels)
        .map(|item| (item.header.name.as_ref(), item.header.chno))
        .collect();
    assert_eq!(summary, vec![("Keeper", 2)]);

    let mut xtream_filtered = xtream_unfiltered;
    apply_persist_filter(&target, &mut xtream_filtered);
    let xtream_summary: Vec<(&str, u32)> = xtream_filtered
        .iter()
        .flat_map(|group| &group.channels)
        .map(|item| (item.header.name.as_ref(), item.header.chno))
        .collect();
    assert_eq!(xtream_summary, vec![("Keeper", 2)], "the persist filter removes the xtream Sports survivor");
}

#[tokio::test]
async fn finalize_target_views_authorizes_empty_filtered_output_from_admitted_hidden() {
    use crate::processor::{
        finalize_prepared_target,
        playlist::tests::curation_effect_gate::{app_config, file_snapshot, processing_context},
        CatchupLossTracker, PreparedTarget, TargetAnalyticsInput, TargetOverrideSet,
    };
    use shared::model::{ClusterFlags, M3uTargetOutputDto, PipelineStats, TargetOutputDto};
    use tempfile::tempdir;
    use tuliprox_repository::TargetPlaylistPersistOptions;

    let directory = tempdir().expect("tempdir");
    let app_config = app_config(directory.path());
    let mut target = ConfigTarget::from(&ConfigTargetDto {
        name: "hidden-emptied-output".to_string(),
        output: vec![
            TargetOutputDto::M3u(M3uTargetOutputDto {
                filename: Some("news.m3u".to_string()),
                t_filter: Some(get_filter(r#"Group = "News""#, None).expect("news filter")),
                ..Default::default()
            }),
            TargetOutputDto::M3u(M3uTargetOutputDto {
                filename: Some("sports.m3u".to_string()),
                t_filter: Some(get_filter(r#"Group = "Sports""#, None).expect("sports filter")),
                ..Default::default()
            }),
        ],
        ..ConfigTargetDto::default()
    });
    target.filter.persist = Some(get_filter(r#"Group = "News" OR Group = "Sports""#, None).expect("persist filter"));

    // Seed both outputs so news.m3u has a channel first.
    let mut seeded = vec![
        group("News", vec![with_uuid(item("NewsItem", "News", 0), 1)]),
        group("Sports", vec![with_uuid(item("SportsItem", "Sports", 0), 2)]),
    ];
    let seeded_res = tuliprox_repository::persist_playlist_views(
        &app_config,
        &mut seeded,
        None,
        None,
        &target,
        None,
        TargetPlaylistPersistOptions::default(),
    )
    .await;
    assert!(seeded_res.is_ok(), "seed failed: {seeded_res:?}");

    // Now finalize with NewsItem hidden (so News output becomes empty while Sports survives).
    let ctx = processing_context(Arc::clone(&app_config), None);
    let prepared = PreparedTarget {
        target,
        playlist: vec![group("Sports", vec![with_uuid(item("SportsItem", "Sports", 0), 2)])],
        epg: Vec::new(),
        generated_epg: tuliprox_core::model::GeneratedGuide::default(),
        generated_epg_origins: std::collections::HashMap::default(),
        processing: PipelineStats::default(),
        accepted_empty_clusters: ClusterFlags::empty(),
        intentional_empty: false,
        hidden_eligible_items: vec![with_uuid(item("NewsItem", "News", 0), 1)],
        catchup_loss: CatchupLossTracker::new(),
        library_empty: tuliprox_repository::LibraryEmptyPublication::None,
        analytics_input: TargetAnalyticsInput::default(),
        overrides: Arc::new(TargetOverrideSet::empty(None)),
        channel_order: None,
    };

    let (result, errors, _) = finalize_prepared_target(Arc::new(ctx), prepared).await;
    assert!(result.is_ok(), "hidden item should authorize empty filtered News output: {result:?}");
    assert!(errors.is_empty());
    let news_m3u = std::fs::read_to_string(directory.path().join("news.m3u")).expect("news.m3u");
    assert_eq!(news_m3u, "#EXTM3U\n", "emptied filtered output must publish empty M3U");
    let sports_m3u = std::fs::read_to_string(directory.path().join("sports.m3u")).expect("sports.m3u");
    assert!(sports_m3u.contains("SportsItem"));
    assert!(!file_snapshot(directory.path()).is_empty());
}
