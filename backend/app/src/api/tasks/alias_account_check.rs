use crate::{
    api::model::AppState,
    iptv::xtream::{get_xtream_stream_url_base, xtream_login_once},
    model::{is_input_expired_at, ConfigInput, ConfigInputAlias, ConfigInputFlags, InputSource, ProxyRoute},
};
use chrono::Utc;
use log::{debug, warn};
use shared::{
    model::{ProviderAccountIdentity, ProviderAccountInfoSource},
    utils::{sanitize_sensitive_info, PROVIDER_SCHEME_PREFIX},
};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tuliprox_jobs::{JobContext, JobOutcome};
use tuliprox_repository::{
    alias_check_times, is_alias_check_due, provider_account_identity_hash, ProviderAccountObservationCommit,
};

const MIN_DELAY_SECS: u64 = 1;
const MAX_DELAY_SECS: u64 = 15;
const MAX_ERROR_LEN: usize = 200;

struct AliasCandidate {
    input_name: Arc<str>,
    alias_name: Arc<str>,
    alias_input: ConfigInput,
    login_url: String,
    username: String,
    password: String,
    identity: ProviderAccountIdentity,
    route: ProxyRoute,
    last_check_at: Option<i64>,
}

pub(in crate::api) async fn run_alias_account_check(app_state: &Arc<AppState>, ctx: &JobContext) -> JobOutcome {
    let delay = Duration::from_secs(fastrand::u64(MIN_DELAY_SECS..=MAX_DELAY_SECS));
    run_alias_account_check_with_options(app_state, ctx, delay, Utc::now().timestamp()).await
}

pub(in crate::api) async fn run_alias_account_check_with_options(
    app_state: &Arc<AppState>,
    ctx: &JobContext,
    delay: Duration,
    now: i64,
) -> JobOutcome {
    // Without the on-disk store a restart forgets the check times and logs in again right away.
    if !app_state.app_config.config.load().storage_dir.trim().is_empty()
        && !app_state.provider_account_info.is_persistent()
    {
        warn!("Skipping alias account check: the provider account info store could not be opened");
        return JobOutcome::succeeded();
    }

    let shutdown = app_state.cancel_tokens.load().scheduler.clone();
    if !delay.is_zero() {
        tokio::select! {
            biased;
            () = ctx.cancelled() => return JobOutcome::cancelled(),
            () = shutdown.cancelled() => return JobOutcome::cancelled(),
            () = tokio::time::sleep(delay) => {}
        }
    }
    if ctx.is_cancelled() || shutdown.is_cancelled() {
        return JobOutcome::cancelled();
    }

    let sources = app_state.app_config.sources.load_full();
    let Some(candidate) = select_next_alias_candidate(app_state, &sources, now) else {
        debug!("Alias account check found no eligible alias");
        return JobOutcome::succeeded();
    };

    match app_state.provider_account_info.mark_alias_check_attempt(
        &app_state.app_config.sources,
        &candidate.input_name,
        &candidate.alias_name,
        candidate.identity,
        now,
    ) {
        Ok(true) => {}
        Ok(false) => return JobOutcome::succeeded(),
        Err(err) => {
            warn!(
                "Failed to record alias check timestamp for {}/{}: {err}",
                candidate.input_name, candidate.alias_name
            );
            return JobOutcome::failed("Failed to persist alias check state").without_retry();
        }
    }

    let Ok(base_source) = InputSource::for_input_in(&candidate.alias_input, None) else {
        return JobOutcome::succeeded();
    };
    let input_source = base_source.with_url(candidate.login_url).with_route(Some(&candidate.route));
    let login = Box::pin(xtream_login_once(&app_state.app_config, &candidate.route.clients.default, &input_source));
    let result = tokio::select! {
        biased;
        () = ctx.cancelled() => return JobOutcome::cancelled(),
        () = shutdown.cancelled() => return JobOutcome::cancelled(),
        result = login => result,
    };
    match result {
        Ok(info) => {
            app_state.record_provider_account_observation(
                Some(&candidate.input_name),
                &candidate.alias_name,
                candidate.identity,
                ProviderAccountObservationCommit {
                    status: info.status,
                    exp_date: info.exp_date,
                    max_connections: info.max_connections,
                    active_connections: info.active_connections,
                    source: ProviderAccountInfoSource::AliasCheck,
                    observed_at: Utc::now().timestamp(),
                },
            );
        }
        Err(err) => {
            let short_error = sanitize_alias_check_error(&err.to_string(), &candidate.username, &candidate.password);
            if let Err(store_err) = app_state.provider_account_info.record_alias_check_error(
                &app_state.app_config.sources,
                &candidate.input_name,
                &candidate.alias_name,
                candidate.identity,
                short_error,
            ) {
                warn!(
                    "Failed to record alias check error for {}/{}: {store_err}",
                    candidate.input_name, candidate.alias_name
                );
            }
        }
    }

    JobOutcome::succeeded()
}

