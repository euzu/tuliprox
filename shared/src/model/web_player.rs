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
}

impl TryFrom<WebPlayerStartFields> for WebPlayerStartDto {
    type Error = &'static str;

    fn try_from(fields: WebPlayerStartFields) -> Result<Self, Self::Error> {
        let WebPlayerStartFields { virtual_id, recording_id, archive, client, replaces, start_secs } = fields;
        let title = match (virtual_id, recording_id, archive) {
            (Some(id), None, None) => WebPlayerTitleDto::VirtualId(id),
            (None, Some(id), None) => WebPlayerTitleDto::RecordingId(id),
            (None, None, Some(archive)) => WebPlayerTitleDto::Archive(archive),
            _ => return Err("exactly one of virtual_id, recording_id and archive is needed"),
        };
        Ok(Self { title, client, replaces, start_secs })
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
