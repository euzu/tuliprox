//! Forwarding of Subsonic scrobbles to `ListenBrainz` and `Last.fm`.
//!
//! The hook runs synchronously in the request path: it resolves the
//! track from the current index snapshot and hands one job to the
//! bounded channel of each provider without ever blocking. One
//! worker task per provider owns its network calls, so a slow
//! service cannot stall the other provider or a scrobble request,
//! and retries never sleep in front of fresh jobs: a failed
//! submission waits in its provider delay heap until its backoff
//! expires. Retry state is per provider: a provider that already
//! succeeded or failed terminally for a job is never called again
//! for that job.
//!
//! Invariant: credentials come from the user state store at send
//! time and never reach a log line, an error message, or this
//! module's debug output.

use crate::{
    api::model::{ScrobbleEvent, ScrobbleHook, SubsonicUserState},
    model::{AppConfig, HttpClients},
};
use md5::Digest;
use serde_json::{json, Value};
use std::{
    collections::BinaryHeap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tuliprox_library::library::{music_index::MusicIndexHolder, MusicIndex};

/// Base URL of the `Last.fm` API. The admin connect flow and the worker
/// share it; tests point both at a local server instead.
pub const LASTFM_API_BASE_URL: &str = "https://ws.audioscrobbler.com/2.0/";

/// Jobs one provider channel holds before the hook starts dropping
/// scrobbles for that provider.
pub const SCROBBLE_CHANNEL_CAPACITY: usize = 1000;

/// Per-request timeout for every outgoing scrobble call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Total sends of one submission, first try included.
const MAX_ATTEMPTS: u32 = 5;

/// `Last.fm` accepts scrobbles of tracks longer than this many seconds.
const LASTFM_MIN_DURATION_SECS: u32 = 30;

/// Whether one report may go to `Last.fm`: now-playing notes always
/// pass, submissions only above the duration threshold (unknown
/// duration passes). Admission and the worker share this predicate,
/// so a job the worker would drop never fills the channel.
pub(crate) fn lastfm_long_enough(submission: bool, duration_secs: Option<u32>) -> bool {
    !submission || duration_secs.is_none_or(|secs| secs > LASTFM_MIN_DURATION_SECS)
}

/// `Last.fm` body error for an invalid session key.
const LASTFM_ERROR_INVALID_SESSION: i64 = 9;

/// `Last.fm` body error for rate limiting. It arrives with HTTP 200,
/// so the body code is the only signal.
const LASTFM_ERROR_RATE_LIMIT: i64 = 29;

/// `Last.fm` body error for the service being offline.
const LASTFM_ERROR_OFFLINE: i64 = 11;

/// `Last.fm` body error for a temporary server failure.
const LASTFM_ERROR_TEMPORARY: i64 = 16;

/// One resolved scrobble, ready to send. Resolution happens in the
/// hook so the worker never touches the index.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrobbleJob {
    pub key: String,
    pub username: String,
    pub epoch: u64,
    pub submission: bool,
    pub played_at_ms: i64,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub track_number: Option<u32>,
    pub duration_secs: Option<u32>,
    pub recording_mbid: Option<String>,
    pub release_mbid: Option<String>,
    pub artist_mbids: Vec<String>,
    /// `ListenBrainz` connection generation captured at enqueue.
    pub listenbrainz_connection_id: u64,
    /// `Last.fm` connection generation captured at enqueue.
    pub lastfm_connection_id: u64,
}

/// Resolves the track metadata of one event from the index snapshot.
/// Returns None for a track that left the index or has no artist.
fn resolve_job(index: &MusicIndex, event: &ScrobbleEvent, connection_ids: (u64, u64)) -> Option<ScrobbleJob> {
    let track = index.track(&event.track_id)?;
    let artist_name = |id: usize| index.artists().get(id).map(|artist| artist.name.to_string());
    let artist = track.artist_ids.first().and_then(|id| artist_name(*id))?;
    if artist.is_empty() {
        return None;
    }
    let album = index.albums().get(track.album_id);
    let artist_mbids = track
        .artist_ids
        .iter()
        .filter_map(|id| index.artists().get(*id))
        .filter_map(|artist| artist.mb_artist_id.as_deref())
        .filter(|mbid| !mbid.is_empty())
        .map(ToString::to_string)
        .collect();
    Some(ScrobbleJob {
        key: event.key.clone(),
        username: event.username.clone(),
        epoch: event.epoch,
        submission: event.submission,
        played_at_ms: event.played_at_ms,
        artist,
        title: track.title.to_string(),
        album: album.map(|album| album.name.to_string()).filter(|name| !name.is_empty()),
        album_artist: album.and_then(|album| artist_name(album.album_artist_id)).filter(|name| !name.is_empty()),
        track_number: track.track_number,
        duration_secs: track.duration_secs,
        recording_mbid: track.mb_recording_id.as_deref().map(ToString::to_string).filter(|mbid| !mbid.is_empty()),
        release_mbid: album
            .and_then(|album| album.mb_album_id.as_deref())
            .map(ToString::to_string)
            .filter(|mbid| !mbid.is_empty()),
        artist_mbids,
        listenbrainz_connection_id: connection_ids.0,
        lastfm_connection_id: connection_ids.1,
    })
}

/// The two provider queues a forwarder hands jobs to. Each queue
/// holds up to the configured capacity and drains in its own worker,
/// so one stalled provider cannot drop the other provider's jobs.
pub struct ScrobbleChannels {
    pub listenbrainz: mpsc::Receiver<ScrobbleJob>,
    pub lastfm: mpsc::Receiver<ScrobbleJob>,
}

/// The scrobble hook. `on_scrobble` only resolves metadata and does a
/// `try_send` per provider channel; a full channel drops the job for
/// that provider and counts the drop.
pub struct ScrobbleForwarder {
    listenbrainz_tx: mpsc::Sender<ScrobbleJob>,
    lastfm_tx: mpsc::Sender<ScrobbleJob>,
    index: Arc<MusicIndexHolder>,
    app_config: Option<Arc<AppConfig>>,
    users: Option<Arc<SubsonicUserState>>,
    dropped: AtomicU64,
    last_drop_warn_ms: AtomicU64,
}

impl ScrobbleForwarder {
    /// A forwarder on one channel of the given capacity per provider,
    /// plus the receivers the workers drain. Without config and user
    /// state the hook queues for both providers; the production
    /// wiring uses `with_state`, which gates the enqueue.
    pub fn with_capacity(index: Arc<MusicIndexHolder>, capacity: usize) -> (Arc<Self>, ScrobbleChannels) {
        Self::build(index, capacity, None, None)
    }

    /// A forwarder that checks the provider switch and the stored
    /// connection before enqueueing, and captures the connection
    /// generation into each job.
    pub fn with_state(
        index: Arc<MusicIndexHolder>,
        capacity: usize,
        app_config: Arc<AppConfig>,
        users: Arc<SubsonicUserState>,
    ) -> (Arc<Self>, ScrobbleChannels) {
        Self::build(index, capacity, Some(app_config), Some(users))
    }

    fn build(
        index: Arc<MusicIndexHolder>,
        capacity: usize,
        app_config: Option<Arc<AppConfig>>,
        users: Option<Arc<SubsonicUserState>>,
    ) -> (Arc<Self>, ScrobbleChannels) {
        let (listenbrainz_tx, listenbrainz) = mpsc::channel(capacity);
        let (lastfm_tx, lastfm) = mpsc::channel(capacity);
        (
            Arc::new(Self {
                listenbrainz_tx,
                lastfm_tx,
                index,
                app_config,
                users,
                dropped: AtomicU64::new(0),
                last_drop_warn_ms: AtomicU64::new(0),
            }),
            ScrobbleChannels { listenbrainz, lastfm },
        )
    }

    /// The provider switches of the loaded config, in
    /// `ListenBrainz`, `Last.fm` order.
    fn provider_enabled(&self) -> (bool, bool) {
        let Some(app_config) = &self.app_config else { return (true, true) };
        let loaded = app_config.config.load();
        let scrobbling = loaded
            .subsonic
            .as_ref()
            .map_or_else(crate::model::ScrobblingConfig::default, |subsonic| subsonic.scrobbling.clone());
        (scrobbling.listenbrainz.enabled, scrobbling.lastfm.enabled)
    }

    /// Jobs dropped because the channel was full.
    pub fn dropped(&self) -> u64 { self.dropped.load(Ordering::SeqCst) }

    fn note_drop(&self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
        let now = u64::try_from(now_ms()).unwrap_or(0);
        let last = self.last_drop_warn_ms.load(Ordering::SeqCst);
        if now.saturating_sub(last) >= 60_000
            && self.last_drop_warn_ms.compare_exchange(last, now, Ordering::SeqCst, Ordering::SeqCst).is_ok()
        {
            log::warn!("Scrobble forwarding channel is full; dropping scrobbles");
        }
    }
}

