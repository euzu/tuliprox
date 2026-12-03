use super::*;
use crate::defaults::{
    MAX_ICS_DAYS_FUTURE, MAX_ICS_DAYS_PAST, MAX_ICS_DECOMPRESSED_BYTES_HARD_LIMIT, MAX_ICS_DESCRIPTION_LENGTH,
    MAX_ICS_DOWNLOAD_BYTES_HARD_LIMIT, MAX_ICS_EVENTS_HARD_LIMIT, MAX_ICS_SUMMARY_LENGTH,
};

fn xmltv_source(url: &str) -> EpgSourceDto { EpgSourceDto { url: url.to_owned(), ..EpgSourceDto::default() } }

fn ics_source(url: &str, channel_id: Option<&str>) -> EpgSourceDto {
    EpgSourceDto {
        source_type: EpgSourceTypeDto::Ics,
        url: url.to_owned(),
        channel_id: channel_id.map(ToOwned::to_owned),
        ..EpgSourceDto::default()
    }
}

#[test]
fn xmltv_source_without_type_remains_valid() {
    let mut cfg =
        EpgConfigDto { sources: Some(vec![xmltv_source("http://example.com/xmltv.php").into()]), ..Default::default() };
    cfg.prepare(|| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert_eq!(cfg.t_sources[0].source_type, EpgSourceTypeDto::Xmltv);
    assert_eq!(cfg.t_sources[0].url, "http://example.com/xmltv.php");
}

#[test]
fn provider_scheme_kept_unresolved() {
    let mut source = xmltv_source("provider://myprovider/xmltv.php?username=u&password=p");
    source.priority = 1;
    source.logo_override = true;
    let mut cfg = EpgConfigDto { sources: Some(vec![source.into()]), ..Default::default() };
    cfg.prepare(|| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert_eq!(cfg.t_sources[0].url, "provider://myprovider/xmltv.php?username=u&password=p");
    assert_eq!(cfg.t_sources[0].priority, 1);
    assert!(cfg.t_sources[0].logo_override);
}

#[test]
fn xmltv_auto_url_used() {
    let mut cfg = EpgConfigDto { sources: Some(vec![xmltv_source(AUTO_URL).into()]), ..Default::default() };
    cfg.prepare(|| Ok("http://auto.example.com/xmltv.php?username=u&password=p".to_owned()), true)
        .expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert!(cfg.t_sources[0].url.starts_with("http://auto.example.com/"));
}

#[test]
fn include_computed_false_skips_resolution() {
    let mut cfg = EpgConfigDto {
        sources: Some(vec![xmltv_source("provider://myprovider/xmltv.php").into()]),
        ..Default::default()
    };
    cfg.prepare(|| Err("no auto".to_owned()), false).expect("prepare with include_computed=false should succeed");
    assert_eq!(cfg.t_sources.len(), 0);
}

#[test]
fn ics_auto_url_is_rejected() {
    let mut cfg =
        EpgConfigDto { sources: Some(vec![ics_source(AUTO_URL, Some("f1.calendar")).into()]), ..Default::default() };
    let err = cfg.prepare(|| Ok("http://auto.example.com/xmltv.php".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("only supported for XMLTV"));
}

#[test]
fn ics_requires_channel_id() {
    let mut cfg = EpgConfigDto {
        sources: Some(vec![ics_source("https://example.com/f1.ics", None).into()]),
        ..Default::default()
    };
    let err = cfg.prepare(|| Err("no auto".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("channel_id is required"));
}

#[test]
fn ics_webcal_url_is_normalized_to_https() {
    for url in ["webcal://example.com/f1.ics", "WEBcal://example.com/f1.ics"] {
        let mut cfg =
            EpgConfigDto { sources: Some(vec![ics_source(url, Some("f1.calendar")).into()]), ..Default::default() };
        cfg.prepare(|| Err("no auto".to_owned()), true).expect("prepare failed");
        assert_eq!(cfg.t_sources[0].url, "https://example.com/f1.ics");
    }
}

#[test]
fn ics_unicode_local_path_is_accepted_without_panicking() {
    let mut source = ics_source("äääää/calendar.ics", Some("calendar"));
    source.prepare().expect("unicode local path should be valid");
}

#[test]
fn ics_absolute_windows_paths_are_local_sources() {
    for path in [r"C:\calendar.ics", "D:/calendar.ics", r"\\server\share\calendar.ics"] {
        let mut source = ics_source(path, Some("calendar"));
        source.prepare().expect("absolute Windows path should be valid");
    }
}

#[test]
fn xmltv_rejects_ics_only_fields() {
    let mut with_ics_block = xmltv_source("https://example.com/epg.xml");
    with_ics_block.ics = Some(IcsEpgSourceConfigDto::default());
    let err = with_ics_block.prepare().unwrap_err();
    assert!(err.to_string().contains("only supported for ICS"));

    let mut with_channel_id = xmltv_source("https://example.com/epg.xml");
    with_channel_id.channel_id = Some("not-an-xmltv-option".to_string());
    let err = with_channel_id.prepare().unwrap_err();
    assert!(err.to_string().contains("only supported for ICS"));
}

#[test]
fn ics_unsupported_scheme_is_rejected() {
    let mut cfg = EpgConfigDto {
        sources: Some(vec![ics_source("ftp://example.com/f1.ics", Some("f1.calendar")).into()]),
        ..Default::default()
    };
    let err = cfg.prepare(|| Err("no auto".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("Unsupported ICS url scheme"));
}

#[test]
fn ics_match_names_are_trimmed_and_empty_values_removed() {
    let mut source = ics_source("https://example.com/f1.ics", Some(" f1.calendar "));
    source.channel_title = Some(" Formula 1 ".to_owned());
    source.match_names = vec![" F1 ".to_owned(), String::new(), "  ".to_owned(), "Formel 1".to_owned()];
    let mut cfg = EpgConfigDto { sources: Some(vec![source.into()]), ..Default::default() };
    cfg.prepare(|| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources[0].channel_id.as_deref(), Some("f1.calendar"));
    assert_eq!(cfg.t_sources[0].channel_title.as_deref(), Some("Formula 1"));
    assert_eq!(cfg.t_sources[0].match_names, vec!["F1", "Formel 1"]);
}

#[test]
fn aliases_field_is_rejected() {
    let yaml = r"
type: ics
url: https://example.com/f1.ics
channel_id: f1.calendar
aliases:
  - F1
";
    let err = serde_saphyr::from_str::<EpgSourceDto>(yaml).unwrap_err();
    assert!(err.to_string().contains("aliases") || err.to_string().contains("unknown field"));
}

#[test]
fn ics_block_hours_must_divide_day_evenly() {
    let mut valid = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    valid.ics = Some(IcsEpgSourceConfigDto {
        dummy: IcsDummyConfigDto { block_hours: 4, ..IcsDummyConfigDto::default() },
        ..IcsEpgSourceConfigDto::default()
    });
    valid.prepare().expect("valid block size");

    let mut invalid = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    invalid.ics = Some(IcsEpgSourceConfigDto {
        dummy: IcsDummyConfigDto { block_hours: 5, ..IcsDummyConfigDto::default() },
        ..IcsEpgSourceConfigDto::default()
    });
    let err = invalid.prepare().unwrap_err();
    assert!(err.to_string().contains("must divide 24 evenly"));
}

#[test]
fn invalid_ics_timezone_is_rejected() {
    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics =
        Some(IcsEpgSourceConfigDto { timezone: "Mars/Olympus".to_string(), ..IcsEpgSourceConfigDto::default() });

    let err = source.prepare().unwrap_err();

    assert!(err.to_string().contains("ics.timezone"));
}

#[test]
fn ics_max_download_bytes_above_hard_cap_is_rejected() {
    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics = Some(IcsEpgSourceConfigDto {
        max_download_bytes: MAX_ICS_DOWNLOAD_BYTES_HARD_LIMIT + 1,
        ..IcsEpgSourceConfigDto::default()
    });

    let err = source.prepare().unwrap_err();

    assert!(err.to_string().contains("ics.max_download_bytes"));
}

#[test]
fn ics_max_decompressed_bytes_above_hard_cap_is_rejected() {
    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics = Some(IcsEpgSourceConfigDto {
        max_decompressed_bytes: MAX_ICS_DECOMPRESSED_BYTES_HARD_LIMIT + 1,
        ..IcsEpgSourceConfigDto::default()
    });

    let err = source.prepare().unwrap_err();

    assert!(err.to_string().contains("ics.max_decompressed_bytes"));
}

#[test]
fn ics_max_events_above_hard_cap_is_rejected() {
    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics =
        Some(IcsEpgSourceConfigDto { max_events: MAX_ICS_EVENTS_HARD_LIMIT + 1, ..IcsEpgSourceConfigDto::default() });

    let err = source.prepare().unwrap_err();

    assert!(err.to_string().contains("ics.max_events"));
}

#[test]
fn ics_dummy_days_above_hard_caps_are_rejected() {
    let mut too_much_past = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    too_much_past.ics = Some(IcsEpgSourceConfigDto {
        dummy: IcsDummyConfigDto { days_past: MAX_ICS_DAYS_PAST + 1, ..IcsDummyConfigDto::default() },
        ..IcsEpgSourceConfigDto::default()
    });
    let err = too_much_past.prepare().unwrap_err();
    assert!(err.to_string().contains("ics.dummy.days_past"));

    let mut too_much_future = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    too_much_future.ics = Some(IcsEpgSourceConfigDto {
        dummy: IcsDummyConfigDto { days_future: MAX_ICS_DAYS_FUTURE + 1, ..IcsDummyConfigDto::default() },
        ..IcsEpgSourceConfigDto::default()
    });
    let err = too_much_future.prepare().unwrap_err();
    assert!(err.to_string().contains("ics.dummy.days_future"));
}

#[test]
fn ics_extreme_template_and_dummy_texts_are_rejected() {
    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics = Some(IcsEpgSourceConfigDto {
        event: IcsEventMappingDto { title: "x".repeat(MAX_ICS_SUMMARY_LENGTH + 1), ..IcsEventMappingDto::default() },
        ..IcsEpgSourceConfigDto::default()
    });
    let err = source.prepare().unwrap_err();
    assert!(err.to_string().contains("ics.event.title"));

    let mut source = ics_source("https://example.com/f1.ics", Some("f1.calendar"));
    source.ics = Some(IcsEpgSourceConfigDto {
        dummy: IcsDummyConfigDto {
            description: "x".repeat(MAX_ICS_DESCRIPTION_LENGTH + 1),
            ..IcsDummyConfigDto::default()
        },
        ..IcsEpgSourceConfigDto::default()
    });
    let err = source.prepare().unwrap_err();
    assert!(err.to_string().contains("ics.dummy.description"));
}

fn shared_source(name: &str, url: &str) -> ConfigEpgSourceDto {
    ConfigEpgSourceDto { name: name.into(), url: url.to_owned(), ..ConfigEpgSourceDto::default() }
}

#[test]
fn sources_accept_shorthand_link_and_legacy_inline_entries() {
    let yaml = r#"
sources:
  - tvguide
  - source: sports
    priority: 3
    logo_override: true
    time_shift: "+1"
  - url: http://example.com/legacy.xml
    priority: 2
"#;
    let cfg: EpgConfigDto = serde_saphyr::from_str(yaml).expect("mixed entries parse");
    let sources = cfg.sources.as_ref().expect("sources");
    assert_eq!(sources[0], EpgSourceEntryDto::Shorthand("tvguide".into()));
    let EpgSourceEntryDto::Link(link) = &sources[1] else { panic!("expected link, got {:?}", sources[1]) };
    assert_eq!(link.source.as_ref(), "sports");
    assert_eq!(link.priority, Some(3));
    assert_eq!(link.logo_override, Some(true));
    assert_eq!(link.time_shift.as_deref(), Some("+1"));
    let EpgSourceEntryDto::LegacyInline(inline) = &sources[2] else { panic!("expected inline") };
    assert_eq!(inline.url, "http://example.com/legacy.xml");
    assert_eq!(inline.priority, 2);
}

#[test]
fn sources_round_trip_keeps_each_entry_shape() {
    let cfg = EpgConfigDto {
        sources: Some(vec![
            EpgSourceEntryDto::Shorthand("tvguide".into()),
            EpgSourceLinkDto { priority: Some(-1), ..EpgSourceLinkDto::new("sports") }.into(),
            xmltv_source("http://example.com/legacy.xml").into(),
        ]),
        ..Default::default()
    };
    let json = serde_json::to_value(&cfg).expect("serialize");
    assert_eq!(json["sources"][0], "tvguide");
    assert_eq!(json["sources"][1], serde_json::json!({"source": "sports", "priority": -1}));
    assert_eq!(json["sources"][2]["url"], "http://example.com/legacy.xml");
    let back: EpgConfigDto = serde_json::from_value(json).expect("deserialize");
    assert_eq!(back, cfg);
}

#[test]
fn unknown_field_on_link_names_the_field() {
    let err = serde_saphyr::from_str::<EpgConfigDto>("sources:\n  - source: sports\n    prio: 3\n")
        .expect_err("unknown link field is rejected");
    let message = err.to_string();
    assert!(message.contains("prio"), "error should name the field: {message}");
    assert!(message.contains("link"), "error should say which shape failed: {message}");
}

#[test]
fn unknown_field_on_inline_names_the_field() {
    let err = serde_saphyr::from_str::<EpgConfigDto>("sources:\n  - url: http://x/e.xml\n    logo: true\n")
        .expect_err("unknown inline field is rejected");
    assert!(err.to_string().contains("logo"), "error should name the field: {err}");
}

#[test]
fn entry_with_source_and_url_is_rejected() {
    let err = serde_saphyr::from_str::<EpgConfigDto>("sources:\n  - source: sports\n    url: http://x/e.xml\n")
        .expect_err("ambiguous entry is rejected");
    assert!(err.to_string().contains("not both"), "{err}");
}

#[test]
fn links_resolve_against_shared_sources_with_overrides() {
    let mut shared = shared_source("sports", "http://example.com/sports.xml");
    shared.priority = 5;
    shared.cache_duration = Some("6h".to_owned());
    shared.time_shift = Some("-1".to_owned());
    shared.headers.insert("X-Token".to_owned(), "abc".to_owned());
    let mut cfg = EpgConfigDto {
        sources: Some(vec![
            EpgSourceEntryDto::Shorthand("sports".into()),
            EpgSourceLinkDto {
                priority: Some(9),
                time_shift: Some("+2:30".to_owned()),
                ..EpgSourceLinkDto::new("sports")
            }
            .into(),
        ]),
        ..Default::default()
    };
    cfg.prepare_with_shared(|| Err("no auto".to_owned()), true, &[shared], "in").expect("prepare");
    assert_eq!(cfg.t_sources.len(), 2);
    let plain = &cfg.t_sources[0];
    assert_eq!(plain.url, "http://example.com/sports.xml");
    assert_eq!(plain.priority, 5);
    assert_eq!(plain.cache_duration_seconds, Some(6 * 3600));
    assert_eq!(plain.time_shift_minutes, -60);
    assert_eq!(plain.headers.get("X-Token").map(String::as_str), Some("abc"));
    assert_eq!(plain.origin.shared_name(), Some("sports"));
    let overridden = &cfg.t_sources[1];
    assert_eq!(overridden.priority, 9);
    assert_eq!(overridden.time_shift_minutes, 150);
    assert_eq!(plain.source_identity(), overridden.source_identity(), "same shared store");
}

#[test]
fn link_to_unknown_shared_source_fails() {
    let mut cfg =
        EpgConfigDto { sources: Some(vec![EpgSourceEntryDto::Shorthand("nope".into())]), ..Default::default() };
    let err = cfg.prepare_with_shared(|| Err("no auto".to_owned()), true, &[], "in").expect_err("unknown link");
    assert!(err.to_string().contains("nope"));
}

#[test]
fn disabled_shared_source_is_skipped() {
    let mut shared = shared_source("sports", "http://example.com/sports.xml");
    shared.enabled = false;
    let mut cfg =
        EpgConfigDto { sources: Some(vec![EpgSourceEntryDto::Shorthand("sports".into())]), ..Default::default() };
    cfg.prepare_with_shared(|| Err("no auto".to_owned()), true, &[shared], "in").expect("prepare");
    assert_eq!(cfg.t_sources, Vec::new());
}

#[test]
fn input_auto_resolves_with_its_own_settings() {
    let mut cfg = EpgConfigDto {
        auto: Some(InputAutoEpgDto {
            cache_duration: Some("4h".to_owned()),
            priority: -3,
            past_retention: Some("2d".to_owned()),
            quality: Some(ConfigEpgQualityDto::default()),
            ..InputAutoEpgDto::default()
        }),
        ..Default::default()
    };
    cfg.prepare_with_shared(|| Ok("http://p/xmltv.php?username=u&password=p".to_owned()), true, &[], "in")
        .expect("prepare");
    assert_eq!(cfg.t_sources.len(), 1);
    let auto = &cfg.t_sources[0];
    assert_eq!(auto.origin, EpgSourceOriginDto::Auto);
    assert_eq!(auto.priority, -3);
    assert_eq!(auto.cache_duration_seconds, Some(4 * 3600));
    assert_eq!(auto.past_retention_seconds, 2 * 86_400);
    assert_eq!(auto.future_retention_seconds, DEFAULT_EPG_FUTURE_RETENTION_SECS);
    assert!(auto.quality.is_some());
}

#[test]
fn prepare_without_computed_leaves_dto_untouched() {
    let original = EpgConfigDto {
        sources: Some(vec![
            EpgSourceEntryDto::Shorthand("sports".into()),
            xmltv_source(" http://example.com/x.xml ").into(),
        ]),
        auto: Some(InputAutoEpgDto { cache_duration: Some(" 4h ".to_owned()), ..InputAutoEpgDto::default() }),
        ..Default::default()
    };
    let mut cfg = original.clone();
    cfg.prepare_with_shared(|| Err("no auto".to_owned()), false, &[], "in").expect("prepare");
    assert_eq!(cfg, original);
    let mut cfg = original.clone();
    cfg.prepare_with_shared(|| Ok("http://p/xmltv.php".to_owned()), true, &[shared_source("sports", "http://s")], "in")
        .expect("prepare");
    assert_eq!(cfg.sources, original.sources, "resolution never rewrites the serialised entries");
    assert_eq!(cfg.auto, original.auto);
}

#[test]
fn shared_source_rejects_auto_url_and_bad_percent() {
    let mut auto = shared_source("a", "auto");
    assert!(auto.prepare().is_err());
    let mut bad = shared_source("b", "http://example.com/b.xml");
    bad.quality = Some(ConfigEpgQualityDto { min_channels_percent: 101, ..ConfigEpgQualityDto::default() });
    assert!(bad.prepare().is_err());
}

#[test]
fn shared_source_parses_durations_and_store_dir() {
    let mut src = shared_source("My Guide!", "http://example.com/g.xml");
    src.cache_duration = Some("12h".to_owned());
    src.future_retention = Some("3d".to_owned());
    src.prepare().expect("prepare");
    assert_eq!(src.cache_duration_seconds, 12 * 3600);
    assert_eq!(src.past_retention_seconds, DEFAULT_EPG_PAST_RETENTION_SECS);
    assert_eq!(src.future_retention_seconds, 3 * 86_400);
    let dir = src.store_dir_name();
    assert!(dir.starts_with("my_guide_"), "{dir}");
    assert_ne!(dir, ConfigEpgSourceDto::store_dir_name_for("my guide"), "the name hash separates equal slugs");
}

#[test]
fn quality_defaults_apply_when_block_is_present() {
    let quality: ConfigEpgQualityDto = serde_saphyr::from_str("min_channels: 10\n").expect("parse");
    assert!(quality.enabled);
    assert!(quality.require_future_programmes);
    assert_eq!(quality.min_channels, 10);
    assert_eq!(quality.min_channels_percent, 50);
}

#[test]
fn time_shift_parsing() {
    assert_eq!(parse_epg_time_shift_minutes("+1"), Ok(60));
    assert_eq!(parse_epg_time_shift_minutes("-2:30"), Ok(-150));
    assert_eq!(parse_epg_time_shift_minutes("0:45"), Ok(45));
    assert_eq!(parse_epg_time_shift_minutes(""), Ok(0));
    assert!(parse_epg_time_shift_minutes("Europe/Berlin").is_err());
    assert!(parse_epg_time_shift_minutes("+1:75").is_err());
}
