//! Films the browser cannot open, such as MKV: ffmpeg puts picture and sound into a transport stream, which is cut into
//! HLS like a channel. The picture is never converted.

use super::{
    me_playback_api::open_title, me_playback_source::OwnConnection, me_recording_playback::allowed_conversions,
};
use crate::{
    api::model::{AppState, PlayerItem, SoundConversion, TranscodePermit},
    auth::Fingerprint,
};
use axum::{
    body::{Body, BodyDataStream},
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures::{stream, StreamExt};
use log::debug;
use shared::{model::WebPlayerRefusalDto, utils::generate_random_string};
use std::{
    io,
    net::Ipv4Addr,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader},
    net::TcpListener,
    process::{Child, ChildStdout, Command},
    sync::{oneshot, Mutex as AsyncMutex},
};
use tokio_util::sync::{CancellationToken, DropGuard};

/// A jump ends the converter before, which needs a moment to give its place back.
const PLACE_PATIENCE: Duration = Duration::from_secs(5);
const READ_BYTES: usize = 64 * 1024;

/// Whether the picture can go into a transport stream that browsers take. An unknown one is tried.
pub(super) fn can_repack(video: Option<&str>) -> bool { video.is_none_or(|name| matches!(name, "h264" | "hevc")) }

pub(super) struct RepackRequest {
    pub app_state: Arc<AppState>,
    pub session_id: String,
    pub item: PlayerItem,
    pub fingerprint: Fingerprint,
    pub headers: HeaderMap,
    pub offset_secs: u32,
    pub copies_sound: bool,
    /// Told once ffmpeg has read the length of the film.
    pub length: oneshot::Sender<u32>,
}

/// The one answer the source is asked for at a time.
///
/// ffmpeg asks for the index at the end of a file before it hangs up on the beginning. A provider that allows one
/// connection would refuse that.
#[derive(Default)]
struct OneAnswer(Mutex<Arc<Mutex<Option<BodyDataStream>>>>);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(PoisonError::into_inner) }

impl OneAnswer {
    /// Hangs up on the source.
    fn close(&self) {
        let answer = Arc::clone(&locked(&self.0));
        let source = locked(&answer).take();
        drop(source);
    }

    /// Passes `body` on until the next `close`.
    fn pass_on(&self, body: Body) -> Body {
        let answer = Arc::new(Mutex::new(Some(body.into_data_stream())));
        *locked(&self.0) = Arc::clone(&answer);
        Body::from_stream(stream::poll_fn(move |context| match locked(&answer).as_mut() {
            Some(source) => source.poll_next_unpin(context),
            None => Poll::Ready(Some(Err(axum::Error::new(io::Error::from(io::ErrorKind::ConnectionAborted))))),
        }))
    }
}

/// The film as ffmpeg reads it: through this server and under the identity of the session, so it counts as the one
/// stream of the viewer.
struct FilmSource {
    app_state: Arc<AppState>,
    session_id: String,
    item: PlayerItem,
    fingerprint: Fingerprint,
    headers: HeaderMap,
    answer: OneAnswer,
    /// Whether somebody ended the last answer. Held while the next one is opened.
    ended: AsyncMutex<CancellationToken>,
}

async fn film(State(source): State<Arc<FilmSource>>, request: HeaderMap) -> Response {
    let Some(session) = source.app_state.player_sessions.get(&source.session_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    // The provider sees the player of the viewer, only the part of the file is chosen by ffmpeg.
    let mut headers = source.headers.clone();
    for name in [header::RANGE, header::IF_RANGE] {
        headers.remove(&name);
        if let Some(value) = request.get(&name) {
            headers.insert(name, value.clone());
        }
    }
    let AppState { connection_manager, player_sessions, .. } = &*source.app_state;
    let mut ended = source.ended.lock().await;
    source.answer.close();
    // ffmpeg takes a stream that was ended for a broken connection and asks again.
    if ended.is_cancelled() {
        // Without its session the page shows that the film stopped, instead of asking for the rest of it.
        player_sessions.stop(&source.session_id, &session.username, session.admin.as_deref());
        return StatusCode::GONE.into_response();
    }
    OwnConnection::wait_until_closed(player_sessions, &source.session_id).await;
    let connection = OwnConnection::open(connection_manager, player_sessions, &source.session_id).await;
    *ended = connection.ended();
    let fingerprint = connection.identify(source.fingerprint.clone());
    let response =
        open_title(&source.app_state, &source.session_id, &session, &source.item, fingerprint, &headers, false)
            .await
            .unwrap_or_else(IntoResponse::into_response);
    if player_sessions.get(&source.session_id).is_none() {
        return StatusCode::NOT_FOUND.into_response();
    }
    response.map(|body| source.answer.pass_on(connection.carry(body)))
}

/// Serves the film to programs of this machine that know the path, until `stop`.
async fn serve_film(source: FilmSource, stop: CancellationToken) -> std::io::Result<String> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let path = format!("/{}", generate_random_string(32));
    let url = format!("http://{}{path}", listener.local_addr()?);
    let router = Router::new().route(&path, get(film)).with_state(Arc::new(source));
    tokio::spawn(async move {
        tokio::select! {
            () = stop.cancelled() => {}
            _ = async { axum::serve(listener, router).await } => {}
        }
    });
    Ok(url)
}