impl ScrobbleHook for ScrobbleForwarder {
    fn on_scrobble(&self, event: &ScrobbleEvent) {
        // With state attached, a provider only receives the job when
        // it is enabled and the user is connected to it, and the job
        // carries the connection generations of this moment. A
        // state that is not loaded for the captured incarnation
        // drops the event whole, like the worker would.
        let (connection_ids, listenbrainz_ok, lastfm_ok) = match &self.users {
            Some(users) => {
                let Some(connections) = users.scrobble_connections(&event.key, event.epoch) else { return };
                let (listenbrainz_on, lastfm_on) = self.provider_enabled();
                (
                    (connections.listenbrainz_connection_id, connections.lastfm_connection_id),
                    listenbrainz_on && connections.listenbrainz_connected,
                    lastfm_on && connections.lastfm_connected,
                )
            }
            None => ((0, 0), true, true),
        };
        let index = self.index.load();
        let Some(job) = resolve_job(&index, event, connection_ids) else { return };
        if listenbrainz_ok && self.listenbrainz_tx.try_send(job.clone()).is_err() {
            self.note_drop();
        }
        let lastfm_ok = lastfm_ok && lastfm_long_enough(job.submission, job.duration_secs);
        if lastfm_ok && self.lastfm_tx.try_send(job).is_err() {
            self.note_drop();
        }
    }
}

/// The current unix time in milliseconds.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
}

/// The submit-listens URL for one `ListenBrainz` base URL.
pub fn listenbrainz_url(api_url: &str) -> String { format!("{}/1/submit-listens", api_url.trim_end_matches('/')) }

/// The validate-token URL for one `ListenBrainz` base URL.
pub fn listenbrainz_validate_url(api_url: &str) -> String {
    format!("{}/1/validate-token", api_url.trim_end_matches('/'))
}

/// The `ListenBrainz` request body of one job. A submission carries
/// `listened_at` in seconds; now playing never does.
pub fn listenbrainz_payload(job: &ScrobbleJob) -> Value {
    let mut info = serde_json::Map::new();
    info.insert("submission_client".to_string(), json!("tuliprox"));
    info.insert("submission_client_version".to_string(), json!(crate::VERSION));
    if let Some(track_number) = job.track_number {
        info.insert("tracknumber".to_string(), json!(track_number));
    }
    if !job.artist_mbids.is_empty() {
        info.insert("artist_mbids".to_string(), json!(job.artist_mbids));
    }
    if let Some(mbid) = &job.recording_mbid {
        info.insert("recording_mbid".to_string(), json!(mbid));
    }
    if let Some(mbid) = &job.release_mbid {
        info.insert("release_mbid".to_string(), json!(mbid));
    }
    if let Some(duration_secs) = job.duration_secs {
        info.insert("duration_ms".to_string(), json!(u64::from(duration_secs) * 1000));
    }
    let mut metadata = serde_json::Map::new();
    metadata.insert("artist_name".to_string(), json!(job.artist));
    metadata.insert("track_name".to_string(), json!(job.title));
    if let Some(album) = &job.album {
        metadata.insert("release_name".to_string(), json!(album));
    }
    metadata.insert("additional_info".to_string(), Value::Object(info));
    let mut payload = serde_json::Map::new();
    if job.submission {
        payload.insert("listened_at".to_string(), json!(job.played_at_ms.div_euclid(1000)));
    }
    payload.insert("track_metadata".to_string(), Value::Object(metadata));
    let listen_type = if job.submission { "single" } else { "playing_now" };
    json!({ "listen_type": listen_type, "payload": [Value::Object(payload)] })
}

/// The `Last.fm` signature of unsigned parameters: the MD5 of every
/// `key` and `value` pair concatenated in key order, with the secret
/// appended last, as lowercase hex. `format` and `callback` never
/// take part in the signature.
pub fn lastfm_sign(params: &[(String, String)], secret: &str) -> String {
    let mut signed: Vec<&(String, String)> =
        params.iter().filter(|(key, _)| key != "format" && key != "callback" && key != "api_sig").collect();
    signed.sort_by(|left, right| left.0.cmp(&right.0));
    let mut message = String::new();
    for (key, value) in signed {
        message.push_str(key);
        message.push_str(value);
    }
    message.push_str(secret);
    let mut hasher = md5::Md5::new();
    hasher.update(message.as_bytes());
    hex::encode(hasher.finalize())
}

/// Appends `api_sig` and `format=json` to unsigned parameters and
/// returns the full parameter list in insertion order.
fn lastfm_signed(mut params: Vec<(String, String)>, secret: &str) -> Vec<(String, String)> {
    let signature = lastfm_sign(&params, secret);
    params.push(("api_sig".to_string(), signature));
    params.push(("format".to_string(), "json".to_string()));
    params
}

/// The signed form parameters of one `Last.fm` scrobble or now-playing
/// call. Optional fields ride along only when the track carries them.
pub fn lastfm_params(job: &ScrobbleJob, api_key: &str, api_secret: &str, session_key: &str) -> Vec<(String, String)> {
    let method = if job.submission { "track.scrobble" } else { "track.updateNowPlaying" };
    let mut params: Vec<(String, String)> = vec![
        ("method".to_string(), method.to_string()),
        ("api_key".to_string(), api_key.to_string()),
        ("artist".to_string(), job.artist.clone()),
        ("track".to_string(), job.title.clone()),
    ];
    if job.submission {
        params.push(("timestamp".to_string(), job.played_at_ms.div_euclid(1000).to_string()));
    }
    if let Some(album) = &job.album {
        params.push(("album".to_string(), album.clone()));
    }
    if let Some(album_artist) = &job.album_artist {
        params.push(("albumArtist".to_string(), album_artist.clone()));
    }
    if let Some(track_number) = job.track_number {
        params.push(("trackNumber".to_string(), track_number.to_string()));
    }
    if let Some(duration_secs) = job.duration_secs {
        params.push(("duration".to_string(), duration_secs.to_string()));
    }
    if let Some(mbid) = &job.recording_mbid {
        params.push(("mbid".to_string(), mbid.clone()));
    }
    params.push(("sk".to_string(), session_key.to_string()));
    lastfm_signed(params, api_secret)
}

/// The signed GET parameters of an `auth.getToken` call.
pub fn lastfm_get_token_params(api_key: &str, api_secret: &str) -> Vec<(String, String)> {
    lastfm_signed(
        vec![("method".to_string(), "auth.getToken".to_string()), ("api_key".to_string(), api_key.to_string())],
        api_secret,
    )
}

/// The signed GET parameters of an `auth.getSession` call.
pub fn lastfm_get_session_params(api_key: &str, api_secret: &str, token: &str) -> Vec<(String, String)> {
    lastfm_signed(
        vec![
            ("method".to_string(), "auth.getSession".to_string()),
            ("api_key".to_string(), api_key.to_string()),
            ("token".to_string(), token.to_string()),
        ],
        api_secret,
    )
}

/// One outgoing `Last.fm` URL with its parameters as the query string.
pub fn lastfm_url(base: &str, params: &[(String, String)]) -> String {
    if let Ok(mut url) = reqwest::Url::parse(base) {
        url.query_pairs_mut().clear().extend_pairs(params.iter().map(|(key, value)| (key.as_str(), value.as_str())));
        return url.to_string();
    }
    let encode = |raw: &str| url::form_urlencoded::byte_serialize(raw.as_bytes()).collect::<String>();
    let query: Vec<String> = params.iter().map(|(key, value)| format!("{}={}", encode(key), encode(value))).collect();
    format!("{base}?{}", query.join("&"))
}

/// What one send to one service came back as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOutcome {
    Done,
    Retryable(Option<Duration>),
    Drop,
    InvalidSession,
}

/// The server asked wait before the next try, capped so one header
/// cannot park a job for long.
fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let secs = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .or_else(|| {
            headers
                .get("x-ratelimit-reset-in")
                .and_then(|value| value.to_str().ok())
                .and_then(|raw| raw.trim().parse::<u64>().ok())
        })?;
    Some(Duration::from_secs(secs.min(60)))
}

/// Exponential backoff after the failed attempt `attempt` (zero
/// based), raised to the server asked wait when it named one.
fn backoff_delay(attempt: u32, retry_after: Option<Duration>, base: Duration) -> Duration {
    let grown = base.checked_mul(1u32.checked_shl(attempt).unwrap_or(u32::MAX)).unwrap_or(Duration::MAX);
    let delay = retry_after.map_or(grown, |asked| grown.max(asked));
    delay.min(Duration::from_secs(60)).max(Duration::ZERO)
}

