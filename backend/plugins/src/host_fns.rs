//! The `host` interface a guest imports: log, kv, get-config, now-unix,
//! cache-image and run-process.

use crate::{
    kv::{KvHandle, KvWrites},
    logs::PluginLog,
    playlist_updates::{
        PlaylistUpdateLimiter, PlaylistUpdateRequest, PlaylistUpdateRequestError, RequestPlaylistUpdate,
    },
    process,
    state::HostState,
};
use shared::model::PluginHook;
use std::sync::Arc;
use tuliprox_core::utils::Clock;
use tuliprox_plugin_api::bindings::tuliprox::plugin::{host, host_v1_1, host_v1_2, host_v1_3, host_v1_4, types};

/// The host-fn side of a [`crate::state::PluginEnv`]: what all instances of one
/// plugin share.
pub(crate) struct PluginHostEnv {
    pub(crate) log: Arc<PluginLog>,
    /// `None` without the `storage` capability.
    pub(crate) kv: Option<KvHandle>,
    /// The app's `request-playlist-update`; `None` -> `unavailable`.
    pub(crate) request_playlist_update: Option<RequestPlaylistUpdate>,
    /// The plugin system's per-plugin request slots.
    pub(crate) playlist_updates: Arc<PlaylistUpdateLimiter>,
    /// The app's job queue (`host-v1-3`); `None` -> `unavailable`.
    pub(crate) jobs: Option<Arc<dyn crate::jobs::PluginJobs>>,
    /// The app's stored guides (`host-v1-4`); `None` -> `unavailable`.
    pub(crate) guide: Option<Arc<dyn crate::guide::PluginGuide>>,
}

impl PluginHostEnv {
    pub(crate) fn new(
        log: Arc<PluginLog>,
        kv: Option<KvHandle>,
        request_playlist_update: Option<RequestPlaylistUpdate>,
        playlist_updates: Arc<PlaylistUpdateLimiter>,
        jobs: Option<Arc<dyn crate::jobs::PluginJobs>>,
        guide: Option<Arc<dyn crate::guide::PluginGuide>>,
    ) -> Self {
        Self { log, kv, request_playlist_update, playlist_updates, jobs, guide }
    }
}

/// The host-fn side of one `Store`: the KV writes of the call in flight, which
/// only that call sees until [`end_call`] applies them. (The log rate limiter
/// is per plugin, not per store, so it lives in [`PluginLog`].)
pub(crate) struct StoreHostState {
    kv_writes: KvWrites,
    /// Values the call in flight must never write into a log line: the resolved
    /// secrets of an `input_scoped` rpc call, in addition to the plugin's own.
    call_secrets: Vec<String>,
}

impl StoreHostState {
    pub(crate) fn new() -> Self { Self { kv_writes: KvWrites::default(), call_secrets: Vec::new() } }

    /// Redact `secrets` from every log line of the call in flight.
    pub(crate) fn set_call_secrets(&mut self, secrets: Vec<String>) { self.call_secrets = secrets; }

    /// The plugin's own secrets and the call's, concatenated only when the call
    /// brought its own (the usual case allocates nothing).
    fn secrets<'a>(&'a self, env: &'a crate::state::PluginEnv) -> std::borrow::Cow<'a, [String]> {
        if self.call_secrets.is_empty() {
            std::borrow::Cow::Borrowed(env.secrets.as_ref())
        } else {
            std::borrow::Cow::Owned(env.secrets.iter().chain(self.call_secrets.iter()).cloned().collect())
        }
    }
}

