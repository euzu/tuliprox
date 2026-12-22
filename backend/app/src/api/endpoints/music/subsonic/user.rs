//! Per-user endpoints: playlists, stars, ratings, scrobble, now
//! playing, the play queue and bookmarks.
//!
//! Handlers read tracks through the view of the requesting target:
//! writers reject invisible ids like unknown ones, readers skip
//! invisible entries and counts, and the stored ids stay untouched.
//! Validation runs before every store commit, so a rejected change
//! leaves the state unchanged.

use super::{
    browsing::folder_filter,
    model::{
        add_track_tags, album_child, album_id3, artist_entry, artist_id3, iso_utc, track_child_view,
        track_child_view_untagged, AlbumId3, Annotations, Artist, ArtistId3, Child,
    },
    response::{SubsonicError, SubsonicResult},
    SubsonicRequest,
};
use crate::api::model::{
    ensure_bookmark_room, ensure_comment_len, ensure_name_len, ensure_play_room, ensure_playlist_entries,
    ensure_playlist_room, ensure_queue_entries, ensure_rating_room, ensure_scrobble_batch, ensure_starred_room,
    AppState, BookmarkData, MusicView, NowPlayingEntry, PlaylistData, QueueData, ScrobbleEvent, UserStateData,
    UserStateError,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use tuliprox_library::library::music_index::{MusicAlbum, MusicArtist, MusicIndex, MusicTrack};

fn payload<T: Serialize>(value: T) -> SubsonicResult<Value> { serde_json::to_value(value).map_err(SubsonicError::from) }

fn empty_value() -> Value { Value::Object(serde_json::Map::new()) }

/// Store errors answer with a fixed generic message; the detail
/// stays in the server log. Limit messages hold no server path, so
/// they keep reaching the client.
fn store_error(err: UserStateError) -> SubsonicError {
    match err {
        UserStateError::NotFound => SubsonicError::not_found(),
        // The account incarnation that authenticated is gone, so the
        // credentials no longer authorize this write.
        UserStateError::Stale | UserStateError::Retired => SubsonicError::not_authorized(),
        UserStateError::Limit(message) => SubsonicError::generic(message),
        UserStateError::Superseded | UserStateError::PlaylistSuperseded | UserStateError::PositionSuperseded => {
            SubsonicError::conflict()
        }
        UserStateError::InvalidPosition => SubsonicError::generic("Invalid position"),
        other @ UserStateError::Io(_) => {
            log::warn!("Subsonic user state failed: {other}");
            SubsonicError::internal_error()
        }
    }
}

/// The current unix time in milliseconds.
pub(super) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

fn username(req: &SubsonicRequest) -> SubsonicResult<String> {
    req.user.clone().map(|user| user.username).ok_or_else(SubsonicError::not_authorized)
}

/// The incarnation epoch captured at authentication. Every write of
/// this request commits against it at the store boundary, so a
/// write that resumes after the account was retired and recreated
/// cannot land on the new account.
fn auth_epoch(req: &SubsonicRequest) -> SubsonicResult<u64> {
    req.user.as_ref().map(|user| user.epoch).ok_or_else(SubsonicError::not_authorized)
}

/// The effective state key captured at authentication. Every store
/// write of this request addresses this key, so a write that resumes
/// after the account was deleted and recreated cannot land on the
/// new account.
fn auth_key(req: &SubsonicRequest) -> SubsonicResult<String> {
    req.user.as_ref().map(|user| user.key.clone()).ok_or_else(SubsonicError::not_authorized)
}

fn required_param<'a>(req: &'a SubsonicRequest, name: &str) -> SubsonicResult<&'a str> {
    req.params.get(name).ok_or_else(|| SubsonicError::missing_parameter(name))
}

/// Projects one answer out of the stored state of the requesting
/// user, only for the incarnation that authenticated. The closure
/// runs inside the epoch read and only the answer clones out. A
/// recreated account under the same name answers not authorized
/// instead of its private state.
pub(super) async fn own_read<T>(req: &SubsonicRequest, project: impl FnOnce(&UserStateData) -> T) -> SubsonicResult<T> {
    let Some(user) = &req.user else { return Err(SubsonicError::not_authorized()) };
    match req.state.subsonic_users.read_if_epoch(&user.key, user.epoch, project).await {
        Ok(Some(value)) => Ok(value),
        Ok(None) => Err(SubsonicError::not_authorized()),
        Err(err) => Err(store_error(err)),
    }
}

fn iso_ms(ms: i64) -> Option<String> { iso_utc(ms.div_euclid(1000)) }

fn play_count(stat_count: u64) -> Option<i64> { i64::try_from(stat_count).ok() }

fn rating_as_f64(rating: Option<i64>) -> Option<f64> { rating.map(|value| f64::from(u8::try_from(value).unwrap_or(0))) }

/// Annotations of one track for the given user state.
pub(crate) fn track_annotations(data: &UserStateData, track: &MusicTrack) -> Annotations {
    let id = track.id.as_ref();
    let stat = data.plays.get(id);
    let rating = data.ratings.get(id).copied();
    Annotations {
        starred: data.starred.get(id).and_then(|ms| iso_ms(*ms)),
        played: stat.and_then(|stat| iso_ms(stat.last_ms)),
        user_rating: rating,
        average_rating: rating_as_f64(rating),
        play_count: stat.and_then(|stat| play_count(stat.count)),
    }
}

/// Annotations of one album. Play count sums the album tracks and the
/// played date is their latest play.
pub(crate) fn album_annotations(data: &UserStateData, index: &MusicIndex, album: &MusicAlbum) -> Annotations {
    let id = album.id.as_ref();
    let mut total: u64 = 0;
    let mut last_ms: Option<i64> = None;
    for track_id in &album.track_ids {
        if let Some(track) = index.tracks().get(*track_id) {
            if let Some(stat) = data.plays.get(track.id.as_ref()) {
                total = total.saturating_add(stat.count);
                last_ms = Some(last_ms.map_or(stat.last_ms, |current| current.max(stat.last_ms)));
            }
        }
    }
    let rating = data.ratings.get(id).copied();
    Annotations {
        starred: data.starred.get(id).and_then(|ms| iso_ms(*ms)),
        played: last_ms.and_then(iso_ms),
        user_rating: rating,
        average_rating: rating_as_f64(rating),
        play_count: (total > 0).then(|| play_count(total)).flatten(),
    }
}

/// Annotations of one artist. The average rating mirrors the own rating
/// in this single-user view.
pub(crate) fn artist_annotations(data: &UserStateData, artist: &MusicArtist) -> Annotations {
    let id = artist.id.as_ref();
    let rating = data.ratings.get(id).copied();
    Annotations {
        starred: data.starred.get(id).and_then(|ms| iso_ms(*ms)),
        played: None,
        user_rating: rating,
        average_rating: rating_as_f64(rating),
        play_count: None,
    }
}

