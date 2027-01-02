mod channel;
mod guide;
mod playout;
mod registry;
mod viewers;
mod watch;

pub(super) use super::{
    channel::*, guide::*, playout::*, registry::*, runtime::*, test_support::*, viewers::*, watch::*, *,
};
pub(super) use crate::{
    api::model::AppState,
    model::{
        Config, ProxyUserCredentials, TvChannel as TvChannelConfig, TvInputConfig, TvMode, TvProfile, TvScheduleItem,
        TvStart,
    },
};
pub(super) use shared::model::{
    PlaylistItem, PlaylistItemHeader, TvChannelRuntimeState, TvIdle, TvOrder, TvResolution,
};
pub(super) use std::{collections::HashMap, path::Path, sync::Arc, time::Duration};
pub(super) use tuliprox_channels::{
    supervisor::SupervisorError, tv_channel_dir, ChannelSupervisor, HlsOrigin, TranscodeLimiter, TvCandidate,
    TvEpgInfo, TvItemKind, TvPlayout, HORIZON_REBUILD_THRESHOLD_MS,
};
pub(super) use tuliprox_processing::processor::library::{tv_schedule_specs, TvCatalogEntry};

pub(super) fn flood_channel() -> TvChannelConfig {
    TvChannelConfig {
        name: Arc::from("Prime"),
        schedule: vec![TvScheduleItem {
            filter: None,
            order: TvOrder::Chronological,
            mode: TvMode::Flood,
            start: TvStart::Dynamic,
            ..Default::default()
        }],
        idle: TvIdle::OnDemand,
        ..TvChannelConfig::default()
    }
}

pub(super) fn channel_1080() -> TvChannelConfig {
    TvChannelConfig {
        profile: Some(TvProfile { resolution: TvResolution::H1080, video_bitrate_kbps: 8000, audio_bitrate_kbps: 192 }),
        ..flood_channel()
    }
}

pub(super) fn fake_entry(id: &str, path: &str, duration_ms: u64) -> TvCatalogEntry {
    TvCatalogEntry {
        item: PlaylistItem {
            header: PlaylistItemHeader {
                title: Arc::from(id),
                name: Arc::from(id),
                url: format!("file://{path}").into(),
                ..PlaylistItemHeader::default()
            },
        },
        candidate: Arc::new(TvCandidate::new(
            id.to_string(),
            duration_ms,
            TvEpgInfo { title: id.to_string(), desc: None, icon: None },
        )),
    }
}

pub(super) fn test_state(temp: &Path) -> Arc<AppState> {
    let config = Config {
        storage_dir: temp.to_string_lossy().into_owned(),
        backup_dir: Some(temp.join("backup").to_string_lossy().into_owned()),
        ..Config::default()
    };
    crate::api::model::app_state::test_support::create_test_app_state(config)
}

pub(super) fn target_user() -> ProxyUserCredentials {
    let mut user = ProxyUserCredentials::default();
    user.username = "tv-viewer".to_string();
    user.password = "tv-pass".to_string();
    user
}

pub(super) async fn fake_channel(
    temp: &Path,
    seed_segments: usize,
) -> (Arc<AppState>, Arc<TvRegistry>, Arc<TvChannel>, Arc<FakeTvInstances>) {
    let state = test_state(temp);
    let instances = FakeTvInstances::new(temp.join("fake-origin"), seed_segments);
    let registry = Arc::new(TvRegistry::new(4));
    let channel =
        registry.register_fake_channel_for_test("test-tv::Prime", "test-tv", flood_channel(), &instances).await;
    (state, registry, channel, instances)
}

pub(super) fn facts<'a>(
    entries: &'a [TvCatalogEntry],
    storage: &'a str,
    token: &'a str,
    ttl: Duration,
    wait: Duration,
) -> TvWatchFacts<'a> {
    TvWatchFacts {
        config_generation: 0,
        directories: Vec::new(),
        entries,
        videos: Arc::new(video_infos(entries)),
        limiter: TranscodeLimiter::new(4),
        storage_dir: storage,
        session_token: token,
        viewer_ttl: ttl,
        wait,
    }
}

/// Watch facts with the channel generation snapshotted now, as
/// a registry watch that fetched its catalog after the last
/// config change carries.
pub(super) async fn facts_at<'a>(
    channel: &Arc<TvChannel>,
    entries: &'a [TvCatalogEntry],
    storage: &'a str,
    token: &'a str,
    ttl: Duration,
    wait: Duration,
) -> TvWatchFacts<'a> {
    let mut facts = facts(entries, storage, token, ttl, wait);
    facts.config_generation = channel.config_generation_snapshot().await;
    facts.directories = channel.recorded_directories().await;
    facts
}

pub(super) async fn boundary(
    channel: &Arc<TvChannel>,
    candidate_id: &str,
    offset_ms: u64,
) -> Result<(), SupervisorError> {
    let generation = channel.inner.lock().await.runtime_generation;
    channel.on_item_boundary_for(generation, candidate_id, offset_ms).await
}

/// Bounds a test handshake wait so a regression fails fast
/// instead of hanging the suite.
pub(super) async fn bounded<F: std::future::Future>(future: F) -> F::Output {
    tokio::time::timeout(Duration::from_secs(30), future).await.expect("timed out waiting for a tv test step")
}

pub(super) fn movie_entries(count: usize) -> Vec<TvCatalogEntry> {
    (0..count)
        .map(|index| fake_entry(&format!("movie-{index}"), &format!("/media/movie-{index}.mp4"), 600_000))
        .collect()
}

pub(super) async fn guide_titles(
    channel: &Arc<TvChannel>,
    storage: &str,
    entries: &[TvCatalogEntry],
    limit: usize,
) -> Vec<String> {
    channel
        .guide_page(
            storage,
            entries,
            &Arc::new(video_infos(entries)),
            now_ms(),
            2,
            0,
            limit,
            channel.config_generation_snapshot().await,
            &[],
        )
        .await
        .items
        .into_iter()
        .map(|item| item.title)
        .collect()
}

pub(super) fn sources_with(channel: TvChannelConfig) -> Arc<tuliprox_core::model::SourcesConfig> {
    Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(crate::model::ConfigInput {
            name: Arc::from("test-tv"),
            input_type: shared::model::InputType::TvChannel,
            enabled: true,
            channels: Some(TvInputConfig { channels: vec![channel] }),
            ..crate::model::ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    })
}

pub(super) fn sources_with_dirs(directories: &[&str]) -> Arc<tuliprox_core::model::SourcesConfig> {
    Arc::new(tuliprox_core::model::SourcesConfig {
        inputs: vec![Arc::new(crate::model::ConfigInput {
            name: Arc::from("test-tv"),
            input_type: shared::model::InputType::TvChannel,
            enabled: true,
            directories: directories.iter().map(|dir| Arc::from(*dir)).collect(),
            channels: Some(TvInputConfig { channels: vec![flood_channel()] }),
            ..crate::model::ConfigInput::default()
        })],
        ..tuliprox_core::model::SourcesConfig::default()
    })
}
