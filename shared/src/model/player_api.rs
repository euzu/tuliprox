use serde::{Deserialize, Serialize};

/// Live TV channel visible to an authenticated player API user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserChannelDto {
    pub virtual_id: u32,
    pub name: String,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    pub is_group: bool,
}

/// EPG programme listing for a visible live channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserProgrammeDto {
    pub start: String,
    pub start_ts: i64,
    pub stop: String,
    pub stop_ts: i64,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub categories: Vec<String>,
    pub is_live: bool,
    pub is_new: bool,
}

/// Response returned by `POST /api/v1/me/streams/{uid}/split`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SplitStreamResponseDto {
    pub reconnect_required: bool,
    pub url: String,
}

/// One group of the caller's movie or series catalog with the number of titles the caller may see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogGroupDto {
    pub group: String,
    pub count: usize,
}

/// One movie or series title of the caller's catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogTitleDto {
    pub virtual_id: u32,
    pub title: String,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added: Option<String>,
}

/// One live channel of a unified search result. `logo` is a relative sealed
/// web UI resource address without user credentials, omitted when absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchChannelDto {
    pub virtual_id: u32,
    pub name: String,
    pub channel_no: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    pub has_catchup: bool,
}

/// Unified search result over live channels, movies, and series of the caller.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeSearchDto {
    pub live: Vec<SearchChannelDto>,
    pub movies: Vec<CatalogTitleDto>,
    pub series: Vec<CatalogTitleDto>,
}

/// One page of catalog titles; `next_offset` is `null` when the page reaches the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogTitlePageDto {
    pub items: Vec<CatalogTitleDto>,
    pub next_offset: Option<usize>,
}

/// Stored details of one movie or series title. Fields that are not stored are omitted.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CatalogDetailsDto {
    pub virtual_id: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rating: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub director: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cast: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub poster: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub backdrops: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_extension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
}

/// One series episode in the stored series details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogEpisodeDto {
    pub virtual_id: u32,
    pub season: u32,
    pub episode: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plot: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub still: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_extension: Option<String>,
}

/// The episodes of one season of a series.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSeasonDto {
    pub season: u32,
    pub episodes: Vec<CatalogEpisodeDto>,
}

/// Stored details of one series, with its seasons and episodes when they are stored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogSeriesDetailsDto {
    #[serde(flatten)]
    pub details: CatalogDetailsDto,
    pub episodes_loaded: bool,
    pub seasons: Vec<CatalogSeasonDto>,
}
