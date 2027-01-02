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
        EpgConfigDto { sources: Some(vec![xmltv_source("http://example.com/xmltv.php")]), ..Default::default() };
    cfg.prepare(&[], |_| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert_eq!(cfg.t_sources[0].source_type, EpgSourceTypeDto::Xmltv);
    assert_eq!(cfg.t_sources[0].url, "http://example.com/xmltv.php");
}

#[test]
fn provider_scheme_kept_unresolved() {
    let mut source = xmltv_source("provider://myprovider/xmltv.php?username=u&password=p");
    source.priority = 1;
    source.logo_override = true;
    let mut cfg = EpgConfigDto { sources: Some(vec![source]), ..Default::default() };
    cfg.prepare(&[], |_| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert_eq!(cfg.t_sources[0].url, "provider://myprovider/xmltv.php?username=u&password=p");
    assert_eq!(cfg.t_sources[0].priority, 1);
    assert!(cfg.t_sources[0].logo_override);
}

#[test]
fn xmltv_auto_url_used() {
    let mut cfg = EpgConfigDto { sources: Some(vec![xmltv_source(AUTO_URL)]), ..Default::default() };
    cfg.prepare(&[], |_| Ok("http://auto.example.com/xmltv.php?username=u&password=p".to_owned()), true)
        .expect("prepare failed");
    assert_eq!(cfg.t_sources.len(), 1);
    assert!(cfg.t_sources[0].url.starts_with("http://auto.example.com/"));
}

#[test]
fn include_computed_false_skips_resolution() {
    let mut cfg =
        EpgConfigDto { sources: Some(vec![xmltv_source("provider://myprovider/xmltv.php")]), ..Default::default() };
    cfg.prepare(&[], |_| Err("no auto".to_owned()), false).expect("prepare with include_computed=false should succeed");
    assert_eq!(cfg.t_sources.len(), 0);
}

#[test]
fn ics_auto_url_is_rejected() {
    let mut cfg = EpgConfigDto { sources: Some(vec![ics_source(AUTO_URL, Some("f1.calendar"))]), ..Default::default() };
    let err = cfg.prepare(&[], |_| Ok("http://auto.example.com/xmltv.php".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("only supported for XMLTV"));
}

#[test]
fn ics_requires_channel_id() {
    let mut cfg =
        EpgConfigDto { sources: Some(vec![ics_source("https://example.com/f1.ics", None)]), ..Default::default() };
    let err = cfg.prepare(&[], |_| Err("no auto".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("channel_id is required"));
}

#[test]
fn ics_webcal_url_is_normalized_to_https() {
    for url in ["webcal://example.com/f1.ics", "WEBcal://example.com/f1.ics"] {
        let mut cfg = EpgConfigDto { sources: Some(vec![ics_source(url, Some("f1.calendar"))]), ..Default::default() };
        cfg.prepare(&[], |_| Err("no auto".to_owned()), true).expect("prepare failed");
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
        sources: Some(vec![ics_source("ftp://example.com/f1.ics", Some("f1.calendar"))]),
        ..Default::default()
    };
    let err = cfg.prepare(&[], |_| Err("no auto".to_owned()), true).unwrap_err();
    assert!(err.to_string().contains("Unsupported ICS url scheme"));
}

#[test]
fn ics_match_names_are_trimmed_and_empty_values_removed() {
    let mut source = ics_source("https://example.com/f1.ics", Some(" f1.calendar "));
    source.channel_title = Some(" Formula 1 ".to_owned());
    source.match_names = vec![" F1 ".to_owned(), String::new(), "  ".to_owned(), "Formel 1".to_owned()];
    let mut cfg = EpgConfigDto { sources: Some(vec![source]), ..Default::default() };
    cfg.prepare(&[], |_| Err("no auto".to_owned()), true).expect("prepare failed");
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

#[test]
fn source_cache_duration_is_parsed_and_kept_apart_from_a_missing_value() {
    let prepared = |value: Option<&str>| {
        let mut source = EpgSourceDto {
            url: "http://example.com/guide.xml".to_string(),
            cache_duration: value.map(str::to_string),
            ..EpgSourceDto::default()
        };
        source.prepare().map(|()| source.cache_duration_seconds)
    };
    assert_eq!(prepared(Some(" 12h ")).expect("hours"), Some(43_200));
    assert_eq!(prepared(Some("0")).expect("zero"), Some(0));
    assert_eq!(prepared(Some("  ")).expect("blank"), None);
    assert_eq!(prepared(None).expect("missing"), None);
    assert!(prepared(Some("soon")).is_err());
}

fn named_source(name: &str, url: &str) -> NamedEpgSourceDto {
    NamedEpgSourceDto { name: name.to_owned(), url: url.to_owned(), ..NamedEpgSourceDto::default() }
}

fn link(name: &str) -> EpgSourceDto { EpgSourceDto { source: Some(name.to_owned()), ..EpgSourceDto::default() } }

#[test]
fn a_link_gives_the_same_source_as_the_settings_in_the_input() {
    let mut named = named_source("f1", " webcal://example.com/f1.ics ");
    named.source_type = EpgSourceTypeDto::Ics;
    named.channel_id = Some("f1.calendar".to_owned());
    named.match_names = vec!["Formula One".to_owned()];
    named.cache_duration = Some("6h".to_owned());

    let mut inline = ics_source(" webcal://example.com/f1.ics ", Some("f1.calendar"));
    inline.match_names = vec!["Formula One".to_owned()];
    inline.cache_duration = Some("6h".to_owned());
    inline.priority = -2;
    inline.logo_override = true;
    let mut linked = link(" f1 ");
    linked.priority = -2;
    linked.logo_override = true;

    let prepare = |source: EpgSourceDto| {
        let mut cfg = EpgConfigDto { sources: Some(vec![source]), ..Default::default() };
        cfg.prepare(std::slice::from_ref(&named), |_| Err("no auto".to_owned()), true).expect("prepare failed");
        cfg
    };
    let (inline, linked) = (prepare(inline), prepare(linked));
    assert_eq!(linked.t_sources[0].t_name.as_deref(), Some("f1"));
    assert_eq!(vec![EpgSourceDto { t_name: None, ..linked.t_sources[0].clone() }], inline.t_sources);
    assert_eq!(linked.t_sources[0].cache_duration_seconds, Some(6 * 3600));
    // The declaration that is saved stays a link.
    let declared = &linked.sources.as_ref().unwrap()[0];
    assert_eq!((declared.source.as_deref(), declared.url.as_str()), (Some(" f1 "), ""));
}

#[test]
fn a_link_to_an_untrimmed_name_stores_the_trimmed_name() {
    let named = [named_source(" guide ", "https://example.com/guide.xml")];
    let mut cfg = EpgConfigDto { sources: Some(vec![link("guide")]), ..Default::default() };
    cfg.prepare(&named, |_| Err("no auto".to_owned()), true).expect("prepare failed");
    assert_eq!(cfg.t_sources[0].t_name.as_deref(), Some("guide"));
}

#[test]
fn a_link_refuses_own_settings_and_unknown_names() {
    let named = [named_source("guide", "https://example.com/guide.xml")];
    let refused = |source: EpgSourceDto| source.resolve_link(&named).unwrap_err().to_string();
    assert!(refused(link("other")).contains("'other' is not defined"));
    for source in [
        EpgSourceDto { url: "https://example.com/own.xml".to_owned(), ..link("guide") },
        EpgSourceDto { cache_duration: Some("1h".to_owned()), ..link("guide") },
        EpgSourceDto { source_type: EpgSourceTypeDto::Ics, ..link("guide") },
    ] {
        assert!(refused(source).contains("can only set priority and logo_override"));
    }
    assert_eq!(xmltv_source("https://example.com/own.xml").resolve_link(&named).unwrap(), None);
}

#[test]
fn a_link_is_written_without_empty_settings() {
    let yaml = serde_json::to_value(link("guide")).unwrap();
    assert_eq!(yaml, serde_json::json!({"type": "xmltv", "source": "guide", "priority": 0}));
}

#[test]
fn generated_source_prepare_refuses_disallowed_fields_before_trim_and_cache_parse() {
    let generated_source = || EpgSourceDto {
        source_type: EpgSourceTypeDto::Generated,
        t_name: Some("gen".to_owned()),
        t_generated: Some(crate::model::GeneratedEpgSourceDto::default()),
        ..EpgSourceDto::default()
    };

    let bad_cache = EpgSourceDto { cache_duration: Some("bad".to_owned()), ..generated_source() };
    let err = bad_cache.clone().prepare().unwrap_err().to_string();
    assert!(err.contains("are not possible for a generated EPG source"), "got: {err}");

    for mut invalid in [
        EpgSourceDto { url: "   ".to_owned(), ..generated_source() },
        EpgSourceDto { t_input: Some(String::new()), ..generated_source() },
        EpgSourceDto { cache_duration: Some("  ".to_owned()), ..generated_source() },
        EpgSourceDto { channel_id: Some(String::new()), ..generated_source() },
        EpgSourceDto { channel_title: Some(" ".to_owned()), ..generated_source() },
        EpgSourceDto { match_names: vec![String::new()], ..generated_source() },
        EpgSourceDto { ics: Some(IcsEpgSourceConfigDto::default()), ..generated_source() },
    ] {
        let err = invalid.prepare().unwrap_err().to_string();
        assert!(err.contains("are not possible for a generated EPG source"), "got: {err}");
    }

    // Existing XMLTV/ICS behaviour remains unchanged: whitespace-only optional fields are stripped.
    let mut xmltv = xmltv_source("  https://example.com/epg.xml  ");
    xmltv.channel_id = Some("  ".to_owned());
    xmltv.match_names = vec![String::new(), "  ".to_owned()];
    xmltv.cache_duration = Some("  ".to_owned());
    xmltv.prepare().expect("xmltv strips blank optional fields");
    assert_eq!(xmltv.url, "https://example.com/epg.xml");
    assert_eq!(xmltv.channel_id, None);
    assert_eq!(xmltv.match_names, Vec::<String>::new());
    assert_eq!(xmltv.cache_duration_seconds, None);
}
