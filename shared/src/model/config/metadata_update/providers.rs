use super::{MetadataUpdateConfigDto, DEFAULT_FFPROBE_TIMEOUT_SECS, MIN_DURATION_SECS};
use crate::{
    defaults::{
        default_deezer_cache_days, default_deezer_rate_limit_per_sec, default_imdb_min_votes, default_imdb_url,
        default_lastfm_cache_days, default_lastfm_language, default_metadata_ffprobe_analyze_duration,
        default_metadata_ffprobe_live_analyze_duration, default_metadata_ffprobe_live_probe_size,
        default_metadata_ffprobe_probe_size, default_metadata_tmdb_cooldown, default_musicbrainz_cache_days,
        default_tmdb_api_key, default_tmdb_cache_duration_days, default_tmdb_language, default_tmdb_match_threshold,
        default_tmdb_rate_limit_ms, is_default_deezer_cache_days, is_default_deezer_rate_limit_per_sec,
        is_default_imdb_min_votes, is_default_imdb_url, is_default_lastfm_cache_days, is_default_lastfm_language,
        is_default_metadata_ffprobe_analyze_duration, is_default_metadata_ffprobe_live_analyze_duration,
        is_default_metadata_ffprobe_live_probe_size, is_default_metadata_ffprobe_probe_size,
        is_default_metadata_tmdb_cooldown, is_default_musicbrainz_cache_days, is_default_tmdb_cache_duration_days,
        is_default_tmdb_language, is_default_tmdb_match_threshold, is_default_tmdb_rate_limit_ms, is_false,
        is_tmdb_default_api_key, TMDB_API_KEY,
    },
    error::TuliproxError,
    model::ByteSize,
    utils::deserialize_as_string,
};

fn default_ffprobe_timeout_secs() -> Option<u64> { Some(DEFAULT_FFPROBE_TIMEOUT_SECS) }

fn is_default_ffprobe_timeout(timeout: &Option<u64>) -> bool {
    timeout.is_none_or(|value| value == DEFAULT_FFPROBE_TIMEOUT_SECS)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct FfprobeConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default = "default_ffprobe_timeout_secs", skip_serializing_if = "is_default_ffprobe_timeout")]
    pub timeout: Option<u64>,
    #[serde(
        default = "default_metadata_ffprobe_analyze_duration",
        skip_serializing_if = "is_default_metadata_ffprobe_analyze_duration",
        deserialize_with = "deserialize_as_string"
    )]
    pub analyze_duration: String,
    #[serde(
        default = "default_metadata_ffprobe_probe_size",
        skip_serializing_if = "is_default_metadata_ffprobe_probe_size"
    )]
    pub probe_size: ByteSize,
    #[serde(
        default = "default_metadata_ffprobe_live_analyze_duration",
        skip_serializing_if = "is_default_metadata_ffprobe_live_analyze_duration",
        deserialize_with = "deserialize_as_string"
    )]
    pub live_analyze_duration: String,
    #[serde(
        default = "default_metadata_ffprobe_live_probe_size",
        skip_serializing_if = "is_default_metadata_ffprobe_live_probe_size"
    )]
    pub live_probe_size: ByteSize,
}

impl Default for FfprobeConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout: default_ffprobe_timeout_secs(),
            analyze_duration: default_metadata_ffprobe_analyze_duration(),
            probe_size: default_metadata_ffprobe_probe_size(),
            live_analyze_duration: default_metadata_ffprobe_live_analyze_duration(),
            live_probe_size: default_metadata_ffprobe_live_probe_size(),
        }
    }
}

