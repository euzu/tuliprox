use crate::defaults::{default_as_true, default_ignored_articles, is_default_ignored_articles, is_false, is_true};

/// Default cap on concurrent ffmpeg transcodes.
pub const fn default_max_transcodes() -> u16 { 4 }

/// Default days a missed artist image lookup stays stored.
pub const fn default_artist_images_cache_days() -> u32 { 30 }

const fn is_default_max_transcodes(value: &u16) -> bool { *value == default_max_transcodes() }

fn is_default_artist_images_cache_days(value: &u32) -> bool { *value == default_artist_images_cache_days() }

/// Default `ListenBrainz` API base URL.
pub const fn default_listenbrainz_api_url() -> &'static str { "https://api.listenbrainz.org" }

fn default_listenbrainz_url() -> String { default_listenbrainz_api_url().to_string() }

fn is_default_listenbrainz_api_url(value: &String) -> bool { value == default_listenbrainz_api_url() }

/// `ListenBrainz` forwarding settings. Users keep their own token in
/// their Subsonic state; this block only switches the service on.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ListenBrainzConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,

    /// Base URL of the `ListenBrainz` API.
    #[serde(default = "default_listenbrainz_url", skip_serializing_if = "is_default_listenbrainz_api_url")]
    pub api_url: String,
}

impl Default for ListenBrainzConfigDto {
    fn default() -> Self { Self { enabled: false, api_url: default_listenbrainz_api_url().to_string() } }
}

impl ListenBrainzConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool { !self.enabled && is_default_listenbrainz_api_url(&self.api_url) }
}

/// `Last.fm` forwarding settings. The key and secret are deployment
/// secrets: config files resolve `${env:VAR}` references in them, so
/// the values can stay out of the file itself.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LastFmConfigDto {
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_secret: Option<String>,
}

impl LastFmConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool { !self.enabled && self.api_key.is_none() && self.api_secret.is_none() }

    /// Replace literal credentials with [`super::REDACTED_SECRET`].
    /// An `${env:VAR}` reference stays visible: it holds no secret.
    pub fn redact_secrets(&mut self) {
        for value in [&mut self.api_key, &mut self.api_secret] {
            if let Some(secret) = value.as_mut() {
                let trimmed = secret.trim();
                if !trimmed.is_empty() && !is_env_reference(trimmed) {
                    *secret = super::REDACTED_SECRET.to_string();
                }
            }
        }
    }

    /// Put back any credential the client returned still redacted.
    pub fn restore_redacted_secrets(&mut self, current: &Self) {
        for (incoming, stored) in [(&mut self.api_key, &current.api_key), (&mut self.api_secret, &current.api_secret)] {
            if incoming.as_deref().is_some_and(|value| value.trim() == super::REDACTED_SECRET) {
                if let Some(stored) = stored {
                    *incoming = Some(stored.clone());
                }
            }
        }
    }
}

/// Artist image lookups at `TheAudioDB` and fanart.tv. A source is
/// used when its key is set; there is no extra switch. The keys are
/// deployment secrets, like the Last.fm credentials above.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ArtistImagesConfigDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theaudiodb_api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fanart_api_key: Option<String>,

    /// Days a stored miss stays fresh before it is asked again.
    /// Must be at least 1.
    #[serde(default = "default_artist_images_cache_days", skip_serializing_if = "is_default_artist_images_cache_days")]
    pub cache_days: u32,
}

impl Default for ArtistImagesConfigDto {
    fn default() -> Self {
        Self { theaudiodb_api_key: None, fanart_api_key: None, cache_days: default_artist_images_cache_days() }
    }
}

impl ArtistImagesConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.theaudiodb_api_key.is_none()
            && self.fanart_api_key.is_none()
            && is_default_artist_images_cache_days(&self.cache_days)
    }

    /// Replace literal keys with [`super::REDACTED_SECRET`].
    /// An `${env:VAR}` reference stays visible: it holds no secret.
    pub fn redact_secrets(&mut self) {
        for value in [&mut self.theaudiodb_api_key, &mut self.fanart_api_key] {
            if let Some(secret) = value.as_mut() {
                let trimmed = secret.trim();
                if !trimmed.is_empty() && !is_env_reference(trimmed) {
                    *secret = super::REDACTED_SECRET.to_string();
                }
            }
        }
    }

    /// Put back any key the client returned still redacted.
    pub fn restore_redacted_secrets(&mut self, current: &Self) {
        for (incoming, stored) in [
            (&mut self.theaudiodb_api_key, &current.theaudiodb_api_key),
            (&mut self.fanart_api_key, &current.fanart_api_key),
        ] {
            if incoming.as_deref().is_some_and(|value| value.trim() == super::REDACTED_SECRET) {
                if let Some(stored) = stored {
                    *incoming = Some(stored.clone());
                }
            }
        }
    }
}

fn is_env_reference(text: &str) -> bool {
    crate::utils::CONSTANTS.re_env_var.find(text).is_some_and(|found| found.start() == 0 && found.end() == text.len())
}

