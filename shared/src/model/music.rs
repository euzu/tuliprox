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
/// visible tracks only. `revision` grows on every edit of this
/// playlist; an ops batch sends the revision it read and answers
/// 409 while another write landed in between. `view_revision`
/// stamps the catalog view the visible counts and positions were
/// read against; a positional edit sends it back and a changed
/// catalog answers the same 409.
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
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub view_revision: i64,
}

/// One playlist with one page of its visible tracks in playlist
/// order. `total` counts every visible track before paging, like
/// the list envelope the detail answer follows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistDetailDto {
    #[serde(flatten)]
    pub playlist: MusicPlaylistDto,
    pub total: usize,
    pub items: Vec<MusicTrackDto>,
}

/// One album with one page of its visible tracks in album order.
/// `tracks_total` counts every visible track before paging.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicAlbumDetailDto {
    pub album: MusicAlbumDto,
    pub tracks: Vec<MusicTrackDto>,
    #[serde(default)]
    pub tracks_total: usize,
}

/// One artist with one page of its visible albums and one page of
/// its top tracks by play count. `albums_total` and
/// `top_tracks_total` count every visible entry before paging; the
/// top-tracks page follows `offset` and `limit`, the albums page
/// `albums_offset` and `albums_limit`. `top_tracks_revision` is a
/// token over the whole ranked top-track list (its visible credited
/// tracks with play counts and titles): paging clients restart the
/// top list from offset zero when it changes between pages, even
/// when the total stays the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicArtistDetailDto {
    pub artist: MusicArtistDto,
    pub albums: Vec<MusicAlbumDto>,
    pub top_tracks: Vec<MusicTrackDto>,
    #[serde(default)]
    pub albums_total: usize,
    #[serde(default)]
    pub top_tracks_total: usize,
    #[serde(default)]
    pub top_tracks_revision: u64,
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

/// The track a radio station plays at answer time. Times are UTC
/// epoch milliseconds of the playout item that covers the answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicRadioNowPlayingDto {
    pub artist: String,
    pub title: String,
    pub cover_url: Option<String>,
    pub started_at: i64,
    pub duration: u64,
}

/// One radio station visible in the user target, with its bound
/// browser stream URL and current track when the playout covers now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicRadioStationDto {
    pub id: String,
    pub name: String,
    pub logo: Option<String>,
    pub now_playing: Option<MusicRadioNowPlayingDto>,
    pub stream_url: String,
}

/// Rating body of `PUT /rating/{id}`: an integer from 0 to 5, where
/// 0 clears the rating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicRatingRequestDto {
    pub rating: i64,
}

/// Create body of `POST /playlists`: a name, optional track ids in
/// playlist order, and an optional source the server expands like
/// an append source. A source create lands in this one request, so
/// a failed expansion leaves no empty playlist behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistCreateRequestDto {
    pub name: String,
    #[serde(default)]
    pub track_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<MusicPlaylistSourceDto>,
}

/// A track source the server expands for an append: one of
/// `playlist`, `album`, `artist` or `genre`, plus its id (the
/// genre name for a genre). Only visible tracks travel into the
/// target playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaylistSourceDto {
    pub source: String,
    pub id: String,
}

/// One edit of `POST /playlists/{id}/ops`. The batch applies
/// atomically: one failing edit leaves the playlist unchanged.
/// `remove_at` positions and `move` endpoints count the visible
/// entries only; hidden entries stay stored in place. `append`
/// adds track ids at the end; `append_source` adds the visible
/// tracks of one source instead, so a whole album or artist
/// reaches the playlist without the browser sending every id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum MusicPlaylistOp {
    #[serde(rename = "rename")]
    Rename { name: String },
    #[serde(rename = "set_public")]
    SetPublic { public: bool },
    #[serde(rename = "set_comment")]
    SetComment { comment: Option<String> },
    #[serde(rename = "append")]
    Append {
        #[serde(default)]
        track_ids: Vec<String>,
    },
    #[serde(rename = "append_source")]
    AppendSource { source: MusicPlaylistSourceDto },
    #[serde(rename = "remove_at")]
    RemoveAt {
        #[serde(default)]
        positions: Vec<usize>,
    },
    #[serde(rename = "move")]
    Move { from: usize, to: usize },
}

