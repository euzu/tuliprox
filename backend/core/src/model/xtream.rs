use crate::model::{AppConfig, ConfigTarget, ProxyUserCredentials, XtreamTargetFlags, XtreamTargetOutput};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shared::{
    error::TuliproxError,
    model::{
        PlaylistItem, PlaylistItemType, PlaylistItemTypeSet, XtreamMappingFlags, XtreamMappingFlagsSet,
        XtreamMappingOptions,
    },
    utils::{
        arc_str_serde, concat_path_leading_slash, deserialize_number_from_string_or_zero,
        normalize_container_extension, Internable,
    },
};
use std::{collections::HashMap, sync::Arc};
use strum::IntoEnumIterator;

#[derive(Deserialize, Default)]
pub struct XtreamCategory {
    #[serde(
        deserialize_with = "deserialize_number_from_string_or_zero",
        serialize_with = "shared::utils::serialize_number_as_string"
    )]
    pub category_id: u32,
    #[serde(with = "arc_str_serde")]
    pub category_name: Arc<str>,
    //pub parent_id: i32,
    #[serde(default)]
    pub channels: Vec<PlaylistItem>,
}

impl XtreamCategory {
    pub fn add(&mut self, item: PlaylistItem) { self.channels.push(item); }
}

pub fn xtream_mapping_option_from_target_options(
    target: &ConfigTarget,
    target_output: &XtreamTargetOutput,
    app_config: &AppConfig,
    user: &ProxyUserCredentials,
    encrypt_secret: [u8; 16],
) -> Result<XtreamMappingOptions, TuliproxError> {
    let force_redirect = target.options.as_ref().and_then(|o| o.force_redirect);
    let mut reverse_item_types = PlaylistItemTypeSet::empty();
    let mut resource_proxy_item_types = PlaylistItemTypeSet::empty();

    for item_type in PlaylistItemType::iter() {
        if user.proxy.is_reverse(item_type) && !force_redirect.as_ref().is_some_and(|o| o.has_cluster(item_type)) {
            reverse_item_types.insert(item_type);
        }
        if user.proxy.is_redirect(item_type)
            || user.proxy.is_reverse(item_type)
            || force_redirect.as_ref().is_some_and(|o| o.has_cluster(item_type))
        {
            resource_proxy_item_types.insert(item_type);
        }
    }

    let mut flags = XtreamMappingFlagsSet::new();
    if target_output.flags.contains(XtreamTargetFlags::SkipLiveDirectSource) {
        flags.set(XtreamMappingFlags::SkipLiveDirectSource);
    }
    if target_output.flags.contains(XtreamTargetFlags::SkipVideoDirectSource) {
        flags.set(XtreamMappingFlags::SkipVideoDirectSource);
    }
    if target_output.flags.contains(XtreamTargetFlags::SkipSeriesDirectSource) {
        flags.set(XtreamMappingFlags::SkipSeriesDirectSource);
    }
    if app_config.is_reverse_proxy_resource_rewrite_enabled() {
        flags.set(XtreamMappingFlags::RewriteResourceUrl);
    }

    let base_url = if user.t_is_api_user {
        let config = app_config.config.load();
        let web_ui_path = config.web_ui.as_ref().and_then(|w| w.path.as_ref()).map_or("", String::as_str);
        concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource")
    } else {
        match app_config.get_user_server_info(user) {
            Some(server_info) => server_info.get_base_url(),
            None => {
                return Err(TuliproxError::ApiXtream(format!("No server info configured for user '{}'", user.username)))
            }
        }
    };

    Ok(XtreamMappingOptions {
        flags,
        force_redirect,
        reverse_item_types,
        resource_proxy_item_types,
        username: user.username.clone(),
        password: user.password.clone(),
        base_url,
        web_ui_request: user.t_is_api_user,
        encrypt_secret,
        resource_host_policies: Arc::default(),
        sampled_container_extensions: sampled_container_extensions(),
        default_container_extensions: default_container_extensions(app_config),
        // Read per request, so a config change applies to the next response.
        replace_rating: app_config
            .config
            .load()
            .metadata_update
            .as_ref()
            .is_some_and(|metadata_update| metadata_update.imdb.replace_rating),
    })
}

/// Snapshots every input's configured `options.default_container_extension`.
///
/// The value is applied when a document is built, so reading it per request keeps a config change
/// effective for the next response without touching the stored playlist.
///
/// Aliases are keyed both under their own name and under the parent input's name: an input item
/// carries the name of the account that fetched it, and an alias inherits the parent's options
/// (`ConfigInput::as_input`), so either key must resolve to the same configured value.
/// Snapshots what the Stalker sampler learned, once per request.
///
/// One `Arc` per input, so the cost does not grow with the catalog and the response stays consistent
/// while a background sampling run publishes a newer snapshot.
fn sampled_container_extensions() -> shared::utils::SampledContainerExtensionSnapshot {
    shared::utils::sampled_container_extension_snapshot()
}

