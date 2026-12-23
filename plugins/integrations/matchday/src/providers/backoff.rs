//! Per-provider wait state stored in the plugin KV store.
//!
//! HTTP 429 and a streak of distinct 403 routes ask a provider client to pause
//! instead of retrying. Each provider owns one [`Gate`] with its own KV key and
//! log label, so a pause on one provider never blocks requests to another, while
//! the wait outlasts the call, the task run and a plugin restart.

use serde::{Deserialize, Serialize};
use tuliprox_plugin_sdk::prelude::*;

/// The shortest wait a `Retry-After` answer may name.
pub const MIN_WAIT_SECS: i64 = 60;
/// The longest wait, however often a provider repeats the answer.
pub const MAX_WAIT_SECS: i64 = 6 * 3600;
/// The first wait without a usable `Retry-After`; each repeat strike doubles it.
pub const FIRST_WAIT_SECS: i64 = 300;
/// The distinct routes that must answer 403 in a row before a provider wait
/// starts. Repeated 403s of one route count once: a league refused on every day
/// must not hold back every other league of that provider.
pub const FORBIDDEN_STREAK_LIMIT: usize = 3;

/// One provider's pause after a 429 or a run of 403 answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Backoff {
    /// Unix seconds after which requests may be sent again.
    #[serde(default)]
    pub(crate) until: i64,
    /// How often the provider asked for a pause since the last successful answer.
    #[serde(default)]
    pub(crate) strikes: u32,
    /// The distinct routes that answered 403 in a row since the last 2xx answer.
    /// One route that is refused on every day counts once, so a league the
    /// provider does not serve here never pauses the other leagues.
    #[serde(default)]
    pub(crate) forbidden_routes: Vec<String>,
}

impl Backoff {
    /// The instant the wait ends, or `None` when it is over or never started.
    fn running(&self, now: i64) -> Option<i64> { (self.until > now).then_some(self.until) }
}

/// Handle to one provider's backoff state in KV.
///
/// The stored JSON carries `{ "until": unix secs, "strikes": count, "forbidden_routes": [route] }`
/// under `key`, written only by this provider's client after a 429/403 strike or
/// a 2xx reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gate {
    key: &'static str,
    label: &'static str,
    forbidden_streak_limit: usize,
}

impl Gate {
    /// The wait shared by every ESPN endpoint.
    pub const ESPN: Self = Self { key: "espn:backoff", label: "espn", forbidden_streak_limit: FORBIDDEN_STREAK_LIMIT };

    /// The wait shared by every OpenLigaDB endpoint (one shared server without
    /// per-league access rules, so a single 403 starts the wait).
    pub const OPENLIGADB: Self = Self { key: "openligadb:backoff", label: "openligadb", forbidden_streak_limit: 1 };

    /// The wait shared by every Jolpica-F1 endpoint (one shared API host, so a
    /// single 403 starts the wait).
    pub const JOLPICA: Self = Self { key: "jolpica:backoff", label: "jolpica", forbidden_streak_limit: 1 };

    /// The wait shared by every TheSportsDB endpoint (one shared API host and
    /// key, so a single 403 starts the wait).
    pub const THESPORTSDB: Self = Self { key: "thesportsdb:backoff", label: "thesportsdb", forbidden_streak_limit: 1 };

    /// The wait shared by every MLB Stats API endpoint (one shared API host,
    /// so a single 403 starts the wait).
    pub const MLBSTATS: Self = Self { key: "mlbstats:backoff", label: "mlbstats", forbidden_streak_limit: 1 };

    /// The wait shared by every HockeyTech endpoint (one shared feed host, so
    /// a single 403 starts the wait).
    pub const HOCKEYTECH: Self = Self { key: "hockeytech:backoff", label: "hockeytech", forbidden_streak_limit: 1 };

    /// The wait shared by every NASCAR endpoint (one shared host, so a single
    /// 403 starts the wait).
    pub const NASCAR: Self = Self { key: "nascar:backoff", label: "nascar", forbidden_streak_limit: 1 };

    /// The wait shared by every Squiggle endpoint (one shared API host, so a
    /// single 403 starts the wait).
    pub const SQUIGGLE: Self = Self { key: "squiggle:backoff", label: "squiggle", forbidden_streak_limit: 1 };

    /// The wait shared by every Bell Media endpoint (one shared API host, so a
    /// single 403 starts the wait).
    pub const BELLMEDIA: Self = Self { key: "bellmedia:backoff", label: "bellmedia", forbidden_streak_limit: 1 };