fn select_next_alias_candidate(
    app_state: &AppState,
    sources: &crate::model::SourcesConfig,
    now: i64,
) -> Option<AliasCandidate> {
    let proxy_snapshot = app_state.proxy_snapshot();
    let info_snapshot = app_state.provider_account_info.snapshot();
    let check_times = alias_check_times(&info_snapshot);
    let now_u64 = u64::try_from(now).ok();

    let mut best: Option<AliasCandidate> = None;
    for input in &sources.inputs {
        if !input.enabled || !input.input_type.is_xtream() {
            continue;
        }
        if !input.options.as_ref().is_some_and(|opts| opts.has_flag(ConfigInputFlags::AliasAccountCheck)) {
            continue;
        }
        if app_state.maintenance.is_in_maintenance(&input.name) {
            continue;
        }
        for alias in input.aliases.iter().flatten() {
            let Some(candidate) = build_alias_candidate(input, alias, &proxy_snapshot, &check_times, now, now_u64)
            else {
                continue;
            };
            let is_older = match &best {
                None => true,
                Some(current) => candidate.last_check_at < current.last_check_at,
            };
            if is_older {
                best = Some(candidate);
                if best.as_ref().is_some_and(|c| c.last_check_at.is_none()) {
                    // `None` is the minimum possible key and config order is preserved.
                    return best;
                }
            }
        }
    }
    best
}

fn build_alias_candidate(
    input: &ConfigInput,
    alias: &ConfigInputAlias,
    proxy_snapshot: &crate::model::ProxySnapshot,
    check_times: &HashMap<&str, i64>,
    now: i64,
    now_u64: Option<u64>,
) -> Option<AliasCandidate> {
    if !alias.enabled {
        return None;
    }
    let expired = now_u64.map_or_else(|| alias.exp_date.is_some(), |ts| is_input_expired_at(alias.exp_date, ts));
    if expired {
        return None;
    }
    let (username, password) = alias.username.as_deref().zip(alias.password.as_deref())?;
    let route = proxy_snapshot.route_for_account(input, Some(alias.name.as_ref())).ok()?;
    let base_input_url = if alias.url.starts_with(PROVIDER_SCHEME_PREFIX) {
        input.get_resolve_provider(&alias.url)?;
        alias.url.clone()
    } else {
        input.resolve_url(&alias.url).ok()?.into_owned()
    };

    let identity = ProviderAccountIdentity::new(&alias.url, Some(username), Some(password));
    let last_check_at = check_times.get(provider_account_identity_hash(identity).as_str()).copied();
    if !is_alias_check_due(last_check_at, now) {
        return None;
    }

    Some(AliasCandidate {
        input_name: Arc::clone(&input.name),
        alias_name: Arc::clone(&alias.name),
        alias_input: input.as_input(alias),
        login_url: get_xtream_stream_url_base(&base_input_url, username, password),
        username: username.to_string(),
        password: password.to_string(),
        identity,
        route,
        last_check_at,
    })
}

