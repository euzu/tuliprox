use super::*;
use crate::{
    m3u_get_file_path_for_db,
    playlist_mem_cache::{ItemIndexKey, TargetItemIndex},
    xtream_get_storage_path,
};
use std::time::Duration;

/// A target with one M3U and one Xtream output, in that publication order.
fn mixed_target(name: &str, use_memory_cache: bool) -> ConfigTarget {
    target_with_options(
        name,
        vec![
            TargetOutput::M3u(M3uTargetOutput {
                filename: None,
                include_type_in_url: false,
                mask_redirect_url: false,
                filter: None,
            }),
            TargetOutput::Xtream(XtreamTargetOutput { flags: XtreamTargetFlagsSet::new(), trakt: None, filter: None }),
        ],
        use_memory_cache,
    )
}

/// Waits until a writer is queued on the target cache. The map lock is fair, so a read that queues
/// behind a waiting writer cannot be granted while this test holds it for reading: a pending read
/// means the writer finished everything before its swap and is now blocked on it.
async fn wait_until_blocked_on_the_swap(state: &PlaylistStorageState) {
    let started = std::time::Instant::now();
    loop {
        assert!(started.elapsed() < Duration::from_secs(30), "the writer never reached the cache swap");
        if tokio::time::timeout(Duration::from_millis(1), state.data.read()).await.is_err() {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// The generation is the invalidation signal of every index derived from the playlist, so it may
/// only move once the playlist a reader loads is the new one.
#[tokio::test]
async fn the_generation_moves_only_after_the_memory_cache_holds_the_new_playlist() {
    let directory = tempdir().expect("tempdir");
    let app_config = app_config_in(directory.path());
    let target = mixed_target("generation-order", true);
    let state = Arc::new(PlaylistStorageState::new());

    // Hold the cache map for reading, so the writer stops at its swap.
    let held = state.data.read().await;
    let writer = {
        let (app_config, target, state) = (Arc::clone(&app_config), target.clone(), Arc::clone(&state));
        tokio::spawn(async move {
            let mut playlist = vec![target_group(XtreamCluster::Live, 101, "new-live")];
            persist_playlist_with_mode(
                &app_config,
                &mut playlist,
                None,
                &target,
                Some(&state),
                TargetPlaylistPersistOptions::default(),
                TargetPersistenceMode::Persist,
            )
            .await
        })
    };

    wait_until_blocked_on_the_swap(&state).await;
    assert_eq!(
        state.failover_group_generation(&target.name),
        0,
        "a reader still loads the old playlist, so no index may claim the new one"
    );

    drop(held);
    let result = writer.await.expect("writer task");
    assert!(result.is_ok(), "persist failed: {result:?}");
    assert_eq!(state.failover_group_generation(&target.name), 1);
    let cache = state.data.read().await;
    let stored = cache.get(&target.name).expect("target cached");
    let live: Vec<_> = stored.xtream.as_ref().expect("xtream storage").live.iter().collect();
    assert_eq!(live.len(), 1, "the cache holds the new playlist together with the new generation");
    assert_eq!(live[0].1.name.as_ref(), "new-live");
}

/// The loader used at startup and on config changes must not install an obsolete snapshot
/// after a publisher has already installed a newer one.
#[tokio::test]
async fn cache_warmup_excludes_a_target_writer_until_its_snapshot_is_installed() {
    let directory = tempdir().unwrap();
    let app = app_config_in(directory.path());
    let state = Arc::new(PlaylistStorageState::new());
    let target = Arc::new(xtream_target("warmup", true));
    seed_memory_cached_xtream_target(&app, &state, &target).await;
    let path = crate::get_target_id_mapping_file(&get_target_storage_path(&app.config.load(), &target.name).unwrap());

    let held = state.data.read().await;
    tokio::join!(crate::playlist_cache_loader::load_target_into_memory_cache(&app, &state, &target), async {
        wait_until_blocked_on_the_swap(&state).await;
        assert!(app.file_locks.try_write_lock(&path).await.is_err(), "the loader has not installed its snapshot yet");
        drop(held);
    });
    assert!(app.file_locks.try_write_lock(&path).await.is_ok());
}

#[tokio::test]
async fn catalog_movie_metadata_waits_for_the_published_live_view() {
    use crate::{epg_repository::with_epg_storage_reader, xtream_get_epg_file_path_for_target, XtreamGuideMovies};
    use shared::model::{CatalogMovieMetadataScope, EpgChannel, EpgProgramme};
    use tuliprox_core::model::{Epg, ProxyUserCredentials};

    let directory = tempdir().unwrap();
    let app = app_config_in(directory.path());
    let state = Arc::new(PlaylistStorageState::new());
    let mut target = xtream_target("xmltv-cache-swap", true);
    let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
    options.catalog_movie_metadata = CatalogMovieMetadataScope::All;
    options.adopt_guide_id_case = true;
    options.lowercase_ids = false;
    let path = xtream_get_epg_file_path_for_target(&xtream_get_storage_path(&app.config.load(), &target.name).unwrap());
    let listing = |id: &str| {
        let mut group = target_group(XtreamCluster::Live, 101, "Cinema");
        group.channels[0].header.epg_channel_id = Some(id.intern());
        [group]
    };
    crate::persist_playlist(
        &app,
        &mut listing("Cine"),
        None,
        &target,
        Some(&state),
        TargetPlaylistPersistOptions::default(),
    )
    .await
    .unwrap();

    // Both spellings have a schedule. Only the new one belongs to the viewer's new Live listing.
    let children = ["Cine", "CINE"]
        .into_iter()
        .map(|id| {
            let mut channel = EpgChannel::new(id.intern());
            channel.programmes.push(EpgProgramme::new(100, 200, id.intern()));
            Arc::new(channel)
        })
        .collect();
    let guide = Epg { children, ..Default::default() };
    let mut live = listing("CINE");
    let swap = Arc::new(tokio::sync::Barrier::new(2));
    let writer = persist_playlist_with_mode(
        &app,
        &mut live,
        Some(&guide),
        &target,
        Some(&state),
        TargetPlaylistPersistOptions::default(),
        TargetPersistenceMode::PauseBeforeCacheReload(Arc::clone(&swap)),
    );
    let reader = async {
        swap.wait().await;
        let mut keys =
            with_epg_storage_reader(&app.file_locks, &path, |r| Ok(r.keys().collect::<Result<Vec<_>, _>>().unwrap()))
                .await
                .unwrap();
        assert_eq!(keys, ["CINE".intern(), "Cine".intern()], "both schedules are on disk before the read");
        let mut viewer = ProxyUserCredentials::default();
        viewer.output_clusters = ClusterFlags::Live;
        let read = XtreamGuideMovies::for_xmltv(&app, &state, &target, &viewer, &path, 100);
        // Start the Live read while the EPG is already new and the cache still holds Cine.
        // There is no bouquet file or disk Live scan in this memory-only fixture.
        let (view, _) = tokio::join!(biased; read, swap.wait());
        let (view, _guard) = view.unwrap();
        keys.retain(|id| view.includes_channel(id));
        assert_eq!(keys, ["CINE".intern()], "only the newly listed channel's schedule may be served");
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(writer, reader) })
        .await
        .expect("XMLTV and the cache publisher must both make progress");
    result.unwrap();
}

/// A playlist file that was written before a later step failed is a new playlist for a reader: the
/// derived item index is dropped, while the generation stays with the failover groups the run
/// discarded.
#[tokio::test]
async fn a_written_playlist_drops_the_item_index_when_a_later_step_fails() {
    let directory = tempdir().expect("tempdir");
    let app_config = app_config_in(directory.path());
    let target = mixed_target("generation-partial", false);
    // The Xtream output cannot create its storage directory, so the run fails after the M3U write.
    let xtream_path = xtream_get_storage_path(&app_config.config.load(), &target.name).expect("xtream path");
    std::fs::create_dir_all(xtream_path.parent().expect("xtream parent")).expect("storage dir");
    std::fs::write(&xtream_path, b"not a directory").expect("blocking file");

    let state = Arc::new(PlaylistStorageState::new());
    let key = ItemIndexKey { generation: 0, failover_groups: false, epoch: state.item_index_epoch(&target.name) };
    state.cache_item_index(&target.name, key, Arc::new(TargetItemIndex::new()));
    let mut playlist = vec![target_group(XtreamCluster::Live, 101, "written-live")];
    let result = persist_playlist_with_mode(
        &app_config,
        &mut playlist,
        None,
        &target,
        Some(&state),
        TargetPlaylistPersistOptions::default(),
        TargetPersistenceMode::Persist,
    )
    .await;

    assert!(result.is_err(), "the blocked Xtream output is reported");
    let target_path = get_target_storage_path(&app_config.config.load(), &target.name).expect("target path");
    assert!(m3u_get_file_path_for_db(&target_path).exists(), "the M3U playlist was written");
    assert_eq!(state.failover_group_generation(&target.name), 0, "the discarded groups keep their generation");
    assert!(state.item_index(&target.name, key).is_none(), "the index built from the old playlist is dropped");
}

/// A hide that empties one Xtream output through its cluster mask
/// publishes the empty guide with the emptied lineup, even without
/// any other empty-publication authority.
#[tokio::test]
async fn hidden_emptied_xtream_output_publishes_the_empty_guide() {
    use futures::StreamExt as _;
    use shared::model::{EpgChannel, EpgProgramme};
    use tuliprox_core::model::Epg;

    let directory = tempdir().expect("tempdir");
    let app_config = app_config_in(directory.path());
    let target = target_with_options(
        "guide-follows-lineup",
        vec![TargetOutput::Xtream(XtreamTargetOutput {
            flags: XtreamTargetFlagsSet::new(),
            trakt: None,
            filter: Some(get_filter("name = \"Admitted\"", None).unwrap()),
        })],
        false,
    );
    let state = Arc::new(PlaylistStorageState::new());
    let path = crate::xtream_get_epg_file_path_for_target(
        &xtream_get_storage_path(&app_config.config.load(), &target.name).unwrap(),
    );
    let guide_with = |id: &str| {
        let mut channel = EpgChannel::new(id.intern());
        channel.programmes.push(EpgProgramme::new(100, 200, id.intern()));
        Epg { children: vec![Arc::new(channel)], ..Default::default() }
    };

    let mut seeded = vec![target_group(XtreamCluster::Live, 101, "Admitted")];
    seeded[0].channels[0].header.epg_channel_id = Some("old-epg".intern());
    persist_playlist_with_mode(
        &app_config,
        &mut seeded,
        Some(&guide_with("old-epg")),
        &target,
        Some(&state),
        TargetPlaylistPersistOptions::default(),
        TargetPersistenceMode::Persist,
    )
    .await
    .expect("seed persist");
    let seeded_keys = crate::epg_repository::with_epg_storage_reader(&app_config.file_locks, &path, |r| {
        Ok(r.keys().collect::<Result<Vec<_>, _>>().unwrap())
    })
    .await
    .unwrap();
    assert_eq!(seeded_keys, vec!["old-epg".intern()], "the seeded guide holds the old channel");

    // The sibling survives the base playlist but the output filter
    // excludes it, so the filtered Xtream playlist is empty while
    // the base is not: only the hide mask authorizes the guide.
    let mut sibling = vec![target_group(XtreamCluster::Live, 102, "Excluded")];
    persist_playlist_with_mode(
        &app_config,
        &mut sibling,
        Some(&guide_with("new-epg")),
        &target,
        Some(&state),
        TargetPlaylistPersistOptions { hidden_emptied_output_clusters: vec![ClusterFlags::Live], ..Default::default() },
        TargetPersistenceMode::Persist,
    )
    .await
    .expect("empty persist authorized by the hide mask");

    let mut names = Vec::new();
    if let Some(mut iter) = crate::iter_raw_xtream_target_playlist(&app_config, &target, XtreamCluster::Live).await {
        while let Some(row) = iter.next().await {
            names.push(row.expect("xtream row").name.to_string());
        }
    }
    assert!(names.is_empty(), "the mask cleared the Live lineup: {names:?}");
    let keys = crate::epg_repository::with_epg_storage_reader(&app_config.file_locks, &path, |r| {
        Ok(r.keys().collect::<Result<Vec<_>, _>>().unwrap())
    })
    .await
    .unwrap();
    assert!(!keys.iter().any(|key| key.as_ref() == "old-epg"), "the guide follows the emptied lineup: {keys:?}");
}

/// A guide that holds nothing but generated channels is published by a refresh and by a whole target replacement.
#[tokio::test]
async fn a_generated_only_guide_is_published_with_the_target() {
    use tuliprox_core::model::{Epg, GeneratedChannel, GeneratedGuide, GuidePlan, GuideWindow};

    let mut generated = GeneratedGuide::default();
    assert!(generated.insert(GeneratedChannel {
        id: "tp-gen.1".intern(),
        title: None,
        icon: None,
        plan: GuidePlan::Blocks { title: "Movies".intern(), desc: None, block_hours: 12 },
        window: Arc::new(GuideWindow {
            timezone: "UTC".parse().expect("timezone"),
            days_past: 0,
            days_future: 0,
            now: 1_893_456_000,
        }),
    }));
    let epg = Epg { generated: Arc::new(generated), ..Default::default() };

    for replace_target_contents in [false, true] {
        let directory = tempdir().expect("tempdir");
        let app_config = app_config_in(directory.path());
        let target = mixed_target("generated-guide", false);
        let mut playlist = vec![target_group(XtreamCluster::Live, 101, "Event")];
        playlist[0].channels[0].header.epg_channel_id = Some("tp-gen.1".intern());

        persist_playlist_with_mode(
            &app_config,
            &mut playlist,
            Some(&epg),
            &target,
            None,
            TargetPlaylistPersistOptions { replace_target_contents, ..Default::default() },
            TargetPersistenceMode::Persist,
        )
        .await
        .expect("persist");

        let config = app_config.config.load();
        let target_path = get_target_storage_path(&config, &target.name).expect("target path");
        let xtream_path = crate::xtream_get_epg_file_path_for_target(
            &xtream_get_storage_path(&config, &target.name).expect("xtream storage"),
        );
        for path in [crate::m3u_get_epg_file_path_for_target(&target_path), xtream_path] {
            let keys = crate::epg_repository::with_epg_storage_reader(&app_config.file_locks, &path, |reader| {
                Ok(reader.keys().collect::<Result<Vec<_>, _>>().expect("keys"))
            })
            .await
            .expect("published guide");
            assert_eq!(keys, vec!["tp-gen.1".intern()], "replacement: {replace_target_contents}");
        }
    }
}
