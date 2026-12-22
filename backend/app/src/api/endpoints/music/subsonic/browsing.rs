//! Browsing, list, search and info endpoints over the music view.
//!
//! Handlers read the per-target view of the request index snapshot
//! only, so every list holds the tracks of the user's target.
//! Missing required parameters answer error 10, malformed required
//! numbers error 0, unknown or invisible ids error 70, like the
//! reference server.

use super::{
    model::{
        add_track_tags, album_child, album_id3, artist_entry, artist_id3, dir_child, track_child_view,
        track_child_view_untagged, AlbumInfo, Annotations, ArtistInfo, ArtistInfo2, ArtistsId3, Child, Directory,
        Genre, Index, IndexId3, Indexes, MusicFolder, ScanStatus, User,
    },
    response::{SubsonicError, SubsonicResult},
    user::{album_annotations, artist_annotations, id_annotations, track_annotations},
    SubsonicRequest,
};
use crate::api::model::{UserStateData, UserStateError};
use serde::Serialize;
use serde_json::Value;
use tuliprox_library::library::music_index::{
    AlbumListQuery, AlbumListType, MusicAlbum, MusicArtist, MusicTrack, SearchQuery,
};

const PAGE_CAP: usize = 500;

fn payload<T: Serialize>(value: T) -> SubsonicResult<Value> { serde_json::to_value(value).map_err(SubsonicError::from) }

fn not_found() -> SubsonicError { SubsonicError::not_found() }

pub(super) fn required_param<'a>(req: &'a SubsonicRequest, name: &str) -> SubsonicResult<&'a str> {
    req.params.get(name).ok_or_else(|| SubsonicError::missing_parameter(name))
}

/// Optional count with a default. Malformed or negative values fall
/// back to the default, like the reference server int-or helper.
pub(super) fn opt_count(req: &SubsonicRequest, name: &str, default: usize) -> usize {
    req.params
        .get(name)
        .and_then(|value| value.parse::<i64>().ok())
        .and_then(|value| usize::try_from(value).ok())
        .unwrap_or(default)
}

pub(super) fn opt_i64(req: &SubsonicRequest, name: &str, default: i64) -> i64 {
    req.params.get(name).and_then(|value| value.parse::<i64>().ok()).unwrap_or(default)
}

fn required_year(req: &SubsonicRequest, name: &str) -> SubsonicResult<u32> {
    let raw = required_param(req, name)?;
    raw.parse::<u32>()
        .map_err(|_| SubsonicError::generic(format!("invalid parameter '{name}': expected integer, got '{raw}'")))
}

/// Optional year filter. Absent, malformed and zero values mean no bound.
fn opt_year(req: &SubsonicRequest, name: &str) -> Option<u32> {
    let year = req.params.get(name).and_then(|value| value.parse::<u32>().ok())?;
    (year != 0).then_some(year)
}

/// Selected music folder. A malformed value answers a generic
/// error; a valid id without a matching folder answers error 70.
pub(super) fn folder_filter(req: &SubsonicRequest) -> SubsonicResult<Option<u32>> {
    let Some(raw) = req.params.get("musicFolderId") else { return Ok(None) };
    let folder_id: u32 = raw.parse().map_err(|_| {
        SubsonicError::generic(format!("invalid parameter 'musicFolderId': expected integer, got '{raw}'"))
    })?;
    if req.view.folder_visible(folder_id) {
        Ok(Some(folder_id))
    } else {
        Err(not_found())
    }
}

fn seed() -> u64 { fastrand::u64(..) }

/// Projects one answer out of the requesting user state inside
/// the epoch read, so only the answer clones out. A request
/// without a user projects over the empty state. Only the
/// incarnation that authenticated reads its state, so a recreated
/// account under the same name answers not authorized. A state
/// file that cannot load answers with a fixed generic message, so
/// a browsing call never treats an unreadable file as an empty
/// state and never leaks the server file path.
async fn own_read<T>(req: &SubsonicRequest, project: impl FnOnce(&UserStateData) -> T) -> SubsonicResult<T> {
    if let Some(user) = &req.user {
        match req.state.subsonic_users.read_if_epoch(&user.key, user.epoch, project).await {
            Ok(Some(value)) => Ok(value),
            Ok(None) | Err(UserStateError::Stale | UserStateError::Retired) => Err(SubsonicError::not_authorized()),
            Err(err) => {
                log::warn!("Subsonic user state load failed for '{}': {err}", user.username);
                Err(SubsonicError::generic("Internal server error"))
            }
        }
    } else {
        let empty = UserStateData::default();
        Ok(project(&empty))
    }
}

