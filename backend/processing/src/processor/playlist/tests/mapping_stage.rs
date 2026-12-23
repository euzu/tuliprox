use super::*;
use arc_swap::{ArcSwap, ArcSwapOption};
use shared::model::{ConfigPaths, EpgOutputOptions, EpgSmartMatchConfigDto};
use std::sync::Arc;
use tempfile::tempdir;
use tokio::runtime::Runtime;
use tuliprox_core::{
    model::{
        EpgConfig, EpgSmartMatchConfig, IcsEpgSourceConfig, MediaToolCapabilities, PersistedEpgSource,
        PersistedEpgSourceKind, SourcesConfig,
    },
    utils::FileLockManager,
};

pub(super) fn build_rhai_mapping(id: &str, stage: MappingStage, script: &str) -> CompiledMapping {
    CompiledMapping {
        id: id.to_string(),
        match_as_ascii: false,
        stage,
        rules: vec![CompiledMappingRule {
            name: None,
            filter: get_filter(r#"name ~ ".*""#, None).expect("filter parses"),
            program: MappingProgram::Rhai(
                tuliprox_core::scripting::MappingScript::compile(script).expect("script compiles"),
            ),
        }],
        counters: vec![],
        templates: None,
    }
}

pub(super) fn build_mapping(id: &str, stage: MappingStage, script: &str) -> CompiledMapping {
    CompiledMapping {
        id: id.to_string(),
        match_as_ascii: false,
        stage,
        rules: vec![CompiledMappingRule {
            name: None,
            filter: get_filter(r#"name ~ ".*""#, None).expect("filter parses"),
            program: MappingProgram::Dsl(MapperScript::parse(script, None).expect("script parses")),
        }],
        counters: vec![],
        templates: None,
    }
}

pub(super) fn build_target(mappings: Vec<CompiledMapping>, remove_duplicates: bool) -> ConfigTarget {
    let dto = ConfigTargetDto {
        options: if remove_duplicates {
            Some(ConfigTargetOptions { remove_duplicates, ..Default::default() })
        } else {
            None
        },
        ..Default::default()
    };
    let mut target = ConfigTarget::from(&dto);
    target.mapping = Arc::new(ArcSwapOption::from(Some(Arc::new(CompiledTargetMappings::new(
        mappings.into_iter().map(Arc::new).collect(),
    )))));
    target
}

/// Pinned to `NoopSink` rather than staying generic: these tests
/// exercise the pipeline, not the bus, and an inferred sink type
/// would just make every call site name one.
fn processing_context() -> PlaylistProcessingContext<shared::model::NoopSink> {
    let paths = ConfigPaths {
        home_path: String::new(),
        config_path: String::new(),
        storage_path: String::new(),
        config_file_path: String::new(),
        sources_file_path: String::new(),
        mapping_file_path: None,
        mapping_files_used: None,
        template_file_path: None,
        template_files_used: None,
        failover_file_path: None,
        api_proxy_file_path: String::new(),
        custom_stream_response_path: None,
    };
    let config = AppConfig {
        config: Arc::new(ArcSwap::from_pointee(Config::default())),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(FileLockManager::default()),
        paths: Arc::new(ArcSwap::from_pointee(paths)),
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(MediaToolCapabilities::new()),
        failover: Arc::default(),
    };
    PlaylistProcessingContext {
        client: reqwest::Client::new(),
        http_clients: None,
        run_id: "m3u-alias-test-run".into(),
        execution_order: PlaylistUpdateRunOrder::from(1),
        config: Arc::new(config),
        user_targets: Arc::new(ProcessTargets {
            enabled: false,
            inputs: Vec::new(),
            targets: Vec::new(),
            target_names: Vec::new(),
        }),
        events: shared::model::NoopSink,
        playlist_state: None,
        disabled_headers: None,
        processed_inputs: Arc::default(),
        input_completions: Arc::new(Mutex::new(HashMap::new())),
        epg_downloads: Arc::default(),
        provider_manager: None,
        metadata_manager: None,
        pre_processed_inputs: None,
        epg_refresh: None,
        input_refresh: None,
        library_update_mode: LibraryUpdateMode::ExistingCatalog,
        stalker_refresh_mode: StalkerRefreshMode::Complete,
        partial_refresh: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        had_quality_rejections: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        replace_target_contents: false,
        publication_deadline: None,
        maintenance: None,
        plugins: shared::model::NoPlugins,
        override_status: None,
        imdb: crate::imdb::ImdbRatingRuntime::default(),
    }
}

#[tokio::test]
async fn m3u_alias_playlist_is_downloaded_and_indexed_separately() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let primary_playlist_path = temp.path().join("primary.m3u");
    let alias_playlist_path = temp.path().join("backup.m3u");
    tokio::fs::write(
            &primary_playlist_path,
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"323\",Channel\nhttp://stream.example:4000/323/mono.m3u8?token=primary-stream-token\n",
        )
        .await
        .expect("primary fixture should be written");
    tokio::fs::write(
            &alias_playlist_path,
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"323\",Channel\nhttp://stream.example:4000/323/mono.m3u8?token=backup-stream-token\n",
        )
        .await
        .expect("alias fixture should be written");

    let ctx = processing_context();
    let config =
        Config { storage_dir: temp.path().join("storage").to_string_lossy().into_owned(), ..Config::default() };
    ctx.config.config.store(Arc::new(config));
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "primary-account".intern(),
        input_type: InputType::M3u,
        url: primary_playlist_path.to_string_lossy().into_owned(),
        enabled: true,
        aliases: Some(vec![ConfigInputAlias {
            id: 2,
            name: "backup-account".intern(),
            url: alias_playlist_path.to_string_lossy().into_owned(),
            username: None,
            password: None,
            priority: 1,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }]),
        ..ConfigInput::default()
    });

    let InputDownloadResult {
        errors, source: mut primary_playlist, storage_error, partial, quality_rejections, ..
    } = download_input(&ctx, &input, false).await;

    assert!(errors.is_empty(), "unexpected download errors: {errors:?}");
    assert!(storage_error.is_none(), "unexpected primary storage error: {storage_error:?}");
    assert!(!partial);
    assert_eq!(quality_rejections.len(), 0);
    assert!(!primary_playlist.is_empty());
    let alias_url = tuliprox_repository::load_input_m3u_stream_url(
        &ctx.config,
        &"backup-account".intern(),
        "http://stream.example:4000/323/mono.m3u8?token=primary-stream-token",
    )
    .await
    .expect("alias URL lookup should succeed");
    assert_eq!(alias_url.as_deref(), Some("http://stream.example:4000/323/mono.m3u8?token=backup-stream-token"));
}

