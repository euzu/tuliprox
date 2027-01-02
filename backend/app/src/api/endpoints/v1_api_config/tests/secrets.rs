use super::{
    super::{
        main_config::save_config_main,
        permissions::filter_app_config_by_permissions,
        revision::read_file_revision,
        routes::v1_api_config_register_with_permissions,
        secrets::{
            masked_field_without_stored_value, restore_checked_field_refs, restore_signing_secrets,
            restore_subsonic_secrets_from_written, restore_written_scrobbling,
        },
        sources_config::save_config_sources,
    },
    app_state, config_endpoint_body,
};
use crate::api::config_file::ConfigFile;
use axum::http::StatusCode;
use shared::{
    model::{AppConfigDto, ConfigDto, Permission},
    utils::HEADER_IF_MATCH,
};
use std::sync::Arc;

#[cfg(feature = "plugins")]
mod plugin_input_secrets {
    use super::super::super::secrets::{mask_sources_plugin_config, merge_sources_plugin_config};
    use shared::model::{ConfigInputDto, SourcesConfigDto, REDACTED_SECRET};

    fn sources(entries: &[(&str, &str, &str)]) -> SourcesConfigDto {
        SourcesConfigDto {
            inputs: entries
                .iter()
                .map(|(name, plugin, token)| ConfigInputDto {
                    name: (*name).into(),
                    plugin: Some((*plugin).into()),
                    plugin_config: serde_json::json!({ "api_token": token, "library": "movies" })
                        .as_object()
                        .cloned()
                        .unwrap_or_default(),
                    ..ConfigInputDto::default()
                })
                .collect(),
            ..SourcesConfigDto::default()
        }
    }

    #[allow(clippy::unnecessary_wraps)]
    fn paths(plugin: &str) -> Option<Vec<String>> {
        if plugin == "media" {
            Some(vec!["api_token".to_string()])
        } else {
            Some(Vec::new())
        }
    }

    #[test]
    fn a_read_masks_the_secret_and_a_save_of_the_mask_keeps_the_stored_value() {
        let written = sources(&[("living-room", "media", "t-0k3n"), ("env", "media", "${env:TOKEN}")]);
        let mut read = sources(&[("living-room", "media", "resolved"), ("env", "media", "resolved")]);
        mask_sources_plugin_config(&mut read, &written, paths);
        assert_eq!(read.inputs[0].plugin_config["api_token"], REDACTED_SECRET);
        assert_eq!(read.inputs[0].plugin_config["library"], "movies");
        assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}", "a reference stays visible");

        merge_sources_plugin_config(&mut read, &written, paths).expect("merge succeeds");
        assert_eq!(read.inputs[0].plugin_config["api_token"], "t-0k3n");
        assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}");
    }

    #[test]
    fn a_mask_never_takes_the_secret_of_another_plugins_input() {
        let stored = sources(&[("living-room", "other", "t-0k3n")]);
        let mut incoming = sources(&[("living-room", "media", REDACTED_SECRET)]);
        assert!(merge_sources_plugin_config(&mut incoming, &stored, paths).is_err());
        assert_ne!(incoming.inputs[0].plugin_config.get("api_token").and_then(|v| v.as_str()), Some("t-0k3n"));
    }

    #[test]
    fn mask_sources_plugin_config_fails_closed_when_metadata_unavailable_and_merge_restores() {
        let written = sources(&[("living-room", "media", "t-0k3n"), ("env", "media", "${env:TOKEN}")]);
        let mut read = sources(&[("living-room", "media", "resolved"), ("env", "media", "resolved")]);
        // Metadata unavailable (returns None)
        mask_sources_plugin_config(&mut read, &written, |_| None);
        assert_eq!(read.inputs[0].plugin_config["api_token"], REDACTED_SECRET);
        assert_eq!(read.inputs[0].plugin_config["library"], REDACTED_SECRET);
        assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}", "env reference stays");

        // Merge restores the redacted values from stored
        merge_sources_plugin_config(&mut read, &written, |_| None).expect("stored input restores values");
        assert_eq!(read.inputs[0].plugin_config["api_token"], "t-0k3n");
        assert_eq!(read.inputs[0].plugin_config["library"], "movies");
        assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}");
    }

    #[test]
    fn merge_sources_plugin_config_rejects_redacted_secret_when_no_stored_input_exists() {
        let stored = SourcesConfigDto::default();
        let mut incoming = sources(&[("new-input", "media", REDACTED_SECRET)]);
        let err = merge_sources_plugin_config(&mut incoming, &stored, paths)
            .expect_err("should reject save when no stored input exists to restore redacted secret");
        assert!(err.contains("re-enter the secret"), "error should ask to re-enter secret: {err}");
    }
}

#[test]
fn config_filter_redacts_lastfm_secrets_and_keeps_env_references() {
    use shared::model::{
        LastFmConfigDto, ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto, REDACTED_SECRET,
    };

    let with_secrets = |api_key: Option<String>, api_secret: Option<String>| AppConfigDto {
        config: ConfigDto {
            subsonic: Some(SubsonicConfigDto {
                enabled: true,
                scrobbling: ScrobblingConfigDto {
                    listenbrainz: ListenBrainzConfigDto::default(),
                    lastfm: LastFmConfigDto { enabled: true, api_key, api_secret },
                },
                ..SubsonicConfigDto::default()
            }),
            ..ConfigDto::default()
        },
        ..AppConfigDto::default()
    };

    let mut literal = with_secrets(Some("key-123".to_string()), Some("secret-456".to_string()));
    filter_app_config_by_permissions(&mut literal, None, true, false);
    let lastfm = &literal.config.subsonic.as_ref().expect("subsonic block").scrobbling.lastfm;
    assert_eq!(lastfm.api_key.as_deref(), Some(REDACTED_SECRET));
    assert_eq!(lastfm.api_secret.as_deref(), Some(REDACTED_SECRET));

    let mut referenced =
        with_secrets(Some("${env:NC1_LFM_KEY}".to_string()), Some("${env:NC1_LFM_SECRET}".to_string()));
    filter_app_config_by_permissions(&mut referenced, None, true, false);
    let lastfm = &referenced.config.subsonic.as_ref().expect("subsonic block").scrobbling.lastfm;
    assert_eq!(lastfm.api_key.as_deref(), Some("${env:NC1_LFM_KEY}"));
    assert_eq!(lastfm.api_secret.as_deref(), Some("${env:NC1_LFM_SECRET}"));
}

