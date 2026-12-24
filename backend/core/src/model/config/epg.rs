use crate::model::{macros, EpgSmartMatchConfig};
use shared::{
    model::{
        EpgConfigDto, EpgSourceDto, EpgSourceTypeDto, IcsDummyConfigDto, IcsEpgSourceConfigDto, IcsEventMappingDto,
    },
    utils::Internable,
};
use std::sync::Arc;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum EpgSourceType {
    Xmltv,
    Ics,
}

impl From<EpgSourceTypeDto> for EpgSourceType {
    fn from(value: EpgSourceTypeDto) -> Self {
        match value {
            EpgSourceTypeDto::Xmltv => Self::Xmltv,
            EpgSourceTypeDto::Ics => Self::Ics,
        }
    }
}

impl From<EpgSourceType> for EpgSourceTypeDto {
    fn from(value: EpgSourceType) -> Self {
        match value {
            EpgSourceType::Xmltv => Self::Xmltv,
            EpgSourceType::Ics => Self::Ics,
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
        }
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
}