fn classify_listenbrainz(status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> SendOutcome {
    if status == 429 || (500..600).contains(&status) {
        return SendOutcome::Retryable(retry_after(headers));
    }
    if !(200..300).contains(&status) {
        return SendOutcome::Drop;
    }
    if let Ok(value) = serde_json::from_slice::<Value>(body.as_bytes()) {
        if let Some(code) = value.get("code").and_then(Value::as_i64) {
            if code == 429 || code >= 500 {
                return SendOutcome::Retryable(retry_after(headers));
            }
            if code != 200 {
                return SendOutcome::Drop;
            }
        }
    }
    SendOutcome::Done
}

fn classify_lastfm(status: u16, headers: &reqwest::header::HeaderMap, body: &str) -> SendOutcome {
    if let Ok(value) = serde_json::from_slice::<Value>(body.as_bytes()) {
        if let Some(error) = value.get("error").and_then(Value::as_i64) {
            return match error {
                LASTFM_ERROR_INVALID_SESSION => SendOutcome::InvalidSession,
                LASTFM_ERROR_RATE_LIMIT | LASTFM_ERROR_OFFLINE | LASTFM_ERROR_TEMPORARY => {
                    SendOutcome::Retryable(retry_after(headers))
                }
                _ => SendOutcome::Drop,
            };
        }
    }
    if status == 429 || (500..600).contains(&status) {
        return SendOutcome::Retryable(retry_after(headers));
    }
    if (200..300).contains(&status) {
        SendOutcome::Done
    } else {
        SendOutcome::Drop
    }
}

/// Cap for one upstream response body. Overflow is a body read
/// failure, like a truncated body.
const MAX_RESPONSE_BODY: usize = 1024 * 1024;

async fn read_body_capped(mut response: reqwest::Response) -> Result<String, ()> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_err| ())? {
        body.extend_from_slice(&chunk);
        if body.len() > MAX_RESPONSE_BODY {
            return Err(());
        }
    }
    String::from_utf8(body).map_err(|_err| ())
}

async fn send_listenbrainz(client: &reqwest::Client, api_url: &str, token: &str, job: &ScrobbleJob) -> SendOutcome {
    let response = client
        .post(listenbrainz_url(api_url))
        .header(reqwest::header::AUTHORIZATION, format!("Token {token}"))
        .json(&listenbrainz_payload(job))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await;
    match response {
        Ok(response) => {
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            // A failed body read is a transport failure, not an empty
            // success body: it follows the retry policy like a send
            // error (the caller never retries now playing).
            let Ok(body) = read_body_capped(response).await else {
                return SendOutcome::Retryable(retry_after(&headers));
            };
            classify_listenbrainz(status, &headers, &body)
        }
        Err(_) => SendOutcome::Retryable(None),
    }
}

/// A scrobble HTTP call failed. It carries no details: service
/// answers can echo request data, and credentials never belong in an
/// error value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrobbleHttpError;

/// Asks `ListenBrainz` whether `token` belongs to an account. The
/// answer stays a plain bool so callers can map it to an HTTP status
/// without echoing service details.
pub async fn listenbrainz_token_valid(
    client: &reqwest::Client,
    api_url: &str,
    token: &str,
) -> Result<bool, ScrobbleHttpError> {
    let response = client
        .get(listenbrainz_validate_url(api_url))
        .header(reqwest::header::AUTHORIZATION, format!("Token {token}"))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_err| ScrobbleHttpError)?;
    if !response.status().is_success() {
        return Err(ScrobbleHttpError);
    }
    let body = read_body_capped(response).await.map_err(|_err| ScrobbleHttpError)?;
    let value: Value = serde_json::from_str(&body).map_err(|_err| ScrobbleHttpError)?;
    value.get("valid").and_then(Value::as_bool).ok_or(ScrobbleHttpError)
}

/// Asks `Last.fm` for a fresh authorization token.
pub async fn lastfm_fetch_token(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    api_secret: &str,
) -> Result<String, ScrobbleHttpError> {
    let params = lastfm_get_token_params(api_key, api_secret);
    let response = client
        .get(lastfm_url(base, &params))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_err| ScrobbleHttpError)?;
    if !response.status().is_success() {
        return Err(ScrobbleHttpError);
    }
    let body = read_body_capped(response).await.map_err(|_err| ScrobbleHttpError)?;
    let value: Value = serde_json::from_str(&body).map_err(|_err| ScrobbleHttpError)?;
    value
        .get("token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(ToString::to_string)
        .ok_or(ScrobbleHttpError)
}

/// Exchanges an authorized token for the session key and the `Last.fm`
/// username it belongs to.
pub async fn lastfm_fetch_session(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    api_secret: &str,
    token: &str,
) -> Result<(String, String), ScrobbleHttpError> {
    let params = lastfm_get_session_params(api_key, api_secret, token);
    let response = client
        .get(lastfm_url(base, &params))
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_err| ScrobbleHttpError)?;
    if !response.status().is_success() {
        return Err(ScrobbleHttpError);
    }
    let body = read_body_capped(response).await.map_err(|_err| ScrobbleHttpError)?;
    let value: Value = serde_json::from_str(&body).map_err(|_err| ScrobbleHttpError)?;
    let session = value.get("session").ok_or(ScrobbleHttpError)?;
    let session_key =
        session.get("key").and_then(Value::as_str).filter(|key| !key.is_empty()).ok_or(ScrobbleHttpError)?;
    let username =
        session.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()).ok_or(ScrobbleHttpError)?;
    Ok((session_key.to_string(), username.to_string()))
}

async fn send_lastfm(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    api_secret: &str,
    session_key: &str,
    job: &ScrobbleJob,
) -> SendOutcome {
    let params = lastfm_params(job, api_key, api_secret, session_key);
    let response = client.post(base).form(&params).timeout(REQUEST_TIMEOUT).send().await;
    match response {
        Ok(response) => {
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let Ok(body) = read_body_capped(response).await else {
                return SendOutcome::Retryable(retry_after(&headers));
            };
            classify_lastfm(status, &headers, &body)
        }
        Err(_) => SendOutcome::Retryable(None),
    }
}

/// Worker settings. The `Last.fm` base URL and the backoff base exist
/// as fields so tests can serve a local server with short delays.
#[derive(Debug, Clone)]
pub struct ScrobbleWorkerConfig {
    pub lastfm_base_url: String,
    pub backoff_base: Duration,
}

impl Default for ScrobbleWorkerConfig {
    fn default() -> Self {
        Self { lastfm_base_url: LASTFM_API_BASE_URL.to_string(), backoff_base: Duration::from_secs(1) }
    }
}

/// One job waiting for its retry slot.
struct DelayedJob {
    due: tokio::time::Instant,
    seq: u64,
    attempt: u32,
    job: ScrobbleJob,
}

impl PartialEq for DelayedJob {
    fn eq(&self, other: &Self) -> bool { self.due == other.due && self.seq == other.seq }
}

impl Eq for DelayedJob {}

impl PartialOrd for DelayedJob {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> { Some(self.cmp(other)) }
}

impl Ord for DelayedJob {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering { self.due.cmp(&other.due).then(self.seq.cmp(&other.seq)) }
}

async fn sleep_until(due: Option<tokio::time::Instant>) {
    match due {
        Some(due) => tokio::time::sleep_until(due).await,
        None => std::future::pending::<()>().await,
    }
}

/// One external provider a job can be forwarded to. Each provider has
/// its own queue, worker, attempt counter and backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrobbleProvider {
    ListenBrainz,
    LastFm,
}

/// The retry delay of one provider attempt, when the submission still
/// has attempts left. Now playing never retries.
fn retry_delay(job: &ScrobbleJob, attempt: u32, asked: Option<Duration>, base: Duration) -> Option<Duration> {
    if !job.submission || attempt + 1 >= MAX_ATTEMPTS {
        return None;
    }
    Some(backoff_delay(attempt, asked, base))
}

/// Clears the stored `Last.fm` session, but only when it is still the
/// session the failed request used. A reconnect in between installs a
/// new session under its own update; that one must survive an older
/// request failing with error 9.
async fn clear_lastfm_session_if_matches(
    users: &SubsonicUserState,
    key: &str,
    username: &str,
    epoch: u64,
    used_session_key: &str,
) {
    let result = users
        .update_if_epoch(key, epoch, |data| {
            if data.lastfm.as_ref().is_some_and(|session| session.session_key == used_session_key) {
                data.lastfm = None;
                data.bump_lastfm_connection();
            }
            Ok(())
        })
        .await;
    if let Err(err) = result {
        log::warn!("Could not clear the Last.fm session of {username}: {err}");
    }
}

