//! The mock host: in-memory fakes for everything the plugin imports, used
//! automatically on every target but `wasm32`.
//!
//! State is thread-local, so parallel tests do not see each other. Start each
//! test with [`reset`].
//!
//! ```
//! use tuliprox_plugin_sdk::{clock, kv, mock};
//!
//! mock::reset();
//! mock::set_now(100);
//! kv::set_str("greeting", "hi").unwrap();
//! assert_eq!(clock::now_unix(), 100);
//! assert_eq!(kv::get_str("greeting").unwrap().as_deref(), Some("hi"));
//! ```

use crate::{
    bindings::tuliprox::plugin::{
        host::{KvError, ProcessOutput},
        types::LogLevel,
    },
    http::{Error as HttpError, Method, Request, Response},
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
};

/// The host's KV limits (`backend/plugins` `kv.rs`).
pub const MAX_KEY_BYTES: usize = 1024;
pub const MAX_VALUE_BYTES: usize = 1 << 20;
pub const MAX_TOTAL_BYTES: usize = 50 << 20;

/// One `host::log` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub level: LogLevel,
    pub message: String,
}

struct Host {
    logs: Vec<LogLine>,
    kv: BTreeMap<String, Vec<u8>>,
    kv_unavailable: Option<String>,
    config: String,
    now: i64,
    images: BTreeMap<String, Result<String, String>>,
    cached: Vec<String>,
    cached_headers: Vec<(String, Vec<(String, String)>)>,
    http_queue: BTreeMap<(String, String), VecDeque<Result<Response, HttpError>>>,
    http_log: Vec<Request>,
    process_queue: BTreeMap<String, VecDeque<Result<ProcessOutput, String>>>,
    process_log: Vec<ProcessRun>,
    playlist_requests: Vec<Vec<String>>,
    playlist_result: Option<Result<String, String>>,
    /// `(target, channel id, programme)` rows of the stored guides.
    guide: Vec<(String, String, crate::guide::GuideProgramme)>,
    job_requests: Vec<JobRequest>,
    job_results: BTreeMap<String, Result<String, String>>,
    jobs: BTreeMap<(String, String), crate::jobs::JobInfo>,
    cancelled_jobs: Vec<(String, String)>,
}

/// One `host-v1-3::enqueue-job` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRequest {
    pub lane: String,
    /// The JSON arguments as sent.
    pub args: String,
}

/// One `host::run-process` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRun {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<u8>,
    pub timeout_secs: u32,
}

impl Host {
    fn new() -> Self {
        Self {
            logs: Vec::new(),
            kv: BTreeMap::new(),
            kv_unavailable: None,
            config: "{}".to_string(),
            now: 0,
            images: BTreeMap::new(),
            cached: Vec::new(),
            cached_headers: Vec::new(),
            http_queue: BTreeMap::new(),
            http_log: Vec::new(),
            process_queue: BTreeMap::new(),
            process_log: Vec::new(),
            playlist_requests: Vec::new(),
            playlist_result: None,
            guide: Vec::new(),
            job_requests: Vec::new(),
            job_results: BTreeMap::new(),
            jobs: BTreeMap::new(),
            cancelled_jobs: Vec::new(),
        }
    }
}

thread_local! {
    static HOST: RefCell<Host> = RefCell::new(Host::new());
}

fn with<T>(f: impl FnOnce(&mut Host) -> T) -> T { HOST.with(|host| f(&mut host.borrow_mut())) }

/// Forgets everything: logs, KV, config (`{}`), clock (0), images, HTTP.
pub fn reset() { with(|host| *host = Host::new()); }

/// The settings JSON `host::get-config` returns.
pub fn set_config(json: &str) { with(|host| host.config = json.to_string()); }

/// Freezes the host clock at `unix` seconds.
pub fn set_now(unix: i64) { with(|host| host.now = unix); }

/// Moves the host clock forward.
pub fn advance(secs: i64) { with(|host| host.now += secs); }

