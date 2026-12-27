//! Data providers and per-provider backoff state.
//!
//! Each row of the built-in league table names the provider that serves it
//! (`espn` by default); unknown dotted league codes route to ESPN soccer.

pub mod backoff;
pub mod bellmedia;
pub mod espn;
pub mod hockeytech;
pub mod jolpica;
pub mod mlbstats;
pub mod nascar;
pub mod openligadb;
pub mod squiggle;
pub mod thesportsdb;

use crate::{
    leagues,
    model::{League, Team},
};
use backoff::Gate;
use serde_json::Value;
use std::time::Duration;
use tuliprox_plugin_sdk::prelude::*;

/// Timeout of one upstream HTTP request.
pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
/// Total attempts for one URL, not retries on top of the first try.
pub(crate) const HTTP_MAX_ATTEMPTS: u32 = 3;
/// Longest provider id accepted as a URL path segment.
pub(crate) const MAX_ID_BYTES: usize = 64;

/// Failure returned by the shared provider HTTP helper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HttpError {
    Transport(String),
    Status(u16),
    Backoff { until: i64 },
    Decode(String),
}

/// Passes on an answer that carries the list at `pointer`. An answer without
/// it is an error, so it never replaces cached data like an empty list would.
pub(crate) fn with_list(payload: Value, pointer: &str) -> Result<Value, HttpError> {
    if payload.pointer(pointer).is_some_and(Value::is_array) {
        Ok(payload)
    } else {
        Err(HttpError::Decode(format!("the list `{pointer}` is missing")))
    }
}

/// `GET url`, parsed as JSON, with bounded retry on transient failures and
/// per-provider backoff via `gate`.
pub(crate) fn http_get_json(gate: Gate, url: &str, route: &str, user_agent: Option<&str>) -> Result<Value, HttpError> {
    http_get_json_redacted(gate, url, url, None, route, user_agent)
}

/// [`http_get_json`] logging `log_url` in place of `url` and redacting `secret`
/// from any decode or transport error message.
pub(crate) fn http_get_json_redacted(
    gate: Gate,
    url: &str,
    log_url: &str,
    secret: Option<&str>,
    route: &str,
    user_agent: Option<&str>,
) -> Result<Value, HttpError> {
    http_get_json_policy(gate, url, log_url, secret, route, user_agent, HTTP_MAX_ATTEMPTS, HTTP_TIMEOUT, None)
}

/// [`http_get_json_redacted`] with a caller-chosen attempt count, per-attempt
/// timeout and optional total timeout. A hook that answers a player may send
/// exactly one attempt per URL with timeouts that keep every request of the
/// call inside the hook deadline; the backoff gate and the status handling
/// stay the same.
#[allow(clippy::too_many_arguments)]
pub(crate) fn http_get_json_policy(
    gate: Gate,
    url: &str,
    log_url: &str,
    secret: Option<&str>,
    route: &str,
    user_agent: Option<&str>,
    attempts: u32,
    timeout: Duration,
    total_timeout: Option<Duration>,
) -> Result<Value, HttpError> {
    if let Some(until) = gate.active(clock::now_unix()) {
        return Err(HttpError::Backoff { until });
    }
    let label = gate.label();
    let mut last = HttpError::Transport("no attempt was made".to_string());
    for _ in 0..attempts.max(1) {
        let request = http::Client::new().timeout(timeout).get(url).header("accept", "application/json");
        let request = match user_agent {
            Some(agent) => request.header("user-agent", agent),
            None => request,
        };
        let request = match total_timeout {
            Some(total) => request.total_timeout(total),
            None => request,
        };
        match request.send() {
            Ok(response) if response.is_success() => {
                gate.reset();
                return response
                    .json::<Value>()
                    .map_err(|err| HttpError::Decode(redact_message(err.to_string(), url, log_url, secret)));
            }
            Ok(response) => {
                let status = response.status();
                // A 429 asks for a pause; a 5xx asks for a retry.
                if status == 429 {
                    let until = gate.start(clock::now_unix(), response.header("retry-after"));
                    info!("{label} {log_url} answered {status}, no request before {until}");
                    return Err(HttpError::Backoff { until });
                }
                if status == 403 {
                    return match gate.record_forbidden(route, clock::now_unix(), response.header("retry-after")) {
                        Some(until) => {
                            let limit = gate.forbidden_limit();
                            info!(
                                "{label} {log_url} answered {status} {limit} times in a row, no request before {until}"
                            );
                            Err(HttpError::Backoff { until })
                        }
                        None => {
                            debug!("{label} {log_url} answered {status}, the answer is not retried");
                            Err(HttpError::Status(status))
                        }
                    };
                }
                if status < 500 {
                    return Err(HttpError::Status(status));
                }
                last = HttpError::Status(status);
                debug!("{label} {log_url} answered {status}, retrying");
            }
            Err(err) => {
                let message = redact_message(err.to_string(), url, log_url, secret);
                debug!("{label} {log_url} failed: {message}");
                last = HttpError::Transport(message);
            }
        }
    }
    Err(last)
}

