//! Watches the in-memory proxy users for expiry and sends `user.expiring`
//! and `user.expired` once per (target, username, `exp_date`) pair, plus the
//! optional daily expiry summary.
//!
//! Notes live in `{storage_dir}/user_expiry_notices.json`, saved atomically
//! (tmp file plus rename, like `xtream_expiry_state.json`) before the events
//! go out, so a restart never repeats a message. A missing or damaged file
//! starts empty with one warning; playback and startup are unaffected.

use super::expirations::build_expiry_summary;
use crate::api::{model::AppState, tasks::build_expirations};
use chrono::{Local, NaiveDate, TimeZone, Timelike};
use log::warn;
use shared::{
    error::TuliproxError,
    model::{EventMessage, ExpirySummaryEvent, ProxyUserStatus, UserExpiryEvent, UserExpiryState as UserExpiryKind},
    utils::unix_ts_to_str_with_format,
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{ConfigInput, TargetUser};

const CHECK_INTERVAL: Duration = Duration::from_mins(10);
const DAY_SECS: i64 = 86_400;
/// The event bus holds ten events per listener. A pause between two of them lets the notification bridge keep up when
/// many users expire at once.
const EVENT_PAUSE: Duration = Duration::from_millis(50);
const STATE_FILE: &str = "user_expiry_notices.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct UserRecord {
    target: String,
    username: String,
    exp_date: i64,
    #[serde(default)]
    expiring_sent: bool,
    #[serde(default)]
    expired_sent: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct UserExpiryState {
    records: Vec<UserRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_summary_date: Option<String>,
}

impl UserExpiryState {
    /// Drop the notes of users that have no date any more or a changed one. A
    /// missing user keeps the note until a day after the date, so a user list
    /// that is empty for a moment repeats nothing. Returns whether anything
    /// changed.
    fn prune(&mut self, current: &HashMap<(String, String), Option<i64>>, now_secs: i64) -> bool {
        let before = self.records.len();
        self.records.retain(|record| {
            current
                .get(&(record.target.clone(), record.username.clone()))
                .map_or(record.exp_date > now_secs.saturating_sub(DAY_SECS), |exp_date| {
                    *exp_date == Some(record.exp_date)
                })
        });
        self.records.len() != before
    }

    fn record(&mut self, target: &str, username: &str, exp_date: i64) -> Option<&mut UserRecord> {
        let position = self
            .records
            .iter()
            .position(|record| record.target == target && record.username == username && record.exp_date == exp_date);
        if let Some(position) = position {
            return self.records.get_mut(position);
        }
        self.records.push(UserRecord {
            target: target.to_string(),
            username: username.to_string(),
            exp_date,
            expiring_sent: false,
            expired_sent: false,
        });
        self.records.last_mut()
    }
}

pub fn exec_user_expiry_sync(app_state: &Arc<AppState>, cancel: &CancellationToken) {
    let app_state = Arc::clone(app_state);
    let cancel = cancel.clone();
    tokio::spawn(async move {
        let mut path = PathBuf::new();
        let mut state = UserExpiryState::default();
        loop {
            let scheduled = tick(&app_state, &mut state, &mut path).await;
            let wait = next_wait(Local::now().num_seconds_from_midnight(), scheduled);
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(wait) => {},
            }
        }
    });
}

/// The time until the next pass. A summary time before the next regular pass gets its own, otherwise one shortly
/// before midnight would be missed.
fn next_wait(second_of_day: u32, summary_minutes: Option<u16>) -> Duration {
    summary_minutes
        .and_then(|minutes| (u32::from(minutes) * 60).checked_sub(second_of_day))
        .filter(|seconds| *seconds > 0)
        .map_or(CHECK_INTERVAL, |seconds| Duration::from_secs(u64::from(seconds)).min(CHECK_INTERVAL))
}