/// Makes every KV call fail with `unavailable(msg)`.
pub fn set_kv_unavailable(msg: &str) { with(|host| host.kv_unavailable = Some(msg.to_string())); }

/// Every KV entry, by key.
#[must_use]
pub fn kv_snapshot() -> BTreeMap<String, Vec<u8>> { with(|host| host.kv.clone()) }

/// Every `host::log` call so far.
#[must_use]
pub fn logs() -> Vec<LogLine> { with(|host| host.logs.clone()) }

/// What `host::cache-image(url)` returns for `url`. The default is
/// `Ok("/mock-cache/<url>")`.
pub fn set_cached_image(url: &str, result: Result<&str, &str>) {
    with(|host| {
        host.images.insert(url.to_string(), result.map(str::to_string).map_err(str::to_string));
    });
}

/// The URLs passed to `host::cache-image`, in call order.
#[must_use]
pub fn cached_images() -> Vec<String> { with(|host| host.cached.clone()) }

/// The URLs and headers passed to `host-v1-1::cache-image-with-headers`, in call order.
#[must_use]
pub fn cached_images_with_headers() -> Vec<(String, Vec<(String, String)>)> { with(|host| host.cached_headers.clone()) }

/// Queues the next response for `method url` (first in, first out).
pub fn http_respond(method: Method, url: &str, status: u16, body: impl Into<Vec<u8>>) {
    queue_http(method, url, Ok(Response::new(status, Vec::new(), body.into())));
}

/// Queues a response with headers.
pub fn http_respond_with(method: Method, url: &str, response: Response) { queue_http(method, url, Ok(response)); }

/// Queues a transport failure (connection refused, timeout) for `method url`.
pub fn http_fail(method: Method, url: &str, message: &str) {
    queue_http(method, url, Err(HttpError::Transport(message.to_string())));
}

fn queue_http(method: Method, url: &str, outcome: Result<Response, HttpError>) {
    with(|host| host.http_queue.entry((method.as_str().to_string(), url.to_string())).or_default().push_back(outcome));
}

/// Queues the next result of running `program` (first in, first out). Without one the call
/// fails with `mock: no result queued for <program>`.
pub fn process_respond(program: &str, result: Result<crate::process::Output, &str>) {
    let result = result
        .map(|output| ProcessOutput { status: output.status, stdout: output.stdout, stderr: output.stderr })
        .map_err(str::to_string);
    with(|host| host.process_queue.entry(program.to_string()).or_default().push_back(result));
}

/// Every program run through [`crate::process`], in call order.
#[must_use]
pub fn process_runs() -> Vec<ProcessRun> { with(|host| host.process_log.clone()) }

/// Every request sent through [`crate::http`], in call order.
#[must_use]
pub fn http_requests() -> Vec<Request> { with(|host| host.http_log.clone()) }

/// Sets the result of the next and every later `host-v1-2::request-playlist-update`.
/// Without one the call succeeds with `mock-run-<n>`.
pub fn set_playlist_update_result(result: Result<&str, &str>) {
    with(|host| host.playlist_result = Some(result.map(str::to_string).map_err(str::to_string)));
}

/// The target lists passed to `host-v1-2::request-playlist-update`, in call order.
#[must_use]
pub fn playlist_update_requests() -> Vec<Vec<String>> { with(|host| host.playlist_requests.clone()) }

/// Stores one programme in the guide of `target`. A target without programmes answers `unavailable`.
pub fn add_guide_programme(target: &str, channel_id: &str, start: i64, stop: i64, title: &str) {
    let programme = crate::guide::GuideProgramme {
        channel: 0,
        start,
        stop,
        title: title.to_string(),
        sub_title: None,
        is_live: false,
        previously_shown: false,
    };
    set_guide_programme(target, channel_id, programme);
}

