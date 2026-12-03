use super::{
    ics::{strip_prefix_ignore_ascii_case, validate_ics_config, validate_ics_url_scheme},
    ConfigEpgSourceDto, EpgConfigDto, EpgSourceDto, EpgSourceEntryDto, EpgSourceLinkDto, EpgSourceOriginDto,
    EpgSourceTypeDto, IcsEpgSourceConfigDto, ResolvedEpgSourceDto, AUTO_URL,
};
use crate::error::TuliproxError;
use std::{collections::HashMap, sync::Arc};

impl EpgSourceDto {
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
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

        match self.source_type {
            EpgSourceTypeDto::Xmltv => self.prepare_xmltv(),
            EpgSourceTypeDto::Ics => self.prepare_ics(),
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

    pub fn is_valid(&self) -> bool { !self.url.is_empty() }

    pub fn source_identity(&self) -> String {
        match self.source_type {
            EpgSourceTypeDto::Xmltv => format!("xmltv|{}", self.url),
            EpgSourceTypeDto::Ics => {
                format!("ics|{}|{}", self.url, self.channel_id.as_deref().unwrap_or_default())
            }
        }
    }
}

impl ResolvedEpgSourceDto {
    /// Deduplication identity: a shared source is one source however many inputs link it.
    pub fn source_identity(&self) -> String {
        match &self.origin {
            EpgSourceOriginDto::Shared { name, .. } => format!("shared|{name}"),
            EpgSourceOriginDto::Inline | EpgSourceOriginDto::Auto => self.source.source_identity(),
        }
    }
}

impl EpgConfigDto {
    /// Prepares the EPG configuration by resolving all source URLs into `t_sources`.
    ///
    /// - `create_auto_url` derives an XMLTV URL from the parent input when XMLTV `url` is `auto`.
    /// - `include_computed` skips resolution when serialisation round-trips do not need computed URLs.
    ///
    /// Links to top-level `epg_sources` fail to resolve here; use [`Self::prepare_with_shared`].
    pub fn prepare<F>(&mut self, create_auto_url: F, include_computed: bool) -> Result<(), TuliproxError>
    where
        F: Fn() -> Result<String, String>,
    {
        self.prepare_with_shared(create_auto_url, include_computed, &[], "input")
    }

