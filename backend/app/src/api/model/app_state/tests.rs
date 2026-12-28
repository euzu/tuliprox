use super::change_detection::{qos_aggregation_changed, recording_changed, schedules_changed};
use crate::model::{
    should_use_manual_redirect_for_proxy, should_use_manual_redirects_for_env_vars, Config, RecordingConfig,
    ScheduleConfig,
};
use shared::model::{
    QosAggregationConfigDto, ReverseProxyConfigDto, ScheduleTaskType, StreamHistoryConfigDto, WebAuthConfigDto,
    WebUiConfigDto,
};

fn config_with_web_auth(secret: &str) -> Config {
    let web_ui = WebUiConfigDto {
        auth: Some(WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: secret.to_string(),
            ..WebAuthConfigDto::default()
        }),
        ..WebUiConfigDto::default()
    };
    Config { web_ui: Some((&web_ui).into()), ..Config::default() }
}

#[tokio::test]
async fn config_reload_rejects_enabling_web_auth_before_swap() {
    let state = super::create_test_app_state(Config::default());

    let result = state.set_config(config_with_web_auth("secret")).await;

    assert!(matches!(&result, Err(err) if err.kind() == shared::error::ErrorKind::ConfigWebUi));
    assert!(state.app_config.config.load().web_ui.is_none());
}

#[tokio::test]
async fn config_reload_rejects_web_auth_secret_change_before_swap() {
    let state = super::create_test_app_state(config_with_web_auth("old-secret"));

    let result = state.set_config(config_with_web_auth("new-secret")).await;

    assert!(matches!(&result, Err(err) if err.kind() == shared::error::ErrorKind::ConfigWebUi));
    assert_eq!(
        state
            .app_config
            .config
            .load()
            .web_ui
            .as_ref()
            .and_then(|web_ui| web_ui.auth.as_ref())
            .map(|auth| auth.secret.as_str()),
        Some("old-secret")
    );
}

#[tokio::test]
async fn config_reload_allows_unrelated_change() {
    let state = super::create_test_app_state(Config::default());
    let config = Config { default_user_agent: Some("changed".to_string()), ..Config::default() };

    assert!(state.set_config(config).await.is_ok());
    assert_eq!(state.app_config.config.load().default_user_agent.as_deref(), Some("changed"));
}

#[test]
fn should_use_manual_redirect_for_proxy_only_http_or_https() {
    assert!(should_use_manual_redirect_for_proxy("http://proxy.local:8080"));
    assert!(should_use_manual_redirect_for_proxy("https://proxy.local:8443"));
    assert!(should_use_manual_redirect_for_proxy("proxy.local:8080"));
    assert!(should_use_manual_redirect_for_proxy("127.0.0.1:8888"));
    assert!(!should_use_manual_redirect_for_proxy("socks5://proxy.local:1080"));
    assert!(!should_use_manual_redirect_for_proxy("socks5h://proxy.local:1080"));
    assert!(!should_use_manual_redirect_for_proxy("://invalid"));
    assert!(!should_use_manual_redirect_for_proxy("/tmp/proxy.socket"));
}

#[test]
fn should_use_manual_redirects_for_env_vars_only_when_http_proxy_is_present() {
    assert!(should_use_manual_redirects_for_env_vars(vec![(
        "HTTP_PROXY".to_string(),
        "http://proxy.local:8080".to_string(),
    )]));
    assert!(should_use_manual_redirects_for_env_vars(vec![(
        "all_proxy".to_string(),
        "https://proxy.local:8443".to_string(),
    )]));
    assert!(should_use_manual_redirects_for_env_vars(vec![("HTTP_PROXY".to_string(), "127.0.0.1:8888".to_string(),)]));
    assert!(!should_use_manual_redirects_for_env_vars(vec![(
        "ALL_PROXY".to_string(),
        "socks5://proxy.local:1080".to_string(),
    )]));
    assert!(!should_use_manual_redirects_for_env_vars(vec![("NO_PROXY".to_string(), "http://localhost".to_string(),)]));
}

#[test]
fn schedules_changed_detects_task_type_changes() {
    let a = vec![ScheduleConfig {
        schedule: "0 0 3 * * * *".to_string(),
        task_type: ScheduleTaskType::PlaylistUpdate,
        epg_sources: None,
        targets: None,
        plugin: None,
        task: None,
        replace_target_contents: false,
    }];
    let b = vec![ScheduleConfig {
        schedule: "0 0 3 * * * *".to_string(),
        task_type: ScheduleTaskType::GeoIpUpdate,
        epg_sources: None,
        targets: None,
        plugin: None,
        task: None,
        replace_target_contents: false,
    }];
    assert!(schedules_changed(&a, &b));
}

