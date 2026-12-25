use super::*;

#[test]
fn prepare_rejects_blank_media_server_credentials_and_selectors() {
    let mut emby = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: "https://media.example.invalid".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            token: Some("   ".to_string()),
            api_key: Some(String::new()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };
    let err = prepare_dto(&mut emby).expect_err("blank token/api_key should be rejected");
    assert!(err.to_string().contains("requires media_server token/api_key"));

    let mut plex = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        media_server: Some(MediaServerInputConfigDto {
            account_token: Some("   ".to_string()),
            server_id: Some("   ".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };
    let err = prepare_dto(&mut plex).expect_err("blank plex token should be rejected");
    assert!(err.to_string().contains("requires media_server.account_token"));
}

#[test]
fn prepare_accepts_media_server_max_connections_as_stream_limit() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: "https://media.example.invalid".to_string(),
        max_connections: 1,
        media_server: Some(MediaServerInputConfigDto {
            token: Some("token-value".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("media_server inputs reuse max_connections stream-limit semantics");
}

#[test]
fn media_server_defaults_are_conservative() {
    let media_server = MediaServerInputConfigDto::default();

    assert_eq!(media_server.catalog.page_size, 100);
    assert_eq!(media_server.catalog.request_delay_ms, 250);
    assert!(media_server.catalog.include_media_sources);
    assert!(!media_server.allow_relay);
}

#[test]
fn media_server_library_key_selector_accepts_numeric_yaml_scalars() {
    let media_server =
        serde_json::from_str::<MediaServerInputConfigDto>(r#"{"libraries":[{"key":10,"kind":"movies"}]}"#)
            .expect("numeric YAML-like key selectors should deserialize as strings");

    assert_eq!(
        media_server.libraries,
        vec![MediaServerLibrarySelector::Detailed(MediaServerLibrarySelectorDetailsDto {
            key: Some("10".to_string()),
            kind: Some(MediaServerLibraryKind::Movies),
            ..MediaServerLibrarySelectorDetailsDto::default()
        })]
    );

    let by_id = serde_json::from_str::<MediaServerInputConfigDto>(r#"{"libraries":[{"id":42,"kind":"tvshows"}]}"#)
        .expect("numeric id selectors should deserialize as strings");
    assert_eq!(
        by_id.libraries,
        vec![MediaServerLibrarySelector::Detailed(MediaServerLibrarySelectorDetailsDto {
            id: Some("42".to_string()),
            kind: Some(MediaServerLibraryKind::TvShows),
            ..MediaServerLibrarySelectorDetailsDto::default()
        })]
    );
}

#[test]
fn media_server_enrichment_block_is_not_part_of_schema() {
    let err = serde_json::from_str::<MediaServerInputConfigDto>(
        r#"{"libraries":["Movies"],"enrichment":{"ffprobe":true,"tmdb_lookup":true,"fetch_images":true}}"#,
    )
    .expect_err("media_server.enrichment must not be accepted");

    assert!(err.to_string().contains("unknown field `enrichment`"));
}

#[test]
fn removed_media_server_options_are_rejected() {
    for (json, field) in [
        (r#"{"libraries":["Movies"],"playback":{"allow_transcode":true}}"#, "playback"),
        (r#"{"libraries":["Movies"],"image_policy":"disabled"}"#, "image_policy"),
        (r#"{"libraries":["Movies"],"catalog":{"refresh_mode":"scheduled"}}"#, "refresh_mode"),
        (r#"{"libraries":["Movies"],"catalog":{"refresh_on_startup":true}}"#, "refresh_on_startup"),
        (r#"{"libraries":["Movies"],"catalog":{"include_paths":true}}"#, "include_paths"),
        (r#"{"libraries":["Movies"],"catalog":{"include_file_paths":true}}"#, "include_file_paths"),
        (r#"{"libraries":["Movies"],"catalog":{"include_user_state":true}}"#, "include_user_state"),
    ] {
        let err =
            serde_json::from_str::<MediaServerInputConfigDto>(json).expect_err("removed options must be rejected");

        assert!(err.to_string().contains(&format!("unknown field `{field}`")), "{field}: {err}");
    }
}

#[test]
fn prepare_accepts_emby_media_server_with_token_and_library() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: " https://media.example.invalid/ ".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            token: Some(" token-value ".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("emby media_server config should prepare");

    assert_eq!(dto.url, "https://media.example.invalid/");
    assert!(dto.input_type.is_media_server());
    assert_eq!(dto.media_server.as_ref().and_then(|media_server| media_server.token.as_deref()), Some("token-value"));
}

#[test]
fn prepare_rejects_media_server_without_media_server_block() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: "https://media.example.invalid".to_string(),
        ..ConfigInputDto::default()
    };

    let err = prepare_dto(&mut dto).expect_err("media_server block should be mandatory");
    assert!(err.to_string().contains("media_server configuration is mandatory"));
}

#[test]
fn prepare_allows_disabled_media_server_input_with_incomplete_config() {
    let mut dto = ConfigInputDto {
        name: "disabled_plex".intern(),
        input_type: InputType::Plex,
        enabled: false,
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("disabled media_server input should not require active playback/catalog config");
    assert_eq!(dto.input_type, InputType::Plex);
    assert!(!dto.enabled);
}

#[test]
fn prepare_normalizes_disabled_media_server_config_without_enforcing_invariants() {
    let mut dto = ConfigInputDto {
        name: "disabled_emby".intern(),
        input_type: InputType::Emby,
        enabled: false,
        media_server: Some(MediaServerInputConfigDto {
            token: Some(" token-value ".to_string()),
            libraries: vec![MediaServerLibrarySelector::Name("   ".to_string())],
            catalog: MediaServerCatalogConfigDto { page_size: 0, ..MediaServerCatalogConfigDto::default() },
            ..MediaServerInputConfigDto::default()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("disabled media_server input can preserve incomplete config for later repair");
    let media_server = dto.media_server.as_ref().expect("media_server config should be preserved");
    assert_eq!(media_server.token.as_deref(), Some("token-value"));
    assert!(media_server.libraries[0].is_empty());
}

#[test]
fn prepare_rejects_emby_media_server_without_input_url() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        media_server: Some(MediaServerInputConfigDto {
            token: Some("token-value".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    let err = prepare_dto(&mut dto).expect_err("emby media_server input should require a direct server URL");
    assert!(err.to_string().contains("url is mandatory for input type emby"));
}

#[test]
fn prepare_rejects_media_server_provider_scheme_url() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: " provider://media-server ".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            token: Some("token-value".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    let err = prepare_dto(&mut dto).expect_err("media_server input must not use provider URLs");
    assert!(err.to_string().contains("does not support batch:// or provider://"));
}

#[test]
fn prepare_rejects_plex_without_token_or_server_selector() {
    let mut without_token = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        media_server: Some(MediaServerInputConfigDto {
            server_id: Some("server".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };
    let err = prepare_dto(&mut without_token).expect_err("plex token should be mandatory");
    assert!(err.to_string().contains("requires media_server.account_token"));

    let mut without_selector = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        media_server: Some(MediaServerInputConfigDto {
            account_token: Some("token".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };
    let err = prepare_dto(&mut without_selector).expect_err("plex server selector should be mandatory");
    assert!(err.to_string().contains("requires a server selector"));
}

#[test]
fn prepare_accepts_plex_without_input_url_when_discovery_is_configured() {
    let mut dto = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        media_server: Some(MediaServerInputConfigDto {
            account_token: Some("token".to_string()),
            server_id: Some("server".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("plex discovery config should not require input.url");
    assert_eq!(dto.input_type, InputType::Plex);
}

#[test]
fn prepare_accepts_plex_media_server_with_direct_url_without_selector() {
    let mut dto = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        url: "https://plex.example.invalid".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            token: Some("token".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    prepare_dto(&mut dto).expect("direct Plex URL should not require MyPlex server selector");
    assert_eq!(dto.input_type, InputType::Plex);
}

#[test]
fn prepare_rejects_plex_direct_url_without_server_token() {
    let mut dto = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        url: "https://plex.example.invalid".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            account_token: Some("account-token".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    let err = prepare_dto(&mut dto).expect_err("direct Plex URL requires the PMS server token");
    assert!(err.to_string().contains("requires media_server.token"));
}

#[test]
fn prepare_rejects_plex_discovery_without_account_token() {
    let mut dto = ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        media_server: Some(MediaServerInputConfigDto {
            token: Some("server-token".to_string()),
            server_id: Some("server".to_string()),
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    };

    let err = prepare_dto(&mut dto).expect_err("Plex discovery requires the MyPlex account token");
    assert!(err.to_string().contains("requires media_server.account_token"));
}

#[test]
fn prepare_type_does_not_validate_media_server_config() {
    let mut dto = ConfigInputDto {
        name: "emby_media_server".intern(),
        input_type: InputType::Emby,
        url: "https://media.example.invalid".to_string(),
        ..ConfigInputDto::default()
    };

    dto.prepare_type().expect("prepare_type only normalizes type/url");
    let err = prepare_dto(&mut dto).expect_err("full prepare should validate missing media_server block");
    assert!(err.to_string().contains("media_server configuration is mandatory"));
}

fn plex_dto_with_collection_groups(collection_groups: Vec<MediaServerCollectionGroupDto>) -> ConfigInputDto {
    ConfigInputDto {
        name: "plex_media_server".intern(),
        input_type: InputType::Plex,
        url: "https://plex.example.invalid".to_string(),
        media_server: Some(MediaServerInputConfigDto {
            token: Some("token".to_string()),
            collection_groups,
            ..media_server_config_with_library()
        }),
        ..ConfigInputDto::default()
    }
}

#[test]
fn collection_groups_deserialize_trim_and_stay_out_of_the_default_serialization() {
    let media_server = serde_json::from_str::<MediaServerInputConfigDto>(
        r#"{"libraries":["Movies"],"collection_groups":[{"pattern":" ^(Netflix|Crave) Movies$ ","group":" $1 "},{"pattern":"^Apple TV"}]}"#,
    )
    .expect("collection_groups should deserialize");
    let mut dto = plex_dto_with_collection_groups(media_server.collection_groups);

    prepare_dto(&mut dto).expect("valid collection_groups should prepare");

    let media_server = dto.media_server.as_ref().expect("media_server block");
    assert_eq!(
        media_server.collection_groups,
        vec![
            MediaServerCollectionGroupDto {
                pattern: "^(Netflix|Crave) Movies$".to_string(),
                group: Some("$1".to_string())
            },
            MediaServerCollectionGroupDto { pattern: "^Apple TV".to_string(), group: None },
        ]
    );
    let json = serde_json::to_string(&media_server.collection_groups[1]).expect("rule serializes");
    assert_eq!(json, r#"{"pattern":"^Apple TV"}"#);
    let json = serde_json::to_string(&media_server_config_with_library()).expect("media_server serializes");
    assert!(!json.contains("collection_groups"), "{json}");

    let err = serde_json::from_str::<MediaServerInputConfigDto>(
        r#"{"libraries":["Movies"],"collection_groups":[{"pattern":"^Netflix","name":"Netflix"}]}"#,
    )
    .expect_err("unknown rule keys must be rejected");
    assert!(err.to_string().contains("unknown field `name`"), "{err}");
}

#[test]
fn collection_group_resolves_captures_and_falls_back_to_the_collection_title() {
    let rule = |pattern: &str, group: Option<&str>| MediaServerCollectionGroupDto {
        pattern: pattern.to_string(),
        group: group.map(str::to_string),
    };

    let captured = rule(r"^(?P<provider>Netflix|Crave) (Movies|Shows)$", Some("$1"));
    assert_eq!(captured.resolve_group("Netflix Movies").as_deref(), Some("Netflix"));
    assert_eq!(captured.resolve_group("Crave Shows").as_deref(), Some("Crave"));
    assert_eq!(captured.resolve_group("Action Movies"), None);
    assert_eq!(
        rule(r"^(?P<provider>Netflix) Movies$", Some("${provider} (Plex)")).resolve_group("Netflix Movies").as_deref(),
        Some("Netflix (Plex)")
    );
    assert_eq!(rule("^Netflix", Some("Streaming")).resolve_group("Netflix Movies").as_deref(), Some("Streaming"));
    assert_eq!(rule("^Netflix", None).resolve_group("Netflix Movies").as_deref(), Some("Netflix Movies"));
    // A capture that did not take part leaves a blank name, which assigns no group.
    assert_eq!(rule("^Netflix( .+)?$", Some("$1")).resolve_group("Netflix"), None);
}

#[test]
fn prepare_rejects_invalid_collection_groups() {
    for (pattern, expected) in [("  ", "pattern must not be empty"), ("^(Netflix", "not a valid regular expression")] {
        let mut dto = plex_dto_with_collection_groups(vec![MediaServerCollectionGroupDto {
            pattern: pattern.to_string(),
            group: None,
        }]);

        let err = prepare_dto(&mut dto).expect_err("invalid collection_groups pattern must be rejected");

        assert!(err.to_string().contains(expected), "{pattern}: {err}");
        assert!(err.to_string().contains("plex_media_server"), "{err}");
    }
}

#[test]
fn prepare_rejects_collection_groups_for_other_media_servers() {
    for input_type in [InputType::Emby, InputType::Jellyfin, InputType::Silo] {
        let mut dto = plex_dto_with_collection_groups(vec![MediaServerCollectionGroupDto {
            pattern: "^Netflix".to_string(),
            group: None,
        }]);
        dto.input_type = input_type;

        let err = prepare_dto(&mut dto).expect_err("collection_groups are Plex only");

        assert!(err.to_string().contains("collection_groups is only supported for input type plex"), "{err}");
    }
}
