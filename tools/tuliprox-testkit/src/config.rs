use crate::{
    faults::{OriginFault, OriginFaultKind},
    oracle::{AdmissionStrategy, GraceMode},
    TestkitError,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    time::Duration,
};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    pub schema_version: u16,
    pub name: String,
    pub tuliprox: TuliproxConfig,
    #[serde(default)]
    pub origin: Option<OriginConfig>,
    #[serde(default)]
    pub actors: Vec<Actor>,
    #[serde(default)]
    pub channels: HashMap<String, Channel>,
    #[serde(default)]
    pub agents: AgentsConfig,
    #[serde(default)]
    pub policy_contract: Option<PolicyContract>,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// Static HTTP endpoints served by the controller for a plugin or other fixture client
    /// (for example a mock ESPN API). Bodies are scenario-relative files.
    #[serde(default)]
    pub mock_http: Option<FixtureMockHttp>,
    /// A radio fixture: the isolated SUT scans generated short audio
    /// files and serves one `music_radio` station from them.
    #[serde(default)]
    pub radio: Option<RadioConfig>,
    /// Media directory of the running radio fixture, set by the
    /// controller after bootstrap. Never read from the scenario file.
    #[serde(skip)]
    pub radio_media_dir: Option<String>,
    /// A TV fixture: the isolated SUT scans generated short videos
    /// and serves one `tv_channel` channel from them.
    #[serde(default)]
    pub tv: Option<TvConfig>,
    /// Media directory of the running TV fixture, set by the
    /// controller after bootstrap. Never read from the scenario file.
    #[serde(skip)]
    pub tv_media_dir: Option<String>,
}

/// One generated-video TV channel of an isolated fixture.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvConfig {
    /// Channel name in the generated `tv_channel` input.
    #[serde(default = "default_tv_channel")]
    pub channel_name: String,
}

fn default_tv_channel() -> String { "Test TV".to_owned() }

impl Default for TvConfig {
    fn default() -> Self { Self { channel_name: default_tv_channel() } }
}

/// Delivery format of one TV listen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvListenFormat {
    /// HLS playlist plus sealed segments (the default).
    #[default]
    Hls,
    /// Continuous MPEG-TS stream held open for the playback.
    Ts,
}

/// One TV listen of a playback: fetches the channel `.m3u8`
/// playlist URL and keeps the sealed segment URLs for assertions,
/// or holds the continuous `.ts` stream when `format: ts`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvListen {
    pub actor: String,
    pub playback_id: String,
    #[serde(default)]
    pub format: TvListenFormat,
}

/// Asserts one fetched segment of a TV listen is decodable.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertTvSegment {
    pub playback_id: String,
}

/// Asserts the held TS stream of a playback is valid MPEG-TS and
/// still flowing.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertTvTs {
    pub playback_id: String,
}

/// Asserts how many channel TS remux processes run. Counts
/// ffmpeg processes whose command line carries the segment pipe
/// input and the mpegts muxer.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertTvRemuxCount {
    #[serde(default)]
    pub max: Option<usize>,
    #[serde(default)]
    pub equals: Option<usize>,
    #[serde(default)]
    pub timeout_millis: Option<u64>,
}

/// One generated-audio radio station of an isolated fixture.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioConfig {
    /// Station name in the generated `music_radio` input.
    #[serde(default = "default_radio_station")]
    pub station_name: String,
    /// Artist tag of the generated tracks and their expected ICY artist.
    #[serde(default = "default_radio_artist")]
    pub artist: String,
    /// Title tag of the generated tracks and their expected ICY title.
    #[serde(default = "default_radio_title")]
    pub title: String,
}

fn default_radio_station() -> String { "Test Radio".to_owned() }
fn default_radio_artist() -> String { "Testkit Artist".to_owned() }
fn default_radio_title() -> String { "Test Tone".to_owned() }

impl Default for RadioConfig {
    fn default() -> Self {
        Self { station_name: default_radio_station(), artist: default_radio_artist(), title: default_radio_title() }
    }
}

/// One raw radio listen of a playback: opens the station stream URL
/// with `Icy-MetaData: 1` and keeps the connection open until stop.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioListen {
    pub actor: String,
    pub playback_id: String,
}

/// Asserts the ICY metadata block at byte 16000 of one radio listen.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertIcy {
    pub playback_id: String,
    pub stream_title_contains: String,
}

/// Asserts how many fixture encoder processes run. Counts processes
/// whose command line references the fixture media directory.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertEncoderCount {
    #[serde(default)]
    pub max: Option<usize>,
    #[serde(default)]
    pub equals: Option<usize>,
    #[serde(default)]
    pub timeout_millis: Option<u64>,
}

/// A small read-only HTTP fixture served by the controller on a loopback port. The
/// scenario can point a plugin setting at `{mock_http_url}`.
///
/// A body may carry `{{now_plus_seconds:<n>}}`, `{{now_plus_hours:<n>}}`, `{{now_date}}`,
/// `{{now_date_plus_days:<n>}}` and `{{now_xmltv_plus_hours:<n>}}` (the XMLTV form
/// `20261129200000 +0000`); they render from `now_unix`, so a payload can place its event
/// relative to the scenario's frozen plugin clock instead of a fixed date.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureMockHttp {
    /// Reference instant for the body templates, normally the frozen plugin clock.
    #[serde(default)]
    pub now_unix: Option<i64>,
    #[serde(default)]
    pub routes: Vec<FixtureMockRoute>,
}

