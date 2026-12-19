//! TV channel configuration of a `tv_channel` input.
//!
//! A channel plays the video catalog entries that match its schedule
//! as one continuous live stream. The input emits one live playlist
//! item per channel; the channel guide comes from its playout.

use crate::{
    error::TuliproxError,
    foundation::{get_filter, Filter},
    model::PatternTemplate,
    utils::{get_trimmed_string, Internable},
};
use std::{collections::HashSet, sync::Arc};

/// Walk order of one schedule item collection.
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
pub enum TvOrder {
    #[default]
    Chronological,
    SeasonEpisode,
    Shuffled,
    Random,
}

impl TvOrder {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Chronological) }
}

/// What a channel pipeline does while nobody watches.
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
pub enum TvIdle {
    #[default]
    OnDemand,
    KeepRunning,
}

impl TvIdle {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::OnDemand) }
}

/// Hardware acceleration of the channel encoder.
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
pub enum TvHwaccel {
    #[default]
    None,
    Vaapi,
    Nvenc,
    Qsv,
    Videotoolbox,
}

impl TvHwaccel {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::None) }
}

/// Output resolution of one channel.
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
pub enum TvResolution {
    #[serde(rename = "1920x1080")]
    #[strum(serialize = "1920x1080")]
    H1080,
    #[default]
    #[serde(rename = "1280x720")]
    #[strum(serialize = "1280x720")]
    H720,
}

impl TvResolution {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::H720) }
}

/// Built-in slate shown when nothing else fills a gap.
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
pub enum TvSlate {
    #[default]
    ErrorSlate,
}

impl TvSlate {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::ErrorSlate) }
}

/// Simple schedule modes written as bare words.
#[derive(Debug, Copy, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvScheduleModeSimple {
    #[default]
    One,
    Flood,
}

/// How many items one schedule item block plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum TvScheduleModeDto {
    Multiple { multiple: u32 },
    Duration { duration: u32 },
    Simple(TvScheduleModeSimple),
}

/// Fails when a schedule mapping carries any key after the first one.
fn finish_schedule_map<'a, A>(map: &mut A) -> Result<(), A::Error>
where
    A: serde::de::MapAccess<'a>,
{
    if map.next_key::<String>()?.is_some() {
        return Err(serde::de::Error::custom("unknown field in schedule mapping"));
    }
    Ok(())
}

impl<'de> serde::Deserialize<'de> for TvScheduleModeDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Visitor;
        struct ModeVisitor;
        impl<'de> Visitor<'de> for ModeVisitor {
            type Value = TvScheduleModeDto;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a schedule mode word or a single-key mode mapping")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                use serde::Deserialize as _;
                TvScheduleModeSimple::deserialize(serde::de::value::StrDeserializer::<E>::new(value))
                    .map(TvScheduleModeDto::Simple)
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(serde::de::Error::custom("empty schedule mode mapping"));
                };
                let result = match key.as_str() {
                    "multiple" => TvScheduleModeDto::Multiple { multiple: map.next_value()? },
                    "duration" => TvScheduleModeDto::Duration { duration: map.next_value()? },
                    other => return Err(serde::de::Error::custom(format!("unknown schedule mode field '{other}'"))),
                };
                finish_schedule_map(&mut map)?;
                Ok(result)
            }
        }
        deserializer.deserialize_any(ModeVisitor)
    }
}

impl Default for TvScheduleModeDto {
    fn default() -> Self { Self::Simple(TvScheduleModeSimple::One) }
}

impl TvScheduleModeDto {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Simple(TvScheduleModeSimple::One)) }
}

/// When one schedule item block starts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TvScheduleStartSimple {
    #[default]
    Dynamic,
}

/// Block start written as a bare word or a fixed `HH:MM` time.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum TvScheduleStartDto {
    Fixed { fixed: String },
    Simple(TvScheduleStartSimple),
}

