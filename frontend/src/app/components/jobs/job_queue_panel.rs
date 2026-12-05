//! The queue of one job lane: running jobs, waiting jobs and recent history, with cancel and
//! move-to-front for callers who may change the lane. Any lane: the title, the cancel rules
//! and the result line follow the lane and the jobs the server reports.

use super::{
    job_format::{
        format_duration_ms, format_timestamp_ms, job_error_text, job_lane_title, job_offers_cancel, job_priority_key,
        job_result_summary, job_source_label, job_state_key, job_state_modifier, span_ms,
    },
    use_job_refresh::{use_job_refresh, use_ticking_now_ms, ReloadOrder},
};
use crate::{
    app::components::{Card, CollapsePanel, TextButton},
    error::Error,
    hooks::use_service_context,
    html_if,
    i18n::{use_translation, YewI18n},
    model::DialogResult,
    services::{DialogService, JobService},
};
use log::warn;
use shared::model::{job_lane_read_permission, job_lane_write_permission, JobDto, JobLaneDto, JobPriority, JobState};
use std::rc::Rc;
use yew::{platform::spawn_local, prelude::*};

/// `N / size queued, M / max running`.
fn lane_counts(translate: &YewI18n, lane: &JobLaneDto) -> String {
    translate
        .t("JOBS.QUEUE.COUNTS")
        .replace("{queued}", &lane.queued.len().to_string())
        .replace("{queue_size}", &lane.settings.queue_size.to_string())
        .replace("{running}", &lane.running.len().to_string())
        .replace("{max_parallel}", &lane.settings.max_parallel.to_string())
}

/// A label and its value, as one item of a job's fact line.
fn fact(label: String, value: String) -> Html {
    html! {
        <span class="tp__job-queue__fact">
            <span class="tp__job-queue__fact-label">{label}</span>
            <span class="tp__job-queue__fact-value">{value}</span>
        </span>
    }
}

fn state_badge(translate: &YewI18n, state: JobState) -> Html {
    let label = translate.t(job_state_key(state));
    html! { <span class={classes!("tp__task-status", job_state_modifier(state))}>{label}</span> }
}

fn priority_badge(translate: &YewI18n, priority: JobPriority) -> Html {
    let modifier = match priority {
        JobPriority::High => "tp__job-queue__priority--high",
        JobPriority::Normal => "tp__job-queue__priority--normal",
        JobPriority::Low => "tp__job-queue__priority--low",
    };
    html! {
        <span class={classes!("tp__job-queue__priority", modifier)}>{translate.t(job_priority_key(priority))}</span>
    }
}

/// What a job action ended in, said to the user.
fn action_feedback(
    services: &crate::hooks::Services,
    translate: &YewI18n,
    result: Result<JobDto, Error>,
    ok_key: &str,
) {
    match result {
        Ok(job) if job.cancel_requested && job.state == JobState::Running => {
            services.toastr.info(translate.t("JOBS.QUEUE.CANCEL_REQUESTED"));
        }
        Ok(_) => services.toastr.success(translate.t(ok_key)),
        Err(Error::NotFound) => services.toastr.warning(translate.t("JOBS.QUEUE.JOB_GONE")),
        Err(Error::Conflict(_)) => services.toastr.warning(translate.t("JOBS.QUEUE.JOB_MOVED_ON")),
        Err(err) => services.toastr.error(translate.t("JOBS.QUEUE.ACTION_FAILED").replace("{error}", &err.to_string())),
    }
}

#[derive(Properties, Clone, PartialEq, Eq)]
pub struct JobQueuePanelProps {
    pub lane: &'static str,
    /// The page that shows the panel is on screen. Pages stay mounted while hidden, so
    /// without this a hidden page keeps polling the server.
    #[prop_or(true)]
    pub active: bool,
}

