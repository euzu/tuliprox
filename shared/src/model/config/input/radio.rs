//! Radio station configuration of a `music_radio` input.
//!
//! A station plays the music catalog entries that match its filter
//! as one continuous live stream. The input emits one live playlist
//! item per station; streaming that item never reaches a provider.

use crate::{
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::PatternTemplate,
    utils::{get_trimmed_string, Internable},
};
use std::{collections::HashSet, sync::Arc};

/// Walk order of one station collection.
#[derive(
    Debug,
    Copy,
    Clone,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RadioOrder {
    Sequential,
    #[default]
    Shuffle,
    Random,
}

impl RadioOrder {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Shuffle) }
}

/// Encoded audio format of one station.
#[derive(
    Debug,
    Copy,
    Clone,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum RadioFormat {
    #[default]
    Mp3,
    Aac,
}

impl RadioFormat {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Mp3) }
}

/// What a station pipeline does while nobody listens.
#[derive(
    Debug,
    Copy,
    Clone,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum_macros::Display,
    strum_macros::EnumString,
    strum_macros::EnumIter,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum RadioIdle {
    #[default]
    OnDemand,
    PauseOnIdle,
    KeepRunning,
}

impl RadioIdle {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::OnDemand) }
}

/// Lowest station bitrate in kbit/s.
pub const RADIO_BITRATE_MIN_KBPS: u16 = 64;
/// Highest station bitrate in kbit/s.
pub const RADIO_BITRATE_MAX_KBPS: u16 = 320;
/// The MPEG-1 Layer III bitrates inside the station range. An MP3
/// station outside this table encodes at a different rate than
/// configured, silently. AAC accepts every value in the range.
pub const RADIO_MP3_BITRATES_KBPS: [u16; 10] = [64, 80, 96, 112, 128, 160, 192, 224, 256, 320];

/// Whether one station bitrate is encodable exactly as configured
/// in the given format.
pub fn radio_bitrate_valid(format: RadioFormat, bitrate_kbps: u16) -> bool {
    if !(RADIO_BITRATE_MIN_KBPS..=RADIO_BITRATE_MAX_KBPS).contains(&bitrate_kbps) {
        return false;
    }
    format == RadioFormat::Aac || RADIO_MP3_BITRATES_KBPS.contains(&bitrate_kbps)
}

pub const fn default_radio_bitrate_kbps() -> u16 { 192 }

const fn is_default_radio_bitrate_kbps(value: &u16) -> bool { *value == default_radio_bitrate_kbps() }

/// One radio station of a `music_radio` input.
#[derive(Debug, Clone, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioStationDto {
    #[serde(with = "crate::utils::arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
    #[serde(default, skip_serializing_if = "RadioOrder::is_default")]
    pub order: RadioOrder,
    #[serde(default, skip_serializing_if = "RadioFormat::is_default")]
    pub format: RadioFormat,
    #[serde(default = "default_radio_bitrate_kbps", skip_serializing_if = "is_default_radio_bitrate_kbps")]
    pub bitrate_kbps: u16,
    #[serde(default, skip_serializing_if = "RadioIdle::is_default")]
    pub idle: RadioIdle,
}

impl PartialEq for RadioStationDto {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.logo == other.logo
            && self.filter == other.filter
            && self.order == other.order
            && self.format == other.format
            && self.bitrate_kbps == other.bitrate_kbps
            && self.idle == other.idle
    }
}

impl Default for RadioStationDto {
    fn default() -> Self {
        Self {
            name: "".intern(),
            logo: None,
            filter: None,
            t_filter: None,
            order: RadioOrder::default(),
            format: RadioFormat::default(),
            bitrate_kbps: default_radio_bitrate_kbps(),
            idle: RadioIdle::default(),
        }
    }
}

/// The `radio` block of a `music_radio` input.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RadioInputConfigDto {
    #[serde(default)]
    pub stations: Vec<RadioStationDto>,
}

