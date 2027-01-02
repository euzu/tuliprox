use crate::{
    api::{
        api_utils::{
            coalesce_byte_stream, create_api_proxy_user, empty_json_response_as_array, get_user_target,
            get_user_target_by_credentials, internal_server_error, resource_response,
            stream_json_or_bin_response_try_stream, try_unwrap_body, ResourceFetchPolicy,
        },
        endpoints::list_etag::{self, ListRequest},
        model::{AppState, UserApiRequest, UserApiRequestQueryOrBody},
        static_headers::CT_XML,
    },
    auth::Fingerprint,
    model::{xtream_mapping_option_from_target_options, Config, ConfigTarget, ProxyUserCredentials, VodCatchupChannel},
    repository::{
        epg_query_channel_by_storage_key, epg_query_channels_by_storage_key, get_file_path_for_db_index,
        get_target_storage_path, m3u_get_epg_file_path_for_target, m3u_get_file_path_for_db, open_playlist_reader,
        storage_const, xtream_get_epg_file_path_for_target, xtream_get_file_path, xtream_get_storage_path,
        PlaylistIteratorReader, VodChannelArchive, XtreamGuideMovies, XML_PREAMBLE,
    },
    utils,
    utils::{
        canonicalize_output_epg_id, canonicalize_untrusted_epg_id, deobscure_authenticated_bytes, file_exists_async,
        get_epg_processing_options, obscure_authenticated_bytes,
        request::{classify_resource_destination, ResourceDestination},
        EpgIdOutputCase, EpgProcessingOptions, EpgTimeShift,
    },
};
use axum::response::IntoResponse;
use chrono::DateTime;
use log::{error, trace};
use quick_xml::Writer;
use shared::{
    concat_string,
    error::TuliproxError,
    model::{
        ConfigTargetOptions, EpgChannel, EpgProgramme, EpgProgrammeDto, ShortEpgDto, ShortEpgResultDto, StreamEpgEntry,
        StreamEpgItemRequest, StreamEpgRequest, StreamEpgResponse, TargetType, XtreamArtwork, XtreamCluster,
        XtreamMappingFlags,
    },
    utils::{concat_path, concat_path_leading_slash, seal_web_ui_resource_url, Internable},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{io::AsyncWriteExt, sync::mpsc, task};
use tokio_stream::StreamExt;
use tokio_util::io::ReaderStream;
use url::Url;

mod catalogue_artwork;
mod document;

const XMLTV_RESOURCE_TOKEN_DOMAIN: &[u8] = b"tuliprox.xmltv.resource.v1";
/// Largest accepted token, checked against the encoded form before it is decoded.
const MAX_XMLTV_RESOURCE_TOKEN_LEN: usize = 16_384;

/// Seals an icon URL for the proxy route.
///
/// The token is the only place the destination appears in a client-visible URL: it is
/// authenticated and encrypted with the instance secret, so a client cannot read or forge it.
fn encode_xmltv_resource_url(secret: &[u8; 16], url: &str) -> Result<String, TuliproxError> {
    obscure_authenticated_bytes(secret, XMLTV_RESOURCE_TOKEN_DOMAIN, url.as_bytes())
}

fn decode_xmltv_resource_url(secret: &[u8; 16], encoded: &str) -> Result<String, TuliproxError> {
    if encoded.len() > MAX_XMLTV_RESOURCE_TOKEN_LEN {
        return Err(TuliproxError::Crypto("XMLTV resource token is too long".to_string()));
    }
    let url = deobscure_authenticated_bytes(secret, XMLTV_RESOURCE_TOKEN_DOMAIN, encoded)?;
    String::from_utf8(url).map_err(|_| TuliproxError::Crypto("Invalid XMLTV resource URL".to_string()))
}

pub fn get_empty_epg_response() -> axum::response::Response {
    try_unwrap_body!(axum::response::Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, CT_XML.clone()) //axum::http::HeaderValue::from_static("text/xml"))
        .body(axum::body::Body::from(r#"<?xml version="1.0" encoding="utf-8" ?><!DOCTYPE tv SYSTEM "xmltv.dtd"><tv generator-info-name="Xtream Codes" generator-info-url=""></tv>"#)))
}

pub(in crate::api) fn get_epg_path_for_target(config: &Config, target: &ConfigTarget) -> Option<PathBuf> {
    get_epg_path_and_type_for_target(config, target).map(|(_, epg_path)| epg_path)
}

/// First output (in configuration order) that has an EPG database, with the path of that database.
pub(in crate::api) fn get_epg_path_and_type_for_target(
    config: &Config,
    target: &ConfigTarget,
) -> Option<(TargetType, PathBuf)> {
    target.output.iter().map(TargetType::from).find_map(|output_type| {
        get_epg_path_for_target_by_type(config, target, output_type).map(|epg_path| (output_type, epg_path))
    })
}

pub(in crate::api) fn get_epg_path_for_target_by_type(
    config: &Config,
    target: &ConfigTarget,
    output_type: TargetType,
) -> Option<PathBuf> {
    if !output_type.supports_epg() {
        return None;
    }
    let epg_path = match output_type {
        TargetType::Xtream => xtream_get_epg_file_path_for_target(&xtream_get_storage_path(config, &target.name)?),
        TargetType::M3u => m3u_get_epg_file_path_for_target(&get_target_storage_path(config, &target.name)?),
        TargetType::Strm | TargetType::HdHomeRun | TargetType::Plugin | TargetType::Subsonic | TargetType::Stremio => {
            return None
        }
    };
    if utils::path_exists(&epg_path) {
        return Some(epg_path);
    }
    trace!("Can't find epg file for {} target: {}", target.name, epg_path.to_str().unwrap_or("?"));
    None
}

/// Like [`get_epg_path_for_target_by_type`], but a metadata error
/// other than confirmed absence is an error instead of `None`, so
/// callers can tell a missing guide from a failed lookup.
pub(in crate::api) async fn get_epg_path_for_target_by_type_checked(
    config: &Config,
    target: &ConfigTarget,
    output_type: TargetType,
) -> Result<Option<PathBuf>, TuliproxError> {
    if !output_type.supports_epg() {
        return Ok(None);
    }
    let epg_path = match output_type {
        TargetType::Xtream => {
            let Some(storage) = xtream_get_storage_path(config, &target.name) else { return Ok(None) };
            xtream_get_epg_file_path_for_target(&storage)
        }
        TargetType::M3u => {
            let Some(storage) = get_target_storage_path(config, &target.name) else { return Ok(None) };
            m3u_get_epg_file_path_for_target(&storage)
        }
        TargetType::Strm | TargetType::HdHomeRun | TargetType::Plugin | TargetType::Subsonic | TargetType::Stremio => {
            return Ok(None)
        }
    };
    match tokio::fs::metadata(&epg_path).await {
        Ok(metadata) if metadata.is_file() => Ok(Some(epg_path)),
        Ok(_) => Ok(None),
        Err(err) if matches!(err.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => {
            trace!("Can't find epg file for {} target: {}", target.name, epg_path.to_str().unwrap_or("?"));
            Ok(None)
        }
        Err(err) => {
            Err(TuliproxError::RepositoryEpg(format!("Cannot read EPG database {}: {err}", epg_path.display())))
        }
    }
}

/// XMLTV and the Web UI both follow the publication's playlist-order index when available.
fn open_epg_reader(path: &Path) -> Result<PlaylistIteratorReader<Arc<str>, EpgChannel, u64>, TuliproxError> {
    open_playlist_reader(path, &get_file_path_for_db_index(path), None)
}

pub async fn serve_epg_web_ui(
    app_state: &Arc<AppState>,
    accept: Option<&str>,
    epg_path: &Path,
    target: &Arc<ConfigTarget>,
) -> axum::response::Response {
    if file_exists_async(epg_path).await {
        let config = app_state.app_config.config.load();
        let web_ui_path = config.web_ui.as_ref().and_then(|w| w.path.as_ref()).map_or("", String::as_str);
        let resource_url = concat_path_leading_slash(web_ui_path, "api/v1/playlist/resource");
        let encrypt_secret = app_state.get_encrypt_secret();
        // A single read lock, held by the producer until it has read the db. A second read lock on
        // the same path could wait behind a queued EPG writer while this one is held (deadlock).
        let bg_lock = app_state.app_config.file_locks.read_lock(epg_path).await;
        let epg_path = epg_path.to_path_buf();
        let target_name = target.name.clone();
        let (tx, rx) = mpsc::channel::<Result<EpgChannel, String>>(64);

        let epg_path_for_log = epg_path.clone();
        let target_name_for_log = target_name.clone();
        let join_error_tx = tx.clone();
        let handle = task::spawn_blocking(move || {
            let _guard = bg_lock;
            let reader = match open_epg_reader(&epg_path) {
                Ok(reader) => reader,
                Err(error) => {
                    let message =
                        format!("Failed to open epg db for target {target_name} {}: {error}", epg_path.display());
                    error!("{message}");
                    let _ = tx.blocking_send(Err(message));
                    return;
                }
            };
            for entry in reader {
                let (_, channel) = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        let message = format!("EPG stream failed for {}: {error}", epg_path.display());
                        error!("{message}");
                        let _ = tx.blocking_send(Err(message));
                        break;
                    }
                };
                if tx.blocking_send(Ok(channel)).is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            if let Err(err) = handle.await {
                error!(
                    "EPG web UI producer task failed for target {} {}: {err}",
                    target_name_for_log,
                    epg_path_for_log.display()
                );
                let _ = join_error_tx
                    .send(Err(format!(
                        "EPG web UI producer task failed for target {} {}: {err}",
                        target_name_for_log,
                        epg_path_for_log.display()
                    )))
                    .await;
            }
        });

        let stream = tokio_stream::wrappers::ReceiverStream::new(rx).map(move |result| {
            result.map(|channel| rewrite_epg_channel_resource_url(&encrypt_secret, &resource_url, channel))
        });
        return stream_json_or_bin_response_try_stream(accept, stream);
    }
    try_unwrap_body!(empty_json_response_as_array())
}

pub fn rewrite_epg_channel_resource_url(
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    mut channel: EpgChannel,
) -> EpgChannel {
    // Programme icons are part of the same response: a channel without an icon must not keep its
    // programmes exposed either.
    for programme in &mut channel.programmes {
        programme.icon = rewrite_epg_resource_icon(encrypt_secret, resource_url, programme.icon.take());
    }
    channel.icon = rewrite_epg_resource_icon(encrypt_secret, resource_url, channel.icon.take());
    channel
}

/// Wraps an EPG icon into a proxy link, so the client never receives the destination itself.
///
/// Empty and instance-relative paths are already served by this instance and stay untouched.
pub(in crate::api) fn rewrite_epg_resource_icon(
    encrypt_secret: &[u8; 16],
    resource_url: &str,
    icon: Option<Arc<str>>,
) -> Option<Arc<str>> {
    let icon = shared::model::persisted_resource_arc(&icon?);
    if icon.is_empty() || icon.starts_with('/') {
        return Some(icon);
    }
    Some(concat_path(resource_url, &seal_web_ui_resource_url(encrypt_secret, &icon)).intern())
}

/// Everything needed to turn an EPG icon into the URL that is written to the output.
///
/// Bundled so that the writer chain does not gain a parameter per concern.
struct EpgIconOutput<'a> {
    options: &'a EpgProcessingOptions,
    base_url: Option<&'a str>,
    catalogue: Option<&'a catalogue_artwork::CatalogueIcons>,
}

/// Where an EPG icon URL can be used.
enum IconDestination {
    /// Provably public: the client may fetch the URL itself.
    Public,
    /// Not provably public (private network, reserved range, unresolved name): the URL must never
    /// reach a client, because it can name an internal destination. Only the proxy fetches it.
    Proxied,
    /// Not an http(s) URL, or local to the proxy host (loopback, link-local, metadata endpoints):
    /// there is nothing the client could use and nothing the proxy would fetch.
    Unusable,
}

async fn classify_icon_destination(icon_url: &str) -> IconDestination {
    let Ok(url) = Url::parse(icon_url) else {
        return IconDestination::Unusable;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return IconDestination::Unusable;
    }
    match url.host_str() {
        Some(host) => match classify_resource_destination(host).await {
            ResourceDestination::Public => IconDestination::Public,
            ResourceDestination::Private => IconDestination::Proxied,
            ResourceDestination::Blocked => IconDestination::Unusable,
        },
        None => IconDestination::Unusable,
    }
}

impl EpgIconOutput<'_> {
    async fn url<'i>(&self, icon_url: &'i str) -> Option<Cow<'i, str>> {
        self.http_url(icon_url, self.options.rewrite_urls, None).await
    }

    async fn artwork_url<'i>(&self, artwork: &'i XtreamArtwork) -> Option<Cow<'i, str>> {
        let catalogue = self.catalogue?;
        let locator = artwork.locator();
        if locator.starts_with("media-server://image/") || shared::model::is_internal_resource_path(locator) {
            // These are catalogue resources, not HTTP destinations for the EPG proxy. In particular,
            // Plex credentials stay on the server that handles the item's image route.
            return Some(Cow::Owned(artwork.url_for(&catalogue.mapping)));
        }
        // Catalogue artwork is still rewritten for a Live redirect viewer.
        self.http_url(
            locator,
            catalogue.mapping.flags.contains(XtreamMappingFlags::RewriteResourceUrl),
            Some((catalogue, artwork)),
        )
        .await
    }

    /// Builds the URL written into the EPG for an icon, or `None` when the icon must be dropped.
    ///
    /// Only a provably public destination may be handed to the client as-is, and only while the client
    /// fetches resources itself (no reverse-proxy rewriting). Every other destination is replaced by an
    /// authenticated proxy link, which keeps icons from internal hosts working without exposing their
    /// address. Without a client-visible base URL the icon is dropped: writing the original URL would
    /// leak the internal destination, which is exactly what must not happen.
    async fn http_url<'i>(
        &self,
        icon_url: &'i str,
        rewrite: bool,
        movie: Option<(&catalogue_artwork::CatalogueIcons, &XtreamArtwork)>,
    ) -> Option<Cow<'i, str>> {
        let icon_url = shared::model::persisted_resource_url(icon_url)?;
        match classify_icon_destination(icon_url.as_ref()).await {
            IconDestination::Unusable => None,
            IconDestination::Public if !rewrite => Some(icon_url),
            IconDestination::Public | IconDestination::Proxied => {
                let base = self.base_url?;
                let encoded = match movie {
                    Some((catalogue, artwork)) => catalogue.token(artwork)?,
                    None => encode_xmltv_resource_url(&self.options.encrypt_secret, icon_url.as_ref()).ok()?,
                };
                Some(Cow::Owned(concat_string!(base, "/", &encoded)))
            }
        }
    }
}

