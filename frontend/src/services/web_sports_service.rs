use crate::{
    error::{Error, ErrorInfo},
    services::{get_base_href, request_delete_raw, request_get, request_post_raw, request_put_raw, RawResponse},
};
use log::error;
use serde::{Deserialize, Serialize};
use shared::{
    model::{PlayerCapabilitiesDto, PlayerTeamDto, PlayerTeamRequest},
    utils::{concat_path_leading_slash, percent_encode_unreserved},
};

/// The player-audience plugin method behind the sports page and the home row.
pub const SPORTS_PLUGIN: &str = "matchday";
/// The method whose events the sports page shows.
pub const SPORTS_METHOD: &str = "get-player-events";
/// Events asked for on one shown day.
pub const SPORTS_DAY_LIMIT: usize = 500;
/// Wait after a `429` without a usable `Retry-After` header.
pub const RATE_LIMIT_DEFAULT_WAIT_SECS: u64 = 60;

/// Whether the capabilities list the sports method for the caller.
pub fn sports_available(capabilities: &PlayerCapabilitiesDto) -> bool {
    capabilities.plugin_rpc.iter().any(|entry| entry.plugin == SPORTS_PLUGIN && entry.method == SPORTS_METHOD)
}

pub fn player_events_path(base_href: &str) -> String {
    concat_path_leading_slash(base_href, &format!("api/v1/me/plugins/{SPORTS_PLUGIN}/rpc/{SPORTS_METHOD}"))
}

pub fn teams_path(base_href: &str) -> String { concat_path_leading_slash(base_href, "api/v1/me/shelf/teams") }

/// One favourite team path; the team key is one path segment, so it is encoded.
pub fn team_item_path(base_href: &str, id: &str) -> String {
    format!("{}/{}", teams_path(base_href), percent_encode_unreserved(id))
}

/// Request of `get-player-events`. Every field is optional on the server.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PlayerEventsRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub league: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

impl PlayerEventsRequest {
    /// One day without a league filter: the league chips filter the answer locally.
    pub fn for_day(day: &str) -> Self {
        Self {
            from: Some(day.to_string()),
            to: Some(day.to_string()),
            league: None,
            live_only: None,
            limit: Some(SPORTS_DAY_LIMIT),
        }
    }

    /// One league on one day, asked again when the unfiltered answer was cut short.
    pub fn for_day_and_league(day: &str, league: &str) -> Self {
        Self { league: Some(league.to_string()), ..Self::for_day(day) }
    }

    /// Live events only, for the home row.
    pub fn live(limit: usize) -> Self { Self { live_only: Some(true), limit: Some(limit), ..Self::default() } }
}

/// One league of the player answer, also without an event in the range.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsLeague {
    #[serde(default)]
    pub code: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub short_name: Option<String>,
    #[serde(default)]
    pub logo: Option<String>,
}

impl SportsLeague {
    /// The short chip label: the short name when the table has one, else the full name.
    pub fn short_label(&self) -> &str {
        self.short_name.as_deref().filter(|text| !text.trim().is_empty()).unwrap_or(&self.name)
    }
}

/// One side of an event. The `id` is the favourite team key.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsTeam {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub abbreviation: String,
    #[serde(default)]
    pub logo: Option<String>,
    #[serde(default)]
    pub score: Option<i64>,
}

/// One channel of the caller's playlist, resolved by the host from the plugin reference.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsChannel {
    #[serde(default)]
    pub virtual_id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub logo: Option<String>,
}

/// One channel reference of an event, with the host-resolved channel when the playlist carries it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsChannelRef {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub segment: Option<String>,
    #[serde(default)]
    pub team: Option<String>,
    #[serde(default)]
    pub channel: Option<SportsChannel>,
}

/// One event of the player answer. `status` stays raw text, so an unknown value cannot break the answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsEvent {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub league: String,
    #[serde(default)]
    pub sport: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub start: i64,
    #[serde(default)]
    pub end: i64,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub period: Option<i64>,
    #[serde(default)]
    pub clock: Option<String>,
    #[serde(default)]
    pub home: Option<SportsTeam>,
    #[serde(default)]
    pub away: Option<SportsTeam>,
    #[serde(default)]
    pub circuit: Option<String>,
    #[serde(default)]
    pub sessions: Vec<String>,
    #[serde(default)]
    pub tournament: Option<String>,
    #[serde(default)]
    pub round: Option<String>,
    #[serde(default)]
    pub weight_class: Option<String>,
    #[serde(default)]
    pub updated: Option<i64>,
    #[serde(default)]
    pub channels: Vec<SportsChannelRef>,
    #[serde(default)]
    pub channels_truncated: bool,
}

