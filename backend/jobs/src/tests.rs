use crate::{
    state::LaneState, FileJobStore, JobActionError, JobContext, JobEventSink, JobExecutor, JobLane, JobOutcome,
    JobRequest, JobResources, JobStore, LaneHandle, LaneSettings, NoJobStore, PersistedJob,
};
use shared::model::{JobChange, JobEventDto, JobPriority, JobRejectReason, JobSourceDto, JobSourceKind, JobState};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};

fn settings() -> LaneSettings { LaneSettings { queue_size: 4, history_size: 3, ..LaneSettings::default() } }

fn api() -> JobSourceDto { JobSourceDto::new(JobSourceKind::Api) }

fn request(summary: &str, keys: &[&str]) -> JobRequest<u32> {
    JobRequest::new(0, api(), summary).with_id(summary).with_resources(JobResources::keys(keys.iter().copied()))
}

fn state(settings: LaneSettings) -> LaneState<u32> { LaneState::new("test", settings) }

fn submit(state: &mut LaneState<u32>, request: JobRequest<u32>) -> crate::JobAccepted {
    let (accepted, _effects) = state.submit(request, Instant::now(), 0).expect("accepted");
    accepted
}

fn started(state: &mut LaneState<u32>) -> Vec<String> {
    let (starts, _) = state.take_startable(Instant::now(), 0, &mut |_| None);
    starts.into_iter().map(|start| start.id).collect()
}

#[tokio::test]
async fn a_full_queue_refuses_with_a_retry_hint() {
    let mut lane = state(settings());
    for index in 0..4 {
        assert!(lane.submit(request(&format!("job-{index}"), &[]), Instant::now(), 0).is_ok());
    }
    let rejection = lane.submit(request("one-too-many", &[]), Instant::now(), 0).unwrap_err();
    assert_eq!(rejection.reason, JobRejectReason::QueueFull);
    assert_eq!((rejection.queued, rejection.queue_size), (4, 4));
    assert!(rejection.retry_after.is_some());
    assert_eq!(lane.metrics().rejected_full, 1);
}

#[tokio::test]
async fn an_identical_waiting_request_is_merged_not_queued_twice() {
    let mut lane = state(settings());
    let first = lane.submit(request("a", &[]).with_dedupe_key("same"), Instant::now(), 0).unwrap().0;
    let second = lane.submit(request("b", &[]).with_dedupe_key("same"), Instant::now(), 0).unwrap().0;
    assert!(second.merged);
    assert_eq!(second.id, first.id);
    let snapshot = lane.snapshot();
    assert_eq!(snapshot.queued.len(), 1);
    assert_eq!(snapshot.queued[0].merged_requests, 1);
    assert_eq!(snapshot.metrics.merged, 1);
}

#[tokio::test]
async fn a_request_that_reuses_running_work_joins_the_running_job() {
    let mut lane = state(settings());
    let first = submit(&mut lane, request("download", &[]).with_dedupe_key("dl").reusing_running());
    assert_eq!(started(&mut lane), ["download"]);

    let joined =
        lane.submit(request("again", &[]).with_dedupe_key("dl").reusing_running(), Instant::now(), 0).unwrap().0;
    assert!(joined.merged);
    assert_eq!(joined.id, first.id);
    let snapshot = lane.snapshot();
    assert!(snapshot.queued.is_empty(), "nothing waits: the running job answers the request");
    assert_eq!(snapshot.running[0].merged_requests, 1);
    assert_eq!(snapshot.metrics.merged, 1);
}

#[tokio::test]
async fn a_request_without_the_reuse_flag_queues_behind_a_running_job_with_its_key() {
    let mut lane = state(settings());
    submit(&mut lane, request("scan", &[]).with_dedupe_key("scan"));
    assert_eq!(started(&mut lane), ["scan"]);

    let queued = lane.submit(request("scan-2", &[]).with_dedupe_key("scan"), Instant::now(), 0).unwrap().0;
    assert!(!queued.merged);
    assert_eq!(lane.snapshot().queued.len(), 1);
}

#[tokio::test]
async fn a_waiting_job_is_preferred_over_a_running_one_when_reusing() {
    let mut lane = state(settings());
    submit(&mut lane, request("running", &[]).with_dedupe_key("dl"));
    assert_eq!(started(&mut lane), ["running"]);
    let waiting = submit(&mut lane, request("waiting", &[]).with_dedupe_key("dl"));

    let joined = submit(&mut lane, request("third", &[]).with_dedupe_key("dl").reusing_running());
    assert_eq!(joined.id, waiting.id);
}

