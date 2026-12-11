//! Discovery, approval pins, lifecycle, the circuit breaker and hot reload.
//!
//! Every directory `<plugins dir>/<id>/` with a `manifest.yml` becomes one
//! [`PluginRecord`], whatever its state: a broken manifest is `Invalid` and an
//! unapproved plugin is `PendingApproval`, and neither is compiled. A plugin
//! whose wasm hash and capabilities match its pin in
//! `<data_dir>/approvals.json` (or whose `plugins.plugins[]` entry is `enabled`
//! the first time it is seen) is compiled, linked and introspected, and its
//! exports are checked against the manifest's `hooks:`.
//!
//! The registry is a swapped [`RegistrySnapshot`]: a reload, from the config or
//! from the directory watcher, builds a whole new one and replaces the old one
//! atomically. Everything here is synchronous: loads and reloads compile
//! components on the calling thread, which must be a blocking one.

use crate::{
    api::read_settings_schema,
    manifest::{hook::HookId, package::check_package, Capabilities, FailMode, Manifest, PlaylistLoadedMode},
    runtime::{CallError, PluginLimits, PreparedPlugin, Runtime},
    settings::{review_text, schema_version, version_conflict},
    state::{PluginEnv, Shared},
};
use arc_swap::ArcSwap;
use notify::{
    event::{AccessKind, AccessMode, ModifyKind},
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use shared::{
    error::TuliproxError,
    model::{
        PluginFingerprintStats, PluginHook, PluginHookStats, PluginScope, DEFAULT_PLUGINS_BATCH_SIZE,
        DEFAULT_PLUGIN_PRIORITY, DEFAULT_PLUGIN_SETTINGS_VERSION, DEFAULT_SYSTEM_PLUGINS_DIR,
    },
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex, MutexGuard, PoisonError, Weak,
    },
    time::Duration,
};
use tuliprox_core::{
    model::{PluginEntry, PluginsConfig},
    utils::{
        tmp_path_for, CallOutcome, CircuitBreaker, CircuitBreakerPolicy, CircuitSnapshot, CircuitState, SystemClock,
    },
};
use tuliprox_plugin_api::{
    bindings::exports::tuliprox::plugin::{
        chno_hooks, dedupe_hooks, epg_enrich_hooks, epg_enrich_hooks_v1_1, epg_load_hooks, epg_match_hooks,
        epg_transform_hooks, epg_transform_hooks_v1_1, event_hooks, filter_hooks, group_merge_hooks, http_routes,
        input_provider, lifecycle, managed_channel_hooks, managed_channel_hooks_v1_1, media_provider_v1_1,
        metadata_hooks, metrics_hooks, notification_hooks, output_generator, playlist_hooks, rpc, settings_migration,
        sort_hooks, sort_key_hooks, source_hooks, source_hooks_v1_1, stream_hooks, tasks,
    },
    ABI_VERSION, EXPORT_INTERFACES,
};
use wasmtime::{component::Component, Engine};

pub(crate) const MANIFEST_FILE: &str = "manifest.yml";
pub(crate) const WASM_FILE: &str = "plugin.wasm";
/// The approval pins, inside the shared data dir.
const APPROVALS_FILE: &str = "approvals.json";
/// Consecutive counted failures that trip a plugin's circuit breaker.
const BREAKER_THRESHOLD: u32 = 5;
/// How long the plugins directory must stay quiet before it is re-scanned.
const WATCH_DEBOUNCE: Duration = Duration::from_millis(500);

/// Where a plugin is in its lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginState {
    Discovered,
    /// Manifest or wasm validation failed; see the failure reason.
    Invalid,
    /// Valid, but not approved, or its wasm hash or capabilities changed since.
    PendingApproval,
    /// Approved but not yet compiled. Never stored by the registry, which
    /// loads in the same scan; `PUT …/approve` reports it.
    #[allow(dead_code, reason = "part of the lifecycle state; written when a pending approval is stored")]
    Approved,
    /// Compiled and linked, not enabled.
    Loaded,
    Enabled,
    Disabled,
    /// The circuit breaker tripped, or the stored settings do not fit the
    /// installed settings schema; skipped until re-enabled, reloaded or (for
    /// the settings) saved.
    Failed,
}

impl PluginState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Invalid => "invalid",
            Self::PendingApproval => "pending_approval",
            Self::Approved => "approved",
            Self::Loaded => "loaded",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Failed => "failed",
        }
    }
}

/// What a plugin contributed to a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PluginFingerprint {
    pub(crate) id: Arc<str>,
    pub(crate) version: String,
    pub(crate) wasm_sha256: String,
    /// sha256 over the settings JSON **after** `${env:…}` resolution.
    pub(crate) settings_hash: String,
    pub(crate) abi: &'static str,
    /// sha256 over all of the above: what the processing report carries, so
    /// a changed setting shows without the settings hash leaving the host.
    pub(crate) digest: String,
}

impl PluginFingerprint {
    fn new(id: &Arc<str>, version: String, wasm_sha256: String, settings_json: &str) -> Self {
        let settings_hash = sha256_hex(settings_json.as_bytes());
        let digest = sha256_hex(format!("{id}\n{version}\n{wasm_sha256}\n{settings_hash}\n{ABI_VERSION}").as_bytes());
        Self { id: Arc::clone(id), version, wasm_sha256, settings_hash, abi: ABI_VERSION, digest }
    }

    /// The fingerprint at `kv_generation`: the load-time digest at 0, else a
    /// digest over it and the generation, so task-written KV shows as a
    /// plugin change in playlist watch.
    pub(crate) fn at_generation(&self, kv_generation: u64) -> Self {
        if kv_generation == 0 {
            return self.clone();
        }
        let digest = sha256_hex(format!("{}\nkv:{kv_generation}", self.digest).as_bytes());
        Self { digest, ..self.clone() }
    }

    pub(crate) fn stats(&self) -> PluginFingerprintStats {
        PluginFingerprintStats {
            id: self.id.to_string(),
            version: self.version.clone(),
            wasm_sha256: self.wasm_sha256.clone(),
            abi: self.abi.to_string(),
            fingerprint: self.digest.clone(),
        }
    }
}

/// Bound `epg.transform-programmes` export: v1-1 when present, else 1.0.
pub(crate) enum EpgTransformHooksBinding {
    V1(epg_transform_hooks::GuestIndices),
    V1_1(epg_transform_hooks_v1_1::GuestIndices),
}

/// Bound `epg.enrich-programmes` export: v1-1 when present, else 1.0.
pub(crate) enum EpgEnrichHooksBinding {
    V1(epg_enrich_hooks::GuestIndices),
    V1_1(epg_enrich_hooks_v1_1::GuestIndices),
}

/// Bound `playlist.managed-channels` export: v1-1 when present, else 1.0.
pub(crate) enum ManagedChannelHooksBinding {
    V1(managed_channel_hooks::GuestIndices),
    V1_1(managed_channel_hooks_v1_1::GuestIndices),
}

/// Bound `playlist.loaded` export: v1-1 when present, else 1.0.
pub(crate) enum SourceHooksBinding {
    V1(source_hooks::GuestIndices),
    V1_1(source_hooks_v1_1::GuestIndices),
}

/// A plugin that compiled, linked and passed the export check.
pub(crate) struct LoadedPlugin {
    pub(crate) prepared: PreparedPlugin,
    pub(crate) env: Arc<PluginEnv>,
    pub(crate) lifecycle: lifecycle::GuestIndices,
    /// `Some` when the component exports `playlist-hooks`.
    pub(crate) playlist_hooks: Option<playlist_hooks::GuestIndices>,
    /// `Some` when the component exports `source-hooks` or `source-hooks-v1-1`.
    pub(crate) source_hooks: Option<SourceHooksBinding>,
    /// The interfaces, each `Some` when the component exports it.
    pub(crate) sort_hooks: Option<sort_hooks::GuestIndices>,
    pub(crate) sort_key_hooks: Option<sort_key_hooks::GuestIndices>,
    pub(crate) chno_hooks: Option<chno_hooks::GuestIndices>,
    pub(crate) dedupe_hooks: Option<dedupe_hooks::GuestIndices>,
    pub(crate) group_merge_hooks: Option<group_merge_hooks::GuestIndices>,
    pub(crate) filter_hooks: Option<filter_hooks::GuestIndices>,
    pub(crate) epg_load_hooks: Option<epg_load_hooks::GuestIndices>,
    pub(crate) epg_transform_hooks: Option<EpgTransformHooksBinding>,
    pub(crate) epg_enrich_hooks: Option<EpgEnrichHooksBinding>,
    pub(crate) epg_match_hooks: Option<epg_match_hooks::GuestIndices>,
    pub(crate) metadata_hooks: Option<metadata_hooks::GuestIndices>,
    /// The interfaces of hooks outside the per-target pipeline,
    /// each `Some` when the component exports it.
    pub(crate) event_hooks: Option<event_hooks::GuestIndices>,
    pub(crate) metrics_hooks: Option<metrics_hooks::GuestIndices>,
    pub(crate) notification_hooks: Option<notification_hooks::GuestIndices>,
    pub(crate) input_provider: Option<input_provider::GuestIndices>,
    pub(crate) media_provider: Option<media_provider_v1_1::GuestIndices>,
    pub(crate) output_generator: Option<output_generator::GuestIndices>,
    pub(crate) stream_hooks: Option<stream_hooks::GuestIndices>,
    pub(crate) tasks: Option<tasks::GuestIndices>,
    /// `Some` when the component exports `rpc` (`ui.rpc_exports`).
    pub(crate) rpc: Option<rpc::GuestIndices>,
    pub(crate) http_routes: Option<http_routes::GuestIndices>,
    pub(crate) managed_channels: Option<ManagedChannelHooksBinding>,
    /// `Some` when the component exports `settings-migration`
    /// (`settings.migrate`); called by the migration step, never by a hook site.
    pub(crate) settings_migration: Option<settings_migration::GuestIndices>,
    /// The manifest hooks the host can run today.
    pub(crate) hooks: Vec<PluginHook>,
    /// The manifest `scope:`, compiled once here.
    pub(crate) scope: Arc<PluginScope>,
    pub(crate) fail_mode: FailMode,
    /// How `playlist.loaded` runs: inside the update or in the background.
    pub(crate) playlist_loaded: PlaylistLoadedMode,
    pub(crate) fingerprint: PluginFingerprint,
}

impl LoadedPlugin {
    /// The fingerprint now, with the current `kv_generation`.
    pub(crate) fn current_fingerprint(&self) -> PluginFingerprint {
        self.fingerprint.at_generation(self.env.kv_generation.load(Ordering::Relaxed))
    }
}

/// Per-plugin call counters. `calls` and `failures` cover completed hook
/// invocations; a [`CallError::Budget`] is a host condition and is counted
/// apart, in `budget_skips`.
#[derive(Default)]
struct Counters {
    calls: AtomicU64,
    failures: AtomicU64,
    budget_skips: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// Per-hook totals over every target since this record was loaded.
    hooks: Mutex<Vec<PluginHookStats>>,
}

/// What the management API shows of a plugin's runtime health.
#[derive(Debug, Clone)]
pub(crate) struct PluginStats {
    /// Hook invocations that ran to an outcome.
    pub(crate) calls: u64,
    /// Of those, the ones that trapped, timed out or returned `err`.
    pub(crate) failures: u64,
    /// Invocations the host could not start for lack of memory budget or an
    /// instance slot. Not the plugin's fault, so not in `failures`.
    pub(crate) budget_skips: u64,
    pub(crate) last_error: Option<String>,
    pub(crate) breaker: CircuitSnapshot,
}

/// One plugin directory, whatever its state.
pub(crate) struct PluginRecord {
    pub(crate) id: Arc<str>,
    pub(crate) dir: PathBuf,
    /// From `plugins.plugins[].priority`; lower runs first.
    pub(crate) priority: i32,
    /// `None` when the manifest did not parse.
    pub(crate) manifest: Option<Arc<Manifest>>,
    pub(crate) wasm_sha256: Option<String>,
    /// Fully qualified export interfaces the component implements.
    pub(crate) exports: Vec<String>,
    pub(crate) loaded: Option<LoadedPlugin>,
    /// RPC exports named in `x-options-rpc` annotations of `ui.input_form`.
    pub(crate) options_rpc_exports: Vec<String>,
    /// Secret property paths declared across `ui.input_form` sections.
    pub(crate) input_form_secret_paths: Vec<String>,
    /// The `version` of the package's settings schema (1 without one).
    pub(crate) settings_version: u32,
    /// Set when the stored settings were written for another schema version
    /// and fail this one: the plugin is loaded but does not run until the
    /// settings are saved.
    settings_block: Option<String>,
    state: PluginState,
    failure: Option<String>,
    breaker: CircuitBreaker,
    counters: Counters,
}

impl PluginRecord {
    pub(crate) fn new(id: &str, dir: PathBuf, priority: i32) -> Self {
        // Stays open until `reset_breaker` or a reload replaces the record: the
        // trip is followed by `force_open`, which has no cool-down.
        let policy = CircuitBreakerPolicy { failure_threshold: BREAKER_THRESHOLD, ..CircuitBreakerPolicy::default() };
        Self {
            id: Arc::from(id),
            dir,
            priority,
            manifest: None,
            wasm_sha256: None,
            exports: Vec::new(),
            loaded: None,
            options_rpc_exports: Vec::new(),
            input_form_secret_paths: Vec::new(),
            settings_version: DEFAULT_PLUGIN_SETTINGS_VERSION,
            settings_block: None,
            state: PluginState::Discovered,
            failure: None,
            breaker: CircuitBreaker::new(policy, SystemClock).expect("the plugin breaker policy is valid"),
            counters: Counters::default(),
        }
    }

