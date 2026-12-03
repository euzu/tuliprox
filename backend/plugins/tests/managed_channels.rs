//! Real wasm reconciliation: create/update/delete, failure fallback and durable ownership.
mod common;
use common::probe_entry;
use serde_json::{json, Value};
use sha2::Digest;
use shared::model::{
    ManagedChannelRequest, ManagedChannelStage, ManagedChannelsOutput, ManagedDestination, PlaylistEntry, PluginHost,
    PluginRunReport, PluginStateDto,
};
use std::{fmt::Write, fs, path::PathBuf};
use tempfile::TempDir;
use tuliprox_core::model::PluginsConfig;
use tuliprox_plugins::{PluginServices, PluginSystem};

struct Staged {
    system: PluginSystem,
    config: PluginsConfig,
    root: TempDir,
    data: TempDir,
}
fn stage_fixture(fixture_id: &str, owners: &[&str]) -> Option<Staged> {
    let crate_slug = fixture_id.replace('-', "_");
    let wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../target/plugin-fixtures/build/wasm32-wasip2/release/plugin_fixture_{crate_slug}.wasm"));
    if !wasm.is_file() {
        return common::skip_missing_fixture(&format!("build {fixture_id} fixture with bin/build_plugin_fixture.sh"));
    }
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let wasm = fs::read(wasm).unwrap();
    let hash = sha2::Sha256::digest(&wasm).iter().fold(String::new(), |mut hex, byte| {
        let _ = write!(hex, "{byte:02x}");
        hex
    });
    let manifest_template = match fixture_id {
        "managed-probe" => include_str!("../../../plugins/plugin-api/fixtures/managed-probe/manifest.yml"),
        "managed-probe-v1-1" => include_str!("../../../plugins/plugin-api/fixtures/managed-probe-v1-1/manifest.yml"),
        _ => panic!("unknown fixture {fixture_id}"),
    };
    let mut approvals = serde_json::Map::new();
    for owner in owners {
        let dir = root.path().join(owner);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("plugin.wasm"), &wasm).unwrap();
        let manifest = manifest_template.replace(&format!("id: {fixture_id}"), &format!("id: {owner}"));
        fs::write(dir.join("manifest.yml"), manifest).unwrap();
        approvals.insert(owner.to_string(), json!({"wasm_sha256":hash,"capabilities":["storage","playlist_write"]}));
    }
    fs::write(data.path().join("approvals.json"), Value::Object(approvals).to_string()).unwrap();
    let config = PluginsConfig {
        enabled: true,
        directory: root.path().to_string_lossy().into(),
        plugins: owners.iter().map(|owner| probe_entry(owner, json!({}))).collect(),
        ..Default::default()
    };
    let system =
        PluginSystem::load(&config, PluginServices::new(reqwest::Client::new(), data.path().into())).unwrap().unwrap();
    for owner in owners {
        assert_eq!(system.api_summary(owner, Some(&config)).unwrap().state, PluginStateDto::Enabled);
    }
    Some(Staged { system, config, root, data })
}

fn stage(owners: &[&str]) -> Option<Staged> { stage_fixture("managed-probe", owners) }

async fn set(system: &PluginSystem, owner: &str, value: Value) {
    system.api_rpc_call(owner, "set", value.to_string().as_bytes(), || true).await.unwrap();
}

async fn output(system: &PluginSystem, owner: &str, input: &str) -> ManagedChannelsOutput {
    let inputs = vec![input.to_string()];
    let request =
        ManagedChannelRequest { destination: ManagedDestination::Input, name: input, stage: None, inputs: &inputs };
    system.managed_channels(owner, &request, &mut PluginRunReport::default()).await.unwrap()
}

async fn channels(system: &PluginSystem, input: &str) -> Vec<shared::model::PlaylistItem> {
    let inputs = vec![input.to_string()];
    let request =
        ManagedChannelRequest { destination: ManagedDestination::Input, name: input, stage: None, inputs: &inputs };
    let mut result = Vec::new();
    for owner in system.plugin_ids() {
        result.extend(system.managed_channels(&owner, &request, &mut PluginRunReport::default()).await.unwrap().items);
    }
    result
}

