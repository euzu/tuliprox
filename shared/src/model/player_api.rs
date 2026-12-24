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

/// Live TV group visible to an authenticated player API user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLiveGroupDto {
    pub name: String,
    pub channel_count: usize,
}

/// Live TV channel entry returned by `GET /api/v1/me/live/channels`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLiveChannelDto {
    pub virtual_id: u32,
    pub name: String,
    pub channel_no: u32,
    pub logo: String,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    pub has_catchup: bool,
}

/// Lean EPG programme entry returned inside `GET /api/v1/me/live/guide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLiveGuideProgrammeDto {
    pub start: String,
    pub start_ts: i64,
    pub stop: String,
    pub stop_ts: i64,
    pub title: String,
}

/// Live TV channel with its overlapping guide programmes returned by `GET /api/v1/me/live/guide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLiveGuideChannelDto {
    pub virtual_id: u32,
    pub name: String,
    pub channel_no: u32,
    pub logo: String,
    pub group: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epg_channel_id: Option<String>,
    pub has_catchup: bool,
    pub programmes: Vec<UserLiveGuideProgrammeDto>,
}

impl UserLiveGuideChannelDto {
    #[must_use]
    pub fn from_channel(channel: UserLiveChannelDto, programmes: Vec<UserLiveGuideProgrammeDto>) -> Self {
        Self {
            virtual_id: channel.virtual_id,
            name: channel.name,
            channel_no: channel.channel_no,
            logo: channel.logo,
            group: channel.group,
            epg_channel_id: channel.epg_channel_id,
            has_catchup: channel.has_catchup,
            programmes,
        }
    }
}

/// Paged response returned by `GET /api/v1/me/live/channels` and `GET /api/v1/me/live/guide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLivePageDto<T> {
    pub items: Vec<T>,
    pub next_offset: Option<usize>,
}

/// JSON error payload returned by `/api/v1/me/live/*` routes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserLiveErrorDto {
    pub error: String,
}