#[component]
pub fn JobQueuePanel(props: &JobQueuePanelProps) -> Html {
    let lane_name = props.lane;
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();
    let can_read = services.auth.has_permission(job_lane_read_permission(lane_name));
    let can_write = services.auth.has_permission(job_lane_write_permission(lane_name));

    let lane = use_state(|| None::<Rc<JobLaneDto>>);
    let load_failed = use_state(|| false);
    let unavailable = use_state(|| false);
    let busy_job = use_state(|| None::<String>);
    let reload_order = use_mut_ref(ReloadOrder::default);

    let reload = {
        let lane = lane.clone();
        let load_failed = load_failed.clone();
        let unavailable = unavailable.clone();
        Callback::from(move |()| {
            let lane = lane.clone();
            let load_failed = load_failed.clone();
            let unavailable = unavailable.clone();
            let reload_order = reload_order.clone();
            let generation = reload_order.borrow_mut().issue();
            spawn_local(async move {
                let response = JobService::fetch_lane(lane_name).await;
                // Event bursts start reloads faster than a slow fetch answers; show every
                // answer that is newer than the one on screen, not only the latest request's.
                if !reload_order.borrow_mut().accept(generation) {
                    return;
                }
                match response {
                    Ok(loaded) => {
                        load_failed.set(false);
                        unavailable.set(false);
                        lane.set(Some(Rc::new(loaded)));
                    }
                    // A server without the job queue, or a lane it does not have: nothing to show.
                    Err(Error::NotFound) => unavailable.set(true),
                    Err(err) => {
                        warn!("Failed to load job lane {lane_name}: {err}");
                        load_failed.set(true);
                    }
                }
            });
        })
    };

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
    use_job_refresh(Some(lane_name), can_read && props.active && !*unavailable, reload.clone());
    let has_live_jobs = lane.as_ref().is_some_and(|lane| !lane.queued.is_empty() || !lane.running.is_empty());
    let now = use_ticking_now_ms(has_live_jobs);

    let run_action = {
        let services = services.clone();
        let translate = translate.clone();
        let busy_job = busy_job.clone();
        let reload = reload.clone();
        Callback::from(move |(job, promote): (Rc<JobDto>, bool)| {
            if busy_job.is_some() {
                return;
            }
            let services = services.clone();
            let translate = translate.clone();
            let busy_job = busy_job.clone();
            let reload = reload.clone();
            let dialog = dialog.clone();
            spawn_local(async move {
                if !promote && job.state == JobState::Running {
                    let Some(dialog) = dialog else {
                        return;
                    };
                    let question = translate.t("JOBS.QUEUE.CANCEL_RUNNING_CONFIRM").replace("{summary}", &job.summary);
                    if dialog.confirm(&question).await != DialogResult::Ok {
                        return;
                    }
                }
                busy_job.set(Some(job.id.clone()));
                let (result, ok_key) = if promote {
                    (JobService::promote(&job.lane, &job.id).await, "JOBS.QUEUE.PROMOTED")
                } else {
                    (JobService::cancel(&job.lane, &job.id).await, "JOBS.QUEUE.CANCELLED")
                };
                action_feedback(&services, &translate, result, ok_key);
                busy_job.set(None);
                reload.emit(());
            });
        })
    };

    if !can_read || *unavailable {
        return Html::default();
    }

    let action_button = |job: &Rc<JobDto>, promote: bool| {
        let (name, icon, title) = if promote {
            (format!("promote_{}", job.id), "ArrowUp", translate.t("JOBS.QUEUE.MOVE_TO_FRONT"))
        } else {
            (format!("cancel_{}", job.id), "Cancel", translate.t("JOBS.QUEUE.CANCEL"))
        };
        let aria_label = format!("{title}: {}", job.summary);
        let run_action = run_action.clone();
        let job = Rc::clone(job);
        html! {
            <TextButton
                name={name}
                icon={icon}
                title={title}
                aria_label={Some(aria_label)}
                disabled={busy_job.is_some()}
                onclick={Callback::from(move |_| run_action.emit((Rc::clone(&job), promote)))}
            />
        }
    };

    let render_running = |job: &Rc<JobDto>| {
        let started = job.started_at.unwrap_or(job.queued_at);
        html! {
            <li key={job.id.clone()} class="tp__job-queue__job">
                <div class="tp__job-queue__job-main">
                    <div class="tp__job-queue__job-title">
                        if job.cancel_requested {
                            <span class="tp__task-status tp__task-status--waiting">{translate.t("JOBS.QUEUE.STOPPING")}</span>
                        } else {
                            { state_badge(&translate, job.state) }
                        }
                        <span class="tp__job-queue__summary">{job.summary.clone()}</span>
                    </div>
                    <div class="tp__job-queue__facts">
                        { fact(translate.t("JOBS.QUEUE.SOURCE"), job_source_label(|key| translate.t(key), &job.source)) }
                        { fact(translate.t("JOBS.QUEUE.STARTED"), format_timestamp_ms(started, now)) }
                        { fact(translate.t("JOBS.QUEUE.ELAPSED"), format_duration_ms(span_ms(started, now))) }
                    </div>
                    { html_if!(job.progress.as_deref().is_some_and(|progress| !progress.trim().is_empty()), {
                        <div class="tp__job-queue__progress" aria-live="polite">{job.progress.clone().unwrap_or_default()}</div>
                    }) }
                </div>
                { if can_write && job_offers_cancel(job) {
                    html! { <div class="tp__job-queue__job-actions">{ action_button(job, false) }</div> }
                } else if can_write && !job.cancel_requested {
                    html! { <span class="tp__job-queue__not-cancellable">{translate.t("JOBS.QUEUE.NOT_CANCELLABLE")}</span> }
                } else {
                    Html::default()
                } }
            </li>
        }
    };

    let render_queued = |job: &Rc<JobDto>| {
        let position = job.position.map_or_else(String::new, |position| format!("#{position}"));
        html! {
            <li key={job.id.clone()} class="tp__job-queue__job">
                <div class="tp__job-queue__job-main">
                    <div class="tp__job-queue__job-title">
                        <span class="tp__job-queue__position">{position}</span>
                        { priority_badge(&translate, job.priority) }
                        <span class="tp__job-queue__summary">{job.summary.clone()}</span>
                    </div>
                    <div class="tp__job-queue__facts">
                        { fact(translate.t("JOBS.QUEUE.SOURCE"), job_source_label(|key| translate.t(key), &job.source)) }
                        { fact(translate.t("JOBS.QUEUE.WAITED"), format_duration_ms(span_ms(job.queued_at, now))) }
                        { job.expires_at.map_or_else(Html::default, |expires_at| {
                            fact(translate.t("JOBS.QUEUE.EXPIRES_IN"), format_duration_ms(span_ms(now, expires_at)))
                        }) }
                        { html_if!(job.merged_requests > 0, {
                            <span class="tp__job-queue__fact tp__job-queue__merged">
                                {translate.t("JOBS.QUEUE.MERGED").replace("{count}", &job.merged_requests.to_string())}
                            </span>
                        }) }
                    </div>
                </div>
                { html_if!(can_write, {
                    <div class="tp__job-queue__job-actions">
                        { html_if!(job.position.is_some_and(|position| position > 1), { action_button(job, true) }) }
                        { html_if!(job_offers_cancel(job), { action_button(job, false) }) }
                    </div>
                }) }
            </li>
        }
    };

    let render_finished = |job: &Rc<JobDto>| {
        let finished = job.finished_at.map(|at| format_timestamp_ms(at, now));
        html! {
            <li key={job.id.clone()} class="tp__job-queue__job">
                <div class="tp__job-queue__job-main">
                    <div class="tp__job-queue__job-title">
                        { state_badge(&translate, job.state) }
                        <span class="tp__job-queue__summary">{job.summary.clone()}</span>
                    </div>
                    <div class="tp__job-queue__facts">
                        { fact(translate.t("JOBS.QUEUE.SOURCE"), job_source_label(|key| translate.t(key), &job.source)) }
                        { fact(translate.t("JOBS.QUEUE.QUEUED_AT"), format_timestamp_ms(job.queued_at, now)) }
                        { job.started_at.map_or_else(Html::default, |at| fact(translate.t("JOBS.QUEUE.STARTED"), format_timestamp_ms(at, now))) }
                        { finished.map_or_else(Html::default, |at| fact(translate.t("JOBS.QUEUE.FINISHED"), at)) }
                        { job.wait_ms.map_or_else(Html::default, |ms| fact(translate.t("JOBS.QUEUE.WAIT"), format_duration_ms(ms))) }
                        { job.run_ms.map_or_else(Html::default, |ms| fact(translate.t("JOBS.QUEUE.RUN"), format_duration_ms(ms))) }
                    </div>
                    { job_result_summary(|key| translate.t(key), job).map_or_else(Html::default, |summary| html! {
                        <div class="tp__job-queue__result">{summary}</div>
                    }) }
                    { job_error_text(job).map_or_else(Html::default, |error| html! {
                        <div class="tp__error-text tp__job-queue__error">{error.to_string()}</div>
                    }) }
                </div>
            </li>
        }
    };

    let render_list = |jobs: &[JobDto], empty_key: &str, render: &dyn Fn(&Rc<JobDto>) -> Html| {
        if jobs.is_empty() {
            html! { <p class="tp__job-queue__empty">{translate.t(empty_key)}</p> }
        } else {
            html! {
                <ul class="tp__job-queue__list">
                    { for jobs.iter().map(|job| render(&Rc::new(job.clone()))) }
                </ul>
            }
        }
    };

    let title = job_lane_title(|key| translate.t(key), lane_name);
    let body = lane.as_ref().map_or_else(
        || {
            if *load_failed {
                Html::default()
            } else {
                html! { <p class="tp__job-queue__empty">{translate.t("LABEL.LOADING")}</p> }
            }
        },
        |lane| {
            let history_title = translate.t("JOBS.QUEUE.HISTORY").replace("{count}", &lane.history.len().to_string());
            html! {
                <>
                    <section class="tp__job-queue__section" aria-label={translate.t("JOBS.QUEUE.RUNNING")}>
                        <h3>{translate.t("JOBS.QUEUE.RUNNING")}</h3>
                        { render_list(&lane.running, "JOBS.QUEUE.EMPTY_RUNNING", &render_running) }
                    </section>
                    <section class="tp__job-queue__section" aria-label={translate.t("JOBS.QUEUE.QUEUED")}>
                        <h3>{translate.t("JOBS.QUEUE.QUEUED")}</h3>
                        { render_list(&lane.queued, "JOBS.QUEUE.EMPTY_QUEUED", &render_queued) }
                    </section>
                    <CollapsePanel class="tp__job-queue__history" expanded={false} title={history_title}>
                        { render_list(&lane.history, "JOBS.QUEUE.EMPTY_HISTORY", &render_finished) }
                    </CollapsePanel>
                </>
            }
        },
    );

    html! {
        <Card class="tp__job-queue">
            <div class="tp__job-queue__header">
                <h2>{title}</h2>
                { lane.as_ref().map_or_else(Html::default, |lane| html! {
                    <span class="tp__job-queue__counts" role="status">{lane_counts(&translate, lane)}</span>
                }) }
            </div>
            { html_if!(*load_failed, {
                <div class="tp__job-queue__load-error" role="alert">
                    <span class="tp__error-text">{translate.t("JOBS.QUEUE.LOAD_FAILED")}</span>
                    <TextButton name="retry_job_lane" icon="Refresh" title={translate.t("LABEL.RETRY")}
                        onclick={reload.reform(|_: String| ())} />
                </div>
            }) }
            { body }
        </Card>
    }
}
