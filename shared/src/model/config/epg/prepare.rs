use super::{
    ics::{strip_prefix_ignore_ascii_case, validate_ics_config, validate_ics_url_scheme},
    EpgConfigDto, EpgSourceDto, EpgSourceTypeDto, IcsEpgSourceConfigDto, NamedEpgSourceDto, AUTO_URL,
};
use crate::{error::TuliproxError, model::PatternTemplate, utils::parse_duration_seconds};

impl NamedEpgSourceDto {
    /// Checks the settings and trims the names. `auto` and `input` only exist together.
    pub(in crate::model::config) fn prepare(
        &mut self,
        templates: Option<&[PatternTemplate]>,
    ) -> Result<(), TuliproxError> {
        self.name = self.name.trim().to_string();
        if self.name.is_empty() {
            return Err(TuliproxError::ConfigEpg("An entry in epg_sources has no name".to_string()));
        }
        let refused = |reason: &str| TuliproxError::ConfigEpg(format!("EPG source '{}': {reason}", self.name));
        match (self.source_type, self.generated.as_mut()) {
            (EpgSourceTypeDto::Generated, Some(generated)) => {
                if self.input.is_some() || !self.url.is_empty() {
                    return Err(refused("'url' and 'input' are not possible with type: generated"));
                }
                generated.prepare(templates).map_err(|err| refused(err.message()))?;
            }
            (EpgSourceTypeDto::Generated, None) => {
                return Err(refused("type: generated needs a 'generated' block"));
            }
            (_, Some(_)) => return Err(refused("'generated' is only possible with type: generated")),
            (_, None) => {}
        }
        self.input = self.input.take().map(|name| name.trim().to_string()).filter(|name| !name.is_empty());
        match (self.is_auto(), self.input.is_some()) {
            (true, false) => return Err(refused("url: auto needs the name of an input in 'input'")),
            (false, true) => return Err(refused("'input' is only possible with url: auto")),
            _ => {}
        }
        self.settings().prepare().map_err(|err| refused(&err.to_string()))
    }

    /// Whether the address is built from the account of `input`.
    pub fn is_auto(&self) -> bool { self.url.trim().eq_ignore_ascii_case(AUTO_URL) }

    fn settings(&self) -> EpgSourceDto {
        EpgSourceDto {
            source_type: self.source_type,
            url: self.url.clone(),
            channel_id: self.channel_id.clone(),
            channel_title: self.channel_title.clone(),
            match_names: self.match_names.clone(),
            ics: self.ics.clone(),
            cache_duration: self.cache_duration.clone(),
            t_name: Some(self.name.trim().to_string()),
            t_input: self.input.as_deref().map(str::trim).filter(|name| !name.is_empty()).map(str::to_string),
            t_generated: self.generated.clone(),
            ..EpgSourceDto::default()
        }
    }
}

impl EpgSourceDto {
    /// The name of the linked `epg_sources` entry, `None` for a source with its own settings.
    pub fn link_name(&self) -> Option<&str> { self.source.as_deref().map(str::trim).filter(|name| !name.is_empty()) }

    /// The settings of the linked source with the priority and logo choice of this link, `None` when this is no link.
    pub(in crate::model::config) fn resolve_link(
        &self,
        named: &[NamedEpgSourceDto],
    ) -> Result<Option<Self>, TuliproxError> {
        let Some(name) = self.link_name() else { return Ok(None) };
        let own_settings = Self {
            source: self.source.clone(),
            priority: self.priority,
            logo_override: self.logo_override,
            ..Self::default()
        };
        if *self != own_settings {
            return Err(TuliproxError::ConfigEpg(format!(
                "The link to EPG source '{name}' can only set priority and logo_override"
            )));
        }
        let Some(found) = named.iter().find(|source| source.name.trim() == name) else {
            return Err(TuliproxError::ConfigEpg(format!("EPG source '{name}' is not defined in epg_sources")));
        };
        let mut linked = Self { priority: self.priority, logo_override: self.logo_override, ..found.settings() };
        // A generated guide has no channel logos of its own.
        linked.logo_override &= linked.source_type != EpgSourceTypeDto::Generated;
        Ok(Some(linked))
    }

    /// The cache duration in seconds, `None` when it is not set.
    pub(in crate::model::config) fn parse_cache_duration(&self) -> Result<Option<u64>, TuliproxError> {
        let Some(duration) = self.cache_duration.as_deref().map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        parse_duration_seconds(duration, false)
            .map(Some)
            .ok_or_else(|| TuliproxError::ConfigEpg(format!("Invalid cache_duration format in EPG source: {duration}")))
    }

    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        if self.source_type == EpgSourceTypeDto::Generated {
            return self.prepare_generated();
        }
        self.url = self.url.trim().to_string();
        self.channel_id =
            self.channel_id.take().map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
        self.channel_title =
            self.channel_title.take().map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
        self.match_names = self
            .match_names
            .drain(..)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect();
        self.cache_duration =
            self.cache_duration.take().map(|value| value.trim().to_string()).filter(|value| !value.is_empty());
        self.cache_duration_seconds = self.parse_cache_duration()?;

