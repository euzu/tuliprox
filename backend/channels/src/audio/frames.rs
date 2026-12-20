//! Encoded-frame parsing, frame-to-sample mapping, pacing, and silence.
//!
//! The encoder reader splits the encoder stdout byte stream into whole
//! frames. Each frame covers a fixed number of PCM samples per channel
//! (1152 for MP3 at 48 kHz, 1024 for AAC), so the reader maps frame
//! counts back to the feeder sample clock and stamps the title whose
//! transition falls into the frame that first carries the new track.

use std::time::Duration;
use tokio::time::Instant;

/// Samples per frame for MP3 (MPEG-1 Layer III) at 48 kHz.
pub const MP3_SAMPLES_PER_FRAME: u64 = 1152;
/// Samples per frame for AAC (one ADTS frame per AAC frame).
pub const AAC_SAMPLES_PER_FRAME: u64 = 1024;

/// Exact duration of `samples` per-channel samples at `rate` Hz.
/// Integer arithmetic only, so long streams keep exact deadlines.
pub fn samples_duration(samples: u64, rate: u32) -> Duration {
    if rate == 0 {
        return Duration::ZERO;
    }
    let nanos = (u128::from(samples) * 1_000_000_000) / u128::from(rate);
    Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

/// Builds `samples` of silent s16le PCM for `channels` channels.
/// The byte length is exactly `samples * channels * 2`. A sample
/// count whose byte length overflows `usize` yields an empty buffer
/// instead of wrapping into a huge allocation.
pub fn silence_pcm(samples: u64, channels: u16) -> Vec<u8> {
    let bytes = usize::try_from(samples)
        .ok()
        .and_then(|samples| samples.checked_mul(usize::from(channels)).and_then(|bytes| bytes.checked_mul(2)));
    bytes.map_or_else(Vec::new, |bytes| vec![0u8; bytes])
}

/// Pacing by absolute deadlines. The deadline for a sample total is
/// derived from the anchor every time, never accumulated from sleeps,
/// so clock drift cannot build up over a long stream.
#[derive(Debug, Clone, Copy)]
pub struct Pacer {
    anchor: Instant,
    lead: Duration,
    rate: u32,
}

impl Pacer {
    pub fn new(anchor: Instant, lead: Duration, rate: u32) -> Self { Self { anchor, lead, rate } }

    pub fn anchor(&self) -> Instant { self.anchor }

    /// Instant by which `samples` (counted from the anchor) must be fed.
    /// Feeding runs `lead` ahead of real time, so the deadline is the
    /// sample time minus the lead, clamped at the anchor.
    pub fn deadline(&self, samples: u64) -> Instant {
        let audio = samples_duration(samples, self.rate);
        let ahead = audio.checked_sub(self.lead).unwrap_or(Duration::ZERO);
        self.anchor.checked_add(ahead).unwrap_or(self.anchor)
    }
}

/// One parsed frame header: total frame length in bytes (header included)
/// and how many per-channel samples the frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameHeader {
    pub len: usize,
    pub samples: u64,
}

