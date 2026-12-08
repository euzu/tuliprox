//! The numbers of one lane, drawn inside its queue panel: a one-line digest that is always
//! visible, and the full counters (load now and at its peak, how runs end, how long jobs wait
//! and run, and when each resource last succeeded) in a collapsed section.

use super::job_format::{format_duration_ms, format_success_rate, format_timestamp_ms};
use crate::i18n::{use_translation, YewI18n};
use shared::model::{JobDurationStatsDto, JobLaneMetricsDto};
use std::rc::Rc;
use yew::prelude::*;

/// Resources listed under "last success"; the rest would crowd the panel.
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

/// The figures of the digest line, as label and value; only what there is something to say about.
fn digest(translate: &YewI18n, metrics: &JobLaneMetricsDto) -> Vec<(String, String)> {
    let mut figures = Vec::new();
    if metrics.success_rate.is_some() {
        figures.push((translate.t("JOBS.METRICS.SUCCESS_RATE"), format_success_rate(metrics.success_rate)));
    }
    if metrics.run.samples > 0 {
        figures.push((translate.t("JOBS.METRICS.RUN"), format_duration_ms(metrics.run.avg_ms)));
    }
    if metrics.wait.samples > 0 {
        figures.push((translate.t("JOBS.METRICS.WAIT"), format_duration_ms(metrics.wait.avg_ms)));
    }
    if metrics.accepted > 0 {
        figures.push((translate.t("JOBS.METRICS.ACCEPTED"), metrics.accepted.to_string()));
    }
    let rejected = metrics.rejected_full.saturating_add(metrics.rejected_source_limit);
    if rejected > 0 {
        figures.push((translate.t("JOBS.METRICS.REJECTED"), rejected.to_string()));
    }
    figures
}

#[derive(Properties, Clone, PartialEq)]
pub struct JobLaneStatsProps {
    pub metrics: Rc<JobLaneMetricsDto>,
}

/// One quiet line under a lane's title: success rate, average run and wait, requests.
#[component]
pub fn JobLaneDigest(props: &JobLaneStatsProps) -> Html {
    let translate = use_translation();
    let figures = digest(&translate, &props.metrics);
    if figures.is_empty() {
        return Html::default();
    }
    html! {
        <div class="tp__job-queue__digest">
            { for figures.into_iter().map(|(label, value)| html! {
                <span class="tp__job-queue__digest-item">
                    <span class="tp__job-queue__digest-label">{label}</span>
                    <span class="tp__job-queue__digest-value">{value}</span>
                </span>
            }) }
        </div>
    }
}

/// All counters of a lane, and when its targets and inputs last succeeded.
#[component]
pub fn JobLaneDetails(props: &JobLaneStatsProps) -> Html {
    let translate = use_translation();
    let metrics = &props.metrics;
    let now = super::use_job_refresh::now_ms();
    let rejected = metrics.rejected_full.saturating_add(metrics.rejected_source_limit);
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
        <div class="tp__job-queue__details">
            <dl class="tp__job-queue__grid">
                { for rows.into_iter().map(|(label, value)| html! {
                    <>
                        <dt>{label}</dt>
                        <dd>{value}</dd>
                    </>
                }) }
            </dl>
            if !last_success.is_empty() {
                <div class="tp__job-queue__last-success">
                    <span class="tp__job-queue__last-success-title">{translate.t("JOBS.METRICS.LAST_SUCCESS")}</span>
                    <ul>
                        { for last_success.iter().take(LAST_SUCCESS_SHOWN).map(|entry| html! {
                            <li key={entry.resource.clone()}>
                                <span class="tp__job-queue__resource">{entry.resource.clone()}</span>
                                <span>{format_timestamp_ms(entry.at, now)}</span>
                            </li>
                        }) }
                    </ul>
                </div>
            }
        </div>
    }
}
