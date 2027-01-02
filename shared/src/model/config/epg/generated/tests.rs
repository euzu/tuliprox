use super::*;
use crate::model::{EpgSourceTypeDto, NamedEpgSourceDto, SourcesConfigDto};

const FILTER: &str = r#"'Group ~ "x"'"#;
const BLOCKS: &str = "[{type: channel_name}]";

fn sources(named: &str, link: &str) -> SourcesConfigDto {
    let yaml = format!(
        "epg_sources:\n  - {named}\ninputs:\n  - name: tv\n    type: m3u\n    url: http://example.invalid/list.m3u\n    \
         epg:\n      sources:\n        - {link}\nsources: []\n"
    );
    serde_saphyr::from_str(&yaml).unwrap_or_else(|err| panic!("{err}\n{yaml}"))
}

fn prepare_named(named: &str) -> Result<(), String> {
    sources(named, "{source: gen}").prepare(false, None, None).map_err(|err| err.to_string())
}

fn prepare_block(block: &str) -> Result<(), String> {
    prepare_named(&format!("{{name: gen, type: generated, generated: {block}}}"))
}

fn with(settings: &str) -> Result<(), String> {
    prepare_block(&format!("{{filter: {FILTER}, strategies: {BLOCKS}, {settings}}}"))
}

fn strategy(strategy: &str) -> Result<(), String> {
    prepare_block(&format!("{{filter: {FILTER}, strategies: [{strategy}]}}"))
}

fn pattern(settings: &str) -> Result<(), String> {
    strategy(&format!("{{type: name_pattern, pattern: '(?<start>\\d+:\\d+)', {settings}}}"))
}

fn assert_refused(result: Result<(), String>, reason: &str) {
    let err = result.expect_err(reason);
    assert!(err.contains(reason), "expected '{reason}' in '{err}'");
}

#[test]
fn a_minimal_generated_source_is_accepted() {
    assert_eq!(prepare_block(&format!("{{filter: {FILTER}, strategies: {BLOCKS}}}")), Ok(()));
    assert_eq!(pattern("title: '{name} {time} {start}'"), Ok(()));
    assert_eq!(strategy("{type: gap_fill, title: 'Nothing on {name}'}"), Ok(()));
}

#[test]
fn the_filter_is_required_and_compiled() {
    assert_refused(prepare_block(&format!("{{strategies: {BLOCKS}}}")), "generated.filter is required");
    assert_refused(prepare_block(&format!("{{filter: 'Group ~', strategies: {BLOCKS}}}")), "generated.filter: ");
    assert_refused(
        prepare_block(&format!("{{filter: 'plugin.p.f(\"a\")', strategies: {BLOCKS}}}")),
        "only allowed in a target's processing filter",
    );
}

