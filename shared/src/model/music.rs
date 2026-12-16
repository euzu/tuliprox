use serde::{Deserialize, Serialize};

/// One page of music items plus the total before paging. Only the
/// random album sort carries `seed`, so the next page asks for the
/// same shuffle; every other page leaves it out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPageDto<T: PartialEq> {
    pub items: Vec<T>,
    pub total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

/// Error body of the music JSON API: `{ "error": "<code>" }`.
/// Rate limit answers also carry `retry_after_secs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicErrorDto {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
}

/// One track of the user's music catalog. `cover_id` is the album id
/// when the album carries a cover, and stays unset otherwise.
/// `cover_url` carries the matching bucketed cover token URL at
/// size 300 when a cover exists; the token does not bind the size,
/// so other sizes come from replacing the `size` parameter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicTrackDto {
    pub id: String,
    pub title: String,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub artist_id: Option<String>,
    pub duration_secs: Option<u64>,
    pub track_no: Option<u32>,
    pub disc_no: Option<u32>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub starred: bool,
    pub rating: i64,
    pub play_count: u64,
    pub cover_id: Option<String>,
    pub suffix: Option<String>,
    pub content_type: Option<String>,
    pub bitrate: Option<u32>,
    pub cover_url: Option<String>,
}

/// One album of the user's music catalog, built from visible tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicAlbumDto {
    pub id: String,
    pub name: String,
    pub artist: Option<String>,
    pub artist_id: Option<String>,
    pub cover_id: Option<String>,
    pub song_count: u64,
    pub duration_secs: u64,
    pub year: Option<u32>,
    pub genre: Option<String>,
    pub created_ms: i64,
    pub compilation: bool,
    pub starred: bool,
    pub rating: i64,
    pub play_count: u64,
    pub cover_url: Option<String>,
}

/// One artist of the user's music catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicArtistDto {
    pub id: String,
    pub name: String,
    pub cover_id: Option<String>,
    pub album_count: u64,
    pub starred: bool,
    pub rating: i64,
    pub cover_url: Option<String>,
}

/// One genre with counts from visible tracks and albums only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicGenreDto {
    pub name: String,
    pub song_count: u64,
    pub album_count: u64,
}

/// One playlist visible to the user (own, or public). Counts cover
/// visible tracks only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistDto {
    pub id: String,
    pub name: String,
    pub comment: Option<String>,
    pub owner: String,
    pub public: bool,
    pub song_count: u64,
    pub duration_secs: u64,
    pub created_ms: i64,
    pub changed_ms: i64,
    pub cover_url: Option<String>,
    pub source_url: Option<String>,
}

/// One playlist with its visible tracks in playlist order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistDetailDto {
    #[serde(flatten)]
    pub playlist: MusicPlaylistDto,
    pub tracks: Vec<MusicTrackDto>,
}

/// One album with its visible tracks in album order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicAlbumDetailDto {
    pub album: MusicAlbumDto,
    pub tracks: Vec<MusicTrackDto>,
}

/// One artist with its visible albums and top tracks by play count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicArtistDetailDto {
    pub artist: MusicArtistDto,
    pub albums: Vec<MusicAlbumDto>,
    pub top_tracks: Vec<MusicTrackDto>,
}

/// One genre with one page of its albums and songs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicGenreDetailDto {
    pub genre: MusicGenreDto,
    pub albums: Vec<MusicAlbumDto>,
    pub songs: Vec<MusicTrackDto>,
    pub albums_total: usize,
    pub songs_total: usize,
}

/// Search hits per section, each section limited to one page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSearchDto {
    pub songs: Vec<MusicTrackDto>,
    pub albums: Vec<MusicAlbumDto>,
    pub artists: Vec<MusicArtistDto>,
    pub songs_total: usize,
    pub albums_total: usize,
    pub artists_total: usize,
}

/// One lyrics line. Synced lines carry `start_ms`; plain lines do not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicLyricsLineDto {
    pub start_ms: Option<i64>,
    pub value: String,
}

