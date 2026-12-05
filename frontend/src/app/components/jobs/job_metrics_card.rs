//! Stats tiles of the job lanes: one per lane the caller may read, each with the lane's
//! counters - load now and at its peak, how runs end, how long jobs wait and run, and when
//! each resource last succeeded.
//!
//! [`JobMetricsCards`] reads every lane's metrics with one request and re-reads on any job
//! event; [`JobMetricsCard`] only draws the numbers it is given.

use super::{
    job_format::{format_duration_ms, format_success_rate, format_timestamp_ms, job_lane_title},
    use_job_refresh::{now_ms, use_job_refresh, ReloadOrder},
};
use crate::{
    app::components::{AppIcon, Card, TextButton},
    error::Error,
    hooks::use_service_context,
    i18n::{use_translation, YewI18n},
    services::JobService,
};
use log::warn;
use shared::model::{
    job_lane_read_permission, JobDurationStatsDto, JobLaneMetricsDto, JobLaneMetricsEntryDto, JOB_LANES,
};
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

/// The lanes to draw, in [`JOB_LANES`] order; a lane this Web UI does not know goes last.
///
/// The server only reports lanes the caller may read, so the list is the answer as it came,
/// just sorted.
fn ordered_lanes(mut lanes: Vec<JobLaneMetricsEntryDto>) -> Vec<JobLaneMetricsEntryDto> {
    lanes.sort_by_key(|entry| JOB_LANES.iter().position(|lane| *lane == entry.lane).unwrap_or(JOB_LANES.len()));
    lanes
}

#[derive(Properties, Clone, PartialEq)]
pub struct JobMetricsCardsProps {
    /// Drawn above the tiles, and only when there is at least one.
    #[prop_or_default]
    pub header: Option<Html>,
    /// The page that shows the tiles is on screen. Pages stay mounted while hidden, so
    /// without this a hidden page keeps polling the server.
    #[prop_or(true)]
    pub active: bool,
}

