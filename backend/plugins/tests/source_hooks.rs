//! `playlist.loaded` batch position: the v1-1 hook, the v1 fallback and the
//! load-time conflict between the two.
mod common;

use common::probe_entry;
use serde_json::{json, Value};
use shared::model::{HookCtx, PlaylistItem, PluginHost, PluginRunReport, PluginStateDto};
use std::{fs, path::PathBuf};
use tempfile::TempDir;
use tuliprox_core::model::PluginsConfig;
use tuliprox_plugins::{PluginServices, PluginSystem};

struct Staged {
    system: PluginSystem,
    config: PluginsConfig,
    _root: TempDir,
    _data: TempDir,
}

fn fixture_wasm(fixture: &str) -> Option<PathBuf> {
    let slug = fixture.replace('-', "_");
    let wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join(format!("../../target/plugin-fixtures/build/wasm32-wasip2/release/plugin_fixture_{slug}.wasm"));
    if !wasm.is_file() {
        return common::skip_missing_fixture(&format!("build {fixture} fixture with bin/build_plugin_fixture.sh"));
    }
    Some(wasm)
}

/// `id` names both the plugin directory and the config entry; the manifest's
/// `id:` line is rewritten to it.
fn stage(fixture: &str, id: &str, manifest: &str, settings: Value, batch_size: u32) -> Option<Staged> {
    let wasm = fixture_wasm(fixture)?;
    let root = tempfile::tempdir().expect("plugins dir");
    let data = tempfile::tempdir().expect("data dir");
    let dir = root.path().join(id);
    fs::create_dir(&dir).expect("plugin dir");
    fs::copy(&wasm, dir.join("plugin.wasm")).expect("copy wasm");
    let manifest = manifest.replace(&format!("id: {fixture}"), &format!("id: {id}"));
    fs::write(dir.join("manifest.yml"), manifest).expect("write manifest");
    let config = PluginsConfig {
        enabled: true,
        directory: root.path().to_string_lossy().into(),
        batch_size,
        plugins: vec![probe_entry(id, settings)],
        ..Default::default()
    };
    let system =
        PluginSystem::load(&config, PluginServices::new(reqwest::Client::new(), data.path().into())).expect("load");
    Some(Staged { system: system.expect("plugins are enabled"), config, _root: root, _data: data })
}

/// `pass/index/count/len`, as the v1-1 fixture writes it into every title.
fn batches(items: &[PlaylistItem]) -> Vec<(u64, u32, u32, usize)> {
    items
        .iter()
        .map(|item| {
            let title = item.header.title.to_string();
            let parts: Vec<&str> = title.split('/').collect();
            assert_eq!(parts.len(), 4, "unexpected title `{title}`");
            (
                parts[0].parse().expect("pass"),
                parts[1].parse().expect("index"),
                parts[2].parse().expect("count"),
                parts[3].parse().expect("len"),
            )
        })
        .collect()
}

#[tokio::test]
async fn each_batch_carries_its_index_count_and_the_shared_pass_id() {
    let Some(s) = stage(
        "source-probe-v1-1",
        "source-probe-v1-1",
        include_str!("../../../plugins/plugin-api/fixtures/source-probe-v1-1/manifest.yml"),
        json!({}),
        2,
    ) else {
        return;
    };
    let mut items = common::items(5);
    let ctx = HookCtx::new("target").with_input("input");
    s.system.on_playlist_loaded(&ctx, &mut items, &mut PluginRunReport::default()).await.expect("hook runs");

    let seen = batches(&items);
    let pass = seen[0].0;
    assert_eq!(seen, [(pass, 0, 3, 2), (pass, 0, 3, 2), (pass, 1, 3, 2), (pass, 1, 3, 2), (pass, 2, 3, 1)]);

    let mut again = common::items(5);
    s.system.on_playlist_loaded(&ctx, &mut again, &mut PluginRunReport::default()).await.expect("hook runs");
    assert_ne!(batches(&again)[0].0, pass, "a second dispatch is a new pass");
}

#[tokio::test]
async fn a_v1_source_plugin_still_receives_every_batch() {
    let Some(s) = stage(
        "pipeline-probe",
        "pipe-loaded",
        include_str!("../../../plugins/plugin-api/fixtures/pipeline-probe/manifests/pipe-loaded.yml"),
        json!({"loaded": {"title_suffix": "!"}}),
        2,
    ) else {
        return;
    };
    let mut items = common::items(5);
    let ctx = HookCtx::new("target").with_input("input");
    s.system.on_playlist_loaded(&ctx, &mut items, &mut PluginRunReport::default()).await.expect("hook runs");
    let titles: Vec<String> = items.iter().map(|item| item.header.title.to_string()).collect();
    assert_eq!(titles, ["channel 0!", "channel 1!", "channel 2!", "channel 3!", "channel 4!"]);
}