    /// A gate stored under `key` and named `label` in log messages.
    #[must_use]
    pub const fn new(key: &'static str, label: &'static str) -> Self {
        Self { key, label, forbidden_streak_limit: FORBIDDEN_STREAK_LIMIT }
    }

    /// The KV key under which this gate stores its wait.
    #[must_use]
    pub const fn key(&self) -> &'static str { self.key }

    /// The provider label written into log messages.
    #[must_use]
    pub const fn label(&self) -> &'static str { self.label }

    /// Distinct consecutive 403 routes required to start a wait.
    #[must_use]
    pub const fn forbidden_limit(&self) -> usize { self.forbidden_streak_limit }

    /// The instant the running wait ends, if one runs at `now`.
    #[must_use]
    pub fn active(&self, now: i64) -> Option<i64> { self.load().running(now) }

    /// Records one strike and returns the instant the wait ends. A strike counts
    /// only while no wait runs: several answers of one pause count once, and a
    /// wait another instance recorded is never shortened.
    pub fn start(&self, now: i64, retry_after: Option<&str>) -> i64 { self.start_from(self.load(), now, retry_after) }

    /// Records one 403 answer of `route` and returns the instant of the wait it
    /// starts, which is `None` while fewer than [`FORBIDDEN_STREAK_LIMIT`]
    /// distinct routes are refused in a row. A route already in the run adds
    /// nothing. The answer that reaches the limit starts the wait like a 429 does
    /// and clears the run.
    pub fn record_forbidden(&self, route: &str, now: i64, retry_after: Option<&str>) -> Option<i64> {
        let mut state = self.load();
        if state.forbidden_routes.iter().any(|known| known == route) {
            return None;
        }
        state.forbidden_routes.push(route.to_string());
        if state.forbidden_routes.len() < self.forbidden_streak_limit.max(1) {
            self.store(&state);
            return None;
        }
        Some(self.start_from(state, now, retry_after))
    }

    /// Clears the strike count and the forbidden run after a successful answer:
    /// a wait another instance recorded stays, the counters of earlier answers
    /// do not.
    pub fn reset(&self) {
        let now = clock::now_unix();
        let state = self.load();
        if state.running(now).is_some() {
            if !state.forbidden_routes.is_empty() {
                self.store(&Backoff { until: state.until, strikes: state.strikes, forbidden_routes: Vec::new() });
            }
        } else if state != Backoff::default() {
            self.store(&Backoff::default());
        }
    }

    /// The stored wait. A KV read error reads as no wait: a store that cannot
    /// answer must not stop the plugin from fetching.
    pub(crate) fn load(&self) -> Backoff {
        match kv::get_json::<Backoff>(self.key) {
            Ok(Some(state)) => state,
            Ok(None) => Backoff::default(),
            Err(err) => {
                debug!("the {} backoff is unreadable, assuming no wait: {err}", self.label);
                Backoff::default()
            }
        }
    }

    /// Stores the wait. A failed write is logged and ignored: the next 429 or
    /// 403 run starts the wait again.
    fn store(&self, state: &Backoff) {
        if let Err(err) = kv::set_json(self.key, state) {
            warn!("could not store the {} backoff: {err}", self.label);
        }
    }

    /// [`Self::start`] on a state the caller already read, so one call writes the
    /// state once. A wait start clears the forbidden streak, which it replaces.
    fn start_from(&self, state: Backoff, now: i64, retry_after: Option<&str>) -> i64 {
        let strikes = if state.until > now { state.strikes } else { state.strikes.saturating_add(1) };
        let wait = match retry_after.and_then(|value| retry_after_secs(value, now)) {
            Some(secs) => secs.clamp(MIN_WAIT_SECS, MAX_WAIT_SECS),
            None => strike_wait(strikes),
        };
        let until = now.saturating_add(wait).max(state.until);
        self.store(&Backoff { until, strikes, forbidden_routes: Vec::new() });
        until
    }
}

/// The wait of the `strikes`-th pause in a row: [`FIRST_WAIT_SECS`], doubled per
/// repeat strike and capped at [`MAX_WAIT_SECS`].
#[must_use]
pub fn strike_wait(strikes: u32) -> i64 {
    let mut wait = FIRST_WAIT_SECS;
    for _ in 1..strikes {
        wait = wait.saturating_mul(2);
        if wait >= MAX_WAIT_SECS {
            return MAX_WAIT_SECS;
        }
    }
    wait
}

