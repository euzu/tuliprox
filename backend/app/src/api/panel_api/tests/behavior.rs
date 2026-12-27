use super::{
    build_panel_api_probe_targets, build_user_api_account_info_input_source, resolve_batch_alias_path,
    source_doc_with_aliases, PanelApiProbeTarget,
};
use crate::{
    api::source_yml_patch::{apply_sources_yml_patches, resolve_provisioned_account_base_url, SourcesYmlPatch},
    model::{ConfigInput, ConfigProvider},
    repository::AliasExpDateSortOrder,
};
use shared::model::{ConfigInputAliasDto, ConfigProviderDto, ProviderUrlSelectionPolicy};
use std::sync::Arc;

pub(in crate::api::panel_api::tests) fn source_alias(name: &str, exp_date: Option<i64>) -> ConfigInputAliasDto {
    ConfigInputAliasDto {
        id: 0,
        name: Arc::from(name),
        url: "provider://tivione".to_string(),
        username: Some(format!("{name}-user")),
        password: Some(format!("{name}-pass")),
        priority: 0,
        max_connections: 1,
        exp_date,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    }
}

#[test]
fn batch_alias_storage_never_falls_back_to_source_yml() {
    assert!(resolve_batch_alias_path(None).expect("non-batch input").is_none());
    assert!(resolve_batch_alias_path(Some("provider://not-a-csv")).is_err());
}

#[test]
fn sources_yml_add_alias_appends_without_overwriting_existing_alias() {
    let mut doc = source_doc_with_aliases(vec![source_alias("cdn-dev-old", Some(10))]);
    doc.inputs[0].aliases.as_mut().expect("aliases")[0].id = 2;

    let changed = apply_sources_yml_patches(
        &mut doc,
        &[
            SourcesYmlPatch::AddAlias {
                input_name: Arc::from("cdn-dev"),
                alias_name: Arc::from("cdn-dev-new"),
                base_url: "provider://tivione".to_string(),
                username: "new-user".to_string(),
                password: "new-pass".to_string(),
                exp_date: Some(20),
            },
            SourcesYmlPatch::SortAliases {
                input_name: Arc::from("cdn-dev"),
                order: AliasExpDateSortOrder::NewestFirst,
            },
        ],
    )
    .expect("patches apply");

    assert!(changed);
    let aliases = doc.inputs[0].aliases.as_ref().expect("aliases");
    assert_eq!(aliases.len(), 2);
    assert_eq!(aliases[0].name.as_ref(), "cdn-dev-new");
    assert_eq!(aliases[0].id, 3);
    assert_eq!(aliases[1].name.as_ref(), "cdn-dev-old");
    assert_eq!(aliases[1].id, 2);
}

#[test]
fn sources_yml_sort_aliases_oldest_first_is_available_for_maintenance_paths() {
    let mut doc = source_doc_with_aliases(vec![
        source_alias("cdn-dev-newest", Some(30)),
        source_alias("cdn-dev-oldest", Some(10)),
        source_alias("cdn-dev-missing-exp", None),
    ]);

    let changed = apply_sources_yml_patches(
        &mut doc,
        &[SourcesYmlPatch::SortAliases { input_name: Arc::from("cdn-dev"), order: AliasExpDateSortOrder::OldestFirst }],
    )
    .expect("patches apply");

    assert!(changed);
    let aliases = doc.inputs[0].aliases.as_ref().expect("aliases");
    assert_eq!(aliases[0].name.as_ref(), "cdn-dev-oldest");
    assert_eq!(aliases[1].name.as_ref(), "cdn-dev-newest");
    assert_eq!(aliases[2].name.as_ref(), "cdn-dev-missing-exp");
}

#[test]
fn sources_yml_update_exp_date_keeps_legacy_root_refresh_semantics() {
    let mut doc = source_doc_with_aliases(Vec::new());
    doc.inputs[0].exp_date = Some(20);
    doc.inputs[0].enabled = false;
    doc.inputs[0].max_connections = 0;

    let changed = apply_sources_yml_patches(
        &mut doc,
        &[SourcesYmlPatch::UpdatePanelAccountExpiry {
            input_name: Arc::from("cdn-dev"),
            account_name: Arc::from("cdn-dev"),
            exp_date: 20,
        }],
    )
    .expect("patches apply");

    assert!(changed);
    assert_eq!(doc.inputs[0].exp_date, Some(20));
    assert!(doc.inputs[0].enabled);
    assert_eq!(doc.inputs[0].max_connections, 1);
}

