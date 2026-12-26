//! Transport streams as HLS for the web player. One viewer has one reader, which cuts the stream and keeps
//! the newest segments in memory. An archive arrives faster than it is watched, there the reader waits for the viewer.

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
    sync::{watch, Notify},
};
use tokio_util::sync::CancellationToken;
use tuliprox_mpegts::{
    codecs::{ts_codecs, TsCodecs},
    splice::{first_clock, TsSegment, TsSegmenter},
};

const SHORTEST_SEGMENT: Duration = Duration::from_secs(2);
const LONGEST_SEGMENT: Duration = Duration::from_secs(10);
/// Films have their keyframes 10 seconds apart as a rule and some even further.
const LONGEST_GROUP: Duration = Duration::from_secs(30);
/// How long a player waits for the first segment: a source may first show the rest of a picture group and then a whole
/// one. The page waits a little longer for the first playlist.
pub const FIRST_SEGMENT_PATIENCE: Duration =
    Duration::from_secs(LONGEST_SEGMENT.as_secs() + LONGEST_GROUP.as_secs() + 5);
/// Holds ten seconds of a film with 25 Mbit/s.
const MAX_SEGMENT_BYTES: usize = 32 * 1024 * 1024;
/// Segments a playlist names.
const LISTED_SEGMENTS: usize = 6;
/// Segments kept after they left the playlist, for a player that asks late.
const SPARE_SEGMENTS: usize = 2;
/// Memory of one viewer. Three segments stay whatever they weigh, a player needs them to go on.
const MAX_WINDOW_BYTES: usize = 48 * 1024 * 1024;
const FEWEST_SEGMENTS: usize = 3;
/// Segments of an archive that wait for the viewer.
const UNREAD_SEGMENTS: u64 = 6;
/// Segments of an archive kept after the viewer took them.
const READ_SEGMENTS: u64 = 12;
const READ_BYTES: usize = 64 * 1024;
/// A converter that is silent this long hangs or gets nothing from the source.
const CONVERTER_PATIENCE: Duration = Duration::from_secs(30);

/// What sets the speed of the reader.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Pace {
    /// The source: only the newest segments count.
    #[default]
    Live,
    /// The viewer: no segment is dropped before it was taken.
    Viewer,
}

#[derive(Default)]
struct Window {
    pace: Pace,
    /// Number after the newest segment the viewer took.
    taken: u64,
    segments: VecDeque<TsSegment>,
    bytes: usize,
    /// Number of the first kept segment.
    first: u64,
    /// Marked segments that left the window.
    passed_discontinuities: u64,
    /// Whole seconds of the longest segment so far; a playlist may not lower it.
    target_secs: u64,
    /// The clock of the source where the first segment begins.
    start_clock: Option<Duration>,
    ended: bool,
}

impl Window {
    fn push(&mut self, segment: TsSegment) {
        self.target_secs = self.target_secs.max(segment.duration.as_millis().div_ceil(1000).try_into().unwrap_or(1));
        self.bytes += segment.data.len();
        self.segments.push_back(segment);
        self.trim();
    }

    fn trim(&mut self) {
        while self.has_too_many() {
            let Some(old) = self.segments.pop_front() else { break };
            self.bytes -= old.data.len();
            self.first += 1;
            self.passed_discontinuities += u64::from(old.discontinuity);
        }
    }

    fn has_too_many(&self) -> bool {
        let heavy = self.bytes > MAX_WINDOW_BYTES;
        match self.pace {
            Pace::Live => {
                self.segments.len() > LISTED_SEGMENTS + SPARE_SEGMENTS
                    || (heavy && self.segments.len() > FEWEST_SEGMENTS)
            }
            Pace::Viewer => {
                let read = self.taken.saturating_sub(self.first);
                read > READ_SEGMENTS || (heavy && read > 1)
            }
        }
    }

