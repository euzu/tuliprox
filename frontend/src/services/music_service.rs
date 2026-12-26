use crate::{
    error::Error,
    services::{
        get_base_href, request_delete, request_get, request_post, request_post_raw, request_put, request_put_form,
        Encoding, RawResponse,
    },
};
use log::error;
use shared::{
    model::{
        MusicAlbumDetailDto, MusicAlbumDto, MusicArtistDetailDto, MusicArtistDto, MusicBulkMetadataRequestDto,
        MusicBulkMetadataResultDto, MusicErrorDto, MusicGenreDetailDto, MusicGenreDto, MusicHomeDto, MusicLyricsDto,
        MusicNowPlayingResponseDto, MusicPageDto, MusicPlaybackRefreshRequestDto, MusicPlaylistCreateRequestDto,
        MusicPlaylistDetailDto, MusicPlaylistDto, MusicPlaylistOpsRequestDto, MusicQueueOpsRequestDto,
        MusicQueueOpsResponseDto, MusicQueuePageDto, MusicQueuePositionRequestDto, MusicQueuePositionResponseDto,
        MusicRadioStationDto, MusicRatingRequestDto, MusicScrobbleRequestDto, MusicScrobbleResponseDto, MusicSearchDto,
        MusicSpotifyImportRequestDto, MusicSpotifyImportResponseDto, MusicStreamUrlDto, MusicTrackDto,
        MusicTrackMetadataDto, MusicTrackMetadataSetDto, PlayerCapabilitiesDto,
    },
    utils::concat_path_leading_slash,
};
use std::rc::Rc;

/// Star kinds the music API accepts in the star route.
pub const STAR_KIND_TRACK: &str = "track";
pub const STAR_KIND_ALBUM: &str = "album";
pub const STAR_KIND_ARTIST: &str = "artist";

/// The catalog a music service reads: the signed-in user's own
/// music, or one target for the admin playlist explorer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MusicSource {
    Me,
    AdminTarget(String),
}

impl MusicSource {
    /// Whether write calls may save. The admin source is read-only:
    /// playback runs, but stars, playlists, queue and play history
    /// writes stay local no-ops.
    pub fn is_writable(&self) -> bool { matches!(self, Self::Me) }
}

fn music_base_path(base_href: &str, source: &MusicSource) -> String {
    match source {
        MusicSource::Me => concat_path_leading_slash(base_href, "api/v1/me/music/"),
        MusicSource::AdminTarget(target) => {
            concat_path_leading_slash(base_href, &format!("api/v1/admin/music/{}/", encode_path_segment(target)))
        }
    }
}

fn capabilities_path(base_href: &str) -> String { concat_path_leading_slash(base_href, "api/v1/me/capabilities") }

/// Base of the global admin metadata API. Unlike the browse API it
/// is not scoped to one target: overrides key by file path.
fn music_metadata_base_path(base_href: &str) -> String { concat_path_leading_slash(base_href, "api/v1/music/admin/") }

/// Percent-encodes one path segment. Unreserved bytes stay literal.
fn encode_path_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Percent-encodes one query value.
pub(super) fn encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(char::from(byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn paging_query(offset: usize, limit: usize) -> String { format!("offset={offset}&limit={limit}") }

/// The queue page query. An around-current read carries the
/// marker instead of relying on the offset alone.
pub fn queue_query(offset: usize, limit: usize, around_current: bool) -> String {
    let around = if around_current { "&around=current" } else { Default::default() };
    format!("offset={offset}&limit={limit}{around}")
}

/// The album list query. A random sort carries its seed so every
/// page shuffles the same order.
pub fn albums_query(sort: &str, offset: usize, limit: usize, seed: Option<u64>) -> String {
    let seed_part = seed.map_or_else(String::new, |seed| format!("&seed={seed}"));
    format!("sort={}&{}{seed_part}", encode_query_value(sort), paging_query(offset, limit))
}

/// Replaces the size of a DTO cover URL, which carries size 300.
/// A URL without a size parameter stays unchanged.
pub fn cover_url_with_size(cover_url: &str, size: u32) -> String {
    if let Some(at) = cover_url.find("size=") {
        let start = at + "size=".len();
        let end = cover_url[start..].find('&').map_or(cover_url.len(), |offset| start + offset);
        format!("{}{}{}", &cover_url[..start], size, &cover_url[end..])
    } else {
        cover_url.to_string()
    }
}

/// Appends a query parameter to a media URL, with `?` or `&` as the
/// URL already needs.
pub fn media_url_with_param(url: &str, name: &str, value: &str) -> String {
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}{name}={}", encode_query_value(value))
}

/// Why a Spotify import call failed: the server answered with an
/// error code (plus the wait hint of a rate limit), or no usable
/// answer arrived at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MusicImportError {
    Api { code: String, retry_after_secs: Option<u64> },
    Transport,
}

