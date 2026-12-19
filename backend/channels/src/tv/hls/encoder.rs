//! ffmpeg argument builders of the TV encoder.
//!
//! One invocation transcodes one [`ChunkPlan`]: input seek to the
//! chunk position, scale and pad to the profile resolution keeping
//! aspect, constant 25 fps (see the module doc in [`super`]),
//! yuv420p, H.264 plus AAC 48 kHz stereo with single pass
//! `loudnorm`, a fixed 2 s GOP, 4 s segments, and an
//! `-output_ts_offset` that continues the media timeline across
//! chunks and items. Pure builders, exact vectors in tests.

use super::{segment_file_name, ChunkPlan, TvHlsSettings, TvHwaccel};
use std::path::Path;

/// Formats milliseconds as ffmpeg seconds: whole seconds plain,
/// otherwise three decimals (`61.500`).
fn format_seconds(ms: u64) -> String {
    if ms % 1000 == 0 {
        (ms / 1000).to_string()
    } else {
        format!("{}.{:03}", ms / 1000, ms % 1000)
    }
}

fn gop_frames(settings: &TvHlsSettings) -> u32 { settings.profile.fps.saturating_mul(2).max(1) }

/// Device of the vaapi and qsv paths when none is configured.
fn hw_device(settings: &TvHlsSettings) -> String {
    settings.hwaccel_device.clone().unwrap_or_else(|| "/dev/dri/renderD128".to_string())
}

/// Global hardware initialisation arguments (before all inputs).
fn hw_global_args(settings: &TvHlsSettings, hwaccel: TvHwaccel) -> Vec<String> {
    match hwaccel {
        TvHwaccel::Vaapi => vec![
            "-init_hw_device".into(),
            format!("vaapi=va:{}", hw_device(settings)),
            "-filter_hw_device".into(),
            "va".into(),
        ],
        TvHwaccel::Qsv => vec![
            "-init_hw_device".into(),
            format!("qsv=qs:{}", hw_device(settings)),
            "-filter_hw_device".into(),
            "qs".into(),
        ],
        TvHwaccel::None | TvHwaccel::Nvenc | TvHwaccel::Videotoolbox => Vec::new(),
    }
}

/// Per-input hardware decode arguments (before `-i`).
fn hw_input_args(hwaccel: TvHwaccel) -> Vec<String> {
    match hwaccel {
        TvHwaccel::None => Vec::new(),
        TvHwaccel::Vaapi => vec!["-hwaccel".into(), "vaapi".into()],
        TvHwaccel::Nvenc => vec!["-hwaccel".into(), "cuda".into()],
        TvHwaccel::Qsv => vec!["-hwaccel".into(), "qsv".into()],
        TvHwaccel::Videotoolbox => vec!["-hwaccel".into(), "videotoolbox".into()],
    }
}

/// Video filter chain from input 0 to label `vout`. A slate
/// without text (`slate_text` false) is the plain color card: the
/// retry shape for hosts where `drawtext` finds no font.
fn video_filter(settings: &TvHlsSettings, hwaccel: TvHwaccel, slate: bool, slate_text: bool) -> String {
    let profile = &settings.profile;
    let (width, height, fps) = (profile.width, profile.height, profile.fps);
    let chain = if slate && slate_text {
        let fontsize = (height / 12).max(8);
        format!(
            "fps={fps},drawtext=text='Off air':fontcolor=white:fontsize={fontsize}:x=(w-text_w)/2:y=(h-text_h)/2:box=1:boxcolor=black@0.6"
        )
    } else if slate {
        format!("fps={fps}")
    } else {
        // setsar first: an anamorphic source must land on square
        // pixels before the fit scale measures its aspect, or the
        // pad bars come out wrong.
        format!(
            "setsar=1,scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2,fps={fps}"
        )
    };
    match hwaccel {
        TvHwaccel::None | TvHwaccel::Videotoolbox | TvHwaccel::Nvenc => format!("{chain},format=yuv420p"),
        TvHwaccel::Vaapi => format!("{chain},format=nv12,hwupload"),
        TvHwaccel::Qsv => format!("{chain},format=nv12"),
    }
}

