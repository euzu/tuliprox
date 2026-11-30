//! The ESPN HTTP client: URL building, a bounded retry and the raw JSON answer.
//!
//! The host bounds every request: 30 s per attempt, 20 requests per second, no
//! redirect following. Connection failures, HTTP 429 and 5xx are transient, so a
//! request is attempted up to three times; any other 4xx repeats identically and
//! is returned at once. There is no sleep between attempts: the host has no sleep
//! call, and a task's own deadline is the only time budget.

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

/// Why a request produced no usable JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// Connection, TLS or timeout failures, on every attempt.
    Transport(String),
    /// A non-2xx status that is not worth repeating (or the last of three).
    Status(u16),
    /// A 2xx answer whose body was not JSON.
    Decode(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(message) => write!(f, "espn request failed: {message}"),
            Self::Status(status) => write!(f, "espn answered http {status}"),
            Self::Decode(message) => write!(f, "espn answer is not json: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Error> for String {
    fn from(err: Error) -> Self { err.to_string() }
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

    /// Every team of a league.
    pub fn teams(&self, sport: &str, league: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/teams?limit={TEAMS_LIMIT}", self.base_url))
    }

    /// A team's own schedule: every game it played and has scheduled.
    pub fn team_schedule(&self, sport: &str, league: &str, team_id: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/teams/{team_id}/schedule", self.base_url))
    }

    /// One team's record and season statistics, by id.
    pub fn team(&self, sport: &str, league: &str, team_id: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/teams/{team_id}", self.base_url))
    }

    /// A league's poll rankings.
    pub fn rankings(&self, sport: &str, league: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/rankings", self.base_url))
    }

    /// One event's details, by id.
    pub fn summary(&self, sport: &str, league: &str, event_id: &str) -> Result<Value, Error> {
        self.get_json(&format!("{}/{sport}/{league}/summary?event={event_id}", self.base_url))
    }

    /// `GET url`, parsed as JSON, with the bounded retry of a transient failure.
    pub fn get_json(&self, url: &str) -> Result<Value, Error> {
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
                    return response.json::<Value>().map_err(|err| Error::Decode(err.to_string()));
                }
                Ok(response) => {
                    let status = response.status();
                    // A 429 or a 5xx is the provider asking for another attempt.
                    if status != 429 && status < 500 {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    const BASE: &str = "http://127.0.0.1:18980/apis/site/v2/sports";

    fn client() -> Client {
        mock::reset();
        Client::new(BASE)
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
    }

    #[test]
    fn a_client_error_is_not_retried_and_a_transport_failure_is() {
        let client = client();
        let url = format!("{BASE}/football/nfl/scoreboard?dates=20261129");
        mock::http_respond(http::Method::Get, &url, 404, "");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Err(Error::Status(404)));
        assert_eq!(mock::http_requests().len(), 1, "a 404 repeats identically");

        mock::http_respond(http::Method::Get, &url, 429, "");
        mock::http_respond(http::Method::Get, &url, 200, "{}");
        assert_eq!(client.scoreboard("football", "nfl", 20261129), Ok(serde_json::json!({})));
        assert_eq!(mock::http_requests().len(), 3, "a 429 is retried");

        for _ in 0..MAX_ATTEMPTS {
            mock::http_fail(http::Method::Get, &url, "connection refused");
        }
        let err = client.scoreboard("football", "nfl", 20261129).unwrap_err();
        assert!(matches!(err, Error::Transport(message) if message.contains("connection refused")));
        assert_eq!(mock::http_requests().len(), 6);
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
}
