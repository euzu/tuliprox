use super::{
    prepare::parse_epg_time_shift_minutes, ConfigEpgQualityDto, ConfigEpgSourceDto, EpgSourceDto, InputAutoEpgDto,
    AUTO_URL, DEFAULT_EPG_FUTURE_RETENTION_SECS, DEFAULT_EPG_PAST_RETENTION_SECS,
};
use crate::{
    error::TuliproxError,
    utils::{parse_duration_seconds, sanitize_filename_chars, short_hash, Internable},
};

fn parse_epg_duration(
    owner: &str,
    field: &str,
    value: Option<&str>,
    default: u64,
) -> Result<(Option<String>, u64), TuliproxError> {
    let Some(raw) = value.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok((None, default));
    };
    parse_duration_seconds(raw, false)
        .map(|seconds| (Some(raw.to_string()), seconds))
        .ok_or_else(|| TuliproxError::ConfigEpg(format!("Invalid {field} '{raw}' for {owner}")))
}

fn prepare_time_shift(owner: &str, value: Option<&str>) -> Result<(Option<String>, i32), TuliproxError> {
    let Some(raw) = value.map(str::trim).filter(|raw| !raw.is_empty()) else {
        return Ok((None, 0));
    };
    parse_epg_time_shift_minutes(raw)
        .map(|minutes| (Some(raw.to_string()), minutes))
        .map_err(|err| TuliproxError::ConfigEpg(format!("Invalid time_shift '{raw}' for {owner}: {err}")))
}

impl ConfigEpgQualityDto {
    pub fn prepare(&self, owner: &str) -> Result<(), TuliproxError> {
        for (field, value) in [
            ("min_channels_percent", self.min_channels_percent),
            ("min_programmes_percent", self.min_programmes_percent),
        ] {
            if value > 100 {
                return Err(TuliproxError::ConfigEpg(format!(
                    "quality.{field} must be in the range 0..=100 for {owner}"
                )));
            }
        }
        Ok(())
    }

    /// Whether the gate runs at all.
    pub const fn is_active(&self) -> bool { self.enabled }
}

impl ConfigEpgSourceDto {
    /// The inline-source view of this shared source, used to reuse the XMLTV/ICS validation.
    pub fn to_epg_source_dto(&self) -> EpgSourceDto {
        EpgSourceDto {
            source_type: self.source_type,
            url: self.url.clone(),
            priority: self.priority,
            logo_override: self.logo_override,
            channel_id: self.channel_id.clone(),
            channel_title: self.channel_title.clone(),
            match_names: self.match_names.clone(),
            ics: self.ics.clone(),
        }
    }

    /// The directory below `{storage_dir}/epg_sources/` holding this source's parsed store.
    ///
    /// The readable slug keeps the directory recognisable; the name hash keeps two names that sanitise to the
    /// same slug apart.
    pub fn store_dir_name(&self) -> String { Self::store_dir_name_for(&self.name) }

    pub fn store_dir_name_for(name: &str) -> String {
        format!("{}_{}", Self::store_slug(name), short_hash(name).to_ascii_lowercase())
    }

    pub fn store_slug(name: &str) -> String { sanitize_filename_chars(name, true).to_lowercase() }

    /// Normalises and validates the entry. Idempotent, so a resolved copy can be prepared again safely.
    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.name = self.name.trim().intern();
        if self.name.is_empty() {
            return Err(TuliproxError::ConfigEpg("epg_sources entry has an empty name".to_string()));
        }
        if Self::store_slug(&self.name).is_empty() {
            return Err(TuliproxError::ConfigEpg(format!(
                "epg_sources name '{}' has no characters usable in a directory name",
                self.name
            )));
        }
        let owner = format!("epg_sources '{}'", self.name);
        self.url = self.url.trim().to_string();
        if self.url.eq_ignore_ascii_case(AUTO_URL) {
            return Err(TuliproxError::ConfigEpg(format!(
                "{owner}: url: auto is not allowed in epg_sources; use `epg.auto` on the Xtream input instead"
            )));
        }

        let mut inline = self.to_epg_source_dto();
        inline.prepare().map_err(|err| TuliproxError::ConfigEpg(format!("{owner}: {err}")))?;
        self.url = inline.url;
        self.channel_id = inline.channel_id;
        self.channel_title = inline.channel_title;
        self.match_names = inline.match_names;
        self.ics = inline.ics;

        (self.cache_duration, self.cache_duration_seconds) =
            parse_epg_duration(&owner, "cache_duration", self.cache_duration.as_deref(), 0)?;
        (self.past_retention, self.past_retention_seconds) = parse_epg_duration(
            &owner,
            "past_retention",
            self.past_retention.as_deref(),
            DEFAULT_EPG_PAST_RETENTION_SECS,
        )?;
        (self.future_retention, self.future_retention_seconds) = parse_epg_duration(
            &owner,
            "future_retention",
            self.future_retention.as_deref(),
            DEFAULT_EPG_FUTURE_RETENTION_SECS,
        )?;
        (self.time_shift, self.time_shift_minutes) = prepare_time_shift(&owner, self.time_shift.as_deref())?;

        self.headers = self
            .headers
            .drain()
            .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
            .filter(|(key, _)| !key.is_empty())
            .collect();

        if let Some(quality) = self.quality.as_ref() {
            quality.prepare(&owner)?;
        }
        Ok(())
    }
}

impl InputAutoEpgDto {
    pub fn prepare(&mut self, input_name: &str) -> Result<(), TuliproxError> {
        let owner = format!("epg.auto of input '{input_name}'");
        let (cache_duration, cache_seconds) =
            parse_epg_duration(&owner, "cache_duration", self.cache_duration.as_deref(), 0)?;
        self.cache_duration_seconds = cache_duration.as_ref().map(|_| cache_seconds);
        self.cache_duration = cache_duration;
        (self.past_retention, self.past_retention_seconds) = parse_epg_duration(
            &owner,
            "past_retention",
            self.past_retention.as_deref(),
            DEFAULT_EPG_PAST_RETENTION_SECS,
        )?;
        (self.future_retention, self.future_retention_seconds) = parse_epg_duration(
            &owner,
            "future_retention",
            self.future_retention.as_deref(),
            DEFAULT_EPG_FUTURE_RETENTION_SECS,
        )?;
        (self.time_shift, self.time_shift_minutes) = prepare_time_shift(&owner, self.time_shift.as_deref())?;
        if let Some(quality) = self.quality.as_ref() {
            quality.prepare(&owner)?;
        }
        Ok(())
    }
}