#[test]
fn config_filter_redacts_signing_secret_and_restore_brings_it_back() {
    use shared::{
        model::{ConfigInputDto, ConfigInputOptionsDto, RedirectSigningDto, REDACTED_SECRET},
        utils::Internable,
    };

    fn app_with(secret: &str) -> AppConfigDto {
        let mut app = AppConfigDto::default();
        app.sources.inputs.push(ConfigInputDto {
            name: "signed".intern(),
            options: Some(ConfigInputOptionsDto {
                redirect_signing: Some(RedirectSigningDto { secret: secret.to_string(), ..Default::default() }),
                ..ConfigInputOptionsDto::default()
            }),
            ..ConfigInputDto::default()
        });
        app
    }

    let secret_of = |app: &AppConfigDto| {
        app.sources.inputs[0]
            .options
            .as_ref()
            .expect("options")
            .redirect_signing
            .as_ref()
            .expect("signing")
            .secret
            .clone()
    };

    let mut literal = app_with("literal-secret-value");
    filter_app_config_by_permissions(&mut literal, None, false, false);
    assert!(secret_of(&literal).starts_with(REDACTED_SECRET), "{}", secret_of(&literal));
    assert!(!secret_of(&literal).contains("literal-secret-value"));

    let stored = app_with("literal-secret-value");
    let mut plain_mask = app_with(REDACTED_SECRET);
    restore_signing_secrets(&mut plain_mask.sources, &stored.sources).expect("a plain mask goes by the name");
    assert_eq!(secret_of(&plain_mask), "literal-secret-value");

    let mut incoming = literal.sources.clone();
    restore_signing_secrets(&mut incoming, &stored.sources).expect("restore");
    assert_eq!(
        incoming.inputs[0].options.as_ref().expect("options").redirect_signing.as_ref().expect("signing").secret,
        "literal-secret-value"
    );

    let mut referenced = app_with("${env:TULIPROX_SIGNING_SECRET}");
    filter_app_config_by_permissions(&mut referenced, None, false, false);
    assert_eq!(secret_of(&referenced), "${env:TULIPROX_SIGNING_SECRET}");

    let mut orphan = literal.sources.clone();
    let empty = shared::model::SourcesConfigDto::default();
    assert!(restore_signing_secrets(&mut orphan, &empty).is_err(), "a mask without a stored value must fail");
}

#[test]
fn renamed_and_swapped_inputs_keep_their_own_signing_secret() {
    use shared::{
        model::{ConfigInputDto, ConfigInputOptionsDto, RedirectSigningDto},
        utils::Internable,
    };

    let input = |name: &str, secret: &str| ConfigInputDto {
        name: name.intern(),
        options: Some(ConfigInputOptionsDto {
            redirect_signing: Some(RedirectSigningDto { secret: secret.to_string(), ..Default::default() }),
            ..ConfigInputOptionsDto::default()
        }),
        ..ConfigInputDto::default()
    };
    let mut stored = AppConfigDto::default();
    stored.sources.inputs = vec![input("a", "secret-a"), input("b", "secret-b"), input("c", "secret-c")];
    let mut shown = stored.clone();
    filter_app_config_by_permissions(&mut shown, None, false, false);

    let mut incoming = shown.sources;
    incoming.inputs[0].name = "b".intern();
    incoming.inputs[1].name = "a".intern();
    incoming.inputs[2].name = "new".intern();
    restore_signing_secrets(&mut incoming, &stored.sources).expect("every mask has a stored secret");
    let secrets: Vec<(&str, &str)> = incoming
        .inputs
        .iter()
        .map(|input| {
            let signing = input.options.as_ref().and_then(|options| options.redirect_signing.as_ref());
            (input.name.as_ref(), signing.expect("signing").secret.as_str())
        })
        .collect();
    assert_eq!(secrets, vec![("b", "secret-a"), ("a", "secret-b"), ("new", "secret-c")]);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn save_config_main_accepts_lastfm_env_references_and_restores_a_redacted_secret() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{
        LastFmConfigDto, ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto, REDACTED_SECRET,
    };
    use tower::ServiceExt;

    std::env::set_var("NC1_LFM_KEY", "env-key-value");
    std::env::set_var("NC1_LFM_SECRET", "env-secret-value");
    std::env::set_var("NC1_LB_URL", "https://lb.example.test");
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
    let subsonic = |api_key: &str, api_secret: &str| SubsonicConfigDto {
        enabled: true,
        scrobbling: ScrobblingConfigDto {
            listenbrainz: ListenBrainzConfigDto { enabled: true, api_url: "${env:NC1_LB_URL}".to_string() },
            lastfm: LastFmConfigDto {
                enabled: true,
                api_key: Some(api_key.to_string()),
                api_secret: Some(api_secret.to_string()),
            },
        },
        ..SubsonicConfigDto::default()
    };
    let dto_with = |subsonic: SubsonicConfigDto| {
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18946;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.subsonic = Some(subsonic);
        dto
    };
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(&app));
    let post = |body: serde_json::Value| {
        let router = router.clone();
        let file = file.clone();
        async move {
            let revision = read_file_revision(file.to_str().unwrap()).await.unwrap();
            let response = router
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
            (status, String::from_utf8_lossy(&bytes).into_owned())
        }
    };

    // The documented env references validate once resolved on a
    // copy and stay unresolved in the written file.
    let referenced = dto_with(subsonic("${env:NC1_LFM_KEY}", "${env:NC1_LFM_SECRET}"));
    tokio::fs::write(&file, serde_saphyr::to_string(&referenced).unwrap()).await.unwrap();
    let (status, text) = post(serde_json::to_value(&referenced).unwrap()).await;
    let saved_referenced = tokio::fs::read_to_string(&file).await.unwrap();

    // A mask echoed back by the page restores the stored literal
    // instead of writing the mask over it.
    let literal = dto_with(subsonic("literal-key", "literal-secret"));
    tokio::fs::write(&file, serde_saphyr::to_string(&literal).unwrap()).await.unwrap();
    let masked = dto_with(subsonic(REDACTED_SECRET, REDACTED_SECRET));
    let (masked_status, masked_text) = post(serde_json::to_value(&masked).unwrap()).await;
    let saved_literal = tokio::fs::read_to_string(&file).await.unwrap();

    std::env::remove_var("NC1_LFM_KEY");
    std::env::remove_var("NC1_LFM_SECRET");
    std::env::remove_var("NC1_LB_URL");

    assert_eq!(status, StatusCode::OK, "env references must validate: {text}");
    assert!(saved_referenced.contains("${env:NC1_LFM_SECRET}"), "the placeholder stays written: {saved_referenced}");
    assert!(!saved_referenced.contains("env-secret-value"), "the resolved secret stays out: {saved_referenced}");
    assert!(!saved_referenced.contains("env-key-value"), "the resolved key stays out: {saved_referenced}");
    assert_eq!(masked_status, StatusCode::OK, "a redacted echo must save: {masked_text}");
    assert!(saved_literal.contains("literal-secret"), "the stored secret is restored: {saved_literal}");
    assert!(!saved_literal.contains(REDACTED_SECRET), "the mask is never written: {saved_literal}");
}