#[tokio::test]
async fn a_request_that_skips_when_active_queues_nothing_while_a_job_holds_its_resource() {
    let mut lane = state(settings());
    let queue = |lane: &mut LaneState<u32>, summary: &str, keys: &[&str]| {
        lane.submit_unless_active(request(summary, keys), Instant::now(), 0).unwrap().map(|(accepted, _)| accepted)
    };
    // Nothing holds the resource yet: it queues.
    assert!(queue(&mut lane, "first", &["task:a"]).is_some());
    // Waiting, then running: both skip.
    assert!(queue(&mut lane, "while-waiting", &["task:a"]).is_none());
    assert_eq!(started(&mut lane), ["first"]);
    assert!(queue(&mut lane, "while-running", &["task:a"]).is_none());
    // Another resource is not held.
    assert!(queue(&mut lane, "other", &["task:b"]).is_some());
    assert_eq!(lane.snapshot().queued.len(), 1);
}

#[tokio::test]
async fn a_merge_raises_the_waiting_job_to_the_request_priority() {
    let mut lane = state(settings());
    submit(&mut lane, request("normal", &[]).with_priority(JobPriority::Normal));
    submit(&mut lane, request("bg", &[]).with_priority(JobPriority::Low).with_dedupe_key("k"));
    submit(&mut lane, request("ui", &[]).with_priority(JobPriority::High).with_dedupe_key("k"));
    let queued: Vec<_> = lane.snapshot().queued.into_iter().map(|job| (job.id, job.priority)).collect();
    assert_eq!(queued, vec![("bg".to_string(), JobPriority::High), ("normal".to_string(), JobPriority::Normal)]);
}

#[tokio::test]
async fn higher_priority_starts_first_and_equal_priority_keeps_arrival_order() {
    let mut lane = state(settings());
    submit(&mut lane, request("low", &[]).with_priority(JobPriority::Low));
    // `request` is an API request, which defaults to high; these two must be normal.
    submit(&mut lane, request("normal-1", &[]).with_priority(JobPriority::Normal));
    submit(&mut lane, request("normal-2", &[]).with_priority(JobPriority::Normal));
    submit(&mut lane, request("high", &[]).with_priority(JobPriority::High));
    let order: Vec<_> = lane.snapshot().queued.into_iter().map(|job| job.id).collect();
    assert_eq!(order, ["high", "normal-1", "normal-2", "low"]);
}

#[tokio::test]
async fn sources_default_to_their_own_priority() {
    let mut lane = state(settings());
    let schedule = JobRequest::new(0, JobSourceDto::new(JobSourceKind::Schedule), "cron").with_id("cron");
    submit(&mut lane, schedule);
    submit(&mut lane, request("ui", &[]));
    let order: Vec<_> = lane.snapshot().queued.into_iter().map(|job| job.id).collect();
    assert_eq!(order, ["ui", "cron"]);
}

#[tokio::test]
async fn promote_moves_a_job_ahead_of_everything() {
    let mut lane = state(settings());
    submit(&mut lane, request("high", &[]).with_priority(JobPriority::High));
    submit(&mut lane, request("low", &[]).with_priority(JobPriority::Low));
    let (promoted, _) = lane.promote("low").unwrap();
    assert_eq!(promoted.position, Some(1));
    let order: Vec<_> = lane.snapshot().queued.into_iter().map(|job| job.id).collect();
    assert_eq!(order, ["low", "high"]);
}

#[tokio::test]
async fn a_source_limit_counts_waiting_jobs_of_that_source_only() {
    let mut lane = state(LaneSettings { per_source_limit: Some(1), ..settings() });
    let plugin = |id: &str| JobRequest::new(0, JobSourceDto::with_id(JobSourceKind::Plugin, "p1"), id).with_id(id);
    submit(&mut lane, plugin("p1-a"));
    let refused = lane.submit(plugin("p1-b"), Instant::now(), 0).unwrap_err();
    assert_eq!(refused.reason, JobRejectReason::SourceLimit);
    assert!(lane.submit(request("ui", &[]), Instant::now(), 0).is_ok(), "other sources keep their room");
}

