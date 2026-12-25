//! Resolve a timeshift request to a movie from the same target, not to the live provider.
use super::xmltv_api::{get_epg_path_for_target_by_type, query_epg_channel_or_log};
use crate::{
    api::model::AppState,
    iptv::m3u::parse_xtream_start_minute,
    model::{vod_replay::ReplayStart, ConfigTarget, ProxyUserCredentials},
    repository::{replay_vod_movie, vod_replay_lookup, xtream_get_item_for_stream_id, ResolvedStreamTarget},
    utils::{parse_timeshift, EpgTimeShift},
};
use axum::http::StatusCode;
use chrono::{DateTime, NaiveDateTime, TimeZone};
use shared::model::{TargetType, XtreamCluster, XtreamPlaylistItem};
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
    action_path: &str,
    own_archive: Option<&str>,
) -> Result<Option<XtreamPlaylistItem>, StatusCode> {
    let Some(channels) = target.vod_catchup_channels() else {
        return Ok(None);
    };
    // A published favourite has its own bouquet identity. A member or an alias
    // without a playlist row borrows the group's published live entry instead.
    let parent_group = match resolved {
        ResolvedStreamTarget::Member { group, .. } => Some(group),
        ResolvedStreamTarget::Group(group) if published_live.is_none() => Some(group),
        _ => None,
    };
    let published;
    let live = if let Some(group) = parent_group {
        let Ok(item) = xtream_get_item_for_stream_id(
            group.group_vid.get(),
            &app.app_config,
            &app.playlists,
            target,
            Some(XtreamCluster::Live),
        )
        .await
        else {
            let is_catchup_id = |epg_id: Option<&str>| epg_id.is_some_and(|id| channels.for_playlist_id(id).is_some());
            let fail_closed = match resolved {
                ResolvedStreamTarget::Member { group, index } => {
                    group.members.get(*index).is_some_and(|member| is_catchup_id(member.epg_channel_id.as_deref()))
                }
                // Published group row is unknown for group/alias requests, so fall back to member IDs.
                // Limit: a group whose published guide ID is overridden to a vod_catchup ID that no
                // member carries falls back to the provider when its live row cannot be read.
                ResolvedStreamTarget::Group(_) | ResolvedStreamTarget::Item => {
                    group.members.iter().any(|member| is_catchup_id(member.epg_channel_id.as_deref()))
                }
            };
            if fail_closed {
                return Err(StatusCode::NOT_FOUND);
            }
            return Ok(None);
        };
        published = item;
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
    let lookup = vod_replay_lookup(&app.app_config, &app.playlists, target, user, live.virtual_id)
        .await
        .ok_or(StatusCode::NOT_FOUND)?;
    let (duration, start) = action_path.split_once('/').ok_or(StatusCode::BAD_REQUEST)?;
    if !duration.parse::<u32>().is_ok_and(|n| n > 0) {
        return Err(StatusCode::BAD_REQUEST);
    }
    // An own archive carries its start in UTC, so the repeated guide hour stays readable.
    let (start, shift) = match own_archive.and_then(|own| own.split_once('/').map(|(_, utc_start)| utc_start)) {
        Some(utc_start) => (utc_start, EpgTimeShift::None),
        None => (start, parse_timeshift(user.epg_timeshift.as_deref())),
    };
    let start = parse_replay_start(start, &shift).ok_or(StatusCode::BAD_REQUEST)?;
    let path = get_epg_path_for_target_by_type(&app.app_config.config.load(), target, TargetType::Xtream)
        .ok_or(StatusCode::NOT_FOUND)?;
    let guide = query_epg_channel_or_log(app, &path, &channel.guide_id).await.ok_or(StatusCode::NOT_FOUND)?;
    let days = match &live.additional_properties {
        Some(shared::model::StreamProperties::Live(live_props)) => live_props.effective_replay_days(channel.days),
        _ => channel.days,
    };
    replay_vod_movie(&lookup, &guide.programmes, start, days, chrono::Utc::now().timestamp())
        .await
        .map(Some)
        .map_err(|_| StatusCode::NOT_FOUND)
}

#[cfg(test)]
mod tests {
    use super::{parse_replay_start, parse_timeshift, EpgTimeShift, ReplayStart};

    #[test]
    fn vod_catchup_wall_clock_respects_dst_and_rejects_ambiguous_hours() {
        let madrid = parse_timeshift(Some("Europe/Madrid"));
        assert_eq!(parse_replay_start("2024-01-01 01:00:30", &madrid), Some(ReplayStart::Second(1_704_067_230)));
        assert_eq!(parse_replay_start("2024-03-31 02:30:00", &madrid), None);
        assert_eq!(parse_replay_start("2024-10-27:02-30", &madrid), None);
        assert_eq!(parse_replay_start("1729992600", &madrid), Some(ReplayStart::Second(1_729_992_600)));
        assert_eq!(
            parse_replay_start("2024-10-27:01-30", &EpgTimeShift::None),
            Some(ReplayStart::Minute(1_729_992_600)),
            "the same moment as UTC"
        );
    }
}
