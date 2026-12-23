use crate::{
    frame::{FrameDecoder, FrameValidator},
    hls_probe::{extract_account_token, parse_key_tag, parse_map_tag, HlsDownloadContext, HlsKeyState},
    protocol::RunId,
    TestkitError,
};
use bytes::BytesMut;
use futures::StreamExt;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use tokio::sync::watch;
use url::Url;

const SEGMENT_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const MANIFEST_RELOAD_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const MANIFEST_RELOAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(30);
/// Consecutive `503 Service Unavailable` manifest responses a player reloads through. With the
/// reload interval this is about 3 seconds, the time hls.js keeps retrying a live media playlist.
const MANIFEST_UNAVAILABLE_RETRIES: usize = 6;

pub async fn read_segments(
    manifest_url: &str,
    expected_run_id: &RunId,
    expected_marker: u32,
    minimum_frames: u64,
    headers: &BTreeMap<String, String>,
) -> Result<u64, TestkitError> {
    let mut manifest_url = parse_manifest_url(manifest_url)?;
    let accounts = watch::Sender::default();
    read_playlist(&mut manifest_url, expected_run_id, expected_marker, minimum_frames, headers, &accounts).await
}

pub fn parse_manifest_url(manifest_url: &str) -> Result<Url, TestkitError> {
    Url::parse(manifest_url).map_err(|error| TestkitError::Configuration(error.to_string()))
}

