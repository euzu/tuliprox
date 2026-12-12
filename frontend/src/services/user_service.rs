use crate::{
    error::Error,
    services::{get_base_href, request_delete, request_get, request_post, request_put, EventService},
};
use log::error;
use shared::{
    model::ProxyUserCredentialsDto,
    utils::{concat_path, concat_path_leading_slash},
};
use std::rc::Rc;

/// Whether a `ListenBrainz` token is stored for the user. The token
/// itself never leaves the server.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct ListenBrainzStatusDto {
    pub configured: bool,
}

/// Whether a Last.fm session exists for the user, and its name.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LastFmStatusDto {
    pub connected: bool,
    pub username: Option<String>,
}

/// Which scrobbling services the server config enables.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct ScrobblingServicesDto {
    pub listenbrainz_enabled: bool,
    pub lastfm_enabled: bool,
}

/// The public scrobbling status of one user.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct ScrobblingStatusDto {
    pub listenbrainz: ListenBrainzStatusDto,
    pub lastfm: LastFmStatusDto,
    pub services: ScrobblingServicesDto,
}

/// Body of the `ListenBrainz` token write; `None` clears the token.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ListenBrainzTokenBody {
    pub token: Option<String>,
}

/// The Last.fm authorization URL the browser continues to.
#[derive(Debug, Clone, PartialEq, serde::Deserialize)]
pub struct LastFmConnectDto {
    pub auth_url: String,
}

fn scrobbling_path(base_href: &str, username: &str) -> String {
    concat_path_leading_slash(base_href, &format!("api/v1/subsonic/users/{username}/scrobbling"))
}

pub struct UserService {
    user_path: String,
    base_href: String,
    event_service: Rc<EventService>,
}

impl UserService {
    pub fn new(event_service: Rc<EventService>) -> Self {
        let base_href = get_base_href();
        Self { user_path: concat_path_leading_slash(&base_href, "api/v1/user"), base_href, event_service }
    }

    fn user_scrobbling_path(&self, username: &str) -> String { scrobbling_path(&self.base_href, username) }

    pub async fn get_scrobbling(&self, username: &str) -> Result<Option<ScrobblingStatusDto>, Error> {
        let path = self.user_scrobbling_path(username);
        request_get::<ScrobblingStatusDto>(&path, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn put_listenbrainz_token(
        &self,
        username: &str,
        token: Option<String>,
    ) -> Result<Option<ScrobblingStatusDto>, Error> {
        let path = concat_path(&self.user_scrobbling_path(username), "listenbrainz");
        request_put::<ListenBrainzTokenBody, ScrobblingStatusDto>(&path, ListenBrainzTokenBody { token }, None, None)
            .await
            .inspect_err(|err| error!("{err}"))
    }

    pub async fn connect_lastfm(&self, username: &str) -> Result<Option<LastFmConnectDto>, Error> {
        let path = concat_path(&self.user_scrobbling_path(username), "lastfm/connect");
        request_post::<(), LastFmConnectDto>(&path, (), None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn disconnect_lastfm(&self, username: &str) -> Result<Option<ScrobblingStatusDto>, Error> {
        let path = concat_path(&self.user_scrobbling_path(username), "lastfm");
        request_delete::<ScrobblingStatusDto>(&path, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn validate_filter(&self, filter: Option<String>) -> Result<(), Error> {
        let path = concat_path(&self.user_path, "filter/validate");
        request_post::<Option<String>, ()>(&path, filter, None, None).await.map(|_| ())
    }

    pub async fn create_user(&self, target: String, user: ProxyUserCredentialsDto) -> Result<(), Error> {
        let path = concat_path(&self.user_path, &target);
        match request_post::<ProxyUserCredentialsDto, ()>(&path, user, None, None).await {
            Ok(_) => Ok(()),
            Err(err) => {
                error!("{err}");
                Err(err)
            }
        }
    }

    pub async fn update_user(&self, target: String, user: ProxyUserCredentialsDto) -> Result<(), Error> {
        let path = concat_path(&self.user_path, &target);
        self.event_service.set_config_change_message_blocked(true);
        match request_put::<ProxyUserCredentialsDto, ()>(&path, user, None, None).await {
            Ok(_) => {
                self.event_service.set_config_change_message_blocked(false);
                Ok(())
            }
            Err(err) => {
                self.event_service.set_config_change_message_blocked(false);
                error!("{err}");
                Err(err)
            }
        }
    }

    pub async fn delete_user(&self, target: String, username: String) -> Result<(), Error> {
        let path = concat_path(&concat_path(&self.user_path, &target), &username);
        self.event_service.set_config_change_message_blocked(true);
        match request_delete::<()>(&path, None, None).await {
            Ok(_) => {
                self.event_service.set_config_change_message_blocked(false);
                Ok(())
            }
            Err(err) => {
                self.event_service.set_config_change_message_blocked(false);
                error!("{err}");
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::scrobbling_path;

    #[test]
    fn scrobbling_path_builds_expected_admin_route() {
        assert_eq!(scrobbling_path("", "alice"), "/api/v1/subsonic/users/alice/scrobbling");
        assert_eq!(scrobbling_path("/tp", "alice"), "/tp/api/v1/subsonic/users/alice/scrobbling");
    }
}
