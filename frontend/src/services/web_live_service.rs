use super::music_service::encode_query_value;
use crate::{
    error::Error,
    services::{get_base_href, request_get},
};
use shared::{
    model::{UserLiveChannelDto, UserLiveGroupDto, UserLiveGuideChannelDto, UserLivePageDto},
    utils::concat_path_leading_slash,
};

const CHANNELS_PAGE_LIMIT: usize = 200;
const GUIDE_PAGE_LIMIT: usize = 50;

/// Reads the live groups and channels the signed-in user may watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebLiveService {
    groups_path: String,
    channels_path: String,
    guide_path: String,
}

impl Default for WebLiveService {
    fn default() -> Self { Self::new() }
}

impl WebLiveService {
    pub fn new() -> Self { Self::with_base(&get_base_href()) }

    fn with_base(base_href: &str) -> Self {
        Self {
            groups_path: concat_path_leading_slash(base_href, "api/v1/me/live/groups"),
            channels_path: concat_path_leading_slash(base_href, "api/v1/me/live/channels"),
            guide_path: concat_path_leading_slash(base_href, "api/v1/me/live/guide"),
        }
    }

    fn channels_url(&self, group: &str, offset: usize) -> String {
        format!(
            "{}?group={}&offset={offset}&limit={CHANNELS_PAGE_LIMIT}",
            self.channels_path,
            encode_query_value(group)
        )
    }

    fn guide_url(&self, group: &str, offset: usize, (from, to): (i64, i64)) -> String {
        format!(
            "{}?group={}&from={from}&to={to}&offset={offset}&limit={GUIDE_PAGE_LIMIT}",
            self.guide_path,
            encode_query_value(group)
        )
    }

    pub async fn groups(&self) -> Result<Option<Vec<UserLiveGroupDto>>, Error> {
        request_get(&self.groups_path, None, None).await
    }

    pub async fn channels(
        &self,
        group: &str,
        offset: usize,
    ) -> Result<Option<UserLivePageDto<UserLiveChannelDto>>, Error> {
        request_get(&self.channels_url(group, offset), None, None).await
    }

    /// Channels with their programmes between two unix times in seconds.
    pub async fn guide(
        &self,
        group: &str,
        offset: usize,
        window: (i64, i64),
    ) -> Result<Option<UserLivePageDto<UserLiveGuideChannelDto>>, Error> {
        request_get(&self.guide_url(group, offset, window), None, None).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_names_are_encoded() {
        let service = WebLiveService::with_base("/tp");
        assert_eq!(service.groups_path, "/tp/api/v1/me/live/groups");
        assert_eq!(
            service.channels_url("News & Sport", 200),
            "/tp/api/v1/me/live/channels?group=News%20%26%20Sport&offset=200&limit=200"
        );
        assert_eq!(
            service.guide_url("News & Sport", 50, (100, 200)),
            "/tp/api/v1/me/live/guide?group=News%20%26%20Sport&from=100&to=200&offset=50&limit=50"
        );
    }
}