#[tokio::test]
async fn an_input_that_failed_in_this_run_is_not_fetched_again() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let playlist_path = temp.path().join("late.m3u");
    let ctx = processing_context();
    let config =
        Config { storage_dir: temp.path().join("storage").to_string_lossy().into_owned(), ..Config::default() };
    ctx.config.config.store(Arc::new(config));
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "shared-account".intern(),
        input_type: InputType::M3u,
        url: playlist_path.to_string_lossy().into_owned(),
        enabled: true,
        ..ConfigInput::default()
    });

    let mut first = download_input(&ctx, &input, false).await;
    assert!(!first.errors.is_empty(), "a missing playlist should fail");
    assert!(first.source.is_empty());

    // The provider recovers before the next source of the same run asks for the input.
    tokio::fs::write(&playlist_path, "#EXTM3U\n#EXTINF:-1,Channel\nhttp://stream.example/1.ts\n")
        .await
        .expect("playlist fixture should be written");

    let mut second = download_input(&ctx, &input, false).await;
    assert!(second.source.is_empty(), "the failed input must not be fetched again in this run");
    assert_eq!(
        second.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        first.errors.iter().take(1).map(ToString::to_string).collect::<Vec<_>>(),
        "a later source sees the first failure"
    );
    assert!(!ctx.is_input_downloaded("shared-account").await);
}

