//! Authentication, visibility and record loading for the Stremio addon API.
//!
//! Every request is authorized by the token in the URL path. A record is
//! visible only when the cluster, item type, bouquet, content filter and
//! catalogue source rules of the caller all allow it.

use super::{empty_response, StremioType};
use crate::{
    api::{
        api_utils::throttled_token_lookup,
        endpoints::{
            hls_api::user_allows_entry_filter, me_catalog_api::target_skips_cluster,
            v1_api_playlist::items::StoredPlaylistRecord,
        },
        model::AppState,
    },
    auth::Fingerprint,
    model::{ConfigTarget, ProxyUserCredentials, StremioTargetOutput},
    repository::{
        iter_raw_m3u_target_playlist, iter_raw_xtream_target_playlist, load_target_playlist_item,
        m3u_get_item_for_stream_id, user_get_bouquet_filter, xtream_get_item_for_stream_id, LoadedTargetPlaylistItem,
        UserBouquetFilter,
    },
};
use axum::{http::StatusCode, response::Response};
use futures::StreamExt;
use shared::{
    error::TuliproxError,
    model::{M3uPlaylistItem, StreamProperties, TargetType, XtreamCluster, XtreamPlaylistItem},
};
use std::sync::Arc;
use tuliprox_core::model::VodCatalogueSources;

/// The authorized caller, its target and the resolved backing view.
#[derive(Clone)]
pub struct StremioContext {
    pub user: Arc<ProxyUserCredentials>,
    pub target: Arc<ConfigTarget>,
    pub stremio: StremioTargetOutput,
    pub source_view: TargetType,
}

/// Authorizes one Stremio request. Failures never reveal whether the target exists.
#[allow(clippy::result_large_err)]
pub async fn authorize_stremio(
    app_state: &Arc<AppState>,
    fingerprint: &Fingerprint,
    token: &str,
    target_name: &str,
) -> Result<StremioContext, Response> {
    let auth_status = app_state.app_config.get_auth_error_status();
    if token.trim().is_empty() {
        return Err(empty_response(auth_status));
    }
    let found = throttled_token_lookup(app_state, fingerprint, token, || {
        app_state.app_config.get_target_for_user_by_token(token)
    });
    let (user, target) = match found {
        Ok(found) => found,
        Err(err) => {
            let mut response = err.into_player_response(auth_status);
            super::apply_private_headers(&mut response);
            return Err(response);
        }
    };
    if target.name != target_name {
        return Err(empty_response(auth_status));
    }
    if user.permission_denied(&app_state.app_config) {
        return Err(empty_response(auth_status));
    }
    let user = match app_state.try_check_network_access(&user, fingerprint) {
        Ok(user) => user,
        Err(err) => {
            let mut response = err.into_player_response(auth_status);
            super::apply_private_headers(&mut response);
            return Err(response);
        }
    };
    let Some(stremio) = target.get_stremio_output().cloned() else {
        return Err(empty_response(StatusCode::NOT_FOUND));
    };
    let Some(source_view) = target.stremio_source_view() else {
        return Err(empty_response(StatusCode::NOT_FOUND));
    };
    Ok(StremioContext { user, target, stremio, source_view })
}

/// Visibility rules of one cluster for the caller.
pub struct StremioAccess {
    pub user: Arc<ProxyUserCredentials>,
    pub source_view: TargetType,
    target_skips: bool,
    groups: Option<UserBouquetFilter>,
    vod_sources: Option<VodCatalogueSources>,
}

impl StremioAccess {
    pub async fn new(app_state: &AppState, ctx: &StremioContext, cluster: XtreamCluster) -> Self {
        let (bouquet_target, bouquet_cluster) = match ctx.source_view {
            TargetType::M3u => (TargetType::M3u, XtreamCluster::Live),
            _ => (TargetType::Xtream, cluster),
        };
        Self {
            user: Arc::clone(&ctx.user),
            source_view: ctx.source_view,
            target_skips: target_skips_cluster(app_state, &ctx.target.name, cluster),
            groups: user_get_bouquet_filter(&app_state.app_config, &ctx.user.username, bouquet_target, bouquet_cluster)
                .await,
            vod_sources: (ctx.source_view == TargetType::Xtream && cluster == XtreamCluster::Video)
                .then(|| app_state.app_config.vod_catalogue_sources(&ctx.target.name)),
        }
    }

    pub fn cluster_allowed(&self, cluster: XtreamCluster) -> bool {
        !self.target_skips && self.user.allows_cluster(cluster)
    }

