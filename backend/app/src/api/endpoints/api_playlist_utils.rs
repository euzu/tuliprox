use crate::{
    api::{
        api_utils::{
            empty_json_list_response, json_or_bin_response, stream_json_or_bin_response_stream,
            stream_json_or_bin_response_try_stream,
        },
        endpoints::{
            v1_api_playlist::{
                epg_status::{apply_overlay_input, apply_overlay_target, override_key_of_ui_item},
                items::{
                    hidden_overlay_rows_for_explorer, override_kind_name, stored_item_key, visible_in_target_listing,
                },
            },
            xtream_api::{clear_explorer_catchup, props_support_archive, target_explorer_item},
        },
        model::AppState,
    },
    iptv::{m3u, xtream},
    model::{ConfigInput, ConfigTarget},
    processing::processor::{download_stalker_playlist, StalkerCluster},
    repository::{
        iter_raw_m3u_input_playlist, iter_raw_m3u_target_playlist, iter_raw_xtream_input_playlist,
        iter_raw_xtream_target_playlist,
    },
};
use axum::response::IntoResponse;
use serde_json::json;
use shared::{
    model::{
        ImdbRatingSource, InputPersistence, PlaylistItem, PlaylistItemHeader, TargetType, UiPlaylistItem, XtreamCluster,
    },
    utils::{
        concat_path, concat_path_leading_slash, interner_gc, is_valid_provider_rating, seal_web_ui_resource_url,
        Internable,
    },
};
use std::{collections::HashSet, sync::Arc};
use tokio_stream::StreamExt;
use tuliprox_core::{model::ImdbConfig, utils::memory::release_free_heap};

pub(in crate::api::endpoints) const STALKER_RESOURCE_SCHEME: &str = "stalker://";

fn stalker_cluster(cluster: XtreamCluster) -> StalkerCluster {
    match cluster {
        XtreamCluster::Live => StalkerCluster::Live,
        XtreamCluster::Video => StalkerCluster::Vod,
        XtreamCluster::Series => StalkerCluster::Series,
    }
}

fn stalker_refresh_pending_response(accept: Option<&str>) -> axum::response::Response {
    let items: Vec<UiPlaylistItem> = Vec::new();
    let mut response = json_or_bin_response(accept, &items).into_response();
    response.headers_mut().insert(
        axum::http::HeaderName::from_static("x-tuliprox-refresh-state"),
        axum::http::HeaderValue::from_static("in-progress"),
    );
    response
}

/// Collects the mapped explorer rows of `stream`; unreadable records are skipped and logged.
async fn collect_explorer_items<S, T, E, F>(mut stream: S, map_fn: F, source_name: &str) -> Vec<UiPlaylistItem>
where
    S: tokio_stream::Stream<Item = Result<T, E>> + Unpin,
    E: std::fmt::Display,
    F: Fn(T) -> Option<UiPlaylistItem>,
{
    let mut items = Vec::new();
    let mut skipped = 0usize;
    while let Some(res) = stream.next().await {
        match res {
            Ok(item) => {
                if let Some(ui_item) = map_fn(item) {
                    items.push(ui_item);
                }
            }
            Err(err) => {
                skipped += 1;
                log::warn!("Skipping unreadable playlist record for '{source_name}': {err}");
            }
        }
    }
    if skipped > 0 {
        log::warn!("Skipped {skipped} unreadable records for '{source_name}' in explorer mode");
    }
    items
}

/// Gives every explorer row with `virtual_id == 0` (raw input records) and every later row whose nonzero id duplicates an earlier row a unique explorer-local id above the
/// largest existing one. The ids are unique only within one response, which covers one cluster.
fn assign_explorer_virtual_ids(items: &mut [UiPlaylistItem]) {
    let mut next_id = items.iter().map(|item| item.virtual_id).max().unwrap_or(0).saturating_add(1);
    let mut seen: HashSet<u32> = HashSet::new();
    for item in items.iter_mut() {
        if item.virtual_id == 0 || !seen.insert(item.virtual_id) {
            while seen.contains(&next_id) {
                next_id = next_id.saturating_add(1);
            }
            item.virtual_id = next_id;
            seen.insert(next_id);
            next_id = next_id.saturating_add(1);
        }
    }
}

fn hidden_header_to_explorer_item(
    header: &PlaylistItemHeader,
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    imdb_config: Option<&ImdbConfig>,
) -> UiPlaylistItem {
    let mut item = UiPlaylistItem::from_playlist_item(&PlaylistItem { header: header.clone() }, true);
    let override_source_id =
        if header.input_stream_id.is_empty() { Arc::clone(&header.id) } else { Arc::clone(&header.input_stream_id) };
    let source_url = if header.input_url.is_empty() { &header.url } else { &header.input_url };
    let override_source_url = (!source_url.is_empty()).then(|| Arc::clone(source_url));
    if let Some(meta) = item.explorer_meta.as_mut() {
        meta.override_source_id = Some(override_source_id);
        meta.override_source_url = override_source_url;
    }
    rewrite_resource_url(encrypt_secret, resource_url, apply_raw_item_effective_rating(item, imdb_config))
}

