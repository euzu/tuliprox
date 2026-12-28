use crate::{
    error::{Error, ErrorInfo},
    services::{
        get_base_href, request_get, request_get_binary, request_get_meta, request_post, request_post_meta,
        request_post_with_error_body, request_put_raw, Encoding, RawResponse, WriteFailure,
    },
};
use futures::join;
use indexmap::IndexMap;
use log::error;
use shared::{
    model::{
        ChannelOrderDto, ChannelOrderSaveRequest, ChannelOrderSaveResponse, EpgChannel, EpgChannelFilter,
        EpgGridRequest, EpgGridRow, EpgGroupInfo, EpgGroupsRequest, EpgProposalRequestDto, EpgProposalsResponseDto,
        EpgSearchResultDto, EpgTv, FieldError, InputRefreshOverride, OperationRunAccepted, OverrideConflictDto,
        OverrideDiscardRequest, OverrideFieldErrorsDto, OverrideFileDto, OverrideItemKind, OverrideOrphansDto,
        OverrideProvenanceDto, OverrideRevisionDto, OverrideSaveRequest, OverrideScopeDto, PlaylistEpgRequest,
        PlaylistRequest, PlaylistUpdateRequestDto, PlaylistUpdateViewSnapshotDto, PlaylistUrlResolveRequest,
        SeriesStreamProperties, StreamEpgItemRequest, StreamEpgRequest, StreamEpgResponse, TargetAnalyticsResponseDto,
        TargetGroupCluster, TargetGroupOrderDto, TargetGroupOrderSaveRequest, TargetGroupOrderSaveResponse,
        UiPlaylistCategories, UiPlaylistGroup, UiPlaylistItem, XtreamCluster, XtreamSeriesInfoDoc,
    },
    utils::{concat_path_leading_slash, HEADER_EPG_GRID_NEXT_OFFSET, HEADER_IF_MATCH, HEADER_PLAYLIST_SCOPE_REVISION},
};
use std::rc::Rc;

const GROUP_ORDER_ENDPOINT: &str = "group_order";
const CHANNEL_ORDER_ENDPOINT: &str = "channel_order";

