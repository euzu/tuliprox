use crate::model::AppConfig;
use futures::StreamExt;
use log::warn;
use shared::{
    model::{radio_station_id_from_url, TargetType, XtreamCluster},
    utils::Internable,
};
use tuliprox_core::model::ConfigTarget;

/// One station item visible in a target.
#[derive(Debug, Clone)]
pub struct VisibleRadioStation {
    pub id: String,
    pub name: String,
    pub logo: Option<String>,
    pub virtual_id: u32,
    pub xtream_item: Option<shared::model::XtreamPlaylistItem>,
    pub m3u_item: Option<shared::model::M3uPlaylistItem>,
}

/// Whether a persisted playlist item may expose its station in
/// `target_name`: the item's own input must be an enabled
/// `music_radio` source of the target, and the station id must
/// name a configured station of that same input. A `radio://` URL
/// inside any other input never qualifies.
pub(super) fn playlist_station_allowed(
    app_config: &AppConfig,
    target_name: &str,
    input_name: &str,
    station_id: &str,
) -> bool {
    let sources = app_config.sources.load();
    let Some(input_names) = sources.get_source_inputs_by_target_by_name(target_name) else {
        return false;
    };
    if !input_names.iter().any(|name| name.as_ref() == input_name) {
        return false;
    }
    let Some(input) = sources.get_input_by_name(&input_name.intern()) else {
        return false;
    };
    if !input.enabled || !input.input_type.is_music_radio() {
        return false;
    }
    let Some((parsed_input, parsed_station)) = shared::model::parse_radio_station_id(station_id) else {
        return false;
    };
    if parsed_input != input_name {
        return false;
    }
    input
        .radio
        .as_ref()
        .is_some_and(|radio| radio.stations.iter().any(|station| station.name.as_ref() == parsed_station.as_str()))
}

/// Stations visible in the output of one target, read from its
/// persisted playlists (the M3U database also serves
/// `subsonic`-only targets) or, when no persisted playlist exists,
/// from the configured `music_radio` inputs.
/// Whether the configuration fallback must stay off: a lineup was
/// published before, or the marker lookup failed (a failed lookup
/// is not proof of absence, so it fails closed as well).
async fn lineup_was_published(app_config: &AppConfig, target: &ConfigTarget, has_iptv_playlist: bool) -> bool {
    if has_iptv_playlist {
        return false;
    }
    match tuliprox_repository::radio_lineup_was_published(app_config, target).await {
        Ok(published) => published,
        Err(err) => {
            warn!(
                "Radio lineup marker of target {} could not be checked, configuration fallback stays off: {err}",
                target.name
            );
            true
        }
    }
}

pub async fn visible_radio_stations(app_config: &AppConfig, target: &ConfigTarget) -> Vec<VisibleRadioStation> {
    // The music radio lists follow the same gate as the music view: a
    // `subsonic` output next to a music input. Live items in IPTV
    // outputs of mixed targets stay readable on those outputs.
    if !app_config.target_has_music(&target.name) {
        return Vec::new();
    }
    let mut visible: Vec<VisibleRadioStation> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut has_iptv_playlist = false;
    if target.has_output(TargetType::Xtream) {
        if let Some(mut iter) =
            tuliprox_repository::iter_raw_xtream_target_playlist(app_config, target, XtreamCluster::Live).await
        {
            has_iptv_playlist = true;
            while let Some(entry) = iter.next().await {
                let Ok(item) = entry else { continue };
                let Some(id) = radio_station_id_from_url(item.override_source_url()).map(str::to_string) else {
                    continue;
                };
                if !playlist_station_allowed(app_config, &target.name, &item.input_name, &id) {
                    continue;
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                visible.push(VisibleRadioStation {
                    name: if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() },
                    logo: (!item.logo.is_empty()).then(|| item.logo.to_string()),
                    virtual_id: item.virtual_id.get(),
                    xtream_item: Some(item),
                    m3u_item: None,
                    id,
                });
            }
        }
    }
    // Persistence writes the M3U database for Subsonic-only
    // targets too, so the processed names win over the configured
    // ones there as well. An existing database without visible
    // stations suppresses the configuration fallback below.
    if target.has_output(TargetType::M3u) || target.has_output(TargetType::Subsonic) {
        if let Some(mut iter) =
            tuliprox_repository::iter_raw_m3u_target_playlist(app_config, target, Some(XtreamCluster::Live)).await
        {
            has_iptv_playlist = true;
            while let Some(entry) = iter.next().await {
                let Ok(item) = entry else { continue };
                let Some(id) = radio_station_id_from_url(item.override_source_url()).map(str::to_string) else {
                    continue;
                };
                if !playlist_station_allowed(app_config, &target.name, &item.input_name, &id) {
                    continue;
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                visible.push(VisibleRadioStation {
                    name: if item.title.is_empty() { item.name.to_string() } else { item.title.to_string() },
                    logo: (!item.logo.is_empty()).then(|| item.logo.to_string()),
                    virtual_id: item.virtual_id.get(),
                    xtream_item: None,
                    m3u_item: Some(item),
                    id,
                });
            }
        }
    }
    let lineup_was_published = lineup_was_published(app_config, target, has_iptv_playlist).await;
    if !has_iptv_playlist && !lineup_was_published {
        let sources = app_config.sources.load();
        if let Some(input_names) = sources.get_source_inputs_by_target_by_name(&target.name) {
            for input in &sources.inputs {
                if !input.input_type.is_music_radio() || !input.enabled || !input_names.contains(&input.name) {
                    continue;
                }
                if let Some(radio) = input.radio.as_ref() {
                    for station in &radio.stations {
                        let id = shared::model::radio_station_id(&input.name, &station.name);
                        if !seen.insert(id.clone()) {
                            continue;
                        }
                        visible.push(VisibleRadioStation {
                            id,
                            name: station.name.to_string(),
                            logo: station.logo.as_ref().map(ToString::to_string),
                            virtual_id: 0,
                            xtream_item: None,
                            m3u_item: None,
                        });
                    }
                }
            }
        }
    }
    visible
}