fn sanitize_alias_check_error(raw: &str, username: &str, password: &str) -> String {
    let mut sanitized = sanitize_sensitive_info(raw).into_owned();
    for secret in [password, username] {
        if !secret.is_empty() {
            sanitized = sanitized.replace(secret, "***");
        }
    }
    let mut normalized = String::with_capacity(sanitized.len().min(MAX_ERROR_LEN));
    for word in sanitized.split_whitespace() {
        if !normalized.is_empty() {
            normalized.push(' ');
        }
        normalized.push_str(word);
        if normalized.chars().count() >= MAX_ERROR_LEN {
            break;
        }
    }
    if normalized.chars().count() > MAX_ERROR_LEN {
        let mut truncated: String = normalized.chars().take(MAX_ERROR_LEN.saturating_sub(3)).collect();
        truncated.push_str("...");
        truncated
    } else if normalized.is_empty() {
        "Alias check failed".to_string()
    } else {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use super::{run_alias_account_check, run_alias_account_check_with_options, sanitize_alias_check_error};
    use crate::{
        api::model::{create_test_app_state_with_system_jobs, update_app_state_sources},
        model::{Config, SourcesConfig},
    };
    use shared::model::{
        ConfigInputAliasDto, ConfigInputDto, ConfigInputOptionsDto, InputType, JobSourceDto, JobSourceKind, JobState,
        ProviderAccountInfoSource, SourcesConfigDto,
    };
    use std::{
        collections::VecDeque,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[derive(Clone)]
    struct MockResponse {
        status_line: &'static str,
        body: String,
    }

    struct FakeServer {
        base_url: String,
        requests: Arc<Mutex<Vec<String>>>,
        max_concurrent: Arc<AtomicUsize>,
    }

    impl FakeServer {
        async fn start(responses: Vec<MockResponse>, response_delay: Duration) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind fake server");
            let addr = listener.local_addr().expect("local addr");
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let active_requests = Arc::new(AtomicUsize::new(0));
            let max_concurrent = Arc::new(AtomicUsize::new(0));

            let q = Arc::clone(&queue);
            let reqs = Arc::clone(&requests);
            let active = Arc::clone(&active_requests);
            let max_c = Arc::clone(&max_concurrent);
            tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { return };
                    let q = Arc::clone(&q);
                    let reqs = Arc::clone(&reqs);
                    let active = Arc::clone(&active);
                    let max_c = Arc::clone(&max_c);
                    tokio::spawn(async move {
                        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                        max_c.fetch_max(current, Ordering::SeqCst);

                        let mut buf = [0_u8; 4096];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let raw = String::from_utf8_lossy(&buf[..n]);
                        reqs.lock().unwrap().push(raw.into_owned());

                        if !response_delay.is_zero() {
                            tokio::time::sleep(response_delay).await;
                        }

                        let reply = q.lock().unwrap().pop_front().unwrap_or(MockResponse {
                            status_line: "200 OK",
                            body: r#"{"user_info":{"status":"Active","max_connections":"2","active_cons":"1"}}"#
                                .to_string(),
                        });
                        let response = format!(
                            "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            reply.status_line,
                            reply.body.len(),
                            reply.body
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                        active.fetch_sub(1, Ordering::SeqCst);
                    });
                }
            });

            Self { base_url: format!("http://{addr}"), requests, max_concurrent }
        }

        fn request_count(&self) -> usize { self.requests.lock().unwrap().len() }
        fn raw_requests(&self) -> Vec<String> { self.requests.lock().unwrap().clone() }
        fn max_concurrent(&self) -> usize { self.max_concurrent.load(Ordering::SeqCst) }
    }

    fn ok_response(max_connections: &str) -> MockResponse {
        MockResponse {
            status_line: "200 OK",
            body: format!(
                r#"{{"user_info":{{"status":"Active","max_connections":"{max_connections}","active_cons":"1"}}}}"#
            ),
        }
    }

    fn alias_dto(
        name: &str,
        url: &str,
        user: &str,
        pass: &str,
        enabled: bool,
        exp_date: Option<i64>,
    ) -> ConfigInputAliasDto {
        ConfigInputAliasDto {
            name: name.into(),
            url: url.to_string(),
            username: Some(user.to_string()),
            password: Some(pass.to_string()),
            max_connections: 2,
            exp_date,
            enabled,
            ..Default::default()
        }
    }

    async fn setup_app(
        storage_dir: &str,
        url: &str,
        alias_check_enabled: bool,
        aliases: Vec<ConfigInputAliasDto>,
    ) -> Arc<crate::api::model::AppState> {
        let config = Config { storage_dir: storage_dir.to_string(), ..Config::default() };
        let app_state = create_test_app_state_with_system_jobs(config).await;
        update_app_state_sources(&app_state, sources_for(url, alias_check_enabled, aliases), None)
            .await
            .expect("update sources");
        app_state
    }

    fn sources_for(url: &str, alias_check_enabled: bool, aliases: Vec<ConfigInputAliasDto>) -> SourcesConfig {
        let dto = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: "prov-a".into(),
                input_type: InputType::Xtream,
                url: url.to_string(),
                username: Some("root-u".to_string()),
                password: Some("root-p".to_string()),
                max_connections: 5,
                enabled: true,
                options: Some(ConfigInputOptionsDto { alias_account_check: alias_check_enabled, ..Default::default() }),
                aliases: if aliases.is_empty() { None } else { Some(aliases) },
                ..Default::default()
            }],
            ..Default::default()
        };
        SourcesConfig::try_from(&dto).expect("valid sources")
    }

    struct RunningCheck {
        lane: tuliprox_jobs::JobLane<DirectRunner>,
        id: String,
        completion: tuliprox_jobs::JobWait,
    }

    struct DirectRunner {
        app_state: Arc<crate::api::model::AppState>,
        now: i64,
    }

    impl tuliprox_jobs::JobExecutor for DirectRunner {
        type Payload = ();
        fn run(
            &self,
            (): (),
            ctx: tuliprox_jobs::JobContext,
        ) -> impl std::future::Future<Output = tuliprox_jobs::JobOutcome> + Send {
            let app_state = Arc::clone(&self.app_state);
            let now = self.now;
            async move { run_alias_account_check_with_options(&app_state, &ctx, Duration::ZERO, now).await }
        }
    }

    async fn start_check_at(app_state: &Arc<crate::api::model::AppState>, now: i64) -> RunningCheck {
        let lane = tuliprox_jobs::JobLane::start(
            "test_alias_check",
            DirectRunner { app_state: Arc::clone(app_state), now },
            tuliprox_jobs::LaneSettings::default(),
            Arc::new(tuliprox_jobs::NoJobEvents),
            Arc::new(tuliprox_jobs::NoJobStore),
        )
        .await;
        let (accepted, completion) = lane
            .submit_and_wait(tuliprox_jobs::JobRequest::new((), JobSourceDto::new(JobSourceKind::Schedule), "test"))
            .expect("submit");
        RunningCheck { lane, id: accepted.id, completion }
    }

    async fn run_check_at(app_state: &Arc<crate::api::model::AppState>, now: i64) -> tuliprox_jobs::JobOutcome {
        use tuliprox_jobs::LaneHandle;
        let check = start_check_at(app_state, now).await;
        let job = check.completion.await.expect("job finishes");
        check.lane.shutdown();
        match job.state {
            JobState::Succeeded => tuliprox_jobs::JobOutcome::succeeded(),
            JobState::Cancelled => tuliprox_jobs::JobOutcome::cancelled(),
            _ => tuliprox_jobs::JobOutcome::failed(job.error.unwrap_or_default()),
        }
    }

    /// Answers with the response headers and then never sends the body. Reports once the headers are out.
    async fn stalling_server() -> (String, tokio::sync::oneshot::Receiver<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stalling server");
        let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else { return };
            let mut buf = [0_u8; 4096];
            let _ = socket.read(&mut buf).await;
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n";
            let _ = socket.write_all(headers.as_bytes()).await;
            let _ = sent_tx.send(());
            std::future::pending::<()>().await;
            drop(socket);
        });
        (base_url, sent_rx)
    }

    async fn app_with_stalling_alias(
        storage_dir: &str,
    ) -> (Arc<crate::api::model::AppState>, tokio::sync::oneshot::Receiver<()>) {
        let (base_url, headers_sent) = stalling_server().await;
        let aliases = vec![alias_dto("alias-1", &base_url, "u1", "p1", true, None)];
        (setup_app(storage_dir, &base_url, true, aliases).await, headers_sent)
    }

    #[tokio::test]
    async fn stalled_login_body_is_given_up_after_the_deadline() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app_state, headers_sent) = app_with_stalling_alias(&dir.path().to_string_lossy()).await;

        let check = start_check_at(&app_state, 1_700_000_000).await;
        headers_sent.await.expect("headers sent");
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let job = tokio::time::timeout(Duration::from_secs(600), check.completion)
            .await
            .expect("login must give up on its own")
            .expect("job finishes");

        // The timer wheel rounds deadlines up to the next millisecond.
        assert!(started.elapsed() <= Duration::from_millis(30_010), "took {:?}", started.elapsed());
        assert_eq!(job.state, JobState::Succeeded);
        let record = app_state.provider_account_info.get("prov-a", "alias-1").expect("alias-1 record");
        assert_eq!(record.observed_at, None);
        assert!(record.last_check_error.as_deref().is_some_and(|error| error.contains("timed out")), "{record:?}");
    }

    #[tokio::test]
    async fn stalled_login_stops_when_the_job_is_cancelled() {
        use tuliprox_jobs::LaneHandle;
        let dir = tempfile::tempdir().expect("tempdir");
        let (app_state, headers_sent) = app_with_stalling_alias(&dir.path().to_string_lossy()).await;

        let check = start_check_at(&app_state, 1_700_000_000).await;
        headers_sent.await.expect("headers sent");
        check.lane.cancel(&check.id).expect("cancel running job");
        let job = tokio::time::timeout(Duration::from_secs(5), check.completion)
            .await
            .expect("cancel must end the login")
            .expect("job finishes");

        assert_eq!(job.state, JobState::Cancelled);
    }

    #[tokio::test]
    async fn stalled_login_stops_on_shutdown() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (app_state, headers_sent) = app_with_stalling_alias(&dir.path().to_string_lossy()).await;

        let check = start_check_at(&app_state, 1_700_000_000).await;
        headers_sent.await.expect("headers sent");
        app_state.cancel_tokens.load().scheduler.cancel();
        let job = tokio::time::timeout(Duration::from_secs(5), check.completion)
            .await
            .expect("shutdown must end the login")
            .expect("job finishes");

        assert_eq!(job.state, JobState::Cancelled);
    }

    #[tokio::test]
    async fn rejected_login_keeps_old_values_and_records_the_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let rejected = [
            r#"{"user_info":{"auth":0}}"#,
            r#"{"user_info":{"auth":"0","status":"Active","max_connections":"9"}}"#,
            r#"{"user_info":{}}"#,
            r#"{"user_info":{"auth":1,"username":"u1"}}"#,
        ];
        let mut responses = vec![ok_response("3")];
        responses.extend(rejected.iter().map(|body| MockResponse { status_line: "200 OK", body: (*body).to_string() }));
        let server = FakeServer::start(responses, Duration::ZERO).await;
        let aliases = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;
        let mut now = 1_700_000_000;
        run_check_at(&app_state, now).await;
        let accepted = app_state.provider_account_info.get("prov-a", "alias-1").expect("accepted login");
        assert_eq!(accepted.max_connections, Some(3));

        for body in rejected {
            now += 86_400;
            run_check_at(&app_state, now).await;
            let record = app_state.provider_account_info.get("prov-a", "alias-1").expect("alias-1 record");
            assert!(record.last_check_error.is_some(), "{body} must count as a failed login: {record:?}");
            let mut expected = accepted.clone();
            expected.last_check_at = Some(now);
            expected.last_check_error.clone_from(&record.last_check_error);
            assert_eq!(record, expected, "{body}");
        }
        assert_eq!(server.request_count(), 5);
    }

    #[tokio::test]
    async fn aliases_with_the_same_credentials_are_checked_once_per_day() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![], Duration::ZERO).await;
        let now = 1_700_000_000;
        let aliases = vec![
            alias_dto("alias-1", &server.base_url, "u1", "p1", true, None),
            alias_dto("alias-2", &server.base_url, "u1", "p1", true, None),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        run_check_at(&app_state, now).await;
        run_check_at(&app_state, now + 60).await;
        assert_eq!(server.request_count(), 1, "one account, one login per day");

        run_check_at(&app_state, now + 86_400).await;
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn renamed_alias_is_not_checked_again_at_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![], Duration::ZERO).await;
        let now = 1_700_000_000;
        let before = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, before).await;
        run_check_at(&app_state, now).await;

        let after = vec![alias_dto("alias-renamed", &server.base_url, "u1", "p1", true, None)];
        update_app_state_sources(&app_state, sources_for(&server.base_url, true, after), None)
            .await
            .expect("rename alias");

        assert!(app_state.provider_account_info.get("prov-a", "alias-1").is_none());
        assert_eq!(
            app_state.provider_account_info.get("prov-a", "alias-renamed").and_then(|record| record.last_check_at),
            Some(now)
        );
        run_check_at(&app_state, now + 60).await;
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn oversized_login_response_is_rejected_without_being_parsed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let body = format!(r#"{{"user_info":{{"max_connections":"4"}},"padding":"{}"}}"#, "a".repeat(1024 * 1024));
        let server = FakeServer::start(vec![MockResponse { status_line: "200 OK", body }], Duration::ZERO).await;
        let aliases = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        run_check_at(&app_state, 1_700_000_000).await;

        assert_eq!(server.request_count(), 1);
        let record = app_state.provider_account_info.get("prov-a", "alias-1").expect("alias-1 record");
        assert_eq!(record.max_connections, None);
        assert_eq!(record.source, None);
        assert!(record.last_check_error.is_some());
    }

    #[tokio::test]
    async fn store_that_failed_to_open_sends_zero_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        // A directory in place of the database file makes opening the store fail.
        std::fs::create_dir(dir.path().join("provider_account_info.db")).expect("block db path");
        let server = FakeServer::start(vec![ok_response("3")], Duration::ZERO).await;
        let aliases = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        let outcome = run_check_at(&app_state, 1_700_000_000).await;

        assert_eq!(outcome.state, tuliprox_jobs::JobOutcomeState::Succeeded);
        assert_eq!(server.request_count(), 0);
    }

    #[tokio::test]
    async fn option_off_by_default_sends_zero_requests() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![ok_response("3")], Duration::ZERO).await;
        let aliases = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, false, aliases).await;

        let outcome = run_check_at(&app_state, 1_700_000_000).await;
        assert_eq!(outcome.state, tuliprox_jobs::JobOutcomeState::Succeeded);
        assert_eq!(server.request_count(), 0);
    }

    #[tokio::test]
    async fn disabled_expired_and_root_accounts_are_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![ok_response("3")], Duration::ZERO).await;
        let now = 1_700_000_000;
        let aliases = vec![
            alias_dto("alias-disabled", &server.base_url, "u1", "p1", false, None),
            alias_dto("alias-expired", &server.base_url, "u2", "p2", true, Some(now - 10)),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        let outcome = run_check_at(&app_state, now).await;
        assert_eq!(outcome.state, tuliprox_jobs::JobOutcomeState::Succeeded);
        assert_eq!(server.request_count(), 0, "root account, disabled alias, and expired alias must all be skipped");
    }

    #[tokio::test]
    async fn one_run_sends_one_request_and_next_run_picks_next_alias() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![ok_response("4"), ok_response("6")], Duration::ZERO).await;
        let now = 1_700_000_000;
        let aliases = vec![
            alias_dto("alias-1", &server.base_url, "u1", "p1", true, None),
            alias_dto("alias-2", &server.base_url, "u2", "p2", true, None),
            alias_dto("alias-3", &server.base_url, "u3", "p3", true, None),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        run_check_at(&app_state, now).await;
        assert_eq!(server.request_count(), 1);
        assert!(server.raw_requests()[0].contains("username=u1&password=p1"));

        let rec1 = app_state.provider_account_info.get("prov-a", "alias-1").expect("alias-1 stored");
        assert_eq!(rec1.max_connections, Some(4));
        assert_eq!(rec1.source, Some(ProviderAccountInfoSource::AliasCheck));
        assert_eq!(rec1.last_check_at, Some(now));

        // Second run right after skips alias-1 (< 24 h) and checks alias-2.
        run_check_at(&app_state, now + 60).await;
        assert_eq!(server.request_count(), 2);
        assert!(server.raw_requests()[1].contains("username=u2&password=p2"));

        let rec2 = app_state.provider_account_info.get("prov-a", "alias-2").expect("alias-2 stored");
        assert_eq!(rec2.max_connections, Some(6));
        assert_eq!(rec2.source, Some(ProviderAccountInfoSource::AliasCheck));
    }

    #[tokio::test]
    async fn after_reopen_account_checked_within_24h_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other_dir = tempfile::tempdir().expect("other tempdir");
        let storage = dir.path().to_string_lossy().to_string();
        let other_storage = other_dir.path().to_string_lossy().to_string();
        let server = FakeServer::start(vec![ok_response("3"), ok_response("5")], Duration::ZERO).await;
        let now = 1_700_000_000;
        let aliases = vec![alias_dto("alias-1", &server.base_url, "u1", "p1", true, None)];

        let app_state = setup_app(&storage, &server.base_url, true, aliases).await;
        run_check_at(&app_state, now).await;
        assert_eq!(server.request_count(), 1);

        // Reopen another storage_dir and reopen the original one from disk to simulate restart.
        app_state.provider_account_info.reopen(&other_storage).expect("open other storage");
        assert!(app_state.provider_account_info.get("prov-a", "alias-1").is_none());

        app_state.provider_account_info.reopen(&storage).expect("reopen original storage");
        app_state.provider_account_info.prune_for_sources(&app_state.app_config.sources).expect("prune after reopen");
        assert_eq!(
            app_state.provider_account_info.get("prov-a", "alias-1").and_then(|rec| rec.last_check_at),
            Some(now)
        );

        run_check_at(&app_state, now + 86_399).await;
        assert_eq!(server.request_count(), 1, "account checked < 24h ago must be skipped after reopen");

        run_check_at(&app_state, now + 86_400).await;
        assert_eq!(server.request_count(), 2, "account becomes eligible again at >= 24h");
    }

    #[tokio::test]
    async fn failed_http_401_invalid_json_and_missing_user_info_record_error_keep_alias_enabled_and_do_not_retry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(
            vec![
                MockResponse { status_line: "401 Unauthorized", body: "denied".to_string() },
                MockResponse { status_line: "200 OK", body: "not-json".to_string() },
                MockResponse { status_line: "200 OK", body: r#"{"server_info":{}}"#.to_string() },
            ],
            Duration::ZERO,
        )
        .await;
        let now = 1_700_000_000;
        let aliases = vec![
            alias_dto("alias-401", &server.base_url, "u1", "secret-pass-1", true, None),
            alias_dto("alias-bad-json", &server.base_url, "u2", "secret-pass-2", true, None),
            alias_dto("alias-no-info", &server.base_url, "u3", "secret-pass-3", true, None),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        run_check_at(&app_state, now).await;
        assert_eq!(server.request_count(), 1, "401 must not trigger fallback or retry");

        let rec1 = app_state.provider_account_info.get("prov-a", "alias-401").expect("alias-401 record");
        assert_eq!(rec1.last_check_at, Some(now));
        let err1 = rec1.last_check_error.as_deref().expect("error recorded");
        assert!(!err1.contains("secret-pass-1"), "error must not leak password: {err1}");

        // Next run picks alias-bad-json (alias-401 is throttled for 24h).
        run_check_at(&app_state, now + 10).await;
        assert_eq!(server.request_count(), 2);

        let rec2 = app_state.provider_account_info.get("prov-a", "alias-bad-json").expect("alias-bad-json record");
        assert_eq!(rec2.last_check_at, Some(now + 10));
        let err2 = rec2.last_check_error.as_deref().expect("json error recorded");
        assert!(!err2.contains("secret-pass-2"), "error must not leak password: {err2}");

        // Next run picks alias-no-info.
        run_check_at(&app_state, now + 20).await;
        assert_eq!(server.request_count(), 3);

        let rec3 = app_state.provider_account_info.get("prov-a", "alias-no-info").expect("alias-no-info record");
        assert_eq!(rec3.last_check_at, Some(now + 20));
        assert!(rec3.last_check_error.is_some());

        // Fourth run within 24h sends 0 requests (none of the failed aliases are retried).
        run_check_at(&app_state, now + 30).await;
        assert_eq!(server.request_count(), 3);

        // All aliases remain enabled in config and active_provider.
        let sources = app_state.app_config.sources.load();
        let input = sources.inputs.first().expect("input");
        for name in ["alias-401", "alias-bad-json", "alias-no-info"] {
            assert!(input.alias_by_name(name).expect("alias").enabled, "{name} must stay enabled");
        }
        assert!(app_state.active_provider.pending_account_observations().is_empty());
    }

    #[tokio::test]
    async fn concurrent_second_submission_does_not_run_in_parallel() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![ok_response("2"), ok_response("3")], Duration::from_millis(150)).await;
        let aliases = vec![
            alias_dto("alias-1", &server.base_url, "u1", "p1", true, None),
            alias_dto("alias-2", &server.base_url, "u2", "p2", true, None),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;

        let source = JobSourceDto::new(JobSourceKind::Schedule);
        let (acc1, comp1) = app_state.system_jobs.schedule_alias_account_check(source.clone()).expect("first");
        let (acc2, comp2) = app_state.system_jobs.schedule_alias_account_check(source).expect("second");
        assert_eq!(acc1.id, acc2.id, "second submission folds into active exclusive job");
        assert!(acc2.merged);

        // Both complete with Succeeded and only 1 request ran (never parallel).
        let (res1, res2) = tokio::join!(comp1, comp2);
        assert_eq!(res1.map(|j| j.state), Some(JobState::Succeeded));
        assert_eq!(res2.map(|j| j.state), Some(JobState::Succeeded));
        assert_eq!(server.max_concurrent(), 1);
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn random_delay_is_cancellable_by_shutdown() {
        struct CancelRunner(Arc<crate::api::model::AppState>);
        impl tuliprox_jobs::JobExecutor for CancelRunner {
            type Payload = ();
            fn run(
                &self,
                (): (),
                ctx: tuliprox_jobs::JobContext,
            ) -> impl std::future::Future<Output = tuliprox_jobs::JobOutcome> + Send {
                let app_state = Arc::clone(&self.0);
                async move { run_alias_account_check(&app_state, &ctx).await }
            }
        }
        use tuliprox_jobs::LaneHandle;
        let dir = tempfile::tempdir().expect("tempdir");
        let app_state = setup_app(&dir.path().to_string_lossy(), "http://127.0.0.1:9", true, vec![]).await;
        let lane = tuliprox_jobs::JobLane::start(
            "test_cancel",
            CancelRunner(Arc::clone(&app_state)),
            tuliprox_jobs::LaneSettings::default(),
            Arc::new(tuliprox_jobs::NoJobEvents),
            Arc::new(tuliprox_jobs::NoJobStore),
        )
        .await;
        let (_, comp) = lane
            .submit_and_wait(tuliprox_jobs::JobRequest::new((), JobSourceDto::new(JobSourceKind::Schedule), "test"))
            .expect("submit");
        tokio::time::sleep(Duration::from_millis(100)).await;
        app_state.cancel_tokens.load().scheduler.cancel();
        let finished = comp.await.expect("job finishes");
        assert_eq!(finished.state, JobState::Cancelled);
        lane.shutdown();
    }

    #[tokio::test]
    async fn maintenance_input_is_skipped_and_oldest_last_check_at_is_chosen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = FakeServer::start(vec![ok_response("3"), ok_response("4")], Duration::ZERO).await;
        let aliases = vec![
            alias_dto("alias-newer", &server.base_url, "u1", "p1", true, None),
            alias_dto("alias-older", &server.base_url, "u2", "p2", true, None),
        ];
        let app_state = setup_app(&dir.path().to_string_lossy(), &server.base_url, true, aliases).await;
        let id_newer = shared::model::ProviderAccountIdentity::new(&server.base_url, Some("u1"), Some("p1"));
        let id_older = shared::model::ProviderAccountIdentity::new(&server.base_url, Some("u2"), Some("p2"));
        assert!(app_state
            .provider_account_info
            .mark_alias_check_attempt(&app_state.app_config.sources, "prov-a", "alias-newer", id_newer, 1_000_200)
            .expect("mark newer"));
        assert!(app_state
            .provider_account_info
            .mark_alias_check_attempt(&app_state.app_config.sources, "prov-a", "alias-older", id_older, 1_000_100)
            .expect("mark older"));

        let now = 1_000_200 + 86_400;
        app_state.maintenance.add("prov-a", None, 1).await.expect("add maintenance");
        run_check_at(&app_state, now).await;
        assert_eq!(server.request_count(), 0, "input in maintenance must be skipped");

        app_state.maintenance.remove("prov-a").await.expect("remove maintenance");
        run_check_at(&app_state, now).await;
        assert_eq!(server.request_count(), 1);
        assert!(
            server.raw_requests()[0].contains("username=u2&password=p2"),
            "oldest last_check_at must be picked first"
        );
    }

    #[test]
    fn sanitize_alias_check_error_strips_credentials_and_bounds_length() {
        let msg = sanitize_alias_check_error(
            "Request failed for http://host/player_api.php?username=myuser&password=mypassword\nwith extra   spaces",
            "myuser",
            "mypassword",
        );
        assert!(!msg.contains("myuser"));
        assert!(!msg.contains("mypassword"));
        assert!(!msg.contains('\n'));
        assert!(msg.len() <= 200);
    }
}