impl<'de> serde::Deserialize<'de> for TvScheduleStartDto {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Visitor;
        struct StartVisitor;
        impl<'de> Visitor<'de> for StartVisitor {
            type Value = TvScheduleStartDto;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a schedule start word or a fixed-start mapping")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                use serde::Deserialize as _;
                TvScheduleStartSimple::deserialize(serde::de::value::StrDeserializer::<E>::new(value))
                    .map(TvScheduleStartDto::Simple)
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                self.visit_str(&value)
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let Some(key) = map.next_key::<String>()? else {
                    return Err(serde::de::Error::custom("empty schedule start mapping"));
                };
                if key != "fixed" {
                    return Err(serde::de::Error::custom(format!("unknown schedule start field '{key}'")));
                }
                let result = TvScheduleStartDto::Fixed { fixed: map.next_value()? };
                finish_schedule_map(&mut map)?;
                Ok(result)
            }
        }
        deserializer.deserialize_any(StartVisitor)
    }
}

impl Default for TvScheduleStartDto {
    fn default() -> Self { Self::Simple(TvScheduleStartSimple::Dynamic) }
}

impl TvScheduleStartDto {
    pub fn is_default(value: &Self) -> bool { matches!(value, Self::Simple(TvScheduleStartSimple::Dynamic)) }
}

/// A schedule item collection: the video catalog entries a filter selects.
#[derive(Debug, Clone, Default, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvCollectionDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
}

impl PartialEq for TvCollectionDto {
    fn eq(&self, other: &Self) -> bool { self.filter == other.filter }
}

/// One ordered schedule item of a channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvScheduleItemDto {
    #[serde(default)]
    pub collection: TvCollectionDto,
    #[serde(default, skip_serializing_if = "TvOrder::is_default")]
    pub order: TvOrder,
    #[serde(default, skip_serializing_if = "TvScheduleModeDto::is_default")]
    pub mode: TvScheduleModeDto,
    #[serde(default, skip_serializing_if = "TvScheduleStartDto::is_default")]
    pub start: TvScheduleStartDto,
}

/// Gap filling of one channel.
#[derive(Debug, Clone, Default, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvFillerDto {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(skip)]
    pub t_filter: Option<Filter>,
    #[serde(default, skip_serializing_if = "TvSlate::is_default")]
    pub slate: TvSlate,
}

impl PartialEq for TvFillerDto {
    fn eq(&self, other: &Self) -> bool { self.filter == other.filter && self.slate == other.slate }
}

/// Highest channel number a tv channel may carry.
pub const TV_CHANNEL_NUMBER_MAX: u32 = 99_999;

pub const fn default_tv_video_bitrate_kbps() -> u32 { 4000 }

const fn is_default_tv_video_bitrate_kbps(value: &u32) -> bool { *value == default_tv_video_bitrate_kbps() }

pub const fn default_tv_audio_bitrate_kbps() -> u32 { 192 }

const fn is_default_tv_audio_bitrate_kbps(value: &u32) -> bool { *value == default_tv_audio_bitrate_kbps() }

/// Output profile of one channel. Streaming uses it in a later slice.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvProfileDto {
    #[serde(default, skip_serializing_if = "TvResolution::is_default")]
    pub resolution: TvResolution,
    #[serde(default = "default_tv_video_bitrate_kbps", skip_serializing_if = "is_default_tv_video_bitrate_kbps")]
    pub video_bitrate_kbps: u32,
    #[serde(default = "default_tv_audio_bitrate_kbps", skip_serializing_if = "is_default_tv_audio_bitrate_kbps")]
    pub audio_bitrate_kbps: u32,
}

impl Default for TvProfileDto {
    fn default() -> Self {
        Self {
            resolution: TvResolution::default(),
            video_bitrate_kbps: default_tv_video_bitrate_kbps(),
            audio_bitrate_kbps: default_tv_audio_bitrate_kbps(),
        }
    }
}

/// One TV channel of a `tv_channel` input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TvChannelDto {
    #[serde(with = "crate::utils::arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    #[serde(default)]
    pub schedule: Vec<TvScheduleItemDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filler: Option<TvFillerDto>,
    #[serde(default, skip_serializing_if = "TvIdle::is_default")]
    pub idle: TvIdle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<TvProfileDto>,
    #[serde(default, skip_serializing_if = "TvHwaccel::is_default")]
    pub hwaccel: TvHwaccel,
}