    /// Whether `record` of `kind` may be seen by the caller.
    pub fn record_visible<R>(&self, record: &R, kind: StremioType) -> bool
    where
        R: StoredPlaylistRecord,
        for<'a> shared::model::PlaylistItem: From<&'a R>,
    {
        if !self.cluster_allowed(kind.cluster()) {
            return false;
        }
        let item_type = record.item_type();
        if !kind.accepts(item_type) || !self.user.allows_item_type(item_type) {
            return false;
        }
        if self.groups.as_ref().is_some_and(|groups| !groups.allows(record.group())) {
            return false;
        }
        if self.source_view == TargetType::Xtream
            && kind.cluster() == XtreamCluster::Video
            && self.vod_sources.as_ref().is_some_and(|sources| sources.owner_of(record.input_name()).is_none())
        {
            return false;
        }
        self.user.t_filter.is_none() || user_allows_entry_filter(&self.user, record)
    }
}

/// One stored record, in the representation of the backing view.
#[derive(Clone)]
pub enum StremioRecord {
    Xtream(XtreamPlaylistItem),
    M3u(M3uPlaylistItem),
}

/// Borrowed view of one stored record.
#[derive(Clone, Copy)]
pub enum StremioRecordRef<'a> {
    Xtream(&'a XtreamPlaylistItem),
    M3u(&'a M3uPlaylistItem),
}

impl<'a> StremioRecordRef<'a> {
    pub fn virtual_id(&self) -> u32 {
        match self {
            Self::Xtream(item) => item.virtual_id(),
            Self::M3u(item) => item.virtual_id(),
        }
    }

    pub fn name(&self) -> &'a str {
        match self {
            Self::Xtream(item) => item.name(),
            Self::M3u(item) => item.name(),
        }
    }

    pub fn title(&self) -> &'a str {
        let (title, name) = match self {
            Self::Xtream(item) => (item.title(), item.name()),
            Self::M3u(item) => (item.title(), item.name()),
        };
        if title.trim().is_empty() {
            name
        } else {
            title
        }
    }

    pub fn group(&self) -> &'a str {
        match self {
            Self::Xtream(item) => item.group(),
            Self::M3u(item) => item.group(),
        }
    }

    pub fn logo(&self) -> &'a str {
        match self {
            Self::Xtream(item) => item.logo(),
            Self::M3u(item) => item.logo(),
        }
    }

    pub fn logo_small(&self) -> &'a str {
        match self {
            Self::Xtream(item) => item.logo_small(),
            Self::M3u(item) => item.logo_small(),
        }
    }

    pub fn epg_channel_id(&self) -> Option<&'a str> {
        match self {
            Self::Xtream(item) => item.epg_channel_id(),
            Self::M3u(item) => item.epg_channel_id(),
        }
    }

    pub fn properties(&self) -> Option<&'a StreamProperties> {
        match self {
            Self::Xtream(item) => item.additional_properties(),
            Self::M3u(item) => item.additional_properties(),
        }
    }

    pub fn visible(&self, access: &StremioAccess, kind: StremioType) -> bool {
        match self {
            Self::Xtream(item) => access.record_visible(*item, kind),
            Self::M3u(item) => access.record_visible(*item, kind),
        }
    }
}

impl StremioRecord {
    pub fn view(&self) -> StremioRecordRef<'_> {
        match self {
            Self::Xtream(item) => StremioRecordRef::Xtream(item),
            Self::M3u(item) => StremioRecordRef::M3u(item),
        }
    }

    pub fn virtual_id(&self) -> u32 { self.view().virtual_id() }

    pub fn to_xtream_item(&self) -> XtreamPlaylistItem {
        match self {
            Self::Xtream(item) => item.clone(),
            Self::M3u(item) => XtreamPlaylistItem::from(&shared::model::PlaylistItem::from(item)),
        }
    }
}

