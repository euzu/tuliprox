use crate::error::TuliproxError;

/// Default cap on total concurrent web player streams.
pub const fn default_web_player_max_streams() -> u16 { 10 }

/// Default cap on concurrent ffmpeg conversions for the web player.
pub const fn default_web_player_max_conversions() -> u16 { 2 }

const fn is_default_web_player_max_streams(value: &u16) -> bool { *value == default_web_player_max_streams() }

const fn is_default_web_player_max_conversions(value: &u16) -> bool { *value == default_web_player_max_conversions() }

/// Settings for the web player page (`web_player:` in `config.yml`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WebPlayerConfigDto {
    /// Total concurrent web player streams. Must be at least 1.
    #[serde(default = "default_web_player_max_streams", skip_serializing_if = "is_default_web_player_max_streams")]
    pub max_streams: u16,

    /// Concurrent ffmpeg conversions for web player streams. 0 disables conversion.
    #[serde(
        default = "default_web_player_max_conversions",
        skip_serializing_if = "is_default_web_player_max_conversions"
    )]
    pub max_conversions: u16,
}

impl Default for WebPlayerConfigDto {
    fn default() -> Self {
        Self { max_streams: default_web_player_max_streams(), max_conversions: default_web_player_max_conversions() }
    }
}

impl WebPlayerConfigDto {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        is_default_web_player_max_streams(&self.max_streams)
            && is_default_web_player_max_conversions(&self.max_conversions)
    }

    pub fn clean(&mut self) {}

    pub fn validate(&self) -> Result<(), TuliproxError> {
        if self.max_streams == 0 {
            return Err(TuliproxError::ConfigBase("web_player.max_streams must be at least 1".to_string()));
        }
        Ok(())
    }

    pub fn prepare(&mut self) -> Result<(), TuliproxError> {
        self.clean();
        self.validate()
    }
}

#[cfg(test)]
mod tests {
    use super::WebPlayerConfigDto;

    #[test]
    fn default_has_expected_limits_and_is_empty() {
        let dto = WebPlayerConfigDto::default();
        assert_eq!(dto.max_streams, 10);
        assert_eq!(dto.max_conversions, 2);
        assert!(dto.is_empty());
    }

    #[test]
    fn custom_values_are_not_empty() {
        assert!(!WebPlayerConfigDto { max_streams: 5, ..WebPlayerConfigDto::default() }.is_empty());
        assert!(!WebPlayerConfigDto { max_conversions: 0, ..WebPlayerConfigDto::default() }.is_empty());
    }

    #[test]
    fn round_trip_with_defaults_omits_default_fields() {
        let default_json = serde_json::to_string(&WebPlayerConfigDto::default()).expect("serialize default");
        assert_eq!(default_json, "{}");
        let parsed_default: WebPlayerConfigDto = serde_json::from_str("{}").expect("deserialize empty");
        assert_eq!(parsed_default, WebPlayerConfigDto::default());

        let partial: WebPlayerConfigDto = serde_json::from_str("{\"max_conversions\":0}").expect("deserialize partial");
        assert_eq!(partial.max_streams, 10);
        assert_eq!(partial.max_conversions, 0);
        let partial_json = serde_json::to_string(&partial).expect("serialize partial");
        assert_eq!(partial_json, "{\"max_conversions\":0}");

        let custom = WebPlayerConfigDto { max_streams: 20, max_conversions: 4 };
        let custom_json = serde_json::to_string(&custom).expect("serialize custom");
        let parsed_custom: WebPlayerConfigDto = serde_json::from_str(&custom_json).expect("deserialize custom");
        assert_eq!(parsed_custom, custom);
    }

    #[test]
    fn validate_refuses_zero_max_streams_and_allows_zero_max_conversions() {
        let invalid = WebPlayerConfigDto { max_streams: 0, ..WebPlayerConfigDto::default() };
        let err = invalid.validate().expect_err("max_streams 0 must be refused");
        assert_eq!(err.message(), "web_player.max_streams must be at least 1");

        let no_conversions = WebPlayerConfigDto { max_streams: 4, max_conversions: 0 };
        assert!(no_conversions.validate().is_ok());
    }

    #[test]
    fn unknown_field_is_rejected() {
        assert!(serde_json::from_str::<WebPlayerConfigDto>("{\"unknown\":1}").is_err());
    }
}