/// Audio filter chain to label `aout`: single pass
/// loudnorm, then the encoder rate, layout and sample format.
fn audio_filter() -> &'static str {
    "loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo"
}

/// Video encoder arguments (after the maps).
fn video_encoder_args(settings: &TvHlsSettings, hwaccel: TvHwaccel) -> Vec<String> {
    let profile = &settings.profile;
    let bitrate = format!("{}k", profile.video_bitrate_kbps);
    let gop = gop_frames(settings).to_string();
    let mut args: Vec<String> = Vec::new();
    let push = |args: &mut Vec<String>, parts: &[&str]| args.extend(parts.iter().map(|part| (*part).to_string()));
    match hwaccel {
        TvHwaccel::None => {
            push(
                &mut args,
                &["-c:v", "libx264", "-preset", "veryfast", "-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize"],
            );
            args.push(format!("{}k", profile.video_bitrate_kbps.saturating_mul(2)));
            push(&mut args, &["-pix_fmt", "yuv420p", "-profile:v", "high"]);
        }
        TvHwaccel::Vaapi => {
            push(&mut args, &["-c:v", "h264_vaapi", "-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize"]);
            args.push(format!("{}k", profile.video_bitrate_kbps.saturating_mul(2)));
            push(&mut args, &["-profile:v", "high"]);
        }
        TvHwaccel::Nvenc => {
            push(
                &mut args,
                &["-c:v", "h264_nvenc", "-preset", "p4", "-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize"],
            );
            args.push(format!("{}k", profile.video_bitrate_kbps.saturating_mul(2)));
            push(&mut args, &["-profile:v", "high"]);
        }
        TvHwaccel::Qsv => {
            push(
                &mut args,
                &["-c:v", "h264_qsv", "-preset", "medium", "-b:v", &bitrate, "-maxrate", &bitrate, "-bufsize"],
            );
            args.push(format!("{}k", profile.video_bitrate_kbps.saturating_mul(2)));
            push(&mut args, &["-profile:v", "high"]);
        }
        TvHwaccel::Videotoolbox => {
            push(&mut args, &["-c:v", "h264_videotoolbox", "-b:v", &bitrate, "-profile:v", "high"]);
        }
    }
    push(&mut args, &["-g", &gop, "-keyint_min", &gop, "-sc_threshold", "0"]);
    args
}

/// Full argument vector of one chunk transcode. `channel_dir` is
/// the directory segments and the temporary segmenter playlist are
/// written to; `first_segment` is the global index of the first
/// segment this process writes. Slate chunks carry the drawtext
/// card; see [`build_ffmpeg_args_with_slate_text`] for the plain
/// retry shape.
pub fn build_ffmpeg_args(
    settings: &TvHlsSettings,
    chunk: &ChunkPlan,
    channel_dir: &Path,
    first_segment: u64,
    hwaccel: TvHwaccel,
) -> Vec<String> {
    build_ffmpeg_args_with_slate_text(settings, chunk, channel_dir, first_segment, hwaccel, true)
}

/// Like [`build_ffmpeg_args`], but a slate chunk renders without
/// the drawtext card when `slate_text` is false: plain color plus
/// silent audio. File chunks ignore the flag.
pub fn build_ffmpeg_args_with_slate_text(
    settings: &TvHlsSettings,
    chunk: &ChunkPlan,
    channel_dir: &Path,
    first_segment: u64,
    hwaccel: TvHwaccel,
    slate_text: bool,
) -> Vec<String> {
    build_ffmpeg_args_with_options(settings, chunk, channel_dir, first_segment, hwaccel, slate_text, true)
}

