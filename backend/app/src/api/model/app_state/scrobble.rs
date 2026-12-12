//! Forwarding of Subsonic scrobbles to `ListenBrainz` and `Last.fm`.
//!
//! The hook runs synchronously in the request path: it resolves the
//! track from the current index snapshot and hands one job to a
//! bounded channel without ever blocking. One worker task owns the
//! network calls, so a slow service cannot stall a scrobble request
//! and retries never sleep in front of fresh jobs: a failed
//! submission waits in a delay heap until its backoff expires.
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

/// Jobs the channel holds before the hook starts dropping scrobbles.
pub const SCROBBLE_CHANNEL_CAPACITY: usize = 1000;

/// Per-request timeout for every outgoing scrobble call.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Total sends of one submission, first try included.
const MAX_ATTEMPTS: u32 = 5;

/// `Last.fm` accepts scrobbles of tracks longer than this many seconds.
const LASTFM_MIN_DURATION_SECS: u32 = 30;

/// `Last.fm` body error for an invalid session key.
const LASTFM_ERROR_INVALID_SESSION: i64 = 9;

/// `Last.fm` body error for rate limiting. It arrives with HTTP 200,
/// so the body code is the only signal.
const LASTFM_ERROR_RATE_LIMIT: i64 = 29;

/// One resolved scrobble, ready to send. Resolution happens in the
/// hook so the worker never touches the index.
#[derive(Debug, Clone, PartialEq)]
pub struct ScrobbleJob {
    pub username: String,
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
}

/// Resolves the track metadata of one event from the index snapshot.
/// Returns None for a track that left the index or has no artist.
fn resolve_job(index: &MusicIndex, event: &ScrobbleEvent) -> Option<ScrobbleJob> {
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
        username: event.username.clone(),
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
    })
}

/// The scrobble hook. `on_scrobble` only resolves metadata and does a
/// `try_send`; a full channel drops the job and counts the drop.
pub struct ScrobbleForwarder {
    tx: mpsc::Sender<ScrobbleJob>,
    index: Arc<MusicIndexHolder>,
    dropped: AtomicU64,
    last_drop_warn_ms: AtomicU64,
}

