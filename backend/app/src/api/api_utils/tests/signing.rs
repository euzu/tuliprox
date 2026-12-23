use super::{create_test_app_state_for_config, create_test_provider_app_config, load_test_user, redirect_response};
use crate::{
    api::api_utils::RedirectParams,
    model::{ConfigInput, ConfigInputOptions, ConfigProvider, ConfigTarget, SourcesConfig},
};
use arc_swap::{ArcSwap, ArcSwapOption};
use axum::{
    http::{header, StatusCode},
    response::IntoResponse,
};
use shared::{
    foundation::Filter,
    model::{
        ConfigInputOptionsDto, InputFetchMethod, InputType, PlaylistEntry, PlaylistItem, PlaylistItemHeader,
        PlaylistItemType, ProcessingOrder, ProviderUrlSelectionPolicy, ProxyType, RedirectSigningDto, TargetType,
        XtreamCluster,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

const SECRET: &str = "endpoint-test-secret";

/// Origin stub that only answers requests carrying a `token=` parameter.
async fn spawn_token_checking_origin() -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().expect("origin addr").to_string();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            tokio::spawn(async move {
                let mut buffer = [0u8; 4096];
                let read = socket.read(&mut buffer).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buffer[..read]);
                let (status, body) =
                    if request.contains("token=") { ("200 OK", "signed-ok") } else { ("403 Forbidden", "unsigned") };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (addr, task)
}

fn signed_options(secret: &str) -> ConfigInputOptions {
    ConfigInputOptions::from(&ConfigInputOptionsDto {
        redirect_signing: Some(RedirectSigningDto { secret: secret.to_string(), ..Default::default() }),
        ..ConfigInputOptionsDto::default()
    })
}

fn test_target() -> Arc<ConfigTarget> {
    Arc::new(ConfigTarget {
        managed_channels: Vec::new(),
        curation: None,
        id: 1,
        name: "signing-target".to_string(),
        enabled: true,
        options: None,
        sort: None,
        filter: Filter::default().into(),
        output: Vec::new(),
        rename: None,
        mapping_ids: None,
        mapping: Arc::new(ArcSwapOption::default()),
        favourites: None,
        processing_order: ProcessingOrder::default(),
        execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
        watch: None,
        use_memory_cache: false,
    })
}

fn app_state_for(input: &Arc<ConfigInput>) -> Arc<crate::api::model::AppState> {
    let mut app_cfg = create_test_provider_app_config();
    app_cfg.sources =
        Arc::new(ArcSwap::from_pointee(SourcesConfig { inputs: vec![Arc::clone(input)], ..SourcesConfig::default() }));
    create_test_app_state_for_config(Arc::new(app_cfg))
}

fn live_item(url: &str) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            id: "81356".intern(),
            name: "Signed Live".intern(),
            group: "Live".intern(),
            title: "Signed Live".intern(),
            url: url.intern(),
            item_type: PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            virtual_id: shared::model::VirtualId(81_356),
            input_stream_id: "81356".intern(),
            input_name: "signed-input".intern(),
            ..PlaylistItemHeader::default()
        },
    }
}

fn redirect_user() -> crate::model::ProxyUserCredentials {
    let mut user = load_test_user("viewer");
    user.proxy = ProxyType::Redirect;
    user
}

fn redirect_params<'a>(
    item: &'a PlaylistItem,
    target: &'a ConfigTarget,
    input: &'a ConfigInput,
    user: &'a crate::model::ProxyUserCredentials,
    target_type: TargetType,
) -> RedirectParams<'a, PlaylistItem> {
    RedirectParams {
        item,
        provider_id: item.get_provider_id(),
        cluster: XtreamCluster::Live,
        target_type,
        target,
        input,
        user,
        stream_ext: None,
        req_context: crate::api::endpoints::xtream_api::ApiStreamContext::Live,
        action_path: "",
        client_ip: "192.0.2.10",
        provider_allocation_id: None,
    }
}

fn location_of(response: &axum::response::Response) -> String {
    response.headers().get(header::LOCATION).expect("location header").to_str().expect("location str").to_string()
}

