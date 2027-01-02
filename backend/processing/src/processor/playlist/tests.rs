#![allow(clippy::wildcard_imports)]
use super::*;
use crate::parser::xmltv::TVGuide;
use shared::{
    foundation::{get_filter, MapperScript},
    model::{
        ClusterFlags, ConfigInputDto, ConfigTargetDto, ConfigTargetOptions, M3uTargetOutputDto, MappingStage,
        PersistedPlaylistUpdateClusterSnapshot, PersistedPlaylistUpdateQualityDecision,
        PersistedPlaylistUpdateTechnicalState, PlaylistItem, PlaylistItemHeader, PlaylistItemType,
        PlaylistUpdateClusterDecision, PlaylistUpdateDataSource, PlaylistUpdateRunOrder, TargetOutputDto,
        TraktApiConfigDto, TraktCatalogSelection, TraktConfigDto, TraktContentType, TraktListConfigDto, UUIDType,
        XtreamCluster, XtreamPlaylistItem, XtreamTargetOutputDto,
    },
    utils::Internable,
};
use tuliprox_core::model::{CompiledMappingRule, CompiledTargetMappings, Config, ConfigInput, ConfigInputAlias};
use tuliprox_repository::load_input_playlist;

mod curation_publication;

mod mapping_stage;

mod catchup_loss;

mod curation_effect_gate;

mod sampling_trigger;

mod watch_contexts;

mod failover_groups;

#[cfg(test)]
mod quality_rejection_fallback;

#[cfg(test)]
mod disk_epg_wireup_tests {
    use super::spill_epg_to_disk;
    use shared::model::EpgChannel;
    use std::sync::Arc;
    use tuliprox_core::model::Epg;

    /// Build an `Epg` with `channel_count` channels whose ids follow the
    /// `id_base` prefix. Two sources built with the same `id_base` and
    /// `channel_count` will share all channel ids, which is what we need to
    /// exercise the priority-override `Occupied` branch in
    /// `EpgMergeAccumulator::upsert_channel`.
    fn build_epg(id_base: &str, priority: i16, channel_count: usize) -> Epg {
        Epg {
            priority,
            logo_override: false,
            attributes: None,
            children: (0..channel_count)
                .map(|i| {
                    let id: Arc<str> = format!("{id_base}-ch-{i:04}").into();
                    Arc::new(EpgChannel {
                        id: Arc::clone(&id),
                        title: Some(format!("title-{priority}-{i}").into()),
                        icon: None,
                        programmes: vec![shared::model::EpgProgramme::new(
                            i64::try_from(i).expect("test index fits in i64"),
                            i64::try_from(i + 1).expect("test index fits in i64"),
                            id,
                        )],
                    })
                })
                .collect(),
            channel_sources: None,
            input_name: None,
            generated: std::sync::Arc::default(),
        }
    }

    /// Wire-up regression guard: `spill_epg_to_disk` is the function called
    /// by `finalize_prepared_target` when `disk_based_processing = true`. It
    /// must (a) preserve per-source priority on shared channels, (b) clean up
    /// its temp files, and (c) merge into a single `Epg` of the right size.
    ///
    /// Both sources share channel ids (`shared-ch-NNNN`), forcing the merge
    /// to take the `Occupied` branch in `EpgMergeAccumulator::upsert_channel`.
    /// The lower-priority source (priority 3) must win, the higher-priority
    /// (priority 7) must be discarded for shared ids. Without this assertion
    /// the test would pass even if priority resolution were broken — the
    /// earlier version used unique ids and therefore never hit the merge path.
    #[test]
    fn spill_epg_to_disk_merges_shared_channels_by_priority() {
        let epg_low = build_epg("shared", 3, 50); // wins on every shared channel
        let epg_high = build_epg("shared", 7, 50); // discarded on every shared channel

        let merged = spill_epg_to_disk(vec![epg_low, epg_high], None, None)
            .expect("disk merge returned an error")
            .expect("merged Epg is unexpectedly None for two non-empty sources");

        // 50 distinct channels, not 100 — the merge must have collapsed the
        // shared ids.
        assert_eq!(merged.children.len(), 50, "shared channel ids must collapse to one entry, not be duplicated");

        // Every channel title comes from the lower-priority source. If the
        // merge logic is wrong, some titles will carry the "-7-" marker.
        for ch in &merged.children {
            let title = ch.title.as_deref().expect("title preserved through merge");
            assert!(
                title.starts_with("title-3-"),
                "channel {:?} kept title {title:?} from higher-priority source; \
                 priority override is broken",
                ch.id,
            );
            // `add_channel_with_programmes` on the disk-merge path must
            // preserve the lower-priority source's single programme per
            // channel — `upsert_channel` would silently drop them.
            assert_eq!(ch.programmes.len(), 1, "channel {:?} lost programmes through the disk-merge path", ch.id);
            let prog = &ch.programmes[0];
            assert!(prog.title.is_none() || prog.title.as_deref() != Some("title-7"));
        }
    }

