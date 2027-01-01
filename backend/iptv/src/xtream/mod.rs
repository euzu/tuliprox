use crate::provider::PlaylistFetch;
use chrono::{DateTime, Utc};
use log::{error, info, warn};
use shared::{
    concat_string,
    error::TuliproxError,
    model::{
        EventMessage, EventSink, InputType, PlaylistEntry, PlaylistGroup, PlaylistItem, PlaylistItemType,
        ProviderAccountEvent, ProviderAccountIdentity, ProviderAccountInfoSource, ProviderAccountObservationPayload,
        ProviderAccountState, ProviderId, ProxyUserStatus, SeriesStreamProperties, StreamProperties,
        UpdateQualityPolicy, VideoStreamProperties, XtreamCluster, XtreamLoginInfo, XtreamPlaylistItem,
        XtreamSeriesInfo, XtreamVideoInfo, XtreamVideoInfoDoc,
    },
    utils::{
        get_i64_from_serde_value, get_string_from_serde_value, get_u16_from_serde_value, get_u32_from_serde_value,
        resolve_container_extension_with_ledger, sampled_container_extension, sanitize_sensitive_info, Internable,
        PROVIDER_SCHEME_PREFIX,
    },
};
use std::{collections::HashMap, future::Future, io::Error, str::FromStr, sync::Arc, time::Duration};
// Moved to `model::playlist_key`; re-exported for this module's callers.
pub use tuliprox_core::model::get_xtream_stream_url_base;
use tuliprox_core::{
    model::{
        client_for_route, evaluate_update_quality, is_input_expired, xtream_mapping_option_from_target_options,
        AppConfig, ClusterForceUpdate, ConfigInput, ConfigInputFlags, ConfigTarget, HttpClients, InputSource,
        ProxySnapshot, ProxyUserCredentials, XtreamTargetOutput,
    },
    utils::{prepare_xtream_resource_hosts, request},
};
use tuliprox_parser::{xtream, xtream::parse_xtream_series_info};
use tuliprox_repository::{
    count_input_xtream_cluster, get_input_storage_path, get_target_id_mapping, get_target_storage_path,
    m3u_update_item_properties, persist_input_vod_info, persists_input_series_info, publish_staged_xtream_clusters,
    rewrite_provider_series_info_episode_virtual_id, stage_input_xtream_playlist_cluster_to_disk,
    write_playlist_batch_item_upsert, write_playlist_item_update, PlaylistStorageState, ProviderEpisodeKey,
    StagedXtreamClusterOutcome, VirtualIdRecord, XtreamClusterPublishBatchResult, XtreamClusterQualityPolicy,
    XtreamClusterRefreshRequest,
};

pub fn get_xtream_player_api_action_url(input: &ConfigInput, action: &str) -> Option<String> {
    if let Some(user_info) = input.get_user_info() {
        Some(format!(
            "{}&action={}",
            get_xtream_stream_url_base(&user_info.base_url, &user_info.username, &user_info.password),
            action
        ))
    } else {
        None
    }
}

pub fn get_xtream_player_api_info_url(input: &ConfigInput, cluster: XtreamCluster, stream_id: u32) -> Option<String> {
    let (action, stream_id_field) = cluster.info_action_and_id_field();
    get_xtream_player_api_action_url(input, action)
        .map(|action_url| format!("{action_url}&{stream_id_field}={stream_id}"))
}

pub async fn get_xtream_stream_info_content(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
    trace_log: bool,
) -> Result<String, Error> {
    match request::download_text_content(app_config, client, input, None, None, trace_log).await {
        Ok((content, _response_url)) => Ok(content),
        Err(err) => Err(err),
    }
}

/// Parses a provider `get_vod_info` answer into the VOD info model.
fn parse_provider_vod_info(content: &str) -> Result<XtreamVideoInfo, serde_json::Error> {
    serde_json::from_str(content)
}

/// Parses a provider `get_series_info` answer into the series info model.
fn parse_provider_series_info(content: &str) -> Result<XtreamSeriesInfo, serde_json::Error> {
    serde_json::from_str(content)
}

/// Parses a provider `get_vod_info` answer and keeps it with the input, so the next update knows it.
async fn learn_vod_info(
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
    provider_id: u32,
    content: &str,
    pli: &XtreamPlaylistItem,
) -> Option<VideoStreamProperties> {
    let storage_path = get_input_storage_path(&input.name, &app_config.config.load().storage_dir).await.ok()?;
    let info = match parse_provider_vod_info(content) {
        Ok(info) => info,
        Err(err) => {
            error!("Failed to persist video info for provider id {provider_id}: {err}");
            return None;
        }
    };
    let mut video = VideoStreamProperties::from_info(&info, pli);
    if let Err(err) =
        persist_input_vod_info(app_config, &storage_path, XtreamCluster::Video, &input.name, provider_id, &video).await
    {
        error!("Failed to persist video stream for input {}: {err}", input.name);
    }
    if let Some(StreamProperties::Video(current)) = pli.additional_properties.as_ref() {
        video.fill_genre_from(current);
    }
    Some(video)
}

