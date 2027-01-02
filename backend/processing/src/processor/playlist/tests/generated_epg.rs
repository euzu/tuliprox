use super::*;
use crate::{
    parser::xmltv::TVGuide,
    processor::generated_epg::{
        attach_generated_epg, capture_generated_epg_for_slice, estimate_plan_programmes,
        retain_generated_epg_referenced_by_groups, TargetGeneratedEpg,
    },
};
use arc_swap::{ArcSwap, ArcSwapOption};
use chrono::NaiveDate;
use shared::{
    defaults::MAX_GENERATED_PROGRAMMES,
    foundation::get_filter,
    model::{
        ChannelNameStrategyDto, ConfigFavouritesDto, ConfigInputDto, ConfigPaths, ConfigTargetDto, ConfigTargetOptions,
        EpgChannel, EpgConfigDto, EpgProgramme, EpgSourceDto, EpgSourceTypeDto, EpgStrategyDto, FieldDelta,
        GapFillStrategyDto, GeneratedEpgSourceDto, InputType, ItemOverride, LiveStreamProperties, M3uTargetOutputDto,
        MappingStage, NamePatternStrategyDto, NamedEpgSourceDto, NoopSink, PlaylistGroup, PlaylistItem,
        PlaylistItemHeader, PlaylistItemType, Prepare, SourcesConfigDto, StreamProperties, StrmTargetOutputDto,
        TargetOutputDto, XtreamCluster,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tempfile::tempdir;
use tuliprox_core::{
    model::{
        generated_guide_id, AppConfig, Config, ConfigFavourites, ConfigInput, ConfigTarget, Epg, EpgConfig, EpgSource,
        GuidePlan, MediaToolCapabilities, PersistedEpgSource, PersistedEpgSourceKind, SourcesConfig,
    },
    utils::FileLockManager,
};
use tuliprox_repository::{load_target_analytics, MemoryPlaylistSource};

fn fixed_now() -> i64 {
    NaiveDate::from_ymd_opt(2026, 6, 15)
        .expect("valid date")
        .and_hms_opt(12, 0, 0)
        .expect("valid time")
        .and_utc()
        .timestamp()
}

fn compile_generated_source(name: &str, priority: i16, dto: GeneratedEpgSourceDto) -> EpgSource {
    let mut sources_dto = SourcesConfigDto {
        epg_sources: Some(vec![NamedEpgSourceDto {
            name: name.to_string(),
            source_type: EpgSourceTypeDto::Generated,
            generated: Some(dto),
            ..Default::default()
        }]),
        inputs: vec![ConfigInputDto {
            name: "tmp".intern(),
            input_type: InputType::M3u,
            url: "http://example.invalid/playlist.m3u".to_string(),
            epg: Some(EpgConfigDto {
                sources: Some(vec![EpgSourceDto { source: Some(name.to_string()), priority, ..Default::default() }]),
                ..Default::default()
            }),
            ..Default::default()
        }],
        ..Default::default()
    };
    let uncompiled = sources_dto.epg_sources.clone().unwrap_or_default();
    sources_dto.inputs[0].prepare_epg(true, &uncompiled).expect("prepare input epg");
    sources_dto.prepare(true, None, None).expect("valid generated source");
    let config_input = ConfigInput::from(&sources_dto.inputs[0]);
    config_input.epg.expect("epg config").sources.into_iter().next().expect("compiled source")
}

fn epg_config(sources: Vec<EpgSource>) -> EpgConfig {
    EpgConfig { configured_sources: None, sources, smart_match: None }
}

fn channel_name_strategy(pattern: Option<&str>, title: &str, block_hours: u8) -> EpgStrategyDto {
    EpgStrategyDto::ChannelName(ChannelNameStrategyDto {
        pattern: pattern.map(ToString::to_string),
        title: Some(title.to_string()),
        block_hours,
        ..Default::default()
    })
}

fn name_pattern_strategy(pattern: &str) -> EpgStrategyDto {
    EpgStrategyDto::NamePattern(Box::new(NamePatternStrategyDto {
        pattern: pattern.to_string(),
        duration_minutes: 120,
        title: Some("{title}".to_string()),
        ..Default::default()
    }))
}

fn gap_fill_strategy(title: &str) -> EpgStrategyDto {
    EpgStrategyDto::GapFill(GapFillStrategyDto { title: title.to_string(), ..Default::default() })
}

fn live_item(input_name: &str, id: &str, name: &str, group: &str, epg_id: Option<&str>, url: &str) -> PlaylistItem {
    let mut header = PlaylistItemHeader {
        id: id.intern(),
        input_stream_id: id.intern(),
        input_name: input_name.intern(),
        name: name.intern(),
        title: name.intern(),
        group: group.intern(),
        url: url.intern(),
        epg_channel_id: epg_id.map(Internable::intern),
        xtream_cluster: XtreamCluster::Live,
        item_type: PlaylistItemType::Live,
        ..Default::default()
    };
    header.gen_uuid();
    PlaylistItem { header }
}

fn m3u_target(name: &str) -> ConfigTarget {
    ConfigTarget::from(&ConfigTargetDto {
        name: name.to_string(),
        output: vec![TargetOutputDto::M3u(M3uTargetOutputDto {
            filename: Some(format!("{name}.m3u")),
            ..Default::default()
        })],
        ..Default::default()
    })
}

fn fetched_playlist(input: &ConfigInput, groups: Vec<PlaylistGroup>) -> FetchedPlaylist<'_> {
    FetchedPlaylist {
        input,
        source: MemoryPlaylistSource::new(groups).into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    }
}

fn test_app_config(storage_dir: &std::path::Path, config_dir: &std::path::Path) -> Arc<AppConfig> {
    Arc::new(AppConfig {
        config: Arc::new(ArcSwap::from_pointee(Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            ..Config::default()
        })),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(FileLockManager::default()),
        paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
            home_path: config_dir.to_string_lossy().into_owned(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: storage_dir.to_string_lossy().into_owned(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        })),
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(MediaToolCapabilities::new()),
        failover: Arc::default(),
    })
}

