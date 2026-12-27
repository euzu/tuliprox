use crate::{
    api::panel_api::sync_panel_api_for_input_on_boot,
    model::{Config, ConfigInput, PanelApiConfig, SourcesConfig},
};
use shared::model::{
    ConfigInputAliasDto, ConfigInputDto, InputType, PanelApiAliasPoolDto, PanelApiAliasPoolSizeDto,
    PanelApiAliasPoolSizeValue, PanelApiConfigDto, PanelApiProvisioningDto, PanelApiProvisioningMethod,
    PanelApiQueryParamDto, PanelApiQueryParametersDto, SourcesConfigDto,
};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
};

const ROOT_USER: &str = "root-user";
const ROOT_PASS: &str = "root-pass";
const FAR: i64 = 4_102_444_800;

fn now_ts() -> i64 { i64::try_from(jsonwebtoken::get_current_timestamp()).expect("current timestamp fits in i64") }

fn qparam(target: &str, key: &str) -> Option<String> {
    let query = target.split('?').nth(1)?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then(|| value.to_string())
    })
}

fn body_info(exp: Option<i64>) -> String {
    match exp {
        Some(value) => format!(r#"{{"status":true,"expire":"{value}"}}"#),
        None => r#"{"status":true}"#.to_string(),
    }
}

fn body_status(status: bool) -> String { format!(r#"{{"status":{status}}}"#) }

fn body_new(username: &str, password: &str) -> String {
    format!(r#"{{"status":true,"username":"{username}","password":"{password}"}}"#)
}

fn body_user_api(exp_date: Option<i64>, stamp_now: i64) -> String {
    let user_info = match exp_date {
        Some(value) => format!(r#""exp_date":{value}"#),
        None => r#""exp_date":null"#.to_string(),
    };
    format!(r#"{{"user_info":{{{user_info}}},"server_info":{{"timestamp_now":{stamp_now},"timezone":"UTC"}}}}"#)
}

struct MockPanel {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

async fn spawn_mock<F>(handler: F) -> MockPanel
where
    F: Fn(&str, usize) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock panel");
    let addr = listener.local_addr().expect("mock panel addr");
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let recorded = Arc::clone(&recorded);
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut chunk = [0_u8; 512];
                loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(count) => {
                            raw.extend_from_slice(&chunk[..count]);
                            if raw.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let head = String::from_utf8_lossy(&raw);
                let Some(target) = head.lines().next().and_then(|line| line.split_whitespace().nth(1)) else {
                    return;
                };
                let target = target.to_string();
                let occurrence = {
                    let mut locked = recorded.lock().expect("record requests");
                    let count = locked.iter().filter(|seen| *seen == &target).count();
                    locked.push(target.clone());
                    count
                };
                let (status, body) = handler(&target, occurrence);
                let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    MockPanel { addr, requests, task }
}

fn request_lines(mock: &MockPanel) -> Vec<String> { mock.requests.lock().expect("record requests").clone() }

fn p(key: &str, value: &str) -> PanelApiQueryParamDto {
    PanelApiQueryParamDto { key: Arc::from(key), value: Arc::from(value) }
}

fn panel_dto(addr: SocketAddr, ops: &[&str], offset: Option<&str>, pool_min: Option<u16>) -> PanelApiConfigDto {
    let has_op = |name: &str| ops.contains(&name);
    PanelApiConfigDto {
        enabled: true,
        url: format!("http://{addr}/panel"),
        api_key: Some(Arc::from("panel-key")),
        provisioning: PanelApiProvisioningDto {
            timeout_sec: 1,
            probe_interval_sec: 1,
            cooldown_sec: 0,
            method: PanelApiProvisioningMethod::Get,
            offset: offset.map(str::to_string),
        },
        query_parameter: PanelApiQueryParametersDto {
            client_info: vec![p("op", "info"), p("api_key", "auto"), p("username", "auto"), p("password", "auto")],
            client_renew: if has_op("renew") {
                vec![
                    p("op", "renew"),
                    p("type", "m3u"),
                    p("api_key", "auto"),
                    p("username", "auto"),
                    p("password", "auto"),
                ]
            } else {
                Vec::new()
            },
            client_new: if has_op("new") {
                vec![p("op", "new"), p("type", "m3u"), p("api_key", "auto")]
            } else {
                Vec::new()
            },
            client_adult_content: if has_op("adult") {
                vec![p("op", "adult"), p("api_key", "auto"), p("username", "auto"), p("password", "auto")]
            } else {
                Vec::new()
            },
            account_info: if has_op("credits") { vec![p("op", "credits"), p("api_key", "auto")] } else { Vec::new() },
        },
        alias_pool: pool_min.map(|min| PanelApiAliasPoolDto {
            size: Some(PanelApiAliasPoolSizeDto { min: Some(PanelApiAliasPoolSizeValue::Number(min)), max: None }),
            remove_expired: false,
        }),
        ..Default::default()
    }
}

fn t_user_api(username: &str, password: &str) -> String {
    format!("/player_api.php?username={username}&password={password}&action=account_info")
}

fn t_probe(username: &str, password: &str, action: &str) -> String {
    format!("/player_api.php?username={username}&password={password}&action={action}")
}

fn t_probes(username: &str, password: &str) -> Vec<String> {
    ["client_info", "get_live_categories", "get_series_categories", "get_vod_categories"]
        .iter()
        .map(|action| t_probe(username, password, action))
        .collect()
}

fn t_info(username: &str, password: &str) -> String {
    format!("/panel?op=info&api_key=panel-key&username={username}&password={password}")
}

fn t_renew(username: &str, password: &str) -> String {
    format!("/panel?op=renew&type=m3u&api_key=panel-key&username={username}&password={password}")
}

fn t_new() -> String { "/panel?op=new&type=m3u&api_key=panel-key".to_string() }

fn t_adult(username: &str, password: &str) -> String {
    format!("/panel?op=adult&api_key=panel-key&username={username}&password={password}")
}

fn t_credits() -> String { "/panel?op=credits&api_key=panel-key".to_string() }

fn alias_dto(name: &str, username: &str, password: &str, exp_date: Option<i64>) -> ConfigInputAliasDto {
    ConfigInputAliasDto {
        id: 0,
        name: Arc::from(name),
        url: "http://origin.example.test".to_string(),
        username: Some(username.to_string()),
        password: Some(password.to_string()),
        priority: 0,
        max_connections: 1,
        exp_date,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    }
}

fn input_dto(
    name: &str,
    origin: &str,
    has_root: bool,
    root_exp: Option<i64>,
    aliases: Vec<ConfigInputAliasDto>,
    panel: PanelApiConfigDto,
) -> SourcesConfigDto {
    SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from(name),
            input_type: InputType::Xtream,
            url: origin.to_string(),
            username: has_root.then(|| ROOT_USER.to_string()),
            password: has_root.then(|| ROOT_PASS.to_string()),
            exp_date: root_exp,
            aliases: (!aliases.is_empty()).then_some(aliases),
            panel_api: Some(panel),
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    }
}

struct Case {
    dir: tempfile::TempDir,
    sources_path: PathBuf,
    app_state: Arc<crate::api::model::AppState>,
    input: Arc<ConfigInput>,
}

fn build_case(
    dir: tempfile::TempDir,
    doc: &SourcesConfigDto,
    panel: &PanelApiConfigDto,
    t_batch_url: Option<String>,
    routed_without_aliases: bool,
) -> Case {
    let sources_path = dir.path().join("source.yml");
    std::fs::write(&sources_path, serde_saphyr::to_string(doc).expect("yaml")).expect("write source.yml");

    let mut input = ConfigInput::from(&doc.inputs[0]);
    input.panel_api = Some(PanelApiConfig::from(panel));
    if let Some(batch_url) = t_batch_url {
        input.t_batch_url = Some(batch_url);
        input.input_type = InputType::XtreamBatch;
    }
    let input = Arc::new(input);

    let config =
        Config { backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()), ..Config::default() };
    let app_state = crate::api::model::create_test_app_state(config);
    let mut paths = (**app_state.app_config.paths.load()).clone();
    paths.config_path = dir.path().to_string_lossy().into_owned();
    app_state.app_config.paths.store(Arc::new(paths));
    let routed = if routed_without_aliases {
        let mut stored = (*input).clone();
        stored.aliases = None;
        stored
    } else {
        (*input).clone()
    };
    app_state
        .app_config
        .sources
        .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(routed)], ..Default::default() }));
    crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload clients");

    Case { dir, sources_path, app_state, input }
}

fn read_sources(path: &Path) -> SourcesConfigDto {
    serde_saphyr::from_str(&std::fs::read_to_string(path).expect("read source.yml")).expect("parse source.yml")
}

fn stored_alias<'a>(doc: &'a SourcesConfigDto, name: &str) -> &'a ConfigInputAliasDto {
    doc.inputs[0]
        .aliases
        .as_ref()
        .expect("stored aliases")
        .iter()
        .find(|alias| alias.name.as_ref() == name)
        .expect("stored alias by name")
}

