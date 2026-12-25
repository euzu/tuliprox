use crate::{
    state::LaneState, FileJobStore, JobActionError, JobContext, JobEventSink, JobExecutor, JobLane, JobOutcome,
    JobRequest, JobResources, JobStore, JobSubmitOutcome, LaneHandle, LaneSettings, NoJobStore, PersistedJob,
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
    let plugin = |id: &str| JobSourceDto::with_id(JobSourceKind::Plugin, id);
    let mut lane = state(settings());
    let queue = |lane: &mut LaneState<u32>, summary: &str, keys: &[&str], record_requester: bool| {
        let mut req = request(summary, keys);
        req.source = plugin(summary);
        lane.submit_unless_active(req, record_requester, Instant::now(), 0).unwrap().0
    };
    // Nothing holds the resource yet: it queues.
    let first = match queue(&mut lane, "first", &["task:a"], false) {
        JobSubmitOutcome::Accepted(accepted) => accepted.id,
        other @ JobSubmitOutcome::CoveredBy { .. } => panic!("expected accepted, got {other:?}"),
    };
    // Waiting, then running: both skip and report the covering job id.
    assert_eq!(queue(&mut lane, "while-waiting", &["task:a"], true), JobSubmitOutcome::CoveredBy { id: first.clone() });
    assert_eq!(lane.snapshot().queued[0].requested_by, [plugin("while-waiting")]);
    assert_eq!(started(&mut lane), ["first"]);
    assert_eq!(queue(&mut lane, "while-running", &["task:a"], false), JobSubmitOutcome::CoveredBy { id: first });
    assert_eq!(lane.snapshot().running[0].requested_by, [plugin("while-waiting")]);
    // Another resource is not held.
    assert!(matches!(queue(&mut lane, "other", &["task:b"], false), JobSubmitOutcome::Accepted(_)));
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
    let _ = lane.finish("a", JobOutcome::succeeded(), None, Instant::now(), 1);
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
    let _ = lane.finish("running", JobOutcome::succeeded(), None, Instant::now(), 1);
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
    let _ = lane.finish("a", JobOutcome::succeeded(), None, Instant::now(), 1);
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

    let _ = lane.finish("run", JobOutcome::cancelled(), None, Instant::now(), 6);
    assert!(matches!(lane.cancel("run", 7), Err(JobActionError::AlreadyFinished(_))));
    assert!(matches!(lane.cancel("nope", 7), Err(JobActionError::NotFound)));
    assert_eq!(lane.metrics().cancelled, 2);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_waits_past_its_expiry_is_dropped() {
    let mut lane = state(LaneSettings { pending_ttl: Some(Duration::from_secs(10)), ..settings() });
    let start = Instant::now();
    let _accepted = lane.submit(request("stale", &[]), start, 0).unwrap();
    assert_eq!(lane.next_deadline(start), Some(start + Duration::from_secs(10)));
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
        let _ = lane.finish(&id, JobOutcome::succeeded(), None, Instant::now(), index);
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
        let _ = lane.finish(id, outcome, None, Instant::now(), 42);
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
        attempt: 1,
        retry_at: None,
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
    let _ = lane.finish("rows", outcome, None, Instant::now(), 1);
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
    assert_eq!(lane.add_requester("geoip", &plugin("c")).unwrap().0.requested_by, [plugin("b"), plugin("c")]);
    assert!(lane.add_requester("missing", &plugin("c")).is_none());
}

// ---------------------------------------------------------------------------
// Retries, the run-time watchdog, wait alerts and the kept history
// ---------------------------------------------------------------------------

fn secs(n: u64) -> Duration { Duration::from_secs(n) }

fn retrying(attempts: u32) -> LaneSettings {
    LaneSettings { retry_attempts: attempts, retry_backoff: secs(10), ..settings() }
}

/// Starts the one waiting job at `now` and returns its id.
fn start_at(lane: &mut LaneState<u32>, now: Instant) -> Vec<String> {
    let (starts, _) = lane.take_startable(now, 0, &mut |_| None);
    starts.into_iter().map(|start| start.id).collect()
}

#[tokio::test(start_paused = true)]
async fn a_failed_job_goes_back_for_another_attempt_after_a_doubling_backoff() {
    let mut lane = state(retrying(2));
    let t0 = Instant::now();
    submit(&mut lane, request("flaky", &[]));
    assert_eq!(start_at(&mut lane, t0), ["flaky"]);

    let first = lane.finish("flaky", JobOutcome::failed("boom"), Some(0), t0, 1);
    let event = &first.events[0];
    assert_eq!(event.change, JobChange::Retrying);
    assert_eq!((event.job.state, event.job.attempt), (JobState::Queued, 2));
    assert_eq!(event.job.error.as_deref(), Some("boom"), "the waiting job says why it is being retried");
    assert!(event.job.retry_at.is_some());
    assert!(lane.snapshot().history.is_empty(), "a retried failure is not a finished job");
    assert_eq!(lane.metrics().failed, 0);

    assert!(start_at(&mut lane, t0 + secs(9)).is_empty(), "still backing off");
    assert_eq!(lane.next_deadline(t0 + secs(9)), Some(t0 + secs(10)));
    assert_eq!(start_at(&mut lane, t0 + secs(10)), ["flaky"]);

    let second = lane.finish("flaky", JobOutcome::failed("boom again"), Some(0), t0 + secs(10), 2);
    assert_eq!(second.events[0].change, JobChange::Retrying);
    assert_eq!(second.events[0].job.attempt, 3);
    assert!(start_at(&mut lane, t0 + secs(29)).is_empty(), "the second backoff is twice the first");
    assert_eq!(start_at(&mut lane, t0 + secs(30)), ["flaky"]);

    let last = lane.finish("flaky", JobOutcome::failed("gave up"), Some(0), t0 + secs(30), 3);
    assert_eq!(last.events[0].change, JobChange::Finished);
    assert_eq!((last.events[0].job.state, last.events[0].job.attempt), (JobState::Failed, 3));
    assert!(last.events[0].job.retries_exhausted, "every allowed attempt was used");
    assert_eq!(lane.metrics().failed, 1);
}

#[tokio::test(start_paused = true)]
async fn a_failure_that_cannot_succeed_is_not_retried_and_is_not_an_exhausted_retry() {
    let mut lane = state(retrying(3));
    let t0 = Instant::now();
    submit(&mut lane, request("gone", &[]));
    start_at(&mut lane, t0);
    let effects = lane.finish("gone", JobOutcome::failed("no such target").without_retry(), Some(0), t0, 1);
    assert_eq!(effects.events[0].change, JobChange::Finished, "it fails at once");
    assert!(!effects.events[0].job.retries_exhausted);

    // A retried job whose later attempt cannot be repeated did not use up its retries.
    submit(&mut lane, request("later", &[]));
    start_at(&mut lane, t0);
    let _ = lane.finish("later", JobOutcome::failed("boom"), Some(0), t0, 1);
    assert_eq!(start_at(&mut lane, t0 + secs(10)), ["later"]);
    let stopped = lane.finish("later", JobOutcome::failed("stopping").without_retry(), Some(0), t0 + secs(10), 2);
    assert_eq!((stopped.events[0].change, stopped.events[0].job.attempt), (JobChange::Finished, 2));
    assert!(!stopped.events[0].job.retries_exhausted);
}

#[tokio::test(start_paused = true)]
async fn only_a_failure_of_a_job_that_can_be_repeated_is_retried() {
    let mut lane = state(retrying(2));
    let t0 = Instant::now();
    for (name, outcome, copy) in [
        ("no-copy", JobOutcome::failed("x"), None),
        ("partial", JobOutcome::partial(None), Some(0)),
        ("cancelled", JobOutcome::cancelled(), Some(0)),
        ("done", JobOutcome::succeeded(), Some(0)),
    ] {
        submit(&mut lane, request(name, &[]));
        start_at(&mut lane, t0);
        let effects = lane.finish(name, outcome, copy, t0, 1);
        assert_eq!(effects.events[0].change, JobChange::Finished, "{name} is not retried");
    }
}

#[tokio::test(start_paused = true)]
async fn a_job_waiting_out_its_backoff_does_not_hold_back_work_sharing_its_resource() {
    let mut lane = state(retrying(1));
    let t0 = Instant::now();
    submit(&mut lane, request("flaky", &["target:a"]));
    start_at(&mut lane, t0);
    let _ = lane.finish("flaky", JobOutcome::failed("x"), Some(0), t0, 1);
    submit(&mut lane, request("next", &["target:a"]));
    assert_eq!(start_at(&mut lane, t0 + secs(1)), ["next"], "the retry waits on time, not on the target");
}

#[tokio::test(start_paused = true)]
async fn the_retry_delay_doubles_and_never_passes_an_hour() {
    let settings = retrying(10);
    assert_eq!(settings.retry_delay(1), secs(10));
    assert_eq!(settings.retry_delay(2), secs(20));
    assert_eq!(settings.retry_delay(4), secs(80));
    assert_eq!(settings.retry_delay(30), secs(3600));
}

#[tokio::test(start_paused = true)]
async fn a_job_that_runs_too_long_is_stopped_flagged_and_failed_not_retried() {
    let mut lane = state(LaneSettings { max_run: Some(secs(5)), ..retrying(2) });
    let t0 = Instant::now();
    submit(&mut lane, request("hung", &[]));
    start_at(&mut lane, t0);

    assert_eq!(lane.check_deadlines(t0 + secs(4)).events.len(), 0);
    assert_eq!(lane.next_deadline(t0 + secs(4)), Some(t0 + secs(5)));
    let effects = lane.check_deadlines(t0 + secs(5));
    assert_eq!(effects.events.len(), 1);
    assert_eq!(effects.events[0].change, JobChange::TimedOut);
    assert!(effects.events[0].job.timed_out && effects.events[0].job.cancel_requested);
    assert!(lane.check_deadlines(t0 + secs(6)).events.is_empty(), "flagged once");
    assert_eq!(lane.next_deadline(t0 + secs(6)), None);

    let finished = lane.finish("hung", JobOutcome::cancelled(), Some(0), t0 + secs(6), 9);
    let job = &finished.events[0].job;
    assert_eq!(finished.events[0].change, JobChange::Finished, "a timed-out job is not retried");
    assert_eq!(job.state, JobState::Failed);
    assert!(job.timed_out);
    assert_eq!(job.error.as_deref(), Some("Stopped after running longer than 5s"));
    assert_eq!(lane.metrics().failed, 1);
    assert_eq!(lane.metrics().cancelled, 0);
}

#[tokio::test(start_paused = true)]
async fn a_job_that_cannot_be_stopped_is_only_flagged_and_keeps_its_own_outcome() {
    let mut lane = state(LaneSettings { max_run: Some(secs(5)), ..settings() });
    let t0 = Instant::now();
    submit(&mut lane, request("scan", &[]).not_cancellable_while_running());
    start_at(&mut lane, t0);
    let effects = lane.check_deadlines(t0 + secs(5));
    assert_eq!(effects.events[0].change, JobChange::TimedOut);
    assert!(!effects.events[0].job.cancel_requested, "nothing can stop it, so nothing was asked");
    let finished = lane.finish("scan", JobOutcome::succeeded(), None, t0 + secs(7), 9);
    assert_eq!((finished.events[0].job.state, finished.events[0].job.timed_out), (JobState::Succeeded, true));
}

#[tokio::test(start_paused = true)]
async fn a_job_that_waits_too_long_raises_one_alert_and_a_retry_never_does() {
    let mut lane = state(LaneSettings { wait_alert: Some(secs(30)), ..retrying(1) });
    let t0 = Instant::now();
    let _ = lane.submit(request("slow", &["target:a"]), t0, 0).unwrap();
    assert_eq!(lane.next_deadline(t0), Some(t0 + secs(30)));
    assert_eq!(lane.check_deadlines(t0 + secs(29)).events.len(), 0);
    let effects = lane.check_deadlines(t0 + secs(30));
    assert_eq!(effects.events[0].change, JobChange::Delayed);
    assert_eq!(effects.events[0].job.state, JobState::Queued);
    assert!(lane.check_deadlines(t0 + secs(31)).events.is_empty(), "alerted once");

    // A retry backing off is waiting on purpose.
    start_at(&mut lane, t0);
    let _ = lane.finish("slow", JobOutcome::failed("x"), Some(0), t0, 1);
    assert_eq!(lane.check_deadlines(t0 + secs(120)).events.len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_failed_job_can_be_queued_again_from_the_history_once() {
    let mut lane = state(settings());
    let t0 = Instant::now();
    submit(&mut lane, request("nightly", &["target:a"]).with_dedupe_key("n"));
    start_at(&mut lane, t0);
    let finished = lane.finish("nightly", JobOutcome::failed("boom"), Some(7), t0, 1);
    assert!(finished.events[0].job.retryable);
    assert!(lane.snapshot().history[0].retryable);

    let (accepted, effects) = lane.retry("nightly", JobSourceDto::new(JobSourceKind::Schedule), t0, 2).unwrap();
    assert_ne!(accepted.id, "nightly", "it is a new job");
    assert_eq!(effects.events[0].change, JobChange::Queued);
    let queued = &lane.snapshot().queued[0];
    assert_eq!((queued.summary.as_str(), queued.resources.clone()), ("nightly", vec!["target:a".to_string()]));
    assert_eq!(queued.source.kind, JobSourceKind::Schedule);
    assert!(!lane.snapshot().history[0].retryable, "the payload went with the retry");
    assert!(matches!(lane.retry("nightly", api(), t0, 3), Err(JobActionError::NotRetryable(_))));
    assert!(matches!(lane.retry("nope", api(), t0, 3), Err(JobActionError::NotFound)));
}

#[tokio::test(start_paused = true)]
async fn a_succeeded_job_and_a_job_without_a_copy_are_not_retryable() {
    let mut lane = state(settings());
    let t0 = Instant::now();
    for (name, outcome, copy) in
        [("done", JobOutcome::succeeded(), Some(0)), ("no-copy", JobOutcome::failed("x"), None)]
    {
        submit(&mut lane, request(name, &[]));
        start_at(&mut lane, t0);
        let _ = lane.finish(name, outcome, copy, t0, 1);
        assert!(matches!(lane.retry(name, api(), t0, 2), Err(JobActionError::NotRetryable(_))), "{name}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_retry_keeps_what_it_needs_to_try_again() {
    let mut lane = state(LaneSettings { queue_size: 1, ..settings() });
    let t0 = Instant::now();
    submit(&mut lane, request("failed", &["target:a"]));
    start_at(&mut lane, t0);
    let _ = lane.finish("failed", JobOutcome::failed("x"), Some(0), t0, 1);
    submit(&mut lane, request("filler", &["target:b"]));
    // `filler` started? It holds the only waiting slot only while it waits: block it.
    let refused = lane.retry("failed", api(), t0, 2);
    match refused {
        Err(JobActionError::Rejected(rejection)) => assert_eq!(rejection.reason, JobRejectReason::QueueFull),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(lane.snapshot().history[0].retryable, "the refusal did not use the retry up");
    assert!(start_at(&mut lane, t0).iter().any(|id| id == "filler"));
    assert!(lane.retry("failed", api(), t0, 3).is_ok());
}

#[tokio::test(start_paused = true)]
async fn what_it_takes_to_retry_is_dropped_with_the_history_entry() {
    let mut lane = state(LaneSettings { history_size: 1, ..settings() });
    let t0 = Instant::now();
    for name in ["old", "new"] {
        submit(&mut lane, request(name, &[]));
        start_at(&mut lane, t0);
        let _ = lane.finish(name, JobOutcome::failed("x"), Some(0), t0, 1);
    }
    assert!(matches!(lane.retry("old", api(), t0, 2), Err(JobActionError::NotFound)), "it left the history");
    assert!(lane.retry("new", api(), t0, 2).is_ok());
}

#[tokio::test(start_paused = true)]
async fn cancelled_and_expired_waiting_jobs_can_be_queued_again() {
    let mut lane = state(LaneSettings { pending_ttl: Some(secs(10)), ..settings() });
    let t0 = Instant::now();
    let _ = lane.submit(request("stale", &["target:a"]), t0, 0).unwrap();
    let _ = lane.submit(request("dropped", &["target:b"]).with_expiry(secs(1000)), t0, 0).unwrap();
    let expired = lane.expire(t0 + secs(10), 10_000);
    assert!(expired.events[0].job.retryable);
    let (_, _) = lane.cancel("dropped", 11_000).unwrap();
    assert!(lane.snapshot().history.iter().all(|job| job.retryable));
    assert!(lane.retry("stale", api(), t0 + secs(11), 12_000).is_ok());
}

#[tokio::test(start_paused = true)]
async fn history_is_kept_forgotten_and_restored() {
    let mut lane = state(settings());
    let t0 = Instant::now();
    submit(&mut lane, request("a", &[]));
    start_at(&mut lane, t0);
    let _ = lane.finish("a", JobOutcome::failed("x"), Some(0), t0, 1);

    let kept = lane.history_for_store();
    assert_eq!(kept.len(), 1);
    let mut restarted = state(settings());
    restarted.restore_history(kept.clone());
    let history = restarted.snapshot().history;
    assert_eq!(history[0].id, "a");
    assert!(!history[0].retryable, "a restart loses what the job needed to run again");

    assert_eq!(lane.clear_history(), 1);
    assert_eq!(lane.snapshot().history.len(), 0);
    assert!(matches!(lane.retry("a", api(), t0, 2), Err(JobActionError::NotFound)));

    let off = LaneSettings { persist_history: false, ..settings() };
    let mut quiet = state(off);
    quiet.restore_history(kept);
    assert!(quiet.history_for_store().is_empty(), "a lane that does not persist writes nothing");
}

#[tokio::test(start_paused = true)]
async fn a_restored_history_obeys_the_lane_and_the_size() {
    let mut other = state(settings());
    let t0 = Instant::now();
    for name in ["a", "b", "c", "d"] {
        submit(&mut other, request(name, &[]));
        start_at(&mut other, t0);
        let _ = other.finish(name, JobOutcome::succeeded(), None, t0, 1);
    }
    let mut jobs = other.history_for_store();
    let mut foreign = jobs[0].clone();
    foreign.lane = "elsewhere".to_string();
    jobs.insert(0, foreign);
    let mut lane = state(LaneSettings { history_size: 2, ..settings() });
    lane.restore_history(jobs);
    assert_eq!(lane.snapshot().history.len(), 2);
    assert!(lane.snapshot().history.iter().all(|job| job.lane == "test"));
}

#[test]
fn the_file_store_keeps_a_lane_history_next_to_its_waiting_jobs() {
    let dir = tempfile::tempdir().unwrap().keep();
    let store = FileJobStore::new(&dir);
    assert_eq!(store.load_history("lane").unwrap().len(), 0);
    let mut lane = state(settings());
    let t0 = Instant::now();
    let _ = lane.submit(request("a", &[]), t0, 0).unwrap();
    let _ = lane.take_startable(t0, 0, &mut |_| None);
    let _ = lane.finish("a", JobOutcome::failed("x"), None, t0, 1);
    let history = lane.history_for_store();
    store.save_history("lane", &history).unwrap();
    assert_eq!(store.load_history("lane").unwrap(), history);
    assert!(store.load("lane").unwrap().is_empty(), "waiting jobs live in their own file");
    store.save_history("lane", &[]).unwrap();
    assert_eq!(store.load_history("lane").unwrap().len(), 0);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fails until it has been run `succeed_on` times; repeatable.
struct Flaky {
    runs: Arc<Mutex<u32>>,
    succeed_on: u32,
}

impl JobExecutor for Flaky {
    type Payload = u32;

    fn run(&self, _payload: u32, _ctx: JobContext) -> impl std::future::Future<Output = JobOutcome> + Send {
        let mut runs = self.runs.lock().unwrap();
        *runs += 1;
        std::future::ready(if *runs >= self.succeed_on {
            JobOutcome::succeeded()
        } else {
            JobOutcome::failed(format!("run {}", *runs))
        })
    }

    fn retry_payload(&self, payload: &u32) -> Option<u32> { Some(*payload) }
}

#[tokio::test]
async fn the_lane_retries_a_failing_job_under_its_own_id_until_it_succeeds() {
    let runs = Arc::new(Mutex::new(0));
    let settings = LaneSettings { retry_attempts: 3, retry_backoff: Duration::ZERO, ..settings() };
    let events = Arc::new(Events::default());
    let lane = JobLane::start(
        "test",
        Flaky { runs: Arc::clone(&runs), succeed_on: 3 },
        settings,
        events.clone(),
        Arc::new(NoJobStore),
    )
    .await;
    let accepted = lane.submit(JobRequest::new(1, api(), "flaky")).unwrap();
    let job = lane.wait_for(&accepted.id).await.expect("finishes");
    assert_eq!((job.state, job.attempt), (JobState::Succeeded, 3));
    assert_eq!(*runs.lock().unwrap(), 3);
    let changes: Vec<JobChange> = events.0.lock().unwrap().iter().map(|event| event.change).collect();
    assert_eq!(changes.iter().filter(|change| **change == JobChange::Retrying).count(), 2);
    assert_eq!(changes.iter().filter(|change| **change == JobChange::Finished).count(), 1);
}

#[tokio::test]
async fn a_failed_job_is_retried_by_hand_and_the_history_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap().keep();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(&dir));
    let runs = Arc::new(Mutex::new(0));
    let start = |succeed_on| {
        JobLane::start(
            "lane",
            Flaky { runs: Arc::clone(&runs), succeed_on },
            settings(),
            Arc::new(Events::default()),
            Arc::clone(&store),
        )
    };

    let lane = start(2).await;
    let first = lane.submit(JobRequest::new(1, api(), "nightly")).unwrap();
    let failed = lane.wait_for(&first.id).await.expect("finishes");
    assert_eq!(failed.state, JobState::Failed);
    assert!(lane.snapshot().history[0].retryable);

    let again = LaneHandle::retry(&lane, &first.id, api()).unwrap();
    let rerun = lane.wait_for(&again.id).await.expect("finishes");
    assert_eq!(rerun.state, JobState::Succeeded);

    let history_file = dir.join("lane.history.json");
    until("the history on disk", || {
        store.load_history("lane").is_ok_and(|jobs| jobs.iter().any(|job| job.id == again.id))
    })
    .await;
    assert!(history_file.exists());
    LaneHandle::shutdown(&lane);

    let restarted = start(2).await;
    let history = restarted.snapshot().history;
    assert_eq!(history.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), [again.id.as_str(), first.id.as_str()]);
    assert!(history.iter().all(|job| !job.retryable), "a restart loses what the jobs needed to run again");
    assert_eq!(LaneHandle::clear_history(&restarted), 2);
    until("the history file to go", || !history_file.exists()).await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_failed_history_read_preserves_the_old_file_across_startup_and_subsequent_writes() {
    let dir = tempfile::tempdir().unwrap();
    let history_file = dir.path().join("lane.history.json");
    let corrupt_backup = dir.path().join("lane.history.json.corrupt");
    let corrupt_bytes = b"{not-valid-json";
    std::fs::write(&history_file, corrupt_bytes).unwrap();

    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path()));
    let runs = Arc::new(Mutex::new(0));
    let lane = JobLane::start(
        "lane",
        Flaky { runs: Arc::clone(&runs), succeed_on: 1 },
        settings(),
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;

    // Give the startup background tasks a moment to settle; the corrupt file must still exist untouched.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(std::fs::read(&history_file).unwrap(), corrupt_bytes);
    assert!(!corrupt_backup.exists());

    // Once a new job finishes and writes history, the old corrupt file is moved aside first.
    let accepted = lane.submit(JobRequest::new(1, api(), "fresh")).unwrap();
    let finished = lane.wait_for(&accepted.id).await.expect("finishes");
    assert_eq!(finished.state, JobState::Succeeded);
    lane.shutdown_and_flush().await;

    assert_eq!(std::fs::read(&corrupt_backup).unwrap(), corrupt_bytes);
    let saved = store.load_history("lane").unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, accepted.id);
}

#[tokio::test]
async fn submit_and_wait_delivers_completion_with_zero_history_and_when_joining_a_running_job() {
    let runs = Arc::new(Mutex::new(0));
    let zero_history = LaneSettings { history_size: 0, persist_history: false, ..settings() };
    let fast_lane = JobLane::start(
        "fast",
        Flaky { runs: Arc::clone(&runs), succeed_on: 1 },
        zero_history.clone(),
        Arc::new(Events::default()),
        Arc::new(NoJobStore),
    )
    .await;

    let (accepted, completion) = fast_lane.submit_and_wait(JobRequest::new(1, api(), "imdb")).unwrap();
    // Wait until the worker finishes before polling `completion`: history_size is 0 so `job()` is already None.
    until("job finished with empty history", || {
        fast_lane.metrics().succeeded == 1 && fast_lane.job(&accepted.id).is_none()
    })
    .await;
    let finished = completion.await.expect("registered before dispatch");
    assert_eq!(finished.id, accepted.id);
    assert_eq!(finished.state, JobState::Succeeded);
    fast_lane.shutdown_and_flush().await;

    // Joining an already-running job under `history_size: 0` delivers its completion too.
    let (gated_lane, gate, _) = lane(zero_history).await;
    let (first, first_wait) =
        gated_lane.submit_and_wait(JobRequest::new(7, api(), "dl").with_dedupe_key("dl").reusing_running()).unwrap();
    until("first running", || gated_lane.snapshot().running.len() == 1).await;
    let (joined, joined_wait) =
        gated_lane.submit_and_wait(JobRequest::new(7, api(), "dl").with_dedupe_key("dl").reusing_running()).unwrap();
    assert!(joined.merged);
    assert_eq!(joined.id, first.id);
    gate.add_permits(1);
    assert_eq!(first_wait.await.expect("first gets result").state, JobState::Succeeded);
    assert_eq!(joined_wait.await.expect("joined gets result").state, JobState::Succeeded);
    gated_lane.shutdown_and_flush().await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_running_job_is_not_retried_when_it_returns_a_failure() {
    let mut lane = state(retrying(2));
    let t0 = Instant::now();

    // Accepted cancellation before a failed completion prevents automatic retry and keeps Failed.
    submit(&mut lane, request("cancelled-fail", &[]));
    assert_eq!(start_at(&mut lane, t0), ["cancelled-fail"]);
    let (running, _) = lane.cancel("cancelled-fail", 1).expect("running job accepts cancellation");
    assert!(running.cancel_requested);
    let effects = lane.finish("cancelled-fail", JobOutcome::failed("plugin error"), Some(0), t0 + secs(1), 2);
    assert_eq!(effects.events[0].change, JobChange::Finished);
    assert_eq!(effects.events[0].job.state, JobState::Failed);
    assert_eq!(effects.events[0].job.error.as_deref(), Some("plugin error"));
    assert_eq!(lane.snapshot().queued, []);

    // An uncancelled failure on the same lane still retries automatically.
    submit(&mut lane, request("uncancelled-fail", &[]));
    assert_eq!(start_at(&mut lane, t0 + secs(2)), ["uncancelled-fail"]);
    let retry_effects = lane.finish("uncancelled-fail", JobOutcome::failed("transient"), Some(0), t0 + secs(3), 4);
    assert_eq!(retry_effects.events[0].change, JobChange::Retrying);
    assert_eq!(lane.snapshot().queued[0].attempt, 2);
}

#[tokio::test(start_paused = true)]
async fn a_failure_past_max_run_before_watchdog_is_not_retried_and_noncancellable_success_stays_succeeded() {
    let mut lane = state(LaneSettings { max_run: Some(secs(5)), ..retrying(2) });
    let t0 = Instant::now();

    // Failed 6s into a 5s limit before `check_deadlines` ran: emits TimedOut then Finished, not retried.
    submit(&mut lane, request("over-limit", &[]));
    assert_eq!(start_at(&mut lane, t0), ["over-limit"]);
    let over = lane.finish("over-limit", JobOutcome::failed("slow failure"), Some(0), t0 + secs(6), 6_000);
    assert_eq!(over.events.len(), 2);
    assert_eq!(over.events[0].change, JobChange::TimedOut);
    assert_eq!(over.events[1].change, JobChange::Finished);
    assert_eq!(over.events[1].job.state, JobState::Failed);
    assert!(over.events[1].job.timed_out);
    assert!(!over.events[1].job.retries_exhausted);

    // Failed 4s into a 5s limit: still retried.
    submit(&mut lane, request("within-limit", &[]));
    assert_eq!(start_at(&mut lane, t0 + secs(6)), ["within-limit"]);
    let within = lane.finish("within-limit", JobOutcome::failed("fast failure"), Some(0), t0 + secs(10), 10_000);
    assert_eq!(within.events[0].change, JobChange::Retrying);

    // Noncancellable job succeeding 6s into a 5s limit before `check_deadlines` ran: keeps Succeeded.
    submit(&mut lane, request("slow-ok", &[]).not_cancellable_while_running());
    assert_eq!(start_at(&mut lane, t0 + secs(10)), ["slow-ok"]);
    let ok = lane.finish(
        "slow-ok",
        JobOutcome::succeeded().with_result(serde_json::json!({"rows": 9})),
        None,
        t0 + secs(16),
        16_000,
    );
    assert_eq!(ok.events.len(), 2);
    assert_eq!(ok.events[0].change, JobChange::TimedOut);
    assert_eq!(ok.events[1].change, JobChange::Finished);
    assert_eq!(ok.events[1].job.state, JobState::Succeeded);
    assert_eq!(ok.events[1].job.result, Some(serde_json::json!({"rows": 9})));
    assert!(ok.events[1].job.timed_out);
}

#[tokio::test(start_paused = true)]
async fn restored_retries_keep_no_pending_expiry_and_resume_remaining_backoff_delay() {
    let cfg = LaneSettings {
        persist_pending: true,
        pending_ttl: Some(secs(10)),
        retry_attempts: 2,
        retry_backoff: secs(30),
        ..settings()
    };
    let mut before = state(cfg.clone());
    let t0 = Instant::now();

    // Job `retry-me` fails at t=0 (now_ms = 1_000_000) and schedules a 30s retry (retry_at = 1_030_000).
    let _ = before.submit(request("retry-me", &["input:a"]), t0, 1_000_000).unwrap();
    assert_eq!(start_at(&mut before, t0), ["retry-me"]);
    let _ = before.finish("retry-me", JobOutcome::failed("network"), Some(1), t0, 1_000_000);

    // Job `first-try` is a normal first attempt waiting behind it.
    let _ = before.submit(request("first-try", &["input:b"]), t0, 1_000_000).unwrap();
    let persisted = before.persisted(|payload| serde_json::to_value(payload).ok());
    assert_eq!(persisted.len(), 2);

    // Restart 5 seconds into the 30-second backoff (now_ms = 1_005_000 -> 25s remaining).
    let mut restarted = state(cfg.clone());
    let t1 = t0 + secs(5);
    assert_eq!(restarted.restore(persisted.clone(), |v| serde_json::from_value(v).ok(), t1, 1_005_000), 2);
    let snap = restarted.snapshot();
    let restored_retry = snap.queued.iter().find(|job| job.id == "retry-me").expect("retry restored");
    let restored_first = snap.queued.iter().find(|job| job.id == "first-try").expect("first restored");
    assert_eq!(restored_retry.expires_at, None, "restored retries do not receive a pending TTL");
    assert_eq!(restored_retry.retry_at, Some(1_030_000));
    assert_eq!(restored_first.expires_at, Some(1_015_000), "first attempts receive the restart TTL");

    // Past the 10s pending_ttl (at t1 + 12s): `first-try` expires, while `retry-me` stays queued and still backing off.
    let expired = restarted.expire(t1 + secs(12), 1_017_000);
    assert_eq!(expired.events.len(), 1);
    assert_eq!(expired.events[0].job.id, "first-try");
    assert!(start_at(&mut restarted, t1 + secs(24)).is_empty(), "24s < 25s remaining backoff");
    assert_eq!(start_at(&mut restarted, t1 + secs(25)), ["retry-me"], "eligible once remaining 25s elapses");

    // A retry whose deadline already passed before restart is immediately eligible to start.
    let mut late_restart = state(cfg);
    let t2 = t0 + secs(40);
    assert_eq!(late_restart.restore(persisted, |v| serde_json::from_value(v).ok(), t2, 1_040_000), 2);
    let started_ids = start_at(&mut late_restart, t2);
    assert!(started_ids.iter().any(|id| id == "retry-me"));
}

#[tokio::test]
async fn shutdown_drains_and_flushes_cleared_history_behind_an_in_flight_save() {
    struct BlockingHistoryStore {
        saved: Mutex<Vec<Vec<shared::model::JobDto>>>,
        entered_non_empty: tokio::sync::Notify,
        release_non_empty: std::sync::Condvar,
        released: Mutex<bool>,
    }

    impl JobStore for BlockingHistoryStore {
        fn save(&self, _lane: &str, _jobs: &[PersistedJob]) -> std::io::Result<()> { Ok(()) }
        fn load(&self, _lane: &str) -> std::io::Result<Vec<PersistedJob>> { Ok(Vec::new()) }

        fn save_history(&self, _lane: &str, jobs: &[shared::model::JobDto]) -> std::io::Result<()> {
            if !jobs.is_empty() {
                self.entered_non_empty.notify_waiters();
                let mut guard = self.released.lock().unwrap();
                while !*guard {
                    guard = self.release_non_empty.wait(guard).unwrap();
                }
            }
            self.saved.lock().unwrap().push(jobs.to_vec());
            Ok(())
        }
    }

    let store = Arc::new(BlockingHistoryStore {
        saved: Mutex::new(Vec::new()),
        entered_non_empty: tokio::sync::Notify::new(),
        release_non_empty: std::sync::Condvar::new(),
        released: Mutex::new(false),
    });
    let entered = store.entered_non_empty.notified();
    let runs = Arc::new(Mutex::new(0));
    let lane = JobLane::start(
        "lane",
        Flaky { runs, succeed_on: 1 },
        settings(),
        Arc::new(Events::default()),
        Arc::clone(&store) as Arc<dyn JobStore>,
    )
    .await;

    let accepted = lane.submit(JobRequest::new(1, api(), "done")).unwrap();
    let _ = lane.wait_for(&accepted.id).await.expect("finishes");
    // Wait until the older non-empty history save is in progress inside `save_history`.
    tokio::time::timeout(Duration::from_secs(5), entered).await.expect("non-empty save started");

    // Clear history and trigger shutdown while the older save is still blocked.
    assert_eq!(LaneHandle::clear_history(&lane), 1);
    LaneHandle::shutdown(&lane);
    let flush = LaneHandle::flush(&lane);

    // Release the older save; shutdown flush must wait for the subsequent cleared-history save.
    *store.released.lock().unwrap() = true;
    store.release_non_empty.notify_all();
    tokio::time::timeout(Duration::from_secs(5), flush).await.expect("flush finishes");

    let saves = store.saved.lock().unwrap();
    assert_eq!(saves.last().map(Vec::len), Some(0), "the final persisted history must be empty");
}

#[tokio::test(start_paused = true)]
async fn shrinking_history_size_evicts_dropped_retry_payloads() {
    let mut lane = state(LaneSettings { history_size: 3, ..settings() });
    let t0 = Instant::now();
    for name in ["j1", "j2", "j3"] {
        submit(&mut lane, request(name, &[]));
        start_at(&mut lane, t0);
        let _ = lane.finish(name, JobOutcome::failed("x"), Some(1), t0, 1);
    }
    let _ = lane.reconfigure(LaneSettings { history_size: 1, ..settings() });
    assert!(matches!(lane.retry("j1", api(), t0, 2), Err(JobActionError::NotFound)));
    assert!(matches!(lane.retry("j2", api(), t0, 2), Err(JobActionError::NotFound)));
    assert!(lane.retry("j3", api(), t0, 2).is_ok());
}

#[tokio::test]
async fn lane_submit_unless_active_returns_covering_id_and_records_requester() {
    let (gated, gate, _) = lane(settings()).await;
    let first = match gated
        .submit_unless_active(
            JobRequest::new(1, JobSourceDto::with_id(JobSourceKind::Schedule, "nightly"), "first")
                .with_resources(JobResources::keys(["task:a"])),
            false,
        )
        .unwrap()
    {
        JobSubmitOutcome::Accepted(accepted) => accepted,
        other @ JobSubmitOutcome::CoveredBy { .. } => panic!("expected accepted, got {other:?}"),
    };
    until("first job running", || gated.snapshot().running.len() == 1).await;

    let plugin = JobSourceDto::with_id(JobSourceKind::Plugin, "demo");
    let covered = gated
        .submit_unless_active(
            JobRequest::new(2, plugin.clone(), "skip").with_resources(JobResources::keys(["task:a"])),
            true,
        )
        .unwrap();
    assert_eq!(covered, JobSubmitOutcome::CoveredBy { id: first.id.clone() });

    gate.add_permits(1);
    let finished = gated.wait_for(&first.id).await.expect("finishes");
    assert!(finished.requested_by.contains(&plugin));
    gated.shutdown_and_flush().await;
}

#[tokio::test(start_paused = true)]
async fn take_startable_with_clock_expires_job_whose_deadline_passes_during_prepare() {
    let mut lane = state(LaneSettings { pending_ttl: Some(secs(5)), ..settings() });
    let t0 = Instant::now();
    let _ = lane.submit(request("slow-prepare", &[]), t0, 1_000).unwrap();

    let clock_ms = std::cell::Cell::new(0_u64);
    let (starts, effects) = lane.take_startable_with_clock(
        &mut || {
            let elapsed = clock_ms.get();
            (t0 + Duration::from_millis(elapsed), 1_000 + i64::try_from(elapsed).unwrap_or(i64::MAX))
        },
        &mut |_| {
            clock_ms.set(5_000);
            None
        },
    );
    assert!(starts.is_empty(), "job that expired during prepare must not start");
    assert_eq!(effects.events.len(), 1);
    assert_eq!(effects.events[0].change, JobChange::Finished);
    assert_eq!(effects.events[0].job.state, JobState::Expired);
}

#[tokio::test(start_paused = true)]
async fn add_requester_persists_when_waiting_job_gains_a_new_requester() {
    let plugin = |id: &str| JobSourceDto::with_id(JobSourceKind::Plugin, id);
    let mut lane = state(LaneSettings { persist_pending: true, ..settings() });
    let t0 = Instant::now();
    let mut req = request("wait", &["res:a"]);
    req.source = plugin("alpha");
    let _ = lane.submit(req, t0, 1).unwrap();

    let (dto, effects) = lane.add_requester("wait", &plugin("beta")).expect("waiting job found");
    assert_eq!(dto.requested_by, vec![plugin("beta")]);
    assert!(effects.persist, "new requester on persisted waiting job must request save");

    let (_, duplicate_effects) = lane.add_requester("wait", &plugin("beta")).expect("waiting job found");
    assert!(!duplicate_effects.persist, "duplicate requester must not trigger save");

    assert_eq!(start_at(&mut lane, t0), ["wait"]);
    let (_, running_effects) = lane.add_requester("wait", &plugin("gamma")).expect("running job found");
    assert!(!running_effects.persist, "running job requester change does not persist pending queue");
}

#[tokio::test(start_paused = true)]
async fn expiry_override_exceeding_clock_range_does_not_panic() {
    let mut lane = state(settings());
    let t0 = Instant::now();
    let accepted = lane.submit(request("huge-ttl", &[]).with_expiry(Duration::MAX), t0, 1_000).unwrap().0;
    let snap = lane.snapshot();
    assert_eq!(snap.queued[0].id, accepted.id);
    assert_eq!(snap.queued[0].expires_at, None);
    assert!(lane.next_deadline(t0).is_none());
}

#[tokio::test(start_paused = true)]
async fn high_priority_merge_that_advances_order_sets_wake_flag() {
    let mut lane = state(LaneSettings { max_parallel: 2, ..settings() });
    let t0 = Instant::now();
    let low = |name: &str, keys: &[&str]| request(name, keys).with_priority(JobPriority::Low);

    submit(&mut lane, low("running", &["x"]));
    assert_eq!(start_at(&mut lane, t0), ["running"]);

    submit(&mut lane, low("blocked", &["x", "y"]));
    submit(&mut lane, low("other", &["y"]).with_dedupe_key("other-key"));

    // Merging with same priority keeps position -> no wake needed.
    let (_, same_order) = lane.submit(low("other-2", &["y"]).with_dedupe_key("other-key"), t0, 1).unwrap();
    assert!(!same_order.wake);

    // Merging with higher priority moves `other` ahead of `blocked` -> wakes dispatch.
    let (_, promoted) = lane
        .submit(request("other-3", &["y"]).with_dedupe_key("other-key").with_priority(JobPriority::High), t0, 2)
        .unwrap();
    assert!(promoted.wake);
    assert_eq!(start_at(&mut lane, t0), ["other"]);
}

#[tokio::test(start_paused = true)]
async fn reconfigure_recomputes_waiting_default_ttl_and_preserves_overrides_and_retries() {
    let t0 = Instant::now();
    let mut lane = state(LaneSettings { pending_ttl: Some(secs(10)), retry_attempts: 1, ..settings() });

    // `default-ttl` uses lane default, `override-ttl` keeps its explicit 25s override,
    // and `retry-job` has attempt 2 (`expires: None`).
    let _ = lane.submit(request("retry-job", &["r"]), t0, 1_000).unwrap();
    assert_eq!(start_at(&mut lane, t0), ["retry-job"]);
    let _ = lane.finish("retry-job", JobOutcome::failed("err"), Some(1), t0, 1_000);

    let _ = lane.submit(request("default-ttl", &["a"]), t0, 1_000).unwrap();
    let _ = lane.submit(request("override-ttl", &["b"]).with_expiry(secs(25)), t0, 1_000).unwrap();

    // Disabling lane TTL clears `default-ttl` expiry while keeping `override-ttl` and `retry-job` untouched.
    let _ = lane.reconfigure(LaneSettings { pending_ttl: None, retry_attempts: 1, ..settings() });
    let snap = lane.snapshot();
    assert_eq!(snap.queued.iter().find(|j| j.id == "default-ttl").unwrap().expires_at, None);
    assert_eq!(snap.queued.iter().find(|j| j.id == "override-ttl").unwrap().expires_at, Some(26_000));
    assert_eq!(snap.queued.iter().find(|j| j.id == "retry-job").unwrap().expires_at, None);
    assert_eq!(lane.expire(t0 + secs(15), 16_000).events, []);

    // Enabling a 20s lane TTL gives `default-ttl` a deadline from its enqueue time, still sparing retries and overrides.
    let _ = lane.reconfigure(LaneSettings { pending_ttl: Some(secs(20)), retry_attempts: 1, ..settings() });
    let snap = lane.snapshot();
    assert_eq!(snap.queued.iter().find(|j| j.id == "default-ttl").unwrap().expires_at, Some(21_000));
    assert_eq!(snap.queued.iter().find(|j| j.id == "override-ttl").unwrap().expires_at, Some(26_000));
    assert_eq!(snap.queued.iter().find(|j| j.id == "retry-job").unwrap().expires_at, None);
    let expired = lane.expire(t0 + secs(20), 21_000);
    assert_eq!(expired.events.len(), 1);
    assert_eq!(expired.events[0].job.id, "default-ttl");
}

#[tokio::test(start_paused = true)]
async fn finish_emits_timed_out_before_finished_when_completion_detects_limit_first() {
    let t0 = Instant::now();
    let mut lane =
        state(LaneSettings { max_run: Some(secs(5)), retry_attempts: 1, retry_backoff: secs(1), ..settings() });

    submit(&mut lane, request("slow", &[]));
    assert_eq!(start_at(&mut lane, t0), ["slow"]);
    // Attempt 1 fails quickly at t=1 -> retries as attempt 2.
    let _ = lane.finish("slow", JobOutcome::failed("first"), Some(1), t0 + secs(1), 1_000);
    assert_eq!(start_at(&mut lane, t0 + secs(2)), ["slow"]);
    // Attempt 2 fails at t=8 (elapsed 6s > max_run 5s) before `check_deadlines` ran.
    let effects = lane.finish("slow", JobOutcome::failed("second"), Some(2), t0 + secs(8), 8_000);
    assert_eq!(effects.events.len(), 2);
    assert_eq!(effects.events[0].change, JobChange::TimedOut);
    assert!(effects.events[0].job.timed_out);
    assert_eq!(effects.events[0].job.run_ms, Some(6_000));
    assert_eq!(effects.events[1].change, JobChange::Finished);
    assert_eq!(effects.events[1].job.state, JobState::Failed);
    assert!(effects.events[1].job.timed_out);
    assert!(!effects.events[1].job.retries_exhausted);

    // If the watchdog already reported `TimedOut`, `finish` does not emit a duplicate `TimedOut`.
    submit(&mut lane, request("watched", &[]));
    assert_eq!(start_at(&mut lane, t0 + secs(10)), ["watched"]);
    let watchdog = lane.check_deadlines(t0 + secs(16));
    assert_eq!(watchdog.events.len(), 1);
    assert_eq!(watchdog.events[0].change, JobChange::TimedOut);
    let after = lane.finish("watched", JobOutcome::failed("stopped"), None, t0 + secs(17), 17_000);
    assert_eq!(after.events.len(), 1);
    assert_eq!(after.events[0].change, JobChange::Finished);
}

#[tokio::test(start_paused = true)]
async fn cancel_for_source_refuses_shared_waiting_and_running_jobs_and_allows_unshared() {
    let plugin = |id: &str| JobSourceDto::with_id(JobSourceKind::Plugin, id);
    let mut lane = state(settings());
    let t0 = Instant::now();

    let mut mine = request("mine", &["a"]);
    mine.source = plugin("alpha");
    let _ = lane.submit(mine, t0, 1).unwrap();
    assert!(matches!(lane.cancel_for_source("mine", &plugin("beta"), 2), Err(JobActionError::NotFound)));
    assert!(lane.cancel_for_source("mine", &plugin("alpha"), 2).is_ok());

    let mut shared = request("shared", &["b"]).with_dedupe_key("shared-k");
    shared.source = plugin("alpha");
    let _ = lane.submit(shared, t0, 3).unwrap();
    let mut merged = request("shared-2", &["b"]).with_dedupe_key("shared-k");
    merged.source = plugin("beta");
    let _ = lane.submit(merged, t0, 4).unwrap();
    assert!(matches!(lane.cancel_for_source("shared", &plugin("alpha"), 5), Err(JobActionError::NotCancellable(_))));
    assert!(matches!(lane.cancel_for_source("shared", &plugin("beta"), 5), Err(JobActionError::NotCancellable(_))));
}

#[tokio::test]
async fn start_paused_keeps_restored_jobs_pending_and_on_disk_until_resumed() {
    struct Restorable;
    impl JobExecutor for Restorable {
        type Payload = u32;
        fn run(&self, _payload: u32, _ctx: JobContext) -> impl std::future::Future<Output = JobOutcome> + Send {
            std::future::ready(JobOutcome::succeeded())
        }
        fn encode(&self, payload: &u32) -> Option<serde_json::Value> { Some(serde_json::json!(payload)) }
        fn decode(&self, value: serde_json::Value) -> Option<u32> { serde_json::from_value(value).ok() }
    }

    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path()));
    let stored = vec![PersistedJob {
        id: "restored-1".to_string(),
        source: api(),
        priority: JobPriority::Normal,
        summary: "restored".to_string(),
        exclusive: false,
        resources: Vec::new(),
        dedupe_key: None,
        queued_at: 1,
        merged_requests: 0,
        attempt: 1,
        retry_at: None,
        cancellable_while_running: true,
        requested_by: Vec::new(),
        payload: serde_json::json!(1),
    }];
    store.save("lane", &stored).unwrap();

    let lane = JobLane::start_paused(
        "lane",
        Restorable,
        LaneSettings { persist_pending: true, ..settings() },
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(lane.snapshot().queued.len(), 1, "restored job must remain queued while paused");
    assert!(lane.snapshot().running.is_empty(), "restored job must not start while paused");
    assert_eq!(store.load("lane").unwrap().len(), 1, "restored job must remain on disk while paused");

    lane.resume();
    let finished = tokio::time::timeout(Duration::from_secs(5), lane.wait_for("restored-1"))
        .await
        .expect("finishes after resume")
        .expect("dto");
    assert_eq!(finished.state, JobState::Succeeded);
    lane.shutdown_and_flush().await;
}

fn persisted_job(id: &str, queued_at: i64) -> PersistedJob {
    PersistedJob {
        id: id.to_string(),
        source: api(),
        priority: JobPriority::Normal,
        summary: id.to_string(),
        exclusive: false,
        resources: Vec::new(),
        dedupe_key: None,
        queued_at,
        merged_requests: 0,
        attempt: 1,
        retry_at: None,
        cancellable_while_running: true,
        requested_by: Vec::new(),
        payload: serde_json::json!(1),
    }
}

#[tokio::test(start_paused = true)]
async fn a_ttl_change_dates_a_restored_job_from_its_restore_not_its_first_arrival() {
    let t0 = Instant::now();
    let mut lane = state(settings());
    // Queued at 1s by the previous run, restored at 101s.
    assert_eq!(lane.restore(vec![persisted_job("old", 1_000)], |v| serde_json::from_value(v).ok(), t0, 101_000), 1);
    let _ = lane.reconfigure(LaneSettings { pending_ttl: Some(secs(20)), ..settings() });
    assert_eq!(lane.snapshot().queued[0].expires_at, Some(121_000), "shown when the lane expires it");
    assert_eq!(lane.expire(t0 + secs(19), 120_000).events, []);
    assert_eq!(lane.expire(t0 + secs(20), 121_000).events.len(), 1);
}

struct Counting(u32);
impl JobExecutor for Counting {
    type Payload = u32;
    fn run(&self, _payload: u32, _ctx: JobContext) -> impl std::future::Future<Output = JobOutcome> + Send {
        std::future::ready(JobOutcome::succeeded())
    }
    fn encode(&self, payload: &u32) -> Option<serde_json::Value> { Some(serde_json::json!(payload + self.0)) }
    fn decode(&self, value: serde_json::Value) -> Option<u32> { serde_json::from_value(value).ok() }
}

#[tokio::test]
async fn a_paused_lane_that_never_resumes_leaves_its_files_alone() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path()));
    store.save("lane", &[persisted_job("restored", 1)]).unwrap();
    let lane = JobLane::start_paused(
        "lane",
        Counting(0),
        LaneSettings { persist_pending: true, ..settings() },
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;
    lane.submit(request("boot", &["x"])).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    // Startup failed: the server stops without resuming the lane.
    tokio::time::timeout(Duration::from_secs(5), lane.shutdown_and_flush()).await.expect("flush returns");
    let on_disk = store.load("lane").unwrap();
    assert_eq!(on_disk.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), ["restored"]);
}

