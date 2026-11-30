//! The ESPN HTTP client: URL building, the plugin-wide wait and the raw JSON answer.
//!
//! The host bounds every request: 30 s per attempt, 20 requests per second, no
//! redirect following. Connection failures and 5xx are transient, so a request is
//! attempted up to three times; any other 4xx repeats identically and is returned
//! at once. There is no sleep between attempts: the host has no sleep call, and a
//! task's own deadline is the only time budget.
//!
//! HTTP 429 and a run of 403 answers are not transient: they ask for a pause.
//! A 429 starts one wait at once and doubles it per repeat. A 403 answers
//! [`Error::Status`] on its own, because one path can refuse for its region while
//! the rest of ESPN answers; only [`FORBIDDEN_STREAK_LIMIT`] 403 answers in a row
//! start the wait. The wait covers every ESPN endpoint (the limit is per IP) and
//! is stored in the plugin's KV, so it outlasts the call, the task run and a
//! plugin restart. While the wait runs, [`Client::get_json`] answers
//! [`Error::Backoff`] without sending a request.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tuliprox_plugin_sdk::prelude::*;

/// The timeout of one ESPN call.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Total attempts for one URL, not retries on top of the first try.
const MAX_ATTEMPTS: u32 = 3;
/// ESPN answers its site API to curl, so that is the agent it is asked with.
const USER_AGENT: &str = "curl/8.7.1";
/// The teams endpoint caps its list; ask for every team of a league.
const TEAMS_LIMIT: u32 = 1000;
/// The longest provider id the client accepts.
const MAX_ID_BYTES: usize = 64;
/// The KV key of the wait: `{ "until": unix secs, "strikes": count, "forbidden_routes": [route] }`.
const BACKOFF_KEY: &str = "espn:backoff";
/// The shortest wait a `Retry-After` answer may name.
const MIN_WAIT_SECS: i64 = 60;
/// The longest wait, however often ESPN repeats the answer.
const MAX_WAIT_SECS: i64 = 6 * 3600;
/// The first wait without a usable `Retry-After`; each repeat strike doubles it.
const FIRST_WAIT_SECS: i64 = 300;
/// The distinct `sport/league` routes that must answer 403 in a row before the
/// plugin-wide wait starts. Repeated 403s of one route count once: a league ESPN
/// refuses on every day must not hold back every other league.
const FORBIDDEN_STREAK_LIMIT: usize = 3;

/// Why a request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not a pause and is not worth repeating (or the
    /// last of three).
    Status(u16),
    /// ESPN asked to slow down: no request before the named unix second.
    Backoff { until: i64 },
    /// A 2xx answer whose body was not JSON.
    Decode(String),
    /// An id that is not a provider id, so it cannot be part of a path.
    InvalidId(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "espn request failed: {message}"),
            Self::Status(status) => write!(f, "espn answered http {status}"),
            Self::Backoff { until } => write!(f, "espn asked to slow down; next request after {until}"),
            Self::Decode(message) => write!(f, "espn answer is not json: {message}"),
            Self::InvalidId(id) => write!(f, "`{id}` is not an espn provider id"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for String {
    fn from(err: Error) -> Self { err.to_string() }
}

/// The plugin-wide pause after a 429 or a run of 403 answers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Backoff {
    /// Unix seconds after which requests may be sent again.
    #[serde(default)]
    until: i64,
    /// How often ESPN asked for a pause since the last successful answer.
    #[serde(default)]
    strikes: u32,
    /// The distinct `sport/league` routes that answered 403 in a row since the
    /// last 2xx answer. One route that is refused on every day counts once, so a
    /// league ESPN does not serve here never pauses the other leagues.
    #[serde(default)]
    forbidden_routes: Vec<String>,
}

impl Backoff {
    /// The instant the wait ends, or `None` when it is over or never started.
    fn running(&self, now: i64) -> Option<i64> { (self.until > now).then_some(self.until) }
}

/// The stored wait. A KV read error reads as no wait: a store that cannot answer
/// must not stop the plugin from fetching.
fn load_backoff() -> Backoff {
    match kv::get_json::<Backoff>(BACKOFF_KEY) {
        Ok(Some(state)) => state,
        Ok(None) => Backoff::default(),
        Err(err) => {
            debug!("the espn backoff is unreadable, assuming no wait: {err}");
            Backoff::default()
        }
    }
}

