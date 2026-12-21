//! Typed client of the metadata queue routes (`/api/v1/metadata-queue`).
//!
//! Listing and counting take `PlaylistRead`; delete, ignore and pause
//! take `PlaylistWrite`. Entry ids are opaque and pass through unchanged.

use crate::{
    error::Error,
    services::{get_base_href, request_get, request_post, Encoding},
    utils::encoding_for_query,
};
use serde::de::DeserializeOwned;
use shared::{
    model::{
        MetadataQueueActionResultDto, MetadataQueueCountResponseDto, MetadataQueueFilterDto, MetadataQueueKindDto,
        MetadataQueueListQueryDto, MetadataQueueListResponseDto, MetadataQueuePauseDto, MetadataQueuePauseRequestDto,
        MetadataQueueSelectorDto,
    },
    utils::concat_path_leading_slash,
};

#[derive(Default)]
pub struct MetadataQueueService;

impl MetadataQueueService {
    fn collection_url_from_base(base_href: &str) -> String {
        concat_path_leading_slash(base_href.trim_end_matches('/'), "api/v1/metadata-queue")
    }

    fn url(segments: &[&str]) -> String {
        segments.iter().fold(Self::collection_url_from_base(&get_base_href()), |url, segment| {
            concat_path_leading_slash(&url, &encoding_for_query(segment))
        })
    }

    async fn get<T>(url: &str) -> Result<T, Error>
    where
        T: DeserializeOwned + 'static + std::fmt::Debug,
    {
        request_get::<T>(url, None, Some(Encoding::Json)).await?.ok_or(Error::NotFound)
    }

    /// One page of queue entries plus the queue statistics.
    pub async fn fetch_page(query: &MetadataQueueListQueryDto) -> Result<MetadataQueueListResponseDto, Error> {
        let params = Self::list_params(query);
        let joined = params
            .iter()
            .map(|(key, value)| format!("{}={}", encoding_for_query(key), encoding_for_query(value)))
            .collect::<Vec<_>>()
            .join("&");
        Self::get(&format!("{}?{joined}", Self::url(&[]))).await
    }

    /// Counts the selected entries still in the queue. A filter
    /// selector subtracts its exclusions on the server, so the count
    /// covers the whole query, not only the shown page.
    pub async fn count(selector: &MetadataQueueSelectorDto) -> Result<MetadataQueueCountResponseDto, Error> {
        request_post::<_, MetadataQueueCountResponseDto>(
            &Self::url(&["count"]),
            selector.clone(),
            None,
            Some(Encoding::Json),
        )
        .await?
        .ok_or(Error::NotFound)
    }

    /// Deletes the selected entries. Stale generations count as skipped.
    pub async fn delete(selector: &MetadataQueueSelectorDto) -> Result<MetadataQueueActionResultDto, Error> {
        request_post::<_, MetadataQueueActionResultDto>(
            &Self::url(&["delete"]),
            selector.clone(),
            None,
            Some(Encoding::Json),
        )
        .await?
        .ok_or(Error::NotFound)
    }

    /// Deletes the selected entries and suppresses their re-enqueue.
    pub async fn ignore(selector: &MetadataQueueSelectorDto) -> Result<MetadataQueueActionResultDto, Error> {
        request_post::<_, MetadataQueueActionResultDto>(
            &Self::url(&["ignore"]),
            selector.clone(),
            None,
            Some(Encoding::Json),
        )
        .await?
        .ok_or(Error::NotFound)
    }

    /// Pauses or resumes the queue globally, per type, or per input.
    pub async fn pause(request: &MetadataQueuePauseRequestDto) -> Result<MetadataQueuePauseDto, Error> {
        request_post::<_, MetadataQueuePauseDto>(&Self::url(&["pause"]), request.clone(), None, Some(Encoding::Json))
            .await?
            .ok_or(Error::NotFound)
    }

    /// The query parameters of one listing, in wire names.
    pub(crate) fn list_params(query: &MetadataQueueListQueryDto) -> Vec<(&'static str, String)> {
        let mut params = vec![("page", query.page.to_string()), ("pageSize", query.page_size.to_string())];
        push_filter_params(&mut params, &query.filter);
        params
    }
}