#[derive(Serialize)]
struct MusicFoldersPayload {
    #[serde(rename = "musicFolders")]
    folders: MusicFolders,
}

#[derive(Serialize)]
struct MusicFolders {
    #[serde(rename = "musicFolder", skip_serializing_if = "Vec::is_empty")]
    folders: Vec<MusicFolder>,
}

pub async fn get_music_folders(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folders = req
        .view
        .folders()
        .into_iter()
        .map(|folder| MusicFolder { id: folder.id, name: Some(folder.name.to_string()) })
        .collect();
    payload(MusicFoldersPayload { folders: MusicFolders { folders } })
}

#[derive(Serialize)]
struct IndexesPayload {
    indexes: Indexes,
}

pub async fn get_indexes(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folder_id = folder_filter(&req)?;
    // The stamp covers the index publish and the target catalog
    // load, so a catalog-only change also reports as modified.
    let modified = req.view.last_modified_ms();
    let since = opt_i64(&req, "ifModifiedSince", 0);
    let (index, child) = if modified > since {
        let groups = req.view.top_level_artists(folder_id);
        let kept: Vec<usize> = groups
            .iter()
            .map(|group| group.artist_ids.iter().filter(|id| req.view.artist_by_index(**id).is_some()).count())
            .collect();
        let artists: Vec<&MusicArtist> = groups
            .iter()
            .flat_map(|group| group.artist_ids.iter())
            .filter_map(|id| req.view.artist_by_index(*id))
            .collect();
        // Tracks sitting directly in a folder root have no artist
        // group; list them as top-level children.
        let folders: Vec<u32> = match folder_id {
            Some(id) => vec![id],
            None => req.view.folders().into_iter().map(|folder| folder.id).collect(),
        };
        let tracks: Vec<&MusicTrack> = folders
            .iter()
            .flat_map(|id| req.view.top_level_index(*id).track_ids)
            .filter_map(|track_id| req.index.tracks().get(track_id))
            .collect();
        let (artist_ann, track_ann) = own_read(&req, |data| {
            (
                artists.iter().map(|a| artist_annotations(data, a)).collect::<Vec<_>>(),
                tracks.iter().map(|track| track_annotations(data, track)).collect::<Vec<_>>(),
            )
        })
        .await?;
        let mut flat = artists
            .iter()
            .zip(artist_ann.iter())
            .map(|(a, ann)| artist_entry(a, Some(ann)))
            .collect::<Vec<_>>()
            .into_iter();
        let index = groups
            .into_iter()
            .zip(kept)
            .map(|(group, kept)| Index { name: group.letter.to_string(), artist: flat.by_ref().take(kept).collect() })
            .collect();
        let child = tracks
            .iter()
            .zip(track_ann.iter())
            .map(|(track, ann)| track_child_view(&req.view, track, Some(ann)))
            .collect();
        (index, child)
    } else {
        (Vec::new(), Vec::new())
    };
    payload(IndexesPayload {
        indexes: Indexes {
            last_modified: modified,
            ignored_articles: req.index.ignored_articles().to_string(),
            index,
            child,
        },
    })
}

#[derive(Serialize)]
struct ArtistsPayload {
    artists: ArtistsId3,
}

pub async fn get_artists(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folder_id = folder_filter(&req)?;
    let groups = req.view.top_level_artists(folder_id);
    let kept: Vec<usize> = groups
        .iter()
        .map(|group| group.artist_ids.iter().filter(|id| req.view.artist_by_index(**id).is_some()).count())
        .collect();
    let artists: Vec<&MusicArtist> = groups
        .iter()
        .flat_map(|group| group.artist_ids.iter())
        .filter_map(|id| req.view.artist_by_index(*id))
        .collect();
    let ann = own_read(&req, |data| artists.iter().map(|a| artist_annotations(data, a)).collect::<Vec<_>>()).await?;
    let mut flat =
        artists.iter().zip(ann.iter()).map(|(a, ann)| artist_id3(a, Some(ann))).collect::<Vec<_>>().into_iter();
    let index = groups
        .into_iter()
        .zip(kept)
        .map(|(group, kept)| IndexId3 { name: group.letter.to_string(), artist: flat.by_ref().take(kept).collect() })
        .collect();
    payload(ArtistsPayload {
        artists: ArtistsId3 {
            last_modified: req.view.last_modified_ms(),
            ignored_articles: req.index.ignored_articles().to_string(),
            index,
        },
    })
}

