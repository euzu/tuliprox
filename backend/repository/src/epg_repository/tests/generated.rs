use super::*;
use shared::model::EpgOutputOptions;
use tuliprox_core::model::{GeneratedChannel, GeneratedGuide, GuidePlan, GuideWindow, IcsDummyConfig};

const DAY: i64 = 1_893_456_000;
const HOUR: i64 = 3_600;

fn plan(id: &str, plan: GuidePlan) -> GeneratedChannel {
    GeneratedChannel {
        id: id.intern(),
        title: Some("Plan title".intern()),
        icon: Some("logo.png".intern()),
        plan,
        window: Arc::new(GuideWindow {
            timezone: "UTC".parse().expect("timezone"),
            days_past: 0,
            days_future: 0,
            now: DAY + 12 * HOUR,
        }),
    }
}

fn blocks(id: &str) -> GeneratedChannel {
    plan(id, GuidePlan::Blocks { title: "Movies".intern(), desc: None, block_hours: 12 })
}

fn gaps(id: &str) -> GeneratedChannel {
    let config = IcsDummyConfig {
        enabled: true,
        title: "No entry".to_string(),
        description: String::new(),
        days_past: 0,
        days_future: 0,
        block_hours: 12,
        min_gap_minutes: 0,
    };
    plan(id, GuidePlan::Gaps(Arc::new(config)))
}

fn event(id: &str) -> GeneratedChannel {
    plan(
        id,
        GuidePlan::Event {
            start: DAY + 15 * HOUR,
            stop: DAY + 16 * HOUR,
            title: "Match".intern(),
            desc: None,
            upcoming: Some("Soon".intern()),
            ended: Some("Over".intern()),
            block_hours: 12,
        },
    )
}

fn real(id: &str, programmes: &[(i64, i64, &str)]) -> Arc<EpgChannel> {
    let mut channel = EpgChannel::new(id.intern());
    channel.programmes = programmes
        .iter()
        .map(|&(start, stop, title)| {
            EpgProgramme::new_all(DAY + start * HOUR, DAY + stop * HOUR, id.intern(), Some(title.intern()), None, None)
        })
        .collect();
    Arc::new(channel)
}

fn guide(children: Vec<Arc<EpgChannel>>, plans: impl IntoIterator<Item = GeneratedChannel>) -> Epg {
    let mut generated = GeneratedGuide::default();
    for channel in plans {
        assert!(generated.insert(channel));
    }
    Epg { children, generated: Arc::new(generated), ..Default::default() }
}

fn stored(path: &Path) -> Vec<EpgChannel> {
    let mut query = EpgReader::try_new(path).expect("EPG DB should open");
    query.iter().map(|entry| entry.map(|(_, channel)| channel)).collect::<std::io::Result<_>>().expect("readable")
}

fn stored_keys(path: &Path) -> Vec<String> { stored(path).iter().map(|channel| channel.id.to_string()).collect() }

/// Start and stop in hours since the first day, with the title.
fn rows(channel: &EpgChannel) -> Vec<(i64, i64, &str)> {
    channel
        .programmes
        .iter()
        .map(|programme| {
            assert_eq!((programme.start - DAY) % HOUR, 0);
            assert_eq!((programme.stop - DAY) % HOUR, 0);
            let title = programme.title.as_deref().unwrap_or_default();
            ((programme.start - DAY) / HOUR, (programme.stop - DAY) / HOUR, title)
        })
        .collect()
}

fn write(epg: &Epg, rename: &[(&str, &str)]) -> (TempDir, std::path::PathBuf) {
    let tmp = TempDir::new().expect("temp dir created");
    let path = tmp.path().join("epg.db");
    let rename: HashMap<Arc<str>, Arc<str>> = rename.iter().map(|(id, name)| (id.intern(), name.intern())).collect();
    epg_write_file("target", epg, &path, &rename, None, &EpgOutputOptions::default()).expect("write EPG");
    (tmp, path)
}

#[test]
fn a_generated_only_channel_is_written_with_the_playlist_name() {
    let epg = guide(Vec::new(), [blocks("tp-gen.1"), blocks("tp-gen.2"), event("tp-gen.3")]);

    let (_tmp, path) = write(&epg, &[("tp-gen.1", "24/7 Movies")]);

    let channels = stored(&path);
    assert_eq!(stored_keys(&path), ["tp-gen.1", "tp-gen.2", "tp-gen.3"]);
    assert_eq!(channels[0].title.as_deref(), Some("24/7 Movies"));
    assert_eq!(channels[1].title.as_deref(), Some("Plan title"));
    assert_eq!(channels[0].icon.as_deref(), Some("logo.png"));
    assert_eq!(rows(&channels[0]), [(0, 12, "Movies"), (12, 24, "Movies")]);
    assert_eq!(rows(&channels[2]), [(0, 12, "Soon"), (12, 15, "Soon"), (15, 16, "Match"), (16, 24, "Over")]);
}