/// Like [`build_ffmpeg_args_with_slate_text`], plus `has_audio`:
/// when false for a file chunk, synthesizes silent stereo audio via
/// `anullsrc` instead of mapping `[0:a]`.
pub fn build_ffmpeg_args_with_options(
    settings: &TvHlsSettings,
    chunk: &ChunkPlan,
    _channel_dir: &Path,
    first_segment: u64,
    hwaccel: TvHwaccel,
    slate_text: bool,
    has_audio: bool,
) -> Vec<String> {
    let profile = &settings.profile;
    let slate = chunk.source_path.is_none();
    let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-nostdin".into()];
    args.extend(hw_global_args(settings, hwaccel));
    if !slate && chunk.seek_ms > 0 {
        args.push("-ss".into());
        args.push(format_seconds(chunk.seek_ms));
    }
    if let Some(path) = &chunk.source_path {
        args.extend(hw_input_args(hwaccel));
        args.push("-i".into());
        args.push(path.to_string_lossy().into_owned());
        if !has_audio {
            args.push("-f".into());
            args.push("lavfi".into());
            args.push("-i".into());
            args.push("anullsrc=channel_layout=stereo:sample_rate=48000".into());
        }
    } else {
        args.push("-f".into());
        args.push("lavfi".into());
        args.push("-i".into());
        args.push(format!("color=c=0x232323:size={}x{}:rate={}", profile.width, profile.height, profile.fps));
        args.push("-f".into());
        args.push("lavfi".into());
        args.push("-i".into());
        args.push("anullsrc=channel_layout=stereo:sample_rate=48000".into());
    }
    let audio_input = usize::from(slate || !has_audio);
    let filter = format!(
        "[0:v]{}[vout];[{audio_input}:a]{}[aout]",
        video_filter(settings, hwaccel, slate, slate_text),
        audio_filter()
    );
    args.push("-filter_complex".into());
    args.push(filter);
    args.push("-map".into());
    args.push("[vout]".into());
    args.push("-map".into());
    args.push("[aout]".into());
    args.extend(video_encoder_args(settings, hwaccel));
    args.extend(
        ["-c:a", "aac", "-b:a", &format!("{}k", profile.audio_bitrate_kbps), "-ar", "48000", "-ac", "2"]
            .iter()
            .map(|part| (*part).to_string()),
    );
    args.push("-t".into());
    args.push(format_seconds(chunk.take_ms));
    args.push("-output_ts_offset".into());
    args.push(format_seconds(chunk.ts_offset_ms));
    args.push("-f".into());
    args.push("hls".into());
    args.push("-hls_time".into());
    args.push(format_seconds(settings.segment_ms));
    args.push("-hls_list_size".into());
    args.push("0".into());
    args.push("-start_number".into());
    args.push(first_segment.to_string());
    args.push("-hls_segment_filename".into());
    // Only the plain template carries the %06d spec: a %<digits>d
    // sequence anywhere in an absolute path (the percent-encoded
    // channel directory, the storage dir) would expand as a width
    // specifier instead. The caller runs the process with the
    // channel directory as its working directory, so the playlist
    // output stays the plain file name: a relative channel dir
    // would otherwise be prefixed twice.
    args.push(segment_file_name(0).replace("000000", "%06d"));
    args.push("ffmpeg.m3u8".to_string());
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tv::hls::{ChunkPlan, TvHlsSettings, TvHwaccel, TvProfileSettings};
    use std::path::{Path, PathBuf};

    fn settings(hwaccel: TvHwaccel) -> TvHlsSettings { TvHlsSettings { hwaccel, ..TvHlsSettings::default() } }

    fn file_chunk() -> ChunkPlan {
        ChunkPlan {
            candidate_id: "a".into(),
            source_path: Some(PathBuf::from("/media/a.mkv")),
            seek_ms: 61_500,
            take_ms: 3000,
            ts_offset_ms: 12_000,
            discontinuity: false,
            first_in_item: true,
        }
    }

    fn slate_chunk() -> ChunkPlan {
        ChunkPlan {
            candidate_id: "slate".into(),
            source_path: None,
            seek_ms: 0,
            take_ms: 8000,
            ts_offset_ms: 0,
            discontinuity: false,
            first_in_item: true,
        }
    }

    #[test]
    fn format_seconds_is_exact() {
        assert_eq!(format_seconds(0), "0");
        assert_eq!(format_seconds(6_000), "6");
        assert_eq!(format_seconds(61_500), "61.500");
        assert_eq!(format_seconds(1), "0.001");
    }

    #[test]
    fn software_file_args_are_exact() {
        let args =
            build_ffmpeg_args(&settings(TvHwaccel::None), &file_chunk(), Path::new("/chan"), 12, TvHwaccel::None);
        assert_eq!(
            args,
            vec![
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-ss", "61.500",
                "-i", "/media/a.mkv",
                "-filter_complex",
                "[0:v]setsar=1,scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2,fps=25,format=yuv420p[vout];[0:a]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo[aout]",
                "-map", "[vout]", "-map", "[aout]",
                "-c:v", "libx264", "-preset", "veryfast", "-b:v", "4000k", "-maxrate", "4000k", "-bufsize", "8000k",
                "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
                "-t", "3", "-output_ts_offset", "12",
                "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-start_number", "12",
                "-hls_segment_filename", "seg-%06d.ts", "ffmpeg.m3u8",
            ]
        );
    }

    #[test]
    fn profile_1080_scales_to_1920x1080_and_uses_its_bitrates() {
        let mut s = settings(TvHwaccel::None);
        s.profile = TvProfileSettings::new(1920, 1080, 8000, 256);
        let args = build_ffmpeg_args(&s, &file_chunk(), Path::new("/chan"), 0, TvHwaccel::None);
        let filter = args.iter().find(|arg| arg.starts_with("[0:v]")).unwrap();
        assert!(
            filter.starts_with("[0:v]setsar=1,scale=1920:1080:force_original_aspect_ratio=decrease,pad=1920:1080:"),
            "{filter}"
        );
        assert!(args.windows(2).any(|w| w == ["-b:v", "8000k"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "256k"]));
    }

    #[test]
    fn file_filter_normalizes_sar_before_the_fit_scale() {
        let args = build_ffmpeg_args(&settings(TvHwaccel::None), &file_chunk(), Path::new("/chan"), 0, TvHwaccel::None);
        let filter = args.iter().find(|arg| arg.starts_with("[0:v]")).unwrap();
        assert!(
            filter.starts_with("[0:v]setsar=1,scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:"),
            "{filter}"
        );
    }

    #[test]
    fn zero_seek_omits_ss() {
        let mut chunk = file_chunk();
        chunk.seek_ms = 0;
        let args = build_ffmpeg_args(&settings(TvHwaccel::None), &chunk, Path::new("/c"), 0, TvHwaccel::None);
        assert!(!args.iter().any(|arg| arg == "-ss"));
        assert_eq!(args[4], "-i");
    }

    #[test]
    fn slate_args_use_lavfi_card_and_silent_audio() {
        let args =
            build_ffmpeg_args(&settings(TvHwaccel::None), &slate_chunk(), Path::new("/chan"), 0, TvHwaccel::None);
        assert_eq!(
            args,
            vec![
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-f", "lavfi", "-i", "color=c=0x232323:size=1280x720:rate=25",
                "-f", "lavfi", "-i", "anullsrc=channel_layout=stereo:sample_rate=48000",
                "-filter_complex",
                "[0:v]fps=25,drawtext=text='Off air':fontcolor=white:fontsize=60:x=(w-text_w)/2:y=(h-text_h)/2:box=1:boxcolor=black@0.6,format=yuv420p[vout];[1:a]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo[aout]",
                "-map", "[vout]", "-map", "[aout]",
                "-c:v", "libx264", "-preset", "veryfast", "-b:v", "4000k", "-maxrate", "4000k", "-bufsize", "8000k",
                "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
                "-t", "8", "-output_ts_offset", "0",
                "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-start_number", "0",
                "-hls_segment_filename", "seg-%06d.ts", "ffmpeg.m3u8",
            ]
        );
    }

    #[test]
    fn slate_without_text_is_plain_color_and_silent_audio() {
        let args = build_ffmpeg_args_with_slate_text(
            &settings(TvHwaccel::None),
            &slate_chunk(),
            Path::new("/chan"),
            0,
            TvHwaccel::None,
            false,
        );
        assert_eq!(
            args,
            vec![
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-f", "lavfi", "-i", "color=c=0x232323:size=1280x720:rate=25",
                "-f", "lavfi", "-i", "anullsrc=channel_layout=stereo:sample_rate=48000",
                "-filter_complex",
                "[0:v]fps=25,format=yuv420p[vout];[1:a]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo[aout]",
                "-map", "[vout]", "-map", "[aout]",
                "-c:v", "libx264", "-preset", "veryfast", "-b:v", "4000k", "-maxrate", "4000k", "-bufsize", "8000k",
                "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
                "-t", "8", "-output_ts_offset", "0",
                "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-start_number", "0",
                "-hls_segment_filename", "seg-%06d.ts", "ffmpeg.m3u8",
            ]
        );
        assert!(!args.iter().any(|arg| arg.contains("drawtext")), "plain slate has no drawtext: {args:?}");
    }

    #[test]
    fn slate_text_flag_leaves_file_chunks_unchanged() {
        let with_text = build_ffmpeg_args_with_slate_text(
            &settings(TvHwaccel::None),
            &file_chunk(),
            Path::new("/chan"),
            12,
            TvHwaccel::None,
            true,
        );
        let without_text = build_ffmpeg_args_with_slate_text(
            &settings(TvHwaccel::None),
            &file_chunk(),
            Path::new("/chan"),
            12,
            TvHwaccel::None,
            false,
        );
        assert_eq!(with_text, without_text);
        assert_eq!(
            with_text,
            build_ffmpeg_args(&settings(TvHwaccel::None), &file_chunk(), Path::new("/chan"), 12, TvHwaccel::None)
        );
    }

    #[test]
    fn slate_chunk_never_seeks_into_lavfi() {
        let mut chunk = slate_chunk();
        chunk.seek_ms = 1_800_000;
        let args = build_ffmpeg_args(&settings(TvHwaccel::None), &chunk, Path::new("/c"), 3, TvHwaccel::None);
        assert!(!args.iter().any(|arg| arg == "-ss"), "lavfi input cannot seek: {args:?}");
        assert_eq!(&args[4..7], ["-f", "lavfi", "-i"]);
    }

    #[test]
    fn segment_filename_escapes_percent_in_the_channel_dir() {
        let args = build_ffmpeg_args(
            &settings(TvHwaccel::None),
            &file_chunk(),
            Path::new("/data/tv%3A%3ANews%2520daily"),
            0,
            TvHwaccel::None,
        );
        let position = args.iter().position(|arg| arg == "-hls_segment_filename").unwrap();
        assert_eq!(args[position + 1], "seg-%06d.ts", "no directory percent reaches the template");
    }

    #[test]
    fn playlist_output_is_the_plain_file_name_for_a_relative_channel_dir() {
        let args = build_ffmpeg_args(
            &settings(TvHwaccel::None),
            &file_chunk(),
            Path::new("storage/channels/tv/input%3A%3APrime"),
            0,
            TvHwaccel::None,
        );
        assert_eq!(args.last().map(String::as_str), Some("ffmpeg.m3u8"));
    }

    #[test]
    fn nvenc_file_chunk_decodes_to_software_frames() {
        let args = build_ffmpeg_args(&settings(TvHwaccel::Nvenc), &file_chunk(), Path::new("/c"), 0, TvHwaccel::Nvenc);
        assert!(!args.iter().any(|arg| arg == "-hwaccel_output_format"), "{args:?}");
        assert!(args.windows(2).any(|w| w == ["-hwaccel", "cuda"]));
        let filter = args.iter().find(|arg| arg.starts_with("[0:v]")).unwrap();
        assert!(filter.starts_with("[0:v]setsar=1,scale=1280:720:"), "{filter}");
        assert!(!filter.contains("hwdownload"), "{filter}");
    }

    #[test]
    fn vaapi_file_args_are_exact() {
        let args =
            build_ffmpeg_args(&settings(TvHwaccel::Vaapi), &file_chunk(), Path::new("/chan"), 12, TvHwaccel::Vaapi);
        assert_eq!(
            args,
            vec![
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-init_hw_device", "vaapi=va:/dev/dri/renderD128", "-filter_hw_device", "va",
                "-ss", "61.500",
                "-hwaccel", "vaapi",
                "-i", "/media/a.mkv",
                "-filter_complex",
                "[0:v]setsar=1,scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2,fps=25,format=nv12,hwupload[vout];[0:a]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo[aout]",
                "-map", "[vout]", "-map", "[aout]",
                "-c:v", "h264_vaapi", "-b:v", "4000k", "-maxrate", "4000k", "-bufsize", "8000k",
                "-profile:v", "high", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
                "-t", "3", "-output_ts_offset", "12",
                "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-start_number", "12",
                "-hls_segment_filename", "seg-%06d.ts", "ffmpeg.m3u8",
            ]
        );
    }

    #[test]
    fn nvenc_qsv_videotoolbox_encoder_selection() {
        let nvenc = build_ffmpeg_args(&settings(TvHwaccel::Nvenc), &file_chunk(), Path::new("/c"), 0, TvHwaccel::Nvenc);
        assert!(nvenc.windows(2).any(|w| w == ["-hwaccel", "cuda"]));
        assert!(nvenc.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
        assert!(nvenc.windows(2).any(|w| w == ["-preset", "p4"]));
        let nv_f = nvenc.iter().find(|a| a.starts_with("[0:v]")).unwrap();
        assert!(nv_f.starts_with("[0:v]setsar=1,scale=1280:720:"), "{nv_f}");
        assert!(!nv_f.contains("hwdownload"), "{nv_f}");

        let mut qsv_settings = settings(TvHwaccel::Qsv);
        qsv_settings.hwaccel_device = Some("/dev/dri/renderD129".into());
        let qsv = build_ffmpeg_args(&qsv_settings, &file_chunk(), Path::new("/c"), 0, TvHwaccel::Qsv);
        assert!(qsv.windows(2).any(|w| w == ["-init_hw_device", "qsv=qs:/dev/dri/renderD129"]));
        assert!(qsv.windows(2).any(|w| w == ["-c:v", "h264_qsv"]));
        assert!(qsv.windows(2).any(|w| w == ["-preset", "medium"]));

        let vt = build_ffmpeg_args(
            &settings(TvHwaccel::Videotoolbox),
            &file_chunk(),
            Path::new("/c"),
            0,
            TvHwaccel::Videotoolbox,
        );
        assert!(vt.windows(2).any(|w| w == ["-hwaccel", "videotoolbox"]));
        assert!(vt.windows(2).any(|w| w == ["-c:v", "h264_videotoolbox"]));
        assert!(!vt.iter().any(|a| a == "-preset"), "videotoolbox takes no preset: {vt:?}");
    }

    #[test]
    fn vaapi_does_not_output_hw_frames_into_software_scale() {
        let args =
            build_ffmpeg_args(&settings(TvHwaccel::Vaapi), &file_chunk(), Path::new("/chan"), 0, TvHwaccel::Vaapi);
        assert!(
            !args.iter().any(|a| a == "-hwaccel_output_format"),
            "vaapi software filtergraph must not use -hwaccel_output_format vaapi: {args:?}"
        );
        let filter = args.iter().find(|a| a.starts_with("[0:v]")).unwrap();
        assert!(
            filter.starts_with("[0:v]setsar=1,scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2,fps=25,format=nv12,hwupload[vout]"),
            "{filter}"
        );
    }

    #[test]
    fn qsv_and_videotoolbox_file_filters_skip_hwdownload_and_qsv_uses_nv12() {
        let qsv = build_ffmpeg_args(&settings(TvHwaccel::Qsv), &file_chunk(), Path::new("/c"), 0, TvHwaccel::Qsv);
        let qsv_filter = qsv.iter().find(|a| a.starts_with("[0:v]")).unwrap();
        assert!(!qsv_filter.contains("hwdownload"), "qsv decodes to software frames: {qsv_filter}");
        assert!(qsv_filter.contains(",format=nv12[vout]"), "h264_qsv requires nv12: {qsv_filter}");

        let vt = build_ffmpeg_args(
            &settings(TvHwaccel::Videotoolbox),
            &file_chunk(),
            Path::new("/c"),
            0,
            TvHwaccel::Videotoolbox,
        );
        let vt_filter = vt.iter().find(|a| a.starts_with("[0:v]")).unwrap();
        assert!(!vt_filter.contains("hwdownload"), "videotoolbox decodes to software frames: {vt_filter}");
        assert!(vt_filter.contains(",format=yuv420p[vout]"), "{vt_filter}");
    }

    #[test]
    fn slate_chunks_omit_hw_input_args() {
        for hwaccel in [TvHwaccel::Vaapi, TvHwaccel::Nvenc, TvHwaccel::Qsv, TvHwaccel::Videotoolbox] {
            let args = build_ffmpeg_args(&settings(hwaccel), &slate_chunk(), Path::new("/c"), 0, hwaccel);
            assert!(
                !args.iter().any(|a| a == "-hwaccel" || a == "-hwaccel_output_format"),
                "slate lavfi input must not carry hw_input_args for {hwaccel:?}: {args:?}"
            );
        }
    }

    #[test]
    fn file_chunk_without_audio_synthesizes_silent_audio_input() {
        let args = build_ffmpeg_args_with_options(
            &settings(TvHwaccel::None),
            &file_chunk(),
            Path::new("/chan"),
            12,
            TvHwaccel::None,
            true,
            false,
        );
        assert_eq!(
            args,
            vec![
                "-hide_banner", "-loglevel", "error", "-nostdin",
                "-ss", "61.500",
                "-i", "/media/a.mkv",
                "-f", "lavfi", "-i", "anullsrc=channel_layout=stereo:sample_rate=48000",
                "-filter_complex",
                "[0:v]setsar=1,scale=1280:720:force_original_aspect_ratio=decrease,pad=1280:720:(ow-iw)/2:(oh-ih)/2,fps=25,format=yuv420p[vout];[1:a]loudnorm=I=-16:TP=-1.5:LRA=11,aresample=48000:rematrix_maxval=1.0,aformat=sample_fmts=fltp:channel_layouts=stereo[aout]",
                "-map", "[vout]", "-map", "[aout]",
                "-c:v", "libx264", "-preset", "veryfast", "-b:v", "4000k", "-maxrate", "4000k", "-bufsize", "8000k",
                "-pix_fmt", "yuv420p", "-profile:v", "high", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                "-c:a", "aac", "-b:a", "192k", "-ar", "48000", "-ac", "2",
                "-t", "3", "-output_ts_offset", "12",
                "-f", "hls", "-hls_time", "4", "-hls_list_size", "0", "-start_number", "12",
                "-hls_segment_filename", "seg-%06d.ts", "ffmpeg.m3u8",
            ]
        );
    }
}
