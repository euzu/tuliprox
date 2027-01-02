use super::{channel::TvChannel, now_ms};
use shared::model::{
    TvChannelGuidePageDto, TvChannelRuntimeState, TvChannelStatusDto, TvGuideItemDto, TvNowPlayingDto,
    TvPlayoutItemKindDto,
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_channels::{supervisor::SupervisorRuntimeState, TvItemKind, TvVideoInfo, SLATE_TITLE};
use tuliprox_processing::processor::library::TvCatalogEntry;

pub(super) fn map_item_kind(kind: TvItemKind) -> TvPlayoutItemKindDto {
    match kind {
        TvItemKind::Scheduled => TvPlayoutItemKindDto::Scheduled,
        TvItemKind::Filler => TvPlayoutItemKindDto::Filler,
        TvItemKind::Slate => TvPlayoutItemKindDto::Slate,
    }
}

pub(super) fn resolve_item_title(
    item: &tuliprox_channels::TvPlayoutItem,
    videos: &HashMap<String, TvVideoInfo>,
) -> String {
    if item.kind == TvItemKind::Slate {
        return SLATE_TITLE.to_string();
    }
    videos.get(&item.candidate_id).map_or_else(|| item.candidate_id.clone(), |info| info.title.clone())
}

pub(super) fn slice_guide_items(
    items: &[tuliprox_channels::TvPlayoutItem],
    videos: &HashMap<String, TvVideoInfo>,
    live_now: u64,
    anchor_utc_ms: Option<u64>,
    window_hours: u64,
) -> Vec<TvGuideItemDto> {
    let window_ms = window_hours.saturating_mul(3_600_000);
    let window_start = anchor_utc_ms.unwrap_or(live_now);
    let window_end = window_start.saturating_add(window_ms);
    items
        .iter()
        .filter(|item| item.end_utc_ms() > window_start && item.start_utc_ms < window_end)
        .map(|item| TvGuideItemDto {
            title: resolve_item_title(item, videos),
            kind: map_item_kind(item.kind),
            start_utc_ms: item.start_utc_ms,
            stop_utc_ms: item.end_utc_ms(),
            duration_ms: item.duration_ms,
            is_current: item.start_utc_ms <= live_now && live_now < item.end_utc_ms(),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paginate_guide_items(
    channel_id: &str,
    channel_name: String,
    time_zone: Option<&str>,
    live_now: u64,
    window_hours: u64,
    offset: usize,
    limit: usize,
    since_utc_ms: Option<u64>,
    all_items: &[TvGuideItemDto],
) -> TvChannelGuidePageDto {
    let total = all_items.len();
    let start = match since_utc_ms {
        Some(since) => all_items.partition_point(|item| item.start_utc_ms < since),
        None => offset.min(total),
    };
    let end = start.saturating_add(limit).min(total);
    TvChannelGuidePageDto {
        channel_id: channel_id.to_string(),
        channel_name,
        time_zone: time_zone.map(str::to_string),
        now_utc_ms: live_now,
        window_hours,
        offset: start,
        limit,
        total,
        items: all_items[start..end].to_vec(),
    }
}

impl TvChannel {
    /// Ensures the playout is populated and returns a live status snapshot.
    pub async fn status_snapshot(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelStatusDto {
        let _ =
            self.ensure_playout(storage_dir, entries, videos, false, expected_generation, expected_directories).await;
        let (name, number, logo, viewers, pending_rebuild, runtime, now_playing) = {
            let inner = self.inner.lock().await;
            // Re-read clock after ensure_playout so a freshly built playout is not 1ms ahead of `now`.
            let eval_now = now.max(now_ms());
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let now_playing = inner.playout.as_ref().and_then(|playout| {
                let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.item_at(eval_now).map(|(item, offset)| TvNowPlayingDto {
                    title: resolve_item_title(item, &videos),
                    kind: map_item_kind(item.kind),
                    start_utc_ms: item.start_utc_ms,
                    duration_ms: item.duration_ms,
                    elapsed_ms: offset.min(item.duration_ms),
                })
            });
            (
                inner.channel.name.to_string(),
                inner.channel.number,
                inner.channel.logo.clone(),
                inner.viewers.len(),
                inner.pending_rebuild,
                inner.runtime.clone(),
                now_playing,
            )
        };
        let (state, error, restart_pending) = if let Some(runtime) = runtime {
            let status = runtime.status().await;
            let origin_ready =
                status.state == SupervisorRuntimeState::Running && !runtime.origin().records().await.is_empty();
            let mapped_state = match status.state {
                SupervisorRuntimeState::Idle => TvChannelRuntimeState::Idle,
                SupervisorRuntimeState::Starting => TvChannelRuntimeState::Starting,
                SupervisorRuntimeState::Running => {
                    if origin_ready {
                        TvChannelRuntimeState::Running
                    } else {
                        TvChannelRuntimeState::Starting
                    }
                }
                SupervisorRuntimeState::Error => TvChannelRuntimeState::Error,
            };
            (mapped_state, status.last_error, pending_rebuild || status.restart_requested)
        } else {
            (TvChannelRuntimeState::Idle, None, pending_rebuild)
        };
        TvChannelStatusDto {
            id: self.id.clone(),
            input_name: self.input_name.to_string(),
            name,
            number,
            logo: logo.as_deref().map(str::to_string),
            state,
            error,
            viewers,
            now_playing,
            restart_pending,
        }
    }

    /// Returns one page of upcoming playout items inside `[now, now + window_hours)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn guide_page(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        window_hours: u64,
        offset: usize,
        limit: usize,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelGuidePageDto {
        self.guide_page_anchored(
            storage_dir,
            entries,
            videos,
            now,
            window_hours,
            offset,
            limit,
            None,
            None,
            expected_generation,
            expected_directories,
        )
        .await
    }

    /// Returns one page of playout items anchored to `anchor_utc_ms` (default `live_now`)
    /// and optionally positioned at the first item with `start_utc_ms >= since_utc_ms`.
    #[allow(clippy::too_many_arguments)]
    pub async fn guide_page_anchored(
        &self,
        storage_dir: &str,
        entries: &[TvCatalogEntry],
        videos: &Arc<HashMap<String, TvVideoInfo>>,
        now: u64,
        window_hours: u64,
        offset: usize,
        limit: usize,
        anchor_utc_ms: Option<u64>,
        since_utc_ms: Option<u64>,
        expected_generation: u64,
        expected_directories: &[String],
    ) -> TvChannelGuidePageDto {
        let _ =
            self.ensure_playout(storage_dir, entries, videos, false, expected_generation, expected_directories).await;
        let (live_now, channel_name, time_zone, all_items) = {
            let inner = self.inner.lock().await;
            let live_now = now.max(now_ms());
            let videos = inner.shared_videos.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            let items = inner
                .playout
                .as_ref()
                .map(|playout| {
                    let guard = playout.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    slice_guide_items(guard.items(), &videos, live_now, anchor_utc_ms, window_hours)
                })
                .unwrap_or_default();
            (live_now, inner.channel.name.to_string(), inner.channel.time_zone.clone(), items)
        };
        paginate_guide_items(
            &self.id,
            channel_name,
            time_zone.as_deref(),
            live_now,
            window_hours,
            offset,
            limit,
            since_utc_ms,
            &all_items,
        )
    }
}