/// The answer of `get-player-events`, read leniently: missing fields default, unknown fields are ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct SportsEventsAnswer {
    #[serde(default)]
    pub now: i64,
    #[serde(default)]
    pub timezone: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub leagues: Vec<SportsLeague>,
    #[serde(default)]
    pub events: Vec<SportsEvent>,
    #[serde(default)]
    pub truncated: bool,
    #[serde(default)]
    pub skipped_oversized: usize,
}

/// Failure of one `get-player-events` call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlayerEventsError {
    /// The server refused or did not answer; shown data stays as it is.
    #[default]
    Failed,
    /// More than 30 calls in a minute; wait at least this many seconds before the next call.
    RateLimited { retry_after_secs: u64 },
}

/// Reads one raw `get-player-events` answer: `429` keeps its retry delay, other failures stay plain.
pub fn parse_player_events_response(response: &RawResponse) -> Result<SportsEventsAnswer, PlayerEventsError> {
    if response.status == 429 {
        let retry_after_secs =
            response.retry_after_secs.filter(|secs| *secs > 0).unwrap_or(RATE_LIMIT_DEFAULT_WAIT_SECS);
        return Err(PlayerEventsError::RateLimited { retry_after_secs });
    }
    if !(200..300).contains(&response.status) {
        return Err(PlayerEventsError::Failed);
    }
    serde_json::from_str(&response.body).map_err(|_| PlayerEventsError::Failed)
}

/// Failure returned when adding or removing a favourite team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TeamWriteError {
    TooManyTeams,
    Failed,
}

pub fn parse_team_write_response(response: &RawResponse) -> Result<(), TeamWriteError> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    if response.status == 409
        && serde_json::from_str::<ErrorInfo>(&response.body).is_ok_and(|info| info.error == "too_many_teams")
    {
        return Err(TeamWriteError::TooManyTeams);
    }
    Err(TeamWriteError::Failed)
}

/// Reads the sports events of the caller and their favourite teams.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSportsService {
    base_href: String,
}

impl Default for WebSportsService {
    fn default() -> Self { Self::new() }
}

impl WebSportsService {
    pub fn new() -> Self { Self { base_href: get_base_href() } }

    #[cfg(test)]
    fn with_base(base_href: &str) -> Self { Self { base_href: base_href.to_string() } }

    pub async fn player_events(&self, request: &PlayerEventsRequest) -> Result<SportsEventsAnswer, PlayerEventsError> {
        let url = player_events_path(&self.base_href);
        let response = request_post_raw(&url, request).await.map_err(|err| {
            error!("{err}");
            PlayerEventsError::Failed
        })?;
        parse_player_events_response(&response)
    }