#[derive(Debug, Clone, PartialEq)]
pub enum OverrideSaveResult {
    Ok(OverrideRevisionDto),
    Conflict(OverrideConflictDto),
    FieldErrors(Vec<FieldError>),
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupOrderSaveResult {
    Ok(TargetGroupOrderSaveResponse),
    Conflict(String),
    FieldErrors(Vec<FieldError>),
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelOrderSaveResult {
    Ok(ChannelOrderSaveResponse),
    Conflict(String),
    FieldErrors(Vec<FieldError>),
    Err(String),
}

fn extract_raw_error_message(body: &str) -> String {
    serde_json::from_str::<ErrorInfo>(body).map_or_else(|_| body.trim().to_string(), |info| info.error)
}

enum ParsedSave<T> {
    Ok(T),
    Conflict(String),
    FieldErrors(Vec<FieldError>),
    Err(String),
}

fn parse_playlist_save_response<T: serde::de::DeserializeOwned>(raw: &RawResponse) -> ParsedSave<T> {
    match raw.status {
        200..=299 => {
            serde_json::from_str::<T>(&raw.body).map_or_else(|err| ParsedSave::Err(err.to_string()), ParsedSave::Ok)
        }
        409 => ParsedSave::Conflict(extract_raw_error_message(&raw.body)),
        422 => serde_json::from_str::<OverrideFieldErrorsDto>(&raw.body).map_or_else(
            |_| {
                let message = extract_raw_error_message(&raw.body);
                ParsedSave::Err(if message.is_empty() { "422".to_string() } else { message })
            },
            |errors| ParsedSave::FieldErrors(errors.field_errors),
        ),
        status => {
            let message = extract_raw_error_message(&raw.body);
            ParsedSave::Err(if message.is_empty() { format!("HTTP {status}") } else { message })
        }
    }
}

fn parse_group_order_save_response(raw: &RawResponse) -> GroupOrderSaveResult {
    match parse_playlist_save_response(raw) {
        ParsedSave::Ok(value) => GroupOrderSaveResult::Ok(value),
        ParsedSave::Conflict(message) => GroupOrderSaveResult::Conflict(message),
        ParsedSave::FieldErrors(errors) => GroupOrderSaveResult::FieldErrors(errors),
        ParsedSave::Err(message) => GroupOrderSaveResult::Err(message),
    }
}

fn parse_channel_order_save_response(raw: &RawResponse) -> ChannelOrderSaveResult {
    match parse_playlist_save_response(raw) {
        ParsedSave::Ok(value) => ChannelOrderSaveResult::Ok(value),
        ParsedSave::Conflict(message) => ChannelOrderSaveResult::Conflict(message),
        ParsedSave::FieldErrors(errors) => ChannelOrderSaveResult::FieldErrors(errors),
        ParsedSave::Err(message) => ChannelOrderSaveResult::Err(message),
    }
}

async fn post_scoped<B, T>(
    path: &str,
    body: B,
    revision: Option<&str>,
    encoding: Option<Encoding>,
) -> Result<Option<T>, Error>
where
    B: serde::Serialize + std::fmt::Debug,
    T: serde::de::DeserializeOwned + std::fmt::Debug + 'static,
{
    let headers = revision.map(|revision| [(HEADER_IF_MATCH.to_string(), revision.to_string())]);
    request_post_meta(path, body, None, encoding, headers.as_ref().map(<[_; 1]>::as_slice), &[])
        .await
        .map(|response| response.body)
}

/// One page of an EPG group; `next_offset` is set while more channels follow.
#[derive(Debug, Clone, PartialEq)]
pub struct EpgGridPage {
    pub rows: Option<Vec<EpgGridRow>>,
    pub next_offset: Option<usize>,
}

pub struct PlaylistService {
    target_update_api_path: String,
    playlist_update_status_path: String,
    playlist_api_live_path: String,
    playlist_api_vod_path: String,
    playlist_api_series_path: String,
    playlist_api_resolve_url_path: String,
    playlist_api_epg_path: String,
    playlist_api_series_info_path: String,
    playlist_api_episode_info_path: String,
    stream_epg_path: String,
    epg_groups_path: String,
    epg_grid_path: String,
    playlist_analytics_path: String,
    overrides_path: String,
    overrides_item_path: String,
    overrides_discard_path: String,
    epg_search_path: String,
    epg_proposals_path: String,
    overrides_orphans_path: String,
    group_order_path: String,
    channel_order_path: String,
    imdb_update_api_path: String,
}
impl Default for PlaylistService {
    fn default() -> Self { Self::new() }
}

impl PlaylistService {
    pub fn new() -> Self { Self::from_base(&get_base_href()) }

    pub fn from_base(base_href: &str) -> Self {
        let api = |endpoint: &str| concat_path_leading_slash(base_href, &format!("api/v1/playlist/{endpoint}"));

        Self {
            target_update_api_path: api("update"),
            playlist_update_status_path: api("update/status"),
            playlist_api_live_path: api("live"),
            playlist_api_vod_path: api("vod"),
            playlist_api_series_path: api("series"),
            playlist_api_resolve_url_path: api("resolve_url"),
            playlist_api_epg_path: api("epg"),
            playlist_api_series_info_path: api("series_info"),
            playlist_api_episode_info_path: api("series/episode"),
            stream_epg_path: api("epg/stream"),
            epg_groups_path: api("epg/groups"),
            epg_grid_path: api("epg/grid"),
            playlist_analytics_path: api("analytics"),
            overrides_path: api("overrides"),
            overrides_item_path: api("overrides/item"),
            overrides_discard_path: api("overrides/discard"),
            epg_search_path: api("epg/search"),
            epg_proposals_path: api("epg/proposals"),
            overrides_orphans_path: api("overrides/orphans"),
            group_order_path: api(GROUP_ORDER_ENDPOINT),
            channel_order_path: api(CHANNEL_ORDER_ENDPOINT),
            imdb_update_api_path: concat_path_leading_slash(base_href, "api/v1/imdb/update"),
        }
    }
    /// Queues an update of the named targets; a refusing queue answers with `Error::JobRejected`.
    pub async fn update_targets(&self, targets: &[&str]) -> Result<OperationRunAccepted, Error> {
        let request = build_playlist_update_request(targets);
        self.submit_update_request(&request).await
    }

    pub async fn update_target_ids(
        &self,
        target_ids: &[u16],
        revision: Option<&str>,
    ) -> Result<OperationRunAccepted, Error> {
        let request = build_target_id_update_request(target_ids)?;
        self.submit_update_request_with_revision(&request, revision).await
    }

    pub async fn replace_target_contents(
        &self,
        target_ids: &[u16],
        input_refresh: Option<InputRefreshOverride>,
        revision: &str,
    ) -> Result<OperationRunAccepted, Error> {
        let request = build_replacement_update_request(target_ids, input_refresh)?;
        self.submit_update_request_with_revision(&request, Some(revision)).await
    }

    pub async fn update_all_inputs(&self) -> Result<OperationRunAccepted, Error> {
        self.submit_update_request(&build_playlist_update_bulk_request()).await
    }

    pub async fn update_input(
        &self,
        target_ids: &[u16],
        input_id: u16,
        action: shared::model::InputUpdateAction,
        revision: Option<&str>,
    ) -> Result<OperationRunAccepted, Error> {
        let request =
            build_manual_input_update_request(target_ids, shared::model::InputUpdateRequest { input_id, action });
        self.submit_update_request_with_revision(&request, revision).await
    }

    pub async fn get_update_status(&self) -> Result<Option<PlaylistUpdateViewSnapshotDto>, Error> {
        request_get(&format!("{}?include_scope=true", self.playlist_update_status_path), None, None).await
    }

    pub async fn update_imdb_ratings(&self) -> Result<Option<shared::model::ImdbUpdateResponseDto>, Error> {
        request_get(&self.imdb_update_api_path, None, None).await
    }

    pub async fn get_target_analytics(&self) -> Result<super::ResponseMeta<TargetAnalyticsResponseDto>, Error> {
        request_get_meta(&self.playlist_analytics_path, None, None, &[HEADER_PLAYLIST_SCOPE_REVISION]).await
    }

    pub fn unmapped_csv_url_from_base(base_href: &str, target_id: u16) -> String {
        concat_path_leading_slash(base_href, &format!("api/v1/playlist/analytics/{target_id}/unmapped.csv"))
    }

    pub fn unmapped_csv_url(&self, target_id: u16) -> String {
        Self::unmapped_csv_url_from_base(&get_base_href(), target_id)
    }

    pub fn catchup_without_epg_csv_url_from_base(base_href: &str, target_id: u16) -> String {
        concat_path_leading_slash(base_href, &format!("api/v1/playlist/analytics/{target_id}/catchup-without-epg.csv"))
    }

    pub fn catchup_without_epg_csv_url(&self, target_id: u16) -> String {
        Self::catchup_without_epg_csv_url_from_base(&get_base_href(), target_id)
    }

    pub fn catchup_loss_csv_url_from_base(base_href: &str, target_id: u16) -> String {
        concat_path_leading_slash(base_href, &format!("api/v1/playlist/analytics/{target_id}/catchup-loss.csv"))
    }

    pub fn catchup_loss_csv_url(&self, target_id: u16) -> String {
        Self::catchup_loss_csv_url_from_base(&get_base_href(), target_id)
    }

    pub async fn download_unmapped_csv(&self, target_id: u16, target_name: &str, revision: &str) -> Result<(), Error> {
        self.download_analytics_csv(self.unmapped_csv_url(target_id), target_id, target_name, revision, "unmapped.csv")
            .await
    }

    pub async fn download_catchup_without_epg_csv(
        &self,
        target_id: u16,
        target_name: &str,
        revision: &str,
    ) -> Result<(), Error> {
        self.download_analytics_csv(
            self.catchup_without_epg_csv_url(target_id),
            target_id,
            target_name,
            revision,
            "catchup-without-epg.csv",
        )
        .await
    }

    pub async fn download_catchup_loss_csv(
        &self,
        target_id: u16,
        target_name: &str,
        revision: &str,
    ) -> Result<(), Error> {
        self.download_analytics_csv(
            self.catchup_loss_csv_url(target_id),
            target_id,
            target_name,
            revision,
            "catchup-loss.csv",
        )
        .await
    }

    async fn download_analytics_csv(
        &self,
        url: String,
        target_id: u16,
        target_name: &str,
        revision: &str,
        filename_suffix: &str,
    ) -> Result<(), Error> {
        let bytes = request_get_binary(&url, Some(revision)).await?;
        let mut sanitized = shared::utils::sanitize_filename_chars(target_name, true);
        if sanitized.is_empty() {
            sanitized = format!("target-{target_id}");
        }
        let filename = format!("{sanitized}-{filename_suffix}");
        crate::utils::trigger_browser_download(&bytes, &filename, "text/csv;charset=utf-8")
    }

    async fn submit_update_request(&self, request: &PlaylistUpdateRequestDto) -> Result<OperationRunAccepted, Error> {
        self.submit_update_request_with_revision(request, None).await
    }

    async fn submit_update_request_with_revision(
        &self,
        request: &PlaylistUpdateRequestDto,
        revision: Option<&str>,
    ) -> Result<OperationRunAccepted, Error> {
        let headers = revision.map(|revision| [(HEADER_IF_MATCH.to_owned(), revision.to_owned())]);
        request_post_meta::<&PlaylistUpdateRequestDto, OperationRunAccepted>(
            &self.target_update_api_path,
            request,
            None,
            None,
            headers.as_ref().map(<[_; 1]>::as_slice),
            &[],
        )
        .await
        .and_then(|response| response.body.ok_or(Error::RequestError))
    }

    pub fn playlist_content_url(&self, cluster: XtreamCluster, explorer: bool) -> String {
        let base = match cluster {
            XtreamCluster::Live => &self.playlist_api_live_path,
            XtreamCluster::Video => &self.playlist_api_vod_path,
            XtreamCluster::Series => &self.playlist_api_series_path,
        };
        if explorer {
            format!("{base}?explorer=true")
        } else {
            base.clone()
        }
    }

    pub async fn get_playlist_categories(
        &self,
        playlist_request: &PlaylistRequest,
    ) -> Result<Option<Rc<UiPlaylistCategories>>, crate::error::Error> {
        self.get_playlist_categories_opts(playlist_request, false, None).await
    }

    pub async fn get_playlist_categories_for_explorer(
        &self,
        playlist_request: &PlaylistRequest,
        revision: Option<&str>,
    ) -> Result<Option<Rc<UiPlaylistCategories>>, crate::error::Error> {
        self.get_playlist_categories_opts(playlist_request, true, revision).await
    }

    async fn get_playlist_categories_opts(
        &self,
        playlist_request: &PlaylistRequest,
        explorer: bool,
        revision: Option<&str>,
    ) -> Result<Option<Rc<UiPlaylistCategories>>, crate::error::Error> {
        let live_url = self.playlist_content_url(XtreamCluster::Live, explorer);
        let vod_url = self.playlist_content_url(XtreamCluster::Video, explorer);
        let series_url = self.playlist_content_url(XtreamCluster::Series, explorer);

        let (live_res, vod_res, series_res) = join!(
            post_scoped::<&PlaylistRequest, Vec<UiPlaylistItem>>(
                &live_url,
                playlist_request,
                revision,
                Some(Encoding::Cbor),
            ),
            post_scoped::<&PlaylistRequest, Vec<UiPlaylistItem>>(
                &vod_url,
                playlist_request,
                revision,
                Some(Encoding::Cbor),
            ),
            post_scoped::<&PlaylistRequest, Vec<UiPlaylistItem>>(
                &series_url,
                playlist_request,
                revision,
                Some(Encoding::Cbor),
            ),
        );

        let mut first_err = None;
        let live = match live_res {
            Ok(r) => r.map(|resp| to_ui_playlist_groups(resp, XtreamCluster::Live)),
            Err(err) => {
                error!("Failed to fetch live playlist: {err}");
                first_err.get_or_insert(err);
                None
            }
        };
        let vod = match vod_res {
            Ok(r) => r.map(|resp| to_ui_playlist_groups(resp, XtreamCluster::Video)),
            Err(err) => {
                error!("Failed to fetch vod playlist: {err}");
                first_err.get_or_insert(err);
                None
            }
        };
        let series = match series_res {
            Ok(r) => r.map(|resp| to_ui_playlist_groups(resp, XtreamCluster::Series)),
            Err(err) => {
                error!("Failed to fetch series playlist: {err}");
                first_err.get_or_insert(err);
                None
            }
        };

        if live.is_some() || vod.is_some() || series.is_some() {
            return Ok(Some(Rc::new(UiPlaylistCategories { live, vod, series })));
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(None)
    }

    pub async fn resolve_url(&self, request: PlaylistUrlResolveRequest) -> Option<String> {
        self.resolve_url_scoped(request, None).await
    }

    pub async fn resolve_url_scoped(
        &self,
        request: PlaylistUrlResolveRequest,
        revision: Option<&str>,
    ) -> Option<String> {
        if let PlaylistUrlResolveRequest::Provider { url, .. } = &request {
            if revision.is_none() && !url.starts_with(shared::utils::PROVIDER_SCHEME_PREFIX) {
                return Some(url.clone());
            }
        }

        post_scoped::<&PlaylistUrlResolveRequest, String>(
            &self.playlist_api_resolve_url_path,
            &request,
            revision,
            Some(Encoding::Text),
        )
        .await
        .unwrap_or_else(|err| {
            error!("{err}");
            None
        })
    }

    pub async fn get_playlist_epg(&self, request: PlaylistEpgRequest, revision: Option<&str>) -> Option<EpgTv> {
        match post_scoped::<&PlaylistEpgRequest, Vec<EpgChannel>>(
            &self.playlist_api_epg_path,
            &request,
            revision,
            Some(Encoding::Cbor),
        )
        .await
        {
            Ok(channels) => channels.map(EpgTv::new),
            Err(err) => {
                error!("{err}");
                None
            }
        }
    }

    /// Playlist groups of a target that have channels with EPG data, in playlist order.
    /// `Ok(None)`: the target has no group index yet (it was not updated since the index exists).
    /// With a `filter`, only groups with matching channels, counting the matches.
    pub async fn get_epg_groups(
        &self,
        target_id: u16,
        filter: Option<EpgChannelFilter>,
        revision: &str,
    ) -> Result<Option<Vec<EpgGroupInfo>>, Error> {
        post_scoped(
            &self.epg_groups_path,
            &EpgGroupsRequest { target_id, filter },
            Some(revision),
            Some(Encoding::Cbor),
        )
        .await
    }

    /// One page of channels of a playlist group with their programmes (time and title only).
    /// `rows` is `None` when the server has no content for the group.
    pub async fn get_epg_grid(
        &self,
        target_id: u16,
        group: String,
        filter: Option<EpgChannelFilter>,
        revision: &str,
        offset: usize,
        limit: usize,
    ) -> Result<EpgGridPage, Error> {
        let headers = [(HEADER_IF_MATCH.to_string(), revision.to_string())];
        let meta = request_post_meta(
            &self.epg_grid_path,
            &EpgGridRequest { target_id, group, filter, offset, limit: Some(limit) },
            None,
            Some(Encoding::Cbor),
            Some(&headers),
            &[HEADER_EPG_GRID_NEXT_OFFSET],
        )
        .await?;
        let next_offset = meta.headers.get(HEADER_EPG_GRID_NEXT_OFFSET).and_then(|value| value.parse().ok());
        Ok(EpgGridPage { rows: meta.body, next_offset })
    }

    /// Fetches per-stream EPG data for the UI "now playing" / "up next" display.
    /// Accepts a batch of `epg_channel_ids` and returns programme data for each,
    /// filtered to an 8h window with user timeshift applied server-side.
    pub async fn get_stream_epg(&self, items: Vec<StreamEpgItemRequest>) -> Option<StreamEpgResponse> {
        let request = StreamEpgRequest { items };
        request_post(&self.stream_epg_path, &request, None, Some(Encoding::Cbor)).await.unwrap_or_else(|err| {
            error!("{err}");
            None
        })
    }

    pub async fn get_series_info(
        &self,
        pli: &UiPlaylistItem,
        playlist_request: &PlaylistRequest,
        revision: Option<&str>,
    ) -> Option<SeriesStreamProperties> {
        let path = format!("{}/{}/{}", self.playlist_api_series_info_path, pli.virtual_id, pli.provider_id);
        post_scoped::<&PlaylistRequest, XtreamSeriesInfoDoc>(&path, playlist_request, revision, Some(Encoding::Cbor))
            .await
            .map_or_else(
                |err| {
                    error!("{err}");
                    None
                },
                |response| response.as_ref().map(|doc| SeriesStreamProperties::from_info_doc(doc, pli.virtual_id)),
            )
    }

    pub async fn get_episode(
        &self,
        virtual_id: u32,
        playlist_request: &PlaylistRequest,
        revision: Option<&str>,
    ) -> Option<UiPlaylistItem> {
        let path = format!("{}/{virtual_id}", self.playlist_api_episode_info_path);
        post_scoped::<&PlaylistRequest, UiPlaylistItem>(&path, playlist_request, revision, None).await.unwrap_or_else(
            |err| {
                error!("{err}");
                None
            },
        )
    }

    pub async fn get_overrides(&self, scope: OverrideScopeDto, name: &str) -> Result<Option<OverrideFileDto>, Error> {
        let url = format!("{}?scope={}&name={}", self.overrides_path, scope, js_sys::encode_uri_component(name));
        request_get(&url, None, None).await
    }

    pub async fn get_override_item(
        &self,
        input: &str,
        kind: OverrideItemKind,
        id: &str,
        target_id: Option<u16>,
    ) -> Result<Option<OverrideProvenanceDto>, Error> {
        let kind_str = match kind {
            OverrideItemKind::Live => "live",
            OverrideItemKind::Vod => "vod",
            OverrideItemKind::Series => "series",
        };
        let mut url = format!(
            "{}?input={}&kind={}&id={}",
            self.overrides_item_path,
            js_sys::encode_uri_component(input),
            kind_str,
            js_sys::encode_uri_component(id),
        );
        if let Some(target_id) = target_id {
            url.push_str(&format!("&target_id={target_id}"));
        }
        request_get(&url, None, None).await
    }

    pub async fn save_overrides(&self, request: &OverrideSaveRequest) -> OverrideSaveResult {
        let outcome =
            request_post_with_error_body::<_, OverrideRevisionDto, serde_json::Value>(&self.overrides_path, request)
                .await;

        match outcome {
            Ok(Some(revision)) => OverrideSaveResult::Ok(revision),
            Ok(None) => {
                OverrideSaveResult::Err(Error::HttpResponse("Empty override save response".to_string()).to_string())
            }
            Err(failure) => {
                let WriteFailure { status, error, body, message } = failure;
                let message = error.map_or(message, |error| error.to_string());
                match status {
                    409 => body
                        .and_then(|body| serde_json::from_value::<OverrideConflictDto>(body).ok())
                        .map_or_else(|| OverrideSaveResult::Err(message.clone()), OverrideSaveResult::Conflict),
                    422 => body
                        .and_then(|body| serde_json::from_value::<OverrideFieldErrorsDto>(body).ok())
                        .map_or(OverrideSaveResult::Err(message), |errors| {
                            OverrideSaveResult::FieldErrors(errors.field_errors)
                        }),
                    _ => OverrideSaveResult::Err(message),
                }
            }
        }
    }

    pub async fn discard_overrides(
        &self,
        request: &OverrideDiscardRequest,
    ) -> Result<Option<OverrideRevisionDto>, Error> {
        request_post::<&OverrideDiscardRequest, OverrideRevisionDto>(&self.overrides_discard_path, request, None, None)
            .await
    }

    pub async fn search_epg(
        &self,
        query: &str,
        target_id: Option<u16>,
        input: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Vec<EpgSearchResultDto>, Error> {
        let mut params = Vec::new();
        params.push(format!("q={}", js_sys::encode_uri_component(query)));
        if let Some(target_id) = target_id {
            params.push(format!("target_id={target_id}"));
        } else if let Some(input) = input {
            params.push(format!("input={}", js_sys::encode_uri_component(input)));
        }
        if let Some(limit) = limit {
            params.push(format!("limit={limit}"));
        }
        let url = format!("{}?{}", self.epg_search_path, params.join("&"));
        let res: Result<Option<Vec<EpgSearchResultDto>>, Error> = request_get(&url, None, None).await;
        res.map(Option::unwrap_or_default)
    }

    pub async fn propose_epg(&self, request: &EpgProposalRequestDto) -> Result<EpgProposalsResponseDto, Error> {
        let res: Result<Option<EpgProposalsResponseDto>, Error> =
            request_post(&self.epg_proposals_path, &request, None, None).await;
        res.map(|opt| {
            opt.unwrap_or(EpgProposalsResponseDto { threshold: 0, proposals: Vec::new(), guide_truncated: false })
        })
    }

    pub async fn get_orphans(&self, input: Option<&str>) -> Result<Option<OverrideOrphansDto>, Error> {
        let mut url = self.overrides_orphans_path.clone();
        if let Some(input) = input {
            url.push_str(&format!("?input={}", js_sys::encode_uri_component(input)));
        }
        request_get(&url, None, None).await
    }

    pub fn group_order_url(&self, target: &str, cluster: TargetGroupCluster) -> String {
        format!(
            "{}?target={}&cluster={}",
            self.group_order_path,
            shared::utils::percent_encode_unreserved(target),
            cluster.as_str(),
        )
    }

    pub async fn get_group_order(
        &self,
        target: &str,
        cluster: TargetGroupCluster,
    ) -> Result<Option<TargetGroupOrderDto>, Error> {
        let url = self.group_order_url(target, cluster);
        request_get(&url, None, None).await
    }

    pub async fn save_group_order(&self, request: &TargetGroupOrderSaveRequest) -> GroupOrderSaveResult {
        match request_put_raw(&self.group_order_path, request).await {
            Ok(raw) => parse_group_order_save_response(&raw),
            Err(err) => GroupOrderSaveResult::Err(err.to_string()),
        }
    }

    pub fn channel_order_url(&self, target: &str, cluster: TargetGroupCluster, group: &str) -> String {
        format!(
            "{}?target={}&cluster={}&group={}",
            self.channel_order_path,
            shared::utils::percent_encode_unreserved(target),
            cluster.as_str(),
            shared::utils::percent_encode_unreserved(group),
        )
    }

    pub async fn get_channel_order(
        &self,
        target: &str,
        cluster: TargetGroupCluster,
        group: &str,
    ) -> Result<Option<ChannelOrderDto>, Error> {
        let url = self.channel_order_url(target, cluster, group);
        request_get(&url, None, None).await
    }

    pub async fn save_channel_order(&self, request: &ChannelOrderSaveRequest) -> ChannelOrderSaveResult {
        match request_put_raw(&self.channel_order_path, request).await {
            Ok(raw) => parse_channel_order_save_response(&raw),
            Err(err) => ChannelOrderSaveResult::Err(err.to_string()),
        }
    }
}

fn build_playlist_update_request(targets: &[&str]) -> PlaylistUpdateRequestDto {
    PlaylistUpdateRequestDto {
        targets: targets.iter().map(|target| (*target).to_string()).collect(),
        target_ids: None,
        input_refresh: None,
        ..PlaylistUpdateRequestDto::default()
    }
}

fn build_playlist_update_bulk_request() -> PlaylistUpdateRequestDto { PlaylistUpdateRequestDto::default() }

fn build_target_id_update_request(target_ids: &[u16]) -> Result<PlaylistUpdateRequestDto, Error> {
    if target_ids.is_empty() {
        return Err(Error::BadRequest("A target update requires at least one target ID".to_owned()));
    }
    Ok(PlaylistUpdateRequestDto {
        target_ids: Some(target_ids.iter().copied().collect::<indexmap::IndexSet<_>>().into_iter().collect()),
        ..PlaylistUpdateRequestDto::default()
    })
}

fn build_replacement_update_request(
    target_ids: &[u16],
    input_refresh: Option<InputRefreshOverride>,
) -> Result<PlaylistUpdateRequestDto, Error> {
    let mut request = build_target_id_update_request(target_ids)?;
    request.replace_target_contents = true;
    request.input_refresh = input_refresh;
    Ok(request)
}

fn build_manual_input_update_request(
    target_ids: &[u16],
    request: shared::model::InputUpdateRequest,
) -> PlaylistUpdateRequestDto {
    match request.action {
        shared::model::InputUpdateAction::Provider(policy) => {
            build_input_playlist_update_request(target_ids, InputRefreshOverride { input_id: request.input_id, policy })
        }
        shared::model::InputUpdateAction::Rescan | shared::model::InputUpdateAction::Rebuild => {
            PlaylistUpdateRequestDto {
                target_ids: Some(target_ids.to_vec()),
                input_action: Some(request),
                ..PlaylistUpdateRequestDto::default()
            }
        }
    }
}

fn build_input_playlist_update_request(
    target_ids: &[u16],
    input_refresh: InputRefreshOverride,
) -> PlaylistUpdateRequestDto {
    PlaylistUpdateRequestDto {
        targets: Vec::new(),
        target_ids: Some(target_ids.to_vec()),
        input_refresh: Some(input_refresh),
        ..PlaylistUpdateRequestDto::default()
    }
}

fn to_ui_playlist_groups(list: Vec<UiPlaylistItem>, xtream_cluster: XtreamCluster) -> Vec<Rc<UiPlaylistGroup>> {
    let mut groups = IndexMap::new();
    list.into_iter().for_each(|item| {
        let group_id = item.group.clone();
        let group = groups.entry(group_id).or_insert_with(|| UiPlaylistGroup {
            id: item.category_id,
            title: item.group.clone(),
            channels: vec![],
            xtream_cluster,
        });
        group.channels.push(Rc::new(item));
    });
    groups.into_iter().map(|(_, v)| Rc::new(v)).collect::<Vec<_>>()
}

#[cfg(test)]
mod tests {
    use super::{
        build_input_playlist_update_request, build_playlist_update_bulk_request, build_playlist_update_request,
    };
    use crate::model::{InputUpdateCapabilities, InputUpdateCapabilitiesExt};
    use shared::model::{ConfigInputDto, InputRefreshOverride, InputRefreshPolicy, InputType, XtreamCluster};

    #[test]
    fn playlist_update_request_batch_target_ids_exclude_input_overrides_and_global_scope() {
        let request = super::build_target_id_update_request(&[21, 9, 21]).unwrap();
        let wire = serde_json::to_value(request).unwrap();
        assert_eq!(wire["target_ids"], serde_json::json!([21, 9]));
        assert!(wire.get("input_action").is_none());
        assert!(wire.get("input_refresh").is_none());
        assert!(super::build_target_id_update_request(&[]).is_err());
    }

    #[test]
    fn playlist_update_action_rescan_sends_selected_ids_without_a_provider_policy() {
        let action =
            shared::model::InputUpdateRequest { input_id: 2, action: shared::model::InputUpdateAction::Rescan };
        let request = super::build_manual_input_update_request(&[20, 21], action);
        assert_eq!(request.target_ids, Some(vec![20, 21]));
        assert_eq!(request.input_action, Some(action));
        assert_eq!(request.input_refresh, None);
        assert_eq!(request.targets.len(), 0);
        assert_eq!(build_playlist_update_bulk_request().input_action, None);
    }

    #[test]
    fn playlist_update_view_action_capability_policies_reach_the_existing_id_scoped_request() {
        for input_type in [
            InputType::Xtream,
            InputType::Stalker,
            InputType::M3u,
            InputType::M3uBatch,
            InputType::XtreamBatch,
            InputType::StalkerBatch,
            InputType::Staged,
            InputType::Plex,
            InputType::Jellyfin,
            InputType::Silo,
            InputType::Emby,
        ] {
            let input = ConfigInputDto { id: 7, input_type, ..ConfigInputDto::default() };
            for &policy in InputUpdateCapabilities::for_input(&input).policies() {
                let request =
                    build_input_playlist_update_request(&[30, 20], InputRefreshOverride { input_id: input.id, policy });
                assert_eq!(request.targets.len(), 0);
                assert_eq!(request.target_ids, Some(vec![30, 20]));
                assert_eq!(request.input_refresh, Some(InputRefreshOverride { input_id: 7, policy }));
            }
        }
    }

    #[test]
    fn playlist_update_view_action_m3u_cache_refresh_contract_is_request_local() -> Result<(), serde_json::Error> {
        let input = ConfigInputDto { id: 7, input_type: InputType::M3u, ..ConfigInputDto::default() };
        let capabilities = InputUpdateCapabilities::for_input(&input);
        // Exercise the existing request contract consumed by the default input-cache path.
        // A later normal request (including another input) must not inherit refresh or force overrides.
        for (input_id, policy, cache, quality) in [
            (7, InputRefreshPolicy::NORMAL, "respect", "enforce"),
            (7, InputRefreshPolicy::REFRESH, "bypass", "enforce"),
            (7, InputRefreshPolicy::FORCE, "bypass", "bypass"),
            (8, InputRefreshPolicy::NORMAL, "respect", "enforce"),
            (7, InputRefreshPolicy::NORMAL, "respect", "enforce"),
        ] {
            assert!(capabilities.supports(policy));
            let request = build_input_playlist_update_request(&[30], InputRefreshOverride { input_id, policy });
            assert_eq!(
                serde_json::to_value(request)?,
                serde_json::json!({
                    "targets": [], "target_ids": [30],
                    "input_refresh": { "input_id": input_id, "policy": { "cache": cache, "quality": quality } }
                })
            );
            assert_eq!(policy.bypasses_cache(), cache == "bypass");
            assert_eq!(policy.bypasses_quality(), quality == "bypass");
        }
        Ok(())
    }

    #[test]
    fn playlist_update_bulk_request_is_independent_of_every_card_capability_and_selection() {
        for input_type in [
            InputType::Xtream,
            InputType::Stalker,
            InputType::M3u,
            InputType::M3uBatch,
            InputType::XtreamBatch,
            InputType::StalkerBatch,
            InputType::Staged,
            InputType::Library,
            InputType::Plex,
            InputType::Jellyfin,
            InputType::Silo,
            InputType::Emby,
        ] {
            for enabled in [true, false] {
                let input = ConfigInputDto { id: 7, input_type, enabled, ..ConfigInputDto::default() };
                for &policy in InputUpdateCapabilities::for_input(&input).policies() {
                    let card_request =
                        build_input_playlist_update_request(&[30], InputRefreshOverride { input_id: input.id, policy });
                    assert!(card_request.input_refresh.is_some());
                    assert_eq!(build_playlist_update_bulk_request(), Default::default());
                }
                // Bulk remains available as the normal server-selected all-targets request,
                // including when no single-input policy is offered by this capability.
                assert_eq!(build_playlist_update_bulk_request(), Default::default());
            }
        }
    }

    #[test]
    fn playlist_update_replacement_preserves_the_selected_policy() {
        for policy in [InputRefreshPolicy::NORMAL, InputRefreshPolicy::REFRESH, InputRefreshPolicy::FORCE] {
            let refresh = InputRefreshOverride { input_id: 7, policy };
            let request = super::build_replacement_update_request(&[30, 20], Some(refresh)).unwrap();
            assert!(request.replace_target_contents);
            assert_eq!(request.target_ids, Some(vec![30, 20]));
            assert_eq!(request.input_refresh, Some(refresh));
            assert_eq!(request.input_action, None);
        }
        let disabled_request = super::build_replacement_update_request(&[30, 20], None).unwrap();
        assert!(disabled_request.replace_target_contents);
        assert_eq!(disabled_request.target_ids, Some(vec![30, 20]));
        assert_eq!(disabled_request.input_refresh, None);
        assert_eq!(disabled_request.input_action, None);
        let wire = serde_json::to_value(&disabled_request).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({
                "targets": [],
                "target_ids": [30, 20],
                "replace_target_contents": true
            })
        );
    }

    #[test]
    fn playlist_update_action_request_keeps_target_ids_input_id_and_typed_policy() {
        let request = build_input_playlist_update_request(
            &[30, 20],
            InputRefreshOverride { input_id: 7, policy: InputRefreshPolicy::FORCE },
        );

        assert_eq!(request.targets.len(), 0);
        assert_eq!(request.target_ids, Some(vec![30, 20]));
        assert_eq!(
            request.input_refresh,
            Some(InputRefreshOverride { input_id: 7, policy: InputRefreshPolicy::FORCE })
        );
    }

    #[test]
    fn playlist_update_action_same_name_targets_create_distinct_id_only_requests() {
        for (selected_ids, expected_ids) in [(&[1][..], vec![1]), (&[4][..], vec![4]), (&[1, 4][..], vec![1, 4])] {
            let request = build_input_playlist_update_request(
                selected_ids,
                InputRefreshOverride { input_id: 7, policy: InputRefreshPolicy::NORMAL },
            );

            assert_eq!(request.targets.len(), 0);
            assert_eq!(request.target_ids, Some(expected_ids));
        }
    }

    #[test]
    fn playlist_update_action_legacy_bulk_request_keeps_target_names_without_ids() {
        let request = build_playlist_update_request(&["target-30", "target-20"]);

        assert_eq!(request.targets, vec!["target-30", "target-20"]);
        assert_eq!(request.target_ids, None);
        assert_eq!(request.input_refresh, None);
    }

    #[test]
    fn playlist_update_bulk_request_uses_normal_policy_and_complete_server_target_selection() {
        let request = build_playlist_update_bulk_request();

        assert_eq!(request.targets.len(), 0);
        assert_eq!(request.target_ids, None);
        assert_eq!(request.input_refresh, None);
    }

    #[test]
    fn unmapped_csv_url_constructs_expected_endpoint_path() {
        let url = super::PlaylistService::unmapped_csv_url_from_base("/", 42);
        assert_eq!(url, "/api/v1/playlist/analytics/42/unmapped.csv");
        let url_subpath = super::PlaylistService::unmapped_csv_url_from_base("/prefix/", 99);
        assert_eq!(url_subpath, "/prefix/api/v1/playlist/analytics/99/unmapped.csv");
    }

    #[test]
    fn catchup_without_epg_csv_url_constructs_expected_endpoint_path() {
        let url = super::PlaylistService::catchup_without_epg_csv_url_from_base("/", 42);
        assert_eq!(url, "/api/v1/playlist/analytics/42/catchup-without-epg.csv");
        let url_subpath = super::PlaylistService::catchup_without_epg_csv_url_from_base("/prefix/", 99);
        assert_eq!(url_subpath, "/prefix/api/v1/playlist/analytics/99/catchup-without-epg.csv");
    }

    #[test]
    fn override_urls_construct_expected_endpoint_paths() {
        let service = super::PlaylistService::from_base("/");
        assert_eq!(service.overrides_path, "/api/v1/playlist/overrides");
        assert_eq!(service.overrides_item_path, "/api/v1/playlist/overrides/item");
        assert_eq!(service.overrides_discard_path, "/api/v1/playlist/overrides/discard");
        assert_eq!(service.epg_search_path, "/api/v1/playlist/epg/search");
        assert_eq!(service.overrides_orphans_path, "/api/v1/playlist/overrides/orphans");
        assert_eq!(service.group_order_path, "/api/v1/playlist/group_order");
        assert_eq!(
            service.group_order_url("main target", shared::model::TargetGroupCluster::Vod),
            "/api/v1/playlist/group_order?target=main%20target&cluster=vod"
        );
    }

    #[test]
    fn parse_group_order_save_response_maps_ok_conflict_field_errors_and_failures() {
        use super::{parse_group_order_save_response, GroupOrderSaveResult};
        use crate::services::RawResponse;
        use shared::model::{FieldError, TargetGroupOrderSaveResponse};

        let raw = |status: u16, body: &str| RawResponse { status, body: body.to_string(), retry_after_secs: None };

        assert_eq!(
            parse_group_order_save_response(&raw(200, r#"{"groups":["A","B"],"pending":true}"#)),
            GroupOrderSaveResult::Ok(TargetGroupOrderSaveResponse {
                groups: vec!["A".to_string(), "B".to_string()],
                pending: true,
            })
        );
        assert_eq!(
            parse_group_order_save_response(&raw(409, r#"{"error":"source.yml changed"}"#)),
            GroupOrderSaveResult::Conflict("source.yml changed".to_string())
        );
        assert_eq!(
            parse_group_order_save_response(&raw(409, r#"{"error":"Unsupported sort layout"}"#)),
            GroupOrderSaveResult::Conflict("Unsupported sort layout".to_string())
        );
        assert_eq!(
            parse_group_order_save_response(&raw(409, r#"{"error":""}"#)),
            GroupOrderSaveResult::Conflict(String::new())
        );
        assert_eq!(parse_group_order_save_response(&raw(409, "")), GroupOrderSaveResult::Conflict(String::new()));
        assert_eq!(
            parse_group_order_save_response(&raw(
                422,
                r#"{"field_errors":[{"entry":"News","field":"groups","message_key":"error.duplicate_group_name"}]}"#
            )),
            GroupOrderSaveResult::FieldErrors(vec![
                FieldError::new("groups", "error.duplicate_group_name").with_entry("News"),
            ])
        );
        assert_eq!(
            parse_group_order_save_response(&raw(
                422,
                r#"{"field_errors":[{"entry":"Docs","field":"groups","message_key":"error.duplicate_group_name"}]}"#
            )),
            GroupOrderSaveResult::FieldErrors(vec![
                FieldError::new("groups", "error.duplicate_group_name").with_entry("Docs"),
            ])
        );
        assert_eq!(
            parse_group_order_save_response(&raw(500, r#"{"error":"boom"}"#)),
            GroupOrderSaveResult::Err("boom".to_string())
        );
        assert_eq!(parse_group_order_save_response(&raw(503, "")), GroupOrderSaveResult::Err("HTTP 503".to_string()));
    }

    #[test]
    fn playlist_content_urls_append_explorer_param_only_when_requested() {
        let service = super::PlaylistService::from_base("/");
        assert_eq!(service.playlist_content_url(XtreamCluster::Live, false), "/api/v1/playlist/live");
        assert_eq!(service.playlist_content_url(XtreamCluster::Live, true), "/api/v1/playlist/live?explorer=true");
        assert_eq!(service.playlist_content_url(XtreamCluster::Video, false), "/api/v1/playlist/vod");
        assert_eq!(service.playlist_content_url(XtreamCluster::Video, true), "/api/v1/playlist/vod?explorer=true");
        assert_eq!(service.playlist_content_url(XtreamCluster::Series, false), "/api/v1/playlist/series");
        assert_eq!(service.playlist_content_url(XtreamCluster::Series, true), "/api/v1/playlist/series?explorer=true");
    }
}