const MP3_BITRATES_V1: [u32; 14] = [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
const MP3_BITRATES_V2: [u32; 14] = [8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
const MP3_SAMPLE_RATES: [[u32; 3]; 3] = [[44100, 48000, 32000], [22050, 24000, 16000], [11025, 12000, 8000]];

/// Parses an MPEG audio Layer III header. Other layers and free-format
/// bitrates are rejected: the station encoder only emits Layer III CBR.
pub fn mp3_frame_header(bytes: &[u8]) -> Option<FrameHeader> {
    let [b0, b1, b2, ..] = bytes else { return None };
    if *b0 != 0xFF || b1 & 0xE0 != 0xE0 {
        return None;
    }
    // Version bits: 11 = MPEG-1, 10 = MPEG-2, 00 = MPEG-2.5, 01 reserved.
    let version = (b1 >> 3) & 0b11;
    if version == 0b01 {
        return None;
    }
    // Layer bits 01 = Layer III; anything else is not our stream.
    if (b1 >> 1) & 0b11 != 0b01 {
        return None;
    }
    let bitrate_index = usize::from((b2 >> 4) & 0x0F);
    if bitrate_index == 0 || bitrate_index == 15 {
        return None;
    }
    let sample_rate_index = usize::from((b2 >> 2) & 0b11);
    if sample_rate_index == 3 {
        return None;
    }
    let padding = u32::from((b2 >> 1) & 1);
    let (table, row, coefficient, samples) = match version {
        0b11 => (MP3_BITRATES_V1, 0, 144, MP3_SAMPLES_PER_FRAME),
        0b10 => (MP3_BITRATES_V2, 1, 72, 576),
        _ => (MP3_BITRATES_V2, 2, 72, 576),
    };
    let bitrate = table[bitrate_index - 1] * 1000;
    let sample_rate = MP3_SAMPLE_RATES[row][sample_rate_index];
    let len = usize::try_from(coefficient * bitrate / sample_rate + padding).ok()?;
    if len < 4 {
        return None;
    }
    Some(FrameHeader { len, samples })
}

/// Total ADTS frame length from its header, header included.
pub fn adts_frame_header(bytes: &[u8]) -> Option<FrameHeader> {
    let [b0, b1, _b2, b3, b4, b5, ..] = bytes else { return None };
    if *b0 != 0xFF || b1 & 0xF0 != 0xF0 {
        return None;
    }
    let len = (usize::from(b3 & 0x03) << 11) | (usize::from(*b4) << 3) | usize::from(*b5 >> 5);
    if len < 7 {
        return None;
    }
    Some(FrameHeader { len, samples: AAC_SAMPLES_PER_FRAME })
}

/// Title owning the encoded frame interval `[start, end)` of samples:
/// the last transition strictly before the interval end. A transition
/// exactly at the interval end belongs to the next frame, and one
/// inside the interval makes this frame the first with the new track.
pub fn title_for_range(transitions: &[(u64, String)], frame_start: u64, frame_end: u64) -> Option<String> {
    transitions.iter().rev().find(|(pos, _)| *pos < frame_end).map(|(_, title)| title.clone()).or_else(|| {
        // No transition before the end: the frame start still selects
        // nothing; callers keep the previous tag in that case.
        let _ = frame_start;
        None
    })
}

/// Streaming frame splitter over an encoder stdout buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    Mp3,
    Aac,
}

impl FrameKind {
    pub fn header(self, bytes: &[u8]) -> Option<FrameHeader> {
        match self {
            Self::Mp3 => mp3_frame_header(bytes),
            Self::Aac => adts_frame_header(bytes),
        }
    }

    fn sync_tail_bytes(self) -> usize {
        match self {
            Self::Mp3 => 3,
            Self::Aac => 5,
        }
    }
}

/// Splits one complete frame off the front of `buffer` when present.
/// Bytes before the next frame sync (ID3 tags, muxer padding) are
/// dropped. Returns `None` while only a partial frame is buffered;
/// the caller reads more and retries. On EOF the caller drops whatever
/// partial bytes remain.
pub fn pop_frame(buffer: &mut Vec<u8>, kind: FrameKind) -> Option<(Vec<u8>, u64)> {
    loop {
        if buffer.is_empty() {
            return None;
        }
        let skip = id3_skip(buffer, kind)?;
        if skip > 0 {
            buffer.drain(..skip);
            continue;
        }
        let start = find_sync(buffer, kind);
        let Some(start) = start else {
            // No sync yet. Keep only a possible partial header tail.
            let tail = kind.sync_tail_bytes();
            if buffer.len() > tail {
                let keep = buffer.len() - tail;
                buffer.drain(..keep);
            }
            return None;
        };
        if start > 0 {
            buffer.drain(..start);
            continue;
        }
        let header = kind.header(buffer)?;
        if buffer.len() < header.len {
            return None;
        }
        let frame: Vec<u8> = buffer.drain(..header.len).collect();
        return Some((frame, header.samples));
    }
}

fn find_sync(buffer: &[u8], kind: FrameKind) -> Option<usize> {
    if buffer.len() < 4 {
        return None;
    }
    (0..=buffer.len() - 4).find(|index| kind.header(&buffer[*index..]).is_some())
}

/// Bytes of an `ID3v2` header at the buffer front, or `0` when absent.
/// Returns `None` while the header or tag body is incomplete.
fn id3_skip(buffer: &[u8], kind: FrameKind) -> Option<usize> {
    if kind != FrameKind::Mp3 || buffer.len() < 3 || &buffer[..3] != b"ID3" {
        return Some(0);
    }
    if buffer.len() < 10 {
        return None;
    }
    let size = (usize::from(buffer[6] & 0x7F) << 21)
        | (usize::from(buffer[7] & 0x7F) << 14)
        | (usize::from(buffer[8] & 0x7F) << 7)
        | usize::from(buffer[9] & 0x7F);
    let footer = if buffer[5] & 0x10 != 0 { 10 } else { 0 };
    let total = 10usize.saturating_add(size).saturating_add(footer);
    if buffer.len() < total {
        return None;
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_duration_is_exact() {
        assert_eq!(samples_duration(48_000, 48_000), Duration::from_secs(1));
        assert_eq!(samples_duration(1152, 48_000), Duration::from_millis(24));
        assert_eq!(samples_duration(1, 48_000), Duration::from_nanos(20_833));
        assert_eq!(samples_duration(0, 48_000), Duration::ZERO);
        assert_eq!(samples_duration(48_000, 0), Duration::ZERO);
        assert_eq!(samples_duration(10_000 * 960, 48_000), Duration::from_secs(200));
    }

    #[tokio::test(start_paused = true)]
    async fn pacer_deadlines_do_not_drift_after_10k_periods() {
        let anchor = Instant::now();
        let pacer = Pacer::new(anchor, Duration::ZERO, 48_000);
        let mut samples = 0u64;
        for _ in 0..10_000 {
            samples += 960; // 20 ms per period at 48 kHz
            tokio::time::sleep_until(pacer.deadline(samples)).await;
        }
        assert_eq!(samples, 9_600_000);
        assert_eq!(Instant::now(), anchor + Duration::from_secs(200));
        assert_eq!(pacer.deadline(samples), anchor + Duration::from_secs(200));
    }

    #[test]
    fn pacer_lead_runs_ahead_of_real_time() {
        let anchor = Instant::now();
        let pacer = Pacer::new(anchor, Duration::from_secs(2), 48_000);
        // The first two seconds of audio are due immediately.
        assert_eq!(pacer.deadline(0), anchor);
        assert_eq!(pacer.deadline(48_000), anchor);
        assert_eq!(pacer.deadline(96_000), anchor);
        // After that, deadlines track the sample clock minus the lead.
        assert_eq!(pacer.deadline(144_000), anchor + Duration::from_secs(1));
        assert_eq!(pacer.deadline(9_600_000), anchor + Duration::from_secs(198));
    }

    #[test]
    fn silence_length_is_exact() {
        assert_eq!(silence_pcm(0, 2).len(), 0);
        assert_eq!(silence_pcm(1, 2).len(), 4);
        assert_eq!(silence_pcm(48_000, 2).len(), 192_000);
        assert_eq!(silence_pcm(960, 2), vec![0u8; 3840]);
        assert_eq!(samples_duration(48_000, 48_000), Duration::from_secs(1));
    }

    fn mp3_frame(bitrate_byte: u8, total_len: usize) -> Vec<u8> {
        let mut frame = vec![0u8; total_len];
        frame[0] = 0xFF;
        frame[1] = 0xFB;
        frame[2] = bitrate_byte;
        frame[3] = 0x00;
        frame
    }

    #[test]
    fn mp3_header_at_48khz_128k_is_exact() {
        // FF FB 94: MPEG-1 Layer III, bitrate index 9 = 128 kbit/s,
        // sampling index 1 = 48 kHz, no padding -> 144 * 128000 / 48000.
        let header = mp3_frame_header(&mp3_frame(0x94, 384)).unwrap();
        assert_eq!(header, FrameHeader { len: 384, samples: 1152 });
        assert_eq!(mp3_frame_header(&mp3_frame(0x96, 385)).unwrap().len, 385);
        // 320 kbit/s: 144 * 320000 / 48000 = 960.
        assert_eq!(mp3_frame_header(&mp3_frame(0xE4, 960)).unwrap().len, 960);
        // MPEG-2 Layer III at 24 kHz, 64 kbit/s (FF F3 84): 72 * 64000 / 24000.
        let v2 = [0xFF, 0xF3, 0x84, 0x00];
        assert_eq!(mp3_frame_header(&v2), Some(FrameHeader { len: 192, samples: 576 }));
    }

    #[test]
    fn mp3_header_rejects_bad_sync_layer_and_bitrate() {
        assert_eq!(mp3_frame_header(&[0x00, 0xFB, 0x90, 0x00]), None);
        assert_eq!(mp3_frame_header(&[0xFF, 0x00, 0x90, 0x00]), None);
        assert_eq!(mp3_frame_header(&[0xFF, 0xFB, 0x00, 0x00]), None); // free format
        assert_eq!(mp3_frame_header(&[0xFF, 0xFB, 0xF9, 0x00]), None); // bad bitrate index
        assert_eq!(mp3_frame_header(&[0xFF]), None);
    }

    fn adts_frame(total_len: usize) -> Vec<u8> {
        let mut frame = vec![0xAAu8; total_len];
        frame[0] = 0xFF;
        frame[1] = 0xF1;
        frame[2] = 0x4C;
        frame[3] = 0x80 | u8::try_from((total_len >> 11) & 0x03).unwrap();
        frame[4] = u8::try_from((total_len >> 3) & 0xFF).unwrap();
        frame[5] = (u8::try_from(total_len & 0x07).unwrap() << 5) | 0x1F;
        frame[6] = 0xFC;
        frame
    }

    #[test]
    fn adts_header_length_is_exact() {
        assert_eq!(adts_frame_header(&adts_frame(20)), Some(FrameHeader { len: 20, samples: 1024 }));
        assert_eq!(adts_frame_header(&adts_frame(200)).unwrap().len, 200);
        assert_eq!(adts_frame_header(&adts_frame(1500)).unwrap().len, 1500);
        assert_eq!(adts_frame_header(&[0xFF, 0xF1, 0x4C, 0x80]), None);
        assert_eq!(adts_frame_header(&[0x00, 0xF1, 0x4C, 0x80, 0x02, 0x80, 0xFC]), None);
    }

    #[test]
    fn pop_frame_waits_for_a_full_frame_and_splits_the_next() {
        let frame = mp3_frame(0x94, 384);
        let mut buffer = frame[..100].to_vec();
        assert_eq!(pop_frame(&mut buffer, FrameKind::Mp3), None);
        buffer.extend_from_slice(&frame[100..]);
        buffer.extend_from_slice(&mp3_frame(0x94, 384));
        let (first, samples) = pop_frame(&mut buffer, FrameKind::Mp3).unwrap();
        assert_eq!((first.len(), samples, first[..4].to_vec()), (384, 1152, vec![0xFF, 0xFB, 0x94, 0x00]));
        let (second, _) = pop_frame(&mut buffer, FrameKind::Mp3).unwrap();
        assert_eq!(second.len(), 384);
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn pop_frame_skips_id3_and_garbage_before_sync() {
        // ID3v2 header with a 5-byte tag body, then one MP3 frame.
        let mut buffer = b"ID3".to_vec();
        buffer.extend_from_slice(&[3, 0, 0, 0, 0, 0, 5]);
        buffer.extend_from_slice(b"hello");
        buffer.extend_from_slice(&mp3_frame(0x94, 384));
        let (frame, _) = pop_frame(&mut buffer, FrameKind::Mp3).unwrap();
        assert_eq!(frame.len(), 384);
        assert_eq!(buffer.len(), 0);

        let mut buffer = vec![0x00, 0x11, 0x22];
        buffer.extend_from_slice(&adts_frame(20));
        let (frame, samples) = pop_frame(&mut buffer, FrameKind::Aac).unwrap();
        assert_eq!((frame.len(), samples), (20, 1024));
    }

    #[test]
    fn pop_frame_waits_for_split_id3v2_header_without_panicking() {
        // 10-byte ID3v2 header declaring a 10-byte body (total 20 bytes),
        // split after 12 bytes before the body completes.
        let mut full = b"ID3".to_vec();
        full.extend_from_slice(&[3, 0, 0, 0, 0, 0, 10]);
        full.extend_from_slice(b"0123456789");
        let expected_frame = mp3_frame(0x94, 384);
        full.extend_from_slice(&expected_frame);

        let mut buffer = full[..12].to_vec();
        assert_eq!(pop_frame(&mut buffer, FrameKind::Mp3), None);
        assert_eq!(buffer.len(), 12);

        buffer.extend_from_slice(&full[12..]);
        let (frame, samples) = pop_frame(&mut buffer, FrameKind::Mp3).unwrap();
        assert_eq!((frame, samples), (expected_frame.clone(), 1152));
        assert_eq!(buffer.len(), 0);

        // Also cover ID3v2 with footer flag (0x10 -> +10 footer bytes, total 25 bytes).
        let mut with_footer = b"ID3".to_vec();
        with_footer.extend_from_slice(&[3, 0, 0x10, 0, 0, 0, 5]);
        with_footer.extend_from_slice(b"hello");
        with_footer.extend_from_slice(b"0123456789");
        with_footer.extend_from_slice(&expected_frame);
        let mut buffer = with_footer[..20].to_vec();
        assert_eq!(pop_frame(&mut buffer, FrameKind::Mp3), None);
        buffer.extend_from_slice(&with_footer[20..]);
        let (frame, samples) = pop_frame(&mut buffer, FrameKind::Mp3).unwrap();
        assert_eq!((frame, samples), (expected_frame, 1152));
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn pop_frame_preserves_partial_adts_header_across_reads() {
        let expected_frame = adts_frame(20);
        let mut buffer = vec![0x11, 0x22];
        buffer.extend_from_slice(&expected_frame[..5]);
        assert_eq!(pop_frame(&mut buffer, FrameKind::Aac), None);
        assert_eq!(buffer, expected_frame[..5]);

        buffer.extend_from_slice(&expected_frame[5..]);
        let (frame, samples) = pop_frame(&mut buffer, FrameKind::Aac).unwrap();
        assert_eq!((frame, samples), (expected_frame, 1024));
        assert_eq!(buffer.len(), 0);
    }

    #[test]
    fn title_for_range_switches_at_the_first_carrying_frame() {
        let transitions = vec![(0u64, "A".to_string()), (115_200, "B".to_string())];
        // Frame 99 covers [114048, 115200): still A. Frame 100 starts at
        // the transition and is the first B frame.
        assert_eq!(title_for_range(&transitions, 114_048, 115_200).as_deref(), Some("A"));
        assert_eq!(title_for_range(&transitions, 115_200, 116_352).as_deref(), Some("B"));
        // A transition inside a frame stamps that very frame.
        let inside = vec![(0u64, "A".to_string()), (115_201, "B".to_string())];
        assert_eq!(title_for_range(&inside, 115_200, 116_352).as_deref(), Some("B"));
        assert_eq!(title_for_range(&inside, 114_048, 115_200).as_deref(), Some("A"));
        // AAC cadence: 1024 samples per frame, transition at sample 2048.
        let aac = vec![(0u64, "A".to_string()), (2048, "B".to_string())];
        assert_eq!(title_for_range(&aac, 1024, 2048).as_deref(), Some("A"));
        assert_eq!(title_for_range(&aac, 2048, 3072).as_deref(), Some("B"));
        assert_eq!(title_for_range(&[], 0, 1152), None);
        assert_eq!(MP3_SAMPLES_PER_FRAME, 1152);
        assert_eq!(AAC_SAMPLES_PER_FRAME, 1024);
    }

    #[test]
    fn silence_pcm_overflow_yields_empty_buffer_instead_of_panicking() {
        assert_eq!(silence_pcm(3, 2), vec![0u8; 12]);
        assert!(silence_pcm(u64::MAX, 2).is_empty(), "overflow must not wrap into a huge allocation");
        assert!(silence_pcm(u64::MAX / 2, 2).is_empty(), "byte count past usize must not wrap");
    }
}
