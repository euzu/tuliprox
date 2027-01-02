//! Playlist updates through the real lane: what runs together, what never does, what a
//! cancel stops, and what a restart restores.
//!
//! The first group runs real updates (M3U inputs on a local server that answers after a
//! delay) with `process_parallel` on, and reads the overlap of the downloads from the
//! server's log. The second group starts jobs with the real resource keys on a lane whose
//! executor only waits, for the cases that need no download.

use super::*;
use crate::api::model::create_test_app_state_with_playlist_lane;
use shared::model::{JobPriority, JobSourceKind, JobState};
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tuliprox_core::model::{
    Config, ConfigInput, ConfigInputStaged, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig, TargetOutput,
};
use tuliprox_jobs::{JobStore, LaneHandle};

type Log = Arc<Mutex<Vec<(String, &'static str, Instant)>>>;

/// An M3U provider whose answers take `delays[path]`, logging when each request starts and ends.
struct SlowProvider {
    base: String,
    log: Log,
}

impl SlowProvider {
    async fn start(delays: &[(&str, u64)]) -> Self {
        let delays: HashMap<String, u64> = delays.iter().map(|(path, ms)| ((*path).to_string(), *ms)).collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind provider");
        let base = format!("http://{}", listener.local_addr().expect("address"));
        let log: Log = Arc::default();
        let task_log = Arc::clone(&log);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (delays, log) = (delays.clone(), Arc::clone(&task_log));
                tokio::spawn(async move {
                    let mut buffer = vec![0u8; 4096];
                    let read = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
                    let path =
                        request.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
                    log.lock().unwrap().push((path.clone(), "start", Instant::now()));
                    tokio::time::sleep(Duration::from_millis(delays.get(&path).copied().unwrap_or(0))).await;
                    let body = if std::path::Path::new(&path).extension().is_some_and(|extension| extension == "xml") {
                        format!("<tv><channel id=\"{path}\"><display-name>{path}</display-name></channel></tv>")
                    } else {
                        format!("#EXTM3U\n#EXTINF:-1,Channel {path}\nhttp://stream.example{path}\n")
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: audio/x-mpegurl\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    log.lock().unwrap().push((path, "end", Instant::now()));
                });
            }
        });
        Self { base, log }
    }

    fn url(&self, path: &str) -> String { format!("{}{path}", self.base) }

    /// When the downloads of `path` started and ended.
    fn span(&self, path: &str) -> Option<(Instant, Instant)> {
        let log = self.log.lock().unwrap();
        let first = log.iter().filter(|entry| entry.0 == path && entry.1 == "start").map(|entry| entry.2).min()?;
        let last = log.iter().filter(|entry| entry.0 == path && entry.1 == "end").map(|entry| entry.2).max()?;
        Some((first, last))
    }

    fn requests(&self, path: &str) -> usize {
        self.log.lock().unwrap().iter().filter(|entry| entry.0 == path && entry.1 == "start").count()
    }

    fn overlap(&self, first: &str, second: &str) -> bool {
        let (a, b) =
            (self.span(first).expect("first was downloaded"), self.span(second).expect("second was downloaded"));
        a.0 < b.1 && b.0 < a.1
    }

    async fn until_requested(&self, path: &str) {
        for _ in 0..200 {
            if self.log.lock().unwrap().iter().any(|entry| entry.0 == path) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("{path} was never requested");
    }
}

fn input(id: u16, name: &str, url: String, group: Option<u32>) -> Arc<ConfigInput> {
    use shared::utils::Internable;
    Arc::new(ConfigInput {
        id,
        name: name.intern(),
        input_type: shared::model::InputType::M3u,
        url,
        enabled: true,
        sequential_group: group,
        ..ConfigInput::default()
    })
}