#[tokio::test]
async fn m3u_and_xtream_redirects_carry_a_token_the_origin_accepts() {
    let (origin_addr, origin_task) = spawn_token_checking_origin().await;
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "signed-input".intern(),
        input_type: InputType::Xtream,
        headers: HashMap::default(),
        url: format!("http://{origin_addr}"),
        username: Some("provider-user".to_string()),
        password: Some("provider-pass".to_string()),
        enabled: true,
        priority: 0,
        max_connections: 2,
        method: InputFetchMethod::default(),
        options: Some(signed_options(SECRET)),
        ..ConfigInput::default()
    });
    let app_state = app_state_for(&input);
    let target = test_target();
    let user = redirect_user();
    let item = live_item(&format!("http://{origin_addr}/live/provider-user/provider-pass/81356.ts"));

    for target_type in [TargetType::M3u, TargetType::Xtream] {
        let params = redirect_params(&item, &target, &input, &user, target_type);
        let response = redirect_response(&app_state, &params).await.expect("redirect answer").into_response();
        assert_eq!(response.status(), StatusCode::FOUND, "{target_type:?} must redirect");
        let location = location_of(&response);
        assert!(location.contains("token="), "{target_type:?} location carries a token: {location}");

        let client = reqwest::Client::builder().no_proxy().build().expect("client");
        let accepted = client.get(&location).send().await.expect("signed request reaches the origin");
        assert_eq!(accepted.status().as_u16(), 200, "origin accepts the signed URL: {location}");
        assert_eq!(accepted.text().await.expect("origin body"), "signed-ok");

        let unsigned = client
            .get(format!("http://{origin_addr}/live/provider-user/provider-pass/81356.ts"))
            .send()
            .await
            .expect("unsigned request");
        assert_eq!(unsigned.status().as_u16(), 403, "origin refuses the unsigned URL");
    }
    origin_task.abort();
}

#[tokio::test]
async fn failover_host_is_the_signed_host() {
    let (down_addr, down_task) = spawn_token_checking_origin().await;
    let (current_addr, current_task) = spawn_token_checking_origin().await;
    let provider = Arc::new(ConfigProvider {
        name: "prov".intern(),
        urls: vec![Arc::from(down_addr.as_str()), Arc::from(current_addr.as_str())],
        provider_url_selection_policy: ProviderUrlSelectionPolicy::ResumeLastWorking,
        current_url_index: std::sync::atomic::AtomicUsize::new(1),
        dns: None,
        dns_cache: Arc::new(tuliprox_core::model::ProviderDnsCache::default()),
    });
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "signed-input".intern(),
        input_type: InputType::M3u,
        headers: HashMap::default(),
        url: "http://playlist.example/list.m3u".to_string(),
        enabled: true,
        priority: 0,
        max_connections: 2,
        method: InputFetchMethod::default(),
        options: Some(signed_options(SECRET)),
        provider_configs: Some(vec![provider]),
        ..ConfigInput::default()
    });
    let app_state = app_state_for(&input);
    let target = test_target();
    let user = redirect_user();
    let item = live_item("provider://prov/live/81356.ts");

    // The signed host must be the host the provider selection settled on, not the first URL.
    let resolved = input.resolve_url("provider://prov/live/81356.ts").expect("resolves");
    let resolved_origin = resolved.split('/').take(3).collect::<Vec<_>>().join("/");
    let params = redirect_params(&item, &target, &input, &user, TargetType::M3u);
    let response = redirect_response(&app_state, &params).await.expect("redirect answer").into_response();
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = location_of(&response);
    assert!(
        location.starts_with(resolved_origin.as_str()),
        "signed host is the selected host {resolved_origin}: {location}"
    );
    assert!(location.contains("token="), "{location}");
    assert_ne!(down_addr, current_addr);
    down_task.abort();
    current_task.abort();
}

#[tokio::test]
async fn missing_secret_answers_503_without_a_location() {
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "signed-input".intern(),
        input_type: InputType::M3u,
        headers: HashMap::default(),
        url: "http://playlist.example/list.m3u".to_string(),
        enabled: true,
        priority: 0,
        max_connections: 2,
        method: InputFetchMethod::default(),
        options: Some(signed_options("${env:TULIPROX_TEST_SIGNING_MISSING_9F3}")),
        ..ConfigInput::default()
    });
    let app_state = app_state_for(&input);
    let target = test_target();
    let user = redirect_user();
    let item = live_item("http://provider.example/live/81356.ts");

    let params = redirect_params(&item, &target, &input, &user, TargetType::M3u);
    let response = redirect_response(&app_state, &params).await.expect("refusal answer").into_response();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "signing failure must fail closed");
    assert!(response.headers().get(header::LOCATION).is_none(), "no unsigned redirect may leak");
}

#[tokio::test]
async fn unsigned_input_redirect_is_unchanged() {
    let input = Arc::new(ConfigInput {
        id: 1,
        name: "signed-input".intern(),
        input_type: InputType::M3u,
        headers: HashMap::default(),
        url: "http://playlist.example/list.m3u".to_string(),
        enabled: true,
        priority: 0,
        max_connections: 2,
        method: InputFetchMethod::default(),
        ..ConfigInput::default()
    });
    let app_state = app_state_for(&input);
    let target = test_target();
    let user = redirect_user();
    let item = live_item("http://provider.example/live/81356.ts");

    let params = redirect_params(&item, &target, &input, &user, TargetType::M3u);
    let response = redirect_response(&app_state, &params).await.expect("redirect answer").into_response();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(location_of(&response), "http://provider.example/live/81356.ts");
}
