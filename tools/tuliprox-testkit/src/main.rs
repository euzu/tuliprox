use axum::{
    body::Body,
    extract::{Extension, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use bytes::{Bytes, BytesMut};
use clap::{Parser, Subcommand};
use futures::StreamExt;
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fmt::Write,
    net::SocketAddr,
    path::PathBuf,
    process::ExitCode,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch, Mutex},
};
use tuliprox_testkit::{
    bootstrap::{fixture_password, IsolatedFixture},
    config::{ExpectedPlayback, OriginFaultSpec, PostReadAction, RuntimeAssertions, Scenario, TvListenFormat},
    control::{PlaybackRegistry, StartDisposition},
    custom_video::WireMarkerScanner,
    discovery::VirtualIdMap,
    faults::{FaultSchedule, OriginFault, OriginFaultKind},
    frame::{Frame, FrameDecoder, FrameValidator},
    hls::{parse_manifest_url, read_playlist, read_segments},
    observation::TuliproxObserver,
    oracle::{AdmissionOracle, Decision as AdmissionDecision, Request as AdmissionRequest},
    origin_events::{BodyCloseReason, OriginEvent, OriginEventKind, OriginStats, StalkerPortalStats},
    origin_transport::{
        serve_tracked_media_listener, OriginConnectionMeta, OriginLimitMode, OriginPolicy, OriginTracker,
    },
    protocol::{
        AgentId, AgentMessage, Command as ControlCommand, CommandId, Envelope, OriginStreamId, PlaybackEvent,
        PlaybackId, PlaybackOutcome, RejectionReason, RunId, RunLease,
    },
    report::{ReportEvent, RunReport},
    secret::environment,
    transport::{controller_websocket, AgentControlConnection, ControllerState, SharedControllerState},
    RunExit, TestkitError,
};

fn is_rejection_http_status(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    matches!(status, 403 | 429) || ((status == 502 || status == 503) && headers.get("x-tuliprox-rejection").is_some())
}

/// Tuliprox answers a suppressed reentry retry with `204 No Content`: a success status
/// and an empty body. Classify it as an admission rejection so a scenario can assert the
/// quiet termination instead of observing a bare end-of-body.
fn quiet_suppression_outcome(status: u16) -> Option<PlaybackOutcome> {
    (status == 204).then_some(PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(status) })
}

/// Whether the status line and headers alone prove an admission
/// rejection. A plain non-success status (for example a bare 500)
/// does not: only the rejection statuses tuliprox answers with,
/// and the quiet 204 suppression, count as evidence.
fn response_http_admission_evidence(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    quiet_suppression_outcome(status).is_some() || is_rejection_http_status(status, headers)
}

/// How one TV HLS listen answer is judged.
#[derive(Debug, PartialEq, Eq)]
enum TvHlsListenVerdict {
    Rejected,
    Retry,
    Started,
    Failed,
}

/// Whether the answer is a 503 with `Retry-After`.
fn tv_retry_after_evidence(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    status == 503 && headers.contains_key(reqwest::header::RETRY_AFTER)
}

/// Whether a TV TS listen answer proves an admission rejection. The bare
/// 503 with `Retry-After` pair does not: a post-admission watch failure
/// answers it too. Only the rejection evidence counts here.
fn tv_ts_rejection_evidence(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    response_http_admission_evidence(status, headers)
}

/// Whether a TV TS listen answer may retry a listen that expects success:
/// rejection evidence or the 503 with `Retry-After` pair.
fn tv_ts_retry_evidence(status: u16, headers: &reqwest::header::HeaderMap) -> bool {
    tv_ts_rejection_evidence(status, headers) || tv_retry_after_evidence(status, headers)
}

/// Judges one TV HLS listen answer: admission failures answer a
/// manifest without channel segments, and only a playlist with
/// segment lines counts as accepted playback. A 503 with
/// `Retry-After` comes from encoder and watch failures, so it
/// never counts as rejection evidence here; it only retries a
/// listen that expects success. The TS listen judges the same way:
/// TS admission exhaustion carries the rejection marker on top of
/// the pair, so the marker is its rejection evidence.
fn tv_hls_listen_verdict(
    status: u16,
    headers: &reqwest::header::HeaderMap,
    has_segments: bool,
    rejected_expected: bool,
    can_retry: bool,
) -> TvHlsListenVerdict {
    let http_evidence = response_http_admission_evidence(status, headers);
    let success = (200..300).contains(&status);
    let manifest_evidence = success && !has_segments;
    if rejected_expected && (http_evidence || manifest_evidence) {
        return TvHlsListenVerdict::Rejected;
    }
    if !rejected_expected
        && can_retry
        && (http_evidence || manifest_evidence || tv_retry_after_evidence(status, headers))
    {
        return TvHlsListenVerdict::Retry;
    }
    if !rejected_expected && success && has_segments {
        return TvHlsListenVerdict::Started;
    }
    TvHlsListenVerdict::Failed
}

/// Whether the body of a successful response is the admission
/// error stream: the wire marker must name an admission kind.
async fn response_body_shows_admission_rejection(response: reqwest::Response) -> bool {
    let mut scanner = WireMarkerScanner::default();
    let mut stream = response.bytes_stream();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let Ok(Some(Ok(chunk))) = tokio::time::timeout(Duration::from_secs(2), stream.next()).await else {
            return false;
        };
        match scanner.push(&chunk) {
            Ok(Some(kind)) => {
                return matches!(
                    kind,
                    tuliprox_testkit::custom_video::CustomVideoKind::UserConnectionsExhausted
                        | tuliprox_testkit::custom_video::CustomVideoKind::ProviderConnectionsExhausted
                        | tuliprox_testkit::custom_video::CustomVideoKind::LowPriorityPreempted
                        | tuliprox_testkit::custom_video::CustomVideoKind::UserAccountExpired
                );
            }
            Ok(None) => {}
            Err(_) => return false,
        }
    }
    false
}

/// Build the final playback URL for a live channel, dispatching between M3U-discovered URLs and
/// Xtream live endpoint URLs constructed from the virtual ID embedded in the M3U playlist entry.
fn resolve_playback_url(
    endpoint: tuliprox_testkit::config::PlaybackEndpoint,
    channel_protocol: &str,
    base_url: &str,
    username: &str,
    password: &str,
    vids: &VirtualIdMap,
    marker: u32,
) -> Result<String, TestkitError> {
    use tuliprox_testkit::config::PlaybackEndpoint;
    match endpoint {
        PlaybackEndpoint::M3u => Ok(vids.playback_url(marker)?.to_owned()),
        PlaybackEndpoint::Xtream => {
            if channel_protocol != "xtream_ts" {
                return Err(TestkitError::Configuration(format!(
                    "playback_endpoint: xtream requires protocol xtream_ts, got {channel_protocol}"
                )));
            }
            let virtual_id = vids.virtual_id_from_marker(marker)?;
            let username_enc = url::form_urlencoded::byte_serialize(username.as_bytes()).collect::<String>();
            let password_enc = url::form_urlencoded::byte_serialize(password.as_bytes()).collect::<String>();
            Ok(format!("{base_url}/live/{username_enc}/{password_enc}/{virtual_id}.ts"))
        }
    }
}

const PLAYBACK_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const PLAYLIST_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(name = "tuliprox-testkit", version, about = "Tuliprox streaming admission test kit")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve a controllable synthetic live-stream origin.
    Origin {
        #[arg(long, default_value = "127.0.0.1:9910")]
        listen: SocketAddr,
        #[arg(long)]
        control_listen: Option<SocketAddr>,
        #[arg(long, default_value = "local-run")]
        run_id: String,
        #[arg(long, default_value_t = 64_000)]
        bitrate: u32,
        #[arg(long, value_delimiter = ',', default_value = "17")]
        markers: Vec<u32>,
        /// JSON catalog entries (`marker`, `name`, `group`, `tvg_id`) advertised by the
        /// provider M3U; omitted derives `Test channel <marker>`.
        #[arg(long)]
        catalog: Option<String>,
        /// Publish these catalog markers as HLS instead of MPEG-TS.
        #[arg(long, value_delimiter = ',')]
        hls_markers: Vec<u32>,
        /// JSON HLS fault/timing profile; omitted preserves the legacy origin.
        #[arg(long)]
        hls_profile: Option<String>,
        #[arg(long)]
        account_limit: Option<usize>,
        #[arg(long, default_value = "observe_only")]
        limit_mode: String,
        /// Delay before an accepted media connection is counted and served.
        #[arg(long, default_value_t = 0)]
        connect_latency_ms: u64,
        /// Refuse the first `create_link` the emulated Stalker portal receives.
        #[arg(long)]
        stalker_refuse_create_link_once: bool,
        /// Markers whose `create_link` the emulated Stalker portal always refuses.
        #[arg(long, value_delimiter = ',')]
        stalker_refuse_create_link_markers: Vec<u32>,
        #[arg(long)]
        stalker_separate_descriptor_command: bool,
    },
    /// Execute a local, sequential scenario against Tuliprox URLs.
    Controller {
        #[arg(long)]
        scenario: PathBuf,
        #[arg(long, default_value = "testkit-report")]
        report_directory: PathBuf,
        #[arg(long, default_value = "127.0.0.1:9900")]
        agent_listen: SocketAddr,
        #[arg(long)]
        run_id: Option<String>,
    },
    /// Measure first HLS bytes and verify retry/range identity or a terminal body error.
    HlsProbe {
        #[arg(long)]
        url: String,
        #[arg(long, default_value = "local-run")]
        run_id: String,
        #[arg(long, default_value_t = 17)]
        expected_marker: u32,
        #[arg(long)]
        verify_revision: bool,
        #[arg(long)]
        expect_body_error: bool,
        #[arg(long)]
        max_first_byte_millis: Option<u64>,
        #[arg(long)]
        min_prefix_to_eof_millis: Option<u64>,
    },
    /// Read and validate one framed playback URL; useful on a remote listener host.
    Agent {
        #[arg(long)]
        url: String,
        #[arg(long)]
        expected_marker: u32,
        #[arg(long, default_value_t = 5)]
        frames: u64,
        #[arg(long)]
        hls: bool,
        #[arg(long)]
        controller: Option<String>,
        #[arg(long, default_value = "local-agent")]
        agent_id: String,
        #[arg(long, default_value = "local-run")]
        run_id: String,
    },
}

/// One provider-catalog entry: the marker that routes `/live` and the display metadata
/// the provider M3U advertises.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
struct CatalogEntry {
    marker: u32,
    name: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    tvg_id: String,
}

impl CatalogEntry {
    fn default_for(marker: u32) -> Self {
        Self { marker, name: format!("Test channel {marker}"), group: String::new(), tvg_id: format!("test-{marker}") }
    }
}

/// The catalog the origin advertises. An explicit JSON catalog declares the markers; otherwise
/// every `--markers` entry gets the legacy `Test channel <marker>` shape. An empty catalog is a
/// valid origin without live channels (a VOD-only scenario declares `channels: {}`).
fn parse_catalog(json: Option<&str>, markers: &mut Vec<u32>) -> Result<Vec<CatalogEntry>, TestkitError> {
    let Some(json) = json else {
        markers.sort_unstable();
        markers.dedup();
        return Ok(markers.iter().copied().map(CatalogEntry::default_for).collect());
    };
    let catalog: Vec<CatalogEntry> = serde_json::from_str(json)
        .map_err(|error| TestkitError::Configuration(format!("origin catalog is not valid JSON: {error}")))?;
    let mut declared: Vec<u32> = catalog.iter().map(|entry| entry.marker).collect();
    declared.sort_unstable();
    declared.dedup();
    markers.clone_from(&declared);
    Ok(catalog)
}

#[derive(Clone)]
struct OriginState {
    run_id: RunId,
    bitrate: u32,
    markers: Arc<Vec<u32>>,
    catalog: Arc<Vec<CatalogEntry>>,
    hls_markers: Arc<HashSet<u32>>,
    hls_profile: Option<Arc<tuliprox_testkit::hls_probe::HlsOriginProfile>>,
    stream_counter: Arc<Mutex<u64>>,
    observations: Arc<Mutex<Vec<OriginObservation>>>,
    faults: Arc<Mutex<FaultSchedule>>,
    hls_sequences: Arc<Mutex<HashMap<u32, u64>>>,
    hls_frozen_sequences: Arc<Mutex<HashMap<(String, u32), u64>>>,
    /// Wall-clock reference for a realtime HLS window; shared by every clone of the state.
    origin_started: Instant,
    stalker: Arc<Mutex<StalkerPortal>>,
    tracker: OriginTracker,
}

/// The emulated Ministra portal: its identity-independent script plus what it was asked for.
///
/// The fixture portal accepts any MAC (the input's device identity is not validated), offers
/// every marker of the run as a live channel, and answers `create_link` with the fixture's own
/// stream URL — a loopback destination, which the SUT's Stalker destination guard then refuses.
/// That refusal is part of the contract under test, not an accident: a portal-supplied URL must
/// never make the proxy talk to a private destination.
struct StalkerPortal {
    stats: StalkerPortalStats,
    refuse_once: bool,
    refuse_once_armed: bool,
    /// Set when a configured refusal makes the portal treat the SUT's current session as
    /// stale: every `create_link` is refused until a new handshake arrives, which is how a
    /// portal that invalidated the session out of band behaves. A refusal that only hit one
    /// endpoint candidate would be recovered by the endpoint fallback instead of exercising
    /// the session recovery this fixture exists for.
    stale_session: bool,
    refuse_markers: Vec<u32>,
    command_layout: StalkerCommandLayout,
}

#[derive(Clone, Copy)]
enum StalkerCommandLayout {
    Shared,
    Separate,
}

impl StalkerPortal {
    fn new(refuse_once: bool, refuse_markers: Vec<u32>, separate_descriptor_command: bool) -> Self {
        Self {
            stats: StalkerPortalStats::default(),
            refuse_once,
            refuse_once_armed: refuse_once,
            stale_session: false,
            refuse_markers,
            command_layout: if separate_descriptor_command {
                StalkerCommandLayout::Separate
            } else {
                StalkerCommandLayout::Shared
            },
        }
    }

    fn reset(&mut self) {
        self.stats = StalkerPortalStats::default();
        self.refuse_once_armed = self.refuse_once;
        self.stale_session = false;
    }

    /// A handshake replaces the session, so a stale one becomes usable again.
    fn note_handshake(&mut self) {
        self.stats.handshakes += 1;
        self.stale_session = false;
    }

    /// Whether this `create_link` is answered with a stale-session body instead of a URL.
    ///
    /// A marker listed in `refuse_create_link_markers` is refused every time; the
    /// `refuse_create_link_once` switch makes the session stale for the first resolution that
    /// would otherwise succeed, so a scenario can let one channel fail for good and still test
    /// the session recovery.
    fn refuses(&mut self, marker: u32) -> bool {
        let always = self.refuse_markers.contains(&marker);
        if !always && self.refuse_once_armed {
            self.refuse_once_armed = false;
            self.stale_session = true;
        }
        if !always && !self.stale_session {
            return false;
        }
        self.stats.token_refusals += 1;
        true
    }

    fn record_resolution(&mut self, marker: u32, command_source: Option<&str>) {
        if !self.stats.resolved_markers.contains(&marker) {
            self.stats.resolved_markers.push(marker);
            self.stats.resolved_markers.sort_unstable();
        }
        let markers = match command_source {
            Some("descriptor") => Some(&mut self.stats.resolved_descriptor_markers),
            Some("raw") => Some(&mut self.stats.resolved_raw_command_markers),
            _ => None,
        };
        if let Some(markers) = markers {
            if !markers.contains(&marker) {
                markers.push(marker);
                markers.sort_unstable();
            }
        }
    }
}

#[derive(Clone, Serialize)]
struct OriginObservation {
    origin_stream_id: String,
    channel_marker: u32,
    frames_emitted: u64,
    bytes_emitted: u64,
}

#[derive(Serialize)]
struct OriginInstance {
    run_id: String,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(exit) => exit.into(),
        Err(error) => {
            eprintln!("{error}");
            match error {
                TestkitError::Configuration(_) => RunExit::Invalid.into(),
                TestkitError::Protocol(_) | TestkitError::Io(_) | TestkitError::Http(_) => RunExit::Inconclusive.into(),
            }
        }
    }
}

fn parse_limit_mode(value: &str) -> OriginLimitMode {
    match value {
        "reject_new" => OriginLimitMode::RejectNew,
        "evict_oldest" => OriginLimitMode::EvictOldest,
        _ => OriginLimitMode::ObserveOnly,
    }
}

fn parse_hls_profile(
    value: Option<&str>,
) -> Result<Option<Arc<tuliprox_testkit::hls_probe::HlsOriginProfile>>, TestkitError> {
    value
        .map(|value| {
            let profile: tuliprox_testkit::hls_probe::HlsOriginProfile =
                serde_json::from_str(value).map_err(|error| TestkitError::Configuration(error.to_string()))?;
            profile.validate()?;
            Ok(Arc::new(profile))
        })
        .transpose()
}

#[allow(clippy::too_many_lines)]
async fn run(cli: Cli) -> Result<RunExit, TestkitError> {
    match cli.command {
        Command::Origin {
            listen,
            control_listen,
            run_id,
            bitrate,
            mut markers,
            catalog,
            hls_markers,
            hls_profile,
            account_limit,
            limit_mode,
            connect_latency_ms,
            stalker_refuse_create_link_once,
            stalker_refuse_create_link_markers,
            stalker_separate_descriptor_command,
        } => {
            markers.sort_unstable();
            markers.dedup();
            if markers.is_empty() {
                return Err(TestkitError::Configuration("origin requires at least one channel marker".to_owned()));
            }
            let catalog = parse_catalog(catalog.as_deref(), &mut markers)?;
            let hls_profile = parse_hls_profile(hls_profile.as_deref())?;
            let policy = OriginPolicy { account_limit, limit_mode: parse_limit_mode(&limit_mode), connect_latency_ms };
            let tracker = OriginTracker::new(&run_id, policy);
            serve_origin(
                listen,
                control_listen,
                OriginState {
                    run_id: RunId::new(run_id),
                    bitrate,
                    markers: Arc::new(markers),
                    catalog: Arc::new(catalog),
                    hls_markers: Arc::new(hls_markers.into_iter().collect()),
                    hls_profile,
                    stream_counter: Arc::new(Mutex::new(0)),
                    observations: Arc::new(Mutex::new(Vec::new())),
                    faults: Arc::new(Mutex::new(FaultSchedule::default())),
                    hls_sequences: Arc::new(Mutex::new(HashMap::new())),
                    hls_frozen_sequences: Arc::new(Mutex::new(HashMap::new())),
                    origin_started: Instant::now(),
                    stalker: Arc::new(Mutex::new(StalkerPortal::new(
                        stalker_refuse_create_link_once,
                        stalker_refuse_create_link_markers,
                        stalker_separate_descriptor_command,
                    ))),
                    tracker,
                },
            )
            .await
        }
        Command::HlsProbe {
            url,
            run_id,
            expected_marker,
            verify_revision,
            expect_body_error,
            max_first_byte_millis,
            min_prefix_to_eof_millis,
        } => {
            let options = tuliprox_testkit::hls_probe::ProbeOptions {
                verify_revision,
                expect_body_error,
                max_first_byte_millis,
                min_prefix_to_eof_millis,
            };
            let result =
                tuliprox_testkit::hls_probe::probe(&url, &RunId::new(run_id), expected_marker, &options).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&result).map_err(|error| TestkitError::Protocol(error.to_string()))?
            );
            Ok(RunExit::Passed)
        }
        Command::Agent { url, expected_marker, frames, hls, controller, agent_id, run_id } => {
            if let Some(controller) = controller {
                return run_controlled_agent(&controller, AgentId::new(agent_id), RunId::new(run_id)).await;
            }
            if hls {
                match read_segments(&url, &RunId::new(run_id), expected_marker, frames, &BTreeMap::new()).await {
                    Ok(received) => {
                        println!("received {received} valid HLS frames for marker {expected_marker}");
                        Ok(RunExit::Passed)
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        Ok(RunExit::Failed)
                    }
                }
            } else {
                let outcome = run_agent(&url, &RunId::new(run_id), expected_marker, frames, &BTreeMap::new()).await?;
                Ok(if outcome.is_streaming() { RunExit::Passed } else { RunExit::Failed })
            }
        }
        Command::Controller { scenario, report_directory, agent_listen, run_id } => {
            run_controller(&scenario, &report_directory, agent_listen, run_id.as_deref()).await
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_controlled_agent(controller: &str, agent_id: AgentId, run_id: RunId) -> Result<RunExit, TestkitError> {
    let hello = Envelope {
        schema_version: 1,
        run_id: run_id.clone(),
        run_generation: 1,
        message_id: "agent-hello".to_owned(),
        agent_id: agent_id.clone(),
        agent_boot_id: "agent-boot".to_owned(),
        source_sequence: 1,
        caused_by_command_id: None,
        local_elapsed_nanos: 0,
        payload: AgentMessage::Hello {
            hostname: "remote-agent".to_owned(),
            supported_protocols: vec!["xtream_ts".to_owned(), "hls".to_owned()],
            maximum_listeners: 1,
        },
    };
    let mut connection = AgentControlConnection::connect(controller, hello).await?;
    connection
        .send_event(Envelope {
            schema_version: 1,
            run_id: run_id.clone(),
            run_generation: 1,
            message_id: "agent-ready".to_owned(),
            agent_id: agent_id.clone(),
            agent_boot_id: "agent-boot".to_owned(),
            source_sequence: 2,
            caused_by_command_id: None,
            local_elapsed_nanos: 0,
            payload: AgentMessage::Ready,
        })
        .await?;
    let mut sequence = 3;
    let mut lease = RunLease::new(1, Duration::from_secs(15));
    let mut active: HashMap<String, oneshot::Sender<()>> = HashMap::new();
    let (term_tx, mut term_rx) = tokio::sync::mpsc::channel::<(PlaybackId, PlaybackOutcome)>(64);
    let mut pending_stops: HashMap<String, Option<tuliprox_testkit::protocol::CommandId>> = HashMap::new();
    let mut playback_registry = PlaybackRegistry::default();
    let mut heartbeats = tokio::time::interval(Duration::from_secs(5));
    heartbeats.tick().await;
    loop {
        let command = tokio::select! {
            Some((playback_id, outcome)) = term_rx.recv() => {
                active.remove(&playback_id.0);
                let caused_by = pending_stops.remove(&playback_id.0).flatten();
                send_agent_event(
                    &connection,
                    &run_id,
                    &agent_id,
                    &mut sequence,
                    caused_by,
                    PlaybackEvent::Terminal {
                        playback_id,
                        outcome: outcome.to_string(),
                        typed_outcome: Some(outcome),
                    },
                )
                .await?;
                continue;
            }
            command = connection.next_command() => command?,
            _ = heartbeats.tick() => {
                connection.send_event(Envelope {
                    schema_version: 1,
                    run_id: run_id.clone(),
                    run_generation: 1,
                    message_id: format!("heartbeat-{sequence}"),
                    agent_id: agent_id.clone(),
                    agent_boot_id: "agent-boot".to_owned(),
                    source_sequence: sequence,
                    caused_by_command_id: None,
                    local_elapsed_nanos: 0,
                    payload: AgentMessage::Heartbeat,
                }).await?;
                sequence = sequence.saturating_add(1);
                continue;
            }
            () = tokio::time::sleep_until(lease.deadline()) => {
                release_active_playbacks(&mut active);
                send_agent_event(
                    &connection,
                    &run_id,
                    &agent_id,
                    &mut sequence,
                    None,
                    PlaybackEvent::LeaseExpired,
                ).await?;
                return Ok(RunExit::Inconclusive);
            }
        };
        let Some(command) = command else {
            release_active_playbacks(&mut active);
            return Ok(RunExit::Inconclusive);
        };
        if lease.expired() {
            release_active_playbacks(&mut active);
            return Ok(RunExit::Inconclusive);
        }
        if command.run_id != run_id || command.run_generation != 1 {
            return Err(TestkitError::Protocol("controller sent a stale or foreign command".to_owned()));
        }
        let caused_by = command.caused_by_command_id.clone();
        let command_id = caused_by.clone().unwrap_or_else(|| CommandId::new(command.message_id.clone()));
        match command.payload {
            ControlCommand::StartPlayback {
                playback_id,
                url,
                headers,
                expected_run_id,
                expected_marker,
                required_frames,
            } => {
                let fingerprint = playback_start_fingerprint(&url, &headers);
                match playback_registry.register_start(run_id.clone(), 1, playback_id.clone(), fingerprint)? {
                    StartDisposition::Replay => {
                        send_agent_event(
                            &connection,
                            &run_id,
                            &agent_id,
                            &mut sequence,
                            caused_by,
                            PlaybackEvent::CommandAccepted { command_id },
                        )
                        .await?;
                        continue;
                    }
                    StartDisposition::New => {}
                }
                let target_run_id = expected_run_id.unwrap_or_else(|| run_id.clone());
                let marker = expected_marker.map_or_else(|| marker_from_url(&url), Ok)?;
                let frames = required_frames.unwrap_or(5);
                send_agent_event(
                    &connection,
                    &run_id,
                    &agent_id,
                    &mut sequence,
                    caused_by.clone(),
                    PlaybackEvent::CommandAccepted { command_id },
                )
                .await?;
                match start_held_playback(playback_id.0.clone(), &target_run_id, &url, marker, frames, &headers, None)
                    .await?
                {
                    Ok(held) => {
                        let term_tx_clone = term_tx.clone();
                        let p_id = playback_id.clone();
                        tokio::spawn(async move {
                            let outcome = match held.task.await {
                                Ok(Ok(outcome)) => outcome,
                                Ok(Err(err)) => PlaybackOutcome::InfrastructureError { message: err.to_string() },
                                Err(join_err) => PlaybackOutcome::InfrastructureError { message: join_err.to_string() },
                            };
                            let _ = term_tx_clone.send((p_id, outcome)).await;
                        });
                        active.insert(playback_id.0.clone(), held.release);
                        send_agent_event(
                            &connection,
                            &run_id,
                            &agent_id,
                            &mut sequence,
                            caused_by,
                            PlaybackEvent::FirstValidFrame { playback_id, sequence: 0 },
                        )
                        .await?;
                    }
                    Err(outcome) => {
                        send_agent_event(
                            &connection,
                            &run_id,
                            &agent_id,
                            &mut sequence,
                            caused_by,
                            PlaybackEvent::Terminal {
                                playback_id,
                                outcome: outcome.to_string(),
                                typed_outcome: Some(outcome),
                            },
                        )
                        .await?;
                    }
                }
            }
            ControlCommand::StopAll => {
                release_active_playbacks(&mut active);
                return Ok(RunExit::Passed);
            }
            ControlCommand::StopPlayback { playback_id } => {
                if !playback_registry.stop(&run_id, 1, &playback_id) {
                    send_agent_event(
                        &connection,
                        &run_id,
                        &agent_id,
                        &mut sequence,
                        caused_by,
                        PlaybackEvent::Terminal {
                            playback_id,
                            outcome: "protocol_rejected".to_owned(),
                            typed_outcome: Some(PlaybackOutcome::InfrastructureError {
                                message: "protocol_rejected".to_owned(),
                            }),
                        },
                    )
                    .await?;
                    continue;
                }
                if let Some(release) = active.remove(&playback_id.0) {
                    pending_stops.insert(playback_id.0.clone(), caused_by);
                    let _ = release.send(());
                } else {
                    send_agent_event(
                        &connection,
                        &run_id,
                        &agent_id,
                        &mut sequence,
                        caused_by,
                        PlaybackEvent::Terminal {
                            playback_id,
                            outcome: "cancelled".to_owned(),
                            typed_outcome: Some(PlaybackOutcome::ExplicitStop),
                        },
                    )
                    .await?;
                }
            }
            ControlCommand::ConfigureRun { lease_millis } | ControlCommand::RenewRunLease { lease_millis } => {
                lease.renew(1, Duration::from_millis(lease_millis.max(1)))?;
            }
        }
    }
}

fn playback_start_fingerprint(url: &str, headers: &BTreeMap<String, String>) -> String {
    let mut source = String::with_capacity(url.len().saturating_add(headers.len().saturating_mul(32)));
    source.push_str(url);
    for (name, value) in headers {
        source.push('\n');
        source.push_str(name);
        source.push(':');
        source.push_str(value);
    }
    blake3::hash(source.as_bytes()).to_hex().to_string()
}

fn release_active_playbacks(active: &mut HashMap<String, oneshot::Sender<()>>) {
    for (_, release) in active.drain() {
        let _ = release.send(());
    }
}

async fn send_agent_event(
    connection: &AgentControlConnection,
    run_id: &RunId,
    agent_id: &AgentId,
    sequence: &mut u64,
    caused_by_command_id: Option<tuliprox_testkit::protocol::CommandId>,
    event: PlaybackEvent,
) -> Result<(), TestkitError> {
    connection
        .send_event(Envelope {
            schema_version: 1,
            run_id: run_id.clone(),
            run_generation: 1,
            message_id: format!("event-{sequence}"),
            agent_id: agent_id.clone(),
            agent_boot_id: "agent-boot".to_owned(),
            source_sequence: *sequence,
            caused_by_command_id,
            local_elapsed_nanos: 0,
            payload: AgentMessage::Event { event },
        })
        .await?;
    *sequence = sequence.saturating_add(1);
    Ok(())
}

struct BodyDropGuard {
    conn_id: u64,
    req_id: u64,
    tracker: OriginTracker,
    bytes_emitted: Arc<AtomicU64>,
    start_time: Instant,
    closed: Arc<AtomicBool>,
    evicted: Arc<AtomicBool>,
}

impl Drop for BodyDropGuard {
    fn drop(&mut self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let conn_id = self.conn_id;
            let req_id = self.req_id;
            let tracker = self.tracker.clone();
            let bytes = self.bytes_emitted.load(Ordering::Relaxed);
            let duration_ms = u64::try_from(self.start_time.elapsed().as_millis()).unwrap_or(u64::MAX);
            let reason = if self.evicted.load(Ordering::Relaxed) {
                BodyCloseReason::Evicted
            } else {
                BodyCloseReason::ClientDisconnected
            };
            tokio::spawn(async move {
                tracker.on_body_closed(conn_id, req_id, bytes, duration_ms, reason).await;
            });
        }
    }
}

async fn serve_origin(
    media_listen: SocketAddr,
    control_listen: Option<SocketAddr>,
    state: OriginState,
) -> Result<RunExit, TestkitError> {
    let media_listener = TcpListener::bind(media_listen).await?;
    let media_app = Router::new()
        .route("/catalog/input.m3u", get(catalog))
        .route("/stalker_portal/server/load.php", get(stalker_load))
        .route("/stalker_portal/portal.php", get(stalker_load))
        .route("/stalker_portal/c/", get(stalker_load))
        .route("/live/{*stream}", get(live))
        .route("/hls/{*resource}", get(hls))
        .route("/vod/{*object}", get(vod).head(vod_head))
        .with_state(state.clone());

    let control_app = Router::new()
        .route("/health", get(|| async { StatusCode::NO_CONTENT }))
        .route("/v1/instance", get(origin_instance))
        .route("/v1/runs/{run_id}/reset", post(reset_origin_run))
        .route("/v1/runs/{run_id}/connections", get(origin_connections))
        .route("/v1/runs/{run_id}/events", get(origin_events))
        .route("/v1/runs/{run_id}/stats", get(origin_stats))
        .route("/v1/runs/{run_id}/stalker", get(stalker_stats))
        .route("/v1/runs/{run_id}/faults/{fault_id}", put(set_fault).delete(clear_fault))
        .with_state(state.clone());

    let control_addr = control_listen.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
    let control_listener = TcpListener::bind(control_addr).await?;
    let control_task = tokio::spawn(async move {
        let _ = axum::serve(control_listener, control_app).await;
    });

    let tracker = state.tracker.clone();
    let media_res = serve_tracked_media_listener(media_listener, media_app, tracker).await;

    control_task.abort();
    media_res.map_err(TestkitError::Io)?;
    Ok(RunExit::Passed)
}

/// `failover_member` shapes the catalog for a failover-group member input: no VOD entries, so a
/// playlist merging several inputs of this origin does not carry each movie once per input,
/// and a stable `xui-id` per channel, because HLS entry URLs have no numeric id a member
/// reference (input name plus provider stream id) could use.
fn catalog_m3u(
    state: &OriginState,
    host: &str,
    account: Option<&str>,
    failover_member: bool,
    group_title: Option<&str>,
) -> String {
    let account_query = account.map_or_else(String::new, |account| format!("&token={account}"));
    let mut catalog = String::from("#EXTM3U\n");
    for entry in state.catalog.iter() {
        let marker = entry.marker;
        let member_id = if failover_member { format!(" xui-id=\"{marker}\"") } else { String::new() };
        let group = group_title.or((!entry.group.is_empty()).then_some(entry.group.as_str()));
        let group_attr = group.map_or_else(String::new, |g| format!(" group-title=\"{g}\""));
        let tvg_id = if entry.tvg_id.is_empty() { format!("test-{marker}") } else { entry.tvg_id.clone() };
        let _ = writeln!(catalog, "#EXTINF:-1 tvg-id=\"{tvg_id}\"{member_id}{group_attr},{}", entry.name);
        let path = if state.hls_markers.contains(&marker) {
            format!("hls/{marker}/index.m3u8")
        } else {
            format!("live/{marker}.ts")
        };
        let _ = writeln!(catalog, "http://{host}/{path}?run={}{}", state.run_id.0, account_query);
    }
    if failover_member {
        return catalog;
    }
    let _ = writeln!(catalog, "#EXTINF:-1 tvg-id=\"test-vod-movie.mkv\" tvg-type=\"movie\",Test Movie");
    let _ = writeln!(catalog, "http://{host}/vod/movie.mkv?run={}{}", state.run_id.0, account_query);
    let _ = writeln!(
        catalog,
        "#EXTINF:0 tvg-id=\"test-vod-episode.mkv\" tvg-type=\"series\" group-title=\"Test Series\",Test Series S01E01"
    );
    let _ = writeln!(catalog, "http://{host}/vod/episode.mkv?run={}{}", state.run_id.0, account_query);
    catalog
}

fn origin_account(query: &HashMap<String, String>) -> Option<&str> {
    query.get("account").or_else(|| query.get("token")).map(String::as_str)
}

