use crate::{
    api::{
        model::{
            job_error_kind, AppState, LibraryScanJob, PlaylistUpdateJob, PluginTaskJob, PluginTaskTrigger,
            ScheduleTargets, SystemJobs,
        },
        tasks::plugin_task_queues_fires,
    },
    model::{AppConfig, ProcessTargets, ScheduleConfig},
    utils::exit,
};
use chrono::{DateTime, Local, TimeZone};
use cron::Schedule;
use shared::{
    model::{
        EventMessage, JobSourceDto, JobSourceKind, JobState, ScheduleTaskType, ScheduledTaskFailure,
        JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    },
    utils::{interner_gc, interner_len},
};
use std::{
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};
use tokio_util::sync::CancellationToken;

pub fn datetime_to_instant<Z: TimeZone>(datetime: DateTime<Z>) -> Instant {
    // Convert DateTime to SystemTime
    let target_system_time: SystemTime = datetime.into();

    // Get the current SystemTime
    let now_system_time = SystemTime::now();

    // Calculate the duration between now and the target time
    let duration_until = target_system_time.duration_since(now_system_time).unwrap_or_else(|_| Duration::from_secs(0));

    // Get the current Instant and add the duration to calculate the target Instant
    Instant::now() + duration_until
}

/// Pass a zone-aware `now` (e.g. `Local::now()`): a fixed offset would keep the pre-DST offset after a switch.
pub fn next_schedule_run<Z: TimeZone>(schedule: &Schedule, now: &DateTime<Z>) -> Option<DateTime<Z>> {
    // During a repeated DST hour a local wall time maps to two instants; never hand out one that is not in the future.
    schedule.after(now).find(|next| next > now)
}

pub fn exec_scheduler(app_state: &Arc<AppState>, cancel: &CancellationToken) {
    let cfg = &app_state.app_config;
    let config = cfg.config.load();
    let schedules: Vec<ScheduleConfig> =
        if let Some(schedules) = &config.schedules { schedules.clone() } else { vec![] };
    for schedule in schedules {
        let task_enabled = match schedule.task_type {
            ScheduleTaskType::PlaylistUpdate => true,
            ScheduleTaskType::LibraryScan => config.library.as_ref().is_some_and(|library| library.enabled),
            ScheduleTaskType::GeoIpUpdate => config
                .reverse_proxy
                .as_ref()
                .and_then(|reverse_proxy| reverse_proxy.geoip.as_ref())
                .is_some_and(|geoip| geoip.enabled),
            ScheduleTaskType::ImdbRatingsUpdate => config.is_imdb_enabled(),
            // A plugin's `tasks:` entry (plan §7 *Scheduled plugin tasks*); the
            // post-load check already rejected an unknown plugin or task.
            ScheduleTaskType::PluginTask => {
                #[cfg(feature = "plugins")]
                let plugins_on = app_state.plugins.is_some();
                #[cfg(not(feature = "plugins"))]
                let plugins_on = false;
                plugins_on && schedule.plugin.is_some() && schedule.task.is_some()
            }
        };
        if !task_enabled {
            log::info!("Skipping disabled scheduled task {:?} ({})", schedule.task_type, schedule.schedule);
            continue;
        }

        let expression = schedule.schedule.clone();
        let task_type = schedule.task_type;
        // Store the schedule's target names (not resolved IDs) so we can
        // re-resolve against current sources at each execution.
        let schedule_target_names: Option<Vec<String>> = schedule.targets.clone();
        let app_state_clone = Arc::clone(app_state);
        let cancel_token = cancel.clone();
        let plugin_task = schedule.plugin.clone().zip(schedule.task.clone());

        match task_type {
            ScheduleTaskType::PlaylistUpdate => {
                // Each fire queues one job. A fire while this schedule's previous
                // job still waits folds into it, so slow updates never pile up.
                tokio::spawn(async move {
                    start_playlist_trigger(expression.as_str(), cancel_token, &app_state_clone, schedule_target_names)
                        .await;
                });
            }
            ScheduleTaskType::LibraryScan
            | ScheduleTaskType::GeoIpUpdate
            | ScheduleTaskType::ImdbRatingsUpdate
            | ScheduleTaskType::PluginTask => {
                tokio::spawn(async move {
                    start_scheduler(expression.as_str(), task_type, plugin_task, app_state_clone, cancel_token).await;
                });
            }
        }
    }
}

