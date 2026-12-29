//! Stream resource: playback URLs of the existing tuliprox stream routes.

use super::{
    addon_name, auth, authorize_stremio, empty_ok_response, empty_response, json_response, meta, parse_item_id,
    strip_json_suffix, StremioContext, StremioType,
};
use crate::{api::model::AppState, auth::Fingerprint};
use auth::{load_visible_record, StremioRecord};
use axum::{
    extract::{Path, State},
    http::{Method, StatusCode},
    response::Response,
};
use meta::maybe_load_series_details;
use serde_json::json;
use shared::{
    model::{StreamProperties, StremioStreamFormat, TargetType},
    utils::{normalize_container_extension, percent_encode_unreserved},
};
use std::sync::Arc;

fn stored_extension(raw: &str) -> Option<String> {
    normalize_container_extension(raw).map(std::borrow::Cow::into_owned)
}

fn extension_suffix(extension: Option<&str>) -> String {
    extension
        .filter(|ext| !ext.trim().is_empty())
        .map_or_else(String::new, |ext| format!(".{}", ext.trim().trim_start_matches('.')))
}

fn video_extension(properties: Option<&StreamProperties>) -> Option<String> {
    match properties {
        Some(StreamProperties::Video(video)) => stored_extension(&video.container_extension),
        _ => None,
    }
}

fn series_extension(properties: Option<&StreamProperties>) -> Option<String> {
    match properties {
        Some(StreamProperties::Series(series)) => series
            .details
            .as_ref()
            .and_then(|details| details.episodes.as_ref())
            .and_then(|episodes| episodes.first())
            .and_then(|episode| stored_extension(&episode.container_extension)),
        other => video_extension(other),
    }
}

fn is_ts(extension: Option<&str>) -> bool { extension.is_some_and(|ext| ext.eq_ignore_ascii_case("ts")) }

struct UrlParts<'a> {
    base: &'a str,
    user_enc: String,
    pass_enc: String,
    vid: u32,
}

fn xtream_url(
    ctx: &StremioContext,
    kind: StremioType,
    parts: &UrlParts<'_>,
    record: &StremioRecord,
    episode_extension: Option<&str>,
    episode_id: Option<u32>,
) -> (String, bool) {
    let UrlParts { base, user_enc, pass_enc, vid } = parts;
    match kind {
        StremioType::Tv => match ctx.stremio.stream_format {
            StremioStreamFormat::Hls => (format!("{base}/live/{user_enc}/{pass_enc}/{vid}.m3u8"), false),
            StremioStreamFormat::Ts => (format!("{base}/live/{user_enc}/{pass_enc}/{vid}.ts"), true),
        },
        StremioType::Movie => {
            let extension = video_extension(record.view().properties());
            (
                format!("{base}/movie/{user_enc}/{pass_enc}/{vid}{}", extension_suffix(extension.as_deref())),
                is_ts(extension.as_deref()),
            )
        }
        StremioType::Series => {
            let episode_stream_id = episode_id.unwrap_or(*vid);
            (
                format!(
                    "{base}/series/{user_enc}/{pass_enc}/{episode_stream_id}{}",
                    extension_suffix(episode_extension)
                ),
                is_ts(episode_extension),
            )
        }
    }
}