    fn tripped(&self) -> bool { matches!(self.breaker.snapshot().state, CircuitState::Open | CircuitState::HalfOpen) }

    /// The effective state: [`PluginState::Failed`] once the breaker trips, or
    /// while the stored settings do not fit the installed schema.
    pub(crate) fn state(&self) -> PluginState {
        if self.state == PluginState::Enabled && (self.tripped() || self.settings_block.is_some()) {
            PluginState::Failed
        } else {
            self.state
        }
    }

    pub(crate) fn is_options_rpc(&self, method: &str) -> bool { self.options_rpc_exports.iter().any(|m| m == method) }

    pub(crate) fn input_form_secret_paths(&self) -> &[String] { &self.input_form_secret_paths }

    /// Why the plugin is `Invalid`, `PendingApproval` or `Failed`.
    pub(crate) fn failure(&self) -> Option<String> {
        if self.state() == PluginState::Failed {
            if let Some(block) = &self.settings_block {
                return Some(block.clone());
            }
            let last = lock(&self.counters.last_error).clone().unwrap_or_else(|| "unknown".to_string());
            return Some(format!(
                "circuit breaker open after {BREAKER_THRESHOLD} consecutive failures; last error: {last}"
            ));
        }
        self.failure.clone()
    }

    /// Count one hook call's outcome against the plugin's circuit breaker.
    ///
    /// [`CallError::Budget`] is a host condition (no memory budget, no free
    /// instance slot) and never counts. Any other error counts; the
    /// [`BREAKER_THRESHOLD`]th in a row trips the breaker and the plugin reads
    /// as [`PluginState::Failed`] until [`PluginRecord::reset_breaker`] or a
    /// reload.
    pub(crate) fn report(&self, outcome: Result<(), &CallError>) {
        let call_outcome = match outcome {
            Ok(()) => CallOutcome::Success,
            Err(CallError::Budget { .. }) => {
                self.counters.budget_skips.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Err(CallError::Deadline | CallError::OutOfMemory) => CallOutcome::Transient,
            Err(CallError::Trap(_) | CallError::Instantiate(_)) => CallOutcome::Permanent,
        };
        self.counters.calls.fetch_add(1, Ordering::Relaxed);
        if let Err(err) = outcome {
            self.counters.failures.fetch_add(1, Ordering::Relaxed);
            *lock(&self.counters.last_error) = Some(err.to_string());
        }
        // A rejection means the breaker is already open: a call that was in
        // flight when it tripped. Its outcome is already counted above.
        let Ok(permit) = self.breaker.acquire() else {
            return;
        };
        let _ = permit.report(call_outcome);
        let snapshot = self.breaker.snapshot();
        if snapshot.state == CircuitState::Open && !snapshot.forced_open {
            self.breaker.force_open();
            log::error!(
                "[plugin:{}] {BREAKER_THRESHOLD} consecutive failures, disabled until re-enabled or reloaded: {}",
                self.id,
                lock(&self.counters.last_error).as_deref().unwrap_or("unknown")
            );
        }
    }

    /// Close the circuit breaker again (a manual re-enable). The counters stay.
    #[allow(dead_code, reason = "called by `PUT …/enable`")]
    pub(crate) fn reset_breaker(&self) { self.breaker.reset(); }

    /// Call counters, the last error and the breaker, for the management API.
    pub(crate) fn stats(&self) -> PluginStats {
        PluginStats {
            calls: self.counters.calls.load(Ordering::Relaxed),
            failures: self.counters.failures.load(Ordering::Relaxed),
            budget_skips: self.counters.budget_skips.load(Ordering::Relaxed),
            last_error: lock(&self.counters.last_error).clone(),
            breaker: self.breaker.snapshot(),
        }
    }

    /// Add one hook run to the per-hook totals the management API shows.
    pub(crate) fn record_hook(&self, stats: &PluginHookStats) {
        let mut hooks = lock(&self.counters.hooks);
        match hooks.iter_mut().find(|entry| entry.hook == stats.hook) {
            Some(entry) => {
                entry.kept += stats.kept;
                entry.dropped += stats.dropped;
                entry.modified += stats.modified;
                entry.errors += stats.errors;
                entry.ignored_changes += stats.ignored_changes;
                entry.duration_ms += stats.duration_ms;
            }
            None => hooks.push(stats.clone()),
        }
    }

    /// The per-hook totals since load (a reload starts them over).
    pub(crate) fn hook_totals(&self) -> Vec<PluginHookStats> { lock(&self.counters.hooks).clone() }

    /// Enabled, not failed, loaded, and its manifest lists `hook`.
    pub(crate) fn runs(&self, hook: PluginHook) -> bool {
        self.state() == PluginState::Enabled && self.loaded.as_ref().is_some_and(|loaded| loaded.hooks.contains(&hook))
    }

    /// Approval identity of the loaded plugin (wasm sha256 and granted capabilities).
    pub(crate) fn approval_identity(&self) -> Option<(&str, Capabilities)> {
        let loaded = self.loaded.as_ref()?;
        let sha = self.wasm_sha256.as_deref()?;
        Some((sha, loaded.env.capabilities))
    }
}

/// An immutable view of every plugin, swapped whole on reload.
pub(crate) struct RegistrySnapshot {
    /// Sorted by (priority, id): the run order.
    pub(crate) plugins: Vec<Arc<PluginRecord>>,
    /// `plugins.batch_size` of the scan: items per hook call.
    pub(crate) batch_size: usize,
}

impl Default for RegistrySnapshot {
    fn default() -> Self { Self { plugins: Vec::new(), batch_size: DEFAULT_PLUGINS_BATCH_SIZE as usize } }
}

impl RegistrySnapshot {
    pub(crate) fn get(&self, id: &str) -> Option<&Arc<PluginRecord>> {
        self.plugins.iter().find(|plugin| &*plugin.id == id)
    }

    /// The plugins that run `hook`, in run order.
    pub(crate) fn runnable(&self, hook: PluginHook) -> impl Iterator<Item = &Arc<PluginRecord>> {
        self.plugins.iter().filter(move |plugin| plugin.runs(hook))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> { mutex.lock().unwrap_or_else(PoisonError::into_inner) }

// ---------------------------------------------------------------------------
// Approval pins
// ---------------------------------------------------------------------------

/// What the admin approved: the exact wasm and the capabilities it asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ApprovalPin {
    pub(crate) wasm_sha256: String,
    /// Capability names (`network`, `storage`, ...), sorted.
    pub(crate) capabilities: Vec<String>,
    /// MCP switch 2: the admin approved offering the `mcp: true`
    /// exports as MCP tools. Only `PUT …/approve` sets it; a trust-on-first-use
    /// pin never does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) mcp: bool,
    /// The marketplace source and release the package was installed from;
    /// `None` for an upload or a directory drop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) origin: Option<shared::model::PluginOriginDto>,
}

/// `<data_dir>/approvals.json`: `{"<plugin id>": {"wasm_sha256": "...", "capabilities": ["network"]}}`.
pub(crate) type Approvals = BTreeMap<String, ApprovalPin>;

pub(crate) fn approvals_path(data_dir: &Path) -> PathBuf { data_dir.join(APPROVALS_FILE) }

/// The pins on disk. A missing file means none; a corrupt one is logged and
/// treated as none, so nothing stays approved on the strength of a file that
/// cannot be read. The scan and every write use [`load_approvals`], which tells
/// the two apart.
pub(crate) fn read_approvals(path: &Path) -> Approvals { load_approvals(path).unwrap_or_default() }

/// The pins on disk; `Err` (logged) when the file exists but cannot be read or
/// parsed. A missing file is `Ok` with no pins.
pub(crate) fn load_approvals(path: &Path) -> Result<Approvals, String> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Approvals::new()),
        Err(err) => {
            log::error!("cannot read the plugin approvals {}: {err}", path.display());
            return Err(err.to_string());
        }
    };
    serde_json::from_str(&text).map_err(|err| {
        log::error!("ignoring the corrupt plugin approvals {}: {err}", path.display());
        err.to_string()
    })
}

/// Move an unreadable `approvals.json` aside (`approvals.json.unreadable-<unix s>`)
/// before a fresh one replaces it, so the operator can still inspect it.
fn set_aside_unreadable(path: &Path) {
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |since| since.as_secs());
    let aside = path.with_extension(format!("json.unreadable-{stamp}"));
    match fs::rename(path, &aside) {
        Ok(()) => log::warn!("moved the unreadable plugin approvals aside to {}", aside.display()),
        Err(err) => log::error!("cannot move the unreadable plugin approvals {} aside: {err}", path.display()),
    }
}

/// Write the pins atomically: a temp file next to the target, synced, then
/// renamed over it.
pub(crate) fn write_approvals(path: &Path, approvals: &Approvals) -> io::Result<()> {
    let content = serde_json::to_vec_pretty(approvals).map_err(io::Error::other)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path_for(path);
    let written = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&content)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// The capability names a manifest asks for, sorted.
pub(crate) fn capability_names(capabilities: Capabilities) -> Vec<String> {
    let mut names: Vec<String> =
        capabilities.granted().into_iter().map(|capability| capability.as_str().to_string()).collect();
    names.sort_unstable();
    names
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// The pin matches.
    Approved,
    /// No pin, but the config entry is `enabled`: pin what is on disk.
    PinNow,
    /// A bundled plugin replaced its wasm or dropped capabilities without adding any.
    Repin,
    Pending(String),
}

enum PinReason {
    TrustOnFirstUse,
    BundledRepin { version: String, previous_sha256: String },
}

struct PinUpdate {
    pin: ApprovalPin,
    reason: PinReason,
}

fn short(sha256: &str) -> &str { sha256.get(..12).unwrap_or(sha256) }

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    }
}

/// Approval of a plugin: no pin and an enabled config entry approves (trust on
/// first use); no pin otherwise waits; a pin that no longer matches waits,
/// except a bundled plugin whose capabilities are a subset of the pin, which
/// re-pins.
fn decide_approval(
    pin: Option<&ApprovalPin>,
    wasm_sha256: &str,
    capabilities: &[String],
    entry_enabled: bool,
    bundled: bool,
) -> Verdict {
    let Some(pin) = pin else {
        return if entry_enabled {
            Verdict::PinNow
        } else {
            Verdict::Pending(format!("not approved yet; it asks for capabilities: {}", list(capabilities)))
        };
    };
    let hash_changed = pin.wasm_sha256 != wasm_sha256;
    let mut approved = pin.capabilities.clone();
    approved.sort_unstable();
    let caps_changed = approved.as_slice() != capabilities;
    if !hash_changed && !caps_changed {
        return Verdict::Approved;
    }
    let caps_added = capabilities.iter().any(|name| !approved.contains(name));
    if bundled && !caps_added {
        return Verdict::Repin;
    }
    let mut changes = Vec::new();
    if hash_changed {
        changes.push(format!(
            "{WASM_FILE} changed since it was approved (approved sha256 {}..., now {}...)",
            short(&pin.wasm_sha256),
            short(wasm_sha256)
        ));
    }
    if caps_changed {
        changes.push(format!(
            "capabilities changed since it was approved (approved: {}; now: {})",
            list(&approved),
            list(capabilities)
        ));
    }
    Verdict::Pending(changes.join("; "))
}

/// Enabled, disabled or merely loaded, from the operator's config entry.
fn state_for_entry(entry: Option<&PluginEntry>) -> PluginState {
    match entry {
        Some(entry) if entry.enabled => PluginState::Enabled,
        Some(_) => PluginState::Disabled,
        None => PluginState::Loaded,
    }
}

// ---------------------------------------------------------------------------
// Exports and hooks
// ---------------------------------------------------------------------------

/// The fully qualified export name of the interface `name` (`playlist-hooks`).
pub(crate) fn interface_name(name: &str) -> String { format!("tuliprox:plugin/{name}@{ABI_VERSION}") }

/// Split a component's export names into the interfaces the host knows
/// (in [`EXPORT_INTERFACES`] order) and the others.
fn split_exports<'a>(names: impl IntoIterator<Item = &'a str>) -> (Vec<String>, Vec<String>) {
    let names: Vec<&str> = names.into_iter().collect();
    let known =
        EXPORT_INTERFACES.iter().filter(|known| names.contains(known)).map(|known| (*known).to_string()).collect();
    let unknown = names.into_iter().filter(|name| !EXPORT_INTERFACES.contains(name)).map(ToString::to_string).collect();
    (known, unknown)
}

