use serde::{Deserialize, Serialize};

/// What the browser can play, tested once by the page. Codecs carry their ffprobe names (`h264`, `eac3`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WebPlayerClientDto {
    /// HLS through media source extensions or built into the browser.
    pub hls: bool,
    pub containers: Vec<String>,
    pub video: Vec<String>,
    pub audio: Vec<String>,
}

/// Body of `POST /api/v1/me/player/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerStartDto {
    pub virtual_id: u32,
    #[serde(default)]
    pub client: WebPlayerClientDto,
    /// Session that ends with this start, usually the title played before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebPlayerModeDto {
    /// One file with range requests.
    Direct,
    Hls,
}

/// A started session and how the page plays it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerSessionDto {
    pub session_id: String,
    pub mode: WebPlayerModeDto,
    /// Path on this server, web UI prefix included.
    pub url: String,
    pub title: String,
    pub is_live: bool,
    /// The page reports in this interval that it is still open.
    pub heartbeat_secs: u32,
}

/// Why a title does not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebPlayerRefusalDto {
    FeatureDisabled,
    NotFound,
    /// All places of the server are taken.
    PlacesTaken,
    UnsupportedContainer,
    UnsupportedVideo,
    UnsupportedAudio,
    /// The source did not deliver a stream in time.
    SourceFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerErrorDto {
    pub error: WebPlayerRefusalDto,
}
