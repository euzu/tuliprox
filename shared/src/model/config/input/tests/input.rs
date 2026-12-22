use super::*;

#[test]
fn sequential_group_round_trips_yaml_and_json() {
    let yaml = "name: grouped\ntype: m3u\nurl: http://example.com/list.m3u\nsequential_group: 7\n";
    let dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("sequential group should deserialize from yaml");
    assert_eq!(dto.sequential_group, Some(7));

    let encoded_yaml = serde_saphyr::to_string(&dto).expect("sequential group should serialize to yaml");
    assert!(encoded_yaml.contains("sequential_group: 7"));

    let encoded_json = serde_json::to_string(&dto).expect("sequential group should serialize to json");
    let decoded_json: ConfigInputDto =
        serde_json::from_str(&encoded_json).expect("sequential group should deserialize from json");
    assert_eq!(decoded_json.sequential_group, Some(7));
}

#[test]
fn disable_hls_streaming_rejects_non_xtream_input() -> Result<(), String> {
    let mut input = ConfigInputDto {
        name: "hls-only".intern(),
        input_type: InputType::M3u,
        url: "http://provider.example/list.m3u".to_string(),
        options: Some(ConfigInputOptionsDto { disable_hls_streaming: true, ..ConfigInputOptionsDto::default() }),
        ..ConfigInputDto::default()
    };

    let Err(error) = prepare_dto(&mut input) else {
        return Err("non-Xtream input accepted disable_hls_streaming".to_string());
    };
    let message = error.to_string();

    assert!(message.contains("disable_hls_streaming"), "Error: {message}");
    assert!(message.contains("Xtream"), "Error: {message}");
    Ok(())
}