#[tokio::test]
async fn plugins_have_their_own_waiting_limit_and_the_lower_limit_wins() {
    let plugin = |id: &str| JobRequest::new(0, JobSourceDto::with_id(JobSourceKind::Plugin, "p1"), id).with_id(id);
    let mut lane = state(LaneSettings { per_plugin_limit: Some(2), ..settings() });
    submit(&mut lane, plugin("a"));
    submit(&mut lane, plugin("b"));
    assert_eq!(lane.submit(plugin("c"), Instant::now(), 0).unwrap_err().reason, JobRejectReason::SourceLimit);
    submit(&mut lane, request("ui", &[]));
    submit(&mut lane, request("ui-2", &[]));

    let mut strict = state(LaneSettings { per_plugin_limit: Some(3), per_source_limit: Some(1), ..settings() });
    submit(&mut strict, plugin("a"));
    assert_eq!(strict.submit(plugin("b"), Instant::now(), 0).unwrap_err().reason, JobRejectReason::SourceLimit);

    let mut open = state(LaneSettings { per_plugin_limit: None, ..settings() });
    for id in ["a", "b", "c", "d"] {
        submit(&mut open, plugin(id));
    }
}

#[tokio::test]
async fn refreshed_resources_apply_to_waiting_jobs_and_can_unblock_them() {
    let mut lane = state(LaneSettings { max_parallel: 2, ..settings() });
    submit(&mut lane, request("running", &["target:1"]));
    assert_eq!(started(&mut lane), ["running"]);
    // `moved` was queued while target:1 was its target; after a reload it updates target:2.
    submit(
        &mut lane,
        JobRequest::new(2, api(), "moved").with_id("moved").with_resources(JobResources::keys(["target:1"])),
    );
    assert_eq!(started(&mut lane).len(), 0);
    let effects = lane.refresh_resources(|payload| Some(JobResources::keys([format!("target:{payload}")])));
    assert!(effects.wake);
    assert_eq!(lane.snapshot().queued[0].resources, ["target:2"]);
    assert_eq!(started(&mut lane), ["moved"]);
    assert_eq!(lane.snapshot().running[0].resources, ["target:1"], "running jobs keep what they hold");
}

#[tokio::test]
async fn parallel_slots_run_disjoint_jobs_together() {
    let mut lane = state(LaneSettings { max_parallel: 2, ..settings() });
    submit(&mut lane, request("a", &["target:1"]));
    submit(&mut lane, request("b", &["target:2"]));
    submit(&mut lane, request("c", &["target:3"]));
    assert_eq!(started(&mut lane), ["a", "b"]);
    assert_eq!(lane.metrics().running, 2);
}

#[tokio::test]
async fn jobs_sharing_a_resource_never_run_together() {
    let mut lane = state(LaneSettings { max_parallel: 4, ..settings() });
    submit(&mut lane, request("a", &["input:x", "target:1"]));
    submit(&mut lane, request("b", &["input:x", "target:2"]));
    submit(&mut lane, request("c", &["input:y", "target:3"]));
    assert_eq!(started(&mut lane), ["a", "c"]);
    let _ = lane.finish("a", JobOutcome::succeeded(), Instant::now(), 1);
    assert_eq!(started(&mut lane), ["b"]);
}

#[tokio::test]
async fn a_blocked_job_is_not_overtaken_by_a_later_job_needing_the_same_resource() {
    let mut lane = state(LaneSettings { max_parallel: 4, ..settings() });
    submit(&mut lane, request("running", &["target:1"]));
    assert_eq!(started(&mut lane), ["running"]);
    // `wide` waits on target:1; `late` only needs target:2, which `wide` also needs.
    submit(&mut lane, request("wide", &["target:1", "target:2"]));
    submit(&mut lane, request("late", &["target:2"]));
    submit(&mut lane, request("free", &["target:9"]));
    assert_eq!(started(&mut lane), ["free"], "unrelated work still runs");
    let _ = lane.finish("running", JobOutcome::succeeded(), Instant::now(), 1);
    assert_eq!(started(&mut lane), ["wide"]);
}

#[tokio::test]
async fn an_exclusive_job_waits_for_the_lane_to_drain_and_then_runs_alone() {
    let mut lane = state(LaneSettings { max_parallel: 4, ..settings() });
    submit(&mut lane, request("a", &["target:1"]));
    assert_eq!(started(&mut lane), ["a"]);
    submit(&mut lane, JobRequest::new(0, api(), "all").with_id("all").with_resources(JobResources::Exclusive));
    submit(&mut lane, request("b", &["target:2"]));
    assert_eq!(started(&mut lane).len(), 0);
    let _ = lane.finish("a", JobOutcome::succeeded(), Instant::now(), 1);
    assert_eq!(started(&mut lane), ["all"]);
    assert_eq!(started(&mut lane).len(), 0, "nothing runs beside an exclusive job");
}