/// The document reader inherits the guard of the view it is about to serialize.
async fn lock_xmltv_guide(
    app: &AppState,
    output: TargetType,
    visibility_output: TargetType,
    path: &Path,
    user: &ProxyUserCredentials,
    target: &ConfigTarget,
) -> Result<(Arc<XtreamGuideMovies>, utils::FileReadGuard), TuliproxError> {
    let (movies, guard) = if output == TargetType::Xtream {
        XtreamGuideMovies::for_xmltv(
            &app.app_config,
            &app.playlists,
            target,
            user,
            path,
            chrono::Utc::now().timestamp(),
        )
        .await?
    } else {
        XtreamGuideMovies::for_broadcast_xmltv(&app.app_config, target, user, visibility_output, path).await?
    };
    Ok((Arc::new(movies), guard))
}

async fn serve_epg(
    app_state: &Arc<AppState>,
    output: TargetType,
    epg_path: &Path,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    visibility_output: TargetType,
    etag: Option<String>,
) -> axum::response::Response {
    if !file_exists_async(epg_path).await {
        return get_empty_epg_response();
    }

    let options = get_epg_processing_options(&app_state.app_config, user, target);
    let lowercase_display_names =
        target.options.as_ref().is_some_and(ConfigTargetOptions::lowercase_xmltv_display_names);

    let server_url = app_state.app_config.get_user_server_info(user).map(|server| server.get_base_url());
    let icon_base_url = server_url.as_deref().map(|base| {
        concat_string!(base, "/", storage_const::EPG_RESOURCE_PATH, "/", &user.username, "/", &user.password)
    });
    let generator_info = server_url.unwrap_or_default();

    let (movies, bg_lock) = match lock_xmltv_guide(app_state, output, visibility_output, epg_path, user, target).await {
        Ok(guide) => guide,
        Err(err) => {
            error!("Failed to resolve EPG channel visibility for {}: {err}", target.name);
            return get_empty_epg_response();
        }
    };
    let catalogue = target.get_xtream_output().filter(|_| movies.has_editions()).and_then(|xtream| {
        xtream_mapping_option_from_target_options(target, xtream, &app_state.app_config, user, options.encrypt_secret)
            .ok()
            .map(|mapping| catalogue_artwork::CatalogueIcons { target: target.name.clone(), mapping })
    });
    let epg_path = epg_path.to_path_buf();
    let (header_tx, headers) = mpsc::channel::<document::ChannelHeader>(8);
    // One queued channel can contain days of programmes. Keep read-ahead bounded during the schedule pass.
    let (channel_tx, channels) = mpsc::channel::<EpgChannel>(8);
    let reader_movies = Arc::clone(&movies);
    let reader = task::spawn_blocking(move || {
        // Both sections see the same sorted EPG publication, even if a refresh is waiting to replace it.
        let _guard = bg_lock;
        let visible = |id: &str| reader_movies.includes_channel(id);
        document::read_section(&epg_path, visible, header_tx)?;
        document::read_section(&epg_path, visible, channel_tx)
    });

    let (mut tx, rx) = tokio::io::duplex(8192);
    let producer = tokio::spawn(async move {
        let icons =
            EpgIconOutput { options: &options, base_url: icon_base_url.as_deref(), catalogue: catalogue.as_ref() };
        let written: Result<(), String> = async {
            // Write the DOCTYPE verbatim; quick-xml escapes its quotes when written as text.
            tx.write_all(XML_PREAMBLE.as_bytes()).await.map_err(|err| format!("header write failed: {err}"))?;
            tx.write_all(format!(r#"<tv generator-info-name="X" generator-info-url="{generator_info}">"#).as_bytes())
                .await
                .map_err(|err| format!("tv header write failed: {err}"))?;
            let mut writer = Writer::new(&mut tx);
            document::write_channels(&mut writer, headers, lowercase_display_names, &icons)
                .await
                .map_err(|err| format!("channel write failed: {err}"))?;
            document::write_programmes(&mut writer, channels, &movies, &options.time_shift, &icons)
                .await
                .map_err(|err| format!("programme write failed: {err}"))?;
            reader.await.map_err(|err| err.to_string()).flatten().map_err(|err| format!("read failed: {err}"))?;
            tx.write_all(b"</tv>").await.map_err(|err| format!("tv close write failed: {err}"))?;
            tx.shutdown().await.map_err(|err| format!("shutdown failed: {err}"))
        }
        .await;
        written.map_err(|err| {
            error!("EPG {err}");
            std::io::Error::other(err)
        })
    });

    // A guide that breaks off ends the body with an error, so that no client keeps the part it got as complete.
    let outcome = futures::stream::once(async move { producer.await.map_err(std::io::Error::other).flatten().err() })
        .filter_map(|failure| failure.map(Err));
    let body_stream = ReaderStream::new(rx).chain(outcome);
    let mut response = try_unwrap_body!(axum::response::Response::builder()
        .header(axum::http::header::CONTENT_TYPE, mime::TEXT_XML.to_string())
        .body(axum::body::Body::from_stream(coalesce_byte_stream(body_stream))));
    if let Some(etag) = etag.as_deref() {
        list_etag::insert_list_headers(response.headers_mut(), etag);
    }
    response
}

fn format_xmltv_time(ts: i64) -> String {
    if let Some(dt) = DateTime::from_timestamp(ts, 0) {
        dt.naive_utc().format("%Y-%m-%d %H:%M:%S").to_string()
    } else {
        String::new()
    }
}

fn programme_display_times(programme: &EpgProgramme, shift: &EpgTimeShift) -> (String, String, i64, i64) {
    let offset = match shift {
        EpgTimeShift::None => 0,
        EpgTimeShift::Fixed(minutes) => i64::from(*minutes) * 60,
        EpgTimeShift::TimeZone(tz) => {
            if let (Some(start), Some(stop)) =
                (DateTime::from_timestamp(programme.start, 0), DateTime::from_timestamp(programme.stop, 0))
            {
                return (
                    start.with_timezone(tz).format("%Y-%m-%d %H:%M:%S").to_string(),
                    stop.with_timezone(tz).format("%Y-%m-%d %H:%M:%S").to_string(),
                    programme.start,
                    programme.stop,
                );
            }
            // Do not mix local and UTC text when one timestamp cannot be converted.
            0
        }
    };
    let (start, stop) = (programme.start + offset, programme.stop + offset);
    (format_xmltv_time(start), format_xmltv_time(stop), start, stop)
}

#[derive(Clone, Copy)]
enum ProgrammeArchive<'a> {
    Provider(Option<u8>),
    Vod(&'a VodChannelArchive),
}

fn from_programme(
    stream_id: &Arc<str>,
    epg_id: &Arc<str>,
    programme: &EpgProgramme,
    epg_processing_options: &EpgProcessingOptions,
    archive: ProgrammeArchive<'_>,
) -> ShortEpgDto {
    let (start_str, end_str, display_start, display_stop) =
        programme_display_times(programme, &epg_processing_options.time_shift);
    let (start_ts, stop_ts, has_archive) = match archive {
        ProgrammeArchive::Provider(flag) => (display_start, display_stop, flag),
        // Numeric VOD replay keys identify source airings; only the strings use the user's clock.
        ProgrammeArchive::Vod(vod) => (programme.start, programme.stop, Some(u8::from(vod.has(programme)))),
    };

    ShortEpgDto {
        id: Arc::clone(stream_id),
        epg_id: Arc::clone(epg_id),
        title: programme.title.as_ref().map_or_else(String::new, ToString::to_string),
        lang: String::new(),
        start: start_str,
        end: end_str,
        description: programme.desc.as_ref().map_or_else(String::new, ToString::to_string),
        channel_id: Arc::clone(epg_id),
        start_timestamp: start_ts.to_string(),
        stop_timestamp: stop_ts.to_string(),
        stream_id: Arc::clone(stream_id),
        now_playing: None,
        has_archive,
    }
}

/// The two provider listings use different metadata; VOD resolves the same channel for either listing.
pub(super) enum LocalGuideArchive {
    ProviderShort(bool),
    ProviderTable(Option<u32>),
    Vod { channel: VodCatchupChannel, requested_vid: u32, short: bool },
}

const DEFAULT_SHORT_EPG_LIMIT: u32 = 4;

fn build_short_epg(
    programmes: Vec<&EpgProgramme>,
    stream_id: &Arc<str>,
    epg_id: &Arc<str>,
    options: &EpgProcessingOptions,
    archive: ProgrammeArchive<'_>,
) -> ShortEpgResultDto {
    ShortEpgResultDto::new(
        programmes.into_iter().map(|p| from_programme(stream_id, epg_id, p, options, archive)).collect(),
    )
}

/// Entry cap of the catch-up table when the client sends no `limit` (Xtream panels cap at 1000).
const DEFAULT_CATCHUP_TABLE_LIMIT: u32 = 1000;
const SECONDS_PER_DAY: i64 = 86_400;

#[derive(Clone, Copy)]
enum TableArchive<'a> {
    Provider(Option<u32>),
    Vod(&'a VodChannelArchive),
}

/// Builds the `get_simple_data_table` listing of one channel from the local EPG.
///
/// With an archive of `archive_days` days the listing starts at the oldest programme that
/// ends inside the archive window; without an archive it starts at the current programme.
/// `now_playing` and `has_archive` always compare source timestamps with the real clock,
/// so a user EPG timeshift changes only the displayed times. A programme is archived
/// once it has ended inside the archive window.
fn build_catchup_table(
    channel: &EpgChannel,
    stream_id: &Arc<str>,
    epg_id: &Arc<str>,
    epg_processing_options: &EpgProcessingOptions,
    archive: TableArchive<'_>,
    limit: u32,
    now: i64,
) -> ShortEpgResultDto {
    let archive_days = match archive {
        TableArchive::Provider(days) => days,
        TableArchive::Vod(vod) => vod.effective_days().map(u32::from),
    };
    let limit = if limit > 0 { limit } else { DEFAULT_CATCHUP_TABLE_LIMIT };
    let archive_from = archive_days.filter(|days| *days > 0).map(|days| now - i64::from(days) * SECONDS_PER_DAY);
    // The archive window starts inclusive. Without an archive only programmes with
    // `stop > now` are listed, so one that ends exactly now takes no result slot.
    let listing_from = archive_from.unwrap_or(now + 1);
    ShortEpgResultDto::new(
        channel
            .get_programme_with_limit_at(limit, listing_from)
            .into_iter()
            .map(|programme| {
                let (start, stop) = (programme.start, programme.stop);
                let flags = match archive {
                    TableArchive::Provider(_) => {
                        ProgrammeArchive::Provider(Some(u8::from(archive_from.is_some() && stop <= now)))
                    }
                    TableArchive::Vod(vod) => ProgrammeArchive::Vod(vod),
                };
                let mut entry = from_programme(stream_id, epg_id, programme, epg_processing_options, flags);
                entry.now_playing = Some(u8::from(start <= now && now < stop));
                entry
            })
            .collect(),
    )
}

pub(super) async fn query_epg_channel_or_log(
    app_state: &AppState,
    epg_path: &Path,
    storage_key: &Arc<str>,
) -> Option<EpgChannel> {
    match epg_query_channel_by_storage_key(&app_state.app_config.file_locks, epg_path, storage_key).await {
        Ok(channel) => channel,
        Err(err) => {
            error!("{err}");
            None
        }
    }
}

/// Serves an Xtream listing from the local guide. The response keeps the playlist's ID even
/// when VOD replay reads the guide under a different spelling.
#[allow(clippy::too_many_arguments)]
pub(super) async fn serve_local_epg(
    app_state: &Arc<AppState>,
    epg_path: &Path,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    channel_id: &Arc<str>,
    stream_id: &Arc<str>,
    limit: u32,
    archive: LocalGuideArchive,
) -> axum::response::Response {
    let epg_id = canonicalize_output_epg_id(channel_id, target.epg_id_case());
    let storage_key = match &archive {
        LocalGuideArchive::Vod { channel, .. } => &channel.guide_id,
        LocalGuideArchive::ProviderShort(_) | LocalGuideArchive::ProviderTable(_) => &epg_id,
    };
    let short = matches!(archive, LocalGuideArchive::ProviderShort(_) | LocalGuideArchive::Vod { short: true, .. });
    let channel = if short && !file_exists_async(epg_path).await {
        None
    } else {
        query_epg_channel_or_log(app_state, epg_path, storage_key).await
    };
    let listings = if let Some(epg) = channel {
        let options = get_epg_processing_options(&app_state.app_config, user, target);
        let now = chrono::Utc::now().timestamp();
        let short_programmes = || {
            let limit = if limit > 0 { limit } else { DEFAULT_SHORT_EPG_LIMIT };
            epg.get_programme_with_limit_at(limit, now)
        };
        match archive {
            LocalGuideArchive::ProviderShort(has_archive) => build_short_epg(
                short_programmes(),
                stream_id,
                &epg_id,
                &options,
                ProgrammeArchive::Provider(has_archive.then_some(1)),
            ),
            LocalGuideArchive::ProviderTable(days) => {
                build_catchup_table(&epg, stream_id, &epg_id, &options, TableArchive::Provider(days), limit, now)
            }
            LocalGuideArchive::Vod { channel, requested_vid, short } => {
                let programmes = if short {
                    let list = short_programmes();
                    // Only a listed row ending exactly now can be replayed. Check all siblings
                    // of that start, including those omitted by the listing limit.
                    if list.iter().any(|p| p.stop == now) {
                        epg.programmes.as_slice()
                    } else {
                        &[]
                    }
                } else {
                    &epg.programmes
                };
                let vod = VodChannelArchive::for_user(
                    &app_state.app_config,
                    &app_state.playlists,
                    target,
                    user,
                    requested_vid,
                    programmes,
                    channel.days,
                    now,
                )
                .await;
                if short {
                    build_short_epg(short_programmes(), stream_id, &epg_id, &options, ProgrammeArchive::Vod(&vod))
                } else {
                    build_catchup_table(&epg, stream_id, &epg_id, &options, TableArchive::Vod(&vod), limit, now)
                }
            }
        }
    } else {
        ShortEpgResultDto::default()
    };
    match serde_json::to_string(&listings) {
        Ok(json) => {
            (axum::http::StatusCode::OK, [(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.to_string())], json)
                .into_response()
        }
        Err(_) => internal_server_error!(),
    }
}

/// Serves per-stream EPG data for the UI "now playing" / "up next" display.
/// Queries epg.db by `epg_channel_id`, filters to 8h window, applies user timeshift.
/// Returns empty entries for all error/missing cases (no errors surfaced to client).
const STREAM_EPG_ARCHIVE_WINDOW_BACK_SECS: i64 = 4 * 3600;
const STREAM_EPG_ARCHIVE_WINDOW_FWD_SECS: i64 = 12 * 3600;
const MAX_STREAM_EPG_ITEMS: usize = 256;
const MAX_STREAM_EPG_CHANNEL_ID_BYTES: usize = 512;

struct PreparedStreamEpgEntry {
    storage_key: Arc<str>,
    reference_ts: Option<i64>,
}

struct PreparedStreamEpgRequest {
    entries: Vec<PreparedStreamEpgEntry>,
}

fn prepare_stream_epg_request(
    items: &[StreamEpgItemRequest],
    output_case: EpgIdOutputCase,
) -> PreparedStreamEpgRequest {
    let mut entry_index_by_storage_key = HashMap::<Arc<str>, usize>::with_capacity(items.len());
    let mut entries = Vec::<PreparedStreamEpgEntry>::with_capacity(items.len());

    for item in items {
        let storage_key = canonicalize_untrusted_epg_id(&item.epg_channel_id, output_case);
        if let Some(entry_index) = entry_index_by_storage_key.get(storage_key.as_ref()).copied() {
            if entries[entry_index].reference_ts.is_none() {
                entries[entry_index].reference_ts = item.reference_ts;
            }
        } else {
            entry_index_by_storage_key.insert(Arc::clone(&storage_key), entries.len());
            entries.push(PreparedStreamEpgEntry { storage_key, reference_ts: item.reference_ts });
        }
    }

    PreparedStreamEpgRequest { entries }
}

async fn serve_stream_epg(
    app_state: &Arc<AppState>,
    user: &ProxyUserCredentials,
    target: &Arc<ConfigTarget>,
    epg_path: &Path,
    prepared: PreparedStreamEpgRequest,
) -> StreamEpgResponse {
    let epg_processing_options = get_epg_processing_options(&app_state.app_config, user, target);
    let live_now = chrono::Utc::now().timestamp();

    let PreparedStreamEpgRequest { entries: prepared_entries } = prepared;
    let storage_keys = prepared_entries.iter().map(|entry| Arc::clone(&entry.storage_key)).collect();

    let channels: Vec<Option<EpgChannel>> =
        match epg_query_channels_by_storage_key(&app_state.app_config.file_locks, epg_path, storage_keys).await {
            Ok(results) => results.into_iter().map(|(_, channel)| channel).collect(),
            Err(err) => {
                error!("{err}");
                std::iter::repeat_with(|| None).take(prepared_entries.len()).collect()
            }
        };

    let mut entries = Vec::with_capacity(channels.len());

    for (channel, prepared_entry) in channels.into_iter().zip(prepared_entries) {
        let reference_ts = prepared_entry.reference_ts.unwrap_or(live_now);
        let window_start = reference_ts.saturating_sub(STREAM_EPG_ARCHIVE_WINDOW_BACK_SECS);
        let window_end = reference_ts.saturating_add(STREAM_EPG_ARCHIVE_WINDOW_FWD_SECS);
        let programmes = match channel {
            Some(ch) => {
                stream_epg_programmes_for_channel(&ch.programmes, &epg_processing_options, window_start, window_end)
            }
            None => Vec::new(),
        };

        entries.push(StreamEpgEntry {
            epg_channel_id: prepared_entry.storage_key.to_string(),
            target_id: Some(target.id),
            programmes,
        });
    }

    StreamEpgResponse { entries }
}

fn stream_epg_programmes_for_channel(
    programmes: &[EpgProgramme],
    epg_processing_options: &EpgProcessingOptions,
    window_start: i64,
    window_end: i64,
) -> Vec<EpgProgrammeDto> {
    programmes
        .iter()
        .filter(|programme| programme.stop > window_start && programme.start <= window_end)
        .map(|programme| {
            let (start, stop, start_timestamp, stop_timestamp) =
                programme_display_times(programme, &epg_processing_options.time_shift);
            EpgProgrammeDto {
                start,
                stop,
                start_timestamp,
                stop_timestamp,
                title: programme.title.as_ref().map_or_else(String::new, ToString::to_string),
            }
        })
        .collect()
}

fn group_stream_epg_items(items: Vec<StreamEpgItemRequest>) -> Result<Vec<(u16, Vec<StreamEpgItemRequest>)>, String> {
    if items.is_empty() {
        return Err("items must not be empty".to_string());
    }
    if items.len() > MAX_STREAM_EPG_ITEMS {
        return Err(format!("items must not exceed {MAX_STREAM_EPG_ITEMS} entries"));
    }

    let mut groups = Vec::<(u16, Vec<StreamEpgItemRequest>)>::new();
    for item in items {
        if item.epg_channel_id.is_empty() {
            return Err("epg_channel_id must not be empty".to_string());
        }
        if item.epg_channel_id.len() > MAX_STREAM_EPG_CHANNEL_ID_BYTES {
            return Err(format!("epg_channel_id must not exceed {MAX_STREAM_EPG_CHANNEL_ID_BYTES} bytes"));
        }
        let Some(target_id) = item.target_id else {
            return Err("all items must include target_id".to_string());
        };

        if let Some((_, group_items)) = groups.iter_mut().find(|(group_target_id, _)| *group_target_id == target_id) {
            group_items.push(item);
        } else {
            groups.push((target_id, vec![item]));
        }
    }

    Ok(groups)
}

fn empty_stream_epg_entries(target_id: u16, prepared: &PreparedStreamEpgRequest) -> Vec<StreamEpgEntry> {
    prepared
        .entries
        .iter()
        .map(|entry| StreamEpgEntry {
            epg_channel_id: entry.storage_key.to_string(),
            target_id: Some(target_id),
            programmes: Vec::new(),
        })
        .collect()
}

fn stream_epg_bad_request(message: &str) -> axum::response::Response {
    (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({ "error": message }))).into_response()
}

/// Handles stream EPG API requests for per-stream programme display.
pub(crate) async fn stream_epg_api(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(stream_epg_req): axum::extract::Json<StreamEpgRequest>,
) -> impl IntoResponse + Send {
    let grouped_items = match group_stream_epg_items(stream_epg_req.items) {
        Ok(groups) => groups,
        Err(message) => return stream_epg_bad_request(&message),
    };

    let config = app_state.app_config.config.load_full();
    let user = create_api_proxy_user(&app_state);
    let mut entries = Vec::new();

    for (target_id, items) in grouped_items {
        let Some(target) = app_state.app_config.get_target_by_id(target_id) else {
            return stream_epg_bad_request(&format!("unknown target_id: {target_id}"));
        };
        let output_case = target.epg_id_case();
        let prepared = prepare_stream_epg_request(&items, output_case);

        let Some(epg_path) = get_epg_path_for_target(config.as_ref(), &target) else {
            entries.extend(empty_stream_epg_entries(target_id, &prepared));
            continue;
        };

        let result = serve_stream_epg(&app_state, &user, &target, &epg_path, prepared).await;
        entries.extend(result.entries);
    }

    let result = StreamEpgResponse { entries };

    match serde_json::to_string(&result) {
        Ok(json) => {
            (axum::http::StatusCode::OK, [(axum::http::header::CONTENT_TYPE, mime::APPLICATION_JSON.to_string())], json)
                .into_response()
        }
        Err(_) => internal_server_error!(),
    }
}

fn requested_xmltv_output(query: Option<&str>) -> Option<TargetType> {
    // Only the two guide names select a view. Clients may also pass unrelated media output values.
    url::form_urlencoded::parse(query?.as_bytes()).find_map(|(name, value)| match (name.as_ref(), value.as_ref()) {
        ("output", "m3u") => Some(TargetType::M3u),
        ("output", "xtream") => Some(TargetType::Xtream),
        _ => None,
    })
}

/// Handles XMLTV EPG API requests, serving the appropriate EPG file with optional time-shifting based on user configuration.
///
/// Returns a 403 Forbidden response if the user or target is invalid or if the user lacks permission. If no EPG file is configured for the target, returns an empty EPG response. Otherwise, serves the EPG file, applying a time shift if specified by the user.
///
/// # Examples
///
/// ```
/// // Example usage within an Axum router:
/// let router = xmltv_api_register();
/// // A GET request to /xmltv.php with valid query parameters will invoke this handler.
/// ```
async fn xmltv_api(
    fingerprint: &Fingerprint,
    api_req: UserApiRequest,
    requested_output: Option<TargetType>,
    app_state: &Arc<AppState>,
    request: &ListRequest<'_>,
) -> impl IntoResponse + Send {
    api_req.log_sanitized("xmltv_api");
    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match get_user_target(fingerprint, &api_req, app_state) {
        Ok(found) => found,
        Err(e) => return e.into_player_response(auth_status),
    };
    let user = match app_state.resolve_api_user_context(&user, target.clone(), fingerprint.clone()) {
        Ok(ctx) => ctx.user,
        Err(e) => return e.into_player_response(auth_status),
    };

    let selected_output = requested_output.or_else(|| {
        (target.has_output(TargetType::M3u) && target.vod_catchup_channels().is_some()).then_some(TargetType::Xtream)
    });
    let config = &app_state.app_config.config.load();
    let guide = match selected_output {
        Some(output) if target.has_output(output) => {
            get_epg_path_for_target_by_type(config, &target, output).map(|path| (output, path))
        }
        Some(_) => None,
        None => get_epg_path_and_type_for_target(config, &target),
    };
    let Some((output, epg_path)) = guide else { return get_empty_epg_response() };

    // Keep the Xtream-first content filter for legacy requests with no selected view.
    let visibility_output =
        if selected_output.is_none() && target.has_output(TargetType::Xtream) { TargetType::Xtream } else { output };

    // Fingerprint before the guide is read. The Xtream view carries replay
    // flags that depend on the clock and gets no tag; the broadcast view is
    // a plain function of the guide and, with a content filter, of the
    // playlist files that decide channel visibility.
    let etag = if output == TargetType::M3u {
        let mut files = list_etag::database_files(&epg_path).to_vec();
        if user.t_filter.is_some() {
            match visibility_output {
                TargetType::M3u => {
                    if let Some(target_path) = get_target_storage_path(config, &target.name) {
                        let database = m3u_get_file_path_for_db(&target_path);
                        files.extend(list_etag::database_files(&database));
                    }
                }
                TargetType::Xtream => {
                    if let Some(storage) = xtream_get_storage_path(config, &target.name) {
                        for cluster in [XtreamCluster::Live, XtreamCluster::Video, XtreamCluster::Series] {
                            let database = xtream_get_file_path(&storage, cluster);
                            files.extend(list_etag::database_files(&database));
                        }
                    }
                }
                _ => {}
            }
        }
        let proxy = user.proxy.to_string();
        let ctx = list_etag::ListFingerprint {
            proxy: &proxy,
            endpoint: "xmltv",
            action: "",
            target: &target.name,
            username: &user.username,
            password: &user.password,
            category_id: None,
            content_type: &api_req.content_type,
            output: match visibility_output {
                TargetType::M3u => "m3u",
                TargetType::Xtream => "xtream",
                _ => "",
            },
            sampled_extensions: 0,
        };
        list_etag::fingerprint(request, &ctx, &files, &epg_path).await
    } else {
        None
    };
    if let Some(etag) = etag.as_deref().filter(|etag| request.is_unchanged(etag)) {
        return list_etag::not_modified_response(etag, Some("text/xml"), None).into_response();
    }
    serve_epg(app_state, output, &epg_path, &user, &target, visibility_output, etag).await
}

async fn xmltv_api_get(
    fingerprint: Fingerprint,
    headers: axum::http::HeaderMap,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&headers));
    xmltv_api(&fingerprint, api_req, requested_xmltv_output(query.as_deref()), &app_state, &request).await
}

