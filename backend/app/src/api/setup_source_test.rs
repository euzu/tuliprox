//! One-shot source test for the setup wizard: one click sends one request, never a retry. Only a Stalker portal can need
//! more, until the path of its API is found.

use crate::{
    api::setup_api::SetupModeState,
    model::{get_xtream_stream_url_base, Config, StalkerInputConfig},
    utils::request::{create_client_in, get_client_request},
};
use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use log::{error, info, warn};
use serde_json::json;
use shared::{
    model::{
        ConfigInputDto, InputFetchMethod, ProxyUserStatus, SetupSourceTestRequestDto, SetupSourceTestResponseDto,
        SetupSourceTestResult,
    },
    utils::{get_i64_from_serde_value, get_string_from_serde_value, sanitize_sensitive_info},
};
use std::{str::FromStr, sync::Arc, time::Duration};
use tokio::io::AsyncReadExt;
use tuliprox_core::utils::content_coding::{decode_response_to_identity, ContentCodingDetection};
use tuliprox_iptv::stalker::{
    client::StalkerApiClient,
    error::{StalkerError, StalkerErrorKind},
};
use url::Url;

const SOURCE_TEST_TIMEOUT: Duration = Duration::from_secs(15);
const XTREAM_BODY_LIMIT: u64 = 1024 * 1024;
const M3U_BODY_LIMIT: u64 = 64 * 1024;

fn outcome(result: SetupSourceTestResult, expires_at: Option<i64>) -> SetupSourceTestResponseDto {
    SetupSourceTestResponseDto { result, expires_at }
}

fn simple(result: SetupSourceTestResult) -> SetupSourceTestResponseDto { outcome(result, None) }

pub(super) async fn test_source(
    State(state): State<Arc<SetupModeState>>,
    Json(request): Json<SetupSourceTestRequestDto>,
) -> axum::response::Response {
    let input = &request.input;
    let supported = input.input_type.is_xtream() || input.input_type.is_m3u() || input.input_type.is_stalker();
    if !supported {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Only xtream, m3u and stalker inputs can be tested" })),
        )
            .into_response();
    }
    let Some(_permit) = state.try_acquire_source_test() else {
        return (StatusCode::CONFLICT, Json(json!({ "error": "A source test is already running" }))).into_response();
    };
    let client = match build_test_client() {
        Ok(client) => client,
        Err(err) => {
            error!("Setup source test: failed to build HTTP client: {}", sanitize_sensitive_info(&err));
            return Json(simple(SetupSourceTestResult::NotReachable)).into_response();
        }
    };
    let response = run_source_test(&client, input, SOURCE_TEST_TIMEOUT).await;
    info!("Setup source test finished with result {:?}", response.result);
    Json(response).into_response()
}

fn build_test_client() -> Result<reqwest::Client, String> {
    create_client_in(&Config::default()).http1_only().build().map_err(|err| err.to_string())
}

async fn run_source_test(
    client: &reqwest::Client,
    input: &ConfigInputDto,
    timeout: Duration,
) -> SetupSourceTestResponseDto {
    if let Ok(response) = tokio::time::timeout(timeout, dispatch_source_test(client, input)).await {
        response
    } else {
        warn!("Setup source test timed out");
        simple(SetupSourceTestResult::Timeout)
    }
}

async fn dispatch_source_test(client: &reqwest::Client, input: &ConfigInputDto) -> SetupSourceTestResponseDto {
    if input.input_type.is_xtream() {
        test_xtream(client, input).await
    } else if input.input_type.is_m3u() {
        test_m3u(client, input).await
    } else if input.input_type.is_stalker() {
        test_stalker(client, input).await
    } else {
        simple(SetupSourceTestResult::NotAPlaylist)
    }
}

fn parse_http_url(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw.trim()).ok()?;
    matches!(parsed.scheme(), "http" | "https").then_some(parsed)
}

fn send_get(client: &reqwest::Client, input: &ConfigInputDto, url: &Url) -> reqwest::RequestBuilder {
    get_client_request(client, InputFetchMethod::GET, Some(&input.headers), url, None, None, None)
}

