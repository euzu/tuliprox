use super::{super::xtream_player_api_inner, response_body_text, short_epg_live_item};
use crate::{
    api::{
        endpoints::list_etag::ListRequest,
        model::{create_test_app_state, AppState, UserApiRequest},
    },
    auth::Fingerprint,
    model::{ApiProxyConfig, Config, ConfigInput, ConfigSource, SourcesConfig},
    repository::{get_collection_path, xtream_get_file_path, xtream_get_storage_path, BPlusTree},
};
use axum::{
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use shared::{
    model::{
        ApiProxyConfigDto, ApiProxyServerInfoDto, PlayerFeaturesDto, PlayerRecordingLevel, ProxyUserCredentialsDto,
        TargetUserDto, XtreamCluster,
    },
    utils::Internable,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tempfile::{tempdir, TempDir};

pub(super) struct ListEtagEnv {
    pub(super) dir: TempDir,
    pub(super) app_state: Arc<AppState>,
    pub(super) live_db: PathBuf,
}

fn test_api_proxy() -> ApiProxyConfig {
    let dto = ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: "default".to_string(),
            protocol: "http".to_string(),
            host: "127.0.0.1".to_string(),
            port: Some("8901".to_string()),
            timezone: "UTC".to_string(),
            message: "test".to_string(),
            path: None,
        }],
        user: vec![TargetUserDto {
            target: "main".to_string(),
            credentials: vec![
                ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    max_connections: 10,
                    player_features: Some(PlayerFeaturesDto {
                        recording: Some(PlayerRecordingLevel::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ProxyUserCredentialsDto {
                    username: "carol".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    max_connections: 10,
                    player_features: Some(PlayerFeaturesDto {
                        recording: Some(PlayerRecordingLevel::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            ],
        }],
        ..Default::default()
    };
    let mut api_proxy = ApiProxyConfig::from(&dto);
    for target_user in &mut api_proxy.user {
        for credential in &mut target_user.credentials {
            Arc::make_mut(credential).resolve_plan(&std::collections::HashMap::new());
        }
    }
    api_proxy
}

fn backdate(path: &Path) {
    let file = std::fs::File::options().write(true).open(path).expect("open for times");
    let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3600));
    file.set_times(times).expect("set times");
}

fn write_live_db(env: &ListEtagEnv, name: &str) {
    let mut item = short_epg_live_item();
    item.name = name.intern();
    item.title = name.intern();
    let mut tree = BPlusTree::new();
    tree.insert(item.virtual_id.get(), item);
    tree.store(&env.live_db).expect("store live db");
    backdate(&env.live_db);
}

pub(super) fn env() -> ListEtagEnv {
    let dir = tempdir().expect("temp dir");
    let storage_dir = dir.path().join("storage");
    let user_config_dir = dir.path().join("user_config");
    std::fs::create_dir_all(&storage_dir).expect("storage dir");
    std::fs::create_dir_all(&user_config_dir).expect("user config dir");
    let config = Config {
        storage_dir: storage_dir.to_string_lossy().into_owned(),
        user_config_dir: Some(user_config_dir.to_string_lossy().into_owned()),
        ..Config::default()
    };
    let app_state = create_test_app_state(config);
    app_state.app_config.set_api_proxy(test_api_proxy()).expect("api proxy");

    let mut target = super::short_epg_target();
    target.name = "main".to_string();
    target.use_memory_cache = false;
    let target = Arc::new(target);

    let input = Arc::new(ConfigInput { id: 1, name: "strong".intern(), enabled: true, ..ConfigInput::default() });
    let sources = SourcesConfig {
        inputs: vec![Arc::clone(&input)],
        sources: vec![ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![Arc::clone(&target)] }],
        ..SourcesConfig::default()
    };
    app_state.app_config.sources.store(Arc::new(sources));

    let storage = xtream_get_storage_path(&app_state.app_config.config.load(), "main").expect("xtream storage");
    std::fs::create_dir_all(&storage).expect("xtream storage dir");
    let live_db = xtream_get_file_path(&storage, XtreamCluster::Live);
    let category_file = get_collection_path(&storage, "cat_live");
    std::fs::write(&category_file, r#"[{"category_id":"1","category_name":"Sports","parent_id":0}]"#)
        .expect("category file");
    backdate(&category_file);

    let env = ListEtagEnv { dir, app_state, live_db };
    write_live_db(&env, "Channel One");
    env
}

async fn call(
    env: &ListEtagEnv,
    action: &str,
    username: &str,
    password: &str,
    category_id: Option<&str>,
    etag: Option<&str>,
    allow_not_modified: bool,
) -> Response {
    let mut request = UserApiRequest {
        username: username.to_string(),
        password: password.to_string(),
        action: action.to_string(),
        ..UserApiRequest::default()
    };
    if let Some(category_id) = category_id {
        request.category_id = category_id.to_string();
    }
    let mut headers = HeaderMap::new();
    if let Some(etag) = etag {
        headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).expect("etag header value"));
    }
    let fingerprint =
        Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), "127.0.0.1:5001".parse().expect("addr"));
    let conditional = allow_not_modified.then_some(&headers);
    let list_request = ListRequest::new(&env.app_state.list_etag, &env.app_state.app_config, conditional);
    xtream_player_api_inner(&fingerprint, request, &env.app_state, &list_request).await.into_response()
}

fn etag_of(response: &Response) -> String {
    response.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string()
}

#[tokio::test]
async fn unchanged_live_list_answers_304_without_a_body() {
    let env = env();
    let first = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    assert_eq!(first.status(), StatusCode::OK);
    let etag = etag_of(&first);
    assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
    assert_eq!(first.headers().get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()), Some("private, no-cache"));
    let body = response_body_text(first).await.expect("body text");
    assert!(body.contains("Channel One"), "{body}");

    let second = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, Some(&etag), true).await;
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(etag_of(&second), etag);
    assert_eq!(response_body_text(second).await.expect("body text"), "");
}