/// [`add_guide_programme`] with every field; the channel position is set by the read.
pub fn set_guide_programme(target: &str, channel_id: &str, programme: crate::guide::GuideProgramme) {
    with(|host| host.guide.push((target.to_string(), channel_id.to_string(), programme)));
}

pub(crate) fn guide_programmes(
    target: &str,
    channel_ids: &[String],
    from: i64,
    to: i64,
) -> Result<Vec<crate::guide::GuideProgramme>, String> {
    if channel_ids.len() > 200 || channel_ids.iter().any(|id| id.len() > 256) {
        return Err("invalid-args:at most 200 channel ids of 256 bytes".to_string());
    }
    if to <= from || to.saturating_sub(from) > 14 * 24 * 60 * 60 {
        return Err("invalid-args:the time range must be positive and at most 14 days".to_string());
    }
    with(|host| {
        if !host.guide.iter().any(|(name, ..)| name == target) {
            return Err("unavailable".to_string());
        }
        // The exact channel id wins; without one, the first id in key order
        // that differs only in ASCII case (as in the real host).
        let mut keys: Vec<&str> = Vec::new();
        for (name, channel, _) in &host.guide {
            if name == target && !keys.contains(&channel.as_str()) {
                keys.push(channel);
            }
        }
        keys.sort_unstable();
        let mut found = Vec::new();
        for (position, id) in (0u32..).zip(channel_ids) {
            let chosen = if keys.contains(&id.as_str()) {
                Some(id.as_str())
            } else {
                keys.iter().copied().find(|key| key.eq_ignore_ascii_case(id))
            };
            let mut rows: Vec<_> = host
                .guide
                .iter()
                .filter(|(name, channel, row)| {
                    name == target && Some(channel.as_str()) == chosen && row.stop > from && row.start < to
                })
                .map(|(_, _, row)| crate::guide::GuideProgramme { channel: position, ..row.clone() })
                .collect();
            rows.sort_by_key(|row| row.start);
            found.extend(rows);
        }
        found.truncate(5000);
        Ok(found)
    })
}

/// Sets the result of every later `host-v1-3::enqueue-job` for `lane`.
/// Without one the call succeeds with `mock-job-<n>`, and the job reads back as `queued`.
pub fn set_enqueue_result(lane: &str, result: Result<&str, &str>) {
    with(|host| host.job_results.insert(lane.to_string(), result.map(str::to_string).map_err(str::to_string)));
}

/// Every `host-v1-3::enqueue-job` call, in call order.
#[must_use]
pub fn job_requests() -> Vec<JobRequest> { with(|host| host.job_requests.clone()) }

/// What `host-v1-3::job-status` answers for this job.
pub fn set_job(info: crate::jobs::JobInfo) {
    with(|host| host.jobs.insert((info.lane.clone(), info.id.clone()), info));
}

/// Every `(lane, id)` passed to `host-v1-3::cancel-job`, in call order.
#[must_use]
pub fn cancelled_jobs() -> Vec<(String, String)> { with(|host| host.cancelled_jobs.clone()) }

pub(crate) fn enqueue_job(lane: &str, args: &str) -> Result<String, String> {
    with(|host| {
        host.job_requests.push(JobRequest { lane: lane.to_string(), args: args.to_string() });
        let result =
            host.job_results.get(lane).cloned().unwrap_or_else(|| Ok(format!("mock-job-{}", host.job_requests.len())));
        if let Ok(id) = &result {
            host.jobs.entry((lane.to_string(), id.clone())).or_insert_with(|| crate::jobs::JobInfo {
                id: id.clone(),
                lane: lane.to_string(),
                state: crate::jobs::JobState::Queued,
                summary: String::new(),
                position: Some(1),
                error: None,
                result: None,
            });
        }
        result
    })
}

pub(crate) fn job_status(lane: &str, id: &str) -> Option<crate::jobs::JobInfo> {
    with(|host| host.jobs.get(&(lane.to_string(), id.to_string())).cloned())
}