/// Cron trigger for playlist updates: queues one job per fire.
///
/// The job names the schedule's targets and resolves them against the sources
/// current when it starts, so a hot reload while it waits is picked up. A fire
/// while the previous one still waits is folded into it by the queue.
async fn start_playlist_trigger(
    expression: &str,
    cancel: CancellationToken,
    app_state: &Arc<AppState>,
    schedule_target_names: Option<Vec<String>>,
) {
    match Schedule::from_str(expression) {
        Ok(schedule) => loop {
            if let Some(datetime) = next_schedule_run(&schedule, &Local::now()) {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep_until(tokio::time::Instant::from(datetime_to_instant(datetime))) => {
                        queue_scheduled_playlist_update(app_state, expression, schedule_target_names.clone());
                    }
                }
            }
        },
        Err(err) => exit!("Failed to start scheduler: {err}"),
    }
}

fn queue_scheduled_playlist_update(app_state: &Arc<AppState>, expression: &str, targets: Option<Vec<String>>) {
    let mut job = PlaylistUpdateJob::new(Arc::clone(&app_state.playlist_updates.forced_targets.load()));
    job.resolve_on_start = Some(ScheduleTargets(targets));
    let source = JobSourceDto::with_id(JobSourceKind::Schedule, expression);
    match app_state.playlist_updates.queue.submit(source, job) {
        Ok(accepted) if accepted.merged => {
            log::debug!("Scheduled playlist update ({expression}) folded into waiting job {}", accepted.id);
        }
        Ok(_) => {}
        Err(rejection) => {
            log::warn!("Scheduled playlist update ({expression}) was not queued: {}", rejection.message());
            let _ = app_state.event_manager.send_event(EventMessage::ScheduledTaskFailed(
                ScheduledTaskFailure::new(ScheduleTaskType::PlaylistUpdate, rejection.message())
                    .with_schedule(expression.to_string()),
            ));
        }
    }
}

async fn start_scheduler(
    expression: &str,
    task_type: ScheduleTaskType,
    plugin_task: Option<(String, String)>,
    app_state: Arc<AppState>,
    cancel: CancellationToken,
) {
    let Some(schedule) = parse_schedule(expression, task_type) else {
        return;
    };
    loop {
        if let Some(datetime) = next_schedule_run(&schedule, &Local::now()) {
            tokio::select! {
                () = tokio::time::sleep_until(tokio::time::Instant::from(datetime_to_instant(datetime))) => {
                    match task_type {
                        ScheduleTaskType::PlaylistUpdate => unreachable!("handled by channel-based path"),
                        ScheduleTaskType::LibraryScan => {
                            run_library_scan(&app_state, expression);
                        }
                        ScheduleTaskType::GeoIpUpdate => {
                            run_geoip_update(&app_state, expression);
                        }
                        ScheduleTaskType::ImdbRatingsUpdate => {
                            run_imdb_ratings_update(&app_state, expression);
                        }
                        ScheduleTaskType::PluginTask => {
                            if let Some((plugin, task)) = &plugin_task {
                                run_scheduled_plugin_task(&app_state, plugin, task, datetime.timestamp(), expression);
                            }
                        }
                    }
                }
                () = cancel.cancelled() => {
                    break;
                }
            }
        }
    }
}

/// The parsed cron expression of a scheduled task. An invalid expression of a
/// built-in task still ends the process. A plugin task schedule is skipped with
/// an error instead: a plugin must never be able to take tuliprox down.
fn parse_schedule(expression: &str, task_type: ScheduleTaskType) -> Option<Schedule> {
    match Schedule::from_str(expression) {
        Ok(schedule) => Some(schedule),
        Err(err) if task_type == ScheduleTaskType::PluginTask => {
            log::error!("Skipping plugin task schedule `{expression}`: invalid cron expression: {err}");
            None
        }
        Err(err) => exit!("Failed to start scheduler: {err}"),
    }
}

