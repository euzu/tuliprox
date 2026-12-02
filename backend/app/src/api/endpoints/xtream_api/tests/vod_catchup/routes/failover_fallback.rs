use super::{assert_replay, replay_routes, response, router, router_with_user_filter, Router};
use crate::{
    api::{
        api_utils::failover_group_hot_apply::try_hot_apply,
        model::{create_test_app_state, AppState},
    },
    model::{Config, ConfigSource, ConfigTarget, SourcesConfig, TargetOverridesEntry},
    repository::{
        get_target_storage_path, persist_playlist_views_with_groups, xtream_get_file_path, xtream_get_storage_path,
        FailoverGroupBatch, FailoverGroupMeta, FailoverGroupStore, PendingFailoverGroup, TargetPlaylistPersistOptions,
    },
};
use axum::http::header;
use shared::model::{
    ChannelMemberRefDto, FailoverGroupOrigin, FailoverGroupPolicy, FailoverGroupsTargetConfig, ManualFailoverGroupDto,
    PlaylistGroup, PlaylistItem, TargetFailoverOverridesDto, UUIDType, VirtualId, XtreamCluster,
};
use std::sync::Arc;

const GROUP_EPG: &str = "published.news";
const BACKUP_EPG: &str = "backup.news";
const ALIAS_EPG: &str = "alias.news";

fn archive_member(stream: &str, epg_id: &str) -> PlaylistItem {
    let mut item = super::super::super::m3u_timeshift_item();
    item.provider_id = stream.parse().unwrap();
    item.input_stream_id = stream.into();
    item.url = format!("channel/{stream}/index.m3u8").into();
    item.epg_channel_id = Some(epg_id.into());
    PlaylistItem::from(&item)
}

async fn assert_provider_archive(router: &Router, ids: &[VirtualId], start: &str) {
    for id in ids {
        for uri in replay_routes(&id.to_string(), start) {
            let res = response(router, &uri).await;
            assert!(res.status().is_redirection(), "{uri}: {}", res.status());
            assert_eq!(
                res.headers()[header::LOCATION],
                format!("http://provider.example/channel/video-{start}-1800.m3u8")
            );
        }
    }
}

async fn publish_archive_group(
    app: &AppState,
    target: &ConfigTarget,
    input_name: &str,
) -> ([VirtualId; 2], TargetFailoverOverridesDto) {
    let members = vec![archive_member("100", "primary.news"), archive_member("200", BACKUP_EPG)];
    let group_uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000001");
    let mut live = members[0].clone();
    live.header.uuid = group_uuid;
    live.header.failover_group_uuid = Some(group_uuid);
    live.header.epg_channel_id = Some(GROUP_EPG.into());
    let mut alias = live.clone();
    alias.header.uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000002");
    alias.header.epg_channel_id = Some(ALIAS_EPG.into());
    let mut playlist = vec![PlaylistGroup {
        id: 1,
        title: live.header.group.clone(),
        xtream_cluster: XtreamCluster::Live,
        channels: vec![live, alias],
    }];
    let mut batch = FailoverGroupBatch::with_groups(vec![PendingFailoverGroup {
        group_uuid,
        key: "news".into(),
        origin: FailoverGroupOrigin::Manual,
        policy: FailoverGroupPolicy::Priority,
        members,
        orphaned: vec![],
        epg_split: false,
    }]);
    let mut section = TargetFailoverOverridesDto::new(&target.name);
    section.groups.push(ManualFailoverGroupDto {
        id: "news".into(),
        name: "News".into(),
        policy: Some(FailoverGroupPolicy::Priority),
        members: ["100", "200"]
            .into_iter()
            .map(|stream| ChannelMemberRefDto { input: input_name.to_owned(), stream_id: stream.into() })
            .collect(),
        ..Default::default()
    });
    batch.meta.applied_overrides = Some(section.clone());
    persist_playlist_views_with_groups(
        &app.app_config,
        &mut playlist,
        None,
        None,
        target,
        Some(&app.playlists),
        TargetPlaylistPersistOptions::default(),
        &mut batch,
    )
    .await
    .unwrap();
    let published_ids = [playlist[0].channels[0].header.virtual_id, playlist[0].channels[1].header.virtual_id];
    (published_ids, section)
}