    /// All favourite teams of the caller, newest first (at most 100 on the server).
    pub async fn list_teams(&self) -> Result<Option<Vec<PlayerTeamDto>>, Error> {
        let url = teams_path(&self.base_href);
        request_get::<Vec<PlayerTeamDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn add_team(&self, id: &str, body: &PlayerTeamRequest) -> Result<(), TeamWriteError> {
        let url = team_item_path(&self.base_href, id);
        let response = request_put_raw(&url, body).await.map_err(|err| {
            error!("{err}");
            TeamWriteError::Failed
        })?;
        parse_team_write_response(&response)
    }

    pub async fn remove_team(&self, id: &str) -> Result<(), TeamWriteError> {
        let url = team_item_path(&self.base_href, id);
        let response = request_delete_raw(&url).await.map_err(|err| {
            error!("{err}");
            TeamWriteError::Failed
        })?;
        parse_team_write_response(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::RawResponse;
    use shared::model::PluginRpcCapabilityDto;

    fn raw(status: u16, body: &str, retry_after_secs: Option<u64>) -> RawResponse {
        RawResponse { status, body: body.to_string(), retry_after_secs }
    }

    #[test]
    fn sports_paths_respect_base_href_and_encode_the_team_id() {
        assert_eq!(player_events_path("/tp"), "/tp/api/v1/me/plugins/matchday/rpc/get-player-events");
        assert_eq!(player_events_path(""), "/api/v1/me/plugins/matchday/rpc/get-player-events");
        assert_eq!(team_item_path("/tp/", "espn:football:12"), "/tp/api/v1/me/shelf/teams/espn%3Afootball%3A12");
        assert_eq!(teams_path(""), "/api/v1/me/shelf/teams");
    }

    #[test]
    fn day_requests_ask_one_day_with_the_full_limit() {
        assert_eq!(
            PlayerEventsRequest::for_day("2026-11-29"),
            PlayerEventsRequest {
                from: Some("2026-11-29".to_string()),
                to: Some("2026-11-29".to_string()),
                league: None,
                live_only: None,
                limit: Some(500),
            }
        );
        assert_eq!(PlayerEventsRequest::for_day_and_league("2026-11-29", "nfl").league.as_deref(), Some("nfl"));
        assert_eq!(PlayerEventsRequest::live(20).live_only, Some(true));
        assert_eq!(PlayerEventsRequest::default().from, None, "the first answer is asked without dates");
    }

    #[test]
    fn an_unknown_status_and_unknown_fields_do_not_break_the_answer() {
        let body = r#"{
            "now": 1795953600, "timezone": "Europe/Berlin", "from": "2026-11-29", "to": "2026-11-29",
            "leagues": [{"code": "nfl", "name": "National Football League", "short_name": "NFL"}],
            "events": [{
                "id": "1", "league": "nfl", "sport": "football", "name": "A at B", "start": 10, "end": 20,
                "status": "mystery", "future_field": true,
                "home": {"id": "espn:football:12", "name": "B", "score": 3},
                "channels": [{"kind": "event", "channel": {"virtual_id": 7, "name": "Main TV"}}]
            }],
            "truncated": true, "surprise": 1
        }"#;
        let answer = parse_player_events_response(&raw(200, body, None)).expect("the answer parses");
        assert_eq!(answer.events.len(), 1);
        assert_eq!(answer.events[0].status, "mystery");
        assert_eq!(answer.events[0].home.as_ref().map(|team| team.id.as_deref()), Some(Some("espn:football:12")));
        assert_eq!(answer.events[0].channels[0].channel.as_ref().map(|channel| channel.virtual_id), Some(7));
        assert!(answer.truncated);
        assert_eq!(answer.leagues[0].short_label(), "NFL");
        assert_eq!(answer.leagues[0].logo, None);
    }

    #[test]
    fn missing_fields_default_to_empty_values() {
        let answer = parse_player_events_response(&raw(200, "{}", None)).expect("an empty answer parses");
        assert_eq!(answer, SportsEventsAnswer::default());
        assert_eq!(parse_player_events_response(&raw(200, "not json", None)), Err(PlayerEventsError::Failed));
        assert_eq!(parse_player_events_response(&raw(500, "{}", None)), Err(PlayerEventsError::Failed));
    }

    #[test]
    fn a_429_waits_for_the_header_or_sixty_seconds() {
        assert_eq!(
            parse_player_events_response(&raw(429, "{}", Some(12))),
            Err(PlayerEventsError::RateLimited { retry_after_secs: 12 })
        );
        assert_eq!(
            parse_player_events_response(&raw(429, "{}", None)),
            Err(PlayerEventsError::RateLimited { retry_after_secs: 60 })
        );
        assert_eq!(
            parse_player_events_response(&raw(429, "{}", Some(0))),
            Err(PlayerEventsError::RateLimited { retry_after_secs: 60 })
        );
    }

    #[test]
    fn parse_team_write_response_distinguishes_too_many_teams() {
        assert_eq!(parse_team_write_response(&raw(204, "", None)), Ok(()));
        assert_eq!(
            parse_team_write_response(&raw(409, r#"{"error":"too_many_teams"}"#, None)),
            Err(TeamWriteError::TooManyTeams)
        );
        assert_eq!(
            parse_team_write_response(&raw(409, r#"{"error":"too_many_favourites"}"#, None)),
            Err(TeamWriteError::Failed)
        );
        assert_eq!(
            parse_team_write_response(&raw(400, r#"{"error":"invalid_team"}"#, None)),
            Err(TeamWriteError::Failed)
        );
    }

    #[test]
    fn sports_available_needs_the_exact_plugin_and_method() {
        let legacy = r#"{"source_switch":true,"joinable_streams":false,"recording":"none",
            "free_shared_joins":false,"max_free_shared_joins":1,"watch_progress":true,"event_stream":false,
            "stream_split":false,"effective_permissions":[],"max_connections":2,"active_connections":0,
            "shared_joins":0,"free_shared_joins_in_use":0,"share_live_streams":false,
            "source_switch_protocols":[],"recording_enabled":false}"#;
        let mut capabilities: PlayerCapabilitiesDto = serde_json::from_str(legacy).expect("legacy capabilities parse");
        assert!(!sports_available(&capabilities));
        capabilities.plugin_rpc =
            vec![PluginRpcCapabilityDto { plugin: "matchday".to_string(), method: "get-events".to_string() }];
        assert!(!sports_available(&capabilities), "the admin method does not open the page");
        capabilities.plugin_rpc[0].method = "get-player-events".to_string();
        assert!(sports_available(&capabilities));
        capabilities.plugin_rpc[0].plugin = "other".to_string();
        assert!(!sports_available(&capabilities));
    }

    #[test]
    fn the_service_keeps_the_web_ui_prefix() {
        let service = WebSportsService::with_base("/tp");
        assert_eq!(player_events_path(&service.base_href), "/tp/api/v1/me/plugins/matchday/rpc/get-player-events");
    }
}