    /// Whether the reader may go on.
    fn has_room(&self) -> bool {
        let unread = (self.first + self.segments.len() as u64).saturating_sub(self.taken);
        self.pace == Pace::Live
            || unread < FEWEST_SEGMENTS as u64
            || (unread < UNREAD_SEGMENTS && self.bytes <= MAX_WINDOW_BYTES)
    }

    fn playlist(&self) -> String {
        let skipped = match self.pace {
            Pace::Live => self.segments.len().saturating_sub(LISTED_SEGMENTS),
            Pace::Viewer => 0,
        };
        let passed = self.segments.iter().take(skipped).filter(|segment| segment.discontinuity).count() as u64;
        let first = self.first + skipped as u64;
        let mut text = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:{}\n",
            self.target_secs.max(1),
            self.passed_discontinuities + passed,
        );
        if self.pace == Pace::Viewer {
            // Without this a player starts near the end of what is there.
            text.push_str("#EXT-X-START:TIME-OFFSET=0,PRECISE=YES\n");
        }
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

    fn peek(&self, number: u64) -> Option<Bytes> {
        let index = usize::try_from(number.checked_sub(self.first)?).ok()?;
        self.segments.get(index).map(|segment| segment.data.clone())
    }

    fn take(&mut self, number: u64) -> Option<Bytes> {
        let data = self.peek(number)?;
        // A jump ahead counts the skipped segments too, or the reader waits
        // for segments nobody will ask for.
        self.taken = self.taken.max(number + 1);
        if self.pace == Pace::Viewer {
            self.trim();
        }
        Some(data)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Waiting,
    /// The first segment is there.
    Running,
    Refused(WebPlayerRefusalDto),
}

/// The HLS version of one stream. Dropping it ends the reader and the connection to the source.
pub struct PlayerSegments {
    window: Arc<Mutex<Window>>,
    /// Wakes the reader after the viewer took a segment.
    was_taken: Arc<Notify>,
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
    /// `on_codecs`, when set, is told the codecs of the first segment once, before they are judged.
    pub fn start<S>(
        source: S,
        client: WebPlayerClientDto,
        pace: Pace,
        patience: Duration,
        on_codecs: Option<Arc<dyn Fn(TsCodecs) + Send + Sync>>,
    ) -> Self
    where
        S: Future<Output = Result<(Body, SoundConversion), WebPlayerRefusalDto>> + Send + 'static,
    {
        let (sender, progress) = watch::channel(Progress::Waiting);
        let segments = Self {
            window: Arc::new(Mutex::new(Window { pace, ..Window::default() })),
            was_taken: Arc::default(),
            progress,
            stop: CancellationToken::new(),
        };
        let output = Output {
            window: Arc::clone(&segments.window),
            was_taken: Arc::clone(&segments.was_taken),
            progress: sender,
        };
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
                () = read(source, client, output, on_codecs) => {}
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

    /// The clock of the source at the first segment, once that is there.
    pub fn start_clock(&self) -> Option<Duration> { lock(&self.window).start_clock }

    /// Ends the reader, also while somebody still waits for a segment.
    pub fn end(&self) { self.stop.cancel(); }

    pub fn playlist(&self) -> String { lock(&self.window).playlist() }

    fn segment_number(file: &str) -> Option<u64> { file.strip_prefix("seg-")?.strip_suffix(".ts")?.parse().ok() }

    /// The segment behind a file name of the playlist. Only this hands data out
    /// and counts as taken by the viewer.
    pub fn segment(&self, file: &str) -> Option<Bytes> {
        let data = lock(&self.window).take(Self::segment_number(file)?);
        self.was_taken.notify_one();
        data
    }

    /// The segment behind a file name, without counting it as taken. For a HEAD request.
    pub fn peek_segment(&self, file: &str) -> Option<Bytes> { lock(&self.window).peek(Self::segment_number(file)?) }
}

/// The writing side of a window. Dropping it marks the end of the stream.
struct Output {
    window: Arc<Mutex<Window>>,
    was_taken: Arc<Notify>,
    progress: watch::Sender<Progress>,
}

impl Output {
    /// Adds the segments and returns when the reader may go on.
    async fn push(&self, segments: impl IntoIterator<Item = TsSegment>) {
        for segment in segments {
            lock(&self.window).push(segment);
            self.settle(Progress::Running);
            // One reader waits, and a segment taken in between leaves its permit.
            while !lock(&self.window).has_room() {
                self.was_taken.notified().await;
            }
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

fn segmenter() -> TsSegmenter { TsSegmenter::new(SHORTEST_SEGMENT, LONGEST_SEGMENT, LONGEST_GROUP, MAX_SEGMENT_BYTES) }

fn has(list: &[String], name: &str) -> bool { list.iter().any(|entry| entry.eq_ignore_ascii_case(name)) }

/// The player takes the first audio track, so that one decides alone. Only AC-3 is passed over when the browser
/// cannot play it.
pub fn sound_fits(audio: &[&str], client: &WebPlayerClientDto) -> bool {
    let plays = |name: &&str| has(&client.audio, name);
    audio.is_empty() || audio.iter().find(|name| **name != "ac3" || plays(name)).is_some_and(plays)
}

async fn read<S>(
    source: S,
    client: WebPlayerClientDto,
    output: Output,
    on_codecs: Option<Arc<dyn Fn(TsCodecs) + Send + Sync>>,
) where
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
    loop {
        let (segments, done) = match body.next().await {
            Some(Ok(bytes)) => (cutter.push(&bytes), false),
            _ => (cutter.finish().into_iter().collect(), true),
        };
        if let Some(first) = segments.first().filter(|_| !checked) {
            checked = true;
            lock(&output.window).start_clock = first_clock(&first.data);
            let codecs = ts_codecs(&first.data).unwrap_or_default();
            if let Some(on_codecs) = &on_codecs {
                on_codecs(codecs.clone());
            }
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
        output.push(segments).await;
        if done {
            return;
        }
    }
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
            output.push(cutter.push(&buffer[..length])).await;
        }
        output.push(cutter.finish()).await;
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
        assert!(window.take(1).is_none());
        assert!(window.take(2).is_some(), "a late player still gets it");
        assert!(window.take(10).is_none());
        window.ended = true;
        assert!(window.playlist().ends_with("#EXT-X-ENDLIST\n"));
    }

    #[test]
    fn an_archive_keeps_what_the_viewer_did_not_take() {
        let mut window = Window { pace: Pace::Viewer, ..Window::default() };
        for _ in 0..5 {
            window.push(segment(2000, 188, false));
        }
        assert!(window.has_room());
        window.push(segment(2000, 188, false));
        assert!(!window.has_room(), "six wait for the viewer");
        let playlist = window.playlist();
        assert!(playlist.contains("#EXT-X-MEDIA-SEQUENCE:0\n") && playlist.contains("#EXT-X-START:TIME-OFFSET=0"));
        assert!(playlist.contains("seg-0.ts") && playlist.contains("seg-5.ts"));
        assert!(window.take(0).is_some());
        assert!(window.has_room());

        for number in 6..40 {
            window.push(segment(2000, 188, false));
            assert!(window.take(number).is_some());
        }
        assert_eq!((window.first, window.segments.len() as u64), (40 - READ_SEGMENTS, READ_SEGMENTS));
    }

    #[test]
    fn a_head_peek_does_not_move_taken_but_a_jump_ahead_does() {
        let mut window = Window { pace: Pace::Viewer, ..Window::default() };
        for _ in 0..6 {
            window.push(segment(2000, 188, false));
        }
        assert!(!window.has_room(), "six wait for the viewer");
        assert!(window.peek(0).is_some());
        assert_eq!(window.taken, 0, "a HEAD look must not count");
        assert!(!window.has_room(), "the reader still waits");
        // A jump ahead counts the skipped segments, or the reader waits for
        // segments nobody will ask for.
        assert!(window.take(5).is_some());
        assert_eq!(window.taken, 6);
        assert!(window.has_room());
    }

    #[tokio::test]
    async fn a_head_request_does_not_take_a_segment() {
        let ok = Body::from(short_ts(0x1B, 0x0F));
        let segments = start(async { Ok((ok, sound(0))) });
        assert_eq!(segments.ready().await, Ok(()));
        assert!(segments.peek_segment("seg-0.ts").is_some());
        assert_eq!(lock(&segments.window).taken, 0);
        assert!(segments.segment("seg-0.ts").is_some());
        assert_eq!(lock(&segments.window).taken, 1);
    }

    #[test]
    fn a_heavy_archive_drops_only_what_was_taken() {
        let mut window = Window { pace: Pace::Viewer, ..Window::default() };
        for _ in 0..4 {
            window.push(segment(2000, 16 * 1024 * 1024, false));
        }
        assert_eq!((window.first, window.has_room()), (0, false));
        assert!(window.take(0).is_some() && window.take(1).is_some());
        assert_eq!(window.first, 1, "the last one taken stays");
        assert!(window.has_room());
    }

    #[tokio::test(start_paused = true)]
    async fn the_reader_of_an_archive_waits_for_the_viewer() {
        let segments =
            PlayerSegments::start(std::future::pending(), client(), Pace::Viewer, Duration::from_secs(5), None);
        let (sender, _progress) = watch::channel(Progress::Waiting);
        let output = Output {
            window: Arc::clone(&segments.window),
            was_taken: Arc::clone(&segments.was_taken),
            progress: sender,
        };
        let reader = tokio::spawn(async move { output.push((0..8).map(|_| segment(2000, 188, false))).await });
        let wait = Duration::from_secs(3600);
        tokio::time::sleep(wait).await;
        assert_eq!(lock(&segments.window).segments.len(), 6);
        assert!(!reader.is_finished());
        for number in 0..3 {
            assert!(segments.segment(&format!("seg-{number}.ts")).is_some());
            tokio::time::sleep(wait).await;
        }
        assert!(reader.is_finished());
        assert_eq!(lock(&segments.window).segments.len(), 8);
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
        assert!(matches!(plan(&codecs("h264", &["aac", "ac3"]), &client(), &sound(0)).await, Ok(None)));
        assert!(matches!(plan(&codecs("h264", &["ac3", "aac"]), &client(), &sound(0)).await, Ok(None)));
        assert!(matches!(plan(&codecs("h264", &[]), &client(), &sound(0)).await, Ok(None)));
        let with_eac3 = WebPlayerClientDto { audio: vec!["aac".into(), "eac3".into()], ..client() };
        assert!(matches!(plan(&codecs("h264", &["eac3", "aac"]), &with_eac3, &sound(0)).await, Ok(None)));
        assert!(matches!(
            plan(&codecs("hevc", &["aac"]), &client(), &sound(1)).await,
            Err(WebPlayerRefusalDto::UnsupportedVideo)
        ));
        for audio in [&["ac3"][..], &["ac3", "eac3", "aac"][..], &["eac3", "aac"][..], &["mp2", "aac"][..]] {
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

    fn short_ts(video_type: u8, audio_type: u8) -> Vec<u8> {
        let mut ts = Vec::new();
        let table = |pid: u16, body: &[u8]| {
            let [high, low] = pid.to_be_bytes();
            let mut pkt = vec![0x47, 0x40 | (high & 0x1F), low, 0x10, 0x00];
            pkt.extend_from_slice(body);
            pkt.extend([0; 4]);
            pkt.resize(188, 0xFF);
            pkt
        };
        ts.extend(table(0, &[0x00, 0xB0, 13, 0, 1, 0xC1, 0, 0, 0, 1, 0xF0, 0]));
        ts.extend(table(
            0x1000,
            &[
                0x02, 0xB0, 23, 0, 1, 0xC1, 0, 0, 0xE1, 0x00, 0xF0, 0x00, video_type, 0xE1, 0x00, 0xF0, 0x00,
                audio_type, 0xE1, 0x01, 0xF0, 0x00,
            ],
        ));
        let mut key = vec![0x47, 0x41, 0x00, 0x30, 1, 0x40, 0, 0, 1, 0xE0, 0, 0, 0x80, 0, 0];
        key.resize(188, 0xFF);
        ts.extend(key);
        ts
    }

    #[tokio::test]
    async fn a_very_short_source_still_checks_codecs_on_finish() {
        let hevc = Body::from(short_ts(0x24, 0x0F));
        let segments = start(async { Ok((hevc, sound(0))) });
        assert_eq!(segments.ready().await, Err(WebPlayerRefusalDto::UnsupportedVideo));

        let ac3 = Body::from(short_ts(0x1B, 0x81));
        let segments = start(async { Ok((ac3, sound(0))) });
        assert_eq!(segments.ready().await, Err(WebPlayerRefusalDto::UnsupportedAudio));

        let ok = Body::from(short_ts(0x1B, 0x0F));
        let segments = start(async { Ok((ok, sound(0))) });
        assert_eq!(segments.ready().await, Ok(()));
        assert!(segments.segment("seg-0.ts").is_some());
    }

    #[tokio::test]
    async fn the_clock_of_the_source_tells_where_the_first_segment_begins() {
        let mut film = short_ts(0x1B, 0x0F);
        for second in [24_u32, 25] {
            let mut clock = vec![0x47, 0x01, 0x00, 0x20, 183, 0x10];
            clock.extend((second * 90_000 / 2).to_be_bytes());
            clock.extend([0x7E, 0]);
            clock.resize(188, 0xFF);
            film.extend(clock);
        }
        let segments = start(async { Ok((Body::from(film), sound(0))) });
        assert_eq!(segments.ready().await, Ok(()));
        assert_eq!(segments.start_clock(), Some(Duration::from_secs(24)));

        let without_clock = start(async { Ok((Body::from(short_ts(0x1B, 0x0F)), sound(0))) });
        assert_eq!(without_clock.ready().await, Ok(()));
        assert_eq!(without_clock.start_clock(), None);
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
        PlayerSegments::start(source, client(), Pace::Live, Duration::from_secs(5), None)
    }

    #[tokio::test]
    async fn the_codecs_are_told_before_a_refusal_and_only_once() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let told = Arc::clone(&seen);
        let on_codecs: Arc<dyn Fn(TsCodecs) + Send + Sync> =
            Arc::new(move |codecs| told.lock().expect("seen").push(codecs));
        let hevc = Body::from(short_ts(0x24, 0x0F));
        let segments = PlayerSegments::start(
            async { Ok((hevc, sound(0))) },
            client(),
            Pace::Live,
            Duration::from_secs(5),
            Some(on_codecs.clone()),
        );
        assert_eq!(segments.ready().await, Err(WebPlayerRefusalDto::UnsupportedVideo));
        assert_eq!(
            *seen.lock().expect("seen"),
            vec![TsCodecs { video: vec!["hevc"], audio: vec!["aac"] }],
            "told once, although the stream was refused"
        );

        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let told = Arc::clone(&seen);
        let on_codecs: Arc<dyn Fn(TsCodecs) + Send + Sync> =
            Arc::new(move |codecs| told.lock().expect("seen").push(codecs));
        let ok = Body::from(short_ts(0x1B, 0x0F));
        let segments = PlayerSegments::start(
            async { Ok((ok, sound(0))) },
            client(),
            Pace::Live,
            Duration::from_secs(5),
            Some(on_codecs),
        );
        assert_eq!(segments.ready().await, Ok(()));
        assert_eq!(*seen.lock().expect("seen"), vec![TsCodecs { video: vec!["h264"], audio: vec!["aac"] }]);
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
        let output = Output {
            window: Arc::clone(&segments.window),
            was_taken: Arc::clone(&segments.was_taken),
            progress: sender,
        };
        output.push([segment(2000, 188, false)]).await;
        output.refuse(WebPlayerRefusalDto::UnsupportedAudio);
        assert_eq!(*progress.borrow(), Progress::Running, "the first outcome counts");
    }
}
