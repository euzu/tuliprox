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

    /// Query parameters: a group only when named, as it stands, a search only when it has text.
    fn named_params(group: Option<&str>, search: Option<&str>) -> Vec<String> {
        let mut params = Vec::new();
        if let Some(group) = group.filter(|group| !group.trim().is_empty()) {
            params.push(format!("group={}", encode_query_value(group)));
        }
        if let Some(search) = search.map(str::trim).filter(|search| !search.is_empty()) {
            params.push(format!("search={}", encode_query_value(search)));
        }
        params
    }

    fn channels_url(&self, group: Option<&str>, search: Option<&str>, offset: usize) -> String {
        let mut params = Self::named_params(group, search);
        params.push(format!("offset={offset}"));
        params.push(format!("limit={CHANNELS_PAGE_LIMIT}"));
        format!("{}?{}", self.channels_path, params.join("&"))
    }

    fn guide_url(
        &self,
        group: Option<&str>,
        search: Option<&str>,
        channel: Option<u32>,
        offset: usize,
        (from, to): (i64, i64),
    ) -> String {
        let mut params = Self::named_params(group, search);
        if let Some(channel) = channel {
            params.push(format!("channel={channel}"));
        }
        params.push(format!("from={from}"));
        params.push(format!("to={to}"));
        params.push(format!("offset={offset}"));
        params.push(format!("limit={GUIDE_PAGE_LIMIT}"));
        format!("{}?{}", self.guide_path, params.join("&"))
    }

    pub async fn groups(&self) -> Result<Option<Vec<UserLiveGroupDto>>, Error> {
        request_get(&self.groups_path, None, None).await
    }

    /// Channels of one group, of all groups without a group, filtered by a search text when given.
    pub async fn channels(
        &self,
        group: Option<&str>,
        search: Option<&str>,
        offset: usize,
    ) -> Result<Option<UserLivePageDto<UserLiveChannelDto>>, Error> {
        request_get(&self.channels_url(group, search, offset), None, None).await
    }

    /// Channels with their programmes between two unix times in seconds, optionally of a single channel.
    pub async fn guide(
        &self,
        group: Option<&str>,
        search: Option<&str>,
        channel: Option<u32>,
        offset: usize,
        window: (i64, i64),
    ) -> Result<Option<UserLivePageDto<UserLiveGuideChannelDto>>, Error> {
        request_get(&self.guide_url(group, search, channel, offset, window), None, None).await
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
            service.channels_url(Some("News & Sport"), None, 200),
            "/tp/api/v1/me/live/channels?group=News%20%26%20Sport&offset=200&limit=200"
        );
        assert_eq!(
            service.guide_url(Some("News & Sport"), None, None, 50, (100, 200)),
            "/tp/api/v1/me/live/guide?group=News%20%26%20Sport&from=100&to=200&offset=50&limit=50"
        );
    }

    #[test]
    fn group_names_keep_their_blanks() {
        let service = WebLiveService::with_base("/tp");
        // The server compares the name exactly, so blanks at its ends are sent as they stand.
        assert_eq!(
            service.channels_url(Some("News "), None, 0),
            "/tp/api/v1/me/live/channels?group=News%20&offset=0&limit=200"
        );
        assert_eq!(
            service.channels_url(Some(" News"), None, 0),
            "/tp/api/v1/me/live/channels?group=%20News&offset=0&limit=200"
        );
        assert_eq!(
            service.guide_url(Some("News "), None, None, 0, (100, 200)),
            "/tp/api/v1/me/live/guide?group=News%20&from=100&to=200&offset=0&limit=50"
        );
        // A name of blanks alone still means no group.
        assert_eq!(service.channels_url(Some("  "), None, 0), "/tp/api/v1/me/live/channels?offset=0&limit=200");
        assert_eq!(service.channels_url(Some(""), None, 0), "/tp/api/v1/me/live/channels?offset=0&limit=200");
    }

    #[test]
    fn all_groups_search_and_single_channel_urls() {
        let service = WebLiveService::with_base("/tp");
        // No group and no search: the plain page of every visible channel.
        assert_eq!(service.channels_url(None, None, 0), "/tp/api/v1/me/live/channels?offset=0&limit=200");
        // A blank search is left out like a missing one.
        assert_eq!(service.channels_url(None, Some("  "), 0), "/tp/api/v1/me/live/channels?offset=0&limit=200");
        assert_eq!(
            service.channels_url(None, Some("news & sport"), 200),
            "/tp/api/v1/me/live/channels?search=news%20%26%20sport&offset=200&limit=200"
        );
        assert_eq!(
            service.channels_url(Some("News"), Some("one"), 0),
            "/tp/api/v1/me/live/channels?group=News&search=one&offset=0&limit=200"
        );
        assert_eq!(
            service.guide_url(None, None, Some(42), 0, (100, 200)),
            "/tp/api/v1/me/live/guide?channel=42&from=100&to=200&offset=0&limit=50"
        );
        assert_eq!(
            service.guide_url(Some("News"), Some("one"), None, 50, (100, 200)),
            "/tp/api/v1/me/live/guide?group=News&search=one&from=100&to=200&offset=50&limit=50"
        );
    }
}