/// Reads segments until `minimum_frames` were decoded. `manifest_url` is advanced to the media
/// playlist a player keeps reloading: the target of redirects and of a master playlist's first
/// variant. Continuing a playback from it never re-enters the entry URL, which would start a new
/// playback session. `accounts` collects the origin accounts whose segments were decoded and validated.
#[allow(clippy::too_many_lines)]
pub async fn read_playlist(
    manifest_url: &mut Url,
    expected_run_id: &RunId,
    expected_marker: u32,
    minimum_frames: u64,
    headers: &BTreeMap<String, String>,
    accounts: &watch::Sender<BTreeSet<String>>,
) -> Result<u64, TestkitError> {
    let client = reqwest::Client::builder().http1_only().build()?;
    let mut frames = 0;
    let mut validator = FrameValidator::new(expected_run_id, expected_marker);
    // Live manifests are reloaded until enough frames were observed. Segment
    // identities are remembered across snapshots so a reload never replays a
    // segment that was already decoded.
    let mut consumed: HashSet<String> = HashSet::new();
    // Key and init state follow the player rule across reloads: a tag holds for every
    // following segment until the next tag of its kind replaces it.
    let mut key_state = HlsKeyState::Clear;
    let mut map_uri: Option<String> = None;
    let mut download = HlsDownloadContext::new(headers.clone())?;
    let deadline = tokio::time::Instant::now() + MANIFEST_RELOAD_DEADLINE;
    let mut unavailable_responses = 0;
    loop {
        let response = tokio::time::timeout_at(deadline, async {
            let response = request_with_headers(client.get(manifest_url.clone()), headers).send().await?;
            if response.status() == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                return Ok(None);
            }
            let response = response.error_for_status()?;
            let final_url = response.url().clone();
            Ok::<_, reqwest::Error>(Some((final_url, response.text().await?)))
        })
        .await
        .map_err(|_| TestkitError::Protocol("HLS manifest request exceeded overall deadline".to_owned()))??;
        let Some((final_url, manifest)) = response else {
            unavailable_responses += 1;
            if unavailable_responses > MANIFEST_UNAVAILABLE_RETRIES
                || tokio::time::timeout_at(deadline, tokio::time::sleep(MANIFEST_RELOAD_INTERVAL)).await.is_err()
            {
                return Err(TestkitError::Protocol(format!(
                    "HLS manifest stayed unavailable after {unavailable_responses} responses"
                )));
            }
            continue;
        };
        unavailable_responses = 0;
        *manifest_url = final_url;
        if let Some(variant) = first_variant_uri(&manifest) {
            *manifest_url =
                manifest_url.join(variant).map_err(|error| TestkitError::Configuration(error.to_string()))?;
            continue;
        }
        // Walk the snapshot in order so tag state evolves through already consumed segments
        // exactly as it does through new ones.
        let mut media_sequence = 0_u64;
        for raw_line in manifest.lines() {
            let line = raw_line.trim();
            if let Some(rest) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                media_sequence = rest.trim().parse().unwrap_or(0);
                continue;
            }
            if line.starts_with("#EXT-X-KEY:") {
                key_state = parse_key_tag(line)?;
                continue;
            }
            if line.starts_with("#EXT-X-MAP:") {
                map_uri = Some(parse_map_tag(line)?);
                continue;
            }
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let segment = line.to_owned();
            let segment_sequence = media_sequence;
            media_sequence = media_sequence.saturating_add(1);
            if !consumed.insert(segment.clone()) {
                continue;
            }
            let segment_url =
                manifest_url.join(&segment).map_err(|error| TestkitError::Configuration(error.to_string()))?;
            let response = tokio::time::timeout_at(deadline, async {
                request_with_headers(client.get(segment_url), headers).send().await?.error_for_status()
            })
            .await
            .map_err(|_| TestkitError::Protocol("HLS segment request exceeded overall deadline".to_owned()))??;
            let mut body_bytes = BytesMut::new();
            let mut body = response.bytes_stream();
            loop {
                let chunk =
                    match tokio::time::timeout_at(deadline, tokio::time::timeout(SEGMENT_IDLE_TIMEOUT, body.next()))
                        .await
                    {
                        Ok(Ok(Some(chunk))) => chunk?,
                        Ok(Ok(None)) => break,
                        Ok(Err(_)) => return Err(TestkitError::Protocol("HLS segment idle timeout".to_owned())),
                        Err(_) => return Err(TestkitError::Protocol("HLS read exceeded overall deadline".to_owned())),
                    };
                body_bytes.extend_from_slice(&chunk);
            }
            let encrypted = matches!(key_state, HlsKeyState::Aes { .. });
            let plaintext = tokio::time::timeout_at(
                deadline,
                download.prepare_segment(
                    manifest_url,
                    &segment,
                    segment_sequence,
                    &key_state,
                    map_uri.as_deref(),
                    &body_bytes,
                ),
            )
            .await
            .map_err(|_| TestkitError::Protocol("HLS key or init request exceeded overall deadline".to_owned()))??;
            let mut segment_frames = 0_u64;
            for frame in FrameDecoder::default().push(&plaintext)? {
                validator.validate(&frame)?;
                segment_frames += 1;
            }
            if segment_frames == 0 {
                return Err(TestkitError::Protocol(if encrypted {
                    format!(
                        "HLS segment {segment} decrypts to no valid frame; the playlist key does not match the segment encryption"
                    )
                } else {
                    format!("HLS segment {segment} contains no valid frame")
                }));
            }
            if let Some(account) = extract_account_token(&plaintext) {
                accounts.send_if_modified(|seen| seen.insert(account));
            }
            frames += segment_frames;
            if frames >= minimum_frames {
                return Ok(frames);
            }
        }
        if frames >= minimum_frames {
            return Ok(frames);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(TestkitError::Protocol(format!(
                "HLS produced {frames} valid frames, expected at least {minimum_frames}"
            )));
        }
        if tokio::time::timeout_at(deadline, tokio::time::sleep(MANIFEST_RELOAD_INTERVAL)).await.is_err() {
            return Err(TestkitError::Protocol(format!(
                "HLS produced {frames} valid frames, expected at least {minimum_frames}"
            )));
        }
    }
}

/// URI of the first `#EXT-X-STREAM-INF` variant, or `None` for a media playlist.
fn first_variant_uri(manifest: &str) -> Option<&str> {
    let mut lines = manifest.lines().map(str::trim);
    lines.find(|line| line.starts_with("#EXT-X-STREAM-INF"))?;
    lines.find(|line| !line.is_empty() && !line.starts_with('#'))
}