#[tokio::test]
async fn changed_playlist_bouquet_and_config_answer_200_with_a_new_tag() {
    let env = env();
    let first = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    let first_etag = etag_of(&first);

    write_live_db(&env, "Channel Two");
    let after_playlist =
        call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, Some(&first_etag), true).await;
    assert_eq!(after_playlist.status(), StatusCode::OK);
    let playlist_etag = etag_of(&after_playlist);
    assert_ne!(playlist_etag, first_etag);
    assert!(response_body_text(after_playlist).await.expect("body text").contains("Channel Two"));

    let user_dir = env.dir.path().join("user_config").join("alice");
    std::fs::create_dir_all(&user_dir).expect("user dir");
    let bouquet = user_dir.join("xtream_live_bouquet.json");
    std::fs::write(&bouquet, r#"[{"id":9,"name":"News"}]"#).expect("bouquet file");
    backdate(&bouquet);
    let after_bouquet =
        call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, Some(&playlist_etag), true).await;
    assert_eq!(after_bouquet.status(), StatusCode::OK);
    assert_ne!(etag_of(&after_bouquet), playlist_etag);

    let sources = (*env.app_state.app_config.sources.load_full()).clone();
    env.app_state.app_config.sources.store(Arc::new(sources));
    let current = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "carol", "pass", None, None, true).await;
    let carol_etag = etag_of(&current);
    let sources = (*env.app_state.app_config.sources.load_full()).clone();
    env.app_state.app_config.sources.store(Arc::new(sources));
    let after_config =
        call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "carol", "pass", None, Some(&carol_etag), true).await;
    assert_eq!(after_config.status(), StatusCode::OK);
    assert_ne!(etag_of(&after_config), carol_etag);
}

#[tokio::test]
async fn tags_differ_per_user_and_category_but_not_across_an_unchanged_repeat() {
    let env = env();
    let alice = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    let alice_etag = etag_of(&alice);
    let carol = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "carol", "pass", None, None, true).await;
    assert_ne!(etag_of(&carol), alice_etag);

    let categorized =
        call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", Some("1"), None, true).await;
    assert_eq!(categorized.status(), StatusCode::OK);
    let categorized_etag = etag_of(&categorized);
    assert_ne!(categorized_etag, alice_etag);

    let repeat =
        call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", Some("1"), Some(&categorized_etag), true)
            .await;
    assert_eq!(repeat.status(), StatusCode::NOT_MODIFIED);
}

#[tokio::test]
async fn wrong_password_and_post_never_answer_304() {
    let env = env();
    let first = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    let etag = etag_of(&first);

    let wrong = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "wrong", None, Some(&etag), true).await;
    assert_ne!(wrong.status(), StatusCode::NOT_MODIFIED);
    assert_ne!(wrong.status(), StatusCode::OK);

    let posted = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, Some(&etag), false).await;
    assert_eq!(posted.status(), StatusCode::OK);
    assert_eq!(etag_of(&posted), etag);
}

#[tokio::test]
async fn a_just_changed_playlist_gets_no_tag() {
    let env = env();
    let mut item = short_epg_live_item();
    item.name = "Fresh Channel".intern();
    let mut tree = BPlusTree::new();
    tree.insert(item.virtual_id.get(), item);
    tree.store(&env.live_db).expect("store live db");
    let response = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get(header::ETAG), None);
}

#[tokio::test]
async fn live_categories_answer_304_and_a_category_order_change_answers_200() {
    let env = env();
    let first = call(&env, crate::model::XC_ACTION_GET_LIVE_CATEGORIES, "alice", "pass", None, None, true).await;
    assert_eq!(first.status(), StatusCode::OK);
    let etag = etag_of(&first);
    assert!(response_body_text(first).await.expect("body text").contains("Sports"));

    let repeat =
        call(&env, crate::model::XC_ACTION_GET_LIVE_CATEGORIES, "alice", "pass", None, Some(&etag), true).await;
    assert_eq!(repeat.status(), StatusCode::NOT_MODIFIED);

    let user_dir = env.dir.path().join("user_config").join("alice");
    std::fs::create_dir_all(&user_dir).expect("user dir");
    let order = user_dir.join("xtream_category_order.json");
    std::fs::write(&order, r#"{"live":{"mode":"asc"}}"#).expect("order file");
    backdate(&order);
    let after_order =
        call(&env, crate::model::XC_ACTION_GET_LIVE_CATEGORIES, "alice", "pass", None, Some(&etag), true).await;
    assert_eq!(after_order.status(), StatusCode::OK);
    assert_ne!(etag_of(&after_order), etag);
}

#[tokio::test]
async fn the_304_answer_does_not_read_the_database() {
    let env = env();
    let first = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, None, true).await;
    let etag = etag_of(&first);
    // Broken content under the old stamps: only an answer built from the database would notice it.
    let metadata = std::fs::metadata(&env.live_db).expect("metadata");
    let length = usize::try_from(metadata.len()).expect("length");
    // Written over the old bytes: the first answer can still read the mapped file, and that must not shrink.
    let mut file = std::fs::File::options().write(true).open(&env.live_db).expect("open db");
    std::io::Write::write_all(&mut file, &vec![0xFF_u8; length]).expect("break db");
    file.set_modified(metadata.modified().expect("mtime")).expect("restore mtime");
    let second = call(&env, crate::model::XC_ACTION_GET_LIVE_STREAMS, "alice", "pass", None, Some(&etag), true).await;
    assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(response_body_text(second).await.expect("body text"), "");
}