/// Walks the records of one cluster in playlist order. `visit` returns
/// `false` to stop the walk. The memory cache of the backing view is used
/// when present, otherwise the target B+Tree files are streamed.
pub async fn scan_records<V>(
    app_state: &AppState,
    ctx: &StremioContext,
    cluster: XtreamCluster,
    mut visit: V,
) -> Result<(), TuliproxError>
where
    V: FnMut(StremioRecordRef<'_>) -> bool,
{
    {
        let playlists = app_state.playlists.data.read().await;
        if let Some(storage) = playlists.get(ctx.target.name.as_str()) {
            match ctx.source_view {
                TargetType::Xtream => {
                    if let Some(xtream_storage) = &storage.xtream {
                        let (tree, order) = xtream_storage.get_cluster(cluster);
                        if order.is_empty() {
                            for (_, record) in tree {
                                if !visit(StremioRecordRef::Xtream(record)) {
                                    break;
                                }
                            }
                        } else {
                            for (_, key) in order {
                                if let Some(record) = tree.query(key) {
                                    if !visit(StremioRecordRef::Xtream(record)) {
                                        break;
                                    }
                                }
                            }
                        }
                        return Ok(());
                    }
                }
                _ => {
                    if let Some(tree) = &storage.m3u {
                        let mut keys: Vec<(u32, u32)> =
                            tree.iter().map(|(key, record)| (record.source_ordinal, *key)).collect();
                        keys.sort_unstable();
                        for (_, key) in &keys {
                            if let Some(record) = tree.query(key) {
                                if record.item_type().is_cluster(cluster) && !visit(StremioRecordRef::M3u(record)) {
                                    break;
                                }
                            }
                        }
                        return Ok(());
                    }
                }
            }
        }
    }
    match ctx.source_view {
        TargetType::Xtream => {
            if let Some(mut records) =
                iter_raw_xtream_target_playlist(&app_state.app_config, &ctx.target, cluster).await
            {
                while let Some(entry) = records.next().await {
                    let record = entry?;
                    if !visit(StremioRecordRef::Xtream(&record)) {
                        break;
                    }
                }
            }
        }
        _ => {
            if let Some(mut records) =
                iter_raw_m3u_target_playlist(&app_state.app_config, &ctx.target, Some(cluster)).await
            {
                while let Some(entry) = records.next().await {
                    let record = entry?;
                    if !visit(StremioRecordRef::M3u(&record)) {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn memory_record(
    app_state: &AppState,
    ctx: &StremioContext,
    virtual_id: u32,
    cluster: XtreamCluster,
) -> Option<StremioRecord> {
    let playlists = app_state.playlists.data.read().await;
    let storage = playlists.get(ctx.target.name.as_str())?;
    match ctx.source_view {
        TargetType::Xtream => {
            let xtream_storage = storage.xtream.as_ref()?;
            let (tree, _) = xtream_storage.get_cluster(cluster);
            tree.query(&virtual_id).map(|record| StremioRecord::Xtream(record.clone()))
        }
        _ => storage.m3u.as_ref()?.query(&virtual_id).map(|record| StremioRecord::M3u(record.clone())),
    }
}

/// Loads one record from the backing view, from the memory cache or the B+Tree stores.
pub async fn load_record(
    app_state: &AppState,
    ctx: &StremioContext,
    virtual_id: u32,
    cluster: XtreamCluster,
) -> Option<StremioRecord> {
    if let Some(record) = memory_record(app_state, ctx, virtual_id, cluster).await {
        return Some(record);
    }
    match ctx.source_view {
        TargetType::Xtream => {
            if let Ok(item) = xtream_get_item_for_stream_id(
                virtual_id,
                &app_state.app_config,
                &app_state.playlists,
                &ctx.target,
                Some(cluster),
            )
            .await
            {
                return Some(StremioRecord::Xtream(item));
            }
        }
        _ => {
            if let Ok(item) =
                m3u_get_item_for_stream_id(virtual_id, &app_state.app_config, &app_state.playlists, &ctx.target).await
            {
                return Some(StremioRecord::M3u(item));
            }
        }
    }
    match load_target_playlist_item(virtual_id, &app_state.app_config, &app_state.playlists, &ctx.target, Some(cluster))
        .await
    {
        Some(LoadedTargetPlaylistItem::Xtream(item)) if ctx.source_view == TargetType::Xtream => {
            Some(StremioRecord::Xtream(item))
        }
        Some(LoadedTargetPlaylistItem::M3u(item)) if ctx.source_view != TargetType::Xtream => {
            Some(StremioRecord::M3u(item))
        }
        _ => None,
    }
}

/// Loads one record and checks the full visibility rules of `kind`.
pub async fn load_visible_record(
    app_state: &AppState,
    ctx: &StremioContext,
    virtual_id: u32,
    kind: StremioType,
) -> Option<StremioRecord> {
    let record = load_record(app_state, ctx, virtual_id, kind.cluster()).await?;
    let access = StremioAccess::new(app_state, ctx, kind.cluster()).await;
    record.view().visible(&access, kind).then_some(record)
}