#[derive(Serialize)]
struct DirectoryPayload {
    directory: Directory,
}

fn dir_directory(
    req: &SubsonicRequest,
    dir: &tuliprox_library::library::music_index::MusicDir,
    data: &UserStateData,
) -> Directory {
    let mut child: Vec<Child> = dir
        .child_dir_ids
        .iter()
        .filter_map(|id| req.view.dir_by_index(*id))
        .map(|d| dir_child(&req.index, d, Some(&id_annotations(data, d.id.as_ref()))))
        .collect();
    child.extend(
        dir.track_ids
            .iter()
            .filter_map(|id| req.index.tracks().get(*id))
            .map(|t| track_child_view_untagged(&req.view, t, Some(&track_annotations(data, t)))),
    );
    let ann = id_annotations(data, dir.id.as_ref());
    let mut directory = Directory {
        id: dir.id.to_string(),
        parent: dir.parent_id.and_then(|parent| req.index.dirs().get(parent)).map(|parent| parent.id.to_string()),
        name: dir.name.to_string(),
        starred: None,
        user_rating: None,
        average_rating: None,
        play_count: None,
        child,
    };
    ann.apply_directory(&mut directory);
    directory
}

pub async fn get_music_directory(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    let mut directory = own_read(&req, |data| {
        if let Ok(dir) = req.require_visible_dir(id) {
            Ok(dir_directory(&req, dir, data))
        } else if let Ok(folder_id) = id.parse::<u32>() {
            match req.index.root_dir(folder_id).and_then(|root| req.view.dir_by_id(root.id.as_ref())) {
                Some(root) => Ok(dir_directory(&req, root, data)),
                None => Err(not_found()),
            }
        } else if let Some(artist) = req.view.artist_by_id(id) {
            let ann = artist_annotations(data, artist);
            let mut directory = Directory {
                id: artist.id.to_string(),
                parent: None,
                name: artist.name.to_string(),
                starred: None,
                user_rating: None,
                average_rating: None,
                play_count: None,
                child: artist
                    .album_ids
                    .iter()
                    .filter_map(|album_id| req.view.album_by_index(*album_id))
                    .map(|album| album_child(&req.index, album, Some(&album_annotations(data, &req.index, album))))
                    .collect(),
            };
            ann.apply_directory(&mut directory);
            Ok(directory)
        } else if let Some(album) = req.view.album_by_id(id) {
            let artist_id = req.index.artists().get(album.album_artist_id).map(|artist| artist.id.to_string());
            let ann = album_annotations(data, &req.index, album);
            let mut directory = Directory {
                id: album.id.to_string(),
                parent: artist_id,
                name: album.name.to_string(),
                starred: None,
                user_rating: None,
                average_rating: None,
                play_count: None,
                child: album
                    .track_ids
                    .iter()
                    .filter_map(|track_id| req.index.tracks().get(*track_id))
                    .map(|track| track_child_view_untagged(&req.view, track, Some(&track_annotations(data, track))))
                    .collect(),
            };
            ann.apply_directory(&mut directory);
            Ok(directory)
        } else {
            Err(not_found())
        }
    })
    .await??;
    add_track_tags(req.view.index(), &mut directory.child).await;
    payload(DirectoryPayload { directory })
}

#[derive(Serialize)]
struct ArtistPayload {
    artist: super::model::ArtistWithAlbumsId3,
}