/// One stats tile per lane the caller may read, inside one `tp__stats__body-group`.
#[component]
pub fn JobMetricsCards(props: &JobMetricsCardsProps) -> Html {
    let translate = use_translation();
    let services = use_service_context();
    let can_read_any = JOB_LANES.iter().any(|lane| services.auth.has_permission(job_lane_read_permission(lane)));
    let lanes = use_state(|| None::<Rc<Vec<JobLaneMetricsEntryDto>>>);
    let unavailable = use_state(|| false);
    let load_failed = use_state(|| false);
    let reload_order = use_mut_ref(ReloadOrder::default);

    let reload = {
        let lanes = lanes.clone();
        let unavailable = unavailable.clone();
        let load_failed = load_failed.clone();
        Callback::from(move |()| {
            let lanes = lanes.clone();
            let unavailable = unavailable.clone();
            let load_failed = load_failed.clone();
            let reload_order = reload_order.clone();
            let generation = reload_order.borrow_mut().issue();
            spawn_local(async move {
                let response = JobService::fetch_metrics().await;
                // Event bursts start reloads faster than a slow fetch answers; show every
                // answer that is newer than the one on screen, not only the latest request's.
                if !reload_order.borrow_mut().accept(generation) {
                    return;
                }
                match response {
                    Ok(all) => {
                        load_failed.set(false);
                        unavailable.set(false);
                        lanes.set(Some(Rc::new(ordered_lanes(all.lanes))));
                    }
                    // A server without the job queue: nothing to show.
                    Err(Error::NotFound) => unavailable.set(true),
                    // Shown only before the first numbers arrive; later the last numbers stay
                    // and the next event or poll tries again.
                    Err(err) => {
                        warn!("Failed to load job metrics: {err}");
                        load_failed.set(true);
                    }
                }
            });
        })
    };

    // Every lane's tile is on screen, so every lane's events matter.
    // A 404 stops the polling; opening the page again tries once more, for a server that
    // gained the job queue since.
    {
        let unavailable = unavailable.clone();
        use_effect_with(props.active, move |&active| {
            if active && *unavailable {
                unavailable.set(false);
            }
        });
    }
    use_job_refresh(None, can_read_any && props.active && !*unavailable, reload.clone());

    if !can_read_any || *unavailable {
        return Html::default();
    }

    let tiles = match lanes.as_ref() {
        None if *load_failed => html! {
            <Card class="tp__job-metrics-card">
                <div class="tp__status-card">
                    <span class="tp__status-card__title"><AppIcon name="Hourglass" />{translate.t("LABEL.JOBS")}</span>
                    <div class="tp__status-card__body tp__job-metrics-card__load-error" role="alert">
                        <span class="tp__error-text">{translate.t("JOBS.METRICS.LOAD_FAILED")}</span>
                        <TextButton name="retry_job_metrics" icon="Refresh" title={translate.t("LABEL.RETRY")}
                            onclick={reload.reform(|_: String| ())} />
                    </div>
                </div>
            </Card>
        },
        None => html! {
            <Card class="tp__job-metrics-card">
                <div class="tp__status-card">
                    <span class="tp__status-card__title"><AppIcon name="Hourglass" />{translate.t("LABEL.JOBS")}</span>
                    <div class="tp__status-card__body">{translate.t("LABEL.LOADING")}</div>
                </div>
            </Card>
        },
        Some(lanes) if lanes.is_empty() => return Html::default(),
        Some(lanes) => html! {
            { for lanes.iter().map(|entry| html! {
                <JobMetricsCard key={entry.lane.clone()} lane={AttrValue::from(entry.lane.clone())}
                    metrics={Rc::new(entry.metrics.clone())} />
            }) }
        },
    };

    html! {
        <>
            { props.header.clone().unwrap_or_default() }
            <div class="tp__stats__body-group tp__job-metrics-cards">{ tiles }</div>
        </>
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct JobMetricsCardProps {
    pub lane: AttrValue,
    pub metrics: Rc<JobLaneMetricsDto>,
}

/// The stats tile of one lane.
#[component]
pub fn JobMetricsCard(props: &JobMetricsCardProps) -> Html {
    let translate = use_translation();
    let title = job_lane_title(|key| translate.t(key), &props.lane);
    let metrics = &props.metrics;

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

#[cfg(test)]
mod tests {
    use super::ordered_lanes;
    use shared::model::{
        JobLaneMetricsDto, JobLaneMetricsEntryDto, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
        JOB_LANE_LIBRARY_SCAN, JOB_LANE_PLAYLIST_UPDATE, JOB_LANE_PLUGIN_TASK,
    };

    fn entry(lane: &str) -> JobLaneMetricsEntryDto {
        JobLaneMetricsEntryDto { lane: lane.to_string(), metrics: JobLaneMetricsDto::default() }
    }

    #[test]
    fn tiles_follow_the_lane_order_with_unknown_lanes_last() {
        let lanes = ordered_lanes(vec![
            entry("epg_refresh"),
            entry(JOB_LANE_PLUGIN_TASK),
            entry(JOB_LANE_IMDB_RATINGS_UPDATE),
            entry(JOB_LANE_PLAYLIST_UPDATE),
            entry(JOB_LANE_GEOIP_UPDATE),
            entry(JOB_LANE_LIBRARY_SCAN),
        ]);
        let names: Vec<&str> = lanes.iter().map(|entry| entry.lane.as_str()).collect();
        assert_eq!(
            names,
            [
                JOB_LANE_PLAYLIST_UPDATE,
                JOB_LANE_LIBRARY_SCAN,
                JOB_LANE_GEOIP_UPDATE,
                JOB_LANE_IMDB_RATINGS_UPDATE,
                JOB_LANE_PLUGIN_TASK,
                "epg_refresh"
            ]
        );
    }

    #[test]
    fn a_caller_who_reads_only_some_lanes_gets_only_their_tiles() {
        // The server leaves out unreadable lanes; the order of the rest is kept.
        let lanes = ordered_lanes(vec![
            entry(JOB_LANE_PLUGIN_TASK),
            entry(JOB_LANE_GEOIP_UPDATE),
            entry(JOB_LANE_LIBRARY_SCAN),
        ]);
        let names: Vec<&str> = lanes.iter().map(|entry| entry.lane.as_str()).collect();
        assert_eq!(names, [JOB_LANE_LIBRARY_SCAN, JOB_LANE_GEOIP_UPDATE, JOB_LANE_PLUGIN_TASK]);
    }
}