/// One pass. Returns the minute of the day the summary is set to.
async fn tick(app_state: &Arc<AppState>, state: &mut UserExpiryState, path: &mut PathBuf) -> Option<u16> {
    let config = app_state.app_config.config.load_full();
    let current_path = Path::new(&config.storage_dir).join(STATE_FILE);
    let mut carried = false;
    if current_path != *path {
        *path = current_path;
        carried = !load_state(path, state).await && *state != UserExpiryState::default();
    }
    let warn_days = config.expiry_warn_days();
    let summary = config
        .messaging
        .as_ref()
        .map(tuliprox_core::model::MessagingConfig::expiry_config)
        .and_then(|expiry| expiry.daily_summary_minutes().map(|minutes| (minutes, expiry.summary_days)));
    let sources = app_state.app_config.sources.load_full();
    let api_proxy = app_state.app_config.api_proxy.load_full();
    let users: &[TargetUser] = api_proxy.as_ref().map_or(&[], |proxy| &proxy.user);

    let local = Local::now();
    let now = local.timestamp();
    let moment = Moment {
        secs: now,
        offset_at: local_offset_secs,
        date: local.date_naive(),
        minutes: u16::try_from(local.hour() * 60 + local.minute()).unwrap_or(0),
    };

    let backup = state.clone();
    let (events, changed) = plan_tick(state, &sources.inputs, users, &moment, warn_days, summary);
    if changed || carried {
        // Save before emitting: a restart between the two must not repeat
        // a message. When the save fails the tick is rolled back and the
        // next one retries instead of losing the notes.
        if let Err(err) = save_state(path, state).await {
            warn!("Failed to persist user expiry state: {err}");
            *state = backup;
            if carried {
                path.clear();
            }
            return summary.map(|(minutes, _)| minutes);
        }
    }
    for event in events {
        app_state.event_manager.send_event(event);
        tokio::time::sleep(EVENT_PAUSE).await;
    }
    summary.map(|(minutes, _)| minutes)
}

/// The time of one pass, as the clock on the wall shows it.
struct Moment {
    secs: i64,
    offset_at: fn(i64) -> i64,
    date: NaiveDate,
    minutes: u16,
}

fn local_offset_secs(secs: i64) -> i64 {
    Local.timestamp_opt(secs, 0).single().map_or(0, |time| i64::from(time.offset().local_minus_utc()))
}

/// Whether a summary went out for this day. A clock set back over midnight sees a note of tomorrow, that day counts
/// too. A note further ahead comes from a wrong clock and must not silence the summary.
fn summary_sent(last: Option<&str>, today: NaiveDate) -> bool {
    last.and_then(|last| last.parse::<NaiveDate>().ok())
        .is_some_and(|last| last == today || Some(last) == today.succ_opt())
}

