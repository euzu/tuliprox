//! Deciding whether a cache refresh changed a lifecycle window.
//!
//! After `refresh-schedules` has filled the cache, the task asks whether the
//! set of events whose create window has opened, or whose delete time has
//! passed, changed since the last run. When it did, the host is asked for a
//! playlist update so the new channels publish without waiting for the next
//! scheduled refresh. A `busy` answer is normal and means an update is already
//! queued; a `rate-limited` answer means nothing was queued, so the signature is
//! left alone and the next run retries.

use super::cached_events;
use crate::{
    lifecycle::{assignment::resolve_event_template, timing::lifecycle_window},
    state::fingerprint,
    Settings,
};
use sha2::{Digest, Sha256};
use tuliprox_plugin_sdk::prelude::*;

/// The lifecycle-window signature: one row per cached event naming whether its
/// create window has opened, whether its delete time has passed, and the event
/// start with the two window instants, so a moved kickoff or window changes it.
#[must_use]
pub fn window_signature(settings: &Settings, now: i64) -> String { signature(settings, now, &[]) }

/// The lifecycle-window signature with rows the caller adds (team game windows).
#[must_use]
pub fn window_signature_with(settings: &Settings, now: i64, extra_rows: &[String]) -> String {
    signature(settings, now, extra_rows)
}

