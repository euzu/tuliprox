use crate::model::macros;
use shared::{
    defaults::default_ignored_articles,
    error::TuliproxError,
    model::{
        default_listenbrainz_api_url, default_max_transcodes, LastFmConfigDto, ListenBrainzConfigDto,
        ScrobblingConfigDto, SubsonicConfigDto,
    },
};

/// `ListenBrainz` forwarding settings of the running server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListenBrainzConfig {
    pub enabled: bool,
    pub api_url: String,
}

impl Default for ListenBrainzConfig {
    fn default() -> Self { Self { enabled: false, api_url: default_listenbrainz_api_url().to_string() } }
}

macros::from_impl!(ListenBrainzConfig);

impl From<&ListenBrainzConfigDto> for ListenBrainzConfig {
    fn from(dto: &ListenBrainzConfigDto) -> Self {
        Self { enabled: dto.enabled, api_url: dto.api_url.trim().to_string() }
    }
}

impl From<&ListenBrainzConfig> for ListenBrainzConfigDto {
    fn from(config: &ListenBrainzConfig) -> Self { Self { enabled: config.enabled, api_url: config.api_url.clone() } }
}

/// `Last.fm` forwarding settings of the running server. The key and the
/// secret come from the deployment, never from a user.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LastFmConfig {
    pub enabled: bool,
    pub api_key: Option<String>,
    pub api_secret: Option<String>,
}

macros::from_impl!(LastFmConfig);

impl From<&LastFmConfigDto> for LastFmConfig {
    fn from(dto: &LastFmConfigDto) -> Self {
        Self {
            enabled: dto.enabled,
            api_key: dto.api_key.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string),
            api_secret: dto.api_secret.as_deref().map(str::trim).filter(|value| !value.is_empty()).map(str::to_string),
        }
    }
}

impl From<&LastFmConfig> for LastFmConfigDto {
    fn from(config: &LastFmConfig) -> Self {
        Self { enabled: config.enabled, api_key: config.api_key.clone(), api_secret: config.api_secret.clone() }
    }
}

/// External scrobbling services of the running server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScrobblingConfig {
    pub listenbrainz: ListenBrainzConfig,
    pub lastfm: LastFmConfig,
}

macros::from_impl!(ScrobblingConfig);

impl From<&ScrobblingConfigDto> for ScrobblingConfig {
    fn from(dto: &ScrobblingConfigDto) -> Self {
        Self { listenbrainz: ListenBrainzConfig::from(&dto.listenbrainz), lastfm: LastFmConfig::from(&dto.lastfm) }
    }
}

impl From<&ScrobblingConfig> for ScrobblingConfigDto {
    fn from(config: &ScrobblingConfig) -> Self {
        Self {
            listenbrainz: ListenBrainzConfigDto::from(&config.listenbrainz),
            lastfm: LastFmConfigDto::from(&config.lastfm),
        }
    }
}

/// A configured secret counts as missing when it is absent, blank, or
/// still holds the `${env:VAR}` reference the file reader could not
/// resolve.
fn secret_missing(value: Option<&str>) -> bool {
    value.is_none_or(|raw| raw.trim().is_empty() || raw.contains("${env:"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubsonicConfig {
    pub enabled: bool,
    pub legacy_plaintext_auth: bool,
    pub ignored_articles: String,
    pub transcoding: bool,
    pub max_transcodes: u16,
    pub scrobbling: ScrobblingConfig,
}

impl Default for SubsonicConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            legacy_plaintext_auth: false,
            ignored_articles: default_ignored_articles(),
            transcoding: true,
            max_transcodes: default_max_transcodes(),
            scrobbling: ScrobblingConfig::default(),
        }
    }
}

