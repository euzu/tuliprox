//! Words, colours and numbers of the job queue views, kept free of Yew so they can be tested.

use shared::model::{JobPriority, JobRejectReason, JobRejectedDto, JobSourceDto, JobSourceKind, JobState};

/// The i18n key of a job state.
pub const fn job_state_key(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "JOBS.STATE.QUEUED",
        JobState::Running => "JOBS.STATE.RUNNING",
        JobState::Succeeded => "JOBS.STATE.SUCCEEDED",
        JobState::Partial => "JOBS.STATE.PARTIAL",
        JobState::Failed => "JOBS.STATE.FAILED",
        JobState::Cancelled => "JOBS.STATE.CANCELLED",
        JobState::Expired => "JOBS.STATE.EXPIRED",
    }
}

/// The `tp__task-status` modifier of a job state, grouped like the recording task pills:
/// waiting, in flight, done, half done, failed and gone.
pub const fn job_state_modifier(state: JobState) -> &'static str {
    match state {
        JobState::Queued => "tp__task-status--pending",
        JobState::Running => "tp__task-status--active",
        JobState::Succeeded => "tp__task-status--done",
        JobState::Partial => "tp__task-status--waiting",
        JobState::Failed => "tp__task-status--failed",
        JobState::Cancelled => "tp__task-status--cancelled",
        JobState::Expired => "tp__task-status--paused",
    }
}

/// The i18n key of who asked for a job.
pub const fn job_source_key(kind: JobSourceKind) -> &'static str {
    match kind {
        JobSourceKind::Api => "JOBS.SOURCE.API",
        JobSourceKind::Mcp => "JOBS.SOURCE.MCP",
        JobSourceKind::MediaServer => "JOBS.SOURCE.MEDIA_SERVER",
        JobSourceKind::Failover => "JOBS.SOURCE.FAILOVER",
        JobSourceKind::Plugin => "JOBS.SOURCE.PLUGIN",
        JobSourceKind::Schedule => "JOBS.SOURCE.SCHEDULE",
        JobSourceKind::Boot => "JOBS.SOURCE.BOOT",
        JobSourceKind::MetadataTrigger => "JOBS.SOURCE.METADATA_TRIGGER",
        JobSourceKind::System => "JOBS.SOURCE.SYSTEM",
    }
}

/// The i18n key of a priority.
pub const fn job_priority_key(priority: JobPriority) -> &'static str {
    match priority {
        JobPriority::Low => "JOBS.PRIORITY.LOW",
        JobPriority::Normal => "JOBS.PRIORITY.NORMAL",
        JobPriority::High => "JOBS.PRIORITY.HIGH",
    }
}

/// Who asked for a job: the translated kind, then the plugin id, user or schedule if there is one.
pub fn job_source_label(translate: impl Fn(&str) -> String, source: &JobSourceDto) -> String {
    let kind = translate(job_source_key(source.kind));
    match source.id.as_deref().map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => format!("{kind} \u{b7} {id}"),
        None => kind,
    }
}

/// A duration the way the queue views show it: `850 ms`, `12 s`, `3m 05s`, `1h 02m`.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms} ms");
    }
    let secs = ms / 1000;
    if secs < 60 {
        return format!("{secs} s");
    }
    let minutes = secs / 60;
    if minutes < 60 {
        return format!("{minutes}m {:02}s", secs % 60);
    }
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

/// Milliseconds from `from` to `to`; zero when the clocks disagree.
pub fn span_ms(from: i64, to: i64) -> u64 { u64::try_from(to.saturating_sub(from)).unwrap_or(0) }

/// A Unix-millisecond timestamp in local time: the time of day for today, the date as well otherwise.
pub fn format_timestamp_ms(at: i64, now: i64) -> String {
    let local = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).map(|utc| utc.with_timezone(&chrono::Local));
    match (local(at), local(now)) {
        (Some(at), Some(now)) if at.date_naive() == now.date_naive() => at.format("%H:%M:%S").to_string(),
        (Some(at), _) => at.format("%Y-%m-%d %H:%M").to_string(),
        (None, _) => at.to_string(),
    }
}

/// A success rate between 0 and 1 as a whole percentage; a dash before the first finished run.
pub fn format_success_rate(rate: Option<f64>) -> String {
    match rate.filter(|rate| rate.is_finite()) {
        Some(rate) => format!("{:.0} %", (rate.clamp(0.0, 1.0) * 100.0).round()),
        None => "\u{2013}".to_string(),
    }
}

