use super::{
    epg_update::{epg_source_test, epg_update, playlist_source_status},
    get_target_epg_channel, imdb_update, list_playlist_sources, playlist_analytics, playlist_analytics_unmapped_csv,
    playlist_content_live, playlist_content_series, playlist_content_vod, playlist_epg, playlist_epg_search,
    playlist_episode_item, playlist_filter_preview, playlist_group_order, playlist_group_order_save,
    playlist_override_item, playlist_overrides_discard, playlist_overrides_get, playlist_overrides_orphans,
    playlist_overrides_save, playlist_recording_stream, playlist_resolve_url, playlist_resource, playlist_series_info,
    playlist_update, playlist_update_status_protected, playlist_update_status_response, playlist_webplayer_stream,
    query_playlist_items, query_target_epg_channels,
};
use crate::api::{
    auth_middleware::permission_layer,
    endpoints::{epg_grid_api, xmltv_api::stream_epg_api},
    model::AppState,
};
use axum::Router;
use shared::model::permission::Permission;
use std::sync::Arc;

pub fn v1_api_playlist_register_protected(router: Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router
        .route("/playlist/resolve_url", axum::routing::post(playlist_resolve_url))
        .route("/playlist/update", axum::routing::post(playlist_update))
        .route("/imdb/update", axum::routing::get(imdb_update))
        .route("/playlist/update/status", axum::routing::get(playlist_update_status_response))
        .route("/playlist/analytics", axum::routing::get(playlist_analytics))
        .route("/playlist/analytics/{target_id}/unmapped.csv", axum::routing::get(playlist_analytics_unmapped_csv))
        .route("/playlist/epg", axum::routing::post(playlist_epg))
        .route("/playlist/epg/stream", axum::routing::post(stream_epg_api))
        .route("/playlist/epg/groups", axum::routing::post(epg_grid_api::playlist_epg_groups))
        .route("/playlist/epg/grid", axum::routing::post(epg_grid_api::playlist_epg_grid))
        .route("/playlist/sources", axum::routing::get(list_playlist_sources))
        .route("/playlist/items", axum::routing::get(query_playlist_items))
        .route("/playlist/epg/channels", axum::routing::get(query_target_epg_channels))
        .route("/playlist/epg/channel", axum::routing::get(get_target_epg_channel))
        .route("/playlist/live", axum::routing::post(playlist_content_live))
        .route("/playlist/vod", axum::routing::post(playlist_content_vod))
        .route("/playlist/series", axum::routing::post(playlist_content_series))
        .route("/playlist/series_info/{virtual_id}/{provider_id}", axum::routing::post(playlist_series_info))
        .route("/playlist/series/episode/{virtual_id}", axum::routing::post(playlist_episode_item))
        .route("/playlist/filter/preview", axum::routing::post(playlist_filter_preview))
        // The override Explorer is part of the playlist API, so it is mounted here as well: without
        // this, the endpoints answer 404 when authentication is disabled.
        .route("/playlist/overrides", axum::routing::get(playlist_overrides_get).post(playlist_overrides_save))
        .route("/playlist/overrides/item", axum::routing::get(playlist_override_item))
        .route("/playlist/overrides/orphans", axum::routing::get(playlist_overrides_orphans))
        .route("/playlist/overrides/discard", axum::routing::post(playlist_overrides_discard))
        .route("/playlist/epg/search", axum::routing::get(playlist_epg_search))
        // The Explorer group order belongs to the Playlist Explorer as well; without this mount the
        // endpoints answer 404 when authentication is disabled.
        .route("/playlist/group_order", axum::routing::get(playlist_group_order).put(playlist_group_order_save))
        .route("/playlist/source_status", axum::routing::get(playlist_source_status))
        .route("/epg/update", axum::routing::post(epg_update))
        .route("/epg/source/test", axum::routing::post(epg_source_test))
}

pub fn v1_api_playlist_register_public(router: Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router
        .route("/playlist/resource/{resource}", axum::routing::get(playlist_resource))
        .route(
            "/playlist/webplayer/{token}/{target_id}/{cluster}/{stream_id}",
            axum::routing::get(playlist_webplayer_stream),
        )
        .route("/playlist/recording/{token}/{cluster}/{virtual_id}", axum::routing::get(playlist_recording_stream))
}

