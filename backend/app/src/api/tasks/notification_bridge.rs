//! Bridges the in-process event bus onto the notification pipeline.
//!
//! `EventMessage` already carries fourteen variants from thirteen emitters -
//! playlist updates, config changes, library scans, user connections,
//! metadata updates, recording changes - and every one of them reached the
//! Web UI over the websocket and nowhere else. Meanwhile the notification
//! side had six emitters of its own.
//!
//! One subscriber closes that gap: every bus event becomes notifiable, and
//! every future `EventMessage` variant comes along for free.
//!
//! Three things keep it from being a firehose:
//!
//! * high-frequency variants (progress ticks, download deltas, periodic
//!   system info) map to terminal events only, or to nothing;
//! * everything defaults to unsubscribed, so an upgrade does not silently
//!   start messaging people;
//! * the broadcast channel has capacity 10, so a slow subscriber must
//!   survive `Lagged` rather than dying and taking the bridge with it.

use crate::api::model::AppState;
use log::{debug, warn};
use shared::model::{
    notification::{EventId, Severity},
    AuthAuditEvent, AuthAuditOutcome, ConnectionDenied, EventKind, EventKindMask, EventMessage, JobAlertDto,
    JobAlertReason, LibraryScanSummaryStatus, MetadataUpdateFailure, PluginUpdateEvent, PluginUpdateOutcome,
    ProviderFetchFailure, ProviderPoolExhausted, ProviderPriorityFallback, ScheduledTaskFailure, ServerLifecycleEvent,
    ServerLifecycleState, StreamProbeFailure, StreamProbeFailureReason, UserLifecycleEvent, UserLifecycleState,
    WatchDisabled, WatchDisabledReason, WatchUnmatched,
};
use std::{fmt::Write, sync::Arc};
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;
use tuliprox_core::model::{MessageContent, NotificationEvent, ProcessingStats};

/// Subscribe to the event bus and forward what the config asks for.
pub fn spawn_notification_bridge(app_state: &Arc<AppState>, cancel_token: &CancellationToken) {
    let mut receiver = app_state.event_manager.subscribe_filtered(NOTIFIABLE_KINDS);
    let app_state = Arc::clone(app_state);
    let cancel_token = cancel_token.clone();
    tokio::spawn(async move {
        loop {
            let message = tokio::select! {
                () = cancel_token.cancelled() => break,
                message = receiver.recv() => message,
            };
            match message {
                Ok(message) => {
                    if let Some(event) = to_notification(&message) {
                        let client = app_state.http_clients.default.load();
                        tuliprox_messaging::send_event(&app_state.app_config, &client, event).await;
                    }
                }
                // Capacity is 10. Falling behind must not kill the bridge -
                // report the gap and keep going.
                Err(RecvError::Lagged(skipped)) => {
                    app_state.event_manager.stats().record_lag(skipped);
                    warn!("Notification bridge fell behind and skipped {skipped} event(s)");
                }
                Err(RecvError::Closed) => break,
            }
        }
        debug!("Notification bridge stopped");
    });
}

/// The kinds this bridge can turn into a notification.
///
/// The four high-frequency kinds are deliberately absent rather than
/// filtered inside `to_notification`: excluding them here means the bus
/// never wakes this task for a progress tick at all, which under a playlist
/// refresh is most of the traffic on the channel.
///
/// Keep in step with the `None` arms below - the test at the bottom of this
/// file asserts they agree.
const NOTIFIABLE_KINDS: EventKindMask = EventKindMask::new()
    .with(EventKind::DiskAlert)
    .with(EventKind::ConfigReloadFailed)
    .with(EventKind::PlaylistWatchChanged)
    .with(EventKind::PlaylistWatchDisabled)
    .with(EventKind::PlaylistWatchUnmatched)
    .with(EventKind::ProviderAccountStatus)
    .with(EventKind::ProviderAccountExpiring)
    .with(EventKind::ProviderAccountExpired)
    .with(EventKind::ProviderAccountMismatch)
    .with(EventKind::ProviderFetchFailed)
    .with(EventKind::ProviderPoolExhausted)
    .with(EventKind::ProviderPriorityFallback)
    .with(EventKind::ServerError)
    .with(EventKind::ServerStarted)
    .with(EventKind::ServerShutdown)
    .with(EventKind::PlaylistUpdate)
    .with(EventKind::ConfigChange)
    .with(EventKind::LibraryScanProgress)
    .with(EventKind::LibraryScanFailed)
    .with(EventKind::InputMetadataUpdatesStarted)
    .with(EventKind::InputMetadataUpdatesCompleted)
    .with(EventKind::InputMetadataUpdatesFailed)
    .with(EventKind::ActiveUser)
    .with(EventKind::ActiveProvider)
    .with(EventKind::RecordingChanged)
    .with(EventKind::RecordingRulesChanged)
    .with(EventKind::MaintenanceChanged)
    .with(EventKind::UserCreated)
    .with(EventKind::UserUpdated)
    .with(EventKind::UserDeleted)
    .with(EventKind::UserExpiring)
    .with(EventKind::UserExpired)
    .with(EventKind::AccountExpirySummary)
    .with(EventKind::ConnectionDenied)
    .with(EventKind::StreamProbeFailed)
    .with(EventKind::ScheduledTaskFailed)
    .with(EventKind::JobAlert)
    .with(EventKind::PluginUpdateAvailable)
    .with(EventKind::PluginUpdateApplied)
    .with(EventKind::PluginUpdateFailed)
    .with(EventKind::AuthSignInSucceeded)
    .with(EventKind::AuthSignInFailed)
    .with(EventKind::AuthSignInThrottled)
    .with(EventKind::AuthPermissionDenied);