/// External scrobbling services the Subsonic API forwards to.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq, Default)]
#[serde(deny_unknown_fields)]
pub struct ScrobblingConfigDto {
    #[serde(default, skip_serializing_if = "ListenBrainzConfigDto::is_empty")]
    pub listenbrainz: ListenBrainzConfigDto,

    #[serde(default, skip_serializing_if = "LastFmConfigDto::is_empty")]
    pub lastfm: LastFmConfigDto,
}

impl ScrobblingConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool { self.listenbrainz.is_empty() && self.lastfm.is_empty() }
}

/// Settings for the Subsonic-compatible music API.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubsonicConfigDto {
    /// Serve the music API at `/rest` on the server root, independent of the web UI path.
    #[serde(default, skip_serializing_if = "is_false")]
    pub enabled: bool,

    /// Accept legacy plain-text password authentication. Off by default
    /// because passwords in URLs end up in logs and browser history.
    #[serde(default, skip_serializing_if = "is_false")]
    pub legacy_plaintext_auth: bool,

    /// Space-separated articles stripped from the front of sort names when
    /// the index letter is computed. An empty value disables stripping.
    #[serde(default = "default_ignored_articles", skip_serializing_if = "is_default_ignored_articles")]
    pub ignored_articles: String,

    /// Transcode streams with ffmpeg when a client asks for another
    /// format or a lower bit rate. Off means every stream serves the
    /// stored file as is.
    #[serde(default = "default_as_true", skip_serializing_if = "is_true")]
    pub transcoding: bool,

    /// Cap on concurrent ffmpeg transcodes. Must be at least 1.
    #[serde(default = "default_max_transcodes", skip_serializing_if = "is_default_max_transcodes")]
    pub max_transcodes: u16,

    /// Forwarding of scrobbles to external services.
    #[serde(default, skip_serializing_if = "ScrobblingConfigDto::is_empty")]
    pub scrobbling: ScrobblingConfigDto,

    /// Artist images from `TheAudioDB` and fanart.tv.
    #[serde(default, skip_serializing_if = "ArtistImagesConfigDto::is_empty")]
    pub artist_images: ArtistImagesConfigDto,
}

impl Default for SubsonicConfigDto {
    fn default() -> Self {
        Self {
            enabled: false,
            legacy_plaintext_auth: false,
            ignored_articles: default_ignored_articles(),
            transcoding: true,
            max_transcodes: default_max_transcodes(),
            scrobbling: ScrobblingConfigDto::default(),
            artist_images: ArtistImagesConfigDto::default(),
        }
    }
}