/// Body of `POST /playlists/{id}/ops`. The answer carries the
/// playlist header only, never the track list. A given `revision`
/// must still match the stored playlist; a mismatch answers 409
/// `playlist_superseded` and applies nothing. Positional edits
/// (`remove_at`, `move`) also bind `view_revision` to the catalog
/// view their positions were read against, but only when it is
/// sent: a positional batch must send both read revisions, or a
/// catalog change can shift its positions onto other tracks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicPlaylistOpsRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view_revision: Option<i64>,
    #[serde(default)]
    pub ops: Vec<MusicPlaylistOp>,
}

/// One entry of a queue page: the stable entry id plus its track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicQueueEntryDto {
    pub entry_id: u64,
    pub track: MusicTrackDto,
}

/// One page of the saved play queue. `total`, `current_index` and
/// the page itself count the visible entries only; hidden entries
/// stay stored server side and never appear here. `revision`
/// grows on every queue content change and anchors the position
/// and move writes of the player. `position_version` grows on
/// every accepted position write and anchors the next one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueuePageDto {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_entry_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_index: Option<usize>,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub offset: usize,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub entries: Vec<MusicQueueEntryDto>,
    #[serde(default)]
    pub position_version: u64,
}

/// Position-only write of `PUT /me/music/queue/position`. The
/// server applies it only when `revision` and `position_version`
/// still match the stored queue and the entry exists; it never
/// bumps the revision, and a stale version answers 409
/// `position_superseded`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueuePositionRequestDto {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub entry_id: u64,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub position_version: u64,
}

/// Answer of the position write: the unchanged revision with the
/// entry and position that landed, plus the bumped
/// `position_version` the next write sends back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueuePositionResponseDto {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub entry_id: u64,
    #[serde(default)]
    pub position_ms: i64,
    #[serde(default)]
    pub position_version: u64,
}

/// A track source the server expands for a queue edit: one of
/// `playlist`, `album`, `artist` or `genre`, plus its id (the
/// genre name for a genre). `start_index` counts the capped
/// expanded visible tracks and defaults to the front; `shuffle_seed`
/// shuffles the capped expansion with that seed before the
/// start track is taken. The browser sends no track list for a
/// source edit.
/// An unknown or invisible source, or one without visible
/// tracks, answers 404 and stores nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicQueueSourceDto {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shuffle_seed: Option<u64>,
}

/// One edit of `POST /me/music/queue/ops`. The batch applies
/// atomically: one failing edit leaves the queue unchanged.
/// `insert_after` with no entry id and `move` with no `after`
/// target the front of the queue. `clear` and `play` drop hidden
/// entries too; the other edits never touch entries they do not
/// name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum MusicQueueOp {
    #[serde(rename = "append")]
    Append {
        #[serde(default)]
        track_ids: Vec<String>,
    },
    #[serde(rename = "insert_after")]
    InsertAfter {
        #[serde(default)]
        entry_id: Option<u64>,
        #[serde(default)]
        track_ids: Vec<String>,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(default)]
        entry_ids: Vec<u64>,
    },
    #[serde(rename = "move")]
    Move {
        entry_id: u64,
        #[serde(default)]
        after: Option<u64>,
    },
    #[serde(rename = "clear")]
    Clear,
    #[serde(rename = "play")]
    Play {
        #[serde(default)]
        track_ids: Vec<String>,
        start_index: usize,
    },
    /// Appends the visible tracks of one source, capped so the
    /// queue stays within its entry limit. The answer carries
    /// only the created entry ids.
    #[serde(rename = "append_source")]
    AppendSource { source: MusicQueueSourceDto },
    /// Replaces the queue with the visible tracks of one source,
    /// capped at the queue entry limit, optionally shuffled.
    #[serde(rename = "play_source")]
    PlaySource { source: MusicQueueSourceDto },
    #[serde(rename = "set_current")]
    SetCurrent { entry_id: u64, position_ms: i64 },
    /// Drops every entry after the named one, hidden entries
    /// included. The named entry stays and becomes current when
    /// the removed tail held the current entry.
    #[serde(rename = "remove_after")]
    RemoveAfter { entry_id: u64 },
    /// Shuffles every entry after the named one, or the whole
    /// queue when no entry is named, hidden entries included.
    /// The seed keeps the shuffle reproducible.
    #[serde(rename = "shuffle_after")]
    ShuffleAfter {
        #[serde(default)]
        entry_id: Option<u64>,
        #[serde(default)]
        seed: u64,
    },
}