impl SubsonicConfig {
    /// Fails when the transcode cap cannot admit any stream. A cap of
    /// zero would reject every transcoded request, so the config
    /// demands a usable value instead of a silent always-busy server.
    /// A disabled block skips every check, so it can be configured
    /// incomplete and enabled later.
    pub fn prepare(&self) -> Result<(), TuliproxError> {
        if !self.enabled {
            return Ok(());
        }
        if self.max_transcodes == 0 {
            return Err(TuliproxError::ConfigBase("subsonic.max_transcodes must be at least 1".to_string()));
        }
        if self.scrobbling.listenbrainz.enabled {
            let api_url = self.scrobbling.listenbrainz.api_url.trim();
            if api_url.is_empty() || url::Url::parse(api_url).is_err() {
                return Err(TuliproxError::ConfigBase(
                    "subsonic.scrobbling.listenbrainz.api_url must be a valid URL when enabled".to_string(),
                ));
            }
        }
        if self.scrobbling.lastfm.enabled
            && (secret_missing(self.scrobbling.lastfm.api_key.as_deref())
                || secret_missing(self.scrobbling.lastfm.api_secret.as_deref()))
        {
            return Err(TuliproxError::ConfigBase(
                "subsonic.scrobbling.lastfm requires api_key and api_secret when enabled".to_string(),
            ));
        }
        Ok(())
    }
}

macros::from_impl!(SubsonicConfig);

impl From<&SubsonicConfigDto> for SubsonicConfig {
    fn from(dto: &SubsonicConfigDto) -> Self {
        Self {
            enabled: dto.enabled,
            legacy_plaintext_auth: dto.legacy_plaintext_auth,
            ignored_articles: dto.ignored_articles.clone(),
            transcoding: dto.transcoding,
            max_transcodes: dto.max_transcodes,
            scrobbling: ScrobblingConfig::from(&dto.scrobbling),
        }
    }
}