/// Star and rating annotations for one plain id, used for directories.
pub(super) fn id_annotations(data: &UserStateData, id: &str) -> Annotations {
    let rating = data.ratings.get(id).copied();
    Annotations {
        starred: data.starred.get(id).and_then(|ms| iso_ms(*ms)),
        played: None,
        user_rating: rating,
        average_rating: rating_as_f64(rating),
        play_count: None,
    }
}

/// Track ids of the entries visible to the viewer, in order.
/// Invisible entries stay stored; readers only skip them here.
#[cfg(test)]
pub(crate) fn visible_entry_ids(view: &MusicView, entries: &[String]) -> Vec<String> {
    entries.iter().filter(|id| view.track_visible(id.as_str())).cloned().collect()
}

pub(crate) fn visible_tracks<'a>(view: &'a MusicView, entries: &[String]) -> Vec<&'a MusicTrack> {
    entries.iter().filter_map(|id| view.track_by_id(id.as_str())).collect()
}

/// Whether a now playing entry still runs at `now_ms`: it expires one
/// track duration plus a minute after its start.
pub(super) fn now_playing_live(entry: &NowPlayingEntry, duration_secs: Option<u32>, now_ms: i64) -> bool {
    let after_ms = i64::from(duration_secs.unwrap_or(0)).saturating_add(60).saturating_mul(1000);
    now_ms < entry.started_ms.saturating_add(after_ms)
}

/// The expiry of a now playing entry started at `started_ms`: one
/// track duration (when known) plus the grace minute, the same span
/// `now_playing_live` checks.
fn now_playing_expiry(started_ms: i64, duration_secs: Option<u32>) -> i64 {
    let after_ms = i64::from(duration_secs.unwrap_or(0)).saturating_add(60).saturating_mul(1000);
    started_ms.saturating_add(after_ms)
}

/// The public playlist wires of every other configured owner.
/// Loaded owners project under their lock without cloning
/// their state; unloaded owners read the shared disk listing,
/// whose handles clone cheaply. An owner loaded since the
/// listing scan projects fresh instead of serving its stale
/// disk copy, and an owner whose account left the config drops
/// out at use time.
async fn other_public_playlists(state: &AppState, view: &MusicView, name: &str) -> Vec<PlaylistWire> {
    let store = &state.subsonic_users;
    let mut result = Vec::new();
    let mut handled: HashSet<String> = HashSet::new();
    handled.insert(name.to_string());
    for owner in store.usernames() {
        if handled.contains(&owner) {
            continue;
        }
        let Some(key) = store.key_for_username(&owner) else { continue };
        if !store.is_loaded(&key) {
            continue;
        }
        handled.insert(owner.clone());
        if let Ok(wires) = store
            .read(&key, |data| {
                data.playlists
                    .iter()
                    .filter(|playlist| playlist.public)
                    .map(|playlist| playlist_wire(view, playlist, &owner))
                    .collect::<Vec<_>>()
            })
            .await
        {
            result.extend(wires);
        }
    }
    for listing in store.disk_snapshots_cached().await {
        if handled.contains(&listing.username) {
            continue;
        }
        let Some(key) = store.key_for_username(&listing.username) else { continue };
        handled.insert(listing.username.clone());
        if store.is_loaded(&key) {
            if let Ok(wires) = store
                .read(&key, |data| {
                    data.playlists
                        .iter()
                        .filter(|playlist| playlist.public)
                        .map(|playlist| playlist_wire(view, playlist, &listing.username))
                        .collect::<Vec<_>>()
                })
                .await
            {
                result.extend(wires);
            }
            continue;
        }
        // An unloaded owner contributes its public headers; each
        // wire reads that one playlist's entries from disk.
        for header in &listing.playlists {
            if header.public {
                // The header passes at listing time; the disk
                // read rechecks owner and visibility, so a
                // playlist that turned private meanwhile never
                // lists under another owner.
                if let Some(playlist) = store.public_playlist_of(&listing.username, &header.id).await {
                    result.push(playlist_wire(view, &playlist, &listing.username));
                }
            }
        }
    }
    result
}