#[tokio::test]
async fn cancelling_a_waiting_job_removes_it_and_a_running_job_is_asked_to_stop() {
    let mut lane = state(settings());
    submit(&mut lane, request("run", &[]));
    submit(&mut lane, request("wait", &[]));
    let (starts, _) = lane.take_startable(Instant::now(), 0, &mut |_| None);
    let token = starts[0].cancel.clone();

    let (waiting, _) = lane.cancel("wait", 5).unwrap();
    assert_eq!(waiting.state, JobState::Cancelled);
    assert_eq!(lane.snapshot().queued.len(), 0);

    let (running, effects) = lane.cancel("run", 5).unwrap();
    assert!(running.cancel_requested);
    assert!(token.is_cancelled());
    assert_eq!(effects.events[0].change, JobChange::CancelRequested);

    let _ = lane.finish("run", JobOutcome::cancelled(), Instant::now(), 6);
    assert!(matches!(lane.cancel("run", 7), Err(JobActionError::AlreadyFinished(_))));
    assert!(matches!(lane.cancel("nope", 7), Err(JobActionError::NotFound)));
    assert_eq!(lane.metrics().cancelled, 2);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_waits_past_its_expiry_is_dropped() {
    let mut lane = state(LaneSettings { pending_ttl: Some(Duration::from_secs(10)), ..settings() });
    let start = Instant::now();
    let _accepted = lane.submit(request("stale", &[]), start, 0).unwrap();
    assert_eq!(lane.next_expiry(), Some(start + Duration::from_secs(10)));
    assert_eq!(lane.expire(start + Duration::from_secs(9), 9_000).events.len(), 0);
    let effects = lane.expire(start + Duration::from_secs(10), 10_000);
    assert_eq!(effects.events[0].job.state, JobState::Expired);
    assert_eq!(lane.metrics().expired, 1);
    assert_eq!(lane.snapshot().history[0].id, "stale");
}

#[tokio::test]
async fn history_keeps_the_newest_jobs_up_to_its_size() {
    let mut lane = state(settings());
    for index in 0..4 {
        let id = format!("job-{index}");
        submit(&mut lane, request(&id, &[]));
        started(&mut lane);
        let _ = lane.finish(&id, JobOutcome::succeeded(), Instant::now(), index);
    }
    let history: Vec<_> = lane.snapshot().history.into_iter().map(|job| job.id).collect();
    assert_eq!(history, ["job-3", "job-2", "job-1"]);
    let _ = lane.reconfigure(LaneSettings { history_size: 1, ..settings() });
    assert_eq!(lane.snapshot().history.len(), 1);
}

#[tokio::test]
async fn metrics_count_outcomes_and_remember_the_last_success_per_resource() {
    let mut lane = state(settings());
    for (id, outcome) in
        [("ok", JobOutcome::succeeded()), ("half", JobOutcome::partial(None)), ("bad", JobOutcome::failed("boom"))]
    {
        submit(&mut lane, request(id, &["target:1"]));
        started(&mut lane);
        let _ = lane.finish(id, outcome, Instant::now(), 42);
    }
    let metrics = lane.metrics();
    assert_eq!((metrics.succeeded, metrics.partial, metrics.failed, metrics.started), (1, 1, 1, 3));
    assert_eq!(metrics.success_rate, Some(0.5));
    assert_eq!(metrics.run.samples, 3);
    assert_eq!(metrics.last_success.len(), 1);
    assert_eq!(metrics.last_success[0].resource, "target:1");
    assert_eq!(lane.snapshot().history[0].error.as_deref(), Some("boom"));
}

#[tokio::test]
async fn persisted_jobs_round_trip_and_restore_past_the_queue_size() {
    let mut lane = state(LaneSettings { persist_pending: true, queue_size: 1, ..settings() });
    let _accepted = lane.submit(request("kept", &["target:1"]).with_dedupe_key("k"), Instant::now(), 7).unwrap();
    let persisted = lane.persisted(|payload| Some(serde_json::json!(payload)));
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].resources, ["target:1"]);

    let mut restored = state(LaneSettings { persist_pending: true, queue_size: 1, ..settings() });
    submit(&mut restored, request("new", &[]));
    let count = restored.restore(persisted, |value| serde_json::from_value(value).ok(), Instant::now(), 0);
    assert_eq!(count, 1);
    assert_eq!(restored.snapshot().queued.len(), 2);
    assert_eq!(restored.metrics().restored, 1);
}

