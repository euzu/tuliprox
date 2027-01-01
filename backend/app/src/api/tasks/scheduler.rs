use crate::{
    api::{
        model::{
            job_error_kind, AppState, LibraryScanJob, PlaylistUpdateJob, PluginTaskJob, PluginTaskTrigger,
            ScheduleTargets, SystemJobs,
        },
        tasks::plugin_task_queues_fires,
    },
    model::ScheduleConfig,
    processing::processor::EpgRefresh,
    utils::exit,
};
use chrono::{DateTime, Local, TimeZone};
use cron::Schedule;
use shared::{
    model::{
        EventMessage, JobSourceDto, JobSourceKind, JobState, ScheduleTaskType, ScheduledTaskFailure,
        JOB_LANE_ALIAS_ACCOUNT_CHECK, JOB_LANE_GEOIP_UPDATE, JOB_LANE_IMDB_RATINGS_UPDATE,
    },
    utils::{interner_gc, interner_len},
};
use std::{
    collections::HashSet,
    str::FromStr,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, Instant, SystemTime},
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::memory::release_free_heap;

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
            ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate | ScheduleTaskType::AliasAccountCheck => {
                true
            }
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
            ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate => {
                let epg_refresh = (task_type == ScheduleTaskType::EpgUpdate)
                    .then(|| EpgRefresh { sources: schedule.epg_sources.clone().filter(|names| !names.is_empty()) });
                let replace_target_contents =
                    task_type == ScheduleTaskType::PlaylistUpdate && schedule.replace_target_contents;
                // Each fire queues one job. A fire while this schedule's previous
                // job still waits folds into it, so slow updates never pile up.
                tokio::spawn(async move {
                    start_playlist_trigger(
                        expression.as_str(),
                        cancel_token,
                        &app_state_clone,
                        schedule_target_names,
                        epg_refresh,
                        replace_target_contents,
                    )
                    .await;
                });
            }
            ScheduleTaskType::LibraryScan
            | ScheduleTaskType::GeoIpUpdate
            | ScheduleTaskType::ImdbRatingsUpdate
            | ScheduleTaskType::PluginTask
            | ScheduleTaskType::AliasAccountCheck => {
                tokio::spawn(async move {
                    start_scheduler(expression.as_str(), task_type, plugin_task, app_state_clone, cancel_token).await;
                });
            }
        }
    }
}

/// Cron trigger for playlist and EPG updates: queues one job per fire.
///
/// The job names the schedule's targets and resolves them against the sources
/// current when it starts, so a hot reload while it waits is picked up. A fire
/// while the previous one still waits is folded into it by the queue.
async fn start_playlist_trigger(
    expression: &str,
    cancel: CancellationToken,
    app_state: &Arc<AppState>,
    schedule_target_names: Option<Vec<String>>,
    epg_refresh: Option<EpgRefresh>,
    replace_target_contents: bool,
) {
    match Schedule::from_str(expression) {
        Ok(schedule) => loop {
            if let Some(datetime) = next_schedule_run(&schedule, &Local::now()) {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep_until(tokio::time::Instant::from(datetime_to_instant(datetime))) => {
                        queue_scheduled_playlist_update(
                            app_state,
                            expression,
                            schedule_target_names.clone(),
                            epg_refresh.clone(),
                            replace_target_contents,
                        );
                    }
                }
            }
        },
        Err(err) => exit!("Failed to start scheduler: {err}"),
    }
}

