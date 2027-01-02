use super::{
    super::{
        main_config::{apply_config_filters, compile_config_filters, get_config_common, save_config_main},
        revision::read_file_revision,
        secrets::{restore_written_filters, restore_written_plugin_lists},
    },
    app_state, assert_sources_unchanged, config_endpoint_app, config_endpoint_body, CONFIG_ENDPOINT_SOURCE_YAML,
    CONFIG_ENDPOINT_VALID_MAPPING,
};
use crate::api::config_file::ConfigFile;
use axum::http::StatusCode;
use shared::{
    model::{AppConfigDto, ConfigDto, Permission, PermissionSet},
    utils::{HEADER_CONFIG_SOURCES_REVISION, HEADER_IF_MATCH},
};
use std::sync::Arc;

#[test]
fn config_page_save_keeps_the_written_plugin_lists() {
    use shared::model::{PluginEntryDto, PluginRepositoryDto, PluginsConfigDto};
    let repository = |url: &str| PluginRepositoryDto {
        id: "community".to_string(),
        name: "Community".to_string(),
        url: url.to_string(),
        enabled: true,
    };
    let written = ConfigDto {
        plugins: Some(PluginsConfigDto {
            repositories: vec![repository("${env:TP_MARKET_URL}")],
            plugins: vec![PluginEntryDto::new("demo-plugin")],
            ..PluginsConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    // The page copy: resolved url, no entries, and a core field the page did edit.
    let mut incoming = ConfigDto {
        plugins: Some(PluginsConfigDto {
            enabled: true,
            repositories: vec![repository("https://resolved.test/m.json")],
            ..PluginsConfigDto::default()
        }),
        ..ConfigDto::default()
    };
    restore_written_plugin_lists(&mut incoming, &written);
    let plugins = incoming.plugins.unwrap();
    assert!(plugins.enabled);
    assert_eq!(plugins.repositories, vec![repository("${env:TP_MARKET_URL}")]);
    assert_eq!(plugins.plugins.len(), 1);

    let mut without_block = ConfigDto::default();
    restore_written_plugin_lists(&mut without_block, &written);
    assert_eq!(without_block.plugins.unwrap().repositories.len(), 1);

    let mut untouched = ConfigDto::default();
    restore_written_plugin_lists(&mut untouched, &ConfigDto::default());
    assert!(untouched.plugins.is_none());
}

#[tokio::test]
async fn origin_target_duration_config_saves_reloads_and_rejects_invalid_values() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{HlsCacheConfigDto, ReverseProxyConfigDto, Secs};
    use tower::ServiceExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("config.yml");
    let hls_cache = HlsCacheConfigDto {
        cache_path: Some(temp.path().join("hls-cache").to_string_lossy().into_owned()),
        ..HlsCacheConfigDto::default()
    };
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&ReverseProxyConfigDto {
            hls_cache: Some(hls_cache.clone()),
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let mut dto = ConfigDto::default();
    dto.api.host = "127.0.0.1".to_string();
    dto.api.port = 18941;
    dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
    dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
    dto.reverse_proxy = Some(ReverseProxyConfigDto {
        hls_cache: Some(hls_cache),
        rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
        ..Default::default()
    });
    tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
    assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), Secs::new(0));
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    for value in [6, 0, -1] {
        let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let mut body = serde_json::to_value(&dto).unwrap();
        body["reverse_proxy"]["hls_cache"]["min_origin_target_duration_secs"] = serde_json::json!(value);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if value >= 0 {
            let expected = Secs::new(u64::try_from(value).unwrap());
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
            let stored: ConfigDto = serde_saphyr::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
            assert_eq!(stored.reverse_proxy.unwrap().hls_cache.unwrap().min_origin_target_duration_secs, expected);
            assert_eq!(
                app.hls.proxy.min_origin_target_duration_secs(),
                expected,
                "save applies preference without restart or general hot reload"
            );
            assert_eq!(
                app.app_config
                    .config
                    .load()
                    .reverse_proxy
                    .as_ref()
                    .unwrap()
                    .hls_cache
                    .as_ref()
                    .unwrap()
                    .min_origin_target_duration_secs,
                expected
            );
            ConfigFile::Config.reload(&file, &app).await.unwrap();
            assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), expected);
        } else {
            assert!(status.is_client_error(), "{status}");
            assert!(String::from_utf8_lossy(&bytes).contains("min_origin_target_duration_secs"));
            assert_eq!(tokio::fs::read(&file).await.unwrap(), before);
            assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), Secs::new(0));
        }
    }
    assert_origin_timeout_config_contract(&app, &file, &dto, &router).await;
}