/// Loads the details of one movie from the provider and stores them in the M3U playlist of the target.
#[allow(clippy::too_many_arguments)]
pub async fn load_m3u_vod_info(
    client: &reqwest::Client,
    snapshot: &ProxySnapshot,
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    input: &ConfigInput,
    target: &ConfigTarget,
    pli: &XtreamPlaylistItem,
    info_url: &str,
) -> Result<(), TuliproxError> {
    let failed = |err: String| TuliproxError::ApiXtream(err);
    let resolved_url = input.resolve_url(info_url)?;
    let source = InputSource::for_request_url_in(input, resolved_url.to_string(), Some(snapshot))?;
    let content = get_xtream_stream_info_content(app_config, client, &source, false)
        .await
        .map_err(|err| failed(sanitize_sensitive_info(&err.to_string()).into_owned()))?;
    let provider_id = pli.get_provider_id().ok_or_else(|| failed("Movie has no provider id".to_string()))?;
    let video = learn_vod_info(app_config, input, provider_id, &content, pli)
        .await
        .ok_or_else(|| failed(format!("Provider returned no movie details for {provider_id}")))?;
    let properties = StreamProperties::Video(Box::new(video));
    m3u_update_item_properties(app_config, playlists, target, pli.virtual_id.get(), properties).await
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub async fn get_xtream_stream_info(
    client: &reqwest::Client,
    snapshot: Option<&ProxySnapshot>,
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    user: &ProxyUserCredentials,
    input: &ConfigInput,
    target: &ConfigTarget,
    pli: &XtreamPlaylistItem,
    info_url: &str,
    cluster: XtreamCluster,
) -> Result<String, TuliproxError> {
    let xtream_output = target
        .get_xtream_output()
        .ok_or_else(|| TuliproxError::ApiXtream("Unexpected error, missing xtream output".to_string()))?;

    let app_config = &app_config;
    let encrypt_secret = app_config.get_encrypt_secret();
    let options = xtream_mapping_option_from_target_options(target, xtream_output, app_config, user, encrypt_secret)?;
    prepare_xtream_resource_hosts(pli, &options).await;

    if let Some(content) = pli.get_resolved_info_document(&options) {
        return serde_json::to_string(&content).map_err(|err| TuliproxError::ApiXtream(format!("{err}")));
    }

    let resolved_url = input.resolve_url(info_url)?;
    let input_source = InputSource::for_request_url_in(input, resolved_url.to_string(), snapshot)?;
    if let Ok(content) = get_xtream_stream_info_content(app_config, client, &input_source, false).await {
        if content.is_empty() {
            return Err(TuliproxError::ApiXtream(format!(
                "Provider returned no response for stream with id: {}/{}/{}",
                target.name.replace(' ', "_").as_str(),
                cluster,
                pli.get_virtual_id()
            )));
        }
        if let Some(provider_id) = pli.get_provider_id() {
            match cluster {
                XtreamCluster::Live => {}
                XtreamCluster::Video => {
                    if let Some(video) = learn_vod_info(app_config, input, provider_id, &content, pli).await {
                        let mut vod_pli = pli.clone();
                        vod_pli.additional_properties = Some(StreamProperties::Video(Box::new(video)));

                        match write_playlist_item_update(app_config, &target.name, &vod_pli).await {
                            Ok(()) => {
                                if target.use_memory_cache {
                                    playlists.update_playlist_items(target, &[&vod_pli]).await;
                                }
                            }
                            Err(err) => {
                                error!("Failed to persist video stream: {err}");
                            }
                        }

                        if let Some(value) =
                            xtream_resolve_stream_info(app_config, playlists, user, target, xtream_output, &vod_pli)
                                .await
                        {
                            return value;
                        }
                    }
                }
                XtreamCluster::Series => {
                    let storage_dir = &app_config.config.load().storage_dir;
                    let group = pli.get_group();
                    let series_name = pli.get_name();

                    match parse_provider_series_info(&content) {
                        Ok(info) => {
                            // parse series info
                            let series_stream_props = SeriesStreamProperties::from_info(&info, pli);

                            if let Ok(storage_path) = get_input_storage_path(&input.name, storage_dir).await {
                                // update input db
                                if let Err(err) = persists_input_series_info(
                                    app_config,
                                    &storage_path,
                                    cluster,
                                    &input.name,
                                    provider_id,
                                    &series_stream_props,
                                )
                                .await
                                {
                                    error!("Failed to persist series info for input {}: {err}", input.name);
                                }
                            }

                            // Capture release date for children
                            let series_release_date = series_stream_props.release_date.clone();

                            if let Some(mut episodes) = parse_xtream_series_info(
                                &pli.get_uuid(),
                                &series_stream_props,
                                &group,
                                &series_name,
                                input,
                                series_release_date.as_ref(),
                                // `pli` is `XtreamPlaylistItem`, which stores header fields flattened.
                                // `source_ordinal` is copied from `PlaylistItemHeader.source_ordinal` on conversion.
                                pli.source_ordinal,
                            ) {
                                let config = &app_config.config.load();
                                match get_target_storage_path(config, target.name.as_str()) {
                                    None => {
                                        error!(
                                            "Failed to get target storage path {}. Can't save episodes",
                                            target.name
                                        );
                                    }
                                    Some(target_path) => {
                                        let mut in_memory_updates = Vec::new();
                                        let mut provider_series: HashMap<Arc<str>, Vec<ProviderEpisodeKey>> =
                                            HashMap::new();
                                        {
                                            let (mut target_id_mapping, _file_lock) = get_target_id_mapping(
                                                app_config,
                                                &target_path,
                                                target.use_memory_cache,
                                            )
                                            .await?;

                                            if let Some(_parent_id) = pli.get_provider_id() {
                                                let category_id = pli.get_category_id().unwrap_or(0);
                                                for episode in &mut episodes {
                                                    let episode_provider_id =
                                                        episode.header.get_provider_id().unwrap_or(0);
                                                    episode.header.virtual_id = target_id_mapping
                                                        .get_and_update_virtual_id(
                                                            &episode.header.uuid,
                                                            episode_provider_id,
                                                            episode.header.item_type,
                                                            pli.virtual_id,
                                                        );
                                                    episode.header.category_id = category_id;
                                                    provider_series.entry(pli.get_uuid().intern()).or_default().push(
                                                        ProviderEpisodeKey {
                                                            provider_id: episode_provider_id,
                                                            virtual_id: episode.header.virtual_id.get(),
                                                        },
                                                    );
                                                    if target.use_memory_cache {
                                                        in_memory_updates.push(VirtualIdRecord::new(
                                                            episode_provider_id,
                                                            episode.header.virtual_id,
                                                            episode.header.item_type,
                                                            pli.virtual_id,
                                                            episode.get_uuid(),
                                                        ));
                                                    }
                                                }
                                            }
                                            if let Err(err) = target_id_mapping.persist() {
                                                error!("Failed to persist target id mapping: {err}");
                                            }
                                        }

                                        let xtream_episodes: Vec<XtreamPlaylistItem> =
                                            episodes.iter().map(XtreamPlaylistItem::from).collect();
                                        match write_playlist_batch_item_upsert(
                                            app_config,
                                            &target.name,
                                            XtreamCluster::Series,
                                            &xtream_episodes,
                                        )
                                        .await
                                        {
                                            Ok(()) => {
                                                if target.use_memory_cache && !in_memory_updates.is_empty() {
                                                    playlists.insert_playlist_items(target, episodes).await;
                                                    playlists.update_target_id_mapping(target, in_memory_updates).await;
                                                }
                                            }
                                            Err(err) => {
                                                error!("Failed to persist playlist batch item update: {err}");
                                            }
                                        }

                                        if !provider_series.is_empty() {
                                            let mut series_pli = pli.clone();
                                            series_pli.additional_properties =
                                                Some(StreamProperties::Series(Box::new(series_stream_props)));
                                            rewrite_provider_series_info_episode_virtual_id(
                                                &mut series_pli,
                                                &provider_series,
                                            );
                                            match write_playlist_item_update(app_config, &target.name, &series_pli)
                                                .await
                                            {
                                                Ok(()) => {
                                                    if target.use_memory_cache {
                                                        playlists.update_playlist_items(target, &[&series_pli]).await;
                                                    }
                                                }
                                                Err(err) => {
                                                    error!("Failed to persist series stream: {err}");
                                                }
                                            }

                                            if let Some(value) = xtream_resolve_stream_info(
                                                app_config,
                                                playlists,
                                                user,
                                                target,
                                                xtream_output,
                                                &series_pli,
                                            )
                                            .await
                                            {
                                                return value;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            error!("Failed to persist series info: {err}");
                        }
                    }
                }
            }
        }
    }

    Err(TuliproxError::ApiXtream(format!(
        "Can't find stream with id: {}/{}/{}",
        target.name.replace(' ', "_").as_str(),
        cluster,
        pli.get_virtual_id()
    )))
}

async fn xtream_resolve_stream_info(
    app_config: &Arc<AppConfig>,
    _playlists: &PlaylistStorageState,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
    xtream_output: &XtreamTargetOutput,
    pli: &XtreamPlaylistItem,
) -> Option<Result<String, TuliproxError>> {
    let app_config = &app_config;
    let encrypt_secret = app_config.get_encrypt_secret();
    let options =
        match xtream_mapping_option_from_target_options(target, xtream_output, app_config, user, encrypt_secret) {
            Ok(options) => options,
            Err(err) => return Some(Err(err)),
        };
    prepare_xtream_resource_hosts(pli, &options).await;
    if let Some(content) = pli.get_resolved_info_document(&options) {
        return Some(
            serde_json::to_string(&content)
                .map_err(|err| TuliproxError::ApiXtream(format!("Failed to serialize stream info: {err}"))),
        );
    }
    None
}

pub fn get_skip_cluster(input: &ConfigInput) -> Vec<XtreamCluster> {
    let mut skip_cluster = vec![];
    if input.has_flag(ConfigInputFlags::SkipLive) {
        skip_cluster.push(XtreamCluster::Live);
    }
    if input.has_flag(ConfigInputFlags::SkipVod) {
        skip_cluster.push(XtreamCluster::Video);
    }
    if input.has_flag(ConfigInputFlags::SkipSeries) {
        skip_cluster.push(XtreamCluster::Series);
    }
    if skip_cluster.len() == 3 {
        info!("You have skipped all sections from xtream input {}", input.name);
    }
    skip_cluster
}

const ACTIONS: [(XtreamCluster, &str, &str); 3] = [
    (
        XtreamCluster::Live,
        tuliprox_core::model::XC_ACTION_GET_LIVE_CATEGORIES,
        tuliprox_core::model::XC_ACTION_GET_LIVE_STREAMS,
    ),
    (
        XtreamCluster::Video,
        tuliprox_core::model::XC_ACTION_GET_VOD_CATEGORIES,
        tuliprox_core::model::XC_ACTION_GET_VOD_STREAMS,
    ),
    (
        XtreamCluster::Series,
        tuliprox_core::model::XC_ACTION_GET_SERIES_CATEGORIES,
        tuliprox_core::model::XC_ACTION_GET_SERIES,
    ),
];

/// The configured root or alias account a login for `input`/`username` belongs to.
pub fn login_account_identity(
    app_config: &AppConfig,
    input: &InputSource,
    username: &str,
) -> Option<(Arc<str>, ProviderAccountIdentity)> {
    let sources = app_config.sources.load();
    let is_login_account = |name: &Arc<str>, user: Option<&str>, pass: &Option<String>| {
        *name == input.name && user == Some(username) && *pass == input.password
    };
    sources.inputs.iter().find_map(|configured| {
        if is_login_account(&configured.name, configured.username.as_deref(), &configured.password) {
            return Some((Arc::clone(&configured.name), configured.account_identity()));
        }
        configured
            .aliases
            .iter()
            .flatten()
            .find(|alias| is_login_account(&alias.name, alias.username.as_deref(), &alias.password))
            .map(|alias| (Arc::clone(&alias.name), alias.account_identity()))
    })
}

pub fn parse_xtream_user_info(content: &serde_json::Value) -> Option<XtreamLoginInfo> {
    let user_info = content.get("user_info").filter(|value| value.is_object())?;
    Some(XtreamLoginInfo {
        status: user_info
            .get("status")
            .and_then(get_string_from_serde_value)
            .and_then(|status| ProxyUserStatus::from_str(&status).ok()),
        exp_date: user_info.get("exp_date").and_then(get_i64_from_serde_value),
        max_connections: user_info.get("max_connections").and_then(get_u16_from_serde_value),
        active_connections: user_info.get("active_cons").and_then(get_u32_from_serde_value),
    })
}

fn parse_xtream_login_info(content: &serde_json::Value) -> XtreamLoginInfo {
    parse_xtream_user_info(content).unwrap_or_default()
}

/// A login response is a few hundred bytes; anything far larger is not one.
const MAX_LOGIN_RESPONSE_BYTES: usize = 1024 * 1024;
/// Upper bound for the whole single login, including a response body that never ends.
const LOGIN_DEADLINE: Duration = Duration::from_secs(30);

/// The account details of a login the provider accepted.
fn parse_accepted_login(content: &serde_json::Value) -> Result<XtreamLoginInfo, TuliproxError> {
    let rejected = |reason: &str| TuliproxError::RepositoryNetwork(format!("Xtream login {reason}"));
    let info = parse_xtream_user_info(content).ok_or_else(|| rejected("response missing user_info"))?;
    if content.pointer("/user_info/auth").and_then(get_i64_from_serde_value) == Some(0) {
        return Err(rejected("rejected by the provider"));
    }
    if info.is_empty() {
        return Err(rejected("response has no account details"));
    }
    Ok(info)
}

/// Sends a single Xtream login request without fallback, retries, or account-ban side effects.
pub async fn xtream_login_once(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    input: &InputSource,
) -> Result<XtreamLoginInfo, TuliproxError> {
    let options = request::TextContentFetchOptions::new(
        request::RequestFetchOptions::default().without_retries(),
        request::TextContentBodyOptions::default().with_max_decoded_bytes(MAX_LOGIN_RESPONSE_BYTES),
    );
    let request = Box::pin(request::download_text_content_with_headers_and_options(
        app_config, client, input, None, false, options,
    ));
    let (content, ..) = tokio::time::timeout(LOGIN_DEADLINE, request)
        .await
        .map_err(|_| TuliproxError::RepositoryNetwork("Xtream login request timed out".to_string()))?
        .map_err(|err| {
            TuliproxError::RepositoryNetwork(format!(
                "Xtream login request failed: {}",
                sanitize_sensitive_info(&err.to_string())
            ))
        })?;
    let content = serde_json::from_str::<serde_json::Value>(&content)
        .map_err(|err| TuliproxError::RepositoryNetwork(format!("Invalid Xtream login response: {err}")))?;
    parse_accepted_login(&content)
}

pub async fn xtream_login<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    input: &InputSource,
    username: &str,
) -> Result<Option<XtreamLoginInfo>, TuliproxError> {
    // Captured before the request: a response must never be attributed to an account whose URL or
    // credentials changed while the request was in flight.
    let account = login_account_identity(app_config, input, username);
    let content = if let Ok(content) = request::get_input_json_content(app_config, client, input, None, false).await {
        content
    } else {
        let input_source_account_info =
            input.with_url(format!("{}&action={}", input.url, tuliprox_core::model::XC_ACTION_GET_ACCOUNT_INFO));
        match request::get_input_json_content(app_config, client, &input_source_account_info, None, false).await {
            Ok(content) => content,
            Err(err) => {
                warn!("Failed to login xtream account {username} {err}");
                return Err(err);
            }
        }
    };

    let login_info = parse_xtream_login_info(&content);

    if let Some(cur_status) = login_info.status {
        if !cur_status.is_usable() {
            warn!("User status for user {username} is {cur_status:?}");
            let text = format!("User status for user {username} is {cur_status:?}");
            events.emit(EventMessage::ProviderAccount(ProviderAccountEvent {
                state: ProviderAccountState::StatusChanged,
                username: username.to_string(),
                provider: input.name.to_string(),
                status: Some(format!("{cur_status:?}")),
                expires_at: None,
                message: text,
            }));
        }
    }

    if login_info.exp_date.is_some() {
        let warn_days = app_config.config.load().expiry_warn_days();
        notify_account_expire(login_info.exp_date, events, username, &input.name, warn_days);
    }

    if login_info.is_empty() {
        return Ok(None);
    }
    if let Some((name, identity)) = account {
        events.observe_provider_account(ProviderAccountObservationPayload {
            name,
            identity,
            status: login_info.status,
            exp_date: login_info.exp_date,
            max_connections: login_info.max_connections,
            active_connections: login_info.active_connections,
            source: ProviderAccountInfoSource::PlaylistLogin,
        });
    }
    Ok(Some(login_info))
}

/// Publish the account-expiry state for `username` on `input_name`.
///
/// Emitting is synchronous and non-blocking, so this no longer awaits: the
/// notification is delivered by whoever subscribes to the bus.
pub fn notify_account_expire<E: EventSink>(
    exp_date: Option<i64>,
    events: &E,
    username: &str,
    input_name: &str,
    warn_days: u32,
) {
    notify_account_expire_at(Utc::now().timestamp(), exp_date, events, username, input_name, warn_days);
}

/// [`notify_account_expire`] against a caller-supplied instant.
///
/// The warning window comes from `messaging.expiry.warn_days` (three days
/// by default) and the expired/expiring split is a pure function of
/// `now_secs`; taking it as a parameter is what makes either branch reachable without
/// waiting for the calendar.
pub fn notify_account_expire_at<E: EventSink>(
    now_secs: i64,
    exp_date: Option<i64>,
    events: &E,
    username: &str,
    input_name: &str,
    warn_days: u32,
) {
    if let Some(expiration_timestamp) = exp_date {
        if expiration_timestamp > now_secs {
            let time_left = expiration_timestamp - now_secs;
            let warn_window_secs = i64::from(warn_days).saturating_mul(86_400);

            if time_left < warn_window_secs {
                if let Some(datetime) = DateTime::<Utc>::from_timestamp(expiration_timestamp, 0) {
                    let formatted = datetime.format("%Y-%m-%d %H:%M:%S").to_string();
                    warn!("User account for user {username} expires {formatted}");
                    let text = format!("User account for user {username} expires {formatted}");
                    // The suppression key lives on `ProviderAccountEvent`;
                    // re-checked on every refresh, this would otherwise
                    // notify on each playlist update inside the window.
                    events.emit(EventMessage::ProviderAccount(ProviderAccountEvent {
                        state: ProviderAccountState::Expiring,
                        username: username.to_string(),
                        provider: input_name.to_string(),
                        status: None,
                        expires_at: Some(expiration_timestamp),
                        message: text,
                    }));
                }
            }
        } else {
            warn!("User account for user {username} is expired");
            let text = format!("User account for user {username} for provider {input_name} is expired");
            events.emit(EventMessage::ProviderAccount(ProviderAccountEvent {
                state: ProviderAccountState::Expired,
                username: username.to_string(),
                provider: input_name.to_string(),
                status: None,
                expires_at: Some(expiration_timestamp),
                message: text,
            }));
        }
    }
}

/// Returns the requested clusters that are not skipped. Staged inputs are resolved into
/// standalone inputs upstream, so this no longer performs per-cluster source partitioning.
pub fn requested_clusters(requested: Option<&[XtreamCluster]>, skip_cluster: &[XtreamCluster]) -> Vec<XtreamCluster> {
    let all_clusters = [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series];
    all_clusters
        .into_iter()
        .filter(|cluster| {
            let is_requested = requested.is_none_or(|c| c.contains(cluster));
            is_requested && !skip_cluster.contains(cluster)
        })
        .collect()
}

fn apply_cluster_update_quality(
    fetch: &mut PlaylistFetch,
    cluster: XtreamCluster,
    current_count: Option<usize>,
    threshold: u8,
    mut candidate_groups: Vec<PlaylistGroup>,
) {
    let candidate_count = candidate_groups.iter().map(|group| group.channels.len()).sum();
    let decision = evaluate_update_quality(current_count, candidate_count, threshold);
    if let Some(rejection) = decision.rejection(cluster) {
        fetch.quality_rejections.push(rejection);
    } else {
        if let Some(acceptance) = decision.acceptance(cluster) {
            fetch.quality_acceptances.push(acceptance);
        }
        fetch.groups.append(&mut candidate_groups);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum XtreamDownloadScope {
    PlaylistUpdate { quality: UpdateQualityPolicy },
    Direct,
}

struct XtreamDownloadContext {
    source_input_type: InputType,
    scope: XtreamDownloadScope,
}

fn disk_cluster_quality_policy(
    scope: XtreamDownloadScope,
    input: &ConfigInput,
    cluster: XtreamCluster,
) -> XtreamClusterQualityPolicy {
    let configured_threshold = input.options.as_ref().map_or(0, |options| options.update_quality.threshold(cluster));
    match scope {
        XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce } => {
            XtreamClusterQualityPolicy::Enforce { threshold: configured_threshold }
        }
        XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Bypass } => {
            XtreamClusterQualityPolicy::Bypass { configured_threshold }
        }
        XtreamDownloadScope::Direct => XtreamClusterQualityPolicy::Enforce { threshold: 0 },
    }
}

fn apply_disk_cluster_publish_result(fetch: &mut PlaylistFetch, mut result: XtreamClusterPublishBatchResult) {
    fetch.completed_clusters.append(&mut result.completed_clusters);
    fetch.quality_acceptances.append(&mut result.quality_acceptances);
    fetch.quality_rejections.append(&mut result.quality_rejections);
    fetch.force_updates.append(&mut result.force_updates);
    fetch.errors.append(&mut result.errors);
    if let Some(cluster) = result.failed_cluster {
        fetch.failed_clusters.push(cluster);
    }
}

struct InMemoryXtreamCandidateWinner {
    group_index: usize,
    item: PlaylistItem,
}

fn input_btree_provider_id(item: &PlaylistItem) -> ProviderId {
    let header = &item.header;
    let missing_live_input_identity = header.input_stream_id.is_empty()
        && (header.item_type.is_live() || header.item_type == PlaylistItemType::Catchup);
    let provider_id = if missing_live_input_identity { None } else { item.get_provider_id() };

    // The input BTree uses the converted item's provider id as its key. Keeping
    // the same unset sentinel here is required for candidate/baseline parity.
    ProviderId::new(provider_id.unwrap_or_default())
}

fn normalize_in_memory_xtream_candidate(mut candidate_groups: Vec<PlaylistGroup>) -> Vec<PlaylistGroup> {
    let candidate_count = candidate_groups.iter().map(|group| group.channels.len()).sum();
    let mut winning_position_by_provider_id = HashMap::<ProviderId, usize>::with_capacity(candidate_count);
    let mut candidates = Vec::<Option<InMemoryXtreamCandidateWinner>>::with_capacity(candidate_count);

    for (group_index, group) in candidate_groups.iter_mut().enumerate() {
        for item in std::mem::take(&mut group.channels) {
            let provider_id = input_btree_provider_id(&item);
            let candidate_position = candidates.len();
            if let Some(previous_position) = winning_position_by_provider_id.insert(provider_id, candidate_position) {
                candidates[previous_position] = None;
            }
            candidates.push(Some(InMemoryXtreamCandidateWinner { group_index, item }));
        }
    }

    for winner in candidates.into_iter().flatten() {
        candidate_groups[winner.group_index].channels.push(winner.item);
    }
    candidate_groups.retain(|group| !group.channels.is_empty());
    candidate_groups
}

async fn apply_in_memory_cluster_download<B, Fut>(
    scope: XtreamDownloadScope,
    input: &ConfigInput,
    cluster: XtreamCluster,
    mut candidate_groups: Vec<PlaylistGroup>,
    fetch: &mut PlaylistFetch,
    load_baseline_count: B,
) -> Result<(), TuliproxError>
where
    B: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<usize>, TuliproxError>>,
{
    match scope {
        XtreamDownloadScope::Direct => {
            fetch.groups.append(&mut candidate_groups);
            fetch.completed_clusters.push(cluster);
            return Ok(());
        }
        XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Bypass } => {
            candidate_groups = normalize_in_memory_xtream_candidate(candidate_groups);
            let candidate_count = candidate_groups.iter().map(|group| group.channels.len()).sum();
            let configured_threshold =
                input.options.as_ref().map_or(0, |options| options.update_quality.threshold(cluster));
            fetch.groups.append(&mut candidate_groups);
            fetch.force_updates.push(ClusterForceUpdate { cluster, candidate_count, configured_threshold });
            fetch.completed_clusters.push(cluster);
            return Ok(());
        }
        XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce } => {}
    }

    let threshold = input.options.as_ref().map_or(0, |options| options.update_quality.threshold(cluster));
    let current_count = if threshold == 0 {
        None
    } else {
        candidate_groups = normalize_in_memory_xtream_candidate(candidate_groups);
        load_baseline_count().await?
    };
    apply_cluster_update_quality(fetch, cluster, current_count, threshold, candidate_groups);
    fetch.completed_clusters.push(cluster);
    Ok(())
}

/// Why an Xtream account cannot download the playlist.
enum AccountRejection {
    /// The provider refused these credentials: it reported the account as blocked (banned, disabled, ...) or
    /// expired, or answered the login with HTTP 401 or 403. Another account of the same input may still work.
    Rejected(TuliproxError),
    /// The provider could not be asked (unreachable, server error, other HTTP status). Every account of the
    /// provider would fail the same way, so no other account is tried.
    LoginFailed(TuliproxError),
}

/// Whether a failed login is the provider refusing the credentials (HTTP 401 or 403).
fn is_refused_login(error: &TuliproxError) -> bool {
    request::request_failed_status(error.message())
        .is_some_and(|status| matches!(status, reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN))
}

async fn verify_xtream_playlist_account<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    source: &InputSource,
    username: &str,
) -> Result<(), AccountRejection> {
    let info = match xtream_login(app_config, client, events, source, username).await {
        Ok(info) => info,
        Err(err) if is_refused_login(&err) => return Err(AccountRejection::Rejected(err)),
        Err(err) => return Err(AccountRejection::LoginFailed(err)),
    };
    if info.is_some_and(|info| info.status.is_some_and(|status| !status.is_usable()) || is_input_expired(info.exp_date))
    {
        return Err(AccountRejection::Rejected(TuliproxError::ConfigInput(format!(
            "Provider account {} is blocked or expired",
            source.name
        ))));
    }
    Ok(())
}

/// An authenticated source session, or the reason this account cannot be used.
enum XtreamSession {
    /// The provider accepted the account; the value is the API base URL including the credentials.
    Ready(String),
    /// This account cannot be used, but the provider did not refuse its credentials.
    Unavailable(TuliproxError),
}

/// Resolves the provider API base URL of `input_source` and verifies that its account is usable.
///
/// `Err` means the provider refused this account (blocked, expired, HTTP 401/403), so the caller may try
/// another account of the same input.
async fn open_xtream_session<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    input: &ConfigInput,
    input_source: &InputSource,
) -> Result<XtreamSession, TuliproxError> {
    let username = input_source.username.as_deref().unwrap_or("");
    let password = input_source.password.as_deref().unwrap_or("");
    let base_input_url = if input_source.url.starts_with(PROVIDER_SCHEME_PREFIX) {
        input_source.url.clone()
    } else {
        match input.resolve_url(&input_source.url) {
            Ok(url) => url.into_owned(),
            Err(err) => return Ok(XtreamSession::Unavailable(err)),
        }
    };
    let base_url = get_xtream_stream_url_base(&base_input_url, username, password);
    let login_source = input_source.with_url(base_url.clone());

    match verify_xtream_playlist_account(app_config, client, events, &login_source, username).await {
        Ok(()) => Ok(XtreamSession::Ready(base_url)),
        Err(AccountRejection::Rejected(err)) => Err(err),
        Err(AccountRejection::LoginFailed(err)) => {
            error!("Could not log in with xtream user {username} for provider {}. {err}", input.name);
            Ok(XtreamSession::Unavailable(err))
        }
    }
}

/// Downloads xtream clusters from a single account of `input`.
///
/// `Err` means the provider refused this account (blocked, expired, HTTP 401/403), so the caller may try another
/// account; every other failure is part of the returned fetch.
async fn download_xtream_from_source<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    input: &ConfigInput,
    input_source: &InputSource,
    clusters: &[XtreamCluster],
    context: XtreamDownloadContext,
) -> Result<PlaylistFetch, TuliproxError> {
    let base_url = match open_xtream_session(app_config, client, events, input, input_source).await {
        Ok(XtreamSession::Ready(base_url)) => base_url,
        Ok(XtreamSession::Unavailable(err)) => {
            return Ok(PlaylistFetch { failed_clusters: clusters.to_vec(), ..PlaylistFetch::failed(err) });
        }
        Err(err) => return Err(err),
    };

    let cfg = app_config.config.load();
    let storage_dir = &cfg.storage_dir;
    let use_disk_based_processing = cfg.disk_based_processing && context.source_input_type.is_xtream();
    let mut fetch = PlaylistFetch::groups(Vec::with_capacity(128)).persisted(use_disk_based_processing);

    let mut staged_clusters = Vec::new();
    let mut disk_stage_batch_result = XtreamClusterPublishBatchResult::default();
    for (xtream_cluster, category, stream) in &ACTIONS {
        if !clusters.contains(xtream_cluster) {
            continue;
        }
        let documents = XtreamClusterDocuments {
            input_source,
            base_url: &base_url,
            cluster: *xtream_cluster,
            actions: (category, stream),
            storage_dir,
            persist: input.persist.as_deref(),
        };
        let Some((category_content, stream_content)) =
            acquire_xtream_cluster_documents(app_config, client, documents, &mut fetch).await
        else {
            continue;
        };
        if use_disk_based_processing {
            let staged = stage_downloaded_xtream_cluster(
                app_config,
                input,
                *xtream_cluster,
                disk_cluster_quality_policy(context.scope, input, *xtream_cluster),
                category_content,
                stream_content,
                &mut disk_stage_batch_result,
            )
            .await;
            match staged {
                Some(outcome) => staged_clusters.push(outcome),
                // One failed cluster stops the ordered batch; the clusters behind it stay unpublished.
                None => break,
            }
        } else {
            match xtream::parse_xtream(input, *xtream_cluster, category_content, stream_content).await {
                Ok(sub_playlist_parsed) => {
                    if let Some(xtream_sub_playlist) = sub_playlist_parsed {
                        if let Err(err) = apply_in_memory_cluster_download(
                            context.scope,
                            input,
                            *xtream_cluster,
                            xtream_sub_playlist,
                            &mut fetch,
                            || count_input_xtream_cluster(app_config, input, *xtream_cluster),
                        )
                        .await
                        {
                            fetch.record_cluster_error(*xtream_cluster, err);
                        }
                    } else {
                        error!(
                            "Could not parse playlist {xtream_cluster} for input {}: {}",
                            input_source.name,
                            sanitize_sensitive_info(&input_source.url)
                        );
                    }
                }
                Err(err) => fetch.record_cluster_error(*xtream_cluster, err),
            }
        }
    }

    if use_disk_based_processing {
        let result = if disk_stage_batch_result.has_failure() || staged_clusters.is_empty() {
            disk_stage_batch_result
        } else {
            publish_staged_xtream_clusters(app_config, input, staged_clusters, disk_stage_batch_result).await
        };
        for err in &result.errors {
            error!("disk-based Xtream cluster refresh failed for input '{}': {err}", input.name);
        }
        let stopped_at = result.failed_cluster;
        apply_disk_cluster_publish_result(&mut fetch, result);
        record_unreached_xtream_clusters(&mut fetch, clusters, stopped_at);
    }

    Ok(fetch)
}