        match self.source_type {
            EpgSourceTypeDto::Xmltv => self.prepare_xmltv(),
            EpgSourceTypeDto::Ics => self.prepare_ics(),
            EpgSourceTypeDto::Generated => self.prepare_generated(),
        }
    }

    pub(super) fn prepare_xmltv(&self) -> Result<(), TuliproxError> {
        if self.url.is_empty() {
            return Err(TuliproxError::ConfigEpg("XMLTV EPG source url is empty".to_string()));
        }
        if self.channel_id.is_some()
            || self.channel_title.is_some()
            || !self.match_names.is_empty()
            || self.ics.is_some()
        {
            return Err(TuliproxError::ConfigEpg(
                "channel_id, channel_title, match_names, and ics are only supported for ICS EPG sources".to_string(),
            ));
        }
        Ok(())
    }

    pub(super) fn prepare_ics(&mut self) -> Result<(), TuliproxError> {
        if self.url.is_empty() {
            return Err(TuliproxError::ConfigEpg("ICS EPG source url is empty".to_string()));
        }
        if self.url.eq_ignore_ascii_case(AUTO_URL) {
            return Err(TuliproxError::ConfigEpg(
                "url: auto is only supported for XMLTV EPG sources, not for ICS".to_string(),
            ));
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(&self.url, "webcal://") {
            self.url = format!("https://{rest}");
        }
        if self.channel_id.as_deref().is_none_or(str::is_empty) {
            return Err(TuliproxError::ConfigEpg("channel_id is required for ICS EPG sources".to_string()));
        }
        let ics = self.ics.get_or_insert_with(IcsEpgSourceConfigDto::default);
        ics.timezone = ics.timezone.trim().to_string();
        validate_ics_config(ics)?;
        validate_ics_url_scheme(&self.url)
    }

    /// A generated source comes from `epg_sources`, where its settings are checked and compiled.
    fn prepare_generated(&self) -> Result<(), TuliproxError> {
        if self.t_name.is_none() {
            return Err(TuliproxError::ConfigEpg(
                "type: generated is only possible in epg_sources, link it with 'source'".to_string(),
            ));
        }
        if !self.url.is_empty()
            || self.t_input.is_some()
            || self.cache_duration.is_some()
            || self.channel_id.is_some()
            || self.channel_title.is_some()
            || !self.match_names.is_empty()
            || self.ics.is_some()
        {
            return Err(TuliproxError::ConfigEpg(
                "url, input, cache_duration, channel_id, channel_title, match_names, and ics are not possible for a \
                 generated EPG source"
                    .to_string(),
            ));
        }
        if self.t_generated.is_none() {
            return Err(TuliproxError::ConfigEpg("type: generated needs a 'generated' block".to_string()));
        }
        Ok(())
    }

    pub fn is_valid(&self) -> bool { self.source_type == EpgSourceTypeDto::Generated || !self.url.is_empty() }

    /// Whether the address is built from the account of an input.
    pub fn is_auto(&self) -> bool {
        self.source_type == EpgSourceTypeDto::Xmltv && self.url.trim().eq_ignore_ascii_case(AUTO_URL)
    }

    pub fn source_identity(&self) -> String {
        match self.source_type {
            EpgSourceTypeDto::Xmltv => format!("xmltv|{}", self.url),
            EpgSourceTypeDto::Ics => {
                format!("ics|{}|{}", self.url, self.channel_id.as_deref().unwrap_or_default())
            }
            EpgSourceTypeDto::Generated => format!("generated|{}", self.t_name.as_deref().unwrap_or_default()),
        }
    }
}

impl EpgConfigDto {
    /// Replaces the settings of linked generated sources with the compiled ones of `named`. The links of an input
    /// can be resolved before the named sources are compiled.
    pub(in crate::model::config) fn adopt_generated(&mut self, named: &[NamedEpgSourceDto]) {
        for source in self.t_declared.iter_mut().chain(&mut self.t_sources) {
            let Some(name) = source.t_name.as_deref().filter(|_| source.source_type == EpgSourceTypeDto::Generated)
            else {
                continue;
            };
            if let Some(found) = named.iter().find(|other| other.name.trim() == name) {
                source.t_generated.clone_from(&found.generated);
            }
        }
    }

    /// Prepares the EPG configuration by resolving all source URLs into `t_sources`.
    ///
    /// - `named` are the `epg_sources` that a source can link.
    /// - `create_auto_url` derives the XMLTV URL of an `auto` source from its account.
    /// - `include_computed` skips resolution when serialisation round-trips do not need computed URLs.
    pub fn prepare<F>(
        &mut self,
        named: &[NamedEpgSourceDto],
        create_auto_url: F,
        include_computed: bool,
    ) -> Result<(), TuliproxError>
    where
        F: Fn(&EpgSourceDto) -> Result<String, String>,
    {
        if include_computed {
            self.t_declared = Vec::new();
            self.t_sources = Vec::new();
            if let Some(epg_sources) = self.sources.as_mut() {
                for declared in epg_sources.iter_mut() {
                    let epg_source = if let Some(mut linked) = declared.resolve_link(named)? {
                        linked.prepare()?;
                        linked
                    } else {
                        declared.prepare()?;
                        declared.clone()
                    };
                    self.t_declared.push(epg_source.clone());
                    if !epg_source.is_valid() {
                        continue;
                    }

                    if epg_source.is_auto() {
                        match create_auto_url(&epg_source) {
                            Ok(provider_url) => {
                                self.t_sources.push(EpgSourceDto { url: provider_url, ..epg_source });
                            }
                            Err(err) => return Err(TuliproxError::ConfigEpg(err.clone())),
                        }
                    } else {
                        self.t_sources.push(epg_source);
                    }
                }
            }

            if let Some(smart_match) = self.smart_match.as_mut() {
                smart_match.prepare()?;
            }
        }
        Ok(())
    }
}

pub(super) fn is_absolute_local_path(value: &str) -> bool {
    if std::path::Path::new(value).is_absolute() {
        return true;
    }

    let bytes = value.as_bytes();
    let windows_drive_path =
        bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/');
    windows_drive_path || bytes.starts_with(b"\\\\")
}
