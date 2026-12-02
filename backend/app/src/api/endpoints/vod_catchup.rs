//! Resolve a timeshift request to a movie from the same target, not to the live provider.
use super::xmltv_api::get_epg_path_for_target_by_type;
use crate::{
    api::model::AppState,
    iptv::m3u::parse_xtream_start_minute,
    model::{vod_replay::ReplayStart, ConfigTarget, ProxyUserCredentials},
    repository::{
        epg_query_channel_by_storage_key, xtream_get_item_for_stream_id, ChannelReplay, PublishedXtreamLiveGuide,
        ResolvedStreamTarget,
    },
    utils::{parse_timeshift, EpgTimeShift},
};
use axum::http::StatusCode;
use chrono::{DateTime, NaiveDateTime, TimeZone};
use shared::model::{TargetType, VirtualId, XtreamCluster, XtreamPlaylistItem};
use std::sync::Arc;

fn parse_replay_start(start: &str, display_shift: &EpgTimeShift) -> Option<ReplayStart> {
    if let Ok(ts) = start.parse::<i64>() {
        return DateTime::from_timestamp(ts, 0).map(|_| ReplayStart::Second(ts));
    }
    let (local, has_seconds) = if let Ok(dt) = NaiveDateTime::parse_from_str(start, "%Y-%m-%d %H:%M:%S") {
        (dt, true)
    } else {
        (parse_xtream_start_minute(start)?, false)
    };
    let utc = match display_shift {
        EpgTimeShift::None => local.and_utc().timestamp(),
        EpgTimeShift::Fixed(m) => local.and_utc().timestamp() - i64::from(*m) * 60,
        // A repeated or skipped wall-clock hour needs the numeric epoch to disambiguate it.
        EpgTimeShift::TimeZone(tz) => tz.from_local_datetime(&local).single()?.timestamp(),
    };
    Some(if has_seconds { ReplayStart::Second(utc) } else { ReplayStart::Minute(utc) })
}

/// `Ok(None)` leaves the request with the provider. A configured replay that cannot
/// be served is an error, not a reason to ask the live provider for a different archive.
pub(super) async fn resolve_timeshift_movie(
    app: &Arc<AppState>,
    target: &ConfigTarget,
    user: &ProxyUserCredentials,
    published_live: Option<&XtreamPlaylistItem>,
    resolved: &ResolvedStreamTarget,
    requested_vid: VirtualId,
    action_path: &str,
) -> Result<Option<XtreamPlaylistItem>, StatusCode> {
    if target.vod_catchup_channels().is_none() {
        return Ok(None);
    }
    // A published favourite has its own bouquet identity. A member or an alias
    // without a playlist row borrows the group's published live entry instead.
    let parent = match resolved {
        ResolvedStreamTarget::Member { group, .. } => Some((group, group.group_vid)),
        ResolvedStreamTarget::Group(group) if published_live.is_none() => Some((group, requested_vid)),
        _ => None,
    };
    let published;
    let live = if let Some((group, entry_vid)) = parent {
        published = match xtream_get_item_for_stream_id(
            group.group_vid.get(),
            &app.app_config,
            &app.playlists,
            target,
            Some(XtreamCluster::Live),
        )
        .await
        {
            Ok(row) => row,
            // The archive mode belongs to the group. The entry VID proves only that this
            // access path was published; neither fact can stand in for a user's content filter.
            Err(_) if user.t_filter.is_none() => {
                let guide = app
                    .playlists
                    .failover_groups
                    .published_xtream_live_guide(&app.app_config, &app.playlists, &target.name, group, entry_vid)
                    .await;
                return match guide {
                    Some(PublishedXtreamLiveGuide::WithoutId) => Ok(None),
                    Some(PublishedXtreamLiveGuide::Id(id)) if target.vod_catchup_channel(&id).is_none() => Ok(None),
                    _ => Err(StatusCode::NOT_FOUND),
                };
            }
            Err(_) => return Err(StatusCode::NOT_FOUND),
        };
        &published
    } else if let Some(live) = published_live {
        live
    } else {
        return Ok(None);
    };
    let Some(channel) =
        live.epg_channel_id.as_ref().filter(|_| live.item_type.is_live()).and_then(|id| target.vod_catchup_channel(id))
    else {
        return Ok(None);
    };

    let block_vid = resolved.group().map_or(live.virtual_id, |group| group.group_vid);
    if app.active_users.is_user_blocked_for_stream(&user.username, block_vid).await {
        return Err(StatusCode::BAD_REQUEST);
    }
    let replay = ChannelReplay::for_live_channel(&app.app_config, &app.playlists, target, user, live.virtual_id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let (duration, start) = action_path.split_once('/').ok_or(StatusCode::BAD_REQUEST)?;
    if !duration.parse::<u32>().is_ok_and(|n| n > 0) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let start =
        parse_replay_start(start, &parse_timeshift(user.epg_timeshift.as_deref())).ok_or(StatusCode::BAD_REQUEST)?;
    let path = get_epg_path_for_target_by_type(&app.app_config.config.load(), target, TargetType::Xtream)
        .ok_or(StatusCode::NOT_FOUND)?;
    let guide = epg_query_channel_by_storage_key(&app.app_config.file_locks, &path, &channel.guide_id)
        .await
        .map_err(|err| {
            log::error!("{err}");
            StatusCode::NOT_FOUND
        })?
        .ok_or(StatusCode::NOT_FOUND)?;
    replay
        .replay_movie(&guide.programmes, start, channel.days, chrono::Utc::now().timestamp())
        .await
        .map(Some)
        .map_err(|_| StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::{parse_replay_start, parse_timeshift, ReplayStart};

    #[test]
    fn vod_catchup_wall_clock_respects_dst_and_rejects_ambiguous_hours() {
        let madrid = parse_timeshift(Some("Europe/Madrid"));
        assert_eq!(parse_replay_start("2024-01-01 01:00:30", &madrid), Some(ReplayStart::Second(1_704_067_230)));
        assert_eq!(parse_replay_start("2024-03-31 02:30:00", &madrid), None);
        assert_eq!(parse_replay_start("2024-10-27:02-30", &madrid), None);
        assert_eq!(parse_replay_start("1729992600", &madrid), Some(ReplayStart::Second(1_729_992_600)));
    }
}
