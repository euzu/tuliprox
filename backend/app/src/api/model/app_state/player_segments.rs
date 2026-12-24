//! Live transport streams as HLS for the web player. One viewer has one reader, which cuts the stream and keeps
//! the newest segments in memory.

use super::{TranscodeGate, TranscodePermit};
use axum::body::{Body, BodyDataStream};
use bytes::Bytes;
use futures::StreamExt;
use log::debug;
use shared::model::{WebPlayerClientDto, WebPlayerRefusalDto};
use std::{
    collections::VecDeque,
    fmt::Write,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::oneshot,
};
use tokio_util::sync::CancellationToken;
use tuliprox_mpegts::{
    codecs::{ts_codecs, TsCodecs},
    splice::{TsSegment, TsSegmenter},
};

const SHORTEST_SEGMENT: Duration = Duration::from_secs(2);
const LONGEST_SEGMENT: Duration = Duration::from_secs(10);
const MAX_SEGMENT_BYTES: usize = 16 * 1024 * 1024;
/// Segments a playlist names.
const LISTED_SEGMENTS: usize = 6;
/// Segments kept after they left the playlist, for a player that asks late.
const SPARE_SEGMENTS: usize = 2;
/// Memory of one viewer. Three segments stay whatever they weigh, a player needs them to go on.
const MAX_WINDOW_BYTES: usize = 48 * 1024 * 1024;
const FEWEST_SEGMENTS: usize = 3;
const READ_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Window {
    segments: VecDeque<TsSegment>,
    bytes: usize,
    /// Number of the first kept segment.
    first: u64,
    /// Marked segments that left the window.
    passed_discontinuities: u64,
    /// Whole seconds of the longest segment so far; a playlist may not lower it.
    target_secs: u64,
    ended: bool,
}

impl Window {
    fn push(&mut self, segment: TsSegment) {
        self.target_secs = self.target_secs.max(segment.duration.as_millis().div_ceil(1000).try_into().unwrap_or(1));
        self.bytes += segment.data.len();
        self.segments.push_back(segment);
        while self.segments.len() > LISTED_SEGMENTS + SPARE_SEGMENTS
            || (self.bytes > MAX_WINDOW_BYTES && self.segments.len() > FEWEST_SEGMENTS)
        {
            let Some(old) = self.segments.pop_front() else { break };
            self.bytes -= old.data.len();
            self.first += 1;
            self.passed_discontinuities += u64::from(old.discontinuity);
        }
    }

    fn playlist(&self) -> String {
        let skipped = self.segments.len().saturating_sub(LISTED_SEGMENTS);
        let passed = self.segments.iter().take(skipped).filter(|segment| segment.discontinuity).count() as u64;
        let first = self.first + skipped as u64;
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            self.target_secs.max(1),
            self.passed_discontinuities + passed,
        );
        for (number, segment) in (first..).zip(self.segments.iter().skip(skipped)) {
            if segment.discontinuity {
                text.push_str("#EXT-X-DISCONTINUITY\n");
            }
            let _ = write!(text, "#EXTINF:{:.3},\nseg-{number}.ts\n", segment.duration.as_secs_f64());
        }
        if self.ended {
            text.push_str("#EXT-X-ENDLIST\n");
        }
        text
    }

    fn segment(&self, number: u64) -> Option<Bytes> {
        let index = usize::try_from(number.checked_sub(self.first)?).ok()?;
        self.segments.get(index).map(|segment| segment.data.clone())
    }
}

/// The running HLS version of one live stream. Dropping it ends the reader and the connection to the source.
pub struct PlayerSegments {
    window: Arc<Mutex<Window>>,
    stop: CancellationToken,
}

impl Drop for PlayerSegments {
    fn drop(&mut self) { self.stop.cancel(); }
}

fn lock(window: &Mutex<Window>) -> MutexGuard<'_, Window> { window.lock().unwrap_or_else(PoisonError::into_inner) }

/// What decides whether the browser gets the sound as it is.
pub struct SoundConversion {
    pub gate: Arc<TranscodeGate>,
    /// Conversions the server allows at once; 0 without ffmpeg.
    pub max: usize,
}