pub async fn get_artist(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    let artist = req.require_visible_artist(id)?;
    let albums: Vec<&MusicAlbum> =
        artist.album_ids.iter().filter_map(|album_id| req.view.album_by_index(*album_id)).collect();
    let (ann, album_ann) = own_read(&req, |data| {
        (
            artist_annotations(data, artist),
            albums.iter().map(|album| album_annotations(data, &req.index, album)).collect::<Vec<_>>(),
        )
    })
    .await?;
    let albums =
        albums.iter().zip(album_ann.iter()).map(|(album, ann)| album_id3(&req.index, album, Some(ann))).collect();
    payload(ArtistPayload {
        artist: super::model::ArtistWithAlbumsId3 { artist: artist_id3(artist, Some(&ann)), album: albums },
    })
}

#[derive(Serialize)]
struct AlbumPayload {
    album: super::model::AlbumId3WithSongs,
}

pub async fn get_album(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    let album = req.require_visible_album(id)?;
    let tracks: Vec<&MusicTrack> =
        album.track_ids.iter().filter_map(|track_id| req.index.tracks().get(*track_id)).collect();
    let (ann, track_ann) = own_read(&req, |data| {
        (
            album_annotations(data, &req.index, album),
            tracks.iter().map(|track| track_annotations(data, track)).collect::<Vec<_>>(),
        )
    })
    .await?;
    let songs =
        tracks.iter().zip(track_ann.iter()).map(|(track, ann)| track_child_view(&req.view, track, Some(ann))).collect();
    payload(AlbumPayload {
        album: super::model::AlbumId3WithSongs { album: album_id3(&req.index, album, Some(&ann)), song: songs },
    })
}

#[derive(Serialize)]
struct SongPayload {
    song: Child,
}

pub async fn get_song(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    let track = req.require_visible_track(id)?;
    let ann = own_read(&req, |data| track_annotations(data, track)).await?;
    payload(SongPayload { song: track_child_view(&req.view, track, Some(&ann)) })
}

#[derive(Serialize)]
struct GenresPayload {
    genres: GenresBody,
}

#[derive(Serialize)]
struct GenresBody {
    #[serde(rename = "genre", skip_serializing_if = "Vec::is_empty")]
    genres: Vec<Genre>,
}

pub async fn get_genres(req: SubsonicRequest) -> SubsonicResult<Value> {
    let genres = req
        .view
        .genres()
        .iter()
        .map(|genre| Genre {
            value: genre.name.to_string(),
            song_count: u64::try_from(genre.song_count).unwrap_or(u64::MAX),
            album_count: u64::try_from(genre.album_count).unwrap_or(u64::MAX),
        })
        .collect();
    payload(GenresPayload { genres: GenresBody { genres } })
}

#[derive(Serialize)]
struct AlbumListPayload {
    #[serde(rename = "albumList")]
    album_list: AlbumListBody,
}

#[derive(Serialize)]
struct AlbumList2Payload {
    #[serde(rename = "albumList2")]
    album_list: AlbumList2Body,
}

#[derive(Serialize)]
struct AlbumListBody {
    #[serde(rename = "album", skip_serializing_if = "Vec::is_empty")]
    albums: Vec<Child>,
}

#[derive(Serialize)]
struct AlbumList2Body {
    #[serde(rename = "album", skip_serializing_if = "Vec::is_empty")]
    albums: Vec<super::model::AlbumId3>,
}

/// Album list kinds that sort by the requesting user state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserAlbumList {
    Frequent,
    Recent,
    Starred,
    Highest,
}

enum AlbumListRequest<'a> {
    Index(AlbumListQuery<'a>),
    User(UserAlbumList, Option<u32>, usize, usize),
}

