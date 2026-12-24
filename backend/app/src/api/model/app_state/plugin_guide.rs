//! The app side of `host-v1-4`: programmes from the stored guide of a target.

use super::AppStateBinding;
use crate::api::endpoints::v1_api_playlist::epg_inspect::query_channels_epg_programmes;
use tuliprox_plugins::guide::{GuideFuture, PluginGuide, PluginGuideError};

/// The stored guides as `host-v1-4` sees them; answers `unavailable` until the server state is bound.
pub struct AppPluginGuide {
    app: AppStateBinding,
}

impl AppPluginGuide {
    pub fn new(app: AppStateBinding) -> Self { Self { app } }
}

impl PluginGuide for AppPluginGuide {
    fn programmes(&self, target: String, channel_ids: Vec<String>, from: i64, to: i64) -> GuideFuture {
        let app = self.app.clone();
        Box::pin(async move {
            let app_state = app.current().ok_or(PluginGuideError::Unavailable)?;
            let sources = app_state.app_config.sources.load();
            let Some(config_target) = sources.get_target_by_name(&target).cloned() else {
                return Err(PluginGuideError::UnknownTarget(target));
            };
            match query_channels_epg_programmes(&app_state, &config_target, &channel_ids, from, to).await {
                Ok(Some(channels)) => Ok(channels),
                Ok(None) => Err(PluginGuideError::Unavailable),
                Err(err) => {
                    log::warn!("Reading the stored guide of target '{target}' for a plugin failed: {err}");
                    Err(PluginGuideError::Unavailable)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        api::model::create_test_app_state_with_unbound_system_jobs,
        model::{Config, ConfigSource, ConfigTarget, M3uTargetOutput, SourcesConfig, StagedFilter, TargetOutput},
        repository::{get_target_storage_path, m3u_get_epg_file_path_for_target, BPlusTree},
    };
    use arc_swap::ArcSwapOption;
    use shared::{
        model::{ConfigTargetOptions, EpgChannel, EpgOutputOptions, EpgProgramme, ProcessingOrder},
        utils::Internable,
    };
    use std::sync::Arc;
    use tempfile::TempDir;

    fn target(name: &str) -> Arc<ConfigTarget> {
        Arc::new(ConfigTarget {
            managed_channels: Vec::new(),
            curation: None,
            id: 1,
            enabled: true,
            name: name.to_string(),
            options: Some(ConfigTargetOptions {
                epg_output: EpgOutputOptions { lowercase_ids: true, ..EpgOutputOptions::default() },
                ..ConfigTargetOptions::default()
            }),
            sort: None,
            filter: StagedFilter::default(),
            output: vec![TargetOutput::M3u(M3uTargetOutput::default())],
            rename: None,
            mapping_ids: None,
            mapping: Arc::new(ArcSwapOption::new(None)),
            favourites: None,
            processing_order: ProcessingOrder::default(),
            execution_plan: tuliprox_core::model::TargetExecutionPlan::default(),
            watch: None,
            use_memory_cache: false,
        })
    }

    #[tokio::test]
    async fn programmes_come_from_the_stored_guide_in_request_order() {
        let dir = TempDir::new().unwrap();
        let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
        let guide_path = m3u_get_epg_file_path_for_target(&get_target_storage_path(&config, "tv").unwrap());
        std::fs::create_dir_all(guide_path.parent().unwrap()).unwrap();
        let mut tree = BPlusTree::<Arc<str>, EpgChannel>::new();
        for id in ["cnn.us", "espn2.us"] {
            let programmes = [(0, 100), (100, 200), (200, 300)]
                .into_iter()
                .map(|(start, stop)| EpgProgramme::new(start, stop, id.intern()))
                .collect();
            tree.insert(id.intern(), EpgChannel { id: id.intern(), title: None, icon: None, programmes });
        }
        tree.store(&guide_path).unwrap();

        let (app_state, binding) = create_test_app_state_with_unbound_system_jobs(config).await;
        app_state.app_config.sources.store(Arc::new(SourcesConfig {
            sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![target("tv"), target("empty")] }],
            ..SourcesConfig::default()
        }));
        let guide = AppPluginGuide::new(binding.clone());
        let ask = |target: &str| {
            let ids = ["ESPN2.us", "unknown", "cnn.us"].map(str::to_string).to_vec();
            guide.programmes(target.to_string(), ids, 100, 200)
        };
        assert_eq!(ask("tv").await.err(), Some(PluginGuideError::Unavailable), "the server state is not bound yet");
        binding.bind(&app_state);

        let channels = ask("tv").await.unwrap();
        let starts: Vec<Vec<i64>> =
            channels.iter().map(|rows| rows.iter().map(|programme| programme.start).collect()).collect();
        assert_eq!(starts, [vec![100], vec![], vec![100]]);
        assert_eq!(ask("empty").await.err(), Some(PluginGuideError::Unavailable));
        assert_eq!(ask("other").await.err(), Some(PluginGuideError::UnknownTarget("other".to_string())));
    }
}