pub fn v1_api_playlist_register_with_permissions(
    router: Router<Arc<AppState>>,
    app_state: &Arc<AppState>,
) -> axum::Router<Arc<AppState>> {
    let read_routes = Router::new()
        .route("/analytics", axum::routing::get(playlist_analytics))
        .route("/analytics/{target_id}/unmapped.csv", axum::routing::get(playlist_analytics_unmapped_csv))
        .route("/sources", axum::routing::get(list_playlist_sources))
        .route("/items", axum::routing::get(query_playlist_items))
        .route("/epg/channels", axum::routing::get(query_target_epg_channels))
        .route("/epg/channel", axum::routing::get(get_target_epg_channel))
        .route("/live", axum::routing::post(playlist_content_live))
        .route("/vod", axum::routing::post(playlist_content_vod))
        .route("/series", axum::routing::post(playlist_content_series))
        .route("/resolve_url", axum::routing::post(playlist_resolve_url))
        .route("/series_info/{virtual_id}/{provider_id}", axum::routing::post(playlist_series_info))
        .route("/series/episode/{virtual_id}", axum::routing::post(playlist_episode_item))
        .route("/filter/preview", axum::routing::post(playlist_filter_preview))
        .route("/overrides", axum::routing::get(playlist_overrides_get))
        .route("/overrides/item", axum::routing::get(playlist_override_item))
        .route("/overrides/orphans", axum::routing::get(playlist_overrides_orphans))
        .route("/epg/search", axum::routing::get(playlist_epg_search))
        .route("/group_order", axum::routing::get(playlist_group_order))
        .layer(permission_layer!(app_state, Permission::PlaylistRead));

    let write_routes = Router::new()
        .route("/update", axum::routing::post(playlist_update))
        .route("/overrides", axum::routing::post(playlist_overrides_save))
        .route("/overrides/discard", axum::routing::post(playlist_overrides_discard))
        .layer(permission_layer!(app_state, Permission::PlaylistWrite));

    // The group order is written to source.yml, so it needs the source permission, not the
    // playlist permission.
    let source_write_routes = Router::new()
        .route("/group_order", axum::routing::put(playlist_group_order_save))
        .layer(permission_layer!(app_state, Permission::SourceWrite));

    let epg_routes = Router::new()
        .route("/epg", axum::routing::post(playlist_epg))
        .route("/epg/stream", axum::routing::post(stream_epg_api))
        .route("/epg/groups", axum::routing::post(epg_grid_api::playlist_epg_groups))
        .route("/epg/grid", axum::routing::post(epg_grid_api::playlist_epg_grid))
        .layer(permission_layer!(app_state, Permission::EpgRead));

    let playlist_routes = router.nest(
        "/playlist",
        read_routes
            .merge(write_routes)
            .merge(source_write_routes)
            .merge(epg_routes)
            .route("/update/status", axum::routing::get(playlist_update_status_protected)),
    );

    let imdb_write = Router::new()
        .route("/imdb/update", axum::routing::get(imdb_update))
        .layer(permission_layer!(app_state, Permission::PlaylistWrite));

    // Source health describes inputs and EPG sources, so it needs the source permission.
    let source_status = Router::new()
        .route("/playlist/source_status", axum::routing::get(playlist_source_status))
        .layer(permission_layer!(app_state, Permission::SourceRead));
    let epg_update_routes = Router::new()
        .route("/epg/update", axum::routing::post(epg_update))
        .layer(permission_layer!(app_state, Permission::PlaylistWrite));
    // Testing fetches an arbitrary URL from this host, so it is limited to source editors.
    let epg_source_test_routes = Router::new()
        .route("/epg/source/test", axum::routing::post(epg_source_test))
        .layer(permission_layer!(app_state, Permission::SourceWrite));

    playlist_routes.merge(imdb_write).merge(source_status).merge(epg_update_routes).merge(epg_source_test_routes)
}