fn queue_scheduled_playlist_update(
    app_state: &Arc<AppState>,
    expression: &str,
    targets: Option<Vec<String>>,
    epg_refresh: Option<EpgRefresh>,
    replace_target_contents: bool,
) {
    let task_type = if epg_refresh.is_some() { ScheduleTaskType::EpgUpdate } else { ScheduleTaskType::PlaylistUpdate };
    let mut job = PlaylistUpdateJob::new(Arc::clone(&app_state.playlist_updates.forced_targets.load()));
    job.resolve_on_start = Some(ScheduleTargets(targets));
    job.epg_refresh = epg_refresh;
    job.replace_target_contents = replace_target_contents;
    let source = JobSourceDto::with_id(JobSourceKind::Schedule, expression);
    match app_state.playlist_updates.queue.submit(source, job) {
        Ok(accepted) if accepted.merged => {
            log::debug!("Scheduled playlist update ({expression}) folded into waiting job {}", accepted.id);
        }
        Ok(_) => {}
        Err(rejection) => {
            log::warn!("Scheduled playlist update ({expression}) was not queued: {}", rejection.message());
            let _ = app_state.event_manager.send_event(EventMessage::ScheduledTaskFailed(
                ScheduledTaskFailure::new(task_type, rejection.message()).with_schedule(expression.to_string()),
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
                        ScheduleTaskType::PlaylistUpdate | ScheduleTaskType::EpgUpdate => unreachable!("handled by channel-based path"),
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
                        ScheduleTaskType::AliasAccountCheck => {
                            run_alias_account_check(&app_state, expression);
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

/// Jobs (by lane and id) a scheduled monitor already watches. A fire that folds into a
/// waiting job queued by somebody else - a plugin run, a job restored after a restart -
/// still needs a monitor, but a job must never get two: its failure is one message.
static SCHEDULED_JOB_MONITORS: LazyLock<Mutex<HashSet<(String, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

fn claim_scheduled_monitor(lane: &str, job_id: &str) -> bool {
    SCHEDULED_JOB_MONITORS.lock().unwrap_or_else(PoisonError::into_inner).insert((lane.to_string(), job_id.to_string()))
}

fn release_scheduled_monitor(lane: &str, job_id: &str) {
    SCHEDULED_JOB_MONITORS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&(lane.to_string(), job_id.to_string()));
}

/// Queues a maintenance job and reports a failed run as `ScheduledTaskFailed`.
///
/// Spawned, so the cron loop keeps its next fire while the job waits or runs.
fn run_scheduled_maintenance_job(
    app_state: &Arc<AppState>,
    schedule: &str,
    task: ScheduleTaskType,
    lane: &'static str,
    submit: impl FnOnce(
        &SystemJobs,
        JobSourceDto,
    ) -> Result<
        (tuliprox_jobs::JobAccepted, crate::api::model::JobCompletion),
        tuliprox_jobs::JobRejection,
    >,
) {
    let (accepted, completion) = match submit(&app_state.system_jobs, schedule_source(schedule)) {
        Ok(submitted) => submitted,
        Err(rejection) => {
            log::warn!("Scheduled {lane} ({schedule}) was not queued: {}", rejection.message());
            return;
        }
    };
    // One monitor per job, merged or not: the first fire to reach this job watches it,
    // later fires that fold into it drop their completion receiver.
    if !claim_scheduled_monitor(lane, &accepted.id) {
        return;
    }
    let app_state = Arc::clone(app_state);
    let schedule = schedule.to_string();
    let job_id = accepted.id;
    tokio::spawn(async move {
        let finished = completion.await;
        release_scheduled_monitor(lane, &job_id);
        let Some(job) = finished else {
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
    match app_state.system_jobs.submit_plugin_task(schedule_source(schedule), job, queue_fires, false) {
        Ok(tuliprox_jobs::JobSubmitOutcome::Accepted(_)) => {}
        Ok(tuliprox_jobs::JobSubmitOutcome::CoveredBy { .. }) => {
            log::info!("[plugin:{plugin}] task `{task}` skipped: the previous run is still going");
        }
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
        SystemJobs::schedule_geoip_update,
    );
}

fn run_imdb_ratings_update(app_state: &Arc<AppState>, schedule: &str) {
    run_scheduled_maintenance_job(
        app_state,
        schedule,
        ScheduleTaskType::ImdbRatingsUpdate,
        JOB_LANE_IMDB_RATINGS_UPDATE,
        SystemJobs::schedule_imdb_update,
    );
}

fn run_alias_account_check(app_state: &Arc<AppState>, schedule: &str) {
    run_scheduled_maintenance_job(
        app_state,
        schedule,
        ScheduleTaskType::AliasAccountCheck,
        JOB_LANE_ALIAS_ACCOUNT_CHECK,
        SystemJobs::schedule_alias_account_check,
    );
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
                    release_free_heap();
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

    #[tokio::test]
    async fn a_scheduled_run_merged_into_a_waiting_job_still_reports_its_failure_once() {
        use super::run_scheduled_maintenance_job;
        use crate::{api::model::create_test_app_state_with_system_jobs, model::Config};
        use shared::model::{EventMessage, JobState, ScheduleTaskType, JOB_LANE_GEOIP_UPDATE};
        use std::time::Duration;
        use tuliprox_jobs::JobAccepted;

        let dir = tempfile::tempdir().expect("temp dir");
        let config = Config { storage_dir: dir.path().to_string_lossy().into_owned(), ..Config::default() };
        let app_state = create_test_app_state_with_system_jobs(config).await;
        let mut events = app_state.event_manager.get_event_channel();
        while events.try_recv().is_ok() {}

        let mut finished = crate::api::model::sample_job_changed_event_job();
        finished.lane = JOB_LANE_GEOIP_UPDATE.to_string();
        finished.state = JobState::Failed;
        finished.error = Some("boom".to_string());

        // Two scheduled fires fold into the same waiting job; neither queued it (a plugin
        // run or a restored job sits there), so no earlier fire monitors it either.
        let mut senders = Vec::new();
        for _ in 0..2 {
            let (sender, receiver) = tokio::sync::oneshot::channel::<shared::model::JobDto>();
            senders.push(sender);
            run_scheduled_maintenance_job(
                &app_state,
                "0 * * * *",
                ScheduleTaskType::GeoIpUpdate,
                JOB_LANE_GEOIP_UPDATE,
                move |_, _| {
                    Ok((
                        JobAccepted { id: "merged-waiting-job".to_string(), position: 1, merged: true },
                        Box::pin(async move { receiver.await.ok() }),
                    ))
                },
            );
        }
        for sender in senders {
            let _ = sender.send(finished.clone());
        }

        let mut failures = 0;
        for _ in 0..500 {
            while let Ok(event) = events.try_recv() {
                if matches!(event, EventMessage::ScheduledTaskFailed(_)) {
                    failures += 1;
                }
            }
            if failures > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        while let Ok(event) = events.try_recv() {
            if matches!(event, EventMessage::ScheduledTaskFailed(_)) {
                failures += 1;
            }
        }
        assert_eq!(failures, 1, "one monitor per job reports the merged job's failure exactly once");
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

    #[tokio::test]
    async fn scheduled_playlist_update_passes_replace_target_contents_and_keeps_normal_input_policy() {
        use super::queue_scheduled_playlist_update;
        use crate::model::Config;
        use tokio::sync::mpsc;

        let (sender, mut receiver) = mpsc::channel(4);
        let app_state = crate::api::model::create_test_app_state_with_manual_update_sender(Config::default(), sender);

        queue_scheduled_playlist_update(&app_state, "0 0 8 * * * *", Some(vec!["alpha".to_string()]), None, true);
        let replacing = receiver.try_recv().expect("replacing job queued");
        assert!(replacing.replace_target_contents);
        assert_eq!(replacing.input_action, None);
        assert_eq!(replacing.resolve_on_start, Some(super::ScheduleTargets(Some(vec!["alpha".to_string()]))));

        queue_scheduled_playlist_update(&app_state, "0 0 9 * * * *", None, None, false);
        let ordinary = receiver.try_recv().expect("ordinary job queued");
        assert!(!ordinary.replace_target_contents);
        assert_eq!(ordinary.input_action, None);
        assert_eq!(ordinary.resolve_on_start, Some(super::ScheduleTargets(None)));
    }
}