impl Default for TvChannelDto {
    fn default() -> Self {
        Self {
            name: "".intern(),
            number: None,
            logo: None,
            time_zone: None,
            schedule: Vec::new(),
            filler: None,
            idle: TvIdle::default(),
            profile: None,
            hwaccel: TvHwaccel::default(),
        }
    }
}

/// Stable channel id of one channel: the encoded input name and
/// channel name joined by a colon, which the encoding never emits.
pub fn tv_channel_id(input_name: &str, channel_name: &str) -> String {
    format!("{}::{}", super::encode_id_part(input_name), super::encode_id_part(channel_name))
}

/// The input and channel names of one channel id.
pub fn parse_tv_channel_id(id: &str) -> Option<(String, String)> {
    let (input, channel) = id.split_once("::")?;
    Some((super::decode_id_part(input)?, super::decode_id_part(channel)?))
}

/// XMLTV channel id of one channel. It is the stable channel id, so
/// the guide channel and the playlist item name the same channel.
pub fn tv_epg_channel_id(input_name: &str, channel_name: &str) -> String { tv_channel_id(input_name, channel_name) }

/// Playlist URL of one channel item. Stream handlers route this
/// scheme to the local channel handler instead of a provider.
pub fn tv_channel_url(channel_id: &str) -> String { format!("tvchannel://{channel_id}") }

/// The channel id of a channel playlist URL, when `url` carries one.
pub fn tv_channel_id_from_url(url: &str) -> Option<&str> {
    let id = url.strip_prefix("tvchannel://")?;
    (!id.is_empty() && !id.contains('/')).then_some(id)
}

/// Returns true when `value` parses as an IANA time zone name.
pub fn is_valid_tv_time_zone(value: &str) -> bool { value.trim().parse::<chrono_tz::Tz>().is_ok() }

/// Parses a strict `HH:MM` wall clock time into hour and minute.
pub fn parse_tv_fixed_start(value: &str) -> Option<(u32, u32)> {
    let bytes = value.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return None;
    }
    let hour: u32 = value.get(0..2)?.parse().ok()?;
    let minute: u32 = value.get(3..5)?.parse().ok()?;
    if hour > 23
        || minute > 59
        || !value.get(0..2)?.bytes().all(|byte| byte.is_ascii_digit())
        || !value.get(3..5)?.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some((hour, minute))
}

fn prepare_tv_filter(
    filter: Option<&str>,
    templates: Option<&[PatternTemplate]>,
    message: String,
) -> Result<Option<Filter>, TuliproxError> {
    filter
        .map(|text| get_filter(text, templates).map_err(|err| TuliproxError::ConfigInput(format!("{message}: {err}"))))
        .transpose()
}

