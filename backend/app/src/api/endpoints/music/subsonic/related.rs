//! Artist and album info, similar songs and top songs.
//!
//! Similar artists and top titles come from the stored lookups; no handler
//! contacts an online service. Every returned entity is in the library and
//! visible for the user.

use super::{
    browsing::{not_found, opt_count, own_read, payload, required_param, songs_payload, SongsPayload, PAGE_CAP},
    model::{artist_entry, artist_id3, AlbumInfo, ArtistInfo, ArtistInfo2},
    response::{SubsonicError, SubsonicResult},
    user::artist_annotations,
    SubsonicRequest,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use tuliprox_library::library::{
    merged_similar_names, music_index::MusicArtist, normalize_match_text, normalized_titles_match, read_artist_info,
    read_artist_relations, resolve_metadata_storage_path, ArtistInfoRecord, ArtistRelations, MetadataStorage,
};

const SIMILAR_ARTISTS_DEFAULT: usize = 20;
const SONGS_DEFAULT: usize = 50;
/// One artist fills at most this part of a similar songs list at first.
const ARTIST_SHARE: usize = 5;

/// The stored relations of one artist, empty while the lookup is off.
async fn relations_of(req: &SubsonicRequest, artist: &str) -> ArtistRelations {
    let config = req.state.app_config.config.load_full();
    let enabled =
        config.metadata_update.as_ref().is_some_and(|update| update.deezer.enabled && update.deezer.similar_artists);
    if !enabled {
        return ArtistRelations::default();
    }
    let storage = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    let dir = MetadataStorage::new(storage).deezer_dir();
    let artist = artist.to_string();
    tokio::task::spawn_blocking(move || read_artist_relations(&dir, &artist)).await.ok().flatten().unwrap_or_default()
}

/// The stored Last.fm info of one artist, empty while the lookup is off.
/// A damaged or missing file reads as empty.
async fn lastfm_of(req: &SubsonicRequest, artist: &str) -> ArtistInfoRecord {
    let config = req.state.app_config.config.load_full();
    let Some(language) = config
        .metadata_update
        .as_ref()
        .filter(|update| update.lastfm.enabled)
        .map(|update| update.lastfm.language.clone())
    else {
        return ArtistInfoRecord::default();
    };
    let storage = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
    let dir = MetadataStorage::new(storage).lastfm_dir();
    let artist = artist.to_string();
    tokio::task::spawn_blocking(move || read_artist_info(&dir, &language, &artist))
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// The artist behind an artist, album or song id.
fn artist_position_of(req: &SubsonicRequest, id: &str) -> SubsonicResult<Option<usize>> {
    if req.view.artist_visible(id) {
        return Ok(req.view.artist_position(id));
    }
    if let Some(album) = req.view.album_by_id(id) {
        return Ok(Some(album.album_artist_id));
    }
    let track = req.view.track_by_id(id).ok_or_else(not_found)?;
    Ok(track.artist_ids.first().or(track.album_artist_ids.first()).copied())
}

/// Positions of the visible artists with one of `names`, in the order of the names.
fn visible_artists_named(req: &SubsonicRequest, names: &[String]) -> Vec<usize> {
    let mut ranks: HashMap<String, usize> = HashMap::new();
    for (rank, name) in names.iter().enumerate() {
        ranks.entry(normalize_match_text(name)).or_insert(rank);
    }
    ranks.remove("");
    if ranks.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<(usize, usize)> = (0..req.index.artists().len())
        .filter_map(|position| {
            let artist = req.view.artist_by_index(position)?;
            Some((*ranks.get(&normalize_match_text(&artist.name))?, position))
        })
        .collect();
    found.sort_unstable();
    found.into_iter().map(|(_, position)| position).collect()
}

struct ArtistFacts<'a> {
    music_brainz_id: Option<String>,
    biography: Option<String>,
    last_fm_url: Option<String>,
    similar: Vec<&'a MusicArtist>,
}

async fn artist_facts(req: &SubsonicRequest) -> SubsonicResult<ArtistFacts<'_>> {
    let Some(position) = artist_position_of(req, required_param(req, "id")?)? else {
        return Ok(ArtistFacts { music_brainz_id: None, biography: None, last_fm_url: None, similar: Vec::new() });
    };
    let artist = &req.index.artists()[position];
    let relations = relations_of(req, &artist.name).await;
    let info = lastfm_of(req, &artist.name).await;
    let names = merged_similar_names(&info.similar, &relations.similar);
    let similar = visible_artists_named(req, &names)
        .into_iter()
        .filter(|similar| *similar != position)
        .filter_map(|similar| req.view.artist_by_index(similar))
        .take(opt_count(req, "count", SIMILAR_ARTISTS_DEFAULT).min(PAGE_CAP))
        .collect();
    Ok(ArtistFacts {
        music_brainz_id: artist.mb_artist_id.as_ref().map(ToString::to_string),
        biography: info.biography,
        last_fm_url: info.url,
        similar,
    })
}