/// One planning pass over the users in memory. Pure over its inputs: the
/// caller supplies the moment, so tests need no clock. Mutates `state`, returns the events to emit and whether the
/// state changed.
fn plan_tick(
    state: &mut UserExpiryState,
    inputs: &[Arc<ConfigInput>],
    users: &[TargetUser],
    moment: &Moment,
    warn_days: u32,
    summary: Option<(u16, u32)>,
) -> (Vec<EventMessage>, bool) {
    let now_secs = moment.secs;
    let current: HashMap<(String, String), Option<i64>> = users
        .iter()
        .flat_map(|target_user| {
            target_user.credentials.iter().map(move |credentials| {
                ((target_user.target.clone(), credentials.username.clone()), credentials.exp_date)
            })
        })
        .collect();
    let mut changed = state.prune(&current, now_secs);

    let warn_secs = i64::from(warn_days).saturating_mul(DAY_SECS);
    let mut events = Vec::new();
    for target_user in users {
        for credentials in &target_user.credentials {
            let Some(exp_date) = credentials.exp_date else { continue };
            if matches!(
                credentials.status,
                Some(ProxyUserStatus::Banned | ProxyUserStatus::Disabled | ProxyUserStatus::Pending)
            ) {
                continue;
            }
            if exp_date > now_secs {
                if exp_date <= now_secs.saturating_add(warn_secs) {
                    if let Some(record) = state.record(&target_user.target, &credentials.username, exp_date) {
                        if !record.expiring_sent {
                            record.expiring_sent = true;
                            changed = true;
                            events.push(EventMessage::UserExpiry(expiring_event(
                                &target_user.target,
                                &credentials.username,
                                exp_date,
                            )));
                        }
                    }
                }
            } else if let Some(record) = state.record(&target_user.target, &credentials.username, exp_date) {
                if !record.expired_sent {
                    record.expired_sent = true;
                    changed = true;
                    // A fresh expiry is told, and an older one when the user
                    // was announced before. Any other is noted silently, so
                    // an update never floods anybody.
                    if record.expiring_sent || now_secs.saturating_sub(exp_date) <= DAY_SECS {
                        events.push(EventMessage::UserExpiry(expired_event(
                            &target_user.target,
                            &credentials.username,
                            exp_date,
                        )));
                    }
                }
            }
        }
    }

    if let Some((scheduled_minutes, summary_days)) = summary {
        if moment.minutes >= scheduled_minutes && !summary_sent(state.last_summary_date.as_deref(), moment.date) {
            let entries = build_expirations(inputs, users, now_secs, summary_days);
            if !entries.is_empty() {
                let summary: ExpirySummaryEvent = build_expiry_summary(&entries, now_secs, moment.offset_at);
                state.last_summary_date = Some(moment.date.to_string());
                changed = true;
                events.push(EventMessage::AccountExpirySummary(summary));
            }
        }
    }

    (events, changed)
}

fn expiring_event(target: &str, username: &str, exp_date: i64) -> UserExpiryEvent {
    let formatted = unix_ts_to_str_with_format(exp_date, "%Y-%m-%d %H:%M:%S").unwrap_or_default();
    UserExpiryEvent {
        state: UserExpiryKind::Expiring,
        username: username.to_string(),
        target: target.to_string(),
        expires_at: exp_date,
        message: format!("User {username} on target {target} expires {formatted}"),
    }
}

fn expired_event(target: &str, username: &str, exp_date: i64) -> UserExpiryEvent {
    UserExpiryEvent {
        state: UserExpiryKind::Expired,
        username: username.to_string(),
        target: target.to_string(),
        expires_at: exp_date,
        message: format!("User {username} on target {target} is expired"),
    }
}

/// Reads the notes at `path`. Without a file there the notes in memory stay, so a changed `storage_dir` repeats
/// nothing. Returns whether the file was read.
async fn load_state(path: &Path, state: &mut UserExpiryState) -> bool {
    match load_state_from_path(path).await {
        Ok(Some(loaded)) => {
            *state = loaded;
            true
        }
        Ok(None) => false,
        Err(err) => {
            warn!("Ignoring unreadable user expiry state: {err}");
            false
        }
    }
}

async fn load_state_from_path(path: &Path) -> Result<Option<UserExpiryState>, TuliproxError> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|err| TuliproxError::ConfigInput(format!("Invalid user expiry state: {err}"))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(TuliproxError::Io(format!("Failed to read user expiry state: {err}"))),
    }
}

