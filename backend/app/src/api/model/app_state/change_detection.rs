use super::AppState;
use crate::model::{Config, ConfigProvider, ConfigTarget, HdHomeRunConfig, ScheduleConfig, SourcesConfig};
use shared::{create_bitset, model::RecordingConfigDto, utils::small_vecs_equal_unordered};
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TargetStatus {
    Old,
    New,
    Keep,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum TargetCacheState {
    UnchangedFalse,
    UnchangedTrue,
    ChangedToTrue,
    ChangedToFalse,
}

pub(super) struct TargetChanges {
    pub(super) name: String,
    pub(super) status: TargetStatus,
    pub(super) cache_status: TargetCacheState,
    pub(super) target: Arc<ConfigTarget>,
}

create_bitset!(
    u16,
    UpdateChangesFlags,
    Scheduler,
    Hdhomerun,
    FileWatch,
    Geoip,
    ProviderDns,
    Metadata,
    QosAggregation,
    Downloads,
    Imdb,
    MusicIndex
);

pub(in crate::api) struct UpdateChanges {
    pub(super) flags: UpdateChangesFlagsSet,
    pub(super) targets: Option<HashMap<String, TargetChanges>>,
}

impl UpdateChanges {
    pub(in crate::api) fn modified(&self) -> bool { !self.flags.is_empty() }

    fn set_flag_if(&mut self, condition: bool, flag: UpdateChangesFlags) {
        if condition {
            self.flags.set(flag);
        }
    }
}

macro_rules! change_detect {
    ($fn_name:ident, $a:expr, $b: expr) => {
        match ($a, $b) {
            (None, None) => false,
            (Some(_), None) | (None, Some(_)) => true,
            (Some(o), Some(n)) => $fn_name(o, n),
        }
    };
}

pub(super) fn recording_changed(a: &crate::model::RecordingConfig, b: &crate::model::RecordingConfig) -> bool {
    RecordingConfigDto::from(a) != RecordingConfigDto::from(b)
}

impl AppState {
    pub(super) fn detect_changes_for_config(&self, config: &Config) -> UpdateChanges {
        let old_config = self.app_config.config.load();
        let changed_schedules =
            change_detect!(schedules_changed, old_config.schedules.as_ref(), config.schedules.as_ref());
        let library_enabled = config.library.as_ref().is_some_and(|library| library.enabled);
        let old_library_enabled = old_config.library.as_ref().is_some_and(|library| library.enabled);
        let changed_library_enabled = library_enabled != old_library_enabled;
        let changed_hdhomerun =
            change_detect!(hdhomerun_changed, old_config.hdhomerun.as_ref(), config.hdhomerun.as_ref());
        let changed_file_watch =
            change_detect!(string_changed, old_config.mapping_path.as_ref(), config.mapping_path.as_ref())
                || change_detect!(string_changed, old_config.template_path.as_ref(), config.template_path.as_ref())
                || change_detect!(string_changed, old_config.failover_path.as_ref(), config.failover_path.as_ref());

        let geoip_enabled = config.is_geoip_enabled();
        let geoip_enabled_old = old_config.is_geoip_enabled();
        let imdb_enabled = config.is_imdb_enabled();
        let imdb_enabled_old = old_config.is_imdb_enabled();
        let old_imdb = old_config.metadata_update.as_ref().map(|m| &m.imdb);
        let new_imdb = config.metadata_update.as_ref().map(|m| &m.imdb);
        let imdb_url_changed = old_imdb.map(|i| &i.url) != new_imdb.map(|i| &i.url);
        let changed_storage_dir = old_config.storage_dir != config.storage_dir;
        let changed_qos_aggregation = qos_aggregation_changed(&old_config, config);
        let changed_recording = change_detect!(
            recording_changed,
            old_config.video.as_ref().and_then(|video| video.recording.as_ref()),
            config.video.as_ref().and_then(|video| video.recording.as_ref())
        );

        let mut changes = UpdateChanges { flags: UpdateChangesFlagsSet::new(), targets: None };
        changes.set_flag_if(
            changed_schedules
                || changed_library_enabled
                || geoip_enabled != geoip_enabled_old
                || imdb_enabled != imdb_enabled_old,
            UpdateChangesFlags::Scheduler,
        );
        changes.set_flag_if(changed_hdhomerun, UpdateChangesFlags::Hdhomerun);
        changes.set_flag_if(changed_file_watch, UpdateChangesFlags::FileWatch);
        changes.set_flag_if(geoip_enabled != geoip_enabled_old, UpdateChangesFlags::Geoip);
        changes.set_flag_if(
            imdb_enabled != imdb_enabled_old || (imdb_enabled && (imdb_url_changed || changed_storage_dir)),
            UpdateChangesFlags::Imdb,
        );
        changes.set_flag_if(changed_storage_dir, UpdateChangesFlags::Metadata);
        changes.set_flag_if(changed_qos_aggregation || changed_storage_dir, UpdateChangesFlags::QosAggregation);
        changes.set_flag_if(changed_recording, UpdateChangesFlags::Downloads);
        let changed_music_storage =
            crate::library::resolve_metadata_storage_path(old_config.metadata_update.as_ref(), &old_config.storage_dir)
                != crate::library::resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        changes.set_flag_if(
            changed_library_enabled
                || old_config.library != config.library
                || old_config.subsonic != config.subsonic
                || changed_storage_dir
                || changed_music_storage
                || old_config
                    .metadata_update
                    .as_ref()
                    .map(|update| (&update.deezer, &update.musicbrainz, &update.lastfm))
                    != config
                        .metadata_update
                        .as_ref()
                        .map(|update| (&update.deezer, &update.musicbrainz, &update.lastfm)),
            UpdateChangesFlags::MusicIndex,
        );
        changes
    }

    pub(super) fn detect_changes_for_sources(&self, sources: &SourcesConfig) -> UpdateChanges {
        let (file_watch_changed, provider_dns_changed, music_target_changed, target_changes) = {
            let old_sources = self.app_config.sources.load();
            let file_watch_changed = old_sources.get_input_files() != sources.get_input_files();
            let provider_dns_changed = providers_changed(&old_sources.provider, &sources.provider);
            let music_target_changed = old_sources.any_target_has_music() != sources.any_target_has_music();

            let mut target_changes = HashMap::new();
            for source in &old_sources.sources {
                for target in &source.targets {
                    target_changes.insert(
                        target.name.clone(),
                        TargetChanges {
                            name: target.name.clone(),
                            status: TargetStatus::Old,
                            cache_status: if target.use_memory_cache {
                                TargetCacheState::UnchangedTrue
                            } else {
                                TargetCacheState::UnchangedFalse
                            },
                            target: Arc::clone(target),
                        },
                    );
                }
            }
            for source in &sources.sources {
                for target in &source.targets {
                    match target_changes.get_mut(&target.name) {
                        None => {
                            target_changes.insert(
                                target.name.clone(),
                                TargetChanges {
                                    name: target.name.clone(),
                                    status: TargetStatus::New,
                                    cache_status: if target.use_memory_cache {
                                        TargetCacheState::ChangedToTrue
                                    } else {
                                        TargetCacheState::ChangedToFalse
                                    },
                                    target: Arc::clone(target),
                                },
                            );
                        }
                        Some(changes) => {
                            changes.status = TargetStatus::Keep;
                            changes.cache_status = match (changes.cache_status, target.use_memory_cache) {
                                (TargetCacheState::UnchangedFalse, true) => TargetCacheState::ChangedToTrue,
                                (TargetCacheState::UnchangedTrue, false) => TargetCacheState::ChangedToFalse,
                                (x, _) => x,
                            };
                        }
                    }
                }
            }

            (file_watch_changed, provider_dns_changed, music_target_changed, target_changes)
        };

        let mut changes = UpdateChanges { flags: UpdateChangesFlagsSet::new(), targets: Some(target_changes) };
        changes.set_flag_if(file_watch_changed, UpdateChangesFlags::FileWatch);
        changes.set_flag_if(provider_dns_changed, UpdateChangesFlags::ProviderDns);
        changes.set_flag_if(music_target_changed, UpdateChangesFlags::MusicIndex);
        changes
    }
}

/// Whether two name lists hold the same names in any order; a missing list is not an empty one.
fn names_match(a: Option<&Vec<String>>, b: Option<&Vec<String>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => small_vecs_equal_unordered(a, b),
        _ => false,
    }
}