/// One mock route. The query string is ignored.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureMockRoute {
    /// Absolute request path, for example `/apis/site/v2/sports/football/nfl/scoreboard`.
    pub path: String,
    /// Response body file, relative to the scenario file's directory.
    pub fixture: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentsConfig {
    #[serde(default)]
    pub required: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyContract {
    pub user_access_control: bool,
    #[serde(default)]
    pub users: HashMap<String, UserPolicy>,
    /// `None` preserves an omitted field, which has distinct Tuliprox semantics
    /// from an explicit empty admission-strategy list.
    #[serde(default)]
    pub admission_strategies: Option<Vec<AdmissionStrategy>>,
    /// Overrides the reentry cooldown applied after an eviction. When set, a retry of
    /// the evicted playback inside this window is suppressed instead of evicting its
    /// replacement. Used by the reentry-suppression scenario.
    #[serde(default)]
    pub recent_eviction_reentry_ttl_ms: Option<u64>,
    /// Overrides `reverse_proxy.stream.hls_session_ttl_secs`, the HLS reconnect window.
    #[serde(default)]
    pub hls_session_ttl_secs: Option<u64>,
    /// Overrides `reverse_proxy.stream.provider_affinity_ttl_secs`.
    #[serde(default)]
    pub provider_affinity_ttl_secs: Option<u64>,
    /// Overrides `reverse_proxy.stream.hls_wrap_media_playlist`.
    #[serde(default)]
    pub hls_wrap_media_playlist: Option<bool>,
    #[serde(default)]
    pub grace: Option<GraceContract>,
    #[serde(default)]
    pub provider_max_connections: Option<u16>,
    #[serde(default)]
    pub provider_pool: Vec<ProviderPoolAccount>,
    #[serde(default)]
    pub expected_provider_slots: Option<usize>,
    #[serde(default)]
    pub player_api: Option<bool>,
    #[serde(default)]
    pub user_ui_enabled: Option<bool>,
    #[serde(default)]
    pub player_api_enabled: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPoolAccount {
    pub name: String,
    pub max_connections: u16,
    #[serde(default)]
    pub priority: Option<i16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct UserPlayerFeatures {
    #[serde(default)]
    pub api_enabled: Option<bool>,
    #[serde(default)]
    pub source_switch: Option<bool>,
    #[serde(default)]
    pub joinable_streams: Option<bool>,
    #[serde(default)]
    pub free_shared_joins: Option<bool>,
    #[serde(default)]
    pub max_free_shared_joins: Option<u32>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserPolicy {
    pub max_connections: usize,
    #[serde(default)]
    pub soft_connections: usize,
    #[serde(default)]
    pub filter: Option<String>,
    #[serde(default)]
    pub ui_enabled: Option<bool>,
    #[serde(default)]
    pub player_features: Option<UserPlayerFeatures>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraceContract {
    pub mode: GraceMode,
    pub timeout_millis: u64,
}

impl PolicyContract {
    #[must_use]
    pub fn effective_admission_strategies(&self) -> Vec<AdmissionStrategy> {
        self.admission_strategies.clone().unwrap_or_else(|| {
            self.grace.as_ref().map_or_else(Vec::new, |grace| match grace.mode {
                GraceMode::Instant => vec![AdmissionStrategy::GraceInstantStream],
                GraceMode::HoldStream => vec![AdmissionStrategy::GraceHoldStream],
            })
        })
    }

    #[must_use]
    pub fn provider_capacity(&self) -> Option<usize> {
        if self.provider_pool.is_empty() {
            self.provider_max_connections.map(usize::from)
        } else {
            Some(self.provider_pool.iter().map(|account| usize::from(account.max_connections)).sum())
        }
    }
}

/// Which provider protocol the isolated fixture imports from.
///
/// `m3u` (default) keeps the generated playlist input. `stalker` points the input at the
/// Ministra portal the fixture origin emulates, so the import, the runtime `create_link`
/// resolution and the destination guard can be exercised against a scripted portal.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FixtureInputType {
    #[default]
    M3u,
    Stalker,
}

/// The emulated portal's identity and its scripted refusals.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FixtureStalker {
    /// MAC the fixture input authenticates with. The emulated portal accepts any MAC.
    pub mac_address: String,
    /// MAG preset written into the fixture input. Must be one of the four presets.
    pub mag_preset: String,
    /// Refuse the first `create_link` with a stale-session body (`code` 44) and answer the
    /// retry. A portal that invalidates the session out of band behaves this way; the
    /// playback path has to re-handshake instead of reporting the item as unresolvable.
    pub refuse_create_link_once: bool,
    /// Channels whose `create_link` is always refused with the same stale-session body.
    pub refuse_create_link_markers: Vec<u32>,
    /// Serve a distinct `cmd_1` descriptor command alongside the raw `cmd`.
    pub separate_descriptor_command: bool,
}

impl FixtureStalker {
    pub const PRESETS: [&'static str; 4] = ["generic_safe", "mag250_legacy", "mag254_strict", "ministra_modern"];
}

impl Default for FixtureStalker {
    fn default() -> Self {
        Self {
            mac_address: "00:1A:79:00:00:01".to_owned(),
            mag_preset: "generic_safe".to_owned(),
            refuse_create_link_once: false,
            refuse_create_link_markers: Vec::new(),
            separate_descriptor_command: false,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureFailoverGroupsRuntime {
    #[serde(default)]
    pub stable_after_secs: Option<u64>,
    #[serde(default)]
    pub same_source_retries: Option<u8>,
}

/// Replaces the single generated provider input with one m3u input per name, each served as
/// its own origin account, and turns failover groups on for the generated target. All inputs
/// carry the same channels, so the target groups them automatically.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixtureFailoverGroups {
    pub inputs: Vec<String>,
    #[serde(default)]
    pub runtime: Option<FixtureFailoverGroupsRuntime>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuliproxConfig {
    pub base_url: String,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub input_type: FixtureInputType,
    #[serde(default)]
    pub stalker: FixtureStalker,
    #[serde(default)]
    pub failover_groups: Option<FixtureFailoverGroups>,
    #[serde(default)]
    pub admin_username: Option<String>,
    #[serde(default)]
    pub admin_password_env: Option<String>,
    #[serde(default)]
    pub playlist_url: Option<String>,
    #[serde(default)]
    pub bootstrap: Option<BootstrapConfig>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub playback_endpoint: PlaybackEndpoint,
    #[serde(default)]
    pub fixture_stream: FixtureStreamOptions,
    /// Startup playlist update. `false` publishes no playlist until a task or an API call
    /// asks for one, which lets a scenario fill a plugin's cache before the first match run.
    #[serde(default = "default_true")]
    pub update_on_boot: bool,
    /// Bundled wasm plugins to load for this fixture. Relative directories resolve against
    /// the controller's working directory.
    #[serde(default)]
    pub plugins: Option<FixturePlugins>,
    /// Managed-channel plugin references bound to the generated provider input
    /// (`managed-channels-v1.1`). Each entry is `plugin:<id>`.
    #[serde(default)]
    pub input_managed_channels: Vec<String>,
    /// Managed-channel plugin references bound to the generated target. Each entry is
    /// `plugin:<id>`. A target binding sees the guide the previous update stored for the
    /// target, which an input binding has not.
    #[serde(default)]
    pub target_managed_channels: Vec<String>,
    /// XMLTV guide URLs linked to the generated input (`epg.sources[].url`).
    /// `{mock_http_url}` is replaced with the mock HTTP server address.
    #[serde(default)]
    pub input_epg_sources: Vec<String>,
}

/// Plugin host settings for an isolated fixture.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixturePlugins {
    /// Directory holding one `<id>/` folder per plugin (`target/staged-plugins` after
    /// `make plugins`).
    pub directory: String,
    /// `plugins.batch_size`: items per hook call; the host default when absent.
    #[serde(default)]
    pub batch_size: Option<usize>,
    pub entries: Vec<FixturePluginEntry>,
}

/// One `plugins.plugins[]` entry written to the generated `config.yml`. A config entry
/// is a trust-on-first-use approval in the host.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FixturePluginEntry {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Settings exactly as the plugin's `config-schema.json` expects. `{mock_http_url}`
    /// is replaced with the address of this scenario's mock HTTP server.
    #[serde(default)]
    pub settings: serde_json::Value,
}

const fn default_true() -> bool { true }

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginConfig {
    pub run_id: String,
    #[serde(default)]
    pub account_limit: Option<usize>,
    #[serde(default)]
    pub limit_mode: Option<crate::origin_transport::OriginLimitMode>,
    /// See `OriginPolicy::connect_latency_ms`.
    #[serde(default)]
    pub connect_latency_ms: Option<u64>,
    #[serde(default)]
    pub hls_profile: Option<crate::hls_probe::HlsOriginProfile>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BootstrapConfig {
    pub command: String,
    #[serde(default)]
    pub arguments: Vec<String>,
    pub readiness_url: String,
    #[serde(default = "default_readiness_timeout_millis")]
    pub readiness_timeout_millis: u64,
    /// Files copied into the isolated config directory before the SUT starts, for example a
    /// `failover.d/` override file.
    #[serde(default)]
    pub extra_config_files: Vec<ExtraConfigFile>,
    /// Environment variables for the SUT process, for example the plugin deterministic
    /// clock (`TULIPROX_PLUGIN_FROZEN_CLOCK`).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// One fixture file placed next to the generated `config.yml`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraConfigFile {
    /// Path relative to the scenario file's directory.
    pub source: String,
    /// Path relative to the isolated config directory. Must stay below it.
    pub destination: String,
}

fn default_readiness_timeout_millis() -> u64 { 30_000 }

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    #[default]
    IsolatedFixture,
    ExistingInstance,
}

/// Selects which Tuliprox playback endpoint the controller uses to build stream URLs.
/// `m3u` (default) discovers URLs from the M3U playlist; `xtream` builds an Xtream live URL
/// from the discovered virtual ID. Currently only `xtream_ts` channels support `xtream`.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackEndpoint {
    #[default]
    M3u,
    Xtream,
}

/// Controls per-fixture live-stream sharing. Defaults mirror the current global behaviour
/// (both HLS and MPEG-TS sharing enabled) so existing scenarios are unaffected.
#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FixtureStreamOptions {
    pub share_live_hls: bool,
    pub share_live_mpeg_ts: bool,
    #[serde(default)]
    pub hls_startup_mode: Option<crate::hls_probe::StartupMode>,
    /// Hold back origin segments so missing-head scenarios exercise the selected startup window.
    pub hls_startup_strip_segments: Option<u64>,
}

impl Default for FixtureStreamOptions {
    fn default() -> Self {
        Self {
            share_live_hls: true,
            share_live_mpeg_ts: true,
            hls_startup_mode: None,
            hls_startup_strip_segments: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actor {
    pub id: String,
    pub agent: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password_env: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub client_ip: Option<ClientIp>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientIp {
    pub mode: String,
    #[serde(default)]
    pub value: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Channel {
    pub origin_marker: u32,
    pub protocol: String,
    /// Catalog display name. Defaults to `Test channel <marker>`.
    #[serde(default)]
    pub name: Option<String>,
    /// Catalog `group-title`. Omitted keeps the generated playlist's group-less entry.
    #[serde(default)]
    pub group: Option<String>,
    /// Catalog `tvg-id`. Defaults to `test-<marker>`.
    #[serde(default)]
    pub tvg_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub command_id: String,
    /// Idles the scenario for this many milliseconds, for example to let a
    /// reconnect window lapse between two requests of one playback.
    #[serde(default)]
    pub pause_millis: Option<u64>,
    #[serde(default)]
    pub await_origin: Option<AwaitOrigin>,
    #[serde(default)]
    pub expect: ExpectedPlayback,
    pub start: Option<Start>,
    #[serde(default)]
    pub stop: Option<Stop>,
    #[serde(default)]
    pub repeat: Option<Repeat>,
    #[serde(default)]
    pub await_frames: Option<u64>,
    #[serde(default, rename = "await")]
    pub await_condition: Option<AwaitCondition>,
    #[serde(default)]
    pub assert_origin: Option<AssertOrigin>,
    #[serde(default)]
    pub assert_runtime: Option<RuntimeAssertions>,
    #[serde(default)]
    pub origin_fault: Option<OriginFaultStep>,
    #[serde(default)]
    pub api_request: Option<ApiRequestStep>,
    #[serde(default)]
    pub assert_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub assert_manifest_contains: Option<String>,
    #[serde(default)]
    pub radio_listen: Option<RadioListen>,
    #[serde(default)]
    pub assert_icy: Option<AssertIcy>,
    #[serde(default)]
    pub assert_encoder_count: Option<AssertEncoderCount>,
    #[serde(default)]
    pub tv_listen: Option<TvListen>,
    #[serde(default)]
    pub assert_tv_segment: Option<AssertTvSegment>,
    #[serde(default)]
    pub assert_tv_ts: Option<AssertTvTs>,
    #[serde(default)]
    pub assert_tv_remux_count: Option<AssertTvRemuxCount>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ExpectedRejection {
    #[serde(default)]
    pub custom_video: Option<crate::custom_video::CustomVideoKind>,
    #[serde(default)]
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectedPlayback {
    #[default]
    Streaming,
    Rejected,
    RejectedWith(ExpectedRejection),
    /// A recently evicted playback retried and the SUT terminated it quietly
    /// (HTTP 204, no custom error video, no connection-denied event).
    Suppressed,
    /// The SUT answered with a plain HTTP failure instead of a stream — the SUT's own
    /// rejection statuses are covered by [`Self::Rejected`]. Used where the stream cannot
    /// be served for a reason the SUT reports as an error, such as a Stalker `create_link`
    /// target the destination guard refuses.
    HttpError(u16),
}

impl ExpectedPlayback {
    #[must_use]
    pub fn is_streaming(&self) -> bool { matches!(self, Self::Streaming) }

    #[must_use]
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected | Self::RejectedWith(_) | Self::Suppressed | Self::HttpError(_))
    }

    #[must_use]
    pub fn matches_outcome(&self, outcome: &crate::protocol::PlaybackOutcome) -> bool {
        use crate::protocol::{PlaybackOutcome, RejectionReason};
        match (self, outcome) {
            (Self::Streaming, PlaybackOutcome::Streaming { .. })
            | (Self::Rejected, PlaybackOutcome::AdmissionRejected { .. })
            // A quiet suppression is exactly the 204 the SUT returns for a
            // reentry-protected retry. Any other rejection reason must fail.
            | (Self::Suppressed, PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(204) }) => {
                true
            }
            (Self::HttpError(expected), PlaybackOutcome::HttpError { status }) => expected == status,
            (Self::RejectedWith(expected), PlaybackOutcome::AdmissionRejected { reason }) => match reason {
                RejectionReason::CustomVideo(kind) => {
                    expected.custom_video.is_none_or(|expected_kind| expected_kind == *kind)
                }
                RejectionReason::HttpStatus(status) => {
                    expected.http_status.is_none_or(|expected_status| expected_status == *status)
                }
                _ => expected.custom_video.is_none() && expected.http_status.is_none(),
            },
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AwaitCondition {
    #[serde(default)]
    pub valid_frames: Option<u64>,
}

#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AssertOrigin {
    #[serde(default)]
    pub max_active_tcp: Option<usize>,
    #[serde(default)]
    pub max_active_body: Option<usize>,
    #[serde(default)]
    pub active_body: Option<usize>,
    #[serde(default)]
    pub no_evictions: Option<bool>,
    #[serde(default)]
    pub no_limit_rejections: Option<bool>,
    #[serde(default)]
    pub latest_request_account: Option<String>,
    /// Account of the latest HLS segment request for the scoped marker, proving segment-level
    /// failover independently of manifest requests.
    #[serde(default)]
    pub latest_segment_account: Option<String>,
    /// Account whose HLS segment request failed (answered without a body) right before another
    /// account served a segment. Proves a segment failure triggered the handoff instead of a stall
    /// or timeout; earlier stall/probe switches do not satisfy it.
    #[serde(default)]
    pub segment_failure_before_handoff_from: Option<String>,
    /// Portal handshakes the emulated Stalker portal answered at least.
    #[serde(default)]
    pub stalker_handshakes_at_least: Option<u64>,
    /// `create_link` requests the portal received at least, refusals included.
    #[serde(default)]
    pub stalker_create_links_at_least: Option<u64>,
    /// `create_link` requests the portal refused with a stale-session body, at least.
    #[serde(default)]
    pub stalker_token_refusals_at_least: Option<u64>,
    /// Markers the portal answered with a stream URL, compared as a set. Proves that a
    /// playback resolved the requested channel's own stored command.
    #[serde(default)]
    pub stalker_create_link_markers: Option<Vec<u32>>,
    /// Markers resolved through the portal's `cmd_1` descriptor command.
    #[serde(default)]
    pub stalker_descriptor_markers: Option<Vec<u32>>,
    /// Markers resolved through the raw `cmd` fallback command.
    #[serde(default)]
    pub stalker_raw_command_markers: Option<Vec<u32>>,
}

impl AssertOrigin {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.max_active_tcp.is_none()
            && self.max_active_body.is_none()
            && self.active_body.is_none()
            && self.no_evictions.is_none()
            && self.no_limit_rejections.is_none()
            && self.latest_request_account.is_none()
            && self.latest_segment_account.is_none()
            && self.segment_failure_before_handoff_from.is_none()
            && self.stalker_handshakes_at_least.is_none()
            && self.stalker_create_links_at_least.is_none()
            && self.stalker_token_refusals_at_least.is_none()
            && self.stalker_create_link_markers.is_none()
            && self.stalker_descriptor_markers.is_none()
            && self.stalker_raw_command_markers.is_none()
    }
}

/// A wait step that polls the emulated origin until all configured conditions
/// are met or `timeout_millis` expires.
#[derive(Debug, Clone, Deserialize, Default, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AwaitOrigin {
    #[serde(default)]
    pub timeout_millis: Option<u64>,
    #[serde(flatten)]
    pub condition: AssertOrigin,
}

impl AwaitOrigin {
    pub const DEFAULT_TIMEOUT_MILLIS: u64 = 20_000;
}

/// Per-step assertions against the SUT runtime status (`/api/v1/status`).
///
/// These verify the user-side accounting the operator sees in the Web UI, so a
/// leaked or double-counted connection fails the scenario even when the origin
/// and provider counters look correct.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct RuntimeAssertions {
    #[serde(default)]
    pub active_users: Option<usize>,
    #[serde(default)]
    pub active_user_connections: Option<usize>,
    /// Number of active streams listed by the SUT (`/streams`).
    #[serde(default)]
    pub active_streams: Option<usize>,
    /// Number of distinct `shared_stream_id` values among active shared streams. `1` while several
    /// viewers play proves they joined one shared session.
    #[serde(default)]
    pub distinct_shared_streams: Option<usize>,
    #[serde(default)]
    pub provider_connections: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiRequestStep {
    pub actor: String,
    pub method: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
    #[serde(default)]
    pub member_index: Option<usize>,
    #[serde(default)]
    pub expect_status: Option<u16>,
    /// Statuses that are all acceptable, for a request where more than one answer means the
    /// same thing (a queued update and a busy one both publish). Takes precedence over
    /// `expect_status`.
    #[serde(default)]
    pub expect_status_any: Vec<u16>,
    #[serde(default)]
    pub assert_body_contains: Option<String>,
    /// Every string must appear in the body.
    #[serde(default)]
    pub assert_body_contains_all: Vec<String>,
    /// No string may appear in the body.
    #[serde(default)]
    pub assert_body_not_contains: Vec<String>,
    /// The body must contain each text exactly this many times.
    #[serde(default)]
    pub assert_body_occurrences: BTreeMap<String, usize>,
    /// Poll the request until its body assertions hold, or this many milliseconds pass.
    /// Zero or absent performs one request.
    #[serde(default)]
    pub timeout_millis: Option<u64>,
    #[serde(default)]
    pub poll_interval_millis: Option<u64>,
    #[serde(default)]
    pub assert_headers: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub playback_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PostReadAction {
    #[default]
    KeepOpen,
    Pause,
    Close,
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub actor: String,
    pub playback_id: String,
    pub session_group: String,
    #[serde(default)]
    pub expect_evicted: bool,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub range: Option<String>,
    #[serde(default)]
    pub expected_status: Option<u16>,
    #[serde(default)]
    pub expected_content_range: Option<String>,
    #[serde(default)]
    pub read_limit_bytes: Option<u64>,
    #[serde(default)]
    pub post_read_action: Option<PostReadAction>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub vod_object: Option<String>,
    #[serde(default)]
    pub member_index: Option<usize>,
    #[serde(default)]
    pub assert_headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Stop {
    pub playback_id: String,
    /// Stop only after the held HLS viewer decoded and validated a segment of this origin account.
    #[serde(default)]
    pub after_account: Option<String>,
}

/// A controller-side step that arms or disarms one origin fault mid-scenario.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginFaultStep {
    pub set: Option<OriginFaultSet>,
    pub clear: Option<String>,
}

/// `set` parameters for one origin fault. The fault id is origin-global and is not prefixed
/// when a step is expanded inside a `repeat`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginFaultSet {
    pub id: String,
    pub kind: OriginFaultKind,
    pub account: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub bytes_per_second: Option<u64>,
}

/// JSON body accepted by `PUT /v1/runs/{run_id}/faults/{fault_id}` for the parameterised
/// faults. The id travels in the path, so it is not part of the body.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OriginFaultSpec {
    pub kind: OriginFaultKind,
    pub account: String,
    #[serde(default)]
    pub status: Option<u16>,
    #[serde(default)]
    pub bytes_per_second: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Repeat {
    pub count: usize,
    pub steps: Vec<Step>,
}

pub const MAX_STEP_TIMEOUT_MILLIS: u64 = 300_000;

impl Scenario {
    pub fn from_path(path: &Path) -> Result<Self, TestkitError> {
        let content = fs::read_to_string(path)?;
        let scenario: Self =
            serde_saphyr::from_str(&content).map_err(|error| TestkitError::Configuration(error.to_string()))?;
        scenario.validate()?;
        Ok(scenario)
    }

    #[allow(clippy::too_many_lines)]
    pub fn validate(&self) -> Result<(), TestkitError> {
        if self.schema_version != 1 {
            return Err(TestkitError::Configuration("unsupported scenario schema version".to_owned()));
        }
        if self.name.trim().is_empty() || self.tuliprox.base_url.trim().is_empty() {
            return Err(TestkitError::Configuration("scenario name and Tuliprox URL are required".to_owned()));
        }
        if self.tuliprox.execution_mode == ExecutionMode::IsolatedFixture && self.tuliprox.bootstrap.is_none() {
            return Err(TestkitError::Configuration("isolated_fixture requires a bootstrap definition".to_owned()));
        }
        if let Some(bootstrap) = &self.tuliprox.bootstrap {
            validate_timeout_millis(
                "bootstrap.readiness_timeout_millis",
                Some(bootstrap.readiness_timeout_millis),
                false,
            )?;
        }
        if self.origin.as_ref().is_some_and(|origin| origin.run_id.trim().is_empty()) {
            return Err(TestkitError::Configuration("origin run_id cannot be empty".to_owned()));
        }
        if self.radio.is_some() && self.tv.is_some() {
            return Err(TestkitError::Configuration("radio and tv fixture blocks are mutually exclusive".to_owned()));
        }
        if self.policy_contract.as_ref().and_then(|contract| contract.provider_max_connections) == Some(0) {
            return Err(TestkitError::Configuration(
                "provider_max_connections must be positive when specified".to_owned(),
            ));
        }
        if let Some(contract) = &self.policy_contract {
            validate_provider_pool_contract(contract)?;
        }
        if let Some(profile) = self.origin.as_ref().and_then(|origin| origin.hls_profile.as_ref()) {
            profile.validate()?;
        }
        let actor_ids = self.actors.iter().map(|actor| actor.id.as_str()).collect::<HashSet<_>>();
        if actor_ids.len() != self.actors.len() || actor_ids.iter().any(|id| id.is_empty()) {
            return Err(TestkitError::Configuration("actor IDs must be unique and non-empty".to_owned()));
        }
        let steps = self.expanded_steps()?;
        let mut command_ids = HashSet::new();
        let mut playback_ids = HashSet::new();
        let mut radio_playback_ids = HashSet::new();
        let mut tv_hls_playback_ids = HashSet::new();
        let mut tv_ts_playback_ids = HashSet::new();
        let mut seen_playback_ids = HashSet::new();
        let mut expected_evictions = HashSet::new();
        for step in &steps {
            if !command_ids.insert(step.command_id.as_str()) || step.command_id.is_empty() {
                return Err(TestkitError::Configuration("command IDs must be unique and non-empty".to_owned()));
            }
            validate_step_kind_exclusivity(step)?;
            if step.origin_fault.is_some() {
                validate_origin_fault_step(step)?;
                continue;
            }
            if step.pause_millis.is_some() {
                if !step.expect.is_streaming()
                    || step.await_frames.is_some()
                    || step.await_condition.is_some()
                    || step.assert_origin.is_some()
                    || step.assert_runtime.is_some()
                    || step.assert_headers.is_some()
                    || step.assert_manifest_contains.is_some()
                {
                    return Err(TestkitError::Configuration(
                        "pause_millis cannot be combined with playback expectations or checks".to_owned(),
                    ));
                }
                continue;
            }
            if let Some(await_origin) = &step.await_origin {
                validate_await_origin_step(step, await_origin)?;
                continue;
            }
            if let Some(api_req) = &step.api_request {
                if !actor_ids.contains(api_req.actor.as_str()) {
                    return Err(TestkitError::Configuration(format!("unknown actor {}", api_req.actor)));
                }
                if api_req.path.is_none() && api_req.url.is_none() {
                    return Err(TestkitError::Configuration("api_request requires path or url".to_owned()));
                }
                validate_timeout_millis("api_request.timeout_millis", api_req.timeout_millis, true)?;
                validate_timeout_millis("api_request.poll_interval_millis", api_req.poll_interval_millis, false)?;
                if let Some(text) = api_req.assert_body_occurrences.keys().find(|text| text.trim().is_empty()) {
                    return Err(TestkitError::Configuration(format!(
                        "api_request.assert_body_occurrences has an empty text: {text:?}"
                    )));
                }
                continue;
            }
            if let Some(listen) = &step.radio_listen {
                reject_unsupported_media_step_modifiers(step, "radio_listen", true)?;
                if self.radio.is_none() {
                    return Err(TestkitError::Configuration("radio_listen requires a radio fixture block".to_owned()));
                }
                if !actor_ids.contains(listen.actor.as_str()) {
                    return Err(TestkitError::Configuration(format!("unknown actor {}", listen.actor)));
                }
                if listen.playback_id.is_empty() {
                    return Err(TestkitError::Configuration("radio_listen requires a playback_id".to_owned()));
                }
                if !seen_playback_ids.insert(listen.playback_id.as_str()) {
                    return Err(TestkitError::Configuration(format!("duplicate playback ID {}", listen.playback_id)));
                }
                playback_ids.insert(listen.playback_id.as_str());
                radio_playback_ids.insert(listen.playback_id.as_str());
                continue;
            }
            if let Some(listen) = &step.tv_listen {
                reject_unsupported_media_step_modifiers(step, "tv_listen", true)?;
                if self.tv.is_none() {
                    return Err(TestkitError::Configuration("tv_listen requires a tv fixture block".to_owned()));
                }
                if !actor_ids.contains(listen.actor.as_str()) {
                    return Err(TestkitError::Configuration(format!("unknown actor {}", listen.actor)));
                }
                if listen.playback_id.is_empty() {
                    return Err(TestkitError::Configuration("tv_listen requires a playback_id".to_owned()));
                }
                if !seen_playback_ids.insert(listen.playback_id.as_str()) {
                    return Err(TestkitError::Configuration(format!("duplicate playback ID {}", listen.playback_id)));
                }
                playback_ids.insert(listen.playback_id.as_str());
                match listen.format {
                    TvListenFormat::Hls => tv_hls_playback_ids.insert(listen.playback_id.as_str()),
                    TvListenFormat::Ts => tv_ts_playback_ids.insert(listen.playback_id.as_str()),
                };
                continue;
            }
            if let Some(assert_tv) = &step.assert_tv_segment {
                reject_unsupported_media_step_modifiers(step, "assert_tv_segment", false)?;
                validate_listen_assertion_playback_id(
                    "assert_tv_segment",
                    &assert_tv.playback_id,
                    &tv_hls_playback_ids,
                )?;
                continue;
            }
            if let Some(assert_ts) = &step.assert_tv_ts {
                reject_unsupported_media_step_modifiers(step, "assert_tv_ts", false)?;
                validate_listen_assertion_playback_id("assert_tv_ts", &assert_ts.playback_id, &tv_ts_playback_ids)?;
                continue;
            }
            if let Some(assert_icy) = &step.assert_icy {
                reject_unsupported_media_step_modifiers(step, "assert_icy", false)?;
                validate_listen_assertion_playback_id("assert_icy", &assert_icy.playback_id, &radio_playback_ids)?;
                if assert_icy.stream_title_contains.is_empty() {
                    return Err(TestkitError::Configuration("assert_icy requires stream_title_contains".to_owned()));
                }
                continue;
            }
            if let Some(assert_encoders) = &step.assert_encoder_count {
                reject_unsupported_media_step_modifiers(step, "assert_encoder_count", false)?;
                if assert_encoders.equals.is_none() && assert_encoders.max.is_none() {
                    return Err(TestkitError::Configuration("assert_encoder_count requires equals or max".to_owned()));
                }
                validate_timeout_millis("assert_encoder_count.timeout_millis", assert_encoders.timeout_millis, true)?;
                continue;
            }
            if let Some(assert_remux) = &step.assert_tv_remux_count {
                reject_unsupported_media_step_modifiers(step, "assert_tv_remux_count", false)?;
                if assert_remux.equals.is_none() && assert_remux.max.is_none() {
                    return Err(TestkitError::Configuration("assert_tv_remux_count requires equals or max".to_owned()));
                }
                validate_timeout_millis("assert_tv_remux_count.timeout_millis", assert_remux.timeout_millis, true)?;
                continue;
            }
            let Some(start) = &step.start else {
                let stop = step.stop.as_ref().ok_or_else(|| TestkitError::Configuration("missing stop".to_owned()))?;
                if stop.playback_id.is_empty() || !playback_ids.contains(stop.playback_id.as_str()) {
                    return Err(TestkitError::Configuration(format!(
                        "stop references inactive playback {}",
                        stop.playback_id
                    )));
                }
                if expected_evictions.contains(stop.playback_id.as_str()) {
                    return Err(TestkitError::Configuration(format!(
                        "playback {} expects eviction and cannot be explicitly stopped",
                        stop.playback_id
                    )));
                }
                playback_ids.remove(stop.playback_id.as_str());
                radio_playback_ids.remove(stop.playback_id.as_str());
                tv_hls_playback_ids.remove(stop.playback_id.as_str());
                tv_ts_playback_ids.remove(stop.playback_id.as_str());
                continue;
            };
            if !actor_ids.contains(start.actor.as_str()) {
                return Err(TestkitError::Configuration(format!("unknown actor {}", start.actor)));
            }
            if start.expect_evicted {
                if step.expect.is_rejected()
                    || self.actors.iter().any(|actor| actor.id == start.actor && actor.agent != "local")
                    || ((start.vod_object.is_some()
                        || start.range.is_some()
                        || start.read_limit_bytes.is_some()
                        || start.method.is_some())
                        && (start.post_read_action.is_some_and(|action| action != PostReadAction::KeepOpen)
                            || start.method.as_deref() == Some("HEAD")))
                {
                    return Err(TestkitError::Configuration(
                        "expect_evicted requires a held streaming playback on a local actor".to_owned(),
                    ));
                }
                expected_evictions.insert(start.playback_id.as_str());
            }
            if start.playback_id.is_empty() || start.session_group.is_empty() {
                return Err(TestkitError::Configuration("start requires playback_id and session_group".to_owned()));
            }
            let target_count = [start.url.is_some(), start.channel.is_some(), start.vod_object.is_some()]
                .into_iter()
                .filter(|&v| v)
                .count();
            if target_count != 1 {
                return Err(TestkitError::Configuration(
                    "start requires exactly one of url, channel, or vod_object".to_owned(),
                ));
            }
            if start.url.as_deref().is_some_and(str::is_empty)
                || start.channel.as_deref().is_some_and(str::is_empty)
                || start.vod_object.as_deref().is_some_and(str::is_empty)
            {
                return Err(TestkitError::Configuration(
                    "start URL, channel, or vod_object cannot be empty".to_owned(),
                ));
            }
            if let Some(channel) = &start.channel {
                if !self.channels.contains_key(channel) {
                    return Err(TestkitError::Configuration(format!("unknown channel {channel}")));
                }
            }
            if !seen_playback_ids.insert(start.playback_id.as_str()) {
                return Err(TestkitError::Configuration(format!("duplicate playback ID {}", start.playback_id)));
            }
            playback_ids.insert(start.playback_id.as_str());
            if step.expect.is_rejected()
                && step
                    .await_frames
                    .or_else(|| step.await_condition.as_ref().and_then(|condition| condition.valid_frames))
                    .is_some()
            {
                return Err(TestkitError::Configuration("rejected playback must not await valid frames".to_owned()));
            }
        }
        self.validate_policy_contract()?;
        self.validate_playback_endpoint()?;
        self.validate_stalker_fixture()?;
        self.validate_failover_groups_fixture()?;
        self.validate_extra_config_files()?;
        self.validate_plugins_fixture()?;
        self.validate_mock_http()?;
        Ok(())
    }

    fn validate_policy_contract(&self) -> Result<(), TestkitError> {
        if let Some(contract) = &self.policy_contract {
            if !contract.user_access_control && !contract.users.is_empty() {
                return Err(TestkitError::Configuration("policy users require user_access_control".to_owned()));
            }
            if contract.grace.as_ref().is_some_and(|grace| grace.timeout_millis == 0) {
                return Err(TestkitError::Configuration("grace timeout must be non-zero".to_owned()));
            }
        }
        Ok(())
    }

    fn validate_playback_endpoint(&self) -> Result<(), TestkitError> {
        if self.tuliprox.playback_endpoint == PlaybackEndpoint::Xtream {
            for (name, channel) in &self.channels {
                if channel.protocol != "xtream_ts" {
                    return Err(TestkitError::Configuration(format!(
                        "channel {name} uses protocol '{}' which is not supported with playback_endpoint: xtream (only xtream_ts is supported)",
                        channel.protocol
                    )));
                }
            }
        }
        Ok(())
    }

    /// The emulated Stalker portal only serves what the fixture can answer for: the
    /// channels the scenario declares, the presets the SUT knows, and no multi-account
    /// pool (Stalker aliases carry their own portal identities, which the fixture does
    /// not model).
    fn validate_stalker_fixture(&self) -> Result<(), TestkitError> {
        if self.tuliprox.input_type != FixtureInputType::Stalker {
            if self.tuliprox.stalker.refuse_create_link_once
                || !self.tuliprox.stalker.refuse_create_link_markers.is_empty()
            {
                return Err(TestkitError::Configuration(
                    "stalker portal refusals require input_type: stalker".to_owned(),
                ));
            }
            return Ok(());
        }
        if !FixtureStalker::PRESETS.contains(&self.tuliprox.stalker.mag_preset.as_str()) {
            return Err(TestkitError::Configuration(format!(
                "unknown mag_preset '{}'; expected one of {:?}",
                self.tuliprox.stalker.mag_preset,
                FixtureStalker::PRESETS
            )));
        }
        if self.tuliprox.stalker.mac_address.trim().is_empty() {
            return Err(TestkitError::Configuration("stalker.mac_address cannot be empty".to_owned()));
        }
        if self.policy_contract.as_ref().is_some_and(|contract| !contract.provider_pool.is_empty()) {
            return Err(TestkitError::Configuration(
                "a provider_pool is not supported for input_type: stalker (the fixture portal has one identity)"
                    .to_owned(),
            ));
        }
        let markers =
            self.channels.values().map(|channel| channel.origin_marker).collect::<std::collections::HashSet<_>>();
        for marker in &self.tuliprox.stalker.refuse_create_link_markers {
            if !markers.contains(marker) {
                return Err(TestkitError::Configuration(format!(
                    "stalker.refuse_create_link_markers names marker {marker}, which no channel of this scenario uses"
                )));
            }
        }
        Ok(())
    }

    /// Failover-group inputs are plain m3u inputs of the fixture origin; they cannot be
    /// combined with a provider pool or the Stalker portal, which define the inputs themselves.
    fn validate_failover_groups_fixture(&self) -> Result<(), TestkitError> {
        let Some(failover) = &self.tuliprox.failover_groups else {
            return Ok(());
        };
        let mut names = HashSet::new();
        let valid_names = failover.inputs.iter().all(|name| {
            !name.is_empty()
                && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
                && names.insert(name.as_str())
        });
        if failover.inputs.len() < 2 || !valid_names {
            return Err(TestkitError::Configuration(
                "failover_groups requires at least two unique URL-safe input names".to_owned(),
            ));
        }
        let uses_pool = self
            .policy_contract
            .as_ref()
            .is_some_and(|contract| !contract.provider_pool.is_empty() || contract.provider_max_connections.is_some());
        if uses_pool || self.tuliprox.input_type != FixtureInputType::M3u {
            return Err(TestkitError::Configuration(
                "failover_groups cannot be combined with provider_pool, provider_max_connections or input_type: stalker"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn validate_plugins_fixture(&self) -> Result<(), TestkitError> {
        if let Some(plugins) = &self.tuliprox.plugins {
            if plugins.directory.trim().is_empty() {
                return Err(TestkitError::Configuration("plugins.directory cannot be empty".to_owned()));
            }
            if plugins.entries.is_empty() {
                return Err(TestkitError::Configuration("plugins.entries cannot be empty".to_owned()));
            }
            let mut ids = HashSet::new();
            for entry in &plugins.entries {
                if entry.id.trim().is_empty() || !ids.insert(entry.id.as_str()) {
                    return Err(TestkitError::Configuration("plugins.entries require unique non-empty ids".to_owned()));
                }
                if !entry.settings.is_object() {
                    return Err(TestkitError::Configuration(format!(
                        "plugins.entries[{}].settings must be a mapping",
                        entry.id
                    )));
                }
            }
        }
        if let Some(reference) = self.tuliprox.input_managed_channels.iter().find(|r| r.trim().is_empty()) {
            return Err(TestkitError::Configuration(format!(
                "input_managed_channels has an empty reference: {reference:?}"
            )));
        }
        if let Some(reference) = self.tuliprox.target_managed_channels.iter().find(|r| r.trim().is_empty()) {
            return Err(TestkitError::Configuration(format!(
                "target_managed_channels has an empty reference: {reference:?}"
            )));
        }
        if let Some(source) = self.tuliprox.input_epg_sources.iter().find(|r| r.trim().is_empty()) {
            return Err(TestkitError::Configuration(format!("input_epg_sources has an empty entry: {source:?}")));
        }
        Ok(())
    }

    fn validate_mock_http(&self) -> Result<(), TestkitError> {
        let Some(mock_http) = &self.mock_http else {
            return Ok(());
        };
        if mock_http.routes.is_empty() {
            return Err(TestkitError::Configuration("mock_http.routes cannot be empty".to_owned()));
        }
        let mut paths = HashSet::new();
        for route in &mock_http.routes {
            if !route.path.starts_with('/') || route.path.contains(['?', '#']) {
                return Err(TestkitError::Configuration(format!(
                    "mock_http route '{}' must be an absolute path without query or fragment",
                    route.path
                )));
            }
            if !is_confined_relative_path(&route.fixture) {
                return Err(TestkitError::Configuration(format!(
                    "mock_http fixture '{}' must stay inside the scenario directory",
                    route.fixture
                )));
            }
            if !paths.insert(route.path.as_str()) {
                return Err(TestkitError::Configuration(format!("mock_http route '{}' is declared twice", route.path)));
            }
        }
        Ok(())
    }

    fn validate_extra_config_files(&self) -> Result<(), TestkitError> {
        for file in self.tuliprox.bootstrap.iter().flat_map(|bootstrap| &bootstrap.extra_config_files) {
            if !is_confined_relative_path(&file.destination) {
                return Err(TestkitError::Configuration(format!(
                    "extra_config_files destination '{}' must be a relative path inside the config directory",
                    file.destination
                )));
            }
        }
        Ok(())
    }

    pub fn expanded_steps(&self) -> Result<Vec<Step>, TestkitError> {
        let mut expanded = Vec::new();
        expand_steps(&self.steps, "", &mut expanded)?;
        Ok(expanded)
    }
}

/// True for a non-empty relative path made of normal components only, so joining it to a
/// directory can never leave that directory.
#[must_use]
pub fn is_confined_relative_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path).components().all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// A fault step is a controller-side control-plane action, so it cannot be combined with
/// playback start/stop, pauses, expectations, or assertions.
fn validate_origin_fault_step(step: &Step) -> Result<(), TestkitError> {
    let Some(fault) = &step.origin_fault else {
        return Ok(());
    };
    if step.pause_millis.is_some()
        || step.await_origin.is_some()
        || step.start.is_some()
        || step.stop.is_some()
        || step.repeat.is_some()
        || step.await_frames.is_some()
        || step.await_condition.is_some()
        || step.assert_origin.is_some()
        || step.assert_runtime.is_some()
        || step.assert_headers.is_some()
        || step.assert_manifest_contains.is_some()
        || !step.expect.is_streaming()
    {
        return Err(TestkitError::Configuration(
            "origin_fault cannot be combined with playback steps or checks".to_owned(),
        ));
    }
    if fault.set.is_some() == fault.clear.is_some() {
        return Err(TestkitError::Configuration("origin_fault requires exactly one of set or clear".to_owned()));
    }
    if let Some(set) = &fault.set {
        if set.id.is_empty() {
            return Err(TestkitError::Configuration("origin_fault set requires a non-empty id".to_owned()));
        }
        OriginFault::from_parts(set.kind, set.account.clone(), set.status, set.bytes_per_second)?;
    }
    if let Some(clear_id) = &fault.clear {
        if clear_id.is_empty() {
            return Err(TestkitError::Configuration("origin_fault clear requires a non-empty id".to_owned()));
        }
    }
    Ok(())
}

fn validate_step_kind_exclusivity(step: &Step) -> Result<(), TestkitError> {
    let kind_count = [
        step.origin_fault.is_some(),
        step.pause_millis.is_some(),
        step.await_origin.is_some(),
        step.api_request.is_some(),
        step.repeat.is_some(),
        step.radio_listen.is_some(),
        step.tv_listen.is_some(),
        step.assert_icy.is_some(),
        step.assert_tv_segment.is_some(),
        step.assert_tv_ts.is_some(),
        step.assert_encoder_count.is_some(),
        step.assert_tv_remux_count.is_some(),
        step.start.is_some(),
        step.stop.is_some(),
    ]
    .into_iter()
    .filter(|&present| present)
    .count();
    if kind_count == 0 {
        return Err(TestkitError::Configuration("each step must contain exactly one of start or stop".to_owned()));
    }
    if kind_count > 1 {
        return Err(TestkitError::Configuration("each step must specify only one action or assertion kind".to_owned()));
    }
    Ok(())
}

fn reject_unsupported_media_step_modifiers(step: &Step, kind: &str, allow_expect: bool) -> Result<(), TestkitError> {
    // The media listen executors only distinguish streaming from
    // rejected: detailed variants (exact status, quiet suppression)
    // would silently degrade to a plain rejection check.
    if matches!(kind, "radio_listen" | "tv_listen")
        && matches!(
            step.expect,
            ExpectedPlayback::Suppressed | ExpectedPlayback::RejectedWith(_) | ExpectedPlayback::HttpError(_)
        )
    {
        return Err(TestkitError::Configuration(format!(
            "{kind} does not support detailed expect variants; use streaming or rejected"
        )));
    }
    if (!allow_expect && !step.expect.is_streaming())
        || step.await_frames.is_some()
        || step.await_condition.is_some()
        || step.assert_origin.is_some()
        || step.assert_runtime.is_some()
        || step.assert_headers.is_some()
        || step.assert_manifest_contains.is_some()
    {
        return Err(TestkitError::Configuration(format!(
            "{kind} cannot be combined with unsupported playback checks or modifiers"
        )));
    }
    Ok(())
}

fn validate_listen_assertion_playback_id(
    kind: &str,
    playback_id: &str,
    active: &HashSet<&str>,
) -> Result<(), TestkitError> {
    if playback_id.is_empty() {
        return Err(TestkitError::Configuration(format!("{kind} requires a playback_id")));
    }
    if !active.contains(playback_id) {
        return Err(TestkitError::Configuration(format!(
            "{kind} references unknown or inactive playback {playback_id}"
        )));
    }
    Ok(())
}

fn validate_timeout_millis(label: &str, value: Option<u64>, allow_zero: bool) -> Result<(), TestkitError> {
    let Some(millis) = value else {
        return Ok(());
    };
    let min = u64::from(!allow_zero);
    if millis < min || millis > MAX_STEP_TIMEOUT_MILLIS {
        return Err(TestkitError::Configuration(format!(
            "{label} must be between {min} and {MAX_STEP_TIMEOUT_MILLIS}"
        )));
    }
    Ok(())
}

fn validate_await_origin_step(step: &Step, await_origin: &AwaitOrigin) -> Result<(), TestkitError> {
    if step.start.is_some()
        || step.stop.is_some()
        || step.repeat.is_some()
        || step.pause_millis.is_some()
        || step.origin_fault.is_some()
        || step.api_request.is_some()
        || step.await_frames.is_some()
        || step.await_condition.is_some()
        || step.assert_origin.is_some()
        || step.assert_runtime.is_some()
        || step.assert_headers.is_some()
        || step.assert_manifest_contains.is_some()
        || !step.expect.is_streaming()
    {
        return Err(TestkitError::Configuration(
            "await_origin cannot be combined with playback steps, expectations or checks".to_owned(),
        ));
    }
    validate_timeout_millis("timeout_millis", await_origin.timeout_millis, false)?;
    if await_origin.condition.is_empty() {
        return Err(TestkitError::Configuration("await_origin requires at least one condition to wait for".to_owned()));
    }
    Ok(())
}

fn validate_provider_pool_contract(contract: &PolicyContract) -> Result<(), TestkitError> {
    if contract.provider_max_connections.is_some() && !contract.provider_pool.is_empty() {
        return Err(TestkitError::Configuration(
            "provider_max_connections and provider_pool are mutually exclusive".to_owned(),
        ));
    }
    let mut account_names = HashSet::new();
    for account in &contract.provider_pool {
        let valid_name = !account.name.is_empty()
            && account.name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if !valid_name || account.max_connections == 0 || !account_names.insert(account.name.as_str()) {
            return Err(TestkitError::Configuration(
                "provider_pool accounts require unique URL-safe names and positive max_connections".to_owned(),
            ));
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn expand_steps(steps: &[Step], prefix: &str, expanded: &mut Vec<Step>) -> Result<(), TestkitError> {
    const MAX_REPEAT_COUNT: usize = 1_000;
    for step in steps {
        if step.command_id.is_empty() {
            return Err(TestkitError::Configuration("command IDs must be unique and non-empty".to_owned()));
        }
        validate_step_kind_exclusivity(step)?;
        if step.origin_fault.is_some() {
            validate_origin_fault_step(step)?;
            let mut child = step.clone();
            child.command_id = format!("{prefix}{}", step.command_id);
            expanded.push(child);
            continue;
        }
        if step.api_request.is_some() {
            let mut child = step.clone();
            child.command_id = format!("{prefix}{}", step.command_id);
            expanded.push(child);
            continue;
        }
        if step.pause_millis.is_some() {
            validate_timeout_millis("pause_millis", step.pause_millis, false)?;
            let mut child = step.clone();
            child.command_id = format!("{prefix}{}", step.command_id);
            expanded.push(child);
            continue;
        }
        if let Some(await_origin) = &step.await_origin {
            validate_await_origin_step(step, await_origin)?;
            let mut child = step.clone();
            child.command_id = format!("{prefix}{}", step.command_id);
            expanded.push(child);
            continue;
        }
        if let Some(repeat) = &step.repeat {
            if step.start.is_some() || step.stop.is_some() {
                return Err(TestkitError::Configuration("repeat cannot be combined with start or stop".to_owned()));
            }
            if repeat.count == 0 || repeat.count > MAX_REPEAT_COUNT || repeat.steps.is_empty() {
                return Err(TestkitError::Configuration("repeat requires 1 through 1000 child steps".to_owned()));
            }
            for iteration in 0..repeat.count {
                expand_steps(&repeat.steps, &format!("{prefix}{}:{iteration}:", step.command_id), expanded)?;
            }
            continue;
        }
        if step.radio_listen.is_some()
            || step.assert_icy.is_some()
            || step.assert_encoder_count.is_some()
            || step.tv_listen.is_some()
            || step.assert_tv_segment.is_some()
            || step.assert_tv_ts.is_some()
            || step.assert_tv_remux_count.is_some()
        {
            let mut child = step.clone();
            child.command_id = format!("{prefix}{}", step.command_id);
            if let Some(listen) = child.radio_listen.as_mut() {
                listen.playback_id = format!("{prefix}{}", listen.playback_id);
            }
            if let Some(listen) = child.tv_listen.as_mut() {
                listen.playback_id = format!("{prefix}{}", listen.playback_id);
            }
            if let Some(assert_icy) = child.assert_icy.as_mut() {
                assert_icy.playback_id = format!("{prefix}{}", assert_icy.playback_id);
            }
            if let Some(assert_tv) = child.assert_tv_segment.as_mut() {
                assert_tv.playback_id = format!("{prefix}{}", assert_tv.playback_id);
            }
            if let Some(assert_ts) = child.assert_tv_ts.as_mut() {
                assert_ts.playback_id = format!("{prefix}{}", assert_ts.playback_id);
            }
            expanded.push(child);
            continue;
        }
        if step.start.is_some() == step.stop.is_some() {
            return Err(TestkitError::Configuration("each step must contain exactly one of start or stop".to_owned()));
        }
        let mut child = step.clone();
        child.command_id = format!("{prefix}{}", step.command_id);
        if let Some(start) = child.start.as_mut() {
            start.playback_id = format!("{prefix}{}", start.playback_id);
            start.session_group = format!("{prefix}{}", start.session_group);
        }
        if let Some(stop) = child.stop.as_mut() {
            stop.playback_id = format!("{prefix}{}", stop.playback_id);
        }
        expanded.push(child);
    }
    Ok(())
}

#[must_use]
pub fn lease_duration(millis: u64) -> Duration { Duration::from_millis(millis.max(1)) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_eviction_requires_held_vod_playback() -> Result<(), TestkitError> {
        let mut scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: vod-eviction-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: start
    start: { actor: a, playback_id: vod, session_group: vod, vod_object: movie.mkv, expect_evicted: true, post_read_action: close }
",
        )
        .map_err(|error| TestkitError::Configuration(error.to_string()))?;
        assert!(scenario.validate().is_err());

        scenario.steps[0]
            .start
            .as_mut()
            .ok_or_else(|| TestkitError::Configuration("missing start".to_owned()))?
            .post_read_action = Some(PostReadAction::Pause);
        assert!(scenario.validate().is_err());
        scenario.steps[0]
            .start
            .as_mut()
            .ok_or_else(|| TestkitError::Configuration("missing start".to_owned()))?
            .post_read_action = Some(PostReadAction::KeepOpen);
        assert!(scenario.validate().is_ok());
        scenario.steps[0]
            .start
            .as_mut()
            .ok_or_else(|| TestkitError::Configuration("missing start".to_owned()))?
            .method = Some("HEAD".to_owned());
        assert!(scenario.validate().is_err());
        Ok(())
    }

    #[test]
    fn duplicate_playbacks_are_rejected() {
        let scenario = Scenario {
            radio: None,
            radio_media_dir: None,
            tv: None,
            tv_media_dir: None,
            mock_http: None,
            schema_version: 1,
            name: "test".to_owned(),
            tuliprox: TuliproxConfig {
                plugins: None,
                update_on_boot: true,
                input_managed_channels: Vec::new(),
                target_managed_channels: Vec::new(),
                input_epg_sources: Vec::new(),
                base_url: "http://example.invalid".to_owned(),
                api_base_url: None,
                admin_username: None,
                admin_password_env: None,
                playlist_url: None,
                bootstrap: None,
                execution_mode: ExecutionMode::IsolatedFixture,
                playback_endpoint: PlaybackEndpoint::default(),
                fixture_stream: FixtureStreamOptions::default(),
                input_type: FixtureInputType::default(),
                stalker: FixtureStalker::default(),
                failover_groups: None,
            },
            origin: None,
            actors: vec![Actor {
                id: "a".to_owned(),
                agent: "local".to_owned(),
                username: None,
                password_env: None,
                user_agent: None,
                client_ip: None,
            }],
            channels: HashMap::new(),
            agents: AgentsConfig::default(),
            policy_contract: None,
            steps: (0..2)
                .map(|number| Step {
                    command_id: number.to_string(),
                    pause_millis: None,
                    await_origin: None,
                    expect: ExpectedPlayback::Streaming,
                    start: Some(Start {
                        actor: "a".to_owned(),
                        playback_id: "same".to_owned(),
                        session_group: "s".to_owned(),
                        url: Some("http://example.invalid".to_owned()),
                        channel: None,
                        ..Default::default()
                    }),
                    stop: None,
                    repeat: None,
                    await_frames: None,
                    await_condition: None,
                    assert_origin: None,
                    assert_runtime: None,
                    origin_fault: None,
                    api_request: None,
                    assert_headers: None,
                    assert_manifest_contains: None,
                    radio_listen: None,
                    assert_icy: None,
                    assert_encoder_count: None,
                    tv_listen: None,
                    assert_tv_segment: None,
                    assert_tv_ts: None,
                    assert_tv_remux_count: None,
                })
                .collect(),
        };
        assert!(scenario.validate().is_err());
    }

    #[test]
    fn checked_in_admission_scenarios_match_the_versioned_schema() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/testkit/scenarios");
        for filename in [
            "hard-limit.yml",
            "evict-same-ip-latest.yml",
            "evict-same-ip-oldest.yml",
            "evict-user-oldest.yml",
            "evict-user-latest.yml",
            "provider-hard-limit.yml",
            "m3u-hls-retries-stable-provider-lease.yml",
            "m3u-hls-provider-affinity-after-lease-expiry.yml",
            "shared-stream-single-provider-slot.yml",
            "vod-range-reopen-preserves-three-live.yml",
            "vod-range-reopen-strict-cap.yml",
            "vod-reopen-backpressured-body.yml",
            "live-ts-same-channel-retry-latest-wins.yml",
            "live-ts-channel-switch-single-user-two-provider-slots.yml",
            "reentry-suppresses-evicted-retry.yml",
            "soft-slot-precedes-eviction.yml",
            "soft-slot-exhausts-without-upstream-leak.yml",
            "radio-station-shared-encoder.yml",
            "tv-channel-shared-hls.yml",
            "tv-channel-shared-ts.yml",
        ] {
            if let Err(error) = Scenario::from_path(&root.join(filename)) {
                panic!("{filename}: {error:?}");
            }
        }
        let parsed =
            Scenario::from_path(&root.join("radio-station-shared-encoder.yml")).expect("the radio scenario parses");
        let radio = parsed.radio.as_ref().expect("the radio fixture block is configured");
        assert_eq!(radio.station_name, "Test Radio");
        assert_eq!(radio.artist, "Testkit Artist");
        assert_eq!(radio.title, "Test Tone");
        let steps = parsed.expanded_steps().expect("the radio steps expand");
        let listens: Vec<&Step> = steps.iter().filter(|step| step.radio_listen.is_some()).collect();
        assert_eq!(listens.len(), 5, "three shared listeners plus two limited listens");
        assert_eq!(listens.iter().filter(|step| step.expect.is_rejected()).count(), 1);
        assert!(steps.iter().any(|step| step.assert_icy.is_some()));
        assert!(steps.iter().any(|step| step.assert_encoder_count.as_ref().and_then(|count| count.equals) == Some(0)));

        // The TS sibling scenario parses too, with shared and limited
        // ts listeners and remux/encoder assertions.
        let ts_parsed = Scenario::from_path(&root.join("tv-channel-shared-ts.yml")).expect("the tv ts scenario parses");
        let ts_steps = ts_parsed.expanded_steps().expect("the tv ts steps expand");
        let ts_listens: Vec<&Step> = ts_steps
            .iter()
            .filter(|step| step.tv_listen.as_ref().is_some_and(|listen| listen.format == TvListenFormat::Ts))
            .collect();
        assert_eq!(ts_listens.len(), 5, "two shared ts listeners plus three limited listens");
        assert_eq!(ts_listens.iter().filter(|step| step.expect.is_rejected()).count(), 1);
        assert!(ts_steps.iter().any(|step| step.assert_tv_ts.is_some()));
        assert!(ts_steps
            .iter()
            .any(|step| step.assert_encoder_count.as_ref().and_then(|count| count.equals) == Some(0)));
        assert_eq!(
            ts_steps
                .iter()
                .filter(|step| step.assert_tv_remux_count.as_ref().and_then(|count| count.equals) == Some(1))
                .count(),
            2,
            "one-remuxer assertions before and after the disconnect"
        );
    }

    #[test]
    fn the_matchday_scenario_parses_with_its_plugin_and_mock_http_fixture() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/testkit/scenarios");
        let scenario = Scenario::from_path(&root.join("matchday-managed-channels.yml")).expect("the scenario parses");
        let plugins = scenario.tuliprox.plugins.as_ref().expect("the plugin fixture is configured");
        assert_eq!(plugins.entries.len(), 1);
        assert_eq!(plugins.entries[0].id, "matchday");
        assert_eq!(plugins.entries[0].settings["espn_base_url"], "{mock_http_url}");
        assert_eq!(scenario.tuliprox.input_managed_channels, ["plugin:matchday"]);
        assert!(!scenario.tuliprox.update_on_boot, "the schedules are cached before the first playlist update");
        let mock_http = scenario.mock_http.as_ref().expect("the mock ESPN server is configured");
        assert_eq!(mock_http.now_unix, Some(1_795_953_600));
        assert_eq!(mock_http.routes[0].path, "/football/nfl/scoreboard");
        let channel = &scenario.channels["nfl-lions-chiefs"];
        assert_eq!(channel.group.as_deref(), Some("Sports"));
        assert_eq!(channel.name.as_deref(), Some("NFL 01: Detroit Lions vs Kansas City Chiefs"));
    }

    #[test]
    fn the_matchday_linear_scenario_parses_with_a_target_binding_and_a_guide() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/testkit/scenarios");
        let scenario = Scenario::from_path(&root.join("matchday-linear-channel.yml")).expect("the scenario parses");
        assert_eq!(scenario.tuliprox.target_managed_channels, ["plugin:matchday"]);
        assert_eq!(scenario.tuliprox.input_epg_sources, ["{mock_http_url}/guide.xmltv"]);
        assert!(scenario.tuliprox.input_managed_channels.is_empty(), "the plugin is bound to the target only");
        let plugins = scenario.tuliprox.plugins.as_ref().expect("the plugin fixture is configured");
        assert_eq!(plugins.entries[0].settings["fallback_streams"], "failover");
        assert_eq!(plugins.entries[0].settings["sources"][0]["linear"], serde_json::json!(["^ESPN 2$"]));
        let mock_http = scenario.mock_http.as_ref().expect("the mock server is configured");
        assert_eq!(mock_http.routes.len(), 2);
        assert_eq!(mock_http.routes[1].path, "/guide.xmltv");
        let linear = &scenario.channels["espn2"];
        assert_eq!(linear.tvg_id.as_deref(), Some("espn2-us"));
        let check = scenario
            .steps
            .iter()
            .find(|step| step.command_id == "linear-channel-joins-the-event-channel")
            .expect("the check step exists");
        let request = check.api_request.as_ref().expect("the check is an api request");
        assert_eq!(
            request.assert_body_occurrences.get("tvg-id=\"matchday-event-401671789\""),
            Some(&2),
            "the event channel carries the game stream and the normal channel"
        );
    }

    #[test]
    fn empty_target_references_and_guide_entries_are_refused() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: target-validation
tuliprox:
  base_url: http://example.invalid
  execution_mode: existing_instance
  target_managed_channels: ['']
",
        )
        .unwrap();
        let error = scenario.validate().expect_err("an empty target reference is refused");
        assert!(
            matches!(&error, TestkitError::Configuration(message) if message.contains("target_managed_channels")),
            "{error}"
        );

        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: guide-validation
tuliprox:
  base_url: http://example.invalid
  execution_mode: existing_instance
  input_epg_sources: [' ']
",
        )
        .unwrap();
        let error = scenario.validate().expect_err("an empty guide entry is refused");
        assert!(
            matches!(&error, TestkitError::Configuration(message) if message.contains("input_epg_sources")),
            "{error}"
        );
    }

    #[test]
    fn an_empty_occurrence_text_is_refused() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: occurrence-validation
tuliprox:
  base_url: http://example.invalid
  execution_mode: existing_instance
actors:
  - id: viewer
    agent: local
steps:
  - command_id: check
    api_request:
      actor: viewer
      method: GET
      path: /m3u
      assert_body_occurrences: { '': 2 }
",
        )
        .unwrap();
        let error = scenario.validate().expect_err("an empty occurrence text is refused");
        assert!(
            matches!(&error, TestkitError::Configuration(message) if message.contains("assert_body_occurrences")),
            "{error}"
        );
    }

    #[test]
    fn a_plugin_fixture_without_entries_is_refused() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: plugin-validation
tuliprox:
  base_url: http://example.invalid
  execution_mode: existing_instance
  plugins: { directory: target/staged-plugins, entries: [] }
",
        )
        .unwrap();
        let error = scenario.validate().expect_err("an empty plugin entry list is refused");
        assert!(matches!(&error, TestkitError::Configuration(message) if message.contains("entries")), "{error}");
    }

    #[test]
    fn a_mock_http_route_outside_the_scenario_directory_is_refused() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: mock-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
mock_http:
  now_unix: 1795953600
  routes:
    - path: /scoreboard
      fixture: ../outside.json
",
        )
        .unwrap();
        let error = scenario.validate().expect_err("a fixture outside the scenario dir is refused");
        assert!(
            matches!(&error, TestkitError::Configuration(message) if message.contains("inside the scenario")),
            "{error}"
        );
    }

    #[test]
    fn pause_step_expands_alone_and_rejects_combinations() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: pause-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: wait
    pause_millis: 1500
",
        )
        .unwrap();
        assert!(scenario.validate().is_ok());
        assert_eq!(scenario.expanded_steps().unwrap()[0].pause_millis, Some(1_500));

        for invalid_step in [
            "{ command_id: wait, pause_millis: 0 }",
            "{ command_id: wait, pause_millis: 300001 }",
            "{ command_id: wait, pause_millis: 10, stop: { playback_id: missing } }",
            "{ command_id: wait, pause_millis: 10, expect: rejected }",
            "{ command_id: wait, pause_millis: 10, expect: suppressed }",
            "{ command_id: wait, pause_millis: 10, await_frames: 0 }",
            "{ command_id: wait, pause_millis: 10, await: { valid_frames: 1 } }",
            "{ command_id: wait, pause_millis: 10, await: {} }",
            "{ command_id: wait, pause_millis: 10, assert_origin: {} }",
            "{ command_id: wait, pause_millis: 10, assert_runtime: {} }",
            "{ command_id: wait, pause_millis: 10, await_origin: { latest_segment_account: input-b } }",
        ] {
            let yaml = format!(
                "schema_version: 1\nname: pause-invalid\ntuliprox: {{ base_url: http://example.invalid, execution_mode: existing_instance }}\nactors: [{{ id: a, agent: local }}]\nsteps: [{invalid_step}]\n"
            );
            let scenario: Scenario = serde_saphyr::from_str(&yaml).unwrap();
            assert!(scenario.validate().is_err(), "{invalid_step}");
        }
    }

    #[test]
    fn radio_steps_parse_validate_and_reject_bad_combinations() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: radio-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local, username: listener }]
