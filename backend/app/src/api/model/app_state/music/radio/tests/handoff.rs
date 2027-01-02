use super::*;

#[tokio::test]
async fn boundary_rebuild_failure_closes_fanout_and_clears_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let instances = FakeInstances::new();
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    let built_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let built_ref = Arc::clone(&built_count);
    let instances_ref = Arc::clone(&instances);
    let builder: RuntimeBuilder = Arc::new(move |cfg, _tracks, _playout, _limiter, shared_fanout| {
        let idx = built_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if idx == 0 {
            let pipeline = FakePipeline::with_settings(CodecKind::Mp3, cfg.bitrate_kbps, b'a', shared_fanout);
            instances_ref
                .pipelines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&pipeline));
            let supervisor = ChannelSupervisor::new(Arc::clone(&pipeline), RadioStation::supervisor_config(cfg));
            instances_ref
                .supervisors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Arc::clone(&supervisor));
            Arc::new(SupervisorRuntime { supervisor, pipeline })
        } else {
            struct FailingBoundaryRuntime {
                fanout: RingFanout<Vec<u8>>,
            }
            impl StationRuntime for FailingBoundaryRuntime {
                fn subscribe<'a>(
                    &'a self,
                    _candidate_id: &'a str,
                    _offset_ms: u64,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                {
                    Box::pin(async { Err(SupervisorError::Pipeline(tuliprox_channels::PipelineError::new("boom"))) })
                }
                fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                    Box::pin(async {})
                }
                fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
                    Box::pin(async { false })
                }
                fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
                    Box::pin(async { 0 })
                }
                fn seed_subscribers(
                    &self,
                    _count: usize,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                    Box::pin(async {})
                }
                fn start_boundary<'a>(
                    &'a self,
                    _candidate_id: &'a str,
                    _offset_ms: u64,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                {
                    Box::pin(async { Err(SupervisorError::Pipeline(tuliprox_channels::PipelineError::new("boom"))) })
                }
                fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                    Box::pin(async {})
                }
                fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
                    Box::pin(async {})
                }
                fn on_item_boundary<'a>(
                    &'a self,
                    _candidate_id: &'a str,
                    _offset_ms: u64,
                ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>>
                {
                    Box::pin(async { Ok(()) })
                }
                fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }
                fn codec(&self) -> CodecKind { CodecKind::Mp3 }
            }
            Arc::new(FailingBoundaryRuntime { fanout: shared_fanout.unwrap_or_else(|| RingFanout::new(16)) })
        }
    });
    station.inner.lock().await.builder = Some(builder);

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let mut body = Box::pin(radio_body_stream(listener, false));
    let first = tokio::time::timeout(Duration::from_secs(5), body.next()).await.unwrap().unwrap().unwrap();
    assert_eq!(first.len(), 20_000);

    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    let err = station.on_item_boundary("track-1", 0).await.unwrap_err();
    assert!(matches!(err, SupervisorError::Pipeline(_)));
    assert!(station.current_runtime().await.is_none(), "failed boundary runtime must be cleared");
    assert!(instances.pipeline(0).fanout().is_closed(), "shared fanout must close so surviving listeners finish");
    let ended = tokio::time::timeout(Duration::from_secs(1), body.next()).await.expect("body must finish");
    assert!(ended.is_none());
}

/// Test runtime with gated subscribe/start/stop so a test can
/// hold one handoff step open while another task runs.
pub(super) struct GatedRuntime {
    pub(super) events: Arc<std::sync::Mutex<Vec<String>>>,
    pub(super) fanout: RingFanout<Vec<u8>>,
    pub(super) running: Arc<std::sync::atomic::AtomicBool>,
    pub(super) stopped: Arc<std::sync::atomic::AtomicBool>,
    pub(super) subscribers: Arc<std::sync::atomic::AtomicUsize>,
    pub(super) stop_gate: Option<Arc<tokio::sync::Notify>>,
    pub(super) subscribe_gate: Option<Arc<tokio::sync::Notify>>,
    pub(super) start_event: Option<&'static str>,
    pub(super) subscribe_event: Option<&'static str>,
}

impl GatedRuntime {
    fn record(&self, event: &str) {
        self.events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(event.to_string());
    }
}