pub(super) fn schedules_changed(a: &[ScheduleConfig], b: &[ScheduleConfig]) -> bool {
    if a.len() != b.len() {
        return true;
    }
    let mut used = vec![false; b.len()];

    for schedule in a {
        let Some(found_idx) = b.iter().enumerate().find_map(|(idx, candidate)| {
            if used[idx]
                || candidate.schedule != schedule.schedule
                || candidate.task_type != schedule.task_type
                || candidate.replace_target_contents != schedule.replace_target_contents
                || candidate.plugin != schedule.plugin
                || candidate.task != schedule.task
                || !names_match(schedule.epg_sources.as_ref(), candidate.epg_sources.as_ref())
            {
                return None;
            }
            if names_match(schedule.targets.as_ref(), candidate.targets.as_ref()) {
                Some(idx)
            } else {
                None
            }
        }) else {
            return true;
        };
        used[found_idx] = true;
    }
    false
}

pub(super) fn hdhomerun_changed(a: &HdHomeRunConfig, b: &HdHomeRunConfig) -> bool {
    a.flags != b.flags || !small_vecs_equal_unordered(a.devices.as_ref(), b.devices.as_ref())
}

pub(super) fn string_changed(a: &str, b: &str) -> bool { a != b }

pub(super) fn providers_changed(a: &[Arc<ConfigProvider>], b: &[Arc<ConfigProvider>]) -> bool {
    if a.len() != b.len() {
        return true;
    }
    for lhs in a {
        let Some(rhs) = b.iter().find(|candidate| candidate.name == lhs.name) else {
            return true;
        };
        if lhs.urls != rhs.urls || lhs.dns != rhs.dns {
            return true;
        }
    }
    false
}