/// The seconds a `Retry-After` value names: delay-seconds, or an HTTP-date in the
/// IMF-fixdate form (RFC 9110 10.2.3) counted from `now`.
#[must_use]
pub fn retry_after_secs(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<i64>() {
        return Some(secs);
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?.timestamp();
    Some(at.saturating_sub(now))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    #[test]
    fn the_strike_wait_doubles_and_stops_at_the_cap() {
        assert_eq!(strike_wait(1), FIRST_WAIT_SECS);
        assert_eq!(strike_wait(2), 600);
        assert_eq!(strike_wait(3), 1200);
        assert_eq!(strike_wait(4), 2400);
        assert_eq!(strike_wait(5), 4800);
        assert_eq!(strike_wait(6), 9600);
        assert_eq!(strike_wait(7), 19_200);
        assert_eq!(strike_wait(8), MAX_WAIT_SECS);
        assert_eq!(strike_wait(u32::MAX), MAX_WAIT_SECS, "a large strike count neither overflows nor loops");
    }

    #[test]
    fn a_running_wait_is_never_shortened_or_cleared() {
        mock::reset();
        mock::set_now(NOW);
        let stored = Backoff { until: NOW + 900, strikes: 2, forbidden_routes: Vec::new() };
        tuliprox_plugin_sdk::kv::set_json(Gate::ESPN.key(), &stored).expect("the state stores");

        assert_eq!(Gate::ESPN.start(NOW, Some("60")), NOW + 900, "a shorter retry-after does not cut a running wait");
        assert_eq!(Gate::ESPN.start(NOW, None), NOW + 900);

        Gate::ESPN.reset();
        assert_eq!(Gate::ESPN.active(NOW), Some(NOW + 900), "a success elsewhere keeps a running wait");

        mock::advance(900);
        Gate::ESPN.reset();
        assert_eq!(Gate::ESPN.active(NOW + 900), None, "an expired wait is cleared");
    }

    #[test]
    fn retry_after_reads_delay_seconds_and_http_dates() {
        assert_eq!(retry_after_secs(" 120 ", NOW), Some(120));
        assert_eq!(retry_after_secs("Sun, 29 Nov 2026 12:02:00 GMT", NOW), Some(120));
        assert_eq!(retry_after_secs("Sun, 29 Nov 2026 11:58:00 GMT", NOW), Some(-120));
        assert_eq!(retry_after_secs("later", NOW), None);
    }

    #[test]
    fn gates_keep_independent_waits_and_forbidden_streaks() {
        mock::reset();
        mock::set_now(NOW);
        let other = Gate::new("openligadb:backoff", "openligadb");

        assert_eq!(Gate::ESPN.key(), "espn:backoff");
        assert_eq!(Gate::ESPN.label(), "espn");
        assert_eq!(Gate::ESPN.forbidden_limit(), 3);
        assert_eq!(Gate::OPENLIGADB.forbidden_limit(), 1);
        assert_eq!(Gate::JOLPICA.key(), "jolpica:backoff");
        assert_eq!(Gate::JOLPICA.label(), "jolpica");
        assert_eq!(Gate::JOLPICA.forbidden_limit(), 1);
        assert_eq!(Gate::THESPORTSDB.key(), "thesportsdb:backoff");
        assert_eq!(Gate::THESPORTSDB.label(), "thesportsdb");
        assert_eq!(Gate::THESPORTSDB.forbidden_limit(), 1);
        assert_eq!(Gate::ESPN.start(NOW, None), NOW + FIRST_WAIT_SECS);
        assert_eq!(Gate::ESPN.active(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(other.active(NOW), None, "an espn wait never blocks another provider");
        assert_eq!(Gate::JOLPICA.active(NOW), None, "an espn wait never blocks jolpica");
        assert_eq!(Gate::THESPORTSDB.active(NOW), None, "an espn wait never blocks thesportsdb");

        assert_eq!(other.record_forbidden("bl3", NOW, None), None);
        Gate::ESPN.reset();
        assert_eq!(other.load().forbidden_routes, ["bl3"], "resetting espn leaves another provider untouched");
        assert_eq!(Gate::JOLPICA.record_forbidden("2026/races.json", NOW, None), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(other.active(NOW), None, "a jolpica wait never blocks openligadb");
        assert_eq!(Gate::THESPORTSDB.active(NOW), None, "a jolpica wait never blocks thesportsdb");
        assert_eq!(Gate::THESPORTSDB.record_forbidden("4415", NOW, None), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(other.active(NOW), None, "a thesportsdb wait never blocks openligadb");
    }
}
