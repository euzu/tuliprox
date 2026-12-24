//! `host-v1-4`: plugins read programmes from the stored guide of a target.
//!
//! The app supplies the [`PluginGuide`] bridge, which knows the targets and their guide files. The host function
//! checks the plugin and the limits before it calls the bridge.

use crate::manifest::Capabilities;
use shared::model::{EpgProgramme, PluginHook};
use std::{future::Future, pin::Pin, time::Duration};
use tuliprox_plugin_api::bindings::tuliprox::plugin::host_v1_4::GuideProgramme;

const MAX_CHANNELS: usize = 200;
const MAX_CHANNEL_ID_LEN: usize = 256;
const MAX_RANGE_SECS: i64 = 14 * 24 * 60 * 60;
const MAX_PROGRAMMES: usize = 5000;
/// A guide that is being rewritten is not worth a longer wait inside a playlist update.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginGuideError {
    UnknownTarget(String),
    Unavailable,
}

impl PluginGuideError {
    /// The `err` string the guest sees.
    #[must_use]
    pub fn wire(&self) -> String {
        match self {
            Self::UnknownTarget(name) => format!("unknown-target:{name}"),
            Self::Unavailable => "unavailable".to_string(),
        }
    }
}

/// The programmes of each requested channel, in the order of the request.
pub type ChannelProgrammes = Vec<Vec<EpgProgramme>>;

pub type GuideFuture = Pin<Box<dyn Future<Output = Result<ChannelProgrammes, PluginGuideError>> + Send>>;

/// The stored guides as plugins see them.
pub trait PluginGuide: Send + Sync {
    /// The programmes of `channel_ids` that overlap `[from, to)`; an unknown channel has none.
    fn programmes(&self, target: String, channel_ids: Vec<String>, from: i64, to: i64) -> GuideFuture;
}

/// Whether a plugin with these rights may ask for this.
pub(crate) fn admit(
    capabilities: Capabilities,
    hooks: &[PluginHook],
    channel_ids: &[String],
    from: i64,
    to: i64,
) -> Result<(), String> {
    if !capabilities.playlist_write || !hooks.contains(&PluginHook::ManagedChannels) {
        return Err("forbidden".to_string());
    }
    if channel_ids.len() > MAX_CHANNELS || channel_ids.iter().any(|id| id.len() > MAX_CHANNEL_ID_LEN) {
        return Err(format!("invalid-args:at most {MAX_CHANNELS} channel ids of {MAX_CHANNEL_ID_LEN} bytes"));
    }
    if to <= from || to.saturating_sub(from) > MAX_RANGE_SECS {
        return Err("invalid-args:the time range must be positive and at most 14 days".to_string());
    }
    Ok(())
}

/// The guest's view: titled programmes only, ordered by channel position and start, cut at the limit.
pub(crate) fn to_wit(channels: ChannelProgrammes) -> Vec<GuideProgramme> {
    let mut rows = Vec::new();
    for (position, mut programmes) in (0u32..).zip(channels) {
        if rows.len() >= MAX_PROGRAMMES {
            break;
        }
        programmes.sort_by_key(|programme| programme.start);
        rows.extend(
            programmes
                .iter()
                .filter_map(|programme| {
                    Some(GuideProgramme {
                        channel: position,
                        start: programme.start,
                        stop: programme.stop,
                        title: programme.title.as_ref()?.to_string(),
                        sub_title: programme.sub_title.as_ref().map(ToString::to_string),
                        is_live: programme.is_live,
                        previously_shown: programme.previously_shown,
                    })
                })
                .take(MAX_PROGRAMMES - rows.len()),
        );
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn writer() -> Capabilities { Capabilities { playlist_write: true, ..Capabilities::default() } }

    fn programme(start: i64, title: Option<&str>) -> EpgProgramme {
        let mut programme = EpgProgramme::new(start, start + 10, "".into());
        programme.title = title.map(Into::into);
        programme
    }

    #[test]
    fn only_a_managed_channel_plugin_may_read() {
        let ids = ["one".to_string()];
        assert_eq!(admit(writer(), &[PluginHook::ManagedChannels], &ids, 0, 10), Ok(()));
        assert_eq!(admit(writer(), &[], &ids, 0, 10), Err("forbidden".to_string()));
        assert_eq!(
            admit(Capabilities::default(), &[PluginHook::ManagedChannels], &ids, 0, 10),
            Err("forbidden".to_string())
        );
    }

    #[test]
    fn the_limits_are_inclusive() {
        let ask = |count: usize, len: usize, from: i64, to: i64| {
            admit(writer(), &[PluginHook::ManagedChannels], &vec!["x".repeat(len); count], from, to).is_ok()
        };
        assert!(ask(MAX_CHANNELS, MAX_CHANNEL_ID_LEN, 0, MAX_RANGE_SECS));
        assert!(!ask(MAX_CHANNELS + 1, 1, 0, 1));
        assert!(!ask(1, MAX_CHANNEL_ID_LEN + 1, 0, 1));
        assert!(!ask(1, 1, 0, MAX_RANGE_SECS + 1));
        assert!(!ask(1, 1, 5, 5));
        assert!(!ask(1, 1, i64::MIN, i64::MAX));
    }

    #[test]
    fn rows_are_ordered_titled_and_cut_at_the_limit() {
        let rows = to_wit(vec![
            vec![programme(20, Some("b")), programme(5, None), programme(10, Some("a"))],
            vec![programme(1, Some("c"))],
        ]);
        let rows: Vec<(u32, i64, &str)> = rows.iter().map(|row| (row.channel, row.start, row.title.as_str())).collect();
        assert_eq!(rows, [(0, 10, "a"), (0, 20, "b"), (1, 1, "c")]);

        let many: Vec<EpgProgramme> = (0..3000).map(|start| programme(start, Some("x"))).collect();
        let rows = to_wit(vec![many.clone(), many.clone(), many]);
        assert_eq!(rows.len(), MAX_PROGRAMMES);
        assert_eq!(rows.last().map(|row| (row.channel, row.start)), Some((1, 1999)));
    }
}