#[test]
fn the_filter_can_use_templates() {
    let named = format!("{{name: gen, type: generated, generated: {{filter: '!sport!', strategies: {BLOCKS}}}}}");
    let templates = [PatternTemplate {
        name: "sport".into(),
        value: crate::model::TemplateValue::Single(r#"Group ~ "Sport""#.to_string()),
        placeholder: "!sport!".to_string(),
    }];
    let mut sources = sources(&named, "{source: gen}");

    sources.prepare(false, None, Some(&templates)).expect("prepared");

    let generated = sources.epg_sources.as_ref().and_then(|named| named[0].generated.as_ref()).expect("block");
    assert_eq!(generated.filter, "!sport!");
    assert!(generated.t_filter.0.is_some());
}

#[test]
fn every_limit_is_checked() {
    assert_eq!(with("timezone: America/New_York, days_past: 7, days_future: 14, max_channels: 10000"), Ok(()));
    assert_eq!(with("days_past: 0, days_future: 0, max_channels: 1, override: true"), Ok(()));
    assert_refused(with("timezone: Mars/Base"), "generated.timezone 'Mars/Base' is not a valid IANA timezone");
    assert_refused(with("days_past: 8"), "generated.days_past must not exceed 7");
    assert_refused(with("days_future: 15"), "generated.days_future must not exceed 14");
    assert_refused(with("max_channels: 0"), "generated.max_channels must be between 1 and 10000");
    assert_refused(with("max_channels: 10001"), "generated.max_channels must be between 1 and 10000");
}

#[test]
fn between_one_and_sixteen_strategies_are_needed() {
    let blocks = |count| {
        let strategies = vec!["{type: channel_name}"; count].join(", ");
        prepare_block(&format!("{{filter: {FILTER}, strategies: [{strategies}]}}"))
    };

    assert_eq!(blocks(16), Ok(()));
    assert_refused(blocks(0), "generated.strategies needs between 1 and 16 entries");
    assert_refused(blocks(17), "generated.strategies needs between 1 and 16 entries");
}

#[test]
fn unknown_keys_are_refused() {
    for block in [
        format!("{{filter: {FILTER}, strategies: {BLOCKS}, url: x}}"),
        format!("{{filter: {FILTER}, strategies: [{{type: channel_name, time_format: '%H'}}]}}"),
        format!("{{filter: {FILTER}, strategies: [{{type: gap_fill, field: name}}]}}"),
        format!("{{filter: {FILTER}, strategies: [{{type: name_pattern, pattern: x, block_hours: 1}}]}}"),
    ] {
        let yaml = format!("{{name: gen, type: generated, generated: {block}}}");
        let err = serde_saphyr::from_str::<NamedEpgSourceDto>(&yaml).expect_err(&yaml).to_string();
        assert!(err.contains("unknown field"), "{err}");
    }
}

#[test]
fn block_hours_divide_a_day() {
    for hours in [1, 2, 3, 4, 6, 8, 12, 24] {
        assert_eq!(strategy(&format!("{{type: channel_name, block_hours: {hours}}}")), Ok(()), "{hours}");
    }
    for hours in [0, 5, 48] {
        assert_refused(
            strategy(&format!("{{type: channel_name, block_hours: {hours}}}")),
            "(channel_name): block_hours must divide 24 evenly",
        );
    }
    assert_refused(strategy("{type: gap_fill, block_hours: 7}"), "block_hours must divide 24 evenly, got 7");
    assert_refused(pattern("filler_block_hours: 5"), "filler_block_hours must divide 24 evenly, got 5");
}

#[test]
fn patterns_are_bounded_and_need_a_start() {
    assert_refused(strategy("{type: name_pattern}"), "pattern is required");
    assert_refused(strategy("{type: name_pattern, pattern: '(?<title>.+)'}"), "pattern needs a named group 'start'");
    assert_refused(strategy("{type: channel_name, pattern: '('}"), "pattern is not a valid regular expression");
    assert_refused(
        strategy(&format!("{{type: channel_name, pattern: '{}'}}", "a".repeat(1025))),
        "pattern must not exceed 1024 bytes",
    );
    assert_eq!(strategy(&format!("{{type: channel_name, pattern: '{}'}}", "a".repeat(1024))), Ok(()));
    assert_refused(
        strategy(r"{type: channel_name, pattern: '\w{500}{500}'}"),
        "pattern is not a valid regular expression",
    );
}

#[test]
fn placeholders_need_a_value() {
    let unknown = |name: &str| format!("unknown placeholder '{{{name}}}'");

    assert_eq!(strategy("{type: channel_name, pattern: '(?<show>.+)', title: '{show} {name} { x }'}"), Ok(()));
    assert_refused(strategy("{type: channel_name, title: '{time}'}"), &unknown("time"));
    assert_refused(strategy("{type: channel_name, description: '{title}'}"), &unknown("title"));
    assert_refused(strategy("{type: gap_fill, title: '{title}'}"), &unknown("title"));
    assert_refused(strategy("{type: gap_fill, description: '{time}'}"), &unknown("time"));
    for field in ["title", "description", "upcoming_title", "ended_title"] {
        assert_refused(pattern(&format!("{field}: '{{nope}}'")), &format!("{field} has the {}", unknown("nope")));
    }
    assert_refused(
        strategy(&format!("{{type: channel_name, title: '{}'}}", "a".repeat(4097))),
        "title must not exceed 4096 bytes",
    );
}

#[test]
fn time_and_date_formats_are_checked() {
    assert_eq!(pattern("time_format: '%I%p', date_format: '%d.%m.'"), Ok(()));
    assert_refused(pattern("time_format: '%Q'"), "time_format '%Q' is not a valid strftime format");
    assert_refused(pattern("time_format: ''"), "time_format '' is not a valid strftime format");
    assert_refused(pattern("date_format: '%'"), "date_format '%' is not a valid strftime format");
    assert_refused(
        strategy(r"{type: name_pattern, pattern: '(?<date>\d+) (?<start>\d+)'}"),
        "date_format is required when the pattern has a group 'date'",
    );
}

#[test]
fn name_pattern_zones_and_duration_are_checked() {
    assert_eq!(pattern("timezone: Europe/Paris, tz_aliases: {CT: Europe/Berlin}, duration_minutes: 1440"), Ok(()));
    assert_refused(pattern("timezone: Paris"), "timezone 'Paris' is not a valid IANA timezone");
    assert_refused(pattern("tz_aliases: {CT: Nowhere}"), "tz_aliases 'Nowhere' is not a valid IANA timezone");
    assert_refused(pattern("tz_aliases: {'': UTC}"), "tz_aliases has an empty abbreviation");
    assert_refused(pattern("tz_aliases: {ET: America/New_York, et: Europe/Berlin}"), "tz_aliases");
    assert_refused(pattern("tz_aliases: {' ET ': America/New_York, et: Europe/Berlin}"), "tz_aliases");
    assert_eq!(pattern("tz_aliases: {CT: ' Europe/Berlin '}"), Ok(()));
    assert_refused(pattern("duration_minutes: 0"), "duration_minutes must be between 1 and 1440");
    assert_refused(pattern("duration_minutes: 1441"), "duration_minutes must be between 1 and 1440");
}

#[test]
fn a_generated_source_has_no_download_settings() {
    let block = format!("generated: {{filter: {FILTER}, strategies: {BLOCKS}}}");
    let named = |extra: &str| prepare_named(&format!("{{name: gen, type: generated, {block}, {extra}}}"));

    assert_refused(named("url: http://example.invalid/x.xml"), "'url' and 'input' are not possible");
    assert_refused(named("url: '   '"), "'url' and 'input' are not possible");
    assert_refused(named("url: auto"), "'url' and 'input' are not possible");
    assert_refused(named("input: tv"), "'url' and 'input' are not possible");
    assert_refused(named("input: ''"), "'url' and 'input' are not possible");
    for extra in [
        "cache_duration: 1h",
        "cache_duration: bad",
        "cache_duration: ''",
        "channel_id: a",
        "channel_id: ''",
        "channel_title: a",
        "channel_title: ' '",
        "match_names: [a]",
        "match_names: ['']",
        "ics: {}",
    ] {
        assert_refused(named(extra), "are not possible for a generated EPG source");
    }
    assert_refused(prepare_named("{name: gen, type: generated}"), "type: generated needs a 'generated' block");
    assert_refused(
        prepare_named(&format!("{{name: gen, url: 'http://example.invalid/x.xml', {block}}}")),
        "'generated' is only possible with type: generated",
    );
    assert_refused(prepare_named("{name: gen}"), "XMLTV EPG source url is empty");
    assert_refused(prepare_named("{name: gen, type: ics, channel_id: a}"), "ICS EPG source url is empty");
}

fn valid_named() -> String {
    format!("{{name: gen, type: generated, generated: {{filter: {FILTER}, strategies: {BLOCKS}}}}}")
}

#[test]
fn generated_is_only_defined_in_epg_sources() {
    let err = sources(&valid_named(), "{type: generated}").prepare(false, None, None).unwrap_err().to_string();
    assert!(err.contains("type: generated is only possible in epg_sources"), "{err}");

    let err = sources(&valid_named(), "{source: gen, url: x}").prepare(false, None, None).unwrap_err().to_string();
    assert!(err.contains("can only set priority and logo_override"), "{err}");
}

#[test]
fn links_get_the_compiled_source_in_either_order() {
    for links_first in [false, true] {
        let mut sources = sources(&valid_named(), "{source: gen, priority: 3, logo_override: true}");
        let named = sources.epg_sources.clone().expect("named");
        if links_first {
            sources.inputs[0].prepare_epg(true, &named).expect("links");
        }
        sources.prepare(true, None, None).expect("prepared");
        if !links_first {
            let named = sources.epg_sources.clone().expect("named");
            sources.inputs[0].prepare_epg(true, &named).expect("links");
        }

        let epg = sources.inputs[0].epg.as_ref().expect("epg");
        assert_eq!((epg.t_declared.len(), epg.t_sources.len()), (1, 1));
        for source in [&epg.t_declared[0], &epg.t_sources[0]] {
            assert_eq!(source.source_type, EpgSourceTypeDto::Generated);
            assert_eq!((source.priority, source.logo_override, source.url.as_str()), (3, false, ""));
            let generated = source.t_generated.as_ref().expect("settings");
            assert!(generated.t_filter.0.is_some(), "links_first: {links_first}");
        }
    }
}

#[test]
fn yaml_round_trip_keeps_the_settings_and_omits_defaults() {
    let yaml = r#"name: gen
type: generated
generated:
  filter: 'Group ~ "x"'
  timezone: America/New_York
  days_future: 7
  override: true
  strategies:
    - type: name_pattern
      field: name
      pattern: '(?<start>\d+)'
      tz_aliases:
        CT: Europe/Berlin
      ended_title: Over
    - type: channel_name
      block_hours: 4
    - type: gap_fill
"#;
    let mut parsed: NamedEpgSourceDto = serde_saphyr::from_str(yaml).expect("parsed");
    let written = serde_saphyr::to_string(&parsed).expect("written");
    let reread: NamedEpgSourceDto = serde_saphyr::from_str(&written).expect("reread");

    assert_eq!(reread, parsed);
    for key in ["url", "days_past", "max_channels", "time_format", "duration_minutes", "filler_block_hours", "title: N"]
    {
        assert!(!written.contains(key), "{key} in\n{written}");
    }

    parsed.prepare(None).expect("prepared");
    assert_eq!(serde_saphyr::to_string(&parsed).expect("written again"), written, "compiled values are not stored");
}

#[test]
fn templates_are_split_into_text_and_placeholders() {
    use GuideTemplatePart::{Literal, Placeholder};

    let parts: Vec<_> = guide_template_parts("{a}ü {b_1} { c } {} {").collect();

    assert_eq!(parts, [Placeholder("a"), Literal("ü "), Placeholder("b_1"), Literal(" { c } {} {")]);
    assert_eq!(guide_template_parts("").count(), 0);
}