fn album_list_request(req: &SubsonicRequest) -> SubsonicResult<AlbumListRequest<'_>> {
    let list_type = required_param(req, "type")?;
    let user_kind = match list_type {
        "frequent" => Some(UserAlbumList::Frequent),
        "recent" => Some(UserAlbumList::Recent),
        "starred" => Some(UserAlbumList::Starred),
        "highest" => Some(UserAlbumList::Highest),
        _ => None,
    };
    if let Some(kind) = user_kind {
        return Ok(AlbumListRequest::User(
            kind,
            folder_filter(req)?,
            opt_count(req, "offset", 0),
            opt_count(req, "size", 10).min(PAGE_CAP),
        ));
    }
    let folder_id = folder_filter(req)?;
    let base = AlbumListQuery {
        list_type: AlbumListType::Random,
        offset: opt_count(req, "offset", 0),
        size: opt_count(req, "size", 10).min(PAGE_CAP),
        music_folder_id: folder_id,
        from_year: None,
        to_year: None,
        genre: None,
        seed: seed(),
    };
    let query = match list_type {
        "random" => base,
        "newest" => AlbumListQuery { list_type: AlbumListType::Newest, ..base },
        "alphabeticalByName" => AlbumListQuery { list_type: AlbumListType::AlphabeticalByName, ..base },
        "alphabeticalByArtist" => AlbumListQuery { list_type: AlbumListType::AlphabeticalByArtist, ..base },
        "byYear" => AlbumListQuery {
            list_type: AlbumListType::ByYear,
            from_year: Some(required_year(req, "fromYear")?),
            to_year: Some(required_year(req, "toYear")?),
            ..base
        },
        "byGenre" => {
            let genre = required_param(req, "genre")?;
            AlbumListQuery { list_type: AlbumListType::ByGenre, genre: Some(genre), ..base }
        }
        other => return Err(SubsonicError::generic(format!("type '{other}' not implemented"))),
    };
    Ok(AlbumListRequest::Index(query))
}

/// Album indices for a per-user list kind: frequent by summed play
/// count, recent by latest play, starred by star date and highest by
/// rating, each descending with the visible album sort name as
/// tie-break. Scoring walks the play, star and rating records
/// only, so the cost follows the user's history instead of the
/// whole catalog; albums without a record never rank.
fn user_album_list_scored(
    view: &crate::api::model::MusicView,
    data: &UserStateData,
    kind: UserAlbumList,
    folder_id: Option<u32>,
) -> Vec<(usize, i64)> {
    let mut scored: Vec<(usize, i64)> = Vec::new();
    let push_scored = |album_index: usize, score: i64, scored: &mut Vec<(usize, i64)>| {
        if score <= 0 {
            return;
        }
        let Some(album) = view.album_by_index(album_index) else { return };
        if folder_id.is_some_and(|wanted| !album.in_music_folder(wanted)) {
            return;
        }
        scored.push((album_index, score));
    };
    match kind {
        UserAlbumList::Frequent | UserAlbumList::Recent => {
            let mut aggregated: std::collections::HashMap<usize, (u64, i64)> = std::collections::HashMap::new();
            for (track_id, stat) in &data.plays {
                if stat.count == 0 && stat.last_ms <= 0 {
                    continue;
                }
                let Some(track) = view.track_by_id(track_id.as_str()) else { continue };
                let entry = aggregated.entry(track.album_id).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(stat.count);
                entry.1 = entry.1.max(stat.last_ms);
            }
            for (album_index, (count, last_ms)) in aggregated {
                let score =
                    if kind == UserAlbumList::Frequent { i64::try_from(count).unwrap_or(i64::MAX) } else { last_ms };
                push_scored(album_index, score, &mut scored);
            }
        }
        UserAlbumList::Starred => {
            for (album_id, starred_ms) in &data.starred {
                if let Some(album) = view.album_by_id(album_id.as_str()) {
                    let position = view.album_position(album.id.as_ref()).unwrap_or(usize::MAX);
                    push_scored(position, *starred_ms, &mut scored);
                }
            }
        }
        UserAlbumList::Highest => {
            for (album_id, rating) in &data.ratings {
                if let Some(album) = view.album_by_id(album_id.as_str()) {
                    let position = view.album_position(album.id.as_ref()).unwrap_or(usize::MAX);
                    push_scored(position, *rating, &mut scored);
                }
            }
        }
    }
    scored
}

fn by_album_rank(view: &crate::api::model::MusicView, a: &(usize, i64), b: &(usize, i64)) -> std::cmp::Ordering {
    b.1.cmp(&a.1).then_with(|| {
        let sort_name = |idx: usize| view.album_by_index(idx).map_or("", |album| album.sort_name.as_ref());
        sort_name(a.0).cmp(sort_name(b.0)).then_with(|| a.0.cmp(&b.0))
    })
}