/// Sends one job to one provider. The answer is the delay after which
/// this provider sends it again, when a submission still has attempts
/// left for this provider. A provider that is disabled, not connected
/// or done with the job answers None and is never called again for it.
async fn process_attempt(
    job: &ScrobbleJob,
    attempt: u32,
    provider: ScrobbleProvider,
    app_config: &AppConfig,
    http_clients: &HttpClients,
    users: &SubsonicUserState,
    config: &ScrobbleWorkerConfig,
) -> Option<Duration> {
    let scrobbling = {
        let loaded = app_config.config.load();
        loaded
            .subsonic
            .as_ref()
            .map_or_else(crate::model::ScrobblingConfig::default, |subsonic| subsonic.scrobbling.clone())
    };
    match provider {
        ScrobbleProvider::ListenBrainz => {
            if !scrobbling.listenbrainz.enabled {
                return None;
            }
            let stored = match users
                .read_if_epoch(&job.key, job.epoch, |data| {
                    (data.listenbrainz_token.clone(), data.listenbrainz_connection_id)
                })
                .await
            {
                Ok(Some(stored)) => stored,
                Ok(None) => return None,
                Err(err) => {
                    log::warn!("Scrobble forwarding for {} skipped: {err}", job.username);
                    return None;
                }
            };
            let (token, connection_id) = stored;
            let token = token.as_deref()?;
            if connection_id != job.listenbrainz_connection_id {
                log::debug!("dropping queued ListenBrainz scrobble of {}: the connection changed", job.username);
                return None;
            }
            let client = http_clients.default.load_full();
            match send_listenbrainz(&client, &scrobbling.listenbrainz.api_url, token, job).await {
                SendOutcome::Retryable(asked) => retry_delay(job, attempt, asked, config.backoff_base),
                SendOutcome::Done | SendOutcome::Drop | SendOutcome::InvalidSession => None,
            }
        }
        ScrobbleProvider::LastFm => {
            if !scrobbling.lastfm.enabled {
                return None;
            }
            let stored = match users
                .read_if_epoch(&job.key, job.epoch, |data| (data.lastfm.clone(), data.lastfm_connection_id))
                .await
            {
                Ok(Some(stored)) => stored,
                Ok(None) => return None,
                Err(err) => {
                    log::warn!("Scrobble forwarding for {} skipped: {err}", job.username);
                    return None;
                }
            };
            let (stored_session, connection_id) = stored;
            if connection_id != job.lastfm_connection_id {
                log::debug!("dropping queued Last.fm scrobble of {}: the connection changed", job.username);
                return None;
            }
            let (api_key, api_secret, session) = (
                scrobbling.lastfm.api_key.as_deref()?,
                scrobbling.lastfm.api_secret.as_deref()?,
                stored_session.as_ref()?,
            );
            if !lastfm_long_enough(job.submission, job.duration_secs) {
                return None;
            }
            let used_session_key = session.session_key.clone();
            let client = http_clients.default.load_full();
            let outcome =
                send_lastfm(&client, &config.lastfm_base_url, api_key, api_secret, &used_session_key, job).await;
            match outcome {
                SendOutcome::Retryable(asked) => retry_delay(job, attempt, asked, config.backoff_base),
                SendOutcome::InvalidSession => {
                    log::warn!("Last.fm session of {} is invalid; disconnecting it", job.username);
                    clear_lastfm_session_if_matches(users, &job.key, &job.username, job.epoch, &used_session_key).await;
                    None
                }
                SendOutcome::Done | SendOutcome::Drop => None,
            }
        }
    }
}

/// Pushes one retry onto the heap unless the heap already holds a
/// channel-full of retries. The bounded channel drains into the
/// heap, so without the cap a provider that keeps failing fast
/// grows the heap without bound and backpressure never engages.
/// Returns false when the job dropped; the warning repeats at most
/// once a minute.
fn push_delayed(
    heap: &mut BinaryHeap<std::cmp::Reverse<DelayedJob>>,
    provider: ScrobbleProvider,
    job: ScrobbleJob,
    due: tokio::time::Instant,
    seq: u64,
    attempt: u32,
    last_drop_warn: &mut Option<tokio::time::Instant>,
) -> bool {
    if heap.len() >= SCROBBLE_CHANNEL_CAPACITY {
        let now = tokio::time::Instant::now();
        if last_drop_warn.is_none_or(|warned| now.duration_since(warned) >= Duration::from_secs(60)) {
            log::warn!("Scrobble retry queue for {provider:?} is full; dropping a retry");
            *last_drop_warn = Some(now);
        }
        return false;
    }
    heap.push(std::cmp::Reverse(DelayedJob { due, seq, attempt, job }));
    true
}

/// Drains one provider channel until `cancel` fires or the sender
/// side closes. Retries wait in a delay heap, so a failing service
/// never sleeps in front of fresh jobs of this provider.
async fn run_provider_worker(
    mut rx: mpsc::Receiver<ScrobbleJob>,
    provider: ScrobbleProvider,
    app_config: Arc<AppConfig>,
    http_clients: Arc<HttpClients>,
    users: Arc<SubsonicUserState>,
    config: ScrobbleWorkerConfig,
    cancel: CancellationToken,
) {
    let mut heap: BinaryHeap<std::cmp::Reverse<DelayedJob>> = BinaryHeap::new();
    let mut seq: u64 = 0;
    let mut last_drop_warn: Option<tokio::time::Instant> = None;
    loop {
        let next_due = heap.peek().map(|entry| entry.0.due);
        tokio::select! {
            () = cancel.cancelled() => break,
            received = rx.recv() => {
                if let Some(job) = received {
                    seq += 1;
                    let retry = process_attempt(&job, 0, provider, &app_config, &http_clients, &users, &config).await;
                    if let Some(delay) = retry {
                        let _ = push_delayed(
                            &mut heap,
                            provider,
                            job,
                            tokio::time::Instant::now() + delay,
                            seq,
                            1,
                            &mut last_drop_warn,
                        );
                    }
                } else {
                    let mut cancelled = false;
                    while !cancelled {
                        let Some(std::cmp::Reverse(peeked)) = heap.peek() else { break };
                        let due = peeked.due;
                        tokio::select! {
                            () = cancel.cancelled() => { cancelled = true; }
                            () = tokio::time::sleep_until(due) => {}
                        }
                        if cancelled {
                            break;
                        }
                        let Some(std::cmp::Reverse(delayed)) = heap.pop() else { break };
                        let retry = process_attempt(
                            &delayed.job,
                            delayed.attempt,
                            provider,
                            &app_config,
                            &http_clients,
                            &users,
                            &config,
                        )
                        .await;
                        if let Some(delay) = retry {
                            let _ = push_delayed(
                                &mut heap,
                                provider,
                                delayed.job,
                                tokio::time::Instant::now() + delay,
                                delayed.seq,
                                delayed.attempt + 1,
                                &mut last_drop_warn,
                            );
                        }
                    }
                    break;
                }
            }
            () = sleep_until(next_due) => {
                if let Some(std::cmp::Reverse(delayed)) = heap.pop() {
                    let retry = process_attempt(&delayed.job, delayed.attempt, provider, &app_config, &http_clients, &users, &config).await;
                    if let Some(delay) = retry {
                        let _ = push_delayed(
                            &mut heap,
                            provider,
                            delayed.job,
                            tokio::time::Instant::now() + delay,
                            delayed.seq,
                            delayed.attempt + 1,
                            &mut last_drop_warn,
                        );
                    }
                }
            }
        }
    }
}

/// Runs one worker per provider, each on its own channel, until
/// `cancel` fires or both sender sides close.
pub async fn run_scrobble_worker(
    listenbrainz_rx: mpsc::Receiver<ScrobbleJob>,
    lastfm_rx: mpsc::Receiver<ScrobbleJob>,
    app_config: Arc<AppConfig>,
    http_clients: Arc<HttpClients>,
    users: Arc<SubsonicUserState>,
    config: ScrobbleWorkerConfig,
    cancel: CancellationToken,
) {
    let listenbrainz = run_provider_worker(
        listenbrainz_rx,
        ScrobbleProvider::ListenBrainz,
        Arc::clone(&app_config),
        Arc::clone(&http_clients),
        Arc::clone(&users),
        config.clone(),
        cancel.clone(),
    );
    let lastfm =
        run_provider_worker(lastfm_rx, ScrobbleProvider::LastFm, app_config, http_clients, users, config, cancel);
    tokio::join!(listenbrainz, lastfm);
}

/// Builds the forwarder, starts its workers, and returns the hook to
/// register on the user state store.
pub fn spawn_scrobble_forwarder(
    index: Arc<MusicIndexHolder>,
    app_config: Arc<AppConfig>,
    http_clients: Arc<HttpClients>,
    users: Arc<SubsonicUserState>,
    cancel: CancellationToken,
) -> Arc<ScrobbleForwarder> {
    let (forwarder, channels) =
        ScrobbleForwarder::with_state(index, SCROBBLE_CHANNEL_CAPACITY, Arc::clone(&app_config), Arc::clone(&users));
    tokio::spawn(run_scrobble_worker(
        channels.listenbrainz,
        channels.lastfm,
        app_config,
        http_clients,
        users,
        ScrobbleWorkerConfig::default(),
        cancel,
    ));
    forwarder
}