/// The filter parameters shared by the listing, in wire names.
pub(crate) fn push_filter_params(params: &mut Vec<(&'static str, String)>, filter: &MetadataQueueFilterDto) {
    if let Some(input) = filter.input.as_deref().filter(|input| !input.is_empty()) {
        params.push(("input", input.to_string()));
    }
    if let Some(entry_type) = filter.entry_type {
        params.push(("type", kind_wire_name(entry_type).to_string()));
    }
    if filter.tmdb {
        params.push(("tmdb", "true".to_string()));
    }
    if let Some(regex) = filter.regex.as_deref().filter(|regex| !regex.is_empty()) {
        params.push(("regex", regex.to_string()));
        params.push(("regexTarget", regex_target_wire_name(filter.regex_target).to_string()));
    }
}

/// The wire name of a queue kind.
pub fn kind_wire_name(kind: MetadataQueueKindDto) -> &'static str {
    match kind {
        MetadataQueueKindDto::ResolveVod => "resolve_vod",
        MetadataQueueKindDto::ResolveSeries => "resolve_series",
        MetadataQueueKindDto::ProbeLive => "probe_live",
        MetadataQueueKindDto::ProbeVod => "probe_vod",
        MetadataQueueKindDto::ProbeSeries => "probe_series",
        MetadataQueueKindDto::Sampling => "sampling",
    }
}

/// The queue kind behind a wire name.
pub fn kind_from_wire_name(name: &str) -> Option<MetadataQueueKindDto> {
    Some(match name {
        "resolve_vod" => MetadataQueueKindDto::ResolveVod,
        "resolve_series" => MetadataQueueKindDto::ResolveSeries,
        "probe_live" => MetadataQueueKindDto::ProbeLive,
        "probe_vod" => MetadataQueueKindDto::ProbeVod,
        "probe_series" => MetadataQueueKindDto::ProbeSeries,
        "sampling" => MetadataQueueKindDto::Sampling,
        _ => return None,
    })
}

/// The wire name of a regex target.
pub fn regex_target_wire_name(target: shared::model::MetadataQueueRegexTargetDto) -> &'static str {
    match target {
        shared::model::MetadataQueueRegexTargetDto::Title => "title",
        shared::model::MetadataQueueRegexTargetDto::Input => "input",
        shared::model::MetadataQueueRegexTargetDto::Group => "group",
    }
}

/// The regex target behind a wire name.
pub fn regex_target_from_wire_name(name: &str) -> Option<shared::model::MetadataQueueRegexTargetDto> {
    Some(match name {
        "title" => shared::model::MetadataQueueRegexTargetDto::Title,
        "input" => shared::model::MetadataQueueRegexTargetDto::Input,
        "group" => shared::model::MetadataQueueRegexTargetDto::Group,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::MetadataQueueRegexTargetDto;

    #[test]
    fn metadata_queue_collection_url_never_becomes_protocol_relative() {
        assert_eq!(MetadataQueueService::collection_url_from_base("/"), "/api/v1/metadata-queue");
        assert_eq!(MetadataQueueService::collection_url_from_base("/tuliprox/"), "/tuliprox/api/v1/metadata-queue");
    }

    #[test]
    fn metadata_queue_list_params_use_wire_names_and_skip_empty_filter() {
        let query = MetadataQueueListQueryDto {
            page: 2,
            page_size: 50,
            filter: MetadataQueueFilterDto {
                input: Some("input_a".to_string()),
                entry_type: Some(MetadataQueueKindDto::ProbeVod),
                tmdb: true,
                regex: Some("^Sport".to_string()),
                regex_target: MetadataQueueRegexTargetDto::Group,
            },
        };
        assert_eq!(
            MetadataQueueService::list_params(&query),
            vec![
                ("page", "2".to_string()),
                ("pageSize", "50".to_string()),
                ("input", "input_a".to_string()),
                ("type", "probe_vod".to_string()),
                ("tmdb", "true".to_string()),
                ("regex", "^Sport".to_string()),
                ("regexTarget", "group".to_string()),
            ]
        );

        let empty = MetadataQueueListQueryDto { page: 1, page_size: 25, filter: MetadataQueueFilterDto::default() };
        assert_eq!(
            MetadataQueueService::list_params(&empty),
            vec![("page", "1".to_string()), ("pageSize", "25".to_string())]
        );
    }
}
