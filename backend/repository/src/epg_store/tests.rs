use super::*;
use shared::utils::Internable;
use tuliprox_core::model::ConfigEpgQuality;

const NOW: i64 = 1_800_000_000;
const HOUR: i64 = 3600;
const WINDOW: (u64, u64) = (10, 20);

fn programme(channel: &str, start: i64, stop: i64, title: &str) -> (Arc<str>, EpgProgramme) {
    let id = channel.intern();
    let mut programme = EpgProgramme::new(start, stop, Arc::clone(&id));
    programme.title = Some(title.intern());
    (id, programme)
}

fn channel(id: &str, names: &[&str], lcn: Option<&str>) -> PersistedEpgChannelMeta {
    PersistedEpgChannelMeta {
        display_names: names.iter().map(|name| name.intern()).collect(),
        lcn: lcn.map(Internable::intern),
        ..PersistedEpgChannelMeta::new(id.intern())
    }
}

fn quality() -> ConfigEpgQuality {
    ConfigEpgQuality {
        enabled: true,
        min_channels: 1,
        min_channels_percent: 50,
        min_programmes_percent: 50,
        require_future_programmes: true,
    }
}

fn build(dir: &Path, programmes: Vec<(Arc<str>, EpgProgramme)>) -> EpgStoreCandidate {
    let mut builder = EpgStoreBuilder::new(EpgStorePaths::new(dir), NOW, 2 * 86_400, 2 * 86_400).expect("builder");
    builder.add_channel(channel("Sport.One", &["Sport One", "S1"], Some("5")));
    builder.add_channel(channel("news", &["News"], None));
    for (id, programme) in programmes {
        builder.add_programme(&id, programme).expect("add programme");
    }
    builder.finish().expect("finish")
}

#[test]
fn interleaved_programmes_build_sorted_channels_and_headers() {
    let dir = tempfile::tempdir().expect("tempdir");
    let candidate = build(
        dir.path(),
        vec![
            programme("news", NOW + 2 * HOUR, NOW + 3 * HOUR, "late news"),
            programme("Sport.One", NOW, NOW + HOUR, "match"),
            programme("news", NOW - HOUR, NOW, "early news"),
            programme("SPORT.ONE", NOW - 2 * HOUR, NOW - HOUR, "warmup"),
            programme("news", NOW - HOUR, NOW, "duplicate interval"),
            programme("orphan", NOW, NOW + HOUR, "no channel tag"),
            programme("news", NOW - 10 * 86_400, NOW - 9 * 86_400, "outside retention"),
        ],
    );
    assert_eq!(candidate.stats.channel_count, 3, "the orphan programme indexes its own channel");
    assert_eq!(candidate.stats.programme_count, 5);
    assert_eq!(candidate.stats.active_channel_count, 3);
    let mut meta = PersistedEpgStoreMeta { last_successful_update_at: Some(NOW), ..Default::default() };
    candidate.publish(&mut meta).expect("publish");
    assert_eq!(meta.channel_count, 3);
    assert!(meta.headers_hash.is_some());

    let reader = EpgStoreReader::open(EpgStorePaths::new(dir.path())).expect("published store");
    let sport = reader.header("sport.one").expect("query").expect("sport header");
    assert_eq!(sport.id.as_ref(), "Sport.One", "headers keep the source's original case");
    assert_eq!(sport.lcn.as_deref(), Some("5"));
    assert_eq!(sport.programme_count, 2);
    assert_eq!(sport.min_start, NOW - 2 * HOUR);

    let channels = reader.channels(&["NEWS".intern()], 0).expect("channels");
    let titles: Vec<&str> = channels[0].programmes.iter().filter_map(|p| p.title.as_deref()).collect();
    assert_eq!(titles, vec!["early news", "late news"], "sorted by start, first of a repeated interval kept");
    assert_eq!(channels[0].programmes[0].get_transient_channel_id().as_ref(), "news");
}

#[test]
fn read_time_shift_moves_programmes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut meta = PersistedEpgStoreMeta::default();
    build(dir.path(), vec![programme("news", NOW, NOW + HOUR, "n")]).publish(&mut meta).expect("publish");
    let reader = EpgStoreReader::open(EpgStorePaths::new(dir.path())).expect("store");
    let shifted = reader.channels(&["news".intern()], -90).expect("channels");
    assert_eq!(shifted[0].programmes[0].start, NOW - 90 * 60);
    assert_eq!(shifted[0].programmes[0].stop, NOW + HOUR - 90 * 60);
}

#[test]
fn discarded_candidate_keeps_last_known_good_store() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut meta = PersistedEpgStoreMeta::default();
    build(dir.path(), vec![programme("news", NOW, NOW + HOUR, "good")]).publish(&mut meta).expect("publish");
    build(dir.path(), Vec::new()).discard();
    let reader = EpgStoreReader::open(EpgStorePaths::new(dir.path())).expect("store");
    let channels = reader.channels(&["news".intern()], 0).expect("channels");
    assert_eq!(channels[0].programmes[0].title.as_deref(), Some("good"));
    let leftovers: Vec<String> = std::fs::read_dir(dir.path())
        .expect("read dir")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.contains("staging") || name.starts_with(EPG_STORE_SPILL_PREFIX))
        .collect();
    assert_eq!(leftovers, Vec::<String>::new(), "staging and spill files are removed");
}

