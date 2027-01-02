//! Music API for the Web UI under `/api/v1/me/music/*`, plus the
//! bound-token media routes under `/api/v1/music/*`.
//!
//! The routes read the same per-target music view and the same
//! per-user music state as the Subsonic API, so a user only ever
//! sees the music of the user's own target. Lists are server-paged
//! with `offset` and `limit` (default 50, maximum 500); a limit of
//! 0 or a malformed number answers 400, a limit above 500 clamps to
//! 500. Errors answer `{ "error": "<code>" }` as JSON. Media URLs
//! carry the public subject handle `s` of the user music key plus
//! a token bound to that key and one track or cover id; the media
//! routes resolve the handle in one lookup, verify the token once,
//! recheck the user and the target visibility, then serve through
//! the Subsonic media paths.

mod access;
mod browse;
mod dto;
mod media;
mod playback;
mod playlists;
mod queue;
mod radio;
mod spotify;

use crate::api::model::AppState;
pub(crate) use access::music_available;
use axum::{
    http::{header, HeaderValue},
    response::Response,
    Router,
};
use browse::{
    admin_get_album, admin_get_albums, admin_get_artist, admin_get_artists, admin_get_genre, admin_get_genres,
    admin_get_home, admin_get_lyrics, admin_get_search, admin_get_songs, admin_get_stream_url, get_album, get_albums,
    get_artist, get_artists, get_genre, get_genres, get_home, get_lyrics, get_search, get_songs, get_stream_url,
};
pub use media::music_media_api_register;
use playback::{delete_star, post_now_playing, post_playback_refresh, post_scrobble, put_rating, put_star};
use playlists::{
    admin_get_playlist, admin_get_playlists, delete_playlist, get_playlist, get_playlists, post_playlist,
    post_playlist_ops,
};
use queue::{get_queue, post_queue_ops, put_queue_position};
use radio::{admin_get_radio, get_radio};
use spotify::post_spotify_import;
use std::sync::Arc;

/// The read-only admin music routes of one target, without the
/// nest and without the permission layer. The register functions
/// below add both.
/// Cache header of the music JSON answers: they carry bound
/// stream and cover URLs per caller and never share a cache.
async fn private_no_store(mut response: Response) -> Response {
    let headers = response.headers_mut();
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    }
    response
}

fn admin_music_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/{target_name}/home", axum::routing::get(admin_get_home))
        .route("/{target_name}/albums", axum::routing::get(admin_get_albums))
        .route("/{target_name}/albums/{id}", axum::routing::get(admin_get_album))
        .route("/{target_name}/artists", axum::routing::get(admin_get_artists))
        .route("/{target_name}/artists/{id}", axum::routing::get(admin_get_artist))
        .route("/{target_name}/songs", axum::routing::get(admin_get_songs))
        .route("/{target_name}/genres", axum::routing::get(admin_get_genres))
        .route("/{target_name}/genres/{name}", axum::routing::get(admin_get_genre))
        .route("/{target_name}/playlists", axum::routing::get(admin_get_playlists))
        .route("/{target_name}/playlists/{id}", axum::routing::get(admin_get_playlist))
        .route("/{target_name}/search", axum::routing::get(admin_get_search))
        .route("/{target_name}/lyrics/{track_id}", axum::routing::get(admin_get_lyrics))
        .route("/{target_name}/radio", axum::routing::get(admin_get_radio))
        .route("/{target_name}/tracks/{id}/stream-url", axum::routing::get(admin_get_stream_url))
        .layer(axum::middleware::map_response(private_no_store))
}

/// Registers the admin music routes under `/admin/music` without
/// an auth layer, for the setup with web authentication off.
pub fn admin_music_api_register(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router.nest("/admin/music", admin_music_api_router())
}

/// Registers the admin music routes under `/admin/music` behind
/// the playlist read permission, like the playlist explorer.
pub fn admin_music_api_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    use crate::api::auth_middleware::permission_layer;
    use shared::model::permission::Permission;
    Router::new().nest(
        "/admin/music",
        admin_music_api_router()
            .layer(permission_layer!(app_state, Permission::PlaylistRead))
            .layer(axum::middleware::map_response(private_no_store)),
    )
}

/// Registers the `/music` routes inside the `/me` player router.
pub fn me_music_api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/home", axum::routing::get(get_home))
        .route("/albums", axum::routing::get(get_albums))
        .route("/albums/{id}", axum::routing::get(get_album))
        .route("/artists", axum::routing::get(get_artists))
        .route("/artists/{id}", axum::routing::get(get_artist))
        .route("/songs", axum::routing::get(get_songs))
        .route("/genres", axum::routing::get(get_genres))
        .route("/genres/{name}", axum::routing::get(get_genre))
        .route("/playlists", axum::routing::get(get_playlists))
        .route("/playlists/{id}", axum::routing::get(get_playlist))
        .route("/search", axum::routing::get(get_search))
        .route("/lyrics/{track_id}", axum::routing::get(get_lyrics))
        .route("/radio", axum::routing::get(get_radio))
        .route("/tracks/{id}/stream-url", axum::routing::get(get_stream_url))
        .route("/star/{kind}/{id}", axum::routing::put(put_star).delete(delete_star))
        .route("/rating/{id}", axum::routing::put(put_rating))
        .route("/playlists", axum::routing::post(post_playlist))
        .route("/playlists/{id}", axum::routing::delete(delete_playlist))
        .route("/playlists/{id}/ops", axum::routing::post(post_playlist_ops))
        .route("/import/spotify", axum::routing::post(post_spotify_import))
        .route("/queue", axum::routing::get(get_queue))
        .route("/queue/position", axum::routing::put(put_queue_position))
        .route("/queue/ops", axum::routing::post(post_queue_ops))
        .route("/now-playing/{id}", axum::routing::post(post_now_playing))
        .route("/playback/refresh", axum::routing::post(post_playback_refresh))
        .route("/scrobble/{id}", axum::routing::post(post_scrobble))
        .layer(axum::middleware::map_response(private_no_store))
}

#[cfg(test)]
#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
mod tests;