impl FfprobeConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && is_default_ffprobe_timeout(&self.timeout)
            && self.analyze_duration == default_metadata_ffprobe_analyze_duration()
            && self.probe_size == default_metadata_ffprobe_probe_size()
            && self.live_analyze_duration == default_metadata_ffprobe_live_analyze_duration()
            && self.live_probe_size == default_metadata_ffprobe_live_probe_size()
    }

    pub fn clean(&mut self) {
        if self.timeout.is_none_or(|timeout| timeout == 0) {
            self.timeout = default_ffprobe_timeout_secs();
        }
        if self.analyze_duration.trim().is_empty() {
            self.analyze_duration = default_metadata_ffprobe_analyze_duration();
        }
        if self.probe_size.as_str().trim().is_empty() {
            self.probe_size = default_metadata_ffprobe_probe_size();
        }
        if self.live_analyze_duration.trim().is_empty() {
            self.live_analyze_duration = default_metadata_ffprobe_live_analyze_duration();
        }
        if self.live_probe_size.as_str().trim().is_empty() {
            self.live_probe_size = default_metadata_ffprobe_live_probe_size();
        }
    }

    pub(super) fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.timeout = self.timeout.map(|timeout| timeout.max(MIN_DURATION_SECS));

        let analyze_duration_secs = MetadataUpdateConfigDto::parse_and_clamp_duration_with_required_unit(
            &self.analyze_duration,
            MIN_DURATION_SECS,
            "ffprobe.analyze_duration",
        )?;
        self.analyze_duration = MetadataUpdateConfigDto::canonicalize_seconds(analyze_duration_secs);

        let probe_size_bytes = self
            .probe_size
            .parse_bytes()
            .map_err(|err| {
                TuliproxError::ConfigMetadataUpdate(format!("Invalid size for `ffprobe.probe_size`: {err}"))
            })?
            .at_least_1();
        self.probe_size = ByteSize::new(MetadataUpdateConfigDto::canonicalize_size_bytes(probe_size_bytes.get()));

        let live_analyze_duration_secs = MetadataUpdateConfigDto::parse_and_clamp_duration_with_required_unit(
            &self.live_analyze_duration,
            MIN_DURATION_SECS,
            "ffprobe.live_analyze_duration",
        )?;
        self.live_analyze_duration = MetadataUpdateConfigDto::canonicalize_seconds(live_analyze_duration_secs);

        let live_probe_size_bytes = self
            .live_probe_size
            .parse_bytes()
            .map_err(|err| {
                TuliproxError::ConfigMetadataUpdate(format!("Invalid size for `ffprobe.live_probe_size`: {err}"))
            })?
            .at_least_1();
        self.live_probe_size =
            ByteSize::new(MetadataUpdateConfigDto::canonicalize_size_bytes(live_probe_size_bytes.get()));

        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TmdbConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tmdb_api_key", skip_serializing_if = "is_tmdb_default_api_key")]
    pub api_key: Option<String>,
    #[serde(default = "default_tmdb_rate_limit_ms", skip_serializing_if = "is_default_tmdb_rate_limit_ms")]
    pub rate_limit_ms: u64,
    #[serde(default = "default_tmdb_cache_duration_days", skip_serializing_if = "is_default_tmdb_cache_duration_days")]
    pub cache_duration_days: u32,
    #[serde(default = "default_tmdb_language", skip_serializing_if = "is_default_tmdb_language")]
    pub language: String,
    #[serde(default = "default_metadata_tmdb_cooldown", skip_serializing_if = "is_default_metadata_tmdb_cooldown")]
    pub cooldown: String,
    #[serde(default = "default_tmdb_match_threshold", skip_serializing_if = "is_default_tmdb_match_threshold")]
    pub match_threshold: u16,
}

impl Default for TmdbConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            api_key: default_tmdb_api_key(),
            rate_limit_ms: default_tmdb_rate_limit_ms(),
            cache_duration_days: default_tmdb_cache_duration_days(),
            language: default_tmdb_language(),
            cooldown: default_metadata_tmdb_cooldown(),
            match_threshold: default_tmdb_match_threshold(),
        }
    }
}

impl TmdbConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.api_key.as_ref().is_none_or(|api_key| api_key == TMDB_API_KEY)
            && self.rate_limit_ms == default_tmdb_rate_limit_ms()
            && self.cache_duration_days == default_tmdb_cache_duration_days()
            && self.language == default_tmdb_language()
            && self.cooldown == default_metadata_tmdb_cooldown()
            && self.match_threshold == default_tmdb_match_threshold()
    }

    pub(super) fn clean(&mut self) {
        self.api_key = self.api_key.take().and_then(|api_key| {
            let trimmed = api_key.trim();
            if trimmed.is_empty() || trimmed == TMDB_API_KEY {
                None
            } else {
                Some(trimmed.to_string())
            }
        });
    }

    pub(super) fn prepare(&mut self) -> Result<(), TuliproxError> {
        let cooldown_secs =
            MetadataUpdateConfigDto::parse_and_clamp_duration(&self.cooldown, MIN_DURATION_SECS, "tmdb.cooldown")?;
        self.cooldown = MetadataUpdateConfigDto::canonicalize_seconds(cooldown_secs);
        self.match_threshold = self.match_threshold.clamp(0, 100);
        Ok(())
    }
}

pub const fn is_default_imdb_rating_source(source: &ImdbRatingSource) -> bool {
    matches!(source, ImdbRatingSource::ImdbThenProvider)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImdbRatingSource {
    #[default]
    ImdbThenProvider,
    ImdbThenTmdbThenProvider,
    Imdb,
    Provider,
}

impl ImdbRatingSource {
    #[must_use]
    pub const fn uses_tmdb(self) -> bool { matches!(self, Self::ImdbThenTmdbThenProvider) }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ImdbConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,
    #[serde(default = "default_imdb_url", skip_serializing_if = "is_default_imdb_url")]
    pub url: String,
    #[serde(default = "default_imdb_min_votes", skip_serializing_if = "is_default_imdb_min_votes")]
    pub min_votes: u32,
    #[serde(default, skip_serializing_if = "is_default_imdb_rating_source")]
    pub rating_source: ImdbRatingSource,
    #[serde(default, skip_serializing_if = "is_false")]
    pub replace_rating: bool,
}

impl Default for ImdbConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            url: default_imdb_url(),
            min_votes: default_imdb_min_votes(),
            rating_source: ImdbRatingSource::default(),
            replace_rating: false,
        }
    }
}