impl super::ConfigInputDto {
    /// Validates and normalizes the `channels` block: only a
    /// `tv_channel` input carries one, channel names and numbers are
    /// unique per input, every schedule is non-empty, and filter text
    /// parses with the shared filter DSL.
    pub(crate) fn prepare_tv_channel(&mut self, templates: Option<&[PatternTemplate]>) -> Result<(), TuliproxError> {
        use super::InputType;
        if self.input_type != InputType::TvChannel {
            if self.channels.is_some() {
                return Err(TuliproxError::ConfigInput(format!(
                    "tv channel configuration is only allowed for tv_channel inputs (input: {})",
                    self.name
                )));
            }
            return Ok(());
        }
        let channels = self.channels.as_mut().ok_or_else(|| {
            TuliproxError::ConfigInput(format!("tv_channel input requires at least one channel (input: {})", self.name))
        })?;
        if channels.is_empty() {
            return Err(TuliproxError::ConfigInput(format!(
                "tv_channel input requires at least one channel (input: {})",
                self.name
            )));
        }
        let mut seen_names = HashSet::new();
        let mut seen_numbers = HashSet::new();
        for channel in channels.iter_mut() {
            channel.name = channel.name.trim().intern();
            if channel.name.is_empty() {
                return Err(TuliproxError::ConfigInput(format!("tv channel name is mandatory (input: {})", self.name)));
            }
            if !seen_names.insert(channel.name.to_lowercase()) {
                return Err(TuliproxError::ConfigInput(format!(
                    "duplicate tv channel name '{}' (input: {})",
                    channel.name, self.name
                )));
            }
            if let Some(number) = channel.number {
                if number == 0 {
                    return Err(TuliproxError::ConfigInput(format!(
                        "tv channel '{}' number must be greater than zero (input: {})",
                        channel.name, self.name
                    )));
                }
                if number > TV_CHANNEL_NUMBER_MAX {
                    return Err(TuliproxError::ConfigInput(format!(
                        "tv channel '{}' number must be at most {TV_CHANNEL_NUMBER_MAX} (input: {})",
                        channel.name, self.name
                    )));
                }
                if !seen_numbers.insert(number) {
                    return Err(TuliproxError::ConfigInput(format!(
                        "duplicate tv channel number {number} (input: {})",
                        self.name
                    )));
                }
            }
            channel.logo = get_trimmed_string(channel.logo.as_deref());
            channel.time_zone = get_trimmed_string(channel.time_zone.as_deref());
            if let Some(time_zone) = channel.time_zone.as_deref() {
                if !is_valid_tv_time_zone(time_zone) {
                    return Err(TuliproxError::ConfigInput(format!(
                        "tv channel '{}' has an invalid time_zone '{}' (input: {})",
                        channel.name, time_zone, self.name
                    )));
                }
            }
            if channel.schedule.is_empty() {
                return Err(TuliproxError::ConfigInput(format!(
                    "tv channel '{}' requires a non-empty schedule (input: {})",
                    channel.name, self.name
                )));
            }
            for (index, item) in channel.schedule.iter_mut().enumerate() {
                let position = index + 1;
                item.collection.filter = get_trimmed_string(item.collection.filter.as_deref());
                item.collection.t_filter = prepare_tv_filter(
                    item.collection.filter.as_deref(),
                    templates,
                    format!(
                        "tv channel '{}' schedule item {position} has an invalid filter (input: {})",
                        channel.name, self.name
                    ),
                )?;
                match item.mode {
                    TvScheduleModeDto::Multiple { multiple: 0 } => {
                        return Err(TuliproxError::ConfigInput(format!(
                            "tv channel '{}' schedule item {position} count must be at least 1 (input: {})",
                            channel.name, self.name
                        )));
                    }
                    TvScheduleModeDto::Duration { duration: 0 } => {
                        return Err(TuliproxError::ConfigInput(format!(
                            "tv channel '{}' schedule item {position} duration must be at least 1 minute (input: {})",
                            channel.name, self.name
                        )));
                    }
                    _ => {}
                }
                if let TvScheduleStartDto::Fixed { fixed } = &mut item.start {
                    let trimmed = fixed.trim().to_string();
                    *fixed = trimmed.clone();
                    if parse_tv_fixed_start(&trimmed).is_none() {
                        return Err(TuliproxError::ConfigInput(format!(
                            "tv channel '{}' schedule item {position} has an invalid fixed start '{trimmed}', \
                             expected HH:MM (input: {})",
                            channel.name, self.name
                        )));
                    }
                }
            }
            if let Some(filler) = channel.filler.as_mut() {
                filler.filter = get_trimmed_string(filler.filter.as_deref());
                filler.t_filter = prepare_tv_filter(
                    filler.filter.as_deref(),
                    templates,
                    format!("tv channel '{}' has an invalid filler filter (input: {})", channel.name, self.name),
                )?;
            }
            if let Some(profile) = channel.profile.as_ref() {
                if profile.video_bitrate_kbps == 0 {
                    return Err(TuliproxError::ConfigInput(format!(
                        "tv channel '{}' video_bitrate_kbps must be greater than zero (input: {})",
                        channel.name, self.name
                    )));
                }
                if profile.audio_bitrate_kbps == 0 {
                    return Err(TuliproxError::ConfigInput(format!(
                        "tv channel '{}' audio_bitrate_kbps must be greater than zero (input: {})",
                        channel.name, self.name
                    )));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::InputType;

    fn tv_input(yaml: &str) -> Result<super::super::ConfigInputDto, String> {
        let mut dto: super::super::ConfigInputDto = serde_saphyr::from_str(yaml).map_err(|e| e.to_string())?;
        dto.prepare(0, false, &HashSet::new(), None).map_err(|e| e.to_string())?;
        Ok(dto)
    }

    #[test]
    fn channel_defaults_fill_order_mode_start_idle_and_hwaccel() {
        let dto = tv_input("name: tv\ntype: tv_channel\nchannels:\n  - name: Movies\n    schedule:\n      - collection: { filter: 'Genre = \"Drama\"' }\n").unwrap();
        let channel = &dto.channels.as_ref().unwrap()[0];
        assert_eq!(channel.name.as_ref(), "Movies");
        assert_eq!(channel.number, None);
        assert_eq!(channel.logo, None);
        assert_eq!(channel.time_zone, None);
        assert_eq!(channel.schedule[0].order, TvOrder::Chronological);
        assert_eq!(channel.schedule[0].mode, TvScheduleModeDto::Simple(TvScheduleModeSimple::One));
        assert_eq!(channel.schedule[0].start, TvScheduleStartDto::Simple(TvScheduleStartSimple::Dynamic));
        assert_eq!(channel.schedule[0].collection.filter.as_deref(), Some("Genre = \"Drama\""));
        assert_eq!(channel.filler, None);
        assert_eq!(channel.idle, TvIdle::OnDemand);
        assert_eq!(channel.profile, None);
        assert_eq!(channel.hwaccel, TvHwaccel::None);
    }

    #[test]
    fn channel_explicit_values_round_trip() {
        let dto = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: Prime\n    number: 42\n    logo: https://example.invalid/logo.png\n    time_zone: Europe/Berlin\n    schedule:\n      - collection: { filter: 'Genre = \"Drama\"' }\n        order: season_episode\n        mode: { multiple: 3 }\n        start: { fixed: \"20:15\" }\n      - mode: { duration: 60 }\n      - mode: flood\n        order: shuffled\n    filler: { filter: 'Year >= 2020', slate: error_slate }\n    idle: keep_running\n    profile: { resolution: 1920x1080, video_bitrate_kbps: 8000, audio_bitrate_kbps: 256 }\n    hwaccel: vaapi\n",
        )
        .unwrap();
        let channel = &dto.channels.as_ref().unwrap()[0];
        assert_eq!(channel.number, Some(42));
        assert_eq!(channel.time_zone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(channel.schedule[0].order, TvOrder::SeasonEpisode);
        assert_eq!(channel.schedule[0].mode, TvScheduleModeDto::Multiple { multiple: 3 });
        assert_eq!(channel.schedule[0].start, TvScheduleStartDto::Fixed { fixed: "20:15".to_string() });
        assert_eq!(channel.schedule[1].mode, TvScheduleModeDto::Duration { duration: 60 });
        assert_eq!(channel.schedule[2].mode, TvScheduleModeDto::Simple(TvScheduleModeSimple::Flood));
        assert_eq!(channel.schedule[2].order, TvOrder::Shuffled);
        assert_eq!(channel.filler.as_ref().unwrap().slate, TvSlate::ErrorSlate);
        assert_eq!(channel.idle, TvIdle::KeepRunning);
        let profile = channel.profile.as_ref().unwrap();
        assert_eq!(profile.resolution, TvResolution::H1080);
        assert_eq!(profile.resolution.to_string(), "1920x1080");
        assert_eq!(profile.video_bitrate_kbps, 8000);
        assert_eq!(profile.audio_bitrate_kbps, 256);
        assert_eq!(channel.hwaccel, TvHwaccel::Vaapi);
        let json = serde_json::to_value(dto.clone()).unwrap();
        assert_eq!(json["type"], "tv_channel");
        assert_eq!(json["channels"][0]["name"], "Prime");
        let back: super::super::ConfigInputDto = serde_json::from_value(json).unwrap();
        assert_eq!(back, dto);
    }

    #[test]
    fn duplicate_channel_names_are_rejected_with_exact_error() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: Movies\n    schedule: [{}]\n  - name: Movies\n    schedule: [{}]\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: duplicate tv channel name 'Movies' (input: tv)");
    }

    #[test]
    fn duplicate_channel_numbers_are_rejected_with_exact_error() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    number: 7\n    schedule: [{}]\n  - name: B\n    number: 7\n    schedule: [{}]\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: duplicate tv channel number 7 (input: tv)");
    }

    #[test]
    fn zero_channel_number_is_rejected_with_exact_error() {
        let err = tv_input("name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    number: 0\n    schedule: [{}]\n")
            .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' number must be greater than zero (input: tv)");
    }

    #[test]
    fn channel_number_above_max_is_rejected_with_exact_error() {
        assert!(tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    number: 99999\n    schedule: [{}]\n"
        )
        .is_ok());
        let err =
            tv_input("name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    number: 100000\n    schedule: [{}]\n")
                .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' number must be at most 99999 (input: tv)");
    }

    #[test]
    fn empty_schedule_is_rejected_with_exact_error() {
        let err = tv_input("name: tv\ntype: tv_channel\nchannels:\n  - name: A\n").unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' requires a non-empty schedule (input: tv)");
    }

    #[test]
    fn invalid_fixed_start_is_rejected_with_exact_error() {
        for value in ["25:00", "20:60", "8:15", "20:5", "noon"] {
            let yaml = format!(
                "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - start: {{ fixed: \"{value}\" }}\n"
            );
            let err = tv_input(&yaml).unwrap_err();
            assert_eq!(
                err,
                format!(
                    "config input error: tv channel 'A' schedule item 1 has an invalid fixed start '{value}', expected HH:MM (input: tv)"
                )
            );
        }
    }

    #[test]
    fn zero_count_and_zero_duration_are_rejected_with_exact_errors() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - mode: { multiple: 0 }\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' schedule item 1 count must be at least 1 (input: tv)");
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - mode: { duration: 0 }\n",
        )
        .unwrap_err();
        assert_eq!(
            err,
            "config input error: tv channel 'A' schedule item 1 duration must be at least 1 minute (input: tv)"
        );
    }

    #[test]
    fn invalid_time_zone_is_rejected_with_exact_error() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    time_zone: Mars/Olympus\n    schedule: [{}]\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' has an invalid time_zone 'Mars/Olympus' (input: tv)");
    }

    #[test]
    fn tv_block_on_a_non_tv_input_is_rejected() {
        let err = tv_input("name: plain\ntype: m3u\nurl: https://example.invalid/list.m3u\nchannels:\n  - name: A\n    schedule: [{}]\n")
            .unwrap_err();
        assert_eq!(
            err,
            "config input error: tv channel configuration is only allowed for tv_channel inputs (input: plain)"
        );
    }

    #[test]
    fn tv_channel_without_channels_is_rejected() {
        let err = tv_input("name: tv\ntype: tv_channel\n").unwrap_err();
        assert_eq!(err, "config input error: tv_channel input requires at least one channel (input: tv)");
        let err = tv_input("name: tv\ntype: tv_channel\nchannels: []\n").unwrap_err();
        assert_eq!(err, "config input error: tv_channel input requires at least one channel (input: tv)");
    }

    #[test]
    fn invalid_schedule_and_filler_filters_are_rejected_with_channel_name() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - collection: { filter: 'Genre == ' }\n",
        )
        .unwrap_err();
        assert!(err.contains("tv channel 'A' schedule item 1 has an invalid filter"), "{err}");
        assert!(err.contains("(input: tv)"), "{err}");
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule: [{}]\n    filler: { filter: 'Genre == ' }\n",
        )
        .unwrap_err();
        assert!(err.contains("tv channel 'A' has an invalid filler filter"), "{err}");
    }

    #[test]
    fn zero_profile_bitrates_are_rejected_with_exact_errors() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule: [{}]\n    profile: { video_bitrate_kbps: 0 }\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' video_bitrate_kbps must be greater than zero (input: tv)");
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule: [{}]\n    profile: { audio_bitrate_kbps: 0 }\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: tv channel 'A' audio_bitrate_kbps must be greater than zero (input: tv)");
    }

    #[test]
    fn channel_id_is_stable_and_reversible() {
        let id = tv_channel_id("My TV", "Movies/Family");
        assert_eq!(id, "My%20TV::Movies%2FFamily");
        assert_eq!(parse_tv_channel_id(&id), Some(("My TV".to_string(), "Movies/Family".to_string())));
        assert_eq!(tv_epg_channel_id("My TV", "Movies/Family"), id);
        assert_eq!(tv_channel_url(&id), "tvchannel://My%20TV::Movies%2FFamily");
        assert_eq!(tv_channel_id_from_url(&tv_channel_url(&id)), Some(id.as_str()));
        assert_eq!(tv_channel_id_from_url("https://example.invalid/x"), None);
        assert_eq!(tv_channel_id_from_url("tvchannel://"), None);
        assert_eq!(InputType::TvChannel.to_string(), "tv_channel");
        assert_eq!(parse_tv_fixed_start("20:15"), Some((20, 15)));
        assert_eq!(parse_tv_fixed_start("24:00"), None);
    }

    #[test]
    fn channel_names_colliding_on_case_insensitive_filesystems_are_rejected() {
        let err = tv_input(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: Movies\n    schedule: [{}]\n  - name: movies\n    schedule: [{}]\n",
        )
        .unwrap_err();
        assert_eq!(err, "config input error: duplicate tv channel name 'movies' (input: tv)");
    }

    #[test]
    fn decode_id_part_rejects_a_plus_sign_in_an_escape() {
        assert_eq!(parse_tv_channel_id("%+1::Prime"), None);
        assert_eq!(parse_tv_channel_id("%41::Prime"), Some(("A".to_string(), "Prime".to_string())));
    }

    #[test]
    fn schedule_mode_and_start_reject_unknown_and_mixed_keys() {
        for yaml in [
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - mode: { multiple: 3, duration: 60 }\n",
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - mode: { multiple: 3, typo: 1 }\n",
            "name: tv\ntype: tv_channel\nchannels:\n  - name: A\n    schedule:\n      - start: { fixed: \"20:15\", typo: 1 }\n",
        ] {
            assert!(tv_input(yaml).is_err(), "yaml must be rejected: {yaml}");
        }
        assert!(serde_json::from_str::<TvScheduleModeDto>(r#"{"multiple":3,"duration":60}"#).is_err());
        assert!(serde_json::from_str::<TvScheduleModeDto>(r#"{"multiple":3,"typo":1}"#).is_err());
        assert!(serde_json::from_str::<TvScheduleStartDto>(r#"{"fixed":"20:15","typo":1}"#).is_err());
        assert!(serde_json::from_str::<TvScheduleStartDto>(r#"{"fixed":"20:15","dynamic":true}"#).is_err());
        assert_eq!(
            serde_json::from_str::<TvScheduleModeDto>(r#"{"duration":60}"#).unwrap(),
            TvScheduleModeDto::Duration { duration: 60 }
        );
        assert_eq!(
            serde_json::from_str::<TvScheduleStartDto>(r#"{"fixed":"20:15"}"#).unwrap(),
            TvScheduleStartDto::Fixed { fixed: "20:15".to_string() }
        );
        assert_eq!(
            serde_json::from_str::<TvScheduleModeDto>(r#""flood""#).unwrap(),
            TvScheduleModeDto::Simple(TvScheduleModeSimple::Flood)
        );
        assert_eq!(
            serde_json::from_str::<TvScheduleStartDto>(r#""dynamic""#).unwrap(),
            TvScheduleStartDto::Simple(TvScheduleStartSimple::Dynamic)
        );
    }

    #[test]
    fn tv_channel_filter_uses_config_templates() {
        let mut templates = vec![crate::model::PatternTemplate {
            name: "DRAMA".to_string(),
            value: crate::model::TemplateValue::Single(r#"Genre = "Drama""#.to_string()),
            placeholder: String::new(),
        }];
        let prepared = crate::foundation::prepare_templates(&mut templates).expect("templates prepare");
        let mut dto: super::super::ConfigInputDto = serde_saphyr::from_str(
            "name: tv\ntype: tv_channel\nchannels:\n  - name: Prime\n    schedule:\n      - collection: { filter: '!DRAMA!' }\n    filler: { filter: '!DRAMA!' }\n",
        )
        .expect("yaml parses");
        dto.prepare(0, false, &HashSet::new(), Some(&prepared)).expect("templated channel filters prepare");
    }
}
