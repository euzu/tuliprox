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
