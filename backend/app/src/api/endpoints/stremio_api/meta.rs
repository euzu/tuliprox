//! Meta resource for live channels, movies and series.
//!
//! Series episodes are loaded lazily on non-`HEAD` Xtream requests through
//! the shared series load path; `HEAD` never contacts a provider.

use super::{
    auth, authorize_stremio, catalog, empty_ok_response, empty_response, format_item_id, json_response, parse_item_id,
    strip_json_suffix, StremioContext, StremioType,
};
use crate::{
    api::{endpoints::xtream_api::load_stream_info_from_provider, model::AppState},
    auth::Fingerprint,
};
use auth::{load_record, load_visible_record, StremioAccess, StremioRecord};
use axum::{
    extract::{Path, State},
    http::{Method, StatusCode},
    response::Response,
};
use catalog::{backdrop_url, current_epg_descriptions, genre_list, meta_preview, poster_url, rating_text};
use serde_json::{json, Value};
use shared::model::{StreamProperties, TargetType, XtreamCluster};
use std::sync::Arc;

fn non_empty(value: &str) -> Option<&str> { (!value.trim().is_empty()).then_some(value) }

fn split_people(text: &str) -> Vec<String> {
    text.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect()
}

fn series_needs_load(record: &StremioRecord) -> bool {
    !matches!(
        record.view().properties(),
        Some(StreamProperties::Series(series))
            if series.details.as_ref().is_some_and(|details| details.episodes.is_some())
    )
}

/// Loads missing series episodes through the shared coordinator and returns
/// the reloaded, still visible record.
pub async fn maybe_load_series_details(
    app_state: &AppState,
    ctx: &StremioContext,
    record: &StremioRecord,
) -> Result<StremioRecord, StatusCode> {
    let target_name = ctx.target.name.as_str();
    let series_id = record.virtual_id();
    if !series_needs_load(record) {
        app_state.series_loads.clear_entry(target_name, series_id);
        return Ok(record.clone());
    }
    if matches!(record, StremioRecord::M3u(_)) {
        return Ok(record.clone());
    }
    let current_epoch = app_state.playlists.item_index_epoch(target_name);
    if app_state.series_loads.is_failed(target_name, series_id, current_epoch) {
        return Ok(record.clone());
    }
    let guard = app_state.series_loads.guard_for(target_name, series_id);
    let _flight = guard.lock().await;
    let epoch_before = app_state.playlists.item_index_epoch(target_name);
    if app_state.series_loads.is_failed(target_name, series_id, epoch_before) {
        return Ok(record.clone());
    }
    let access = StremioAccess::new(app_state, ctx, XtreamCluster::Series).await;
    let current = match load_record(app_state, ctx, series_id, XtreamCluster::Series).await {
        Some(loaded) if loaded.view().visible(&access, StremioType::Series) => loaded,
        Some(_) => return Err(StatusCode::NOT_FOUND),
        None => return Ok(record.clone()),
    };
    if !series_needs_load(&current) {
        app_state.series_loads.clear_entry(target_name, series_id);
        return Ok(current);
    }
    let mut pli = current.to_xtream_item();
    pli.clear_series_details();
    let _ = load_stream_info_from_provider(app_state, &ctx.user, &ctx.target, &pli, XtreamCluster::Series, "").await;
    let access = StremioAccess::new(app_state, ctx, XtreamCluster::Series).await;
    match load_record(app_state, ctx, series_id, XtreamCluster::Series).await {
        Some(loaded) if loaded.view().visible(&access, StremioType::Series) => {
            if series_needs_load(&loaded) {
                if app_state.playlists.item_index_epoch(target_name) == epoch_before {
                    app_state.series_loads.record_failure(target_name, series_id, epoch_before);
                }
            } else {
                app_state.series_loads.clear_entry(target_name, series_id);
            }
            Ok(loaded)
        }
        Some(_) => Err(StatusCode::NOT_FOUND),
        None => {
            if app_state.playlists.item_index_epoch(target_name) == epoch_before {
                app_state.series_loads.record_failure(target_name, series_id, epoch_before);
            }
            Ok(current)
        }
    }
}

fn movie_meta(app_state: &AppState, ctx: &StremioContext, record: &StremioRecord) -> Value {
    let view = record.view();
    let mut meta = json!({
        "id": format_item_id(StremioType::Movie, view.virtual_id(), None),
        "type": "movie",
        "name": view.title(),
    });
    if let Some(poster) = poster_url(app_state, ctx, view, StremioType::Movie) {
        meta["poster"] = json!(poster);
    }
    if let Some(background) = backdrop_url(app_state, ctx, view, StremioType::Movie) {
        meta["background"] = json!(background);
    }
    if let Some(StreamProperties::Video(video)) = view.properties() {
        if let Some(details) = &video.details {
            let plot = details
                .plot
                .as_deref()
                .and_then(non_empty)
                .or_else(|| details.description.as_deref().and_then(non_empty));
            if let Some(plot) = plot {
                meta["description"] = json!(plot);
            }
            let runtime = details
                .duration
                .as_deref()
                .and_then(non_empty)
                .or_else(|| details.runtime.as_deref().and_then(non_empty));
            if let Some(runtime) = runtime {
                meta["runtime"] = json!(runtime);
            }
            if let Some(director) = details.director.as_deref().and_then(non_empty) {
                let people = split_people(director);
                if !people.is_empty() {
                    meta["director"] = json!(people);
                }
            }
            let cast =
                details.cast.as_deref().and_then(non_empty).or_else(|| details.actors.as_deref().and_then(non_empty));
            if let Some(cast) = cast {
                let people = split_people(cast);
                if !people.is_empty() {
                    meta["cast"] = json!(people);
                }
            }
        }
    }
    if let Some(year) = crate::api::endpoints::me_catalog_api::catalog_year(view.properties()) {
        meta["releaseInfo"] = json!(year.to_string());
    }
    let genres = genre_list(view.properties());
    if !genres.is_empty() {
        meta["genres"] = json!(genres);
    }
    if let Some(rating) = rating_text(app_state, view.properties()) {
        meta["imdbRating"] = json!(rating);
    }
    meta
}