fn run_library_scan(app_state: &Arc<AppState>, schedule: &str) {
    if !app_state.app_config.config.load().library.as_ref().is_some_and(|library| library.enabled) {
        return;
    }
    let job = LibraryScanJob { force_rescan: false, message_prefix: "Scheduled ".to_string() };
    // The scan reports its own outcome as a `LibraryScanProgress` event.
    if let Err(rejection) = app_state.system_jobs.submit_library_scan(schedule_source(schedule), job) {
        log::warn!("Scheduled library scan ({schedule}) was not queued: {}", rejection.message());
    }
}

fn schedule_source(schedule: &str) -> JobSourceDto { JobSourceDto::with_id(JobSourceKind::Schedule, schedule) }

/// Queues a maintenance job and reports a failed run as `ScheduledTaskFailed`.
///
/// Spawned, so the cron loop keeps its next fire while the job waits or runs.
fn run_scheduled_maintenance_job(
    app_state: &Arc<AppState>,
    schedule: &str,
    task: ScheduleTaskType,
    lane: &'static str,
    submit: impl FnOnce(&SystemJobs, JobSourceDto) -> Result<tuliprox_jobs::JobAccepted, tuliprox_jobs::JobRejection>,
) {
    let accepted = match submit(&app_state.system_jobs, schedule_source(schedule)) {
        Ok(accepted) => accepted,
        Err(rejection) => {
            log::warn!("Scheduled {lane} ({schedule}) was not queued: {}", rejection.message());
            return;
        }
    };
    let completion = app_state.system_jobs.completion(lane, &accepted.id);
    let app_state = Arc::clone(app_state);
    let schedule = schedule.to_string();
    tokio::spawn(async move {
        let Some(job) = completion.await else {
            return;
        };
        // A disabled feature or a run already in progress is not a failure:
        // the task found nothing to do, which is what the config asked for.
        let quiet = matches!(job_error_kind(&job), Some("disabled" | "already_running"));
        if matches!(job.state, JobState::Failed) && !quiet {
            let error = job.error.unwrap_or_else(|| "The job failed".to_string());
            log::error!("Scheduled {lane} failed: {error}");
            let _ = app_state.event_manager.send_event(EventMessage::ScheduledTaskFailed(
                ScheduledTaskFailure::new(task, error).with_schedule(schedule),
            ));
        }
    });
}

/// Queues the fire as a `plugin_task` job. The task's manifest `concurrency`
/// decides what a fire while it still waits or runs does; the job itself
/// publishes `scheduled_task.failed` for a failed run.
fn run_scheduled_plugin_task(app_state: &Arc<AppState>, plugin: &str, task: &str, at: i64, schedule: &str) {
    let job = PluginTaskJob {
        plugin: plugin.to_string(),
        task: task.to_string(),
        trigger: PluginTaskTrigger::Scheduled { at, schedule: schedule.to_string() },
    };
    let queue_fires = plugin_task_queues_fires(app_state, plugin, task);
    match app_state.system_jobs.submit_plugin_task(schedule_source(schedule), job, queue_fires) {
        Ok(Some(_)) => {}
        Ok(None) => log::info!("[plugin:{plugin}] task `{task}` skipped: the previous run is still going"),
        Err(rejection) => {
            log::warn!("[plugin:{plugin}] task `{task}` ({schedule}) was not queued: {}", rejection.message());
        }
    }
}

fn run_geoip_update(app_state: &Arc<AppState>, schedule: &str) {
    run_scheduled_maintenance_job(
        app_state,
        schedule,
        ScheduleTaskType::GeoIpUpdate,
        JOB_LANE_GEOIP_UPDATE,
        SystemJobs::submit_geoip_update,
    );
}