/// Body of `POST /me/music/queue/ops`. A given `revision` must
/// still match the stored queue; append, insert, remove, clear
/// and play batches may omit it. A batch that writes the
/// current entry or the position (`set_current`, `play`,
/// `play_source`, `clear`, and edits removing the current
/// entry) must also send the current `position_version`; a
/// missing or stale one answers 409 `position_superseded` and
/// stores nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueueOpsRequestDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_version: Option<u64>,
    #[serde(default)]
    pub ops: Vec<MusicQueueOp>,
}

/// Answer of the ops write: the new revision, the current
/// position version, and the entry ids the batch created, in
/// creation order. No queue list travels back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicQueueOpsResponseDto {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub created_entry_ids: Vec<u64>,
    #[serde(default)]
    pub position_version: u64,
}

/// Play report body of the now-playing and scrobble routes: the
/// play time in milliseconds, or the server time when unset.
/// `playback_id` binds one play start to its submission, so two
/// tabs of one account keep separate evidence; a now-playing
/// report without one gets one minted by the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicScrobbleRequestDto {
    #[serde(default)]
    pub time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_id: Option<String>,
}

/// Answer of the scrobble route: `recorded` tells a stored play
/// from a submission that stored nothing. Unrecorded also covers
/// a concurrent duplicate whose first submission is still
/// recording, so the caller may refresh its evidence and retry
/// it without repeating a recorded play.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicScrobbleResponseDto {
    #[serde(default)]
    pub recorded: bool,
}

/// Answer of the now-playing route: the playback attempt the
/// submission must name. Empty when no attempt was registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MusicNowPlayingResponseDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playback_id: Option<String>,
}

/// Body of the playback refresh route: renews the evidence of
/// one named playback attempt without publishing now playing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicPlaybackRefreshRequestDto {
    pub playback_id: String,
    pub track_id: String,
}

/// Import body of `POST /import/spotify`: a pasted Spotify playlist
/// or album link. `preview` answers the match result without saving;
/// `playlist_name` overrides the source name on a save.
/// `destination_playlist_id` binds a re-import save to the playlist
/// it opened from: the save lands only when that playlist exists in
/// the caller's own playlists and carries the submitted source.
/// `destination_revision` is that playlist's revision read before
/// fetching: when sent, the save replaces its entries only while
/// the same playlist still carries that revision, otherwise it
/// answers 409 `playlist_superseded` and stores nothing. When
/// omitted on a save, the server snapshots the destination
/// state (the playlist id at its revision, or no playlist for
/// the source) itself before fetching and binds the commit to
/// it, so an edit, deletion, replacement, or concurrent import
/// landing meanwhile still answers the same 409.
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_revision: Option<u64>,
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

/// Effective metadata of one admin-editable track: every field with
/// the layer it came from (`override`, `tag` or `derived`). The
/// cover source names the winning artwork layer instead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicTrackMetadataDto {
    pub id: String,
    pub title: Option<String>,
    pub title_source: String,
    pub artist: Option<String>,
    pub artist_source: String,
    pub album_artist: Option<String>,
    pub album_artist_source: String,
    pub album: Option<String>,
    pub album_source: String,
    pub genres: Vec<String>,
    pub genre_source: String,
    pub year: Option<u32>,
    pub year_source: String,
    pub track: Option<u32>,
    pub track_source: String,
    pub disc: Option<u32>,
    pub disc_source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover_source: Option<String>,
    #[serde(default)]
    pub has_custom_cover: bool,
}

/// Reads one nullable override field: an absent field is the
/// outer `None`, an explicit `null` is `Some(None)` (clear the
/// override), and a value is `Some(Some(value))` (set it). Plain
/// `Option<Option<T>>` decoding collapses `null` into absent.
#[allow(clippy::option_option)]
fn deserialize_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(match value {
        serde_json::Value::Null => Some(None),
        raw => Some(Some(T::deserialize(raw).map_err(serde::de::Error::custom)?)),
    })
}

/// Field edits of one track override. An absent field stays
/// untouched, an explicit `null` clears the override of that field,
/// and a value sets the override.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[allow(clippy::option_option)]
pub struct MusicTrackMetadataSetDto {
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub title: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub artist: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub album_artist: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub album: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub genres: Option<Option<Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub year: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub track: Option<Option<u32>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_nullable")]
    pub disc: Option<Option<u32>>,
}

/// Plain field values of a bulk edit: a present field sets the same
/// value on every selected track. Fields to clear by name ride in
/// `clear` of the bulk request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicBulkMetadataSetDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub genres: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disc: Option<u32>,
}