#[test]
fn the_file_store_replaces_and_clears_a_lane() {
    let dir = tempfile::tempdir().unwrap();
    let store = FileJobStore::new(dir.path().join("jobs"));
    let job = PersistedJob {
        id: "a".into(),
        source: api(),
        priority: JobPriority::High,
        summary: "a".into(),
        exclusive: false,
        resources: vec!["target:1".into()],
        dedupe_key: None,
        queued_at: 1,
        merged_requests: 0,
        cancellable_while_running: true,
        requested_by: Vec::new(),
        payload: serde_json::json!({"x": 1}),
    };
    store.save("lane", std::slice::from_ref(&job)).unwrap();
    assert_eq!(store.load("lane").unwrap(), vec![job]);
    store.save("lane", &[]).unwrap();
    assert_eq!(store.load("lane").unwrap().len(), 0);
}

// ---------------------------------------------------------------------------
// The running lane
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Events(Mutex<Vec<JobEventDto>>);

impl JobEventSink for Events {
    fn job_changed(&self, event: JobEventDto) { self.0.lock().unwrap().push(event); }
}

/// Holds every job until the test releases a permit, and stops on cancellation.
struct Gate(Arc<Semaphore>);

impl JobExecutor for Gate {
    type Payload = u32;

    async fn run(&self, payload: u32, ctx: JobContext) -> JobOutcome {
        ctx.report_progress(format!("payload {payload}"));
        tokio::select! {
            permit = self.0.acquire() => {
                permit.expect("open semaphore").forget();
                JobOutcome::succeeded()
            }
            () = ctx.cancelled() => JobOutcome::cancelled(),
        }
    }
}

async fn lane(settings: LaneSettings) -> (JobLane<Gate>, Arc<Semaphore>, Arc<Events>) {
    let gate = Arc::new(Semaphore::new(0));
    let events = Arc::new(Events::default());
    let lane = JobLane::start("test", Gate(Arc::clone(&gate)), settings, events.clone(), Arc::new(NoJobStore)).await;
    (lane, gate, events)
}

async fn until(what: &str, check: impl Fn() -> bool) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn the_lane_runs_jobs_up_to_its_parallel_limit_and_reports_each_change() {
    let (lane, gate, events) = lane(LaneSettings { max_parallel: 2, ..settings() }).await;
    for id in ["a", "b", "c"] {
        lane.submit(request(id, &[id])).unwrap();
    }
    until("two running", || lane.metrics().running == 2).await;
    assert_eq!(lane.metrics().queued, 1);
    gate.add_permits(3);
    until("all done", || lane.metrics().succeeded == 3).await;
    let changes: Vec<_> = events.0.lock().unwrap().iter().filter(|e| e.job.id == "a").map(|e| e.change).collect();
    assert_eq!(changes.first(), Some(&JobChange::Queued));
    assert!(changes.contains(&JobChange::Started));
    assert!(changes.contains(&JobChange::Progress));
    assert_eq!(changes.last(), Some(&JobChange::Finished));
    lane.shutdown();
}

#[tokio::test]
async fn raising_the_parallel_limit_starts_waiting_jobs_at_once() {
    let (lane, gate, _) = lane(settings()).await;
    lane.submit(request("a", &["a"])).unwrap();
    lane.submit(request("b", &["b"])).unwrap();
    until("one running", || lane.metrics().running == 1).await;
    lane.reconfigure(LaneSettings { max_parallel: 2, ..settings() });
    until("two running", || lane.metrics().running == 2).await;
    gate.add_permits(2);
    lane.shutdown();
}

#[tokio::test]
async fn cancelling_a_running_job_reaches_its_executor() {
    let (lane, _gate, _) = lane(settings()).await;
    lane.submit(request("a", &[])).unwrap();
    until("running", || lane.metrics().running == 1).await;
    assert!(lane.cancel("a").unwrap().cancel_requested);
    until("cancelled", || lane.metrics().cancelled == 1).await;
    assert_eq!(lane.job("a").unwrap().state, JobState::Cancelled);
    lane.shutdown();
}

struct Panics;