#[test]
fn disable_hls_streaming_allows_extensionless_live_streams() -> Result<(), String> {
    let mut input = ConfigInputDto {
        name: "xtream".intern(),
        input_type: InputType::Xtream,
        url: "http://provider.example".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        options: Some(ConfigInputOptionsDto {
            disable_hls_streaming: true,
            xtream_live_stream_without_extension: true,
            ..ConfigInputOptionsDto::default()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut input).map(|_| ()).map_err(|error| error.to_string())
}

#[test]
fn test_config_input_options_dto_filter_prepare_parses_valid_filter() {
    let mut dto = ConfigInputOptionsDto {
        resolve_filter: Some(r#"name ~ "test""#.to_string()),
        ..ConfigInputOptionsDto::default()
    };
    dto.prepare(None).expect("valid filter should parse");
    assert!(dto.t_resolve_filter.is_some());
}

#[test]
fn test_config_input_options_dto_filter_prepare_rejects_invalid_filter() {
    let mut dto = ConfigInputOptionsDto {
        resolve_filter: Some(r#"name ~ "["#.to_string()), // invalid regex
        ..ConfigInputOptionsDto::default()
    };
    let result = dto.prepare(None);
    assert!(result.is_err());
}

#[test]
fn test_config_input_options_dto_filter_prepare_with_unknown_template_placeholder() {
    let mut dto = ConfigInputOptionsDto {
        resolve_filter: Some(r#"name ~ "!UNKNOWN!""#.to_string()),
        ..ConfigInputOptionsDto::default()
    };
    let result = dto.prepare(None);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("Unknown template placeholder"));
}

#[test]
fn test_config_input_options_dto_filter_none_prepares_successfully() {
    let mut dto = ConfigInputOptionsDto { resolve_filter: None, ..ConfigInputOptionsDto::default() };
    dto.prepare(None).expect("None filter should prepare successfully");
    assert!(dto.t_resolve_filter.is_none());
}

#[test]
fn config_input_options_default_container_extension_is_normalized() {
    let mut dto = ConfigInputOptionsDto {
        default_container_extension: Some(" .MKV ".to_string()),
        ..ConfigInputOptionsDto::default()
    };
    dto.prepare(None).expect("a valid extension prepares");
    assert_eq!(dto.default_container_extension.as_deref(), Some("mkv"));
}

#[test]
fn config_input_options_default_container_extension_rejects_placeholders() {
    for rejected in ["null", "~", "tar.gz", "mp 4", ""] {
        let mut dto = ConfigInputOptionsDto {
            default_container_extension: Some(rejected.to_string()),
            ..ConfigInputOptionsDto::default()
        };
        if rejected.is_empty() {
            dto.prepare(None).expect("a blank value is equivalent to unset");
            assert_eq!(dto.default_container_extension, None);
        } else {
            let error = dto.prepare(None).expect_err("placeholder must be rejected");
            assert!(error.to_string().contains("default_container_extension"), "unexpected error: {error}");
        }
    }
}

#[test]
fn config_input_options_default_container_extension_is_unset_by_default() {
    let mut dto = ConfigInputOptionsDto::default();
    dto.prepare(None).expect("default prepares");
    assert_eq!(dto.default_container_extension, None);
    assert!(dto.is_empty());
}

#[test]
fn shared_burst_secs_option_round_trips_and_cleans() {
    assert!(!serde_json::to_string(&ConfigInputOptionsDto::default()).expect("serializes").contains("shared_burst"));
    let json = r#"{"shared_burst_secs":0}"#;
    let mut dto: ConfigInputOptionsDto = serde_json::from_str(json).expect("parses");
    assert_eq!(dto.shared_burst_secs, Some(0));
    assert_eq!(serde_json::to_string(&dto).expect("serializes"), json);
    assert!(!dto.is_empty(), "0 is a setting of its own");
    dto.clean();
    assert_eq!(dto.shared_burst_secs, None);
    assert!(dto.is_empty());
}

#[test]
fn config_input_options_serializes_shared_skip_names() {
    let dto = ConfigInputOptionsDto {
        skip_live: true,
        skip_vod: true,
        skip_series: false,
        ..ConfigInputOptionsDto::default()
    };

    let value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&dto).expect("config input options should serialize"))
            .expect("serialized json should parse");

    assert_eq!(value.get("skip_live"), Some(&serde_json::Value::Bool(true)));
    assert_eq!(value.get("skip_vod"), Some(&serde_json::Value::Bool(true)));
    assert!(value.get("xtream_skip_live").is_none());
    assert!(value.get("stalker_skip_vod").is_none());
}

#[test]
fn config_input_options_without_update_quality_remains_backward_compatible() -> Result<(), serde_json::Error> {
    let options: ConfigInputOptionsDto = serde_json::from_str("{}")?;
    let value = serde_json::to_value(&options)?;

    assert_eq!(options.update_quality, ConfigInputUpdateQualityDto::default());
    assert!(options.is_empty());
    assert!(value.get("update_quality").is_none());
    Ok(())
}

#[test]
fn config_input_options_update_quality_round_trips_and_keeps_options_non_empty() -> Result<(), serde_json::Error> {
    let options: ConfigInputOptionsDto = serde_json::from_value(serde_json::json!({
        "update_quality": {
            "live": 95,
            "vod": 90,
            "series": 100
        }
    }))?;

    assert!(!options.is_empty());
    assert_eq!(options.update_quality.live, 95);
    assert_eq!(options.update_quality.vod, 90);
    assert_eq!(options.update_quality.series, 100);
    assert_eq!(
        serde_json::to_value(options)?,
        serde_json::json!({
            "update_quality": {
                "live": 95,
                "vod": 90,
                "series": 100
            }
        })
    );
    Ok(())
}

#[test]
fn config_input_options_prepare_validates_update_quality() {
    let mut options: ConfigInputOptionsDto = serde_saphyr::from_str("update_quality:\n  live: 101\n")
        .expect("manually edited update quality should deserialize before validation");

    let error = options.prepare(None).expect_err("invalid update quality must be rejected");

    assert!(error.to_string().contains("options.update_quality.live"));
}

#[test]
fn config_input_options_clean_resets_update_quality() {
    let mut options = ConfigInputOptionsDto {
        update_quality: ConfigInputUpdateQualityDto { live: 95, vod: 90, series: 85 },
        ..ConfigInputOptionsDto::default()
    };

    options.clean();

    assert_eq!(options.update_quality, ConfigInputUpdateQualityDto::default());
    assert!(options.is_empty());
}

#[test]
fn flussonic_archive_window_config_validates_and_cleans() -> Result<(), Box<dyn std::error::Error>> {
    use crate::model::Prepare;
    let mut options: ConfigInputOptionsDto = serde_json::from_str(
        r#"{"flussonic_hls_catchup":"bounded_archive","flussonic_hls_catchup_max_duration_secs":1800}"#,
    )?;
    options.prepare(None)?;
    assert_eq!(options.flussonic_hls_catchup_max_duration_secs, 1800);
    assert_eq!(serde_json::from_str::<ConfigInputOptionsDto>(&serde_json::to_string(&options)?)?, options);
    for value in [0, 604801, u32::MAX] {
        options.flussonic_hls_catchup_max_duration_secs = value;
        assert!(options.prepare(None).is_err());
    }
    options.clean();
    assert_eq!(options.flussonic_hls_catchup_max_duration_secs, 14400);
    assert!(options.is_empty());
    assert!(serde_json::to_value(options)?.get("flussonic_hls_catchup_max_duration_secs").is_none());
    Ok(())
}

#[test]
fn flussonic_hls_catchup_round_trips_and_cleans() -> Result<(), serde_json::Error> {
    let defaults: ConfigInputOptionsDto = serde_json::from_str("{}")?;
    assert_eq!(defaults.flussonic_hls_catchup, super::super::FlussonicHlsCatchup::Native);
    assert!(serde_json::to_value(defaults)?.get("flussonic_hls_catchup").is_none());
    let mut options: ConfigInputOptionsDto = serde_json::from_str(r#"{"flussonic_hls_catchup":"bounded_archive"}"#)?;
    assert_eq!(options.flussonic_hls_catchup, super::super::FlussonicHlsCatchup::BoundedArchive);
    assert!(!options.is_empty());
    assert_eq!(serde_json::to_value(&options)?, serde_json::json!({"flussonic_hls_catchup": "bounded_archive"}));
    assert_eq!(serde_json::from_str::<ConfigInputOptionsDto>(&serde_json::to_string(&options)?)?, options);
    assert!(serde_json::from_str::<ConfigInputOptionsDto>(r#"{"flussonic_hls_catchup":"unknown"}"#).is_err());
    options.clean();
    assert_eq!(options.flussonic_hls_catchup, super::super::FlussonicHlsCatchup::Native);
    assert!(options.is_empty());
    Ok(())
}

#[test]
fn disable_hls_streaming_defaults_to_false() -> Result<(), serde_json::Error> {
    let options: ConfigInputOptionsDto = serde_json::from_str("{}")?;
    assert!(!options.disable_hls_streaming);
    Ok(())
}

#[test]
fn disable_hls_streaming_keeps_options_non_empty_and_clean_resets_it() {
    let mut options = ConfigInputOptionsDto { disable_hls_streaming: true, ..ConfigInputOptionsDto::default() };

    assert!(!options.is_empty());
    options.clean();
    assert!(!options.disable_hls_streaming);
    assert!(options.is_empty());
}

#[test]
fn disable_hls_streaming_round_trips() -> Result<(), serde_json::Error> {
    let options = ConfigInputOptionsDto { disable_hls_streaming: true, ..ConfigInputOptionsDto::default() };
    let json = serde_json::to_string(&options)?;
    let restored: ConfigInputOptionsDto = serde_json::from_str(&json)?;

    assert!(restored.disable_hls_streaming);
    Ok(())
}

#[test]
fn flussonic_hls_audio_tracks_round_trips_defaults_off_and_cleans() -> Result<(), serde_json::Error> {
    assert!(!ConfigInputOptionsDto::default().flussonic_hls_audio_tracks);
    let mut options = ConfigInputOptionsDto { flussonic_hls_audio_tracks: true, ..ConfigInputOptionsDto::default() };
    let json = serde_json::to_string(&options)?;
    let restored: ConfigInputOptionsDto = serde_json::from_str(&json)?;

    assert!(restored.flussonic_hls_audio_tracks);
    assert!(!options.is_empty());
    options.clean();
    assert!(!options.flussonic_hls_audio_tracks);
    assert!(options.is_empty());
    Ok(())
}

#[test]
fn user_agent_stream_index_round_trips_and_keeps_options_non_empty() -> Result<(), serde_json::Error> {
    let mut options = ConfigInputOptionsDto { user_agent_stream_index: true, ..ConfigInputOptionsDto::default() };
    let json = serde_json::to_string(&options)?;
    let restored: ConfigInputOptionsDto = serde_json::from_str(&json)?;

    assert!(restored.user_agent_stream_index);
    assert!(!options.is_empty());
    options.clean();
    assert!(!options.user_agent_stream_index);
    assert!(options.is_empty());
    Ok(())
}

#[test]
fn playback_provider_requires_defined_provider_and_is_trimmed() {
    let new_input = || ConfigInputDto {
        name: "bound".intern(),
        input_type: InputType::M3u,
        url: "http://playlist.example.com/list.m3u".to_string(),
        playback_provider: Some(" cdn ".to_string()),
        ..ConfigInputDto::default()
    };

    let err = new_input().prepare(0, false, &HashSet::new(), None).expect_err("undefined provider must fail");
    assert!(err.to_string().contains("playback_provider 'cdn' is not defined"), "Error: {err}");

    let mut input = new_input();
    input.prepare(0, false, &HashSet::from(["cdn".to_string()]), None).expect("defined provider is accepted");
    assert_eq!(input.playback_provider.as_deref(), Some("cdn"));
}

#[test]
fn playback_provider_round_trips_yaml() {
    let yaml = "name: bound\ntype: m3u\nurl: http://example.com/list.m3u\nplayback_provider: cdn\n";
    let dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("playback_provider should deserialize");
    assert_eq!(dto.playback_provider.as_deref(), Some("cdn"));
    assert!(serde_saphyr::to_string(&dto).expect("serialize").contains("playback_provider: cdn"));
}

fn sampling_dto(enabled: bool) -> ConfigInputOptionsDto {
    ConfigInputOptionsDto {
        container_extension_sampling: ContainerExtensionSamplingDto {
            enabled,
            ..ContainerExtensionSamplingDto::default()
        },
        ..ConfigInputOptionsDto::default()
    }
}

#[test]
fn container_extension_sampling_defaults_are_opt_out_and_bounded() {
    let dto = ContainerExtensionSamplingDto::default();
    assert!(!dto.enabled, "sampling stays off unless the input opts in");
    assert_eq!(dto.max_calls_per_update, 20);
    assert_eq!(dto.min_interval_secs, 3);
    assert_eq!(dto.stop_after_refusals, 2);
    assert!(dto.is_disabled());

    let mut options = ConfigInputOptionsDto::default();
    options.prepare(None).expect("defaults prepare");
    assert!(options.is_empty(), "an untouched block keeps the options empty");
}

#[test]
fn container_extension_sampling_parses_partial_blocks_with_defaults() {
    let yaml = "name: portal\ntype: stalker\nurl: http://portal.example/c/\noptions:\n  container_extension_sampling:\n    enabled: true\n";
    let dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("sampling block should deserialize");
    let sampling = dto.options.as_ref().expect("options").container_extension_sampling;
    assert!(sampling.enabled);
    assert_eq!(sampling.max_calls_per_update, 20);
    assert_eq!(sampling.min_interval_secs, 3);
    assert_eq!(sampling.stop_after_refusals, 2);

    let yaml = "name: portal\ntype: stalker\nurl: http://portal.example/c/\noptions:\n  container_extension_sampling:\n    enabled: true\n    max_calls_per_update: 200\n    min_interval_secs: 5\n    stop_after_refusals: 1\n";
    let dto: ConfigInputDto = serde_saphyr::from_str(yaml).expect("explicit limits should deserialize");
    let sampling = dto.options.as_ref().expect("options").container_extension_sampling;
    assert_eq!(sampling.max_calls_per_update, 200);
    assert_eq!(sampling.min_interval_secs, 5);
    assert_eq!(sampling.stop_after_refusals, 1);
}

#[test]
fn container_extension_sampling_validates_its_limits() {
    let cases = [
        (
            ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    max_calls_per_update: 0,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            },
            "max_calls_per_update",
        ),
        (
            ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    max_calls_per_update: 201,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            },
            "max_calls_per_update",
        ),
        (
            ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    min_interval_secs: 0,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            },
            "min_interval_secs",
        ),
        (
            ConfigInputOptionsDto {
                container_extension_sampling: ContainerExtensionSamplingDto {
                    stop_after_refusals: 0,
                    ..ContainerExtensionSamplingDto::default()
                },
                ..ConfigInputOptionsDto::default()
            },
            "stop_after_refusals",
        ),
    ];
    for (mut dto, field) in cases {
        let error = dto.prepare(None).expect_err("an out-of-range limit must be rejected");
        assert!(error.to_string().contains(field), "unexpected error for {field}: {error}");
    }

    let mut dto = sampling_dto(true);
    dto.prepare(None).expect("the default limits prepare");
    assert!(!dto.is_empty(), "an enabled block is part of the configuration");
}

#[test]
fn container_extension_sampling_block_is_omitted_while_disabled() {
    let dto = ConfigInputOptionsDto::default();
    let json = serde_json::to_string(&dto).expect("serialize");
    assert!(!json.contains("container_extension_sampling"), "a disabled block is not written: {json}");

    let mut enabled = sampling_dto(true);
    enabled.prepare(None).expect("prepare");
    let json = serde_json::to_string(&enabled).expect("serialize");
    assert!(json.contains("container_extension_sampling"), "an enabled block is written: {json}");
    let decoded: ConfigInputOptionsDto = serde_json::from_str(&json).expect("deserialize");
    assert!(decoded.container_extension_sampling.enabled);
}

#[test]
fn account_disabled_reason_defaults_to_auto_and_manual_roundtrips() {
    let auto: ConfigInputDto = serde_saphyr::from_str(
        "name: auto-root\ntype: xtream\nurl: http://provider.example\nusername: user\npassword: pass\naccount_disabled: true\n",
    )
    .expect("auto root should deserialize");
    assert_eq!(auto.account_disabled_reason, None);
    assert!(!auto.is_manually_disabled());

    let manual: ConfigInputDto = serde_saphyr::from_str(
        "name: manual-root\ntype: xtream\nurl: http://provider.example\nusername: user\npassword: pass\naccount_disabled: true\naccount_disabled_reason: manual\naliases:\n  - name: manual-alias\n    url: http://alias.example\n    username: a-user\n    password: a-pass\n    enabled: false\n    account_disabled_reason: manual\n",
    )
    .expect("manual root should deserialize");
    assert_eq!(manual.account_disabled_reason, Some(AccountDisableReason::Manual));
    assert!(manual.is_manually_disabled());
    let alias = manual.aliases.as_ref().expect("aliases")[0].clone();
    assert_eq!(alias.account_disabled_reason, Some(AccountDisableReason::Manual));
    assert!(alias.is_manually_disabled());

    let encoded = serde_saphyr::to_string(&manual).expect("manual root should serialize");
    assert!(encoded.contains("account_disabled_reason: manual"), "serialized form keeps the reason: {encoded}");
    let reparsed: ConfigInputDto = serde_saphyr::from_str(&encoded).expect("serialized form should reparse");
    assert_eq!(reparsed, manual);
}

#[test]
fn prepare_drops_disable_reason_of_enabled_accounts() {
    let mut dto = ConfigInputDto {
        name: "enabled-root".intern(),
        input_type: InputType::Xtream,
        url: "http://provider.example".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        account_disabled_reason: Some(AccountDisableReason::Manual),
        aliases: Some(vec![ConfigInputAliasDto {
            name: "enabled-alias".intern(),
            url: "http://alias.example".to_string(),
            username: Some("a-user".to_string()),
            password: Some("a-pass".to_string()),
            enabled: true,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            ..ConfigInputAliasDto::default()
        }]),
        ..ConfigInputDto::default()
    };
    prepare_dto(&mut dto).expect("enabled accounts should prepare");
    assert_eq!(dto.account_disabled_reason, None);
    assert_eq!(dto.aliases.as_ref().expect("aliases")[0].account_disabled_reason, None);

    let mut dto = ConfigInputDto {
        name: "disabled-root".intern(),
        input_type: InputType::Xtream,
        url: "http://provider.example".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        account_disabled: true,
        account_disabled_reason: Some(AccountDisableReason::Manual),
        aliases: Some(vec![ConfigInputAliasDto {
            name: "disabled-alias".intern(),
            url: "http://alias.example".to_string(),
            username: Some("a-user".to_string()),
            password: Some("a-pass".to_string()),
            enabled: false,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            ..ConfigInputAliasDto::default()
        }]),
        ..ConfigInputDto::default()
    };
    prepare_dto(&mut dto).expect("disabled accounts should prepare");
    assert_eq!(dto.account_disabled_reason, Some(AccountDisableReason::Manual));
    assert_eq!(dto.aliases.as_ref().expect("aliases")[0].account_disabled_reason, Some(AccountDisableReason::Manual));
}

#[test]
fn automatic_disable_drops_stale_manual_reason_of_enabled_account() {
    let mut dto = ConfigInputDto {
        name: "stale-root".intern(),
        input_type: InputType::Xtream,
        url: "http://provider.example".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        account_disabled_reason: Some(AccountDisableReason::Manual),
        aliases: Some(vec![ConfigInputAliasDto {
            name: "stale-alias".intern(),
            url: "http://alias.example".to_string(),
            username: Some("a-user".to_string()),
            password: Some("a-pass".to_string()),
            enabled: true,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            ..ConfigInputAliasDto::default()
        }]),
        ..ConfigInputDto::default()
    };
    assert!(dto.update_account_expiration_date("stale-root", 100, true).expect("root update"));
    assert!(dto.account_disabled);
    assert_eq!(dto.account_disabled_reason, None);
    assert_eq!(dto.exp_date, Some(100));
    assert!(dto.update_account_expiration_date("stale-alias", 100, true).expect("alias update"));
    let alias = &dto.aliases.as_ref().expect("aliases")[0];
    assert!(!alias.enabled);
    assert_eq!(alias.account_disabled_reason, None);
    assert_eq!(alias.exp_date, Some(100));

    let mut manual = ConfigInputDto {
        name: "manual-root".intern(),
        input_type: InputType::Xtream,
        url: "http://provider.example".to_string(),
        username: Some("user".to_string()),
        password: Some("pass".to_string()),
        account_disabled: true,
        account_disabled_reason: Some(AccountDisableReason::Manual),
        aliases: Some(vec![ConfigInputAliasDto {
            name: "manual-alias".intern(),
            url: "http://alias.example".to_string(),
            username: Some("a-user".to_string()),
            password: Some("a-pass".to_string()),
            enabled: false,
            account_disabled_reason: Some(AccountDisableReason::Manual),
            ..ConfigInputAliasDto::default()
        }]),
        ..ConfigInputDto::default()
    };
    assert!(manual.update_account_expiration_date("manual-root", 100, true).expect("manual root update"));
    assert_eq!(manual.account_disabled_reason, Some(AccountDisableReason::Manual));
    assert!(manual.update_account_expiration_date("manual-alias", 100, true).expect("manual alias update"));
    assert_eq!(
        manual.aliases.as_ref().expect("aliases")[0].account_disabled_reason,
        Some(AccountDisableReason::Manual)
    );
}

#[test]
fn after_operator_edit_marks_newly_excluded_account_manual() {
    assert_eq!(AccountDisableReason::after_operator_edit(false, true, None), Some(AccountDisableReason::Manual));
    assert_eq!(
        AccountDisableReason::after_operator_edit(false, true, Some(AccountDisableReason::Auto)),
        Some(AccountDisableReason::Manual)
    );
}

#[test]
fn after_operator_edit_clears_reason_when_account_enabled_again() {
    assert_eq!(AccountDisableReason::after_operator_edit(true, false, Some(AccountDisableReason::Manual)), None);
    assert_eq!(AccountDisableReason::after_operator_edit(true, false, None), None);
}

#[test]
fn after_operator_edit_keeps_reason_when_disabled_state_unchanged() {
    // Untouched automatic exclusion stays automatic (no reason).
    assert_eq!(AccountDisableReason::after_operator_edit(true, true, None), None);
    // Untouched manual exclusion stays manual.
    assert_eq!(
        AccountDisableReason::after_operator_edit(true, true, Some(AccountDisableReason::Manual)),
        Some(AccountDisableReason::Manual)
    );
    // Toggle on then off ends enabled with no reason, same as the original.
    assert_eq!(AccountDisableReason::after_operator_edit(false, false, None), None);
    // Toggle off then on ends excluded with the original reason, same as untouched.
    assert_eq!(
        AccountDisableReason::after_operator_edit(true, true, Some(AccountDisableReason::Manual)),
        Some(AccountDisableReason::Manual)
    );
}