/// What the writer of the history hangs on. The filter is no part of it, the running writer takes a new one.
fn stream_history_tuple(cfg: Option<&crate::model::StreamHistoryConfig>) -> Option<(bool, &str, u16, usize)> {
    cfg.map(|history| {
        (
            history.stream_history_enabled,
            history.stream_history_directory.as_str(),
            history.stream_history_retention_days,
            history.stream_history_batch_size,
        )
    })
}

fn qos_tuple(cfg: Option<&crate::model::QosAggregationConfig>) -> Option<(bool, u64, u64)> {
    cfg.map(|qos| (qos.enabled, qos.interval_secs, qos.compaction_interval_secs))
}

pub(super) fn qos_aggregation_changed(old_config: &Config, new_config: &Config) -> bool {
    let old_reverse_proxy = old_config.reverse_proxy.as_ref();
    let new_reverse_proxy = new_config.reverse_proxy.as_ref();

    let old_stream_history = old_reverse_proxy.and_then(|rp| rp.stream_history.as_ref());
    let new_stream_history = new_reverse_proxy.and_then(|rp| rp.stream_history.as_ref());
    let old_qos = old_reverse_proxy.and_then(|rp| rp.qos_aggregation.as_ref());
    let new_qos = new_reverse_proxy.and_then(|rp| rp.qos_aggregation.as_ref());

    stream_history_tuple(old_stream_history) != stream_history_tuple(new_stream_history)
        || qos_tuple(old_qos) != qos_tuple(new_qos)
}

#[cfg(test)]
mod tests {
    use super::{UpdateChangesFlags, UpdateChangesFlagsSet};
    use crate::{
        api::model::create_test_app_state,
        model::{Config, LibraryConfig, MetadataUpdateConfig, SubsonicConfig},
    };
    use std::sync::Arc;

    fn base_state() -> Arc<crate::api::model::AppState> {
        create_test_app_state(Config { storage_dir: "/tmp/tuliprox-change-test".to_string(), ..Config::default() })
    }

    fn has(flags: UpdateChangesFlagsSet, flag: UpdateChangesFlags) -> bool { flags.contains(flag) }

    #[test]
    fn schedules_changed_detects_an_added_guide_hidden_behind_a_duplicate() {
        use super::schedules_changed;
        use crate::model::ScheduleConfig;
        use shared::model::ScheduleTaskType;
        let schedule = |epg_sources: &[&str]| ScheduleConfig {
            schedule: "0 0 5 * * * *".to_string(),
            task_type: ScheduleTaskType::EpgUpdate,
            targets: None,
            epg_sources: Some(epg_sources.iter().map(ToString::to_string).collect()),
            plugin: None,
            task: None,
            replace_target_contents: false,
        };
        assert!(schedules_changed(&[schedule(&["sport", "sport"])], &[schedule(&["sport", "news"])]));
        assert!(!schedules_changed(&[schedule(&["sport", "news"])], &[schedule(&["news", "sport"])]));
        assert!(!schedules_changed(&[schedule(&["sport", "sport"])], &[schedule(&["sport", "sport"])]));
    }

