//! Recordings in the web player. A transport stream file is offered as HLS whose parts are cut from the file on
//! request, other files are played as they are.

use crate::api::{
    endpoints::recording_media_api::{build_response, resolve_for_open, serve_range_parts, ResolvedMedia},
    model::{convert_sound, sound_fits, AppState},
};
use axum::{
    body::Body,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use log::debug;
use shared::{
    defaults::HLS_EXT,
    model::{Claims, WebPlayerClientDto, WebPlayerRefusalDto},
};
use std::{fmt::Write, io::SeekFrom, ops::Range, sync::Arc, time::Duration};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;
use tuliprox_mpegts::file_parts::TsFileParts;

/// How long a part waits for one of the sound conversions the server allows.
const CONVERSION_PATIENCE: Duration = Duration::from_secs(15);
const PRIVATE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "private, no-store");

enum Delivery {
    /// The file itself, with range requests.
    File {
        extension: String,
    },
    Parts {
        plan: TsFileParts,
        convert_sound: bool,
    },
}

/// A recording somebody watches.
pub struct RecordedTitle {
    pub id: String,
    media: ResolvedMedia,
    delivery: Delivery,
}

impl std::fmt::Debug for RecordedTitle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("RecordedTitle").field("id", &self.id).finish_non_exhaustive()
    }
}

impl PartialEq for RecordedTitle {
    fn eq(&self, other: &Self) -> bool { self.id == other.id }
}

impl Eq for RecordedTitle {}

/// Whether the user may still watch the recording, and it is still there.
pub(super) async fn may_watch(app_state: &AppState, claims: &Claims, id: &str) -> bool {
    resolve_for_open(app_state, claims, id, None).await.is_ok()
}

/// How many sound conversions the server allows at once.
pub(super) async fn allowed_conversions(app_state: &AppState) -> usize {
    let allowed = app_state.app_config.config.load().web_player.clone().unwrap_or_default().max_conversions;
    if allowed > 0 && app_state.app_config.is_ffmpeg_available().await {
        usize::from(allowed)
    } else {
        0
    }
}

/// Whether the sound has to be converted for the browser.
fn check_codecs(
    plan: &TsFileParts,
    client: &WebPlayerClientDto,
    conversions: usize,
) -> Result<bool, WebPlayerRefusalDto> {
    let has = |list: &[String], name: &str| list.iter().any(|entry| entry.eq_ignore_ascii_case(name));
    if !client.hls {
        return Err(WebPlayerRefusalDto::UnsupportedContainer);
    }
    if plan.codecs.video.first().is_some_and(|name| !has(&client.video, name)) {
        return Err(WebPlayerRefusalDto::UnsupportedVideo);
    }
    if sound_fits(&plan.codecs.audio, client) {
        return Ok(false);
    }
    if conversions == 0 || !has(&client.audio, "aac") {
        return Err(WebPlayerRefusalDto::UnsupportedAudio);
    }
    Ok(true)
}

fn container_fits(extension: &str, client: &WebPlayerClientDto) -> bool {
    let family = if matches!(extension, "m4v" | "mov") { "mp4" } else { extension };
    client.containers.iter().any(|entry| entry.eq_ignore_ascii_case(family))
}

impl RecordedTitle {
    /// Looks the recording up for a user and picks the way it is played.
    pub(super) async fn open(
        app_state: &AppState,
        claims: &Claims,
        id: &str,
        client: &WebPlayerClientDto,
    ) -> Result<Self, WebPlayerRefusalDto> {
        let media = resolve_for_open(app_state, claims, id, None).await.map_err(|_| WebPlayerRefusalDto::NotFound)?;
        let extension =
            media.path().extension().and_then(|extension| extension.to_str()).unwrap_or_default().to_ascii_lowercase();
        let delivery = match extension.as_str() {
            // Still being written.
            "partial" => return Err(WebPlayerRefusalDto::NotFound),
            "ts" => {
                let (path, stretch) = (media.path().to_path_buf(), media.stretch());
                let plan =
                    tokio::task::spawn_blocking(move || TsFileParts::plan(&mut std::fs::File::open(path)?, stretch))
                        .await
                        .map_err(std::io::Error::other)
                        .flatten()
                        .map_err(|err| {
                            debug!("Web player cannot cut recording {id}: {err}");
                            WebPlayerRefusalDto::UnsupportedContainer
                        })?;
                let convert_sound = check_codecs(&plan, client, allowed_conversions(app_state).await)?;
                Delivery::Parts { plan, convert_sound }
            }
            _ if container_fits(&extension, client) => Delivery::File { extension },
            _ => return Err(WebPlayerRefusalDto::UnsupportedContainer),
        };
        Ok(Self { id: id.to_string(), media, delivery })
    }

