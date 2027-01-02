mod api_proxy;
mod main_config;
mod permissions;
mod persisted_validation;
mod plans;
mod provider;
mod revision;
mod secrets;
mod sources_config;

use axum::http::StatusCode;
use std::sync::Arc;

pub(super) const CONFIG_ENDPOINT_SOURCE_YAML: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n";

pub(super) const CONFIG_ENDPOINT_VALID_MAPPING: &str =
        "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

pub(super) async fn config_endpoint_app(dir: &std::path::Path, source_yaml: &str) -> Arc<crate::api::model::AppState> {
    let root = dir.to_string_lossy().into_owned();
    tokio::fs::write(dir.join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
    tokio::fs::write(dir.join("source.yml"), source_yaml).await.unwrap();
    tokio::fs::write(dir.join("api-proxy.yml"), "").await.unwrap();
    let app = crate::api::model::create_test_app_state(crate::model::Config::default());
    let mut paths = (*app.app_config.paths.load_full()).clone();
    paths.home_path.clone_from(&root);
    paths.config_path.clone_from(&root);
    paths.storage_path = root;
    paths.config_file_path = dir.join("config.yml").to_string_lossy().into_owned();
    paths.sources_file_path = dir.join("source.yml").to_string_lossy().into_owned();
    paths.api_proxy_file_path = dir.join("api-proxy.yml").to_string_lossy().into_owned();
    paths.mapping_file_path = Some(dir.join("mapping.yml").to_string_lossy().into_owned());
    paths.template_file_path = Some(dir.join("template.yml").to_string_lossy().into_owned());
    app.app_config.paths.store(Arc::new(paths));
    app
}

pub(super) async fn config_endpoint_body(app: &Arc<crate::api::model::AppState>) -> (StatusCode, serde_json::Value) {
    use axum::body::to_bytes;
    let response = super::main_config::get_config_common(app, None).await;
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
}

pub(super) fn assert_sources_unchanged(body: &serde_json::Value) {
    assert_eq!(body["sources"]["inputs"][0]["name"], "demo");
    assert_eq!(body["sources"]["sources"][0]["targets"][0]["name"], "default");
}

pub(super) fn app_state(temp: &tempfile::TempDir, live: crate::model::Config) -> Arc<crate::api::model::AppState> {
    let app = crate::api::model::create_test_app_state(live);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = temp.path().join("config.yml").to_string_lossy().into_owned();
    paths.sources_file_path = temp.path().join("source.yml").to_string_lossy().into_owned();
    paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
    paths.template_file_path = Some(temp.path().join("template.yml").to_string_lossy().into_owned());
    paths.mapping_file_path = Some(temp.path().join("mapping.yml").to_string_lossy().into_owned());
    app.app_config.paths.store(Arc::new(paths));
    app
}
