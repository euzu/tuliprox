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

pub(super) mod auth;
pub(super) mod browsing;
pub(super) mod lyrics;
pub(super) mod media;
pub(super) mod model;
pub(super) mod params;
mod related;
pub(super) mod response;
mod system;
pub(super) mod user;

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
use response::{SubsonicError, SubsonicResult};
use serde_json::Value;
use std::{future::Future, net::SocketAddr, pin::Pin, sync::Arc};
use tuliprox_library::library::{
    music_index::{MusicAlbum, MusicArtist, MusicDir, MusicTrack},
    MusicIndex,
};

#[cfg(test)]
mod tests;

/// Everything a handler needs for one call. Handlers read the
/// index snapshot and the view over it only, so one answer never
/// mixes two snapshots. Every entity lookup goes through the view,
/// so an id outside the user's target answers like an unknown id.
pub struct SubsonicRequest {
    pub state: Arc<AppState>,
    pub params: SubsonicParams,
    /// Set only by the trusted Web UI adapter, never from wire
    /// parameters. A handler records a supplied playback id as a
    /// Web play only under this flag, so a REST caller cannot
    /// populate the Web receipt namespace.
    pub web_adapter: bool,
    pub user: Option<SubsonicUser>,
    pub index: Arc<MusicIndex>,
    pub view: Arc<crate::api::model::MusicView>,
    pub headers: HeaderMap,
    pub fingerprint: Fingerprint,
    pub method: Method,
}

impl SubsonicRequest {
    /// The visible track of one id, or error 70 like an unknown id.
    pub fn require_visible_track(&self, id: &str) -> SubsonicResult<&MusicTrack> {
        self.view.track_by_id(id).ok_or_else(SubsonicError::not_found)
    }

    /// The visible album of one id, or error 70 like an unknown id.
    pub fn require_visible_album(&self, id: &str) -> SubsonicResult<&MusicAlbum> {
        self.view.album_by_id(id).ok_or_else(SubsonicError::not_found)
    }

    /// The visible artist of one id, or error 70 like an unknown id.
    pub fn require_visible_artist(&self, id: &str) -> SubsonicResult<&MusicArtist> {
        self.view.artist_by_id(id).ok_or_else(SubsonicError::not_found)
    }

    /// The visible directory of one id, or error 70 like an unknown id.
    pub fn require_visible_dir(&self, id: &str) -> SubsonicResult<&MusicDir> {
        self.view.dir_by_id(id).ok_or_else(SubsonicError::not_found)
    }

    /// Whether one id names a visible track, album or artist.
    pub fn entity_visible(&self, id: &str) -> bool {
        self.view.track_visible(id) || self.view.album_visible(id) || self.view.artist_visible(id)
    }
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
    /// Writing endpoints change user state, so HEAD answers 405 there.
    write: bool,
    /// Raw media endpoints answer binary bodies and skip the envelope
    /// response format validation.
    raw: bool,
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
    EndpointDef { name, auth, kind: EndpointKind::Handler(handler), write: false, raw: false }
}

fn writing_endpoint(name: &'static str, auth: AuthKind, handler: HandlerFn) -> EndpointDef {
    EndpointDef { name, auth, kind: EndpointKind::Handler(handler), write: true, raw: false }
}