/// The address can hold a login or a token anywhere, so it is not logged.
fn log_request_error(kind: &str, err: reqwest::Error) {
    warn!("Setup source test {kind} request failed: {}", err.without_url());
}

/// Reads at most `limit` bytes of the decoded body, the way a playlist download decodes it.
async fn read_body_limited(response: reqwest::Response, limit: u64) -> Result<Vec<u8>, String> {
    let decoded = decode_response_to_identity(response, ContentCodingDetection::DeclaredOrLegacyTextMagic)
        .await
        .map_err(|_| "unreadable content coding".to_string())?;
    let mut bytes = Vec::new();
    // Only the kind of an error: its text can hold the address.
    decoded.body.take(limit).read_to_end(&mut bytes).await.map_err(|err| err.kind().to_string())?;
    Ok(bytes)
}

async fn test_xtream(client: &reqwest::Client, input: &ConfigInputDto) -> SetupSourceTestResponseDto {
    let Some(base_url) = parse_http_url(&input.url) else {
        return simple(SetupSourceTestResult::InvalidAddress);
    };
    let base = base_url.as_str().trim_end_matches('/');
    let username = input.username.as_deref().unwrap_or_default();
    let password = input.password.as_deref().unwrap_or_default();
    let request_url = get_xtream_stream_url_base(base, username, password);
    let Some(parsed_url) = parse_http_url(&request_url) else {
        return simple(SetupSourceTestResult::InvalidAddress);
    };
    let response = match send_get(client, input, &parsed_url).send().await {
        Ok(response) => response,
        Err(err) => {
            log_request_error("xtream", err);
            return simple(SetupSourceTestResult::NotReachable);
        }
    };
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return simple(SetupSourceTestResult::WrongLogin);
    }
    if status.is_server_error() {
        return simple(SetupSourceTestResult::NotReachable);
    }
    let body = match read_body_limited(response, XTREAM_BODY_LIMIT).await {
        Ok(body) => body,
        Err(err) => {
            warn!("Setup source test xtream body could not be read: {err}");
            return simple(SetupSourceTestResult::NotReachable);
        }
    };
    classify_xtream_body(&body)
}

fn classify_xtream_body(bytes: &[u8]) -> SetupSourceTestResponseDto {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return simple(SetupSourceTestResult::NotAPlaylist);
    };
    let Some(user_info) = value.get("user_info").filter(|item| item.is_object()) else {
        return simple(SetupSourceTestResult::NotAPlaylist);
    };
    let auth = user_info.get("auth").and_then(get_i64_from_serde_value);
    if auth == Some(0) {
        return simple(SetupSourceTestResult::WrongLogin);
    }
    let exp_date = user_info.get("exp_date").and_then(get_i64_from_serde_value);
    let status = user_info
        .get("status")
        .and_then(get_string_from_serde_value)
        .and_then(|text| ProxyUserStatus::from_str(&text).ok());
    if auth.is_none() && status.is_none() && exp_date.is_none() {
        return simple(SetupSourceTestResult::NotAPlaylist);
    }
    match status {
        Some(ProxyUserStatus::Banned | ProxyUserStatus::Disabled) => {
            return simple(SetupSourceTestResult::AccountDisabled);
        }
        Some(ProxyUserStatus::Expired) => return outcome(SetupSourceTestResult::AccountExpired, exp_date),
        _ => {}
    }
    if let Some(exp) = exp_date {
        if exp < chrono::Utc::now().timestamp() {
            return outcome(SetupSourceTestResult::AccountExpired, Some(exp));
        }
    }
    outcome(SetupSourceTestResult::Ok, exp_date)
}