impl PlayerSegments {
    /// Reads `body` until the first segment is there, or says why the browser cannot play the stream.
    pub async fn start(
        body: Body,
        client: WebPlayerClientDto,
        sound: SoundConversion,
        patience: Duration,
    ) -> Result<Self, WebPlayerRefusalDto> {
        let segments = Self { window: Arc::default(), stop: CancellationToken::new() };
        let (ready, started) = oneshot::channel();
        let output = Output { window: Arc::clone(&segments.window), ready: Some(ready) };
        let stop = segments.stop.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => {}
                () = read(body.into_data_stream(), &client, &sound, output) => {}
            }
        });
        match tokio::time::timeout(patience, started).await {
            Ok(Ok(result)) => result.map(|()| segments),
            // No segment in time, or the stream ended before one.
            Ok(Err(_)) | Err(_) => Err(WebPlayerRefusalDto::SourceFailed),
        }
    }

    pub fn playlist(&self) -> String { lock(&self.window).playlist() }

    /// The segment behind a file name of the playlist.
    pub fn segment(&self, file: &str) -> Option<Bytes> {
        let number = file.strip_prefix("seg-")?.strip_suffix(".ts")?.parse().ok()?;
        lock(&self.window).segment(number)
    }
}

/// The writing side of a window. Dropping it marks the end of the stream.
struct Output {
    window: Arc<Mutex<Window>>,
    ready: Option<oneshot::Sender<Result<(), WebPlayerRefusalDto>>>,
}

impl Output {
    fn push(&mut self, segments: impl IntoIterator<Item = TsSegment>) {
        for segment in segments {
            lock(&self.window).push(segment);
            if let Some(ready) = self.ready.take() {
                let _ = ready.send(Ok(()));
            }
        }
    }

    fn refuse(&mut self, refusal: WebPlayerRefusalDto) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(Err(refusal));
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) { lock(&self.window).ended = true; }
}

fn segmenter() -> TsSegmenter { TsSegmenter::new(SHORTEST_SEGMENT, LONGEST_SEGMENT, MAX_SEGMENT_BYTES) }

fn has(list: &[String], name: &str) -> bool { list.iter().any(|entry| entry.eq_ignore_ascii_case(name)) }

/// Browsers take the first MPEG audio track they find and fail on layer 2, so that one decides alone.
fn sound_fits(audio: &[&str], client: &WebPlayerClientDto) -> bool {
    match audio.first() {
        None => true,
        Some(&"mp2") => false,
        Some(_) => audio.iter().any(|name| has(&client.audio, name)),
    }
}

async fn read(mut body: BodyDataStream, client: &WebPlayerClientDto, sound: &SoundConversion, mut output: Output) {
    let mut cutter = segmenter();
    let mut checked = false;
    while let Some(Ok(bytes)) = body.next().await {
        let segments = cutter.push(&bytes);
        if let Some(first) = segments.first().filter(|_| !checked) {
            checked = true;
            let codecs = ts_codecs(&first.data).unwrap_or_default();
            match plan(&codecs, client, sound).await {
                Ok(None) => {}
                Ok(Some(permit)) => {
                    let mut start: Vec<u8> = segments.iter().flat_map(|segment| segment.data.iter().copied()).collect();
                    start.extend(cutter.into_rest());
                    convert(start, body, output, permit).await;
                    return;
                }
                Err(refusal) => {
                    output.refuse(refusal);
                    return;
                }
            }
        }
        output.push(segments);
    }
    output.push(cutter.finish());
}

/// A permit when the sound has to be converted.
async fn plan(
    codecs: &TsCodecs,
    client: &WebPlayerClientDto,
    sound: &SoundConversion,
) -> Result<Option<TranscodePermit>, WebPlayerRefusalDto> {
    if codecs.video.first().is_some_and(|name| !has(&client.video, name)) {
        return Err(WebPlayerRefusalDto::UnsupportedVideo);
    }
    if sound_fits(&codecs.audio, client) {
        return Ok(None);
    }
    if sound.max == 0 {
        return Err(WebPlayerRefusalDto::UnsupportedAudio);
    }
    sound.gate.acquire(sound.max, Duration::ZERO).await.map(Some).ok_or(WebPlayerRefusalDto::PlacesTaken)
}