/// Map a bus event onto a notification, or `None` to ignore it.
///
/// `None` is the right answer for the high-frequency variants: progress
/// ticks and download deltas fire many times per operation and carry
/// nothing an operator wants pushed to a phone. Their terminal counterparts
/// are what get through.
// Two arms return `None` for different reasons - one because delivery is
// owned by the durable recording path, one because the event declared itself
// non-notifiable. Merging them would collapse that distinction into a list of
// variants with no way to tell which is which.
#[allow(clippy::match_same_arms)]
#[must_use]
// One arm per `EventMessage` variant and no logic beyond dispatch: the
// wording lives in the builders below. It is long because the taxonomy is,
// and splitting a routing table in half only hides which variants are handled.
#[allow(clippy::too_many_lines)]
pub fn to_notification(message: &EventMessage) -> Option<NotificationEvent> {
    // Which notification an event *is* belongs to the event; this function
    // only decides how to word it and what to attach. `None` here means the
    // event declared itself non-notifiable, so there is no second table to
    // keep in step.
    let id = message.notification_id()?;
    match message {
        EventMessage::ServerError(error) => {
            Some(NotificationEvent::new(id, first_line(error), error.clone()).with_severity(message.severity()))
        }

        // Rendered through `ProcessingStats` so the "Stats"/"Error"
        // templates - which read `fields.stats` - see exactly the shape the
        // separate stats message used to hand them. The id and severity come
        // from the event, because the pipeline's own `PlaylistUpdateState` is
        // a better answer than re-deriving the outcome from which fields
        // happen to be populated.
        EventMessage::PlaylistUpdate(summary) => {
            let content = MessageContent::ProcessingStats(ProcessingStats {
                stats: (!summary.stats.is_empty()).then(|| summary.stats.clone()),
                errors: summary.error.clone(),
            });
            let mut event = NotificationEvent::from_content(&content);
            event.id = id;
            event.severity = message.severity();
            Some(event)
        }

        EventMessage::ConfigChange(config_type) => {
            let title = format!("Configuration reloaded: {config_type}");
            Some(
                NotificationEvent::new(id, title.clone(), title)
                    // One reload of the same file is one piece of news, however
                    // many times the watcher fires for it.
                    .with_dedup_key(format!("config:{config_type}"))
                    .with_fields(&ConfigTypeField { config_type: config_type.to_string() }),
            )
        }

        EventMessage::LibraryScanProgress(event) => {
            // Progress ticks are not news; the finished scan is - and a scan
            // that failed is not a scan that finished. `id` already carries
            // the distinction, so the wording only has to follow it.
            let summary = &event.summary;
            let title = match summary.status {
                LibraryScanSummaryStatus::Success => "Library scan finished".to_string(),
                LibraryScanSummaryStatus::Error => format!("Library scan failed: {}", summary.message),
            };
            Some(NotificationEvent::new(id, title.clone(), title).with_fields(summary))
        }

        EventMessage::ServerLifecycle(event) => Some(server_lifecycle_notification(id, event)),

        EventMessage::InputMetadataUpdatesStarted(input) => {
            let title = format!("Metadata update started for {input}");
            Some(NotificationEvent::new(id, title.clone(), title))
        }
        EventMessage::InputMetadataUpdatesCompleted(input) => {
            let title = format!("Metadata update finished for {input}");
            Some(NotificationEvent::new(id, title.clone(), title))
        }
        EventMessage::InputMetadataUpdatesFailed(failure) => {
            Some(metadata_failure_notification(id, failure, message.severity()))
        }

        EventMessage::ActiveUser(change) => {
            let title = "User connection changed".to_string();
            Some(NotificationEvent::new(id, title.clone(), title).with_fields(change))
        }
        EventMessage::ActiveProvider(name, count) => {
            let title = format!("Provider {name} now has {count} active connection(s)");
            Some(NotificationEvent::new(id, title.clone(), title))
        }

        EventMessage::RecordingChanged => {
            let title = "Recording queue changed".to_string();
            Some(NotificationEvent::new(id, title.clone(), title))
        }
        EventMessage::RecordingRulesChanged => {
            let title = "Recording rules changed".to_string();
            Some(NotificationEvent::new(id, title.clone(), title))
        }
        EventMessage::MaintenanceChanged(entries) => {
            let title = if entries.is_empty() {
                "No input in maintenance".to_string()
            } else {
                let names: Vec<&str> = entries.keys().map(String::as_str).collect();
                format!("Inputs in maintenance: {}", names.join(", "))
            };
            Some(NotificationEvent::new(id, title.clone(), title))
        }

        // Events that already have a `MessageContent` shape reuse its
        // builders: `from_content` is what built their title, body and
        // template fields before, and rebuilding that here by hand would be a
        // second copy free to drift from the templates that render it. Watch
        // changes use the same builders through a borrowing entry point, so
        // the title lists are not cloned per notification.
        EventMessage::DiskAlert(alert) => {
            Some(NotificationEvent::from_content(&MessageContent::DiskAlert(alert.clone())))
        }
        EventMessage::PlaylistWatchChanged(changes) => Some(NotificationEvent::from_watch_changes(changes)),
        EventMessage::PlaylistWatchDisabled(disabled) => {
            Some(watch_disabled_notification(id, disabled, message.severity()))
        }
        EventMessage::PlaylistWatchUnmatched(unmatched) => {
            Some(watch_unmatched_notification(id, unmatched, message.severity()))
        }
        EventMessage::RecordingLifecycle(_) => None,

        // Deliberately not notified, and deliberately absent from
        // `NOTIFIABLE_KINDS` so the bridge is not even woken for it. This
        // event exists *because* delivery failed; enqueueing a notice about
        // it into the same outbox, against the same channels that just
        // failed, is a loop that ends in an outbox full of notices about
        // notices. Operators get the `notification::audit` log line and the
        // `dead_lettered` counter, neither of which runs through the path
        // that broke. Plugins and the status endpoint see it on the bus.
        EventMessage::NotificationDeadLettered(_) => None,

        EventMessage::ScheduledTaskFailed(failure) => {
            Some(scheduled_task_notification(id, failure, message.severity()))
        }

        EventMessage::JobAlert(alert) => Some(job_alert_notification(id, alert, message.severity())),

        EventMessage::ProviderFetchFailed(failure) => Some(fetch_failure_notification(id, failure, message.severity())),
        EventMessage::ProviderPoolExhausted(exhausted) => {
            Some(pool_exhausted_notification(id, exhausted, message.severity()))
        }
        EventMessage::ProviderPriorityFallback(fallback) => {
            Some(priority_fallback_notification(id, fallback, message.severity()))
        }

        EventMessage::UserLifecycle(event) => Some(user_lifecycle_notification(id, event, message.severity())),
        EventMessage::UserExpiry(event) => Some(
            NotificationEvent::new(id, event.message.clone(), event.message.clone())
                .with_severity(message.severity())
                .with_dedup_key(event.dedup_key())
                .with_fields(event),
        ),
        EventMessage::AccountExpirySummary(event) => {
            let title = format!("Expiry summary: {} expiring account(s) and user(s)", event.total);
            Some(
                NotificationEvent::new(id, title, event.message.clone())
                    .with_severity(message.severity())
                    .with_fields(event),
            )
        }
        EventMessage::PluginUpdate(event) => Some(plugin_update_notification(id, event, message.severity())),
        EventMessage::ConnectionDenied(denied) => Some(connection_denied_notification(id, denied, message.severity())),
        EventMessage::StreamProbeFailed(failure) => Some(probe_failure_notification(id, failure, message.severity())),

        EventMessage::AuthAudit(event) => Some(auth_audit_notification(id, event, message.severity())),

        EventMessage::ConfigReloadFailed(failure) => {
            let title = format!("Configuration reload failed: {}", failure.paths);
            Some(
                NotificationEvent::new(id, title, failure.error.clone())
                    .with_severity(message.severity())
                    .with_fields(failure),
            )
        }

        EventMessage::ProviderAccount(event) => Some(
            NotificationEvent::new(id, event.message.clone(), event.message.clone())
                .with_severity(message.severity())
                // Re-evaluated on every playlist refresh; without this an
                // expiring account notifies on each one for three days.
                .with_dedup_key(event.dedup_key())
                .with_fields(event),
        ),
        EventMessage::ProviderAccountMismatch(event) => Some(
            NotificationEvent::new(id, event.message.clone(), event.message.clone())
                .with_severity(message.severity())
                .with_dedup_key(event.dedup_key())
                .with_fields(event),
        ),

        // Unreachable: `notification_id` already returned `None` for these,
        // which is the single place that decision is made.
        EventMessage::PlaylistUpdateProgress(_)
        | EventMessage::SystemInfoUpdate(_)
        | EventMessage::RecordingProgress
        | EventMessage::FailoverGroupMemberSelected { .. }
        | EventMessage::FailoverGroupExhausted { .. }
        | EventMessage::FailoverGroupCircuitChanged { .. }
        | EventMessage::FailoverGroupMemberSwitched { .. }
        | EventMessage::FailoverOverridesChanged { .. }
        | EventMessage::StreamEnded { .. }
        | EventMessage::RecordingFinished { .. }
        | EventMessage::PluginImportProgress(_)
        | EventMessage::JobChanged(_)
        | EventMessage::MetadataQueueChanged(_) => None,
    }
}