radio: { station_name: Night FM, artist: Testkit Artist, title: Test Tone }
steps:
  - command_id: listen-1
    radio_listen: { actor: a, playback_id: pb-1 }
  - command_id: check-icy
    assert_icy: { playback_id: pb-1, stream_title_contains: 'StreamTitle=' }
  - command_id: check-encoders
    assert_encoder_count: { max: 1 }
  - command_id: stop-1
    stop: { playback_id: pb-1 }
",
        )
        .unwrap();
        assert!(scenario.validate().is_ok(), "{:?}", scenario.validate());
        let radio = scenario.radio.as_ref().unwrap();
        assert_eq!(radio.station_name, "Night FM");
        assert_eq!(radio.artist, "Testkit Artist");
        assert_eq!(radio.title, "Test Tone");

        for invalid in [
            // radio_listen without a radio fixture block
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps: [{ command_id: l, radio_listen: { actor: a, playback_id: p } }]\n",
            // duplicate radio playback id
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps: [{ command_id: l1, radio_listen: { actor: a, playback_id: p } }, { command_id: l2, radio_listen: { actor: a, playback_id: p } }]\n",
            // unknown actor
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps: [{ command_id: l, radio_listen: { actor: ghost, playback_id: p } }]\n",
            // stop of a never-started radio playback
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps: [{ command_id: s, stop: { playback_id: p } }]\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "{invalid}");
        }
    }

    #[test]
    fn origin_fault_step_parses_and_validates() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: origin-fault-validation