pub(crate) async fn playlist_owner(state: &AppState, playlist_id: &str) -> Option<(String, PlaylistData)> {
    if let Some(found) = state.subsonic_users.find_playlist_owner(playlist_id) {
        return Some(found);
    }
    // The disk fallback only serves owners whose state is not loaded.
    // A loaded owner without the playlist is authoritative: its disk
    // copy can lag the in-memory state.
    let Some((owner, playlist)) = state.subsonic_users.disk_playlist(playlist_id).await else {
        // The disk read declines when the owner loads meanwhile.
        return state.subsonic_users.find_playlist_owner(playlist_id);
    };
    let key = state.subsonic_users.key_for_username(&owner)?;
    if state.subsonic_users.is_loaded(&key) {
        return None;
    }
    Some((owner, playlist))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistWire {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    comment: Option<String>,
    owner: String,
    public: bool,
    song_count: u64,
    duration: u64,
    created: Option<String>,
    changed: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistWithSongsWire {
    #[serde(flatten)]
    playlist: PlaylistWire,
    #[serde(rename = "entry", skip_serializing_if = "Vec::is_empty")]
    entries: Vec<Child>,
}

fn playlist_wire(view: &MusicView, playlist: &PlaylistData, owner: &str) -> PlaylistWire {
    let tracks = visible_tracks(view, &playlist.entries);
    PlaylistWire {
        id: playlist.id.clone(),
        name: playlist.name.clone(),
        comment: playlist.comment.clone(),
        owner: owner.to_string(),
        public: playlist.public,
        song_count: u64::try_from(tracks.len()).unwrap_or(u64::MAX),
        duration: tracks.iter().map(|track| u64::from(track.duration_secs.unwrap_or(0))).sum(),
        created: iso_ms(playlist.created_ms),
        changed: iso_ms(playlist.changed_ms),
    }
}

/// Annotations of the visible tracks of one playlist, in entry
/// order. Only the returned tracks get an annotation.
fn playlist_annotations(view: &MusicView, playlist: &PlaylistData, data: &UserStateData) -> Vec<Annotations> {
    visible_tracks(view, &playlist.entries).iter().map(|track| track_annotations(data, track)).collect()
}

fn playlist_with_songs(
    view: &MusicView,
    playlist: &PlaylistData,
    owner: &str,
    ann: &[Annotations],
) -> PlaylistWithSongsWire {
    PlaylistWithSongsWire {
        playlist: playlist_wire(view, playlist, owner),
        entries: visible_tracks(view, &playlist.entries)
            .iter()
            .zip(ann.iter())
            .map(|(track, ann)| track_child_view(view, track, Some(ann)))
            .collect(),
    }
}

#[derive(Serialize)]
struct PlaylistsPayload {
    playlists: PlaylistsBody,
}

#[derive(Serialize)]
struct PlaylistsBody {
    #[serde(rename = "playlist", skip_serializing_if = "Vec::is_empty")]
    playlists: Vec<PlaylistWire>,
}

#[derive(Serialize)]
struct PlaylistPayload {
    playlist: PlaylistWithSongsWire,
}

fn song_ids_exist(req: &SubsonicRequest, ids: &[String]) -> SubsonicResult<()> {
    for id in ids {
        if !req.view.track_visible(id.as_str()) {
            return Err(SubsonicError::not_found());
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct InternetRadioStationsPayload {
    #[serde(rename = "internetRadioStations")]
    stations: InternetRadioStations,
}

#[derive(Serialize)]
struct InternetRadioStations {
    #[serde(rename = "internetRadioStation")]
    stations: Vec<InternetRadioStation>,
}

#[derive(Serialize)]
struct InternetRadioStation {
    id: String,
    name: String,
    #[serde(rename = "streamUrl")]
    stream_url: String,
    #[serde(rename = "homePageUrl")]
    home_page_url: String,
}

fn url_encode_part(value: &str) -> String { url::form_urlencoded::byte_serialize(value.as_bytes()).collect() }

/// Signed `/rest/stream` URL of one station. The music secret signs
/// the token, so the URL never carries the IPTV password.
fn rest_stream_url(origin: &str, username: &str, secret: &str, station_id: &str) -> String {
    let salt = format!("{:016x}", fastrand::u64(..));
    let token = super::auth::token_hex(secret, &salt);
    format!(
        "{origin}/rest/stream?id={}&u={}&t={token}&s={salt}&v=1.16.1&c=tuliprox",
        url_encode_part(station_id),
        url_encode_part(username),
    )
}

/// Stations visible in the user target, each with the user live
/// stream URL of its playlist item. Create, update, and delete stay
/// unimplemented: stations come from the configuration.
pub async fn get_internet_radio_stations(req: SubsonicRequest) -> SubsonicResult<Value> {
    let user = req.user.clone().ok_or_else(SubsonicError::not_authorized)?;
    let visible = crate::api::model::visible_radio_stations(&req.state.app_config, &user.target).await;
    // The Xtream and M3U stream routes mount at the server root, so
    // the origin carries no web UI path. The station origin
    // prefers the configured server entry, then the request
    // headers, then the bind address.
    let origin =
        crate::api::endpoints::music::scrobbling::station_public_origin(&req.state, &user.username, &req.headers);
    // With a music-only password every station streams through the
    // signed Subsonic route: a direct IPTV URL would hand the
    // cleartext IPTV password to a music-only caller.
    let music_secret = user.credentials.subsonic_password.clone();
    let mut stations = Vec::with_capacity(visible.len());
    for station in &visible {
        let stream_url = if let Some(secret) = music_secret.as_deref() {
            rest_stream_url(&origin, &user.username, secret, &station.id)
        } else {
            match (station.xtream_item.as_ref(), station.m3u_item.as_ref()) {
                (Some(item), _) => {
                    let use_prefix =
                        req.state.app_config.get_input_by_name(&item.input_name).is_none_or(|input| {
                            input.has_flag(crate::model::ConfigInputFlags::XtreamLiveStreamUsePrefix)
                        });
                    let user_enc = shared::utils::percent_encode_unreserved(&user.username);
                    let pass_enc = shared::utils::percent_encode_unreserved(&user.credentials.password);
                    crate::processing::parser::xtream::get_xtream_url(
                        shared::model::XtreamCluster::Live,
                        &origin,
                        &user_enc,
                        &pass_enc,
                        station.virtual_id,
                        None,
                        use_prefix,
                        false,
                    )
                }
                (None, Some(_)) => {
                    let include_type = user.target.get_m3u_output().is_some_and(|output| output.include_type_in_url);
                    let m3u_path = tuliprox_repository::storage_const::M3U_STREAM_PATH;
                    let user_enc = shared::utils::percent_encode_unreserved(&user.username);
                    let pass_enc = shared::utils::percent_encode_unreserved(&user.credentials.password);
                    if include_type {
                        format!("{origin}/{m3u_path}/live/{user_enc}/{pass_enc}/{}", station.virtual_id)
                    } else {
                        format!("{origin}/{m3u_path}/{user_enc}/{pass_enc}/{}", station.virtual_id)
                    }
                }
                (None, None) => rest_stream_url(&origin, &user.username, &user.credentials.password, &station.id),
            }
        };
        stations.push(InternetRadioStation {
            id: station.id.clone(),
            name: station.name.clone(),
            stream_url,
            home_page_url: String::new(),
        });
    }
    payload(InternetRadioStationsPayload { stations: InternetRadioStations { stations } })
}

pub async fn get_playlists(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    if let Some(other) = req.params.get("username") {
        if !other.eq_ignore_ascii_case(&name) {
            return Err(SubsonicError::not_authorized());
        }
    }
    // The own state loads epoch-checked first, so a state read
    // error fails this call instead of silently dropping the own
    // playlists. Other owners contribute public playlists only.
    let mut playlists: Vec<PlaylistWire> = own_read(&req, |data| {
        data.playlists.iter().map(|playlist| playlist_wire(&req.view, playlist, &name)).collect()
    })
    .await?;
    playlists.extend(other_public_playlists(&req.state, &req.view, &name).await);
    // The listing await can outlive the account: when the
    // incarnation changed meanwhile, the copied own playlists
    // belong to a deleted account and the call answers not
    // authorized instead of serving them. The recheck reads no
    // state out, so it clones nothing.
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    match req.state.subsonic_users.read_if_epoch(&key, epoch, |_| ()).await {
        Ok(Some(())) => {}
        Ok(None) => return Err(SubsonicError::not_authorized()),
        Err(err) => return Err(store_error(err)),
    }
    payload(PlaylistsPayload { playlists: PlaylistsBody { playlists } })
}

pub async fn get_playlist(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let id = required_param(&req, "id")?;
    let own = own_read(&req, |data| {
        data.playlists
            .iter()
            .find(|playlist| playlist.id == id)
            .map(|playlist| (playlist.clone(), playlist_annotations(&req.view, playlist, data)))
    })
    .await?;
    if let Some((playlist, ann)) = own {
        return payload(PlaylistPayload { playlist: playlist_with_songs(&req.view, &playlist, &name, &ann) });
    }
    if let Some((owner, playlist)) = playlist_owner(&req.state, id).await {
        if playlist.public {
            let ann = own_read(&req, |data| playlist_annotations(&req.view, &playlist, data)).await?;
            return payload(PlaylistPayload { playlist: playlist_with_songs(&req.view, &playlist, &owner, &ann) });
        }
    }
    Err(SubsonicError::not_found())
}

pub async fn create_playlist(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    let song_ids: Vec<String> = req.params.get_all("songId").iter().copied().map(ToString::to_string).collect();
    ensure_playlist_entries(song_ids.len()).map_err(store_error)?;
    song_ids_exist(&req, &song_ids)?;
    let now = now_ms();
    if let Some(playlist_id) = req.params.get("playlistId").filter(|id| !id.is_empty()) {
        let playlist_id = playlist_id.to_string();
        let rename = req.params.get("name").filter(|value| !value.is_empty()).map(str::to_string);
        if let Some(rename) = &rename {
            ensure_name_len(rename).map_err(store_error)?;
        }
        let replaced = req
            .state
            .subsonic_users
            .update_if_epoch(&key, epoch, |data| {
                let playlist = data
                    .playlists
                    .iter_mut()
                    .find(|playlist| playlist.id == playlist_id)
                    .ok_or(UserStateError::NotFound)?;
                if let Some(rename) = &rename {
                    playlist.name.clone_from(rename);
                }
                playlist.entries.clone_from(&song_ids);
                playlist.changed_ms = now;
                playlist.bump_revision();
                let playlist = playlist.clone();
                data.touch_playlist(&playlist_id);
                // The answer wire comes from inside the commit, so
                // no second read can miss or cross incarnations.
                let ann = playlist_annotations(&req.view, &playlist, data);
                Ok(playlist_with_songs(&req.view, &playlist, &name, &ann))
            })
            .await;
        let playlist = match replaced {
            Ok(wire) => wire,
            Err(UserStateError::NotFound) => {
                if playlist_owner(&req.state, &playlist_id).await.is_some() {
                    return Err(SubsonicError::not_authorized());
                }
                return Err(SubsonicError::not_found());
            }
            Err(err) => return Err(store_error(err)),
        };
        return payload(PlaylistPayload { playlist });
    }
    let playlist_name = req
        .params
        .get("name")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SubsonicError::missing_parameter("name"))?;
    ensure_name_len(playlist_name).map_err(store_error)?;
    let playlist = PlaylistData {
        id: format!("pl-{}", uuid::Uuid::new_v4()),
        name: playlist_name.to_string(),
        comment: None,
        public: false,
        created_ms: now,
        changed_ms: now,
        entries: song_ids,
        source_url: None,
        order: 0,
        revision: 1,
    };
    let created = req
        .state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            ensure_playlist_room(data.playlists.len())?;
            ensure_playlist_entries(playlist.entries.len())?;
            let mut created = playlist.clone();
            created.order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            data.upsert_playlist(created.clone());
            // The answer wire comes from inside the commit, so
            // no second read can miss or cross incarnations.
            let ann = playlist_annotations(&req.view, &created, data);
            Ok(playlist_with_songs(&req.view, &created, &name, &ann))
        })
        .await
        .map_err(store_error)?;
    payload(PlaylistPayload { playlist: created })
}

fn parse_bool(value: &str, name: &str) -> SubsonicResult<bool> {
    if value.eq_ignore_ascii_case("true") {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false") {
        Ok(false)
    } else {
        Err(SubsonicError::generic(format!("invalid parameter '{name}': expected boolean, got '{value}'")))
    }
}

pub async fn update_playlist(req: SubsonicRequest) -> SubsonicResult<Value> {
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    let playlist_id = required_param(&req, "playlistId")?.to_string();
    let rename = req.params.get("name").filter(|value| !value.is_empty()).map(str::to_string);
    if let Some(rename) = &rename {
        ensure_name_len(rename).map_err(store_error)?;
    }
    let comment = req.params.get("comment").map(str::to_string);
    if let Some(comment) = &comment {
        ensure_comment_len(comment).map_err(store_error)?;
    }
    let public = match req.params.get("public") {
        Some(value) => Some(parse_bool(value, "public")?),
        None => None,
    };
    let adds: Vec<String> = req.params.get_all("songIdToAdd").iter().copied().map(ToString::to_string).collect();
    song_ids_exist(&req, &adds)?;
    let mut removals: Vec<usize> = Vec::new();
    for raw in req.params.get_all("songIndexToRemove") {
        let index: usize = raw.parse().map_err(|_| {
            SubsonicError::generic(format!("invalid parameter 'songIndexToRemove': expected integer, got '{raw}'"))
        })?;
        removals.push(index);
    }
    removals.sort_unstable_by(|a, b| b.cmp(a));
    removals.dedup();
    let view = std::sync::Arc::clone(&req.view);
    let now = now_ms();
    let result = req
        .state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            let playlist = data
                .playlists
                .iter_mut()
                .find(|playlist| playlist.id == playlist_id)
                .ok_or(UserStateError::NotFound)?;
            // Indices address the entries the viewer sees; hidden
            // tracks stay stored and keep their stored slots.
            let visible_positions: Vec<usize> = playlist
                .entries
                .iter()
                .enumerate()
                .filter(|(_, id)| view.track_visible(id.as_str()))
                .map(|(position, _)| position)
                .collect();
            let stored_removals: HashSet<usize> =
                removals.iter().filter_map(|visible| visible_positions.get(*visible).copied()).collect();
            ensure_playlist_entries(playlist.entries.len() - stored_removals.len() + adds.len())?;
            // One retain pass keeps hidden entries in place,
            // where removing each position in turn would shift
            // the tail per removal. The taken vec moves its
            // strings instead of cloning them.
            let mut kept = std::mem::take(&mut playlist.entries);
            let mut position = 0_usize;
            kept.retain(|_| {
                let keep = !stored_removals.contains(&position);
                position += 1;
                keep
            });
            playlist.entries = kept;
            if let Some(rename) = &rename {
                playlist.name.clone_from(rename);
            }
            if let Some(comment) = &comment {
                playlist.comment = if comment.is_empty() { None } else { Some(comment.clone()) };
            }
            if let Some(public) = public {
                playlist.public = public;
            }
            playlist.entries.extend(adds.iter().cloned());
            playlist.changed_ms = now;
            playlist.bump_revision();
            data.touch_playlist(&playlist_id);
            Ok(())
        })
        .await;
    match result {
        Ok(()) => Ok(empty_value()),
        Err(UserStateError::NotFound) => {
            if playlist_owner(&req.state, &playlist_id).await.is_some() {
                Err(SubsonicError::not_authorized())
            } else {
                Err(SubsonicError::not_found())
            }
        }
        Err(err) => Err(store_error(err)),
    }
}

