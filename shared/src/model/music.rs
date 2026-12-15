use serde::{Deserialize, Serialize};

/// One page of music items plus the total before paging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPageDto<T: PartialEq> {
    pub items: Vec<T>,
    pub total: usize,
}

/// Error body of the music JSON API: `{ "error": "<code>" }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicErrorDto {
    pub error: String,
}

/// One track of the user's music catalog. `cover_id` is the album id
/// when the album carries a cover, and stays unset otherwise. Media
/// URLs are not part of this DTO.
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
        };
        let json = serde_json::to_string(&dto).expect("serialize should succeed");
        assert!(json.contains("\"cover_id\":\"al-1\""));
        assert!(json.contains("\"duration_secs\":180"));
        assert!(!json.contains("http"), "DTO carries no media URL: {json}");
        let back: MusicTrackDto = serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(dto, back);
    }

    #[test]
    fn page_and_error_dtos_use_items_total_and_error_names() {
        let page = MusicPageDto { items: vec!["a".to_string(), "b".to_string()], total: 5 };
        let json = serde_json::to_string(&page).expect("serialize page");
        assert_eq!(json, "{\"items\":[\"a\",\"b\"],\"total\":5}");
        let error = MusicErrorDto { error: "not_found".to_string() };
        assert_eq!(serde_json::to_string(&error).expect("serialize error"), "{\"error\":\"not_found\"}");
    }
}
