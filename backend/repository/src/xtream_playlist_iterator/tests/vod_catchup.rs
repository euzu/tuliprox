use crate::{
    get_target_id_mapping_file, get_target_storage_path,
    test_config::{app_config_from, empty_paths, target_with_output, xtream_playlist_item},
    xtream_get_epg_file_path_for_target, xtream_get_file_path, xtream_get_storage_path, BPlusTree, PlaylistStorage,
    PlaylistStorageState, PlaylistXtreamStorage, XtreamGuideMovies, XtreamPlaylistJsonIterator,
};
use futures::StreamExt;
use shared::{
    foundation::get_filter,
    model::{
        ClusterFlags, EpgChannel, EpgEpisodeNum, EpgProgramme, LiveStreamProperties, PlaylistItemType,
        StreamProperties, VideoStreamProperties, VirtualId, VodMovieIds, XtreamCluster,
    },
    utils::Internable,
};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::time::timeout;
use tuliprox_core::model::{
    AppConfig, Config, ConfigInput, ConfigSource, ConfigTarget, ProxyUserCredentials, SourcesConfig, TargetOutput,
    XtreamTargetOutput,
};

const NEWS_CATEGORY: u32 = 11;
const CINEMA_CATEGORY: u32 = 22;
const MOVIE_VID: u32 = 200;

fn test_user(configure: impl FnOnce(&mut ProxyUserCredentials)) -> ProxyUserCredentials {
    let mut user = ProxyUserCredentials::default();
    user.output_clusters = ClusterFlags::all();
    user.t_is_api_user = true;
    configure(&mut user);
    user
}

#[derive(serde::Deserialize)]
struct LiveRow {
    stream_id: u32,
    tv_archive: i32,
    tv_archive_duration: i32,
}

struct ListingFixture {
    _dir: TempDir,
    app: Arc<AppConfig>,
    target: ConfigTarget,
    playlists: PlaylistStorageState,
    epg_path: PathBuf,
    video_path: PathBuf,
    mapping_path: PathBuf,
}

impl ListingFixture {
    async fn publish() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let users = dir.path().join("users");
        let app = Arc::new(app_config_from(
            Config {
                storage_dir: dir.path().join("storage").to_str().unwrap().into(),
                user_config_dir: Some(users.to_str().unwrap().into()),
                ..Default::default()
            },
            empty_paths(),
            None,
        ));
        let mut target = target_with_output("replay-listing", TargetOutput::Xtream(XtreamTargetOutput::default()));
        let epg = &mut target.options.get_or_insert_with(Default::default).epg_output;
        epg.adopt_guide_id_case = false;
        for (key, days) in [("Cinema.Guide", 7u16), ("other.guide", 5), ("unavailable.guide", 9)] {
            epg.vod_catchup.insert(key.into(), days.try_into().unwrap());
        }
        let input = Arc::new(ConfigInput { name: "input".intern(), enabled: true, ..Default::default() });
        app.sources.store(Arc::new(SourcesConfig {
            sources: vec![ConfigSource { inputs: vec![input.name.clone()], targets: vec![Arc::new(target.clone())] }],
            inputs: vec![input],
            ..Default::default()
        }));
        let storage = xtream_get_storage_path(&app.config.load(), &target.name).unwrap();
        let target_path = get_target_storage_path(&app.config.load(), &target.name).unwrap();
        let video_path = xtream_get_file_path(&storage, XtreamCluster::Video);
        let epg_path = xtream_get_epg_file_path_for_target(&storage);
        std::fs::create_dir_all(&storage).unwrap();
        let mut live = BPlusTree::new();
        for (vid, ordinal, cid, group, id) in [
            (1, 200, NEWS_CATEGORY, "News", "news.guide"),
            (2, 100, CINEMA_CATEGORY, "Cinema", "cinema.guide"),
            (3, 300, 33, "Other", "other.guide"),
            (4, 400, 44, "Unavailable", "unavailable.guide"),
        ] {
            let mut item = xtream_playlist_item(vid);
            item.source_ordinal = ordinal;
            item.category_id = cid;
            item.group = group.intern();
            item.epg_channel_id = Some(id.intern());
            item.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                tv_archive: Some(1),
                tv_archive_duration: Some(3),
                ..Default::default()
            })));
            live.insert(vid, item);
        }
        live.store_with_index(&xtream_get_file_path(&storage, XtreamCluster::Live), |item| item.source_ordinal)
            .unwrap();
        let playlists = PlaylistStorageState::default();
        // Cache Live but not Video: edition resolution must use the Video database in both modes.
        playlists
            .cache_playlist(
                &target.name,
                PlaylistStorage::XtreamPlaylist(Box::new(PlaylistXtreamStorage::from_trees(
                    live,
                    BPlusTree::new(),
                    BPlusTree::new(),
                ))),
            )
            .await;
        let mut video = BPlusTree::new();
        let mut movie = xtream_playlist_item(MOVIE_VID);
        movie.xtream_cluster = XtreamCluster::Video;
        movie.item_type = PlaylistItemType::Video;
        movie.additional_properties =
            Some(StreamProperties::Video(Box::new(VideoStreamProperties { tmdb: Some(42), ..Default::default() })));
        video.insert(MOVIE_VID, movie);
        video.store(&video_path).unwrap();
        let now = chrono::Utc::now().timestamp();
        let mut guide = BPlusTree::new();
        for (key, vid) in [("Cinema.Guide", MOVIE_VID), ("other.guide", MOVIE_VID), ("unavailable.guide", 999)] {
            let key = key.intern();
            let mut channel = EpgChannel::new(key.clone());
            let mut programme = EpgProgramme::new(now - 7_200, now - 3_600, key.clone());
            programme
                .episode_nums
                .push(EpgEpisodeNum { system: Some("themoviedb.org".intern()), value: "movie/42".intern() });
            programme.vod_movie_ids = Some(VodMovieIds::One(VirtualId::new(vid)));
            channel.programmes.push(programme);
            guide.insert(key, channel);
        }
        guide.store(&epg_path).unwrap();
        let user_dir = users.join("news-bouquet");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(user_dir.join("xtream_live_bouquet.json"), br#"[{"id":11,"name":"News"}]"#).unwrap();
        Self {
            _dir: dir,
            app,
            target,
            playlists,
            epg_path,
            video_path,
            mapping_path: get_target_id_mapping_file(&target_path),
        }
    }

    async fn collect_rows(mut items: XtreamPlaylistJsonIterator) -> Vec<(u32, i32, i32, bool)> {
        let mut rows = Vec::new();
        while let Some(entry) = items.next().await {
            let (json, has_next) = entry.unwrap();
            let row: LiveRow = serde_json::from_str(&json).unwrap();
            rows.push((row.stream_id, row.tv_archive, row.tv_archive_duration, has_next));
        }
        rows
    }

    async fn list(
        &self,
        memory: bool,
        category: Option<u32>,
        user: &ProxyUserCredentials,
    ) -> Vec<(u32, i32, i32, bool)> {
        let target = ConfigTarget { use_memory_cache: memory, ..self.target.clone() };
        let items = timeout(
            Duration::from_secs(2),
            XtreamPlaylistJsonIterator::new(XtreamCluster::Live, &self.app, &self.playlists, &target, category, user),
        )
        .await
        .unwrap_or_else(|_| panic!("listing {category:?} (memory={memory}) timed out"))
        .unwrap();
        Self::collect_rows(items).await
    }
}