/// Lyrics of one track: synced lines when a timed sidecar exists,
/// otherwise the plain embedded or sidecar lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicLyricsDto {
    pub track_id: String,
    pub synced: bool,
    pub offset_ms: i64,
    pub lines: Vec<MusicLyricsLineDto>,
}

/// Bound stream URL of one track plus its lifetime in seconds. The
/// token in the URL binds the user music key and the track id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicStreamUrlDto {
    pub url: String,
    pub expires_in: u64,
}

/// Rating body of `PUT /rating/{id}`: an integer from 0 to 5, where
/// 0 clears the rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicRatingRequestDto {
    pub rating: i64,
}

/// Create body of `POST /playlists`: a name and optional track ids
/// in playlist order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistCreateRequestDto {
    pub name: String,
    #[serde(default)]
    pub track_ids: Vec<String>,
}

/// Update body of `PUT /playlists/{id}`: every field stays unset
/// when the request does not change it; `track_ids` replaces the
/// entries when present.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicPlaylistUpdateRequestDto {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub public: Option<bool>,
    #[serde(default)]
    pub track_ids: Option<Vec<String>>,
}

/// Append body of `POST /playlists/{id}/tracks`: track ids added at
/// the end of the playlist in the given order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicPlaylistTracksRequestDto {
    #[serde(default)]
    pub track_ids: Vec<String>,
}

/// The saved play queue, mapped onto the Subsonic play queue so
/// other clients resume it. `current_index` counts the shown
/// (visible) entries and stays unset without a current song.
/// `client_id` and `seq` order the writes of one player mount:
/// the server rejects a write whose sequence does not advance
/// past the last accepted one from the same client, so a save
/// that timed out on the client cannot overwrite a newer save.
/// Writes without the pair keep the plain last-write behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueueDto {
    #[serde(default)]
    pub track_ids: Vec<String>,
    #[serde(default)]
    pub current_index: Option<usize>,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub seq: Option<u64>,
}

/// The saved play queue as answered by the queue routes: the
/// visible tracks in queue order, the current index remapped onto
/// them, and the position in milliseconds. Ids that are no longer
/// visible drop out; a current track that dropped out falls back
/// to the next visible track at position zero.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueueResponseDto {
    #[serde(default)]
    pub tracks: Vec<MusicTrackDto>,
    #[serde(default)]
    pub current_index: Option<usize>,
    #[serde(default)]
    pub position_ms: i64,
}

/// Play report body of the now-playing and scrobble routes: the
/// play time in milliseconds, or the server time when unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicScrobbleRequestDto {
    #[serde(default)]
    pub time_ms: Option<i64>,
}

/// Import body of `POST /import/spotify`: a pasted Spotify playlist
/// or album link. `preview` answers the match result without saving;
/// `playlist_name` overrides the source name on a save.
/// `destination_playlist_id` binds a re-import save to the playlist
/// it opened from: the save lands only when that playlist exists in
/// the caller's own playlists and carries the submitted source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicSpotifyImportRequestDto {
    #[serde(default)]
    pub link: String,
    #[serde(default)]
    pub preview: bool,
    #[serde(default)]
    pub playlist_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_playlist_id: Option<String>,
}

/// One matched import entry: the catalog track plus its index in
/// the source track list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSpotifyMatchedDto {
    #[serde(flatten)]
    pub track: MusicTrackDto,
    pub index: usize,
}

/// One unmatched import entry, as read from the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSpotifyMissingDto {
    pub index: usize,
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: Option<u64>,
}

/// Answer of `POST /import/spotify`: the source name and kind, the
/// counts, and the matched and missing entries in source order.
/// `playlist_id` stays unset for previews.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSpotifyImportResponseDto {
    pub name: String,
    pub kind: String,
    pub total: usize,
    pub found: usize,
    pub truncated: bool,
    pub playlist_id: Option<String>,
    pub matched: Vec<MusicSpotifyMatchedDto>,
    pub missing: Vec<MusicSpotifyMissingDto>,
}