fn redact_message(message: String, url: &str, log_url: &str, secret: Option<&str>) -> String {
    let mut out = if url != log_url && !url.is_empty() { message.replace(url, log_url) } else { message };
    if let Some(secret) = secret.filter(|value| !value.is_empty()) {
        out = out.replace(&format!("/{secret}/"), "/***/");
    }
    out
}

/// Validates a provider id as a URL path segment: `[A-Za-z0-9_-]`, at most
/// [`MAX_ID_BYTES`] characters.
pub(crate) fn validate_path_id(id: &str) -> Result<&str, String> {
    let id = id.trim();
    let valid = !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id.chars().all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '-');
    if valid {
        Ok(id)
    } else {
        Err(id.to_string())
    }
}

/// A trimmed string field, empty when absent.
pub(crate) fn text(value: &Value, key: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string()
}

/// A string field, `None` when absent or blank.
pub(crate) fn non_empty(value: &Value, key: &str) -> Option<String> {
    let value = text(value, key);
    (!value.is_empty()).then_some(value)
}

/// An identifier field read from either a string or an integer JSON value.
pub(crate) fn id_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let text = text.trim();
        return (!text.is_empty()).then(|| text.to_string());
    }
    value.as_i64().map(|id| id.to_string())
}

/// The placeholder competitor that stands for a single-entry racing or
/// tournament event itself.
pub(crate) fn placeholder_team(
    id: &str,
    provider: &str,
    name: &str,
    short_name: &str,
    league: &str,
    sport: &str,
) -> Team {
    Team {
        id: id.to_string(),
        provider: provider.to_string(),
        name: name.to_string(),
        short_name: short_name.chars().take(20).collect(),
        abbreviation: event_abbrev(name),
        league: league.to_string(),
        sport: sport.to_string(),
        ..Team::default()
    }
}

/// Initials of the significant words of an event name, or its first letters when
/// it is one word.
fn event_abbrev(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().filter(|word| word.chars().count() > 2).collect();
    if words.len() >= 2 {
        words.iter().take(4).filter_map(|word| word.chars().next()).flat_map(char::to_uppercase).collect()
    } else {
        name.chars().take(6).collect::<String>().to_uppercase()
    }
}

/// Which upstream API serves a league.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    /// ESPN site API.
    Espn,
    /// OpenLigaDB REST API.
    OpenLigaDb,
    /// Jolpica-F1 Ergast-compatible API.
    Jolpica,
    /// TheSportsDB JSON API.
    TheSportsDb,
    /// MLB Stats API.
    MlbStats,
    /// HockeyTech feed API.
    HockeyTech,
    /// NASCAR schedule feed.
    Nascar,
    /// Squiggle AFL API.
    Squiggle,
    /// Bell Media TSN widget API.
    BellMedia,
}

impl ProviderKind {
    /// Resolves the provider for `league_code` from the built-in league table.
    ///
    /// A known row uses its `provider` field; an unrecognized provider value is
    /// logged and returns `None`. A code absent from the table resolves to
    /// [`Self::Espn`] only when it is a dotted soccer slug (`eng.2`).
    #[must_use]
    pub fn of(league_code: &str) -> Option<Self> { Self::of_in(leagues::all(), league_code) }