#[test]
fn sources_yml_update_exp_date_keeps_legacy_alias_refresh_semantics() {
    let mut doc = source_doc_with_aliases(vec![source_alias("cdn-dev-old", Some(20))]);
    doc.inputs[0].aliases.as_mut().expect("aliases")[0].max_connections = 0;

    let changed = apply_sources_yml_patches(
        &mut doc,
        &[SourcesYmlPatch::UpdatePanelAccountExpiry {
            input_name: Arc::from("cdn-dev"),
            account_name: Arc::from("cdn-dev-old"),
            exp_date: 20,
        }],
    )
    .expect("patches apply");

    assert!(changed);
    let alias = &doc.inputs[0].aliases.as_ref().expect("aliases")[0];
    assert_eq!(alias.exp_date, Some(20));
    assert_eq!(alias.max_connections, 1);
}

#[test]
fn sources_yml_update_root_credentials_updates_root_directly() {
    let mut doc = source_doc_with_aliases(Vec::new());

    let changed = apply_sources_yml_patches(
        &mut doc,
        &[SourcesYmlPatch::UpdateRootCredentials {
            input_name: Arc::from("cdn-dev"),
            username: "new-root".to_string(),
            password: "new-pass".to_string(),
            exp_date: Some(42),
        }],
    )
    .expect("patches apply");

    assert!(changed);
    assert_eq!(doc.inputs[0].username.as_deref(), Some("new-root"));
    assert_eq!(doc.inputs[0].password.as_deref(), Some("new-pass"));
    assert_eq!(doc.inputs[0].exp_date, Some(42));
    assert!(doc.inputs[0].enabled);
    assert_eq!(doc.inputs[0].max_connections, 1);
}

#[test]
fn resolve_base_url_keeps_provider_scheme_for_provisioned_accounts() {
    let result = resolve_provisioned_account_base_url(
        "provider://demo-provider/live",
        Some("http://panel.example.com:8080/get.php?username=new&password=new"),
        "new",
        "secret",
    );

    assert_eq!(result, "provider://demo-provider/live");
}

#[test]
fn resolve_base_url_uses_panel_response_origin_for_http_inputs() {
    let result = resolve_provisioned_account_base_url(
        "http://input.example.org/path?x=1",
        Some("http://panel.example.com:8080/get.php?username=new&password=new"),
        "new",
        "secret",
    );

    assert_eq!(result, "http://panel.example.com:8080");
}

#[test]
fn resolve_base_url_avoids_null_origin_for_non_special_schemes() {
    let result = resolve_provisioned_account_base_url(
        "http://input.example.org/path?x=1",
        Some("custom-scheme://panel.example.com/path?username=new&password=new"),
        "new",
        "secret",
    );

    assert_eq!(result, "custom-scheme://panel.example.com/path?username=new&password=new");
}

#[test]
fn panel_api_probe_targets_preserve_provider_failover_context() {
    let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
        name: "tivione".into(),
        urls: vec!["http://line-a.example.test".into(), "http://line-b.example.test".into()],
        provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
        dns: None,
    }));
    let input = ConfigInput {
        name: Arc::from("cdn-dev"),
        url: "provider://tivione".to_string(),
        provider_configs: Some(vec![Arc::clone(&provider)]),
        ..ConfigInput::default()
    };

    let targets = build_panel_api_probe_targets(&input, None, None, "probe-user", "probe-pass").expect("targets");

    assert_eq!(targets.len(), 4);
    let PanelApiProbeTarget::PlayerApi { action, input_source } = &targets[0];
    assert_eq!(*action, "client_info");
    assert_eq!(input_source.provider.as_ref().expect("provider context should be preserved").name.as_ref(), "tivione");
    assert!(input_source.url.starts_with("provider://tivione/player_api.php?"));
    assert!(input_source.url.contains("username=probe-user"));
    assert!(input_source.url.contains("password=probe-pass"));
    assert!(input_source.url.contains("action=client_info"));
}

#[test]
fn panel_api_probe_targets_keep_plain_http_without_provider_context() {
    let input = ConfigInput {
        name: Arc::from("plain"),
        url: "http://origin.example.test/some/path?ignored=1".to_string(),
        ..ConfigInput::default()
    };

    let targets = build_panel_api_probe_targets(&input, None, None, "probe-user", "probe-pass").expect("targets");

    assert_eq!(targets.len(), 4);
    let PanelApiProbeTarget::PlayerApi { action, input_source } = &targets[0];
    assert_eq!(*action, "client_info");
    assert!(input_source.provider.is_none());
    assert!(input_source.url.starts_with("http://origin.example.test/player_api.php?"));
    assert!(input_source.url.contains("username=probe-user"));
    assert!(input_source.url.contains("password=probe-pass"));
    assert!(input_source.url.contains("action=client_info"));
}

