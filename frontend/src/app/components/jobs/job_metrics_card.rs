//! Stats tile with one job lane's counters: load now and at its peak, how runs end, how long
//! jobs wait and run, and when each resource last succeeded.

use super::{
    job_format::{format_duration_ms, format_success_rate, format_timestamp_ms},
    use_job_refresh::{now_ms, use_job_refresh},
};
use crate::{
    app::components::{AppIcon, Card},
    error::Error,
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    services::JobService,
};
use log::warn;
use shared::model::{job_lane_read_permission, JobDurationStatsDto, JobLaneMetricsDto, JOB_LANE_PLAYLIST_UPDATE};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// Resources listed under "last success"; the rest would crowd the tile.
const LAST_SUCCESS_SHOWN: usize = 3;

/// `avg … · p95 …`, or a dash before the first sample.
fn duration_stats(translate: &YewI18n, stats: &JobDurationStatsDto) -> String {
    if stats.samples == 0 {
        return "\u{2013}".to_string();
    }
    translate
        .t("JOBS.METRICS.AVG_P95")
        .replace("{avg}", &format_duration_ms(stats.avg_ms))
        .replace("{p95}", &format_duration_ms(stats.p95_ms))
}

/// `now (peak n)`.
fn with_peak(translate: &YewI18n, now: u32, peak: u32) -> String {
    translate.t("JOBS.METRICS.WITH_PEAK").replace("{now}", &now.to_string()).replace("{peak}", &peak.to_string())
}

fn lane_title_key(lane: &str) -> &'static str {
    match lane {
        JOB_LANE_PLAYLIST_UPDATE => "JOBS.METRICS.PLAYLIST_UPDATE_TITLE",
        _ => "JOBS.METRICS.TITLE",
    }
}

#[derive(Properties, Clone, PartialEq, Eq)]
pub struct JobMetricsCardProps {
    pub lane: &'static str,
}

#[component]
pub fn JobMetricsCard(props: &JobMetricsCardProps) -> Html {
    let lane_name = props.lane;
    let translate = use_translation();
    let services = use_service_context();
    let can_read = services.auth.has_permission(job_lane_read_permission(lane_name));
    let metrics = use_state(|| None::<Rc<JobLaneMetricsDto>>);
    let unavailable = use_state(|| false);
    let request_generation = use_mut_ref(|| 0_u64);

    let reload = {
        let metrics = metrics.clone();
        let unavailable = unavailable.clone();
        Callback::from(move |()| {
            let metrics = metrics.clone();
            let unavailable = unavailable.clone();
            let request_generation = request_generation.clone();
            let generation = {
                let mut current = request_generation.borrow_mut();
                *current = current.wrapping_add(1);
                *current
            };
            spawn_local(async move {
                let response = JobService::fetch_metrics().await;
                if generation != *request_generation.borrow() {
                    return;
                }
                match response {
                    Ok(all) => match all.lanes.into_iter().find(|entry| entry.lane == lane_name) {
                        Some(entry) => {
                            unavailable.set(false);
                            metrics.set(Some(Rc::new(entry.metrics)));
                        }
                        None => unavailable.set(true),
                    },
                    Err(Error::NotFound) => unavailable.set(true),
                    // Keep the last numbers; the next event or poll tries again.
                    Err(err) => warn!("Failed to load job metrics: {err}"),
                }
            });
        })
    };

    use_job_refresh(Some(lane_name), can_read, reload);

    if !can_read || *unavailable {
        return Html::default();
    }

    let title = translate.t(lane_title_key(lane_name));
    let Some(metrics) = metrics.as_ref() else {
        return html! {
            <Card class="tp__job-metrics-card">
                <div class="tp__status-card">
                    <span class="tp__status-card__title"><AppIcon name="Hourglass" />{title}</span>
                    <div class="tp__status-card__body">{translate.t("LABEL.LOADING")}</div>
                </div>
            </Card>
        };
    };

    let now = now_ms();
    let rejected = metrics.rejected_full.saturating_add(metrics.rejected_source_limit);
    let headline = translate
        .t("JOBS.METRICS.HEADLINE")
        .replace("{queued}", &metrics.queued.to_string())
        .replace("{running}", &metrics.running.to_string());
    let rows = [
        (translate.t("JOBS.METRICS.QUEUED"), with_peak(&translate, metrics.queued, metrics.peak_queued)),
        (translate.t("JOBS.METRICS.RUNNING"), with_peak(&translate, metrics.running, metrics.peak_running)),
        (translate.t("JOBS.METRICS.SUCCESS_RATE"), format_success_rate(metrics.success_rate)),
        (translate.t("JOBS.METRICS.WAIT"), duration_stats(&translate, &metrics.wait)),
        (translate.t("JOBS.METRICS.RUN"), duration_stats(&translate, &metrics.run)),
        (translate.t("JOBS.METRICS.ACCEPTED"), metrics.accepted.to_string()),
        (translate.t("JOBS.METRICS.MERGED"), metrics.merged.to_string()),
        (
            translate.t("JOBS.METRICS.REJECTED"),
            translate
                .t("JOBS.METRICS.REJECTED_DETAIL")
                .replace("{total}", &rejected.to_string())
                .replace("{full}", &metrics.rejected_full.to_string())
                .replace("{source}", &metrics.rejected_source_limit.to_string()),
        ),
        (translate.t("JOBS.METRICS.EXPIRED"), metrics.expired.to_string()),
        (translate.t("JOBS.METRICS.CANCELLED"), metrics.cancelled.to_string()),
    ];

    let mut last_success = metrics.last_success.clone();
    last_success.sort_by_key(|entry| std::cmp::Reverse(entry.at));

    html! {
        <Card class="tp__job-metrics-card">
            <div class="tp__status-card">
                <span class="tp__status-card__title"><AppIcon name="Hourglass" />{title}</span>
                <div class="tp__status-card__body">{headline}</div>
                <dl class="tp__job-metrics-card__grid">
                    { for rows.into_iter().map(|(label, value)| html! {
                        <>
                            <dt>{label}</dt>
                            <dd>{value}</dd>
                        </>
                    }) }
                </dl>
                if !last_success.is_empty() {
                    <div class="tp__status-card__footer tp__job-metrics-card__last-success">
                        <span class="tp__job-metrics-card__last-success-title">{translate.t("JOBS.METRICS.LAST_SUCCESS")}</span>
                        <ul>
                            { for last_success.iter().take(LAST_SUCCESS_SHOWN).map(|entry| html! {
                                <li key={entry.resource.clone()}>
                                    <span class="tp__job-metrics-card__resource">{entry.resource.clone()}</span>
                                    <span>{format_timestamp_ms(entry.at, now)}</span>
                                </li>
                            }) }
                        </ul>
                    </div>
                }
            </div>
        </Card>
    }
}