/// Copies the picture and turns the sound into AAC. The timestamps stay, so the output is cut like the source.
fn spawn_converter() -> std::io::Result<Child> {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-probesize", "2M", "-analyzeduration", "2M", "-copyts"])
        .args(["-f", "mpegts", "-i", "pipe:0", "-map", "0:v:0?", "-map", "0:a:0", "-c:v", "copy"])
        .args(["-c:a", "aac", "-ac", "2", "-b:a", "192k", "-muxdelay", "0", "-muxpreload", "0"])
        // The cutter starts segments at a program table in front of a keyframe.
        .args(["-mpegts_flags", "+pat_pmt_at_frames", "-flush_packets", "1", "-f", "mpegts", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

async fn convert(start: Vec<u8>, mut body: BodyDataStream, mut output: Output, _permit: TranscodePermit) {
    let mut child = match spawn_converter() {
        Ok(child) => child,
        Err(err) => {
            debug!("Web player cannot start ffmpeg: {err}");
            output.refuse(WebPlayerRefusalDto::UnsupportedAudio);
            return;
        }
    };
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else { return };
    let feed = async move {
        if stdin.write_all(&start).await.is_err() {
            return;
        }
        drop(start);
        while let Some(Ok(bytes)) = body.next().await {
            if stdin.write_all(&bytes).await.is_err() {
                return;
            }
        }
    };
    let collect = async {
        let mut cutter = segmenter();
        let mut buffer = vec![0; READ_BYTES];
        while let Ok(length @ 1..) = stdout.read(&mut buffer).await {
            output.push(cutter.push(&buffer[..length]));
        }
        output.push(cutter.finish());
    };
    // The converter closes its output after the end of its input, or when it fails.
    tokio::pin!(collect);
    tokio::select! {
        () = &mut collect => {}
        () = feed => collect.await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(millis: u64, bytes: usize, discontinuity: bool) -> TsSegment {
        TsSegment { data: Bytes::from(vec![0x47; bytes]), duration: Duration::from_millis(millis), discontinuity }
    }

    fn client() -> WebPlayerClientDto {
        let names = |list: &[&str]| list.iter().map(ToString::to_string).collect();
        WebPlayerClientDto { hls: true, video: names(&["h264"]), audio: names(&["aac"]), ..Default::default() }
    }

    fn sound(max: usize) -> SoundConversion { SoundConversion { gate: Arc::default(), max } }

    #[test]
    fn the_playlist_names_the_newest_segments() {
        let mut window = Window::default();
        for number in 0..10 {
            window.push(segment(2000 + number, 188, number == 1 || number == 5));
        }
        let playlist = window.playlist();
        assert!(playlist.starts_with(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:4\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:2.004,\nseg-4.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:2.005,\nseg-5.ts\n"
        ));
        assert!(playlist.ends_with("seg-9.ts\n"));
        assert!(window.segment(1).is_none());
        assert!(window.segment(2).is_some(), "a late player still gets it");
        assert!(window.segment(10).is_none());
        window.ended = true;
        assert!(window.playlist().ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn heavy_segments_shorten_the_window() {
        let mut window = Window::default();
        for _ in 0..8 {
            window.push(segment(2000, 10 * 1024 * 1024, false));
        }
        assert_eq!((window.segments.len(), window.first), (4, 4));
        for _ in 0..8 {
            window.push(segment(2000, 30 * 1024 * 1024, false));
        }
        assert_eq!(window.segments.len(), FEWEST_SEGMENTS);
    }

    #[tokio::test]
    async fn codecs_decide_between_copy_conversion_and_refusal() {
        let codecs =
            |video: &'static str, audio: &[&'static str]| TsCodecs { video: vec![video], audio: audio.to_vec() };
        assert!(matches!(plan(&codecs("h264", &["aac"]), &client(), &sound(0)).await, Ok(None)));
        assert!(matches!(plan(&codecs("h264", &["ac3", "aac"]), &client(), &sound(0)).await, Ok(None)));
        assert!(matches!(plan(&codecs("h264", &[]), &client(), &sound(0)).await, Ok(None)));
        assert!(matches!(
            plan(&codecs("hevc", &["aac"]), &client(), &sound(1)).await,
            Err(WebPlayerRefusalDto::UnsupportedVideo)
        ));
        for audio in [&["ac3"][..], &["mp2", "aac"][..]] {
            let audio = codecs("h264", audio);
            assert!(matches!(plan(&audio, &client(), &sound(0)).await, Err(WebPlayerRefusalDto::UnsupportedAudio)));
            let one = sound(1);
            let permit = plan(&audio, &client(), &one).await;
            assert!(matches!(permit, Ok(Some(_))));
            assert!(matches!(plan(&audio, &client(), &one).await, Err(WebPlayerRefusalDto::PlacesTaken)));
        }
    }

    #[tokio::test]
    async fn a_body_without_transport_stream_is_a_failed_source() {
        let start = |body: Body| PlayerSegments::start(body, client(), sound(0), Duration::from_secs(5));
        assert!(matches!(start(Body::from("<html></html>")).await, Err(WebPlayerRefusalDto::SourceFailed)));
        assert!(matches!(start(Body::empty()).await, Err(WebPlayerRefusalDto::SourceFailed)));
    }
}