/// The home aggregation: ranked shelves for the music home page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicHomeDto {
    pub quick_picks: Vec<MusicTrackDto>,
    pub listen_again: Vec<MusicAlbumDto>,
    pub forgotten_favourites: Vec<MusicTrackDto>,
    pub recently_added: Vec<MusicAlbumDto>,
    pub genres: Vec<MusicGenreDto>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn track_dto_roundtrips_and_keeps_cover_id_without_url() {
        let dto = MusicTrackDto {
            id: "tr-1".to_string(),
            title: "Song".to_string(),
            artist: Some("Artist".to_string()),
            album: Some("Album".to_string()),
            album_id: Some("al-1".to_string()),
            artist_id: Some("ar-1".to_string()),
            duration_secs: Some(180),
            track_no: Some(3),
            disc_no: Some(1),
            year: Some(2001),
            genre: Some("Rock".to_string()),
            starred: true,
            rating: 4,
            play_count: 7,
            cover_id: Some("al-1".to_string()),
            suffix: Some("mp3".to_string()),
            content_type: Some("audio/mpeg".to_string()),
            bitrate: Some(320),
            cover_url: None,
        };
        let json = serde_json::to_string(&dto).expect("serialize should succeed");
        assert!(json.contains("\"cover_id\":\"al-1\""));
        assert!(json.contains("\"duration_secs\":180"));
        assert!(json.contains("\"cover_url\":null"), "cover url field trails the DTO: {json}");
        assert!(!json.contains("http"), "DTO without a cover carries no media URL: {json}");
        let back: MusicTrackDto = serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(dto, back);
    }

    #[test]
    fn write_dtos_default_the_optional_fields() {
        let queue: MusicQueueDto = serde_json::from_str("{}").expect("empty queue body");
        assert_eq!(
            queue,
            MusicQueueDto { track_ids: Vec::new(), current_index: None, position_ms: 0, client_id: None, seq: None }
        );
        let stamped: MusicQueueDto =
            serde_json::from_str("{\"client_id\":\"mount-1\",\"seq\":7}").expect("stamped queue body");
        assert_eq!(stamped.client_id.as_deref(), Some("mount-1"), "the client stamp survives the body");
        assert_eq!(stamped.seq, Some(7), "the sequence stamp survives the body");
        let response: MusicQueueResponseDto = serde_json::from_str("{}").expect("empty queue response");
        assert_eq!(response, MusicQueueResponseDto { tracks: Vec::new(), current_index: None, position_ms: 0 });
        assert_eq!(
            serde_json::to_string(&response).expect("serialize queue response"),
            "{\"tracks\":[],\"current_index\":null,\"position_ms\":0}"
        );
        let report: MusicScrobbleRequestDto = serde_json::from_str("{}").expect("empty report body");
        assert_eq!(report, MusicScrobbleRequestDto { time_ms: None });
        let update: MusicPlaylistUpdateRequestDto = serde_json::from_str("{\"public\":true}").expect("update body");
        assert_eq!(update, MusicPlaylistUpdateRequestDto { name: None, public: Some(true), track_ids: None });
        let stream = MusicStreamUrlDto { url: "/api/v1/music/stream/tr-1?token=abc".to_string(), expires_in: 3600 };
        let json = serde_json::to_string(&stream).expect("serialize stream url");
        assert_eq!(json, "{\"url\":\"/api/v1/music/stream/tr-1?token=abc\",\"expires_in\":3600}");
    }

    #[test]
    fn page_and_error_dtos_use_items_total_and_error_names() {
        let page = MusicPageDto { items: vec!["a".to_string(), "b".to_string()], total: 5, seed: None };
        let json = serde_json::to_string(&page).expect("serialize page");
        assert_eq!(json, "{\"items\":[\"a\",\"b\"],\"total\":5}", "pages without a seed omit the field");
        let seeded: MusicPageDto<String> =
            serde_json::from_str("{\"items\":[],\"total\":0,\"seed\":42}").expect("seeded page parses");
        assert_eq!(seeded.seed, Some(42));
        assert_eq!(
            serde_json::to_string(&MusicPageDto::<String> { items: Vec::new(), total: 0, seed: Some(42) })
                .expect("serialize seeded page"),
            "{\"items\":[],\"total\":0,\"seed\":42}"
        );
        let error = MusicErrorDto { error: "not_found".to_string(), retry_after_secs: None };
        assert_eq!(serde_json::to_string(&error).expect("serialize error"), "{\"error\":\"not_found\"}");
        let limited = MusicErrorDto { error: "rate_limited".to_string(), retry_after_secs: Some(7) };
        assert_eq!(
            serde_json::to_string(&limited).expect("serialize limited error"),
            "{\"error\":\"rate_limited\",\"retry_after_secs\":7}"
        );
        let legacy: MusicErrorDto = serde_json::from_str("{\"error\":\"not_found\"}").expect("legacy error parses");
        assert_eq!(legacy.retry_after_secs, None);
    }

    #[test]
    fn spotify_import_dtos_roundtrip_exactly() {
        let request: MusicSpotifyImportRequestDto =
            serde_json::from_str("{\"link\":\"https://open.spotify.com/playlist/x\",\"preview\":true}")
                .expect("preview body parses");
        assert!(request.preview);
        assert_eq!(request.playlist_name, None);
        let bare: MusicSpotifyImportRequestDto = serde_json::from_str("{}").expect("empty body parses");
        assert_eq!(
            bare,
            MusicSpotifyImportRequestDto {
                link: String::new(),
                preview: false,
                playlist_name: None,
                destination_playlist_id: None,
            }
        );

        let track = MusicTrackDto {
            id: "tr-1".to_string(),
            title: "Song".to_string(),
            artist: Some("Artist".to_string()),
            album: None,
            album_id: None,
            artist_id: None,
            duration_secs: Some(180),
            track_no: None,
            disc_no: None,
            year: None,
            genre: None,
            starred: false,
            rating: 0,
            play_count: 0,
            cover_id: None,
            suffix: Some("mp3".to_string()),
            content_type: Some("audio/mpeg".to_string()),
            bitrate: None,
            cover_url: None,
        };
        let response = MusicSpotifyImportResponseDto {
            name: "Mix".to_string(),
            kind: "playlist".to_string(),
            total: 2,
            found: 1,
            truncated: false,
            playlist_id: None,
            matched: vec![MusicSpotifyMatchedDto { track, index: 0 }],
            missing: vec![MusicSpotifyMissingDto {
                index: 1,
                title: "Gone".to_string(),
                artists: vec!["Someone".to_string()],
                duration_ms: Some(61_000),
            }],
        };
        let json = serde_json::to_string(&response).expect("serialize import response");
        assert!(json.contains("\"matched\":[{\"id\":\"tr-1\""), "matched track flattens: {json}");
        assert!(json.contains("\"index\":0"), "matched index present: {json}");
        assert!(json.contains("\"playlist_id\":null"), "preview carries no playlist id: {json}");
        let back: MusicSpotifyImportResponseDto = serde_json::from_str(&json).expect("response parses back");
        assert_eq!(response, back);

        let playlist = MusicPlaylistDto {
            id: "pl-1".to_string(),
            name: "Mix".to_string(),
            comment: None,
            owner: "alice".to_string(),
            public: false,
            song_count: 1,
            duration_secs: 180,
            created_ms: 1,
            changed_ms: 2,
            cover_url: None,
            source_url: Some("https://open.spotify.com/playlist/abc".to_string()),
        };
        let json = serde_json::to_string(&playlist).expect("serialize playlist");
        assert!(
            json.ends_with("\"source_url\":\"https://open.spotify.com/playlist/abc\"}"),
            "source url trails: {json}"
        );
    }
}