pub async fn delete_playlist(req: SubsonicRequest) -> SubsonicResult<Value> {
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    let id = required_param(&req, "id")?.to_string();
    let removed = req
        .state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| Ok(data.remove_playlist(&id)))
        .await
        .map_err(store_error)?;
    if removed {
        return Ok(empty_value());
    }
    if playlist_owner(&req.state, &id).await.is_some() {
        Err(SubsonicError::not_authorized())
    } else {
        Err(SubsonicError::not_found())
    }
}

fn star_ids(req: &SubsonicRequest) -> Vec<String> {
    let mut ids: Vec<String> = req.params.get_all("id").iter().copied().map(ToString::to_string).collect();
    ids.extend(req.params.get_all("albumId").iter().copied().map(ToString::to_string));
    ids.extend(req.params.get_all("artistId").iter().copied().map(ToString::to_string));
    ids
}

/// Starred lists only ever show tracks, albums and artists, so a
/// directory id can never be starred. Ratings keep the directory
/// case, because directory answers carry them.
async fn set_star(req: &SubsonicRequest, star: bool) -> SubsonicResult<Value> {
    let ids = star_ids(req);
    if ids.is_empty() {
        return Err(SubsonicError::missing_parameter("id"));
    }
    // One unknown or invisible id rejects the whole call before
    // anything changes.
    if star && ids.iter().any(|id| !req.entity_visible(id.as_str())) {
        return Err(SubsonicError::not_found());
    }
    let known: Vec<String> = ids.into_iter().filter(|id| req.entity_visible(id.as_str())).collect();
    let epoch = auth_epoch(req)?;
    let key = auth_key(req)?;
    let now = now_ms();
    req.state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            if star {
                // The room check runs before any insert, so a call
                // past the limit leaves the stars unchanged.
                let mut count = data.starred.len();
                let mut fresh: HashSet<&str> = HashSet::new();
                for id in &known {
                    if !data.starred.contains_key(id.as_str()) && fresh.insert(id.as_str()) {
                        ensure_starred_room(count)?;
                        count += 1;
                    }
                }
                for id in &known {
                    data.set_starred(id.clone(), now);
                }
            } else {
                for id in &known {
                    data.remove_starred(id);
                }
            }
            Ok(())
        })
        .await
        .map_err(store_error)?;
    Ok(empty_value())
}