    #[tokio::test]
    async fn music_index_flag_tracks_library_subsonic_storage_and_metadata_changes() {
        let state = base_state();
        let unchanged = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            ..Config::default()
        });
        assert!(!unchanged.modified(), "identical config changes nothing");

        let library_dto = shared::model::LibraryConfigDto { enabled: true, ..Default::default() };
        let new_library = LibraryConfig::from(&library_dto);
        let library_changed = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            library: Some(new_library),
            ..Config::default()
        });
        assert!(has(library_changed.flags, UpdateChangesFlags::MusicIndex), "library change rebuilds the index");
        assert!(has(library_changed.flags, UpdateChangesFlags::Scheduler), "library toggle hits the scheduler");

        let subsonic_changed = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            subsonic: Some(SubsonicConfig { enabled: true, ..SubsonicConfig::default() }),
            ..Config::default()
        });
        assert!(has(subsonic_changed.flags, UpdateChangesFlags::MusicIndex), "subsonic change rebuilds the index");
        assert!(!has(subsonic_changed.flags, UpdateChangesFlags::Scheduler), "subsonic change skips the scheduler");

        let storage_changed = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test-other".to_string(),
            ..Config::default()
        });
        assert!(has(storage_changed.flags, UpdateChangesFlags::MusicIndex), "storage change rebuilds the index");
        assert!(has(storage_changed.flags, UpdateChangesFlags::Metadata), "storage change hits metadata");

        let metadata_changed = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            metadata_update: Some(MetadataUpdateConfig {
                cache_path: "/tmp/tuliprox-meta-other".to_string(),
                ..MetadataUpdateConfig::default()
            }),
            ..Config::default()
        });
        assert!(has(metadata_changed.flags, UpdateChangesFlags::MusicIndex), "metadata path change rebuilds the index");
        assert!(!has(metadata_changed.flags, UpdateChangesFlags::Metadata), "metadata path alone skips metadata flag");

        let deezer_toggled = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            metadata_update: Some(MetadataUpdateConfig {
                deezer: tuliprox_core::model::DeezerConfig { enabled: true, ..Default::default() },
                ..MetadataUpdateConfig::default()
            }),
            ..Config::default()
        });
        assert!(has(deezer_toggled.flags, UpdateChangesFlags::MusicIndex), "deezer toggle rebuilds the index");

        let lastfm_toggled = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            metadata_update: Some(MetadataUpdateConfig {
                lastfm: tuliprox_core::model::LastFmInfoConfig { enabled: true, ..Default::default() },
                ..MetadataUpdateConfig::default()
            }),
            ..Config::default()
        });
        assert!(has(lastfm_toggled.flags, UpdateChangesFlags::MusicIndex), "lastfm toggle rebuilds the index");

        let key_changed = state.detect_changes_for_config(&Config {
            storage_dir: "/tmp/tuliprox-change-test".to_string(),
            subsonic: Some(SubsonicConfig {
                scrobbling: tuliprox_core::model::ScrobblingConfig {
                    lastfm: tuliprox_core::model::LastFmConfig {
                        enabled: true,
                        api_key: Some("key".to_string()),
                        api_secret: Some("secret".to_string()),
                    },
                    ..Default::default()
                },
                ..Default::default()
            }),
            ..Config::default()
        });
        assert!(has(key_changed.flags, UpdateChangesFlags::MusicIndex), "lastfm key change rebuilds the index");
    }

    fn sources_with_music_target(with_subsonic_output: bool) -> crate::model::SourcesConfig {
        use crate::model::{ConfigInput, ConfigSource, ConfigTarget, SourcesConfig};
        let output = if with_subsonic_output {
            vec![crate::model::TargetOutput::Subsonic(crate::model::SubsonicTargetOutput::default())]
        } else {
            vec![crate::model::TargetOutput::M3u(crate::model::M3uTargetOutput::default())]
        };
        SourcesConfig {
            inputs: vec![Arc::new(ConfigInput {
                name: Arc::from("musicin"),
                input_type: shared::model::InputType::MusicLibrary,
                ..ConfigInput::default()
            })],
            sources: vec![ConfigSource {
                inputs: vec![Arc::from("musicin")],
                targets: vec![Arc::new(ConfigTarget {
                    managed_channels: Vec::new(),
                    curation: None,
                    id: 1,
                    enabled: true,
                    name: "music".to_string(),
                    options: None,
                    sort: None,
                    filter: tuliprox_core::model::StagedFilter::default(),
                    output,
                    rename: None,
                    mapping_ids: None,
                    mapping: Arc::default(),
                    favourites: None,
                    processing_order: shared::model::ProcessingOrder::default(),
                    execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
                    watch: None,
                    use_memory_cache: false,
                })],
            }],
            ..SourcesConfig::default()
        }
    }

    #[tokio::test]
    async fn music_index_flag_tracks_music_target_changes_in_sources() {
        let state = base_state();
        let added = state.detect_changes_for_sources(&sources_with_music_target(true));
        assert!(has(added.flags, UpdateChangesFlags::MusicIndex), "a new music target rebuilds the index");

        state.app_config.sources.store(Arc::new(sources_with_music_target(true)));
        let unchanged = state.detect_changes_for_sources(&sources_with_music_target(true));
        assert!(!has(unchanged.flags, UpdateChangesFlags::MusicIndex), "the same music target keeps the index");

        let removed = state.detect_changes_for_sources(&sources_with_music_target(false));
        assert!(has(removed.flags, UpdateChangesFlags::MusicIndex), "losing the music target rebuilds the index");
    }
}
