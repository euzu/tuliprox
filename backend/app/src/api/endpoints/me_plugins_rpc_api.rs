//! `POST /api/v1/me/plugins/{id}/rpc/{method}`: player-audience plugin
//! functions for a playlist user.
//!
//! The route exists next to the other `/me` routes and takes a player token
//! (`ApiUserContext`). The gates run in a fixed order, and only a caller that may
//! call player functions at all can learn whether a plugin or method exists:
//!
//! 1. the caller's plan has no `plugin_rpc`: `403` (`feature_disabled`).
//! 2. the caller may not use the Live cluster: `403` (`cluster_disabled`).
//! 3. plugins off or an unknown plugin, or a method the plugin does not export
//!    for players: `404` (`not_found`), the same answer as for a missing route.
//! 4. more than 30 calls per 60 s for this user and plugin: `429` with
//!    `Retry-After`.
//!
//! The feature gates answer before the lookup, so a caller without `plugin_rpc`
//! cannot use the route to enumerate the player methods of the server.
//!
//! The call itself is [`tuliprox_plugins::PluginSystem::api_player_rpc_call`],
//! which refuses admin exports and reuses the schema check, the limits, the time
//! budget and the size cap of the admin rpc route. The plugin's answer is passed
//! through `resolve_channel_refs` before it is sent, so a plugin never learns a
//! virtual id and never sees a channel of another target. Without the `plugins`
//! feature the route still exists and answers `404`, like every plugin route.

#[cfg(feature = "plugins")]
use crate::api::endpoints::player_channel_refs::resolve_channel_refs;
#[cfg(all(test, feature = "plugins"))]
use crate::api::model::{PLAYER_RPC_CALLS, PLAYER_RPC_WINDOW};
use crate::api::{auth_middleware::ApiUserContext, model::AppState};
use axum::{
    body::Bytes,
    extract::{rejection::BytesRejection, DefaultBodyLimit, Path, State},
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{post, MethodRouter},
};
use shared::model::{PluginFieldErrorDto, PluginRpcErrorDto};
use std::{sync::Arc, time::Duration};
#[cfg(feature = "plugins")]
use tokio::time::Instant;

/// The route-level body limit, the payload cap of the rpc contract (64 KiB).
const MAX_BODY_BYTES: usize = 64 * 1024;

/// The body of a `429`: the retry delay rounds up, so a client that waits it out
/// is never refused twice for the same window.
#[cfg(feature = "plugins")]
fn too_many_requests(retry_after: Duration) -> Response {
    let secs = retry_after.as_secs().saturating_add(u64::from(retry_after.subsec_nanos() > 0)).max(1);
    let mut response = (
        StatusCode::TOO_MANY_REQUESTS,
        axum::Json(PluginRpcErrorDto { error: "player_rpc_rate_limited".to_string(), fields: Vec::new() }),
    )
        .into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    response
}

/// A plugin failure, as the admin rpc route answers it; `retry_after` becomes
/// the `Retry-After` header of a `429`.
fn rpc_error(
    status: StatusCode,
    error: impl Into<String>,
    fields: Vec<PluginFieldErrorDto>,
    retry_after: Option<Duration>,
) -> Response {
    let mut response = (status, axum::Json(PluginRpcErrorDto { error: error.into(), fields })).into_response();
    if let Some(wait) = retry_after {
        let secs = wait.as_secs().saturating_add(u64::from(wait.subsec_nanos() > 0)).max(1);
        response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(secs));
    }
    response
}