#[tokio::test]
async fn vod_catchup_failover_uses_the_published_channel_when_the_live_row_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let app = create_test_app_state(Config { storage_dir: dir.path().to_str().unwrap().into(), ..Config::default() });
    let mut target = super::super::super::short_epg_target();
    target.use_memory_cache = false;
    let options = target.options.get_or_insert_with(Default::default);
    // The other guide ID is also the backup member's EPG ID, not the group's published ID.
    options.epg_output.vod_catchup.insert(BACKUP_EPG.into(), 7u16.try_into().unwrap());
    let groups = FailoverGroupsTargetConfig { enabled: true, ..Default::default() };
    options.failover_groups = Some(groups);
    target.execution_plan.failover_groups = Some(groups);
    let target = Arc::new(target);
    let input =
        Arc::new(crate::model::ConfigInput { id: 1, enabled: true, ..super::super::super::m3u_timeshift_input() });
    app.app_config.sources.store(Arc::new(SourcesConfig {
        sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![target.clone()] }],
        inputs: vec![input.clone()],
        ..Default::default()
    }));
    let ([group_vid, alias_vid], mut section) = publish_archive_group(&app, &target, &input.name).await;

    let config = app.app_config.config.load_full();
    let target_path = get_target_storage_path(&config, &target.name).unwrap();
    let storage = xtream_get_storage_path(&config, &target.name).unwrap();
    let record = FailoverGroupStore::read_group(&target_path, group_vid).unwrap().unwrap();
    let ids = [group_vid, record.members[0].member_vid, alias_vid];
    let start = (chrono::Utc::now().timestamp() - 3_600).to_string();
    let player = router(app.clone(), &target, None, None);
    assert_provider_archive(&player, &ids, &start).await;

    std::fs::remove_file(xtream_get_file_path(&storage, XtreamCluster::Live)).unwrap();
    assert_provider_archive(&player, &ids, &start).await;

    section.groups[0].members.reverse();
    let next = TargetOverridesEntry {
        overrides: section,
        file: dir.path().join("failover.yml"),
        etag: "reordered".into(),
        findings: vec![],
    };
    assert!(try_hot_apply(&app, &target.name, &next).await);
    let reordered = FailoverGroupStore::read_group(&target_path, group_vid).unwrap().unwrap();
    assert_eq!(reordered.members[0].epg_channel_id.as_deref(), Some(BACKUP_EPG));
    assert_provider_archive(&player, &ids, &start).await;

    // Even a permissive content filter cannot be evaluated against a synthetic member row.
    let filtered = router_with_user_filter(app.clone(), &target, None, None, Some(r#"Group ~ ".*""#));
    for id in ids {
        assert_replay(&filtered, &id.to_string(), &start, None).await;
    }
    drop(router(app.clone(), &target, None, None));

    let unconfigured = app.app_config.sources.load_full();
    for (key, allowed, denied) in [(ALIAS_EPG, &ids[..2], &ids[2..]), (GROUP_EPG, &ids[2..], &ids[..2])] {
        let mut sources = (*unconfigured).clone();
        let channels =
            &mut Arc::make_mut(&mut sources.sources[0].targets[0]).options.as_mut().unwrap().epg_output.vod_catchup;
        channels.clear();
        channels.insert(key.into(), 7u16.try_into().unwrap());
        app.app_config.sources.store(Arc::new(sources));
        assert_provider_archive(&player, allowed, &start).await;
        for id in denied {
            assert_replay(&player, &id.to_string(), &start, None).await;
        }
    }

    // An older publication has no hint. Never treat missing evidence as "not configured".
    app.app_config.sources.store(unconfigured);
    FailoverGroupStore::write_meta(&target_path, &FailoverGroupMeta::default()).unwrap();
    app.playlists.bump_failover_group_generation(&target.name);
    for id in ids {
        assert_replay(&player, &id.to_string(), &start, None).await;
    }
}
