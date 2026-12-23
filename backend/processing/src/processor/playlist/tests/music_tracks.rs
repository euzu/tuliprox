use super::*;
use crate::fetched_playlist::ManagedEpg;
use arc_swap::{ArcSwap, ArcSwapOption};
use shared::{
    foundation::get_filter,
    model::{
        ConfigPaths, ConfigTargetDto, MappingStage, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
        StreamProperties, VideoStreamDetailProperties, VideoStreamProperties, XtreamCluster,
    },
    utils::Internable,
};
use std::{collections::HashMap, path::Path, sync::Arc};
use tuliprox_core::{
    model::{CompiledTargetMappings, ConfigInput, SourcesConfig},
    utils::FileLockManager,
};
use tuliprox_repository::MemoryPlaylistSource;

const JAZZ_PATH: &str = "/music/jazz/one.mp3";
const ROCK_PATH: &str = "/music/rock/two.mp3";

fn test_app_config(storage_dir: &Path, config_dir: &Path) -> Arc<AppConfig> {
    Arc::new(AppConfig {
        config: Arc::new(ArcSwap::from_pointee(tuliprox_core::model::Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            ..Default::default()
        })),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(FileLockManager::default()),
        failover: Arc::default(),
        paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
            home_path: String::new(),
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
        media_tools: Arc::new(tuliprox_core::model::MediaToolCapabilities::new()),
        plugins: Arc::default(),
    })
}

fn test_processing_context(app_config: Arc<AppConfig>) -> PlaylistProcessingContext<shared::model::NoopSink> {
    PlaylistProcessingContext {
        client: reqwest::Client::new(),
        http_clients: None,
        run_id: "music-tracks-test-run".into(),
        execution_order: PlaylistUpdateRunOrder::from(1),
        config: app_config,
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
        input_refresh: None,
        library_update_mode: LibraryUpdateMode::ExistingCatalog,
        override_status: None,
        plugins: shared::model::NoPlugins,
        imdb: crate::imdb::ImdbRatingRuntime::default(),
    }
}

fn genre_item(id: &str, name: &str, url: &str, item_type: PlaylistItemType, genre: &str) -> PlaylistItem {
    let mut header = PlaylistItemHeader {
        id: id.intern(),
        input_name: "prov".intern(),
        name: name.intern(),
        title: name.intern(),
        group: "Music".intern(),
        url: url.intern(),
        item_type,
        xtream_cluster: XtreamCluster::Video,
        additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
            name: name.intern(),
            details: Some(VideoStreamDetailProperties { genre: Some(genre.intern()), ..Default::default() }),
            ..Default::default()
        }))),
        ..Default::default()
    };
    header.gen_uuid();
    PlaylistItem { header }
}

fn jazz_audio() -> PlaylistItem {
    genre_item("jazz1", "Jazz One", &format!("file://{JAZZ_PATH}"), PlaylistItemType::LocalAudio, "Jazz")
}

fn rock_audio() -> PlaylistItem {
    genre_item("rock1", "Rock One", &format!("file://{ROCK_PATH}"), PlaylistItemType::LocalAudio, "Rock")
}

fn jazz_movie() -> PlaylistItem {
    genre_item("movie1", "Jazz Movie", "http://example.com/movie.mp4", PlaylistItemType::Video, "Jazz")
}

fn m3u_output(filename: &str) -> tuliprox_core::model::TargetOutput {
    tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
        &shared::model::M3uTargetOutputDto { filename: Some(filename.into()), ..Default::default() },
    ))
}

/// Runs one target through prepare and finalize in a temp storage dir.
/// `break_output` puts a regular file where the output directory must
/// go, so publishing the outputs fails.
async fn run_music_target(
    items: Vec<PlaylistItem>,
    filter: Option<&str>,
    mapping_script: Option<&str>,
    break_output: bool,
    output: tuliprox_core::model::TargetOutput,
) -> (tempfile::TempDir, Result<(), Vec<TuliproxError>>, std::path::PathBuf) {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage_dir = temp.path().join("storage");
    let config_dir = temp.path().join("config");
    tokio::fs::create_dir_all(&storage_dir).await.expect("storage dir");
    tokio::fs::create_dir_all(&config_dir).await.expect("config dir");
    if break_output {
        tokio::fs::write(storage_dir.join("blocker"), b"file in the way").await.expect("blocker file");
    }

    let app_config = test_app_config(&storage_dir, &config_dir);
    let ctx = test_processing_context(app_config);
    let input = Arc::new(ConfigInput { name: "prov".intern(), ..ConfigInput::default() });
    ctx.config.sources.store(Arc::new(SourcesConfig { inputs: vec![Arc::clone(&input)], ..Default::default() }));

    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.name = "music-target".to_string();
    if let Some(filter) = filter {
        target.filter = get_filter(filter, None).expect("filter parses").into();
    }
    if let Some(script) = mapping_script {
        let mapping = super::mapping_stage::build_mapping("rewrite-url", MappingStage::Processing, script);
        target.mapping =
            Arc::new(ArcSwapOption::from(Some(Arc::new(CompiledTargetMappings::new(vec![Arc::new(mapping)])))));
    }
    target.output = vec![output];

    let source = MemoryPlaylistSource::new(vec![PlaylistGroup {
        id: 1,
        title: "Music".intern(),
        channels: items,
        xtream_cluster: XtreamCluster::Video,
    }])
    .into_source();
    let mut playlists = vec![FetchedPlaylist { input: &input, source, epg: None, managed_epg: ManagedEpg::default() }];
    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let analytics_info = Arc::new(collect_source_analytics_info(&mut playlists));
    let input_overrides = Arc::new(InputOverrideSet::load(&ctx.config).await);
    let prepared = prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &analytics_info,
        &input_overrides,
    )
    .await
    .expect("prepare_playlist_for_target");
    let (result, _final_errors, _) = finalize_prepared_target(Arc::new(ctx), prepared).await;
    let music_file = storage_dir.join("music-target").join("music_tracks.json");
    (temp, result, music_file)
}