/// A gate refusal with a stable plain-text code, like the other `/me` routes.
fn plain_error(status: StatusCode, code: &'static str) -> Response { (status, code).into_response() }

fn body_error(rejection: &BytesRejection) -> Response {
    let status = rejection.status();
    if status == StatusCode::PAYLOAD_TOO_LARGE {
        rpc_error(status, format!("the payload exceeds {} KiB", MAX_BODY_BYTES / 1024), Vec::new(), None)
    } else {
        rpc_error(status, "the request body could not be read", Vec::new(), None)
    }
}

/// The `/me/plugins/{id}/rpc/{method}` route, registered next to the other
/// `/me` routes.
pub(in crate::api) fn player_plugin_rpc_route() -> MethodRouter<Arc<AppState>> {
    post(post_player_plugin_rpc).layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// The router of this route alone, for the module's own tests.
#[cfg(all(test, feature = "plugins"))]
fn player_plugin_rpc_router() -> axum::Router<Arc<AppState>> {
    axum::Router::new().route("/{id}/rpc/{method}", player_plugin_rpc_route())
}

#[cfg(feature = "plugins")]
async fn post_player_plugin_rpc(
    State(app_state): State<Arc<AppState>>,
    api_user: ApiUserContext,
    Path((plugin_id, method)): Path<(String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    // The caller's own gates answer first: without them the route would tell a caller which
    // plugins and methods this server offers for players.
    if !api_user.user.player_features.plugin_rpc {
        return plain_error(StatusCode::FORBIDDEN, "feature_disabled");
    }
    if !api_user.user.allows_cluster(shared::model::XtreamCluster::Live) {
        return plain_error(StatusCode::FORBIDDEN, "cluster_disabled");
    }
    let Some(plugins) = app_state.plugins.as_ref() else {
        return plain_error(StatusCode::NOT_FOUND, "not_found");
    };
    if !plugins.player_rpc_export(&plugin_id, &method) {
        return plain_error(StatusCode::NOT_FOUND, "not_found");
    }
    if let Err(retry_after) =
        app_state.auth.player_rpc_windows.take(&api_user.user.username, &plugin_id, Instant::now())
    {
        return too_many_requests(retry_after);
    }
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return body_error(&rejection),
    };
    let answer = match plugins.api_player_rpc_call(&plugin_id, &method, &body).await {
        Ok(answer) => answer,
        Err(failure) => return rpc_error(failure.status, failure.error, failure.fields, failure.retry_after),
    };
    match resolve_channel_refs(&app_state, &api_user, &plugin_id, &answer).await {
        Ok(answer) => ([(header::CONTENT_TYPE, "application/json")], answer).into_response(),
        Err((status, code)) => rpc_error(status, code, Vec::new(), None),
    }
}

#[cfg(not(feature = "plugins"))]
async fn post_player_plugin_rpc(
    State(_app_state): State<Arc<AppState>>,
    _api_user: ApiUserContext,
    Path(_plugin_method): Path<(String, String)>,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    match body {
        Ok(_) => plain_error(StatusCode::NOT_FOUND, "not_found"),
        Err(rejection) => body_error(&rejection),
    }
}

#[cfg(all(test, feature = "plugins"))]
mod tests {
    use super::*;

    #[test]
    fn the_rate_limit_response_carries_retry_after_in_whole_seconds() {
        let response = too_many_requests(Duration::from_millis(1));
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()), Some("1"));
        let response = too_many_requests(Duration::from_millis(1500));
        assert_eq!(response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()), Some("2"));
    }

    #[test]
    fn a_plugin_429_keeps_its_retry_after() {
        let response =
            rpc_error(StatusCode::TOO_MANY_REQUESTS, "slow down", Vec::new(), Some(Duration::from_millis(700)));
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers().get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()), Some("1"));
        // A failure without a delay carries no header.
        let response = rpc_error(StatusCode::BAD_GATEWAY, "failed", Vec::new(), None);
        assert_eq!(response.headers().get(header::RETRY_AFTER), None);
    }

    #[test]
    fn the_route_registers_below_the_me_prefix() {
        // A router merge panics on a duplicate path; this also pins the shape.
        let _ = player_plugin_rpc_router();
    }

    // --- the route over a staged player plugin ---------------------------------

    use crate::{
        api::{
            endpoints::me_player_api::me_player_api_register,
            model::{create_test_app_state_with_plugins, AppState},
        },
        model::{ApiProxyConfig, Config, ConfigSource, ConfigTarget, SourcesConfig},
    };
    use axum::{
        body::{to_bytes, Body},
        extract::connect_info::MockConnectInfo,
        http::Request,
    };
    use shared::model::{
        ApiProxyConfigDto, ClusterFlags, M3uPlaylistItem, PlayerFeaturesDto, PlaylistItemType, ProxyUserCredentialsDto,
        TargetUserDto, UserId, VirtualId, WebAuthConfigDto, WebUiConfigDto, XtreamCluster, XtreamPlaylistItem,
    };
    use std::{net::SocketAddr, path::PathBuf};
    use tempfile::TempDir;
    use tower::ServiceExt;
    use tuliprox_core::model::{PluginEntry, PluginsConfig};
    use tuliprox_plugins::{PluginServices, PluginSystem};
    use tuliprox_repository::{bplustree::BPlusTree, PlaylistXtreamStorage, TargetPlaylistStorage};

    const PLUGIN: &str = "ui-demo";

    /// The staged manifest: one admin method and one player method, both answered
    /// by the fixture component (`counter` and `echo`).
    const MANIFEST: &str = r"id: ui-demo
name: UI demo
version: 0.3.0
api_version: 1
capabilities:
  storage: true
hooks: [rpc.call]
resources:
  max_exec_ms: 5000
ui:
  rpc_exports:
    - { name: counter, kind: read }
    - { name: echo, kind: read, audience: player, input_schema: rpc/in.json }