#[test]
fn artist_image_keys_are_masked_and_restored_like_the_lastfm_key() {
    use shared::model::{ArtistImagesConfigDto, SubsonicConfigDto, REDACTED_SECRET};

    std::env::set_var("NC1_FANART_KEY", "fanart-resolved-value");
    let images = |theaudiodb: &str, fanart: &str| ArtistImagesConfigDto {
        theaudiodb_api_key: Some(theaudiodb.to_string()),
        fanart_api_key: Some(fanart.to_string()),
        cache_days: 30,
    };
    let subsonic = |artist_images: ArtistImagesConfigDto| {
        Some(SubsonicConfigDto { enabled: true, artist_images, ..SubsonicConfigDto::default() })
    };

    // The read filter masks a literal key and keeps an env reference.
    let mut shown_config = AppConfigDto::default();
    shown_config.config.subsonic = subsonic(images("adb-real", "${env:NC1_FANART_KEY}"));
    filter_app_config_by_permissions(&mut shown_config, None, false, false);
    let shown = shown_config.config.subsonic.expect("subsonic block");
    assert_eq!(shown.artist_images.theaudiodb_api_key.as_deref(), Some(REDACTED_SECRET));
    assert_eq!(shown.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

    let written = ConfigDto { subsonic: subsonic(images("adb-real", "${env:NC1_FANART_KEY}")), ..ConfigDto::default() };

    // A masked echo on save restores the stored literal, and an
    // echoed resolved env value restores the reference.
    let mut incoming =
        ConfigDto { subsonic: subsonic(images(REDACTED_SECRET, "fanart-resolved-value")), ..ConfigDto::default() };
    restore_subsonic_secrets_from_written(&mut incoming, &written);
    let saved = incoming.subsonic.expect("subsonic block");
    assert_eq!(saved.artist_images.theaudiodb_api_key.as_deref(), Some("adb-real"));
    assert_eq!(saved.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

    // On read the written env reference wins over the resolved copy.
    let mut read =
        ConfigDto { subsonic: subsonic(images("adb-resolved", "fanart-resolved-value")), ..ConfigDto::default() };
    restore_written_scrobbling(&mut read, &written);
    let read_back = read.subsonic.expect("subsonic block");
    assert_eq!(read_back.artist_images.theaudiodb_api_key.as_deref(), Some("adb-resolved"));
    assert_eq!(read_back.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

    std::env::remove_var("NC1_FANART_KEY");
}

#[tokio::test]
async fn a_main_save_after_a_page_round_trip_keeps_env_references() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{MessagingConfigDto, TelegramMessagingConfigDto};
    use tower::ServiceExt;

    std::env::set_var("TPH1_PORT", "18981");
    std::env::set_var("TPH1_WEB_SECRET", "web-secret-handler-1");
    std::env::set_var("TPH1_REWRITE", "0123456789abcdef0123456789abcdef");
    std::env::set_var("TPH1_BOT", "bot-token-handler-1");
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: ${{env:TPH1_PORT}}\nstorage_dir: {}\nbackup_dir: {}\nweb_ui:\n  auth:\n    issuer: test\n    secret: ${{env:TPH1_WEB_SECRET}}\nreverse_proxy:\n  rewrite_secret: ${{env:TPH1_REWRITE}}\n  geoip:\n    enabled: false\nmessaging:\n  telegram:\n    bot_token: ${{env:TPH1_BOT}}\n    chat_ids: [\"1\"]\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
    tokio::fs::write(&config_file, yaml).await.unwrap();
    tokio::fs::write(&sources_file, "inputs: []\nsources: []\n").await.unwrap();
    let messaging_dto = MessagingConfigDto {
        telegram: Some(TelegramMessagingConfigDto {
            bot_token: "bot-token-handler-1".to_string(),
            chat_ids: vec!["1".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        messaging: Some(crate::model::MessagingConfig::from(&messaging_dto)),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(live);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    let (status, mut body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK);
    body["config"]["reverse_proxy"]["geoip"]["enabled"] = serde_json::json!(true);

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
    for reference in ["TPH1_PORT", "TPH1_WEB_SECRET", "TPH1_REWRITE", "TPH1_BOT"] {
        assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
    }
    for resolved in ["web-secret-handler-1", "bot-token-handler-1", "0123456789abcdef0123456789abcdef"] {
        assert!(!text.contains(resolved), "resolved value written: {text}");
    }
    let reread = crate::config_loader::read_config_file(config_file.to_str().unwrap(), true, false).expect("reread");
    assert!(reread.is_geoip_enabled(), "the unrelated change is written: {text}");
    assert_eq!(reread.messaging.expect("messaging").telegram.expect("telegram").bot_token, "bot-token-handler-1");
    for name in ["TPH1_PORT", "TPH1_WEB_SECRET", "TPH1_REWRITE", "TPH1_BOT"] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn a_sources_save_after_a_page_round_trip_keeps_env_references() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    for (name, value) in [
        ("TPH2_ALPHA_URL", "https://alpha.example/x"),
        ("TPH2_ALPHA_USER", "alpha-user-2"),
        ("TPH2_ALPHA_PASS", "alpha-pass-2"),
        ("TPH2_ALIAS_URL", "https://alias.example/x"),
        ("TPH2_ALIAS_USER", "alias-user-2"),
        ("TPH2_ALIAS_PASS", "alias-pass-2"),
        ("TPH2_BETA_PASS", "beta-pass-2"),
    ] {
        std::env::set_var(name, value);
    }
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let sources_file = temp.path().join("source.yml");
    tokio::fs::write(&config_file, "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
    let yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: ${env:TPH2_ALPHA_URL}\n    username: ${env:TPH2_ALPHA_USER}\n    password: ${env:TPH2_ALPHA_PASS}\n    aliases:\n      - name: alpha2\n        url: ${env:TPH2_ALIAS_URL}\n        username: ${env:TPH2_ALIAS_USER}\n        password: ${env:TPH2_ALIAS_PASS}\n  - name: beta\n    type: xtream\n    url: https://beta.example/x\n    username: betauser\n    password: ${env:TPH2_BETA_PASS}\nsources: []\n";
    tokio::fs::write(&sources_file, yaml).await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = crate::api::model::create_test_app_state(live);
    let mut paths = app.app_config.paths.load_full().as_ref().clone();
    paths.home_path = temp.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
    paths.template_file_path = Some(temp.path().join("template.yml").to_string_lossy().into_owned());
    paths.mapping_file_path = Some(temp.path().join("mapping.yml").to_string_lossy().into_owned());
    app.app_config.paths.store(Arc::new(paths));
    ConfigFile::load_sources(&app).await.unwrap();

    let (status, mut body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK);
    let inputs = body["sources"]["inputs"].as_array().expect("inputs").clone();
    body["sources"]["inputs"] = serde_json::json!([inputs[1], inputs[0]]);

    let router = axum::Router::new()
        .route("/config/sources", axum::routing::post(save_config_sources))
        .with_state(Arc::clone(&app));
    let revision = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/sources")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&body["sources"]).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

    let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
    for reference in [
        "TPH2_ALPHA_URL",
        "TPH2_ALPHA_USER",
        "TPH2_ALPHA_PASS",
        "TPH2_ALIAS_URL",
        "TPH2_ALIAS_USER",
        "TPH2_ALIAS_PASS",
        "TPH2_BETA_PASS",
    ] {
        assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
    }
    for resolved in ["alpha-pass-2", "alias-pass-2", "beta-pass-2", "https://alpha.example/x"] {
        assert!(!text.contains(resolved), "resolved value written: {text}");
    }
    let raw: serde_json::Value = shared::utils::yaml_from_str(&text).expect("parse written sources");
    assert_eq!(raw["inputs"][0]["name"], "beta");
    assert_eq!(raw["inputs"][0]["password"], "${env:TPH2_BETA_PASS}");
    assert_eq!(raw["inputs"][1]["password"], "${env:TPH2_ALPHA_PASS}");
    assert_eq!(raw["inputs"][1]["aliases"][0]["password"], "${env:TPH2_ALIAS_PASS}");
    for name in [
        "TPH2_ALPHA_URL",
        "TPH2_ALPHA_USER",
        "TPH2_ALPHA_PASS",
        "TPH2_ALIAS_URL",
        "TPH2_ALIAS_USER",
        "TPH2_ALIAS_PASS",
        "TPH2_BETA_PASS",
    ] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn get_config_does_not_resolve_plugin_secrets_with_a_typed_port_reference() {
    for (name, value) in [
        ("TPHQ1_PORT", "18992"),
        ("TPHQ1_TOKEN", "plugin-token-hq1"),
        ("TPHQ1_REPO", "https://repo.example/hq1.json"),
        ("TPHQ1_MAX", "3"),
        ("TPHQ1_PTOKEN", "plugin-cfg-hq1"),
        ("TPHQ1_SIGN", "signing-secret-hq1"),
    ] {
        std::env::set_var(name, value);
    }
    let temp = tempfile::tempdir().unwrap();
    let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: ${{env:TPHQ1_PORT}}\nstorage_dir: {}\nbackup_dir: {}\nplugins:\n  repositories:\n    - id: first\n      name: First\n      url: ${{env:TPHQ1_REPO}}\n  plugins:\n    - id: demo\n      settings:\n        token: ${{env:TPHQ1_TOKEN}}\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
    tokio::fs::write(temp.path().join("config.yml"), yaml).await.unwrap();
    let sources_yaml = "inputs:\n  - name: alpha\n    type: plugin\n    max_connections: ${env:TPHQ1_MAX}\n    plugin: demo\n    plugin_config:\n      token: ${env:TPHQ1_PTOKEN}\n    options:\n      redirect_signing:\n        secret: ${env:TPHQ1_SIGN}\nsources: []\n";
    tokio::fs::write(temp.path().join("source.yml"), sources_yaml).await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);

    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["config"]["api"]["port"], 18992);
    assert_eq!(body["config"]["plugins"]["plugins"][0]["settings"]["token"], "${env:TPHQ1_TOKEN}");
    assert_eq!(body["config"]["plugins"]["repositories"][0]["url"], "${env:TPHQ1_REPO}");
    assert_eq!(body["sources"]["inputs"][0]["plugin_config"]["token"], "${env:TPHQ1_PTOKEN}");
    assert_eq!(body["sources"]["inputs"][0]["options"]["redirect_signing"]["secret"], "${env:TPHQ1_SIGN}");
    let text = body.to_string();
    for resolved in ["plugin-token-hq1", "hq1.json", "plugin-cfg-hq1", "signing-secret-hq1"] {
        assert!(!text.contains(resolved), "resolved value in the answer: {text}");
    }
    for name in ["TPHQ1_PORT", "TPHQ1_TOKEN", "TPHQ1_REPO", "TPHQ1_MAX", "TPHQ1_PTOKEN", "TPHQ1_SIGN"] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn save_config_restores_the_messaging_header_from_the_file() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::model::{MessagingConfigDto, RestMessagingConfigDto};
    use tower::ServiceExt;

    std::env::set_var("TPHQ5_TOKEN", "tok-hq5-secret");
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nmessaging:\n  rest:\n    url: http://hook.example\n    headers:\n      - \"Authorization:Bearer ${{env:TPHQ5_TOKEN}}\"\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
    tokio::fs::write(&config_file, yaml).await.unwrap();
    tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
    let messaging_dto = MessagingConfigDto {
        rest: Some(RestMessagingConfigDto {
            url: "http://hook.example".to_string(),
            headers: vec!["Authorization:Bearer tok-hq5-secret".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        messaging: Some(crate::model::MessagingConfig::from(&messaging_dto)),
        ..Default::default()
    };
    let app = app_state(&temp, live);

    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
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
    assert!(text.contains("${env:TPHQ5_TOKEN}"), "reference lost: {text}");
    assert!(!text.contains("tok-hq5-secret"), "resolved token written: {text}");
    std::env::remove_var("TPHQ5_TOKEN");
}

#[tokio::test]
async fn save_config_accepts_references_in_the_checked_fields() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    std::env::set_var("TPHQ9_REWRITE", "0123456789abcdef0123456789abcdef");
    std::env::set_var("TPHQ9_TRUSTED", "10.0.0.0/8");
    std::env::set_var("TPHQ9_PURL", "http://proxy.example:8080");
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
    tokio::fs::write(&config_file, yaml).await.unwrap();
    tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);

    let (status, mut body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["config"]["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:TPHQ9_REWRITE}");
    body["config"]["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ9_TRUSTED}"]);
    body["config"]["proxies"] = serde_json::json!([{"name": "vpn", "url": "${env:TPHQ9_PURL}"}]);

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
    for reference in ["TPHQ9_REWRITE", "TPHQ9_TRUSTED", "TPHQ9_PURL"] {
        assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
    }
    for resolved in ["0123456789abcdef0123456789abcdef", "10.0.0.0/8", "proxy.example"] {
        assert!(!text.contains(resolved), "resolved value written: {text}");
    }
    for name in ["TPHQ9_REWRITE", "TPHQ9_TRUSTED", "TPHQ9_PURL"] {
        std::env::remove_var(name);
    }
}

async fn post_config_main(
    app: &Arc<crate::api::model::AppState>,
    config_file: &std::path::Path,
    mutate: &(dyn Fn(&mut serde_json::Value) + Sync),
) -> (StatusCode, String) {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let (status, mut body) = config_endpoint_body(app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    mutate(&mut body["config"]);
    let router =
        axum::Router::new().route("/config/main", axum::routing::post(save_config_main)).with_state(Arc::clone(app));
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
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

async fn checked_fields_app(yaml: &str) -> (tempfile::TempDir, std::path::PathBuf, Arc<crate::api::model::AppState>) {
    let temp = tempfile::tempdir().unwrap();
    let config_file = temp.path().join("config.yml");
    tokio::fs::write(&config_file, yaml).await.unwrap();
    tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);
    (temp, config_file, app)
}

#[tokio::test]
async fn save_config_keeps_trusted_proxies_with_only_a_reference() {
    std::env::set_var("TPHQ10_TRUSTED", "10.0.0.0/8");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ10_TRUSTED}"]);
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(text.contains("${env:TPHQ10_TRUSTED}"), "trusted reference lost: {text}");
    assert!(!text.contains("10.0.0.0/8"), "resolved trusted entry written: {text}");
    std::env::remove_var("TPHQ10_TRUSTED");
}

#[tokio::test]
async fn save_config_fills_a_library_name_when_rewrite_secret_is_a_reference() {
    std::env::set_var("TPHQ11_REWRITE", "0123456789abcdef0123456789abcdef");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\nlibrary:\n  enabled: true\n  scan_directories:\n    - path: /media/movies\n";
    let (temp, config_file, app) = checked_fields_app(yaml).await;
    let movie_path = temp.path().join("movies");
    tokio::fs::create_dir(&movie_path).await.unwrap();
    let movie_path = movie_path.to_string_lossy().into_owned();
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:TPHQ11_REWRITE}");
        config["library"] = serde_json::json!({"enabled": true, "scan_directories": [{"path": movie_path}]});
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(text.contains("${env:TPHQ11_REWRITE}"), "rewrite reference lost: {text}");
    assert!(text.contains("name: movies"), "library name not filled: {text}");
    std::env::remove_var("TPHQ11_REWRITE");
}

#[tokio::test]
async fn save_config_error_for_a_reference_holds_no_resolved_value() {
    std::env::set_var("TPHQ12_TRUSTED", "not-a-cidr-secret-value");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ12_TRUSTED}"]);
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("reverse_proxy.trusted_proxies"), "field name missing: {body}");
    assert!(!body.contains("not-a-cidr-secret-value"), "resolved value in answer: {body}");
    std::env::remove_var("TPHQ12_TRUSTED");
}

#[tokio::test]
async fn save_config_error_for_a_global_proxy_reference_holds_no_host_or_secret() {
    std::env::set_var("TPHQ20_PROXY", "ftp://user:secret@internal-proxy.corp:2121");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["proxy"] = serde_json::json!({"url": "${env:TPHQ20_PROXY}"});
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("proxy.url"), "field name missing: {body}");
    assert!(!body.contains("internal-proxy.corp"), "resolved host in answer: {body}");
    assert!(!body.contains("secret"), "resolved secret in answer: {body}");
    std::env::remove_var("TPHQ20_PROXY");
}

#[tokio::test]
async fn save_config_error_for_a_named_proxy_reference_holds_no_host_or_secret() {
    std::env::set_var("TPHQ21_PROXY", "ftp://user:secret@internal-proxy.corp:2121");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["proxies"] = serde_json::json!([{"name": "vpn", "url": "${env:TPHQ21_PROXY}"}]);
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("proxies.url"), "field name missing: {body}");
    assert!(!body.contains("internal-proxy.corp"), "resolved host in answer: {body}");
    assert!(!body.contains("secret"), "resolved secret in answer: {body}");
    std::env::remove_var("TPHQ21_PROXY");
}

#[tokio::test]
async fn save_config_error_for_an_opaque_proxy_reference_holds_no_scheme() {
    std::env::set_var("OPAQUE_PROXY_URL", "sensitivecredential:opaque");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["proxy"] = serde_json::json!({"url": "${env:OPAQUE_PROXY_URL}"});
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("proxy.url"), "field name missing: {body}");
    assert!(!body.contains("sensitivecredential"), "resolved scheme in answer: {body}");
    assert!(!body.contains("opaque"), "resolved text in answer: {body}");
    std::env::remove_var("OPAQUE_PROXY_URL");
}

#[tokio::test]
async fn save_config_error_without_reference_next_to_a_valid_reference_keeps_its_text() {
    std::env::set_var("VALID_TRUSTED_PROXY", "10.0.0.0/8");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("abc");
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:VALID_TRUSTED_PROXY}"]);
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("Hex string must be exactly 32 characters"), "own error text missing: {body}");
    assert!(!body.contains("The value behind the reference"), "valid reference named: {body}");
    std::env::remove_var("VALID_TRUSTED_PROXY");
}