async fn test_m3u(client: &reqwest::Client, input: &ConfigInputDto) -> SetupSourceTestResponseDto {
    let Some(url) = parse_http_url(&input.url) else {
        return simple(SetupSourceTestResult::InvalidAddress);
    };
    let response = match send_get(client, input, &url).send().await {
        Ok(response) => response,
        Err(err) => {
            log_request_error("m3u", err);
            return simple(SetupSourceTestResult::NotReachable);
        }
    };
    let status = response.status();
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return simple(SetupSourceTestResult::WrongLogin);
    }
    if status == StatusCode::NOT_FOUND || status.is_server_error() {
        return simple(SetupSourceTestResult::NotReachable);
    }
    if !status.is_success() {
        return simple(SetupSourceTestResult::NotAPlaylist);
    }
    match read_body_limited(response, M3U_BODY_LIMIT).await {
        Ok(bytes) => {
            if is_playlist(&bytes) {
                simple(SetupSourceTestResult::Ok)
            } else {
                simple(SetupSourceTestResult::NotAPlaylist)
            }
        }
        Err(err) => {
            warn!("Setup source test m3u body could not be read: {err}");
            simple(SetupSourceTestResult::NotReachable)
        }
    }
}

fn is_playlist(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_start();
    let without_bom = trimmed.strip_prefix('\u{FEFF}').unwrap_or(trimmed);
    let start = without_bom.trim_start();
    start.starts_with("#EXTM3U") || start.lines().any(|line| line.starts_with("#EXTINF"))
}

async fn test_stalker(client: &reqwest::Client, input: &ConfigInputDto) -> SetupSourceTestResponseDto {
    if parse_http_url(&input.url).is_none() {
        return simple(SetupSourceTestResult::InvalidAddress);
    }
    let dto = input.stalker.clone().unwrap_or_default();
    let mut config = StalkerInputConfig::from(&dto);
    config.username.clone_from(&input.username);
    config.password.clone_from(&input.password);
    let api_client = match StalkerApiClient::new(client.clone(), input.url.trim().to_string(), config) {
        Ok(api_client) => api_client,
        Err(err) => {
            warn!("Setup source test stalker client build failed with kind {:?}", err.kind());
            return simple(map_stalker_error(&err));
        }
    };
    match api_client.handshake().await {
        Ok(_) => simple(SetupSourceTestResult::Ok),
        Err(err) => {
            warn!("Setup source test stalker handshake failed with kind {:?}", err.kind());
            simple(map_stalker_error(&err))
        }
    }
}