/// One page of a per-user album list plus its pre-page total.
/// Only the page ranks fully: a partial selection keeps the rest
/// out of the sort past the page.
pub(crate) fn user_album_list_page(
    view: &crate::api::model::MusicView,
    _index: &tuliprox_library::library::MusicIndex,
    data: &UserStateData,
    kind: UserAlbumList,
    folder_id: Option<u32>,
    offset: usize,
    size: usize,
) -> (usize, Vec<usize>) {
    let mut scored = user_album_list_scored(view, data, kind, folder_id);
    let total = scored.len();
    if size == 0 {
        return (total, Vec::new());
    }
    if offset >= total {
        return (total, Vec::new());
    }
    let end = offset.saturating_add(size).min(total);
    if end > offset && total > end {
        scored.select_nth_unstable_by(end - 1, |a, b| by_album_rank(view, a, b));
        scored.truncate(end);
    }
    scored.sort_by(|a, b| by_album_rank(view, a, b));
    let page = scored.into_iter().skip(offset).map(|(album_index, _)| album_index).collect();
    (total, page)
}

/// The returned page of one album list with the annotations of
/// the page albums. A per-user kind ranks inside its read; an
/// index kind reads only the page annotations. The first empty
/// read keeps the old error order: state load errors precede
/// list parsing.
async fn album_list_items(req: &SubsonicRequest) -> SubsonicResult<Vec<(&MusicAlbum, Annotations)>> {
    own_read(req, |_| ()).await?;
    let annotated = |data: &UserStateData, indices: Vec<usize>| {
        indices
            .into_iter()
            .filter_map(|id| req.view.album_by_index(id))
            .map(|album| (album, album_annotations(data, &req.index, album)))
            .collect::<Vec<_>>()
    };
    match album_list_request(req)? {
        AlbumListRequest::Index(query) => {
            let indices = req.view.album_list(query);
            own_read(req, |data| annotated(data, indices)).await
        }
        AlbumListRequest::User(kind, folder_id, offset, size) => {
            own_read(req, |data| {
                annotated(data, user_album_list_page(&req.view, &req.index, data, kind, folder_id, offset, size).1)
            })
            .await
        }
    }
}

pub async fn get_album_list(req: SubsonicRequest) -> SubsonicResult<Value> {
    let albums = album_list_items(&req)
        .await?
        .into_iter()
        .map(|(album, ann)| album_child(&req.index, album, Some(&ann)))
        .collect();
    payload(AlbumListPayload { album_list: AlbumListBody { albums } })
}

pub async fn get_album_list2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let albums = album_list_items(&req)
        .await?
        .into_iter()
        .map(|(album, ann)| album_id3(&req.index, album, Some(&ann)))
        .collect();
    payload(AlbumList2Payload { album_list: AlbumList2Body { albums } })
}

#[derive(Serialize)]
struct SongsPayload {
    #[serde(rename = "song", skip_serializing_if = "Vec::is_empty")]
    songs: Vec<Child>,
}

#[derive(Serialize)]
struct RandomSongsPayload {
    #[serde(rename = "randomSongs")]
    random_songs: SongsPayload,
}

pub async fn get_random_songs(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folder_id = folder_filter(&req)?;
    let size = opt_count(&req, "size", 10).min(PAGE_CAP);
    let indices = req.view.random_songs(
        size,
        req.params.get("genre"),
        opt_year(&req, "fromYear"),
        opt_year(&req, "toYear"),
        folder_id,
        seed(),
    );
    let tracks: Vec<&MusicTrack> = indices.iter().filter_map(|id| req.index.tracks().get(*id)).collect();
    let ann =
        own_read(&req, |data| tracks.iter().map(|track| track_annotations(data, track)).collect::<Vec<_>>()).await?;
    let songs =
        tracks.iter().zip(ann.iter()).map(|(track, ann)| track_child_view(&req.view, track, Some(ann))).collect();
    payload(RandomSongsPayload { random_songs: SongsPayload { songs } })
}

#[derive(Serialize)]
struct SongsByGenrePayload {
    #[serde(rename = "songsByGenre")]
    songs_by_genre: SongsPayload,
}

pub async fn get_songs_by_genre(req: SubsonicRequest) -> SubsonicResult<Value> {
    let genre = required_param(&req, "genre")?;
    let folder_id = folder_filter(&req)?;
    let indices = req.view.songs_by_genre(genre, opt_count(&req, "count", 10), opt_count(&req, "offset", 0), folder_id);
    let tracks: Vec<&MusicTrack> = indices.iter().filter_map(|id| req.index.tracks().get(*id)).collect();
    let ann =
        own_read(&req, |data| tracks.iter().map(|track| track_annotations(data, track)).collect::<Vec<_>>()).await?;
    let songs =
        tracks.iter().zip(ann.iter()).map(|(track, ann)| track_child_view(&req.view, track, Some(ann))).collect();
    payload(SongsByGenrePayload { songs_by_genre: SongsPayload { songs } })
}