#[tokio::test]
async fn save_config_main_rejects_an_invalid_subsonic_block_before_writing() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("config.yml");
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let mut dto = ConfigDto::default();
    dto.api.host = "127.0.0.1".to_string();
    dto.api.port = 18942;
    dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
    dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
    tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
    let before = tokio::fs::read(&file).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));

    let mut body = serde_json::to_value(&dto).unwrap();
    body["subsonic"] = serde_json::json!({ "enabled": true, "max_transcodes": 0 });
    let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "a zero transcode cap must answer 400");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("max_transcodes"), "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "the invalid config must not be written");
}

#[tokio::test]
async fn save_config_main_rejects_web_player_zero_max_streams_and_drops_empty_section() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("config.yml");
    let config = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(config);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));
    let mut dto = ConfigDto::default();
    dto.api.host = "127.0.0.1".to_string();
    dto.api.port = 18943;
    dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
    dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
    tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
    let before = tokio::fs::read(&file).await.unwrap();
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));

    let mut body = serde_json::to_value(&dto).unwrap();
    body["web_player"] = serde_json::json!({ "max_streams": 0, "max_conversions": 2 });
    let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST, "max_streams 0 must answer 400");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("max_streams"), "{}", String::from_utf8_lossy(&bytes));
    assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "invalid config must not be written");

    let mut default_body = serde_json::to_value(&dto).unwrap();
    default_body["web_player"] = serde_json::json!({ "max_streams": 10, "max_conversions": 2 });
    let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
    let ok_response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&default_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ok_response.status(), StatusCode::OK);
    let written = tokio::fs::read_to_string(&file).await.unwrap();
    assert!(!written.contains("web_player"), "default web_player section must not be written: {written}");
}

async fn assert_origin_timeout_config_contract(
    app: &Arc<crate::api::model::AppState>,
    file: &std::path::Path,
    dto: &ConfigDto,
    router: &axum::Router,
) {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let existing_worker_policy = app.hls.proxy.segment_worker_pool().policy();
    let frozen = existing_worker_policy.segment_timeout_ms(Some(2));
    for value in [
        serde_json::json!(2700),
        serde_json::json!("AUTO"),
        serde_json::json!("auto"),
        serde_json::json!(0),
        serde_json::json!(-1),
        serde_json::json!(1.5),
        serde_json::Value::Null,
        serde_json::json!("unknown"),
    ] {
        let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let before_runtime = existing_worker_policy.timeouts.config();
        let mut body = serde_json::to_value(dto).unwrap();
        body["reverse_proxy"]["hls_cache"]["origin_segment_timeout_ms"] = value.clone();
        body["reverse_proxy"]["hls_cache"]["origin_manifest_timeout_ms"] = serde_json::json!(8000);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if value == serde_json::json!(2700) || value == serde_json::json!("AUTO") || value == serde_json::json!("auto")
        {
            assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
            let expected = if value.is_number() { 2700 } else { 12000 };
            assert_eq!(existing_worker_policy.segment_timeout_ms(Some(12)), expected);
            assert_eq!(existing_worker_policy.manifest_timeout_ms(), 8000);
            let stored: ConfigDto = serde_saphyr::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
            let saved = stored.reverse_proxy.unwrap().hls_cache.unwrap();
            assert_eq!(saved.origin_segment_timeout_ms, existing_worker_policy.timeouts.config().segment);
            assert_eq!(saved.origin_manifest_timeout_ms.get(), 8000);
        } else {
            assert!(status.is_client_error(), "{status}");
            assert!(String::from_utf8_lossy(&bytes).contains("origin_segment_timeout_ms"));
            assert_eq!(tokio::fs::read(&file).await.unwrap(), before);
            assert_eq!(existing_worker_policy.timeouts.config(), before_runtime);
        }
    }
    assert_eq!(frozen, 2000);
}