/// What one cluster of a source asks for: its two provider actions and where a persisted copy goes.
struct XtreamClusterDocuments<'a> {
    input_source: &'a InputSource,
    base_url: &'a str,
    cluster: XtreamCluster,
    actions: (&'a str, &'a str),
    storage_dir: &'a str,
    persist: Option<&'a str>,
}

/// Downloads the category and stream documents of one cluster, recording every failure on `fetch`.
///
async fn acquire_xtream_cluster_documents(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    documents: XtreamClusterDocuments<'_>,
    fetch: &mut PlaylistFetch,
) -> Option<(request::DynReader, request::DynReader)> {
    let XtreamClusterDocuments { input_source, base_url, cluster, actions: (category, stream), storage_dir, persist } =
        documents;
    let category_source = input_source.with_url(concat_string!(base_url, "&action=", category));
    let stream_source = input_source.with_url(concat_string!(base_url, "&action=", stream));
    let category_path =
        tuliprox_core::utils::prepare_file_path(persist, storage_dir, concat_string!(category, "_").as_str());
    let stream_path =
        tuliprox_core::utils::prepare_file_path(persist, storage_dir, concat_string!(stream, "_").as_str());

    match futures::join!(
        request::get_input_json_content_as_stream(app_config, client, &category_source, category_path),
        request::get_input_json_content_as_stream(app_config, client, &stream_source, stream_path)
    ) {
        (Ok(categories), Ok(streams)) => Some((categories, streams)),
        (Err(first), Err(second)) => {
            fetch.record_cluster_error(cluster, first);
            fetch.record_cluster_error(cluster, second);
            None
        }
        (_, Err(error)) | (Err(error), _) => {
            fetch.record_cluster_error(cluster, error);
            None
        }
    }
}