#[tokio::test]
async fn boot_sync_early_returns_make_no_requests() {
    let panel = panel_dto("127.0.0.1:9".parse().expect("addr"), &[], None, None);
    let doc = input_dto("boot-early", "http://origin.example.test", true, Some(FAR), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let no_panel_input = Arc::new(ConfigInput { panel_api: None, ..(*case.input).clone() });
    assert!(!sync_panel_api_for_input_on_boot(&case.app_state, &no_panel_input, &case.sources_path).await);

    let mut disabled = PanelApiConfig::from(&panel);
    disabled.enabled = false;
    let disabled_input = Arc::new(ConfigInput { panel_api: Some(disabled), ..(*case.input).clone() });
    assert!(!sync_panel_api_for_input_on_boot(&case.app_state, &disabled_input, &case.sources_path).await);

    let mut blank_url = PanelApiConfig::from(&panel);
    blank_url.url = Arc::from("  ");
    let blank_input = Arc::new(ConfigInput { panel_api: Some(blank_url), ..(*case.input).clone() });
    assert!(!sync_panel_api_for_input_on_boot(&case.app_state, &blank_input, &case.sources_path).await);

    let mut no_key_dto = panel.clone();
    no_key_dto.api_key = None;
    no_key_dto.url = "http://127.0.0.1:9/panel".to_string();
    let no_key_input =
        Arc::new(ConfigInput { panel_api: Some(PanelApiConfig::from(&no_key_dto)), ..(*case.input).clone() });
    assert!(!sync_panel_api_for_input_on_boot(&case.app_state, &no_key_input, &case.sources_path).await);
    assert_eq!(read_sources(&case.sources_path).inputs[0].exp_date, Some(FAR));
}

#[tokio::test]
async fn boot_sync_refreshes_alias_expiry_from_source_file() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            (200, body_user_api(Some(FAR), stamp))
        } else {
            (200, body_info(Some(FAR)))
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &[], None, None);
    let doc = input_dto(
        "boot-exp-yml",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(1000))],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].exp_date, Some(FAR));
    let alias = stored_alias(&written, "alias-a");
    assert_eq!(alias.exp_date, Some(FAR));
    assert_eq!(alias.max_connections, 1);
    assert!(alias.enabled);
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_skips_missing_and_failed_expiry_answers() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            return (200, body_user_api(Some(FAR), stamp));
        }
        match qparam(target, "username").as_deref() {
            Some("alias-a-user") => (200, body_info(None)),
            Some("alias-b-user") => (200, body_status(false)),
            _ => (200, body_info(Some(FAR))),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &[], None, None);
    let doc = input_dto(
        "boot-info-miss",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![
            alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(1000)),
            alias_dto("alias-b", "alias-b-user", "alias-b-pass", Some(2000)),
        ],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(!changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
            t_info("alias-b-user", "alias-b-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(stored_alias(&written, "alias-a").exp_date, Some(1000));
    assert_eq!(stored_alias(&written, "alias-b").exp_date, Some(2000));
    mock.task.abort();
}

fn root_info_handler(stored: i64, stamp: i64, renew_ok: bool) -> impl Fn(&str, usize) -> (u16, String) {
    move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(Some(stored), stamp));
            }
            return (200, "ok".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(renew_ok)),
            Some("info") => {
                let exp =
                    if qparam(target, "username").as_deref() == Some(ROOT_USER) && occ < 2 { stored } else { FAR };
                (200, body_info(Some(exp)))
            }
            _ => (200, "{}".to_string()),
        }
    }
}

