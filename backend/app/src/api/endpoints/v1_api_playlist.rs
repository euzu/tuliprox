// Recording-source resolution moved into the recording subsystem so it no
// longer has to call back into `endpoints`.
use crate::api::{endpoints::extract_accept_header::ExtractAcceptHeader, model::AppState};
use axum::response::IntoResponse;
use shared::model::{PlaylistRequest, XtreamCluster};
use std::sync::Arc;

const PLAYLIST_UPDATE_STATUS_READ_CONCURRENCY: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::api) struct ResolvedRecordingSource {
    pub virtual_id: u32,
    pub input_name: String,
    pub title: String,
    /// Playlist group the item belongs to; blank groups are `None`.
    pub group: Option<String>,
    /// Series name shared by all episodes. Episodes carry it as their
    /// `name`, while `title` is the episode's own title.
    pub series_name: Option<String>,
    pub extension: Option<String>,
    pub downloadable: bool,
    pub provider_id: Option<String>,
    pub is_group: bool,
}

macro_rules! create_player_api_for_cluster {
    ($fn_name:ident, $cluster:expr) => {
        async fn $fn_name(
            ExtractAcceptHeader(accept): ExtractAcceptHeader,
            axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
            axum::extract::Query(query): axum::extract::Query<shared::model::PlaylistContentQuery>,
            headers: axum::http::HeaderMap,
            axum::extract::Json(playlist_req): axum::extract::Json<PlaylistRequest>,
        ) -> impl IntoResponse + Send {
            playlist_content(accept, &app_state, &headers, &playlist_req, $cluster, query.explorer)
                .await
                .into_response()
        }
    };
}

create_player_api_for_cluster!(playlist_content_live, XtreamCluster::Live);

create_player_api_for_cluster!(playlist_content_vod, XtreamCluster::Video);

create_player_api_for_cluster!(playlist_content_series, XtreamCluster::Series);

const FILTER_PREVIEW_DEFAULT_SAMPLES: u16 = 25;

const FILTER_PREVIEW_MAX_SAMPLES: u16 = 50;

#[cfg(test)]
mod epg_channel_candidate_tests;

#[cfg(test)]
mod tests;

mod analytics;
mod channel_order;
mod content;
mod custom_url;
mod epg;
pub(in crate::api) mod epg_inspect;
pub(in crate::api::endpoints) mod epg_status;
mod error;
mod filter_preview;
mod group_order;
pub(in crate::api::endpoints) mod inspect_common;
pub(in crate::api::endpoints) mod items;
mod overrides;
pub(in crate::api::endpoints) use overrides::{stored_item_keys, stored_item_state};
mod recording;
mod resources;
mod routes;
mod update;
mod webplayer;

#[cfg(test)]
use self::epg::load_epg_channels_for_input;
#[cfg(test)]
use self::epg::merge_epg_channels;
#[cfg(test)]
use self::recording::epg_channel_id_matches;
pub(crate) use self::recording::playlist_recording_stream;
#[cfg(test)]
use self::recording::select_epg_channel_candidate;
#[cfg(test)]
pub(crate) use self::recording::RecordingStreamQuery;
#[cfg(test)]
use self::recording::{recording_candidate, RecordingCandidateFields};
#[cfg(test)]
use self::resources::resolve_provider_url_for_request;
pub use self::routes::{
    v1_api_playlist_register_protected, v1_api_playlist_register_public, v1_api_playlist_register_with_permissions,
};
#[cfg(test)]
pub(in crate::api) use self::update::imdb_update_result_to_response;
#[cfg(test)]
use self::update::read_playlist_update_input_status;
use self::{
    analytics::{
        playlist_analytics, playlist_analytics_catchup_loss_csv, playlist_analytics_catchup_without_epg_csv,
        playlist_analytics_unmapped_csv,
    },
    channel_order::{playlist_channel_order, playlist_channel_order_save},
    content::{playlist_content, playlist_episode_item, playlist_series_info},
    epg::playlist_epg,
    epg_inspect::{get_target_epg_channel, query_target_epg_channels},
    filter_preview::playlist_filter_preview,
    group_order::{playlist_group_order, playlist_group_order_save},
    items::{list_playlist_sources, query_playlist_items},
    overrides::{
        playlist_epg_proposals, playlist_epg_search, playlist_override_item, playlist_overrides_discard,
        playlist_overrides_get, playlist_overrides_orphans, playlist_overrides_save,
    },
    resources::{
        create_config_input_for_m3u, create_config_input_for_xtream, playlist_resolve_url, playlist_resource,
        resolve_provider_url_with_input,
    },
    update::{imdb_update, playlist_update, playlist_update_status_protected, playlist_update_status_response},
    webplayer::{build_playlist_webplayer_url, playlist_webplayer, playlist_webplayer_stream},
};
pub(in crate::api) use self::{
    error::ManualUpdateEnqueueError,
    recording::{
        build_webplayer_recording_url, resolve_target_live_recording_source_by_epg_channel,
        resolve_target_recording_source,
    },
    update::{enqueue_manual_playlist_update, resolve_manual_playlist_update_targets},
};
#[cfg(test)]
use update::playlist_update_status;
