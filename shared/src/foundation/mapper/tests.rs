use super::*;
use crate::{
    foundation::mapper::EvalResult::{Named, Undefined, Value},
    model::{
        PlaylistItem, PlaylistItemHeader, PlaylistItemType, SeriesStreamProperties, StreamProperties, TemplateValue,
        VideoStreamDetailProperties, VideoStreamProperties,
    },
    utils::Internable,
};
use regex::Regex;

#[test]
fn test_mapper_dsl_eval() {
    let dsl = r#"
            coast = @Caption ~ "(?i)\b(EAST|WEST)\b"
            quality = @Caption ~ "(?i)\b([FUSL]?HD|SD|4K|1080p|720p|3840p)\b"
            quality = uppercase(quality)
            quality = map quality {
                       "SHD" => "SD",
                       "LHD" => "HD",
                       "720p" => "HD",
                       "1080p" => "FHD",
                       "4K" => "UHD",
                       "3840p" => "UHD",
                        _ => quality,
            }
            coast_quality = match {
                (coast, quality) => concat(capitalize(coast), " ", uppercase(quality)),
                coast => concat(capitalize(coast), " HD"),
                quality => concat("East ", uppercase(quality)),
            }
            @Caption = concat("US: TNT", " ", coast_quality)
            @Group = "United States - Entertainment"
    "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    println!("Program: {mapper:?}");
    let mut channels: Vec<PlaylistItem> = vec![
        ("D", "HD"),
        ("A", "FHD"),
        ("Z", ""),
        ("K", "HD"),
        ("B", "HD"),
        ("A", "HD"),
        ("K", "SHD"),
        ("C", "LHD"),
        ("L", "FHD"),
        ("R", "UHD"),
        ("T", "SD"),
        ("A", "FHD"),
    ]
    .into_iter()
    .map(|(name, quality)| PlaylistItem {
        header: PlaylistItemHeader { title: format!("Chanel {name} [{quality}]").into(), ..Default::default() },
    })
    .collect::<Vec<PlaylistItem>>();

    for pli in &mut channels {
        let mut accessor = ValueAccessor { pli, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
        mapper.eval(&mut accessor, None);
        println!("Result: {pli:?}");
    }

    // ctx.fields.insert("Caption".to_string(), "US: TNT East LHD bubble".to_string());
    //
    // for stmt in &program.statements {
    //     //let res = stmt.eval(&mut ctx);
    //     println!("Statement Result: {:?}", res);
    // }
    //
    // println!("Result variable: {:?}", ctx.variables.get("result"));
    // assert_eq!(ctx.variables.get("result").unwrap(), "US: TNT East HD");
}

#[test]
fn test_complex() {
    let script = r#"
        print("LOCAL")
            coast = @Caption ~ "!COAST!"
            quality = uppercase(@Caption ~ "!QUALITY!")

            quality = map quality {
              "SHD" | "SD"           => "SD",
              "LHD" | "720P" | "HD"  => "HD",
              "FHD" | "1080P"        => "FHD",
              "UHD" | "4K" | "3840P" => "UHD",
              _ => quality,
            }

            coast_quality = match {
                (coast, quality) => concat(capitalize(coast), " ", uppercase(quality)),
                quality => uppercase(quality),
                _ => "HD",
            }

            network = uppercase(first(@Caption ~ "(?i)\b(CBS|NBC|FOX|ABC|PBS|CW|UNIVISION)\b"))
            station = map network {
              "CBS" => @Caption ~ "(?i)\b(WINK|WFOR)\b",
              "NBC" => @Caption ~ "(?i)\b(WBBH|WTVJ)\b",
              "FOX" => @Caption ~ "(?i)\b(WFTX|WSVM)\b",
              "ABC" => @Caption ~ "(?i)\b(WZVN|WPLG)\b",
              "PBS" => @Caption ~ "(?i)\b(WGCU|WPBT)\b",
              "CW" => @Caption ~ "(?i)\b(WINK|WSFL)\b",
              "UNIVISION" => @Caption ~ "(?i)\b(WUVF|WLTV)\b",
              _ => null,
            }

            match {
              station => {
                station = uppercase(station)
                @Caption = map station {
                  "WINK" => concat("!US_CBS_FM_PREFIX!", " ", coast_quality),
                  "WBBH" => concat("!US_NBC_FM_PREFIX!", " ", coast_quality),
                  "WFTX" => concat("!US_FOX_FM_PREFIX!", " ", coast_quality),
                  "WZVN" => concat("!US_ABC_FM_PREFIX!", " ", coast_quality),
                  "WGCU" => concat("!US_PBS_FM_PREFIX!", " ", coast_quality),
                  "WUVF" => concat("!US_UNIVISION_FM_PREFIX!", " ", coast_quality),

                  "WFOR" => concat("!US_CBS_MIA_PREFIX!", " ", coast_quality),
                  "WTVJ" => concat("!US_NBC_MIA_PREFIX!", " ", coast_quality),
                  "WSVM" => concat("!US_FOX_MIA_PREFIX!", " ", coast_quality),
                  "WPLG" => concat("!US_ABC_MIA_PREFIX!", " ", coast_quality),
                  "WPBT" => concat("!US_PBS_MIA_PREFIX!", " ", coast_quality),
                  "WSFL" => concat("!US_CW_MIA_PREFIX!", " ", coast_quality),
                  "WLTV" => concat("!US_UNIVISION_MIA_PREFIX!", " ", coast_quality),

                  _ => concat(network, " ", station, " ", coast_quality),
                }

                @Group = concat("🇺🇸 > USA - ", network, " Locals")
              }
            }
        "#;
    let mapper = MapperScript::parse(script, None).expect("Parsing failed");
    println!("Program: {mapper:?}");
}

#[test]
fn test_mapper_format() {
    let dsl = r#"
            @Name = pad(1000, 10, 0);
            @Title = format("Channel {} is {}", 12, "live");
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channels: Vec<PlaylistItem> = vec![("D", "HD")]
        .into_iter()
        .map(|(name, quality)| PlaylistItem {
            header: PlaylistItemHeader { title: format!("Chanel {name} [{quality}]").into(), ..Default::default() },
        })
        .collect::<Vec<PlaylistItem>>();

    for pli in &mut channels {
        let mut accessor = ValueAccessor { pli, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
        mapper.eval(&mut accessor, None);
        assert_eq!(accessor.pli.header.title.as_ref(), "Channel 12 is live");
    }
}

#[test]
fn test_mapper_pad_with_undefined_arguments() {
    // A parameter that evaluated to undefined must keep its slot instead of pulling the later arguments forward.
    let dsl = r#"
            part = @Caption ~ "(?P<part>zzz)"
            @Title = pad(part, 10, "-")
            @Name = pad("abc", part, "-")
            @Group = pad("abc", 6, part, "^")
            @Logo = pad("abc", 6, "*", "^")
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            title: "keep".into(),
            name: "keep".into(),
            group: "keep".into(),
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = mapper.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics.len(), 0);
    assert_eq!(accessor.pli.header.title.as_ref(), "keep");
    assert_eq!(accessor.pli.header.name.as_ref(), "keep");
    assert_eq!(accessor.pli.header.group.as_ref(), "keep");
    // A complete argument list still pads, with the align argument in the fourth position.
    assert_eq!(accessor.pli.header.logo.as_ref(), "*abc**");
}

#[test]
fn test_mapper_replace_and_format_keep_argument_positions() {
    // Replace and Format address their parameters by position, so an undefined argument must not slide the following
    // arguments into earlier slots.
    let dsl = r#"
            part = @Caption ~ "(?P<part>zzz)"
            @Title = replace("abc", "b", "X")
            @Name = replace(part, "abc", "X")
            @Group = format("{} {}", part, "B")
            @Logo = format("{}{}", part, "B")
            @logo_small = replace("abc", part, "X")
            @url = replace("abc", "b", part)
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut item = PlaylistItem {
        header: PlaylistItemHeader {
            title: "keep".into(),
            name: "keep".into(),
            group: "keep".into(),
            logo: "keep".into(),
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = mapper.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics.len(), 0);
    assert_eq!(accessor.pli.header.title.as_ref(), "aXc");
    assert_eq!(accessor.pli.header.name.as_ref(), "keep");
    assert_eq!(accessor.pli.header.group.as_ref(), "{} B");
    assert_eq!(accessor.pli.header.logo.as_ref(), "{}B");
    // A missing pattern or replacement leaves the text unchanged, as documented.
    assert_eq!(accessor.pli.header.logo_small.as_ref(), "abc");
    assert_eq!(accessor.pli.header.url.as_ref(), "abc");
}

#[test]
fn capitalize_only_touches_the_first_character_while_title_case_covers_every_word() {
    let dsl = r#"
            @Name = capitalize("us: tnt hd")
            @Title = title_case("us: tnt hd")
            @Group = title_case(concat("live ", "from ", "new york"))
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.name.as_ref(), "Us: tnt hd");
    assert_eq!(accessor.pli.header.title.as_ref(), "Us: Tnt Hd");
    assert_eq!(accessor.pli.header.group.as_ref(), "Live From New York");
}

#[test]
fn title_case_keeps_listed_acronyms_in_capitals() {
    let dsl = r#"
            @Name = title_case("example channel name hd")
            @Title = title_case("example channel name hd", ["HD", "FHD", "UK"])
            @Group = title_case("uk fhd sports", ["UK", "FHD"])
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.name.as_ref(), "Example Channel Name Hd");
    assert_eq!(accessor.pli.header.title.as_ref(), "Example Channel Name HD");
    assert_eq!(accessor.pli.header.group.as_ref(), "UK FHD Sports");
}

