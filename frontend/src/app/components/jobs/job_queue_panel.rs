//! The queue of one job lane: running jobs, waiting jobs and recent history, with pause, cancel,
//! move-to-front, retry and clear-history for callers who may change the lane. Any lane: the
//! title, the cancel rules and the result line follow the lane and the jobs the server reports.
//!
//! The panel only draws what the Jobs page hands it; the page reads the server and asks for
//! a fresh read through `on_changed` once an action went through.

use super::{
    job_format::{
        format_duration_ms, format_timestamp_ms, job_error_text, job_failed, job_lane_title, job_offers_cancel,
        job_offers_retry, job_priority_key, job_rejected_message, job_result_summary, job_source_label, job_state_key,
        job_state_modifier, lane_is_active, span_ms,
    },
    job_lane_stats::{JobLaneDetails, JobLaneDigest},
    job_selection::{job_key, section_all_selected, JobKey},
};
use crate::{
    app::components::{CollapsePanel, SelectionPageCheckbox, SelectionRowCheckbox, TextButton},
    error::Error,
    hooks::use_service_context,
    html_if,
    i18n::{use_translation, YewI18n},
    model::DialogResult,
    services::{DialogService, JobService},
};
use shared::model::{job_lane_write_permission, JobDto, JobLaneDto, JobPriority, JobState};
use std::{collections::HashSet, rc::Rc};
use yew::{platform::spawn_local, prelude::*};