/// Stores the wait. A failed write is logged and ignored: the next 429 or 403
/// run starts the wait again.
fn store_backoff(state: &Backoff) {
    if let Err(err) = kv::set_json(BACKOFF_KEY, state) {
        warn!("could not store the espn backoff: {err}");
    }
}

/// The instant the running wait ends, if one runs at `now`.
fn active_backoff(now: i64) -> Option<i64> { load_backoff().running(now) }

/// The wait of the `strikes`-th pause in a row: [`FIRST_WAIT_SECS`], doubled per
/// repeat strike and capped at [`MAX_WAIT_SECS`].
fn strike_wait(strikes: u32) -> i64 {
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
fn retry_after_secs(value: &str, now: i64) -> Option<i64> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<i64>() {
        return Some(secs);
    }
    let at = chrono::DateTime::parse_from_rfc2822(value).ok()?.timestamp();
    Some(at.saturating_sub(now))
}

/// Records one strike and returns the instant the wait ends. A strike counts only
/// while no wait runs: several answers of one pause count once, and a wait
/// another instance recorded is never shortened.
fn start_backoff(now: i64, retry_after: Option<&str>) -> i64 { start_backoff_from(load_backoff(), now, retry_after) }

/// [`start_backoff`] on a state the caller already read, so one call writes the
/// state once. A wait start clears the forbidden streak, which it replaces.
fn start_backoff_from(state: Backoff, now: i64, retry_after: Option<&str>) -> i64 {
    let strikes = if state.until > now { state.strikes } else { state.strikes.saturating_add(1) };
    let wait = match retry_after.and_then(|value| retry_after_secs(value, now)) {
        Some(secs) => secs.clamp(MIN_WAIT_SECS, MAX_WAIT_SECS),
        None => strike_wait(strikes),
    };
    let until = now.saturating_add(wait).max(state.until);
    store_backoff(&Backoff { until, strikes, forbidden_routes: Vec::new() });
    until
}

/// Records one 403 answer of `route` and returns the instant of the wait it
/// starts, which is `None` while fewer than [`FORBIDDEN_STREAK_LIMIT`] distinct
/// routes are refused in a row. A route already in the run adds nothing. The
/// answer that reaches the limit starts the wait like a 429 does and clears the
/// run.
fn record_forbidden(route: &str, now: i64, retry_after: Option<&str>) -> Option<i64> {
    let mut state = load_backoff();
    if state.forbidden_routes.iter().any(|known| known == route) {
        return None;
    }
    state.forbidden_routes.push(route.to_string());
    if state.forbidden_routes.len() < FORBIDDEN_STREAK_LIMIT {
        store_backoff(&state);
        return None;
    }
    Some(start_backoff_from(state, now, retry_after))
}

/// The `sport/league` part of an ESPN URL below `base_url`, the unit a 403 run
/// counts.
fn route_of<'a>(base_url: &str, url: &'a str) -> &'a str {
    let rest = url.strip_prefix(base_url).unwrap_or(url).trim_start_matches('/');
    let end = rest.match_indices('/').nth(1).map_or(rest.len(), |(index, _)| index);
    rest.get(..end).unwrap_or(rest)
}

/// Clears the strike count and the forbidden run after a successful answer: a
/// wait another instance recorded stays, the counters of earlier answers do not.
fn reset_backoff() {
    let now = clock::now_unix();
    let state = load_backoff();
    let cleared = if state.running(now).is_some() {
        Backoff { forbidden_routes: Vec::new(), ..state.clone() }
    } else {
        Backoff::default()
    };
    if state != cleared {
        store_backoff(&cleared);
    }
}

/// Requests to the ESPN site API below one base URL.
#[derive(Debug, Clone)]
pub struct Client {
    base_url: String,
}

impl Client {
    /// A client for `base_url` (for example `https://site.api.espn.com/apis/site/v2/sports`).
    #[must_use]
    pub fn new(base_url: &str) -> Self { Self { base_url: base_url.trim().trim_end_matches('/').to_string() } }
    #[must_use]
    pub fn base_url(&self) -> &str { &self.base_url }

