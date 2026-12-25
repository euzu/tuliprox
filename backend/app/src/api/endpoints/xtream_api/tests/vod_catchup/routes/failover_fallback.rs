use super::{replay_routes, Fixture};
use crate::{
    api::api_utils::failover_group_hot_apply::try_hot_apply,
    model::{Config, ConfigSource, ConfigTarget, SourcesConfig, TargetOverridesEntry},
    repository::{
        get_target_storage_path, persist_playlist_views_with_groups, xtream_get_file_path, xtream_get_storage_path,
        FailoverGroupBatch, FailoverGroupStore, GroupMember, MemberArchive, PendingFailoverGroup,
        TargetPlaylistPersistOptions,
    },
};
use axum::http::{header, StatusCode};
use shared::model::{
    ChannelMemberRefDto, FailoverGroupOrigin, FailoverGroupPolicy, FailoverGroupsTargetConfig, ManualFailoverGroupDto,
    PlaylistGroup, PlaylistItem, PlaylistItemType, TargetFailoverOverridesDto, UUIDType, VirtualId, XtreamCluster,
};
use std::sync::Arc;

const GROUP_EPG: &str = "published.news";
const BACKUP_EPG: &str = "backup.news";
const UNRELATED_EPG: &str = "unrelated.news";

fn archive_member(stream: &str, epg_id: &str) -> PlaylistItem {
    let mut item = super::super::super::m3u_timeshift_item();
    item.provider_id = stream.parse().unwrap();
    item.input_stream_id = stream.into();
    item.url = format!("channel/{stream}/index.m3u8").into();
    item.epg_channel_id = Some(epg_id.into());
    PlaylistItem::from(&item)
}

async fn assert_provider_archive(fix: &Fixture, ids: &[VirtualId], start: &str) {
    for id in ids {
        for uri in replay_routes(&id.to_string(), start) {
            let res = fix.response(&uri).await;
            assert_eq!(res.status(), StatusCode::FOUND, "{uri}");
            assert_eq!(
                res.headers()[header::LOCATION],
                format!("http://provider.example/channel/video-{start}-1800.m3u8")
            );
        }
    }
}

async fn publish_archive_group(
    app: &crate::api::model::AppState,
    target: &ConfigTarget,
    input_name: &str,
) -> ([VirtualId; 2], TargetFailoverOverridesDto) {
    let members = vec![archive_member("100", "primary.news"), archive_member("200", BACKUP_EPG)];
    let group_uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000001");
    let mut live = members[0].clone();
    live.header.uuid = group_uuid;
    live.header.failover_group_uuid = Some(group_uuid);
    live.header.epg_channel_id = Some(GROUP_EPG.into());
    let mut playlist = vec![PlaylistGroup {
        id: 1,
        title: live.header.group.clone(),
        xtream_cluster: XtreamCluster::Live,
        channels: vec![live],
    }];
    crate::processing::processor::process_favourites(&mut playlist, target.favourites.as_deref());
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
            .map(|stream| ChannelMemberRefDto { input: input_name.to_owned(), stream_id: stream.into() }.into())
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
    ([playlist[0].channels[0].header.virtual_id, playlist[1].channels[0].header.virtual_id], section)
}