#[test]
fn user_api_account_info_preserves_provider_failover_context() {
    let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
        name: "tivione".into(),
        urls: vec!["http://line-a.example.test".into(), "http://line-b.example.test".into()],
        provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
        dns: None,
    }));
    let input = ConfigInput {
        name: Arc::from("cdn-dev"),
        url: "provider://tivione".to_string(),
        provider_configs: Some(vec![Arc::clone(&provider)]),
        ..ConfigInput::default()
    };

    let input_source = build_user_api_account_info_input_source(&input, None, "root-user", "root-pass")
        .expect("expected provider account_info input source");

    assert_eq!(input_source.provider.as_ref().expect("provider context should be preserved").name.as_ref(), "tivione");
    assert!(input_source.url.starts_with("provider://tivione/player_api.php?"));
    assert!(input_source.url.contains("username=root-user"));
    assert!(input_source.url.contains("password=root-pass"));
    assert!(input_source.url.contains("action=account_info"));
}

#[test]
fn user_api_account_info_keeps_plain_http_without_provider_context() {
    let input = ConfigInput {
        name: Arc::from("plain"),
        url: "http://origin.example.test/some/path?ignored=1".to_string(),
        ..ConfigInput::default()
    };

    let input_source = build_user_api_account_info_input_source(&input, None, "root-user", "root-pass")
        .expect("expected plain account_info input source");

    assert!(input_source.provider.is_none());
    assert!(input_source.url.starts_with("http://origin.example.test/player_api.php?"));
    assert!(input_source.url.contains("username=root-user"));
    assert!(input_source.url.contains("password=root-pass"));
    assert!(input_source.url.contains("action=account_info"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn wait_for_panel_api_account_ready_routes_via_alias_proxy() {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    async fn spawn_proxy_counter(
        status_line: &'static str,
    ) -> (std::net::SocketAddr, Arc<std::sync::Mutex<Vec<String>>>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
        let addr = listener.local_addr().expect("proxy addr");
        let reqs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let reqs_clone = Arc::clone(&reqs);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let reqs = Arc::clone(&reqs_clone);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        let mut chunk = [0_u8; 512];
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => raw.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&raw);
                    if let Some(first) = head.lines().next() {
                        reqs.lock().expect("lock").push(first.to_string());
                    }
                    let resp = format!("{status_line}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                    let _ = socket.write_all(resp.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (addr, reqs, handle)
    }

    let (global_addr, global_reqs, global_task) = spawn_proxy_counter("HTTP/1.1 200 OK").await;
    let (root_addr, root_reqs, root_task) = spawn_proxy_counter("HTTP/1.1 200 OK").await;
    let (alias_addr, alias_reqs, alias_task) = spawn_proxy_counter("HTTP/1.1 200 OK").await;

    let alias = crate::model::ConfigInputAlias {
        id: 2,
        name: Arc::from("alias_panel"),
        url: "http://origin.example.test".to_string(),
        username: Some("alias-u".to_string()),
        password: Some("alias-p".to_string()),
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    };
    let input = ConfigInput {
        id: 1,
        name: Arc::from("input_panel"),
        input_type: shared::model::InputType::Xtream,
        url: "http://origin.example.test".to_string(),
        aliases: Some(vec![alias]),
        enabled: true,
        ..ConfigInput::default()
    };
    let named_root = crate::model::NamedProxyConfig {
        name: Arc::from("proxy_root"),
        direct: false,
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{root_addr}"), username: None, password: None }),
        providers: Vec::new(),
        inputs: vec![Arc::from("input_panel")],
        aliases: Vec::new(),
    };
    let named_alias = crate::model::NamedProxyConfig {
        name: Arc::from("proxy_alias"),
        direct: false,
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{alias_addr}"), username: None, password: None }),
        providers: Vec::new(),
        inputs: Vec::new(),
        aliases: vec![Arc::from("alias_panel")],
    };
    let cfg = crate::model::Config {
        proxy: Some(crate::model::ProxyConfig { url: format!("http://{global_addr}"), username: None, password: None }),
        proxies: vec![named_root, named_alias],
        ..crate::model::Config::default()
    };
    let app_state = crate::api::model::create_test_app_state(cfg);
    app_state
        .app_config
        .sources
        .store(Arc::new(crate::model::SourcesConfig { inputs: vec![Arc::new(input.clone())], ..Default::default() }));
    crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
        .expect("reload http clients");

    let panel_cfg = crate::model::PanelApiConfig::from(&shared::model::PanelApiConfigDto {
        enabled: true,
        url: "http://panel.example.test".to_string(),
        provisioning: shared::model::PanelApiProvisioningDto {
            timeout_sec: 1,
            probe_interval_sec: 1,
            cooldown_sec: 0,
            method: shared::model::PanelApiProvisioningMethod::Get,
            offset: None,
        },
        ..Default::default()
    });

    let ready = super::super::wait_for_panel_api_account_ready(
        &app_state,
        &input,
        &panel_cfg,
        "alias_panel",
        "alias-u",
        "alias-p",
        None,
    )
    .await;

    assert!(ready);
    assert_eq!(alias_reqs.lock().expect("lock").len(), 4);
    assert!(root_reqs.lock().expect("lock").is_empty());
    assert!(global_reqs.lock().expect("lock").is_empty());

    global_task.abort();
    root_task.abort();
    alias_task.abort();
}

#[tokio::test]
async fn a_new_account_is_probed_through_the_route_it_was_created_with() {
    use crate::model::{Config, ProxyConfig, SourcesConfig};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind proxy");
    let proxy_addr = listener.local_addr().expect("proxy addr");
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 512];
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                if let Some(first) = String::from_utf8_lossy(&raw).lines().next() {
                    recorded.lock().expect("lock").push(first.to_string());
                }
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok").await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let input = ConfigInput {
        id: 1,
        name: Arc::from("input_panel"),
        input_type: shared::model::InputType::Xtream,
        url: "http://origin.example.test".to_string(),
        enabled: true,
        ..ConfigInput::default()
    };
    let cfg = Config {
        proxy: Some(ProxyConfig { url: format!("http://{proxy_addr}"), username: None, password: None }),
        ..Config::default()
    };
    let app_state = crate::api::model::create_test_app_state(cfg);
    app_state
        .app_config
        .sources
        .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(input.clone())], ..SourcesConfig::default() }));
    crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config)
        .expect("reload http clients");

    let panel_cfg = crate::model::PanelApiConfig::from(&shared::model::PanelApiConfigDto {
        enabled: true,
        url: "http://panel.example.test".to_string(),
        provisioning: shared::model::PanelApiProvisioningDto {
            timeout_sec: 1,
            probe_interval_sec: 1,
            cooldown_sec: 0,
            method: shared::model::PanelApiProvisioningMethod::Get,
            offset: None,
        },
        ..Default::default()
    });

    // The account exists on the panel but not in the routing snapshot yet.
    let route = app_state.route_for_account(&input, None).expect("creation route");
    let ready = super::super::wait_for_panel_api_account_ready(
        &app_state,
        &input,
        &panel_cfg,
        "new-alias",
        "new-user",
        "new-pass",
        Some(&route),
    )
    .await;
    assert!(ready, "the account is probed through the route it was created with");
    let probed = requests.lock().expect("lock").len();
    assert_eq!(probed, 4);

    let ready = super::super::wait_for_panel_api_account_ready(
        &app_state,
        &input,
        &panel_cfg,
        "new-alias",
        "new-user",
        "new-pass",
        None,
    )
    .await;
    assert!(!ready, "an account without a route in the snapshot still fails closed");
    assert_eq!(requests.lock().expect("lock").len(), probed);

    server.abort();
}