/// Conflicting exports are refused first (see [`check_conflicting_exports`]).
/// Then `lifecycle` is mandatory, every listed hook needs its interface, and every
/// exported hook interface needs a hook that uses it. Reports every problem at once.
pub(crate) fn check_hooks(hooks: &[HookId], exports: &[String]) -> Result<(), String> {
    check_conflicting_exports(exports)?;
    let lifecycle = interface_name("lifecycle");
    let mut problems = Vec::new();
    if !exports.contains(&lifecycle) {
        problems.push(format!("the component does not export the mandatory `{lifecycle}`"));
    }
    for hook in hooks {
        let allowed: Vec<String> = hook.wit_interfaces().iter().map(|iface| interface_name(iface)).collect();
        if !allowed.iter().any(|wanted| exports.contains(wanted)) {
            let wanted = allowed.iter().map(|name| format!("`{name}`")).collect::<Vec<_>>().join(" or ");
            problems.push(format!(
                "hook `{}` is listed in {MANIFEST_FILE} but the component does not export {wanted}",
                hook.as_str()
            ));
        }
    }
    for export in exports.iter().filter(|export| **export != lifecycle) {
        if !hooks.iter().any(|hook| hook.wit_interfaces().iter().any(|iface| interface_name(iface) == *export)) {
            problems.push(format!("the component exports `{export}` but no hook in {MANIFEST_FILE} uses it"));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

const CONFLICTING_EXPORTS: [(&str, &str, &str); 5] = [
    ("input-provider", "media-provider-v1-1", "input provider"),
    ("epg-transform-hooks", "epg-transform-hooks-v1-1", "epg-transform-hooks"),
    ("epg-enrich-hooks", "epg-enrich-hooks-v1-1", "epg-enrich-hooks"),
    ("managed-channel-hooks", "managed-channel-hooks-v1-1", "managed-channel-hooks"),
    ("source-hooks", "source-hooks-v1-1", "source-hooks"),
];

/// At most one interface per versioned hook family may be exported (1.0 or v1-1, never both).
pub fn check_conflicting_exports(exports: &[String]) -> Result<(), String> {
    for (v1, v1_1, label) in CONFLICTING_EXPORTS {
        if exports.contains(&interface_name(v1)) && exports.contains(&interface_name(v1_1)) {
            return Err(format!(
                "component exports both `{v1}` and `{v1_1}`; at most one {label} interface is allowed"
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Settings and secrets
// ---------------------------------------------------------------------------

/// One step of a secret path (`servers[].key`, `extra.*`).
#[derive(Debug, PartialEq, Eq)]
enum Step<'a> {
    Key(&'a str),
    /// `*`: every value of an object (`additionalProperties`).
    Any,
    /// `[]`: every element of an array.
    Items,
}

fn parse_secret_path(path: &str) -> Vec<Step<'_>> {
    let mut steps = Vec::new();
    if path == "(root)" {
        return steps;
    }
    for segment in path.split('.') {
        let mut name = segment;
        let mut items = 0;
        while let Some(rest) = name.strip_suffix("[]") {
            name = rest;
            items += 1;
        }
        if name == "*" {
            steps.push(Step::Any);
        } else if !name.is_empty() {
            steps.push(Step::Key(name));
        }
        steps.extend(std::iter::repeat_with(|| Step::Items).take(items));
    }
    steps
}

fn collect_secrets(value: &Value, steps: &[Step<'_>], out: &mut Vec<String>) {
    let Some((step, rest)) = steps.split_first() else {
        if let Value::String(secret) = value {
            if !secret.is_empty() && !out.contains(secret) {
                out.push(secret.clone());
            }
        }
        return;
    };
    match (step, value) {
        (Step::Key(name), Value::Object(map)) => {
            if let Some(child) = map.get(*name) {
                collect_secrets(child, rest, out);
            }
        }
        (Step::Any, Value::Object(map)) => {
            for child in map.values() {
                collect_secrets(child, rest, out);
            }
        }
        (Step::Items, Value::Array(items)) => {
            for item in items {
                collect_secrets(item, rest, out);
            }
        }
        _ => {}
    }
}

/// The resolved string values found at the schema's secret `paths`.
fn secret_values(settings: &Value, paths: &[String]) -> Vec<String> {
    let mut secrets = Vec::new();
    for path in paths {
        collect_secrets(settings, &parse_secret_path(path), &mut secrets);
    }
    secrets
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().fold(String::with_capacity(64), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    })
}

// ---------------------------------------------------------------------------
// Scanning and loading
// ---------------------------------------------------------------------------

struct Candidate {
    id: String,
    dir: PathBuf,
    bundled: bool,
}

/// Every `<directory>/<id>/` holding a manifest, by id. Loose files, hidden
/// directories and directories without a manifest are skipped.
fn discover(directory: &Path, bundled: bool) -> io::Result<Vec<Candidate>> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let dir = entry.path();
        let Some(id) = entry.file_name().to_str().map(ToString::to_string) else {
            continue;
        };
        if id.starts_with('.') || !dir.is_dir() || !dir.join(MANIFEST_FILE).is_file() {
            continue;
        }
        candidates.push(Candidate { id, dir, bundled });
    }
    candidates.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(candidates)
}

/// Why a plugin stopped before it was loaded.
struct Rejection {
    state: PluginState,
    reason: String,
}

impl Rejection {
    fn invalid(reason: impl Into<String>) -> Self { Self { state: PluginState::Invalid, reason: reason.into() } }
}

/// Everything one scan reads.
struct ScanContext<'a> {
    config: &'a PluginsConfig,
    runtime: &'a Runtime,
    shared: &'a Shared,
    approvals: &'a Approvals,
    /// `false` while `approvals.json` is unreadable: trust on first use would
    /// otherwise re-approve every enabled plugin whose pin the file still holds.
    trust_entries: bool,
}

pub(crate) fn export_names(engine: &Engine, component: &Component) -> (Vec<String>, Vec<String>) {
    let ty = component.component_type();
    split_exports(ty.exports(engine).map(|(name, _)| name))
}

/// Compile, link and introspect an approved plugin and fill in `record.loaded`.
fn load(
    ctx: &ScanContext<'_>,
    record: &mut PluginRecord,
    manifest: &Manifest,
    wasm: &[u8],
    wasm_sha256: &str,
    secret_paths: &[String],
    entry: Option<&PluginEntry>,
) -> Result<(), Rejection> {
    let limits = PluginLimits::clamp(&manifest.resources, ctx.runtime.config());
    let (component, prepared) =
        ctx.runtime.prepare_cached(wasm_sha256, wasm, limits).map_err(|err| Rejection::invalid(err.message()))?;

    let (exports, unknown) = export_names(ctx.runtime.engine(), &component);
    for name in &unknown {
        log::warn!("plugin `{}` exports `{name}`, which this host does not know; ignored", record.id);
    }
    record.exports = exports;
    check_hooks(&manifest.hooks, &record.exports).map_err(Rejection::invalid)?;
    if manifest.hooks.is_empty() {
        log::warn!("plugin `{}` lists no hooks and will never be called", record.id);
    }

    let scope = PluginScope::new(&manifest.scope.groups, &manifest.scope.item_types)
        .map_err(|err| Rejection::invalid(format!("scope.groups: {err}")))?;

    let settings = ctx.config.resolved_settings(&record.id).unwrap_or_else(|| Value::Object(Map::new()));
    let settings_json = settings.to_string();
    let secrets = secret_values(&settings, secret_paths);
    let env = ctx
        .shared
        .env_for(
            &record.id,
            manifest.capabilities,
            Arc::from(manifest.pipeline_hooks()),
            Arc::from(settings_json.as_str()),
            Arc::from(secrets),
        )
        .map_err(|err| Rejection::invalid(err.message()))?;

    let fingerprint =
        PluginFingerprint::new(&record.id, manifest.version.to_string(), wasm_sha256.to_string(), &settings_json);
    record.loaded = Some(bind_loaded_plugin(prepared, &record.exports, manifest, scope, env, fingerprint)?);
    record.state = state_for_entry(entry);
    Ok(())
}

fn bind_loaded_plugin(
    prepared: PreparedPlugin,
    exports: &[String],
    manifest: &Manifest,
    scope: PluginScope,
    env: Arc<PluginEnv>,
    fingerprint: PluginFingerprint,
) -> Result<LoadedPlugin, Rejection> {
    let lifecycle = lifecycle::GuestIndices::new(prepared.pre())
        .map_err(|err| Rejection::invalid(format!("cannot bind the lifecycle exports: {err:#}")))?;
    // Binds one export interface when the component has it.
    macro_rules! bind {
        ($module:ident, $name:literal) => {
            if exports.contains(&interface_name($name)) {
                Some(
                    $module::GuestIndices::new(prepared.pre())
                        .map_err(|err| Rejection::invalid(format!("cannot bind the {} exports: {err:#}", $name)))?,
                )
            } else {
                None
            }
        };
    }
    let epg_transform_hooks = if let Some(v1_1) = bind!(epg_transform_hooks_v1_1, "epg-transform-hooks-v1-1") {
        Some(EpgTransformHooksBinding::V1_1(v1_1))
    } else {
        bind!(epg_transform_hooks, "epg-transform-hooks").map(EpgTransformHooksBinding::V1)
    };
    let epg_enrich_hooks = if let Some(v1_1) = bind!(epg_enrich_hooks_v1_1, "epg-enrich-hooks-v1-1") {
        Some(EpgEnrichHooksBinding::V1_1(v1_1))
    } else {
        bind!(epg_enrich_hooks, "epg-enrich-hooks").map(EpgEnrichHooksBinding::V1)
    };
    let managed_channels = if let Some(v1_1) = bind!(managed_channel_hooks_v1_1, "managed-channel-hooks-v1-1") {
        Some(ManagedChannelHooksBinding::V1_1(v1_1))
    } else {
        bind!(managed_channel_hooks, "managed-channel-hooks").map(ManagedChannelHooksBinding::V1)
    };
    let source_hooks = if let Some(v1_1) = bind!(source_hooks_v1_1, "source-hooks-v1-1") {
        Some(SourceHooksBinding::V1_1(v1_1))
    } else {
        bind!(source_hooks, "source-hooks").map(SourceHooksBinding::V1)
    };
    Ok(LoadedPlugin {
        playlist_hooks: bind!(playlist_hooks, "playlist-hooks"),
        source_hooks,
        sort_hooks: bind!(sort_hooks, "sort-hooks"),
        sort_key_hooks: bind!(sort_key_hooks, "sort-key-hooks"),
        chno_hooks: bind!(chno_hooks, "chno-hooks"),
        dedupe_hooks: bind!(dedupe_hooks, "dedupe-hooks"),
        group_merge_hooks: bind!(group_merge_hooks, "group-merge-hooks"),
        filter_hooks: bind!(filter_hooks, "filter-hooks"),
        epg_load_hooks: bind!(epg_load_hooks, "epg-load-hooks"),
        epg_transform_hooks,
        epg_enrich_hooks,
        epg_match_hooks: bind!(epg_match_hooks, "epg-match-hooks"),
        metadata_hooks: bind!(metadata_hooks, "metadata-hooks"),
        event_hooks: bind!(event_hooks, "event-hooks"),
        metrics_hooks: bind!(metrics_hooks, "metrics-hooks"),
        notification_hooks: bind!(notification_hooks, "notification-hooks"),
        input_provider: bind!(input_provider, "input-provider"),
        media_provider: bind!(media_provider_v1_1, "media-provider-v1-1"),
        output_generator: bind!(output_generator, "output-generator"),
        stream_hooks: bind!(stream_hooks, "stream-hooks"),
        tasks: bind!(tasks, "tasks"),
        rpc: bind!(rpc, "rpc"),
        http_routes: bind!(http_routes, "http-routes"),
        managed_channels,
        settings_migration: bind!(settings_migration, "settings-migration"),
        prepared,
        env,
        lifecycle,
        hooks: manifest.pipeline_hooks(),
        scope: Arc::new(scope),
        fail_mode: manifest.resources.fail_mode,
        playlist_loaded: manifest.resources.playlist_loaded,
        fingerprint,
    })
}

/// Parse, check, approve and load one plugin directory into `record`. Returns
/// the pin to write when the config entry approved the plugin just now or a
/// bundled plugin replaced its approved build.
fn evaluate(
    ctx: &ScanContext<'_>,
    record: &mut PluginRecord,
    entry: Option<&PluginEntry>,
    bundled: bool,
) -> Result<Option<PinUpdate>, Rejection> {
    let text = fs::read_to_string(record.dir.join(MANIFEST_FILE))
        .map_err(|err| Rejection::invalid(format!("cannot read {MANIFEST_FILE}: {err}")))?;
    let manifest = Arc::new(Manifest::parse(&text, &record.id).map_err(|err| Rejection::invalid(err.message()))?);
    record.manifest = Some(Arc::clone(&manifest));
    if let Some(problem) = host_version_problem(&manifest) {
        return Err(Rejection::invalid(problem));
    }
    // Validate the schemas, the locale files and the extension sections.
    let package_secrets =
        check_package(&record.dir, &manifest).map_err(|problems| Rejection::invalid(problems.join("; ")))?;
    record.input_form_secret_paths = package_secrets.input_forms;
    let secret_paths = package_secrets.settings;
    record.options_rpc_exports = crate::manifest::package::input_form_options_rpc_exports(&record.dir, &manifest);
    let settings_schema = read_settings_schema(&record.dir, &manifest);
    record.settings_version = settings_schema
        .as_ref()
        .and_then(|schema| schema_version(schema).ok())
        .unwrap_or(DEFAULT_PLUGIN_SETTINGS_VERSION);

    // A package without `plugin.wasm` is a UI-only plugin: nothing to compile,
    // so it may list no hook. Its pin carries an empty hash.
    let wasm = match fs::read(record.dir.join(WASM_FILE)) {
        Ok(wasm) => Some(wasm),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(Rejection::invalid(format!("cannot read {WASM_FILE}: {err}"))),
    };
    if wasm.is_none() && !manifest.hooks.is_empty() {
        return Err(Rejection::invalid(format!("hooks are listed in {MANIFEST_FILE} but {WASM_FILE} is missing")));
    }
    let wasm_sha256 = wasm.as_deref().map(sha256_hex);
    record.wasm_sha256.clone_from(&wasm_sha256);
    let pinned_hash = wasm_sha256.as_deref().unwrap_or_default();

    let capabilities = capability_names(manifest.capabilities);
    let existing_pin = ctx.approvals.get(&*record.id);
    let pin = match decide_approval(
        existing_pin,
        pinned_hash,
        &capabilities,
        ctx.trust_entries && entry.is_some_and(|entry| entry.enabled),
        bundled,
    ) {
        Verdict::Approved => None,
        Verdict::PinNow => Some(PinUpdate {
            pin: ApprovalPin { wasm_sha256: pinned_hash.to_string(), capabilities, mcp: false, origin: None },
            reason: PinReason::TrustOnFirstUse,
        }),
        Verdict::Repin => {
            let (previous_sha256, mcp, origin) = existing_pin.map_or_else(
                || (String::new(), false, None),
                |old| (old.wasm_sha256.clone(), old.mcp, old.origin.clone()),
            );
            Some(PinUpdate {
                pin: ApprovalPin { wasm_sha256: pinned_hash.to_string(), capabilities, mcp, origin },
                reason: PinReason::BundledRepin { version: manifest.version.to_string(), previous_sha256 },
            })
        }
        Verdict::Pending(reason) => return Err(Rejection { state: PluginState::PendingApproval, reason }),
    };
    match (wasm, wasm_sha256) {
        (Some(wasm), Some(wasm_sha256)) => load(ctx, record, &manifest, &wasm, &wasm_sha256, &secret_paths, entry)?,
        _ => record.state = state_for_entry(entry),
    }
    // Settings written for another schema version keep running only while they
    // still fit this one.
    record.settings_block = entry.and_then(|entry| {
        version_conflict(settings_schema.as_ref(), record.settings_version, entry.settings_version, &entry.settings)
    });
    Ok(pin)
}

/// Why this host is too old for the manifest's `min_tuliprox_version`, if it is.
pub(crate) fn host_version_problem(manifest: &Manifest) -> Option<String> {
    let host = semver::Version::parse(env!("CARGO_PKG_VERSION")).ok()?;
    let minimum = manifest.min_tuliprox_version.as_ref()?;
    manifest.requires_newer_host(&host).then(|| format!("it needs tuliprox {minimum} or newer, this is {host}"))
}

fn build_record(ctx: &ScanContext<'_>, candidate: &Candidate) -> (PluginRecord, Option<PinUpdate>) {
    let entry = ctx.config.entry(&candidate.id);
    let priority = entry.map_or(DEFAULT_PLUGIN_PRIORITY, |entry| entry.priority);
    let mut record = PluginRecord::new(&candidate.id, candidate.dir.clone(), priority);
    match evaluate(ctx, &mut record, entry, candidate.bundled) {
        Ok(pin) => {
            log::info!("plugin `{}` is {}", record.id, record.state.as_str());
            (record, pin)
        }
        Err(Rejection { state, reason }) => {
            log::warn!("plugin `{}` is {}: {reason}", record.id, state.as_str());
            record.state = state;
            record.failure = Some(reason);
            (record, None)
        }
    }
}

struct Scan {
    /// Sorted by (priority, id).
    plugins: Vec<Arc<PluginRecord>>,
    /// The wasm hashes of the plugins that loaded.
    kept: HashSet<String>,
}

/// Scan `config.directories`. `None` when a directory exists but cannot be
/// read, so a reload keeps what it had instead of dropping every plugin.
fn scan(config: &PluginsConfig, runtime: &Runtime, shared: &Shared, bundled_dir: Option<&Path>) -> Option<Scan> {
    if !config.enabled {
        return Some(Scan { plugins: Vec::new(), kept: HashSet::new() });
    }
    let search_dirs = config.search_directories();
    // The bundled directory counts only while it is not the mutable directory installs and uploads go
    // to: a plugin found there changed like any other installed plugin and needs approval again.
    let bundled_dir = bundled_dir.filter(|bundled| *bundled != Path::new(&config.directory));
    let mut candidates_map = std::collections::BTreeMap::new();
    for dir_str in search_dirs {
        let directory = Path::new(dir_str);
        let is_bundled = bundled_dir.is_some_and(|bundled| directory == bundled);
        match discover(directory, is_bundled) {
            Ok(found) => {
                for candidate in found {
                    candidates_map.insert(candidate.id.clone(), candidate);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                log::warn!("plugin directory {} does not exist", directory.display());
            }
            Err(err) => {
                log::error!("cannot read the plugins directory {}: {err}", directory.display());
                return None;
            }
        }
    }
    let candidates: Vec<Candidate> = candidates_map.into_values().collect();

    let approvals_file = approvals_path(&shared.data_dir);
    let loaded = load_approvals(&approvals_file);
    let trust_entries = loaded.is_ok();
    if !trust_entries {
        log::error!(
            "{} is unreadable: no plugin is approved by its config entry until the plugins are approved again \
             through the Plugin Manager",
            approvals_file.display()
        );
    }
    let mut approvals = loaded.unwrap_or_default();
    let mut records = Vec::with_capacity(candidates.len());
    let mut new_pins = Vec::new();
    {
        let ctx = ScanContext { config, runtime, shared, approvals: &approvals, trust_entries };
        for candidate in &candidates {
            let (record, pin) = build_record(&ctx, candidate);
            if let Some(pin) = pin {
                new_pins.push((record.id.to_string(), pin));
            }
            records.push(record);
        }
    }
    if !new_pins.is_empty() {
        for (id, PinUpdate { pin, reason }) in new_pins {
            match reason {
                PinReason::TrustOnFirstUse => {
                    // A config entry is an approval: say what it granted, so
                    // the log shows it the way the install dialog would have.
                    log::warn!(
                        "plugin `{id}` approved by its config entry (trust on first use), capabilities: {}; \
                         approve through the Plugin Manager to review them first",
                        list(&pin.capabilities)
                    );
                }
                PinReason::BundledRepin { version, previous_sha256 } => {
                    log::info!(
                        "plugin `{id}` {version} from the bundled plugins replaced its approved build \
                         (sha256 {}... -> {}...)",
                        short(&previous_sha256),
                        short(&pin.wasm_sha256)
                    );
                }
            }
            approvals.insert(id, pin);
        }
        if let Err(err) = write_approvals(&approvals_file, &approvals) {
            log::error!("cannot write the plugin approvals {}: {err}", approvals_file.display());
        }
    }

    for entry in config.plugins.iter().filter(|entry| !candidates.iter().any(|candidate| candidate.id == entry.id)) {
        log::warn!("plugins.plugins[] lists `{}`, but configured plugin directories have no such plugin", entry.id);
    }

    let kept = records
        .iter()
        .filter(|record| record.loaded.is_some())
        .filter_map(|record| record.wasm_sha256.clone())
        .collect();
    records.sort_by(|a, b| (a.priority, &a.id).cmp(&(b.priority, &b.id)));
    Some(Scan { plugins: records.into_iter().map(Arc::new).collect(), kept })
}

// ---------------------------------------------------------------------------
// The registry
// ---------------------------------------------------------------------------

/// A running directory watcher and what it watches.
struct Watch {
    watcher: RecommendedWatcher,
    dirs: Vec<PathBuf>,
}

pub(crate) struct Registry {
    snapshot: ArcSwap<RegistrySnapshot>,
    runtime: Arc<Runtime>,
    shared: Arc<Shared>,
    /// The image's bundled plugins directory, if configured.
    bundled_dir: Option<PathBuf>,
    /// The config of the last scan. Held for the whole of a scan, so scans
    /// (a reload and the watcher's) never overlap.
    config: Mutex<PluginsConfig>,
    /// Dropped with the registry, which ends the watcher thread.
    watch: Mutex<Option<Watch>>,
    /// Bumped after every snapshot swap, so the event bridge, the plugin
    /// notification channels and the providers can rebuild what they derived
    /// from the plugin set ([`Registry::changes`]).
    generation: tokio::sync::watch::Sender<u64>,
    /// The last failed settings migration per plugin id. Outlives a rescan, so
    /// the review stays and the same migration is not retried on every reload.
    migration_failures: Mutex<HashMap<String, MigrationFailure>>,
}

/// Why the settings migration of a plugin failed, and what it was for. It only
/// counts while the plugin, its package and its stored settings version still
/// are what the attempt saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MigrationFailure {
    pub(crate) from: u32,
    pub(crate) to: u32,
    pub(crate) wasm_sha256: Option<String>,
    pub(crate) reason: String,
}

/// Whether a filesystem event can change what a scan sees. Reads (`Access`
/// opens) and metadata changes cannot, and scanning reads every file.
fn is_change(kind: EventKind) -> bool {
    match kind {
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Any | EventKind::Other => true,
        EventKind::Modify(modify) => !matches!(modify, ModifyKind::Metadata(_)),
        EventKind::Access(access) => matches!(access, AccessKind::Close(AccessMode::Write)),
    }
}

/// Re-scan once the directory has been quiet for [`WATCH_DEBOUNCE`], until
/// the registry (and with it the event sender) is gone.
fn watch_loop(events: &mpsc::Receiver<()>, registry: &Weak<Registry>) {
    while events.recv().is_ok() {
        loop {
            match events.recv_timeout(WATCH_DEBOUNCE) {
                Ok(()) => {}
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
        let Some(registry) = registry.upgrade() else {
            return;
        };
        log::info!("the plugins directory changed, re-scanning");
        registry.reload_remembered();
    }
}

impl Registry {
    /// Scan `config.directory` and load what is approved. Synchronous and
    /// CPU-bound (compiles components): call it from `spawn_blocking`.
    pub(crate) fn load(config: &PluginsConfig, runtime: &Arc<Runtime>, shared: &Arc<Shared>) -> Self {
        Self::load_with_bundled_dir(config, runtime, shared, Some(PathBuf::from(DEFAULT_SYSTEM_PLUGINS_DIR)))
    }

    fn load_with_bundled_dir(
        config: &PluginsConfig,
        runtime: &Arc<Runtime>,
        shared: &Arc<Shared>,
        bundled_dir: Option<PathBuf>,
    ) -> Self {
        let registry = Self {
            snapshot: ArcSwap::from_pointee(RegistrySnapshot::default()),
            runtime: Arc::clone(runtime),
            shared: Arc::clone(shared),
            bundled_dir,
            config: Mutex::new(config.clone()),
            watch: Mutex::new(None),
            generation: tokio::sync::watch::Sender::new(0),
            migration_failures: Mutex::new(HashMap::new()),
        };
        registry.rescan(config);
        registry
    }

    pub(crate) fn snapshot(&self) -> Arc<RegistrySnapshot> { self.snapshot.load_full() }

    /// A receiver that sees a new value after every reload, whatever changed.
    pub(crate) fn changes(&self) -> tokio::sync::watch::Receiver<u64> { self.generation.subscribe() }

    /// The plugins directory of the last scan.
    pub(crate) fn directory(&self) -> PathBuf { PathBuf::from(&lock(&self.config).directory) }

    /// Change the approval pins on disk. Holds the scan lock, so a scan (a
    /// reload or the watcher's) never reads the file halfway, and never writes
    /// back a copy that predates this change. Synchronous: call it from a
    /// blocking thread, since a scan in progress holds the lock for as long as
    /// it compiles.
    pub(crate) fn update_approvals(&self, change: impl FnOnce(&mut Approvals)) -> io::Result<()> {
        let _scan_lock = lock(&self.config);
        let path = approvals_path(&self.shared.data_dir);
        let mut approvals = load_approvals(&path).unwrap_or_else(|_| {
            // An explicit approval starts a fresh file; keep the unreadable one.
            set_aside_unreadable(&path);
            Approvals::new()
        });
        change(&mut approvals);
        write_approvals(&path, &approvals)
    }

    /// Write `pin` for `id` and return the pin it
    /// replaced, so a failed activation can put it back.
    pub(crate) fn swap_pin(&self, id: &str, pin: ApprovalPin) -> io::Result<Option<ApprovalPin>> {
        let mut previous = None;
        self.update_approvals(|approvals| previous = approvals.insert(id.to_string(), pin))?;
        Ok(previous)
    }

    /// Undo [`Registry::swap_pin`]; `None` removes the pin.
    pub(crate) fn restore_pin(&self, id: &str, previous: Option<ApprovalPin>) -> io::Result<()> {
        self.update_approvals(|approvals| match previous {
            Some(pin) => {
                approvals.insert(id.to_string(), pin);
            }
            None => {
                approvals.remove(id);
            }
        })
    }

    /// Remember that migrating `id`'s settings failed.
    pub(crate) fn note_migration_failure(&self, id: &str, failure: MigrationFailure) {
        lock(&self.migration_failures).insert(id.to_string(), failure);
    }

    /// Why the last migration of `record`'s settings from `stored` failed, if
    /// it did for this package and this version pair.
    pub(crate) fn migration_failure(&self, record: &PluginRecord, stored: u32) -> Option<String> {
        let failures = lock(&self.migration_failures);
        failures
            .get(&*record.id)
            .filter(|failure| {
                failure.from == stored
                    && failure.to == record.settings_version
                    && failure.wasm_sha256 == record.wasm_sha256
            })
            .map(|failure| failure.reason.clone())
    }

    /// The `settings_review` of `record` under `config`: `None` when its stored
    /// settings are at the package's schema version or a migration is still to
    /// run.
    pub(crate) fn settings_review(&self, record: &PluginRecord, config: Option<&PluginsConfig>) -> Option<String> {
        let stored = config?.entry(&record.id)?.settings_version;
        let can_migrate = record.loaded.as_ref().map(|loaded| loaded.settings_migration.is_some());
        review_text(stored, record.settings_version, can_migrate, self.migration_failure(record, stored).as_deref())
    }

    /// Re-scan with `config` and swap the snapshot. Unchanged plugins keep
    /// their compiled component. Synchronous, like [`Registry::load`].
    pub(crate) fn reload(&self, config: &PluginsConfig) {
        let mut remembered = lock(&self.config);
        remembered.clone_from(config);
        self.rescan(&remembered);
        // Also when the directory did not change: a watch that failed earlier is retried here.
        self.rewatch(&remembered);
    }

    /// Re-scan with the config of the last scan (the watcher's trigger).
    fn reload_remembered(&self) {
        let config = lock(&self.config);
        self.rescan(&config);
    }

    fn rescan(&self, config: &PluginsConfig) {
        let Some(scan) = scan(config, &self.runtime, &self.shared, self.bundled_dir.as_deref()) else {
            return;
        };
        self.runtime.retain_cached(&scan.kept);
        let enabled = scan.plugins.iter().filter(|plugin| plugin.state() == PluginState::Enabled).count();
        log::info!("plugins: {} found, {enabled} enabled", scan.plugins.len());
        let batch_size = usize::try_from(config.batch_size).unwrap_or(usize::MAX).max(1);
        self.snapshot.store(Arc::new(RegistrySnapshot { plugins: scan.plugins, batch_size }));
        self.generation.send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    /// Follow `directories` if the watcher is running. Unwatches previous directories and watches
    /// all existing directories in `directories`.
    fn rewatch(&self, config: &PluginsConfig) {
        let mut guard = lock(&self.watch);
        let Some(active) = guard.as_mut() else {
            return;
        };
        let target_dirs: Vec<PathBuf> = config.search_directories().into_iter().map(PathBuf::from).collect();
        if active.dirs == target_dirs {
            return;
        }
        for dir in &active.dirs {
            let _ = active.watcher.unwatch(dir);
        }
        active.dirs.clear();
        for target in target_dirs {
            if target.is_dir() {
                match active.watcher.watch(&target, RecursiveMode::Recursive) {
                    Ok(()) => active.dirs.push(target),
                    Err(err) => {
                        log::warn!("failed to watch plugin directory {}: {err}", target.display());
                    }
                }
            }
        }
    }

    /// Re-scan whenever the plugins directory changes, until the registry is
    /// dropped.
    ///
    /// The watcher lives inside the registry and owns the sending end of a
    /// channel; a dedicated thread debounces it and holds the registry only
    /// weakly, so dropping the registry drops the watcher, which ends the
    /// thread.
    pub(crate) fn watch(self: &Arc<Self>) -> Result<(), TuliproxError> {
        let existing_dirs: Vec<PathBuf> =
            lock(&self.config).search_directories().into_iter().map(PathBuf::from).filter(|dir| dir.is_dir()).collect();
        if existing_dirs.is_empty() {
            return Err(TuliproxError::Plugin("none of the configured plugin directories exist".to_string()));
        }
        let (sender, events) = mpsc::channel::<()>();
        let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| match event {
            Ok(event) => {
                if is_change(event.kind) {
                    let _ = sender.send(());
                }
            }
            Err(err) => log::warn!("plugins directory watcher: {err}"),
        })
        .map_err(|err| TuliproxError::Plugin(format!("cannot create the plugins directory watcher: {err}")))?;

        let mut active_dirs = Vec::new();
        for dir in &existing_dirs {
            watcher
                .watch(dir, RecursiveMode::Recursive)
                .map_err(|err| TuliproxError::Plugin(format!("cannot watch {}: {err}", dir.display())))?;
            log::info!("watching {} for plugin changes", dir.display());
            active_dirs.push(dir.clone());
        }

        let registry = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("plugin-watch".to_string())
            .spawn(move || watch_loop(&events, &registry))
            .map_err(|err| TuliproxError::Plugin(format!("cannot start the plugins watcher thread: {err}")))?;
        // Replacing an earlier watcher drops its sender, which ends its thread.
        *lock(&self.watch) = Some(Watch { watcher, dirs: active_dirs });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{runtime::RuntimeConfig, state::PluginServices};
    use serde_json::json;
    use shared::model::PluginEntryDto;

    const MANIFEST: &str = "name: Demo\nversion: 0.1.0\napi_version: 1\nhooks: [playlist.after-filter]\n";

    fn manifest(id: &str, extra: &str) -> String { format!("id: {id}\n{MANIFEST}{extra}") }

    /// A plugin directory whose wasm is not a component: enough to reach every
    /// state before compilation.
    fn plugin_dir(root: &Path, id: &str, manifest_text: &str, wasm: Option<&[u8]>) {
        let dir = root.join(id);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(MANIFEST_FILE), manifest_text).unwrap();
        if let Some(wasm) = wasm {
            fs::write(dir.join(WASM_FILE), wasm).unwrap();
        }
    }

    fn config(directory: &Path) -> PluginsConfig {
        let dir = directory.to_string_lossy().to_string();
        PluginsConfig { enabled: true, directory: dir.clone(), directories: vec![dir], ..PluginsConfig::default() }
    }

    fn entry(id: &str, enabled: bool, priority: i32) -> PluginEntry {
        let mut entry = PluginEntry::from(&PluginEntryDto::new(id));
        entry.enabled = enabled;
        entry.priority = priority;
        entry
    }

    struct Fixture {
        plugins: tempfile::TempDir,
        data: tempfile::TempDir,
        runtime: Arc<Runtime>,
        shared: Arc<Shared>,
    }

    impl Fixture {
        fn new() -> Self {
            let plugins = tempfile::tempdir().unwrap();
            let data = tempfile::tempdir().unwrap();
            let runtime = Arc::new(Runtime::new(RuntimeConfig::from_config(&PluginsConfig::default())).unwrap());
            let shared = Arc::new(Shared::new(PluginServices::new(reqwest::Client::new(), data.path().to_path_buf())));
            Self { plugins, data, runtime, shared }
        }

        fn registry(&self, config: &PluginsConfig) -> Registry { Registry::load(config, &self.runtime, &self.shared) }

        fn registry_with_bundled_dir(&self, config: &PluginsConfig, bundled_dir: &Path) -> Registry {
            Registry::load_with_bundled_dir(config, &self.runtime, &self.shared, Some(bundled_dir.to_path_buf()))
        }

        fn approvals_file(&self) -> PathBuf { approvals_path(self.data.path()) }
    }

    fn record_of(registry: &Registry, id: &str) -> Arc<PluginRecord> {
        Arc::clone(registry.snapshot().get(id).unwrap_or_else(|| panic!("no record for {id}")))
    }

    // --- discovery ---------------------------------------------------------

    #[test]
    fn discover_requires_a_manifest_skips_the_rest_and_sorts_by_id() {
        let dir = tempfile::tempdir().unwrap();
        for id in ["b", "a"] {
            plugin_dir(dir.path(), id, "", Some(b""));
        }
        // no manifest, hidden, loose file: not candidates
        fs::create_dir(dir.path().join("c")).unwrap();
        plugin_dir(dir.path(), ".hidden", "", Some(b""));
        fs::write(dir.path().join("loose-file"), "").unwrap();
        // a manifest without a wasm file is still discovered (and then invalid)
        plugin_dir(dir.path(), "only-manifest", "", None);
        let ids: Vec<_> = discover(dir.path(), false).unwrap().into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["a", "b", "only-manifest"]);
    }

    #[test]
    fn a_missing_directory_gives_an_empty_snapshot_and_no_watcher() {
        let fixture = Fixture::new();
        let missing = fixture.plugins.path().join("absent");
        let registry = Arc::new(fixture.registry(&config(&missing)));
        assert!(registry.snapshot().plugins.is_empty());
        assert!(registry.watch().is_err());
    }

    #[test]
    fn multi_directory_scanning_and_later_override_precedence() {
        let fixture = Fixture::new();
        let system_dir = tempfile::tempdir().unwrap();
        let user_dir = tempfile::tempdir().unwrap();

        // System directory has plugin-a (v0.1.0) and plugin-b (v0.1.0)
        plugin_dir(
            system_dir.path(),
            "plugin-a",
            "id: plugin-a\nname: A\nversion: 0.1.0\napi_version: 1\nhooks: [playlist.after-filter]\n",
            Some(b"sys"),
        );
        plugin_dir(
            system_dir.path(),
            "plugin-b",
            "id: plugin-b\nname: B\nversion: 0.1.0\napi_version: 1\nhooks: [playlist.after-filter]\n",
            Some(b"sys"),
        );

        // User directory overrides plugin-a (v0.2.0) and adds plugin-c (v0.1.0)
        plugin_dir(
            user_dir.path(),
            "plugin-a",
            "id: plugin-a\nname: A Override\nversion: 0.2.0\napi_version: 1\nhooks: [playlist.after-filter]\n",
            Some(b"usr"),
        );
        plugin_dir(
            user_dir.path(),
            "plugin-c",
            "id: plugin-c\nname: C\nversion: 0.1.0\napi_version: 1\nhooks: [playlist.after-filter]\n",
            Some(b"usr"),
        );

        let cfg = PluginsConfig {
            enabled: true,
            directory: user_dir.path().to_string_lossy().to_string(),
            directories: vec![
                system_dir.path().to_string_lossy().to_string(),
                user_dir.path().to_string_lossy().to_string(),
            ],
            ..PluginsConfig::default()
        };

        let registry = fixture.registry(&cfg);
        let snapshot = registry.snapshot();
        assert_eq!(snapshot.plugins.len(), 3);

        let rec_a = record_of(&registry, "plugin-a");
        let manifest_a = rec_a.manifest.as_ref().unwrap();
        assert_eq!(manifest_a.version.to_string(), "0.2.0");
        assert_eq!(manifest_a.name, "A Override");
        assert_eq!(rec_a.dir, user_dir.path().join("plugin-a"));

        let rec_b = record_of(&registry, "plugin-b");
        let manifest_b = rec_b.manifest.as_ref().unwrap();
        assert_eq!(manifest_b.version.to_string(), "0.1.0");
        assert_eq!(rec_b.dir, system_dir.path().join("plugin-b"));

        let rec_c = record_of(&registry, "plugin-c");
        let manifest_c = rec_c.manifest.as_ref().unwrap();
        assert_eq!(manifest_c.version.to_string(), "0.1.0");
        assert_eq!(rec_c.dir, user_dir.path().join("plugin-c"));
    }

    #[test]
    fn disabled_plugins_config_yields_no_plugins() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"x"));
        let mut disabled = config(fixture.plugins.path());
        disabled.enabled = false;
        assert!(fixture.registry(&disabled).snapshot().plugins.is_empty());
    }

    #[test]
    fn a_bad_manifest_is_invalid_with_the_reason() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "broken", "id: broken\nname: [", Some(b"x"));
        // the id must equal the directory name
        plugin_dir(fixture.plugins.path(), "renamed", &manifest("other", ""), Some(b"x"));
        let registry = fixture.registry(&config(fixture.plugins.path()));
        for id in ["broken", "renamed"] {
            let record = record_of(&registry, id);
            assert_eq!(record.state(), PluginState::Invalid, "{id}");
            assert!(record.manifest.is_none());
            assert!(record.failure().is_some_and(|reason| reason.contains("manifest.yml")), "{id}");
        }
    }

    #[test]
    fn a_missing_wasm_is_invalid() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), None);
        let record = record_of(&fixture.registry(&config(fixture.plugins.path())), "demo");
        assert_eq!(record.state(), PluginState::Invalid);
        assert!(record.manifest.is_some());
        assert!(record.wasm_sha256.is_none());
        assert!(record.failure().unwrap().contains(WASM_FILE));
    }

    #[test]
    fn a_secret_with_a_default_in_the_schema_is_invalid() {
        let fixture = Fixture::new();
        let extra = "ui:\n  config_section:\n    schema: config-schema.json\n";
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", extra), Some(b"x"));
        fs::write(
            fixture.plugins.path().join("demo/config-schema.json"),
            r#"{"type":"object","properties":{"token":{"type":"string","writeOnly":true,"default":"abc"}}}"#,
        )
        .unwrap();
        let record = record_of(&fixture.registry(&config(fixture.plugins.path())), "demo");
        assert_eq!(record.state(), PluginState::Invalid);
        assert!(record.failure().unwrap().contains("token"));
    }

    #[test]
    fn plugins_run_in_priority_then_id_order() {
        let fixture = Fixture::new();
        for id in ["delta", "alpha", "bravo", "charlie"] {
            plugin_dir(fixture.plugins.path(), id, &manifest(id, ""), Some(b"x"));
        }
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("delta", true, 1), entry("charlie", false, 100)];
        let registry = fixture.registry(&config);
        let ids: Vec<_> = registry.snapshot().plugins.iter().map(|plugin| plugin.id.to_string()).collect();
        // delta has priority 1; the rest default to 100 and sort by id
        assert_eq!(ids, ["delta", "alpha", "bravo", "charlie"]);
    }

    // --- approval ----------------------------------------------------------

    fn pin(wasm: &[u8], capabilities: &[&str]) -> ApprovalPin {
        ApprovalPin {
            wasm_sha256: sha256_hex(wasm),
            capabilities: capabilities.iter().map(ToString::to_string).collect(),
            mcp: false,
            origin: None,
        }
    }

    #[test]
    fn decide_approval_follows_the_freeze() {
        let caps = vec!["network".to_string(), "storage".to_string()];
        // no pin: an enabled entry approves, anything else waits
        assert_eq!(decide_approval(None, "abc", &caps, true, false), Verdict::PinNow);
        assert!(
            matches!(decide_approval(None, "abc", &caps, false, false), Verdict::Pending(reason) if reason.contains("network"))
        );
        // a matching pin approves, whatever the entry says and however the pin is ordered
        let matching = ApprovalPin {
            wasm_sha256: "abc".into(),
            capabilities: vec!["storage".into(), "network".into()],
            mcp: false,
            origin: None,
        };
        assert_eq!(decide_approval(Some(&matching), "abc", &caps, false, false), Verdict::Approved);
        assert_eq!(decide_approval(Some(&matching), "abc", &caps, true, false), Verdict::Approved);
        // a changed hash or capability set always waits, even for an enabled entry
        assert!(
            matches!(decide_approval(Some(&matching), "def", &caps, true, false), Verdict::Pending(r) if r.contains("changed"))
        );
        let fewer = vec!["network".to_string()];
        assert!(
            matches!(decide_approval(Some(&matching), "abc", &fewer, true, false), Verdict::Pending(r) if r.contains("capabilities"))
        );
        let both = decide_approval(Some(&matching), "def", &fewer, true, false);
        assert!(matches!(both, Verdict::Pending(r) if r.contains("plugin.wasm") && r.contains("capabilities")));
    }

    #[test]
    fn decide_approval_bundled_matrix() {
        let caps = vec!["network".to_string(), "storage".to_string()];
        let fewer = vec!["network".to_string()];
        let added = vec!["epg_write".to_string(), "network".to_string(), "storage".to_string()];
        let old_hash = "111111111111aaaa";
        let new_hash = "222222222222bbbb";
        let pinned = ApprovalPin {
            wasm_sha256: old_hash.into(),
            capabilities: vec!["storage".into(), "network".into()],
            mcp: true,
            origin: None,
        };

        // bundled + hash equal + same caps -> Approved (no write)
        assert_eq!(decide_approval(Some(&pinned), old_hash, &caps, false, true), Verdict::Approved);
        // bundled + hash changed + same caps -> Repin
        assert_eq!(decide_approval(Some(&pinned), new_hash, &caps, false, true), Verdict::Repin);
        // bundled + hash changed + fewer caps -> Repin
        assert_eq!(decide_approval(Some(&pinned), new_hash, &fewer, false, true), Verdict::Repin);
        // bundled + hash changed + empty caps -> Repin
        assert_eq!(decide_approval(Some(&pinned), new_hash, &[], false, true), Verdict::Repin);
        // bundled + hash changed + added cap -> Pending with both hash and capability changes listed
        assert_eq!(
            decide_approval(Some(&pinned), new_hash, &added, true, true),
            Verdict::Pending(
                "plugin.wasm changed since it was approved (approved sha256 111111111111..., now 222222222222...); \
                 capabilities changed since it was approved (approved: network, storage; now: epg_write, network, storage)"
                    .to_string()
            )
        );
        // bundled + hash same + fewer caps -> Repin
        assert_eq!(decide_approval(Some(&pinned), old_hash, &fewer, false, true), Verdict::Repin);
        // bundled + UI-only (empty hash) + fewer caps -> Repin
        let ui_only = ApprovalPin { wasm_sha256: String::new(), capabilities: caps.clone(), mcp: false, origin: None };
        assert_eq!(decide_approval(Some(&ui_only), "", &fewer, false, true), Verdict::Repin);
        // not bundled + hash changed + same caps -> Pending
        assert_eq!(
            decide_approval(Some(&pinned), new_hash, &caps, true, false),
            Verdict::Pending(
                "plugin.wasm changed since it was approved (approved sha256 111111111111..., now 222222222222...)"
                    .to_string()
            )
        );
        // bundled + no pin + entry enabled -> PinNow
        assert_eq!(decide_approval(None, new_hash, &caps, true, true), Verdict::PinNow);
        // bundled + no pin + not enabled -> Pending
        assert_eq!(
            decide_approval(None, new_hash, &caps, false, true),
            Verdict::Pending("not approved yet; it asks for capabilities: network, storage".to_string())
        );
    }

    /// Minimal valid WebAssembly component exporting `tuliprox:plugin/lifecycle@1.0.0`
    /// (`init: func(settings: string) -> result<_, string>`), so `load` compiles
    /// and binds it without needing a prebuilt fixture. A re-pin is written only
    /// when the plugin then loads, like a trust-on-first-use pin.
    fn minimal_lifecycle_component() -> Vec<u8> {
        fn section(id: u8, body: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(2 + body.len());
            out.push(id);
            let mut len = body.len();
            loop {
                let mut byte = u8::try_from(len & 0x7f).unwrap();
                len >>= 7;
                if len != 0 {
                    byte |= 0x80;
                }
                out.push(byte);
                if len == 0 {
                    break;
                }
            }
            out.extend_from_slice(body);
            out
        }

        let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        // type section: (i32, i32) -> i32 and (i32, i32, i32, i32) -> i32
        core.extend(section(
            0x01,
            &[0x02, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f, 0x60, 0x04, 0x7f, 0x7f, 0x7f, 0x7f, 0x01, 0x7f],
        ));
        core.extend(section(0x03, &[0x02, 0x00, 0x01]));
        core.extend(section(0x05, &[0x01, 0x00, 0x01]));
        let mut exports = vec![0x03];
        for (name, kind, idx) in [("memory", 0x02u8, 0x00u8), ("init", 0x00, 0x00), ("cabi_realloc", 0x00, 0x01)] {
            exports.push(u8::try_from(name.len()).unwrap());
            exports.extend_from_slice(name.as_bytes());
            exports.push(kind);
            exports.push(idx);
        }
        core.extend(section(0x07, &exports));
        core.extend(section(0x0a, &[0x02, 0x04, 0x00, 0x41, 0x00, 0x0b, 0x04, 0x00, 0x41, 0x00, 0x0b]));

        let mut comp = vec![0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
        comp.extend(section(0x01, &core));
        // instantiate core module 0
        comp.extend(section(0x02, &[0x01, 0x00, 0x00, 0x00]));
        // alias core exports: memory 0, cabi_realloc (func 0), init (func 1)
        let mut aliases = vec![0x03];
        for (sort, name) in [(0x02u8, "memory"), (0x00, "cabi_realloc"), (0x00, "init")] {
            aliases.extend_from_slice(&[0x00, sort, 0x01, 0x00, u8::try_from(name.len()).unwrap()]);
            aliases.extend_from_slice(name.as_bytes());
        }
        comp.extend(section(0x06, &aliases));
        // type 0: result<_, string>; type 1: func(settings: string) -> type 0
        let mut types = vec![0x02, 0x6a, 0x00, 0x01, 0x73, 0x40, 0x01, 0x08];
        types.extend_from_slice(b"settings");
        types.extend_from_slice(&[0x73, 0x00, 0x00]);
        comp.extend(section(0x07, &types));
        // canon lift core func 1 (utf8, memory 0, realloc 0) as type 1
        comp.extend(section(0x08, &[0x01, 0x00, 0x00, 0x01, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00, 0x01]));
        // component instance 0 exporting func 0 as "init"
        let mut inst = vec![0x01, 0x01, 0x01, 0x00, 0x04];
        inst.extend_from_slice(b"init");
        inst.extend_from_slice(&[0x01, 0x00]);
        comp.extend(section(0x05, &inst));
        // component export "tuliprox:plugin/lifecycle@1.0.0" -> instance 0
        let iface = interface_name("lifecycle");
        let mut comp_export = vec![0x01, 0x00, u8::try_from(iface.len()).unwrap()];
        comp_export.extend_from_slice(iface.as_bytes());
        comp_export.extend_from_slice(&[0x05, 0x00, 0x00]);
        comp.extend(section(0x0b, &comp_export));
        comp
    }

    #[test]
    fn bundled_plugin_repins_on_wasm_replacement_while_user_and_override_go_pending() {
        let fixture = Fixture::new();
        let bundled_dir = tempfile::tempdir().unwrap();
        let user_dir = tempfile::tempdir().unwrap();
        let component_v1 = minimal_lifecycle_component();
        let mut component_v2 = component_v1.clone();
        // Append an empty custom section: valid component with a different sha256.
        component_v2.extend_from_slice(&[0x00, 0x03, 0x01, b'x', 0x00]);
        let (wasm_v1, wasm_v2) = (component_v1.as_slice(), component_v2.as_slice());

        let manifest_for = |id: &str, version: &str| {
            format!("id: {id}\nname: Demo\nversion: {version}\napi_version: 1\ncapabilities:\n  storage: true\n")
        };
        plugin_dir(bundled_dir.path(), "bundled-demo", &manifest_for("bundled-demo", "0.1.0"), Some(wasm_v1));
        plugin_dir(user_dir.path(), "user-demo", &manifest_for("user-demo", "0.1.0"), Some(wasm_v1));
        plugin_dir(bundled_dir.path(), "override-demo", &manifest_for("override-demo", "0.1.0"), Some(wasm_v1));
        plugin_dir(user_dir.path(), "override-demo", &manifest_for("override-demo", "0.1.0"), Some(wasm_v1));

        let origin = shared::model::PluginOriginDto { source: "official".to_string(), version: "0.1.0".to_string() };
        let mut bundled_pin = pin(wasm_v1, &["storage"]);
        bundled_pin.mcp = true;
        bundled_pin.origin = Some(origin.clone());
        let mut user_pin = pin(wasm_v1, &["storage"]);
        user_pin.mcp = true;
        let override_pin = pin(wasm_v1, &["storage"]);

        let mut pins = Approvals::new();
        pins.insert("bundled-demo".into(), bundled_pin);
        pins.insert("user-demo".into(), user_pin.clone());
        pins.insert("override-demo".into(), override_pin.clone());
        write_approvals(&fixture.approvals_file(), &pins).unwrap();

        let cfg = PluginsConfig {
            enabled: true,
            directory: user_dir.path().to_string_lossy().to_string(),
            directories: vec![
                bundled_dir.path().to_string_lossy().to_string(),
                user_dir.path().to_string_lossy().to_string(),
            ],
            plugins: vec![
                entry("bundled-demo", true, 100),
                entry("user-demo", true, 100),
                entry("override-demo", true, 100),
            ],
            ..PluginsConfig::default()
        };

        let registry = fixture.registry_with_bundled_dir(&cfg, bundled_dir.path());
        assert_eq!(record_of(&registry, "bundled-demo").state(), PluginState::Enabled);
        assert_eq!(record_of(&registry, "user-demo").state(), PluginState::Enabled);
        assert_eq!(record_of(&registry, "override-demo").state(), PluginState::Enabled);

        fs::write(bundled_dir.path().join("bundled-demo").join(WASM_FILE), wasm_v2).unwrap();
        fs::write(user_dir.path().join("user-demo").join(WASM_FILE), wasm_v2).unwrap();
        fs::write(user_dir.path().join("override-demo").join(WASM_FILE), wasm_v2).unwrap();
        registry.reload(&cfg);

        assert_eq!(record_of(&registry, "bundled-demo").state(), PluginState::Enabled);
        assert_eq!(record_of(&registry, "user-demo").state(), PluginState::PendingApproval);
        assert_eq!(record_of(&registry, "override-demo").state(), PluginState::PendingApproval);

        let updated = read_approvals(&fixture.approvals_file());
        let mut expected_bundled_pin = pin(wasm_v2, &["storage"]);
        expected_bundled_pin.mcp = true;
        expected_bundled_pin.origin = Some(origin);
        assert_eq!(updated["bundled-demo"], expected_bundled_pin);
        assert_eq!(updated["user-demo"], user_pin);
        assert_eq!(updated["override-demo"], override_pin);
    }

    #[test]
    fn a_changed_wasm_in_the_mutable_bundled_directory_goes_pending() {
        let fixture = Fixture::new();
        // The operator configured the image's bundled directory as the mutable plugins directory, so
        // installs and uploads land in it. What is found there changed like any installed plugin.
        let directory = tempfile::tempdir().unwrap();
        let component_v1 = minimal_lifecycle_component();
        let mut component_v2 = component_v1.clone();
        component_v2.extend_from_slice(&[0x00, 0x03, 0x01, b'x', 0x00]);
        let text =
            concat!("id: installed\nname: Demo\nversion: 0.1.0\napi_version: 1\n", "capabilities:\n  storage: true\n");
        plugin_dir(directory.path(), "installed", text, Some(component_v1.as_slice()));
        let mut pins = Approvals::new();
        pins.insert("installed".into(), pin(component_v1.as_slice(), &["storage"]));
        write_approvals(&fixture.approvals_file(), &pins).unwrap();

        let cfg = PluginsConfig {
            enabled: true,
            directory: directory.path().to_string_lossy().to_string(),
            directories: vec![directory.path().to_string_lossy().to_string()],
            plugins: vec![entry("installed", true, 100)],
            ..PluginsConfig::default()
        };

        let registry = fixture.registry_with_bundled_dir(&cfg, directory.path());
        assert_eq!(record_of(&registry, "installed").state(), PluginState::Enabled);

        fs::write(directory.path().join("installed").join(WASM_FILE), &component_v2).unwrap();
        registry.reload(&cfg);

        assert_eq!(record_of(&registry, "installed").state(), PluginState::PendingApproval);
        assert_eq!(read_approvals(&fixture.approvals_file())["installed"], pin(component_v1.as_slice(), &["storage"]));
    }

    #[test]
    fn an_unpinned_plugin_without_an_enabled_entry_is_pending_and_not_compiled() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"not wasm"));
        for entries in [vec![], vec![entry("demo", false, 100)]] {
            let mut config = config(fixture.plugins.path());
            config.plugins = entries;
            let record = record_of(&fixture.registry(&config), "demo");
            // pending, not invalid: the bad wasm was never compiled
            assert_eq!(record.state(), PluginState::PendingApproval);
            assert!(record.loaded.is_none());
            assert_eq!(record.wasm_sha256, Some(sha256_hex(b"not wasm")));
            assert!(record.failure().unwrap().contains("not approved"));
        }
        assert!(!fixture.approvals_file().exists());
    }

    #[test]
    fn a_matching_pin_approves_and_compiles() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"not wasm"));
        let mut pins = Approvals::new();
        pins.insert("demo".into(), pin(b"not wasm", &[]));
        write_approvals(&fixture.approvals_file(), &pins).unwrap();
        let record = record_of(&fixture.registry(&config(fixture.plugins.path())), "demo");
        // approved: it got as far as compiling, which the fake wasm fails
        assert_eq!(record.state(), PluginState::Invalid);
        assert!(record.failure().unwrap().contains("cannot compile"));
    }

    #[test]
    fn a_changed_hash_or_capability_set_goes_back_to_pending() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "hash", &manifest("hash", ""), Some(b"new bytes"));
        plugin_dir(fixture.plugins.path(), "caps", &manifest("caps", "capabilities:\n  network: true\n"), Some(b"x"));
        let mut pins = Approvals::new();
        pins.insert("hash".into(), pin(b"old bytes", &[]));
        pins.insert("caps".into(), pin(b"x", &["storage"]));
        write_approvals(&fixture.approvals_file(), &pins).unwrap();
        let mut config = config(fixture.plugins.path());
        // the enabled entries do not re-approve a pin that no longer matches
        config.plugins = vec![entry("hash", true, 100), entry("caps", true, 100)];
        let registry = fixture.registry(&config);

        let hash = record_of(&registry, "hash");
        assert_eq!(hash.state(), PluginState::PendingApproval);
        assert!(hash.failure().unwrap().contains("plugin.wasm changed"));
        let caps = record_of(&registry, "caps");
        assert_eq!(caps.state(), PluginState::PendingApproval);
        assert!(caps.failure().unwrap().contains("approved: storage; now: network"));
        // and the pins are untouched
        assert_eq!(read_approvals(&fixture.approvals_file()), pins);
    }

    // --- pin integrity --------------------------

    /// Poll until `done` holds; the watcher debounces for 500 ms and the OS may
    /// be slower still, so the bound is generous. Panics with `what` on timeout.
    fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn a_manual_swap_while_the_server_runs_goes_pending_through_the_watcher() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"approved bytes"));
        let mut pins = Approvals::new();
        pins.insert("demo".into(), pin(b"approved bytes", &[]));
        write_approvals(&fixture.approvals_file(), &pins).unwrap();
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("demo", true, 100)];
        let registry = Arc::new(fixture.registry(&config));
        registry.watch().unwrap();
        // approved, so it got as far as compiling (the fake bytes fail there)
        assert_eq!(record_of(&registry, "demo").state(), PluginState::Invalid);

        // someone replaces plugin.wasm in place while the server runs
        fs::write(fixture.plugins.path().join("demo").join(WASM_FILE), b"swapped bytes").unwrap();
        wait_for("the watcher to rescan the swap", || {
            record_of(&registry, "demo").state() == PluginState::PendingApproval
        });
        let record = record_of(&registry, "demo");
        assert!(record.loaded.is_none(), "swapped bytes are never compiled");
        assert!(record.failure().unwrap().contains("plugin.wasm changed"));
        assert_eq!(record.wasm_sha256, Some(sha256_hex(b"swapped bytes")));
        assert_eq!(read_approvals(&fixture.approvals_file()), pins, "the watcher never re-pins");
    }

    #[test]
    fn a_swap_stays_pending_across_rescans_until_the_bytes_return() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"approved bytes"));
        let mut pins = Approvals::new();
        pins.insert("demo".into(), pin(b"approved bytes", &[]));
        write_approvals(&fixture.approvals_file(), &pins).unwrap();
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("demo", true, 100)];
        let registry = fixture.registry(&config);
        let wasm = fixture.plugins.path().join("demo").join(WASM_FILE);

        fs::write(&wasm, b"swapped bytes").unwrap();
        for _ in 0..3 {
            registry.reload(&config);
            let record = record_of(&registry, "demo");
            assert_eq!(record.state(), PluginState::PendingApproval);
            assert!(record.loaded.is_none());
        }
        assert_eq!(read_approvals(&fixture.approvals_file()), pins);

        // the approved bytes back: approved again, so it compiles (and the fake bytes fail there)
        fs::write(&wasm, b"approved bytes").unwrap();
        registry.reload(&config);
        let record = record_of(&registry, "demo");
        assert_eq!(record.state(), PluginState::Invalid);
        assert!(record.failure().unwrap().contains("cannot compile"));
    }

    #[test]
    fn an_unreadable_approvals_file_approves_nothing_by_config_entry() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", "id: demo\nname: Demo\nversion: 0.1.0\napi_version: 1\n", None);
        fs::create_dir_all(fixture.approvals_file().parent().unwrap()).unwrap();
        fs::write(fixture.approvals_file(), "{not json").unwrap();
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("demo", true, 100)];
        let registry = fixture.registry(&config);
        // trust on first use would re-approve every enabled plugin of a lost file
        assert_eq!(record_of(&registry, "demo").state(), PluginState::PendingApproval);
        assert_eq!(fs::read_to_string(fixture.approvals_file()).unwrap(), "{not json", "the scan never rewrites it");

        // an explicit approval starts a fresh file and keeps the unreadable one aside
        registry
            .swap_pin(
                "demo",
                ApprovalPin { wasm_sha256: String::new(), capabilities: Vec::new(), mcp: false, origin: None },
            )
            .unwrap();
        assert!(read_approvals(&fixture.approvals_file()).contains_key("demo"));
        let dir = fixture.approvals_file().parent().unwrap().to_path_buf();
        let aside = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().contains(".unreadable-"))
            .count();
        assert_eq!(aside, 1);
        registry.reload(&config);
        assert_eq!(record_of(&registry, "demo").state(), PluginState::Enabled);
    }

    #[test]
    fn adding_a_wasm_to_a_pinned_ui_only_plugin_goes_pending() {
        let fixture = Fixture::new();
        // no wasm and no hooks: the pin carries an empty hash
        plugin_dir(fixture.plugins.path(), "demo", "id: demo\nname: Demo\nversion: 0.1.0\napi_version: 1\n", None);
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("demo", true, 100)];
        let registry = fixture.registry(&config);
        assert_eq!(record_of(&registry, "demo").state(), PluginState::Enabled);
        assert_eq!(read_approvals(&fixture.approvals_file())["demo"].wasm_sha256, "");

        fs::write(fixture.plugins.path().join("demo").join(WASM_FILE), b"added later").unwrap();
        registry.reload(&config);
        let record = record_of(&registry, "demo");
        assert_eq!(record.state(), PluginState::PendingApproval);
        assert!(record.loaded.is_none());
    }

    #[test]
    fn load_refuses_bytes_that_do_not_hash_to_the_pinned_hash() {
        let fixture = Fixture::new();
        let config = config(fixture.plugins.path());
        let approvals = Approvals::new();
        let ctx = ScanContext {
            config: &config,
            runtime: &fixture.runtime,
            shared: &fixture.shared,
            approvals: &approvals,
            trust_entries: true,
        };
        let manifest = Manifest::parse(&manifest("demo", ""), "demo").unwrap();
        let mut record = PluginRecord::new("demo", fixture.plugins.path().join("demo"), 100);
        // the empty component compiles, but not under the hash of other bytes
        let empty_component: &[u8] = &[0x00, 0x61, 0x73, 0x6d, 0x0d, 0x00, 0x01, 0x00];
        let wrong_hash = sha256_hex(b"other bytes");
        let rejection = load(&ctx, &mut record, &manifest, empty_component, &wrong_hash, &[], None).unwrap_err();
        assert_eq!(rejection.state, PluginState::Invalid);
        assert!(rejection.reason.contains("does not match the hash"), "{}", rejection.reason);
        assert!(record.loaded.is_none());
    }

    #[test]
    fn an_enabled_entry_pins_only_what_loaded() {
        let fixture = Fixture::new();
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"not wasm"));
        let mut config = config(fixture.plugins.path());
        config.plugins = vec![entry("demo", true, 100)];
        let record = record_of(&fixture.registry(&config), "demo");
        // the entry approved it, but it does not compile: invalid, and not pinned
        assert_eq!(record.state(), PluginState::Invalid);
        assert!(!fixture.approvals_file().exists());
    }

    #[test]
    fn approvals_round_trip_atomically_and_a_corrupt_file_reads_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = approvals_path(dir.path().join("nested").as_path());
        let mut pins = Approvals::new();
        pins.insert("demo".into(), pin(b"wasm", &["network"]));
        write_approvals(&path, &pins).unwrap();
        assert_eq!(read_approvals(&path), pins);
        // the on-disk shape is `id -> {wasm_sha256, capabilities}`
        let raw: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(raw["demo"]["capabilities"], json!(["network"]));
        assert_eq!(raw["demo"]["wasm_sha256"], sha256_hex(b"wasm").as_str());
        // no temp file left behind
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        fs::write(&path, "{not json").unwrap();
        assert!(read_approvals(&path).is_empty());
        assert!(read_approvals(&dir.path().join("missing.json")).is_empty());
    }

    #[test]
    fn reload_picks_up_new_plugins_and_a_new_config() {
        let fixture = Fixture::new();
        let registry = fixture.registry(&config(fixture.plugins.path()));
        assert!(registry.snapshot().plugins.is_empty());
        plugin_dir(fixture.plugins.path(), "demo", &manifest("demo", ""), Some(b"x"));
        let before = registry.snapshot();
        registry.reload(&config(fixture.plugins.path()));
        assert!(before.plugins.is_empty(), "an old snapshot never changes");
        assert_eq!(record_of(&registry, "demo").state(), PluginState::PendingApproval);
        registry.reload(&config(&fixture.plugins.path().join("elsewhere")));
        assert!(registry.snapshot().plugins.is_empty());
    }

    // --- state from the config entry --------------------------------------

    #[test]
    fn state_follows_the_config_entry() {
        assert_eq!(state_for_entry(Some(&entry("a", true, 100))), PluginState::Enabled);
        assert_eq!(state_for_entry(Some(&entry("a", false, 100))), PluginState::Disabled);
        assert_eq!(state_for_entry(None), PluginState::Loaded);
    }

    // --- exports and hooks -------------------------------------------------

    fn exports(names: &[&str]) -> Vec<String> { names.iter().map(|name| interface_name(name)).collect() }

    #[test]
    fn the_export_names_the_registry_builds_are_the_api_names() {
        assert_eq!(interface_name("lifecycle"), EXPORT_INTERFACES[0]);
        assert_eq!(interface_name(HookId::PlaylistAfterFilter.wit_interface()), EXPORT_INTERFACES[1]);
        for hook in HookId::ALL {
            for iface in hook.wit_interfaces() {
                assert!(EXPORT_INTERFACES.contains(&interface_name(iface).as_str()), "{}", hook.as_str());
            }
        }
    }

    #[test]
    fn split_exports_keeps_known_names_in_api_order_and_reports_the_rest() {
        let (known, unknown) = split_exports([
            "tuliprox:plugin/playlist-hooks@1.0.0",
            "wasi:cli/run@0.2.0",
            "tuliprox:plugin/lifecycle@1.0.0",
            "tuliprox:plugin/lifecycle@2.0.0",
        ]);
        assert_eq!(known, exports(&["lifecycle", "playlist-hooks"]));
        assert_eq!(unknown, ["wasi:cli/run@0.2.0", "tuliprox:plugin/lifecycle@2.0.0"]);
    }

    #[test]
    fn hooks_must_match_the_exports() {
        let stage = [HookId::PlaylistAfterFilter, HookId::PlaylistBeforeMap];
        // every stage id shares one interface
        assert_eq!(check_hooks(&stage, &exports(&["lifecycle", "playlist-hooks"])), Ok(()));
        // lifecycle only, nothing listed: fine
        assert_eq!(check_hooks(&[], &exports(&["lifecycle"])), Ok(()));
        // a listed hook without its interface
        let missing = check_hooks(&stage, &exports(&["lifecycle"])).unwrap_err();
        assert!(missing.contains("`playlist.after-filter`") && missing.contains("playlist-hooks@1.0.0"), "{missing}");
        // an exported hook interface nothing lists
        let both = check_hooks(
            &[HookId::EpgTransformProgrammes],
            &exports(&["lifecycle", "epg-transform-hooks", "epg-transform-hooks-v1-1"]),
        )
        .unwrap_err();
        assert_eq!(
            both,
            check_conflicting_exports(&exports(&["epg-transform-hooks", "epg-transform-hooks-v1-1"])).unwrap_err()
        );
        let unused = check_hooks(&[], &exports(&["lifecycle", "sort-hooks"])).unwrap_err();
        assert!(unused.contains("sort-hooks@1.0.0") && unused.contains("no hook"), "{unused}");
        // lifecycle is mandatory
        let no_lifecycle = check_hooks(&stage, &exports(&["playlist-hooks"])).unwrap_err();
        assert!(no_lifecycle.contains("lifecycle"), "{no_lifecycle}");
        // all problems at once
        let all = check_hooks(&[HookId::PlaylistLoaded], &exports(&["sort-hooks"])).unwrap_err();
        assert_eq!(all.matches("; ").count(), 2, "{all}");
    }

    #[test]
    fn conflicting_input_and_media_provider_exports_are_rejected() {
        let input_exp = interface_name("input-provider");
        let media_exp = interface_name("media-provider-v1-1");
        assert!(check_conflicting_exports(std::slice::from_ref(&input_exp)).is_ok());
        assert!(check_conflicting_exports(std::slice::from_ref(&media_exp)).is_ok());
        let err = check_conflicting_exports(&[input_exp, media_exp]).unwrap_err();
        assert_eq!(
            err,
            "component exports both `input-provider` and `media-provider-v1-1`; at most one input provider interface is allowed"
        );
    }

    #[test]
    fn v1_1_epg_hooks_pass_check_hooks_and_conflict_with_1_0_exports() {
        let epg_hooks = [HookId::EpgTransformProgrammes, HookId::EpgEnrichProgrammes];
        assert_eq!(
            check_hooks(&epg_hooks, &exports(&["lifecycle", "epg-transform-hooks-v1-1", "epg-enrich-hooks-v1-1"])),
            Ok(())
        );
        let missing = check_hooks(&[HookId::EpgTransformProgrammes], &exports(&["lifecycle"])).unwrap_err();
        assert!(
            missing.contains("epg-transform-hooks@1.0.0") && missing.contains("epg-transform-hooks-v1-1@1.0.0"),
            "{missing}"
        );

        let tx_v1 = interface_name("epg-transform-hooks");
        let tx_v1_1 = interface_name("epg-transform-hooks-v1-1");
        assert!(check_conflicting_exports(std::slice::from_ref(&tx_v1)).is_ok());
        assert!(check_conflicting_exports(std::slice::from_ref(&tx_v1_1)).is_ok());
        assert_eq!(
            check_conflicting_exports(&[tx_v1, tx_v1_1]).unwrap_err(),
            "component exports both `epg-transform-hooks` and `epg-transform-hooks-v1-1`; at most one epg-transform-hooks interface is allowed"
        );

        let en_v1 = interface_name("epg-enrich-hooks");
        let en_v1_1 = interface_name("epg-enrich-hooks-v1-1");
        assert!(check_conflicting_exports(std::slice::from_ref(&en_v1)).is_ok());
        assert!(check_conflicting_exports(std::slice::from_ref(&en_v1_1)).is_ok());
        assert_eq!(
            check_conflicting_exports(&[en_v1, en_v1_1]).unwrap_err(),
            "component exports both `epg-enrich-hooks` and `epg-enrich-hooks-v1-1`; at most one epg-enrich-hooks interface is allowed"
        );

        assert_eq!(
            check_hooks(&[HookId::PlaylistManagedChannels], &exports(&["lifecycle", "managed-channel-hooks-v1-1"])),
            Ok(())
        );
        let mc_v1 = interface_name("managed-channel-hooks");
        let mc_v1_1 = interface_name("managed-channel-hooks-v1-1");
        assert!(check_conflicting_exports(std::slice::from_ref(&mc_v1)).is_ok());
        assert!(check_conflicting_exports(std::slice::from_ref(&mc_v1_1)).is_ok());
        assert_eq!(
            check_conflicting_exports(&[mc_v1, mc_v1_1]).unwrap_err(),
            "component exports both `managed-channel-hooks` and `managed-channel-hooks-v1-1`; at most one managed-channel-hooks interface is allowed"
        );

        assert_eq!(check_hooks(&[HookId::PlaylistLoaded], &exports(&["lifecycle", "source-hooks-v1-1"])), Ok(()));
        let src_v1 = interface_name("source-hooks");
        let src_v1_1 = interface_name("source-hooks-v1-1");
        assert!(check_conflicting_exports(std::slice::from_ref(&src_v1)).is_ok());
        assert!(check_conflicting_exports(std::slice::from_ref(&src_v1_1)).is_ok());
        assert_eq!(
            check_conflicting_exports(&[src_v1, src_v1_1]).unwrap_err(),
            "component exports both `source-hooks` and `source-hooks-v1-1`; at most one source-hooks interface is allowed"
        );
    }

    // --- secrets -----------------------------------------------------------

    #[test]
    fn secret_values_follow_the_schema_paths() {
        let settings = json!({
            "token": "t0k",
            "credentials": {"password": "pw"},
            "servers": [{"key": "k1", "host": "a"}, {"key": "k2"}],
            "extra": {"x": "ex", "y": "ey"},
            "empty": "",
            "number": 7,
            "tags": ["s1", "s2"],
        });
        let paths: Vec<String> =
            ["token", "credentials.password", "servers[].key", "extra.*", "empty", "number", "tags[]", "absent.deep"]
                .into_iter()
                .map(ToString::to_string)
                .collect();
        assert_eq!(secret_values(&settings, &paths), ["t0k", "pw", "k1", "k2", "ex", "ey", "s1", "s2"]);
        assert_eq!(secret_values(&json!("root"), &["(root)".to_string()]), ["root"]);
        assert_eq!(secret_values(&settings, &[]), Vec::<String>::new());
    }

    // --- settings versions -----------------------

    #[test]
    fn settings_that_do_not_fit_the_schema_block_the_plugin_until_saved() {
        let mut record = enabled_record();
        assert_eq!(record.state(), PluginState::Enabled);
        record.settings_block = Some("the stored settings (version 1) do not match".to_string());
        assert_eq!(record.state(), PluginState::Failed);
        assert!(!record.runs(PluginHook::AfterFilter), "a blocked plugin runs no hook");
        assert!(record.failure().unwrap().starts_with("the stored settings"));
        // a plugin that was not enabled never reads as failed for it
        let mut disabled = enabled_record();
        disabled.state = PluginState::Disabled;
        disabled.settings_block = Some("x".to_string());
        assert_eq!(disabled.state(), PluginState::Disabled);
    }

    #[test]
    fn the_settings_review_follows_the_stored_and_the_schema_version() {
        let fixture = Fixture::new();
        let registry = fixture.registry(&config(fixture.plugins.path()));
        let mut record = enabled_record();
        record.settings_version = 2;
        let mut stored = entry("demo", true, 100);
        let config_with =
            |entry: &PluginEntry| PluginsConfig { plugins: vec![entry.clone()], ..PluginsConfig::default() };

        // equal versions, or no entry at all: nothing to review
        stored.settings_version = 2;
        assert_eq!(registry.settings_review(&record, Some(&config_with(&stored))), None);
        assert_eq!(registry.settings_review(&record, Some(&PluginsConfig::default())), None);
        assert_eq!(registry.settings_review(&record, None), None);

        // a downgrade is reviewed whether or not the package is loaded
        stored.settings_version = 3;
        let review = registry.settings_review(&record, Some(&config_with(&stored))).unwrap();
        assert!(review.contains("version 3") && review.contains("version 2"), "{review}");

        // behind, but not loaded: nothing to say yet
        stored.settings_version = 1;
        assert_eq!(registry.settings_review(&record, Some(&config_with(&stored))), None);
    }

    #[test]
    fn a_migration_failure_counts_only_for_the_package_and_versions_it_saw() {
        let fixture = Fixture::new();
        let registry = fixture.registry(&config(fixture.plugins.path()));
        let mut record = enabled_record();
        record.settings_version = 2;
        record.wasm_sha256 = Some("aa".repeat(32));
        let failure =
            MigrationFailure { from: 1, to: 2, wasm_sha256: record.wasm_sha256.clone(), reason: "boom".into() };
        assert_eq!(registry.migration_failure(&record, 1), None);
        registry.note_migration_failure("demo", failure);
        assert_eq!(registry.migration_failure(&record, 1).as_deref(), Some("boom"));
        // another stored version, another schema version, or an updated package: a new attempt is due
        assert_eq!(registry.migration_failure(&record, 0), None);
        record.settings_version = 3;
        assert_eq!(registry.migration_failure(&record, 1), None);
        record.settings_version = 2;
        record.wasm_sha256 = Some("bb".repeat(32));
        assert_eq!(registry.migration_failure(&record, 1), None);
    }

    // --- circuit breaker ---------------------------------------------------

    fn enabled_record() -> PluginRecord {
        let mut record = PluginRecord::new("demo", PathBuf::from("demo"), 100);
        record.state = PluginState::Enabled;
        record
    }

    fn trap() -> CallError { CallError::Trap("boom".to_string()) }

    #[test]
    fn five_consecutive_failures_trip_the_breaker_until_reset() {
        let record = enabled_record();
        for _ in 0..BREAKER_THRESHOLD - 1 {
            record.report(Err(&trap()));
        }
        assert_eq!(record.state(), PluginState::Enabled);
        record.report(Err(&trap()));
        assert_eq!(record.state(), PluginState::Failed);
        assert!(record.failure().unwrap().contains("boom"));
        // a call still in flight reports after the trip: counted, still failed
        record.report(Ok(()));
        assert_eq!(record.state(), PluginState::Failed);
        let stats = record.stats();
        assert_eq!((stats.calls, stats.failures), (6, 5));
        assert_eq!(stats.last_error.as_deref(), Some("trapped: boom"));
        assert_eq!(stats.breaker.state, CircuitState::Open);
        // no cool-down: it stays failed until reset
        assert!(record.stats().breaker.forced_open);
        record.reset_breaker();
        assert_eq!(record.state(), PluginState::Enabled);
    }

    #[test]
    fn a_success_resets_the_streak() {
        let record = enabled_record();
        for _ in 0..BREAKER_THRESHOLD - 1 {
            record.report(Err(&CallError::Deadline));
        }
        record.report(Ok(()));
        for _ in 0..BREAKER_THRESHOLD - 1 {
            record.report(Err(&CallError::OutOfMemory));
        }
        assert_eq!(record.state(), PluginState::Enabled);
        assert_eq!(record.stats().breaker.consecutive_failures, BREAKER_THRESHOLD - 1);
    }

    #[test]
    fn budget_errors_are_a_host_condition_and_never_count() {
        let record = enabled_record();
        for _ in 0..BREAKER_THRESHOLD * 2 {
            record.report(Err(&CallError::Budget { waited: Duration::from_millis(5) }));
        }
        assert_eq!(record.state(), PluginState::Enabled);
        let stats = record.stats();
        assert_eq!((stats.calls, stats.failures, stats.budget_skips), (0, 0, u64::from(BREAKER_THRESHOLD) * 2));
        assert_eq!(stats.last_error, None);
        assert_eq!(stats.breaker.consecutive_failures, 0);
    }

    #[test]
    fn only_an_enabled_record_can_read_as_failed() {
        let mut record = enabled_record();
        record.state = PluginState::Disabled;
        for _ in 0..BREAKER_THRESHOLD {
            record.report(Err(&trap()));
        }
        assert_eq!(record.state(), PluginState::Disabled);
        // runs() needs a loaded component too
        record.state = PluginState::Enabled;
        assert!(!record.runs(PluginHook::AfterFilter));
    }

    #[test]
    fn states_have_stable_names() {
        assert_eq!(PluginState::PendingApproval.as_str(), "pending_approval");
        assert_eq!(PluginState::Failed.as_str(), "failed");
    }

    #[test]
    fn only_content_changes_trigger_a_rescan() {
        use notify::event::{CreateKind, DataChange, MetadataKind, RemoveKind, RenameMode};
        assert!(is_change(EventKind::Create(CreateKind::File)));
        assert!(is_change(EventKind::Remove(RemoveKind::Folder)));
        assert!(is_change(EventKind::Modify(ModifyKind::Data(DataChange::Content))));
        assert!(is_change(EventKind::Modify(ModifyKind::Name(RenameMode::To))));
        assert!(is_change(EventKind::Access(AccessKind::Close(AccessMode::Write))));
        // a scan reads every file; reads must not re-trigger it
        assert!(!is_change(EventKind::Access(AccessKind::Open(AccessMode::Read))));
        assert!(!is_change(EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))));
    }

    #[test]
    fn failed_rewatch_keeps_the_watcher_and_the_next_reload_retries() {
        let fixture = Fixture::new();
        let config = PluginsConfig { directory: fixture.plugins.path().display().to_string(), ..Default::default() };
        let registry = Arc::new(fixture.registry(&config));
        registry.watch().unwrap();

        let later = fixture.plugins.path().join("later");
        let missing = PluginsConfig { directory: later.display().to_string(), ..Default::default() };
        registry.reload(&missing);
        assert!(lock(&registry.watch).is_some(), "a failed watch must not drop the watcher");

        // The same directory again, now present: the reload watches it.
        std::fs::create_dir(&later).unwrap();
        registry.reload(&missing);
        assert_eq!(lock(&registry.watch).as_ref().map(|active| active.dirs.clone()), Some(vec![later]));
    }
}