async fn xmltv_api_post(
    fingerprint: Fingerprint,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    UserApiRequestQueryOrBody(api_req): UserApiRequestQueryOrBody,
) -> impl IntoResponse + Send {
    let request = ListRequest::new(&app_state.list_etag, &app_state.app_config, None);
    xmltv_api(&fingerprint, api_req, requested_xmltv_output(query.as_deref()), &app_state, &request).await
}

async fn epg_api_resource(
    fingerprint: Fingerprint,
    req_headers: axum::http::HeaderMap,
    axum::extract::Query(api_req): axum::extract::Query<UserApiRequest>,
    axum::extract::Path((username, password, resource)): axum::extract::Path<(String, String, String)>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let auth_status = app_state.app_config.get_auth_error_status();
    let (user, target) = match get_user_target_by_credentials(&fingerprint, &username, &password, &api_req, &app_state)
    {
        Ok(found) => found,
        Err(e) => return e.into_player_response(auth_status),
    };
    let user = match app_state.resolve_api_user_context(&user, target.clone(), fingerprint.clone()) {
        Ok(ctx) => ctx.user,
        Err(e) => return e.into_player_response(auth_status),
    };

    if let Some(token) = resource.strip_prefix(catalogue_artwork::PREFIX) {
        return catalogue_artwork::serve(&app_state, &target, &user, &req_headers, token).await;
    }
    let Ok(resource_url) = decode_xmltv_resource_url(&app_state.get_encrypt_secret(), &resource) else {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    };
    if !Url::parse(&resource_url).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
        return axum::http::StatusCode::BAD_REQUEST.into_response();
    }
    resource_response(&app_state, ResourceFetchPolicy::NonPublic, &resource_url, &req_headers, None)
        .await
        .into_response()
}

