use super::{test_channel, ActiveUserManager, UserConnectionData};
use arc_swap::ArcSwapOption;
use shared::{
    model::{StreamInfo, StreamInfoParams},
    utils::Internable,
};
use std::{
    collections::HashSet,
    net::SocketAddr,
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tuliprox_core::model::Config;
use tuliprox_repository::GeoIp;

fn test_manager() -> ActiveUserManager {
    let config = Config::default();
    let geoip = Arc::new(ArcSwapOption::<GeoIp>::default());
    let event_manager = Arc::new(crate::EventManager::new());
    ActiveUserManager::new(&config, &geoip, &event_manager)
}

#[tokio::test]
async fn record_and_read_back() {
    let manager = test_manager();
    manager.record_manual_switch_preference("alice", "198.51.100.1", 7, 42, 9001).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, Some(9001));
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 43).await, None);
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.2", 7, 42).await, None);
    assert_eq!(manager.manual_switch_preference("bob", "198.51.100.1", 7, 42).await, None);
}

#[tokio::test]
async fn empty_username_or_client_ip_ignored() {
    let manager = test_manager();
    manager.record_manual_switch_preference("", "198.51.100.1", 7, 42, 9001).await;
    manager.record_manual_switch_preference("alice", "", 7, 42, 9001).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, None);
    let connections = manager.connections.read().await;
    assert!(connections.manual_switch_preferences.is_empty());
}

#[tokio::test]
async fn expired_preference_is_not_returned_and_gc_removes_it() {
    let manager = test_manager();
    let past = Instant::now().checked_sub(Duration::from_secs(120)).expect("past instant");
    {
        let mut connections = manager.connections.write().await;
        connections.record_manual_switch_preference_at("alice", "198.51.100.1", 7, 42, 9001, past);
    }
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, None);
    if let Some(gc_ts) = &manager.gc_ts {
        gc_ts.store(0, Ordering::SeqCst);
    }
    manager.gc();
    let connections = manager.connections.read().await;
    assert!(connections.manual_switch_preferences.get("alice").is_none_or(std::collections::HashMap::is_empty));
}

#[tokio::test]
async fn per_user_cap_evicts_earliest_expiry() {
    let manager = test_manager();
    let base = Instant::now();
    {
        let mut connections = manager.connections.write().await;
        for idx in 0..64u32 {
            connections.record_manual_switch_preference_at("alice", "198.51.100.1", 7, 1000 + idx, 9000 + idx, base);
        }
        // Group 1000 expires first, so the next insert evicts it at the cap.
        if let Some(pref) = connections
            .manual_switch_preferences
            .get_mut("alice")
            .and_then(|prefs| prefs.get_mut(&("198.51.100.1".to_string(), 7, 1000)))
        {
            pref.expires_at = base + Duration::from_secs(1);
        }
        connections.record_manual_switch_preference_at("alice", "198.51.100.1", 7, 1064, 9064, base);
        let prefs =
            connections.manual_switch_preferences.get("alice").map(std::collections::HashMap::len).unwrap_or_default();
        assert_eq!(prefs, 64);
        // The entry with the earliest expiry (group 1000) was evicted.
        assert!(!connections.manual_switch_preferences.get("alice").is_some_and(|p| p.contains_key(&(
            "198.51.100.1".to_string(),
            7,
            1000
        ))));
        assert!(connections.manual_switch_preferences.get("alice").is_some_and(|p| p.contains_key(&(
            "198.51.100.1".to_string(),
            7,
            1064
        ))));
    }
}

#[tokio::test]
async fn clear_single_and_clear_if_member() {
    let manager = test_manager();
    manager.record_manual_switch_preference("alice", "198.51.100.1", 7, 42, 9001).await;
    // A newer preference for a different member must survive clear_if_member of the old one.
    manager.clear_manual_switch_preference_if_member("alice", "198.51.100.1", 7, 42, 9002).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, Some(9001));
    manager.clear_manual_switch_preference_if_member("alice", "198.51.100.1", 7, 42, 9001).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, None);

    manager.record_manual_switch_preference("alice", "198.51.100.1", 7, 42, 9001).await;
    manager.clear_manual_switch_preference("alice", "198.51.100.1", 7, 42).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, None);
    let connections = manager.connections.read().await;
    assert!(!connections.manual_switch_preferences.contains_key("alice"));
}