async fn target_channels(
    system: &PluginSystem,
    name: &str,
    stage: ManagedChannelStage,
    inputs: &[&str],
) -> Vec<shared::model::PlaylistItem> {
    let inputs = inputs.iter().map(ToString::to_string).collect::<Vec<_>>();
    let request =
        ManagedChannelRequest { destination: ManagedDestination::Target, name, stage: Some(stage), inputs: &inputs };
    system.managed_channels("managed-probe", &request, &mut PluginRunReport::default()).await.unwrap().items
}

#[tokio::test]
async fn reconcile_adds_updates_and_deletes_without_changing_identity() {
    let Some(s) = stage(&["managed-probe"]) else { return };
    let first = channels(&s.system, "provider").await;
    assert_eq!(first.len(), 2);
    assert_eq!(&*first[0].header.input_name, "provider");
    assert_eq!(first[0].header.id, first[0].header.input_stream_id);
    assert_ne!(&*first[0].header.input_stream_id, "provider-id-spoof");
    set(&s.system, "managed-probe", json!({"count":1,"variant":"new","label":"Renamed"})).await;
    let updated = channels(&s.system, "provider").await;
    assert_eq!(updated.len(), 1);
    assert_eq!(first[0].get_uuid(), updated[0].get_uuid());
    assert_ne!(first[0].header.url, updated[0].header.url);
    assert_eq!(&*updated[0].header.name, "Renamed 0");
    set(&s.system, "managed-probe", json!({"destination":"provider"})).await;
    assert!(channels(&s.system, "unselected-input").await.is_empty());
    set(&s.system, "managed-probe", json!({"mode":"empty"})).await;
    assert!(channels(&s.system, "provider").await.is_empty());
    set(&s.system, "managed-probe", json!({"mode":"fail"})).await;
    assert!(channels(&s.system, "provider").await.is_empty(), "empty success must replace the previous nonempty cache");
}

#[tokio::test]
async fn errors_traps_timeouts_and_invalid_snapshots_keep_last_good_channels() {
    let Some(s) = stage(&["managed-probe"]) else { return };
    let first = channels(&s.system, "provider").await;
    for state in [json!({"mode":"fail"}), json!({"mode":"trap"}), json!({"mode":"spin"}), json!({"duplicate":true})] {
        set(&s.system, "managed-probe", state).await;
        let fallback = channels(&s.system, "provider").await;
        assert_eq!(
            fallback.iter().map(PlaylistEntry::get_uuid).collect::<Vec<_>>(),
            first.iter().map(PlaylistEntry::get_uuid).collect::<Vec<_>>()
        );
    }
    // Restart with the last guest state still invalid: fallback must come from disk.
    let restarted = PluginSystem::load(&s.config, PluginServices::new(reqwest::Client::new(), s.data.path().into()))
        .unwrap()
        .unwrap();
    assert_eq!(channels(&restarted, "provider").await.len(), 2);
    // Once the breaker trips the contribution must still survive subsequent refreshes.
    set(&restarted, "managed-probe", json!({"mode":"fail"})).await;
    for _ in 0..8 {
        assert_eq!(channels(&restarted, "provider").await.len(), 2);
    }
}

#[tokio::test]
async fn snapshots_are_owner_scoped_and_disabled_plugins_stop_contributing() {
    let Some(s) = stage(&["owner-one", "owner-two"]) else { return };
    let first = channels(&s.system, "provider").await;
    assert_eq!(first.len(), 4);
    assert_ne!(first[0].get_uuid(), first[2].get_uuid(), "same guest id must not collide between owners");
    set(&s.system, "owner-one", json!({"mode":"empty"})).await;
    let remaining = channels(&s.system, "provider").await;
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0].get_uuid(), first[2].get_uuid());
    let mut config = s.config.clone();
    config.plugins[1].enabled = false;
    s.system.reload(&config);
    assert!(channels(&s.system, "provider").await.is_empty());
    config.plugins[1].enabled = true;
    s.system.reload(&config);
    assert_eq!(channels(&s.system, "provider").await.len(), 2);
    assert!(s.root.path().join("owner-two/plugin.wasm").is_file());
}