/// One notification builder per event that needs more than a title.
///
/// `to_notification` is a routing table; keeping the wording out of it is what
/// stops it turning into one long function as the taxonomy grows.
fn server_lifecycle_notification(id: EventId, event: &ServerLifecycleEvent) -> NotificationEvent {
    let title = match event.state {
        ServerLifecycleState::Started => event.address.as_ref().map_or_else(
            || format!("Server {} started", event.version),
            |addr| format!("Server {} started on {addr}", event.version),
        ),
        ServerLifecycleState::ShuttingDown => event
            .reason
            .as_ref()
            .map_or_else(|| "Server shutting down".to_string(), |why| format!("Server shutting down ({why})")),
    };
    NotificationEvent::new(id, title.clone(), title).with_fields(event)
}

fn metadata_failure_notification(
    id: EventId,
    failure: &MetadataUpdateFailure,
    severity: Severity,
) -> NotificationEvent {
    let title =
        format!("Metadata update for {} could not finish: {} task(s) exhausted", failure.input, failure.failed_tasks);
    let body = failure.last_error.as_ref().map_or_else(|| title.clone(), |err| format!("{title}\n\n{err}"));
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(failure)
}

fn watch_disabled_notification(id: EventId, disabled: &WatchDisabled, severity: Severity) -> NotificationEvent {
    let what = match disabled.reason {
        WatchDisabledReason::InvalidPatterns => "no watch pattern compiled".to_string(),
        WatchDisabledReason::UnnamedTarget => "the target has no unique name".to_string(),
        WatchDisabledReason::StorageFailure => disabled.group.as_ref().map_or_else(
            || "watch state is unreadable".to_string(),
            |group| format!("watch state for {group} is unreadable"),
        ),
    };
    let title = format!("Watch is not running for {}: {what}", disabled.target);
    let body = disabled.detail.as_ref().map_or_else(|| title.clone(), |detail| format!("{title}\n\n{detail}"));
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(disabled)
}

