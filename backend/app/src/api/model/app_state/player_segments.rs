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
    future::Future,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::watch,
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
/// A converter that is silent this long hangs or gets nothing from the source.
const CONVERTER_PATIENCE: Duration = Duration::from_secs(30);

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Waiting,
    /// The first segment is there.
    Running,
    Refused(WebPlayerRefusalDto),
}

/// The HLS version of one live stream. Dropping it ends the reader and the connection to the source.
pub struct PlayerSegments {
    window: Arc<Mutex<Window>>,
    progress: watch::Receiver<Progress>,
    stop: CancellationToken,
}

impl Drop for PlayerSegments {
    fn drop(&mut self) { self.end(); }
}

fn lock(window: &Mutex<Window>) -> MutexGuard<'_, Window> { window.lock().unwrap_or_else(PoisonError::into_inner) }

/// What decides whether the sound can be converted.
pub struct SoundConversion {
    pub gate: Arc<TranscodeGate>,
    /// Conversions the server allows at once; 0 without ffmpeg.
    pub max: usize,
}

impl PlayerSegments {
    /// Reads the stream that `source` opens. Gives up when no segment is there after `patience`.
    pub fn start<S>(source: S, client: WebPlayerClientDto, patience: Duration) -> Self
    where
        S: Future<Output = Result<(Body, SoundConversion), WebPlayerRefusalDto>> + Send + 'static,
    {
        let (sender, progress) = watch::channel(Progress::Waiting);
        let segments = Self { window: Arc::default(), progress, stop: CancellationToken::new() };
        let output = Output { window: Arc::clone(&segments.window), progress: sender };
        let mut started = segments.progress.clone();
        let stop = segments.stop.clone();
        tokio::spawn(async move {
            let too_late = async {
                tokio::time::sleep(patience).await;
                // Pends for good once the stream runs, so only the reader ends the task then.
                if started.wait_for(|progress| *progress != Progress::Running).await.is_err() {
                    std::future::pending::<()>().await;
                }
            };
            tokio::select! {
                () = stop.cancelled() => {}
                () = too_late => {}
                () = read(source, client, output) => {}
            }
        });
        segments
    }

    /// Waits for the first segment or the reason why there is none.
    pub async fn ready(&self) -> Result<(), WebPlayerRefusalDto> {
        let mut progress = self.progress.clone();
        let state = progress.wait_for(|progress| *progress != Progress::Waiting).await.map(|state| *state);
        match state {
            Ok(Progress::Running) => Ok(()),
            Ok(Progress::Refused(refusal)) => Err(refusal),
            Ok(Progress::Waiting) | Err(_) => Err(WebPlayerRefusalDto::SourceFailed),
        }
    }

    /// Ends the reader, also while somebody still waits for a segment.
    pub fn end(&self) { self.stop.cancel(); }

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
    progress: watch::Sender<Progress>,
}

impl Output {
    fn push(&self, segments: impl IntoIterator<Item = TsSegment>) {
        for segment in segments {
            lock(&self.window).push(segment);
            self.settle(Progress::Running);
        }
    }

    fn refuse(&self, refusal: WebPlayerRefusalDto) { self.settle(Progress::Refused(refusal)); }

    /// The first outcome counts.
    fn settle(&self, outcome: Progress) {
        self.progress.send_if_modified(|progress| {
            let waiting = *progress == Progress::Waiting;
            if waiting {
                *progress = outcome;
            }
            waiting
        });
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        lock(&self.window).ended = true;
        self.refuse(WebPlayerRefusalDto::SourceFailed);
    }
}

fn segmenter() -> TsSegmenter { TsSegmenter::new(SHORTEST_SEGMENT, LONGEST_SEGMENT, MAX_SEGMENT_BYTES) }

fn has(list: &[String], name: &str) -> bool { list.iter().any(|entry| entry.eq_ignore_ascii_case(name)) }

/// Browsers take the first MPEG audio track they find and fail on layer 2, so that one decides alone.
pub fn sound_fits(audio: &[&str], client: &WebPlayerClientDto) -> bool {
    match audio.first() {
        None => true,
        Some(&"mp2") => false,
        Some(_) => audio.iter().any(|name| has(&client.audio, name)),
    }
}