fn raw_endpoint(name: &'static str, auth: AuthKind, handler: HandlerFn) -> EndpointDef {
    EndpointDef { name, auth, kind: EndpointKind::Handler(handler), write: false, raw: true }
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
        endpoint("getArtistInfo", AuthKind::Authenticated, async_handler(related::get_artist_info)),
        endpoint("getArtistInfo2", AuthKind::Authenticated, async_handler(related::get_artist_info2)),
        endpoint("getAlbumInfo", AuthKind::Authenticated, async_handler(related::get_album_info)),
        endpoint("getAlbumInfo2", AuthKind::Authenticated, async_handler(related::get_album_info)),
        endpoint("getSimilarSongs", AuthKind::Authenticated, async_handler(related::get_similar_songs)),
        endpoint("getSimilarSongs2", AuthKind::Authenticated, async_handler(related::get_similar_songs2)),
        endpoint("getTopSongs", AuthKind::Authenticated, async_handler(related::get_top_songs)),
        endpoint("getUser", AuthKind::Authenticated, async_handler(browsing::get_user)),
        endpoint("getScanStatus", AuthKind::Authenticated, async_handler(browsing::get_scan_status)),
        writing_endpoint("startScan", AuthKind::Authenticated, async_handler(browsing::start_scan)),
        endpoint("getNowPlaying", AuthKind::Authenticated, async_handler(user::get_now_playing)),
        endpoint("getPlaylists", AuthKind::Authenticated, async_handler(user::get_playlists)),
        endpoint("getInternetRadioStations", AuthKind::Authenticated, async_handler(user::get_internet_radio_stations)),
        endpoint("getPlaylist", AuthKind::Authenticated, async_handler(user::get_playlist)),
        writing_endpoint("createPlaylist", AuthKind::Authenticated, async_handler(user::create_playlist)),
        writing_endpoint("updatePlaylist", AuthKind::Authenticated, async_handler(user::update_playlist)),
        writing_endpoint("deletePlaylist", AuthKind::Authenticated, async_handler(user::delete_playlist)),
        writing_endpoint("star", AuthKind::Authenticated, async_handler(user::star)),
        writing_endpoint("unstar", AuthKind::Authenticated, async_handler(user::unstar)),
        endpoint("getStarred", AuthKind::Authenticated, async_handler(user::get_starred)),
        endpoint("getStarred2", AuthKind::Authenticated, async_handler(user::get_starred2)),
        writing_endpoint("setRating", AuthKind::Authenticated, async_handler(user::set_rating)),
        writing_endpoint("scrobble", AuthKind::Authenticated, async_handler(user::scrobble)),
        endpoint("getPlayQueue", AuthKind::Authenticated, async_handler(user::get_play_queue)),
        writing_endpoint("savePlayQueue", AuthKind::Authenticated, async_handler(user::save_play_queue)),
        endpoint("getPlayQueueByIndex", AuthKind::Authenticated, async_handler(user::get_play_queue_by_index)),
        writing_endpoint(
            "savePlayQueueByIndex",
            AuthKind::Authenticated,
            async_handler(user::save_play_queue_by_index),
        ),
        endpoint("getBookmarks", AuthKind::Authenticated, async_handler(user::get_bookmarks)),
        writing_endpoint("createBookmark", AuthKind::Authenticated, async_handler(user::create_bookmark)),
        writing_endpoint("deleteBookmark", AuthKind::Authenticated, async_handler(user::delete_bookmark)),
        raw_endpoint("stream", AuthKind::Authenticated, raw_handler(media::stream)),
        raw_endpoint("download", AuthKind::Authenticated, raw_handler(media::download)),
        raw_endpoint("getCoverArt", AuthKind::Authenticated, raw_handler(media::get_cover_art)),
        endpoint("getLyrics", AuthKind::Authenticated, async_handler(lyrics::get_lyrics)),
        endpoint("getLyricsBySongId", AuthKind::Authenticated, async_handler(lyrics::get_lyrics_by_song_id)),
    ];
    for name in GONE_ENDPOINTS {
        defs.push(EndpointDef {
            name,
            auth: AuthKind::Authenticated,
            kind: EndpointKind::Gone,
            write: false,
            raw: false,
        });
    }
    for name in NOT_IMPLEMENTED_ENDPOINTS {
        defs.push(EndpointDef {
            name,
            auth: AuthKind::Authenticated,
            kind: EndpointKind::NotImplemented,
            write: false,
            raw: false,
        });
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
    let (parts, body) = req.into_parts();
    let method = parts.method.clone();
    let headers = parts.headers.clone();
    // The snapshot loads after the body read, so a slow form upload
    // cannot stretch the window between the enabled check and auth.
    let Ok(params) = read_params(&parts, body).await else {
        let enabled = {
            let loaded = state.app_config.config.load();
            loaded.subsonic.clone().is_some_and(|config| config.enabled)
        };
        if !enabled {
            return StatusCode::NOT_FOUND.into_response();
        }
        let query_only = SubsonicParams::from_query_and_body(parts.uri.query(), None);
        return response::respond(
            &query_only,
            Err(response::SubsonicError::from_code(response::SubsonicErrorCode::Generic)),
        );
    };
    let config = {
        let loaded = state.app_config.config.load();
        loaded.subsonic.clone()
    };
    let Some(config) = config.filter(|config| config.enabled) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if method == Method::HEAD && def.write {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, "GET, POST")
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }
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
    if !def.raw {
        if let Err(err) = response::validate_response_format(&params) {
            return response::respond(&params, Err(err));
        }
    }
    match &def.kind {
        EndpointKind::Handler(handler) => {
            // The view resolves after authentication from the user's
            // target; a request without a user sees an empty catalog.
            // A concurrent build may substitute a newer paired view,
            // so the request index follows the view snapshot: one
            // answer never mixes two index snapshots.
            let view = match &user {
                Some(user) => state.music_view(&user.target.name, Arc::clone(&index)).await,
                None => state.empty_music_view(index.clone()).await,
            };
            let index = view.index_arc();
            let request = SubsonicRequest {
                state,
                params: params.clone(),
                web_adapter: false,
                user,
                index,
                view,
                headers,
                fingerprint,
                method: method.clone(),
            };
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
    let is_form = parts.headers.get(header::CONTENT_TYPE).and_then(|value| value.to_str().ok()).is_some_and(|value| {
        value
            .split(';')
            .next()
            .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded"))
    });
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
/// The replacement body carries no known length, so a handler
/// that omits the content length stays without one.
fn strip_body_for_head(method: &Method, response: Response) -> Response {
    if *method == Method::HEAD {
        let (parts, _body) = response.into_parts();
        Response::from_parts(parts, Body::from_stream(futures::stream::empty::<Result<bytes::Bytes, std::io::Error>>()))
    } else {
        response
    }
}