fn test_ctx(app_config: Arc<AppConfig>) -> PlaylistProcessingContext<NoopSink> {
    PlaylistProcessingContext {
        client: reqwest::Client::new(),
        http_clients: None,
        run_id: "gen-epg-test".into(),
        execution_order: PlaylistUpdateRunOrder::from(1),
        config: app_config,
        user_targets: Arc::new(ProcessTargets {
            enabled: false,
            inputs: Vec::new(),
            targets: Vec::new(),
            target_names: Vec::new(),
        }),
        events: NoopSink,
        playlist_state: None,
        disabled_headers: None,
        processed_inputs: Arc::default(),
        input_completions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        epg_downloads: Arc::default(),
        provider_manager: None,
        metadata_manager: None,
        pre_processed_inputs: None,
        epg_refresh: None,
        stalker_refresh_mode: StalkerRefreshMode::Complete,
        partial_refresh: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        had_quality_rejections: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        replace_target_contents: false,
        publication_deadline: None,
        maintenance: None,
        plugins: shared::model::NoPlugins,
        input_refresh: None,
        library_update_mode: LibraryUpdateMode::ExistingCatalog,
        override_status: None,
        imdb: crate::imdb::ImdbRatingRuntime::default(),
    }
}

#[test]
fn filter_assignment_matches_group_input_and_skips_non_epg_target() {
    let now = fixed_now();
    let src = compile_generated_source(
        "events",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events" AND Input = "prov_a""#.to_string(),
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );

    let input_a =
        ConfigInput { name: "prov_a".intern(), epg: Some(epg_config(vec![src.clone()])), ..ConfigInput::default() };
    let input_b = ConfigInput { name: "prov_b".intern(), epg: Some(epg_config(vec![src])), ..ConfigInput::default() };

    let ch_match = live_item("prov_a", "1", "PPV 1", "Events", None, "http://ex/1.ts");
    let ch_other_group = live_item("prov_a", "2", "News 1", "News", None, "http://ex/2.ts");
    let ch_other_input = live_item("prov_b", "3", "PPV 2", "Events", None, "http://ex/3.ts");

    let mut fp_a = fetched_playlist(
        &input_a,
        vec![
            PlaylistGroup {
                id: 1,
                title: "Events".intern(),
                channels: vec![ch_match],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "News".intern(),
                channels: vec![ch_other_group],
                xtream_cluster: XtreamCluster::Live,
            },
        ],
    );
    let mut fp_b = fetched_playlist(
        &input_b,
        vec![PlaylistGroup {
            id: 1,
            title: "Events".intern(),
            channels: vec![ch_other_input],
            xtream_cluster: XtreamCluster::Live,
        }],
    );

    let target_strm = ConfigTarget::from(&ConfigTargetDto {
        name: "strm-only".to_string(),
        output: vec![TargetOutputDto::Strm(StrmTargetOutputDto::default())],
        ..Default::default()
    });
    let mut strm_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&target_strm, &mut fp_a, &[], &HashMap::new(), &mut strm_state, now);
    assert!(strm_state.guide.is_empty());

    let target = m3u_target("m3u");
    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&target, &mut fp_a, &[], &HashMap::new(), &mut gen_state, now);
    capture_generated_epg_for_slice(&target, &mut fp_b, &[], &HashMap::new(), &mut gen_state, now);

    let groups_a = fp_a.source.take_groups();
    let groups_b = fp_b.source.take_groups();
    let matched_id = groups_a[0].channels[0].header.epg_channel_id.as_deref().expect("matched channel id");
    assert!(matched_id.starts_with("tp-gen."));
    assert_eq!(groups_a[1].channels[0].header.epg_channel_id, None);
    assert_eq!(groups_b[0].channels[0].header.epg_channel_id, None);
    assert_eq!(gen_state.guide.len(), 1);
    let plan = gen_state.guide.get(matched_id).expect("stored plan");
    assert!(matches!(&plan.plan, GuidePlan::Blocks { title, block_hours: 2, .. } if title.as_ref() == "PPV 1"));
}