async fn read<S>(source: S, client: WebPlayerClientDto, output: Output)
where
    S: Future<Output = Result<(Body, SoundConversion), WebPlayerRefusalDto>>,
{
    let (mut body, sound) = match source.await {
        Ok((body, sound)) => (body.into_data_stream(), sound),
        Err(refusal) => {
            output.refuse(refusal);
            return;
        }
    };
    let mut cutter = segmenter();
    let mut checked = false;
    while let Some(Ok(bytes)) = body.next().await {
        let segments = cutter.push(&bytes);
        if let Some(first) = segments.first().filter(|_| !checked) {
            checked = true;
            let codecs = ts_codecs(&first.data).unwrap_or_default();
            match plan(&codecs, &client, &sound).await {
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

/// What the converter makes of the sound.
const CONVERTED_SOUND: &str = "aac";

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
    if sound.max == 0 || !has(&client.audio, CONVERTED_SOUND) {
        return Err(WebPlayerRefusalDto::UnsupportedAudio);
    }
    sound.gate.acquire(sound.max, Duration::ZERO).await.map(Some).ok_or(WebPlayerRefusalDto::PlacesTaken)
}

/// Copies the picture and turns the sound into AAC. The timestamps stay, so the output is cut like the source.
fn spawn_converter() -> std::io::Result<Child> {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-probesize", "2M", "-analyzeduration", "2M", "-copyts"])
        .args(["-f", "mpegts", "-i", "pipe:0", "-map", "0:v:0?", "-map", "0:a:0", "-c:v", "copy"])
        .args(["-c:a", CONVERTED_SOUND, "-ac", "2", "-b:a", "192k", "-muxdelay", "0", "-muxpreload", "0"])
        // The cutter starts segments at a program table in front of a keyframe.
        .args(["-mpegts_flags", "+pat_pmt_at_frames", "-flush_packets", "1", "-f", "mpegts", "pipe:1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
}

/// Converts the sound of one finished part.
pub async fn convert_sound(part: impl AsyncRead) -> std::io::Result<Vec<u8>> {
    let mut child = spawn_converter()?;
    let (Some(mut stdin), Some(mut stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(std::io::Error::other("no pipes to ffmpeg"));
    };
    let feed = async move {
        tokio::pin!(part);
        // The end of `stdin` tells the converter that the part is complete.
        tokio::io::copy(&mut part, &mut stdin).await
    };
    let mut converted = Vec::new();
    let work = async {
        tokio::try_join!(feed, stdout.read_to_end(&mut converted))?;
        child.wait().await
    };
    let status = tokio::time::timeout(CONVERTER_PATIENCE, work).await??;
    if status.success() && !converted.is_empty() {
        Ok(converted)
    } else {
        Err(std::io::Error::other(format!("ffmpeg ended with {status}")))
    }
}

async fn convert(start: Vec<u8>, mut body: BodyDataStream, output: Output, _permit: TranscodePermit) {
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
        while let Ok(Ok(length @ 1..)) = tokio::time::timeout(CONVERTER_PATIENCE, stdout.read(&mut buffer)).await {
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
        let deaf = WebPlayerClientDto { audio: Vec::new(), ..client() };
        let refused = plan(&codecs("h264", &["ac3"]), &deaf, &sound(1)).await;
        assert!(matches!(refused, Err(WebPlayerRefusalDto::UnsupportedAudio)), "it cannot play the converted sound");
    }

    #[tokio::test]
    async fn a_body_without_transport_stream_is_a_failed_source() {
        for body in [Body::from("<html></html>"), Body::empty()] {
            let segments = start(async { Ok((body, sound(0))) });
            assert_eq!(segments.ready().await, Err(WebPlayerRefusalDto::SourceFailed));
        }
    }

    fn start<S>(source: S) -> PlayerSegments
    where
        S: Future<Output = Result<(Body, SoundConversion), WebPlayerRefusalDto>> + Send + 'static,
    {
        PlayerSegments::start(source, client(), Duration::from_secs(5))
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_waits_longer_than_the_patience_or_the_session() {
        let segments = start(std::future::pending());
        assert_eq!(segments.ready().await, Err(WebPlayerRefusalDto::SourceFailed));

        let segments = Arc::new(start(std::future::pending()));
        let waiting = tokio::spawn({
            let segments = Arc::clone(&segments);
            async move { segments.ready().await }
        });
        tokio::task::yield_now().await;
        let begin = tokio::time::Instant::now();
        segments.end();
        assert_eq!(waiting.await.expect("task"), Err(WebPlayerRefusalDto::SourceFailed));
        assert_eq!(begin.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_running_stream_outlives_the_patience() {
        let segments = start(std::future::pending());
        let (sender, progress) = watch::channel(Progress::Waiting);
        let output = Output { window: Arc::clone(&segments.window), progress: sender };
        output.push([segment(2000, 188, false)]);
        output.refuse(WebPlayerRefusalDto::UnsupportedAudio);
        assert_eq!(*progress.borrow(), Progress::Running, "the first outcome counts");
    }
}
