use crate::model::macros;
use shared::{
    error::TuliproxError,
    model::{default_web_player_max_conversions, default_web_player_max_streams, WebPlayerConfigDto},
};

/// Resolved web player settings of the running server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPlayerConfig {
    pub max_streams: u16,
    pub max_conversions: u16,
}

impl Default for WebPlayerConfig {
    fn default() -> Self {
        Self { max_streams: default_web_player_max_streams(), max_conversions: default_web_player_max_conversions() }
    }
}

impl WebPlayerConfig {
    /// Fails when `max_streams` is zero because no web player stream could start.
    /// `max_conversions == 0` is allowed and disables ffmpeg conversion.
    pub fn prepare(&self) -> Result<(), TuliproxError> {
        if self.max_streams == 0 {
            return Err(TuliproxError::ConfigBase("web_player.max_streams must be at least 1".to_string()));
        }
        Ok(())
    }
}

macros::from_impl!(WebPlayerConfig);

impl From<&WebPlayerConfigDto> for WebPlayerConfig {
    fn from(dto: &WebPlayerConfigDto) -> Self {
        Self { max_streams: dto.max_streams, max_conversions: dto.max_conversions }
    }
}

impl From<&WebPlayerConfig> for WebPlayerConfigDto {
    fn from(config: &WebPlayerConfig) -> Self {
        Self { max_streams: config.max_streams, max_conversions: config.max_conversions }
    }
}

#[cfg(test)]
mod tests {
    use super::WebPlayerConfig;
    use shared::model::WebPlayerConfigDto;

    #[test]
    fn dto_and_domain_round_trip() {
        let dto = WebPlayerConfigDto { max_streams: 16, max_conversions: 0 };
        let domain = WebPlayerConfig::from(&dto);
        assert_eq!(domain.max_streams, 16);
        assert_eq!(domain.max_conversions, 0);
        assert_eq!(WebPlayerConfig::from(dto.clone()), domain);
        assert_eq!(WebPlayerConfigDto::from(&domain), dto);

        let default_domain = WebPlayerConfig::from(&WebPlayerConfigDto::default());
        assert_eq!(default_domain, WebPlayerConfig::default());
        assert_eq!(default_domain.max_streams, 10);
        assert_eq!(default_domain.max_conversions, 2);
    }

    #[test]
    fn prepare_refuses_zero_max_streams_and_allows_zero_max_conversions() {
        assert!(WebPlayerConfig::default().prepare().is_ok());
        assert!(WebPlayerConfig { max_streams: 1, max_conversions: 0 }.prepare().is_ok());

        let invalid = WebPlayerConfig { max_streams: 0, max_conversions: 2 };
        let err = invalid.prepare().expect_err("zero max_streams must be refused");
        assert_eq!(err.message(), "web_player.max_streams must be at least 1");
    }
}