#[tokio::test]
async fn boot_sync_renews_expiring_root_and_stores_new_expiry() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(root_info_handler(stored, stamp, true)).await;
    let panel = panel_dto(mock.addr, &["renew"], Some("2h"), None);
    let doc = input_dto("boot-root-renew", &format!("http://{}", mock.addr), true, Some(stored), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_renew(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
    ];
    expected.extend(t_probes(ROOT_USER, ROOT_PASS));
    assert_eq!(request_lines(&mock), expected);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].username.as_deref(), Some(ROOT_USER));
    assert_eq!(written.inputs[0].exp_date, Some(FAR));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_persists_refreshed_expiry_when_renew_fails_without_client_new() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(root_info_handler(stored, stamp, false)).await;
    let panel = panel_dto(mock.addr, &["renew"], Some("2h"), None);
    let doc =
        input_dto("boot-renew-false", &format!("http://{}", mock.addr), true, Some(stored), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_renew(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
    ];
    expected.extend(t_probes(ROOT_USER, ROOT_PASS));
    assert_eq!(request_lines(&mock), expected);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].username.as_deref(), Some(ROOT_USER));
    assert_eq!(written.inputs[0].exp_date, Some(FAR));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_skips_expired_root_when_provisioning_disabled() {
    let stamp = now_ts();
    let mock = spawn_mock(root_info_handler(1000, stamp, true)).await;
    let panel = panel_dto(mock.addr, &[], None, None);
    let doc = input_dto("boot-root-off", &format!("http://{}", mock.addr), true, Some(1000), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(!changed);
    assert_eq!(
        request_lines(&mock),
        [t_user_api(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS)]
    );
    assert_eq!(read_sources(&case.sources_path).inputs[0].exp_date, Some(1000));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_parks_expiring_root_as_alias_when_renew_fails() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(Some(stored), stamp));
            }
            return (200, "ok".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(false)),
            Some("new") => (200, body_new("new-user", "new-pass")),
            Some("info") => {
                let exp =
                    if qparam(target, "username").as_deref() == Some(ROOT_USER) && occ < 2 { stored } else { FAR };
                (200, body_info(Some(exp)))
            }
            _ => (200, "{}".to_string()),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew", "new"], Some("2h"), Some(1));
    let doc = input_dto("boot-root-park", &format!("http://{}", mock.addr), true, Some(stored), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_renew(ROOT_USER, ROOT_PASS),
        t_new(),
        t_info("new-user", "new-pass"),
    ];
    expected.extend(t_probes("new-user", "new-pass"));
    assert_eq!(request_lines(&mock), expected);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].username.as_deref(), Some("new-user"));
    assert_eq!(written.inputs[0].password.as_deref(), Some("new-pass"));
    assert_eq!(written.inputs[0].exp_date, Some(FAR));
    let parked = stored_alias(&written, "boot-root-park-root-user");
    assert_eq!(parked.username.as_deref(), Some(ROOT_USER));
    assert_eq!(parked.password.as_deref(), Some(ROOT_PASS));
    assert_eq!(parked.exp_date, Some(stored));
    assert_eq!(written.inputs[0].aliases.as_ref().expect("aliases").len(), 1);
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_replaces_expired_root_with_client_new() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(Some(1000), stamp));
            }
            return (200, "ok".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("new") => (200, body_new("new-user", "new-pass")),
            Some("info") => {
                let exp = if qparam(target, "username").as_deref() == Some(ROOT_USER) && occ < 2 { 1000 } else { FAR };
                (200, body_info(Some(exp)))
            }
            _ => (200, "{}".to_string()),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["new"], None, None);
    let doc = input_dto("boot-root-new", &format!("http://{}", mock.addr), true, Some(1000), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_new(),
        t_info("new-user", "new-pass"),
    ];
    expected.extend(t_probes("new-user", "new-pass"));
    assert_eq!(request_lines(&mock), expected);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].username.as_deref(), Some("new-user"));
    assert_eq!(written.inputs[0].exp_date, Some(FAR));
    assert!(written.inputs[0].aliases.is_none());
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_skips_root_expiry_persist_when_probe_fails() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(Some(stored), stamp));
            }
            return (500, "err".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(true)),
            Some("info") => {
                let exp = if occ < 2 { stored } else { FAR };
                (200, body_info(Some(exp)))
            }
            _ => (200, "{}".to_string()),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew"], Some("2h"), None);
    let doc = input_dto("boot-root-probe", &format!("http://{}", mock.addr), true, Some(stored), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(!changed);
    let lines = request_lines(&mock);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_renew(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
    ];
    for probe in t_probes(ROOT_USER, ROOT_PASS) {
        for _ in 0..3 {
            expected.push(probe.clone());
        }
    }
    assert_eq!(lines, expected);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].exp_date, Some(stored));
    assert_eq!(written.inputs[0].username.as_deref(), Some(ROOT_USER));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_renews_expiring_alias_and_stores_new_expiry() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            return (200, body_user_api(Some(FAR), stamp));
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(true)),
            Some("info") if qparam(target, "username").as_deref() == Some("alias-a-user") => {
                (200, body_info(Some(if occ == 0 { stored } else { FAR })))
            }
            _ => (200, body_info(Some(FAR))),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew", "new"], Some("2h"), Some(2));
    let doc = input_dto(
        "boot-alias-renew",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(stored))],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
            t_renew("alias-a-user", "alias-a-pass"),
            t_info("alias-a-user", "alias-a-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(stored_alias(&written, "alias-a").exp_date, Some(FAR));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_creates_alias_when_alias_renew_fails() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            return (200, body_user_api(Some(FAR), stamp));
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(false)),
            Some("new") => (200, body_new("alias-new-user", "alias-new-pass")),
            Some("adult") => (200, body_status(true)),
            Some("info") if qparam(target, "username").as_deref() == Some("alias-a-user") => {
                let _ = occ;
                (200, body_info(Some(stored)))
            }
            _ => (200, body_info(Some(FAR))),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew", "new", "adult"], Some("2h"), Some(2));
    let doc = input_dto(
        "boot-alias-new",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(stored))],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
            t_renew("alias-a-user", "alias-a-pass"),
            t_new(),
            t_adult("alias-new-user", "alias-new-pass"),
            t_info("alias-new-user", "alias-new-pass"),
            t_adult(ROOT_USER, ROOT_PASS),
            t_adult("alias-a-user", "alias-a-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(stored_alias(&written, "alias-a").exp_date, Some(stored));
    let created = stored_alias(&written, "boot-alias-new-alias-new-user");
    assert_eq!(created.username.as_deref(), Some("alias-new-user"));
    assert_eq!(created.exp_date, Some(FAR));
    let names: Vec<&str> =
        written.inputs[0].aliases.as_ref().expect("aliases").iter().map(|alias| alias.name.as_ref()).collect();
    assert_eq!(names, ["boot-alias-new-alias-new-user", "alias-a"]);
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_creates_alias_for_alias_without_expiry() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            return (200, body_user_api(Some(FAR), stamp));
        }
        match qparam(target, "op").as_deref() {
            Some("new") => (200, body_new("alias-new-user", "alias-new-pass")),
            Some("info") if qparam(target, "username").as_deref() == Some("alias-a-user") => (200, body_info(None)),
            _ => (200, body_info(Some(FAR))),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["new"], None, Some(2));
    let doc = input_dto(
        "boot-alias-none",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", None)],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
            t_new(),
            t_info("alias-new-user", "alias-new-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(stored_alias(&written, "alias-a").exp_date, None);
    assert_eq!(stored_alias(&written, "boot-alias-none-alias-new-user").exp_date, Some(FAR));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_refreshes_alias_expiry_without_root_credentials() {
    let mock = spawn_mock(|target: &str, _occ: usize| {
        let _ = target;
        (200, body_info(Some(FAR)))
    })
    .await;
    let panel = panel_dto(mock.addr, &[], None, None);
    let doc = input_dto(
        "boot-alias-only",
        &format!("http://{}", mock.addr),
        false,
        None,
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(1000))],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(request_lines(&mock), [t_info("alias-a-user", "alias-a-pass")]);
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].exp_date, None);
    assert_eq!(stored_alias(&written, "alias-a").exp_date, Some(FAR));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_skips_alias_without_route_in_refresh_plan() {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            (200, body_user_api(Some(FAR), stamp))
        } else {
            (200, body_info(Some(FAR)))
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew"], Some("2h"), Some(2));
    let doc = input_dto(
        "boot-alias-noroute",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(stored))],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, true);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(!changed);
    assert_eq!(
        request_lines(&mock),
        [t_user_api(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS)]
    );
    assert_eq!(stored_alias(&read_sources(&case.sources_path), "alias-a").exp_date, Some(stored));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_stores_panel_credits_trimmed() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            return (200, body_user_api(Some(FAR), stamp));
        }
        if qparam(target, "op").as_deref() == Some("credits") {
            return (200, r#"{"status":true,"credits":" 42 "}"#.to_string());
        }
        (200, body_info(Some(FAR)))
    })
    .await;
    let panel = panel_dto(mock.addr, &["credits"], None, None);
    let doc = input_dto("boot-credits", &format!("http://{}", mock.addr), true, Some(FAR), vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [t_user_api(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS), t_info(ROOT_USER, ROOT_PASS), t_credits()]
    );
    let written = read_sources(&case.sources_path);
    assert_eq!(written.inputs[0].panel_api.as_ref().expect("panel_api").credits.as_deref(), Some("42"));
    mock.task.abort();
}