async fn merge_target_hidden_explorer_items(
    items: &mut Vec<UiPlaylistItem>,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    app_state: &Arc<AppState>,
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    imdb_config: Option<&ImdbConfig>,
) {
    let (hidden_rows, aliases) = hidden_overlay_rows_for_explorer(app_state, target, cluster).await;
    if !hidden_rows.is_empty() {
        let existing_keys: HashSet<(String, &'static str, String)> = items
            .iter()
            .filter_map(|item| {
                let key = override_key_of_ui_item(item, &aliases)?;
                let parent = aliases.parent_of(&item.input_name).unwrap_or(item.input_name.as_ref()).to_string();
                Some((parent, override_kind_name(key.kind), key.id.to_string()))
            })
            .collect();
        for header in hidden_rows.iter() {
            if let Some(key) = stored_item_key(header, &aliases) {
                if !existing_keys.contains(&key) {
                    let mut ui_item = hidden_header_to_explorer_item(header, encrypt_secret, resource_url, imdb_config);
                    if target.has_output(TargetType::Xtream)
                        && !props_support_archive(
                            app_state,
                            &header.input_name,
                            &header.url,
                            header.additional_properties.as_ref(),
                        )
                    {
                        clear_explorer_catchup(&mut ui_item);
                    }
                    items.push(ui_item);
                }
            }
        }
        assign_explorer_virtual_ids(items);
    }
    apply_overlay_target(items, target, app_state).await;
}

/// Collects the visible Xtream target rows of the explorer, classifying each row so a
/// failover group row carries the archive of its playable members. Unreadable records are skipped and logged.
async fn collect_xtream_target_explorer_items<S, E>(
    mut stream: S,
    target: &ConfigTarget,
    cluster: XtreamCluster,
    app_state: &Arc<AppState>,
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    imdb_config: Option<&ImdbConfig>,
) -> Vec<UiPlaylistItem>
where
    S: tokio_stream::Stream<Item = Result<shared::model::XtreamPlaylistItem, E>> + Unpin,
    E: std::fmt::Display,
{
    let mut items = Vec::new();
    let mut skipped = 0usize;
    while let Some(res) = stream.next().await {
        match res {
            Ok(item) if visible_in_target_listing(cluster, &item) => {
                let classified = tuliprox_repository::target_stream_item::classify_virtual_id(
                    &app_state.app_config,
                    &app_state.playlists,
                    target,
                    item.virtual_id,
                )
                .await;
                items.push(rewrite_resource_url(
                    encrypt_secret,
                    resource_url,
                    apply_raw_item_effective_rating(target_explorer_item(app_state, &classified, item), imdb_config),
                ));
            }
            Ok(_) => {}
            Err(err) => {
                skipped += 1;
                log::warn!("Skipping unreadable playlist record for '{}': {err}", target.name);
            }
        }
    }
    if skipped > 0 {
        log::warn!("Skipped {skipped} unreadable records for '{}' in explorer mode", target.name);
    }
    items
}

pub(in crate::api::endpoints) async fn get_playlist_for_target(
    cfg_target: Option<&ConfigTarget>,
    app_state: &Arc<AppState>,
    cluster: XtreamCluster,
    accept: Option<&str>,
    explorer: bool,
) -> impl IntoResponse + Send {
    let config = app_state.app_config.config.load();
    let web_ui_path = config.web_ui.as_ref().and_then(|w| w.path.as_ref()).map_or("", String::as_str);
    let resource_url = concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource");
    let encrypt_secret = app_state.get_encrypt_secret();
    if let Some(target) = cfg_target {
        if target.has_output(TargetType::Xtream) {
            let Some(channel_iterator) = iter_raw_xtream_target_playlist(&app_state.app_config, target, cluster).await
            else {
                return empty_json_list_response();
            };
            if explorer {
                let imdb_config = config.metadata_update.as_ref().map(|m| &m.imdb);
                let mut items = collect_xtream_target_explorer_items(
                    channel_iterator,
                    target,
                    cluster,
                    app_state,
                    &encrypt_secret,
                    &resource_url,
                    imdb_config,
                )
                .await;
                merge_target_hidden_explorer_items(
                    &mut items,
                    target,
                    cluster,
                    app_state,
                    &encrypt_secret,
                    &resource_url,
                    imdb_config,
                )
                .await;
                return stream_json_or_bin_response_stream(accept, tokio_stream::iter(items)).into_response();
            }
            let converted_stream = channel_iterator.filter_map(move |entry| match entry {
                Ok(item) if visible_in_target_listing(cluster, &item) => {
                    Some(Ok(rewrite_resource_url(&encrypt_secret, &resource_url, UiPlaylistItem::from(item))))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            });
            return stream_json_or_bin_response_try_stream(accept, converted_stream).into_response();
        } else if target.has_output(TargetType::M3u) {
            let Some(channel_iterator) =
                iter_raw_m3u_target_playlist(&app_state.app_config, target, Some(cluster)).await
            else {
                return empty_json_list_response();
            };
            if explorer {
                let imdb_config = config.metadata_update.as_ref().map(|m| &m.imdb);
                let mut items = collect_explorer_items(
                    channel_iterator,
                    |pli| {
                        if visible_in_target_listing(cluster, &pli) {
                            Some(rewrite_resource_url(
                                &encrypt_secret,
                                &resource_url,
                                apply_raw_item_effective_rating(UiPlaylistItem::from_m3u(pli, true), imdb_config),
                            ))
                        } else {
                            None
                        }
                    },
                    &target.name,
                )
                .await;
                merge_target_hidden_explorer_items(
                    &mut items,
                    target,
                    cluster,
                    app_state,
                    &encrypt_secret,
                    &resource_url,
                    imdb_config,
                )
                .await;
                return stream_json_or_bin_response_stream(accept, tokio_stream::iter(items)).into_response();
            }
            let converted_stream = channel_iterator.filter_map(move |res| match res {
                Ok(pli) if visible_in_target_listing(cluster, &pli) => {
                    Some(Ok(rewrite_resource_url(&encrypt_secret, &resource_url, UiPlaylistItem::from(pli))))
                }
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            });
            return stream_json_or_bin_response_try_stream(accept, converted_stream).into_response();
        } else if target.has_output(TargetType::Subsonic) && app_state.app_config.target_has_music(&target.name) {
            // A music-only target has no playlist items; the explorer
            // shows its music catalog instead of an error. A Subsonic
            // output without a music input is a misconfiguration and
            // falls through to the invalid-arguments answer instead.
            return empty_json_list_response();
        }
    }
    (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid Arguments"}))).into_response()
}

pub(in crate::api::endpoints) fn rewrite_resource_url(
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    item: UiPlaylistItem,
) -> UiPlaylistItem {
    if item.logo.is_empty() {
        return item;
    }
    let mut item = item;
    if item.logo.starts_with('/') {
        return item;
    }
    item.logo = concat_path(resource_url, &seal_web_ui_resource_url(encrypt_secret, &item.logo)).intern();
    item
}

/// Rating source the explorer applies; a disabled or missing `IMDb` config counts as `Provider`.
pub(crate) fn imdb_rating_source(imdb_config: Option<&ImdbConfig>) -> ImdbRatingSource {
    imdb_config.filter(|cfg| cfg.enabled).map_or(ImdbRatingSource::Provider, |cfg| cfg.rating_source)
}

pub(crate) fn apply_raw_item_effective_rating(
    mut item: UiPlaylistItem,
    imdb_config: Option<&ImdbConfig>,
) -> UiPlaylistItem {
    let enabled_config = imdb_config.filter(|cfg| cfg.enabled);
    // A stored effective rating outside the 0-10 scale (written before the range check existed) is dropped and
    // derived again from the provider rating, so the origin below matches the value the explorer shows.
    if item.effective_rating.is_some_and(|value| !is_valid_provider_rating(value)) {
        item.effective_rating = None;
    }
    if item.effective_rating.is_none() {
        // Same tier order as `apply_imdb_ratings`: a qualifying `IMDb` rating, then `TMDB`, then the provider rating.
        let imdb_rating = enabled_config
            .filter(|cfg| {
                cfg.rating_source != ImdbRatingSource::Provider
                    && item.imdb_votes.is_some_and(|votes| votes >= cfg.min_votes)
            })
            .and(item.imdb_rating);
        let tmdb_rating = enabled_config
            .filter(|cfg| cfg.rating_source.uses_tmdb())
            .and(item.tmdb_rating)
            .filter(|&value| is_valid_provider_rating(value));
        if let Some(value) = imdb_rating.or(tmdb_rating) {
            item.effective_rating = Some(value);
        } else if is_valid_provider_rating(item.rating) {
            item.set_provider_rating(Some(item.rating), imdb_rating_source(imdb_config));
        }
    }
    item.rating_origin = shared::model::compute_policy_rating_origin(
        item.effective_rating,
        item.imdb_rating,
        item.imdb_votes,
        item.tmdb_rating,
        enabled_config.map(|cfg| cfg.rating_source),
        enabled_config.map_or(0, |cfg| cfg.min_votes),
    );
    item
}

/// Item as handed to the Web UI: icon wrapped into a proxy link, playback URL routed through the
/// resource route.
///
/// Both rewrites live in one place, so a preview path cannot ship the icon rewrite and forget the
/// other way around: an icon that is not wrapped can name a destination internal to this instance.
fn preview_item(encrypt_secret: &[u8; 16], resource_url: &str, input_id: u16, item: UiPlaylistItem) -> UiPlaylistItem {
    let item = rewrite_resource_url(encrypt_secret, resource_url, item);
    rewrite_stalker_playback_url(encrypt_secret, resource_url, input_id, item)
}

fn rewrite_stalker_playback_url(
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    input_id: u16,
    mut item: UiPlaylistItem,
) -> UiPlaylistItem {
    let locator =
        format!("{STALKER_RESOURCE_SCHEME}{input_id}/{}/{}", item.xtream_cluster.as_stream_type(), item.provider_id);
    item.url = concat_path(resource_url, &seal_web_ui_resource_url(encrypt_secret, &locator)).intern();
    item
}

#[allow(clippy::too_many_lines)]
pub(in crate::api::endpoints) async fn get_playlist_for_input(
    cfg_input: Option<&Arc<ConfigInput>>,
    app_state: &Arc<AppState>,
    cluster: XtreamCluster,
    accept: Option<&str>,
    explorer: bool,
) -> impl IntoResponse + Send {
    if let Some(input) = cfg_input {
        // Icon URLs are wrapped into a proxy link, so the browser never receives a destination that
        // may be internal to this Tuliprox instance.
        let config = app_state.app_config.config.load();
        let web_ui_path = config.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_ref()).map_or("", String::as_str);
        let resource_url = concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource");
        let encrypt_secret = app_state.get_encrypt_secret();
        if input.input_type.is_xtream() {
            let Some(channel_iterator) = iter_raw_xtream_input_playlist(&app_state.app_config, input, cluster).await
            else {
                return empty_json_list_response();
            };
            if explorer {
                let imdb_config = config.metadata_update.as_ref().map(|m| &m.imdb);
                let mut items = collect_explorer_items(
                    channel_iterator,
                    |item| {
                        Some(rewrite_resource_url(
                            &encrypt_secret,
                            &resource_url,
                            apply_raw_item_effective_rating(UiPlaylistItem::from_xtream(item, true), imdb_config),
                        ))
                    },
                    &input.name,
                )
                .await;
                assign_explorer_virtual_ids(&mut items);
                apply_overlay_input(&mut items, input, app_state).await;
                return stream_json_or_bin_response_stream(accept, tokio_stream::iter(items)).into_response();
            }
            let converted_stream = channel_iterator.map(move |entry| {
                entry.map(|item| rewrite_resource_url(&encrypt_secret, &resource_url, UiPlaylistItem::from(item)))
            });
            return stream_json_or_bin_response_try_stream(accept, converted_stream).into_response();
        } else if input.input_type.is_m3u() || input.input_type.is_plugin() {
            let Some(channels) = iter_raw_m3u_input_playlist(&app_state.app_config, input, Some(cluster)).await else {
                return empty_json_list_response();
            };
            if explorer {
                let imdb_config = config.metadata_update.as_ref().map(|m| &m.imdb);
                let mut items = collect_explorer_items(
                    channels,
                    |item| {
                        Some(rewrite_resource_url(
                            &encrypt_secret,
                            &resource_url,
                            apply_raw_item_effective_rating(UiPlaylistItem::from_m3u(item, true), imdb_config),
                        ))
                    },
                    &input.name,
                )
                .await;
                assign_explorer_virtual_ids(&mut items);
                apply_overlay_input(&mut items, input, app_state).await;
                return stream_json_or_bin_response_stream(accept, tokio_stream::iter(items)).into_response();
            }
            let converted_stream = channels.map(move |entry| {
                entry.map(|item| rewrite_resource_url(&encrypt_secret, &resource_url, UiPlaylistItem::from(item)))
            });
            return stream_json_or_bin_response_try_stream(accept, converted_stream).into_response();
        } else if input.input_type.is_stalker() {
            // TODO refactor
            let stalker_cluster = stalker_cluster(cluster);
            let route = match app_state.http_clients.proxy_manager.snapshot().route_for_account(input, None) {
                Ok(route) => route,
                Err(err) => {
                    return (axum::http::StatusCode::BAD_GATEWAY, axum::Json(json!({"error": err.to_string()})))
                        .into_response();
                }
            };
            let fetch = download_stalker_playlist(
                &app_state.app_config,
                route.client(),
                &route.fingerprint,
                input,
                Some(&[stalker_cluster]),
                crate::processing::processor::StalkerRefreshMode::ServerSlice,
                true,
                shared::model::UpdateQualityPolicy::Enforce,
            )
            .await;
            if fetch.groups.is_empty() {
                if fetch.partial {
                    return stalker_refresh_pending_response(accept);
                }
                if fetch.errors.is_empty() {
                    return json_or_bin_response(accept, &Vec::<UiPlaylistItem>::new()).into_response();
                }
                let error_strings: Vec<String> = fetch.errors.iter().map(ToString::to_string).collect();
                return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": error_strings.join(", ")})))
                    .into_response();
            }
            let mut channels: Vec<UiPlaylistItem> = fetch
                .groups
                .iter()
                .flat_map(|group| group.channels.iter())
                .map(|item| preview_item(&encrypt_secret, &resource_url, input.id, UiPlaylistItem::from(item)))
                .collect();
            interner_gc();
            release_free_heap();
            if explorer {
                apply_overlay_input(&mut channels, input, app_state).await;
            }
            return json_or_bin_response(accept, &channels).into_response();
        }
    }
    (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid Arguments"}))).into_response()
}

pub(in crate::api::endpoints) async fn get_playlist_for_custom_provider(
    client: &reqwest::Client,
    cfg_input: Option<&Arc<ConfigInput>>,
    app_state: &Arc<AppState>,
    cluster: XtreamCluster,
    accept: Option<&str>,
) -> impl IntoResponse + Send {
    let cfg = app_state.app_config.config.load();
    match cfg_input {
        Some(input) => {
            let (result, errors, partial) = match input.persistence_with_plugins(&app_state.plugins) {
                InputPersistence::M3u => {
                    let (playlist, errors) = m3u::download_m3u_playlist_with_clients(
                        &app_state.app_config,
                        client,
                        Some(&app_state.http_clients),
                        &cfg,
                        input,
                    )
                    .await;
                    (playlist, errors, false)
                }
                InputPersistence::Xtream => {
                    let fetch = xtream::download_xtream_playlist_direct_with_clients(
                        &app_state.app_config,
                        client,
                        Some(&app_state.http_clients),
                        &app_state.event_manager,
                        input,
                        Some(&[cluster]),
                    )
                    .await;
                    (fetch.groups, fetch.errors, fetch.partial)
                }
                InputPersistence::Library => {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({ "error": "Library inputs are not supported on this endpoint"})),
                    )
                        .into_response();
                }
                InputPersistence::MediaServer => {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({ "error": "Media-server inputs are not supported on this endpoint yet"})),
                    )
                        .into_response();
                }
                InputPersistence::Stalker => {
                    let stalker_cluster = stalker_cluster(cluster);
                    let route = match app_state.http_clients.proxy_manager.snapshot().route_for_account(input, None) {
                        Ok(route) => route,
                        Err(err) => {
                            return (
                                axum::http::StatusCode::BAD_GATEWAY,
                                axum::Json(json!({"error": err.to_string()})),
                            )
                                .into_response();
                        }
                    };
                    // A live preview materializes the requested active cluster; provider-side
                    // persistence remains an implementation detail of the named fetch result.
                    let fetch = download_stalker_playlist(
                        &app_state.app_config,
                        route.client(),
                        &route.fingerprint,
                        input,
                        Some(&[stalker_cluster]),
                        crate::processing::processor::StalkerRefreshMode::ServerSlice,
                        true,
                        shared::model::UpdateQualityPolicy::Enforce,
                    )
                    .await;
                    (fetch.groups, fetch.errors, fetch.partial)
                }
            };
            if result.is_empty() {
                if partial {
                    return stalker_refresh_pending_response(accept);
                }
                if errors.is_empty() {
                    return json_or_bin_response(accept, &Vec::<UiPlaylistItem>::new()).into_response();
                }
                let error_strings: Vec<String> = errors.iter().map(ToString::to_string).collect();
                (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": error_strings.join(", ")})))
                    .into_response()
            } else {
                // Stream the UI conversion lazily (like the target/input endpoints) instead of
                // collecting the whole playlist into a second Vec and serializing it all at once.
                let web_ui_path =
                    cfg.web_ui.as_ref().and_then(|web_ui| web_ui.path.as_ref()).map_or("", String::as_str);
                let resource_url = concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource");
                let encrypt_secret = app_state.get_encrypt_secret();
                let input_id = input.id;
                let imdb_config = cfg.metadata_update.as_ref().map(|m| m.imdb.clone());
                let converted_stream =
                    tokio_stream::iter(result.into_iter().flat_map(|g| g.channels).map(move |pli| {
                        let item = apply_raw_item_effective_rating(UiPlaylistItem::from(&pli), imdb_config.as_ref());
                        preview_item(&encrypt_secret, &resource_url, input_id, item)
                    }));
                stream_json_or_bin_response_stream(accept, converted_stream).into_response()
            }
        }
        None => {
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid Arguments"}))).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{preview_item, rewrite_resource_url, stalker_refresh_pending_response};
    use shared::{
        model::{PlaylistItemType, UiPlaylistItem, XtreamCluster},
        utils::{open_web_ui_resource_url, seal_web_ui_resource_url, Internable},
    };
    use std::sync::Arc;

    fn sample_item(logo: &str) -> UiPlaylistItem {
        UiPlaylistItem {
            virtual_id: 1,
            provider_id: "provider".intern(),
            name: "name".intern(),
            title: "title".intern(),
            group: "group".intern(),
            logo: logo.intern(),
            url: "file:///tmp/video.mkv".intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            category_id: 0,
            rating: 0.0,
            input_name: "test".intern(),
            input_stream_id: "".intern(),
            epg_channel_id: None,
            explorer_meta: None,
            ..Default::default()
        }
    }

    #[test]
    fn pending_stalker_preview_keeps_array_contract_and_marks_progress() {
        let response = stalker_refresh_pending_response(None);
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            response.headers().get("x-tuliprox-refresh-state").and_then(|value| value.to_str().ok()),
            Some("in-progress")
        );
    }

    #[test]
    fn rewrite_resource_url_keeps_internal_api_paths() {
        let secret = [7u8; 16];
        let item = sample_item("/api/v1/library/thumbnail/test-uuid");

        let rewritten = rewrite_resource_url(&secret, "/api/v1/playlist/resource", item);

        assert_eq!(rewritten.logo.as_ref(), "/api/v1/library/thumbnail/test-uuid");
    }

    #[test]
    fn rewrite_resource_url_returns_unchanged_for_empty_logo() {
        let secret = [7u8; 16];
        let item = sample_item("");

        let rewritten = rewrite_resource_url(&secret, "/api/v1/playlist/resource", item);

        assert_eq!(rewritten.logo.as_ref(), "");
    }

    #[test]
    fn rewrite_resource_url_wraps_external_urls() {
        let secret = [7u8; 16];
        let item = sample_item("https://example.com/poster.jpg");

        let rewritten = rewrite_resource_url(&secret, "/api/v1/playlist/resource", item);
        let expected_suffix = seal_web_ui_resource_url(&secret, "https://example.com/poster.jpg");

        assert_eq!(rewritten.logo.as_ref(), format!("/api/v1/playlist/resource/{expected_suffix}"));
    }

    #[test]
    fn preview_item_wraps_icon_and_routes_playback() {
        let secret = [7u8; 16];
        let item = sample_item("http://192.168.1.20/logo.png");

        let previewed = preview_item(&secret, "/api/v1/playlist/resource", 5, item);

        assert!(previewed.logo.starts_with("/api/v1/playlist/resource/"), "{}", previewed.logo);
        assert!(!previewed.logo.contains("192.168.1.20"), "{}", previewed.logo);
        let playback = previewed.url.trim_start_matches("/api/v1/playlist/resource/");
        assert_ne!(playback, previewed.url.as_ref(), "playback URL must be wrapped too");
        assert_eq!(
            open_web_ui_resource_url(&secret, playback).expect("decodable playback link"),
            "stalker://5/live/provider"
        );
    }

    #[test]
    fn rewrite_resource_url_hides_private_destinations_from_the_client() {
        let secret = [7u8; 16];
        let item = sample_item("http://192.168.1.20/logo.png");

        let rewritten = rewrite_resource_url(&secret, "/api/v1/playlist/resource", item);

        assert!(rewritten.logo.starts_with("/api/v1/playlist/resource/"), "{}", rewritten.logo);
        assert!(!rewritten.logo.contains("192.168.1.20"), "{}", rewritten.logo);
    }

    #[tokio::test]
    async fn test_b4_collect_explorer_items_skips_unreadable_records() {
        use crate::repository::LockedReceiverStream;
        use shared::error::TuliproxError;

        let (tx, rx) = tokio::sync::mpsc::channel(10);
        let _ = tx.send(Ok(sample_item("http://example.com/logo1.png"))).await;
        let _ = tx.send(Err(TuliproxError::RepositoryStorage("Corrupt record".to_string()))).await;
        let _ = tx.send(Ok(sample_item("http://example.com/logo2.png"))).await;
        drop(tx);

        let stream = LockedReceiverStream::new_empty(rx);
        let collected = super::collect_explorer_items(stream, Some, "test_source").await;
        assert_eq!(collected.len(), 2, "corrupt record must be skipped");
        assert_eq!(collected[0].logo.as_ref(), "http://example.com/logo1.png");
        assert_eq!(collected[1].logo.as_ref(), "http://example.com/logo2.png");
    }

    #[test]
    fn test_assign_explorer_virtual_ids_allocates_unique_nonzero_ids() {
        let mut item1 = sample_item("http://example.com/logo1.png");
        item1.virtual_id = 0;
        let mut item2 = sample_item("http://example.com/logo2.png");
        item2.virtual_id = 0;

        let mut items = vec![item1, item2];
        super::assign_explorer_virtual_ids(&mut items);

        assert_ne!(items[0].virtual_id, 0);
        assert_ne!(items[1].virtual_id, 0);
        assert_ne!(items[0].virtual_id, items[1].virtual_id);
    }

    #[test]
    fn test_assign_explorer_virtual_ids_preserves_existing_and_starts_above_max() {
        let mut item1 = sample_item("http://example.com/logo1.png");
        item1.virtual_id = 10;
        let mut item2 = sample_item("http://example.com/logo2.png");
        item2.virtual_id = 0;
        let mut item3 = sample_item("http://example.com/logo3.png");
        item3.virtual_id = 25;
        let mut item4 = sample_item("http://example.com/logo4.png");
        item4.virtual_id = 0;

        let mut items = vec![item1, item2, item3, item4];
        super::assign_explorer_virtual_ids(&mut items);

        assert_eq!(items[0].virtual_id, 10);
        assert_eq!(items[1].virtual_id, 26);
        assert_eq!(items[2].virtual_id, 25);
        assert_eq!(items[3].virtual_id, 27);
    }

    #[test]
    fn test_assign_explorer_virtual_ids_reassigns_duplicate_nonzero_ids() {
        // A published row and a restored hidden row can carry the same
        // raw virtual id; the later row must not share the selection id.
        let mut published = sample_item("http://example.com/published.png");
        published.virtual_id = 100;
        let mut hidden = sample_item("http://example.com/hidden.png");
        hidden.virtual_id = 100;

        let mut items = vec![published, hidden];
        super::assign_explorer_virtual_ids(&mut items);

        assert_eq!(items[0].virtual_id, 100, "published row keeps its id");
        assert_eq!(items[1].virtual_id, 101, "duplicate hidden row gets a fresh id");
    }

    #[tokio::test]
    async fn test_get_playlist_for_input_routes_plugin_input_as_m3u() {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ConfigInput},
        };
        use axum::response::IntoResponse;
        use shared::model::InputType;
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        let app_state = create_test_app_state(config);

        let input = Arc::new(ConfigInput {
            name: Arc::from("youtube-plugin-input"),
            input_type: InputType::Plugin,
            plugin: Some(Arc::from("youtube-input")),
            url: "http://localhost/playlist.m3u".to_string(),
            enabled: true,
            ..ConfigInput::default()
        });

        let response = super::get_playlist_for_input(Some(&input), &app_state, XtreamCluster::Live, None, false)
            .await
            .into_response();

        assert_eq!(response.status(), axum::http::StatusCode::OK);

        let explorer_response =
            super::get_playlist_for_input(Some(&input), &app_state, XtreamCluster::Live, None, true)
                .await
                .into_response();

        assert_eq!(explorer_response.status(), axum::http::StatusCode::OK);
    }

    #[test]
    fn raw_item_effective_rating_without_imdb_sets_provider_rating() {
        let mut item = sample_item("");
        item.rating = 7.5;
        assert_eq!(item.effective_rating, None);

        let item = super::apply_raw_item_effective_rating(item, None);
        assert_eq!(item.effective_rating, Some(7.5));
        assert_eq!(item.rating_origin, Some(shared::model::UiRatingOrigin::Provider));
    }

    #[test]
    fn raw_item_effective_rating_with_imdb_disabled_sets_provider_rating() {
        let mut item = sample_item("");
        item.rating = 8.0;
        let imdb_config =
            super::ImdbConfig { enabled: false, rating_source: super::ImdbRatingSource::Imdb, ..Default::default() };

        let item = super::apply_raw_item_effective_rating(item, Some(&imdb_config));
        assert_eq!(item.effective_rating, Some(8.0));
        assert_eq!(item.rating_origin, Some(shared::model::UiRatingOrigin::Provider));
    }

    #[test]
    fn raw_item_effective_rating_with_imdb_fallback_sets_provider_rating() {
        let mut item = sample_item("");
        item.rating = 6.5;
        let imdb_config = super::ImdbConfig {
            enabled: true,
            rating_source: super::ImdbRatingSource::ImdbThenProvider,
            ..Default::default()
        };

        let item = super::apply_raw_item_effective_rating(item, Some(&imdb_config));
        assert_eq!(item.effective_rating, Some(6.5));
        assert_eq!(item.rating_origin, Some(shared::model::UiRatingOrigin::Provider));
    }

    #[test]
    fn raw_item_effective_rating_with_strict_imdb_leaves_unrated() {
        let mut item = sample_item("");
        item.rating = 7.5;
        let imdb_config =
            super::ImdbConfig { enabled: true, rating_source: super::ImdbRatingSource::Imdb, ..Default::default() };

        let item = super::apply_raw_item_effective_rating(item, Some(&imdb_config));
        assert_eq!(item.effective_rating, None);
        assert_eq!(item.rating_origin, None);
    }

    #[test]
    fn raw_item_effective_rating_preserves_existing_effective_rating() {
        let mut item = sample_item("");
        item.rating = 6.0;
        item.set_provider_rating(Some(9.0), super::ImdbRatingSource::Provider);
        assert_eq!(item.effective_rating, Some(9.0));

        let item = super::apply_raw_item_effective_rating(item, None);
        assert_eq!(item.effective_rating, Some(9.0));
    }

    #[test]
    fn raw_item_effective_rating_origin_policy_not_value_equality() {
        let mut item = sample_item("");
        item.rating = 7.0;
        item.effective_rating = Some(7.0);
        item.imdb_rating = Some(7.0);
        item.imdb_votes = Some(50);
        item.rating_origin = Some(shared::model::UiRatingOrigin::Imdb);

        let imdb_config = super::ImdbConfig {
            enabled: true,
            rating_source: super::ImdbRatingSource::ImdbThenProvider,
            min_votes: 100,
            ..Default::default()
        };

        let item = super::apply_raw_item_effective_rating(item, Some(&imdb_config));
        assert_eq!(item.effective_rating, Some(7.0));
        assert_eq!(item.rating_origin, Some(shared::model::UiRatingOrigin::Provider));

        let mut item2 = sample_item("");
        item2.rating = 8.0;
        item2.effective_rating = Some(8.0);
        item2.imdb_rating = Some(8.0);
        item2.imdb_votes = Some(500);
        item2.rating_origin = Some(shared::model::UiRatingOrigin::Imdb);

        let imdb_config_provider =
            super::ImdbConfig { enabled: true, rating_source: super::ImdbRatingSource::Provider, ..Default::default() };

        let item2 = super::apply_raw_item_effective_rating(item2, Some(&imdb_config_provider));
        assert_eq!(item2.rating_origin, Some(shared::model::UiRatingOrigin::Provider));
    }

    #[test]
    fn raw_item_effective_rating_ignores_zero_or_negative_provider_rating() {
        let mut zero_item = sample_item("");
        zero_item.rating = 0.0;
        let zero_item = super::apply_raw_item_effective_rating(zero_item, None);
        assert_eq!(zero_item.effective_rating, None);

        let mut neg_item = sample_item("");
        neg_item.rating = -1.0;
        let neg_item = super::apply_raw_item_effective_rating(neg_item, None);
        assert_eq!(neg_item.effective_rating, None);
    }

    #[test]
    fn raw_item_effective_rating_ignores_provider_rating_outside_zero_to_ten() {
        let mut over_item = sample_item("");
        over_item.rating = 10.5;
        let over_item = super::apply_raw_item_effective_rating(over_item, None);
        assert_eq!(over_item.effective_rating, None);

        let mut max_item = sample_item("");
        max_item.rating = 10.0;
        let max_item = super::apply_raw_item_effective_rating(max_item, None);
        assert_eq!(max_item.effective_rating, Some(10.0));
        let mut stale_item = sample_item("");
        stale_item.rating = 7.0;
        stale_item.effective_rating = Some(85.0);
        let stale_item = super::apply_raw_item_effective_rating(stale_item, None);
        assert_eq!(stale_item.effective_rating, Some(7.0));
    }

    #[test]
    fn raw_item_effective_rating_with_tmdb_fallback_uses_tmdb_before_provider() {
        let imdb_config = super::ImdbConfig {
            enabled: true,
            rating_source: super::ImdbRatingSource::ImdbThenTmdbThenProvider,
            ..Default::default()
        };

        let mut with_tmdb = sample_item("");
        with_tmdb.rating = 5.5;
        with_tmdb.tmdb_rating = Some(7.4);
        let with_tmdb = super::apply_raw_item_effective_rating(with_tmdb, Some(&imdb_config));
        assert_eq!(with_tmdb.effective_rating, Some(7.4));
        assert_eq!(with_tmdb.rating_origin, Some(shared::model::UiRatingOrigin::Tmdb));

        let mut without_tmdb = sample_item("");
        without_tmdb.rating = 5.5;
        without_tmdb.tmdb_rating = None;
        let without_tmdb = super::apply_raw_item_effective_rating(without_tmdb, Some(&imdb_config));
        assert_eq!(without_tmdb.effective_rating, Some(5.5));
        assert_eq!(without_tmdb.rating_origin, Some(shared::model::UiRatingOrigin::Provider));

        // A qualifying IMDb rating ranks above TMDB and fills a missing effective rating.
        let mut imdb_qualifies = sample_item("");
        imdb_qualifies.rating = 5.5;
        imdb_qualifies.imdb_rating = Some(8.0);
        imdb_qualifies.imdb_votes = Some(imdb_config.min_votes);
        imdb_qualifies.tmdb_rating = Some(7.4);
        let imdb_qualifies = super::apply_raw_item_effective_rating(imdb_qualifies, Some(&imdb_config));
        assert_eq!(imdb_qualifies.effective_rating, Some(8.0));
        assert_eq!(imdb_qualifies.rating_origin, Some(shared::model::UiRatingOrigin::Imdb));

        // Without a TMDB rating source the stored TMDB value is ignored.
        let provider_config = super::ImdbConfig {
            enabled: true,
            rating_source: super::ImdbRatingSource::ImdbThenProvider,
            ..Default::default()
        };
        let mut other_source = sample_item("");
        other_source.rating = 5.5;
        other_source.tmdb_rating = Some(7.4);
        let other_source = super::apply_raw_item_effective_rating(other_source, Some(&provider_config));
        assert_eq!(other_source.effective_rating, Some(5.5));
        assert_eq!(other_source.rating_origin, Some(shared::model::UiRatingOrigin::Provider));
    }

    #[tokio::test]
    async fn playlist_for_music_only_target_answers_an_empty_list() {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig},
        };
        use axum::response::IntoResponse;
        use shared::model::InputType;
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 9,
            enabled: true,
            name: "music-only".to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![tuliprox_core::model::TargetOutput::Subsonic(
                tuliprox_core::model::SubsonicTargetOutput::default(),
            )],
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("music-lib"),
                input_type: InputType::MusicLibrary,
                enabled: true,
                ..ConfigInput::default()
            })],
            sources: vec![ConfigSource { inputs: vec![Arc::from("music-lib")], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        }));

        let response = super::get_playlist_for_target(Some(&target), &app_state, XtreamCluster::Live, None, true)
            .await
            .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.expect("body reads");
        assert_eq!(bytes.as_ref(), b"[]");
    }

    #[tokio::test]
    async fn playlist_for_subsonic_target_without_music_input_is_bad_request() {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig},
        };
        use axum::response::IntoResponse;
        use shared::model::InputType;
        use std::sync::Arc;

        let dir = tempfile::TempDir::new().unwrap();
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 9,
            enabled: true,
            name: "misconfigured-music".to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![tuliprox_core::model::TargetOutput::Subsonic(
                tuliprox_core::model::SubsonicTargetOutput::default(),
            )],
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        // The Subsonic output is fed only by a plain M3U input: no
        // music input reaches the target, so the empty-list shortcut
        // must not mask the misconfiguration.
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("plain-m3u"),
                input_type: InputType::M3u,
                enabled: true,
                ..ConfigInput::default()
            })],
            sources: vec![ConfigSource { inputs: vec![Arc::from("plain-m3u")], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        }));

        let response = super::get_playlist_for_target(Some(&target), &app_state, XtreamCluster::Live, None, true)
            .await
            .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    }

    async fn setup_hidden_target_explorer_fixture(
    ) -> (tempfile::TempDir, Arc<crate::api::model::AppState>, Arc<crate::model::ConfigTarget>) {
        use crate::{
            api::model::create_test_app_state,
            model::{Config, ConfigInput, ConfigSource, ConfigTarget, SourcesConfig, XtreamTargetOutput},
            repository::{get_input_storage_path, xtream_get_file_path, xtream_get_storage_path, BPlusTree},
        };
        use shared::model::{ConfigPaths, InputType, PlaylistItemType, VirtualId, XtreamPlaylistItem};

        let dir = tempfile::TempDir::new().unwrap();
        let config_dir = dir.path().join("config");
        let storage_dir = dir.path().join("storage");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().to_string(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        app_state.app_config.paths.store(Arc::new(ConfigPaths {
            home_path: String::new(),
            config_path: config_dir.to_string_lossy().into_owned(),
            storage_path: storage_dir.to_string_lossy().into_owned(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        }));
        let target = Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 11,
            enabled: true,
            name: "main-target".to_string(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![tuliprox_core::model::TargetOutput::Xtream(XtreamTargetOutput::default())],
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        });
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("src-xt"),
                input_type: InputType::Xtream,
                enabled: true,
                ..ConfigInput::default()
            })],
            sources: vec![ConfigSource { inputs: vec![Arc::from("src-xt")], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        }));

        let input_storage =
            get_input_storage_path(&"src-xt".intern(), storage_dir.to_str().unwrap()).await.expect("input storage");
        std::fs::create_dir_all(&input_storage).expect("input dir");
        let make_xt = |vid: u32, pid: u32, title: &str| XtreamPlaylistItem {
            virtual_id: VirtualId::new(vid),
            provider_id: pid,
            name: title.intern(),
            logo: "".intern(),
            logo_small: "".intern(),
            group: "News".intern(),
            title: title.intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: format!("http://provider.example/live/{pid}.ts").intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Live,
            additional_properties: None,
            item_type: PlaylistItemType::Live,
            category_id: 1,
            input_name: "src-xt".intern(),
            channel_no: 0,
            source_ordinal: 0,
            input_stream_id: pid.to_string().intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        };
        let mut input_tree = BPlusTree::<u32, XtreamPlaylistItem>::new();
        input_tree.insert(42, make_xt(42, 42, "Hidden Channel"));
        input_tree.insert(43, make_xt(43, 43, "Visible Channel"));
        input_tree.store(&xtream_get_file_path(&input_storage, XtreamCluster::Live)).expect("input db");

        let cfg = app_state.app_config.config.load_full();
        let target_storage = xtream_get_storage_path(&cfg, "main-target").expect("target storage");
        std::fs::create_dir_all(&target_storage).expect("target dir");
        let mut target_tree = BPlusTree::<u32, XtreamPlaylistItem>::new();
        target_tree.insert(43, make_xt(100, 43, "Visible Channel"));
        target_tree.store(&xtream_get_file_path(&target_storage, XtreamCluster::Live)).expect("target db");
        (dir, app_state, target)
    }

    #[tokio::test]
    async fn target_explorer_includes_hidden_target_items_and_allows_unhide() {
        use crate::repository::{OverridePatchItem, OverrideRevision, OverrideScope};
        use axum::response::IntoResponse;
        use shared::model::{ItemOverridePatch, OverrideFieldOp, OverrideItemKind};

        let (_dir, app_state, target) = setup_hidden_target_explorer_fixture().await;

        // Hide channel 42 in the target override file.
        let hide_patch = OverridePatchItem {
            input: Some("src-xt".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(true)), ..Default::default() },
            hint: String::new(),
        };
        let rev = app_state
            .override_repository()
            .apply_patches(
                &OverrideScope::Target("main-target".to_string()),
                &OverrideRevision::empty(),
                vec![hide_patch],
            )
            .await
            .expect("apply hide");

        // explorer=true must include both Visible Channel and Hidden Channel with its override_id.
        let response = super::get_playlist_for_target(Some(&target), &app_state, XtreamCluster::Live, None, true)
            .await
            .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1_000_000).await.expect("body reads");
        let items: Vec<UiPlaylistItem> = serde_json::from_slice(&bytes).expect("json items");
        assert_eq!(items.len(), 2, "target explorer must include hidden target item");
        let hidden_row = items
            .iter()
            .find(|it| it.explorer_meta.as_ref().and_then(|m| m.override_id.as_deref()) == Some("42"))
            .expect("hidden item present with override_id 42");
        assert_ne!(hidden_row.virtual_id, 0);
        assert_ne!(hidden_row.virtual_id, 100);
        assert!(hidden_row.override_state().is_some_and(|s| s.edited));

        // Unhide channel 42 in target scope and verify explorer=true keeps it present.
        let unhide_patch = OverridePatchItem {
            input: Some("src-xt".to_string()),
            kind: OverrideItemKind::Live,
            id: "42".to_string(),
            patch: ItemOverridePatch { hidden: Some(OverrideFieldOp::Set(false)), ..Default::default() },
            hint: String::new(),
        };
        app_state
            .override_repository()
            .apply_patches(&OverrideScope::Target("main-target".to_string()), &rev, vec![unhide_patch])
            .await
            .expect("apply unhide");

        let response2 = super::get_playlist_for_target(Some(&target), &app_state, XtreamCluster::Live, None, true)
            .await
            .into_response();
        assert_eq!(response2.status(), axum::http::StatusCode::OK);
        let bytes2 = axum::body::to_bytes(response2.into_body(), 1_000_000).await.expect("body reads");
        let items2: Vec<UiPlaylistItem> = serde_json::from_slice(&bytes2).expect("json items");
        // Without rebuild, item 42 is neither in target DB nor effectively hidden, so target DB stays 1 item
        // (until rebuild restores it), OR it was hidden only while effective_hidden was true.
        assert_eq!(items2.len(), 1);
    }
}