/// The emulated Ministra/Stalker portal endpoint.
///
/// Answers the actions the SUT's catalog import and playback resolution use: the STB
/// handshake/profile pair, the live genres and ordered list, and `create_link`. Everything
/// else gets an empty `js` object, which is what a portal answers for an action it does not
/// implement. The portal is deliberately stateless apart from its request counters — the
/// SUT is expected to carry the session itself.
async fn stalker_load(
    State(state): State<OriginState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let action = query.get("action").map_or("", String::as_str);
    let portal_type = query.get("type").map_or("", String::as_str);
    let host = headers.get(header::HOST).and_then(|value| value.to_str().ok()).unwrap_or("127.0.0.1");
    match (portal_type, action) {
        ("stb", "handshake") => {
            let mut portal = state.stalker.lock().await;
            portal.note_handshake();
            let token = format!("testkit-token-{}", portal.stats.handshakes);
            drop(portal);
            Json(json!({ "js": { "token": token, "random": "testkit" } })).into_response()
        }
        ("stb", "get_profile") => {
            Json(json!({ "js": { "id": "testkit", "status": 1, "max_connections": 8, "phone": "0000000000" } }))
                .into_response()
        }
        ("itv", "get_genres") => Json(json!({ "js": [{ "id": "1", "title": "Testkit Live" }] })).into_response(),
        // The fixture portal serves live channels only: VOD and series answer an empty, valid
        // collection so the catalog refresh completes those clusters instead of pausing on a
        // response it cannot parse.
        ("vod" | "series", "get_genres") => Json(json!({ "js": [] })).into_response(),
        ("vod" | "series", "get_ordered_list") => Json(json!({
            "js": { "total_items": 0, "max_page_items": 0, "data": [] }
        }))
        .into_response(),
        ("itv", "get_ordered_list") => {
            let separate_descriptor_command =
                matches!(state.stalker.lock().await.command_layout, StalkerCommandLayout::Separate);
            let channels = state
                .markers
                .iter()
                .map(|marker| {
                    let mut channel = json!({
                        "id": marker.to_string(),
                        "name": format!("Test channel {marker}"),
                        "number": marker.to_string(),
                        "category_id": "1",
                        "epg_channel_id": format!("test-{marker}"),
                        "cmd": format!("ffmpeg http://{host}/ch/{marker}"),
                        "logo": format!("http://{host}/logo/{marker}.png"),
                        "tv_archive": 0,
                    });
                    if separate_descriptor_command {
                        channel["cmd"] = json!(format!("ffmpeg http://{host}/raw/{marker}"));
                        channel["cmd_1"] = json!(format!("ffmpeg http://{host}/descriptor/{marker}"));
                    }
                    channel
                })
                .collect::<Vec<_>>();
            let count = channels.len();
            Json(json!({
                "js": { "total_items": count, "max_page_items": count, "data": channels }
            }))
            .into_response()
        }
        ("itv", "create_link") => {
            let command = query.get("cmd");
            let Some(marker) = command
                .and_then(|cmd| cmd.split('?').next())
                .and_then(|cmd| cmd.trim_end_matches('/').rsplit('/').next())
                .and_then(|segment| segment.parse::<u32>().ok())
                .filter(|marker| state.markers.contains(marker))
            else {
                return Json(json!({ "js": { "error": "unknown cmd" } })).into_response();
            };
            let mut portal = state.stalker.lock().await;
            portal.stats.create_links += 1;
            if portal.refuses(marker) {
                drop(portal);
                // A stale session: Ministra reports it inside a `200 OK` body.
                return Json(json!({ "code": 44, "text": "Authorization failed" })).into_response();
            }
            let command_source = command.and_then(|cmd| cmd.trim_end_matches('/').rsplit('/').nth(1));
            portal.record_resolution(marker, command_source);
            drop(portal);
            let url = format!("http://{host}/live/{marker}.ts?run={}", state.run_id.0);
            let cmd = BASE64.encode(format!("ffmpeg {url}"));
            Json(json!({ "js": { "id": marker.to_string(), "cmd": cmd, "error": "" } })).into_response()
        }
        _ => Json(json!({ "js": {} })).into_response(),
    }
}

async fn catalog(
    State(state): State<OriginState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let host = headers.get(header::HOST).and_then(|value| value.to_str().ok()).unwrap_or("127.0.0.1");
    let failover_member = query.get("failover_member").is_some_and(|value| value == "true");
    let group_title = query.get("group_title").map(String::as_str);
    (
        [(header::CONNECTION, "close")],
        catalog_m3u(&state, host, query.get("account").map(String::as_str), failover_member, group_title),
    )
}

struct LiveStreamState {
    ticker: tokio::time::Interval,
    evict_rx: oneshot::Receiver<()>,
    evicted_flag: Arc<AtomicBool>,
    run_id: RunId,
    stream_id: OriginStreamId,
    marker: u32,
    index: u64,
    observations: Arc<Mutex<Vec<OriginObservation>>>,
    observed_stream_id: String,
    bytes_emitted: Arc<AtomicU64>,
    _guard: Arc<BodyDropGuard>,
}

#[allow(clippy::too_many_lines)]
async fn live(
    Path(stream): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<OriginState>,
    meta: Option<Extension<OriginConnectionMeta>>,
    headers: HeaderMap,
) -> Response {
    if query.get("run") != Some(&state.run_id.0) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Ok(marker) = stream.strip_suffix(".ts").unwrap_or(&stream).parse::<u32>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !state.markers.contains(&marker) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if matches!(state.faults.lock().await.take("close-before-first-byte"), Some(OriginFault::CloseBeforeFirstByte)) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let conn_id = meta.as_ref().map_or(0, |m| m.conn_id);
    let range_str = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let ua = headers.get(header::USER_AGENT).and_then(|v| v.to_str().ok());
    let req_res = state
        .tracker
        .on_request_started(conn_id, "GET", &format!("/live/{stream}"), range_str, ua, origin_account(&query))
        .await;

    let req_id = match req_res {
        Ok(id) => id,
        Err((_id, status)) => {
            return StatusCode::from_u16(status).unwrap_or(StatusCode::TOO_MANY_REQUESTS).into_response()
        }
    };

    let mut counter = state.stream_counter.lock().await;
    *counter += 1;
    let stream_id = OriginStreamId::new(format!("origin-{}", *counter));
    drop(counter);
    state.observations.lock().await.push(OriginObservation {
        origin_stream_id: stream_id.0.clone(),
        channel_marker: marker,
        frames_emitted: 0,
        bytes_emitted: 0,
    });

    let evict_rx = state.tracker.on_body_started(conn_id, req_id, None).await;

    let run_id = state.run_id.clone();
    let bitrate = state.bitrate;
    let mut sample = BytesMut::new();
    if Frame::synthetic(&run_id, &stream_id, marker, 0).encode(&mut sample).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let bits = u128::try_from(sample.len()).unwrap_or(u128::MAX).saturating_mul(8);
    let nanos = bits.saturating_mul(1_000_000_000).checked_div(u128::from(bitrate.max(1))).unwrap_or(1);
    let interval = Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX).max(1));
    let observations = state.observations.clone();
    let observed_stream_id = stream_id.0.clone();

    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let evicted = Arc::new(AtomicBool::new(false));
    let guard = Arc::new(BodyDropGuard {
        conn_id,
        req_id,
        tracker: state.tracker.clone(),
        bytes_emitted: bytes_emitted.clone(),
        start_time: Instant::now(),
        closed: closed.clone(),
        evicted: evicted.clone(),
    });

    let evicted_flag = evicted.clone();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let stream_state = LiveStreamState {
        ticker,
        evict_rx,
        evicted_flag,
        run_id,
        stream_id,
        marker,
        index: 0,
        observations,
        observed_stream_id,
        bytes_emitted,
        _guard: guard,
    };

    let body = futures::stream::unfold(stream_state, |mut state| async move {
        tokio::select! {
            biased;
            res = &mut state.evict_rx => {
                if res.is_ok() {
                    state.evicted_flag.store(true, Ordering::Release);
                }
                None
            }
            _ = state.ticker.tick() => {
                let frame = Frame::synthetic(&state.run_id, &state.stream_id, state.marker, state.index);
                state.index = state.index.saturating_add(1);
                let mut encoded = BytesMut::new();
                if frame.encode(&mut encoded).is_err() {
                    return None;
                }
                let bytes = encoded.len() as u64;
                state.bytes_emitted.fetch_add(bytes, Ordering::Relaxed);
                if let Some(observation) = state.observations
                    .lock()
                    .await
                    .iter_mut()
                    .find(|observation| observation.origin_stream_id == state.observed_stream_id)
                {
                    observation.frames_emitted = observation.frames_emitted.saturating_add(1);
                    observation.bytes_emitted = observation.bytes_emitted.saturating_add(bytes);
                }
                Some((Ok::<_, std::convert::Infallible>(encoded.freeze()), state))
            }
        }
    });
    let mut response = Response::new(Body::from_stream(body));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
    if let Ok(value) = HeaderValue::from_str(&bitrate.to_string()) {
        response.headers_mut().insert("x-tpx-test-bitrate", value);
    }
    response
}

async fn origin_connections(Path(run_id): Path<String>, State(state): State<OriginState>) -> Response {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(state.observations.lock().await.clone()).into_response()
}

async fn origin_events(Path(run_id): Path<String>, State(state): State<OriginState>) -> Response {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(state.tracker.events().await).into_response()
}

async fn origin_stats(Path(run_id): Path<String>, State(state): State<OriginState>) -> Response {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(state.tracker.stats().await).into_response()
}

async fn stalker_stats(Path(run_id): Path<String>, State(state): State<OriginState>) -> Response {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND.into_response();
    }
    Json(state.stalker.lock().await.stats.clone()).into_response()
}

async fn origin_instance(State(state): State<OriginState>) -> Json<OriginInstance> {
    Json(OriginInstance { run_id: state.run_id.0.clone() })
}

async fn reset_origin_run(Path(run_id): Path<String>, State(state): State<OriginState>) -> StatusCode {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND;
    }
    *state.stream_counter.lock().await = 0;
    state.hls_sequences.lock().await.clear();
    state.hls_frozen_sequences.lock().await.clear();
    state.observations.lock().await.clear();
    state.stalker.lock().await.reset();
    state.tracker.reset().await;
    StatusCode::NO_CONTENT
}

async fn set_fault(
    Path((run_id, fault_id)): Path<(String, String)>,
    State(state): State<OriginState>,
    body: Option<Json<OriginFaultSpec>>,
) -> StatusCode {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND;
    }
    let fault = if fault_id == "close-before-first-byte" {
        OriginFault::CloseBeforeFirstByte
    } else if let Some(Json(spec)) = body {
        match OriginFault::from_parts(spec.kind, spec.account, spec.status, spec.bytes_per_second) {
            Ok(fault) => fault,
            Err(_) => return StatusCode::BAD_REQUEST,
        }
    } else {
        return StatusCode::BAD_REQUEST;
    };
    match state.faults.lock().await.insert(fault_id, fault) {
        Ok(()) => StatusCode::NO_CONTENT,
        Err(_) => StatusCode::CONFLICT,
    }
}

async fn clear_fault(Path((run_id, fault_id)): Path<(String, String)>, State(state): State<OriginState>) -> StatusCode {
    if run_id != state.run_id.0 {
        return StatusCode::NOT_FOUND;
    }
    let mut faults = state.faults.lock().await;
    let Ok(fault) = faults.clear(&fault_id) else {
        return StatusCode::NOT_FOUND;
    };
    // A later freeze of this account starts from the live sequence, not from the cleared freeze.
    if let OriginFault::HlsManifestFreeze { account } = fault {
        if !faults.is_manifest_frozen_for(&account) {
            state.hls_frozen_sequences.lock().await.retain(|(frozen_account, _), _| *frozen_account != account);
        }
    }
    StatusCode::NO_CONTENT
}

fn fault_status_response(status: u16) -> Response {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR).into_response()
}

async fn hls_guarded_response(
    payload: Bytes,
    content_type: &'static str,
    conn_id: u64,
    req_id: u64,
    tracker: &OriginTracker,
) -> Response {
    let length = payload.len() as u64;
    let _evict_rx = tracker.on_body_started(conn_id, req_id, Some(length)).await;
    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let evicted = Arc::new(AtomicBool::new(false));
    let guard = Arc::new(BodyDropGuard {
        conn_id,
        req_id,
        tracker: tracker.clone(),
        bytes_emitted: bytes_emitted.clone(),
        start_time: Instant::now(),
        closed: closed.clone(),
        evicted: evicted.clone(),
    });
    let bytes_tracker = bytes_emitted;
    let stream =
        futures::stream::once(futures::future::ready(Ok::<_, std::convert::Infallible>(payload))).map(move |item| {
            let _keep_guard = &guard;
            if let Ok(chunk) = &item {
                bytes_tracker.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            item
        });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    response
}

/// Like [`hls_guarded_response`], but paces the body out in small chunks so a segment takes
/// `payload.len() / bytes_per_second` seconds to deliver. The `Content-Length` is kept intact unless
/// `unknown_length` is set.
async fn slow_hls_guarded_response(
    payload: Bytes,
    content_type: &'static str,
    conn_id: u64,
    req_id: u64,
    tracker: &OriginTracker,
    bytes_per_second: u64,
    unknown_length: bool,
) -> Response {
    const SLOW_BODY_CHUNK_BYTES: usize = 512;

    let length = payload.len() as u64;
    let _evict_rx = tracker.on_body_started(conn_id, req_id, if unknown_length { None } else { Some(length) }).await;
    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let guard = Arc::new(BodyDropGuard {
        conn_id,
        req_id,
        tracker: tracker.clone(),
        bytes_emitted: bytes_emitted.clone(),
        start_time: Instant::now(),
        closed: Arc::new(AtomicBool::new(false)),
        evicted: Arc::new(AtomicBool::new(false)),
    });
    let stream = futures::stream::unfold((0usize, payload), move |(offset, payload)| {
        let guard = Arc::clone(&guard);
        let bytes_emitted = Arc::clone(&bytes_emitted);
        async move {
            if offset >= payload.len() {
                return None;
            }
            let end = (offset + SLOW_BODY_CHUNK_BYTES).min(payload.len());
            let chunk = payload.slice(offset..end);
            let delay_micros = (chunk.len() as u64).saturating_mul(1_000_000) / bytes_per_second.max(1);
            if delay_micros > 0 {
                tokio::time::sleep(Duration::from_micros(delay_micros)).await;
            }
            let _keep_guard = &guard;
            bytes_emitted.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            Some((Ok::<_, std::convert::Infallible>(chunk), (end, payload)))
        }
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if !unknown_length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
    }
    response
}

/// Armed HLS status fault for the requesting account: manifest faults hit `index.m3u8`, segment
/// faults hit `.ts` segments.
async fn hls_fault_response(state: &OriginState, resource: &str, account: Option<&str>) -> Option<Response> {
    let account = account?;
    let faults = state.faults.lock().await;
    let status = if resource == "index.m3u8" {
        faults.manifest_status_for(account)
    } else if has_segment_extension(resource) {
        faults.segment_status_for(account)
    } else {
        None
    }?;
    Some(fault_status_response(status))
}

fn has_segment_extension(path: &str) -> bool {
    std::path::Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("ts") || ext.eq_ignore_ascii_case("m4s"))
}

/// First media sequence of a realtime HLS window: wall-clock time since the origin started divided
/// by the advertised segment duration. A client polling faster than one segment then sees the window
/// advance at the cadence the profile promises instead of once per manifest request count.
fn hls_realtime_sequence(state: &OriginState) -> u64 {
    let duration_secs =
        state.hls_profile.as_ref().and_then(|profile| profile.segment_duration_secs).unwrap_or(4).max(1);
    let segment_millis = u64::from(duration_secs) * 1000;
    let elapsed_millis = u64::try_from(state.origin_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    elapsed_millis / segment_millis
}

async fn hls_index_manifest(
    state: &OriginState,
    marker: u32,
    query: &HashMap<String, String>,
    account: Option<&str>,
    conn_id: u64,
    req_id: u64,
) -> Response {
    // The freeze check and the frozen-sequence cache update form one step: the fault guard is held
    // until the cache is updated (lock order faults, then frozen sequences, as in `clear_fault`).
    let faults = state.faults.lock().await;
    let is_frozen = account.is_some_and(|acc| faults.is_manifest_frozen_for(acc));
    let mut frozen_map = state.hls_frozen_sequences.lock().await;
    let key = (account.unwrap_or_default().to_string(), marker);
    let realtime = state.hls_profile.as_ref().is_some_and(|profile| profile.realtime);
    let sequence_val = if !is_frozen {
        if account.is_some() {
            frozen_map.remove(&key);
        }
        if realtime {
            hls_realtime_sequence(state)
        } else {
            let mut sequences = state.hls_sequences.lock().await;
            let sequence = sequences.entry(marker).or_insert(0);
            *sequence += 1;
            *sequence
        }
    } else if realtime {
        let live = hls_realtime_sequence(state);
        *frozen_map.entry(key).or_insert(live)
    } else if let Some(&seq) = frozen_map.get(&key) {
        seq
    } else {
        let current = *state.hls_sequences.lock().await.entry(marker).or_insert(1);
        frozen_map.insert(key, current);
        current
    };
    drop(frozen_map);
    drop(faults);
    let first = sequence_val.saturating_sub(1);
    let account_query = origin_account(query).map_or_else(String::new, |account| {
        let encoded = url::form_urlencoded::byte_serialize(account.as_bytes()).collect::<String>();
        format!("&token={encoded}")
    });
    let playlist = if let Some(profile) = &state.hls_profile {
        let duration = profile.segment_duration_secs.unwrap_or(4);
        let first = if realtime { sequence_val } else { sequence_val.saturating_sub(1) / 10 };
        let account_profile = profile.account_profile(account);
        let version = if account_profile.container == tuliprox_testkit::hls_probe::HlsContainer::Fmp4 { 7 } else { 3 };
        let mut playlist = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:{duration}\n#EXT-X-MEDIA-SEQUENCE:{first}\n"
        );
        if account_profile.encryption == tuliprox_testkit::hls_probe::HlsEncryption::Aes128 {
            let label = tuliprox_testkit::hls_probe::account_label(account);
            let iv = tuliprox_testkit::hls_probe::format_iv(&tuliprox_testkit::hls_probe::account_iv(&label));
            let _ = writeln!(
                playlist,
                "#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin?run={}{account_query}\",IV={iv}",
                state.run_id.0
            );
        }
        let extension = if account_profile.container == tuliprox_testkit::hls_probe::HlsContainer::Fmp4 {
            let _ = writeln!(playlist, "#EXT-X-MAP:URI=\"init.mp4?run={}{account_query}\"", state.run_id.0);
            "m4s"
        } else {
            "ts"
        };
        for seq in first..first + u64::from(profile.window_segments) {
            let _ =
                writeln!(playlist, "#EXTINF:{duration}.0,\n{seq}.{extension}?run={}{account_query}", state.run_id.0);
        }
        playlist
    } else {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n#EXTINF:1.0,\n{first}.ts?run={}{account_query}\n#EXTINF:1.0,\n{sequence_val}.ts?run={}{account_query}\n",
            state.run_id.0, state.run_id.0
        )
    };
    hls_guarded_response(Bytes::from(playlist), "application/vnd.apple.mpegurl", conn_id, req_id, &state.tracker).await
}

/// Key and init segment bodies for one account, named by the EXT-X-KEY and EXT-X-MAP tags of
/// the profile playlist. Other resources fall through to segment handling.
async fn hls_key_or_init_response(
    state: &OriginState,
    resource: &str,
    account: Option<&str>,
    conn_id: u64,
    req_id: u64,
) -> Option<Response> {
    let label = tuliprox_testkit::hls_probe::account_label(account);
    match resource {
        "key.bin" => {
            let key = tuliprox_testkit::hls_probe::account_key(&label);
            Some(
                hls_guarded_response(
                    Bytes::copy_from_slice(&key),
                    "application/octet-stream",
                    conn_id,
                    req_id,
                    &state.tracker,
                )
                .await,
            )
        }
        "init.mp4" => Some(
            hls_guarded_response(
                tuliprox_testkit::hls_probe::init_segment(&label),
                "video/mp4",
                conn_id,
                req_id,
                &state.tracker,
            )
            .await,
        ),
        _ => None,
    }
}

async fn hls(
    Path(resource): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<OriginState>,
    meta: Option<Extension<OriginConnectionMeta>>,
    headers: HeaderMap,
) -> Response {
    if query.get("run") != Some(&state.run_id.0) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some((marker, resource)) = resource.split_once('/') else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(marker) = marker.parse::<u32>() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if !state.markers.contains(&marker) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let conn_id = meta.as_ref().map_or(0, |m| m.conn_id);
    let account = origin_account(&query);
    let user_agent = headers.get(header::USER_AGENT).and_then(|value| value.to_str().ok());
    let req_id = match state
        .tracker
        .on_request_started(conn_id, "GET", &format!("/hls/{marker}/{resource}"), None, user_agent, account)
        .await
    {
        Ok(id) => id,
        Err((_id, status)) => {
            return StatusCode::from_u16(status).unwrap_or(StatusCode::TOO_MANY_REQUESTS).into_response();
        }
    };
    if let Some(response) = hls_fault_response(&state, resource, account).await {
        return response;
    }
    if resource == "index.m3u8" {
        return hls_index_manifest(&state, marker, &query, account, conn_id, req_id).await;
    }
    if let Some(response) = hls_key_or_init_response(&state, resource, account, conn_id, req_id).await {
        return response;
    }
    let segment = resource
        .strip_suffix(".ts")
        .or_else(|| resource.strip_suffix(".m4s"))
        .and_then(|part| part.parse::<u64>().ok());
    let Some(sequence) = segment else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let segment_rate = match account {
        Some(account) => state.faults.lock().await.segment_rate_for(account),
        None => None,
    };
    if let Some(profile) = &state.hls_profile {
        if sequence < u64::from(profile.missing_head_segments) {
            let status = if sequence.is_multiple_of(2) { StatusCode::NOT_FOUND } else { StatusCode::GONE };
            let mut response = hls_guarded_response(Bytes::new(), "video/mp2t", conn_id, req_id, &state.tracker).await;
            *response.status_mut() = status;
            return response;
        }
        let account_profile = profile.account_profile(account);
        let label = tuliprox_testkit::hls_probe::account_label(account);
        return profiled_hls_response(
            &state,
            profile,
            &account_profile,
            &label,
            marker,
            sequence,
            conn_id,
            req_id,
            segment_rate,
        )
        .await;
    }
    let frame =
        Frame::synthetic(&state.run_id, &OriginStreamId::new(format!("hls-presentation-{marker}")), marker, sequence);
    let mut encoded = BytesMut::new();
    if frame.encode(&mut encoded).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(bytes_per_second) = segment_rate {
        return slow_hls_guarded_response(
            encoded.freeze(),
            "video/mp2t",
            conn_id,
            req_id,
            &state.tracker,
            bytes_per_second,
            false,
        )
        .await;
    }
    hls_guarded_response(encoded.freeze(), "video/mp2t", conn_id, req_id, &state.tracker).await
}

#[allow(clippy::too_many_arguments)]
async fn profiled_hls_response(
    state: &OriginState,
    profile: &tuliprox_testkit::hls_probe::HlsOriginProfile,
    account_profile: &tuliprox_testkit::hls_probe::AccountHlsProfile,
    label: &str,
    marker: u32,
    sequence: u64,
    conn_id: u64,
    req_id: u64,
    segment_rate: Option<u64>,
) -> Response {
    let Ok(parts) = tuliprox_testkit::hls_probe::segment_parts(&state.run_id, marker, sequence) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let prefix_len = parts.0.len();
    let mut combined = BytesMut::with_capacity(parts.0.len() + parts.1.len());
    combined.extend_from_slice(&parts.0);
    combined.extend_from_slice(&parts.1);
    if account_profile.container == tuliprox_testkit::hls_probe::HlsContainer::MpegTs {
        combined.extend_from_slice(&tuliprox_testkit::hls_probe::account_token_bytes(label));
    }
    let clear_ts = account_profile.encryption == tuliprox_testkit::hls_probe::HlsEncryption::None
        && account_profile.container == tuliprox_testkit::hls_probe::HlsContainer::MpegTs;
    let (payload, content_type): (Bytes, &'static str) = if clear_ts {
        (combined.freeze(), "video/mp2t")
    } else {
        let plaintext: Bytes = match account_profile.container {
            tuliprox_testkit::hls_probe::HlsContainer::MpegTs => combined.freeze(),
            tuliprox_testkit::hls_probe::HlsContainer::Fmp4 => {
                tuliprox_testkit::hls_probe::media_segment(label, sequence, &combined)
            }
        };
        let payload = match account_profile.encryption {
            tuliprox_testkit::hls_probe::HlsEncryption::None => plaintext,
            tuliprox_testkit::hls_probe::HlsEncryption::Aes128 => {
                let key = tuliprox_testkit::hls_probe::account_key(label);
                let iv = tuliprox_testkit::hls_probe::account_iv(label);
                match tuliprox_testkit::hls_probe::encrypt_aes128_cbc_pkcs7(&plaintext, &key, &iv) {
                    Ok(encrypted) => Bytes::from(encrypted),
                    Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
                }
            }
        };
        let content_type = if account_profile.container == tuliprox_testkit::hls_probe::HlsContainer::Fmp4 {
            "video/iso.segment"
        } else {
            "video/mp2t"
        };
        (payload, content_type)
    };
    if let Some(bytes_per_second) = segment_rate {
        return slow_hls_guarded_response(
            payload,
            content_type,
            conn_id,
            req_id,
            &state.tracker,
            bytes_per_second,
            profile.unknown_length,
        )
        .await;
    }
    let length = payload.len() as u64;
    let _evict_rx =
        state.tracker.on_body_started(conn_id, req_id, if profile.unknown_length { None } else { Some(length) }).await;
    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let guard = Arc::new(BodyDropGuard {
        conn_id,
        req_id,
        tracker: state.tracker.clone(),
        bytes_emitted: Arc::clone(&bytes_emitted),
        start_time: Instant::now(),
        closed: Arc::new(AtomicBool::new(false)),
        evicted: Arc::new(AtomicBool::new(false)),
    });
    // Clear MPEG-TS keeps the original frame boundary between the streamed chunks; transformed
    // payloads split in half so the prefix delay and abort injection keep their shape.
    let split = if clear_ts { prefix_len } else { payload.len() / 2 };
    let stream_parts = (payload.slice(..split), payload.slice(split..));
    let stream = tuliprox_testkit::hls_probe::segment_stream(stream_parts, profile, sequence).map(move |item| {
        let _keep_guard = &guard;
        if let Ok(chunk) = &item {
            bytes_emitted.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        item
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    if !profile.unknown_length {
        if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
            response.headers_mut().insert(header::CONTENT_LENGTH, value);
        }
    }
    response
}

async fn vod(
    Path(object): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<OriginState>,
    meta: Option<Extension<OriginConnectionMeta>>,
    headers: HeaderMap,
) -> Response {
    if query.get("run") != Some(&state.run_id.0) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let conn_id = meta.as_ref().map_or(0, |m| m.conn_id);
    let total_size =
        query.get("size").and_then(|s| s.parse::<u64>().ok()).unwrap_or(tuliprox_testkit::vod::DEFAULT_VOD_SIZE);

    let range_header = headers.get(header::RANGE).and_then(|value| value.to_str().ok());
    let ua = headers.get(header::USER_AGENT).and_then(|value| value.to_str().ok());
    let req_res = state
        .tracker
        .on_request_started(conn_id, "GET", &format!("/vod/{object}"), range_header, ua, origin_account(&query))
        .await;

    let req_id = match req_res {
        Ok(id) => id,
        Err((_id, status)) => {
            return StatusCode::from_u16(status).unwrap_or(StatusCode::TOO_MANY_REQUESTS).into_response()
        }
    };

    let (start, end, status) = match range_header {
        None => (0, total_size, StatusCode::OK),
        Some(range_str) => {
            if let Some((start, end)) = tuliprox_testkit::vod::parse_range_header(range_str, total_size) {
                (start, end, StatusCode::PARTIAL_CONTENT)
            } else {
                let mut response = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
                if let Ok(value) = HeaderValue::from_str(&format!("bytes */{total_size}")) {
                    response.headers_mut().insert(header::CONTENT_RANGE, value);
                }
                apply_vod_validators(&mut response, &vod_payload(&object));
                return response;
            }
        }
    };

    let length = end.saturating_sub(start);
    let evict_rx = state.tracker.on_body_started(conn_id, req_id, Some(length)).await;
    let stall_ms = query.get("stall_ms").and_then(|s| s.parse::<u64>().ok());
    let abort_after_bytes = query.get("abort_after_bytes").and_then(|s| s.parse::<u64>().ok());

    let options = tuliprox_testkit::vod::VodStreamOptions {
        object: object.clone(),
        start_offset: start,
        length,
        bitrate: state.bitrate,
        chunk_size: 64 * 1024,
        stall_ms,
        abort_after_bytes,
    };

    let bytes_emitted = Arc::new(AtomicU64::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let evicted = Arc::new(AtomicBool::new(false));
    let guard = Arc::new(BodyDropGuard {
        conn_id,
        req_id,
        tracker: state.tracker.clone(),
        bytes_emitted: bytes_emitted.clone(),
        start_time: Instant::now(),
        closed: closed.clone(),
        evicted: evicted.clone(),
    });
    let body_stream = tuliprox_testkit::vod::create_vod_stream_with_evicted(options, evict_rx, Some(evicted));

    let bytes_tracker = bytes_emitted.clone();
    let tracked_stream = body_stream.map(move |item| {
        let _keep_guard = &guard;
        if let Ok(chunk) = &item {
            bytes_tracker.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        item
    });

    let mut response = Response::new(Body::from_stream(tracked_stream));
    *response.status_mut() = status;
    response.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if status == StatusCode::PARTIAL_CONTENT {
        let value = format!("bytes {}-{}/{}", start, end.saturating_sub(1), total_size);
        if let Ok(value) = HeaderValue::from_str(&value) {
            response.headers_mut().insert(header::CONTENT_RANGE, value);
        }
    }
    if let Ok(value) = HeaderValue::from_str(&length.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    apply_vod_validators(&mut response, &vod_payload(&object));
    response
}

async fn vod_head(
    Path(object): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    State(state): State<OriginState>,
) -> Response {
    if query.get("run") != Some(&state.run_id.0) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let total_size =
        query.get("size").and_then(|s| s.parse::<u64>().ok()).unwrap_or(tuliprox_testkit::vod::DEFAULT_VOD_SIZE);
    let mut response = StatusCode::OK.into_response();
    response.headers_mut().insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    if let Ok(value) = HeaderValue::from_str(&total_size.to_string()) {
        response.headers_mut().insert(header::CONTENT_LENGTH, value);
    }
    apply_vod_validators(&mut response, &vod_payload(&object));
    response
}

fn vod_payload(object: &str) -> Vec<u8> {
    let digest = blake3::hash(object.as_bytes());
    digest.as_bytes().iter().copied().cycle().take(16 * 1024).collect()
}

fn apply_vod_validators(response: &mut Response, payload: &[u8]) {
    let etag = format!("\"{}\"", blake3::hash(payload).to_hex());
    if let Ok(etag) = HeaderValue::from_str(&etag) {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response.headers_mut().insert(header::LAST_MODIFIED, HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"));
}

async fn run_agent(
    url: &str,
    expected_run_id: &RunId,
    expected_marker: u32,
    required_frames: u64,
    headers: &BTreeMap<String, String>,
) -> Result<PlaybackOutcome, TestkitError> {
    let client = reqwest::Client::builder().http1_only().pool_max_idle_per_host(0).build()?;
    let mut request = client.get(url);
    for (name, value) in headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header name {name}: {error}"))
        })?;
        let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header value for {name}: {error}"))
        })?;
        request = request.header(name, value);
    }
    let response = match request.send().await {
        Ok(res) => res,
        Err(err) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
    };
    let status = response.status().as_u16();
    if !response.status().is_success() {
        eprintln!("playback returned {status}");
        return Ok(if is_rejection_http_status(status, response.headers()) {
            PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(status) }
        } else {
            PlaybackOutcome::HttpError { status }
        });
    }
    if let Some(outcome) = quiet_suppression_outcome(status) {
        return Ok(outcome);
    }
    let mut body = response.bytes_stream();
    let mut decoder = FrameDecoder::default();
    let mut validator = FrameValidator::new(expected_run_id, expected_marker);
    let mut custom_video = WireMarkerScanner::default();
    let mut received_frames = 0;
    let mut received_bytes = 0;
    loop {
        let chunk = match tokio::time::timeout(PLAYBACK_IDLE_TIMEOUT, body.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(err))) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
            Ok(None) => break,
            Err(_) => {
                eprintln!("stream did not produce bytes before the idle deadline");
                return Ok(PlaybackOutcome::IdleTimeout);
            }
        };
        received_bytes += chunk.len() as u64;
        if let Some(kind) = custom_video.push(&chunk)? {
            eprintln!("received custom-video fallback: {kind:?}");
            if matches!(
                kind,
                tuliprox_testkit::custom_video::CustomVideoKind::UserConnectionsExhausted
                    | tuliprox_testkit::custom_video::CustomVideoKind::ProviderConnectionsExhausted
                    | tuliprox_testkit::custom_video::CustomVideoKind::LowPriorityPreempted
                    | tuliprox_testkit::custom_video::CustomVideoKind::UserAccountExpired
            ) {
                return Ok(PlaybackOutcome::AdmissionRejected { reason: RejectionReason::CustomVideo(kind) });
            }
            return Ok(PlaybackOutcome::InvalidData {
                message: format!("unexpected non-admission custom video: {kind:?}"),
            });
        }
        for frame in decoder.push(&chunk)? {
            if let Err(error) = validator.validate(&frame) {
                eprintln!("{error}");
                return Ok(PlaybackOutcome::InvalidData { message: error.to_string() });
            }
            received_frames += 1;
            if received_frames >= required_frames {
                println!("received {received_frames} valid frames for marker {expected_marker}");
                return Ok(PlaybackOutcome::Streaming { frames: received_frames, bytes: received_bytes });
            }
        }
    }
    eprintln!("stream ended after {received_frames} valid frames");
    Ok(PlaybackOutcome::UnexpectedEof { frames: received_frames, bytes: received_bytes })
}