fn read_music_file(path: &Path) -> serde_json::Value {
    let raw = std::fs::read(path).expect("music tracks file");
    serde_json::from_slice(&raw).expect("music tracks file is json")
}

#[test]
fn collect_music_track_ids_skips_non_audio_and_non_file_items_and_dedupes() {
    let stream_audio =
        genre_item("stream1", "Jazz Stream", "http://example.com/jazz.mp3", PlaylistItemType::LocalAudio, "Jazz");
    let groups = vec![PlaylistGroup {
        id: 1,
        title: "Music".intern(),
        channels: vec![jazz_audio(), jazz_audio(), stream_audio, jazz_movie(), rock_audio()],
        xtream_cluster: XtreamCluster::Video,
    }];
    let mut expected = vec![
        tuliprox_library::library::track_id(JAZZ_PATH).to_string(),
        tuliprox_library::library::track_id(ROCK_PATH).to_string(),
    ];
    expected.sort();
    assert_eq!(collect_music_track_ids(&groups), expected);
}

#[test]
fn collect_music_track_ids_uses_the_frozen_input_url_when_url_was_rewritten() {
    let mut rewritten = jazz_audio();
    rewritten.header.input_url = format!("file://{JAZZ_PATH}").intern();
    rewritten.header.url = "https://cdn.example/rewritten.mp3".intern();
    let groups = vec![PlaylistGroup {
        id: 1,
        title: "Music".intern(),
        channels: vec![rewritten],
        xtream_cluster: XtreamCluster::Video,
    }];
    assert_eq!(collect_music_track_ids(&groups), vec![tuliprox_library::library::track_id(JAZZ_PATH).to_string()]);
}

#[tokio::test]
async fn music_tracks_survive_a_target_mapping_that_rewrites_url() {
    let (_temp, result, music_file) = run_music_target(
        vec![jazz_audio(), rock_audio()],
        None,
        Some(r#"@url = "https://cdn.example/rewritten.mp3""#),
        false,
        m3u_output("output.m3u"),
    )
    .await;
    assert!(result.is_ok(), "finalize must succeed: {result:?}");
    let value = read_music_file(&music_file);
    let mut expected = vec![
        tuliprox_library::library::track_id(JAZZ_PATH).to_string(),
        tuliprox_library::library::track_id(ROCK_PATH).to_string(),
    ];
    expected.sort();
    assert_eq!(value["track_ids"], serde_json::to_value(expected).expect("expected ids serialize"));
}

#[tokio::test]
async fn music_tracks_persist_exactly_the_local_audio_ids_surviving_the_target_filter() {
    let stream_audio =
        genre_item("stream1", "Jazz Stream", "http://example.com/jazz.mp3", PlaylistItemType::LocalAudio, "Jazz");
    let (_temp, result, music_file) = run_music_target(
        vec![jazz_audio(), rock_audio(), jazz_movie(), stream_audio],
        Some(r#"Genre ~ "Jazz""#),
        None,
        false,
        m3u_output("output.m3u"),
    )
    .await;
    assert!(result.is_ok(), "finalize must succeed: {result:?}");
    let value = read_music_file(&music_file);
    assert_eq!(value["version"], 1);
    assert_eq!(value["track_ids"], serde_json::json!([tuliprox_library::library::track_id(JAZZ_PATH).to_string()]));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&music_file).expect("music file metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[tokio::test]
async fn music_tracks_persist_an_empty_set_when_no_local_audio_survives() {
    let (_temp, result, music_file) = run_music_target(
        vec![rock_audio(), jazz_movie()],
        Some(r#"Genre ~ "Jazz""#),
        None,
        false,
        m3u_output("output.m3u"),
    )
    .await;
    assert!(result.is_ok(), "finalize must succeed: {result:?}");
    let value = read_music_file(&music_file);
    assert_eq!(value["version"], 1);
    assert_eq!(value["track_ids"], serde_json::json!([]));
}

#[tokio::test]
async fn subsonic_only_target_persists_its_music_tracks() {
    let (_temp, result, music_file) = run_music_target(
        vec![jazz_audio(), rock_audio(), jazz_movie()],
        None,
        None,
        false,
        tuliprox_core::model::TargetOutput::Subsonic(tuliprox_core::model::SubsonicTargetOutput::default()),
    )
    .await;
    assert!(result.is_ok(), "finalize must succeed for a subsonic-only target: {result:?}");
    let value = read_music_file(&music_file);
    let mut expected = vec![
        tuliprox_library::library::track_id(JAZZ_PATH).to_string(),
        tuliprox_library::library::track_id(ROCK_PATH).to_string(),
    ];
    expected.sort();
    assert_eq!(value["track_ids"], serde_json::to_value(expected).expect("expected ids serialize"));
}

#[tokio::test]
async fn music_tracks_are_not_written_when_the_run_fails() {
    let (_temp, result, music_file) =
        run_music_target(vec![jazz_audio()], None, None, true, m3u_output("blocker/output.m3u")).await;
    assert!(result.is_err(), "finalize must fail when the output cannot be published");
    assert!(!music_file.exists(), "a failed run writes no music catalog");
}