impl ImdbConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && (self.url.trim().is_empty() || is_default_imdb_url(&self.url))
            && self.min_votes == default_imdb_min_votes()
            && self.rating_source == ImdbRatingSource::default()
            && !self.replace_rating
    }

    pub(super) fn clean(&mut self) {
        let trimmed = self.url.trim();
        if trimmed.is_empty() {
            self.url = default_imdb_url();
        } else if trimmed != self.url {
            self.url = trimmed.to_string();
        }
    }

    pub(super) fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.clean();
        let parsed = url::Url::parse(&self.url).map_err(|err| {
            TuliproxError::ConfigMetadataUpdate(format!("Invalid URL for `metadata_update.imdb.url`: {err}"))
        })?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(TuliproxError::ConfigMetadataUpdate(
                "URL scheme for `metadata_update.imdb.url` must be http or https".to_string(),
            ));
        }
        Ok(())
    }
}

/// Opt-in Deezer artwork lookup for music albums and artists
/// without artwork. The public API needs no key; only artist,
/// title and album strings leave the server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct DeezerConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(
        default = "default_deezer_rate_limit_per_sec",
        skip_serializing_if = "is_default_deezer_rate_limit_per_sec"
    )]
    pub rate_limit_per_sec: u32,
    #[serde(default = "default_deezer_cache_days", skip_serializing_if = "is_default_deezer_cache_days")]
    pub cache_days: u32,
    /// Also look up similar artists and top songs of every artist.
    #[serde(default, skip_serializing_if = "is_false")]
    pub similar_artists: bool,
}

impl Default for DeezerConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            rate_limit_per_sec: default_deezer_rate_limit_per_sec(),
            cache_days: default_deezer_cache_days(),
            similar_artists: false,
        }
    }
}

impl DeezerConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && self.rate_limit_per_sec == default_deezer_rate_limit_per_sec()
            && self.cache_days == default_deezer_cache_days()
            && !self.similar_artists
    }

    pub(super) fn clean(&mut self) { self.rate_limit_per_sec = self.rate_limit_per_sec.clamp(1, 10); }

    pub(super) fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.clean();
        Ok(())
    }
}

/// Opt-in album lookup at `MusicBrainz` and the Cover Art Archive.
/// It fills missing years, genres and covers. The public API needs
/// no key; only artist and album names leave the server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MusicBrainzConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_musicbrainz_cache_days", skip_serializing_if = "is_default_musicbrainz_cache_days")]
    pub cache_days: u32,
}

impl Default for MusicBrainzConfigDto {
    fn default() -> Self { Self { enabled: false, cache_days: default_musicbrainz_cache_days() } }
}

impl MusicBrainzConfigDto {
    pub fn is_empty(&self) -> bool { *self == Self::default() }
}

/// Opt-in artist biography and similar artists from Last.fm. The job uses
/// the API key of the scrobbling settings, also while scrobbling is off;
/// only artist names leave the server.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LastFmInfoConfigDto {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_lastfm_cache_days", skip_serializing_if = "is_default_lastfm_cache_days")]
    pub cache_days: u32,
    #[serde(default = "default_lastfm_language", skip_serializing_if = "is_default_lastfm_language")]
    pub language: String,
}

impl Default for LastFmInfoConfigDto {
    fn default() -> Self {
        Self { enabled: false, cache_days: default_lastfm_cache_days(), language: default_lastfm_language() }
    }
}

impl LastFmInfoConfigDto {
    pub fn is_empty(&self) -> bool {
        !self.enabled && self.cache_days == default_lastfm_cache_days() && is_default_lastfm_language(&self.language)
    }

    pub(super) fn clean(&mut self) {
        let language = self.language.trim().to_ascii_lowercase();
        self.language = if language.is_empty() { default_lastfm_language() } else { language };
    }

    pub(super) fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.clean();
        let valid = self.language.len() == 2 && self.language.bytes().all(|byte| byte.is_ascii_alphabetic());
        if !valid {
            return Err(TuliproxError::ConfigMetadataUpdate(format!(
                "Invalid language for `metadata_update.lastfm.language`: {}",
                self.language
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct ImdbUpdateResponseDto {
    pub rows: usize,
}
