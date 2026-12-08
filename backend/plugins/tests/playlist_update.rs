//! `request-playlist-update` through a real component: permission, mapping and
//! the per-plugin rate limit.
mod common;

use common::{default_services, load_probe, probe_entry, Probe};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tuliprox_plugins::{PlaylistUpdateRequest, PlaylistUpdateRequestError, PluginServices};

struct Harness {
    probe: Probe,
    seen: Arc<Mutex<Vec<PlaylistUpdateRequest>>>,
    outcome: Arc<Mutex<Result<String, PlaylistUpdateRequestError>>>,
}

fn load(id: &str, outcome: Result<String, PlaylistUpdateRequestError>) -> Option<Harness> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let outcome = Arc::new(Mutex::new(outcome));
    let (services_seen, services_outcome) = (Arc::clone(&seen), Arc::clone(&outcome));
    let probe = load_probe(vec![probe_entry(id, serde_json::json!({}))], move |data| {
        PluginServices::new(reqwest::Client::new(), data).with_request_playlist_update(Arc::new(move |request| {
            services_seen.lock().expect("seen requests").push(request);
            services_outcome.lock().expect("outcome").clone()
        }))
    })?;
    Some(Harness { probe, seen, outcome })
}

async fn request(probe: &Probe, id: &str, targets: &[&str]) -> Value {
    let body = serde_json::json!({ "targets": targets }).to_string();
    let answer =
        probe.system.api_rpc_call(id, "request", body.as_bytes(), || true).await.expect("the rpc call itself succeeds");
    serde_json::from_str(&answer).expect("the probe answers JSON")
}

#[tokio::test]
async fn an_accepted_request_returns_the_run_id_and_names_the_targets() {
    let Some(harness) = load("update-probe", Ok("run-42".to_string())) else { return };
    let answer = request(&harness.probe, "update-probe", &["TV", "Radio"]).await;

    assert_eq!(answer["run"], "run-42");
    assert_eq!(
        *harness.seen.lock().expect("seen requests"),
        [PlaylistUpdateRequest {
            plugin_id: Arc::from("update-probe"),
            targets: vec!["TV".into(), "Radio".into()],
            stored_inputs: false
        }]
    );
}

#[tokio::test]
async fn a_busy_update_maps_to_busy() {
    let Some(harness) = load("update-probe", Err(PlaylistUpdateRequestError::Busy)) else { return };
    let answer = request(&harness.probe, "update-probe", &["TV"]).await;
    assert_eq!(answer["error"], "busy");
}

#[tokio::test]
async fn without_a_host_handler_the_call_is_unavailable() {
    let Some(probe) = load_probe(vec![probe_entry("update-probe", serde_json::json!({}))], default_services) else {
        return;
    };
    let answer = request(&probe, "update-probe", &["TV"]).await;
    assert_eq!(answer["error"], "unavailable");
}

#[tokio::test]
async fn without_the_managed_channel_hook_the_call_is_forbidden() {
    let Some(harness) = load("update-probe-forbidden", Ok("run-1".to_string())) else { return };
    let answer = request(&harness.probe, "update-probe-forbidden", &["TV"]).await;
    assert_eq!(answer["error"], "forbidden");
    assert!(harness.seen.lock().expect("seen requests").is_empty(), "the handler never runs");
}

#[tokio::test]
async fn a_second_accepted_request_within_the_window_is_rate_limited() {
    let Some(harness) = load("update-probe", Ok("run-1".to_string())) else { return };
    assert_eq!(request(&harness.probe, "update-probe", &["TV"]).await["run"], "run-1");
    assert_eq!(request(&harness.probe, "update-probe", &["TV"]).await["error"], "rate-limited");
}

#[tokio::test]
async fn a_rejected_request_does_not_consume_the_slot() {
    let Some(harness) = load("update-probe", Err(PlaylistUpdateRequestError::Busy)) else { return };
    assert_eq!(request(&harness.probe, "update-probe", &["TV"]).await["error"], "busy");
    *harness.outcome.lock().expect("outcome") = Ok("run-2".to_string());
    assert_eq!(request(&harness.probe, "update-probe", &["TV"]).await["run"], "run-2");
}

#[tokio::test]
async fn duplicate_and_over_limit_targets_are_normalized_and_bounded_through_the_component() {
    let Some(harness) = load("update-probe", Ok("run-7".to_string())) else { return };

    let over_count: Vec<String> = (0..65).map(|i| format!("Target-{i}")).collect();
    let over_refs: Vec<&str> = over_count.iter().map(String::as_str).collect();
    assert_eq!(request(&harness.probe, "update-probe", &over_refs).await["error"], "unknown-target:Target-64");
    assert!(harness.seen.lock().expect("seen requests").is_empty());

    let over_len = "z".repeat(257);
    assert_eq!(
        request(&harness.probe, "update-probe", &[over_len.as_str()]).await["error"],
        format!("unknown-target:{}", "z".repeat(256))
    );
    assert!(harness.seen.lock().expect("seen requests").is_empty());

    // Neither rejected call consumed the limiter slot, and duplicates collapse case-insensitively.
    assert_eq!(request(&harness.probe, "update-probe", &["TV", "tv", "Radio", "RADIO"]).await["run"], "run-7");
    assert_eq!(
        *harness.seen.lock().expect("seen requests"),
        [PlaylistUpdateRequest {
            plugin_id: Arc::from("update-probe"),
            targets: vec!["TV".into(), "Radio".into()],
            stored_inputs: false
        }]
    );
}