#[tokio::test]
async fn vod_catchup_live_listing_scoping_and_flags() {
    let fixture = ListingFixture::publish().await;
    let unrestricted = test_user(|_| {});
    let content = test_user(|u| u.t_filter = Some(Arc::new(get_filter(r#"Group = "News""#, None).unwrap())));
    let bouquet = test_user(|u| u.username = "news-bouquet".into());
    let live_only = test_user(|u| u.output_clusters = ClusterFlags::Live);
    let news = &[(1, 1, 3, false)][..];
    let all = &[(2, 1, 7, true), (1, 1, 3, true), (3, 1, 5, true), (4, 0, 0, false)][..];

    for path in [&fixture.video_path, &fixture.epg_path] {
        let _guard = fixture.app.file_locks.write_lock(path).await;
        for (category, user, expected) in [
            (Some(NEWS_CATEGORY), &unrestricted, news),
            (None, &content, news),
            (None, &bouquet, news),
            (Some(CINEMA_CATEGORY), &bouquet, &[]),
        ] {
            for memory in [false, true] {
                assert_eq!(fixture.list(memory, category, user).await, expected, "cat={category:?}, memory={memory}");
            }
        }
    }
    for (locks, category, user, expected) in [
        (
            vec![&fixture.epg_path, &fixture.video_path],
            None,
            &live_only,
            &[(2, 0, 0, true), (1, 1, 3, true), (3, 0, 0, true), (4, 0, 0, false)][..],
        ),
        (vec![&fixture.mapping_path], Some(CINEMA_CATEGORY), &unrestricted, &[(2, 1, 7, false)]),
        (vec![&fixture.mapping_path], None, &unrestricted, all),
        (vec![&fixture.mapping_path], Some(0), &unrestricted, all),
    ] {
        let mut guards = Vec::with_capacity(locks.len());
        for path in locks {
            guards.push(fixture.app.file_locks.write_lock(path).await);
        }
        for memory in [false, true] {
            assert_eq!(fixture.list(memory, category, user).await, expected, "cat={category:?}, memory={memory}");
        }
    }
}

#[tokio::test]
async fn vod_catchup_live_listing_keeps_rows_without_a_storage_path() {
    let fixture = ListingFixture::publish().await;
    let mut config = (*fixture.app.config.load_full()).clone();
    config.storage_dir = String::new();
    fixture.app.config.store(Arc::new(config));
    let user = test_user(|_| {});
    assert_eq!(
        fixture.list(true, None, &user).await,
        [(2, 0, 0, true), (1, 1, 3, true), (3, 0, 0, true), (4, 0, 0, false)]
    );
}

#[tokio::test]
async fn vod_catchup_xmltv_without_visible_keys_does_not_read_epg_or_video_for_replay() {
    let fixture = ListingFixture::publish().await;
    let cinema = EpgChannel::new("Cinema.Guide".intern());
    let news = EpgChannel::new("news.guide".intern());
    let user = test_user(|u| u.username = "news-bouquet".into());

    let publication = crate::epg_repository::with_epg_storage_reader(&fixture.app.file_locks, &fixture.epg_path, |r| {
        Ok(r.snapshot_identity())
    })
    .await
    .unwrap();
    let _epg = fixture.app.file_locks.write_lock(&fixture.epg_path).await;
    let _video = fixture.app.file_locks.write_lock(&fixture.video_path).await;
    for use_memory_cache in [false, true] {
        let target = ConfigTarget { use_memory_cache, ..fixture.target.clone() };
        let guide = timeout(
            Duration::from_secs(2),
            XtreamGuideMovies::prepare_xmltv(
                &fixture.app,
                &fixture.playlists,
                &target,
                &user,
                &fixture.epg_path,
                chrono::Utc::now().timestamp(),
                publication,
            ),
        )
        .await
        .expect("an unconfigured bouquet must not wait for EPG or Video while resolving replay")
        .unwrap()
        .unwrap();
        assert!(guide.archive(&news).is_none());
        assert!(guide.archive(&cinema).expect("Cinema keeps its VOD policy").effective_days().is_none());
    }
}

#[tokio::test]
async fn live_listing_archive_days_respect_the_per_channel_catchup_limit() {
    use shared::model::{PlaylistItemTypeSet, XtreamMappingFlags, XtreamMappingOptions};

    let options = XtreamMappingOptions {
        flags: XtreamMappingFlags::RewriteResourceUrl.into(),
        force_redirect: None,
        reverse_item_types: PlaylistItemTypeSet::empty(),
        resource_proxy_item_types: PlaylistItemTypeSet::empty(),
        username: "user".to_string(),
        password: "pass".to_string(),
        base_url: "http://proxy.example".to_string(),
        web_ui_request: false,
        encrypt_secret: [0u8; 16],
        resource_host_policies: Arc::default(),
        sampled_container_extensions: Arc::default(),
        default_container_extensions: Arc::default(),
        replace_rating: false,
        signed_inputs: Arc::default(),
    };

    let mut limited = xtream_playlist_item(2);
    let mut live = LiveStreamProperties { tv_archive: Some(1), tv_archive_duration: Some(7), ..Default::default() };
    assert!(live.set_catchup_days(1));
    limited.additional_properties = Some(StreamProperties::Live(Box::new(live)));
    let json = super::super::xtream_item_json_with_archive(&limited, &options, Some(7)).await.unwrap();
    let row: LiveRow = serde_json::from_str(&json).unwrap();
    assert_eq!((row.tv_archive, row.tv_archive_duration), (1, 1));

    // Without a per-channel limit the configured replay window stands.
    let mut unlimited = xtream_playlist_item(3);
    unlimited.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
        tv_archive: Some(1),
        tv_archive_duration: Some(3),
        ..Default::default()
    })));
    let json = super::super::xtream_item_json_with_archive(&unlimited, &options, Some(7)).await.unwrap();
    let row: LiveRow = serde_json::from_str(&json).unwrap();
    assert_eq!((row.tv_archive, row.tv_archive_duration), (1, 7));
}

#[tokio::test]
async fn vod_catchup_disk_live_listing_streams_from_disk_reader() {
    let fixture = ListingFixture::publish().await;
    let user = test_user(|_| {});
    let storage = xtream_get_storage_path(&fixture.app.config.load(), &fixture.target.name).unwrap();
    let live_path = xtream_get_file_path(&storage, XtreamCluster::Live);
    let disk_target = ConfigTarget { use_memory_cache: false, ..fixture.target.clone() };

    let items = XtreamPlaylistJsonIterator::new(
        XtreamCluster::Live,
        &fixture.app,
        &fixture.playlists,
        &disk_target,
        None,
        &user,
    )
    .await
    .unwrap();

    assert_eq!(
        fixture.app.file_locks.try_write_lock(&live_path).await.map(|_| ()).map_err(|err| err.kind()),
        Err(std::io::ErrorKind::Other)
    );

    assert_eq!(
        ListingFixture::collect_rows(items).await,
        [(2, 1, 7, true), (1, 1, 3, true), (3, 1, 5, true), (4, 0, 0, false)]
    );
    assert!(fixture.app.file_locks.try_write_lock(&live_path).await.is_ok());
}