#[test]
fn schedules_changed_detects_replace_target_contents_changes() {
    let a = vec![ScheduleConfig {
        schedule: "0 0 3 * * * *".to_string(),
        task_type: ScheduleTaskType::PlaylistUpdate,
        epg_sources: None,
        targets: None,
        plugin: None,
        task: None,
        replace_target_contents: false,
    }];
    let b = vec![ScheduleConfig { replace_target_contents: true, ..a[0].clone() }];
    assert!(schedules_changed(&a, &b));
}

#[test]
fn schedules_changed_treats_same_entries_as_unchanged() {
    let a = vec![
        ScheduleConfig {
            schedule: "0 0 3 * * * *".to_string(),
            task_type: ScheduleTaskType::GeoIpUpdate,
            epg_sources: None,
            targets: None,
            plugin: None,
            task: None,
            replace_target_contents: false,
        },
        ScheduleConfig {
            schedule: "0 0 8 * * * *".to_string(),
            task_type: ScheduleTaskType::PlaylistUpdate,
            epg_sources: None,
            targets: Some(vec!["a".to_string(), "b".to_string()]),
            plugin: None,
            task: None,
            replace_target_contents: true,
        },
    ];
    let b = vec![
        ScheduleConfig {
            schedule: "0 0 8 * * * *".to_string(),
            task_type: ScheduleTaskType::PlaylistUpdate,
            epg_sources: None,
            targets: Some(vec!["b".to_string(), "a".to_string()]),
            plugin: None,
            task: None,
            replace_target_contents: true,
        },
        ScheduleConfig {
            schedule: "0 0 3 * * * *".to_string(),
            task_type: ScheduleTaskType::GeoIpUpdate,
            epg_sources: None,
            targets: None,
            plugin: None,
            task: None,
            replace_target_contents: false,
        },
    ];
    assert!(!schedules_changed(&a, &b));
}

#[test]
fn recording_changed_detects_retry_policy_changes() {
    let base = RecordingConfig::from(&shared::model::RecordingConfigDto {
        directory: Some("/tmp/downloads".to_string()),
        reserve_slots_for_users: 1,
        max_background_per_provider: 2,
        retry_backoff_initial_secs: 3,
        retry_backoff_multiplier: 2.0,
        retry_backoff_max_secs: 60,
        retry_backoff_jitter_percent: 5,
        retry_max_attempts: 5,
        ..Default::default()
    });
    let mut changed = base.clone();
    changed.retry_backoff_multiplier = 3.0;

    assert!(recording_changed(&base, &changed));
}

#[test]
fn recording_changed_treats_equivalent_configs_as_unchanged() {
    let base = RecordingConfig::from(&shared::model::RecordingConfigDto {
        directory: Some("/tmp/downloads".to_string()),
        organize_into_directories: true,
        episode_pattern: Some("S(?P<episode>\\d+)".to_string()),
        priority: 1,
        reserve_slots_for_users: 2,
        max_background_per_provider: 3,
        retry_backoff_initial_secs: 3,
        retry_backoff_multiplier: 2.0,
        retry_backoff_max_secs: 60,
        retry_backoff_jitter_percent: 5,
        retry_max_attempts: 5,
        ..Default::default()
    });

    assert!(!recording_changed(&base, &base.clone()));
}

#[test]
fn qos_aggregation_changed_detects_stream_history_batch_size_changes() {
    let old_config = Config {
        reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&ReverseProxyConfigDto {
            stream_history: Some(StreamHistoryConfigDto {
                stream_history_enabled: true,
                stream_history_batch_size: 64,
                stream_history_retention_days: 7,
                stream_history_directory: "/tmp/history".to_string(),
                ..Default::default()
            }),
            qos_aggregation: Some(QosAggregationConfigDto { enabled: true, interval_secs: 60, ..Default::default() }),
            ..Default::default()
        })),
        ..Config::default()
    };

    let mut new_config = old_config.clone();
    if let Some(reverse_proxy) = new_config.reverse_proxy.as_mut() {
        if let Some(history) = reverse_proxy.stream_history.as_mut() {
            history.stream_history_batch_size = 128;
        }
    }

    assert!(qos_aggregation_changed(&old_config, &new_config));
}

#[test]
fn a_changed_history_filter_keeps_the_writer() {
    let config = |filter: Option<&str>| Config {
        reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&ReverseProxyConfigDto {
            stream_history: Some(StreamHistoryConfigDto {
                stream_history_enabled: true,
                filter: filter.map(str::to_string),
                ..Default::default()
            }),
            ..Default::default()
        })),
        ..Config::default()
    };
    let news = config(Some("Group = \"News\""));
    assert!(!qos_aggregation_changed(&news, &config(Some("Group = \"Sport\""))));
    assert!(!qos_aggregation_changed(&news, &config(None)));
}