/// Stable station id of one station: the encoded input name and
/// station name joined by a colon, which the encoding never emits.
pub fn radio_station_id(input_name: &str, station_name: &str) -> String {
    format!("{}::{}", super::encode_id_part(input_name), super::encode_id_part(station_name))
}

/// The input and station names of one station id.
pub fn parse_radio_station_id(id: &str) -> Option<(String, String)> {
    let (input, station) = id.split_once("::")?;
    Some((super::decode_id_part(input)?, super::decode_id_part(station)?))
}

/// Playlist URL of one station item. The stream handlers route this
/// scheme to the local station handler instead of a provider.
pub fn radio_station_url(station_id: &str) -> String { format!("radio://{station_id}") }

/// The station id of a station playlist URL, when `url` carries one.
pub fn radio_station_id_from_url(url: &str) -> Option<&str> {
    let id = url.strip_prefix("radio://")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

impl super::ConfigInputDto {
    /// Validates and normalizes the `radio` block: only a
    /// `music_radio` input carries one, station names are unique per
    /// input, bitrates stay inside the encoder range and the filter
    /// text parses with the shared filter DSL.
    pub(crate) fn prepare_radio_input(&mut self, templates: Option<&[PatternTemplate]>) -> Result<(), TuliproxError> {
        use super::InputType;
        if self.input_type != InputType::MusicRadio {
            if self.radio.is_some() {
                return Err(TuliproxError::ConfigInput(format!(
                    "radio configuration is only allowed for music_radio inputs (input: {})",
                    self.name
                )));
            }
            return Ok(());
        }
        let stations = self.radio.as_mut().map(|radio| &mut radio.stations).ok_or_else(|| {
            TuliproxError::ConfigInput(format!(
                "music_radio input requires at least one station (input: {})",
                self.name
            ))
        })?;
        if stations.is_empty() {
            return Err(TuliproxError::ConfigInput(format!(
                "music_radio input requires at least one station (input: {})",
                self.name
            )));
        }
        let mut seen = HashSet::new();
        for station in stations.iter_mut() {
            station.name = station.name.trim().intern();
            if station.name.is_empty() {
                return Err(TuliproxError::ConfigInput(format!(
                    "radio station name is mandatory (input: {})",
                    self.name
                )));
            }
            // The name rides in the icy-name response header, which
            // cannot carry a line break: a trimmed interior break
            // would only skip the header at stream time.
            if station.name.contains(['\n', '\r']) {
                let shown: String =
                    station.name.chars().map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c }).collect();
                return Err(TuliproxError::ConfigInput(format!(
                    "radio station '{shown}' name must not contain line breaks (input: {})",
                    self.name
                )));
            }
            if !seen.insert(station.name.to_lowercase()) {
                return Err(TuliproxError::ConfigInput(format!(
                    "duplicate radio station name '{}' (input: {})",
                    station.name, self.name
                )));
            }
            if !(RADIO_BITRATE_MIN_KBPS..=RADIO_BITRATE_MAX_KBPS).contains(&station.bitrate_kbps) {
                return Err(TuliproxError::ConfigInput(format!(
                    "radio station '{}' bitrate_kbps must be between {RADIO_BITRATE_MIN_KBPS} and \
                     {RADIO_BITRATE_MAX_KBPS} (input: {})",
                    station.name, self.name
                )));
            }
            if station.format == RadioFormat::Mp3 && !RADIO_MP3_BITRATES_KBPS.contains(&station.bitrate_kbps) {
                let allowed: Vec<String> = RADIO_MP3_BITRATES_KBPS.iter().map(u16::to_string).collect();
                return Err(TuliproxError::ConfigInput(format!(
                    "radio station '{}' bitrate_kbps for format mp3 must be one of {} (input: {})",
                    station.name,
                    allowed.join(", "),
                    self.name
                )));
            }
            station.logo = get_trimmed_string(station.logo.as_deref());
            station.filter = get_trimmed_string(station.filter.as_deref());
            station.t_filter = station
                .filter
                .as_deref()
                .map(|filter| {
                    get_filter(filter, templates).map_err(|err| {
                        TuliproxError::ConfigInput(format!(
                            "radio station '{}' has an invalid filter: {err} (input: {})",
                            station.name, self.name
                        ))
                    })
                })
                .transpose()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InputType;

    fn radio_input(yaml: &str) -> Result<super::super::ConfigInputDto, String> {
        let mut dto: super::super::ConfigInputDto = serde_saphyr::from_str(yaml).map_err(|e| e.to_string())?;
        dto.prepare(0, false, &HashSet::new(), None).map_err(|e| e.to_string())?;
        Ok(dto)
    }

    #[test]
    fn station_defaults_fill_order_format_bitrate_and_idle() {
        let dto = radio_input("name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n").unwrap();
        let station = dto.radio.as_ref().unwrap().stations[0].clone();
        assert_eq!(station.name.as_ref(), "Jazz");
        assert_eq!(station.order, RadioOrder::Shuffle);
        assert_eq!(station.format, RadioFormat::Mp3);
        assert_eq!(station.bitrate_kbps, 192);
        assert_eq!(station.idle, RadioIdle::OnDemand);
        assert_eq!(station.logo, None);
        assert_eq!(station.filter, None);
    }

    #[test]
    fn station_explicit_values_round_trip() {
        let dto = radio_input(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Loud\n      logo: https://example.invalid/logo.png\n      filter: Genre = \"Rock\"\n      order: sequential\n      format: aac\n      bitrate_kbps: 320\n      idle: keep_running\n",
        )
        .unwrap();
        let station = &dto.radio.as_ref().unwrap().stations[0];
        assert_eq!(station.logo.as_deref(), Some("https://example.invalid/logo.png"));
        assert_eq!(station.filter.as_deref(), Some("Genre = \"Rock\""));
        assert_eq!(station.order, RadioOrder::Sequential);
        assert_eq!(station.format, RadioFormat::Aac);
        assert_eq!(station.bitrate_kbps, 320);
        assert_eq!(station.idle, RadioIdle::KeepRunning);
        let json = serde_json::to_value(dto.clone()).unwrap();
        assert_eq!(json["type"], "music_radio");
        assert_eq!(json["radio"]["stations"][0]["name"], "Loud");
        let back: super::super::ConfigInputDto = serde_json::from_value(json).unwrap();
        assert_eq!(back, dto);
    }

    #[test]
    fn duplicate_station_names_are_rejected_with_exact_error() {
        let err =
            radio_input("name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n    - name: Jazz\n")
                .unwrap_err();
        assert_eq!(err, "config input error: duplicate radio station name 'Jazz' (input: radio)");
    }

    #[test]
    fn station_names_differing_only_by_case_are_rejected() {
        let err =
            radio_input("name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n    - name: jazz\n")
                .unwrap_err();
        assert_eq!(err, "config input error: duplicate radio station name 'jazz' (input: radio)");
    }

    #[test]
    fn mp3_bitrate_outside_the_layer_three_table_is_rejected() {
        let err = radio_input(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      bitrate_kbps: 65\n",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "config input error: radio station 'Jazz' bitrate_kbps for format mp3 must be one of \
             64, 80, 96, 112, 128, 160, 192, 224, 256, 320 (input: radio)"
        );
        for bitrate in RADIO_MP3_BITRATES_KBPS {
            assert!(radio_bitrate_valid(RadioFormat::Mp3, bitrate), "mp3 {bitrate} is a table rate");
        }
        assert!(!radio_bitrate_valid(RadioFormat::Mp3, 65));
        assert!(radio_bitrate_valid(RadioFormat::Aac, 65), "aac accepts every rate in the range");
        assert!(!radio_bitrate_valid(RadioFormat::Aac, 63));
        let yaml = "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      format: aac\n      bitrate_kbps: 65\n";
        let input = radio_input(yaml).expect("aac at 65 kbit/s prepares");
        assert_eq!(input.radio.as_ref().expect("radio block").stations[0].bitrate_kbps, 65);
    }

    #[test]
    fn bitrate_outside_the_encoder_range_is_rejected_with_exact_error() {
        for bitrate in [63, 321] {
            let yaml = format!(
                "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      bitrate_kbps: {bitrate}\n"
            );
            let err = radio_input(&yaml).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "config input error: radio station 'Jazz' bitrate_kbps must be between {RADIO_BITRATE_MIN_KBPS} and \
                     {RADIO_BITRATE_MAX_KBPS} (input: radio)"
                )
            );
        }
    }

    #[test]
    fn unknown_order_is_rejected_at_parse_time() {
        let err = radio_input(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      order: sideways\n",
        )
        .unwrap_err();
        assert!(err.contains("sideways"), "the parse error names the value: {err}");
    }

    #[test]
    fn radio_block_on_a_non_radio_input_is_rejected() {
        let err = radio_input(
            "name: plain\ntype: m3u\nurl: https://example.invalid/list.m3u\nradio:\n  stations:\n    - name: Jazz\n",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "config input error: radio configuration is only allowed for music_radio inputs (input: plain)"
        );
    }

    #[test]
    fn music_radio_without_stations_is_rejected() {
        let err = radio_input("name: radio\ntype: music_radio\n").unwrap_err();
        assert_eq!(err, "config input error: music_radio input requires at least one station (input: radio)");
        let err = radio_input("name: radio\ntype: music_radio\nradio:\n  stations: []\n").unwrap_err();
        assert_eq!(err, "config input error: music_radio input requires at least one station (input: radio)");
    }

    #[test]
    fn invalid_station_filter_is_rejected_with_station_name() {
        let err = radio_input(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      filter: \"Genre == \"\n",
        )
        .unwrap_err();
        assert!(err.contains("radio station 'Jazz' has an invalid filter"), "{err}");
        assert!(err.contains("(input: radio)"), "{err}");
    }

    #[test]
    fn station_name_with_a_line_break_is_rejected() {
        let err = radio_input("name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: \"Jazz\\nNight\"\n")
            .unwrap_err();
        assert!(err.contains("radio station"), "{err}");
        assert!(err.contains("(input: radio)"), "{err}");
        let err = radio_input("name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: \"Jazz\\rNight\"\n")
            .unwrap_err();
        assert!(err.contains("radio station"), "{err}");
    }

    #[test]
    fn station_id_is_stable_and_reversible() {
        let id = radio_station_id("My Radio", "Jazz/Fusion Night");
        assert_eq!(id, "My%20Radio::Jazz%2FFusion%20Night");
        assert_eq!(parse_radio_station_id(&id), Some(("My Radio".to_string(), "Jazz/Fusion Night".to_string())));
        assert_eq!(radio_station_url(&id), "radio://My%20Radio::Jazz%2FFusion%20Night");
        assert_eq!(radio_station_id_from_url(&radio_station_url(&id)), Some(id.as_str()));
        assert_eq!(radio_station_id_from_url("https://example.invalid/x"), None);
        assert_eq!(radio_station_id_from_url("radio://"), None);
        assert_eq!(InputType::MusicRadio.to_string(), "music_radio");
    }

    #[test]
    fn decode_id_part_rejects_a_plus_sign_in_an_escape() {
        assert_eq!(parse_radio_station_id("%+1::Jazz"), None);
        assert_eq!(parse_radio_station_id("%41::Jazz"), Some(("A".to_string(), "Jazz".to_string())));
    }

    #[test]
    fn station_filter_uses_config_templates() {
        let mut templates = vec![crate::model::PatternTemplate {
            name: "JAZZ".to_string(),
            value: crate::model::TemplateValue::Single(r#"Genre = "Jazz""#.to_string()),
            placeholder: String::new(),
        }];
        let prepared = crate::foundation::prepare_templates(&mut templates).expect("templates prepare");
        let mut dto: super::super::ConfigInputDto = serde_saphyr::from_str(
            "name: radio\ntype: music_radio\nradio:\n  stations:\n    - name: Jazz\n      filter: \"!JAZZ!\"\n",
        )
        .expect("yaml parses");
        dto.prepare(0, false, &HashSet::new(), Some(&prepared)).expect("templated filter prepares");
    }
}