fn repack_args(url: &str, offset_secs: u32, copies_sound: bool) -> Vec<String> {
    let mut args: Vec<&str> = vec!["-hide_banner", "-nostats", "-nostdin", "-loglevel", "info"];
    // A viewer who pauses leaves the source waiting. When it hangs up, reading goes on where it stopped.
    args.extend(["-reconnect", "1", "-reconnect_delay_max", "5"]);
    let offset = offset_secs.to_string();
    if offset_secs > 0 {
        // The picture begins with the keyframe before, the sound shall do so too. The clock of the film tells where.
        args.extend(["-noaccurate_seek", "-ss", &offset, "-copyts", "-start_at_zero"]);
    }
    args.extend(["-i", url, "-map", "0:V:0", "-map", "0:a:0?", "-sn", "-dn", "-map_metadata", "-1", "-c:v", "copy"]);
    args.extend(if copies_sound {
        ["-c:a", "copy"].as_slice()
    } else {
        ["-c:a", "aac", "-ac", "2", "-b:a", "192k"].as_slice()
    });
    // The cutter starts segments at a program table in front of a keyframe.
    args.extend(["-muxdelay", "0", "-muxpreload", "0", "-max_muxing_queue_size", "4096"]);
    args.extend(["-mpegts_flags", "+pat_pmt_at_frames", "-f", "mpegts", "pipe:1"]);
    args.into_iter().map(str::to_string).collect()
}

/// Seconds of a line like `  Duration: 01:52:03.45, start: 0.000000, bitrate: 5012 kb/s`.
fn told_duration(line: &str) -> Option<u32> {
    let clock = line.trim_start().strip_prefix("Duration: ")?.split([',', '.']).next()?;
    let mut parts = clock.split(':').map(|part| part.parse::<u32>().ok());
    let (hours, minutes, seconds) = (parts.next()??, parts.next()??, parts.next()??);
    let secs = hours.checked_mul(3600)?.checked_add(minutes.checked_mul(60)?)?.checked_add(seconds)?;
    (secs > 0).then_some(secs)
}

/// Reads what ffmpeg says, so that it never waits for a reader.
async fn listen(output: impl AsyncRead + Unpin, length: oneshot::Sender<u32>) {
    let mut lines = BufReader::new(output).lines();
    let mut length = Some(length);
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(secs) = told_duration(&line) {
            if let Some(length) = length.take() {
                let _ = length.send(secs);
            }
        }
    }
}

/// A running ffmpeg with everything that ends with it.
struct Repacker {
    stdout: ChildStdout,
    _child: Child,
    _film: DropGuard,
    _permit: TranscodePermit,
}

impl Repacker {
    fn into_body(self) -> Body {
        Body::from_stream(stream::unfold(self, |mut repacker| async move {
            let mut buffer = vec![0; READ_BYTES];
            match repacker.stdout.read(&mut buffer).await {
                Ok(0) => None,
                Ok(length) => {
                    buffer.truncate(length);
                    Some((Ok(buffer), repacker))
                }
                Err(err) => Some((Err(err), repacker)),
            }
        }))
    }
}