fn request_with_headers(
    mut request: reqwest::RequestBuilder,
    headers: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{frame::Frame, protocol::OriginStreamId};
    use axum::{
        body::Body,
        extract::OriginalUri,
        http::{HeaderMap, StatusCode},
        response::{IntoResponse, Response},
        routing::get,
        Router,
    };
    use bytes::BytesMut;
    use std::sync::Arc;
    use tokio::{net::TcpListener, sync::Mutex};

    #[test]
    fn manifest_entries_exclude_directives() {
        let entries = "#EXTM3U\n#EXTINF:1,\n0.ts\n"
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect::<Vec<_>>();
        assert_eq!(entries, vec!["0.ts"]);
    }

    #[test]
    fn master_playlist_resolves_to_first_variant() {
        let master =
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n\nvariant/a.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2\nb.m3u8\n";
        assert_eq!(first_variant_uri(master), Some("variant/a.m3u8"));
        assert_eq!(first_variant_uri("#EXTM3U\n#EXTINF:1,\n0.ts\n"), None);
    }

    #[tokio::test]
    async fn forwards_actor_headers_to_manifest_and_segments() -> Result<(), TestkitError> {
        let run_id = RunId::new("hls-auth");
        let mut payload = BytesMut::new();
        Frame::synthetic(&run_id, &OriginStreamId::new("segment"), 17, 0).encode(&mut payload)?;
        let payload = Arc::new(payload.freeze());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().fallback(get({
            let payload = Arc::clone(&payload);
            let requests = Arc::clone(&requests);
            move |headers: HeaderMap, uri: OriginalUri| {
                let payload = Arc::clone(&payload);
                let requests = Arc::clone(&requests);
                async move {
                    if headers.get("x-testkit-token").and_then(|value| value.to_str().ok()) != Some("accepted") {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    requests.lock().await.push(uri.path().to_owned());
                    match uri.path() {
                        "/index.m3u8" => "#EXTM3U\n#EXTINF:1,\nsegment.ts\n".into_response(),
                        "/segment.ts" => Response::new(Body::from(payload.as_ref().clone())),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let headers = BTreeMap::from([(String::from("x-testkit-token"), String::from("accepted"))]);
        let received = read_segments(&format!("http://{address}/index.m3u8"), &run_id, 17, 1, &headers).await?;
        server.abort();

        assert_eq!(received, 1);
        assert_eq!(requests.lock().await.as_slice(), ["/index.m3u8", "/segment.ts"]);
        Ok(())
    }

    async fn serve_manifest_after_unavailable(
        unavailable_responses: usize,
    ) -> Result<(String, Arc<Mutex<usize>>, tokio::task::JoinHandle<()>), TestkitError> {
        let run_id = RunId::new("hls-retry");
        let mut payload = BytesMut::new();
        Frame::synthetic(&run_id, &OriginStreamId::new("segment"), 17, 0).encode(&mut payload)?;
        let payload = Arc::new(payload.freeze());
        let manifest_requests = Arc::new(Mutex::new(0_usize));
        let app = Router::new().fallback(get({
            let manifest_requests = Arc::clone(&manifest_requests);
            move |uri: OriginalUri| {
                let payload = Arc::clone(&payload);
                let manifest_requests = Arc::clone(&manifest_requests);
                async move {
                    match uri.path() {
                        "/index.m3u8" => {
                            let mut count = manifest_requests.lock().await;
                            *count += 1;
                            if *count <= unavailable_responses {
                                StatusCode::SERVICE_UNAVAILABLE.into_response()
                            } else {
                                "#EXTM3U\n#EXTINF:1,\nsegment.ts\n".into_response()
                            }
                        }
                        "/segment.ts" => Response::new(Body::from(payload.as_ref().clone())),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((format!("http://{address}/index.m3u8"), manifest_requests, server))
    }

    #[tokio::test]
    async fn reloads_manifest_after_transient_unavailable_response() -> Result<(), TestkitError> {
        let (url, manifest_requests, server) = serve_manifest_after_unavailable(1).await?;
        let received = read_segments(&url, &RunId::new("hls-retry"), 17, 1, &BTreeMap::new()).await;
        server.abort();

        assert_eq!(received?, 1);
        assert_eq!(*manifest_requests.lock().await, 2);
        Ok(())
    }

    #[tokio::test]
    async fn fails_after_bounded_manifest_unavailable_retries() -> Result<(), TestkitError> {
        let (url, manifest_requests, server) = serve_manifest_after_unavailable(usize::MAX).await?;
        let received = read_segments(&url, &RunId::new("hls-retry"), 17, 1, &BTreeMap::new()).await;
        server.abort();

        assert!(received.is_err());
        assert_eq!(*manifest_requests.lock().await, MANIFEST_UNAVAILABLE_RETRIES + 1);
        Ok(())
    }

    fn frame_bytes(run: &RunId, sequence: u64) -> Result<bytes::Bytes, TestkitError> {
        let mut out = BytesMut::new();
        Frame::synthetic(run, &OriginStreamId::new("hls-presentation-17"), 17, sequence).encode(&mut out)?;
        Ok(out.freeze())
    }

    fn encrypted_frame(run: &RunId, sequence: u64, account: &str) -> Result<bytes::Bytes, TestkitError> {
        use crate::hls_probe::{account_iv, account_key, encrypt_aes128_cbc_pkcs7};
        let plaintext = frame_bytes(run, sequence)?;
        Ok(bytes::Bytes::from(encrypt_aes128_cbc_pkcs7(&plaintext, &account_key(account), &account_iv(account))?))
    }

    fn key_tag(account: &str) -> String {
        use crate::hls_probe::{account_iv, format_iv};
        format!("#EXT-X-KEY:METHOD=AES-128,URI=\"key-{account}.bin\",IV={}", format_iv(&account_iv(account)))
    }

    async fn spawn_playlist_server(
        playlist: String,
        bodies: std::collections::HashMap<String, bytes::Bytes>,
    ) -> Result<(String, tokio::task::JoinHandle<()>), TestkitError> {
        let playlist = Arc::new(playlist);
        let bodies = Arc::new(bodies);
        let app = Router::new().fallback(get(move |uri: OriginalUri| {
            let playlist = Arc::clone(&playlist);
            let bodies = Arc::clone(&bodies);
            async move {
                let path = uri.path().trim_start_matches('/');
                if path == "index.m3u8" {
                    return playlist.as_str().to_owned().into_response();
                }
                match bodies.get(path) {
                    Some(bytes) => Response::new(Body::from(bytes.clone())),
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/index.m3u8", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok((url, server))
    }

    fn key_bodies() -> std::collections::HashMap<String, bytes::Bytes> {
        use crate::hls_probe::account_key;
        std::collections::HashMap::from([
            ("key-input-a.bin".to_owned(), bytes::Bytes::copy_from_slice(&account_key("input-a"))),
            ("key-input-b.bin".to_owned(), bytes::Bytes::copy_from_slice(&account_key("input-b"))),
        ])
    }

    #[tokio::test]
    async fn decrypts_segments_with_the_playlist_key() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist = format!("#EXTM3U\n{}\n#EXTINF:1,\n0.ts\n", key_tag("input-a"));
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), encrypted_frame(&run, 0, "input-a")?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 1, &BTreeMap::new()).await;
        server.abort();
        assert_eq!(received?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn wrong_playlist_key_fails_the_segment() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist = format!("#EXTM3U\n{}\n#EXTINF:1,\n0.ts\n", key_tag("input-a"));
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), encrypted_frame(&run, 0, "input-b")?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 1, &BTreeMap::new()).await;
        server.abort();
        let message = format!("{}", received.expect_err("the wrong key must fail"));
        assert!(message.contains("decryption") || message.contains("no valid frame"), "unexpected failure: {message}");
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_switch_to_clear_reads_through_method_none() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist = format!(
            "#EXTM3U\n{}\n#EXTINF:1,\n0.ts\n#EXT-X-DISCONTINUITY\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\n1.ts\n",
            key_tag("input-a")
        );
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), encrypted_frame(&run, 0, "input-a")?);
        bodies.insert("1.ts".to_owned(), frame_bytes(&run, 1)?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 2, &BTreeMap::new()).await;
        server.abort();
        assert_eq!(received?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn clear_segment_without_method_none_fails() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist =
            format!("#EXTM3U\n{}\n#EXTINF:1,\n0.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1,\n1.ts\n", key_tag("input-a"));
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), encrypted_frame(&run, 0, "input-a")?);
        bodies.insert("1.ts".to_owned(), frame_bytes(&run, 1)?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 2, &BTreeMap::new()).await;
        server.abort();
        let message = format!("{}", received.expect_err("a clear segment behind an AES key must fail"));
        assert!(message.contains("decryption") || message.contains("no valid frame"), "unexpected failure: {message}");
        Ok(())
    }

    #[tokio::test]
    async fn encrypted_segment_without_key_tag_fails() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist = "#EXTM3U\n#EXTINF:1,\n0.ts\n#EXTINF:1,\n1.ts\n".to_owned();
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), frame_bytes(&run, 0)?);
        bodies.insert("1.ts".to_owned(), encrypted_frame(&run, 1, "input-b")?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 2, &BTreeMap::new()).await;
        server.abort();
        let message = format!("{}", received.expect_err("ciphertext without a key tag must fail"));
        assert!(message.contains("no valid frame"), "unexpected failure: {message}");
        Ok(())
    }

    #[tokio::test]
    async fn key_change_mid_playlist_switches_decryption() -> Result<(), TestkitError> {
        let run = RunId::new("hls-key");
        let playlist = format!(
            "#EXTM3U\n{}\n#EXTINF:1,\n0.ts\n#EXT-X-DISCONTINUITY\n{}\n#EXTINF:1,\n1.ts\n",
            key_tag("input-a"),
            key_tag("input-b")
        );
        let mut bodies = key_bodies();
        bodies.insert("0.ts".to_owned(), encrypted_frame(&run, 0, "input-a")?);
        bodies.insert("1.ts".to_owned(), encrypted_frame(&run, 1, "input-b")?);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 2, &BTreeMap::new()).await;
        server.abort();
        assert_eq!(received?, 2);
        Ok(())
    }

    #[tokio::test]
    async fn fmp4_segment_reads_when_init_names_its_account() -> Result<(), TestkitError> {
        use crate::hls_probe::{init_segment, media_segment};
        let run = RunId::new("hls-key");
        let playlist = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n0.m4s\n".to_owned();
        let bodies = std::collections::HashMap::from([
            ("init.mp4".to_owned(), init_segment("input-a")),
            ("0.m4s".to_owned(), media_segment("input-a", 0, &frame_bytes(&run, 0)?)),
        ]);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 1, &BTreeMap::new()).await;
        server.abort();
        assert_eq!(received?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn wrong_init_segment_fails_the_segment() -> Result<(), TestkitError> {
        use crate::hls_probe::{init_segment, media_segment};
        let run = RunId::new("hls-key");
        let playlist = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n0.m4s\n".to_owned();
        let bodies = std::collections::HashMap::from([
            ("init.mp4".to_owned(), init_segment("input-b")),
            ("0.m4s".to_owned(), media_segment("input-a", 0, &frame_bytes(&run, 0)?)),
        ]);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 1, &BTreeMap::new()).await;
        server.abort();
        let message = format!("{}", received.expect_err("a foreign init segment must fail"));
        assert!(message.contains("init segment mismatch"), "unexpected failure: {message}");
        Ok(())
    }

    #[tokio::test]
    async fn fmp4_segment_without_map_tag_fails() -> Result<(), TestkitError> {
        use crate::hls_probe::media_segment;
        let run = RunId::new("hls-key");
        let playlist = "#EXTM3U\n#EXTINF:1,\n0.m4s\n".to_owned();
        let bodies = std::collections::HashMap::from([(
            "0.m4s".to_owned(),
            media_segment("input-a", 0, &frame_bytes(&run, 0)?),
        )]);
        let (url, server) = spawn_playlist_server(playlist, bodies).await?;
        let received = read_segments(&url, &run, 17, 1, &BTreeMap::new()).await;
        server.abort();
        let message = format!("{}", received.expect_err("an fMP4 segment without EXT-X-MAP must fail"));
        assert!(message.contains("EXT-X-MAP"), "unexpected failure: {message}");
        Ok(())
    }
}