#[tokio::test]
async fn a_component_exporting_both_source_hook_interfaces_is_rejected_at_load() {
    let Some(s) = stage(
        "source-probe-both",
        "source-probe-both",
        include_str!("../../../plugins/plugin-api/fixtures/source-probe-both/manifest.yml"),
        json!({}),
        PluginsConfig::default().batch_size,
    ) else {
        return;
    };
    let summary = s.system.api_summary("source-probe-both", Some(&s.config)).expect("listed");
    assert_eq!(summary.state, PluginStateDto::Invalid);
    let failure = summary.failure.unwrap_or_default();
    assert!(failure.contains("exports both `source-hooks` and `source-hooks-v1-1`"), "{failure}");
}

#[tokio::test]
async fn a_background_plugin_leaves_the_playlist_alone_and_runs_after_the_hook_returns() {
    let manifest = include_str!("../../../plugins/plugin-api/fixtures/source-probe-v1-1/manifest.yml")
        .replace("resources:\n", "resources:\n  playlist_loaded: background\n");
    let Some(s) = stage("source-probe-v1-1", "source-probe-v1-1", &manifest, json!({}), 2) else {
        return;
    };
    let mut items = common::items(5);
    let before = common::snapshot(&items);
    let ctx = HookCtx::new("target").with_input("input");
    assert!(
        s.system.scope(shared::model::PluginHook::PlaylistLoaded, &ctx).is_none(),
        "the update never materializes items for a background plugin"
    );
    assert!(s.system.background_loaded_scope(&ctx).is_some());
    let mut report = PluginRunReport::default();
    s.system.on_playlist_loaded(&ctx, &mut items, &mut report).await.expect("hook runs");
    s.system.observe_playlist_loaded(&ctx, &mut items.iter().map(std::borrow::Cow::Borrowed)).await;
    assert_eq!(common::snapshot(&items), before, "the plugin's changes are not applied");

    let calls = || s.system.api_stats("source-probe-v1-1").map_or(0, |stats| stats.calls);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while calls() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(calls(), 1, "the plugin still saw the load, in the background");
    assert_eq!(
        s.system.fingerprint(shared::model::PluginHook::PlaylistLoaded),
        None,
        "it does not change the playlist"
    );
}

#[tokio::test]
async fn a_waiting_background_load_keeps_the_plugin_snapshot_that_spooled_it() {
    let base_manifest = include_str!("../../../plugins/plugin-api/fixtures/source-probe-v1-1/manifest.yml")
        .replace("resources:\n", "resources:\n  playlist_loaded: background\n");
    let news_manifest = format!("{base_manifest}scope:\n  groups: [\"^News$\"]\n");
    let sport_manifest = format!("{base_manifest}scope:\n  groups: [\"^Sport$\"]\n");
    let Some(s) = stage("source-probe-v1-1", "source-probe-v1-1", &news_manifest, json!({}), 10) else {
        return;
    };

    let item = |name: &str, group: &str| {
        let mut entry = common::items(1).remove(0);
        entry.header.name = name.into();
        entry.header.group = group.into();
        entry
    };
    let ctx = HookCtx::new("target").with_input("input");

    // Submit an active pass and a waiting pass while the plugin is scoped to `News`.
    let pass_one = [item("n1", "News"), item("s1", "Sport")];
    let pass_two = [item("n2", "News"), item("s2", "Sport")];
    s.system.observe_playlist_loaded(&ctx, &mut pass_one.iter().map(std::borrow::Cow::Borrowed)).await;
    s.system.observe_playlist_loaded(&ctx, &mut pass_two.iter().map(std::borrow::Cow::Borrowed)).await;

    // Reload the plugin with a `Sport` scope before the queued `News` spools execute.
    fs::write(PathBuf::from(&s.config.directory).join("source-probe-v1-1/manifest.yml"), &sport_manifest)
        .expect("rewrite manifest");
    s.system.reload(&s.config);

    // Let the pre-reload `News` spools drain; they must execute against the `News` snapshot,
    // never feeding `News` items into the newly reloaded `Sport` plugin record.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let sport_stats_before = s.system.api_stats("source-probe-v1-1").expect("stats");
    assert_eq!(sport_stats_before.calls, 0, "the Sport-scoped snapshot must not receive the News spools");

    // A fresh load after reload spools and delivers only the `Sport` items to the `Sport` snapshot.
    let pass_three = [item("n3", "News"), item("s3", "Sport"), item("s4", "Sport")];
    s.system.observe_playlist_loaded(&ctx, &mut pass_three.iter().map(std::borrow::Cow::Borrowed)).await;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    while s.system.api_stats("source-probe-v1-1").map_or(0, |stats| stats.calls) == 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let sport_stats = s.system.api_stats("source-probe-v1-1").expect("stats");
    assert_eq!(sport_stats.calls, 1);
    assert_eq!(sport_stats.hooks[0].kept, 2);
}