fn default_container_extensions(app_config: &AppConfig) -> Arc<HashMap<Arc<str>, Arc<str>>> {
    let sources = app_config.sources.load();
    let mut configured: HashMap<Arc<str>, Arc<str>> = HashMap::new();
    for input in &sources.inputs {
        let Some(extension) = input.default_container_extension().and_then(normalize_container_extension) else {
            continue;
        };
        let extension: Arc<str> = extension.as_ref().intern();
        configured.insert(Arc::clone(&input.name), Arc::clone(&extension));
        for alias in input.aliases.iter().flatten() {
            configured.insert(Arc::clone(&alias.name), Arc::clone(&extension));
        }
    }
    Arc::new(configured)
}

/// The release-date keys a provider may send, in conflict order: `release_date` first, then
/// `releaseDate` and `releasedate`.
const RELEASE_DATE_KEYS: [&str; 3] = ["release_date", "releaseDate", "releasedate"];

/// Folds every release-date spelling of a provider info object onto `target_key`.
///
/// The first non-empty value among [`RELEASE_DATE_KEYS`] wins: an empty value on an earlier key
/// never hides a filled later one. Providers send the date as text or as a bare number; a number is
/// kept as its string form, because the typed models read the key as text. All three keys are
/// removed and `target_key` receives the value, or [`Value::Null`] when the provider sent none.
pub fn normalize_release_date(document: &mut serde_json::Map<String, Value>, target_key: &str) {
    let date_value = RELEASE_DATE_KEYS.iter().find_map(|key| match document.get(*key) {
        Some(Value::String(text)) => (!text.is_empty()).then(|| Value::String(text.clone())),
        Some(Value::Number(number)) => Some(Value::String(number.to_string())),
        _ => None,
    });

    for key in RELEASE_DATE_KEYS {
        document.remove(key);
    }

    document.insert(target_key.to_string(), date_value.unwrap_or(Value::Null));
}

#[derive(Deserialize, Serialize, Clone)]
pub struct PlaylistXtreamCategory {
    #[serde(alias = "category_id")]
    pub id: u32,
    #[serde(alias = "category_name")]
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::xtream_mapping_option_from_target_options;
    use crate::{
        model::{
            AppConfig, Config, ConfigInput, ConfigTarget, MediaToolCapabilities, ProxyUserCredentials, SourcesConfig,
            TargetOutput, XtreamTargetFlagsSet, XtreamTargetOutput,
        },
        utils::FileLockManager,
    };
    use arc_swap::{ArcSwap, ArcSwapOption};
    use serde_json::Value;
    use shared::{
        model::{ConfigPaths, InputFetchMethod, InputType, PlaylistItemType, ProcessingOrder},
        utils::Internable,
    };
    use std::{collections::HashMap, sync::Arc};