#[test]
fn qos_aggregation_changed_detects_compaction_interval_changes() {
    let old_config = Config {
        reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&ReverseProxyConfigDto {
            qos_aggregation: Some(QosAggregationConfigDto {
                enabled: true,
                interval_secs: 60,
                compaction_interval_secs: 86_400,
            }),
            ..Default::default()
        })),
        ..Config::default()
    };
    let mut new_config = old_config.clone();
    if let Some(qos) = new_config.reverse_proxy.as_mut().and_then(|proxy| proxy.qos_aggregation.as_mut()) {
        qos.compaction_interval_secs = 3_600;
    }

    assert!(qos_aggregation_changed(&old_config, &new_config));
}

#[tokio::test]
async fn source_reload_prunes_removed_inputs_from_maintenance() {
    use crate::{api::model::update_app_state_sources, model::SourcesConfig};
    use shared::model::{ConfigInputDto, EventMessage, SourcesConfigDto};
    use std::sync::Arc;

    let dir = tempfile::TempDir::new().unwrap();
    let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
    let app_state = super::create_test_app_state(config);
    let sources = |names: &[&str]| {
        let dto = SourcesConfigDto {
            inputs: names
                .iter()
                .map(|name| ConfigInputDto {
                    name: (*name).to_string().into(),
                    url: "http://localhost/playlist.m3u".to_string(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        SourcesConfig::try_from(&dto).unwrap()
    };
    app_state.app_config.sources.store(Arc::new(sources(&["provider_a", "provider_b"])));
    app_state.maintenance.add_all(&["provider_a", "provider_b"], None, 1).await.unwrap();
    let mut events = app_state.event_manager.get_event_channel();

    update_app_state_sources(&app_state, sources(&["provider_a"]), None).await.unwrap();

    assert!(app_state.maintenance.is_in_maintenance("provider_a"));
    assert!(!app_state.maintenance.is_in_maintenance("provider_b"));
    let pruned = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            EventMessage::MaintenanceChanged(entries) => Some(entries),
            _ => None,
        })
        .expect("pruning emits a change event");
    assert_eq!(pruned.len(), 1);
}

/// A plugin was deleted while `source.yml` still names it. An unrelated reload must still apply, and a reload
/// that adds another missing reference must be rejected without touching any state.
#[tokio::test]
async fn source_reload_survives_a_deleted_plugin_and_rejects_new_missing_ones_untouched() {
    use crate::{
        api::model::update_app_state_sources,
        model::{ConfigInput, SourcesConfig},
    };
    use std::sync::Arc;

    let dir = tempfile::TempDir::new().unwrap();
    let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
    // The test state has no plugin system, so no plugin is installed.
    let app_state = super::create_test_app_state(config);
    let input = |name: &str, plugin: Option<&str>| {
        Arc::new(ConfigInput {
            name: Arc::from(name),
            input_type: if plugin.is_some() { shared::model::InputType::Plugin } else { shared::model::InputType::M3u },
            plugin: plugin.map(Arc::from),
            url: "http://localhost/playlist.m3u".to_string(),
            enabled: true,
            ..ConfigInput::default()
        })
    };
    let sources = |inputs: Vec<Arc<ConfigInput>>| SourcesConfig { inputs, ..SourcesConfig::default() };
    app_state.app_config.sources.store(Arc::new(sources(vec![input("youtbepl", Some("youtube-input"))])));

    update_app_state_sources(
        &app_state,
        sources(vec![input("youtbepl", Some("youtube-input")), input("provider_a", None)]),
        None,
    )
    .await
    .expect("an unrelated edit applies despite the deleted plugin");
    assert_eq!(app_state.app_config.sources.load().inputs.len(), 2);

    let forced_before = app_state.playlist_updates.forced_targets.load_full();
    let err = update_app_state_sources(
        &app_state,
        sources(vec![input("youtbepl", Some("youtube-input")), input("other", Some("not-installed"))]),
        None,
    )
    .await
    .expect_err("a new missing plugin is rejected");
    assert!(err.to_string().contains("not-installed"), "{err}");
    assert!(
        Arc::ptr_eq(&forced_before, &app_state.playlist_updates.forced_targets.load_full()),
        "a rejected reload leaves the forced targets alone"
    );
    let names: Vec<String> = app_state.app_config.sources.load().inputs.iter().map(|i| i.name.to_string()).collect();
    assert_eq!(names, ["youtbepl", "provider_a"], "a rejected reload leaves the sources alone");
}

#[tokio::test]
async fn contactable_input_hides_inputs_in_maintenance() {
    use crate::model::{ConfigInput, SourcesConfig};
    use std::sync::Arc;

    let dir = tempfile::TempDir::new().unwrap();
    let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
    let app_state = super::create_test_app_state(config);
    let input = Arc::new(ConfigInput { name: Arc::from("provider_a"), ..ConfigInput::default() });
    app_state.app_config.sources.store(Arc::new(SourcesConfig { inputs: vec![input], ..SourcesConfig::default() }));
    let name: Arc<str> = Arc::from("provider_a");

    assert!(app_state.contactable_input(&name).is_some());
    app_state.maintenance.add("provider_a", None, 1).await.unwrap();
    assert!(app_state.contactable_input(&name).is_none(), "an input in maintenance is not contacted");
}

#[tokio::test]
async fn config_reload_applies_failover_group_circuit_settings() {
    let state = super::create_test_app_state(Config::default());
    let circuit = shared::model::FailoverGroupCircuitConfig {
        source_failures: 5,
        ..shared::model::FailoverGroupCircuitConfig::default()
    };
    let config = Config {
        failover_groups: shared::model::FailoverGroupsConfig {
            circuit,
            ..shared::model::FailoverGroupsConfig::default()
        },
        ..Config::default()
    };

    assert!(state.set_config(config).await.is_ok());
    assert_eq!(*state.member_health.policy(), tuliprox_session::failover_group::CircuitPolicy::from(&circuit));
}

#[tokio::test]
async fn recording_ctx_shares_the_queue_and_capacity_held_by_the_state() {
    let state = super::create_test_app_state(Config::default());

    let ctx = state.recording_ctx();

    assert!(std::sync::Arc::ptr_eq(&ctx.recordings, &state.recording.queue));
    assert!(std::sync::Arc::ptr_eq(&ctx.recording_capacity, &state.recording.capacity));
}

#[tokio::test]
async fn network_access_checks_allow_a_user_without_network_rules() {
    let state = super::create_test_app_state(Config::default());
    let user = std::sync::Arc::new(crate::model::ProxyUserCredentials::default());
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
    let fingerprint = crate::auth::Fingerprint::new("key".to_string(), "127.0.0.1".to_string(), addr);

    assert!(state.check_network_access(&user, &fingerprint).is_ok());
    assert!(state.try_check_network_access(&user, &fingerprint).is_ok());
}

#[tokio::test]
async fn imdb_config_change_detection() {
    use super::change_detection::UpdateChangesFlags;
    use shared::model::MetadataUpdateConfigDto;

    let base_config = Config::default();
    let state = super::create_test_app_state(base_config.clone());

    // 1. Enabling IMDb sets Imdb and Scheduler flags
    let mut enabled_dto = MetadataUpdateConfigDto::default();
    enabled_dto.imdb.enabled = true;
    let enabled_config = Config { metadata_update: Some((&enabled_dto).into()), ..base_config.clone() };
    let changes = state.detect_changes_for_config(&enabled_config);
    assert!(changes.flags.contains(UpdateChangesFlags::Imdb));
    assert!(changes.flags.contains(UpdateChangesFlags::Scheduler));

    // Update state to enabled
    state.app_config.set_config(enabled_config.clone()).unwrap();

    // 2. Changing URL when enabled sets Imdb flag
    let mut new_url_dto = enabled_dto.clone();
    new_url_dto.imdb.url = "https://example.com/ratings.tsv.gz".to_string();
    let new_url_config = Config { metadata_update: Some((&new_url_dto).into()), ..base_config.clone() };
    let changes = state.detect_changes_for_config(&new_url_config);
    assert!(changes.flags.contains(UpdateChangesFlags::Imdb));

    // 3. Changing storage dir when enabled sets Imdb flag
    let storage_dir_config = Config {
        storage_dir: "/new/storage".to_string(),
        metadata_update: Some((&enabled_dto).into()),
        ..base_config.clone()
    };
    let changes = state.detect_changes_for_config(&storage_dir_config);
    assert!(changes.flags.contains(UpdateChangesFlags::Imdb));

    // 4. Same config does not set Imdb flag
    let changes = state.detect_changes_for_config(&enabled_config);
    assert!(!changes.flags.contains(UpdateChangesFlags::Imdb));

    // 5. Disabling IMDb sets Imdb and Scheduler flags
    let disabled_config = Config { metadata_update: Some((&MetadataUpdateConfigDto::default()).into()), ..base_config };
    let changes = state.detect_changes_for_config(&disabled_config);
    assert!(changes.flags.contains(UpdateChangesFlags::Imdb));
    assert!(changes.flags.contains(UpdateChangesFlags::Scheduler));
}