pub async fn star(req: SubsonicRequest) -> SubsonicResult<Value> { set_star(&req, true).await }

pub async fn unstar(req: SubsonicRequest) -> SubsonicResult<Value> {
    // Unknown and invisible ids stay unstarred without an error,
    // like the reference; invisible ids keep their stored star, so
    // hiding a track never deletes it.
    set_star(&req, false).await
}

fn starred_sorted(data: &UserStateData) -> Vec<(String, i64)> {
    let mut starred: Vec<(String, i64)> = data.starred.iter().map(|(id, ms)| (id.clone(), *ms)).collect();
    starred.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    starred
}

fn folder_matches(folder: Option<u32>, wanted: Option<u32>) -> bool { wanted.is_none_or(|id| folder == Some(id)) }

/// Artist indices credited by a visible track in the wanted
/// folder, built once per request so a starred list scans the
/// visible tracks once instead of once per starred artist.
pub(super) fn credited_artist_indices_in_folder(view: &MusicView, index: &MusicIndex, wanted: u32) -> HashSet<usize> {
    let mut credited = HashSet::new();
    for idx in view.visible_track_indices() {
        let track = &index.tracks()[*idx];
        if track.music_folder_id == Some(wanted) {
            credited.extend(track.artist_ids.iter().copied());
            credited.extend(track.album_artist_ids.iter().copied());
        }
    }
    credited
}

/// Whether a starred artist belongs to the wanted folder: it owns
/// a visible album in the folder, or a visible track in the folder
/// credits it. Track-only artists own no album, so their track
/// credits decide, like in search.
fn starred_artist_in_folder(
    req: &SubsonicRequest,
    artist: &MusicArtist,
    wanted: u32,
    credited_in_folder: &HashSet<usize>,
) -> bool {
    let own_album = artist.album_ids.iter().filter_map(|album_id| req.view.album_by_index(*album_id)).any(|album| {
        album.in_music_folder(wanted)
            || album.track_ids.iter().any(|track_id| {
                req.index.tracks().get(*track_id).is_some_and(|track| track.music_folder_id == Some(wanted))
            })
    });
    own_album || req.view.artist_position(artist.id.as_ref()).is_some_and(|pos| credited_in_folder.contains(&pos))
}

#[derive(Serialize)]
struct StarredPayload {
    starred: StarredBody,
}

#[derive(Serialize)]
struct StarredBody {
    #[serde(rename = "artist", skip_serializing_if = "Vec::is_empty")]
    artists: Vec<Artist>,
    #[serde(rename = "album", skip_serializing_if = "Vec::is_empty")]
    albums: Vec<Child>,
    #[serde(rename = "song", skip_serializing_if = "Vec::is_empty")]
    songs: Vec<Child>,
}

pub async fn get_starred(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folder_id = folder_filter(&req)?;
    let credited_in_folder: HashSet<usize> =
        folder_id.map_or_else(HashSet::new, |wanted| credited_artist_indices_in_folder(&req.view, &req.index, wanted));
    let mut body = own_read(&req, |data| {
        let mut artists = Vec::new();
        let mut albums = Vec::new();
        let mut songs = Vec::new();
        for (id, _) in starred_sorted(data) {
            if let Some(track) = req.view.track_by_id(&id) {
                if folder_matches(track.music_folder_id, folder_id) {
                    songs.push(track_child_view_untagged(&req.view, track, Some(&track_annotations(data, track))));
                }
            } else if let Some(album) = req.view.album_by_id(&id) {
                if folder_id.is_none_or(|wanted| album.in_music_folder(wanted)) {
                    albums.push(album_child(&req.index, album, Some(&album_annotations(data, &req.index, album))));
                }
            } else if let Some(artist) = req.view.artist_by_id(&id) {
                let in_folder =
                    folder_id.is_none_or(|wanted| starred_artist_in_folder(&req, artist, wanted, &credited_in_folder));
                if in_folder {
                    artists.push(artist_entry(artist, Some(&artist_annotations(data, artist))));
                }
            }
        }
        StarredBody { artists, albums, songs }
    })
    .await?;
    add_track_tags(req.view.index(), &mut body.songs).await;
    payload(StarredPayload { starred: body })
}

#[derive(Serialize)]
struct Starred2Payload {
    starred2: Starred2Body,
}

#[derive(Serialize)]
struct Starred2Body {
    #[serde(rename = "artist", skip_serializing_if = "Vec::is_empty")]
    artists: Vec<ArtistId3>,
    #[serde(rename = "album", skip_serializing_if = "Vec::is_empty")]
    albums: Vec<AlbumId3>,
    #[serde(rename = "song", skip_serializing_if = "Vec::is_empty")]
    songs: Vec<Child>,
}

