use crate::{FailoverGroupRecord, PlaylistStorageState};
use shared::{
    model::{M3uPlaylistItem, VirtualId, XtreamPlaylistItem},
    utils::Internable,
};
use std::sync::Arc;
use tuliprox_core::model::{AppConfig, ConfigTarget};

#[derive(Debug, Clone, PartialEq)]
pub enum ResolvedStreamTarget {
    Item,
    Group(Arc<FailoverGroupRecord>),
    Member { group: Arc<FailoverGroupRecord>, index: usize },
}

impl ResolvedStreamTarget {
    #[must_use]
    pub fn group(&self) -> Option<&Arc<FailoverGroupRecord>> {
        match self {
            Self::Group(group) | Self::Member { group, .. } => Some(group),
            Self::Item => None,
        }
    }
}

/// Whether `target` resolves failover groups at all. Targets without them skip every group lookup.
#[must_use]
pub fn failover_groups_enabled(target: &ConfigTarget) -> bool {
    target.options.as_ref().and_then(|options| options.failover_groups.as_ref()).is_some_and(|groups| groups.enabled)
}

pub async fn classify_virtual_id(
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    vid: VirtualId,
) -> ResolvedStreamTarget {
    if !failover_groups_enabled(target) {
        return ResolvedStreamTarget::Item;
    }
    let target_data = playlists.failover_groups.get_or_load(app_config, playlists, target).await;
    if let Some(group) = target_data.groups.get(&vid) {
        return ResolvedStreamTarget::Group(Arc::clone(group));
    }
    if let Some(group_vid) = target_data.aliases.get(&vid) {
        if let Some(group) = target_data.groups.get(group_vid) {
            return ResolvedStreamTarget::Group(Arc::clone(group));
        }
    }
    if let Some((group_vid, index)) = target_data.members.get(&vid) {
        if let Some(group) = target_data.groups.get(group_vid) {
            return ResolvedStreamTarget::Member { group: Arc::clone(group), index: *index };
        }
    }
    ResolvedStreamTarget::Item
}

#[must_use]
pub fn member_to_xtream_item(group: &FailoverGroupRecord, index: usize) -> XtreamPlaylistItem {
    let member = &group.members[index];
    XtreamPlaylistItem {
        virtual_id: member.member_vid,
        provider_id: member.provider_id,
        name: Arc::clone(&member.title),
        logo: "".intern(),
        logo_small: "".intern(),
        group: Arc::clone(&group.key),
        title: Arc::clone(&member.title),
        parent_code: "".intern(),
        rec: "".intern(),
        url: Arc::clone(&member.url),
        epg_channel_id: member.epg_channel_id.as_ref().map(Arc::clone),
        xtream_cluster: member.cluster,
        additional_properties: member.additional_properties.clone(),
        item_type: member.item_type,
        category_id: 0,
        input_name: Arc::clone(&member.input_name),
        channel_no: 0,
        source_ordinal: 0,
        input_stream_id: Arc::clone(&member.input_stream_id),
        upstream_user_agent: member.upstream_user_agent.as_ref().map(Arc::clone),
        input_url: Arc::clone(&member.input_url),
    }
}

#[must_use]
pub fn member_to_m3u_item(group: &FailoverGroupRecord, index: usize) -> M3uPlaylistItem {
    let member = &group.members[index];
    // The stored 0 (unstated window) keeps the previous synthesized header
    // marker here; archive selection reads the stored value, not this header.
    let time_shift = member.archive.as_ref().map_or_else(
        || "".intern(),
        |a| {
            if a.duration_days == 0 {
                "1".intern()
            } else {
                a.duration_days.to_string().intern()
            }
        },
    );
    M3uPlaylistItem {
        virtual_id: member.member_vid,
        provider_id: member.provider_id.to_string().intern(),
        name: Arc::clone(&member.title),
        chno: 0,
        logo: "".intern(),
        logo_small: "".intern(),
        group: Arc::clone(&group.key),
        title: Arc::clone(&member.title),
        parent_code: "".intern(),
        audio_track: "".intern(),
        time_shift,
        rec: "".intern(),
        url: Arc::clone(&member.url),
        epg_channel_id: member.epg_channel_id.as_ref().map(Arc::clone),
        input_name: Arc::clone(&member.input_name),
        item_type: member.item_type,
        t_stream_url: "".intern(),
        t_resource_url: None,
        t_catchup_source: None,
        t_catchup_mode: None,
        source_ordinal: 0,
        additional_properties: member.additional_properties.clone(),
        input_stream_id: Arc::clone(&member.input_stream_id),
        upstream_user_agent: member.upstream_user_agent.as_ref().map(Arc::clone),
        input_url: Arc::clone(&member.input_url),
    }
}