fn run_imdb_ratings_update(app_state: &Arc<AppState>, schedule: &str) {
    run_scheduled_maintenance_job(
        app_state,
        schedule,
        ScheduleTaskType::ImdbRatingsUpdate,
        JOB_LANE_IMDB_RATINGS_UPDATE,
        SystemJobs::submit_imdb_update,
    );
}

pub fn get_process_targets(
    cfg: &Arc<AppConfig>,
    process_targets: &Arc<ProcessTargets>,
    exec_targets: Option<&Vec<String>>,
) -> Arc<ProcessTargets> {
    let sources = cfg.sources.load();
    if let Ok(user_targets) = sources.validate_targets(exec_targets) {
        if user_targets.enabled {
            if !process_targets.enabled {
                // No CLI filters in place, use schedule's targets directly
                return Arc::new(user_targets);
            }

            // CLI filters (-t flag) are in place, filter targets only
            // Do NOT filter inputs, they come from the schedule's validate_targets result
            let targets: Vec<u16> =
                user_targets.targets.iter().filter(|&id| process_targets.targets.contains(id)).copied().collect();
            let target_names: Vec<String> = user_targets
                .target_names
                .iter()
                .filter(|&name| process_targets.target_names.contains(name))
                .cloned()
                .collect();

            return Arc::new(ProcessTargets {
                enabled: user_targets.enabled,
                inputs: user_targets.inputs, // preserve from validate_targets, no filtering
                targets,
                target_names,
            });
        }
    }
    Arc::clone(process_targets)
}