#[derive(Serialize)]
struct ArtistInfoPayload {
    #[serde(rename = "artistInfo")]
    info: ArtistInfo,
}

pub async fn get_artist_info(req: SubsonicRequest) -> SubsonicResult<Value> {
    let facts = artist_facts(&req).await?;
    let similar_artist = own_read(&req, |data| {
        facts.similar.iter().map(|artist| artist_entry(artist, Some(&artist_annotations(data, artist)))).collect()
    })
    .await?;
    payload(ArtistInfoPayload {
        info: ArtistInfo {
            biography: facts.biography,
            music_brainz_id: facts.music_brainz_id,
            last_fm_url: facts.last_fm_url,
            similar_artist,
            ..ArtistInfo::default()
        },
    })
}

#[derive(Serialize)]
struct ArtistInfo2Payload {
    #[serde(rename = "artistInfo2")]
    info: ArtistInfo2,
}

pub async fn get_artist_info2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let facts = artist_facts(&req).await?;
    let similar_artist = own_read(&req, |data| {
        facts.similar.iter().map(|artist| artist_id3(artist, Some(&artist_annotations(data, artist)))).collect()
    })
    .await?;
    payload(ArtistInfo2Payload {
        info: ArtistInfo2 {
            biography: facts.biography,
            music_brainz_id: facts.music_brainz_id,
            last_fm_url: facts.last_fm_url,
            similar_artist,
            ..ArtistInfo2::default()
        },
    })
}

#[derive(Serialize)]
struct AlbumInfoPayload {
    #[serde(rename = "albumInfo")]
    info: AlbumInfo,
}

pub async fn get_album_info(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?;
    let album = match req.view.album_by_id(id) {
        Some(album) => Some(album),
        None => req.view.album_by_index(req.view.track_by_id(id).ok_or_else(not_found)?.album_id),
    };
    let music_brainz_id = album.and_then(|album| album.mb_album_id.as_ref()).map(ToString::to_string);
    payload(AlbumInfoPayload { info: AlbumInfo { music_brainz_id, ..AlbumInfo::default() } })
}

/// Takes songs from every bucket in turn, so a prolific artist does not
/// crowd out the others.
fn take_in_turns(buckets: &mut [Vec<usize>], per_bucket: usize, count: usize) -> Vec<usize> {
    let mut picked = Vec::new();
    for _ in 0..per_bucket {
        for bucket in buckets.iter_mut() {
            if picked.len() == count {
                return picked;
            }
            picked.extend(bucket.pop());
        }
    }
    picked
}

