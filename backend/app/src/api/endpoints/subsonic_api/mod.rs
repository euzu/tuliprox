//! `OpenSubsonic` API under /rest.
//!
//! Every endpoint answers /rest/{name} and /rest/{name}.view, on GET and
//! on POST with a form-urlencoded body (`formPost`). Adding an endpoint is
//! one handler function plus one line in `endpoint_definitions`:
//!
//! ```ignore
//! endpoint("getLicense", AuthKind::Authenticated, async_handler(system::get_license)),
//! ```
//!
//! A handler takes a `SubsonicRequest` and returns the payload fields for
//! the envelope as a JSON value, or a `SubsonicError`. Media handlers
//! return a raw `Response` through `raw_handler` instead.

mod auth;
mod browsing;
mod lyrics;
mod media;
mod model;
mod params;
mod response;
mod system;
mod user;

use crate::{api::model::AppState, auth::Fingerprint};
use auth::{authenticate, AuthKind, SubsonicUser};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing, Router,
};
use params::SubsonicParams;
use response::SubsonicResult;
use serde_json::Value;
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};
use tuliprox_library::library::MusicIndex;

#[cfg(test)]
mod tests;

/// Everything a handler needs for one call.
pub struct SubsonicRequest {
    pub state: Arc<AppState>,
    pub params: SubsonicParams,
    pub user: Option<SubsonicUser>,
    pub index: Arc<MusicIndex>,
    pub headers: HeaderMap,
    pub fingerprint: Fingerprint,
}

/// What one handler produced: envelope payload fields, or a raw
/// response for the media endpoints.
pub enum HandlerOutcome {
    Envelope(Value),
    Raw(Response),
}

pub type SubsonicFuture = Pin<Box<dyn Future<Output = SubsonicResult<HandlerOutcome>> + Send>>;
type HandlerFn = Arc<dyn Fn(SubsonicRequest) -> SubsonicFuture + Send + Sync>;

enum EndpointKind {
    Handler(HandlerFn),
    Gone,
    NotImplemented,
}

struct EndpointDef {
    name: &'static str,
    auth: AuthKind,
    kind: EndpointKind,
}