    pub(super) fn is_hls(&self) -> bool { matches!(self.delivery, Delivery::Parts { .. }) }

    /// Name of the file the browser asks for first.
    pub(super) fn entry_file(&self) -> String {
        match &self.delivery {
            Delivery::File { extension } => format!("recording.{extension}"),
            Delivery::Parts { .. } => format!("recording{HLS_EXT}"),
        }
    }

    pub(super) async fn respond(
        &self,
        app_state: &Arc<AppState>,
        file: &str,
        headers: &HeaderMap,
        is_head: bool,
    ) -> Response {
        match &self.delivery {
            Delivery::File { extension } => {
                let content_type = if extension == "webm" { "video/webm" } else { "video/mp4" };
                match serve_range_parts(&self.media, headers, false, Some(content_type)).await {
                    Ok((status, mut headers, body)) => {
                        headers.insert(PRIVATE.0, header::HeaderValue::from_static(PRIVATE.1));
                        build_response(status, headers, body)
                    }
                    Err(response) => *response,
                }
            }
            Delivery::Parts { plan, .. } if file.ends_with(HLS_EXT) => {
                ([(header::CONTENT_TYPE, "application/vnd.apple.mpegurl"), PRIVATE], playlist(plan)).into_response()
            }
            Delivery::Parts { plan, convert_sound } => {
                let Some(number) = part_number(file).filter(|number| *number < plan.parts.len()) else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let content_type = (header::CONTENT_TYPE, "video/mp2t");
                if is_head {
                    return [content_type, PRIVATE].into_response();
                }
                match self.part(app_state, plan, number, *convert_sound).await {
                    Ok(body) => ([content_type, PRIVATE], body).into_response(),
                    Err(status) => status.into_response(),
                }
            }
        }
    }

    async fn part(
        &self,
        app_state: &Arc<AppState>,
        plan: &TsFileParts,
        number: usize,
        convert: bool,
    ) -> Result<Body, StatusCode> {
        if !self.media.is_unchanged().await {
            return Err(StatusCode::NOT_FOUND);
        }
        let failed = |err: std::io::Error| {
            debug!("Web player cannot read recording {}: {err}", self.id);
            if err.kind() == std::io::ErrorKind::NotFound {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        let (path, borders) = (self.media.path().to_path_buf(), plan.borders(number).ok_or(StatusCode::NOT_FOUND)?);
        let (file, range): (std::fs::File, Range<u64>) = tokio::task::spawn_blocking(move || {
            let mut file = std::fs::File::open(path)?;
            let range = borders.locate(&mut file)?;
            Ok((file, range))
        })
        .await
        .map_err(std::io::Error::other)
        .flatten()
        .map_err(failed)?;
        let mut file = tokio::fs::File::from_std(file);
        file.seek(SeekFrom::Start(range.start)).await.map_err(failed)?;
        let part = std::io::Cursor::new(plan.header).chain(file.take(range.end - range.start));
        if !convert {
            return Ok(Body::from_stream(ReaderStream::new(part)));
        }
        let max = allowed_conversions(app_state).await;
        let gate = &app_state.player_sessions.conversions;
        let _permit = gate.acquire(max, CONVERSION_PATIENCE).await.ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        convert_sound(part).await.map(Body::from).map_err(|err| {
            debug!("Web player cannot convert the sound of recording {}: {err}", self.id);
            StatusCode::INTERNAL_SERVER_ERROR
        })
    }
}

fn part_number(file: &str) -> Option<usize> { file.strip_prefix("part-")?.strip_suffix(".ts")?.parse().ok() }

fn playlist(plan: &TsFileParts) -> String {
    let longest = plan.parts.iter().map(|part| part.duration.as_millis().div_ceil(1000)).max().unwrap_or(1).max(1);
    let mut text = format!(
        "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{longest}\n#EXT-X-MEDIA-SEQUENCE:0\n\
         #EXT-X-PLAYLIST-TYPE:VOD\n"
    );
    for (number, part) in plan.parts.iter().enumerate() {
        if part.discontinuity {
            text.push_str("#EXT-X-DISCONTINUITY\n");
        }
        let _ = write!(text, "#EXTINF:{:.3},\npart-{number}.ts\n", part.duration.as_secs_f64());
    }
    text.push_str("#EXT-X-ENDLIST\n");
    text
}