#[test]
fn account_info_uses_the_route_of_the_first_credentialed_account() {
    use crate::{
        api::panel_api::{collect_accounts, sync::account_info_route},
        model::{
            Config, ConfigInputAlias, NamedProxyConfig, ProxyAssignments, ProxyClientSet, ProxyConfig, ProxySelection,
            ProxySnapshot, SourcesConfig,
        },
    };

    let alias = ConfigInputAlias {
        id: 1,
        name: Arc::from("alias_a"),
        url: "http://alias.example.test".to_string(),
        username: Some("alias-user".to_string()),
        password: Some("alias-pass".to_string()),
        priority: 0,
        max_connections: 1,
        exp_date: None,
        enabled: true,
        stalker: None,
        account_disabled_reason: None,
    };
    let input = Arc::new(ConfigInput {
        name: Arc::from("input_a"),
        url: "http://root.example.test".to_string(),
        aliases: Some(vec![alias]),
        ..ConfigInput::default()
    });
    let vpn = NamedProxyConfig {
        name: Arc::from("vpn"),
        direct: false,
        proxy: Some(ProxyConfig { url: "http://127.0.0.1:3128".to_string(), username: None, password: None }),
        providers: Vec::new(),
        inputs: Vec::new(),
        aliases: vec![Arc::from("alias_a")],
    };
    let sources = SourcesConfig { inputs: vec![Arc::clone(&input)], ..SourcesConfig::default() };
    let assignments =
        ProxyAssignments::from_config(&Config { proxies: vec![vpn], ..Config::default() }, &sources, true)
            .expect("assignments");
    let mut clients = std::collections::HashMap::new();
    for selection in [ProxySelection::Default, ProxySelection::Direct, ProxySelection::Named(Arc::from("vpn"))] {
        clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
    }
    let snapshot = ProxySnapshot::new(assignments, clients);

    let accounts = collect_accounts(&input);
    assert_eq!(accounts.first().map(|account| account.name.as_ref()), Some("alias_a"));
    assert_eq!(
        account_info_route(&snapshot, &input, &accounts).expect("route").selection,
        ProxySelection::Named(Arc::from("vpn"))
    );
    assert_eq!(account_info_route(&snapshot, &input, &[]).expect("route").selection, ProxySelection::Default);
}