#[tokio::test]
async fn failed_m3u_alias_is_fetched_once_per_run_and_again_in_the_next_run() {
    let temp = tempfile::tempdir().expect("temp dir should be created");
    let primary_playlist_path = temp.path().join("main.m3u");
    let alias_playlist_path = temp.path().join("retry.m3u");
    tokio::fs::write(
            &primary_playlist_path,
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"323\",Channel\nhttp://stream.example:4000/323/mono.m3u8?token=main-stream-token\n",
        )
        .await
        .expect("primary fixture should be written");

    let ctx = processing_context();
    let config =
        Config { storage_dir: temp.path().join("storage").to_string_lossy().into_owned(), ..Config::default() };
    ctx.config.config.store(Arc::new(config));
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "main-account".intern(),
        input_type: InputType::M3u,
        url: primary_playlist_path.to_string_lossy().into_owned(),
        enabled: true,
        aliases: Some(vec![ConfigInputAlias {
            id: 2,
            name: "retry-account".intern(),
            url: alias_playlist_path.to_string_lossy().into_owned(),
            username: None,
            password: None,
            priority: 1,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }]),
        ..ConfigInput::default()
    });

    let InputDownloadResult {
        errors: first_errors,
        source: mut first_playlist,
        storage_error: first_storage_error,
        partial: first_partial,
        quality_rejections: first_quality_rejections,
        ..
    } = download_input(&ctx, &input, false).await;

    assert!(!first_errors.is_empty(), "missing alias should report an error");
    assert!(first_storage_error.is_none(), "primary storage should succeed: {first_storage_error:?}");
    assert!(!first_partial);
    assert_eq!(first_quality_rejections.len(), 0);
    assert!(!first_playlist.is_empty());
    assert!(ctx.is_input_downloaded("main-account").await);
    assert!(!ctx.is_input_downloaded("retry-account").await);

    tokio::fs::write(
            &alias_playlist_path,
            "#EXTM3U\n#EXTINF:-1 tvg-id=\"323\",Channel\nhttp://stream.example:4000/323/mono.m3u8?token=retry-stream-token\n",
        )
        .await
        .expect("alias fixture should be written");

    // A later source of the same run gets the alias failure without a new fetch.
    let same_run = download_input(&ctx, &input, false).await;
    assert_eq!(
        same_run.errors.iter().map(ToString::to_string).collect::<Vec<_>>(),
        first_errors.iter().take(1).map(ToString::to_string).collect::<Vec<_>>()
    );
    assert!(!ctx.is_input_downloaded("retry-account").await);

    // The next run fetches the alias again.
    let ctx = PlaylistProcessingContext { processed_inputs: Arc::default(), ..ctx.clone() };
    let InputDownloadResult {
        errors: second_errors,
        source: mut second_playlist,
        storage_error: second_storage_error,
        partial: second_partial,
        quality_rejections: second_quality_rejections,
        ..
    } = download_input(&ctx, &input, false).await;

    assert!(second_errors.is_empty(), "unexpected retry errors: {second_errors:?}");
    assert!(second_storage_error.is_none(), "primary storage should remain readable: {second_storage_error:?}");
    assert!(!second_partial);
    assert_eq!(second_quality_rejections.len(), 0);
    assert!(!second_playlist.is_empty());
    assert!(ctx.is_input_downloaded("retry-account").await);
    let alias_url = tuliprox_repository::load_input_m3u_stream_url(
        &ctx.config,
        &"retry-account".intern(),
        "http://stream.example:4000/323/mono.m3u8?token=main-stream-token",
    )
    .await
    .expect("retried alias URL lookup should succeed");
    assert_eq!(alias_url.as_deref(), Some("http://stream.example:4000/323/mono.m3u8?token=retry-stream-token"));
}

#[test]
fn persist_filter_runs_after_after_epg_mapping() {
    let runtime = Runtime::new().expect("runtime");
    runtime.block_on(async {
        let mut input = ConfigInput::from(ConfigInputDto::default());
        input.name = "input".intern();
        let groups = vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![PlaylistItem {
                header: PlaylistItemHeader {
                    name: "Before".intern(),
                    group: "Live".intern(),
                    xtream_cluster: XtreamCluster::Live,
                    item_type: PlaylistItemType::Live,
                    ..Default::default()
                },
            }],
            xtream_cluster: XtreamCluster::Live,
        }];
        let mut playlist = FetchedPlaylist {
            input: &input,
            source: MemoryPlaylistSource::new(groups).into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        };
        let rename = build_mapping("rename", MappingStage::AfterEpg, r#"@Name = "After""#);
        let mut target = build_target(vec![rename], false);
        target.filter.persist = Some(get_filter(r#"Name = "After""#, None).expect("filter parses"));
        let mut stats =
            HashMap::from([(Arc::clone(&input.name), create_input_stat(1, 1, 0, input.input_type, &input.name, 0))]);
        let mut errors = Vec::new();

        let mut prepared = prepare_playlist_for_target(
            &processing_context(),
            std::slice::from_mut(&mut playlist),
            &target,
            &mut stats,
            &mut errors,
            ClusterFlags::empty(),
            false,
            &HashMap::new(),
            &Arc::default(),
            &Arc::default(),
        )
        .await
        .expect("target preparation");

        assert!(errors.is_empty());
        apply_persist_filter(&target, &mut prepared.playlist);
        let item = &prepared.playlist[0].channels[0];
        assert_eq!(item.header.name.as_ref(), "After");
    });
}

fn make_channel(name: &str) -> PlaylistItem {
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            group: "Originals".intern(),
            xtream_cluster: XtreamCluster::Live,
            item_type: PlaylistItemType::Live,
            ..Default::default()
        },
    };
    item.header.freeze_input_stream_id();
    item
}