#[tokio::test]
async fn purging_one_owner_cannot_remove_another_owners_snapshots() {
    // "managed" is a valid plugin id: the host snapshot root must be outside plugin KV dirs.
    let Some(s) = stage(&["managed", "other-owner"]) else { return };
    assert_eq!(channels(&s.system, "provider").await.len(), 4);
    let snapshots = s.data.path().join(".managed-channels");
    assert!(snapshots.join("managed").is_dir());
    assert!(snapshots.join("other-owner").is_dir());
    set(&s.system, "other-owner", json!({"mode":"fail"})).await;
    let mut config = s.config.clone();
    config.plugins.retain(|entry| entry.id != "managed");
    let guard = s.system.install_lock().await;
    s.system.api_uninstall(&guard, "managed", true, &config).await.unwrap();
    drop(guard);
    assert!(!snapshots.join("managed").exists());
    assert!(snapshots.join("other-owner").is_dir());
    assert_eq!(channels(&s.system, "provider").await.len(), 2, "other owner must retain its last-good fallback");
}

#[tokio::test]
async fn destination_and_stage_snapshots_are_isolated_and_origins_cannot_escape_target() {
    let Some(s) = stage(&["managed-probe"]) else { return };
    let a = target_channels(&s.system, "Alpha", ManagedChannelStage::AfterFilter, &["provider"]).await;
    let b = target_channels(&s.system, "Beta", ManagedChannelStage::AfterFilter, &["provider"]).await;
    assert_eq!(a.len(), 2);
    assert_eq!(b.len(), 2);
    assert_ne!(a[0].get_uuid(), b[0].get_uuid());
    let before = target_channels(&s.system, "Alpha", ManagedChannelStage::BeforeFilter, &["provider"]).await;
    assert_eq!(a[0].get_uuid(), before[0].get_uuid(), "moving insertion point should preserve channel identity");
    set(&s.system, "managed-probe", json!({"source_input":"outside-target"})).await;
    assert_eq!(
        target_channels(&s.system, "Alpha", ManagedChannelStage::AfterFilter, &["provider"]).await.len(),
        2,
        "invalid response keeps last-good snapshot"
    );
    assert!(target_channels(&s.system, "Unseen", ManagedChannelStage::AfterFilter, &["provider"]).await.is_empty());
    assert!(
        target_channels(&s.system, "Alpha", ManagedChannelStage::AfterFilter, &["other-provider"]).await.is_empty(),
        "revoked input must not survive in fallback"
    );
    set(&s.system, "managed-probe", json!({"mode":"empty"})).await;
    assert!(target_channels(&s.system, "Alpha", ManagedChannelStage::AfterFilter, &["provider"]).await.is_empty());
    set(&s.system, "managed-probe", json!({"mode":"fail"})).await;
    assert_eq!(target_channels(&s.system, "Alpha", ManagedChannelStage::BeforeFilter, &["provider"]).await.len(), 2);
    assert_eq!(target_channels(&s.system, "Beta", ManagedChannelStage::AfterFilter, &["provider"]).await.len(), 2);
}