tuliprox:
  base_url: http://example.invalid
  execution_mode: existing_instance
actors: []
steps:
  - command_id: break-input-a-manifest
    origin_fault: { set: { id: a-manifest, kind: hls_manifest_status, account: input-a, status: 404 } }
  - command_id: break-input-a-segment
    origin_fault: { set: { id: a-segment, kind: hls_segment_status, account: input-a, status: 503 } }
  - command_id: slow-input-a
    origin_fault: { set: { id: a-slow, kind: slow_segment_body, account: input-a, bytes_per_second: 8 } }
  - command_id: heal-input-a
    origin_fault: { clear: a-manifest }
",
        )
        .unwrap();
        assert!(scenario.validate().is_ok());
        let expanded = scenario.expanded_steps().unwrap();
        assert_eq!(expanded.len(), 4);
        assert!(expanded[0].origin_fault.as_ref().unwrap().set.is_some());
        assert_eq!(
            expanded[1].origin_fault.as_ref().unwrap().set.as_ref().map(|set| set.kind),
            Some(OriginFaultKind::HlsSegmentStatus)
        );
        assert_eq!(expanded[3].origin_fault.as_ref().unwrap().clear.as_deref(), Some("a-manifest"));
    }

    #[test]
    fn origin_fault_step_rejects_invalid_shapes() {
        for invalid_step in [
            "{ command_id: both, origin_fault: { set: { id: a, kind: hls_manifest_status, account: x, status: 404 }, clear: a } }",
            "{ command_id: neither, origin_fault: {} }",
            "{ command_id: missing-status, origin_fault: { set: { id: a, kind: hls_manifest_status, account: x } } }",
            "{ command_id: bad-rate, origin_fault: { set: { id: a, kind: slow_segment_body, account: x, bytes_per_second: 0 } } }",
            "{ command_id: combined, origin_fault: { set: { id: a, kind: hls_manifest_status, account: x, status: 404 } }, pause_millis: 10 }",
            "{ command_id: combined-start, origin_fault: { clear: a }, start: { actor: a, playback_id: p, session_group: s, url: http://x } }",
        ] {
            let yaml = format!(
                "schema_version: 1\nname: origin-fault-invalid\ntuliprox: {{ base_url: http://example.invalid, execution_mode: existing_instance }}\nactors: [{{ id: a, agent: local }}]\nsteps: [{invalid_step}]\n"
            );
            let scenario: Scenario = serde_saphyr::from_str(&yaml).unwrap();
            assert!(scenario.validate().is_err(), "{invalid_step}");
        }
    }

    #[test]
    fn await_origin_step_parses_and_validates() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: await-origin-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: wait-for-origin
    await_origin:
      latest_segment_account: input-b
      timeout_millis: 15000