/// Called by the host after every guest call returns (or traps): applies and
/// commits the call's buffered KV writes, so the writes of a call that trapped
/// are kept too. Never fails the call; an error is logged.
pub(crate) async fn end_call(state: &mut HostState) {
    if state.host.kv_writes.is_empty() {
        return;
    }
    let writes = state.host.kv_writes.take();
    let write_count = writes.len();
    let env = &state.env;
    let Some(kv) = env.host.kv.clone() else { return };
    // Run the blocking commit in a detached task so cancelling the outer future
    // mid-commit still bumps `kv_generation` when writes land on disk.
    let kv_generation = Arc::clone(&env.kv_generation);
    let commit = tokio::spawn(async move {
        let result = kv.apply(writes).await;
        if matches!(result, Ok(skipped) if skipped < write_count) {
            kv_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        result
    });
    let message = match commit.await {
        Ok(Ok(0)) => return,
        Ok(Ok(skipped)) => format!("{skipped} plugin KV writes were dropped: the quota is exhausted"),
        Ok(Err(err)) => format!("committing the plugin KV writes failed: {err:?}"),
        Err(err) => format!("committing the plugin KV writes failed: {err}"),
    };
    let secrets = state.host.secrets(env);
    env.host.log.record(&env.id, &secrets, env.clock.wall_ms().get(), log::Level::Warn, &message);
}

fn log_level(level: types::LogLevel) -> log::Level {
    match level {
        types::LogLevel::Trace => log::Level::Trace,
        types::LogLevel::Debug => log::Level::Debug,
        types::LogLevel::Info => log::Level::Info,
        types::LogLevel::Warn => log::Level::Warn,
        types::LogLevel::Error => log::Level::Error,
    }
}

impl types::Host for HostState {}

#[allow(clippy::unused_async_trait_impl)]
impl host::Host for HostState {
    async fn log(&mut self, level: types::LogLevel, msg: String) {
        let env = &self.env;
        let secrets = self.host.secrets(env);
        env.host.log.record(&env.id, &secrets, env.clock.wall_ms().get(), log_level(level), &msg);
    }

    async fn kv_get(&mut self, key: String) -> Result<Option<Vec<u8>>, host::KvError> {
        let Some(kv) = &self.env.host.kv else { return Err(kv_unavailable()) };
        self.host.kv_writes.get(kv, key).await
    }

    async fn kv_set(&mut self, key: String, value: Vec<u8>) -> Result<(), host::KvError> {
        let Some(kv) = &self.env.host.kv else { return Err(kv_unavailable()) };
        self.host.kv_writes.set(kv, key, value).await
    }

    async fn kv_delete(&mut self, key: String) -> Result<(), host::KvError> {
        let Some(kv) = &self.env.host.kv else { return Err(kv_unavailable()) };
        self.host.kv_writes.delete(kv, key).await
    }

    async fn get_config(&mut self) -> String { self.env.settings.to_string() }

    async fn now_unix(&mut self) -> i64 { i64::try_from(self.env.clock.now_ms().get() / 1000).unwrap_or(i64::MAX) }

    async fn cache_image(&mut self, url: String) -> Result<String, String> {
        let env = Arc::clone(&self.env);
        env.images.cache_image(&env.http, &url).await
    }

    async fn run_process(
        &mut self,
        program: String,
        args: Vec<String>,
        env_vars: Vec<(String, String)>,
        stdin: Vec<u8>,
        timeout_secs: u32,
    ) -> Result<host::ProcessOutput, String> {
        let env = Arc::clone(&self.env);
        let request = process::Request { program, args, env: env_vars, stdin, timeout_secs };
        let output = process::run(&env.id, env.capabilities.process, request).await?;
        Ok(host::ProcessOutput { status: output.status, stdout: output.stdout, stderr: output.stderr })
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl host_v1_1::Host for HostState {
    async fn cache_image_with_headers(
        &mut self,
        url: String,
        headers: Vec<(String, String)>,
    ) -> Result<String, String> {
        let env = Arc::clone(&self.env);
        env.images.cache_image_with_headers(&env.http, &url, &headers).await
    }
}

/// At most this many distinct target names one request may carry.
const MAX_REQUEST_TARGETS: usize = 64;
/// The longest target name, in bytes, one request may carry.
const MAX_TARGET_NAME_BYTES: usize = 256;
/// The longest target list, in characters, written to the log line.
const MAX_LOGGED_TARGET_CHARS: usize = 512;

/// Reject a target name longer than [`MAX_TARGET_NAME_BYTES`] and keep at most
/// [`MAX_REQUEST_TARGETS`] distinct names, compared case-insensitively.
pub(crate) fn normalize_update_targets(targets: Vec<String>) -> Result<Vec<String>, String> {
    let mut normalized: Vec<String> = Vec::with_capacity(targets.len().min(MAX_REQUEST_TARGETS));
    let mut seen = std::collections::HashSet::new();
    for target in targets {
        if target.len() > MAX_TARGET_NAME_BYTES {
            return Err(unknown_target(&target));
        }
        if !seen.insert(target.to_lowercase()) {
            continue;
        }
        if normalized.len() >= MAX_REQUEST_TARGETS {
            return Err(unknown_target(&target));
        }
        normalized.push(target);
    }
    Ok(normalized)
}

/// `unknown-target:<name>`, with the echoed name cut to [`MAX_TARGET_NAME_BYTES`].
fn unknown_target(name: &str) -> String {
    let mut truncated = String::new();
    let mut bytes = 0_usize;
    for ch in name.chars() {
        let width = ch.len_utf8();
        if bytes.saturating_add(width) > MAX_TARGET_NAME_BYTES {
            break;
        }
        truncated.push(ch);
        bytes += width;
    }
    format!("unknown-target:{truncated}")
}

fn job_info(job: shared::model::JobDto) -> host_v1_3::JobInfo {
    host_v1_3::JobInfo {
        state: serde_json::to_value(job.state)
            .ok()
            .and_then(|state| state.as_str().map(str::to_string))
            .unwrap_or_default(),
        id: job.id,
        lane: job.lane,
        summary: job.summary,
        position: job.position,
        error: job.error,
        result_json: job.result.map(|result| result.to_string()),
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl host_v1_3::Host for HostState {
    async fn enqueue_job(&mut self, lane: String, args: String) -> Result<String, String> {
        let env = &self.env;
        let args = crate::jobs::admit(env.capabilities, &env.hooks, &lane, &args).map_err(|error| error.wire())?;
        let Some(jobs) = env.host.jobs.clone() else {
            return Err(crate::jobs::PluginJobError::Unavailable.wire());
        };
        let request = crate::jobs::PluginJobRequest { plugin_id: Arc::clone(&env.id), lane: lane.clone(), args };
        // The job may start before this call returns; it must see what the call stored so far.
        end_call(self).await;
        let env = &self.env;
        match jobs.enqueue(request) {
            Ok(id) => {
                log::info!("plugin `{}` queued job {id} in lane {lane}", env.id);
                Ok(id)
            }
            Err(error) => Err(error.wire()),
        }
    }

    async fn job_status(&mut self, lane: String, id: String) -> Option<host_v1_3::JobInfo> {
        let jobs = self.env.host.jobs.clone()?;
        jobs.status(&self.env.id, &lane, &id).map(job_info)
    }

    async fn cancel_job(&mut self, lane: String, id: String) -> Result<(), String> {
        let Some(jobs) = self.env.host.jobs.clone() else {
            return Err(crate::jobs::PluginJobError::Unavailable.wire());
        };
        jobs.cancel(&self.env.id, &lane, &id).map_err(|error| error.wire())
    }
}

impl host_v1_4::Host for HostState {
    async fn guide_programmes(
        &mut self,
        target: String,
        channel_ids: Vec<String>,
        from: i64,
        to: i64,
    ) -> Result<Vec<host_v1_4::GuideProgramme>, String> {
        let env = Arc::clone(&self.env);
        crate::guide::admit(env.capabilities, &env.hooks, &channel_ids, from, to)?;
        let unavailable = || crate::guide::PluginGuideError::Unavailable.wire();
        let guide = env.host.guide.clone().ok_or_else(unavailable)?;
        let read = guide.programmes(target, channel_ids, from, to);
        match tokio::time::timeout(crate::guide::READ_TIMEOUT, read).await {
            Ok(Ok(channels)) => Ok(crate::guide::to_wit(channels)),
            Ok(Err(error)) => Err(error.wire()),
            Err(_) => {
                log::warn!("plugin `{}`: reading the stored guide took too long", env.id);
                Err(unavailable())
            }
        }
    }
}

/// The accepted targets for the log line, cut to [`MAX_LOGGED_TARGET_CHARS`].
fn logged_update_targets(targets: &[String]) -> String {
    if targets.is_empty() {
        return "*".to_string();
    }
    let joined = targets.join(", ");
    let mut chars = joined.chars();
    let mut capped: String = chars.by_ref().take(MAX_LOGGED_TARGET_CHARS).collect();
    if chars.next().is_some() {
        capped.push('…');
    }
    capped
}

#[allow(clippy::unused_async_trait_impl)]
impl host_v1_2::Host for HostState {
    async fn request_playlist_update(&mut self, targets: Vec<String>) -> Result<String, String> {
        let env = Arc::clone(&self.env);
        if !env.capabilities.playlist_write || !env.hooks.contains(&PluginHook::ManagedChannels) {
            return Err("forbidden".to_string());
        }
        let Some(handler) = env.host.request_playlist_update.clone() else {
            return Err("unavailable".to_string());
        };
        let targets = normalize_update_targets(targets)?;
        let Some(reservation) = env.host.playlist_updates.try_reserve(&env.id) else {
            return Err("rate-limited".to_string());
        };
        let logged = logged_update_targets(&targets);
        let request = PlaylistUpdateRequest { plugin_id: Arc::clone(&env.id), targets, stored_inputs: false };
        // The update may start before this call returns; it must see what the call stored so far.
        end_call(self).await;
        match handler(request) {
            Ok(run_id) => {
                reservation.commit();
                log::info!("plugin `{}` requested a playlist update for {logged}", env.id);
                Ok(run_id)
            }
            Err(error) => Err(match error {
                PlaylistUpdateRequestError::Busy => "busy".to_string(),
                PlaylistUpdateRequestError::RateLimited => "rate-limited".to_string(),
                PlaylistUpdateRequestError::Forbidden => "forbidden".to_string(),
                PlaylistUpdateRequestError::UnknownTarget(name) => format!("unknown-target:{name}"),
                PlaylistUpdateRequestError::Unavailable => "unavailable".to_string(),
            }),
        }
    }
}

fn kv_unavailable() -> host::KvError {
    host::KvError::Unavailable("the plugin has no storage capability, so it has no KV store".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_levels_map_to_log_levels() {
        assert_eq!(log_level(types::LogLevel::Trace), log::Level::Trace);
        assert_eq!(log_level(types::LogLevel::Debug), log::Level::Debug);
        assert_eq!(log_level(types::LogLevel::Info), log::Level::Info);
        assert_eq!(log_level(types::LogLevel::Warn), log::Level::Warn);
        assert_eq!(log_level(types::LogLevel::Error), log::Level::Error);
    }

    use crate::{
        manifest::Capabilities,
        state::{PluginEnv, PluginServices, Shared},
    };
    use host::Host;
    use host_v1_2::Host as _;
    use host_v1_3::Host as _;
    use std::path::Path;

    fn env(dir: &Path) -> Arc<PluginEnv> {
        let shared = Shared::new(PluginServices::new(reqwest::Client::new(), dir.to_path_buf()));
        let capabilities = Capabilities { storage: true, ..Capabilities::default() };
        shared.env_for(&Arc::from("p"), capabilities, Arc::default(), Arc::from("{}"), Arc::from([])).expect("env")
    }

    fn updater(result: Result<&str, PlaylistUpdateRequestError>) -> RequestPlaylistUpdate {
        let result = result.map(str::to_string);
        Arc::new(move |_request| result.clone())
    }

    fn update_env(
        dir: &Path,
        capabilities: Capabilities,
        hooks: Vec<PluginHook>,
        handler: Option<RequestPlaylistUpdate>,
    ) -> Arc<PluginEnv> {
        let mut services = PluginServices::new(reqwest::Client::new(), dir.to_path_buf());
        if let Some(handler) = handler {
            services = services.with_request_playlist_update(handler);
        }
        let shared = Shared::new(services);
        shared
            .env_for(&Arc::from("sports"), capabilities, Arc::from(hooks), Arc::from("{}"), Arc::from([]))
            .expect("env")
    }

    #[tokio::test]
    async fn request_playlist_update_needs_the_capability_and_the_hook() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capability = Capabilities { playlist_write: true, ..Capabilities::default() };
        let mut allowed = HostState::new(
            update_env(dir.path(), capability, vec![PluginHook::ManagedChannels], Some(updater(Ok("run-1")))),
            1 << 20,
        );
        assert_eq!(allowed.request_playlist_update(vec!["TV".to_string()]).await, Ok("run-1".to_string()));

        let mut no_hook =
            HostState::new(update_env(dir.path(), capability, Vec::new(), Some(updater(Ok("run-2")))), 1 << 20);
        assert_eq!(no_hook.request_playlist_update(vec![]).await, Err("forbidden".to_string()));

        let mut no_capability = HostState::new(
            update_env(
                dir.path(),
                Capabilities::default(),
                vec![PluginHook::ManagedChannels],
                Some(updater(Ok("run-3"))),
            ),
            1 << 20,
        );
        assert_eq!(no_capability.request_playlist_update(vec![]).await, Err("forbidden".to_string()));
    }

    #[tokio::test]
    async fn request_playlist_update_is_unavailable_without_a_handler() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = HostState::new(
            update_env(
                dir.path(),
                Capabilities { playlist_write: true, ..Capabilities::default() },
                vec![PluginHook::ManagedChannels],
                None,
            ),
            1 << 20,
        );
        assert_eq!(state.request_playlist_update(vec![]).await, Err("unavailable".to_string()));
    }

    #[tokio::test]
    async fn request_playlist_update_maps_app_errors_and_logs_the_accepted_targets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capability = Capabilities { playlist_write: true, ..Capabilities::default() };
        for (error, wire) in [
            (PlaylistUpdateRequestError::Busy, "busy"),
            (PlaylistUpdateRequestError::RateLimited, "rate-limited"),
            (PlaylistUpdateRequestError::Forbidden, "forbidden"),
            (PlaylistUpdateRequestError::Unavailable, "unavailable"),
        ] {
            let mut state = HostState::new(
                update_env(dir.path(), capability, vec![PluginHook::ManagedChannels], Some(updater(Err(error)))),
                1 << 20,
            );
            assert_eq!(state.request_playlist_update(vec!["TV".to_string()]).await, Err(wire.to_string()));
        }
        let mut state = HostState::new(
            update_env(
                dir.path(),
                capability,
                vec![PluginHook::ManagedChannels],
                Some(updater(Err(PlaylistUpdateRequestError::UnknownTarget("Nope".to_string())))),
            ),
            1 << 20,
        );
        assert_eq!(
            state.request_playlist_update(vec!["Nope".to_string()]).await,
            Err("unknown-target:Nope".to_string())
        );
    }

    #[tokio::test]
    async fn request_playlist_update_is_rate_limited_per_plugin_and_a_rejection_frees_the_slot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let capability = Capabilities { playlist_write: true, ..Capabilities::default() };
        let accepted =
            update_env(dir.path(), capability, vec![PluginHook::ManagedChannels], Some(updater(Ok("run-1"))));
        let mut first = HostState::new(Arc::clone(&accepted), 1 << 20);
        assert_eq!(first.request_playlist_update(vec![]).await, Ok("run-1".to_string()));
        let mut second = HostState::new(accepted, 1 << 20);
        assert_eq!(second.request_playlist_update(vec![]).await, Err("rate-limited".to_string()));

        let rejected = update_env(
            dir.path(),
            capability,
            vec![PluginHook::ManagedChannels],
            Some(updater(Err(PlaylistUpdateRequestError::Busy))),
        );
        let mut first = HostState::new(Arc::clone(&rejected), 1 << 20);
        assert_eq!(first.request_playlist_update(vec![]).await, Err("busy".to_string()));
        let mut second = HostState::new(rejected, 1 << 20);
        assert_eq!(second.request_playlist_update(vec![]).await, Err("busy".to_string()), "a rejection frees the slot");
    }

    #[tokio::test]
    async fn request_playlist_update_deduplicates_and_caps_targets_without_consuming_the_slot() {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().expect("tempdir");
        let capability = Capabilities { playlist_write: true, ..Capabilities::default() };
        let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_handler = Arc::clone(&seen);
        let handler: RequestPlaylistUpdate = Arc::new(move |request| {
            seen_handler.lock().expect("seen").push(request.targets);
            Ok("run-ok".to_string())
        });
        let env = update_env(dir.path(), capability, vec![PluginHook::ManagedChannels], Some(handler));

        // More than 64 targets is refused before the handler or limiter runs.
        let too_many: Vec<String> = (0..65).map(|i| format!("Target-{i}")).collect();
        let mut state = HostState::new(Arc::clone(&env), 1 << 20);
        assert_eq!(state.request_playlist_update(too_many).await, Err("unknown-target:Target-64".to_string()));
        assert_eq!(seen.lock().expect("seen").len(), 0);

        // A name over 256 bytes is refused without echoing the full name or consuming the slot.
        let too_long = "x".repeat(257);
        let err = state.request_playlist_update(vec![too_long]).await.unwrap_err();
        assert_eq!(err, format!("unknown-target:{}", "x".repeat(256)));
        assert_eq!(seen.lock().expect("seen").len(), 0);

        // Exactly 64 targets with a 256-byte name and case-insensitive duplicates succeeds and deduplicates.
        let max_name = "a".repeat(256);
        let mut mixed =
            vec!["TV".to_string(), "tv".to_string(), "Radio".to_string(), "RADIO".to_string(), max_name.clone()];
        mixed.extend((0..59).map(|i| format!("T-{i}")));
        assert_eq!(mixed.len(), 64);
        assert_eq!(state.request_playlist_update(mixed).await, Ok("run-ok".to_string()));

        let recorded = seen.lock().expect("seen");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].len(), 62);
        assert_eq!(&recorded[0][..3], ["TV", "Radio", max_name.as_str()]);
    }

    #[tokio::test]
    async fn a_call_reads_its_own_buffered_writes_and_nobody_else_does_until_end_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = env(dir.path());
        let (mut call, mut other) = (HostState::new(Arc::clone(&env), 1 << 20), HostState::new(env, 1 << 20));
        call.kv_set("k".to_string(), b"v".to_vec()).await.expect("set");
        assert_eq!(call.kv_get("k".to_string()).await.expect("get"), Some(b"v".to_vec()));
        assert_eq!(other.kv_get("k".to_string()).await.expect("get"), None);

        end_call(&mut call).await;
        assert_eq!(other.kv_get("k".to_string()).await.expect("get"), Some(b"v".to_vec()));
        // A delete hides the stored value from the call at once, from others after `end_call`.
        call.kv_delete("k".to_string()).await.expect("delete");
        assert_eq!(call.kv_get("k".to_string()).await.expect("get"), None);
        assert_eq!(other.kv_get("k".to_string()).await.expect("get"), Some(b"v".to_vec()));
        end_call(&mut call).await;
        assert_eq!(other.kv_get("k".to_string()).await.expect("get"), None);
    }

    /// The `log` ring of the plugin, as the management route hands it out.
    fn log_lines(env: &PluginEnv) -> Vec<String> {
        let query = crate::logs::LogQuery { min_level: None, since_ms: None, limit: None };
        env.host.log.entries(&query).into_iter().map(|line| line.message).collect()
    }

    #[tokio::test]
    async fn a_calls_secrets_are_redacted_from_the_guests_log_lines() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = env(dir.path());
        let mut call = HostState::new(Arc::clone(&env), 1 << 20);
        call.host.set_call_secrets(vec!["hunter2".to_string(), "alice".to_string()]);
        call.log(types::LogLevel::Info, "login alice with hunter2".to_string()).await;
        call.log(types::LogLevel::Info, "nothing secret here".to_string()).await;

        let lines = log_lines(&env);
        assert!(lines.iter().any(|line| line.contains("nothing secret here")), "an ordinary line is kept: {lines:?}");
        for line in &lines {
            assert!(!line.contains("hunter2") && !line.contains("alice"), "{line}");
        }

        // A fresh call without input secrets redacts only the plugin's own.
        let mut other = HostState::new(env, 1 << 20);
        other.log(types::LogLevel::Info, "hunter2 again".to_string()).await;
        assert!(log_lines(&other.env).iter().any(|line| line.contains("hunter2")), "no per-call secrets, no redaction");
    }

    #[tokio::test]
    async fn end_call_commits_only_the_ending_calls_writes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env = env(dir.path());
        let (mut first, mut second) = (HostState::new(Arc::clone(&env), 1 << 20), HostState::new(env, 1 << 20));
        first.kv_set("first".to_string(), vec![1]).await.expect("set");
        second.kv_set("second".to_string(), vec![2]).await.expect("set");

        end_call(&mut first).await;
        let mut reader = HostState::new(Arc::clone(&first.env), 1 << 20);
        assert_eq!(reader.kv_get("first".to_string()).await.expect("get"), Some(vec![1]));
        assert_eq!(reader.kv_get("second".to_string()).await.expect("get"), None, "still running, not durable");

        end_call(&mut second).await;
        assert_eq!(reader.kv_get("second".to_string()).await.expect("get"), Some(vec![2]));
    }

    /// One channel with one programme for target "tv"; target "slow" never answers.
    struct FakeGuide;

    impl crate::guide::PluginGuide for FakeGuide {
        fn programmes(&self, target: String, ids: Vec<String>, from: i64, _to: i64) -> crate::guide::GuideFuture {
            Box::pin(async move {
                match target.as_str() {
                    "tv" => Ok(ids
                        .iter()
                        .map(|id| {
                            let mut programme = shared::model::EpgProgramme::new(from, from + 10, "".into());
                            programme.title = Some(id.as_str().into());
                            vec![programme]
                        })
                        .collect()),
                    "slow" => std::future::pending().await,
                    _ => Err(crate::guide::PluginGuideError::UnknownTarget(target)),
                }
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn guide_programmes_checks_the_plugin_and_answers_from_the_stored_guide() {
        use host_v1_4::Host as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let writer = Capabilities { playlist_write: true, ..Capabilities::default() };
        let state = |capabilities, guide: bool| {
            let mut services = PluginServices::new(reqwest::Client::new(), dir.path().to_path_buf());
            if guide {
                services = services.with_guide(Arc::new(FakeGuide));
            }
            let hooks = Arc::from(vec![PluginHook::ManagedChannels]);
            let env = Shared::new(services)
                .env_for(&Arc::from("sports"), capabilities, hooks, Arc::from("{}"), Arc::from([]))
                .expect("env");
            HostState::new(env, 1 << 20)
        };
        let ids = || vec!["one".to_string(), "two".to_string()];

        let rows = state(writer, true).guide_programmes("tv".to_string(), ids(), 5, 50).await.expect("guide");
        let rows: Vec<(u32, i64, &str)> = rows.iter().map(|row| (row.channel, row.start, row.title.as_str())).collect();
        assert_eq!(rows, [(0, 5, "one"), (1, 5, "two")]);

        for (capabilities, guide, target, error) in [
            (Capabilities::default(), true, "tv", "forbidden"),
            (writer, false, "tv", "unavailable"),
            (writer, true, "slow", "unavailable"),
            (writer, true, "other", "unknown-target:other"),
        ] {
            let answer = state(capabilities, guide).guide_programmes(target.to_string(), ids(), 5, 50).await;
            assert_eq!(answer.expect_err("refused"), error);
        }
    }

    /// A job bridge that remembers what the guest asked for and answers from a script.
    #[derive(Default)]
    struct FakeJobs {
        enqueued: std::sync::Mutex<Vec<crate::jobs::PluginJobRequest>>,
        enqueue_result: std::sync::Mutex<Option<Result<String, crate::jobs::PluginJobError>>>,
        status_of: std::sync::Mutex<Vec<(String, String)>>,
        job: std::sync::Mutex<Option<shared::model::JobDto>>,
        cancel_result: std::sync::Mutex<Option<Result<(), crate::jobs::PluginJobError>>>,
    }

    impl crate::jobs::PluginJobs for FakeJobs {
        fn enqueue(&self, request: crate::jobs::PluginJobRequest) -> Result<String, crate::jobs::PluginJobError> {
            self.enqueued.lock().unwrap().push(request);
            self.enqueue_result.lock().unwrap().clone().unwrap_or_else(|| Ok("job-1".to_string()))
        }

        fn status(&self, plugin_id: &str, lane: &str, _id: &str) -> Option<shared::model::JobDto> {
            self.status_of.lock().unwrap().push((plugin_id.to_string(), lane.to_string()));
            self.job.lock().unwrap().clone()
        }

        fn cancel(&self, _plugin_id: &str, _lane: &str, _id: &str) -> Result<(), crate::jobs::PluginJobError> {
            self.cancel_result.lock().unwrap().clone().unwrap_or(Ok(()))
        }
    }

    fn job_env(
        dir: &Path,
        capabilities: Capabilities,
        hooks: Vec<PluginHook>,
        jobs: Option<Arc<FakeJobs>>,
    ) -> Arc<PluginEnv> {
        let mut services = PluginServices::new(reqwest::Client::new(), dir.to_path_buf());
        if let Some(jobs) = jobs {
            services = services.with_jobs(jobs);
        }
        Shared::new(services)
            .env_for(&Arc::from("sports"), capabilities, Arc::from(hooks), Arc::from("{}"), Arc::from([]))
            .expect("env")
    }

    fn finished_job() -> shared::model::JobDto {
        use shared::model::{JobDto, JobPriority, JobSourceDto, JobSourceKind, JobState};
        JobDto {
            id: "job-1".to_string(),
            lane: shared::model::JOB_LANE_IMDB_RATINGS_UPDATE.to_string(),
            state: JobState::Succeeded,
            source: JobSourceDto::with_id(JobSourceKind::Plugin, "sports"),
            priority: JobPriority::Normal,
            summary: "IMDb ratings update".to_string(),
            resources: Vec::new(),
            exclusive: true,
            position: None,
            queued_at: 0,
            started_at: Some(1),
            finished_at: Some(2),
            expires_at: None,
            wait_ms: Some(1),
            run_ms: Some(1),
            cancel_requested: false,
            cancellable: false,
            merged_requests: 0,
            requested_by: Vec::new(),
            attempt: 1,
            retry_at: None,
            timed_out: false,
            retries_exhausted: false,
            retryable: false,
            progress: None,
            error: None,
            result: Some(serde_json::json!({ "rows": 3 })),
        }
    }

    #[tokio::test]
    async fn enqueue_job_passes_the_plugin_and_the_checked_args_to_the_queue() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jobs = Arc::new(FakeJobs::default());
        let capabilities = Capabilities { system_jobs: true, ..Capabilities::default() };
        let mut state = HostState::new(
            job_env(dir.path(), capabilities, vec![PluginHook::ManagedChannels], Some(Arc::clone(&jobs))),
            1 << 20,
        );
        assert_eq!(
            state.enqueue_job("imdb_ratings_update".to_string(), "{}".to_string()).await,
            Ok("job-1".to_string())
        );
        let sent = jobs.enqueued.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(&*sent[0].plugin_id, "sports");
        assert_eq!(sent[0].lane, "imdb_ratings_update");
    }

    #[tokio::test]
    async fn enqueue_job_commits_the_calls_kv_writes_before_the_job_can_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jobs = Arc::new(FakeJobs::default());
        let capabilities = Capabilities { system_jobs: true, storage: true, ..Capabilities::default() };
        let env = job_env(dir.path(), capabilities, vec![PluginHook::ManagedChannels], Some(jobs));
        assert_eq!(env.kv_generation.load(std::sync::atomic::Ordering::Relaxed), 0);
        let mut state = HostState::new(Arc::clone(&env), 1 << 20);
        state.kv_set("matches".to_string(), vec![7]).await.expect("set");
        state.enqueue_job("imdb_ratings_update".to_string(), "{}".to_string()).await.expect("queued");
        assert_eq!(
            env.kv_generation.load(std::sync::atomic::Ordering::Relaxed),
            1,
            "committed writes via enqueue_job must bump kv_generation immediately"
        );
        let mut reader = HostState::new(env, 1 << 20);
        assert_eq!(reader.kv_get("matches".to_string()).await.expect("get"), Some(vec![7]), "durable for the job");
    }

    #[tokio::test]
    async fn enqueue_job_checks_before_it_reaches_the_queue_and_maps_the_queues_errors() {
        use crate::jobs::PluginJobError;
        let dir = tempfile::tempdir().expect("tempdir");
        let hooks = vec![PluginHook::ManagedChannels];

        // No capability, no hook (a candidate init), unknown lane: refused without calling the queue.
        let jobs = Arc::new(FakeJobs::default());
        let mut no_capability = HostState::new(
            job_env(dir.path(), Capabilities::default(), hooks.clone(), Some(Arc::clone(&jobs))),
            1 << 20,
        );
        assert_eq!(
            no_capability.enqueue_job("geoip_update".to_string(), "{}".to_string()).await,
            Err("forbidden".to_string())
        );
        let capabilities = Capabilities { system_jobs: true, ..Capabilities::default() };
        let mut candidate =
            HostState::new(job_env(dir.path(), capabilities, Vec::new(), Some(Arc::clone(&jobs))), 1 << 20);
        assert_eq!(
            candidate.enqueue_job("geoip_update".to_string(), "{}".to_string()).await,
            Err("forbidden".to_string())
        );
        let mut state =
            HostState::new(job_env(dir.path(), capabilities, hooks.clone(), Some(Arc::clone(&jobs))), 1 << 20);
        assert_eq!(state.enqueue_job("nope".to_string(), "{}".to_string()).await, Err("unknown-lane:nope".to_string()));
        assert!(jobs.enqueued.lock().unwrap().is_empty());

        // The queue's own refusals reach the guest as their wire strings.
        for (error, wire) in [
            (PluginJobError::QueueFull, "queue-full"),
            (PluginJobError::SourceLimit, "source-limit"),
            (PluginJobError::Unavailable, "unavailable"),
        ] {
            *jobs.enqueue_result.lock().unwrap() = Some(Err(error));
            assert_eq!(state.enqueue_job("geoip_update".to_string(), "{}".to_string()).await, Err(wire.to_string()));
        }

        // No queue at all (CLI mode).
        let mut no_queue = HostState::new(job_env(dir.path(), capabilities, hooks, None), 1 << 20);
        assert_eq!(
            no_queue.enqueue_job("geoip_update".to_string(), "{}".to_string()).await,
            Err("unavailable".to_string())
        );
    }

    #[tokio::test]
    async fn job_status_and_cancel_ask_the_queue_as_this_plugin() {
        use crate::jobs::PluginJobError;
        let dir = tempfile::tempdir().expect("tempdir");
        let jobs = Arc::new(FakeJobs::default());
        let mut state = HostState::new(
            job_env(dir.path(), Capabilities::default(), vec![PluginHook::ManagedChannels], Some(Arc::clone(&jobs))),
            1 << 20,
        );
        assert!(state.job_status("imdb_ratings_update".to_string(), "job-1".to_string()).await.is_none());
        *jobs.job.lock().unwrap() = Some(finished_job());
        let info = state.job_status("imdb_ratings_update".to_string(), "job-1".to_string()).await.expect("known job");
        assert_eq!((info.state.as_str(), info.id.as_str()), ("succeeded", "job-1"));
        assert_eq!(info.result_json.as_deref(), Some(r#"{"rows":3}"#));
        assert_eq!(jobs.status_of.lock().unwrap()[1], ("sports".to_string(), "imdb_ratings_update".to_string()));

        assert_eq!(state.cancel_job("imdb_ratings_update".to_string(), "job-1".to_string()).await, Ok(()));
        *jobs.cancel_result.lock().unwrap() = Some(Err(PluginJobError::NotCancellable));
        assert_eq!(
            state.cancel_job("imdb_ratings_update".to_string(), "job-1".to_string()).await,
            Err("not-cancellable".to_string())
        );

        let mut no_queue = HostState::new(
            job_env(dir.path(), Capabilities::default(), vec![PluginHook::ManagedChannels], None),
            1 << 20,
        );
        assert!(no_queue.job_status("geoip_update".to_string(), "x".to_string()).await.is_none());
        assert_eq!(
            no_queue.cancel_job("geoip_update".to_string(), "x".to_string()).await,
            Err("unavailable".to_string())
        );
    }
}