struct SearchHits {
    artists: Vec<usize>,
    albums: Vec<usize>,
    songs: Vec<usize>,
}

fn search_hits(req: &SubsonicRequest) -> SubsonicResult<SearchHits> {
    let folder_id = folder_filter(req)?;
    let query = req.params.get("query").unwrap_or("\"\"");
    let results = req.view.search3(&SearchQuery {
        query,
        artist_offset: opt_count(req, "artistOffset", 0),
        artist_count: opt_count(req, "artistCount", 20),
        album_offset: opt_count(req, "albumOffset", 0),
        album_count: opt_count(req, "albumCount", 20),
        song_offset: opt_count(req, "songOffset", 0),
        song_count: opt_count(req, "songCount", 20),
        music_folder_id: folder_id,
    });
    Ok(SearchHits { artists: results.artists.items, albums: results.albums.items, songs: results.songs.items })
}

#[derive(Serialize)]
struct SearchResult2Payload {
    #[serde(rename = "searchResult2")]
    result: SearchResult2Body,
}

#[derive(Serialize)]
struct SearchResult2Body {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artist: Vec<super::model::Artist>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    album: Vec<Child>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    song: Vec<Child>,
}

/// The returned search hits with the annotations of the page
/// items. One read covers all three hit lists.
async fn search_annotations<'a>(
    req: &'a SubsonicRequest,
    hits: &SearchHits,
) -> SubsonicResult<(
    Vec<(&'a MusicArtist, Annotations)>,
    Vec<(&'a MusicAlbum, Annotations)>,
    Vec<(&'a MusicTrack, Annotations)>,
)> {
    let artists: Vec<&MusicArtist> = hits.artists.iter().filter_map(|id| req.view.artist_by_index(*id)).collect();
    let albums: Vec<&MusicAlbum> = hits.albums.iter().filter_map(|id| req.view.album_by_index(*id)).collect();
    let tracks: Vec<&MusicTrack> = hits.songs.iter().filter_map(|id| req.index.tracks().get(*id)).collect();
    let (artist_ann, album_ann, track_ann) = own_read(req, |data| {
        (
            artists.iter().map(|a| artist_annotations(data, a)).collect::<Vec<_>>(),
            albums.iter().map(|a| album_annotations(data, &req.index, a)).collect::<Vec<_>>(),
            tracks.iter().map(|t| track_annotations(data, t)).collect::<Vec<_>>(),
        )
    })
    .await?;
    Ok((
        artists.into_iter().zip(artist_ann).collect(),
        albums.into_iter().zip(album_ann).collect(),
        tracks.into_iter().zip(track_ann).collect(),
    ))
}

pub async fn search2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let hits = search_hits(&req)?;
    let (artists, albums, tracks) = search_annotations(&req, &hits).await?;
    payload(SearchResult2Payload {
        result: SearchResult2Body {
            artist: artists.into_iter().map(|(a, ann)| artist_entry(a, Some(&ann))).collect(),
            album: albums.into_iter().map(|(a, ann)| album_child(&req.index, a, Some(&ann))).collect(),
            song: tracks.into_iter().map(|(t, ann)| track_child_view(&req.view, t, Some(&ann))).collect(),
        },
    })
}

#[derive(Serialize)]
struct SearchResult3Payload {
    #[serde(rename = "searchResult3")]
    result: SearchResult3Body,
}

#[derive(Serialize)]
struct SearchResult3Body {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artist: Vec<super::model::ArtistId3>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    album: Vec<super::model::AlbumId3>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    song: Vec<Child>,
}

pub async fn search3(req: SubsonicRequest) -> SubsonicResult<Value> {
    let hits = search_hits(&req)?;
    let (artists, albums, tracks) = search_annotations(&req, &hits).await?;
    payload(SearchResult3Payload {
        result: SearchResult3Body {
            artist: artists.into_iter().map(|(a, ann)| artist_id3(a, Some(&ann))).collect(),
            album: albums.into_iter().map(|(a, ann)| album_id3(&req.index, a, Some(&ann))).collect(),
            song: tracks.into_iter().map(|(t, ann)| track_child_view(&req.view, t, Some(&ann))).collect(),
        },
    })
}

#[derive(Serialize)]
struct ArtistInfoPayload {
    #[serde(rename = "artistInfo")]
    info: ArtistInfo,
}

pub async fn get_artist_info(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    if !req.entity_visible(id) {
        return Err(not_found());
    }
    payload(ArtistInfoPayload { info: ArtistInfo::default() })
}

#[derive(Serialize)]
struct ArtistInfo2Payload {
    #[serde(rename = "artistInfo2")]
    info: ArtistInfo2,
}

pub async fn get_artist_info2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    if !req.entity_visible(id) {
        return Err(not_found());
    }
    payload(ArtistInfo2Payload { info: ArtistInfo2::default() })
}

#[derive(Serialize)]
struct AlbumInfoPayload {
    #[serde(rename = "albumInfo")]
    info: AlbumInfo,
}

pub async fn get_album_info(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    if !req.view.album_visible(id) && !req.view.track_visible(id) {
        return Err(not_found());
    }
    payload(AlbumInfoPayload { info: AlbumInfo::default() })
}

pub async fn get_album_info2(req: SubsonicRequest) -> SubsonicResult<Value> { get_album_info(req).await }

#[derive(Serialize)]
struct SimilarSongsPayload {
    #[serde(rename = "similarSongs")]
    songs: SongsPayload,
}

pub async fn get_similar_songs(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    if !req.entity_visible(id) {
        return Err(not_found());
    }
    payload(SimilarSongsPayload { songs: SongsPayload { songs: Vec::new() } })
}

#[derive(Serialize)]
struct SimilarSongs2Payload {
    #[serde(rename = "similarSongs2")]
    songs: SongsPayload,
}

pub async fn get_similar_songs2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    if !req.entity_visible(id) {
        return Err(not_found());
    }
    payload(SimilarSongs2Payload { songs: SongsPayload { songs: Vec::new() } })
}

