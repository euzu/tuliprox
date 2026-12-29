//! Manifest and catalog resources.
//!
//! Catalogs are the visible groups of one item type. A catalog page scans
//! the backing store and stops as soon as the page is full; the EPG lookup
//! runs only for the channels of the returned page.

use super::{
    addon_description, addon_id, addon_name, auth, authorize_stremio, decode_catalog_id, empty_ok_response,
    empty_response, encode_catalog_id, format_item_id, json_response, strip_json_suffix, StremioContext, StremioType,
};
use crate::{
    api::{
        endpoints::{
            me_catalog_api::{catalog_year, listing_rating},
            v1_api_playlist::{epg_inspect::query_channels_epg_programmes, inspect_common::CaseInsensitiveNeedle},
        },
        model::AppState,
    },
    auth::Fingerprint,
};
use auth::{scan_records, StremioAccess, StremioRecord, StremioRecordRef};
use axum::{
    extract::{Path, State},
    http::{Method, StatusCode},
    response::Response,
};
use serde_json::{json, Value};
use shared::{
    model::{is_resource_field_name, StreamProperties},
    utils::{format_decimal_tenths, percent_encode_unreserved},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

pub const CATALOG_PAGE_SIZE: usize = 100;

/// The current programme description of one channel, from a batch EPG lookup.
pub async fn current_epg_descriptions(
    app_state: &Arc<AppState>,
    ctx: &StremioContext,
    records: &[StremioRecord],
) -> HashMap<String, String> {
    let mut channel_ids: Vec<String> = Vec::new();
    for record in records {
        if let Some(epg_id) = record.view().epg_channel_id().map(str::trim).filter(|id| !id.is_empty()) {
            if !channel_ids.iter().any(|id| id == epg_id) {
                channel_ids.push(epg_id.to_string());
            }
        }
    }
    if channel_ids.is_empty() {
        return HashMap::new();
    }
    let now = chrono::Utc::now().timestamp();
    let Ok(Some(rows)) = query_channels_epg_programmes(app_state, &ctx.target, &channel_ids, now, now + 1).await else {
        return HashMap::new();
    };
    let mut descriptions = HashMap::new();
    for (channel_id, programmes) in channel_ids.into_iter().zip(rows) {
        if let Some(programme) = programmes.into_iter().next() {
            let Some(title) = programme.title.as_deref().map(str::trim).filter(|title| !title.is_empty()) else {
                continue;
            };
            let description = match programme.desc.as_deref().map(str::trim).filter(|desc| !desc.is_empty()) {
                Some(desc) => format!("{title} - {desc}"),
                None => title.to_string(),
            };
            descriptions.insert(channel_id, description);
        }
    }
    descriptions
}

fn raw_http_url(value: &str) -> Option<String> {
    let value = value.trim();
    (value.starts_with("http://") || value.starts_with("https://")).then(|| value.to_string())
}

struct ArtworkCandidate {
    field: Option<&'static str>,
    raw: String,
}

fn artwork_candidates(record: StremioRecordRef<'_>) -> Vec<ArtworkCandidate> {
    let logo = record.logo().to_string();
    let logo_small = record.logo_small().to_string();
    let mut candidates: Vec<ArtworkCandidate> = Vec::new();
    let mut push = |field: Option<&'static str>, raw: String| {
        candidates.push(ArtworkCandidate { field, raw });
    };
    match record.properties() {
        Some(StreamProperties::Video(video)) => {
            let (cover_big, movie_image) = match &video.details {
                Some(details) => (
                    details.cover_big.as_deref().unwrap_or_default().to_string(),
                    details.movie_image.as_deref().unwrap_or_default().to_string(),
                ),
                None => (String::new(), String::new()),
            };
            push(Some("nfo_cover_big"), cover_big);
            push(Some("nfo_movie_image"), movie_image);
            push(Some("logo"), logo);
            push(Some("logo_small"), logo_small);
            push(None, video.stream_icon.to_string());
        }
        Some(StreamProperties::Series(series)) => {
            push(Some("cover"), series.cover.to_string());
            push(Some("logo"), logo);
            push(Some("logo_small"), logo_small);
            if let Some(backdrop) = series.backdrop_path.as_ref().and_then(|paths| paths.first()) {
                push(Some("backdrop_path"), backdrop.to_string());
            }
        }
        Some(StreamProperties::Live(live)) => {
            push(Some("logo"), logo);
            push(Some("logo_small"), logo_small);
            push(None, live.stream_icon.to_string());
        }
        Some(StreamProperties::Episode(episode)) => {
            push(Some("movie_image"), episode.movie_image.to_string());
            push(Some("logo"), logo);
            push(Some("logo_small"), logo_small);
        }
        None => {
            push(Some("logo"), logo);
            push(Some("logo_small"), logo_small);
        }
    }
    candidates
}