impl std::fmt::Display for MusicImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Api { code, .. } => write!(f, "music import failed: {code}"),
            Self::Transport => f.write_str("music import failed: no response"),
        }
    }
}

/// Maps the raw answer of the Spotify import route: a 200 carries
/// the import result, any other status carries the music error
/// body. An answer outside that contract counts as a transport
/// failure, so callers show the generic message.
fn import_outcome(response: &RawResponse) -> Result<MusicSpotifyImportResponseDto, MusicImportError> {
    if response.status == 200 {
        return serde_json::from_str(&response.body).map_err(|_| MusicImportError::Transport);
    }
    match serde_json::from_str::<MusicErrorDto>(&response.body) {
        Ok(dto) => Err(MusicImportError::Api { code: dto.error, retry_after_secs: dto.retry_after_secs }),
        Err(_) => Err(MusicImportError::Transport),
    }
}

/// Client for the music JSON API of the signed-in API user. Every
/// route runs behind the user JWT through the shared request
/// helpers; the returned media URLs carry their own bound tokens.
#[derive(Debug)]
pub struct MusicService {
    base_path: String,
    capabilities_path: String,
    metadata_base_path: String,
    source: MusicSource,
}

impl MusicService {
    pub fn new() -> Self { Self::with_source(MusicSource::Me) }

    /// A service for one source: the signed-in user, or one target
    /// for the read-only admin music view.
    pub fn with_source(source: MusicSource) -> Self {
        let base_href = get_base_href();
        Self::with_base_href(&base_href, source)
    }