impl StationRuntime for GatedRuntime {
    fn subscribe<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            self.record("subscribe-entered");
            if let Some(gate) = self.subscribe_gate.as_ref() {
                gate.notified().await;
            }
            if self.stopped.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SupervisorError::Stopped);
            }
            if let Some(event) = self.subscribe_event {
                self.record(event);
            }
            self.running.store(true, std::sync::atomic::Ordering::SeqCst);
            self.subscribers.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
    }
    fn unsubscribe(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.subscribers.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        })
    }
    fn is_running(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send + '_>> {
        let running = Arc::clone(&self.running);
        Box::pin(async move { running.load(std::sync::atomic::Ordering::SeqCst) })
    }
    fn subscriber_count(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = usize> + Send + '_>> {
        let subscribers = Arc::clone(&self.subscribers);
        Box::pin(async move { subscribers.load(std::sync::atomic::Ordering::SeqCst) })
    }
    fn seed_subscribers(&self, count: usize) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let subscribers = Arc::clone(&self.subscribers);
        Box::pin(async move {
            subscribers.store(count, std::sync::atomic::Ordering::SeqCst);
        })
    }
    fn start_boundary<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async move {
            if let Some(event) = self.start_event {
                self.record(event);
            }
            self.running.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        })
    }
    fn mark_stopped(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let stopped = Arc::clone(&self.stopped);
        Box::pin(async move {
            stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    }
    fn stop(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.record("stop-begin");
            if let Some(gate) = self.stop_gate.as_ref() {
                gate.notified().await;
            }
            self.record("stop-end");
            self.running.store(false, std::sync::atomic::Ordering::SeqCst);
            self.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        })
    }
    fn on_item_boundary<'a>(
        &'a self,
        _candidate_id: &'a str,
        _offset_ms: u64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), SupervisorError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
    fn fanout(&self) -> RingFanout<Vec<u8>> { self.fanout.clone() }
    fn codec(&self) -> CodecKind { CodecKind::Mp3 }
}

pub(super) fn gated_runtime(
    events: Arc<std::sync::Mutex<Vec<String>>>,
    fanout: RingFanout<Vec<u8>>,
    stop_gate: Option<Arc<tokio::sync::Notify>>,
    start_event: Option<&'static str>,
    subscribe_event: Option<&'static str>,
) -> Arc<GatedRuntime> {
    Arc::new(GatedRuntime {
        events,
        fanout,
        running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        stop_gate,
        subscribe_gate: None,
        start_event,
        subscribe_event,
    })
}

pub(super) fn recorded_events(events: &Arc<std::sync::Mutex<Vec<String>>>) -> Vec<String> {
    events.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

pub(super) async fn wait_for_event(events: &Arc<std::sync::Mutex<Vec<String>>>, event: &str) {
    for _ in 0..200 {
        if recorded_events(events).iter().any(|recorded| recorded == event) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("event {event} never recorded: {:?}", recorded_events(events));
}

#[tokio::test]
async fn boundary_handoff_stops_old_before_admitting_listeners_to_fresh() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builder: RuntimeBuilder = {
        let events = Arc::clone(&events);
        let stop_gate = Arc::clone(&stop_gate);
        let built = Arc::clone(&built);
        Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
            let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
            let runtime: Arc<dyn StationRuntime> = if index == 0 {
                Arc::new(GatedRuntime {
                    events: Arc::clone(&events),
                    fanout,
                    running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    stop_gate: Some(Arc::clone(&stop_gate)),
                    subscribe_gate: None,
                    start_event: None,
                    subscribe_event: None,
                })
            } else {
                Arc::new(GatedRuntime {
                    events: Arc::clone(&events),
                    fanout,
                    running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                    stop_gate: None,
                    subscribe_gate: None,
                    start_event: Some("fresh-start"),
                    subscribe_event: Some("fresh-subscribe"),
                })
            };
            runtime
        })
    };
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(builder);

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    wait_for_event(&events, "stop-begin").await;

    let listen_station = Arc::clone(&station);
    let listen_storage = storage.clone();
    let joining = tokio::spawn(async move {
        listen_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &listen_storage).await
    });
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!joining.is_finished(), "listener must wait out the handoff, events: {:?}", recorded_events(&events));
    assert!(
        !recorded_events(&events).iter().any(|event| event == "fresh-subscribe"),
        "fresh runtime must not admit listeners before the old stop completes: {:?}",
        recorded_events(&events)
    );

    stop_gate.notify_one();
    boundary.await.unwrap().unwrap();
    let joined = joining.await.unwrap().unwrap();
    drop(joined);
    drop(listener);
    let events = recorded_events(&events);
    let stop_end = events.iter().position(|event| event == "stop-end").unwrap();
    let fresh_subscribe = events.iter().position(|event| event == "fresh-subscribe").unwrap();
    assert!(stop_end < fresh_subscribe, "old pipeline stops before fresh admits: {events:?}");
}

