use serde::{Deserialize, Serialize};

/// Runtime state of one configured TV channel pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvChannelRuntimeState {
    #[default]
    Idle,
    Starting,
    Running,
    Error,
}

/// Kind of one playout or guide item.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvPlayoutItemKindDto {
    #[default]
    Scheduled,
    Filler,
    Slate,
}

/// Currently airing playout item and elapsed time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvNowPlayingDto {
    pub title: String,
    pub kind: TvPlayoutItemKindDto,
    pub start_utc_ms: u64,
    pub duration_ms: u64,
    pub elapsed_ms: u64,
}

/// Live admin status row for one configured TV channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvChannelStatusDto {
    pub id: String,
    pub input_name: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    pub state: TvChannelRuntimeState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub viewers: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub now_playing: Option<TvNowPlayingDto>,
    #[serde(default)]
    pub restart_pending: bool,
}

/// One upcoming or currently airing programme from a channel playout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvGuideItemDto {
    pub title: String,
    pub kind: TvPlayoutItemKindDto,
    pub start_utc_ms: u64,
    pub stop_utc_ms: u64,
    pub duration_ms: u64,
    pub is_current: bool,
}

/// Paged timeline of upcoming playout items for one channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvChannelGuidePageDto {
    pub channel_id: String,
    pub channel_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    pub now_utc_ms: u64,
    pub window_hours: u64,
    pub offset: usize,
    pub limit: usize,
    pub total: usize,
    pub items: Vec<TvGuideItemDto>,
}

/// Request body for `POST /api/v1/tv-channels/filter/preview`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvFilterPreviewRequestDto {
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub directories: Vec<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

/// Match count preview over the scanned video library.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvFilterPreviewResponseDto {
    pub library_enabled: bool,
    pub total: usize,
    pub matched: usize,
    #[serde(default)]
    pub sample_titles: Vec<String>,
}

/// Signed preview stream URLs for one channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TvChannelPreviewUrlsDto {
    pub hls_url: String,
    pub ts_url: String,
}