    /// One day bucket of a league's scoreboard. `day` is a `YYYYMMDD` key.
    pub fn scoreboard(&self, sport: &str, league: &str, day: i64) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/scoreboard?dates={day:08}", self.base_url))
    }

    /// The scoreboard of the days `from_day ..= to_day`, which ESPN answers in one
    /// request. A card that runs past midnight is read this way: its bouts sit in
    /// neighbouring day buckets.
    pub fn scoreboard_range(&self, sport: &str, league: &str, from_day: i64, to_day: i64) -> Result<Value, Error> {
        let dates = format!("{from_day:08}-{to_day:08}");
        self.get_json(&format!("{}/{sport}/{league}/scoreboard?dates={dates}", self.base_url))
    }

    /// Every team of a league.
    pub fn teams(&self, sport: &str, league: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/teams?limit={TEAMS_LIMIT}", self.base_url))
    }

    /// A team's own schedule: every game it played and has scheduled.
    pub fn team_schedule(&self, sport: &str, league: &str, team_id: &str) -> Result<Value, Error> {
        let team_id = path_id(team_id)?;
        self.get_json(&format!("{}/{sport}/{league}/teams/{team_id}/schedule", self.base_url))
    }

    /// One team's record and season statistics, by id.
    pub fn team(&self, sport: &str, league: &str, team_id: &str) -> Result<Value, Error> {
        let team_id = path_id(team_id)?;
        self.get_json(&format!("{}/{sport}/{league}/teams/{team_id}", self.base_url))
    }

    /// A league's poll rankings.
    pub fn rankings(&self, sport: &str, league: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/rankings", self.base_url))
    }

    /// One event's details, by id.
    pub fn summary(&self, sport: &str, league: &str, event_id: &str) -> Result<Value, Error> {
        let event_id = path_id(event_id)?;
        self.get_json(&format!("{}/{sport}/{league}/summary?event={event_id}", self.base_url))
    }

    /// `GET url`, parsed as JSON, with the bounded retry of a transient failure.
    ///
    /// A 429, and a 403 that reaches [`FORBIDDEN_STREAK_LIMIT`] answers in a row,
    /// sends nothing and returns [`Error::Backoff`] while the plugin-wide wait
    /// runs; the answer that starts the wait returns it too. A 403 below the
    /// limit is a plain [`Error::Status`]: the URL and not the provider refused
    /// this answer.
    pub fn get_json(&self, url: &str) -> Result<Value, Error> {
        if let Some(until) = active_backoff(clock::now_unix()) {
            return Err(Error::Backoff { until });
        }
        let mut last = Error::Transport("no attempt was made".to_string());
        for _ in 0..MAX_ATTEMPTS {
            match http::Client::new()
                .timeout(TIMEOUT)
                .get(url)
                .header("accept", "application/json")
                .header("user-agent", USER_AGENT)
                .send()
            {
                Ok(response) if response.is_success() => {
                    reset_backoff();
                    return response.json::<Value>().map_err(|err| Error::Decode(err.to_string()));
                }
                Ok(response) => {
                    let status = response.status();
                    // A 429 is the provider asking for a pause, not for another
                    // attempt; a 5xx is the provider asking for a retry.
                    if status == 429 {
                        let until = start_backoff(clock::now_unix(), response.header("retry-after"));
                        info!("espn {url} answered {status}, no request before {until}");
                        return Err(Error::Backoff { until });
                    }
                    if status == 403 {
                        let route = route_of(&self.base_url, url);
                        return match record_forbidden(route, clock::now_unix(), response.header("retry-after")) {
                            Some(until) => {
                                let limit = FORBIDDEN_STREAK_LIMIT;
                                info!("espn {url} answered {status} {limit} times in a row, no request before {until}");
                                Err(Error::Backoff { until })
                            }
                            None => {
                                debug!("espn {url} answered {status}, the answer is not retried");
                                Err(Error::Status(status))
                            }
                        };
                    }
                    if status < 500 {
                        return Err(Error::Status(status));
                    }
                    last = Error::Status(status);
                    debug!("espn {url} answered {status}, retrying");
                }
                Err(err) => {
                    debug!("espn {url} failed: {err}");
                    last = Error::Transport(err.to_string());
                }
            }
        }
        Err(last)
    }
}

