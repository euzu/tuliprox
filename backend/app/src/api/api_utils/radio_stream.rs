//! Local radio station streams for the live routes.
//!
//! A station item carries a `radio://` URL in its original item
//! URL. The M3U and Xtream handlers route it here instead of the
//! provider path, mirroring the local file branch: user admission
//! counts the listener, the station supervisor fans the encoded
//! audio out, and dropping the body releases both the user slot
//! and the subscription.

use super::{
    activate_local_file_stream, admit_local_file_connection, create_session_fingerprint_u64,
    mark_response_as_uncompressed, resolve_playback_request_admission, resolve_token_for_route, EvictionReentryGuard,
};
use crate::{
    api::model::{AppState, BoxedProviderStream, VisibleRadioStation},
    auth::Fingerprint,
    model::{ConfigInput, ConfigTarget, ProxyUserCredentials},
};
use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode},
    response::IntoResponse,
};
use bytes::Bytes;
use futures::stream::{unfold, StreamExt};
use shared::{
    model::{
        parse_radio_station_id, radio_station_id_from_url, radio_station_url, InputType, PlaylistItemType, RadioFormat,
        StreamChannel, UserConnectionPermission, XtreamCluster,
    },
    utils::{unique_arc_str, Internable},
};
use std::sync::Arc;
use tuliprox_channels::{audio::icy::DEFAULT_METAINT, CodecKind, FanoutError, IcyInterleaver};

/// Resolves the station id of a playlist item, when the item is a
/// station item. The decision never reads the mappable `url`: a
/// target mapping may rewrite it in either direction. It requires
/// the `music_radio` source input plus a `radio://` original item
/// URL (the frozen `input_url`, falling back to `url`), the same
/// way local file items route on their item type, not their URL.
pub(crate) fn radio_station_id_for(input: &ConfigInput, original_url: &str) -> Option<String> {
    if !input.input_type.is_music_radio() {
        return None;
    }
    radio_station_id_from_url(original_url).map(str::to_string)
}

pub(crate) fn wants_icy_metadata(headers: &HeaderMap) -> bool {
    headers.get("Icy-MetaData").and_then(|value| value.to_str().ok()).is_some_and(|value| value.trim() == "1")
}

pub(crate) fn apply_radio_headers(
    response: &mut Response<Body>,
    codec: CodecKind,
    station_name: &str,
    wants_icy: bool,
) {
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(match codec {
            CodecKind::Mp3 => "audio/mpeg",
            CodecKind::Aac => "audio/aac",
        }),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-cache"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    // Station names are user input and may carry non-ASCII text,
    // which header readers decode as latin-1 at best. Keep the
    // header present with a printable-ASCII fallback per character,
    // matching the attachment filename fallback elsewhere.
    let icy_name: String = station_name.chars().map(|c| if (' '..='~').contains(&c) { c } else { '_' }).collect();
    if let Ok(value) = HeaderValue::from_str(&icy_name) {
        headers.insert("icy-name", value);
    }
    if wants_icy {
        headers.insert("icy-metaint", HeaderValue::from(DEFAULT_METAINT));
    }
    mark_response_as_uncompressed(response);
}

fn unavailable_response(retry_after_secs: u64) -> Response<Body> {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(retry_after_secs));
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// The fan-out body of one listener. The listener value stays in
/// the stream state, so dropping the body drops its guard and
/// unsubscribes from the station supervisor.
struct RadioBody {
    listener: crate::api::model::RadioListener,
    icy: Option<IcyInterleaver>,
}

/// Builds the byte stream of one listener, interleaving ICY
/// metadata when the client asked for it.
pub(crate) fn radio_body_stream(listener: crate::api::model::RadioListener, wants_icy: bool) -> BoxedProviderStream {
    let icy = wants_icy.then(|| IcyInterleaver::new(DEFAULT_METAINT));
    unfold(RadioBody { listener, icy }, |mut body| async move {
        match body.listener.reader.recv().await {
            Ok(Some(chunk)) => {
                let bytes = match body.icy.as_mut() {
                    Some(icy) => icy.push(&chunk.data, chunk.tag.as_deref()),
                    None => chunk.data,
                };
                Some((Ok(Bytes::from(bytes)), body))
            }
            // A lagged listener ends here, exactly like a closed fan-out.
            Ok(None) | Err(FanoutError::Lagged) => None,
        }
    })
    .boxed()
}

