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
    collections::{BTreeMap, HashMap, HashSet},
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
    config::{ExpectedPlayback, OriginFaultSpec, PostReadAction, RuntimeAssertions, Scenario},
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
    } else if has_ts_extension(resource) {
        faults.segment_status_for(account)
    } else {
        None
    }?;
    Some(fault_status_response(status))
}

fn has_ts_extension(path: &str) -> bool {
    std::path::Path::new(path).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("ts"))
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
        let mut playlist =
            format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:{duration}\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        for seq in first..first + u64::from(profile.window_segments) {
            let _ = writeln!(playlist, "#EXTINF:{duration}.0,\n{seq}.ts?run={}{account_query}", state.run_id.0);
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
    let segment = resource.strip_suffix(".ts").and_then(|part| part.parse::<u64>().ok());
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
        return profiled_hls_response(&state, profile, marker, sequence, conn_id, req_id, segment_rate).await;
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

async fn profiled_hls_response(
    state: &OriginState,
    profile: &tuliprox_testkit::hls_probe::HlsOriginProfile,
    marker: u32,
    sequence: u64,
    conn_id: u64,
    req_id: u64,
    segment_rate: Option<u64>,
) -> Response {
    let Ok(parts) = tuliprox_testkit::hls_probe::segment_parts(&state.run_id, marker, sequence) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    if let Some(bytes_per_second) = segment_rate {
        let mut payload = BytesMut::with_capacity(parts.0.len() + parts.1.len());
        payload.extend_from_slice(&parts.0);
        payload.extend_from_slice(&parts.1);
        return slow_hls_guarded_response(
            payload.freeze(),
            "video/mp2t",
            conn_id,
            req_id,
            &state.tracker,
            bytes_per_second,
            profile.unknown_length,
        )
        .await;
    }
    let length = (parts.0.len() + parts.1.len()) as u64;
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
    let stream = tuliprox_testkit::hls_probe::segment_stream(parts, profile, sequence).map(move |item| {
        let _keep_guard = &guard;
        if let Ok(chunk) = &item {
            bytes_emitted.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        }
        item
    });
    let mut response = Response::new(Body::from_stream(stream));
    response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp2t"));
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
            result = read_playlist(&mut playlist_url, &expected_run_id, expected_marker, required_frames, &headers) => {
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

struct HeldPlayback {
    playback_id: String,
    release: oneshot::Sender<()>,
    task: tokio::task::JoinHandle<Result<PlaybackOutcome, TestkitError>>,
    resolved_url: Option<String>,
}

fn matches_expected_eviction(
    playback_id: &str,
    expected_terminations: &HashSet<String>,
    outcome: &PlaybackOutcome,
    kicked_session: bool,
) -> bool {
    expected_terminations.contains(playback_id)
        && (matches!(outcome, PlaybackOutcome::UnexpectedEof { .. })
            || (kicked_session && matches!(outcome, PlaybackOutcome::StreamInterrupted { .. })))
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

fn history_confirms_kick(history: &serde_json::Value, session_id: u64) -> bool {
    history["items"].as_array().is_some_and(|items| {
        items.iter().any(|item| {
            item["session_id"].as_u64() == Some(session_id)
                && item["disconnect_reason"].as_str() == Some("client_kicked")
        })
    })
}

async fn wait_for_kicked_session(observer: &TuliproxObserver, session_id: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if observer.stream_history(session_id).await.is_ok_and(|history| history_confirms_kick(&history, session_id)) {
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
                Ok(Ok(HeldPlayback { playback_id, release: release_tx, task, resolved_url: None }))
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
        Ok(Ok(resolved_url)) => Ok(Ok(HeldPlayback { playback_id, release: release_tx, task, resolved_url })),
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
                    epg_sources: &scenario.tuliprox.epg_sources,
                    epg_links: &scenario.tuliprox.input_epg_sources,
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
    let scenario_name_for_err = scenario.name.clone();
    let result =
        run_controller_scenario(scenario, report_directory, agent_listen, origin_control_url.as_deref(), run_id).await;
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
fn is_hls_segment_path(path: &str) -> bool { path.starts_with("/hls/") && has_ts_extension(path) }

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
    let timeout = Duration::from_millis(
        await_origin.timeout_millis.unwrap_or(tuliprox_testkit::config::AwaitOrigin::DEFAULT_TIMEOUT_MILLIS),
    );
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
            let body = resp.text().await.unwrap_or_default();
            if body.contains(expected_content) {
                matched = true;
                break;
            }
            last_body = body;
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

#[allow(clippy::too_many_lines)]
async fn execute_scenario_steps<'a>(
    scenario: &'a Scenario,
    steps: &'a [tuliprox_testkit::config::Step],
    observer: &TuliproxObserver,
    origin_observer: Option<&OriginObserver>,
    controller_state: &ControllerState,
    virtual_ids_by_user: &HashMap<String, VirtualIdMap>,
) -> Result<(bool, bool, Vec<(&'a str, &'static str)>), TestkitError> {
    let mut any_failed = false;
    let mut observations_incomplete = false;
    let mut events = Vec::new();
    let mut held_playbacks: HashMap<String, HeldPlayback> = HashMap::new();
    let mut remote_playbacks: HashMap<String, String> = HashMap::new();
    let mut expected_terminations = HashSet::new();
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
                tokio::time::sleep(Duration::from_millis(pause_millis)).await;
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
                let timeout = Duration::from_millis(api_req.timeout_millis.unwrap_or(0));
                let deadline = tokio::time::Instant::now() + timeout;
                let poll_interval =
                    Duration::from_millis(api_req.poll_interval_millis.unwrap_or(200).max(1));
                let needs_body = api_req.assert_body_contains.is_some()
                    || !api_req.assert_body_contains_all.is_empty()
                    || !api_req.assert_body_not_contains.is_empty()
                    || path.contains("/split");
                let expected_status = api_req.expect_status.unwrap_or(200);
                let accepted = |status: u16| {
                    if api_req.expect_status_any.is_empty() {
                        status == expected_status
                    } else {
                        api_req.expect_status_any.contains(&status)
                    }
                };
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
                            tokio::time::sleep(poll_interval).await;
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
                        let text = response.text().await.unwrap_or_default();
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
                    if matches {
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
                    tokio::time::sleep(poll_interval).await;
                }
                if api_req.method.eq_ignore_ascii_case("DELETE") && path.contains("/me/streams/") && status == 204 {
                    if let Some(oracles) = admission_oracles.as_mut() {
                        if let Some(oracle) = oracles.get_mut(username) {
                            if let Some(pid) = actor_playbacks.get(username) {
                                let _ = oracle.release(pid);
                                expected_terminations.insert(pid.clone());
                            }
                        }
                    }
                    if let Some(pid) = &api_req.playback_id {
                        expected_terminations.insert(pid.clone());
                    }
                }
                events.push((step.command_id.as_str(), "api_request_success"));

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
            if let Some(stop) = &step.stop {
                if let Some(oracles) = admission_oracles.as_mut() {
                    if let Some(username) = playback_users.remove(&stop.playback_id) {
                        oracles
                            .get_mut(&username)
                            .ok_or_else(|| TestkitError::Protocol(format!("missing admission oracle for {username}")))?
                            .release(&stop.playback_id)?;
                    }
                }
                if let Some(held) = held_playbacks.remove(&stop.playback_id) {
                    let _ = held.release.send(());
                    match held.task.await {
                        Ok(Ok(PlaybackOutcome::ExplicitStop | PlaybackOutcome::Streaming { .. })) => {
                            events.push((stop.playback_id.as_str(), "stopped"));
                        }
                        Ok(Ok(_) | Err(_)) | Err(_) => any_failed = true,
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
                if actual_streaming && actor.agent == "local" {
                    if let Some(username) = actor.username.as_deref() {
                        if let Some(session_id) =
                            observe_new_stream_session(&snapshot.streams, username, &mut seen_stream_uids)
                        {
                            playback_session_ids.insert(start.playback_id.clone(), session_id);
                        }
                    }
                }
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
                    let kicked_session = matches!(outcome, PlaybackOutcome::StreamInterrupted { .. })
                        && if let Some(session_id) = playback_session_ids.get(&held.playback_id) {
                            wait_for_kicked_session(observer, *session_id).await
                        } else {
                            false
                        };
                    if matches_expected_eviction(&held.playback_id, &expected_terminations, &outcome, kicked_session) {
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

fn actor_request_headers(
    actor: &tuliprox_testkit::config::Actor,
    allow_controller_secrets: bool,
) -> Result<BTreeMap<String, String>, TestkitError> {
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
    fn interrupted_stream_needs_matching_kick_record() {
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
        assert!(!history_confirms_kick(&history, session_id.unwrap_or_default()));
        let kicked = serde_json::json!({"items": [
            {"session_id": (123_u64 << 32) | 0x11, "disconnect_reason": "client_kicked"}
        ]});
        assert!(history_confirms_kick(&kicked, session_id.unwrap_or_default()));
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

    #[tokio::test]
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

        let started = Instant::now();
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
        assert!(fast_elapsed < Duration::from_millis(250));

        let started = Instant::now();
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
        assert_eq!(fast_body, slow_body);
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
}