#[tokio::test]
async fn inline_background_loaded_mode_completes_before_observe_returns() {
    let manifest = include_str!("../../../plugins/plugin-api/fixtures/source-probe-v1-1/manifest.yml")
        .replace("resources:\n", "resources:\n  playlist_loaded: background\n");
    let Some(wasm) = fixture_wasm("source-probe-v1-1") else { return };
    let root = tempfile::tempdir().expect("plugins dir");
    let data = tempfile::tempdir().expect("data dir");
    let dir = root.path().join("source-probe-v1-1");
    fs::create_dir(&dir).expect("plugin dir");
    fs::copy(&wasm, dir.join("plugin.wasm")).expect("copy wasm");
    fs::write(dir.join("manifest.yml"), &manifest).expect("write manifest");
    let config = PluginsConfig {
        enabled: true,
        directory: root.path().to_string_lossy().into(),
        batch_size: 2,
        plugins: vec![probe_entry("source-probe-v1-1", json!({}))],
        ..Default::default()
    };
    let services = PluginServices::new(reqwest::Client::new(), data.path().into()).with_inline_background_loaded(true);
    let system = PluginSystem::load(&config, services).expect("load").expect("enabled");

    let items = common::items(3);
    let ctx = HookCtx::new("target").with_input("input");
    system.observe_playlist_loaded(&ctx, &mut items.iter().map(std::borrow::Cow::Borrowed)).await;
    assert_eq!(
        system.api_stats("source-probe-v1-1").map_or(0, |stats| stats.calls),
        1,
        "one-shot inline mode must complete before observe_playlist_loaded returns"
    );
}

#[tokio::test]
async fn a_waiting_background_load_is_dropped_when_approved_capabilities_change() {
    let base_manifest = include_str!("../../../plugins/plugin-api/fixtures/source-probe-v1-1/manifest.yml")
        .replace("resources:\n", "resources:\n  playlist_loaded: background\n");
    let with_process = format!("{base_manifest}capabilities:\n  process: true\n");
    let without_process = base_manifest;
    let Some(s) = stage("source-probe-v1-1", "source-probe-v1-1", &with_process, json!({}), 10) else {
        return;
    };

    let ctx = HookCtx::new("target").with_input("input");
    let pass_one = common::items(1);
    let pass_two = common::items(1);
    s.system.observe_playlist_loaded(&ctx, &mut pass_one.iter().map(std::borrow::Cow::Borrowed)).await;
    s.system.observe_playlist_loaded(&ctx, &mut pass_two.iter().map(std::borrow::Cow::Borrowed)).await;

    // Drop `process` capability and approve the replacement before pass_two executes.
    fs::write(PathBuf::from(&s.config.directory).join("source-probe-v1-1/manifest.yml"), &without_process)
        .expect("rewrite manifest");
    s.system.reload(&s.config);
    let summary = s.system.api_summary("source-probe-v1-1", Some(&s.config)).expect("summary");
    assert_eq!(summary.state, PluginStateDto::PendingApproval);
    let guard = s.system.install_lock().await;
    let body =
        shared::model::PluginApproveDto { wasm_sha256: summary.wasm_sha256, capabilities: Vec::new(), mcp: false };
    let approved = s.system.api_approve(&guard, "source-probe-v1-1", &body, &s.config).await.expect("approve");
    assert_eq!(approved.state, PluginStateDto::Enabled);

    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert_eq!(
        s.system.api_stats("source-probe-v1-1").map_or(0, |stats| stats.calls),
        0,
        "queued snapshot with old capabilities must not run after capability change"
    );
}