fn signature(settings: &Settings, now: i64, extra_rows: &[String]) -> String {
    let tz = settings.timezone_or_utc();
    let lifecycle = settings.lifecycle();
    let events = cached_events(settings, &settings.all_league_codes(), &tz, now);
    let mut rows: Vec<String> = Vec::with_capacity(events.len());
    for event in events.values() {
        let template = resolve_event_template(
            &lifecycle.template_assignments,
            &lifecycle.templates,
            lifecycle.template_fallback.as_deref(),
            &event.sport,
            &event.league,
        );
        let duration = template.as_ref().and_then(|template| template.duration_override);
        let window = lifecycle_window(event, duration, None, &lifecycle.timing);
        let opened = now >= window.create_at_unix;
        let ended = window.delete_at_unix.is_some_and(|delete_at| now >= delete_at);
        // The row names the instants, not only the two booleans: a kickoff that
        // moves inside an already-open window still changes the signature.
        let delete_at = window.delete_at_unix.map_or_else(|| "-".to_string(), |unix| unix.to_string());
        rows.push(format!("{}:{opened}:{ended}:{}:{}:{delete_at}", event.id, event.start_unix, window.create_at_unix));
    }
    rows.extend(extra_rows.iter().cloned());
    rows.sort();
    rows.dedup();
    let mut hasher = Sha256::new();
    hasher.update(rows.join("|").as_bytes());
    hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Asks the host for a playlist update when the window signature changed.
///
/// `Ok(Some(run_id))` when a request was accepted, `Ok(None)` when nothing
/// changed or the host was busy. A KV failure is an `Err`; the caller logs it
/// and keeps the task green.
pub fn trigger(settings: &Settings, now: i64) -> Result<Option<String>, String> { trigger_with(settings, now, &[]) }

/// [`trigger`] with extra signature rows (team game windows).
pub fn trigger_with(settings: &Settings, now: i64, extra_rows: &[String]) -> Result<Option<String>, String> {
    if !settings.auto_update() || (settings.all_league_codes().is_empty() && extra_rows.is_empty()) {
        return Ok(None);
    }
    let signature = window_signature_with(settings, now, extra_rows);
    if fingerprint::load()?.as_deref() == Some(signature.as_str()) {
        return Ok(None);
    }
    match playlist::request_update::<&str>(&[]) {
        Ok(run_id) => {
            fingerprint::store(&signature)?;
            info!("lifecycle windows changed; playlist update `{run_id}` requested");
            Ok(Some(run_id))
        }
        Err(err) if err == "busy" => {
            // An update is already queued and will publish this state, so
            // remember the signature and stay quiet.
            debug!("playlist update not requested: {err}");
            fingerprint::store(&signature)?;
            Ok(None)
        }
        Err(err) if err == "rate-limited" => {
            // Nothing was queued: keep the old signature so the next task run
            // retries the request.
            debug!("playlist update rate-limited; the next run retries");
            Ok(None)
        }
        Err(err) => {
            warn!("could not request a playlist update: {err}");
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cache,
        model::{Event, Status, Team},
    };
    use tuliprox_plugin_sdk::{mock, prelude::PluginSettings};

    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn configured(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

    fn event(id: &str, start_unix: i64) -> Event {
        Event {
            id: id.to_string(),
            league: "nfl".to_string(),
            sport: "football".to_string(),
            name: "Detroit Lions at Kansas City Chiefs".to_string(),
            start_unix,
            home: Team {
                id: "12".to_string(),
                provider: "espn".to_string(),
                name: "Kansas City Chiefs".to_string(),
                abbreviation: "KC".to_string(),
                league: "nfl".to_string(),
                sport: "football".to_string(),
                ..Team::default()
            },
            away: Team {
                id: "8".to_string(),
                provider: "espn".to_string(),
                name: "Detroit Lions".to_string(),
                abbreviation: "DET".to_string(),
                league: "nfl".to_string(),
                sport: "football".to_string(),
                ..Team::default()
            },
            status: Status::default(),
            ..Event::default()
        }
    }

    fn settings() -> Settings { configured(r#"{"leagues":["nfl"],"days_ahead":3,"timezone":"UTC"}"#) }

    #[test]
    fn the_signature_changes_when_a_create_window_opens() {
        mock::reset();
        mock::set_now(NOW);
        // Kickoff tomorrow at 20:00Z; the create threshold is tomorrow's local midnight.
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 32 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let settings = settings();
        let before = window_signature(&settings, NOW);

        mock::advance(13 * 3600);
        let after = window_signature(&settings, NOW + 13 * 3600);
        assert_ne!(before, after, "the create window opened");

        let same = window_signature(&settings, NOW + 13 * 3600);
        assert_eq!(after, same, "an unchanged set keeps its signature");
    }

    #[test]
    fn a_change_requests_one_update_and_a_busy_answer_is_not_an_error() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 32 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let settings = settings();
        let first = window_signature(&settings, NOW);
        fingerprint::store(&first).expect("the signature is stored");

        assert_eq!(trigger(&settings, NOW), Ok(None), "nothing changed");
        assert!(mock::playlist_update_requests().is_empty());

        let later = NOW + 13 * 3600;
        assert_eq!(trigger(&settings, later), Ok(Some("mock-run-1".to_string())));
        assert_eq!(mock::playlist_update_requests(), vec![Vec::<String>::new()]);
        assert_eq!(trigger(&settings, later), Ok(None), "the same signature stays quiet");
        assert_eq!(mock::playlist_update_requests().len(), 1);

        mock::set_playlist_update_result(Err("busy"));
        fingerprint::clear().expect("the signature is cleared");
        assert_eq!(trigger(&settings, later), Ok(None), "busy is not an error");
        assert_eq!(mock::playlist_update_requests().len(), 2);
        assert_eq!(
            fingerprint::load().expect("the signature reads").as_deref(),
            Some(window_signature(&settings, later).as_str())
        );
    }

    #[test]
    fn a_rate_limited_answer_keeps_the_fingerprint_so_the_next_run_retries() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 32 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let settings = settings();
        let first = window_signature(&settings, NOW);
        fingerprint::store(&first).expect("the signature is stored");

        let later = NOW + 13 * 3600;
        let changed = window_signature(&settings, later);
        mock::set_playlist_update_result(Err("rate-limited"));
        assert_eq!(trigger(&settings, later), Ok(None));
        assert_eq!(
            fingerprint::load().expect("the signature reads").as_deref(),
            Some(first.as_str()),
            "a rate-limited request is retried, so the old signature stays"
        );
        assert_ne!(first, changed);

        mock::set_playlist_update_result(Ok("mock-run-2"));
        assert_eq!(trigger(&settings, later), Ok(Some("mock-run-2".to_string())));
        assert_eq!(mock::playlist_update_requests().len(), 2);
        assert_eq!(fingerprint::load().expect("the signature reads").as_deref(), Some(changed.as_str()));
    }

    #[test]
    fn a_flexed_kickoff_time_changes_the_signature() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 32 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let settings = settings();
        let before = window_signature(&settings, NOW);

        // The same event, the same window state, a moved kickoff.
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 40 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let after = window_signature(&settings, NOW);
        assert_ne!(before, after, "a flexed kickoff requests an update");
    }

    #[test]
    fn auto_update_off_never_requests() {
        mock::reset();
        mock::set_now(NOW);
        cache::store("nfl", 20261130, &[event("evt-1", NOW + 32 * 3600)], cache::TTL_SCHEDULE_SECS)
            .expect("the mock store accepts the day");
        let settings = configured(r#"{"leagues":["nfl"],"auto_update":false}"#);
        assert_eq!(trigger(&settings, NOW), Ok(None));
        assert!(mock::playlist_update_requests().is_empty());
    }
}