#[tokio::test]
async fn clear_user_and_retain_users() {
    let manager = test_manager();
    manager.record_manual_switch_preference("alice", "198.51.100.1", 7, 42, 9001).await;
    manager.record_manual_switch_preference("bob", "198.51.100.1", 7, 42, 9002).await;
    manager.clear_user_manual_switch_preferences("alice").await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, None);
    assert_eq!(manager.manual_switch_preference("bob", "198.51.100.1", 7, 42).await, Some(9002));

    let keep: HashSet<String> = HashSet::from(["alice".to_string()]);
    manager.retain_manual_switch_preference_users(&keep).await;
    assert_eq!(manager.manual_switch_preference("bob", "198.51.100.1", 7, 42).await, None);
}

#[allow(clippy::too_many_arguments)]
async fn push_stream(
    manager: &ActiveUserManager,
    username: &str,
    uid: u32,
    addr: SocketAddr,
    client_ip: &str,
    target_id: u16,
    group_vid: u32,
    shared: bool,
    preserved: bool,
) {
    let mut channel = test_channel(9000 + uid);
    channel.target_id = target_id;
    channel.group_virtual_id = Some(group_vid);
    channel.shared = shared;
    let mut stream = StreamInfo::new(StreamInfoParams {
        uid,
        meter_uid: 0,
        username,
        addr: &addr,
        client_ip,
        provider: "provider-a".intern(),
        stream_channel: channel,
        user_agent: "ua".to_string(),
        country_code: None,
        session_token: None,
    });
    stream.preserved = preserved;
    let mut connections = manager.connections.write().await;
    let data = connections.by_key.entry(username.to_string()).or_insert_with(|| UserConnectionData::new(0, 1, 0));
    data.streams.push(stream);
}

#[tokio::test]
async fn sync_shared_records_for_active_viewers_clears_on_none_and_ignores_non_matching() {
    let manager = test_manager();
    let alice_addr: SocketAddr = "127.0.0.1:50001".parse().expect("addr");
    let bob_addr: SocketAddr = "198.51.100.20:50002".parse().expect("addr");
    let other_addr: SocketAddr = "127.0.0.1:50003".parse().expect("addr");
    // Matching shared group viewers: alice has an explicit client IP, bob falls back to the peer IP.
    push_stream(&manager, "alice", 1, alice_addr, "198.51.100.10", 1, 42, true, false).await;
    push_stream(&manager, "bob", 2, bob_addr, "", 1, 42, true, false).await;
    // Non-matching streams: other group, not shared, other target, preserved.
    push_stream(&manager, "carol", 3, other_addr, "198.51.100.30", 1, 43, true, false).await;
    push_stream(&manager, "dave", 4, other_addr, "198.51.100.40", 1, 42, false, false).await;
    push_stream(&manager, "eve", 5, other_addr, "198.51.100.50", 2, 42, true, false).await;
    push_stream(&manager, "frank", 6, other_addr, "198.51.100.60", 1, 42, true, true).await;
    manager.record_manual_switch_preference("carol", "198.51.100.30", 1, 43, 7777).await;

    manager.sync_shared_manual_switch_preference(1, 42, Some(9001)).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.10", 1, 42).await, Some(9001));
    assert_eq!(manager.manual_switch_preference("bob", "198.51.100.20", 1, 42).await, Some(9001));
    assert_eq!(manager.manual_switch_preference("carol", "198.51.100.30", 1, 42).await, None);
    assert_eq!(manager.manual_switch_preference("dave", "198.51.100.40", 1, 42).await, None);
    assert_eq!(manager.manual_switch_preference("eve", "198.51.100.50", 2, 42).await, None);
    assert_eq!(manager.manual_switch_preference("frank", "198.51.100.60", 1, 42).await, None);
    assert_eq!(manager.manual_switch_preference("carol", "198.51.100.30", 1, 43).await, Some(7777));

    manager.sync_shared_manual_switch_preference(1, 42, None).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.10", 1, 42).await, None);
    assert_eq!(manager.manual_switch_preference("bob", "198.51.100.20", 1, 42).await, None);
    assert_eq!(manager.manual_switch_preference("carol", "198.51.100.30", 1, 43).await, Some(7777));

    // Clearing with no viewer left resurrects nothing.
    manager.sync_shared_manual_switch_preference(9, 999, None).await;
    assert_eq!(manager.manual_switch_preference("alice", "198.51.100.10", 9, 999).await, None);
}

#[tokio::test]
async fn repeated_reads_do_not_mutate() {
    let manager = test_manager();
    manager.record_manual_switch_preference("alice", "198.51.100.1", 7, 42, 9001).await;
    for _ in 0..3 {
        assert_eq!(manager.manual_switch_preference("alice", "198.51.100.1", 7, 42).await, Some(9001));
    }
    let connections = manager.connections.read().await;
    assert_eq!(connections.manual_switch_preferences.get("alice").map(std::collections::HashMap::len), Some(1));
}
