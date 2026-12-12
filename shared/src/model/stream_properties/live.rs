use super::CatchupProperties;
use crate::utils::{
    arc_str_option_null_if_empty_serde, arc_str_unique_default_on_null, deserialize_as_option_arc_str,
    deserialize_json_as_opt_string, deserialize_number_from_string, deserialize_number_from_string_or_zero,
    serialize_json_as_opt_string, Internable,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Default, Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct LiveStreamProperties {
    #[serde(default, deserialize_with = "arc_str_unique_default_on_null")]
    pub name: Arc<str>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub category_id: u32,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub stream_id: u32,
    #[serde(default, deserialize_with = "arc_str_unique_default_on_null")]
    pub stream_icon: Arc<str>,
    #[serde(default, deserialize_with = "arc_str_unique_default_on_null")]
    pub direct_source: Arc<str>,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_as_option_arc_str")]
    pub added: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_as_option_arc_str")]
    pub stream_type: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_as_option_arc_str")]
    pub epg_channel_id: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub tv_archive: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub tv_archive_duration: Option<i32>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub is_adult: i32,
    // New fields for probing
    #[serde(
        default,
        serialize_with = "serialize_json_as_opt_string",
        deserialize_with = "deserialize_json_as_opt_string"
    )]
    pub video: Option<Arc<str>>,
    #[serde(
        default,
        serialize_with = "serialize_json_as_opt_string",
        deserialize_with = "deserialize_json_as_opt_string"
    )]
    pub audio: Option<Arc<str>>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub last_probed_timestamp: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub last_success_timestamp: Option<i64>,
    #[serde(default)]
    pub catchup: Option<CatchupProperties>,
    #[serde(default, deserialize_with = "deserialize_number_from_string_or_zero")]
    pub bitrate: u32,
    #[serde(default)]
    pub catchup_disabled: bool,
    /// The operator-set positive catch-up limit in days, when one was applied. The provider
    /// window alone does not set this, so EPG replay stays uncapped without an explicit limit.
    #[serde(default, deserialize_with = "deserialize_number_from_string")]
    pub catchup_limit: Option<u32>,
}

impl LiveStreamProperties {
    /// Whether the provider offers catch-up for this channel.
    pub fn has_catchup(&self) -> bool { self.tv_archive.unwrap_or(0) > 0 || self.catchup.is_some() }

    /// Whether catch-up was switched off by mapping or override. Provider channels
    /// without catch-up keep zero archive values but no marker, so they stay enabled.
    pub fn is_catchup_switched_off(&self) -> bool { self.catchup_disabled }

    /// The current archive window in days, when the provider states one.
    pub fn catchup_window(&self) -> Option<u32> {
        if self.catchup_disabled {
            return None;
        }
        if self.tv_archive.unwrap_or(0) > 0 {
            if let Some(days) =
                self.tv_archive_duration.and_then(|days| u32::try_from(days).ok()).filter(|days| *days > 0)
            {
                return Some(days);
            }
        }
        self.catchup
            .as_ref()
            .and_then(|catchup| catchup.days.as_deref())
            .and_then(|days| days.trim().parse::<u32>().ok())
            .filter(|days| *days > 0)
    }

    /// The replay window for a configured EPG/VOD replay: the smaller of the
    /// operator-set catch-up limit and the configured replay days. Without a
    /// per-channel limit the configured window stands unchanged.
    pub fn effective_replay_days(&self, configured_days: u16) -> u16 {
        match self.catchup_limit {
            Some(limit) => configured_days.min(u16::try_from(limit).unwrap_or(u16::MAX)),
            None => configured_days,
        }
    }

    /// Switches catch-up off (0) or limits its window to at most `days` days.
    ///
    /// A positive limit never extends the provider window and never creates
    /// catch-up on a channel that has none. Returns false in that case.
    pub fn set_catchup_days(&mut self, days: u32) -> bool {
        if days == 0 {
            self.tv_archive = Some(0);
            self.tv_archive_duration = Some(0);
            self.catchup = None;
            self.catchup_disabled = true;
            self.catchup_limit = None;
            return true;
        }
        if !self.has_catchup() {
            return false;
        }
        let window = self.catchup_window().map_or(days, |current| current.min(days));
        self.catchup_disabled = false;
        self.catchup_limit = Some(days);
        self.tv_archive = Some(1);
        self.tv_archive_duration = Some(i32::try_from(window).unwrap_or(i32::MAX));
        if let Some(catchup) = self.catchup.as_mut() {
            catchup.days = Some(window.to_string().intern());
        }
        true
    }

    /// Keeps a header `time_shift` value in line with the catch-up state: a
    /// switched-off channel reports no timeshift, and a limited channel
    /// reports at most its window in days.
    pub fn sync_time_shift(&self, time_shift: &mut Arc<str>) {
        match (self.catchup_disabled, self.catchup_window()) {
            (true, _) => *time_shift = "".intern(),
            (false, Some(window)) if time_shift.trim().parse::<u32>().is_ok_and(|current| current > window) => {
                *time_shift = window.to_string().intern();
            }
            _ => {}
        }
    }

    /// Parses a catch-up value in days and applies it with [`Self::set_catchup_days`].
    pub fn set_catchup_value(&mut self, value: &str) -> bool {
        let Ok(days) = value.trim().parse::<u32>() else {
            return false;
        };
        self.set_catchup_days(days)
    }

    /// Merges metadata learned from probing or playback without replacing newer provider data.
    pub fn merge_learned_metadata_from(&mut self, previous: &Self) -> bool {
        let mut changed = false;

        if self.video.is_none() && previous.video.is_some() {
            self.video.clone_from(&previous.video);
            changed = true;
        }

        if self.audio.is_none() && previous.audio.is_some() {
            self.audio.clone_from(&previous.audio);
            changed = true;
        }

        if previous.bitrate > self.bitrate {
            self.bitrate = previous.bitrate;
            changed = true;
        }

        if self.last_probed_timestamp.is_none() && previous.last_probed_timestamp.is_some() {
            self.last_probed_timestamp = previous.last_probed_timestamp;
            changed = true;
        }

        if self.last_success_timestamp.is_none() && previous.last_success_timestamp.is_some() {
            self.last_success_timestamp = previous.last_success_timestamp;
            changed = true;
        }

        changed
    }
}