#[test]
fn strategy_order_fall_through_and_source_priority() {
    let now = fixed_now();
    let high_priority = compile_generated_source(
        "high",
        -5,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Sports""#.to_string(),
            strategies: vec![
                name_pattern_strategy(r"^\w+ \d+: (?<title>.+?) (?<start>\d{1,2}:\d{2})$"),
                channel_name_strategy(None, "Fallback: {name}", 4),
            ],
            ..Default::default()
        },
    );
    let low_priority = compile_generated_source(
        "low",
        10,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Sports""#.to_string(),
            strategies: vec![channel_name_strategy(None, "Low: {name}", 6)],
            ..Default::default()
        },
    );

    let input = ConfigInput {
        name: "prov".intern(),
        // Put low priority first in the list to confirm numeric `priority` wins.
        epg: Some(epg_config(vec![low_priority, high_priority])),
        ..ConfigInput::default()
    };

    let ch_event = live_item("prov", "1", "NFL 01: Bills vs Jets 20:00", "Sports", None, "http://ex/1.ts");
    let ch_miss = live_item("prov", "2", "NFL 02: Studio Show", "Sports", None, "http://ex/2.ts");
    let ch_bad_time = live_item("prov", "3", "NFL 03: Bad 25:99", "Sports", None, "http://ex/3.ts");
    let mut fp = fetched_playlist(
        &input,
        vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            channels: vec![ch_event, ch_miss, ch_bad_time],
            xtream_cluster: XtreamCluster::Live,
        }],
    );

    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&m3u_target("t"), &mut fp, &[], &HashMap::new(), &mut gen_state, now);

    let groups = fp.source.take_groups();
    let expected_start =
        NaiveDate::from_ymd_opt(2026, 6, 15).unwrap().and_hms_opt(20, 0, 0).unwrap().and_utc().timestamp();
    let id1 = groups[0].channels[0].header.epg_channel_id.as_deref().unwrap();
    let id2 = groups[0].channels[1].header.epg_channel_id.as_deref().unwrap();
    let id3 = groups[0].channels[2].header.epg_channel_id.as_deref().unwrap();

    match &gen_state.guide.get(id1).unwrap().plan {
        GuidePlan::Event { start, stop, title, .. } => {
            assert_eq!(*start, expected_start);
            assert_eq!(*stop, expected_start + 7200);
            assert_eq!(title.as_ref(), "Bills vs Jets");
        }
        other => panic!("expected Event plan, got {other:?}"),
    }
    match &gen_state.guide.get(id2).unwrap().plan {
        GuidePlan::Blocks { title, block_hours, .. } => {
            assert_eq!(title.as_ref(), "Fallback: NFL 02: Studio Show");
            assert_eq!(*block_hours, 4);
        }
        other => panic!("expected Blocks fallback, got {other:?}"),
    }
    match &gen_state.guide.get(id3).unwrap().plan {
        GuidePlan::Blocks { title, block_hours, .. } => {
            assert_eq!(title.as_ref(), "Fallback: NFL 03: Bad 25:99");
            assert_eq!(*block_hours, 4);
        }
        other => panic!("expected Blocks fallback on bad time, got {other:?}"),
    }
}

fn sample_real_epg(now: i64) -> Epg {
    Epg {
        priority: 0,
        logo_override: false,
        attributes: None,
        children: vec![
            Arc::new(EpgChannel {
                id: "live.real".intern(),
                title: None,
                icon: None,
                programmes: vec![EpgProgramme::new(now - 600, now + 1800, "live.real".intern())],
            }),
            Arc::new(EpgChannel {
                id: "stale.real".intern(),
                title: None,
                icon: None,
                programmes: vec![EpgProgramme::new(now - 7200, now - 60, "stale.real".intern())],
            }),
            Arc::new(EpgChannel {
                id: "future.real".intern(),
                title: None,
                icon: None,
                programmes: vec![EpgProgramme::new(
                    now + 10 * 86_400,
                    now + 10 * 86_400 + 3600,
                    "future.real".intern(),
                )],
            }),
        ],
        channel_sources: None,
        input_name: Some("prov".intern()),
        generated: Arc::default(),
    }
}

#[test]
fn real_epg_precedence_gap_fill_stale_and_future() {
    let now = fixed_now();
    let real_epg = sample_real_epg(now);

    let gap_then_blocks = compile_generated_source(
        "gap_blocks",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Live""#.to_string(),
            days_past: 1,
            days_future: 3,
            strategies: vec![gap_fill_strategy("Hole Filler"), channel_name_strategy(None, "Gen: {name}", 2)],
            ..Default::default()
        },
    );
    let input =
        ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![gap_then_blocks])), ..ConfigInput::default() };
    let mut fp = fetched_playlist(
        &input,
        vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![
                live_item("prov", "1", "Active Channel", "Live", Some("live.real"), "http://ex/1.ts"),
                live_item("prov", "2", "Stale Channel", "Live", Some("stale.real"), "http://ex/2.ts"),
                live_item("prov", "3", "Future Channel", "Live", Some("future.real"), "http://ex/3.ts"),
                live_item("prov", "4", "No Guide Channel", "Live", None, "http://ex/4.ts"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }],
    );

    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(
        &m3u_target("t"),
        &mut fp,
        std::slice::from_ref(&real_epg),
        &HashMap::new(),
        &mut gen_state,
        now,
    );

    let groups = fp.source.take_groups();
    assert_eq!(groups[0].channels[0].header.epg_channel_id.as_deref(), Some("live.real"));
    assert!(matches!(gen_state.guide.get("live.real").unwrap().plan, GuidePlan::Gaps(_)));

    for (idx, expected_title) in [(1, "Gen: Stale Channel"), (2, "Gen: Future Channel"), (3, "Gen: No Guide Channel")] {
        let id = groups[0].channels[idx].header.epg_channel_id.as_deref().unwrap();
        assert!(id.starts_with("tp-gen."), "channel {idx} got id {id}");
        assert!(matches!(
            &gen_state.guide.get(id).unwrap().plan,
            GuidePlan::Blocks { title, .. } if title.as_ref() == expected_title
        ));
    }
}

