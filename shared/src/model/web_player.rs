use crate::{defaults::is_false, model::UserFailoverMemberDto};
use serde::{Deserialize, Serialize};

const MAX_FAILED_SOURCES: usize = 64;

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

/// What the page wants to play.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebPlayerTitleDto {
    /// An entry of the playlist.
    VirtualId(u32),
    RecordingId(String),
    /// A past programme, or a part of it.
    Archive(WebPlayerArchiveDto),
}

/// What a channel showed from `start_ts` on. The source knows full minutes only, so the picture may start up to 59
/// seconds earlier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerArchiveDto {
    pub virtual_id: u32,
    /// Seconds since 1970, as `start_ts` of the guide.
    pub start_ts: i64,
    pub duration_secs: u32,
}

/// Body of `POST /api/v1/me/player/sessions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WebPlayerStartFields")]
pub struct WebPlayerStartDto {
    #[serde(flatten)]
    pub title: WebPlayerTitleDto,
    pub client: WebPlayerClientDto,
    /// Session that ends with this start, usually the title played before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
    /// Second of a film to begin with. Only counts when the server repacks the film, any other one can jump itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_secs: Option<u32>,
    /// Values of `source` from earlier sessions that the browser could not play.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failed_sources: Vec<u32>,
    /// Members an earlier session could not decode in this browser. They are skipped for this start only,
    /// unlike `failed_sources` this still counts as a new start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub avoid_sources: Vec<u32>,
}

/// `POST /api/v1/playlist/player/sessions`: an administrator plays an entry of a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistPlayerStartDto {
    pub target_id: u16,
    #[serde(flatten)]
    pub start: WebPlayerStartDto,
}

/// The stream is a film from some second on. The page adds `offset_secs` to its position, and starts again with
/// `start_secs` to reach what is not loaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerPartDto {
    pub offset_secs: u32,
    /// Length of the whole film, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<u32>,
}

/// The fields of [`WebPlayerStartDto`] as they arrive. A flattened enum would take the first title and ignore others.
#[derive(Deserialize)]
struct WebPlayerStartFields {
    virtual_id: Option<u32>,
    recording_id: Option<String>,
    archive: Option<WebPlayerArchiveDto>,
    #[serde(default)]
    client: WebPlayerClientDto,
    replaces: Option<String>,
    start_secs: Option<u32>,
    #[serde(default)]
    failed_sources: Vec<u32>,
    #[serde(default)]
    avoid_sources: Vec<u32>,
}

impl TryFrom<WebPlayerStartFields> for WebPlayerStartDto {
    type Error = &'static str;