/// Why a lane refused a request, and when to try again, in the reader's language.
pub fn job_rejected_message(translate: impl Fn(&str) -> String, rejected: &JobRejectedDto) -> String {
    let reason = match rejected.reason {
        JobRejectReason::QueueFull => translate("JOBS.REJECTED.QUEUE_FULL"),
        JobRejectReason::SourceLimit => translate("JOBS.REJECTED.SOURCE_LIMIT"),
        JobRejectReason::Closed => translate("JOBS.REJECTED.CLOSED"),
    }
    .replace("{queued}", &rejected.queued.to_string())
    .replace("{queue_size}", &rejected.queue_size.to_string());
    match rejected.retry_after_secs.filter(|_| rejected.reason != JobRejectReason::Closed) {
        Some(secs) => format!("{reason} {}", translate("JOBS.REJECTED.RETRY_IN").replace("{secs}", &secs.to_string())),
        None => reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(key: &str) -> String {
        match key {
            "JOBS.REJECTED.QUEUE_FULL" => "Queue full ({queued}/{queue_size}).".to_string(),
            "JOBS.REJECTED.SOURCE_LIMIT" => "Source limit ({queued}/{queue_size}).".to_string(),
            "JOBS.REJECTED.CLOSED" => "Closing.".to_string(),
            "JOBS.REJECTED.RETRY_IN" => "Retry in ~{secs} s.".to_string(),
            other => other.to_string(),
        }
    }

    fn rejected(reason: JobRejectReason, retry_after_secs: Option<u64>) -> JobRejectedDto {
        JobRejectedDto {
            error: "refused".to_string(),
            reason,
            lane: "playlist_update".to_string(),
            queued: 16,
            queue_size: 16,
            retry_after_secs,
        }
    }

    #[test]
    fn a_rejection_says_why_and_when_to_retry() {
        assert_eq!(
            job_rejected_message(keys, &rejected(JobRejectReason::QueueFull, Some(30))),
            "Queue full (16/16). Retry in ~30 s."
        );
        assert_eq!(job_rejected_message(keys, &rejected(JobRejectReason::SourceLimit, None)), "Source limit (16/16).");
        assert_eq!(job_rejected_message(keys, &rejected(JobRejectReason::Closed, Some(5))), "Closing.");
    }

    #[test]
    fn durations_pick_a_readable_unit() {
        assert_eq!(format_duration_ms(850), "850 ms");
        assert_eq!(format_duration_ms(12_400), "12 s");
        assert_eq!(format_duration_ms(185_000), "3m 05s");
        assert_eq!(format_duration_ms(3_720_000), "1h 02m");
    }

    #[test]
    fn spans_never_go_negative() {
        assert_eq!(span_ms(1_000, 4_500), 3_500);
        assert_eq!(span_ms(4_500, 1_000), 0);
    }

    #[test]
    fn success_rate_is_a_percentage_or_a_dash() {
        assert_eq!(format_success_rate(Some(0.975)), "98 %");
        assert_eq!(format_success_rate(Some(1.0)), "100 %");
        assert_eq!(format_success_rate(None), "\u{2013}");
        assert_eq!(format_success_rate(Some(f64::NAN)), "\u{2013}");
    }

    #[test]
    fn the_source_id_follows_the_kind() {
        let plugin = JobSourceDto::with_id(JobSourceKind::Plugin, "epg-sync");
        assert_eq!(job_source_label(keys, &plugin), "JOBS.SOURCE.PLUGIN \u{b7} epg-sync");
        assert_eq!(job_source_label(keys, &JobSourceDto::new(JobSourceKind::Api)), "JOBS.SOURCE.API");
    }

    #[test]
    fn every_job_word_is_translated_in_every_locale() -> Result<(), serde_json::Error> {
        let locales = [
            ("en", include_str!("../../../../public/assets/i18n/en.json")),
            ("de", include_str!("../../../../public/assets/i18n/de.json")),
            ("fr", include_str!("../../../../public/assets/i18n/fr.json")),
            ("es", include_str!("../../../../public/assets/i18n/es.json")),
            ("tr", include_str!("../../../../public/assets/i18n/tr.json")),
            ("ru", include_str!("../../../../public/assets/i18n/ru.json")),
            ("ar", include_str!("../../../../public/assets/i18n/ar.json")),
        ];
        let mut keys: Vec<&str> = [
            JobState::Queued,
            JobState::Running,
            JobState::Succeeded,
            JobState::Partial,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Expired,
        ]
        .into_iter()
        .map(job_state_key)
        .collect();
        keys.extend(
            [
                JobSourceKind::Api,
                JobSourceKind::Mcp,
                JobSourceKind::MediaServer,
                JobSourceKind::Failover,
                JobSourceKind::Plugin,
                JobSourceKind::Schedule,
                JobSourceKind::Boot,
                JobSourceKind::MetadataTrigger,
                JobSourceKind::System,
            ]
            .into_iter()
            .map(job_source_key),
        );
        keys.extend([JobPriority::Low, JobPriority::Normal, JobPriority::High].into_iter().map(job_priority_key));
        keys.extend([
            "JOBS.REJECTED.QUEUE_FULL",
            "JOBS.REJECTED.SOURCE_LIMIT",
            "JOBS.REJECTED.CLOSED",
            "JOBS.REJECTED.RETRY_IN",
            "LABEL.JOBS_CONFIG",
            "EXPLANATION.JOB_LANE_CONFIG.MAX_PARALLEL",
            "JOBS.CONFIG.MAX_PARALLEL_INFO",
        ]);

        for (locale, source) in locales {
            let translations: serde_json::Value = serde_json::from_str(source)?;
            for key in &keys {
                let pointer = format!("/{}", key.replace('.', "/"));
                assert!(
                    translations
                        .pointer(&pointer)
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|value| !value.trim().is_empty()),
                    "missing {key} translation for {locale}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn every_state_has_a_label_and_a_colour() {
        for state in [
            JobState::Queued,
            JobState::Running,
            JobState::Succeeded,
            JobState::Partial,
            JobState::Failed,
            JobState::Cancelled,
            JobState::Expired,
        ] {
            assert!(job_state_key(state).starts_with("JOBS.STATE."));
            assert!(job_state_modifier(state).starts_with("tp__task-status--"));
        }
    }
}