/// Stages one already downloaded cluster for disk publication.
///
/// `None` records the technical failure that stops the ordered batch. Clusters already staged in that batch are
/// then dropped, so a partially refreshed cluster set never reaches the provider's catalog.
async fn stage_downloaded_xtream_cluster(
    app_config: &Arc<AppConfig>,
    input: &ConfigInput,
    cluster: XtreamCluster,
    quality: XtreamClusterQualityPolicy,
    categories: request::DynReader,
    streams: request::DynReader,
    batch: &mut XtreamClusterPublishBatchResult,
) -> Option<StagedXtreamClusterOutcome> {
    let request = XtreamClusterRefreshRequest { cluster, quality, categories, streams };
    let outcome = match stage_input_xtream_playlist_cluster_to_disk(app_config, input, request).await {
        Ok(outcome) => outcome,
        Err(error) => {
            batch.record_cluster_error(cluster, error);
            return None;
        }
    };
    batch.record_evaluation(outcome.evaluation());
    match outcome {
        StagedXtreamClusterOutcome::Failed { error, .. } => {
            batch.record_cluster_error(cluster, error);
            None
        }
        publishable => Some(publishable),
    }
}

/// Reports the requested clusters that a stopped batch never reached.
///
/// Clusters are processed in [`ACTIONS`] order, so only the requested clusters positioned behind `stopped_at` are
/// still unreported. A cluster ahead of the stop either completed or already carries its own, more precise error
/// from its download or staging attempt; inferring failure from absence in a reached set would blame it twice.
fn record_unreached_xtream_clusters(
    fetch: &mut PlaylistFetch,
    requested: &[XtreamCluster],
    stopped_at: Option<XtreamCluster>,
) {
    let Some(stopped_at) = stopped_at else {
        return;
    };
    let Some(stop_position) = ACTIONS.iter().position(|(cluster, ..)| *cluster == stopped_at) else {
        return;
    };
    for (position, (cluster, ..)) in ACTIONS.iter().enumerate() {
        if position <= stop_position || !requested.contains(cluster) {
            continue;
        }
        fetch.record_cluster_error(
            *cluster,
            TuliproxError::RepositoryXtream(format!(
                "Xtream cluster {cluster} was not refreshed because cluster {stopped_at} failed earlier in this batch"
            )),
        );
    }
}

