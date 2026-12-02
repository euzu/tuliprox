use super::*;

#[tokio::test]
async fn filtered_empty_live_keeps_only_the_guides_of_entries_still_published() {
    for (mixed, favourite_only) in [(false, false), (true, false), (true, true)] {
        let (app, mut target, _dir) = persist_test_env("");
        if !mixed {
            target.output.clear();
        }
        target.output.push(TargetOutput::Xtream(XtreamTargetOutput {
            filter: favourite_only.then(|| get_filter(r#"Group = "My Favourites""#, None).unwrap()),
            ..Default::default()
        }));
        let state = Arc::new(PlaylistStorageState::new());
        let [vid, alias] = seed_live_guides(&app, &target, &state).await;
        let Some(TargetOutput::Xtream(output)) = target.output.last_mut() else { unreachable!() };
        output.filter = Some(get_filter(r#"Group = "No such group""#, None).unwrap());

        // The new input omits the favourite and would change the group's guide. Neither
        // describes the rows Xtream continues serving after the filter dropped all Live rows.
        for clear_live in [false, true] {
            let (mut playlist, mut batch) = grouped_fixture();
            playlist[0].channels[0].header.epg_channel_id = Some("new.guide".intern());
            persist_playlist_views_with_groups(
                &app,
                &mut playlist,
                None,
                None,
                &target,
                Some(&state),
                TargetPlaylistPersistOptions {
                    accepted_empty_clusters: if clear_live { ClusterFlags::Live } else { ClusterFlags::empty() },
                    ..Default::default()
                },
                &mut batch,
            )
            .await
            .unwrap();
            let data = state.failover_groups.get_or_load(&app, &state, &target).await;
            if !clear_live {
                assert_eq!(data.aliases.get(&alias), Some(&vid));
            }
            let storage = xtream_get_storage_path(&app.config.load(), &target.name).unwrap();
            let live_path = crate::xtream_get_file_path(&storage, XtreamCluster::Live);
            let mut live = BPlusTreeQuery::<u32, XtreamPlaylistItem>::try_new(&live_path).expect("read published Live");
            for (entry, was_published) in [(vid, !favourite_only), (alias, true)] {
                let retained = was_published && !clear_live;
                let row = live.query(&entry.get()).expect("query published Live");
                if retained {
                    assert_eq!(row.expect("retained Live row").epg_channel_id.as_deref(), Some("old.guide"));
                } else {
                    assert!(row.is_none(), "unpublished or cleared entry {entry} must be absent");
                }
                let guide = if let Some(group) = data.groups.get(&vid) {
                    state.failover_groups.published_xtream_live_guide(&app, &state, &target.name, group, entry).await
                } else {
                    None
                };
                assert_eq!(guide, retained.then(|| PublishedXtreamLiveGuide::Id("old.guide".intern())));
            }
        }
    }
}

#[tokio::test]
async fn publication_observer_finishes_when_preparation_fails_before_the_pause() {
    use crate::xtream_repository::target_publish::TargetEmptyPublicationHook;
    let (app, mut target, _dir) = persist_test_env("");
    target.output = vec![TargetOutput::Xtream(XtreamTargetOutput::default())];
    target.use_memory_cache = true;
    let (hook, entered) = TargetEmptyPublicationHook::channel();
    let mut candidate = [target_group(XtreamCluster::Live, 42, "new")];
    let publish = persist_playlist_with_mode(
        &app,
        &mut candidate,
        None,
        &target,
        None,
        TargetPlaylistPersistOptions { replace_target_contents: true, ..Default::default() },
        TargetPersistenceMode::PauseDuringReplacement(hook),
    );
    let (result, pause) = tokio::join!(publish, entered);
    let errors = result.unwrap_err();
    assert!(errors.iter().any(|e| e.message().contains("memory cache is unavailable")), "{errors:?}");
    assert!(pause.is_none(), "no files reached publication");
}

#[tokio::test]
async fn only_a_conflict_in_live_or_its_failover_store_invalidates_rolled_back_guides() {
    use crate::{
        storage_const::{FILE_FAILOVER_GROUPS, FILE_FAILOVER_GROUPS_CATALOG},
        xtream_repository::target_publish::TargetEmptyPublicationHook,
    };
    for internal in [None, Some(FILE_FAILOVER_GROUPS_CATALOG), Some(FILE_FAILOVER_GROUPS)] {
        let (app, mut target, dir) = persist_test_env("");
        target.output = vec![TargetOutput::Xtream(XtreamTargetOutput::default())];
        let state = Arc::new(PlaylistStorageState::new());
        let [vid, alias] = seed_live_guides(&app, &target, &state).await;
        let data = state.failover_groups.get_or_load(&app, &state, &target).await;
        let storage = target_path(&app, &target);
        target.output.push(TargetOutput::Strm(StrmTargetOutput::from(&StrmTargetOutputDto {
            directory: "strm".into(),
            flat: true,
            ..Default::default()
        })));
        let foreign = internal.map_or_else(|| dir.path().join("strm/new.strm"), |name| storage.join(name));
        let (hook, entered) = TargetEmptyPublicationHook::channel();
        let observe = async {
            let resume = entered.await?;
            // A restart in this window must not load a guide for partially installed rows.
            let retired = FailoverGroupStore::read_meta(&storage).unwrap();
            std::fs::write(&foreign, b"other writer").unwrap();
            resume.send(()).expect("writer is paused");
            Some(retired)
        };
        let mut candidate = [target_group(XtreamCluster::Live, 42, "new")];
        candidate[0].channels[0].header.url = "https://example.test/new".intern();
        let publish = persist_playlist_with_mode(
            &app,
            &mut candidate,
            None,
            &target,
            Some(&state),
            TargetPlaylistPersistOptions { replace_target_contents: true, ..Default::default() },
            TargetPersistenceMode::PauseDuringReplacement(hook),
        );
        let (result, observed) = tokio::join!(publish, observe);
        let errors = result.unwrap_err();
        assert!(observed
            .unwrap_or_else(|| panic!("publication failed before the pause: {errors:?}"))
            .xtream_group_guides
            .is_empty());
        assert!(errors.iter().any(|e| e.message().contains(foreign.to_str().unwrap())), "{errors:?}");
        assert_eq!(std::fs::read(&foreign).unwrap(), b"other writer");
        for entry in [vid, alias] {
            let row =
                crate::xtream_get_item_for_stream_id(entry.get(), &app, &state, &target, Some(XtreamCluster::Live))
                    .await
                    .unwrap();
            assert_eq!(row.epg_channel_id.as_deref(), Some("old.guide"));
            let guide = state
                .failover_groups
                .published_xtream_live_guide(&app, &state, &target.name, &data.groups[&vid], entry)
                .await;
            assert_eq!(
                guide,
                (internal != Some(FILE_FAILOVER_GROUPS)).then(|| PublishedXtreamLiveGuide::Id("old.guide".intern()))
            );
        }
    }
}