#[test]
fn restore_checked_field_refs_prefers_a_reference_over_the_same_literal() {
    use shared::model::ReverseProxyConfigDto;
    std::env::set_var("CANON_TRUSTED_PROXY", "10.0.0.2");
    let mut prepared = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["10.0.0.2/32".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let written = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["${env:CANON_TRUSTED_PROXY}".to_string(), "10.0.0.2".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    restore_checked_field_refs(&mut prepared, &written);
    assert_eq!(
        prepared.reverse_proxy.expect("reverse proxy").trusted_proxies,
        Some(vec!["${env:CANON_TRUSTED_PROXY}".to_string()])
    );
    std::env::remove_var("CANON_TRUSTED_PROXY");
}

#[test]
fn restore_checked_field_refs_keeps_empty_trusted_proxy_reference() {
    use shared::model::ReverseProxyConfigDto;
    std::env::set_var("EMPTY_TRUSTED_PROXY_ONLY", "");
    std::env::set_var("EMPTY_TRUSTED_PROXY_MIX", "");

    let mut prepared_only = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto { trusted_proxies: None, ..Default::default() }),
        ..Default::default()
    };
    let written_only = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["${env:EMPTY_TRUSTED_PROXY_ONLY}".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    restore_checked_field_refs(&mut prepared_only, &written_only);
    assert_eq!(
        prepared_only.reverse_proxy.expect("reverse proxy").trusted_proxies,
        Some(vec!["${env:EMPTY_TRUSTED_PROXY_ONLY}".to_string()])
    );

    let mut prepared_mix = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["10.0.0.2/32".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let written_mix = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            trusted_proxies: Some(vec!["10.0.0.2".to_string(), "${env:EMPTY_TRUSTED_PROXY_MIX}".to_string()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    restore_checked_field_refs(&mut prepared_mix, &written_mix);
    assert_eq!(
        prepared_mix.reverse_proxy.expect("reverse proxy").trusted_proxies,
        Some(vec!["10.0.0.2/32".to_string(), "${env:EMPTY_TRUSTED_PROXY_MIX}".to_string()])
    );
    std::env::remove_var("EMPTY_TRUSTED_PROXY_ONLY");
    std::env::remove_var("EMPTY_TRUSTED_PROXY_MIX");
}

#[tokio::test]
async fn save_config_keeps_trusted_proxies_when_reference_resolves_to_empty() {
    std::env::set_var("EMPTY_TRUSTED_SAVE_ONLY", "");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;

    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:EMPTY_TRUSTED_SAVE_ONLY}"]);
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(text.contains("${env:EMPTY_TRUSTED_SAVE_ONLY}"), "empty trusted proxy ref dropped: {text}");

    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["10.0.0.2", "${env:EMPTY_TRUSTED_SAVE_ONLY}"]);
    })
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let text = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(text.contains("${env:EMPTY_TRUSTED_SAVE_ONLY}"), "empty ref beside literal dropped: {text}");
    assert!(text.contains("10.0.0.2/32"), "valid literal missing: {text}");
    std::env::remove_var("EMPTY_TRUSTED_SAVE_ONLY");
}