/// Songs like the one behind `id`: random songs of the artist and its similar
/// artists, then songs of the same genre, then more songs of those artists.
async fn similar_song_positions(req: &SubsonicRequest) -> SubsonicResult<Vec<usize>> {
    let id = required_param(req, "id")?;
    let count = opt_count(req, "count", SONGS_DEFAULT).min(PAGE_CAP);
    let Some(position) = artist_position_of(req, id)? else { return Ok(Vec::new()) };
    let relations = relations_of(req, &req.index.artists()[position].name).await;
    let info = lastfm_of(req, &req.index.artists()[position].name).await;
    let names = merged_similar_names(&info.similar, &relations.similar);
    let mut ranks = HashMap::from([(position, 0)]);
    for similar in visible_artists_named(req, &names) {
        let next = ranks.len();
        ranks.entry(similar).or_insert(next);
    }

    let tracks = req.index.tracks();
    let seed_track = req.view.track_by_id(id);
    let mut genre = seed_track.and_then(|track| track.genre_ids.first());
    let mut buckets = vec![Vec::new(); ranks.len()];
    for track_position in req.view.visible_track_indices() {
        let track = &tracks[*track_position];
        let credits = track.artist_ids.iter().chain(&track.album_artist_ids);
        let Some(rank) = credits.filter_map(|artist| ranks.get(artist)).min() else { continue };
        if *rank == 0 {
            genre = genre.or(track.genre_ids.first());
        }
        if seed_track.is_none_or(|seed| seed.id != track.id) {
            buckets[*rank].push(*track_position);
        }
    }
    for bucket in &mut buckets {
        fastrand::shuffle(bucket);
    }

    let mut picked = take_in_turns(&mut buckets, count.div_ceil(ARTIST_SHARE), count);
    if picked.len() < count {
        if let Some(genre) = genre.and_then(|genre| req.index.genres().get(*genre)) {
            let mut known: HashSet<usize> = picked.iter().copied().collect();
            known.extend(seed_track.and_then(|seed| req.index.track_position(&seed.id)));
            let same_genre = req.view.random_songs(PAGE_CAP, Some(&genre.name), None, None, None, fastrand::u64(..));
            let missing = count - picked.len();
            let added: Vec<usize> =
                same_genre.into_iter().filter(|track| !known.contains(track)).take(missing).collect();
            for bucket in &mut buckets {
                bucket.retain(|track| !added.contains(track));
            }
            picked.extend(added);
        }
    }
    let missing = count - picked.len();
    picked.extend(take_in_turns(&mut buckets, missing, missing));
    fastrand::shuffle(&mut picked);
    Ok(picked)
}

#[derive(Serialize)]
struct SimilarSongsPayload {
    #[serde(rename = "similarSongs")]
    songs: SongsPayload,
}

pub async fn get_similar_songs(req: SubsonicRequest) -> SubsonicResult<Value> {
    let positions = similar_song_positions(&req).await?;
    payload(SimilarSongsPayload { songs: songs_payload(&req, &positions).await? })
}

#[derive(Serialize)]
struct SimilarSongs2Payload {
    #[serde(rename = "similarSongs2")]
    songs: SongsPayload,
}

pub async fn get_similar_songs2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let positions = similar_song_positions(&req).await?;
    payload(SimilarSongs2Payload { songs: songs_payload(&req, &positions).await? })
}

#[derive(Serialize)]
struct TopSongsPayload {
    #[serde(rename = "topSongs")]
    songs: SongsPayload,
}

/// The library songs behind the top titles of one artist, by name or id.
/// Each title answers with one song.
pub async fn get_top_songs(req: SubsonicRequest) -> SubsonicResult<Value> {
    let artists: Vec<usize> = match (req.params.get("id"), req.params.get("artist")) {
        (Some(id), _) => artist_position_of(&req, id)?.into_iter().collect(),
        (None, Some(name)) => visible_artists_named(&req, &[name.to_string()]),
        (None, None) => return Err(SubsonicError::missing_parameter("artist")),
    };
    let mut positions = Vec::new();
    if let Some(first) = artists.first() {
        let relations = relations_of(&req, &req.index.artists()[*first].name).await;
        if !relations.top_titles.is_empty() {
            let mut own: Vec<(String, usize)> = req
                .view
                .visible_track_indices()
                .iter()
                .map(|position| (&req.index.tracks()[*position], *position))
                .filter(|(track, _)| track.artist_ids.iter().any(|artist| artists.contains(artist)))
                .map(|(track, position)| (normalize_match_text(&track.title), position))
                .collect();
            for title in &relations.top_titles {
                let title = normalize_match_text(title);
                let hit = own
                    .iter()
                    .position(|(own_title, _)| *own_title == title)
                    .or_else(|| own.iter().position(|(own_title, _)| normalized_titles_match(own_title, &title)));
                positions.extend(hit.map(|hit| own.remove(hit).1));
            }
        }
    }
    positions.truncate(opt_count(&req, "count", SONGS_DEFAULT).min(PAGE_CAP));
    payload(TopSongsPayload { songs: songs_payload(&req, &positions).await? })
}
