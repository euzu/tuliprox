use super::{
    super::subsonic::{
        model::{album_id3, artist_id3, track_child_view_untagged},
        user::{album_annotations, artist_annotations, track_annotations},
    },
    access::CoverCtx,
};
use crate::api::model::{MusicView, UserStateData};
use shared::model::{MusicAlbumDto, MusicArtistDto, MusicGenreDto, MusicPlaylistDto, MusicTrackDto};
use tuliprox_library::library::music_index::{MusicAlbum, MusicArtist, MusicGenre, MusicTrack};

/// Track DTO from the shared Subsonic conversion, so album labels,
/// genre, artist and cover follow the view exactly like `/rest`.
pub(super) fn track_dto(view: &MusicView, data: &UserStateData, track: &MusicTrack, ctx: &CoverCtx) -> MusicTrackDto {
    let child = track_child_view_untagged(view, track, Some(&track_annotations(data, track)));
    let cover_url = ctx.url_for(child.cover_art.as_deref());
    MusicTrackDto {
        id: child.id,
        title: child.title,
        artist: child.artist,
        album: child.album,
        album_id: child.album_id,
        artist_id: child.artist_id,
        duration_secs: child.duration,
        track_no: child.track,
        disc_no: child.disc_number,
        year: child.year,
        genre: child.genre,
        starred: child.starred.is_some(),
        rating: child.user_rating.unwrap_or(0),
        play_count: u64::try_from(child.play_count.unwrap_or(0)).unwrap_or(0),
        cover_id: child.cover_art,
        suffix: child.suffix,
        content_type: child.content_type,
        bitrate: child.bit_rate,
        cover_url,
    }
}

/// Album DTO from the shared Subsonic conversion over the view album.
pub(super) fn album_dto(view: &MusicView, data: &UserStateData, album: &MusicAlbum, ctx: &CoverCtx) -> MusicAlbumDto {
    let converted = album_id3(view.index(), album, Some(&album_annotations(data, view.index(), album)));
    let cover_url = ctx.url_for(converted.cover_art.as_deref());
    MusicAlbumDto {
        id: converted.id,
        name: converted.name,
        artist: converted.artist,
        artist_id: converted.artist_id,
        cover_id: converted.cover_art,
        song_count: converted.song_count,
        duration_secs: converted.duration,
        year: converted.year,
        genre: converted.genre,
        created_ms: album.created.saturating_mul(1000),
        compilation: converted.is_compilation,
        starred: converted.starred.is_some(),
        rating: converted.user_rating.unwrap_or(0),
        play_count: u64::try_from(converted.play_count.unwrap_or(0)).unwrap_or(0),
        cover_url,
    }
}

/// Artist DTO from the shared Subsonic conversion over the view artist.
pub(super) fn artist_dto(data: &UserStateData, artist: &MusicArtist, ctx: &CoverCtx) -> MusicArtistDto {
    let converted = artist_id3(artist, Some(&artist_annotations(data, artist)));
    let cover_url = ctx.url_for(converted.cover_art.as_deref());
    MusicArtistDto {
        id: converted.id,
        name: converted.name,
        cover_id: converted.cover_art,
        album_count: converted.album_count,
        starred: converted.starred.is_some(),
        rating: converted.user_rating.unwrap_or(0),
        cover_url,
    }
}

pub(super) fn genre_dto(genre: &MusicGenre) -> MusicGenreDto {
    MusicGenreDto {
        name: genre.name.to_string(),
        song_count: u64::try_from(genre.song_count).unwrap_or(u64::MAX),
        album_count: u64::try_from(genre.album_count).unwrap_or(u64::MAX),
    }
}

/// Visible count, duration and cover id of one playlist, in one
/// pass over its entries by reference.
pub(super) fn playlist_summary(view: &MusicView, entries: &[String]) -> (usize, u64, Option<String>) {
    let mut count: usize = 0;
    let mut duration: u64 = 0;
    let mut cover_id: Option<String> = None;
    for entry in entries {
        let Some(track) = view.track_by_id(entry.as_str()) else { continue };
        count += 1;
        duration += u64::from(track.duration_secs.unwrap_or(0));
        if cover_id.is_none() {
            cover_id = view.album_cover_id(track.album_id);
        }
    }
    (count, duration, cover_id)
}

/// Playlist DTO from header fields and one computed summary, for
/// list pages that read only the page playlists in full.
pub(super) fn playlist_dto_from_header(
    view: &MusicView,
    header: &crate::api::model::PlaylistHeaderInfo,
    owner: &str,
    summary: &(usize, u64, Option<String>),
    ctx: &CoverCtx,
) -> MusicPlaylistDto {
    MusicPlaylistDto {
        id: header.id.clone(),
        name: header.name.clone(),
        comment: header.comment.clone(),
        owner: owner.to_string(),
        public: header.public,
        song_count: u64::try_from(summary.0).unwrap_or(u64::MAX),
        duration_secs: summary.1,
        created_ms: header.created_ms,
        changed_ms: header.changed_ms,
        cover_url: ctx.url_for(summary.2.as_deref()),
        source_url: header.source_url.clone(),
        revision: header.revision,
        view_revision: view.last_modified_ms(),
    }
}

pub(super) fn track_dtos<'a>(
    view: &MusicView,
    data: &UserStateData,
    tracks: impl Iterator<Item = &'a MusicTrack>,
    ctx: &CoverCtx,
) -> Vec<MusicTrackDto> {
    tracks.map(|track| track_dto(view, data, track, ctx)).collect()
}