fn target(id: u16, name: &str, dir: &std::path::Path) -> Arc<ConfigTarget> {
    let dto = shared::model::ConfigTargetDto { id, enabled: true, name: name.to_string(), ..Default::default() };
    let mut target = ConfigTarget::from(&dto);
    target.output = vec![TargetOutput::M3u(M3uTargetOutput {
        filename: Some(dir.join(format!("{name}.m3u")).to_string_lossy().into_owned()),
        include_type_in_url: false,
        mask_redirect_url: false,
        filter: None,
    })];
    target.filter = shared::foundation::get_filter(r#"Name ~ ".*""#, None).expect("filter").into();
    Arc::new(target)
}

/// One source per `(input, target)` pair, each target named after its input.
fn sources(inputs: &[Arc<ConfigInput>], dir: &std::path::Path) -> SourcesConfig {
    SourcesConfig {
        inputs: inputs.to_vec(),
        sources: inputs
            .iter()
            .map(|input| ConfigSource {
                inputs: vec![Arc::clone(&input.name)],
                targets: vec![target(input.id + 10, &format!("t-{}", input.name), dir)],
            })
            .collect(),
        ..SourcesConfig::default()
    }
}

fn config(dir: &std::path::Path, process_parallel: bool, persist_pending: bool) -> Config {
    let mut config = Config {
        storage_dir: dir.join("storage").to_string_lossy().into_owned(),
        process_parallel,
        ..Config::default()
    };
    config.jobs.playlist_update.max_parallel = 3;
    config.jobs.playlist_update.persist_pending = persist_pending;
    config
}

fn job_for(sources: &SourcesConfig, input: &ConfigInput) -> PlaylistUpdateJob {
    PlaylistUpdateJob::new(Arc::new(ProcessTargets {
        enabled: true,
        inputs: vec![input.id],
        targets: vec![input.id + 10],
        target_names: vec![format!("t-{}", input.name)],
    }))
    .resolved_against(sources)
}

async fn finished(queue: &PlaylistUpdateQueue, id: &str) -> JobDto {
    tokio::time::timeout(Duration::from_secs(60), queue.completion(id))
        .await
        .expect("the job finishes in time")
        .expect("the lane knows the job")
}

fn api() -> JobSourceDto { JobSourceDto::new(JobSourceKind::Api) }

/// Submits one update per input at once and waits for all of them.
async fn run_together(
    queue: &PlaylistUpdateQueue,
    sources: &SourcesConfig,
    inputs: &[Arc<ConfigInput>],
) -> Vec<JobDto> {
    let ids: Vec<String> =
        inputs.iter().map(|input| queue.submit(api(), job_for(sources, input)).expect("accepted").id).collect();
    let mut done = Vec::new();
    for id in &ids {
        done.push(finished(queue, id).await);
    }
    done
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updates_of_disjoint_inputs_run_in_parallel_when_process_parallel_is_on() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[("/a.m3u", 700), ("/b.m3u", 700)]).await;
    let inputs = [input(1, "a", provider.url("/a.m3u"), None), input(2, "b", provider.url("/b.m3u"), None)];
    let sources = sources(&inputs, dir.path());
    let (_state, queue) =
        create_test_app_state_with_playlist_lane(config(dir.path(), true, false), sources.clone()).await;

    let jobs = run_together(&queue, &sources, &inputs).await;

    assert!(jobs.iter().all(|job| job.state == JobState::Succeeded), "{jobs:?}");
    assert!(provider.overlap("/a.m3u", "/b.m3u"), "disjoint inputs download side by side");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updates_of_inputs_in_one_sequential_group_never_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[("/a.m3u", 500), ("/b.m3u", 500), ("/c.m3u", 500)]).await;
    let inputs = [
        input(1, "a", provider.url("/a.m3u"), Some(1)),
        input(2, "b", provider.url("/b.m3u"), Some(1)),
        input(3, "c", provider.url("/c.m3u"), None),
    ];
    let sources = sources(&inputs, dir.path());
    let (_state, queue) =
        create_test_app_state_with_playlist_lane(config(dir.path(), true, false), sources.clone()).await;

    let jobs = run_together(&queue, &sources, &inputs).await;

    assert!(jobs.iter().all(|job| job.state == JobState::Succeeded), "{jobs:?}");
    assert!(!provider.overlap("/a.m3u", "/b.m3u"), "one sequential group: one input at a time");
    assert!(
        provider.overlap("/a.m3u", "/c.m3u") || provider.overlap("/b.m3u", "/c.m3u"),
        "the ungrouped input is not held back"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn updates_run_one_at_a_time_while_process_parallel_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[("/a.m3u", 400), ("/b.m3u", 400)]).await;
    let inputs = [input(1, "a", provider.url("/a.m3u"), None), input(2, "b", provider.url("/b.m3u"), None)];
    let sources = sources(&inputs, dir.path());
    // The lane is configured for three parallel runs; the switch is what keeps it at one.
    let (_state, queue) =
        create_test_app_state_with_playlist_lane(config(dir.path(), false, false), sources.clone()).await;

    let jobs = run_together(&queue, &sources, &inputs).await;

    assert!(jobs.iter().all(|job| job.state == JobState::Succeeded), "{jobs:?}");
    assert!(!provider.overlap("/a.m3u", "/b.m3u"), "process_parallel off: strictly sequential");
}