/// Keep the HTTP body consumed after proving its frame identity.  Retaining the
/// request alone is not sufficient: a bounded proxy buffer could otherwise make
/// the upstream session disappear before the following admission request.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_agent_until_released(
    url: String,
    expected_run_id: RunId,
    expected_marker: u32,
    required_frames: u64,
    headers: BTreeMap<String, String>,
    assert_headers: Option<BTreeMap<String, String>>,
    ready: oneshot::Sender<Option<String>>,
    mut release: oneshot::Receiver<()>,
) -> Result<PlaybackOutcome, TestkitError> {
    let client = reqwest::Client::builder().http1_only().pool_max_idle_per_host(0).build()?;
    let mut request = client.get(url);
    for (name, value) in &headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header name {name}: {error}"))
        })?;
        let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header value for {name}: {error}"))
        })?;
        request = request.header(name, value);
    }
    let response = match request.send().await {
        Ok(res) => res,
        Err(err) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
    };
    if let Some(expected_headers) = &assert_headers {
        for (key, expected_val) in expected_headers {
            let actual_val = response.headers().get(key).and_then(|v| v.to_str().ok());
            if actual_val != Some(expected_val.as_str()) {
                return Ok(PlaybackOutcome::TransportError {
                    message: format!(
                        "header assertion failed for {key}: expected '{expected_val}', got '{actual_val:?}'"
                    ),
                });
            }
        }
    }
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Ok(if is_rejection_http_status(status, response.headers()) {
            PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(status) }
        } else {
            PlaybackOutcome::HttpError { status }
        });
    }
    if let Some(outcome) = quiet_suppression_outcome(status) {
        return Ok(outcome);
    }
    let mut body = response.bytes_stream();
    let mut decoder = FrameDecoder::default();
    let mut validator = FrameValidator::new(&expected_run_id, expected_marker);
    let mut custom_video = WireMarkerScanner::default();
    let mut received_frames = 0;
    let mut received_bytes = 0;
    let mut ready = Some(ready);
    loop {
        tokio::select! {
            _ = &mut release => {
                return Ok(if ready.is_none() {
                    PlaybackOutcome::ExplicitStop
                } else {
                    PlaybackOutcome::UnexpectedEof { frames: received_frames, bytes: received_bytes }
                });
            }
            chunk = tokio::time::timeout(PLAYBACK_IDLE_TIMEOUT, body.next()) => {
                let chunk = match chunk {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(err))) => {
                        return Ok(if ready.is_none() {
                            PlaybackOutcome::StreamInterrupted {
                                frames: received_frames,
                                bytes: received_bytes,
                                message: err.to_string(),
                            }
                        } else {
                            PlaybackOutcome::TransportError { message: err.to_string() }
                        });
                    }
                    Ok(None) => return Ok(PlaybackOutcome::UnexpectedEof { frames: received_frames, bytes: received_bytes }),
                    Err(_) => return Ok(PlaybackOutcome::IdleTimeout),
                };
                received_bytes += chunk.len() as u64;
                if let Some(kind) = custom_video.push(&chunk)? {
                    if matches!(
                        kind,
                        tuliprox_testkit::custom_video::CustomVideoKind::UserConnectionsExhausted
                            | tuliprox_testkit::custom_video::CustomVideoKind::ProviderConnectionsExhausted
                            | tuliprox_testkit::custom_video::CustomVideoKind::LowPriorityPreempted
                            | tuliprox_testkit::custom_video::CustomVideoKind::UserAccountExpired
                    ) {
                        return Ok(PlaybackOutcome::AdmissionRejected {
                            reason: RejectionReason::CustomVideo(kind),
                        });
                    }
                    return Ok(PlaybackOutcome::InvalidData {
                        message: format!("unexpected non-admission custom video: {kind:?}"),
                    });
                }
                for frame in decoder.push(&chunk)? {
                    if let Err(error) = validator.validate(&frame) {
                        return Ok(PlaybackOutcome::InvalidData { message: error.to_string() });
                    }
                    received_frames += 1;
                    if received_frames >= required_frames {
                        if let Some(ready) = ready.take() {
                            let _ = ready.send(None);
                        }
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_hls_until_released(
    url: String,
    expected_run_id: RunId,
    expected_marker: u32,
    required_frames: u64,
    headers: BTreeMap<String, String>,
    assert_headers: Option<BTreeMap<String, String>>,
    ready: oneshot::Sender<Option<String>>,
    mut release: oneshot::Receiver<()>,
    accounts: watch::Sender<BTreeSet<String>>,
) -> Result<PlaybackOutcome, TestkitError> {
    let mut ready = Some(ready);
    // Later rounds reload the resolved media playlist like a player; re-entering the entry URL
    // would start a new playback session that a single-connection user is not admitted to.
    let mut playlist_url = match parse_manifest_url(&url) {
        Ok(playlist_url) => playlist_url,
        Err(err) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
    };
    if let Some(expected_headers) = &assert_headers {
        let client = reqwest::Client::builder().http1_only().build()?;
        let mut req = client.get(playlist_url.clone());
        for (k, v) in &headers {
            req = req.header(k, v);
        }
        if let Ok(res) = req.send().await {
            for (key, expected_val) in expected_headers {
                let actual_val = res.headers().get(key).and_then(|v| v.to_str().ok());
                if actual_val != Some(expected_val.as_str()) {
                    return Ok(PlaybackOutcome::TransportError {
                        message: format!(
                            "HLS manifest header assertion failed for {key}: expected '{expected_val}', got '{actual_val:?}'"
                        ),
                    });
                }
            }
            if is_rejection_http_status(res.status().as_u16(), res.headers()) {
                return Ok(PlaybackOutcome::AdmissionRejected {
                    reason: RejectionReason::HttpStatus(res.status().as_u16()),
                });
            }
        }
    }
    loop {
        tokio::select! {
            _ = &mut release => {
                return Ok(if ready.is_none() {
                    PlaybackOutcome::ExplicitStop
                } else {
                    PlaybackOutcome::UnexpectedEof { frames: 0, bytes: 0 }
                });
            }
            result = read_playlist(&mut playlist_url, &expected_run_id, expected_marker, required_frames, &headers, &accounts) => {
                if let Err(err) = result {
                    return Ok(if ready.is_none() {
                        PlaybackOutcome::StreamInterrupted {
                            frames: required_frames,
                            bytes: 0,
                            message: err.to_string(),
                        }
                    } else {
                        PlaybackOutcome::TransportError { message: err.to_string() }
                    });
                }
                if let Some(ready) = ready.take() {
                    let _ = ready.send(Some(playlist_url.to_string()));
                }
            }
        }
        tokio::select! {
            _ = &mut release => return Ok(PlaybackOutcome::ExplicitStop),
            () = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

fn is_hls_manifest_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| {
        std::path::Path::new(parsed.path()).extension().is_some_and(|extension| extension.eq_ignore_ascii_case("m3u8"))
    })
}

const VALIDATED_ACCOUNT_TIMEOUT: Duration = Duration::from_secs(20);

struct HeldPlayback {
    playback_id: String,
    release: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<PlaybackOutcome, TestkitError>>,
    resolved_url: Option<String>,
    /// Origin accounts whose segments an HLS viewer validated; closed for every other viewer.
    accounts: watch::Receiver<BTreeSet<String>>,
}

/// Waits until a held HLS viewer validated a segment of `account`; false when it ended or took too long.
async fn wait_for_validated_account(accounts: &mut watch::Receiver<BTreeSet<String>>, account: &str) -> bool {
    tokio::time::timeout(VALIDATED_ACCOUNT_TIMEOUT, accounts.wait_for(|seen| seen.contains(account)))
        .await
        .is_ok_and(|seen| seen.is_ok())
}

fn record_observed_stream_session(
    actual_streaming: bool,
    actor: &tuliprox_testkit::config::Actor,
    streams: &serde_json::Value,
    playback_id: &str,
    seen_stream_uids: &mut HashSet<u32>,
    playback_session_ids: &mut HashMap<String, u64>,
) {
    if actual_streaming {
        if let Some(username) = actor.username.as_deref() {
            if let Some(session_id) = observe_new_stream_session(streams, username, seen_stream_uids) {
                playback_session_ids.insert(playback_id.to_owned(), session_id);
            }
        }
    }
}

/// The playback a DELETE of a stream stops: the named one, or the one resolved by the deleted stream's uid.
fn playback_stopped_on_delete<'a>(named: Option<&'a str>, by_uid: Option<&'a str>) -> Option<&'a str> {
    named.or(by_uid)
}

/// The playback whose stream session carries `uid` in its low half, if known.
fn playback_for_stream_uid(sessions: &HashMap<String, u64>, uid: u64) -> Option<&str> {
    sessions
        .iter()
        .find(|(_, session_id)| **session_id & 0xffff_ffff == uid)
        .map(|(playback_id, _)| playback_id.as_str())
}

/// Releases `pid` from the oracle of `username` and drops its playback-user
/// entry, so a later stop does not release the same playback twice. Returns
/// whether the oracle released it; a failed release keeps the entry.
fn release_deleted_playback(
    oracles: &mut HashMap<String, AdmissionOracle>,
    playback_users: &mut HashMap<String, String>,
    username: &str,
    pid: &str,
) -> bool {
    let Some(oracle) = oracles.get_mut(username) else {
        return false;
    };
    if oracle.release(pid).is_err() {
        return false;
    }
    playback_users.remove(pid);
    true
}

fn matches_expected_eviction(
    playback_id: &str,
    expected_terminations: &HashSet<String>,
    outcome: &PlaybackOutcome,
    ended_session: bool,
) -> bool {
    expected_terminations.contains(playback_id)
        && (matches!(outcome, PlaybackOutcome::UnexpectedEof { .. })
            || (ended_session && matches!(outcome, PlaybackOutcome::StreamInterrupted { .. })))
}

fn observe_new_stream_session(
    streams: &serde_json::Value,
    username: &str,
    seen_uids: &mut HashSet<u32>,
) -> Option<u64> {
    let mut session_id = None;
    for stream in streams.as_array()? {
        let (Some(uid), Some(ts)) = (stream["uid"].as_u64(), stream["ts"].as_u64()) else {
            continue;
        };
        let (Ok(uid), Ok(ts)) = (u32::try_from(uid), u32::try_from(ts)) else {
            continue;
        };
        if seen_uids.insert(uid) && stream["username"].as_str() == Some(username) {
            if session_id.is_some() {
                return None;
            }
            session_id = Some((u64::from(ts) << 32) | u64::from(uid));
        }
    }
    session_id
}

/// The reason the history has for a stream the server ended: closed when the viewer stopped it, otherwise kicked.
const fn expected_end_reason(stopped_by_viewer: bool) -> &'static str {
    if stopped_by_viewer {
        "client_closed"
    } else {
        "client_kicked"
    }
}

fn history_confirms_end(history: &serde_json::Value, session_id: u64, reason: &str) -> bool {
    history["items"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["session_id"].as_u64() == Some(session_id) && item["disconnect_reason"].as_str() == Some(reason)
        })
    })
}

async fn wait_for_ended_session(observer: &TuliproxObserver, session_id: u64, reason: &str) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if observer
            .stream_history(session_id)
            .await
            .is_ok_and(|history| history_confirms_end(&history, session_id, reason))
        {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[derive(Clone)]
pub struct OriginObserver {
    control_base_url: String,
    client: reqwest::Client,
}

impl OriginObserver {
    #[must_use]
    pub fn new(control_base_url: &str) -> Self {
        Self { control_base_url: control_base_url.trim_end_matches('/').to_owned(), client: reqwest::Client::new() }
    }

    pub async fn stats(&self, run_id: &str) -> Result<OriginStats, TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/stats", self.control_base_url);
        let resp = self.client.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("origin stats error: {}", resp.status())));
        }
        let stats = resp.json::<OriginStats>().await?;
        Ok(stats)
    }

    pub async fn stalker_stats(&self, run_id: &str) -> Result<StalkerPortalStats, TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/stalker", self.control_base_url);
        let resp = self.client.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("stalker portal stats error: {}", resp.status())));
        }
        Ok(resp.json::<StalkerPortalStats>().await?)
    }

    pub async fn events(&self, run_id: &str) -> Result<Vec<OriginEvent>, TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/events", self.control_base_url);
        let resp = self.client.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("origin events error: {}", resp.status())));
        }
        let events = resp.json::<Vec<OriginEvent>>().await?;
        Ok(events)
    }

    pub async fn reset(&self, run_id: &str) -> Result<(), TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/reset", self.control_base_url);
        let resp = self.client.post(&url).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("origin reset error: {}", resp.status())));
        }
        Ok(())
    }

    pub async fn set_fault(
        &self,
        run_id: &str,
        fault_id: &str,
        kind: OriginFaultKind,
        account: &str,
        status: Option<u16>,
        bytes_per_second: Option<u64>,
    ) -> Result<(), TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/faults/{fault_id}", self.control_base_url);
        let body = json!({ "kind": kind, "account": account, "status": status, "bytes_per_second": bytes_per_second });
        let resp = self.client.put(&url).json(&body).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("origin set fault error: {}", resp.status())));
        }
        Ok(())
    }

    pub async fn clear_fault(&self, run_id: &str, fault_id: &str) -> Result<(), TestkitError> {
        let url = format!("{}/v1/runs/{run_id}/faults/{fault_id}", self.control_base_url);
        let resp = self.client.delete(&url).send().await?;
        if !resp.status().is_success() {
            return Err(TestkitError::Protocol(format!("origin clear fault error: {}", resp.status())));
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn run_vod_until_released(
    url: String,
    vod_object: Option<String>,
    method: Option<String>,
    range: Option<String>,
    expected_status: Option<u16>,
    expected_content_range: Option<String>,
    read_limit_bytes: Option<u64>,
    post_read_action: PostReadAction,
    headers: BTreeMap<String, String>,
    ready: oneshot::Sender<()>,
    mut release: oneshot::Receiver<()>,
) -> Result<PlaybackOutcome, TestkitError> {
    let client = reqwest::Client::builder().http1_only().pool_max_idle_per_host(0).build()?;
    let method = match method.as_deref() {
        Some("HEAD") => reqwest::Method::HEAD,
        _ => reqwest::Method::GET,
    };
    let mut request = client.request(method.clone(), &url);
    for (name, value) in &headers {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header name {name}: {error}"))
        })?;
        let value = reqwest::header::HeaderValue::from_str(value).map_err(|error| {
            TestkitError::Configuration(format!("invalid playback request header value for {name}: {error}"))
        })?;
        request = request.header(name, value);
    }
    if let Some(ref range_str) = range {
        let name = reqwest::header::RANGE;
        let value = reqwest::header::HeaderValue::from_str(range_str)
            .map_err(|error| TestkitError::Configuration(format!("invalid range header value {range_str}: {error}")))?;
        request = request.header(name, value);
    }
    let response = match request.send().await {
        Ok(res) => res,
        Err(err) => {
            return Ok(PlaybackOutcome::TransportError { message: err.to_string() });
        }
    };
    let status = response.status().as_u16();
    if is_rejection_http_status(status, response.headers()) {
        return Ok(PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(status) });
    }
    let expected = expected_status.unwrap_or(if range.is_some() { 206 } else { 200 });
    if status != expected {
        return Ok(PlaybackOutcome::HttpError { status });
    }
    let start_offset = if range.is_some() || status == 206 {
        let Some(cr_header) = response.headers().get(reqwest::header::CONTENT_RANGE).and_then(|v| v.to_str().ok())
        else {
            return Ok(PlaybackOutcome::InvalidData { message: "range response omits Content-Range".to_owned() });
        };
        let Some((cr_start, cr_end, cr_total)) = tuliprox_testkit::vod::parse_content_range(cr_header) else {
            return Ok(PlaybackOutcome::InvalidData { message: format!("invalid Content-Range header: {cr_header}") });
        };
        if cr_start > cr_end {
            return Ok(PlaybackOutcome::InvalidData {
                message: format!("Content-Range start exceeds end: {cr_header}"),
            });
        }
        if let Some(ref exp_cr) = expected_content_range {
            if cr_header != exp_cr {
                return Ok(PlaybackOutcome::InvalidData {
                    message: format!("unexpected content-range: {cr_header:?}, expected: {exp_cr}"),
                });
            }
        }
        if let Some(ref r) = range {
            let total_for_range = cr_total.unwrap_or(tuliprox_testkit::vod::DEFAULT_VOD_SIZE);
            let Some((req_start, req_end_exclusive)) = tuliprox_testkit::vod::parse_range_header(r, total_for_range)
            else {
                return Ok(PlaybackOutcome::InvalidData {
                    message: format!("failed to parse requested range header against size {total_for_range}: {r}"),
                });
            };
            let req_end_inclusive = req_end_exclusive.saturating_sub(1);
            if cr_start != req_start || cr_end != req_end_inclusive {
                return Ok(PlaybackOutcome::InvalidData {
                    message: format!(
                        "Content-Range {cr_header} does not match requested range {req_start}-{req_end_inclusive}"
                    ),
                });
            }
            if let Some(total) = cr_total {
                if cr_end >= total {
                    return Ok(PlaybackOutcome::InvalidData {
                        message: format!("Content-Range end {cr_end} exceeds or equals total size {total}"),
                    });
                }
            }
        }
        let expected_len = cr_end.saturating_sub(cr_start).saturating_add(1);
        if let Some(cl) = response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
        {
            if cl != expected_len {
                return Ok(PlaybackOutcome::InvalidData {
                    message: format!("Content-Length {cl} does not match Content-Range length {expected_len}"),
                });
            }
        }
        cr_start
    } else {
        0
    };
    if method == reqwest::Method::HEAD {
        let _ = ready.send(());
        let _ = release.await;
        return Ok(PlaybackOutcome::ExplicitStop);
    }

    let object_name = vod_object.as_deref().or_else(|| url.rsplit('/').next()).unwrap_or("movie.mkv");

    let mut body = response.bytes_stream();
    let mut received_bytes: u64 = 0;
    let limit = read_limit_bytes.unwrap_or(u64::MAX);
    let mut ready = Some(ready);

    while received_bytes < limit {
        tokio::select! {
            _ = &mut release => {
                return Ok(if ready.is_none() {
                    PlaybackOutcome::ExplicitStop
                } else {
                    PlaybackOutcome::UnexpectedEof { frames: 0, bytes: received_bytes }
                });
            }
            chunk = tokio::time::timeout(PLAYBACK_IDLE_TIMEOUT, body.next()) => {
                match chunk {
                    Ok(Some(Ok(bytes))) => {
                        let to_take = usize::try_from(limit.saturating_sub(received_bytes))
                            .unwrap_or(usize::MAX)
                            .min(bytes.len());
                        let chunk_offset = start_offset.saturating_add(received_bytes);
                        if !tuliprox_testkit::vod::verify_deterministic_slice(object_name, chunk_offset, &bytes[..to_take]) {
                            return Ok(PlaybackOutcome::InvalidData {
                                message: format!("deterministic slice verification failed for {object_name} at offset {chunk_offset}"),
                            });
                        }
                        received_bytes += to_take as u64;
                        if received_bytes >= limit || (read_limit_bytes.is_none() && to_take == bytes.len()) {
                            if let Some(r) = ready.take() {
                                let _ = r.send(());
                            }
                        }
                    }
                    Ok(Some(Err(err))) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
                    Ok(None) => {
                        if let Some(r) = ready.take() {
                            let _ = r.send(());
                        }
                        return Ok(PlaybackOutcome::UnexpectedEof { frames: 0, bytes: received_bytes });
                    }
                    Err(_) => return Ok(PlaybackOutcome::IdleTimeout),
                }
            }
        }
    }

    if let Some(r) = ready.take() {
        let _ = r.send(());
    }

    match post_read_action {
        PostReadAction::Close => {
            drop(body);
            Ok(PlaybackOutcome::Streaming { frames: 0, bytes: received_bytes })
        }
        PostReadAction::Pause => {
            let _ = release.await;
            Ok(PlaybackOutcome::ExplicitStop)
        }
        PostReadAction::KeepOpen => loop {
            tokio::select! {
                _ = &mut release => return Ok(PlaybackOutcome::ExplicitStop),
                chunk = tokio::time::timeout(PLAYBACK_IDLE_TIMEOUT, body.next()) => {
                    match chunk {
                        Ok(Some(Ok(bytes))) => {
                            let _ = bytes;
                        }
                        Ok(Some(Err(err))) => return Ok(PlaybackOutcome::TransportError { message: err.to_string() }),
                        Ok(None) => return Ok(PlaybackOutcome::ExplicitStop),
                        Err(_) => return Ok(PlaybackOutcome::IdleTimeout),
                    }
                }
            }
        },
    }
}

#[allow(clippy::too_many_arguments)]
async fn start_held_vod_playback(
    playback_id: String,
    url: &str,
    vod_object: Option<String>,
    method: Option<String>,
    range: Option<String>,
    expected_status: Option<u16>,
    expected_content_range: Option<String>,
    read_limit_bytes: Option<u64>,
    post_read_action: PostReadAction,
    headers: &BTreeMap<String, String>,
) -> Result<Result<HeldPlayback, PlaybackOutcome>, TestkitError> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let is_close = post_read_action == PostReadAction::Close;
    let task = tokio::spawn(run_vod_until_released(
        url.to_owned(),
        vod_object,
        method,
        range,
        expected_status,
        expected_content_range,
        read_limit_bytes,
        post_read_action,
        headers.clone(),
        ready_tx,
        release_rx,
    ));

    match tokio::time::timeout(Duration::from_secs(10), ready_rx).await {
        Ok(Ok(())) => {
            if is_close {
                match task.await {
                    Ok(Ok(outcome)) => Ok(Err(outcome)),
                    Ok(Err(err)) => Err(err),
                    Err(err) => Err(TestkitError::Protocol(format!("task error: {err}"))),
                }
            } else {
                Ok(Ok(HeldPlayback {
                    playback_id,
                    release: release_tx,
                    task,
                    resolved_url: None,
                    accounts: watch::channel(BTreeSet::new()).1,
                }))
            }
        }
        Ok(Err(_)) => match task.await {
            Ok(Ok(outcome)) => Ok(Err(outcome)),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(TestkitError::Protocol(format!("playback task failed: {error}"))),
        },
        Err(_) => {
            task.abort();
            let _ = task.await;
            Ok(Err(PlaybackOutcome::IdleTimeout))
        }
    }
}