#[test]
fn title_case_keeps_options_in_their_original_position() {
    let dsl = r#"
            @Name = title_case(first(@Title ~ "(\d+)"), ["HD"])
            @Title = title_case("example hd", ["HD"])
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert!(accessor.pli.header.name.is_empty(), "options must not become the text argument");
    assert_eq!(accessor.pli.header.title.as_ref(), "Example HD");
}

#[test]
fn title_case_rejects_invalid_arguments() {
    let error =
        MapperScript::parse(r#"@Name = title_case("a", "b")"#, None).expect_err("argument type must be validated");
    assert!(error.to_string().contains("array of strings"), "unexpected error: {error}");

    let error =
        MapperScript::parse(r#"@Name = title_case("a", ["HD"], "b")"#, None).expect_err("arity must be validated");
    assert!(error.to_string().contains("title_case"), "unexpected error: {error}");
}

#[test]
fn test_mapper_slug_normalize_spaces_deunicode_coalesce() {
    let dsl = r#"
            @Name = slug("Österreich: ORF 1 HD!")
            @Title = normalize_spaces("  Sky   Sport   1   HD  ")
            @Group = deunicode("München TV - Canal+ Séries")
            @URL = coalesce("", "   ", "http://stream.m3u8", "Fallback")
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.name.as_ref(), "osterreich-orf-1-hd");
    assert_eq!(accessor.pli.header.title.as_ref(), "Sky Sport 1 HD");
    assert_eq!(accessor.pli.header.group.as_ref(), "Munchen TV - Canal+ Series");
    assert_eq!(accessor.pli.header.url.as_ref(), "http://stream.m3u8");
}

#[test]
fn test_mapper_coalesce_fallback_on_empty_fields() {
    let dsl = r#"
            @Logo = coalesce(@Logo, @Logo_Small, "https://example.com/default.png")
            @Title = coalesce(@Title, "Fallback Title")
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem {
        header: PlaylistItemHeader {
            logo_small: "https://example.com/small.png".intern(),
            ..PlaylistItemHeader::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.logo.as_ref(), "https://example.com/small.png");
    assert_eq!(accessor.pli.header.title.as_ref(), "Fallback Title");
}

#[test]
fn coalesce_stops_at_the_first_usable_argument() {
    let dsl = r#"
            @Name = coalesce("first", number("not a number"))
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = mapper.eval(&mut accessor, None);

    assert!(outcome.diagnostics.is_empty(), "unexpected diagnostics: {:?}", outcome.diagnostics);
    assert_eq!(accessor.pli.header.name.as_ref(), "first");
}

#[test]
fn coalesce_propagates_failure_of_a_reached_argument() {
    let dsl = r#"
            @Name = coalesce("", number("not a number"))
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = mapper.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics.len(), 1, "unexpected diagnostics: {:?}", outcome.diagnostics);
    assert!(accessor.pli.header.name.is_empty());
}

#[test]
fn coalesce_skips_empty_named_lists() {
    let dsl = r#"
            @Name = coalesce([], "fallback")
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.name.as_ref(), "fallback");
}