#[tokio::test]
async fn save_config_error_with_valid_proxy_url_ref_does_not_blame_url_for_other_fields() {
    std::env::set_var("GOOD_PROXY_URL_CREDS", "http://proxy.example:8080");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;

    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["proxy"] = serde_json::json!({"url": "${env:GOOD_PROXY_URL_CREDS}", "username": "alice"});
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("Proxy credentials missing"), "expected credential error: {body}");
    assert!(!body.contains("proxy.url"), "valid url ref blamed: {body}");

    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["proxies"] = serde_json::json!([{"name": "", "url": "${env:GOOD_PROXY_URL_CREDS}"}]);
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("Proxy name missing"), "expected proxy name error: {body}");
    assert!(!body.contains("proxies.url"), "valid url ref blamed: {body}");

    std::env::remove_var("GOOD_PROXY_URL_CREDS");
}

#[tokio::test]
async fn save_config_error_names_a_wrong_literal_before_a_wrong_reference_and_no_resolved_value() {
    std::env::set_var("BAD_LATER_PROXY_URL", "ftp://secret-user:secret-pass@bad-proxy.corp:2121");
    std::env::set_var("BAD_TRUSTED_CIDR", "not-an-ip");
    std::env::set_var("BAD_REWRITE_FIRST", "too-short-secret");
    let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
    let (_temp, config_file, app) = checked_fields_app(yaml).await;

    // Earlier literal sleep_timer_mins fails before later invalid proxy.url reference.
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["sleep_timer_mins"] = serde_json::json!(0);
        config["proxy"] = serde_json::json!({"url": "${env:BAD_LATER_PROXY_URL}"});
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("sleep_timer_mins"), "first failing literal field missing: {body}");
    assert!(!body.contains("proxy.url"), "later ref field blamed: {body}");
    assert!(!body.contains("bad-proxy.corp"), "resolved value leaked: {body}");

    // Earlier literal trusted_proxies entry fails before later invalid reference with same text.
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["not-an-ip", "${env:BAD_TRUSTED_CIDR}"]);
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body.contains("Invalid reverse_proxy.trusted_proxies entry 'not-an-ip'"),
        "literal entry error missing: {body}"
    );
    assert!(!body.contains("The value behind the reference"), "later ref entry blamed: {body}");

    // A wrong literal is named before a wrong reference, wherever it stands.
    let (status, body) = post_config_main(&app, &config_file, &|config| {
        config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:BAD_REWRITE_FIRST}");
        config["proxy"] = serde_json::json!({"url": "not-a-url"});
    })
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("Invalid proxy URL"), "wrong literal missing: {body}");
    assert!(!body.contains("too-short-secret"), "resolved value leaked: {body}");

    for name in ["BAD_LATER_PROXY_URL", "BAD_TRUSTED_CIDR", "BAD_REWRITE_FIRST"] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn save_sources_with_a_typed_reference_restores_the_signing_secret() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    for (name, value) in [("TPHQD_MAX", "3"), ("TPHQD_PASS", "alpha-pass-hqd")] {
        std::env::set_var(name, value);
    }
    let temp = tempfile::tempdir().unwrap();
    tokio::fs::write(temp.path().join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
    let sources_file = temp.path().join("source.yml");
    let sources_yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/x\n    username: alphauser\n    password: ${env:TPHQD_PASS}\n    max_connections: ${env:TPHQD_MAX}\n    options:\n      redirect_signing:\n        secret: signing-secret-hqd\nsources: []\n";
    tokio::fs::write(&sources_file, sources_yaml).await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);
    ConfigFile::load_sources(&app).await.unwrap();

    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let router = axum::Router::new()
        .route("/config/sources", axum::routing::post(save_config_sources))
        .with_state(Arc::clone(&app));
    let revision = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/sources")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&body["sources"]).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

    let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
    assert!(text.contains("signing-secret-hqd"), "masked signing secret was not restored: {text}");
    assert!(text.contains("${env:TPHQD_MAX}"), "typed reference lost: {text}");
    assert!(text.contains("${env:TPHQD_PASS}"), "password reference lost: {text}");
    assert!(!text.contains("alpha-pass-hqd"), "resolved password written: {text}");
    for name in ["TPHQD_MAX", "TPHQD_PASS"] {
        std::env::remove_var(name);
    }
}