fn memory_source(channels: Vec<PlaylistItem>) -> PlaylistSource {
    MemoryPlaylistSource::new(vec![PlaylistGroup {
        id: 1,
        title: "Live".intern(),
        channels,
        xtream_cluster: XtreamCluster::Live,
    }])
    .into_source()
}

fn channel_count(source: &mut PlaylistSource) -> usize { source.take_groups().iter().map(|g| g.channels.len()).sum() }

#[test]
fn map_playlist_applies_only_the_requested_stage() {
    let processing = build_mapping("processing", MappingStage::Processing, r#"@name = concat(@Name, "-P")"#);
    let after_epg = build_mapping("after_epg", MappingStage::AfterEpg, r#"@name = concat(@Name, "-E")"#);
    let target = build_target(vec![processing, after_epg], false);

    let mut source = memory_source(vec![make_channel("Alpha")]);
    let (groups, _) = execute_pipeline_on_groups(source.take_groups(), &target, &[TransformStage::Map], None);
    assert_eq!(groups[0].channels[0].header.name.as_ref(), "Alpha-P");

    let mut source = MemoryPlaylistSource::new(groups).into_source();
    let groups = map_playlist_at_stage(&mut source, &target, MappingStage::AfterEpg, None)
        .expect("after_epg mapping should run");
    assert_eq!(groups[0].channels[0].header.name.as_ref(), "Alpha-P-E");
}

#[test]
fn map_playlist_at_stage_returns_none_without_consuming_source_when_no_match() {
    let target = build_target(Vec::new(), false);
    let mut source = memory_source(vec![make_channel("Alpha")]);

    let result = map_playlist_at_stage(&mut source, &target, MappingStage::AfterEpg, None);
    assert!(result.is_none(), "no matching stage must return None");
    assert_eq!(channel_count(&mut source), 1, "source must remain intact");
}

#[test]
fn prepare_target_applies_after_epg_mapping_before_sampling_stats() {
    let runtime = Runtime::new().expect("runtime");
    runtime.block_on(async {
                let dir = tempdir().expect("tempdir");
                let ics_path = dir.path().join("bbc.ics");
                std::fs::write(
                    &ics_path,
                    "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:News\nDTSTART:20260306T120000Z\nDTEND:20260306T130000Z\nEND:VEVENT\nEND:VCALENDAR",
                )
                .expect("write ics");

                let mut smart_dto = EpgSmartMatchConfigDto {
                    enabled: true,
                    fuzzy_matching: false,
                    ..EpgSmartMatchConfigDto::default()
                };
                smart_dto.prepare().expect("smart config");
                let mut input = ConfigInput::from(ConfigInputDto::default());
                input.name = "input".intern();
                input.epg = Some(EpgConfig { configured_sources: None,
                    sources: vec![],
                    smart_match: Some(EpgSmartMatchConfig::from(smart_dto)),
                });

                let channels = vec![live_item_for_epg("BBC One")];
                let groups = vec![PlaylistGroup {
                    id: 1,
                    title: "Live".intern(),
                    channels,
                    xtream_cluster: XtreamCluster::Live,
                }];
                let tv_guide = TVGuide::new(vec![PersistedEpgSource {
                    file_path: ics_path,
                    priority: 0,
                    logo_override: false,
                    kind: PersistedEpgSourceKind::Ics {
                        channel_id: "bbc.one".intern(),
                        channel_title: Some("BBC One".intern()),
                        match_names: vec!["BBC One".intern()],
                        config: Box::new(IcsEpgSourceConfig::default()),
                    },
                    source_idx: 0,
                }]);

                let mut playlist = FetchedPlaylist {
                    input: &input,
                    source: MemoryPlaylistSource::new(groups).into_source(),
                    epg: Some(tv_guide),
                    managed_epg: crate::fetched_playlist::ManagedEpg::default(),
                };

                let rename_from_epg = build_mapping(
                    "rename",
                    MappingStage::AfterEpg,
                    r#"epg = @epg_channel_id ~ "(.+)"
match {
  epg => @Name = epg.1
}"#,
                );
                let add_virtual = build_mapping("virtual", MappingStage::AfterEpg, r#"add_favourite("Echo")"#);
                let target = build_target(vec![rename_from_epg, add_virtual], false);
                let mut stats = HashMap::from([(
                    Arc::clone(&input.name),
                    create_input_stat(1, 1, 0, input.input_type, &input.name, 0),
                )]);
                let mut errors = Vec::new();
                let prepared = prepare_playlist_for_target(
                    &processing_context(),
                    std::slice::from_mut(&mut playlist),
                    &target,
                    &mut stats,
                    &mut errors,
                    ClusterFlags::empty(),
                    false,
                    &HashMap::new(),
                    &Arc::default(),
                    &Arc::default(),
                )
                .await
                .expect("target preparation");

                assert!(errors.is_empty());
                assert_eq!(prepared.playlist.iter().map(|group| group.channels.len()).sum::<usize>(), 2);
                let channel = prepared
                    .playlist
                    .iter()
                    .flat_map(|group| &group.channels)
                    .find(|channel| channel.header.group.as_ref() != "Echo")
                    .expect("original channel");
                assert_eq!(channel.header.epg_channel_id.as_deref(), Some("bbc.one"));
                assert_eq!(
                    channel.header.name.as_ref(),
                    "bbc.one",
                    "after_epg mapper must consume the EPG-enriched field"
                );
                let processed_stats = &stats[&input.name].processed_stats;
                assert_eq!(processed_stats.group_count, 2);
                assert_eq!(processed_stats.channel_count, 2);
            });
}

#[test]
fn clear_invalid_epg_ids_clears_ids_invalidated_by_after_epg_mapping() {
    let runtime = Runtime::new().expect("runtime");
    runtime.block_on(async {
                let dir = tempdir().expect("tempdir");
                let ics_path = dir.path().join("bbc.ics");
                std::fs::write(
                    &ics_path,
                    "BEGIN:VCALENDAR\nBEGIN:VEVENT\nSUMMARY:News\nDTSTART:20260306T120000Z\nDTEND:20260306T130000Z\nEND:VEVENT\nEND:VCALENDAR",
                )
                .expect("write ics");

                let mut input = ConfigInput::from(ConfigInputDto::default());
                input.name = "input".intern();
                input.epg = Some(EpgConfig { configured_sources: None, sources: vec![], smart_match: None });
                let groups = vec![PlaylistGroup {
                    id: 1,
                    title: "Live".intern(),
                    channels: vec![PlaylistItem {
                        header: PlaylistItemHeader {
                            name: "BBC One".intern(),
                            epg_channel_id: Some("bbc.one".intern()),
                            group: "Live".intern(),
                            xtream_cluster: XtreamCluster::Live,
                            item_type: PlaylistItemType::Live,
                            ..Default::default()
                        },
                    }],
                    xtream_cluster: XtreamCluster::Live,
                }];
                let tv_guide = TVGuide::new(vec![PersistedEpgSource {
                    file_path: ics_path,
                    priority: 0,
                    logo_override: false,
                    kind: PersistedEpgSourceKind::Ics {
                        channel_id: "bbc.one".intern(),
                        channel_title: Some("BBC One".intern()),
                        match_names: vec![],
                        config: Box::new(IcsEpgSourceConfig::default()),
                    },
                    source_idx: 0,
                }]);
                let mut playlist = FetchedPlaylist {
                    input: &input,
                    source: MemoryPlaylistSource::new(groups).into_source(),
                    epg: Some(tv_guide),
                    managed_epg: crate::fetched_playlist::ManagedEpg::default(),
                };

                let rewrite_epg =
                    build_mapping("rewrite", MappingStage::AfterEpg, r#"@epg_channel_id = "missing.epg""#);
                let add_virtual = build_mapping("virtual", MappingStage::AfterEpg, r#"add_favourite("Echo")"#);
                let mut target = build_target(vec![rewrite_epg, add_virtual], false);
                target.options = Some(ConfigTargetOptions {
                    epg_output: EpgOutputOptions { clear_invalid_ids: true, ..EpgOutputOptions::default() },
                    ..Default::default()
                });
                let mut stats = HashMap::from([(
                    Arc::clone(&input.name),
                    create_input_stat(1, 1, 0, input.input_type, &input.name, 0),
                )]);
                let mut errors = Vec::new();

                let prepared = prepare_playlist_for_target(
                    &processing_context(),
                    std::slice::from_mut(&mut playlist),
                    &target,
                    &mut stats,
                    &mut errors,
                    ClusterFlags::empty(),
                    false,
                    &HashMap::new(),
                    &Arc::default(),
                    &Arc::default(),
                )
                .await
                .expect("target preparation");

                assert!(errors.is_empty());
                assert!(!prepared.playlist.is_empty());
                assert!(prepared
                    .playlist
                    .iter()
                    .flat_map(|group| &group.channels)
                    .all(|channel| channel.header.epg_channel_id.is_none()));
                assert_eq!(stats[&input.name].processed_stats.channel_count, 2);
            });
}

fn live_item_for_epg(name: &str) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            group: "Live".intern(),
            xtream_cluster: XtreamCluster::Live,
            item_type: PlaylistItemType::Live,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn after_epg_hook_runs_on_source_already_deduplicated_by_processing_pipe() {
    let processing = build_mapping("processing", MappingStage::Processing, r#"@group = "PROCESSED""#);
    let after_epg = build_mapping("after_epg", MappingStage::AfterEpg, r#"add_favourite("Echo")"#);
    let target = build_target(vec![processing, after_epg], true);

    let input = ConfigInput::default();
    let channel = make_channel("Alpha");
    let mut fetched = FetchedPlaylist {
        input: &input,
        source: memory_source(vec![channel.clone(), channel]),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    };
    let mut duplicates = HashSet::new();
    let (mut processed, _outcome) = execute_pipe(
        &target,
        &get_processing_pipe(&target),
        &mut fetched,
        &mut duplicates,
        false,
        None,
        &NoPlugins,
        None,
    )
    .await
    .expect("processing pipe must run");
    assert_eq!(processed.get_channel_count(), 1, "processing pipe must remove the duplicate");

    let groups = map_playlist_at_stage(&mut processed.source, &target, MappingStage::AfterEpg, None)
        .expect("after_epg hook must run");

    assert_eq!(groups.len(), 2);
    assert_eq!(groups[0].title.as_ref(), "PROCESSED");
    assert_eq!(groups[0].channels.len(), 1);
    assert_eq!(groups[1].title.as_ref(), "Echo");
    assert_eq!(groups[1].channels.len(), 1);
}

#[test]
fn prepare_target_deduplicates_virtual_items_created_by_after_epg_mappings() {
    let runtime = Runtime::new().expect("runtime");
    runtime.block_on(async {
        let first = build_mapping("first", MappingStage::AfterEpg, r#"add_favourite("Echo")"#);
        let second = build_mapping("second", MappingStage::AfterEpg, r#"add_favourite("Echo")"#);
        let target = build_target(vec![first, second], true);
        let input = ConfigInput { name: "input".intern(), ..Default::default() };
        let mut playlist = FetchedPlaylist {
            input: &input,
            source: memory_source(vec![make_channel("Alpha")]),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        };
        let mut stats =
            HashMap::from([(Arc::clone(&input.name), create_input_stat(1, 1, 0, input.input_type, &input.name, 0))]);
        let mut errors = Vec::new();

        let prepared = prepare_playlist_for_target(
            &processing_context(),
            std::slice::from_mut(&mut playlist),
            &target,
            &mut stats,
            &mut errors,
            ClusterFlags::empty(),
            false,
            &HashMap::new(),
            &Arc::default(),
            &Arc::default(),
        )
        .await
        .expect("target preparation");

        assert!(errors.is_empty());
        assert_eq!(prepared.playlist.iter().map(|group| group.channels.len()).sum::<usize>(), 3);
        assert_eq!(stats[&input.name].processed_stats.channel_count, 3);
    });
}

mod rhai_mapping {
    use super::*;
    use shared::model::{PatternTemplate, PlaylistItemHeader, TemplateValue};
    use tuliprox_core::scripting::MappingScript;

    fn rhai_mapping(script: &str, templates: Option<Vec<PatternTemplate>>) -> CompiledMapping {
        CompiledMapping {
            id: "rhai".to_string(),
            match_as_ascii: false,
            stage: MappingStage::Processing,
            rules: vec![CompiledMappingRule {
                name: Some("rhai rule".to_string()),
                filter: get_filter(r#"name ~ ".*""#, None).expect("filter parses"),
                program: MappingProgram::Rhai(MappingScript::compile(script).expect("script compiles")),
            }],
            counters: vec![],
            templates: templates.map(Arc::from),
        }
    }

    fn channel(name: &str) -> PlaylistItem {
        PlaylistItem { header: PlaylistItemHeader { name: name.intern(), ..Default::default() } }
    }

    #[test]
    fn rhai_rule_mutates_the_item_through_the_pipeline() {
        let mapping = rhai_mapping(r#"item.group = "Rhai"; item.chno = 12;"#, None);

        let outcome = map_channel(channel("Channel"), &mapping);
        let mapped = outcome.channel.expect("channel survives mapping");

        assert_eq!(outcome.matched_rules, 1);
        assert_eq!(mapped.header.group.as_ref(), "Rhai");
        assert_eq!(mapped.header.chno, 12);
        assert_eq!(outcome.changed_fields.len(), 2);
        assert!(outcome.diagnostics.is_empty(), "{:?}", outcome.diagnostics);
    }

    #[test]
    fn rhai_rule_sees_the_mapping_templates() {
        let templates = vec![PatternTemplate {
            name: "quality".to_string(),
            value: TemplateValue::Single("UHD".to_string()),
            placeholder: "!quality!".to_string(),
        }];
        let mapping = rhai_mapping(r#"item.group = ctx.template("quality");"#, Some(templates));

        let outcome = map_channel(channel("Channel"), &mapping);
        let mapped = outcome.channel.expect("channel survives mapping");

        assert_eq!(mapped.header.group.as_ref(), "UHD");
    }

    #[test]
    fn rhai_rule_emits_favourite_aliases_as_virtual_items() {
        let mapping = rhai_mapping(r#"ctx.favourite(item, "Favourites");"#, None);

        let outcome = map_channel(channel("Channel"), &mapping);

        assert!(outcome.channel.is_some(), "the original channel must stay in the playlist");
        assert_eq!(outcome.virtual_items.len(), 1);
        assert_eq!(outcome.virtual_items[0].header.group.as_ref(), "Favourites");
    }

    #[test]
    fn a_script_that_discards_its_item_reports_a_diagnostic_and_drops_the_channel() {
        let mapping = rhai_mapping("item = 1;", None);

        let outcome = map_channel(channel("Channel"), &mapping);

        assert!(outcome.channel.is_none(), "a lost item must not reappear unmodified");
        assert_eq!(outcome.diagnostics.len(), 1);
        assert!(outcome.diagnostics[0].contains("channel 'Channel'"), "{:?}", outcome.diagnostics);
        assert!(outcome.diagnostics[0].contains("replaced the reserved variable 'item'"), "{:?}", outcome.diagnostics);
    }

    #[test]
    fn a_script_that_discards_its_item_keeps_the_favourites_it_created() {
        let mapping = rhai_mapping(r#"ctx.favourite(item, "Favourites"); item = 1;"#, None);

        let outcome = map_channel(channel("Channel"), &mapping);

        assert!(outcome.channel.is_none(), "a lost item must not reappear unmodified");
        assert_eq!(outcome.virtual_items.len(), 1);
        assert_eq!(outcome.virtual_items[0].header.group.as_ref(), "Favourites");
    }

    #[test]
    fn a_failing_statement_reports_a_diagnostic_and_keeps_the_channel() {
        let mapping = rhai_mapping(r#"item["nope"] = "x";"#, None);

        let outcome = map_channel(channel("Channel"), &mapping);

        assert!(outcome.channel.is_some(), "the item must survive a failed assignment");
        assert_eq!(outcome.diagnostics.len(), 1);
        assert!(outcome.diagnostics[0].contains("rule 'rhai rule'"), "{:?}", outcome.diagnostics);
    }
}