#[test]
fn single_arg_functions_reject_more_than_one_argument() {
    for func in ["slug", "normalize_spaces", "deunicode"] {
        let script = format!(r#"@Name = {func}("a", "b")"#);
        let error = MapperScript::parse(&script, None).expect_err("arity must be validated");
        assert!(error.to_string().contains(func), "unexpected error for {func}: {error}");
    }
}

#[test]
fn regex_identifier_ascii_normalization_preserves_map_selection() {
    let dsl = r#"
            source = @Name
            capture = source ~ "(Cinema)"
            @Group = map capture {
                "Cinema" => "matched",
                _ => "missed",
            }
        "#;
    let mapper = MapperScript::parse(dsl, None).expect("mapper should parse");
    let mut channel = PlaylistItem { header: PlaylistItemHeader { name: "Cinéma".intern(), ..Default::default() } };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: true, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.group.as_ref(), "matched");
}

#[test]
fn regex_evaluation_keeps_all_groups_from_only_the_first_match() -> Result<(), Box<dyn std::error::Error>> {
    let regex = Regex::new(r"(?P<one>[A-Z])([A-Z])(?P<three>[A-Z])([A-Z])(?P<five>[A-Z])([A-Z])")?;

    let Named(values) = eval_regex("ABCDEFUVWXYZ", &regex, false) else {
        return Err("regex captures should produce a named result".into());
    };

    assert_eq!(
        values,
        [
            ("1", "A"),
            ("2", "B"),
            ("3", "C"),
            ("4", "D"),
            ("5", "E"),
            ("6", "F"),
            ("one", "A"),
            ("three", "C"),
            ("five", "E"),
        ]
        .map(|(key, value)| (key.to_string(), value.to_string()))
    );
    Ok(())
}

#[test]
fn regex_capture_groups_are_available_by_index_and_name() -> Result<(), Box<dyn std::error::Error>> {
    let dsl = r#"
            captures = @Name ~ "(?P<one>[A-Z])([A-Z])(?P<three>[A-Z])([A-Z])(?P<five>[A-Z])([A-Z])"
            @Title = concat(captures.1, captures.2, captures.3, captures.4, captures.5, captures.6)
            @Group = concat(captures.one, captures.three, captures.five)
        "#;
    let mapper = MapperScript::parse(dsl, None)?;
    let mut channel = PlaylistItem { header: PlaylistItemHeader { name: "ABCDEF".intern(), ..Default::default() } };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.title.as_ref(), "ABCDEF");
    assert_eq!(accessor.pli.header.group.as_ref(), "ACE");
    Ok(())
}

#[test]
fn single_regex_capture_is_available_as_scalar_and_by_index() -> Result<(), Box<dyn std::error::Error>> {
    let dsl = r#"
            capture = @Name ~ "([A-Z]+)"
            @Group = map capture.1 {
                "ABC" => concat(capture, ":", capture.1),
                _ => "missed",
            }
        "#;
    let mapper = MapperScript::parse(dsl, None)?;
    let mut channel = PlaylistItem { header: PlaylistItemHeader { name: "ABC".intern(), ..Default::default() } };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.group.as_ref(), "ABC:ABC");
    Ok(())
}