#[test]
fn gap_filling_completes_a_real_channel_and_makes_none_of_its_own() {
    let epg =
        guide(vec![real("News", &[(8, 9, "Late"), (6, 8, "Early")])], [gaps("news"), gaps("without.a.real.channel")]);

    let (_tmp, path) = write(&epg, &[]);

    assert_eq!(stored_keys(&path), ["News"]);
    assert_eq!(
        rows(&stored(&path)[0]),
        [(0, 6, "No entry"), (6, 8, "Early"), (8, 9, "Late"), (9, 12, "No entry"), (12, 24, "No entry")]
    );
}

#[test]
fn blocks_and_events_never_go_over_a_real_channel_with_current_programmes() {
    let epg = guide(
        vec![real("news", &[(13, 14, "Real")]), real("sport", &[(13, 14, "Real")])],
        [blocks("news"), event("sport")],
    );

    let (_tmp, path) = write(&epg, &[]);

    let channels = stored(&path);
    assert_eq!(stored_keys(&path), ["news", "sport"]);
    assert_eq!(rows(&channels[0]), [(13, 14, "Real")]);
    assert_eq!(rows(&channels[1]), [(13, 14, "Real")]);
}

#[test]
fn generated_blocks_keep_the_past_programmes_of_a_real_channel() {
    let epg = guide(vec![real("news", &[(1, 2, "Past")])], [blocks("news")]);

    let (_tmp, path) = write(&epg, &[]);

    assert_eq!(rows(&stored(&path)[0]), [(1, 2, "Past"), (12, 24, "Movies")]);
}

#[test]
fn an_empty_real_channel_takes_its_plan_and_never_replaces_a_filled_one() {
    let epg = guide(vec![real("news", &[])], [blocks("news")]);
    let (_tmp, path) = write(&epg, &[]);
    assert_eq!(rows(&stored(&path)[0]), [(0, 12, "Movies"), (12, 24, "Movies")]);

    let epg = guide(vec![real("news", &[(13, 14, "Real")]), real("news", &[])], [blocks("news")]);
    let (_tmp, path) = write(&epg, &[]);
    assert_eq!(rows(&stored(&path)[0]), [(13, 14, "Real")]);
}

#[test]
fn written_keys_count_generated_channels() {
    let epg = guide(
        vec![real("Real.One", &[(13, 14, "Real")]), real("filled", &[(13, 14, "Real")]), real("empty", &[])],
        [blocks("real.one"), gaps("filled"), blocks("tp-gen.1"), gaps("ghost"), gaps("empty")],
    );
    let keys = |case| {
        let mut keys: Vec<_> = epg_written_keys(&epg, case).expect("keys").into_iter().collect();
        keys.sort_unstable();
        keys
    };

    assert_eq!(keys(EpgIdOutputCase::Preserve), ["Real.One".intern(), "filled".intern(), "tp-gen.1".intern()]);
    assert_eq!(keys(EpgIdOutputCase::LowercaseAscii), ["filled".intern(), "real.one".intern(), "tp-gen.1".intern()]);
    let (_tmp, path) = write(&epg, &[]);
    assert_eq!(stored_keys(&path), ["Real.One", "filled", "tp-gen.1"]);
    assert_eq!(epg_written_keys(&guide(Vec::new(), [gaps("ghost")]), EpgIdOutputCase::Preserve), None);
}

async fn write_outputs(tmp: &TempDir, epg: &Epg, playlist: &[PlaylistGroup]) -> [std::path::PathBuf; 2] {
    let config = Config { storage_dir: tmp.path().to_string_lossy().into_owned(), ..Config::default() };
    let target = target_with_m3u_and_xtream();
    let target_path = crate::get_target_storage_path(&config, &target.name).expect("target storage path");
    let m3u_path = m3u_get_epg_file_path_for_target(&target_path);
    let xtream_storage = xtream_get_storage_path(&config, &target.name).expect("xtream storage path");
    let xtream_path = xtream_get_epg_file_path_for_target(&xtream_storage);
    std::fs::create_dir_all(m3u_path.parent().expect("m3u parent")).expect("create m3u storage");
    std::fs::create_dir_all(xtream_path.parent().expect("xtream parent")).expect("create xtream storage");
    let locks = FileLockManager::new();
    for output in &target.output {
        epg_write_for_target(&config, &locks, &target, &target_path, Some(epg), output, Some(playlist))
            .await
            .expect("write target EPG");
    }
    [m3u_path, xtream_path]
}