/// The poster URL of one record: a rewritten resource URL when a supported
/// field holds artwork, otherwise the raw artwork URL.
pub fn poster_url(
    app_state: &AppState,
    ctx: &StremioContext,
    record: StremioRecordRef<'_>,
    kind: StremioType,
) -> Option<String> {
    let candidates = artwork_candidates(record);
    if app_state.app_config.is_reverse_proxy_resource_rewrite_enabled() {
        if let Some(server_info) = app_state.app_config.get_user_server_info(&ctx.user) {
            let base = server_info.get_base_url();
            let base = base.trim_end_matches('/');
            let user_enc = percent_encode_unreserved(&ctx.user.username);
            let pass_enc = percent_encode_unreserved(&ctx.user.password);
            for candidate in &candidates {
                let Some(field) = candidate.field else { continue };
                if candidate.raw.trim().is_empty() || !is_resource_field_name(field) {
                    continue;
                }
                match record {
                    StremioRecordRef::Xtream(item) => {
                        if item.resolve_resource_url(field).is_some() {
                            return Some(format!(
                                "{base}/resource/{}/{user_enc}/{pass_enc}/{}/{field}",
                                kind.resource_cluster(),
                                record.virtual_id()
                            ));
                        }
                    }
                    StremioRecordRef::M3u(_) => {
                        if field == "logo" {
                            return Some(format!(
                                "{base}/resource/m3u/{user_enc}/{pass_enc}/{}/logo",
                                record.virtual_id()
                            ));
                        }
                    }
                }
            }
        }
    }
    candidates.iter().find_map(|candidate| raw_http_url(&candidate.raw))
}

/// The backdrop URL of one record, with the same rewriting rule as the poster.
pub fn backdrop_url(
    app_state: &AppState,
    ctx: &StremioContext,
    record: StremioRecordRef<'_>,
    kind: StremioType,
) -> Option<String> {
    let (field, raw) = match record.properties() {
        Some(StreamProperties::Video(video)) => (
            "nfo_backdrop_path",
            video
                .details
                .as_ref()
                .and_then(|details| details.backdrop_path.as_ref())
                .and_then(|paths| paths.first())
                .map(std::string::ToString::to_string),
        ),
        Some(StreamProperties::Series(series)) => (
            "backdrop_path",
            series.backdrop_path.as_ref().and_then(|paths| paths.first()).map(std::string::ToString::to_string),
        ),
        _ => ("backdrop_path", None),
    };
    let raw = raw?;
    if app_state.app_config.is_reverse_proxy_resource_rewrite_enabled() {
        if let StremioRecordRef::Xtream(item) = record {
            if is_resource_field_name(field) && item.resolve_resource_url(field).is_some() {
                if let Some(server_info) = app_state.app_config.get_user_server_info(&ctx.user) {
                    let base = server_info.get_base_url();
                    let user_enc = percent_encode_unreserved(&ctx.user.username);
                    let pass_enc = percent_encode_unreserved(&ctx.user.password);
                    return Some(format!(
                        "{}/resource/{}/{user_enc}/{pass_enc}/{}/{field}",
                        base.trim_end_matches('/'),
                        kind.resource_cluster(),
                        record.virtual_id()
                    ));
                }
            }
        }
    }
    raw_http_url(&raw)
}