    fn try_from(fields: WebPlayerStartFields) -> Result<Self, Self::Error> {
        let WebPlayerStartFields {
            virtual_id,
            recording_id,
            archive,
            client,
            replaces,
            start_secs,
            failed_sources,
            avoid_sources,
        } = fields;
        if failed_sources.len() > MAX_FAILED_SOURCES {
            return Err("too many failed sources");
        }
        if avoid_sources.len() > MAX_FAILED_SOURCES {
            return Err("too many avoid sources");
        }
        let title = match (virtual_id, recording_id, archive) {
            (Some(id), None, None) => WebPlayerTitleDto::VirtualId(id),
            (None, Some(id), None) => WebPlayerTitleDto::RecordingId(id),
            (None, None, Some(archive)) => WebPlayerTitleDto::Archive(archive),
            _ => return Err("exactly one of virtual_id, recording_id and archive is needed"),
        };
        Ok(Self { title, client, replaces, start_secs, failed_sources, avoid_sources })
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<WebPlayerPartDto>,
    /// The failover group or the member of one that plays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<u32>,
    /// The members of the group in order, when the user may switch the source and there is more than one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<UserFailoverMemberDto>,
    /// The session asked for one member of a group and plays it or nothing.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fixed_source: bool,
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

/// A proxy user an administrator can open the web player as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerUserDto {
    pub username: String,
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebPlayerOpenDto {
    pub username: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_start_names_a_title_or_a_recording() {
        for (json, title) in [
            (r#"{"virtual_id":7}"#, WebPlayerTitleDto::VirtualId(7)),
            (r#"{"recording_id":"a"}"#, WebPlayerTitleDto::RecordingId("a".to_string())),
            (
                r#"{"archive":{"virtual_id":7,"start_ts":60,"duration_secs":90}}"#,
                WebPlayerTitleDto::Archive(WebPlayerArchiveDto { virtual_id: 7, start_ts: 60, duration_secs: 90 }),
            ),
        ] {
            let start: WebPlayerStartDto = serde_json::from_str(json).expect("start");
            assert_eq!(start.title, title);
            let sent = serde_json::to_value(&start).expect("json");
            assert_eq!(serde_json::from_value::<WebPlayerStartDto>(sent).expect("start"), start);
        }
        assert!(serde_json::from_str::<WebPlayerStartDto>("{}").is_err());
        let start: WebPlayerStartDto = serde_json::from_str(r#"{"virtual_id":7,"start_secs":90}"#).expect("start");
        assert_eq!(start.start_secs, Some(90));

        let with_opts: WebPlayerStartDto = serde_json::from_str(
            r#"{"replaces":"old-1","client":{"hls":true,"containers":["mp4"]},"virtual_id":7,"extra":1}"#,
        )
        .expect("start with options");
        assert_eq!(with_opts.title, WebPlayerTitleDto::VirtualId(7));
        assert!(with_opts.client.hls);
        assert_eq!(with_opts.client.containers, vec!["mp4".to_string()]);
        assert_eq!(with_opts.replaces.as_deref(), Some("old-1"));

        let null_replaces: WebPlayerStartDto =
            serde_json::from_str(r#"{"replaces":null,"recording_id":"a"}"#).expect("null replaces");
        assert_eq!(null_replaces.replaces, None);
        assert_eq!(null_replaces.failed_sources, Vec::<u32>::new());
        assert_eq!(null_replaces.avoid_sources, Vec::<u32>::new());
        let serialized = serde_json::to_value(&null_replaces).expect("json");
        assert!(serialized.get("failed_sources").is_none());
        assert!(serialized.get("avoid_sources").is_none());
    }

    #[test]
    fn avoid_sources_round_trip_and_respect_limit() {
        let within: Vec<u32> = (1..=64).collect();
        let json = serde_json::json!({"virtual_id": 7, "avoid_sources": within}).to_string();
        let parsed: WebPlayerStartDto = serde_json::from_str(&json).expect("64 avoid sources");
        assert_eq!(parsed.avoid_sources, (1..=64).collect::<Vec<u32>>());
        assert_eq!(parsed.failed_sources, Vec::<u32>::new());
        let round_trip = serde_json::to_value(&parsed).expect("json");
        assert_eq!(round_trip["avoid_sources"].as_array().map(Vec::len), Some(64));
        assert!(round_trip.get("failed_sources").is_none());

        let too_many: Vec<u32> = (1..=65).collect();
        let over_limit = serde_json::json!({"virtual_id": 7, "avoid_sources": too_many}).to_string();
        assert!(serde_json::from_str::<WebPlayerStartDto>(&over_limit).is_err());
    }

    #[test]
    fn failed_sources_round_trip_and_respect_limit() {
        let within: Vec<u32> = (1..=64).collect();
        let json = serde_json::json!({"virtual_id": 7, "failed_sources": within}).to_string();
        let parsed: WebPlayerStartDto = serde_json::from_str(&json).expect("64 failed sources");
        assert_eq!(parsed.failed_sources, (1..=64).collect::<Vec<u32>>());
        let round_trip = serde_json::to_value(&parsed).expect("json");
        assert_eq!(round_trip["failed_sources"].as_array().map(Vec::len), Some(64));

        let too_many: Vec<u32> = (1..=65).collect();
        let over_limit = serde_json::json!({"virtual_id": 7, "failed_sources": too_many}).to_string();
        assert!(serde_json::from_str::<WebPlayerStartDto>(&over_limit).is_err());
    }

    #[test]
    fn session_omits_empty_source_fields() {
        let session = WebPlayerSessionDto {
            session_id: "s1".to_string(),
            mode: WebPlayerModeDto::Hls,
            url: "/api/v1/player/stream/s1/7.m3u8".to_string(),
            title: "Channel".to_string(),
            is_live: true,
            heartbeat_secs: 20,
            part: None,
            source: None,
            sources: Vec::new(),
            fixed_source: false,
        };
        let value = serde_json::to_value(&session).expect("json");
        assert!(value.get("source").is_none());
        assert!(value.get("sources").is_none());
        assert!(value.get("fixed_source").is_none());
        assert_eq!(serde_json::from_value::<WebPlayerSessionDto>(value).expect("session"), session);
        let mut fixed = session;
        fixed.fixed_source = true;
        let value = serde_json::to_value(&fixed).expect("json");
        assert_eq!(value.get("fixed_source"), Some(&serde_json::json!(true)));
        assert_eq!(serde_json::from_value::<WebPlayerSessionDto>(value).expect("session"), fixed);
    }

    #[test]
    fn a_start_refuses_more_than_one_title_in_any_field_order() {
        for json in [
            r#"{"virtual_id":7,"recording_id":"a"}"#,
            r#"{"recording_id":"a","virtual_id":7}"#,
            r#"{"virtual_id":7,"archive":{"virtual_id":7,"start_ts":60,"duration_secs":90}}"#,
            r#"{"archive":{"virtual_id":7,"start_ts":60,"duration_secs":90},"virtual_id":7}"#,
            r#"{"recording_id":"a","archive":{"virtual_id":7,"start_ts":60,"duration_secs":90}}"#,
            r#"{"archive":{"virtual_id":7,"start_ts":60,"duration_secs":90},"recording_id":"a"}"#,
            r#"{"virtual_id":7,"recording_id":"a","archive":{"virtual_id":7,"start_ts":60,"duration_secs":90}}"#,
            r#"{"archive":{"virtual_id":7,"start_ts":60,"duration_secs":90},"recording_id":"a","virtual_id":7}"#,
            r#"{"virtual_id":7,"virtual_id":8}"#,
        ] {
            assert!(serde_json::from_str::<WebPlayerStartDto>(json).is_err(), "{json}");
        }
    }
}