    pub(crate) fn of_in(table: &[League], league_code: &str) -> Option<Self> {
        let code = league_code.trim();
        if code.is_empty() {
            return None;
        }
        if let Some(row) = table.iter().find(|league| league.league_code.eq_ignore_ascii_case(code)) {
            if row.is_espn() {
                return Some(Self::Espn);
            }
            let provider = row.provider.trim();
            if provider.eq_ignore_ascii_case(openligadb::PROVIDER) {
                return Some(Self::OpenLigaDb);
            }
            if provider.eq_ignore_ascii_case(jolpica::PROVIDER) {
                return Some(Self::Jolpica);
            }
            if provider.eq_ignore_ascii_case(thesportsdb::PROVIDER) {
                return Some(Self::TheSportsDb);
            }
            if provider.eq_ignore_ascii_case(mlbstats::PROVIDER) {
                return Some(Self::MlbStats);
            }
            if provider.eq_ignore_ascii_case(hockeytech::PROVIDER) {
                return Some(Self::HockeyTech);
            }
            if provider.eq_ignore_ascii_case(nascar::PROVIDER) {
                return Some(Self::Nascar);
            }
            if provider.eq_ignore_ascii_case(squiggle::PROVIDER) {
                return Some(Self::Squiggle);
            }
            if provider.eq_ignore_ascii_case(bellmedia::PROVIDER) {
                return Some(Self::BellMedia);
            }
            warn!("league `{code}` names unknown provider `{provider}`, skipping it");
            return None;
        }
        code.contains('.').then_some(Self::Espn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn resolves_espn_rows_and_unknown_dotted_codes() {
        assert_eq!(ProviderKind::of("nfl"), Some(ProviderKind::Espn));
        assert_eq!(ProviderKind::of(" NFL "), Some(ProviderKind::Espn));
        assert_eq!(ProviderKind::of("eng.2"), Some(ProviderKind::Espn));
        assert_eq!(ProviderKind::of("epl"), None);
        assert_eq!(ProviderKind::of(""), None);
    }

    #[test]
    fn resolves_openligadb_and_warns_on_unknown_provider_strings() {
        mock::reset();
        let rows: Vec<League> = serde_json::from_str(
            r#"[
                {"league_code": "ger.3", "provider": "openligadb", "provider_league_id": "bl3"},
                {"league_code": "ger.w.1", "provider": "OpenLigaDB", "provider_league_id": "ffb1"},
                {"league_code": "f1-jolpica", "provider": "Jolpica", "provider_league_id": "f1"},
                {"league_code": "super-league", "provider": "thesportsdb", "provider_league_id": "4415"},
                {"league_code": "rfl-championship", "provider": "TheSportsDB", "provider_league_id": "4589"},
                {"league_code": "milb-aaa", "provider": "mlbstats", "provider_league_id": "11"},
                {"league_code": "echl", "provider": "HockeyTech", "provider_league_id": "echl"},
                {"league_code": "nascar-cup", "provider": "nascar", "provider_league_id": "1"},
                {"league_code": "afl", "provider": "Squiggle", "provider_league_id": "afl"},
                {"league_code": "ohl", "provider": "BellMedia", "provider_league_id": "ohl"},
                {"league_code": "bad.1", "provider": "nosuchprovider", "provider_league_id": "1"}
            ]"#,
        )
        .expect("rows parse");

        assert_eq!(ProviderKind::of_in(&rows, "ger.3"), Some(ProviderKind::OpenLigaDb));
        assert_eq!(ProviderKind::of_in(&rows, "GER.W.1"), Some(ProviderKind::OpenLigaDb));
        assert_eq!(ProviderKind::of_in(&rows, "f1-jolpica"), Some(ProviderKind::Jolpica));
        assert_eq!(ProviderKind::of_in(&rows, "super-league"), Some(ProviderKind::TheSportsDb));
        assert_eq!(ProviderKind::of_in(&rows, "RFL-CHAMPIONSHIP"), Some(ProviderKind::TheSportsDb));
        assert_eq!(ProviderKind::of_in(&rows, "milb-aaa"), Some(ProviderKind::MlbStats));
        assert_eq!(ProviderKind::of_in(&rows, "ECHL"), Some(ProviderKind::HockeyTech));
        assert_eq!(ProviderKind::of_in(&rows, "nascar-cup"), Some(ProviderKind::Nascar));
        assert_eq!(ProviderKind::of_in(&rows, "afl"), Some(ProviderKind::Squiggle));
        assert_eq!(ProviderKind::of_in(&rows, "OHL"), Some(ProviderKind::BellMedia));
        assert_eq!(ProviderKind::of_in(&rows, "bad.1"), None);
        assert!(
            mock::logs().iter().any(|entry| entry.message.contains("unknown provider `nosuchprovider`")),
            "an unrecognized provider string is logged"
        );
        // The built-in rows of the new providers resolve to their modules.
        assert_eq!(ProviderKind::of("echl"), Some(ProviderKind::HockeyTech));
        assert_eq!(ProviderKind::of("milb-aaa"), Some(ProviderKind::MlbStats));
        assert_eq!(ProviderKind::of("nascar-truck"), Some(ProviderKind::Nascar));
        assert_eq!(ProviderKind::of("afl"), Some(ProviderKind::Squiggle));
        assert_eq!(ProviderKind::of("cfl"), Some(ProviderKind::BellMedia));
        assert_eq!(ProviderKind::of("ohl"), Some(ProviderKind::BellMedia));
        assert_eq!(ProviderKind::of("qmjhl"), Some(ProviderKind::BellMedia));
        assert_eq!(ProviderKind::of("mlb"), Some(ProviderKind::Espn), "ESPN keeps the leagues it serves");
    }

    #[test]
    fn redact_message_keeps_plain_numbers_and_redacts_url_segment() {
        let url = "https://example.test/api/v1/json/123/eventsday.php?d=2026-07-04&l=4415";
        let log_url = "https://example.test/api/v1/json/***/eventsday.php?d=2026-07-04&l=4415";
        let raw = "GET https://example.test/api/v1/json/123/eventsday.php?d=2026-07-04&l=4415 failed at https://mirror.test/123/events: expected value at line 1 column 123";
        let redacted = redact_message(raw.to_string(), url, log_url, Some("123"));
        assert_eq!(
            redacted,
            "GET https://example.test/api/v1/json/***/eventsday.php?d=2026-07-04&l=4415 failed at https://mirror.test/***/events: expected value at line 1 column 123"
        );
    }
}
