use super::super::routes::v1_api_config_register;
use axum::http::StatusCode;
use shared::model::{ApiProxyConfigDto, ApiProxyServerInfoDto, TargetUserDto};
use std::sync::Arc;

#[tokio::test]
async fn public_api_proxy_config_keeps_servers_and_users_for_the_web_ui() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tempfile::TempDir;
    use tower::ServiceExt;

    let temp_dir = TempDir::new().unwrap();
    let api_proxy_file = temp_dir.path().join("api-proxy.yml");
    let stored = ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: "default".to_string(),
            protocol: "http".to_string(),
            host: "localhost".to_string(),
            ..ApiProxyServerInfoDto::default()
        }],
        user: vec![TargetUserDto { target: "target-a".to_string(), credentials: vec![] }],
        ..ApiProxyConfigDto::default()
    };
    tokio::fs::write(&api_proxy_file, serde_saphyr::to_string(&stored).unwrap()).await.unwrap();

    let app_state = crate::api::model::create_test_app_state(crate::model::Config::default());
    let mut paths = app_state.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp_dir.path().to_string_lossy().to_string();
    paths.api_proxy_file_path = api_proxy_file.to_string_lossy().to_string();
    app_state.app_config.paths.store(Arc::new(paths));

    // Auth is disabled, so the Web UI router serves `/config/apiproxy` from the public handler.
    let router = v1_api_config_register(axum::routing::Router::new()).with_state(Arc::clone(&app_state));
    let response =
        router.oneshot(Request::builder().uri("/config/apiproxy").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let returned: ApiProxyConfigDto = serde_json::from_slice(&body).unwrap();
    assert_eq!(returned.server.len(), 1);
    assert_eq!(returned.server[0].name, "default");
    assert_eq!(returned.user.len(), 1);
}

#[tokio::test]
async fn api_proxy_reload_with_unreadable_user_db_keeps_published_users_and_music_state(
) -> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        api::{config_file::ConfigFile, model::create_test_app_state},
        model::Config,
    };
    use shared::model::{ProxyUserCredentialsDto, TargetUserDto};

    let dir = tempfile::tempdir()?;
    let api_proxy_file = dir.path().join("api-proxy.yml");
    std::fs::write(
            &api_proxy_file,
            "server:\n  - name: main\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: main\n    credentials:\n      - username: alice\n        password: alicepass\n",
        )?;
    std::fs::write(dir.path().join("source.yml"), "inputs: []\nsources: []\n")?;
    std::fs::write(dir.path().join("api_user.db"), b"garbage bytes that are not a user database".repeat(64))?;

    let app_state = create_test_app_state(Config {
        storage_dir: dir.path().join("storage").to_string_lossy().into_owned(),
        backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    });
    {
        let mut paths = (**app_state.app_config.paths.load()).clone();
        paths.config_path = dir.path().to_string_lossy().into_owned();
        paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
        paths.sources_file_path = dir.path().join("source.yml").to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
    }
    let published_dto = ApiProxyConfigDto {
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "alicepass".to_string(),
                    music_id: Some("alice-id".to_string()),
                    ..Default::default()
                },
                ProxyUserCredentialsDto {
                    username: "bob".to_string(),
                    password: "bobpass".to_string(),
                    music_id: Some("bob-id".to_string()),
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    };
    app_state.app_config.set_api_proxy(crate::model::ApiProxyConfig::from(&published_dto))?;
    app_state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id")), ("bob", Some("bob-id"))]);
    app_state
        .subsonic_users
        .update("music:bob-id", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await?;
    app_state.subsonic_users.flush_user("music:bob-id").await?;

    let result = ConfigFile::ApiProxy.reload(&api_proxy_file, &app_state).await;

    assert!(result.is_err(), "reload must fail on an unreadable user db: {result:?}");
    let published = app_state.app_config.api_proxy.load();
    let mut usernames: Vec<String> = published
        .as_ref()
        .map(|config| {
            config.user.iter().flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone())).collect()
        })
        .unwrap_or_default();
    usernames.sort();
    assert_eq!(usernames, vec!["alice".to_string(), "bob".to_string()]);
    let kept = app_state.subsonic_users.snapshot("music:bob-id").await?;
    assert_eq!(kept.starred.get("song-1"), Some(&100), "bob music state stays after a rejected reload");
    Ok(())
}