/// Bulk override edit of many tracks, applied atomically: either
/// every id updates or none does.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicBulkMetadataRequestDto {
    pub ids: Vec<String>,
    #[serde(default)]
    pub set: MusicBulkMetadataSetDto,
    #[serde(default)]
    pub clear: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub renumber_by_filename: bool,
}

/// Outcome of a bulk metadata edit or a bulk cover change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicBulkMetadataResultDto {
    pub updated: usize,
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
        let ops: MusicQueueOpsRequestDto = serde_json::from_str("{}").expect("empty ops body");
        assert_eq!(ops, MusicQueueOpsRequestDto { revision: None, position_version: None, ops: Vec::new() });
        let versioned: MusicQueueOpsRequestDto =
            serde_json::from_str("{\"position_version\":4,\"ops\":[]}").expect("versioned ops body");
        assert_eq!(versioned.position_version, Some(4));
        let batch: MusicQueueOpsRequestDto = serde_json::from_str(
            "{\"revision\":3,\"ops\":[{\"op\":\"append\",\"track_ids\":[\"a\"]},\
             {\"op\":\"insert_after\",\"entry_id\":null,\"track_ids\":[\"b\"]},{\"op\":\"clear\"},\
             {\"op\":\"play\",\"track_ids\":[\"c\"],\"start_index\":0},\
             {\"op\":\"move\",\"entry_id\":9},{\"op\":\"set_current\",\"entry_id\":9,\"position_ms\":5},\
             {\"op\":\"remove\",\"entry_ids\":[9]}]}",
        )
        .expect("ops batch parses");
        assert_eq!(batch.revision, Some(3));
        assert_eq!(batch.ops.len(), 7);
        assert_eq!(batch.ops[1], MusicQueueOp::InsertAfter { entry_id: None, track_ids: vec!["b".to_string()] });
        assert_eq!(batch.ops[2], MusicQueueOp::Clear);
        assert_eq!(batch.ops[4], MusicQueueOp::Move { entry_id: 9, after: None });
        let page: MusicQueuePageDto = serde_json::from_str("{}").expect("empty queue page");
        assert_eq!(page, MusicQueuePageDto::default());
        assert_eq!(
            serde_json::to_string(&page).expect("serialize queue page"),
            "{\"revision\":0,\"total\":0,\"position_ms\":0,\"offset\":0,\"limit\":0,\"entries\":[],\"position_version\":0}"
        );
        let position: MusicQueuePositionRequestDto =
            serde_json::from_str("{\"revision\":2,\"entry_id\":9,\"position_ms\":42}").expect("position body parses");
        assert_eq!(
            position,
            MusicQueuePositionRequestDto { revision: 2, entry_id: 9, position_ms: 42, position_version: 0 }
        );
        let report: MusicScrobbleRequestDto = serde_json::from_str("{}").expect("empty report body");
        assert_eq!(report, MusicScrobbleRequestDto { time_ms: None, playback_id: None });
        let recorded: MusicScrobbleResponseDto =
            serde_json::from_str("{\"recorded\":true}").expect("recorded body parses");
        assert_eq!(recorded, MusicScrobbleResponseDto { recorded: true });
        let dropped: MusicScrobbleResponseDto = serde_json::from_str("{}").expect("empty scrobble body parses");
        assert_eq!(dropped, MusicScrobbleResponseDto { recorded: false });
        let update: MusicPlaylistOpsRequestDto =
            serde_json::from_str("{\"ops\":[{\"op\":\"set_public\",\"public\":true}]}").expect("playlist ops body");
        assert_eq!(
            update,
            MusicPlaylistOpsRequestDto {
                revision: None,
                view_revision: None,
                ops: vec![MusicPlaylistOp::SetPublic { public: true }],
            }
        );
        let stream = MusicStreamUrlDto { url: "/api/v1/music/stream/tr-1?token=abc".to_string(), expires_in: 3600 };
        let json = serde_json::to_string(&stream).expect("serialize stream url");
        assert_eq!(json, "{\"url\":\"/api/v1/music/stream/tr-1?token=abc\",\"expires_in\":3600}");
    }

    #[test]
    fn queue_ops_cover_remove_after_and_shuffle_after() {
        let batch: MusicQueueOpsRequestDto = serde_json::from_str(
            "{\"ops\":[{\"op\":\"remove_after\",\"entry_id\":9},{\"op\":\"shuffle_after\",\"entry_id\":null,\"seed\":42},{\"op\":\"shuffle_after\",\"seed\":7}]}",
        )
        .expect("tail ops parse");
        assert_eq!(batch.ops[0], MusicQueueOp::RemoveAfter { entry_id: 9 });
        assert_eq!(batch.ops[1], MusicQueueOp::ShuffleAfter { entry_id: None, seed: 42 });
        assert_eq!(batch.ops[2], MusicQueueOp::ShuffleAfter { entry_id: None, seed: 7 });
        assert_eq!(
            serde_json::to_string(&batch.ops[0]).expect("remove_after serializes"),
            "{\"op\":\"remove_after\",\"entry_id\":9}"
        );
    }

    #[test]
    fn playlist_ops_and_queue_sources_roundtrip_exactly() {
        let batch: MusicPlaylistOpsRequestDto = serde_json::from_str(
            "{\"ops\":[{\"op\":\"rename\",\"name\":\"New\"},{\"op\":\"set_public\",\"public\":true},\
             {\"op\":\"set_comment\",\"comment\":null},{\"op\":\"append\",\"track_ids\":[\"a\"]},\
             {\"op\":\"append_source\",\"source\":{\"source\":\"album\",\"id\":\"al-1\"}},\
             {\"op\":\"remove_at\",\"positions\":[0,2]},{\"op\":\"move\",\"from\":1,\"to\":0}]}",
        )
        .expect("playlist ops parse");
        assert_eq!(batch.ops.len(), 7);
        assert_eq!(batch.ops[0], MusicPlaylistOp::Rename { name: "New".to_string() });
        assert_eq!(batch.ops[2], MusicPlaylistOp::SetComment { comment: None });
        assert_eq!(
            batch.ops[4],
            MusicPlaylistOp::AppendSource {
                source: MusicPlaylistSourceDto { source: "album".to_string(), id: "al-1".to_string() }
            }
        );
        assert_eq!(batch.ops[6], MusicPlaylistOp::Move { from: 1, to: 0 });
        assert_eq!(
            serde_json::to_string(&batch.ops[5]).expect("remove_at serializes"),
            "{\"op\":\"remove_at\",\"positions\":[0,2]}"
        );
        let queue: MusicQueueOpsRequestDto = serde_json::from_str(
            "{\"ops\":[{\"op\":\"play_source\",\"source\":{\"source\":\"playlist\",\"id\":\"pl-1\",\"shuffle_seed\":42}},\
             {\"op\":\"append_source\",\"source\":{\"source\":\"genre\",\"id\":\"Rock\",\"start_index\":2}}]}",
        )
        .expect("queue source ops parse");
        assert_eq!(
            queue.ops[0],
            MusicQueueOp::PlaySource {
                source: MusicQueueSourceDto {
                    source: "playlist".to_string(),
                    id: "pl-1".to_string(),
                    start_index: None,
                    shuffle_seed: Some(42),
                }
            }
        );
        assert_eq!(
            serde_json::to_string(&queue.ops[0]).expect("play_source serializes"),
            "{\"op\":\"play_source\",\"source\":{\"source\":\"playlist\",\"id\":\"pl-1\",\"shuffle_seed\":42}}"
        );
        assert_eq!(
            serde_json::to_string(&queue.ops[1]).expect("append_source serializes"),
            "{\"op\":\"append_source\",\"source\":{\"source\":\"genre\",\"id\":\"Rock\",\"start_index\":2}}"
        );
        let bare: MusicQueueOpsRequestDto = serde_json::from_str(
            "{\"ops\":[{\"op\":\"append_source\",\"source\":{\"source\":\"album\",\"id\":\"al-1\"}}]}",
        )
        .expect("bare source parses");
        assert_eq!(
            bare.ops[0],
            MusicQueueOp::AppendSource {
                source: MusicQueueSourceDto {
                    source: "album".to_string(),
                    id: "al-1".to_string(),
                    start_index: None,
                    shuffle_seed: None,
                }
            }
        );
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
                destination_revision: None,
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
            revision: 7,
            view_revision: 42,
        };
        let json = serde_json::to_string(&playlist).expect("serialize playlist");
        assert!(
            json.ends_with(
                "\"source_url\":\"https://open.spotify.com/playlist/abc\",\"revision\":7,\"view_revision\":42}"
            ),
            "view revision trails: {json}"
        );
    }
}
