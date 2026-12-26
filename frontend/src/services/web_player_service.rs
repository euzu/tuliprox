use crate::{
    error::Error,
    services::{
        get_base_href, request_delete_raw, request_get, request_post, request_post_raw, request_post_with_error_body,
        WriteFailure,
    },
};
use serde::Serialize;
use shared::{
    model::{TokenResponse, WebPlayerErrorDto, WebPlayerOpenDto, WebPlayerSessionDto, WebPlayerUserDto},
    utils::concat_path_leading_slash,
};

/// Starts, keeps and ends the playback sessions of the web player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPlayerService {
    sessions_path: String,
    users_path: String,
    /// The HLS library, delivered with the web UI and loaded with the first title that needs it.
    library_path: String,
}

impl Default for WebPlayerService {
    fn default() -> Self { Self::new() }
}

impl WebPlayerService {
    pub fn new() -> Self { Self::with_base(&get_base_href()) }

    /// For an administrator who plays an entry of a target. `start` takes the DTO with the target then.
    pub fn for_playlist() -> Self {
        let base_href = get_base_href();
        Self {
            sessions_path: concat_path_leading_slash(&base_href, "api/v1/playlist/player/sessions"),
            ..Self::with_base(&base_href)
        }
    }

    fn with_base(base_href: &str) -> Self {
        Self {
            sessions_path: concat_path_leading_slash(base_href, "api/v1/me/player/sessions"),
            users_path: concat_path_leading_slash(base_href, "api/v1/web-player/users"),
            library_path: concat_path_leading_slash(base_href, "assets/vendor/hls.min.js"),
        }
    }

    pub fn library_path(&self) -> &str { &self.library_path }

    /// Path of one session, for a stop that is sent while the page closes.
    pub fn session_path(&self, session_id: &str) -> String { format!("{}/{session_id}", self.sessions_path) }

    fn heartbeat_path(&self, session_id: &str) -> String { format!("{}/heartbeat", self.session_path(session_id)) }

    pub async fn start<T: Serialize + std::fmt::Debug>(
        &self,
        start: &T,
    ) -> Result<Option<WebPlayerSessionDto>, WriteFailure<WebPlayerErrorDto>> {
        request_post_with_error_body(&self.sessions_path, start).await
    }

    /// `false` when the server no longer knows the session, no longer allows it or refuses the sign-in.
    pub async fn heartbeat(&self, session_id: &str) -> Result<bool, Error> {
        still_plays(request_post_raw(&self.heartbeat_path(session_id), ()).await.map(|response| response.status))
    }

    /// The users an administrator can open the player as.
    pub async fn users(&self) -> Result<Vec<WebPlayerUserDto>, Error> {
        request_get(&self.users_path, None, None).await.map(Option::unwrap_or_default)
    }

    pub async fn open_as(&self, username: &str) -> Result<Option<TokenResponse>, Error> {
        request_post(&self.users_path, WebPlayerOpenDto { username: username.to_string() }, None, None).await
    }

    pub async fn stop(&self, session_id: &str) -> Result<(), Error> {
        request_delete_raw(&self.session_path(session_id)).await.map(|_| ())
    }
}

/// A request that failed on its way says nothing about the session, a refused sign-in ends it.
fn still_plays(answer: Result<u16, Error>) -> Result<bool, Error> {
    match answer {
        Ok(status) => Ok(!matches!(status, 403 | 404)),
        Err(Error::Unauthorized) => Ok(false),
        Err(failure) => Err(failure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_paths_keep_the_web_ui_prefix() {
        let service = WebPlayerService::with_base("/tp");
        assert_eq!(service.sessions_path, "/tp/api/v1/me/player/sessions");
        assert_eq!(service.heartbeat_path("a1"), "/tp/api/v1/me/player/sessions/a1/heartbeat");
        assert_eq!(service.library_path(), "/tp/assets/vendor/hls.min.js");
        assert_eq!(WebPlayerService::with_base("").session_path("a1"), "/api/v1/me/player/sessions/a1");
    }

    #[test]
    fn a_refused_sign_in_ends_the_picture_like_a_lost_session() {
        assert_eq!(still_plays(Ok(204)), Ok(true));
        assert_eq!(still_plays(Ok(404)), Ok(false));
        assert_eq!(still_plays(Ok(403)), Ok(false));
        assert_eq!(still_plays(Ok(500)), Ok(true));
        assert_eq!(still_plays(Err(Error::Unauthorized)), Ok(false));
        assert!(still_plays(Err(Error::RequestError)).is_err(), "tried again with the next beat");
    }
}