async fn download_xtream_playlist_with_scope<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    events: &E,
    input: &ConfigInput,
    clusters: Option<&[XtreamCluster]>,
    scope: XtreamDownloadScope,
) -> PlaylistFetch {
    let skip_cluster = get_skip_cluster(input);
    let main_clusters = requested_clusters(clusters, &skip_cluster);

    let mut fetch = PlaylistFetch::groups(Vec::with_capacity(128));

    if !main_clusters.is_empty() {
        check_alias_user_state(events, input, app_config.config.load().expiry_warn_days());
        let mut accounts = input.playlist_accounts();
        let Some(mut account) = accounts.next() else {
            return PlaylistFetch {
                failed_clusters: main_clusters,
                ..PlaylistFetch::failed(TuliproxError::ConfigInput(format!(
                    "No available provider account for {}",
                    input.name
                )))
            };
        };
        // A refused account (blocked, expired, HTTP 401/403) hands over to the next usable account in the same run. Each account is
        // logged in at most once, and only when the one before it was rejected; an alias with the credentials of a
        // rejected account is skipped.
        let mut rejected = Vec::new();
        let mut source_fetch = loop {
            let source = match InputSource::for_input(
                account.as_ref(),
                http_clients.map(|clients| clients.proxy_manager.as_ref()),
            ) {
                Ok(source) => source,
                Err(err) => {
                    break PlaylistFetch { failed_clusters: main_clusters.clone(), ..PlaylistFetch::failed(err) }
                }
            };
            let account_client = client_for_route(source.proxy_route(), client);
            match download_xtream_from_source(
                app_config,
                &account_client,
                events,
                input,
                &source,
                &main_clusters,
                XtreamDownloadContext { source_input_type: input.input_type, scope },
            )
            .await
            {
                Ok(source_fetch) => break source_fetch,
                Err(err) => {
                    rejected.push(account.account_identity());
                    let Some(next) = accounts.find(|next| !rejected.contains(&next.account_identity())) else {
                        error!("{err}; input '{}' has no other usable account", input.name);
                        break PlaylistFetch { failed_clusters: main_clusters.clone(), ..PlaylistFetch::failed(err) };
                    };
                    warn!("{err}; input '{}' continues with account '{}'", input.name, next.name);
                    account = next;
                }
            }
        };
        fetch.groups.append(&mut source_fetch.groups);
        fetch.errors.append(&mut source_fetch.errors);
        fetch.failed_clusters.append(&mut source_fetch.failed_clusters);
        fetch.completed_clusters.append(&mut source_fetch.completed_clusters);
        fetch.quality_acceptances.append(&mut source_fetch.quality_acceptances);
        fetch.quality_rejections.append(&mut source_fetch.quality_rejections);
        fetch.force_updates.append(&mut source_fetch.force_updates);
        fetch.persisted |= source_fetch.persisted;
    }

    for (grp_id, plg) in (1_u32..).zip(fetch.groups.iter_mut()) {
        plg.id = grp_id;
    }

    fetch
}

/// Downloads an Xtream candidate for the playlist-update flow and applies the configured quality policy.
pub async fn download_xtream_playlist<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    input: &ConfigInput,
    clusters: Option<&[XtreamCluster]>,
    quality: UpdateQualityPolicy,
) -> PlaylistFetch {
    download_xtream_playlist_with_clients(app_config, client, None, events, input, clusters, quality).await
}

/// Downloads an Xtream candidate using per-selection `http_clients` when supplied.
pub async fn download_xtream_playlist_with_clients<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    events: &E,
    input: &ConfigInput,
    clusters: Option<&[XtreamCluster]>,
    quality: UpdateQualityPolicy,
) -> PlaylistFetch {
    download_xtream_playlist_with_scope(
        app_config,
        client,
        http_clients,
        events,
        input,
        clusters,
        XtreamDownloadScope::PlaylistUpdate { quality },
    )
    .await
}

/// Downloads Xtream data for a direct caller without consulting the persisted update baseline.
pub async fn download_xtream_playlist_direct<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    events: &E,
    input: &ConfigInput,
    clusters: Option<&[XtreamCluster]>,
) -> PlaylistFetch {
    download_xtream_playlist_with_scope(app_config, client, None, events, input, clusters, XtreamDownloadScope::Direct)
        .await
}

/// Downloads Xtream data for a direct caller with per-selection `http_clients`.
pub async fn download_xtream_playlist_direct_with_clients<E: EventSink>(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    http_clients: Option<&Arc<HttpClients>>,
    events: &E,
    input: &ConfigInput,
    clusters: Option<&[XtreamCluster]>,
) -> PlaylistFetch {
    download_xtream_playlist_with_scope(
        app_config,
        client,
        http_clients,
        events,
        input,
        clusters,
        XtreamDownloadScope::Direct,
    )
    .await
}

fn check_alias_user_state<E: EventSink>(events: &E, input: &ConfigInput, warn_days: u32) {
    if let Some(aliases) = input.aliases.as_ref() {
        for alias in aliases {
            if is_input_expired(alias.exp_date) {
                notify_account_expire(
                    alias.exp_date,
                    events,
                    alias.username.as_ref().map_or("", |s| s.as_str()),
                    &alias.name,
                    warn_days,
                );
            }
        }
    }

    // TODO figure out how and when to call it to avoid provider bans. Possible reason for provider ban is to avoid brute force attacks.

    //
    // let cfg = Arc::clone(cfg);
    // let client = Arc::clone(client);
    // let input = Arc::clone(input);
    //
    // tokio::spawn(async move {
    //     for alias in &aliases {
    //         // Random wait time  60–180 seconds to avoid provider block
    //         let delay = u64::from(fastrand::u32(60..=180));
    //         tokio::time::sleep(tokio::time::Duration::from_secs(delay)).await;
    //
    //         if let (Some(username), Some(password)) =
    //             (alias.username.as_ref(), alias.password.as_ref())
    //         {
    //             let mut input_source: InputSource = input.as_ref().into();
    //             input_source.username.clone_from(&alias.username);
    //             input_source.password.clone_from(&alias.password);
    //             input_source.url.clone_from(&alias.url);
    //             let base_url = get_xtream_stream_url_base(
    //                 &input_source.url,
    //                 username,
    //                 password,
    //             );
    //             let input_source_login = input_source.with_url(base_url.clone());
    //
    //             match xtream_login(&cfg, &client, &input_source_login, username).await {
    //                 Ok(Some(xtream_login_info)) => {
    //                     // TODO need to update the alias
    //
    //                 }
    //                 Ok(None) => error!("Could log in with xtream user {} for provider {}. But could not extract account info", username, alias.name),
    //                 Err(err) => error!("Could not log in with xtream user {} for provider {}. {err}",username,alias.name),
    //             }
    //         }
    //     }
    // });
}

/// Build the `get_vod_info` document for one item.
///
/// `configured_extension` is the input's `options.default_container_extension`. It answers after the
/// provider value, the item URL and a sampled value, and never overrides them; when it is unset too, the
/// built-in default applies. This path builds one document per request, so the sampled value is read
/// directly from the published map: a memory lookup, no I/O.
pub fn create_vod_info_from_item(pli: &XtreamPlaylistItem, configured_extension: Option<&str>) -> String {
    let category_id = pli.category_id;
    let added = pli.additional_properties.as_ref().and_then(StreamProperties::get_last_modified).unwrap_or(0);
    let name = &pli.name;
    let stored_extension = pli.get_container_extension();
    let sampled_extension = sampled_container_extension(&pli.input_name, pli.provider_id);
    let extension = resolve_container_extension_with_ledger(
        stored_extension.as_deref().unwrap_or(""),
        &pli.url,
        sampled_extension.as_deref(),
        configured_extension,
    );

    let mut doc = XtreamVideoInfoDoc::default();
    doc.info.name.clone_from(name);
    doc.movie_data.stream_id = pli.virtual_id.get();
    doc.movie_data.name.clone_from(name);
    doc.movie_data.added = added.intern();
    doc.movie_data.category_id = category_id.intern();
    doc.movie_data.category_ids.push(category_id);
    doc.movie_data.container_extension = extension.as_ref().intern();
    doc.movie_data.custom_sid = None;

    serde_json::to_string(&doc).unwrap_or(String::new())
}

/// Build a provider result through the real repository/publication adapter.
#[cfg(feature = "test-support")]
pub async fn publication_fixture_fetch(
    config: &Arc<AppConfig>,
    input: &ConfigInput,
    requested: &[XtreamCluster],
    failure: Option<XtreamCluster>,
    policy: UpdateQualityPolicy,
) -> PlaylistFetch {
    let result = tuliprox_repository::publication_fixture::publish(config, input, requested, failure, policy).await;
    let mut fetch = PlaylistFetch::default().persisted(true);
    apply_disk_cluster_publish_result(&mut fetch, result);
    fetch
}