",
        )
        .unwrap();
        assert!(scenario.validate().is_ok());
        let expanded = scenario.expanded_steps().unwrap();
        assert_eq!(expanded.len(), 1);
        let await_origin = expanded[0].await_origin.as_ref().unwrap();
        assert_eq!(await_origin.timeout_millis, Some(15_000));
        assert_eq!(await_origin.condition.latest_segment_account.as_deref(), Some("input-b"));
    }

    #[test]
    fn await_origin_step_rejects_invalid_combinations_and_values() {
        for invalid_step in [
            "{ command_id: wait, await_origin: {} }",
            "{ command_id: wait, await_origin: { timeout_millis: 0, latest_segment_account: input-b } }",
            "{ command_id: wait, await_origin: { timeout_millis: 300001, latest_segment_account: input-b } }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, stop: { playback_id: missing } }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, expect: rejected }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, pause_millis: 10 }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, await_frames: 1 }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, assert_origin: {} }",
            "{ command_id: wait, await_origin: { latest_segment_account: input-b }, assert_runtime: {} }",
        ] {
            let yaml = format!(
                "schema_version: 1\nname: await-origin-invalid\ntuliprox: {{ base_url: http://example.invalid, execution_mode: existing_instance }}\nactors: [{{ id: a, agent: local }}]\nsteps: [{invalid_step}]\n"
            );
            let scenario: Result<Scenario, _> = serde_saphyr::from_str(&yaml);
            if let Ok(scenario) = scenario {
                assert!(scenario.validate().is_err(), "expected validation error for {invalid_step}");
            }
        }
    }

    #[test]
    fn await_origin_step_rejects_unknown_fields() {
        let yaml = r"
schema_version: 1
name: await-origin-unknown
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: wait
    await_origin:
      nonexistent_field: true
";
        let scenario: Result<Scenario, _> = serde_saphyr::from_str(yaml);
        assert!(scenario.is_err());
    }

    #[test]
    fn stop_must_reference_an_active_playback() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: stop-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: stop-missing
    stop: { playback_id: missing }