#[test]
fn read_only_fields_work_in_direct_regex_and_map_expressions() -> Result<(), Box<dyn std::error::Error>> {
    let dsl = r#"
            input_match = @Input ~ "(source)"
            type_match = @Type ~ "(live)"
            @Title = concat(@Input, ":", @Type, ":", input_match, ":", type_match)
            @Group = map @Input {
                "source" => "input-map",
                _ => "missed",
            }
            @Name = map @Type {
                "live" => concat(@Group, ":type-map"),
                _ => "missed",
            }
        "#;
    let mapper = MapperScript::parse(dsl, None)?;
    let mut channel = PlaylistItem {
        header: PlaylistItemHeader {
            input_name: "source".intern(),
            item_type: PlaylistItemType::Live,
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.title.as_ref(), "source:live:source:live");
    assert_eq!(accessor.pli.header.group.as_ref(), "input-map");
    assert_eq!(accessor.pli.header.name.as_ref(), "input-map:type-map");
    Ok(())
}

#[test]
fn read_only_field_assignments_are_rejected() {
    for script in [
        r#"@Input = "changed""#,
        r#"@Type = "movie""#,
        r#"@year = "1""#,
        r#"@Year = "2024""#,
        r#"@rating = "8.5""#,
        r#"@Rating = "8.5""#,
        r#"@votes = "100""#,
        r#"@Votes = "100""#,
    ] {
        assert!(MapperScript::parse(script, None).is_err(), "expected error for {script}");
    }
    assert!(MapperScript::parse(r#"@Group = "changed""#, None).is_ok());
}

#[test]
fn read_only_metadata_fields_year_rating_votes_eval_and_reject_set() {
    use crate::model::{FieldGet, FieldSet, HeaderField};

    let dsl = r#"
        @Title = concat(@Title, " [", coalesce(@year, "n/a"), "|", coalesce(@rating, "n/a"), "|", coalesce(@votes, "n/a"), "]")
    "#;
    let mapper = MapperScript::parse(dsl, None).expect("mapper should parse");

    let mut video = PlaylistItem {
        header: PlaylistItemHeader {
            title: "Inception".intern(),
            item_type: PlaylistItemType::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                effective_rating: Some(8.8),
                imdb_votes: Some(2_500_000),
                details: Some(VideoStreamDetailProperties {
                    release_date: Some("2010-07-16".intern()),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    assert_eq!(video.header.get(HeaderField::Year).map(|v| v.to_arc()).as_deref(), Some("2010"));
    assert_eq!(video.header.get(HeaderField::Rating).map(|v| v.to_arc()).as_deref(), Some("8.8"));
    assert_eq!(video.header.get(HeaderField::Votes).map(|v| v.to_arc()).as_deref(), Some("2500000"));
    assert!(!video.header.set(HeaderField::Year, "2020"));
    assert!(!video.header.set(HeaderField::Rating, "9.0"));
    assert!(!video.header.set(HeaderField::Votes, "10"));

    let mut accessor =
        ValueAccessor { pli: &mut video, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.pli.header.title.as_ref(), "Inception [2010|8.8|2500000]");

    let mut series = PlaylistItem {
        header: PlaylistItemHeader {
            title: "Dark".intern(),
            item_type: PlaylistItemType::SeriesInfo,
            additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                effective_rating: Some(9.0),
                imdb_votes: Some(450_000),
                release_date: Some("01.12.2017".intern()),
                ..SeriesStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    let mut series_accessor =
        ValueAccessor { pli: &mut series, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut series_accessor, None);
    assert_eq!(series_accessor.pli.header.title.as_ref(), "Dark [2017|9|450000]");

    let mut live = PlaylistItem {
        header: PlaylistItemHeader {
            title: "News Live".intern(),
            item_type: PlaylistItemType::Live,
            additional_properties: Some(StreamProperties::Live(Box::default())),
            ..Default::default()
        },
    };
    let mut live_accessor =
        ValueAccessor { pli: &mut live, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut live_accessor, None);
    assert_eq!(live_accessor.pli.header.title.as_ref(), "News Live [n/a|n/a|n/a]");

    let mut malformed = PlaylistItem {
        header: PlaylistItemHeader {
            title: "Broken Date".intern(),
            item_type: PlaylistItemType::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                details: Some(VideoStreamDetailProperties {
                    release_date: Some("1600-01-01".intern()),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    let mut malformed_accessor =
        ValueAccessor { pli: &mut malformed, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut malformed_accessor, None);
    assert_eq!(malformed_accessor.pli.header.title.as_ref(), "Broken Date [n/a|n/a|n/a]");
}

#[test]
fn catchup_field_reads_window_and_limits_or_switches_off() {
    use crate::model::{CatchupProperties, FieldGet, FieldSet, HeaderField, LiveStreamProperties};

    fn live_item(tv_archive: Option<i32>, tv_archive_duration: Option<i32>, days: Option<&str>) -> PlaylistItemHeader {
        PlaylistItemHeader {
            title: "News".intern(),
            item_type: PlaylistItemType::Live,
            additional_properties: Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                tv_archive,
                tv_archive_duration,
                catchup: days.map(|days| CatchupProperties {
                    mode: Some("append".intern()),
                    days: Some(days.intern()),
                    ..CatchupProperties::default()
                }),
                ..LiveStreamProperties::default()
            }))),
            ..Default::default()
        }
    }

    fn live_props(header: &PlaylistItemHeader) -> &LiveStreamProperties {
        match header.additional_properties.as_ref() {
            Some(StreamProperties::Live(live)) => live,
            other => panic!("expected live properties, got {other:?}"),
        }
    }

    fn catchup_days(header: &PlaylistItemHeader) -> Option<&str> {
        live_props(header).catchup.as_ref().and_then(|catchup| catchup.days.as_deref())
    }

    assert_eq!(HeaderField::parse("catchup"), Some(HeaderField::Catchup));
    assert_eq!(HeaderField::parse("CATCHUP"), Some(HeaderField::Catchup));
    assert_eq!(HeaderField::Catchup.as_str(), "catchup");

    // Read: archive duration for Xtream items, catch-up days for M3U items, else 0.
    let xtream = live_item(Some(1), Some(7), Some("7"));
    assert_eq!(xtream.get(HeaderField::Catchup).map(|v| v.to_arc()).as_deref(), Some("7"));
    let m3u = live_item(None, None, Some("3"));
    assert_eq!(m3u.get(HeaderField::Catchup).map(|v| v.to_arc()).as_deref(), Some("3"));
    let plain = live_item(Some(1), None, None);
    assert_eq!(plain.get(HeaderField::Catchup).map(|v| v.to_arc()).as_deref(), Some("0"));
    let no_catchup = live_item(None, None, None);
    assert_eq!(no_catchup.get(HeaderField::Catchup).map(|v| v.to_arc()).as_deref(), Some("0"));

    assert!(!live_props(&xtream).is_catchup_switched_off());

    // Write "0" switches catch-up off completely.
    let mut off = live_item(Some(1), Some(7), Some("7"));
    assert!(off.set(HeaderField::Catchup, "0"));
    assert!(live_props(&off).is_catchup_switched_off());
    assert!(live_props(&off).catchup_disabled);
    assert_eq!(live_props(&off).tv_archive, Some(0));
    assert_eq!(live_props(&off).tv_archive_duration, Some(0));
    assert_eq!(live_props(&off).catchup, None);
    assert_eq!(off.get(HeaderField::Catchup).map(|v| v.to_arc()).as_deref(), Some("0"));

    // A positive value only limits the window.
    let mut below = live_item(Some(1), Some(7), Some("7"));
    assert!(below.set(HeaderField::Catchup, "3"));
    assert_eq!(live_props(&below).tv_archive, Some(1));
    assert_eq!(live_props(&below).tv_archive_duration, Some(3));
    assert_eq!(catchup_days(&below), Some("3"));
    assert!(!live_props(&below).catchup_disabled);

    let mut above = live_item(Some(1), Some(7), Some("7"));
    assert!(above.set(HeaderField::Catchup, "10"));
    assert_eq!(live_props(&above).tv_archive_duration, Some(7));
    assert_eq!(catchup_days(&above), Some("7"));

    let mut m3u_limited = live_item(None, None, Some("3"));
    assert!(m3u_limited.set(HeaderField::Catchup, "5"));
    assert_eq!(live_props(&m3u_limited).tv_archive, Some(1));
    assert_eq!(live_props(&m3u_limited).tv_archive_duration, Some(3));
    assert_eq!(catchup_days(&m3u_limited), Some("3"));

    // Unknown current window: the requested limit becomes the window.
    let mut unknown = live_item(Some(1), None, None);
    assert!(unknown.set(HeaderField::Catchup, "2"));
    assert_eq!(live_props(&unknown).tv_archive, Some(1));
    assert_eq!(live_props(&unknown).tv_archive_duration, Some(2));
    assert_eq!(live_props(&unknown).catchup, None);

    // No catch-up on the provider side: a positive limit changes nothing.
    let mut none = live_item(None, None, None);
    assert!(!none.set(HeaderField::Catchup, "3"));
    assert_eq!(live_props(&none).tv_archive, None);
    assert_eq!(live_props(&none).tv_archive_duration, None);
    assert_eq!(live_props(&none).catchup, None);
    assert!(none.set(HeaderField::Catchup, "0"));
    assert_eq!(live_props(&none).tv_archive, Some(0));

    // Invalid values are refused without changes.
    let mut invalid = live_item(Some(1), Some(7), Some("7"));
    for value in ["abc", "-1", "1.5", ""] {
        assert!(!invalid.set(HeaderField::Catchup, value), "{value:?} must be refused");
    }
    assert_eq!(live_props(&invalid).tv_archive_duration, Some(7));
    assert_eq!(catchup_days(&invalid), Some("7"));

    // Non-live items neither read nor write catch-up.
    let mut video = PlaylistItemHeader {
        title: "Movie".intern(),
        item_type: PlaylistItemType::Video,
        additional_properties: Some(StreamProperties::Video(Box::default())),
        ..Default::default()
    };
    assert_eq!(video.get(HeaderField::Catchup).map(|v| v.to_arc()), None);
    assert!(!video.set(HeaderField::Catchup, "0"));
    assert!(!video.set(HeaderField::Catchup, "3"));

    // The DSL grammar accepts reading and writing @catchup.
    let switch_off = MapperScript::parse(r#"@catchup = "0""#, None).expect("mapper should parse @catchup assignment");
    let mut channel = PlaylistItem { header: live_item(Some(1), Some(7), Some("7")) };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    let outcome = switch_off.eval(&mut accessor, None);
    assert_eq!(outcome.diagnostics.len(), 0, "unexpected diagnostics: {:?}", outcome.diagnostics);
    assert_eq!(accessor.changed_fields, vec!["catchup".to_string()]);
    assert_eq!(live_props(&accessor.pli.header).tv_archive, Some(0));
    assert_eq!(live_props(&accessor.pli.header).catchup, None);

    let read_script = MapperScript::parse(r#"@Title = concat(@Title, " [", coalesce(@catchup, "n/a"), "]")"#, None)
        .expect("mapper should parse @catchup read");
    let mut live_channel = PlaylistItem { header: live_item(Some(1), Some(7), Some("7")) };
    let mut live_accessor =
        ValueAccessor { pli: &mut live_channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    read_script.eval(&mut live_accessor, None);
    assert_eq!(live_accessor.pli.header.title.as_ref(), "News [7]");

    let mut video_channel = PlaylistItem { header: video };
    let mut video_accessor =
        ValueAccessor { pli: &mut video_channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    read_script.eval(&mut video_accessor, None);
    assert_eq!(video_accessor.pli.header.title.as_ref(), "Movie [n/a]");
}

#[test]
fn append_release_year_to_title_only_when_present_and_missing_at_end() {
    let dsl = r#"
        has_year = @Title ~ "(\(\d{4}\)|\b\d{4})$"
        year = @year
        match {
            has_year => null,
            year => @Title = concat(@Title, " (", year, ")"),
        }
    "#;
    let mapper = MapperScript::parse(dsl, None).expect("mapper should parse");

    let run = |title: &str, release_date: Option<&str>| {
        let mut item = PlaylistItem {
            header: PlaylistItemHeader {
                title: title.intern(),
                item_type: PlaylistItemType::Video,
                additional_properties: release_date.map(|date| {
                    StreamProperties::Video(Box::new(VideoStreamProperties {
                        details: Some(VideoStreamDetailProperties {
                            release_date: Some(date.intern()),
                            ..VideoStreamDetailProperties::default()
                        }),
                        ..VideoStreamProperties::default()
                    }))
                }),
                ..Default::default()
            },
        };
        let mut accessor =
            ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
        let outcome = mapper.eval(&mut accessor, None);
        assert_eq!(outcome.diagnostics.len(), 0, "unexpected diagnostics: {:?}", outcome.diagnostics);
        item.header.title
    };

    assert_eq!(run("Dune", Some("2024-05-01")).as_ref(), "Dune (2024)");
    assert_eq!(run("Dune (2024)", Some("2024-05-01")).as_ref(), "Dune (2024)");
    assert_eq!(run("Dune 2024", Some("2024-05-01")).as_ref(), "Dune 2024");
    assert_eq!(run("Dune", None).as_ref(), "Dune");
    assert_eq!(run("Dune", Some("12345")).as_ref(), "Dune");
}

#[test]
fn template_lookup_keeps_last_duplicate_value() {
    let dsl = r#"@Group = template("label")"#;
    let templates = vec![
        PatternTemplate {
            name: "label".to_string(),
            value: TemplateValue::Single("first".to_string()),
            placeholder: "!label!".to_string(),
        },
        PatternTemplate {
            name: "label".to_string(),
            value: TemplateValue::Single("second".to_string()),
            placeholder: "!label!".to_string(),
        },
    ];
    let mapper = MapperScript::parse(dsl, Some(&templates)).expect("mapper should parse");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    mapper.eval(&mut accessor, Some(&templates));

    assert_eq!(accessor.pli.header.group.as_ref(), "second");
}

#[test]
fn test_mapper_add_favourite() {
    use crate::model::PlaylistItemType;
    let dsl = r#"
            add_favourite("My Favs");
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");

    // Test with Video (should work)
    let mut video = PlaylistItem {
        header: PlaylistItemHeader {
            name: "Movie 1".to_string().into(),
            item_type: PlaylistItemType::Video,
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut video, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.virtual_items.len(), 1);
    assert_eq!(&*accessor.virtual_items[0].1.header.group, "My Favs");

    // Test with SeriesInfo (should work)
    let mut series_info = PlaylistItem {
        header: PlaylistItemHeader {
            name: "Series 1".to_string().into(),
            item_type: PlaylistItemType::SeriesInfo,
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut series_info, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.virtual_items.len(), 1);

    // Test with Series episode (should NOT work)
    let mut episode = PlaylistItem {
        header: PlaylistItemHeader {
            name: "Episode 1".to_string().into(),
            item_type: PlaylistItemType::Series,
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut episode, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.virtual_items.len(), 0);
}

#[test]
fn test_mapper_split_loop() {
    use crate::model::PlaylistItemType;
    let dsl = r#"
            genres = split(@Genre, ",")
            print(genres)
            genres.for_each((_, gen) => {
                    add_favourite(concat("Genre - ", gen))
                })
        "#;

    let mapper = MapperScript::parse(dsl, None).expect("Parsing failed");

    // Test with Video (should work)
    let mut video = PlaylistItem {
        header: PlaylistItemHeader {
            name: "Movie 1".to_string().into(),
            item_type: PlaylistItemType::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                details: Some(VideoStreamDetailProperties {
                    genre: Some("A, B, C".intern()),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut video, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.virtual_items.len(), 3);
    assert_eq!(&*accessor.virtual_items[0].1.header.group, "Genre - A");
    assert_eq!(&*accessor.virtual_items[1].1.header.group, "Genre - B");
    assert_eq!(&*accessor.virtual_items[2].1.header.group, "Genre - C");

    // Test with SeriesInfo (should work)
    let mut series_info = PlaylistItem {
        header: PlaylistItemHeader {
            name: "Series 1".to_string().into(),
            item_type: PlaylistItemType::SeriesInfo,
            additional_properties: Some(StreamProperties::Series(Box::new(SeriesStreamProperties {
                genre: Some("A, B, C".intern()),
                ..SeriesStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut series_info, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.virtual_items.len(), 3);
}

#[test]
fn for_each_restores_existing_loop_variables() {
    let expressions = vec![
        Expression::Identifier("value".to_string()),
        Expression::ForEachBlock {
            key: ForEachKey::Identifier("items".to_string()),
            expr: ForEachExpr {
                key_var: Some("key".to_string()),
                value_var: Some("value".to_string()),
                expression: ExprId(0),
            },
        },
    ];
    let mut ctx = MapperContext::new(&expressions, None);
    ctx.set_var("items", Named(vec![("first".to_string(), "current".to_string())]));
    ctx.set_var("value", Value("outer".to_string()));
    let mut item = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    ExprId(1).eval(&mut ctx, &mut accessor);

    assert!(matches!(ctx.get_var("value"), Value(value) if value == "outer"));
    assert!(matches!(ctx.get_var("key"), Undefined));
}

#[test]
fn eval_reports_changes_and_statement_failures() {
    let mapper = MapperScript::parse(
        r#"
                @Group = "News"
                capture = @Name ~ "(?P<known>BBC)"
                @Title = capture.missing
            "#,
        None,
    )
    .expect("script should parse");
    let mut item = PlaylistItem { header: PlaylistItemHeader { name: "BBC One".intern(), ..Default::default() } };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = mapper.eval(&mut accessor, None);

    assert_eq!(outcome.changed_fields, ["Group"]);
    assert_eq!(outcome.emitted_items, 0);
    assert_eq!(outcome.diagnostics.len(), 1);
    assert_eq!(outcome.diagnostics[0].statement, 2);
    assert!(outcome.diagnostics[0].message.contains("has no field missing"));
}

#[test]
fn failover_group_assignment_and_empty_string_set_header_field() {
    let script = r#"@failover_group = "BackupGroup""#;
    let mapper = MapperScript::parse(script, None).expect("script should parse");
    let mut item = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.pli.header.failover_group.as_deref(), Some("BackupGroup"));

    let script_empty = r#"@failover_group = """#;
    let mapper_empty = MapperScript::parse(script_empty, None).expect("empty assignment should parse");
    let mut item_empty =
        PlaylistItem { header: PlaylistItemHeader { failover_group: Some("Previous".intern()), ..Default::default() } };
    let mut accessor_empty =
        ValueAccessor { pli: &mut item_empty, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper_empty.eval(&mut accessor_empty, None);
    assert_eq!(accessor_empty.pli.header.failover_group.as_deref(), Some(""));
}

#[test]
fn failover_group_can_be_read_in_expressions_and_conditions() {
    let script = r#"
        @failover_group = "News"
        @Title = concat(@failover_group, " HD")
        is_news = @failover_group ~ "(?i)news"
        mapped = map @failover_group {
            "News" => "News Channels",
            _ => "Other",
        }
        @Group = mapped
    "#;
    let mapper = MapperScript::parse(script, None).expect("script should parse");
    let mut item = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    mapper.eval(&mut accessor, None);
    assert_eq!(accessor.pli.header.failover_group.as_deref(), Some("News"));
    assert_eq!(accessor.pli.header.title.as_ref(), "News HD");
    assert_eq!(accessor.pli.header.group.as_ref(), "News Channels");
}

#[test]
fn script_mixing_failover_group_with_other_assignments_keeps_all_statements() {
    let script = r#"
        @Name = "Channel 1"
        @failover_group = "MainGroup"
        @Group = "Entertainment"
        @Title = "Channel 1 HD"
    "#;
    let mapper = MapperScript::parse(script, None).expect("script should parse");
    assert_eq!(mapper.statements.len(), 4);

    let mut item = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut item, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    let outcome = mapper.eval(&mut accessor, None);

    assert_eq!(accessor.pli.header.name.as_ref(), "Channel 1");
    assert_eq!(accessor.pli.header.failover_group.as_deref(), Some("MainGroup"));
    assert_eq!(accessor.pli.header.group.as_ref(), "Entertainment");
    assert_eq!(accessor.pli.header.title.as_ref(), "Channel 1 HD");
    assert_eq!(outcome.changed_fields.len(), 4);
    assert_eq!(outcome.diagnostics.len(), 0);
}

#[test]
fn read_write_field_order_does_not_shadow_existing_fields() {
    let fields = [
        ("failover_group", "fg1"),
        ("name", "n1"),
        ("title", "t1"),
        ("caption", "c1"),
        ("group", "g1"),
        ("id", "i1"),
        ("chno", "10"),
        ("logo_small", "ls1"),
        ("logo", "l1"),
        ("parent_code", "pc1"),
        ("audio_track", "at1"),
        ("time_shift", "ts1"),
        ("rec", "r1"),
        ("url", "http://example.com/stream"),
        ("epg_channel_id", "ec1"),
        ("epg_id", "ei1"),
        ("genre", "ge1"),
    ];

    for (field, val) in fields {
        let script = format!(r#"@{field} = "{val}""#);
        assert!(MapperScript::parse(&script, None).is_ok(), "failed to parse @{field}");
    }
}

fn typed_position(position: &MapperParsePosition) -> (usize, usize) {
    match position {
        MapperParsePosition::Typed(pos) => (pos.line, pos.column),
        MapperParsePosition::Unknown => panic!("expected a typed position"),
    }
}

#[test]
fn parse_detailed_reports_position_on_first_line() {
    let (_, position) = MapperScript::parse_detailed("@Name =", None).expect_err("incomplete assignment");
    assert_eq!(typed_position(&position), (1, 8));
}

#[test]
fn parse_detailed_reports_position_on_a_later_line() {
    let script = "@Name = \"a\"\n@Group =";
    let (_, position) = MapperScript::parse_detailed(script, None).expect_err("incomplete second assignment");
    assert_eq!(typed_position(&position), (2, 9));
}

#[test]
fn parse_detailed_reports_position_at_end_of_text() {
    let script = "@Name = \"a\"\n@Group = \"b\"\n@Title =";
    let (_, position) = MapperScript::parse_detailed(script, None).expect_err("incomplete last assignment");
    assert_eq!(typed_position(&position), (3, 9));
}

#[test]
fn parse_detailed_semantic_errors_have_no_typed_position() {
    let (error, position) = MapperScript::parse_detailed("value = missing", None).expect_err("unknown identifier");
    assert_eq!(position, MapperParsePosition::Unknown);
    assert!(error.to_string().contains("unknown"), "unexpected message: {error}");
}

#[test]
fn parse_detailed_keeps_position_before_template_expansion() {
    let templates = vec![PatternTemplate {
        name: "GROUP".to_string(),
        value: TemplateValue::Single("\"News\"".to_string()),
        placeholder: "!GROUP!".to_string(),
    }];
    // The error is on the line before the placeholder line, so expansion cannot move it.
    let script = "@Name =\n@Group = !GROUP!";
    let (_, position) =
        MapperScript::parse_detailed(script, Some(&templates)).expect_err("incomplete first assignment");
    assert_eq!(typed_position(&position), (1, 8));
}

#[test]
fn parse_detailed_reports_no_typed_position_inside_expanded_text() {
    let templates = vec![PatternTemplate {
        name: "GROUP".to_string(),
        value: TemplateValue::Single("\"News\"".to_string()),
        placeholder: "!GROUP!".to_string(),
    }];
    // The placeholder expands to a quoted string, so the bare placeholder parses; the
    // trailing incomplete assignment stays an error, but past the expansion its column
    // in the typed text is not the column in the expanded text.
    let script = "@Group = !GROUP!\n@Name =";
    let (_, position) =
        MapperScript::parse_detailed(script, Some(&templates)).expect_err("incomplete second assignment");
    assert_eq!(position, MapperParsePosition::Unknown);
}

#[test]
fn parse_detailed_keeps_position_after_a_literal_bang_before_a_placeholder() {
    let templates = vec![PatternTemplate {
        name: "GROUP".to_string(),
        value: TemplateValue::Single("\"News\"".to_string()),
        placeholder: "!GROUP!".to_string(),
    }];
    let script = "@Name = \"!\"; @Group = ]; @Title = !GROUP!";
    let (_, position) =
        MapperScript::parse_detailed(script, Some(&templates)).expect_err("bad bracket before placeholder");
    assert_eq!(typed_position(&position), (1, 23));
}

#[test]
fn parse_detailed_parses_expanded_templates_like_the_backend() {
    let templates = vec![PatternTemplate {
        name: "GROUP".to_string(),
        value: TemplateValue::Single("\"News\"".to_string()),
        placeholder: "!GROUP!".to_string(),
    }];
    let script = MapperScript::parse_detailed("@Group = !GROUP!", Some(&templates)).expect("expanded script parses");
    let mut channel = PlaylistItem { header: PlaylistItemHeader::default() };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
    script.eval(&mut accessor, Some(&templates));
    assert_eq!(accessor.pli.header.group.as_ref(), "News");
}

#[test]
fn script_functions_never_build_huge_texts() {
    let name_after = |script: &str| {
        let script = MapperScript::parse(script, None).expect("script parses");
        let mut channel = PlaylistItem { header: PlaylistItemHeader { name: "kept".into(), ..Default::default() } };
        let mut accessor =
            ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };
        script.eval(&mut accessor, None);
        channel.header.name
    };
    assert_eq!(name_after(r#"@Name = pad("x", 1000000000000, " ")"#).as_ref(), "kept");
    assert_eq!(name_after(r#"@Name = pad("x", 4, "0")"#).as_ref(), "000x");

    let doubled = format!("a = \"xx\"\n{}@Name = a", "a = concat(a, a)\n".repeat(40));
    assert_eq!(name_after(&doubled).as_ref(), "kept");
    let shouted = format!("a = \"xx\"\n{}@Name = a", "a = uppercase(a, a)\n".repeat(40));
    assert_eq!(name_after(&shouted).as_ref(), "kept");
    let replaced = format!("a = \"xxxxxxxx\"\n{}@Name = a", "a = replace(a, \"x\", a)\n".repeat(6));
    assert_eq!(name_after(&replaced).as_ref(), "kept");

    let formatted =
        format!("a = pad(\"x\", 1048576, \"x\")\n@Name = format(\"{}\"{})", "{}".repeat(3), ", a".repeat(3));
    assert_eq!(name_after(&formatted).as_ref(), "kept");
    // The fill character and the changed case may need more bytes than the text they replace.
    assert_eq!(name_after("@Name = pad(\"\", 600000, \"\u{e9}\")").as_ref(), "kept");
    assert_eq!(name_after("a = pad(\"\", 500000, \"\u{130}\")\n@Name = title_case(a)").as_ref(), "kept");
}

#[test]
fn split_text_of_exactly_the_limit_passes_first() {
    let text = "a".repeat(1024 * 1024);
    let script = MapperScript::parse(r#"@Title = first(split(@Name, ","))"#, None).expect("script parses");
    let mut channel = PlaylistItem { header: PlaylistItemHeader { name: text.clone().into(), ..Default::default() } };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = script.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics, []);
    assert_eq!(channel.header.title.as_ref(), text.as_str());
}

#[test]
fn a_limit_failure_inside_for_each_reaches_the_caller() {
    let script = MapperScript::parse(
        "genres = split(@Genre, \",\")\n\
         genres.for_each((_, gen) => {\n\
             @Title = concat(@Name, @Name)\n\
         })",
        None,
    )
    .expect("script parses");
    let mut video = PlaylistItem {
        header: PlaylistItemHeader {
            title: "kept".into(),
            name: "a".repeat(600_000).into(),
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                details: Some(VideoStreamDetailProperties {
                    genre: Some("A, B".intern()),
                    ..VideoStreamDetailProperties::default()
                }),
                ..VideoStreamProperties::default()
            }))),
            ..Default::default()
        },
    };
    let mut accessor =
        ValueAccessor { pli: &mut video, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = script.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics.len(), 1);
    assert_eq!(outcome.diagnostics[0].statement, 1);
    assert!(outcome.diagnostics[0].message.contains("longer than 1048576 bytes"), "{}", outcome.diagnostics[0].message);
    assert_eq!(video.header.title.as_ref(), "kept");
}

#[test]
fn a_limit_failure_inside_a_block_reaches_the_caller() {
    let script = MapperScript::parse(
        "match {\n\
             _ => {\n\
                 @Title = concat(@Name, @Name)\n\
                 @Group = \"News\"\n\
             }\n\
         }",
        None,
    )
    .expect("script parses");
    let mut channel = PlaylistItem {
        header: PlaylistItemHeader { title: "kept".into(), name: "a".repeat(600_000).into(), ..Default::default() },
    };
    let mut accessor =
        ValueAccessor { pli: &mut channel, virtual_items: vec![], match_as_ascii: false, changed_fields: vec![] };

    let outcome = script.eval(&mut accessor, None);

    assert_eq!(outcome.diagnostics.len(), 1);
    assert_eq!(outcome.diagnostics[0].statement, 0);
    assert!(outcome.diagnostics[0].message.contains("longer than 1048576 bytes"), "{}", outcome.diagnostics[0].message);
    assert_eq!(channel.header.title.as_ref(), "kept");
    assert_eq!(channel.header.group.as_ref(), "News", "the statement after the failed one still runs");
}

/// The `.pest` file is the documentation copy of the `#[grammar_inline = ...]` block in `parser.rs`.
#[test]
fn mapper_pest_matches_inline_grammar() {
    crate::foundation::assert_pest_matches_inline_grammar(
        include_str!("parser.rs"),
        include_str!("../mapper.pest"),
        "mapper.pest",
    );
}
