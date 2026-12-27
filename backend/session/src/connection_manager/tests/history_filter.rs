use super::*;
use shared::{
    foundation::get_filter,
    model::{ConnectFailureReason, FailureStage, StreamHistoryEventType},
};
use std::time::Duration;
use tuliprox_core::model::{StreamHistoryConfig, StreamHistoryRecord};

/// What a reload of the config does with a changed history section.
async fn reload(manager: &ConnectionManager, config: &StreamHistoryConfig) {
    manager.set_history_filter(config.filter.clone());
    manager.reload_history_writer(Some(config)).await;
}

fn history_config(directory: &std::path::Path, filter_text: Option<&str>) -> StreamHistoryConfig {
    StreamHistoryConfig {
        stream_history_enabled: true,
        stream_history_batch_size: 100,
        stream_history_retention_days: 1,
        stream_history_directory: directory.to_string_lossy().into_owned(),
        filter_text: filter_text.map(str::to_string),
        filter: filter_text.map(|text| get_filter(text, None).expect("filter compiles")),
    }
}

fn channel(group: &str, virtual_id: u32) -> StreamChannel {
    StreamChannel {
        virtual_id,
        group: group.intern(),
        title: format!("channel-{virtual_id}").intern(),
        ..make_stream_info("provider_1", "channel").channel
    }
}

async fn current_batch(manager: &Arc<ConnectionManager>) -> Vec<StreamHistoryRecord> {
    match manager.history_writer().load_full() {
        Some(writer) => writer.get_current_batch().await.unwrap_or_default(),
        None => Vec::new(),
    }
}

async fn register(
    manager: &Arc<ConnectionManager>,
    addr: SocketAddr,
    channel: &StreamChannel,
    uid: u32,
) -> RegisteredPlaybackRequest {
    let fingerprint = tuliprox_core::model::Fingerprint::new(format!("fp-{addr}"), addr.ip().to_string(), addr);
    manager.add_connection(&addr).await;
    let registered = manager
        .update_connection_with_uid(
            ConnectionParams {
                meter_uid: 0,
                username: "history-user",
                max_connections: 10,
                soft_connections: 0,
                connection_kind: crate::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &fingerprint,
                provider: "provider_1".intern(),
                stream_channel: channel,
                user_agent: std::borrow::Cow::Borrowed("player/1.0"),
                session_token: None,
            },
            ConnectionHistoryMode::EmitConnect,
            uid,
            None,
        )
        .await;
    assert!(registered.display_stream.is_some(), "registration must succeed");
    registered
}

async fn finish_disconnect(manager: &Arc<ConnectionManager>, mut registered: RegisteredPlaybackRequest) {
    let uid = registered.display_stream.as_ref().map(|stream| stream.uid);
    let mut cleanup = registered.into_body_cleanup().expect("body cleanup present");
    cleanup.finish(None, PROVIDER_END_CLOSED, 0, None, None);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if manager.user_manager.active_streams().await.iter().all(|stream| Some(stream.uid) != uid) {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("disconnect cleanup must release the claim");
}

fn event_types(records: &[StreamHistoryRecord]) -> Vec<StreamHistoryEventType> {
    records.iter().map(|record| record.event_type).collect()
}

#[tokio::test]
async fn no_filter_writes_connect_and_disconnect() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager = create_test_connection_manager_with_history(Some(&history_config(dir.path(), None)));
    let addr: SocketAddr = "127.0.0.1:7101".parse().unwrap();
    let registered = register(&manager, addr, &channel("Movies", 1), 1).await;
    assert!(registered.display_stream.as_ref().is_some_and(|stream| stream.record_history));

    finish_disconnect(&manager, registered).await;
    assert_eq!(
        event_types(&current_batch(&manager).await),
        [StreamHistoryEventType::Connect, StreamHistoryEventType::Disconnect]
    );
}

#[tokio::test]
async fn filter_decides_connect_and_disconnect_together() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager =
        create_test_connection_manager_with_history(Some(&history_config(dir.path(), Some("Group = \"News\""))));
    let news_addr: SocketAddr = "127.0.0.1:7102".parse().unwrap();
    let movies_addr: SocketAddr = "127.0.0.1:7103".parse().unwrap();
    let news = register(&manager, news_addr, &channel("News", 2), 2).await;
    let movies = register(&manager, movies_addr, &channel("Movies", 3), 3).await;
    assert!(news.display_stream.as_ref().is_some_and(|stream| stream.record_history));
    assert!(!movies.display_stream.as_ref().is_some_and(|stream| stream.record_history));

    finish_disconnect(&manager, news).await;
    finish_disconnect(&manager, movies).await;
    assert_eq!(
        event_types(&current_batch(&manager).await),
        [StreamHistoryEventType::Connect, StreamHistoryEventType::Disconnect]
    );
}

#[tokio::test]
async fn reload_to_deny_keeps_the_written_disconnect() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager =
        create_test_connection_manager_with_history(Some(&history_config(dir.path(), Some("Group = \"News\""))));
    let addr: SocketAddr = "127.0.0.1:7104".parse().unwrap();
    let registered = register(&manager, addr, &channel("News", 4), 4).await;
    assert_eq!(event_types(&current_batch(&manager).await), [StreamHistoryEventType::Connect]);

    reload(&manager, &history_config(dir.path(), Some("Group = \"Sports\""))).await;
    finish_disconnect(&manager, registered).await;
    assert_eq!(event_types(&current_batch(&manager).await), [StreamHistoryEventType::Disconnect]);
}