#[tokio::test]
async fn vod_catchup_failover_fails_closed_when_live_row_is_unreadable() {
    let dir = tempfile::tempdir().unwrap();
    let app = super::super::create_test_app_state(Config {
        storage_dir: dir.path().to_str().unwrap().into(),
        ..Config::default()
    });
    let mut target = super::super::super::short_epg_target();
    target.use_memory_cache = false;
    target.favourites = Some(vec![crate::model::ConfigFavourites {
        cluster: XtreamCluster::Live,
        group: "Favourites".into(),
        filter: shared::foundation::get_filter(r#"Group ~ ".*""#, None).unwrap(),
        match_as_ascii: false,
    }]);
    let options = target.options.get_or_insert_with(Default::default);
    options.epg_output.vod_catchup.insert(UNRELATED_EPG.into(), 7u16.try_into().unwrap());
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
    let primary_member_vid = record.members[0].member_vid;
    let backup_member_vid = record.members[1].member_vid;
    let all_ids = [group_vid, primary_member_vid, backup_member_vid, alias_vid];
    let start = (chrono::Utc::now().timestamp() - 3_600).to_string();
    let mut fix = Fixture::from_parts(dir, app, target, group_vid.to_string());

    assert_provider_archive(&fix, &all_ids, &start).await;
    std::fs::remove_file(xtream_get_file_path(&storage, XtreamCluster::Live)).unwrap();

    fix.set_vod_catchup(&[UNRELATED_EPG]);
    assert_provider_archive(&fix, &all_ids, &start).await;

    fix.set_router(None, None, Some(r#"Group ~ ".*""#));
    assert_provider_archive(&fix, &[group_vid, alias_vid], &start).await;
    for member_vid in [primary_member_vid, backup_member_vid] {
        for uri in replay_routes(&member_vid.to_string(), &start) {
            let res = fix.response(&uri).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{uri}");
        }
    }
    fix.set_router(None, None, None);

    fix.set_vod_catchup(&[BACKUP_EPG]);
    assert_provider_archive(&fix, &[primary_member_vid], &start).await;
    for id in [group_vid, backup_member_vid, alias_vid] {
        fix.assert_replay(&id.to_string(), &start, None).await;
    }

    section.groups[0].members.reverse();
    let next = TargetOverridesEntry {
        overrides: section,
        file: fix.dir.path().join("failover.yml"),
        etag: "reordered".into(),
        findings: vec![],
    };
    let mut snapshot = (*fix.app.app_config.failover.load_full()).clone();
    snapshot.sections.insert(fix.target.name.as_str().into(), Arc::new(next.clone()));
    fix.app.app_config.failover.store(Arc::new(snapshot));
    assert!(try_hot_apply(&fix.app, &fix.target.name, &next).await);
    let reordered = FailoverGroupStore::read_group(&target_path, group_vid).unwrap().unwrap();
    assert_eq!(reordered.members[0].epg_channel_id.as_deref(), Some(BACKUP_EPG));
    assert_provider_archive(&fix, &[primary_member_vid], &start).await;
    for id in [group_vid, reordered.members[0].member_vid, alias_vid] {
        fix.assert_replay(&id.to_string(), &start, None).await;
    }

    fix.set_vod_catchup(&[]);
    assert_provider_archive(&fix, &all_ids, &start).await;
}

#[tokio::test]
async fn timeshift_failover_skips_video_candidate_with_missing_owner_and_returns_404_on_last() {
    use crate::repository::FailoverGroupRecord;

    let mut movie_url = Arc::<str>::from("");
    let mut movie_input = Arc::<str>::from("");
    let fix = Fixture::with_config(&[], |target, [_, movie, _], _, _| {
        let options = target.options.as_mut().unwrap();
        options.epg_output.vod_catchup.clear();
        options.failover_groups = Some(FailoverGroupsTargetConfig { enabled: true, ..Default::default() });
        movie_url = Arc::clone(&movie.url);
        movie_input = Arc::clone(&movie.input_name);
    })
    .await;
    let group_vid = VirtualId::new(fix.vid.parse().unwrap());
    let make_member = |member_vid: u32, input_name: Arc<str>| GroupMember {
        member_vid: VirtualId::new(member_vid),
        input_name,
        provider_id: member_vid,
        input_stream_id: member_vid.to_string().into(),
        url: Arc::clone(&movie_url),
        item_type: PlaylistItemType::LocalVideo,
        cluster: XtreamCluster::Video,
        title: "Feature".into(),
        archive: Some(MemberArchive { duration_days: 7 }),
        epg_channel_id: None,
        additional_properties: None,
        input_url: Arc::from(""),
        upstream_user_agent: None,
        group: None,
    };
    let group = FailoverGroupRecord {
        group_vid,
        key: "movies-failover".into(),
        origin: FailoverGroupOrigin::Manual,
        policy: FailoverGroupPolicy::Priority,
        orphaned: vec![],
        members: vec![make_member(9001, "missing-owner".into()), make_member(9002, Arc::clone(&movie_input))],
    };
    let target_path = get_target_storage_path(&fix.app.app_config.config.load(), &fix.target.name).unwrap();
    FailoverGroupStore::write(&target_path, &[group], &[], None).unwrap();
    fix.app.playlists.bump_failover_group_generation(&fix.target.name);

    let start = (chrono::Utc::now().timestamp() - 3_600).to_string();
    fix.assert_replay(&fix.vid, &start, Some("feature")).await;

    fix.mutate_sources(|sources| {
        for input in &mut sources.inputs {
            if input.name == movie_input {
                Arc::make_mut(input).enabled = false;
            }
        }
    });
    fix.assert_replay(&fix.vid, &start, None).await;
}