/// A provider id, as a path segment and as a KV key part: `[A-Za-z0-9_-]`, at
/// most [`MAX_ID_BYTES`] characters. Any other id is refused before it reaches a
/// URL: the id comes from a provider payload, and a `/` or a `:` in it would name
/// another resource.
fn path_id(id: &str) -> Result<&str, Error> {
    let id = id.trim();
    let valid = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id.chars().all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '-');
    if valid {
        Ok(id)
    } else {
        Err(Error::InvalidId(id.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18980/apis/site/v2/sports";
    /// 2026-11-29T12:00Z.
    const NOW: i64 = 1_795_953_600;

    fn client() -> Client {
        mock::reset();
        Client::new(BASE)
    }

    /// A client on a frozen host clock at `now`.
    fn client_at(now: i64) -> Client {
        mock::reset();
        mock::set_now(now);
        Client::new(BASE)
    }

    fn scoreboard_url() -> String { format!("{BASE}/football/nfl/scoreboard?dates=20261129") }

    /// Queues one answer that carries a `retry-after` header.
    fn respond_after(url: &str, status: u16, retry_after: &str) {
        mock::http_respond_with(
            http::Method::Get,
            url,
            http::Response::new(status, vec![("retry-after".to_string(), retry_after.to_string())], Vec::new()),
        );
    }

    #[test]
    fn urls_carry_the_league_path_and_the_arguments() {
        let client = client();
        for url in [
            format!("{BASE}/football/nfl/scoreboard?dates=20261129"),
            format!("{BASE}/football/nfl/teams?limit=1000"),
            format!("{BASE}/football/nfl/teams/12/schedule"),
            format!("{BASE}/football/nfl/summary?event=401671789"),
        ] {
            mock::http_respond(http::Method::Get, &url, 200, "{}");
        }

        assert_eq!(client.scoreboard("football", "nfl", 20261129), Ok(serde_json::json!({})));
        assert_eq!(client.teams("football", "nfl"), Ok(serde_json::json!({})));
        assert_eq!(client.team_schedule("football", "nfl", "12"), Ok(serde_json::json!({})));
        assert_eq!(client.summary("football", "nfl", "401671789"), Ok(serde_json::json!({})));

        let requests = mock::http_requests();
        let urls: Vec<&str> = requests.iter().map(http::Request::url).collect();
        assert_eq!(
            urls,
            [
                format!("{BASE}/football/nfl/scoreboard?dates=20261129"),
                format!("{BASE}/football/nfl/teams?limit=1000"),
                format!("{BASE}/football/nfl/teams/12/schedule"),
                format!("{BASE}/football/nfl/summary?event=401671789"),
            ]
        );
        assert!(requests[0].headers().contains(&("accept".to_string(), "application/json".to_string())));
        assert!(requests[0].headers().contains(&("user-agent".to_string(), USER_AGENT.to_string())));
        assert_eq!(requests[0].timeout_value(), Some(TIMEOUT));
    }

    #[test]
    fn a_server_error_is_retried_up_to_three_attempts() {
        let client = client();
        let url = format!("{BASE}/football/nfl/scoreboard?dates=20261129");
        mock::http_respond(http::Method::Get, &url, 503, "");
        mock::http_respond(http::Method::Get, &url, 200, r#"{"events":[]}"#);
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Ok(serde_json::json!({"events": []})));
        assert_eq!(mock::http_requests().len(), 2);

        mock::http_respond(http::Method::Get, &url, 500, "");
        mock::http_respond(http::Method::Get, &url, 502, "");
        mock::http_respond(http::Method::Get, &url, 504, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(504)));
        assert_eq!(mock::http_requests().len(), 5);
        assert!(!mock::kv_snapshot().contains_key(BACKOFF_KEY), "a 5xx asks for a retry, not for a pause");
    }

    #[test]
    fn a_client_error_is_not_retried_and_a_transport_failure_is() {
        let client = client();
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 404, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(404)));
        assert_eq!(mock::http_requests().len(), 1, "a 404 repeats identically");

        for _ in 0..MAX_ATTEMPTS {
            mock::http_fail(http::Method::Get, &url, "connection refused");
        }
        let err = client.scoreboard("football", "nfl", 20261129).unwrap_err();
        assert!(matches!(err, Error::Transport(message) if message.contains("connection refused")));
        assert_eq!(mock::http_requests().len(), 4);
        assert!(!mock::kv_snapshot().contains_key(BACKOFF_KEY), "a transport failure starts no wait");
    }

    #[test]
    fn a_429_is_not_retried_in_the_same_call() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));
        assert_eq!(mock::http_requests().len(), 1, "a 429 is a pause, not another attempt");

        // Nothing is sent while the wait runs.
        mock::advance(299);
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));
        assert_eq!(mock::http_requests().len(), 1, "the wait is still running");

        // Past the wait the next call asks again.
        mock::advance(1);
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests().len(), 2);
    }

    #[test]
    fn a_repeat_429_doubles_the_wait() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));

        mock::advance(300);
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 + 600 }));

        mock::advance(600);
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + 300 + 600 + 1200 })
        );
        assert_eq!(mock::http_requests().len(), 3);
    }

    #[test]
    fn a_retry_after_header_sets_the_wait_inside_the_clamp() {
        for (header, wait) in [("120", 120), ("5", MIN_WAIT_SECS), ("999999", MAX_WAIT_SECS)] {
            let client = client_at(NOW);
            let url = scoreboard_url();
            respond_after(&url, 429, header);
            assert_eq!(
                client.scoreboard("football", "nfl", 20261129),
                Err(Error::Backoff { until: NOW + wait }),
                "retry-after {header}"
            );
            assert_eq!(mock::http_requests().len(), 1, "retry-after {header}");
        }
    }

    #[test]
    fn a_retry_after_http_date_counts_from_the_host_clock() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        respond_after(&url, 429, "Sun, 29 Nov 2026 12:02:00 GMT");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 120 }));

        let client = client_at(NOW);
        respond_after(&url, 429, "Mon, 01 Jan 2035 00:00:00 GMT");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + MAX_WAIT_SECS }),
            "a date past the cap waits six hours"
        );

        let client = client_at(NOW);
        respond_after(&url, 429, "Sun, 29 Nov 2026 11:58:00 GMT");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + MIN_WAIT_SECS }),
            "a date in the past waits the minimum"
        );
    }

    #[test]
    fn an_unparsable_retry_after_falls_back_to_the_doubling_wait() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        respond_after(&url, 429, "later");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));

        mock::advance(300);
        respond_after(&url, 429, "later");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 + 600 }));
    }

    #[test]
    fn a_404_or_400_is_returned_at_once_without_a_wait() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 404, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(404)));
        mock::http_respond(http::Method::Get, &url, 400, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(400)));
        assert!(!mock::kv_snapshot().contains_key(BACKOFF_KEY), "a 4xx that is no pause starts no wait");
        assert_eq!(mock::http_requests().len(), 2, "a 4xx repeats identically, so it is asked once");
    }

    #[test]
    fn a_403_is_returned_at_once_and_starts_no_wait_by_itself() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        assert_eq!(mock::http_requests().len(), 1, "a 403 is not retried");
        assert_eq!(active_backoff(NOW), None, "one 403 starts no wait");

        mock::http_respond(http::Method::Get, &url, 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        assert_eq!(active_backoff(NOW), None, "a second 403 is below the streak");
    }

    #[test]
    fn three_403s_in_a_row_start_the_wait_once_and_reset_the_streak() {
        let client = client_at(NOW);
        let mut urls = Vec::new();
        for (sport, league) in [("football", "nfl"), ("basketball", "nba"), ("soccer", "eng.1")] {
            let url = format!("{BASE}/{sport}/{league}/scoreboard?dates=20261129");
            mock::http_respond(http::Method::Get, &url, 403, "");
            urls.push(url);
        }

        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        assert_eq!(client.scoreboard("basketball", "nba", 20261129), Err(Error::Status(403)));
        assert_eq!(
            client.scoreboard("soccer", "eng.1", 20261129),
            Err(Error::Backoff { until: NOW + FIRST_WAIT_SECS }),
            "the third consecutive 403 starts the wait"
        );
        assert_eq!(active_backoff(NOW), Some(NOW + FIRST_WAIT_SECS));
        assert_eq!(mock::http_requests().len(), 3);

        // The streak starts over, so one further 403 is no wait again.
        mock::advance(FIRST_WAIT_SECS);
        mock::http_respond(http::Method::Get, &urls[0], 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        assert_eq!(active_backoff(NOW + FIRST_WAIT_SECS), None);
    }

    #[test]
    fn one_league_refused_on_every_day_never_starts_the_wait() {
        let client = client_at(NOW);
        for day in 20261126..=20261201 {
            let url = format!("{BASE}/soccer/uefa.champions/scoreboard?dates={day}");
            mock::http_respond(http::Method::Get, &url, 403, "");
            assert_eq!(client.scoreboard("soccer", "uefa.champions", day), Err(Error::Status(403)), "{day}");
        }
        assert_eq!(active_backoff(NOW), None, "six refused days of one league are one route");
        assert_eq!(load_backoff().forbidden_routes, ["soccer/uefa.champions"]);
    }

    #[test]
    fn the_route_of_a_url_is_its_sport_and_league() {
        assert_eq!(route_of(BASE, &format!("{BASE}/soccer/eng.1/scoreboard?dates=20261129")), "soccer/eng.1");
        assert_eq!(route_of(BASE, &format!("{BASE}/football/nfl/teams/12/schedule")), "football/nfl");
        assert_eq!(route_of(BASE, &format!("{BASE}/football")), "football");
    }

    #[test]
    fn a_success_between_403s_resets_the_streak() {
        let client = client_at(NOW);
        let first = scoreboard_url();
        let second = format!("{BASE}/football/nfl/scoreboard?dates=20261130");
        mock::http_respond(http::Method::Get, &first, 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        mock::http_respond(http::Method::Get, &first, 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));

        mock::http_respond(http::Method::Get, &second, 200, "{}");
        assert_eq!(client.scoreboard("football", "nfl", 20261130), Ok(serde_json::json!({})));

        mock::http_respond(http::Method::Get, &first, 403, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(403)));
        assert_eq!(active_backoff(NOW), None, "the 2xx cleared the streak, so this is the first 403 again");
        assert_eq!(mock::http_requests().len(), 4);
    }

    #[test]
    fn a_403_streak_wait_counts_as_a_strike_and_takes_a_retry_after() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &format!("{BASE}/basketball/nba/scoreboard?dates=20261129"), 403, "");
        mock::http_respond(http::Method::Get, &format!("{BASE}/soccer/eng.1/scoreboard?dates=20261129"), 403, "");
        respond_after(&url, 403, "120");
        assert_eq!(client.scoreboard("basketball", "nba", 20261129), Err(Error::Status(403)));
        assert_eq!(client.scoreboard("soccer", "eng.1", 20261129), Err(Error::Status(403)));
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + 120 }),
            "the wait of a 403 streak takes the retry-after inside the clamp"
        );

        mock::advance(120);
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + 120 + 600 }),
            "the 403 wait was the first strike, so the 429 doubles"
        );
    }

    #[test]
    fn a_success_after_the_wait_resets_the_strikes() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));

        mock::advance(300);
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Ok(serde_json::json!({})));

        // The next strike is the first again.
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + 300 + 300 }),
            "a 2xx clears the strike count"
        );
        assert_eq!(mock::http_requests().len(), 3);
    }

    #[test]
    fn the_wait_survives_a_new_client() {
        let client = client_at(NOW);
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + 300 }));

        let fresh = Client::new(BASE);
        let wait = Err(Error::Backoff { until: NOW + 300 });
        assert_eq!(fresh.teams("football", "nfl"), wait);
        assert_eq!(fresh.scoreboard("football", "nfl", 20261130), wait, "one wait covers every endpoint");
        assert_eq!(mock::http_requests().len(), 1, "a new client reads the stored wait");
    }

    #[test]
    fn a_kv_that_cannot_answer_keeps_the_client_fetching() {
        let client = client_at(NOW);
        mock::set_kv_unavailable("the store is offline");
        let url = scoreboard_url();
        mock::http_respond(http::Method::Get, &url, 429, "");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Err(Error::Backoff { until: NOW + 300 }),
            "the answer that starts a wait ends the call even when the wait cannot be stored"
        );
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(
            client.scoreboard("football", "nfl", 20261129),
            Ok(serde_json::json!({})),
            "an unreadable store reads as no wait"
        );
        assert_eq!(mock::http_requests().len(), 2);
        assert!(
            mock::logs().iter().any(|line| line.message.contains("could not store the espn backoff")),
            "the failed write is logged"
        );
    }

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
    fn a_large_strike_count_waits_six_hours() {
        let client = client_at(NOW);
        tuliprox_plugin_sdk::kv::set_json(
            BACKOFF_KEY,
            &Backoff { until: 0, strikes: 1_000, forbidden_routes: Vec::new() },
        )
        .expect("the state stores");
        mock::http_respond(http::Method::Get, &scoreboard_url(), 429, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Backoff { until: NOW + MAX_WAIT_SECS }));
    }

    #[test]
    fn a_running_wait_is_never_shortened_or_cleared() {
        let _client = client_at(NOW);
        let stored = Backoff { until: NOW + 900, strikes: 2, forbidden_routes: Vec::new() };
        tuliprox_plugin_sdk::kv::set_json(BACKOFF_KEY, &stored).expect("the state stores");

        assert_eq!(start_backoff(NOW, Some("60")), NOW + 900, "a shorter retry-after does not cut a running wait");
        assert_eq!(start_backoff(NOW, None), NOW + 900);

        reset_backoff();
        assert_eq!(active_backoff(NOW), Some(NOW + 900), "a success elsewhere keeps a running wait");

        mock::advance(900);
        reset_backoff();
        assert_eq!(active_backoff(NOW + 900), None, "an expired wait is cleared");
    }

    #[test]
    fn a_body_that_is_not_json_is_a_decode_error() {
        let client = client();
        let url = format!("{BASE}/football/nfl/teams?limit=1000");
        mock::http_respond(http::Method::Get, &url, 200, "<html>maintenance</html>");
        let err = client.teams("football", "nfl").unwrap_err();
        assert!(matches!(err, Error::Decode(_)));
        assert_eq!(mock::http_requests().len(), 1);
    }

    #[test]
    fn the_base_url_loses_its_trailing_slash() {
        assert_eq!(Client::new(" https://example.test/apis/ ").base_url(), "https://example.test/apis");
        mock::reset();
        let err = Client::new("https://example.test/").scoreboard("football", "nfl", 20260101).unwrap_err();
        assert!(
            matches!(err, Error::Transport(ref message) if message.contains("no response queued for GET https://example.test/football/nfl/scoreboard?dates=20260101")),
            "{err}"
        );
    }

    #[test]
    fn a_scoreboard_range_is_one_request_for_the_whole_span() {
        let client = client();
        let url = format!("{BASE}/mma/ufc/scoreboard?dates=20261128-20261130");
        mock::http_respond(http::Method::Get, &url, 200, r#"{"events":[]}"#);
        assert_eq!(client.scoreboard_range("mma", "ufc", 20261128, 20261130), Ok(serde_json::json!({"events": []})));
        assert_eq!(mock::http_requests()[0].url(), url);
    }

    #[test]
    fn an_id_that_is_not_a_provider_id_is_refused_before_a_request() {
        let client = client();
        let long = "9".repeat(MAX_ID_BYTES + 1);
        for id in ["", "12/../x", "12:34", "a b", long.as_str(), "12?x=1"] {
            assert_eq!(client.team("football", "nfl", id), Err(Error::InvalidId(id.trim().to_string())), "{id}");
            assert_eq!(
                client.team_schedule("football", "nfl", id),
                Err(Error::InvalidId(id.trim().to_string())),
                "{id}"
            );
            assert_eq!(client.summary("football", "nfl", id), Err(Error::InvalidId(id.trim().to_string())), "{id}");
        }
        assert!(mock::http_requests().is_empty(), "a refused id costs no request");

        mock::http_respond(http::Method::Get, &format!("{BASE}/football/nfl/teams/12_ab"), 200, "{}");
        assert_eq!(
            client.team("football", "nfl", " 12_ab "),
            Ok(serde_json::json!({})),
            "a provider id is trimmed, not refused"
        );
    }
}