#[tokio::test(start_paused = true)]
async fn cancelled_boundary_clears_the_handoff_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builder: RuntimeBuilder = {
        let events = Arc::clone(&events);
        let stop_gate = Arc::clone(&stop_gate);
        let built = Arc::clone(&built);
        Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
            let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
            let runtime: Arc<dyn StationRuntime> = Arc::new(GatedRuntime {
                events: Arc::clone(&events),
                fanout,
                running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                stop_gate: if index == 0 { Some(Arc::clone(&stop_gate)) } else { None },
                subscribe_gate: None,
                start_event: None,
                subscribe_event: None,
            });
            runtime
        })
    };
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(builder);
    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(listener);
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    wait_for_event(&events, "stop-begin").await;
    boundary.abort();
    let mut cleared = false;
    for _ in 0..100 {
        let inner = station.inner.lock().await;
        if !*inner.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) {
            cleared = true;
            break;
        }
        drop(inner);
        tokio::task::yield_now().await;
    }
    assert!(cleared, "a cancelled boundary must clear the handoff flag");
    stop_gate.notify_one();
}

#[tokio::test(start_paused = true)]
async fn listener_gives_up_after_the_15_second_handoff_cap() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    *station.inner.lock().await.handoff_in_progress.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;

    let listen_station = Arc::clone(&station);
    let listen_storage = storage.clone();
    let started = tokio::time::Instant::now();
    let joining = tokio::spawn(async move {
        listen_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &listen_storage).await
    });
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(!joining.is_finished(), "listener waits while the handoff runs");

    tokio::time::advance(Duration::from_secs(14)).await;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(!joining.is_finished(), "listener must still wait before the 15 second cap");

    tokio::time::advance(Duration::from_secs(1)).await;
    let joined = joining.await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(15), "the listener gives up exactly at the cap");
    let Err(err) = joined else { panic!("listener must give up after the cap") };
    assert_eq!(err, RadioListenError::Unavailable("radio pipeline boundary handoff in progress".to_string()));
}

#[tokio::test]
async fn rebuild_replaces_a_starting_runtime_and_closes_its_fanout() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscribe_gate = Arc::new(tokio::sync::Notify::new());
    let old_fanout = RingFanout::new(16);
    let mut old = gated_runtime(Arc::clone(&events), old_fanout.clone(), None, None, None);
    Arc::get_mut(&mut old).unwrap().subscribe_gate = Some(Arc::clone(&subscribe_gate));
    let instances = FakeInstances::new();
    let station = Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config(192)));
    {
        let mut inner = station.inner.lock().await;
        inner.runtime = Some(old as Arc<dyn StationRuntime>);
        inner.builder = Some(instances.builder());
    }

    let starting_station = Arc::clone(&station);
    let starting_storage = storage.clone();
    let starting = tokio::spawn(async move {
        starting_station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &starting_storage).await
    });
    wait_for_event(&events, "subscribe-entered").await;

    station.apply_config(station_config(320)).await;
    let rebuilt = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    drop(rebuilt);

    subscribe_gate.notify_one();
    let started = tokio::time::timeout(Duration::from_secs(2), starting).await.unwrap().unwrap().unwrap();
    drop(started);
    assert!(old_fanout.is_closed(), "the replaced runtime fan-out must close so its listener ends");
}

fn gated_builder(
    instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>>,
    stop_gate: Arc<tokio::sync::Notify>,
) -> RuntimeBuilder {
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
        let index = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
        let runtime = Arc::new(GatedRuntime {
            events: Arc::new(std::sync::Mutex::new(Vec::new())),
            fanout,
            running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            stop_gate: if index == 0 { Some(Arc::clone(&stop_gate)) } else { None },
            subscribe_gate: None,
            start_event: None,
            subscribe_event: None,
        });
        instances.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&runtime));
        runtime as Arc<dyn StationRuntime>
    })
}