fn map_stalker_error(err: &StalkerError) -> SetupSourceTestResult {
    if let StalkerError::PortalBodyError { code, .. } = err {
        if matches!(*code, 44 | 440..=449) {
            return SetupSourceTestResult::AccountDisabled;
        }
    }
    if err.is_token_rejected() {
        return SetupSourceTestResult::WrongLogin;
    }
    match err {
        StalkerError::HandshakeFailed { message, .. } if message.contains("timed out") => {
            SetupSourceTestResult::Timeout
        }
        StalkerError::BadStatus { status, .. } if *status == 404 || *status >= 500 => {
            SetupSourceTestResult::NotReachable
        }
        StalkerError::BadStatus { .. } => SetupSourceTestResult::NotAPlaylist,
        StalkerError::Io(io) if io.kind() == std::io::ErrorKind::TimedOut => SetupSourceTestResult::Timeout,
        _ => match err.kind() {
            StalkerErrorKind::Auth => SetupSourceTestResult::WrongLogin,
            StalkerErrorKind::Transient => SetupSourceTestResult::NotReachable,
            StalkerErrorKind::Protocol | StalkerErrorKind::Capacity => SetupSourceTestResult::NotAPlaylist,
            StalkerErrorKind::Config => SetupSourceTestResult::InvalidAddress,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{
        setup_api::{
            run_setup_server, setup_router, SetupCompleteRequestDto, SetupModeState, SetupWebUserCredentialDto,
        },
        test_support::stalker_portal::{spawn_stalker_mock_server_with, StalkerMockConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use serde_json::json;
    use shared::model::{AppConfigDto, InputType, StalkerEndpointPreference, StalkerInputConfigDto, StalkerMagPreset};
    use std::{
        fmt::Write as _,
        net::SocketAddr,
        sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Mutex as StdMutex,
        },
        time::Instant,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
        task::JoinHandle,
    };
    use tower::ServiceExt;

    #[derive(Clone)]
    enum TestResponse {
        Reply { status: u16, headers: Vec<(String, String)>, body: Vec<u8> },
        Gated { status: u16, body: Vec<u8>, gate: Arc<AtomicBool> },
        Endless,
        Hang,
    }

    fn reply(status: u16, body: &str) -> TestResponse {
        TestResponse::Reply { status, headers: Vec::new(), body: body.as_bytes().to_vec() }
    }

    fn json_reply(status: u16, body: &str) -> TestResponse {
        TestResponse::Reply {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body: body.as_bytes().to_vec(),
        }
    }

    type Responder = Arc<dyn Fn() -> TestResponse + Send + Sync>;

    struct TestServer {
        base_url: String,
        request_count: Arc<AtomicUsize>,
        targets: Arc<StdMutex<Vec<String>>>,
        task: JoinHandle<()>,
    }

    impl TestServer {
        fn request_count(&self) -> usize { self.request_count.load(Ordering::SeqCst) }

        fn targets(&self) -> Vec<String> { self.targets.lock().expect("targets lock").clone() }
    }

    impl Drop for TestServer {
        fn drop(&mut self) { self.task.abort(); }
    }

    async fn spawn_test_server(responder: Responder) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind test server");
        let addr = listener.local_addr().expect("test server addr");
        let request_count = Arc::new(AtomicUsize::new(0));
        let targets = Arc::new(StdMutex::new(Vec::new()));
        let counter = Arc::clone(&request_count);
        let recorded = Arc::clone(&targets);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let responder = Arc::clone(&responder);
                let counter = Arc::clone(&counter);
                let recorded = Arc::clone(&recorded);
                tokio::spawn(async move { handle_connection(stream, responder, counter, recorded).await });
            }
        });
        TestServer { base_url: format!("http://{addr}"), request_count, targets, task }
    }

    async fn spawn_reply_server(response: TestResponse) -> TestServer {
        spawn_test_server(Arc::new(move || response.clone())).await
    }

    async fn handle_connection(
        mut stream: TcpStream,
        responder: Responder,
        counter: Arc<AtomicUsize>,
        targets: Arc<StdMutex<Vec<String>>>,
    ) {
        let request_line = read_request_line(&mut stream).await;
        counter.fetch_add(1, Ordering::SeqCst);
        if let Some(line) = &request_line {
            targets.lock().expect("targets lock").push(line.clone());
        }
        match responder() {
            TestResponse::Reply { status, headers, body } => {
                write_reply(&mut stream, status, &headers, &body).await;
            }
            TestResponse::Gated { status, body, gate } => {
                while !gate.load(Ordering::SeqCst) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                write_reply(&mut stream, status, &[], &body).await;
            }
            TestResponse::Endless => write_endless(&mut stream).await,
            TestResponse::Hang => tokio::time::sleep(Duration::from_secs(60)).await,
        }
    }

    async fn read_request_line(stream: &mut TcpStream) -> Option<String> {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 1024];
        loop {
            match tokio::time::timeout(Duration::from_secs(5), stream.read(&mut chunk)).await {
                Ok(Ok(0) | Err(_)) | Err(_) => break,
                Ok(Ok(count)) => {
                    buffer.extend_from_slice(chunk.get(..count).unwrap_or_default());
                    if buffer.windows(4).any(|window| window == b"\r\n\r\n") || buffer.len() > 64 * 1024 {
                        break;
                    }
                }
            }
        }
        String::from_utf8_lossy(&buffer).lines().next().map(ToString::to_string)
    }

    async fn write_reply(stream: &mut TcpStream, status: u16, headers: &[(String, String)], body: &[u8]) {
        let mut head = format!("HTTP/1.1 {status} X\r\n");
        for (name, value) in headers {
            head.push_str(name);
            head.push_str(": ");
            head.push_str(value);
            head.push_str("\r\n");
        }
        let _ = write!(head, "Content-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(body).await;
        let _ = stream.flush().await;
    }

    async fn write_endless(stream: &mut TcpStream) {
        let head =
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100000000\r\nConnection: close\r\n\r\n";
        if stream.write_all(head.as_bytes()).await.is_err() {
            return;
        }
        let mut block = vec![b'x'; 8192];
        if let Some(prefix) = block.get_mut(..8) {
            prefix.copy_from_slice(b"#EXTM3U\n");
        }
        loop {
            if stream.write_all(&block).await.is_err() {
                break;
            }
        }
    }

    async fn wait_for_count(server: &TestServer, expected: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while server.request_count() < expected {
            assert!(Instant::now() < deadline, "server did not receive {expected} request(s)");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn test_client() -> reqwest::Client { reqwest::Client::builder().no_proxy().build().expect("test client") }

    fn xtream_input(url: &str) -> ConfigInputDto {
        ConfigInputDto {
            input_type: InputType::Xtream,
            url: url.to_string(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..Default::default()
        }
    }

    fn m3u_input(url: &str) -> ConfigInputDto {
        ConfigInputDto { input_type: InputType::M3u, url: url.to_string(), ..Default::default() }
    }

    fn xtream_body(auth: i64, status: &str, exp_date: i64) -> String {
        json!({ "user_info": { "auth": auth, "status": status, "exp_date": exp_date } }).to_string()
    }

    #[tokio::test]
    async fn xtream_results_match_the_status_and_body() {
        let now = chrono::Utc::now().timestamp();
        let future = now + 3600;
        let past = now - 3600;
        let cases: Vec<(TestResponse, SetupSourceTestResult, Option<i64>)> = vec![
            (json_reply(200, &xtream_body(1, "Active", future)), SetupSourceTestResult::Ok, Some(future)),
            (json_reply(200, &xtream_body(1, "Trial", future)), SetupSourceTestResult::Ok, Some(future)),
            (json_reply(200, &xtream_body(0, "Active", future)), SetupSourceTestResult::WrongLogin, None),
            (json_reply(401, &xtream_body(1, "Active", future)), SetupSourceTestResult::WrongLogin, None),
            (json_reply(403, &xtream_body(1, "Active", future)), SetupSourceTestResult::WrongLogin, None),
            (json_reply(500, &xtream_body(1, "Active", future)), SetupSourceTestResult::NotReachable, None),
            (reply(200, "<html>nope</html>"), SetupSourceTestResult::NotAPlaylist, None),
            (json_reply(200, "{\"foo\":1}"), SetupSourceTestResult::NotAPlaylist, None),
            (json_reply(404, "{\"foo\":1}"), SetupSourceTestResult::NotAPlaylist, None),
            (json_reply(200, &xtream_body(1, "Expired", past)), SetupSourceTestResult::AccountExpired, Some(past)),
            (json_reply(200, &xtream_body(1, "Active", past)), SetupSourceTestResult::AccountExpired, Some(past)),
            (json_reply(200, &xtream_body(1, "Banned", future)), SetupSourceTestResult::AccountDisabled, None),
            (json_reply(200, &xtream_body(1, "Disabled", future)), SetupSourceTestResult::AccountDisabled, None),
        ];
        for (response, expected, expected_expires) in cases {
            let server = spawn_reply_server(response).await;
            let input = xtream_input(&server.base_url);
            let result = run_source_test(&test_client(), &input, Duration::from_secs(5)).await;
            assert_eq!(result.result, expected);
            assert_eq!(result.expires_at, expected_expires);
            assert_eq!(server.request_count(), 1);
        }
    }

    #[tokio::test]
    async fn xtream_password_is_url_encoded() {
        let future = chrono::Utc::now().timestamp() + 3600;
        let server = spawn_reply_server(json_reply(200, &xtream_body(1, "Active", future))).await;
        let mut input = xtream_input(&server.base_url);
        input.username = Some("us er".to_string());
        input.password = Some("p&ss#word".to_string());
        let result = run_source_test(&test_client(), &input, Duration::from_secs(5)).await;
        assert_eq!(result.result, SetupSourceTestResult::Ok);
        assert_eq!(server.request_count(), 1);
        let targets = server.targets();
        assert_eq!(targets.len(), 1);
        let target = targets.first().expect("one recorded target");
        assert!(target.contains("username=us+er"), "{target}");
        assert!(target.contains("password=p%26ss%23word"), "{target}");
        assert!(!target.contains("p&ss#word"), "{target}");
    }

    #[tokio::test]
    async fn xtream_closed_port_is_not_reachable() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind probe listener");
        let addr = listener.local_addr().expect("probe addr");
        drop(listener);
        let input = xtream_input(&format!("http://{addr}"));
        let result = run_source_test(&test_client(), &input, Duration::from_secs(5)).await;
        assert_eq!(result.result, SetupSourceTestResult::NotReachable);
    }

    #[tokio::test]
    async fn m3u_results_match_the_status_and_body() {
        let mut bom_body = vec![0xEF, 0xBB, 0xBF];
        bom_body.extend_from_slice(b" \n #EXTM3U\n#EXTINF:0,t\n");
        let cases: Vec<(TestResponse, SetupSourceTestResult)> = vec![
            (reply(200, "#EXTM3U\n#EXTINF:0,t\n"), SetupSourceTestResult::Ok),
            (TestResponse::Reply { status: 200, headers: Vec::new(), body: bom_body }, SetupSourceTestResult::Ok),
            (reply(200, "# comment\n#EXTINF:0,t\n"), SetupSourceTestResult::Ok),
            (reply(200, "#EXTM3U\n"), SetupSourceTestResult::Ok),
            (reply(401, "#EXTM3U\n"), SetupSourceTestResult::WrongLogin),
            (reply(403, "#EXTM3U\n"), SetupSourceTestResult::WrongLogin),
            (reply(404, "#EXTM3U\n"), SetupSourceTestResult::NotReachable),
            (reply(500, "#EXTM3U\n"), SetupSourceTestResult::NotReachable),
            (reply(200, "<html>nope</html>"), SetupSourceTestResult::NotAPlaylist),
            (reply(200, ""), SetupSourceTestResult::NotAPlaylist),
        ];
        for (response, expected) in cases {
            let server = spawn_reply_server(response).await;
            let input = m3u_input(&server.base_url);
            let result = run_source_test(&test_client(), &input, Duration::from_secs(5)).await;
            assert_eq!(result.result, expected);
            assert_eq!(result.expires_at, None);
            assert_eq!(server.request_count(), 1);
        }
    }

    #[test]
    fn an_account_without_any_data_is_no_success() {
        for body in [r#"{"user_info":{}}"#, r#"{"user_info":{"auth":"maybe"}}"#] {
            assert_eq!(classify_xtream_body(body.as_bytes()).result, SetupSourceTestResult::NotAPlaylist, "{body}");
        }
        for body in
            [r#"{"user_info":{"auth":1}}"#, r#"{"user_info":{"auth":"1"}}"#, r#"{"user_info":{"status":"Active"}}"#]
        {
            assert_eq!(classify_xtream_body(body.as_bytes()).result, SetupSourceTestResult::Ok, "{body}");
        }
    }

    #[tokio::test]
    async fn m3u_endless_body_stops_after_the_limit() {
        let server = spawn_reply_server(TestResponse::Endless).await;
        let input = m3u_input(&server.base_url);
        let started = Instant::now();
        let result = run_source_test(&test_client(), &input, Duration::from_secs(10)).await;
        assert_eq!(result.result, SetupSourceTestResult::Ok);
        assert!(started.elapsed() < Duration::from_secs(5), "elapsed {:?}", started.elapsed());
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn m3u_gzip_body_is_decoded() {
        let body: Vec<u8> = vec![
            31, 139, 8, 0, 0, 0, 0, 0, 2, 255, 83, 118, 141, 8, 241, 53, 14, 229, 82, 6, 210, 158, 126, 110, 86, 6, 58,
            37, 92, 0, 47, 228, 58, 39, 20, 0, 0, 0,
        ];
        let response = TestResponse::Reply {
            status: 200,
            headers: vec![("Content-Encoding".to_string(), "gzip".to_string())],
            body,
        };
        let server = spawn_reply_server(response).await;
        let input = m3u_input(&server.base_url);
        let result = run_source_test(&test_client(), &input, Duration::from_secs(5)).await;
        assert_eq!(result.result, SetupSourceTestResult::Ok);
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn xtream_and_m3u_time_out_with_a_short_limit() {
        for use_xtream in [true, false] {
            let server = spawn_reply_server(TestResponse::Hang).await;
            let input = if use_xtream { xtream_input(&server.base_url) } else { m3u_input(&server.base_url) };
            let started = Instant::now();
            let result = run_source_test(&test_client(), &input, Duration::from_millis(150)).await;
            assert_eq!(result.result, SetupSourceTestResult::Timeout);
            assert!(started.elapsed() < Duration::from_secs(5), "elapsed {:?}", started.elapsed());
            wait_for_count(&server, 1).await;
            assert_eq!(server.request_count(), 1);
        }
    }

    #[tokio::test]
    async fn invalid_addresses_answer_without_a_request() {
        let client = test_client();
        let cases = [
            m3u_input("/tmp/playlist.m3u"),
            m3u_input(""),
            xtream_input("ftp://provider.example"),
            ConfigInputDto { input_type: InputType::Stalker, url: "file:///portal".to_string(), ..Default::default() },
        ];
        for input in cases {
            let result = run_source_test(&client, &input, Duration::from_secs(5)).await;
            assert_eq!(result.result, SetupSourceTestResult::InvalidAddress);
        }
    }

    #[tokio::test]
    async fn stalker_handshake_against_the_mock_portal_is_ok() {
        let portal = spawn_stalker_mock_server_with(StalkerMockConfig::default()).await;
        let mut input = ConfigInputDto {
            input_type: InputType::Stalker,
            url: portal.base_url.clone(),
            username: Some("user".to_string()),
            password: Some("pass".to_string()),
            ..Default::default()
        };
        input.stalker = Some(StalkerInputConfigDto {
            mag_preset: StalkerMagPreset::GenericSafe,
            endpoint_preference: StalkerEndpointPreference::ServerLoad,
            ..Default::default()
        });
        let result = run_source_test(&test_client(), &input, Duration::from_secs(10)).await;
        assert_eq!(result.result, SetupSourceTestResult::Ok);
    }

    fn router_state() -> Result<(tempfile::TempDir, String, axum::Router), Box<dyn std::error::Error>> {
        let web = tempfile::tempdir()?;
        std::fs::write(web.path().join("index.html"), "setup")?;
        let state = SetupModeState::test_state(web.path().to_path_buf(), web.path(), None);
        let token = state.setup_token().to_string();
        Ok((web, token, setup_router(state)))
    }

    fn source_test_request(input: &ConfigInputDto, token: &str) -> Result<Request<Body>, Box<dyn std::error::Error>> {
        let body = serde_json::to_string(&SetupSourceTestRequestDto { input: input.clone() })?;
        Ok(Request::post("/api/v1/setup/test-source")
            .header("content-type", "application/json")
            .header(shared::utils::HEADER_SETUP_TOKEN, token)
            .body(Body::from(body))?)
    }

    async fn spawn_gated_server(body: &str) -> (TestServer, Arc<AtomicBool>) {
        let gate = Arc::new(AtomicBool::new(false));
        let opened = Arc::clone(&gate);
        let body = body.as_bytes().to_vec();
        let server = spawn_test_server(Arc::new(move || TestResponse::Gated {
            status: 200,
            body: body.clone(),
            gate: Arc::clone(&opened),
        }))
        .await;
        (server, gate)
    }

    #[tokio::test]
    async fn handler_answers_the_test_result() -> Result<(), Box<dyn std::error::Error>> {
        let server = spawn_reply_server(reply(200, "#EXTM3U\n#EXTINF:0,t\n")).await;
        let (_web, token, router) = router_state()?;
        let response = router.clone().oneshot(source_test_request(&m3u_input(&server.base_url), &token)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes)?, json!({ "result": "ok" }));
        assert_eq!(server.request_count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn handler_rejects_an_unsupported_input_type() -> Result<(), Box<dyn std::error::Error>> {
        let server = spawn_reply_server(reply(200, "#EXTM3U\n")).await;
        let (_web, token, router) = router_state()?;
        let mut input = m3u_input(&server.base_url);
        input.input_type = InputType::Library;
        let response = router.clone().oneshot(source_test_request(&input, &token)?).await?;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes)?.get("error").is_some());
        assert_eq!(server.request_count(), 0);
        Ok(())
    }

    #[tokio::test]
    async fn second_test_gets_conflict_while_the_first_is_running() -> Result<(), Box<dyn std::error::Error>> {
        let (server, gate) = spawn_gated_server("#EXTM3U\n").await;
        let (_web, token, router) = router_state()?;
        let input = m3u_input(&server.base_url);
        let first_request = source_test_request(&input, &token)?;
        let first_router = router.clone();
        let first = tokio::spawn(async move { first_router.oneshot(first_request).await });
        wait_for_count(&server, 1).await;
        let second = router.clone().oneshot(source_test_request(&input, &token)?).await?;
        assert_eq!(second.status(), StatusCode::CONFLICT);
        let bytes = to_bytes(second.into_body(), usize::MAX).await?;
        assert!(serde_json::from_slice::<serde_json::Value>(&bytes)?.get("error").is_some());
        gate.store(true, Ordering::SeqCst);
        let first_response = first.await.expect("first test task")?;
        assert_eq!(first_response.status(), StatusCode::OK);
        assert_eq!(server.request_count(), 1, "the rejected test never reaches the provider");
        Ok(())
    }

    #[tokio::test]
    async fn next_test_works_after_an_aborted_request() -> Result<(), Box<dyn std::error::Error>> {
        let (server, gate) = spawn_gated_server("#EXTM3U\n").await;
        let (_web, token, router) = router_state()?;
        let input = m3u_input(&server.base_url);
        let first_request = source_test_request(&input, &token)?;
        let first_router = router.clone();
        let first = tokio::spawn(async move { first_router.oneshot(first_request).await });
        wait_for_count(&server, 1).await;
        first.abort();
        let _ = first.await;
        gate.store(true, Ordering::SeqCst);
        let response = router.clone().oneshot(source_test_request(&input, &token)?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), usize::MAX).await?;
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&bytes)?, json!({ "result": "ok" }));
        assert_eq!(server.request_count(), 2);
        Ok(())
    }

    #[tokio::test]
    async fn setup_server_stays_up_until_the_setup_is_complete() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let state = SetupModeState::test_state(temp.path().to_path_buf(), temp.path(), None);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let limit = Duration::from_millis(50);
        let server_task = tokio::spawn(run_setup_server(listener, setup_router(state), shutdown_rx, limit));
        tokio::time::sleep(limit * 6).await;
        assert!(!server_task.is_finished(), "the limit counts only after the setup");
        shutdown_tx.send(()).map_err(|()| "the server is gone")?;
        tokio::time::timeout(Duration::from_secs(5), server_task).await???;
        Ok(())
    }

    #[tokio::test]
    async fn setup_port_is_released_while_a_client_holds_an_idle_connection() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let web = temp.path().join("web");
        tokio::fs::create_dir_all(&web).await?;
        tokio::fs::write(web.join("index.html"), "setup").await?;
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let state = SetupModeState::test_state(web, temp.path(), Some(shutdown_tx));
        let token = state.setup_token().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr: SocketAddr = listener.local_addr()?;
        let server_task =
            tokio::spawn(run_setup_server(listener, setup_router(state), shutdown_rx, Duration::from_secs(2)));
        let client = test_client();
        let health = client
            .get(format!("http://{addr}/healthcheck"))
            .header(shared::utils::HEADER_SETUP_TOKEN, &token)
            .send()
            .await?;
        assert_eq!(health.status().as_u16(), 200);
        let _ = health.text().await?;
        let started = Instant::now();
        let complete = SetupCompleteRequestDto {
            app_config: AppConfigDto::default(),
            web_users: vec![SetupWebUserCredentialDto {
                username: "admin".to_string(),
                password: "password123".to_string(),
            }],
        };
        let response = client
            .post(format!("http://{addr}/api/v1/setup/complete"))
            .header(shared::utils::HEADER_SETUP_TOKEN, &token)
            .json(&complete)
            .send()
            .await?;
        assert_eq!(response.status().as_u16(), 200);
        let _ = response.text().await?;
        let joined = tokio::time::timeout(Duration::from_secs(10), server_task)
            .await
            .expect("setup server stopped within the bound")
            .expect("setup server task");
        joined.expect("setup server result");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "port released after {:?} despite the idle connection",
            started.elapsed()
        );
        let rebound = TcpListener::bind(addr).await?;
        drop(rebound);
        drop(client);
        Ok(())
    }
}
