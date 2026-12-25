//! Recordings in the web player. A transport stream file is offered as HLS whose parts are cut from the file on
//! request, other files are played as they are.

use crate::api::{
    auth_middleware::effective_permissions,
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
const CONVERSION_PATIENCE: Duration = Duration::from_secs(8);
const PRIVATE: (header::HeaderName, &str) = (header::CACHE_CONTROL, "private, no-store");

enum Delivery {
    /// The file itself, with range requests.
    File {
        extension: String,
    },
    Parts {
        plan: Box<TsFileParts>,
        convert_sound: bool,
    },
}

/// A recording somebody watches.
pub struct RecordedTitle {
    id: String,
    /// Who opened it.
    claims: Claims,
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
        claims: Claims,
        id: &str,
        client: &WebPlayerClientDto,
    ) -> Result<Self, WebPlayerRefusalDto> {
        let media = resolve_for_open(app_state, &claims, id, None).await.map_err(|_| WebPlayerRefusalDto::NotFound)?;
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
                Delivery::Parts { plan: Box::new(plan), convert_sound }
            }
            _ if container_fits(&extension, client) => Delivery::File { extension },
            _ => return Err(WebPlayerRefusalDto::UnsupportedContainer),
        };
        Ok(Self { id: id.to_string(), claims, media, delivery })
    }

    /// Whether the user may still watch the recording, and it is still there.
    pub(super) async fn may_be_watched(&self, app_state: &Arc<AppState>) -> bool {
        let claims = Claims { permissions: effective_permissions(app_state, &self.claims), ..self.claims.clone() };
        resolve_for_open(app_state, &claims, &self.id, None).await.is_ok()
    }

    pub(super) fn is_hls(&self) -> bool { matches!(self.delivery, Delivery::Parts { .. }) }

    pub(super) fn title(&self) -> &str { self.media.title() }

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
        if max == 0 {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::model::create_test_app_state, model::Config};
    use http_body_util::BodyExt;
    use shared::model::{
        recording::{RecordingMetadata, RecordingOwner, RecordingSource, RecordingVisibility},
        Permission, RoleSet, UserId, CURRENT_PERMISSION_SCHEMA_VERSION,
    };

    const PICTURE_PID: u16 = 0x100;
    const PACKETS_PER_SECOND: u32 = 50;

    fn packet(pid: u16, starts: bool, clock: Option<u64>, payload: &[u8]) -> Vec<u8> {
        let [high, low] = pid.to_be_bytes();
        let mut packet = vec![0x47, high | if starts { 0x40 } else { 0 }, low, 0x30];
        let room = 183 - payload.len();
        packet.push(u8::try_from(room).unwrap());
        let mut field = vec![if clock.is_some() { 0x10 } else { 0 }];
        if let Some(clock) = clock {
            let bits = (clock << 15) | 0x7E00;
            field.extend(&bits.to_be_bytes()[2..]);
        }
        field.resize(room, 0xFF);
        packet.extend(field);
        packet.extend(payload);
        assert_eq!(packet.len(), 188);
        packet
    }

    fn table(pid: u16, body: &[u8]) -> Vec<u8> {
        let mut payload = vec![0];
        payload.extend(body);
        payload.extend([0; 4]);
        packet(pid, true, None, &payload)
    }

    /// H.264 with `sound`, a stream type of the program table, and a keyframe every second.
    fn recording(seconds: u32, sound: u8) -> Vec<u8> {
        let mut file = table(0, &[0, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0]);
        let streams = [0x1B, 0xE1, 0, 0xF0, 0, sound, 0xE1, 1, 0xF0, 0];
        file.extend(table(0x1000, &[&[2, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE1, 0, 0xF0, 0], streams.as_slice()].concat()));
        for number in 0..seconds * PACKETS_PER_SECOND {
            let unit = if number % PACKETS_PER_SECOND == 0 { 0x65 } else { 0x41 };
            let clock = 90_000 / u64::from(PACKETS_PER_SECOND) * u64::from(number);
            let picture = [0, 0, 1, 0xE0, 0, 0, 0x80, 0, 0, 0, 0, 1, unit, 0x88];
            file.extend(packet(PICTURE_PID, true, Some(clock), &picture));
        }
        file
    }

    fn client() -> WebPlayerClientDto {
        let list = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        WebPlayerClientDto { hls: true, containers: list(&["mp4"]), video: list(&["h264"]), audio: list(&["aac"]) }
    }

    fn claims(user: &str) -> Claims {
        Claims {
            username: user.to_string(),
            iss: "tuliprox".to_string(),
            iat: 0,
            exp: 0,
            roles: RoleSet::new(),
            permissions: Permission::RecordingRead.into(),
            pwd_version: 0,
            subject_id: Some(UserId::from(user)),
            permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
            opened_by: None,
        }
    }

    /// A server with one finished recording of `ann`, whose id is its file name.
    async fn server_with(file: &str, content: &[u8]) -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::TempDir::new().unwrap();
        let recording = crate::model::RecordingConfig::from(&shared::model::RecordingConfigDto {
            enabled: true,
            directory: Some(dir.path().to_str().unwrap().to_string()),
            ..Default::default()
        });
        let metadata = RecordingMetadata::new_live(
            RecordingOwner::User(UserId::from("ann")),
            RecordingVisibility::Private,
            RecordingSource::new("target", "42", "provider"),
            1000,
            2000,
            0,
            0,
        );
        let mut task = crate::api::model::RecordingTask::new(
            shared::model::RecordingKind::Live,
            "https://example.com/live",
            file,
            &recording,
            Some(Arc::from("provider")),
            recording.priority,
            metadata,
        )
        .expect("valid task");
        task.uuid = file.to_string();
        task.recording.relative_path = Some(file.to_string());
        let state = create_test_app_state(Config {
            video: Some(crate::model::VideoConfig {
                extensions: Vec::new(),
                web_search: None,
                recording: Some(recording),
            }),
            ..Config::default()
        });
        state.recording.queue.finished.write().await.push(task);
        tokio::fs::write(dir.path().join(file), content).await.unwrap();
        (dir, state)
    }

    async fn ask(title: &RecordedTitle, state: &Arc<AppState>, file: &str) -> (StatusCode, Vec<u8>) {
        let response = title.respond(state, file, &HeaderMap::new(), false).await;
        let status = response.status();
        (status, response.into_body().collect().await.unwrap().to_bytes().to_vec())
    }

    #[tokio::test]
    async fn the_parts_of_the_playlist_make_up_the_recording() {
        let file = recording(60, 0x0F);
        let (dir, state) = server_with("news.ts", &file).await;
        let title = RecordedTitle::open(&state, claims("ann"), "news.ts", &client()).await.expect("title");
        assert!(title.is_hls());
        assert!(title.may_be_watched(&state).await);
        let (status, text) = ask(&title, &state, &title.entry_file()).await;
        assert_eq!(status, StatusCode::OK);
        let text = String::from_utf8(text).unwrap();
        assert!(text.ends_with("#EXT-X-ENDLIST\n"), "{text}");
        let names: Vec<_> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(names.len(), 7);

        let (header, mut rest) = file.split_at(376);
        for name in names {
            let (status, part) = ask(&title, &state, name).await;
            assert_eq!(status, StatusCode::OK, "{name}");
            let media = part.strip_prefix(header).expect("program tables first");
            rest = rest.strip_prefix(media).expect("the next bytes of the file");
        }
        assert_eq!(rest.len(), 0, "nothing left");
        for unknown in ["part-7.ts", "part-x.ts", "news.ts"] {
            assert_eq!(ask(&title, &state, unknown).await.0, StatusCode::NOT_FOUND, "{unknown}");
        }
        std::fs::remove_file(dir.path().join("news.ts")).unwrap();
        assert_eq!(ask(&title, &state, "part-0.ts").await.0, StatusCode::NOT_FOUND, "deleted meanwhile");
        assert!(!title.may_be_watched(&state).await);
    }

    #[tokio::test]
    async fn a_file_the_browser_knows_is_sent_as_it_is() {
        let (_dir, state) = server_with("film.mp4", b"0123456789").await;
        let title = RecordedTitle::open(&state, claims("ann"), "film.mp4", &client()).await.expect("title");
        assert!(!title.is_hls());
        let mut headers = HeaderMap::new();
        headers.insert(header::RANGE, header::HeaderValue::from_static("bytes=2-4"));
        let response = title.respond(&state, &title.entry_file(), &headers, false).await;
        assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "private, no-store");
        assert_eq!(response.into_body().collect().await.unwrap().to_bytes().as_ref(), b"234");
    }

    #[tokio::test]
    async fn what_cannot_be_played_is_refused() {
        let (_dir, state) = server_with("news.ts", &recording(10, 0x0F)).await;
        let open = |user: &'static str, client: WebPlayerClientDto| {
            let state = Arc::clone(&state);
            async move { RecordedTitle::open(&state, claims(user), "news.ts", &client).await.err() }
        };
        assert_eq!(open("ann", client()).await, None);
        assert_eq!(open("bob", client()).await, Some(WebPlayerRefusalDto::NotFound), "private to ann");
        let without_hls = WebPlayerClientDto { hls: false, ..client() };
        assert_eq!(open("ann", without_hls).await, Some(WebPlayerRefusalDto::UnsupportedContainer));
        let hevc_only = WebPlayerClientDto { video: vec!["hevc".to_string()], ..client() };
        assert_eq!(open("ann", hevc_only).await, Some(WebPlayerRefusalDto::UnsupportedVideo));

        let (_dir, state) = server_with("film.mkv", b"matroska").await;
        let refusal = RecordedTitle::open(&state, claims("ann"), "film.mkv", &client()).await.err();
        assert_eq!(refusal, Some(WebPlayerRefusalDto::UnsupportedContainer));
    }

    #[test]
    fn unsupported_sound_needs_a_free_converter() {
        let file = recording(10, 0x81);
        let end = file.len() as u64;
        let plan = TsFileParts::plan(&mut std::io::Cursor::new(file), 0..end).expect("parts");
        assert_eq!(check_codecs(&plan, &client(), 1), Ok(true));
        assert_eq!(check_codecs(&plan, &client(), 0), Err(WebPlayerRefusalDto::UnsupportedAudio));
        let with_ac3 = WebPlayerClientDto { audio: vec!["ac3".to_string()], ..client() };
        assert_eq!(check_codecs(&plan, &with_ac3, 0), Ok(false));
    }
}