#[tokio::test]
async fn config_scope_revision_requires_matching_inputs_and_membership() {
    use axum::body::to_bytes;
    use shared::utils::HEADER_PLAYLIST_SCOPE_REVISION;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_string_lossy().into_owned();
    let config_path = dir.path().join("config.yml");
    let sources_path = dir.path().join("source.yml");
    let batch_path = dir.path().join("batch.csv");
    tokio::fs::write(&config_path, "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
    tokio::fs::write(
        &batch_path,
        "#name;url;max_connections;priority;enabled\naccount;http://example.com/batch.m3u;1;0;true\n",
    )
    .await
    .unwrap();
    let displayed = serde_json::json!({
        "inputs": [
            {"name": "batch", "type": "m3u_batch", "url": format!("batch://{}", batch_path.display())},
            {"name": "a", "type": "m3u", "url": "http://example.com/a.m3u"},
            {"name": "b", "type": "m3u", "url": "http://example.com/b.m3u"}
        ],
        "sources": [{"inputs": ["batch", "a"], "targets": [{
            "name": "target", "filter": "Name ~ \".*\"", "output": [{"type": "m3u", "filename": "target.m3u"}]
        }]}]
    });
    tokio::fs::write(&sources_path, displayed.to_string()).await.unwrap();
    let app = crate::api::model::create_test_app_state(crate::model::Config::default());
    let mut paths = (*app.app_config.paths.load_full()).clone();
    paths.home_path.clone_from(&root);
    paths.config_path.clone_from(&root);
    paths.storage_path = root;
    paths.config_file_path = config_path.to_string_lossy().into_owned();
    paths.sources_file_path = sources_path.to_string_lossy().into_owned();
    paths.api_proxy_file_path = dir.path().join("api-proxy.yml").to_string_lossy().into_owned();
    let initial = crate::config_loader::read_initial_app_config(&mut paths, true, false, false).await.unwrap();
    app.app_config.paths.store(Arc::new(paths));
    app.app_config.sources.store(initial.sources.load_full());

    let revision = || app.app_config.sources.load().playlist_update_scope().revision();
    let startup_revision = revision();
    let response = get_config_common(&app, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[HEADER_PLAYLIST_SCOPE_REVISION], startup_revision);

    ConfigFile::load_sources(&app).await.unwrap();
    let reloaded_revision = revision();
    assert_ne!(startup_revision, reloaded_revision, "fixture must cover both batch ID allocations");
    let permissions = Some(PermissionSet::from(Permission::PlaylistRead));
    let response = get_config_common(&app, permissions).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[HEADER_PLAYLIST_SCOPE_REVISION], reloaded_revision);
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: AppConfigDto = serde_json::from_slice(&body).unwrap();
    assert_eq!(body.sources.inputs.len(), 0);
    assert_eq!(body.sources.sources[0].targets[0].name, "target");

    let mut reordered = displayed.clone();
    reordered["inputs"].as_array_mut().unwrap().swap(1, 2);
    let mut reassigned = displayed;
    reassigned["sources"][0]["inputs"][1] = serde_json::json!("b");
    for changed in [reordered, reassigned] {
        tokio::fs::write(&sources_path, changed.to_string()).await.unwrap();
        let response = get_config_common(&app, permissions).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key(HEADER_PLAYLIST_SCOPE_REVISION));
        assert!(response.headers().contains_key(HEADER_CONFIG_SOURCES_REVISION));
    }
}

#[tokio::test]
async fn config_endpoint_tolerates_broken_mapping_files() {
    let dir = tempfile::tempdir().unwrap();
    let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
    let mapping_path = dir.path().join("mapping.yml");
    let broken_mapper =
            "mappings:\n  mapping:\n    - id: broken\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Name =\n";
    for (label, bytes) in [
        ("broken YAML", "mappings:\n  mapping:\n    - id: \"sports\n".as_bytes().to_vec()),
        ("broken mapper script", broken_mapper.as_bytes().to_vec()),
        ("invalid UTF-8", vec![0xff, 0xfe, 0x00, 0x61]),
    ] {
        tokio::fs::write(&mapping_path, &bytes).await.unwrap();
        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{label} must not lock the Web UI");
        assert!(body["mappings"].is_null(), "{label} must answer with mappings null: {body}");
        assert_sources_unchanged(&body);
    }
}

#[tokio::test]
async fn a_filter_of_the_main_config_is_checked_with_the_templates() {
    let dir = tempfile::tempdir().unwrap();
    let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
    let template = "templates:\n  - name: WANTED\n    value: Movies\n";
    tokio::fs::write(dir.path().join("template.yml"), template).await.unwrap();
    for (filter, accepted) in [
        ("Group = \"!WANTED!\"", true),
        ("Group = \"!MISSING!\"", false),
        ("Group = ", false),
        ("plugin.other.is_match()", false),
    ] {
        let filter = Some(filter.to_string());
        let player = shared::model::WebPlayerConfigDto { progress_filter: filter.clone(), ..Default::default() };
        let cfg = ConfigDto { web_player: Some(player), ..Default::default() };
        assert_eq!(compile_config_filters(&app, &cfg).await.is_ok(), accepted, "{filter:?}");
        let history = shared::model::StreamHistoryConfigDto { filter: filter.clone(), ..Default::default() };
        let proxy = shared::model::ReverseProxyConfigDto { stream_history: Some(history), ..Default::default() };
        let cfg = ConfigDto { reverse_proxy: Some(proxy), ..Default::default() };
        assert_eq!(compile_config_filters(&app, &cfg).await.is_ok(), accepted, "{filter:?}");
    }
}

