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
            for (entry, was_published) in [(vid, !favourite_only), (alias, true)] {
                let retained = was_published && !clear_live;
                let row =
                    crate::xtream_get_item_for_stream_id(entry.get(), &app, &state, &target, Some(XtreamCluster::Live))
                        .await;
                assert_eq!(row.ok().and_then(|row| row.epg_channel_id).as_deref(), retained.then_some("old.guide"));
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
        let hook = TargetEmptyPublicationHook::new();
        let observer = tokio::task::spawn_blocking({
            let (entered, resume, foreign) =
                (hook.backup_window_entered.clone(), hook.resume_publication.clone(), foreign.clone());
            move || {
                entered.wait();
                // A restart in this window must not load a guide for partially installed rows.
                let retired = FailoverGroupStore::read_meta(&storage);
                let conflict = std::fs::write(foreign, b"other writer");
                resume.wait();
                conflict.unwrap();
                retired.unwrap()
            }
        });
        let mut candidate = [target_group(XtreamCluster::Live, 42, "new")];
        candidate[0].channels[0].header.url = "https://example.test/new".intern();
        let errors = persist_playlist_with_mode(
            &app,
            &mut candidate,
            None,
            &target,
            Some(&state),
            TargetPlaylistPersistOptions { replace_target_contents: true, ..Default::default() },
            TargetPersistenceMode::PauseDuringReplacement(hook),
        )
        .await
        .unwrap_err();
        assert!(observer.await.unwrap().xtream_group_guides.is_empty());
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