impl JobExecutor for Panics {
    type Payload = u32;

    async fn run(&self, _payload: u32, _ctx: JobContext) -> JobOutcome {
        tokio::task::yield_now().await;
        panic!("executor bug")
    }
}

#[tokio::test]
async fn a_panicking_executor_fails_the_job_and_frees_its_slot() {
    let lane = JobLane::start("test", Panics, settings(), Arc::new(Events::default()), Arc::new(NoJobStore)).await;
    lane.submit(request("a", &[])).unwrap();
    lane.submit(request("b", &[])).unwrap();
    until("both failed", || lane.metrics().failed == 2).await;
    lane.shutdown();
}

#[tokio::test]
async fn waiting_for_a_job_resolves_when_it_finishes_and_at_once_when_it_already_has() {
    let (lane, gate, _) = lane(settings()).await;
    lane.submit(request("a", &[])).unwrap();
    let pending = lane.wait_for("a");
    gate.add_permits(1);
    let finished = pending.await.expect("the job finished");
    assert_eq!(finished.state, JobState::Succeeded);
    let again = lane.wait_for("a").await.expect("a finished job resolves at once");
    assert_eq!(again.id, "a");
    assert_eq!(lane.wait_for("unknown").await, None);
    lane.shutdown();
}

#[tokio::test]
async fn a_job_marked_not_cancellable_can_be_cancelled_while_waiting_but_not_once_it_runs() {
    let mut lane = state(settings());
    submit(&mut lane, request("scan", &[]).not_cancellable_while_running());
    submit(&mut lane, request("next", &[]).not_cancellable_while_running());
    assert_eq!(started(&mut lane), ["scan"]);
    let running = lane.snapshot().running.remove(0);
    assert!(!running.cancellable);
    assert!(matches!(lane.cancel("scan", 1), Err(JobActionError::NotCancellable(_))));
    let (waiting, _) = lane.cancel("next", 1).expect("a waiting job is always cancellable");
    assert_eq!(waiting.state, JobState::Cancelled);
}

#[tokio::test]
async fn a_finished_job_carries_its_result() {
    let mut lane = state(settings());
    submit(&mut lane, request("rows", &[]));
    started(&mut lane);
    let outcome = JobOutcome::succeeded().with_result(serde_json::json!({"rows": 42}));
    let _ = lane.finish("rows", outcome, Instant::now(), 1);
    assert_eq!(lane.snapshot().history[0].result, Some(serde_json::json!({"rows": 42})));
}

#[tokio::test]
async fn prepare_at_dispatch_replaces_the_resources_a_job_was_queued_with() {
    let mut lane = state(LaneSettings { max_parallel: 2, ..settings() });
    submit(&mut lane, request("running", &["input:y"]));
    assert_eq!(started(&mut lane), ["running"]);
    // Queued against input:x; by the time it may start, its target reads input:y.
    submit(&mut lane, request("moved", &["input:x"]));
    let (starts, _) = lane.take_startable(Instant::now(), 0, &mut |_| Some(JobResources::keys(["input:y"])));
    assert_eq!(starts.len(), 0, "the fresh reservation conflicts with the running job");
    assert_eq!(lane.snapshot().queued[0].resources, ["input:y"]);
}

#[tokio::test]
async fn a_merged_request_and_a_reused_job_record_their_requester() {
    let plugin = |id: &str| JobSourceDto::with_id(JobSourceKind::Plugin, id);
    let mut lane = state(settings());
    submit(&mut lane, JobRequest::new(0, plugin("a"), "geoip").with_id("geoip").with_dedupe_key("geoip"));
    let merged = submit(&mut lane, JobRequest::new(0, plugin("b"), "geoip").with_dedupe_key("geoip"));
    assert!(merged.merged);
    assert_eq!(lane.snapshot().queued[0].requested_by, [plugin("b")]);
    // The original requester and repeated merges are not listed twice.
    submit(&mut lane, JobRequest::new(0, plugin("a"), "geoip").with_dedupe_key("geoip"));
    submit(&mut lane, JobRequest::new(0, plugin("b"), "geoip").with_dedupe_key("geoip"));
    assert_eq!(lane.snapshot().queued[0].requested_by, [plugin("b")]);
    assert_eq!(lane.add_requester("geoip", &plugin("c")).unwrap().requested_by, [plugin("b"), plugin("c")]);
    assert!(lane.add_requester("missing", &plugin("c")).is_none());
}