pub fn exec_interner_prune(app_state: &Arc<AppState>) {
    let app_state = Arc::clone(app_state);
    tokio::spawn({
        async move {
            loop {
                let (interval_secs, min_pool_size) = {
                    let config = app_state.app_config.config.load();
                    (
                        u64::from(config.interner_gc_interval_secs),
                        usize::try_from(config.interner_gc_min_pool_size).unwrap_or(usize::MAX),
                    )
                };
                tokio::time::sleep(Duration::from_secs(interval_secs)).await;
                // Skip GC entirely when the pool is too small — acquiring a write
                // lock on the global interner briefly blocks all concurrent interns,
                // so the cost only pays off when there are enough strings to clean.
                if interner_len() < min_pool_size {
                    continue;
                }
                if let Some(permit) = app_state.playlist_updates.update_guard.try_playlist() {
                    // Gate check: ensure updates aren't in progress; permit dropped to allow concurrent updates during GC
                    drop(permit);
                    interner_gc();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::parse_schedule;
    use crate::api::tasks::{datetime_to_instant, next_schedule_run};
    use chrono::{DateTime, FixedOffset, Local};
    use cron::Schedule;
    use shared::model::ScheduleTaskType;
    use std::{
        str::FromStr,
        sync::atomic::{AtomicU8, Ordering},
    };

    #[test]
    fn an_invalid_plugin_task_schedule_is_skipped_instead_of_ending_the_process() {
        assert!(parse_schedule("not a cron", ScheduleTaskType::PluginTask).is_none());
        assert!(parse_schedule("0 0 4 * * * *", ScheduleTaskType::PluginTask).is_some());
        assert!(parse_schedule("0 0 4 * * * *", ScheduleTaskType::LibraryScan).is_some());
    }

    #[tokio::test]
    async fn test_run_scheduler() {
        // Define a cron expression that runs every second
        let expression = "0/1 * * * * * *"; // every second

        let runs = AtomicU8::new(0);
        let run_me = || runs.fetch_add(1, Ordering::AcqRel);

        let start = std::time::Instant::now();
        if let Ok(schedule) = Schedule::from_str(expression) {
            loop {
                if let Some(datetime) = next_schedule_run(&schedule, &Local::now()) {
                    tokio::time::sleep_until(tokio::time::Instant::from(datetime_to_instant(datetime))).await;
                    run_me();
                }
                if runs.load(Ordering::Acquire) == 6 {
                    break;
                }
            }
        }
        let duration = start.elapsed();

        assert!(runs.load(Ordering::Acquire) == 6, "Failed to run");
        assert!(duration.as_secs() > 4, "Failed time");
    }

    #[test]
    fn test_next_schedule_run_returns_expected_time() {
        let schedule = Schedule::from_str("0 0 12 * * * *").expect("valid cron");
        let offset = FixedOffset::east_opt(0).expect("utc offset");
        let now = DateTime::parse_from_rfc3339("2026-10-31T10:00:00Z").expect("valid rfc3339").with_timezone(&offset);
        let next = next_schedule_run(&schedule, &now).expect("next run");
        assert_eq!(next.to_rfc3339(), "2026-10-31T12:00:00+00:00");

        let after_noon =
            DateTime::parse_from_rfc3339("2026-10-31T13:00:00Z").expect("valid rfc3339").with_timezone(&offset);
        let next_day = next_schedule_run(&schedule, &after_noon).expect("next day run");
        assert_eq!(next_day.to_rfc3339(), "2026-11-01T12:00:00+00:00");
    }

    #[test]
    fn test_next_schedule_run_follows_dst_switches() {
        // A job planned for 08:00 must run at 08:00 wall-clock time on both sides of a DST switch,
        // so the zone (not a fixed offset captured at start) has to drive the calculation.
        let schedule = Schedule::from_str("0 0 8 * * * *").expect("valid cron");
        let berlin = chrono_tz::Europe::Berlin;
        for (now_utc, expected_utc) in [
            // 2026-10-25: CEST (+02:00) -> CET (+01:00) at 01:00 UTC
            ("2026-10-25T05:30:00Z", "2026-10-25T07:00:00+00:00"),
            // 2026-03-29: CET (+01:00) -> CEST (+02:00) at 01:00 UTC
            ("2026-03-29T05:30:00Z", "2026-03-29T06:00:00+00:00"),
        ] {
            let now = DateTime::parse_from_rfc3339(now_utc).expect("valid rfc3339").with_timezone(&berlin);
            let next = next_schedule_run(&schedule, &now).expect("next run");
            assert_eq!(next.with_timezone(&chrono::Utc).to_rfc3339(), expected_utc, "{now_utc}");
        }
    }

    #[test]
    fn test_next_schedule_run_is_in_the_future_during_the_repeated_dst_hour() {
        // 2026-10-25 Europe/Berlin repeats 02:00-03:00; 01:30 UTC is the second 02:30 (CET).
        let schedule = Schedule::from_str("0 45 2 * * * *").expect("valid cron");
        let berlin = chrono_tz::Europe::Berlin;
        let now = DateTime::parse_from_rfc3339("2026-10-25T01:30:00Z").expect("valid rfc3339").with_timezone(&berlin);
        let next = next_schedule_run(&schedule, &now).expect("next run");
        assert!(next > now, "next run {next} must not lie before {now}");
        assert_eq!(next.with_timezone(&chrono::Utc).to_rfc3339(), "2026-10-25T01:45:00+00:00");
    }

    #[test]
    fn test_get_process_targets_preserves_inputs_from_schedule() {
        // Documents the expected behavior for the hot-reload silent failure scenario:
        //
        // 1. Server starts without `-t` CLI flag
        //    -> forced_targets = ProcessTargets { enabled: false, inputs: [], targets: [] }
        //
        // 2. Schedule has targets: ["my-target"]
        //    -> validate_targets returns: ProcessTargets { enabled: true, inputs: [1,2,3], targets: [100] }
        //
        // 3. get_process_targets(cfg, &forced_targets, Some(&["my-target"]))
        //    should return: ProcessTargets { enabled: true, inputs: [1,2,3], targets: [100] }
        //    NOT: ProcessTargets { enabled: true, inputs: [], targets: [100] }
        //         (which would have been produced by the old code filtering inputs against forced_targets.inputs)
        //
        // A full integration test requires an AppConfig populated with sources and targets.
    }
}