#[tokio::test]
async fn account_info_without_a_route_keeps_pending_alias_writes() {
    use crate::model::{Config, ConfigInput, PanelApiConfig, SourcesConfig};
    use shared::model::{
        ConfigInputDto, PanelApiAliasPoolDto, PanelApiConfigDto, PanelApiQueryParamDto, PanelApiQueryParametersDto,
        SourcesConfigDto,
    };

    fn params(action: &str) -> Vec<PanelApiQueryParamDto> {
        vec![
            PanelApiQueryParamDto { key: Arc::from("api_key"), value: Arc::from("auto") },
            PanelApiQueryParamDto { key: Arc::from("username"), value: Arc::from("auto") },
            PanelApiQueryParamDto { key: Arc::from("password"), value: Arc::from("auto") },
            PanelApiQueryParamDto { key: Arc::from("action"), value: Arc::from(action) },
        ]
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let sources_path = dir.path().join("source.yml");
    let doc = SourcesConfigDto {
        inputs: vec![ConfigInputDto {
            name: Arc::from("cdn-dev"),
            input_type: shared::model::InputType::Xtream,
            url: "http://origin.example.test".to_string(),
            aliases: Some(vec![source_alias("expired-alias", Some(1))]),
            ..ConfigInputDto::default()
        }],
        ..SourcesConfigDto::default()
    };
    std::fs::write(&sources_path, serde_saphyr::to_string(&doc).expect("yaml")).expect("write source.yml");

    let mut input = ConfigInput::from(&doc.inputs[0]);
    input.panel_api = Some(PanelApiConfig::from(&PanelApiConfigDto {
        enabled: true,
        url: "http://127.0.0.1:9".to_string(),
        api_key: Some(Arc::from("panel-key")),
        query_parameter: PanelApiQueryParametersDto {
            client_info: params("client_info"),
            account_info: params("account_info"),
            ..Default::default()
        },
        alias_pool: Some(PanelApiAliasPoolDto { size: None, remove_expired: true }),
        ..Default::default()
    }));
    let input = Arc::new(input);

    let config =
        Config { backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()), ..Config::default() };
    let app_state = crate::api::model::create_test_app_state(config);
    let mut paths = (**app_state.app_config.paths.load()).clone();
    paths.config_path = dir.path().to_string_lossy().into_owned();
    app_state.app_config.paths.store(Arc::new(paths));
    // The routing snapshot is built from sources the alias is not part of, as right after a reload.
    let mut routed_input = (*input).clone();
    routed_input.aliases = None;
    app_state
        .app_config
        .sources
        .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(routed_input)], ..SourcesConfig::default() }));
    crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload clients");

    let changed = crate::api::panel_api::sync_panel_api_for_input_on_boot(&app_state, &input, &sources_path).await;

    assert!(changed, "the queued alias patch is written although account_info has no route");
    let written = std::fs::read_to_string(&sources_path).expect("read source.yml");
    assert!(!written.contains("expired-alias"), "the expired alias is removed: {written}");
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn a_route_skip_does_not_spend_the_alias_pool_budget() {
    use crate::{
        api::panel_api::{ensure_alias_pool_min, AccountCredentials, PanelApiOptionalFlags, PanelApiOptionalFlagsSet},
        model::{Config, ConfigInputAlias, PanelApiConfig, SourcesConfig},
    };
    use shared::model::{PanelApiConfigDto, PanelApiQueryParamDto, PanelApiQueryParametersDto};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn param(key: &str, value: &str) -> PanelApiQueryParamDto {
        PanelApiQueryParamDto { key: Arc::from(key), value: Arc::from(value) }
    }
    fn alias(name: &str, exp_date: i64) -> ConfigInputAlias {
        ConfigInputAlias {
            id: 0,
            name: Arc::from(name),
            url: "http://origin.example.test".to_string(),
            username: Some(format!("{name}-user")),
            password: Some(format!("{name}-pass")),
            priority: 0,
            max_connections: 1,
            exp_date: Some(exp_date),
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind panel");
    let panel_addr = listener.local_addr().expect("panel addr");
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests_clone = Arc::clone(&requests);
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let requests = Arc::clone(&requests_clone);
            tokio::spawn(async move {
                let mut raw = Vec::new();
                while !raw.windows(4).any(|window| window == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 512];
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                }
                if let Some(first) = String::from_utf8_lossy(&raw).lines().next() {
                    requests.lock().expect("lock").push(first.to_string());
                }
                let body = r#"{"status":true,"expire":"2035-01-01 00:00:00"}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });

    let routable = alias("alias_routable", 2_000);
    let mut aliases: Vec<ConfigInputAlias> =
        (0..12).map(|index| alias(&format!("alias_stale_{index}"), 1_000 + index)).collect();
    aliases.push(routable.clone());
    let input = ConfigInput {
        id: 1,
        name: Arc::from("input_pool"),
        input_type: shared::model::InputType::Xtream,
        url: "http://origin.example.test".to_string(),
        username: Some("root-user".to_string()),
        password: Some("root-pass".to_string()),
        aliases: Some(aliases),
        enabled: true,
        ..ConfigInput::default()
    };
    // The routing snapshot knows only the routable alias, as after a reload that dropped the others.
    let mut routed_input = input.clone();
    routed_input.aliases = Some(vec![routable]);
    let app_state = crate::api::model::create_test_app_state(Config::default());
    app_state
        .app_config
        .sources
        .store(Arc::new(SourcesConfig { inputs: vec![Arc::new(routed_input)], ..SourcesConfig::default() }));
    crate::api::model::reload_http_clients(&app_state.http_clients, &app_state.app_config).expect("reload clients");

    let panel_cfg = PanelApiConfig::from(&PanelApiConfigDto {
        enabled: true,
        url: format!("http://{panel_addr}"),
        api_key: Some(Arc::from("panel-key")),
        query_parameter: PanelApiQueryParametersDto {
            client_renew: vec![
                param("type", "m3u"),
                param("api_key", "auto"),
                param("username", "auto"),
                param("password", "auto"),
            ],
            client_info: vec![param("api_key", "auto"), param("username", "auto"), param("password", "auto")],
            ..Default::default()
        },
        ..Default::default()
    });
    let mut accounts: Vec<AccountCredentials> = input
        .aliases
        .iter()
        .flatten()
        .map(|alias| AccountCredentials {
            name: Arc::clone(&alias.name),
            username: alias.username.clone().unwrap_or_default(),
            password: alias.password.clone().unwrap_or_default(),
            exp_date: alias.exp_date,
        })
        .collect();
    let mut patches = Vec::new();
    let mut optional = PanelApiOptionalFlagsSet::new();
    optional.set(PanelApiOptionalFlags::ClientRenew);

    let (changed, provisioned) = ensure_alias_pool_min(
        &app_state,
        &input,
        &panel_cfg,
        &mut accounts,
        1,
        None,
        &mut patches,
        None,
        1_700_000_000,
        optional,
    )
    .await;

    assert_eq!(provisioned, 1, "route skips must not use up the provisioning budget");
    assert!(changed);
    assert_eq!(requests.lock().expect("lock").len(), 2, "renew and info were requested for the routable alias");
    assert!(
        patches.iter().any(|patch| matches!(
            patch,
            crate::api::source_yml_patch::SourcesYmlPatch::UpdatePanelAccountExpiry { account_name, .. }
                if account_name.as_ref() == "alias_routable"
        )),
        "the renewed alias keeps its new expiry"
    );

    server.abort();
}