async fn save_state(path: &Path, state: &UserExpiryState) -> Result<(), TuliproxError> {
    let parent = path.parent().ok_or_else(|| {
        TuliproxError::ConfigInput(format!("User expiry state path has no parent: {}", path.display()))
    })?;
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|err| TuliproxError::Io(format!("Failed to create user expiry state directory: {err}")))?;
    let content = serde_json::to_vec(state)
        .map_err(|err| TuliproxError::ConfigInput(format!("Failed to serialize user expiry state: {err}")))?;
    tuliprox_core::utils::atomic_json_store::write_json_atomic(path, &content)
        .await
        .map_err(|err| TuliproxError::Io(format!("Failed to write user expiry state: {err}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EventKind, UserExpiryState as StateKind};
    use std::sync::Arc;
    use tuliprox_core::model::ProxyUserCredentials;

    const NOW: i64 = 1_700_000_000;
    const DAY: i64 = 86_400;
    const NO_EVENTS: [EventKind; 0] = [];
    const NO_NOTES: [UserRecord; 0] = [];

    fn user(username: &str, exp_date: Option<i64>, status: Option<ProxyUserStatus>) -> TargetUser {
        let dto = shared::model::ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            exp_date,
            status,
            ..shared::model::ProxyUserCredentialsDto::default()
        };
        TargetUser { target: "tv".to_string(), credentials: vec![Arc::new(ProxyUserCredentials::from(&dto))] }
    }

    fn provider_input(exp_date: i64) -> Arc<ConfigInput> {
        Arc::new(ConfigInput {
            name: Arc::from("input"),
            enabled: true,
            exp_date: Some(exp_date),
            ..ConfigInput::default()
        })
    }

    fn at(secs: i64, date: &str, minutes: u16) -> Moment {
        Moment { secs, offset_at: |_| 0, date: date.parse().unwrap(), minutes }
    }

    fn kinds(events: &[EventMessage]) -> Vec<EventKind> { events.iter().map(EventMessage::kind).collect() }

    #[test]
    fn expiring_fires_once_per_date() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + 2 * DAY), None)];
        let (events, changed) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert!(changed);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);
        let EventMessage::UserExpiry(event) = &events[0] else { panic!("user expiry event") };
        assert_eq!(event.state, StateKind::Expiring);
        assert_eq!(event.username, "alice");
        assert_eq!(event.target, "tv");
        assert_eq!(event.expires_at, NOW + 2 * DAY);
        assert_eq!(event.message, "User alice on target tv expires 2023-11-16 22:13:20");

        let (events, changed) = plan_tick(&mut state, &[], &users, &at(NOW + 3_600, "2023-11-14", 60), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        assert!(!changed);
    }

    #[test]
    fn warn_window_bounds_are_exact() {
        let mut state = UserExpiryState::default();
        let at_bound = vec![user("alice", Some(NOW + 3 * DAY), None)];
        let (events, _) = plan_tick(&mut state, &[], &at_bound, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);

        let mut state = UserExpiryState::default();
        let beyond = vec![user("alice", Some(NOW + 3 * DAY + 1), None)];
        let (events, changed) = plan_tick(&mut state, &[], &beyond, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        assert!(!changed);
        assert_eq!(state.records, NO_NOTES);
    }

    #[test]
    fn expiry_at_now_is_expired_once() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW), None)];
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpired]);
        let EventMessage::UserExpiry(event) = &events[0] else { panic!("user expiry event") };
        assert_eq!(event.message, "User alice on target tv is expired");
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW + 3_600, "2023-11-14", 60), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
    }

    #[test]
    fn stale_expiry_is_noted_silently() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW - 2 * DAY), None)];
        let (events, changed) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert!(events.is_empty(), "older than a day must not flood");
        assert!(changed, "the silent note is persisted");
        assert_eq!(state.records.len(), 1);
        assert!(state.records[0].expired_sent);
        assert!(!state.records[0].expiring_sent);

        // Exactly a day old still tells.
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW - DAY), None)];
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpired]);

        // One second older does not.
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW - DAY - 1), None)];
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
    }

    #[test]
    fn renewal_and_a_removed_date_reset_the_note() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + DAY), None)];
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);

        // Renewed ten days out: quiet again, old note gone.
        let renewed = vec![user("alice", Some(NOW + 10 * DAY), None)];
        let (events, _) = plan_tick(&mut state, &[], &renewed, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        assert_eq!(state.records, NO_NOTES);
        let (events, _) = plan_tick(&mut state, &[], &renewed, &at(NOW + 9 * DAY, "2023-11-23", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);

        // No date any more: the note is pruned too.
        let nodate = vec![user("alice", None, None)];
        let (_, changed) = plan_tick(&mut state, &[], &nodate, &at(NOW + 9 * DAY, "2023-11-23", 0), 3, None);
        assert!(changed);
        assert_eq!(state.records, NO_NOTES);
    }

    #[test]
    fn skipped_statuses_never_fire_or_record() {
        for status in [ProxyUserStatus::Banned, ProxyUserStatus::Disabled, ProxyUserStatus::Pending] {
            let mut state = UserExpiryState::default();
            let users = vec![user("alice", Some(NOW + DAY), Some(status))];
            let (events, changed) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
            assert!(events.is_empty(), "{status:?}");
            assert!(!changed, "{status:?}");
            assert!(state.records.is_empty(), "{status:?}");
        }
    }

    #[test]
    fn clock_moving_back_and_forth_does_not_repeat_a_stage() {
        let expiry = NOW + DAY;
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(expiry), None)];

        let (events, _) = plan_tick(&mut state, &[], &users, &at(expiry - 3_600, "2023-11-15", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);
        let (events, _) = plan_tick(&mut state, &[], &users, &at(expiry + 3_600, "2023-11-16", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpired]);
        // Clock back before the expiry, then forward again: silence.
        let (events, _) = plan_tick(&mut state, &[], &users, &at(expiry - 3_600, "2023-11-15", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        let (events, _) = plan_tick(&mut state, &[], &users, &at(expiry + 7_200, "2023-11-16", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
    }

    #[test]
    fn a_wider_warn_days_tells_earlier() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + 5 * DAY), None)];
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 7, None);
        assert_eq!(kinds(&events), [EventKind::UserExpiring]);
    }

    #[tokio::test]
    async fn state_round_trips_and_a_restart_does_not_repeat() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(STATE_FILE);
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + DAY), None)];
        let (_, changed) = plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        assert!(changed);
        save_state(&path, &state).await.expect("save");
        assert!(path.exists());
        assert!(!path.with_extension("json.tmp").exists());

        let mut loaded = load_state_from_path(&path).await.expect("load").expect("saved notes");
        assert_eq!(loaded, state);
        let (events, changed) = plan_tick(&mut loaded, &[], &users, &at(NOW + 3_600, "2023-11-14", 60), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        assert!(!changed);
    }

    #[tokio::test]
    async fn missing_and_damaged_state_start_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing.json");
        assert_eq!(load_state_from_path(&missing).await.expect("missing is fine"), None);

        let damaged = dir.path().join(STATE_FILE);
        tokio::fs::write(&damaged, b"not json").await.expect("write");
        assert!(load_state_from_path(&damaged).await.is_err());

        // Without a readable file the notes in memory stay.
        let noted = UserExpiryState { last_summary_date: Some("2023-11-14".to_string()), ..UserExpiryState::default() };
        for path in [&missing, &damaged] {
            let mut state = noted.clone();
            assert!(!load_state(path, &mut state).await);
            assert_eq!(state, noted);
        }
    }

    #[test]
    fn summary_off_before_time_and_empty_list_stay_quiet() {
        let inputs = vec![provider_input(NOW + DAY)];
        let mut state = UserExpiryState::default();
        // Off.
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 600), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);
        // Before the scheduled time.
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 479), 3, Some((480, 7)));
        assert_eq!(kinds(&events), NO_EVENTS);
        assert_eq!(state.last_summary_date, None);
        // Empty list at the time: nothing, and the day is not consumed.
        let (events, _) = plan_tick(&mut state, &[], &[], &at(NOW, "2023-11-14", 480), 3, Some((480, 7)));
        assert_eq!(kinds(&events), NO_EVENTS);
        assert_eq!(state.last_summary_date, None);
    }

    #[test]
    fn summary_fires_once_per_day_and_again_next_day() {
        let inputs = vec![provider_input(NOW + DAY)];
        let mut state = UserExpiryState::default();

        // A late start: the first tick is already past the time.
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 700), 3, Some((480, 7)));
        assert_eq!(kinds(&events), [EventKind::AccountExpirySummary]);
        let EventMessage::AccountExpirySummary(summary) = &events[0] else { panic!("summary event") };
        assert_eq!(summary.total, 1);
        assert_eq!(summary.providers.len(), 1);
        assert_eq!(summary.providers[0].name, "input");
        assert_eq!(summary.message, "input (input): 2023-11-15, in 1 day");
        assert_eq!(state.last_summary_date.as_deref(), Some("2023-11-14"));

        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW + 3_600, "2023-11-14", 701), 3, Some((480, 7)));
        assert_eq!(kinds(&events), NO_EVENTS);

        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW + DAY, "2023-11-15", 480), 3, Some((480, 7)));
        assert_eq!(kinds(&events), [EventKind::AccountExpirySummary]);
        assert_eq!(state.last_summary_date.as_deref(), Some("2023-11-15"));
    }

    #[test]
    fn a_summary_time_before_the_next_pass_gets_its_own() {
        let regular = CHECK_INTERVAL;
        assert_eq!(next_wait(0, None), regular);
        assert_eq!(next_wait(23 * 3_600 + 55 * 60, Some(1_439)), Duration::from_mins(4));
        assert_eq!(next_wait(1_439 * 60, Some(1_439)), regular, "due now, the pass has just run");
        assert_eq!(next_wait(1_439 * 60 + 5, Some(1_439)), regular);
        assert_eq!(next_wait(0, Some(480)), regular, "still far away");
    }

    #[test]
    fn an_announced_user_is_told_after_a_long_stop() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + DAY), None)];
        plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW + 5 * DAY, "2023-11-19", 0), 3, None);
        assert_eq!(kinds(&events), [EventKind::UserExpired]);
    }

    #[test]
    fn a_clock_set_back_over_midnight_repeats_no_summary() {
        let inputs = vec![provider_input(NOW + DAY)];
        let mut state =
            UserExpiryState { last_summary_date: Some("2023-11-14".to_string()), ..UserExpiryState::default() };
        for (date, sent) in [("2023-11-13", false), ("2023-11-14", false), ("2023-11-15", true)] {
            let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, date, 700), 3, Some((480, 7)));
            assert_eq!(!events.is_empty(), sent, "{date}");
        }

        // A date far ahead came from a wrong clock.
        state.last_summary_date = Some("2030-01-01".to_string());
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 700), 3, Some((480, 7)));
        assert_eq!(kinds(&events), [EventKind::AccountExpirySummary]);
    }

    #[test]
    fn a_user_list_empty_for_a_moment_repeats_nothing() {
        let mut state = UserExpiryState::default();
        let users = vec![user("alice", Some(NOW + DAY), None)];
        plan_tick(&mut state, &[], &users, &at(NOW, "2023-11-14", 0), 3, None);
        let (_, changed) = plan_tick(&mut state, &[], &[], &at(NOW + 600, "2023-11-14", 10), 3, None);
        assert!(!changed);
        let (events, _) = plan_tick(&mut state, &[], &users, &at(NOW + 1_200, "2023-11-14", 20), 3, None);
        assert_eq!(kinds(&events), NO_EVENTS);

        // A day after the date the note of a deleted user goes.
        plan_tick(&mut state, &[], &[], &at(NOW + 2 * DAY, "2023-11-16", 0), 3, None);
        assert_eq!(state.records, NO_NOTES);
    }

    #[test]
    fn summary_switching_on_in_the_evening_sends_once() {
        let inputs = vec![provider_input(NOW + DAY)];
        let mut state = UserExpiryState::default();
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 1_250), 3, Some((1_200, 7)));
        assert_eq!(kinds(&events), [EventKind::AccountExpirySummary]);
        let (events, _) = plan_tick(&mut state, &inputs, &[], &at(NOW, "2023-11-14", 1_300), 3, Some((1_200, 7)));
        assert_eq!(kinds(&events), NO_EVENTS);
    }
}