#[cfg(test)]
mod tests {
    use super::{
        apply_cluster_update_quality, apply_disk_cluster_publish_result, apply_in_memory_cluster_download,
        create_vod_info_from_item, disk_cluster_quality_policy, input_btree_provider_id, requested_clusters,
        XtreamDownloadScope,
    };
    use crate::provider::PlaylistFetch;
    use serde_json::Value;
    use shared::{
        error::TuliproxError,
        model::{
            ConfigInputOptionsDto, ConfigInputUpdateQualityDto, InputType, PlaylistGroup, PlaylistItem,
            PlaylistItemHeader, PlaylistItemType, ProxyType, UpdateQualityPolicy, XtreamCluster, XtreamPlaylistItem,
        },
        utils::Internable,
    };
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tuliprox_core::model::{
        ClusterForceUpdate, ClusterUpdateAcceptance, ClusterUpdateRejection, ConfigInput, ConfigInputFlags,
        ConfigInputFlagsSet, ConfigInputOptions, ProxyUserCredentials,
    };
    use tuliprox_repository::{
        XtreamClusterPublishBatchResult, XtreamClusterPublishOutcome, XtreamClusterQualityPolicy,
    };

    /// Records what reached the bus, so the expiry branches can be asserted rather than
    /// inferred from a log line.
    #[derive(Default)]
    struct RecordingSink(std::sync::Mutex<Vec<shared::model::ProviderAccountEvent>>);

    impl shared::model::EventSink for RecordingSink {
        fn emit(&self, event: shared::model::EventMessage) {
            if let shared::model::EventMessage::ProviderAccount(event) = event {
                self.0.lock().expect("sink poisoned").push(event);
            }
        }
    }

    impl RecordingSink {
        fn states(&self) -> Vec<shared::model::ProviderAccountState> {
            self.0.lock().expect("sink poisoned").iter().map(|event| event.state).collect()
        }
    }

    const EXPIRY: i64 = 1_700_000_000;

    const THREE_DAYS_IN_SECS: i64 = 3 * 86_400;

    #[test]
    fn an_account_past_its_expiry_is_reported_expired() {
        let sink = RecordingSink::default();
        super::notify_account_expire_at(EXPIRY + 1, Some(EXPIRY), &sink, "user", "provider", 3);
        assert_eq!(sink.states(), vec![shared::model::ProviderAccountState::Expired]);
    }

    #[test]
    fn an_account_inside_the_three_day_window_is_reported_expiring() {
        let sink = RecordingSink::default();
        super::notify_account_expire_at(EXPIRY - 60, Some(EXPIRY), &sink, "user", "provider", 3);
        assert_eq!(sink.states(), vec![shared::model::ProviderAccountState::Expiring]);
    }

    #[test]
    fn an_account_outside_the_three_day_window_is_quiet() {
        let sink = RecordingSink::default();
        // One second before the window opens.
        super::notify_account_expire_at(EXPIRY - THREE_DAYS_IN_SECS - 1, Some(EXPIRY), &sink, "u", "p", 3);
        assert_eq!(sink.states().len(), 0);
    }

    #[test]
    fn the_configured_warn_days_widen_the_window() {
        // Five days out: quiet with the default of three, expiring with seven.
        let five_days_out = EXPIRY - 5 * 86_400;
        let sink = RecordingSink::default();
        super::notify_account_expire_at(five_days_out, Some(EXPIRY), &sink, "u", "p", 3);
        assert_eq!(sink.states().len(), 0);
        let sink = RecordingSink::default();
        super::notify_account_expire_at(five_days_out, Some(EXPIRY), &sink, "u", "p", 7);
        assert_eq!(sink.states(), vec![shared::model::ProviderAccountState::Expiring]);
    }

    #[test]
    fn no_expiry_date_emits_nothing() {
        let sink = RecordingSink::default();
        super::notify_account_expire_at(EXPIRY, None, &sink, "user", "provider", 3);
        assert_eq!(sink.states().len(), 0);
    }

    fn options_with_flags(flags: &[ConfigInputFlags]) -> ConfigInputOptions {
        let mut set = ConfigInputFlagsSet::new();
        for flag in flags {
            set.set(*flag);
        }
        ConfigInputOptions { flags: set, ..ConfigInputOptions::defaults().clone() }
    }

    #[test]
    fn a_provider_vod_release_date_survives_in_every_spelling() {
        for key in ["releasedate", "release_date", "releaseDate"] {
            let mut info = serde_json::json!({ "name": "Movie" });
            info[key] = serde_json::json!("2020-01-10");
            let content = serde_json::json!({ "info": info, "movie_data": { "stream_id": 1 } }).to_string();

            let parsed = super::parse_provider_vod_info(&content).expect("provider answer parses");

            assert_eq!(parsed.info.releasedate.as_deref(), Some("2020-01-10"), "{key}");
        }
    }

    #[test]
    fn a_provider_series_release_date_survives_in_every_spelling() {
        for key in ["release_date", "releaseDate", "releasedate"] {
            let mut info = serde_json::json!({ "name": "Show" });
            info[key] = serde_json::json!("2020-01-10");
            let content = serde_json::json!({ "info": info, "seasons": [], "episodes": [] }).to_string();

            let parsed = super::parse_provider_series_info(&content).expect("provider answer parses");

            assert_eq!(parsed.info.release_date.as_ref(), "2020-01-10", "{key}");
        }
    }

    #[test]
    fn a_numeric_provider_release_date_reaches_the_vod_info() {
        for key in ["releasedate", "release_date", "releaseDate"] {
            let mut info = serde_json::json!({ "name": "Movie" });
            info[key] = serde_json::json!(2020);
            let content = serde_json::json!({ "info": info, "movie_data": { "stream_id": 1 } }).to_string();

            let parsed = super::parse_provider_vod_info(&content).expect("provider answer parses");

            assert_eq!(parsed.info.releasedate.as_deref(), Some("2020"), "{key}");
        }
    }

    #[test]
    fn a_numeric_provider_release_date_reaches_the_series_info() {
        for key in ["release_date", "releaseDate", "releasedate"] {
            let mut info = serde_json::json!({ "name": "Show" });
            info[key] = serde_json::json!(2020);
            let content = serde_json::json!({ "info": info, "seasons": [], "episodes": [] }).to_string();

            let parsed = super::parse_provider_series_info(&content).expect("provider answer parses");

            assert_eq!(parsed.info.release_date.as_ref(), "2020", "{key}");
        }
    }

    #[test]
    fn requested_clusters_respects_skip_flags() {
        let input = ConfigInput {
            name: "test".intern(),
            input_type: InputType::Xtream,
            options: Some(options_with_flags(&[ConfigInputFlags::SkipLive])),
            ..ConfigInput::default()
        };

        let skip_cluster = super::get_skip_cluster(&input);
        let clusters = requested_clusters(None, &skip_cluster);

        assert!(!clusters.contains(&XtreamCluster::Live));
        assert!(clusters.contains(&XtreamCluster::Video));
        assert!(clusters.contains(&XtreamCluster::Series));
    }

    #[test]
    fn requested_clusters_filters_by_requested_set() {
        let clusters = requested_clusters(Some(&[XtreamCluster::Live, XtreamCluster::Video]), &[]);
        assert_eq!(clusters, vec![XtreamCluster::Live, XtreamCluster::Video]);
    }

    #[test]
    fn requested_clusters_excludes_skip_clusters() {
        let clusters = requested_clusters(None, &[XtreamCluster::Series]);
        assert_eq!(clusters, vec![XtreamCluster::Live, XtreamCluster::Video]);
    }

    fn candidate_group(cluster: XtreamCluster, category_id: u32, count: usize) -> PlaylistGroup {
        let title = format!("{cluster}-{category_id}").intern();
        let channels = (0..count)
            .map(|index| {
                let stream_id = format!("{category_id}{index:03}").intern();
                PlaylistItem {
                    header: PlaylistItemHeader {
                        id: Arc::clone(&stream_id),
                        input_stream_id: stream_id,
                        name: format!("stream-{index}").intern(),
                        title: format!("stream-{index}").intern(),
                        group: Arc::clone(&title),
                        url: format!("http://provider.example/{cluster}/{index}").intern(),
                        item_type: PlaylistItemType::from(cluster),
                        xtream_cluster: cluster,
                        category_id,
                        input_name: "provider".intern(),
                        ..PlaylistItemHeader::default()
                    },
                }
            })
            .collect();
        PlaylistGroup { id: category_id, title, channels, xtream_cluster: cluster }
    }

    fn set_candidate_provider_id(item: &mut PlaylistItem, provider_id: u32) {
        let provider_id = provider_id.to_string().intern();
        item.header.id = Arc::clone(&provider_id);
        item.header.input_stream_id = provider_id;
    }

    #[test]
    fn in_memory_candidate_key_matches_persisted_input_btree_key() {
        let resolved = candidate_group(XtreamCluster::Video, 1, 1).channels.remove(0);

        let mut unresolved = candidate_group(XtreamCluster::Video, 2, 1).channels.remove(0);
        unresolved.header.id = "not-an-id".intern();
        unresolved.header.url = "http://provider.example/movie/not-an-id".intern();

        let mut missing_live_input_identity = candidate_group(XtreamCluster::Live, 3, 1).channels.remove(0);
        missing_live_input_identity.header.input_stream_id = "".intern();

        for (name, item) in [
            ("resolved", resolved),
            ("unresolved", unresolved),
            ("missing live input identity", missing_live_input_identity),
        ] {
            assert_eq!(
                input_btree_provider_id(&item).get(),
                XtreamPlaylistItem::from(&item).provider_id,
                "case: {name}"
            );
        }
    }