#[test]
fn real_epg_precedence_blocks_without_override_and_replaces_with_override() {
    let now = fixed_now();
    let real_epg = sample_real_epg(now);

    let blocks_only = compile_generated_source(
        "blocks_only",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Live""#.to_string(),
            override_epg: false,
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input_no_override =
        ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![blocks_only])), ..ConfigInput::default() };
    let mut fp_no_ov = fetched_playlist(
        &input_no_override,
        vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![live_item("prov", "1", "Active Channel", "Live", Some("live.real"), "http://ex/1.ts")],
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    let mut state_no_ov = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(
        &m3u_target("t"),
        &mut fp_no_ov,
        std::slice::from_ref(&real_epg),
        &HashMap::new(),
        &mut state_no_ov,
        now,
    );
    assert!(state_no_ov.guide.is_empty());
    assert_eq!(fp_no_ov.source.take_groups()[0].channels[0].header.epg_channel_id.as_deref(), Some("live.real"));

    let override_src = compile_generated_source(
        "override_src",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Live""#.to_string(),
            override_epg: true,
            strategies: vec![channel_name_strategy(None, "Overridden: {name}", 2)],
            ..Default::default()
        },
    );
    let input_override =
        ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![override_src])), ..ConfigInput::default() };
    let mut fp_ov = fetched_playlist(
        &input_override,
        vec![PlaylistGroup {
            id: 1,
            title: "Live".intern(),
            channels: vec![live_item("prov", "1", "Active Channel", "Live", Some("live.real"), "http://ex/1.ts")],
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    let mut state_ov = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(
        &m3u_target("t"),
        &mut fp_ov,
        std::slice::from_ref(&real_epg),
        &HashMap::new(),
        &mut state_ov,
        now,
    );
    let ov_id = fp_ov.source.take_groups()[0].channels[0].header.epg_channel_id.clone().unwrap();
    assert!(ov_id.starts_with("tp-gen."));
    assert!(state_ov.guide.get("live.real").is_none());
    assert!(matches!(
        &state_ov.guide.get(&ov_id).unwrap().plan,
        GuidePlan::Blocks { title, .. } if title.as_ref() == "Overridden: Active Channel"
    ));
}

fn event_capture_source() -> EpgSource {
    compile_generated_source(
        "gen",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events""#.to_string(),
            strategies: vec![
                name_pattern_strategy(r"^(?<title>.+?) (?<start>\d{1,2}:\d{2})$"),
                channel_name_strategy(None, "{name}", 2),
            ],
            ..Default::default()
        },
    )
}

#[test]
fn id_replacement_handles_provider_override_fixed_cleared_and_rename() {
    let now = fixed_now();
    let input = ConfigInput {
        name: "prov".intern(),
        epg: Some(epg_config(vec![event_capture_source()])),
        ..ConfigInput::default()
    };

    let ch_provider_id =
        live_item("prov", "10", "Match A 20:00", "Events", Some("unused.provider"), "http://h1/u/p/10.ts");
    let ch_fixed = live_item("prov", "11", "Match B", "Events", Some("fixed.override"), "http://h1/u/p/11.ts");
    let ch_cleared = live_item("prov", "12", "Match C", "Events", None, "http://h1/u/p/12.ts");
    let ch_unmatched = live_item("prov", "13", "Other", "OtherGroup", Some("bogus.id"), "http://h1/u/p/13.ts");

    let mut locked = HashMap::new();
    locked.insert(
        ch_fixed.header.uuid,
        Arc::new(ItemOverride { epg_channel_id: FieldDelta::Set("fixed.override".to_string()), ..Default::default() }),
    );
    locked.insert(
        ch_cleared.header.uuid,
        Arc::new(ItemOverride { epg_channel_id: FieldDelta::Clear, ..Default::default() }),
    );

    let mut fp = fetched_playlist(
        &input,
        vec![
            PlaylistGroup {
                id: 1,
                title: "Events".intern(),
                channels: vec![ch_provider_id, ch_fixed, ch_cleared],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "OtherGroup".intern(),
                channels: vec![ch_unmatched],
                xtream_cluster: XtreamCluster::Live,
            },
        ],
    );

    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&m3u_target("t"), &mut fp, &[], &locked, &mut gen_state, now);
    crate::processor::epg::clear_invalid_live_epg_ids(&mut fp, &[], Some(&gen_state.guide));

    let groups = fp.source.take_groups();
    let gen_id_10 = groups[0].channels[0].header.epg_channel_id.as_deref().unwrap();
    assert!(gen_id_10.starts_with("tp-gen."));
    assert_eq!(groups[0].channels[1].header.epg_channel_id.as_deref(), Some("fixed.override"));
    assert_eq!(groups[0].channels[2].header.epg_channel_id, None);
    assert_eq!(groups[1].channels[0].header.epg_channel_id, None);
    assert_eq!(gen_state.guide.len(), 2);
    assert!(gen_state.guide.get("fixed.override").is_some());

    let uuid_bytes = groups[0].channels[0].header.uuid;
    assert_eq!(
        generated_guide_id(&uuid_bytes.0, "https://other.host:8443/live/newuser/newpass/10.ts?token=xyz").as_ref(),
        gen_id_10
    );
    let ch_renamed = live_item("prov", "10", "Match A 21:00", "Events", None, "https://other.host/10.ts");
    assert_eq!(ch_renamed.header.uuid, uuid_bytes);
}

#[tokio::test]
async fn after_epg_rename_preserves_captured_event_and_clear_invalid_ids_keeps_generated() {
    let dir = tempdir().unwrap();
    let xml_path = dir.path().join("guide.xml");
    std::fs::write(&xml_path, "<tv><channel id=\"real.1\"><display-name>Real</display-name></channel></tv>").unwrap();

    let input = ConfigInput {
        name: "prov".intern(),
        epg: Some(epg_config(vec![event_capture_source()])),
        ..ConfigInput::default()
    };
    let app_config = test_app_config(dir.path(), dir.path());
    let ctx = test_ctx(app_config);
    let after_epg = super::mapping_stage::build_mapping("clean", MappingStage::AfterEpg, r#"@Name = "Match A""#);
    let mut target = super::mapping_stage::build_target(vec![after_epg], false);
    let mut target_opts = ConfigTargetOptions::default();
    target_opts.epg_output.clear_invalid_ids = true;
    target.options = Some(target_opts);
    target.output = vec![TargetOutputDto::M3u(M3uTargetOutputDto::default()).into()];

    let event_item = live_item("prov", "10", "Match A 20:00", "Events", Some("unused.provider"), "http://h1/u/p/10.ts");
    let expected_gen_id = generated_guide_id(&event_item.header.uuid.0, &event_item.header.url);

    let mut fpl = FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![
            PlaylistGroup {
                id: 1,
                title: "Events".intern(),
                channels: vec![event_item],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "Other".intern(),
                channels: vec![live_item("prov", "14", "Missing", "Other", Some("missing.id"), "http://h1/u/p/14.ts")],
                xtream_cluster: XtreamCluster::Live,
            },
        ])
        .into_source(),
        epg: Some(TVGuide::new(vec![PersistedEpgSource {
            file_path: xml_path,
            priority: 0,
            logo_override: false,
            kind: PersistedEpgSourceKind::Xmltv,
            source_idx: 0,
        }])),
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    };
    let mut input_stats = HashMap::new();
    let mut errors = Vec::new();
    let analytics_info = Arc::new(collect_source_analytics_info(std::slice::from_mut(&mut fpl)));
    let prepared = prepare_playlist_for_target(
        &ctx,
        std::slice::from_mut(&mut fpl),
        &target,
        &mut input_stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &analytics_info,
        &Arc::new(crate::processor::playlist::overrides::InputOverrideSet::empty(None)),
    )
    .await
    .expect("prepare");

    let ch = &prepared.playlist[0].channels[0];
    assert_eq!(ch.header.name.as_ref(), "Match A");
    let id = ch.header.epg_channel_id.as_deref().unwrap();
    assert_eq!(id, expected_gen_id.as_ref());
    assert!(matches!(
        &prepared.generated_epg.get(id).unwrap().plan,
        GuidePlan::Event { title, .. } if title.as_ref() == "Match A"
    ));
    assert_eq!(prepared.playlist[1].channels[0].header.epg_channel_id, None);
}