/// Whether a radio request may touch admission at all: the input
/// must be an enabled music-radio source and the station must
/// resolve in the live registry or the input's configured stations.
/// Callers run this before resolving admission, whose eviction
/// strategies can kick a live connection for a request that then
/// only answers 404.
pub(crate) async fn radio_station_request_valid(app_state: &AppState, input: &ConfigInput, station_id: &str) -> bool {
    if !input.enabled || !input.input_type.is_music_radio() {
        return false;
    }
    if app_state.radio.station(station_id).await.is_some() {
        return true;
    }
    let Some(radio) = input.radio.as_ref() else { return false };
    let Some((_, station_name)) = parse_radio_station_id(station_id) else { return false };
    radio.stations.iter().any(|station| station.name.as_ref() == station_name)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn radio_stream_response_guarded(
    fingerprint: &Fingerprint,
    app_state: &Arc<AppState>,
    pli: StreamChannel,
    station_id: &str,
    req_headers: &HeaderMap,
    input: &ConfigInput,
    _target: &ConfigTarget,
    user: &ProxyUserCredentials,
    connection_permission: UserConnectionPermission,
    connection_kind: crate::api::model::ConnectionKind,
    playback_session_token: Option<&str>,
    request_class: Option<super::PlaybackRequestClass>,
    granted_grace_mode: Option<crate::api::model::GraceMode>,
    transition_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    is_head: bool,
) -> impl IntoResponse + Send {
    // A HEAD probe answers from the registry or the input config
    // only: it must not start the pipeline or take a user slot.
    if is_head {
        return radio_head_response(app_state, station_id, req_headers).await;
    }
    // Mirror the local-file path: a token request whose caller did
    // not take the playback transition guard takes it here, so two
    // concurrent starts of one session cannot interleave inside
    // activation and reject each other.
    let _transition_guard = match transition_guard {
        Some(guard) => Some(guard),
        None => match playback_session_token {
            Some(token) => Some(app_state.active_users.acquire_playback_transition(&user.username, token).await),
            None => None,
        },
    };
    // The caller resolved the station from data a mapping cannot
    // change; never re-derive it from the mappable channel URL.
    // Validate before admission helpers run, so a disabled input
    // answers 404 without touching user slots.
    if !input.input_type.is_music_radio() || !input.enabled {
        return StatusCode::NOT_FOUND.into_response();
    }
    let connection_permission = match admit_local_file_connection(
        fingerprint,
        app_state,
        &pli,
        req_headers,
        input,
        user,
        connection_permission,
        playback_session_token,
    )
    .await
    {
        Ok(permission) => permission,
        Err(response) => return *response,
    };

    // Validate the user slot before listening, so a request that
    // loses the last slot meanwhile never starts the pipeline.
    // The check follows the same gate as admission itself:
    // disabled access control never exhausts, and a soft-only
    // limit still counts.
    let limits_enabled = app_state.app_config.config.load().user_access_control
        && (user.max_connections > 0 || user.soft_connections > 0);
    if limits_enabled && connection_permission == UserConnectionPermission::Allowed {
        if let Some(session_token) = playback_session_token {
            if app_state
                .active_users
                .connection_permission_for_session(
                    &user.username,
                    user.max_connections,
                    user.soft_connections,
                    session_token,
                )
                .await
                == UserConnectionPermission::Exhausted
            {
                return crate::api::model::create_custom_video_stream_response(
                    &app_state.provider_stream_ctx(),
                    &fingerprint.addr,
                    crate::api::model::CustomVideoStreamType::UserConnectionsExhausted,
                )
                .into_response();
            }
        }
    }
    let listener = match app_state.radio.listen(app_state, station_id).await {
        Ok(listener) => listener,
        Err(crate::api::model::RadioListenError::UnknownStation) => return StatusCode::NOT_FOUND.into_response(),
        Err(err) => return unavailable_response(err.retry_after_secs()),
    };

    let wants_icy = wants_icy_metadata(req_headers);
    let codec: CodecKind = listener.codec;
    let station_name = listener.station_name.clone();
    let stream = radio_body_stream(listener, wants_icy);

    let stream = match activate_local_file_stream(
        app_state,
        fingerprint,
        &pli,
        req_headers,
        input,
        user,
        connection_permission,
        connection_kind,
        playback_session_token,
        request_class,
        granted_grace_mode,
        stream,
    )
    .await
    {
        Ok(stream) => stream,
        Err(response) => return *response,
    };

    let mut response = Response::new(Body::from_stream(stream));
    apply_radio_headers(&mut response, codec, &station_name, wants_icy);
    response
}

/// Headers-only answer of a radio `HEAD` probe. Callers must run
/// this before any playback transition or admission resolution, so
/// a probe never evicts, counts, or consumes grace.
pub(crate) async fn radio_head_response(
    app_state: &AppState,
    station_id: &str,
    req_headers: &HeaderMap,
) -> Response<Body> {
    match radio_head_info_for_id(app_state, station_id).await {
        Some((codec, head_name)) => {
            let mut response = Response::new(Body::empty());
            apply_radio_headers(&mut response, codec, &head_name, wants_icy_metadata(req_headers));
            response
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// Resolves codec and display name for `HEAD` on one station id.
/// The current configuration gates first: a station whose input
/// is disabled or no longer a radio input resolves nothing even
/// while its registry entry lingers through a reload, so `HEAD`
/// answers like `GET` (404). On an enabled radio input the live
/// registry supplies the active codec during a format handoff,
/// with the configured station as the fallback.
pub(crate) async fn radio_head_info_for_id(state: &AppState, station_id: &str) -> Option<(CodecKind, String)> {
    let (input_name, station_name) = parse_radio_station_id(station_id)?;
    let input = state.app_config.get_input_by_name(&input_name.as_str().intern())?;
    if !input.enabled || !input.input_type.is_music_radio() {
        return None;
    }
    if let Some(info) = state.radio.station_head_info(station_id).await {
        return Some(info);
    }
    let radio = input.radio.as_ref()?;
    let cfg = radio.stations.iter().find(|s| s.name.as_ref() == station_name)?;
    let codec = match cfg.format {
        RadioFormat::Mp3 => CodecKind::Mp3,
        RadioFormat::Aac => CodecKind::Aac,
    };
    Some((codec, cfg.name.to_string()))
}

/// Resolves codec and display name for `HEAD` on a visible station.
pub(crate) async fn radio_head_info_for_station(
    state: &AppState,
    station: &VisibleRadioStation,
) -> Option<(CodecKind, String)> {
    radio_head_info_for_id(state, &station.id).await
}

fn station_session_token(fingerprint: &Fingerprint, username: &str, station: &VisibleRadioStation) -> String {
    let key_id = if station.virtual_id != 0 {
        u64::from(station.virtual_id)
    } else {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in station.id.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    };
    create_session_fingerprint_u64(fingerprint, username, key_id, false)
}

/// Serves `HEAD` or `GET` for a visible radio station outside the IPTV
/// live endpoints (Web UI `/music/radio/{id}` and Subsonic `/rest/stream`).
pub(crate) async fn serve_visible_radio_station(
    state: &Arc<AppState>,
    target: &ConfigTarget,
    credentials: &ProxyUserCredentials,
    station: &VisibleRadioStation,
    headers: &HeaderMap,
    fingerprint: &Fingerprint,
    method: &Method,
) -> Response<Body> {
    if *method == Method::HEAD {
        let Some((codec, head_name)) = radio_head_info_for_station(state, station).await else {
            return StatusCode::NOT_FOUND.into_response();
        };
        let mut response = Response::new(Body::empty());
        apply_radio_headers(&mut response, codec, &head_name, wants_icy_metadata(headers));
        return response;
    }
    let (input_name, station_name) =
        parse_radio_station_id(&station.id).unwrap_or_else(|| (String::new(), station.name.clone()));
    let channel = match station.xtream_item.as_ref() {
        Some(item) => item.to_stream_channel(target.id),
        None => match station.m3u_item.as_ref() {
            Some(item) => item.to_stream_channel(target.id),
            None => StreamChannel {
                target_id: target.id,
                virtual_id: station.virtual_id,
                provider_id: 0,
                input_name: unique_arc_str(input_name.as_str()),
                item_type: PlaylistItemType::Live,
                cluster: XtreamCluster::Live,
                group: unique_arc_str(input_name.as_str()),
                title: unique_arc_str(station_name.as_str()),
                url: radio_station_url(&station.id).into(),
                ..StreamChannel::default()
            },
        },
    };
    let input = state.app_config.get_input_by_name(&channel.input_name).unwrap_or_else(|| {
        Arc::new(ConfigInput {
            name: Arc::clone(&channel.input_name),
            input_type: InputType::MusicRadio,
            enabled: true,
            ..ConfigInput::default()
        })
    });
    let session_token = station_session_token(fingerprint, &credentials.username, station);
    let session_token =
        resolve_token_for_route(state, fingerprint, &credentials.username, station.virtual_id, &session_token, false)
            .await;
    let transition_guard = state.active_users.acquire_playback_transition(&credentials.username, &session_token).await;
    let user_session = state.active_users.get_and_update_user_session(&credentials.username, &session_token).await;
    if !radio_station_request_valid(state, &input, &station.id).await {
        return StatusCode::NOT_FOUND.into_response();
    }
    let (admission, grace_mode, request_class) = resolve_playback_request_admission(
        &state.admission_ctx(),
        credentials,
        fingerprint,
        user_session.as_ref(),
        &session_token,
        false,
        EvictionReentryGuard::Session(&session_token),
        false,
        false,
    )
    .await;
    if admission.is_reentry_suppressed() {
        return StatusCode::FORBIDDEN.into_response();
    }
    radio_stream_response_guarded(
        fingerprint,
        state,
        channel,
        &station.id,
        headers,
        &input,
        target,
        credentials,
        admission.permission(),
        admission.kind().unwrap_or(crate::api::model::ConnectionKind::Normal),
        Some(session_token.as_str()),
        Some(request_class),
        grace_mode,
        Some(transition_guard),
        false,
    )
    .await
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{
        model::{InputType, PlaylistItem, PlaylistItemHeader, XtreamPlaylistItem},
        utils::Internable,
    };

    fn input(input_type: InputType) -> ConfigInput {
        ConfigInput { name: Arc::from("test-radio"), input_type, ..ConfigInput::default() }
    }

    fn xtream_record(url: &str, input_url: &str) -> XtreamPlaylistItem {
        XtreamPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader { url: url.intern(), input_url: input_url.intern(), ..Default::default() },
        })
    }

    #[test]
    fn station_whose_url_a_mapping_rewrote_still_resolves() {
        let record = xtream_record("https://rewritten.example/jazz", "radio://test-radio::Jazz");
        assert_eq!(record.url.as_ref(), "https://rewritten.example/jazz", "mapping rewrote the target url");
        assert_eq!(
            radio_station_id_for(&input(InputType::MusicRadio), record.override_source_url()),
            Some("test-radio::Jazz".to_string()),
            "the frozen original url keeps the station routable"
        );
    }

    #[test]
    fn unmapped_station_resolves_from_its_url() {
        let record = xtream_record("radio://test-radio::Jazz", "");
        assert_eq!(
            radio_station_id_for(&input(InputType::MusicRadio), record.override_source_url()),
            Some("test-radio::Jazz".to_string())
        );
    }

    #[test]
    fn live_item_mapped_to_a_radio_url_never_resolves() {
        let mapped = xtream_record("radio://test-radio::Jazz", "https://provider.example/live/ch1.ts");
        assert_eq!(mapped.override_source_url().as_ref(), "https://provider.example/live/ch1.ts");
        assert_eq!(radio_station_id_for(&input(InputType::M3u), mapped.override_source_url()), None);

        let unmapped_radio_url = xtream_record("radio://test-radio::Jazz", "");
        assert_eq!(radio_station_id_for(&input(InputType::M3u), unmapped_radio_url.override_source_url()), None);

        let provider_original = xtream_record("https://rewritten.example/ch1", "https://provider.example/live/ch1.ts");
        assert_eq!(radio_station_id_for(&input(InputType::MusicRadio), provider_original.override_source_url()), None);
    }

    #[test]
    fn radio_headers_mark_authenticated_responses_private() {
        let mut response = Response::new(Body::empty());
        apply_radio_headers(&mut response, CodecKind::Mp3, "Jazz", false);
        assert_eq!(response.headers().get("cache-control").unwrap(), "private, no-cache");
    }

    #[test]
    fn subsonic_only_stations_with_zero_virtual_id_get_distinct_session_tokens() {
        let fp = Fingerprint::new("fp".into(), "127.0.0.1".into(), "127.0.0.1:50000".parse().unwrap());
        let jazz = VisibleRadioStation {
            id: "test-radio::Jazz".to_string(),
            name: "Jazz".to_string(),
            logo: None,
            virtual_id: 0,
            xtream_item: None,
            m3u_item: None,
        };
        let blues = VisibleRadioStation {
            id: "test-radio::Blues".to_string(),
            name: "Blues".to_string(),
            logo: None,
            virtual_id: 0,
            xtream_item: None,
            m3u_item: None,
        };
        assert_ne!(
            station_session_token(&fp, "alice", &jazz),
            station_session_token(&fp, "alice", &blues),
            "distinct subsonic-only stations must not collide on virtual_id 0"
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn radio_head_probe_does_not_evict_live_connection() {
        use crate::model::{Config, RadioInputConfig, RadioStation, ReverseProxyConfig, StreamConfig};
        use shared::model::{AdmissionStrategy, M3uPlaylistItem, RadioFormat as SharedRadioFormat};
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            reverse_proxy: Some(ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: crate::model::ResourceRetryConfig::default(),
                disabled_header: None,
                stream: Some(StreamConfig {
                    grace_period_millis: 0,
                    admission_strategies: Some(vec![AdmissionStrategy::EvictUserOldest]),
                    ..StreamConfig::default()
                }),
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let mut user = ProxyUserCredentials::default();
        user.username = "radio-alice".to_string();
        user.max_connections = 1;

        let victim_addr: std::net::SocketAddr = "127.0.0.1:55701".parse().expect("addr");
        let victim_fp = Fingerprint::new("victim".into(), "127.0.0.1".into(), victim_addr);
        state.active_users.add_connection(&victim_addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "victim-token",
                virtual_id: 9001,
                provider: "provider-a",
                stream_url: "http://provider-1.example/live/9001.ts",
                addr: &victim_addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, "victim-token").await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, "victim-token").await {
            state.active_users.activate_grace_active(&user.username, "victim-token", version).await;
        }
        let victim_channel = StreamChannel {
            virtual_id: 9001,
            url: "http://provider-1.example/live/9001.ts".into(),
            ..StreamChannel::default()
        };
        state
            .connection_manager
            .update_connection(crate::api::model::ConnectionParams {
                meter_uid: 1,
                username: &user.username,
                max_connections: 1,
                soft_connections: 0,
                connection_kind: crate::api::model::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &victim_fp,
                provider: "provider-a".intern(),
                stream_channel: &victim_channel,
                user_agent: std::borrow::Cow::Borrowed("player/1.0"),
                session_token: Some("victim-token"),
            })
            .await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        let input = Arc::new(ConfigInput {
            id: 5,
            name: Arc::from("test-radio"),
            input_type: InputType::MusicRadio,
            enabled: true,
            radio: Some(RadioInputConfig {
                stations: vec![RadioStation {
                    name: Arc::from("Jazz"),
                    format: SharedRadioFormat::Mp3,
                    ..RadioStation::default()
                }],
            }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
            id: 1,
            name: "test".to_string(),
            enabled: true,
            output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
            ..shared::model::ConfigTargetDto::default()
        }));
        let pli = M3uPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader {
                url: "radio://test-radio::Jazz".intern(),
                input_url: "radio://test-radio::Jazz".intern(),
                virtual_id: shared::model::VirtualId::new(777),
                name: "Jazz".intern(),
                title: "Jazz".intern(),
                input_name: "test-radio".intern(),
                item_type: PlaylistItemType::Live,
                ..Default::default()
            },
        });
        let probe_addr: std::net::SocketAddr = "127.0.0.1:55702".parse().expect("addr");
        let probe_fp = Fingerprint::new("probe".into(), "127.0.0.1".into(), probe_addr);
        let outcome = crate::api::endpoints::m3u_api::m3u_api_stream_loaded(
            Arc::new(user.clone()),
            target,
            &probe_fp,
            &HeaderMap::new(),
            &state,
            pli,
            input,
            None,
            None,
            None,
            None,
            Some(tuliprox_repository::target_stream_item::ResolvedStreamTarget::Item),
            false,
            true,
        )
        .await;
        assert_eq!(outcome.response.status(), StatusCode::OK);
        assert_eq!(outcome.response.headers().get("icy-name").expect("icy-name"), "Jazz");
        assert!(
            state.active_users.get_user_session(&user.username, "victim-token").await.is_some(),
            "HEAD probe must not evict the live connection"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn radio_grace_instant_stream_plays_without_hold() {
        use crate::model::{Config, RadioInputConfig, RadioStation, ReverseProxyConfig, StreamConfig};
        use futures::StreamExt as _;
        use shared::model::{
            AdmissionStrategy, M3uPlaylistItem, RadioFormat as SharedRadioFormat, RadioIdle, RadioOrder,
        };
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            reverse_proxy: Some(ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: crate::model::ResourceRetryConfig::default(),
                disabled_header: None,
                stream: Some(StreamConfig {
                    grace_period_millis: 60_000,
                    admission_strategies: Some(vec![AdmissionStrategy::GraceInstantStream]),
                    ..StreamConfig::default()
                }),
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let station_cfg = crate::model::RadioStation {
            name: Arc::from("Jazz"),
            logo: None,
            filter: None,
            order: RadioOrder::Shuffle,
            format: SharedRadioFormat::Mp3,
            bitrate_kbps: 192,
            idle: RadioIdle::KeepRunning,
            ..Default::default()
        };
        state.radio.register_fake_station_for_test("test-radio::Jazz", station_cfg).await;
        state
            .radio
            .seed_catalog_for_test(vec![crate::api::model::RadioTrack {
                candidate_id: "track-1".to_string(),
                path: temp.path().join("song.mp3"),
                artist: "Artist".to_string(),
                title: "Title".to_string(),
                album: "Album".to_string(),
                album_artist: "Artist".to_string(),
                genre: "Jazz".to_string(),
                cover_url: None,
                duration_ms: 60_000,
                track_no: Some(1),
            }])
            .await;
        let mut user = ProxyUserCredentials::default();
        user.username = "radio-alice".to_string();
        user.max_connections = 1;

        let victim_addr: std::net::SocketAddr = "127.0.0.1:55741".parse().expect("addr");
        let victim_fp = Fingerprint::new("victim".into(), "127.0.0.1".into(), victim_addr);
        state.active_users.add_connection(&victim_addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "victim-token",
                virtual_id: 9001,
                provider: "provider-a",
                stream_url: "http://provider-1.example/live/9001.ts",
                addr: &victim_addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, "victim-token").await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, "victim-token").await {
            state.active_users.activate_grace_active(&user.username, "victim-token", version).await;
        }
        let victim_channel = StreamChannel {
            virtual_id: 9001,
            url: "http://provider-1.example/live/9001.ts".into(),
            ..StreamChannel::default()
        };
        state
            .connection_manager
            .update_connection(crate::api::model::ConnectionParams {
                meter_uid: 1,
                username: &user.username,
                max_connections: 1,
                soft_connections: 0,
                connection_kind: crate::api::model::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &victim_fp,
                provider: "provider-a".intern(),
                stream_channel: &victim_channel,
                user_agent: std::borrow::Cow::Borrowed("player/1.0"),
                session_token: Some("victim-token"),
            })
            .await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        let input = Arc::new(ConfigInput {
            id: 5,
            name: Arc::from("test-radio"),
            input_type: InputType::MusicRadio,
            enabled: true,
            radio: Some(RadioInputConfig {
                stations: vec![RadioStation {
                    name: Arc::from("Jazz"),
                    format: SharedRadioFormat::Mp3,
                    ..RadioStation::default()
                }],
            }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
            id: 1,
            name: "test".to_string(),
            enabled: true,
            output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
            ..shared::model::ConfigTargetDto::default()
        }));
        let pli = M3uPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader {
                url: "radio://test-radio::Jazz".intern(),
                input_url: "radio://test-radio::Jazz".intern(),
                virtual_id: shared::model::VirtualId::new(777),
                name: "Jazz".intern(),
                title: "Jazz".intern(),
                input_name: "test-radio".intern(),
                item_type: PlaylistItemType::Live,
                ..Default::default()
            },
        });
        let probe_addr: std::net::SocketAddr = "127.0.0.1:55742".parse().expect("addr");
        let probe_fp = Fingerprint::new("probe".into(), "127.0.0.1".into(), probe_addr);
        let outcome = crate::api::endpoints::m3u_api::m3u_api_stream_loaded(
            Arc::new(user.clone()),
            target,
            &probe_fp,
            &HeaderMap::new(),
            &state,
            pli,
            input,
            None,
            None,
            None,
            None,
            Some(tuliprox_repository::target_stream_item::ResolvedStreamTarget::Item),
            false,
            false,
        )
        .await;
        assert_eq!(outcome.response.status(), StatusCode::OK);
        assert_eq!(outcome.response.headers().get("icy-name").expect("icy-name"), "Jazz");
        assert!(
            state.active_users.get_user_session(&user.username, "victim-token").await.is_some(),
            "grace-instant admission must not evict the live connection"
        );
        assert_eq!(
            state.active_users.user_connections(&user.username).await,
            2,
            "an instant-grace listener counts provisionally instead of parking uncounted as pending-provider"
        );
        let mut body = Box::pin(outcome.response.into_body().into_data_stream());
        let first = tokio::time::timeout(std::time::Duration::from_secs(2), body.next())
            .await
            .expect("instant grace must not park the body behind the grace window")
            .expect("listener body yields a chunk")
            .expect("listener chunk reads");
        assert!(!first.is_empty(), "listener receives audio bytes immediately");
        drop(body);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn radio_get_for_disabled_input_does_not_evict_live_connection() {
        use crate::model::{Config, RadioInputConfig, RadioStation, ReverseProxyConfig, StreamConfig};
        use shared::model::{AdmissionStrategy, M3uPlaylistItem, RadioFormat as SharedRadioFormat};
        let temp = tempfile::tempdir().expect("tempdir");
        let config = Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            user_access_control: true,
            reverse_proxy: Some(ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: [0; 16],
                resource_retry: crate::model::ResourceRetryConfig::default(),
                disabled_header: None,
                stream: Some(StreamConfig {
                    grace_period_millis: 0,
                    admission_strategies: Some(vec![AdmissionStrategy::EvictUserOldest]),
                    ..StreamConfig::default()
                }),
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
            }),
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let mut user = ProxyUserCredentials::default();
        user.username = "radio-alice".to_string();
        user.max_connections = 1;

        let victim_addr: std::net::SocketAddr = "127.0.0.1:55731".parse().expect("addr");
        let victim_fp = Fingerprint::new("victim".into(), "127.0.0.1".into(), victim_addr);
        state.active_users.add_connection(&victim_addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "victim-token",
                virtual_id: 9001,
                provider: "provider-a",
                stream_url: "http://provider-1.example/live/9001.ts",
                addr: &victim_addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, "victim-token").await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, "victim-token").await {
            state.active_users.activate_grace_active(&user.username, "victim-token", version).await;
        }
        let victim_channel = StreamChannel {
            virtual_id: 9001,
            url: "http://provider-1.example/live/9001.ts".into(),
            ..StreamChannel::default()
        };
        state
            .connection_manager
            .update_connection(crate::api::model::ConnectionParams {
                meter_uid: 1,
                username: &user.username,
                max_connections: 1,
                soft_connections: 0,
                connection_kind: crate::api::model::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &victim_fp,
                provider: "provider-a".intern(),
                stream_channel: &victim_channel,
                user_agent: std::borrow::Cow::Borrowed("player/1.0"),
                session_token: Some("victim-token"),
            })
            .await;
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);

        let input = Arc::new(ConfigInput {
            id: 5,
            name: Arc::from("test-radio"),
            input_type: InputType::MusicRadio,
            enabled: false,
            radio: Some(RadioInputConfig {
                stations: vec![RadioStation {
                    name: Arc::from("Jazz"),
                    format: SharedRadioFormat::Mp3,
                    ..RadioStation::default()
                }],
            }),
            ..ConfigInput::default()
        });
        state.app_config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::clone(&input)],
            ..tuliprox_core::model::SourcesConfig::default()
        }));
        let target = Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
            id: 1,
            name: "test".to_string(),
            enabled: true,
            output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
            ..shared::model::ConfigTargetDto::default()
        }));
        let pli = M3uPlaylistItem::from(&PlaylistItem {
            header: PlaylistItemHeader {
                url: "radio://test-radio::Jazz".intern(),
                input_url: "radio://test-radio::Jazz".intern(),
                virtual_id: shared::model::VirtualId::new(777),
                name: "Jazz".intern(),
                title: "Jazz".intern(),
                input_name: "test-radio".intern(),
                item_type: PlaylistItemType::Live,
                ..Default::default()
            },
        });
        let probe_addr: std::net::SocketAddr = "127.0.0.1:55732".parse().expect("addr");
        let probe_fp = Fingerprint::new("probe".into(), "127.0.0.1".into(), probe_addr);
        let outcome = crate::api::endpoints::m3u_api::m3u_api_stream_loaded(
            Arc::new(user.clone()),
            target,
            &probe_fp,
            &HeaderMap::new(),
            &state,
            pli,
            input,
            None,
            None,
            None,
            None,
            Some(tuliprox_repository::target_stream_item::ResolvedStreamTarget::Item),
            false,
            false,
        )
        .await;
        assert_eq!(outcome.response.status(), StatusCode::NOT_FOUND, "a disabled radio input answers 404");
        assert!(
            state.active_users.get_user_session(&user.username, "victim-token").await.is_some(),
            "a validation failure must not evict the live connection"
        );
        assert_eq!(state.active_users.user_connections(&user.username).await, 1);
    }

    async fn precheck_state(
        temp: &std::path::Path,
        user_access_control: bool,
        max_connections: u32,
        soft_connections: u16,
    ) -> (Arc<crate::api::model::AppState>, ProxyUserCredentials) {
        use crate::model::Config;
        let config = Config {
            storage_dir: temp.to_string_lossy().into_owned(),
            backup_dir: Some(temp.join("backup").to_string_lossy().into_owned()),
            user_access_control,
            custom_stream_response_enabled: false,
            ..Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let mut user = ProxyUserCredentials::default();
        user.username = "precheck-alice".to_string();
        user.max_connections = max_connections;
        user.soft_connections = soft_connections;
        let victim_addr: std::net::SocketAddr = "127.0.0.1:55711".parse().expect("addr");
        state.active_users.add_connection(&victim_addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "victim-token",
                virtual_id: 9001,
                provider: "test-radio",
                stream_url: "radio://test-radio::Jazz",
                addr: &victim_addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Normal),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, "victim-token").await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, "victim-token").await {
            state.active_users.activate_grace_active(&user.username, "victim-token", version).await;
        }
        (state, user)
    }

    #[tokio::test]
    async fn prelisten_check_honors_access_control_and_soft_slots() {
        use axum::response::IntoResponse;
        let temp = tempfile::tempdir().expect("tempdir");
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: InputType::MusicRadio,
            enabled: true,
            ..ConfigInput::default()
        };
        let target = Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
            id: 1,
            name: "test".to_string(),
            enabled: true,
            output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
            ..shared::model::ConfigTargetDto::default()
        }));
        let pli = StreamChannel { url: "radio://test-radio::Jazz".into(), ..StreamChannel::default() };
        let probe_addr: std::net::SocketAddr = "127.0.0.1:55712".parse().expect("addr");
        let fingerprint = Fingerprint::new("probe".into(), "127.0.0.1".to_string(), probe_addr);

        // Access control off: the configured limit must not reject
        // the second stream, so the request reaches the station
        // lookup (unknown here) instead of the exhausted answer.
        let (state, user) = precheck_state(temp.path(), false, 1, 0).await;
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            pli.clone(),
            "test-radio::Jazz",
            &HeaderMap::new(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some("second-token"),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "disabled access control never exhausts");

        // Hard and soft slots both taken: the pre-check must reject
        // before any pipeline starts, with the exhausted answer.
        let (state, user) = precheck_state(temp.path(), true, 1, 1).await;
        let soft_addr: std::net::SocketAddr = "127.0.0.1:55713".parse().expect("addr");
        state.active_users.add_connection(&soft_addr).await;
        state
            .active_users
            .create_user_session(crate::api::model::CreateUserSessionParams {
                user: &user,
                session_token: "victim-soft-token",
                virtual_id: 9002,
                provider: "test-radio",
                stream_url: "radio://test-radio::Jazz",
                addr: &soft_addr,
                client_ip: "",
                connection_permission: UserConnectionPermission::Allowed,
                connection_kind: Some(crate::api::model::ConnectionKind::Soft),
                socket_bound: false,
                tp_session_id: None,
                classic_fallback_token: None,
            })
            .await;
        state.active_users.mark_grace_active(&user.username, "victim-soft-token").await;
        if let Some(version) = state.active_users.grace_active_version(&user.username, "victim-soft-token").await {
            state.active_users.activate_grace_active(&user.username, "victim-soft-token", version).await;
        }
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            pli,
            "test-radio::Jazz",
            &HeaderMap::new(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some("second-token"),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY, "full hard and soft slots reject at the pre-check");
        assert_eq!(
            response.headers().get(shared::model::HEADER_TULIPROX_REJECTION).expect("rejection header"),
            "admission_rejected"
        );
    }

    #[test]
    fn icy_name_header_survives_non_ascii_station_names() {
        let mut response = Response::new(Body::empty());
        apply_radio_headers(&mut response, CodecKind::Mp3, "Klassik Caf\u{e9}", false);
        assert_eq!(response.headers().get("icy-name").expect("icy-name present for a non-ASCII name"), "Klassik Caf_");
    }

    #[tokio::test]
    async fn radio_stream_acquires_transition_guard_when_caller_passes_none() {
        use axum::response::IntoResponse;
        use std::time::Duration;
        let temp = tempfile::tempdir().expect("tempdir");
        let (state, user) = precheck_state(temp.path(), false, 1, 0).await;
        let input = ConfigInput {
            name: Arc::from("test-radio"),
            input_type: InputType::MusicRadio,
            enabled: true,
            ..ConfigInput::default()
        };
        let target = Arc::new(ConfigTarget::from(&shared::model::ConfigTargetDto {
            id: 1,
            name: "test".to_string(),
            enabled: true,
            output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
            ..shared::model::ConfigTargetDto::default()
        }));
        let pli = StreamChannel { url: "radio://test-radio::Jazz".into(), ..StreamChannel::default() };
        let probe_addr: std::net::SocketAddr = "127.0.0.1:55721".parse().expect("addr");
        let fingerprint = Fingerprint::new("probe".into(), "127.0.0.1".to_string(), probe_addr);

        let held_guard = state.active_users.acquire_playback_transition(&user.username, "guard-token").await;
        let task_state = Arc::clone(&state);
        let task_user = user.clone();
        let task_input = input.clone();
        let task_target = Arc::clone(&target);
        let task = tokio::spawn(async move {
            let fingerprint = Fingerprint::new("probe".into(), "127.0.0.1".to_string(), probe_addr);
            radio_stream_response_guarded(
                &fingerprint,
                &task_state,
                pli,
                "test-radio::Jazz",
                &HeaderMap::new(),
                &task_input,
                &task_target,
                &task_user,
                UserConnectionPermission::Allowed,
                crate::api::model::ConnectionKind::Normal,
                Some("guard-token"),
                None,
                None,
                None,
                false,
            )
            .await
            .into_response()
            .status()
        });
        let parked = tokio::time::timeout(Duration::from_millis(300), task).await;
        assert!(parked.is_err(), "the call must wait for the held transition guard instead of proceeding");
        drop(held_guard);
        // The spawned task was cancelled by the timeout drop; a fresh
        // call after releasing the guard reaches the station lookup.
        let response = radio_stream_response_guarded(
            &fingerprint,
            &state,
            StreamChannel { url: "radio://test-radio::Jazz".into(), ..StreamChannel::default() },
            "test-radio::Jazz",
            &HeaderMap::new(),
            &input,
            &target,
            &user,
            UserConnectionPermission::Allowed,
            crate::api::model::ConnectionKind::Normal,
            Some("guard-token"),
            None,
            None,
            None,
            false,
        )
        .await
        .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "unknown station still answers 404 after the guard");
    }
}