/// `input` with one EPG source called `guide-<input>` at `/<input>.xml`.
fn with_guide(input: &ConfigInput, provider: &SlowProvider) -> Arc<ConfigInput> {
    use shared::utils::Internable;
    let mut input = input.clone();
    input.epg = Some(tuliprox_core::model::EpgConfig {
        sources: vec![tuliprox_core::model::EpgSource {
            name: Some(format!("guide-{}", input.name).intern()),
            account_input: None,
            source_type: tuliprox_core::model::EpgSourceType::Xmltv,
            url: provider.url(&format!("/{}.xml", input.name)),
            priority: 0,
            logo_override: false,
            channel_id: None,
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
            cache_duration_seconds: None,
            generated: None,
        }],
        configured_sources: None,
        smart_match: None,
    });
    Arc::new(input)
}

fn epg_job(sources: &SourcesConfig, targets: Option<&[&str]>, guides: Option<&[&str]>) -> PlaylistUpdateJob {
    let names = |names: Option<&[&str]>| names.map(|names| names.iter().map(ToString::to_string).collect());
    let mut job = PlaylistUpdateJob::new(Arc::new(sources.validate_targets(None).expect("targets")));
    job.resolve_on_start = Some(ScheduleTargets(names(targets)));
    job.epg_refresh = Some(EpgRefresh { sources: names(guides) });
    job
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_epg_update_downloads_the_named_guide_and_no_playlist() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[]).await;
    let inputs = ["a", "b"].map(|name| {
        let id = if name == "a" { 1 } else { 2 };
        with_guide(&input(id, name, provider.url(&format!("/{name}.m3u")), None), &provider)
    });
    let sources = sources(&inputs, dir.path());
    let (_state, queue) =
        create_test_app_state_with_playlist_lane(config(dir.path(), true, false), sources.clone()).await;
    let first = run_together(&queue, &sources, &inputs).await;
    assert!(first.iter().all(|job| job.state == JobState::Succeeded), "{first:?}");
    let playlist = std::fs::read_to_string(dir.path().join("t-a.m3u")).expect("published playlist");

    let id = queue.submit(api(), epg_job(&sources, None, Some(&["guide-a"]))).expect("accepted").id;
    let job = finished(&queue, &id).await;

    assert_eq!(job.state, JobState::Succeeded, "{job:?}");
    assert_eq!((provider.requests("/a.xml"), provider.requests("/b.xml")), (2, 1), "only the named guide");
    assert_eq!((provider.requests("/a.m3u"), provider.requests("/b.m3u")), (1, 1), "no provider is asked");
    assert_eq!(std::fs::read_to_string(dir.path().join("t-a.m3u")).expect("playlist"), playlist);
}

#[test]
fn an_epg_update_reaches_only_the_targets_that_use_its_guides() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider { base: "http://127.0.0.1:1".to_string(), log: Arc::default() };
    let inputs = [
        with_guide(&input(1, "a", provider.url("/a.m3u"), None), &provider),
        with_guide(&input(2, "b", provider.url("/b.m3u"), None), &provider),
        input(3, "c", provider.url("/c.m3u"), None),
    ];
    let sources = sources(&inputs, dir.path());
    let names = |job: &PlaylistUpdateJob| scheduled_targets(&sources, job).expect("schedule").0;

    assert_eq!(names(&epg_job(&sources, None, None)), None, "every guide concerns every target");
    assert_eq!(names(&epg_job(&sources, None, Some(&["guide-a"]))), Some(vec!["t-a".to_string()]));
    assert_eq!(
        names(&epg_job(&sources, Some(&["T-B", "t-c"]), Some(&["guide-a", "guide-b"]))),
        Some(vec!["t-b".into()])
    );
    assert_eq!(names(&epg_job(&sources, None, Some(&["gone"]))), Some(Vec::new()));

    let forced = sources.validate_targets(None).expect("targets");
    let unused = epg_job(&sources, None, Some(&["gone"]));
    assert!(resolve_targets(&sources, &forced, &unused).is_err(), "a run without a target would do nothing");
}