#[tokio::test]
async fn a_written_connect_gets_its_disconnect_after_the_stream_was_taken_over() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager =
        create_test_connection_manager_with_history(Some(&history_config(dir.path(), Some("Group = \"News\""))));
    let addr: SocketAddr = "127.0.0.1:7108".parse().unwrap();
    let first = register(&manager, addr, &channel("News", 8), 8).await;
    assert_eq!(event_types(&current_batch(&manager).await), [StreamHistoryEventType::Connect]);

    manager.set_history_filter(Some(get_filter("Group = \"Sports\"", None).expect("filter compiles")));
    let again = register(&manager, addr, &channel("News", 8), 8).await;
    assert!(again.display_stream.as_ref().is_some_and(|stream| stream.record_history), "the first connect is written");
    finish_disconnect(&manager, again).await;
    drop(first);
    assert_eq!(
        current_batch(&manager).await.last().map(|record| record.event_type),
        Some(StreamHistoryEventType::Disconnect)
    );
}

#[tokio::test]
async fn reload_to_allow_keeps_the_skipped_disconnect() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager =
        create_test_connection_manager_with_history(Some(&history_config(dir.path(), Some("Group = \"Sports\""))));
    let addr: SocketAddr = "127.0.0.1:7105".parse().unwrap();
    let registered = register(&manager, addr, &channel("News", 5), 5).await;
    assert!(!registered.display_stream.as_ref().is_some_and(|stream| stream.record_history));
    assert!(current_batch(&manager).await.is_empty());

    reload(&manager, &history_config(dir.path(), Some("Group = \"News\""))).await;
    finish_disconnect(&manager, registered).await;
    assert!(current_batch(&manager).await.is_empty(), "a skipped connect must not gain a disconnect");
}

#[tokio::test]
async fn failed_connect_uses_the_current_filter() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager =
        create_test_connection_manager_with_history(Some(&history_config(dir.path(), Some("Group = \"News\""))));

    let mut news = make_stream_info("provider_1", "channel-6");
    news.channel.group = "News".intern();
    manager.record_connect_failed_with_provider_failure(
        &news,
        ConnectFailureReason::ProviderError,
        FailureStage::FirstByte,
        None,
        None,
        None,
    );
    let mut movies = make_stream_info("provider_1", "channel-7");
    movies.channel.group = "Movies".intern();
    manager.record_connect_failed_with_provider_failure(
        &movies,
        ConnectFailureReason::ProviderError,
        FailureStage::FirstByte,
        None,
        None,
        None,
    );
    assert_eq!(event_types(&current_batch(&manager).await), [StreamHistoryEventType::ConnectFailed]);

    reload(&manager, &history_config(dir.path(), Some("Group = \"Movies\""))).await;
    manager.record_connect_failed_with_provider_failure(
        &news,
        ConnectFailureReason::ProviderError,
        FailureStage::FirstByte,
        None,
        None,
        None,
    );
    manager.record_connect_failed_with_provider_failure(
        &movies,
        ConnectFailureReason::ProviderError,
        FailureStage::FirstByte,
        None,
        None,
        None,
    );
    assert_eq!(event_types(&current_batch(&manager).await), [StreamHistoryEventType::ConnectFailed]);
}

#[tokio::test]
async fn failed_connect_records_the_country_of_the_viewer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let manager = create_test_connection_manager_with_geo_ip(
        Some(&history_config(dir.path(), None)),
        Some(GeoIp::test_new("NL")),
    );
    let mut info = make_stream_info("provider_1", "channel-8");
    info.client_ip = "203.0.113.7".to_string();
    info.country_code = None;
    manager.record_connect_failed_with_provider_failure(
        &info,
        ConnectFailureReason::ProviderError,
        FailureStage::FirstByte,
        None,
        None,
        None,
    );
    let records = current_batch(&manager).await;
    assert_eq!(records.iter().map(|record| record.country.as_deref()).collect::<Vec<_>>(), [Some("NL")]);
}

#[tokio::test]
async fn only_a_forced_end_is_recorded_as_kicked() {
    use shared::model::StreamEndedReason;

    for (port, reason, expected) in [
        (7111, StreamEndedReason::Stopped, DisconnectReason::ClientClosed),
        (7112, StreamEndedReason::Kicked, DisconnectReason::ClientKicked),
        (7113, StreamEndedReason::Preempted, DisconnectReason::ClientKicked),
    ] {
        let dir = tempfile::tempdir().expect("temp dir");
        let manager = create_test_connection_manager_with_history(Some(&history_config(dir.path(), None)));
        let addr = SocketAddr::from(([127, 0, 0, 1], port));
        let _registered = register(&manager, addr, &channel("News", 9), 9).await;
        manager.release_user_sessions_with_reason(&addr, reason).await;
        let records = current_batch(&manager).await;
        assert_eq!(
            records.iter().map(|record| record.disconnect_reason).collect::<Vec<_>>(),
            [None, Some(expected)],
            "{reason:?}"
        );
    }
}
