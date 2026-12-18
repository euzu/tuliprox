use crate::{
    error::Error,
    services::{get_base_href, request_get, request_post, Encoding},
    utils::encoding_for_query,
};
use shared::{
    model::{
        TvChannelGuidePageDto, TvChannelPreviewUrlsDto, TvChannelStatusDto, TvFilterPreviewRequestDto,
        TvFilterPreviewResponseDto,
    },
    utils::concat_path_leading_slash,
};

pub struct TvChannelsService {
    base_path: String,
}

impl Default for TvChannelsService {
    fn default() -> Self { Self::new() }
}

impl TvChannelsService {
    pub fn new() -> Self {
        let base_href = get_base_href();
        Self { base_path: concat_path_leading_slash(&base_href, "api/v1/tv-channels") }
    }

    pub async fn list_status(&self) -> Result<Vec<TvChannelStatusDto>, Error> {
        let path = format!("{}/status", self.base_path);
        Ok(request_get::<Vec<TvChannelStatusDto>>(&path, None, Some(Encoding::Cbor)).await?.unwrap_or_default())
    }

    pub async fn get_guide(
        &self,
        channel_id: &str,
        hours: u64,
        offset: usize,
        limit: usize,
    ) -> Result<Option<TvChannelGuidePageDto>, Error> {
        let encoded_id = encoding_for_query(channel_id);
        let path = format!("{}/{encoded_id}/guide?hours={hours}&offset={offset}&limit={limit}", self.base_path);
        request_get::<TvChannelGuidePageDto>(&path, None, Some(Encoding::Cbor)).await
    }

    pub async fn restart_channel(&self, channel_id: &str) -> Result<(), Error> {
        let encoded_id = encoding_for_query(channel_id);
        let path = format!("{}/{encoded_id}/restart", self.base_path);
        let _ = request_post::<(), ()>(&path, (), None, None).await?;
        Ok(())
    }

    pub async fn get_preview_urls(&self, channel_id: &str) -> Result<Option<TvChannelPreviewUrlsDto>, Error> {
        let encoded_id = encoding_for_query(channel_id);
        let path = format!("{}/{encoded_id}/preview-url", self.base_path);
        request_get::<TvChannelPreviewUrlsDto>(&path, None, None).await
    }

    pub async fn preview_filter(
        &self,
        filter: Option<String>,
        directories: Vec<String>,
    ) -> Result<Option<TvFilterPreviewResponseDto>, Error> {
        let path = format!("{}/filter/preview", self.base_path);
        let request = TvFilterPreviewRequestDto { filter, directories, limit: Some(5) };
        request_post::<TvFilterPreviewRequestDto, TvFilterPreviewResponseDto>(&path, request, None, None).await
    }
}