pub async fn get_starred2(req: SubsonicRequest) -> SubsonicResult<Value> {
    let folder_id = folder_filter(&req)?;
    let credited_in_folder: HashSet<usize> =
        folder_id.map_or_else(HashSet::new, |wanted| credited_artist_indices_in_folder(&req.view, &req.index, wanted));
    let mut body = own_read(&req, |data| {
        let mut artists = Vec::new();
        let mut albums = Vec::new();
        let mut songs = Vec::new();
        for (id, _) in starred_sorted(data) {
            if let Some(track) = req.view.track_by_id(&id) {
                if folder_matches(track.music_folder_id, folder_id) {
                    songs.push(track_child_view_untagged(&req.view, track, Some(&track_annotations(data, track))));
                }
            } else if let Some(album) = req.view.album_by_id(&id) {
                if folder_id.is_none_or(|wanted| album.in_music_folder(wanted)) {
                    albums.push(album_id3(&req.index, album, Some(&album_annotations(data, &req.index, album))));
                }
            } else if let Some(artist) = req.view.artist_by_id(&id) {
                let in_folder =
                    folder_id.is_none_or(|wanted| starred_artist_in_folder(&req, artist, wanted, &credited_in_folder));
                if in_folder {
                    artists.push(artist_id3(artist, Some(&artist_annotations(data, artist))));
                }
            }
        }
        Starred2Body { artists, albums, songs }
    })
    .await?;
    add_track_tags(req.view.index(), &mut body.songs).await;
    payload(Starred2Payload { starred2: body })
}

pub async fn set_rating(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?.to_string();
    let raw = required_param(&req, "rating")?;
    // The parameter is present here (required_param above); a value
    // that does not parse or is out of range is a generic error.
    // Only a missing rating answers with error 10.
    let rating: i64 = raw
        .parse()
        .map_err(|_| SubsonicError::generic("invalid parameter 'rating': expected integer between 0 and 5"))?;
    if !(0..=5).contains(&rating) {
        return Err(SubsonicError::generic("invalid parameter 'rating': expected integer between 0 and 5"));
    }
    // The playlist check runs inside the commit, so a delete that
    // lands before the commit cannot leave an orphaned rating.
    let is_catalog_entity = req.entity_visible(&id) || req.view.dir_visible(&id);
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    req.state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            if !is_catalog_entity && !data.playlists.iter().any(|playlist| playlist.id == id) {
                return Err(UserStateError::NotFound);
            }
            if rating == 0 {
                data.remove_rating(&id);
            } else {
                if !data.ratings.contains_key(&id) {
                    ensure_rating_room(data.ratings.len())?;
                }
                data.set_rating(id.clone(), rating);
            }
            Ok(())
        })
        .await
        .map_err(store_error)?;
    Ok(empty_value())
}

fn parse_scrobble_time(raw: &str) -> SubsonicResult<i64> {
    raw.parse::<i64>()
        .map_err(|_| SubsonicError::generic(format!("invalid parameter 'time': expected integer, got '{raw}'")))
}

/// Fails when counting the known plays would pass the play stats
/// limit with a track never counted before. Runs before any count,
/// so a rejected batch leaves the stats unchanged.
fn ensure_play_room_for_batch(data: &UserStateData, known: &[(String, i64)]) -> Result<(), UserStateError> {
    let mut count = data.plays.len();
    let mut fresh: HashSet<&str> = HashSet::new();
    for (id, _) in known {
        if !data.plays.contains_key(id.as_str()) && fresh.insert(id.as_str()) {
            ensure_play_room(count)?;
            count += 1;
        }
    }
    Ok(())
}

/// The visible submitted plays with their times, in submission
/// order. A missing per-id time takes `now`.
fn visible_plays(view: &MusicView, ids: &[String], times: &[i64], now: i64) -> Vec<(String, i64)> {
    let mut known = Vec::new();
    for (index, id) in ids.iter().enumerate() {
        if view.track_visible(id.as_str()) {
            known.push((id.clone(), if times.is_empty() { now } else { times[index] }));
        }
    }
    known
}

pub async fn scrobble(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let auth_epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    let ids: Vec<String> = req.params.get_all("id").iter().copied().map(ToString::to_string).collect();
    if ids.is_empty() {
        return Err(SubsonicError::missing_parameter("id"));
    }
    ensure_scrobble_batch(ids.len()).map_err(store_error)?;
    let times: Vec<i64> =
        req.params.get_all("time").iter().map(|raw| parse_scrobble_time(raw)).collect::<SubsonicResult<Vec<_>>>()?;
    if !times.is_empty() && times.len() != ids.len() {
        return Err(SubsonicError::generic(format!(
            "Wrong number of timestamps: {}, should be {}",
            times.len(),
            ids.len()
        )));
    }
    let submission = match req.params.get("submission") {
        None => true,
        Some(value) if value.eq_ignore_ascii_case("true") => true,
        Some(value) if value.eq_ignore_ascii_case("false") => false,
        Some(value) => {
            return Err(SubsonicError::generic(format!(
                "invalid parameter 'submission': expected boolean, got '{value}'"
            )))
        }
    };
    // One unknown or invisible id rejects the whole call before
    // anything counts, in both submission modes.
    if ids.iter().any(|id| !req.view.track_visible(id.as_str())) {
        return Err(SubsonicError::not_found());
    }
    let client = req.params.get("c").unwrap_or_default().to_string();
    let now = now_ms();
    let played_at = |index: usize| if times.is_empty() { now } else { times[index] };
    if submission {
        let known = visible_plays(&req.view, &ids, &times, now);
        // The Web adapter passes its playback id along so the
        // recorded play carries it and a retry can dedup on the
        // history. The trusted adapter flag decides the stored
        // source: a REST supplied id lands under the REST source
        // and never satisfies the Web receipt lookup.
        let playback_id = crate::api::model::web_playback_id(req.params.get("playback_id"));
        let from_web = req.web_adapter;
        // The commit runs only for the incarnation that authenticated.
        req.state
            .subsonic_users
            .update_if_epoch(&key, auth_epoch, |data| {
                ensure_play_room_for_batch(data, &known)?;
                for (id, at) in &known {
                    data.record_play(id, *at);
                }
                match &playback_id {
                    Some(playback_id) => data.record_recent_plays(&known, playback_id, from_web),
                    None => data.record_recent_plays(&known, "", false),
                }
                Ok(())
            })
            .await
            .map_err(store_error)?;
        // A submission counts the play and forwards the scrobble; it
        // does not set now playing. Only the submission=false branch
        // below updates the now playing list.
        for (id, at) in &known {
            req.state.subsonic_users.fire_scrobble(&ScrobbleEvent {
                key: key.clone(),
                username: name.clone(),
                track_id: id.clone(),
                played_at_ms: *at,
                submission: true,
                epoch: auth_epoch,
            });
        }
    } else if let Some(first) = ids.first() {
        if let Some(track) = req.view.track_by_id(first.as_str()) {
            // The local row lands first, in report order: two
            // reports racing here must not let the later one's
            // slower connection load reorder them. The connection
            // load then runs before the provider forward, because
            // after a restart the connections are not in memory
            // yet and the synchronous scrobble admission would
            // drop this report whole.
            // The authenticated incarnation travels with the update;
            // insertion drops it when the user was retired meanwhile.
            let expires_at_ms = now_playing_expiry(now, track.duration_secs);
            let report_seq = req.state.subsonic_users.set_now_playing(NowPlayingEntry {
                key: key.clone(),
                username: name.clone(),
                track_id: first.clone(),
                client: client.clone(),
                from_web: req.web_adapter,
                player_id: 0,
                started_ms: now,
                expires_at_ms,
                epoch: auth_epoch,
                report_seq: 0,
            });
            let _ = req.state.subsonic_users.scrobble_connections_loaded(&key, auth_epoch).await;
            // A newer report of this client may have replaced the
            // row while the connections loaded; only the current
            // row enqueues here, so the providers keep the report
            // order the local list shows. The worker does not
            // check the row again before sending. A report the store
            // dropped at insert carries no sequence and keeps its
            // captured epoch on the event, so the hook drops it
            // by epoch instead.
            if report_seq != 0
                && !req.state.subsonic_users.now_playing_is_current(&key, req.web_adapter, &client, report_seq)
            {
                return Ok(empty_value());
            }
            req.state.subsonic_users.fire_scrobble(&ScrobbleEvent {
                key: key.clone(),
                username: name.clone(),
                track_id: first.clone(),
                played_at_ms: played_at(0),
                submission: false,
                epoch: auth_epoch,
            });
        }
    }
    Ok(empty_value())
}