impl ScrobbleForwarder {
    /// A forwarder on a channel of the given capacity, plus the
    /// receiver the worker drains.
    pub fn with_capacity(index: Arc<MusicIndexHolder>, capacity: usize) -> (Arc<Self>, mpsc::Receiver<ScrobbleJob>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Arc::new(Self { tx, index, dropped: AtomicU64::new(0), last_drop_warn_ms: AtomicU64::new(0) }), rx)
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
        let index = self.index.load();
        let Some(job) = resolve_job(&index, event) else { return };
        if self.tx.try_send(job).is_err() {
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
                LASTFM_ERROR_RATE_LIMIT => SendOutcome::Retryable(retry_after(headers)),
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
            let body = response.text().await.unwrap_or_default();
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
    let body = response.text().await.map_err(|_err| ScrobbleHttpError)?;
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
    let body = response.text().await.map_err(|_err| ScrobbleHttpError)?;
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
    let body = response.text().await.map_err(|_err| ScrobbleHttpError)?;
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
            let body = response.text().await.unwrap_or_default();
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

/// Sends one job to every enabled service the user connected. The
/// answer is the delay after which the caller sends it again, when a
/// submission still has attempts left. Now playing never retries.
async fn process_attempt(
    job: &ScrobbleJob,
    attempt: u32,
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
    if !scrobbling.listenbrainz.enabled && !scrobbling.lastfm.enabled {
        return None;
    }
    let data = match users.snapshot(&job.username).await {
        Ok(data) => data,
        Err(err) => {
            log::warn!("Scrobble forwarding for {} skipped: {err}", job.username);
            return None;
        }
    };
    let client = http_clients.default.load_full();
    let mut retryable = false;
    let mut retry_after: Option<Duration> = None;
    if scrobbling.listenbrainz.enabled {
        if let Some(token) = data.listenbrainz_token.as_deref() {
            match send_listenbrainz(&client, &scrobbling.listenbrainz.api_url, token, job).await {
                SendOutcome::Retryable(asked) => {
                    retryable = true;
                    retry_after = retry_after.max(asked);
                }
                SendOutcome::Done | SendOutcome::Drop | SendOutcome::InvalidSession => {}
            }
        }
    }
    if scrobbling.lastfm.enabled {
        let credentials =
            (scrobbling.lastfm.api_key.as_deref(), scrobbling.lastfm.api_secret.as_deref(), data.lastfm.as_ref());
        if let (Some(api_key), Some(api_secret), Some(session)) = credentials {
            let long_enough = !job.submission || job.duration_secs.is_some_and(|secs| secs > LASTFM_MIN_DURATION_SECS);
            if long_enough {
                let outcome =
                    send_lastfm(&client, &config.lastfm_base_url, api_key, api_secret, &session.session_key, job).await;
                match outcome {
                    SendOutcome::Retryable(asked) => {
                        retryable = true;
                        retry_after = retry_after.max(asked);
                    }
                    SendOutcome::InvalidSession => {
                        log::warn!("Last.fm session of {} is invalid; disconnecting it", job.username);
                        if let Err(err) = users
                            .update(&job.username, |data| {
                                data.lastfm = None;
                                Ok(())
                            })
                            .await
                        {
                            log::warn!("Could not clear the Last.fm session of {}: {err}", job.username);
                        }
                    }
                    SendOutcome::Done | SendOutcome::Drop => {}
                }
            }
        }
    }
    if !job.submission || !retryable || attempt + 1 >= MAX_ATTEMPTS {
        return None;
    }
    Some(backoff_delay(attempt, retry_after, config.backoff_base))
}

/// Drains the channel until `cancel` fires or the sender side closes.
/// Retries wait in a delay heap, so a failing service never sleeps
/// in front of fresh jobs.
pub async fn run_scrobble_worker(
    mut rx: mpsc::Receiver<ScrobbleJob>,
    app_config: Arc<AppConfig>,
    http_clients: Arc<HttpClients>,
    users: Arc<SubsonicUserState>,
    config: ScrobbleWorkerConfig,
    cancel: CancellationToken,
) {
    let mut heap: BinaryHeap<std::cmp::Reverse<DelayedJob>> = BinaryHeap::new();
    let mut seq: u64 = 0;
    loop {
        let next_due = heap.peek().map(|entry| entry.0.due);
        tokio::select! {
            () = cancel.cancelled() => break,
            received = rx.recv() => {
                if let Some(job) = received {
                    seq += 1;
                    let retry = process_attempt(&job, 0, &app_config, &http_clients, &users, &config).await;
                    if let Some(delay) = retry {
                        heap.push(std::cmp::Reverse(DelayedJob {
                            due: tokio::time::Instant::now() + delay,
                            seq,
                            attempt: 1,
                            job,
                        }));
                    }
                } else {
                    while let Some(std::cmp::Reverse(delayed)) = heap.pop() {
                        let _ = process_attempt(&delayed.job, delayed.attempt, &app_config, &http_clients, &users, &config).await;
                    }
                    break;
                }
            }
            () = sleep_until(next_due) => {
                if let Some(std::cmp::Reverse(delayed)) = heap.pop() {
                    let retry = process_attempt(&delayed.job, delayed.attempt, &app_config, &http_clients, &users, &config).await;
                    if let Some(delay) = retry {
                        heap.push(std::cmp::Reverse(DelayedJob {
                            due: tokio::time::Instant::now() + delay,
                            seq: delayed.seq,
                            attempt: delayed.attempt + 1,
                            job: delayed.job,
                        }));
                    }
                }
            }
        }
    }
}

/// Builds the forwarder, starts its worker, and returns the hook to
/// register on the user state store.
pub fn spawn_scrobble_forwarder(
    index: Arc<MusicIndexHolder>,
    app_config: Arc<AppConfig>,
    http_clients: Arc<HttpClients>,
    users: Arc<SubsonicUserState>,
    cancel: CancellationToken,
) -> Arc<ScrobbleForwarder> {
    let (forwarder, rx) = ScrobbleForwarder::with_capacity(index, SCROBBLE_CHANNEL_CAPACITY);
    tokio::spawn(run_scrobble_worker(rx, app_config, http_clients, users, ScrobbleWorkerConfig::default(), cancel));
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
    }

    impl MockResponse {
        pub fn new(status: u16, body: impl Into<String>) -> Self {
            Self { status, headers: Vec::new(), body: body.into() }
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
                        let _ = socket.write_all(response.body.as_bytes()).await;
                        let _ = socket.shutdown().await;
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
        lastfm_params, lastfm_sign, listenbrainz_payload,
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
            username: "alice".to_string(),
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
        let dirs =
            vec![MusicScanDir { path: "/lib".to_string(), content_type: shared::model::LibraryContentType::Music }];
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
        create_test_app_state(config)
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
        let (forwarder, rx) = ScrobbleForwarder::with_capacity(holder, 1000);
        let cancel = CancellationToken::new();
        tokio::spawn(run_scrobble_worker(
            rx,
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
            .update("alice", |data| {
                data.listenbrainz_token = listenbrainz_token.map(str::to_string);
                data.lastfm = lastfm.map(|(session_key, username)| LastFmSessionData { session_key, username });
                Ok(())
            })
            .await
            .expect("credentials");
    }

    fn fire(fixture: &WorkerFixture, submission: bool) {
        fixture.forwarder.on_scrobble(&ScrobbleEvent {
            username: "alice".to_string(),
            track_id: fixture.track_id.clone(),
            played_at_ms: 1_700_000_000_000,
            submission,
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
        let (forwarder, _rx) = ScrobbleForwarder::with_capacity(holder, 2);
        let event = ScrobbleEvent {
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
        };
        forwarder.on_scrobble(&event);
        forwarder.on_scrobble(&event);
        forwarder.on_scrobble(&event);
        assert_eq!(forwarder.dropped(), 1);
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
        let (forwarder, rx) = ScrobbleForwarder::with_capacity(holder, 1000);
        let tokens = state.cancel_tokens.load();
        let cancel = tokens.subsonic.clone();
        tokio::spawn(run_scrobble_worker(
            rx,
            Arc::clone(&state.app_config),
            Arc::clone(&state.http_clients),
            Arc::clone(&state.subsonic_users),
            ScrobbleWorkerConfig::default(),
            cancel.clone(),
        ));
        // A reload with the scheduler flag cancels this token.
        tokens.scheduler.cancel();
        forwarder.on_scrobble(&ScrobbleEvent {
            username: "alice".to_string(),
            track_id,
            played_at_ms: 1_700_000_000_000,
            submission: true,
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
            let data = fixture.state.subsonic_users.snapshot("alice").await.expect("snapshot");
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
}