fn csv_stamp(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).expect("timestamp").format("%Y-%m-%d %H:%M:%S").to_string()
}

fn read_csv_rows(path: &Path) -> Vec<ConfigInputAliasDto> {
    let content = std::fs::read(path).expect("read csv");
    crate::repository::csv_read_inputs_from_reader(
        InputType::XtreamBatch,
        std::io::BufReader::new(std::io::Cursor::new(content)),
    )
    .expect("parse csv")
}

fn csv_row<'a>(rows: &'a [ConfigInputAliasDto], name: &str) -> &'a ConfigInputAliasDto {
    rows.iter().find(|row| row.name.as_ref() == name).expect("csv row by name")
}

#[tokio::test]
async fn boot_sync_updates_csv_rows_and_parks_expiring_root() { check_csv_park("boot-csv").await; }

#[tokio::test]
async fn boot_sync_keeps_the_parked_row_when_the_root_row_has_its_own_name() { check_csv_park("first-account").await; }

async fn check_csv_park(root_row: &str) {
    let stamp = now_ts();
    let stored = stamp + 3600;
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(Some(stored), stamp));
            }
            return (200, "ok".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(false)),
            Some("new") => (200, body_new("new-user", "new-pass")),
            Some("info") => {
                let exp =
                    if qparam(target, "username").as_deref() == Some(ROOT_USER) && occ < 2 { stored } else { FAR };
                (200, body_info(Some(exp)))
            }
            _ => (200, "{}".to_string()),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew", "new"], Some("2h"), Some(1));
    let doc = input_dto(
        "boot-csv",
        &format!("http://{}", mock.addr),
        true,
        Some(stored),
        vec![alias_dto("boot-csv-alias", "alias-a-user", "alias-a-pass", Some(1000))],
        panel.clone(),
    );
    let dir = tempfile::tempdir().expect("temp dir");
    let csv_path = dir.path().join("aliases.csv");
    let origin = format!("http://{}", mock.addr);
    let csv_text = format!(
        "#name;username;password;url;enabled;max_connections;exp_date\n{root_row};{ROOT_USER};{ROOT_PASS};{origin};1;1;{}\nboot-csv-alias;alias-a-user;alias-a-pass;{origin};1;1;{}\n",
        csv_stamp(stored),
        csv_stamp(1000)
    );
    std::fs::write(&csv_path, csv_text).expect("write csv");
    let batch_url = format!("batch://{}", csv_path.display());
    let case = build_case(dir, &doc, &panel, Some(batch_url), false);
    let csv_path = case.dir.path().join("aliases.csv");

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info("alias-a-user", "alias-a-pass"),
        t_renew(ROOT_USER, ROOT_PASS),
        t_new(),
        t_info("new-user", "new-pass"),
    ];
    expected.extend(t_probes("new-user", "new-pass"));
    assert_eq!(request_lines(&mock), expected);

    let rows = read_csv_rows(&csv_path);
    assert_eq!(rows.len(), 3);
    let root = csv_row(&rows, root_row);
    assert_eq!(root.username.as_deref(), Some("new-user"));
    assert_eq!(root.password.as_deref(), Some("new-pass"));
    assert_eq!(root.exp_date, Some(FAR));
    assert_eq!(csv_row(&rows, "boot-csv-alias").exp_date, Some(FAR));
    let parked = csv_row(&rows, "boot-csv-root-user");
    assert_eq!(parked.username.as_deref(), Some(ROOT_USER));
    assert_eq!(parked.password.as_deref(), Some(ROOT_PASS));
    assert_eq!(parked.exp_date, Some(stored));
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_refreshes_disabled_alias_expiry() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, _occ: usize| {
        if target.starts_with("/player_api.php") {
            (200, body_user_api(Some(FAR), stamp))
        } else {
            (200, body_info(Some(FAR)))
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &[], None, None);
    let mut disabled_alias = alias_dto("alias-a", "alias-a-user", "alias-a-pass", Some(1000));
    disabled_alias.enabled = false;
    let doc = input_dto(
        "boot-alias-disabled",
        &format!("http://{}", mock.addr),
        true,
        Some(FAR),
        vec![disabled_alias],
        panel.clone(),
    );
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    assert_eq!(
        request_lines(&mock),
        [
            t_user_api(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info(ROOT_USER, ROOT_PASS),
            t_info("alias-a-user", "alias-a-pass"),
        ]
    );
    let written = read_sources(&case.sources_path);
    let alias = stored_alias(&written, "alias-a");
    assert_eq!(alias.exp_date, Some(FAR));
    assert!(alias.enabled);
    mock.task.abort();
}

#[tokio::test]
async fn boot_sync_renews_root_without_stored_expiry() {
    let stamp = now_ts();
    let mock = spawn_mock(move |target: &str, occ: usize| {
        if target.starts_with("/player_api.php") {
            if qparam(target, "action").as_deref() == Some("account_info") {
                return (200, body_user_api(None, stamp));
            }
            return (200, "ok".to_string());
        }
        match qparam(target, "op").as_deref() {
            Some("renew") => (200, body_status(true)),
            Some("info") => (200, body_info(if occ == 1 { None } else { Some(FAR) })),
            _ => (200, "{}".to_string()),
        }
    })
    .await;
    let panel = panel_dto(mock.addr, &["renew"], None, None);
    let doc = input_dto("boot-root-missing-exp", &format!("http://{}", mock.addr), true, None, vec![], panel.clone());
    let case = build_case(tempfile::tempdir().expect("temp dir"), &doc, &panel, None, false);

    let changed = sync_panel_api_for_input_on_boot(&case.app_state, &case.input, &case.sources_path).await;

    assert!(changed);
    let mut expected = vec![
        t_user_api(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
        t_renew(ROOT_USER, ROOT_PASS),
        t_info(ROOT_USER, ROOT_PASS),
    ];
    expected.extend(t_probes(ROOT_USER, ROOT_PASS));
    assert_eq!(request_lines(&mock), expected);
    assert_eq!(read_sources(&case.sources_path).inputs[0].exp_date, Some(FAR));
    mock.task.abort();
}