fn assert_output_matches(actual: &ManagedChannelsOutput, expected: &ManagedChannelsOutput) {
    assert_eq!(actual.items.len(), expected.items.len());
    for (a, b) in actual.items.iter().zip(&expected.items) {
        assert_eq!(a.get_uuid(), b.get_uuid());
        assert_eq!(a.header.id, b.header.id);
        assert_eq!(a.header.name, b.header.name);
        assert_eq!(a.header.epg_channel_id, b.header.epg_channel_id);
        assert_eq!(a.header.failover_group, b.header.failover_group);
    }
    assert_eq!(actual.guide_channels, expected.guide_channels);
    assert_eq!(actual.programmes.len(), expected.programmes.len());
    for (a, b) in actual.programmes.iter().zip(&expected.programmes) {
        assert_eq!(a.get_transient_channel_id(), b.get_transient_channel_id());
        assert_eq!(a.start, b.start);
        assert_eq!(a.stop, b.stop);
        assert_eq!(a.title, b.title);
        assert_eq!(a.desc, b.desc);
        assert_eq!(a.sub_title, b.sub_title);
        assert_eq!(a.episode_nums, b.episode_nums);
        assert_eq!(a.categories, b.categories);
        assert_eq!(a.is_live, b.is_live);
    }
}

#[tokio::test]
async fn v1_1_roundtrip_persists_failover_groups_programmes_and_guide_channels() {
    let Some(s) = stage_fixture("managed-probe-v1-1", &["managed-probe-v1-1"]) else { return };
    set(
        &s.system,
        "managed-probe-v1-1",
        json!({
            "count": 2,
            "programmes_per_channel": 2,
            "guide_channels": 1,
            "failover_keys": ["  event-42  ", "   "],
            "programme_channel_case": "lower"
        }),
    )
    .await;

    let first = output(&s.system, "managed-probe-v1-1", "provider").await;
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.items[0].header.failover_group.as_deref(), Some("event-42"));
    assert_eq!(first.items[1].header.failover_group, None);
    assert_eq!(first.items[0].header.epg_channel_id.as_deref(), Some("Managed.0"));
    assert_eq!(first.items[1].header.epg_channel_id.as_deref(), Some("Managed.1"));

    assert_eq!(first.guide_channels.len(), 1);
    assert_eq!(first.guide_channels[0].id, "Guide.0");
    assert_eq!(first.guide_channels[0].names, vec!["Guide 0".to_string()]);
    assert_eq!(first.guide_channels[0].icon.as_deref(), Some("https://img.test/guide-0.png"));

    // 2 channels * 2 programmes + 1 guide channel * 2 programmes = 6
    assert_eq!(first.programmes.len(), 6);
    assert_eq!(first.programmes[0].get_transient_channel_id().as_ref(), "Managed.0");
    assert_eq!(first.programmes[0].title.as_deref(), Some("Channel 0 Prog 0"));
    assert_eq!(first.programmes[0].sub_title.as_deref(), Some("Sub"));
    assert_eq!(first.programmes[0].episode_nums.len(), 1);
    assert_eq!(first.programmes[0].episode_nums[0].system.as_deref(), Some("xmltv_ns"));
    assert_eq!(first.programmes[0].episode_nums[0].value.as_ref(), "1.0");
    assert_eq!(first.programmes[2].get_transient_channel_id().as_ref(), "Managed.1");
    assert_eq!(first.programmes[4].get_transient_channel_id().as_ref(), "Guide.0");
    assert_eq!(first.programmes[4].title.as_deref(), Some("Guide 0 Prog 0"));

    // Snapshot file on disk must be version 2 with all fields
    let bindings_dir = s.data.path().join(".managed-channels/managed-probe-v1-1/bindings");
    let entries: Vec<_> = fs::read_dir(&bindings_dir).unwrap().map(|e| e.unwrap().path()).collect();
    assert_eq!(entries.len(), 1);
    let raw: Value = serde_json::from_slice(&fs::read(&entries[0]).unwrap()).unwrap();
    assert_eq!(raw["version"], 2);
    assert_eq!(raw["items"].as_array().unwrap().len(), 2);
    assert_eq!(raw["programmes"].as_array().unwrap().len(), 6);
    assert_eq!(raw["guide_channels"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn v1_1_invalid_results_keep_previous_snapshot_and_restart_fallback_includes_programmes() {
    let Some(s) = stage_fixture("managed-probe-v1-1", &["managed-probe-v1-1"]) else { return };
    set(
        &s.system,
        "managed-probe-v1-1",
        json!({
            "count": 2,
            "programmes_per_channel": 1,
            "guide_channels": 1,
            "failover_keys": ["fg-a", "fg-b"]
        }),
    )
    .await;
    let first = output(&s.system, "managed-probe-v1-1", "provider").await;
    assert_eq!(first.items.len(), 2);
    assert_eq!(first.programmes.len(), 3);
    assert_eq!(first.guide_channels.len(), 1);

    for bad_state in [
        json!({"mode": "invalid_programme_channel"}),
        json!({"mode": "stop_le_start"}),
        json!({"mode": "duplicate_guide_id"}),
        json!({"mode": "oversize"}),
    ] {
        set(&s.system, "managed-probe-v1-1", bad_state.clone()).await;
        let fallback = output(&s.system, "managed-probe-v1-1", "provider").await;
        assert_output_matches(&fallback, &first);
    }

    // Restart with the last state still failing: fallback from disk must include channels, failover keys,
    // programmes, and guide channels.
    set(&s.system, "managed-probe-v1-1", json!({"mode": "fail"})).await;
    let restarted = PluginSystem::load(&s.config, PluginServices::new(reqwest::Client::new(), s.data.path().into()))
        .unwrap()
        .unwrap();
    let from_disk = output(&restarted, "managed-probe-v1-1", "provider").await;
    assert_output_matches(&from_disk, &first);
}

#[tokio::test]
async fn v1_1_invalid_epg_ids_keep_the_previous_snapshot() {
    let Some(s) = stage_fixture("managed-probe-v1-1", &["managed-probe-v1-1"]) else { return };
    set(&s.system, "managed-probe-v1-1", json!({"count": 1, "programmes_per_channel": 1, "guide_channels": 0})).await;
    let first = output(&s.system, "managed-probe-v1-1", "provider").await;
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.programmes.len(), 1);

    for bad in [json!("x\u{1}y"), json!("e".repeat(257))] {
        set(&s.system, "managed-probe-v1-1", json!({"count": 1, "guide_channels": 0, "epg_id": bad})).await;
        let fallback = output(&s.system, "managed-probe-v1-1", "provider").await;
        assert_output_matches(&fallback, &first);
    }
}

#[tokio::test]
async fn v1_snapshot_file_still_loads_under_v1_1_host() {
    let Some(s) = stage_fixture("managed-probe-v1-1", &["managed-probe-v1-1"]) else { return };
    set(&s.system, "managed-probe-v1-1", json!({"count": 1, "guide_channels": 0, "failover_group": "fg"})).await;
    let initial = output(&s.system, "managed-probe-v1-1", "provider").await;
    assert_eq!(initial.items.len(), 1);

    // Overwrite the binding file with a v1 snapshot JSON (no programmes/guide_channels fields)
    // and make the plugin fail so the host falls back to the v1 file on disk.
    let bindings_dir = s.data.path().join(".managed-channels/managed-probe-v1-1/bindings");
    let snapshot_path = fs::read_dir(&bindings_dir).unwrap().next().unwrap().unwrap().path();
    let mut raw: Value = serde_json::from_slice(&fs::read(&snapshot_path).unwrap()).unwrap();
    let obj = raw.as_object_mut().unwrap();
    obj.insert("version".to_string(), json!(1));
    obj.remove("programmes");
    obj.remove("guide_channels");
    fs::write(&snapshot_path, serde_json::to_vec(&raw).unwrap()).unwrap();

    set(&s.system, "managed-probe-v1-1", json!({"mode": "fail"})).await;
    let loaded = output(&s.system, "managed-probe-v1-1", "provider").await;
    assert_eq!(loaded.items.len(), 1);
    assert_eq!(loaded.items[0].get_uuid(), initial.items[0].get_uuid());
    assert!(loaded.programmes.is_empty());
    assert_eq!(loaded.guide_channels, Vec::<shared::model::PluginEpgChannel>::new());
}