fn watch_unmatched_notification(id: EventId, unmatched: &WatchUnmatched, severity: Severity) -> NotificationEvent {
    let title = format!(
        "{} watch pattern(s) for {} matched none of its {} group(s)",
        unmatched.patterns.len(),
        unmatched.target,
        unmatched.groups_seen
    );
    let body = format!("{title}\n\n{}", unmatched.patterns.join("\n"));
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(unmatched)
}

fn fetch_failure_notification(id: EventId, failure: &ProviderFetchFailure, severity: Severity) -> NotificationEvent {
    let title =
        format!("{} playlist fetch failed for {} ({})", failure.provider, failure.input, failure.kind.as_wire_name());
    let mut body = failure.message.as_ref().map_or_else(|| title.clone(), |detail| format!("{title}\n\n{detail}"));
    if failure.error_count > 1 {
        let _ = write!(body, "\n\n{} error(s) in total.", failure.error_count);
    }
    if failure.partial {
        body.push_str("\n\nSome of the playlist was fetched anyway.");
    }
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(failure)
}

fn pool_exhausted_notification(
    id: EventId,
    exhausted: &ProviderPoolExhausted,
    severity: Severity,
) -> NotificationEvent {
    let title = format!("All {} provider(s) for {} are at capacity", exhausted.providers.len(), exhausted.input);
    let mut body = title.clone();
    for entry in &exhausted.providers {
        let _ = write!(
            body,
            "\n{}: {}/{}{}",
            entry.name,
            entry.current_connections,
            entry.max_connections,
            if entry.expired { " (expired)" } else { "" }
        );
    }
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(exhausted)
}

fn priority_fallback_notification(
    id: EventId,
    fallback: &ProviderPriorityFallback,
    severity: Severity,
) -> NotificationEvent {
    let direction = if fallback.is_recovery() { "moved back to" } else { "fell back to" };
    let title = format!(
        "{} {direction} provider priority group {} of {}",
        fallback.input, fallback.group_index, fallback.group_count
    );
    let body = format!("{title}\n\nNow served by {}", fallback.provider);
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(fallback)
}

fn scheduled_task_notification(id: EventId, failure: &ScheduledTaskFailure, severity: Severity) -> NotificationEvent {
    // A plugin task shares `PluginTask`; the plugin and task name say which.
    let title = failure.plugin_task.as_ref().map_or_else(
        || format!("Scheduled {:?} failed", failure.task),
        |plugin_task| format!("Scheduled {:?} {plugin_task} failed", failure.task),
    );
    let mut body = format!("{title}\n\n{}", failure.error);
    if let Some(schedule) = &failure.schedule {
        let _ = write!(body, "\n\nSchedule: {schedule}");
    }
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(failure)
}

fn job_alert_notification(id: EventId, alert: &JobAlertDto, severity: Severity) -> NotificationEvent {
    let what = alert.summary.as_str();
    let title = match alert.reason {
        JobAlertReason::TimedOut => format!("Job \"{what}\" ran longer than expected ({} s)", alert.after_secs),
        JobAlertReason::WaitedTooLong => format!("Job \"{what}\" has waited {} s without starting", alert.after_secs),
        JobAlertReason::RetriesExhausted => format!("Job \"{what}\" failed all {} attempts", alert.attempt),
    };
    let mut body = format!("{title}\n\nQueue: {}", alert.lane);
    if let Some(error) = &alert.error {
        let _ = write!(body, "\n\n{error}");
    }
    NotificationEvent::new(id, title, body).with_severity(severity).with_dedup_key(alert.dedup_key()).with_fields(alert)
}

fn connection_denied_notification(id: EventId, denied: &ConnectionDenied, severity: Severity) -> NotificationEvent {
    let limit = if denied.max_connections > 0 {
        format!("{} connection(s)", denied.max_connections)
    } else {
        format!("{} soft connection(s)", denied.soft_connections)
    };
    let title = format!("{} was refused a connection (limit: {limit})", denied.username);
    let body = format!("{title}\n\nFrom {}", denied.client_ip);
    NotificationEvent::new(id, title, body).with_severity(severity).with_fields(denied)
}

/// Word an account lifecycle change.
fn user_lifecycle_notification(id: EventId, event: &UserLifecycleEvent, severity: Severity) -> NotificationEvent {
    let action = match event.state {
        UserLifecycleState::Created => "created",
        UserLifecycleState::Updated => "updated",
        UserLifecycleState::Deleted => "deleted",
    };
    let title = format!("User {} {action} on target {}", event.username, event.target);
    NotificationEvent::new(id, title.clone(), title)
        .with_severity(severity)
        .with_dedup_key(event.dedup_key())
        .with_fields(event)
}