    #[tokio::test]
    async fn in_memory_quality_direct_download_skips_baseline_while_update_rejects_same_candidate() {
        let options = ConfigInputOptions::from(&ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 90, ..ConfigInputUpdateQualityDto::default() },
            ..ConfigInputOptionsDto::default()
        });
        let input = ConfigInput {
            name: "provider".intern(),
            input_type: InputType::Xtream,
            options: Some(options),
            ..ConfigInput::default()
        };
        let candidate = vec![candidate_group(XtreamCluster::Live, 1, 89)];
        let baseline_reads = AtomicUsize::new(0);

        let mut direct_fetch = PlaylistFetch::default();
        apply_in_memory_cluster_download(
            XtreamDownloadScope::Direct,
            &input,
            XtreamCluster::Live,
            candidate.clone(),
            &mut direct_fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(100))
            },
        )
        .await
        .expect("direct candidate should be accepted");

        assert_eq!(baseline_reads.load(Ordering::SeqCst), 0);
        assert_eq!(direct_fetch.groups.len(), 1);
        assert_eq!(direct_fetch.groups[0].channels.len(), 89);
        assert_eq!(direct_fetch.quality_rejections.len(), 0);

        let mut update_fetch = PlaylistFetch::default();
        apply_in_memory_cluster_download(
            XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce },
            &input,
            XtreamCluster::Live,
            candidate,
            &mut update_fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(100))
            },
        )
        .await
        .expect("update candidate should produce a domain decision");

        assert_eq!(baseline_reads.load(Ordering::SeqCst), 1);
        assert!(update_fetch.groups.is_empty());
        assert_eq!(
            update_fetch.quality_rejections,
            vec![tuliprox_core::model::ClusterUpdateRejection {
                cluster: XtreamCluster::Live,
                current_count: 100,
                candidate_count: 89,
                threshold: 90,
                quality: 89,
            }]
        );
    }

    #[tokio::test]
    async fn pipeline_transparency_in_memory_quality_preserves_accepted_evaluation() {
        let options = ConfigInputOptions::from(&ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 100, ..ConfigInputUpdateQualityDto::default() },
            ..ConfigInputOptionsDto::default()
        });
        let input = ConfigInput {
            name: "provider".intern(),
            input_type: InputType::Xtream,
            options: Some(options),
            ..ConfigInput::default()
        };
        let mut first_group = candidate_group(XtreamCluster::Live, 1, 1);
        set_candidate_provider_id(&mut first_group.channels[0], 7);
        let mut winning_group = candidate_group(XtreamCluster::Live, 2, 2);
        set_candidate_provider_id(&mut winning_group.channels[0], 7);
        set_candidate_provider_id(&mut winning_group.channels[1], 8);
        winning_group.channels[0].header.name = "winning-duplicate".intern();
        winning_group.channels[0].header.title = "winning-duplicate".intern();
        let baseline_reads = AtomicUsize::new(0);
        let mut fetch = PlaylistFetch::default();

        apply_in_memory_cluster_download(
            XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce },
            &input,
            XtreamCluster::Live,
            vec![first_group, winning_group],
            &mut fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(2))
            },
        )
        .await
        .expect("deduplicated candidate should be accepted");

        assert_eq!(baseline_reads.load(Ordering::SeqCst), 1);
        assert_eq!(fetch.quality_rejections.len(), 0);
        assert_eq!(
            fetch.quality_acceptances,
            vec![ClusterUpdateAcceptance {
                cluster: XtreamCluster::Live,
                current_count: Some(2),
                candidate_count: 2,
                threshold: 100,
                quality: Some(100),
            }]
        );
        assert_eq!(fetch.groups.len(), 1, "the emptied first category must be removed");
        assert_eq!(fetch.groups[0].id, 2);
        assert_eq!(fetch.groups[0].channels.len(), 2);
        let winner =
            fetch.groups[0].channels.iter().find(|item| item.header.id.as_ref() == "7").expect("winning duplicate");
        assert_eq!(winner.header.name.as_ref(), "winning-duplicate");
        assert_eq!(winner.header.category_id, 2);
    }

    #[tokio::test]
    async fn in_memory_quality_direct_and_disabled_paths_preserve_duplicate_rows_without_baseline_io() {
        let guarded_options = ConfigInputOptions::from(&ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 100, ..ConfigInputUpdateQualityDto::default() },
            ..ConfigInputOptionsDto::default()
        });
        let guarded_input = ConfigInput {
            name: "provider".intern(),
            input_type: InputType::Xtream,
            options: Some(guarded_options),
            ..ConfigInput::default()
        };
        let disabled_input = ConfigInput {
            name: "provider".intern(),
            input_type: InputType::Xtream,
            options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto::default())),
            ..ConfigInput::default()
        };
        let mut first_group = candidate_group(XtreamCluster::Live, 1, 1);
        set_candidate_provider_id(&mut first_group.channels[0], 7);
        let mut second_group = candidate_group(XtreamCluster::Live, 2, 1);
        set_candidate_provider_id(&mut second_group.channels[0], 7);
        let candidate = vec![first_group, second_group];
        let baseline_reads = AtomicUsize::new(0);

        let mut direct_fetch = PlaylistFetch::default();
        apply_in_memory_cluster_download(
            XtreamDownloadScope::Direct,
            &guarded_input,
            XtreamCluster::Live,
            candidate.clone(),
            &mut direct_fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(2))
            },
        )
        .await
        .expect("direct candidate should remain unguarded");

        let mut disabled_fetch = PlaylistFetch::default();
        apply_in_memory_cluster_download(
            XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce },
            &disabled_input,
            XtreamCluster::Live,
            candidate,
            &mut disabled_fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(2))
            },
        )
        .await
        .expect("disabled quality guard should preserve the candidate");

        assert_eq!(baseline_reads.load(Ordering::SeqCst), 0);
        assert_eq!(direct_fetch.groups.iter().map(|group| group.channels.len()).sum::<usize>(), 2);
        assert_eq!(disabled_fetch.groups.iter().map(|group| group.channels.len()).sum::<usize>(), 2);
        assert_eq!(direct_fetch.quality_rejections.len(), 0);
        assert_eq!(disabled_fetch.quality_rejections.len(), 0);
    }

    #[tokio::test]
    async fn in_memory_force_normalizes_and_accepts_without_baseline_io() {
        let options = ConfigInputOptions::from(&ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 100, ..ConfigInputUpdateQualityDto::default() },
            ..ConfigInputOptionsDto::default()
        });
        let input = ConfigInput {
            name: "provider".intern(),
            input_type: InputType::Xtream,
            options: Some(options),
            ..ConfigInput::default()
        };
        let mut first_group = candidate_group(XtreamCluster::Live, 1, 1);
        set_candidate_provider_id(&mut first_group.channels[0], 7);
        let mut winning_group = candidate_group(XtreamCluster::Live, 2, 2);
        set_candidate_provider_id(&mut winning_group.channels[0], 7);
        set_candidate_provider_id(&mut winning_group.channels[1], 8);
        winning_group.channels[0].header.name = "winning-duplicate".intern();
        let baseline_reads = AtomicUsize::new(0);
        let mut fetch = PlaylistFetch::default();

        apply_in_memory_cluster_download(
            XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Bypass },
            &input,
            XtreamCluster::Live,
            vec![first_group, winning_group],
            &mut fetch,
            || async {
                baseline_reads.fetch_add(1, Ordering::SeqCst);
                Ok(Some(100))
            },
        )
        .await
        .expect("forced candidate should be accepted");

        assert_eq!(baseline_reads.load(Ordering::SeqCst), 0);
        assert_eq!(fetch.quality_rejections.len(), 0);
        assert_eq!(fetch.groups.len(), 1);
        assert_eq!(fetch.groups[0].channels.len(), 2);
        assert_eq!(fetch.groups[0].channels[0].header.name.as_ref(), "winning-duplicate");
        assert_eq!(
            fetch.force_updates,
            vec![ClusterForceUpdate { cluster: XtreamCluster::Live, candidate_count: 2, configured_threshold: 100 }]
        );
    }

    #[test]
    fn in_memory_quality_applies_exact_90_percent_boundaries() {
        for (name, candidate_count, rejected) in [
            ("lower boundary", 90, false),
            ("below lower boundary", 89, true),
            ("upper boundary", 110, false),
            ("above upper boundary", 111, true),
        ] {
            let mut fetch = PlaylistFetch::default();
            apply_cluster_update_quality(
                &mut fetch,
                XtreamCluster::Live,
                Some(100),
                90,
                vec![candidate_group(XtreamCluster::Live, 1, candidate_count)],
            );

            assert_eq!(!fetch.quality_rejections.is_empty(), rejected, "case: {name}");
            assert_eq!(fetch.groups.is_empty(), rejected, "case: {name}");
            if rejected {
                let rejection = fetch.quality_rejections.first().expect("rejection report");
                assert_eq!(rejection.current_count, 100, "case: {name}");
                assert_eq!(rejection.candidate_count, candidate_count, "case: {name}");
                assert_eq!(rejection.threshold, 90, "case: {name}");
                assert_eq!(rejection.quality, 89, "case: {name}");
            }
        }
    }

    #[test]
    fn in_memory_quality_preserves_disabled_and_bootstrap_behavior() {
        let mut disabled = PlaylistFetch::default();
        apply_cluster_update_quality(
            &mut disabled,
            XtreamCluster::Live,
            Some(100),
            0,
            vec![candidate_group(XtreamCluster::Live, 1, 1)],
        );
        assert_eq!(disabled.groups[0].channels.len(), 1);
        assert_eq!(disabled.quality_rejections.len(), 0);

        let mut bootstrap = PlaylistFetch::default();
        apply_cluster_update_quality(
            &mut bootstrap,
            XtreamCluster::Video,
            None,
            90,
            vec![candidate_group(XtreamCluster::Video, 2, 3)],
        );
        assert_eq!(bootstrap.groups[0].channels.len(), 3);
        assert_eq!(bootstrap.quality_rejections.len(), 0);

        let mut empty_bootstrap = PlaylistFetch::default();
        apply_cluster_update_quality(&mut empty_bootstrap, XtreamCluster::Series, None, 90, Vec::new());
        assert!(empty_bootstrap.groups.is_empty());
        assert_eq!(
            empty_bootstrap.quality_rejections,
            vec![tuliprox_core::model::ClusterUpdateRejection {
                cluster: XtreamCluster::Series,
                current_count: 0,
                candidate_count: 0,
                threshold: 90,
                quality: 0,
            }]
        );
    }

    #[test]
    fn rejected_vod_does_not_block_accepted_live_and_series_clusters() {
        let mut fetch = PlaylistFetch::default();
        apply_cluster_update_quality(
            &mut fetch,
            XtreamCluster::Live,
            Some(100),
            90,
            vec![candidate_group(XtreamCluster::Live, 1, 90)],
        );
        apply_cluster_update_quality(
            &mut fetch,
            XtreamCluster::Video,
            Some(100),
            90,
            vec![candidate_group(XtreamCluster::Video, 2, 40), candidate_group(XtreamCluster::Video, 3, 49)],
        );
        apply_cluster_update_quality(
            &mut fetch,
            XtreamCluster::Series,
            Some(100),
            90,
            vec![candidate_group(XtreamCluster::Series, 4, 110)],
        );

        assert_eq!(fetch.groups.len(), 2);
        assert!(fetch.groups.iter().any(|group| group.xtream_cluster == XtreamCluster::Live));
        assert!(fetch.groups.iter().any(|group| group.xtream_cluster == XtreamCluster::Series));
        assert!(!fetch.groups.iter().any(|group| group.xtream_cluster == XtreamCluster::Video));
        assert_eq!(fetch.quality_rejections.len(), 1);
        assert_eq!(fetch.quality_rejections[0].cluster, XtreamCluster::Video);
        assert_eq!(fetch.quality_rejections[0].candidate_count, 89);
    }

    #[test]
    fn pipeline_transparency_disk_batch_transports_quality_and_error_facts_together() {
        let acceptance = ClusterUpdateAcceptance {
            cluster: XtreamCluster::Live,
            current_count: Some(100),
            candidate_count: 90,
            threshold: 90,
            quality: Some(90),
        };
        let rejection = ClusterUpdateRejection {
            cluster: XtreamCluster::Video,
            current_count: 100,
            candidate_count: 89,
            threshold: 90,
            quality: 89,
        };
        let force_update =
            ClusterForceUpdate { cluster: XtreamCluster::Series, candidate_count: 80, configured_threshold: 95 };
        let technical_error = TuliproxError::RepositoryXtream("injected post-quality failure".to_string());
        let mut fetch = PlaylistFetch::default().persisted(true);

        apply_disk_cluster_publish_result(
            &mut fetch,
            XtreamClusterPublishBatchResult {
                outcomes: vec![XtreamClusterPublishOutcome::QualityAccepted(acceptance)],
                completed_clusters: vec![XtreamCluster::Live],
                quality_acceptances: vec![acceptance],
                quality_rejections: vec![rejection],
                force_updates: vec![force_update],
                errors: vec![technical_error],
                failed_cluster: Some(XtreamCluster::Series),
            },
        );

        assert!(fetch.persisted);
        assert!(fetch.groups.is_empty());
        assert_eq!(fetch.quality_acceptances, vec![acceptance]);
        assert_eq!(fetch.quality_rejections, vec![rejection]);
        assert_eq!(fetch.force_updates, vec![force_update]);
        assert_eq!(fetch.errors.len(), 1);
        assert_eq!(fetch.failed_clusters, [XtreamCluster::Series]);
    }

    #[test]
    fn disk_quality_scope_disables_guard_for_direct_downloads() {
        let options = ConfigInputOptions::from(&ConfigInputOptionsDto {
            update_quality: ConfigInputUpdateQualityDto { live: 90, ..ConfigInputUpdateQualityDto::default() },
            ..ConfigInputOptionsDto::default()
        });
        let input = ConfigInput { options: Some(options), ..ConfigInput::default() };

        assert_eq!(
            disk_cluster_quality_policy(
                XtreamDownloadScope::PlaylistUpdate { quality: UpdateQualityPolicy::Enforce },
                &input,
                XtreamCluster::Live,
            ),
            XtreamClusterQualityPolicy::Enforce { threshold: 90 }
        );
        assert_eq!(
            disk_cluster_quality_policy(XtreamDownloadScope::Direct, &input, XtreamCluster::Live),
            XtreamClusterQualityPolicy::Enforce { threshold: 0 }
        );
    }

    fn test_vod_item() -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: shared::model::VirtualId::new(176_141),
            provider_id: 813_563,
            name: "Movie".intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: "".intern(),
            title: "Movie".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: "http://provider.example/movie/u/p/813563.mp4".intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: None,
            item_type: PlaylistItemType::Video,
            category_id: 7,
            input_name: "provider".intern(),
            channel_no: 1,
            source_ordinal: 1,
            input_stream_id: "813563".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    fn assert_vod_info_keeps_tuliprox_virtual_stream_id(proxy: ProxyType) {
        let mut user = ProxyUserCredentials::default();
        user.proxy = proxy;
        assert_eq!(user.proxy, proxy);
        let pli = test_vod_item();

        let content = create_vod_info_from_item(&pli, None);
        let doc: Value = serde_json::from_str(&content).expect("valid VOD info JSON");

        assert_eq!(doc["movie_data"]["stream_id"], 176_141);
    }

    #[test]
    fn create_vod_info_fills_a_blank_extension_from_the_configured_default() {
        let mut pli = test_vod_item();
        pli.url = "".intern();

        let content = create_vod_info_from_item(&pli, Some("mp4"));
        let doc: Value = serde_json::from_str(&content).expect("valid VOD info JSON");
        assert_eq!(doc["movie_data"]["container_extension"], "mp4");
    }

    #[test]
    fn create_vod_info_publishes_the_builtin_default_for_an_unresolved_extension() {
        // Stalker shape: no provider value and no URL until playback.
        let mut pli = test_vod_item();
        pli.url = "".intern();

        let content = create_vod_info_from_item(&pli, None);
        let doc: Value = serde_json::from_str(&content).expect("valid VOD info JSON");
        assert_eq!(doc["movie_data"]["container_extension"], shared::defaults::DEFAULT_CONTAINER_EXTENSION);
    }

    #[test]
    fn create_vod_info_keeps_the_provider_extension_over_the_configured_default() {
        let mut pli = test_vod_item();
        pli.additional_properties =
            Some(shared::model::StreamProperties::Video(Box::new(shared::model::VideoStreamProperties {
                container_extension: "mkv".intern(),
                ..Default::default()
            })));

        let content = create_vod_info_from_item(&pli, Some("mp4"));
        let doc: Value = serde_json::from_str(&content).expect("valid VOD info JSON");
        assert_eq!(doc["movie_data"]["container_extension"], "mkv");
    }

    #[test]
    fn create_vod_info_keeps_the_url_extension_over_the_configured_default() {
        let pli = test_vod_item();

        let content = create_vod_info_from_item(&pli, Some("mp4"));
        let doc: Value = serde_json::from_str(&content).expect("valid VOD info JSON");
        assert_eq!(doc["movie_data"]["container_extension"], "mp4");
    }

    #[test]
    fn create_vod_info_keeps_tuliprox_virtual_stream_id_for_redirect_users() {
        assert_vod_info_keeps_tuliprox_virtual_stream_id(ProxyType::Redirect);
    }

    #[test]
    fn create_vod_info_keeps_tuliprox_virtual_stream_id_for_reverse_users() {
        assert_vod_info_keeps_tuliprox_virtual_stream_id(ProxyType::Reverse(None));
    }

    #[test]
    fn parse_xtream_login_info_handles_connection_limits_matrix() {
        let cases: &[(&str, Value, Option<u16>, Option<u32>)] = &[
            ("number", serde_json::json!({"max_connections": 2, "active_cons": 1}), Some(2), Some(1)),
            ("numeric_string", serde_json::json!({"max_connections": "2", "active_cons": "1"}), Some(2), Some(1)),
            ("padded_string", serde_json::json!({"max_connections": " 2 ", "active_cons": "\t1\n"}), Some(2), Some(1)),
            ("zero_number", serde_json::json!({"max_connections": 0, "active_cons": 0}), Some(0), Some(0)),
            ("zero_string", serde_json::json!({"max_connections": "0", "active_cons": "0"}), Some(0), Some(0)),
            ("missing", serde_json::json!({}), None, None),
            ("null", serde_json::json!({"max_connections": null, "active_cons": null}), None, None),
            ("empty_string", serde_json::json!({"max_connections": "", "active_cons": "   "}), None, None),
            ("negative_number", serde_json::json!({"max_connections": -1, "active_cons": -5}), None, None),
            ("negative_string", serde_json::json!({"max_connections": "-1", "active_cons": "-5"}), None, None),
            ("non_numeric", serde_json::json!({"max_connections": "abc", "active_cons": "+2"}), None, None),
            (
                "overflow_number",
                serde_json::json!({"max_connections": 65_536_u64, "active_cons": 4_294_967_296_u64}),
                None,
                None,
            ),
            (
                "overflow_string",
                serde_json::json!({"max_connections": "65536", "active_cons": "4294967296"}),
                None,
                None,
            ),
            (
                "huge_string",
                serde_json::json!({"max_connections": "99999999999999999999999", "active_cons": "99999999999999999999999"}),
                None,
                None,
            ),
        ];

        for (label, user_info, expected_max, expected_active) in cases {
            let content = serde_json::json!({ "user_info": user_info });
            let parsed = super::parse_xtream_login_info(&content);
            assert_eq!(parsed.max_connections, *expected_max, "max_connections case {label}");
            assert_eq!(parsed.active_connections, *expected_active, "active_connections case {label}");
        }
    }
}