fn stats(channels: u32, active: u32, programmes: u64) -> EpgStoreStats {
    EpgStoreStats {
        channel_count: channels,
        active_channel_count: active,
        programme_count: programmes,
        ..Default::default()
    }
}

fn previous(channels: u32, programmes: u64) -> PersistedEpgStoreMeta {
    PersistedEpgStoreMeta {
        channel_count: channels,
        programme_count: programmes,
        retention_past_secs: WINDOW.0,
        retention_future_secs: WINDOW.1,
        last_successful_update_at: Some(NOW - HOUR),
        ..Default::default()
    }
}

#[test]
fn quality_gate_matrix() {
    let first_run = PersistedEpgStoreMeta::default();
    assert!(evaluate_epg_quality_gate(&quality(), &stats(10, 10, 100), WINDOW, &first_run, NOW).is_ok());
    assert!(evaluate_epg_quality_gate(&quality(), &stats(0, 0, 0), WINDOW, &first_run, NOW).is_err(), "min_channels");
    assert!(
        evaluate_epg_quality_gate(&quality(), &stats(10, 0, 100), WINDOW, &first_run, NOW).is_err(),
        "require_future_programmes"
    );
    let no_future = ConfigEpgQuality { require_future_programmes: false, ..quality() };
    assert!(evaluate_epg_quality_gate(&no_future, &stats(10, 0, 100), WINDOW, &first_run, NOW).is_ok());

    let prev = previous(100, 10_000);
    assert!(evaluate_epg_quality_gate(&quality(), &stats(50, 50, 5_000), WINDOW, &prev, NOW).is_ok(), "exactly 50%");
    let rejection =
        evaluate_epg_quality_gate(&quality(), &stats(49, 49, 9_000), WINDOW, &prev, NOW).expect_err("channels");
    assert_eq!(rejection.previous_channel_count, 100);
    assert_eq!(rejection.candidate_channel_count, 49);
    assert!(evaluate_epg_quality_gate(&quality(), &stats(90, 90, 4_999), WINDOW, &prev, NOW).is_err(), "programmes");

    let disabled = ConfigEpgQuality { enabled: false, ..quality() };
    assert!(evaluate_epg_quality_gate(&disabled, &stats(0, 0, 0), WINDOW, &prev, NOW).is_ok());
}

#[test]
fn quality_gate_skips_drop_checks_after_a_retention_change() {
    let prev = previous(100, 10_000);
    let narrower = (WINDOW.0, WINDOW.1 / 4);
    assert!(evaluate_epg_quality_gate(&quality(), &stats(100, 100, 2_000), narrower, &prev, NOW).is_ok());
    assert!(evaluate_epg_quality_gate(&quality(), &stats(100, 100, 2_000), WINDOW, &prev, NOW).is_err());
}

#[test]
fn quality_gate_percentages_do_not_overflow() {
    let prev = previous(u32::MAX, u64::MAX);
    let strict = ConfigEpgQuality { min_channels_percent: 100, min_programmes_percent: 100, ..quality() };
    assert!(evaluate_epg_quality_gate(&strict, &stats(u32::MAX, 1, u64::MAX), WINDOW, &prev, NOW).is_ok());
    assert!(evaluate_epg_quality_gate(&strict, &stats(u32::MAX - 1, 1, u64::MAX), WINDOW, &prev, NOW).is_err());
}

#[test]
fn refresh_due_respects_ttl_cooldown_and_retention_changes() {
    let ok = PersistedEpgStoreMeta {
        last_attempt_at: Some(NOW - HOUR),
        last_successful_update_at: Some(NOW - HOUR),
        retention_past_secs: 10,
        retention_future_secs: 20,
        ..Default::default()
    };
    assert!(!ok.is_refresh_due(NOW, 2 * 3600, 10, 20), "within TTL");
    assert!(ok.is_refresh_due(NOW, 1800, 10, 20), "TTL elapsed");
    assert!(ok.is_refresh_due(NOW, 2 * 3600, 11, 20), "retention changed");

    let failed = PersistedEpgStoreMeta {
        last_attempt_at: Some(NOW - 60),
        last_successful_update_at: Some(NOW - 10 * HOUR),
        status: EpgStoreStatus::Degraded,
        retention_past_secs: 10,
        retention_future_secs: 20,
        ..Default::default()
    };
    assert!(!failed.is_refresh_due(NOW, 0, 10, 20), "cooldown after a failed attempt");
    assert!(failed.is_refresh_due(NOW + 300, 0, 10, 20), "cooldown elapsed");
}

#[test]
fn meta_round_trips_and_orphans_are_removed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let paths = EpgStorePaths::shared(dir.path(), "guide_abc");
    let meta = PersistedEpgStoreMeta { source_name: "guide".into(), channel_count: 3, ..Default::default() };
    write_epg_store_meta(&paths, &meta).expect("write meta");
    let read = read_epg_store_meta(&paths);
    assert_eq!(read.channel_count, 3);
    assert_eq!(read.version, EPG_STORE_META_VERSION);

    std::fs::create_dir_all(EpgStorePaths::shared(dir.path(), "stale_def").dir).expect("stale dir");
    assert_eq!(cleanup_orphan_epg_stores(dir.path(), &["guide_abc"]).expect("cleanup"), 1);
    assert!(paths.meta_json().is_file());
}