",
        )
        .unwrap();
        assert!(scenario.validate().is_err());
    }

    #[test]
    fn repeat_derives_distinct_playback_and_command_ids_per_iteration() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: repeat-validation
tuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }
actors: [{ id: a, agent: local }]
steps:
  - command_id: repeat
    repeat:
      count: 2
      steps:
        - command_id: begin
          start: { actor: a, playback_id: playback, session_group: session, url: http://example.invalid/17.ts }
        - command_id: end
          stop: { playback_id: playback }
",
        )
        .unwrap();
        assert!(scenario.validate().is_ok());
        let expanded = scenario.expanded_steps().unwrap();
        assert_eq!(expanded.len(), 4);
        assert_eq!(expanded[0].command_id, "repeat:0:begin");
        assert_eq!(expanded[0].start.as_ref().map(|start| start.playback_id.as_str()), Some("repeat:0:playback"));
        assert_eq!(expanded[2].command_id, "repeat:1:begin");
        assert_eq!(expanded[3].stop.as_ref().map(|stop| stop.playback_id.as_str()), Some("repeat:1:playback"));
    }

    #[test]
    fn http_error_expectation_matches_only_the_declared_status() {
        use crate::protocol::PlaybackOutcome;

        let expected = ExpectedPlayback::HttpError(502);
        assert!(expected.matches_outcome(&PlaybackOutcome::HttpError { status: 502 }));
        assert!(!expected.matches_outcome(&PlaybackOutcome::HttpError { status: 400 }));
        assert!(!expected.matches_outcome(&PlaybackOutcome::Streaming { frames: 1, bytes: 1 }));
        // A status the SUT itself reports as a rejection is a different outcome class.
        assert!(!expected.matches_outcome(&PlaybackOutcome::AdmissionRejected {
            reason: crate::protocol::RejectionReason::HttpStatus(502)
        }));
        assert!(expected.is_rejected(), "an error step must not await frames");
    }

    #[test]
    fn stalker_fixture_validation_rejects_unknown_presets_and_markers() {
        let mut scenario = Scenario {
            radio: None,
            radio_media_dir: None,
            tv: None,
            tv_media_dir: None,
            mock_http: None,
            schema_version: 1,
            name: "stalker".to_owned(),
            tuliprox: TuliproxConfig {
                plugins: None,
                update_on_boot: true,
                input_managed_channels: Vec::new(),
                target_managed_channels: Vec::new(),
                input_epg_sources: Vec::new(),
                base_url: "http://example.invalid".to_owned(),
                api_base_url: None,
                admin_username: None,
                admin_password_env: None,
                playlist_url: None,
                bootstrap: Some(BootstrapConfig {
                    env: BTreeMap::new(),
                    command: "true".to_owned(),
                    arguments: Vec::new(),
                    readiness_url: "http://example.invalid/healthcheck".to_owned(),
                    readiness_timeout_millis: 1000,
                    extra_config_files: Vec::new(),
                }),
                execution_mode: ExecutionMode::IsolatedFixture,
                playback_endpoint: PlaybackEndpoint::M3u,
                fixture_stream: FixtureStreamOptions::default(),
                input_type: FixtureInputType::Stalker,
                stalker: FixtureStalker::default(),
                failover_groups: None,
            },
            origin: None,
            actors: Vec::new(),
            channels: HashMap::from([(
                "live-17".to_owned(),
                Channel { origin_marker: 17, protocol: "xtream_ts".to_owned(), name: None, group: None, tvg_id: None },
            )]),
            agents: AgentsConfig::default(),
            policy_contract: None,
            steps: Vec::new(),
        };
        assert!(scenario.validate().is_ok());

        scenario.tuliprox.stalker.mag_preset = "mag999".to_owned();
        assert!(scenario.validate().is_err(), "an unknown MAG preset must be rejected");

        scenario.tuliprox.stalker.mag_preset = "generic_safe".to_owned();
        scenario.tuliprox.stalker.refuse_create_link_markers = vec![42];
        assert!(scenario.validate().is_err(), "a marker no channel uses must be rejected");

        scenario.tuliprox.input_type = FixtureInputType::M3u;
        scenario.tuliprox.stalker.refuse_create_link_markers.clear();
        scenario.tuliprox.stalker.refuse_create_link_once = true;
        assert!(scenario.validate().is_err(), "portal refusals require a stalker input");
    }

    #[test]
    fn rejected_playback_does_not_match_500_corrupt_data_or_early_eof() {
        use crate::{
            custom_video::CustomVideoKind,
            protocol::{PlaybackOutcome, RejectionReason},
        };

        let expected_rejected = ExpectedPlayback::Rejected;

        // Proved admission rejection matches
        let valid_cv = PlaybackOutcome::AdmissionRejected {
            reason: RejectionReason::CustomVideo(CustomVideoKind::UserConnectionsExhausted),
        };
        assert!(expected_rejected.matches_outcome(&valid_cv));

        let valid_http = PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(429) };
        assert!(expected_rejected.matches_outcome(&valid_http));

        // HTTP 500 MUST NOT pass as expected rejection
        let http_500 = PlaybackOutcome::HttpError { status: 500 };
        assert!(!expected_rejected.matches_outcome(&http_500));

        // Invalid marker/corrupt frame MUST NOT pass
        let invalid_marker = PlaybackOutcome::InvalidData { message: "wrong marker".to_owned() };
        assert!(!expected_rejected.matches_outcome(&invalid_marker));

        // Early EOF MUST NOT pass
        let early_eof = PlaybackOutcome::UnexpectedEof { frames: 0, bytes: 0 };
        assert!(!expected_rejected.matches_outcome(&early_eof));

        // Transport error MUST NOT pass
        let transport_err = PlaybackOutcome::TransportError { message: "connection reset".to_owned() };
        assert!(!expected_rejected.matches_outcome(&transport_err));

        // Idle timeout MUST NOT pass
        assert!(!expected_rejected.matches_outcome(&PlaybackOutcome::IdleTimeout));
    }

    #[test]
    fn suppressed_matches_only_204_quiet_termination() {
        use crate::{
            custom_video::CustomVideoKind,
            protocol::{PlaybackOutcome, RejectionReason},
        };

        let suppressed = ExpectedPlayback::Suppressed;
        assert!(suppressed
            .matches_outcome(&PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(204) }));
        // A custom error video (the regression this scenario guards against) must fail.
        assert!(!suppressed.matches_outcome(&PlaybackOutcome::AdmissionRejected {
            reason: RejectionReason::CustomVideo(CustomVideoKind::UserConnectionsExhausted),
        }));
        assert!(!suppressed
            .matches_outcome(&PlaybackOutcome::AdmissionRejected { reason: RejectionReason::HttpStatus(503) }));
        // An empty body without the 204 classification (bare EOF) must fail too.
        assert!(!suppressed.matches_outcome(&PlaybackOutcome::UnexpectedEof { frames: 0, bytes: 0 }));
    }

    #[test]
    fn playback_endpoint_defaults_to_m3u() {
        let cfg: TuliproxConfig = serde_saphyr::from_str("base_url: 'http://example.invalid'").unwrap();
        assert_eq!(cfg.playback_endpoint, PlaybackEndpoint::M3u);
    }

    #[test]
    fn playback_endpoint_xtream_deserializes() {
        let cfg: TuliproxConfig =
            serde_saphyr::from_str("base_url: 'http://example.invalid'\nplayback_endpoint: xtream").unwrap();
        assert_eq!(cfg.playback_endpoint, PlaybackEndpoint::Xtream);
    }

    #[test]
    fn fixture_stream_defaults_enable_sharing() {
        let opts = FixtureStreamOptions::default();
        assert!(opts.share_live_hls);
        assert!(opts.share_live_mpeg_ts);
    }

    #[test]
    fn playback_endpoint_xtream_rejects_non_xtream_ts_channel() {
        let scenario: Scenario = serde_saphyr::from_str(
            r"
schema_version: 1
name: xtream-validation
tuliprox:
  base_url: 'http://example.invalid'
  execution_mode: existing_instance
  playback_endpoint: xtream
actors: [{ id: a, agent: local }]
channels:
  ch: { origin_marker: 17, protocol: hls }
steps:
  - command_id: s
    start: { actor: a, playback_id: p, session_group: s, channel: ch }
",
        )
        .unwrap();
        assert!(scenario.validate().is_err());
    }

    fn failover_scenario(extra: &str) -> Result<Scenario, TestkitError> {
        let yaml = format!(
            r"
schema_version: 1
name: failover-validation
tuliprox:
  base_url: 'http://example.invalid'
  bootstrap:
    command: 'true'
    readiness_url: 'http://example.invalid/healthcheck'
{extra}
"
        );
        serde_saphyr::from_str(&yaml).map_err(|error| TestkitError::Configuration(error.to_string()))
    }

    #[test]
    fn failover_groups_fixture_accepts_two_unique_inputs() -> Result<(), TestkitError> {
        failover_scenario("  failover_groups: { inputs: [input-a, input-b] }")?.validate()
    }

    #[test]
    fn failover_groups_fixture_accepts_runtime_overrides() -> Result<(), TestkitError> {
        let scenario = failover_scenario(
            "  failover_groups:\n    inputs: [input-a, input-b]\n    runtime:\n      stable_after_secs: 3\n      same_source_retries: 1",
        )?;
        scenario.validate()?;
        let runtime = scenario.tuliprox.failover_groups.as_ref().and_then(|f| f.runtime).expect("runtime present");
        assert_eq!(runtime.stable_after_secs, Some(3));
        assert_eq!(runtime.same_source_retries, Some(1));
        Ok(())
    }

    #[test]
    fn failover_groups_fixture_rejects_unknown_runtime_keys() {
        assert!(failover_scenario(
            "  failover_groups:\n    inputs: [input-a, input-b]\n    runtime:\n      unknown_field: 42"
        )
        .is_err());
    }

    #[test]
    fn failover_groups_fixture_rejects_bad_input_lists() -> Result<(), TestkitError> {
        for inputs in ["[input-a]", "[input-a, input-a]", "[input-a, 'bad name']", "[input-a, '']"] {
            let scenario = failover_scenario(&format!("  failover_groups: {{ inputs: {inputs} }}"))?;
            assert!(scenario.validate().is_err(), "{inputs} must be rejected");
        }
        Ok(())
    }

    #[test]
    fn failover_groups_fixture_rejects_provider_pool() -> Result<(), TestkitError> {
        let mut scenario = failover_scenario("  failover_groups: { inputs: [input-a, input-b] }")?;
        scenario.policy_contract = Some(PolicyContract {
            provider_pool: vec![ProviderPoolAccount {
                name: "account-a".to_owned(),
                max_connections: 1,
                priority: None,
            }],
            ..Default::default()
        });
        assert!(scenario.validate().is_err());
        Ok(())
    }

    fn count_assert_scenario(step_yaml: &str) -> Result<Scenario, TestkitError> {
        let yaml = format!(
            "schema_version: 1\nname: count-assert-validation\ntuliprox: {{ base_url: http://example.invalid, execution_mode: existing_instance }}\nactors: [{{ id: a, agent: local }}]\nsteps:\n  - command_id: check\n{step_yaml}"
        );
        serde_saphyr::from_str(&yaml).map_err(|error| TestkitError::Configuration(error.to_string()))
    }

    #[test]
    fn count_asserts_require_equals_or_max() -> Result<(), TestkitError> {
        for step_yaml in [
            "    assert_encoder_count: {}",
            "    assert_encoder_count: { timeout_millis: 100 }",
            "    assert_tv_remux_count: {}",
            "    assert_tv_remux_count: { timeout_millis: 100 }",
        ] {
            let scenario = count_assert_scenario(step_yaml)?;
            assert!(scenario.validate().is_err(), "{step_yaml} must be rejected");
        }
        for step_yaml in [
            "    assert_encoder_count: { equals: 0 }",
            "    assert_encoder_count: { max: 1 }",
            "    assert_encoder_count: { equals: 1, max: 5 }",
            "    assert_tv_remux_count: { equals: 1 }",
            "    assert_tv_remux_count: { max: 2 }",
        ] {
            let scenario = count_assert_scenario(step_yaml)?;
            assert!(scenario.validate().is_ok(), "{step_yaml} must validate");
        }
        Ok(())
    }

    #[test]
    fn radio_and_tv_fixture_blocks_are_mutually_exclusive() -> Result<(), TestkitError> {
        let yaml = "schema_version: 1\nname: radio-tv-validation\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: { station_name: Test Radio }\ntv: { channel_name: Test TV }\nsteps:\n  - command_id: check\n    assert_encoder_count: { equals: 0 }\n";
        let both: Scenario =
            serde_saphyr::from_str(yaml).map_err(|error| TestkitError::Configuration(error.to_string()))?;
        assert!(both.validate().is_err());
        Ok(())
    }

    #[test]
    fn extra_config_file_destinations_must_be_confined() -> Result<(), TestkitError> {
        let valid =
            failover_scenario("    extra_config_files: [{ source: ../x.yml, destination: failover.d/testkit.yml }]")?;
        valid.validate()?;
        let escaping = failover_scenario("    extra_config_files: [{ source: x.yml, destination: ../x.yml }]")?;
        assert!(escaping.validate().is_err());
        assert!(is_confined_relative_path("failover.d/testkit.yml"));
        assert!(!is_confined_relative_path("/etc/passwd"));
        assert!(!is_confined_relative_path("a/../../b"));
        assert!(!is_confined_relative_path(""));
        Ok(())
    }

    #[test]
    fn new_step_kinds_reject_combinations_with_siblings_and_other_actions() {
        for invalid in [
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n  - command_id: c\n    assert_icy: { playback_id: pb-1, stream_title_contains: 'x' }\n    assert_encoder_count: { equals: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    tv_listen: { actor: a, playback_id: pb-2 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: l\n    tv_listen: { actor: a, playback_id: pb-1 }\n  - command_id: c\n    assert_tv_segment: { playback_id: pb-1 }\n    assert_tv_ts: { playback_id: pb-1 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0 }\n    assert_tv_remux_count: { equals: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck }\n    assert_encoder_count: { equals: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    pause_millis: 10\n    assert_encoder_count: { equals: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    origin_fault: { clear: f }\n    assert_encoder_count: { equals: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0 }\n    repeat: { count: 1, steps: [{ command_id: inner, assert_encoder_count: { equals: 0 } }] }\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "combined step must be rejected: {invalid}");
        }
    }

    #[test]
    fn media_listen_rejects_detailed_expectation_variants() {
        for invalid in [
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n    expect: suppressed\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n    expect:\n      rejected_with:\n        http_status: 429\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: l\n    tv_listen: { actor: a, playback_id: pb-1 }\n    expect:\n      http_error: 429\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "detailed listen expect must be rejected: {invalid}");
        }
        // Plain streaming and rejected listens stay valid.
        let valid: Scenario = serde_saphyr::from_str(
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n    expect: rejected\n",
        )
        .unwrap();
        assert!(valid.validate().is_ok(), "{:?}", valid.validate());
    }

    #[test]
    fn listen_assertions_require_active_matching_playback_id() {
        for invalid in [
            // empty assert_icy playback_id
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    assert_icy: { playback_id: '', stream_title_contains: 'x' }\n",
            // undefined assert_icy playback_id
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    assert_icy: { playback_id: typo, stream_title_contains: 'x' }\n",
            // assert_icy after stop
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n  - command_id: s\n    stop: { playback_id: pb-1 }\n  - command_id: c\n    assert_icy: { playback_id: pb-1, stream_title_contains: 'x' }\n",
            // undefined assert_tv_segment playback_id
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: c\n    assert_tv_segment: { playback_id: typo }\n",
            // assert_tv_segment on a ts listen
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: l\n    tv_listen: { actor: a, playback_id: pb-1, format: ts }\n  - command_id: c\n    assert_tv_segment: { playback_id: pb-1 }\n",
            // undefined assert_tv_ts playback_id
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: c\n    assert_tv_ts: { playback_id: typo }\n",
            // assert_tv_ts on an hls listen
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: l\n    tv_listen: { actor: a, playback_id: pb-1, format: hls }\n  - command_id: c\n    assert_tv_ts: { playback_id: pb-1 }\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "assertion must be rejected: {invalid}");
        }

        let valid_repeat: Scenario = serde_saphyr::from_str(
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: r\n    repeat:\n      count: 2\n      steps:\n        - command_id: l\n          radio_listen: { actor: a, playback_id: pb }\n        - command_id: c\n          assert_icy: { playback_id: pb, stream_title_contains: 'x' }\n        - command_id: s\n          stop: { playback_id: pb }\n",
        )
        .unwrap();
        assert!(valid_repeat.validate().is_ok());
    }

    #[test]
    fn timeout_millis_rejects_unbounded_values() {
        for invalid in [
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0, timeout_millis: 18446744073709551615 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0, timeout_millis: 300001 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_tv_remux_count: { equals: 0, timeout_millis: 18446744073709551615 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_tv_remux_count: { equals: 0, timeout_millis: 300001 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, timeout_millis: 18446744073709551615 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, timeout_millis: 300001 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, poll_interval_millis: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, poll_interval_millis: 300001 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, poll_interval_millis: 18446744073709551615 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: isolated_fixture, bootstrap: { command: 'true', readiness_url: http://example.invalid/healthcheck, readiness_timeout_millis: 300001 } }\nactors: [{ id: a, agent: local }]\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: isolated_fixture, bootstrap: { command: 'true', readiness_url: http://example.invalid/healthcheck, readiness_timeout_millis: 0 } }\nactors: [{ id: a, agent: local }]\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "unbounded timeout_millis must be rejected: {invalid}");
        }

        for valid in [
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0, timeout_millis: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0, timeout_millis: 300000 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_tv_remux_count: { equals: 0, timeout_millis: 0 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_tv_remux_count: { equals: 0, timeout_millis: 300000 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, timeout_millis: 0, poll_interval_millis: 1 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    api_request: { actor: a, method: GET, path: /healthcheck, timeout_millis: 300000, poll_interval_millis: 300000 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: isolated_fixture, bootstrap: { command: 'true', readiness_url: http://example.invalid/healthcheck, readiness_timeout_millis: 1 } }\nactors: [{ id: a, agent: local }]\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: isolated_fixture, bootstrap: { command: 'true', readiness_url: http://example.invalid/healthcheck, readiness_timeout_millis: 300000 } }\nactors: [{ id: a, agent: local }]\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(valid).unwrap();
            assert!(scenario.validate().is_ok(), "boundary timeout_millis must be accepted: {valid}");
        }
    }

    #[test]
    fn media_listen_and_assertion_steps_reject_unsupported_checks() {
        for invalid in [
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    assert_runtime: { active_user_connections: 999 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    assert_origin: { no_evictions: true }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    assert_headers: { content-type: audio/mpeg }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    assert_manifest_contains: '#EXTM3U'\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    await_frames: 2\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: c\n    radio_listen: { actor: a, playback_id: pb-1 }\n    await: { valid_frames: 2 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: c\n    tv_listen: { actor: a, playback_id: pb-1 }\n    assert_runtime: { active_user_connections: 1 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\ntv: {}\nsteps:\n  - command_id: c\n    tv_listen: { actor: a, playback_id: pb-1, format: ts }\n    assert_manifest_contains: '#EXTM3U'\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nradio: {}\nsteps:\n  - command_id: l\n    radio_listen: { actor: a, playback_id: pb-1 }\n  - command_id: c\n    assert_icy: { playback_id: pb-1, stream_title_contains: 'x' }\n    assert_runtime: { active_user_connections: 1 }\n",
            "schema_version: 1\nname: x\ntuliprox: { base_url: http://example.invalid, execution_mode: existing_instance }\nactors: [{ id: a, agent: local }]\nsteps:\n  - command_id: c\n    assert_encoder_count: { equals: 0 }\n    expect: rejected\n",
        ] {
            let scenario: Scenario = serde_saphyr::from_str(invalid).unwrap();
            assert!(scenario.validate().is_err(), "unsupported modifier must be rejected: {invalid}");
        }
    }
}