#[test]
fn queued_epg_updates_merge_only_when_they_name_the_same_guides() {
    let dir = tempfile::tempdir().unwrap();
    let sources = sources(&[input(1, "a", "http://127.0.0.1:1/a.m3u".to_string(), None)], dir.path());
    let key = |guides: Option<&[&str]>| job_dedupe_key(&epg_job(&sources, None, guides));
    let mut playlist = epg_job(&sources, None, None);
    playlist.epg_refresh = None;

    assert_eq!(key(Some(&["x"])), key(Some(&["x"])));
    assert_ne!(key(Some(&["x"])), key(Some(&["y"])));
    assert_ne!(key(None), job_dedupe_key(&playlist), "an EPG update never stands in for a playlist update");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelling_a_running_update_stops_it_and_frees_the_lane() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[("/slow.m3u", 30_000), ("/fast.m3u", 0)]).await;
    let inputs =
        [input(1, "slow", provider.url("/slow.m3u"), None), input(2, "fast", provider.url("/fast.m3u"), Some(1))];
    let sources = sources(&inputs, dir.path());
    let (_state, queue) =
        create_test_app_state_with_playlist_lane(config(dir.path(), true, false), sources.clone()).await;

    let slow = queue.submit(api(), job_for(&sources, &inputs[0])).expect("accepted").id;
    provider.until_requested("/slow.m3u").await;
    let started = Instant::now();
    queue.lane().cancel(&slow).expect("a running update can be cancelled");

    let job = finished(&queue, &slow).await;
    assert_eq!(job.state, JobState::Cancelled, "{job:?}");
    assert!(started.elapsed() < Duration::from_secs(10), "the run stopped without waiting for the provider");

    // The slot and the input are free again.
    let fast = queue.submit(api(), job_for(&sources, &inputs[1])).expect("accepted").id;
    assert_eq!(finished(&queue, &fast).await.state, JobState::Succeeded);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_updates_are_restored_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let provider = SlowProvider::start(&[("/a.m3u", 30_000), ("/b.m3u", 0)]).await;
    let inputs = [input(1, "a", provider.url("/a.m3u"), Some(1)), input(2, "b", provider.url("/b.m3u"), Some(1))];
    let sources = sources(&inputs, dir.path());
    let config = config(dir.path(), true, true);
    let (_state, queue) = create_test_app_state_with_playlist_lane(config.clone(), sources.clone()).await;

    // `a` runs and holds the group, so `b` waits.
    let running = queue.submit(api(), job_for(&sources, &inputs[0])).expect("accepted").id;
    provider.until_requested("/a.m3u").await;
    let waiting_job = job_for(&sources, &inputs[1]);
    let waiting = queue.submit(api(), waiting_job).expect("accepted");
    assert_eq!(waiting.position, 1);

    // What a restart finds on disk.
    let store = tuliprox_jobs::FileJobStore::new(std::path::Path::new(&config.storage_dir).join("jobs"));
    let mut persisted = Vec::new();
    for _ in 0..200 {
        persisted = store.load(JOB_LANE_PLAYLIST_UPDATE).expect("readable");
        // The store is written in the background, so it may still hold an older snapshot.
        if persisted.iter().any(|job| job.id == waiting.id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(persisted.iter().map(|job| job.id.as_str()).collect::<Vec<_>>(), [waiting.id.as_str()]);
    assert_ne!(persisted[0].id, running, "the running job is not persisted");

    // A new server over the same storage takes the waiting update back.
    let (_restarted, restarted_queue) = create_test_app_state_with_playlist_lane(config, sources.clone()).await;
    let snapshot = restarted_queue.lane().snapshot();
    let restored: Vec<_> =
        snapshot.queued.iter().chain(&snapshot.running).chain(&snapshot.history).map(|job| job.id.as_str()).collect();
    assert!(restored.contains(&waiting.id.as_str()), "restored: {restored:?}");
    assert_eq!(snapshot.metrics.restored, 1);
}

// ---------------------------------------------------------------------------
// Resource keys on a lane
// ---------------------------------------------------------------------------

/// Runs for a moment and records when, by target name, so a test can tell which jobs ran together.
struct Recorder {
    spans: Arc<Mutex<HashMap<String, (Instant, Instant)>>>,
}

impl JobExecutor for Recorder {
    type Payload = PlaylistUpdateJob;

    async fn run(&self, job: PlaylistUpdateJob, _ctx: JobContext) -> JobOutcome {
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(250)).await;
        self.spans.lock().unwrap().insert(job.targets.target_names[0].clone(), (started, Instant::now()));
        JobOutcome::succeeded()
    }

    fn encode(&self, _job: &PlaylistUpdateJob) -> Option<serde_json::Value> { None }

    fn decode(&self, _value: serde_json::Value) -> Option<PlaylistUpdateJob> { None }
}