#[tokio::test]
async fn a_saved_filter_counts_without_a_reload() {
    std::env::set_var("TULIPROX_TEST_FILTER_GROUP", "Movies");
    let dir = tempfile::tempdir().unwrap();
    let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
    let config = |filter: Option<&str>| {
        let player =
            shared::model::WebPlayerConfigDto { progress_filter: filter.map(str::to_string), ..Default::default() };
        ConfigDto { web_player: Some(player), ..Default::default() }
    };
    let live = || app.app_config.config.load().web_player.as_ref().and_then(|p| p.progress_filter_text.clone());

    let sent = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\""));
    apply_config_filters(&app, &compile_config_filters(&app, &sent).await.unwrap());
    assert_eq!(live().as_deref(), Some("Group = \"Movies\""));
    assert!(app.app_config.config.load().web_player.as_ref().unwrap().progress_filter.is_some());

    // The page gets the reference back, not the value.
    let mut read = config(Some("Group = \"Movies\""));
    restore_written_filters(&mut read, &sent);
    assert_eq!(read, sent);
    // A block text of the file ends with a line break, which reading cuts off.
    let block = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\"\n"));
    let mut read = config(Some("Group = \"Movies\""));
    restore_written_filters(&mut read, &block);
    assert_eq!(read, block);
    let mut edited = config(Some("Group = \"Series\""));
    restore_written_filters(&mut edited, &sent);
    assert_eq!(edited, config(Some("Group = \"Series\"")), "an edit stays");
    let mut read = config(Some("Group = \"Movies\""));
    restore_written_filters(&mut read, &config(Some("Group = \"Movies\"")));
    assert_eq!(read, config(Some("Group = \"Movies\"")));

    let broken = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\" AND Group ~ \"[\""));
    let message = compile_config_filters(&app, &broken).await.unwrap_err().to_string();
    assert!(!message.contains("Movies"), "{message}");

    apply_config_filters(&app, &compile_config_filters(&app, &config(None)).await.unwrap());
    assert_eq!(live(), None);
    assert!(app.app_config.config.load().web_player.as_ref().unwrap().progress_filter.is_none());
}

#[tokio::test]
async fn config_endpoint_returns_mappings_for_a_valid_mapping_file() {
    let dir = tempfile::tempdir().unwrap();
    let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
    tokio::fs::write(dir.path().join("mapping.yml"), CONFIG_ENDPOINT_VALID_MAPPING).await.unwrap();
    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["mappings"]["mappings"]["mapping"][0]["id"], "sports");
    assert_sources_unchanged(&body);
}

#[tokio::test]
async fn config_endpoint_tolerates_broken_mapping_file_with_source_templates() {
    let dir = tempfile::tempdir().unwrap();
    let source_yaml = "templates:\n  - name: source_group\n    value: \"!mapping_group!\"\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \"!source_group!\"'\n        output:\n          - type: m3u\n";
    let app = config_endpoint_app(dir.path(), source_yaml).await;
    let broken_mapping =
        "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: \"sports\n";
    tokio::fs::write(dir.path().join("mapping.yml"), broken_mapping).await.unwrap();
    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "a source template from the broken mapping file must not lock the Web UI");
    assert!(body["mappings"].is_null(), "mappings must be null: {body}");
    assert_sources_unchanged(&body);
}

#[tokio::test]
async fn a_main_save_repairs_a_broken_config_file() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    std::env::set_var("REPAIR_BOT", "repair-bot-token");
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\nmessaging:\n  telegram:\n    bot_token: ${{env:REPAIR_BOT}}\n    chat_ids: [\"1\"]\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
    tokio::fs::write(&config_file, &yaml).await.unwrap();
    tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);

    let (status, mut body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["config"]["reverse_proxy"] = serde_json::json!({"rewrite_secret": "0123456789abcdef0123456789abcdef"});
    body["config"]["messaging"] = serde_json::json!({"telegram": {"bot_token": "********", "chat_ids": ["1"]}});
    // The file breaks after the page was loaded; the save must still go
    // through and write the repaired values.
    let broken = yaml.replace("00112233445566778899aabbccddeeff", "short");
    tokio::fs::write(&config_file, broken).await.unwrap();

    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let revision = read_file_revision(config_file.to_str().unwrap()).await.unwrap();
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

    let text = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(text.contains("0123456789abcdef0123456789abcdef"), "repair not written: {text}");
    assert!(text.contains("${env:REPAIR_BOT}"), "bot reference lost: {text}");
    assert!(!text.contains("repair-bot-token"), "resolved token written: {text}");
    std::env::remove_var("REPAIR_BOT");
}