impl SubsonicConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.enabled
            && !self.legacy_plaintext_auth
            && is_default_ignored_articles(&self.ignored_articles)
            && self.transcoding
            && is_default_max_transcodes(&self.max_transcodes)
            && self.scrobbling.is_empty()
            && self.artist_images.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto};
    use crate::defaults::default_ignored_articles;

    #[test]
    fn default_is_disabled_and_empty() {
        let dto = SubsonicConfigDto::default();
        assert!(!dto.enabled);
        assert!(!dto.legacy_plaintext_auth);
        assert_eq!(dto.ignored_articles, default_ignored_articles());
        assert!(dto.transcoding);
        assert_eq!(dto.max_transcodes, 4);
        assert_eq!(dto.artist_images.cache_days, 30);
        assert!(dto.is_empty());
    }

    #[test]
    fn enabled_block_is_not_empty() {
        let dto = SubsonicConfigDto { enabled: true, ..SubsonicConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn legacy_auth_alone_is_not_empty() {
        let dto = SubsonicConfigDto { legacy_plaintext_auth: true, ..SubsonicConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn custom_articles_alone_are_not_empty() {
        let dto = SubsonicConfigDto { ignored_articles: "The".to_string(), ..SubsonicConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn transcoding_off_alone_is_not_empty() {
        let dto = SubsonicConfigDto { transcoding: false, ..SubsonicConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn custom_max_transcodes_alone_is_not_empty() {
        let dto = SubsonicConfigDto { max_transcodes: 2, ..SubsonicConfigDto::default() };
        assert!(!dto.is_empty());
    }

    #[test]
    fn round_trip_preserves_all_fields() {
        let dto = SubsonicConfigDto {
            enabled: true,
            legacy_plaintext_auth: true,
            ignored_articles: "The El".to_string(),
            transcoding: false,
            max_transcodes: 2,
            scrobbling: ScrobblingConfigDto {
                listenbrainz: ListenBrainzConfigDto { enabled: true, api_url: "http://127.0.0.1:9".to_string() },
                lastfm: super::LastFmConfigDto {
                    enabled: true,
                    api_key: Some("key".to_string()),
                    api_secret: Some("secret".to_string()),
                },
            },
            artist_images: super::ArtistImagesConfigDto {
                theaudiodb_api_key: Some("adb-key".to_string()),
                fanart_api_key: Some("fanart-key".to_string()),
                cache_days: 45,
            },
        };
        let json = serde_json::to_string(&dto).expect("serialize");
        let parsed: SubsonicConfigDto = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(parsed, dto);
    }

    #[test]
    fn default_serializes_without_fields() {
        let json = serde_json::to_string(&SubsonicConfigDto::default()).expect("serialize");
        assert_eq!(json, "{}");
        let parsed: SubsonicConfigDto = serde_json::from_str("{}").expect("deserialize empty");
        assert_eq!(parsed, SubsonicConfigDto::default());
    }

    #[test]
    fn missing_transcode_fields_parse_to_defaults() {
        let parsed: SubsonicConfigDto = serde_json::from_str("{\"enabled\":true}").expect("deserialize");
        assert!(parsed.transcoding);
        assert_eq!(parsed.max_transcodes, 4);
    }

    #[test]
    fn lastfm_redact_and_restore_round_trip() {
        use super::LastFmConfigDto;
        let stored = LastFmConfigDto {
            enabled: true,
            api_key: Some("key-123".to_string()),
            api_secret: Some("s3cr3t".to_string()),
        };
        let mut shown = stored.clone();
        shown.redact_secrets();
        assert_eq!(shown.api_key.as_deref(), Some(super::super::REDACTED_SECRET));
        assert_eq!(shown.api_secret.as_deref(), Some(super::super::REDACTED_SECRET));
        shown.restore_redacted_secrets(&stored);
        assert_eq!(shown, stored);

        let mut referenced = LastFmConfigDto {
            enabled: true,
            api_key: Some("${env:NC1_LFM_KEY}".to_string()),
            api_secret: Some("${env:NC1_LFM_SECRET}".to_string()),
        };
        referenced.redact_secrets();
        assert_eq!(referenced.api_key.as_deref(), Some("${env:NC1_LFM_KEY}"));
        assert_eq!(referenced.api_secret.as_deref(), Some("${env:NC1_LFM_SECRET}"));

        let mut blank = LastFmConfigDto { enabled: true, api_key: Some("  ".to_string()), api_secret: None };
        blank.redact_secrets();
        assert_eq!(blank.api_key.as_deref(), Some("  "));
        assert_eq!(blank.api_secret, None);
    }

    #[test]
    fn artist_image_keys_redact_and_restore_round_trip() {
        use super::ArtistImagesConfigDto;
        let stored = ArtistImagesConfigDto {
            theaudiodb_api_key: Some("adb-123".to_string()),
            fanart_api_key: Some("fanart-456".to_string()),
            cache_days: 30,
        };
        let mut shown = stored.clone();
        shown.redact_secrets();
        assert_eq!(shown.theaudiodb_api_key.as_deref(), Some(super::super::REDACTED_SECRET));
        assert_eq!(shown.fanart_api_key.as_deref(), Some(super::super::REDACTED_SECRET));
        shown.restore_redacted_secrets(&stored);
        assert_eq!(shown, stored);

        let mut referenced = ArtistImagesConfigDto {
            theaudiodb_api_key: Some("${env:NC1_ADB_KEY}".to_string()),
            fanart_api_key: Some("${env:NC1_FANART_KEY}".to_string()),
            cache_days: 30,
        };
        referenced.redact_secrets();
        assert_eq!(referenced.theaudiodb_api_key.as_deref(), Some("${env:NC1_ADB_KEY}"));
        assert_eq!(referenced.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

        let mut blank = ArtistImagesConfigDto { theaudiodb_api_key: Some("  ".to_string()), ..Default::default() };
        blank.redact_secrets();
        assert_eq!(blank.theaudiodb_api_key.as_deref(), Some("  "));
        assert_eq!(blank.fanart_api_key, None);
    }

    #[test]
    fn artist_images_alone_is_not_empty() {
        let mut dto = SubsonicConfigDto::default();
        dto.artist_images.theaudiodb_api_key = Some("adb-key".to_string());
        assert!(!dto.is_empty());
        let mut dto = SubsonicConfigDto::default();
        dto.artist_images.cache_days = 7;
        assert!(!dto.is_empty());
    }

    #[test]
    fn scrobbling_alone_is_not_empty() {
        let mut dto = SubsonicConfigDto::default();
        dto.scrobbling.listenbrainz.enabled = true;
        assert!(!dto.is_empty());
        let mut dto = SubsonicConfigDto::default();
        dto.scrobbling.lastfm.enabled = true;
        assert!(!dto.is_empty());
    }

    #[test]
    fn missing_scrobbling_parses_to_default() {
        let parsed: SubsonicConfigDto = serde_json::from_str("{\"enabled\":true}").expect("deserialize");
        assert!(parsed.scrobbling.is_empty());
        assert!(!parsed.scrobbling.listenbrainz.enabled);
        assert_eq!(parsed.scrobbling.listenbrainz.api_url, "https://api.listenbrainz.org");
        assert_eq!(parsed.scrobbling.lastfm.api_key, None);
        let json = serde_json::to_string(&parsed).expect("serialize");
        assert!(!json.contains("scrobbling"), "default scrobbling stays out: {json}");
    }

    #[test]
    fn missing_articles_field_parses_to_default() {
        let parsed: SubsonicConfigDto = serde_json::from_str("{\"enabled\":true}").expect("deserialize");
        assert!(parsed.enabled);
        assert_eq!(parsed.ignored_articles, default_ignored_articles());
    }
}