#[tokio::test]
async fn listener_release_during_handoff_unsubscribes_the_fresh_runtime() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst), 1);
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;

    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    for _ in 0..200 {
        if instances.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");
    assert_eq!(
        instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
        1,
        "the fresh runtime inherits the connected listener"
    );

    drop(listener);
    for _ in 0..200 {
        if instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stop_gate.notify_one();
    boundary.await.unwrap().unwrap();

    assert_eq!(
        instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
        0,
        "a listener leaving during the handoff must leave the fresh runtime too"
    );
}

#[tokio::test]
async fn handoff_predecessors_pruned_after_last_joined_listener_leaves() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let builder: RuntimeBuilder = {
        let instances = Arc::clone(&instances);
        Arc::new(move |_cfg, _tracks, _playout, _limiter, shared_fanout| {
            let _ = built.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fanout = shared_fanout.unwrap_or_else(|| RingFanout::new(16));
            let runtime = Arc::new(GatedRuntime {
                events: Arc::new(std::sync::Mutex::new(Vec::new())),
                fanout,
                running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stopped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                subscribers: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                stop_gate: None,
                subscribe_gate: None,
                start_event: None,
                subscribe_event: None,
            });
            instances.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(Arc::clone(&runtime));
            runtime as Arc<dyn StationRuntime>
        })
    };
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(builder);

    let first = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    assert_eq!(instances.lock().unwrap()[0].subscribers.load(Ordering::SeqCst), 1);
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    station.on_item_boundary("track-1", 0).await.unwrap();
    assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");
    assert_eq!(
        instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
        1,
        "the fresh runtime inherits the connected listener"
    );
    assert_eq!(
        station.inner.lock().await.runtime_predecessors.len(),
        1,
        "the retired runtime stays reachable while its listener lives"
    );

    drop(first);
    for _ in 0..200 {
        if station.inner.lock().await.runtime_predecessors.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        station.inner.lock().await.runtime_predecessors.len(),
        0,
        "predecessors no joined listener references are pruned on release"
    );
    assert_eq!(
        instances.lock().unwrap()[1].subscribers.load(Ordering::SeqCst),
        0,
        "the seeded subscription leaves with its listener"
    );

    // A second handoff keeps only the runtime the live listener joined.
    let second = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    let joined_runtime = station.current_runtime().await.expect("current runtime");
    station.apply_config(station_config_on_demand(192, RadioFormat::Mp3)).await;
    station.on_item_boundary("track-1", 0).await.unwrap();
    let predecessors = station.inner.lock().await.runtime_predecessors.clone();
    assert_eq!(predecessors.len(), 1, "only the joined runtime stays in the chain");
    assert!(
        Arc::ptr_eq(&predecessors[0], &joined_runtime),
        "the retained predecessor is the runtime the live listener joined"
    );
    drop(second);
    for _ in 0..200 {
        if station.inner.lock().await.runtime_predecessors.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        station.inner.lock().await.runtime_predecessors.len(),
        0,
        "repeated handoffs do not grow the predecessor chain"
    );
}

#[tokio::test]
async fn mid_handoff_reload_installs_fresh_and_keeps_the_pending_rebuild() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    for _ in 0..200 {
        if instances.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");

    station.apply_config(station_config_on_demand(384, RadioFormat::Mp3)).await;
    stop_gate.notify_one();
    boundary.await.unwrap().unwrap();

    let fresh_dyn: Arc<dyn StationRuntime> = instances.lock().unwrap()[1].clone();
    let current = station.current_runtime().await.expect("a runtime stays installed");
    assert!(
        Arc::ptr_eq(&current, &fresh_dyn),
        "a mid-handoff reload must not strand listeners on the stopped old runtime"
    );
    assert!(
        instances.lock().unwrap()[1].running.load(Ordering::SeqCst),
        "the installed fresh runtime keeps playing for connected listeners"
    );
    assert!(station.inner.lock().await.pending_rebuild, "the newer config still waits for the next boundary rebuild");
    assert!(!instances.lock().unwrap()[0].fanout.is_closed(), "the shared fan-out stays open");
    drop(listener);
}

#[tokio::test]
async fn station_stop_waits_for_the_in_flight_handoff() {
    let temp = tempfile::tempdir().expect("tempdir");
    let storage = temp.path().to_string_lossy().into_owned();
    let stop_gate = Arc::new(tokio::sync::Notify::new());
    let instances: Arc<std::sync::Mutex<Vec<Arc<GatedRuntime>>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let station =
        Arc::new(RadioStation::new("test-radio::Jazz".to_string(), station_config_on_demand(192, RadioFormat::Mp3)));
    station.inner.lock().await.builder = Some(gated_builder(Arc::clone(&instances), Arc::clone(&stop_gate)));

    let listener = station.listen_on_tracks(vec![fake_track()], TranscodeLimiter::new(4), &storage).await.unwrap();
    station.apply_config(station_config_on_demand(320, RadioFormat::Mp3)).await;
    let boundary_station = Arc::clone(&station);
    let boundary = tokio::spawn(async move { boundary_station.on_item_boundary("track-1", 0).await });
    for _ in 0..200 {
        if instances.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(instances.lock().unwrap().len(), 2, "the handoff built the fresh runtime");

    let stopping_station = Arc::clone(&station);
    let stopping = tokio::spawn(async move { stopping_station.stop().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !instances.lock().unwrap()[0].fanout.is_closed(),
        "stop must not close the fan-out while the handoff still owns the runtimes"
    );
    assert!(!stopping.is_finished(), "stop waits for the handoff to finish");

    let stop_gate_releaser = Arc::clone(&stop_gate);
    let releaser = tokio::spawn(async move {
        loop {
            stop_gate_releaser.notify_one();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    });

    assert!(
        matches!(boundary.await.unwrap(), Err(SupervisorError::Stopped)),
        "the handoff reports the stop that landed during it"
    );
    stopping.await.unwrap();
    releaser.abort();
    assert!(
        instances.lock().unwrap()[1].stopped.load(Ordering::SeqCst),
        "the fresh runtime is stopped before stop returns"
    );
    drop(listener);
}