/// `1 running · 2 waiting`, for a lane with work.
fn lane_status(translate: &YewI18n, lane: &JobLaneDto) -> String {
    translate
        .t("JOBS.QUEUE.STATUS_BUSY")
        .replace("{running}", &lane.running.len().to_string())
        .replace("{waiting}", &lane.queued.len().to_string())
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

/// `Attempt 2`, for a job the lane retried; nothing for a first run.
fn attempt_badge(translate: &YewI18n, job: &JobDto) -> Html {
    html_if!(job.attempt > 1, {
        <span class="tp__job-queue__priority">
            {translate.t("JOBS.QUEUE.ATTEMPT").replace("{attempt}", &job.attempt.to_string())}
        </span>
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobAction {
    Cancel,
    Promote,
    Retry,
}

/// What a job action ended in, said to the user.
fn action_feedback(
    services: &crate::hooks::Services,
    translate: &YewI18n,
    action: JobAction,
    // The job as it stands after the action, and whether a retry joined a job already waiting.
    result: Result<(Option<JobDto>, bool), Error>,
) {
    let done_key = match action {
        JobAction::Cancel => "JOBS.QUEUE.CANCELLED",
        JobAction::Promote => "JOBS.QUEUE.PROMOTED",
        JobAction::Retry => "JOBS.QUEUE.RETRY_QUEUED",
    };
    match result {
        Ok((Some(job), _)) if job.cancel_requested && job.state == JobState::Running => {
            services.toastr.info(translate.t("JOBS.QUEUE.CANCEL_REQUESTED"));
        }
        Ok((_, true)) if action == JobAction::Retry => {
            services.toastr.success(translate.t("JOBS.QUEUE.RETRY_MERGED"));
        }
        Ok(_) => services.toastr.success(translate.t(done_key)),
        Err(Error::NotFound) => services.toastr.warning(translate.t("JOBS.QUEUE.JOB_GONE")),
        Err(Error::Conflict(_)) if action == JobAction::Retry => {
            services.toastr.warning(translate.t("JOBS.QUEUE.RETRY_UNAVAILABLE"));
        }
        Err(Error::Conflict(_)) => services.toastr.warning(translate.t("JOBS.QUEUE.JOB_MOVED_ON")),
        Err(Error::JobRejected(rejected)) => {
            services.toastr.warning(job_rejected_message(|key| translate.t(key), &rejected));
        }
        Err(err) => services.toastr.error(translate.t("JOBS.QUEUE.ACTION_FAILED").replace("{error}", &err.to_string())),
    }
}

#[derive(Properties, Clone, PartialEq)]
pub struct JobQueuePanelProps {
    pub lane: Rc<JobLaneDto>,
    /// The browser clock in Unix milliseconds; the page ticks it so waiting and running times move.
    pub now: i64,
    /// Asks the page to read the queue again, after an action went through.
    pub on_changed: Callback<()>,
    /// Show only what failed: the failures in the history and the jobs waiting for a retry.
    #[prop_or_default]
    pub failed_only: bool,
    /// The selected jobs of the Jobs page, as lane and id keys.
    pub selected_jobs: Rc<HashSet<JobKey>>,
    /// Toggles one job in the selection.
    pub on_toggle_job: Callback<JobKey>,
    /// Selects or deselects one shown section of jobs.
    pub on_toggle_jobs: Callback<(Vec<JobKey>, bool)>,
    /// A bulk cancel of the Jobs page is running; checkboxes stay disabled then.
    #[prop_or_default]
    pub bulk_busy: bool,
}

#[component]
pub fn JobQueuePanel(props: &JobQueuePanelProps) -> Html {
    let lane = &props.lane;
    let now = props.now;
    let lane_name = lane.lane.clone();
    let translate = use_translation();
    let services = use_service_context();
    let dialog = use_context::<DialogService>();
    let can_write = services.auth.has_permission(job_lane_write_permission(&lane_name));
    let busy_job = use_state(|| None::<String>);

    let run_action = {
        let services = services.clone();
        let translate = translate.clone();
        let busy_job = busy_job.clone();
        let on_changed = props.on_changed.clone();
        let dialog = dialog.clone();
        Callback::from(move |(job, action): (Rc<JobDto>, JobAction)| {
            if busy_job.is_some() {
                return;
            }
            let services = services.clone();
            let translate = translate.clone();
            let busy_job = busy_job.clone();
            let on_changed = on_changed.clone();
            let dialog = dialog.clone();
            spawn_local(async move {
                if action == JobAction::Cancel && job.state == JobState::Running {
                    let Some(dialog) = dialog else {
                        return;
                    };
                    let question = translate.t("JOBS.QUEUE.CANCEL_RUNNING_CONFIRM").replace("{summary}", &job.summary);
                    if dialog.confirm(&question).await != DialogResult::Ok {
                        return;
                    }
                }
                busy_job.set(Some(job.id.clone()));
                let result = match action {
                    JobAction::Cancel => JobService::cancel(&job.lane, &job.id).await.map(|job| (Some(job), false)),
                    JobAction::Promote => JobService::promote(&job.lane, &job.id).await.map(|job| (Some(job), false)),
                    JobAction::Retry => JobService::retry(&job.lane, &job.id).await.map(|merged| (None, merged)),
                };
                action_feedback(&services, &translate, action, result);
                busy_job.set(None);
                on_changed.emit(());
            });
        })
    };

    let clear_history = {
        let services = services.clone();
        let translate = translate.clone();
        let busy_job = busy_job.clone();
        let on_changed = props.on_changed.clone();
        let lane_name = lane_name.clone();
        let count = lane.history.len();
        Callback::from(move |_: String| {
            if busy_job.is_some() {
                return;
            }
            let services = services.clone();
            let translate = translate.clone();
            let busy_job = busy_job.clone();
            let on_changed = on_changed.clone();
            let dialog = dialog.clone();
            let lane_name = lane_name.clone();
            spawn_local(async move {
                let Some(dialog) = dialog else {
                    return;
                };
                let question = translate.t("JOBS.QUEUE.CLEAR_HISTORY_CONFIRM").replace("{count}", &count.to_string());
                if dialog.confirm(&question).await != DialogResult::Ok {
                    return;
                }
                busy_job.set(Some(lane_name.clone()));
                match JobService::clear_history(&lane_name).await {
                    Ok(()) => services.toastr.success(translate.t("JOBS.QUEUE.HISTORY_CLEARED")),
                    Err(err) => services
                        .toastr
                        .error(translate.t("JOBS.QUEUE.ACTION_FAILED").replace("{error}", &err.to_string())),
                }
                busy_job.set(None);
                on_changed.emit(());
            });
        })
    };

    let toggle_pause = {
        let services = services.clone();
        let translate = translate.clone();
        let busy_job = busy_job.clone();
        let on_changed = props.on_changed.clone();
        let lane_name = lane_name.clone();
        let pause = !lane.paused;
        Callback::from(move |_: String| {
            if busy_job.is_some() {
                return;
            }
            let services = services.clone();
            let translate = translate.clone();
            let busy_job = busy_job.clone();
            let on_changed = on_changed.clone();
            let lane_name = lane_name.clone();
            spawn_local(async move {
                busy_job.set(Some(lane_name.clone()));
                match JobService::set_paused(&lane_name, pause).await {
                    Ok(()) => services.toastr.success(translate.t(if pause {
                        "JOBS.QUEUE.PAUSE_DONE"
                    } else {
                        "JOBS.QUEUE.RESUME_DONE"
                    })),
                    Err(err) => services
                        .toastr
                        .error(translate.t("JOBS.QUEUE.ACTION_FAILED").replace("{error}", &err.to_string())),
                }
                busy_job.set(None);
                on_changed.emit(());
            });
        })
    };

    let action_button = |job: &Rc<JobDto>, action: JobAction| {
        let (name, icon, title) = match action {
            JobAction::Promote => (format!("promote_{}", job.id), "ArrowUp", translate.t("JOBS.QUEUE.MOVE_TO_FRONT")),
            JobAction::Cancel => (format!("cancel_{}", job.id), "Cancel", translate.t("JOBS.QUEUE.CANCEL")),
            JobAction::Retry => (format!("retry_{}", job.id), "Refresh", translate.t("JOBS.QUEUE.RETRY")),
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
                onclick={Callback::from(move |_| run_action.emit((Rc::clone(&job), action)))}
            />
        }
    };

    // A job is selectable exactly when its row offers the single Cancel action.
    let selectable = |job: &JobDto| can_write && job_offers_cancel(job);

    let row_checkbox = |job: &Rc<JobDto>| {
        let key = job_key(job);
        html! {
            <SelectionRowCheckbox<JobKey>
                id={key.clone()}
                checked={props.selected_jobs.contains(&key)}
                disabled={props.bulk_busy || busy_job.is_some()}
                aria_label={Some(format!("{}: {}", translate.t("JOBS.SELECTION.SELECT_JOB"), job.summary))}
                on_toggle={props.on_toggle_job.clone()}
            />
        }
    };

    let section_checkbox = |jobs: &[&JobDto]| {
        let keys: Vec<JobKey> = jobs.iter().filter(|job| selectable(job)).map(|job| job_key(job)).collect();
        if keys.is_empty() {
            return Html::default();
        }
        let all_selected = section_all_selected(&props.selected_jobs, &keys);
        let on_toggle_jobs = props.on_toggle_jobs.clone();
        let on_select_page = Callback::from(move |want_selected: bool| {
            on_toggle_jobs.emit((keys.clone(), want_selected));
        });
        html! {
            <SelectionPageCheckbox
                checked={all_selected}
                disabled={props.bulk_busy || busy_job.is_some()}
                aria_label={Some(translate.t("JOBS.SELECTION.SELECT_ALL_SHOWN"))}
                on_select_page={on_select_page}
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
                        { attempt_badge(&translate, job) }
                        { html_if!(job.timed_out, {
                            <span class="tp__task-status tp__task-status--waiting">{translate.t("JOBS.QUEUE.OVER_LIMIT")}</span>
                        }) }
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
                    html! { <div class="tp__job-queue__job-actions">{ action_button(job, JobAction::Cancel) }</div> }
                } else if can_write && !job.cancel_requested {
                    html! { <span class="tp__job-queue__not-cancellable">{translate.t("JOBS.QUEUE.NOT_CANCELLABLE")}</span> }
                } else {
                    Html::default()
                } }
                { if selectable(job) { row_checkbox(job) } else { Html::default() } }
            </li>
        }
    };

    let render_queued = |job: &Rc<JobDto>| {
        let position = job.position.map_or_else(String::new, |position| format!("#{position}"));
        let backoff = job.retry_at.filter(|at| *at > now);
        html! {
            <li key={job.id.clone()} class="tp__job-queue__job">
                <div class="tp__job-queue__job-main">
                    <div class="tp__job-queue__job-title">
                        <span class="tp__job-queue__position">{position}</span>
                        { priority_badge(&translate, job.priority) }
                        { attempt_badge(&translate, job) }
                        <span class="tp__job-queue__summary">{job.summary.clone()}</span>
                    </div>
                    <div class="tp__job-queue__facts">
                        { fact(translate.t("JOBS.QUEUE.SOURCE"), job_source_label(|key| translate.t(key), &job.source)) }
                        { fact(translate.t("JOBS.QUEUE.WAITED"), format_duration_ms(span_ms(job.queued_at, now))) }
                        { backoff.map_or_else(Html::default, |at| html! {
                            <span class="tp__job-queue__fact">
                                {translate.t("JOBS.QUEUE.RETRYING_IN").replace("{time}", &format_duration_ms(span_ms(now, at)))}
                            </span>
                        }) }
                        { job.expires_at.map_or_else(Html::default, |expires_at| {
                            fact(translate.t("JOBS.QUEUE.EXPIRES_IN"), format_duration_ms(span_ms(now, expires_at)))
                        }) }
                        { html_if!(job.merged_requests > 0, {
                            <span class="tp__job-queue__fact tp__job-queue__merged">
                                {translate.t("JOBS.QUEUE.MERGED").replace("{count}", &job.merged_requests.to_string())}
                            </span>
                        }) }
                    </div>
                    // Why the last attempt failed, while the job waits for the next one.
                    { job.error.as_deref().filter(|_| job.attempt > 1).map_or_else(Html::default, |error| html! {
                        <div class="tp__error-text tp__job-queue__error">
                            {format!("{}: {error}", translate.t("JOBS.QUEUE.LAST_ERROR"))}
                        </div>
                    }) }
                </div>
                { html_if!(can_write, {
                    <div class="tp__job-queue__job-actions">
                        { html_if!(job.position.is_some_and(|position| position > 1), { action_button(job, JobAction::Promote) }) }
                        { html_if!(job_offers_cancel(job), { action_button(job, JobAction::Cancel) }) }
                    </div>
                }) }
                { if selectable(job) { row_checkbox(job) } else { Html::default() } }
            </li>
        }
    };

    let render_finished = |job: &Rc<JobDto>| {
        let finished = job.finished_at.map(|at| format_timestamp_ms(at, now));
        html! {
            <li key={job.id.clone()} class={classes!("tp__job-queue__job", job_failed(job).then_some("tp__job-queue__job--failed"))}>
                <div class="tp__job-queue__job-main">
                    <div class="tp__job-queue__job-title">
                        { state_badge(&translate, job.state) }
                        { html_if!(job.timed_out, {
                            <span class="tp__task-status tp__task-status--waiting">{translate.t("JOBS.QUEUE.TIMED_OUT")}</span>
                        }) }
                        { attempt_badge(&translate, job) }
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
                { html_if!(can_write && job_offers_retry(job), {
                    <div class="tp__job-queue__job-actions">{ action_button(job, JobAction::Retry) }</div>
                }) }
            </li>
        }
    };

    let render_list = |jobs: &[&JobDto], empty_key: &str, render: &dyn Fn(&Rc<JobDto>) -> Html| {
        if jobs.is_empty() {
            html! { <p class="tp__job-queue__empty">{translate.t(empty_key)}</p> }
        } else {
            html! {
                <ul class="tp__job-queue__list">
                    { for jobs.iter().map(|job| render(&Rc::new((*job).clone()))) }
                </ul>
            }
        }
    };

    let active = lane_is_active(lane);
    let running: Vec<&JobDto> = lane.running.iter().collect();
    let queued: Vec<&JobDto> = lane.queued.iter().filter(|job| !props.failed_only || job.attempt > 1).collect();
    let history: Vec<&JobDto> = lane.history.iter().filter(|job| !props.failed_only || job_failed(job)).collect();
    let history_title = translate.t("JOBS.QUEUE.HISTORY").replace("{count}", &history.len().to_string());
    let history_empty_key = if props.failed_only { "JOBS.QUEUE.NO_FAILED" } else { "JOBS.QUEUE.EMPTY_HISTORY" };
    let title = job_lane_title(|key| translate.t(key), &lane_name);
    let status = if active { lane_status(&translate, lane) } else { translate.t("JOBS.QUEUE.IDLE") };
    let pause_title = translate.t(if lane.paused { "JOBS.QUEUE.RESUME" } else { "JOBS.QUEUE.PAUSE" });
    let metrics = Rc::new(lane.metrics.clone());
    // A lane that never took a request has no numbers worth a section.
    let has_stats = lane.metrics.accepted > 0 || lane.metrics.restored > 0;

    html! {
        <section class={classes!("tp__job-queue", if active { "tp__job-queue--busy" } else { "tp__job-queue--idle" })}>
            <div class="tp__job-queue__header">
                <h2>{title.clone()}</h2>
                <span class="tp__job-queue__status" role="status">
                    { html_if!(lane.paused, {
                        <span class="tp__task-status tp__task-status--waiting">{translate.t("JOBS.QUEUE.PAUSED")}</span>
                    }) }
                    { html_if!(active || !lane.paused, { <span>{status}</span> }) }
                </span>
                { html_if!(can_write, {
                    <TextButton
                        name={format!("pause_{lane_name}")}
                        icon={if lane.paused { "Play" } else { "Pause" }}
                        title={pause_title.clone()}
                        aria_label={Some(format!("{pause_title}: {title}"))}
                        disabled={busy_job.is_some()}
                        onclick={toggle_pause}
                    />
                }) }
            </div>
            <JobLaneDigest metrics={Rc::clone(&metrics)} />
            // An idle queue is just its header and the history: empty "nothing running" and
            // "nothing waiting" lines would only repeat what the header says.
            { html_if!(active && !props.failed_only, {
                <section class="tp__job-queue__section" aria-label={translate.t("JOBS.QUEUE.RUNNING")}>
                    <div class="tp__job-queue__section-header">
                        <h3>{translate.t("JOBS.QUEUE.RUNNING")}</h3>
                        { section_checkbox(&running) }
                    </div>
                    { render_list(&running, "JOBS.QUEUE.EMPTY_RUNNING", &render_running) }
                </section>
            }) }
            { html_if!(active && (!props.failed_only || !queued.is_empty()), {
                <section class="tp__job-queue__section" aria-label={translate.t("JOBS.QUEUE.QUEUED")}>
                    <div class="tp__job-queue__section-header">
                        <h3>{translate.t("JOBS.QUEUE.QUEUED")}</h3>
                        { section_checkbox(&queued) }
                    </div>
                    { render_list(&queued, "JOBS.QUEUE.EMPTY_QUEUED", &render_queued) }
                </section>
            }) }
            // An empty history is not worth a row of its own.
            { html_if!(!lane.history.is_empty(), {
            <CollapsePanel class="tp__job-queue__history" expanded={props.failed_only} title={history_title}>
                // Clearing forgets every finished job, not only the failed ones this view lists.
                { html_if!(can_write && !props.failed_only && !lane.history.is_empty(), {
                    <div class="tp__job-queue__history-actions">
                        <TextButton
                            name="clear_history"
                            icon="Delete"
                            title={translate.t("JOBS.QUEUE.CLEAR_HISTORY")}
                            disabled={busy_job.is_some()}
                            onclick={clear_history}
                        />
                    </div>
                }) }
                { render_list(&history, history_empty_key, &render_finished) }
            </CollapsePanel>
            })}
            { html_if!(has_stats, {
                <CollapsePanel class="tp__job-queue__history" expanded={false} title={translate.t("JOBS.QUEUE.DETAILS")}>
                    <JobLaneDetails metrics={Rc::clone(&metrics)} />
                </CollapsePanel>
            }) }
        </section>
    }
}