/// The genre names of one stored genre text.
pub fn genre_list(properties: Option<&StreamProperties>) -> Vec<String> {
    let Some(text) = properties.and_then(|props| props.genre()) else { return Vec::new() };
    text.split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_string).collect()
}

/// The display rating of one record, honoring the rating replacement setting.
pub fn rating_text(app_state: &AppState, properties: Option<&StreamProperties>) -> Option<String> {
    let replace_rating = app_state.app_config.config.load().replace_xtream_rating();
    let rating = listing_rating(properties, replace_rating)?;
    let tenths = (rating * 10.0).round();
    if !tenths.is_finite() || tenths < 0.0 {
        return None;
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Some(format_decimal_tenths(tenths as u64))
}

/// Builds one catalog preview object.
pub fn meta_preview(
    app_state: &AppState,
    ctx: &StremioContext,
    record: StremioRecordRef<'_>,
    kind: StremioType,
    description: Option<&str>,
) -> Value {
    let mut meta = json!({
        "id": format_item_id(kind, record.virtual_id(), None),
        "type": kind.as_str(),
        "name": record.title(),
    });
    if let Some(poster) = poster_url(app_state, ctx, record, kind) {
        meta["poster"] = json!(poster);
    }
    if let Some(description) = description.filter(|text| !text.trim().is_empty()) {
        meta["description"] = json!(description);
    }
    if let Some(year) = catalog_year(record.properties()) {
        meta["releaseInfo"] = json!(year.to_string());
    }
    let genres = genre_list(record.properties());
    if !genres.is_empty() {
        meta["genres"] = json!(genres);
    }
    if let Some(rating) = rating_text(app_state, record.properties()) {
        meta["imdbRating"] = json!(rating);
    }
    meta
}

/// The manifest resource.
pub async fn manifest(
    State(app_state): State<Arc<AppState>>,
    Path((token, target_name)): Path<(String, String)>,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    let ctx = match authorize_stremio(&app_state, &fingerprint, &token, &target_name).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    if method == Method::HEAD {
        return empty_ok_response();
    }
    let mut catalogs: Vec<Value> = Vec::new();
    let mut types: Vec<&str> = Vec::new();
    for kind in [StremioType::Tv, StremioType::Movie, StremioType::Series] {
        let access = StremioAccess::new(&app_state, &ctx, kind.cluster()).await;
        if !access.cluster_allowed(kind.cluster()) {
            continue;
        }
        let mut groups: Vec<String> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();
        let scan = scan_records(&app_state, &ctx, kind.cluster(), |record| {
            if record.visible(&access, kind) {
                let group = record.group();
                if !group.trim().is_empty()
                    && group.len() <= super::MAX_GROUP_NAME_BYTES
                    && seen.insert(group.to_string())
                {
                    groups.push(group.to_string());
                }
            }
            true
        })
        .await;
        if scan.is_err() {
            return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
        if groups.is_empty() {
            continue;
        }
        types.push(kind.as_str());
        for group in groups {
            catalogs.push(json!({
                "type": kind.as_str(),
                "id": encode_catalog_id(kind, &group),
                "name": group,
                "extra": [
                    { "name": "search", "isRequired": false },
                    { "name": "skip", "isRequired": false }
                ]
            }));
        }
    }
    let mut manifest = json!({
        "id": addon_id(&ctx.target.name),
        "version": crate::VERSION,
        "name": addon_name(&ctx),
        "description": addon_description(&ctx),
        "resources": ["catalog", "meta", "stream"],
        "types": types,
        "catalogs": catalogs,
        "idPrefixes": ["tuliprox:"]
    });
    if let Some(logo) = &ctx.stremio.logo {
        manifest["logo"] = json!(logo);
    }
    json_response(StatusCode::OK, manifest)
}

struct ExtraParams {
    search: Option<CaseInsensitiveNeedle>,
    skip: usize,
}

fn parse_extra(extra: Option<&str>) -> Result<ExtraParams, StatusCode> {
    let mut params = ExtraParams { search: None, skip: 0 };
    let Some(extra) = extra else { return Ok(params) };
    for (key, value) in url::form_urlencoded::parse(extra.as_bytes()) {
        match key.as_ref() {
            "search" => params.search = CaseInsensitiveNeedle::new(Some(value.as_ref())),
            "skip" => {
                params.skip = value.trim().parse::<usize>().map_err(|_| StatusCode::BAD_REQUEST)?;
            }
            _ => {}
        }
    }
    Ok(params)
}

#[allow(clippy::too_many_arguments)]
async fn catalog_impl(
    app_state: Arc<AppState>,
    fingerprint: Fingerprint,
    method: Method,
    token: String,
    target_name: String,
    stremio_type: String,
    catalog_id: String,
    extra_raw: Option<String>,
) -> Response {
    let ctx = match authorize_stremio(&app_state, &fingerprint, &token, &target_name).await {
        Ok(ctx) => ctx,
        Err(response) => return response,
    };
    let Some(kind) = StremioType::parse(&stremio_type) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let Some(catalog_id) =
        (if extra_raw.is_some() { Some(catalog_id.as_str()) } else { strip_json_suffix(&catalog_id) })
    else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let Some(group_name) = decode_catalog_id(kind, catalog_id) else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let extra_raw = match &extra_raw {
        Some(raw) => match strip_json_suffix(raw) {
            Some(stripped) => Some(stripped.to_string()),
            None => return empty_response(StatusCode::NOT_FOUND),
        },
        None => None,
    };
    let extra = match parse_extra(extra_raw.as_deref()) {
        Ok(extra) => extra,
        Err(status) => return empty_response(status),
    };
    if method == Method::HEAD {
        return empty_ok_response();
    }
    let access = StremioAccess::new(&app_state, &ctx, kind.cluster()).await;
    if !access.cluster_allowed(kind.cluster()) {
        return json_response(StatusCode::OK, json!({ "metas": [] }));
    }
    let mut records: Vec<StremioRecord> = Vec::new();
    let mut skipped: usize = 0;
    let scan = scan_records(&app_state, &ctx, kind.cluster(), |record| {
        if records.len() >= CATALOG_PAGE_SIZE {
            return false;
        }
        if !record.visible(&access, kind) || record.group() != group_name {
            return true;
        }
        if let Some(needle) = &extra.search {
            if !needle.is_in(record.name()) && !needle.is_in(record.title()) {
                return true;
            }
        }
        if skipped < extra.skip {
            skipped += 1;
            return true;
        }
        records.push(match record {
            StremioRecordRef::Xtream(item) => StremioRecord::Xtream(item.clone()),
            StremioRecordRef::M3u(item) => StremioRecord::M3u(item.clone()),
        });
        records.len() < CATALOG_PAGE_SIZE
    })
    .await;
    if scan.is_err() {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let descriptions = if kind == StremioType::Tv {
        current_epg_descriptions(&app_state, &ctx, &records).await
    } else {
        HashMap::new()
    };
    let metas: Vec<Value> = records
        .iter()
        .map(|record| {
            let view = record.view();
            let description =
                view.epg_channel_id().map(str::trim).and_then(|epg_id| descriptions.get(epg_id)).map(String::as_str);
            let description = if kind == StremioType::Tv { description } else { None };
            meta_preview(&app_state, &ctx, view, kind, description)
        })
        .collect();
    json_response(StatusCode::OK, json!({ "metas": metas }))
}

/// The catalog resource without extra parameters.
pub async fn catalog(
    State(app_state): State<Arc<AppState>>,
    Path((token, target_name, stremio_type, id_json)): Path<(String, String, String, String)>,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    catalog_impl(app_state, fingerprint, method, token, target_name, stremio_type, id_json, None).await
}

/// The catalog resource with extra parameters.
pub async fn catalog_with_extra(
    State(app_state): State<Arc<AppState>>,
    Path((token, target_name, stremio_type, catalog_id, extra_json)): Path<(String, String, String, String, String)>,
    fingerprint: Fingerprint,
    method: Method,
) -> Response {
    catalog_impl(app_state, fingerprint, method, token, target_name, stremio_type, catalog_id, Some(extra_json)).await
}