    fn create_test_app_config() -> AppConfig {
        let input = Arc::new(ConfigInput {
            id: 1,
            name: "provider_1".intern(),
            input_type: InputType::Xtream,
            headers: HashMap::default(),
            url: "http://provider-1.example".to_string(),
            enabled: true,
            priority: 0,
            max_connections: 1,
            method: InputFetchMethod::default(),
            aliases: None,
            ..ConfigInput::default()
        });
        let sources = SourcesConfig { inputs: vec![input], ..SourcesConfig::default() };

        AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config::default())),
            sources: Arc::new(ArcSwap::from_pointee(sources)),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        }
    }

    fn create_test_target() -> (ConfigTarget, XtreamTargetOutput) {
        let xtream_output = XtreamTargetOutput { flags: XtreamTargetFlagsSet::default(), trakt: None, filter: None };
        let target = ConfigTarget {
            curation: None,
            id: 1,
            enabled: true,
            name: "xtream-target".to_string(),
            options: None,
            sort: None,
            filter: crate::model::StagedFilter::default(),
            output: vec![TargetOutput::Xtream(xtream_output.clone())],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(ArcSwapOption::default()),
            favourites: None,
            processing_order: ProcessingOrder::Frm,
            execution_plan: crate::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
            managed_channels: Vec::new(),
        };
        (target, xtream_output)
    }

    #[test]
    fn xtream_mapping_options_error_when_server_info_missing_for_non_api_user() {
        let app_config = create_test_app_config();
        let (target, xtream_output) = create_test_target();
        let mut user = ProxyUserCredentials::default();
        user.username = "missing-server".to_string();
        user.t_is_api_user = false;

        let result = xtream_mapping_option_from_target_options(&target, &xtream_output, &app_config, &user, [0; 16]);

        assert!(result.is_err(), "missing server info must not degrade to an empty base_url");
        let err = result.err().unwrap_or_else(|| unreachable!());
        assert_eq!(
            err.kind(),
            shared::error::ErrorKind::ApiXtream,
            "missing server info should surface as ApiXtream error"
        );
        assert!(
            err.to_string().contains("No server info configured"),
            "error should explicitly mention missing server info: {err}"
        );
    }

    #[test]
    fn xtream_mapping_options_rewrite_resources_for_redirect_users() {
        let app_config = create_test_app_config();
        let (target, xtream_output) = create_test_target();
        let mut user = ProxyUserCredentials::default();
        user.username = "viewer".to_string();
        user.password = "secret".to_string();
        user.t_is_api_user = true;

        let options = xtream_mapping_option_from_target_options(&target, &xtream_output, &app_config, &user, [0; 16])
            .expect("mapping options");

        assert!(!options.reverse_item_types.is_set(PlaylistItemType::Live));
        assert!(options.resource_proxy_item_types.is_set(PlaylistItemType::Live));
    }

    fn user_for_api() -> ProxyUserCredentials {
        let mut user = ProxyUserCredentials::default();
        user.username = "viewer".to_string();
        user.password = "secret".to_string();
        user.t_is_api_user = true;
        user
    }

    fn app_config_with_container_extension(input_name: &str, extension: Option<&str>) -> AppConfig {
        let input = Arc::new(ConfigInput {
            id: 1,
            name: input_name.intern(),
            input_type: InputType::Stalker,
            url: "http://portal.example/stalker_portal/c/".to_string(),
            enabled: true,
            options: extension.map(|extension| crate::model::ConfigInputOptions {
                default_container_extension: Some(extension.to_string()),
                ..crate::model::ConfigInputOptions::defaults().clone()
            }),
            ..ConfigInput::default()
        });
        let mut app_config = create_test_app_config();
        app_config.sources =
            Arc::new(ArcSwap::from_pointee(SourcesConfig { inputs: vec![input], ..SourcesConfig::default() }));
        app_config
    }

    #[test]
    fn mapping_options_carry_the_configured_container_extension_per_input() {
        let app_config = app_config_with_container_extension("portal", Some("mp4"));
        let (target, xtream_output) = create_test_target();

        let options =
            xtream_mapping_option_from_target_options(&target, &xtream_output, &app_config, &user_for_api(), [0; 16])
                .expect("mapping options");

        assert_eq!(options.default_container_extension(&"portal".intern()).map(AsRef::as_ref), Some("mp4"));
        assert!(options.default_container_extension(&"other".intern()).is_none());
    }

    #[test]
    fn mapping_options_key_an_alias_by_its_own_name() {
        let alias = crate::model::ConfigInputAlias {
            id: 2,
            name: "portal-alias".intern(),
            url: "http://portal-alias.example/stalker_portal/c/".to_string(),
            username: None,
            password: None,
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
        };
        let input = Arc::new(ConfigInput {
            id: 1,
            name: "portal".intern(),
            input_type: InputType::Stalker,
            url: "http://portal.example/stalker_portal/c/".to_string(),
            enabled: true,
            options: Some(crate::model::ConfigInputOptions {
                default_container_extension: Some("mp4".to_string()),
                ..crate::model::ConfigInputOptions::defaults().clone()
            }),
            aliases: Some(vec![alias]),
            ..ConfigInput::default()
        });
        let mut app_config = create_test_app_config();
        app_config.sources =
            Arc::new(ArcSwap::from_pointee(SourcesConfig { inputs: vec![input], ..SourcesConfig::default() }));
        let (target, xtream_output) = create_test_target();

        let options =
            xtream_mapping_option_from_target_options(&target, &xtream_output, &app_config, &user_for_api(), [0; 16])
                .expect("mapping options");

        // An item fetched through the alias carries the alias name; the parent's configured value
        // must still resolve for it.
        assert_eq!(options.default_container_extension(&"portal-alias".intern()).map(AsRef::as_ref), Some("mp4"));
        assert_eq!(options.default_container_extension(&"portal".intern()).map(AsRef::as_ref), Some("mp4"));
    }

    const VOD_TARGET: &str = "releasedate";
    const SERIES_TARGET: &str = "release_date";

    fn document(entries: &[(&str, &str)]) -> serde_json::Map<String, Value> {
        entries.iter().map(|(key, value)| ((*key).to_string(), Value::String((*value).to_string()))).collect()
    }

    fn date_text<'a>(document: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
        document.get(key).and_then(Value::as_str)
    }

    #[test]
    fn each_release_date_spelling_alone_reaches_the_target_key() {
        for key in ["release_date", "releaseDate", "releasedate"] {
            for target in [VOD_TARGET, SERIES_TARGET] {
                let mut document = document(&[(key, "2020-01-10")]);

                super::normalize_release_date(&mut document, target);

                assert_eq!(date_text(&document, target), Some("2020-01-10"), "{key} -> {target}");
                assert_eq!(document.len(), 1, "{key} -> {target}: only the target key remains");
            }
        }
    }

    #[test]
    fn the_first_non_empty_spelling_wins_a_conflict() {
        let cases: [(&[(&str, &str)], &str); 4] = [
            (&[("release_date", "2019-05-01"), ("releaseDate", "2020-01-10")], "2019-05-01"),
            (&[("releaseDate", "2020-01-10"), ("releasedate", "2021-03-04")], "2020-01-10"),
            (
                &[("release_date", "2019-05-01"), ("releaseDate", "2020-01-10"), ("releasedate", "2021-03-04")],
                "2019-05-01",
            ),
            (&[("releasedate", "2021-03-04"), ("releaseDate", "2020-01-10")], "2020-01-10"),
        ];

        for (entries, expected) in cases {
            for target in [VOD_TARGET, SERIES_TARGET] {
                let mut document = document(entries);

                super::normalize_release_date(&mut document, target);

                assert_eq!(date_text(&document, target), Some(expected), "{entries:?} -> {target}");
                assert_eq!(document.len(), 1, "{entries:?} -> {target}: only the target key remains");
            }
        }
    }

    #[test]
    fn an_empty_release_date_does_not_hide_a_filled_releasedate() {
        for target in [VOD_TARGET, SERIES_TARGET] {
            let mut document = document(&[("release_date", ""), ("releasedate", "2020-01-10")]);

            super::normalize_release_date(&mut document, target);

            assert_eq!(date_text(&document, target), Some("2020-01-10"), "{target}");
        }
    }

    #[test]
    fn a_numeric_release_date_reaches_the_target_key_as_its_string_form() {
        for key in ["release_date", "releaseDate", "releasedate"] {
            for target in [VOD_TARGET, SERIES_TARGET] {
                let mut document = serde_json::Map::from_iter([(key.to_string(), Value::from(2020))]);

                super::normalize_release_date(&mut document, target);

                assert_eq!(date_text(&document, target), Some("2020"), "{key} -> {target}");
                assert_eq!(document.len(), 1, "{key} -> {target}: only the target key remains");
            }
        }
    }

    #[test]
    fn an_empty_spelling_does_not_hide_a_numeric_release_date() {
        for target in [VOD_TARGET, SERIES_TARGET] {
            let mut document = serde_json::Map::from_iter([
                ("release_date".to_string(), Value::String(String::new())),
                ("releasedate".to_string(), Value::from(2021)),
            ]);

            super::normalize_release_date(&mut document, target);

            assert_eq!(date_text(&document, target), Some("2021"), "{target}");
        }
    }

    #[test]
    fn no_release_date_spelling_inserts_null_under_the_target_key() {
        for target in [VOD_TARGET, SERIES_TARGET] {
            let mut document = document(&[("name", "The Movie")]);

            super::normalize_release_date(&mut document, target);

            assert_eq!(document.get(target), Some(&Value::Null), "{target}");
            assert_eq!(document.len(), 2, "{target}: the other keys stay untouched");
        }
    }

    #[test]
    fn only_the_target_key_carries_the_release_date() {
        let mut vod = document(&[("release_date", "2020-01-10")]);
        super::normalize_release_date(&mut vod, VOD_TARGET);
        assert_eq!(vod.get("release_date"), None);
        assert_eq!(vod.get("releaseDate"), None);

        let mut series = document(&[("releasedate", "2020-01-10")]);
        super::normalize_release_date(&mut series, SERIES_TARGET);
        assert_eq!(series.get(VOD_TARGET), None);
        assert_eq!(series.get("releaseDate"), None);
    }

    #[test]
    fn mapping_options_omit_inputs_without_a_configured_container_extension() {
        let app_config = app_config_with_container_extension("portal", None);
        let (target, xtream_output) = create_test_target();

        let options =
            xtream_mapping_option_from_target_options(&target, &xtream_output, &app_config, &user_for_api(), [0; 16])
                .expect("mapping options");

        assert!(options.default_container_extensions.is_empty());
    }
}