fn m3u_url(
    ctx: &StremioContext,
    kind: StremioType,
    parts: &UrlParts<'_>,
    record: &StremioRecord,
    episode_extension: Option<&str>,
) -> (String, bool) {
    let UrlParts { base, user_enc, pass_enc, vid } = parts;
    let m3u_path = tuliprox_repository::storage_const::M3U_STREAM_PATH;
    let include_type = ctx.target.get_m3u_output().is_some_and(|output| output.include_type_in_url);
    let type_segment = |name: &str| if include_type { format!("/{name}") } else { String::new() };
    match kind {
        StremioType::Tv => match ctx.stremio.stream_format {
            StremioStreamFormat::Hls => {
                (format!("{base}/{m3u_path}{}/{user_enc}/{pass_enc}/{vid}.m3u8", type_segment("live")), false)
            }
            StremioStreamFormat::Ts => {
                (format!("{base}/{m3u_path}{}/{user_enc}/{pass_enc}/{vid}.ts", type_segment("live")), true)
            }
        },
        StremioType::Movie => {
            let extension = video_extension(record.view().properties());
            (
                format!(
                    "{base}/{m3u_path}{}/{user_enc}/{pass_enc}/{vid}{}",
                    type_segment("movie"),
                    extension_suffix(extension.as_deref())
                ),
                is_ts(extension.as_deref()),
            )
        }
        StremioType::Series => {
            let extension =
                episode_extension.map(str::to_string).or_else(|| series_extension(record.view().properties()));
            (
                format!(
                    "{base}/{m3u_path}{}/{user_enc}/{pass_enc}/{vid}{}",
                    type_segment("series"),
                    extension_suffix(extension.as_deref())
                ),
                is_ts(extension.as_deref()),
            )
        }
    }
}

fn loaded_series_episodes(record: &StremioRecord) -> Option<&[shared::model::SeriesStreamDetailEpisodeProperties]> {
    match record.view().properties() {
        Some(StreamProperties::Series(series)) => {
            series.details.as_ref().and_then(|details| details.episodes.as_deref())
        }
        _ => None,
    }
}

/// The stream resource.
pub async fn stream(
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
    let Some(record) = load_visible_record(&app_state, &ctx, parsed.virtual_id, kind).await else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let Some(server_info) = app_state.app_config.get_user_server_info(&ctx.user) else {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    if kind == StremioType::Series {
        if parsed.episode_id.is_none() && ctx.source_view == TargetType::Xtream {
            return empty_response(StatusCode::NOT_FOUND);
        }
        if parsed.episode_id.is_some() && ctx.source_view != TargetType::Xtream {
            return empty_response(StatusCode::NOT_FOUND);
        }
    }
    if method == Method::HEAD {
        if kind == StremioType::Series {
            if let Some(episode_id) = parsed.episode_id {
                if let Some(episodes) = loaded_series_episodes(&record) {
                    if !episodes.iter().any(|episode| episode.id == episode_id) {
                        return empty_response(StatusCode::NOT_FOUND);
                    }
                }
            }
        }
        return empty_ok_response();
    }

    // For a series episode, the episode must exist; load its details first when needed.
    let mut episode_extension: Option<String> = None;
    let mut episode_title: Option<String> = None;
    let record = if kind == StremioType::Series {
        if let Some(episode_id) = parsed.episode_id {
            let record = if ctx.source_view == TargetType::Xtream {
                match maybe_load_series_details(&app_state, &ctx, &record).await {
                    Ok(record) => record,
                    Err(status) => return empty_response(status),
                }
            } else {
                record
            };
            let episode =
                loaded_series_episodes(&record).and_then(|episodes| episodes.iter().find(|ep| ep.id == episode_id));
            let Some(episode) = episode else {
                return empty_response(StatusCode::NOT_FOUND);
            };
            episode_extension = stored_extension(&episode.container_extension);
            episode_title = Some(episode.title.to_string());
            record
        } else {
            record
        }
    } else {
        record
    };

    let base_url = server_info.get_base_url();
    let parts = UrlParts {
        base: base_url.trim_end_matches('/'),
        user_enc: percent_encode_unreserved(&ctx.user.username),
        pass_enc: percent_encode_unreserved(&ctx.user.password),
        vid: parsed.virtual_id,
    };
    let title = episode_title.unwrap_or_else(|| record.view().title().to_string());
    let (url, not_web_ready) = if ctx.source_view == TargetType::Xtream {
        xtream_url(&ctx, kind, &parts, &record, episode_extension.as_deref(), parsed.episode_id)
    } else {
        m3u_url(&ctx, kind, &parts, &record, episode_extension.as_deref())
    };

    let mut stream_entry = json!({
        "name": addon_name(&ctx),
        "title": title,
        "url": url,
    });
    if not_web_ready {
        stream_entry["behaviorHints"] = json!({ "notWebReady": true });
    }
    json_response(StatusCode::OK, json!({ "streams": [stream_entry] }))
}
