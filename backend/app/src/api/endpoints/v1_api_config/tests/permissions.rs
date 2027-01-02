use super::super::permissions::{filter_api_proxy_by_permissions, filter_app_config_by_permissions};
use shared::model::{
    ApiProxyConfigDto, ApiProxyServerInfoDto, AppConfigDto, ConfigDto, Permission, PermissionSet, SourcesConfigDto,
    TargetUserDto, TemplateDefinitionDto,
};
use std::sync::Arc;

#[test]
fn filter_app_config_exposes_library_directory_names_without_config_read() {
    use shared::model::{LibraryConfigDto, LibraryContentType, LibraryDirectoryInfoDto, LibraryScanDirectoryDto};

    let dto = |path: &str, name: &str, content_type: LibraryContentType| LibraryScanDirectoryDto {
        path: path.to_string(),
        name: name.to_string(),
        content_type,
        ..LibraryScanDirectoryDto::default()
    };
    let mut app_config = AppConfigDto {
        config: ConfigDto {
            storage_dir: Some(String::from("storage")),
            library: Some(LibraryConfigDto {
                scan_directories: vec![
                    dto("/secret/media", "", LibraryContentType::Music),
                    dto("/films", "films", LibraryContentType::Movie),
                ],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };

    filter_app_config_by_permissions(&mut app_config, Some(Permission::SourceRead.into()), false, false);

    assert!(app_config.config.library.is_none(), "the config stays masked without ConfigRead");
    assert!(app_config.config.storage_dir.is_none());
    assert_eq!(
        app_config.library_directories,
        [
            LibraryDirectoryInfoDto { name: "media".to_string(), content_type: LibraryContentType::Music },
            LibraryDirectoryInfoDto { name: "films".to_string(), content_type: LibraryContentType::Movie },
        ]
    );

    let mut unauthorized = AppConfigDto {
        config: ConfigDto {
            library: Some(LibraryConfigDto {
                scan_directories: vec![dto("/secret/media", "", LibraryContentType::Music)],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };
    filter_app_config_by_permissions(&mut unauthorized, Some(Permission::UserRead.into()), false, false);
    assert!(unauthorized.library_directories.is_empty(), "names need SourceRead");
}

#[test]
fn library_directory_names_are_listed_without_web_auth() {
    use shared::model::{LibraryConfigDto, LibraryContentType, LibraryDirectoryInfoDto, LibraryScanDirectoryDto};

    let dto = |path: &str, name: &str, content_type: LibraryContentType| LibraryScanDirectoryDto {
        path: path.to_string(),
        name: name.to_string(),
        content_type,
        ..LibraryScanDirectoryDto::default()
    };
    let mut app_config = AppConfigDto {
        config: ConfigDto {
            library: Some(LibraryConfigDto {
                scan_directories: vec![
                    dto("/secret/media", "", LibraryContentType::Music),
                    dto("/films", "films", LibraryContentType::Movie),
                ],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };

    filter_app_config_by_permissions(&mut app_config, None, false, false);

    assert_eq!(
        app_config.library_directories,
        [
            LibraryDirectoryInfoDto { name: "media".to_string(), content_type: LibraryContentType::Music },
            LibraryDirectoryInfoDto { name: "films".to_string(), content_type: LibraryContentType::Movie },
        ]
    );
    assert!(app_config.config.library.is_some(), "the no-auth listing keeps the config itself");
}

fn make_test_api_proxy() -> ApiProxyConfigDto {
    ApiProxyConfigDto {
        server: vec![ApiProxyServerInfoDto {
            name: String::from("main"),
            protocol: String::from("http"),
            host: String::from("localhost"),
            port: None,
            timezone: String::from("UTC"),
            message: String::from("hello"),
            path: None,
        }],
        user: vec![TargetUserDto { target: String::from("target-a"), credentials: vec![] }],
        use_user_db: true,
        auth_error_status: 401,
        credential_generation: shared::model::CredentialGenerationDto::default(),
    }
}

#[test]
fn filter_app_config_clears_unauthorized_sections() {
    let permissions: PermissionSet = Permission::ConfigRead.into();
    let mut app_config = AppConfigDto {
        config: ConfigDto { storage_dir: Some(String::from("storage")), ..ConfigDto::default() },
        sources: SourcesConfigDto {
            epg_sources: None,
            inputs: vec![],
            sources: vec![],
            provider: Some(vec![]),
            templates: Some(vec![]),
        },
        mappings: None,
        templates: Some(TemplateDefinitionDto::default()),
        api_proxy: Some(make_test_api_proxy()),
        subsonic_enabled: false,
        music_enabled: false,
        library_directories: Vec::new(),
    };

    filter_app_config_by_permissions(&mut app_config, Some(permissions), false, false);

    assert_eq!(app_config.config.storage_dir.as_deref(), Some("storage"));
    assert_eq!(app_config.sources, SourcesConfigDto::default());
    assert!(app_config.templates.is_none());

    let api_proxy = app_config.api_proxy.expect("api proxy should remain present");
    assert_eq!(api_proxy.server.len(), 1);
    assert_eq!(api_proxy.user, [] as [shared::model::TargetUserDto; 0]);
    assert!(api_proxy.use_user_db);
}

#[test]
fn filter_api_proxy_keeps_user_and_sanitized_server_section_with_user_read() {
    let permissions: PermissionSet = Permission::UserRead.into();
    let mut api_proxy = make_test_api_proxy();

    filter_api_proxy_by_permissions(&mut api_proxy, permissions);

    assert_eq!(api_proxy.server.len(), 1);
    assert_eq!(api_proxy.server[0].name, "main");
    assert_eq!(api_proxy.server[0].protocol.len(), 0);
    assert_eq!(api_proxy.server[0].host.len(), 0);
    assert!(api_proxy.server[0].port.is_none());
    assert_eq!(api_proxy.server[0].timezone.len(), 0);
    assert_eq!(api_proxy.server[0].message.len(), 0);
    assert!(api_proxy.server[0].path.is_none());
    assert_eq!(api_proxy.user.len(), 1);
    assert!(!api_proxy.use_user_db);
    assert_eq!(api_proxy.auth_error_status, 403);
}

#[test]
fn filter_api_proxy_keeps_sanitized_server_section_with_user_write() {
    let permissions: PermissionSet = Permission::UserWrite.into();
    let mut api_proxy = make_test_api_proxy();

    filter_api_proxy_by_permissions(&mut api_proxy, permissions);

    assert_eq!(api_proxy.server.len(), 1);
    assert_eq!(api_proxy.server[0].name, "main");
    assert_eq!(api_proxy.server[0].host.len(), 0);
    assert_eq!(api_proxy.user.len(), 0);
}

#[test]
fn filter_api_proxy_clears_all_for_unrelated_permission() {
    let permissions: PermissionSet = Permission::SystemRead.into();
    let mut api_proxy = make_test_api_proxy();

    filter_api_proxy_by_permissions(&mut api_proxy, permissions);

    assert_eq!(api_proxy.server.len(), 0);
    assert_eq!(api_proxy.user.len(), 0);
    assert!(!api_proxy.use_user_db);
    assert_eq!(api_proxy.auth_error_status, 403);
}

#[test]
fn filter_app_config_keeps_targets_and_clears_sources_for_user_read_without_source_read() {
    let permissions: PermissionSet = Permission::UserRead.into();
    let mut app_config = AppConfigDto {
        config: ConfigDto { storage_dir: Some(String::from("storage")), ..ConfigDto::default() },
        sources: SourcesConfigDto {
            epg_sources: None,
            inputs: vec![shared::model::ConfigInputDto {
                name: Arc::from("secret-provider"),
                url: String::from("http://secret-provider/get.php?username=foo&password=bar"),
                ..Default::default()
            }],
            sources: vec![shared::model::ConfigSourceDto {
                inputs: vec![Arc::from("secret-provider")],
                targets: vec![shared::model::ConfigTargetDto {
                    id: 1,
                    enabled: false,
                    name: String::from("Default"),
                    curation: Some(
                        serde_json::from_value(
                            serde_json::json!({"tmdb": {"api": {"access_token": "discovery-secret"}}}),
                        )
                        .unwrap(),
                    ),
                    output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto {
                        filename: Some(String::from("secret.m3u")),
                        ..Default::default()
                    })],
                    filter: shared::model::ConfigTargetFilterDto {
                        processing: Some(String::from("group ~ 'secret'")),
                        ..Default::default()
                    },
                    watch: Some(vec![shared::model::ConfigWatchDto::channels("watch-expr")]),
                    mapping: Some(vec![String::from("mapping-name")]),
                    ..Default::default()
                }],
            }],
            provider: Some(vec![]),
            templates: Some(vec![]),
        },
        mappings: None,
        templates: Some(TemplateDefinitionDto::default()),
        api_proxy: Some(make_test_api_proxy()),
        subsonic_enabled: false,
        music_enabled: false,
        library_directories: Vec::new(),
    };

    filter_app_config_by_permissions(&mut app_config, Some(permissions), false, false);

    assert_eq!(app_config.config.storage_dir, None);
    assert_eq!(app_config.sources.inputs.len(), 0);
    assert!(app_config.sources.provider.is_none());
    assert!(app_config.sources.templates.is_none());
    assert!(app_config.mappings.is_none());
    assert!(app_config.templates.is_none());
    assert_eq!(app_config.sources.sources.len(), 1);
    assert_eq!(app_config.sources.sources[0].inputs.len(), 0);
    assert_eq!(app_config.sources.sources[0].targets.len(), 1);

    let target = &app_config.sources.sources[0].targets[0];
    assert_eq!(target.name, "Default");
    assert_eq!(target.id, 1);
    assert_eq!(target.enabled, shared::model::ConfigTargetDto::default().enabled);
    assert_eq!(target.output.len(), 0);
    assert!(target.curation.is_none(), "identity-only access must not disclose discovery credentials");
    assert!(target.filter.is_empty());
    assert!(target.options.is_none());
    assert!(target.sort.is_none());
    assert!(target.rename.is_none());
    assert!(target.mapping.is_none());
    assert!(target.favourites.is_none());
    assert!(target.watch.is_none());

    let api_proxy = app_config.api_proxy.expect("api proxy should remain present");
    assert_eq!(api_proxy.server.len(), 1);
    assert_eq!(api_proxy.server[0].name, "main");
    assert_eq!(api_proxy.server[0].host.len(), 0);
    assert_eq!(api_proxy.user.len(), 1);
}

#[test]
fn filter_app_config_exposes_subsonic_enabled_without_config_read() {
    let permissions: PermissionSet = Permission::UserRead.into();
    let mut app_config = AppConfigDto {
        config: ConfigDto {
            storage_dir: Some(String::from("storage")),
            subsonic: Some(shared::model::SubsonicConfigDto {
                enabled: true,
                ..shared::model::SubsonicConfigDto::default()
            }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };

    filter_app_config_by_permissions(&mut app_config, Some(permissions), true, false);

    assert_eq!(app_config.config.storage_dir, None, "config stays masked without ConfigRead");
    assert!(app_config.config.subsonic.is_none(), "the subsonic block stays masked without ConfigRead");
    let body = serde_json::to_value(&app_config).expect("app config should serialize");
    assert_eq!(body["subsonic_enabled"], serde_json::json!(true));
    assert_eq!(body["music_enabled"], serde_json::json!(true), "the music flag stays visible without ConfigRead");
}

#[test]
fn filter_app_config_subsonic_enabled_comes_from_the_live_config() {
    let saved_on = |enabled: bool| AppConfigDto {
        config: ConfigDto {
            subsonic: Some(shared::model::SubsonicConfigDto { enabled, ..shared::model::SubsonicConfigDto::default() }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };

    let mut running_off = saved_on(true);
    filter_app_config_by_permissions(&mut running_off, Some(Permission::UserRead.into()), false, true);
    assert!(!running_off.subsonic_enabled, "the saved block must not set the live flag");
    assert!(running_off.music_enabled, "a usable music catalog sets the music flag without REST");

    let mut running_on = saved_on(false);
    filter_app_config_by_permissions(&mut running_on, Some(Permission::UserRead.into()), true, false);
    assert!(running_on.subsonic_enabled, "the live flag must not wait for the saved block");
    assert!(running_on.music_enabled, "the REST switch alone also marks music usable");
}