/// Registers the XMLTV EPG API routes for handling HTTP GET requests.
///
/// The returned router maps the `/xmltv.php`, `/update/epg.php`, and `/epg` endpoints to the `xmltv_api` handler, enabling XMLTV EPG data retrieval with optional time-shifting and compression.
///
/// # Examples
///
/// ```
/// let router = xmltv_api_register();
/// // The router can now be used with an Axum server.
/// ```
pub fn xmltv_api_register() -> axum::Router<Arc<AppState>> {
    axum::Router::new()
        .route("/xmltv.php", axum::routing::get(xmltv_api_get).post(xmltv_api_post))
        .route("/epg", axum::routing::get(xmltv_api_get).post(xmltv_api_post))
        .route("/update/epg.php", axum::routing::get(xmltv_api_get).post(xmltv_api_post))
        .route(shared::utils::ROUTE_EPG_RESOURCE, axum::routing::get(epg_api_resource))
}

#[cfg(test)]
mod tests {
    mod document_order;

    use super::{
        build_catchup_table, decode_xmltv_resource_url, document::write_broadcast_content, empty_stream_epg_entries,
        encode_xmltv_resource_url, from_programme, get_epg_path_for_target, get_epg_path_for_target_by_type,
        group_stream_epg_items, prepare_stream_epg_request, rewrite_epg_channel_resource_url, serve_epg,
        serve_epg_web_ui, serve_local_epg, serve_stream_epg, stream_epg_api, stream_epg_programmes_for_channel,
        EpgIconOutput, LocalGuideArchive, MAX_STREAM_EPG_CHANNEL_ID_BYTES, MAX_STREAM_EPG_ITEMS,
    };
    use crate::{
        api::model::{create_test_app_state, AppState},
        model::{
            Config, ConfigTarget, Epg, IcsEpgSourceConfig, M3uTargetOutput, ProxyUserCredentials, TargetOutput,
            XtreamTargetFlagsSet, XtreamTargetOutput,
        },
        processing::parser::ics::parse_ics_file_to_channel,
        repository::{epg_write_file, BPlusTree},
        utils::{
            lowercase_xmltv_text, obscure_authenticated_bytes, obscure_text, EpgIdOutputCase, EpgProcessingOptions,
            EpgTimeShift,
        },
    };
    use arc_swap::ArcSwapOption;
    use axum::response::IntoResponse;
    use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
    use shared::{
        foundation::Filter,
        model::{
            ConfigTargetOptions, EpgCategory, EpgChannel, EpgEpisodeNum, EpgOutputOptions, EpgProgramme,
            ProcessingOrder, StreamEpgItemRequest, StreamEpgRequest, TargetType,
        },
        utils::{concat_path, seal_web_ui_resource_url, Internable},
    };
    use std::{
        collections::HashMap,
        fs, io,
        pin::Pin,
        sync::Arc,
        task::{Context, Poll},
    };
    use tempfile::tempdir;
    use tokio::io::AsyncWrite;

    struct ErroringWriter;