/// Opens the film as a transport stream from `offset_secs` on.
pub(super) async fn open_repacked(request: RepackRequest) -> Result<(Body, SoundConversion), WebPlayerRefusalDto> {
    let RepackRequest { app_state, session_id, item, fingerprint, headers, offset_secs, copies_sound, length } =
        request;
    let max = allowed_conversions(&app_state).await;
    if max == 0 {
        return Err(WebPlayerRefusalDto::UnsupportedContainer);
    }
    let gate = Arc::clone(&app_state.player_sessions.conversions);
    let permit = gate.acquire(max, PLACE_PATIENCE).await.ok_or(WebPlayerRefusalDto::PlacesTaken)?;
    let failed = |err: std::io::Error| {
        debug!("Web player cannot repack a film: {err}");
        WebPlayerRefusalDto::SourceFailed
    };
    let stop = CancellationToken::new();
    let film = FilmSource {
        app_state,
        session_id,
        item,
        fingerprint,
        headers,
        answer: OneAnswer::default(),
        ended: AsyncMutex::default(),
    };
    let url = serve_film(film, stop.clone()).await.map_err(failed)?;
    let film = stop.drop_guard();
    let mut child = Command::new("ffmpeg")
        .args(repack_args(&url, offset_secs, copies_sound))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(failed)?;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(WebPlayerRefusalDto::SourceFailed);
    };
    tokio::spawn(listen(stderr, length));
    let body = Repacker { stdout, _child: child, _film: film, _permit: permit }.into_body();
    // The sound is already what the browser takes.
    Ok((body, SoundConversion { gate, max: 0 }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::model::{create_test_app_state, PlayerSession, PlayerTitle},
        model::Config,
    };
    use shared::model::PlaylistItemType;

    #[test]
    fn only_pictures_a_transport_stream_can_carry_are_repacked() {
        for (video, expected) in
            [(Some("h264"), true), (Some("hevc"), true), (None, true), (Some("vp9"), false), (Some("av1"), false)]
        {
            assert_eq!(can_repack(video), expected, "{video:?}");
        }
    }

    #[test]
    fn a_film_from_the_start_is_not_searched() {
        let args = repack_args("http://127.0.0.1:1/x", 0, true).join(" ");
        assert!(!args.contains("-ss"), "{args}");
        assert!(args.contains("-c:v copy -c:a copy"), "{args}");
        let args = repack_args("http://127.0.0.1:1/x", 90, false).join(" ");
        assert!(args.contains("-noaccurate_seek -ss 90 -copyts -start_at_zero -i http://127.0.0.1:1/x"), "{args}");
        assert!(args.contains("-c:v copy -c:a aac"), "{args}");
    }

    #[tokio::test]
    async fn the_next_answer_hangs_up_on_the_one_before() {
        let source = Arc::new(());
        let endless = |source: &Arc<()>| {
            let held = Arc::clone(source);
            Body::from_stream(stream::repeat_with(move || {
                let _ = &held;
                Ok::<_, io::Error>("data")
            }))
        };
        let answer = OneAnswer::default();
        answer.close();
        let mut first = answer.pass_on(endless(&source)).into_data_stream();
        assert!(first.next().await.is_some_and(|data| data.is_ok()));
        assert_eq!(Arc::strong_count(&source), 2);

        answer.close();
        assert_eq!(Arc::strong_count(&source), 1, "closed although nobody reads the first answer any more");
        let mut second = answer.pass_on(endless(&source)).into_data_stream();
        assert!(first.next().await.is_some_and(|data| data.is_err()), "cut off, not complete");
        assert!(second.next().await.is_some_and(|data| data.is_ok()));
    }

    #[tokio::test]
    async fn a_film_that_was_ended_is_not_opened_again() {
        let app_state = create_test_app_state(Config::default());
        let item = PlayerItem {
            virtual_id: 1,
            item_type: PlaylistItemType::Video,
            extension: "mkv".to_string(),
            archive: None,
        };
        let title = PlayerTitle::Playlist(item.clone());
        let claims =
            Arc::new(tuliprox_core::model::api_user_claims(&tuliprox_core::model::ProxyUserCredentials::default()));
        let session =
            PlayerSession { username: "ann".to_string(), admin: None, claims: Some(claims), target_id: 1, title };
        let session_id = app_state.player_sessions.start(session, None, 1).expect("a free place");
        let source = Arc::new(FilmSource {
            app_state,
            session_id,
            item,
            fingerprint: Fingerprint::new("key".to_string(), String::new(), "10.0.0.7:4711".parse().unwrap()),
            headers: HeaderMap::new(),
            answer: OneAnswer::default(),
            ended: AsyncMutex::default(),
        });
        let asked = film(State(Arc::clone(&source)), HeaderMap::new()).await;
        assert_eq!(asked.status(), StatusCode::FORBIDDEN, "asked for, but nobody knows this user");
        source.ended.lock().await.cancel();
        assert_eq!(film(State(Arc::clone(&source)), HeaderMap::new()).await.status(), StatusCode::GONE);
        assert!(source.app_state.player_sessions.get(&source.session_id).is_none(), "the page is told so");
    }

    #[test]
    fn the_length_is_read_from_what_ffmpeg_says() {
        for (line, expected) in [
            ("  Duration: 01:52:03.45, start: 0.000000, bitrate: 5012 kb/s", Some(6723)),
            ("  Duration: 00:00:00.40, start: 0.000000, bitrate: 1 kb/s", None),
            ("  Duration: N/A, start: 0.000000, bitrate: N/A", None),
            ("    title           : Duration: 01:00:00.00", None),
            ("", None),
        ] {
            assert_eq!(told_duration(line), expected, "{line}");
        }
    }

    #[tokio::test]
    async fn everything_ffmpeg_says_is_read() {
        let (length, told) = oneshot::channel();
        let said = b"Input #0, matroska\n  Duration: 00:01:05.00, start\n  Duration: 00:09:00.00, start\nmore\n";
        listen(&said[..], length).await;
        assert_eq!(told.await, Ok(65));
    }
}