#[tokio::test]
async fn a_job_finishing_after_shutdown_still_reaches_the_saved_history() {
    struct Held(Arc<tokio::sync::Notify>);
    impl JobExecutor for Held {
        type Payload = u32;
        fn run(&self, _payload: u32, _ctx: JobContext) -> impl std::future::Future<Output = JobOutcome> + Send {
            let release = Arc::clone(&self.0);
            async move {
                release.notified().await;
                JobOutcome::succeeded()
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path()));
    let release = Arc::new(tokio::sync::Notify::new());
    let lane = JobLane::start(
        "lane",
        Held(Arc::clone(&release)),
        LaneSettings { persist_history: true, ..settings() },
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;
    let accepted = lane.submit(request("long", &["x"])).unwrap();
    let id = accepted.id.clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        while lane.snapshot().running.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("starts");
    lane.shutdown_and_flush().await;
    release.notify_one();
    let finished = tokio::time::timeout(Duration::from_secs(5), lane.wait_for(&id)).await.expect("ends").expect("dto");
    assert_eq!(finished.state, JobState::Succeeded);
    tokio::time::timeout(Duration::from_secs(5), lane.flush()).await.expect("flush returns");
    assert!(store.load_history("lane").unwrap().iter().any(|job| job.id == id), "finished after shutdown");
}

#[test]
fn a_flush_is_satisfied_by_the_wanted_or_a_newer_saved_generation() {
    use crate::lane::reached;
    assert!(reached(2, 2));
    assert!(reached(3, 2), "a coalesced write saved a newer generation without the wanted one");
    assert!(!reached(1, 2));
    assert!(reached(0, u64::MAX), "generations wrap");
    assert!(!reached(u64::MAX, 0));
}

#[tokio::test(start_paused = true)]
async fn a_paused_lane_starts_nothing_and_stops_the_clocks_of_its_waiting_jobs() {
    let t0 = Instant::now();
    let mut lane = state(LaneSettings { pending_ttl: Some(secs(20)), wait_alert: Some(secs(10)), ..settings() });
    let _ = lane.submit(request("before", &["a"]), t0, 0).unwrap();
    let _ = lane.set_paused(true, t0 + secs(5));
    let _ = lane.submit(request("during", &["b"]), t0 + secs(100), 100_000).unwrap();

    let resumed = t0 + secs(1_000);
    assert_eq!(lane.expire(resumed, 1_000_000).events, []);
    assert_eq!(lane.check_deadlines(resumed).events, []);
    assert_eq!(lane.next_deadline(resumed), None);
    assert_eq!(lane.take_startable(resumed, 1_000_000, &mut |_| None).0.len(), 0);
    let snapshot = lane.snapshot();
    assert!(snapshot.paused);
    assert_eq!(snapshot.queued.iter().map(|job| job.expires_at).collect::<Vec<_>>(), [None, None]);

    // "before" waited 5 s of its 20 s, "during" none.
    let _ = lane.set_paused(false, resumed);
    let expiries: Vec<_> = lane.snapshot().queued.iter().map(|job| job.expires_at).collect();
    assert_eq!(expiries, [Some(1_015_000), Some(1_020_000)]);
    assert_eq!(lane.next_deadline(resumed), Some(resumed + secs(5)), "the wait alert of the older job");
    assert_eq!(started(&mut lane), ["before"]);
}

#[tokio::test(start_paused = true)]
async fn repeated_scheduled_runs_during_a_pause_are_made_up_once() {
    let mut lane = state(settings());
    let _ = lane.set_paused(true, Instant::now());
    for fire in 0..5 {
        submit(&mut lane, request(&format!("fire-{fire}"), &["a"]).with_dedupe_key("nightly"));
    }
    let _ = lane.set_paused(false, Instant::now());
    assert_eq!(started(&mut lane), ["fire-0"]);
    assert_eq!(lane.snapshot().queued.len(), 0);
}

#[tokio::test]
async fn a_pause_and_the_jobs_behind_it_survive_a_restart_without_persisted_waiting_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path().join("jobs")));
    let settings = LaneSettings { persist_pending: false, ..settings() };
    let start =
        || JobLane::start("lane", Counting(0), settings.clone(), Arc::new(Events::default()), Arc::clone(&store));

    let first = start().await;
    first.set_paused(true);
    first.submit(request("held", &["x"])).unwrap();
    first.shutdown_and_flush().await;

    let second = start().await;
    assert!(second.is_paused());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(second.snapshot().queued.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), ["held"]);
    second.set_paused(false);
    let done = tokio::time::timeout(Duration::from_secs(5), second.wait_for("held")).await.expect("runs").expect("dto");
    assert_eq!(done.state, JobState::Succeeded);
    second.shutdown_and_flush().await;

    assert!(!store.load_paused("lane").unwrap());
    assert_eq!(store.load("lane").unwrap(), []);
    let third = start().await;
    assert!(!third.is_paused());
    assert_eq!(third.snapshot().queued.len(), 0);
    third.shutdown_and_flush().await;
}