    fn with_base_href(base_href: &str, source: MusicSource) -> Self {
        Self {
            base_path: music_base_path(base_href, &source),
            capabilities_path: capabilities_path(base_href),
            metadata_base_path: music_metadata_base_path(base_href),
            source,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(source: MusicSource) -> Self { Self::with_base_href("/", source) }

    pub fn source(&self) -> &MusicSource { &self.source }

    fn path(&self, endpoint: &str) -> String { format!("{}{endpoint}", self.base_path) }

    fn metadata_path(&self, endpoint: &str) -> String { format!("{}{endpoint}", self.metadata_base_path) }

    pub async fn get_capabilities(&self) -> Result<Option<Rc<PlayerCapabilitiesDto>>, Error> {
        request_get::<Rc<PlayerCapabilitiesDto>>(&self.capabilities_path, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_home(&self) -> Result<Option<Rc<MusicHomeDto>>, Error> {
        request_get::<Rc<MusicHomeDto>>(&self.path("home"), None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// The radio stations of the user target, each with its bound
    /// stream URL and current track when the playout covers now.
    pub async fn get_radio(&self) -> Result<Option<Vec<MusicRadioStationDto>>, Error> {
        request_get::<Vec<MusicRadioStationDto>>(&self.path("radio"), None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_albums(
        &self,
        sort: &str,
        offset: usize,
        limit: usize,
        seed: Option<u64>,
    ) -> Result<Option<MusicPageDto<MusicAlbumDto>>, Error> {
        let url = format!("{}?{}", self.path("albums"), albums_query(sort, offset, limit, seed));
        request_get::<MusicPageDto<MusicAlbumDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_album(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Rc<MusicAlbumDetailDto>>, Error> {
        let url =
            format!("{}?{}", self.path(&format!("albums/{}", encode_path_segment(id))), paging_query(offset, limit));
        request_get::<Rc<MusicAlbumDetailDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_artists(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Option<MusicPageDto<MusicArtistDto>>, Error> {
        let url = format!("{}?{}", self.path("artists"), paging_query(offset, limit));
        request_get::<MusicPageDto<MusicArtistDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_artist(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
        albums_offset: usize,
        albums_limit: usize,
    ) -> Result<Option<Rc<MusicArtistDetailDto>>, Error> {
        let url = format!(
            "{}?{}&albums_offset={}&albums_limit={}",
            self.path(&format!("artists/{}", encode_path_segment(id))),
            paging_query(offset, limit),
            albums_offset,
            albums_limit
        );
        request_get::<Rc<MusicArtistDetailDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_songs(
        &self,
        sort: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<MusicPageDto<MusicTrackDto>>, Error> {
        let url = format!("{}?sort={}&{}", self.path("songs"), encode_query_value(sort), paging_query(offset, limit));
        request_get::<MusicPageDto<MusicTrackDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_genres(&self, offset: usize, limit: usize) -> Result<Option<MusicPageDto<MusicGenreDto>>, Error> {
        let url = format!("{}?{}", self.path("genres"), paging_query(offset, limit));
        request_get::<MusicPageDto<MusicGenreDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_genre(
        &self,
        name: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Rc<MusicGenreDetailDto>>, Error> {
        let url =
            format!("{}?{}", self.path(&format!("genres/{}", encode_path_segment(name))), paging_query(offset, limit));
        request_get::<Rc<MusicGenreDetailDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_playlists(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Option<MusicPageDto<MusicPlaylistDto>>, Error> {
        let url = format!("{}?{}", self.path("playlists"), paging_query(offset, limit));
        request_get::<MusicPageDto<MusicPlaylistDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// Only the caller's own playlists, for pickers that never
    /// list other users' public playlists.
    pub async fn get_own_playlists(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Option<MusicPageDto<MusicPlaylistDto>>, Error> {
        let url = format!("{}?own=true&{}", self.path("playlists"), paging_query(offset, limit));
        request_get::<MusicPageDto<MusicPlaylistDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn get_playlist(
        &self,
        id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Rc<MusicPlaylistDetailDto>>, Error> {
        let url =
            format!("{}?{}", self.path(&format!("playlists/{}", encode_path_segment(id))), paging_query(offset, limit));
        request_get::<Rc<MusicPlaylistDetailDto>>(&url, None, Some(Encoding::Cbor))
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn search(&self, query: &str, offset: usize, limit: usize) -> Result<Option<Rc<MusicSearchDto>>, Error> {
        let url = format!("{}?q={}&{}", self.path("search"), encode_query_value(query), paging_query(offset, limit));
        request_get::<Rc<MusicSearchDto>>(&url, None, Some(Encoding::Cbor)).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn get_lyrics(&self, track_id: &str) -> Result<Option<Rc<MusicLyricsDto>>, Error> {
        let url = self.path(&format!("lyrics/{}", encode_path_segment(track_id)));
        request_get::<Rc<MusicLyricsDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    /// Mints a stream URL for one track. `format` asks the server
    /// for that container (for example `mp3` for transcoding), and
    /// `max_bitrate` caps the bit rate in kbit/s when set.
    pub async fn get_stream_url(
        &self,
        track_id: &str,
        format: Option<&str>,
        max_bitrate: Option<u32>,
    ) -> Result<Option<Rc<MusicStreamUrlDto>>, Error> {
        let mut url = self.path(&format!("tracks/{}/stream-url", encode_path_segment(track_id)));
        let mut params: Vec<String> = Vec::new();
        if let Some(format) = format.filter(|value| !value.is_empty()) {
            params.push(format!("format={}", encode_query_value(format)));
        }
        if let Some(max_bitrate) = max_bitrate {
            params.push(format!("max_bitrate={max_bitrate}"));
        }
        if !params.is_empty() {
            url.push('?');
            url.push_str(&params.join("&"));
        }
        request_get::<Rc<MusicStreamUrlDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn star(&self, kind: &str, id: &str) -> Result<(), Error> {
        if !self.source.is_writable() {
            return Ok(());
        }
        let url = self.path(&format!("star/{}/{id}", encode_path_segment(kind), id = encode_path_segment(id)));
        request_put::<(), serde_json::Value>(&url, (), None, None).await.inspect_err(|err| error!("{err}")).map(|_| ())
    }

    pub async fn unstar(&self, kind: &str, id: &str) -> Result<(), Error> {
        if !self.source.is_writable() {
            return Ok(());
        }
        let url = self.path(&format!("star/{}/{}", encode_path_segment(kind), encode_path_segment(id)));
        request_delete::<serde_json::Value>(&url, None, None).await.inspect_err(|err| error!("{err}")).map(|_| ())
    }

    pub async fn set_rating(&self, track_id: &str, rating: i64) -> Result<(), Error> {
        if !self.source.is_writable() {
            return Ok(());
        }
        let url = self.path(&format!("rating/{}", encode_path_segment(track_id)));
        request_put::<MusicRatingRequestDto, serde_json::Value>(&url, MusicRatingRequestDto { rating }, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
            .map(|_| ())
    }

    /// Effective metadata of one track with the source of every
    /// field. Admin-only; the caller gates on `library.read`.
    pub async fn get_track_metadata(&self, track_id: &str) -> Result<Option<Rc<MusicTrackMetadataDto>>, Error> {
        let url = self.metadata_path(&format!("tracks/{}/metadata", encode_path_segment(track_id)));
        request_get::<Rc<MusicTrackMetadataDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    /// Sets or clears override fields of one track. Admin-only;
    /// the caller gates on `library.write`.
    pub async fn put_track_metadata(
        &self,
        track_id: &str,
        body: &MusicTrackMetadataSetDto,
    ) -> Result<Option<Rc<MusicTrackMetadataDto>>, Error> {
        let url = self.metadata_path(&format!("tracks/{}/metadata", encode_path_segment(track_id)));
        request_put::<&MusicTrackMetadataSetDto, Rc<MusicTrackMetadataDto>>(&url, body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// Applies one atomic bulk metadata edit. Admin-only; the
    /// caller gates on `library.write`.
    pub async fn post_bulk_metadata(
        &self,
        body: &MusicBulkMetadataRequestDto,
    ) -> Result<Option<Rc<MusicBulkMetadataResultDto>>, Error> {
        request_post::<&MusicBulkMetadataRequestDto, Rc<MusicBulkMetadataResultDto>>(
            &self.metadata_path("tracks/metadata/bulk"),
            body,
            None,
            None,
        )
        .await
        .inspect_err(|err| error!("{err}"))
    }

    /// Uploads one custom cover image for one or many tracks.
    /// Admin-only; the caller gates on `library.write`.
    pub async fn upload_track_cover(
        &self,
        ids: &[String],
        file: &web_sys::File,
    ) -> Result<MusicBulkMetadataResultDto, Error> {
        let form = web_sys::FormData::new().map_err(|_| Error::RequestError)?;
        form.append_with_blob_and_filename("file", file, &file.name()).map_err(|_| Error::RequestError)?;
        let url = if ids.len() == 1 {
            self.metadata_path(&format!("tracks/{}/cover", encode_path_segment(&ids[0])))
        } else {
            for id in ids {
                form.append_with_str("id", id).map_err(|_| Error::RequestError)?;
            }
            self.metadata_path("tracks/cover")
        };
        let response = request_put_form(&url, form).await.inspect_err(|err| error!("{err}"))?;
        if response.status == 200 {
            serde_json::from_str(&response.body).map_err(|_| Error::RequestError)
        } else {
            error!("cover upload failed: {}", response.status);
            Err(Error::RequestError)
        }
    }

    /// Removes the custom covers of one or many tracks.
    /// Admin-only; the caller gates on `library.write`.
    pub async fn delete_track_cover(&self, ids: &[String]) -> Result<Option<Rc<MusicBulkMetadataResultDto>>, Error> {
        let url = if ids.len() == 1 {
            self.metadata_path(&format!("tracks/{}/cover", encode_path_segment(&ids[0])))
        } else {
            let query: Vec<String> = ids.iter().map(|id| format!("id={}", encode_query_value(id))).collect();
            format!("{}?{}", self.metadata_path("tracks/cover"), query.join("&"))
        };
        request_delete::<Rc<MusicBulkMetadataResultDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn create_playlist(
        &self,
        body: &MusicPlaylistCreateRequestDto,
    ) -> Result<Option<Rc<MusicPlaylistDto>>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        request_post::<&MusicPlaylistCreateRequestDto, Rc<MusicPlaylistDto>>(&self.path("playlists"), body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// Applies one batch of playlist edits atomically. The
    /// answer carries the playlist header only, never the track
    /// list, so callers keep their loaded page and apply the
    /// header locally.
    pub async fn post_playlist_ops(
        &self,
        id: &str,
        body: &MusicPlaylistOpsRequestDto,
    ) -> Result<Option<MusicPlaylistDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        let url = self.path(&format!("playlists/{}/ops", encode_path_segment(id)));
        request_post::<&MusicPlaylistOpsRequestDto, MusicPlaylistDto>(&url, body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn delete_playlist(&self, id: &str) -> Result<(), Error> {
        if !self.source.is_writable() {
            return Ok(());
        }
        let url = self.path(&format!("playlists/{}", encode_path_segment(id)));
        request_delete::<serde_json::Value>(&url, None, None).await.inspect_err(|err| error!("{err}")).map(|_| ())
    }

    /// Imports a public Spotify playlist or album, or previews the
    /// match result when `body.preview` is set. Runs through the raw
    /// request helper so the error code and the rate limit wait of
    /// the music error body survive.
    pub async fn import_spotify(
        &self,
        body: &MusicSpotifyImportRequestDto,
    ) -> Result<MusicSpotifyImportResponseDto, MusicImportError> {
        if !self.source.is_writable() {
            return Err(MusicImportError::Transport);
        }
        match request_post_raw(&self.path("import/spotify"), body).await {
            Ok(raw) => import_outcome(&raw).inspect_err(|err| error!("{err}")),
            Err(err) => {
                error!("{err}");
                Err(MusicImportError::Transport)
            }
        }
    }

    /// Reads one page of the saved queue as CBOR. `around_current`
    /// asks for the page that holds the current entry instead of
    /// the page at `offset`.
    pub async fn get_queue(
        &self,
        offset: usize,
        limit: usize,
        around_current: bool,
    ) -> Result<Option<MusicQueuePageDto>, Error> {
        let url = format!("{}?{}", self.path("queue"), queue_query(offset, limit, around_current));
        request_get::<MusicQueuePageDto>(&url, None, Some(Encoding::Cbor)).await.inspect_err(|err| error!("{err}"))
    }

    /// Applies one batch of queue edits atomically and answers
    /// the new revision with the created entry ids.
    pub async fn post_queue_ops(
        &self,
        body: &MusicQueueOpsRequestDto,
    ) -> Result<Option<MusicQueueOpsResponseDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        request_post::<&MusicQueueOpsRequestDto, MusicQueueOpsResponseDto>(&self.path("queue/ops"), body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// Saves the playback position of the current entry. The
    /// write lands only while its revision still matches.
    pub async fn put_queue_position(
        &self,
        body: &MusicQueuePositionRequestDto,
    ) -> Result<Option<MusicQueuePositionResponseDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        request_put::<&MusicQueuePositionRequestDto, MusicQueuePositionResponseDto>(
            &self.path("queue/position"),
            body,
            None,
            None,
        )
        .await
        .inspect_err(|err| error!("{err}"))
    }

    pub async fn post_now_playing(
        &self,
        track_id: &str,
        body: &MusicScrobbleRequestDto,
    ) -> Result<Option<MusicNowPlayingResponseDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        let url = self.path(&format!("now-playing/{}", encode_path_segment(track_id)));
        request_post::<&MusicScrobbleRequestDto, MusicNowPlayingResponseDto>(&url, body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    /// Renews the evidence of one retained playback attempt
    /// without publishing now playing.
    pub async fn post_playback_refresh(
        &self,
        body: &MusicPlaybackRefreshRequestDto,
    ) -> Result<Option<MusicNowPlayingResponseDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        request_post::<&MusicPlaybackRefreshRequestDto, MusicNowPlayingResponseDto>(
            &self.path("playback/refresh"),
            body,
            None,
            None,
        )
        .await
        .inspect_err(|err| error!("{err}"))
    }

    /// Submits one play. The answer tells a recorded play from
    /// a submission that stored nothing, so the caller can
    /// refresh its evidence and retry it without repeating a
    /// recorded play.
    pub async fn post_scrobble(
        &self,
        track_id: &str,
        body: &MusicScrobbleRequestDto,
    ) -> Result<Option<MusicScrobbleResponseDto>, Error> {
        if !self.source.is_writable() {
            return Ok(None);
        }
        let url = self.path(&format!("scrobble/{}", encode_path_segment(track_id)));
        request_post::<&MusicScrobbleRequestDto, MusicScrobbleResponseDto>(&url, body, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }
}

impl Default for MusicService {
    fn default() -> Self { Self::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn music_base_paths_follow_the_source() {
        assert_eq!(music_base_path("", &MusicSource::Me), "/api/v1/me/music/");
        assert_eq!(music_base_path("/tp/", &MusicSource::Me), "/tp/api/v1/me/music/");
        assert_eq!(music_base_path("", &MusicSource::AdminTarget("music".to_string())), "/api/v1/admin/music/music/");
        assert_eq!(
            music_base_path("/tp/", &MusicSource::AdminTarget("my target/x".to_string())),
            "/tp/api/v1/admin/music/my%20target%2Fx/"
        );
        assert!(MusicSource::Me.is_writable());
        assert!(!MusicSource::AdminTarget("music".to_string()).is_writable());
    }

    #[test]
    fn music_metadata_base_path_is_global_not_target_scoped() {
        assert_eq!(music_metadata_base_path(""), "/api/v1/music/admin/");
        assert_eq!(music_metadata_base_path("/tp/"), "/tp/api/v1/music/admin/");
    }

    #[test]
    fn music_paths_stack_on_the_base_href() {
        let me_path = |base: &str, endpoint: &str| format!("{}{endpoint}", music_base_path(base, &MusicSource::Me));
        assert_eq!(me_path("", "home"), "/api/v1/me/music/home");
        assert_eq!(me_path("/tp/", "queue"), "/tp/api/v1/me/music/queue");
        assert_eq!(me_path("/tp/", ""), "/tp/api/v1/me/music/");
        assert_eq!(capabilities_path("/tp/"), "/tp/api/v1/me/capabilities");
        assert_eq!(capabilities_path(""), "/api/v1/me/capabilities");
    }

    #[test]
    fn path_segments_encode_reserved_bytes_and_keep_unreserved_ones() {
        assert_eq!(encode_path_segment("tr abc/def?x"), "tr%20abc%2Fdef%3Fx");
        assert_eq!(encode_path_segment("alb-1_2.3~x"), "alb-1_2.3~x");
        assert_eq!(encode_query_value("a+b c"), "a%2Bb%20c");
    }

    #[test]
    fn cover_size_replaces_300_and_keeps_urls_without_a_size() {
        let url = "/api/v1/music/cover/al-1?s=handle&size=300&token=abc";
        assert_eq!(cover_url_with_size(url, 128), "/api/v1/music/cover/al-1?s=handle&size=128&token=abc");
        assert_eq!(cover_url_with_size(url, 600), "/api/v1/music/cover/al-1?s=handle&size=600&token=abc");
        assert_eq!(cover_url_with_size("/cover/al-1?token=abc", 128), "/cover/al-1?token=abc");
        assert_eq!(cover_url_with_size("/cover/al-1?size=300", 128), "/cover/al-1?size=128");
    }

    #[test]
    fn media_url_params_use_the_right_separator_and_encode_the_value() {
        assert_eq!(
            media_url_with_param("/stream/tr?token=a", "time_offset", "42"),
            "/stream/tr?token=a&time_offset=42"
        );
        assert_eq!(media_url_with_param("/stream/tr", "format", "m p3"), "/stream/tr?format=m%20p3");
    }

    #[test]
    fn albums_query_carries_the_seed_only_when_given() {
        assert_eq!(albums_query("name", 0, 100, None), "sort=name&offset=0&limit=100");
        assert_eq!(albums_query("random", 100, 100, Some(42)), "sort=random&offset=100&limit=100&seed=42");
        assert_eq!(albums_query("random", 0, 100, Some(0)), "sort=random&offset=0&limit=100&seed=0");
    }

    #[test]
    fn queue_query_carries_paging_and_the_around_marker() {
        assert_eq!(queue_query(0, 100, false), "offset=0&limit=100");
        assert_eq!(queue_query(200, 100, false), "offset=200&limit=100");
        assert_eq!(queue_query(0, 100, true), "offset=0&limit=100&around=current");
        assert_eq!(queue_query(50, 500, true), "offset=50&limit=500&around=current");
    }

    #[test]
    fn paging_query_uses_offset_and_limit_names() {
        assert_eq!(paging_query(50, 500), "offset=50&limit=500");
        assert_eq!(paging_query(0, 50), "offset=0&limit=50");
    }

    fn raw(status: u16, body: &str) -> RawResponse {
        RawResponse { status, body: body.to_string(), retry_after_secs: None }
    }

    #[test]
    fn import_outcome_reads_the_result_of_a_200_answer() {
        let body = "{\"name\":\"Mix\",\"kind\":\"playlist\",\"total\":2,\"found\":1,\"truncated\":false,\
            \"playlist_id\":null,\"matched\":[],\"missing\":[{\"index\":1,\"title\":\"Gone\",\
            \"artists\":[\"Band\"],\"duration_ms\":65000}]}";
        let result = import_outcome(&raw(200, body)).expect("200 answer parses");
        assert_eq!(result.name, "Mix");
        assert_eq!(result.kind, "playlist");
        assert_eq!(result.total, 2);
        assert_eq!(result.found, 1);
        assert_eq!(result.playlist_id, None);
        assert_eq!(result.missing.len(), 1);
        assert_eq!(result.missing[0].title, "Gone");
    }

    #[test]
    fn import_outcome_keeps_the_error_code_and_the_rate_limit_wait() {
        assert_eq!(
            import_outcome(&raw(400, "{\"error\":\"invalid_id\"}")),
            Err(MusicImportError::Api { code: "invalid_id".to_string(), retry_after_secs: None })
        );
        assert_eq!(
            import_outcome(&raw(429, "{\"error\":\"rate_limited\",\"retry_after_secs\":10}")),
            Err(MusicImportError::Api { code: "rate_limited".to_string(), retry_after_secs: Some(10) })
        );
        assert_eq!(
            import_outcome(&raw(502, "{\"error\":\"schema_changed\"}")),
            Err(MusicImportError::Api { code: "schema_changed".to_string(), retry_after_secs: None })
        );
    }

    #[test]
    fn import_outcome_counts_answers_outside_the_contract_as_transport_failures() {
        assert_eq!(import_outcome(&raw(200, "not json")), Err(MusicImportError::Transport));
        assert_eq!(import_outcome(&raw(502, "<html>bad gateway</html>")), Err(MusicImportError::Transport));
        assert_eq!(import_outcome(&raw(500, "")), Err(MusicImportError::Transport));
    }
}
