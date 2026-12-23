use crate::{
    concat_string,
    model::{
        info_doc_utils::InfoDocUtils, PlaylistItemType, SeriesStreamDetailEpisodeProperties,
        SeriesStreamDetailSeasonProperties, SeriesStreamProperties, StreamProperties, VirtualId, XtreamCluster,
        XtreamMappingFlags, XtreamMappingOptions,
    },
    utils::{
        arc_str_null_is_none_serde, arc_str_option_null_if_empty_serde, arc_str_option_serde, arc_str_serde,
        arc_str_vec_serde, resolve_container_extension, Internable,
    },
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

#[inline]
fn build_season_episode_field(season: u32, episode: u32, field: &str) -> String {
    concat_string!("nfo_ep_", &season.to_string(), "_", &episode.to_string(), "_", field)
}

#[inline]
fn build_season_field(season: u32, field: &str) -> String { concat_string!("nfo_s_", &season.to_string(), "_", field) }

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesInfoDoc {
    #[serde(default)]
    pub seasons: Vec<XtreamSeriesSeasonInfoDoc>,
    pub info: XtreamSeriesInfoData,
    pub episodes: IndexMap<String, Vec<XtreamSeriesEpisodeInfoDoc>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesSeasonInfoDoc {
    #[serde(default, with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(default, with = "arc_str_serde")]
    pub episode_count: Arc<str>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub overview: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub air_date: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub cover: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub cover_tmdb: Option<Arc<str>>,
    #[serde(default)]
    pub season_number: u32,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub cover_big: Option<Arc<str>>,
    #[serde(default, rename = "releaseDate", with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub release_date: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub duration: Option<Arc<str>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesInfoData {
    #[serde(with = "arc_str_serde")]
    pub name: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub cover: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub plot: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub cast: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub director: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub genre: Arc<str>,
    #[serde(rename = "releaseDate", with = "arc_str_serde")]
    pub release_date_alternate: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub release_date: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub last_modified: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub rating: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub rating_5based: Arc<str>,
    #[serde(with = "arc_str_vec_serde")]
    pub backdrop_path: Vec<Arc<str>>,
    #[serde(with = "arc_str_serde")]
    pub tmdb: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub youtube_trailer: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub episode_run_time: Arc<str>,
    #[serde(with = "arc_str_serde")]
    pub category_id: Arc<str>,
    pub category_ids: Vec<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesEpisodeInfoDoc {
    #[serde(with = "arc_str_serde")]
    pub id: Arc<str>,
    pub episode_num: u32,
    #[serde(with = "arc_str_serde")]
    pub title: Arc<str>,
    #[serde(with = "arc_str_null_is_none_serde")]
    pub container_extension: Arc<str>,
    pub info: XtreamSeriesEpisodeInfoData,
    #[serde(default, with = "arc_str_option_null_if_empty_serde")]
    pub custom_sid: Option<Arc<str>>,
    #[serde(with = "arc_str_serde")]
    pub added: Arc<str>,
    pub season: u32,
    #[serde(with = "arc_str_serde")]
    pub direct_source: Arc<str>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XtreamSeriesEpisodeInfoData {
    #[serde(with = "arc_str_serde")]
    pub air_date: Arc<str>,
    #[serde(default, with = "arc_str_option_serde", skip_serializing_if = "Option::is_none")]
    pub crew: Option<Arc<str>>,
    pub rating: f64,
    #[serde(rename = "id")]
    pub tmdb_id: u32,
    #[serde(default, with = "arc_str_option_serde")]
    pub plot: Option<Arc<str>>,
    #[serde(with = "arc_str_serde")]
    pub movie_image: Arc<str>,
    pub duration_secs: u32,
    #[serde(with = "arc_str_serde")]
    pub duration: Arc<str>,
    pub video: Value,
    pub audio: Value,
    pub bitrate: u32,
}

impl StreamProperties {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn series_to_info_document(
        &self,
        options: &XtreamMappingOptions,
        series: &SeriesStreamProperties,
        item_type: PlaylistItemType,
        virtual_id: VirtualId,
        category_id: u32,
        configured_extension: Option<&Arc<str>>,
        input_name: &Arc<str>,
    ) -> XtreamSeriesInfoDoc {
        let replaced_rating = options.replaced_rating(series.effective_rating);
        XtreamSeriesInfoDoc {
            seasons: if let Some(seasons) = series.details.as_ref().and_then(|d| d.seasons.as_ref()) {
                self.series_seasons_to_info_document(options, item_type, virtual_id, seasons)
            } else {
                Vec::new()
            },
            info: XtreamSeriesInfoData {
                name: Arc::clone(&series.name),
                cover: options
                    .get_resource_url(XtreamCluster::Series, item_type, virtual_id, series.cover.as_ref(), "cover")
                    .intern(),
                plot: series.plot.as_ref().map_or_else(|| "".intern(), Arc::clone),
                cast: Arc::clone(&series.cast),
                director: Arc::clone(&series.director),
                genre: series.genre.as_ref().map_or_else(|| "".intern(), Arc::clone),
                release_date: series.release_date.as_ref().map_or_else(|| "".intern(), Arc::clone),
                release_date_alternate: series.release_date.as_ref().map_or_else(|| "".intern(), Arc::clone),
                last_modified: series.last_modified.as_ref().map_or_else(|| "".intern(), Arc::clone),
                rating: replaced_rating.map_or_else(
                    || InfoDocUtils::limited(series.rating).intern(),
                    |effective| InfoDocUtils::limited(effective).intern(),
                ),
                rating_5based: replaced_rating.map_or_else(
                    || InfoDocUtils::limited(series.rating_5based).intern(),
                    |effective| InfoDocUtils::limited(effective / 2.0).intern(),
                ),
                backdrop_path: series.backdrop_path.as_ref().map_or_else(Vec::new, |b| {
                    b.iter()
                        .enumerate()
                        .map(|(idx, p)| {
                            options
                                .get_bd_path_resource_url(XtreamCluster::Series, item_type, virtual_id, p, "", idx)
                                .intern()
                        })
                        .collect()
                }),
                tmdb: series.tmdb.map_or_else(|| "".intern(), |value| value.to_string().intern()),
                youtube_trailer: Arc::clone(&series.youtube_trailer),
                episode_run_time: series.episode_run_time.as_ref().map_or_else(|| "".intern(), Arc::clone),
                category_id: category_id.to_string().intern(),
                category_ids: vec![category_id],
            },
            episodes: if let Some(episodes) = series.details.as_ref().and_then(|d| d.episodes.as_ref()) {
                self.series_episodes_to_info_document(
                    options,
                    item_type,
                    virtual_id,
                    episodes,
                    configured_extension,
                    input_name,
                )
            } else {
                IndexMap::new()
            },
        }
    }

    pub(super) fn series_seasons_to_info_document(
        &self,
        options: &XtreamMappingOptions,
        item_type: PlaylistItemType,
        virtual_id: VirtualId,
        seasons: &[SeriesStreamDetailSeasonProperties],
    ) -> Vec<XtreamSeriesSeasonInfoDoc> {
        seasons
            .iter()
            .map(|season| XtreamSeriesSeasonInfoDoc {
                name: Arc::clone(&season.name),
                season_number: season.season_number,
                episode_count: season.episode_count.intern(),
                overview: season.overview.as_ref().map(|v| {
                    if v.starts_with("http://") || v.starts_with("https://") {
                        options
                            .get_resource_url(
                                XtreamCluster::Series,
                                item_type,
                                virtual_id,
                                v,
                                &build_season_field(season.season_number, "overview"),
                            )
                            .intern()
                    } else {
                        Arc::clone(v)
                    }
                }),
                air_date: season.air_date.as_ref().map(Arc::clone),
                cover: season.cover.as_ref().map(|v| {
                    options
                        .get_resource_url(
                            XtreamCluster::Series,
                            item_type,
                            virtual_id,
                            v,
                            &build_season_field(season.season_number, "cover"),
                        )
                        .intern()
                }),
                cover_tmdb: season.cover_tmdb.as_ref().map(|v| {
                    options
                        .get_resource_url(
                            XtreamCluster::Series,
                            item_type,
                            virtual_id,
                            v,
                            &build_season_field(season.season_number, "cover_tmdb"),
                        )
                        .intern()
                }),
                cover_big: season.cover_big.as_ref().map(|v| {
                    options
                        .get_resource_url(
                            XtreamCluster::Series,
                            item_type,
                            virtual_id,
                            v,
                            &build_season_field(season.season_number, "cover_big"),
                        )
                        .intern()
                }),
                release_date: season.air_date.as_ref().map(Arc::clone),
                duration: season.duration.as_ref().map(Arc::clone),
            })
            .collect()
    }

    pub(super) fn series_episodes_to_info_document(
        &self,
        options: &XtreamMappingOptions,
        item_type: PlaylistItemType,
        virtual_id: VirtualId,
        episodes: &[SeriesStreamDetailEpisodeProperties],
        configured_extension: Option<&Arc<str>>,
        input_name: &Arc<str>,
    ) -> IndexMap<String, Vec<XtreamSeriesEpisodeInfoDoc>> {
        let empty_str = "".intern();
        let mut map: IndexMap<u32, Vec<XtreamSeriesEpisodeInfoDoc>> = IndexMap::new();
        for ep in episodes {
            let doc = XtreamSeriesEpisodeInfoDoc {
                id: ep.id.intern(),
                episode_num: ep.episode_num,
                title: Arc::clone(&ep.title),
                // An episode entry carries no URL of its own, so the provider value is normalized here
                // and the input's configured default, then the built-in default, fill a blank.
                container_extension: resolve_container_extension(
                    &ep.container_extension,
                    "",
                    configured_extension.map(Arc::as_ref),
                )
                .as_ref()
                .intern(),
                info: XtreamSeriesEpisodeInfoData {
                    tmdb_id: ep.tmdb.unwrap_or_default(),
                    air_date: Arc::clone(&ep.release_date),
                    crew: ep.crew.as_ref().map(Arc::clone),
                    plot: ep.plot.as_ref().map(Arc::clone),
                    rating: ep.rating.unwrap_or_default(),
                    movie_image: options
                        .get_resource_url(
                            XtreamCluster::Series,
                            item_type,
                            virtual_id,
                            &ep.movie_image,
                            &build_season_episode_field(ep.season, ep.episode_num, "movie_image"),
                        )
                        .intern(),
                    duration: Arc::clone(&ep.duration),
                    duration_secs: ep.duration_secs,
                    video: InfoDocUtils::build_value(ep.video.as_ref().map(Arc::as_ref)),
                    audio: InfoDocUtils::build_value(ep.audio.as_ref().map(Arc::as_ref)),
                    bitrate: ep.bitrate,
                },
                custom_sid: ep.custom_sid.as_ref().map(Arc::clone),
                added: Arc::clone(&ep.added),
                season: ep.season,
                direct_source: if options.flags.contains(XtreamMappingFlags::SkipSeriesDirectSource)
                    || options.is_signed_input(input_name)
                {
                    Arc::clone(&empty_str)
                } else {
                    Arc::clone(&ep.direct_source)
                },
            };
            map.entry(ep.season).or_default().push(doc);
        }

        map.into_iter().map(|(season, episodes)| (season.to_string(), episodes)).collect()
    }
}
