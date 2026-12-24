//! The one place that touches the host imports: wasm imports on `wasm32`, the
//! [`mock`](crate::mock) host everywhere else.

#[cfg(target_arch = "wasm32")]
mod imp {
    use crate::bindings::tuliprox::plugin::{host, types::LogLevel};

    pub(crate) fn log(level: LogLevel, msg: &str) { host::log(level, msg); }
    pub(crate) fn kv_get(key: &str) -> Result<Option<Vec<u8>>, host::KvError> { host::kv_get(key) }
    pub(crate) fn kv_set(key: &str, value: &[u8]) -> Result<(), host::KvError> { host::kv_set(key, value) }
    pub(crate) fn kv_delete(key: &str) -> Result<(), host::KvError> { host::kv_delete(key) }
    pub(crate) fn get_config() -> String { host::get_config() }
    pub(crate) fn now_unix() -> i64 { host::now_unix() }
    pub(crate) fn cache_image(url: &str) -> Result<String, String> { host::cache_image(url) }
    pub(crate) fn cache_image_with_headers(url: &str, headers: &[(String, String)]) -> Result<String, String> {
        crate::bindings::tuliprox::plugin::host_v1_1::cache_image_with_headers(url, headers)
    }
    pub(crate) fn request_playlist_update(targets: &[String]) -> Result<String, String> {
        crate::bindings::tuliprox::plugin::host_v1_2::request_playlist_update(targets)
    }
    pub(crate) fn enqueue_job(lane: &str, args: &str) -> Result<String, String> {
        crate::bindings::tuliprox::plugin::host_v1_3::enqueue_job(lane, args)
    }
    pub(crate) fn job_status(lane: &str, id: &str) -> Option<crate::jobs::JobInfo> {
        crate::bindings::tuliprox::plugin::host_v1_3::job_status(lane, id).map(Into::into)
    }
    pub(crate) fn cancel_job(lane: &str, id: &str) -> Result<(), String> {
        crate::bindings::tuliprox::plugin::host_v1_3::cancel_job(lane, id)
    }
    pub(crate) fn guide_programmes(
        target: &str,
        channel_ids: &[String],
        from: i64,
        to: i64,
    ) -> Result<Vec<crate::guide::GuideProgramme>, String> {
        crate::bindings::tuliprox::plugin::host_v1_4::guide_programmes(target, channel_ids, from, to)
    }
    pub(crate) fn run_process(
        program: &str,
        args: &[String],
        env: &[(String, String)],
        stdin: &[u8],
        timeout_secs: u32,
    ) -> Result<host::ProcessOutput, String> {
        host::run_process(program, args, env, stdin, timeout_secs)
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use crate::{
        bindings::tuliprox::plugin::{host, types::LogLevel},
        mock,
    };

    pub(crate) fn log(level: LogLevel, msg: &str) { mock::record_log(level, msg); }
    pub(crate) fn kv_get(key: &str) -> Result<Option<Vec<u8>>, host::KvError> { mock::kv_get(key) }
    pub(crate) fn kv_set(key: &str, value: &[u8]) -> Result<(), host::KvError> { mock::kv_set(key, value) }
    pub(crate) fn kv_delete(key: &str) -> Result<(), host::KvError> { mock::kv_delete(key) }
    pub(crate) fn get_config() -> String { mock::config() }
    pub(crate) fn now_unix() -> i64 { mock::now_unix() }
    pub(crate) fn cache_image(url: &str) -> Result<String, String> { mock::cache_image(url) }
    pub(crate) fn cache_image_with_headers(url: &str, headers: &[(String, String)]) -> Result<String, String> {
        mock::cache_image_with_headers(url, headers)
    }
    pub(crate) fn request_playlist_update(targets: &[String]) -> Result<String, String> {
        mock::request_playlist_update(targets)
    }
    pub(crate) fn enqueue_job(lane: &str, args: &str) -> Result<String, String> { mock::enqueue_job(lane, args) }
    pub(crate) fn job_status(lane: &str, id: &str) -> Option<crate::jobs::JobInfo> { mock::job_status(lane, id) }
    pub(crate) fn cancel_job(lane: &str, id: &str) -> Result<(), String> { mock::cancel_job(lane, id) }
    pub(crate) fn guide_programmes(
        target: &str,
        channel_ids: &[String],
        from: i64,
        to: i64,
    ) -> Result<Vec<crate::guide::GuideProgramme>, String> {
        mock::guide_programmes(target, channel_ids, from, to)
    }
    pub(crate) fn run_process(
        program: &str,
        args: &[String],
        env: &[(String, String)],
        stdin: &[u8],
        timeout_secs: u32,
    ) -> Result<host::ProcessOutput, String> {
        mock::run_process(program, args, env, stdin, timeout_secs)
    }
}

pub(crate) use imp::*;