/// A scripted local HTTP server for tests: every request is recorded
/// and answers come from a queue, then a plain 200.
#[cfg(test)]
pub(crate) mod mock_http {
    use std::{
        collections::VecDeque,
        fmt::Write as _,
        sync::{Arc, Mutex},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Debug, Clone)]
    pub struct RecordedRequest {
        pub method: String,
        pub path: String,
        pub headers: Vec<(String, String)>,
        pub body: String,
    }

    impl RecordedRequest {
        pub fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str())
        }
    }

    #[derive(Debug, Clone)]
    pub struct MockResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
        truncate_body: bool,
    }

    impl MockResponse {
        pub fn new(status: u16, body: impl Into<String>) -> Self {
            Self { status, headers: Vec::new(), body: body.into(), truncate_body: false }
        }

        /// Answers with the full content length but closes the connection
        /// after half of the body, so reading the body fails.
        pub fn truncated(mut self) -> Self {
            self.truncate_body = true;
            self
        }

        pub fn with_header(mut self, name: &str, value: &str) -> Self {
            self.headers.push((name.to_string(), value.to_string()));
            self
        }
    }

    pub struct MockServer {
        base_url: String,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: tokio::task::AbortHandle,
    }

    impl MockServer {
        pub async fn start(responses: Vec<MockResponse>) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
            let port = listener.local_addr().expect("mock addr").port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            let recorder = Arc::clone(&requests);
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let recorder = Arc::clone(&recorder);
                    let queue = Arc::clone(&queue);
                    tokio::spawn(async move {
                        let Some(request) = read_request(&mut socket).await else { return };
                        recorder.lock().expect("record lock").push(request);
                        let response = queue
                            .lock()
                            .expect("queue lock")
                            .pop_front()
                            .unwrap_or_else(|| MockResponse::new(200, "{}"));
                        let mut head = format!(
                            "HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                            response.status,
                            response.body.len()
                        );
                        for (name, value) in &response.headers {
                            let _ = write!(head, "{name}: {value}\r\n");
                        }
                        head.push_str("\r\n");
                        let _ = socket.write_all(head.as_bytes()).await;
                        let body: &[u8] = if response.truncate_body {
                            let half = response.body.len().div_ceil(2);
                            &response.body.as_bytes()[..half]
                        } else {
                            response.body.as_bytes()
                        };
                        let _ = socket.write_all(body).await;
                        let _ = socket.shutdown().await;
                    });
                }
            });
            Self { base_url: format!("http://127.0.0.1:{port}"), requests, handle: handle.abort_handle() }
        }

        /// A server that records requests and never answers them.
        pub async fn start_stalled() -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind mock server");
            let port = listener.local_addr().expect("mock addr").port();
            let requests = Arc::new(Mutex::new(Vec::new()));
            let recorder = Arc::clone(&requests);
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let recorder = Arc::clone(&recorder);
                    tokio::spawn(async move {
                        let Some(request) = read_request(&mut socket).await else { return };
                        recorder.lock().expect("record lock").push(request);
                        std::future::pending::<()>().await;
                    });
                }
            });
            Self { base_url: format!("http://127.0.0.1:{port}"), requests, handle: handle.abort_handle() }
        }

        pub fn url(&self) -> &str { &self.base_url }

        pub fn request_count(&self) -> usize { self.requests.lock().expect("record lock").len() }

        pub fn requests(&self) -> Vec<RecordedRequest> { self.requests.lock().expect("record lock").clone() }
    }

    impl Drop for MockServer {
        fn drop(&mut self) { self.handle.abort(); }
    }

    fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|window| window == needle)
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<RecordedRequest> {
        let mut buf: Vec<u8> = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..read]);
            if let Some(position) = find_subsequence(&buf, b"\r\n\r\n") {
                break position + 4;
            }
            if buf.len() > 1_000_000 {
                return None;
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let mut lines = head.lines();
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = Vec::new();
        let mut content_length = 0_usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_string();
                let value = value.trim().to_string();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        while buf.len() < header_end + content_length {
            let read = socket.read(&mut chunk).await.ok()?;
            if read == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..read]);
        }
        let body_end = (header_end + content_length).min(buf.len());
        let body = String::from_utf8_lossy(&buf[header_end..body_end]).into_owned();
        Some(RecordedRequest { method, path, headers, body })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        clear_lastfm_session_if_matches, lastfm_params, lastfm_sign, listenbrainz_payload,
        mock_http::{MockResponse, MockServer},
        run_scrobble_worker, ScrobbleForwarder, ScrobbleJob, ScrobbleWorkerConfig,
    };
    use crate::{
        api::model::{create_test_app_state, AppState, LastFmSessionData, ScrobbleEvent, ScrobbleHook},
        model::{Config, LastFmConfig, ListenBrainzConfig, ScrobblingConfig, SubsonicConfig},
    };
    use md5::Digest;
    use serde_json::{json, Value};
    use std::{sync::Arc, time::Duration};
    use tokio_util::sync::CancellationToken;
    use tuliprox_library::library::{
        MediaMetadata, MetadataCacheEntry, MusicIndex, MusicIndexHolder, MusicMetadata, MusicScanDir,
    };

    fn full_job(submission: bool) -> ScrobbleJob {
        ScrobbleJob {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            // First incarnation id of a fresh store; the payload and
            // signing tests never read state through the job.
            epoch: 1,
            submission,
            played_at_ms: 1_700_000_000_000,
            artist: "Artist A".to_string(),
            title: "Song".to_string(),
            album: Some("Album".to_string()),
            album_artist: Some("Artist A".to_string()),
            track_number: Some(2),
            duration_secs: Some(200),
            recording_mbid: Some("rec-mbid".to_string()),
            release_mbid: Some("alb-mbid".to_string()),
            artist_mbids: vec!["art-mbid".to_string()],
            listenbrainz_connection_id: 0,
            lastfm_connection_id: 0,
        }
    }

    fn md5_hex(raw: &str) -> String {
        let mut hasher = md5::Md5::new();
        hasher.update(raw.as_bytes());
        hex::encode(hasher.finalize())
    }

    #[test]
    fn lastfm_sign_matches_the_documented_algorithm() {
        // Sorted unsigned pairs: api_key=key123, method=auth.getToken
        // (format=json never signs). Concatenation with the secret:
        // "api_keykey123methodauth.getTokensecret456", whose MD5 is
        // 7fd8138ea1fb3720d19334093a567614 (printf '%s' on that string
        // through md5sum).
        let params = vec![
            ("method".to_string(), "auth.getToken".to_string()),
            ("format".to_string(), "json".to_string()),
            ("api_key".to_string(), "key123".to_string()),
        ];
        assert_eq!(lastfm_sign(&params, "secret456"), "7fd8138ea1fb3720d19334093a567614");
        assert_eq!(md5_hex("api_keykey123methodauth.getTokensecret456"), "7fd8138ea1fb3720d19334093a567614");
    }

    #[test]
    fn listenbrainz_submission_payload_is_exact() {
        let job = full_job(true);
        assert_eq!(
            listenbrainz_payload(&job),
            json!({
                "listen_type": "single",
                "payload": [{
                    "listened_at": 1_700_000_000,
                    "track_metadata": {
                        "artist_name": "Artist A",
                        "track_name": "Song",
                        "release_name": "Album",
                        "additional_info": {
                            "submission_client": "tuliprox",
                            "submission_client_version": crate::VERSION,
                            "tracknumber": 2,
                            "artist_mbids": ["art-mbid"],
                            "recording_mbid": "rec-mbid",
                            "release_mbid": "alb-mbid",
                            "duration_ms": 200_000,
                        },
                    },
                }],
            })
        );
    }

    #[test]
    fn listenbrainz_now_playing_payload_is_exact() {
        let job = full_job(false);
        assert_eq!(
            listenbrainz_payload(&job),
            json!({
                "listen_type": "playing_now",
                "payload": [{
                    "track_metadata": {
                        "artist_name": "Artist A",
                        "track_name": "Song",
                        "release_name": "Album",
                        "additional_info": {
                            "submission_client": "tuliprox",
                            "submission_client_version": crate::VERSION,
                            "tracknumber": 2,
                            "artist_mbids": ["art-mbid"],
                            "recording_mbid": "rec-mbid",
                            "release_mbid": "alb-mbid",
                            "duration_ms": 200_000,
                        },
                    },
                }],
            })
        );
    }

    #[test]
    fn lastfm_scrobble_params_are_exact() {
        // Hand-built from the documented algorithm: sorted unsigned
        // pairs album=Album, albumArtist=Artist A, api_key=key123,
        // artist=Artist A, duration=200, mbid=rec-mbid,
        // method=track.scrobble, sk=sk-1, timestamp=1_700_000_000,
        // track=Song, trackNumber=2, then the secret.
        let expected_sig = md5_hex(
            "albumAlbumalbumArtistArtist Aapi_keykey123artistArtist Aduration200mbidrec-mbidmethodtrack.scrobblesksk-1timestamp1700000000trackSongtrackNumber2secret456",
        );
        let mut params = lastfm_params(&full_job(true), "key123", "secret456", "sk-1");
        params.sort_by(|left, right| left.0.cmp(&right.0));
        let expected: Vec<(String, String)> = [
            ("album", "Album"),
            ("albumArtist", "Artist A"),
            ("api_key", "key123"),
            ("api_sig", expected_sig.as_str()),
            ("artist", "Artist A"),
            ("duration", "200"),
            ("format", "json"),
            ("mbid", "rec-mbid"),
            ("method", "track.scrobble"),
            ("sk", "sk-1"),
            ("timestamp", "1700000000"),
            ("track", "Song"),
            ("trackNumber", "2"),
        ]
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect();
        assert_eq!(params, expected);
    }

    #[test]
    fn lastfm_now_playing_params_carry_no_timestamp() {
        let params = lastfm_params(&full_job(false), "key123", "secret456", "sk-1");
        assert!(params.contains(&("method".to_string(), "track.updateNowPlaying".to_string())));
        assert!(!params.iter().any(|(key, _)| key == "timestamp"));
    }

    fn fixture_index(duration_secs: Option<u32>) -> (MusicIndex, String) {
        let entry = MetadataCacheEntry::new(
            "/lib/Artist A/Album/02 Song.mp3".to_string(),
            1,
            1,
            MediaMetadata::Music(MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist A".to_string(),
                album_artist: Some("Artist A".to_string()),
                album: "Album".to_string(),
                track: Some(2),
                duration_secs,
                mb_recording_id: Some("rec-mbid".to_string()),
                mb_album_id: Some("alb-mbid".to_string()),
                mb_artist_id: Some("art-mbid".to_string()),
                ..MusicMetadata::default()
            }),
        );
        let dirs = vec![MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: shared::model::LibraryContentType::Music,
            recursive: true,
        }];
        let index = MusicIndex::build(&[entry], &dirs, "");
        let track_id = index.tracks()[0].id.to_string();
        (index, track_id)
    }

    fn fixture_holder(duration_secs: Option<u32>) -> (Arc<MusicIndexHolder>, String) {
        let (index, track_id) = fixture_index(duration_secs);
        let holder = Arc::new(MusicIndexHolder::new());
        let generation = holder.begin_rebuild();
        assert!(holder.publish(generation, index));
        (holder, track_id)
    }

    fn worker_state(dir: &std::path::Path, listenbrainz: Option<String>, lastfm: bool) -> Arc<AppState> {
        let config = Config {
            subsonic: Some(SubsonicConfig {
                enabled: true,
                scrobbling: ScrobblingConfig {
                    listenbrainz: ListenBrainzConfig {
                        enabled: listenbrainz.is_some(),
                        api_url: listenbrainz.unwrap_or_default(),
                    },
                    lastfm: LastFmConfig {
                        enabled: lastfm,
                        api_key: Some("key123".to_string()),
                        api_secret: Some("secret456".to_string()),
                    },
                },
                ..SubsonicConfig::default()
            }),
            storage_dir: dir.to_string_lossy().into_owned(),
            ..Config::default()
        };
        let state = create_test_app_state(config);
        state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        state
    }

    struct WorkerFixture {
        state: Arc<AppState>,
        forwarder: Arc<ScrobbleForwarder>,
        cancel: CancellationToken,
        track_id: String,
    }

    fn spawn_worker(
        state: Arc<AppState>,
        holder: Arc<MusicIndexHolder>,
        track_id: String,
        lastfm_base: String,
    ) -> WorkerFixture {
        let (forwarder, channels) = ScrobbleForwarder::with_state(
            holder,
            1000,
            Arc::clone(&state.app_config),
            Arc::clone(&state.subsonic_users),
        );
        let cancel = CancellationToken::new();
        tokio::spawn(run_scrobble_worker(
            channels.listenbrainz,
            channels.lastfm,
            Arc::clone(&state.app_config),
            Arc::clone(&state.http_clients),
            Arc::clone(&state.subsonic_users),
            ScrobbleWorkerConfig { lastfm_base_url: lastfm_base, backoff_base: Duration::from_millis(200) },
            cancel.clone(),
        ));
        WorkerFixture { state, forwarder, cancel, track_id }
    }

    async fn set_credentials(state: &AppState, listenbrainz_token: Option<&str>, lastfm: Option<(String, String)>) {
        state
            .subsonic_users
            .update("music:alice-id", |data| {
                let token = listenbrainz_token.map(str::to_string);
                if data.listenbrainz_token != token {
                    data.listenbrainz_token = token;
                    data.bump_listenbrainz_connection();
                }
                let session = lastfm.map(|(session_key, username)| LastFmSessionData { session_key, username });
                if data.lastfm != session {
                    data.lastfm = session;
                    data.bump_lastfm_connection();
                }
                Ok(())
            })
            .await
            .expect("credentials");
    }

    fn fire(fixture: &WorkerFixture, submission: bool) {
        fixture.forwarder.on_scrobble(&ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id: fixture.track_id.clone(),
            played_at_ms: 1_700_000_000_000,
            submission,
            epoch: fixture.state.subsonic_users.epoch("music:alice-id"),
        });
    }

    /// Advances the paused clock in steps and yields, so the worker
    /// and the mock server can run their real I/O between steps.
    async fn advance_steps(steps: usize) {
        for _ in 0..steps {
            tokio::time::advance(Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
    }

    async fn wait_for_requests(mock: &MockServer, expected: usize) -> bool {
        for _ in 0..200 {
            if mock.request_count() >= expected {
                return true;
            }
            advance_steps(1).await;
        }
        mock.request_count() >= expected
    }

    #[test]
    fn hook_drops_jobs_when_the_channel_is_full() {
        let (holder, track_id) = fixture_holder(Some(200));
        let (forwarder, _channels) = ScrobbleForwarder::with_capacity(holder, 2);
        let event = ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: 0,
        };
        forwarder.on_scrobble(&event);
        forwarder.on_scrobble(&event);
        forwarder.on_scrobble(&event);
        assert_eq!(forwarder.dropped(), 2, "one dropped job per rejected channel send");
    }

    #[tokio::test(start_paused = true)]
    async fn worker_retries_a_failed_submission_then_succeeds() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(503, "{}"),
            MockResponse::new(200, "{\"code\":200,\"status\":\"ok\"}"),
        ])
        .await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 2).await, "submission retried after 503");
        let requests = mock.requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            assert_eq!(request.method, "POST");
            assert_eq!(request.path, "/1/submit-listens");
            assert_eq!(request.header("authorization"), Some("Token lb-token"));
            let body: Value = serde_json::from_str(&request.body).expect("request body");
            assert_eq!(body["listen_type"], "single");
            assert_eq!(body["payload"][0]["listened_at"], 1_700_000_000);
        }
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_with_subsonic_token_survives_scheduler_cancellation() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let (forwarder, channels) = ScrobbleForwarder::with_state(
            holder,
            1000,
            Arc::clone(&state.app_config),
            Arc::clone(&state.subsonic_users),
        );
        let tokens = state.cancel_tokens.load();
        let cancel = tokens.subsonic.clone();
        tokio::spawn(run_scrobble_worker(
            channels.listenbrainz,
            channels.lastfm,
            Arc::clone(&state.app_config),
            Arc::clone(&state.http_clients),
            Arc::clone(&state.subsonic_users),
            ScrobbleWorkerConfig::default(),
            cancel.clone(),
        ));
        // A reload with the scheduler flag cancels this token.
        tokens.scheduler.cancel();
        forwarder.on_scrobble(&ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: state.subsonic_users.epoch("music:alice-id"),
        });
        assert!(wait_for_requests(&mock, 1).await, "scrobble forwarded after scheduler cancellation");
        assert_eq!(mock.request_count(), 1);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_does_not_retry_on_a_client_error() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(400, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 1).await, "first send happened");
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 1, "400 drops without a retry");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_never_retries_now_playing() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(503, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, false);
        assert!(wait_for_requests(&mock, 1).await, "now playing sent once");
        let requests = mock.requests();
        let body: Value = serde_json::from_str(&requests[0].body).expect("request body");
        assert_eq!(body["listen_type"], "playing_now");
        assert!(body["payload"][0].get("listened_at").is_none());
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 1, "now playing never retries");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_clears_an_invalid_lastfm_session_without_retrying() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock =
            MockServer::start(vec![MockResponse::new(403, "{\"error\":9,\"message\":\"Invalid session key\"}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, None, Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        let fixture = spawn_worker(Arc::clone(&state), holder, track_id, mock.url().to_string());
        fire(&fixture, true);
        let mut cleared = false;
        for _ in 0..200 {
            advance_steps(1).await;
            let data = fixture.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
            if data.lastfm.is_none() {
                cleared = true;
                break;
            }
        }
        assert!(cleared, "invalid session cleared from the store");
        assert_eq!(mock.request_count(), 1);
        let requests = mock.requests();
        assert!(requests[0].body.contains("method=track.scrobble"), "{}", requests[0].body);
        assert!(requests[0].body.contains("sk=lf-session"), "{}", requests[0].body);
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 1, "invalid session is not retried");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_skips_lastfm_for_tracks_up_to_thirty_seconds() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![]).await;
        let (holder, track_id) = fixture_holder(Some(20));
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, None, Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        let fixture = spawn_worker(Arc::clone(&state), holder, track_id, mock.url().to_string());
        fire(&fixture, true);
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 0, "short track never reaches Last.fm");
        fixture.cancel.cancel();
    }

    #[tokio::test]
    async fn invalid_session_clears_only_the_session_that_failed() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, None, Some(("new-key".to_string(), "lfuser".to_string()))).await;
        // A failed request that used the old key must not clear the
        // reconnected session.
        clear_lastfm_session_if_matches(
            &state.subsonic_users,
            "music:alice-id",
            "alice",
            state.subsonic_users.epoch("music:alice-id"),
            "old-key",
        )
        .await;
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert_eq!(stored.lastfm.as_ref().map(|session| session.session_key.as_str()), Some("new-key"));
        clear_lastfm_session_if_matches(
            &state.subsonic_users,
            "music:alice-id",
            "alice",
            state.subsonic_users.epoch("music:alice-id"),
            "new-key",
        )
        .await;
        let stored = state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
        assert!(stored.lastfm.is_none(), "matching session clears");
    }

    #[tokio::test(start_paused = true)]
    async fn worker_retries_only_the_failing_provider() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lb = MockServer::start(vec![MockResponse::new(200, "{\"code\":200}")]).await;
        let lf = MockServer::start(vec![MockResponse::new(503, "{}"), MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(lb.url().to_string()), true);
        set_credentials(&state, Some("lb-token"), Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        let fixture = spawn_worker(state, holder, track_id, lf.url().to_string());
        fire(&fixture, true);
        assert!(wait_for_requests(&lf, 2).await, "Last.fm retried after 503");
        advance_steps(40).await;
        assert_eq!(lb.request_count(), 1, "ListenBrainz succeeded once and is not resent");
        assert_eq!(lf.request_count(), 2);
        fixture.cancel.cancel();
    }

    // Real time on purpose: paused time would jump straight to the
    // request timeout and unstall the blocked worker by itself.
    #[tokio::test]
    async fn stalled_lastfm_does_not_block_listenbrainz() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let lb = MockServer::start(vec![]).await;
        let lf = MockServer::start_stalled().await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(lb.url().to_string()), true);
        set_credentials(&state, Some("lb-token"), Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        let fixture = spawn_worker(state, holder, track_id, lf.url().to_string());
        fire(&fixture, true);
        fire(&fixture, true);
        let mut arrived = false;
        for _ in 0..400 {
            if lb.request_count() >= 2 {
                arrived = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(arrived, "both ListenBrainz jobs arrive while Last.fm stalls");
        assert_eq!(lb.request_count(), 2);
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_retries_a_submission_after_a_failed_body_read() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"code\":200,\"status\":\"ok\"}").truncated(),
            MockResponse::new(200, "{\"code\":200,\"status\":\"ok\"}"),
        ])
        .await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 2).await, "submission retried after the body read failed");
        assert_eq!(mock.request_count(), 2);
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_does_not_retry_now_playing_after_a_failed_body_read() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{\"code\":200}").truncated()]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, false);
        assert!(wait_for_requests(&mock, 1).await, "now playing sent once");
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 1, "now playing never retries");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn lastfm_duration_gate_at_thirty_thirtyone_and_unknown() {
        for (duration, expect_sent) in [(Some(30_u32), false), (Some(31_u32), true), (None, true)] {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let mock = MockServer::start(vec![]).await;
            let (holder, track_id) = fixture_holder(duration);
            let state = worker_state(dir.path(), None, true);
            set_credentials(&state, None, Some(("lf-session".to_string(), "lfuser".to_string()))).await;
            let fixture = spawn_worker(Arc::clone(&state), holder, track_id, mock.url().to_string());
            fire(&fixture, true);
            if expect_sent {
                assert!(wait_for_requests(&mock, 1).await, "duration {duration:?} must reach Last.fm");
                assert_eq!(mock.request_count(), 1);
                if duration.is_none() {
                    let body = mock.requests()[0].body.clone();
                    assert!(body.contains("method=track.scrobble"), "{body}");
                    assert!(!body.contains("duration="), "unknown duration sends without the parameter: {body}");
                }
            } else {
                advance_steps(40).await;
                assert_eq!(mock.request_count(), 0, "duration {duration:?} must not reach Last.fm");
            }
            fixture.cancel.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn lastfm_transient_body_errors_retry() {
        for code in [11_i64, 16_i64] {
            let dir = tempfile::TempDir::new().expect("temp dir");
            let mock = MockServer::start(vec![
                MockResponse::new(200, format!("{{\"error\":{code}}}")),
                MockResponse::new(200, "{}"),
            ])
            .await;
            let (holder, track_id) = fixture_holder(Some(200));
            let state = worker_state(dir.path(), None, true);
            set_credentials(&state, None, Some(("lf-session".to_string(), "lfuser".to_string()))).await;
            let fixture = spawn_worker(Arc::clone(&state), holder, track_id, mock.url().to_string());
            fire(&fixture, true);
            assert!(wait_for_requests(&mock, 2).await, "Last.fm error {code} must retry");
            assert_eq!(mock.request_count(), 2);
            fixture.cancel.cancel();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn worker_exhausts_five_attempts() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(503, "{}"),
            MockResponse::new(503, "{}"),
            MockResponse::new(503, "{}"),
            MockResponse::new(503, "{}"),
            MockResponse::new(503, "{}"),
        ])
        .await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 5).await, "five sends happen");
        advance_steps(80).await;
        assert_eq!(mock.request_count(), 5, "no sixth send after the budget ends");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_honors_retry_after() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(429, "{}").with_header("Retry-After", "2"),
            MockResponse::new(200, "{\"code\":200}"),
        ])
        .await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        for _ in 0..100 {
            if mock.request_count() >= 1 {
                break;
            }
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "first send happened");
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "Retry-After of 2 seconds still waits");
        assert!(wait_for_requests(&mock, 2).await, "retry lands after Retry-After");
        assert_eq!(mock.request_count(), 2);
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn worker_honors_retry_after_after_a_failed_body_read() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![
            MockResponse::new(200, "{\"code\":200,\"status\":\"ok\"}").truncated().with_header("Retry-After", "2"),
            MockResponse::new(200, "{\"code\":200,\"status\":\"ok\"}"),
        ])
        .await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        for _ in 0..100 {
            if mock.request_count() >= 1 {
                break;
            }
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "first send happened");
        for _ in 0..10 {
            tokio::time::advance(Duration::from_millis(100)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "Retry-After of 2 seconds still waits after a body read failure");
        assert!(wait_for_requests(&mock, 2).await, "retry lands after Retry-After");
        assert_eq!(mock.request_count(), 2);
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn oversized_response_body_follows_the_retry_path() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let huge = "x".repeat(1_048_577);
        let mock =
            MockServer::start(vec![MockResponse::new(200, huge), MockResponse::new(200, "{\"code\":200}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 2).await, "oversized body is a read failure and retries");
        assert_eq!(mock.request_count(), 2);
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn drain_on_channel_close_honors_the_due_time() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock =
            MockServer::start(vec![MockResponse::new(503, "{}"), MockResponse::new(200, "{\"code\":200}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("lb-token"), None).await;
        let (forwarder, channels) = ScrobbleForwarder::with_state(
            holder,
            1000,
            Arc::clone(&state.app_config),
            Arc::clone(&state.subsonic_users),
        );
        let cancel = CancellationToken::new();
        tokio::spawn(run_scrobble_worker(
            channels.listenbrainz,
            channels.lastfm,
            Arc::clone(&state.app_config),
            Arc::clone(&state.http_clients),
            Arc::clone(&state.subsonic_users),
            ScrobbleWorkerConfig { lastfm_base_url: String::new(), backoff_base: Duration::from_millis(200) },
            cancel.clone(),
        ));
        forwarder.on_scrobble(&ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: state.subsonic_users.epoch("music:alice-id"),
        });
        for _ in 0..100 {
            if mock.request_count() >= 1 {
                break;
            }
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "first send happened");
        drop(forwarder);
        for _ in 0..4 {
            tokio::time::advance(Duration::from_millis(25)).await;
            tokio::task::yield_now().await;
        }
        assert_eq!(mock.request_count(), 1, "drain must wait for the retry due time");
        assert!(wait_for_requests(&mock, 2).await, "retry sends at its due time during drain");
        assert_eq!(mock.request_count(), 2);
        cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_job_from_a_retired_incarnation_is_not_sent() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("old-token"), None).await;
        let (forwarder, channels) = ScrobbleForwarder::with_state(
            holder,
            1000,
            Arc::clone(&state.app_config),
            Arc::clone(&state.subsonic_users),
        );
        let hook: Arc<dyn ScrobbleHook> = forwarder.clone();
        state.subsonic_users.set_scrobble_hook(Some(hook));
        let predecessor_epoch = state.subsonic_users.epoch("music:alice-id");
        let event = ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id: track_id.clone(),
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: predecessor_epoch,
        };
        state.subsonic_users.fire_scrobble(&event);
        state.subsonic_users.seed_accounts_for_test(&[]);
        state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        assert_ne!(
            state.subsonic_users.epoch("music:alice-id"),
            predecessor_epoch,
            "recreation assigns a fresh incarnation before the worker starts"
        );
        set_credentials(&state, Some("new-token"), None).await;
        let cancel = CancellationToken::new();
        tokio::spawn(run_scrobble_worker(
            channels.listenbrainz,
            channels.lastfm,
            Arc::clone(&state.app_config),
            Arc::clone(&state.http_clients),
            Arc::clone(&state.subsonic_users),
            ScrobbleWorkerConfig { lastfm_base_url: String::new(), backoff_base: Duration::from_millis(200) },
            cancel.clone(),
        ));
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 0, "predecessor job must not land on the successor account");
        let fresh = ScrobbleEvent { epoch: state.subsonic_users.epoch("music:alice-id"), ..event.clone() };
        state.subsonic_users.fire_scrobble(&fresh);
        assert!(wait_for_requests(&mock, 1).await, "fresh job sends");
        let requests = mock.requests();
        assert_eq!(requests[0].header("authorization"), Some("Token new-token"));
        cancel.cancel();
    }

    #[tokio::test]
    async fn retry_heap_rejects_beyond_the_capacity_and_accepts_after_a_pop() {
        // The cap is a plain heap-length check, so it is tested
        // directly: waiting on a mock request count cannot tell
        // whether the worker scheduled the next retry yet.
        let mut heap = std::collections::BinaryHeap::new();
        let mut last_drop_warn = None;
        let due = tokio::time::Instant::now() + Duration::from_secs(60);
        let capacity = super::SCROBBLE_CHANNEL_CAPACITY as u64;
        for seq in 0..capacity {
            assert!(
                super::push_delayed(
                    &mut heap,
                    super::ScrobbleProvider::ListenBrainz,
                    full_job(true),
                    due,
                    seq,
                    1,
                    &mut last_drop_warn,
                ),
                "retry {seq} fits the heap"
            );
        }
        assert_eq!(heap.len() as u64, capacity, "the heap holds a channel-full of retries");
        assert!(
            !super::push_delayed(
                &mut heap,
                super::ScrobbleProvider::ListenBrainz,
                full_job(true),
                due,
                capacity,
                1,
                &mut last_drop_warn,
            ),
            "one retry beyond the capacity drops"
        );
        assert_eq!(heap.len() as u64, capacity, "the dropped retry did not grow the heap");
        let popped = heap.pop().expect("the heap is not empty");
        assert!(
            super::push_delayed(
                &mut heap,
                super::ScrobbleProvider::ListenBrainz,
                popped.0.job,
                due,
                capacity + 1,
                popped.0.attempt + 1,
                &mut last_drop_warn,
            ),
            "a popped slot accepts the rescheduled retry"
        );
        assert_eq!(heap.len() as u64, capacity);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_listenbrainz_job_drops_after_token_replace() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("token-a"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        set_credentials(&fixture.state, Some("token-b"), None).await;
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 0, "a job queued for the old token never sends with the new token");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_listenbrainz_job_sends_with_unchanged_token() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("token-a"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 1).await, "unchanged token still sends");
        let requests = mock.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].header("authorization"), Some("Token token-a"));
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_listenbrainz_retry_drops_after_token_replace() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(503, "{}"), MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some(mock.url().to_string()), false);
        set_credentials(&state, Some("token-a"), None).await;
        let fixture = spawn_worker(state, holder, track_id, String::new());
        fire(&fixture, true);
        assert!(wait_for_requests(&mock, 1).await, "first attempt sends with the queued token");
        set_credentials(&fixture.state, Some("token-b"), None).await;
        advance_steps(60).await;
        assert_eq!(mock.request_count(), 1, "the retry never sends with the replaced token");
        fixture.cancel.cancel();
    }

    #[tokio::test(start_paused = true)]
    async fn queued_lastfm_job_drops_after_session_replace() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let mock = MockServer::start(vec![MockResponse::new(200, "{}")]).await;
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, None, Some(("session-a".to_string(), "lfuser".to_string()))).await;
        let fixture = spawn_worker(Arc::clone(&state), holder, track_id, mock.url().to_string());
        fire(&fixture, true);
        set_credentials(&fixture.state, None, Some(("session-b".to_string(), "lfuser".to_string()))).await;
        advance_steps(40).await;
        assert_eq!(mock.request_count(), 0, "a job queued for the old session never sends with the new session");
        fixture.cancel.cancel();
    }

    #[tokio::test]
    async fn forwarder_enqueues_nothing_without_a_connection_or_when_disabled() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), Some("http://127.0.0.1:9".to_string()), true);
        set_credentials(&state, None, None).await;
        let (forwarder, mut channels) = ScrobbleForwarder::with_state(
            Arc::clone(&holder),
            10,
            Arc::clone(&state.app_config),
            Arc::clone(&state.subsonic_users),
        );
        let event = ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id: track_id.clone(),
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: state.subsonic_users.epoch("music:alice-id"),
        };
        forwarder.on_scrobble(&event);
        assert!(channels.listenbrainz.try_recv().is_err(), "no ListenBrainz job without a connection");
        assert!(channels.lastfm.try_recv().is_err(), "no Last.fm job without a connection");

        // A connected but disabled provider also stays empty, while
        // the enabled provider receives its job.
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, Some("lb-token"), Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        let (forwarder, mut channels) =
            ScrobbleForwarder::with_state(holder, 10, Arc::clone(&state.app_config), Arc::clone(&state.subsonic_users));
        let event = ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
            epoch: state.subsonic_users.epoch("music:alice-id"),
        };
        forwarder.on_scrobble(&event);
        assert!(channels.listenbrainz.try_recv().is_err(), "no ListenBrainz job while the provider is disabled");
        assert!(channels.lastfm.try_recv().is_ok(), "the enabled connected provider receives its job");
    }

    #[test]
    fn lastfm_admission_applies_the_duration_rule() {
        for (duration, submission, expect_lastfm) in
            [(Some(30_u32), true, false), (Some(31_u32), true, true), (None, true, true), (Some(30_u32), false, true)]
        {
            let (holder, track_id) = fixture_holder(duration);
            let (forwarder, mut channels) = ScrobbleForwarder::with_capacity(holder, 10);
            forwarder.on_scrobble(&ScrobbleEvent {
                key: "music:alice-id".to_string(),
                username: "alice".to_string(),
                track_id,
                played_at_ms: 1_700_000_000_000,
                submission,
                epoch: 1,
            });
            assert!(channels.listenbrainz.try_recv().is_ok(), "ListenBrainz receives duration {duration:?}");
            assert_eq!(
                channels.lastfm.try_recv().is_ok(),
                expect_lastfm,
                "duration {duration:?} submission {submission} Last.fm admission"
            );
        }
    }

    #[tokio::test]
    async fn unloaded_state_loads_connections_before_admission() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let (holder, track_id) = fixture_holder(Some(200));
        let state = worker_state(dir.path(), None, true);
        set_credentials(&state, None, Some(("lf-session".to_string(), "lfuser".to_string()))).await;
        state.subsonic_users.flush_user("music:alice-id").await.expect("flush credentials");

        // A fresh store over the same directory stands for a restart:
        // the persisted connection exists, but nothing loaded it yet.
        let fresh = Arc::new(crate::api::model::SubsonicUserState::new({
            let root = dir.path().to_path_buf();
            move || root.clone()
        }));
        fresh.seed_accounts_for_test(&[("alice", Some("alice-id"))]);
        let epoch = fresh.epoch("music:alice-id");
        let (forwarder, mut channels) =
            ScrobbleForwarder::with_state(holder, 10, Arc::clone(&state.app_config), Arc::clone(&fresh));
        let event = ScrobbleEvent {
            key: "music:alice-id".to_string(),
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: false,
            epoch,
        };
        forwarder.on_scrobble(&event);
        assert!(channels.lastfm.try_recv().is_err(), "the synchronous admission drops while unloaded");

        let connections = fresh.scrobble_connections_loaded("music:alice-id", epoch).await;
        assert_eq!(
            connections,
            Some(crate::api::model::ScrobbleConnections {
                listenbrainz_connected: false,
                listenbrainz_connection_id: 0,
                lastfm_connected: true,
                lastfm_connection_id: 1,
            })
        );
        forwarder.on_scrobble(&event);
        assert!(channels.lastfm.try_recv().is_ok(), "the loaded connection enqueues the now playing report");
        assert_eq!(
            fresh.scrobble_connections_loaded("music:alice-id", epoch + 999).await,
            None,
            "a wrong epoch loads nothing"
        );
    }
}
