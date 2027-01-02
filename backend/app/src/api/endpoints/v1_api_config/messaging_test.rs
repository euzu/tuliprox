use crate::api::model::AppState;
use axum::response::IntoResponse;
use std::sync::Arc;

/// Request body for `POST /config/messaging/test`.
#[derive(serde::Deserialize)]
pub struct MessagingTestRequest {
    /// Event id to simulate. Defaults to `system.info`.
    #[serde(default)]
    pub event: Option<String>,
    /// Restrict to one channel by its stable id (`telegram`, `discord`, ...).
    /// Absent means every configured channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// Render only, send nothing. Lets a template be iterated without
    /// spamming a channel.
    #[serde(default)]
    pub preview: bool,
}

/// What one channel did with the test event.
#[derive(serde::Serialize)]
pub struct MessagingTestChannelResult {
    pub channel: String,
    /// `delivered`, `skipped`, `retry`, `permanent`, or `preview`.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Exactly what the channel was asked to send.
    pub rendered: String,
    /// Whether an operator template produced `rendered`.
    pub templated: bool,
}

#[derive(serde::Serialize)]
pub struct MessagingTestResponse {
    pub event: String,
    pub severity: String,
    pub results: Vec<MessagingTestChannelResult>,
}

/// Send (or render) a test notification.
///
/// Messaging config previously had no feedback loop shorter than "save it
/// and wait for something to break". `preview` renders without sending, so a
/// template can be iterated safely.
pub(super) async fn test_messaging(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::Json(request): axum::Json<MessagingTestRequest>,
) -> impl axum::response::IntoResponse {
    let requested = request.event.as_deref().unwrap_or("system.info");
    let Some(event_id) = shared::model::notification::EventId::from_wire(requested) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": format!("unknown event `{requested}`"),
            })),
        )
            .into_response();
    };

    let event = tuliprox_messaging::test_event(event_id);
    let client = app_state.http_clients.default.load();
    let results = tuliprox_messaging::render_and_send_test(
        &app_state.app_config,
        &client,
        &event,
        request.channel.as_deref(),
        request.preview,
    )
    .await;

    let response = MessagingTestResponse {
        event: event.id.to_string(),
        severity: event.severity.to_string(),
        results: results
            .into_iter()
            .map(|outcome| MessagingTestChannelResult {
                channel: outcome.channel,
                outcome: outcome.outcome,
                reason: outcome.reason,
                rendered: outcome.rendered,
                templated: outcome.templated,
            })
            .collect(),
    };
    (axum::http::StatusCode::OK, axum::Json(response)).into_response()
}