/// Word a plugin update outcome.
fn plugin_update_notification(id: EventId, event: &PluginUpdateEvent, severity: Severity) -> NotificationEvent {
    let title = match event.outcome {
        PluginUpdateOutcome::Available => {
            format!("Plugin {} {} is waiting for approval (installed: {})", event.plugin, event.to, event.from)
        }
        PluginUpdateOutcome::Applied => format!("Plugin {} updated from {} to {}", event.plugin, event.from, event.to),
        PluginUpdateOutcome::Failed => {
            format!("Plugin {} update to {} failed; {} still runs", event.plugin, event.to, event.from)
        }
    };
    let mut body = format!("{title}\n\nSource: {}", event.source);
    if let Some(reason) = &event.reason {
        let _ = write!(body, "\n\n{reason}");
    }
    NotificationEvent::new(id, title, body).with_severity(severity).with_dedup_key(event.dedup_key()).with_fields(event)
}

/// Word an authentication decision.
fn auth_audit_notification(id: EventId, event: &AuthAuditEvent, severity: Severity) -> NotificationEvent {
    let title = match event.outcome {
        AuthAuditOutcome::SignInSucceeded => format!("{} signed in from {}", event.username, event.client_ip),
        AuthAuditOutcome::SignInFailed => format!("Sign-in rejected for {} from {}", event.username, event.client_ip),
        AuthAuditOutcome::SignInThrottled => {
            format!("Sign-in throttled for {} from {}", event.username, event.client_ip)
        }
        AuthAuditOutcome::PermissionDenied => format!(
            "{} was denied '{}' from {}",
            event.username,
            event.permission.as_deref().unwrap_or("unknown"),
            event.client_ip
        ),
    };
    NotificationEvent::new(id, title.clone(), title)
        .with_severity(severity)
        // A password-guessing run is one piece of news, not one per attempt -
        // which is exactly the case that generates the most events.
        .with_dedup_key(event.dedup_key())
        .with_fields(event)
}

/// Word a failed stream probe.
fn probe_failure_notification(id: EventId, failure: &StreamProbeFailure, severity: Severity) -> NotificationEvent {
    let reason = match failure.reason {
        StreamProbeFailureReason::NotFound => "returned 404",
        StreamProbeFailureReason::Unreachable => "was unreachable or timed out",
    };
    let title = format!("Stream probe failed for input {}", failure.input);
    let body = format!("Stream {} {reason}: {}", failure.unique_id, failure.url);
    NotificationEvent::new(id, title, body)
        .with_severity(severity)
        // Per input, not per stream: a provider outage fails every channel
        // behind it in the same run.
        .with_dedup_key(failure.dedup_key())
        .with_fields(failure)
}

/// `ConfigType` is not `Serialize`, so the template payload carries its
/// display form.
#[derive(serde::Serialize)]
struct ConfigTypeField {
    config_type: String,
}

fn first_line(s: &str) -> String { s.lines().next().unwrap_or(s).trim().to_string() }

#[cfg(test)]
mod tests {
    use super::{to_notification, EventMessage, NOTIFIABLE_KINDS};
    use shared::model::{
        notification::{registry, Severity},
        ActiveUserConnectionChange, AuthAuditEvent, AuthAuditOutcome, ConfigReloadFailure, ConfigType,
        ConnectionDenied, DiskAlert, DiskAlertLevel, EventKind, LibraryScanProgressEvent, LibraryScanSummary,
        LibraryScanSummaryStatus, MetadataUpdateFailure, MsgKind, NotificationDeadLetter, PlaylistUpdateProgressEvent,
        PlaylistUpdateState, PlaylistUpdateSummary, ProviderAccountEvent, ProviderAccountInfoSource,
        ProviderAccountMismatchEvent, ProviderAccountState, ProviderFailureKind, ProviderFetchFailure,
        ProviderPoolExhausted, ProviderPriorityFallback, RecordingLifecycleMessage, ScheduledTaskFailure,
        ServerLifecycleEvent, StreamProbeFailure, StreamProbeFailureReason, SystemInfo, UserLifecycleEvent,
        UserLifecycleState, WatchChanges, WatchDisabled, WatchDisabledReason, WatchUnmatched,
    };
    use std::sync::Arc;

    /// The subscription mask and the mapping must agree. If they drift, the
    /// bridge either wakes for events it will drop, or - worse - silently
    /// stops delivering a kind that `to_notification` still handles.
    #[test]
    fn notifiable_mask_matches_the_mapped_variants() {
        for (message, kind) in sample_of_every_kind() {
            let mapped = to_notification(&message).is_some();
            assert_eq!(
                NOTIFIABLE_KINDS.contains(kind),
                mapped,
                "{kind:?}: mask says {}, to_notification says {mapped}",
                NOTIFIABLE_KINDS.contains(kind),
            );
        }
    }

    fn provider_fetch_failure() -> ProviderFetchFailure {
        ProviderFetchFailure {
            input: "i".into(),
            provider: "m3u".into(),
            kind: ProviderFailureKind::Transient,
            error_count: 1,
            message: None,
            retryable: true,
            needs_operator: false,
            partial: false,
        }
    }

    fn plugin_update(outcome: shared::model::PluginUpdateOutcome) -> EventMessage {
        EventMessage::PluginUpdate(shared::model::PluginUpdateEvent {
            outcome,
            plugin: "p".into(),
            from: "1.0.0".into(),
            to: "1.1.0".into(),
            source: "s".into(),
            reason: None,
        })
    }

