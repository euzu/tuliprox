use crate::model::{macros, EpgSmartMatchConfig};
use chrono_tz::Tz;
use regex::Regex;
use shared::{
    error::TuliproxError,
    foundation::Filter,
    model::{
        ChannelNameStrategyDto, EpgConfigDto, EpgNameFieldDto, EpgSourceDto, EpgSourceTypeDto, EpgStrategyDto,
        GapFillStrategyDto, GeneratedEpgSourceDto, IcsDummyConfigDto, IcsEpgSourceConfigDto, IcsEventMappingDto,
        NamePatternStrategyDto,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EpgSourceType {
    Xmltv,
    Ics,
    Generated,
}

impl From<EpgSourceTypeDto> for EpgSourceType {
    fn from(value: EpgSourceTypeDto) -> Self {
        match value {
            EpgSourceTypeDto::Xmltv => Self::Xmltv,
            EpgSourceTypeDto::Ics => Self::Ics,
            EpgSourceTypeDto::Generated => Self::Generated,
        }
    }
}

impl From<EpgSourceType> for EpgSourceTypeDto {
    fn from(value: EpgSourceType) -> Self {
        match value {
            EpgSourceType::Xmltv => Self::Xmltv,
            EpgSourceType::Ics => Self::Ics,
            EpgSourceType::Generated => Self::Generated,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EpgSource {
    /// Name in `epg_sources`, `None` for a source defined in the input.
    pub name: Option<Arc<str>>,
    /// The input whose account built the address, when the source is linked and `auto`.
    pub account_input: Option<Arc<str>>,
    pub source_type: EpgSourceType,
    pub url: String,
    pub priority: i16,
    pub logo_override: bool,
    pub channel_id: Option<Arc<str>>,
    pub channel_title: Option<Arc<str>>,
    pub match_names: Vec<Arc<str>>,
    pub ics: Option<IcsEpgSourceConfig>,
    /// Overrides the cache duration of the input when set.
    pub cache_duration_seconds: Option<u64>,
    /// Set for a generated source once its settings are compiled.
    pub generated: Option<Arc<GeneratedEpgConfig>>,
}

macros::from_impl!(EpgSource);
impl From<&EpgSourceDto> for EpgSource {
    fn from(dto: &EpgSourceDto) -> Self {
        Self {
            name: dto.t_name.as_deref().map(Internable::intern),
            account_input: dto.t_input.as_deref().map(Internable::intern),
            source_type: EpgSourceType::from(dto.source_type),
            url: dto.url.clone(),
            priority: dto.priority,
            logo_override: dto.logo_override,
            channel_id: dto.channel_id.as_deref().map(Internable::intern),
            channel_title: dto.channel_title.as_deref().map(Internable::intern),
            match_names: dto.match_names.iter().map(|name| name.as_str().intern()).collect(),
            ics: dto.ics.as_ref().map(IcsEpgSourceConfig::from),
            cache_duration_seconds: dto.cache_duration_seconds,
            generated: dto.t_generated.as_ref().and_then(|generated| match GeneratedEpgConfig::try_from(generated) {
                Ok(config) => Some(Arc::new(config)),
                Err(err) => {
                    let name = dto.t_name.as_deref().unwrap_or("generated");
                    log::warn!("Skipping generated EPG source '{name}': {err}");
                    None
                }
            }),
        }
    }
}

/// A guide built from the channel names.
#[derive(Debug, Clone)]
pub struct GeneratedEpgConfig {
    pub filter: Filter,
    pub timezone: Tz,
    pub days_past: u16,
    pub days_future: u16,
    pub max_channels: usize,
    pub override_epg: bool,
    pub strategies: Vec<GuideStrategy>,
}

#[derive(Debug, Clone)]
pub enum GuideStrategy {
    ChannelName(ChannelNameStrategy),
    NamePattern(Box<NamePatternStrategy>),
    GapFill(Arc<IcsDummyConfig>),
}

impl GuideStrategy {
    /// The channel name this strategy reads. Gap filling reads no pattern, its `{name}` is the caption.
    pub fn field(&self) -> EpgNameFieldDto {
        match self {
            Self::ChannelName(strategy) => strategy.field,
            Self::NamePattern(strategy) => strategy.field,
            Self::GapFill(_) => EpgNameFieldDto::Caption,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ChannelNameStrategy {
    pub field: EpgNameFieldDto,
    pub pattern: Option<Regex>,
    pub title: String,
    pub description: Option<String>,
    pub block_hours: u8,
}

#[derive(Debug, Clone)]
pub struct NamePatternStrategy {
    pub field: EpgNameFieldDto,
    pub pattern: Regex,
    pub time_format: String,
    pub date_format: Option<String>,
    /// Timezone of a name without a `tz` group.
    pub timezone: Tz,
    /// Keys are upper case.
    pub tz_aliases: HashMap<String, Tz>,
    pub duration_minutes: u16,
    pub title: String,
    pub description: Option<String>,
    pub upcoming_title: Option<String>,
    pub ended_title: Option<String>,
    pub filler_block_hours: u8,
}

fn not_compiled() -> TuliproxError { TuliproxError::ConfigEpg("generated EPG source is not prepared".to_string()) }

fn parse_timezone(timezone: &str) -> Result<Tz, TuliproxError> {
    timezone.parse().map_err(|_| TuliproxError::ConfigEpg(format!("'{timezone}' is not a valid IANA timezone")))
}

impl TryFrom<&GeneratedEpgSourceDto> for GeneratedEpgConfig {
    type Error = TuliproxError;

    fn try_from(dto: &GeneratedEpgSourceDto) -> Result<Self, TuliproxError> {
        let timezone = parse_timezone(&dto.timezone)?;
        let strategies = dto
            .strategies
            .iter()
            .map(|strategy| match strategy {
                EpgStrategyDto::ChannelName(strategy) => {
                    ChannelNameStrategy::try_from(strategy).map(GuideStrategy::ChannelName)
                }
                EpgStrategyDto::NamePattern(strategy) => NamePatternStrategy::from_dto(strategy, timezone)
                    .map(|strategy| GuideStrategy::NamePattern(Box::new(strategy))),
                EpgStrategyDto::GapFill(strategy) => {
                    Ok(GuideStrategy::GapFill(Arc::new(IcsDummyConfig::from_gap_fill(strategy, dto))))
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            filter: dto.t_filter.0.clone().ok_or_else(not_compiled)?,
            timezone,
            days_past: dto.days_past,
            days_future: dto.days_future,
            max_channels: dto.max_channels,
            override_epg: dto.override_epg,
            strategies,
        })
    }
}

impl TryFrom<&ChannelNameStrategyDto> for ChannelNameStrategy {
    type Error = TuliproxError;

    fn try_from(dto: &ChannelNameStrategyDto) -> Result<Self, TuliproxError> {
        if dto.pattern.is_some() && dto.t_regex.0.is_none() {
            return Err(not_compiled());
        }
        Ok(Self {
            field: dto.field,
            pattern: dto.t_regex.0.clone(),
            title: dto.title.clone().unwrap_or_else(|| "{name}".to_string()),
            description: dto.description.clone(),
            block_hours: dto.block_hours,
        })
    }
}

impl NamePatternStrategy {
    fn from_dto(dto: &NamePatternStrategyDto, source_timezone: Tz) -> Result<Self, TuliproxError> {
        let pattern = dto.t_regex.0.clone().ok_or_else(not_compiled)?;
        let default_title =
            if pattern.capture_names().flatten().any(|group| group == "title") { "{title}" } else { "{name}" };
        Ok(Self {
            field: dto.field,
            time_format: dto.time_format.clone(),
            date_format: dto.date_format.clone(),
            timezone: dto.timezone.as_deref().map_or(Ok(source_timezone), parse_timezone)?,
            tz_aliases: dto
                .tz_aliases
                .iter()
                .map(|(alias, timezone)| {
                    parse_timezone(timezone).map(|timezone| (alias.trim().to_uppercase(), timezone))
                })
                .collect::<Result<_, _>>()?,
            duration_minutes: dto.duration_minutes,
            title: dto.title.clone().unwrap_or_else(|| default_title.to_string()),
            description: dto.description.clone(),
            upcoming_title: dto.upcoming_title.clone(),
            ended_title: dto.ended_title.clone(),
            filler_block_hours: dto.filler_block_hours,
            pattern,
        })
    }
}

#[derive(Debug, Clone)]
pub struct IcsEpgSourceConfig {
    pub timezone: String,
    pub event: IcsEventMapping,
    pub dummy: IcsDummyConfig,
    pub include_cancelled: bool,
    pub max_events: usize,
    pub max_download_bytes: u64,
    pub max_decompressed_bytes: usize,
}

impl Default for IcsEpgSourceConfig {
    fn default() -> Self { Self::from(&IcsEpgSourceConfigDto::default()) }
}

impl From<&IcsEpgSourceConfigDto> for IcsEpgSourceConfig {
    fn from(dto: &IcsEpgSourceConfigDto) -> Self {
        Self {
            timezone: dto.timezone.clone(),
            event: IcsEventMapping::from(&dto.event),
            dummy: IcsDummyConfig::from(&dto.dummy),
            include_cancelled: dto.include_cancelled,
            max_events: dto.max_events,
            max_download_bytes: dto.max_download_bytes,
            max_decompressed_bytes: dto.max_decompressed_bytes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsEventMapping {
    pub title: String,
    pub description: String,
    pub include_location: bool,
    pub include_categories: bool,
}

impl From<&IcsEventMappingDto> for IcsEventMapping {
    fn from(dto: &IcsEventMappingDto) -> Self {
        Self {
            title: dto.title.clone(),
            description: dto.description.clone(),
            include_location: dto.include_location,
            include_categories: dto.include_categories,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsDummyConfig {
    pub enabled: bool,
    pub title: String,
    pub description: String,
    pub days_past: u16,
    pub days_future: u16,
    pub block_hours: u8,
    pub min_gap_minutes: u16,
}

impl From<&IcsDummyConfigDto> for IcsDummyConfig {
    fn from(dto: &IcsDummyConfigDto) -> Self {
        Self {
            enabled: dto.enabled,
            title: dto.title.clone(),
            description: dto.description.clone(),
            days_past: dto.days_past,
            days_future: dto.days_future,
            block_hours: dto.block_hours,
            min_gap_minutes: dto.min_gap_minutes,
        }
    }
}

impl IcsDummyConfig {
    /// Gap filling of a generated source: the days come from the source.
    fn from_gap_fill(dto: &GapFillStrategyDto, source: &GeneratedEpgSourceDto) -> Self {
        Self {
            enabled: true,
            title: dto.title.clone(),
            description: dto.description.clone(),
            days_past: source.days_past,
            days_future: source.days_future,
            block_hours: dto.block_hours,
            min_gap_minutes: dto.min_gap_minutes,
        }
    }
}

#[derive(Debug, Clone)]
pub struct IcsDummyPolicy {
    pub timezone: String,
    pub config: IcsDummyConfig,
}

#[derive(Debug, Clone)]
pub struct EpgConfig {
    pub sources: Vec<EpgSource>,
    /// Declared sources with links resolved, retained separately from resolved and deduplicated runtime sources.
    pub configured_sources: Option<Vec<EpgSourceDto>>,
    pub smart_match: Option<EpgSmartMatchConfig>,
}

macros::from_impl!(EpgConfig);
impl From<&EpgConfigDto> for EpgConfig {
    fn from(dto: &EpgConfigDto) -> Self {
        Self {
            sources: dto.t_sources.iter().map(EpgSource::from).collect(),
            configured_sources: dto.sources.is_some().then(|| dto.t_declared.clone()),
            smart_match: dto.smart_match.as_ref().map(EpgSmartMatchConfig::from),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{EpgSourceTypeDto, IcsEpgSourceConfigDto};

    fn refreshed_input(input: crate::model::ConfigInput) -> crate::model::ConfigInput {
        let changed = [Arc::clone(&input.name)];
        let mut inputs = [Arc::new(input)];
        crate::model::refresh_auto_epg_sources(&mut inputs, &changed).unwrap();
        inputs[0].as_ref().clone()
    }

    #[test]
    fn a_changed_account_refreshes_the_inputs_that_link_its_guide() {
        let input = |name: &str, sources: Vec<EpgSourceDto>| shared::model::ConfigInputDto {
            name: name.intern(),
            url: format!("http://{name}.invalid"),
            username: Some("old".into()),
            password: Some("secret".into()),
            epg: Some(EpgConfigDto { sources: Some(sources), ..Default::default() }),
            ..Default::default()
        };
        let link = |name: &str| EpgSourceDto { source: Some(name.into()), priority: 5, ..Default::default() };
        let named = |account: &str| shared::model::NamedEpgSourceDto {
            name: format!("{account}_guide"),
            url: "auto".into(),
            input: Some(account.into()),
            ..Default::default()
        };
        let own = EpgSourceDto { url: "auto".into(), ..Default::default() };
        let mut sources = shared::model::SourcesConfigDto {
            epg_sources: Some(vec![named("a"), named("b")]),
            inputs: vec![input("a", vec![]), input("b", vec![own]), input("c", vec![link("b_guide"), link("a_guide")])],
            ..Default::default()
        };
        sources.resolve_auto_epg_sources().unwrap();
        for input in &mut sources.inputs {
            input.prepare_epg(true, sources.epg_sources.as_deref().unwrap()).unwrap();
        }
        let mut inputs: Vec<_> =
            sources.inputs.iter().map(|input| Arc::new(crate::model::ConfigInput::from(input))).collect();
        let urls = |inputs: &[Arc<crate::model::ConfigInput>], index: usize| -> Vec<String> {
            inputs[index].epg.as_ref().unwrap().sources.iter().map(|source| source.url.clone()).collect()
        };
        let guide = |name: &str, user: &str| format!("http://{name}.invalid/xmltv.php?username={user}&password=secret");
        assert_eq!(urls(&inputs, 2), [guide("b", "old"), guide("a", "old")]);

        for input in &mut inputs {
            Arc::make_mut(input).username = Some("new".into());
        }
        let untouched = Arc::clone(&inputs[1]);
        crate::model::refresh_auto_epg_sources(&mut inputs, &["a".intern()]).unwrap();

        assert_eq!(
            urls(&inputs, 2),
            [guide("b", "old"), guide("a", "new")],
            "only the changed account is resolved again"
        );
        assert_eq!(inputs[2].epg.as_ref().unwrap().sources[1].priority, 5);
        assert!(Arc::ptr_eq(&untouched, &inputs[1]), "an input without a guide of this account stays as it is");

        let account = Arc::make_mut(&mut inputs[1]);
        (account.username, account.password) = (None, None);
        Arc::make_mut(&mut inputs[0]).username = Some("newer".into());
        crate::model::refresh_auto_epg_sources(&mut inputs, &["a".intern()]).unwrap();
        assert_eq!(urls(&inputs, 2), [guide("b", "old"), guide("a", "newer")], "b is not part of the change");
        let err = crate::model::refresh_auto_epg_sources(&mut inputs, &["b".intern()]).unwrap_err();
        assert!(err.to_string().contains("credentials"), "{err}");
    }

    #[test]
    fn refreshing_auto_keeps_a_linked_source() {
        let named = [shared::model::NamedEpgSourceDto {
            name: "guide".into(),
            url: "https://example.invalid/guide.xml".into(),
            cache_duration: Some("12h".into()),
            ..Default::default()
        }];
        let mut input = shared::model::ConfigInputDto {
            url: "https://old.example.invalid".into(),
            username: Some("old".into()),
            password: Some("secret".into()),
            epg: Some(EpgConfigDto {
                sources: Some(vec![
                    EpgSourceDto {
                        source: Some("guide".into()),
                        priority: 3,
                        logo_override: true,
                        ..Default::default()
                    },
                    EpgSourceDto { url: "auto".into(), ..Default::default() },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        input.prepare_epg(true, &named).unwrap();
        let mut runtime = crate::model::ConfigInput::from(&input);
        runtime.username = Some("new".into());
        let runtime = refreshed_input(runtime);

        let sources = &runtime.epg.as_ref().unwrap().sources;
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].url, "https://example.invalid/guide.xml");
        assert_eq!(sources[0].name.as_deref(), Some("guide"));
        assert_eq!((sources[0].priority, sources[0].logo_override), (3, true));
        assert_eq!(sources[0].cache_duration_seconds, Some(12 * 3600));
        assert_eq!(sources[1].name, None);
        assert!(sources[1].url.contains("username=new"), "{}", sources[1].url);
    }

    #[test]
    fn runtime_epg_conversion_preserves_configured_source_origin() {
        let mut input = shared::model::ConfigInputDto {
            url: "http://provider.example".into(),
            username: Some("old-user".into()),
            password: Some("old-pass".into()),
            epg: Some(EpgConfigDto {
                sources: Some(vec![
                    EpgSourceDto { url: "AuTo".into(), priority: -2, logo_override: true, ..Default::default() },
                    EpgSourceDto {
                        url: "http://provider.example/xmltv.php?username=old-user&password=old-pass".into(),
                        priority: 4,
                        ..Default::default()
                    },
                    EpgSourceDto {
                        source_type: EpgSourceTypeDto::Ics,
                        url: "https://calendar.example/events.ics".into(),
                        channel_id: Some("calendar".into()),
                        channel_title: Some("Events".into()),
                        match_names: vec!["Calendar".into()],
                        ics: Some(IcsEpgSourceConfigDto::default()),
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            }),
            ..Default::default()
        };
        input.prepare_epg(true, &[]).unwrap();
        let dto = input.epg.as_ref().unwrap();
        assert_eq!(dto.t_sources.len(), 2);
        let runtime = EpgConfig::from(dto);
        assert_eq!(runtime.configured_sources, dto.sources);
        assert_eq!(runtime.clone().configured_sources, dto.sources);
        assert_eq!(runtime.configured_sources.as_ref().unwrap().len(), 3);
        let mut runtime = crate::model::ConfigInput::from(&input);
        runtime.username = Some("new-user".into());
        let runtime = refreshed_input(runtime);
        let refreshed = runtime.epg.as_ref().unwrap();
        assert_eq!(refreshed.configured_sources, dto.sources);
        assert_eq!(refreshed.sources.len(), 3);
        assert!(refreshed.sources[0].url.contains("username=new-user"));
        assert_eq!(refreshed.sources[1].priority, 4);
        assert_eq!(refreshed.sources[2].channel_id.as_deref(), Some("calendar"));
    }

    #[test]
    fn auto_refresh_leaves_runtime_sources_without_origin_unchanged() {
        let source = EpgSource::from(&EpgSourceDto {
            url: "http://provider.example/xmltv.php?username=old-user&password=old-pass".into(),
            ..Default::default()
        });
        let input = crate::model::ConfigInput {
            username: Some("new-user".into()),
            epg: Some(EpgConfig { sources: vec![source.clone()], configured_sources: None, smart_match: None }),
            ..Default::default()
        };
        let input = refreshed_input(input);
        assert_eq!(input.epg.as_ref().unwrap().sources[0].url, source.url);
    }

    #[test]
    fn a_linked_generated_source_keeps_its_settings_through_an_account_refresh() {
        let named: shared::model::NamedEpgSourceDto = serde_saphyr::from_str(
            r#"
name: gen
type: generated
generated:
  filter: 'Group ~ "x"'
  timezone: America/New_York
  strategies:
    - type: name_pattern
      pattern: '(?<title>.+) (?<start>\d+:\d+)'
      tz_aliases:
        ct: Europe/Berlin
    - type: name_pattern
      pattern: '(?<start>\d+:\d+)'
      timezone: Europe/London
    - type: channel_name
    - type: gap_fill
"#,
        )
        .expect("named source");
        let link = |name: &str| EpgSourceDto { source: Some(name.into()), ..Default::default() };
        let own = EpgSourceDto { url: "auto".into(), ..Default::default() };
        let mut sources = shared::model::SourcesConfigDto {
            epg_sources: Some(vec![named]),
            inputs: vec![shared::model::ConfigInputDto {
                name: "tv".intern(),
                input_type: shared::model::InputType::Xtream,
                url: "http://provider.invalid".into(),
                username: Some("old".into()),
                password: Some("secret".into()),
                epg: Some(EpgConfigDto { sources: Some(vec![link("gen"), own]), ..Default::default() }),
                ..Default::default()
            }],
            ..Default::default()
        };
        // At start the links of the inputs are resolved before the sources are checked.
        let uncompiled = sources.epg_sources.clone().unwrap();
        sources.inputs[0].prepare_epg(true, &uncompiled).unwrap();
        sources.prepare(true, None, None).unwrap();

        let mut input = crate::model::ConfigInput::from(&sources.inputs[0]);
        input.username = Some("new".into());
        for input in [input.clone(), refreshed_input(input)] {
            let source = &input.epg.as_ref().unwrap().sources[0];
            assert_eq!(source.source_type, EpgSourceType::Generated);
            assert_eq!(source.name.as_deref(), Some("gen"));
            let generated = source.generated.as_ref().expect("compiled");
            assert_eq!(generated.timezone, chrono_tz::America::New_York);
            assert_eq!((generated.days_past, generated.days_future, generated.max_channels), (1, 3, 2000));
            let [GuideStrategy::NamePattern(first), GuideStrategy::NamePattern(second), GuideStrategy::ChannelName(third), GuideStrategy::GapFill(gaps)] =
                generated.strategies.as_slice()
            else {
                panic!("strategies")
            };
            assert_eq!((first.title.as_str(), first.timezone), ("{title}", chrono_tz::America::New_York));
            assert_eq!(first.tz_aliases.get("CT"), Some(&chrono_tz::Europe::Berlin));
            assert_eq!((second.title.as_str(), second.timezone), ("{name}", chrono_tz::Europe::London));
            assert_eq!((third.title.as_str(), third.block_hours), ("{name}", 1));
            assert_eq!((gaps.title.as_str(), gaps.block_hours, gaps.days_future), ("No programme entry", 4, 3));
        }
    }

    #[test]
    fn epg_source_dto_type_xmltv_maps_to_runtime_xmltv() {
        let dto = EpgSourceDto {
            source_type: EpgSourceTypeDto::Xmltv,
            url: "https://example.com/xmltv.xml".to_string(),
            ..EpgSourceDto::default()
        };

        let source = EpgSource::from(&dto);

        assert_eq!(source.source_type, EpgSourceType::Xmltv);
        assert_eq!(source.url, "https://example.com/xmltv.xml");
    }

    #[test]
    fn epg_source_dto_type_ics_maps_channel_metadata() {
        let dto = EpgSourceDto {
            source_type: EpgSourceTypeDto::Ics,
            url: "https://example.com/f1.ics".to_string(),
            channel_id: Some("f1.calendar".to_string()),
            channel_title: Some("Formula 1".to_string()),
            match_names: vec!["F1".to_string(), "Formel 1".to_string()],
            ics: Some(IcsEpgSourceConfigDto::default()),
            ..EpgSourceDto::default()
        };

        let source = EpgSource::from(&dto);

        assert_eq!(source.source_type, EpgSourceType::Ics);
        assert_eq!(source.channel_id.as_deref(), Some("f1.calendar"));
        assert_eq!(source.channel_title.as_deref(), Some("Formula 1"));
        assert_eq!(source.match_names.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), vec!["F1", "Formel 1"]);
        assert_eq!(source.ics.as_ref().map(|config| config.max_events), Some(50_000));
    }

    #[test]
    fn invalid_generated_epg_logs_warning_with_source_name_and_error() {
        let mut rx = crate::utils::subscribe_logs();
        crate::utils::init_logger(None, "");
        while rx.try_recv().is_ok() {}

        let dto = EpgSourceDto {
            source_type: EpgSourceTypeDto::Generated,
            t_name: Some("broken_gen".to_string()),
            t_generated: Some(GeneratedEpgSourceDto {
                filter: r#"Group ~ "x""#.to_string(),
                ..GeneratedEpgSourceDto::default()
            }),
            ..EpgSourceDto::default()
        };

        let source = EpgSource::from(&dto);
        assert!(source.generated.is_none());

        let mut warnings = Vec::new();
        while let Ok(entry) = rx.try_recv() {
            if entry.level == shared::model::LogLevel::Warn && entry.message.contains("broken_gen") {
                warnings.push(entry.message);
            }
        }
        assert_eq!(warnings.len(), 1, "expected one warning for broken_gen, got {warnings:?}");
        assert!(warnings[0].contains("generated EPG source is not prepared"), "got: {}", warnings[0]);
    }
}