pub(crate) fn cancel_job(lane: &str, id: &str) -> Result<(), String> {
    with(|host| {
        host.cancelled_jobs.push((lane.to_string(), id.to_string()));
        let Some(job) = host.jobs.get_mut(&(lane.to_string(), id.to_string())) else {
            return Err("not-found".to_string());
        };
        if job.state.is_terminal() {
            return Err("finished".to_string());
        }
        job.state = crate::jobs::JobState::Cancelled;
        Ok(())
    })
}

pub(crate) fn record_log(level: LogLevel, message: &str) {
    with(|host| host.logs.push(LogLine { level, message: message.to_string() }));
}

fn kv_available(host: &Host) -> Result<(), KvError> {
    host.kv_unavailable.as_ref().map_or(Ok(()), |msg| Err(KvError::Unavailable(msg.clone())))
}

pub(crate) fn kv_get(key: &str) -> Result<Option<Vec<u8>>, KvError> {
    with(|host| {
        kv_available(host)?;
        Ok(host.kv.get(key).cloned())
    })
}

pub(crate) fn kv_set(key: &str, value: &[u8]) -> Result<(), KvError> {
    with(|host| {
        kv_available(host)?;
        if key.len() > MAX_KEY_BYTES {
            return Err(KvError::KeyTooLarge);
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(KvError::ValueTooLarge);
        }
        let others: usize = host.kv.iter().filter(|(k, _)| k.as_str() != key).map(|(k, v)| k.len() + v.len()).sum();
        if others + key.len() + value.len() > MAX_TOTAL_BYTES {
            return Err(KvError::QuotaExceeded);
        }
        host.kv.insert(key.to_string(), value.to_vec());
        Ok(())
    })
}

pub(crate) fn kv_delete(key: &str) -> Result<(), KvError> {
    with(|host| {
        kv_available(host)?;
        host.kv.remove(key);
        Ok(())
    })
}

pub(crate) fn config() -> String { with(|host| host.config.clone()) }

pub(crate) fn now_unix() -> i64 { with(|host| host.now) }

pub(crate) fn cache_image(url: &str) -> Result<String, String> {
    with(|host| {
        host.cached.push(url.to_string());
        host.images.get(url).cloned().unwrap_or_else(|| Ok(format!("/mock-cache/{url}")))
    })
}

pub(crate) fn cache_image_with_headers(url: &str, headers: &[(String, String)]) -> Result<String, String> {
    with(|host| {
        host.cached.push(url.to_string());
        host.cached_headers.push((url.to_string(), headers.to_vec()));
        host.images.get(url).cloned().unwrap_or_else(|| Ok(format!("/mock-cache/{url}")))
    })
}

pub(crate) fn request_playlist_update(targets: &[String]) -> Result<String, String> {
    with(|host| {
        host.playlist_requests.push(targets.to_vec());
        host.playlist_result.clone().unwrap_or_else(|| Ok(format!("mock-run-{}", host.playlist_requests.len())))
    })
}

pub(crate) fn run_process(
    program: &str,
    args: &[String],
    env: &[(String, String)],
    stdin: &[u8],
    timeout_secs: u32,
) -> Result<ProcessOutput, String> {
    with(|host| {
        host.process_log.push(ProcessRun {
            program: program.to_string(),
            args: args.to_vec(),
            env: env.to_vec(),
            stdin: stdin.to_vec(),
            timeout_secs,
        });
        host.process_queue
            .get_mut(program)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| Err(format!("mock: no result queued for {program}")))
    })
}

pub(crate) fn http_send(request: &Request) -> Result<Response, HttpError> {
    with(|host| {
        host.http_log.push(request.clone());
        let key = (request.method().as_str().to_string(), request.url().to_string());
        host.http_queue
            .get_mut(&key)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| Err(HttpError::Transport(format!("mock: no response queued for {} {}", key.0, key.1))))
    })
}