    fn auth_audit(outcome: AuthAuditOutcome) -> EventMessage {
        EventMessage::AuthAudit(AuthAuditEvent {
            username: "u".into(),
            client_ip: "127.0.0.1".into(),
            outcome,
            permission: None,
        })
    }

    /// One `EventMessage` per `EventKind`, so the test above cannot miss a
    /// variant added later.
    ///
    /// One entry per kind and an assert on the length: long by construction,
    /// and it has to stay one list for that assert to mean anything.
    #[allow(clippy::too_many_lines)]
    fn sample_of_every_kind() -> Vec<(EventMessage, EventKind)> {
        let samples = vec![
            EventMessage::ServerError("x".to_string()),
            EventMessage::ServerLifecycle(ServerLifecycleEvent::started("1".into(), "h:1".into())),
            EventMessage::ServerLifecycle(ServerLifecycleEvent::shutting_down("1".into(), "SIGTERM".into())),
            EventMessage::ActiveUser(ActiveUserConnectionChange::Connections(0, 0)),
            EventMessage::ActiveProvider("p".into(), 1),
            EventMessage::ConfigChange(ConfigType::Config),
            EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(PlaylistUpdateState::Success)),
            EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::global("", "")),
            EventMessage::SystemInfoUpdate(Arc::new(SystemInfo {
                cpu_usage: 0.0,
                memory_usage: 0,
                memory_total: 0,
                net_rx_bytes_per_sec: 0.0,
                net_tx_bytes_per_sec: 0.0,
                net_rx_bytes_total: 0,
                net_tx_bytes_total: 0,
                disk_total_bytes: 0,
                disk_free_bytes: 0,
            })),
            EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
                summary: LibraryScanSummary {
                    status: LibraryScanSummaryStatus::Error,
                    message: String::new(),
                    result: None,
                },
            }),
            EventMessage::LibraryScanProgress(LibraryScanProgressEvent {
                summary: LibraryScanSummary {
                    status: LibraryScanSummaryStatus::Success,
                    message: String::new(),
                    result: None,
                },
            }),
            EventMessage::RecordingChanged,
            EventMessage::RecordingProgress,
            EventMessage::RecordingRulesChanged,
            EventMessage::MaintenanceChanged(std::sync::Arc::default()),
            EventMessage::InputMetadataUpdatesStarted("a".into()),
            EventMessage::InputMetadataUpdatesFailed(MetadataUpdateFailure::new("a".into(), 1, false, None)),
            EventMessage::InputMetadataUpdatesCompleted("a".into()),
            EventMessage::DiskAlert(DiskAlert {
                level: DiskAlertLevel::Warn,
                total_bytes: 100,
                free_bytes: 5,
                used_bytes: 95,
                percent: 95.0,
            }),
            EventMessage::ConfigReloadFailed(ConfigReloadFailure {
                paths: "config.yml".to_string(),
                error: "boom".to_string(),
            }),
            EventMessage::PlaylistWatchChanged(WatchChanges::new("t".to_string(), Vec::new())),
            EventMessage::PlaylistWatchDisabled(WatchDisabled::new(
                "t".to_string(),
                WatchDisabledReason::InvalidPatterns,
            )),
            EventMessage::PlaylistWatchUnmatched(WatchUnmatched::new("t".to_string(), vec!["x".to_string()], 0)),
            recording_lifecycle(MsgKind::RecordingStarted),
            recording_lifecycle(MsgKind::RecordingCompleted),
            recording_lifecycle(MsgKind::RecordingFailed),
            EventMessage::ProviderFetchFailed(provider_fetch_failure()),
            EventMessage::ProviderPoolExhausted(ProviderPoolExhausted::new("i".into(), Vec::new())),
            EventMessage::ProviderPriorityFallback(ProviderPriorityFallback::new(
                "i".into(),
                "p".into(),
                1,
                2,
                Some(0),
            )),
            provider_account(ProviderAccountState::StatusChanged),
            provider_account(ProviderAccountState::Expiring),
            provider_account(ProviderAccountState::Expired),
            EventMessage::ProviderAccountMismatch(ProviderAccountMismatchEvent {
                input_name: "i".to_string(),
                account_name: "a".to_string(),
                configured_max_connections: 5,
                provider_max_connections: Some(2),
                source: ProviderAccountInfoSource::PlaylistLogin,
                message: "mismatch".to_string(),
            }),
            user_lifecycle(UserLifecycleState::Created),
            user_lifecycle(UserLifecycleState::Updated),
            user_lifecycle(UserLifecycleState::Deleted),
            EventMessage::UserExpiry(shared::model::UserExpiryEvent {
                state: shared::model::UserExpiryState::Expiring,
                username: "u".to_string(),
                target: "t".to_string(),
                expires_at: 1,
                message: "x".to_string(),
            }),
            EventMessage::UserExpiry(shared::model::UserExpiryEvent {
                state: shared::model::UserExpiryState::Expired,
                username: "u".to_string(),
                target: "t".to_string(),
                expires_at: 1,
                message: "x".to_string(),
            }),
            EventMessage::AccountExpirySummary(shared::model::ExpirySummaryEvent {
                providers: Vec::new(),
                users: Vec::new(),
                total: 0,
                message: String::new(),
            }),
            EventMessage::ScheduledTaskFailed(ScheduledTaskFailure::new(
                shared::model::ScheduleTaskType::GeoIpUpdate,
                "boom".to_string(),
            )),
            EventMessage::NotificationDeadLettered(NotificationDeadLetter::new(
                shared::model::notification::registry::SYSTEM_ERROR,
                3,
                vec!["telegram".to_string()],
                0,
            )),
            EventMessage::ConnectionDenied(ConnectionDenied::new("u".into(), "1.2.3.4".into(), 1, 0)),
            EventMessage::StreamProbeFailed(StreamProbeFailure::new(
                "input".into(),
                "1".into(),
                "http://example.test/s".into(),
                StreamProbeFailureReason::NotFound,
            )),
            auth_audit(AuthAuditOutcome::SignInSucceeded),
            auth_audit(AuthAuditOutcome::SignInFailed),
            auth_audit(AuthAuditOutcome::SignInThrottled),
            auth_audit(AuthAuditOutcome::PermissionDenied),
            EventMessage::FailoverGroupMemberSelected {
                target_id: 1,
                group_vid: 10,
                member_vid: 11,
                tier: shared::model::failover_group::CapacityTier::Free,
            },
            EventMessage::FailoverGroupExhausted { target_id: 1, group_vid: 10 },
            EventMessage::FailoverGroupMemberSwitched {
                target_id: 1,
                group_vid: 10,
                from_member_vid: 11,
                to_member_vid: 12,
                reason: shared::model::failover_group::SwitchReason::UpstreamEof,
            },
            EventMessage::FailoverGroupCircuitChanged {
                input_name: "test".into(),
                input_stream_id: "1".into(),
                state: shared::model::failover_group::CircuitState::Closed,
            },
            EventMessage::FailoverOverridesChanged { targets: vec!["main".to_string()] },
            plugin_update(shared::model::PluginUpdateOutcome::Available),
            plugin_update(shared::model::PluginUpdateOutcome::Applied),
            plugin_update(shared::model::PluginUpdateOutcome::Failed),
            EventMessage::StreamEnded {
                username: "u".into(),
                uid: 1,
                virtual_id: 1,
                reason: shared::model::StreamEndedReason::Kicked,
            },
            EventMessage::PluginImportProgress(shared::model::PluginImportProgressEvent::new(
                Some("op-1".into()),
                Some("matchday".into()),
                shared::model::PluginImportPhase::Compiling,
                None,
                None,
            )),
            crate::api::model::sample_job_changed_event(),
            EventMessage::JobAlert(crate::api::model::sample_job_alert()),
            EventMessage::MetadataQueueChanged(shared::model::MetadataQueueCountsDto {
                pending_total: 0,
                pending_by_kind: Vec::new(),
            }),
        ];
        assert_eq!(samples.len(), EventKind::ALL.len(), "add the new variant to this list");
        samples
            .into_iter()
            .map(|message| {
                let kind = message.kind();
                (message, kind)
            })
            .collect()
    }

    #[test]
    fn high_frequency_variants_are_not_notifiable() {
        // Progress ticks fire many times per operation; their terminal
        // counterparts are what reaches a channel. Guarded by the exhaustive
        // match in `to_notification`, so a new variant is a compile error
        // rather than a silent firehose.
        assert!(to_notification(&EventMessage::PlaylistUpdateProgress(PlaylistUpdateProgressEvent::global("", "")))
            .is_none());
    }

    #[test]
    fn a_failed_playlist_update_maps_to_the_failure_event_at_error_severity() {
        let event = to_notification(&EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(
            PlaylistUpdateState::Failure,
        )))
        .expect("mapped");
        assert_eq!(event.id, registry::PLAYLIST_UPDATE_FAILED);
        assert_eq!(event.severity, Severity::Error);
    }

    #[test]
    fn a_partial_playlist_update_is_a_warning_not_a_success() {
        let event = to_notification(&EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(
            PlaylistUpdateState::Partial,
        )))
        .expect("mapped");
        assert_eq!(event.id, registry::PLAYLIST_UPDATE_COMPLETED);
        assert_eq!(event.severity, Severity::Warn, "a partial update must not read as a clean success");
    }

    #[test]
    fn a_successful_playlist_update_is_informational() {
        let event = to_notification(&EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(
            PlaylistUpdateState::Success,
        )))
        .expect("mapped");
        assert_eq!(event.id, registry::PLAYLIST_UPDATE_COMPLETED);
        assert_eq!(event.severity, Severity::Info);
    }

    #[test]
    fn a_failed_plugin_task_names_the_plugin_and_the_task() {
        let failure = ScheduledTaskFailure::for_plugin_task("sports", "refresh", "boom".to_string())
            .with_schedule("0 0 4 * * *".to_string());
        let event = to_notification(&EventMessage::ScheduledTaskFailed(failure)).expect("mapped");
        assert_eq!(event.title, "Scheduled PluginTask plugin:sports/refresh failed");
        assert!(event.body.contains("boom"));
        assert!(event.body.contains("Schedule: 0 0 4 * * *"));

        let built_in = ScheduledTaskFailure::new(shared::model::ScheduleTaskType::GeoIpUpdate, "boom".to_string());
        let event = to_notification(&EventMessage::ScheduledTaskFailed(built_in)).expect("mapped");
        assert_eq!(event.title, "Scheduled GeoIpUpdate failed");
    }

    #[test]
    fn job_alerts_are_worded_per_reason_and_share_a_dedup_key_per_job() {
        use shared::model::{JobAlertDto, JobAlertReason};
        let alert = |reason, attempt, after_secs| JobAlertDto {
            reason,
            lane: "playlist_update".to_string(),
            job_id: "j".to_string(),
            summary: "Update news".to_string(),
            attempt,
            after_secs,
            error: Some("provider down".to_string()),
        };
        let timed_out =
            to_notification(&EventMessage::JobAlert(alert(JobAlertReason::TimedOut, 1, 900))).expect("mapped");
        assert_eq!(timed_out.id, registry::JOB_ALERT);
        assert_eq!(timed_out.severity, Severity::Error);
        assert_eq!(timed_out.title, "Job \"Update news\" ran longer than expected (900 s)");
        assert!(timed_out.body.contains("Queue: playlist_update") && timed_out.body.contains("provider down"));

        let waited =
            to_notification(&EventMessage::JobAlert(alert(JobAlertReason::WaitedTooLong, 1, 120))).expect("mapped");
        assert_eq!(waited.severity, Severity::Warn);
        assert_eq!(waited.title, "Job \"Update news\" has waited 120 s without starting");

        let exhausted =
            to_notification(&EventMessage::JobAlert(alert(JobAlertReason::RetriesExhausted, 3, 0))).expect("mapped");
        assert_eq!(exhausted.title, "Job \"Update news\" failed all 3 attempts");
        assert_eq!(exhausted.severity, Severity::Error);

        let again = to_notification(&EventMessage::JobAlert(alert(JobAlertReason::TimedOut, 1, 905))).expect("mapped");
        assert_eq!(timed_out.dedup_key, again.dedup_key, "the same job timing out twice is one piece of news");
        assert_ne!(timed_out.dedup_key, waited.dedup_key);
    }

    #[test]
    fn config_changes_dedup_per_file_so_a_watcher_burst_is_one_notification() {
        let event = to_notification(&EventMessage::ConfigChange(ConfigType::Mapping)).expect("mapped");
        assert_eq!(event.id, registry::CONFIG_CHANGED);
        assert_eq!(event.dedup_key.as_deref(), Some("config:Mapping"));
    }

    #[test]
    fn different_config_files_do_not_dedup_against_each_other() {
        let mapping = to_notification(&EventMessage::ConfigChange(ConfigType::Mapping)).expect("mapped");
        let sources = to_notification(&EventMessage::ConfigChange(ConfigType::Sources)).expect("mapped");
        assert_ne!(mapping.dedup_key, sources.dedup_key);
    }

    #[test]
    fn server_errors_map_to_the_error_event() {
        let event = to_notification(&EventMessage::ServerError("bang\nsecond line".to_string())).expect("mapped");
        assert_eq!(event.id, registry::SYSTEM_ERROR);
        assert_eq!(event.severity, Severity::Error);
        assert_eq!(event.title, "bang", "title should be the first line only");
        assert!(event.body.contains("second line"), "body should keep everything");
    }

    #[test]
    fn every_mapped_event_has_a_title_and_body() {
        let messages = vec![
            EventMessage::ServerError("x".to_string()),
            EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(PlaylistUpdateState::Success)),
            EventMessage::ConfigChange(ConfigType::Config),
            EventMessage::InputMetadataUpdatesStarted("input-a".into()),
            EventMessage::InputMetadataUpdatesCompleted("input-a".into()),
            EventMessage::ActiveProvider("provider-a".into(), 3),
            EventMessage::RecordingChanged,
            EventMessage::RecordingRulesChanged,
            EventMessage::MaintenanceChanged(std::sync::Arc::default()),
        ];
        for message in messages {
            let event = to_notification(&message).expect("mapped");
            assert!(!event.title.trim().is_empty(), "empty title for {:?}", event.id);
            assert!(!event.body.trim().is_empty(), "empty body for {:?}", event.id);
        }
    }

    #[test]
    fn every_mapped_event_id_is_registered() {
        // An unregistered id can never be matched by a `notify_on` pattern,
        // so the bridge would emit into the void.
        let messages = vec![
            EventMessage::ServerError("x".to_string()),
            EventMessage::PlaylistUpdate(PlaylistUpdateSummary::state_only(PlaylistUpdateState::Failure)),
            EventMessage::ConfigChange(ConfigType::Config),
            EventMessage::InputMetadataUpdatesStarted("a".into()),
            EventMessage::InputMetadataUpdatesCompleted("a".into()),
            EventMessage::ActiveProvider("a".into(), 1),
            EventMessage::RecordingChanged,
            EventMessage::RecordingRulesChanged,
            EventMessage::MaintenanceChanged(std::sync::Arc::default()),
        ];
        for message in messages {
            let event = to_notification(&message).expect("mapped");
            assert!(registry::describe(event.id).is_some(), "unregistered id {}", event.id);
        }
    }

    fn recording_lifecycle(event: MsgKind) -> EventMessage {
        EventMessage::RecordingLifecycle(RecordingLifecycleMessage {
            event,
            programme_title: None,
            channel: None,
            effective_start: None,
            effective_end: None,
            visibility: None,
            output_filename: None,
            failure_reason: None,
        })
    }

    fn user_lifecycle(state: UserLifecycleState) -> EventMessage {
        EventMessage::UserLifecycle(UserLifecycleEvent::new("u".into(), "t".into(), state))
    }

    fn provider_account(state: ProviderAccountState) -> EventMessage {
        EventMessage::ProviderAccount(ProviderAccountEvent {
            state,
            username: "u".to_string(),
            provider: "p".to_string(),
            status: None,
            expires_at: None,
            message: "m".to_string(),
        })
    }
}