#[tokio::test]
async fn favourites_and_failover_group_inherit_id_and_retain_keeps_plan() {
    let dir = tempdir().unwrap();
    let storage_dir = dir.path().join("storage");
    let config_dir = dir.path().join("config");
    tokio::fs::create_dir_all(&storage_dir).await.unwrap();
    tokio::fs::create_dir_all(&config_dir).await.unwrap();

    let app_config = test_app_config(&storage_dir, &config_dir);
    let ctx = test_ctx(Arc::clone(&app_config));

    let src = compile_generated_source(
        "events",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Sports""#.to_string(),
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input = ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![src])), ..ConfigInput::default() };

    let mut target_options: ConfigTargetOptions =
        serde_json::from_str(r#"{"failover_groups":{"enabled":true}}"#).expect("failover options");
    target_options.prepare().expect("prepared options");

    let mut fav_dto = ConfigFavouritesDto {
        cluster: XtreamCluster::Live,
        group: "Favs".into(),
        filter: r#"Name ~ "FavChan""#.to_string(),
        match_as_ascii: false,
        t_filter: None,
    };
    fav_dto.prepare(None).expect("prepared fav");

    let mut target = ConfigTarget::from(&ConfigTargetDto {
        name: "inherited".to_string(),
        options: Some(target_options),
        output: vec![TargetOutputDto::M3u(M3uTargetOutputDto {
            filename: Some("inherited.m3u".to_string()),
            ..Default::default()
        })],
        ..Default::default()
    });
    target.favourites = Some(vec![ConfigFavourites::from(&fav_dto)]);
    // Persist filter keeps only the favourite copy and the failover group channel, dropping the raw Sports group.
    target.filter.persist = Some(get_filter(r#"Group = "Favs" OR Name = "ZDF HD""#, None).unwrap());

    let ch_fav_src = live_item("prov", "1", "FavChan", "Sports", None, "http://ex/1.ts");
    let ch_member_a = live_item("prov", "2", "ZDF HD", "Sports", None, "http://ex/2.ts");
    let ch_member_b = live_item("prov", "3", "ZDF FHD", "Sports", None, "http://ex/3.ts");
    let expected_fav_id = generated_guide_id(&ch_fav_src.header.uuid.0, &ch_fav_src.header.url);
    let expected_failover_id = generated_guide_id(&ch_member_a.header.uuid.0, &ch_member_a.header.url);

    let mut fpl = fetched_playlist(
        &input,
        vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            channels: vec![ch_fav_src, ch_member_a, ch_member_b],
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    let mut input_stats = HashMap::new();
    let mut errors = Vec::new();
    let analytics_info = Arc::new(collect_source_analytics_info(std::slice::from_mut(&mut fpl)));

    let prepared = prepare_playlist_for_target(
        &ctx,
        std::slice::from_mut(&mut fpl),
        &target,
        &mut input_stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &analytics_info,
        &Arc::new(crate::processor::playlist::overrides::InputOverrideSet::empty(None)),
    )
    .await
    .expect("prepare");

    assert_eq!(prepared.generated_epg.len(), 3);
    assert!(prepared.epg.is_empty());

    let (res, final_errs, _) = finalize_prepared_target(Arc::new(ctx), prepared).await;
    assert!(res.is_ok(), "finalize failed: {final_errs:?}");

    let m3u = std::fs::read_to_string(storage_dir.join("inherited.m3u")).unwrap();
    assert!(m3u.contains(expected_fav_id.as_ref()), "favourite copy must inherit generated id: {m3u}");
    assert!(m3u.contains(expected_failover_id.as_ref()), "failover group channel must inherit generated id: {m3u}");

    let target_storage = tuliprox_repository::get_target_storage_path(&app_config.config.load(), &target.name).unwrap();
    let analytics = load_target_analytics(&target_storage).await.unwrap().unwrap();
    let epg_analytics = analytics.epg.unwrap();
    assert_eq!(epg_analytics.live_channels, 2);
    assert_eq!(epg_analytics.mapped, 2);
    assert_eq!(epg_analytics.sources.len(), 1);
    assert_eq!(epg_analytics.sources[0].kind, EpgSourceTypeDto::Generated);
    assert_eq!(epg_analytics.sources[0].mapped_channels, 2);
    assert!(epg_analytics.sources[0].guide_days.is_some());
    assert_eq!(epg_analytics.sources[0].fetched_at, None);
    assert_eq!(epg_analytics.sources[0].failed_at, None);
    assert_eq!(epg_analytics.sources[0].error, None);
}

#[test]
fn retain_drops_unreferenced_generated_ids_and_attach_creates_empty_epg() {
    let src = compile_generated_source(
        "events",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Sports""#.to_string(),
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input = ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![src])), ..ConfigInput::default() };
    let target = m3u_target("retain-test");
    let empty_guide = tuliprox_core::model::GeneratedGuide::default();
    let mut dummy_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    let mut fp_check = fetched_playlist(
        &input,
        vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            channels: vec![
                live_item("prov", "1", "Keep", "Sports", None, "http://ex/1.ts"),
                live_item("prov", "2", "Drop", "Sports", None, "http://ex/2.ts"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    capture_generated_epg_for_slice(&target, &mut fp_check, &[], &HashMap::new(), &mut dummy_state, fixed_now());
    let mut groups_keep = fp_check.source.take_groups();
    let drop_id = groups_keep[0].channels[1].header.epg_channel_id.clone().unwrap();
    groups_keep[0].channels.truncate(1);
    retain_generated_epg_referenced_by_groups(&groups_keep, &mut dummy_state.guide);
    assert_eq!(dummy_state.guide.len(), 1);
    assert!(dummy_state.guide.get(&drop_id).is_none());
    let attached = attach_generated_epg(None, dummy_state.guide).expect("empty Epg created for generated guide");
    assert!(attached.children.is_empty());
    assert_eq!(attached.generated.len(), 1);
    assert!(attach_generated_epg(None, empty_guide).is_none());
}

#[test]
fn limits_hit_enforce_exact_skipped_count() {
    assert_eq!(MAX_GENERATED_PROGRAMMES, 2_000_000);
    let now = fixed_now();

    // 1) max_channels = 2 shared across two inputs linking the same named source.
    let limited_src = compile_generated_source(
        "shared_gen",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events""#.to_string(),
            max_channels: 2,
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input_1 = ConfigInput {
        name: "in1".intern(),
        epg: Some(epg_config(vec![limited_src.clone()])),
        ..ConfigInput::default()
    };
    let input_2 =
        ConfigInput { name: "in2".intern(), epg: Some(epg_config(vec![limited_src])), ..ConfigInput::default() };

    let mut fp1 = fetched_playlist(
        &input_1,
        vec![PlaylistGroup {
            id: 1,
            title: "Events".intern(),
            channels: vec![
                live_item("in1", "1", "Ch 1", "Events", None, "http://ex/1.ts"),
                live_item("in1", "2", "Ch 2", "Events", None, "http://ex/2.ts"),
                live_item("in1", "3", "Ch 3", "Events", None, "http://ex/3.ts"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    let mut fp2 = fetched_playlist(
        &input_2,
        vec![PlaylistGroup {
            id: 1,
            title: "Events".intern(),
            channels: vec![
                live_item("in2", "4", "Ch 4", "Events", None, "http://ex/4.ts"),
                live_item("in2", "5", "Ch 5", "Events", None, "http://ex/5.ts"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }],
    );

    let mut ch_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    let target = m3u_target("t");
    capture_generated_epg_for_slice(&target, &mut fp1, &[], &HashMap::new(), &mut ch_state, now);
    capture_generated_epg_for_slice(&target, &mut fp2, &[], &HashMap::new(), &mut ch_state, now);

    assert_eq!(ch_state.guide.len(), 2);
    assert_eq!(ch_state.skipped_by_channel_limit(), 3);
    assert_eq!(ch_state.skipped_by_programme_limit(), 0);

    // 2) Programme limit: days_past=1, days_future=3, block_hours=1 => 120 programmes/channel.
    // With cap 300, 2 channels (240) fit and 3 channels (360 > 300) are skipped.
    let prog_src = compile_generated_source(
        "prog_gen",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events""#.to_string(),
            days_past: 1,
            days_future: 3,
            max_channels: 100,
            strategies: vec![channel_name_strategy(None, "{name}", 1)],
            ..Default::default()
        },
    );
    let prog_input =
        ConfigInput { name: "in".intern(), epg: Some(epg_config(vec![prog_src])), ..ConfigInput::default() };
    let mut fp_prog = fetched_playlist(
        &prog_input,
        vec![PlaylistGroup {
            id: 1,
            title: "Events".intern(),
            channels: (1..=5)
                .map(|i| {
                    live_item("in", &i.to_string(), &format!("P {i}"), "Events", None, &format!("http://ex/{i}.ts"))
                })
                .collect(),
            xtream_cluster: XtreamCluster::Live,
        }],
    );
    let mut prog_state = TargetGeneratedEpg::new(300);
    capture_generated_epg_for_slice(&target, &mut fp_prog, &[], &HashMap::new(), &mut prog_state, now);

    assert_eq!(prog_state.guide.len(), 2);
    assert_eq!(prog_state.skipped_by_programme_limit(), 3);
}

#[test]
fn analytics_counts_generated_ids_as_covered_and_labels_source_generated() {
    let now = i64::try_from(shared::utils::current_time_secs()).unwrap_or(fixed_now());
    let src = compile_generated_source(
        "sport_events",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Sports""#.to_string(),
            days_past: 1,
            days_future: 3,
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input = ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![src])), ..ConfigInput::default() };

    let mut ch_cov = live_item("prov", "1", "PPV 1", "Sports", None, "http://ex/1.ts");
    ch_cov.header.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(1),
        tv_archive_duration: Some(3),
        ..Default::default()
    })));
    let ch_uncov = live_item("prov", "2", "Unmatched", "Other", None, "http://ex/2.ts");

    let mut fp = fetched_playlist(
        &input,
        vec![
            PlaylistGroup {
                id: 1,
                title: "Sports".intern(),
                channels: vec![ch_cov],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "Other".intern(),
                channels: vec![ch_uncov],
                xtream_cluster: XtreamCluster::Live,
            },
        ],
    );
    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&m3u_target("t"), &mut fp, &[], &HashMap::new(), &mut gen_state, now);

    let groups = fp.source.take_groups();
    let analytics_input = TargetAnalyticsInput::new(Arc::new(SourceAnalyticsInfo {
        inputs: vec![TargetInputInfo { name: "prov".to_string(), epg: input.epg.clone() }],
        raw_counts: TargetAnalyticsRawCounts { live: 2, vod: 0, series: 0 },
        ..Default::default()
    }));

    let (dto, unmapped_csv, catchup_without_epg_csv, _) = crate::processor::compute_target_analytics_with_generated(
        "/tmp",
        &analytics_input,
        &groups,
        &groups,
        &[],
        Some((&gen_state.guide, &gen_state.origins)),
        None,
    );

    let epg_analytics = dto.epg.expect("epg analytics");
    assert_eq!(epg_analytics.live_channels, 2);
    assert_eq!(epg_analytics.mapped, 1);
    assert_eq!(epg_analytics.sources.len(), 1);
    assert_eq!(epg_analytics.sources[0].kind, EpgSourceTypeDto::Generated);
    assert_eq!(epg_analytics.sources[0].name.as_deref(), Some("sport_events"));
    assert_eq!(epg_analytics.sources[0].label, "sport_events");
    assert_eq!(epg_analytics.sources[0].url, "");
    assert_eq!(epg_analytics.sources[0].mapped_channels, 1);
    assert!(epg_analytics.sources[0].guide_days.is_some_and(|days| days >= 3));
    assert_eq!(epg_analytics.sources[0].fetched_at, None);
    assert_eq!(epg_analytics.sources[0].failed_at, None);
    assert_eq!(epg_analytics.sources[0].error, None);

    let catchup = dto.catchup.expect("catchup analytics");
    assert_eq!(catchup.channels, 1);
    assert_eq!(catchup.without_epg, 0);
    assert_eq!(catchup_without_epg_csv, "group,name,epg_channel_id,input,type,days\n");
    assert!(!unmapped_csv.contains("PPV 1"));
    assert!(unmapped_csv.contains("Unmatched"));
}

#[test]
fn event_programme_estimate_matches_expand_for_filler_surrounds_the_event() {
    let now = chrono::NaiveDate::from_ymd_opt(2027, 1, 2).unwrap().and_hms_opt(12, 0, 0).unwrap().and_utc().timestamp();
    let window = tuliprox_core::model::GuideWindow { timezone: chrono_tz::Tz::UTC, days_past: 0, days_future: 0, now };
    let mut strategy_dto = NamePatternStrategyDto {
        pattern: r"(?<title>.+?) (?<date>\d\d\.\d\d) (?<start>\d{1,2}:\d{2})".to_string(),
        date_format: Some("%d.%m".to_string()),
        duration_minutes: 180,
        title: Some("{title}".to_string()),
        upcoming_title: Some("Soon".to_string()),
        ended_title: Some("Over".to_string()),
        filler_block_hours: 12,
        ..Default::default()
    };
    let src = compile_generated_source(
        "filler_event",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events""#.to_string(),
            days_past: 0,
            days_future: 0,
            strategies: vec![EpgStrategyDto::NamePattern(Box::new(strategy_dto.clone()))],
            ..Default::default()
        },
    );
    let strategy = &src.generated.as_ref().unwrap().strategies[0];
    let plan = tuliprox_parser::guide_gen::capture("Game 02.01 14:00", strategy, &window).expect("event");
    let expanded = tuliprox_parser::guide_gen::expand(&"tp-gen.test".intern(), &plan, &window, &[]).expect("expand");

    assert_eq!(expanded.len(), 4);
    assert_eq!(estimate_plan_programmes(&plan, &window), expanded.len());

    // Without ended filler it is blocks + 1 = 3.
    strategy_dto.ended_title = None;
    let src_upcoming = compile_generated_source(
        "filler_upcoming",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "Events""#.to_string(),
            days_past: 0,
            days_future: 0,
            strategies: vec![EpgStrategyDto::NamePattern(Box::new(strategy_dto))],
            ..Default::default()
        },
    );
    let plan_upcoming = tuliprox_parser::guide_gen::capture(
        "Game 02.01 14:00",
        &src_upcoming.generated.as_ref().unwrap().strategies[0],
        &window,
    )
    .expect("event");
    let expanded_upcoming =
        tuliprox_parser::guide_gen::expand(&"tp-gen.test".intern(), &plan_upcoming, &window, &[]).expect("expand");
    assert_eq!(expanded_upcoming.len(), 3);
    assert_eq!(estimate_plan_programmes(&plan_upcoming, &window), expanded_upcoming.len());
}

#[test]
fn record_match_ignores_later_source_reusing_override_fixed_id() {
    let now = fixed_now();
    let src_a = compile_generated_source(
        "src_a",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "A""#.to_string(),
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let src_b = compile_generated_source(
        "src_b",
        1,
        GeneratedEpgSourceDto {
            filter: r#"Group = "B""#.to_string(),
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let input =
        ConfigInput { name: "prov".intern(), epg: Some(epg_config(vec![src_a, src_b])), ..ConfigInput::default() };
    let first_a = live_item("prov", "1", "Ch A1", "A", Some("fixed.shared"), "http://ex/1.ts");
    let second_a = live_item("prov", "2", "Ch A2", "A", Some("fixed.shared"), "http://ex/2.ts");
    let first_b = live_item("prov", "3", "Ch B1", "B", Some("fixed.shared"), "http://ex/3.ts");
    let mut locked = HashMap::new();
    for ch in [&first_a, &second_a, &first_b] {
        locked.insert(
            ch.header.uuid,
            Arc::new(ItemOverride {
                epg_channel_id: FieldDelta::Set("fixed.shared".to_string()),
                ..Default::default()
            }),
        );
    }

    let mut fp = fetched_playlist(
        &input,
        vec![
            PlaylistGroup {
                id: 1,
                title: "A".intern(),
                channels: vec![first_a, second_a],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup { id: 2, title: "B".intern(), channels: vec![first_b], xtream_cluster: XtreamCluster::Live },
        ],
    );
    let mut state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(&m3u_target("t"), &mut fp, &[], &locked, &mut state, now);

    assert_eq!(state.named_source_match_counts("src_a"), Some((2, 0, 0)));
    assert_eq!(state.named_source_match_counts("src_b"), None);
}

fn xmltv_test_source(url: &str) -> EpgSource {
    EpgSource {
        name: None,
        account_input: None,
        source_type: tuliprox_core::model::EpgSourceType::Xmltv,
        url: url.to_string(),
        priority: 0,
        logo_override: false,
        channel_id: None,
        channel_title: None,
        match_names: Vec::new(),
        ics: None,
        cache_duration_seconds: None,
        generated: None,
    }
}

fn active_real_epg(now: i64, channel_ids: &[&str], source_idx: u16) -> Epg {
    let children = channel_ids
        .iter()
        .map(|id| {
            let mut ch = EpgChannel::new((*id).intern());
            ch.programmes.push(EpgProgramme::new(now - 60, now + 3600, (*id).intern()));
            Arc::new(ch)
        })
        .collect();
    Epg {
        priority: 0,
        logo_override: false,
        attributes: None,
        children,
        channel_sources: Some(vec![source_idx; channel_ids.len()]),
        input_name: Some("prov".intern()),
        generated: Arc::default(),
    }
}

#[test]
fn analytics_skips_generated_coverage_for_blocks_or_event_over_active_real_guide_but_keeps_gaps() {
    let now = i64::try_from(shared::utils::current_time_secs()).unwrap_or(fixed_now());
    let src_blocks = compile_generated_source(
        "gen_blocks",
        0,
        GeneratedEpgSourceDto {
            filter: r#"Group = "BlocksGroup""#.to_string(),
            override_epg: true,
            days_past: 1,
            days_future: 3,
            strategies: vec![channel_name_strategy(None, "{name}", 2)],
            ..Default::default()
        },
    );
    let src_gaps = compile_generated_source(
        "gen_gaps",
        1,
        GeneratedEpgSourceDto {
            filter: r#"Group = "GapsGroup""#.to_string(),
            days_past: 1,
            days_future: 3,
            strategies: vec![gap_fill_strategy("Filler")],
            ..Default::default()
        },
    );
    let input = ConfigInput {
        name: "prov".intern(),
        epg: Some(epg_config(vec![src_blocks, src_gaps, xmltv_test_source("http://example.invalid/epg.xml")])),
        ..ConfigInput::default()
    };

    let ch_blocks = live_item("prov", "1", "Ch Blocks", "BlocksGroup", Some("real.blocks"), "http://ex/1.ts");
    let ch_gaps = live_item("prov", "2", "Ch Gaps", "GapsGroup", Some("real.gaps"), "http://ex/2.ts");
    let mut locked = HashMap::new();
    locked.insert(
        ch_blocks.header.uuid,
        Arc::new(ItemOverride { epg_channel_id: FieldDelta::Set("real.blocks".to_string()), ..Default::default() }),
    );

    let real_epg = active_real_epg(now, &["real.blocks", "real.gaps"], 2);
    let mut fp = FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![
            PlaylistGroup {
                id: 1,
                title: "BlocksGroup".intern(),
                channels: vec![ch_blocks],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "GapsGroup".intern(),
                channels: vec![ch_gaps],
                xtream_cluster: XtreamCluster::Live,
            },
        ])
        .into_source(),
        epg: Some(TVGuide::new(vec![])),
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    };

    let mut gen_state = TargetGeneratedEpg::new(MAX_GENERATED_PROGRAMMES);
    capture_generated_epg_for_slice(
        &m3u_target("t"),
        &mut fp,
        std::slice::from_ref(&real_epg),
        &locked,
        &mut gen_state,
        now,
    );

    let groups = fp.source.take_groups();
    let analytics_input = TargetAnalyticsInput::new(Arc::new(SourceAnalyticsInfo {
        inputs: vec![TargetInputInfo { name: "prov".to_string(), epg: input.epg.clone() }],
        raw_counts: TargetAnalyticsRawCounts { live: 2, vod: 0, series: 0 },
        ..Default::default()
    }));

    let (dto, ..) = crate::processor::compute_target_analytics_with_generated(
        "/tmp",
        &analytics_input,
        &groups,
        &groups,
        &[real_epg],
        Some((&gen_state.guide, &gen_state.origins)),
        None,
    );

    let epg_analytics = dto.epg.expect("epg analytics");
    assert_eq!(epg_analytics.mapped, 2);
    assert_eq!(epg_analytics.sources.len(), 3);
    assert_eq!(epg_analytics.sources[0].name.as_deref(), Some("gen_blocks"));
    assert_eq!(epg_analytics.sources[0].mapped_channels, 0);
    assert_eq!(epg_analytics.sources[0].guide_days, None);
    assert_eq!(epg_analytics.sources[1].name.as_deref(), Some("gen_gaps"));
    assert_eq!(epg_analytics.sources[1].mapped_channels, 1);
    assert!(epg_analytics.sources[1].guide_days.is_some_and(|days| days >= 3));
    assert_eq!(epg_analytics.sources[2].mapped_channels, 2);
}