#[tokio::test]
async fn a_sources_save_with_inline_templates_and_a_password_reference_succeeds() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;

    std::env::set_var("INLINE_PASS", "inline-pass-value");
    let temp = tempfile::tempdir().unwrap();
    tokio::fs::write(temp.path().join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
    let sources_file = temp.path().join("source.yml");
    let sources_yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/x\n    username: alphauser\n    password: old-pass\nsources:\n  - inputs: [alpha]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n";
    tokio::fs::write(&sources_file, sources_yaml).await.unwrap();
    tokio::fs::write(temp.path().join("template.yml"), "templates: []\n").await.unwrap();
    let live = crate::model::Config {
        backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
        ..Default::default()
    };
    let app = app_state(&temp, live);
    ConfigFile::load_sources(&app).await.unwrap();

    let (status, body) = config_endpoint_body(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut sources_body = body["sources"].clone();
    sources_body["templates"] = serde_json::json!([{"name": "inline_group", "value": "Sports"}]);
    sources_body["inputs"][0]["password"] = serde_json::json!("${env:INLINE_PASS}");

    let router = axum::Router::new()
        .route("/config/sources", axum::routing::post(save_config_sources))
        .with_state(Arc::clone(&app));
    let revision = read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/sources")
                .header("content-type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&sources_body).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

    let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
    assert!(text.contains("${env:INLINE_PASS}"), "password reference lost: {text}");
    assert!(!text.contains("inline-pass-value"), "resolved password written: {text}");
    let template_text = tokio::fs::read_to_string(temp.path().join("template.yml")).await.unwrap();
    assert!(template_text.contains("inline_group"), "inline template not moved: {template_text}");
    assert!(!text.contains("inline_group"), "inline template duplicated in sources: {text}");
    std::env::remove_var("INLINE_PASS");
}

#[test]
fn a_mask_over_a_blank_stored_secret_is_reported_for_every_field() {
    use shared::model::{
        ArtistImagesConfigDto, ReverseProxyConfigDto, SubsonicConfigDto, WebAuthConfigDto, WebUiConfigDto,
        REDACTED_SECRET,
    };

    let with_key = |key: &str| ConfigDto {
        subsonic: Some(SubsonicConfigDto {
            artist_images: ArtistImagesConfigDto { fanart_api_key: Some(key.to_string()), ..Default::default() },
            ..Default::default()
        }),
        ..ConfigDto::default()
    };
    let mut subsonic = with_key(REDACTED_SECRET);
    restore_subsonic_secrets_from_written(&mut subsonic, &with_key(""));
    assert_eq!(masked_field_without_stored_value(&subsonic), Some("a subsonic secret"));

    let jwt = ConfigDto {
        web_ui: Some(WebUiConfigDto {
            auth: Some(WebAuthConfigDto { secret: REDACTED_SECRET.to_string(), ..Default::default() }),
            ..Default::default()
        }),
        ..ConfigDto::default()
    };
    assert_eq!(masked_field_without_stored_value(&jwt), Some("web_ui.auth.secret"));

    let rewrite = ConfigDto {
        reverse_proxy: Some(ReverseProxyConfigDto {
            rewrite_secret: REDACTED_SECRET.to_string(),
            ..Default::default()
        }),
        ..ConfigDto::default()
    };
    assert_eq!(masked_field_without_stored_value(&rewrite), Some("reverse_proxy.rewrite_secret"));
    assert_eq!(masked_field_without_stored_value(&ConfigDto::default()), None);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn config_get_masks_jwt_and_rewrite_secrets_and_save_restores_or_updates() {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use shared::{
        model::{ReverseProxyConfigDto, UserId, WebAuthConfigDto, WebUiConfigDto, REDACTED_SECRET},
        utils::HEADER_CONFIG_MAIN_REVISION,
    };
    use tower::ServiceExt;

    let dir = tempfile::tempdir().unwrap();
    let config_file = dir.path().join("config.yml");
    let sources_file = dir.path().join("source.yml");
    let api_proxy_file = dir.path().join("api-proxy.yml");
    let backup_dir = dir.path().join("backup");
    tokio::fs::create_dir_all(&backup_dir).await.unwrap();
    tokio::fs::write(&sources_file, "inputs: []\nsources: []\n").await.unwrap();
    tokio::fs::write(&api_proxy_file, "").await.unwrap();

    let stored_jwt_secret = "0123456789abcdef0123456789abcdef";
    let stored_rewrite_secret = "00112233445566778899aabbccddeeff";
    let initial_dto = ConfigDto {
        api: shared::model::ConfigApiDto {
            host: "127.0.0.1".to_string(),
            port: 8901,
            web_root: dir.path().join("web").to_string_lossy().into_owned(),
        },
        storage_dir: Some(dir.path().to_string_lossy().into_owned()),
        backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
        web_ui: Some(WebUiConfigDto {
            enabled: true,
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "tuliprox".to_string(),
                secret: stored_jwt_secret.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        reverse_proxy: Some(ReverseProxyConfigDto {
            rewrite_secret: stored_rewrite_secret.to_string(),
            ..Default::default()
        }),
        ..ConfigDto::default()
    };
    tokio::fs::write(&config_file, serde_saphyr::to_string(&initial_dto).unwrap()).await.unwrap();

    let app = crate::api::model::create_test_app_state(crate::model::Config::from(&initial_dto));
    let mut paths = (*app.app_config.paths.load_full()).clone();
    paths.home_path = dir.path().to_string_lossy().into_owned();
    paths.config_path.clone_from(&paths.home_path);
    paths.storage_path.clone_from(&paths.home_path);
    paths.config_file_path = config_file.to_string_lossy().into_owned();
    paths.sources_file_path = sources_file.to_string_lossy().into_owned();
    paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
    app.app_config.paths.store(Arc::new(paths));

    let web_auth = app.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
    let read_token = crate::auth::create_jwt_web_user(
        &web_auth,
        "viewer",
        Permission::ConfigRead.into(),
        0,
        UserId::from("web:viewer"),
    )
    .unwrap();
    let write_token = crate::auth::create_jwt_web_user(
        &web_auth,
        "admin",
        Permission::ConfigRead | Permission::ConfigWrite,
        0,
        UserId::from("web:admin"),
    )
    .unwrap();

    let router = v1_api_config_register_with_permissions(&app).with_state(Arc::clone(&app));

    // 1. ConfigRead response contains REDACTED_SECRET, not the raw secrets.
    let get_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/config")
                .header("Authorization", format!("Bearer {read_token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get_resp.status(), StatusCode::OK);
    let revision = get_resp.headers()[HEADER_CONFIG_MAIN_REVISION].to_str().unwrap().to_string();
    let get_bytes = to_bytes(get_resp.into_body(), usize::MAX).await.unwrap();
    let get_text = String::from_utf8(get_bytes.to_vec()).unwrap();
    assert!(!get_text.contains(stored_jwt_secret), "JWT secret leaked in response: {get_text}");
    assert!(!get_text.contains(stored_rewrite_secret), "rewrite_secret leaked in response: {get_text}");
    let shown: AppConfigDto = serde_json::from_slice(&get_bytes).unwrap();
    assert_eq!(shown.config.web_ui.as_ref().unwrap().auth.as_ref().unwrap().secret, REDACTED_SECRET);
    assert_eq!(shown.config.reverse_proxy.as_ref().unwrap().rewrite_secret, REDACTED_SECRET);

    // 2. Saving with the mask preserves the stored values on disk.
    let save_masked = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("Authorization", format!("Bearer {write_token}"))
                .header("Content-Type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&shown.config).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_masked.status(), StatusCode::OK);
    let new_revision = save_masked.headers()[HEADER_CONFIG_MAIN_REVISION].to_str().unwrap().to_string();
    let persisted_after_mask = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(persisted_after_mask.contains(stored_jwt_secret), "{persisted_after_mask}");
    assert!(persisted_after_mask.contains(stored_rewrite_secret), "{persisted_after_mask}");
    assert!(!persisted_after_mask.contains(REDACTED_SECRET), "{persisted_after_mask}");

    // 3. Saving new values stores the new values on disk.
    let new_jwt_secret = "fedcba9876543210fedcba9876543210";
    let new_rewrite_secret = "ffeeddccbbaa99887766554433221100";
    let mut updated = shown.config;
    updated.web_ui.as_mut().unwrap().auth.as_mut().unwrap().secret = new_jwt_secret.to_string();
    updated.reverse_proxy.as_mut().unwrap().rewrite_secret = new_rewrite_secret.to_string();
    let save_new = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("Authorization", format!("Bearer {write_token}"))
                .header("Content-Type", "application/json")
                .header(HEADER_IF_MATCH, new_revision)
                .body(Body::from(serde_json::to_vec(&updated).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_new.status(), StatusCode::OK);
    let persisted_after_update = tokio::fs::read_to_string(&config_file).await.unwrap();
    assert!(persisted_after_update.contains(new_jwt_secret), "{persisted_after_update}");
    assert!(persisted_after_update.contains(new_rewrite_secret), "{persisted_after_update}");

    // 4. A mask typed where nothing is stored is refused and never written.
    let revision = read_file_revision(&config_file.to_string_lossy()).await.unwrap();
    updated.messaging = Some(shared::model::MessagingConfigDto {
        telegram: Some(shared::model::TelegramMessagingConfigDto {
            bot_token: REDACTED_SECRET.to_string(),
            chat_ids: vec!["1".to_string()],
            ..Default::default()
        }),
        ..Default::default()
    });
    let save_unknown = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/config/main")
                .header("Authorization", format!("Bearer {write_token}"))
                .header("Content-Type", "application/json")
                .header(HEADER_IF_MATCH, revision)
                .body(Body::from(serde_json::to_vec(&updated).unwrap()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(save_unknown.status(), StatusCode::BAD_REQUEST);
    let answer = to_bytes(save_unknown.into_body(), usize::MAX).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&answer).unwrap(),
        serde_json::json!({
            "error": "a messaging secret was sent redacted without a stored value; please re-enter the secret"
        })
    );
    assert_eq!(tokio::fs::read_to_string(&config_file).await.unwrap(), persisted_after_update);
}