/// Sources where `overlay` is staged onto `provider`, `reader` reads `provider` itself and
/// `other` shares nothing with them.
fn staged_sources() -> SourcesConfig {
    use shared::utils::Internable;
    let mut overlay = (*input(1, "overlay", String::new(), None)).clone();
    overlay.staged =
        Some(ConfigInputStaged { for_input: Some("provider".intern()), clusters: shared::model::ClusterFlags::all() });
    let inputs = [Arc::new(overlay), input(2, "provider", String::new(), None), input(3, "other", String::new(), None)];
    sources(&inputs, std::path::Path::new("/nonexistent"))
}

/// Starts one update per target at once on a lane that takes the resource keys the server computes,
/// and returns when each ran.
async fn run_on_a_lane(sources: &SourcesConfig, target_names: &[&str]) -> HashMap<String, (Instant, Instant)> {
    let spans = Arc::new(Mutex::new(HashMap::new()));
    let settings = tuliprox_jobs::LaneSettings { max_parallel: 4, queue_size: 8, ..Default::default() };
    let lane = JobLane::start(
        JOB_LANE_PLAYLIST_UPDATE,
        Recorder { spans: Arc::clone(&spans) },
        settings,
        Arc::new(tuliprox_jobs::NoJobEvents),
        Arc::new(tuliprox_jobs::NoJobStore),
    )
    .await;
    let mut ids = Vec::new();
    for name in target_names {
        let (source, target) = sources
            .sources
            .iter()
            .flat_map(|source| source.targets.iter().map(move |target| (source, target)))
            .find(|(_, target)| target.name == *name)
            .expect("target");
        let input = sources.inputs.iter().find(|input| input.name == source.inputs[0]).expect("input");
        let job = PlaylistUpdateJob::new(Arc::new(ProcessTargets {
            enabled: true,
            inputs: vec![input.id],
            targets: vec![target.id],
            target_names: vec![(*name).to_string()],
        }))
        .resolved_against(sources);
        let resources = job_resources(sources, &job);
        let request = JobRequest::new(job.clone(), api(), "update")
            .with_id(job.run_id.to_string())
            .with_resources(resources)
            .with_priority(JobPriority::Normal);
        ids.push(lane.submit(request).expect("accepted").id);
    }
    for id in &ids {
        tokio::time::timeout(Duration::from_secs(10), lane.wait_for(id)).await.expect("finishes").expect("known");
    }
    let spans = spans.lock().unwrap().clone();
    spans
}

fn ran_together(spans: &HashMap<String, (Instant, Instant)>, first: &str, second: &str) -> bool {
    let (a, b) = (spans[first], spans[second]);
    a.0 < b.1 && b.0 < a.1
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_staged_overlay_never_runs_with_its_provider_but_runs_beside_unrelated_updates() {
    let spans = run_on_a_lane(&staged_sources(), &["t-overlay", "t-provider", "t-other"]).await;
    // The overlay writes into the provider's input, so the lane keeps the two apart.
    assert!(!ran_together(&spans, "t-overlay", "t-provider"), "{spans:?}");
    // The lane does run what shares nothing, and does so in parallel.
    assert!(ran_together(&spans, "t-other", "t-overlay") || ran_together(&spans, "t-other", "t-provider"), "{spans:?}");
}

#[test]
fn job_dedupe_key_separates_identical_numeric_ids_across_sources_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let inputs_a = [input(1, "alpha-in", "http://example.invalid/a.m3u".to_string(), None)];
    let sources_a = sources(&inputs_a, dir.path());
    let inputs_b = [input(1, "beta-in", "http://example.invalid/b.m3u".to_string(), None)];
    let sources_b = sources(&inputs_b, dir.path());

    let same_numeric_targets = Arc::new(ProcessTargets {
        enabled: true,
        inputs: vec![1],
        targets: vec![1],
        target_names: vec!["target-1".to_string()],
    });
    let job_a = PlaylistUpdateJob::new(Arc::clone(&same_numeric_targets)).resolved_against(&sources_a);
    let job_b = PlaylistUpdateJob::new(same_numeric_targets).resolved_against(&sources_b);

    assert_ne!(job_a.sources_revision, job_b.sources_revision);
    assert_ne!(
        job_dedupe_key(&job_a),
        job_dedupe_key(&job_b),
        "requests resolved against different sources revisions must not merge"
    );
}