#[derive(Serialize)]
struct NowPlayingPayload {
    #[serde(rename = "nowPlaying")]
    now_playing: NowPlayingBody,
}

#[derive(Serialize)]
struct NowPlayingBody {
    #[serde(rename = "entry", skip_serializing_if = "Vec::is_empty")]
    entries: Vec<NowPlayingWire>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NowPlayingWire {
    #[serde(flatten)]
    child: Child,
    username: String,
    minutes_ago: i64,
    player_id: i64,
    player_name: String,
}

pub async fn get_now_playing(req: SubsonicRequest) -> SubsonicResult<Value> {
    // Annotations are the requesting user own state, never the
    // playing user state. Entries still show only for the current
    // incarnation of the playing user.
    let now = now_ms();
    let mut live: Vec<(NowPlayingEntry, String, &MusicTrack)> = Vec::new();
    for entry in req.state.subsonic_users.now_playing_entries() {
        // Only entries of configured accounts in their captured
        // incarnation show, under the account current username.
        let Some(username) = req.state.subsonic_users.username_for_key(&entry.key) else { continue };
        if entry.epoch != req.state.subsonic_users.epoch(&entry.key) {
            continue;
        }
        let Some(track) = req.view.track_by_id(&entry.track_id) else { continue };
        if !now_playing_live(&entry, track.duration_secs, now) {
            continue;
        }
        live.push((entry, username, track));
    }
    // Annotations come from the requesting user state, never the
    // playing user state, and only for the live entries shown.
    let ann =
        own_read(&req, |data| live.iter().map(|(_, _, track)| track_annotations(data, track)).collect::<Vec<_>>())
            .await?;
    let mut entries: Vec<NowPlayingWire> = live
        .into_iter()
        .zip(ann.iter())
        .map(|((entry, username, track), ann)| NowPlayingWire {
            child: track_child_view(&req.view, track, Some(ann)),
            username,
            minutes_ago: (now - entry.started_ms).div_euclid(60_000).max(0),
            player_id: entry.player_id,
            player_name: entry.client.clone(),
        })
        .collect();
    entries.reverse();
    payload(NowPlayingPayload { now_playing: NowPlayingBody { entries } })
}

fn queue_position(req: &SubsonicRequest) -> SubsonicResult<i64> {
    match req.params.get("position") {
        None => Ok(0),
        Some(raw) => {
            let position: i64 = raw.parse().map_err(|_| {
                SubsonicError::generic(format!("invalid parameter 'position': expected integer, got '{raw}'"))
            })?;
            if position < 0 {
                return Err(SubsonicError::generic("position must not be negative".to_string()));
            }
            Ok(position)
        }
    }
}

fn queue_entries(req: &SubsonicRequest) -> Vec<String> {
    req.params.get_all("id").iter().copied().map(ToString::to_string).collect()
}

async fn save_queue(req: &SubsonicRequest, by_index: bool) -> SubsonicResult<Value> {
    let entries = queue_entries(req);
    ensure_queue_entries(entries.len()).map_err(store_error)?;
    // One unknown or invisible id rejects the whole save before
    // anything is stored; an empty save still clears the queue.
    if entries.iter().any(|id| !req.view.track_visible(id.as_str())) {
        return Err(SubsonicError::not_found());
    }
    let position_ms = queue_position(req)?;
    let client = req.params.get("c").unwrap_or_default().to_string();
    let now = now_ms();
    // The raw slot of the current entry in the submitted list.
    // The save replaces the whole queue, so the stored current
    // becomes the fresh entry id created for that slot.
    let current_raw: Option<usize> = if entries.is_empty() {
        None
    } else if by_index {
        let raw = required_param(req, "currentIndex")?;
        let current_index: usize = raw.parse().map_err(|_| {
            SubsonicError::generic(format!("invalid parameter 'currentIndex': expected integer, got '{raw}'"))
        })?;
        if current_index >= entries.len() {
            return Err(SubsonicError::generic(format!(
                "currentIndex {current_index} is out of range for {} entries",
                entries.len()
            )));
        }
        Some(current_index)
    } else {
        // The spec makes `current` optional: without it the queue
        // has no current song.
        let current = req.params.get("current").filter(|value| !value.is_empty());
        if let Some(current_id) = current {
            if !entries.iter().any(|id| id == current_id) {
                return Err(SubsonicError::generic("current song is not in the play queue".to_string()));
            }
        }
        current.and_then(|current_id| entries.iter().position(|id| id == current_id))
    };
    let epoch = auth_epoch(req)?;
    let key = auth_key(req)?;
    req.state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            let mut queue = QueueData {
                position_ms,
                changed_ms: now,
                changed_by: client.clone(),
                next_entry_id: data.play_queue.next_entry_id,
                revision: data.play_queue.revision,
                position_version: data.play_queue.position_version,
                ..Default::default()
            };
            let mut created: Vec<u64> = Vec::with_capacity(entries.len());
            for track_id in &entries {
                created.push(queue.push_entry(track_id));
            }
            queue.current_entry_id = current_raw.and_then(|index| created.get(index).copied());
            queue.bump_revision();
            queue.bump_position_version();
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .map_err(store_error)?;
    Ok(empty_value())
}

/// The queue entries visible to the viewer, with annotations of
/// the queue owner. Hidden entries stay stored.
fn queue_children(view: &MusicView, queue: &crate::api::model::QueueData, data: &UserStateData) -> Vec<Child> {
    queue
        .entries
        .iter()
        .filter_map(|entry| view.track_by_id(entry.track_id.as_str()))
        .map(|track| track_child_view_untagged(view, track, Some(&track_annotations(data, track))))
        .collect()
}

/// Index of the current entry inside the entries visible to the
/// viewer. The current entry id names its exact slot, so a song
/// queued twice keeps the second slot. Only a visible current
/// counts: with no saved current, or a current that is hidden or
/// gone, the queue has no current index (and the caller omits the
/// position too, instead of pairing it with another track).
fn visible_current_index(view: &MusicView, queue: &crate::api::model::QueueData) -> Option<usize> {
    let raw_index = queue.entries.iter().position(|entry| Some(entry.entry_id) == queue.current_entry_id)?;
    let current = &queue.entries[raw_index];
    view.track_by_id(current.track_id.as_str())?;
    Some(queue.entries[..raw_index].iter().filter(|entry| view.track_by_id(entry.track_id.as_str()).is_some()).count())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlayQueueWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    current: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<i64>,
    username: String,
    changed: Option<String>,
    changed_by: String,
    #[serde(rename = "entry", skip_serializing_if = "Vec::is_empty")]
    entries: Vec<Child>,
}

#[derive(Serialize)]
struct PlayQueuePayload {
    #[serde(rename = "playQueue")]
    play_queue: PlayQueueWire,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PlayQueueByIndexWire {
    #[serde(skip_serializing_if = "Option::is_none")]
    current_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<i64>,
    username: String,
    changed: Option<String>,
    changed_by: String,
    #[serde(rename = "entry", skip_serializing_if = "Vec::is_empty")]
    entries: Vec<Child>,
}

#[derive(Serialize)]
struct PlayQueueByIndexPayload {
    #[serde(rename = "playQueueByIndex")]
    play_queue: PlayQueueByIndexWire,
}

pub async fn save_play_queue(req: SubsonicRequest) -> SubsonicResult<Value> { save_queue(&req, false).await }

pub async fn save_play_queue_by_index(req: SubsonicRequest) -> SubsonicResult<Value> { save_queue(&req, true).await }

pub async fn get_play_queue(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let mut wire = own_read(&req, |data| {
        let queue = &data.play_queue;
        PlayQueueWire {
            current: queue
                .current_entry_id
                .and_then(|entry_id| queue.entries.iter().find(|entry| entry.entry_id == entry_id))
                .filter(|entry| req.view.track_by_id(entry.track_id.as_str()).is_some())
                .map(|entry| entry.track_id.clone()),
            // Same rule as the by-index queue: the stored offset
            // belongs to the saved current, so it shows only with a
            // visible current.
            position: visible_current_index(&req.view, queue).map(|_| queue.position_ms),
            username: name.clone(),
            changed: iso_ms(queue.changed_ms),
            changed_by: queue.changed_by.clone(),
            entries: queue_children(&req.view, queue, data),
        }
    })
    .await?;
    add_track_tags(req.view.index(), &mut wire.entries).await;
    payload(PlayQueuePayload { play_queue: wire })
}

pub async fn get_play_queue_by_index(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let mut wire = own_read(&req, |data| {
        let queue = &data.play_queue;
        let current_index = visible_current_index(&req.view, queue);
        PlayQueueByIndexWire {
            current_index,
            // The position belongs to the saved current; without a
            // visible current there is nothing to pair it with.
            position: current_index.map(|_| queue.position_ms),
            username: name.clone(),
            changed: iso_ms(queue.changed_ms),
            changed_by: queue.changed_by.clone(),
            entries: queue_children(&req.view, queue, data),
        }
    })
    .await?;
    add_track_tags(req.view.index(), &mut wire.entries).await;
    payload(PlayQueueByIndexPayload { play_queue: wire })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BookmarkWire {
    entry: Child,
    position: i64,
    username: String,
    comment: String,
    created: Option<String>,
    changed: Option<String>,
}

#[derive(Serialize)]
struct BookmarksPayload {
    bookmarks: BookmarksBody,
}

#[derive(Serialize)]
struct BookmarksBody {
    #[serde(rename = "bookmark", skip_serializing_if = "Vec::is_empty")]
    bookmarks: Vec<BookmarkWire>,
}

pub async fn get_bookmarks(req: SubsonicRequest) -> SubsonicResult<Value> {
    let name = username(&req)?;
    let mut wires = own_read(&req, |data| {
        let mut bookmarks: Vec<(&String, &BookmarkData)> = data.bookmarks.iter().collect();
        bookmarks.sort_by(|a, b| a.1.created_ms.cmp(&b.1.created_ms).then_with(|| a.0.cmp(b.0)));
        let mut wires = Vec::new();
        for (id, bookmark) in bookmarks {
            let Some(track) = req.view.track_by_id(id.as_str()) else { continue };
            let mut entry = track_child_view_untagged(&req.view, track, Some(&track_annotations(data, track)));
            entry.bookmark_position = Some(bookmark.position_ms);
            wires.push(BookmarkWire {
                entry,
                position: bookmark.position_ms,
                username: name.clone(),
                comment: bookmark.comment.clone(),
                created: iso_ms(bookmark.created_ms),
                changed: iso_ms(bookmark.changed_ms),
            });
        }
        wires
    })
    .await?;
    let entries: Vec<&mut Child> = wires.iter_mut().map(|wire| &mut wire.entry).collect();
    add_track_tags(req.view.index(), entries).await;
    payload(BookmarksPayload { bookmarks: BookmarksBody { bookmarks: wires } })
}

pub async fn create_bookmark(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?.to_string();
    let raw = required_param(&req, "position")?;
    let position_ms: i64 = raw
        .parse()
        .map_err(|_| SubsonicError::generic(format!("invalid parameter 'position': expected integer, got '{raw}'")))?;
    if position_ms < 0 {
        return Err(SubsonicError::generic("position must not be negative".to_string()));
    }
    let comment = req.params.get("comment").unwrap_or_default().to_string();
    ensure_comment_len(&comment).map_err(store_error)?;
    if !req.view.track_visible(&id) {
        return Err(SubsonicError::not_found());
    }
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    let now = now_ms();
    req.state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            if !data.bookmarks.contains_key(&id) {
                ensure_bookmark_room(data.bookmarks.len())?;
            }
            data.upsert_bookmark(id.clone(), position_ms, comment.clone(), now);
            Ok(())
        })
        .await
        .map_err(store_error)?;
    Ok(empty_value())
}

pub async fn delete_bookmark(req: SubsonicRequest) -> SubsonicResult<Value> {
    let id = required_param(&req, "id")?.to_string();
    // Unknown and invisible ids answer the same way. Only a visible
    // track loses its bookmark, so hiding never deletes one.
    if !req.view.track_visible(&id) {
        return Ok(empty_value());
    }
    let epoch = auth_epoch(&req)?;
    let key = auth_key(&req)?;
    req.state
        .subsonic_users
        .update_if_epoch(&key, epoch, |data| {
            data.remove_bookmark(&id);
            Ok(())
        })
        .await
        .map_err(store_error)?;
    Ok(empty_value())
}