";

    struct Env {
        state: Arc<AppState>,
        alice: String,
        bob: String,
        carol: String,
        rater: String,
        filtered: String,
        _dir: TempDir,
        _plugins: TempDir,
        _data: TempDir,
    }

    fn fixture_wasm() -> Option<Vec<u8>> {
        let fixtures = std::env::var_os("TULIPROX_PLUGIN_FIXTURES").map_or_else(
            || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/plugin-fixtures/plugins"),
            PathBuf::from,
        );
        let wasm = fixtures.join(PLUGIN).join("plugin.wasm");
        if !wasm.is_file() {
            eprintln!("skipped: the {PLUGIN} fixture is not built; run bin/build_plugin_fixture.sh");
            return None;
        }
        std::fs::read(wasm).ok()
    }

    fn main_target() -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: "main".into(),
            options: None,
            sort: None,
            filter: tuliprox_core::model::StagedFilter::default(),
            output: vec![
                tuliprox_core::model::TargetOutput::Xtream(tuliprox_core::model::XtreamTargetOutput::from(
                    &shared::model::XtreamTargetOutputDto::default(),
                )),
                tuliprox_core::model::TargetOutput::M3u(tuliprox_core::model::M3uTargetOutput::from(
                    &shared::model::M3uTargetOutputDto::default(),
                )),
            ],
            rename: None,
            mapping_ids: None,
            mapping: Arc::default(),
            favourites: None,
            processing_order: shared::model::ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        })
    }

    fn credential(
        username: &str,
        plugin_rpc: Option<bool>,
        output_clusters: Option<ClusterFlags>,
    ) -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            username: username.to_string(),
            password: "pass".to_string(),
            ui_enabled: true,
            max_connections: 5,
            output_clusters,
            player_features: Some(PlayerFeaturesDto { plugin_rpc, ..Default::default() }),
            ..Default::default()
        }
    }

    /// A playlist user whose content filter hides the playlist group `Sports`.
    fn filtered_credential() -> ProxyUserCredentialsDto {
        ProxyUserCredentialsDto {
            filter: Some(r#"Group != "Sports""#.to_string()),
            ..credential("filtered", Some(true), None)
        }
    }

    /// A server state with the staged player plugin, one target `main` that
    /// consumes the enabled input `provider-a`, and users that differ only in the
    /// gates the route checks.
    fn env(with_plugins: bool) -> Option<Env> { env_with(with_plugins, true) }

    /// The same state, with resource rewriting either left to the per-host output policy
    /// (`resource_rewrite_disabled`) or applied to every resource URL.
    fn env_with(with_plugins: bool, resource_rewrite_disabled: bool) -> Option<Env> {
        let wasm = fixture_wasm()?;
        let dir = TempDir::new().expect("storage dir");
        let plugins = TempDir::new().expect("plugins dir");
        let data = TempDir::new().expect("data dir");

        let plugin_dir = plugins.path().join(PLUGIN);
        std::fs::create_dir_all(plugin_dir.join("rpc")).expect("plugin dir");
        std::fs::write(plugin_dir.join("plugin.wasm"), &wasm).expect("wasm");
        std::fs::write(plugin_dir.join("manifest.yml"), MANIFEST).expect("manifest");
        std::fs::write(plugin_dir.join("rpc/in.json"), r#"{"type":"object"}"#).expect("schema");

        let plugins_config = PluginsConfig {
            enabled: true,
            directory: plugins.path().to_string_lossy().to_string(),
            plugins: vec![PluginEntry {
                id: PLUGIN.to_string(),
                enabled: true,
                priority: 0,
                settings: serde_json::Map::new(),
                settings_version: 1,
                update_policy: shared::model::PluginUpdatePolicy::Auto,
            }],
            ..PluginsConfig::default()
        };
        let system = with_plugins.then(|| {
            let services = PluginServices::new(reqwest::Client::new(), data.path().join("plugin-data"));
            PluginSystem::load(&plugins_config, services).expect("load").expect("plugins are enabled")
        });

        let web_auth = WebAuthConfigDto {
            enabled: true,
            issuer: "test".to_string(),
            secret: "test-secret".to_string(),
            ..Default::default()
        };
        let web_ui =
            WebUiConfigDto { enabled: true, auth: Some(web_auth.clone()), user_ui_enabled: true, ..Default::default() };
        let reverse_proxy = shared::model::ReverseProxyConfigDto {
            resource_rewrite_disabled,
            rewrite_secret: "test-secret".to_string(),
            ..Default::default()
        };
        let config = Config {
            storage_dir: dir.path().to_string_lossy().to_string(),
            web_ui: Some((&web_ui).into()),
            reverse_proxy: Some((&reverse_proxy).into()),
            ..Default::default()
        };
        let state = create_test_app_state_with_plugins(config, system);

        let main = main_target();
        state.app_config.sources.store(Arc::new(SourcesConfig {
            inputs: vec![Arc::new(tuliprox_core::model::ConfigInput {
                name: "provider-a".into(),
                enabled: true,
                ..tuliprox_core::model::ConfigInput::default()
            })],
            sources: vec![ConfigSource { inputs: vec!["provider-a".into()], targets: vec![Arc::clone(&main)] }],
            ..SourcesConfig::default()
        }));

        let api_proxy_dto = ApiProxyConfigDto {
            // The base URL the resource links of a rewritten logo are built on.
            server: vec![shared::model::ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "http".to_string(),
                host: "server.example".to_string(),
                port: Some("8090".to_string()),
                timezone: "UTC".to_string(),
                message: String::new(),
                path: None,
            }],
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    credential("alice", Some(true), None),
                    credential("bob", None, None),
                    credential("carol", Some(true), Some(ClusterFlags::Vod)),
                    credential("rater", Some(true), None),
                    filtered_credential(),
                ],
            }],
            ..Default::default()
        };
        let mut api_proxy = ApiProxyConfig::from(&api_proxy_dto);
        for target_user in &mut api_proxy.user {
            for cred in &mut target_user.credentials {
                Arc::make_mut(cred).resolve_plan(&std::collections::HashMap::new());
            }
        }
        state.app_config.set_api_proxy(api_proxy).expect("api proxy");

        let web_auth = state.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let token = |username: &str| {
            crate::auth::create_jwt_api_user(&web_auth, username, UserId::api(username)).expect("token")
        };
        Some(Env {
            alice: token("alice"),
            bob: token("bob"),
            carol: token("carol"),
            rater: token("rater"),
            filtered: token("filtered"),
            state,
            _dir: dir,
            _plugins: plugins,
            _data: data,
        })
    }

    /// One live managed channel of the caller's playlist.
    struct ManagedChannel<'a> {
        item_id: &'a str,
        virtual_id: u32,
        name: &'a str,
        group: &'a str,
        logo: &'a str,
    }

    /// One live managed channel of the `main` target, as the playlist stores it.
    fn live_item(item_id: &str, virtual_id: u32, name: &str) -> shared::model::PlaylistItem {
        let mut item = shared::model::PlaylistItem { header: shared::model::PlaylistItemHeader::default() };
        item.header.input_stream_id = item_id.into();
        item.header.id = item_id.into();
        item.header.virtual_id = VirtualId::new(virtual_id);
        item.header.name = name.into();
        item.header.title = name.into();
        item.header.logo = "".into();
        item.header.group = "Sports".into();
        item.header.input_name = "provider-a".into();
        item.header.url = "http://provider.invalid/live/1".into();
        item.header.item_type = PlaylistItemType::Live;
        item.header.xtream_cluster = XtreamCluster::Live;
        item
    }

    /// Writes `channels` as the only live items of the `main` target and marks the
    /// target playlist as rewritten, so a cached index is dropped.
    async fn seed_playlist(state: &AppState, channels: &[ManagedChannel<'_>]) {
        let mut tree = BPlusTree::new();
        for channel in channels {
            let mut item = live_item(channel.item_id, channel.virtual_id, channel.name);
            item.header.group = channel.group.into();
            item.header.logo = channel.logo.into();
            let record: M3uPlaylistItem = (&item).into();
            tree.insert(channel.virtual_id, record);
        }
        state
            .playlists
            .data
            .write()
            .await
            .insert("main".to_string(), TargetPlaylistStorage { m3u: Some(tree), xtream: None, id_mapping: None });
        state.playlists.bump_failover_group_generation("main");
    }

    /// Writes both views of the `main` target: the Xtream view holds `xtream` items, the M3U view
    /// `m3u` items, each as `(item id, name)` with a virtual id of its own.
    async fn seed_views(state: &AppState, xtream: &[(&str, &str)], m3u: &[(&str, &str)]) {
        let mut virtual_id = 1u32;
        let mut xtream_storage = PlaylistXtreamStorage::new();
        let mut m3u_storage = BPlusTree::new();
        for (item_id, name) in xtream {
            let item = live_item(item_id, virtual_id, name);
            xtream_storage.upsert(XtreamCluster::Live, XtreamPlaylistItem::from(&item));
            virtual_id += 1;
        }
        for (item_id, name) in m3u {
            let item = live_item(item_id, virtual_id, name);
            m3u_storage.insert(virtual_id, M3uPlaylistItem::from(&item));
            virtual_id += 1;
        }
        state.playlists.data.write().await.insert(
            "main".to_string(),
            TargetPlaylistStorage { m3u: Some(m3u_storage), xtream: Some(xtream_storage), id_mapping: None },
        );
        state.playlists.bump_failover_group_generation("main");
    }

    /// Turns failover groups on for `main`, as a config with `options.failover_groups.enabled` would.
    fn enable_failover_groups(state: &Arc<AppState>) {
        use shared::model::{ConfigTargetOptions, FailoverGroupsTargetConfig};
        let mut sources = (*state.app_config.sources.load_full()).clone();
        for source in &mut sources.sources {
            for target in &mut source.targets {
                let mut updated = (**target).clone();
                updated.options = Some(ConfigTargetOptions {
                    failover_groups: Some(FailoverGroupsTargetConfig { enabled: true, ..Default::default() }),
                    ..updated.options.clone().unwrap_or_default()
                });
                *target = Arc::new(updated);
            }
        }
        state.app_config.sources.store(Arc::new(sources));
    }

    fn player_router(state: &Arc<AppState>) -> axum::Router {
        me_player_api_register("")
            .layer(MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
            .with_state(Arc::clone(state))
    }

    async fn send(
        router: axum::Router,
        method: &str,
        uri: &str,
        token: Option<&str>,
        body: &str,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header("Authorization", format!("Bearer {token}"));
        }
        let request = builder.body(Body::from(body.to_string())).expect("request");
        let response = router.oneshot(request).await.expect("response");
        let (status, headers) = (response.status(), response.headers().clone());
        (status, headers, to_bytes(response.into_body(), 1 << 20).await.expect("body").to_vec())
    }

    fn item_id(destination: &str, name: &str, managed_id: &str) -> String {
        tuliprox_plugins::managed_item_id(PLUGIN, destination, name, managed_id).expect("id")
    }

    fn reference(destination: &str, name: &str, managed_id: &str) -> serde_json::Value {
        serde_json::json!({ "managed_channel_ref": ref_member(destination, name, managed_id) })
    }

    fn ref_member(destination: &str, name: &str, managed_id: &str) -> serde_json::Value {
        serde_json::json!({ "destination": destination, "name": name, "id": managed_id })
    }

    #[tokio::test]
    async fn the_player_route_resolves_an_own_target_reference_to_the_exact_virtual_id() {
        let Some(env) = env(true) else { return };
        let id = item_id("target", "main", "event-401547417");
        seed_playlist(
            &env.state,
            &[ManagedChannel {
                item_id: &id,
                virtual_id: 120_345,
                name: "NFL: Lions @ Bears",
                group: "Sports",
                // A public destination is published as it is.
                logo: "http://8.8.8.8/nfl.png",
            }],
        )
        .await;
        let body = serde_json::json!({
            "channels": [{ "kind": "event", "managed_channel_ref": ref_member("target", "main", "event-401547417") }]
        });
        let (status, _, answer) = send(
            player_router(&env.state),
            "POST",
            "/api/v1/me/plugins/ui-demo/rpc/echo",
            Some(&env.alice),
            &body.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{
                "kind": "event",
                "channel": {
                    "virtual_id": 120_345,
                    "name": "NFL: Lions @ Bears",
                    "logo": "http://8.8.8.8/nfl.png"
                }
            }])
        );
        assert!(!answer.to_string().contains("managed_channel_ref"));
    }

    #[tokio::test]
    async fn a_consumed_input_reference_resolves_and_a_foreign_binding_is_dropped() {
        let Some(env) = env(true) else { return };
        let input_id = item_id("input", "provider-a", "team-DET");
        seed_playlist(
            &env.state,
            &[ManagedChannel { item_id: &input_id, virtual_id: 7001, name: "DET Team TV", group: "Sports", logo: "" }],
        )
        .await;
        let body = serde_json::json!({
            "channels": [
                { "kind": "team", "managed_channel_ref": ref_member("input", "provider-a", "team-DET") },
                // Neither an input this target consumes nor the caller's target.
                { "kind": "team", "managed_channel_ref": ref_member("input", "provider-b", "team-DET") },
                { "kind": "team", "managed_channel_ref": ref_member("target", "other-target", "team-DET") }
            ]
        });
        let (status, _, answer) = send(
            player_router(&env.state),
            "POST",
            "/api/v1/me/plugins/ui-demo/rpc/echo",
            Some(&env.alice),
            &body.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        // Two of the three elements are gone; the logo key is absent when the
        // channel has none.
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "kind": "team", "channel": { "virtual_id": 7001, "name": "DET Team TV" } }])
        );
    }

    #[tokio::test]
    async fn an_unresolved_reference_outside_an_array_becomes_a_null_channel() {
        let Some(env) = env(true) else { return };
        seed_playlist(&env.state, &[]).await;
        let body = serde_json::json!({
            "event": { "name": "Lions at Bears", "match": reference("target", "main", "not-in-the-playlist") }
        });
        let (status, _, answer) = send(
            player_router(&env.state),
            "POST",
            "/api/v1/me/plugins/ui-demo/rpc/echo",
            Some(&env.alice),
            &body.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(
            answer["echo"]["event"],
            serde_json::json!({ "name": "Lions at Bears", "match": { "channel": null } })
        );
    }

    /// Writes one failover group with `members` as `(input name, input stream id)`, as the failover
    /// group assembly leaves it: the published playlist holds only the group channel.
    fn write_failover_group(
        state: &AppState,
        group_vid: u32,
        members: &[(&str, &str)],
        aliases: &[(VirtualId, VirtualId)],
    ) {
        use shared::model::{FailoverGroupOrigin, FailoverGroupPolicy, VirtualId};
        use tuliprox_repository::{
            failover_group_repository::{FailoverGroupRecord, FailoverGroupStore, GroupMember},
            get_target_storage_path,
        };

        let record = FailoverGroupRecord {
            group_vid: VirtualId::new(group_vid),
            key: "main-tv".into(),
            origin: FailoverGroupOrigin::Auto,
            policy: FailoverGroupPolicy::Auto,
            members: members
                .iter()
                .enumerate()
                .map(|(index, (input_name, input_stream_id))| GroupMember {
                    // A member virtual id of its own; the playlist publishes the group channel instead.
                    member_vid: VirtualId::new(9_000 + u32::try_from(index).expect("member index")),
                    input_name: (*input_name).into(),
                    provider_id: 1,
                    input_stream_id: (*input_stream_id).into(),
                    url: "http://provider.invalid/live/1".into(),
                    item_type: PlaylistItemType::Live,
                    cluster: XtreamCluster::Live,
                    title: "Group".into(),
                    archive: None,
                    epg_channel_id: None,
                    additional_properties: None,
                    input_url: Arc::from(""),
                    upstream_user_agent: None,
                    group: None,
                })
                .collect(),
            orphaned: Vec::new(),
        };
        let storage = get_target_storage_path(&state.app_config.config.load(), "main").expect("storage path");
        std::fs::create_dir_all(&storage).expect("storage dir");
        FailoverGroupStore::write(&storage, std::slice::from_ref(&record), aliases, None).expect("group store");
        state.playlists.bump_failover_group_generation("main");
    }

    /// One player rpc call with `body`; returns the status and the parsed answer.
    async fn call_player_route(env: &Env, token: &str, body: &serde_json::Value) -> (StatusCode, serde_json::Value) {
        let (status, _, answer) = send(
            player_router(&env.state),
            "POST",
            "/api/v1/me/plugins/ui-demo/rpc/echo",
            Some(token),
            &body.to_string(),
        )
        .await;
        (status, serde_json::from_slice(&answer).expect("json"))
    }

    #[tokio::test]
    async fn a_failover_group_resolves_every_managed_member_to_the_published_group_channel() {
        let Some(env) = env(true) else { return };
        enable_failover_groups(&env.state);
        let representative = item_id("target", "main", "event-1");
        let backup = item_id("target", "main", "event-1-backup");
        // The playlist holds only the group channel, carrying the representative's managed id.
        seed_playlist(
            &env.state,
            &[ManagedChannel {
                item_id: &representative,
                virtual_id: 555,
                name: "Group",
                group: "Sports",
                logo: "http://8.8.8.8/group.png",
            }],
        )
        .await;
        write_failover_group(&env.state, 555, &[("provider-a", &representative), ("provider-a", &backup)], &[]);

        let body = serde_json::json!({ "channels": [
            reference("target", "main", "event-1"),
            reference("target", "main", "event-1-backup"),
        ] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        let group_channel = serde_json::json!({
            "channel": { "virtual_id": 555, "name": "Group", "logo": "http://8.8.8.8/group.png" }
        });
        assert_eq!(answer["echo"]["channels"], serde_json::json!([group_channel, group_channel]));
    }

    #[tokio::test]
    async fn a_managed_member_grouped_under_a_provider_channel_resolves_to_the_group() {
        let Some(env) = env(true) else { return };
        enable_failover_groups(&env.state);
        let managed = item_id("target", "main", "event-1");
        let provider_item = "12345";
        // The representative is a provider channel, so the published group channel is not managed.
        seed_playlist(
            &env.state,
            &[ManagedChannel { item_id: provider_item, virtual_id: 555, name: "Group", group: "Sports", logo: "" }],
        )
        .await;
        write_failover_group(&env.state, 555, &[("provider-a", provider_item), ("provider-a", &managed)], &[]);

        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 555, "name": "Group" } }])
        );
    }

    #[tokio::test]
    async fn a_group_copy_under_an_alias_virtual_id_resolves_for_a_caller_who_cannot_see_the_primary_copy() {
        let Some(env) = env(true) else { return };
        enable_failover_groups(&env.state);
        let managed = item_id("target", "main", "event-1");
        // The group channel is published twice: in "Sports" and as a copy in "Featured".
        seed_playlist(
            &env.state,
            &[
                ManagedChannel { item_id: &managed, virtual_id: 555, name: "Group", group: "Sports", logo: "" },
                ManagedChannel { item_id: &managed, virtual_id: 888, name: "Group", group: "Featured", logo: "" },
            ],
        )
        .await;
        write_failover_group(
            &env.state,
            555,
            &[("provider-a", &managed)],
            &[(VirtualId::new(888), VirtualId::new(555))],
        );

        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] });
        // A caller who sees both copies resolves the primary one.
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 555, "name": "Group" } }])
        );

        // The filtered caller sees only the alias copy, and that copy is what they play.
        let (status, answer) = call_player_route(&env, &env.filtered, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 888, "name": "Group" } }])
        );
    }

    #[tokio::test]
    async fn a_private_logo_is_published_through_this_instance() {
        let Some(env) = env(true) else { return };
        let id = item_id("target", "main", "event-1");
        seed_playlist(
            &env.state,
            &[ManagedChannel {
                item_id: &id,
                virtual_id: 4242,
                name: "Late",
                group: "Sports",
                logo: "http://192.168.1.20/icons/42.png",
            }],
        )
        .await;

        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": {
                "virtual_id": 4242,
                "name": "Late",
                "logo": "http://server.example:8090/resource/live/alice/pass/4242/logo"
            } }])
        );
    }

    #[tokio::test]
    async fn resource_rewriting_publishes_every_logo_through_this_instance() {
        let Some(env) = env_with(true, false) else { return };
        let id = item_id("target", "main", "event-1");
        seed_playlist(
            &env.state,
            &[ManagedChannel {
                item_id: &id,
                virtual_id: 4242,
                name: "Public",
                group: "Sports",
                // A public destination is rewritten too while resource rewriting is enabled.
                logo: "http://8.8.8.8/icon.png",
            }],
        )
        .await;

        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": {
                "virtual_id": 4242,
                "name": "Public",
                "logo": "http://server.example:8090/resource/live/alice/pass/4242/logo"
            } }])
        );
    }

    #[tokio::test]
    async fn a_logo_the_player_must_not_fetch_is_omitted() {
        let Some(env) = env(true) else { return };
        let blocked = item_id("target", "main", "event-1");
        let internal = item_id("target", "main", "event-2");
        seed_playlist(
            &env.state,
            &[
                ManagedChannel {
                    item_id: &blocked,
                    virtual_id: 4242,
                    name: "Blocked",
                    group: "Sports",
                    // A loopback destination is blocked by the output policy.
                    logo: "http://127.0.0.1/icons/42.png",
                },
                ManagedChannel {
                    item_id: &internal,
                    virtual_id: 4343,
                    name: "Internal",
                    group: "Sports",
                    // A media-server image reference is internal.
                    logo: "media-server://image/plex/server/42",
                },
            ],
        )
        .await;

        let body = serde_json::json!({ "channels": [
            reference("target", "main", "event-1"),
            reference("target", "main", "event-2"),
        ] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([
                { "channel": { "virtual_id": 4242, "name": "Blocked" } },
                { "channel": { "virtual_id": 4343, "name": "Internal" } },
            ])
        );
    }

    #[tokio::test]
    async fn enabling_failover_groups_rebuilds_the_channel_index() {
        let Some(env) = env(true) else { return };
        let managed = item_id("target", "main", "event-1");
        // The channel is published under its own virtual id, and the store already knows its group.
        seed_playlist(
            &env.state,
            &[ManagedChannel { item_id: &managed, virtual_id: 777, name: "Member", group: "Sports", logo: "" }],
        )
        .await;
        write_failover_group(&env.state, 555, &[("provider-a", &managed)], &[]);
        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] });

        // Failover groups are off: the channel keeps its own virtual id.
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer["echo"]["channels"][0]["channel"]["virtual_id"], serde_json::json!(777));

        // A config reload turns them on and keeps the playlist generation.
        enable_failover_groups(&env.state);

        let (status, answer) = call_player_route(&env, &env.alice, &body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 555, "name": "Member" } }])
        );
    }

    #[tokio::test]
    async fn the_index_reads_the_xtream_view_a_target_has() {
        let Some(env) = env(true) else { return };
        let xtream_channel = item_id("target", "main", "in-xtream");
        let m3u_channel = item_id("target", "main", "in-m3u");
        // The target has both outputs, and their views carry different channels.
        seed_views(&env.state, &[(&xtream_channel, "Xtream channel")], &[(&m3u_channel, "M3U channel")]).await;

        let body = serde_json::json!({ "channels": [
            reference("target", "main", "in-xtream"),
            reference("target", "main", "in-m3u"),
        ] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 1, "name": "Xtream channel" } }])
        );
    }

    #[tokio::test]
    async fn an_input_named_like_the_target_stays_a_reference_binding() {
        let Some(env) = env(true) else { return };
        // The target consumes an input that carries the target's own name.
        {
            let loaded = env.state.app_config.sources.load();
            let target = Arc::clone(&loaded.sources[0].targets[0]);
            env.state.app_config.sources.store(Arc::new(SourcesConfig {
                inputs: vec![Arc::new(tuliprox_core::model::ConfigInput {
                    name: "main".into(),
                    enabled: true,
                    ..tuliprox_core::model::ConfigInput::default()
                })],
                sources: vec![ConfigSource { inputs: vec!["main".into()], targets: vec![target] }],
                ..SourcesConfig::default()
            }));
        }
        let id = item_id("input", "main", "team-DET");
        seed_playlist(
            &env.state,
            &[ManagedChannel { item_id: &id, virtual_id: 7001, name: "DET Team TV", group: "Sports", logo: "" }],
        )
        .await;

        let body = serde_json::json!({ "channels": [reference("input", "main", "team-DET")] });
        let (status, answer) = call_player_route(&env, &env.alice, &body).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 7001, "name": "DET Team TV" } }])
        );
    }

    #[tokio::test]
    async fn a_playlist_rewrite_invalidates_the_channel_index() {
        let Some(env) = env(true) else { return };
        let id = item_id("target", "main", "event-1");
        // First answer: the channel is not there yet.
        let body = serde_json::json!({ "channels": [reference("target", "main", "event-1")] }).to_string();
        let (status, _, answer) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.alice), &body)
                .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(answer["echo"]["channels"], serde_json::json!([]));

        seed_playlist(
            &env.state,
            &[ManagedChannel { item_id: &id, virtual_id: 4242, name: "Late", group: "Sports", logo: "" }],
        )
        .await;
        let (status, _, answer) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.alice), &body)
                .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(
            answer["echo"]["channels"],
            serde_json::json!([{ "channel": { "virtual_id": 4242, "name": "Late" } }])
        );
    }

    #[tokio::test]
    async fn a_reference_too_deep_fails_the_call() {
        let Some(env) = env(true) else { return };
        seed_playlist(&env.state, &[]).await;
        // A reference 40 arrays deep, past the depth cap of 32.
        let mut nested = reference("target", "main", "event-1");
        for _ in 0..40 {
            nested = serde_json::json!([nested]);
        }
        let body = serde_json::json!({ "deep": nested }).to_string();
        let (status, _, answer) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.alice), &body)
                .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert!(String::from_utf8_lossy(&answer).contains("too_many_channel_refs"));
    }

    #[tokio::test]
    async fn an_answer_without_a_reference_is_passed_through_unchanged() {
        let Some(env) = env(true) else { return };
        let (status, _, answer) = send(
            player_router(&env.state),
            "POST",
            "/api/v1/me/plugins/ui-demo/rpc/echo",
            Some(&env.alice),
            r#"{"message":"hi"}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(answer["echo"], serde_json::json!({ "message": "hi" }));
    }

    #[tokio::test]
    async fn the_route_gates_on_the_feature_the_cluster_and_only_then_the_plugin() {
        let Some(env) = env(true) else { return };
        let body = "{}";
        let route = "/api/v1/me/plugins/ui-demo/rpc/echo";
        let unknown = "/api/v1/me/plugins/nobody/rpc/echo";

        // The plan flag is off: neither the route nor an unknown plugin tells anything.
        for uri in [route, unknown] {
            let (status, _, answer) = send(player_router(&env.state), "POST", uri, Some(&env.bob), body).await;
            assert_eq!((status, answer.as_slice()), (StatusCode::FORBIDDEN, b"feature_disabled".as_slice()), "{uri}");
        }

        // The caller may not use the Live cluster.
        for uri in [route, unknown] {
            let (status, _, answer) = send(player_router(&env.state), "POST", uri, Some(&env.carol), body).await;
            assert_eq!((status, answer.as_slice()), (StatusCode::FORBIDDEN, b"cluster_disabled".as_slice()), "{uri}");
        }

        // A caller that passes both gates learns which plugin and method exist: unknown ones
        // and an admin export are a 404.
        for uri in [unknown, "/api/v1/me/plugins/ui-demo/rpc/nobody", "/api/v1/me/plugins/ui-demo/rpc/counter"] {
            let (status, _, answer) = send(player_router(&env.state), "POST", uri, Some(&env.alice), body).await;
            assert_eq!((status, answer.as_slice()), (StatusCode::NOT_FOUND, b"not_found".as_slice()), "{uri}");
        }

        // Without a token the route is closed.
        let (status, _, _) = send(player_router(&env.state), "POST", route, None, body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn plugins_off_answers_404() {
        let Some(env) = env(false) else { return };
        let (status, _, answer) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.alice), "{}")
                .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(answer, b"not_found");
    }

    #[tokio::test]
    async fn the_admin_route_refuses_a_player_export() {
        let Some(env) = env(true) else { return };
        let router = crate::api::endpoints::plugins_rpc_api::plugins_rpc_api_register_unprotected()
            .with_state(Arc::clone(&env.state));
        let (status, _, answer) =
            send(router.clone(), "POST", "/plugins/ui-demo/rpc/echo", Some(&env.alice), "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(answer["error"], "the plugin exports no such rpc method");
        // The admin export still answers on its own route.
        let (status, _, _) = send(router, "POST", "/plugins/ui-demo/rpc/counter", Some(&env.alice), "{}").await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test(start_paused = true)]
    async fn the_thirty_first_call_in_a_minute_is_a_429_with_retry_after() {
        let Some(env) = env(true) else { return };
        // Fill the caller's window without a component call; the plugin's own limiter is far
        // smaller and would answer first. The frozen clock makes the reported delay exact.
        let now = Instant::now();
        for call in 0..PLAYER_RPC_CALLS {
            assert!(env.state.auth.player_rpc_windows.take("rater", PLUGIN, now).is_ok(), "call {call}");
        }
        let (status, headers, answer) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.rater), "{}")
                .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        let expected_retry_after = PLAYER_RPC_WINDOW.as_secs().to_string();
        assert_eq!(
            headers.get(header::RETRY_AFTER).and_then(|value| value.to_str().ok()),
            Some(expected_retry_after.as_str())
        );
        let answer: serde_json::Value = serde_json::from_slice(&answer).expect("json");
        assert_eq!(answer["error"], "player_rpc_rate_limited");

        // Another user still reaches the plugin; the window is per user and plugin.
        let (status, _, _) =
            send(player_router(&env.state), "POST", "/api/v1/me/plugins/ui-demo/rpc/echo", Some(&env.alice), "{}")
                .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn the_capabilities_name_every_player_method_the_caller_may_call() {
        let Some(env) = env(true) else { return };
        let (status, _, answer) =
            send(player_router(&env.state), "GET", "/api/v1/me/capabilities", Some(&env.alice), "").await;
        assert_eq!(status, StatusCode::OK);
        let caps: shared::model::PlayerCapabilitiesDto = serde_json::from_slice(&answer).expect("caps");
        assert_eq!(
            caps.plugin_rpc,
            [shared::model::PluginRpcCapabilityDto { plugin: PLUGIN.to_string(), method: "echo".to_string() }]
        );

        // The flag off and the cluster denied both empty the list.
        for token in [&env.bob, &env.carol] {
            let (status, _, answer) =
                send(player_router(&env.state), "GET", "/api/v1/me/capabilities", Some(token), "").await;
            assert_eq!(status, StatusCode::OK);
            let caps: shared::model::PlayerCapabilitiesDto = serde_json::from_slice(&answer).expect("caps");
            assert_eq!(caps.plugin_rpc, [], "the list is empty without the gates");
        }
    }
}