#[derive(Debug, Clone)]
pub enum LoadedTargetPlaylistItem {
    Xtream(XtreamPlaylistItem),
    M3u(M3uPlaylistItem),
}

impl LoadedTargetPlaylistItem {
    #[must_use]
    pub fn item_type(&self) -> shared::model::PlaylistItemType {
        match self {
            Self::Xtream(item) => item.item_type,
            Self::M3u(item) => item.item_type,
        }
    }

    #[must_use]
    pub fn to_playlist_item(&self) -> shared::model::PlaylistItem {
        match self {
            Self::Xtream(item) => shared::model::PlaylistItem::from(item),
            Self::M3u(item) => shared::model::PlaylistItem::from(item),
        }
    }
}

pub async fn load_target_playlist_item(
    virtual_id: u32,
    app_config: &Arc<AppConfig>,
    playlists: &PlaylistStorageState,
    target: &ConfigTarget,
    cluster: Option<shared::model::XtreamCluster>,
) -> Option<LoadedTargetPlaylistItem> {
    if target.has_output(shared::model::TargetType::Xtream) || target.output.is_empty() {
        if let Ok(item) = crate::xtream_get_item_for_stream_id(virtual_id, app_config, playlists, target, cluster).await
        {
            return Some(LoadedTargetPlaylistItem::Xtream(item));
        }
    }
    if target.has_output(shared::model::TargetType::M3u) || target.output.is_empty() {
        if let Ok(item) = crate::m3u_get_item_for_stream_id(virtual_id, app_config.as_ref(), playlists, target).await {
            return Some(LoadedTargetPlaylistItem::M3u(item));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        persist_playlist_views_with_groups, FailoverGroupBatch, FailoverGroupOrigin, FailoverGroupStore,
        PendingFailoverGroup, PlaylistStorageState, TargetPlaylistPersistOptions,
    };
    use arc_swap::ArcSwap;
    use shared::model::{
        ConfigPaths, ConfigTargetDto, FailoverGroupPolicy, M3uTargetOutputDto, PlaylistGroup, PlaylistItem,
        PlaylistItemHeader, PlaylistItemType, TargetOutputDto, UUIDType, XtreamCluster,
    };
    use std::path::PathBuf;
    use tuliprox_core::model::{AppConfig, Config, SourcesConfig};

    struct PersistedGroupEnv {
        app_config: Arc<AppConfig>,
        playlists: Arc<PlaylistStorageState>,
        target: ConfigTarget,
        _dir: tempfile::TempDir,
        group_vid: VirtualId,
        plain_vid: VirtualId,
        member_vids: Vec<VirtualId>,
        favourite_vid: VirtualId,
    }

    impl PersistedGroupEnv {
        async fn republish_without_groups(&mut self) {
            let (mut plain, _) = grouped_fixture_ungrouped();
            persist_playlist_views_with_groups(
                &self.app_config,
                &mut plain,
                None,
                None,
                &self.target,
                Some(&self.playlists),
                TargetPlaylistPersistOptions::default(),
                &mut FailoverGroupBatch::default(),
            )
            .await
            .expect("republished");
        }
    }

    fn test_app_config(storage_dir: &std::path::Path) -> Arc<AppConfig> {
        Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(Config {
                storage_dir: storage_dir.to_string_lossy().into_owned(),
                ..Config::default()
            })),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(arc_swap::ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(arc_swap::ArcSwapOption::default()),
            file_locks: Arc::new(tuliprox_core::utils::FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                home_path: String::new(),
                config_path: String::new(),
                storage_path: String::new(),
                config_file_path: String::new(),
                sources_file_path: String::new(),
                mapping_file_path: None,
                mapping_files_used: None,
                template_file_path: None,
                template_files_used: None,
                failover_file_path: None,
                api_proxy_file_path: String::new(),
                custom_stream_response_path: None,
            })),
            custom_stream_response: Arc::new(arc_swap::ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(tuliprox_core::model::MediaToolCapabilities::new()),
            failover: Arc::default(),
        })
    }

    fn target_path(app_config: &AppConfig, target: &ConfigTarget) -> PathBuf {
        let config = app_config.config.load();
        crate::get_target_storage_path(&config, &target.name).expect("target storage path")
    }

    fn grouped_fixture() -> (Vec<PlaylistGroup>, FailoverGroupBatch) {
        let group_uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000001");
        let group_channel = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: group_uuid,
                id: "bbc-one".intern(),
                input_stream_id: "bbc-one".intern(),
                name: "BBC One".intern(),
                title: "BBC One".intern(),
                group: "Entertainment".intern(),
                url: "http://korath/live/101".intern(),
                input_name: "korath".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                failover_group_uuid: Some(group_uuid),
                ..PlaylistItemHeader::default()
            },
        };
        let normal_channel = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000002"),
                id: "cnn".intern(),
                input_stream_id: "cnn".intern(),
                name: "CNN".intern(),
                title: "CNN".intern(),
                group: "News".intern(),
                url: "http://korath/live/cnn".intern(),
                input_name: "korath".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                ..PlaylistItemHeader::default()
            },
        };
        let member1 = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000011"),
                id: "201".intern(),
                input_stream_id: "201".intern(),
                name: "BBC One HD".intern(),
                title: "BBC One HD".intern(),
                group: "Entertainment".intern(),
                url: "http://xandar/live/201".intern(),
                input_url: "http://xandar/original/201".intern(),
                input_name: "xandar".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                ..PlaylistItemHeader::default()
            },
        };
        let member2 = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000012"),
                id: "101".intern(),
                input_stream_id: "101".intern(),
                name: "BBC One FHD".intern(),
                title: "BBC One FHD".intern(),
                group: "Entertainment".intern(),
                url: "http://korath/live/101".intern(),
                input_url: "http://korath/original/101".intern(),
                upstream_user_agent: Some("Provider-UA".intern()),
                input_name: "korath".intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                ..PlaylistItemHeader::default()
            },
        };
        let playlist = vec![
            PlaylistGroup {
                id: 1,
                title: "Entertainment".intern(),
                channels: vec![group_channel],
                xtream_cluster: XtreamCluster::Live,
            },
            PlaylistGroup {
                id: 2,
                title: "News".intern(),
                channels: vec![normal_channel],
                xtream_cluster: XtreamCluster::Live,
            },
        ];
        let pending = FailoverGroupBatch::with_groups(vec![PendingFailoverGroup {
            group_uuid,
            key: Arc::from("bbc one"),
            origin: FailoverGroupOrigin::Auto,
            policy: FailoverGroupPolicy::Priority,
            members: vec![member1, member2],
            orphaned: vec![],
            epg_split: false,
        }]);
        (playlist, pending)
    }

    fn grouped_fixture_ungrouped() -> (Vec<PlaylistGroup>, FailoverGroupBatch) {
        let (mut playlist, _) = grouped_fixture();
        playlist.remove(0);
        (playlist, FailoverGroupBatch::default())
    }

    fn grouped_fixture_with_favourite_copy() -> (Vec<PlaylistGroup>, FailoverGroupBatch) {
        let (mut playlist, pending) = grouped_fixture();
        let group_item = &playlist[0].channels[0];
        let fav_copy = PlaylistItem {
            header: PlaylistItemHeader {
                uuid: UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000099"),
                failover_group_uuid: Some(group_item.header.uuid),
                group: "My Favourites".intern(),
                ..group_item.header.clone()
            },
        };
        playlist.push(PlaylistGroup {
            id: 99,
            title: "My Favourites".intern(),
            channels: vec![fav_copy],
            xtream_cluster: XtreamCluster::Live,
        });
        (playlist, pending)
    }

    async fn persisted_group_env() -> PersistedGroupEnv {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_config = test_app_config(dir.path());
        let playlists = Arc::new(PlaylistStorageState::new());
        let mut target = ConfigTarget::from(&ConfigTargetDto {
            name: "target-group-env".to_string(),
            output: vec![TargetOutputDto::M3u(M3uTargetOutputDto {
                filename: Some("playlist.m3u".to_string()),
                ..M3uTargetOutputDto::default()
            })],
            ..ConfigTargetDto::default()
        });
        target.options = Some(shared::model::ConfigTargetOptions {
            failover_groups: Some(shared::model::FailoverGroupsTargetConfig { enabled: true, ..Default::default() }),
            ..Default::default()
        });
        let (mut playlist, mut pending) = grouped_fixture();
        persist_playlist_views_with_groups(
            &app_config,
            &mut playlist,
            None,
            None,
            &target,
            Some(&playlists),
            TargetPlaylistPersistOptions::default(),
            &mut pending,
        )
        .await
        .expect("persists");
        let group_vid = playlist[0].channels[0].header.virtual_id;
        let plain_vid = playlist[1].channels[0].header.virtual_id;
        let path = target_path(&app_config, &target);
        let record = FailoverGroupStore::read_group(&path, group_vid).expect("read").expect("group");
        let member_vids = record.members.iter().map(|m| m.member_vid).collect();
        PersistedGroupEnv {
            app_config,
            playlists,
            target,
            _dir: dir,
            group_vid,
            plain_vid,
            member_vids,
            favourite_vid: VirtualId::default(),
        }
    }

    async fn persisted_group_env_with_favourite() -> PersistedGroupEnv {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_config = test_app_config(dir.path());
        let playlists = Arc::new(PlaylistStorageState::new());
        let mut target = ConfigTarget::from(&ConfigTargetDto {
            name: "target-fav-env".to_string(),
            output: vec![TargetOutputDto::M3u(M3uTargetOutputDto {
                filename: Some("playlist.m3u".to_string()),
                ..M3uTargetOutputDto::default()
            })],
            ..ConfigTargetDto::default()
        });
        target.options = Some(shared::model::ConfigTargetOptions {
            failover_groups: Some(shared::model::FailoverGroupsTargetConfig { enabled: true, ..Default::default() }),
            ..Default::default()
        });
        let (mut playlist, mut pending) = grouped_fixture_with_favourite_copy();
        persist_playlist_views_with_groups(
            &app_config,
            &mut playlist,
            None,
            None,
            &target,
            Some(&playlists),
            TargetPlaylistPersistOptions::default(),
            &mut pending,
        )
        .await
        .expect("persists");
        let group_vid = playlist[0].channels[0].header.virtual_id;
        let plain_vid = playlist[1].channels[0].header.virtual_id;
        let favourite_vid =
            playlist.iter().find(|g| g.title.as_ref() == "My Favourites").unwrap().channels[0].header.virtual_id;
        let path = target_path(&app_config, &target);
        let record = FailoverGroupStore::read_group(&path, group_vid).expect("read").expect("group");
        let member_vids = record.members.iter().map(|m| m.member_vid).collect();
        PersistedGroupEnv { app_config, playlists, target, _dir: dir, group_vid, plain_vid, member_vids, favourite_vid }
    }

    #[tokio::test]
    async fn classify_distinguishes_item_group_and_member() {
        let env = persisted_group_env().await;
        assert!(matches!(
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.plain_vid).await,
            ResolvedStreamTarget::Item
        ));
        assert!(matches!(
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await,
            ResolvedStreamTarget::Group(_)
        ));
        match classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.member_vids[1]).await {
            ResolvedStreamTarget::Member { group, index } => {
                assert_eq!(group.group_vid, env.group_vid);
                assert_eq!(index, 1);
            }
            other => panic!("expected member, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn favourite_alias_vid_resolves_to_group() {
        let env = persisted_group_env_with_favourite().await;
        match classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.favourite_vid).await {
            ResolvedStreamTarget::Group(group) => assert_eq!(group.group_vid, env.group_vid),
            other => panic!("expected group, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn member_item_carries_member_input_and_url() {
        let env = persisted_group_env().await;
        let ResolvedStreamTarget::Group(group) =
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await
        else {
            panic!()
        };
        let item = member_to_xtream_item(&group, 1);
        assert_eq!(item.virtual_id, env.member_vids[1]);
        assert_eq!(item.input_name.as_ref(), "korath");
        assert!(item.url.contains("korath"));
        assert_eq!(item.input_url.as_ref(), "http://korath/original/101");
    }

    #[tokio::test]
    async fn member_input_url_survives_persist_and_both_conversions() {
        let env = persisted_group_env().await;
        let path = target_path(&env.app_config, &env.target);
        let record = FailoverGroupStore::read_group(&path, env.group_vid).expect("read").expect("group");
        assert_eq!(record.members[1].input_url.as_ref(), "http://korath/original/101");
        assert_eq!(record.members[1].upstream_user_agent.as_deref(), Some("Provider-UA"));

        let ResolvedStreamTarget::Group(group) =
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await
        else {
            panic!()
        };
        let xtream = member_to_xtream_item(&group, 1);
        let m3u = member_to_m3u_item(&group, 1);
        assert_eq!(xtream.input_url.as_ref(), "http://korath/original/101");
        assert_eq!(m3u.input_url.as_ref(), "http://korath/original/101");
        assert_eq!(xtream.upstream_user_agent.as_deref(), Some("Provider-UA"));
        assert_eq!(m3u.upstream_user_agent.as_deref(), Some("Provider-UA"));
    }

    #[tokio::test]
    async fn cache_reloads_after_republish() {
        let mut env = persisted_group_env().await;
        let _ = classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await;
        env.republish_without_groups().await;
        assert!(matches!(
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await,
            ResolvedStreamTarget::Item
        ));
    }

    #[tokio::test]
    async fn resolved_stream_target_group_accessor() {
        let env = persisted_group_env().await;
        let group_resolved = classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.group_vid).await;
        assert!(group_resolved.group().is_some());
        assert_eq!(group_resolved.group().unwrap().group_vid, env.group_vid);

        let member_resolved =
            classify_virtual_id(&env.app_config, &env.playlists, &env.target, env.member_vids[0]).await;
        assert!(member_resolved.group().is_some());
        assert_eq!(member_resolved.group().unwrap().group_vid, env.group_vid);

        assert_eq!(ResolvedStreamTarget::Item.group(), None);
    }

    fn shared_groups_fixture() -> (Vec<PlaylistGroup>, FailoverGroupBatch) {
        let uuid_group_a =
            shared::utils::create_alias_uuid(&UUIDType::default(), "manual|target-shared-groups|group-a");
        let uuid_group_b =
            shared::utils::create_alias_uuid(&UUIDType::default(), "manual|target-shared-groups|group-b");
        let uuid_a = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000101");
        let uuid_b = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000102");

        let make_member = |uuid: UUIDType, input: &str, stream_id: &str, title: &str| PlaylistItem {
            header: PlaylistItemHeader {
                uuid,
                id: stream_id.intern(),
                input_stream_id: stream_id.intern(),
                name: title.intern(),
                title: title.intern(),
                group: "News".intern(),
                url: format!("http://{input}/live/{stream_id}").intern(),
                input_name: input.intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                ..PlaylistItemHeader::default()
            },
        };
        let make_group_channel = |uuid: UUIDType, key: &str, title: &str, input: &str, stream_id: &str| PlaylistItem {
            header: PlaylistItemHeader {
                uuid,
                id: key.intern(),
                input_stream_id: key.intern(),
                name: title.intern(),
                title: title.intern(),
                group: "News".intern(),
                url: format!("http://{input}/live/{stream_id}").intern(),
                input_name: input.intern(),
                item_type: PlaylistItemType::Live,
                xtream_cluster: XtreamCluster::Live,
                failover_group_uuid: Some(uuid),
                ..PlaylistItemHeader::default()
            },
        };

        let playlist = vec![PlaylistGroup {
            id: 1,
            title: "News".intern(),
            channels: vec![
                make_group_channel(uuid_group_a, "group-a", "Group A", "p1", "a"),
                make_group_channel(uuid_group_b, "group-b", "Group B", "p2", "b"),
            ],
            xtream_cluster: XtreamCluster::Live,
        }];
        let pending = FailoverGroupBatch::with_groups(vec![
            PendingFailoverGroup {
                group_uuid: uuid_group_a,
                key: Arc::from("group-a"),
                origin: FailoverGroupOrigin::Manual,
                policy: FailoverGroupPolicy::Priority,
                members: vec![make_member(uuid_a, "p1", "a", "Channel A"), make_member(uuid_b, "p2", "b", "Channel B")],
                orphaned: vec![],
                epg_split: false,
            },
            PendingFailoverGroup {
                group_uuid: uuid_group_b,
                key: Arc::from("group-b"),
                origin: FailoverGroupOrigin::Manual,
                policy: FailoverGroupPolicy::Priority,
                members: vec![
                    make_member(
                        shared::utils::create_alias_uuid(&uuid_b, "failover-group|group-b"),
                        "p2",
                        "b",
                        "Channel B",
                    ),
                    make_member(
                        shared::utils::create_alias_uuid(&uuid_a, "failover-group|group-b"),
                        "p1",
                        "a",
                        "Channel A",
                    ),
                ],
                orphaned: vec![],
                epg_split: false,
            },
        ]);
        (playlist, pending)
    }

    #[tokio::test]
    async fn shared_manual_groups_persist_distinct_member_vids_and_classify_independently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let app_config = test_app_config(dir.path());
        let playlists = Arc::new(PlaylistStorageState::new());
        let mut target = ConfigTarget::from(&ConfigTargetDto {
            name: "target-shared-groups".to_string(),
            output: vec![TargetOutputDto::M3u(M3uTargetOutputDto {
                filename: Some("playlist.m3u".to_string()),
                ..M3uTargetOutputDto::default()
            })],
            ..ConfigTargetDto::default()
        });
        target.options = Some(shared::model::ConfigTargetOptions {
            failover_groups: Some(shared::model::FailoverGroupsTargetConfig { enabled: true, ..Default::default() }),
            ..Default::default()
        });

        let (mut playlist, mut pending) = shared_groups_fixture();
        persist_playlist_views_with_groups(
            &app_config,
            &mut playlist,
            None,
            None,
            &target,
            Some(&playlists),
            TargetPlaylistPersistOptions::default(),
            &mut pending,
        )
        .await
        .expect("persists");

        let vid_group_a = playlist[0].channels[0].header.virtual_id;
        let vid_group_b = playlist[0].channels[1].header.virtual_id;
        assert_ne!(vid_group_a, vid_group_b);

        let path = target_path(&app_config, &target);
        assert_eq!(FailoverGroupStore::read_all_groups(&path).expect("read groups").len(), 2);

        let rec_a = FailoverGroupStore::read_group(&path, vid_group_a).expect("read a").expect("group a");
        let rec_b = FailoverGroupStore::read_group(&path, vid_group_b).expect("read b").expect("group b");
        assert_eq!((rec_a.key.as_ref(), rec_b.key.as_ref()), ("group-a", "group-b"));

        let all_member_vids: std::collections::HashSet<VirtualId> =
            rec_a.members.iter().chain(&rec_b.members).map(|m| m.member_vid).collect();
        assert_eq!(all_member_vids.len(), 4, "all four member virtual ids across the two groups must be distinct");

        for expected_vid in [vid_group_a, vid_group_b] {
            match classify_virtual_id(&app_config, &playlists, &target, expected_vid).await {
                ResolvedStreamTarget::Group(group) => assert_eq!(group.group_vid, expected_vid),
                other => panic!("expected group {expected_vid}, got {other:?}"),
            }
        }
        for (expected_group_vid, members) in [(vid_group_a, &rec_a.members), (vid_group_b, &rec_b.members)] {
            for (expected_idx, member) in members.iter().enumerate() {
                match classify_virtual_id(&app_config, &playlists, &target, member.member_vid).await {
                    ResolvedStreamTarget::Member { group, index } => {
                        assert_eq!(group.group_vid, expected_group_vid);
                        assert_eq!(index, expected_idx);
                    }
                    other => panic!("expected member for vid {}, got {other:?}", member.member_vid),
                }
            }
        }
    }
}
