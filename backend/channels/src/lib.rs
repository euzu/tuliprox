//! Shared scheduled-channel core for radio stations and TV channels.
//!
//! A channel is a persisted playout timeline over a resolved collection,
//! walked by a deterministic enumerator, played by a supervised pipeline,
//! and fanned out to listeners through a bounded ring. This crate holds
//! only that generic core: collection resolution, enumerators, playout
//! building and persistence, the fan-out ring, pipeline supervision, and
//! the transcode limiter. Media pipelines, configuration, and routes live
//! in the slices that plug into these traits.

pub mod audio;
pub mod collection;
pub mod enumerator;
pub mod fanout;
pub(crate) mod fs_util;
pub mod limits;
pub mod playout;
pub(crate) mod process_util;
pub mod supervisor;
#[cfg(all(unix, any(test, feature = "test-support")))]
pub mod test_support;
pub mod tv;

pub use audio::{AudioHandle, AudioPipeline, AudioSettings, CodecKind, IcyInterleaver, TrackInfo, TrackSource};
pub use collection::{find_candidate, CollectionResolver, OrderKey, PlayoutCandidate, StaticResolver};
pub use enumerator::{AnyEnumerator, Chronological, EnumeratorState, Random, SeasonEpisode, Shuffled};
pub use fanout::{Chunk, ChunkMeta, FanoutError, FanoutReader, RingFanout};
pub use limits::{LimitError, TranscodeLimiter, TranscodePermit};
pub use playout::{Playout, PlayoutData, PlayoutError, PlayoutItem, DEFAULT_HORIZON_MS, EXTEND_THRESHOLD_MS};
pub use supervisor::{
    backoff_delay, ChannelSupervisor, IdlePolicy, Pipeline, PipelineError, SupervisorConfig, SupervisorError,
    SupervisorRuntimeState, SupervisorStatus,
};
pub use tv::{
    hls::{
        bound_segment_name, build_ffmpeg_args, build_ffmpeg_args_with_options, build_ffmpeg_args_with_slate_text,
        channel_dir_name, clean_channel_dir, clean_tv_channel_dirs, is_saturated, is_saturation_error,
        is_valid_segment_name, pace_wait_ms, parse_bound_segment_name, parse_ffmpeg_playlist, parse_segment_index,
        remove_channel_dir, render_playlist, segment_file_name, tv_channel_dir, tv_playout_dir, tv_playout_file_name,
        ChunkPlan, FfmpegSegment, HlsOrigin, SegmentRecord, StaticTvVideoSource, TvHlsHandle, TvHlsPipeline,
        TvHlsSettings, TvHwaccel, TvPlayoutItemPlan, TvPlayoutSource, TvProfileSettings, TvVideoInfo, TvVideoSource,
        SATURATED_MESSAGE,
    },
    render_xmltv, render_xmltv_channels,
    ts::{build_remux_args, TvTsHandle, TvTsPipeline, TvTsSettings, TS_LEAD_CHUNKS},
    tv_playout_fingerprint, tv_programmes, TvCandidate, TvCandidateSlice, TvChannelGuide, TvEpgInfo, TvItemKind,
    TvMode, TvPlayout, TvPlayoutData, TvPlayoutError, TvPlayoutItem, TvProgramme, TvScheduleSpec, TvStart,
    HORIZON_REBUILD_THRESHOLD_MS, SLATE_CANDIDATE_ID, SLATE_SEGMENT_MS, SLATE_TITLE,
};