async fn start_held_playback(
    playback_id: String,
    expected_run_id: &RunId,
    url: &str,
    marker: u32,
    frames: u64,
    headers: &BTreeMap<String, String>,
    assert_headers: Option<BTreeMap<String, String>>,
) -> Result<Result<HeldPlayback, PlaybackOutcome>, TestkitError> {
    let (ready_tx, ready_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (accounts_tx, accounts) = watch::channel(BTreeSet::new());
    let task = if is_hls_manifest_url(url) {
        tokio::spawn(run_hls_until_released(
            url.to_owned(),
            expected_run_id.clone(),
            marker,
            frames,
            headers.clone(),
            assert_headers,
            ready_tx,
            release_rx,
            accounts_tx,
        ))
    } else {
        tokio::spawn(run_agent_until_released(
            url.to_owned(),
            expected_run_id.clone(),
            marker,
            frames,
            headers.clone(),
            assert_headers,
            ready_tx,
            release_rx,
        ))
    };
    match tokio::time::timeout(Duration::from_secs(10), ready_rx).await {
        Ok(Ok(resolved_url)) => Ok(Ok(HeldPlayback { playback_id, release: release_tx, task, resolved_url, accounts })),
        Ok(Err(_)) => match task.await {
            Ok(Ok(outcome)) => Ok(Err(outcome)),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(TestkitError::Protocol(format!("playback task failed: {error}"))),
        },
        Err(_) => {
            task.abort();
            let _ = task.await;
            Ok(Err(PlaybackOutcome::IdleTimeout))
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_controller(
    path: &std::path::Path,
    report_directory: &std::path::Path,
    agent_listen: SocketAddr,
    run_id: Option<&str>,
) -> Result<RunExit, TestkitError> {
    let scenario_name = path.file_stem().and_then(|s| s.to_str()).unwrap_or("unknown").to_owned();
    let mut scenario = match Scenario::from_path(path) {
        Ok(scenario) => scenario,
        Err(err) => {
            let _ = write_raw_report(
                &scenario_name,
                report_directory,
                RunExit::Failed,
                Vec::new(),
                "pre-start",
                run_id,
                Some("configuration_error"),
                Some(&err.to_string()),
                Some(4),
            );
            return Err(err);
        }
    };
    let working_directory = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    let expanded_steps = match scenario.expanded_steps() {
        Ok(steps) => steps,
        Err(err) => {
            let _ = write_report(
                &scenario,
                report_directory,
                RunExit::Failed,
                Vec::new(),
                "pre-start",
                run_id,
                Some("configuration_error"),
                Some(&err.to_string()),
                Some(4),
            );
            return Err(err);
        }
    };
    if (scenario.radio.is_some() || scenario.tv.is_some()) && !tuliprox_testkit::bootstrap::ffmpeg_available() {
        eprintln!("radio/TV scenario skipped: ffmpeg is not available");
        write_report(
            &scenario,
            report_directory,
            RunExit::Inconclusive,
            Vec::new(),
            "pre-start",
            run_id,
            Some("ffmpeg_unavailable"),
            Some("ffmpeg is required to generate the radio fixture audio"),
            Some(3),
        )?;
        return Ok(RunExit::Inconclusive);
    }
    let fixture = match scenario.tuliprox.execution_mode {
        tuliprox_testkit::config::ExecutionMode::IsolatedFixture => {
            let Some(bootstrap) = scenario.tuliprox.bootstrap.as_ref() else {
                let err = TestkitError::Configuration("isolated_fixture requires a bootstrap definition".to_owned());
                let _ = write_report(
                    &scenario,
                    report_directory,
                    RunExit::Failed,
                    Vec::new(),
                    "pre-start",
                    run_id,
                    Some("configuration_error"),
                    Some(&err.to_string()),
                    Some(4),
                );
                return Err(err);
            };
            let testkit_binary = match std::env::current_exe() {
                Ok(b) => b,
                Err(err) => {
                    let err = TestkitError::Io(err);
                    let _ = write_report(
                        &scenario,
                        report_directory,
                        RunExit::Failed,
                        Vec::new(),
                        "pre-start",
                        run_id,
                        Some("bootstrap_error"),
                        Some(&err.to_string()),
                        Some(4),
                    );
                    return Err(err);
                }
            };
            let fixture = match IsolatedFixture::start(
                bootstrap,
                working_directory,
                &testkit_binary,
                &scenario.name,
                scenario.origin.as_ref(),
                scenario.policy_contract.as_ref(),
                &scenario.channels,
                &scenario.tuliprox.fixture_stream,
                scenario.tuliprox.playback_endpoint == tuliprox_testkit::config::PlaybackEndpoint::Xtream,
                &tuliprox_testkit::bootstrap::FixtureInputPlan {
                    input_type: scenario.tuliprox.input_type,
                    stalker: &scenario.tuliprox.stalker,
                    failover_inputs: scenario
                        .tuliprox
                        .failover_groups
                        .as_ref()
                        .map_or(&[][..], |failover| failover.inputs.as_slice()),
                    failover_runtime: scenario.tuliprox.failover_groups.as_ref().and_then(|failover| failover.runtime),
                    managed_channels: &scenario.tuliprox.input_managed_channels,
                    target_managed_channels: &scenario.tuliprox.target_managed_channels,
                    epg_sources: &scenario.tuliprox.input_epg_sources,
                    radio: scenario.radio.as_ref(),
                    tv: scenario.tv.as_ref(),
                },
                scenario.mock_http.as_ref(),
                scenario.tuliprox.plugins.as_ref(),
                scenario.tuliprox.update_on_boot,
            )
            .await
            {
                Ok(f) => f,
                Err(err) => {
                    let _ = write_report(
                        &scenario,
                        report_directory,
                        RunExit::Failed,
                        Vec::new(),
                        "pre-start",
                        run_id,
                        Some("bootstrap_error"),
                        Some(&err.to_string()),
                        Some(4),
                    );
                    return Err(err);
                }
            };
            if scenario.radio.is_some() {
                scenario.radio_media_dir = Some(fixture.paths.root.join("media").to_string_lossy().into_owned());
            }
            if scenario.tv.is_some() {
                scenario.tv_media_dir = Some(fixture.paths.root.join("media").to_string_lossy().into_owned());
            }
            scenario.tuliprox.base_url.clone_from(&fixture.base_url);
            scenario.tuliprox.api_base_url = Some(format!("{}/api/v1", fixture.base_url));
            let has_vod =
                expanded_steps.iter().any(|s| s.start.as_ref().and_then(|st| st.vod_object.as_ref()).is_some());
            if !scenario.channels.is_empty() || has_vod {
                let Some(username) = scenario.actors.iter().find_map(|actor| actor.username.as_deref()) else {
                    let err =
                        TestkitError::Configuration("channel or vod scenarios require an actor username".to_owned());
                    let _ = write_report(
                        &scenario,
                        report_directory,
                        RunExit::Failed,
                        Vec::new(),
                        "pre-start",
                        run_id,
                        Some("configuration_error"),
                        Some(&err.to_string()),
                        Some(4),
                    );
                    let _ = fixture.stop().await;
                    return Err(err);
                };
                scenario.tuliprox.playlist_url = Some(format!(
                    "{}/m3u?username={}&password={}",
                    fixture.base_url,
                    url::form_urlencoded::byte_serialize(username.as_bytes()).collect::<String>(),
                    fixture_password(),
                ));
            }
            Some(fixture)
        }
        tuliprox_testkit::config::ExecutionMode::ExistingInstance => None,
    };
    let origin_control_url = fixture.as_ref().map(|f| f.origin_control_url.clone());
    let sut_pid = fixture.as_ref().and_then(tuliprox_testkit::bootstrap::IsolatedFixture::sut_pid);
    let scenario_name_for_err = scenario.name.clone();
    let result = run_controller_scenario(
        scenario,
        report_directory,
        agent_listen,
        origin_control_url.as_deref(),
        run_id,
        sut_pid,
    )
    .await;
    let cleanup = match fixture {
        Some(fixture) => fixture.stop().await,
        None => Ok(()),
    };
    match (result, cleanup) {
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Ok(_), Err(error)) => {
            let _ = write_raw_report(
                &scenario_name_for_err,
                report_directory,
                RunExit::Failed,
                Vec::new(),
                "cleanup",
                run_id,
                Some("cleanup_error"),
                Some(&error.to_string()),
                Some(4),
            );
            Err(error)
        }
        (Err(error), _) => {
            let _ = write_raw_report(
                &scenario_name_for_err,
                report_directory,
                RunExit::Failed,
                Vec::new(),
                "execution_error",
                run_id,
                Some("execution_error"),
                Some(&error.to_string()),
                Some(4),
            );
            Err(error)
        }
    }
}

#[allow(clippy::too_many_lines)]
async fn run_controller_scenario(
    scenario: Scenario,
    report_directory: &std::path::Path,
    agent_listen: SocketAddr,
    origin_control_url: Option<&str>,
    run_id: Option<&str>,
    sut_pid: Option<u32>,
) -> Result<RunExit, TestkitError> {
    if scenario.tuliprox.execution_mode == tuliprox_testkit::config::ExecutionMode::ExistingInstance {
        eprintln!("existing-instance mode is intentionally inconclusive until loaded-policy evidence is available");
        write_report(
            &scenario,
            report_directory,
            RunExit::Inconclusive,
            Vec::new(),
            "unproven-existing-instance-policy",
            run_id,
            Some("execution_mode_unsupported"),
            Some("existing-instance mode is intentionally inconclusive until loaded-policy evidence is available"),
            Some(3),
        )?;
        return Ok(RunExit::Inconclusive);
    }
    let api_base_url = scenario
        .tuliprox
        .api_base_url
        .clone()
        .unwrap_or_else(|| format!("{}/api/v1", scenario.tuliprox.base_url.trim_end_matches('/')));
    let credentials = match (&scenario.tuliprox.admin_username, &scenario.tuliprox.admin_password_env) {
        (Some(username), Some(password_env)) => Some((username.clone(), environment(password_env)?)),
        (None, None) => None,
        _ => {
            return Err(TestkitError::Configuration(
                "admin_username and admin_password_env must be specified together".to_owned(),
            ))
        }
    };
    let mut observer = TuliproxObserver::new(api_base_url, credentials);
    if scenario.policy_contract.as_ref().is_some_and(|c| c.player_api == Some(true)) {
        let client = reqwest::Client::new();
        let login_res = client
            .post(format!("{}/auth/token", scenario.tuliprox.base_url.trim_end_matches('/')))
            .json(&serde_json::json!({
                "username": "admin",
                "password": "admin"
            }))
            .send()
            .await;
        if let Ok(res) = login_res {
            if let Ok(body) = res.json::<serde_json::Value>().await {
                if let Some(token) = body.get("token").and_then(|t| t.as_str()) {
                    observer.set_bearer_token(token.to_owned());
                }
            }
        }
    }
    let policy_hash = match observer.config().await {
        Ok(config) => {
            if let Some(contract) = &scenario.policy_contract {
                match tuliprox_testkit::policy::validate_fixture_policy(contract, &config) {
                    Ok(()) => {}
                    Err(TestkitError::Configuration(error)) => {
                        eprintln!("fixture policy contract rejected: {error}");
                        write_report(
                            &scenario,
                            report_directory,
                            RunExit::Invalid,
                            Vec::new(),
                            "policy-mismatch",
                            run_id,
                            Some("policy_mismatch"),
                            Some(&error),
                            Some(2),
                        )?;
                        return Ok(RunExit::Invalid);
                    }
                    Err(error) => {
                        eprintln!("fixture policy evidence unavailable: {error}");
                        write_report(
                            &scenario,
                            report_directory,
                            RunExit::Inconclusive,
                            Vec::new(),
                            "policy-unreadable",
                            run_id,
                            Some("policy_unreadable"),
                            Some(&error.to_string()),
                            Some(3),
                        )?;
                        return Ok(RunExit::Inconclusive);
                    }
                }
            }
            blake3::hash(config.to_string().as_bytes()).to_hex().to_string()
        }
        Err(error) => {
            eprintln!("configuration observation unavailable: {error}");
            write_report(
                &scenario,
                report_directory,
                RunExit::Inconclusive,
                Vec::new(),
                "unavailable",
                run_id,
                Some("configuration_unavailable"),
                Some(&error.to_string()),
                Some(3),
            )?;
            return Ok(RunExit::Inconclusive);
        }
    };
    let expanded_steps = scenario.expanded_steps()?;
    let requires_discovery = expanded_steps.iter().any(|step| {
        step.start.as_ref().and_then(|start| start.channel.as_ref().or(start.vod_object.as_ref())).is_some()
    });
    let virtual_ids_by_user = if requires_discovery {
        let required_markers = channel_markers(&scenario, &expanded_steps)?;
        let required_vod = vod_objects(&expanded_steps);
        let mut map = HashMap::new();
        let usernames: std::collections::BTreeSet<String> =
            scenario.actors.iter().filter_map(|actor| actor.username.clone()).collect();
        if usernames.is_empty() {
            let playlist_url = scenario.tuliprox.playlist_url.as_deref().ok_or_else(|| {
                TestkitError::Configuration(
                    "channel-based or vod-based starts require tuliprox.playlist_url".to_owned(),
                )
            })?;
            let vids = discover_virtual_ids(playlist_url, &required_markers, &required_vod).await?;
            map.insert(String::new(), vids);
        } else {
            for user in usernames {
                let playlist_url = format!(
                    "{}/m3u?username={}&password={}",
                    scenario.tuliprox.base_url.trim_end_matches('/'),
                    url::form_urlencoded::byte_serialize(user.as_bytes()).collect::<String>(),
                    fixture_password(),
                );
                let user_has_filter = scenario
                    .policy_contract
                    .as_ref()
                    .and_then(|p| p.users.get(&user))
                    .is_some_and(|u| u.filter.is_some());
                match discover_virtual_ids(&playlist_url, &required_markers, &required_vod).await {
                    Ok(vids) => {
                        map.insert(user, vids);
                    }
                    Err(_) if user_has_filter => {
                        // Filtered users are expected to not have all markers in their playlist.
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        map
    } else {
        HashMap::new()
    };
    if scenario.tuliprox.failover_groups.is_some() {
        wait_for_failover_groups(&observer).await?;
    }
    let origin_observer = origin_control_url.map(OriginObserver::new);
    let controller_state = start_controller_transport(agent_listen, &scenario.name).await?;
    wait_for_required_agents(&controller_state, &scenario.agents.required).await?;
    let (stop_lease_renewals, lease_stop) = watch::channel(false);
    let lease_renewal_task =
        start_agent_lease_renewals(controller_state.clone(), &scenario.agents.required, lease_stop);
    let execution_result = execute_scenario_steps(
        &scenario,
        &expanded_steps,
        &observer,
        origin_observer.as_ref(),
        &controller_state,
        &virtual_ids_by_user,
        sut_pid,
    )
    .await;
    let _ = stop_lease_renewals.send(true);
    let lease_result = lease_renewal_task
        .await
        .map_err(|error| TestkitError::Protocol(format!("agent lease renewal task failed: {error}")))?;
    let (any_failed, observations_incomplete, events) = execution_result?;
    lease_result?;
    let (outcome, exit_code, error_kind, error_message) = if any_failed {
        (RunExit::Failed, Some(1), Some("assertion_failed"), Some("one or more scenario steps failed"))
    } else if observations_incomplete {
        (RunExit::Inconclusive, Some(3), Some("incomplete_observations"), Some("scenario observations were incomplete"))
    } else {
        (RunExit::Passed, Some(0), None, None)
    };
    write_report(
        &scenario,
        report_directory,
        outcome,
        events,
        &policy_hash,
        run_id,
        error_kind,
        error_message,
        exit_code,
    )?;
    Ok(outcome)
}

fn channel_markers(scenario: &Scenario, steps: &[tuliprox_testkit::config::Step]) -> Result<Vec<u32>, TestkitError> {
    let mut markers =
        steps
            .iter()
            .filter_map(|step| step.start.as_ref())
            .filter_map(|start| start.channel.as_deref())
            .map(|channel| {
                scenario.channels.get(channel).map(|definition| definition.origin_marker).ok_or_else(|| {
                    TestkitError::Configuration(format!("channel {channel} is not defined by the scenario"))
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
    markers.sort_unstable();
    markers.dedup();
    Ok(markers)
}

fn vod_objects(steps: &[tuliprox_testkit::config::Step]) -> Vec<String> {
    let mut vods = steps
        .iter()
        .filter_map(|step| step.start.as_ref())
        .filter_map(|start| start.vod_object.as_deref())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    vods.sort_unstable();
    vods.dedup();
    vods
}

async fn discover_virtual_ids(
    playlist_url: &str,
    required_markers: &[u32],
    required_vod_objects: &[String],
) -> Result<VirtualIdMap, TestkitError> {
    let deadline = tokio::time::Instant::now() + PLAYLIST_DISCOVERY_TIMEOUT;
    let client = reqwest::Client::new();
    loop {
        let last_reason = match client.get(playlist_url).send().await {
            Ok(response) => match response.error_for_status() {
                Ok(response) => match response.text().await {
                    Ok(playlist) => match VirtualIdMap::from_m3u(&playlist) {
                        Ok(virtual_ids) => {
                            let missing = required_markers
                                .iter()
                                .copied()
                                .filter(|marker| virtual_ids.playback_url(*marker).is_err())
                                .collect::<Vec<_>>();
                            let missing_vod = required_vod_objects
                                .iter()
                                .filter(|name| virtual_ids.named_playback_url(name).is_err())
                                .collect::<Vec<_>>();
                            if missing.is_empty() && missing_vod.is_empty() {
                                return Ok(virtual_ids);
                            }
                            format!("playlist has not published markers {missing:?} or vod {missing_vod:?}")
                        }
                        Err(error) => error.to_string(),
                    },
                    Err(error) => error.to_string(),
                },
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!(
                "Tuliprox did not publish the required virtual IDs within {} seconds: {last_reason}",
                PLAYLIST_DISCOVERY_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The playlist output is written before the failover group store is published. A playback that
/// starts in between is classified as a plain channel, so group scenarios wait for the store of
/// the fixture target `testkit` (see `bootstrap.rs`).
async fn wait_for_failover_groups(observer: &TuliproxObserver) -> Result<(), TestkitError> {
    let deadline = tokio::time::Instant::now() + PLAYLIST_DISCOVERY_TIMEOUT;
    loop {
        let last_reason = match observer.get_json("failover/groups?target=testkit").await {
            Ok(body) if body["groups"].as_array().is_some_and(|groups| !groups.is_empty()) => return Ok(()),
            Ok(_) => "failover group list is empty".to_owned(),
            Err(error) => error.to_string(),
        };
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!(
                "Tuliprox did not publish failover groups within {} seconds: {last_reason}",
                PLAYLIST_DISCOVERY_TIMEOUT.as_secs()
            )));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn start_agent_lease_renewals(
    controller_state: ControllerState,
    agent_ids: &[String],
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<Result<(), TestkitError>> {
    const LEASE_DURATION: Duration = Duration::from_secs(15);
    let agents = agent_ids.iter().cloned().map(AgentId::new).collect::<Vec<_>>();
    tokio::spawn(async move {
        for agent in &agents {
            dispatch_run_lease(&controller_state, agent, LEASE_DURATION, true).await?;
        }
        let mut interval = tokio::time::interval(LEASE_DURATION / 3);
        interval.tick().await;
        loop {
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return Ok(());
                    }
                }
                _ = interval.tick() => {
                    for agent in &agents {
                        dispatch_run_lease(&controller_state, agent, LEASE_DURATION, false).await?;
                    }
                }
            }
        }
    })
}

async fn dispatch_run_lease(
    controller_state: &ControllerState,
    agent: &AgentId,
    lease_duration: Duration,
    initial: bool,
) -> Result<(), TestkitError> {
    let sequence = controller_state.next_command_sequence();
    let command_id = format!("lease-{}-{sequence}", agent.0);
    let lease_millis = u64::try_from(lease_duration.as_millis()).unwrap_or(u64::MAX);
    controller_state
        .dispatch(
            agent,
            Envelope {
                schema_version: 1,
                run_id: controller_state.run_id(),
                run_generation: 1,
                message_id: command_id.clone(),
                agent_id: AgentId::new("controller"),
                agent_boot_id: "controller-boot".to_owned(),
                source_sequence: sequence,
                caused_by_command_id: Some(CommandId::new(command_id)),
                local_elapsed_nanos: 0,
                payload: if initial {
                    ControlCommand::ConfigureRun { lease_millis }
                } else {
                    ControlCommand::RenewRunLease { lease_millis }
                },
            },
        )
        .await
}

#[allow(clippy::too_many_arguments)]
/// Origin marker of a live or HLS request path (`/live/{marker}.ts`, `/hls/{marker}/...`).
fn origin_path_marker(path: &str) -> Option<u32> {
    let rest = path.strip_prefix("/live/").or_else(|| path.strip_prefix("/hls/"))?;
    rest.split(['/', '.', '?']).next()?.parse().ok()
}

/// True for an HLS media segment request (`/hls/{marker}/{sequence}.ts`), not a manifest.
fn is_hls_segment_path(path: &str) -> bool { path.starts_with("/hls/") && has_segment_extension(path) }

/// Latest origin request account whose path matches the scoped marker.
///
/// `segment_only` restricts the match to HLS media segment requests so a scenario can prove
/// segment-level failover without a later manifest refresh shadowing the media evidence.
#[expect(
    clippy::option_option,
    reason = "None: no matching request; Some(None): the latest matching request carried no account."
)]
fn latest_account(events: &[OriginEvent], marker: Option<u32>, segment_only: bool) -> Option<Option<&str>> {
    events.iter().rev().find_map(|event| match &event.kind {
        OriginEventKind::RequestStarted { path, account, .. } => {
            let path_matches = if segment_only {
                is_hls_segment_path(path)
            } else {
                path.starts_with("/live/") || path.starts_with("/vod/") || path.starts_with("/hls/")
            };
            (path_matches && marker.is_none_or(|marker| origin_path_marker(path) == Some(marker)))
                .then_some(account.as_deref())
        }
        _ => None,
    })
}

/// Whether a failed HLS segment request of `account` (answered without a body and without a limit
/// rejection) is the last segment request of that account before another account serves one, i.e. a
/// segment failure triggered the handoff. Members may rotate earlier for other reasons, so this is
/// an ordered failure-to-handoff pair, not a comparison of first events. The handoff request must
/// itself start a body, otherwise playback did not actually continue on the other member.
fn segment_failure_precedes_handoff(events: &[OriginEvent], marker: Option<u32>, account: &str) -> bool {
    let body_started: HashSet<(u64, u64)> = events
        .iter()
        .filter_map(|event| match &event.kind {
            OriginEventKind::BodyStarted { conn_id, request_id, .. } => Some((*conn_id, *request_id)),
            _ => None,
        })
        .collect();
    let answered: HashSet<(u64, u64)> = events
        .iter()
        .filter_map(|event| match &event.kind {
            OriginEventKind::BodyStarted { conn_id, request_id, .. }
            | OriginEventKind::LimitRejected { conn_id, request_id, .. } => Some((*conn_id, *request_id)),
            _ => None,
        })
        .collect();
    let mut failed_last = false;
    for event in events {
        let OriginEventKind::RequestStarted { conn_id, request_id, path, account: request_account, .. } = &event.kind
        else {
            continue;
        };
        if !is_hls_segment_path(path) || marker.is_some_and(|marker| origin_path_marker(path) != Some(marker)) {
            continue;
        }
        if request_account.as_deref() == Some(account) {
            failed_last = !answered.contains(&(*conn_id, *request_id));
        } else if failed_last && request_account.is_some() && body_started.contains(&(*conn_id, *request_id)) {
            return true;
        }
    }
    false
}

/// Returns the number of active streams and the number of distinct shared stream ids among them.
fn count_shared_streams(streams: &serde_json::Value) -> (usize, usize) {
    let Some(list) = streams.as_array() else {
        return (0, 0);
    };
    let ids: HashSet<u64> = list
        .iter()
        .filter_map(|stream| {
            let channel = stream.get("channel")?;
            if channel.get("shared").and_then(serde_json::Value::as_bool) != Some(true) {
                return None;
            }
            channel.get("shared_stream_id").and_then(serde_json::Value::as_u64)
        })
        .collect();
    (list.len(), ids.len())
}

/// `marker` scopes `latest_request_account` to the started channel, so reloads of other
/// playbacks that are still held do not count as the latest request.
#[allow(clippy::too_many_arguments)]
async fn check_origin_assertions<'a>(
    step_id: &'a str,
    marker: Option<u32>,
    assert_origin: &tuliprox_testkit::config::AssertOrigin,
    obs: &OriginObserver,
    origin_run_id: &str,
    events: &mut Vec<(&'a str, &'static str)>,
    any_failed: &mut bool,
    observations_incomplete: &mut bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(stats) = obs.stats(origin_run_id).await {
            let body_matches =
                assert_origin.active_body.is_none_or(|expected| stats.active_body_connections == expected);
            if body_matches || tokio::time::Instant::now() >= deadline {
                if let Some(max_tcp) = assert_origin.max_active_tcp {
                    if stats.max_active_tcp_connections > max_tcp {
                        *any_failed = true;
                        events.push((step_id, "origin_peak_tcp_exceeded"));
                    }
                }
                if let Some(max_body) = assert_origin.max_active_body {
                    if stats.max_active_body_connections > max_body {
                        *any_failed = true;
                        events.push((step_id, "origin_peak_body_exceeded"));
                    }
                }
                if let Some(act_body) = assert_origin.active_body {
                    if stats.active_body_connections != act_body {
                        *any_failed = true;
                        events.push((step_id, "origin_active_body_mismatch"));
                    }
                }
                let check_evictions = assert_origin.no_evictions.unwrap_or(false);
                let check_rejections = assert_origin.no_limit_rejections.unwrap_or(false);
                let check_account = assert_origin.latest_request_account.as_deref();
                let check_segment_account = assert_origin.latest_segment_account.as_deref();
                let check_segment_failure = assert_origin.segment_failure_before_handoff_from.as_deref();
                if check_evictions
                    || check_rejections
                    || check_account.is_some()
                    || check_segment_account.is_some()
                    || check_segment_failure.is_some()
                {
                    if let Ok(evts) = obs.events(origin_run_id).await {
                        if check_evictions
                            && evts.iter().any(|e| matches!(e.kind, OriginEventKind::EvictionTriggered { .. }))
                        {
                            *any_failed = true;
                            events.push((step_id, "origin_eviction_observed"));
                        }
                        if check_rejections
                            && evts.iter().any(|e| matches!(e.kind, OriginEventKind::LimitRejected { .. }))
                        {
                            *any_failed = true;
                            events.push((step_id, "origin_rejection_observed"));
                        }
                        if let Some(expected_account) = check_account {
                            if latest_account(&evts, marker, false) != Some(Some(expected_account)) {
                                *any_failed = true;
                                events.push((step_id, "origin_request_account_mismatch"));
                            }
                        }
                        if let Some(expected_account) = check_segment_account {
                            if latest_account(&evts, marker, true) != Some(Some(expected_account)) {
                                *any_failed = true;
                                events.push((step_id, "origin_segment_account_mismatch"));
                            }
                        }
                        if let Some(failed_account) = check_segment_failure {
                            if !segment_failure_precedes_handoff(&evts, marker, failed_account) {
                                *any_failed = true;
                                events.push((step_id, "origin_segment_failure_before_handoff_missing"));
                            }
                        }
                    } else {
                        *observations_incomplete = true;
                        events.push((step_id, "origin_events_unavailable"));
                    }
                }
                check_stalker_assertions(
                    step_id,
                    assert_origin,
                    obs,
                    origin_run_id,
                    events,
                    any_failed,
                    observations_incomplete,
                )
                .await;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        } else {
            if tokio::time::Instant::now() >= deadline {
                *observations_incomplete = true;
                events.push((step_id, "origin_stats_unavailable"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

/// Verifies what the emulated Stalker portal was asked for.
///
/// Playback resolution is only observable there: the portal sees one `create_link` per
/// resolution attempt and knows which markers were answered, so a scenario can prove that a
/// playback resolved the requested channel's own stored command — and that a stale-session
/// refusal was followed by a re-handshake and a retry.
async fn check_stalker_assertions<'a>(
    step_id: &'a str,
    assert_origin: &tuliprox_testkit::config::AssertOrigin,
    obs: &OriginObserver,
    origin_run_id: &str,
    events: &mut Vec<(&'a str, &'static str)>,
    any_failed: &mut bool,
    observations_incomplete: &mut bool,
) {
    if !stalker_assertions_present(assert_origin) {
        return;
    }
    let Ok(stats) = obs.stalker_stats(origin_run_id).await else {
        *observations_incomplete = true;
        events.push((step_id, "stalker_portal_stats_unavailable"));
        return;
    };
    if assert_origin.stalker_handshakes_at_least.is_some_and(|expected| stats.handshakes < expected) {
        *any_failed = true;
        events.push((step_id, "stalker_handshakes_below_expected"));
    }
    if assert_origin.stalker_create_links_at_least.is_some_and(|expected| stats.create_links < expected) {
        *any_failed = true;
        events.push((step_id, "stalker_create_links_below_expected"));
    }
    if assert_origin.stalker_token_refusals_at_least.is_some_and(|expected| stats.token_refusals < expected) {
        *any_failed = true;
        events.push((step_id, "stalker_token_refusals_below_expected"));
    }
    if let Some(expected) = assert_origin.stalker_create_link_markers.as_ref() {
        let mut expected = expected.clone();
        expected.sort_unstable();
        expected.dedup();
        if expected != stats.resolved_markers {
            *any_failed = true;
            events.push((step_id, "stalker_resolved_markers_mismatch"));
        }
    }
    if let Some(expected) = assert_origin.stalker_descriptor_markers.as_ref() {
        let mut expected = expected.clone();
        expected.sort_unstable();
        expected.dedup();
        if expected != stats.resolved_descriptor_markers {
            *any_failed = true;
            events.push((step_id, "stalker_descriptor_markers_mismatch"));
        }
    }
    if let Some(expected) = assert_origin.stalker_raw_command_markers.as_ref() {
        let mut expected = expected.clone();
        expected.sort_unstable();
        expected.dedup();
        if expected != stats.resolved_raw_command_markers {
            *any_failed = true;
            events.push((step_id, "stalker_raw_command_markers_mismatch"));
        }
    }
}

fn origin_stats_needed(condition: &tuliprox_testkit::config::AssertOrigin) -> bool {
    condition.max_active_tcp.is_some() || condition.max_active_body.is_some() || condition.active_body.is_some()
}

fn origin_events_needed(condition: &tuliprox_testkit::config::AssertOrigin) -> bool {
    condition.no_evictions.is_some()
        || condition.no_limit_rejections.is_some()
        || condition.latest_request_account.is_some()
        || condition.latest_segment_account.is_some()
        || condition.segment_failure_before_handoff_from.is_some()
}

fn stalker_assertions_present(condition: &tuliprox_testkit::config::AssertOrigin) -> bool {
    condition.stalker_handshakes_at_least.is_some()
        || condition.stalker_create_links_at_least.is_some()
        || condition.stalker_token_refusals_at_least.is_some()
        || condition.stalker_create_link_markers.is_some()
        || condition.stalker_descriptor_markers.is_some()
        || condition.stalker_raw_command_markers.is_some()
}

fn stalker_condition_matches(
    assert_origin: &tuliprox_testkit::config::AssertOrigin,
    stats: &StalkerPortalStats,
) -> bool {
    if assert_origin.stalker_handshakes_at_least.is_some_and(|expected| stats.handshakes < expected) {
        return false;
    }
    if assert_origin.stalker_create_links_at_least.is_some_and(|expected| stats.create_links < expected) {
        return false;
    }
    if assert_origin.stalker_token_refusals_at_least.is_some_and(|expected| stats.token_refusals < expected) {
        return false;
    }
    if let Some(expected) = assert_origin.stalker_create_link_markers.as_ref() {
        let mut exp = expected.clone();
        exp.sort_unstable();
        exp.dedup();
        if exp != stats.resolved_markers {
            return false;
        }
    }
    if let Some(expected) = assert_origin.stalker_descriptor_markers.as_ref() {
        let mut exp = expected.clone();
        exp.sort_unstable();
        exp.dedup();
        if exp != stats.resolved_descriptor_markers {
            return false;
        }
    }
    if let Some(expected) = assert_origin.stalker_raw_command_markers.as_ref() {
        let mut exp = expected.clone();
        exp.sort_unstable();
        exp.dedup();
        if exp != stats.resolved_raw_command_markers {
            return false;
        }
    }
    true
}

fn origin_condition_matches(
    assert_origin: &tuliprox_testkit::config::AssertOrigin,
    marker: Option<u32>,
    stats: Option<&OriginStats>,
    events: &[OriginEvent],
    stalker_stats: Option<&StalkerPortalStats>,
) -> bool {
    if let Some(stats) = stats {
        if let Some(max_tcp) = assert_origin.max_active_tcp {
            if stats.max_active_tcp_connections > max_tcp {
                return false;
            }
        }
        if let Some(max_body) = assert_origin.max_active_body {
            if stats.max_active_body_connections > max_body {
                return false;
            }
        }
        if let Some(act_body) = assert_origin.active_body {
            if stats.active_body_connections != act_body {
                return false;
            }
        }
    } else if origin_stats_needed(assert_origin) {
        return false;
    }

    if assert_origin.no_evictions == Some(true)
        && events.iter().any(|e| matches!(e.kind, OriginEventKind::EvictionTriggered { .. }))
    {
        return false;
    }
    if assert_origin.no_limit_rejections == Some(true)
        && events.iter().any(|e| matches!(e.kind, OriginEventKind::LimitRejected { .. }))
    {
        return false;
    }
    if let Some(expected) = assert_origin.latest_request_account.as_deref() {
        if latest_account(events, marker, false) != Some(Some(expected)) {
            return false;
        }
    }
    if let Some(expected) = assert_origin.latest_segment_account.as_deref() {
        if latest_account(events, marker, true) != Some(Some(expected)) {
            return false;
        }
    }
    if let Some(failed_account) = assert_origin.segment_failure_before_handoff_from.as_deref() {
        if !segment_failure_precedes_handoff(events, marker, failed_account) {
            return false;
        }
    }
    if stalker_assertions_present(assert_origin) {
        let Some(s_stats) = stalker_stats else {
            return false;
        };
        if !stalker_condition_matches(assert_origin, s_stats) {
            return false;
        }
    }
    true
}

fn bounded_deadline(timeout_millis: u64) -> Result<tokio::time::Instant, TestkitError> {
    if timeout_millis > tuliprox_testkit::config::MAX_STEP_TIMEOUT_MILLIS {
        return Err(TestkitError::Configuration(format!(
            "timeout_millis {timeout_millis} exceeds maximum {}",
            tuliprox_testkit::config::MAX_STEP_TIMEOUT_MILLIS
        )));
    }
    tokio::time::Instant::now()
        .checked_add(Duration::from_millis(timeout_millis))
        .ok_or_else(|| TestkitError::Configuration(format!("timeout_millis {timeout_millis} overflows clock")))
}

async fn sleep_poll_step(poll_interval: Duration, deadline: tokio::time::Instant) {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    tokio::time::sleep(poll_interval.min(remaining)).await;
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_origin_condition<'a>(
    step_id: &'a str,
    await_origin: &tuliprox_testkit::config::AwaitOrigin,
    obs: &OriginObserver,
    origin_run_id: &str,
    events: &mut Vec<(&'a str, &'static str)>,
    any_failed: &mut bool,
    observations_incomplete: &mut bool,
) {
    let millis = await_origin
        .timeout_millis
        .unwrap_or(tuliprox_testkit::config::AwaitOrigin::DEFAULT_TIMEOUT_MILLIS)
        .min(tuliprox_testkit::config::MAX_STEP_TIMEOUT_MILLIS);
    let timeout = Duration::from_millis(millis);
    let deadline = tokio::time::Instant::now() + timeout;
    let needs_stats = origin_stats_needed(&await_origin.condition);
    let needs_events = origin_events_needed(&await_origin.condition);
    let needs_stalker = stalker_assertions_present(&await_origin.condition);

    loop {
        let stats = if needs_stats { obs.stats(origin_run_id).await.ok() } else { None };
        let evts = if needs_events { obs.events(origin_run_id).await.ok() } else { None };
        let stalker = if needs_stalker { obs.stalker_stats(origin_run_id).await.ok() } else { None };

        let fetch_successful = (!needs_stats || stats.is_some())
            && (!needs_events || evts.is_some())
            && (!needs_stalker || stalker.is_some());

        if fetch_successful
            && origin_condition_matches(
                &await_origin.condition,
                None,
                stats.as_ref(),
                evts.as_deref().unwrap_or(&[]),
                stalker.as_ref(),
            )
        {
            events.push((step_id, "origin_condition_satisfied"));
            return;
        }

        if tokio::time::Instant::now() >= deadline {
            check_origin_assertions(
                step_id,
                None,
                &await_origin.condition,
                obs,
                origin_run_id,
                events,
                any_failed,
                observations_incomplete,
            )
            .await;
            *any_failed = true;
            events.push((step_id, "origin_condition_timeout"));
            return;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Verifies the SUT's user-side accounting (`active_users`, `active_user_connections`)
/// after a step, polling briefly so an in-flight cleanup does not fail the check.
async fn check_runtime_assertions<'a>(
    step_id: &'a str,
    assertions: &RuntimeAssertions,
    observer: &TuliproxObserver,
    events: &mut Vec<(&'a str, &'static str)>,
    any_failed: &mut bool,
    observations_incomplete: &mut bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if let Ok(status) = observer.status().await {
            let users = status.get("active_users").and_then(serde_json::Value::as_u64);
            let connections = status.get("active_user_connections").and_then(serde_json::Value::as_u64);
            let (Some(users), Some(connections)) = (users, connections) else {
                *observations_incomplete = true;
                events.push((step_id, "runtime_user_counts_unavailable"));
                return;
            };
            let users_ok = assertions.active_users.is_none_or(|expected| users == expected as u64);
            let connections_ok =
                assertions.active_user_connections.is_none_or(|expected| connections == expected as u64);
            let (streams_ok, shared_ok) =
                if assertions.active_streams.is_none() && assertions.distinct_shared_streams.is_none() {
                    (true, true)
                } else if let Ok(streams) = observer.streams().await {
                    let (active, shared) = count_shared_streams(&streams);
                    (
                        assertions.active_streams.is_none_or(|expected| active == expected),
                        assertions.distinct_shared_streams.is_none_or(|expected| shared == expected),
                    )
                } else {
                    (assertions.active_streams.is_none(), assertions.distinct_shared_streams.is_none())
                };
            let provider_ok = if let Some(expected) = assertions.provider_connections {
                provider_slot_count(&status).is_ok_and(|slots| slots == expected)
            } else {
                true
            };
            if (users_ok && connections_ok && streams_ok && shared_ok && provider_ok)
                || tokio::time::Instant::now() >= deadline
            {
                if !streams_ok {
                    *any_failed = true;
                    events.push((step_id, "runtime_active_streams_mismatch"));
                }
                if !shared_ok {
                    *any_failed = true;
                    events.push((step_id, "runtime_distinct_shared_streams_mismatch"));
                }
                if !users_ok {
                    *any_failed = true;
                    events.push((step_id, "runtime_active_users_mismatch"));
                }
                if !connections_ok {
                    *any_failed = true;
                    events.push((step_id, "runtime_active_user_connections_mismatch"));
                }
                if !provider_ok {
                    *any_failed = true;
                    events.push((step_id, "runtime_provider_connections_mismatch"));
                }
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        } else if tokio::time::Instant::now() >= deadline {
            *observations_incomplete = true;
            events.push((step_id, "runtime_status_unavailable"));
            return;
        } else {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

async fn check_manifest_assertion<'a>(
    http_client: &reqwest::Client,
    manifest_url: &str,
    expected_content: &str,
    step_id: &'a str,
    events: &mut Vec<(&'a str, &'static str)>,
    any_failed: &mut bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut last_body = String::new();
    let mut matched = false;
    while tokio::time::Instant::now() < deadline {
        if let Ok(resp) = http_client.get(manifest_url).send().await {
            // A failed body read only retries; the empty text is no answer.
            if let Ok(body) = resp.text().await {
                if body.contains(expected_content) {
                    matched = true;
                    break;
                }
                last_body = body;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if matched {
        events.push((step_id, "assert_manifest_success"));
    } else {
        eprintln!(
            "step {step_id} assert_manifest_contains failed: expected to contain '{expected_content}', got: {last_body}"
        );
        *any_failed = true;
        events.push((step_id, "assert_manifest_mismatch"));
    }
}

/// One held TV listen: the fetched media playlist and the sealed
/// segment URLs it carried, plus the actor identity that fetched
/// them (segment fetches must present the same viewer session).
struct TvPlayback {
    segment_urls: Vec<String>,
    user_agent: String,
}

/// One held radio listen: the reader task and the buffered head
/// of the stream, enough for the ICY block at byte 16000.
struct RadioPlayback {
    task: tokio::task::JoinHandle<()>,
    buffer: Arc<std::sync::Mutex<Vec<u8>>>,
    /// The `icy-metaint` the response advertised, if any.
    icy_metaint: Option<u64>,
}

/// The documented ICY metadata interval.
const DOCUMENTED_ICY_METAINT: u64 = 16_000;

/// One held TV TS listen: the reader task draining the continuous
/// stream and the buffered head (capped at 1 MiB, enough for the
/// sync-byte assertions).
struct TvTsPlayback {
    task: tokio::task::JoinHandle<()>,
    buffer: Arc<std::sync::Mutex<Vec<u8>>>,
    total_bytes: Arc<std::sync::atomic::AtomicU64>,
}

/// Extracts the `StreamTitle` of the ICY metadata block that
/// starts at the advertised interval. Returns none while the
/// block is incomplete.
#[cfg(test)]
fn parse_icy_stream_title(bytes: &[u8], metaint: usize) -> Option<String> {
    let length_units = *bytes.get(metaint)? as usize;
    if length_units == 0 {
        return None;
    }
    let start = metaint + 1;
    let end = start.checked_add(length_units.checked_mul(16)?)?;
    icy_block_title(bytes.get(start..end)?)
}

fn icy_block_title(block: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(block);
    let text = text.trim_end_matches('\0');
    let prefix = "StreamTitle='";
    let title_start = text.find(prefix)? + prefix.len();
    let title_end = title_start + text[title_start..].find('\'')?;
    Some(text[title_start..title_end].to_owned())
}

/// Every complete ICY metadata block title in arrival order. Blocks
/// advance by the audio interval, the length byte, and the block
/// length; a zero-length block (title unchanged) contributes no
/// title, and an incomplete trailing block ends the scan.
fn icy_stream_titles(bytes: &[u8], metaint: usize) -> Vec<String> {
    let mut titles = Vec::new();
    let mut offset = metaint;
    while offset < bytes.len() {
        let Some(length_units) = bytes.get(offset).map(|byte| usize::from(*byte)) else { break };
        let start = offset + 1;
        let Some(end) = length_units.checked_mul(16).and_then(|block_len| start.checked_add(block_len)) else { break };
        if length_units == 0 {
            offset = end + metaint;
            continue;
        }
        let Some(block) = bytes.get(start..end) else { break };
        if let Some(title) = icy_block_title(block) {
            titles.push(title);
        }
        offset = end + metaint;
    }
    titles
}

/// Counts running processes whose command line references the
/// fixture media directory and an ffmpeg binary. None when the
/// process table is unreadable on this platform.
/// True when every complete 188-byte packet starts with the sync
/// byte `0x47`.
fn valid_ts_sync(bytes: &[u8]) -> bool {
    let complete = bytes.len() / 188 * 188;
    complete > 0 && bytes[..complete].chunks(188).all(|packet| packet.first() == Some(&0x47))
}

/// True when a TV media playlist carries at least one segment:
/// an `#EXTINF:` line followed by a URI line naming a channel
/// segment. A segment is a raw `seg-` name or a rewritten channel
/// HLS route URI (`/hls/.../<token>.ts`, never the `/cvs/hls/`
/// error-video tail), always with a `.ts` suffix. Segment durations
/// vary, so the duration text itself never gates acceptance. A
/// live playlist never carries `#EXT-X-ENDLIST`; terminal error
/// manifests do, so their presence rejects the playlist.
fn playlist_has_tv_segments(body: &str) -> bool {
    if body.lines().any(|line| line.trim() == "#EXT-X-ENDLIST") {
        return false;
    }
    let mut pending_extinf = false;
    for line in body.lines() {
        let line = line.trim();
        if line.starts_with("#EXTINF:") {
            pending_extinf = true;
        } else if pending_extinf && !line.is_empty() && !line.starts_with('#') {
            let uri_path = line.split('?').next().unwrap_or(line);
            let is_ts_segment =
                std::path::Path::new(uri_path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ts"));
            let is_hls_route = uri_path.contains("/hls/") && !uri_path.contains("/cvs/hls/");
            if is_ts_segment && (uri_path.contains("seg-") || is_hls_route) {
                return true;
            }
            pending_extinf = false;
        }
    }
    false
}

/// True when a response content type names a video stream.
/// Admission failures answer HTTP 200 with the error video, so
/// only a non-video success counts as accepted audio.
fn content_type_is_video(content_type: Option<&str>) -> bool {
    content_type.is_some_and(|value| value.contains("video"))
}

/// True when `count` satisfies every bound that is set.
/// Validation rejects a step with both bounds unset first.
fn count_matches(count: usize, equals: Option<usize>, max: Option<usize>) -> bool {
    equals.is_none_or(|expected| count == expected) && max.is_none_or(|limit| count <= limit)
}

/// Counts running channel TS remux processes: ffmpeg command
/// lines reading the segment pipe (`pipe:0`) and writing the
/// mpegts muxer. The remuxer carries no file path, so the pipe
/// shape is the marker. None when the process table is
/// unreadable on this platform.
fn count_remux_processes(sut_pid: Option<u32>) -> Option<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else { continue };
        if !name.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        if !proc_is_child_of(&entry.path(), sut_pid) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else { continue };
        let cmdline = String::from_utf8_lossy(&cmdline);
        if cmdline.contains("ffmpeg") && cmdline.contains("mpegts") && cmdline.contains("pipe:0") {
            count += 1;
        }
    }
    Some(count)
}

fn is_encoder_cmdline(cmdline: &str, media_dir: &str, is_radio: bool) -> bool {
    if !cmdline.contains("ffmpeg") {
        return false;
    }
    if is_radio {
        cmdline.contains("pipe:0") && (cmdline.contains("libmp3lame") || cmdline.contains("aac"))
    } else {
        cmdline.contains(media_dir)
    }
}

fn proc_is_child_of(proc_dir: &std::path::Path, sut_pid: Option<u32>) -> bool {
    let Some(expected_ppid) = sut_pid else { return true };
    let Ok(stat) = std::fs::read_to_string(proc_dir.join("stat")) else { return false };
    let Some(after_comm) = stat.rfind(')').and_then(|idx| stat.get(idx + 1..)) else { return false };
    after_comm
        .split_whitespace()
        .nth(1)
        .and_then(|ppid| ppid.parse::<u32>().ok())
        .is_some_and(|ppid| ppid == expected_ppid)
}

fn count_encoder_processes(media_dir: &str, is_radio: bool, sut_pid: Option<u32>) -> Option<usize> {
    let mut count = 0;
    for entry in std::fs::read_dir("/proc").ok()? {
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(ToOwned::to_owned) else { continue };
        if !name.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        if !proc_is_child_of(&entry.path(), sut_pid) {
            continue;
        }
        let Ok(cmdline) = std::fs::read(entry.path().join("cmdline")) else { continue };
        let cmdline = String::from_utf8_lossy(&cmdline);
        if is_encoder_cmdline(&cmdline, media_dir, is_radio) {
            count += 1;
        }
    }
    Some(count)
}

const MAX_PLAYBACK_HEAD_BYTES: usize = 1_048_576;

fn append_capped_head(buffer: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining > 0 {
        let take = chunk.len().min(remaining);
        buffer.extend_from_slice(&chunk[..take]);
    }
}

fn spawn_playback_reader(
    response: reqwest::Response,
    buffer: Arc<std::sync::Mutex<Vec<u8>>>,
    total_bytes: Option<Arc<std::sync::atomic::AtomicU64>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stream = response.bytes_stream();
        while let Some(Ok(chunk)) = stream.next().await {
            if let Some(counter) = &total_bytes {
                counter.fetch_add(chunk.len() as u64, std::sync::atomic::Ordering::Relaxed);
            }
            let mut guard = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            append_capped_head(&mut guard, &chunk, MAX_PLAYBACK_HEAD_BYTES);
        }
    })
}

async fn abort_playback_task(task: tokio::task::JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

fn extinf_title(line: &str) -> Option<&str> {
    let mut in_quotes = false;
    for (idx, byte) in line.bytes().enumerate() {
        match byte {
            b'"' => in_quotes = !in_quotes,
            b',' if !in_quotes => return Some(line[idx + 1..].trim()),
            _ => {}
        }
    }
    None
}

async fn fetch_m3u_entry_url(
    client: &reqwest::Client,
    scenario: &Scenario,
    username: &str,
    entry_name: &str,
    kind_label: &str,
    missing_error: String,
) -> Result<String, TestkitError> {
    let playlist_url = format!(
        "{}/m3u?username={}&password={}",
        scenario.tuliprox.base_url.trim_end_matches('/'),
        url::form_urlencoded::byte_serialize(username.as_bytes()).collect::<String>(),
        fixture_password(),
    );
    let playlist = client
        .get(&playlist_url)
        .send()
        .await
        .map_err(|e| TestkitError::Protocol(format!("{kind_label} playlist fetch failed: {e}")))?
        .error_for_status()
        .map_err(|e| TestkitError::Protocol(format!("{kind_label} playlist fetch failed: {e}")))?
        .text()
        .await
        .map_err(|e| TestkitError::Protocol(format!("{kind_label} playlist read failed: {e}")))?;
    let expected = entry_name.trim();
    let mut lines = playlist.lines();
    while let Some(raw_line) = lines.next() {
        let line = raw_line.trim();
        if line.starts_with("#EXTINF") && extinf_title(line) == Some(expected) {
            for next in lines.by_ref() {
                let next = next.trim();
                if next.is_empty() || next.starts_with('#') {
                    continue;
                }
                if next.starts_with("http://") || next.starts_with("https://") {
                    return Ok(next.to_owned());
                }
                let base = scenario.tuliprox.base_url.trim_end_matches('/');
                return Ok(format!("{base}/{next}", next = next.trim_start_matches('/')));
            }
        }
    }
    Err(TestkitError::Protocol(missing_error))
}

/// Resolves the stream URL of one station from the M3U playlist
/// of one actor, by station name.
async fn radio_stream_url(
    client: &reqwest::Client,
    scenario: &Scenario,
    username: &str,
) -> Result<String, TestkitError> {
    let station = scenario
        .radio
        .as_ref()
        .ok_or_else(|| TestkitError::Configuration("radio scenario has no radio block".to_owned()))?
        .station_name
        .clone();
    fetch_m3u_entry_url(
        client,
        scenario,
        username,
        &station,
        "radio",
        format!("station {station} not found in the M3U playlist"),
    )
    .await
}

/// Resolves the HLS stream URL of one TV channel from the M3U
/// playlist of one actor, by channel name. The published playlist
/// URL may carry any extension; TV channels serve `.m3u8` and `.ts`.
async fn tv_channel_url(
    client: &reqwest::Client,
    scenario: &Scenario,
    username: &str,
    extension: &str,
) -> Result<String, TestkitError> {
    let channel = scenario
        .tv
        .as_ref()
        .ok_or_else(|| TestkitError::Configuration("tv scenario has no tv block".to_owned()))?
        .channel_name
        .clone();
    let raw = fetch_m3u_entry_url(
        client,
        scenario,
        username,
        &channel,
        "tv",
        format!("channel {channel} not found in the M3U playlist"),
    )
    .await?;
    Ok(force_extension(&raw, extension))
}

/// Replaces the path extension of a stream URL with the given
/// extension (without a leading dot).
fn force_extension(url: &str, extension: &str) -> String {
    let (without_query, query) = match url.split_once('?') {
        Some((u, q)) => (u, Some(q)),
        None => (url, None),
    };
    let last_slash = without_query.rfind('/').unwrap_or(0);
    let result = match without_query.rfind('.') {
        Some(dot) if dot > last_slash => format!("{}.{}", &without_query[..dot], extension),
        _ => format!("{without_query}.{extension}"),
    };
    match query {
        Some(q) => format!("{result}?{q}"),
        None => result,
    }
}

/// Probes one downloaded segment with ffprobe when it is
/// available. `None` means ffprobe is missing (skipped), `Some`
/// carries the video codec name it reported.
fn ffprobe_video_codec(bytes: &[u8], marker: &str) -> Option<String> {
    ffprobe_video_codec_in(bytes, marker, &std::env::temp_dir())
}

fn ffprobe_video_codec_in(bytes: &[u8], _marker: &str, dir: &std::path::Path) -> Option<String> {
    // A unique temp file per probe: concurrent runs never share
    // one path, and the drop removes it on every exit path,
    // including a missing ffprobe binary.
    let mut probe_file =
        tempfile::Builder::new().prefix("tuliprox-testkit-segment-").suffix(".ts").tempfile_in(dir).ok()?;
    if std::io::Write::write_all(&mut probe_file, bytes).is_err() {
        return None;
    }
    let _ = std::io::Write::flush(&mut probe_file);
    let path = probe_file.path().to_owned();
    let output = std::process::Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name", "-of", "csv=p=0"])
        .arg(&path)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines().next().map(str::trim).filter(|codec| !codec.is_empty()).map(ToOwned::to_owned)
}

/// Encoder process counter for `assert_encoder_count` steps: media
/// directory, radio flag, and SUT pid in, count out. `None` from the
/// probe means the process table is unreadable on this platform.
type EncoderCountProbe = Arc<dyn Fn(&str, bool, Option<u32>) -> Option<usize> + Send + Sync>;

async fn execute_scenario_steps<'a>(
    scenario: &'a Scenario,
    steps: &'a [tuliprox_testkit::config::Step],
    observer: &TuliproxObserver,
    origin_observer: Option<&OriginObserver>,
    controller_state: &ControllerState,
    virtual_ids_by_user: &HashMap<String, VirtualIdMap>,
    sut_pid: Option<u32>,
) -> Result<(bool, bool, Vec<(&'a str, &'static str)>), TestkitError> {
    execute_scenario_steps_with_probe(
        scenario,
        steps,
        observer,
        origin_observer,
        controller_state,
        virtual_ids_by_user,
        sut_pid,
        None,
    )
    .await
}

/// The first occurrence mismatch in `body`, or `None` when every text appears exactly
/// the requested number of times.
fn occurrence_mismatch(body: &str, occurrences: &BTreeMap<String, usize>) -> Option<String> {
    occurrences.iter().find_map(|(text, expected)| {
        let actual = body.matches(text.as_str()).count();
        (actual != *expected).then(|| format!("body contained '{text}' {actual} time(s), expected {expected}"))
    })
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn execute_scenario_steps_with_probe<'a>(
    scenario: &'a Scenario,
    steps: &'a [tuliprox_testkit::config::Step],
    observer: &TuliproxObserver,
    origin_observer: Option<&OriginObserver>,
    controller_state: &ControllerState,
    virtual_ids_by_user: &HashMap<String, VirtualIdMap>,
    sut_pid: Option<u32>,
    encoder_probe: Option<EncoderCountProbe>,
) -> Result<(bool, bool, Vec<(&'a str, &'static str)>), TestkitError> {
    let mut any_failed = false;
    let mut observations_incomplete = false;
    let mut events = Vec::new();
    let mut held_playbacks: HashMap<String, HeldPlayback> = HashMap::new();
    let mut radio_playbacks: HashMap<String, RadioPlayback> = HashMap::new();
    let mut tv_playbacks: HashMap<String, TvPlayback> = HashMap::new();
    let mut tv_ts_playbacks: HashMap<String, TvTsPlayback> = HashMap::new();
    let mut remote_playbacks: HashMap<String, String> = HashMap::new();
    let mut expected_terminations = HashSet::new();
    let mut stopped_playbacks = HashSet::new();
    let mut playback_users = HashMap::new();
    let mut seen_stream_uids = HashSet::new();
    let mut playback_session_ids = HashMap::new();
    let mut actor_tokens: HashMap<String, String> = HashMap::new();
    let mut actor_playbacks: HashMap<String, String> = HashMap::new();
    let mut last_playback_url = String::new();
    let mut last_split_url = String::new();
    let mut playback_urls: HashMap<String, String> = HashMap::new();
    let http_client = reqwest::Client::new();
    let mut admission_oracles = scenario.policy_contract.as_ref().map(|contract| {
        contract
            .users
            .iter()
            .map(|(username, policy)| {
                (
                    username.clone(),
                    AdmissionOracle::with_policy(
                        policy.max_connections,
                        policy.soft_connections,
                        contract.effective_admission_strategies(),
                        contract.grace.as_ref().map(|grace| grace.mode),
                    ),
                )
            })
            .collect::<HashMap<_, _>>()
    });
    let mut admission_order = 0_u64;
    if let Some(obs) = origin_observer {
        let origin_run_id =
            scenario.origin.as_ref().map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
        let _ = obs.reset(&origin_run_id.0).await;
    }
    let execution_result = async {
        for step in steps {
            if let Some(pause_millis) = step.pause_millis {
                let deadline = bounded_deadline(pause_millis)?;
                tokio::time::sleep_until(deadline).await;
                events.push((step.command_id.as_str(), "paused"));
                continue;
            }
            if let Some(await_origin) = &step.await_origin {
                let Some(obs) = origin_observer else {
                    observations_incomplete = true;
                    events.push((step.command_id.as_str(), "origin_observer_missing"));
                    continue;
                };
                let origin_run_id = scenario
                    .origin
                    .as_ref()
                    .map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
                wait_for_origin_condition(
                    step.command_id.as_str(),
                    await_origin,
                    obs,
                    &origin_run_id.0,
                    &mut events,
                    &mut any_failed,
                    &mut observations_incomplete,
                )
                .await;
                continue;
            }
            if let Some(fault) = &step.origin_fault {
                let Some(obs) = origin_observer else {
                    observations_incomplete = true;
                    events.push((step.command_id.as_str(), "origin_observer_missing"));
                    continue;
                };
                let origin_run_id = scenario
                    .origin
                    .as_ref()
                    .map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
                if let Some(set) = &fault.set {
                    obs.set_fault(&origin_run_id.0, &set.id, set.kind, &set.account, set.status, set.bytes_per_second)
                        .await?;
                    events.push((step.command_id.as_str(), "origin_fault_set"));
                } else if let Some(clear_id) = &fault.clear {
                    obs.clear_fault(&origin_run_id.0, clear_id).await?;
                    events.push((step.command_id.as_str(), "origin_fault_cleared"));
                }
                continue;
            }
            if let Some(api_req) = &step.api_request {
                let _ = bounded_deadline(api_req.timeout_millis.unwrap_or(0))?;
                let actor = scenario
                    .actors
                    .iter()
                    .find(|a| a.id == api_req.actor)
                    .ok_or_else(|| TestkitError::Configuration(format!("unknown actor {}", api_req.actor)))?;
                let username = actor.username.as_deref().unwrap_or(&actor.id);
                let token = match actor_tokens.entry(username.to_owned()) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let login_res = http_client
                            .post(format!("{}/auth/token", scenario.tuliprox.base_url.trim_end_matches('/')))
                            .json(&serde_json::json!({
                                "username": username,
                                "password": fixture_password()
                            }))
                            .send()
                            .await
                            .map_err(|e| TestkitError::Protocol(format!("actor login failed: {e}")))?;
                        if !login_res.status().is_success() {
                            return Err(TestkitError::Protocol(format!(
                                "actor {username} login returned {}",
                                login_res.status()
                            )));
                        }
                        let body: serde_json::Value = login_res
                            .json()
                            .await
                            .map_err(|e| TestkitError::Protocol(format!("cannot parse login response: {e}")))?;
                        let token = body
                            .get("token")
                            .and_then(|t| t.as_str())
                            .ok_or_else(|| TestkitError::Protocol("missing token in login response".to_owned()))?
                            .to_owned();
                        entry.insert(token.clone());
                        token
                    }
                };
                let mut path = api_req.path.clone().unwrap_or_default();
                let mut deleted_stream_uid: Option<u64> = None;
                if path.contains("{uid}") {
                    let streams_res = http_client
                        .get(format!("{}/api/v1/me/streams", scenario.tuliprox.base_url.trim_end_matches('/')))
                        .bearer_auth(&token)
                        .send()
                        .await
                        .map_err(|e| TestkitError::Protocol(format!("cannot get /me/streams: {e}")))?;
                    let streams: Vec<serde_json::Value> = streams_res.json().await.unwrap_or_default();
                    let stream_uid = streams.first().and_then(|s| s.get("uid")).and_then(serde_json::Value::as_u64);
                    if let Some(uid) = stream_uid {
                        deleted_stream_uid = Some(uid);
                        path = path.replace("{uid}", &uid.to_string());
                    }
                }
                let mut url = if let Some(url) = &api_req.url {
                    url.clone()
                } else {
                    format!("{}{path}", scenario.tuliprox.base_url.trim_end_matches('/'))
                };
                if url.contains("{last_playback_url}") {
                    url = url.replace("{last_playback_url}", &last_playback_url);
                }
                let mut body = api_req.body.clone();
                if let Some(member_idx) = api_req.member_index {
                    if let Ok(groups) = observer.get_json("failover/groups?target=testkit").await {
                        let groups_list = groups.get("groups").and_then(|g| g.as_array()).or_else(|| groups.as_array());
                        if let Some(member_vid) = groups_list
                            .and_then(|arr| arr.first())
                            .and_then(|g| g.get("members"))
                            .and_then(|m| m.as_array())
                            .and_then(|arr| arr.get(member_idx))
                            .and_then(|m| m.get("member_vid"))
                            .and_then(serde_json::Value::as_u64)
                        {
                            let mut obj = body.unwrap_or_else(|| serde_json::json!({}));
                            if let Some(map) = obj.as_object_mut() {
                                map.insert("member_vid".to_owned(), serde_json::json!(member_vid));
                            }
                            body = Some(obj);
                        }
                    }
                }
                let deadline = bounded_deadline(api_req.timeout_millis.unwrap_or(0))?;
                let poll_interval = Duration::from_millis(
                    api_req
                        .poll_interval_millis
                        .unwrap_or(200)
                        .clamp(1, tuliprox_testkit::config::MAX_STEP_TIMEOUT_MILLIS),
                );
                let needs_body = api_req.assert_body_contains.is_some()
                    || !api_req.assert_body_contains_all.is_empty()
                    || !api_req.assert_body_not_contains.is_empty()
                    || !api_req.assert_body_occurrences.is_empty()
                    || path.contains("/split");
                let expected_status = api_req.expect_status.unwrap_or(200);
                let accepted = |status: u16| {
                    if api_req.expect_status_any.is_empty() {
                        status == expected_status
                    } else {
                        api_req.expect_status_any.contains(&status)
                    }
                };
                let mut succeeded = false;
                let mut status;
                loop {
                    let mut request_builder = match api_req.method.to_uppercase().as_str() {
                        "GET" => http_client.get(&url),
                        "POST" => http_client.post(&url),
                        "DELETE" => http_client.delete(&url),
                        "PUT" => http_client.put(&url),
                        method => {
                            return Err(TestkitError::Configuration(format!("unsupported method {method}")))
                        }
                    };
                    request_builder = request_builder.bearer_auth(&token);
                    if let Some(body) = &body {
                        request_builder = request_builder.json(body);
                    }
                    let response = match request_builder.send().await {
                        Ok(response) => response,
                        Err(error) => {
                            // A publishing target may briefly refuse the request; a polling step
                            // retries, a single-shot step reports the transport failure.
                            if tokio::time::Instant::now() >= deadline {
                                return Err(TestkitError::Protocol(format!("api_request failed: {error}")));
                            }
                            eprintln!("api_request step {} retrying after a transport error: {error}", step.command_id);
                            sleep_poll_step(poll_interval, deadline).await;
                            continue;
                        }
                    };
                    status = response.status().as_u16();
                    let mut matches = accepted(status);
                    // A polling step reports only the last attempt, so a transient body does not
                    // bury the final result under a page of retries.
                    let mut mismatch = String::new();
                    let mut last_body = String::new();
                    if let Some(assert_headers) = &api_req.assert_headers {
                        for (k, v) in assert_headers {
                            let actual = response.headers().get(k).and_then(|val| val.to_str().ok());
                            if actual != Some(v.as_str()) {
                                mismatch = format!("header mismatch for {k}: expected {v}, got {actual:?}");
                                matches = false;
                            }
                        }
                    }
                    if needs_body {
                        // A failed body read is a failed attempt: the empty
                        // text would pass zero-occurrence assertions.
                        match response.text().await {
                            Ok(text) => {
                                if let Some(expected_body) = &api_req.assert_body_contains {
                                    if !text.contains(expected_body) {
                                        mismatch = format!("body did not contain '{expected_body}'");
                                        matches = false;
                                    }
                                }
                                for expected_body in &api_req.assert_body_contains_all {
                                    if !text.contains(expected_body) {
                                        mismatch = format!("body did not contain '{expected_body}'");
                                        matches = false;
                                    }
                                }
                                for forbidden in &api_req.assert_body_not_contains {
                                    if text.contains(forbidden) {
                                        mismatch = format!("body unexpectedly contained '{forbidden}'");
                                        matches = false;
                                    }
                                }
                                if let Some(found) = occurrence_mismatch(&text, &api_req.assert_body_occurrences) {
                                    mismatch = found;
                                    matches = false;
                                }
                                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                    if let Some(url_str) = json.get("url").and_then(|v| v.as_str()) {
                                        let resolved = if url_str.starts_with('/') {
                                            format!("{}{url_str}", scenario.tuliprox.base_url.trim_end_matches('/'))
                                        } else {
                                            url_str.to_owned()
                                        };
                                        resolved.clone_into(&mut last_split_url);
                                    }
                                }
                                last_body = text;
                            }
                            Err(error) => {
                                mismatch = format!("body read failed: {error}");
                                matches = false;
                            }
                        }
                    }
                    if matches {
                        succeeded = true;
                        break;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        if accepted(status) {
                            eprintln!("api_request step {} failed: {mismatch}: {last_body}", step.command_id);
                            any_failed = true;
                            events.push((step.command_id.as_str(), "api_body_mismatch"));
                        } else {
                            eprintln!(
                                "api_request step {} failed: expected status {expected_status}, got {status}: {mismatch} {last_body}",
                                step.command_id
                            );
                            any_failed = true;
                            events.push((step.command_id.as_str(), "api_status_mismatch"));
                        }
                        break;
                    }
                    sleep_poll_step(poll_interval, deadline).await;
                }
                if api_req.method.eq_ignore_ascii_case("DELETE") && path.contains("/me/streams/") && status == 204 {
                    // Without a named playback, the deleted stream itself is stopped:
                    // resolve it by its uid, never by the last started playback.
                    let by_uid = deleted_stream_uid.and_then(|uid| playback_for_stream_uid(&playback_session_ids, uid));
                    let stopped = playback_stopped_on_delete(api_req.playback_id.as_deref(), by_uid);
                    if let Some(pid) = stopped {
                        if let Some(oracles) = admission_oracles.as_mut() {
                            release_deleted_playback(oracles, &mut playback_users, username, pid);
                        }
                        stopped_playbacks.insert(pid.to_owned());
                        expected_terminations.insert(pid.to_owned());
                    }
                }
                if succeeded {
                    events.push((step.command_id.as_str(), "api_request_success"));
                }

                if let Some(expected_manifest) = &step.assert_manifest_contains {
                    let target_url = actor_playbacks
                        .get(&api_req.actor)
                        .and_then(|pid| playback_urls.get(pid))
                        .unwrap_or(&last_playback_url);
                    check_manifest_assertion(
                        &http_client,
                        target_url,
                        expected_manifest,
                        step.command_id.as_str(),
                        &mut events,
                        &mut any_failed,
                    )
                    .await;
                }

                if let Some(runtime) = &step.assert_runtime {
                    check_runtime_assertions(
                        step.command_id.as_str(),
                        runtime,
                        observer,
                        &mut events,
                        &mut any_failed,
                        &mut observations_incomplete,
                    )
                    .await;
                }
                continue;
            }
            if let Some(listen) = &step.tv_listen {
                let actor = scenario
                    .actors
                    .iter()
                    .find(|actor| actor.id == listen.actor)
                    .ok_or_else(|| TestkitError::Configuration(format!("unknown actor {}", listen.actor)))?;
                let username = actor.username.as_deref().unwrap_or(&listen.actor).to_owned();
                let user_agent = actor.user_agent.clone().unwrap_or_else(|| listen.actor.clone());
                let rejected_expected = step.expect.is_rejected();
                if listen.format == TvListenFormat::Ts {
                    let resolved = {
                        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                        loop {
                            match tv_channel_url(&http_client, scenario, &username, "ts").await {
                                Ok(url) => break Ok(url),
                                Err(error) => {
                                    if tokio::time::Instant::now() >= deadline {
                                        break Err(error);
                                    }
                                    tokio::time::sleep(Duration::from_millis(500)).await;
                                }
                            }
                        }
                    };
                    match resolved {
                        Ok(url) => {
                            // A success-expected listen retries admission
                            // rejections for a bounded window: a reopen
                            // right after a stop can race the asynchronous
                            // release of the stopped viewer's slot.
                            let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                            loop {
                            match http_client.get(&url).header("User-Agent", &user_agent).send().await {
                                Ok(response) => {
                                    let status = response.status();
                                    let is_ts = response
                                        .headers()
                                        .get("content-type")
                                        .and_then(|value| value.to_str().ok())
                                        .is_some_and(|content_type| content_type.contains("video/mp2t"));
                                    // A rejection needs evidence: a
                                    // rejection status, the quiet 204,
                                    // or the admission marker in the
                                    // body. Anything else fails.
                                    let http_evidence = tv_ts_rejection_evidence(status.as_u16(), response.headers());
                                    let retry_evidence = tv_ts_retry_evidence(status.as_u16(), response.headers());
                                    let (response, body_evidence) =
                                        if status.is_success() && !http_evidence && (rejected_expected || !is_ts) {
                                            (None, response_body_shows_admission_rejection(response).await)
                                        } else {
                                            (Some(response), false)
                                        };
                                    if rejected_expected && (http_evidence || body_evidence) {
                                        events.push((step.command_id.as_str(), "tv_ts_listen_rejected"));
                                    } else if !rejected_expected
                                        && (http_evidence || body_evidence || retry_evidence)
                                        && tokio::time::Instant::now() < retry_deadline
                                    {
                                        tokio::time::sleep(Duration::from_millis(500)).await;
                                        continue;
                                    } else if !rejected_expected && status.is_success() && is_ts {
                                        let buffer = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
                                        let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
                                        let task = spawn_playback_reader(
                                            response.expect("accepted path keeps the response"),
                                            Arc::clone(&buffer),
                                            Some(Arc::clone(&total_bytes)),
                                        );
                                        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                                        let mut valid = false;
                                        while tokio::time::Instant::now() < deadline {
                                            {
                                                let guard =
                                                    buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                                                if guard.len() >= 3760 && valid_ts_sync(&guard) {
                                                    valid = true;
                                                }
                                            }
                                            if valid || task.is_finished() {
                                                break;
                                            }
                                            tokio::time::sleep(Duration::from_millis(200)).await;
                                        }
                                        if valid {
                                            tv_ts_playbacks.insert(
                                                listen.playback_id.clone(),
                                                TvTsPlayback { task, buffer, total_bytes },
                                            );
                                            events.push((step.command_id.as_str(), "tv_ts_listen_started"));
                                        } else {
                                            abort_playback_task(task).await;
                                            eprintln!(
                                                "tv_ts_listen step {} got no valid TS head (HTTP {})",
                                                step.command_id, status
                                            );
                                            any_failed = true;
                                            events.push((step.command_id.as_str(), "tv_ts_listen_failed"));
                                        }
                                    } else {
                                        eprintln!(
                                            "tv_ts_listen step {} got HTTP {} ts={is_ts} (expect rejected: {rejected_expected})",
                                            step.command_id, status
                                        );
                                        any_failed = true;
                                        events.push((step.command_id.as_str(), "tv_ts_listen_failed"));
                                    }
                                }
                                Err(error) => {
                                    eprintln!("tv_ts_listen step {} failed: {error}", step.command_id);
                                    any_failed = true;
                                    events.push((step.command_id.as_str(), "tv_ts_listen_failed"));
                                }
                            }
                            break;
                            }
                        }
                        Err(error) => {
                            eprintln!("tv_ts_listen step {} failed: {error}", step.command_id);
                            any_failed = true;
                            events.push((step.command_id.as_str(), "tv_ts_listen_failed"));
                        }
                    }
                    continue;
                }
                let resolved = {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                    loop {
                        match tv_channel_url(&http_client, scenario, &username, "m3u8").await {
                            Ok(url) => break Ok(url),
                            Err(error) => {
                                if tokio::time::Instant::now() >= deadline {
                                    break Err(error);
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    }
                };
                match resolved {
                    Ok(url) => {
                        // Same bounded admission-rejection retry as the
                        // TS listen above, for a reopen after a stop.
                        let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                        loop {
                        match http_client.get(&url).header("User-Agent", &user_agent).send().await {
                            Ok(response) => {
                                let status = response.status();
                                let headers = response.headers().clone();
                                // A failed body read is a failed attempt, not
                                // an empty manifest: it retries until the
                                // retry deadline and then fails the listen.
                                let body = match response.text().await {
                                    Ok(body) => body,
                                    Err(error) => {
                                        if tokio::time::Instant::now() < retry_deadline {
                                            tokio::time::sleep(Duration::from_millis(500)).await;
                                            continue;
                                        }
                                        eprintln!("tv_listen step {} failed: body read failed: {error}", step.command_id);
                                        any_failed = true;
                                        events.push((step.command_id.as_str(), "tv_listen_failed"));
                                        break;
                                    }
                                };
                                let has_segments = playlist_has_tv_segments(&body);
                                let verdict = tv_hls_listen_verdict(
                                    status.as_u16(),
                                    &headers,
                                    has_segments,
                                    rejected_expected,
                                    tokio::time::Instant::now() < retry_deadline,
                                );
                                match verdict {
                                    TvHlsListenVerdict::Rejected => {
                                        events.push((step.command_id.as_str(), "tv_listen_rejected"));
                                    }
                                    TvHlsListenVerdict::Retry => {
                                        tokio::time::sleep(Duration::from_millis(500)).await;
                                        continue;
                                    }
                                    TvHlsListenVerdict::Started => {
                                    let base = scenario.tuliprox.base_url.trim_end_matches('/').to_owned();
                                    let segment_urls = body
                                        .lines()
                                        .map(str::trim)
                                        .filter(|line| !line.is_empty() && !line.starts_with('#'))
                                        .map(|line| {
                                            if line.starts_with("http://") || line.starts_with("https://") {
                                                line.to_owned()
                                            } else {
                                                format!("{base}/{}", line.trim_start_matches('/'))
                                            }
                                        })
                                        .collect();
                                    tv_playbacks.insert(
                                        listen.playback_id.clone(),
                                        TvPlayback { segment_urls, user_agent: user_agent.clone() },
                                    );
                                    events.push((step.command_id.as_str(), "tv_listen_started"));
                                    }
                                    TvHlsListenVerdict::Failed => {
                                    eprintln!(
                                        "tv_listen step {} got HTTP {} segments={has_segments} (expect rejected: {rejected_expected})",
                                        step.command_id, status
                                    );
                                    any_failed = true;
                                    events.push((step.command_id.as_str(), "tv_listen_failed"));
                                    }
                                }
                            }
                            Err(error) => {
                                eprintln!("tv_listen step {} failed: {error}", step.command_id);
                                any_failed = true;
                                events.push((step.command_id.as_str(), "tv_listen_failed"));
                            }
                        }
                        break;
                        }
                    }
                    Err(error) => {
                        eprintln!("tv_listen step {} failed: {error}", step.command_id);
                        any_failed = true;
                        events.push((step.command_id.as_str(), "tv_listen_failed"));
                    }
                }
                continue;
            }
            if let Some(assert_tv) = &step.assert_tv_segment {
                let Some(playback) = tv_playbacks.get(&assert_tv.playback_id) else {
                    any_failed = true;
                    events.push((step.command_id.as_str(), "tv_segment_playback_missing"));
                    continue;
                };
                let result = async {
                    let segment_url = playback
                        .segment_urls
                        .first()
                        .ok_or_else(|| TestkitError::Protocol("tv playlist has no segments".to_owned()))?;
                    let response = http_client
                        .get(segment_url)
                        .header("User-Agent", &playback.user_agent)
                        .send()
                        .await
                        .map_err(|e| TestkitError::Protocol(format!("segment fetch failed: {e}")))?;
                    if !response.status().is_success() {
                        return Err(TestkitError::Protocol(format!("segment fetch HTTP {}", response.status())));
                    }
                    let bytes =
                        response.bytes().await.map_err(|e| TestkitError::Protocol(format!("segment read failed: {e}")))?;
                    if bytes.len() < 188 || bytes.first() != Some(&0x47) {
                        return Err(TestkitError::Protocol(format!("segment is not MPEG-TS ({} bytes)", bytes.len())));
                    }
                    // ffprobe is a bonus oracle: without it the
                    // sync-byte evidence above still proves a
                    // decodable TS segment shape.
                    if let Some(codec) = ffprobe_video_codec(&bytes, &assert_tv.playback_id) {
                        if codec != "h264" {
                            return Err(TestkitError::Protocol(format!("segment video codec is {codec}, expect h264")));
                        }
                    }
                    Ok::<(), TestkitError>(())
                }
                .await;
                match result {
                    Ok(()) => events.push((step.command_id.as_str(), "assert_tv_segment_success")),
                    Err(error) => {
                        eprintln!("assert_tv_segment step {} failed: {error}", step.command_id);
                        any_failed = true;
                        events.push((step.command_id.as_str(), "assert_tv_segment_mismatch"));
                    }
                }
                continue;
            }
            if let Some(assert_ts) = &step.assert_tv_ts {
                let Some(playback) = tv_ts_playbacks.get(&assert_ts.playback_id) else {
                    any_failed = true;
                    events.push((step.command_id.as_str(), "tv_ts_playback_missing"));
                    continue;
                };
                let baseline = playback.total_bytes.load(std::sync::atomic::Ordering::Relaxed);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
                let mut ok = false;
                while tokio::time::Instant::now() < deadline {
                    let valid = {
                        let guard = playback.buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        guard.len() >= 3760 && valid_ts_sync(&guard)
                    };
                    let current = playback.total_bytes.load(std::sync::atomic::Ordering::Relaxed);
                    if valid && current > baseline && !playback.task.is_finished() {
                        ok = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                if ok {
                    events.push((step.command_id.as_str(), "assert_tv_ts_success"));
                } else {
                    eprintln!("assert_tv_ts step {} failed: stream not flowing or invalid TS", step.command_id);
                    any_failed = true;
                    events.push((step.command_id.as_str(), "assert_tv_ts_mismatch"));
                }
                continue;
            }
            if let Some(listen) = &step.radio_listen {
                let actor = scenario
                    .actors
                    .iter()
                    .find(|actor| actor.id == listen.actor)
                    .ok_or_else(|| TestkitError::Configuration(format!("unknown actor {}", listen.actor)))?;
                let username = actor.username.as_deref().unwrap_or(&listen.actor).to_owned();
                // Distinct actors need distinct session fingerprints:
                // the raw client sends one User-Agent for all listens,
                // so the actor id is the fallback below.
                let rejected_expected = step.expect.is_rejected();
                // The boot playlist update publishes the target
                // asynchronously; poll the discovery until the
                // station URL resolves.
                let resolved = {
                    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
                    loop {
                        match radio_stream_url(&http_client, scenario, &username).await {
                            Ok(url) => break Ok(url),
                            Err(error) => {
                                if tokio::time::Instant::now() >= deadline {
                                    break Err(error);
                                }
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    }
                };
                match resolved {
                    Ok(url) => {
                        let mut listen_request = http_client.get(&url);
                        let identity_headers = match actor_identity_headers(actor) {
                            Ok(headers) => headers,
                            Err(error) => {
                                eprintln!("radio_listen step {} failed: {error}", step.command_id);
                                any_failed = true;
                                events.push((step.command_id.as_str(), "radio_listen_failed"));
                                continue;
                            }
                        };
                        for (name, value) in &identity_headers {
                            listen_request = listen_request.header(name, value);
                        }
                        if let Some(fallback_agent) = radio_listen_user_agent(&identity_headers, &listen.actor) {
                            listen_request = listen_request.header("User-Agent", fallback_agent);
                        }
                        match listen_request.header("Icy-MetaData", "1").send().await {
                            // Admission failures stream the error video
                            // with HTTP 200; only a non-video success
                            // counts as accepted audio here. A rejection
                            // needs evidence: a rejection status, the
                            // quiet 204, or the admission wire marker in
                            // the body. A bare server error or a
                            // transport failure is a failed step, never
                            // a passed rejection.
                            Ok(response) if rejected_expected => {
                                let status = response.status().as_u16();
                                let http_evidence = response_http_admission_evidence(status, response.headers());
                                let body_evidence = !http_evidence
                                    && response.status().is_success()
                                    && response_body_shows_admission_rejection(response).await;
                                if http_evidence || body_evidence {
                                    events.push((step.command_id.as_str(), "radio_listen_rejected"));
                                } else {
                                    eprintln!(
                                        "radio_listen step {} expected an admission rejection but got no rejection evidence (HTTP {status})",
                                        step.command_id
                                    );
                                    any_failed = true;
                                    events.push((step.command_id.as_str(), "radio_listen_failed"));
                                }
                            }
                            Ok(response)
                                if response.status().is_success()
                                    && !rejected_expected
                                    && !content_type_is_video(
                                        response
                                            .headers()
                                            .get(reqwest::header::CONTENT_TYPE)
                                            .and_then(|value| value.to_str().ok()),
                                    ) =>
                            {
                                let icy_metaint = response
                                    .headers()
                                    .get("icy-metaint")
                                    .and_then(|value| value.to_str().ok())
                                    .and_then(|value| value.parse().ok());
                                let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
                                let task = spawn_playback_reader(response, Arc::clone(&buffer), None);
                                radio_playbacks.insert(
                                    listen.playback_id.clone(),
                                    RadioPlayback { task, buffer, icy_metaint },
                                );
                                events.push((step.command_id.as_str(), "radio_listen_started"));
                            }
                            Ok(response) => {
                                eprintln!(
                                    "radio_listen step {} got HTTP {} content-type {:?} (expect rejected: {rejected_expected})",
                                    step.command_id,
                                    response.status(),
                                    response
                                        .headers()
                                        .get(reqwest::header::CONTENT_TYPE)
                                        .and_then(|value| value.to_str().ok())
                                );
                                any_failed = true;
                                events.push((step.command_id.as_str(), "radio_listen_failed"));
                            }
                            Err(error) => {
                                eprintln!("radio_listen step {} failed: {error}", step.command_id);
                                any_failed = true;
                                events.push((step.command_id.as_str(), "radio_listen_failed"));
                            }
                        }
                    }
                    Err(error) => {
                        eprintln!("radio_listen step {} failed: {error}", step.command_id);
                        any_failed = true;
                        events.push((step.command_id.as_str(), "radio_listen_failed"));
                    }
                }
                continue;
            }
            if let Some(assert_icy) = &step.assert_icy {
                let Some(playback) = radio_playbacks.get(&assert_icy.playback_id) else {
                    any_failed = true;
                    events.push((step.command_id.as_str(), "icy_playback_missing"));
                    continue;
                };
                let buffer = Arc::clone(&playback.buffer);
                let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
                let mut title: Option<String> = None;
                if playback.icy_metaint != Some(DOCUMENTED_ICY_METAINT) {
                    eprintln!(
                        "assert_icy step {} failed: advertised icy-metaint {:?} is not the documented {DOCUMENTED_ICY_METAINT}",
                        step.command_id, playback.icy_metaint
                    );
                    any_failed = true;
                    events.push((step.command_id.as_str(), "assert_icy_mismatch"));
                    continue;
                }
                while tokio::time::Instant::now() < deadline {
                    // Scan successive blocks: the first block may be a
                    // zero-length block or a different title, and a
                    // later block can still carry the expected title.
                    let matched = {
                        let guard = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        icy_stream_titles(
                            &guard,
                            usize::try_from(DOCUMENTED_ICY_METAINT).unwrap_or(usize::MAX),
                        )
                        .into_iter()
                        .find(|candidate| candidate.contains(&assert_icy.stream_title_contains))
                    };
                    if let Some(found) = matched {
                        title = Some(found);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                if title.as_deref().is_some_and(|title| title.contains(&assert_icy.stream_title_contains)) {
                    events.push((step.command_id.as_str(), "assert_icy_success"));
                } else {
                    eprintln!(
                        "assert_icy step {} failed: title {title:?} does not contain {:?}",
                        step.command_id, assert_icy.stream_title_contains
                    );
                    any_failed = true;
                    events.push((step.command_id.as_str(), "assert_icy_mismatch"));
                }
                continue;
            }
            if let Some(assert_encoders) = &step.assert_encoder_count {
                let Some(media_dir) = scenario.radio_media_dir.clone().or_else(|| scenario.tv_media_dir.clone()) else {
                    observations_incomplete = true;
                    events.push((step.command_id.as_str(), "encoder_probe_unavailable"));
                    continue;
                };
                let deadline = bounded_deadline(assert_encoders.timeout_millis.unwrap_or(20_000).max(1))?;
                let mut matched = false;
                let mut last_count: Option<usize> = None;
                let is_radio = scenario.radio.is_some();
                while tokio::time::Instant::now() < deadline {
                    last_count = match &encoder_probe {
                        Some(probe) => probe(&media_dir, is_radio, sut_pid),
                        None => count_encoder_processes(&media_dir, is_radio, sut_pid),
                    };
                    let Some(count) = last_count else { break };
                    // A max-only check also passes at zero before the
                    // encoder starts; scenarios order an ICY assertion
                    // first, so flowing audio already proves a run.
                    // An exact check above zero fails on any observed
                    // excess instead of converging into a pass.
                    if assert_encoders.equals.is_some_and(|expected| expected >= 1 && count > expected) {
                        last_count = Some(count);
                        break;
                    }
                    let ok = count_matches(count, assert_encoders.equals, assert_encoders.max);
                    if ok {
                        matched = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                if last_count.is_none() {
                    observations_incomplete = true;
                    events.push((step.command_id.as_str(), "encoder_probe_unavailable"));
                } else if matched {
                    events.push((step.command_id.as_str(), "assert_encoder_count_success"));
                } else {
                    eprintln!(
                        "assert_encoder_count step {} failed: count {last_count:?} (equals {:?}, max {:?})",
                        step.command_id, assert_encoders.equals, assert_encoders.max
                    );
                    any_failed = true;
                    events.push((step.command_id.as_str(), "assert_encoder_count_mismatch"));
                }
                continue;
            }
            if let Some(assert_remux) = &step.assert_tv_remux_count {
                let deadline = bounded_deadline(assert_remux.timeout_millis.unwrap_or(20_000).max(1))?;
                let mut matched = false;
                let mut last_count: Option<usize> = None;
                while tokio::time::Instant::now() < deadline {
                    last_count = count_remux_processes(sut_pid);
                    let Some(count) = last_count else { break };
                    let ok = count_matches(count, assert_remux.equals, assert_remux.max);
                    if ok {
                        matched = true;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                if last_count.is_none() {
                    observations_incomplete = true;
                    events.push((step.command_id.as_str(), "remux_probe_unavailable"));
                } else if matched {
                    events.push((step.command_id.as_str(), "assert_tv_remux_count_success"));
                } else {
                    eprintln!(
                        "assert_tv_remux_count step {} failed: count {last_count:?} (equals {:?}, max {:?})",
                        step.command_id, assert_remux.equals, assert_remux.max
                    );
                    any_failed = true;
                    events.push((step.command_id.as_str(), "assert_tv_remux_count_mismatch"));
                }
                continue;
            }
            if let Some(stop) = &step.stop {
                if let Some(oracles) = admission_oracles.as_mut() {
                    if let Some(username) = playback_users.remove(&stop.playback_id) {
                        oracles
                            .get_mut(&username)
                            .ok_or_else(|| TestkitError::Protocol(format!("missing admission oracle for {username}")))?
                            .release(&stop.playback_id)?;
                    }
                }
                if let Some(account) = stop.after_account.as_deref() {
                    let validated = match held_playbacks.get_mut(&stop.playback_id) {
                        Some(held) => wait_for_validated_account(&mut held.accounts, account).await,
                        None => false,
                    };
                    if !validated {
                        eprintln!("stop step {}: the viewer validated no segment of {account}", step.command_id);
                        any_failed = true;
                        events.push((stop.playback_id.as_str(), "account_not_validated_before_stop"));
                    }
                }
                if let Some(ts) = tv_ts_playbacks.remove(&stop.playback_id) {
                    abort_playback_task(ts.task).await;
                    events.push((stop.playback_id.as_str(), "stopped"));
                } else if let Some(_tv) = tv_playbacks.remove(&stop.playback_id) {
                    events.push((stop.playback_id.as_str(), "stopped"));
                } else if let Some(radio) = radio_playbacks.remove(&stop.playback_id) {
                    abort_playback_task(radio.task).await;
                    events.push((stop.playback_id.as_str(), "stopped"));
                } else if let Some(held) = held_playbacks.remove(&stop.playback_id) {
                    let _ = held.release.send(());
                    match held.task.await {
                        Ok(Ok(PlaybackOutcome::ExplicitStop | PlaybackOutcome::Streaming { .. })) => {
                            events.push((stop.playback_id.as_str(), "stopped"));
                        }
                        ended => {
                            eprintln!("stop step {}: the playback had already ended: {ended:?}", step.command_id);
                            any_failed = true;
                        }
                    }
                } else if let Some(agent) = remote_playbacks.remove(&stop.playback_id) {
                    let outcome = dispatch_remote_stop(
                        controller_state,
                        &agent,
                        &scenario.name,
                        &step.command_id,
                        &stop.playback_id,
                    )
                    .await?;
                    match outcome {
                        PlaybackOutcome::ExplicitStop | PlaybackOutcome::Streaming { .. } => {
                            events.push((stop.playback_id.as_str(), "stopped"));
                        }
                        _ => any_failed = true,
                    }
                } else {
                    any_failed = true;
                    events.push((stop.playback_id.as_str(), "playback_not_active_at_stop"));
                }

                if let Some(assert_origin) = &step.assert_origin {
                    if let Some(obs) = origin_observer {
                        let origin_run_id = scenario
                            .origin
                            .as_ref()
                            .map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
                        check_origin_assertions(
                            stop.playback_id.as_str(),
                            None,
                            assert_origin,
                            obs,
                            &origin_run_id.0,
                            &mut events,
                            &mut any_failed,
                            &mut observations_incomplete,
                        )
                        .await;
                    } else {
                        observations_incomplete = true;
                        events.push((stop.playback_id.as_str(), "origin_observer_missing"));
                    }
                }

                if let Some(runtime) = &step.assert_runtime {
                    check_runtime_assertions(
                        stop.playback_id.as_str(),
                        runtime,
                        observer,
                        &mut events,
                        &mut any_failed,
                        &mut observations_incomplete,
                    )
                    .await;
                }

                continue;
            }
            let start =
                step.start.as_ref().ok_or_else(|| TestkitError::Configuration("step has no start".to_owned()))?;
            let actor = scenario
                .actors
                .iter()
                .find(|actor| actor.id == start.actor)
                .ok_or_else(|| TestkitError::Configuration(format!("unknown actor {}", start.actor)))?;
            let is_vod = start.vod_object.is_some()
                || start.range.is_some()
                || start.read_limit_bytes.is_some()
                || start.method.is_some();
            let frames = step
                .await_frames
                .or_else(|| step.await_condition.as_ref().and_then(|condition| condition.valid_frames))
                .unwrap_or(1);
            let url_owned: String;
            let url = if let Some(member_idx) = start.member_index {
                let groups_val = observer.get_json("failover/groups?target=testkit").await?;
                let groups_list = groups_val.get("groups").and_then(|g| g.as_array()).or_else(|| groups_val.as_array());
                let member_vid = groups_list
                    .and_then(|arr| arr.first())
                    .and_then(|g| g.get("members"))
                    .and_then(|m| m.as_array())
                    .and_then(|arr| arr.get(member_idx))
                    .and_then(|m| m.get("member_vid"))
                    .and_then(serde_json::Value::as_u64)
                    .ok_or_else(|| {
                        TestkitError::Configuration(format!("member_index {member_idx} not found in failover group"))
                    })?;
                let channel_name = start.channel.as_deref().unwrap_or("default");
                let channel_def = scenario
                    .channels
                    .get(channel_name)
                    .ok_or_else(|| TestkitError::Configuration(format!("unknown channel {channel_name}")))?;
                let vids = virtual_ids_by_user
                    .get("")
                    .or_else(|| virtual_ids_by_user.values().next())
                    .ok_or_else(|| TestkitError::Configuration("no virtual ids found".to_owned()))?;
                let group_url = vids.playback_url(channel_def.origin_marker)?;
                let group_vid = tuliprox_testkit::discovery::extract_virtual_id_from_url(group_url)?;
                let mut member_url = group_url.replace(&format!("/{group_vid}."), &format!("/{member_vid}."));
                if let Some(user) = actor.username.as_deref() {
                    for existing_actor in &scenario.actors {
                        if let Some(existing_user) = existing_actor.username.as_deref() {
                            if existing_user != user {
                                member_url = member_url.replace(&format!("/{existing_user}/"), &format!("/{user}/"));
                            }
                        }
                    }
                }
                url_owned = member_url;
                &url_owned
            } else if let Some(url) = start.url.as_deref() {
                url_owned = if url.contains("{last_split_url}") {
                    url.replace("{last_split_url}", &last_split_url)
                } else if url.contains("{base_url}") {
                    url.replace("{base_url}", scenario.tuliprox.base_url.trim_end_matches('/'))
                } else if url.starts_with('/') {
                    format!("{}{url}", scenario.tuliprox.base_url.trim_end_matches('/'))
                } else {
                    url.to_owned()
                };
                &url_owned
            } else {
                let vids = if let Some(username) = actor.username.as_deref() {
                    virtual_ids_by_user.get(username).or_else(|| virtual_ids_by_user.get(""))
                } else {
                    virtual_ids_by_user.get("")
                }
                .ok_or_else(|| {
                    TestkitError::Configuration(format!(
                        "virtual-ID discovery was not initialized for actor {}",
                        actor.id
                    ))
                })?;
                if let Some(vod) = start.vod_object.as_deref() {
                    vids.named_playback_url(vod)?
                } else {
                    let channel = start.channel.as_deref().ok_or_else(|| {
                        TestkitError::Configuration("start has no URL, vod_object, or channel".to_owned())
                    })?;
                    let channel_def = scenario
                        .channels
                        .get(channel)
                        .ok_or_else(|| TestkitError::Configuration(format!("unknown channel {channel}")))?;
                    let marker = channel_def.origin_marker;
                    url_owned = resolve_playback_url(
                        scenario.tuliprox.playback_endpoint,
                        &channel_def.protocol,
                        &scenario.tuliprox.base_url,
                        actor.username.as_deref().unwrap_or(""),
                        fixture_password(),
                        vids,
                        marker,
                    )?;
                    &url_owned
                }
            };
            url.clone_into(&mut last_playback_url);
            if let Some(username) = actor.username.as_deref() {
                actor_playbacks.insert(username.to_owned(), start.playback_id.clone());
            }
            let marker = if is_vod {
                0
            } else {
                start.channel.as_deref().and_then(|channel| scenario.channels.get(channel)).map_or_else(
                    || {
                        let parsed = marker_from_url(url)?;
                        let resolved = virtual_ids_by_user
                            .values()
                            .find_map(|vmap| vmap.marker_from_virtual_id(u64::from(parsed)))
                            .unwrap_or(parsed);
                        Ok::<u32, TestkitError>(resolved)
                    },
                    |channel| Ok::<u32, TestkitError>(channel.origin_marker),
                )?
            };
            admission_order = admission_order.saturating_add(1);
            let mut evicted_victim = None;
            let mut evicted_victim_id = None;
            if let Some(oracles) = admission_oracles.as_mut() {
                let username = actor.username.as_deref().ok_or_else(|| {
                    TestkitError::Configuration(format!(
                        "actor {} requires username because this scenario has a user admission policy",
                        actor.id
                    ))
                })?;
                let oracle = oracles.get_mut(username).ok_or_else(|| {
                    TestkitError::Configuration(format!(
                        "actor {} references user {username} absent from policy_contract",
                        actor.id
                    ))
                })?;
                let client_ip =
                    actor.client_ip.as_ref().and_then(|ip| ip.value.as_deref()).unwrap_or("peer-address").to_owned();
                let (decision, evicted) = oracle.admit_with_evicted(AdmissionRequest {
                    playback_id: start.playback_id.clone(),
                    client_ip,
                    started_order: admission_order,
                })?;
                evicted_victim = evicted;
                let oracle_expected = match &decision {
                    AdmissionDecision::Admit
                    | AdmissionDecision::AdmitSoft
                    | AdmissionDecision::Evict { .. }
                    | AdmissionDecision::Grace { .. } => ExpectedPlayback::Streaming,
                    AdmissionDecision::Deny => ExpectedPlayback::Rejected,
                };
                let oracle_tracks_playback = matches!(
                    &decision,
                    AdmissionDecision::Admit | AdmissionDecision::AdmitSoft | AdmissionDecision::Evict { .. }
                );
                if let AdmissionDecision::Evict { playback_id } = &decision {
                    expected_terminations.insert(playback_id.clone());
                    evicted_victim_id = Some(playback_id.clone());
                }
                let provider_limited_rejection = scenario
                    .policy_contract
                    .as_ref()
                    .and_then(tuliprox_testkit::config::PolicyContract::provider_capacity)
                    .is_some()
                    && step.expect.is_rejected()
                    && oracle_expected == ExpectedPlayback::Streaming;
                // The static oracle does not model the time-based reentry guard, so a
                // suppressed retry intentionally diverges from its eviction prediction.
                // The concrete SUT outcome is asserted through `step.expect`.
                let reentry_suppression = matches!(step.expect, ExpectedPlayback::Suppressed);
                let filter_rejection = scenario
                    .policy_contract
                    .as_ref()
                    .and_then(|p| p.users.get(username))
                    .and_then(|up| up.filter.as_ref())
                    .is_some()
                    && step.expect.is_rejected();
                let free_shared_join = scenario
                    .policy_contract
                    .as_ref()
                    .and_then(|p| p.users.get(username))
                    .and_then(|up| up.player_features.as_ref())
                    .and_then(|pf| pf.free_shared_joins)
                    .unwrap_or(false)
                    && step.expect.is_streaming()
                    && oracle_expected == ExpectedPlayback::Rejected;
                if step.expect != oracle_expected
                    && !provider_limited_rejection
                    && !reentry_suppression
                    && !filter_rejection
                    && !free_shared_join
                {
                    return Err(TestkitError::Configuration(format!(
                        "step {} expects {:?}, but policy oracle expects {:?}",
                        step.command_id, step.expect, oracle_expected
                    )));
                }
                if oracle_tracks_playback {
                    playback_users.insert(start.playback_id.clone(), username.to_owned());
                }
            }
            let mut headers = actor_request_headers(actor, actor.agent == "local")?;
            if let Some(ua) = &start.user_agent {
                headers.insert("user-agent".to_owned(), ua.clone());
            }
            let origin_run_id = scenario
                .origin
                .as_ref()
                .map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
            let local_outcome = if actor.agent == "local" {
                if is_vod {
                    match start_held_vod_playback(
                        start.playback_id.clone(),
                        url,
                        start.vod_object.clone(),
                        start.method.clone(),
                        start.range.clone(),
                        start.expected_status,
                        start.expected_content_range.clone(),
                        start.read_limit_bytes,
                        start.post_read_action.unwrap_or_default(),
                        &headers,
                    )
                    .await?
                    {
                        Ok(held) => {
                            held_playbacks.insert(start.playback_id.clone(), held);
                            Some(PlaybackOutcome::Streaming { frames: 0, bytes: 0 })
                        }
                        Err(outcome) => Some(outcome),
                    }
                } else {
                    match start_held_playback(
                        start.playback_id.clone(),
                        &origin_run_id,
                        url,
                        marker,
                        frames,
                        &headers,
                        start.assert_headers.clone().or_else(|| step.assert_headers.clone()),
                    )
                    .await?
                    {
                        Ok(held) => {
                            if let Some(resolved) = &held.resolved_url {
                                last_playback_url.clone_from(resolved);
                                playback_urls.insert(start.playback_id.clone(), resolved.clone());
                            }
                            held_playbacks.insert(start.playback_id.clone(), held);
                            Some(PlaybackOutcome::Streaming { frames, bytes: 0 })
                        }
                        Err(outcome) => Some(outcome),
                    }
                }
            } else {
                None
            };
            let remote_outcome = if actor.agent == "local" {
                None
            } else {
                dispatch_remote_playback(
                    controller_state,
                    &actor.agent,
                    &scenario.name,
                    &step.command_id,
                    &start.playback_id,
                    url,
                    headers.clone(),
                    Some(origin_run_id),
                    Some(marker),
                    Some(frames),
                )
                .await?
            };
            let (step_passed, actual_streaming) = match (&local_outcome, &remote_outcome) {
                (Some(outcome), _) | (None, Some(outcome)) => {
                    (step.expect.matches_outcome(outcome), outcome.is_streaming())
                }
                (None, None) => (false, false),
            };
            if step_passed {
                events.push((
                    start.playback_id.as_str(),
                    if step.expect.is_streaming() { "received_valid_frames" } else { "rejected_as_expected" },
                ));
                if start.expect_evicted && actual_streaming {
                    expected_terminations.insert(start.playback_id.clone());
                }
                if remote_outcome.as_ref().is_some_and(PlaybackOutcome::is_streaming) {
                    remote_playbacks.insert(start.playback_id.clone(), actor.agent.clone());
                }
            } else {
                eprintln!(
                    "Step {} ({}) failed: expect={:?}, local_outcome={:?}, remote_outcome={:?}",
                    step.command_id, start.playback_id, step.expect, local_outcome, remote_outcome
                );
                any_failed = true;
                events.push((start.playback_id.as_str(), "failed"));
            }
            if !actual_streaming {
                if let Some(oracles) = admission_oracles.as_mut() {
                    if let Some(username) = actor.username.as_deref() {
                        if let Some(oracle) = oracles.get_mut(username) {
                            oracle.rollback(&start.playback_id, evicted_victim);
                        }
                    }
                    playback_users.remove(&start.playback_id);
                    if let Some(victim_id) = &evicted_victim_id {
                        expected_terminations.remove(victim_id);
                    }
                }
            }
            if let Some(assert_origin) = &step.assert_origin {
                if let Some(obs) = origin_observer {
                    let origin_run_id = scenario
                        .origin
                        .as_ref()
                        .map_or_else(|| RunId::new(&scenario.name), |origin| RunId::new(&origin.run_id));
                    check_origin_assertions(
                        start.playback_id.as_str(),
                        (!is_vod).then_some(marker),
                        assert_origin,
                        obs,
                        &origin_run_id.0,
                        &mut events,
                        &mut any_failed,
                        &mut observations_incomplete,
                    )
                    .await;
                } else {
                    observations_incomplete = true;
                    events.push((start.playback_id.as_str(), "origin_observer_missing"));
                }
            }
            if let Ok(snapshot) = observer.runtime_snapshot().await {
                events.push((start.playback_id.as_str(), "runtime_observed"));
                record_observed_stream_session(
                    actual_streaming,
                    actor,
                    &snapshot.streams,
                    &start.playback_id,
                    &mut seen_stream_uids,
                    &mut playback_session_ids,
                );
                if let Some(policy) = &scenario.policy_contract {
                    if let Ok(slots) = provider_slot_count(&snapshot.status) {
                        if policy.provider_capacity().is_some_and(|limit| slots > limit) {
                            any_failed = true;
                            events.push((start.playback_id.as_str(), "provider_limit_exceeded"));
                        }
                        if policy.expected_provider_slots.is_some_and(|expected| slots != expected) {
                            any_failed = true;
                            events.push((start.playback_id.as_str(), "provider_slot_count_mismatch"));
                        }
                    } else {
                        observations_incomplete = true;
                        events.push((start.playback_id.as_str(), "provider_observation_invalid"));
                    }
                }
            } else {
                observations_incomplete = true;
                events.push((start.playback_id.as_str(), "runtime_observation_unavailable"));
            }
            if let Some(expected_manifest) = &step.assert_manifest_contains {
                check_manifest_assertion(
                    &http_client,
                    &last_playback_url,
                    expected_manifest,
                    step.command_id.as_str(),
                    &mut events,
                    &mut any_failed,
                )
                .await;
            }
            if let Some(runtime) = &step.assert_runtime {
                check_runtime_assertions(
                    start.playback_id.as_str(),
                    runtime,
                    observer,
                    &mut events,
                    &mut any_failed,
                    &mut observations_incomplete,
                )
                .await;
            }
        }
        Ok::<(), TestkitError>(())
    }
    .await;
    for (_, radio) in radio_playbacks {
        abort_playback_task(radio.task).await;
    }
    for (_, ts) in tv_ts_playbacks {
        abort_playback_task(ts.task).await;
    }
    for (_, mut held) in held_playbacks {
        let expected_termination = expected_terminations.contains(&held.playback_id);
        let event_playback_id = steps
            .iter()
            .filter_map(|step| step.start.as_ref())
            .find(|start| start.playback_id == held.playback_id)
            .map(|start| start.playback_id.as_str())
            .ok_or_else(|| TestkitError::Protocol(format!("missing scenario playback {}", held.playback_id)))?;
        if expected_termination {
            match tokio::time::timeout(PLAYBACK_IDLE_TIMEOUT, &mut held.task).await {
                Ok(Ok(Ok(PlaybackOutcome::Streaming { .. } | PlaybackOutcome::ExplicitStop))) => {
                    events.push((event_playback_id, "unexpected_clean_terminal"));
                    any_failed = true;
                }
                Ok(Ok(Ok(outcome))) => {
                    let reason = expected_end_reason(stopped_playbacks.contains(&held.playback_id));
                    let ended_session = matches!(outcome, PlaybackOutcome::StreamInterrupted { .. })
                        && if let Some(session_id) = playback_session_ids.get(&held.playback_id) {
                            wait_for_ended_session(observer, *session_id, reason).await
                        } else {
                            false
                        };
                    if matches_expected_eviction(&held.playback_id, &expected_terminations, &outcome, ended_session) {
                        events.push((event_playback_id, "evicted"));
                    } else {
                        events.push((event_playback_id, "unexpected_eviction_terminal"));
                        any_failed = true;
                    }
                }
                Ok(Ok(Err(_)) | Err(_)) => {
                    events.push((event_playback_id, "unexpected_eviction_terminal"));
                    any_failed = true;
                }
                Err(_) => {
                    held.task.abort();
                    let _ = held.task.await;
                    any_failed = true;
                    events.push((event_playback_id, "expected_eviction_not_observed"));
                }
            }
            let _ = held.release.is_closed();
        } else {
            let _ = held.release.send(());
            match held.task.await {
                Ok(Ok(PlaybackOutcome::ExplicitStop | PlaybackOutcome::Streaming { .. })) => {}
                Ok(Ok(_) | Err(_)) | Err(_) => any_failed = true,
            }
        }
    }
    for (playback_id, agent) in remote_playbacks {
        if let Ok(outcome) = dispatch_remote_stop(
            controller_state,
            &agent,
            &scenario.name,
            &format!("cleanup-{playback_id}"),
            &playback_id,
        )
        .await
        {
            match outcome {
                PlaybackOutcome::ExplicitStop | PlaybackOutcome::Streaming { .. } => {}
                _ => any_failed = true,
            }
        } else {
            any_failed = true;
        }
    }
    execution_result?;
    if scenario.policy_contract.as_ref().and_then(tuliprox_testkit::config::PolicyContract::provider_capacity).is_some()
    {
        if wait_for_provider_slots(observer, 0, Duration::from_secs(5)).await.is_ok() {
            events.push((scenario.name.as_str(), "provider_slots_released"));
        } else {
            any_failed = true;
            events.push((scenario.name.as_str(), "provider_slots_not_released"));
        }
    }
    Ok((any_failed, observations_incomplete, events))
}

async fn wait_for_provider_slots(
    observer: &TuliproxObserver,
    expected: usize,
    timeout: Duration,
) -> Result<(), TestkitError> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if provider_slot_count(&observer.status().await?)? == expected {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!("provider slots did not converge to {expected}")));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn provider_slot_count(status: &serde_json::Value) -> Result<usize, TestkitError> {
    let providers = status.get("active_provider_connections").ok_or_else(|| {
        TestkitError::Protocol("status response missing active_provider_connections field".to_owned())
    })?;
    if providers.is_null() {
        return Ok(0);
    }
    let Some(providers) = providers.as_object() else {
        return Err(TestkitError::Protocol("status active_provider_connections is not an object".to_owned()));
    };
    providers.values().try_fold(0_usize, |total, value| {
        let count = value
            .as_u64()
            .ok_or_else(|| TestkitError::Protocol("provider connection count is not an unsigned integer".to_owned()))?;
        let count = usize::try_from(count)
            .map_err(|_| TestkitError::Protocol("provider connection count exceeds platform capacity".to_owned()))?;
        total.checked_add(count).ok_or_else(|| TestkitError::Protocol("provider connection count overflow".to_owned()))
    })
}

/// Identity headers only (User-Agent and client IP), built
/// without touching credentials: fixture media requests ride a URL
/// taken from the playlist, so controller secrets must never be
/// consulted for them, and a credentialed local actor still
/// resolves its identity.
fn actor_identity_headers(actor: &tuliprox_testkit::config::Actor) -> Result<BTreeMap<String, String>, TestkitError> {
    let mut headers = BTreeMap::new();
    if let Some(user_agent) = &actor.user_agent {
        headers.insert("user-agent".to_owned(), user_agent.clone());
    }
    if let Some(client_ip) = &actor.client_ip {
        let value = client_ip.value.as_deref().filter(|value| !value.trim().is_empty()).ok_or_else(|| {
            TestkitError::Configuration(format!("actor {} client_ip requires a non-empty value", actor.id))
        })?;
        match client_ip.mode.as_str() {
            "x-real-ip" => {
                headers.insert("x-real-ip".to_owned(), value.to_owned());
            }
            "forwarded" | "x-forwarded-for" => {
                headers.insert("x-forwarded-for".to_owned(), value.to_owned());
            }
            unsupported => {
                return Err(TestkitError::Configuration(format!(
                    "actor {} has unsupported client_ip mode {unsupported}",
                    actor.id
                )));
            }
        }
    }
    Ok(headers)
}

/// The fallback User-Agent for a radio listen: the actor id, but
/// only when the identity headers carry no User-Agent yet, so the
/// request never sends the header twice.
fn radio_listen_user_agent(headers: &BTreeMap<String, String>, actor_id: &str) -> Option<String> {
    (!headers.contains_key("user-agent")).then(|| actor_id.to_owned())
}

fn actor_request_headers(
    actor: &tuliprox_testkit::config::Actor,
    allow_controller_secrets: bool,
) -> Result<BTreeMap<String, String>, TestkitError> {
    let mut headers = actor_identity_headers(actor)?;
    match (&actor.username, &actor.password_env) {
        (Some(username), Some(password_env)) if allow_controller_secrets => {
            let credentials = format!("{username}:{}", environment(password_env)?);
            headers.insert("authorization".to_owned(), format!("Basic {}", BASE64.encode(credentials)));
        }
        (Some(_), Some(_)) => {
            return Err(TestkitError::Configuration(format!(
                "remote actor {} credentials must be supplied by an agent-local secret provider",
                actor.id
            )));
        }
        (Some(_) | None, None) => {}
        _ => {
            return Err(TestkitError::Configuration(format!(
                "actor {} must specify username and password_env together",
                actor.id
            )));
        }
    }
    Ok(headers)
}

async fn start_controller_transport(agent_listen: SocketAddr, run_name: &str) -> Result<ControllerState, TestkitError> {
    let listener = TcpListener::bind(agent_listen).await?;
    let state: ControllerState = Arc::new(SharedControllerState::new(RunId::new(run_name), 1));
    let app = Router::new().route("/agent", get(controller_websocket)).with_state(state.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok(state)
}

async fn wait_for_required_agents(controller_state: &ControllerState, required: &[String]) -> Result<(), TestkitError> {
    if required.is_empty() {
        return Ok(());
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let connected = controller_state
            .ready_agents()
            .await
            .into_iter()
            .map(|agent| agent.0)
            .collect::<std::collections::HashSet<_>>();
        if required.iter().all(|agent| connected.contains(agent)) {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol("required test agents did not become ready before deadline".to_owned()));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch_remote_playback(
    controller_state: &ControllerState,
    agent: &str,
    run_name: &str,
    command_id: &str,
    playback_id: &str,
    url: &str,
    headers: BTreeMap<String, String>,
    expected_run_id: Option<RunId>,
    expected_marker: Option<u32>,
    required_frames: Option<u64>,
) -> Result<Option<PlaybackOutcome>, TestkitError> {
    let command = Envelope {
        schema_version: 1,
        run_id: RunId::new(run_name),
        run_generation: 1,
        message_id: command_id.to_owned(),
        agent_id: AgentId::new("controller"),
        agent_boot_id: "controller-boot".to_owned(),
        source_sequence: controller_state.next_command_sequence(),
        caused_by_command_id: Some(tuliprox_testkit::protocol::CommandId::new(command_id)),
        local_elapsed_nanos: 0,
        payload: ControlCommand::StartPlayback {
            playback_id: tuliprox_testkit::protocol::PlaybackId::new(playback_id),
            url: url.to_owned(),
            headers,
            expected_run_id,
            expected_marker,
            required_frames,
        },
    };
    controller_state.dispatch(&AgentId::new(agent), command).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(event) = controller_state.take_playback_event(playback_id).await {
            match event {
                PlaybackEvent::FirstValidFrame { .. } => {
                    return Ok(Some(PlaybackOutcome::Streaming { frames: required_frames.unwrap_or(5), bytes: 0 }));
                }
                PlaybackEvent::Terminal { typed_outcome, outcome, .. } => {
                    return Ok(Some(typed_outcome.unwrap_or_else(|| match outcome.as_str() {
                        "passed" => PlaybackOutcome::Streaming { frames: required_frames.unwrap_or(5), bytes: 0 },
                        "rejected" | "rejected_as_expected" => {
                            PlaybackOutcome::AdmissionRejected { reason: RejectionReason::Other("rejected".to_owned()) }
                        }
                        _ => PlaybackOutcome::InfrastructureError { message: outcome },
                    })));
                }
                PlaybackEvent::CommandAccepted { .. }
                | PlaybackEvent::HeadersReceived { .. }
                | PlaybackEvent::Progress { .. }
                | PlaybackEvent::LeaseExpired => {}
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!(
                "remote agent {agent} did not report terminal playback {playback_id}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn dispatch_remote_stop(
    controller_state: &ControllerState,
    agent: &str,
    run_name: &str,
    command_id: &str,
    playback_id: &str,
) -> Result<PlaybackOutcome, TestkitError> {
    controller_state
        .dispatch(
            &AgentId::new(agent),
            Envelope {
                schema_version: 1,
                run_id: RunId::new(run_name),
                run_generation: 1,
                message_id: command_id.to_owned(),
                agent_id: AgentId::new("controller"),
                agent_boot_id: "controller-boot".to_owned(),
                source_sequence: controller_state.next_command_sequence(),
                caused_by_command_id: Some(tuliprox_testkit::protocol::CommandId::new(command_id)),
                local_elapsed_nanos: 0,
                payload: ControlCommand::StopPlayback {
                    playback_id: tuliprox_testkit::protocol::PlaybackId::new(playback_id),
                },
            },
        )
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(PlaybackEvent::Terminal { typed_outcome, outcome, .. }) =
            controller_state.take_playback_event(playback_id).await
        {
            return Ok(typed_outcome.unwrap_or(match outcome.as_str() {
                "passed" | "cancelled" => PlaybackOutcome::ExplicitStop,
                _ => PlaybackOutcome::InfrastructureError { message: outcome },
            }));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!(
                "remote agent {agent} did not confirm stop for playback {playback_id}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn write_raw_report(
    scenario_name: &str,
    directory: &std::path::Path,
    outcome: RunExit,
    events: Vec<(&str, &str)>,
    policy_hash: &str,
    run_id: Option<&str>,
    error_kind: Option<&str>,
    error_message: Option<&str>,
    exit_code: Option<i32>,
) -> Result<(), TestkitError> {
    let outcome_text = match outcome {
        RunExit::Passed => "passed",
        RunExit::Failed => "failed",
        RunExit::Invalid => "invalid",
        RunExit::Inconclusive => "inconclusive",
    };
    let report = RunReport {
        schema_version: 1,
        scenario: scenario_name,
        outcome: outcome_text,
        policy_hash,
        run_id,
        error_kind,
        error_message,
        exit_code,
        events: events
            .into_iter()
            .map(|(playback_id, event)| ReportEvent { source: "agent", playback_id, event, detail: "redacted" })
            .collect(),
    };
    report.write_to(directory)
}

#[allow(clippy::too_many_arguments)]
fn write_report(
    scenario: &Scenario,
    directory: &std::path::Path,
    outcome: RunExit,
    events: Vec<(&str, &str)>,
    policy_hash: &str,
    run_id: Option<&str>,
    error_kind: Option<&str>,
    error_message: Option<&str>,
    exit_code: Option<i32>,
) -> Result<(), TestkitError> {
    write_raw_report(
        &scenario.name,
        directory,
        outcome,
        events,
        policy_hash,
        run_id,
        error_kind,
        error_message,
        exit_code,
    )
}

fn marker_from_url(url: &str) -> Result<u32, TestkitError> {
    let parsed =
        url::Url::parse(url).map_err(|error| TestkitError::Configuration(format!("invalid stream URL: {error}")))?;
    let path = parsed
        .path_segments()
        .ok_or_else(|| TestkitError::Configuration("stream URL has no path segments".to_owned()))?
        .collect::<Vec<_>>();
    path.iter()
        .rev()
        .find_map(|segment| segment.split('.').next().and_then(|value| value.parse::<u32>().ok()))
        .ok_or_else(|| TestkitError::Configuration("stream URL has no numeric marker path segment".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_stops_named_playback_only_and_falls_back_without_a_name() {
        assert_eq!(playback_stopped_on_delete(Some("a"), Some("b")), Some("a"));
        assert_eq!(playback_stopped_on_delete(Some("a"), None), Some("a"));
        assert_eq!(playback_stopped_on_delete(None, Some("b")), Some("b"));
        assert_eq!(playback_stopped_on_delete(None, None), None);
    }

    #[test]
    fn a_delete_without_a_playback_id_resolves_the_deleted_stream_by_uid() {
        let sessions: HashMap<String, u64> =
            [("playback-a".to_string(), (123_u64 << 32) | 0x11), ("playback-b".to_string(), (123_u64 << 32) | 0x12)]
                .into();
        assert_eq!(playback_for_stream_uid(&sessions, 17), Some("playback-a"));
        assert_eq!(playback_for_stream_uid(&sessions, 18), Some("playback-b"));
        assert_eq!(playback_for_stream_uid(&sessions, 19), None);
        assert_eq!(
            playback_stopped_on_delete(None, playback_for_stream_uid(&sessions, 17)),
            Some("playback-a"),
            "the deleted stream, not the last started one"
        );
        assert_eq!(
            playback_stopped_on_delete(None, playback_for_stream_uid(&sessions, 19)),
            None,
            "an unresolved uid marks nothing"
        );
        assert_eq!(
            playback_stopped_on_delete(Some("playback-b"), playback_for_stream_uid(&sessions, 17)),
            Some("playback-b"),
            "a named playback wins"
        );
    }

    #[test]
    fn remote_actor_stream_session_is_recorded_and_resolved_on_delete_without_playback_id() {
        let actor = tuliprox_testkit::config::Actor {
            id: "viewer".to_owned(),
            agent: "remote-a".to_owned(),
            username: Some("alice".to_owned()),
            password_env: None,
            user_agent: None,
            client_ip: None,
        };
        let streams = serde_json::json!([{"uid": 27, "ts": 456, "username": "alice"}]);
        let mut seen = HashSet::new();
        let mut sessions = HashMap::new();
        record_observed_stream_session(true, &actor, &streams, "remote-pb", &mut seen, &mut sessions);

        assert_eq!(sessions.get("remote-pb").copied(), Some((456_u64 << 32) | 0x1b));
        assert_eq!(playback_stopped_on_delete(None, playback_for_stream_uid(&sessions, 27)), Some("remote-pb"));
    }

    #[test]
    fn releasing_a_deleted_playback_clears_its_playback_user() {
        let mut oracle = AdmissionOracle::new(2, Vec::new());
        oracle
            .admit(AdmissionRequest {
                playback_id: "playback-a".to_string(),
                client_ip: "10.0.0.1".to_string(),
                started_order: 1,
            })
            .expect("the playback is admitted");
        let mut oracles = HashMap::from([("alice".to_string(), oracle)]);
        let mut users = HashMap::from([
            ("playback-a".to_string(), "alice".to_string()),
            ("playback-b".to_string(), "alice".to_string()),
        ]);

        assert!(release_deleted_playback(&mut oracles, &mut users, "alice", "playback-a"));
        assert!(!users.contains_key("playback-a"), "a later stop must not release the playback again");
        assert!(users.contains_key("playback-b"));

        assert!(!release_deleted_playback(&mut oracles, &mut users, "alice", "playback-b"));
        assert!(users.contains_key("playback-b"), "a failed release keeps the ownership entry");
    }

    #[test]
    fn tv_playlist_segment_detection_uses_segment_uri_not_duration() {
        let full = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:4\n#EXTINF:4.300,\nseg-000004.ts\n#EXTINF:2.000,\nseg-000005.ts\n";
        assert!(playlist_has_tv_segments(full));
        let boundary = "#EXTM3U\n#EXTINF:2.000,\nseg-000002.ts\n";
        assert!(playlist_has_tv_segments(boundary));
        let admission = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:0\n#EXT-X-MEDIA-SEQUENCE:0\n";
        assert!(!playlist_has_tv_segments(admission));
        let no_segment_uri = "#EXTM3U\n#EXTINF:4.000,\nindex.m3u8\n";
        assert!(!playlist_has_tv_segments(no_segment_uri));
        assert!(!playlist_has_tv_segments(""));
    }

    #[test]
    fn tv_playlist_segment_detection_accepts_rewritten_hls_route_and_rejects_error_tails() {
        let rewritten = "#EXTM3U\n#EXT-X-VERSION:3\n#EXTINF:4.000,\nhttp://127.0.0.1:8080/hls/viewer/pass/1/7/42/AbCtoken123.ts\n#EXTINF:4.000,\nhttp://127.0.0.1:8080/hls/viewer/pass/1/7/42/DefToken456.ts\n";
        assert!(playlist_has_tv_segments(rewritten));
        let rewritten_relative = "#EXTM3U\n#EXTINF:4.000,\n/hls/viewer/pass/1/7/42/AbCtoken123.ts\n";
        assert!(playlist_has_tv_segments(rewritten_relative));
        let cvs_tail = "#EXTM3U\n#EXTINF:4.000,\n/iptv/cvs/hls/lease-7/0.ts\n";
        assert!(!playlist_has_tv_segments(cvs_tail));
        let cvs_tail_bare = "#EXTM3U\n#EXTINF:4.000,\n/cvs/hls/lease-7/0.ts\n";
        assert!(!playlist_has_tv_segments(cvs_tail_bare));
        let endlist_error = "#EXTM3U\n#EXT-X-ENDLIST\n";
        assert!(!playlist_has_tv_segments(endlist_error));
        let endlist_with_segment = "#EXTM3U\n#EXTINF:4.000,\nseg-000000.ts\n#EXT-X-ENDLIST\n";
        assert!(!playlist_has_tv_segments(endlist_with_segment));
    }

    #[test]
    fn http_admission_evidence_requires_a_rejection_signal() {
        let headers = reqwest::header::HeaderMap::new();
        assert!(!response_http_admission_evidence(200, &headers), "a plain success carries no HTTP evidence");
        assert!(!response_http_admission_evidence(500, &headers), "a bare server error is not a rejection");
        assert!(!response_http_admission_evidence(503, &headers), "503 without the rejection header is not evidence");
        assert!(response_http_admission_evidence(204, &headers), "the quiet suppression answers 204");
        assert!(response_http_admission_evidence(403, &headers));
        assert!(response_http_admission_evidence(429, &headers));

        let mut marked = reqwest::header::HeaderMap::new();
        marked.insert("x-tuliprox-rejection", reqwest::header::HeaderValue::from_static("admission"));
        assert!(response_http_admission_evidence(503, &marked));
        assert!(response_http_admission_evidence(502, &marked));
        assert!(!response_http_admission_evidence(500, &marked), "the header only counts on 502/503");
    }

    #[test]
    fn tv_ts_503_retry_after_alone_is_not_rejection_evidence() {
        let mut retry_after = reqwest::header::HeaderMap::new();
        retry_after.insert("retry-after", reqwest::header::HeaderValue::from_static("5"));
        assert!(
            !tv_ts_rejection_evidence(503, &retry_after),
            "a post-admission watch failure answers the same pair and must not pass as a rejection"
        );
        assert!(tv_ts_retry_evidence(503, &retry_after), "a success-expected listen still retries on the pair");

        let mut marked = reqwest::header::HeaderMap::new();
        marked.insert("retry-after", reqwest::header::HeaderValue::from_static("5"));
        marked.insert("x-tuliprox-rejection", reqwest::header::HeaderValue::from_static("admission_rejected"));
        assert!(tv_ts_rejection_evidence(503, &marked), "the admission marker proves the rejection");
    }

    #[test]
    fn tv_hls_503_retry_after_is_retry_only_not_rejection_evidence() {
        let mut retry_after = reqwest::header::HeaderMap::new();
        retry_after.insert("retry-after", reqwest::header::HeaderValue::from_static("5"));
        let plain = reqwest::header::HeaderMap::new();
        assert_eq!(
            tv_hls_listen_verdict(503, &retry_after, false, true, true),
            TvHlsListenVerdict::Failed,
            "an encoder 503 must not pass an expect-rejected HLS listen"
        );
        assert_eq!(tv_hls_listen_verdict(503, &retry_after, false, false, true), TvHlsListenVerdict::Retry);
        assert_eq!(tv_hls_listen_verdict(503, &retry_after, false, false, false), TvHlsListenVerdict::Failed);
        assert_eq!(tv_hls_listen_verdict(403, &plain, false, true, true), TvHlsListenVerdict::Rejected);
        assert_eq!(tv_hls_listen_verdict(200, &plain, false, true, true), TvHlsListenVerdict::Rejected);
        assert_eq!(tv_hls_listen_verdict(200, &plain, true, false, true), TvHlsListenVerdict::Started);
        assert_eq!(tv_hls_listen_verdict(500, &plain, false, true, true), TvHlsListenVerdict::Failed);
    }

    #[test]
    fn radio_video_content_type_is_not_accepted_audio() {
        assert!(content_type_is_video(Some("video/mp2t")));
        assert!(content_type_is_video(Some("video/mp4; codecs=avc1")));
        assert!(!content_type_is_video(Some("audio/mpeg")));
        assert!(!content_type_is_video(Some("application/octet-stream")));
        assert!(!content_type_is_video(None));
    }

    #[test]
    fn count_match_requires_every_set_bound() {
        assert!(!count_matches(0, Some(1), Some(5)));
        assert!(count_matches(1, Some(1), Some(5)));
        assert!(count_matches(5, Some(5), Some(5)));
        assert!(!count_matches(6, Some(6), Some(5)));
        assert!(count_matches(0, Some(0), None));
        assert!(!count_matches(1, Some(0), None));
        assert!(count_matches(0, None, Some(1)));
        assert!(!count_matches(2, None, Some(1)));
    }

    #[test]
    fn proc_child_filter_matches_parent_pid_only() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("stat"), "4242 (ffmpeg) S 1000 4242 4242 0 -1 4194304").unwrap();
        assert!(proc_is_child_of(dir.path(), Some(1000)));
        assert!(!proc_is_child_of(dir.path(), Some(9999)));
        assert!(proc_is_child_of(dir.path(), None));
    }

    #[test]
    fn ffprobe_probe_leaves_no_temp_file() {
        // The probe file uses a random name inside the given
        // directory: after the helper returns, that directory must
        // hold no probe file at all.
        let dir = tempfile::tempdir().expect("probe dir");
        assert_eq!(ffprobe_video_codec_in(b"not a ts segment", "leak-check-7f3a", dir.path()), None);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .expect("probe dir readable")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        assert!(leftovers.is_empty(), "probe temp file must not survive the call: {leftovers:?}");
    }

    #[test]
    fn expected_eviction_requires_matching_playback_stream_termination() {
        let expected = HashSet::from(["playback-a".to_owned()]);
        let eof = PlaybackOutcome::UnexpectedEof { frames: 3, bytes: 100 };
        assert!(matches_expected_eviction("playback-a", &expected, &eof, false));
        let interrupted = PlaybackOutcome::StreamInterrupted {
            frames: 3,
            bytes: 100,
            message: "error decoding response body".to_owned(),
        };
        assert!(!matches_expected_eviction("playback-a", &expected, &interrupted, false));
        assert!(matches_expected_eviction("playback-a", &expected, &interrupted, true));
        assert!(!matches_expected_eviction("playback-b", &expected, &interrupted, true));
        assert!(!matches_expected_eviction("playback-b", &expected, &eof, false));
        assert!(!matches_expected_eviction("playback-a", &expected, &PlaybackOutcome::IdleTimeout, true));
        assert!(!matches_expected_eviction(
            "playback-a",
            &expected,
            &PlaybackOutcome::TransportError { message: "connection failed".to_owned() },
            true,
        ));
    }

    #[test]
    fn interrupted_stream_needs_matching_end_record() {
        let streams = serde_json::json!([
            {"uid": 17, "ts": 123, "username": "alice"},
            {"uid": 18, "ts": 123, "username": "bob"}
        ]);
        let mut seen = HashSet::new();
        let session_id = observe_new_stream_session(&streams, "alice", &mut seen);
        assert_eq!(session_id, Some((123_u64 << 32) | 0x11));
        let history = serde_json::json!({"items": [
            {"session_id": (123_u64 << 32) | 0x12, "disconnect_reason": "client_kicked"},
            {"session_id": (123_u64 << 32) | 0x11, "disconnect_reason": "client_closed"}
        ]});
        let session_id = session_id.unwrap_or_default();
        assert!(!history_confirms_end(&history, session_id, expected_end_reason(false)));
        assert!(history_confirms_end(&history, session_id, expected_end_reason(true)));
        let kicked = serde_json::json!({"items": [
            {"session_id": (123_u64 << 32) | 0x11, "disconnect_reason": "client_kicked"}
        ]});
        assert!(history_confirms_end(&kicked, session_id, expected_end_reason(false)));
        assert!(!history_confirms_end(&kicked, session_id, expected_end_reason(true)));
    }

    #[test]
    fn a_stale_session_is_refused_until_a_new_handshake_arrives() {
        let mut portal = StalkerPortal::new(true, Vec::new(), false);
        portal.note_handshake();

        assert!(portal.refuses(17), "the first resolution meets the stale session");
        assert!(portal.refuses(17), "every endpoint candidate of that session is refused too");

        portal.note_handshake();
        assert!(!portal.refuses(17), "a fresh handshake makes the session usable again");
        assert_eq!(portal.stats.token_refusals, 2);
        assert_eq!(portal.stats.handshakes, 2);
        assert!(portal.stats.resolved_markers.is_empty(), "a refusal is not a resolution");

        portal.reset();
        assert_eq!(portal.stats.token_refusals, 0);
        assert!(portal.refuses(17), "a reset run re-arms the configured refusal");
    }

    #[test]
    fn a_listed_channel_is_refused_every_time_without_staling_the_session() {
        let mut portal = StalkerPortal::new(false, vec![19], false);

        assert!(portal.refuses(19));
        assert!(portal.refuses(19));
        portal.note_handshake();
        assert!(portal.refuses(19), "the refusal is bound to the channel, not to the session");
        assert!(!portal.refuses(17), "other channels resolve normally");
        assert_eq!(portal.stats.token_refusals, 3);
    }

    #[test]
    fn a_resolved_marker_is_recorded_once() {
        let mut portal = StalkerPortal::new(false, Vec::new(), false);
        portal.record_resolution(19, Some("descriptor"));
        portal.record_resolution(17, Some("raw"));
        portal.record_resolution(19, Some("descriptor"));
        portal.record_resolution(19, Some("raw"));
        assert_eq!(portal.stats.resolved_markers, vec![17, 19]);
        assert_eq!(portal.stats.resolved_descriptor_markers, vec![19]);
        assert_eq!(portal.stats.resolved_raw_command_markers, vec![17, 19]);
    }

    fn test_origin_state(run_id: &str) -> OriginState {
        OriginState {
            run_id: RunId::new(run_id),
            bitrate: 64_000,
            markers: Arc::new(vec![17]),
            catalog: Arc::new(vec![CatalogEntry::default_for(17)]),
            hls_markers: Arc::new(HashSet::new()),
            hls_profile: None,
            stream_counter: Arc::new(Mutex::new(4)),
            observations: Arc::new(Mutex::new(Vec::new())),
            faults: Arc::new(Mutex::new(FaultSchedule::default())),
            hls_sequences: Arc::new(Mutex::new(HashMap::from([(17, 9)]))),
            hls_frozen_sequences: Arc::new(Mutex::new(HashMap::new())),
            origin_started: Instant::now(),
            stalker: Arc::new(Mutex::new(StalkerPortal::new(false, Vec::new(), false))),
            tracker: OriginTracker::new(run_id, OriginPolicy::default()),
        }
    }

    #[test]
    fn extracts_marker_from_ts_url() {
        assert!(matches!(marker_from_url("http://origin/live/17.ts"), Ok(17)));
    }

    #[test]
    fn origin_path_marker_reads_live_and_hls_paths() {
        assert_eq!(origin_path_marker("/live/17.ts"), Some(17));
        assert_eq!(origin_path_marker("/hls/19/index.m3u8?run=r&token=***"), Some(19));
        assert_eq!(origin_path_marker("/hls/23/1.ts"), Some(23));
        assert_eq!(origin_path_marker("/vod/movie.mp4"), None);
    }

    #[test]
    fn extracts_marker_from_hls_manifest_url() {
        assert!(matches!(marker_from_url("http://origin/hls/17/index.m3u8"), Ok(17)));
    }

    #[test]
    fn recognizes_hls_manifest_urls() {
        assert!(is_hls_manifest_url("http://origin/hls/17/index.m3u8"));
        assert!(!is_hls_manifest_url("http://origin/live/17.ts"));
    }

    #[test]
    fn parses_open_and_closed_byte_ranges() {
        assert_eq!(tuliprox_testkit::vod::parse_range_header("bytes=2-4", 10), Some((2, 5)));
        assert_eq!(tuliprox_testkit::vod::parse_range_header("bytes=8-", 10), Some((8, 10)));
        assert_eq!(tuliprox_testkit::vod::parse_range_header("bytes=10-", 10), None);
    }

    #[test]
    fn vod_validators_are_stable_for_identical_payloads() {
        let payload = vod_payload("movie.ts");
        let mut first = StatusCode::OK.into_response();
        let mut second = StatusCode::OK.into_response();
        apply_vod_validators(&mut first, &payload);
        apply_vod_validators(&mut second, &payload);
        assert_eq!(first.headers().get(header::ETAG), second.headers().get(header::ETAG));
        assert_eq!(
            first.headers().get(header::LAST_MODIFIED),
            Some(&HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"))
        );
    }

    #[tokio::test]
    async fn origin_reset_is_scoped_to_its_run() {
        let state = test_origin_state("run-a");
        state.observations.lock().await.push(OriginObservation {
            origin_stream_id: "origin-4".to_owned(),
            channel_marker: 17,
            frames_emitted: 0,
            bytes_emitted: 0,
        });
        assert_eq!(reset_origin_run(Path("other".to_owned()), State(state.clone())).await, StatusCode::NOT_FOUND);
        state.hls_frozen_sequences.lock().await.insert(("acc-a".to_string(), 17), 9);
        assert_eq!(reset_origin_run(Path("run-a".to_owned()), State(state.clone())).await, StatusCode::NO_CONTENT);
        assert!(state.observations.lock().await.is_empty());
        assert_eq!(*state.stream_counter.lock().await, 0);
        assert!(state.hls_sequences.lock().await.is_empty());
        assert!(state.hls_frozen_sequences.lock().await.is_empty());
    }

    #[tokio::test]
    async fn hls_manifest_freeze_keeps_sequence_fixed_for_account() {
        let state = test_origin_state("freeze-run");
        let query: HashMap<String, String> =
            [("run".to_string(), "freeze-run".to_string()), ("token".to_string(), "acc-a".to_string())]
                .into_iter()
                .collect();
        let resp =
            hls(Path("17/index.m3u8".to_string()), Query(query.clone()), State(state.clone()), None, HeaderMap::new())
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body1 = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body1_str = String::from_utf8(body1.to_vec()).unwrap();
        assert!(body1_str.contains("#EXT-X-MEDIA-SEQUENCE:9"));

        let _ = state
            .faults
            .lock()
            .await
            .insert("f1".to_string(), OriginFault::HlsManifestFreeze { account: "acc-a".to_string() });

        let resp =
            hls(Path("17/index.m3u8".to_string()), Query(query.clone()), State(state.clone()), None, HeaderMap::new())
                .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body2 = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body2_str = String::from_utf8(body2.to_vec()).unwrap();

        let resp =
            hls(Path("17/index.m3u8".to_string()), Query(query), State(state.clone()), None, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body3 = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body3_str = String::from_utf8(body3.to_vec()).unwrap();
        assert_eq!(body2_str, body3_str);

        let query_b: HashMap<String, String> =
            [("run".to_string(), "freeze-run".to_string()), ("token".to_string(), "acc-b".to_string())]
                .into_iter()
                .collect();
        let resp = hls(
            Path("17/index.m3u8".to_string()),
            Query(query_b.clone()),
            State(state.clone()),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body_b1 = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body_b1_str = String::from_utf8(body_b1.to_vec()).unwrap();

        let resp =
            hls(Path("17/index.m3u8".to_string()), Query(query_b), State(state.clone()), None, HeaderMap::new()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body_b2 = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let body_b2_str = String::from_utf8(body_b2.to_vec()).unwrap();
        assert_ne!(body_b1_str, body_b2_str);
    }

    fn started_ago(millis: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_millis(millis)).expect("origin start in the past")
    }

    fn realtime_origin_state(run_id: &str, started: Instant) -> OriginState {
        let mut state = test_origin_state(run_id);
        state.hls_profile = Some(Arc::new(tuliprox_testkit::hls_probe::HlsOriginProfile {
            segment_duration_secs: Some(2),
            realtime: true,
            ..tuliprox_testkit::hls_probe::HlsOriginProfile::default()
        }));
        state.origin_started = started;
        state
    }

    async fn manifest_media_sequence(state: &OriginState, account: &str) -> u64 {
        let query =
            HashMap::from([("run".to_owned(), state.run_id.0.clone()), ("token".to_owned(), account.to_owned())]);
        let response =
            hls(Path("17/index.m3u8".to_owned()), Query(query), State(state.clone()), None, HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        body.lines()
            .find_map(|line| line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:"))
            .and_then(|value| value.parse().ok())
            .expect("playlist advertises a media sequence")
    }

    #[tokio::test]
    async fn realtime_window_advances_with_wall_clock_not_request_count() {
        let state = realtime_origin_state("realtime-run", started_ago(5_000));
        assert_eq!(manifest_media_sequence(&state, "acc-a").await, 2);
        assert_eq!(manifest_media_sequence(&state, "acc-a").await, 2, "a second poll must not move the window");

        let advanced = realtime_origin_state("realtime-run", started_ago(11_000));
        assert_eq!(manifest_media_sequence(&advanced, "acc-a").await, 5);
    }

    #[tokio::test]
    async fn realtime_freeze_holds_sequence_for_one_account_only() {
        let mut state = realtime_origin_state("realtime-freeze-run", started_ago(4_000));
        assert_eq!(manifest_media_sequence(&state, "acc-a").await, 2);
        state
            .faults
            .lock()
            .await
            .insert("f1".to_owned(), OriginFault::HlsManifestFreeze { account: "acc-a".to_owned() })
            .unwrap();
        assert_eq!(manifest_media_sequence(&state, "acc-a").await, 2, "the freeze pins the current sequence");

        state.origin_started = started_ago(9_000);
        assert_eq!(manifest_media_sequence(&state, "acc-a").await, 2, "a frozen account keeps its sequence");
        assert_eq!(manifest_media_sequence(&state, "acc-b").await, 4, "other accounts keep advancing");
    }

    #[test]
    fn an_origin_without_markers_or_catalog_has_no_live_channels() {
        let mut markers = Vec::new();
        assert_eq!(parse_catalog(None, &mut markers).map(|catalog| catalog.len()).ok(), Some(0));
        assert_eq!(markers, Vec::<u32>::new());
        let mut markers = vec![5];
        assert_eq!(parse_catalog(Some("[]"), &mut markers).map(|catalog| catalog.len()).ok(), Some(0));
        assert_eq!(markers, Vec::<u32>::new(), "an empty catalog declares no markers");
        let mut markers = vec![5, 3, 5];
        let catalog = parse_catalog(None, &mut markers).expect("the legacy markers build a catalog");
        assert_eq!(catalog.iter().map(|entry| entry.marker).collect::<Vec<_>>(), [3, 5]);
        assert_eq!(markers, [3, 5]);
    }

    #[test]
    fn icy_title_parses_the_block_at_byte_16000() {
        let title_text = "StreamTitle='Testkit Artist - Test Tone';";
        let units = title_text.len().div_ceil(16);
        let mut bytes = vec![0xFFu8; 16_000];
        bytes.push(u8::try_from(units).unwrap());
        let mut block = title_text.as_bytes().to_vec();
        block.resize(units * 16, 0);
        bytes.extend_from_slice(&block);
        assert_eq!(parse_icy_stream_title(&bytes, 16_000).as_deref(), Some("Testkit Artist - Test Tone"),);
        assert_eq!(parse_icy_stream_title(&bytes[..16_000], 16_000), None, "no length byte yet");
        assert_eq!(parse_icy_stream_title(&bytes[..16_010], 16_000), None, "block incomplete");
        let mut silent = vec![0xFFu8; 16_001];
        silent[16_000] = 0;
        assert_eq!(parse_icy_stream_title(&silent, 16_000), None, "a zero length carries no block");
        assert_eq!(
            parse_icy_stream_title(&bytes, 8_000),
            None,
            "the block is parsed at the advertised offset, not a fixed one"
        );
    }

    #[test]
    fn icy_titles_enumerate_successive_blocks_past_empty_and_other_titles() {
        fn block(bytes: &mut Vec<u8>, metaint: usize, title: Option<&str>) {
            bytes.extend_from_slice(&vec![0xFFu8; metaint]);
            match title {
                None => bytes.push(0),
                Some(title) => {
                    let text = format!("StreamTitle='{title}';");
                    let units = text.len().div_ceil(16);
                    bytes.push(u8::try_from(units).unwrap());
                    let mut padded = text.into_bytes();
                    padded.resize(units * 16, 0);
                    bytes.extend_from_slice(&padded);
                }
            }
        }
        let mut bytes = Vec::new();
        block(&mut bytes, 16, None);
        block(&mut bytes, 16, Some("Other Artist - Other Song"));
        block(&mut bytes, 16, Some("Wanted Artist - Wanted Song"));
        let titles = icy_stream_titles(&bytes, 16);
        assert_eq!(titles, vec!["Other Artist - Other Song", "Wanted Artist - Wanted Song"]);
        assert_eq!(
            titles.iter().find(|title| title.contains("Wanted Song")).map(String::as_str),
            Some("Wanted Artist - Wanted Song"),
            "a later block can still satisfy the assertion"
        );
        assert_eq!(parse_icy_stream_title(&bytes, 16), None, "the first block alone carries no title");
    }

    #[test]
    fn encoder_count_finds_no_process_for_an_unknown_media_dir() {
        if cfg!(target_os = "linux") {
            assert_eq!(count_encoder_processes("/nonexistent-testkit-media-dir", false, None), Some(0));
        }
    }

    #[test]
    fn encoder_cmdline_matches_radio_pipe_encoder_and_ignores_decoder() {
        let media_dir = "/tmp/testkit-radio-media";
        let mp3_encoder = [
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            "pipe:0",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            "-ar",
            "48000",
            "-flush_packets",
            "1",
            "-f",
            "mp3",
            "pipe:1",
        ]
        .join("\0");
        let aac_encoder = [
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "s16le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-i",
            "pipe:0",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "48000",
            "-flush_packets",
            "1",
            "-f",
            "adts",
            "pipe:1",
        ]
        .join("\0");
        let decoder = [
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-i",
            "/tmp/testkit-radio-media/song.wav",
            "-vn",
            "-f",
            "s16le",
            "-ac",
            "2",
            "-ar",
            "48000",
            "pipe:1",
        ]
        .join("\0");
        let remuxer = [
            "ffmpeg",
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "mpegts",
            "-i",
            "pipe:0",
            "-c",
            "copy",
            "-f",
            "mpegts",
            "pipe:1",
        ]
        .join("\0");

        assert!(is_encoder_cmdline(&mp3_encoder, media_dir, true), "must match mp3 radio pipe encoder");
        assert!(is_encoder_cmdline(&aac_encoder, media_dir, true), "must match aac radio pipe encoder");
        assert!(!is_encoder_cmdline(&decoder, media_dir, true), "must ignore per-track radio decoder");
        assert!(!is_encoder_cmdline(&remuxer, media_dir, true), "must ignore tv mpegts remuxer");
        assert!(is_encoder_cmdline(&decoder, "/tmp/testkit-radio-media", false), "tv mode matches media_dir");
    }

    #[tokio::test]
    async fn catalog_exposes_each_configured_marker() {
        let mut state = test_origin_state("catalog-run");
        state.markers = Arc::new(vec![17, 19]);
        state.catalog = Arc::new(vec![CatalogEntry::default_for(17), CatalogEntry::default_for(19)]);
        let document = catalog_m3u(&state, "127.0.0.1", None, false, None);
        assert!(document.contains("tvg-id=\"test-17\""));
        assert!(document.contains("tvg-id=\"test-19\""));
        assert!(document.contains("run=catalog-run"));
    }

    #[tokio::test]
    async fn failover_member_catalog_omits_vod_and_carries_stable_ids() {
        let mut state = test_origin_state("catalog-run");
        state.markers = Arc::new(vec![17]);
        let full = catalog_m3u(&state, "127.0.0.1", Some("input-a"), false, None);
        assert!(full.contains("test-vod-movie.mkv"));
        assert!(!full.contains("xui-id"));
        let member = catalog_m3u(&state, "127.0.0.1", Some("input-a"), true, None);
        assert!(member.contains("tvg-id=\"test-17\" xui-id=\"17\",Test channel 17"));
        assert!(member.contains("token=input-a"));
        assert!(!member.contains("test-vod"));
        assert!(!member.contains("Test Series"));
    }

    #[tokio::test]
    async fn hls_catalog_and_segments_preserve_alias_account_tokens() -> Result<(), TestkitError> {
        let mut state = test_origin_state("hls-run");
        state.markers = Arc::new(vec![17, 19]);
        state.catalog = Arc::new(vec![CatalogEntry::default_for(17), CatalogEntry::default_for(19)]);
        state.hls_markers = Arc::new(HashSet::from([17]));
        let document = catalog_m3u(&state, "127.0.0.1", Some("account-b"), false, None);
        assert!(document.contains("/hls/17/index.m3u8?run=hls-run&token=account-b"));
        assert!(document.contains("/live/19.ts?run=hls-run&token=account-b"));
        let response = hls(
            Path("17/index.m3u8".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-run".to_owned()),
                ("token".to_owned(), "account-b".to_owned()),
            ])),
            State(state),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .map_err(|error| TestkitError::Protocol(error.to_string()))?;
        let playlist = String::from_utf8(body.to_vec()).map_err(|error| TestkitError::Protocol(error.to_string()))?;
        let segments = playlist.lines().filter(|line| !line.starts_with('#')).collect::<Vec<_>>();
        assert_eq!(segments.len(), 2);
        assert!(segments.iter().all(|url| url.ends_with("&token=account-b")));
        Ok(())
    }

    #[tokio::test]
    async fn hls_records_body_lifecycle_events() -> Result<(), TestkitError> {
        let mut state = test_origin_state("hls-events-run");
        state.markers = Arc::new(vec![17]);
        state.hls_markers = Arc::new(HashSet::from([17]));
        let response = hls(
            Path("17/index.m3u8".to_owned()),
            Query(HashMap::from([("run".to_owned(), "hls-events-run".to_owned())])),
            State(state.clone()),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let _body = axum::body::to_bytes(response.into_body(), 4096)
            .await
            .map_err(|error| TestkitError::Protocol(error.to_string()))?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        let events = state.tracker.events().await;
        assert!(events.iter().any(|e| matches!(e.kind, OriginEventKind::RequestStarted { .. })));
        assert!(events.iter().any(|e| matches!(e.kind, OriginEventKind::BodyStarted { .. })));
        assert!(events.iter().any(|e| matches!(e.kind, OriginEventKind::BodyClosed { .. })));
        Ok(())
    }

    #[tokio::test]
    async fn hls_rejects_a_marker_absent_from_the_origin_catalog() {
        let state = test_origin_state("hls-run");
        assert_eq!(
            hls(
                Path("19/index.m3u8".to_owned()),
                Query(HashMap::from([("run".to_owned(), "hls-run".to_owned())])),
                State(state),
                None,
                HeaderMap::new(),
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn unfrozen_manifest_request_keeps_freeze_cached_after_its_check() {
        let state = test_origin_state("freeze-race-run");
        let key = ("input-a".to_owned(), 17);
        // The request runs its freeze check while the frozen-sequence cache is busy.
        let frozen_cache = state.hls_frozen_sequences.lock().await;
        let request = tokio::spawn({
            let state = state.clone();
            async move {
                let query = HashMap::from([("token".to_owned(), "input-a".to_owned())]);
                hls_index_manifest(&state, 17, &query, Some("input-a"), 0, 0).await
            }
        });
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        // A freeze installed now must not be lost to the request's earlier "not frozen" answer.
        let installed_during_request = match state.faults.try_lock() {
            Ok(mut faults) => {
                faults
                    .insert("a-freeze".to_owned(), OriginFault::HlsManifestFreeze { account: "input-a".to_owned() })
                    .unwrap();
                true
            }
            Err(_) => false,
        };
        let mut frozen_cache = frozen_cache;
        if installed_during_request {
            frozen_cache.insert(key.clone(), 9);
        }
        drop(frozen_cache);
        request.await.unwrap();
        if !installed_during_request {
            state
                .faults
                .lock()
                .await
                .insert("a-freeze".to_owned(), OriginFault::HlsManifestFreeze { account: "input-a".to_owned() })
                .unwrap();
            state.hls_frozen_sequences.lock().await.insert(key.clone(), 9);
        }

        assert_eq!(state.hls_frozen_sequences.lock().await.get(&key), Some(&9));
    }

    #[tokio::test]
    async fn cleared_manifest_freeze_does_not_replay_its_sequence() {
        let state = test_origin_state("freeze-run");
        let freeze = || {
            Some(Json(OriginFaultSpec {
                kind: OriginFaultKind::HlsManifestFreeze,
                account: "input-a".to_owned(),
                status: None,
                bytes_per_second: None,
            }))
        };
        let path = || Path(("freeze-run".to_owned(), "a-freeze".to_owned()));
        assert_eq!(set_fault(path(), State(state.clone()), freeze()).await, StatusCode::NO_CONTENT);
        state.hls_frozen_sequences.lock().await.insert(("input-a".to_owned(), 17), 9);
        state.hls_frozen_sequences.lock().await.insert(("input-b".to_owned(), 17), 4);

        assert_eq!(clear_fault(path(), State(state.clone())).await, StatusCode::NO_CONTENT);
        assert_eq!(set_fault(path(), State(state.clone()), freeze()).await, StatusCode::NO_CONTENT);

        let frozen = state.hls_frozen_sequences.lock().await;
        assert!(!frozen.contains_key(&("input-a".to_owned(), 17)));
        assert_eq!(frozen.get(&("input-b".to_owned(), 17)), Some(&4));
    }

    #[tokio::test]
    async fn hls_manifest_status_fault_targets_one_account() {
        let state = test_origin_state("hls-fault-run");
        state
            .faults
            .lock()
            .await
            .insert(
                "a-manifest".to_owned(),
                OriginFault::HlsManifestStatus { account: "input-a".to_owned(), status: 404 },
            )
            .unwrap();

        let faulted = hls(
            Path("17/index.m3u8".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-fault-run".to_owned()),
                ("token".to_owned(), "input-a".to_owned()),
            ])),
            State(state.clone()),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(faulted.status(), StatusCode::NOT_FOUND);

        let healthy = hls(
            Path("17/index.m3u8".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-fault-run".to_owned()),
                ("token".to_owned(), "input-b".to_owned()),
            ])),
            State(state),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(healthy.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn hls_segment_status_fault_leaves_manifest_healthy() {
        let state = test_origin_state("hls-seg-fault-run");
        state
            .faults
            .lock()
            .await
            .insert(
                "a-segment".to_owned(),
                OriginFault::HlsSegmentStatus { account: "input-a".to_owned(), status: 503 },
            )
            .unwrap();

        let manifest = hls(
            Path("17/index.m3u8".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-seg-fault-run".to_owned()),
                ("token".to_owned(), "input-a".to_owned()),
            ])),
            State(state.clone()),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(manifest.status(), StatusCode::OK);

        let segment = hls(
            Path("17/0.ts".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-seg-fault-run".to_owned()),
                ("token".to_owned(), "input-a".to_owned()),
            ])),
            State(state),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(segment.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn slow_segment_body_paces_delivery() -> Result<(), TestkitError> {
        let tracker = OriginTracker::new("slow-body-run", OriginPolicy::default());
        let payload = Bytes::from(vec![0u8; 4096]);
        let started = Instant::now();
        let response = slow_hls_guarded_response(payload, "video/mp2t", 1, 1, &tracker, 4096, false).await;
        let body = axum::body::to_bytes(response.into_body(), 8192)
            .await
            .map_err(|error| TestkitError::Protocol(error.to_string()))?;
        let elapsed = started.elapsed();
        assert_eq!(body.len(), 4096);
        assert!(elapsed >= Duration::from_millis(900), "delivery was too fast: {elapsed:?}");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn slow_segment_body_paces_profiled_hls_delivery() -> Result<(), TestkitError> {
        let mut state = test_origin_state("hls-profile-slow-run");
        state.hls_profile = Some(Arc::new(tuliprox_testkit::hls_probe::HlsOriginProfile {
            prefix_delay_millis: 0,
            ..tuliprox_testkit::hls_probe::HlsOriginProfile::default()
        }));
        state
            .faults
            .lock()
            .await
            .insert(
                "a-slow".to_owned(),
                OriginFault::SlowSegmentBody { account: "input-a".to_owned(), bytes_per_second: 512 },
            )
            .unwrap();

        let started = tokio::time::Instant::now();
        let fast_response = hls(
            Path("17/0.ts".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-profile-slow-run".to_owned()),
                ("token".to_owned(), "input-b".to_owned()),
            ])),
            State(state.clone()),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(fast_response.status(), StatusCode::OK);
        let fast_body = axum::body::to_bytes(fast_response.into_response().into_body(), 8192)
            .await
            .map_err(|error| TestkitError::Protocol(error.to_string()))?;
        let fast_elapsed = started.elapsed();
        assert_eq!(fast_elapsed, Duration::ZERO, "only the named account is slowed down");

        let started = tokio::time::Instant::now();
        let slow_response = hls(
            Path("17/0.ts".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-profile-slow-run".to_owned()),
                ("token".to_owned(), "input-a".to_owned()),
            ])),
            State(state),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(slow_response.status(), StatusCode::OK);
        let slow_body = axum::body::to_bytes(slow_response.into_response().into_body(), 8192)
            .await
            .map_err(|error| TestkitError::Protocol(error.to_string()))?;
        let slow_elapsed = started.elapsed();
        // The bodies carry the same frames and end with the name of their own account.
        let frames = |body: &[u8], account: &str| {
            body.strip_suffix(tuliprox_testkit::hls_probe::account_token_bytes(account).as_slice()).map(<[u8]>::to_vec)
        };
        assert!(frames(&slow_body, "input-a").is_some_and(|slow| Some(slow) == frames(&fast_body, "input-b")));
        assert!(slow_elapsed >= Duration::from_millis(300), "profile delivery was too fast: {slow_elapsed:?}");
        Ok(())
    }

    #[tokio::test]
    async fn slow_segment_body_keeps_unknown_length_framing() {
        let mut state = test_origin_state("hls-profile-unknown-len-run");
        state.hls_profile = Some(Arc::new(tuliprox_testkit::hls_probe::HlsOriginProfile {
            prefix_delay_millis: 0,
            unknown_length: true,
            ..tuliprox_testkit::hls_probe::HlsOriginProfile::default()
        }));
        state
            .faults
            .lock()
            .await
            .insert(
                "a-slow".to_owned(),
                OriginFault::SlowSegmentBody { account: "input-a".to_owned(), bytes_per_second: 1_000_000 },
            )
            .unwrap();
        let response = hls(
            Path("17/0.ts".to_owned()),
            Query(HashMap::from([
                ("run".to_owned(), "hls-profile-unknown-len-run".to_owned()),
                ("token".to_owned(), "input-a".to_owned()),
            ])),
            State(state),
            None,
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get(header::CONTENT_LENGTH).is_none());
    }

    #[tokio::test]
    async fn set_fault_keeps_legacy_close_before_first_byte() {
        let state = test_origin_state("fault-param-run");
        assert_eq!(
            set_fault(
                Path(("fault-param-run".to_owned(), "close-before-first-byte".to_owned())),
                State(state.clone()),
                None,
            )
            .await,
            StatusCode::NO_CONTENT
        );
        assert!(matches!(
            state.faults.lock().await.take("close-before-first-byte"),
            Some(OriginFault::CloseBeforeFirstByte)
        ));
    }

    #[tokio::test]
    async fn set_fault_accepts_parameterised_body_and_clear_removes() {
        let state = test_origin_state("fault-param-run");
        let status = set_fault(
            Path(("fault-param-run".to_owned(), "a-manifest".to_owned())),
            State(state.clone()),
            Some(Json(OriginFaultSpec {
                kind: OriginFaultKind::HlsManifestStatus,
                account: "input-a".to_owned(),
                status: Some(404),
                bytes_per_second: None,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert_eq!(state.faults.lock().await.manifest_status_for("input-a"), Some(404));

        assert_eq!(
            clear_fault(Path(("fault-param-run".to_owned(), "a-manifest".to_owned())), State(state.clone())).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(state.faults.lock().await.manifest_status_for("input-a"), None);
    }

    #[tokio::test]
    async fn set_fault_requires_body_for_parameterised_ids() {
        let state = test_origin_state("fault-param-run");
        assert_eq!(
            set_fault(Path(("fault-param-run".to_owned(), "a-manifest".to_owned())), State(state), None).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn live_rejects_a_missing_or_foreign_run_correlation() {
        let state = test_origin_state("live-run");
        assert_eq!(
            live(Path("17.ts".to_owned()), Query(HashMap::new()), State(state.clone()), None, HeaderMap::new())
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            live(
                Path("17.ts".to_owned()),
                Query(HashMap::from([("run".to_owned(), "other".to_owned())])),
                State(state),
                None,
                HeaderMap::new(),
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn vod_head_rejects_a_missing_run_correlation() {
        let state = test_origin_state("vod-run");
        assert_eq!(
            vod_head(Path("movie.ts".to_owned()), Query(HashMap::new()), State(state)).await.status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn faults_cannot_be_mutated_by_a_foreign_run() {
        let state = test_origin_state("fault-run");
        assert_eq!(
            set_fault(Path(("other".to_owned(), "close-before-first-byte".to_owned())), State(state.clone()), None,)
                .await,
            StatusCode::NOT_FOUND
        );
        assert!(state.faults.lock().await.take("close-before-first-byte").is_none());
    }

    #[test]
    fn actor_identity_uses_configured_forwarded_ip_and_user_agent() {
        let actor = tuliprox_testkit::config::Actor {
            id: "viewer".to_owned(),
            agent: "local".to_owned(),
            username: None,
            password_env: None,
            user_agent: Some("test-receiver/1".to_owned()),
            client_ip: Some(tuliprox_testkit::config::ClientIp {
                mode: "x-real-ip".to_owned(),
                value: Some("198.51.100.42".to_owned()),
            }),
        };
        let headers = actor_request_headers(&actor, true).unwrap();
        assert_eq!(headers.get("x-real-ip"), Some(&"198.51.100.42".to_owned()));
        assert_eq!(headers.get("user-agent"), Some(&"test-receiver/1".to_owned()));
    }

    #[test]
    fn radio_identity_headers_skip_the_credential_check() {
        let actor = tuliprox_testkit::config::Actor {
            id: "viewer".to_owned(),
            agent: "local".to_owned(),
            username: Some("alice".to_owned()),
            password_env: Some("TESTKIT_PASSWORD_THAT_IS_NOT_SET".to_owned()),
            user_agent: Some("test-receiver/1".to_owned()),
            client_ip: Some(tuliprox_testkit::config::ClientIp {
                mode: "x-real-ip".to_owned(),
                value: Some("198.51.100.42".to_owned()),
            }),
        };
        let headers = actor_identity_headers(&actor).expect("identity headers need no secret");
        assert_eq!(headers.get("user-agent"), Some(&"test-receiver/1".to_owned()));
        assert_eq!(headers.get("x-real-ip"), Some(&"198.51.100.42".to_owned()));
        assert!(!headers.contains_key("authorization"), "no secret reaches the fixture media request");
        assert_eq!(radio_listen_user_agent(&headers, &actor.id), None, "configured User-Agent is sent once");
        let bare = tuliprox_testkit::config::Actor { user_agent: None, ..actor.clone() };
        assert_eq!(
            radio_listen_user_agent(&actor_identity_headers(&bare).unwrap(), &bare.id),
            Some("viewer".to_owned()),
            "the actor id fills in only when no User-Agent is configured"
        );
    }

    #[test]
    fn remote_actor_cannot_receive_controller_credentials() {
        let actor = tuliprox_testkit::config::Actor {
            id: "viewer".to_owned(),
            agent: "agent-b".to_owned(),
            username: Some("alice".to_owned()),
            password_env: Some("TESTKIT_PASSWORD".to_owned()),
            user_agent: None,
            client_ip: None,
        };
        assert!(matches!(actor_request_headers(&actor, false), Err(TestkitError::Configuration(_))));
    }

    #[tokio::test]
    async fn vod_reader_rejects_206_missing_content_range() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let response = "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest";
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        });

        let (ready_tx, _ready_rx) = tokio::sync::oneshot::channel();
        let (_release_tx, release_rx) = tokio::sync::oneshot::channel();
        let outcome = run_vod_until_released(
            format!("http://127.0.0.1:{port}/movie.mkv"),
            None,
            None,
            Some("bytes=0-3".to_owned()),
            None,
            None,
            None,
            PostReadAction::KeepOpen,
            BTreeMap::new(),
            ready_tx,
            release_rx,
        )
        .await
        .unwrap();

        assert!(matches!(outcome, PlaybackOutcome::InvalidData { message } if message.contains("omits Content-Range")));
    }

    #[tokio::test]
    async fn check_origin_assertions_events_http_500_marks_observations_incomplete() {
        use axum::routing::get;
        let app = Router::new()
            .route(
                "/v1/runs/test-run/stats",
                get(|| async {
                    Json(OriginStats {
                        active_tcp_connections: 0,
                        max_active_tcp_connections: 0,
                        active_body_connections: 0,
                        max_active_body_connections: 0,
                        total_tcp_connections: 0,
                        total_requests: 0,
                        total_bytes_emitted: 0,
                    })
                }),
            )
            .route("/v1/runs/test-run/events", get(|| async { StatusCode::INTERNAL_SERVER_ERROR }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let obs = OriginObserver::new(&format!("http://127.0.0.1:{port}"));
        let mut events = Vec::new();
        let mut any_failed = false;
        let mut observations_incomplete = false;
        let assert_origin = tuliprox_testkit::config::AssertOrigin { no_evictions: Some(true), ..Default::default() };

        check_origin_assertions(
            "step-1",
            None,
            &assert_origin,
            &obs,
            "test-run",
            &mut events,
            &mut any_failed,
            &mut observations_incomplete,
        )
        .await;

        assert!(!any_failed);
        assert!(observations_incomplete);
        assert!(events.iter().any(|(s, e)| *s == "step-1" && *e == "origin_events_unavailable"));
    }

    #[tokio::test]
    async fn check_origin_assertions_eviction_observed_marks_failed() {
        use axum::routing::get;
        let app = Router::new()
            .route(
                "/v1/runs/test-run/stats",
                get(|| async {
                    Json(OriginStats {
                        active_tcp_connections: 0,
                        max_active_tcp_connections: 0,
                        active_body_connections: 0,
                        max_active_body_connections: 0,
                        total_tcp_connections: 0,
                        total_requests: 0,
                        total_bytes_emitted: 0,
                    })
                }),
            )
            .route(
                "/v1/runs/test-run/events",
                get(|| async {
                    Json(vec![OriginEvent::new(
                        1,
                        "test-run",
                        OriginEventKind::EvictionTriggered {
                            evicted_conn_id: 1,
                            evicted_request_id: 1,
                            triggering_conn_id: 2,
                        },
                    )])
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let obs = OriginObserver::new(&format!("http://127.0.0.1:{port}"));
        let mut events = Vec::new();
        let mut any_failed = false;
        let mut observations_incomplete = false;
        let assert_origin = tuliprox_testkit::config::AssertOrigin { no_evictions: Some(true), ..Default::default() };

        check_origin_assertions(
            "step-1",
            None,
            &assert_origin,
            &obs,
            "test-run",
            &mut events,
            &mut any_failed,
            &mut observations_incomplete,
        )
        .await;

        assert!(any_failed);
        assert!(!observations_incomplete);
        assert!(events.iter().any(|(s, e)| *s == "step-1" && *e == "origin_eviction_observed"));
    }

    fn segment_request(seq: u64, request_id: u64, account: &str, answered: bool) -> Vec<OriginEvent> {
        let mut events = vec![OriginEvent::new(
            seq * 10,
            "test-run",
            OriginEventKind::RequestStarted {
                conn_id: 1,
                request_id,
                method: "GET".to_owned(),
                path: "/hls/17/3.ts".to_owned(),
                range: None,
                user_agent: None,
                account: Some(account.to_owned()),
            },
        )];
        if answered {
            events.push(OriginEvent::new(
                seq * 10 + 1,
                "test-run",
                OriginEventKind::BodyStarted { conn_id: 1, request_id, content_length: Some(1) },
            ));
        }
        events
    }

    #[test]
    fn segment_failure_must_precede_handoff() {
        let mut ok = segment_request(1, 1, "input-a", true);
        ok.extend(segment_request(2, 2, "input-a", false));
        ok.extend(segment_request(3, 3, "input-b", true));
        assert!(segment_failure_precedes_handoff(&ok, Some(17), "input-a"));

        // The failing account retried once; the retry also failed and the handoff followed.
        let mut retried = segment_request(1, 1, "input-a", false);
        retried.extend(segment_request(2, 2, "input-a", false));
        retried.extend(segment_request(3, 3, "input-b", true));
        assert!(segment_failure_precedes_handoff(&retried, Some(17), "input-a"));

        // A handoff after answered segments only is a stall/probe switch, not a failure.
        let mut stall_switch = segment_request(1, 1, "input-a", true);
        stall_switch.extend(segment_request(2, 2, "input-b", true));
        assert!(!segment_failure_precedes_handoff(&stall_switch, Some(17), "input-a"));

        // A failure that recovers before the other account serves a segment proves nothing.
        let mut recovered = segment_request(1, 1, "input-a", false);
        recovered.extend(segment_request(2, 2, "input-a", true));
        recovered.extend(segment_request(3, 3, "input-b", true));
        assert!(!segment_failure_precedes_handoff(&recovered, Some(17), "input-a"));

        // A handoff request that starts no body did not continue playback on the other member.
        let mut unserved_handoff = segment_request(1, 1, "input-a", false);
        unserved_handoff.extend(segment_request(2, 2, "input-b", false));
        assert!(!segment_failure_precedes_handoff(&unserved_handoff, Some(17), "input-a"));

        // A request without an account is not provably another member.
        let mut anonymous_handoff = segment_request(1, 1, "input-a", false);
        anonymous_handoff.push(OriginEvent::new(
            20,
            "test-run",
            OriginEventKind::RequestStarted {
                conn_id: 1,
                request_id: 7,
                method: "GET".to_owned(),
                path: "/hls/17/4.ts".to_owned(),
                range: None,
                user_agent: None,
                account: None,
            },
        ));
        anonymous_handoff.push(OriginEvent::new(
            21,
            "test-run",
            OriginEventKind::BodyStarted { conn_id: 1, request_id: 7, content_length: Some(1) },
        ));
        assert!(!segment_failure_precedes_handoff(&anonymous_handoff, Some(17), "input-a"));

        // A failure with no later segment request of another account is not a handoff.
        let mut late_failure = segment_request(1, 1, "input-b", true);
        late_failure.extend(segment_request(2, 2, "input-a", false));
        assert!(!segment_failure_precedes_handoff(&late_failure, Some(17), "input-a"));

        // Other markers do not count as the scoped channel.
        let mut other_marker = segment_request(1, 1, "input-a", false);
        other_marker.extend(segment_request(2, 2, "input-b", true));
        assert!(!segment_failure_precedes_handoff(&other_marker, Some(19), "input-a"));
    }

    #[test]
    fn count_shared_streams_counts_distinct_shared_ids() {
        let streams = serde_json::json!([
            { "channel": { "shared": true, "shared_stream_id": 7 } },
            { "channel": { "shared": true, "shared_stream_id": 7 } },
            { "channel": { "shared": false } },
        ]);
        assert_eq!(count_shared_streams(&streams), (3, 1));
        let split = serde_json::json!([
            { "channel": { "shared": true, "shared_stream_id": 7 } },
            { "channel": { "shared": true, "shared_stream_id": 8 } },
        ]);
        assert_eq!(count_shared_streams(&split), (2, 2));
        assert_eq!(count_shared_streams(&serde_json::json!({})), (0, 0));
    }

    #[test]
    fn latest_account_scopes_requests_and_segments() {
        let events = vec![
            OriginEvent::new(
                1,
                "test-run",
                OriginEventKind::RequestStarted {
                    conn_id: 1,
                    request_id: 1,
                    method: "GET".to_owned(),
                    path: "/hls/17/3.ts".to_owned(),
                    range: None,
                    user_agent: None,
                    account: Some("input-b".to_owned()),
                },
            ),
            OriginEvent::new(
                2,
                "test-run",
                OriginEventKind::RequestStarted {
                    conn_id: 1,
                    request_id: 2,
                    method: "GET".to_owned(),
                    path: "/hls/17/index.m3u8".to_owned(),
                    range: None,
                    user_agent: None,
                    account: Some("input-a".to_owned()),
                },
            ),
        ];
        assert_eq!(latest_account(&events, Some(17), false), Some(Some("input-a")));
        assert_eq!(latest_account(&events, Some(17), true), Some(Some("input-b")));
        assert_eq!(latest_account(&events, Some(19), true), None);
        assert!(is_hls_segment_path("/hls/17/3.ts"));
        assert!(is_hls_segment_path("/hls/17/3.m4s"));
        assert!(!is_hls_segment_path("/hls/17/index.m3u8"));
        assert!(!is_hls_segment_path("/live/17.ts"));
    }

    #[tokio::test]
    async fn check_origin_assertions_latest_segment_account_passes() {
        use axum::routing::get;
        let events_payload = vec![
            OriginEvent::new(
                1,
                "test-run",
                OriginEventKind::RequestStarted {
                    conn_id: 1,
                    request_id: 1,
                    method: "GET".to_owned(),
                    path: "/hls/17/3.ts".to_owned(),
                    range: None,
                    user_agent: None,
                    account: Some("input-b".to_owned()),
                },
            ),
            OriginEvent::new(
                2,
                "test-run",
                OriginEventKind::RequestStarted {
                    conn_id: 1,
                    request_id: 2,
                    method: "GET".to_owned(),
                    path: "/hls/17/index.m3u8".to_owned(),
                    range: None,
                    user_agent: None,
                    account: Some("input-a".to_owned()),
                },
            ),
        ];
        let app = Router::new()
            .route("/v1/runs/test-run/stats", get(|| async { Json(OriginStats::default()) }))
            .route("/v1/runs/test-run/events", get(move || async move { Json(events_payload.clone()) }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let obs = OriginObserver::new(&format!("http://127.0.0.1:{port}"));
        let mut events = Vec::new();
        let mut any_failed = false;
        let mut observations_incomplete = false;
        let assert_origin = tuliprox_testkit::config::AssertOrigin {
            latest_request_account: Some("input-a".to_owned()),
            latest_segment_account: Some("input-b".to_owned()),
            ..Default::default()
        };

        check_origin_assertions(
            "step-1",
            Some(17),
            &assert_origin,
            &obs,
            "test-run",
            &mut events,
            &mut any_failed,
            &mut observations_incomplete,
        )
        .await;

        assert!(!any_failed);
        assert!(!observations_incomplete);
    }

    #[tokio::test]
    async fn wait_for_origin_condition_matches_and_records_event() {
        use axum::routing::get;
        let events_payload = vec![OriginEvent::new(
            1,
            "test-run",
            OriginEventKind::RequestStarted {
                conn_id: 1,
                request_id: 1,
                method: "GET".to_owned(),
                path: "/hls/17/3.ts".to_owned(),
                range: None,
                user_agent: None,
                account: Some("input-b".to_owned()),
            },
        )];
        let app = Router::new()
            .route("/v1/runs/test-run/stats", get(|| async { Json(OriginStats::default()) }))
            .route("/v1/runs/test-run/events", get(move || async move { Json(events_payload.clone()) }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let obs = OriginObserver::new(&format!("http://127.0.0.1:{port}"));
        let mut events = Vec::new();
        let mut any_failed = false;
        let mut observations_incomplete = false;
        let await_origin = tuliprox_testkit::config::AwaitOrigin {
            timeout_millis: Some(1000),
            condition: tuliprox_testkit::config::AssertOrigin {
                latest_segment_account: Some("input-b".to_owned()),
                ..Default::default()
            },
        };

        wait_for_origin_condition(
            "wait-step",
            &await_origin,
            &obs,
            "test-run",
            &mut events,
            &mut any_failed,
            &mut observations_incomplete,
        )
        .await;

        assert!(!any_failed);
        assert!(!observations_incomplete);
        assert_eq!(events, vec![("wait-step", "origin_condition_satisfied")]);
    }

    #[tokio::test]
    async fn wait_for_origin_condition_times_out_and_records_failure() {
        use axum::routing::get;
        let events_payload = vec![OriginEvent::new(
            1,
            "test-run",
            OriginEventKind::RequestStarted {
                conn_id: 1,
                request_id: 1,
                method: "GET".to_owned(),
                path: "/hls/17/3.ts".to_owned(),
                range: None,
                user_agent: None,
                account: Some("input-a".to_owned()),
            },
        )];
        let app = Router::new()
            .route("/v1/runs/test-run/stats", get(|| async { Json(OriginStats::default()) }))
            .route("/v1/runs/test-run/events", get(move || async move { Json(events_payload.clone()) }));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let obs = OriginObserver::new(&format!("http://127.0.0.1:{port}"));
        let mut events = Vec::new();
        let mut any_failed = false;
        let mut observations_incomplete = false;
        let await_origin = tuliprox_testkit::config::AwaitOrigin {
            timeout_millis: Some(100),
            condition: tuliprox_testkit::config::AssertOrigin {
                latest_segment_account: Some("input-b".to_owned()),
                ..Default::default()
            },
        };

        wait_for_origin_condition(
            "wait-step",
            &await_origin,
            &obs,
            "test-run",
            &mut events,
            &mut any_failed,
            &mut observations_incomplete,
        )
        .await;

        assert!(any_failed);
        assert!(events.contains(&("wait-step", "origin_condition_timeout")));
        assert!(events.contains(&("wait-step", "origin_segment_account_mismatch")));
    }

    fn minimal_test_scenario(base_url: String, steps: Vec<tuliprox_testkit::config::Step>) -> Scenario {
        Scenario {
            schema_version: 1,
            name: "unit-test".to_owned(),
            tuliprox: tuliprox_testkit::config::TuliproxConfig {
                base_url,
                api_base_url: None,
                input_type: tuliprox_testkit::config::FixtureInputType::default(),
                stalker: tuliprox_testkit::config::FixtureStalker::default(),
                failover_groups: None,
                admin_username: None,
                admin_password_env: None,
                playlist_url: None,
                bootstrap: None,
                execution_mode: tuliprox_testkit::config::ExecutionMode::ExistingInstance,
                playback_endpoint: tuliprox_testkit::config::PlaybackEndpoint::default(),
                fixture_stream: tuliprox_testkit::config::FixtureStreamOptions::default(),
                update_on_boot: true,
                plugins: None,
                input_managed_channels: Vec::new(),
                target_managed_channels: Vec::new(),
                input_epg_sources: Vec::new(),
            },
            origin: None,
            actors: vec![tuliprox_testkit::config::Actor {
                id: "a".to_owned(),
                agent: "local".to_owned(),
                username: Some("listener".to_owned()),
                password_env: None,
                user_agent: None,
                client_ip: None,
            }],
            channels: HashMap::new(),
            agents: tuliprox_testkit::config::AgentsConfig::default(),
            policy_contract: None,
            steps,
            mock_http: None,
            radio: Some(tuliprox_testkit::config::RadioConfig::default()),
            radio_media_dir: Some("/nonexistent-testkit-media-dir".to_owned()),
            tv: None,
            tv_media_dir: None,
        }
    }

    #[tokio::test]
    async fn radio_stream_url_and_tv_channel_url_match_exact_extinf_title() {
        use axum::routing::get;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let playlist = format!(
            "#EXTM3U\n\
             #EXTINF:-1 group-title=\"Test Radio\",Other Station\n{base}/radio-attr\n\
             #EXTINF:-1,Test Radio 2\n{base}/radio-prefix\n\
             #EXTINF:-1,Test Radio\n{base}/radio-exact\n\
             #EXTINF:-1 group-title=\"Radio, Hits\",Radio, Rock\n{base}/radio-comma-title\n\
             #EXTINF:-1,Rock\n{base}/radio-suffix\n\
             #EXTINF:-1 group-title=\"Test TV\",Other TV\n{base}/tv-attr.m3u8\n\
             #EXTINF:-1,Test TV 2\n{base}/tv-prefix.m3u8\n\
             #EXTINF:-1,Test TV\n{base}/tv-exact.m3u8\n\
             #EXTINF:-1 group-title=\"TV, HD\",News, Live\n{base}/tv-comma-title.m3u8\n\
             #EXTINF:-1,Live\n{base}/tv-suffix.m3u8\n"
        );
        let app = Router::new().route("/m3u", get(move || async move { playlist.clone() }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut scenario = minimal_test_scenario(base.clone(), Vec::new());
        scenario.tv = Some(tuliprox_testkit::config::TvConfig::default());
        let client = reqwest::Client::new();

        let radio_url = radio_stream_url(&client, &scenario, "listener").await.unwrap();
        assert_eq!(radio_url, format!("{base}/radio-exact"));

        scenario.radio.as_mut().unwrap().station_name = "Radio, Rock".to_owned();
        let radio_comma_url = radio_stream_url(&client, &scenario, "listener").await.unwrap();
        assert_eq!(radio_comma_url, format!("{base}/radio-comma-title"));

        scenario.radio.as_mut().unwrap().station_name = "Rock".to_owned();
        let radio_suffix_url = radio_stream_url(&client, &scenario, "listener").await.unwrap();
        assert_eq!(radio_suffix_url, format!("{base}/radio-suffix"));

        let tv_url = tv_channel_url(&client, &scenario, "listener", "ts").await.unwrap();
        assert_eq!(tv_url, format!("{base}/tv-exact.ts"));

        scenario.tv.as_mut().unwrap().channel_name = "News, Live".to_owned();
        let tv_comma_url = tv_channel_url(&client, &scenario, "listener", "ts").await.unwrap();
        assert_eq!(tv_comma_url, format!("{base}/tv-comma-title.ts"));

        scenario.tv.as_mut().unwrap().channel_name = "Live".to_owned();
        let tv_suffix_url = tv_channel_url(&client, &scenario, "listener", "ts").await.unwrap();
        assert_eq!(tv_suffix_url, format!("{base}/tv-suffix.ts"));

        server.abort();
    }

    #[tokio::test]
    async fn execute_scenario_steps_rejects_unbounded_timeout_without_panicking() {
        let step: tuliprox_testkit::config::Step = serde_saphyr::from_str(
            "command_id: check\nassert_encoder_count: { equals: 0, timeout_millis: 18446744073709551615 }\n",
        )
        .unwrap();
        let scenario = minimal_test_scenario("http://127.0.0.1:0".to_owned(), vec![step]);
        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));
        let result = execute_scenario_steps(
            &scenario,
            &scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await;
        assert!(matches!(result, Err(TestkitError::Configuration(_))), "expected config error, got {result:?}");

        let remux_step: tuliprox_testkit::config::Step = serde_saphyr::from_str(
            "command_id: check-remux\nassert_tv_remux_count: { equals: 0, timeout_millis: 18446744073709551615 }\n",
        )
        .unwrap();
        let remux_scenario = minimal_test_scenario("http://127.0.0.1:0".to_owned(), vec![remux_step]);
        let remux_result = execute_scenario_steps(
            &remux_scenario,
            &remux_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await;
        assert!(
            matches!(remux_result, Err(TestkitError::Configuration(_))),
            "expected config error, got {remux_result:?}"
        );

        let api_step: tuliprox_testkit::config::Step = serde_saphyr::from_str(
            "command_id: check-api\napi_request: { actor: a, method: GET, url: http://127.0.0.1:0/x, timeout_millis: 18446744073709551615 }\n",
        )
        .unwrap();
        let api_scenario = minimal_test_scenario("http://127.0.0.1:0".to_owned(), vec![api_step]);
        let api_result = execute_scenario_steps(
            &api_scenario,
            &api_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await;
        assert!(matches!(api_result, Err(TestkitError::Configuration(_))), "expected config error, got {api_result:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn execute_scenario_steps_rejects_unbounded_pause_without_sleeping() {
        let pause_step: tuliprox_testkit::config::Step =
            serde_saphyr::from_str("command_id: pause\npause_millis: 18446744073709551615\n").unwrap();
        let pause_scenario = minimal_test_scenario("http://127.0.0.1:0".to_owned(), vec![pause_step]);
        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));
        let pause_result = execute_scenario_steps(
            &pause_scenario,
            &pause_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await;
        assert!(
            matches!(pause_result, Err(TestkitError::Configuration(_))),
            "expected config error for unbounded pause, got {pause_result:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn execute_scenario_steps_bounds_api_poll_sleep() {
        use axum::{
            http::StatusCode,
            routing::{get, post},
        };

        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let app = Router::new()
            .route("/auth/token", post(|| async { axum::Json(serde_json::json!({"token": "tok"})) }))
            .route("/poll", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let poll_step: tuliprox_testkit::config::Step = serde_saphyr::from_str(&format!(
            "command_id: poll\napi_request: {{ actor: a, method: GET, url: {base}/poll, expect_status: 200, timeout_millis: 50, poll_interval_millis: 18446744073709551615 }}\n"
        ))
        .unwrap();
        let poll_scenario = minimal_test_scenario(base, vec![poll_step]);
        let started = tokio::time::Instant::now();
        let (any_failed, _, events) = execute_scenario_steps(
            &poll_scenario,
            &poll_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(1), "poll sleep escaped timeout bound: {elapsed:?}");
        assert!(any_failed);
        assert_eq!(events, vec![("poll", "api_status_mismatch")], "a failed poll must not report success");
        server.abort();
    }

    #[tokio::test]
    async fn api_request_failed_body_read_does_not_pass_zero_occurrences() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut request = [0_u8; 4096];
                    let read = socket.read(&mut request).await.unwrap_or_default();
                    let head = String::from_utf8_lossy(&request[..read]);
                    if head.contains("/auth/token") {
                        let body = r#"{"token":"tok"}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    } else {
                        // The announced length never arrives: the body read fails.
                        let _ = socket
                            .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\nshort")
                            .await;
                    }
                    let _ = socket.shutdown().await;
                });
            }
        });

        let step: tuliprox_testkit::config::Step = serde_saphyr::from_str(&format!(
            "command_id: truncated\napi_request: {{ actor: a, method: GET, url: {base}/poll, expect_status: 200, timeout_millis: 400, poll_interval_millis: 25, assert_body_occurrences: {{ needle: 0 }} }}\n"
        ))
        .unwrap();
        let scenario = minimal_test_scenario(base, vec![step]);
        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));
        let (any_failed, _, events) = execute_scenario_steps(
            &scenario,
            &scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert!(any_failed, "a failed body read must fail the attempt, got events {events:?}");
        assert_eq!(events, vec![("truncated", "api_body_mismatch")]);
        server.abort();
    }

    fn spawn_counting_stream_server() -> (
        String,
        u16,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        use std::{
            io::{Read, Write},
            sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        };

        let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let closed_count = Arc::new(AtomicUsize::new(0));
        let closed_count_srv = Arc::clone(&closed_count);
        let shutdown_srv = Arc::new(AtomicBool::new(false));
        let shutdown_srv_loop = Arc::clone(&shutdown_srv);

        let srv_thread = std::thread::spawn(move || {
            while !shutdown_srv_loop.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = std_listener.accept() else { break };
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.starts_with("GET /m3u") {
                    let body = format!(
                        "#EXTM3U\n#EXTINF:-1,Test TV\nhttp://127.0.0.1:{port}/live.ts\n\
                         #EXTINF:-1,Test Radio\nhttp://127.0.0.1:{port}/radio\n"
                    );
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if req.starts_with("GET /live.ts") || req.starts_with("GET /radio") {
                    let is_ts = req.starts_with("GET /live.ts");
                    let closed_conn = Arc::clone(&closed_count_srv);
                    let shutdown_conn = Arc::clone(&shutdown_srv_loop);
                    std::thread::spawn(move || {
                        let header = if is_ts {
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp2t\r\n\r\n"
                        } else {
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n"
                        };
                        let _ = stream.write_all(header.as_bytes());
                        let mut packet = [0u8; 3760];
                        for chunk in packet.as_chunks_mut::<188>().0 {
                            chunk[0] = 0x47;
                        }
                        let _ = stream.write_all(&packet);
                        let _ = stream.flush();
                        let one_packet = &packet[..188];
                        while !shutdown_conn.load(Ordering::Relaxed) {
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            if stream.write_all(one_packet).is_err() {
                                closed_conn.fetch_add(1, Ordering::Release);
                                break;
                            }
                        }
                    });
                }
            }
        });
        (base, port, closed_count, shutdown_srv, srv_thread)
    }

    #[tokio::test]
    async fn stop_and_teardown_await_tv_ts_reader_task_before_returning() {
        use std::sync::atomic::Ordering;

        let (base, port, closed_count, shutdown_srv, srv_thread) = spawn_counting_stream_server();
        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));

        // Explicit stop + teardown for TV TS
        let ts_steps: Vec<tuliprox_testkit::config::Step> = vec![
            serde_saphyr::from_str("command_id: ts-1\ntv_listen: { actor: a, playback_id: pb-1, format: ts }\n")
                .unwrap(),
            serde_saphyr::from_str("command_id: stop-1\nstop: { playback_id: pb-1 }\n").unwrap(),
            serde_saphyr::from_str("command_id: ts-2\ntv_listen: { actor: a, playback_id: pb-2, format: ts }\n")
                .unwrap(),
        ];
        let mut ts_scenario = minimal_test_scenario(base.clone(), ts_steps);
        ts_scenario.radio = None;
        ts_scenario.radio_media_dir = None;
        ts_scenario.tv = Some(tuliprox_testkit::config::TvConfig::default());
        let (any_failed, _, events) = execute_scenario_steps(
            &ts_scenario,
            &ts_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!any_failed);
        assert_eq!(
            events,
            vec![("ts-1", "tv_ts_listen_started"), ("pb-1", "stopped"), ("ts-2", "tv_ts_listen_started")]
        );

        // Explicit stop + teardown for radio
        let radio_steps: Vec<tuliprox_testkit::config::Step> = vec![
            serde_saphyr::from_str("command_id: r-1\nradio_listen: { actor: a, playback_id: rp-1 }\n").unwrap(),
            serde_saphyr::from_str("command_id: stop-r-1\nstop: { playback_id: rp-1 }\n").unwrap(),
            serde_saphyr::from_str("command_id: r-2\nradio_listen: { actor: a, playback_id: rp-2 }\n").unwrap(),
        ];
        let radio_scenario = minimal_test_scenario(base, radio_steps);
        let (any_failed, _, events) = execute_scenario_steps(
            &radio_scenario,
            &radio_scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
        )
        .await
        .unwrap();
        assert!(!any_failed);
        assert_eq!(events, vec![("r-1", "radio_listen_started"), ("rp-1", "stopped"), ("r-2", "radio_listen_started")]);

        // Without yielding the test runtime, check if the server already observed all 4 closed
        // sockets within a short OS-thread poll window.
        let mut observed_all = false;
        for _ in 0..25 {
            if closed_count.load(Ordering::Acquire) == 4 {
                observed_all = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        shutdown_srv.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(format!("127.0.0.1:{port}"));
        let _ = srv_thread.join();
        assert!(observed_all, "expected 4 closed reader sockets, got {}", closed_count.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn append_capped_head_and_spawn_playback_reader_never_overshoot_cap() {
        use axum::routing::get;

        let mut buf = vec![0xAAu8; MAX_PLAYBACK_HEAD_BYTES - 10];
        append_capped_head(&mut buf, &[0xBBu8; 25], MAX_PLAYBACK_HEAD_BYTES);
        assert_eq!(buf.len(), MAX_PLAYBACK_HEAD_BYTES);
        assert_eq!(&buf[MAX_PLAYBACK_HEAD_BYTES - 10..], &[0xBBu8; 10]);
        append_capped_head(&mut buf, &[0xCCu8; 5], MAX_PLAYBACK_HEAD_BYTES);
        assert_eq!(buf.len(), MAX_PLAYBACK_HEAD_BYTES);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = Router::new().route(
            "/stream",
            get(|| async {
                let stream_body = futures::stream::iter(vec![
                    Ok::<_, std::io::Error>(Bytes::from(vec![0x11u8; MAX_PLAYBACK_HEAD_BYTES - 100])),
                    Ok::<_, std::io::Error>(Bytes::from(vec![0x22u8; 500])),
                ]);
                axum::body::Body::from_stream(stream_body)
            }),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let response = reqwest::Client::new().get(format!("http://127.0.0.1:{port}/stream")).send().await.unwrap();
        let buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
        let total_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let task = spawn_playback_reader(response, Arc::clone(&buffer), Some(Arc::clone(&total_bytes)));
        task.await.unwrap();
        assert_eq!(buffer.lock().unwrap().len(), MAX_PLAYBACK_HEAD_BYTES);
        assert_eq!(total_bytes.load(std::sync::atomic::Ordering::Relaxed), (MAX_PLAYBACK_HEAD_BYTES + 400) as u64);
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn assert_encoder_count_timeout_uses_paused_clock() {
        let step: tuliprox_testkit::config::Step =
            serde_saphyr::from_str("command_id: check\nassert_encoder_count: { equals: 99, timeout_millis: 5000 }\n")
                .unwrap();
        let scenario = minimal_test_scenario("http://127.0.0.1:0".to_owned(), vec![step]);
        let observer = TuliproxObserver::new("http://127.0.0.1:0", None);
        let controller_state: ControllerState = Arc::new(SharedControllerState::new(RunId::new("test"), 1));
        // Inject a fixed nonmatching count so the outcome never depends
        // on whether this host exposes a readable process table.
        let probe: EncoderCountProbe = Arc::new(|_, _, _| Some(0));
        let started = tokio::time::Instant::now();
        let (any_failed, _, events) = execute_scenario_steps_with_probe(
            &scenario,
            &scenario.steps,
            &observer,
            None,
            &controller_state,
            &HashMap::new(),
            None,
            Some(probe),
        )
        .await
        .unwrap();
        let elapsed = started.elapsed();
        assert!(any_failed);
        assert_eq!(events, vec![("check", "assert_encoder_count_mismatch")]);
        assert!(elapsed >= Duration::from_secs(5), "the executor waits out the paused timeout: {elapsed:?}");
    }

    #[test]
    fn occurrence_counts_match_exactly() {
        let body = "a tvg-id=\"event\" b tvg-id=\"event\" c";
        let two = BTreeMap::from([("tvg-id=\"event\"".to_owned(), 2)]);
        assert_eq!(occurrence_mismatch(body, &two), None);
        let one = BTreeMap::from([("tvg-id=\"event\"".to_owned(), 1)]);
        let mismatch = occurrence_mismatch(body, &one).expect("one occurrence is a mismatch");
        assert!(mismatch.contains("expected 1"), "{mismatch}");
        let absent = BTreeMap::from([("tvg-id=\"other\"".to_owned(), 0)]);
        assert_eq!(occurrence_mismatch(body, &absent), None);
    }
}
