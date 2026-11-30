//! Managed team channels: the team channel that carries the game's streams.
//!
//! A team's channel can exist in three shapes. With the `persistent` lifecycle it
//! is wanted every day; `in_season` wants it while a game starts inside the team
//! schedule lookahead; `game_days` wants it only while a game sits inside its
//! event-channel lifecycle window. A tuliprox managed channel needs a playback
//! URL, so a channel is only returned while a game is inside its window and one
//! of the event's streams was matched. Everything else is reported, never filled
//! with an invented URL: the guide channel and its programmes exist either way.

use super::{config::TeamLifecycle, epg::sorted_schedule};
use crate::{
    lifecycle::{
        assignment::template_duration_override,
        timing::{categorize_event_timing, event_in_progress, lifecycle_window, TimingSettings},
    },
    model::{Event, StatusState},
    state::plans::StoredMember,
    templates::model::Template,
};
use tuliprox_plugin_sdk::prelude::*;

/// The team's game inside its lifecycle window right now.
///
/// A cancelled game and a game the lifecycle timing excludes (final, postponed,
/// past or not yet open) is no candidate: a doubleheader whose first game is
/// final still manages the live second game. Among the candidates the game in
/// progress wins, else the next one to start.
#[must_use]
pub fn current_game<'a>(
    events: &'a [Event],
    team_id: &str,
    template: &Template,
    timing: &TimingSettings,
    now: i64,
) -> Option<&'a Event> {
    let duration = template_duration_override(template);
    let games: Vec<&Event> = sorted_schedule(events, team_id)
        .into_iter()
        .filter(|event| event.status.state != StatusState::Cancelled)
        .filter(|event| categorize_event_timing(event, duration, None, timing, now).is_none())
        .collect();
    games
        .iter()
        .copied()
        .find(|event| {
            let window = lifecycle_window(event, duration, None, timing);
            event_in_progress(
                Some(event.start_unix),
                Some(window.end_at_unix),
                Some(event.status.state),
                &event.sport,
                timing,
                now,
            )
        })
        .or_else(|| games.first().copied())
}

/// The next game that starts after `now`.
#[must_use]
pub fn next_game<'a>(events: &'a [Event], team_id: &str, now: i64) -> Option<&'a Event> {
    sorted_schedule(events, team_id).into_iter().find(|event| event.start_unix > now)
}

/// Whether a game starts within the schedule lookahead.
#[must_use]
pub fn in_season(events: &[Event], team_id: &str, now: i64, schedule_days: i64) -> bool {
    next_game(events, team_id, now)
        .is_some_and(|event| event.start_unix <= now.saturating_add(schedule_days.saturating_mul(86_400)))
}

/// The season state of a team, as the update fingerprint records it.
#[must_use]
pub fn season_label(
    events: &[Event],
    team_id: &str,
    template: &Template,
    timing: &TimingSettings,
    now: i64,
    schedule_days: i64,
) -> &'static str {
    if current_game(events, team_id, template, timing, now).is_some() {
        "game"
    } else if in_season(events, team_id, now, schedule_days) {
        "season"
    } else {
        "off"
    }
}

/// Why a managed team channel is not returned now.
///
/// The lifecycle names the rule that kept the channel away, so a report says
/// whether the season is over, the game window has not opened, or the game has
/// no matched stream yet.
#[must_use]
pub fn absence_reason(
    lifecycle: TeamLifecycle,
    events: &[Event],
    team_id: &str,
    schedule_days: i64,
    now: i64,
) -> String {
    let upcoming = next_game(events, team_id, now).map(|event| event.id.clone());
    match lifecycle {
        TeamLifecycle::Persistent => match upcoming {
            Some(event_id) => format!("no game in its lifecycle window (next game `{event_id}`)"),
            None => "no game in its lifecycle window".to_string(),
        },
        TeamLifecycle::GameDays => match upcoming {
            Some(event_id) => format!("no game in the lifecycle window (next game `{event_id}`)"),
            None => format!("no game in the next {schedule_days} days"),
        },
        TeamLifecycle::InSeason => {
            if in_season(events, team_id, now, schedule_days) {
                match upcoming {
                    Some(event_id) => format!("in season, but no game window is open (next game `{event_id}`)"),
                    None => "in season, but no game window is open".to_string(),
                }
            } else {
                format!("off-season: no game in the next {schedule_days} days")
            }
        }
    }
}

/// The managed channel carrying `member`, with the team's guide id.
#[must_use]
pub fn channel(name: &str, logo: &str, channel_id: &str, group: &str, member: &StoredMember) -> ManagedChannelV11 {
    ManagedChannelV11 {
        id: channel_id.to_string(),
        source_input: member.input.clone(),
        value: Channel {
            handle: 0,
            name: name.to_string(),
            title: String::new(),
            group: group.to_string(),
            url: member.url.clone(),
            epg_id: Some(channel_id.to_string()),
            logo: logo.to_string(),
            chno: None,
            item_type: ItemType::Live,
            cluster: Cluster::Live,
            input_name: member.input.clone(),
            input_stream_id: member.provider_stream_id.clone(),
            extra: Vec::new(),
        },
        failover_group: None,
    }
}