#[derive(Serialize)]
struct TopSongsPayload {
    #[serde(rename = "topSongs")]
    songs: SongsPayload,
}

pub async fn get_top_songs(req: SubsonicRequest) -> SubsonicResult<Value> {
    if req.params.get("id").is_none() && req.params.get("artist").is_none() {
        return Err(SubsonicError::missing_parameter("artist"));
    }
    if let Some(id) = req.params.get("id") {
        if !req.entity_visible(id) {
            return Err(not_found());
        }
    }
    payload(TopSongsPayload { songs: SongsPayload { songs: Vec::new() } })
}

#[derive(Serialize)]
struct UserPayload {
    user: User,
}

pub async fn get_user(req: SubsonicRequest) -> SubsonicResult<Value> {
    let username = required_param(&req, "username")?;
    let Some(logged) = &req.user else { return Err(SubsonicError::not_authorized()) };
    if !username.eq_ignore_ascii_case(&logged.username) {
        return Err(SubsonicError::not_authorized());
    }
    payload(UserPayload {
        user: User {
            username: logged.username.clone(),
            scrobbling_enabled: true,
            admin_role: false,
            settings_role: false,
            download_role: true,
            upload_role: false,
            playlist_role: true,
            cover_art_role: true,
            comment_role: false,
            podcast_role: false,
            stream_role: true,
            jukebox_role: false,
            share_role: false,
            video_conversion_role: false,
            folder: req.view.folders().into_iter().map(|folder| folder.id).collect(),
        },
    })
}

#[derive(Serialize)]
struct ScanStatusPayload {
    #[serde(rename = "scanStatus")]
    status: ScanStatus,
}

pub async fn get_scan_status(req: SubsonicRequest) -> SubsonicResult<Value> {
    let (scanning, _count) = req.state.music_index.scan_status();
    let count = req.view.visible_track_count();
    payload(ScanStatusPayload { status: ScanStatus { scanning, count: u64::try_from(count).unwrap_or(u64::MAX) } })
}

pub async fn start_scan(_req: SubsonicRequest) -> SubsonicResult<Value> { Err(SubsonicError::not_authorized()) }