    impl AsyncWrite for ErroringWriter {
        fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, _buf: &[u8]) -> Poll<Result<usize, io::Error>> {
            Poll::Ready(Err(io::Error::new(io::ErrorKind::ConnectionReset, "synthetic write failure")))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
            Poll::Ready(Ok(()))
        }
    }

    fn test_target_with_xtream_and_m3u() -> ConfigTarget {
        ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "mixed-target".to_string(),
            options: None,
            sort: None,
            filter: Filter::default().into(),
            output: vec![
                TargetOutput::Xtream(XtreamTargetOutput {
                    flags: XtreamTargetFlagsSet::new(),
                    trakt: None,
                    filter: None,
                }),
                TargetOutput::M3u(M3uTargetOutput {
                    filename: None,
                    include_type_in_url: false,
                    mask_redirect_url: false,
                    filter: None,
                }),
            ],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(ArcSwapOption::new(None)),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        }
    }

    fn test_target_with_xtream_only() -> ConfigTarget {
        ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "xtream-only".to_string(),
            options: None,
            sort: None,
            filter: Filter::default().into(),
            output: vec![TargetOutput::Xtream(XtreamTargetOutput {
                flags: XtreamTargetFlagsSet::new(),
                trakt: None,
                filter: None,
            })],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(ArcSwapOption::new(None)),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        }
    }

    fn test_config_with_storage(storage_dir: &str) -> Config {
        Config { storage_dir: storage_dir.to_string(), ..Default::default() }
    }

    fn test_app_state() -> Arc<AppState> { create_test_app_state(Config::default()) }

    fn test_target_with_epg_options(lowercase_ids: bool, lowercase_display_names: bool) -> Arc<ConfigTarget> {
        let mut target = test_target_with_xtream_only();
        target.options = Some(ConfigTargetOptions {
            epg_output: EpgOutputOptions {
                lowercase_ids,
                lowercase_xmltv_display_names: lowercase_display_names,
                ..EpgOutputOptions::default()
            },
            ..ConfigTargetOptions::default()
        });
        Arc::new(target)
    }

    fn write_test_epg_db(path: &std::path::Path, channel: EpgChannel) { write_test_epg_channels(path, [channel]); }

    fn write_test_epg_channels(path: &std::path::Path, channels: impl IntoIterator<Item = EpgChannel>) {
        let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
        for channel in channels {
            tree.insert(Arc::clone(&channel.id), channel);
        }
        std::fs::create_dir_all(path.parent().expect("storage dir")).expect("storage dir");
        tree.store(path).expect("test EPG DB should be written");
    }

    fn stream_epg_item(
        id: impl Into<String>,
        target_id: Option<u16>,
        reference_ts: Option<i64>,
    ) -> StreamEpgItemRequest {
        StreamEpgItemRequest { epg_channel_id: id.into(), target_id, reference_ts }
    }

    async fn serve_xtream_test_guide(
        app_state: &Arc<AppState>,
        epg_path: &std::path::Path,
        target: &Arc<ConfigTarget>,
    ) -> axum::response::Response {
        serve_epg(
            app_state,
            TargetType::Xtream,
            epg_path,
            &ProxyUserCredentials::default(),
            target,
            TargetType::Xtream,
            None,
        )
        .await
    }

    async fn response_body_text(response: axum::response::Response) -> String {
        let body =
            axum::body::to_bytes(response.into_body(), 64 * 1024).await.expect("response body should be readable");
        String::from_utf8(body.to_vec()).expect("response body should be UTF-8")
    }

    #[tokio::test]
    async fn a_guide_that_can_not_be_read_ends_the_body_with_an_error() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        fs::write(&epg_path, "not a guide database").expect("write broken guide");
        let app_state = create_test_app_state(Config::default());
        let target = Arc::new(test_target_with_xtream_and_m3u());

        let response = serve_epg(
            &app_state,
            TargetType::M3u,
            &epg_path,
            &ProxyUserCredentials::default(),
            &target,
            TargetType::M3u,
            None,
        )
        .await;

        assert!(axum::body::to_bytes(response.into_body(), 64 * 1024).await.is_err());
    }

    #[tokio::test]
    async fn regular_xmltv_output_contains_imported_ics_channel_and_programme() {
        let dir = tempdir().expect("temp dir");
        let ics_path = dir.path().join("calendar.ics");
        fs::write(
            &ics_path,
            concat!(
                "BEGIN:VCALENDAR\r\n",
                "VERSION:2.0\r\n",
                "BEGIN:VEVENT\r\n",
                "UID:f1-race\r\n",
                "DTSTART:20300310T140000Z\r\n",
                "DTEND:20300310T160000Z\r\n",
                "SUMMARY:Formula 1 Grand Prix\r\n",
                "DESCRIPTION:Imported calendar programme\r\n",
                "CATEGORIES:Motorsport,Live Event\r\n",
                "END:VEVENT\r\n",
                "END:VCALENDAR\r\n",
            ),
        )
        .expect("write ICS fixture");

        let channel =
            parse_ics_file_to_channel(&ics_path, "f1.calendar".intern(), None, &IcsEpgSourceConfig::default())
                .await
                .expect("parse ICS fixture");
        let epg_path = dir.path().join("epg.db");
        epg_write_file(
            "ics-target",
            &Epg {
                priority: 0,
                logo_override: false,
                attributes: None,
                children: vec![Arc::new(channel)],
                channel_sources: None,
                input_name: None,
                generated: std::sync::Arc::default(),
            },
            &epg_path,
            &HashMap::<Arc<str>, Arc<str>>::new(),
            None,
            &EpgOutputOptions::default(),
        )
        .expect("write EPG database");

        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let app_state = create_test_app_state(config);
        let target = Arc::new(test_target_with_xtream_and_m3u());
        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("read XMLTV response body");
        let xml = String::from_utf8(body.to_vec()).expect("XMLTV response is UTF-8");

        assert!(xml.contains(r#"<channel id="f1.calendar">"#));
        assert!(xml.contains("<display-name>f1.calendar</display-name>"));
        assert!(xml.contains(r#"channel="f1.calendar""#));
        assert!(xml.contains("<title>Formula 1 Grand Prix</title>"));
        assert!(xml.contains("<desc>Imported calendar programme</desc>"));
        assert!(xml.contains("<category>Motorsport</category>"));
        assert!(xml.contains("<category>Live Event</category>"));
        assert!(!xml.contains("<live"));
        assert!(!xml.contains("<new"));
    }

    #[tokio::test]
    async fn xmltv_output_contains_generated_programmes_of_the_stored_guide() {
        use tuliprox_core::model::{GeneratedChannel, GeneratedGuide, GuidePlan, GuideWindow, IcsDummyConfig};

        // 2030-03-10 12:00 UTC
        let window = Arc::new(GuideWindow {
            timezone: "UTC".parse().expect("timezone"),
            days_past: 0,
            days_future: 0,
            now: 1_899_374_400,
        });
        let gaps = IcsDummyConfig {
            enabled: true,
            title: "No entry".to_string(),
            description: String::new(),
            days_past: 0,
            days_future: 0,
            block_hours: 24,
            min_gap_minutes: 0,
        };
        let mut generated = GeneratedGuide::default();
        for (id, plan) in [
            ("tp-gen.1", GuidePlan::Blocks { title: "Movies".intern(), desc: None, block_hours: 12 }),
            ("news", GuidePlan::Gaps(Arc::new(gaps))),
        ] {
            assert!(generated.insert(GeneratedChannel {
                id: id.intern(),
                title: None,
                icon: None,
                plan,
                window: Arc::clone(&window),
            }));
        }
        let mut news = EpgChannel::new("news".intern());
        news.programmes.push(EpgProgramme::new_all(
            1_899_381_600,
            1_899_385_200,
            "news".intern(),
            Some("Bulletin".intern()),
            None,
            None,
        ));
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        epg_write_file(
            "generated-target",
            &Epg { children: vec![Arc::new(news)], generated: Arc::new(generated), ..Default::default() },
            &epg_path,
            &HashMap::<Arc<str>, Arc<str>>::new(),
            None,
            &EpgOutputOptions::default(),
        )
        .expect("write EPG database");
        let app_state = create_test_app_state(test_config_with_storage(dir.path().to_string_lossy().as_ref()));
        let target = Arc::new(test_target_with_xtream_and_m3u());

        let xml = response_body_text(serve_xtream_test_guide(&app_state, &epg_path, &target).await).await;

        let programmes: Vec<_> = xml
            .split("<programme ")
            .skip(1)
            .map(|element| {
                let element = element.split("</programme>").next().expect("programme");
                let attribute = |name: &str| {
                    element.split(&format!("{name}=\"")).nth(1).and_then(|rest| rest.split('"').next()).expect(name)
                };
                let title = element.split("<title>").nth(1).and_then(|rest| rest.split('<').next()).expect("title");
                (attribute("channel"), attribute("start"), attribute("stop"), title)
            })
            .collect();
        assert_eq!(
            programmes,
            [
                ("news", "20300310000000 +0000", "20300310140000 +0000", "No entry"),
                ("news", "20300310140000 +0000", "20300310150000 +0000", "Bulletin"),
                ("news", "20300310150000 +0000", "20300311000000 +0000", "No entry"),
                ("tp-gen.1", "20300310000000 +0000", "20300310120000 +0000", "Movies"),
                ("tp-gen.1", "20300310120000 +0000", "20300311000000 +0000", "Movies"),
            ]
        );
    }

    #[test]
    fn get_epg_path_for_target_by_type_prefers_requested_output() {
        let dir = tempdir().expect("temp dir");
        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let target = test_target_with_xtream_and_m3u();

        let xtream_storage = crate::repository::xtream_get_storage_path(&config, &target.name).expect("xtream storage");
        let m3u_storage = crate::repository::get_target_storage_path(&config, &target.name).expect("m3u storage");
        let xtream_epg = crate::repository::xtream_get_epg_file_path_for_target(&xtream_storage);
        let m3u_epg = crate::repository::m3u_get_epg_file_path_for_target(&m3u_storage);

        fs::create_dir_all(xtream_storage).expect("create xtream dir");
        fs::create_dir_all(m3u_epg.parent().expect("m3u epg parent")).expect("create m3u dir");
        fs::write(&xtream_epg, b"xtream").expect("write xtream epg");
        fs::write(&m3u_epg, b"m3u").expect("write m3u epg");

        let picked_xtream = get_epg_path_for_target_by_type(&config, &target, TargetType::Xtream).expect("xtream path");
        let picked_m3u = get_epg_path_for_target_by_type(&config, &target, TargetType::M3u).expect("m3u path");

        assert_eq!(picked_xtream, xtream_epg);
        assert_eq!(picked_m3u, m3u_epg);
    }

    #[tokio::test]
    async fn get_epg_path_checked_distinguishes_absent_from_inaccessible() {
        let dir = tempdir().expect("temp dir");
        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let target = test_target_with_xtream_and_m3u();

        // Confirmed absence is Ok(None), not an error.
        assert_eq!(
            super::get_epg_path_for_target_by_type_checked(&config, &target, TargetType::Xtream)
                .await
                .expect("absent xtream"),
            None
        );

        let xtream_storage = crate::repository::xtream_get_storage_path(&config, &target.name).expect("xtream storage");
        let xtream_epg = crate::repository::xtream_get_epg_file_path_for_target(&xtream_storage);
        fs::create_dir_all(&xtream_storage).expect("create xtream dir");
        fs::write(&xtream_epg, b"xtream").expect("write xtream epg");
        assert_eq!(
            super::get_epg_path_for_target_by_type_checked(&config, &target, TargetType::Xtream)
                .await
                .expect("present xtream"),
            Some(xtream_epg.clone())
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&xtream_storage, fs::Permissions::from_mode(0o000)).expect("block storage dir");
            if fs::metadata(&xtream_epg).is_ok() {
                // Privileged runs bypass directory mode bits:
                // nothing to prove here.
                fs::set_permissions(&xtream_storage, fs::Permissions::from_mode(0o755)).expect("restore storage dir");
                return;
            }
            let result = super::get_epg_path_for_target_by_type_checked(&config, &target, TargetType::Xtream).await;
            fs::set_permissions(&xtream_storage, fs::Permissions::from_mode(0o755)).expect("restore storage dir");
            assert!(result.is_err(), "inaccessible guide must be an error, got {result:?}");
        }
    }

    #[tokio::test]
    async fn get_epg_path_checked_treats_a_directory_at_the_xtream_guide_as_absent() {
        let dir = tempdir().expect("temp dir");
        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let target = test_target_with_xtream_and_m3u();

        let xtream_storage = crate::repository::xtream_get_storage_path(&config, &target.name).expect("xtream storage");
        let xtream_epg = crate::repository::xtream_get_epg_file_path_for_target(&xtream_storage);
        fs::create_dir_all(&xtream_epg).expect("create xtream guide directory");
        let m3u_storage = crate::repository::get_target_storage_path(&config, &target.name).expect("m3u storage");
        let m3u_epg = crate::repository::m3u_get_epg_file_path_for_target(&m3u_storage);
        fs::create_dir_all(m3u_epg.parent().expect("m3u epg parent")).expect("create m3u dir");
        fs::write(&m3u_epg, b"m3u").expect("write m3u epg");

        assert_eq!(
            super::get_epg_path_for_target_by_type_checked(&config, &target, TargetType::Xtream)
                .await
                .expect("xtream checked"),
            None,
            "a directory is not a readable guide database"
        );
        assert_eq!(
            super::get_epg_path_for_target_by_type_checked(&config, &target, TargetType::M3u)
                .await
                .expect("m3u checked"),
            Some(m3u_epg),
            "the M3U fallback stays reachable"
        );
    }

    #[test]
    fn get_epg_path_for_target_keeps_output_order_fallback() {
        let dir = tempdir().expect("temp dir");
        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let target = test_target_with_xtream_and_m3u();

        let xtream_storage = crate::repository::xtream_get_storage_path(&config, &target.name).expect("xtream storage");
        let m3u_storage = crate::repository::get_target_storage_path(&config, &target.name).expect("m3u storage");
        let xtream_epg = crate::repository::xtream_get_epg_file_path_for_target(&xtream_storage);
        let m3u_epg = crate::repository::m3u_get_epg_file_path_for_target(&m3u_storage);

        fs::create_dir_all(xtream_storage).expect("create xtream dir");
        fs::create_dir_all(m3u_epg.parent().expect("m3u epg parent")).expect("create m3u dir");
        fs::write(&xtream_epg, b"xtream").expect("write xtream epg");
        fs::write(&m3u_epg, b"m3u").expect("write m3u epg");

        let picked = get_epg_path_for_target(&config, &target).expect("fallback path");
        assert_eq!(picked, xtream_epg);
    }

    #[test]
    fn get_epg_path_for_target_xtream_only_target_uses_xtream_path() {
        // Regression: stream_epg_api used to probe m3u first regardless of the target's
        // configured outputs, producing a misleading "Can't find epg file" TRACE for
        // xtream-only targets. After the fix, get_epg_path_for_target iterates
        // target.output and must not look for an m3u epg at all.
        let dir = tempdir().expect("temp dir");
        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let target = test_target_with_xtream_only();

        let xtream_storage = crate::repository::xtream_get_storage_path(&config, &target.name).expect("xtream storage");
        let xtream_epg = crate::repository::xtream_get_epg_file_path_for_target(&xtream_storage);

        fs::create_dir_all(&xtream_storage).expect("create xtream dir");
        fs::write(&xtream_epg, b"xtream").expect("write xtream epg");

        let picked = get_epg_path_for_target(&config, &target).expect("xtream path");
        assert_eq!(picked, xtream_epg);
    }

    #[test]
    fn test_group_stream_epg_items_rejects_empty_requests() {
        let err = group_stream_epg_items(Vec::new()).unwrap_err();
        assert_eq!(err, "items must not be empty");
    }

    #[test]
    fn test_group_stream_epg_items_rejects_missing_target() {
        let err = group_stream_epg_items(vec![stream_epg_item("epg-1", None, None)]).unwrap_err();
        assert_eq!(err, "all items must include target_id");
    }

    #[test]
    fn test_group_stream_epg_items_rejects_empty_channel_id() {
        let err = group_stream_epg_items(vec![stream_epg_item("", Some(1), None)]).unwrap_err();

        assert_eq!(err, "epg_channel_id must not be empty");
    }

    #[test]
    fn test_group_stream_epg_items_rejects_overlong_channel_id() {
        let err = group_stream_epg_items(vec![stream_epg_item(
            "x".repeat(MAX_STREAM_EPG_CHANNEL_ID_BYTES + 1),
            Some(1),
            None,
        )])
        .unwrap_err();

        assert_eq!(err, format!("epg_channel_id must not exceed {MAX_STREAM_EPG_CHANNEL_ID_BYTES} bytes"));
    }

    #[test]
    fn test_group_stream_epg_items_rejects_excessive_item_count() {
        let items =
            (0..=MAX_STREAM_EPG_ITEMS).map(|index| stream_epg_item(format!("epg-{index}"), Some(1), None)).collect();

        let err = group_stream_epg_items(items).unwrap_err();

        assert_eq!(err, format!("items must not exceed {MAX_STREAM_EPG_ITEMS} entries"));
    }

    #[test]
    fn test_group_stream_epg_items_accepts_configured_limits() {
        let mut items = (0..MAX_STREAM_EPG_ITEMS)
            .map(|index| stream_epg_item(format!("epg-{index}"), Some(1), None))
            .collect::<Vec<_>>();
        items[0].epg_channel_id = "x".repeat(MAX_STREAM_EPG_CHANNEL_ID_BYTES);

        let groups = group_stream_epg_items(items).expect("request at the configured limits should be accepted");

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].1.len(), MAX_STREAM_EPG_ITEMS);
    }

    #[tokio::test]
    async fn stream_epg_api_returns_bad_request_for_invalid_item() {
        let response = stream_epg_api(
            axum::extract::State(test_app_state()),
            axum::extract::Json(StreamEpgRequest { items: vec![stream_epg_item("", Some(1), None)] }),
        )
        .await
        .into_response();

        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
        let body = response_body_text(response).await;
        let error = serde_json::from_str::<serde_json::Value>(&body).expect("bad-request response should contain JSON");
        assert_eq!(error["error"], "epg_channel_id must not be empty");
    }

    #[test]
    fn test_group_stream_epg_items_groups_by_target_in_input_order() {
        let groups = group_stream_epg_items(vec![
            stream_epg_item("epg-1", Some(2), None),
            stream_epg_item("epg-2", Some(5), None),
            stream_epg_item("epg-3", Some(2), None),
        ])
        .unwrap();

        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].0, 2);
        assert_eq!(
            groups[0].1.iter().map(|item| item.epg_channel_id.as_str()).collect::<Vec<_>>(),
            vec!["epg-1", "epg-3"]
        );
        assert_eq!(groups[1].0, 5);
        assert_eq!(groups[1].1.iter().map(|item| item.epg_channel_id.as_str()).collect::<Vec<_>>(), vec!["epg-2"]);
    }

    #[test]
    fn stream_epg_archive_window_uses_reference() {
        let reference = 1_700_000_000_i64 - 3_600;
        let window_start = reference.saturating_sub(super::STREAM_EPG_ARCHIVE_WINDOW_BACK_SECS);
        let window_end = reference.saturating_add(super::STREAM_EPG_ARCHIVE_WINDOW_FWD_SECS);
        assert!(window_start < reference);
        assert!(window_end > reference);
    }

    #[test]
    fn stream_epg_request_keeps_first_available_reference_per_exact_id() {
        let items = [
            stream_epg_item("epg-1", Some(1), Some(100)),
            stream_epg_item("epg-1", Some(1), Some(200)),
            stream_epg_item("epg-2", Some(1), None),
            stream_epg_item("epg-2", Some(1), Some(300)),
        ];
        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::Preserve);

        assert_eq!(prepared.entries.len(), 2);
        assert_eq!(prepared.entries[0].storage_key.as_ref(), "epg-1");
        assert_eq!(prepared.entries[0].reference_ts, Some(100));
        assert_eq!(prepared.entries[1].storage_key.as_ref(), "epg-2");
        assert_eq!(prepared.entries[1].reference_ts, Some(300));
    }

    #[test]
    fn stream_epg_request_canonicalizes_before_deduplication() {
        let items = [
            stream_epg_item("Example.Channel", Some(1), Some(100)),
            stream_epg_item("example.CHANNEL", Some(1), Some(200)),
            stream_epg_item("ÄBC.Id", Some(1), None),
        ];

        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::LowercaseAscii);
        let storage_keys = prepared.entries.iter().map(|entry| entry.storage_key.as_ref()).collect::<Vec<_>>();

        assert_eq!(storage_keys, vec!["example.channel", "Äbc.id"]);
        assert_eq!(prepared.entries[0].reference_ts, Some(100));
        assert_eq!(prepared.entries[1].reference_ts, None);
    }

    #[test]
    fn stream_epg_request_uses_non_interned_lookup_ids() {
        let globally_interned = "request.example".intern();
        let items = [stream_epg_item("REQUEST.Example", Some(1), None)];

        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::LowercaseAscii);

        assert_eq!(prepared.entries[0].storage_key.as_ref(), globally_interned.as_ref());
        assert!(!Arc::ptr_eq(&prepared.entries[0].storage_key, &globally_interned));

        let preserve_prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::Preserve);
        let preserve_interned = "REQUEST.Example".intern();
        assert_eq!(preserve_prepared.entries[0].storage_key.as_ref(), preserve_interned.as_ref());
        assert!(!Arc::ptr_eq(&preserve_prepared.entries[0].storage_key, &preserve_interned));
    }

    #[test]
    fn stream_epg_request_preserves_case_distinct_entries_by_default() {
        let items = [
            stream_epg_item("Example.Channel", Some(1), Some(100)),
            stream_epg_item("example.CHANNEL", Some(1), Some(200)),
        ];

        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::Preserve);

        assert_eq!(prepared.entries.len(), 2);
        assert_eq!(prepared.entries[0].storage_key.as_ref(), "Example.Channel");
        assert_eq!(prepared.entries[0].reference_ts, Some(100));
        assert_eq!(prepared.entries[1].storage_key.as_ref(), "example.CHANNEL");
        assert_eq!(prepared.entries[1].reference_ts, Some(200));
    }

    #[test]
    fn empty_stream_epg_entries_use_prepared_canonical_ids() {
        let items =
            [stream_epg_item("Example.Channel", Some(7), None), stream_epg_item("example.CHANNEL", Some(7), None)];
        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::LowercaseAscii);

        let entries = empty_stream_epg_entries(7, &prepared);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].epg_channel_id, "example.channel");
        assert_eq!(entries[0].target_id, Some(7));
        assert!(entries[0].programmes.is_empty());

        let preserve_prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::Preserve);
        let preserve_entries = empty_stream_epg_entries(7, &preserve_prepared);
        assert_eq!(preserve_entries.len(), 2);
        assert_eq!(preserve_entries[0].epg_channel_id, "Example.Channel");
        assert_eq!(preserve_entries[1].epg_channel_id, "example.CHANNEL");
    }

    #[test]
    fn short_epg_response_uses_canonical_id_for_both_id_fields() {
        let stream_id = "42".intern();
        let epg_id = "example.channel".intern();
        let programme = EpgProgramme::new_all(100, 200, Arc::clone(&epg_id), Some("News".intern()), None, None);
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };

        let result = from_programme(&stream_id, &epg_id, &programme, &options, super::ProgrammeArchive::Provider(None));

        assert_eq!(result.epg_id.as_ref(), "example.channel");
        assert_eq!(result.channel_id.as_ref(), "example.channel");
    }

    #[test]
    fn from_programme_sets_has_archive_only_when_capability_true() {
        let stream_id = "42".intern();
        let epg_id = "example.channel".intern();
        let programme = EpgProgramme::new_all(100, 200, Arc::clone(&epg_id), Some("News".intern()), None, None);
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };

        let archived =
            from_programme(&stream_id, &epg_id, &programme, &options, super::ProgrammeArchive::Provider(Some(1)));
        let live_only =
            from_programme(&stream_id, &epg_id, &programme, &options, super::ProgrammeArchive::Provider(None));

        assert_eq!(archived.has_archive, Some(1));
        assert_eq!(live_only.has_archive, None);
    }

    #[test]
    fn lowercased_xmltv_display_name_remains_xml_escaped() {
        let display_name = lowercase_xmltv_text("CAFÉ NETWORK & <HD>", true);
        let mut writer = quick_xml::Writer::new(Vec::new());
        writer.write_event(Event::Start(BytesStart::new("display-name"))).expect("display-name start should serialize");
        writer
            .write_event(Event::Text(BytesText::new(display_name.as_ref())))
            .expect("display-name text should serialize");
        writer.write_event(Event::End(BytesEnd::new("display-name"))).expect("display-name end should serialize");

        let xml = String::from_utf8(writer.into_inner()).expect("serialized XML should be UTF-8");

        assert_eq!(xml, "<display-name>café network &amp; &lt;hd&gt;</display-name>");
    }

    #[tokio::test]
    async fn xmltv_output_uses_canonical_channel_ids_and_only_lowercases_display_names() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        let mut programme = EpgProgramme::new_all(
            100,
            200,
            "source.MixedCase".intern(),
            Some("News & Updates".intern()),
            Some("Keep <Case>".intern()),
            None,
        );
        programme.categories = vec![
            EpgCategory { value: "News & Analysis".intern(), lang: Some("en".intern()) },
            EpgCategory { value: "Sports".intern(), lang: None },
        ];
        programme.is_live = true;
        programme.is_new = true;
        programme.icon = Some("https://8.8.8.8/programme.jpg".intern());
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "example.channel".intern(),
                title: Some("CAFÉ NETWORK & <HD>".intern()),
                icon: None,
                programmes: vec![programme],
            },
        );
        let app_state = test_app_state();
        let target = test_target_with_epg_options(true, true);

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(xml.contains(r#"<channel id="example.channel">"#), "XMLTV output: {xml}");
        assert!(xml.contains(
            r#"<programme start="19700101000140 +0000" stop="19700101000320 +0000" channel="example.channel">"#
        ));
        assert!(xml.contains("<display-name>café network &amp; &lt;hd&gt;</display-name>"));
        assert!(xml.contains("<title>News &amp; Updates</title>"));
        assert!(xml.contains("<desc>Keep &lt;Case&gt;</desc>"));
        assert!(!xml.contains("<title>news &amp; updates</title>"));
        assert!(xml.contains(r#"<category lang="en">News &amp; Analysis</category>"#));
        assert!(xml.contains("<category>Sports</category>"));
        assert!(xml.contains(r#"<icon src="https://8.8.8.8/programme.jpg"/>"#));
        assert!(xml.contains("<live/>"));
        assert!(xml.contains("<new/>"));

        let title_pos = xml.find("<title>News").expect("title position");
        let desc_pos = xml.find("<desc>Keep").expect("desc position");
        let first_category_pos = xml.find("<category lang=\"en\">News").expect("first category position");
        let second_category_pos = xml.find("<category>Sports").expect("second category position");
        let live_pos = xml.find("<live/>").expect("live position");
        let new_pos = xml.find("<new/>").expect("new position");
        assert!(title_pos < desc_pos);
        assert!(desc_pos < first_category_pos);
        assert!(first_category_pos < second_category_pos);
        assert!(second_category_pos < live_pos);
        assert!(live_pos < new_pos);
    }

    #[tokio::test]
    async fn xmltv_output_strips_xml_illegal_control_characters() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        let mut programme = EpgProgramme::new_all(
            100,
            200,
            "chan.one".intern(),
            Some("A\u{1}B".intern()),
            Some("D\u{0}esc".intern()),
            None,
        );
        programme.sub_title = Some("S\u{8}ub".intern());
        programme.categories = vec![EpgCategory { value: "C\u{b}at".intern(), lang: Some("e\u{1}n".intern()) }];
        programme.episode_nums =
            vec![EpgEpisodeNum { system: Some("sys\u{1}tem".intern()), value: "1\u{1f}.0".intern() }];
        programme.icon = Some("https://8.8.8.8/i\u{1}con.png".intern());
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "chan.one".intern(),
                title: Some("N\u{1}ame".intern()),
                icon: None,
                programmes: vec![programme],
            },
        );
        let app_state = test_app_state();
        let target = test_target_with_epg_options(false, false);

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(xml.contains("<title>AB</title>"), "XMLTV output: {xml}");
        assert!(xml.contains("<desc>Desc</desc>"), "XMLTV output: {xml}");
        assert!(xml.contains("<sub-title>Sub</sub-title>"), "XMLTV output: {xml}");
        assert!(xml.contains("<category lang=\"en\">Cat</category>"), "XMLTV output: {xml}");
        assert!(xml.contains("<episode-num system=\"system\">1.0</episode-num>"), "XMLTV output: {xml}");
        assert!(xml.contains("<display-name>Name</display-name>"), "XMLTV output: {xml}");
        assert!(xml.contains(r#"<icon src="https://8.8.8.8/icon.png"/>"#), "XMLTV output: {xml}");
        assert!(
            !xml.chars().any(|ch| matches!(ch, '\u{0}'..='\u{8}' | '\u{b}'..='\u{c}' | '\u{e}'..='\u{1f}')),
            "no XML 1.0-illegal character remains: {xml}"
        );

        let mut reader = quick_xml::Reader::from_str(&xml);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(err) => panic!("sanitized guide must parse: {err}"),
            }
        }
    }

    #[tokio::test]
    async fn xmltv_output_preserves_sub_title_and_episode_nums_order_and_escaping() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");

        let mut p1 = EpgProgramme::new_all(
            100,
            200,
            "chan1".intern(),
            Some("Show & Tell".intern()),
            Some("A & B description".intern()),
            None,
        );
        p1.sub_title = Some("Part & Parcel".intern());
        p1.categories = vec![EpgCategory { value: "Drama & Action".intern(), lang: None }];
        p1.icon = Some("https://8.8.8.8/show.jpg".intern());
        p1.episode_nums = vec![
            EpgEpisodeNum { system: Some("xmltv_ns".intern()), value: "1 . 4 .".intern() },
            EpgEpisodeNum { system: Some("onscreen".intern()), value: "S02 & E05".intern() },
            EpgEpisodeNum { system: None, value: "ep & 3".intern() },
        ];
        p1.is_live = true;
        p1.is_new = true;
        p1.previously_shown = true;

        let p2 = EpgProgramme::new_all(200, 300, "chan1".intern(), Some("Other Show".intern()), None, None);

        let mut p3 = EpgProgramme::new_all(100, 200, "chan2".intern(), Some("Channel 2 Show".intern()), None, None);
        p3.sub_title = Some("Chan 2 Sub & More".intern());
        p3.episode_nums = vec![EpgEpisodeNum { system: Some("sys & one".intern()), value: "val & 1".intern() }];

        write_test_epg_channels(
            &epg_path,
            [
                EpgChannel {
                    id: "chan1".intern(),
                    title: Some("Channel One".intern()),
                    icon: None,
                    programmes: vec![p1, p2],
                },
                EpgChannel {
                    id: "chan2".intern(),
                    title: Some("Channel Two".intern()),
                    icon: None,
                    programmes: vec![p3],
                },
            ],
        );

        let app_state = test_app_state();
        let target = test_target_with_epg_options(false, false);

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        // Verify Programme 1 contents and escaping
        assert!(xml.contains("<title>Show &amp; Tell</title>"), "XMLTV output: {xml}");
        assert!(xml.contains("<sub-title>Part &amp; Parcel</sub-title>"));
        assert!(xml.contains("<desc>A &amp; B description</desc>"));
        assert!(xml.contains("<category>Drama &amp; Action</category>"));
        assert!(xml.contains(r#"<icon src="https://8.8.8.8/show.jpg"/>"#));
        assert!(xml.contains(r#"<episode-num system="xmltv_ns">1 . 4 .</episode-num>"#));
        assert!(xml.contains(r#"<episode-num system="onscreen">S02 &amp; E05</episode-num>"#));
        assert!(xml.contains("<episode-num>ep &amp; 3</episode-num>"));
        assert!(xml.contains("<live/>"));
        assert!(xml.contains("<new/>"));

        // Verify Programme 1 child order, including previously-shown before new.
        let title_pos = xml.find("<title>Show &amp; Tell</title>").expect("title pos");
        let sub_title_pos = xml.find("<sub-title>Part &amp; Parcel</sub-title>").expect("sub-title pos");
        let desc_pos = xml.find("<desc>A &amp; B description</desc>").expect("desc pos");
        let cat_pos = xml.find("<category>Drama &amp; Action</category>").expect("category pos");
        let icon_pos = xml.find(r#"<icon src="https://8.8.8.8/show.jpg"/>"#).expect("icon pos");
        let ep1_pos = xml.find(r#"<episode-num system="xmltv_ns">1 . 4 .</episode-num>"#).expect("ep1 pos");
        let ep2_pos = xml.find(r#"<episode-num system="onscreen">S02 &amp; E05</episode-num>"#).expect("ep2 pos");
        let ep3_pos = xml.find("<episode-num>ep &amp; 3</episode-num>").expect("ep3 pos");
        let repeat_pos = xml.find("<previously-shown/>").expect("previously-shown pos");
        let live_pos = xml.find("<live/>").expect("live pos");
        let new_pos = xml.find("<new/>").expect("new pos");

        assert!(title_pos < sub_title_pos);
        assert!(sub_title_pos < desc_pos);
        assert!(desc_pos < cat_pos);
        assert!(cat_pos < icon_pos);
        assert!(icon_pos < ep1_pos);
        assert!(ep1_pos < ep2_pos);
        assert!(ep2_pos < ep3_pos);
        assert!(ep3_pos < repeat_pos);
        assert!(repeat_pos < live_pos);
        assert!(live_pos < new_pos);

        // Verify Programme 3 (under Channel 2) has its own elements with attributes escaped
        let p3_title_pos = xml.find("<title>Channel 2 Show</title>").expect("p3 title pos");
        let p3_sub_pos = xml.find("<sub-title>Chan 2 Sub &amp; More</sub-title>").expect("p3 sub-title pos");
        let p3_ep_pos =
            xml.find(r#"<episode-num system="sys &amp; one">val &amp; 1</episode-num>"#).expect("p3 ep pos");
        assert!(p3_title_pos < p3_sub_pos);
        assert!(p3_sub_pos < p3_ep_pos);

        // Programme 2 has none of the optional metadata under test.
        let p2_title_pos = xml.find("<title>Other Show</title>").expect("p2 title pos");
        let p2_end_pos = xml[p2_title_pos..].find("</programme>").expect("p2 end pos") + p2_title_pos;
        let p2_xml = &xml[p2_title_pos..p2_end_pos];
        assert!(!p2_xml.contains("sub-title"));
        assert!(!p2_xml.contains("episode-num"));
        assert!(!p2_xml.contains("previously-shown"));
    }

    /// Icon output for tests. Destination verdicts come from the process-wide memo, so the icons used
    /// here are IP literals that are decided without resolving a name.
    fn icon_output<'a>(options: &'a EpgProcessingOptions, base_url: Option<&'a str>) -> EpgIconOutput<'a> {
        EpgIconOutput { options, base_url, catalogue: None }
    }

    #[tokio::test]
    async fn programme_metadata_writer_propagates_io_errors() {
        let mut programme = EpgProgramme::new(100, 200, "channel".intern());
        programme.categories = vec![EpgCategory { value: "Sports".intern(), lang: None }];
        let mut writer = quick_xml::Writer::new(ErroringWriter);
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };

        assert!(write_broadcast_content(&mut writer, &programme, &icon_output(&options, None)).await.is_err());
    }

    #[tokio::test]
    async fn programme_write_failure_closes_the_schedule_queue() {
        let mut channel = EpgChannel::new("channel".intern());
        let mut first = EpgProgramme::new(100, 200, Arc::clone(&channel.id));
        first.categories.push(EpgCategory { value: "x".repeat(1024).into(), lang: None });
        channel.programmes = vec![first, EpgProgramme::new(200, 300, Arc::clone(&channel.id))];
        let (tx, channels) = tokio::sync::mpsc::channel(1);
        tx.try_send(channel).unwrap();

        // The opening tags fit in the buffer. Writing the category text forces the I/O error.
        let mut writer = quick_xml::Writer::new(tokio::io::BufWriter::with_capacity(256, ErroringWriter));
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::document::write_programmes(
                &mut writer,
                channels,
                &super::XtreamGuideMovies::default(),
                &options.time_shift,
                &icon_output(&options, None),
            ),
        )
        .await
        .expect("writer waited for another channel after I/O failed");
        assert!(matches!(result, Err(quick_xml::Error::Io(err)) if err.kind() == io::ErrorKind::ConnectionReset));
        assert!(tx.is_closed());
        assert!(writer.into_inner().buffer().ends_with(b"<category>"), "unexpected writes after the failed category");
    }

    #[tokio::test]
    async fn programme_metadata_writer_uses_rewritten_icon_url() -> Result<(), Box<dyn std::error::Error>> {
        let secret = [7; 16];
        let options =
            EpgProcessingOptions { rewrite_urls: true, time_shift: EpgTimeShift::None, encrypt_secret: secret };
        let base_url = "http://localhost/epg/user/password";
        let original_url = "https://example.com/programme.jpg";
        let mut programme = EpgProgramme::new(100, 200, "channel".intern());
        programme.icon = Some(original_url.intern());
        let mut writer = quick_xml::Writer::new(Vec::new());
        write_broadcast_content(&mut writer, &programme, &icon_output(&options, Some(base_url))).await?;
        let xml = String::from_utf8(writer.into_inner())?;
        let resource = xml
            .strip_prefix(&format!(r#"<icon src="{base_url}/"#))
            .and_then(|value| value.strip_suffix(r#""/>"#))
            .unwrap_or_default();

        assert_eq!(decode_xmltv_resource_url(&secret, resource)?, original_url);
        Ok(())
    }

    #[tokio::test]
    async fn xmltv_icon_output_keeps_public_url_and_proxies_private_url() -> Result<(), Box<dyn std::error::Error>> {
        let secret = [9; 16];
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: secret };
        let base = "https://user.example/resource/epg/user/password";

        let public = icon_output(&options, Some(base)).url("https://8.8.8.8/icon.png").await;
        assert_eq!(public.as_deref(), Some("https://8.8.8.8/icon.png"));

        for private_url in ["http://10.0.0.1/icon.png", "http://192.168.1.20/icon.png", "http://[fd00::1]/icon.png"] {
            let rewritten = icon_output(&options, Some(base)).url(private_url).await;
            let rewritten = rewritten.expect("private icon is proxied");
            let encoded = rewritten.strip_prefix(&format!("{base}/")).expect("user server URL");
            assert_eq!(decode_xmltv_resource_url(&secret, encoded)?, private_url);
            assert!(!rewritten.contains("10.0.0.1") && !rewritten.contains("192.168.1.20"), "{rewritten}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn xmltv_icon_output_drops_destinations_that_are_never_usable() {
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [9; 16] };
        let base = "https://user.example/resource/epg/user/password";

        for unusable in [
            "http://127.0.0.1/icon.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/icon.png",
            "http://0.0.0.0/icon.png",
            "ftp://example.com/icon.png",
            "/local/icon.png",
        ] {
            assert!(
                icon_output(&options, Some(base)).url(unusable).await.is_none(),
                "icon must be dropped: {unusable}"
            );
        }
    }

    #[tokio::test]
    async fn xmltv_icon_output_never_writes_a_private_url_without_client_base_url() {
        let private_url = "http://192.168.1.20/icon.png";
        let rewrite_mode =
            EpgProcessingOptions { rewrite_urls: true, time_shift: EpgTimeShift::None, encrypt_secret: [9; 16] };
        let redirect_mode =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [9; 16] };

        assert!(icon_output(&rewrite_mode, None).url(private_url).await.is_none());
        assert!(icon_output(&redirect_mode, None).url(private_url).await.is_none());
    }

    #[tokio::test]
    async fn xmltv_icon_output_proxies_public_url_in_reverse_mode() {
        let options =
            EpgProcessingOptions { rewrite_urls: true, time_shift: EpgTimeShift::None, encrypt_secret: [9; 16] };
        let rewritten = icon_output(&options, Some("https://user.example/resource/epg/user/password"))
            .url("https://8.8.8.8/icon.png")
            .await;

        let rewritten = rewritten.expect("public icon is proxied in reverse mode");
        assert!(rewritten.starts_with("https://user.example/resource/epg/user/password/"));
        assert!(!rewritten.contains("8.8.8.8"), "{rewritten}");
    }

    #[test]
    fn epg_channel_resource_rewrite_wraps_channel_and_programme_icons() {
        let secret = [7u8; 16];
        let base = "/api/v1/playlist/resource";
        let icon_url = "http://192.168.1.20/programme.png";
        let mut programme_with_icon = EpgProgramme::new(100, 200, "example.channel".intern());
        programme_with_icon.icon = Some(icon_url.intern());

        let channel = EpgChannel {
            id: "example.channel".intern(),
            title: None,
            icon: None,
            programmes: vec![programme_with_icon, EpgProgramme::new(200, 300, "example.channel".intern())],
        };

        let rewritten = rewrite_epg_channel_resource_url(&secret, base, channel);

        let programme_icon = rewritten.programmes[0].icon.as_deref().expect("programme icon is wrapped");
        assert!(programme_icon.starts_with(base), "{programme_icon}");
        assert!(!programme_icon.contains("192.168.1.20"), "{programme_icon}");
        assert!(programme_icon.ends_with(&seal_web_ui_resource_url(&secret, icon_url)), "{programme_icon}");
        assert!(rewritten.programmes[1].icon.is_none());
        assert!(rewritten.icon.is_none(), "a channel without an icon stays without one");
    }

    #[tokio::test]
    async fn xmltv_icon_output_never_contains_a_private_icon_destination() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        let mut programme = EpgProgramme::new(100, 200, "example.channel".intern());
        programme.icon = Some("http://10.0.0.1/programme.png".intern());
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "example.channel".intern(),
                title: Some("Example Network".intern()),
                icon: Some("http://10.0.0.1/channel.png".intern()),
                programmes: vec![programme],
            },
        );
        let app_state = test_app_state();
        let target = Arc::new(test_target_with_epg_options(true, true));

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(!xml.contains("10.0.0.1"), "internal destination leaked into XMLTV output: {xml}");
        assert!(!xml.contains("<icon"), "an icon that cannot be proxied client-visibly has to be dropped: {xml}");
    }

    #[test]
    fn xmltv_resource_token_rejects_legacy_modified_and_foreign_values() -> Result<(), Box<dyn std::error::Error>> {
        let secret = [9; 16];
        let icon_url = "http://10.0.0.1/icon.png";

        let legacy = obscure_text(&secret, icon_url)?;
        assert!(decode_xmltv_resource_url(&secret, &legacy).is_err(), "legacy obfuscation must be rejected");

        let mut authenticated = encode_xmltv_resource_url(&secret, icon_url)?;
        authenticated.replace_range(4..5, if &authenticated[4..5] == "A" { "B" } else { "A" });
        assert!(decode_xmltv_resource_url(&secret, &authenticated).is_err(), "tampered token must be rejected");

        let foreign_domain = obscure_authenticated_bytes(&secret, b"tuliprox.other.domain.v1", icon_url.as_bytes())?;
        assert!(
            decode_xmltv_resource_url(&secret, &foreign_domain).is_err(),
            "a token of another domain must not decode"
        );

        let other_secret = encode_xmltv_resource_url(&[8; 16], icon_url)?;
        assert!(decode_xmltv_resource_url(&secret, &other_secret).is_err(), "a foreign secret must be rejected");

        assert_eq!(decode_xmltv_resource_url(&secret, &encode_xmltv_resource_url(&secret, icon_url)?)?, icon_url);
        Ok(())
    }

    #[tokio::test]
    async fn xmltv_output_preserves_ids_and_display_names_when_options_are_disabled() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "Example.Channel".intern(),
                title: Some("MixedCase Network".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new(100, 200, "different.source.case".intern())],
            },
        );
        let app_state = test_app_state();
        let target = Arc::new(test_target_with_xtream_only());

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(xml.contains(r#"<channel id="Example.Channel">"#));
        assert!(xml.contains(r#"channel="Example.Channel""#));
        assert!(xml.contains("<display-name>MixedCase Network</display-name>"));
    }

    #[tokio::test]
    async fn xmltv_output_preserves_legacy_mixed_case_key_order_when_options_are_disabled() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        write_test_epg_channels(
            &epg_path,
            [
                EpgChannel {
                    id: "Z.Channel".intern(),
                    title: Some("First Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(100, 200, "Z.Channel".intern())],
                },
                EpgChannel {
                    id: "a.channel".intern(),
                    title: Some("Second Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(100, 200, "a.channel".intern())],
                },
            ],
        );
        let app_state = test_app_state();
        let target = Arc::new(test_target_with_xtream_only());

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;
        let first_position = xml.find(r#"<channel id="Z.Channel">"#).expect("first channel should exist");
        let second_position = xml.find(r#"<channel id="a.channel">"#).expect("second channel should exist");

        assert!(first_position < second_position, "XMLTV output should preserve legacy key order: {xml}");
    }

    #[tokio::test]
    async fn xmltv_output_lowercases_only_display_name_when_id_option_is_disabled() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "Example.Channel".intern(),
                title: Some("CAFÉ NETWORK".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new_all(
                    100,
                    200,
                    "Example.Channel".intern(),
                    Some("MixedCase Programme".intern()),
                    Some("Keep <Case>".intern()),
                    None,
                )],
            },
        );
        let app_state = test_app_state();
        let target = test_target_with_epg_options(false, true);

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(xml.contains(r#"<channel id="Example.Channel">"#));
        assert!(xml.contains(r#"channel="Example.Channel""#));
        assert!(xml.contains("<display-name>café network</display-name>"));
        assert!(xml.contains("<title>MixedCase Programme</title>"));
        assert!(xml.contains("<desc>Keep &lt;Case&gt;</desc>"));
    }

    #[tokio::test]
    async fn xmltv_output_lowercases_only_ids_when_display_name_option_is_disabled() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "example.channel".intern(),
                title: Some("MixedCase Network".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new_all(
                    100,
                    200,
                    "example.channel".intern(),
                    Some("MixedCase Programme".intern()),
                    Some("Keep <Case>".intern()),
                    None,
                )],
            },
        );
        let app_state = test_app_state();
        let target = test_target_with_epg_options(true, false);

        let response = serve_xtream_test_guide(&app_state, &epg_path, &target).await;
        let xml = response_body_text(response).await;

        assert!(xml.contains(r#"<channel id="example.channel">"#));
        assert!(xml.contains(r#"channel="example.channel""#));
        assert!(xml.contains("<display-name>MixedCase Network</display-name>"));
        assert!(xml.contains("<title>MixedCase Programme</title>"));
        assert!(xml.contains("<desc>Keep &lt;Case&gt;</desc>"));
    }

    #[tokio::test]
    async fn short_epg_uses_target_output_case_for_legacy_and_lowercase_storage_keys() {
        let dir = tempdir().expect("temp dir");
        let lowercase_epg_path = dir.path().join("lowercase-epg.db");
        let legacy_epg_path = dir.path().join("legacy-epg.db");
        let now = chrono::Utc::now().timestamp();
        write_test_epg_db(
            &lowercase_epg_path,
            EpgChannel {
                id: "example.channel".intern(),
                title: Some("Sample Network".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new_all(
                    now - 60,
                    now + 3600,
                    "example.channel".intern(),
                    Some("Current".intern()),
                    None,
                    None,
                )],
            },
        );
        write_test_epg_db(
            &legacy_epg_path,
            EpgChannel {
                id: "Example.Channel".intern(),
                title: Some("Legacy Network".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new_all(
                    now - 60,
                    now + 3600,
                    "Example.Channel".intern(),
                    Some("Legacy Current".intern()),
                    None,
                    None,
                )],
            },
        );
        let legacy_db_before = fs::read(&legacy_epg_path).expect("legacy EPG DB should be readable");
        let app_state = test_app_state();
        let target = test_target_with_epg_options(true, false);
        let request_id = "Example.Channel".intern();

        let response = serve_local_epg(
            &app_state,
            &lowercase_epg_path,
            &ProxyUserCredentials::default(),
            &target,
            &request_id,
            &"42".intern(),
            4,
            LocalGuideArchive::ProviderShort(false),
        )
        .await;
        let body = response_body_text(response).await;
        let result = serde_json::from_str::<shared::model::ShortEpgResultDto>(&body)
            .expect("short EPG response should deserialize");

        assert_eq!(result.epg_listings.len(), 1);
        assert_eq!(result.epg_listings[0].epg_id.as_ref(), "example.channel");
        assert_eq!(result.epg_listings[0].channel_id.as_ref(), "example.channel");

        let disabled_target = Arc::new(test_target_with_xtream_only());
        let disabled_response = serve_local_epg(
            &app_state,
            &legacy_epg_path,
            &ProxyUserCredentials::default(),
            &disabled_target,
            &request_id,
            &"42".intern(),
            4,
            LocalGuideArchive::ProviderShort(false),
        )
        .await;
        let disabled_body = response_body_text(disabled_response).await;
        let disabled_result = serde_json::from_str::<shared::model::ShortEpgResultDto>(&disabled_body)
            .expect("disabled short EPG response should deserialize");
        assert_eq!(disabled_result.epg_listings.len(), 1);
        assert_eq!(disabled_result.epg_listings[0].epg_id.as_ref(), "Example.Channel");
        assert_eq!(disabled_result.epg_listings[0].channel_id.as_ref(), "Example.Channel");
        assert_eq!(
            fs::read(&legacy_epg_path).expect("legacy EPG DB should remain readable"),
            legacy_db_before,
            "serving a legacy EPG DB must not rewrite its key schema"
        );
    }

    #[tokio::test]
    async fn stream_epg_lowercase_mode_deduplicates_case_variants_and_keeps_first_reference() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("epg.db");
        let first_reference = 1_700_000_000;
        write_test_epg_db(
            &epg_path,
            EpgChannel {
                id: "example.channel".intern(),
                title: Some("Sample Network".intern()),
                icon: None,
                programmes: vec![EpgProgramme::new_all(
                    first_reference - 60,
                    first_reference + 60,
                    "example.channel".intern(),
                    Some("First Window".intern()),
                    None,
                    None,
                )],
            },
        );
        let app_state = test_app_state();
        let target = test_target_with_epg_options(true, false);
        let items = [
            stream_epg_item("Example.Channel", Some(target.id), Some(first_reference)),
            stream_epg_item("example.CHANNEL", Some(target.id), Some(first_reference + 7 * 24 * 3600)),
        ];
        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::LowercaseAscii);

        let response =
            serve_stream_epg(&app_state, &ProxyUserCredentials::default(), &target, &epg_path, prepared).await;

        assert_eq!(response.entries.len(), 1);
        assert_eq!(response.entries[0].epg_channel_id, "example.channel");
        assert_eq!(response.entries[0].programmes.len(), 1);
        assert_eq!(response.entries[0].programmes[0].title, "First Window");
    }

    #[tokio::test]
    async fn stream_epg_preserve_mode_keeps_case_distinct_legacy_entries() {
        let dir = tempdir().expect("temp dir");
        let epg_path = dir.path().join("legacy-epg.db");
        let first_reference = 1_700_000_000;
        let second_reference = first_reference + 7 * 24 * 3600;
        write_test_epg_channels(
            &epg_path,
            [
                EpgChannel {
                    id: "Example.Channel".intern(),
                    title: Some("First Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new_all(
                        first_reference - 60,
                        first_reference + 60,
                        "Example.Channel".intern(),
                        Some("First Window".intern()),
                        None,
                        None,
                    )],
                },
                EpgChannel {
                    id: "example.CHANNEL".intern(),
                    title: Some("Second Network".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new_all(
                        second_reference - 60,
                        second_reference + 60,
                        "example.CHANNEL".intern(),
                        Some("Second Window".intern()),
                        None,
                        None,
                    )],
                },
            ],
        );
        let app_state = test_app_state();
        let target = Arc::new(test_target_with_xtream_only());
        let items = [
            stream_epg_item("Example.Channel", Some(target.id), Some(first_reference)),
            stream_epg_item("example.CHANNEL", Some(target.id), Some(second_reference)),
        ];
        let prepared = prepare_stream_epg_request(&items, EpgIdOutputCase::Preserve);

        let response =
            serve_stream_epg(&app_state, &ProxyUserCredentials::default(), &target, &epg_path, prepared).await;

        assert_eq!(response.entries.len(), 2);
        assert_eq!(response.entries[0].epg_channel_id, "Example.Channel");
        assert_eq!(response.entries[0].programmes.len(), 1);
        assert_eq!(response.entries[0].programmes[0].title, "First Window");
        assert_eq!(response.entries[1].epg_channel_id, "example.CHANNEL");
        assert_eq!(response.entries[1].programmes.len(), 1);
        assert_eq!(response.entries[1].programmes[0].title, "Second Window");
    }

    fn sample_channel(icon: Option<&str>) -> EpgChannel {
        EpgChannel {
            id: "channel-1".intern(),
            title: Some("Channel".intern()),
            icon: icon.map(Internable::intern),
            programmes: Vec::new(),
        }
    }

    #[test]
    fn rewrite_epg_channel_resource_url_wraps_external_icon() {
        let secret = [9u8; 16];
        let resource_url = "/api/v1/playlist/resource";
        let channel = sample_channel(Some("https://cdn.example.com/logo.png"));

        let rewritten = rewrite_epg_channel_resource_url(&secret, resource_url, channel);

        assert_eq!(
            rewritten.icon.as_deref(),
            Some(
                concat_path(resource_url, &seal_web_ui_resource_url(&secret, "https://cdn.example.com/logo.png"))
                    .as_str()
            )
        );
    }

    #[test]
    fn rewrite_epg_channel_resource_url_keeps_internal_path() {
        let secret = [9u8; 16];
        let resource_url = "/api/v1/playlist/resource";
        let channel = sample_channel(Some("/api/v1/library/thumbnail/test"));

        let rewritten = rewrite_epg_channel_resource_url(&secret, resource_url, channel);

        assert_eq!(rewritten.icon.as_deref(), Some("/api/v1/library/thumbnail/test"));
    }

    #[test]
    fn programme_display_times_keeps_zone_epochs_and_falls_back_to_utc_as_a_pair() {
        let zone = EpgTimeShift::TimeZone(chrono_tz::Europe::Madrid);
        let mut programme = EpgProgramme::new(60, 120, "channel".intern());
        assert_eq!(
            super::programme_display_times(&programme, &zone),
            ("1970-01-01 01:01:00".into(), "1970-01-01 01:02:00".into(), 60, 120),
        );

        programme.stop = i64::MAX;
        assert_eq!(
            super::programme_display_times(&programme, &zone),
            ("1970-01-01 00:01:00".into(), String::new(), 60, i64::MAX),
        );
    }

    #[test]
    fn stream_epg_programmes_for_channel_filters_using_shifted_fixed_times() {
        let window_start = 10_000;
        let window_end = window_start + 8 * 3600;
        let epg_processing_options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::Fixed(120), encrypt_secret: [0; 16] };
        let programmes = vec![
            EpgProgramme::new_all(
                window_start - 7_300,
                window_start - 100,
                "channel-1".intern(),
                Some("Shifted Into Window".intern()),
                None,
                None,
            ),
            EpgProgramme::new_all(
                window_start + 60,
                window_start + 600,
                "channel-1".intern(),
                Some("Already In Window".intern()),
                None,
                None,
            ),
            EpgProgramme::new_all(
                window_end + 60,
                window_end + 600,
                "channel-1".intern(),
                Some("Still Outside Window".intern()),
                None,
                None,
            ),
        ];

        let filtered =
            stream_epg_programmes_for_channel(&programmes, &epg_processing_options, window_start, window_end);

        assert_eq!(
            filtered.iter().map(|programme| programme.title.as_str()).collect::<Vec<_>>(),
            vec!["Already In Window"]
        );
        assert_eq!(filtered[0].start_timestamp, window_start + 7_260);
        assert_eq!(filtered[0].stop_timestamp, window_start + 7_800);
    }

    #[tokio::test]
    async fn serve_epg_web_ui_preserves_sorted_index_order() {
        let dir = tempfile::TempDir::new().expect("create temp dir");
        let epg_path = dir.path().join("epg.db");

        let epg = Epg {
            priority: 0,
            logo_override: false,
            attributes: None,
            children: vec![
                Arc::new(EpgChannel {
                    id: "Z.Channel".intern(),
                    title: Some("Z Channel".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "Z.Channel".intern())],
                }),
                Arc::new(EpgChannel {
                    id: "a.channel".intern(),
                    title: Some("A Channel".intern()),
                    icon: None,
                    programmes: vec![EpgProgramme::new(10, 20, "a.channel".intern())],
                }),
            ],
            channel_sources: None,
            input_name: None,
            generated: std::sync::Arc::default(),
        };

        // In playlist order: "a.channel" is ordinal 1, "Z.Channel" is ordinal 2
        let mut order_map = HashMap::new();
        order_map.insert("a.channel".intern(), 1u64);
        order_map.insert("Z.Channel".intern(), 2u64);

        epg_write_file(
            "test-target",
            &epg,
            &epg_path,
            &HashMap::<Arc<str>, Arc<str>>::new(),
            Some(&order_map),
            &EpgOutputOptions::default(),
        )
        .expect("write EPG database with sorted index");

        let config = test_config_with_storage(dir.path().to_string_lossy().as_ref());
        let app_state = create_test_app_state(config);
        let target = Arc::new(test_target_with_xtream_and_m3u());

        let response = serve_epg_web_ui(&app_state, None, &epg_path, &target).await;
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("read web UI response body");
        let channels: Vec<EpgChannel> = serde_json::from_slice(&body).expect("parse JSON response");

        assert_eq!(
            channels.iter().map(|c| c.id.as_ref()).collect::<Vec<_>>(),
            vec!["a.channel", "Z.Channel"],
            "serve_epg_web_ui must stream channels in sorted index order"
        );
    }

    fn catchup_table_channel() -> EpgChannel {
        EpgChannel {
            id: "ch".intern(),
            title: None,
            icon: None,
            programmes: vec![
                EpgProgramme::new(1_000, 2_000, "ch".intern()),
                EpgProgramme::new(90_000, 95_000, "ch".intern()),
                EpgProgramme::new(95_000, 100_500, "ch".intern()),
                EpgProgramme::new(100_500, 101_000, "ch".intern()),
                EpgProgramme::new(101_000, 102_000, "ch".intern()),
            ],
        }
    }

    fn catchup_table_rows(archive_days: Option<u32>, limit: u32) -> Vec<(String, Option<u8>, Option<u8>)> {
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };
        build_catchup_table(
            &catchup_table_channel(),
            &"7".intern(),
            &"ch".intern(),
            &options,
            super::TableArchive::Provider(archive_days),
            limit,
            100_000,
        )
        .epg_listings
        .into_iter()
        .map(|entry| (entry.start_timestamp, entry.now_playing, entry.has_archive))
        .collect()
    }

    #[test]
    fn catchup_table_starts_at_archive_window_and_marks_ended_programmes() {
        // now = 100_000, one day archive: window starts at 13_600, so the programme ending at 2_000 is gone.
        let rows = catchup_table_rows(Some(1), 0);
        assert_eq!(
            rows,
            vec![
                ("90000".to_string(), Some(0), Some(1)),
                ("95000".to_string(), Some(1), Some(0)),
                ("100500".to_string(), Some(0), Some(0)),
                ("101000".to_string(), Some(0), Some(0)),
            ]
        );
    }

    #[test]
    fn catchup_table_without_archive_starts_at_current_programme() {
        let rows = catchup_table_rows(None, 0);
        assert_eq!(
            rows,
            vec![
                ("95000".to_string(), Some(1), Some(0)),
                ("100500".to_string(), Some(0), Some(0)),
                ("101000".to_string(), Some(0), Some(0)),
            ]
        );
        assert_eq!(catchup_table_rows(Some(0), 0), rows);
    }

    #[test]
    fn catchup_table_without_archive_skips_programme_ending_now() {
        let channel = EpgChannel {
            id: "ch".intern(),
            title: None,
            icon: None,
            programmes: vec![
                EpgProgramme::new(99_000, 100_000, "ch".intern()),
                EpgProgramme::new(100_000, 101_000, "ch".intern()),
            ],
        };
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };
        let rows: Vec<_> = build_catchup_table(
            &channel,
            &"7".intern(),
            &"ch".intern(),
            &options,
            super::TableArchive::Provider(None),
            1,
            100_000,
        )
        .epg_listings
        .into_iter()
        .map(|entry| (entry.start_timestamp, entry.now_playing))
        .collect();
        assert_eq!(rows, vec![("100000".to_string(), Some(1))]);

        // The archive window keeps its inclusive start: a programme ending exactly there stays listed.
        let rows: Vec<_> = build_catchup_table(
            &channel,
            &"7".intern(),
            &"ch".intern(),
            &options,
            super::TableArchive::Provider(Some(1)),
            0,
            100_000 + 86_400,
        )
        .epg_listings
        .into_iter()
        .map(|entry| entry.start_timestamp)
        .collect();
        assert_eq!(rows, vec!["99000".to_string(), "100000".to_string()]);
    }

    #[test]
    fn catchup_table_limit_caps_entries_from_window_start() {
        let rows = catchup_table_rows(Some(1), 2);
        assert_eq!(rows, vec![("90000".to_string(), Some(0), Some(1)), ("95000".to_string(), Some(1), Some(0))]);
    }

    #[test]
    fn catchup_table_entries_carry_stream_and_channel_ids() {
        let options =
            EpgProcessingOptions { rewrite_urls: false, time_shift: EpgTimeShift::None, encrypt_secret: [0; 16] };
        let table = build_catchup_table(
            &catchup_table_channel(),
            &"7".intern(),
            &"ch".intern(),
            &options,
            super::TableArchive::Provider(None),
            1,
            100_000,
        );
        let json = serde_json::to_value(&table).expect("serialize catch-up table");
        assert_eq!(json["epg_listings"][0]["id"], "7");
        assert_eq!(json["epg_listings"][0]["stream_id"], "7");
        assert_eq!(json["epg_listings"][0]["epg_id"], "ch");
        assert_eq!(json["epg_listings"][0]["now_playing"], 1);
        assert_eq!(json["epg_listings"][0]["has_archive"], 0);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn broadcast_guide_answers_304_and_the_xtream_guide_gets_no_tag() {
        use super::{xmltv_api, ListRequest};
        use crate::{
            api::model::UserApiRequest,
            auth::Fingerprint,
            model::{ApiProxyConfig, ConfigInput, ConfigSource, SourcesConfig},
            repository::{
                m3u_get_epg_file_path_for_target, xtream_get_epg_file_path_for_target, xtream_get_storage_path,
            },
        };
        use axum::{
            http::{header, HeaderMap, HeaderValue, StatusCode},
            response::IntoResponse,
        };
        use shared::model::{
            ApiProxyConfigDto, ApiProxyServerInfoDto, PlayerFeaturesDto, PlayerRecordingLevel, ProxyUserCredentialsDto,
            TargetUserDto,
        };
        use std::time::{Duration, SystemTime};

        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().join("storage");
        let user_config_dir = dir.path().join("user_config");
        std::fs::create_dir_all(&storage_dir).expect("storage dir");
        std::fs::create_dir_all(&user_config_dir).expect("user config dir");
        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            user_config_dir: Some(user_config_dir.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let app_state = create_test_app_state(config);
        let dto = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "http".to_string(),
                host: "127.0.0.1".to_string(),
                port: Some("8901".to_string()),
                timezone: "UTC".to_string(),
                message: "test".to_string(),
                path: None,
            }],
            user: vec![TargetUserDto {
                target: "mixed-target".to_string(),
                credentials: vec![ProxyUserCredentialsDto {
                    username: "alice".to_string(),
                    password: "pass".to_string(),
                    ui_enabled: true,
                    max_connections: 10,
                    player_features: Some(PlayerFeaturesDto {
                        recording: Some(PlayerRecordingLevel::None),
                        ..Default::default()
                    }),
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&dto);
        for target_user in &mut api_proxy.user {
            for credential in &mut target_user.credentials {
                Arc::make_mut(credential).resolve_plan(&std::collections::HashMap::new());
            }
        }
        app_state.app_config.set_api_proxy(api_proxy).expect("api proxy");

        let target = Arc::new(test_target_with_xtream_and_m3u());
        let input = Arc::new(ConfigInput { id: 1, name: "strong".intern(), enabled: true, ..ConfigInput::default() });
        let sources = SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            sources: vec![ConfigSource { inputs: vec![Arc::clone(&input.name)], targets: vec![Arc::clone(&target)] }],
            ..SourcesConfig::default()
        };
        app_state.app_config.sources.store(Arc::new(sources));

        let backdate = |path: &std::path::Path| {
            let file = std::fs::File::options().write(true).open(path).expect("open for times");
            let times = std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(3600));
            file.set_times(times).expect("set times");
        };
        let channel = |title: &str| EpgChannel {
            id: "one.tv".intern(),
            title: Some("One TV".intern()),
            icon: None,
            programmes: vec![EpgProgramme::new_all(100, 200, "one.tv".intern(), Some(title.intern()), None, None)],
        };

        let target_path = crate::repository::get_target_storage_path(&app_state.app_config.config.load(), &target.name)
            .expect("target path");
        std::fs::create_dir_all(&target_path).expect("target dir");
        let m3u_guide = m3u_get_epg_file_path_for_target(&target_path);
        write_test_epg_db(&m3u_guide, channel("Morning News"));
        backdate(&m3u_guide);
        let xtream_storage =
            xtream_get_storage_path(&app_state.app_config.config.load(), &target.name).expect("xtream storage");
        std::fs::create_dir_all(&xtream_storage).expect("xtream storage dir");
        let xtream_guide = xtream_get_epg_file_path_for_target(&xtream_storage);
        write_test_epg_db(&xtream_guide, channel("Morning News"));
        backdate(&xtream_guide);

        let fingerprint =
            || Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), "127.0.0.1:5001".parse().expect("addr"));
        let request = || UserApiRequest {
            username: "alice".to_string(),
            password: "pass".to_string(),
            ..UserApiRequest::default()
        };
        let with_etag = |etag: Option<&str>| {
            let mut headers = HeaderMap::new();
            if let Some(etag) = etag {
                headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(etag).expect("etag header"));
            }
            headers
        };

        let first = xmltv_api(
            &fingerprint(),
            request(),
            Some(TargetType::M3u),
            &app_state,
            &ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&HeaderMap::new())),
        )
        .await
        .into_response();
        assert_eq!(first.status(), StatusCode::OK);
        let etag =
            first.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        assert!(etag.starts_with("W/\"") && etag.ends_with('"'), "{etag}");
        let body = axum::body::to_bytes(first.into_body(), usize::MAX).await.expect("body");
        assert!(String::from_utf8(body.to_vec()).expect("utf8 body").contains("Morning News"));

        let second = xmltv_api(
            &fingerprint(),
            request(),
            Some(TargetType::M3u),
            &app_state,
            &ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&with_etag(Some(&etag)))),
        )
        .await
        .into_response();
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        let empty = axum::body::to_bytes(second.into_body(), usize::MAX).await.expect("body");
        assert_eq!(empty.len(), 0);

        write_test_epg_db(&m3u_guide, channel("Evening News"));
        backdate(&m3u_guide);
        let changed = xmltv_api(
            &fingerprint(),
            request(),
            Some(TargetType::M3u),
            &app_state,
            &ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&with_etag(Some(&etag)))),
        )
        .await
        .into_response();
        assert_eq!(changed.status(), StatusCode::OK);
        let new_etag =
            changed.headers().get(header::ETAG).and_then(|value| value.to_str().ok()).expect("etag header").to_string();
        assert_ne!(new_etag, etag);
        let body = axum::body::to_bytes(changed.into_body(), usize::MAX).await.expect("body");
        assert!(String::from_utf8(body.to_vec()).expect("utf8 body").contains("Evening News"));

        let xtream_view = xmltv_api(
            &fingerprint(),
            request(),
            Some(TargetType::Xtream),
            &app_state,
            &ListRequest::new(&app_state.list_etag, &app_state.app_config, Some(&HeaderMap::new())),
        )
        .await
        .into_response();
        assert_eq!(xtream_view.status(), StatusCode::OK);
        assert_eq!(xtream_view.headers().get(header::ETAG), None);
    }
}