    /// Resolves legacy inline entries, links to `shared_sources`, and `auto` into `t_sources`.
    ///
    /// Never mutates `sources` or `auto` as serialised: `source.yml` text patches rely on the DTO staying
    /// byte-for-byte what the user wrote.
    pub fn prepare_with_shared<F>(
        &mut self,
        create_auto_url: F,
        include_computed: bool,
        shared_sources: &[ConfigEpgSourceDto],
        input_name: &str,
    ) -> Result<(), TuliproxError>
    where
        F: Fn() -> Result<String, String>,
    {
        if !include_computed {
            return Ok(());
        }
        self.t_sources = Vec::new();
        self.t_linked_shared = Vec::new();
        if let Some(entries) = self.sources.as_ref() {
            for entry in entries {
                match entry {
                    EpgSourceEntryDto::LegacyInline(inline) => {
                        let mut epg_source = EpgSourceDto::clone(inline);
                        epg_source.prepare()?;
                        if !epg_source.is_valid() {
                            continue;
                        }
                        if epg_source.source_type == EpgSourceTypeDto::Xmltv
                            && epg_source.url.eq_ignore_ascii_case(AUTO_URL)
                        {
                            epg_source.url = create_auto_url().map_err(TuliproxError::ConfigEpg)?;
                            let mut resolved = ResolvedEpgSourceDto::from(epg_source);
                            resolved.origin = EpgSourceOriginDto::Auto;
                            self.t_sources.push(resolved);
                        } else {
                            self.t_sources.push(ResolvedEpgSourceDto::from(epg_source));
                        }
                    }
                    EpgSourceEntryDto::Link(_) | EpgSourceEntryDto::Shorthand(_) => {
                        let Some(link) = entry.as_link() else { continue };
                        if let Some((resolved, shared)) = resolve_link(&link, shared_sources, input_name)? {
                            self.t_sources.push(resolved);
                            if !self.t_linked_shared.iter().any(|known| known.name == shared.name) {
                                self.t_linked_shared.push(shared);
                            }
                        }
                    }
                }
            }
        }

        if let Some(auto) = self.auto.as_ref().filter(|auto| auto.enabled) {
            let mut auto = auto.clone();
            auto.prepare(input_name)?;
            let url = create_auto_url().map_err(TuliproxError::ConfigEpg)?;
            self.t_sources.push(ResolvedEpgSourceDto {
                source: EpgSourceDto {
                    url,
                    priority: auto.priority,
                    logo_override: auto.logo_override,
                    ..EpgSourceDto::default()
                },
                origin: EpgSourceOriginDto::Auto,
                cache_duration_seconds: auto.cache_duration_seconds,
                time_shift_minutes: auto.time_shift_minutes,
                past_retention_seconds: auto.past_retention_seconds,
                future_retention_seconds: auto.future_retention_seconds,
                quality: auto.quality,
                headers: HashMap::new(),
                method: None,
            });
        }

        if let Some(smart_match) = self.smart_match.as_mut() {
            smart_match.prepare()?;
        }
        Ok(())
    }
}

fn resolve_link(
    link: &EpgSourceLinkDto,
    shared_sources: &[ConfigEpgSourceDto],
    input_name: &str,
) -> Result<Option<(ResolvedEpgSourceDto, ConfigEpgSourceDto)>, TuliproxError> {
    let name = link.source.trim();
    let Some(shared) = shared_sources.iter().find(|candidate| candidate.name.trim() == name) else {
        return Err(TuliproxError::ConfigEpg(format!(
            "input '{input_name}' references unknown epg_sources entry '{name}'"
        )));
    };
    if !shared.enabled {
        return Ok(None);
    }
    let mut shared = shared.clone();
    shared.prepare()?;

    let mut source = shared.to_epg_source_dto();
    if let Some(priority) = link.priority {
        source.priority = priority;
    }
    if let Some(logo_override) = link.logo_override {
        source.logo_override = logo_override;
    }
    let time_shift_minutes = match link.time_shift.as_deref().map(str::trim).filter(|raw| !raw.is_empty()) {
        Some(raw) => parse_epg_time_shift_minutes(raw).map_err(|err| {
            TuliproxError::ConfigEpg(format!(
                "Invalid time_shift '{raw}' on the link from input '{input_name}' to epg_sources '{name}': {err}"
            ))
        })?,
        None => shared.time_shift_minutes,
    };

    let resolved = ResolvedEpgSourceDto {
        source,
        origin: EpgSourceOriginDto::Shared { store_dir_name: shared.store_dir_name(), name: Arc::clone(&shared.name) },
        cache_duration_seconds: Some(shared.cache_duration_seconds),
        time_shift_minutes,
        past_retention_seconds: shared.past_retention_seconds,
        future_retention_seconds: shared.future_retention_seconds,
        quality: shared.quality,
        headers: shared.headers.clone(),
        method: shared.method,
    };
    Ok(Some((resolved, shared)))
}

/// Parses an EPG source time correction into minutes: `+1`, `-2`, `+5:30`, `-0:45`.
///
/// The value is added to programme start/stop times when the parsed store is read.
pub fn parse_epg_time_shift_minutes(value: &str) -> Result<i32, String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(0);
    }
    let (sign, rest) = match value.as_bytes()[0] {
        b'-' => (-1, &value[1..]),
        b'+' => (1, &value[1..]),
        _ => (1, value),
    };
    let (hours, minutes) = match rest.split_once(':') {
        Some((hours, minutes)) => (hours, minutes),
        None => (rest, "0"),
    };
    let hours: i32 = hours.trim().parse().map_err(|_| "expected [+|-]hours[:minutes]".to_string())?;
    let minutes: i32 = minutes.trim().parse().map_err(|_| "expected [+|-]hours[:minutes]".to_string())?;
    if !(0..=48).contains(&hours) {
        return Err("hours must be in the range 0..=48".to_string());
    }
    if !(0..60).contains(&minutes) {
        return Err("minutes must be in the range 0..=59".to_string());
    }
    Ok(sign * (hours * 60 + minutes))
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