fn series_meta(app_state: &AppState, ctx: &StremioContext, record: &StremioRecord) -> Value {
    let view = record.view();
    let mut meta = json!({
        "id": format_item_id(StremioType::Series, view.virtual_id(), None),
        "type": "series",
        "name": view.title(),
    });
    if let Some(poster) = poster_url(app_state, ctx, view, StremioType::Series) {
        meta["poster"] = json!(poster);
    }
    if let Some(background) = backdrop_url(app_state, ctx, view, StremioType::Series) {
        meta["background"] = json!(background);
    }
    let mut videos: Vec<Value> = Vec::new();
    if let Some(StreamProperties::Series(series)) = view.properties() {
        if let Some(plot) = series.plot.as_deref().and_then(non_empty) {
            meta["description"] = json!(plot);
        }
        if let Some(year) = crate::api::endpoints::me_catalog_api::catalog_year(view.properties()) {
            meta["releaseInfo"] = json!(year.to_string());
        }
        if let Some(runtime) = series.episode_run_time.as_deref().and_then(non_empty) {
            meta["runtime"] = json!(runtime);
        }
        let directors = split_people(&series.director);
        if !directors.is_empty() {
            meta["director"] = json!(directors);
        }
        let cast = split_people(&series.cast);
        if !cast.is_empty() {
            meta["cast"] = json!(cast);
        }
        if ctx.source_view == TargetType::Xtream {
            if let Some(episodes) = series.details.as_ref().and_then(|details| details.episodes.as_ref()) {
                let mut sorted: Vec<_> = episodes.iter().collect();
                sorted.sort_by_key(|episode| (episode.season, episode.episode_num));
                for episode in sorted {
                    let mut video = json!({
                        "id": format_item_id(StremioType::Series, view.virtual_id(), Some(episode.id)),
                        "title": episode.title.as_ref(),
                        "season": episode.season,
                        "episode": episode.episode_num,
                    });
                    let thumbnail = raw_thumbnail(&episode.movie_image);
                    if let Some(thumbnail) = thumbnail {
                        video["thumbnail"] = json!(thumbnail);
                    }
                    if let Some(overview) = episode.plot.as_deref().and_then(non_empty) {
                        video["overview"] = json!(overview);
                    }
                    if let Some(released) = episode_release(episode) {
                        video["released"] = json!(released);
                    }
                    videos.push(video);
                }
            }
        }
    }
    if videos.is_empty() && ctx.source_view == TargetType::M3u {
        videos.push(json!({
            "id": format_item_id(StremioType::Series, view.virtual_id(), None),
            "title": view.title(),
            "season": 1,
            "episode": 1,
        }));
    }
    let genres = genre_list(view.properties());
    if !genres.is_empty() {
        meta["genres"] = json!(genres);
    }
    if let Some(rating) = rating_text(app_state, view.properties()) {
        meta["imdbRating"] = json!(rating);
    }
    meta["videos"] = json!(videos);
    meta
}

fn raw_thumbnail(value: &str) -> Option<String> {
    let value = value.trim();
    (value.starts_with("http://") || value.starts_with("https://")).then(|| value.to_string())
}

fn episode_release(episode: &shared::model::SeriesStreamDetailEpisodeProperties) -> Option<String> {
    let raw = episode.release_date.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.to_rfc3339());
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let datetime = date.and_hms_opt(0, 0, 0)?;
        return Some(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(datetime, chrono::Utc).to_rfc3339());
    }
    // Stored dates can carry a full timestamp without a zone.
    if let Ok(datetime) = chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S") {
        return Some(chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(datetime, chrono::Utc).to_rfc3339());
    }
    None
}

/// The meta resource.
pub async fn meta(
    State(app_state): State<Arc<AppState>>,
    Path((token, target_name, stremio_type, id_json)): Path<(String, String, String, String)>,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let ctx = match authorize_stremio(&app_state, &fingerprint, &token, &target_name).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let Some(kind) = StremioType::parse(&stremio_type) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let Some(item_id) = strip_json_suffix(&id_json) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let parsed = match parse_item_id(kind, item_id) {
        Ok(parsed) => parsed,
        Err(status) => return empty_response(status),
    };
    if parsed.episode_id.is_some() {
        return empty_response(StatusCode::BAD_REQUEST);
    }
    let Some(record) = load_visible_record(&app_state, &ctx, parsed.virtual_id, kind).await else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    if method == Method::HEAD {
        return empty_ok_response();
    }
    let meta = match kind {
        StremioType::Tv => {
            let records = vec![record.clone()];
            let descriptions = current_epg_descriptions(&app_state, &ctx, &records).await;
            let description = record
                .view()
                .epg_channel_id()
                .map(str::trim)
                .and_then(|epg_id| descriptions.get(epg_id))
                .map(String::as_str);
            meta_preview(&app_state, &ctx, record.view(), kind, description)
        }
        StremioType::Movie => movie_meta(&app_state, &ctx, &record),
        StremioType::Series => {
            let record = if ctx.source_view == TargetType::Xtream {
                match maybe_load_series_details(&app_state, &ctx, &record).await {
                    Ok(record) => record,
                    Err(status) => return empty_response(status),
                }
            } else {
                record
            };
            series_meta(&app_state, &ctx, &record)
        }
    };
    json_response(StatusCode::OK, json!({ "meta": meta }))
}