fn indexed_groups(epg_path: &Path) -> Vec<(String, u32)> {
    let mut groups = BPlusTreeQuery::<u32, crate::EpgGroupEntry>::try_new(&crate::epg_groups_path(epg_path))
        .expect("groups index written");
    groups
        .iter()
        .map(|entry| entry.map(|(_, group)| (group.name.to_string(), group.channel_count)))
        .collect::<std::io::Result<_>>()
        .expect("groups readable")
}

#[tokio::test]
async fn a_generated_only_target_writes_the_guide_and_its_group_index() {
    let tmp = TempDir::new().expect("temp dir created");
    let playlist = [live_group("Events", &[(7, "tp-gen.1"), (8, "ghost")])];

    let paths = write_outputs(&tmp, &guide(Vec::new(), [blocks("tp-gen.1"), gaps("ghost")]), &playlist).await;

    for epg_path in &paths {
        assert_eq!(stored_keys(epg_path), ["tp-gen.1"]);
        assert_eq!(indexed_groups(epg_path), [("Events".to_string(), 1)]);
    }
}

#[tokio::test]
async fn a_guide_with_nothing_to_write_keeps_the_old_db_and_index() {
    let tmp = TempDir::new().expect("temp dir created");
    let playlist = [live_group("News", &[(3, "a")])];
    write_outputs(&tmp, &guide(vec![real("a", &[(13, 14, "Real")])], []), &playlist).await;

    for epg in [guide(Vec::new(), []), guide(Vec::new(), [gaps("a")])] {
        for epg_path in &write_outputs(&tmp, &epg, &playlist).await {
            assert_eq!(rows(&stored(epg_path)[0]), [(13, 14, "Real")]);
            assert_eq!(indexed_groups(epg_path), [("News".to_string(), 1)]);
        }
    }
}

#[test]
fn a_real_guide_is_stored_like_one_built_in_memory() {
    let ids: Vec<String> = (0..300).rev().map(|index| format!("Channel.{index:03}")).collect();
    let mut children: Vec<_> = ids.iter().map(|id| real(id, &[(14, 15, "Second"), (13, 14, "First")])).collect();
    children.push(real("empty", &[]));
    children.push(real("channel.007", &[(1, 2, "Last one wins")]));
    let long: Vec<_> = (0..500).map(|hour| (hour, hour + 1, "A long programme list")).collect();
    children.push(real("long", &long));
    let rename: HashMap<Arc<str>, Arc<str>> = [("channel.001".intern(), "Renamed".intern())].into();
    let order: HashMap<Arc<str>, u64> =
        (0..150_u64).map(|rank| (format!("channel.{rank:03}").intern(), 149 - rank)).collect();
    let options = EpgOutputOptions { lowercase_ids: true, ..EpgOutputOptions::default() };
    let epg = guide(children.clone(), []);

    for order in [Some(&order), None] {
        let tmp = TempDir::new().expect("temp dir created");
        let written = tmp.path().join("written.db");
        let reference = tmp.path().join("reference.db");
        epg_write_file("target", &epg, &written, &rename, order, &options).expect("write EPG");

        let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
        for channel in children.iter().filter(|channel| !channel.programmes.is_empty()) {
            let mut channel = (**channel).clone();
            channel.id = channel.id.to_ascii_lowercase().intern();
            if let Some(title) = rename.get(&channel.id) {
                channel.title = Some(Arc::clone(title));
            }
            channel.programmes.sort_by_key(|programme| programme.start);
            tree.insert(Arc::clone(&channel.id), channel);
        }
        match order {
            Some(order) => {
                tree.store_with_index(&reference, |channel| order.get(&channel.id).copied().unwrap_or(u64::MAX))
            }
            None => tree.store(&reference),
        }
        .expect("write reference EPG");

        assert_eq!(format!("{:?}", stored(&written)), format!("{:?}", stored(&reference)));
        // The first page holds the random identity of a database.
        let pages = |path: &Path| std::fs::read(path).expect("database").split_off(4096);
        assert_eq!(pages(&written), pages(&reference));
        let index = |path: &Path| std::fs::read(crate::get_file_path_for_db_index(path)).ok();
        // The index header names the database it belongs to.
        let entries = |bytes: Option<Vec<u8>>| bytes.map(|mut bytes| bytes.split_off(64));
        assert_eq!(entries(index(&written)), entries(index(&reference)));
        assert_eq!(index(&written).is_some(), order.is_some());
    }
}
