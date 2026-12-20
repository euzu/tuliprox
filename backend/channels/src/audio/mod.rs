//! Radio audio pipeline: ffmpeg decode to PCM, paced Rust feeding, one
//! long-lived ffmpeg encoder per station, and ICY metadata interleaving.
//!
//! A short-lived decoder ffmpeg per track produces raw PCM (s16le, 48 kHz,
//! stereo). The feeder writes that PCM into one encoder ffmpeg per station
//! (MP3 via libmp3lame or AAC in ADTS), paced by sample count against a
//! monotonic anchor. The encoder reader parses encoded frames, maps frame
//! counts back to PCM samples, stamps each fan-out chunk with the track
//! title that owns the audio, and never lets a slow listener block it.

pub mod frames;
pub mod icy;
pub mod pipeline;

pub use icy::IcyInterleaver;
pub use pipeline::{AudioHandle, AudioPipeline, AudioSettings, CodecKind, TrackInfo, TrackSource};

#[cfg(test)]
mod tests {
    use super::pipeline::format_track_title;

    #[test]
    fn track_title_joins_artist_and_title() {
        assert_eq!(format_track_title("Pink Floyd", "Time"), "Pink Floyd - Time");
        assert_eq!(format_track_title("  Pink Floyd ", " Time "), "Pink Floyd - Time");
        assert_eq!(format_track_title("", "Time"), "Time");
        assert_eq!(format_track_title("Pink Floyd", ""), "Pink Floyd");
        assert_eq!(format_track_title("", ""), "");
    }
}