    /// The non-shared case: sources with disjoint channel ids. Both
    /// sources' channels appear in the result with no priority loss (no
    /// `Occupied` branch is taken).
    #[test]
    fn spill_epg_to_disk_keeps_disjoint_sources_intact() {
        let epg_low = build_epg("src-a", 3, 50);
        let epg_high = build_epg("src-b", 7, 50);

        let merged = spill_epg_to_disk(vec![epg_low, epg_high], None, None)
            .expect("disk merge returned an error")
            .expect("merged Epg is unexpectedly None for two non-empty sources");

        assert_eq!(merged.children.len(), 100, "disjoint ids must not collapse");
        assert!(merged.children.iter().any(|ch| ch.title.as_deref() == Some("title-3-0")));
        assert!(merged.children.iter().any(|ch| ch.title.as_deref() == Some("title-7-0")));
    }

    #[test]
    fn vod_catchup_keeps_conflicting_exact_intervals_on_memory_and_disk_merges() {
        use shared::model::EpgEpisodeNum;
        // The first guide supplies the final channel spelling. The second supplies both films.
        let mut names = build_epg("Festival", 0, 3);
        for channel in &mut names.children {
            Arc::make_mut(channel).programmes.clear();
        }
        let mut films = build_epg("festival", 1, 3);
        for channel in &mut films.children {
            let rows = &mut Arc::make_mut(channel).programmes;
            rows.push(rows[0].clone());
            for (row, reference) in rows.iter_mut().zip(["movie/42", "movie/71"]) {
                row.episode_nums.push(EpgEpisodeNum { system: Some("themoviedb.org".into()), value: reference.into() });
            }
        }
        let guides = vec![names, films];
        for (scope, unlisted) in
            [(["Festival-ch-0001"].into(), &[42][..]), (shared::model::CatalogMovieMetadataScope::All, &[42, 71][..])]
        {
            let mut options = super::ConfigTargetOptions::default();
            options.epg_output.vod_catchup.insert("Festival-ch-0000".into(), 7u16.try_into().unwrap());
            options.epg_output.catalog_movie_metadata = scope;
            let target = super::ConfigTarget::from(&super::ConfigTargetDto {
                options: Some(options),
                output: vec![super::TargetOutputDto::Xtream(super::XtreamTargetOutputDto::default())],
                ..Default::default()
            });
            let channels = target.movie_guide_channels().unwrap();
            let keep_source_rows = channels.source_row_filter();
            let keep_output_rows = |id: &str| channels.archive_for_guide_id(id).is_some();
            for guide in [
                super::flatten_tvguide(guides.clone(), Some(&keep_output_rows)).unwrap(),
                spill_epg_to_disk(guides.clone(), Some(&keep_source_rows), Some(&keep_output_rows)).unwrap().unwrap(),
            ] {
                let ids = |i: usize| {
                    guide.children[i].programmes.iter().map(|p| p.tmdb_movie_id().unwrap()).collect::<Vec<_>>()
                };
                assert_eq!(ids(0), [42, 71]);
                assert_eq!(ids(1), [42, 71], "metadata-only channels need the source rows until publication too");
                assert_eq!(ids(2), unlisted, "only the whole-guide scope keeps both rows for an unlisted channel");
            }
        }
    }

    #[test]
    fn spill_epg_to_disk_returns_none_for_empty_input() {
        let merged = spill_epg_to_disk(vec![], None, None).expect("disk merge returned an error");
        assert!(merged.is_none());
    }
}

mod curation_selection;

mod filter_rename;

mod channel_order;

mod group_order;

mod imdb_ratings;

mod identity_serialization;

mod pipeline_transparency;

mod plugin_hooks;

mod probe_details;

mod scheduling;

mod staged_overlay;

mod support;

mod music_tracks;

mod overrides;

mod hidden_finalized;

mod generated_epg;

use self::support::{
    apply_staged_overlay_groups, catalog_membership, catalog_test_item, complete_catalog_evaluation,
    playlist_update_run_result, test_group, PlaylistRunCollectSink,
};