/// Wraps one async handler as a typed endpoint function.
fn async_handler<F, Fut>(handler: F) -> HandlerFn
where
    F: Fn(SubsonicRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = SubsonicResult<Value>> + Send + 'static,
{
    Arc::new(move |req| {
        let fut = handler(req);
        Box::pin(async move { fut.await.map(HandlerOutcome::Envelope) })
    })
}

/// Wraps one raw-response handler as a typed endpoint function.
fn raw_handler<F, Fut>(handler: F) -> HandlerFn
where
    F: Fn(SubsonicRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = SubsonicResult<Response>> + Send + 'static,
{
    Arc::new(move |req| {
        let fut = handler(req);
        Box::pin(async move { fut.await.map(HandlerOutcome::Raw) })
    })
}

fn endpoint(name: &'static str, auth: AuthKind, handler: HandlerFn) -> EndpointDef {
    EndpointDef { name, auth, kind: EndpointKind::Handler(handler) }
}

/// Endpoints this server will never implement (removed from the spec).
const GONE_ENDPOINTS: &[&str] =
    &["search", "getChatMessages", "addChatMessage", "getVideos", "getVideoInfo", "getCaptions", "hls"];

/// Endpoints not implemented (yet), answered 501 like the reference servers.
const NOT_IMPLEMENTED_ENDPOINTS: &[&str] = &[
    "getPodcasts",
    "getNewestPodcasts",
    "refreshPodcasts",
    "createPodcastChannel",
    "deletePodcastChannel",
    "deletePodcastEpisode",
    "downloadPodcastEpisode",
    "getPodcastEpisode",
    "jukeboxControl",
    "getShares",
    "createShare",
    "updateShare",
    "deleteShare",
    "getInternetRadioStations",
    "createInternetRadioStation",
    "updateInternetRadioStation",
    "deleteInternetRadioStation",
    "createUser",
    "updateUser",
    "deleteUser",
    "changePassword",
    "getUsers",
    "getAvatar",
];

const MAX_FORM_BODY: usize = 1024 * 1024;

fn endpoint_definitions() -> Vec<EndpointDef> {
    let mut defs = vec![
        endpoint("ping", AuthKind::Authenticated, async_handler(system::ping)),
        endpoint("getLicense", AuthKind::Authenticated, async_handler(system::get_license)),
        endpoint("getOpenSubsonicExtensions", AuthKind::Public, async_handler(system::get_open_subsonic_extensions)),
        endpoint("tokenInfo", AuthKind::ApiKeyOnly, async_handler(system::token_info)),
        endpoint("getMusicFolders", AuthKind::Authenticated, async_handler(browsing::get_music_folders)),
        endpoint("getIndexes", AuthKind::Authenticated, async_handler(browsing::get_indexes)),
        endpoint("getMusicDirectory", AuthKind::Authenticated, async_handler(browsing::get_music_directory)),
        endpoint("getArtists", AuthKind::Authenticated, async_handler(browsing::get_artists)),
        endpoint("getArtist", AuthKind::Authenticated, async_handler(browsing::get_artist)),
        endpoint("getAlbum", AuthKind::Authenticated, async_handler(browsing::get_album)),
        endpoint("getSong", AuthKind::Authenticated, async_handler(browsing::get_song)),
        endpoint("getGenres", AuthKind::Authenticated, async_handler(browsing::get_genres)),
        endpoint("getAlbumList", AuthKind::Authenticated, async_handler(browsing::get_album_list)),
        endpoint("getAlbumList2", AuthKind::Authenticated, async_handler(browsing::get_album_list2)),
        endpoint("getRandomSongs", AuthKind::Authenticated, async_handler(browsing::get_random_songs)),
        endpoint("getSongsByGenre", AuthKind::Authenticated, async_handler(browsing::get_songs_by_genre)),
        endpoint("search2", AuthKind::Authenticated, async_handler(browsing::search2)),
        endpoint("search3", AuthKind::Authenticated, async_handler(browsing::search3)),
        endpoint("getArtistInfo", AuthKind::Authenticated, async_handler(browsing::get_artist_info)),
        endpoint("getArtistInfo2", AuthKind::Authenticated, async_handler(browsing::get_artist_info2)),
        endpoint("getAlbumInfo", AuthKind::Authenticated, async_handler(browsing::get_album_info)),
        endpoint("getAlbumInfo2", AuthKind::Authenticated, async_handler(browsing::get_album_info2)),
        endpoint("getSimilarSongs", AuthKind::Authenticated, async_handler(browsing::get_similar_songs)),
        endpoint("getSimilarSongs2", AuthKind::Authenticated, async_handler(browsing::get_similar_songs2)),
        endpoint("getTopSongs", AuthKind::Authenticated, async_handler(browsing::get_top_songs)),
        endpoint("getUser", AuthKind::Authenticated, async_handler(browsing::get_user)),
        endpoint("getScanStatus", AuthKind::Authenticated, async_handler(browsing::get_scan_status)),
        endpoint("startScan", AuthKind::Authenticated, async_handler(browsing::start_scan)),
        endpoint("getNowPlaying", AuthKind::Authenticated, async_handler(user::get_now_playing)),
        endpoint("getPlaylists", AuthKind::Authenticated, async_handler(user::get_playlists)),
        endpoint("getPlaylist", AuthKind::Authenticated, async_handler(user::get_playlist)),
        endpoint("createPlaylist", AuthKind::Authenticated, async_handler(user::create_playlist)),
        endpoint("updatePlaylist", AuthKind::Authenticated, async_handler(user::update_playlist)),
        endpoint("deletePlaylist", AuthKind::Authenticated, async_handler(user::delete_playlist)),
        endpoint("star", AuthKind::Authenticated, async_handler(user::star)),
        endpoint("unstar", AuthKind::Authenticated, async_handler(user::unstar)),
        endpoint("getStarred", AuthKind::Authenticated, async_handler(user::get_starred)),
        endpoint("getStarred2", AuthKind::Authenticated, async_handler(user::get_starred2)),
        endpoint("setRating", AuthKind::Authenticated, async_handler(user::set_rating)),
        endpoint("scrobble", AuthKind::Authenticated, async_handler(user::scrobble)),
        endpoint("getPlayQueue", AuthKind::Authenticated, async_handler(user::get_play_queue)),
        endpoint("savePlayQueue", AuthKind::Authenticated, async_handler(user::save_play_queue)),
        endpoint("getPlayQueueByIndex", AuthKind::Authenticated, async_handler(user::get_play_queue_by_index)),
        endpoint("savePlayQueueByIndex", AuthKind::Authenticated, async_handler(user::save_play_queue_by_index)),
        endpoint("getBookmarks", AuthKind::Authenticated, async_handler(user::get_bookmarks)),
        endpoint("createBookmark", AuthKind::Authenticated, async_handler(user::create_bookmark)),
        endpoint("deleteBookmark", AuthKind::Authenticated, async_handler(user::delete_bookmark)),
        endpoint("stream", AuthKind::Authenticated, raw_handler(media::stream)),
        endpoint("download", AuthKind::Authenticated, raw_handler(media::download)),
        endpoint("getCoverArt", AuthKind::Authenticated, raw_handler(media::get_cover_art)),
        endpoint("getLyrics", AuthKind::Authenticated, async_handler(lyrics::get_lyrics)),
        endpoint("getLyricsBySongId", AuthKind::Authenticated, async_handler(lyrics::get_lyrics_by_song_id)),
    ];
    for name in GONE_ENDPOINTS {
        defs.push(EndpointDef { name, auth: AuthKind::Authenticated, kind: EndpointKind::Gone });
    }
    for name in NOT_IMPLEMENTED_ENDPOINTS {
        defs.push(EndpointDef { name, auth: AuthKind::Authenticated, kind: EndpointKind::NotImplemented });
    }
    defs
}

pub fn subsonic_api_register() -> Router<Arc<AppState>> {
    let mut router = Router::new();
    for def in endpoint_definitions() {
        let def = Arc::new(def);
        for suffix in ["", ".view"] {
            let path = format!("/rest/{}{suffix}", def.name);
            let handler_def = Arc::clone(&def);
            router = router.route(
                &path,
                routing::on(
                    routing::MethodFilter::GET.or(routing::MethodFilter::POST).or(routing::MethodFilter::HEAD),
                    move |state: axum::extract::State<Arc<AppState>>, req: Request<Body>| {
                        let def = Arc::clone(&handler_def);
                        async move { dispatch(def, state.0, req).await }
                    },
                ),
            );
        }
    }
    router
}

async fn dispatch(def: Arc<EndpointDef>, state: Arc<AppState>, req: Request<Body>) -> Response {
    let config = {
        let loaded = state.app_config.config.load();
        loaded.subsonic.clone()
    };
    let Some(config) = config.filter(|config| config.enabled) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let headers = parts.headers.clone();
    let Ok(params) = read_params(&parts, body).await else {
        let query_only = SubsonicParams::from_query_and_body(parts.uri.query(), None);
        return response::respond(
            &query_only,
            Err(response::SubsonicError::from_code(response::SubsonicErrorCode::Generic)),
        );
    };
    let addr = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map_or_else(|| SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0), |info| info.0);
    let fingerprint = Fingerprint::from_headers_and_addr(&parts.headers, addr);
    let index = state.music_index.load();
    let user = match def.auth {
        AuthKind::Public => None,
        kind => match authenticate(&state, &params, &fingerprint.client_ip, &config, kind) {
            Ok(user) => Some(user),
            Err(err) => return response::respond(&params, Err(err)),
        },
    };
    match &def.kind {
        EndpointKind::Handler(handler) => {
            let request = SubsonicRequest { state, params: params.clone(), user, index, headers, fingerprint };
            let result = handler(request).await;
            let response = match result {
                Ok(HandlerOutcome::Envelope(payload)) => response::respond(&params, Ok(payload)),
                Ok(HandlerOutcome::Raw(raw)) => raw,
                Err(err) => response::respond(&params, Err(err)),
            };
            strip_body_for_head(&method, response)
        }
        EndpointKind::Gone => (StatusCode::GONE, "This endpoint will not be implemented").into_response(),
        EndpointKind::NotImplemented => {
            (StatusCode::NOT_IMPLEMENTED, "This endpoint is not implemented, but may be in future releases")
                .into_response()
        }
    }
}

async fn read_params(parts: &axum::http::request::Parts, body: Body) -> Result<SubsonicParams, ()> {
    let is_form = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("application/x-www-form-urlencoded"));
    let body_text = if is_form {
        let bytes = axum::body::to_bytes(body, MAX_FORM_BODY).await.map_err(|_| ())?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        None
    };
    Ok(SubsonicParams::from_query_and_body(parts.uri.query(), body_text.as_deref()))
}

/// Answers HEAD with the headers a GET would send and no body.
/// Dropping the replaced body also releases a stream registration.
fn strip_body_for_head(method: &Method, response: Response) -> Response {
    if *method == Method::HEAD {
        let (parts, _body) = response.into_parts();
        Response::from_parts(parts, Body::empty())
    } else {
        response
    }
}