/// A file store whose pause-mark writes fail while `failures_left` is above zero.
struct FlakyStore {
    inner: FileJobStore,
    failures_left: Arc<Mutex<usize>>,
}

impl JobStore for FlakyStore {
    fn save(&self, lane: &str, jobs: &[PersistedJob]) -> std::io::Result<()> { self.inner.save(lane, jobs) }
    fn load(&self, lane: &str) -> std::io::Result<Vec<PersistedJob>> { self.inner.load(lane) }
    fn save_paused(&self, lane: &str, paused: bool) -> std::io::Result<()> {
        if paused {
            let mut left = self.failures_left.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(std::io::Error::new(std::io::ErrorKind::Other, "pause mark write failed"));
            }
        }
        self.inner.save_paused(lane, paused)
    }
    fn load_paused(&self, lane: &str) -> std::io::Result<bool> { self.inner.load_paused(lane) }
    fn save_history(&self, lane: &str, jobs: &[shared::model::JobDto]) -> std::io::Result<()> {
        self.inner.save_history(lane, jobs)
    }
    fn load_history(&self, lane: &str) -> std::io::Result<Vec<shared::model::JobDto>> { self.inner.load_history(lane) }
}

#[tokio::test]
async fn a_failed_pause_mark_write_stays_due_and_is_retried() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FlakyStore {
        inner: FileJobStore::new(dir.path().join("jobs")),
        failures_left: Arc::new(Mutex::new(2)),
    });
    let lane = JobLane::start(
        "lane",
        Counting(0),
        LaneSettings { persist_pending: true, ..settings() },
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;
    lane.set_paused(true);
    let mut paused_on_disk = false;
    for _ in 0..500 {
        if store.load_paused("lane").unwrap_or(false) {
            paused_on_disk = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    lane.shutdown_and_flush().await;
    assert!(paused_on_disk, "the failed pause mark write is retried until it lands on disk");
}

#[tokio::test]
async fn a_permanently_failing_pause_mark_write_is_reported_and_stays_due() {
    let dir = tempfile::tempdir().unwrap();
    let failures_left = Arc::new(Mutex::new(1_000));
    let store: Arc<dyn JobStore> = Arc::new(FlakyStore {
        inner: FileJobStore::new(dir.path().join("jobs")),
        failures_left: Arc::clone(&failures_left),
    });
    let lane = JobLane::start(
        "lane",
        Counting(0),
        LaneSettings { persist_pending: true, ..settings() },
        Arc::new(Events::default()),
        Arc::clone(&store),
    )
    .await;
    lane.set_paused(true);
    let reported = tokio::time::timeout(Duration::from_secs(5), lane.pending_written())
        .await
        .expect("the failure is reported instead of waiting for a retry that may never land");
    assert!(
        matches!(&reported, Err(message) if message.contains("pause mark write failed")),
        "the caller sees the failed write: {reported:?}"
    );
    assert!(!store.load_paused("lane").unwrap_or(false), "the pause mark is not on disk yet");
    tokio::time::timeout(Duration::from_secs(5), lane.flush()).await.expect("a broken disk does not hold the shutdown");

    *failures_left.lock().unwrap() = 0;
    let mut paused_on_disk = false;
    for _ in 0..500 {
        if store.load_paused("lane").unwrap_or(false) {
            paused_on_disk = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    lane.shutdown_and_flush().await;
    assert!(paused_on_disk, "the due write is retried in the background after the failure was reported");
}

#[cfg(unix)]
#[tokio::test]
async fn an_unreadable_pause_mark_keeps_the_stored_jobs_until_the_lane_is_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn JobStore> = Arc::new(FileJobStore::new(dir.path().join("jobs")));
    let settings = LaneSettings { persist_pending: false, ..settings() };
    let start =
        || JobLane::start("lane", Counting(0), settings.clone(), Arc::new(Events::default()), Arc::clone(&store));

    let first = start().await;
    first.set_paused(true);
    first.submit(request("held", &["x"])).unwrap();
    first.shutdown_and_flush().await;
    let mark = dir.path().join("jobs").join("lane.paused");
    std::fs::remove_file(&mark).unwrap();
    std::os::unix::fs::symlink(&mark, &mark).unwrap();
    assert!(store.load_paused("lane").is_err());

    let second = start().await;
    assert!(second.is_paused());
    assert_eq!(second.snapshot().queued.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), ["held"]);
    second.set_paused(false);
    let done = tokio::time::timeout(Duration::from_secs(5), second.wait_for("held")).await.expect("runs").expect("dto");
    assert_eq!(done.state, JobState::Succeeded);
    second.shutdown_and_flush().await;
}

#[tokio::test]
async fn a_running_job_finishes_while_its_lane_is_paused() {
    let (lane, gate, _) = lane(settings()).await;
    lane.submit(request("a", &["a"])).unwrap();
    lane.submit(request("b", &["b"])).unwrap();
    until("one running", || lane.metrics().running == 1).await;
    lane.set_paused(true);
    gate.add_permits(2);
    until("the running job is done", || lane.metrics().succeeded == 1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!((lane.metrics().running, lane.metrics().queued), (0, 1));
    lane.set_paused(false);
    until("both done", || lane.metrics().succeeded == 2).await;
    lane.shutdown();
}