impl From<&SubsonicConfig> for SubsonicConfigDto {
    fn from(config: &SubsonicConfig) -> Self {
        Self {
            enabled: config.enabled,
            legacy_plaintext_auth: config.legacy_plaintext_auth,
            ignored_articles: config.ignored_articles.clone(),
            transcoding: config.transcoding,
            max_transcodes: config.max_transcodes,
            scrobbling: ScrobblingConfigDto::from(&config.scrobbling),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SubsonicConfig;
    use shared::{defaults::default_ignored_articles, model::SubsonicConfigDto};

    fn sample_dto() -> SubsonicConfigDto {
        SubsonicConfigDto {
            enabled: true,
            legacy_plaintext_auth: true,
            ignored_articles: "The El".to_string(),
            transcoding: false,
            max_transcodes: 2,
            scrobbling: shared::model::ScrobblingConfigDto {
                listenbrainz: shared::model::ListenBrainzConfigDto {
                    enabled: true,
                    api_url: "http://127.0.0.1:9".to_string(),
                },
                lastfm: shared::model::LastFmConfigDto {
                    enabled: true,
                    api_key: Some("key".to_string()),
                    api_secret: Some("secret".to_string()),
                },
            },
        }
    }

    #[test]
    fn dto_maps_to_domain() {
        let dto = sample_dto();
        let config = SubsonicConfig::from(&dto);
        assert!(config.enabled);
        assert!(config.legacy_plaintext_auth);
        assert_eq!(config.ignored_articles, "The El");
        assert!(!config.transcoding);
        assert_eq!(config.max_transcodes, 2);
        assert!(config.scrobbling.listenbrainz.enabled);
        assert_eq!(config.scrobbling.listenbrainz.api_url, "http://127.0.0.1:9");
        assert!(config.scrobbling.lastfm.enabled);
        assert_eq!(config.scrobbling.lastfm.api_key.as_deref(), Some("key"));
        assert_eq!(config.scrobbling.lastfm.api_secret.as_deref(), Some("secret"));
        assert_eq!(SubsonicConfig::from(dto), config);
    }

    #[test]
    fn domain_maps_back_to_dto() {
        let dto = sample_dto();
        let config = SubsonicConfig::from(&dto);
        assert_eq!(SubsonicConfigDto::from(&config), dto);
    }

    #[test]
    fn default_dto_maps_to_disabled_domain() {
        let config = SubsonicConfig::from(&SubsonicConfigDto::default());
        assert!(!config.enabled);
        assert!(!config.legacy_plaintext_auth);
        assert_eq!(config.ignored_articles, default_ignored_articles());
        assert!(config.transcoding);
        assert_eq!(config.max_transcodes, 4);
        assert_eq!(config, SubsonicConfig::default());
    }

    #[test]
    fn prepare_rejects_zero_max_transcodes() {
        let config = SubsonicConfig { enabled: true, max_transcodes: 0, ..SubsonicConfig::default() };
        let err = config.prepare().expect_err("zero cap must be rejected");
        assert_eq!(err.message(), "subsonic.max_transcodes must be at least 1");
    }

    #[test]
    fn prepare_rejects_lastfm_without_key_or_secret() {
        let enabled = |api_key: Option<String>, api_secret: Option<String>| SubsonicConfig {
            enabled: true,
            scrobbling: super::ScrobblingConfig {
                listenbrainz: super::ListenBrainzConfig::default(),
                lastfm: super::LastFmConfig { enabled: true, api_key, api_secret },
            },
            ..SubsonicConfig::default()
        };
        let message = "subsonic.scrobbling.lastfm requires api_key and api_secret when enabled";
        for config in [
            enabled(None, Some("secret".to_string())),
            enabled(Some("key".to_string()), None),
            enabled(Some("  ".to_string()), Some("secret".to_string())),
            enabled(Some("${env:LASTFM_KEY}".to_string()), Some("secret".to_string())),
        ] {
            let err = config.prepare().expect_err("incomplete lastfm must be rejected");
            assert_eq!(err.message(), message);
        }
        assert!(enabled(Some("key".to_string()), Some("secret".to_string())).prepare().is_ok());
        let disabled = SubsonicConfig::default();
        assert!(disabled.prepare().is_ok());
    }

    #[test]
    fn dto_conversion_trims_scrobbling_values_once() {
        let mut dto = sample_dto();
        dto.scrobbling.listenbrainz.api_url = "  http://127.0.0.1:9  ".to_string();
        dto.scrobbling.lastfm.api_key = Some("  key  ".to_string());
        dto.scrobbling.lastfm.api_secret = Some("  secret456 ".to_string());
        let config = SubsonicConfig::from(&dto);
        assert_eq!(config.scrobbling.listenbrainz.api_url, "http://127.0.0.1:9");
        assert_eq!(config.scrobbling.lastfm.api_key.as_deref(), Some("key"));
        assert_eq!(config.scrobbling.lastfm.api_secret.as_deref(), Some("secret456"));
    }

    #[test]
    fn prepare_accepts_positive_max_transcodes() {
        assert!(SubsonicConfig::default().prepare().is_ok());
        assert!(SubsonicConfig { max_transcodes: 1, ..SubsonicConfig::default() }.prepare().is_ok());
    }

    #[test]
    fn prepare_ignores_disabled_blocks() {
        let disabled = SubsonicConfig {
            max_transcodes: 0,
            scrobbling: super::ScrobblingConfig {
                listenbrainz: super::ListenBrainzConfig { enabled: true, api_url: String::new() },
                lastfm: super::LastFmConfig { enabled: true, api_key: None, api_secret: None },
            },
            ..SubsonicConfig::default()
        };
        assert!(disabled.prepare().is_ok(), "a disabled music API must not fail on its scrobbling blocks");
    }

    #[test]
    fn prepare_rejects_listenbrainz_without_parseable_url() {
        let with_url = |api_url: &str| SubsonicConfig {
            enabled: true,
            scrobbling: super::ScrobblingConfig {
                listenbrainz: super::ListenBrainzConfig { enabled: true, api_url: api_url.to_string() },
                lastfm: super::LastFmConfig::default(),
            },
            ..SubsonicConfig::default()
        };
        for url in ["", "   ", "not-a-url"] {
            let err = with_url(url).prepare().expect_err("an enabled ListenBrainz block needs a usable api_url");
            assert_eq!(err.message(), "subsonic.scrobbling.listenbrainz.api_url must be a valid URL when enabled");
        }
        assert!(with_url("https://api.listenbrainz.org").prepare().is_ok());
        assert!(with_url("  http://127.0.0.1:9  ").prepare().is_ok());
    }
}
